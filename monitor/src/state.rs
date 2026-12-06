//! The compositor: Smithay's protocol states, a one-output kiosk layout, and
//! a pixman framebuffer in memory (clients' GPU buffers: `gpu.rs`).

use crate::gpu::Render;
use crate::wlr;
use anyhow::{anyhow, Result};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::Bind;
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, PopupKind, PopupManager, Space, Window,
};
use smithay::backend::input::{Event, InputEvent, KeyboardKeyEvent};
use smithay::input::dnd::{DnDGrab, DndGrabHandler, GrabType, Source};
use smithay::input::keyboard::{FilterResult, XkbConfig};
use smithay::input::pointer::{CursorImageStatus, Focus, PointerHandle};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::{
    generic::Generic, timer::TimeoutAction, timer::Timer, Interest, LoopHandle, LoopSignal, Mode as CalloopMode,
    PostAction,
};
use smithay::reexports::pixman;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_output, wl_seat, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{Client, DisplayHandle, Resource};
use smithay::utils::{Clock, ClockSource, Logical, Monotonic, Point, Rectangle, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::dmabuf::{
    DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::compositor::{
    get_parent, is_sync_subsurface, with_states, CompositorClientState, CompositorHandler, CompositorState,
    SurfaceData,
};
use smithay::wayland::fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState};
use smithay::wayland::input_method::{self, InputMethodHandler, InputMethodManagerState, InputMethodSeat};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraintsHandler, PointerConstraintsState};
use smithay::wayland::presentation::{PresentationState, Refresh};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    set_data_device_focus, DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::text_input::{TextInputActivation, TextInputManagerState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::virtual_keyboard::{
    VirtualKeyboardBackend, VirtualKeyboardHandler, VirtualKeyboardManagerState, VirtualKeyboardSpecialEvent,
};
use std::collections::HashSet;
use std::time::Duration;

const CLEAR: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
/// One frame at most this often.
const FRAME: Duration = Duration::from_millis(16);
const REFRESH_MHZ: i32 = 60_000;

/// How a toplevel is placed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// Fills the output (a desktop, an app's main window).
    Maximized,
    /// Its own size, centred: has a parent or a fixed size.
    Dialog,
}

pub struct State {
    pub dh: DisplayHandle,
    pub loop_signal: LoopSignal,
    loop_handle: LoopHandle<'static, State>,
    /// A frame is due (and its timer armed).
    frame_scheduled: bool,
    clock: Clock<Monotonic>,
    pub space: Space<Window>,
    popups: PopupManager,
    pub output: Output,
    pub seat: Seat<State>,

    compositor: CompositorState,
    xdg_shell: XdgShellState,
    _xdg_decoration: XdgDecorationState,
    shm: ShmState,
    _output_manager: OutputManagerState,
    seat_state: SeatState<State>,
    data_device: DataDeviceState,
    primary: PrimarySelectionState,
    _viewporter: ViewporterState,
    _presentation: PresentationState,
    _fractional: FractionalScaleManagerState,
    _constraints: PointerConstraintsState,
    _relative: RelativePointerManagerState,
    _virtual_keyboard: VirtualKeyboardManagerState,
    _input_method: InputMethodManagerState,
    _text_input: TextInputManagerState,
    _single_pixel: SinglePixelBufferState,
    shortcuts_inhibit: KeyboardShortcutsInhibitState,
    dmabuf: DmabufState,
    _dmabuf_global: Option<DmabufGlobal>,

    renderer: Render,
    /// The picture, X8R8G8B8 in the output's pixels.
    pub framebuffer: pixman::Image<'static, 'static>,
    damage_tracker: OutputDamageTracker,
    /// The framebuffer holds no valid picture (new, or resized).
    fresh: bool,
    /// Counts frames that changed something: screencopy waits on it.
    pub frame_seq: u64,
    /// Toplevels laid out as dialogs.
    dialogs: HashSet<WlSurface>,
    /// Toplevels already placed: dialogs centred, maximized ones checked to
    /// have taken their size.
    placed: HashSet<WlSurface>,

