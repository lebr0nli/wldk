//! What wldk asks of a compositor, served here: wlr-screencopy (the
//! picture), wlr-virtual-pointer (the mouse) and wlr-output-management (the
//! size). The virtual keyboard is Smithay's own.

use crate::state::State;
use smithay::backend::input::{Axis, AxisSource, ButtonState, InputTime};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent};
use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};
use smithay::reexports::wayland_protocols_wlr::virtual_pointer::v1::server::{
    zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
    zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
};
use smithay::reexports::wayland_server::protocol::{
    wl_buffer::WlBuffer, wl_output, wl_pointer, wl_shm,
};
use smithay::reexports::wayland_server::{
    backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    WEnum,
};
use smithay::utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER};
use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};
use smithay::wayland::shm::{with_buffer_contents_mut, BufferData};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
pub struct WlrState {
    /// Screencopy frames waiting to be filled, and whether with damage.
    pending: Vec<(ZwlrScreencopyFrameV1, WlBuffer, bool)>,
    /// What each client last got.
    copied: HashMap<ClientId, Copied>,
    /// Output managers, each with the head object it got.
    managers: Vec<(ZwlrOutputManagerV1, ZwlrOutputHeadV1)>,
    serial: u32,
}

/// A part of the framebuffer, in its pixels.
pub type Damage = Rectangle<i32, Physical>;

/// The frame a client last got, the buffer it went into, and what changed
/// in the framebuffer since: the next copy into the same buffer needs only
/// that, and says so in its damage.
struct Copied {
    seq: u64,
    buffer: WlBuffer,
    damage: Vec<Damage>,
}

impl WlrState {
    /// Whether a client waits for a copy.
    pub fn copy_waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Forget the clients that are gone.
    pub fn retain_clients(&mut self, alive: impl Fn(&ClientId) -> bool) {
        self.copied.retain(|id, _| alive(id));
    }

    /// A frame changed `damage` of the framebuffer.
    pub fn add_damage(&mut self, damage: &[Damage]) {
        for c in self.copied.values_mut() {
            // Only what is not there yet: a frame's damage mostly repeats
            // the last one's, and would otherwise be copied twice.
            for d in damage {
                let new = d.subtract_rects(c.damage.iter().copied());
                c.damage.extend(new);
            }
            // Past a few rectangles, one box costs less to copy and check.
            if c.damage.len() > 32 {
                c.damage = c
                    .damage
                    .iter()
                    .copied()
                    .reduce(|a, b| a.merge(b))
                    .into_iter()
                    .collect();
            }
        }
    }

    pub fn new<D>(dh: &DisplayHandle) -> WlrState
    where
        D: GlobalDispatch<ZwlrScreencopyManagerV1, ()>
            + GlobalDispatch<ZwlrVirtualPointerManagerV1, ()>
            + GlobalDispatch<ZwlrOutputManagerV1, ()>
            + 'static,
    {
        dh.create_global::<D, ZwlrScreencopyManagerV1, ()>(3, ());
        dh.create_global::<D, ZwlrVirtualPointerManagerV1, ()>(2, ());
        dh.create_global::<D, ZwlrOutputManagerV1, ()>(4, ());
        WlrState {
            serial: 1,
            ..Default::default()
        }
    }
}

// ---- screencopy -------------------------------------------------------------

/// What a frame was offered: the framebuffer's size when it was created.
pub struct FrameData {
    width: i32,
    height: i32,
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_screencopy_manager_v1::Request;
        let frame = match request {
            // The whole output either way: wldk never asks for a region.
            Request::CaptureOutput { frame, .. } | Request::CaptureOutputRegion { frame, .. } => {
                frame
            }
            _ => return,
        };
        let (width, height) = state.pixel_size();
        let frame = data_init.init(frame, FrameData { width, height });
        frame.buffer(
            wl_shm::Format::Xrgb8888,
            width as u32,
            height as u32,
            width as u32 * 4,
        );
        if frame.version() >= 3 {
            frame.buffer_done();
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, FrameData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        _: &FrameData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_screencopy_frame_v1::Request;
        match request {
            Request::Copy { buffer } => state.wlr.pending.push((frame.clone(), buffer, false)),
            Request::CopyWithDamage { buffer } => {
                state.wlr.pending.push((frame.clone(), buffer, true))
            }
            _ => return,
        }
        // A copy with damage may already be due (a new client, a picture
        // changed since): a frame finds out. If not, it waits for the next
        // commit, and an idle desktop stays idle.
        state.schedule_frame();
    }

