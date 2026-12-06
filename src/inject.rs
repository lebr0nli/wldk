//! Terminal events -> virtual pointer and virtual keyboard requests.

use crate::ime::Ime;
use crate::input::{Button, KeyEvent, KeyKind, MouseEvent, ALT, CTRL, SHIFT, SUPER};
use crate::keymap::{functional_key, modifier_key, Keymaps};
use crate::log;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Write;
use std::os::fd::AsFd;
use wayland_client::protocol::wl_pointer;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
const PRESSED: u32 = 1;
const RELEASED: u32 = 0;
const KEYMAP_FORMAT_XKB_V1: u32 = 1;
/// One wheel notch, in the units libinput uses.
const WHEEL_STEP: f64 = 15.0;
const MODS: u8 = SHIFT | ALT | CTRL | SUPER;

/// The (left) key of a modifier bit, as evdev numbers it.
fn mod_key(bit: u8) -> u32 {
    match bit {
        SHIFT => 42,
        CTRL => 29,
        ALT => 56,
        _ => 125,
    }
}

pub struct Injector {
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    /// For text off the keymap.
    ime: Option<Ime>,
    km: Keymaps,
    buttons: Vec<u32>,
    /// Pressed keys: terminal key code -> (evdev code we pressed for it,
    /// modifier keys we pressed on our own for it).
    keys: HashMap<u32, (u32, u8)>,
    /// Modifier keys the terminal reports held (kitty protocol only).
    held: u8,
    /// Modifier keys we hold down on our own: the terminal reported the
    /// modifier but no key for it (a legacy terminal's Ctrl-C, a modifier
    /// set without a key press). See `hold_mods`.
    extra: u8,
    mods_sent: Option<u32>,
    pos: Option<(u32, u32)>,
    /// The terminal reports modifier keys (kitty protocol): mouse reports'
    /// own modifier bits are then redundant and incomplete (no super).
    kitty: bool,
}

impl Injector {
    pub fn new(
        pointer: ZwlrVirtualPointerV1,
        keyboard: ZwpVirtualKeyboardV1,
        ime: Option<Ime>,
        kitty: bool,
    ) -> Result<Injector> {
        let km = Keymaps::new()?;
        let inj = Injector {
            pointer,
            keyboard,
            ime,
            km,
            buttons: Vec::new(),
            keys: HashMap::new(),
            held: 0,
            extra: 0,
            mods_sent: None,
            pos: None,
            kitty,
        };
        inj.upload(&inj.km.base)?;
        Ok(inj)
    }

    /// Milliseconds of the monotonic clock, as compositors stamp input: one
    /// timeline for all the wldk processes that send a session input, so
    /// that two clicks seconds apart never look like a double click.
    fn time(&self) -> u32 {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        (t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000) as u32
    }

