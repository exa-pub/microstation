//! A `log` backend for the simulation: every line is stamped with simulated time and kept per
//! thread (so a script can wait for it); with `STATION_LOG=1` in the environment, or after
//! `init_logger(true)`, lines are also printed to stderr.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

static ECHO: AtomicBool = AtomicBool::new(false);

struct SimLogger;

impl log::Log for SimLogger {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.level() <= log::Level::Info
    }

    fn log(&self, r: &log::Record<'_>) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let t = crate::now_micros();
        let line = format!(
            "{:5}.{:03} {:5} {}",
            t / 1_000_000,
            t / 1000 % 1000,
            r.level(),
            r.args()
        );
        if ECHO.load(Ordering::Relaxed) {
            eprintln!("{line}");
        }
        LINES.with(|l| l.borrow_mut().push(line));
    }

    fn flush(&self) {}
}

/// Install the logger (idempotent). `echo`: also print to stderr.
pub fn init_logger(echo: bool) {
    static LOGGER: SimLogger = SimLogger;
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
    if echo || std::env::var_os("STATION_LOG").is_some() {
        ECHO.store(true, Ordering::Relaxed);
    }
}

/// The log lines of this thread so far.
pub fn log_lines() -> Vec<String> {
    LINES.with(|l| l.borrow().clone())
}

/// Take (and clear) the log lines of this thread.
pub fn take_log() -> Vec<String> {
    LINES.with(|l| std::mem::take(&mut *l.borrow_mut()))
}