    fn destroyed(state: &mut Self, _: ClientId, frame: &ZwlrScreencopyFrameV1, _: &FrameData) {
        state.wlr.pending.retain(|(f, _, _)| f != frame);
    }
}

/// Fill the frames that can be filled: a plain copy at once, a copy with
/// damage when something changed since that client's last one. Into the
/// buffer a client had last time, only what changed since is copied.
pub fn serve_screencopy(state: &mut State) {
    let pending = std::mem::take(&mut state.wlr.pending);
    let (width, height) = state.pixel_size();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    for (frame, buffer, with_damage) in pending {
        if !frame.is_alive() {
            continue;
        }
        let client = frame.client().map(|c| c.id());
        let last = client.as_ref().and_then(|c| state.wlr.copied.get(c));
        if with_damage && last.is_some_and(|c| c.seq >= state.frame_seq) {
            state.wlr.pending.push((frame, buffer, true));
            continue;
        }
        let full = Rectangle::from_size((width, height).into());
        let rects: Vec<Damage> = match last.filter(|c| c.buffer == buffer) {
            Some(c) => c
                .damage
                .iter()
                .filter_map(|d| d.intersection(full))
                .collect(),
            None => vec![full],
        };
        let data = frame.data::<FrameData>().expect("frame data");
        if (data.width, data.height) != (width, height) || !copy_into(state, &buffer, &rects) {
            // Resized since the frame was offered, or a buffer we cannot fill.
            frame.failed();
            continue;
        }
        if let Some(c) = client {
            let copied = Copied {
                seq: state.frame_seq,
                buffer: buffer.clone(),
                damage: Vec::new(),
            };
            state.wlr.copied.insert(c, copied);
        }
        if frame.version() >= 2 && with_damage {
            for r in &rects {
                frame.damage(
                    r.loc.x as u32,
                    r.loc.y as u32,
                    r.size.w as u32,
                    r.size.h as u32,
                );
            }
        }
        frame.flags(zwlr_screencopy_frame_v1::Flags::empty());
        let secs = now.as_secs();
        frame.ready((secs >> 32) as u32, secs as u32, now.subsec_nanos());
    }
}

/// Copy these parts of the framebuffer into a client's shm buffer.
fn copy_into(state: &State, buffer: &WlBuffer, rects: &[Damage]) -> bool {
    let fb = &state.framebuffer;
    let (w, h, src_stride) = (fb.width(), fb.height(), fb.stride());
    // SAFETY: pixman's image owns stride * height bytes, and `fb` stays
    // borrowed while `src` lives.
    let src = unsafe { std::slice::from_raw_parts(fb.data() as *const u8, src_stride * h) };
    with_buffer_contents_mut(buffer, |ptr, len, d: BufferData| {
        let ok_format = matches!(
            d.format,
            wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888
        );
        if !ok_format
            || d.width as usize != w
            || d.height as usize != h
            || (d.stride as usize) < w * 4
        {
            return false;
        }
        // SAFETY: Smithay keeps the pool mapped, ptr..ptr+len, during this
        // closure.
        let dst = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        let (off, stride) = (d.offset as usize, d.stride as usize);
        if off + (h - 1) * stride + w * 4 > dst.len() {
            return false;
        }
        for r in rects {
            let (x, rw) = (r.loc.x as usize * 4, r.size.w as usize * 4);
            for y in r.loc.y as usize..(r.loc.y + r.size.h) as usize {
                let s = y * src_stride + x;
                let o = off + y * stride + x;
                dst[o..o + rw].copy_from_slice(&src[s..s + rw]);
            }
        }
        true
    })
    .unwrap_or(false)
}

// ---- virtual pointer -----------------------------------------------------------

/// A scroll being put together until `frame`.
#[derive(Default)]
pub struct PointerData {
    axis: Mutex<Option<AxisFrame>>,
}

