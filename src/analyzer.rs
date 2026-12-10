//! Pure, deterministic signal processing + causal attribution.
//!
//! No clocks, no randomness, no I/O: all functions operate on the immutable
//! ring-buffer snapshots, which makes them trivially testable.

use std::collections::{HashMap, VecDeque};

use crate::sampler::{TickSnapshot, TICK_SECS};

/// Sliding-median window (21 ticks ~= 2.1 s).
pub const BASELINE_WINDOW: usize = 21;
/// Half-window used when comparing a tick against its neighbourhood.
pub const BASELINE_HALF: usize = BASELINE_WINDOW / 2;
/// Shortest periodicity lag considered (0.5 s).
pub const MIN_LAG: usize = 5;
/// Longest periodicity lag considered (15.0 s).
pub const MAX_LAG: usize = 150;
/// Autocorrelation strength required to call a cycle periodic.
pub const PERIODIC_R: f64 = 0.60;
/// Residual above which a tick is drawn/hunted as a spike peak.
pub const SPIKE_THRESHOLD: f64 = 8.0;

#[derive(Clone, Debug, Default, PartialEq, Eq, Copy)]
pub enum Cause {
    DirtyPageWriteback,
    IoBottleneck,
    ForkStorm,
    SoftIrqBurst,
    PeriodicTimer,
    ComputeBound,
    MultiProcessContention,
    #[default]
    NoSpike,
}

