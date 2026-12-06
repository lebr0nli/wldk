# Testing wldk

```bash
nix build .#wldk                      # builds and runs the unit tests
nix build .#docker-test && ./result | podman load
podman run -d --name wldk-test --tmpfs /run --tmpfs /tmp \
    --device /dev/dri/card0 --group-add keep-groups \
    -v $PWD/tests:/tests:ro localhost/wldk-test:latest
podman exec -u dev -e WLDK_E2E_SSH=1 wldk-test python3 /tests/e2e.py
podman exec -u dev wldk-test python3 /tests/bench.py   # bytes, CPU and stage times on fixed scenes
tests/kitty-demo.sh demo-out          # a real kitty, screenshots in demo-out/
```

The end-to-end test runs in the `wldk-test` image, not on the host: it looks
at every process, picks the newest sway socket, and adds an ssh key to
`~/.ssh/authorized_keys`. The image has the example sessions, an sshd for
`dev@127.0.0.1`, and the tools the test drives them with, all pinned by
`flake.lock`. Keep `--tmpfs /run`: some container storage drivers
(fuse-overlayfs, which rootless podman uses on NFS) cannot hold connectable
sockets.

CI (`.github/workflows/ci.yml`) runs the unit tests, a cargo build with
Rust 1.95 and this end-to-end test on each push and pull request. Its
runners have no DRM device, so the Plasma and Hyprland phases are skipped
there.
`.github/workflows/lint.yml` runs rustfmt and clippy.

## e2e.py

`tests/e2e.py` plays a kitty-like terminal on a pty and rebuilds the picture
from the escapes. It covers:

- **The CLI rules.**
- **Nested sway:**
  - the picture against a `grim` screenshot, pixel for pixel, at several
    sizes including HiDPI;
  - that an idle desktop sends next to nothing;
  - both keyboard protocols, a 14 400-character paste, and click focus;
  - detaching, reattaching, a dropped link and ssh;
  - `wldk status`, attached and detached;
  - `wldk screenshot`: a window opened while detached shows, and a screen
    that keeps changing exits 2 after the timeout;
  - `wldk click`, `type`, `key` and `scroll`, also what they refuse;
  - the desktop exiting by itself.
- **A single app (foot):** text off the US keymap, through the input method,
  from `wldk type` and attached, in order with the keys around it.
- **Xfce under `--x11`:** the X screen follows resizes, also while detached.
- **Plasma:** comes up and follows a resize.
- **Hyprland:** its own monitor takes the pane's size and follows a resize,
  the virtual monitor shows exactly what it drew, and nothing is left after
  a stop.

In the last three, the desktop's own Ctrl+Alt+T opens a terminal that runs a
typed command. `WLDK_E2E_DESKTOPS=0` skips them.

The Plasma and Hyprland parts need a DRM device the test user can open,
hence `--device` and `--group-add keep-groups`; without one they are
skipped. For Plasma, `--device /dev/udmabuf` will do instead.
Rootless podman honours `keep-groups` with the crun runtime only: if yours
uses runc, add `--runtime crun` to `podman run`.

## bench.py and kitty-demo.sh

`tests/bench.py` measures fixed scenes (idle, typing, scrolling, a flood of
output) at 1920x1080. `WLDK_BENCH_SSH=1` attaches through ssh; in a container
run with `--cap-add NET_ADMIN`, `tc qdisc add dev lo root netem delay 20ms
rate 10mbit` (as root) makes that a slow link.

`tests/kitty-demo.sh` drives a real kitty through ssh into a `wldk-desktops`
container and takes screenshots.
