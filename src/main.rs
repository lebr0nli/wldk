//! wldk: Wayland display over the kitty graphics protocol.

mod act;
mod app;
mod ime;
mod inject;
mod input;
mod keymap;
mod log;
mod render;
mod session;
mod shot;
mod status;
mod term;
mod wl;

use act::Action;
use anyhow::{bail, Context, Result};
use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Args, Parser, Subcommand, ValueEnum};
use input::Button;
use session::{Command, Paths};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default());

/// A Wayland display over the kitty graphics protocol, in your terminal.
///
/// wldk -- COMMAND starts COMMAND (a single app, or a desktop such as sway
/// or startplasma-wayland) on a headless virtual monitor and
/// shows it in this terminal. Ctrl-\ detaches; the session keeps running,
/// and wldk with no command attaches to it again. The picture travels as
/// kitty graphics escapes, so the terminal must speak that protocol (Rex,
/// Ghostty, kitty, WezTerm). Run it as: ssh -t host wldk ...
#[derive(Parser)]
#[command(name = "wldk", version, styles = STYLES)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Session name: each session is a display of its own.
    #[arg(short, long, default_value = "0", global = true)]
    session: String,
    /// Run COMMAND on an X server of its own (Xwayland): for X11 apps and
    /// desktops.
    #[arg(long, global = true)]
    x11: bool,
    #[command(flatten)]
    attach: AttachArgs,
    /// The command to start, when the session is not running yet.
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a session without attaching to it.
    Start {
        /// The command to run in the session.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Stop a session (and everything running in it).
    Stop,
    /// List the running sessions.
    List,
    /// Show a session: its command, screen, what it takes GPU buffers on,
    /// and the wldks attached to it.
    Status,
    /// Print the session's display variables.
    ///
    /// XDG_RUNTIME_DIR and WAYLAND_DISPLAY of the virtual monitor, and
    /// DISPLAY under --x11. For example: env $(wldk env) foot
    Env,
    /// Save the session's screen as a PNG, once it stops changing.
    ///
    /// Waits until nothing has changed for --settle ms, at most --timeout
    /// ms. If it never settles, it saves the screen as it then is and exits
    /// with status 2.
    Screenshot {
        /// The PNG file to write (replaced if it exists), or - for stdout.
        file: PathBuf,
        /// Milliseconds without a change that count as settled. 0 takes the
        /// screen as it is, which in a detached session may be a frame
        /// behind.
        #[arg(long, default_value_t = 300)]
        settle: u64,
        /// Milliseconds to wait at most.
        #[arg(long, default_value_t = 5000)]
        timeout: u64,
    },
    /// Click at X, Y: the screen's pixels, as in a screenshot.
    Click {
        x: u32,
        y: u32,
        #[arg(long, value_enum, default_value = "left")]
        button: ClickButton,
    },
    /// Type TEXT, as a US keyboard would.
    ///
    /// Text a US keyboard cannot type goes whole to the focused text field,
    /// through text-input, or is refused whole if none takes it: a nested
    /// desktop never does.
    Type {
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Press keys, named as for xdotool: ctrl+l, Return, alt+F4.
    ///
    /// A key is a character or an xkb keysym name (Return, Escape, Tab,
    /// BackSpace, Delete, Left, Page_Up, F5, plus...), after the modifiers it
    /// goes with, joined with +: ctrl, shift, alt, super. Several keys are
    /// pressed one after another.
    Key {
        #[arg(required = true, allow_hyphen_values = true)]
        keys: Vec<String>,
    },
    /// Scroll the wheel N notches at X, Y.
    Scroll {
        x: u32,
        y: u32,
        #[arg(value_enum)]
        direction: Direction,
        #[arg(default_value_t = 1, value_name = "N")]
        notches: u32,
    },
    /// A session's virtual monitor, running COMMAND (used by wldk itself).
    #[command(name = "__monitor", hide = true)]
    Monitor {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Inside a session: start the command (used by wldk itself).
    #[command(name = "__launch", hide = true)]
    Launch {
        dir: PathBuf,
        log: PathBuf,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ClickButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, ValueEnum)]
enum Direction {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Args)]
struct AttachArgs {
    /// Frame-rate cap. An idle screen sends nothing whatever the cap.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=240))]
    fps: u32,
    /// Watch only: send no mouse or keyboard input.
    #[arg(long)]
    no_input: bool,
    /// Draw the pointer into the picture (costs bandwidth: every
    /// pointer move dirties tiles).
    #[arg(long)]
    cursor: bool,
    /// Leave the output's size alone instead of matching it to the pane.
    #[arg(long)]
    no_resize: bool,
    /// Output scale when resizing: auto picks 2 for HiDPI-sized cells.
    #[arg(long, default_value = "auto")]
    scale: String,
    /// Tile size in cells (columns x rows).
    #[arg(long, default_value = "8x4")]
    tile: String,
    /// zlib level, 0-9: higher is fewer bytes and more CPU.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(0..=9))]
    level: u32,
    /// Write a log here (never to the terminal).
    #[arg(long)]
    log: Option<PathBuf>,
    /// Carry on even if the terminal does not answer the graphics query.
    #[arg(long)]
    force: bool,
}

fn main() -> ExitCode {
    match real_main(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            term::restore();
            eprintln!("wldk: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main(cli: Cli) -> Result<ExitCode> {
    let a = &cli.attach;
    if let Some(p) = &a.log {
        log::open(p).with_context(|| format!("opening log {}", p.display()))?;
    }
    let name = &cli.session;
    match cli.cmd {
        Some(Cmd::Monitor { command }) => {
            return Ok(ExitCode::from(wldk_monitor::run(&command)?));
        }
        Some(Cmd::Launch { dir, log, command }) => {
            let code = session::launch(&dir, &log, cli.x11, &command)?;
            return Ok(ExitCode::from(code.clamp(0, 255) as u8));
        }
        Some(Cmd::Start { command }) => {
            let want = Command {
                argv: command,
                x11: cli.x11,
            };
            let r = start_or_find(&Paths::new(name)?, name, &want)?;
            eprintln!("wldk: session {name} runs `{}` (pid {})", r.command, r.pid);
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::Stop) => {
            if session::stop(&Paths::new(name)?)? {
                eprintln!("wldk: stopped session {name}");
            } else {
                eprintln!("wldk: session {name} was not running");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::List) => {
            for (n, r) in session::list()? {
                println!("{n}\tpid {}\t{}", r.pid, r.command);
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::Status) => {
            status::run(name)?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::Env) => {
            let Some(r) = session::find(&Paths::new(name)?) else {
                bail!("session {name} is not running")
            };
            let (dir, sock) = (
                r.socket.parent().unwrap_or(&r.socket),
                r.socket.file_name().unwrap_or_default(),
            );
            println!("XDG_RUNTIME_DIR={}", dir.display());
            println!("WAYLAND_DISPLAY={}", sock.to_string_lossy());
            if let Some(d) = r.display {
                println!("DISPLAY={d}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::Click { x, y, button }) => {
            let button = match button {
                ClickButton::Left => Button::Left,
                ClickButton::Right => Button::Right,
                ClickButton::Middle => Button::Middle,
            };
            return send_input(name, Action::Click(x, y, button));
        }
        Some(Cmd::Type { text }) => return send_input(name, Action::Type(text)),
        Some(Cmd::Key { keys }) => return send_input(name, Action::Keys(keys)),
        Some(Cmd::Scroll {
            x,
            y,
            direction,
            notches,
        }) => {
            let wheel = match direction {
                Direction::Up => Button::WheelUp,
                Direction::Down => Button::WheelDown,
                Direction::Left => Button::WheelLeft,
                Direction::Right => Button::WheelRight,
            };
            return send_input(name, Action::Scroll(x, y, wheel, notches));
        }
        Some(Cmd::Screenshot {
            file,
            settle,
            timeout,
        }) => {
            let Some(r) = session::find(&Paths::new(name)?) else {
                bail!("session {name} is not running")
            };
            let (png, settled) = shot::run(
                &r.socket,
                Duration::from_millis(settle),
                Duration::from_millis(timeout),
            )?;
            if file.as_os_str() == "-" {
                let mut out = std::io::stdout().lock();
                out.write_all(&png)?;
                out.flush()?;
            } else {
                std::fs::write(&file, &png)
                    .with_context(|| format!("writing {}", file.display()))?;
            }
            if !settled {
                eprintln!(
                    "wldk: the screen did not settle within {timeout} ms; saved it as it was"
                );
                return Ok(ExitCode::from(2));
            }
            return Ok(ExitCode::SUCCESS);
        }
        None => {}
    }
    if cli.x11 && cli.command.is_empty() {
        bail!("--x11 goes with a command: wldk --x11 -- COMMAND");
    }

    let tile = a
        .tile
        .split_once('x')
        .and_then(|(c, r)| Some((c.parse::<u32>().ok()?, r.parse::<u32>().ok()?)))
        .filter(|&(c, r)| (1..=256).contains(&c) && (1..=256).contains(&r))
        .with_context(|| format!("--tile wants COLSxROWS, got {:?}", a.tile))?;
    let scale = match a.scale.as_str() {
        "auto" => None,
        s => Some(
            s.parse::<f64>()
                .ok()
                .filter(|&f| (0.25..=8.0).contains(&f))
                .with_context(|| format!("--scale wants auto or a number in 0.25..8, got {s:?}"))?,
        ),
    };
    let opts = app::Options {
        fps: a.fps,
        input: !a.no_input,
        cursor: a.cursor,
        resize: !a.no_resize,
        scale,
        tile,
        level: a.level,
        force: a.force,
        title: format!("wldk - {name}"),
    };

    let paths = Paths::new(name)?;
    let r = if cli.command.is_empty() {
        match session::find(&paths) {
            Some(r) => r,
            None => {
                let running = session::list()?;
                let others = if running.is_empty() {
                    String::new()
                } else {
                    let names: Vec<_> = running.iter().map(|(n, _)| n.as_str()).collect();
                    format!(" (running: {}; pick one with -s)", names.join(", "))
                };
                bail!("session {name} is not running{others}; start one with: wldk -s {name} -- COMMAND")
            }
        }
    } else {
        let want = Command {
            argv: cli.command.clone(),
            x11: cli.x11,
        };
        start_or_find(&paths, name, &want)?
    };
    // For `wldk status`; attaching does not depend on it.
    let attached = session::Attached::new(&paths).ok();
    let res = app::run(&r.socket, &opts);
    drop(attached);
    if let Err(e) = res {
        // The monitor closes its clients a moment before it exits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while session::find(&paths).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if session::find(&paths).is_none() {
            // Not an error of ours: the command ended (logged out, crashed).
            eprintln!(
                "wldk: the command in session {name} exited; its log: {}, wldk's: {}",
                paths.command_log().display(),
                paths.wldk_log().display()
            );
            return Ok(ExitCode::SUCCESS);
        }
        return Err(e);
    }
    eprintln!("wldk: detached; session {name} keeps running (`wldk -s {name} stop` ends it)");
    Ok(ExitCode::SUCCESS)
}

/// Input for session `name`, from the command line.
fn send_input(name: &str, action: Action) -> Result<ExitCode> {
    let Some(r) = session::find(&Paths::new(name)?) else {
        bail!("session {name} is not running")
    };
    act::run(&r.socket, &action)?;
    Ok(ExitCode::SUCCESS)
}

/// The session running `want`: started if need be, refused if it runs
/// something else (never restarted behind the user's back).
fn start_or_find(paths: &Paths, name: &str, want: &Command) -> Result<session::Running> {
    let r = match session::find(paths) {
        Some(r) => r,
        None => {
            eprintln!("wldk: starting session {name}: {want}");
            session::start(paths, want)?
        }
    };
    if &r.command != want {
        bail!(
            "session {name} runs `{}`, not `{want}`; stop it first (wldk -s {name} stop) or use another session (-s NAME)",
            r.command
        );
    }
    Ok(r)
}
