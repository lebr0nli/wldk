//! Text the US keymap cannot type, committed as an input method commits
//! it: through input-method-v2 to the monitor, which hands it to the
//! text-input-v3 of the focused client. Only a client that enables
//! text-input for a text field takes it; a nested desktop and rootful
//! Xwayland never do.

use crate::{app, wl};
use anyhow::Result;
use std::time::{Duration, Instant};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::{
    self, ZwpInputMethodV2,
};

/// How long the focused client gets to enable its text-input.
const WAIT: Duration = Duration::from_millis(500);
/// Bytes of text per commit, well within a Wayland message.
const CHUNK: usize = 2048;

pub struct Ime {
    conn: Connection,
    manager: ZwpInputMethodManagerV2,
    seat: WlSeat,
}

#[derive(Default)]
struct State {
    /// Activated or deactivated since the last done.
    pending: Option<bool>,
    active: bool,
    /// Done events so far, as commit wants it.
    serial: u32,
    unavailable: bool,
}

impl Ime {
    /// None when the monitor offers no input-method-v2.
    pub fn new(
        conn: &Connection,
        globals: &GlobalList,
        qh: &QueueHandle<wl::State>,
        seat: &WlSeat,
    ) -> Option<Ime> {
        Some(Ime {
            conn: conn.clone(),
            manager: globals.bind(qh, 1..=1, ()).ok()?,
            seat: seat.clone(),
        })
    }

    /// Commit `text` to the focused text field, whole. Returns false, and
    /// commits nothing, when no text field takes text input.
    pub fn commit(&self, text: &str) -> Result<bool> {
        // An input method for this text only, on a queue of its own. The
        // monitor has one per seat: held, it would keep another wldk from
        // committing. And only once one is there does the monitor tell the
        // focused client to enable its text-input.
        let mut queue = self.conn.new_event_queue();
        let im = self
            .manager
            .get_input_method(&self.seat, &queue.handle(), ());
        let mut st = State::default();
        app::wait(&mut queue, &mut st, Instant::now() + WAIT, |s| {
            s.active || s.unavailable
        })?;
        let ok = st.active && !st.unavailable;
        let mut rest = text;
        while ok && !rest.is_empty() {
            let mut n = rest.len().min(CHUNK);
            while !rest.is_char_boundary(n) {
                n -= 1;
            }
            let (chunk, tail) = rest.split_at(n);
            im.commit_string(chunk.to_owned());
            im.commit(st.serial);
            // Keeps the socket from filling up, and the serial current.
            queue.roundtrip(&mut st)?;
            rest = tail;
        }
        im.destroy();
        self.conn.flush()?;
        Ok(ok)
    }
}

impl Dispatch<ZwpInputMethodV2, ()> for State {
    fn event(
        st: &mut Self,
        _: &ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_input_method_v2::Event;
        match event {
            Event::Activate => st.pending = Some(true),
            Event::Deactivate => st.pending = Some(false),
            Event::Done => {
                if let Some(a) = st.pending.take() {
                    st.active = a;
                }
                st.serial += 1;
            }
            Event::Unavailable => st.unavailable = true,
            _ => {}
        }
    }
}
