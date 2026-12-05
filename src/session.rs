//! Sessions: a command and its display, which outlive the ssh connection.
//!
//! wldk is not tied to any desktop. A session is a virtual monitor,
//! `wldk __monitor` (the `wldk-monitor` crate in `monitor/`): a headless kiosk
//! compositor with nothing of its own on screen (main windows fill the
//! output, dialogs float). Inside it runs whatever command the user gave:
//! `sway`, `startplasma-wayland`, an X11 desktop under `--x11`, a single app.
//! wldk captures and drives the monitor; the command never knows. The session
//! ends when the launcher does.
//!
//! ```text
//! wldk __monitor -- ...         headless; capture, input and size go here
//!  +- wldk __launch DIR         writes DIR/env, starts Xwayland for --x11
//!      +- COMMAND...           an app or a desktop
//! ```
//!
//! State lives in `$XDG_RUNTIME_DIR/wldk/<session>/`: the monitor's pid, the
//! command, `env`, which the launcher writes once the monitor is up
//! (that is how we learn the socket name, which the monitor picks), and an
//! `attached.<pid>` for each wldk attached. The
//! logs live in `$TMPDIR/wldk-<uid>/<session>/`, as zellij's do, where they
//! outlive the session and a logout: `wldk.log` (the monitor, the launcher,
//! Xwayland) and `command.log` (what the command writes).

use anyhow::{anyhow, bail, Context, Result};
use rustix::process::{Pid, Signal};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};
use std::time::{Duration, Instant, SystemTime};

pub struct Paths {
    pub runtime: PathBuf,
    pub dir: PathBuf,
    logs: PathBuf,
}

