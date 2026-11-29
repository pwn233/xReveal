"""The Windows side of the verification card runner (card.py, #227), checked on the Windows PC in #214.

Processes and their GDI/USER objects, the display's on/off changes, sleep and wake with a resume
timer, the Camera and Microphone privacy switches, the audio outputs and cameras, WER's reports of a
crash, `powercfg /requests` through one elevated helper, speech, and the machine's facts. Nothing
here needs admin except the helper, which the person approves with a UAC prompt.
"""

import ctypes
import json
import os
import re
import subprocess
import sys
import threading
import time
import winreg
from ctypes import wintypes

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
user32 = ctypes.WinDLL("user32", use_last_error=True)
powrprof = ctypes.WinDLL("powrprof", use_last_error=True)

kernel32.OpenProcess.restype = wintypes.HANDLE
kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
kernel32.WaitForSingleObject.restype = wintypes.DWORD
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CreateWaitableTimerW.restype = wintypes.HANDLE
kernel32.CreateWaitableTimerW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR]
kernel32.SetWaitableTimer.argtypes = [wintypes.HANDLE, ctypes.POINTER(ctypes.c_longlong), wintypes.LONG, ctypes.c_void_p, ctypes.c_void_p, wintypes.BOOL]
kernel32.SetThreadExecutionState.argtypes = [wintypes.DWORD]
kernel32.SetThreadExecutionState.restype = wintypes.DWORD
kernel32.GetModuleHandleW.restype = wintypes.HMODULE
kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
user32.GetGuiResources.argtypes = [wintypes.HANDLE, wintypes.DWORD]
user32.GetGuiResources.restype = wintypes.DWORD
user32.GetSystemMetrics.argtypes = [ctypes.c_int]
powrprof.SetSuspendState.argtypes = [wintypes.BOOLEAN, wintypes.BOOLEAN, wintypes.BOOLEAN]
powrprof.SetSuspendState.restype = wintypes.BOOLEAN

SYNCHRONIZE, PROCESS_QUERY_LIMITED_INFORMATION = 0x00100000, 0x1000
WAIT_TIMEOUT = 0x102
NO_WINDOW = 0x08000000   # CREATE_NO_WINDOW: helpers flash no console


def powershell(script, timeout=60):
    """Runs `script` in Windows PowerShell; its stdout."""
    r = subprocess.run(["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script],
                       stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=timeout, creationflags=NO_WINDOW)
    return r.stdout.decode("utf-8", "replace").strip()


# --- processes

def pids(image):
    """The process IDs of every `image` (e.g. xreveal.exe) running."""
    r = subprocess.run(["tasklist", "/FI", "IMAGENAME eq " + image, "/FO", "CSV", "/NH"], stdout=subprocess.PIPE,
                       stderr=subprocess.DEVNULL, creationflags=NO_WINDOW)
    found = set()
    for line in r.stdout.decode("utf-8", "replace").splitlines():
        cells = [c.strip('"') for c in line.split('","')]
        if len(cells) > 1 and cells[0].strip('"').lower() == image.lower():
            try:
                found.add(int(cells[1]))
            except ValueError:
                pass
    return found


def alive(pid):
    h = kernel32.OpenProcess(SYNCHRONIZE, False, pid)
    if not h:
        return ctypes.get_last_error() == 5   # access denied: it exists
    try:
        return kernel32.WaitForSingleObject(h, 0) == WAIT_TIMEOUT
    finally:
        kernel32.CloseHandle(h)


class ProcessHandle:
    """A handle to xReveal, for its GDI and USER object counts (#192: leaks of either)."""

    def __init__(self, pid):
        self.h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, False, pid)

    def gui_resources(self):
        if not self.h or kernel32.WaitForSingleObject(self.h, 0) != WAIT_TIMEOUT:
            return None, None
        return user32.GetGuiResources(self.h, 0), user32.GetGuiResources(self.h, 1)   # GR_GDIOBJECTS, GR_USEROBJECTS

    def close(self):
        if self.h:
            kernel32.CloseHandle(self.h)
            self.h = None


# --- crash reports, matched by the process ID (#193, #198)

