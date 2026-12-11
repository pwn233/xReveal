#!/usr/bin/python3 -I
"""Run the verification card, macOS (#220) or Windows (#227), and write its run folder (#222).

    /usr/bin/python3 -I scripts/verify/card.py                # the whole card, about 4½ hours (macOS)
    py -3 -I scripts\\verify\\card.py                         # the same on Windows, about 5 hours
    ... card.py --quick        # every step, shortened (~20 min)
    ... card.py --no-manual    # skip the unplug/replug by hand
    ... card.py --out DIR      # run folder (default below)

One runner for both OSes: the steps, rules and run folder are the same, and each OS has its own way
to launch, sample, sleep and find its crash reports. `card-macos.py` is the macOS card's old name and
runs this.

macOS: it runs the card's steps in order on the signed .app (default `target/dev-app/xReveal.app`,
built by `scripts/dev-app.sh --release`), drives it through the driver (#204) and samples it with
`sample-macos.py` (#207). The person only does the unplug/replug, when asked.

Windows: the release `xreveal.exe` (default `target\\release\\xreveal.exe`), started with its stdin and
stdout as pipes and Windows' default error mode (so WER reports its crashes, #214), sampled by
`sample-windows.ps1`. It also moves the window between monitors and flips the Camera and Microphone
privacy switches (HKCU `ConsentStore`). `powercfg /requests` needs admin: the runner asks for it
once, with a UAC prompt the person approves.

- Before: backs up the person's `setup.toml` and sets the card's values (#194). It puts the backup
  back at the end, byte for byte, even after a failure or Ctrl+C.
- The driver: `XREVEAL_DRIVE=1`, commands through a FIFO the runner holds read-write (`O_RDWR`,
  written with `os.write`: a buffered writer stalls, and opening the writer after `open` deadlocks).
  Answers are read from xReveal's stdout file. Each step waits for `state` to settle; recoveries are
  timed from `state`. xReveal is brought to the front before keys (#200).
- The drawer's Audio output, Video format and Source are picked with its own keys (`tab`, `up`,
  `down`, `left`, `right`; src/drawer/nav.rs), never click positions.
- Sleep/wake needs the card's one-time sudoers entry for `pmset`; without it that step is "not run".
  Without a second wired output (a USB audio adapter), the Audio output batch is "not run".

The run folder (`~/Documents/xreveal-card-<os>-<date>/`) holds `run.log` (every driver command and
answer, timestamped), the sampler's `samples.csv`, `minutes.csv` and `summary.md`, `states.csv`
(the driver's `state` every 5 s), `batches.json` and `card.md` (the card's table, filled in).
"""

import argparse
import csv
import json
import math
import os
import re
import signal
import subprocess
import sys
import threading
import time
from datetime import datetime

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True  # no __pycache__ next to the scripts
import analyze  # noqa: E402  (median, fit, parse_time: the sampler's own rules)

WIN = sys.platform == "win32"
OS_NAME = "Windows" if WIN else "macOS"

if WIN:
    # Redirected to a file, Windows' Python writes cp1252, which has no "↔" or "›".
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    SETTINGS = os.path.join(os.environ.get("LOCALAPPDATA", ""), "xReveal")
else:
    SETTINGS = os.path.expanduser("~/Library/Application Support/xReveal")
SETUP = os.path.join(SETTINGS, "setup.toml")
MARKER = os.path.join(SETTINGS, "running.toml")
PANIC = os.path.join(SETTINGS, "last-panic.txt")
XLOG = os.path.join(SETTINGS, "xreveal.log")
REPORTS = os.path.expanduser("~/Library/Logs/DiagnosticReports")
# WER LocalDumps' folder (#193: the card's one-time `reg add`), dumps named xreveal.exe.<pid>.dmp.
DUMPS = os.path.join(os.environ.get("LOCALAPPDATA", ""), "CrashDumps")

# The card's setup.toml values (#220 and #227 Setup, #194): (table, key, TOML value). "" is the
# top level. On Windows [window] is the client size: 1695×935 is #194's 1711×974 window (#214).
CARD_VALUES = [
    ("", "window-mode", '"windowed"'),
    # Frame generation Off: the card's budgets and baselines are Off's (#265).
    ("", "frame-generation", "false"),
    ("", "sound-skipped", "false"),
    ("window", "width", "1695.0" if WIN else "1280.0"),
    ("window", "height", "935.0" if WIN else "855.0"),
    ("stats", "shown", "true"),
]
# What every 10th launch sets `whats-new-seen` back to, so What's new shows (#197).
OLD_VERSION = '"0.0.0"'

# Minutes, cycles and counts: the card (#220, #227), and --quick to test the runner itself.
# `flips` (Windows only): privacy flips each for Camera and Microphone.
FULL = {"warm_up": 10, "soak": 120, "fs_settle": 5, "fs_measure": 10, "warm_cycles": 5, "cycles": 200,
        "window_s": 60, "sleeps": 10, "unplugs": 10, "launches": 50, "whats_new_every": 10, "flips": 20}
QUICK = {"warm_up": 0.5, "soak": 2, "fs_settle": 0.5, "fs_measure": 1, "warm_cycles": 1, "cycles": 5,
         "window_s": 20, "sleeps": 2, "unplugs": 2, "launches": 3, "whats_new_every": 3, "flips": 2}

PAUSE = 2.0          # each step waits for `state` to settle, then 2 s more (#197)
BURST, BURST_GAP = 20, 0.1   # rapid bursts: 20 actions 100 ms apart (#197)
POLL = 0.03          # how often `state` is asked while waiting for a step
EVERY = 5.0          # the 5 s cadence of states.csv (gpu_pct is a 5 s figure, #218)

# Budgets and limits, with where they come from.
CPU_MAX, GPU_MAX, SHARE_MAX = 5.0, 10.0, 8.3              # §4
LAUNCH_MEDIAN_MAX, LAUNCH_ANY_MAX = 1000.0, 1500.0         # §4, #220 row 4 (ms)
CEILINGS = {"windowed": 290.0, "fullscreen": 250.0}        # §4, #195, #201, #220 (MB): Windowed covers the UI animating
# Windows (§4, #195, #227): Task Manager's Memory (Working Set - Private) and its Dedicated GPU
# memory, per state (MB). Windowed covers the UI being used, as on macOS: ~43 MB once the drawer,
# overlay, Fullscreen and Video format have been cycled, with Private Bytes flat (#239, #227).
WIN_MEMORY_MAX = {"windowed": 60.0, "fullscreen": 40.0}
WIN_GPU_MEMORY = {"windowed": 120.0, "fullscreen": 290.0}
LEAK_MB_H, COUNT_PER_H = 1.0, 10.0                         # #192
LEAK_KB_CYCLE = 10.0                                       # #192, #197
HANDLES_PER_CYCLE = 0.5                                    # #227 row 8 (Windows)
FRAMES_MIN = 0.95                                          # #192: of the source rate
WAKE_LIMIT = 10.0                                             # #197 (s)
# Windows needs ~5 s to open the Reference card after a replug, with or without xReveal (#238).
REPLUG_LIMIT = 7.0 if WIN else 5.0                            # #197, #238 (s)
BLOCKED_LIMIT, UNBLOCKED_LIMIT = 1.0, 3.0                  # #227 row 11 (s): privacy flips

PASS, FAIL, NOT_RUN, INCONCLUSIVE, REPORTED = "✅", "❌", "not run", "inconclusive", "reported"

# The capture card's own sound device: a wired output, but not the second one the card means.
CARD_AUDIO = ("USB2 Digital Audio", "MACROSILICON")


def now_stamp():
    t = time.time()
    return time.strftime("%H:%M:%S", time.localtime(t)) + ".%03d" % int((t % 1) * 1000)


class Log:
    """run.log: what the runner does, and every driver command and answer, timestamped."""

    def __init__(self, path):
        self.f = open(path, "a", buffering=1, encoding="utf-8")

    def __call__(self, *parts):
        line = "{} {}".format(now_stamp(), " ".join(str(p) for p in parts))
        self.f.write(line + "\n")
        print(line, flush=True)

    def quiet(self, *parts):
        self.f.write("{} {}\n".format(now_stamp(), " ".join(str(p) for p in parts)))


class NoAnswer(Exception):
    """xReveal didn't answer a driver command: it has crashed, hung or quit."""


class CardStop(Exception):
    """The card can't go on (no picture, xReveal gone): what's left is not run."""


# --- setup.toml, edited line by line so every other key (and the person's formatting) stays

def set_toml(text, table, key, value):
    """`text` with `key = value` in `[table]` ("" for the top level), added when missing."""
    lines = text.split("\n")
    current, start, end = "", 0 if table == "" else None, None
    for i, line in enumerate(lines):
        head = re.match(r"\s*\[\[?([^\]]+)\]\]?\s*$", line)
        if head:
            if current == table and start is not None and end is None:
                end = i
            current = head.group(1).strip()
            if current == table and start is None:
                start = i + 1
            continue
        if current == table and re.match(r"\s*{}\s*=".format(re.escape(key)), line):
            lines[i] = "{} = {}".format(key, value)
            return "\n".join(lines)
    if start is None:  # no such table: add it at the end
        return text.rstrip("\n") + "\n\n[{}]\n{} = {}\n".format(table, key, value)
    if end is None:
        end = len(lines)
    # After the table's last key, before the blank lines that end it.
    at = end
    while at > start and lines[at - 1].strip() == "":
        at -= 1
    lines.insert(at, "{} = {}".format(key, value))
    return "\n".join(lines)


def get_toml(text, table, key):
    current = ""
    for line in text.split("\n"):
        head = re.match(r"\s*\[\[?([^\]]+)\]\]?\s*$", line)
        if head:
            current = head.group(1).strip()
        elif current == table:
            m = re.match(r"\s*{}\s*=\s*(.*?)\s*$".format(re.escape(key)), line)
            if m:
                return m.group(1)
    return None


