//! High-frequency `/proc` telemetry sampler.
//!
//! Everything here is delta-based: lifetime counters are used only to compute
//! what happened during the last ~100 ms tick. `/proc/[pid]/stat` is parsed by
//! locating the final `)` so process names containing spaces or nested
//! parentheses (`(Web Content)`, `(kworker/0:1-events)`) are handled correctly.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};

/// Sample period in milliseconds (10 Hz).
pub const TICK_MS: u64 = 100;
/// Sample period in seconds.
pub const TICK_SECS: f64 = TICK_MS as f64 / 1000.0;
/// Ring-buffer capacity: 300 ticks == 30 seconds.
pub const HISTORY: usize = 300;

/// Per-process counters captured *at* the tick. The command line is copied in
/// here so short-lived processes that exit immediately after spiking survive in
/// the historical snapshot.
#[derive(Clone, Debug, Default)]
pub struct ProcSample {
    pub pid: u32,
    pub comm: String,
    pub cmdline: String,
    /// Percent of total machine CPU capacity during this tick.
    pub cpu_pct: f64,
    /// User-space share of this process's tick CPU, in capacity percent.
    pub user_pct: f64,
    /// Kernel/system share of this process's tick CPU, in capacity percent.
    pub sys_pct: f64,
    /// voluntary context-switch delta over the tick.
    pub vol_csw: u64,
    /// nonvoluntary context-switch delta over the tick.
    pub nonvol_csw: u64,
    /// How many ticks ago this PID was first seen (0 == brand new).
    pub age_ticks: u64,
}

/// One immutable 100 ms telemetry sample.
#[derive(Clone, Debug, Default)]
pub struct TickSnapshot {
    /// Monotonic tick id; used to anchor selection while the ring buffer shifts.
    pub tick: u64,
    /// Wall-clock milliseconds since the Unix epoch.
    pub timestamp_ms: u128,
    /// Busy CPU as a percentage of whole-machine capacity (iowait included).
    pub total_cpu: f64,
    pub user: f64,
    pub nice: f64,
    pub system: f64,
    pub idle: f64,
    pub iowait: f64,
    pub irq: f64,
    pub softirq: f64,
    pub steal: f64,
    /// Context switches during this tick.
    pub ctxt_delta: u64,
    /// fork()/clone() completions during this tick (`processes` in /proc/stat).
    pub forks_delta: u64,
    /// Pages written out to disk during this tick (`pgpgout` in /proc/vmstat).
    pub pgpgout_delta: u64,
    pub procs: Vec<ProcSample>,
    /// Actually measured interval in seconds (nominally 0.1).
    pub interval_secs: f64,
}

impl TickSnapshot {
    /// Seconds represented by this tick's deltas, clamped to something sane.
    pub fn interval(&self) -> f64 {
        self.interval_secs.max(0.01)
    }
}

/// Shared UI/sampler state.
#[derive(Debug)]
pub struct AppState {
    pub ticks: VecDeque<TickSnapshot>,
    pub ncpu: usize,
    pub sample_errors: u64,
    pub last_error: Option<String>,
}

impl AppState {
    pub fn new() -> Self {
        let ncpu = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .max(1);
        Self {
            ticks: VecDeque::with_capacity(HISTORY),
            ncpu,
            sample_errors: 0,
            last_error: None,
        }
    }

    pub fn push(&mut self, snap: TickSnapshot) {
        if self.ticks.len() >= HISTORY {
            self.ticks.pop_front();
        }
        self.ticks.push_back(snap);
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawn the 10 Hz sampler thread.
pub fn spawn(state: Arc<RwLock<AppState>>, stop: Arc<AtomicBool>) -> Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("whytop-sampler".into())
        .spawn(move || {
            let mut sampler = Sampler::new();
            if let Err(err) = sampler.prime() {
                record_error(&state, err);
            }
            let period = Duration::from_millis(TICK_MS);
            let mut next = Instant::now() + period;
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next {
                    thread::sleep(next - now);
                }
                match sampler.sample() {
                    Ok(Some(snap)) => {
                        let Ok(mut st) = state.write() else { break };
                        st.push(snap);
                    }
                    Ok(None) => {}
                    Err(err) => record_error(&state, err),
                }
                next += period;
                let now = Instant::now();
                if next <= now {
                    // We fell behind (slow /proc, suspend, etc.); resync instead
                    // of spinning to catch up.
                    next = now + period;
                }
            }
        })
        .context("spawn sampler thread")
}

