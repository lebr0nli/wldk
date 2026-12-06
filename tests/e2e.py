#!/usr/bin/env python3
"""End-to-end test for wldk.

Runs wldk on a pty whose other end plays a kitty-like terminal: it answers
the capability probe, rebuilds the picture from the kitty graphics escapes,
and sends keyboard and mouse input. The rebuilt picture is compared pixel
for pixel with a grim screenshot of the same output, and input is checked by
its effect inside the desktop (a file a shell writes, which window is
focused).

Needs wldk, grim, wlr-randr, swaymsg, xrandr, hyprctl and the example
sessions on PATH: the wldk-test image. The Plasma and Hyprland phases also
need a DRM device the test user can open (for Plasma, /dev/udmabuf will
do), and are skipped without one.
Set WLDK_E2E_SSH=1 to also attach through `ssh dev@127.0.0.1`, and
WLDK_E2E_DESKTOPS=0 to skip the (slow) Xfce, Plasma and Hyprland phases.
"""

import base64
import fcntl
import glob
import shutil
import tempfile
import json
import os
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time
import zlib

SESSION = "e2e"
CSI_RE = re.compile(rb"\x1b\[([\x30-\x3f]*)([\x20-\x2f]*)([\x40-\x7e])")
FAILURES = []


def log(msg):
    print(f"[{time.strftime('%H:%M:%S')}] {msg}", flush=True)


def check(cond, what):
    if cond:
        log(f"ok   {what}")
    else:
        log(f"FAIL {what}")
        FAILURES.append(what)
    return cond


class FakeTerm:
    """The terminal side of a pty, speaking just enough kitty."""

    def __init__(self, argv, cols, rows, cw, ch, kitty_kbd=True, pixel_mouse=True, env=None):
        self.cols, self.rows, self.cw, self.ch = cols, rows, cw, ch
        self.kitty_kbd, self.pixel_mouse = kitty_kbd, pixel_mouse
        self.buf = b""
        self.raw = b""  # everything received, for assertions
        self.images = {}  # id -> (w, h, rgb)
        self.placements = {}  # id -> (row, col, cols, rows)
        self.loading = None
        self.cursor = (0, 0)
        self.modes = set()
        self.kitty_flags = []
        self.late = b""  # sent as the mouse goes off, as if already on the way
        self.status = None
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.execvpe(argv[0], argv, env or os.environ)
        self.set_size(cols, rows, cw, ch)

    def set_size(self, cols, rows, cw, ch):
        self.cols, self.rows, self.cw, self.ch = cols, rows, cw, ch
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, cols * cw, rows * ch))

    def send(self, data):
        os.write(self.fd, data)

    def pump(self, timeout=0.05):
        end = time.time() + timeout
        while True:
            left = max(0.0, end - time.time())
            r, _, _ = select.select([self.fd], [], [], left)
            if not r:
                break
            try:
                data = os.read(self.fd, 1 << 20)
            except OSError:
                data = b""
            if not data:
                self.reap(block=True)
                break
            self.raw += data
            self.feed(data)
        self.reap()

    def reap(self, block=False):
        if self.status is None:
            pid, st = os.waitpid(self.pid, 0 if block else os.WNOHANG)
            if pid:
                self.status = os.waitstatus_to_exitcode(st)

    def alive(self):
        self.reap()
        return self.status is None

    def feed(self, data):
        b = self.buf + data
        i = 0
        while True:
            j = b.find(b"\x1b", i)
            if j < 0:
                i = len(b)
                break
            if j + 1 >= len(b):
                i = j
                break
            c = b[j + 1]
            if c == ord("_"):
                k = b.find(b"\x1b\\", j + 2)
                if k < 0:
                    i = j
                    break
                self.apc(b[j + 2:k])
                i = k + 2
            elif c == ord("["):
                m = CSI_RE.match(b, j)
                if not m:
                    rest = b[j + 2:]
                    if all(0x20 <= x <= 0x3F for x in rest):
                        i = j
                        break
                    i = j + 2
                    continue
                self.csi(m.group(1).decode(), m.group(2).decode(), chr(m.group(3)[0]))
                i = m.end()
            else:
                i = j + 2
        self.buf = b[i:]

    def apc(self, body):
        if not body.startswith(b"G"):
            return
        head, _, payload = body[1:].partition(b";")
        keys = dict(kv.split("=", 1) for kv in head.decode().split(",") if kv)
        if keys.get("a") == "q":
            self.send(f"\x1b_Gi={keys.get('i', 0)};OK\x1b\\".encode())
            return
        if keys.get("a") == "d":
            self.images.clear()
            self.placements.clear()
            return
        if self.loading is None:
            self.loading = (dict(keys), [payload], self.cursor)
        else:
            self.loading[1].append(payload)
        if keys.get("m", "0") == "0":
            k, chunks, (row, col) = self.loading
            self.loading = None
            raw = base64.b64decode(b"".join(chunks))
            if k.get("o") == "z":
                raw = zlib.decompress(raw)
            w, h = int(k["s"]), int(k["v"])
            assert k.get("f") == "24" and len(raw) == w * h * 3, (k, len(raw))
            iid = int(k["i"])
            self.images[iid] = (w, h, raw)
            if k.get("a") == "T":
                assert k.get("C") == "1" and k.get("p") == "1", k
                self.placements[iid] = (row, col, int(k["c"]), int(k["r"]))

    def csi(self, params, inter, final):
        if final == "H" and not inter:
            p = (params.split(";") + ["1", "1"])[:2]
            self.cursor = (int(p[0] or 1) - 1, int(p[1] or 1) - 1)
        elif final == "u" and params == "?":
            if self.kitty_kbd:
                self.send(b"\x1b[?0u")
        elif final == "u" and params.startswith(">"):
            self.kitty_flags.append(int(params[1:] or 0))
        elif final == "u" and params.startswith("<"):
            if self.kitty_flags:
                self.kitty_flags.pop()
        elif final == "p" and inter == "$" and params == "?1016":
            self.send(b"\x1b[?1016;2$y" if self.pixel_mouse else b"\x1b[?1016;0$y")
        elif final == "t" and params == "16":
            self.send(f"\x1b[6;{self.ch};{self.cw}t".encode())
        elif final == "t" and params == "14":
            self.send(f"\x1b[4;{self.rows * self.ch};{self.cols * self.cw}t".encode())
        elif final == "c" and params == "":
            self.send(b"\x1b[?62;22c")
        elif final in "hl" and params.startswith("?"):
            if final == "l" and "1003" in params[1:].split(";") and self.late:
                self.send(self.late)
            for m in params[1:].split(";"):
                (self.modes.add if final == "h" else self.modes.discard)(int(m))

    def canvas(self):
        """The pane as the terminal would draw it: (width, height, rgb, covered)."""
        W, H = self.cols * self.cw, self.rows * self.ch
        out = bytearray(W * H * 3)
        covered = 0
        for iid, (row, col, c, r) in self.placements.items():
            w, h, raw = self.images[iid]
            x0, y0, tw, th = col * self.cw, row * self.ch, c * self.cw, r * self.ch
            covered += tw * th
            if (w, h) == (tw, th):
                for y in range(h):
                    o = ((y0 + y) * W + x0) * 3
                    out[o:o + w * 3] = raw[y * w * 3:(y + 1) * w * 3]
            else:
                for y in range(th):
                    sy = y * h // th
                    for x in range(tw):
                        sx = x * w // tw
                        o = ((y0 + y) * W + x0 + x) * 3
                        out[o:o + 3] = raw[(sy * w + sx) * 3:(sy * w + sx) * 3 + 3]
        return W, H, bytes(out), covered

    def wait(self, pred, timeout, what):
        end = time.time() + timeout
        while time.time() < end:
            self.pump(0.1)
            if pred():
                return True
            if not self.alive():
                break
        return check(False, f"{what} (timed out; wldk {'exited ' + str(self.status) if not self.alive() else 'running'})")


