<p align="center">
  <img src="assets/icon/xreveal.svg" width="128" height="128" alt="xReveal's app icon: a purple rounded square with a light-violet XL">
</p>

<h1 align="center">xReveal</h1>

<p align="center">
  Play your console on your computer through a capture card, with almost no added delay.<br>
  A small, fast viewer for <b>Windows</b> and <b>macOS</b>, written in Rust.
</p>

<p align="center">
  <a href="https://github.com/pwn233/xReveal/releases/latest">Download</a> ·
  <a href="#measured-performance">Performance</a> ·
  <a href="#keys">Keys</a> ·
  <a href="docs/spec/v1.md">Spec</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

---

xReveal shows one capture card full-screen or in a window, and plays its sound, so you can play a PS5,
Switch or any HDMI source on your computer's screen. It does that and nothing else: no recording, no
streaming, no scenes. That keeps it light. It uses under 1.5% of the CPU and adds about 3.5 ms
between a frame arriving and it reaching the screen.

## Features

- **Low latency:** each frame is drawn on its own GPU surface the moment it arrives, with vsync on
  (Direct3D 11 on Windows, Metal on macOS). Nothing is buffered unless you ask for it.
- **Any shape of screen:** **Fit**, **Stretch**, **Crop** or **Smart stretch**, which keeps the
  middle of the picture in proportion and stretches the sides, to any target ratio.
- **Picture controls:** brightness, contrast, saturation, gamma and hue, colour range and colour space,
  with bicubic scaling.
- **The card's own sound,** paired with the card automatically, with volume, mute and an A/V sync
  offset to line sound up with the picture.
- **Remembers your setup:** the card, its Video format, window mode, monitor, picture and sound
  settings come back the next time you open it.
- **Settings in a drawer** that slides in from the side (**Tab**) and works from the keyboard like a TV
  menu, so you can change things without reaching for the mouse.
- **Handles the real world:** an unplugged card comes back by itself when it's plugged in again,
  another app holding the card is named, no signal and a blank picture are told apart, and the display
  stays awake while you play with a controller.
- **Performance box** (**F3**): latency, frame rate, dropped frames and the format on screen.
- **Updates in place:** a button in the drawer shows when a new version is out, downloads it, checks
  its checksum and restarts into it.

## Measured performance

