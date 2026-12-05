#!/usr/bin/env python3
"""Measure wldk on fixed scenes.

Starts a nested sway (tests/sway.conf, one foot), attaches to it at
1920x1080 (192x54 cells of 10x20) on a pty, and runs each scene in that
terminal for a fixed time while counting what reaches the terminal: bytes,
frames, CPU of the attached wldk and of the virtual monitor, the delay from a
key to the first picture after it, how long the picture keeps coming once
the scene stops (what was still on its way), and wldk's own per-stage times
from its log.

Runs where e2e.py runs (the wldk-test image, as dev). WLDK_BENCH_SSH=1
attaches through `ssh dev@127.0.0.1`, as e2e.py's ssh phase does; with the
container's loopback shaped as root (`tc qdisc add dev lo root netem delay
20ms rate 10mbit`, in a container run with --cap-add NET_ADMIN) that is a
slow link.
"""

import os
import re
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(__file__))
import e2e  # noqa: E402

SESSION = "bench"
COLS, ROWS, CW, CH = 192, 54, 10, 20
SECONDS = 15
CTRL_C = b"\x1b[99;5u\x1b[99;5:3u"


class CountingTerm(e2e.FakeTerm):
    """Once the picture is up: count what arrives instead of decoding it,
    so that the terminal side never holds wldk back; still answer DA1. There
    is no going back: the bytes skipped may end in the middle of an image."""

    counting = False

    def pump(self, timeout=0.05):
        if not self.counting:
            return super().pump(timeout)
        end = time.time() + timeout
        while True:
            left = max(0.0, end - time.time())
            r = e2e.select.select([self.fd], [], [], left)[0]
            if not r:
                break
            try:
                data = os.read(self.fd, 1 << 20)
            except OSError:
                data = b""
            if not data:
                self.reap(block=True)
                break
            self.last_byte = time.time()
            if self.first_after is None:
                self.first_after = self.last_byte
            self.bytes += len(data)
            self.frames += data.count(b"\x1b[?2026h")
            for _ in range(data.count(b"\x1b[c")):
                self.send(b"\x1b[?62;22c")
        self.reap()

    def start_counting(self):
        self.counting = True
        self.last_byte = 0.0
        self.reset()

    def reset(self):
        self.bytes = self.frames = 0
        self.first_after = None


