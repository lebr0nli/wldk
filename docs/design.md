# How wldk works

```text
 virtual monitor (wldk __monitor)
 +--------------------------------------+   screencopy    +------+  kitty graphics
 | COMMAND: Plasma, sway, Xwayland+Xfce |  ------------>  | wldk |  ---- ssh ---->  your terminal
 | (one window, maximized)              |  <------------  |      |  <--- ssh -----  keys, mouse
 +--------------------------------------+  virtual input  +------+
```

- **Session.** wldk starts its virtual monitor, `wldk __monitor`, in a session
  of its own so that it outlives the SSH connection. Inside it,
  `wldk __launch` gives the monitor a keyboard and a pointer for the
  session's whole life, starts Xwayland for `--x11`, then runs your
  command. When the command exits, so does the monitor. State lives in
  `$XDG_RUNTIME_DIR/wldk/<session>/`, the logs in
  `/tmp/wldk-<uid>/<session>/`.
- **Size.** wldk sizes the virtual monitor to the pane's pixels through
  wlr-output-management. The maximized window, or the X screen, follows, so
  one screen pixel is one terminal pixel and the terminal never resamples.
  HiDPI cells get scale 2.
- **Capture.** wlr-screencopy `copy_with_damage` blocks until something
  changed, so an idle screen sends nothing. The monitor copies only what
  changed since wldk's last copy and says where; wldk compares only the tiles
  there with what the terminal shows.
- **Flow.** Each frame ends with a device attributes query, which the
  terminal answers once it has read the frame. wldk captures the next one
  only while less is on its way than the link delivers in a round trip and
  a frame, so ssh's buffers never fill with old pictures; what changes
  meanwhile goes out together in the next frame. The monitor composites,
  and lets the command draw its next frame, only while wldk waits for a
  copy: detached, or on a slow link, nothing is drawn that no one sees.
- **Picture.** The frame is cut into whole-cell tiles. Each tile keeps one
  image id and one placement for the life of the layout, and only changed
  tiles are retransmitted: zlib-compressed RGB (`a=T,f=24,o=z`, chunked,
  `C=1`), one synchronized-update block per frame. A writer thread owns
  stdout, so a slow link never stalls input.
- **Input.** wldk asks for SGR-pixel mouse reports (1016) and the kitty
  keyboard protocol (flags 31: press, repeat and release, all keys,
  associated text), and falls back to cell coordinates and legacy keys.
  Keys go to a virtual keyboard with a US keymap. Text the US keymap
  cannot type goes whole, through an input method wldk binds for it, to the
  focused client's text-input, or not at all: a nested desktop reads keys
  with a keymap of its own and takes no text-input from the monitor.
- **Teardown.** wldk deletes its images, pops the keyboard flags, turns the
  mouse modes off and leaves the alt screen, also on errors and panics.

## The virtual monitor

`wldk __monitor` is a headless kiosk Wayland compositor built on
[Smithay](https://github.com/Smithay/smithay), at a commit past 0.7.0 (for
its input method fixes): the `wldk-monitor` crate in `monitor/`, about 2
kLOC, linked into the wldk executable. It draws with pixman into memory and
has nothing of its own on screen.

### Why its own

wldk needs a host for the command that offers:

- what a nested desktop expects from a real compositor: xdg-shell,
  viewporter, presentation time, pointer constraints, relative pointer and
  so on (KWin will not start without pointer constraints). Smithay has
  these.
