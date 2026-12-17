# Research: Veyra dry-lab automation surface, and design intel for our frame-generation prototype

Tickets: [#300](https://github.com/pwn233/xReveal/issues/300) (side-by-side vs Veyra) and
[#302](https://github.com/pwn233/xReveal/issues/302) (our own frame-generation prototype).
Researched 2026-12-17 against `Likely7/Veyra-NRVideo` `main` (v2.2.5) — read as a shallow
clone of the public repo, cross-checked against the extracted portable package at
`Veyra-2.2.5-NVIDIA-win64-portable/` (v2.2.5 docs match).

**License posture: Veyra is GPL-3.0. Everything below is ideas, architecture, numbers and
facts only; no Veyra code is copied into xReveal. Short quoted line formats are for
identification.** All Chinese content is my translation.

Prior findings: [`veyra-fg-options.md`](veyra-fg-options.md) on `research/veyra-fg-options`
(backends, pacing doctrine, DisplayLockedPacing, quality ideas, install warnings) — this
note covers new ground and cites it as "prior findings" where relevant.

---

## PART A — Automation surface

### A1. Settings persistence

**Directory layout.** The portable package is a version directory: root holds
`Veyra.exe` (launcher), `portable-package.txt` (the managed-layout marker),
`current-version.txt`, and `app/` with the real binaries (`veyra_qml_ui.exe`,
`veyra_frame_analyzer.exe`, `veyra_update_worker.exe`)
(`include/veyra/base/PortableLayout.h`; confirmed by listing the local package).
- User data: `<portable-root>/runtime_local/user-data-2.0.0/` —
  `userDataDirectory()` = managed root + `runtime_local`
  (`src/base/RuntimePaths.cpp:47-51`), and the QML data dir is `user-data-2.0.0`
  under it (`apps/veyra-qml/main.cpp:690-691`). `--data-dir <path>` overrides it,
  `--import-1.4.4-data <path>` migrates legacy files (`main.cpp:697-701`;
  `src/ui/QmlDataDirectory.cpp` lists the legacy names: `presets.v1`, `last-applied.v1`,
  `veyra.ini`, …).
- Logs: `<portable-root>/logs/` (`RuntimePaths.cpp:52-55`).

**Files in the data dir** (construction sites: `src/ui/PlayerUiFacade.cpp:101-103,396-398`;
`src/ui/QmlPlayerBridge.cpp:102`; `src/ui/QmlPlayerBridge_p.h:873`;
`src/engine/PresetLibrary.cpp:233-240,1585+`):

| file | format | holds |
|---|---|---|
| `chain-session.v1` | text, magic `VEYRA_CHAIN_SESSION <version>` (v1–29), positional quoted fields, ≤2 MiB, corrupt file is refused overwrite | the current effect chain incl. **all FG settings** |
| `chain-session.v1.*` sidecars | same text format, one per feature (`.fg-options`, `.vfg`, `.output-controls`, `.auto-fg`, `.compact`, `.hdr-output`, …) | feature-split state; newest full session may live in `.vfg`/`.compact` |
| `qml-preferences.v1.json` | JSON, UTF-8, Qt-indented, atomic via `QSaveFile` | UI-level prefs incl. the FG mirrors listed below |
| `ui-session.v1` | text, `VEYRA_UI_SESSION 1` | recents (8), last capture session, reduced-motion, default page |
| `presets.v1` / `user-presets.v1` / `nr-presets.v1` | text, `VEYRA_PRESET_LIBRARY <version>` | presets (FG fields per entry: multiplier, backend id, vfgQuality, …) |
| `playlist.v1.json`, `capture-preferences.v1`, `ui-preferences.v1`, `last-applied.v1` | JSON/text | playlist; capture device/format/preset; misc |

**Load/save semantics** (decides how a harness must apply settings):
- Read **once at startup**: prefs `loadPrefs()` (`QmlPlayerBridge_p.h:877-897`) and chain
  session `loadChainSession()` (`QmlPlayerBridge.cpp:240`). **No file watcher.** External
  edits only take effect on next launch — an unverified-but-code-clear inference.
- Writes are debounced after UI changes: session save 300 ms, prefs save 500 ms
  (`QmlPlayerBridge.cpp:529-548`). Save is atomic (temp file + `MoveFileExW REPLACE`;
  `QSaveFile` for JSON).
- An unreadable/damaged prefs file is kept and **saving is disabled for the session** so
  defaults never clobber it (`prefsUnreadable`, `QmlPlayerBridge_p.h:874-890`).

**Exact keys for the requested settings:**

In `qml-preferences.v1.json` (enumerated from `prefs[QStringLiteral(...)]` writes across
`src/ui`; the FG mirrors are set in `src/ui/bridge/FrameGeneration.cpp:253-267,443-455`):
- `fgSmooth` (bool; enforced-off at runtime unless content is the 60→30 smart-compat mode)
- `vfgFlowResolution` (uint, Medium tier: 540/720/864/1080), `vfgHighFlowResolution`
  (High tier: 540/480/448/416/384) — defaults 540 (`include/veyra/engine/EnhancementSettings.h:84-87,574-575`)
- `vfgAutoRegulate` (bool, default **false**), `vfgPerfOptimized` (bool, default **true**)
- `fgAntiFlicker` (bool, default **false**), `fgBorderGuard` (default false),
  `fgAdaptive` (default false), `pacingRepair`, `computeFgMemory`, `dlssgPerformance`
- display sync: `presentation` object → `{lowQueue: bool, nvidiaLowLatency: int,
  display: int, outputRate: int, customFps: double, vrr: bool, latencyProfile: int}`;
  `display` 0=Tearing 1=Vsync **2=Automatic** (`include/veyra/engine/PresentationSettings.h:11`;
  read-back `QmlPlayerBridge.cpp:513-517`). Automatic on a fixed-refresh panel is what
  arms display-locked pacing (prior findings §3).
- `contentRate` (int; 5 = `Capture60To30` smart-compat dedup), `lastSource`,
  `lastSourceExtent`, `lastWindow`, `autoResume`, `startFullscreen`, `hudLock`,
  `dynamicHud`, `hudProtect`, `hudAllEffects`, `edgeAegis`, `audioSync`, `audioOffsetMs`.

In `chain-session.v1` (positional text, not key-value — encode/decode
`src/engine/PresetLibrary.cpp:1385-1506`): FG on/off is the **multiplier** (1 = off;
`EnhancementSettings.h:567` default 1), backend is an int of
`FrameGenerationBackend {Dlss=0, XeSS=1, Fsr=2, Fsr4=3, Vfg=4, Anr=5, AmdFrc=6, Rife=7,
AmdVfg=8}` (`EnhancementSettings.h:54`), multiplier choices {1..8} for VFG
(`kVfgMultiplierChoices`, `EnhancementSettings.h:77`), `vfgQuality` 0=Low 1=Medium
(default) 2=High, 3–5 mixed (`EnhancementSettings.h:84,569-570`).

Practical recipe (my inference): don't hand-edit the positional `chain-session.v1`;
configure once by hand into a golden data dir, then copy that directory per run and pass
`--data-dir <copy>` on launch. That reproduces exact settings without parsing the format.

### A2. Launch surface

Entry point `apps/veyra-qml/main.cpp` (1,862 lines). Flags parsed at `main.cpp:690-719`
(core) and `main.cpp:1147-1245` (test/UI harness flags):

- `[<media-path-or-url>]` positional: local file, UNC, `http(s)://`, `rtsp://`, `rtp://`,
  `udp://`, or `veyra://play?url=...` (`docs/CLI_AND_IPC_PROTOCOL.md` §1). **Yes, a video
  file can be opened at launch.**
- `--start-position <sec>`, `--subtitle <path>`, `--ipc-name <name>` (env
  `VEYRA_IPC_NAME`), `--data-dir <path>`, `--import-1.4.4-data <path>`.
- `--exit-after <ms>` — **clean programmatic quit**: after N ms it closes the window via
  the same teardown path as a user close, so the log is complete
  (`main.cpp:1384-1391`; the in-file comment explains hard-kills lose the last 64 KB
  log buffer). Window close also flushes the logger explicitly before quit
  (`main.cpp:1364-1375`). There is no IPC `quit` command.
- `--diagnostic-trace <dir>` + `--diagnostic-seconds <N>` (default 180) — **starts the
  perf-diagnostics recorder from the command line** (`main.cpp:1226-1231,1377-1382`).
- `--obs-game-capture`, `--overlay-compat-restart` (integration modes).
- Test-harness flags: `--page`, `--tab <quality|fg|color|audio|display>`,
  `--dialog <capture|ps5|screen|subtitle|audio|save|manage|tonode>`, `--aspect`,
  `--menu`, `--dock-pinned`, `--tip`, `--size WxH`, `--reduced-motion`,
  `--slow-animations`, `--full-bar`, `--full-debug`, `--video-probe hidden`,
  `--motion-probe` (`main.cpp:1147-1164` comment block) — built for UI screenshotting.
- Internal: `--portable-update-probe`, `--export-worker <handle>`.

**Single instance**: a second launch with a media target forwards `open` over the IPC
pipe and exits 0 (`main.cpp:721-728`; protocol doc §1). **Auto-resume**: at startup the
bridge can reopen the last source, gated by the `autoResume`/`startFullscreen` prefs
(`main.cpp:1615`; `main.cpp:553`) — set `autoResume=false` in a harness for determinism
(inference from the call sites).

**Window**: title is `"Veyra " + version` (`qml/Veyra/Main.qml:34`) — e.g. "Veyra 2.2.5".
For automated capture, find the window by process (`veyra_qml_ui.exe`; the root
`Veyra.exe` is just the launcher — `PortableLayout.h` `playerName`/`launcherName`).
Qt generates its Win32 class name, so PID-matching is the robust route (inference).

**IPC** (`docs/CLI_AND_IPC_PROTOCOL.md` §2–3): NDJSON over
`\\.\pipe\veyra-qml-ipc` (64 KiB lines, ≤16 clients): `ping`, `open` (path +
`startPositionSec` + `subtitlePath` + `activate`), `pause`, `resume`, `toggle_pause`,
`stop`, `seek`, `status` (state/path/position/duration/ended/playlist), `playlist_set`,
`playlist_append`, `playlist_clear`, `playlist_next`, `playlist_prev`. **No frame-
generation or settings commands** — for #300, settings must be baked into the data dir
before launch (inference from the protocol surface).

### A3. Logs

**Location**: `%VEYRA_LOG_FILE%` override, else `<portable-root>/logs/veyra-qml.log`
(`main.cpp:780-786`). Rotation: at open if >16 MB the old file moves to
`veyra-qml.old.log`; a running session rotates at 64 MB; if the primary file is held by
another instance it falls back to `veyra-qml-<pid>.log` (`main.cpp:788-812`). Worker
logs: `logs/export-worker-<pid>.log` (`src/engine/ExportJobManager.cpp:182`),
`logs/fg-probe-<pid>.log` (the backend compatibility probe child process,
`src/engine/FgCompatibilityProbe.cpp:42`).

**Line format**: `<ISO-8601 UTC ms> t=<win32-tid> [LEVEL] [component] message`
(`src/base/Log.cpp:44-49,210-213`); levels TRACE/INFO/WARN/ERROR; writer is async with a
64 KB buffer (flush on close/quit). Warn/Error lines are auto-fingerprinted (HRESULT,
SEH, NVOF, NGX codes extracted by precompiled regexes, `Log.cpp:216-237`).

**Representative lines** (verbatim format strings, my ellipses):

- Cadence / 送显 (per ~1 s, `src/engine/VideoPresenter.cpp:1325-1336`):
  `[display-latency] presentToScanoutP50Ms=8.000 presentToScanoutP95Ms=9.000 presentToScanoutMaxMs=10.000 samples=60 replacedAtLeast=0 compositionMode=2 refreshHz=60.000 vrrCapable=false vrrActive=false displayedFps=59.95 scanoutDrops=0 scanoutRepeats=0 (DXGI frame statistics; …)`
- Display-lock state (1/s, `src/engine/EngineController.cpp:6507-6518`):
  `[display-lock] revision=1 refreshHz=60.000 latchMs=2.000 virtual=false nearInt=true anchored=true allowanceMs=0.50 graphLeadMs=0.80 frames=60 meanAdvanceMs=12.00 held=1 repeat=0 behind=0 tooLate=0 dropped=0 missed=0`
- Optional per-frame sample (`EngineController.cpp:6484-6490`):
  `[display-lock-sample] source=… subframe=… target=… release=… latest=… deadline=… call=… return=… prepared=… preblitReady=… kind=… graphLeadMs=…`
  and scanout confirmation `[display-lock-confirmed] nextSource=… shownVblank=…` (`:6255`).
- FG admission summary (`EngineController.cpp:7040,7067,6160-6161`):
  `[fg-validity] revision=… candidate=… valid=… invalid=… providerDisabled=… contentPolicy=… sourceTransportFps=30.0 backend=vfg` — this is the fps/cadence pair to parse;
  `[fg-reasons] admitted=… warmup=… … anchorResets=…` (session totals incl. scene-cut reseeds);
  `[fg-deadline]` / `[fg-drops]` per-frame deadline verdicts; `[fg-step-down]` ladder state.
- fgSmooth (`EngineController.cpp:5842`): `[fg-smooth] promoted3x=30 fallback2x=0 phaseOffsetMs=16.67 safeCapMs=62.50`
- Backend init success (`src/pipeline/VfgBackend.cpp:873,883`):
  `[vfg] compatibility=SM86-experimental compute=8.6 medFlowRes=540p highFlowRes=540p` /
  `[vfg] SDK version=0x… LUID=… compute=8.6 size=1920x1080 multiplier=2 quality=1 models=… shotChange=1 async=1`;
  DirectML edition (`src/pipeline/VfgAmdDmlBackend.cpp:335,1270,1329`):
  `[amd-vfg] DirectML/ORT runtime loaded dml=… ort=… ver=…` /
  `[amd-vfg] loaded FGX_Medium weights & built N hybrid ONNX graphs for WxH flow=540p (pad=…)` /
  `[amd-vfg] compiled 11 DirectML sessions; creating 5 HLSL compute pipelines`.
  Failures are `log::warn` under the same tags plus a UI disable-with-reason (prior
  findings §2). Budget probes: `[fg-probe] backend=… revision=… fullTierProbe=passed|failed … retryInMs=…`
  (`EngineController.cpp:2459-2557`).

**Shipped analysis tooling** — the package bundles `veyra_frame_analyzer.exe`; the app's
perf diagnostics (`--diagnostic-trace`) records a raw package (`events.json`,
`snapshot.json`, telemetry CSV, log copy) and the analyzer emits `report.json` +
`SUMMARY.md` (`src/ui/PerfDiagnostics.cpp:34,397,511-562`). The analyzer even parses
`[display-lock]`/`[display-latency]` log lines as a fallback when scanout telemetry lacks
columns (`src/diagnostics/FrameAnalysis.cpp:1256-1264`; unit test shows the exact
fallback in `tests/unit/FrameAnalysisTests.cpp:461-489`). For #300 this gives a
ready-made per-run report we can diff across Veyra settings.

### A4. Input sources

- **(a) Plain video file** — yes: `MediaFileSource`, opened via CLI positional, IPC
  `open`, or auto-resume. This is the cleanest way to feed *identical* footage to Veyra
  and xReveal.
- **(b) DirectShow capture device** — yes: `CaptureCardSource` (generic DirectShow with
  SampleGrabber) plus vendor paths for Magewell (`src/source/MagewellCapture.cpp`),
  Blackmagic DeckLink (native mode behind the `blackmagicNativeCapture` pref;
  `src/source/DeckLinkCapture.cpp`), Elgato HDR control, AVerMedia audio carrier.
  Device/format/fps/color persist in `capture-preferences.v1` (via
  `persistCaptureSelection`, `QmlPlayerBridge_p.h:934-948`).
- **(c) OBS virtual camera** — yes, as an ordinary DirectShow device: the device list
  enumerates virtual cameras and tags them `virtual: true` (software moniker, no `\\?\`
  kernel device path — `src/ui/bridge/Capture.cpp:153-157` explicitly names "OBS, Veyra's
  own, live-streaming tools"). Only the one-click adapt flow *filters them out* by design
  (`docs/AUTO_CONFIG_2026-11-29.md`: "only real capture cards"). Selecting one in the
  normal capture dialog should feed Veyra from OBS (my inference from the enumeration
  code; not run by us).
- **(d) Its own capture/record path** — recording (MP4, keyframe-aligned), instant replay
  buffer and screenshots are exposed over a **local HTTP control API**, opt-in per launch
  under Settings→Playback ("allow local control"), new Bearer token per enable:
  `GET http://127.0.0.1:18765/control/state`, `POST /control/screenshot`,
  `POST /control/record/start`, `POST /control/record/stop`,
  `POST /control/replay/save`; 202 = accepted async, rate limits 250/300 ms
  (`docs/LOCAL_CAPTURE_CONTROL.md`). That is the automation hook for grabbing Veyra's
  output frames for scoring.
- **Output side (bonus, decides the feed architecture)**: Veyra can *publish* its
  processed frames as a standard DirectShow virtual camera ("Veyra Virtual Camera",
  SDR NV12 BT.709 limited; HDR tone-mapped at the output boundary; 4-slot GPU async
  readback into a 6-frame protocol-2 shared ring; cadence auto-follows the consumer;
  `virtualCameraFps` pref 0–120; optional subtitle/HUD inclusion; per-user registry with
  an optional admin system-wide installer) (`docs/VIRTUAL_CAMERA_PLAN_2026-11-17.md`;
  `src/virtualcam/`; `src/ui/bridge/Preferences.cpp:407-415`). Documented limitation:
  generated frames from provider-owned-presentation backends (XeSS) never reach this
  output. One caveat for the side-by-side: file playback does **not** exercise the live
  paths — `fgSmooth` and the 60→30 dedup ladder are gated to live capture-card streams
  (`VFG_SMOOTH_2026-12-06.md` §1.1 "cardTiming"; `EnhancementSettings.h:796-797`), so a
  capture-path comparison is required for those features specifically.

### A5. RIFE runtime download

Everything in `src/ui/bridge/RifeDownload.cpp:10-76` (URLs, byte sizes, SHA-256 per
member; extracted with bsdtar from the official upstream packages):

| destination dir | source URL | bytes (download) | extracted member |
|---|---|---|---|
| `ort-1.24.4/` | `https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.24.4/…nupkg` | 12,458,649 | `onnxruntime.dll` (SHA `e7ee…ff40`), `onnxruntime_providers_shared.dll` |
| `dml-1.15.4/` | `https://api.nuget.org/v3-flatcontainer/microsoft.ai.directml/1.15.4/…nupkg` | 202,292,617 | `DirectML.dll` (SHA `9c9e…a1e1`) |
| `rife-v4.26/` | `https://github.com/AmusementClub/vs-mlrt/releases/download/external-models/rife_v4.26.7z` (fallback mirror `gh-proxy.com/…`) | 19,591,599 | `rife_v4.26.onnx` (SHA `af25…b661`, 22,748,049 B) |
| `rife-v4.22_lite/` | `…/rife_v4.22_lite.7z` (+ mirror) | 16,745,789 | `rife_v4.22_lite.onnx` (SHA `2a1e…0acc`, 19,539,632 B) |

- Lands under **`<user-data-root>/components/rife/<destination>/`**
  (`gfx::RifeDmlBackend::downloadRoot()`, `include/veyra/gfx/RifeDmlBackend.h:27-30`;
  the bundled alternative is `<app>/runtime/rife/`). ~251 MB downloaded, ~78 MB on disk.
- **Pre-placement works**: availability is "file checks only" (same header comment) —
  each `ModelAsset` has `verifyExisting: true` and is validated by member filename +
  size + SHA-256. Placing the four extracted files at the exact paths above before first
  launch should mark RIFE available with no in-app download (my inference from
  `verifyExisting` + the "file checks only" comment; not run by us).

---

## PART B — Design intel for xReveal's FG prototype (#302)

Context reminder: our engine is a half-res luma-pyramid block-matching flow + two-way
warp/blend; planned tiers Blend/Flow/Fine-motion and a Fast/Balanced/Best axis.

### B6. Anti-flicker passes (`fgAntiFlicker`, default off)

One GPU pass class, `src/pipeline/FgAntiFlicker.{h,cpp}` + three HLSL shaders; applies to
every in-graph FG backend (VFG/DLSS/FSR/ANR/AMF/RIFE; not present-sink XeSS) across
SDR sRGB, scRGB FP16 and HDR10 PQ (`FgAntiFlicker.h:10-16`). Runs *after* FG on each
generated frame; per-slot disable-flag buffers + an optional GPU predication hook let a
frame skip it (`compose(..., predicationBuffer, disableFlag)`, `FgAntiFlicker.h:44-48`).

- **Pass 0, once per real frame** (`shaders/FgAntiFlickerReduceReal.hlsl`): reduce the
  real frame into a 1/16 grid (one `R16G16_FLOAT` texel per 16×16 block): x = mean
  **physical linear** luminance (PQ decoded to nits; scRGB 1.0=80 nits; SDR linearized),
  y = mean encoded abs-diff against the previous real frame — a coarse **motion proxy**
  that costs nothing per generated frame. A reset flag covers first-frame/scene reset.
- **Pass 1, per generated frame** (`FgAntiFlickerUsmReduce.hlsl`): motion-gated unsharp
  mask — 3×3 cross neighborhood, strength 0.80, amount scaled by
  `smoothstep(0.004, 0.020)` of the tile motion; the USM result is **clamped to the
  [min, max] of the 4 neighbors + center**, so ringing/halos are structurally impossible;
  bit-exact identity when the gate ≈ 0. Simultaneously reduces post-USM luma into the
  grid (`genLow`).
- **Pass 2, per generated frame** (`FgAntiFlickerConserve.hlsl`): linear-light
  conservation. Blending in sRGB/PQ darkens (Jensen's inequality) — foliage shimmer and
  "blur pumping". Compensation: target `lerp(lowA, lowB, interpT)`, then a safety pull:
  an `agree` factor (`1 − |lowA−lowB|/target · 1.75`) drags the target down to
  `min(lowA, lowB)` when A and B disagree — so fast pans, fades and scene cuts get
  **zero overshoot** by construction. Gain = target/genLow clamped [1, 1.35], gated by
  motion and a darkness floor (near-black untouched), applied as a scalar gain in linear
  RGB (hue/chromaticity exact), per-pixel capped to avoid clipping, bit-exact when ≤1.0001.
- Cost accounting: VRAM = one full-size scratch + three tiny grid textures
  (`estimatedVramBytes`, `FgAntiFlicker.cpp:34-40`). No per-pass ms numbers published for
  this feature (honesty note); the same-scale HudLock pass measured **0.231 ms @1080p /
  1.147 ms @4K** (`VFG_SMOOTH_2026-12-06.md` §6.5) as an upper-bound prior.

**Translation to our compute shaders (algorithmic, our own code):** we already build a
half-res luma pyramid per game frame — add a 16×16-block reduction of (linear luma,
abs-diff vs previous frame) as a tiny R16G16F side texture; on Fine-motion generated
frames run (1) the neighbor-clamped USM gated by the motion channel (kills blur pumping),
then (2) the Jensen compensation with the `min(A,B)` safety bound. The safety bound is
the key idea — it makes the pass cut/fade-safe without any explicit cut signal. Two extra
small-texture fetches per pixel; negligible bandwidth.

### B7. Flow-resolution ladder

- Valid values (`EnhancementSettings.h:84-87`): Medium/mixed tiers **540/720/864/1080**
  (native `FGX_LARGE_FLOW_RESOLUTION`); High tier **540/480/448/416/384**; default 540.
  AMD's separate `amdVfgFlowResolution` key follows the same set.
- Measured per-step GPU cost (RTX 5070, Flash-LDS fused Medium perf edition,
  `docs/AMD_VFG_DML_2026-12-02.md` §4.2, 10 warmup + 15 timed runs), pair cost per
  generated frame set:
  - 1080p@540p: 2X 4.03–4.32 ms · 3X 5.66–5.85 ms · 4X 6.93–7.19 ms
  - 1080p@720p 3X: 6.87–8.91 ms (vs 540p: +21–57% for +78% flow area)
  - 4K@540p 3X: 7.32–7.53 ms · 4K@720p 3X: 10.70–10.74 ms · 4K@864p 3X: 13.94–14.30 ms
  - High tier 540p 3X: 20.1–20.8 ms (1080p) / 19.3–21.8 ms (4K) — ≈3.4× Medium at the
    same flow resolution. Native CUDA comparators: Medium 3X 1080p@540p 7.26–7.48 ms;
    High 3X 37.6–38.8 ms.
  - Quality scale of the knob (§4.1): DML-vs-CUDA implementation noise is 46–54 dB PSNR,
    while the High-vs-Medium *model* difference is 26.94 dB, and 540p→720p Medium moves
    PSNR only 53.89→53.99 dB. **Tier choice dominates; flow resolution within a tier is
    nearly free quality-wise but a real cost lever** — exactly the shape we want for
    Fast/Balanced/Best.
- Downgrade ladder ordering (`src/ui/bridge/FrameGeneration.cpp:669-800`,
  `fgDowngradeLabel`/`applyFgDowngrade`; trigger `fgOverBudget()` = running live +
  multiplier>1 + schedule-limited history or the "insufficient performance" run action,
  `:647-653`), applied live with a toast per step:
  1. VFG High, multiplier>2 → **Mixed** tier; else High→**Medium** (skipping Medium for
     the Ada fault → Low).
  2. Medium tier: flow resolution down to 540p first; then multiplier steps 8→6→4→3→2
     (`next = mult>6 ? 6 : mult>4 ? 4 : mult-1`); then → Low.
  3. High-tier flow on AMD: 480p → tier drop → multiplier → 384p (i.e. flow-res is both
     the first and the last rung, wrapped around tier/multiplier).
  4. Non-VFG backends: multiplier down (cap 4); DLSS → enable `dlssgLite` (lighter
     runtime); then NR inter-frame reuse; final rung: **turn FG off**.
  The engine-side auto-regulate is the per-pair automatic version of the same ladder
  (prior findings §3). For our Fast/Balanced/Best axis: pyramid depth / flow grid size
  maps directly onto this knob, with the priors above; the "flow-res first, tier second"
  ordering is worth copying in our own downgrade path.

### B8. Scene cuts, HUD handling, fade/blend policy

- **Cut detection (CPU)** — `src/core/SceneCadenceAnalyzer.cpp` +
  `include/veyra/core/SceneCadenceAnalyzer.h:28-37` thresholds: per source frame, a
  normalized SAD plus a histogram L1/2 distance. **Hard cut: SAD>0.3 AND histDist>0.5**.
  **Replacement cut (similar brightness): SAD>0.08 AND histDist>0.9** (nearly disjoint
  histograms). **Flash: SAD>0.5 AND histDist<0.1 → NOT a cut** (no history reset).
  **Duplicate: SAD<0.001 + tiny PTS delta.** Cadence break: per-source-frame interval
  > 3× the median of a ring buffer + jitter allowance — the median tolerates two
  outliers, the upper median is used during startup (`SceneCadenceAnalyzer.cpp:69-82`).
- **GPU cut test + predicated skip** — the VFG backend runs the same thresholds on the
  GPU (`src/pipeline/VfgBackend.cpp:417-421`) and moves the 1-element result buffer into
  `D3D12_RESOURCE_STATE_PREDICATION`; the generated-frame output copy is then a
  **predicated copy** — a scene cut turns the generated frame into a no-op with zero CPU
  roundtrip (`VfgBackend.cpp:403-438`, `copyOutput()`). Mechanic worth borrowing as an
  idea: our cut guard could gate the blend pass with predication instead of a CPU branch.
- **HUD/static regions** — three cooperating mechanisms, chained **before FG** as
  `HudProtect → HudLock → SubtitleHold → FG input` (`VFG_SMOOTH_2026-12-06.md` §6.1):
  - *HudLock* (ported from PushFPS; `src/pipeline/HudLock.cpp`): per-pixel state in
    `R16G16B16A16` (stillness with 4-frame 0.17 patience, warmed at 0.30 when neighbors
    move — ≈7 frames to lock; edge contrast with 0.55 decay; signed translucent-bar
    stillness; motion-witnessed proof so paused maps never erase on first motion). Core
    mask + two dilations (1.0 core / 0.5 skirt), **8-direction nearest-neighbour
    background inpaint before FG**, compose after FG with the regression
    `lerp(A,B,t) + m·(G − lerp(fA,fB,t))`; four-ray closure fills button interiors
    (≥3 sides static or opposite side ≤12·scale); translucent bars anchor within
    ±44·scale; release is immediate when the HUD disappears or the scene starts moving.
    Measured cost 1080p 0.231 ms / 4K 1.147 ms; HUD jitter 3.36% → 0.38–0.41%,
    translucent-divider jitter 58.81% → 7.57% (§6.5–6.6).
  - *HudProtect* (region-config based; `src/pipeline/HudProtect.h`): 7 counters per
    region (Density/Core/Repaired/Remembered/Evidence/Trusted/CentredMark), flow-vector
    repair (`fixMotion`) inside regions before FG, textures bounded to the region union.
  - *SubtitleHold* (16×16 block stroke stats; `PushOverlay*.hlsl`): four-level masks
    (1.0/0.75 confirmed/tentative core, 0.5/0.35 skirt), first-frame row-level detection
    scaled by resolution, `promotePrev` retro-masking on the confirming second frame
    (`|curr−prev| ≤ 0.03`), memory 4 frames with ≤1 px follow; zone = width 70%,
    height 544/2160 (`include/veyra/pipeline/SubtitleHoldRule.h`).
- **Fade/transition policy** (`PushOverlayCompose.hlsl`; `VFG_SMOOTH` §5): a local 3×3
  regression residual test (`maxFitErr ≤ 0.06`) classifies **steady-state** vs
  **transitioning** overlays. Steady state keeps the semi-transparent regression blend;
  **transitions switch hard at the endpoint** — `useB = (t > 0.5)` (2X: A's text stays
  crisp until t=0.5, then clean background G; 3X/4X: switch to B's text after t>0.5) —
  eliminating 50/50 double-exposure; skirts feather back to clean G. Measured: subtitle
  ghost-pixel share 48.1–98.6% → 0.0–0.8% across five transitions; pipeline time did not
  regress (3782.0 → 3715.7 ms for 120 source frames).
- At a real scene cut: generated frame predicated off (above) and the FG cost model is
  reseeded rather than accumulated (`fg-reasons … anchorResets`, prior findings §6.5).

**For xReveal**: keep our after-motion-compensation cut guard (same instinct, prior
findings §6.5), and borrow: the flash discriminator (high SAD + close histogram ⇒ flash,
not cut), GPU predication for the skip, the erase-then-recompose HUD chain as the
Fine-motion tier's HUD upgrade, and the endpoint-crisp switch for changing text.

### B9. Their quality metrics

- **Ground-truth interpolation error (offline)** — the workhorse
  (`docs/VFG_DML_BORDER_2026-12-07.md` §实测方法): decimate a 30 fps recording to 15
  (2X) or 10 (3X) real frames, re-interpolate with their export probe
  (`tools/export_probe`), compare each generated frame **pixel-exact against the real
  frame that was dropped**, in 10-bit luma codes; group errors **by distance-to-edge**
  (0–16 px, 16–32 px, …) reporting mean absolute error + mean bias (positive = brighter
  than truth); exclude overlay rows/cols; whole-frame error computed with the outer
  128 px removed. PSNR/MAD tables per tier/flow-res in `AMD_VFG_DML` §4.1; stripe-stress
  PSNR (SDR+HDR10) and cut-error columns §4.2. This is directly reusable as xReveal's
  automated prototype metric (we have exporter + flow already; the harness shape is
  decimate → interpolate → per-edge-group MAE/bias).
- **"Ghosting candidate rate"** — the 0.562%-vs-0.571% figure (prior findings §1;
  `docs/RELEASE_NOTES_2.2.5.md:127` "high-speed motion/ghosting 0.562% vs 2.1.9
  2.235%"). **I could not find the formula in shipped tools** — it is computed by their
  measurement scripts, which are not in the repo. Unresolved; see Open questions.
- **Live/no-reference checks that do exist as shipped code:**
  - `veyra_frame_analyzer.exe` + the perf-diagnostics package → `report.json` verdicts
    (displayed fps, scanout drops/repeats, display-lock counters, cadence purity, 1% low)
    from telemetry + parsed logs (A3 above) — their closest thing to an automated A/B gate.
  - HUD/subtitle A/B metrics used in docs: residual-pixel share vs OFF, MAE vs the
    A-frame, `jit(>10)` HUD jitter %, `sepJit(>14)` divider jitter %, `>200 px` frame
    counts on panning maps (`VFG_SMOOTH` §5–§6).
  - Edge-jitter probe: mean luma of the bottom 128 rows of a generated frame minus the
    time-interpolated real neighbors (positive = generated edge too bright)
    (`VFG_DML_BORDER` §实测方法).
  - `tools/scene_analyzer` (`veyra_scene_analyzer`): standalone per-clip report of scene
    cuts, flashes, duplicates, cadence breaks (phase-5 gate).
  - `tools/quality_probe` (`veyra_quality_probe`): **headless quality runner — the real
    EnhanceGraph + MediaFileSource → ImageExportSink, no window, no swapchain, no audio**,
    emitting the phase-5-gate JSON contract. This is the cleanest model for our own
    headless prototype harness: run the graph off-screen over a corpus, export frames,
    score them.
  - `tools/fg_harness --fg-test`: DLSS-FG truth harness (translation + scene-cut evidence
    JSON) for vendor backends.

### B10. Cadence/pacing — genuinely new mechanics beyond prior findings

- **fgSmooth precise mechanics in code terms** (`VFG_SMOOTH_2026-12-06.md` §1.1;
  gate: live capture-card stream + 60→30 smart-compat dedup + 2× VFG only,
  `EnhancementSettings.h:796-797`): the stretch window is
  `nominal × 5/4 < liveInterval ≤ nominal × 7/4` → promote that pair to 3× and generate
  t=1/3 and t=2/3; stretches >1.75× (e.g. a four-slot 66.7 ms drop) are **not**
  promoted. The graph **pre-allocates 3 output slots** (`effectiveFgGraphMultiplier`)
  while running 2×, so the promotion is a hot upgrade with zero rebuild. Phase budget:
  `smoothPhaseOffset = nominal/2` (~16.7 ms) is added on top of the learned pair latency,
  hard-capped by `schedulerSafeCap = max(legacyPairDelay + 6 ms,
  2·nominal − clamp(nominal/8, 3–5 ms))` → 62.5 ms at 30 fps — the Little's-law bound
  for their 2-deep scheduler. Promoted subframes get **separate deadline checks**
  (+10 ms grace each) and are **isolated from budget/downgrade accounting** (they can't
  trigger the downgrade banner); on a missed budget the pair falls back to 2× for that
  pair only.
- **fgSmooth ↔ dedup two-way binding** (`VFG_SMOOTH` §3): enabling fgSmooth force-switches
  content rate to 60→30 smart-compat; moving dedup away from smart-compat (incl. via
  preset load) force-disables fgSmooth; startup state is realigned. Both directions
  persist the fix.
- **CudaSliceGuard (HAGS)** (`VFG_SMOOTH` §1.2, §2.3): a guard around CUDA time-slice
  behavior under Hardware-Accelerated GPU Scheduling for native-CUDA VFG, with a
  calibration probe (`VEYRA_TEST_CUDA_SLICE_PROBE_MS`, `[cuda-slice-guard]` log). Sweep
  data: slice offsets ≥1.97 ms add a 7–9 ms tail (max 19.9 → 26.2–27.0 ms); default
  GUARD=1 measured zero latency regression (+0.016/−0.368 ms P50/P95 vs baseline on
  G-SYNC). New to me; relevant only if we ever run CUDA-vendor paths — but the *pattern*
  (guard + measured sweep + default-on only after zero-regression proof) is good practice.
- **Fixed-120 Hz anti-oscillation** ("V6 fix", `VFG_SMOOTH` §2.3.3): their oscillation
  gate is the **repeat-length histogram** of displayed frames (`dR={1:n, 2:n, 3:n, …}`) —
  after the fix `{2:3590, 3:6}` with **zero** `dR=1`/`dR=4` stragglers, `[display-lock]
  repeat` halved 12→6, tooLate 2→1, at +0.157/+0.266 ms Cap→Shown P50/P95 vs baseline.
  The repeat-length histogram is a cheap, sharp metric we can adopt for our Hiccup
  counter and cadence-lock tests.
- **Recommended console presets** (`docs/RELEASE_NOTES_2.2.5.md`): 60 fps capture of a
  30 fps console game → dedup `60→30 (Smart Compat)`; native 30 fps capture → `Auto
  Dedup`; fgSmooth optional (+12–17 ms latency). Matches prior findings' install recipe.

---

## Automation recipe sketch for #300 (my synthesis, not Veyra's)

1. Per run: copy the golden data dir (configured once by hand), launch
   `veyra_qml_ui.exe --data-dir <run-dir> "[clip.mkv]" --exit-after <ms>` with
   `presentation.display=2` (Automatic) on a fixed-refresh panel. No clicking needed.
2. Playback control during the run: NDJSON named-pipe IPC (`open`/`seek`/`pause`/
   `status`); frame grabs via the HTTP control API (`/control/screenshot`,
   `/control/record/start|stop`) once enabled in the golden profile.
3. Evidence: `logs/veyra-qml.log` (parse `[display-latency]`, `[display-lock]`,
   `[fg-validity]`, `[fg-smooth]`, `[vfg]`/`[amd-vfg]` init lines) + a
   `--diagnostic-trace` package scored by the bundled `veyra_frame_analyzer.exe`.
4. Feeding the same footage: file playback for the core A/B (both apps decode the same
   file independently); a capture path (OBS virtual camera → Veyra's capture source) when
   specifically exercising live-only features (`fgSmooth`, 60→30 dedup ladder).
   Pre-place RIFE components under `components/rife/` to skip the 251 MB download.

## Open questions

1. **Ghosting-candidate-rate formula**: the 0.562%/2.235% numbers come from measurement
   scripts not present in the repo — the metric's definition (threshold? per-frame or
   per-pixel share?) is unresolved. Their ground-truth MAE tables are the usable proxy.
2. **External settings edits**: code shows load-once-at-startup; a mid-run file edit is
   almost certainly ignored, but I did not verify live (Veyra was not launched in this
   research).
3. **RIFE pre-placement failure path**: if a pre-placed file fails the SHA check, does
   the in-app download start automatically or does RIFE stay unavailable? `verifyExisting`
   suggests check-only, untested.
4. **OBS virtual camera as input**: enumeration + `virtual` tag imply the normal capture
   dialog accepts it; the one-click adapt explicitly does not. Untested by us.
5. **IPC surface growth**: 2.2.5's documented commands are playback-only; whether a
   newer build exposes settings/FG over IPC is unknown.
6. **fgSmooth on non-VFG backends**: docs/code gate it to VFG 2×; whether any other
   backend has an equivalent stretch promotion is unknown (none found).