    pub wlr: wlr::WlrState,
    /// Every client, with a second handle on its socket (see `flush`).
    pub clients: Vec<(ClientId, std::os::unix::net::UnixStream)>,
    /// Clients whose socket we wait on to drain.
    draining: HashSet<ClientId>,
}

impl State {
    pub fn new(
        dh: DisplayHandle,
        loop_signal: LoopSignal,
        loop_handle: LoopHandle<'static, State>,
    ) -> Result<State> {
        let mut seat_state = SeatState::new();
        let mut seat: Seat<State> = seat_state.new_wl_seat(&dh, "seat0");
        // A keyboard and a pointer for the whole life of the session, as on
        // a real machine: clients never see them come and go.
        seat.add_keyboard(XkbConfig::default(), 600, 25)
            .map_err(|e| anyhow!("keyboard: {e:?}"))?;
        seat.add_pointer();

        let output = Output::new(
            "HEADLESS-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "wldk".into(),
                model: "virtual monitor".into(),
                serial_number: String::new(),
            },
        );
        let _ = output.create_global::<State>(&dh);
        let mode = OutputMode {
            size: (1920, 1080).into(),
            refresh: REFRESH_MHZ,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        let framebuffer = new_framebuffer(mode.size.w, mode.size.h)?;
        let damage_tracker = OutputDamageTracker::from_output(&output);
        let wlr = wlr::WlrState::new::<State>(&dh);
        let renderer = Render::new()?;
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = renderer.dmabuf_global(&mut dmabuf_state, &dh);

        Ok(State {
            // Version 6: clients take their scale from us (send_scale), not
            // from the output. Hyprland's nested backend wants nothing less.
            compositor: CompositorState::new_v6::<State>(&dh),
            xdg_shell: XdgShellState::new::<State>(&dh),
            _xdg_decoration: XdgDecorationState::new::<State>(&dh),
            shm: ShmState::new::<State>(&dh, vec![]),
            _output_manager: OutputManagerState::new_with_xdg_output::<State>(&dh),
            data_device: DataDeviceState::new::<State>(&dh),
            primary: PrimarySelectionState::new::<State>(&dh),
            _viewporter: ViewporterState::new::<State>(&dh),
            _presentation: PresentationState::new::<State>(&dh, Monotonic::ID as u32),
            _fractional: FractionalScaleManagerState::new::<State>(&dh),
            _constraints: PointerConstraintsState::new::<State>(&dh),
            _relative: RelativePointerManagerState::new::<State>(&dh),
            _virtual_keyboard: VirtualKeyboardManagerState::new::<State, _>(&dh, |_| true),
            // wldk commits text the US keymap cannot type through an input
            // method of its own, which hands it to the focused text-input.
            _input_method: InputMethodManagerState::new::<State, _>(&dh, |_| true),
            _text_input: TextInputManagerState::new::<State>(&dh),
            _single_pixel: SinglePixelBufferState::new::<State>(&dh),
            shortcuts_inhibit: KeyboardShortcutsInhibitState::new::<State>(&dh),
            seat_state,
            seat,
            dh,
            loop_signal,
            loop_handle,
            frame_scheduled: false,
            clock: Clock::new(),
            space,
            popups: PopupManager::default(),
            output,
            renderer,
            dmabuf: dmabuf_state,
            _dmabuf_global: dmabuf_global,
            framebuffer,
            damage_tracker,
            fresh: true,
            frame_seq: 0,
            dialogs: HashSet::new(),
            placed: HashSet::new(),
            wlr,
            clients: Vec::new(),
            draining: HashSet::new(),
        })
    }

    /// The output's size in logical (layout) coordinates.
    pub fn logical_size(&self) -> Size<i32, Logical> {
        self.space
            .output_geometry(&self.output)
            .map(|g| g.size)
            .unwrap_or_else(|| (1, 1).into())
    }

    /// The output's size in pixels.
    pub fn pixel_size(&self) -> (i32, i32) {
        (
            self.framebuffer.width() as i32,
            self.framebuffer.height() as i32,
        )
    }

