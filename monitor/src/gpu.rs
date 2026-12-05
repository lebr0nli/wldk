//! Clients' GPU buffers (linux-dmabuf). The monitor draws with pixman, in
//! memory, and takes a dmabuf in one of two ways, chosen at start:
//!
//! - With a GPU and a working EGL driver for it, GLES imports the dmabuf,
//!   draws what changed into a texture of its own and copies that into
//!   memory. The CPU never reads GPU memory itself, which can be slow
//!   (uncached, or across the bus).
//! - With only a device that cannot draw (a virtual machine's display, a
//!   server's BMC), clients have no GPU to draw on: most use shared memory,
//!   and the few that allocate on the device themselves (Hyprland) hand over
//!   ordinary memory, which pixman maps.
//! - With no DRM device at all, /dev/udmabuf if this user can open it: it
//!   makes dmabufs of ordinary memory, which KWin 6.8 draws into in
//!   software. pixman maps those too.
//!
//! Otherwise (a GPU without a hardware EGL driver that libglvnd finds, or
//! nothing to open) there is no linux-dmabuf, and clients use shared memory.
//! The driver is the system's, found by libglvnd: the distribution's when wldk
//! is built with cargo, the one under /run/opengl-driver when wldk is from Nix.

use crate::state::State;
use anyhow::{anyhow, Result};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer, Fourcc};
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::renderer::gles::{ffi, GlesRenderer, GlesTexture};
use smithay::backend::renderer::pixman::{
    PixmanError, PixmanFrame, PixmanRenderer, PixmanTarget, PixmanTexture,
};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
    Bind, Color32F, ContextId, DebugFlags, ExportMem, Frame, ImportDma, ImportDmaWl, ImportMem,
    ImportMemWl, Offscreen, Renderer, RendererSuper, Texture, TextureFilter,
};
use smithay::reexports::pixman;
use smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::{Buffer as BufferCoord, Physical, Rectangle, Size, Transform};
use smithay::wayland::compositor::SurfaceData;
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufState};
use std::cell::RefCell;
use std::ffi::CStr;
use std::os::unix::fs::MetadataExt;

/// The pixman renderer, with a GPU to copy dmabufs out of when there is one.
#[derive(Debug)]
pub struct Render {
    pixman: PixmanRenderer,
    gpu: Option<Gpu>,
}

#[derive(Debug)]
struct Gpu {
    gles: GlesRenderer,
    /// Its render node, which clients are told to allocate on.
    device: u64,
    /// What dmabufs are drawn into to be copied out; it grows to the
    /// largest copy.
    target: Option<GlesTexture>,
}

/// A surface's latest dmabuf contents, in memory. Wayland damage is against
/// the surface's previous picture, which may be in another buffer, so the
/// copy belongs to the surface, not to the buffer.
struct Copied {
    size: Size<i32, BufferCoord>,
    pixels: Vec<u8>,
    texture: PixmanTexture,
}

/// What the GPU copies into: R, G, B, A bytes, which GLES can always read.
const COPY_FORMAT: Fourcc = Fourcc::Abgr8888;

impl Render {
    pub fn new() -> Result<Render> {
        let pixman = PixmanRenderer::new().map_err(|e| anyhow!("pixman renderer: {e:?}"))?;
        Ok(Render { pixman, gpu: gpu() })
    }

    /// linux-dmabuf, if this machine has a device for it (see the module).
    pub fn dmabuf_global(
        &self,
        state: &mut DmabufState,
        dh: &DisplayHandle,
    ) -> Option<DmabufGlobal> {
        let device = match &self.gpu {
            Some(g) => g.device,
            None => display_only_device().or_else(udmabuf_device)?,
        };
        let formats = self.dmabuf_formats();
        let feedback = DmabufFeedbackBuilder::new(device, formats)
            .build()
            .map_err(|e| tracing::warn!("dmabuf feedback: {e}"))
            .ok()?;
        Some(state.create_global_with_default_feedback::<State>(dh, &feedback))
    }

    /// Whether a client's new dmabuf can be used, before it is.
    pub fn check_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        match &mut self.gpu {
            Some(g) => g
                .gles
                .import_dmabuf(dmabuf, None)
                .map(drop)
                .map_err(|e| format!("{e:?}")),
            None => self
                .pixman
                .import_dmabuf(dmabuf, None)
                .map(drop)
                .map_err(|e| format!("{e:?}")),
        }
        .map_err(|e| tracing::warn!("dmabuf import: {e}"))
        .is_ok()
    }
}