fn record_error(state: &Arc<RwLock<AppState>>, err: anyhow::Error) {
    if let Ok(mut st) = state.write() {
        st.sample_errors = st.sample_errors.saturating_add(1);
        st.last_error = Some(err.to_string());
    }
}

#[derive(Clone, Copy, Default)]
struct CpuJiffies {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
    total: u64,
}

#[derive(Clone, Copy, Default)]
struct Globals {
    cpu: CpuJiffies,
    ctxt: u64,
    forks: u64,
}

#[derive(Clone, Copy)]
struct ProcPrev {
    utime: u64,
    stime: u64,
    vol: u64,
    nonvol: u64,
    first_tick: u64,
}

struct Sampler {
    tick: u64,
    last_sample: Instant,
    prev_globals: Globals,
    prev_pgpgout: u64,
    prev_procs: HashMap<u32, ProcPrev>,
    buf_global: String,
    buf_stat: String,
    buf_status: String,
    buf_vmstat: String,
    buf_bytes: Vec<u8>,
}

impl Sampler {
    fn new() -> Self {
        Self {
            tick: 0,
            last_sample: Instant::now(),
            prev_globals: Globals::default(),
            prev_pgpgout: 0,
            prev_procs: HashMap::with_capacity(512),
            buf_global: String::with_capacity(4096),
            buf_stat: String::with_capacity(1024),
            buf_status: String::with_capacity(2048),
            buf_vmstat: String::with_capacity(8192),
            buf_bytes: Vec::with_capacity(4096),
        }
    }

    /// Seed baselines without emitting a tick (the first interval would be ~0).
    fn prime(&mut self) -> Result<()> {
        let globals = self.read_globals()?;
        let pgpgout = self.read_pgpgout().unwrap_or(0);

        if let Ok(dir) = fs::read_dir("/proc") {
            for entry in dir.flatten() {
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else { continue };
                let Ok(pid) = name.parse::<u32>() else { continue };
                if pid == 0 {
                    continue;
                }
                if let Some((utime, stime, vol, nonvol)) = self.read_proc_counters(pid) {
                    self.prev_procs.insert(
                        pid,
                        ProcPrev {
                            utime,
                            stime,
                            vol,
                            nonvol,
                            first_tick: 0,
                        },
                    );
                }
            }
        }

        self.prev_globals = globals;
        self.prev_pgpgout = pgpgout;
        self.last_sample = Instant::now();
        Ok(())
    }

    fn sample(&mut self) -> Result<Option<TickSnapshot>> {
        let now = Instant::now();
        let interval = (now - self.last_sample).as_secs_f64();
        if interval < 0.02 {
            return Ok(None);
        }
        self.last_sample = now;
        self.tick = self.tick.saturating_add(1);
        let tick_id = self.tick;

        // --- global counters ------------------------------------------------
        let globals = self.read_globals()?;
        let pgpgout = self.read_pgpgout().unwrap_or(self.prev_pgpgout);
        let prev = self.prev_globals;
        self.prev_globals = globals;
        let pgpgout_delta = pgpgout.saturating_sub(self.prev_pgpgout);
        self.prev_pgpgout = pgpgout;

        let total_d = globals.cpu.total.saturating_sub(prev.cpu.total);
        let idle_d = globals.cpu.idle.saturating_sub(prev.cpu.idle);
        let iowait_d = globals.cpu.iowait.saturating_sub(prev.cpu.iowait);
        let user_d = globals.cpu.user.saturating_sub(prev.cpu.user);
        let nice_d = globals.cpu.nice.saturating_sub(prev.cpu.nice);
        let system_d = globals.cpu.system.saturating_sub(prev.cpu.system);
        let irq_d = globals.cpu.irq.saturating_sub(prev.cpu.irq);
        let softirq_d = globals.cpu.softirq.saturating_sub(prev.cpu.softirq);
        let steal_d = globals.cpu.steal.saturating_sub(prev.cpu.steal);
        let ctxt_delta = globals.ctxt.saturating_sub(prev.ctxt);
        let forks_delta = globals.forks.saturating_sub(prev.forks);

        let pct = |delta: u64| -> f64 {
            if total_d == 0 {
                0.0
            } else {
                delta as f64 * 100.0 / total_d as f64
            }
        };
        // iowait is included in "busy" so a blocked-on-disk tick shows up as a
        // spike that the I/O attribution rule can explain.
        let busy_d = total_d.saturating_sub(idle_d.min(total_d));
        let total_cpu = if total_d == 0 {
            0.0
        } else {
            busy_d as f64 * 100.0 / total_d as f64
        };

        // --- per-process scan ----------------------------------------------
        let mut procs: Vec<ProcSample> = Vec::with_capacity(256);
        let mut seen: HashSet<u32> = HashSet::with_capacity(512);
        match fs::read_dir("/proc") {
            Ok(dir) => {
                for entry in dir.flatten() {
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else { continue };
                    let Ok(pid) = name.parse::<u32>() else { continue };
                    if pid == 0 {
                        continue;
                    }
                    seen.insert(pid);
                    if let Some(sample) = self.sample_proc(pid, total_d, tick_id) {
                        procs.push(sample);
                    }
                }
            }
            Err(err) => {
                return Err(anyhow!("read /proc: {err}"));
            }
        }
        // Forget PIDs that vanished so PID reuse starts a fresh delta baseline.
        self.prev_procs.retain(|pid, _| seen.contains(pid));

        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        Ok(Some(TickSnapshot {
            tick: tick_id,
            timestamp_ms,
            total_cpu,
            user: pct(user_d),
            nice: pct(nice_d),
            system: pct(system_d),
            idle: pct(idle_d),
            iowait: pct(iowait_d),
            irq: pct(irq_d),
            softirq: pct(softirq_d),
            steal: pct(steal_d),
            ctxt_delta,
            forks_delta,
            pgpgout_delta,
            procs,
            interval_secs: interval.max(0.001),
        }))
    }

