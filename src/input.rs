//! Terminal input: bytes from the tty -> events with plain numbers.
//!
//! Knows the escape grammar (legacy keys, the kitty keyboard protocol, SGR
//! mouse reports, bracketed paste and the replies to our capability probe)
//! and nothing about Wayland.

/// Modifier bits, as the kitty keyboard protocol numbers them (`mods - 1`).
pub const SHIFT: u8 = 1;
pub const ALT: u8 = 2;
pub const CTRL: u8 = 4;
pub const SUPER: u8 = 8;

/// Key codes as the kitty keyboard protocol numbers them: C0 codes for
/// Escape, Enter, Tab and Backspace, private-use code points for the rest.
pub mod keys {
    pub const ESCAPE: u32 = 27;
    pub const ENTER: u32 = 13;
    pub const TAB: u32 = 9;
    pub const BACKSPACE: u32 = 127;
    pub const INSERT: u32 = 57348;
    pub const DELETE: u32 = 57349;
    pub const LEFT: u32 = 57350;
    pub const RIGHT: u32 = 57351;
    pub const UP: u32 = 57352;
    pub const DOWN: u32 = 57353;
    pub const PAGE_UP: u32 = 57354;
    pub const PAGE_DOWN: u32 = 57355;
    pub const HOME: u32 = 57356;
    pub const END: u32 = 57357;
    pub const F1: u32 = 57364;
    pub const KP_BEGIN: u32 = 57427;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
    /// Press and release: a legacy terminal reports no releases.
    Tap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    /// Unicode code point of the (unshifted) key, or a kitty functional code.
    pub code: u32,
    pub mods: u8,
    pub kind: KeyKind,
    /// The text the key produced, when the terminal reports it (kitty flag 16).
    pub text: Option<String>,
    /// The key in its place on a US keyboard, when that is another (kitty
    /// flag 4, the base layout key).
    pub base: Option<u32>,
}

impl KeyEvent {
    /// The key a shortcut means: this one, or, when it is off ASCII (Ctrl
    /// and the C key with a Russian or Zhuyin layout), the key in its place
    /// on a US keyboard, as GTK and Qt match shortcuts.
    pub fn shortcut_key(&self) -> u32 {
        match self.base {
            Some(base) if self.code > 0x7f => base,
            _ => self.code,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
    /// Motion with no button held.
    None,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub button: Button,
    /// `M` (press or motion) versus `m` (release).
    pub release: bool,
    pub motion: bool,
    pub mods: u8,
    /// Column/row (1-based) or pixel coordinates, as the terminal sent them:
    /// negative in pixels when the pointer is past the pane's top or left.
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// `ESC _ G i=<id>;<msg> ESC \`
    Graphics { id: u32, ok: bool },
    /// `CSI ? <flags> u`
    KittyKeyboard,
    /// `CSI ? <mode> ; <value> $ y`
    Mode { mode: u32, value: u32 },
    /// `CSI 6 ; <h> ; <w> t`
    CellSize { w: u32, h: u32 },
    /// `CSI 4 ; <h> ; <w> t`
    TextArea { w: u32, h: u32 },
    /// `CSI ? ... c`
    DeviceAttributes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Key(KeyEvent),
    /// Plain text: legacy typing, an IME commit.
    Text(String),
    Paste(String),
    Mouse(MouseEvent),
    Focus(bool),
    Reply(Reply),
}

const MAX_PENDING: usize = 64 * 1024;
const MAX_PASTE: usize = 16 * 1024 * 1024;
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
    paste: Option<Vec<u8>>,
    /// The terminal reports press/repeat/release (kitty flag 2): a key event
    /// without an event type is then a press, not a tap.
    pub kitty_events: bool,
}

enum Step {
    /// Consumed this many bytes, possibly producing an event.
    Done(usize, Option<Event>),
    /// The sequence is not complete yet.
    Incomplete,
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when a lone ESC is waiting: the caller should call `flush` if no
    /// more input arrives shortly.
    pub fn pending_escape(&self) -> bool {
        self.paste.is_none() && self.buf == [0x1b]
    }