# ---- the desktop -------------------------------------------------------------

def wldk(*args, check=True):
    return subprocess.run(["wldk", *args], capture_output=True, text=True, check=check)


def monitor_env(session=SESSION):
    """The session's virtual monitor, from `wldk env`."""
    env = dict(os.environ)
    for line in wldk("-s", session, "env").stdout.splitlines():
        k, _, v = line.partition("=")
        env[k] = v
    return env


def session_pid(session=SESSION):
    for line in wldk("list").stdout.splitlines():
        name, pid, *_ = line.split("\t")
        if name == session:
            return pid
    return None


def swaymsg(*args):
    """The nested sway (its socket is the newest sway-ipc socket)."""
    socks = sorted(glob.glob(f"/run/user/{os.getuid()}/sway-ipc.*.sock"), key=os.path.getmtime)
    env = dict(os.environ, SWAYSOCK=socks[-1])
    out = subprocess.run(["swaymsg", "-r", *args], capture_output=True, text=True, env=env, check=True)
    return json.loads(out.stdout) if out.stdout.strip() else None


def screenshot(session=SESSION, env=None):
    """The session's monitor, or the display `env` names."""
    env = env or monitor_env(session)
    ppm = subprocess.run(["grim", "-t", "ppm", "-"], capture_output=True, env=env, check=True).stdout
    m = re.match(rb"P6\s+(\d+)\s+(\d+)\s+(\d+)\s", ppm)
    return int(m.group(1)), int(m.group(2)), ppm[m.end():]


def read_png(path):
    """(width, height, RGB) of a PNG from `wldk screenshot`: rows unfiltered."""
    data = open(path, "rb").read() if isinstance(path, str) else path
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "PNG signature"
    w, h = struct.unpack(">II", data[16:24])
    idat, pos = b"", 8
    while pos < len(data):
        n, kind = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        assert struct.unpack(">I", data[pos + 8 + n:pos + 12 + n])[0] == zlib.crc32(kind + body), "chunk CRC"
        idat += body if kind == b"IDAT" else b""
        pos += 12 + n
    raw, row = zlib.decompress(idat), 1 + w * 3
    assert all(raw[y * row] == 0 for y in range(h)), "filter type none"
    return w, h, b"".join(raw[y * row + 1:(y + 1) * row] for y in range(h))


def output_mode(session=SESSION):
    """The virtual monitor's (width, height, scale)."""
    o = json.loads(subprocess.run(["wlr-randr", "--json"], capture_output=True, text=True,
                                  env=monitor_env(session), check=True).stdout)[0]
    mode = next(m for m in o["modes"] if m.get("current"))
    return mode["width"], mode["height"], o["scale"]


def x_screen(session):
    env = monitor_env(session)
    out = subprocess.run(["xrandr", "--current"], capture_output=True, text=True, env=env).stdout
    m = re.search(r"current (\d+) x (\d+)", out)
    return (int(m.group(1)), int(m.group(2))) if m else None