    /// Send what we have for the clients. A client that reads slower than
    /// we write (a nested desktop under a long paste) leaves data behind,
    /// which the pure-Rust server never retries on its own: wait for its
    /// socket to drain, as libwayland does, and flush it again then.
    pub fn flush(&mut self) {
        let mut handle = self.dh.backend_handle();
        self.clients
            .retain(|(id, _)| handle.get_client_data(id.clone()).is_ok());
        self.wlr
            .retain_clients(|id| handle.get_client_data(id.clone()).is_ok());
        for (id, fd) in &self.clients {
            let blocked = matches!(handle.flush(Some(id.clone())), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
            if !blocked || self.draining.contains(id) {
                continue;
            }
            let Ok(fd) = fd.try_clone() else { continue };
            let id2 = id.clone();
            let source = Generic::new(fd, Interest::WRITE, CalloopMode::Level);
            let armed = self
                .loop_handle
                .insert_source(source, move |_, _, state: &mut State| {
                    let mut h = state.dh.backend_handle();
                    match h.flush(Some(id2.clone())) {
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            Ok(PostAction::Continue)
                        }
                        _ => {
                            state.draining.remove(&id2);
                            Ok(PostAction::Remove)
                        }
                    }
                });
            if armed.is_ok() {
                self.draining.insert(id.clone());
            }
        }
    }

    /// A frame soon (at most one per FRAME): something was committed, the
    /// output changed, or a copy is waiting. Nothing happens otherwise, so an
    /// idle desktop costs no wakeups at all.
    pub fn schedule_frame(&mut self) {
        if self.frame_scheduled {
            return;
        }
        self.frame_scheduled = true;
        let armed = self
            .loop_handle
            .insert_source(Timer::from_duration(FRAME), |_, _, state| {
                state.frame_scheduled = false;
                state.frame();
                TimeoutAction::Drop
            });
        if armed.is_err() {
            self.frame_scheduled = false;
        }
    }

    /// Render if anything changed, then let clients draw their next frame.
    pub fn frame(&mut self) {
        // Only for a copy someone waits for. wldk asks for the next one when
        // the terminal has room for it, so none waits while it is detached or
        // still sending the last picture over a slow link. Clients then wait
        // for their frame callback, as for a window out of sight, and the next
        // copy request brings a frame with all that changed since.
        if !self.wlr.copy_waiting() {
            self.space.refresh();
            self.popups.cleanup();
            self.flush();
            return;
        }
        let age = if self.fresh { 0 } else { 1 };
        let damage = {
            let Ok(mut target) = self.renderer.bind(&mut self.framebuffer) else {
                return;
            };
            match smithay::desktop::space::render_output::<
                _,
                WaylandSurfaceRenderElement<Render>,
                _,
                _,
            >(
                &self.output,
                &mut self.renderer,
                &mut target,
                1.0,
                age,
                [&self.space],
                &[],
                &mut self.damage_tracker,
                CLEAR,
            ) {
                Ok(r) => r.damage.cloned().unwrap_or_default(),
                Err(e) => {
                    tracing::warn!("render: {e:?}");
                    Vec::new()
                }
            }
        };
        self.fresh = false;
        if !damage.is_empty() {
            self.frame_seq += 1;
            self.wlr.add_damage(&damage);
        }

        let now = self.clock.now();
        let output = self.output.clone();
        let mut feedback = OutputPresentationFeedback::new(&output);
        for window in self.space.elements() {
            window.send_frame(
                &output,
                Duration::from(now),
                Some(Duration::ZERO),
                |_, _| Some(output.clone()),
            );
            window.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(output.clone()),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }
        feedback.presented::<_, Monotonic>(
            now,
            Refresh::fixed(Duration::from_millis(16)),
            0,
            wp_presentation_feedback::Kind::empty(),
        );

        self.space.refresh();
        self.popups.cleanup();
        wlr::serve_screencopy(self);
        self.flush();
    }