/// The GPU copies `region` of `dmabuf` into `pixels`, a whole buffer of
/// COPY_FORMAT. It draws the region into the target first: a dmabuf can
/// always be drawn from, but not every driver reads one back (virgl does
/// not).
fn copy_out(
    g: &mut Gpu,
    dmabuf: &Dmabuf,
    region: Rectangle<i32, BufferCoord>,
    pixels: &mut [u8],
) -> Result<(), PixmanError> {
    let fail = |e| {
        tracing::warn!("dmabuf copy: {e:?}");
        PixmanError::ImportFailed
    };
    let texture = g.gles.import_dmabuf(dmabuf, None).map_err(fail)?;
    let need = region.size;
    let have = g.target.as_ref().map_or((0, 0).into(), |t| t.size());
    if have.w < need.w || have.h < need.h {
        let size = (have.w.max(need.w), have.h.max(need.h)).into();
        g.target = Some(
            Offscreen::<GlesTexture>::create_buffer(&mut g.gles, COPY_FORMAT, size)
                .map_err(fail)?,
        );
    }
    let target = g.target.as_mut().expect("made above");
    let size = target.size();
    let mut fb = g.gles.bind(target).map_err(fail)?;
    let dst = Rectangle::<i32, Physical>::from_size((need.w, need.h).into());
    let mut frame = g
        .gles
        .render(&mut fb, (size.w, size.h).into(), Transform::Normal)
        .map_err(fail)?;
    // Clear first: the texture is blended over what the target last held.
    frame
        .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[dst])
        .map_err(fail)?;
    Frame::render_texture_from_to(
        &mut frame,
        &texture,
        region.to_f64(),
        dst,
        &[dst],
        &[],
        Transform::Normal,
        1.0,
    )
    .map_err(fail)?;
    // No wait on the sync point: the readback below is in the same GL
    // context, which orders it after the draw.
    let _ = frame.finish().map_err(fail)?;
    // No flip: Smithay draws into a texture top row first, the order
    // copy_framebuffer returns.
    let mapping = g
        .gles
        .copy_framebuffer(&fb, Rectangle::from_size(need), COPY_FORMAT)
        .map_err(fail)?;
    let copied = g.gles.map_texture(&mapping).map_err(fail)?;
    let stride = dmabuf.size().w as usize * 4;
    let row = need.w as usize * 4;
    let (x, y) = (region.loc.x as usize * 4, region.loc.y as usize);
    for (i, src) in copied.chunks_exact(row).take(need.h as usize).enumerate() {
        let o = (y + i) * stride + x;
        pixels[o..o + row].copy_from_slice(src);
    }
    Ok(())
}

/// A GPU with a working hardware EGL driver, by its render node.
fn gpu() -> Option<Gpu> {
    // Only a GPU has a render node: without one, EGL is not even loaded.
    let render_node = std::fs::read_dir("/dev/dri")
        .ok()?
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("renderD"));
    if !render_node {
        return None;
    }
    let gpu = egl_gpu();
    if gpu.is_none() {
        // eprintln, not tracing (off unless WLDK_MONITOR_LOG is set): users
        // read this in wldk.log.
        eprintln!(
            "wldk: no hardware EGL driver for this GPU: no GPU buffers (linux-dmabuf), \
             so programs draw on the CPU, and those that only draw on a GPU, such as \
             Hyprland, cannot run. wldk from Nix looks for drivers in /run/opengl-driver."
        );
    }
    gpu
}