- the picture: wlr-screencopy (`wlr.rs`).
- input: wlr-virtual-pointer (`wlr.rs`), and virtual-keyboard,
  input-method-v2 and text-input-v3 (Smithay's).
- the size: wlr-output-management, with a custom mode and scale (`wlr.rs`).
- no GPU: pixman, into memory.
- a kiosk layout: normal windows maximized (fullscreen when they ask), dialogs
  centred.
- a session that ends with the command: `wldk __monitor -- COMMAND`.

A wlroots compositor such as labwc offers all of this, but brings about
600 MiB of dependencies and needs a config to turn off everything of its
own. wldk needs Xwayland (421 MiB with mesa) only for `--x11`.

### Compatibility notes

Each of these is covered by a test:

- **Initial configure.** It must go out on the window's first commit, with
  the placement in it. Sent earlier and empty (on focus), KWin never fills
  the screen or resizes.
- **`/tmp/.X11-unix`.** KWin refuses Xwayland without it, and Plasma's shell
  then never starts. wlroots compositors create it, so the monitor does too.
- **Client buffers.** The pure-Rust Wayland server drops a client whose 4 KiB
  outgoing buffer fills, as a long paste into a nested desktop does. The
  monitor lets it grow to 16 MiB, on demand.
- **Blocked flushes.** The same server never retries a flush that would
  block, as libwayland does, so the rest of a paste would wait for an
  unrelated event. The monitor waits for the socket to drain and flushes
  then.
- **Idle.** Frames are drawn when something commits, resizes or asks for a
  copy, never on a timer.

### What it does not have

- **Rootless Xwayland for single X11 apps.** An X11-only app needs `--x11`,
  which gives it an X screen with no window manager.
- **layer-shell** (panels, launchers run straight in the monitor),
  xdg-activation, idle-inhibit, cursor-shape, drag-and-drop icons. A nested
  desktop has these itself, so none is needed for it.
- **Pointer constraints are only partly done.** They are activated, and a
  lock keeps the pointer still, but no test covers either. Confinement is not
  clamped to its region.

## GPU buffers

A client may hand over dmabufs (linux-dmabuf) instead of shared memory.
The nested backends of Hyprland and of KWin 6.8 and later have nothing
else. The monitor composites with pixman in memory either way, and picks
one of four cases at start (`gpu.rs`):

| The machine has | linux-dmabuf | How a dmabuf reaches pixman |
|---|---|---|
| A GPU with an EGL driver | on its render node, every format GLES can sample | GLES draws what changed into a texture of the monitor's, the GPU copies that into memory |
| A device that only displays (bochs, a BMC) | on it, linear only | mapped: its buffers are ordinary memory |
| No DRM device, but /dev/udmabuf to open | on /dev/udmabuf, linear only | mapped: it makes dmabufs of ordinary memory |
| None of these, or a GPU with no hardware driver found | not offered | (clients use shared memory) |

- **Why not read a GPU's dmabuf directly.** It may live in video memory or
  be mapped uncached, and the CPU reads that slowly. The monitor cannot
  choose where clients allocate; it can have the GPU do the copy. waypipe
  does the same (with Vulkan).
- **Software is not a GPU.** A virtual GPU without 3D still has a render
  node, and its EGL device does not say that mesa draws on it in software
  (kms_swrast). GL's renderer string does, so the monitor checks it for
  llvmpipe, softpipe and swrast, as mutter and KWin do. Offered such a
  device, clients cannot allocate on it, and a desktop such as Plasma draws
  nothing.
- **Why the copy draws first.** Not every driver can read an imported
  dmabuf back (virgl cannot), but every one can draw from it.
- **Why pixman stays.** On a machine without a GPU, GLES runs on llvmpipe:
  for a full-screen 1920x1080 change it took 25 to 47 ms of CPU a frame,
  against pixman's 0.7 to 0.8 ms (on one many-core host), and loading it
  costs 80 MB more RSS. EGL is loaded only when there is a render node.
- **A device that only displays.** Most clients find no render node there
  and use shared memory; Hyprland allocates on it itself. Its buffers are
  ordinary memory: on bochs (Linux 6.12) they read at memory speed, and the
  monitor composites one in about 1 ms, as from shared memory.
- **KWin 6.8 and later** draw with EGL only, nested on the device the
  monitor names, and exit when it names none. Without a GPU they draw in
  software into /dev/udmabuf if they can open it, which is why the monitor
  names it when there is no DRM device. Hyprland cannot run there anyway,
  and Mesa's clients, finding no render node, use shared memory. On a
  device that only displays, KWin draws into /dev/udmabuf too, else on the
  device itself, but only when `KWIN_RENDER_NODES` names it (the example
  `plasma-session` does). /dev/udmabuf is often root:kvm 0660.
- **Damage.** Wayland damage is against the surface's previous picture,
  which may be in another buffer, so each surface keeps its own copy in
  memory and only the damaged part is copied again.
- **The driver is the system's.** wldk loads libEGL at run time, and
  libglvnd finds the driver. Built with cargo, that is the distribution's
  libglvnd and driver. From Nix, libglvnd is on wldk's rpath and looks in
  `/run/opengl-driver`, as for every Nix program (waypipe from nixpkgs
  carries only the Vulkan loader, too): NixOS has it, other systems set it
  up once. Carrying Nix's mesa would grow wldk from 428 MB to 1.4 GB, for
  machines with a GPU only. Without a driver, `wldk.log` says so.
- **Tested** in a NixOS VM under QEMU with virtio-gpu and virgl (TCG, no
  KVM), with Nix's mesa as the driver: nested sway and Hyprland look the
  same in the monitor as in their own screenshots, after many small damages
  and a resize, and the e2e Hyprland phase passes. Not tested on a physical
  GPU. A render node with no driver found (Nix's wldk on Debian with mesa
  installed, and with none) gives the log line and shared memory.

## Upkeep

wldk owns a compositor: Smithay releases change APIs, and new desktops may
want protocols the monitor lacks (KWin's minimum list is in its
`wayland_display.cpp`). Check the e2e suite on each Smithay upgrade.

## What it opens up

- The interface to wldk does not have to stay wlr protocols, since both ends
  are ours. Frames could reach wldk through shared memory and input go
  through a private socket, with no screencopy round trip.
