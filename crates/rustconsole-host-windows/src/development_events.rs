//! Timestamped stream events for the development host, so a lab run can tell why the host sent a
//! keyframe, abandoned a frame, or changed the bitrate.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const REPORT: &str = r"C:\ProgramData\RustConsole\development-events.txt";

static LOG: OnceLock<Mutex<(Instant, Option<File>)>> = OnceLock::new();

/// Starts a new report for a new session.
pub fn start_session() {
    let file = File::create(REPORT).ok();
    let log = LOG.get_or_init(|| Mutex::new((Instant::now(), None)));
    *log.lock().unwrap_or_else(|error| error.into_inner()) = (Instant::now(), file);
}

pub fn record(message: std::fmt::Arguments<'_>) {
    let Some(log) = LOG.get() else { return };
    let mut log = log.lock().unwrap_or_else(|error| error.into_inner());
    let elapsed = log.0.elapsed().as_secs_f64();
    if let Some(file) = log.1.as_mut() {
        let _ = writeln!(file, "{elapsed:9.3} {message}");
    }
}
