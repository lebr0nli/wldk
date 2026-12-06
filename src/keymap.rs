//! The virtual keyboard's keymap: a plain US layout, and which keys type
//! which characters and modifiers on it.

use crate::input::{self, keys, ALT, CTRL, SHIFT, SUPER};
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use xkbcommon::xkb;

/// xkb keycodes are evdev codes + 8.
const EVDEV_OFFSET: u32 = 8;
const KEY_ENTER: u32 = 28;

pub struct Keymaps {
    /// Text of the base keymap (as the monitor will receive it).
    pub base: String,
    /// char -> (evdev code, needs shift)
    chars: HashMap<char, (u32, bool)>,
    /// keysym -> (evdev code, needs shift)
    syms: HashMap<u32, (u32, bool)>,
    shift: u32,
    ctrl: u32,
    alt: u32,
    logo: u32,
}

impl Keymaps {
    pub fn new() -> Result<Keymaps> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let km = xkb::Keymap::new_from_names(
            &ctx,
            "evdev",
            "pc105",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| anyhow!("cannot compile the US keymap (is xkeyboard-config installed?)"))?;
        let mut chars = HashMap::new();
        let mut syms = HashMap::new();
        let (min, max) = (km.min_keycode().raw(), km.max_keycode().raw());
        // Levels 0 and 1 (plain, shift); lowest keycode wins, so the main
        // block beats the keypad.
        for level in 0..2u32 {
            for kc in min..=max {
                let key = xkb::Keycode::new(kc);
                if km.num_layouts_for_key(key) == 0 || level >= km.num_levels_for_key(key, 0) {
                    continue;
                }
                for &sym in km.key_get_syms_by_level(key, 0, level) {
                    syms.entry(sym.raw())
                        .or_insert((kc - EVDEV_OFFSET, level == 1));
                    let u = xkb::keysym_to_utf32(sym);
                    if let Some(c) = char::from_u32(u).filter(|_| u != 0) {
                        chars.entry(c).or_insert((kc - EVDEV_OFFSET, level == 1));
                    }
                }
            }
        }
        let mask = |name: &str| -> Result<u32> {
            let i = km.mod_get_index(name);
            if i == xkb::MOD_INVALID {
                return Err(anyhow!("keymap has no {name} modifier"));
            }
            Ok(1 << i)
        };
        Ok(Keymaps {
            base: km.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1),
            shift: mask(xkb::MOD_NAME_SHIFT)?,
            ctrl: mask(xkb::MOD_NAME_CTRL)?,
            alt: mask(xkb::MOD_NAME_ALT)?,
            logo: mask(xkb::MOD_NAME_LOGO)?,
            chars,
            syms,
        })
    }

    /// Modifier bits (input::SHIFT...) -> xkb depressed mask of the base keymap.
    pub fn mask(&self, mods: u8) -> u32 {
        let mut m = 0;
        if mods & SHIFT != 0 {
            m |= self.shift;
        }
        if mods & CTRL != 0 {
            m |= self.ctrl;
        }
        if mods & ALT != 0 {
            m |= self.alt;
        }
        if mods & SUPER != 0 {
            m |= self.logo;
        }
        m
    }

    /// A character on the base keymap: (evdev code, needs shift).
    pub fn char_key(&self, c: char) -> Option<(u32, bool)> {
        match c {
            '\n' | '\r' => Some((KEY_ENTER, false)),
            _ => self.chars.get(&c).copied(),
        }
    }

    /// A key by name, as xdotool names them: a character, or an xkb keysym
    /// name (Return, F5, Page_Up, plus), in any case if need be.
    pub fn named_key(&self, name: &str) -> Option<(u32, bool)> {
        let mut chars = name.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            return self.char_key(c);
        }
        let name = match name.to_ascii_lowercase().as_str() {
            "enter" => "Return",
            "esc" => "Escape",
            _ => name,
        };
        let sym = match xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS) {
            s if s.raw() == 0 => xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE),
            s => s,
        };
        self.syms.get(&sym.raw()).copied()
    }
}