def wer_reports(pid, dumps):
    """Application event 1000 for process `pid` (its "Faulting process id"), and the LocalDumps
    dump named for it. WER writes both within a second or two of the crash."""
    found = []
    script = ("Get-WinEvent -FilterHashtable @{LogName='Application'; Id=1000; StartTime=(Get-Date).AddMinutes(-15)} "
              "-ErrorAction SilentlyContinue | ForEach-Object { $_.Message -replace '\\s+', ' ' }")
    for message in powershell(script).splitlines():
        m = re.search(r"Faulting process id: 0x([0-9a-fA-F]+)", message)
        if m and int(m.group(1), 16) == pid and "xreveal.exe" in message.lower():
            code = re.search(r"Exception code: (0x[0-9a-fA-F]+)", message)
            found.append("event 1000 ({})".format(code.group(1) if code else "?"))
            break
    dump = os.path.join(dumps, "xreveal.exe.{}.dmp".format(pid))
    if os.path.exists(dump):
        found.append(os.path.basename(dump))
    return found


# --- speech and devices

def has_terminal():
    """Whether stdin is a console a person can type into. `isatty()` isn't enough: a run in the
    background has `NUL` as stdin, and `NUL` is a character device, so `isatty()` is True."""
    import msvcrt
    try:
        handle = msvcrt.get_osfhandle(sys.stdin.fileno())
    except (AttributeError, OSError, ValueError):
        return False
    mode = wintypes.DWORD()
    return bool(kernel32.GetConsoleMode(wintypes.HANDLE(handle), ctypes.byref(mode)))


def say(text):
    """Speaks `text` with System.Speech: the unplug/replug steps when there's no terminal."""
    powershell("Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak('{}')".format(text.replace("'", "''")))


def wait_for_device(name, timeout):
    """Waits for a Plug and Play device called `name` (the card's camera) to be present; the time it
    was first seen, or None. Polled about every 0.3 s."""
    script = ("$end = (Get-Date).AddSeconds({t}); while ((Get-Date) -lt $end) {{ "
              "if (Get-CimInstance Win32_PnPEntity -Filter \"Name='{n}'\" -ErrorAction SilentlyContinue) {{ "
              "[DateTimeOffset]::Now.ToUnixTimeMilliseconds(); break }}; Start-Sleep -Milliseconds 100 }}").format(
        t=int(timeout), n=name.replace("'", "''"))
    out = powershell(script, timeout=timeout + 30)
    try:
        return int(out.splitlines()[-1]) / 1000.0
    except (ValueError, IndexError):
        return None


def second_camera(card):
    """A camera other than the card, for the Source batch; None when there's none (#214)."""
    out = powershell("Get-CimInstance Win32_PnPEntity -Filter \"PNPClass='Camera' OR PNPClass='Image'\" | ForEach-Object Name")
    others = [n.strip() for n in out.splitlines() if n.strip() and card.lower() not in n.lower()]
    return others[0] if others else None


def monitors():
    """The monitors, as Windows has them: [(device, "3440×1440", primary)]."""
    out = powershell("Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Screen]::AllScreens | "
                     "ForEach-Object { '{0}|{1}x{2}|{3}' -f $_.DeviceName, $_.Bounds.Width, $_.Bounds.Height, $_.Primary }")
    found = []
    for line in out.splitlines():
        parts = line.split("|")
        if len(parts) == 3:
            found.append((parts[0], parts[1].replace("x", "×"), parts[2] == "True"))
    return found


# --- audio outputs: the active render endpoints, by the IDs `state.audio_output` reports (#214)

RENDER = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render"
NAME = "{a45c254e-df1c-4efd-8020-67d146a850e0},2"       # PKEY_Device_DeviceDesc: "Speakers", "Mi Monitor"
DESCRIPTION = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6"  # the device: "NVIDIA High Definition Audio"


def outputs():
    """[(label, endpoint ID)] of the active outputs, e.g. ("Mi Monitor (NVIDIA High Definition Audio)",
    "{0.0.0.00000000}.{3aac8d24-…}")."""
    found = []
    try:
        root = winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, RENDER)
    except OSError:
        return found
    i = 0
    while True:
        try:
            guid = winreg.EnumKey(root, i)
        except OSError:
            break
        i += 1
        try:
            if winreg.QueryValueEx(winreg.OpenKey(root, guid), "DeviceState")[0] != 1:   # DEVICE_STATE_ACTIVE
                continue
            props = winreg.OpenKey(root, guid + r"\Properties")
            name = winreg.QueryValueEx(props, NAME)[0]
            desc = winreg.QueryValueEx(props, DESCRIPTION)[0]
        except OSError:
            continue
        found.append(("{} ({})".format(name, desc), "{0.0.0.00000000}." + guid))
    return sorted(found)


