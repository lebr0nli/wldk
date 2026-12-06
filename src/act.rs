//! `wldk click`, `type`, `key` and `scroll`: input for a session from the
//! command line, through virtual devices of their own, as an attached wldk
//! sends it.

use crate::app;
use crate::ime::Ime;
use crate::inject::Injector;
use crate::input::{Button, MouseEvent};
use crate::wl;
use anyhow::{bail, Context, Result};
use std::path::Path;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_seat};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;

pub enum Action {
    /// Press and release a button at x, y.
    Click(u32, u32, Button),
    /// Wheel notches (WheelUp... as the button) at x, y.
    Scroll(u32, u32, Button, u32),
    Type(String),
    Keys(Vec<String>),
}

/// Send `action` to the monitor on `socket`; x, y are its pixels, as in a
/// screenshot.
pub fn run(socket: &Path, action: &Action) -> Result<()> {
    let conn = app::connect(socket)?;
    let (globals, mut queue) = registry_queue_init::<wl::State>(&conn)?;
    let qh = queue.handle();
    let mut st = wl::State::default();
    let output: wl_output::WlOutput = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no output")?;
    let seat: wl_seat::WlSeat = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor has no wl_seat")?;
    let vp: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 2..=2, ())
        .context("the virtual monitor offers no wlr-virtual-pointer 2")?;
    let vk: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("the virtual monitor offers no virtual keyboard")?;
    queue.roundtrip(&mut st)?;
    let (w, h) = st.output_size.context("the virtual monitor has no mode")?;
    let pointer = vp.create_virtual_pointer_with_output(Some(&seat), Some(&output), &qh, ());
    let keyboard = vk.create_virtual_keyboard(&seat, &qh, ());
    let ime = Ime::new(&conn, &globals, &qh, &seat);
    let mut inj = Injector::new(pointer, keyboard, ime, false)?;

    let at = |x: u32, y: u32| -> Result<()> {
        if x >= w as u32 || y >= h as u32 {
            bail!("{x}, {y} is off the screen, which is {w}x{h}");
        }
        Ok(())
    };
    let event = |button, release| MouseEvent {
        button,
        release,
        motion: false,
        mods: 0,
        x: 0,
        y: 0,
    };
    let extent = (w as u32, h as u32);
    match action {
        Action::Click(x, y, button) => {
            at(*x, *y)?;
            inj.mouse(&event(*button, false), *x, *y, extent);
            inj.mouse(&event(*button, true), *x, *y, extent);
        }
        Action::Scroll(x, y, wheel, notches) => {
            at(*x, *y)?;
            for _ in 0..*notches {
                inj.mouse(&event(*wheel, false), *x, *y, extent);
            }
        }
        Action::Type(text) => {
            if !inj.text(text)? {
                bail!("the text holds characters the US keymap cannot type, and no text field takes text input");
            }
        }
        Action::Keys(keys) => inj.keys(keys)?,
    }
    // Answered once the monitor has handled all of it.
    queue.roundtrip(&mut st)?;
    Ok(())
}