impl GlobalDispatch<ZwlrVirtualPointerManagerV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_virtual_pointer_manager_v1::Request;
        match request {
            Request::CreateVirtualPointer { id, .. }
            | Request::CreateVirtualPointerWithOutput { id, .. } => {
                data_init.init(id, PointerData::default());
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrVirtualPointerV1, PointerData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        data: &PointerData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_virtual_pointer_v1::Request;
        let Some(pointer) = state.seat.get_pointer() else {
            return;
        };
        match request {
            Request::Motion { time, dx, dy } => {
                let pos = pointer.current_location() + Point::from((dx, dy));
                motion_to(state, pos, time);
            }
            Request::MotionAbsolute {
                time,
                x,
                y,
                x_extent,
                y_extent,
            } => {
                if x_extent == 0 || y_extent == 0 {
                    return;
                }
                let size = state.logical_size();
                let pos = Point::<f64, Logical>::from((
                    x as f64 / x_extent as f64 * size.w as f64,
                    y as f64 / y_extent as f64 * size.h as f64,
                ));
                motion_to(state, pos, time);
            }
            Request::Button {
                time,
                button,
                state: s,
            } => {
                let pressed = matches!(s, WEnum::Value(wl_pointer::ButtonState::Pressed));
                let serial = SERIAL_COUNTER.next_serial();
                if pressed && !pointer.is_grabbed() {
                    state.focus_under(pointer.current_location(), serial);
                }
                pointer.button(
                    state,
                    &ButtonEvent {
                        button,
                        state: if pressed {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        },
                        serial,
                        time: InputTime::from_millis(time),
                    },
                );
            }
            Request::Axis { time, axis, value } => {
                let mut a = data.axis.lock().unwrap();
                let f = a
                    .take()
                    .unwrap_or_else(|| AxisFrame::new(InputTime::from_millis(time)));
                *a = Some(f.value(to_axis(axis), value));
            }
            Request::AxisSource { axis_source } => {
                let source = match axis_source {
                    WEnum::Value(wl_pointer::AxisSource::Finger) => AxisSource::Finger,
                    WEnum::Value(wl_pointer::AxisSource::Continuous) => AxisSource::Continuous,
                    WEnum::Value(wl_pointer::AxisSource::WheelTilt) => AxisSource::WheelTilt,
                    _ => AxisSource::Wheel,
                };
                let mut a = data.axis.lock().unwrap();
                let f = a
                    .take()
                    .unwrap_or_else(|| AxisFrame::new(InputTime::from_millis(0)));
                *a = Some(f.source(source));
            }
            Request::AxisStop { time, axis } => {
                let mut a = data.axis.lock().unwrap();
                let f = a
                    .take()
                    .unwrap_or_else(|| AxisFrame::new(InputTime::from_millis(time)));
                *a = Some(f.stop(to_axis(axis)));
            }
            Request::AxisDiscrete {
                time,
                axis,
                value,
                discrete,
            } => {
                let mut a = data.axis.lock().unwrap();
                let f = a
                    .take()
                    .unwrap_or_else(|| AxisFrame::new(InputTime::from_millis(time)));
                let ax = to_axis(axis);
                *a = Some(f.value(ax, value).v120(ax, discrete * 120));
            }
            Request::Frame => {
                if let Some(f) = data.axis.lock().unwrap().take() {
                    pointer.axis(state, f);
                }
                pointer.frame(state);
            }
            _ => {}
        }
    }
}

fn to_axis(axis: WEnum<wl_pointer::Axis>) -> Axis {
    match axis {
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Axis::Horizontal,
        _ => Axis::Vertical,
    }
}

/// Move the pointer, honouring a locked pointer (the cursor stays, the
/// client gets the movement as relative motion).
fn motion_to(state: &mut State, pos: Point<f64, Logical>, time: u32) {
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    let size = state.logical_size();
    let pos = Point::from((
        pos.x.clamp(0.0, size.w as f64 - 1.0),
        pos.y.clamp(0.0, size.h as f64 - 1.0),
    ));
    let delta = pos - pointer.current_location();
    let mut locked = false;
    if let Some(surface) = state.focused_surface() {
        with_pointer_constraint(&surface, &pointer, |c| {
            if let Some(c) = c {
                if c.is_active() && matches!(&*c, PointerConstraint::Locked(_)) {
                    locked = true;
                }
            }
        });
    }
    let under = state.surface_under(if locked {
        pointer.current_location()
    } else {
        pos
    });
    if !locked {
        pointer.motion(
            state,
            under.clone(),
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(time),
            },
        );
    }
    pointer.relative_motion(
        state,
        under.clone(),
        &RelativeMotionEvent {
            delta,
            delta_unaccel: delta,
            time: InputTime::from_millis(time),
        },
    );
    if let Some((surface, _)) = under {
        state.activate_constraint(&surface, &pointer);
    }
}

// ---- output management ----------------------------------------------------------

/// A mode object's size.
pub struct ModeData(i32, i32);

