# wldk: Wayland display over the kitty graphics protocol

`wldk` runs Wayland applications, from a single app to a whole desktop
(Plasma, sway, Hyprland), and displays them in any terminal that supports
the kitty graphics protocol (Rex, Ghostty, kitty, WezTerm). X11 applications
and desktops (Xfce) run too, on Xwayland.

wldk talks only to the terminal: it draws the program's screen in it and
reads your mouse and keyboard from it. So all wldk needs on your side is that
terminal, on Linux, macOS or even Windows. Run wldk in a shell on a remote
machine, however the terminal got there, and the program shows up on yours:
no VNC or RDP server to run, no port to open and nothing to install locally.

![A remote Plasma desktop in a terminal on macOS](https://github.com/user-attachments/assets/1a7536f0-c179-4814-a67e-9feebba0027f)

```bash
ssh -t host wldk -- firefox  # Ctrl-\ detaches; firefox keeps running
ssh -t host wldk             # attach to it again later
```

## Install

wldk goes on the remote host only.

```bash
nix profile install github:lebr0nli/wldk                       # with Nix
cargo install --locked --git https://github.com/lebr0nli/wldk  # or with cargo
```

cargo needs Rust 1.95 or newer, a C toolchain to link with, and the
libxkbcommon and pixman libraries:

- Debian, Ubuntu: `gcc libc6-dev libxkbcommon-dev libpixman-1-dev`
- Arch: `gcc libxkbcommon pixman`
- Fedora: `gcc libxkbcommon-devel pixman-devel`

At run time wldk needs Xwayland for `--x11`, and libEGL with a driver only
to take GPU buffers.

## Usage

wldk runs the command you give it, the way `tmux` runs a shell: one app or
a whole desktop.

```bash
wldk -- firefox                                       # a single app
wldk -s sway -- sway                                  # any nested compositor
wldk -s kde -- dbus-run-session startplasma-wayland   # Plasma
wldk -s xfce --x11 -- dbus-run-session xfce4-session  # an X11 desktop
wldk -s kde                                           # reattach, no command
```

> [!NOTE]
> `dbus-run-session` gives a desktop a D-Bus session bus of its own. With
> it, the desktop stays apart from your login session and `wldk stop` ends
> all of it, but apps installed as snaps cannot start.
> Without it, they work, but Plasma starts as systemd user services:
> `wldk stop` leaves them running, and with no display they crash and
> restart until the next session comes up (unless `systemdBoot=false` in
> `~/.config/startkderc`).

```text
wldk [-s NAME] [OPTIONS] [-- COMMAND...]    attach; start COMMAND if not running
wldk start [-s NAME] [--x11] -- COMMAND...  start without attaching
wldk list                                   running sessions and their commands
wldk stop [-s NAME]                         end a session and everything in it
wldk status [-s NAME]                       its command, screen, GPU buffers, attached
wldk env [-s NAME]                          its display variables
wldk screenshot [-s NAME] FILE              its screen as a PNG, once it settles
wldk click [-s NAME] X Y                    click there, in the screen's pixels
wldk type [-s NAME] TEXT                    type text
wldk key [-s NAME] KEY...                   press keys: ctrl+l, Return, alt+F4
wldk scroll [-s NAME] X Y DIRECTION [N]     scroll the wheel there
```

`wldk --help` lists the options: frame-rate cap, watch only, scale, tile
size, and more.

A running session is never restarted behind your back: asking it for a
different command is an error. `Ctrl-\` detaches, and the session keeps
running, also when the connection drops; when the command exits, the
session ends. Other keys go to the command, with its own shortcuts.

Logs are in `/tmp/wldk-<uid>/<session>/` and outlive the session: `wldk.log`
is wldk's, `command.log` what your command writes.

## Limits

- **Text the US keymap cannot type** (CJK, accents, an IME commit) reaches
  a single app through text-input, if the app takes it (GTK, Qt and foot
  do), but not a nested desktop, which reads keys with a keymap of its own.
  There, use the desktop's own input method (fcitx5, ibus).
- **A desktop must be able to run nested**, as a window in another Wayland
  compositor: sway, Plasma and Hyprland can.
- **An X11-only app needs `--x11`**, and its windows get no title bars and
  cannot be moved or resized: no window manager runs. For those, run it in
  an X11 desktop such as Xfce.
- **A program that draws only into GPU buffers**, such as Hyprland and
  Plasma 6.8 and later, needs a DRM device the user can open (`/dev/dri`)
  and, on a real GPU, an EGL driver wldk can load. Without a GPU, Plasma
  needs `/dev/udmabuf`, which also does without the DRM device, or
  `KWIN_RENDER_NODES=/dev/dri/card0`. See `docs/design.md`.
- **Not there yet:** tmux/screen passthrough, audio, a clipboard bridge.
- **Bandwidth:** colour-heavy full-screen motion is bandwidth-bound. Lower
  `--fps`, or use a smaller pane.

## More

- `docs/design.md`: how wldk works, its virtual monitor, and GPU buffers.
- `docs/testing.md`: the tests and the benchmark.
