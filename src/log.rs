//! A log file. Never the tty: one stray line would scroll the picture.

use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

static LOG: Mutex<Option<(File, Instant)>> = Mutex::new(None);

pub fn open(path: &std::path::Path) -> std::io::Result<()> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some((f, Instant::now()));
    Ok(())
}

pub fn enabled() -> bool {
    LOG.lock().map(|l| l.is_some()).unwrap_or(false)
}

pub fn write(args: std::fmt::Arguments) {
    if let Ok(mut guard) = LOG.lock() {
        if let Some((f, start)) = guard.as_mut() {
            let t = start.elapsed().as_secs_f64();
            let _ = writeln!(f, "[{t:9.3}] {args}");
        }
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        if $crate::log::enabled() {
            $crate::log::write(format_args!($($arg)*))
        }
    };
}