def cpu_seconds(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def attached_wldk(logf):
    """The pid of the wldk writing `logf` (not the ssh that started it)."""
    for p in os.listdir("/proc"):
        try:
            argv = open(f"/proc/{p}/cmdline", "rb").read().split(b"\0")
        except OSError:
            continue
        if logf.encode() in argv and os.path.basename(argv[0]) != b"ssh":
            return int(p)
    return None


STATS = re.compile(r"\[ *([\d.]+)\] stats: ([\d.]+) frames/s captured, ([\d.]+) sent, [\d.]+ MB/s; "
                   r"a frame: read ([\d.]+) ms, encode ([\d.]+) ms, write ([\d.]+) ms, ([\d.]+) tiles")


def stages(logf, t0, t1):
    """wldk's own figures (sent frames/s, ms a frame in read, encode and
    write, tiles a frame) from its stats lines, each of which covers the 5 s
    or so before it, wholly within [t0, t1] (seconds since wldk started)."""
    with open(logf) as f:
        rows = [tuple(map(float, m.groups())) for m in STATS.finditer(f.read())]
    rows = [r[2:] for r in rows if r[0] - 5.0 >= t0 and r[0] <= t1]
    return tuple(statistics.mean(c) for c in zip(*rows)) if rows else None


def scene(t, wldk, origin, monitor, logf, name, start=None, keys=None):
    """Run a scene for SECONDS; returns its row of results."""
    if start:
        t.send(e2e.kitty_type(start + "\n"))
        t.pump(2.0)
    cpu0 = cpu_seconds(wldk), cpu_seconds(monitor)
    t.reset()
    t0 = time.time()
    delays = []
    while time.time() - t0 < SECONDS:
        if keys:
            # One key at a time: the next waits for this one's picture (or
            # 1 s), and a moment after it, so that what arrives is its own.
            t.first_after = None
            sent = time.time()
            t.send(e2e.kitty_type(keys))
            while t.first_after is None and time.time() - sent < 1.0:
                t.pump(0.01)
            if t.first_after is not None:
                delays.append((t.first_after - sent) * 1e3)
            t.pump(0.15)
        else:
            t.pump(0.1)
    dt = time.time() - t0
    wldk_cpu = (cpu_seconds(wldk) - cpu0[0]) / dt * 100
    mon_cpu = (cpu_seconds(monitor) - cpu0[1]) / dt * 100
    frames, mb = t.frames / dt, t.bytes / dt / 1e6
    # Stop it, also what was typed: how long does the picture keep coming?
    t.send(CTRL_C)
    stopped = time.time()
    while time.time() - max(t.last_byte, stopped) < 2.0 and time.time() - stopped < 120:
        t.pump(0.1)
    drain = max(0.0, t.last_byte - stopped)
    own = stages(logf, t0 - origin, t0 - origin + dt)
    t.send(e2e.kitty_type("clear\n"))
    t.pump(2.0)
    lat = f"{statistics.median(delays):.0f}/{max(delays):.0f}" if delays else "-"
    own = " | ".join(f"{v:.1f}" if i in (0, 4) else f"{v:.2f}" for i, v in enumerate(own)) if own else "- | - | - | - | -"
    return (f"{name} | {frames:.1f} | {mb:.2f} | {wldk_cpu:.0f} | {mon_cpu:.0f} | {own} | {lat} | "
            f"{drain:.1f}")


def main():
    e2e.wldk("-s", SESSION, "stop")
    cfg = tempfile.mkdtemp()
    os.makedirs(f"{cfg}/sway")
    e2e.shutil.copy(os.path.join(os.path.dirname(__file__), "sway.conf"), f"{cfg}/sway/config")
    subprocess.run(["wldk", "-s", SESSION, "start", "--", "sway-session"], capture_output=True, check=True,
                   env=dict(os.environ, XDG_CONFIG_HOME=cfg))
    logf = f"/tmp/wldk-bench-{os.getpid()}.log"
    argv = ["wldk", "-s", SESSION, "--log", logf]
    ssh = os.environ.get("WLDK_BENCH_SSH") == "1"
    if ssh:
        key = os.path.expanduser("~/.ssh/id_e2e")
        if not os.path.exists(key):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
            with open(key + ".pub") as p, open(os.path.expanduser("~/.ssh/authorized_keys"), "a") as a:
                a.write(p.read())
        argv = ["ssh", "-tt", "-i", key, "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
                "-o", "LogLevel=ERROR", "dev@127.0.0.1"] + argv
    origin = time.time()
    t = CountingTerm(argv, COLS, ROWS, CW, CH)
    W, H = COLS * CW, ROWS * CH
    t.wait(lambda: t.canvas()[3] == W * H and e2e.running("foot"), 60, "the desktop is up")
    t.wait(lambda: e2e.output_mode(SESSION)[:2] == (W, H), 15, "the monitor takes the pane's size")
    e2e.click(t, 0.5, 0.5)
    t.pump(3.0)
    monitor = int(e2e.session_pid(SESSION).split()[-1])
    wldk = attached_wldk(logf)
    t.start_counting()
    rows = [
        scene(t, wldk, origin, monitor, logf, "idle"),
        scene(t, wldk, origin, monitor, logf, "typing", keys="x"),
        scene(t, wldk, origin, monitor, logf, "scrolling (50 lines/s)",
              start='for i in $(seq 100000); do echo "line $i: the quick brown fox jumps over the lazy dog"; '
                    'sleep 0.02; done'),
        scene(t, wldk, origin, monitor, logf, "flood (base64 urandom)", start="base64 /dev/urandom"),
    ]
    threads = next(l.split()[1] for l in open(f"/proc/{wldk}/status") if l.startswith("Threads:"))
    e2e.wldk("-s", SESSION, "stop")
    t.wait(lambda: not t.alive(), 10, "wldk leaves with the session")
    if os.environ.get("WLDK_BENCH_KEEP_LOG"):
        print(f"wldk log: {logf}")
    else:
        os.unlink(logf)
    print(f"{W}x{H}, {'over ssh, ' if ssh else ''}{SECONDS} s a scene, wldk ran {threads} threads. "
          "frames/s and MB/s: what reached")
    print("the terminal. From wldk's log: sent frames/s, and a frame's read, encode and write ms and tiles.")
    print("Key delay: median/max ms from a key to the first byte after it. Lag: s the picture kept coming")
    print("after the scene stopped.")
    print("scene | frames/s | MB/s | wldk CPU% | monitor CPU% | wldk frames/s | read | encode | write | tiles"
          " | key delay | lag")
    print("\n".join(rows))


if __name__ == "__main__":
    main()