Measured with the PS5 through the Reference card (a MacroSilicon MS2131, USB 2) at 1080p50, the
performance box on, in the verification runs before v0.1.0. The full results are in
[#227](https://github.com/pwn233/xReveal/issues/227) (Windows) and
[#220](https://github.com/pwn233/xReveal/issues/220) (macOS); the budgets and how each number is read
are in [spec §4](docs/spec/v1.md#4-performance-budgets-10-20).

| | Windows | macOS | Budget |
|---|---|---|---|
| **Added latency** (frame arrives → on screen), median | 3.5 ms | 5.0 ms windowed, 2.4 ms fullscreen | ≤ 8.3 ms (half a frame) |
| **CPU**, share of the whole machine | 0.3% | 1.1% windowed, 1.4% fullscreen | ≤ 5% |
| **GPU** | 1.9% windowed, 2.5% fullscreen | 6.8% windowed, 7.0% fullscreen | ≤ 10% |
| **Memory** | 32 MB, ~43 MB after using the drawer | 170 MB windowed, 194 MB fullscreen | Windows ≤ 60 MB windowed, ≤ 40 MB fullscreen; macOS ≤ 290 / 250 MB |
| **Launch → live picture**, median | 458 ms | 355 ms | ≤ 1 s |
| **Frames on screen** | 50.0 of 50 fps | 50.0 of 50 fps | ≥ 95% |
| **Picture back after sleep** | 1.8 s | 5.4 s | ≤ 10 s |
| **Picture back after replugging the card** | 5.8 s ¹ | 1.0 s | Windows ≤ 7 s, macOS ≤ 5 s |

The machines: a desktop PC (Ryzen 7 5800X, RTX 3060 Ti, Windows 11, a 3440×1440 monitor) and a
14" MacBook Pro (M3, macOS 26, its built-in screen).

- **Memory is counted differently on each OS.** Windows' figure is Task Manager's Memory, which leaves
  out GPU memory (89 MB windowed, 225 MB fullscreen, counted separately). macOS's footprint includes
  the window's GPU surfaces, which is most of it.
- ¹ Windows itself takes about 5 s to open this card after it's plugged back in, with or without
  xReveal running ([#238](https://github.com/pwn233/xReveal/issues/238)). The window keeps working
  meanwhile.

## Install

Download the latest release from [GitHub Releases](https://github.com/pwn233/xReveal/releases/latest).
xReveal isn't signed with a paid certificate yet, so each OS asks you to confirm it once.

**macOS** (Apple silicon, macOS 12 or later): paste this into Terminal:
```sh
curl -fsSL https://raw.githubusercontent.com/pwn233/xReveal/main/scripts/install.sh | bash
```
It downloads the latest release, checks it against the release's checksums and signature, puts it in
Applications, and opens it, with no "Apple could not verify" warning: macOS only shows that for apps
downloaded through a browser. Run it again any time to reinstall. Allow Camera and Microphone when
xReveal asks: macOS treats a capture card as a camera, and its sound as a microphone. You can skip the
sound and play without it.

Or download it yourself: open `xReveal-…-macos-arm64.dmg` and drag xReveal into Applications, or
unzip the `.zip`. The first time you open it, macOS says it can't check the app:
1. Click **Done** (or Cancel).
2. Open **System Settings › Privacy & Security**, scroll down, and click **Open Anyway** next to xReveal.
3. Confirm with **Open**, then allow Camera and Microphone as above.

Or, instead of steps 1–3, run `xattr -dr com.apple.quarantine /Applications/xReveal.app` in Terminal.

Every release is signed with the same certificate, so updates keep your Camera and Microphone access.

**Windows** (64-bit): run `xReveal-…-windows-x64-setup.exe`. It installs for you only, without admin,
into `%LOCALAPPDATA%\Programs\xReveal`, and adds xReveal to the Start menu. Or unzip the portable `.zip`
and run `xreveal.exe` from anywhere.
- **SmartScreen** says "Windows protected your PC": click **More info**, then **Run anyway**.
- **Smart App Control** (on new Windows 11 installs) blocks unsigned apps outright and has no
  "run anyway". xReveal can't run while it's on. Turning it off is a one-way switch in Windows Security
  › App & browser control, so decide carefully.
- **Camera access for desktop apps** must be on (Settings › Privacy & security › Camera). If it's off,
  xReveal says so.

## Keys

| Key | What it does |
|---|---|
| **Tab**, or right-click the picture | Opens or closes the settings drawer |
| **↑ ↓** / **← →** (drawer open) | Move between settings / change the one highlighted. **Shift+← →** moves a slider 10 steps |
| **Enter** or **Space** | Presses a button or flips a switch |
| **Esc** | Closes the drawer |
| **F11** (macOS also **Ctrl+Cmd+F**) | Fullscreen on and off |
| **F3** | The performance box |
| **Cmd+Q** / **Alt+F4** | Quit |

## Capture cards

- **Should work:** any capture card that needs no driver (UVC/UAC), on both OSes. Every capture device
  your OS lists is offered, so you can try any of them.
- **Best effort:** cards that need their own driver (PCIe, older USB cards) on Windows. Most of them
  can't work on macOS.
- **Tested with:** the Onten card (MacroSilicon MS2131, `345f:2131`), at 1080p50 and 720p60.

If a card misbehaves, `xreveal --report` (in a Windows terminal, `xreveal.exe --report`) lists every
capture device with its formats and IDs, captures 5 s from each to see what it really delivers, and
lists the sound devices. It prints the report and saves `xreveal-report.txt`, ready to paste into an
[issue](https://github.com/pwn233/xReveal/issues).

## Privacy

- **Nothing about you or your play leaves your computer.** Your settings stay in `setup.toml` in your
  user folder.
- **Once a day xReveal asks GitHub whether there's a newer version.** It sends nothing else, and you
  can turn it off in Interface › **Check for updates**. An update downloads only when you press the
  button.
- **After a crash,** xReveal can open a pre-filled GitHub issue in your browser for you to read and
  send. Nothing is sent by itself.

## Not in v1

Recording and streaming, more than one source on screen, HDR, Linux, and Intel Macs. See
[spec §1](docs/spec/v1.md#1-scope).

---

## Building from source

- **Rust 1.93 or newer.** `rust-toolchain.toml` pins the version, and rustup installs it on the first
  build.
- **macOS:** full Xcode (GPUI compiles its Metal shaders at build time with `xcrun metal`).
- **Windows:** Visual Studio Build Tools with the Windows SDK (release builds use its `fxc.exe`).
- **Checking the Windows build from a Mac:** `brew install llvm` (for `llvm-rc`).

The UI is built with [GPUI Kit](https://gpui-kit.com), which bundles [GPUI](https://www.gpui.rs/) (Zed's
GPU-accelerated UI framework) and the `gpui-component` library. What v1 does and how:
[`docs/spec/v1.md`](docs/spec/v1.md). Terms: [`GLOSSARY.md`](GLOSSARY.md). Architecture decisions:
[`docs/adr/`](docs/adr/).

### Run

```sh
cargo run --release
```

**On macOS, capture needs an app bundle.** macOS grants camera and microphone access to the app that
launches xReveal, and kills it on its first capture if that app doesn't declare why it needs them.
`scripts/dev-app.sh` builds xReveal, wraps it in a minimal `xReveal.app` with those declarations, signs
it and launches it with `open`:

```sh
scripts/dev-app.sh            # debug build
scripts/dev-app.sh --release
```

Sign with an Apple Development identity so macOS remembers the permission across rebuilds: in
Xcode › Settings › Accounts add your Apple ID (a free Personal Team is enough), then Manage
Certificates › + › Apple Development. Without one the script ad-hoc signs and macOS may ask again
after each build. `XREVEAL_SIGN_IDENTITY` picks a specific identity.

### Develop

[bacon](https://dystroy.org/bacon/) rebuilds and relaunches xReveal every time you save
(`cargo install bacon --locked` once, then `bacon`). While it runs, press `c` for clippy, `t` for
tests, `r` to go back to run, and `q` to quit.

Windows code can be type-checked and linted from a Mac; CI builds and tests it on Windows:

```sh
scripts/check-win.sh                  # clippy for x86_64-pc-windows-msvc
scripts/check-win.sh -- -D warnings   # as strict as CI
```

`bacon check-win` runs the same thing on every save.

### Verify

`scripts/verify/` holds the verification cards' runner (`card.py`, one for both OSes), the samplers
and the driver that scripts xReveal through its control channel (`XREVEAL_DRIVE=1`). How to run them:
[`scripts/verify/README.md`](scripts/verify/README.md).

### Layout

| Path | What's there |
|---|---|
| `src/app.rs` | The `XReveal` root view: screens, signal states, keys and the window |
| `src/drawer.rs`, `src/drawer/` | The settings drawer and its keyboard navigation |
| `src/video/` | Frame timing, the picture's layout and shader parameters, the MJPEG decoder |
| `src/audio/` | The card's sound: pairing, the echo guard, the ring buffer, the output stream |
| `src/platform/macos/`, `src/platform/windows/` | Capture, rendering and OS services per OS |
| `src/setup.rs` | The Remembered setup (`setup.toml`) |
| `src/update.rs`, `src/crash.rs` | The update check, and the crash log and next-launch note |
| `scripts/` | `dev-app.sh`, `check-win.sh`, the packaging scripts and `verify/` |
| `packaging/` | The macOS `Info.plist` and icon, the Windows installer, icon and version resource |
| `.github/workflows/` | CI on macOS and Windows for every PR, and the release workflow |

### Make a release

1. Set the version in `Cargo.toml` and give it a `## x.y.z` section in `CHANGELOG.md`, on `main`.
2. In GitHub, open [Actions › Release](https://github.com/pwn233/xReveal/actions/workflows/release.yml)
   › **Run workflow**. Enter the tag (`v1.0.0`), type `RELEASE` in the confirmation box, and click
   **Run workflow**. From a terminal:
   `gh workflow run release.yml -f tag=v1.0.0 -f confirm=RELEASE`.

The workflow checks the tag isn't released yet and matches `Cargo.toml`. A tag that doesn't exist yet
is created on the branch the run starts from (`main` by default); a tag you pushed yourself is built
as it is. It then builds the `.dmg`, the macOS `.zip`, the Windows installer and the Windows `.zip`
([`.github/workflows/release.yml`](.github/workflows/release.yml)) and attaches them to a GitHub
Release with that version's `CHANGELOG.md` section as its notes, plus `SHA256SUMS`. Locally:
`scripts/package-macos.sh` or `scripts/package-windows.ps1` (output in `dist/`).

**Draft** (a checkbox on the form; `-f draft=true` from a terminal): the release is saved unpublished,
its notes prefilled with the `CHANGELOG.md` lines and, under them, GitHub's list of the pull requests
merged since the last release. Edit them on the [Releases](https://github.com/pwn233/xReveal/releases)
page and press **Publish release**. The app's update tip shows only the notes' `- ` lines, so keep
those for people using xReveal; the generated list uses `* `.

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT licence](LICENSE-MIT)
at your option.