def fills(session, quadrant=0.5):
    """Share of non-black pixels in the bottom-right quadrant of the screen:
    a desktop that did not follow a resize leaves it black."""
    w, h, shot = screenshot(session)
    lit = total = 0
    for y in range(int(h * quadrant), h, 7):
        row = y * w * 3
        for x in range(int(w * quadrant), w, 7):
            total += 1
            lit += shot[row + x * 3:row + x * 3 + 3] != b"\0\0\0"
    return lit / max(total, 1)


def running(name):
    """A process whose argv[0] is `name` (Nix wrappers rename the process
    itself, e.g. .xfwm4-wrapped, but keep argv[0])."""
    for cmdline in glob.glob("/proc/[0-9]*/cmdline"):
        try:
            argv0 = open(cmdline, "rb").read().split(b"\0")[0].decode(errors="replace")
        except OSError:
            continue
        if os.path.basename(argv0) == name:
            return True
    return False


def focused_rect():
    def walk(n):
        if n.get("focused"):
            return n
        for c in n.get("nodes", []) + n.get("floating_nodes", []):
            f = walk(c)
            if f:
                return f
        return None

    return walk(swaymsg("-t", "get_tree"))["rect"]


def windows():
    def walk(n):
        if n.get("type") == "con" and n.get("pid"):
            yield n
        for c in n.get("nodes", []) + n.get("floating_nodes", []):
            yield from walk(c)

    return list(walk(swaymsg("-t", "get_tree")))


def compare(t, what, tries=8, session=SESSION):
    """The rebuilt picture equals the screenshot (retrying past live changes)."""
    for attempt in range(tries):
        t.pump(0.6)
        W, H, canvas, covered = t.canvas()
        sw, sh, shot = screenshot(session)
        t.pump(0.3)
        W2, H2, canvas2, _ = t.canvas()
        if (sw, sh) != (W, H):
            log(f"     screenshot {sw}x{sh}, pane {W}x{H} (attempt {attempt})")
            continue
        if canvas == shot or canvas2 == shot:
            return check(covered == W * H, f"{what}: picture == screenshot ({W}x{H}, every pixel covered)")
        diff = sum(1 for i in range(0, len(shot), 3) if shot[i:i + 3] != canvas[i:i + 3])
        log(f"     {diff} pixels differ (attempt {attempt})")
    return check(False, f"{what}: picture == screenshot")


US_SHIFTED = dict(zip('!@#$%^&*()_+{}|:"<>?~', "1234567890-=[]\\;',./`"))


def kitty_type(s):
    """Key events as a kitty-protocol terminal sends them (flags 31)."""
    out = b""
    for ch in s:
        if ch == "\n":
            out += b"\x1b[13u\x1b[13;1:3u"
            continue
        shifted = ch.isupper() or ch in US_SHIFTED
        base = ch.lower() if ch.isupper() else US_SHIFTED.get(ch, ch)
        mods = 2 if shifted else 1
        if shifted:
            out += b"\x1b[57441;2u"
        out += f"\x1b[{ord(base)};{mods};{ord(ch)}u\x1b[{ord(base)};{mods}:3u".encode()
        if shifted:
            out += b"\x1b[57441;1:3u"
    return out


def wait_file(path, want, timeout=10):
    end = time.time() + timeout
    got = None
    while time.time() < end:
        try:
            with open(path, encoding="utf-8") as f:
                got = f.read()
            if got == want:
                break
        except FileNotFoundError:
            pass
        time.sleep(0.2)
    short = lambda v: repr(v) if v is None or len(v) < 120 else f"{len(v)} chars"
    return check(got == want, f"shell wrote {short(want)} (got {short(got)})")


