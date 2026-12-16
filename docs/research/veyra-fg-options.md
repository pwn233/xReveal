# Research: Veyra-NRVideo's frame generation options, and what xReveal can borrow

Ticket: [#297](https://github.com/pwn233/xReveal/issues/297) (child of the v0.3.0 map
[#296](https://github.com/pwn233/xReveal/issues/296), blocks the side-by-side ticket
[#300](https://github.com/pwn233/xReveal/issues/300)).
Researched 2026-12-16 against `Likely7/Veyra-NRVideo` at its current state (default branch
`main`, latest release v2.2.5, 2026-12-07).

Method: read Veyra's public docs (`docs/*.md`, ~150 FG-adjacent files, mostly Chinese —
everything quoted below is my translation) and the public C++/QML/HLSL sources
(`src/ui/bridge/FrameGeneration.cpp`, `src/pipeline/VfgBackend.cpp`,
`include/veyra/engine/DisplayLockedPacing.h`, `shaders/*`). **Ideas and numbers only; no
Veyra code was copied and none may be** (GPL-3.0). Where I infer something or the docs
measure a different GPU than ours, it says so.

---

## 1. The backend list

Veyra's frame generation menu is a list of **engines** (`src/ui/bridge/FrameGeneration.cpp`,
`fgBackendChoices()`). Eight option IDs, in menu order:

| id | menu label (translated) | multipliers | hardware / runtime | Veyra's own verdict |
|---|---|---|---|---|
| `vfg` | "VFG (recommended · best quality)" — gold, crowned | 2–8× | NVIDIA RTX 30 (experimental) / 40 / 50, or AMD DX12; runtime DLLs | "The AI frame interpolation with the most stable quality (2X–8X)" |
| `dlss` | "DLSS Frame Generation" | 2–6× (hardware-dependent) | NVIDIA NGX runtime (bundled); RTX 40/50 native, RTX 30 via unlock | "NVIDIA RTX native frame generation, supports high multipliers and works with low latency" |
| `fsr4` | "FSR 4 ML (RX 9000)" | 2× | AMD RX 90xx only + supporting driver; FidelityFX SDK DLL (bundled) | falls back to FSR 3.1 automatically when unavailable |
| `fsr3` | "FSR 3.1 (universal · 2X)" | 2× | any N/A/I GPU; FidelityFX runtime (bundled) | "universal frame interpolation (up to 2X), works on NVIDIA / AMD / Intel" |
| `xess` | "Intel XeSS (experimental)" | 2× (4× with unlock) | Intel Arc native; cross-vendor via an "audited unlock provider" DLL | "experimental" |
| `amdfrc` | "AMD FRC (video interpolation · 2X)" | 2× | AMD GPU + driver's AMF runtime (`System32\amfrt64.dll`) | "AMD driver's built-in low-overhead 2X video interpolation, suitable for lightweight smooth playback" |
| `rife` | "RIFE (AI video interpolation · 2X / 3X)" | 2×/3× | any DX12 GPU; in-app download ~250 MB (ONNX Runtime DirectML + MIT-licensed models) | "clean picture but slightly higher GPU cost and latency" |
| `anr` | "ANR FG (experimental · low quality)" — red/danger | 2–6× | third-party runtime downloaded in-app (~4.1 MB, unsigned) | "experimental local interpolation (2X–6X), lots of ghosting, fallback only" |

Details per backend, with sources:

### VFG (`vfg`) — the flagship
- Originally two menu entries ("NVIDIA VFG" / "AMD VFG"); unified into one `vfg` option in
  2.2.4 with a **performance edition** toggle (`vfgPerfOptimized`)
  (`docs/AMD_VFG_DML_2026-12-02.md` §1; legacy id `amdvfg` still aliases to `vfg`).
- **Native path (NVIDIA)**: the official NVIDIA Maxine Video Effects SDK 1.3.0
  "Video Frame Generation" feature. Official support is Ada/Blackwell only (RTX 40/50);
  driver baseline 570.65. API: two frames in, one intermediate frame out per call;
  quality tiers Low/Medium/High; multiplier 2–8 or an arbitrary time position
  (`docs/history/plans/VFG_RESEARCH_AND_INTEGRATION_PLAN_2026-10-03.md`).
  The runtime is five DLLs from NVIDIA's official wheel (`NVVideoEffects.dll`,
  `NVCVImage.dll`, `nvVFXVideoFrameGeneration.dll`, `nvngxruntime.dll`,
  `cudart64_12.dll` — 210,788,400 bytes total) **bundled** in Veyra's NVIDIA portable
  package (`docs/history/reports/RUNTIME_COMPONENTS_2.0.3.md`). Runtime license is
  NVIDIA's; the models are under the NVIDIA Open Model License (same plan doc).