def second_output(name, card_audio):
    """The card's second wired output: the one `name` matches, else a monitor's DisplayPort/HDMI
    audio. Never the card's own sound device. (label, endpoint ID) or None."""
    candidates = [(label, i) for label, i in outputs() if not any(c.lower() in label.lower() for c in card_audio)]
    if name:
        return next(((label, i) for label, i in candidates if name.lower() in label.lower()), None)
    display = ("nvidia high definition audio", "amd high definition audio", "display audio", "hdmi", "displayport")
    return next(((label, i) for label, i in candidates if any(d in label.lower() for d in display)), None)


# --- the privacy switches: HKCU ConsentStore\<capability>\NonPackaged, which xReveal reads live (#176, #214)

CONSENT = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore"
CAPABILITIES = ("webcam", "microphone")


def _consent_key(capability):
    return "\\".join((CONSENT, capability, "NonPackaged"))


def consent_values():
    out = {}
    for cap in CAPABILITIES:
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _consent_key(cap)) as k:
                out[cap] = winreg.QueryValueEx(k, "Value")[0]
        except OSError:
            out[cap] = None
    return out


def set_consent(capability, value):
    with winreg.CreateKey(winreg.HKEY_CURRENT_USER, _consent_key(capability)) as k:
        if value is None:
            try:
                winreg.DeleteValue(k, "Value")
            except OSError:
                pass
        else:
            winreg.SetValueEx(k, "Value", 0, winreg.REG_SZ, value)


def set_consent_values(values):
    for cap, value in values.items():
        set_consent(cap, value)


# --- sleep and wake (#214: S3, a resume timer, no admin)

def sleep_for(seconds):
    """Sleeps the PC (S3, or hybrid sleep) with a resume timer `seconds` on; returns when this
    process runs again after the wake (the timer's, or a person's)."""
    timer = kernel32.CreateWaitableTimerW(None, True, None)
    due = ctypes.c_longlong(-int(seconds * 10_000_000))
    kernel32.SetWaitableTimer(timer, ctypes.byref(due), 0, None, None, True)
    powrprof.SetSuspendState(False, False, False)   # returns once the PC is awake again
    kernel32.WaitForSingleObject(timer, int((seconds + 180) * 1000))
    kernel32.CloseHandle(timer)
    return time.time()


class _MOUSEINPUT(ctypes.Structure):
    _fields_ = [("dx", wintypes.LONG), ("dy", wintypes.LONG), ("mouseData", wintypes.DWORD), ("dwFlags", wintypes.DWORD),
                ("time", wintypes.DWORD), ("dwExtraInfo", ctypes.c_size_t)]


class _INPUT(ctypes.Structure):
    _fields_ = [("type", wintypes.DWORD), ("mi", _MOUSEINPUT)]


def wake_display():
    """A timer wake leaves the display off: a mouse move of 0 is user input, as a touch would be."""
    kernel32.SetThreadExecutionState(0x00000002 | 0x00000001)   # ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED, once
    move = _INPUT(0, _MOUSEINPUT(0, 0, 0, 0x0001, 0, 0))         # INPUT_MOUSE, MOUSEEVENTF_MOVE
    return user32.SendInput(1, ctypes.byref(move), ctypes.sizeof(_INPUT))


# --- the display's on/off changes (GUID_CONSOLE_DISPLAY_STATE), for "never turned off" and sleep/wake

class _GUID(ctypes.Structure):
    _fields_ = [("Data1", wintypes.DWORD), ("Data2", wintypes.WORD), ("Data3", wintypes.WORD), ("Data4", ctypes.c_ubyte * 8)]


GUID_CONSOLE_DISPLAY_STATE = _GUID(0x6FE69556, 0x704A, 0x47A0, (ctypes.c_ubyte * 8)(0x8F, 0x24, 0xC2, 0x8D, 0x93, 0x6F, 0xDA, 0x47))
WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)


class _WNDCLASS(ctypes.Structure):
    _fields_ = [("style", wintypes.UINT), ("lpfnWndProc", WNDPROC), ("cbClsExtra", ctypes.c_int), ("cbWndExtra", ctypes.c_int),
                ("hInstance", wintypes.HINSTANCE), ("hIcon", wintypes.HICON), ("hCursor", wintypes.HANDLE),
                ("hbrBackground", wintypes.HBRUSH), ("lpszMenuName", wintypes.LPCWSTR), ("lpszClassName", wintypes.LPCWSTR)]