    /// Change the output's size (pixels) and scale; everything follows.
    pub fn set_mode(&mut self, width: i32, height: i32, scale: f64) -> Result<()> {
        if !(1..=16384).contains(&width)
            || !(1..=16384).contains(&height)
            || !(0.25..=8.0).contains(&scale)
        {
            return Err(anyhow!("bad mode {width}x{height} @ {scale}"));
        }
        let mode = OutputMode {
            size: (width, height).into(),
            refresh: REFRESH_MHZ,
        };
        let scale = if scale.fract() == 0.0 {
            Scale::Integer(scale as i32)
        } else {
            Scale::Fractional(scale)
        };
        self.framebuffer = new_framebuffer(width, height)?;
        self.output
            .change_current_state(Some(mode), None, Some(scale), None);
        self.output.set_preferred(mode);
        self.space.map_output(&self.output, (0, 0));
        self.damage_tracker = OutputDamageTracker::from_output(&self.output);
        self.fresh = true;
        self.relayout();
        wlr::output_changed(self);
        self.schedule_frame();
        Ok(())
    }

    /// Maximized windows fill the output; dialogs are centred again on their
    /// next commit.
    fn relayout(&mut self) {
        let size = self.logical_size();
        let scale = self.output.current_scale().fractional_scale();
        self.placed.clear();
        for window in self.space.elements().cloned().collect::<Vec<_>>() {
            let Some(toplevel) = window.toplevel() else {
                continue;
            };
            let surface = toplevel.wl_surface().clone();
            // Tell the surfaces about the (new) scale.
            smithay::wayland::compositor::with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |s, states, _| send_scale(s, states, scale),
                |_, _, _| true,
            );
            if !self.dialogs.contains(&surface) {
                toplevel.with_pending_state(|s| {
                    s.size = Some(size);
                    s.states.set(xdg_toplevel::State::Maximized);
                });
                if toplevel.is_initial_configure_sent() {
                    toplevel.send_pending_configure();
                }
                self.space.map_element(window, (0, 0), false);
            }
        }
    }

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space.element_under(pos).and_then(|(window, loc)| {
            window
                .surface_under(pos - loc.to_f64(), smithay::desktop::WindowSurfaceType::ALL)
                .map(|(s, p)| (s, (p + loc).to_f64()))
        })
    }

    /// Focus and raise the window under the pointer (a click).
    pub fn focus_under(&mut self, pos: Point<f64, Logical>, serial: Serial) {
        if let Some((window, _)) = self.space.element_under(pos).map(|(w, l)| (w.clone(), l)) {
            self.focus_window(&window, serial);
        }
    }

    fn focus_window(&mut self, window: &Window, serial: Serial) {
        self.space.raise_element(window, true);
        let surface = window.toplevel().map(|t| t.wl_surface().clone());
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, surface, serial);
        }
        for w in self.space.elements() {
            // Not before a window's initial configure: that one carries its
            // placement, decided on its first commit.
            if let Some(t) = w.toplevel().filter(|t| t.is_initial_configure_sent()) {
                t.send_pending_configure();
            }
        }
    }

    /// Activate the pointer constraint of the surface under the pointer.
    pub fn activate_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<State>) {
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(c) = constraint {
                if !c.is_active() {
                    c.activate();
                }
            }
        });
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(window) = self
            .space
            .elements()
            .find(|w| w.toplevel().map(|t| t.wl_surface()) == Some(&root))
        else {
            return;
        };
        let Some(window_geo) = self.space.element_geometry(window) else {
            return;
        };
        let mut target = Rectangle::from_size(self.logical_size());
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_geo.loc;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }
}