impl Paths {
    pub fn new(session: &str) -> Result<Paths> {
        if !valid_name(session) {
            bail!("session name must be [A-Za-z0-9_-]+, got {session:?}");
        }
        let runtime = runtime_dir()?;
        let dir = runtime.join("wldk").join(session);
        let uid = rustix::process::getuid().as_raw();
        let logs = std::env::temp_dir()
            .join(format!("wldk-{uid}"))
            .join(session);
        Ok(Paths { runtime, dir, logs })
    }
    fn env(&self) -> PathBuf {
        self.dir.join("env")
    }
    fn pid(&self) -> PathBuf {
        self.dir.join("pid")
    }
    fn command(&self) -> PathBuf {
        self.dir.join("command")
    }
    pub fn wldk_log(&self) -> PathBuf {
        self.logs.join("wldk.log")
    }
    pub fn command_log(&self) -> PathBuf {
        self.logs.join("command.log")
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`, else a private dir in /tmp.
pub fn runtime_dir() -> Result<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if owned_private(&d) {
            return Ok(d);
        }
    }
    let run = PathBuf::from(format!("/run/user/{uid}"));
    if owned_private(&run) {
        return Ok(run);
    }
    let tmp = PathBuf::from(format!("/tmp/wldk-runtime-{uid}"));
    make_private(&tmp)?;
    Ok(tmp)
}

/// A directory of ours that no one else can enter.
fn owned_private(p: &Path) -> bool {
    let uid = rustix::process::getuid().as_raw();
    fs::metadata(p)
        .map(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
        .unwrap_or(false)
}

/// Create `p` (0700), or find it there; in /tmp anyone may have created it
/// first, so either way it must then be ours and private, and not a link
/// (to a private directory of ours, such as ~/.ssh).
fn make_private(p: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", p.display())),
    }
    let link = fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if link || !owned_private(p) {
        bail!(
            "{} is not a private directory owned by uid {}",
            p.display(),
            rustix::process::getuid().as_raw()
        );
    }
    Ok(())
}

/// What a session runs, as typed after `--`: one app or a whole desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    /// Run it on an Xwayland of its own (an X11 app or desktop).
    pub x11: bool,
}

impl Command {
    /// Arguments cannot contain NUL, so NUL separates them. The first field
    /// is the display it needs: x11 or wayland.
    fn encode(&self) -> String {
        let mut s = String::from(if self.x11 { "x11" } else { "wayland" });
        for a in &self.argv {
            s.push('\0');
            s.push_str(a);
        }
        s
    }

    fn decode(s: &str) -> Option<Command> {
        let mut it = s.split('\0');
        let x11 = match it.next()? {
            "x11" => true,
            "wayland" => false,
            _ => return None,
        };
        let argv: Vec<String> = it.map(str::to_string).collect();
        (!argv.is_empty()).then_some(Command { argv, x11 })
    }
}

impl fmt::Display for Command {
    /// As it would be typed: `--x11 -- startxfce4`.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.x11 {
            f.write_str("--x11 ")?;
        }
        f.write_str("--")?;
        for a in &self.argv {
            write!(f, " {}", sh_quote(a))?;
        }
        Ok(())
    }
}

pub struct Running {
    pub pid: i32,
    /// Absolute path of the virtual monitor's Wayland socket.
    pub socket: PathBuf,
    /// The X display the command got, if any.
    pub display: Option<String>,
    pub command: Command,
}

/// Is `pid` this session's virtual monitor? A pid file outlives its process,
/// and the number may since belong to something else that must never be
/// signalled: ours was started with this session's directory in its
/// environment.
fn alive(pid: i32, paths: &Paths) -> bool {
    let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let mut want = SESSION_VAR.as_bytes().to_vec();
    want.push(b'=');
    want.extend_from_slice(paths.dir.as_os_str().as_encoded_bytes());
    environ.split(|&b| b == 0).any(|v| v == want)
}

/// Marks a session's virtual monitor (see `alive`).
const SESSION_VAR: &str = "WLDK_SESSION_DIR";

fn read_pid(paths: &Paths) -> Option<i32> {
    fs::read_to_string(paths.pid()).ok()?.trim().parse().ok()
}

/// The session, if it is running.
pub fn find(paths: &Paths) -> Option<Running> {
    let pid = read_pid(paths).filter(|&p| alive(p, paths))?;
    let env = fs::read_to_string(paths.env()).ok()?;
    let var = |k: &str| {
        env.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let socket = PathBuf::from(var("XDG_RUNTIME_DIR")?).join(var("WAYLAND_DISPLAY")?);
    let command = Command::decode(&fs::read_to_string(paths.command()).ok()?)?;
    socket.exists().then(|| Running {
        pid,
        socket,
        display: var("DISPLAY"),
        command,
    })
}

/// When the session started (its pid file was written).
pub fn started(paths: &Paths) -> Option<SystemTime> {
    fs::metadata(paths.pid()).ok()?.modified().ok()
}

/// Marks this wldk attached to the session for as long as it lives: a lock
/// on `attached.<pid>`, which the kernel drops with the process however it
/// ends. The file goes when this does.
pub struct Attached {
    path: PathBuf,
    _lock: fs::File,
}

impl Attached {
    pub fn new(paths: &Paths) -> Result<Attached> {
        let path = paths.dir.join(format!("attached.{}", process::id()));
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
        Ok(Attached { path, _lock: lock })
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The wldks attached to the session (see `Attached`): their pids, and
/// since when.
pub fn attached(paths: &Paths) -> Vec<(u32, SystemTime)> {
    let mut out = Vec::new();
    for e in fs::read_dir(&paths.dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("attached."))
            .and_then(|p| p.parse().ok())
        else {
            continue;
        };
        let Ok(f) = fs::File::open(e.path()) else {
            continue;
        };
        // Held: its wldk lives. Free: one that died without cleaning up.
        let held =
            rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockShared).is_err();
        if let (true, Ok(since)) = (held, f.metadata().and_then(|m| m.modified())) {
            out.push((pid, since));
        }
    }
    out.sort();
    out
}

/// Every running session, by name.
pub fn list() -> Result<Vec<(String, Running)>> {
    let root = runtime_dir()?.join("wldk");
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return Ok(out);
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !valid_name(&name) {
            continue;
        }
        if let Some(r) = find(&Paths::new(&name)?) {
            out.push((name, r));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Start the session and wait until it is up. If it is already running,
/// that one is returned: the caller compares commands.
pub fn start(paths: &Paths, command: &Command) -> Result<Running> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.dir)?;
    // Two first attaches at once must not start the session twice: the
    // second waits here, then finds the first one's.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(paths.dir.join("lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
    if let Some(r) = find(paths) {
        return Ok(r);
    }
    for f in [paths.env(), paths.pid()] {
        let _ = fs::remove_file(f);
    }
    write_private(&paths.command(), &command.encode())?;

    make_private(paths.logs.parent().expect("wldk-<uid>/<session>"))?;
    make_private(&paths.logs)?;
    let open_log = |p: PathBuf| {
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(p)
    };
    let log = open_log(paths.wldk_log())?;
    // Emptied here, so that a failed start never shows an old one.
    open_log(paths.command_log())?;
    let exe = std::env::current_exe().context("finding wldk's own executable")?;
    let mut launch = vec![
        exe.to_string_lossy().into_owned(),
        "__launch".into(),
        paths.dir.to_string_lossy().into_owned(),
        paths.command_log().to_string_lossy().into_owned(),
    ];
    if command.x11 {
        launch.push("--x11".into());
    }
    launch.push("--".into());
    launch.extend(command.argv.iter().cloned());
    let mut cmd = process::Command::new(&exe);
    cmd.arg("__monitor").arg("--").args(&launch);
    // The desktop around us, if any, is not the one inside.
    for k in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "SWAYSOCK",
        "I3SOCK",
        "XDG_CURRENT_DESKTOP",
    ] {
        cmd.env_remove(k);
    }
    cmd.env(SESSION_VAR, &paths.dir)
        .env("XDG_RUNTIME_DIR", &paths.runtime)
        .env(
            "XDG_SESSION_TYPE",
            if command.x11 { "x11" } else { "wayland" },
        );
    if ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .all(|k| std::env::var_os(k).is_none_or(|v| v.is_empty()))
    {
        // No locale at all means "C", and programs in the session then
        // complain or fall back to UTF-8 anyway.
        cmd.env("LANG", "C.UTF-8");
    }
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // The session outlives wldk, so it gets stdin, stdout and stderr and none
    // of the fds wldk inherited from whoever ran it. Those would stay open as
    // long as the session runs: a lock stays held, and whatever waits for a
    // pipe or socket to close waits as long. (`nix shell`, for one, leaks a
    // socket to its crash reporter, which then keeps ssh from returning.)
    for e in fs::read_dir("/proc/self/fd")? {
        if let Some(fd) = e?.file_name().to_str().and_then(|s| s.parse().ok()) {
            if fd > 2 {
                // SAFETY: listed just now, so open; only its flags change.
                let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
                let _ = rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC);
            }
        }
    }
    // A session (and process group) of its own: the ssh session's SIGHUP
    // does not reach it, and `stop` can signal the whole session at once.
    // SAFETY: setsid is async-signal-safe and touches no memory the child
    // shares with the parent.
    unsafe {
        cmd.pre_exec(|| rustix::process::setsid().map(drop).map_err(Into::into));
    }
    let mut child = cmd.spawn().context("starting the virtual monitor")?;
    let pid = child.id() as i32;
    write_private(&paths.pid(), &format!("{pid}\n"))?;

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait()? {
            bail!(
                "the session ended during startup ({status}){}",
                logs_tail(paths)
            );
        }
        if let Some(r) = find(paths) {
            return Ok(r);
        }
        if Instant::now() > deadline {
            let _ = rustix::process::kill_process_group(Pid::from_raw(pid).unwrap(), Signal::TERM);
            bail!(
                "the session did not come up within 20 s{}",
                logs_tail(paths)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stop the session: the whole process group, so the command goes too.
/// Returns false if it was not running.
pub fn stop(paths: &Paths) -> Result<bool> {
    let pid = read_pid(paths).filter(|&p| alive(p, paths));
    if let Some(pid) = pid {
        let group = Pid::from_raw(pid).ok_or_else(|| anyhow!("bad pid {pid}"))?;
        let gone = || rustix::process::test_kill_process_group(group).is_err();
        rustix::process::kill_process_group(group, Signal::TERM)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !gone() {
            let _ = rustix::process::kill_process_group(group, Signal::KILL);
        }
    }
    for f in [paths.env(), paths.pid()] {
        let _ = fs::remove_file(f);
    }
    Ok(pid.is_some())
}

/// Inside the virtual monitor: start the command and wait for it. Returns
/// its exit code; the monitor then exits, and so the session ends.
pub fn launch(dir: &Path, log: &Path, x11: bool, command: &[String]) -> Result<i32> {
    crate::app::hold_seat()?;
    let (xwayland, display) = if x11 {
        let (child, d) = start_xwayland()?;
        (Some(child), Some(d))
    } else {
        (None, None)
    };
    let log = fs::OpenOptions::new()
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    let mut cmd = process::Command::new(&command[0]);
    cmd.args(&command[1..]).stdout(log.try_clone()?).stderr(log);
    // Ours, not the command's.
    cmd.env_remove(SESSION_VAR);
    if let Some(d) = &display {
        cmd.env("DISPLAY", d);
    }
    if x11 {
        // Under --x11 the command must see only its X server: GTK and Qt pick
        // Wayland whenever they can, and would talk to the monitor instead.
        // Unset is not enough (libwayland then tries wayland-0, often the
        // monitor's), so point it somewhere no socket can ever be.
        cmd.env("WAYLAND_DISPLAY", "/dev/null/no-wayland-in-an-x11-session")
            .env_remove("WAYLAND_SOCKET");
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("cannot run {:?}", command[0]))?;

    // Only now that the command runs: wldk attaches once this file exists.
    let var = |k| std::env::var(k).unwrap_or_default();
    let mut env = format!(
        "WAYLAND_DISPLAY={}\nXDG_RUNTIME_DIR={}\n",
        var("WAYLAND_DISPLAY"),
        var("XDG_RUNTIME_DIR")
    );
    if let Some(d) = &display {
        env.push_str(&format!("DISPLAY={d}\n"));
    }
    write_private(&dir.join("env"), &env)?;

    let status = child.wait()?;
    eprintln!("wldk: the command exited ({status})");
    if let Some(mut x) = xwayland {
        let _ = rustix::process::kill_process(Pid::from_raw(x.id() as i32).unwrap(), Signal::TERM);
        let _ = x.wait();
    }
    // Whatever the command left in the session (a daemon it started, a
    // forked child that hung) would outlive it, and `stop` has nothing to
    // stop once the monitor is gone. The session ends here, so end it all.
    end_group();
    Ok(status.code().unwrap_or(1))
}

/// Stop the rest of our process group, the session, but for us and the
/// monitor (our parent): TERM, then KILL whatever is still there.
fn end_group() {
    use rustix::process::{getpgrp, getpid, getppid, kill_process};
    let keep = [Some(getpid()), getppid()];
    let group = getpgrp();
    let others = || -> Vec<Pid> {
        let Ok(dir) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.filter_map(|e| {
            let pid = Pid::from_raw(e.ok()?.file_name().to_str()?.parse().ok()?)?;
            let stat = fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero())).ok()?;
            // "pid (comm) state ppid pgrp ...": comm may hold anything.
            let mut f = stat.get(stat.rfind(')')? + 2..)?.split(' ');
            let (state, pgrp) = (f.next()?, f.nth(1)?.parse::<i32>().ok()?);
            (pgrp == group.as_raw_nonzero().get() && state != "Z" && !keep.contains(&Some(pid)))
                .then_some(pid)
        })
        .collect()
    };
    for (signal, grace) in [(Signal::TERM, 2), (Signal::KILL, 0)] {
        let left = others();
        if left.is_empty() {
            return;
        }
        if grace > 0 {
            eprintln!(
                "wldk: ending {} process(es) the command left behind",
                left.len()
            );
        }
        for pid in left {
            let _ = kill_process(pid, signal);
        }
        let deadline = Instant::now() + Duration::from_secs(grace);
        while Instant::now() < deadline && !others().is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A rootful Xwayland: the X screen a command under --x11 runs on. Returns
/// it and its display name.
fn start_xwayland() -> Result<(std::process::Child, String)> {
    // Xwayland picks a free display number and writes it to this pipe.
    let (r, w) = rustix::pipe::pipe()?;
    rustix::io::fcntl_setfd(&r, rustix::io::FdFlags::CLOEXEC)?;
    // Not -fullscreen: a fullscreen Xwayland keeps its X screen (640x480 by
    // default) and scales it to the output. A windowed one resizes its X
    // screen to each configure, and the monitor keeps it maximized, so the X
    // screen follows the pane pixel for pixel.
    let child = process::Command::new("Xwayland")
        .args(["-nolisten", "tcp", "-displayfd"])
        .arg(w.as_raw_fd().to_string())
        .spawn()
        .context("starting Xwayland (is it on PATH?)")?;
    drop(w);
    let mut r = fs::File::from(r);
    let mut buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !buf.contains(&b'\n') {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("Xwayland did not report its display within 15 s");
        }
        let ts = rustix::time::Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        let mut fds = [rustix::event::PollFd::new(&r, rustix::event::PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&ts)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
        let mut chunk = [0u8; 32];
        match r.read(&mut chunk) {
            Ok(0) => bail!("Xwayland exited during startup"),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let n: u32 = String::from_utf8_lossy(&buf)
        .trim()
        .parse()
        .context("Xwayland reported a bad display number")?;
    Ok((child, format!(":{n}")))
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn tail(path: &Path, n: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// The end of each log that has anything, for a start that failed: wldk's
/// apart, so that a long command log never hides wldk's reason.
fn logs_tail(paths: &Paths) -> String {
    let mut s = String::new();
    for (whose, path) in [
        ("wldk's", paths.wldk_log()),
        ("the command's", paths.command_log()),
    ] {
        let t = tail(&path, 15);
        if !t.is_empty() {
            s += &format!("\n{whose} log, {}:\n{t}", path.display());
        }
    }
    s
}

/// Quote for a POSIX shell, only when needed.
pub fn sh_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_roundtrip_and_display() {
        let d = Command {
            argv: vec![
                "dbus-run-session".into(),
                "start plasma".into(),
                "it's".into(),
            ],
            x11: false,
        };
        assert_eq!(Command::decode(&d.encode()), Some(d.clone()));
        assert_eq!(
            d.to_string(),
            r#"-- dbus-run-session 'start plasma' 'it'\''s'"#
        );
        let x = Command {
            argv: vec!["startxfce4".into()],
            x11: true,
        };
        assert_eq!(Command::decode(&x.encode()), Some(x.clone()));
        assert_eq!(x.to_string(), "--x11 -- startxfce4");
        assert_eq!(Command::decode("wayland bogus\0sway"), None);
        assert_eq!(Command::decode("wayland"), None);
        assert_eq!(Command::decode("bogus\0sway"), None);
    }
}
