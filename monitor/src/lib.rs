//! wldk's virtual monitor, a headless kiosk Wayland compositor.
//!
//! `wldk __monitor -- COMMAND...` listens on a Wayland socket, runs COMMAND with
//! `WAYLAND_DISPLAY` pointing at it, and exits when COMMAND does. Normal
//! windows are maximized, dialogs float centred; nothing of its own is drawn.
//! It renders with pixman into memory and offers wldk what it needs from a
//! compositor: wlr-screencopy, wlr-virtual-pointer and wlr-output-management
//! (`wlr.rs`), and the virtual keyboard.

mod gpu;
mod state;
mod wlr;

use anyhow::{Context, Result};
use smithay::reexports::calloop::{
    channel, generic::Generic, EventLoop, Interest, Mode, PostAction,
};
use smithay::reexports::wayland_server::Display;
use smithay::wayland::socket::ListeningSocketSource;
use state::{ClientState, State};
use std::sync::Arc;

/// Runs `command` in the monitor and returns its exit code once it exits
/// (1 if a signal ended it).
///
/// # Errors
///
/// If the event loop, the Wayland socket or the command cannot be set up.
///
/// # Panics
///
/// If `command` is empty, or `WLDK_MONITOR_LOG` is set and a global tracing
/// subscriber already is.
pub fn run(command: &[String]) -> Result<u8> {
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_env("WLDK_MONITOR_LOG") {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }
    // X servers put their sockets here, and KWin will not start Xwayland
    // (nor Plasma its shell) without it. A fresh container has no such
    // directory; wlroots compositors create it too.
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let dir = std::path::Path::new("/tmp/.X11-unix");
        if !dir.exists() && std::fs::DirBuilder::new().mode(0o1777).create(dir).is_ok() {
            // Again: the umask clears bits from mkdir's mode.
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o1777));
        }
    }

    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let display: Display<State> = Display::new()?;
    // A client that reads slower than we send (a nested desktop under a
    // long paste) is disconnected once this fills. It grows on demand.
    display
        .handle()
        .backend_handle()
        .set_default_max_buffer_size(16 << 20);
    let mut state = State::new(
        display.handle(),
        event_loop.get_signal(),
        event_loop.handle(),
    )?;

    let socket = ListeningSocketSource::new_auto().context("creating the Wayland socket")?;
    let socket_name = socket.socket_name().to_os_string();
    let handle = event_loop.handle();
    handle
        .insert_source(socket, |stream, _, state| {
            // Keep a second handle on the socket, to wait for it to drain.
            let watch = stream.try_clone();
            match state
                .dh
                .insert_client(stream, Arc::new(ClientState::default()))
            {
                Ok(client) => {
                    if let Ok(fd) = watch {
                        state.clients.push((client.id(), fd));
                    }
                }
                Err(e) => tracing::warn!("cannot add client: {e}"),
            }
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    handle
        .insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state| {
                // SAFETY: dispatch_clients neither drops nor replaces the
                // Display, which is all calloop asks of get_mut.
                unsafe {
                    display
                        .get_mut()
                        .dispatch_clients(state)
                        .expect("dispatching clients")
                };
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    state.schedule_frame();

    // The session: when it exits, so do we (with its status).
    let mut child = std::process::Command::new(&command[0])
        .args(&command[1..])
        .env("WAYLAND_DISPLAY", &socket_name)
        .env_remove("WAYLAND_SOCKET")
        .spawn()
        .with_context(|| format!("cannot run {:?}", command[0]))?;
    let (tx, rx) = channel::channel::<i32>();
    std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
        let _ = tx.send(code);
    });
    let exit = std::rc::Rc::new(std::cell::Cell::new(0u8));
    let exit2 = exit.clone();
    handle
        .insert_source(rx, move |event, _, state| {
            if let channel::Event::Msg(code) = event {
                exit2.set(code.clamp(0, 255) as u8);
                state.loop_signal.stop();
            }
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    event_loop.run(None, &mut state, |state| {
        state.flush();
    })?;
    Ok(exit.get())
}