fn new_framebuffer(w: i32, h: i32) -> Result<pixman::Image<'static, 'static>> {
    pixman::Image::new(pixman::FormatCode::X8R8G8B8, w as usize, h as usize, true)
        .map_err(|_| anyhow!("cannot allocate a {w}x{h} framebuffer"))
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("our client data")
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        // A surface new since the last layout learns the scale here.
        let scale = self.output.current_scale().fractional_scale();
        with_states(surface, |states| send_scale(surface, states, scale));
        self.schedule_frame();
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self
                .space
                .elements()
                .find(|w| w.toplevel().map(|t| t.wl_surface()) == Some(&root))
            {
                window.on_commit();
            }
        }

        // Toplevels: decide the placement on the initial configure, centre a
        // dialog once it has a size, and see that a maximized one took it.
        let found = self
            .space
            .elements()
            .find(|w| w.toplevel().map(|t| t.wl_surface()) == Some(surface))
            .cloned();
        if let Some(window) = found {
            let toplevel = window.toplevel().expect("wayland window").clone();
            let initial_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .map(|d| d.lock().unwrap().initial_configure_sent)
                    .unwrap_or(true)
            });
            if !initial_sent {
                let fixed = with_states(surface, |states| {
                    let mut cached = states
                        .cached_state
                        .get::<smithay::wayland::shell::xdg::SurfaceCachedState>();
                    let c = cached.current();
                    c.min_size == c.max_size && c.min_size.w > 0
                });
                tracing::info!(
                    "new toplevel {:?}: parent {}, fixed size {}",
                    with_states(surface, |states| states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .and_then(|d| d.lock().unwrap().app_id.clone())),
                    toplevel.parent().is_some(),
                    fixed
                );
                let placement = if toplevel.parent().is_some() || fixed {
                    Placement::Dialog
                } else {
                    Placement::Maximized
                };
                if placement == Placement::Maximized {
                    let size = self.logical_size();
                    toplevel.with_pending_state(|s| {
                        s.size = Some(size);
                        s.states.set(xdg_toplevel::State::Maximized);
                    });
                } else {
                    self.dialogs.insert(surface.clone());
                }
                toplevel.send_configure();
            } else if self.dialogs.contains(surface) && !self.placed.contains(surface) {
                let geo = window.geometry();
                if geo.size.w > 0 && geo.size.h > 0 {
                    let out = self.logical_size();
                    let loc = ((out.w - geo.size.w) / 2, (out.h - geo.size.h) / 2);
                    self.space.map_element(window, loc, true);
                    self.placed.insert(surface.clone());
                }
            } else if !self.dialogs.contains(surface) && !self.placed.contains(surface) {
                // The size was acked but not taken: wlroots' nested backend
                // ignores the initial configure (its output is not enabled
                // yet), so sway and its kin start at their own 1280x720. It
                // follows the next one, so say it again, once per layout.
                let geo = window.geometry();
                let acked = toplevel.with_committed_state(|s| s.and_then(|s| s.size));
                if geo.size.w > 0 && geo.size.h > 0 && acked.is_some() {
                    self.placed.insert(surface.clone());
                    if acked != Some(geo.size) {
                        toplevel.send_configure();
                    }
                }
            }
        }

        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(ref xdg)) = self.popups.find_popup(surface) {
            if !xdg.is_initial_configure_sent() {
                let _ = xdg.send_configure();
            }
        }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window = Window::new_wayland_window(surface);
        self.space.map_element(window.clone(), (0, 0), true);
        self.focus_window(&window, SERIAL_COUNTER.next_serial());
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let s = surface.wl_surface().clone();
        self.dialogs.remove(&s);
        self.placed.remove(&s);
        // Give the keyboard to the window now on top.
        if let Some(window) = self.space.elements().last().cloned() {
            self.focus_window(&window, SERIAL_COUNTER.next_serial());
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    // A kiosk: windows cannot be moved, resized or unmaximized by hand.
    fn move_request(&mut self, _surface: ToplevelSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
    }

    // Still, a request to change the window's state gets its configure, with
    // the placement as it was: a client left without one may size itself.
    // Not before the initial configure, though, which carries the placement
    // and goes out on the first commit: a request may come before that.
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.maximize_request(surface);
    }

    // A maximized window already fills the output, so fullscreen changes only
    // what the client draws: it goes fullscreen once the state is granted.
    // The window keeps the maximized state too, which xdg-shell allows, and
    // the output's size.
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        _output: Option<wl_output::WlOutput>,
    ) {
        if !self.dialogs.contains(surface.wl_surface()) {
            surface.with_pending_state(|s| s.states.set(xdg_toplevel::State::Fullscreen));
        }
        self.maximize_request(surface);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|s| s.states.unset(xdg_toplevel::State::Fullscreen));
        self.maximize_request(surface);
    }
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        // Server side, and the server draws nothing: no decorations at all.
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }
    // The client draws its own decorations again; we drew none anyway.
    fn decoration_destroyed(&mut self, _toplevel: ToplevelSurface) {}
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let client = focused.and_then(|s| self.dh.get_client(s.id()).ok());
        set_data_device_focus(&self.dh, seat, client.clone());
        set_primary_focus(&self.dh, seat, client);
    }
}

