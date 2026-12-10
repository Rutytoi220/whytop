# whytop

`whytop` is a lightweight, deterministic Linux system monitor that answers the
question normal `top` clones leave open: **why did CPU just spike?**

It samples `/proc` directly at 10 Hz, keeps 30 seconds of history, and runs a
pure signal-processing engine over it:

- **Sliding-median detrending** (21-tick window) separates real spikes from the
  shifting background load.
- **Normalized autocorrelation** over lags 5–150 ticks (0.5–15 s) detects
  periodic acceptance loops, timer callbacks, and GC wakeups.
- **Deterministic causal attribution** ranks per-PID marginal CPU deltas and
  fingerprints kernel dirty-page writeback (`kworker` + `pgpgout`), iowait
  bottlenecks, fork/exec storms, softirq bursts, periodic timer wakeups,
  compute-bound bursts, and multi-process contention.

There is no LLM, no network access, and no `sysinfo` wrapper — only `ratatui`,
`crossterm`, and `anyhow`.

## Install

One-line install on Linux (static musl release when available, source build
fallback via cargo):

```sh
curl -fsSL https://raw.githubusercontent.com/Rutytoi220/whytop/main/install.sh | sh
```

The installer places the binary in `~/.local/bin` and prints a `PATH` hint if
that directory is not already on your `PATH`. Overrides:

```sh
WHYTOP_INSTALL_DIR="$HOME/bin" \
  curl -fsSL https://raw.githubusercontent.com/Rutytoi220/whytop/main/install.sh | sh

WHYTOP_REPO=owner/fork \
  curl -fsSL https://raw.githubusercontent.com/owner/fork/main/install.sh | sh
```

Or install directly with Cargo (requires a Rust toolchain):

```sh
cargo install --git https://github.com/Rutytoi220/whytop
```

## Build & run

```sh
cargo build --release
./target/release/whytop
```

Requires Linux (`/proc`). Release profile uses LTO and `panic = "abort"`; a
panic hook plus a `Drop` guard still restores the terminal.

## CLI

```sh
whytop --version   # whytop <version>, exits 0 (works without a TTY)
whytop --help      # usage, options, keybindings, diagnostics
```

`-V` and `-h` are also supported. No flags enter the TUI.

## Controls

| Input | Action |
| --- | --- |
| `q` / `Ctrl+C` | Quit |
| `Space` | Toggle live follow / paused inspection |
| `←` / `→`, `h` / `l` / `;` | Move cursor 1 tick (100 ms) |
| `Shift+←` / `Shift+→`, `H` / `L` | Jump 10 ticks (1 s) |
| `p` / `n` | Jump to previous / next spike peak (residual > 8%) |
| Mouse left-click on timeline | Inspect that tick and pause live follow |
| Mouse wheel over timeline | Move cursor 5 ticks |

## Metrics

- CPU percentages are deltas of `/proc/stat` jiffies normalized so 100% means
  all logical cores busy. Per-process percentages divide by the aggregate
  global jiffy delta, so no `CLK_TCK`/`HZ` guess is needed.
- `iowait` counts toward the busy total so blocked-on-I/O ticks appear as
  spikes and can be explained by the I/O rule.
- Per-process deltas come from `utime + stime`; voluntary/nonvoluntary context
  switches come from `/proc/[pid]/status`.
- `pgpgout` deltas come from `/proc/vmstat`; `ctxt` and `processes` deltas come
  from `/proc/stat`.
- `/proc/[pid]/stat` is parsed after the **last** `)`, so names such as
  `(Web Content)` and `(kworker/0:1-events)` are handled correctly.
- Command lines are sanitized, truncated, and copied **at sample time** so
  short-lived processes remain identifiable in history.

## Tests

```sh
cargo test
```

`src/analyzer.rs` contains synthetic-telemetry tests for 3.0 s periodicity,
culprit attribution, fork storms, writeback, iowait, softirq, compute-bound
bursts, and flat/noisy input. `tests/sampler_smoke.rs` checks that the real
`/proc` sampler achieves ~10 Hz and produces valid snapshots.