def click(t, x_frac, y_frac):
    """A left click at a fraction of the pane, in the terminal's mouse encoding."""
    if t.pixel_mouse:
        x, y = int(x_frac * t.cols * t.cw), int(y_frac * t.rows * t.ch)
    else:
        x, y = int(x_frac * t.cols) + 1, int(y_frac * t.rows) + 1
    t.send(f"\x1b[<35;{x};{y}M\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode())


def quit_wldk(t, kitty=True):
    t.send(b"\x1b[92;5u" if kitty else b"\x1c")
    t.wait(lambda: not t.alive(), 10, "wldk exits on Ctrl-\\")
    check(t.status == 0, f"exit status 0 (got {t.status})")
    tail = t.raw[-400:]
    check(b"\x1b[?1049l" in tail and b"\x1b_Ga=d,d=A" in tail, "teardown deletes images and leaves the alt screen")
    check(b"\x1b[23;2t" in tail, "teardown pops the title")
    check(not t.kitty_flags, "kitty keyboard flags popped")
    check(not ({1000, 1002, 1003, 1006, 1016, 2004} & t.modes), f"mouse/paste modes off (left: {t.modes})")


def cli_rules():
    log("phase 0: CLI rules")
    r = wldk("-s", SESSION, check=False)
    check(r.returncode == 1 and "is not running" in r.stderr and f"wldk -s {SESSION} -- COMMAND" in r.stderr,
          f"no session, no command: refused with a hint ({r.stderr.strip()!r})")
    r = wldk("--x11", check=False)
    check(r.returncode != 0 and "--x11 goes with a command" in r.stderr, "--x11 without a command: refused")
    r = wldk("-s", "e2e-bad", "start", "--", "/nonexistent/desktop", check=False)
    check(r.returncode == 1 and "cannot run" in r.stderr and f"wldk-{os.getuid()}/e2e-bad/wldk.log" in r.stderr,
          f"missing command: wldk's log says why ({r.stderr.strip()[-80:]!r})")
    check(session_pid("e2e-bad") is None, "and no session is left behind")
    r = wldk("-s", "e2e-bad", "screenshot", "/dev/null", check=False)
    check(r.returncode == 1 and "is not running" in r.stderr, f"screenshot of no session: refused ({r.stderr.strip()!r})")
    # The session must not keep fds wldk inherited: whoever waits for one to
    # close would wait for as long as the desktop runs (`nix shell` leaks a
    # socket that kept ssh from returning).
    r, w = os.pipe()
    subprocess.run(["wldk", "-s", "e2e-fd", "start", "--", "sleep", "600"],
                   pass_fds=(w,), capture_output=True, check=True)
    os.close(w)
    ready = select.select([r], [], [], 5)[0]
    check(bool(ready) and os.read(r, 1) == b"", "the session keeps no fd wldk inherited")
    os.close(r)
    wldk("-s", "e2e-fd", "stop")
    # What the command leaves behind ends with it, also what ignores TERM.
    wldk("-s", "e2e-left", "start", "--", "sh", "-c",
        'sleep 6061 & sh -c "trap \\"\\" TERM; exec sleep 6062" & sleep 1')

    def left_behind():
        found = []
        for p in os.listdir("/proc"):
            try:
                if p.isdigit() and open(f"/proc/{p}/cmdline", "rb").read() in (b"sleep\x006061\x00", b"sleep\x006062\x00"):
                    found.append(p)
            except OSError:
                pass
        return found
    end = time.time() + 15
    while time.time() < end and (session_pid("e2e-left") or left_behind()):
        time.sleep(0.2)
    check(session_pid("e2e-left") is None and not left_behind(),
          f"a command's leftovers end with it, TERM ignored or not ({left_behind()})")


def wayland_desktop(out_file, logf):
    # 1. A nested sway, our own test config.
    log("phase 1: attach (kitty keyboard, pixel mouse), 100x30 cells of 10x20, -- sway-session")
    cfg = tempfile.mkdtemp()
    os.makedirs(f"{cfg}/sway")
    shutil.copy(os.path.join(os.path.dirname(__file__), "sway.conf"), f"{cfg}/sway/config")
    env = dict(os.environ, XDG_CONFIG_HOME=cfg)
    t = FakeTerm(["wldk", "-s", SESSION, "--log", logf, "--", "sway-session"], 100, 30, 10, 20, env=env)
    t.wait(lambda: t.canvas()[3] == 1000 * 600, 30, "first picture covers the pane")
    t.wait(lambda: running("foot"), 15, "the desktop started its terminal")
    check({1049, 1003, 1006, 1016, 2004} <= t.modes, f"session modes on ({sorted(t.modes)})")
    check(t.kitty_flags == [31], f"kitty keyboard flags pushed ({t.kitty_flags})")
    check(b"\x1b[22;2t\x1b]2;wldk - e2e\x1b\\" in t.raw, "title pushed and set to the session's")
    check(output_mode() == (1000, 600, 1.0), f"virtual monitor sized to the pane ({output_mode()})")
    # Its own output, not just the picture: a nested wlroots desktop skips
    # the first configure, and at its default 1280x720 it covers a smaller
    # pane all the same.
    sway_size = lambda: [(o["rect"]["width"], o["rect"]["height"]) for o in swaymsg("-t", "get_outputs")]
    t.wait(lambda: sway_size() == [(1000, 600)], 10, f"nested sway takes the pane's size ({sway_size()})")
    check("-- sway-session" in wldk("list").stdout, "wldk list shows the session and its command")
    st = wldk("-s", SESSION, "status").stdout
    check("command   sway-session\n" in st and "x11 " not in st and "screen    1000x600, scale 1\n" in st
          and re.search(r"^dmabuf    \S", st, re.M) and f"attached  pid {t.pid}, for " in st,
          f"wldk status: command, screen, dmabuf, attached ({st!r})")
    compare(t, "initial")
    t.pump(1.0)
    before = len(t.raw)
    t.pump(4.0)
    check(len(t.raw) - before < 2048, f"idle desktop: {len(t.raw) - before} bytes in 4 s")
    pid = session_pid()

    # 2. Keyboard.
    log("phase 2: kitty keyboard input")
    click(t, 0.5, 0.5)
    t.pump(0.5)
    t.send(kitty_type(f"echo Wldk-OK:$((6*7)) > {out_file}\n"))
    wait_file(out_file, "Wldk-OK:42\n")
    # A nested compositor reads keys with its own (US) keymap and takes no
    # text-input: text off the keymap is not typed at all, never in part.
    t.send(kitty_type("echo ") + "中文-é".encode() + kitty_type(f"x >> {out_file}\n"))
    t.send(f"\x1b[200~echo 中 >> {out_file}\x1b[201~".encode() + kitty_type("\n"))
    wait_file(out_file, "Wldk-OK:42\nx\n")
    t.send(f"\x1b[200~echo pasted >> {out_file}\x1b[201~".encode() + kitty_type("\n"))
    wait_file(out_file, "Wldk-OK:42\nx\npasted\n")
    big = "".join(f"line {i:04d} abc-XYZ_~!@#$%^&*()+=|<>?\r\n" for i in range(400))
    big_file = out_file + ".big"
    # Ctrl-D only once it has all arrived, as a person would: sent along
    # with the paste it can overtake the text still queued in the terminal
    # inside the desktop, and cat stops early.
    t.send(kitty_type(f"cat > {big_file}\n") + b"\x1b[200~" + big.encode() + b"\x1b[201~")
    ok = wait_file(big_file, big.replace("\r\n", "\n"), timeout=60)
    t.send(b"\x1b[100;5u")
    if not ok and os.path.exists(big_file):
        got = open(big_file).read().splitlines()
        want = big.replace("\r\n", "\n").splitlines()
        missing = [i for i, l in enumerate(want) if l not in got]
        log(f"     paste: {len(got)} lines arrived; missing lines {missing[:5]}..{missing[-3:]}, "
            f"damaged {[l for l in got if l not in want][:2]}")
    os.unlink(big_file)

    # 3. Mouse.
    log("phase 3: pointer mapping")
    n = len(windows())
    swaymsg("exec", "foot")
    t.wait(lambda: len(windows()) == n + 1, 15, "second window opened")
    t.pump(1.0)
    click(t, 0.25, 0.5)
    t.pump(0.5)
    left = focused_rect()
    click(t, 0.75, 0.5)
    t.pump(0.5)
    right = focused_rect()
    check(left["x"] < 500 <= right["x"], f"click focuses the window under it (left x={left['x']}, right x={right['x']})")
    compare(t, "two windows")

    # 4. Resize.
    log("phase 4: resize to 120x40")
    t.set_size(120, 40, 10, 20)
    t.wait(lambda: output_mode()[:2] == (1200, 800), 10, "virtual monitor follows the resize")
    t.wait(lambda: t.canvas()[3] == 1200 * 800, 10, "picture covers the new pane")
    t.wait(lambda: fills(SESSION) > 0.9, 10, "the desktop fills the resized screen")
    compare(t, "after resize")
    log("phase 4b: HiDPI cells (16x34) -> scale 2")
    t.set_size(100, 30, 16, 34)
    t.wait(lambda: output_mode() == (1600, 1020, 2.0), 10, "HiDPI virtual monitor 1600x1020 at scale 2")
    t.wait(lambda: t.canvas()[3] == 1600 * 1020, 10, "picture covers the HiDPI pane")
    compare(t, "HiDPI")
    t.set_size(100, 30, 10, 20)
    t.wait(lambda: output_mode()[:2] == (1000, 600), 10, "back to 1000x600")

    # 5. Detach.
    log("phase 5: detach")
    quit_wldk(t)
    check(b"keeps running" in t.raw, "detach message")
    check(session_pid() == pid, "the session survives the detach")
    check("attached  no\n" in wldk("-s", SESSION, "status").stdout, "wldk status: no longer attached")
    r = wldk("-s", SESSION, "--", "foot", check=False)
    check(r.returncode == 1 and "runs `-- sway-session`, not `-- foot`" in r.stderr,
          f"another command in a running session: refused ({r.stderr.strip()!r})")
    # Detached, nested sway waits for a frame callback to draw a window it
    # has mapped; the screenshot asks for a copy, which brings one.
    log("phase 5b: wldk screenshot of a window opened while detached")
    before = len(windows())
    swaymsg("exec", "foot --app-id e2e-shot")
    end = time.time() + 10
    while time.time() < end and not any(w.get("app_id") == "e2e-shot" for w in windows()):
        time.sleep(0.1)
    shot = f"/tmp/wldk-e2e-{os.getpid()}.png"
    r = wldk("-s", SESSION, "screenshot", shot, check=False)
    check(r.returncode == 0, f"the screen settles ({r.stderr.strip()!r})")
    check(read_png(shot) == screenshot(), "the screenshot is grim's, with the new window")
    swaymsg("exec", "foot --app-id e2e-busy base64 /dev/urandom")
    end = time.time() + 10
    while time.time() < end and not any(w.get("app_id") == "e2e-busy" for w in windows()):
        time.sleep(0.1)
    t0 = time.time()
    r = wldk("-s", SESSION, "screenshot", shot, "--timeout", "1500", check=False)
    took = time.time() - t0
    check(r.returncode == 2 and "did not settle within 1500 ms" in r.stderr and 1.5 <= took < 4,
          f"a screen that keeps changing: exit 2 after the timeout ({r.returncode}, {took:.1f} s, {r.stderr.strip()!r})")
    size = output_mode()[:2]
    check(read_png(shot)[:2] == size, "and the screen saved as it was")
    r = subprocess.run(["wldk", "-s", SESSION, "screenshot", "-", "--settle", "0"], capture_output=True)
    check(r.returncode == 0 and read_png(r.stdout)[:2] == size, "--settle 0 to stdout: the screen at once")
    swaymsg('[app_id="^e2e-"]', "kill")
    end = time.time() + 10
    while time.time() < end and len(windows()) != before:
        time.sleep(0.1)
    log("phase 5c: wldk click, type, key and scroll")
    wldk("-s", SESSION, "click", "250", "300")
    end = time.time() + 5
    while time.time() < end and focused_rect()["x"] >= 500:
        time.sleep(0.1)
    check(focused_rect()["x"] < 500, "wldk click focuses the left window")
    cli_file = f"/tmp/wldk-e2e-cli-{os.getpid()}"
    wldk("-s", SESSION, "type", "echo nope")
    wldk("-s", SESSION, "key", "ctrl+u")
    wldk("-s", SESSION, "type", f"echo 'Typed: Wldk!' > {cli_file}")
    wldk("-s", SESSION, "key", "Return")
    wait_file(cli_file, "Typed: Wldk!\n")
    os.unlink(cli_file)
    wldk("-s", SESSION, "type", "seq 200")
    wldk("-s", SESSION, "key", "Return")

    def picture():
        wldk("-s", SESSION, "screenshot", shot)
        return read_png(shot)
    bottom = picture()
    wldk("-s", SESSION, "scroll", "250", "300", "up", "5")
    up = picture()
    wldk("-s", SESSION, "scroll", "250", "300", "down", "5")
    check(up != bottom and picture() == bottom, "wldk scroll scrolls up, and back down")
    os.unlink(shot)
    for args, want in ((["key", "ctrl+NoSuchKey"], 'no key "NoSuchKey"'),
                       (["type", "\u4e2d"], "US keymap"),
                       (["click", "1000", "0"], "off the screen, which is 1000x600")):
        r = wldk("-s", SESSION, *args, check=False)
        check(r.returncode == 1 and want in r.stderr, f"wldk {' '.join(args)}: refused ({r.stderr.strip()!r})")

    # 6. Legacy terminal, reattached without a command.
    log("phase 6: legacy terminal (no kitty keyboard, cell mouse), `wldk -s e2e`")
    t = FakeTerm(["wldk", "-s", SESSION], 100, 30, 10, 20, kitty_kbd=False, pixel_mouse=False)
    t.wait(lambda: t.canvas()[3] == 1000 * 600, 20, "picture on reattach")
    check(not t.kitty_flags and 1016 not in t.modes, "no kitty keyboard, no pixel mouse")
    click(t, 0.25, 0.5)
    t.pump(0.5)
    check(focused_rect()["x"] < 500, "cell-mode click focuses the left window")
    t.send(f"echo Legacy >> {out_file}\r".encode())
    wait_file(out_file, "Wldk-OK:42\nx\npasted\nLegacy\n")
    t.send(b"echo nope\x15" + f"echo ctl >> {out_file}\r".encode())
    wait_file(out_file, "Wldk-OK:42\nx\npasted\nLegacy\nctl\n")
    compare(t, "legacy reattach")
    quit_wldk(t, kitty=False)

    # 6b. --no-resize letterbox.
    log("phase 6b: --no-resize letterbox")
    t = FakeTerm(["wldk", "-s", SESSION, "--no-resize"], 80, 30, 10, 20)
    t.wait(lambda: t.canvas()[3] == 800 * 480, 20, "letterboxed picture covers its 80x24 box")
    rows = {r for (r, c, nc, nr) in t.placements.values()}
    check(min(rows) == 3 and max(r + nr for (r, c, nc, nr) in t.placements.values()) == 27,
          f"box centred on rows 3..27 (rows {min(rows)}..)")
    check(output_mode()[:2] == (1000, 600), f"virtual monitor left alone ({output_mode()})")
    click(t, 0.75, 0.5)
    t.pump(0.5)
    check(focused_rect()["x"] >= 500, "click maps through the letterbox (right window)")

    # 6c. The link drops.
    log("phase 6c: dropped connection")
    kpid = t.pid
    os.close(t.fd)
    end = time.time() + 10
    while time.time() < end and os.waitpid(kpid, os.WNOHANG)[0] == 0:
        time.sleep(0.1)
    check(subprocess.run(["kill", "-0", str(kpid)], capture_output=True).returncode != 0, "wldk exits on hangup")
    check(session_pid() == pid, "the session survives the dropped link")

    # 7. Through sshd.
    if os.environ.get("WLDK_E2E_SSH") == "1":
        log("phase 7: ssh -t dev@127.0.0.1 wldk")
        key = os.path.expanduser("~/.ssh/id_e2e")
        if not os.path.exists(key):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
            with open(key + ".pub") as p, open(os.path.expanduser("~/.ssh/authorized_keys"), "a") as a:
                a.write(p.read())
        argv = ["ssh", "-tt", "-i", key, "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
                "-o", "LogLevel=ERROR", "dev@127.0.0.1", "wldk", "-s", SESSION]
        t = FakeTerm(argv, 100, 30, 10, 20)
        t.wait(lambda: t.canvas()[3] == 1000 * 600, 30, "picture over ssh (pixel size forwarded)")
        compare(t, "over ssh")
        click(t, 0.25, 0.5)
        t.pump(0.5)
        t.send(kitty_type(f"echo via-ssh >> {out_file}\n"))
        wait_file(out_file, "Wldk-OK:42\nx\npasted\nLegacy\nctl\nvia-ssh\n")
        quit_wldk(t)

    # 8. The desktop ends itself.
    log("phase 8: the desktop exits while attached")
    # Then whatever is left on the tty, for the shell to read (also a
    # partial line, which a canonical tty holds back).
    left = "import os, select, tty; tty.setcbreak(0); print('LEFT', select.select([0], [], [], 1)[0] and os.read(0, 4096))"
    t = FakeTerm(["sh", "-c", f'wldk -s {SESSION}; exec python3 -c "{left}"'], 100, 30, 10, 20)
    t.late = b"\x1b[<35;76;-2M\x1b[<35;80;5M"
    t.wait(lambda: t.canvas()[3] == 1000 * 600, 20, "picture")
    try:
        swaymsg("exit")
    except subprocess.CalledProcessError:
        pass  # sway may go before it answers
    t.wait(lambda: not t.alive(), 15, "wldk leaves when the desktop exits")
    check(t.status == 0 and b"the command in session e2e exited" in t.raw and b"/e2e/wldk.log" in t.raw,
          f"told so, with both logs, exit 0 (got {t.status})")
    check(b"\x1b[?1049l" in t.raw, "terminal restored")
    check(b"LEFT []" in t.raw and b"35;76;-2M" not in t.raw,
          f"reports on the way are not left for the shell ({t.raw[-120:]!r})")
    check(session_pid() is None, "the session is gone")
    shutil.rmtree(cfg)


def single_app(out_file):
    log("phase 8b: a single app, foot: text off the US keymap through the input method")
    name = "e2e-ime"
    ime_file = out_file + ".ime"
    # foot, with the fonts and the PATH sway-session gives it.
    env = f'eval "$(grep ^export {shutil.which("sway-session")})"'
    t = FakeTerm(["wldk", "-s", name, "--", "sh", "-c", f'{env}; exec foot sh -c "cat > {ime_file}"'],
                 100, 30, 10, 20)
    t.wait(lambda: t.canvas()[3] == 1000 * 600, 30, "first picture covers the pane")
    # Refused, typing nothing, until foot has the focus.
    end = time.time() + 20
    while time.time() < end and wldk("-s", name, "type", "\u4e2d\u6587-\u00e9 ok\n", check=False).returncode:
        time.sleep(0.2)
    wait_file(ime_file, "\u4e2d\u6587-\u00e9 ok\n")
    # Attached: what the terminal's input method commits, in order with the
    # keys around it, and a paste.
    t.send(kitty_type("a") + "\u5b57".encode() + kitty_type("b\n"))
    t.send("\x1b[200~\u8cbc\u4e0a \u4e2d\x1b[201~".encode() + kitty_type("\n"))
    wait_file(ime_file, "\u4e2d\u6587-\u00e9 ok\na\u5b57b\n\u8cbc\u4e0a \u4e2d\n")
    # Ctrl and the U key with a Zhuyin layout, which reports the key as
    # U+3127: Ctrl-U all the same, which kills the line.
    t.send(kitty_type("xy") + b"\x1b[12583::117;5u\x1b[12583::117;5:3u" + kitty_type("z\n"))
    wait_file(ime_file, "\u4e2d\u6587-\u00e9 ok\na\u5b57b\n\u8cbc\u4e0a \u4e2d\nz\n")
    quit_wldk(t)
    wldk("-s", name, "stop")
    os.unlink(ime_file)


def x11_desktop(out_file):
    log("phase 9: X11 desktop: --x11 -- xfce-session")
    name = "e2e-x11"
    t = FakeTerm(["wldk", "-s", name, "--x11", "--", "xfce-session"], 100, 30, 10, 20)
    # Up includes xfdesktop's backdrop, which comes last: xfdesktop 4.20
    # keeps a backdrop still being rendered at the old size when the screen
    # changes before its first one is done, and the resize below then
    # leaves the new area black for good.
    t.wait(lambda: t.canvas()[3] == 1000 * 600 and running("xfwm4") and running("xfce4-panel")
           and fills(name) > 0.9, 60, "XFCE up (xfwm4, panel, backdrop) and on screen")
    check(x_screen(name) == (1000, 600), f"X screen is the pane, not scaled ({x_screen(name)})")
    st = wldk("-s", name, "status").stdout
    check(re.search(r"^command   xfce-session\nx11       :\d+\n", st, re.M),
          f"wldk status: the command, and its X display ({st!r})")
    t.pump(3.0)
    compare(t, "XFCE", session=name)
    t.set_size(120, 40, 10, 20)
    t.wait(lambda: x_screen(name) == (1200, 800), 10, "X screen follows the resize")
    t.wait(lambda: fills(name) > 0.9, 20, "XFCE fills the resized screen")
    # Detached, the seat keeps its devices: Xwayland (24.1) crashes on the
    # next deactivation if its pointer device goes away.
    quit_wldk(t)
    subprocess.run(["wlr-randr", "--output", "HEADLESS-1", "--custom-mode", "1000x600"], env=monitor_env(name), check=True)
    time.sleep(2)
    check(x_screen(name) == (1000, 600) and session_pid(name), "detached resize: X screen follows, session alive")
    t = FakeTerm(["wldk", "-s", name], 100, 30, 10, 20)
    t.wait(lambda: t.canvas()[3] == 1000 * 600, 20, "reattached")
    # XFCE's own shortcut opens a terminal; type into it.
    t.send(b"\x1b[57442;5u\x1b[57443;7u\x1b[116;7u\x1b[116;7:3u\x1b[57443;5:3u\x1b[57442;1:3u")
    t.wait(lambda: running("xfce4-terminal"), 20, "Ctrl+Alt+T opened xfce4-terminal")
    t.pump(3.0)
    # Text off the keymap is not typed, and nothing else in its place.
    t.send(kitty_type("echo x11-") + "中文-é".encode() + kitty_type(f"ok > {out_file}.x11\n"))
    wait_file(out_file + ".x11", "x11-ok\n", timeout=20)
    os.unlink(out_file + ".x11")
    quit_wldk(t)
    wldk("-s", name, "stop")


def drm_device():
    """Whether the test user can open a DRM device."""
    nodes = glob.glob("/dev/dri/*")
    return any(os.access(n, os.R_OK | os.W_OK) for n in nodes if not os.path.isdir(n))


def plasma_desktop(out_file):
    log("phase 10: Plasma: -- plasma-session")
    # KWin 6.8 draws only for a device the monitor names: a DRM device, or
    # /dev/udmabuf when there is none.
    if not drm_device() and not os.access("/dev/udmabuf", os.R_OK | os.W_OK):
        log("     skipped: no DRM device or /dev/udmabuf to open here")
        return
    name = "e2e-plasma"
    # Plasma must not depend on an earlier X session having made this.
    subprocess.run(["rm", "-rf", "/tmp/.X11-unix"], capture_output=True)
    t = FakeTerm(["wldk", "-s", name, "--", "plasma-session"], 100, 30, 10, 20)
    t.wait(lambda: t.canvas()[3] == 1000 * 600 and running("plasmashell"), 90, "Plasma up (plasmashell) and on screen")
    t.pump(10.0)
    _, _, shot = screenshot(name)
    colours = len({shot[i:i + 3] for i in range(0, len(shot), 3 * 97)})
    check(colours > 50, f"Plasma draws its desktop, not a blank screen ({colours} colours sampled)")
    compare(t, "Plasma", tries=12, session=name)
    t.set_size(120, 40, 10, 20)
    t.wait(lambda: output_mode(name)[:2] == (1200, 800) and t.canvas()[3] == 1200 * 800, 15, "Plasma follows the resize")
    t.wait(lambda: fills(name) > 0.9, 20, f"Plasma fills the resized screen ({fills(name):.2f} of the corner lit)")
    t.pump(5.0)
    compare(t, "Plasma resized", tries=12, session=name)
    # Plasma's own shortcut opens Konsole; type into it. The terminal
    # reports the modifiers on the key alone (as when they were set without
    # a key press): KWin only sees them if wldk presses the modifier keys.
    t.send(b"\x1b[116;7u\x1b[116;7:3u")
    t.wait(lambda: running("konsole"), 30, "Ctrl+Alt+T opened Konsole")
    t.pump(5.0)
    t.send(kitty_type(f"echo plasma-ok > {out_file}.plasma\n"))
    wait_file(out_file + ".plasma", "plasma-ok\n", timeout=30)
    os.unlink(out_file + ".plasma")
    quit_wldk(t)
    wldk("-s", name, "stop")


def hypr_size():
    """Hyprland's own monitor size (the newest instance), from hyprctl."""
    sigs = sorted(glob.glob(f"/run/user/{os.getuid()}/hypr/*/"), key=os.path.getmtime)
    if not sigs:
        return None
    env = dict(os.environ, HYPRLAND_INSTANCE_SIGNATURE=os.path.basename(sigs[-1].rstrip("/")))
    out = subprocess.run(["hyprctl", "monitors", "-j"], capture_output=True, text=True, env=env).stdout
    try:
        monitors = json.loads(out)
    except ValueError:
        return None
    return (monitors[0]["width"], monitors[0]["height"]) if monitors else None


def hypr_display(session):
    """The environment of Hyprland's own display (the newest instance)."""
    out = subprocess.run(["hyprctl", "instances", "-j"], capture_output=True, text=True).stdout
    newest = max(json.loads(out), key=lambda i: i["time"])
    return dict(monitor_env(session), WAYLAND_DISPLAY=newest["wl_socket"])


def hyprland_desktop(out_file):
    log("phase 11: Hyprland: -- hyprland-session")
    if not drm_device():
        log("     skipped: no DRM device to open here")
        return
    name = "e2e-hypr"
    t = FakeTerm(["wldk", "-s", name, "--", "hyprland-session"], 100, 30, 10, 20)
    t.wait(lambda: t.canvas()[3] == 1000 * 600 and running("Hyprland"), 60, "Hyprland up and on screen")
    t.wait(lambda: hypr_size() == (1000, 600), 10, f"Hyprland takes the pane's size ({hypr_size()})")
    t.pump(2.0)
    compare(t, "Hyprland", session=name)
    # Its dmabufs, copied out by a GPU or mapped: the right way up, in the
    # right colours, every change.
    t.wait(lambda: screenshot(env=hypr_display(name)) == screenshot(name), 10,
           "the monitor shows what Hyprland drew")
    t.set_size(120, 40, 10, 20)
    t.wait(lambda: hypr_size() == (1200, 800), 15, "Hyprland follows the resize")
    t.wait(lambda: fills(name) > 0.9, 15, "Hyprland fills the resized screen")
    # The session's own binding opens a terminal; type into it.
    t.send(b"\x1b[57442;5u\x1b[57443;7u\x1b[116;7u\x1b[116;7:3u\x1b[57443;5:3u\x1b[57442;1:3u")
    t.wait(lambda: running("foot"), 20, "Ctrl+Alt+T opened foot")
    t.pump(3.0)
    t.send(kitty_type(f"echo hypr-ok > {out_file}.hypr\n"))
    wait_file(out_file + ".hypr", "hypr-ok\n", timeout=20)
    if os.path.exists(out_file + ".hypr"):
        os.unlink(out_file + ".hypr")
    quit_wldk(t)
    wldk("-s", name, "stop")
    t.wait(lambda: not running("Hyprland") and not running("foot"), 10, "stop leaves no Hyprland or foot")


def main():
    for s in (SESSION, "e2e-bad", "e2e-fd", "e2e-left", "e2e-ime", "e2e-x11", "e2e-plasma", "e2e-hypr"):
        wldk("-s", s, "stop")
    out_file = f"/tmp/wldk-e2e-{os.getpid()}"
    logf = f"/tmp/wldk-e2e-{os.getpid()}.log"
    cli_rules()
    wayland_desktop(out_file, logf)
    single_app(out_file)
    if os.environ.get("WLDK_E2E_DESKTOPS", "1") == "1":
        x11_desktop(out_file)
        plasma_desktop(out_file)
        hyprland_desktop(out_file)
    if os.path.exists(out_file):
        os.unlink(out_file)
    if FAILURES:
        log(f"{len(FAILURES)} FAILED (wldk log: {logf}):")
        for f in FAILURES:
            log(f"  - {f}")
        sys.exit(1)
    os.unlink(logf)
    log("all passed")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, lambda *_: (log("FAIL: global timeout"), sys.exit(2)))
    signal.alarm(1200)
    main()