user32.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.DefWindowProcW.restype = ctypes.c_ssize_t
user32.RegisterClassW.argtypes = [ctypes.POINTER(_WNDCLASS)]
user32.CreateWindowExW.restype = wintypes.HWND
user32.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD, ctypes.c_int, ctypes.c_int,
                                   ctypes.c_int, ctypes.c_int, wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]
user32.RegisterPowerSettingNotification.restype = wintypes.HANDLE
user32.RegisterPowerSettingNotification.argtypes = [wintypes.HANDLE, ctypes.POINTER(_GUID), wintypes.DWORD]
user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT]
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.DestroyWindow.argtypes = [wintypes.HWND]


class DisplayWatch(threading.Thread):
    """Records each change of the display's state, as Windows tells a window that asked
    (RegisterPowerSettingNotification): (time, on). Dimmed counts as on."""

    def __init__(self):
        super().__init__(name="display-watch", daemon=True)
        self.events, self.lock = [], threading.Lock()
        self.ok, self.error, self.hwnd = False, "not started", None
        self.started_up = threading.Event()

    def run(self):
        def proc(hwnd, msg, wparam, lparam):
            if msg == 0x0218 and wparam == 0x8013:   # WM_POWERBROADCAST, PBT_POWERSETTINGCHANGE
                state = ctypes.c_ulong.from_address(lparam + 20).value   # POWERBROADCAST_SETTING.Data
                with self.lock:
                    self.events.append((time.time(), state != 0))
                return 1
            return user32.DefWindowProcW(hwnd, msg, wparam, lparam)
        self.proc = WNDPROC(proc)   # kept alive for as long as the window
        try:
            instance = kernel32.GetModuleHandleW(None)
            cls = _WNDCLASS(lpfnWndProc=self.proc, hInstance=instance, lpszClassName="xreveal-card-display-watch")
            if not user32.RegisterClassW(ctypes.byref(cls)):
                raise OSError("RegisterClassW: {}".format(ctypes.get_last_error()))
            self.hwnd = user32.CreateWindowExW(0, cls.lpszClassName, "xReveal card display watch", 0, 0, 0, 0, 0, None, None, instance, None)
            if not self.hwnd:
                raise OSError("CreateWindowExW: {}".format(ctypes.get_last_error()))
            if not user32.RegisterPowerSettingNotification(self.hwnd, ctypes.byref(GUID_CONSOLE_DISPLAY_STATE), 0):
                raise OSError("RegisterPowerSettingNotification: {}".format(ctypes.get_last_error()))
            self.ok, self.error = True, ""
        except OSError as e:
            self.error = str(e)
            self.started_up.set()
            return
        self.started_up.set()
        msg = wintypes.MSG()
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            user32.TranslateMessage(ctypes.byref(msg))
            user32.DispatchMessageW(ctypes.byref(msg))

    def start(self):
        super().start()
        self.started_up.wait(10)

    def changes(self):
        with self.lock:
            return list(self.events)

    def on_after(self, t0, timeout):
        """When the display came on after `t0` (waiting up to `timeout` s for it), or None."""
        end = time.time() + timeout
        while True:
            on = [t for t, state in self.changes() if state and t >= t0]
            if on:
                return on[0]
            if time.time() > end:
                return None
            time.sleep(0.1)

    def stop(self):
        if self.hwnd:
            user32.PostMessageW(self.hwnd, 0x0012, 0, 0)   # WM_QUIT


# --- powercfg /requests needs admin: one elevated helper for the whole run, approved once (UAC)

HELPER = r"""param([string]$Dir)
$log = Join-Path $Dir 'helper.log'
'elevated: ' + ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator) | Out-File $log -Encoding utf8
$end = (Get-Date).AddHours(8)
while ((Get-Date) -lt $end -and -not (Test-Path (Join-Path $Dir 'stop'))) {
  foreach ($r in Get-ChildItem $Dir -Filter 'req-*') {
    $out = Join-Path $Dir ('out-' + $r.Name.Substring(4))
    & powercfg /requests 2>&1 | Out-File "$out.tmp" -Encoding utf8
    Move-Item "$out.tmp" $out -Force; Remove-Item $r.FullName
  }
  Start-Sleep -Milliseconds 300
}
'stopped' | Out-File $log -Append -Encoding utf8
"""