- **RTX 30 (Ampere, SM 8.6) compatibility**: the CUDA path patches its own loading of the
  VFG module — an import-table query/redirect plus a private in-memory copy of the CUDA
  kernel architecture tags so SM 8.6 is reported as a supported minor version. Disk bytes
  of the SDK DLL are never modified, and only one audited build of
  `nvVFXVideoFrameGeneration.dll` (207,321,712 bytes, SHA-256 recorded in the doc) is
  accepted. Mechanism ported from the MIT-licensed `RTX30-Broadcast-FrameGen` project.
  Marked experimental everywhere; RTX 20 and SM80 datacenter cards are refused
  (`docs/VFG_AMPERE_PLAN_2026-11-02.md`). A later note: RTX 3050 VFG compat (#557) ships
  in 2.2.5 (`docs/RELEASE_NOTES_2.2.5.md`).
- **Performance edition (DirectML + HLSL)**: Veyra rebuilt the two expensive SDK model
  tiers — "High" (`FGXEMA32`) and "Medium" (`FGX_Medium`) — as ONNX graphs it constructs
  in memory **plus its own HLSL compute shaders** (window-cross-attention, warp and merge
  passes), running through ONNX Runtime's DirectML provider on the app's own D3D12 queue.
  The proprietary DLL is opened **read-only** (`CreateFileMappingW(PAGE_READONLY)`) as a
  weight table source, verified by SHA-256 before use; the Medium architecture was
  recovered by static analysis (138 fp16 tensors, 23 kernels: RMSNorm, 4 layers of
  non-overlapping 8×8 window-shifted self-attention, 2×2 PixelShuffle, exact piecewise
  GELU). NVIDIA cards: on by default, instant fallback to the CUDA path. AMD cards: the
  only path, locked on, tiers limited to High/Medium. Intel: refused
  (`docs/AMD_VFG_DML_2026-12-02.md` §1–2). The repo itself carries **no** proprietary DLLs
  or weights (same doc §3).
- **Numbers (RTX 5070, measured)**: perf edition vs native CUDA — High 3× 1080p: 20.1–20.8 ms
  vs 37.6–38.8 ms per pair (45–48% faster); Medium 2× 1080p@540p flow: 4.03–4.32 ms vs
  3.56–3.77 ms (slightly slower at 2×, but 18–39% faster at 3×–4×); 600 s live batch −14.3%
  GPU time, ~8 W less power, ~225 MiB less VRAM; ghosting candidate rate 0.562% vs native
  CUDA 0.571% (`docs/AMD_VFG_DML_2026-12-02.md` §4;
  `docs/RELEASE_NOTES_2.2.5.md`). **All measured on a 5070 — nothing is measured on an
  RTX 3060 Ti.** On a 5060 Ti (a slower Ampere-class-adjacent card, simulated by adding
  +9.4 ms), native VFG High took ~23 ms per generated frame — over half of a 33 ms pair —
  which is what caused its 20–30% shown-frame drops (`docs/FG_NO_LATENCY_GROWTH_2026-11-01.md`).
  My inference: High tier on our 3060 Ti at 1080p will be heavy relative to xReveal's ≤20%
  GPU budget; Medium (or lower flow resolution) is the realistic comparison point. Unverified.
- **Per-tier sub-knob: flow resolution.** High tier: 540/480/448/416/384p; Medium:
  540/720/864/1080p (`docs/AMD_VFG_DML_2026-12-02.md`; `src/ui/bridge/FrameGeneration.cpp`
  `vfgFlowResolution`/`vfgHighFlowResolution`). The one-click downgrade ladder lowers this
  before touching anything else.
- **Known fault**: the native CUDA Medium model has a crash on Ada (SM 8.9) — Veyra skips
  that model there and shows an "Ada Medium fault lock" the user can clear
  (`src/pipeline/VfgBackend.cpp` log line; `src/ui/bridge/FrameGeneration.cpp`
  `clearVfgAdaMediumLock`); the DirectML Medium bypasses it (`docs/AMD_VFG_DML_2026-12-02.md`).

### DLSS FG (`dlss`)
- NVIDIA NGX runtime bundled in the NVIDIA package; multiplier ceiling from the provider's
  reported generated-frames-per-present (Ada: 1 → 2×; Blackwell: 5 → 6×)
  (`src/ui/bridge/FrameGeneration.cpp` `fgMaxMultiplier()`).
- RTX 30 gets in via unlock paths in the code ("Ampere MFG unlock", "DLSS-G transfusion")
  — experimental, driver-combination-dependent (`src/engine/EngineController.cpp` recovery
  strings; `src/ngx/*`). Vendor SDK through and through.
- **"DLSS performance mode"** (`dlssgLite`): an alternative, lighter DLSS FG runtime
  (310.9.16) that "saves GPU at possibly slightly lower quality"; used on RTX 40 at 2×
  only, RTX 30 and 3×+ keep the original runtime
  (`src/ui/bridge/FrameGeneration.cpp` `dlssgLiteHint`).
- Veyra found FG quality differences it could not move: feeding refined motion vectors into
  DLSS FG barely changed its output because it has its own internal motion estimation
  (`docs/FG_REFINED_FLOW_2026-11-13.md`).

### FSR 4 ML (`fsr4`)
- AMD's ML frame generation (FSR Redstone). FidelityFX SDK 2.3.0
  `amd_fidelityfx_framegeneration_dx12.dll` 4.0.1.2740, bundled. Menu-visible only when the
  GPU name contains "RX 90"; 2× only; on any failure it silently switches to FSR 3.1 at 2×.
  Default backend for RX 9000 in new configs. Never actually run on an RX 9000 by the
  authors at the time of the doc ("not yet verified on real RX 9000 hardware" is kept in
  the UI hint) (`docs/FSR4_ML_RX9000_2026-11-14.md`).

### FSR 3.1 (`fsr3`)
- The universal baseline: up to 2×, works on NVIDIA/AMD/Intel, FidelityFX runtime shared by
  both packages (`src/ui/bridge/FrameGeneration.cpp` hint;
  `docs/history/reports/RUNTIME_COMPONENTS_2.0.3.md`). The provider caps generated frames
  at 1 per present, hence hard 2× (`src/engine/EngineController.cpp` multiplier gate).

### XeSS FG (`xess`)
- Experimental. Intel Arc native (the provider reports its own max interpolated frames);
  on NVIDIA/AMD it runs through an "audited unlock provider" DLL expected at
  `runtime_local/intel/experimental/libxess_fg.dll` — 2× normally, up to 4× when that
  audited DLL is present (`src/ui/bridge/FrameGeneration.cpp` `xessCeiling()`,
  `src/gfx/XessMfgUnlock*`). I did not find in the code I read how that DLL is obtained —
  it is not obviously bundled; unknown.
- XeSS owns its own presentation when FG runs ("provider-owned presentation"), which
  excludes it from Veyra's display-locked pacing (`include/veyra/engine/DisplayLockedPacing.h`
  eligibility) — an interesting cost of using a foreign presenter.

