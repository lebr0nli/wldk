//! Wayland protocol state: the output, screencopy frames, output management.
//!
//! Event handlers only record what happened; `app` decides what to do.

use anyhow::{bail, Result};
use std::os::fd::{AsFd, OwnedFd};
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1, zwlr_output_configuration_v1, zwlr_output_head_v1,
    zwlr_output_manager_v1, zwlr_output_mode_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

pub struct Head {
    pub obj: zwlr_output_head_v1::ZwlrOutputHeadV1,
    pub scale: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapState {
    #[default]
    Idle,
    /// Waiting for the buffer parameters.
    Negotiating,
    Copying,
    Ready,
    Failed,
}

#[derive(Default)]
pub struct Capture {
    pub frame: Option<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1>,
    /// (width, height, stride) of the XRGB8888 buffer offered.
    pub buffer: Option<(u32, u32, u32)>,
    pub buffer_done: bool,
    /// What changed since the last copy into the same buffer (x, y, w, h),
    /// for a copy with damage.
    pub damage: Vec<(u32, u32, u32, u32)>,
    pub state: CapState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigResult {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Default)]
pub struct State {
    /// The output's current mode in pixels.
    pub output_size: Option<(i32, i32)>,
    pub head: Option<Head>,
    pub om_serial: Option<u32>,
    pub config_result: Option<ConfigResult>,
    pub cap: Capture,
    /// The device linux-dmabuf's default feedback names.
    pub dmabuf_device: Option<u64>,
}

/// A wl_shm XRGB8888 buffer the monitor copies frames into.
pub struct ShmBuffer {
    pub buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    ptr: *mut u8,
    len: usize,
    _fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

impl ShmBuffer {
    pub fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<State>,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<ShmBuffer> {
        if stride < width * 4 || width == 0 || height == 0 {
            bail!("bad buffer parameters {width}x{height} stride {stride}");
        }
        let len = stride as usize * height as usize;
        let fd = rustix::fs::memfd_create("wldk-frame", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, len as u64)?;
        // SAFETY: a fresh memfd of `len` bytes, mapped whole and shared with
        // nothing else in this process; unmapped only in Drop.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
                rustix::mm::MapFlags::SHARED,
                &fd,
                0,
            )?
        } as *mut u8;
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Xrgb8888,
            qh,
            (),
        );
        Ok(ShmBuffer {
            buffer,
            pool,
            ptr,
            len,
            _fd: fd,
            width,
            height,
            stride,
        })
    }

    pub fn matches(&self, width: u32, height: u32, stride: u32) -> bool {
        (self.width, self.height, self.stride) == (width, height, stride)
    }

    /// The pixels as they are, rows `stride` apart.
    pub fn data(&self) -> &[u8] {
        // SAFETY: our live mapping of `len` bytes. The monitor writes it
        // only between a copy request and `ready`, and wldk reads it after.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // SAFETY: our mapping, and no slice of it outlives `self`.
        unsafe {
            let _ = rustix::mm::munmap(self.ptr as *mut _, self.len);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            flags: WEnum::Value(f),
            width,
            height,
            ..
        } = event
        {
            if f.contains(wl_output::Mode::Current) {
                state.output_size = Some((width, height));
            }
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let cap = &mut state.cap;
        if cap.frame.as_ref() != Some(frame) {
            return; // for a frame already destroyed (ready or failed)
        }
        match event {
            Event::Buffer {
                format: WEnum::Value(wl_shm::Format::Xrgb8888),
                width,
                height,
                stride,
            } => cap.buffer = Some((width, height, stride)),
            Event::BufferDone => cap.buffer_done = true,
            Event::Damage {
                x,
                y,
                width,
                height,
            } => cap.damage.push((x, y, width, height)),
            Event::Ready { .. } => cap.state = CapState::Ready,
            Event::Failed => cap.state = CapState::Failed,
            _ => {}
        }
    }
}

impl Dispatch<zwlr_output_manager_v1::ZwlrOutputManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwlr_output_manager_v1::ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => {
                state.head = Some(Head {
                    obj: head,
                    scale: 1.0,
                })
            }
            zwlr_output_manager_v1::Event::Done { serial } => state.om_serial = Some(serial),
            _ => {}
        }
    }

    event_created_child!(State, zwlr_output_manager_v1::ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (zwlr_output_head_v1::ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<zwlr_output_head_v1::ZwlrOutputHeadV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwlr_output_head_v1::ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event;
        if let (Event::Scale { scale }, Some(h)) = (event, state.head.as_mut()) {
            h.scale = scale;
        }
    }

    event_created_child!(State, zwlr_output_head_v1::ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (zwlr_output_mode_v1::ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<zwlr_output_configuration_v1::ZwlrOutputConfigurationV1, ()> for State {
    fn event(
        state: &mut Self,
        cfg: &zwlr_output_configuration_v1::ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_configuration_v1::Event;
        let r = match event {
            Event::Succeeded => ConfigResult::Succeeded,
            Event::Failed => ConfigResult::Failed,
            Event::Cancelled => ConfigResult::Cancelled,
            _ => return,
        };
        state.config_result = Some(r);
        cfg.destroy();
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // A dev_t, in native byte order. (The format table's fd closes
        // with the event.)
        if let zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } = event {
            state.dmabuf_device = device.try_into().ok().map(u64::from_ne_bytes);
        }
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(State: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(State: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(State: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
delegate_noop!(State: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(State: zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1);
delegate_noop!(State: ignore zwlr_output_mode_v1::ZwlrOutputModeV1);