#[derive(Clone, Debug, Default)]
pub struct Periodicity {
    /// Lag in ticks (0 when not detected).
    pub lag: usize,
    /// Normalized autocorrelation at `lag`.
    pub strength: f64,
    /// Period in seconds (`lag * 0.1`).
    pub period_secs: f64,
    pub is_periodic: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ProcDelta {
    pub pid: u32,
    pub comm: String,
    pub cmdline: String,
    /// CPU% at the inspected tick (whole-machine capacity).
    pub cpu_pct: f64,
    /// Median CPU% over the surrounding 2 s window.
    pub base_pct: f64,
    pub delta: f64,
    /// Marginal share of the total CPU jump, clamped to [0, 1].
    pub share: f64,
    /// User-space delta vs the process's baseline, in capacity percent.
    pub user_delta: f64,
    /// Kernel/system delta vs the process's baseline, in capacity percent.
    pub sys_delta: f64,
    pub vol_per_sec: f64,
    pub vol_base_per_sec: f64,
    pub invol_per_sec: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Diagnosis {
    pub cause: Cause,
    pub headline: String,
    pub explanation: String,
    pub culprit: Option<ProcDelta>,
    pub top: Vec<ProcDelta>,
    pub tick_id: u64,
    pub timestamp_ms: u128,
    pub total_cpu: f64,
    pub baseline: f64,
    /// Signed change vs baseline (display uses `+X.X%`).
    pub jump: f64,
    pub user: f64,
    pub nice: f64,
    pub system: f64,
    pub idle: f64,
    pub steal: f64,
    pub fork_rate: f64,
    pub fork_base: f64,
    pub pgpgout_rate: f64,
    pub pgpgout_base: f64,
    pub iowait: f64,
    pub iowait_base: f64,
    pub softirq: f64,
    pub softirq_base: f64,
    pub vol_ctxt_rate: f64,
    pub vol_ctxt_base: f64,
    pub invol_ctxt_rate: f64,
    pub ctxt_per_sec: f64,
    pub acf_period: Option<f64>,
    pub acf_strength: f64,
    pub culprit_acf: Option<f64>,
    pub short_lived: usize,
}

// ---------------------------------------------------------------------------
// Median / detrending
// ---------------------------------------------------------------------------

pub fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

/// Sliding-median baseline at `center`, excluding the center tick itself so an
/// isolated spike cannot pull the baseline up.
pub fn baseline_at(values: &[f64], center: usize) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let center = center.min(values.len() - 1);
    let start = center.saturating_sub(BASELINE_HALF);
    let end = (center + BASELINE_HALF).min(values.len() - 1);
    let mut window: Vec<f64> = Vec::with_capacity(BASELINE_WINDOW);
    for (i, &value) in values.iter().enumerate().take(end + 1).skip(start) {
        if i != center {
            window.push(value);
        }
    }
    if window.is_empty() {
        window.push(values[center]);
    }
    median(&mut window)
}

pub fn baseline_series(values: &[f64]) -> Vec<f64> {
    (0..values.len()).map(|i| baseline_at(values, i)).collect()
}

/// Positive residual energy above the sliding median.
pub fn residual_series(values: &[f64]) -> Vec<f64> {
    baseline_series(values)
        .iter()
        .zip(values.iter())
        .map(|(base, value)| (value - base).max(0.0))
        .collect()
}

// ---------------------------------------------------------------------------
// Periodicity (normalized autocorrelation)
// ---------------------------------------------------------------------------

fn autocorrelation(residual: &[f64]) -> Vec<f64> {
    let n = residual.len();
    let max_lag = MAX_LAG.min(n.saturating_sub(2));
    let mut out = vec![0.0; max_lag + 1];
    let energy: f64 = residual.iter().map(|v| v * v).sum();
    if n < 2 || energy <= 1e-9 {
        return out;
    }
    for (tau, slot) in out.iter_mut().enumerate() {
        let mut numerator = 0.0;
        for t in 0..n - tau {
            numerator += residual[t] * residual[t + tau];
        }
        *slot = numerator / energy;
    }
    out
}

fn acf_at(residual: &[f64], lag: usize) -> Option<f64> {
    let n = residual.len();
    if lag == 0 || lag >= n {
        return None;
    }
    let energy: f64 = residual.iter().map(|v| v * v).sum();
    if energy <= 1e-9 {
        return None;
    }
    let mut numerator = 0.0;
    for t in 0..n - lag {
        numerator += residual[t] * residual[t + lag];
    }
    Some(numerator / energy)
}

/// Detect the dominant periodicity in the total-CPU series.
pub fn detect_periodicity(values: &[f64]) -> Periodicity {
    let n = values.len();
    if n < MIN_LAG * 4 {
        return Periodicity::default();
    }
    let residual = residual_series(values);
    let energy: f64 = residual.iter().map(|v| v * v).sum();
    let mean_square = energy / n as f64;
    let max_residual = residual.iter().cloned().fold(0.0, f64::max);
    if max_residual < SPIKE_THRESHOLD * 0.5 || mean_square < 0.25 {
        return Periodicity::default();
    }

    let curve = autocorrelation(&residual);
    let max_lag = curve.len().saturating_sub(1);
    let mut best_lag = 0usize;
    let mut best = f64::MIN;
    for tau in MIN_LAG..=max_lag {
        if curve[tau] > best {
            best = curve[tau];
            best_lag = tau;
        }
    }
    if best_lag == 0 || !best.is_finite() {
        return Periodicity::default();
    }
    let strength = best.clamp(0.0, 1.0);
    Periodicity {
        lag: best_lag,
        strength,
        period_secs: best_lag as f64 * TICK_SECS,
        is_periodic: strength > PERIODIC_R,
    }
}

// ---------------------------------------------------------------------------
// Attribution
// ---------------------------------------------------------------------------

fn window_median<F>(window: &[&TickSnapshot], field: F) -> f64
where
    F: Fn(&TickSnapshot) -> f64,
{
    let mut values: Vec<f64> = window.iter().map(|t| field(t)).collect();
    if values.is_empty() {
        return 0.0;
    }
    median(&mut values)
}

pub fn analyze(
    ticks: &VecDeque<TickSnapshot>,
    index: usize,
    periodicity: &Periodicity,
) -> Option<Diagnosis> {
    if ticks.is_empty() {
        return None;
    }
    let index = index.min(ticks.len() - 1);
    let ts = ticks.get(index)?;
    let interval = ts.interval();

    let start = index.saturating_sub(BASELINE_HALF);
    let end = (index + BASELINE_HALF).min(ticks.len() - 1);
    let window: Vec<&TickSnapshot> = (start..=end)
        .filter(|&i| i != index)
        .filter_map(|i| ticks.get(i))
        .collect();

    let totals: Vec<f64> = ticks.iter().map(|t| t.total_cpu).collect();
    let baseline = baseline_at(&totals, index);
    let jump = ts.total_cpu - baseline;
    let spike = jump.max(0.0);
    let energy = spike;

    // Global baselines -----------------------------------------------------
    let (user_base, system_base, iowait_base, soft_base) = if window.is_empty() {
        (ts.user, ts.system, ts.iowait, ts.irq + ts.softirq)
    } else {
        (
            window_median(&window, |t| t.user),
            window_median(&window, |t| t.system),
            window_median(&window, |t| t.iowait),
            window_median(&window, |t| t.irq + t.softirq),
        )
    };
    let soft_now = ts.irq + ts.softirq;

    let fork_rate = ts.forks_delta as f64 / interval;
    let fork_base = if window.is_empty() {
        fork_rate
    } else {
        let mut values: Vec<f64> = window
            .iter()
            .map(|t| t.forks_delta as f64 / t.interval())
            .collect();
        median(&mut values)
    };
    let pgpgout_rate = ts.pgpgout_delta as f64 / interval;
    let pgpgout_base = if window.is_empty() {
        pgpgout_rate
    } else {
        let mut values: Vec<f64> = window
            .iter()
            .map(|t| t.pgpgout_delta as f64 / t.interval())
            .collect();
        median(&mut values)
    };
    let pg_delta_base = if window.is_empty() {
        ts.pgpgout_delta as f64
    } else {
        window_median(&window, |t| t.pgpgout_delta as f64)
    };

    // Per-process medians ---------------------------------------------------
    let window_procs: Vec<HashMap<u32, (f64, f64, f64, u64)>> = window
        .iter()
        .map(|tick| {
            tick.procs
                .iter()
                .map(|p| (p.pid, (p.cpu_pct, p.user_pct, p.sys_pct, p.vol_csw)))
                .collect()
        })
        .collect();

    let mut top: Vec<ProcDelta> = Vec::with_capacity(ts.procs.len());
    for proc_sample in &ts.procs {
        let mut cpu_values = Vec::with_capacity(window_procs.len());
        let mut user_values = Vec::with_capacity(window_procs.len());
        let mut sys_values = Vec::with_capacity(window_procs.len());
        let mut vol_values = Vec::with_capacity(window_procs.len());
        for map in &window_procs {
            let (cpu, user, sys, vol) = map
                .get(&proc_sample.pid)
                .copied()
                .unwrap_or((0.0, 0.0, 0.0, 0));
            cpu_values.push(cpu);
            user_values.push(user);
            sys_values.push(sys);
            vol_values.push(vol as f64);
        }
        let base_pct = median(&mut cpu_values);
        let base_user = median(&mut user_values);
        let base_sys = median(&mut sys_values);
        let base_vol = median(&mut vol_values);
        let delta = proc_sample.cpu_pct - base_pct;
        if delta <= 0.0 {
            continue;
        }
        let share = delta.max(0.0) / energy.max(0.1);
        top.push(ProcDelta {
            pid: proc_sample.pid,
            comm: proc_sample.comm.clone(),
            cmdline: proc_sample.cmdline.clone(),
            cpu_pct: proc_sample.cpu_pct,
            base_pct,
            delta,
            share: share.clamp(0.0, 1.0),
            user_delta: proc_sample.user_pct - base_user,
            sys_delta: proc_sample.sys_pct - base_sys,
            vol_per_sec: proc_sample.vol_csw as f64 / interval,
            vol_base_per_sec: base_vol / interval,
            invol_per_sec: proc_sample.nonvol_csw as f64 / interval,
        });
    }
    top.sort_by(|a, b| {
        b.delta
            .partial_cmp(&a.delta)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    top.truncate(64);

    let culprit = top.first().cloned();
    let short_lived = ts
        .procs
        .iter()
        .filter(|p| p.age_ticks <= 5 && p.cpu_pct > 0.0)
        .count();

    // Culprit's own periodicity confirmation ---------------------------------
    let culprit_acf = culprit.as_ref().and_then(|c| {
        if !periodicity.is_periodic || periodicity.lag == 0 {
            return None;
        }
        let series: Vec<f64> = ticks
            .iter()
            .map(|t| {
                t.procs
                    .iter()
                    .find(|p| p.pid == c.pid)
                    .map(|p| p.cpu_pct)
                    .unwrap_or(0.0)
            })
            .collect();
        let residual = residual_series(&series);
        acf_at(&residual, periodicity.lag)
    });

    let user_jump = (ts.user - user_base).max(0.0);
    let system_jump = (ts.system - system_base).max(0.0);
    let iowait_jump = (ts.iowait - iowait_base).max(0.0);
    let soft_jump = (soft_now - soft_base).max(0.0);
    let io_share = iowait_jump / spike.max(0.1);
    let soft_share = soft_jump / spike.max(0.1);
    // Fork counters arrive in bursts; a zero median is common on idle desktops.
    // Floor the baseline so a routine 40-forks/s blip cannot masquerade as a
    // storm, and require a genuinely high absolute fork rate.
    let fork_ratio = fork_rate / fork_base.max(100.0);
    let pg_burst = ts.pgpgout_delta as f64 > (pg_delta_base * 1.5).max(7.0);
    let vol_elevated = culprit
        .as_ref()
        .map(|c| c.vol_per_sec > c.vol_base_per_sec * 1.4 + 50.0)
        .unwrap_or(false);
    let is_kworker = culprit
        .as_ref()
        .map(|c| c.comm.starts_with("kworker") || c.comm.starts_with("flush-"))
        .unwrap_or(false);

    let contenders = top.iter().filter(|p| p.delta >= 0.5).count().max(1);

    let (cause, headline, explanation) = if spike < 2.0 || ts.total_cpu < 3.0 {
        (
            Cause::NoSpike,
            "No significant CPU spike at this tick".to_string(),
            format!(
                "Total CPU was {:.1}% against a {:.1}% baseline ({:+.1}%). The spike detector \
                 needs at least +2.0% residual on top of ~3% load before it attributes a cause, \
                 which keeps normal scheduling jitter from being mislabelled. Use p / n or click \
                 the timeline to inspect a brighter peak.",
                ts.total_cpu, baseline, jump
            ),
        )
    } else if is_kworker && pg_burst {
        let comm = culprit.as_ref().map(|c| c.comm.as_str()).unwrap_or("kworker");
        (
            Cause::DirtyPageWriteback,
            "Kernel dirty-page writeback (kworker + pgpgout burst)".to_string(),
            format!(
                "The top contributor is the kernel thread `{comm}`, and page-out traffic jumped \
                 from {:.0}/s to {:.0}/s (pgpgout). Dirty pages crossed the kernel's writeback \
                 threshold, so the flusher dispatched work to a kworker instead of waiting for \
                 applications to write. This is kernel time spent queueing block I/O, not \
                 application compute. Expect it to repeat every dirty_writeback_centisecs unless \
                 the write rate drops.",
                pgpgout_base, pgpgout_rate
            ),
        )
    } else if io_share > 0.40
        && iowait_jump > 2.0
        && ts.iowait > 3.0
        && user_jump + system_jump < spike * 0.5
    {
        (
            Cause::IoBottleneck,
            "Storage I/O bottleneck - CPU blocked in iowait".to_string(),
            format!(
                "{:.1}% of total capacity sat in iowait, {:.0}% of the {:+.1}% jump, while user \
                 and system time barely moved. The CPUs were runnable but tasks were stuck in \
                 uninterruptible sleep waiting for the block layer: a saturated disk, slow fsync, \
                 a stalled NFS mount, or swap. Adding CPU will not help; find the device queue or \
                 the process issuing synchronous writes.",
                ts.iowait,
                io_share * 100.0,
                jump
            ),
        )
    } else if fork_ratio > 2.0
        && fork_rate >= 600.0
        && (short_lived >= 1 || ts.forks_delta >= 25)
    {
        let young = if short_lived > 0 {
            format!("with {} freshly created PID(s) visible in this tick", short_lived)
        } else {
            "and the fork counter jumped even though the children exited between 100 ms scans"
                .to_string()
        };
        (
            Cause::ForkStorm,
            "Subprocess fork/exec storm".to_string(),
            format!(
                "/proc/stat reported {:.0} forks/s against a {:.0}/s baseline, {young}. Something \
                 is spawning short-lived children in a loop - a shell wrapper, build system, CGI \
                 handler, supervisor retry, or inotify script. Each fork/exec copies page tables \
                 and triggers scheduler and mm work, which is what shows up as CPU time.",
                fork_rate, fork_base
            ),
        )
    } else if soft_share > 0.35 && soft_jump > 1.5 && soft_now > 2.5 {
        (
            Cause::SoftIrqBurst,
            "Network / driver softirq burst".to_string(),
            format!(
                "IRQ + softirq handling (currently {:.1}%) accounts for {:.0}% of the {:+.1}% \
                 jump. Bottom halves - network RX/TX completion, timer callbacks, or driver \
                 tasklets - execute at interrupt priority, so applications can starve even when \
                 user CPU looks low. Check NIC throughput, packet rate, or a chatty device driver.",
                soft_now,
                soft_share * 100.0,
                jump
            ),
        )
    } else if let Some(c) = culprit.as_ref() {
        if c.share > 0.50 && periodicity.is_periodic && vol_elevated {
            let acf_note = match culprit_acf {
                Some(value) => format!(
                    "; its own residual autocorrelation is R={:.2} at the same lag",
                    value
                ),
                None => String::new(),
            };
            (
                Cause::PeriodicTimer,
                format!(
                    "Periodic timer / event-loop wakeup (T ~= {:.1}s, R={:.2})",
                    periodicity.period_secs, periodicity.strength
                ),
                format!(
                    "`{}` alone accounts for {:.0}% of the jump and its voluntary context \
                     switches rose to {:.0}/s from a {:.0}/s baseline{}. A repeating timer, \
                     event-loop poll tick, or GC cycle wakes the process on a fixed period and \
                     it burns CPU briefly each time. The autocorrelation peak at {:.1}s is the \
                     fingerprint; check the app's timer/poll interval or GC pacing.",
                    c.comm,
                    c.share * 100.0,
                    c.vol_per_sec,
                    c.vol_base_per_sec,
                    acf_note,
                    periodicity.period_secs
                ),
            )
        } else if c.share > 0.50 && c.user_delta > c.sys_delta && !vol_elevated {
            (
                Cause::ComputeBound,
                format!("Compute-bound burst in `{}`", c.comm),
                format!(
                    "`{}` contributed {:.0}% of the {:+.1}% jump ({:.1}% CPU) with only {:.0} \
                     voluntary context switches/s. The time is going into actual user-space \
                     instructions - tight loops, compilation, codec, inference, rendering - not \
                     into wakeup churn or I/O wait. The process simply got more work than the \
                     baseline window; profile it or cap its CPU share.",
                    c.comm,
                    c.share * 100.0,
                    jump,
                    c.cpu_pct,
                    c.vol_per_sec
                ),
            )
        } else if c.share > 0.50 {
            (
                Cause::MultiProcessContention,
                format!("Single-process burst in `{}` (mixed wakeup / system work)", c.comm),
                format!(
                    "`{}` supplied {:.0}% of the {:+.1}% jump ({:.1}% CPU), but it is neither a \
                     clean user-space compute burst nor a confidently periodic timer: voluntary \
                     context switches are {:.0}/s against a {:.0}/s baseline and the 30 s \
                     autocorrelation has no peak above 0.60. Expect aperiodic event-loop \
                     wakeups, driver/kernel work, or a short burst of helper threads.",
                    c.comm,
                    c.share * 100.0,
                    jump,
                    c.cpu_pct,
                    c.vol_per_sec,
                    c.vol_base_per_sec
                ),
            )
        } else {
            (
                Cause::MultiProcessContention,
                "Multi-process CPU contention".to_string(),
                format!(
                    "{} processes each added less than half of the {:+.1}% jump (top: `{}` \
                     +{:.1}%). Several runnable tasks competed for the same cores at once, which \
                     is broad contention rather than one misbehaving timer or kernel worker. \
                     Sum the Delta column to see whether a service fleet, a build, or a container \
                     burst is responsible.",
                    contenders, jump, c.comm, c.delta
                ),
            )
        }
    } else {
        (
            Cause::MultiProcessContention,
            "Broad kernel-side CPU jump (no dominant process)".to_string(),
            format!(
                "CPU rose {:+.1}% but no single process shows a positive CPU delta - the time is \
                 distributed across kernel accounting, short-lived tasks that exited between \
                 scans, or iowait. Treat this as multi-process / kernel contention and inspect \
                 the fork and softirq counters.",
                jump
            ),
        )
    };

    let vol_ctxt_rate = culprit.as_ref().map(|c| c.vol_per_sec).unwrap_or(0.0);
    let vol_ctxt_base = culprit
        .as_ref()
        .map(|c| c.vol_base_per_sec)
        .unwrap_or(0.0);
    let invol_ctxt_rate = culprit.as_ref().map(|c| c.invol_per_sec).unwrap_or(0.0);

    Some(Diagnosis {
        cause,
        headline,
        explanation,
        culprit,
        top,
        tick_id: ts.tick,
        timestamp_ms: ts.timestamp_ms,
        total_cpu: ts.total_cpu,
        baseline,
        jump,
        user: ts.user,
        nice: ts.nice,
        system: ts.system,
        idle: ts.idle,
        steal: ts.steal,
        fork_rate,
        fork_base,
        pgpgout_rate,
        pgpgout_base,
        iowait: ts.iowait,
        iowait_base,
        softirq: soft_now,
        softirq_base: soft_base,
        vol_ctxt_rate,
        vol_ctxt_base,
        invol_ctxt_rate,
        ctxt_per_sec: ts.ctxt_delta as f64 / interval,
        acf_period: if periodicity.is_periodic {
            Some(periodicity.period_secs)
        } else {
            None
        },
        acf_strength: periodicity.strength,
        culprit_acf,
        short_lived,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampler::ProcSample;

    #[allow(clippy::too_many_arguments)]
    fn snap(
        id: u64,
        total: f64,
        user: f64,
        system: f64,
        iowait: f64,
        softirq: f64,
        forks: u64,
        pgpgout: u64,
        procs: Vec<ProcSample>,
    ) -> TickSnapshot {
        TickSnapshot {
            tick: id,
            timestamp_ms: id as u128 * 100,
            total_cpu: total,
            user,
            nice: 0.0,
            system,
            idle: (100.0 - total - iowait).max(0.0),
            iowait,
            irq: 0.0,
            softirq,
            steal: 0.0,
            ctxt_delta: 1_000,
            forks_delta: forks,
            pgpgout_delta: pgpgout,
            procs,
            interval_secs: 0.1,
        }
    }

    fn proc(pid: u32, comm: &str, cmdline: &str, cpu: f64, vol: u64, age: u64) -> ProcSample {
        proc_split(pid, comm, cmdline, cpu, cpu * 0.9, cpu * 0.1, vol, age)
    }

    #[allow(clippy::too_many_arguments)]
    fn proc_split(
        pid: u32,
        comm: &str,
        cmdline: &str,
        cpu: f64,
        user: f64,
        sys: f64,
        vol: u64,
        age: u64,
    ) -> ProcSample {
        ProcSample {
            pid,
            comm: comm.into(),
            cmdline: cmdline.into(),
            cpu_pct: cpu,
            user_pct: user,
            sys_pct: sys,
            vol_csw: vol,
            nonvol_csw: 1,
            age_ticks: age,
        }
    }

    /// 3.0 s cycle: starts with the requested [25, 24, 26, 50] shape, then
    /// puts the 50% spike every 30 ticks (3.0 s at 100 ms/tick) with the same
    /// shifting background in between.
    fn three_second_totals() -> Vec<f64> {
        (0..300)
            .map(|i| {
                if i % 30 == 3 {
                    50.0
                } else {
                    [25.0, 24.0, 26.0, 24.0][i % 4]
                }
            })
            .collect()
    }

    #[test]
    fn sliding_median_ignores_spikes() {
        let mut values = vec![25.0; 21];
        values[10] = 90.0;
        assert!((baseline_at(&values, 10) - 25.0).abs() < f64::EPSILON);
        let residuals = residual_series(&values);
        assert!((residuals[10] - 65.0).abs() < f64::EPSILON);
        assert_eq!(residuals[9], 0.0);
    }

    #[test]
    fn detects_three_second_cycle() {
        let totals = three_second_totals();
        let periodicity = detect_periodicity(&totals);
        assert!(periodicity.is_periodic, "{periodicity:?}");
        assert_eq!(periodicity.lag, 30);
        assert!((periodicity.period_secs - 3.0).abs() < 0.11);
        assert!(periodicity.strength > 0.6, "{periodicity:?}");
    }

    #[test]
    fn detects_four_tick_spike_pattern() {
        // The literal [25, 24, 26, 50, ...] pattern from the spec, sampled at
        // 100 ms, is a 0.4 s cycle. Lag 4 is below the configured minimum lag
        // (5 ticks), so the detector locks onto the 8-tick harmonic instead of
        // missing the cycle entirely.
        let totals: Vec<f64> = (0..300)
            .map(|i| [25.0, 24.0, 26.0, 50.0][i % 4])
            .collect();
        let periodicity = detect_periodicity(&totals);
        assert!(periodicity.is_periodic, "{periodicity:?}");
        // The ACF search starts at lag 5 (0.5 s) per spec, so a 4-tick
        // fundamental is seen through its first harmonic at lag 8 (0.8 s).
        assert_eq!(periodicity.lag, 8);
        assert!((periodicity.period_secs - 0.8).abs() < 0.05);
    }

    #[test]
    fn attributes_periodic_spike_to_culprit() {
        let totals = three_second_totals();
        let mut ticks = VecDeque::new();
        for (i, &total) in totals.iter().enumerate() {
            let spike = i % 30 == 3;
            let (cpu, vol) = if spike { (24.0, 1_500) } else { (0.2, 50) };
            let procs = vec![proc(4242, "node", "node server.js", cpu, vol, 0)];
            ticks.push_back(snap(
                i as u64 + 1,
                total,
                total * 0.7,
                total * 0.1,
                0.2,
                0.5,
                5,
                3,
                procs,
            ));
        }
        let periodicity = detect_periodicity(&totals);
        assert!(periodicity.is_periodic);
        let diag = analyze(&ticks, 243, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::PeriodicTimer, "{diag:?}");
        assert!(diag.headline.contains("Periodic"), "{}", diag.headline);
        let culprit = diag.culprit.expect("culprit present");
        assert_eq!(culprit.pid, 4242);
        assert!(culprit.share > 0.5, "share {}", culprit.share);
        assert!(diag.culprit_acf.unwrap_or(0.0) > 0.5);
    }

    #[test]
    fn attributes_compute_bound_burst() {
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            let spike = i == 100;
            let (total, user, system, cpu, vol) = if spike {
                (40.0, 34.0, 4.0, 30.0, 25)
            } else {
                (10.0, 7.0, 1.5, 0.05, 20)
            };
            let procs = vec![proc(77, "ffmpeg", "ffmpeg -i in.mkv", cpu, vol, 0)];
            ticks.push_back(snap(
                i + 1, total, user, system, 0.2, 0.3, 5, 2, procs,
            ));
        }
        let totals: Vec<f64> = ticks.iter().map(|t| t.total_cpu).collect();
        let periodicity = detect_periodicity(&totals);
        assert!(!periodicity.is_periodic, "{periodicity:?}");
        let diag = analyze(&ticks, 100, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::ComputeBound, "{diag:?}");
        assert_eq!(diag.culprit.as_ref().unwrap().pid, 77);
    }

    #[test]
    fn attributes_fork_storm() {
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            let spike = i == 80;
            let (total, forks, age) = if spike { (45.0, 250, 1) } else { (25.0, 10, 0) };
            let procs = vec![proc(9001, "cc1", "cc1 src/lib.rs", 0.4, 3, age)];
            ticks.push_back(snap(
                i + 1, total, total * 0.7, total * 0.1, 0.2, 0.4, forks, 2, procs,
            ));
        }
        let periodicity = detect_periodicity(&three_second_totals());
        let diag = analyze(&ticks, 80, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::ForkStorm, "{diag:?}");
        assert!(diag.fork_rate > diag.fork_base * 5.0);
    }

    #[test]
    fn attributes_dirty_page_writeback() {
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            let spike = i == 50;
            let (total, pgpgout, cpu) = if spike { (45.0, 400, 22.0) } else { (25.0, 2, 0.1) };
            let procs = vec![proc(
                218,
                "kworker/u16:2-events",
                "[kworker/u16:2-events]",
                cpu,
                80,
                0,
            )];
            ticks.push_back(snap(
                i + 1, total, total * 0.6, total * 0.25, 0.3, 0.4, 6, pgpgout, procs,
            ));
        }
        let totals: Vec<f64> = ticks.iter().map(|t| t.total_cpu).collect();
        let periodicity = detect_periodicity(&totals);
        let diag = analyze(&ticks, 50, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::DirtyPageWriteback, "{diag:?}");
        assert!(diag.pgpgout_rate > 1000.0);
    }

    #[test]
    fn attributes_io_wait_bottleneck() {
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            let spike = i == 120;
            let (total, user, system, iowait) = if spike {
                (45.0, 2.0, 1.0, 16.0)
            } else {
                (25.0, 1.5, 0.8, 0.3)
            };
            ticks.push_back(snap(
                i + 1, total, user, system, iowait, 0.4, 8, 3, Vec::new(),
            ));
        }
        let totals: Vec<f64> = ticks.iter().map(|t| t.total_cpu).collect();
        let periodicity = detect_periodicity(&totals);
        let diag = analyze(&ticks, 120, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::IoBottleneck, "{diag:?}");
        assert!(diag.iowait > 10.0);
    }

    #[test]
    fn attributes_softirq_burst() {
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            let spike = i == 160;
            let (total, softirq) = if spike { (45.0, 14.0) } else { (25.0, 0.5) };
            ticks.push_back(snap(
                i + 1, total, total * 0.4, total * 0.1, 0.2, softirq, 6, 2, Vec::new(),
            ));
        }
        let totals: Vec<f64> = ticks.iter().map(|t| t.total_cpu).collect();
        let periodicity = detect_periodicity(&totals);
        let diag = analyze(&ticks, 160, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::SoftIrqBurst, "{diag:?}");
    }