fn egl_gpu() -> Option<Gpu> {
    // Smithay aborts when it cannot load libEGL.
    // SAFETY: libEGL's initialisers are those Smithay runs next anyway.
    if unsafe { libloading::Library::new("libEGL.so.1") }.is_err() {
        return None;
    }
    for device in EGLDevice::enumerate().ok()? {
        if device.is_software() {
            continue;
        }
        let Some(node) = device.render_device_path().ok() else {
            continue;
        };
        // SAFETY: nothing else in this process makes EGL displays.
        let display = unsafe { EGLDisplay::new(device) };
        let gles = display
            .and_then(|d| EGLContext::new(&d))
            .map_err(|e| format!("{e}"))
            .and_then(|c| {
                // SAFETY: the context is made here, on this thread, and
                // never leaves it.
                unsafe { GlesRenderer::new(c) }.map_err(|e| format!("{e:?}"))
            });
        match (gles, std::fs::metadata(&node)) {
            (Ok(mut gles), Ok(meta)) => {
                // A DRM device can still draw in software (kms_swrast, on a
                // virtual GPU without 3D), which its EGL device does not
                // say; GL does, as mutter and KWin ask it. Clients could not
                // allocate on its render node, and software GLES copies cost
                // far more CPU than pixman.
                let renderer = gles
                    .with_context(|gl| {
                        // SAFETY: GL_RENDERER is a NUL-terminated string the
                        // driver owns, or null.
                        unsafe {
                            let p = gl.GetString(ffi::RENDERER);
                            (!p.is_null())
                                .then(|| CStr::from_ptr(p.cast()).to_string_lossy().into_owned())
                        }
                    })
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let lower = renderer.to_ascii_lowercase();
                if ["llvmpipe", "softpipe", "swrast"]
                    .iter()
                    .any(|s| lower.contains(s))
                {
                    tracing::info!("{}: draws in software ({renderer})", node.display());
                    continue;
                }
                tracing::info!("linux-dmabuf on {}, copied out by its GPU", node.display());
                return Some(Gpu {
                    gles,
                    device: meta.rdev(),
                    target: None,
                });
            }
            (Err(e), _) => tracing::info!("{}: no GLES ({e})", node.display()),
            (_, Err(e)) => tracing::info!("{}: {e}", node.display()),
        }
    }
    None
}

/// A DRM device that only displays (it has no render node) and that this
/// user can open.
fn display_only_device() -> Option<u64> {
    for e in std::fs::read_dir("/dev/dri").ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") {
            continue;
        }
        let Ok(nodes) = std::fs::read_dir(format!("/sys/class/drm/{name}/device/drm")) else {
            continue;
        };
        if nodes
            .flatten()
            .any(|n| n.file_name().to_string_lossy().starts_with("renderD"))
        {
            continue;
        }
        let path = e.path();
        if std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .is_err()
        {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        tracing::info!("linux-dmabuf on {}, which only displays", path.display());
        return Some(meta.rdev());
    }
    None
}

/// /dev/udmabuf, if there is no DRM device and this user can open it. Not
/// beside a GPU, whose memory clients could then hand over for pixman to
/// read.
fn udmabuf_device() -> Option<u64> {
    let drm = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten();
    if drm.map(|e| e.file_name()).any(|n| {
        let n = n.to_string_lossy();
        n.starts_with("card") || n.starts_with("renderD")
    }) {
        return None;
    }
    let path = "/dev/udmabuf";
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .ok()?;
    let meta = std::fs::metadata(path).ok()?;
    tracing::info!("linux-dmabuf on {path}, which makes dmabufs of memory");
    Some(meta.rdev())
}

impl RendererSuper for Render {
    type Error = PixmanError;
    type TextureId = PixmanTexture;
    type Framebuffer<'buffer> = PixmanTarget<'buffer>;
    type Frame<'frame, 'buffer>
        = PixmanFrame<'frame, 'buffer>
    where
        'buffer: 'frame;
}

impl Renderer for Render {
    fn context_id(&self) -> ContextId<PixmanTexture> {
        self.pixman.context_id()
    }
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), PixmanError> {
        self.pixman.downscale_filter(filter)
    }
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), PixmanError> {
        self.pixman.upscale_filter(filter)
    }
    fn set_debug_flags(&mut self, flags: DebugFlags) {
        self.pixman.set_debug_flags(flags)
    }
    fn debug_flags(&self) -> DebugFlags {
        self.pixman.debug_flags()
    }
    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut PixmanTarget<'buffer>,
        output_size: Size<i32, Physical>,
        dst_transform: Transform,
    ) -> Result<PixmanFrame<'frame, 'buffer>, PixmanError>
    where
        'buffer: 'frame,
    {
        // GLES frees the dmabufs clients destroyed only when it finishes a
        // frame, and here it draws only when a dmabuf is copied.
        if let Some(g) = &mut self.gpu {
            let _ = g.gles.cleanup_texture_cache();
        }
        self.pixman.render(framebuffer, output_size, dst_transform)
    }
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), PixmanError> {
        self.pixman.wait(sync)
    }
    fn cleanup_texture_cache(&mut self) -> Result<(), PixmanError> {
        self.pixman.cleanup_texture_cache()
    }
}