    fn sample_proc(&mut self, pid: u32, total_d: u64, tick: u64) -> Option<ProcSample> {
        let stat_path = format!("/proc/{pid}/stat");
        read_string(&stat_path, &mut self.buf_stat).ok()?;
        let stat = parse_stat(&self.buf_stat)?;

        let status_path = format!("/proc/{pid}/status");
        let (vol, nonvol) = match read_string(&status_path, &mut self.buf_status) {
            Ok(()) => parse_status(&self.buf_status),
            // ENOENT / ESRCH: process exited mid-scan. Keep stat data but no
            // context-switch delta; it is still a valid (short-lived) sample.
            Err(_) => (0, 0),
        };

        let prev = self.prev_procs.get(&pid).copied();
        let (delta_user, delta_sys, delta_vol, delta_nonvol, age_ticks) = match prev {
            Some(p) => {
                let du = stat.utime.saturating_sub(p.utime);
                let ds = stat.stime.saturating_sub(p.stime);
                (
                    du,
                    ds,
                    vol.saturating_sub(p.vol),
                    nonvol.saturating_sub(p.nonvol),
                    // PIDs primed at startup (first_tick == 0) already existed
                    // before whytop; treat them as old rather than "short-lived".
                    if p.first_tick == 0 {
                        10_000
                    } else {
                        tick.saturating_sub(p.first_tick)
                    },
                )
            }
            None => (0, 0, 0, 0, 0),
        };
        let delta_jiffies = delta_user.saturating_add(delta_sys);

        let first_tick = prev.map(|p| p.first_tick).unwrap_or(tick);
        self.prev_procs.insert(
            pid,
            ProcPrev {
                utime: stat.utime,
                stime: stat.stime,
                vol,
                nonvol,
                first_tick,
            },
        );

        // Skip fully idle survivors to keep the ring buffer small. New PIDs are
        // kept for their first few ticks even at 0% because a fork storm shows
        // up as a population of very young processes.
        let keep = delta_jiffies > 0
            || delta_vol > 0
            || delta_nonvol > 0
            || age_ticks <= 2;
        if !keep {
            return None;
        }

        let pct = |delta: u64| -> f64 {
            if total_d == 0 {
                0.0
            } else {
                delta as f64 * 100.0 / total_d as f64
            }
        };
        let cpu_pct = pct(delta_jiffies);
        let user_pct = pct(delta_user);
        let sys_pct = pct(delta_sys);

        let cmdline = self.read_cmdline(pid, &stat.comm);

        Some(ProcSample {
            pid,
            comm: stat.comm,
            cmdline,
            cpu_pct,
            user_pct,
            sys_pct,
            vol_csw: delta_vol,
            nonvol_csw: delta_nonvol,
            age_ticks,
        })
    }