    #[test]
    fn system_bound_single_process_is_not_mislabeled_compute() {
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            let spike = i == 70;
            let (total, user, system) = if spike {
                (45.0, 10.0, 35.0)
            } else {
                (25.0, 10.0, 15.0)
            };
            let (cpu, u, sys) = if spike {
                (18.0, 0.5, 17.5)
            } else {
                (0.2, 0.1, 0.1)
            };
            let procs = vec![proc_split(
                424,
                "kswapd0",
                "[kswapd0]",
                cpu,
                u,
                sys,
                20,
                0,
            )];
            ticks.push_back(snap(
                i + 1, total, user, system, 0.3, 0.4, 6, 2, procs,
            ));
        }
        let totals: Vec<f64> = ticks.iter().map(|t| t.total_cpu).collect();
        let periodicity = detect_periodicity(&totals);
        let diag = analyze(&ticks, 70, &periodicity).expect("diagnosis");
        assert_ne!(diag.cause, Cause::ComputeBound, "{diag:?}");
        assert!(diag.headline.contains("Single-process"), "{}", diag.headline);
    }

    #[test]
    fn flat_series_is_not_periodic() {
        let totals = vec![30.0; 300];
        let periodicity = detect_periodicity(&totals);
        assert!(!periodicity.is_periodic);
        let mut ticks = VecDeque::new();
        for i in 0..300u64 {
            ticks.push_back(snap(i + 1, 30.0, 20.0, 5.0, 0.5, 1.0, 10, 5, Vec::new()));
        }
        let diag = analyze(&ticks, 150, &periodicity).expect("diagnosis");
        assert_eq!(diag.cause, Cause::NoSpike);
    }
}