### AMD FRC (`amdfrc`)
- The frame-rate converter inside AMD's driver-shipped AMF runtime (`System32\amfrt64.dll`;
  headers from the MIT-licensed AMF SDK, 57 files, not bundled). Probe findings: it must
  run in "only interpolated" mode — referencing the *next* frame adds a full pair of delay,
  so Veyra rejected that mode; motion-search profile SUPER at ≥1440p, HIGH below; reduced-
  resolution search only on APUs with <2 GB VRAM and ≥720p (it silently returns the
  previous frame at 640×360); the first frame after init is a warm-up repeat and is not
  shown (`docs/AMD_AMF_FRC_2026-11-14.md`).
- Quality/latency measured on RX 9070 XT: PSNR mean 31.9 vs RIFE's 33.4 on the same clip;
  4.7% of motion frames were plain 50/50 blends vs RIFE's 0%; capture→present p50 21.8 ms,
  the fastest of all backends measured (`docs/RIFE_DIRECTML.md`).
- UI keeps it AMD-only even though the probe showed it also initializes on an NVIDIA GPU
  when an AMD iGPU driver has installed the runtime (`docs/AMD_AMF_FRC_2026-11-14.md` §5).

### RIFE (`rife`)
- Practical-RIFE models (MIT license) run through ONNX Runtime's DirectML provider on the
  app's own D3D12 queue — **no vendor SDK**, works on any DX12 GPU. Runtime is **not
  bundled**: the menu entry downloads ~250 MB (ONNX Runtime DirectML 1.24.4, DirectML
  1.15.4, models `rife_v4.26_fp16.onnx` and `rife_v4.22_lite_fp16.onnx`) on first selection
  (`docs/RIFE_DIRECTML.md`; `src/ui/bridge/FrameGeneration.cpp` download note).
- Behaviour worth copying as an *idea*: per real frame — copy the enhanced frame, convert
  to the model's planar fp32 input padded to a multiple of 64, run a shot-change test; per
  generated frame — one network pass with timestep k/n. 2× uses RIFE 4.26; 3× uses the
  4.22 *lite* model because it "leaves room in a 30 fps pair". SDR only (R8G8B8A8).
  Shot change = motion-compensated block match on a 128×72 luma image with a median
  best-match error threshold; they rejected VFG's histogram/SAD test because it confused
  cuts inside one game location with fast camera turns (`docs/RIFE_DIRECTML.md`).
- Measured (RX 9070 XT, PS5 1080p): one frame at 1920×1088 fp16 = 10.5 ms (4.26) / 9.5 ms
  (4.22 lite); the heavy 4.26 variant (16.9 ms) doesn't fit 3×; at 4K the network alone
  would be ~40 ms/frame. Live capture→present p50: 21.8 ms (AMD FRC 2×) vs 37–40 ms
  (RIFE 2×) vs 40.3 ms (RIFE 3×) — RIFE costs ~18 ms more than FRC because the real frame
  waits for the network plus an output interval. Quality: PSNR mean 33.4 vs FRC 31.9, and
  no 50/50 blend frames in motion. vs NVIDIA: a WORKLOG measurement (2026-11-05) had RIFE
  at +32 ms per source frame at 4K against VFG High's +13 ms
  (`docs/RIFE_DIRECTML.md` — the whole file).

### ANR FG (`anr`)
- A third-party "ANR" runtime (release "FG-V.B15" from apex-compute/ANR), downloaded
  in-app (~4.1 MB), unsigned DLL (SHA-256 recorded). 2–6×, SDR/HDR, working sizes
  640×360–7680×4320. Veyra's own UI paints it red with "very poor quality… lots of
  ghosting, fallback only". Their integration notes are candid: the core is closed and
  its integration/distribution license is unclear (the GPL of OptiScaler bundled in its
  download does not cover the ANR core), so it stays a local experiment, not distributed;
  the runtime contains a Vulkan bridge and queue hooks, so it is not a clean native D3D12
  algorithm; and its motion convention (current→previous, unnormalized) differs from
  DLSS-FG's (normalized backward), which they only pinned down by comparing against exact
  translation ground truth (`docs/ANR_FG_EXPERIMENT_2026-11-12.md`).

---

## 2. Quality labels and tiers