    /// Copy the command line now, while the process still exists, so it is
    /// preserved in history even if the PID exits right after spiking.
    fn read_cmdline(&mut self, pid: u32, comm: &str) -> String {
        self.buf_bytes.clear();
        let path = format!("/proc/{pid}/cmdline");
        let Ok(mut file) = File::open(&path) else {
            return comm.to_string();
        };
        if file.read_to_end(&mut self.buf_bytes).is_err() || self.buf_bytes.is_empty() {
            return comm.to_string();
        }
        let raw = String::from_utf8_lossy(&self.buf_bytes);

        let mut cleaned = String::with_capacity(raw.len().min(192));
        for ch in raw.chars() {
            if cleaned.len() >= 160 {
                break;
            }
            if ch == '\0' || ch.is_control() {
                if !cleaned.ends_with(' ') {
                    cleaned.push(' ');
                }
            } else {
                cleaned.push(ch);
            }
        }
        let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() {
            comm.to_string()
        } else {
            cleaned
        }
    }

    fn read_proc_counters(&mut self, pid: u32) -> Option<(u64, u64, u64, u64)> {
        let stat_path = format!("/proc/{pid}/stat");
        read_string(&stat_path, &mut self.buf_stat).ok()?;
        let stat = parse_stat(&self.buf_stat)?;
        let status_path = format!("/proc/{pid}/status");
        let (vol, nonvol) = match read_string(&status_path, &mut self.buf_status) {
            Ok(()) => parse_status(&self.buf_status),
            Err(_) => (0, 0),
        };
        Some((stat.utime, stat.stime, vol, nonvol))
    }

    fn read_globals(&mut self) -> Result<Globals> {
        read_string("/proc/stat", &mut self.buf_global).context("read /proc/stat")?;
        parse_globals(&self.buf_global).ok_or_else(|| anyhow!("malformed /proc/stat"))
    }

    fn read_pgpgout(&mut self) -> Result<u64> {
        read_string("/proc/vmstat", &mut self.buf_vmstat).context("read /proc/vmstat")?;
        parse_pgpgout(&self.buf_vmstat).ok_or_else(|| anyhow!("pgpgout missing from /proc/vmstat"))
    }
}

fn read_string(path: &str, buf: &mut String) -> std::io::Result<()> {
    buf.clear();
    let mut file = File::open(path)?;
    file.read_to_string(buf)?;
    Ok(())
}

fn parse_globals(text: &str) -> Option<Globals> {
    let mut globals = Globals::default();
    let mut found_cpu = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("cpu ") {
            let fields: Vec<u64> = rest
                .split_whitespace()
                .take(8)
                .filter_map(|v| v.parse::<u64>().ok())
                .collect();
            if fields.len() < 8 {
                return None;
            }
            let total: u64 = fields.iter().sum();
            globals.cpu = CpuJiffies {
                user: fields[0],
                nice: fields[1],
                system: fields[2],
                idle: fields[3],
                iowait: fields[4],
                irq: fields[5],
                softirq: fields[6],
                steal: fields[7],
                total,
            };
            found_cpu = true;
        } else if let Some(rest) = line.strip_prefix("ctxt ") {
            globals.ctxt = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("processes ") {
            globals.forks = rest.trim().parse().unwrap_or(0);
        }
    }
    found_cpu.then_some(globals)
}

fn parse_pgpgout(text: &str) -> Option<u64> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("pgpgout") {
            return parts.next().and_then(|v| v.parse().ok());
        }
    }
    None
}

struct StatInfo {
    comm: String,
    utime: u64,
    stime: u64,
}

/// Parse `/proc/[pid]/stat`. The comm field is wrapped in parentheses and may
/// itself contain spaces/parentheses, so everything after the *final* `)` is
/// tokenized. Field 3 (`state`) then becomes token 0; utime/stime are tokens
/// 11 and 12.
fn parse_stat(text: &str) -> Option<StatInfo> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = sanitize_comm(&text[open + 1..close]);
    let rest = text.get(close + 1..)?;
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 13 {
        return None;
    }
    let utime: u64 = tokens[11].parse().ok()?;
    let stime: u64 = tokens[12].parse().ok()?;
    Some(StatInfo { comm, utime, stime })
}

fn parse_status(text: &str) -> (u64, u64) {
    let mut vol = 0;
    let mut nonvol = 0;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            vol = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
            nonvol = rest.trim().parse().unwrap_or(0);
        }
    }
    (vol, nonvol)
}

fn sanitize_comm(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    for ch in raw.chars() {
        if out.chars().count() >= 48 {
            break;
        }
        out.push(if ch.is_control() { ' ' } else { ch });
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "?".to_string()
    } else {
        trimmed.to_string()
    }
}