    /// Feed bytes; returns every complete event.
    pub fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut i = 0;
        loop {
            if let Some(paste) = self.paste.as_mut() {
                let rest = &self.buf[i..];
                if let Some(end) = find(rest, PASTE_END) {
                    if paste.len() < MAX_PASTE {
                        paste.extend_from_slice(&rest[..end]);
                    }
                    let text = String::from_utf8_lossy(paste).into_owned();
                    self.paste = None;
                    out.push(Event::Paste(text));
                    i += end + PASTE_END.len();
                    continue;
                }
                // Keep a tail that could be the start of the terminator.
                let keep = (1..PASTE_END.len())
                    .rev()
                    .find(|&n| n <= rest.len() && rest.ends_with(&PASTE_END[..n]))
                    .unwrap_or(0);
                let take = rest.len() - keep;
                if paste.len() < MAX_PASTE {
                    paste.extend_from_slice(&rest[..take]);
                }
                i += take;
                break;
            }
            if i >= self.buf.len() {
                break;
            }
            match self.step(i) {
                Step::Done(n, ev) => {
                    i += n;
                    if let Some(ev) = ev {
                        push_merged(&mut out, ev);
                    }
                }
                Step::Incomplete => {
                    if self.buf.len() - i > MAX_PENDING {
                        // Garbage that never terminates: drop one byte.
                        i += 1;
                        continue;
                    }
                    break;
                }
            }
        }
        self.buf.drain(..i);
        out
    }

    /// No more bytes arrived: a pending lone ESC is the Escape key.
    pub fn flush(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        if self.pending_escape() {
            self.buf.clear();
            out.push(Event::Key(self.key(keys::ESCAPE, 0)));
        }
        out
    }

    fn key(&self, code: u32, mods: u8) -> KeyEvent {
        KeyEvent {
            code,
            mods,
            kind: KeyKind::Tap,
            text: None,
            base: None,
        }
    }

    fn step(&mut self, i: usize) -> Step {
        let b = &self.buf[i..];
        match b[0] {
            0x1b => {
                if b.len() < 2 {
                    return Step::Incomplete;
                }
                match b[1] {
                    b'[' => self.csi(i),
                    b'O' => {
                        if b.len() < 3 {
                            return Step::Incomplete;
                        }
                        let code = match b[2] {
                            b'P' => Some(keys::F1),
                            b'Q' => Some(keys::F1 + 1),
                            b'R' => Some(keys::F1 + 2),
                            b'S' => Some(keys::F1 + 3),
                            b'A' => Some(keys::UP),
                            b'B' => Some(keys::DOWN),
                            b'C' => Some(keys::RIGHT),
                            b'D' => Some(keys::LEFT),
                            b'H' => Some(keys::HOME),
                            b'F' => Some(keys::END),
                            b'M' => Some(keys::ENTER),
                            _ => None,
                        };
                        Step::Done(3, code.map(|c| Event::Key(self.key(c, 0))))
                    }
                    // Only kitty graphics replies (`ESC _ G`) are APC strings we
                    // asked for. We never ask for OSC or DCS replies, so `ESC ]`
                    // and `ESC P` stay Alt+] and Alt+P and cannot swallow input.
                    b'_' if b.len() < 3 => Step::Incomplete,
                    b'_' if b[2] == b'G' => match string_end(&b[2..]) {
                        Some((len, term)) => {
                            let body = &b[2..2 + len];
                            Step::Done(2 + len + term, parse_apc(body))
                        }
                        None => Step::Incomplete,
                    },
                    0x1b => Step::Done(1, Some(Event::Key(self.key(keys::ESCAPE, 0)))),
                    _ => {
                        // ESC + key = Alt + key.
                        match self.legacy_char(i + 1) {
                            Step::Done(n, Some(Event::Key(mut k))) => {
                                k.mods |= ALT;
                                Step::Done(1 + n, Some(Event::Key(k)))
                            }
                            Step::Done(n, Some(Event::Text(t))) => {
                                let c = t.chars().next().unwrap_or(' ');
                                let (code, mods) = char_key(c);
                                Step::Done(1 + n, Some(Event::Key(self.key(code, mods | ALT))))
                            }
                            Step::Done(n, _) => Step::Done(1 + n, None),
                            Step::Incomplete => Step::Incomplete,
                        }
                    }
                }
            }
            _ => self.legacy_char(i),
        }
    }

