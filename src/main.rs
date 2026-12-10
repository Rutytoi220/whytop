//! whytop - deterministic, zero-LLM root-cause CPU monitor.
//!
//! Parses /proc directly at 10 Hz, keeps a 30 s ring buffer, and renders a
//! btop-style TUI. The sampler runs on its own thread; the UI polls input at
//! 20 Hz for smooth navigation.

mod analyzer;
mod sampler;
mod ui;

use std::env;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use crossterm::cursor;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

type Term = Terminal<CrosstermBackend<io::Stdout>>;

fn main() -> Result<()> {
    handle_cli();

    let state = Arc::new(RwLock::new(sampler::AppState::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let handle = sampler::spawn(state.clone(), stop.clone())
        .context("failed to start /proc sampler")?;

    install_panic_hook();

    let mut terminal = match init_terminal() {
        Ok(terminal) => terminal,
        Err(err) => {
            stop.store(true, Ordering::SeqCst);
            let _ = handle.join();
            return Err(err);
        }
    };

    // Drop guard restores raw mode / alternate screen on normal exit, error,
    // or panic (the panic hook above also restores before printing).
    let _guard = TerminalGuard;

    let mut app = ui::App::new(state);
    let result = app.run(&mut terminal);

    stop.store(true, Ordering::SeqCst);
    let _ = handle.join();
    result
}

/// Handle CLI flags before touching the terminal so `install.sh` and CI can
/// probe the binary without a TTY. No external argument parser is needed.
fn handle_cli() {
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "-V" | "--version" => {
                println!("whytop {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => {
                eprintln!("whytop: unknown option `{other}`");
                eprintln!("Try `whytop --help` for usage.");
                std::process::exit(2);
            }
        }
    }
}

fn print_help() {
    println!("whytop {}", env!("CARGO_PKG_VERSION"));
    println!("Deterministic, zero-LLM Linux CPU-spike root-cause monitor.");
    println!();
    println!("USAGE:");
    println!("    whytop [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("    -h, --help       Print this help and exit");
    println!("    -V, --version    Print version and exit");
    println!();
    println!("KEYBINDINGS:");
    println!("    q / Ctrl+C        Quit");
    println!("    Space             Toggle live follow / paused inspection");
    println!("    Left/Right, h/l/; Move cursor 1 tick (100 ms)");
    println!("    Shift+Left/Right  Move cursor 10 ticks (1 s)");
    println!("    H / L             Move cursor 10 ticks (1 s)");
    println!("    p / n             Previous / next spike peak (residual > 8%)");
    println!("    Mouse click       Inspect clicked timeline tick (pauses live)");
    println!("    Mouse wheel       Move cursor 5 ticks");
    println!();
    println!("DIAGNOSTICS:");
    println!("    Kernel dirty-page writeback, storage I/O wait, fork/exec storms,");
    println!("    network/driver softirq bursts, periodic timer/event-loop cycles");
    println!("    (autocorrelation), compute-bound bursts, and multi-process contention.");
    println!();
    println!("Requires Linux: all telemetry is read directly from /proc at 10 Hz.");
}


fn init_terminal() -> Result<Term> {
    enable_raw_mode().context("enable raw mode")?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        cursor::Hide
    ) {
        let _ = disable_raw_mode();
        return Err(err).context("enter alternate screen");
    }
    let backend = CrosstermBackend::new(stdout);
    match Terminal::new(backend) {
        Ok(terminal) => Ok(terminal),
        Err(err) => {
            restore_terminal();
            Err(err).context("create terminal")
        }
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(
        stdout,
        LeaveAlternateScreen,
        DisableMouseCapture,
        cursor::Show
    );
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}