impl Bind<pixman::Image<'static, 'static>> for Render {
    fn bind<'a>(
        &mut self,
        target: &'a mut pixman::Image<'static, 'static>,
    ) -> Result<PixmanTarget<'a>, PixmanError> {
        self.pixman.bind(target)
    }
}

impl ImportMem for Render {
    fn import_memory(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, BufferCoord>,
        flipped: bool,
    ) -> Result<PixmanTexture, PixmanError> {
        self.pixman.import_memory(data, format, size, flipped)
    }
    fn update_memory(
        &mut self,
        texture: &PixmanTexture,
        data: &[u8],
        region: Rectangle<i32, BufferCoord>,
    ) -> Result<(), PixmanError> {
        self.pixman.update_memory(texture, data, region)
    }
    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
        self.pixman.mem_formats()
    }
}

impl ImportMemWl for Render {
    fn import_shm_buffer(
        &mut self,
        buffer: &WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<PixmanTexture, PixmanError> {
        // The surface now shows shared memory, which its dmabuf copy lacks:
        // drop the copy, so that the next dmabuf is copied whole.
        if let Some(c) = surface.and_then(|s| s.data_map.get::<RefCell<Option<Copied>>>()) {
            c.borrow_mut().take();
        }
        self.pixman.import_shm_buffer(buffer, surface, damage)
    }
    fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> {
        self.pixman.shm_formats()
    }
}

impl ImportDma for Render {
    fn dmabuf_formats(&self) -> smithay::backend::allocator::format::FormatSet {
        match &self.gpu {
            Some(g) => g.gles.dmabuf_formats(),
            None => self.pixman.dmabuf_formats(),
        }
    }

    /// A dmabuf of no particular surface: all of it, every time.
    fn import_dmabuf(
        &mut self,
        dmabuf: &Dmabuf,
        damage: Option<&[Rectangle<i32, BufferCoord>]>,
    ) -> Result<PixmanTexture, PixmanError> {
        let Some(g) = &mut self.gpu else {
            return self.pixman.import_dmabuf(dmabuf, damage);
        };
        let size = dmabuf.size();
        let mut pixels = vec![0; size.w as usize * size.h as usize * 4];
        copy_out(g, dmabuf, Rectangle::from_size(size), &mut pixels)?;
        self.pixman.import_memory(&pixels, COPY_FORMAT, size, false)
    }
}

impl ImportDmaWl for Render {
    /// A surface's new dmabuf: what changed is copied into the surface's
    /// picture (all of it, the first time or after a resize).
    fn import_dma_buffer(
        &mut self,
        buffer: &WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<PixmanTexture, PixmanError> {
        let dmabuf =
            smithay::wayland::dmabuf::get_dmabuf(buffer).map_err(|_| PixmanError::ImportFailed)?;
        let Some(surface) = surface.filter(|_| self.gpu.is_some()) else {
            return self.import_dmabuf(dmabuf, Some(damage));
        };
        let g = self.gpu.as_mut().expect("checked above");
        let size = dmabuf.size();
        let full = Rectangle::from_size(size);
        let mut copied = surface
            .data_map
            .get_or_insert(|| RefCell::new(None::<Copied>))
            .borrow_mut();
        if let Some(c) = copied.as_mut().filter(|c| c.size == size) {
            let changed = damage
                .iter()
                .filter_map(|d| d.intersection(full))
                .reduce(|a, b| a.merge(b));
            if let Some(region) = changed {
                copy_out(g, dmabuf, region, &mut c.pixels)?;
                self.pixman.update_memory(&c.texture, &c.pixels, region)?;
            }
            return Ok(c.texture.clone());
        }
        let mut pixels = vec![0; size.w as usize * size.h as usize * 4];
        copy_out(g, dmabuf, full, &mut pixels)?;
        let texture = self
            .pixman
            .import_memory(&pixels, COPY_FORMAT, size, false)?;
        *copied = Some(Copied {
            size,
            pixels,
            texture: texture.clone(),
        });
        Ok(texture)
    }
}