impl SelectionHandler for State {
    type SelectionUserData = ();
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device
    }
}

impl DndGrabHandler for State {}

impl WaylandDndGrabHandler for State {
    // A drag follows the pointer; there is no touch.
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        let pointer = seat.get_pointer().filter(|_| type_ == GrabType::Pointer);
        let Some((pointer, start)) = pointer.and_then(|p| p.grab_start_data().map(|s| (p, s)))
        else {
            source.cancel();
            return;
        };
        let grab = DnDGrab::new_pointer(&self.dh, start, source, seat);
        pointer.set_grab(self, grab, serial, Focus::Keep);
    }
}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary
    }
}

impl OutputHandler for State {}

// wldk's input method commits text and shows no popup.
impl InputMethodHandler for State {
    fn new_popup(&mut self, _: input_method::PopupSurface) {}
    fn dismiss_popup(&mut self, _: input_method::PopupSurface) {}
    fn popup_repositioned(&mut self, _: input_method::PopupSurface) {}
    fn parent_geometry(&self, _: &WlSurface) -> Rectangle<i32, Logical> {
        Rectangle::default()
    }
}
impl TextInputActivation for State {}

impl FractionalScaleHandler for State {}

// A virtual keyboard is an input device like any other: its keys go through
// the seat, and so through an input method's grab, if one has the keyboard.
impl VirtualKeyboardHandler for State {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        match event {
            // Its keycodes mean what its keymap says. Every wldk sends the
            // same one, so this changes the seat's keymap once.
            InputEvent::DeviceAdded { device }
            | InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
                let Some(keymap) = device.keymap() else {
                    return;
                };
                if keyboard.keymap_file().id() != keymap.id() {
                    if let Err(e) = keyboard.set_keymap_from_keymap_file(self, keymap) {
                        tracing::warn!("virtual keyboard keymap: {e:?}");
                    }
                }
            }
            InputEvent::Keyboard { event } => {
                let device = event.device();
                let serial = SERIAL_COUNTER.next_serial();
                let grab = self.seat.input_method().keyboard_grab_client();
                if grab.is_some() && grab == device.client() {
                    // An input method passing on a key it does not want: not
                    // back to its own grab.
                    keyboard.input_forward_bypassing_grab(
                        self,
                        event.key_code(),
                        event.state(),
                        serial,
                        event.time(),
                        true,
                    );
                } else {
                    keyboard.input_from_source(
                        device.source(),
                        self,
                        event.key_code(),
                        event.state(),
                        serial,
                        event.time(),
                        |_, _, _| FilterResult::<()>::Forward,
                    );
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            }) => {
                keyboard.with_xkb_state(self, |mut xkb| {
                    xkb.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
                });
            }
            _ => {}
        }
    }
}

impl KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.shortcuts_inhibit
    }
    // We have no shortcuts of our own: grant every request.
    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        inhibitor.activate();
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if pointer.current_focus().as_ref() == Some(surface) {
            self.activate_constraint(surface, pointer);
        }
    }

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _location: Point<f64, Logical>,
    ) {
    }
}

smithay::delegate_dispatch2!(State);

/// Tell a surface its scale (preferred buffer scale, fractional scale), once
/// per change.
fn send_scale(surface: &WlSurface, states: &SurfaceData, scale: f64) {
    let sent = states
        .data_map
        .get_or_insert(|| std::cell::Cell::new(0.0f64));
    if sent.get() == scale {
        return;
    }
    sent.set(scale);
    smithay::wayland::fractional_scale::with_fractional_scale(states, |fs| {
        fs.set_preferred_scale(scale)
    });
    smithay::wayland::compositor::send_surface_state(
        surface,
        states,
        scale.ceil() as i32,
        Transform::Normal,
    );
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self.renderer.check_dmabuf(&dmabuf) {
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
    }
}

impl State {
    /// The surface the pointer is focused on.
    pub fn focused_surface(&self) -> Option<WlSurface> {
        self.seat
            .get_pointer()
            .and_then(|p| p.current_focus())
            .and_then(|f| f.wl_surface().map(|s| s.into_owned()))
    }
}