/// What a configuration asks of our head.
#[derive(Default)]
pub struct HeadConfig {
    size: Option<(i32, i32)>,
    scale: Option<f64>,
}

pub struct ConfigData {
    serial: u32,
    /// Heads enabled (true) or disabled, as the client asked.
    heads: Mutex<Vec<(bool, Option<ZwlrOutputConfigurationHeadV1>)>>,
}

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for State {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());
        let Ok(head) =
            client.create_resource::<ZwlrOutputHeadV1, (), State>(dh, manager.version(), ())
        else {
            return;
        };
        manager.head(&head);
        describe_head(state, dh, client, &head);
        manager.done(state.wlr.serial);
        state.wlr.managers.push((manager, head));
    }
}

fn describe_head(state: &State, dh: &DisplayHandle, client: &Client, head: &ZwlrOutputHeadV1) {
    let output: &Output = &state.output;
    let (w, h) = state.pixel_size();
    head.name(output.name());
    head.description(output.description());
    head.physical_size(0, 0);
    if let Ok(mode) = client.create_resource::<ZwlrOutputModeV1, ModeData, State>(
        dh,
        head.version(),
        ModeData(w, h),
    ) {
        head.mode(&mode);
        mode.size(w, h);
        mode.refresh(60_000);
        mode.preferred();
        head.enabled(1);
        head.current_mode(&mode);
    }
    head.position(0, 0);
    head.transform(wl_output::Transform::Normal);
    head.scale(output.current_scale().fractional_scale());
}

/// The output changed: tell every manager, under a new serial.
pub fn output_changed(state: &mut State) {
    state.wlr.serial += 1;
    let dh = state.dh.clone();
    let managers: Vec<_> = state
        .wlr
        .managers
        .iter()
        .filter(|(m, _)| m.is_alive())
        .cloned()
        .collect();
    for (manager, head) in &managers {
        if let Some(client) = manager.client() {
            describe_head(state, &dh, &client, head);
        }
        manager.done(state.wlr.serial);
    }
    state.wlr.managers = managers;
}

impl Dispatch<ZwlrOutputManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                data_init.init(
                    id,
                    ConfigData {
                        serial,
                        heads: Mutex::new(Vec::new()),
                    },
                );
            }
            zwlr_output_manager_v1::Request::Stop => {
                manager.finished();
                state.wlr.managers.retain(|(m, _)| m != manager);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputHeadV1, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwlrOutputHeadV1,
        _: zwlr_output_head_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<ZwlrOutputModeV1, ModeData> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwlrOutputModeV1,
        _: zwlr_output_mode_v1::Request,
        _: &ModeData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ConfigData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        config: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &ConfigData,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_configuration_v1::Request;
        match request {
            Request::EnableHead { id, .. } => {
                let ch = data_init.init(id, Mutex::new(HeadConfig::default()));
                data.heads.lock().unwrap().push((true, Some(ch)));
            }
            Request::DisableHead { .. } => data.heads.lock().unwrap().push((false, None)),
            Request::Apply | Request::Test => {
                let apply = matches!(request, Request::Apply);
                if data.serial != state.wlr.serial {
                    config.cancelled();
                    return;
                }
                let heads = data.heads.lock().unwrap();
                // One head, and it cannot be switched off.
                let Some((true, Some(ch))) = heads.first() else {
                    config.failed();
                    return;
                };
                let want = ch.data::<Mutex<HeadConfig>>().map(|m| {
                    let m = m.lock().unwrap();
                    (m.size, m.scale)
                });
                let (size, scale) = want.unwrap_or((None, None));
                let (w, h) = size.unwrap_or(state.pixel_size());
                let scale = scale.unwrap_or(state.output.current_scale().fractional_scale());
                drop(heads);
                if !apply {
                    config.succeeded();
                    return;
                }
                match state.set_mode(w, h, scale) {
                    Ok(()) => config.succeeded(),
                    Err(e) => {
                        tracing::warn!("output configuration: {e}");
                        config.failed();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, Mutex<HeadConfig>> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &Mutex<HeadConfig>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_output_configuration_head_v1::Request;
        let mut c = data.lock().unwrap();
        match request {
            Request::SetMode { mode } => {
                if let Some(ModeData(w, h)) = mode.data::<ModeData>() {
                    c.size = Some((*w, *h));
                }
            }
            Request::SetCustomMode { width, height, .. } => c.size = Some((width, height)),
            Request::SetScale { scale } => c.scale = Some(scale),
            _ => {}
        }
    }
}