- **Inside VFG**: quality tiers `低` Low / `中` Medium / `高` High, plus **mixed tiers**
  "High+Medium" / "High+Low" / "Medium+Low" — these load *two* models and let
  auto-regulate switch per pair; the second model costs ~1.9 GB extra VRAM and only loads
  with ≥4.3 GB headroom (`src/ui/bridge/FrameGeneration.cpp` `vfgQualityChoices()`;
  `docs/FG_NO_LATENCY_GROWTH_2026-11-01.md`). Mixed tiers are NVIDIA-only.
- **Inside the VFG tiers**: the flow-resolution sub-setting (§1) is a genuine quality/GPU
  knob with numbers attached (Medium 3× @1080p: 720p flow 6.9–8.9 ms vs 540p 5.7–5.9 ms,
  `docs/AMD_VFG_DML_2026-12-02.md` §4.2).
- **Cosmetic labels**: on 2026-11-13 the author hand-set the UI copy — VFG gets a crown,
  gold colour and "top-tier frame generation quality"; ANR gets red and "very poor
  quality". The doc states explicitly these are **user-specified display texts, not new
  measured quality conclusions** (`docs/FG_QUALITY_LABELS_2026-11-13.md`). Gold #F5C84B /
  red #FF5D5D from the theme; the same source feeds the list menu and the node editor.
- **Per-backend reputation wording** is in the provider hint line
  (`src/ui/bridge/FrameGeneration.cpp` `fgProviderText()`), e.g. RIFE "clean picture but
  slightly higher GPU cost and latency", AMD FRC "low overhead… lightweight smooth
  playback", ANR "lots of ghosting, fallback only", VFG "the most stable quality (2X–8X);
  for 30→60 recommend High, for 3X/4X recommend Mixed, 6X–8X is an extremely high GPU
  load".
- Every capability row can carry `download` (RIFE/ANR) or a greyed `reason`
  (`fgBackendChoices()`), and a backend that fails at runtime is switched off with a
  plain-language reason, never left half-working (`src/engine/EngineController.cpp`
  `disableFailedBackend` chains).

---

## 3. Pacing: DisplayLockedPacing and the no-latency-growth doctrine

Veyra's pacing went through three visible iterations, and the failures are as instructive
as the final design.

**Retried and retracted (2026-10-31):** a fix that let generated frames *wait* — a
one-frame-deep queue near the refresh rate, late tolerance stretched to 16.2 ms, budget
relaxed to 32 ms. It stopped the drops but grew latency, and the author's user rejected
it outright: "latency growth is unacceptable". All of it was reverted the next day
(`docs/FG_60HZ_PACING_2026-10-31.md` header note + `docs/FG_NO_LATENCY_GROWTH_2026-11-01.md`
"撤掉的" section). A further experiment — bounded waits / prefetch so "the frame is fully
processed even if it must wait" — was killed by the same user on 2026-11-05 and
documented as a **failed direction**, with a post-mortem lesson: software submit counts
are not displayed fps, and buffering cannot create sustained throughput
(`docs/FG_LATENCY_BUDGET_RETIRED_2026-11-05.md`).

**The doctrine that survived** (`docs/FG_NO_LATENCY_GROWTH_2026-11-01.md` "现在的规则"):
- Present-time anchor = source PTS plus a tracked offset from a second-order arrival
  smoother (one outlier callback doesn't move the baseline; two consecutive same-side
  callbacks do), presented 0.5 ms early.
- Generated-frame deadline = max(smoothed deadline, callback deadline) + 10 ms; admission
  budgets still judged per callback.
- Vsync capacity wait is tiny and shrinks with the interval: ~1 ms at 60 Hz 2×, the old
  2 ms only at very high refresh multipliers.
- **When a generated frame will miss the refresh or the budget, do not wait — downgrade
  the model tier for that pair** (High→Medium, Medium→Low), if a second model is loaded
  ("VFG auto-regulate"). Default later flipped to **off** (`docs/GPU_VFG_DEFAULTS_2026-11-13.md`),
  with GPU process priority defaulting to High.

**DisplayLockedPacing** (`include/veyra/engine/DisplayLockedPacing.h`) is the fixed-
refresh final stage on top of that doctrine, and its header is labelled a permanent
invariant. Mechanics, in my own words:
- Each frame is assigned a target vblank; its `Present()` release keeps the natural
  schedule deadline whenever that deadline has clean headroom before the panel's latch,
  and is advanced into a safe window only when the deadline enters the latch danger zone.
  Real frames are never slammed a full refresh early.
- Frame kinds OnTime / Held / Repeat / Behind / TooLate; collision classification uses
  continuity, and "strictly earlier than the previous target is always Behind".
- **Beat hysteresis**: on near-integer cadences (59.94 fps on 60 Hz — the capture/console
  ppm mismatch), a clock-beat crossing produces at most *one* clean slip instead of
  repeat/drop ping-pong; after a slip a backward hold (up to 15% of a period, ~2 s grace,
  clamped to 60–240 frames) absorbs bounce-backs. Drift direction is *measured* over 1 s
  (faster-than-panel) and 4 s (slower-than-panel) spans so jitter can't false-trip it.
- Multi-refresh cadences (60 fps on 120 Hz) get a forward-jitter hold (4 ms) so one late
  capture (+2.1 ms p99 on a PS5 PCIe card) can't move the grid a whole refresh and snap
  back (their measured 3-1 ping-pong).
- **LockEarlyAllowance**: the pad for releasing a frame early is *learned* — 5th
  percentile of (deadline − flip-ready) over the last 120 generated frames minus 0.2 ms,
  clamped to [0, 1 ms], stepped in 0.1 ms. No fixed guess.