    /// One byte or UTF-8 character outside an escape sequence.
    fn legacy_char(&self, i: usize) -> Step {
        let b = &self.buf[i..];
        let c = b[0];
        let key = |code, mods| Step::Done(1, Some(Event::Key(self.key(code, mods))));
        match c {
            0x0d => key(keys::ENTER, 0),
            0x09 => key(keys::TAB, 0),
            0x7f => key(keys::BACKSPACE, 0),
            0x08 => key(keys::BACKSPACE, CTRL),
            0x00 => key(b' ' as u32, CTRL),
            0x01..=0x1a => key((b'a' + c - 1) as u32, CTRL),
            0x1b => key(keys::ESCAPE, 0),
            0x1c => key(b'\\' as u32, CTRL),
            0x1d => key(b']' as u32, CTRL),
            0x1e => key(b'^' as u32, CTRL),
            0x1f => key(b'/' as u32, CTRL),
            0x20..=0x7e => Step::Done(1, Some(Event::Text((c as char).to_string()))),
            _ => {
                let len = match c {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => return Step::Done(1, None),
                };
                if b.len() < len {
                    // A truncated sequence is only incomplete if what is
                    // there so far is valid continuation bytes.
                    if b[1..].iter().all(|&x| x & 0xc0 == 0x80) {
                        return Step::Incomplete;
                    }
                    return Step::Done(1, None);
                }
                match std::str::from_utf8(&b[..len]) {
                    Ok(s) => Step::Done(len, Some(Event::Text(s.to_string()))),
                    Err(_) => Step::Done(1, None),
                }
            }
        }
    }

