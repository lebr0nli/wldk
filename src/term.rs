//! The tty: raw mode, size, and putting everything back.

use anyhow::{Context, Result};
use rustix::termios::{self, OptionalActions, Termios};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Saved {
    termios: Termios,
    /// Escapes that undo what we switched on.
    reset: Vec<u8>,
}

static SAVED: Mutex<Option<Saved>> = Mutex::new(None);

/// Device attributes queries sent with frames and not answered yet: their
/// answers come before the one `restore` waits for.
pub static UNANSWERED: AtomicUsize = AtomicUsize::new(0);

pub fn enter_raw() -> Result<()> {
    let stdin = std::io::stdin();
    let t = termios::tcgetattr(&stdin).context("stdin is not a terminal")?;
    let mut raw = t.clone();
    raw.make_raw();
    termios::tcsetattr(&stdin, OptionalActions::Now, &raw)?;
    *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Saved {
        termios: t,
        reset: Vec::new(),
    });
    install_panic_hook();
    Ok(())
}

/// What `restore` will write before giving the terminal back.
pub fn set_reset(bytes: Vec<u8>) {
    if let Some(s) = SAVED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.reset = bytes;
    }
}

/// Undo everything (idempotent).
pub fn restore() {
    let saved = SAVED.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(s) = saved {
        let mut out = std::io::stdout();
        let _ = out.write_all(&s.reset);
        // What the terminal sent before it read the reset (a mouse move, a
        // key release) is still on its way, and would land in the shell.
        // It answers in order, so once it answers this query all of that
        // has arrived: read and drop input until then.
        let _ = out.write_all(b"\x1b[c");
        let _ = out.flush();
        drain(Duration::from_secs(1));
        let _ = termios::tcsetattr(std::io::stdin(), OptionalActions::Now, &s.termios);
    }
}

/// Drop input until the terminal answers the device attributes query.
fn drain(timeout: Duration) {
    use crate::input::{Event, Parser, Reply};
    use rustix::event::{poll, PollFd, PollFlags};
    let stdin = std::io::stdin();
    let mut parser = Parser::new();
    let end = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let ts = rustix::time::Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => return,
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return,
        }
        let n = match rustix::io::read(&stdin, &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let answers = parser.feed(&buf[..n]).into_iter();
        for _ in answers.filter(|e| *e == Event::Reply(Reply::DeviceAttributes)) {
            if UNANSWERED
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_err()
            {
                return;
            }
        }
    }
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        prev(info);
    }));
}

/// (cols, rows, px_w, px_h) from TIOCGWINSZ; pixels may be 0.
pub fn winsize() -> Result<(u32, u32, u32, u32)> {
    let w = termios::tcgetwinsize(std::io::stdout()).context("TIOCGWINSZ")?;
    Ok((
        w.ws_col as u32,
        w.ws_row as u32,
        w.ws_xpixel as u32,
        w.ws_ypixel as u32,
    ))
}