/// A kitty functional key (or Enter/Tab/Backspace/Escape) -> evdev code.
/// Text keys are not here: they go through `Keymaps::char_key`.
pub fn functional_key(code: u32) -> Option<u32> {
    let k = match code {
        keys::ESCAPE => 1,
        keys::ENTER => KEY_ENTER,
        keys::TAB => 15,
        keys::BACKSPACE => 14,
        keys::INSERT => 110,
        keys::DELETE => 111,
        keys::LEFT => 105,
        keys::RIGHT => 106,
        keys::UP => 103,
        keys::DOWN => 108,
        keys::PAGE_UP => 104,
        keys::PAGE_DOWN => 109,
        keys::HOME => 102,
        keys::END => 107,
        57358 => 58,  // caps lock
        57359 => 70,  // scroll lock
        57360 => 69,  // num lock
        57361 => 99,  // print screen
        57362 => 119, // pause
        57363 => 127, // menu (KEY_COMPOSE)
        // F1..F10, F11, F12, F13..F24
        57364..=57373 => 59 + (code - 57364),
        57374 => 87,
        57375 => 88,
        57376..=57387 => 183 + (code - 57376),
        // keypad 0..9
        57399 => 82,
        57400 => 79,
        57401 => 80,
        57402 => 81,
        57403 => 75,
        57404 => 76,
        57405 => 77,
        57406 => 71,
        57407 => 72,
        57408 => 73,
        57409 => 83,  // decimal
        57410 => 98,  // divide
        57411 => 55,  // multiply
        57412 => 74,  // subtract
        57413 => 78,  // add
        57414 => 96,  // enter
        57415 => 117, // equal
        57416 => 121, // separator
        // keypad arrows, page up/down, home, end, insert, delete: the main
        // block's keys, as with Num Lock off
        57417 => 105,
        57418 => 106,
        57419 => 103,
        57420 => 108,
        57421 => 104,
        57422 => 109,
        57423 => 102,
        57424 => 107,
        57425 => 110,
        57426 => 111,
        keys::KP_BEGIN => 76,
        // media
        57428 => 207, // play
        57429 => 201, // pause
        57430 => 164, // play/pause
        57432 => 166, // stop
        57433 => 208, // fast forward
        57434 => 168, // rewind
        57435 => 163, // next
        57436 => 165, // previous
        57437 => 167, // record
        57438 => 114, // volume down
        57439 => 115, // volume up
        57440 => 113, // mute
        _ => return modifier_key(code).map(|(k, _)| k),
    };
    Some(k)
}

/// A kitty modifier key code -> (evdev code, modifier bit).
pub fn modifier_key(code: u32) -> Option<(u32, u8)> {
    Some(match code {
        57441 => (42, SHIFT),  // left shift
        57442 => (29, CTRL),   // left control
        57443 => (56, ALT),    // left alt
        57444 => (125, SUPER), // left super
        57447 => (54, SHIFT),  // right shift
        57448 => (97, CTRL),   // right control
        57449 => (100, ALT),   // right alt
        57450 => (126, SUPER), // right super
        _ => return None,
    })
}

/// Is this event the "leave wldk" chord (Ctrl-\)?
pub fn is_quit(ev: &input::KeyEvent) -> bool {
    ev.shortcut_key() == '\\' as u32
        && ev.mods & (SHIFT | ALT | CTRL | SUPER) == CTRL
        && matches!(ev.kind, input::KeyKind::Press | input::KeyKind::Tap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functional_keys() {
        assert_eq!(functional_key(keys::ENTER), Some(28));
        assert_eq!(functional_key(keys::F1), Some(59));
        assert_eq!(functional_key(keys::F1 + 9), Some(68)); // F10
        assert_eq!(functional_key(keys::F1 + 10), Some(87)); // F11
        assert_eq!(functional_key(keys::F1 + 11), Some(88)); // F12
        assert_eq!(functional_key(57376), Some(183)); // F13
        assert_eq!(functional_key(57444), Some(125));
        assert_eq!(functional_key('a' as u32), None);
    }

    #[test]
    fn us_keymap_lookup() {
        let k = Keymaps::new().expect("keymap");
        assert_eq!(k.char_key('a'), Some((30, false)));
        assert_eq!(k.char_key('A'), Some((30, true)));
        assert_eq!(k.char_key('1'), Some((2, false)));
        assert_eq!(k.char_key('!'), Some((2, true)));
        assert_eq!(k.char_key(' '), Some((57, false)));
        assert_eq!(k.char_key('~'), Some((41, true)));
        assert_eq!(k.char_key('\n'), Some((28, false)));
        assert_eq!(k.char_key('中'), None);
        assert_eq!(k.mask(SHIFT | CTRL), 0b101);
        assert_eq!(k.mask(SUPER), 1 << 6);
        assert_eq!(k.named_key("Return"), Some((28, false)));
        assert_eq!(k.named_key("enter"), Some((28, false)));
        assert_eq!(k.named_key("F5"), Some((63, false)));
        assert_eq!(k.named_key("page_up"), Some((104, false)));
        assert_eq!(k.named_key("plus"), Some((13, true)));
        assert_eq!(k.named_key("L"), Some((38, true)));
        assert_eq!(k.named_key("/"), Some((53, false)));
        assert_eq!(k.named_key("NoSuchKey"), None);
    }
}