    fn csi(&mut self, i: usize) -> Step {
        let b = &self.buf[i..];
        // ESC [ <params 0x30-0x3f>* <intermediates 0x20-0x2f>* <final 0x40-0x7e>
        // In a mouse report `-` is a sign (pixel coordinates past the
        // pane's edge), not an intermediate byte.
        let mouse = b.get(2) == Some(&b'<');
        let mut j = 2;
        while j < b.len() && ((0x30..=0x3f).contains(&b[j]) || (mouse && b[j] == b'-')) {
            j += 1;
        }
        let params_end = j;
        while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
            j += 1;
        }
        if j >= b.len() {
            return Step::Incomplete;
        }
        let fin = b[j];
        if !(0x40..=0x7e).contains(&fin) {
            // Not a CSI after all: drop the ESC and let the rest be parsed.
            return Step::Done(1, None);
        }
        let len = j + 1;
        let raw = &b[2..params_end];
        let inter = &b[params_end..j];
        let (prefix, params) = match raw.first() {
            Some(&p @ (b'<' | b'=' | b'>' | b'?')) => (Some(p), &raw[1..]),
            _ => (None, raw),
        };
        let params = std::str::from_utf8(params).unwrap_or("");
        let ev = self.csi_event(prefix, params, inter, fin);
        if ev == Some(Event::Text(String::new())) {
            // Bracketed paste start.
            self.paste = Some(Vec::new());
            return Step::Done(len, None);
        }
        Step::Done(len, ev)
    }

    fn csi_event(&self, prefix: Option<u8>, params: &str, inter: &[u8], fin: u8) -> Option<Event> {
        let fields: Vec<&str> = params.split(';').collect();
        // First number of each field (sub-parameters after ':').
        let num = |k: usize| -> Option<u32> {
            fields
                .get(k)
                .and_then(|f| f.split(':').next())
                .and_then(|s| s.parse().ok())
        };
        match (prefix, inter, fin) {
            (Some(b'<'), b"", b'M' | b'm') => {
                let int = |k: usize| fields.get(k)?.parse().ok();
                let (cb, x, y) = (num(0)?, int(1)?, int(2)?);
                Some(Event::Mouse(mouse(cb, x, y, fin == b'm')))
            }
            (Some(b'?'), b"", b'u') => Some(Event::Reply(Reply::KittyKeyboard)),
            (Some(b'?'), b"", b'c') => Some(Event::Reply(Reply::DeviceAttributes)),
            (Some(b'?'), b"$", b'y') => Some(Event::Reply(Reply::Mode {
                mode: num(0)?,
                value: num(1)?,
            })),
            (None, b"", b't') => match num(0)? {
                6 => Some(Event::Reply(Reply::CellSize {
                    h: num(1)?,
                    w: num(2)?,
                })),
                4 => Some(Event::Reply(Reply::TextArea {
                    h: num(1)?,
                    w: num(2)?,
                })),
                _ => None,
            },
            (None, b"", b'I') if params.is_empty() => Some(Event::Focus(true)),
            (None, b"", b'O') if params.is_empty() => Some(Event::Focus(false)),
            (None, b"", b'Z') => {
                let (mods, kind) = self.mods_kind(fields.get(1).copied());
                Some(Event::Key(KeyEvent {
                    code: keys::TAB,
                    mods: mods | SHIFT,
                    kind,
                    text: None,
                    base: None,
                }))
            }
            (None, b"", b'u') => {
                let mut sub = fields.first()?.split(':');
                let code: u32 = sub.next()?.parse().ok()?;
                let base = sub.nth(1).and_then(|b| b.parse().ok());
                let (mods, kind) = self.mods_kind(fields.get(1).copied());
                let text: Option<String> = fields.get(2).and_then(|t| {
                    let s: String = t
                        .split(':')
                        .filter_map(|c| c.parse::<u32>().ok().and_then(char::from_u32))
                        .collect();
                    (!s.is_empty()).then_some(s)
                });
                Some(Event::Key(KeyEvent {
                    code,
                    mods,
                    kind,
                    text,
                    base,
                }))
            }
            (None, b"", b'~') => {
                let n = num(0)?;
                let code = match n {
                    200 => return Some(Event::Text(String::new())), // paste start marker
                    201 => return None,
                    2 => keys::INSERT,
                    3 => keys::DELETE,
                    5 => keys::PAGE_UP,
                    6 => keys::PAGE_DOWN,
                    1 | 7 => keys::HOME,
                    4 | 8 => keys::END,
                    11..=15 => keys::F1 + (n - 11),
                    17..=21 => keys::F1 + 5 + (n - 17),
                    23 | 24 => keys::F1 + 10 + (n - 23),
                    keys::KP_BEGIN => keys::KP_BEGIN,
                    _ => return None,
                };
                let (mods, kind) = self.mods_kind(fields.get(1).copied());
                Some(Event::Key(KeyEvent {
                    code,
                    mods,
                    kind,
                    text: None,
                    base: None,
                }))
            }
            (
                None,
                b"",
                b'A' | b'B' | b'C' | b'D' | b'E' | b'F' | b'H' | b'P' | b'Q' | b'R' | b'S',
            ) => {
                let code = match fin {
                    b'A' => keys::UP,
                    b'B' => keys::DOWN,
                    b'C' => keys::RIGHT,
                    b'D' => keys::LEFT,
                    b'E' => keys::KP_BEGIN,
                    b'F' => keys::END,
                    b'H' => keys::HOME,
                    b'P' => keys::F1,
                    b'Q' => keys::F1 + 1,
                    b'R' => keys::F1 + 2,
                    _ => keys::F1 + 3,
                };
                let (mods, kind) = self.mods_kind(fields.get(1).copied());
                Some(Event::Key(KeyEvent {
                    code,
                    mods,
                    kind,
                    text: None,
                    base: None,
                }))
            }
            _ => None,
        }
    }

    /// `mods[:event]` -> (modifier bits, kind).
    fn mods_kind(&self, field: Option<&str>) -> (u8, KeyKind) {
        let default = if self.kitty_events {
            KeyKind::Press
        } else {
            KeyKind::Tap
        };
        let Some(field) = field else {
            return (0, default);
        };
        let mut sub = field.split(':');
        let mods = sub
            .next()
            .and_then(|m| m.parse::<u32>().ok())
            .map(|m| m.saturating_sub(1) as u8)
            .unwrap_or(0);
        let kind = match sub.next().and_then(|e| e.parse::<u32>().ok()) {
            Some(2) => KeyKind::Repeat,
            Some(3) => KeyKind::Release,
            Some(_) => KeyKind::Press,
            None => default,
        };
        (mods, kind)
    }
}