    fn upload(&self, keymap: &str) -> Result<()> {
        let fd = rustix::fs::memfd_create("wldk-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
        let mut f = std::fs::File::from(fd);
        f.write_all(keymap.as_bytes())?;
        f.write_all(b"\0")?;
        self.keyboard
            .keymap(KEYMAP_FORMAT_XKB_V1, f.as_fd(), keymap.len() as u32 + 1);
        Ok(())
    }

    fn set_mods(&mut self, mods: u8) {
        let mask = self.km.mask(mods);
        if self.mods_sent != Some(mask) {
            self.keyboard.modifiers(mask, 0, 0, 0);
            self.mods_sent = Some(mask);
        }
    }

    fn send_key(&self, evdev: u32, state: u32) {
        self.keyboard.key(self.time(), evdev, state);
    }

    /// Make `mods` the modifier state the way a keyboard would: by holding
    /// the modifier keys down. The state alone is not enough for a nested
    /// compositor (KWin follows modifier keys and ignores the state we
    /// send). Returns the keys pressed here, for `let_go_mods`.
    fn hold_mods(&mut self, mods: u8) -> u8 {
        let missing = mods & MODS & !(self.held | self.extra);
        for bit in [SHIFT, CTRL, ALT, SUPER] {
            if missing & bit != 0 {
                self.send_key(mod_key(bit), PRESSED);
            }
        }
        self.extra |= missing;
        self.set_mods(mods);
        missing
    }

    /// Release modifier keys `hold_mods` pressed (those still ours).
    fn let_go_mods(&mut self, bits: u8) {
        let bits = bits & self.extra;
        for bit in [SHIFT, CTRL, ALT, SUPER] {
            if bits & bit != 0 {
                self.send_key(mod_key(bit), RELEASED);
            }
        }
        self.extra &= !bits;
        self.set_mods(self.held | self.extra);
    }

    pub fn mouse(&mut self, ev: &MouseEvent, x: u32, y: u32, extent: (u32, u32)) {
        let p = self.pointer.clone();
        let t = self.time();
        if self.pos != Some((x, y)) {
            p.motion_absolute(t, x, y, extent.0, extent.1);
            self.pos = Some((x, y));
        }
        // Ctrl/Shift/Alt + click on a legacy terminal (a kitty-protocol one
        // reports the modifier keys themselves).
        let pressed = if !self.kitty && !ev.motion {
            self.hold_mods(ev.mods)
        } else {
            0
        };
        let code = match ev.button {
            Button::Left => Some(BTN_LEFT),
            Button::Middle => Some(BTN_MIDDLE),
            Button::Right => Some(BTN_RIGHT),
            Button::Back => Some(BTN_SIDE),
            Button::Forward => Some(BTN_EXTRA),
            Button::None => None,
            Button::WheelUp | Button::WheelDown | Button::WheelLeft | Button::WheelRight => {
                if !ev.release {
                    let (axis, sign) = match ev.button {
                        Button::WheelUp => (wl_pointer::Axis::VerticalScroll, -1),
                        Button::WheelDown => (wl_pointer::Axis::VerticalScroll, 1),
                        Button::WheelLeft => (wl_pointer::Axis::HorizontalScroll, -1),
                        _ => (wl_pointer::Axis::HorizontalScroll, 1),
                    };
                    p.axis_source(wl_pointer::AxisSource::Wheel);
                    p.axis_discrete(t, axis, WHEEL_STEP * sign as f64, sign);
                }
                None
            }
        };
        match code {
            Some(code) if !ev.motion => {
                let down = self.buttons.contains(&code);
                if ev.release && down {
                    p.button(t, code, wl_pointer::ButtonState::Released);
                    self.buttons.retain(|&b| b != code);
                } else if !ev.release && !down {
                    p.button(t, code, wl_pointer::ButtonState::Pressed);
                    self.buttons.push(code);
                }
            }
            None if ev.release && !ev.motion && ev.button == Button::None => {
                // A release that does not say which button: release them all.
                for b in std::mem::take(&mut self.buttons) {
                    p.button(t, b, wl_pointer::ButtonState::Released);
                }
            }
            _ => {}
        }
        p.frame();
        self.let_go_mods(pressed);
    }

    pub fn key(&mut self, ev: &KeyEvent) -> Result<()> {
        if let Some((evdev, bit)) = modifier_key(ev.code) {
            match ev.kind {
                KeyKind::Press | KeyKind::Repeat => {
                    if !self.keys.contains_key(&ev.code) {
                        if self.extra & bit != 0 && evdev == mod_key(bit) {
                            // We hold that very key already: it is the
                            // user's from now on.
                            self.extra &= !bit;
                        } else {
                            self.send_key(evdev, PRESSED);
                        }
                        self.keys.insert(ev.code, (evdev, 0));
                    }
                    self.held |= bit;
                    self.set_mods(self.held | self.extra);
                }
                KeyKind::Release => {
                    self.held &= !bit;
                    if let Some((k, _)) = self.keys.remove(&ev.code) {
                        self.send_key(k, RELEASED);
                    }
                    self.set_mods(self.held | self.extra);
                }
                KeyKind::Tap => {}
            }
            return Ok(());
        }
        let mods = ev.mods & MODS;
        match ev.kind {
            KeyKind::Release => {
                if let Some((k, pressed)) = self.keys.remove(&ev.code) {
                    self.send_key(k, RELEASED);
                    self.let_go_mods(pressed);
                }
                return Ok(());
            }
            // The compositor's client repeats a held key on its own.
            KeyKind::Repeat if self.keys.contains_key(&ev.code) => return Ok(()),
            _ => {}
        }
        let plain = mods & (CTRL | ALT | SUPER) == 0;
        let resolved = if let Some(k) = functional_key(ev.code) {
            Some((k, mods))
        } else if let Some(text) = ev.text.as_deref().filter(|_| plain) {
            // The text the key produced is what the user meant, whatever
            // their local layout: type that.
            let mut it = text.chars();
            let single = match (it.next(), it.next()) {
                (Some(c), None) => self.km.char_key(c),
                _ => None,
            };
            match single {
                Some((k, sh)) => Some((k, if sh { SHIFT } else { 0 })),
                None => {
                    self.text(text)?;
                    None
                }
            }
        } else if let Some(c) = char::from_u32(if plain { ev.code } else { ev.shortcut_key() }) {
            match self.km.char_key(c) {
                Some((k, sh)) => Some((k, mods | if sh { SHIFT } else { 0 })),
                None => {
                    if plain {
                        self.text(&c.to_string())?;
                    }
                    None
                }
            }
        } else {
            None
        };
        let Some((evdev, m)) = resolved else {
            log!("key: nothing to send for {ev:?}");
            return Ok(());
        };
        let pressed = self.hold_mods(m);
        self.send_key(evdev, PRESSED);
        if ev.kind == KeyKind::Tap {
            self.send_key(evdev, RELEASED);
            self.let_go_mods(pressed);
        } else {
            self.keys.insert(ev.code, (evdev, pressed));
        }
        Ok(())
    }

    /// Press and release keys named as xdotool names them, modifiers joined
    /// with +: ctrl+l, Return, alt+F4. All are looked up before any is sent.
    pub fn keys(&mut self, keys: &[String]) -> Result<()> {
        let mut taps = Vec::new();
        for combo in keys {
            let mut parts: Vec<&str> = combo.split('+').collect();
            let name = parts.pop().expect("split yields one at least");
            let mut mods = 0;
            for m in parts {
                mods |= match m.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => CTRL,
                    "shift" => SHIFT,
                    "alt" => ALT,
                    "super" => SUPER,
                    _ => bail!("{combo:?}: no modifier {m:?} (ctrl, shift, alt, super)"),
                };
            }
            let (k, sh) = self
                .km
                .named_key(name)
                .with_context(|| format!("{combo:?}: no key {name:?} on the US keymap"))?;
            taps.push((k, mods | if sh { SHIFT } else { 0 }));
        }
        for (k, mods) in taps {
            let pressed = self.hold_mods(mods);
            self.send_key(k, PRESSED);
            self.send_key(k, RELEASED);
            self.let_go_mods(pressed);
        }
        Ok(())
    }

