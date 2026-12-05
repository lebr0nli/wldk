#!/usr/bin/env bash
# Real-terminal check: a real kitty, running in a wldk session of its own on
# this machine (the "viewer", standing in for your laptop's screen), ssh-es
# into the wldk-desktops container and runs `wldk -- plasma-session` there.
# Keys are typed into kitty with wtype, so they travel kitty -> ssh -> wldk ->
# Plasma. Screenshots of the viewer land in $1 (default ./demo-out).
#
# Needs: Linux, nix, podman, ssh. No root. WLDK_DEMO_PORT picks the
# container's ssh port (default 2223); WLDK_DEMO_LOG=1 prints wldk's input log.
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
out=$(mkdir -p "${1:-demo-out}" && cd "${1:-demo-out}" && pwd)
port=${WLDK_DEMO_PORT:-2223}
work=$(mktemp -d)
viewer=wldk-demo-viewer

pkg() { nix build --inputs-from "$here" "nixpkgs#$1" --no-link --print-out-paths | tail -1; }
kitty=$(pkg kitty)
mesa=$(pkg mesa.out)
wtype=$(pkg wtype)/bin/wtype
grim=$(pkg grim)/bin/grim
wldk=$(nix build "$here#wldk" --no-link --print-out-paths)/bin/wldk
image=$(nix build "$here#docker-desktops" --no-link --print-out-paths)

cleanup() {
    "$wldk" -s "$viewer" stop >/dev/null 2>&1 || true
    podman rm -f wldk-demo >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

echo "== container"
podman load -q -i "$image" 2>/dev/null
ssh-keygen -q -t ed25519 -N "" -f "$work/key"
podman rm -f wldk-demo >/dev/null 2>&1 || true
podman run -d --name wldk-demo --tmpfs /run --tmpfs /tmp -p "127.0.0.1:$port:22" \
    -e SSH_AUTHORIZED_KEYS="$(cat "$work/key.pub")" localhost/wldk-desktops:latest >/dev/null 2>&1
for _ in $(seq 50); do
    ssh -q -i "$work/key" -p "$port" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o BatchMode=yes dev@127.0.0.1 true && break
    sleep 0.2
done

echo "== viewer: kitty in a wldk session of its own -> ssh -> wldk -- plasma-session"
# kitty draws with OpenGL: mesa's software rasterizer, no GPU.
"$wldk" -s "$viewer" start -- env \
    __EGL_VENDOR_LIBRARY_FILENAMES="$mesa/share/glvnd/egl_vendor.d/50_mesa.json" \
    LIBGL_DRIVERS_PATH="$mesa/lib/dri" GBM_BACKENDS_PATH="$mesa/lib/gbm" LIBGL_ALWAYS_SOFTWARE=1 \
    "$kitty/bin/kitty" --config NONE -o linux_display_server=wayland -o font_size=11 \
    ssh -tt -i "$work/key" -p "$port" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o LogLevel=ERROR dev@127.0.0.1 wldk --log /tmp/wldk.log -- plasma-session
eval "$("$wldk" -s "$viewer" status | sed 's/^/export /')"
wlr_randr=$(pkg wlr-randr)/bin/wlr-randr
"$wlr_randr" --output HEADLESS-1 --custom-mode 1600x1000

shot() { sleep "${2:-2}"; "$grim" "$out/$1.png"; echo "   screenshot $out/$1.png"; }
shot 1-plasma 45
# Plasma's own shortcut opens Konsole. One wtype call per step, each starting
# with a pause: kitty drops keys that arrive while it takes a new keymap.
"$wtype" -s 500 -M ctrl -M alt -k t -m alt -m ctrl
shot 2-konsole 8
"$wtype" -s 500 'echo typed in kitty, ran in Plasma in the container: $(uname -n) $((6*7))' -k Return
shot 3-typed 3
podman exec -u dev wldk-demo wldk list | sed 's/^/   container sessions: /'
# Ctrl-\ leaves wldk; ssh then exits, kitty with it, and the viewer session.
"$wtype" -s 500 -M ctrl -k backslash -m ctrl
for _ in $(seq 50); do "$wldk" -s "$viewer" status >/dev/null 2>&1 || break; sleep 0.2; done
if "$wldk" -s "$viewer" status >/dev/null 2>&1; then echo "   kitty still running after Ctrl-\\"; exit 1; fi
podman exec -u dev wldk-demo wldk list | grep -q plasma-session && echo "   Plasma keeps running in the container after the detach"
[[ -n ${WLDK_DEMO_LOG:-} ]] && podman exec wldk-demo grep -E "input" /tmp/wldk.log | sed 's/^/   wldk: /'
true
echo "== done"