/// Typing `c` on a legacy terminal: which key and which modifiers.
pub fn char_key(c: char) -> (u32, u8) {
    if c.is_ascii_uppercase() {
        (c.to_ascii_lowercase() as u32, SHIFT)
    } else {
        (c as u32, 0)
    }
}

fn mouse(cb: u32, x: i32, y: i32, release: bool) -> MouseEvent {
    let mut mods = 0;
    if cb & 4 != 0 {
        mods |= SHIFT;
    }
    if cb & 8 != 0 {
        mods |= ALT;
    }
    if cb & 16 != 0 {
        mods |= CTRL;
    }
    let motion = cb & 32 != 0;
    let low = cb & 3;
    let button = if cb & 128 != 0 {
        match low {
            0 => Button::Back,
            1 => Button::Forward,
            _ => Button::None,
        }
    } else if cb & 64 != 0 {
        match low {
            0 => Button::WheelUp,
            1 => Button::WheelDown,
            2 => Button::WheelLeft,
            _ => Button::WheelRight,
        }
    } else {
        match low {
            0 => Button::Left,
            1 => Button::Middle,
            2 => Button::Right,
            _ => Button::None,
        }
    };
    MouseEvent {
        button,
        release,
        motion,
        mods,
        x,
        y,
    }
}