class AdminHelper:
    """An elevated PowerShell that runs `powercfg /requests` when asked (a request file in its
    folder) and nothing else. It stops when the runner leaves a stop file, or after 8 hours."""

    def __init__(self, folder):
        self.folder, self.ready, self.error = folder, False, ""
        os.makedirs(folder, exist_ok=True)

    def start(self, timeout=180):
        script = os.path.join(self.folder, "helper.ps1")
        with open(script, "w", encoding="utf-8") as f:
            f.write(HELPER)
        r = subprocess.run(["powershell", "-NoProfile", "-Command",
                            "Start-Process powershell -Verb RunAs -WindowStyle Hidden -ArgumentList "
                            "'-NoProfile','-ExecutionPolicy','Bypass','-File','\"{}\"','-Dir','\"{}\"'".format(script, self.folder)],
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
        if r.returncode != 0:
            self.error = "the UAC prompt was declined or failed"
            return False
        log = os.path.join(self.folder, "helper.log")
        end = time.time() + timeout
        while time.time() < end:
            try:
                with open(log, encoding="utf-8-sig") as f:
                    if "elevated: True" in f.read():
                        self.ready = True
                        return True
            except OSError:
                pass
            time.sleep(0.5)
        self.error = "the helper didn't start within {} s".format(timeout)
        return False

    def requests(self, tag):
        """`powercfg /requests` as {section: [lines]}, e.g. {"DISPLAY": ["[PROCESS] …\\xreveal.exe"]}."""
        out = os.path.join(self.folder, "out-" + tag)
        open(os.path.join(self.folder, "req-" + tag), "w").close()
        end = time.time() + 30
        while not os.path.exists(out) and time.time() < end:
            time.sleep(0.2)
        try:
            with open(out, encoding="utf-8-sig", errors="replace") as f:
                text = f.read()
        except OSError:
            return {}
        sections, current = {}, None
        for line in text.splitlines():
            if re.match(r"^[A-Z]+:\s*$", line):
                current = line.strip().rstrip(":")
                sections[current] = []
            elif current and line.strip() and line.strip() != "None.":
                sections[current].append(line.strip())
        return sections

    def stop(self):
        open(os.path.join(self.folder, "stop"), "w").close()


# --- the machine

def facts(app, repo):
    script = r"""
$cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$name = if ([int]$cv.CurrentBuild -ge 22000) { $cv.ProductName -replace 'Windows 10', 'Windows 11' } else { $cv.ProductName }
Add-Type -AssemblyName System.Windows.Forms
[ordered]@{
  windows = "$name $($cv.DisplayVersion), build $($cv.CurrentBuild).$($cv.UBR)"
  cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name.Trim()
  gpu = (@(Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) (driver $($_.DriverVersion))" }) -join ', ')
  monitors = (@([System.Windows.Forms.Screen]::AllScreens | ForEach-Object { "$($_.Bounds.Width)x$($_.Bounds.Height)$(if ($_.Primary) {' (primary)'})" }) -join ', ')
  version = (Get-Item '__APP__').VersionInfo.ProductVersion
} | ConvertTo-Json -Compress
""".replace("__APP__", app.replace("'", "''"))
    try:
        out = json.loads(powershell(script))
    except ValueError:
        out = {}
    # The NVIDIA driver's own number (621.24) next to Windows' (32.0.16.2124), when nvidia-smi is there.
    try:
        r = subprocess.run(["nvidia-smi", "--query-gpu=driver_version", "--format=csv,noheader"], stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL, timeout=20, creationflags=NO_WINDOW)
        if r.returncode == 0 and r.stdout.strip():
            out["gpu"] = out.get("gpu", "") + "; NVIDIA driver " + r.stdout.decode().strip()
    except (OSError, subprocess.TimeoutExpired):
        pass
    r = subprocess.run(["git", "-C", repo, "rev-parse", "--short", "HEAD"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, creationflags=NO_WINDOW)
    out["commit"] = r.stdout.decode().strip()
    out["built"] = time.strftime("%Y-%m-%d %H:%M", time.localtime(os.path.getmtime(app)))
    out["monitors"] = (out.get("monitors") or "?").replace("x", "×")
    return out