    /// Whether `text` types on the base keymap (see `text`).
    pub fn can_type(&self, text: &str) -> bool {
        text.chars()
            .all(|c| c == '\0' || self.km.char_key(c).is_some())
    }

    /// Type text on the base keymap, or, when some of it is off the keymap,
    /// commit it whole through the input method. Returns false when it is
    /// neither: no text field takes text input. Never part of it: `rm 中/x`
    /// must not become `rm /x`. (A keymap of ours that held such characters
    /// would type other keys in a nested desktop, which reads keys with a
    /// keymap of its own.)
    pub fn text(&mut self, text: &str) -> Result<bool> {
        let text = text.replace("\r\n", "\n").replace('\0', "");
        if !self.can_type(&text) {
            let n = text.chars().count();
            if let Some(ime) = &self.ime {
                if ime.commit(&text)? {
                    log!("text: {n} characters, some off the US keymap; committed");
                    return Ok(true);
                }
            }
            log!("text: {n} characters, some off the US keymap, and no text field takes text input; not typed");
            return Ok(false);
        }
        for c in text.chars() {
            let (k, sh) = self.km.char_key(c).expect("checked above");
            let pressed = self.hold_mods(if sh { SHIFT } else { 0 });
            self.send_key(k, PRESSED);
            self.send_key(k, RELEASED);
            self.let_go_mods(pressed);
        }
        self.set_mods(self.held | self.extra);
        Ok(true)
    }

    /// Let go of everything: leaving, or the terminal lost focus.
    pub fn release_all(&mut self) {
        let t = self.time();
        for b in std::mem::take(&mut self.buttons) {
            self.pointer.button(t, b, wl_pointer::ButtonState::Released);
        }
        self.pointer.frame();
        for (_, (k, _)) in std::mem::take(&mut self.keys) {
            self.send_key(k, RELEASED);
        }
        self.let_go_mods(self.extra);
        self.held = 0;
        self.set_mods(0);
    }
}