/// Body of an APC string: only kitty graphics replies (`G...;msg`) matter.
fn parse_apc(body: &[u8]) -> Option<Event> {
    let body = body.strip_prefix(b"G")?;
    let s = std::str::from_utf8(body).ok()?;
    let (keys, msg) = s.split_once(';').unwrap_or((s, ""));
    let id = keys
        .split(',')
        .find_map(|kv| kv.strip_prefix("i="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Some(Event::Reply(Reply::Graphics {
        id,
        ok: msg == "OK",
    }))
}

/// Find the end of an APC/OSC/DCS body: returns (body length, terminator length).
fn string_end(b: &[u8]) -> Option<(usize, usize)> {
    for (k, &c) in b.iter().enumerate() {
        if c == 0x07 {
            return Some((k, 1));
        }
        if c == 0x1b {
            if k + 1 >= b.len() {
                return None;
            }
            if b[k + 1] == b'\\' {
                return Some((k, 2));
            }
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn push_merged(out: &mut Vec<Event>, ev: Event) {
    if let Event::Text(t) = &ev {
        if let Some(Event::Text(prev)) = out.last_mut() {
            prev.push_str(t);
            return;
        }
    }
    out.push(ev);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u32, mods: u8, kind: KeyKind) -> Event {
        Event::Key(KeyEvent {
            code,
            mods,
            kind,
            text: None,
            base: None,
        })
    }

    #[test]
    fn legacy_text_and_controls() {
        let mut p = Parser::new();
        let ev = p.feed(b"hi\x03\r\x7f\x1c");
        assert_eq!(
            ev,
            vec![
                Event::Text("hi".into()),
                key(b'c' as u32, CTRL, KeyKind::Tap),
                key(keys::ENTER, 0, KeyKind::Tap),
                key(keys::BACKSPACE, 0, KeyKind::Tap),
                key(b'\\' as u32, CTRL, KeyKind::Tap),
            ]
        );
    }

    #[test]
    fn utf8_split_across_reads() {
        let mut p = Parser::new();
        let s = "中".as_bytes();
        assert!(p.feed(&s[..2]).is_empty());
        assert_eq!(p.feed(&s[2..]), vec![Event::Text("中".into())]);
    }

    #[test]
    fn lone_escape_needs_flush_and_alt_prefix() {
        let mut p = Parser::new();
        assert!(p.feed(b"\x1b").is_empty());
        assert!(p.pending_escape());
        assert_eq!(p.flush(), vec![key(keys::ESCAPE, 0, KeyKind::Tap)]);
        assert_eq!(p.feed(b"\x1bx"), vec![key(b'x' as u32, ALT, KeyKind::Tap)]);
        assert_eq!(
            p.feed(b"\x1bX"),
            vec![key(b'x' as u32, ALT | SHIFT, KeyKind::Tap)]
        );
        assert_eq!(
            p.feed(b"\x1b]\x1bP"),
            vec![
                key(b']' as u32, ALT, KeyKind::Tap),
                key(b'p' as u32, ALT | SHIFT, KeyKind::Tap)
            ]
        );
        assert_eq!(
            p.feed(b"\x1b_x"),
            vec![key(b'_' as u32, ALT, KeyKind::Tap), Event::Text("x".into())]
        );
    }

    #[test]
    fn legacy_cursor_and_function_keys() {
        let mut p = Parser::new();
        let ev = p.feed(b"\x1b[A\x1b[1;5D\x1bOP\x1b[15~\x1b[3;2~\x1b[Z");
        assert_eq!(
            ev,
            vec![
                key(keys::UP, 0, KeyKind::Tap),
                key(keys::LEFT, CTRL, KeyKind::Tap),
                key(keys::F1, 0, KeyKind::Tap),
                key(keys::F1 + 4, 0, KeyKind::Tap),
                key(keys::DELETE, SHIFT, KeyKind::Tap),
                key(keys::TAB, SHIFT, KeyKind::Tap),
            ]
        );
    }

    #[test]
    fn kitty_keys_with_events_and_text() {
        let mut p = Parser::new();
        p.kitty_events = true;
        let ev = p.feed(b"\x1b[97;;97u\x1b[97;1:3u\x1b[97;2;65u\x1b[57441;2u\x1b[1;1:3A\x1b[92;5u");
        assert_eq!(
            ev,
            vec![
                Event::Key(KeyEvent {
                    code: 97,
                    mods: 0,
                    kind: KeyKind::Press,
                    text: Some("a".into()),
                    base: None,
                }),
                key(97, 0, KeyKind::Release),
                Event::Key(KeyEvent {
                    code: 97,
                    mods: SHIFT,
                    kind: KeyKind::Press,
                    text: Some("A".into()),
                    base: None,
                }),
                key(57441, SHIFT, KeyKind::Press),
                key(keys::UP, 0, KeyKind::Release),
                key(92, CTRL, KeyKind::Press),
            ]
        );
        // Alternate keys (flag 4): code:shifted:base.
        assert_eq!(
            p.feed(b"\x1b[49:33;2:2u"),
            vec![key(49, SHIFT, KeyKind::Repeat)]
        );
        // Ctrl and the C key with a Zhuyin and a Russian layout, and with
        // AZERTY Ctrl and the key that types a, on the US Q key.
        let ev = p.feed(b"\x1b[12559::99;5u\x1b[1089::99;5u\x1b[97::113;5u");
        let shortcut: Vec<_> = ev
            .iter()
            .map(|e| match e {
                Event::Key(k) => (k.code, k.base, k.shortcut_key()),
                _ => panic!("{e:?}"),
            })
            .collect();
        assert_eq!(
            shortcut,
            [
                (12559, Some(99), 99),
                (1089, Some(99), 99),
                (97, Some(113), 97)
            ]
        );
    }

    #[test]
    fn sgr_mouse() {
        let mut p = Parser::new();
        let ev = p.feed(b"\x1b[<0;10;20M\x1b[<0;10;20m\x1b[<35;5;6M\x1b[<65;1;1M\x1b[<18;3;4M");
        assert_eq!(
            ev,
            vec![
                Event::Mouse(MouseEvent {
                    button: Button::Left,
                    release: false,
                    motion: false,
                    mods: 0,
                    x: 10,
                    y: 20
                }),
                Event::Mouse(MouseEvent {
                    button: Button::Left,
                    release: true,
                    motion: false,
                    mods: 0,
                    x: 10,
                    y: 20
                }),
                Event::Mouse(MouseEvent {
                    button: Button::None,
                    release: false,
                    motion: true,
                    mods: 0,
                    x: 5,
                    y: 6
                }),
                Event::Mouse(MouseEvent {
                    button: Button::WheelDown,
                    release: false,
                    motion: false,
                    mods: 0,
                    x: 1,
                    y: 1
                }),
                Event::Mouse(MouseEvent {
                    button: Button::Right,
                    release: false,
                    motion: false,
                    mods: CTRL,
                    x: 3,
                    y: 4
                }),
            ]
        );
    }

    #[test]
    fn sgr_mouse_past_the_edge() {
        // Pixel reports go negative above or left of the pane: `-` must not
        // end the CSI, or the rest would be typed into the session.
        let mut p = Parser::new();
        let ev = p.feed(b"\x1b[<35;76;-2M\x1b[<0;-3;-4m");
        assert_eq!(
            ev,
            vec![
                Event::Mouse(MouseEvent {
                    button: Button::None,
                    release: false,
                    motion: true,
                    mods: 0,
                    x: 76,
                    y: -2
                }),
                Event::Mouse(MouseEvent {
                    button: Button::Left,
                    release: true,
                    motion: false,
                    mods: 0,
                    x: -3,
                    y: -4
                }),
            ]
        );
    }

    #[test]
    fn probe_replies() {
        let mut p = Parser::new();
        let ev = p.feed(
            b"\x1b_Gi=31;OK\x1b\\\x1b[?15u\x1b[?1016;2$y\x1b[6;20;10t\x1b[4;600;1000t\x1b[?62;22c",
        );
        assert_eq!(
            ev,
            vec![
                Event::Reply(Reply::Graphics { id: 31, ok: true }),
                Event::Reply(Reply::KittyKeyboard),
                Event::Reply(Reply::Mode {
                    mode: 1016,
                    value: 2
                }),
                Event::Reply(Reply::CellSize { w: 10, h: 20 }),
                Event::Reply(Reply::TextArea { w: 1000, h: 600 }),
                Event::Reply(Reply::DeviceAttributes),
            ]
        );
        let ev = p.feed(b"\x1b_Gi=31;ENOENT:bad\x1b\\");
        assert_eq!(
            ev,
            vec![Event::Reply(Reply::Graphics { id: 31, ok: false })]
        );
    }

    #[test]
    fn bracketed_paste_split() {
        let mut p = Parser::new();
        assert!(p.feed(b"\x1b[200~hello\x1b[20").is_empty());
        assert_eq!(
            p.feed(b"1~x"),
            vec![Event::Paste("hello".into()), Event::Text("x".into())]
        );
        // A paste containing escape bytes stays text.
        assert_eq!(
            p.feed(b"\x1b[200~a\x1b[Ab\x1b[201~"),
            vec![Event::Paste("a\x1b[Ab".into())]
        );
    }

    #[test]
    fn incomplete_csi_waits() {
        let mut p = Parser::new();
        assert!(p.feed(b"\x1b[<0;10").is_empty());
        assert!(!p.pending_escape());
        assert!(p.flush().is_empty());
        assert_eq!(p.feed(b";20M").len(), 1);
    }
}