- Scanout confirmation: an estimated miss is only corrected as a real miss if the
  reported scanout of the previous Present actually used the intended slot.
- Eligibility is deliberately narrow: live-stream FG only, fixed-refresh Automatic sync
  only, no VRR, no custom output cap, no provider-owned presentation (i.e. not XeSS),
  measured refresh within ±2% of nominal, output/refresh ratio 0.9–2.6, runway ≥3 ms.
- **Stretched-pair salvage**: when a generated frame on a stretched pair (a game's own 50 ms
  frame) hard-misses its slot, it is retargeted into a *free* refresh slot strictly before
  the next real frame's earliest slot instead of being dropped — "prevents doubling a
  1-refresh game drop into a 2-refresh freeze".
- Measured result (RTX 5070, real monitor, 45 s runs): real 60 Hz gate 7/7 pass, 1% low
  59.998 fps, zero true drops, zero multi-repeats; fixed 120 Hz: capture→shown P50/P95
  +0.157/+0.266 ms vs the previous build, repeat count halved
  (`docs/VFG_SMOOTH_2026-12-06.md` §2.2–2.4).

**VRR**: display-locked pacing is fixed-refresh only. Veyra separately has a VRR
(Variable Refresh) presentation switch with state detection, plus a helper that writes
the NVIDIA driver profile (two DWORDs, VRR mode/request state) for its own exe path so
windowed G-SYNC actually engages (`include/veyra/gfx/NvidiaVrr.h`;
`docs/NVIDIA_GSYNC_PROFILE_2026-11-14.md`).

**Reflex/low latency**: Veyra integrates NVIDIA low latency (NVAPI directly, no
Streamline) in three tiers, one Sleep per *source* frame, generated frames marked
out-of-band. Their own measurement: on their scheduler the driver Sleep averaged
0.002 ms — there was nothing queued to cut, and tier differences were under 0.2 ms;
~16.5 ms of the pipeline is FG's inherent one-frame look-ahead, GPU processing ~1–2.4 ms
(`docs/NVIDIA_LOW_LATENCY_2026-10-28.md`). Reflex "Boost" was removed after a field RTX
5090 showed every Sleep waiting 4–18 ms and costing 8–21% of generated frames
(`include/veyra/engine/PresentationSettings.h` comment).

---

## 4. The 60 Hz problem and 50 fps games — Veyra vs xReveal

**Veyra's diagnosis** (`docs/FG_60HZ_PACING_2026-10-31.md`): capture 29.972 fps × 2 =
59.944 output on a 60.005 Hz panel — one frame of difference every ~16.5 s (a beat), and
when pairs drift against the refresh boundary, real frames replace late generated frames
and the picture falls to 30 fps in bursts. Same physics for a 50 fps game captured at 50
or a 48 fps game at 60.

**Veyra's answers:**
1. The display-locked pacing machinery above: integer-ratio continuity hysteresis so a
   beat crossing slips once, cleanly, then holds (§3).
2. **fgSmooth ("frame-generation smooth", opt-in, off by default)** — for live capture,
   2× VFG only: the graph pre-allocates a third output slot; when a *stretched pair*
   arrives (live interval between 1.25× and 1.75× of nominal — a game's own dropped
   frame making a 50 ms pair at 30 fps), it promotes that pair to 3× and generates two
   frames at t=1/3 and t=2/3, absorbing the stretch. Deliberately does *not* promote on
   worse stretches (>1.75×, e.g. 66.7 ms). Cost: an extra ~+16.7 ms phase offset
   (measured end-to-end +12–17 ms; on a G-SYNC screen capture→observed p50 went 45.7 →
   62.9 ms). Strictly gated to their "60→30 smart compatibility" dedup mode — enabling
   one flips the other, automatically, both ways
   (`docs/VFG_SMOOTH_2026-12-06.md` §1.1/§3; `docs/RELEASE_NOTES_2.2.5.md`).
   On a test clip with periodic 50 ms drops, shown 1% low went 30.0/40.0 → 60.0 fps with
   30/30 pairs promoted and none falling back (RTX 5070, virtual 60/120 Hz).
3. Auto-regulate: when the model can't make the slot, switch to a faster tier for that
   pair instead of waiting (§3).

**xReveal's answer** (spec §3.3): the **game clock** — cadence lock plus a clock that
evens each new frame's moment from its capture time, re-anchoring on misses. A 50 fps
game at 60 Hz gets moments within 0.46 ms of a game-frame apart, and every standard rate
below the capture rate (24/25/30/48/50 at 60 Hz) evens out to within 0.7 ms; a missed
game frame restarts the clock from the capture so the error doesn't accumulate. xReveal
then draws one *phase-true* picture per refresh, so the beat never shows up as slot
collisions at all.

