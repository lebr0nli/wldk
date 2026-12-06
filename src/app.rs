//! The attached session: one thread polls the virtual monitor, the tty and
//! the signals; a writer thread owns stdout so a slow link never stalls
//! input.

use crate::ime::Ime;
use crate::inject::Injector;
use crate::input::{self, Event, Reply};
use crate::render::{self, Damage, Encoder, Frame, Layout, Pane};
use crate::wl::{self, CapState, ConfigResult, ShmBuffer};
use crate::{keymap, log, term};
use anyhow::{anyhow, bail, Context, Result};
use rustix::event::{poll, PollFd, PollFlags};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_seat, wl_shm};
use wayland_client::{Connection, EventQueue, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_wlr::output_management::v1::client::zwlr_output_manager_v1::ZwlrOutputManagerV1;
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;

pub struct Options {
    pub fps: u32,
    pub input: bool,
    pub cursor: bool,
    pub resize: bool,
    /// Output scale; `None` = guess from the cell size.
    pub scale: Option<f64>,
    pub tile: (u32, u32),
    pub level: u32,
    pub force: bool,
    /// The terminal's title while attached.
    pub title: String,
}

/// What the terminal said about itself.
#[derive(Default, Debug)]
struct Caps {
    graphics: bool,
    kitty_keyboard: bool,
    sgr_pixel: bool,
    cell: Option<(u32, u32)>,
    text_area: Option<(u32, u32)>,
    answered: bool,
    /// It answered the device attributes query (as every terminal should).
    device_attributes: bool,
}

/// One write, ending with DA1: every terminal answers DA1, so its reply
/// ends the wait even when the other questions go unanswered.
/// In order: a kitty graphics query, the kitty keyboard flags (`CSI ? u`),
/// whether SGR pixel mouse reports work (DECRQM 1016), the cell size
/// (`CSI 16 t`), the text area in pixels (`CSI 14 t`), DA1.
const PROBE: &[u8] =
    b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[?u\x1b[?1016$p\x1b[16t\x1b[14t\x1b[c";
const CLEAR: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b[2J";
/// Kitty keyboard flags: disambiguate, report event types, report
/// alternate keys, all keys as escapes, associated text.
const KITTY_FLAGS: u32 = 1 | 2 | 4 | 8 | 16;
/// Characters typed between two round trips. A key is ~100 bytes of
/// requests; the client library treats a full socket as a fatal error, so a
/// long paste must let the monitor catch up as it goes.
const TEXT_CHUNK: usize = 64;

/// What the terminal has not shown yet. Each frame goes out with a device
/// attributes query, which the terminal answers once it has read the frame,
/// as it reads everything, in order. Until then the frame is on its way, in
/// the writer, the pty, ssh or the network: a write returning says only
/// that the kernel took it, and on a slow link ssh alone holds seconds of
/// frames. Capture waits while more is on its way than the link delivers in
/// a round trip and a frame (neatvnc's rule), and the monitor gathers what
/// changes meanwhile into the next frame.
struct Flow {
    /// Frames not answered yet: when they went out, and their bytes.
    frames: VecDeque<(Instant, usize)>,
    bytes: usize,
    /// The shortest round trip seen, and the delivery rate (bytes/s).
    min_rtt: Option<Duration>,
    rate: Option<f64>,
    last_answer: Option<Instant>,
}

/// Bytes that may be on their way however slow the link seems: a few small
/// frames (typing) should not wait for each other's answers.
const FLOW_FLOOR: usize = 32 << 10;
/// An answer this late was lost (a reply cut in two can reach the input
/// parser as keys): forget that frame rather than stop for good.
const FLOW_GIVE_UP: Duration = Duration::from_secs(5);

impl Flow {
    fn new() -> Flow {
        Flow {
            frames: VecDeque::new(),
            bytes: 0,
            min_rtt: None,
            rate: None,
            last_answer: None,
        }
    }

    fn sent(&mut self, bytes: usize) {
        self.frames.push_back((Instant::now(), bytes));
        self.bytes += bytes;
        term::UNANSWERED.fetch_add(1, Ordering::Relaxed);
    }

    fn answered(&mut self) {
        let Some((sent, bytes)) = self.forget() else {
            return;
        };
        let now = Instant::now();
        let rtt = now - sent;
        self.min_rtt = Some(self.min_rtt.map_or(rtt, |m| m.min(rtt)));
        // A frame sent while another was on its way started to arrive when
        // that one had: its time is all transfer. One sent onto an idle link
        // also took a round trip, which only underestimates the rate.
        let queued = self.last_answer.is_some_and(|a| a > sent);
        let start = if queued {
            self.last_answer.unwrap_or(sent)
        } else {
            sent
        };
        let sample = bytes as f64 / (now - start).as_secs_f64().max(1e-4);
        self.rate = Some(match self.rate {
            Some(r) if queued => r * 0.75 + sample * 0.25,
            Some(r) => r.max(sample),
            None => sample,
        });
        self.last_answer = Some(now);
    }

    /// The oldest frame, no longer on its way.
    fn forget(&mut self) -> Option<(Instant, usize)> {
        let (sent, bytes) = self.frames.pop_front()?;
        self.bytes -= bytes;
        let _ =
            term::UNANSWERED.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        Some((sent, bytes))
    }

    /// Whether another frame may go out (one always may onto an idle link).
    fn open(&self, interval: Duration) -> bool {
        let window = match (self.min_rtt, self.rate) {
            (Some(rtt), Some(rate)) => (rate * (rtt + interval).as_secs_f64()) as usize,
            _ => 0,
        };
        self.frames.is_empty() || self.bytes < window.max(FLOW_FLOOR)
    }

    /// When to give up on the oldest answer.
    fn deadline(&self) -> Option<Instant> {
        let (sent, _) = self.frames.front()?;
        Some(self.last_answer.map_or(*sent, |a| a.max(*sent)) + FLOW_GIVE_UP)
    }

    fn give_up_if_late(&mut self) {
        if self.deadline().is_some_and(|d| Instant::now() >= d) && self.forget().is_some() {
            log!("flow: no answer for {FLOW_GIVE_UP:?}; going on without it");
            self.last_answer = Some(Instant::now());
        }
    }
}

struct Writer {
    tx: Option<mpsc::Sender<Vec<u8>>>,
    done: UnixStream,
    in_flight: usize,
    /// Time spent with writes in flight, and when the current spell began.
    busy: Duration,
    busy_since: Option<Instant>,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    fn spawn() -> Result<Writer> {
        let (done, mut done_w) = UnixStream::pair()?;
        done.set_nonblocking(true)?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let mut out = std::fs::File::from(rustix::io::dup(std::io::stdout())?);
        let thread = std::thread::Builder::new()
            .name("wldk-writer".into())
            .spawn(move || {
                for buf in rx {
                    if let Err(e) = out.write_all(&buf) {
                        log!("writer: {e}");
                        break;
                    }
                    if done_w.write_all(&[1]).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Writer {
            tx: Some(tx),
            done,
            in_flight: 0,
            busy: Duration::ZERO,
            busy_since: None,
            thread: Some(thread),
        })
    }

    fn send(&mut self, buf: Vec<u8>) {
        if let Some(tx) = &self.tx {
            if tx.send(buf).is_ok() {
                self.in_flight += 1;
                self.busy_since.get_or_insert_with(Instant::now);
            }
        }
    }

    /// Count finished writes; false when the writer is gone (tty closed).
    fn reap(&mut self) -> bool {
        let mut b = [0u8; 64];
        loop {
            match self.done.read(&mut b) {
                Ok(0) => return false,
                Ok(n) => {
                    self.in_flight = self.in_flight.saturating_sub(n);
                    if self.in_flight == 0 {
                        if let Some(t) = self.busy_since.take() {
                            self.busy += t.elapsed();
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Restores the terminal when dropped (also on error paths).
struct TermGuard;
impl Drop for TermGuard {
    fn drop(&mut self) {
        term::restore();
    }
}

struct Signals {
    winch: UnixStream,
    term: UnixStream,
}

impl Signals {
    fn install() -> Result<Signals> {
        use signal_hook::consts::*;
        let (winch, w) = UnixStream::pair()?;
        let (term, t) = UnixStream::pair()?;
        winch.set_nonblocking(true)?;
        term.set_nonblocking(true)?;
        signal_hook::low_level::pipe::register(SIGWINCH, w)?;
        for sig in [SIGTERM, SIGHUP, SIGINT, SIGQUIT] {
            signal_hook::low_level::pipe::register(sig, t.try_clone()?)?;
        }
        Ok(Signals { winch, term })
    }
}

fn drain(s: &mut UnixStream) {
    let mut b = [0u8; 64];
    while matches!(s.read(&mut b), Ok(n) if n > 0) {}
}

#[derive(Default)]
struct Stats {
    captured: u64,
    sent: u64,
    bytes: u64,
    tiles: u64,
    /// Getting frames out of the shared buffer, and encoding them.
    read: Duration,
    encode: Duration,
    since: Option<Instant>,
}

struct App<'a> {
    opts: &'a Options,
    conn: Connection,
    queue: EventQueue<wl::State>,
    qh: QueueHandle<wl::State>,
    st: wl::State,
    output: wl_output::WlOutput,
    shm: wl_shm::WlShm,
    screencopy: ZwlrScreencopyManagerV1,
    output_manager: ZwlrOutputManagerV1,
    buf: Option<ShmBuffer>,
    enc: Option<Encoder>,
    inj: Option<Injector>,
    parser: input::Parser,
    pane: Pane,
    cell_px: Option<(u32, u32)>,
    sgr_pixel: bool,
    writer: Writer,
    next_capture: Instant,
    failures: u32,
    resize_at: Option<Instant>,
    cfg_pending: bool,
    cfg_last: Option<(i32, i32, f64)>,
    cfg_applied: Option<(i32, i32, f64)>,
    cfg_failed: Option<(i32, i32, f64)>,
    cfg_retry: bool,
    quit: bool,
    stats: Stats,
    /// None when the terminal did not answer DA1 in the probe: frames are
    /// then paced only by the writes.
    flow: Option<Flow>,
}

/// A connection to the virtual monitor listening on `socket`.
pub fn connect(socket: &Path) -> Result<Connection> {
    let stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => bail!(
            "connecting to {}: {e}; if this is a container whose storage is fuse-overlayfs (rootless podman on \
             NFS, for one), sockets there cannot be connected to: run it with --tmpfs /run",
            socket.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("connecting to {}", socket.display())),
    };
    Ok(Connection::from_socket(stream)?)
}

pub fn run(socket: &Path, opts: &Options) -> Result<()> {
    let conn = connect(socket)?;
    let (globals, mut queue) = registry_queue_init::<wl::State>(&conn)?;
    let qh = queue.handle();
    let mut st = wl::State::default();

    let output: wl_output::WlOutput = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no output")?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no wl_shm")?;
    let screencopy: ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 3..=3, ())
        .context("the virtual monitor offers no wlr-screencopy 3")?;
    let output_manager: ZwlrOutputManagerV1 = globals
        .bind(&qh, 4..=4, ())
        .context("the virtual monitor offers no wlr-output-management 4")?;
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?;

    log!("output size {:?}", st.output_size);

    let inj_parts = if opts.input {
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=1, ())
            .context("the virtual monitor has no wl_seat")?;
        let vp: ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 2..=2, ())
            .context("the virtual monitor offers no wlr-virtual-pointer 2")?;
        let vk: ZwpVirtualKeyboardManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .context("the virtual monitor offers no virtual keyboard")?;
        let pointer = vp.create_virtual_pointer_with_output(Some(&seat), Some(&output), &qh, ());
        let keyboard = vk.create_virtual_keyboard(&seat, &qh, ());
        Some((pointer, keyboard, Ime::new(&conn, &globals, &qh, &seat)))
    } else {
        None
    };

    // The terminal.
    if !rustix::termios::isatty(std::io::stdin()) || !rustix::termios::isatty(std::io::stdout()) {
        bail!("stdin and stdout must be a terminal (use ssh -t)");
    }
    let _term = TermGuard;
    term::enter_raw()?;
    let mut parser = input::Parser::new();
    let caps = probe(&mut parser)?;
    log!("terminal: {caps:?}");
    if !caps.graphics && !opts.force {
        term::restore();
        bail!(
            "this terminal did not answer the kitty graphics query{}; wldk needs Rex, Ghostty, kitty, WezTerm or another \
             terminal with the kitty graphics protocol (--force to try anyway)",
            if caps.answered { "" } else { " (no answer at all within 3 s)" }
        );
    }

    let kitty = caps.kitty_keyboard && opts.input;
    // The title goes on the terminal's title stack (XTWINOPS 22/23) and
    // comes back off it; a terminal without one keeps ours.
    let title: String = opts.title.chars().filter(|c| !c.is_control()).collect();
    let mut setup = format!("\x1b[22;2t\x1b]2;{title}\x1b\\").into_bytes();
    setup.extend_from_slice(b"\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[2J");
    let mut reset = b"\x1b[?2026l".to_vec();
    reset.extend_from_slice(render::DELETE_ALL);
    if opts.input {
        setup.extend_from_slice(
            b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h",
        );
        if caps.sgr_pixel {
            setup.extend_from_slice(b"\x1b[?1016h");
            reset.extend_from_slice(b"\x1b[?1016l");
        }
        if kitty {
            setup.extend_from_slice(format!("\x1b[>{KITTY_FLAGS}u").as_bytes());
            reset.extend_from_slice(b"\x1b[<u");
        }
        reset.extend_from_slice(
            b"\x1b[?2004l\x1b[?1004l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l",
        );
    }
    reset.extend_from_slice(b"\x1b[?7h\x1b[?25h\x1b[?1049l\x1b[23;2t");
    term::set_reset(reset);
    {
        let mut out = std::io::stdout();
        out.write_all(&setup)?;
        out.flush()?;
    }
    parser.kitty_events = kitty;

    let inj = match inj_parts {
        Some((p, k, ime)) => Some(Injector::new(p, k, ime, kitty)?),
        None => None,
    };
    let cell_px = caps.cell.or_else(|| {
        let (cols, rows, _, _) = term::winsize().ok()?;
        caps.text_area
            .map(|(w, h)| (w / cols.max(1), h / rows.max(1)))
    });
    let signals = Signals::install()?;
    let writer = Writer::spawn()?;
    // Tiles compress on rayon's threads. One per CPU, its default, spends
    // most of the CPU waking idle threads on a many-core host, and four
    // encode a full-screen change no slower.
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(cpus.min(4))
        .build_global();
    let mut app = App {
        opts,
        conn,
        queue,
        qh,
        st,
        output,
        shm,
        screencopy,
        output_manager,
        buf: None,
        enc: None,
        inj,
        parser,
        pane: Pane {
            cols: 1,
            rows: 1,
            px_w: 1,
            px_h: 1,
        },
        cell_px,
        sgr_pixel: caps.sgr_pixel,
        writer,
        next_capture: Instant::now(),
        failures: 0,
        resize_at: None,
        cfg_pending: false,
        cfg_last: None,
        cfg_applied: None,
        cfg_failed: None,
        cfg_retry: false,
        quit: false,
        stats: Stats::default(),
        flow: caps.device_attributes.then(Flow::new),
    };
    app.pane = app.read_pane()?;
    log!("pane {:?}", app.pane);
    app.configure_output();
    let res = app.run_loop(signals);
    if let Some(inj) = app.inj.as_mut() {
        inj.release_all();
    }
    let _ = app.conn.flush();
    drop(app); // joins the writer before the terminal is restored
    res
}

/// Give the virtual monitor in `$WAYLAND_DISPLAY` a keyboard and a pointer that
/// stay for as long as this process lives, like a real machine's. Without
/// them the seat loses its devices whenever wldk detaches, and clients see
/// devices come and go; rootful Xwayland 24.1 even crashes on the next
/// deactivation once its pointer device is gone.
pub fn hold_seat() -> Result<()> {
    let conn = Connection::connect_to_env().context("connecting to the virtual monitor")?;
    let (globals, mut queue) = registry_queue_init::<wl::State>(&conn)?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).context("no wl_seat")?;
    let vp: ZwlrVirtualPointerManagerV1 =
        globals.bind(&qh, 2..=2, ()).context("no virtual pointer")?;
    let vk: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("no virtual keyboard")?;
    let pointer = vp.create_virtual_pointer(Some(&seat), &qh, ());
    let keyboard = vk.create_virtual_keyboard(&seat, &qh, ());
    // Uploads the keymap; the devices themselves outlive this value.
    drop(Injector::new(pointer, keyboard, None, false)?);
    let mut st = wl::State::default();
    queue.roundtrip(&mut st)?;
    // Keep reading, so the monitor never finds our socket full.
    std::thread::Builder::new()
        .name("wldk-seat".into())
        .spawn(move || while queue.blocking_dispatch(&mut st).is_ok() {})?;
    Ok(())
}

fn probe(parser: &mut input::Parser) -> Result<Caps> {
    let mut out = std::io::stdout();
    out.write_all(PROBE)?;
    out.flush()?;
    let stdin = std::io::stdin();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut caps = Caps::default();
    let mut buf = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(caps);
        }
        let ts = timespec(left);
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
        let n = rustix::io::read(&stdin, &mut buf)?;
        if n == 0 {
            bail!("the terminal closed during the capability probe");
        }
        for ev in parser.feed(&buf[..n]) {
            let Event::Reply(r) = ev else { continue };
            caps.answered = true;
            match r {
                Reply::Graphics { id: 31, ok } => caps.graphics = ok,
                Reply::Graphics { .. } => {}
                Reply::KittyKeyboard => caps.kitty_keyboard = true,
                // 1 = set, 2 = reset, 3/4 = permanently set/reset; 0 = unknown.
                Reply::Mode { mode: 1016, value } => caps.sgr_pixel = matches!(value, 1..=4),
                Reply::Mode { .. } => {}
                Reply::CellSize { w, h } if w > 0 && h > 0 => caps.cell = Some((w, h)),
                Reply::CellSize { .. } => {}
                Reply::TextArea { w, h } if w > 0 && h > 0 => caps.text_area = Some((w, h)),
                Reply::TextArea { .. } => {}
                Reply::DeviceAttributes => {
                    caps.device_attributes = true;
                    return Ok(caps);
                }
            }
        }
    }
}

/// Read events into `st` until `done` holds of it, or until `until`.
pub fn wait<S>(
    queue: &mut EventQueue<S>,
    st: &mut S,
    until: Instant,
    done: impl Fn(&S) -> bool,
) -> Result<()> {
    loop {
        queue.dispatch_pending(st)?;
        let left = until.saturating_duration_since(Instant::now());
        if done(st) || left.is_zero() {
            return Ok(());
        }
        queue.flush()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let readable = {
            let fd = guard.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            match poll(&mut fds, Some(&timespec(left))) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            !fds[0].revents().is_empty()
        };
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => bail!("lost the virtual monitor: {e}"),
            }
        }
    }
}

pub fn timespec(d: Duration) -> rustix::time::Timespec {
    rustix::time::Timespec {
        tv_sec: d.as_secs() as _,
        tv_nsec: d.subsec_nanos() as _,
    }
}

impl App<'_> {
    fn read_pane(&self) -> Result<Pane> {
        let (cols, rows, xp, yp) = term::winsize()?;
        let (cols, rows) = (cols.max(1), rows.max(1));
        let (px_w, px_h) = if xp > 0 && yp > 0 {
            (xp, yp)
        } else if let Some((cw, ch)) = self.cell_px {
            (cols * cw, rows * ch)
        } else {
            (cols * 10, rows * 20)
        };
        Ok(Pane {
            cols,
            rows,
            px_w,
            px_h,
        })
    }

    fn run_loop(&mut self, mut sig: Signals) -> Result<()> {
        let stdin = std::io::stdin();
        let mut rbuf = vec![0u8; 64 * 1024];
        let mut esc_deadline: Option<Instant> = None;
        loop {
            self.pump()?;
            if self.quit {
                return Ok(());
            }
            // A full socket: wait until it drains, not only for events.
            let flush_blocked = match self.conn.flush() {
                Ok(()) => false,
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => true,
                Err(e) => bail!("lost the virtual monitor: {e}"),
            };
            let Some(guard) = self.queue.prepare_read() else {
                self.queue.dispatch_pending(&mut self.st)?;
                continue;
            };
            let now = Instant::now();
            let timeout = [esc_deadline, self.next_wakeup()]
                .into_iter()
                .flatten()
                .min()
                .map(|t| timespec(t.saturating_duration_since(now)));
            let ready = {
                let wl_fd = guard.connection_fd();
                let mut fds = [
                    PollFd::new(
                        &wl_fd,
                        if flush_blocked {
                            PollFlags::IN | PollFlags::OUT
                        } else {
                            PollFlags::IN
                        },
                    ),
                    PollFd::new(&stdin, PollFlags::IN),
                    PollFd::new(&sig.winch, PollFlags::IN),
                    PollFd::new(&sig.term, PollFlags::IN),
                    PollFd::new(&self.writer.done, PollFlags::IN),
                ];
                match poll(&mut fds, timeout.as_ref()) {
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
                fds.map(|f| !f.revents().is_empty())
            };
            if ready[0] {
                // Writable but nothing to read is fine: read says WouldBlock.
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => bail!("lost the virtual monitor (did the command exit?): {e}"),
                }
            } else {
                drop(guard);
            }
            self.queue.dispatch_pending(&mut self.st)?;
            if ready[3] {
                drain(&mut sig.term);
                log!("signal: leaving");
                return Ok(());
            }
            if ready[2] {
                drain(&mut sig.winch);
                // Coalesce a burst of resizes (a window being dragged).
                self.resize_at = Some(Instant::now() + Duration::from_millis(60));
            }
            if ready[4] && !self.writer.reap() {
                bail!("the terminal went away");
            }
            if ready[1] {
                let n = match rustix::io::read(&stdin, &mut rbuf) {
                    Ok(n) => n,
                    Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
                    Err(e) => return Err(e.into()),
                };
                if n == 0 {
                    log!("stdin closed");
                    return Ok(());
                }
                let events = self.parser.feed(&rbuf[..n]);
                self.handle_events(events)?;
                esc_deadline = self
                    .parser
                    .pending_escape()
                    .then(|| Instant::now() + Duration::from_millis(30));
            } else if esc_deadline.is_some_and(|d| Instant::now() >= d) {
                esc_deadline = None;
                let events = self.parser.flush();
                self.handle_events(events)?;
            }
        }
    }

    fn next_wakeup(&self) -> Option<Instant> {
        let capture = (self.st.cap.state == CapState::Idle
            && self.writer.in_flight == 0
            && self.flow_open()
            && !self.cfg_pending)
            .then_some(self.next_capture);
        let flow = self.flow.as_ref().and_then(Flow::deadline);
        let stats = self
            .stats
            .since
            .filter(|_| log::enabled())
            .map(|t| t + Duration::from_secs(5));
        [capture, self.resize_at, stats, flow]
            .into_iter()
            .flatten()
            .min()
    }

    /// Whether the next frame may go out (see `Flow`).
    fn flow_open(&self) -> bool {
        let interval = Duration::from_secs_f64(1.0 / self.opts.fps.max(1) as f64);
        self.flow.as_ref().is_none_or(|f| f.open(interval))
    }

    /// A frame for the terminal, with the query whose answer says it came.
    fn send_frame(&mut self, mut out: Vec<u8>) {
        if let Some(flow) = &mut self.flow {
            out.extend_from_slice(b"\x1b[c");
            flow.sent(out.len());
        }
        self.writer.send(out);
    }

    fn pump(&mut self) -> Result<()> {
        if let Some(flow) = &mut self.flow {
            flow.give_up_if_late();
        }
        if let Some(r) = self.st.config_result.take() {
            log!("output configuration: {r:?} for {:?}", self.cfg_last);
            self.cfg_pending = false;
            match r {
                ConfigResult::Succeeded => self.cfg_applied = self.cfg_last,
                ConfigResult::Failed => self.cfg_failed = self.cfg_last,
                ConfigResult::Cancelled => self.cfg_retry = true,
            }
        }
        if self.resize_at.is_some_and(|t| Instant::now() >= t) {
            self.resize_at = None;
            self.on_resize()?;
        }
        if self.cfg_retry && !self.cfg_pending {
            self.cfg_retry = false;
            self.configure_output();
        }
        if log::enabled() {
            let since = *self.stats.since.get_or_insert_with(Instant::now);
            let dt = since.elapsed().as_secs_f64();
            if dt >= 5.0 {
                let s = &self.stats;
                let ms = |d: Duration, n: u64| d.as_secs_f64() * 1e3 / n.max(1) as f64;
                let write = std::mem::take(&mut self.writer.busy);
                let flow = self.flow.as_ref().map_or(String::new(), |f| {
                    format!(
                        "; flow: rtt {:.0} ms, {:.2} MB/s, {} KiB on the way",
                        f.min_rtt.unwrap_or_default().as_secs_f64() * 1e3,
                        f.rate.unwrap_or_default() / 1e6,
                        f.bytes >> 10
                    )
                });
                log!(
                    "stats: {:.1} frames/s captured, {:.1} sent, {:.2} MB/s; a frame: read {:.2} ms, \
                     encode {:.2} ms, write {:.2} ms, {:.1} tiles{flow}",
                    s.captured as f64 / dt,
                    s.sent as f64 / dt,
                    s.bytes as f64 / dt / 1e6,
                    ms(s.read, s.captured),
                    ms(s.encode, s.captured),
                    ms(write, s.sent),
                    s.tiles as f64 / s.sent.max(1) as f64
                );
                self.stats = Stats {
                    since: Some(Instant::now()),
                    ..Stats::default()
                };
            }
        }

        match self.st.cap.state {
            CapState::Idle => {
                let now = Instant::now();
                if self.writer.in_flight == 0
                    && self.flow_open()
                    && !self.cfg_pending
                    && now >= self.next_capture
                {
                    self.next_capture =
                        now + Duration::from_secs_f64(1.0 / self.opts.fps.max(1) as f64);
                    let frame = self.screencopy.capture_output(
                        i32::from(self.opts.cursor),
                        &self.output,
                        &self.qh,
                        (),
                    );
                    self.st.cap = wl::Capture {
                        frame: Some(frame),
                        state: CapState::Negotiating,
                        ..Default::default()
                    };
                }
            }
            CapState::Negotiating => {
                let cap = &self.st.cap;
                if cap.buffer_done {
                    let (w, h, stride) = cap
                        .buffer
                        .ok_or_else(|| anyhow!("the virtual monitor offered no XRGB8888 buffer"))?;
                    if !self.buf.as_ref().is_some_and(|b| b.matches(w, h, stride)) {
                        self.buf = None;
                        self.buf = Some(ShmBuffer::new(&self.shm, &self.qh, w, h, stride)?);
                    }
                    let buffer = &self.buf.as_ref().expect("just set").buffer;
                    let frame = cap.frame.as_ref().expect("negotiating has a frame");
                    // Blocks (on the monitor's side) until something changed.
                    frame.copy_with_damage(buffer);
                    self.st.cap.state = CapState::Copying;
                }
            }
            CapState::Copying => {}
            CapState::Ready => {
                let cap = std::mem::take(&mut self.st.cap);
                if let Some(f) = cap.frame {
                    f.destroy();
                }
                let (w, h, stride) = cap.buffer.expect("ready implies a buffer");
                let buf = self.buf.take().expect("ready implies a buffer");
                let t = Instant::now();
                // Pixels are read where the monitor copied them.
                let frame = Frame {
                    width: w,
                    height: h,
                    stride: stride as usize,
                    data: buf.data(),
                };
                // None (look everywhere) when the monitor named no damage.
                let damage = (!cap.damage.is_empty()).then_some(&cap.damage[..]);
                self.stats.read += t.elapsed();
                self.failures = 0;
                self.handle_frame(&frame, damage);
                self.buf = Some(buf);
            }
            CapState::Failed => {
                let cap = std::mem::take(&mut self.st.cap);
                if let Some(f) = cap.frame {
                    f.destroy();
                }
                self.failures += 1;
                log!("capture failed ({} in a row)", self.failures);
                if self.failures > 100 {
                    bail!("screen capture keeps failing");
                }
                self.next_capture = Instant::now() + Duration::from_millis(50);
            }
        }
        Ok(())
    }

    fn handle_frame(&mut self, frame: &Frame, damage: Option<&[Damage]>) {
        self.stats.captured += 1;
        let (w, h) = (frame.width, frame.height);
        let mut out = Vec::new();
        let relayout = self
            .enc
            .as_ref()
            .is_none_or(|e| (e.layout.src_w, e.layout.src_h) != (w, h));
        if relayout {
            let layout = Layout::new(self.pane, w, h, self.opts.tile.0, self.opts.tile.1);
            log!(
                "layout: source {w}x{h}, box {}x{} cells at {},{}, {} tiles",
                layout.box_cols,
                layout.box_rows,
                layout.box_col,
                layout.box_row,
                layout.tiles.len()
            );
            match &mut self.enc {
                Some(e) => {
                    out.extend_from_slice(CLEAR);
                    e.set_layout(layout);
                }
                None => self.enc = Some(Encoder::new(layout, self.opts.level)),
            }
        }
        let enc = self.enc.as_mut().expect("set above");
        let (t, tiles) = (Instant::now(), enc.tiles_sent);
        if let Some(bytes) = enc.encode(frame, damage) {
            out.extend(bytes);
        }
        self.stats.encode += t.elapsed();
        self.stats.tiles += enc.tiles_sent - tiles;
        if !out.is_empty() {
            self.stats.sent += 1;
            self.stats.bytes += out.len() as u64;
            self.send_frame(out);
        }
    }

    fn on_resize(&mut self) -> Result<()> {
        let pane = self.read_pane()?;
        if pane == self.pane {
            return Ok(());
        }
        log!("pane {:?} -> {:?}", self.pane, pane);
        self.pane = pane;
        if let Some(enc) = &mut self.enc {
            // Repaint what we have at the new size now; a frame at the new
            // output size follows if the output is resized too.
            let layout = Layout::new(
                pane,
                enc.layout.src_w,
                enc.layout.src_h,
                self.opts.tile.0,
                self.opts.tile.1,
            );
            enc.set_layout(layout);
            let mut out = CLEAR.to_vec();
            if let Some(bytes) = enc.repaint() {
                out.extend(bytes);
            }
            self.send_frame(out);
        }
        self.configure_output();
        Ok(())
    }

    /// The output size that makes one output pixel one terminal pixel.
    fn desired_mode(&self) -> (i32, i32, f64) {
        let scale = self
            .opts
            .scale
            .unwrap_or(if self.pane.cell_h() >= 30.0 { 2.0 } else { 1.0 });
        // Keep the logical size whole at integer scales.
        let s = if scale.fract() == 0.0 {
            scale as u32
        } else {
            1
        };
        let w = (self.pane.px_w / s * s).clamp(64, 8192) as i32;
        let h = (self.pane.px_h / s * s).clamp(64, 8192) as i32;
        (w, h, scale)
    }

    fn configure_output(&mut self) {
        if !self.opts.resize {
            return;
        }
        let om = &self.output_manager;
        if self.cfg_pending {
            self.cfg_retry = true;
            return;
        }
        let want = self.desired_mode();
        if self.cfg_applied == Some(want) || self.cfg_failed == Some(want) {
            return;
        }
        let (Some(serial), Some(head)) = (self.st.om_serial, &self.st.head) else {
            return;
        };
        if self.st.output_size == Some((want.0, want.1)) && (head.scale - want.2).abs() < 1e-3 {
            self.cfg_applied = Some(want);
            return;
        }
        let cfg = om.create_configuration(serial, &self.qh, ());
        let ch = cfg.enable_head(&head.obj, &self.qh, ());
        ch.set_custom_mode(want.0, want.1, 0);
        ch.set_scale(want.2);
        cfg.apply();
        log!(
            "output configuration: asking for {}x{} at scale {}",
            want.0,
            want.1,
            want.2
        );
        self.cfg_pending = true;
        self.cfg_last = Some(want);
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        let Some(inj) = self.inj.as_mut() else {
            return Ok(());
        };
        // Normalise before cutting, so a CR LF pair is never split in two.
        let text = text.replace("\r\n", "\n");
        if !inj.can_type(&text) {
            // Committed whole, or not at all.
            inj.text(&text)?;
            return Ok(());
        }
        let chars: Vec<char> = text.chars().collect();
        let long = chars.len() > TEXT_CHUNK;
        for chunk in chars.chunks(TEXT_CHUNK) {
            let s: String = chunk.iter().collect();
            self.inj.as_mut().expect("checked").text(&s)?;
            if long {
                self.queue.roundtrip(&mut self.st).context("typing text")?;
            }
        }
        Ok(())
    }

    fn handle_events(&mut self, events: Vec<Event>) -> Result<()> {
        for ev in events {
            match &ev {
                // Typed text is not logged: it can be a password.
                Event::Text(t) | Event::Paste(t) => {
                    log!("input: text, {} chars", t.chars().count())
                }
                Event::Key(k) if k.text.is_some() => {
                    log!("input: key {} ({:?}) with text", k.code, k.kind)
                }
                _ => log!("input: {ev:?}"),
            }
            match ev {
                Event::Key(k) => {
                    if keymap::is_quit(&k) {
                        self.quit = true;
                        return Ok(());
                    }
                    if let Some(inj) = &mut self.inj {
                        inj.key(&k)?;
                    }
                }
                Event::Text(t) | Event::Paste(t) => self.type_text(&t)?,
                Event::Mouse(m) => {
                    let (Some(inj), Some(enc)) = (&mut self.inj, &self.enc) else {
                        continue;
                    };
                    let (px, py) = if self.sgr_pixel {
                        (m.x as f64, m.y as f64)
                    } else {
                        (
                            (m.x as f64 - 0.5) * self.pane.cell_w(),
                            (m.y as f64 - 0.5) * self.pane.cell_h(),
                        )
                    };
                    let l = &enc.layout;
                    let (x, y) = l.pane_px_to_src(px, py);
                    inj.mouse(&m, x, y, (l.src_w, l.src_h));
                }
                Event::Focus(false) => {
                    if let Some(inj) = &mut self.inj {
                        inj.release_all();
                    }
                }
                Event::Reply(Reply::DeviceAttributes) => {
                    if let Some(flow) = &mut self.flow {
                        flow.answered();
                    }
                }
                Event::Focus(true) | Event::Reply(_) => {}
            }
        }
        Ok(())
    }
}