def read_bytes(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return None


def write_bytes(path, data):
    with open(path, "wb") as f:
        f.write(data)


def changed_lines(before, after):
    """The lines of `after` that differ from `before` (setup.toml is small)."""
    a, b = before.decode("utf-8", "replace").split("\n"), after.decode("utf-8", "replace").split("\n")
    return sorted(set(b) - set(a)) + ["(gone) " + line for line in sorted(set(a) - set(b))]


# --- processes

if WIN:
    import cardwin  # noqa: E402  (the Windows side: processes, power, privacy, audio endpoints, WER)


def xreveal_pids():
    if WIN:
        return cardwin.pids("xreveal.exe")
    r = subprocess.run(["pgrep", "-x", "xreveal"], stdout=subprocess.PIPE, universal_newlines=True)
    return {int(p) for p in r.stdout.split()}


def os_reports_for(pid, kind):
    """The OS's crash reports for process `pid`, matched by its pid (never by a new file name):
    `.ips` files on macOS; on Windows, Application event 1000 and the LocalDumps dump."""
    return cardwin.wer_reports(pid, DUMPS) if WIN else ips_for(pid)


def ips_for(pid):
    """ReportCrash's xreveal*.ips reports of process `pid` (their second JSON part's "pid")."""
    found = []
    for name in sorted(os.listdir(REPORTS)) if os.path.isdir(REPORTS) else []:
        if not (name.startswith("xreveal") and name.endswith(".ips")):
            continue
        try:
            with open(os.path.join(REPORTS, name), encoding="utf-8", errors="replace") as f:
                body = f.read().split("\n", 1)[1]
            if json.loads(body).get("pid") == pid:
                found.append(name)
        except (OSError, IndexError, ValueError):
            continue
    return found


UNPLUG_WAIT = 600   # s: how long a spoken unplug/replug step waits for the person


def say(text):
    """Speaks `text` (the unattended unplug/replug steps): `say` on macOS, System.Speech on Windows."""
    if WIN:
        return cardwin.say(text)
    subprocess.run(["say", text], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def wait_for_usb(name, timeout):
    """Waits for a USB device named `name` to be on the bus (ioreg; on Windows, present in Plug and
    Play); returns when it appeared."""
    if WIN:
        return cardwin.wait_for_device(name, timeout)
    end = time.time() + timeout
    while time.time() < end:
        r = subprocess.run(["ioreg", "-p", "IOUSB", "-w0"], stdout=subprocess.PIPE, universal_newlines=True)
        if any(name in line for line in r.stdout.splitlines()):
            return time.time()
        time.sleep(0.2)
    return None


def alive(pid):
    if WIN:
        return cardwin.alive(pid)   # os.kill(pid, 0) on Windows would send it Ctrl+C
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def wait_gone(pid, timeout):
    end = time.time() + timeout
    while time.time() < end:
        if not alive(pid):
            return True
        time.sleep(0.05)
    return not alive(pid)


def stop(pid):
    """SIGTERM, then SIGKILL: only for an xReveal the runner launched and can't quit. On Windows,
    `taskkill` (a close message), then `taskkill /F`."""
    if WIN:
        for force in (False, True):
            if not alive(pid):
                return
            subprocess.run(["taskkill", "/PID", str(pid)] + (["/F"] if force else []), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            wait_gone(pid, 5)
        return
    for sig, wait in ((signal.SIGTERM, 5), (signal.SIGKILL, 5)):
        if not alive(pid):
            return
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            return
        wait_gone(pid, wait)


# --- the driver

class Driver:
    """One xReveal, launched with `open` and driven through a FIFO (#204, spec §5).

    `open` is a must: macOS gives the Camera and Microphone grants to the .app. The FIFO is held
    read-write by the runner before `open` starts, so neither side ever blocks opening it.

    On Windows it's started directly, its stdin and stdout pipes (#214), with Windows' default
    error mode: a runner started from Git Bash would otherwise pass on `SEM_NOGPFAULTERRORBOX`,
    and WER would never report its crashes."""

    def __init__(self, run, name, env=()):
        self.run, self.name = run, name
        folder = os.path.join(run.folder, "xreveal-io")
        os.makedirs(folder, exist_ok=True)
        stdout = os.path.join(folder, name + "-stdout.txt")
        stderr = os.path.join(folder, name + "-stderr.txt")
        self.partial, self.queue, self.owed = "", [], 0
        self.last, self.last_kept, self.kept = None, 0.0, []
        if WIN:
            self._launch_windows(env, stdout, stderr)
            return
        self.fifo = os.path.join(folder, name + ".fifo")
        if os.path.exists(self.fifo):
            os.remove(self.fifo)
        os.mkfifo(self.fifo)
        open(stdout, "w").close()
        self.wfd = os.open(self.fifo, os.O_RDWR)
        self.reader = open(stdout, encoding="utf-8", errors="replace")
        before = xreveal_pids()
        command = ["open", "-n", "--env", "XREVEAL_DRIVE=1"]
        for e in env:
            command += ["--env", e]
        command += ["--stdin", self.fifo, "--stdout", stdout, "--stderr", stderr, run.app]
        self.launched = time.time()
        subprocess.check_call(command, timeout=30)
        self.pid = None
        end = time.time() + 15
        while time.time() < end and self.pid is None:
            new = xreveal_pids() - before
            self.pid = max(new) if new else None
            time.sleep(0.02)
        run.log(name, "launched", "pid", self.pid, "with " + " ".join(env) if env else "")
        if self.pid is None:
            raise CardStop("xReveal didn't start")

    def _launch_windows(self, env, stdout, stderr):
        environment = dict(os.environ, XREVEAL_DRIVE="1")
        for e in env:
            key, value = e.split("=", 1)
            environment[key] = value
        self.lines = []            # the reader thread appends stdout's lines here
        self.lock = threading.Lock()
        self.err = open(stderr, "wb")
        self.launched = time.time()
        try:
            self.proc = subprocess.Popen([self.run.app], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err,
                                         env=environment, creationflags=subprocess.CREATE_DEFAULT_ERROR_MODE)
        except OSError as e:
            raise CardStop("xReveal didn't start: {}".format(e))
        self.pid = self.proc.pid
        self.handle = cardwin.ProcessHandle(self.pid)   # GDI/USER objects (#192), read every 5 s
        out = open(stdout, "w", encoding="utf-8")

        def pump():
            for raw in iter(self.proc.stdout.readline, b""):
                line = raw.decode("utf-8", "replace").rstrip("\r\n")
                out.write(line + "\n")
                out.flush()
                with self.lock:
                    self.lines.append(line)
            out.close()
        threading.Thread(target=pump, name="xreveal-stdout-" + self.name, daemon=True).start()
        self.run.log(self.name, "launched", "pid", self.pid, "with " + " ".join(env) if env else "")

    def _answers(self):
        if WIN:
            with self.lock:
                lines, self.lines = self.lines, []
            self.queue += [line[len("drive: "):] for line in lines if line.startswith("drive: ")]
            while self.queue and self.owed:  # answers to commands that timed out
                self.queue.pop(0)
                self.owed -= 1
            return
        data = self.reader.read()
        if data:
            lines = (self.partial + data).split("\n")
            self.partial = lines.pop()
            self.queue += [line[len("drive: "):] for line in lines if line.startswith("drive: ")]
        while self.queue and self.owed:  # answers to commands that timed out
            self.queue.pop(0)
            self.owed -= 1

    def _next(self, timeout):
        end = time.time() + timeout
        while True:
            self._answers()
            if self.queue:
                return self.queue.pop(0)
            if time.time() > end or not alive(self.pid):
                return None
            time.sleep(0.005)

    def ready(self, timeout=30):
        answer = self._next(timeout)
        self.run.log.quiet("<", self.name, answer)
        if answer != "ready":
            raise CardStop("{}: no `drive: ready` (got {!r})".format(self.name, answer))
        return time.time() - self.launched

    def send(self, command, timeout=10.0):
        if WIN:
            try:
                self.proc.stdin.write((command + "\n").encode())
                self.proc.stdin.flush()
            except OSError:   # the pipe is gone: xReveal has exited
                self.run.log.quiet(">", self.name, command, "(xReveal is gone)")
                raise NoAnswer("{}: no answer to {!r} (xReveal is gone)".format(self.name, command))
        else:
            os.write(self.wfd, (command + "\n").encode())
        self.run.log.quiet(">", self.name, command)
        answer = self._next(timeout)
        self.run.log.quiet("<", self.name, answer if answer is not None else "(no answer)")
        if answer is None:
            self.owed += 1
            raise NoAnswer("{}: no answer to {!r}{}".format(self.name, command, "" if alive(self.pid) else " (xReveal is gone)"))
        return answer

    def state(self):
        s = json.loads(self.send("state"))
        self.last = s
        if time.time() - self.last_kept >= EVERY - 0.05:
            self.last_kept = time.time()
            self.run.keep(self, s)
        return s

    def until(self, check, limit, since=None):
        """Asks `state` until `check` holds: the seconds since `since` (default now), or None."""
        t0 = since or time.time()
        while True:
            s = self.state()
            if check(s):
                return time.time() - t0
            if time.time() - t0 > limit:
                return None
            time.sleep(POLL)

    def idle(self, seconds):
        """Leaves xReveal alone for `seconds`, asking `state` every 5 s."""
        end = time.time() + seconds
        while time.time() < end:
            self.state()
            time.sleep(max(0.0, min(EVERY - (time.time() - self.last_kept), end - time.time())))

    def quit(self, timeout=15):
        """Quits as Cmd+Q does: the seconds until the process was gone, or None."""
        t0 = time.time()
        try:
            self.send("quit")
        except NoAnswer:
            pass
        return time.time() - t0 if wait_gone(self.pid, timeout) else None

    def close(self):
        if self.pid and alive(self.pid):
            self.run.log(self.name, "still running: stopping pid", self.pid)
            stop(self.pid)
        if WIN:
            for f in (self.proc.stdin, self.err):
                try:
                    f.close()
                except OSError:
                    pass
            self.handle.close()
            return
        os.close(self.wfd)
        self.reader.close()
        os.remove(self.fifo)


# --- what `state` says

FORMAT = re.compile(r"(\d+)\s*[×x]\s*(\d+)\s*@\s*([\d.]+)")


def source_rate(s):
    m = FORMAT.search(s.get("status") or "")
    return float(m.group(3)) if m else math.nan


def showing(fmt=None, name=None):
    """The live picture, of `name` (in the status) at `fmt` ("1920×1080@50")."""
    def check(s):
        if s["screen"] != "Picture" or (s.get("status") or "").startswith("Restarting"):
            return False
        status = s.get("status") or ""
        if name and name not in status:
            return False
        if fmt:
            m = FORMAT.search(status)
            if not m or "{}×{}@{:g}".format(m.group(1), m.group(2), round(float(m.group(3)))) != fmt:
                return False
        return True
    return check


def settled(fullscreen):
    return lambda s: s["fullscreen"] == fullscreen and not s["transition_in_progress"]


TABS = ["Source", "Display", "Colour", "Audio", "Interface"]  # Tab::ALL, src/drawer.rs


# --- the paced batches (#197): each cycle goes there and back, every step waits to settle + 2 s

class Batch:
    key = title = ""
    limit = 1.0

    def __init__(self, run):
        self.run = run
        self.d = run.main

    def prepare(self):
        """None, or why this batch can't run here."""
        return None

    def cycle(self):
        """One cycle: the recovery of each step (seconds, or None when it missed)."""
        raise NotImplementedError

    def finish(self):
        pass

    def burst_actions(self):
        """The burst's 20 commands and the check for the state the last one asked for."""
        raise NotImplementedError

    def step(self, command, check, pause=PAUSE):
        """Sends `command`, waits for `check`, then `pause`: the recovery in seconds, or None."""
        t0 = time.time()
        self.d.send(command)
        took = self.d.until(check, self.limit + 5, since=t0)
        if took is None or took > self.limit:
            self.run.log("  {}: {} -> {} (limit {:g} s)".format(self.key, command, "missed" if took is None else "%.2f s" % took, self.limit))
        time.sleep(pause)
        return took


class Overlay(Batch):
    key, title, limit = "overlay", "Overlay (F3)", 1.0

    def toggle(self):
        shown = self.d.state()["stats_shown"]
        return self.step("key f3", lambda s: s["stats_shown"] != shown)

    def cycle(self):
        return [self.toggle(), self.toggle()]

    def burst_actions(self):
        shown = self.d.state()["stats_shown"]  # 20 presses: back where it started
        return ["key f3"] * BURST, lambda s: s["stats_shown"] == shown


class UpdateTip(Batch):
    """The update button's tip shows on hover (spec §2.10). It sits at the foot of the drawer's rail."""
    key, title, limit = "tip", "Update tip (hover)", 1.0

    def prepare(self):
        self.run.open_drawer()
        s = self.d.state()
        width, height = s["bounds"][2], s["bounds"][3] - self.run.title_bar
        rail = 64.0  # compact density (theme.rs); the button is centred 11 px right of the rail's middle
        left = (self.run.setup_value("", "drawer-side") or '"right"').strip('"') == "left"
        x = rail / 2 + 11 if left else width - rail / 2 + 11
        self.button = (x, height - 21.5)          # 22 px button, 10.5 px from the bottom
        self.away = (width / 2, height / 2)
        if WIN:
            # Windows' drawer is its own window: a move into the main window never tells it the
            # pointer left, so "away" is the rail's middle, still in the drawer's window.
            self.away = (x, height / 2)
        return None

    def move(self, p, tip_open):
        """Moves the pointer and waits for the tip to open or close (`update_tip_open`); it closes
        300 ms after the pointer leaves (CLOSE_AFTER in update_button.rs). On Windows `mouse` is the
        main window's pointer, which a move over the drawer's own window doesn't change."""
        return self.step("move {:g} {:g}".format(*p), lambda s: (WIN or (abs(s["mouse"][0] - p[0]) < 1 and abs(s["mouse"][1] - p[1]) < 1))
                         and s.get("update_tip_open") == tip_open)

    def cycle(self):
        self.run.open_drawer()   # closed for the before window
        return [self.move(self.button, True), self.move(self.away, False)]

    def finish(self):
        self.d.send("move {:g} {:g}".format(*self.away))
        self.run.close_drawer()

    def burst_actions(self):
        moves = [self.button, self.away] * (BURST // 2)
        last = moves[-1]
        return ["move {:g} {:g}".format(*p) for p in moves], lambda s: (WIN or abs(s["mouse"][0] - last[0]) < 1) and s.get("update_tip_open") is False


class Drawer(Batch):
    key, title, limit = "drawer", "Drawer open/close, next tab", 1.0

    def prepare(self):
        self.run.home_cursor()  # → on the tab's title, where → switches tabs
        return None

    def cycle(self):
        opened = self.step("key tab", lambda s: s["drawer_open"])
        tab = self.d.state()["drawer_tab"]
        moved = self.step("key right", lambda s: s["drawer_tab"] != tab)
        closed = self.step("key escape", lambda s: not s["drawer_open"])
        return [opened, moved, closed]

    def burst_actions(self):
        tab = self.d.state()["drawer_tab"]
        actions = (["key tab", "key right", "key escape"] * BURST)[:BURST]
        rights = actions.count("key right")
        want = TABS[(TABS.index(tab) + rights) % len(TABS)] if tab in TABS else None
        open_at_end = actions[-1] != "key escape"
        return actions, lambda s: s["drawer_open"] == open_at_end and (want is None or s["drawer_tab"] == want)

    def finish(self):
        self.run.close_drawer()


class Fullscreen(Batch):
    # 2 s on macOS: the slide. Windows has no slide (#214: settled within 11 ms), so 1 s (#227).
    key, title, limit = "fullscreen", "Fullscreen ↔ Windowed", 1.0 if WIN else 2.0

    def prepare(self):
        self.run.front()
        return None

    def cycle(self):
        return [self.step("key f11", settled(True)), self.step("key f11", settled(False))]

    def burst_actions(self):
        self.run.front()
        return ["key f11"] * BURST, settled(False)   # an even number: ends Windowed (#203)


class Picker(Batch):
    """A drawer selector (Output, Video format, Input), stepped with ←/→ on its row (nav.rs).

    ←/→ choose the next entry at once, so reaching one `steps` entries away passes the ones
    between: each press waits for its own picture (each is a change in its own right, judged by the
    same limit), and only the last one waits the 2 s more."""
    tab, row = "Source", 1
    there_key, back_key, steps = "key right", "key left", 1

    def to_row(self):
        self.run.go_to_row(self.tab, self.row)

    def there(self, s):
        raise NotImplementedError

    def back(self, s):
        raise NotImplementedError

    def moved(self, before):
        """An entry between: something else on screen, live."""
        status = before.get("status")
        return lambda s: s.get("status") != status and showing()(s)

    def walk(self, key, final):
        times = []
        for i in range(self.steps):
            if i == self.steps - 1:
                times.append(self.step(key, final))
            else:
                times.append(self.step(key, self.moved(self.d.state()), pause=0.0))
        return times

    def cycle(self):
        if not self.d.state()["drawer_open"]:   # closed for the before window
            self.to_row()
        return self.walk(self.there_key, self.there) + self.walk(self.back_key, self.back)

    def burst_actions(self):
        self.to_row()
        # Alternating ←/→ one step at a time: 20 actions end where they started.
        return [self.there_key, self.back_key] * (BURST // 2), self.back

    def finish(self):
        self.run.close_drawer()


class Monitor(Picker):
    """Windows only (#197): Display › Monitor, the primary (3440×1440) ↔ the next (2560×1440).
    Monitors are chips, primary first; → picks the next. Settled when `state.monitor` is the other
    one and the window is on it (its bounds moved), with the picture live."""
    key, title, limit = "monitor", "Monitor, 3440×1440 ↔ 2560×1440", 1.0
    tab, row = "Display", 2   # the tab's title, Window, Monitor (found on the PC, #227)

    def prepare(self):
        if not WIN:
            return "Windows only"
        if len(cardwin.monitors()) < 2:
            return "only one monitor"
        self.to_row()
        s = self.d.state()
        self.start, self.start_bounds = s["monitor"], s["bounds"]
        if "monitor" not in self.run.found:
            self.d.send(self.there_key)
            moved = self.d.until(self.there, 5)
            self.run.found["monitor"] = moved is not None
            self.run.log("  monitor: {} -> {} ({})".format(self.start, self.d.last["monitor"], "moved" if moved is not None else "NOT moved"))
            self.d.send(self.back_key)
            self.d.until(self.back, 5)
        if not self.run.found["monitor"]:
            return "→ on Display › Monitor didn't move the window to another monitor"
        if not self.back(self.d.state()):
            raise CardStop("couldn't move the window back to its monitor")
        return None

    def there(self, s):
        return s["monitor"] != self.start and s["bounds"][:2] != self.start_bounds[:2] and showing()(s)

    def back(self, s):
        return s["monitor"] == self.start and showing()(s)


class AudioOutput(Picker):
    key, title, limit = "audio", "Audio output, default ↔ second wired output", 1.0
    tab, row = "Audio", 2   # the tab's title, Input, Output (Microphone allowed: the card sets sound on)

    def prepare(self):
        name = self.run.adapter
        if not name:
            return "no second wired output ({}) found".format("the monitor's DisplayPort audio" if WIN else "a USB audio adapter")
        # macOS's `state.audio_output` is the device's name; Windows' is its endpoint ID (#214).
        self.name = (self.run.adapter_id or name).lower()
        self.to_row()
        if self.d.state()["audio_output"] is not None:
            return "Audio › Output isn't the default at the start"
        if "audio" in self.run.found:
            self.steps = self.run.found["audio"]
            return None if self.steps else "{} isn't in Audio › Output".format(name)
        self.steps = None
        for n in range(1, 9):   # step through the outputs until the adapter is chosen
            output = self.d.state()["audio_output"]
            self.d.send("key right")
            self.d.until(lambda s: s["audio_output"] != output, 2)
            if self.there(self.d.last):
                self.steps = n
                break
            if self.d.last["audio_output"] == output:
                break   # the end of the list
        for _ in range(10):   # back to the default
            if self.d.state()["audio_output"] is None:
                break
            self.d.send("key left")
            time.sleep(0.5)
        self.run.found["audio"] = self.steps
        if self.steps is None:
            return "{} isn't in Audio › Output".format(name)
        self.run.log("  audio: {} is {} step(s) right of the default".format(name, self.steps))
        return None

    def there(self, s):
        return self.name in (s["audio_output"] or "").lower() and s["screen"] == "Picture"

    def moved(self, before):
        output = before.get("audio_output")
        return lambda s: s["audio_output"] != output and s["screen"] == "Picture"

    def back(self, s):
        return s["audio_output"] is None and s["screen"] == "Picture"


class VideoFormat(Picker):
    key, title, limit = "format", "Video format 1080p50 ↔ 720p60", 3.0
    tab, row = "Source", 2   # the tab's title, Input, Video format (Camera allowed)
    start, other = "1920×1080@50", "1280×720@60"

    def prepare(self):
        self.to_row()
        if not showing(self.start)(self.d.state()):
            return "the card isn't showing {} at the start".format(self.start)
        if self.run.format_steps is None:
            self.run.format_steps = self.run.find_steps(self.there_key, self.there, self.back_key, self.back) or 0
        self.steps = self.run.format_steps
        if not self.steps:
            return "{} isn't reachable with → from {}".format(self.other, self.start)
        return None

    def there(self, s):
        return showing(self.other, self.run.card)(s)

    def back(self, s):
        return showing(self.start, self.run.card)(s)


class Source(Picker):
    key, title, limit = "source", "Source, the card ↔ " + ("a webcam" if WIN else "the FaceTime camera"), 3.0
    tab, row = "Source", 1   # the tab's title, Input
    other = "FaceTime"

    def prepare(self):
        if WIN:
            # Only try the Input list when Windows has another camera: stepping off the card onto
            # "None" stops the picture (#214: this PC has no webcam).
            if not self.run.camera:
                return "no second camera (a USB webcam) found"
            Source.other = self.run.camera
        self.to_row()
        if "source" not in self.run.found:
            self.run.found["source"] = None
            for keys in (("key right", "key left"), ("key left", "key right")):
                if self.run.find_steps(keys[0], self.there, keys[1], self.back, most=1):
                    self.run.found["source"] = keys
                    break
        if self.run.found["source"]:
            self.there_key, self.back_key = self.run.found["source"]
            return None
        return "the {} camera isn't next to the card in Source › Input".format(self.other)

    def there(self, s):
        return showing(name=self.other)(s)

    def back(self, s):
        # Back on the card, at its default format: the Input list picks a card's default (spec §2.4).
        return showing(name=self.run.card)(s)

    def finish(self):
        self.run.restore_source()
        self.run.restore_format()
        self.run.close_drawer()


BATCHES = [Overlay, UpdateTip, Drawer, Fullscreen] + ([Monitor] if WIN else []) + [AudioOutput, VideoFormat, Source]


# --- the run

class Run:
    def __init__(self, args):
        self.args = args
        self.plan = QUICK if args.quick else FULL
        self.app = os.path.abspath(args.app)
        self.folder = os.path.abspath(os.path.expanduser(args.out))
        os.makedirs(self.folder, exist_ok=True)
        self.log = Log(os.path.join(self.folder, "run.log"))
        self.main = None
        self.drivers = []
        self.sampler = None
        self.phases = []          # [name, start, end]
        self.phase_name = ""
        self.states = []          # state every 5 s, with its phase
        self.prev = {}            # pid → the last kept state, for the on-screen frame rate
        self.results = {}         # what each step found, for card.md and batches.json
        self.card = "USB2 Video"
        self.title_bar = 32.0
        self.format_steps = None   # → presses from 1080p50 to 720p60 in Video format
        self.found = {}            # what the drawer's lists look like, found once
        self.adapter = None
        self.adapter_id = None     # Windows: the second output's endpoint ID, as `state.audio_output` gives it
        self.camera = None         # Windows: a second camera for the Source batch
        self.admin = None          # Windows: the elevated helper for `powercfg /requests`
        self.display = None        # Windows: the display's on/off changes, as Windows reports them
        self.consent = None        # Windows: the privacy switches as they were, put back at the end
        self.started = time.time()

    # -- bookkeeping

    def phase(self, name):
        t = time.time()
        if self.phases and self.phases[-1][2] is None:
            self.phases[-1][2] = t
        if name:
            self.phases.append([name, t, None])
            self.log("phase:", name)
        self.phase_name = name

    def keep(self, driver, s):
        """One row of states.csv (every 5 s): what judges GPU, xReveal's share and frames."""
        t = time.time()
        share = s.get("share_ms") or [None, None]
        row = {"t": t, "who": driver.name, "phase": self.phase_name, "screen": s["screen"],
               "fullscreen": s["fullscreen"], "status": s.get("status"), "fps": s.get("fps"),
               "dropped": s.get("dropped"), "gpu_pct": s.get("gpu_pct"),
               "share_p50": share[0], "share_p99": share[1], "rate": source_rate(s), "on_screen": None}
        if WIN:   # GDI and USER objects, which the sampler doesn't read (#192, #227 row 6)
            row["gdi"], row["user"] = driver.handle.gui_resources()
        before = self.prev.get(driver.pid)
        if before and row["fps"] is not None and row["dropped"] is not None and before["dropped"] is not None:
            dropped = max(0, row["dropped"] - before["dropped"])
            row["on_screen"] = row["fps"] - dropped / max(0.001, t - before["t"])
        self.prev[driver.pid] = row
        self.states.append(row)

    def during(self, name):
        """The states.csv rows of the main session kept during phase `name`."""
        return [r for r in self.states if r["phase"] == name and r["who"] == "main"]

    def phase_at(self, t):
        for n, a, b in self.phases:
            if a <= t <= (b or time.time()):
                return n
        return None

    def span(self, name):
        for n, a, b in self.phases:
            if n == name:
                return a, b or time.time()
        return None

    # -- xReveal

    def front(self):
        """macOS ignores Fullscreen for an app in the background (#200). Windows doesn't (#214)."""
        if WIN:
            return
        subprocess.call(["open", self.app])
        time.sleep(2)

    def setup_value(self, table, key):
        data = read_bytes(SETUP)
        return get_toml(data.decode("utf-8", "replace"), table, key) if data else None

    def open_drawer(self):
        if not self.main.state()["drawer_open"]:
            self.main.send("key tab")
            self.main.until(lambda s: s["drawer_open"], 2)
            time.sleep(0.5)  # the slide (320 ms)

    def close_drawer(self):
        if self.main.state()["drawer_open"]:
            self.main.send("key escape")
            self.main.until(lambda s: not s["drawer_open"], 2)
            time.sleep(0.3)

    def home_cursor(self):
        """The drawer's ↑/↓ cursor onto the tab's title (it stays where it was between opens)."""
        self.open_drawer()
        for _ in range(15):
            self.main.send("key up")
        self.close_drawer()

    def go_to_row(self, tab, row):
        """Opens the drawer on `tab` with the cursor on its `row`-th setting (0: the tab's title)."""
        d = self.main
        self.open_drawer()
        for _ in range(15):
            d.send("key up")
        for _ in range(len(TABS)):
            current = d.state()["drawer_tab"]
            if current == tab:
                break
            d.send("key right")   # on the title, → switches tabs; the cursor stays on the title
            d.until(lambda s: s["drawer_tab"] != current, 2)
        if d.state()["drawer_tab"] != tab:
            raise CardStop("couldn't reach the drawer's {} tab".format(tab))
        for _ in range(row):
            d.send("key down")

    def find_steps(self, there_key, there, back_key, back, most=12):
        """How many presses of `there_key` from `back` reach `there` (one at a time, each settled);
        then back again. None when it isn't reached within `most`."""
        d = self.main
        steps = None
        for n in range(1, most + 1):
            before = d.state().get("status")
            d.send(there_key)
            d.until(lambda s: s.get("status") != before and showing()(s), 8)
            self.log("  step {}: {}".format(n, d.last.get("status")))
            if there(d.last):
                steps = n
                break
        for _ in range(n):
            if back(d.state()):
                break
            before = d.last.get("status")
            d.send(back_key)
            d.until(lambda s: s.get("status") != before and showing()(s), 8)
        if not back(d.state()):
            raise CardStop("couldn't step back: {}".format(d.last.get("status")))
        return steps

    def restore_source(self):
        """The card back in Source › Input, after the Source batch or its burst."""
        d = self.main
        if showing(name=self.card)(d.state()):
            return
        self.go_to_row("Source", 1)
        back = (self.found.get("source") or ("key right", "key left"))[1]
        for _ in range(3):
            s = d.state()
            if showing(name=self.card)(s):
                return
            # From the camera, back; from "None" (the first entry), →.
            d.send(back if Source.other in (s.get("status") or "") else "key right")
            d.until(showing(name=self.card), 8)

    def restore_format(self):
        """The card back at 1080p50 (choosing the card in Source › Input picks its default, 720p60),
        one press at a time: each waits for its picture."""
        d = self.main
        if showing(VideoFormat.start, self.card)(d.state()) or not self.format_steps:
            return
        self.go_to_row("Source", 2)
        for _ in range(self.format_steps + 2):
            s = d.state()
            if showing(VideoFormat.start, self.card)(s):
                return
            m = FORMAT.search(s.get("status") or "")
            # The list runs from the biggest and fastest down (source.rs): 720p is after 1080p50.
            key = "key left" if m and (int(m.group(2)) < 1080 or float(m.group(3)) < 50) else "key right"
            d.send(key)
            d.until(lambda x: x.get("status") != s.get("status") and showing()(x), 8)
        if not showing(VideoFormat.start, self.card)(d.state()):
            self.log("  couldn't set 1080p50 back:", d.last.get("status"))

    # -- the steps, in the card's order

    def run(self):
        me = "card" if WIN else "card-macos"
        self.log("{}: {}{} run, folder {}".format(me, "Windows " if WIN else "", "quick" if self.args.quick else "full", self.folder))
        if xreveal_pids():
            sys.exit("{}: quit xReveal first (it rewrites setup.toml).".format(me))
        self.facts()
        self.adapter = self.find_adapter()
        if WIN:
            self.camera = cardwin.second_camera(self.card)
            self.log("second camera:", self.camera or "none")
        backup = read_bytes(SETUP)
        panic_before = os.path.exists(PANIC)
        if backup is not None:
            write_bytes(os.path.join(self.folder, "setup.toml.backup"), backup)
        try:
            if WIN:
                self.consent = cardwin.consent_values()
                self.log("privacy switches at the start:", json.dumps(self.consent))
                self.display = cardwin.DisplayWatch()
                self.display.start()
                self.admin = cardwin.AdminHelper(os.path.join(self.folder, "admin"))
                self.log("admin: asking for a UAC prompt (for powercfg /requests); approve it on screen")
                self.log("admin:", "ready" if self.admin.start() else "NOT available: " + self.admin.error)
            self.set_card_setup(backup)
            try:
                self.main_session()
            except (CardStop, NoAnswer) as e:
                self.log("main session stopped:", e)
                self.results.setdefault("stopped", str(e))
            finally:
                self.end_main()
            self.launch_quit()
            self.crash_capture()
            self.last_clean_launch()
        except KeyboardInterrupt:
            self.log("interrupted (Ctrl+C)")
            self.results.setdefault("stopped", "interrupted")
        finally:
            for d in self.drivers:
                try:
                    d.close()
                except OSError:
                    pass
            if self.sampler and self.sampler.poll() is None:
                self.stop_sampler()
            if WIN:
                if self.consent:
                    cardwin.set_consent_values(self.consent)
                    now = cardwin.consent_values()
                    self.results["consent_restored"] = now == self.consent
                    self.log("privacy switches put back:", json.dumps(now), "(same as the start)" if now == self.consent else "(DIFFERENT)")
                if self.admin:
                    self.admin.stop()
                if self.display:
                    self.display.stop()
            if not xreveal_pids() and os.path.exists(MARKER):
                os.remove(MARKER)   # left by an xReveal the runner had to stop
            if not panic_before and os.path.exists(PANIC):
                os.rename(PANIC, os.path.join(self.folder, "last-panic.txt"))   # the crash test's, kept here
            if backup is None:
                if os.path.exists(SETUP):
                    os.remove(SETUP)
            else:
                write_bytes(SETUP, backup)
            restored = read_bytes(SETUP) == backup
            self.log("setup.toml put back:", "byte-identical" if restored else "DIFFERENT")
            self.results["setup_restored"] = restored
        self.write_results()

    def stop_sampler(self):
        """Stops the sampler, which writes its summary as it ends: SIGTERM on macOS; on Windows its
        stop file (`-StopFile`), and if it doesn't end, a kill and `-Analyze` on the folder."""
        if not WIN:
            self.sampler.send_signal(signal.SIGTERM)
            self.sampler.wait(60)
            return
        open(self.sampler_stop, "w").close()
        try:
            self.sampler.wait(90)
        except subprocess.TimeoutExpired:
            self.log("sampler didn't stop: killing it and analysing its folder")
            subprocess.run(["taskkill", "/PID", str(self.sampler.pid), "/T", "/F"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            subprocess.run(["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", os.path.join(HERE, "sample-windows.ps1"),
                            "-Analyze", self.folder], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def facts(self):
        if WIN:
            self.results["facts"] = cardwin.facts(self.app, REPO)
            self.log("facts:", json.dumps(self.results["facts"]))
            return

        def out(cmd):
            r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, universal_newlines=True)
            return r.stdout.strip()
        plist = os.path.join(self.app, "Contents", "Info.plist")
        self.results["facts"] = {
            "macos": "{} ({})".format(out(["sw_vers", "-productVersion"]), out(["sw_vers", "-buildVersion"])),
            "model": out(["sysctl", "-n", "hw.model"]),
            "chip": out(["sysctl", "-n", "machdep.cpu.brand_string"]),
            "version": out(["/usr/libexec/PlistBuddy", "-c", "Print :CFBundleShortVersionString", plist]),
            "commit": out(["git", "-C", REPO, "rev-parse", "--short", "HEAD"]),
            "built": time.strftime("%Y-%m-%d %H:%M", time.localtime(os.path.getmtime(os.path.join(self.app, "Contents", "MacOS", "xreveal")))),
            "power": out(["pmset", "-g", "batt"]).split("\n")[0].replace("Now drawing from ", "").strip("'"),
        }
        r = subprocess.run(["codesign", "-dvv", self.app], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, universal_newlines=True)
        self.results["facts"]["signed"] = next((line.split("=", 1)[1] for line in r.stdout.splitlines() if line.startswith("Authority=")), "not signed")
        self.log("facts:", json.dumps(self.results["facts"]))

    def find_adapter(self):
        """A second wired output: not built-in, not Bluetooth, AirPlay or virtual, not the card's own.
        On Windows, a monitor's DisplayPort/HDMI audio (#214), or the output `--audio-output` names,
        from the active render endpoints in the registry (their IDs are what `state` reports)."""
        if WIN:
            found = cardwin.second_output(self.args.audio_output, CARD_AUDIO)
            self.log("outputs:", "; ".join("{} ({})".format(n, i) for n, i in cardwin.outputs()))
            if not found:
                self.log("second wired output: none")
                return None
            self.adapter, self.adapter_id = found
            self.log("second wired output:", self.adapter, self.adapter_id)
            return self.adapter
        if self.args.audio_output:
            return self.args.audio_output
        r = subprocess.run(["system_profiler", "SPAudioDataType", "-json"], stdout=subprocess.PIPE, universal_newlines=True)
        try:
            devices = json.loads(r.stdout)["SPAudioDataType"][0]["_items"]
        except (ValueError, KeyError, IndexError):
            devices = []
        for dev in devices:
            transport = dev.get("coreaudio_device_transport", "")
            if not dev.get("coreaudio_device_output"):
                continue
            if not any(t in transport for t in ("usb", "thunderbolt", "pci", "firewire", "hdmi", "displayport")):
                continue
            if dev.get("_name") in CARD_AUDIO or dev.get("coreaudio_device_manufacturer") in CARD_AUDIO:
                continue
            self.log("second wired output:", dev.get("_name"), transport)
            return dev.get("_name")
        self.log("second wired output: none (outputs: {})".format(", ".join(d.get("_name", "?") for d in devices if d.get("coreaudio_device_output"))))
        return None

    def set_card_setup(self, backup):
        text = backup.decode("utf-8") if backup else "version = 1\n"
        for table, key, value in CARD_VALUES:
            text = set_toml(text, table, key, value)
        os.makedirs(SETTINGS, exist_ok=True)
        write_bytes(SETUP, text.encode("utf-8"))
        self.log("setup.toml: the card's values set ({})".format(", ".join("{}{} = {}".format(t + "." if t else "", k, v) for t, k, v in CARD_VALUES)))

    def main_session(self):
        """Steps 1 to 7 in one xReveal, sampled the whole time."""
        d = self.main = Driver(self, "main")
        self.drivers.append(d)
        d.ready()
        if WIN:
            self.sampler_stop = os.path.join(self.folder, "sampler.stop")
            self.sampler = subprocess.Popen(
                ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", os.path.join(HERE, "sample-windows.ps1"),
                 "-ProcessId", str(d.pid), "-Out", self.folder, "-IntervalSeconds", "5", "-StopFile", self.sampler_stop],
                stdin=subprocess.DEVNULL, stdout=open(os.path.join(self.folder, "sampler.log"), "w"), stderr=subprocess.STDOUT)
        else:
            self.sampler = subprocess.Popen(
                ["/usr/bin/python3", "-I", os.path.join(HERE, "sample-macos.py"), "--pid", str(d.pid), "--out", self.folder, "--interval", "5"],
                stdout=open(os.path.join(self.folder, "sampler.log"), "w"), stderr=subprocess.STDOUT)
        self.front()
        if d.until(showing(), 20) is None:
            raise CardStop("no picture 20 s after launch: {} / {}".format(d.last["screen"], d.last["status"]))
        s = d.state()
        self.card = s["status"].split(" · ")[0].strip() or self.card   # "USB2 Video · 1920x1080 @ 50 · 420v"
        # Pointer positions are in the window's content. macOS's bounds include the title bar;
        # Windows' are the client area already (#214).
        self.title_bar = 32.0 if not s["fullscreen"] and not WIN else 0.0
        self.results["start"] = {k: s.get(k) for k in ("status", "window_mode", "fullscreen", "bounds", "stats_shown", "last_run", "audio_output")}
        self.log("picture:", json.dumps(self.results["start"]))
        if s["fullscreen"]:
            d.send("key f11")
            d.until(settled(False), 5)
        p = self.plan

        self.phase("warm-up")
        d.idle(p["warm_up"] * 60)
        self.phase("soak")
        d.idle(p["soak"] * 60 / 2)
        self.results["assertions"] = self.display_assertion(d.pid)
        d.idle(p["soak"] * 60 / 2)
        self.phase("")

        self.front()
        d.send("key f11")
        took = d.until(settled(True), 10)
        self.log("Fullscreen:", "settled in %.2f s" % took if took is not None else "not reached")
        self.phase("fullscreen-settle")
        d.idle(p["fs_settle"] * 60)
        self.phase("fullscreen")
        d.idle(p["fs_measure"] * 60)
        self.phase("")
        d.send("key f11")
        d.until(settled(False), 10)

        self.paced_batches()
        self.rapid_bursts()
        self.results["display_off"] = self.display_off_events(self.started, time.time())
        self.sleep_wake()
        if WIN:
            self.privacy_flips()
        self.unplug_replug()

    def paced_batches(self):
        p = self.plan
        self.results["batches"] = []
        for kind in BATCHES:
            batch = kind(self)
            out = {"key": batch.key, "title": batch.title, "limit_s": batch.limit}
            self.results["batches"].append(out)
            self.log("batch:", batch.title)
            reason = batch.prepare()
            if reason:
                out["not_run"] = reason
                self.log("  not run:", reason)
                batch.finish()
                continue
            try:
                self.phase("batch:{}:warm-up".format(batch.key))
                for _ in range(p["warm_cycles"]):
                    batch.cycle()
                self.close_drawer()   # the before and after windows are alike: drawer closed
                self.phase("batch:{}:before".format(batch.key))
                self.main.idle(p["window_s"])
                self.phase("batch:{}:cycles".format(batch.key))
                out["recoveries"] = []
                for _ in range(p["cycles"]):
                    out["recoveries"].append(batch.cycle())
                self.phase("")
                batch.finish()
                self.phase("batch:{}:after".format(batch.key))
                self.main.idle(p["window_s"])
                self.phase("")
            except NoAnswer as e:
                self.phase("")
                out["crashed"] = str(e)
                raise CardStop("xReveal stopped answering in the {} batch".format(batch.key))

    def rapid_bursts(self):
        self.results["bursts"] = []
        self.phase("bursts")
        for kind in BATCHES:
            batch = kind(self)
            out = {"key": batch.key, "title": batch.title}
            self.results["bursts"].append(out)
            reason = batch.prepare()
            if reason:
                out["not_run"] = reason
                batch.finish()
                continue
            try:
                actions, check = batch.burst_actions()
                for command in actions:
                    t = time.time()
                    self.main.send(command)
                    time.sleep(max(0.0, BURST_GAP - (time.time() - t)))
                took = self.main.until(check, 15)
                out["ended_right"] = took is not None
                out["settled_s"] = took
                out["state"] = {k: self.main.last.get(k) for k in ("screen", "status", "fullscreen", "drawer_open", "drawer_tab", "stats_shown", "audio_output", "mouse")}
                self.log("  burst {}: {}".format(batch.key, "ended in the state asked for, %.2f s after" % took if took is not None else "NOT in the state asked for: " + json.dumps(out["state"])))
                time.sleep(PAUSE)
                batch.finish()
            except NoAnswer as e:
                out["crashed"] = str(e)
                self.phase("")
                raise CardStop("xReveal stopped answering in the {} burst".format(batch.key))
        self.phase("")

    def display_assertion(self, pid):
        """xReveal holds PreventUserIdleDisplaySleep while the picture shows (#215). On Windows:
        listed under DISPLAY in `powercfg /requests` (ES_DISPLAY_REQUIRED), through the elevated helper."""
        if WIN:
            if not self.admin or not self.admin.ready:
                self.log("powercfg /requests: not run (no admin)")
                return {"held": None, "lines": [], "not_run": "no admin for powercfg /requests"}
            sections = self.admin.requests("soak")
            lines = sections.get("DISPLAY", [])
            held = any("xreveal.exe" in line.lower() for line in lines)
            self.log("powercfg /requests DISPLAY:", lines or "none")
            return {"held": held, "lines": lines}
        r = subprocess.run(["pmset", "-g", "assertions"], stdout=subprocess.PIPE, universal_newlines=True)
        lines = [line.strip() for line in r.stdout.splitlines() if "pid {}(".format(pid) in line]
        held = any("PreventUserIdleDisplaySleep" in line for line in lines)
        self.log("assertions of pid {}: {}".format(pid, lines or "none"))
        return {"held": held, "lines": lines}

    def display_off_events(self, start, end):
        """'Display is turned off' in `pmset -g log` between `start` and `end`. On Windows, the
        display turning off as Windows reports it (GUID_CONSOLE_DISPLAY_STATE)."""
        if WIN:
            if not self.display.ok:
                self.log("display on/off: not watched ({})".format(self.display.error))
                return None
            found = [time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(t)) for t, on in self.display.changes() if not on and start <= t <= end]
            self.log("display turned off during steps 1-5:", found or "never")
            return found
        r = subprocess.run(["pmset", "-g", "log"], stdout=subprocess.PIPE, universal_newlines=True, errors="replace")
        found = []
        for line in r.stdout.splitlines():
            if "Display is turned off" not in line:
                continue
            try:
                t = datetime.strptime(line[:25], "%Y-%m-%d %H:%M:%S %z").timestamp()
            except ValueError:
                continue
            if start <= t <= end:
                found.append(line[:19])
        self.log("display turned off during steps 1-5:", found or "never")
        return found

    def sleep_wake(self):
        n = self.plan["sleeps"]
        out = self.results["sleep"] = {"cycles": []}
        if self.args.no_sleep:
            out["not_run"] = "skipped (--no-sleep)"
            return
        if WIN:
            return self.sleep_wake_windows(n, out)
        ok = subprocess.run(["sudo", "-n", "-l", "/usr/bin/pmset", "sleepnow"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
        ok = ok and subprocess.run(["sudo", "-n", "-l", "/usr/bin/pmset", "schedule", "wake", "01/01/30 00:00:00"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
        if not ok:
            out["not_run"] = "no sudoers entry for pmset sleepnow / schedule wake"
            self.log("sleep/wake: not run (no sudoers entry)")
            return
        d = self.main
        self.phase("sleep-wake")
        for i in range(n):
            wake = time.time() + 60
            subprocess.run(["sudo", "-n", "/usr/bin/pmset", "schedule", "wake", time.strftime("%m/%d/%y %H:%M:%S", time.localtime(wake))])
            self.log("sleep {}/{}: sleeping, wake at {}".format(i + 1, n, time.strftime("%H:%M:%S", time.localtime(wake))))
            slept = time.time()
            subprocess.run(["sudo", "-n", "/usr/bin/pmset", "sleepnow"])
            while time.time() < wake + 1:
                time.sleep(1)
            # A scheduled wake can leave the display off: declare the user active, as a touch would.
            subprocess.run(["caffeinate", "-u", "-t", "2"])
            on = self.display_on_after(slept) or time.time()
            back = d.until(showing(name=self.card), 60)
            took = None if back is None else max(0.0, time.time() - on)
            out["cycles"].append(took)
            self.log("  picture back {}".format("%.1f s after the screen came on" % took if took is not None else "NOT within 60 s"))
            d.idle(10)
        self.phase("")

    def sleep_wake_windows(self, n, out):
        """S3 sleep (#214: no Modern Standby here) with a resume timer 60 s on, no admin: a waitable
        timer, then SetSuspendState. A timer wake leaves the display off, so the runner then moves the
        mouse by 0 (user input, as a touch would be). Timed from the display coming on."""
        d = self.main
        self.phase("sleep-wake")
        for i in range(n):
            self.log("sleep {}/{}: sleeping, wake in 60 s".format(i + 1, n))
            slept = time.time()
            woke = cardwin.sleep_for(60)
            self.log("  awake {:.1f} s after the sleep call{}".format(woke - slept, "" if woke - slept >= 50 else " (woken early: by a person?)"))
            cardwin.wake_display()
            on = self.display.on_after(slept, 10) or time.time()
            try:
                back = d.until(showing(name=self.card), 60)
            except NoAnswer:
                out["crashed"] = "xReveal stopped answering after wake {}".format(i + 1)
                self.log("  " + out["crashed"])
                raise CardStop(out["crashed"])
            took = None if back is None else max(0.0, time.time() - on)
            out["cycles"].append(took)
            self.log("  picture back {}".format("%.1f s after the screen came on" % took if took is not None else "NOT within 60 s"))
            d.idle(10)
        self.phase("")

    def privacy_flips(self):
        """Windows only (#197, #227 step 7): Camera, then Microphone, through HKCU's
        `ConsentStore\\<capability>\\NonPackaged` (#214: it acts live). Camera off must show the
        Blocked screen within 1 s and the picture back within 3 s of switching it on; Microphone off
        leaves the picture up (spec §2.7), and `state` can't show the sound itself."""
        n = self.plan["flips"]
        out = self.results["privacy"] = {"camera": [], "microphone": []}
        d = self.main
        self.phase("privacy")
        try:
            for i in range(n):
                t0 = time.time()
                cardwin.set_consent("webcam", "Deny")
                blocked = d.until(lambda s: s["screen"] == "Blocked", BLOCKED_LIMIT + 5, since=t0)
                time.sleep(PAUSE)
                t1 = time.time()
                cardwin.set_consent("webcam", "Allow")
                back = d.until(showing(name=self.card), UNBLOCKED_LIMIT + 10, since=t1)
                out["camera"].append([blocked, back])
                self.log("  camera {}/{}: Blocked {}, picture back {}".format(i + 1, n, f1(blocked, " s", 2), f1(back, " s", 2)))
                time.sleep(PAUSE)
            for i in range(n):
                cardwin.set_consent("microphone", "Deny")
                end, stayed = time.time() + PAUSE, True
                while time.time() < end:
                    stayed = stayed and showing(name=self.card)(d.state())
                    time.sleep(0.2)
                cardwin.set_consent("microphone", "Allow")
                time.sleep(PAUSE)
                stayed = stayed and showing(name=self.card)(d.state())
                out["microphone"].append(stayed)
                self.log("  microphone {}/{}: the picture {}".format(i + 1, n, "stayed" if stayed else "DIDN'T stay"))
        except NoAnswer as e:
            out["crashed"] = str(e)
            raise CardStop("xReveal stopped answering in the privacy flips")
        finally:
            cardwin.set_consent("webcam", "Allow")
            cardwin.set_consent("microphone", "Allow")
            self.phase("")

    def display_on_after(self, t0):
        r = subprocess.run(["pmset", "-g", "log"], stdout=subprocess.PIPE, universal_newlines=True, errors="replace")
        for line in r.stdout.splitlines():
            if "Display is turned on" in line:
                try:
                    t = datetime.strptime(line[:25], "%Y-%m-%d %H:%M:%S %z").timestamp()
                except ValueError:
                    continue
                if t >= t0:
                    return t
        return None

    def unplug_replug(self):
        n = self.plan["unplugs"]
        out = self.results["unplug"] = {"cycles": []}
        if self.args.no_manual:
            out["not_run"] = "skipped (--no-manual)"
            return
        d = self.main
        self.phase("unplug")
        # Run unattended (no terminal): each step is said out loud.
        spoken = not (cardwin.has_terminal() if WIN else sys.stdin.isatty())
        if spoken:
            self.log("unplug/replug: no terminal, so each step is spoken; the runner watches the card itself")
        for i in range(n):
            if spoken:
                say("Unplug the capture card. {} of {}.".format(i + 1, n))
                self.log(">>> Unplug {} ({} of {}).".format(self.card, i + 1, n))
                gone = d.until(lambda s: s["screen"].startswith("Unplugged"), UNPLUG_WAIT)
                if gone is None:
                    out["not_run"] = "nobody unplugged the card within {} min".format(UNPLUG_WAIT // 60)
                    self.log("  " + out["not_run"])
                    break
                self.log("  unplugged: Card-unplugged screen")
                time.sleep(3)
                say("Plug it back in.")
                self.log(">>> Plug it back in.")
                back_at = wait_for_usb(self.card, UNPLUG_WAIT)   # when the card is on USB again
                if back_at is None:
                    out["not_run"] = "the card wasn't plugged back within {} min".format(UNPLUG_WAIT // 60)
                    self.log("  " + out["not_run"])
                    break
            else:
                input("\n>>> Unplug {} ({} of {}) and press Enter. ".format(self.card, i + 1, n))
                gone = d.until(lambda s: s["screen"].startswith("Unplugged"), 10)
                self.log("  unplugged: {}".format("Card-unplugged screen" if gone is not None else "no Card-unplugged screen: " + d.last["screen"]))
                input(">>> Plug it back in, then press Enter right away. ")
                back_at = time.time()
            back = d.until(showing(name=self.card), 30, since=back_at)
            out["cycles"].append(back)
            self.log("  picture back {}".format("%.1f s after the card was back" % back if back is not None else "NOT within 30 s"))
            d.idle(10)
        self.phase("")

    def end_main(self):
        d = self.main
        if d is None:
            return
        if alive(d.pid):
            if d.last and d.last.get("fullscreen"):
                try:
                    d.send("key f11")
                    d.until(settled(False), 5)
                except NoAnswer:
                    pass
            took = d.quit()
            self.log("main: quit", "in %.1f s" % took if took is not None else "FAILED")
        self.results["main_marker_left"] = os.path.exists(MARKER)
        if self.sampler and WIN:
            time.sleep(6)   # one more sample, of xReveal gone
            if self.sampler.poll() is None:
                self.stop_sampler()
        elif self.sampler:
            if self.sampler.poll() is None:
                self.sampler.send_signal(signal.SIGTERM)
            try:
                self.sampler.wait(120)
            except subprocess.TimeoutExpired:
                self.sampler.kill()
        d.close()
        self.drivers.remove(d)

    def launch(self, name, env=(), picture=20):
        """Launches a driven xReveal and waits for its picture: (driver, state, seconds) or raises."""
        d = Driver(self, name, env)
        self.drivers.append(d)
        d.ready()
        took = d.until(lambda s: showing()(s) or s["screen"].startswith("Busy"), picture)
        return d, d.last, took

    def finish(self, d):
        took = d.quit()
        d.close()
        self.drivers.remove(d)
        return took

    def launch_quit(self):
        """Step 8: launch, wait for the picture, quit; every 10th first sets What's new back (#197)."""
        out = self.results["launches"] = []
        n, every = self.plan["launches"], self.plan["whats_new_every"]
        self.phase("launch-quit")
        for i in range(1, n + 1):
            whats_new = i % every == 0
            before = read_bytes(SETUP)
            if whats_new:
                write_bytes(SETUP, set_toml(before.decode("utf-8"), "", "whats-new-seen", OLD_VERSION).encode("utf-8"))
            row = {"cycle": i, "whats_new": whats_new}
            out.append(row)
            try:
                d, s, took = self.launch("launch-%02d" % i)
                row["busy"] = s["screen"].startswith("Busy")
                row["picture"] = took is not None and not row["busy"]
                if row["picture"]:
                    d.until(lambda s: s.get("launch_to_picture_ms") is not None, 5)
                row["launch_to_picture_ms"] = d.last.get("launch_to_picture_ms")
                row["last_run"] = d.last.get("last_run")
                row["whats_new_shown"] = d.state().get("whats_new_shown")
                if whats_new:
                    row["whats_new_closed"] = self.close_whats_new(d)
                row["quit_s"] = self.finish(d)
            except (CardStop, NoAnswer) as e:
                row["error"] = str(e)
            row["marker_removed"] = not os.path.exists(MARKER)
            after = read_bytes(SETUP)
            row["setup_changes"] = [] if after == before else changed_lines(before, after)
            if after != before:
                write_bytes(SETUP, before)   # so one cycle's change can't hide in the next
            if not row["marker_removed"] and not xreveal_pids():
                os.remove(MARKER)
            self.log("launch {}/{}: {}".format(i, n, json.dumps(row)))
        self.phase("")

    def close_whats_new(self, d):
        """Clicks What's new's Got it (only it closes the dialog, spec §2.9). The dialog's height
        depends on the notes, so this clicks up a column through where Got it can be; the dim
        backdrop and the notes take clicks without doing anything. Closed = whats-new-seen is this
        version again in setup.toml (saved within 1 s)."""
        time.sleep(1.0)   # drawn
        s = d.state()
        width, height = s["bounds"][2], s["bounds"][3] - (0 if s["fullscreen"] else self.title_bar)
        # The 420 px panel is centred, with 17.5 px padding; Got it is ~68 px wide at its right.
        x = width / 2 + 210 - 17.5 - 34
        version = '"{}"'.format(self.results["facts"]["version"])
        y = height / 2 + 240
        while y > height / 2 - 120:
            d.send("click {:g} {:g}".format(x, y))
            y -= 6
        end = time.time() + 3
        while time.time() < end:
            if self.setup_value("", "whats-new-seen") == version and d.state().get("whats_new_shown") is False:
                return True
            time.sleep(0.2)
        return False

    def crash_capture(self):
        """Step 9: each crash test, then a normal launch that must say what happened (§2.11)."""
        out = self.results["crashes"] = []
        self.phase("crash")
        for kind in ("panic", "abort", "native"):
            row = {"kind": kind}
            out.append(row)
            launched = time.time()
            try:
                d, s, took = self.launch("crash-" + kind, env=("XREVEAL_CRASH_TEST=" + kind,))
                row["picture"] = took is not None
                row["exited"] = wait_gone(d.pid, 40)   # 10 s after the picture
                self.drivers.remove(d)
                d.close()
                # macOS writes the .ips a few seconds after the crash; a panic may leave none.
                # Matched by the pid inside the report, not by a new file name: macOS can rewrite an
                # old report's file, and may take a while (or, after many crashes, skip one).
                end = time.time() + (5 if kind == "panic" else 60)
                new = []
                while time.time() < end and not new:
                    time.sleep(1)
                    new = os_reports_for(d.pid, kind)
                row["ips"] = new
                row["panic_file"] = os.path.exists(PANIC) and os.path.getmtime(PANIC) >= launched   # this run's, not the last test's
                log_from = os.path.getsize(XLOG) if os.path.exists(XLOG) else 0
                d, s, took = self.launch("after-" + kind)
                d.until(lambda s: s.get("last_run") == "crashed", 20)
                row["crash_note"] = d.last.get("crash_note")
                row["crash_issue_url_len"] = d.last.get("crash_issue_url_len")
                row["last_run"] = d.last.get("last_run")
                row["log"] = self.log_lines_since(log_from, "last run")
                row["quit_s"] = self.finish(d)
            except (CardStop, NoAnswer) as e:
                row["error"] = str(e)
            if not xreveal_pids() and os.path.exists(MARKER):
                os.remove(MARKER)
            self.log("crash test {}: {}".format(kind, json.dumps(row)))
        self.phase("")

    def last_clean_launch(self):
        """One more launch: no crash note is left pending, and the last run was clean."""
        try:
            d, s, took = self.launch("last")
            self.results["last_launch"] = {"last_run": d.last.get("last_run"), "crash_note": d.last.get("crash_note"), "picture": took is not None, "quit_s": self.finish(d)}
        except (CardStop, NoAnswer) as e:
            self.results["last_launch"] = {"error": str(e)}
        self.results["last_launch"]["marker_removed"] = not os.path.exists(MARKER)
        self.log("last launch:", json.dumps(self.results["last_launch"]))

    def log_lines_since(self, offset, needle):
        try:
            with open(XLOG, "rb") as f:
                if os.path.getsize(XLOG) >= offset:
                    f.seek(offset)
                text = f.read().decode("utf-8", "replace")
        except FileNotFoundError:
            return []
        return [line for line in text.splitlines() if needle in line]

    # -- judging and writing

    def write_results(self):
        with open(os.path.join(self.folder, "states.csv"), "w", newline="", encoding="utf-8") as f:
            cols = ["t", "who", "phase", "screen", "fullscreen", "status", "fps", "dropped", "on_screen", "gpu_pct", "share_p50", "share_p99"]
            if WIN:
                cols += ["gdi", "user"]
            w = csv.writer(f)
            w.writerow(cols)
            for r in self.states:
                w.writerow([datetime.fromtimestamp(r["t"]).isoformat(timespec="milliseconds") if c == "t" else ("" if r[c] is None else r[c]) for c in cols])
        rows, batches = Judge(self).rows()
        with open(os.path.join(self.folder, "batches.json"), "w", encoding="utf-8") as f:
            json.dump(batches, f, indent=2, ensure_ascii=False)
        path = os.path.join(self.folder, "card.md")
        with open(path, "w", encoding="utf-8") as f:
            f.write(CardWriter(self, rows, batches).text())
        self.log("wrote", path)


def med(values):
    v = [x for x in values if x is not None and not (isinstance(x, float) and math.isnan(x))]
    return analyze.median(v) if v else math.nan


def f1(v, unit="", decimals=1):
    return "n/a" if v is None or (isinstance(v, float) and math.isnan(v)) else "{:.{}f}{}".format(v, decimals, unit)


# One-sided 95% t quantiles by degrees of freedom: the slope's upper bound (#192).
T95 = [(1, 6.314), (2, 2.920), (3, 2.353), (4, 2.132), (5, 2.015), (6, 1.943), (7, 1.895), (8, 1.860), (9, 1.833),
       (10, 1.812), (12, 1.782), (15, 1.753), (20, 1.725), (25, 1.708), (30, 1.697), (40, 1.684), (60, 1.671), (120, 1.658)]


def slope_upper(points):
    """Least-squares slope per hour of (minute, value), and its one-sided 95% upper bound."""
    pts = [(x, y) for x, y in points if y is not None and not math.isnan(y)]
    if len(pts) < 3:
        return math.nan, math.nan
    n = len(pts)
    mx, my = sum(x for x, _ in pts) / n, sum(y for _, y in pts) / n
    sxx = sum((x - mx) ** 2 for x, _ in pts)
    b = sum((x - mx) * (y - my) for x, y in pts) / sxx
    a = my - b * mx
    se = math.sqrt(sum((y - a - b * x) ** 2 for x, y in pts) / (n - 2) / sxx)
    t = next((q for df, q in T95 if df >= n - 2), 1.645)
    return b * 60, (b + t * se) * 60


def quarters(samples, key="mb"):
    """The footprint's (or `key`'s) median in each quarter of `samples` (#192's four windows)."""
    n = len(samples)
    return [med(s[key] for s in samples[k * n // 4:(k + 1) * n // 4]) for k in range(4)]


def rising(values):
    v = [x for x in values if not math.isnan(x)]
    return len(v) >= 2 and len(v) == len(values) and all(b > a for a, b in zip(v, v[1:]))


class Judge:
    """Each of the card's 14 rows, by the rule it cites (#220)."""

    def __init__(self, run):
        self.run = run
        self.r = run.results
        self.samples = self.load_samples()

    def load_samples(self):
        path = os.path.join(self.run.folder, "samples.csv")
        if not os.path.exists(path) or not self.run.main:
            return []
        out = []
        with open(path, newline="", encoding="utf-8-sig") as f:
            for row in csv.DictReader(f):
                if row.get("alive") != "1" or row.get("pid") != str(self.run.main.pid):
                    continue
                if WIN:
                    # mb: Private Bytes, the one leaks are judged on (#192); ws: Task Manager's Memory.
                    out.append({"t": analyze.parse_time(row["time"]).timestamp(), "mode": row["mode"],
                                "cpu": analyze.num(row["cpu_pct"]), "gpu": analyze.num(row["gpu_pct"]),
                                "mb": analyze.num(row["private_bytes_mb"]), "ws": analyze.num(row["private_ws_mb"]),
                                "gpu_mb": analyze.num(row["gpu_dedicated_mb"]),
                                "handles": analyze.num(row["handles"]), "threads": analyze.num(row["threads"])})
                    continue
                out.append({"t": analyze.parse_time(row["time"]).timestamp(), "mode": row["mode"],
                            "cpu": analyze.num(row["cpu_pct"]), "mb": analyze.num(row["footprint_mb"]),
                            "threads": analyze.num(row["threads"]), "fds": analyze.num(row["open_files"])})
        return out

    def in_phase(self, name):
        span = self.run.span(name)
        if not span:
            return []
        return [s for s in self.samples if span[0] <= s["t"] <= span[1]]

    def minutes(self, samples, key):
        """1-minute medians: (minute, median) from the first sample."""
        if not samples:
            return []
        t0 = samples[0]["t"]
        bins = {}
        for s in samples:
            bins.setdefault(int((s["t"] - t0) // 60), []).append(s[key])
        return [(m, med(v)) for m, v in sorted(bins.items())]

    def rows(self):
        batches = self.batches()
        rows = [self.cpu(), self.gpu(), self.share(), self.launch(), self.memory(), self.leak(), self.frames(),
                self.paced(batches), self.bursts(), self.sleep()] + ([self.privacy()] if WIN else []) + [
                self.unplug(), self.launch_quit(), self.crash(), self.display()]
        return rows, batches

    def windows(self, key):
        """`key` (a states.csv column) in the soak and the measured Fullscreen minutes."""
        return [(name, med(r[key] for r in self.run.during(phase))) for name, phase in (("soak", "soak"), ("Fullscreen", "fullscreen"))]

    def two(self, values, limit, unit):
        if any(math.isnan(v) for _, v in values):
            measured = ", ".join("{} {}".format(n, f1(v, unit, 2)) for n, v in values)
            return measured, NOT_RUN if all(math.isnan(v) for _, v in values) else FAIL
        measured = ", ".join("{} median {}".format(n, f1(v, unit, 2)) for n, v in values)
        return measured, PASS if all(v <= limit for _, v in values) else FAIL

    def cpu(self):
        values = [(n, med(s["cpu"] for s in self.in_phase(p))) for n, p in (("soak", "soak"), ("Fullscreen", "fullscreen"))]
        return self.two(values, CPU_MAX, "%")

    def gpu(self):
        """Reported, not judged (#220): macOS lowers the GPU's clock when there's headroom, and a
        busy share then reads high (6% or 14.5% for the same work). Latency (row 3) and frames
        (row 7) catch a GPU that's really too slow.

        Windows: judged (#227), on the sampler's busiest `GPU Engine` for the process, as Task
        Manager's GPU column (#194: 1.6% / 2.2%)."""
        if WIN:
            values = [(n, med(s["gpu"] for s in self.in_phase(p))) for n, p in (("soak", "soak"), ("Fullscreen", "fullscreen"))]
            return self.two(values, GPU_MAX, "%")
        measured, result = self.two(self.windows("gpu_pct"), GPU_MAX, "%")
        return measured + ("" if result == PASS else " (over 10%: the GPU at a low clock?)"), NOT_RUN if result == NOT_RUN else REPORTED

    def share(self):
        return self.two(self.windows("share_p50"), SHARE_MAX, " ms")

    def launch(self):
        ms = [r.get("launch_to_picture_ms") for r in self.r.get("launches", []) if r.get("launch_to_picture_ms") is not None]
        n = len(self.r.get("launches", []))
        if not ms:
            return "no launch reached the picture", NOT_RUN if not n else FAIL
        m, worst = med(ms), max(ms)
        ok = len(ms) == n and m <= LAUNCH_MEDIAN_MAX and worst <= LAUNCH_ANY_MAX
        return "{} of {} launches: median {:.0f} ms, slowest {:.0f} ms".format(len(ms), n, m, worst), PASS if ok else FAIL

    def memory(self):
        """The highest 1-minute median per state over the whole main session (§4, #195). Windows has
        two, each per state: Task Manager's Memory and Dedicated GPU memory."""
        if WIN:
            parts, ok, seen = [], True, False
            for label, key, ceilings in (("Memory", "ws", WIN_MEMORY_MAX), ("GPU memory", "gpu_mb", WIN_GPU_MEMORY)):
                for mode, ceiling in ceilings.items():
                    top = self.top_minute(mode, key, before=self.first_sleep())
                    if top is None:
                        parts.append("{} {} n/a".format(label, mode))
                        continue
                    seen = True
                    ok = ok and top[1] <= ceiling
                    parts.append("{} {} {:.1f} MB (≤ {:.0f}), minute {} ({})".format(label, mode.capitalize(), top[1], ceiling, top[0] + 1, top[2]))
            return ", ".join(parts), (PASS if ok else FAIL) if seen else NOT_RUN
        parts, ok, seen = [], True, False
        for mode, ceiling in CEILINGS.items():
            top = self.top_minute(mode, "mb")
            if top is None:
                parts.append("{} n/a".format(mode))
                continue
            minute, top, when = top
            seen = True
            ok = ok and top <= ceiling
            parts.append("{} {:.1f} MB (≤ {:.0f}), minute {} ({})".format(mode.capitalize(), top, ceiling, minute + 1, when))
        return ", ".join(parts), (PASS if ok else FAIL) if seen else NOT_RUN

    def top_minute(self, mode, key, before=None):
        """(minute, the highest 1-minute median of `key` in `mode`, the phase then), or None. Only
        samples before `before` (a time) when given."""
        ss = [s for s in self.samples if s["mode"] == mode and (before is None or s["t"] < before)]
        if not ss:
            return None
        t0 = self.samples[0]["t"]
        bins = {}
        for s in ss:
            bins.setdefault(int((s["t"] - t0) // 60), []).append(s)
        # Only minutes spent mostly in this state, as analyze.py counts them.
        full = {m: v for m, v in bins.items() if len(v) >= 6} or bins
        minute, top = max(((m, med(x[key] for x in v)) for m, v in full.items()), key=lambda mv: mv[1])
        when = self.run.phase_at(full[minute][len(full[minute]) // 2]["t"]) or "between steps"
        return minute, top, when

    def leak_windows(self, soak):
        """Windows (#192, #227 row 6): Private Bytes and Dedicated GPU memory, each by slope and the
        four windows; handles and threads (sampler), GDI and USER objects (`state` rows), < 10/h."""
        verdicts, parts = [], []
        for label, key in (("Private Bytes", "mb"), ("GPU memory", "gpu_mb")):
            mins = self.minutes(soak, key)
            slope, upper = slope_upper(mins)
            windows = quarters(soak, key)
            up = rising(windows)
            parts.append("{} slope {} MB/h (95% upper {}), 4 windows {} ({})".format(
                label, f1(slope, "", 2), f1(upper, "", 2), " → ".join(f1(w, "", 1) for w in windows), "rising" if up else "not rising"))
            if math.isnan(upper):
                verdicts.append(INCONCLUSIVE)
            elif slope >= LEAK_MB_H and up:
                verdicts.append(FAIL)
            elif upper < LEAK_MB_H and not up:
                verdicts.append(PASS)
            else:
                verdicts.append(INCONCLUSIVE)
        gui = [{"t": r["t"], "gdi": r.get("gdi"), "user": r.get("user")} for r in self.run.during("soak")]
        counts = {"handles": slope_upper(self.minutes(soak, "handles"))[0], "threads": slope_upper(self.minutes(soak, "threads"))[0],
                  "GDI": slope_upper(self.minutes(gui, "gdi"))[0], "USER": slope_upper(self.minutes(gui, "user"))[0]}
        parts.append("; ".join("{} {} /h".format(k, f1(v, "", 1)) for k, v in counts.items()))
        measured = "; ".join(parts) + "; {} min".format(len(self.minutes(soak, "mb")))
        if any(not math.isnan(v) and v >= COUNT_PER_H for v in counts.values()) or FAIL in verdicts:
            return measured, FAIL
        if INCONCLUSIVE in verdicts or any(math.isnan(v) for v in counts.values()):
            return measured + (" (too few minutes for a slope)" if any(math.isnan(v) for v in counts.values()) else ""), INCONCLUSIVE
        return measured, PASS

    def leak(self):
        soak = self.in_phase("soak")
        if WIN and soak:
            return self.leak_windows(soak)
        if not soak:
            return "no soak samples", NOT_RUN
        mins = self.minutes(soak, "mb")
        slope, upper = slope_upper(mins)
        windows = quarters(soak)
        up = rising(windows)
        counts = {}
        for key in ("threads", "fds"):
            counts[key] = slope_upper(self.minutes(soak, key))[0]
        counts_ok = all(not math.isnan(v) and v < COUNT_PER_H for v in counts.values())
        measured = "footprint slope {} MB/h (95% upper {}), 4 windows {} ({}); threads {} /h, fds {} /h; {} min".format(
            f1(slope, "", 2), f1(upper, "", 2), " → ".join(f1(w, "", 1) for w in windows), "rising" if up else "not rising",
            f1(counts["threads"], "", 1), f1(counts["fds"], "", 1), len(mins))
        if math.isnan(upper):
            return measured + " (too few minutes for a slope)", INCONCLUSIVE
        if (slope >= LEAK_MB_H and up) or not counts_ok:
            return measured, FAIL
        if upper < LEAK_MB_H and not up:
            return measured, PASS
        return measured, INCONCLUSIVE

    def frames(self):
        rows = [r for r in self.run.during("soak") if r["on_screen"] is not None]
        if not rows:
            return "no frame readings in the soak", NOT_RUN
        rate = med(r["rate"] for r in rows)
        on = sum(r["on_screen"] for r in rows) / len(rows)
        low = min(r["on_screen"] for r in rows)
        ok = on >= FRAMES_MIN * rate
        return "{:.2f} fps on screen of {:g} ({:.1f}%), lowest 5 s {:.1f}".format(on, rate, 100 * on / rate, low), PASS if ok else FAIL

    def batches(self):
        out = []
        for b in self.r.get("batches", []):
            row = {k: b[k] for k in ("key", "title", "limit_s")}
            out.append(row)
            if b.get("not_run"):
                row["not_run"] = b["not_run"]
                continue
            rec = b.get("recoveries") or []
            flat = [t for cycle in rec for t in cycle]
            before = [s["mb"] for s in self.in_phase("batch:{}:before".format(b["key"]))]
            after = [s["mb"] for s in self.in_phase("batch:{}:after".format(b["key"]))]
            cycles = self.in_phase("batch:{}:cycles".format(b["key"]))
            parts = quarters(cycles)
            fb, fa = med(before), med(after)
            per_cycle = (fa - fb) * 1024 / len(rec) if rec else math.nan
            frames = [r for r in self.run.during("batch:{}:after".format(b["key"])) if r["on_screen"] is not None]
            on = sum(r["on_screen"] for r in frames) / len(frames) if frames else math.nan
            rate = med(r["rate"] for r in frames) if frames else math.nan
            missed = sum(1 for t in flat if t is None or t > b["limit_s"])
            row.update({
                "cycles": len(rec), "steps": len(flat),
                "footprint_before_mb": fb, "footprint_after_mb": fa, "kb_per_cycle": per_cycle,
                "cycle_quarters_mb": parts, "rising": rising(parts) if len(cycles) >= 4 else None,
                "slowest_recovery_s": max((t for t in flat if t is not None), default=None),
                "missed": missed, "crashed": b.get("crashed"),
                "frames_after_fps": on, "source_rate": rate,
            })
            row["passed"] = (not b.get("crashed") and not math.isnan(per_cycle) and per_cycle < LEAK_KB_CYCLE
                             and not row["rising"] and missed == 0 and not math.isnan(on) and on >= FRAMES_MIN * rate)
            if WIN:
                # "footprint" here is Private Bytes; handles too, < 0.5 a cycle (#227 row 8).
                hb = med(s["handles"] for s in self.in_phase("batch:{}:before".format(b["key"])))
                ha = med(s["handles"] for s in self.in_phase("batch:{}:after".format(b["key"])))
                per = (ha - hb) / len(rec) if rec else math.nan
                row.update({"memory": "Private Bytes", "handles_before": hb, "handles_after": ha, "handles_per_cycle": per})
                row["passed"] = row["passed"] and not math.isnan(per) and per < HANDLES_PER_CYCLE
        for b in out:   # JSON has no NaN
            for k, v in b.items():
                if isinstance(v, float) and math.isnan(v):
                    b[k] = None
                elif isinstance(v, list):
                    b[k] = [None if isinstance(x, float) and math.isnan(x) else x for x in v]
        return out

    def paced(self, batches):
        ran = [b for b in batches if not b.get("not_run")]
        if not ran:
            return "no batch ran", NOT_RUN
        bad = [b["key"] for b in ran if not b["passed"]]
        skipped = ["{} ({})".format(b["key"], b["not_run"]) for b in batches if b.get("not_run")]
        worst = max(ran, key=lambda b: b["kb_per_cycle"] if b["kb_per_cycle"] is not None else -1e9)
        measured = "{} of {} batches pass; most per cycle {} kB ({}); see Paced batches".format(
            len(ran) - len(bad), len(ran), f1(worst["kb_per_cycle"], "", 1), worst["key"])
        if skipped:
            measured += "; not run: " + "; ".join(skipped)
        return measured, PASS if not bad else FAIL

    def bursts(self):
        bursts = self.r.get("bursts", [])
        ran = [b for b in bursts if not b.get("not_run")]
        if not ran:
            return "no burst ran", NOT_RUN
        bad = [b["key"] for b in ran if not b.get("ended_right") or b.get("crashed")]
        measured = "{} of {} end in the state asked for, no crash".format(len(ran) - len(bad), len(ran)) if not bad else "wrong end state or crash: " + ", ".join(bad)
        skipped = [b["key"] for b in bursts if b.get("not_run")]
        if skipped:
            measured += "; not run: " + ", ".join(skipped)
        return measured, PASS if not bad else FAIL

    def recoveries(self, key, limit, what):
        out = self.r.get(key) or {}
        if out.get("not_run"):
            return out["not_run"], NOT_RUN
        cycles = out.get("cycles") or []
        if not cycles:
            return "not reached", NOT_RUN
        ok = [t for t in cycles if t is not None]
        measured = "{} of {} back, slowest {} {}".format(len(ok), len(cycles), f1(max(ok), " s") if ok else "n/a", what)
        return measured, PASS if len(ok) == len(cycles) and max(ok) <= limit else FAIL

    def first_sleep(self):
        """Windows: when the first sleep began. Row 5 covers steps 1-5, before it (#227): on a wake
        from S3, Windows pages back in the GPU allocations it evicted to RAM, and Task Manager's
        Memory steps up for a few minutes with no new Private Bytes. The wakes' memory is reported
        in row 10 instead."""
        span = self.run.span("sleep-wake")
        return span[0] if WIN and span else None

    def after_wake_memory(self):
        """Windows: Memory and Private Bytes from the first sleep on, reported (not judged)."""
        t0 = self.first_sleep()
        if t0 is None:
            return ""
        before = [s for s in self.samples if t0 - 60 <= s["t"] < t0]
        after = [s for s in self.samples if s["t"] >= t0]
        if not before or not after:
            return ""
        return "; after the wakes (reported): Memory {} → highest {}, last {} MB; Private Bytes {} → last {} MB".format(
            f1(med(s["ws"] for s in before)), f1(max(s["ws"] for s in after)), f1(after[-1]["ws"]),
            f1(med(s["mb"] for s in before)), f1(after[-1]["mb"]))

    def sleep(self):
        measured, verdict = self.recoveries("sleep", WAKE_LIMIT, "after the screen came on")
        return measured + self.after_wake_memory(), verdict

    def unplug(self):
        return self.recoveries("unplug", REPLUG_LIMIT, "after the card was back")

    def privacy(self):
        """Windows (#227 row 11): Camera off → the Blocked screen within 1 s, on → the picture back
        within 3 s; Microphone off → the picture stays."""
        out = self.r.get("privacy")
        if not out:
            return "not reached", NOT_RUN
        camera, mic = out.get("camera") or [], out.get("microphone") or []
        blocked = [c[0] for c in camera]
        back = [c[1] for c in camera]
        ok_cam = sum(1 for b, k in camera if b is not None and b <= BLOCKED_LIMIT and k is not None and k <= UNBLOCKED_LIMIT)
        measured = "Camera {} of {} in time: Blocked slowest {}, picture back slowest {}; Microphone {} of {}: the picture stayed".format(
            ok_cam, len(camera), f1(max((b for b in blocked if b is not None), default=None), " s", 2),
            f1(max((k for k in back if k is not None), default=None), " s", 2), sum(1 for m in mic if m), len(mic))
        if out.get("crashed"):
            measured += "; " + out["crashed"]
        ok = camera and ok_cam == len(camera) and all(mic) and not out.get("crashed")
        if not camera and not mic:
            return "not reached", NOT_RUN
        return measured, PASS if ok else FAIL

    def launch_quit(self):
        rows = self.r.get("launches") or []
        if not rows:
            return "not reached", NOT_RUN
        problems = []
        for r in rows:
            if r.get("error"):
                problems.append("#{}: {}".format(r["cycle"], r["error"]))
            if r.get("busy") or not r.get("picture"):
                problems.append("#{}: {}".format(r["cycle"], "Source busy" if r.get("busy") else "no picture"))
            if not r.get("marker_removed"):
                problems.append("#{}: running.toml left".format(r["cycle"]))
            if r.get("setup_changes"):
                problems.append("#{}: setup.toml changed ({})".format(r["cycle"], "; ".join(r["setup_changes"])[:120]))
            if r.get("whats_new") and not r.get("whats_new_shown"):
                problems.append("#{}: What's new didn't show".format(r["cycle"]))
            elif r.get("whats_new") and not r.get("whats_new_closed"):
                problems.append("#{}: What's new not closed".format(r["cycle"]))
            if not r.get("whats_new") and r.get("whats_new_shown"):
                problems.append("#{}: What's new showed unasked".format(r["cycle"]))
        shown = sum(1 for r in rows if r.get("whats_new"))
        closed = sum(1 for r in rows if r.get("whats_new_closed"))
        measured = "{} cycles; What's new shown and closed {} of {}".format(len(rows), closed, shown)
        if problems:
            measured += "; " + "; ".join(problems[:5])
        return measured, PASS if not problems else FAIL

    def crash(self):
        rows = self.r.get("crashes") or []
        if not rows:
            return "not reached", NOT_RUN
        parts, ok = [], True
        for r in rows:
            want = "crashed" if (r["kind"] == "panic" or r.get("ips")) else "not_clean"
            good = r.get("last_run") == "crashed" and r.get("crash_note") == "crashed" and not r.get("error") and bool(r.get("log"))
            ok = ok and good
            report = "event 1000" if WIN else ".ips"
            evidence = report if r.get("ips") else ("panic file" if r.get("panic_file") else "no report")
            if WIN and r.get("ips") and r.get("panic_file"):   # a Windows panic ends in a fast fail
                evidence = "panic file and " + report
            note = "note bar {}{}".format(r.get("crash_note") or "missing",
                                          ", issue link {} B".format(r["crash_issue_url_len"]) if r.get("crash_issue_url_len") else "")
            parts.append("{}: {} ({}, {}{})".format(r["kind"], r.get("last_run") or r.get("error"), evidence, note,
                                                    "" if r.get("log") else ", log says nothing" if want == "crashed" else ""))
        last = self.r.get("last_launch") or {}
        clean = last.get("last_run") == "clean" and last.get("marker_removed")
        parts.append("next launch {}".format(last.get("last_run") or last.get("error")))
        clean = clean and last.get("crash_note") is None
        return "; ".join(parts), PASS if ok and clean else FAIL

    def display(self):
        a = self.r.get("assertions")
        off = self.r.get("display_off")
        if a is None or off is None:
            return "not reached", NOT_RUN
        if WIN:
            if a.get("held") is None:
                return a.get("not_run", "no admin"), NOT_RUN
            measured = "xreveal {} under DISPLAY in `powercfg /requests` during the soak; display turned off {}".format(
                "listed" if a["held"] else "NOT listed", "never" if not off else "at " + ", ".join(off))
            return measured, PASS if a["held"] and not off else FAIL
        measured = "{} PreventUserIdleDisplaySleep during the soak; display turned off {}".format(
            "held" if a["held"] else "NOT held", "never" if not off else "at " + ", ".join(off))
        return measured, PASS if a["held"] and not off else FAIL


ROWS = [
    ("CPU", "≤ 5% of the machine, soak and Fullscreen medians"),
    ("GPU", "`gpu_pct`, the same minutes: reported, not judged (the GPU's clock varies)"),
    ("xReveal's share (latency)", "p50 ≤ 8.3 ms, the same minutes"),
    ("Launch → picture", "median ≤ 1 s, none over 1.5 s"),
    ("Memory ceilings", "highest 1-min median ≤ 290 MB Windowed, ≤ 250 MB Fullscreen"),
    ("Soak leak", "footprint slope's 95% upper bound < 1 MB/h, windows not rising; threads, fds < 10/h"),
    ("Frames, soak", "≥ 95% of the source rate"),
    ("Each paced batch", "< 10 kB/cycle, not rising; every recovery in its limit; no crash; frames ≥ 95% after"),
    ("Rapid bursts", "no crash; ends in the state last asked for"),
    ("Sleep/wake", "picture back within 10 s, every cycle"),
    ("Unplug/replug", "same card's picture back within 5 s, every cycle"),
    ("Launch/quit", "no Source busy; running.toml removed; setup.toml unchanged; What's new on every 10th"),
    ("Crash capture", "`last_run` crashed (panic; abort/native with .ips); log names the evidence"),
    ("Display awake", "xReveal holds PreventUserIdleDisplaySleep; display never turned off in steps 1–5"),
]

# The Windows card's 15 rows (#227).
WIN_ROWS = [
    ("CPU", "≤ 5% of the machine, soak and Fullscreen medians"),
    ("GPU", "the busiest `GPU Engine`, the same minutes: ≤ 10%"),
    ("xReveal's share (latency)", "p50 ≤ 8.3 ms, the same minutes"),
    ("Launch → picture", "median ≤ 1 s, none over 1.5 s"),
    ("Memory ceilings", "highest 1-min median in steps 1–5: Memory ≤ 60 MB Windowed, ≤ 40 MB Fullscreen; GPU memory ≤ 120 MB Windowed, ≤ 290 MB Fullscreen"),
    ("Soak leak", "Private Bytes, GPU memory: slope's 95% upper bound < 1 MB/h, windows not rising; handles, threads, GDI, USER < 10/h"),
    ("Frames, soak", "≥ 95% of the source rate"),
    ("Each paced batch", "< 10 kB and < 0.5 handles a cycle, not rising; every recovery in its limit; no crash; frames ≥ 95% after"),
    ("Rapid bursts", "no crash; ends in the state last asked for"),
    ("Sleep/wake", "picture back within 10 s, every cycle; memory after the wakes reported"),
    ("Privacy flips", "Camera off: Blocked within 1 s, on: picture back within 3 s; Microphone off: picture stays"),
    ("Unplug/replug", "same card's picture back within 7 s, every cycle (Windows takes ~5 s to open it, #238)"),
    ("Launch/quit", "no Source busy; running.toml removed; setup.toml unchanged; What's new on every 10th"),
    ("Crash capture", "`last_run` crashed (panic; abort/native with event 1000); log names the evidence"),
    ("Display awake", "xreveal under DISPLAY in `powercfg /requests`; display never turned off in steps 1–5"),
]
if WIN:
    ROWS = WIN_ROWS


class CardWriter:
    def __init__(self, run, rows, batches):
        self.run, self.rows, self.batches = run, rows, batches

    def text(self):
        run, r = self.run, self.run.results
        facts = r.get("facts", {})
        start = r.get("start", {})
        L = ["# xReveal verification card: {}, {}".format(OS_NAME, datetime.fromtimestamp(run.started).strftime("%Y-%m-%d %H:%M")), ""]
        if run.args.quick:
            L += ["> **Quick run** (`--quick`), to test the runner: soak {soak} min, Fullscreen {fs_settle} + {fs_measure} min, "
                  "{warm_cycles} + {cycles} cycles per batch, {launches} launches{flips}. Its verdicts don't count for the card.".format(
                      **dict(run.plan, flips=", {} privacy flips each".format(run.plan["flips"]) if WIN else "")), ""]
        verdicts = [v for _, v in self.rows]
        card = FAIL if FAIL in verdicts else (PASS if all(v in (PASS, REPORTED) for v in verdicts) else "incomplete")
        L += ["- **Card:** {}{}".format(card, "" if card != "incomplete" else " (no row fails; some are not run or inconclusive)")]
        if WIN:
            L += [
                "- **Machine:** {}, {}; {}".format(facts.get("cpu", "?"), facts.get("gpu", "?"), facts.get("monitors", "?")),
                "- **Windows:** {}".format(facts.get("windows", "?")),
                "- **xReveal:** {} from commit {}, built {}".format(facts.get("version", "?"), facts.get("commit", "?"), facts.get("built", "?")),
                "- **Source:** {}".format(start.get("status", "?")),
                "- **Second Audio output:** {}".format(run.adapter or "none found"),
                "- **Second Source:** {}".format(run.camera or "none found"),
                "- **Privacy switches:** put back {}".format("as they were" if r.get("consent_restored") else "**NOT as they were**"),
            ]
        else:
            L += [
                "- **Machine:** {} ({}), {}".format(facts.get("model", "?"), facts.get("chip", "?"), facts.get("power", "?")),
                "- **macOS:** {}".format(facts.get("macos", "?")),
                "- **xReveal:** {} from commit {}, built {}, signed `{}`".format(facts.get("version", "?"), facts.get("commit", "?"), facts.get("built", "?"), facts.get("signed", "?")),
                "- **Source:** {}".format(start.get("status", "?")),
                "- **Second Audio output:** {}".format(run.adapter or "none found"),
            ]
        L += [
            "- **Run:** {} to {}{}".format(time.strftime("%H:%M", time.localtime(run.started)), time.strftime("%H:%M", time.localtime(time.time())),
                                           "; stopped early: " + r["stopped"] if r.get("stopped") else ""),
            "- **setup.toml:** put back {}".format("byte-identical" if r.get("setup_restored") else "**NOT identical**"),
            "",
            "| # | Check | Passes when | Measured | Result |",
            "|---|---|---|---|---|",
        ]
        for i, ((check, rule), (measured, verdict)) in enumerate(zip(ROWS, self.rows), 1):
            L.append("| {} | {} | {} | {} | {} |".format(i, check, rule, measured.replace("|", "/"), verdict))
        if WIN:
            L += ["", "## Paced batches", "",
                  "| Batch | Cycles | Private Bytes before → after | Per cycle | Handles per cycle | Rising | Slowest (limit) | Missed | Frames after | Result |",
                  "|---|---|---|---|---|---|---|---|---|---|"]
            for b in self.batches:
                if b.get("not_run"):
                    L.append("| {} | – | – | – | – | – | – | – | – | not run: {} |".format(b["title"], b["not_run"]))
                    continue
                L.append("| {} | {} | {} → {} MB | {} kB | {} | {} | {} ({:g} s) | {} | {} fps | {} |".format(
                    b["title"], b["cycles"], f1(b["footprint_before_mb"]), f1(b["footprint_after_mb"]), f1(b["kb_per_cycle"]),
                    f1(b.get("handles_per_cycle"), "", 2), {True: "yes", False: "no", None: "n/a"}[b["rising"]],
                    f1(b["slowest_recovery_s"], " s", 2), b["limit_s"], b["missed"], f1(b["frames_after_fps"]), PASS if b["passed"] else FAIL))
        else:
            L += ["", "## Paced batches", "",
                  "| Batch | Cycles | Footprint before → after | Per cycle | Rising | Slowest (limit) | Missed | Frames after | Result |",
                  "|---|---|---|---|---|---|---|---|---|"]
            for b in self.batches:
                if b.get("not_run"):
                    L.append("| {} | – | – | – | – | – | – | – | not run: {} |".format(b["title"], b["not_run"]))
                    continue
                L.append("| {} | {} | {} → {} MB | {} kB | {} | {} ({:g} s) | {} | {} fps | {} |".format(
                    b["title"], b["cycles"], f1(b["footprint_before_mb"]), f1(b["footprint_after_mb"]), f1(b["kb_per_cycle"]),
                    {True: "yes", False: "no", None: "n/a"}[b["rising"]], f1(b["slowest_recovery_s"], " s", 2), b["limit_s"],
                    b["missed"], f1(b["frames_after_fps"]), PASS if b["passed"] else FAIL))
        L += ["", "## Rapid bursts", "", "| Burst | Ended in the state asked for | Result |", "|---|---|---|"]
        for b in r.get("bursts", []):
            if b.get("not_run"):
                L.append("| {} | – | not run: {} |".format(b["title"], b["not_run"]))
            else:
                L.append("| {} | {} | {} |".format(b["title"], "yes, %.2f s after" % b["settled_s"] if b.get("ended_right") else "no", PASS if b.get("ended_right") and not b.get("crashed") else FAIL))
        launches = r.get("launches", [])
        if launches:
            L += ["", "## Launch/quit", "", "| Cycle | Launch → picture | What's new | Quit | Notes |", "|---|---|---|---|---|"]
            for x in launches:
                notes = "; ".join(filter(None, [x.get("error"), "Source busy" if x.get("busy") else "", "" if x.get("marker_removed") else "running.toml left",
                                                ("setup.toml: " + "; ".join(x["setup_changes"])) if x.get("setup_changes") else ""]))
                L.append("| {} | {} | {} | {} | {} |".format(x["cycle"], f1(x.get("launch_to_picture_ms"), " ms", 0),
                                                             ("closed" if x.get("whats_new_closed") else "NOT closed") if x.get("whats_new") else "–",
                                                             f1(x.get("quit_s"), " s"), notes or "–"))
        crashes = r.get("crashes", [])
        if crashes:
            L += ["", "## Crash capture", "", "| Test | `last_run` next launch | OS report | Log |", "|---|---|---|---|"]
            for x in crashes:
                L.append("| {} | {} | {} | {} |".format(x["kind"], x.get("last_run") or x.get("error"), ", ".join(x.get("ips") or []) or "none",
                                                        "<br>".join(line[21:] for line in x.get("log") or []) or "–"))
        sleep = r.get("sleep") or {}
        privacy = r.get("privacy") or {}
        if WIN and (sleep.get("cycles") or privacy.get("camera") or privacy.get("microphone")):
            L += ["", "## Sleep/wake and privacy flips", "", "| Step | Cycles | Times | Result |", "|---|---|---|---|"]
            if sleep.get("cycles"):
                c = sleep["cycles"]
                L.append("| Sleep/wake: picture back after the screen came on | {} | {} | {} |".format(
                    len(c), ", ".join(f1(t, " s") for t in c), PASS if all(t is not None and t <= WAKE_LIMIT for t in c) else FAIL))
            if privacy.get("camera"):
                c = privacy["camera"]
                L.append("| Camera off → Blocked / on → picture | {} | {} | {} |".format(
                    len(c), ", ".join("{} / {}".format(f1(b, " s", 2), f1(k, " s", 2)) for b, k in c),
                    PASS if all(b is not None and b <= BLOCKED_LIMIT and k is not None and k <= UNBLOCKED_LIMIT for b, k in c) else FAIL))
            if privacy.get("microphone"):
                m = privacy["microphone"]
                L.append("| Microphone off: the picture stays | {} | {} of {} stayed | {} |".format(len(m), sum(1 for x in m if x), len(m), PASS if all(m) else FAIL))
        L += ["", "## Notes", "",
              "- The update tip, What's new and the crash note bar are judged on `state` (`update_tip_open`, `whats_new_shown`, `crash_note`).",
              "- Audio output is judged on `state.audio_output`; that sound actually plays there isn't visible to the runner.",
              "- Choosing the card again in Source › Input opens it at its default format (720p60); the runner sets 1080p50 back after the Source batch."]
        if WIN:
            L += ["- Windows: `state.audio_output` is the output's endpoint ID; the runner names it from the registry (`MMDevices\\Audio\\Render`).",
                  "- Windows: GDI and USER objects come from the runner (`GetGuiResources`, every 5 s in `states.csv`); the sampler has the rest.",
                  "- Windows: Sleep/wake is S3 with a resume timer 60 s on; the runner moves the mouse by 0 to turn the display on, and times "
                  "the picture from the display coming on (`GUID_CONSOLE_DISPLAY_STATE`).",
                  "- Windows: Microphone off has no screen of its own (spec §2.7); `state` can't show the sound stopping, so that flip is judged on the picture staying."]
        if self.run.format_steps and self.run.format_steps > 1:
            L.append("- Video format: 720p60 is {} presses of → from 1080p50, so each switch passes {} other format(s) on the way.".format(
                self.run.format_steps, self.run.format_steps - 1))
        L += ["", "Files: `run.log`, `samples.csv`, `minutes.csv`, `summary.md`, `states.csv`, `batches.json`."]
        return "\n".join(L) + "\n"


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--quick", action="store_true", help="every step, shortened: tests the runner, not xReveal")
    p.add_argument("--no-manual", action="store_true", help="skip the unplug/replug by hand (marked not run)")
    p.add_argument("--no-sleep", action="store_true", help="skip sleep/wake (marked not run)")
    if WIN:
        p.add_argument("--audio-output", metavar="NAME", help="the second wired output's name (default: a monitor's DisplayPort/HDMI audio)")
        p.add_argument("--app", default=os.path.join(REPO, "target", "release", "xreveal.exe"), help="the release xreveal.exe")
        p.add_argument("--out", help="run folder (default: Documents\\xreveal-card-windows-<date>)")
    else:
        p.add_argument("--audio-output", metavar="NAME", help="the second wired output's name (default: found by system_profiler)")
        p.add_argument("--app", default=os.path.join(REPO, "target", "dev-app", "xReveal.app"), help="the signed xReveal.app")
        p.add_argument("--out", help="run folder (default: ~/Documents/xreveal-card-macos-<date>)")
    args = p.parse_args()
    if not args.out:
        args.out = os.path.expanduser("~/Documents/xreveal-card-{}-".format(OS_NAME.lower()) + time.strftime("%Y-%m-%d-%H%M"))
    if WIN and not os.path.isfile(args.app):
        sys.exit("card: no xreveal.exe at {} (build it with cargo build --release)".format(args.app))
    if not WIN and not os.path.isdir(args.app):
        sys.exit("card-macos: no app at {} (build it with scripts/dev-app.sh --release)".format(args.app))
    Run(args).run()


if __name__ == "__main__":
    main()