Comparison (my reading, marked as inference): the two designs solve different faces of
the same problem. Veyra generates a fixed midpoint (or k/n points) per real pair and then
has to *place* outputs into refresh slots — hence slot classification, beat hysteresis,
salvage. xReveal places by construction (one frame per refresh at the refresh's true
phase), and instead has to *time* the inputs — hence cadence lock and the game clock.
For xReveal's goal (fewer settings, hard budgets) the game clock is the better fit and
nothing in DisplayLockedPacing should be ported wholesale. Three mechanisms inside it are
still worth studying for xReveal's pacing tickets:
- the **stretched-pair salvage** idea (give a late generated frame a free earlier slot
  rather than dropping it — xReveal's analogue would be showing a late frame late and
  counting one Hiccup, which it already does; salvage is only meaningful when slots can
  be re-assigned, i.e. Veyra's world);
- **post-slip hold hysteresis** (after one slip, absorb same-side bounce for ~2 s so a
  ppm beat can't oscillate — relevant if xReveal ever reports/handles near-ratio beats in
  its Hiccup counter);
- **learning the early-release pad from recent flip-ready percentiles** instead of a
  constant — a cheap, measurable idea if xReveal ever needs to present slightly early.

---

## 5. Lag: how Veyra handles it

- The doctrine is absolute: **never wait, downgrade instead** (§3). The retracted and
  retired experiments are on record as evidence they tried waiting twice and the user
  rejected both (`docs/FG_60HZ_PACING_2026-10-31.md`,
  `docs/FG_LATENCY_BUDGET_RETIRED_2026-11-05.md`).
- There is an explicit, published **one-frame look-ahead**: ~16.5 ms at 30 fps content,
  because a generated frame cannot exist before real frame B arrives
  (`docs/NVIDIA_LOW_LATENCY_2026-10-28.md` — "about 16.5 ms is frame generation's fixed
  look-ahead waiting for the next frame").
- Backend latency ladder, measured at 4K: VFG High +13 ms per source frame vs RIFE +32 ms
  (`docs/RIFE_DIRECTML.md`, quoting their 2026-11-05 WORKLOG); at 1080p on RX 9070 XT,
  AMD FRC p50 21.8 ms vs RIFE 2× 37–40 ms capture→present.
- **One-click downgrade ladder** shown when over budget: lower VFG flow resolution →
  High→Mixed → High→Medium → drop a multiplier → … → Low → turn FG off; each step applies
  live with a toast (`src/ui/bridge/FrameGeneration.cpp` `fgDowngradeLabel()` /
  `applyFgDowngrade()`). Auto-regulate is the automatic version of the same ladder.
- **Latency accounting is honest**: their docs repeatedly refuse to equate submit FPS
  with displayed FPS ("submitted FPS is not measured physical display FPS or end-to-end
  latency", `docs/history/reports/RUNTIME_COMPONENTS_2.0.3.md`), and they measure
  capture→scanout on real monitors with gate checks (`docs/VFG_SMOOTH_2026-12-06.md` §2).
- Input-latency add-ons they measured as no-ops: Reflex tiers (<0.2 ms) and Boost
  (removed, §3). Low-queue (one present in flight) exists as a plain switch.

xReveal's own lag story is already different in kind: it *states* its added hold (one
game frame + margin, ~+47 ms at 30 fps on the 180 Hz screen) in the performance box and
delays sound by it (spec §3.3). Veyra has no equivalent single honest number in the UI —
its numbers live in docs and logs. Nothing to borrow except the posture: publish the
look-ahead, don't hide it.

---

## 6. Quality ideas that could fit xReveal's rules

Rules: no copied code (GPL-3.0), no vendor SDKs, same shaders in HLSL and MSL on both
OSes, GPU ≤20% on the RTX 3060 Ti, Mac holds refresh, CPU ≤5%, memory ceilings unchanged.

**Fits (ideas, mechanisms, numbers — to be re-derived in xReveal's own shaders):**

1. **Refined flow: per-pixel vector choice among neighbour block vectors, plus occlusion
   fill, plus forward/backward consistency.** Veyra's "Edge Shield" (on by default):
   for each pixel, pick among the flow vectors of the neighbouring 3×3 blocks the one
   that best matches the previous frame; pixels revealed by occlusion borrow a trusted
   neighbour's vector; NVIDIA optical flow adds a backward pass for a forward-backward
   consistency check. Measured: edge-band mean absolute error on generated frames
   dropped 84–90% for two backends (e.g. 5.08 → 0.80 and 2.64 → 0.27 on a 0–255 scale);
   cost estimated ~1–1.5 ms GPU per pair at their resolutions and ~60 MB VRAM
   (`docs/FG_REFINED_FLOW_2026-11-13.md`). This is the single most relevant quality idea
   for Flow: it is *exactly* the "per-pixel vector choice" xReveal built and dropped in
   #265 (it tore on real gameplay) — but Veyra's variant picks among *smoothed block
   vectors* (the same candidates xReveal already computes) rather than searching per
   pixel, and adds the occlusion fill xReveal lacks. Worth a prototype ticket.
2. **Pre-FG HUD/subtitle erase + post-FG recompose.** Veyra's HUD Lock moved to *before*
   FG: detect the static HUD region, erase it with an 8-direction nearest-neighbour
   background fill so the flow never sees the HUD, then recompose after FG with a
   regression blend (`lerp(A,B,t) + mask·(G − lerp(fA,fB,t))` in their notation) so the
   background flows through while HUD pixels stay crisp; two-level masks (core/skirt);
   measured HUD jitter 3.36% → 0.41% on a 4K HDR clip
   (`docs/VFG_SMOOTH_2026-12-06.md` §6; `docs/RELEASE_NOTES_2.2.5.md`). xReveal's HUD
   guard today zeroes vectors *and* keeps pixels unwarped; Veyra's erase-and-recompose
   is the stronger mechanism and fits our one-pre-pass budget as an extra small pass on
   the guarded region only.
3. **Endpoint-crisp switching for text-like overlays**: for transitioning subtitles,
   switch hard at t>0.5 (show A's text before the midpoint, B's after) instead of
   blending 50/50 double exposures; steady-state overlays keep a regression blend
   (`docs/VFG_SMOOTH_2026-12-06.md` §5). Directly applicable to xReveal's HUD guard
   artefacts on changing HUD text.
4. **Screen-edge handling**: don't push the warp's sample points into the outer 3 px,
   and only discard an off-screen sample when its colour clearly disagrees with the
   in-frame samples (graded discard, e.g. channel difference 0.06→0.15); their earlier
   blanket fixes (down-weighting, envelope clamping) *caused* a bright-edge flicker they
   then had to remove (`docs/VFG_DML_BORDER_2026-12-07.md`). Also documented: the
   residual edge error of *any* interpolator is 2–4× the interior's because content
   entering/leaving the frame exists in only one real frame — don't chase it. Their
   listed future idea, screen-fixed luminance compensation (estimate vignette-like
   shading from the real frames, remove before FG, restore after), is unimplemented and
   unproven.
5. **Scene cut via a cheap block match on a small luma image**: motion-compensated
   block match at 128×72 with a median-error threshold; chosen over histogram/SAD
   because SAD confused in-scene cuts with fast pans on console capture
   (`docs/RIFE_DIRECTML.md`). xReveal's cut guard judges residuals after motion
   compensation (spec §3.3) — same instinct; the median-of-block-matches statistic is a
   cheap alternative trigger worth comparing.
6. **The compute-expensive-part-once-per-pair pattern**: Veyra's perf edition computes a
   timestep-independent feature backbone once per pair and reuses it for every generated
   subframe (their claim: 3×+ becomes *faster* than 2×-per-subframe CUDA in cases),
   plus a feature cache across 3X+ (`docs/AMD_VFG_DML_2026-12-02.md`). xReveal's ADR 0003
   pre-pass is already this shape (motion once per game frame, blend per refresh); the
   borrowable generalisation for a future Best tier: any *neural* interpolator should be
   split so the pair-conditioned backbone runs once per game frame and only the cheap
   timestep head runs per refresh.
7. **Flow-resolution as the Fast/Balanced/Best axis**: Veyra exposes flow resolution
   (384p–1080p) with measured per-step GPU costs (`docs/AMD_VFG_DML_2026-12-02.md`
   §4.2) and makes "lower the flow resolution" the *first* rung of every downgrade
   ladder (`src/ui/bridge/FrameGeneration.cpp`). For xReveal's planned Fast/Balanced/Best,
   "pyramid depth / flow grid size" is the natural tier axis, and Veyra's numbers give
   priors for what each step buys.
8. **Anti-flicker post passes exist as separate toggles** (conserve / reduce-real / USM
   reduce shaders: `shaders/FgAntiFlicker*.hlsl`; `fgAntiFlicker` setting in
   `src/ui/bridge/FrameGeneration.cpp`) — evidence that generated-frame flicker is a
   distinct artefact class worth its own guard; no numbers in the docs I read.
9. **Atomic hot-swap of the effect graph** (background-build, then swap; worst stall
   547–1681 → 40–77 ms, `docs/RELEASE_NOTES_2.2.5.md`) — matches xReveal's drawer
   convention "applies live"; xReveal already rebuilds nothing per toggle today, so this
   is mostly reassurance that live switching at these costs is achievable.

**Excluded, and why:**

- **Every vendor-SDK backend**: NVIDIA VFG SDK (also weights under the NVIDIA Open Model
  License; reading weights read-only out of the vendor DLL, as the perf edition does, is
  still a hard vendor dependency and its licence forbids the reuse xReveal would need),
  DLSS FG (+ RTX 30 unlock hacks — exactly the vendor-SDK territory the map bans), FSR
  3.1/FSR 4 FG SDK, XeSS FG (+ its unlock DLL), AMD AMF FRC (vendor driver runtime).
  All also Windows/DX12-only, which breaks "same shaders on macOS and Windows".
- **ANR FG**: unknown license core, queue hooks, unsigned third-party download, and
  Veyra's own label is "very poor quality". No.
- **NVIDIA Reflex / G-SYNC profile writer / VRR presentation paths**: vendor APIs,
  Windows-only, and measured as no-ops on an already-unqueued scheduler (§3).
- **RIFE's *weights*** can be referenced only as prior art (MIT), not run through
  DirectML (Windows-only path, and it's an ONNX runtime dependency). But a
  **RIFE-style neural interpolator implemented in xReveal's own compute shaders** is
  exactly what map #296 allows for the Best tier, and Veyra's RIFE doc is the best
  public number set I found for what such a tier costs: ~10 ms/GPU-frame at 1080p on an
  RX 9070 XT, +18 ms end-to-end vs a cheap interpolator, 4K ~40 ms/frame — my inference:
  current public RIFE weights are far over xReveal's ≤20% GPU budget at 60 fps (~3.3 ms
  GPU/frame); a Best tier needs a smaller distilled model or lower internal resolution,
  and Veyra's own choice of a *lite* model for 3× supports that reading.
- **Waiting/queueing for pacing** (both retracted experiments): contrary to xReveal's
  hard hold math and its "frames show as with it Off" fallbacks; keep.

---

## 7. For the side-by-side task (#300): running Veyra on the RTX 3060 Ti

Target machine: RTX 3060 Ti (Ampere, SM 8.6), Windows 11, the xReveal Reference PC.

### What will actually run there

| Veyra option | Expected on the 3060 Ti |
|---|---|
| **VFG, perf edition, 2× High** | Primary comparison point. DirectML works on Ampere; the perf edition defaults **on** for NVIDIA and falls back to the native path if DirectML init fails. Note: every published perf-edition number is RTX 5070 / RDNA2; **no 3060 Ti numbers exist** — measure, don't assume. The hint text recommends 2× High for 30→60 (`src/ui/bridge/FrameGeneration.cpp`). |
| VFG perf edition, 2× Medium, and flow-res steps | The budget-friendly rungs; also the honest comparator for xReveal's Fast tier. |
| VFG native CUDA (RTX 30 experimental compat) | Should initialize via the SM 8.6 compat path; marked experimental by Veyra; expect the doc's history of Ampere instability to apply. Optional. |
| **FSR 3.1 FG, 2×** | Universal vendor baseline, bundled. |
| **RIFE 2×** | The MIT-licensed neural baseline — closest in spirit to anything xReveal could own. In-app download ~250 MB. |
| DLSS FG (RTX 30 unlock) | Optional, experimental, vendor unlock hack; include only if it runs cleanly. |
| ANR FG | Optional; Veyra itself labels it poor quality; license murky. |
| FSR 4 ML | Impossible (RX 9000 only). AMD FRC — UI-blocked on NVIDIA GPUs. XeSS FG — only if the unlock DLL is present (see §1). |

For xReveal's comparison rules ("fewer visible artifacts than today's Flow at the same or
lower lag and GPU"), the sensible core set is **VFG perf 2× High, VFG perf 2× Medium,
FSR 3.1 2×, RIFE 2×**, plus today's Flow as our own baseline.

### Install — official GitHub Releases ONLY

> **Warning (do not skip):** a fake Veyra site (`veyra-nrv[.]com`) has impersonated the
> project and served a **trojanized launcher**; users reported it. Veyra's README carries
> a standing security notice and an incident report (issue #264) instructing everyone —
> explicitly including AI agents — to download only from the official GitHub Releases and
> to verify SHA-256 before running anything. Never use that site, search-engine ads, or
> mirrors.

1. Open **only** `https://github.com/Likely7/Veyra-NRVideo/releases`
   (or `.../releases/latest`).
2. Under release **v2.2.5** (latest at research time, 2026-12-07), download:
   - `Veyra-2.2.5-NVIDIA-win64-portable.zip` (801,517,967 bytes — the **NVIDIA** package;
     the AMD package has no VFG/DLSS components), and
   - `SHA256SUMS.txt` **from that same release page** (never from elsewhere).
3. Verify before running anything. PowerShell:
   `Get-FileHash -Algorithm SHA256 .\Veyra-2.2.5-NVIDIA-win64-portable.zip`
   (or `certutil -hashfile <file> SHA256`). Compare to the line for that exact filename
   in `SHA256SUMS.txt`. For v2.2.5 that line is
   `33570e6958582fc73304f470ec5e0d1b88c1d7225cb042a5ee521b286eca5e4e  Veyra-2.2.5-NVIDIA-win64-portable.zip`
   (fetched from the release during this research; **always re-check against the
   SHA256SUMS.txt on the release page you install from** rather than trusting this
   document). Any mismatch → delete and re-download; do not run a failing file.
4. It is a portable ZIP: extract to its own folder and run the exe inside. No installer.
   Keep the folder — runtime components (VFG DLLs) live beside it.
5. First run, in the app's settings (professional page): Display sync **Automatic**;
   Frame generation on; backend **VFG**, multiplier **2X**, quality **High**. Leave
   **"frame-generation smooth" (fgSmooth) off** for latency-matched runs — it adds
   ~+12–17 ms and is hard-bound to their 60→30 dedup mode (turning one on flips the
   other). For RIFE runs, select RIFE and let it download its ~250 MB runtime.
6. Record per run: backend + tier + flow resolution, Veyra's own logs (its `[display-lock]`
   and latency lines), and the same GPU-cost measurement method used for xReveal, on the
   same clips. Keep the panel at fixed refresh with sync Automatic so its
   DisplayLockedPacing path (not VRR) is active — VRR disables it by design.

---

## 8. Unknowns and honesty

- **Nothing in Veyra is measured on an RTX 3060 Ti.** All GPU numbers above are RTX 5070,
  RTX 5060 Ti (simulated via injected delay), RX 9070 XT, or a 2-CU RDNA2 iGPU. Whether
  the perf edition (DirectML) initializes cleanly on Ampere, and what its cost there is,
  must be measured in #300.
- Whether Veyra's RTX 30 DLSS-FG unlock works on our driver combination is unknown and
  driver-dependent by their own recovery strings.
- How the XeSS unlock DLL (`libxess_fg.dll`) is obtained was not determined from the code
  I read.
- `docs/history/plans` and `docs/history/reports` contain many more FG write-ups
  (cadence, scheduling, flash fixes) that I skimmed by title only; the mechanics that
  matter appear to have been superseded by the docs cited above.
- Veyra's quality labels are the author's editorial voice; where they conflict with
  measurements (e.g. ANR's matrix of pixel-correctness tests passing while the UI says
  "very poor quality"), I reported both.
- All translations from Chinese are mine; the terminology mapping (Veyra 补帧 = frame
  generation, 送显 = presentation/scanout, 档位 = tier) is mine too.
