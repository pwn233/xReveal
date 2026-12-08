# Frame generation for a live capture feed: which method (xReveal#253)

Scope: own MSL + HLSL compute/render pass, same on macOS and Windows, no vendor SDKs, opt-in (Off by default). Source: PS5 1080p50/60, NV12 or MJPEG-decoded YCbCr, no game motion vectors.

Legend: **[M]** measured by a primary or near-primary source (cited), **[S]** a secondary or third-party measurement, **[E]** my estimate (arithmetic shown). Anything not marked is a plain fact from the cited doc.

## 1. Answer in brief

- Use **interpolation**, not extrapolation. A capture feed has no motion vectors, no depth and no HUD-less layer, which is exactly what extrapolation needs to hide its disocclusion errors. Interpolation pays one source-frame delay (~17-20 ms) but the latency budget is already waived while On.
- Prototype **block-matching motion estimation on a luma pyramid** (the AMD FidelityFX Optical Flow design, 8x8 blocks, SAD search) at reduced resolution, followed by a bidirectional warp-and-blend inside the existing draw pass. This is the same family LSFG, FSR 3 and AFMF use. Fallback candidate: **plain blend with scene-cut and static-region guards**.
- Estimated cost at 1080p50 into a 1440p-4K drawable: ~1-2 ms GPU per generated frame on RTX 3060 Ti, ~2-4 ms on M3 [E]. CPU ~0. Extra GPU memory ~10-30 MB [E].
- Propose a GPU ceiling while On of **25% (macOS `gpu_pct`) and 20% (Windows busiest engine)**, with an automatic flow-scale step-down.

## 2. Constraints from the repo

From `docs/spec/v1.md` and ADR 0001:

- One video thread owns the GPU surface; the capture callback keeps only the newest frame in a single slot (§3.3). Frame generation needs the *previous* frame retained as well, which breaks the "nothing queues up" shape and must be a deliberate, On-only history.
- Each frame is presented as soon as drawn; macOS has 2 drawables, Windows a waitable flip-model swap chain with max frame latency 1 (§3.3). Generated frames need paced presents at mid-interval, which is new presentation logic (§3.3 says 50/60 fps on a faster monitor "needs no frame-pacing logic" today).
- One shader pass, no intermediate textures (§3.4). Motion estimation needs intermediate textures (luma pyramid, flow field). This is an On-only exception to a deliberate rule and the spec/ADR should say so.
- Baseline cost: 1080p to the 3024x1964 drawable takes 0.56-0.59 ms GPU on M3 (§3.4). Measured budget use: macOS fullscreen GPU 6.9-7.1% (`gpu_pct`), 195 MB footprint vs 250 MB ceiling; Windows fullscreen GPU 2.2%, 31.9 MB RAM, 224.8 MB dedicated GPU memory vs 290 MB ceiling (§4).
- macOS GPU% inflates because macOS drops the GPU clock when there is headroom (§4: "6% or 14.5% in the card's quick runs"; §3.4: frames take ~2x as long in the low clock state). **Any macOS ceiling must be stated in `gpu_pct` and expect clock-state noise.**
- macOS capture pool: "the card cycles through a small pool; USB2 Video uses two buffers" (§3.4). Holding the previous IOSurface-backed frame for flow may starve a 2-buffer pool; the history frame probably must be a GPU copy or a luma-only texture. See section 8.

## 3. Interpolation vs extrapolation

| | Interpolation | Extrapolation |
|---|---|---|
| How | Wait for real frame N+1, make frames between N and N+1 | Predict N+1 from N-1, N |
| Added latency | One source interval: 16.7 ms at 60, 20 ms at 50, plus generation time. Held-back real frame | None beyond generation time |
| Artifacts | Few: both ends are known, so occluded areas can be filled from the other frame | Disocclusion ghosts and stretching, wrong guesses on acceleration and scene cuts |
| Fit for capture | Good | Poor without motion vectors / depth |

Sources:

- Interpolation needs the next real frame; AFMF-style frame generation is measured at ~5-13 ms of added lag on a 6900 XT because the GPU holds a frame (secondary, TechTeamGB https://techteamgb.co.uk/2024/08/02/amd-afmf-2-tested-amd-fluid-motion-frames-2-latency-fps-benchmark/) [S]. That is for 60-100+ fps game sources; at a 50-60 fps source the lower bound is the half-interval hold plus generation.
- ExtraSS (Intel/UCSB, SIGGRAPH Asia 2023) is the main published extrapolation design: less latency, but "difficulty with disoccluded areas because the input frames lack information about them", fixed with G-buffer guided warping https://poiw.github.io/ExtraSS/ and https://dl.acm.org/doi/fullHtml/10.1145/3610548.3618224. A capture feed has no G-buffer, so the fix does not apply. PatchEX (https://arxiv.org/pdf/2407.17501) is also game-pipeline-bound.
- A hold of one full interval is not forced: the Linux AFMF port pacing "holds the real frame back by half a frame time" and presents the generated frame, then the real frame half an interval later; pacing off removes the hold at the cost of uneven cadence (https://afmf-linux.digitalexperiments.dev/). For 2x on a 50 fps source into a ≥100 Hz display, the real frame N+1 shows after the generated frame, so the real frame's own delay is +10 ms from the hold, but the *newest content* the user sees lags by ~one source interval (the generated frame is a blend of N and N+1, shown while N+1 is already captured). The chiaki-ng PR measured "real frames display about 23 ms later" with VideoToolbox 2x at 60 fps (https://github.com/chiaki-ng/chiaki-ng/pull/886) [S].
- Hybrid option worth noting, not recommended for a prototype: extrapolate only in static-camera scenes. Too fragile for console content.

**Latency budget is waived while On**, so +17-25 ms (generation + hold) is acceptable but must be stated in the UI copy, and the Stats overlay should keep reporting capture → screen.

## 4. Method comparison, cheapest first

### 4.1 Plain frame blending
- Cross-fade of N and N+1 at t=0.5. One extra tap per pixel in the existing pass; essentially free (<0.2 ms [E], it is one more bicubic fetch set).
- Artifacts: double images/ghosting on any motion over a few pixels, which is most of a 1080p console game. It raises apparent smoothness on slow content but produces visible ghosts on pans. Not motion-compensated. (mpv's interpolation, `tscale`/`interpolation`, is of this class; it is only temporal filtering of display-synced frames: https://mpv.io/manual/master/#options-interpolation. I did not fetch the page body; a repo-doc fetch 404'd.)
- Use: fallback, and fade/scene-cut handler for the other methods.

### 4.2 Block-matching motion estimation (compute shader)
- Divide a (reduced-resolution) luma image into blocks, search a window of the previous frame for the lowest SAD, filter vectors, warp.
- AMD's published design (FidelityFX Optical Flow 1.1.x) is this: 8x8 blocks, 7-level luma pyramid (full-res + 6 downscaled, SPD), ping-pong history pyramids, 7 iterations of search/filter/upscale, ±8 px (16x16 = 256 offsets) SAD search per block, 3x3 median-style vector filter, 4x4 SAD refinement on upscale, scene-change detection returns zero motion; output vector texture is `ceil(display / 8)`; max tracked motion 512 px https://gpuopen.com/manuals/fidelityfx_sdk/techniques/optical-flow/.
- That is a dense-ish coarse-to-fine block matcher, i.e. 4.2 and 4.3 are the same thing; the difference is resolution and refinement. A simpler single-level hierarchical search (e.g. 16x16 blocks, ±16 px on half-res luma, 3-level pyramid) is the minimal version.
- Artifacts: block edges leak foreground into background on thin structures; wrong vectors in flat areas (sky, black bars) and repeating textures (grass, fences); HUD text smears when it overlaps moving background. All reduced by confidence thresholds and fallback to blend per block.

### 4.3 Dense optical flow at reduced resolution (the LSFG / FSR 3 / AFMF class)
- LSFG: flow computed at a "flow scale" fraction of the frame, then synthesis. Developer posts: "Resolution Scale", later renamed "Flow Scale" (8 Mar 2025); 3.0 (10 Jan 2025) claims 40% lower GPU load at X2 and >45% above X2 vs LSFG 2, ~24% better end-to-end latency in OSLTT testing at 40 base fps, X2; suggests 75% at 1440p and 50% at 4K (downscale input to about 1080p); 3.1 (11 Jun 2025) added Performance Mode, "up to 2x" lower GPU load for a "slight" quality drop, reduced ghosting and flicker, improved quality at lower flow scales, refined UI detection (https://steamcommunity.com/app/993090/announcements/ ) [developer claims, not independently verified]. The requested Steam post (https://store.steampowered.com/news/app/993090/view/3874849112275096626) renders only the title for fetch tools; I could not read its body. The same content is on the Steam community announcements page above and at https://losslessscaling.com/lsfg-3/ (HTTP 429 when I fetched).
- LSFG publishes no algorithm description. Third-party analysis of the Linux port `lsfg-vk` shows an optical-flow shader stage then synthesis, flow images in R8_UNORM, flow scale 0.25-1.0, and 25 compute shaders loaded from the proprietary `Lossless.dll` at run time https://lsfg-vk.dev/. **Do not read or reuse those shaders**: they are Lossless Scaling's proprietary code. Treat LSFG as a behavioural reference only.
- AMD FSR 3 (game-integrated): needs depth + motion vectors; combines game vectors and optical flow, with disocclusion masks, inpainting pyramid and HUD-less handling https://gpuopen.com/manuals/fidelityfx_sdk/techniques/frame-interpolation/. The optical-flow half is pixel-only and reusable in concept; the rest is not.
- AMD Fluid Motion Frames (driver): optical flow + interpolation in the driver with no game data. AMD has not published per-frame cost.

### 4.4 Learned interpolation (RIFE-lite style)
- RIFE (Practical-RIFE, rife-ncnn-vulkan) estimates intermediate flow with a small CNN. Both MIT-licensed (https://github.com/hzwer/Practical-RIFE, https://github.com/nihui/rife-ncnn-vulkan; licence checked via GitHub API for rife-ncnn-vulkan). The repos publish no real-time numbers I could verify.
- A CNN needs weights (tens of MB, plus training-data provenance questions), a tensor runtime or a hand-written MSL/HLSL inference, and typically costs several ms to tens of ms at 1080p [E, from general knowledge of RIFE ports]. It violates "own shader, no vendor SDKs, small app" for a prototype. Not recommended now.

## 5. Vendor / OS technology: comparison only

| Tech | Needs | Why not used |
|---|---|---|
| **MetalFX Frame Interpolation** (`MTLFXFrameInterpolator`, macOS 26) | Two rendered frames, **motion vectors and depth**, motion scale and depth convention, optional UI texture (WWDC25 session 211 https://developer.apple.com/videos/play/wwdc2025/211/) | Capture has no vectors/depth; Apple silicon, macOS 26+, no Windows twin. chiaki-ng fed it `VTOpticalFlow` vectors with a constant depth: it worked, 113-117 fps from 1080p60 on M3 Pro, ~13-14 ms per interpolation offline, offline PSNR gain +9.1 dB vs repeat-previous [S] https://github.com/chiaki-ng/chiaki-ng/pull/886. That PR was closed unmerged. 13-14 ms per interpolation is far over our budget; M3 (not Pro) is slower. |
| **VideoToolbox `VTFrameProcessor`** (macOS 15.4): frame rate conversion, low latency frame interpolation, optical flow | A processor session per format; WWDC25 session 300 https://developer.apple.com/videos/play/wwdc2025/300 describes LLFI as for "real-time apps, especially video conferencing and live streaming"; resolution limits are not documented there | Closed implementation, macOS-only, no Windows twin, unknown cost. Third parties report the low-latency path failing silently above 1920x1080 and 720p/8-bit limits (unverified, from a search summary of GitHub/dev-forum pages: dotnet/macios wiki, apple dev forums 814646). Useful as a quality comparison on the Mac. |
| **NVIDIA Optical Flow SDK / NVOFA** | Turing (except TU117) and newer; D3D11 supported, R525+ driver; NVOFFRUC library | Vendor-only, so no cross-OS parity. For reference the app note gives 1080p 4x4-grid fps of 200 (Ampere) at SLOW and 613 at FAST [M], and NVOFFRUC interpolation of 12.01 ms (2080 Ti), 9.23 ms (3090 Ti), 4.41 ms (4090) per frame at 1080p [M]. The 3060 Ti is Ampere. The hardware engine does not use shader cores, so GPU% is low, but the licence is the NVIDIA DesignWorks SDK License. https://docs.nvidia.com/video-technologies/optical-flow-sdk/nvofa-application-note/index.html |
| **DLSS Frame Generation** | Game motion vectors + depth, NVIDIA RTX | Not pixel-only. |
| **DirectML** | An ML model plus D3D12 | xReveal uses D3D11 (ADR 0001); would require D3D12 interop. Not pixel-only without a model; no Mac equivalent. Based on general knowledge, not fetched. |
| **AMD AFMF** | AMD driver | Driver-level, AMD GPUs only. |

## 6. Cost per method (1080p source to 1440p-4K drawable)

What is published, and what is not:

- **Measured: AMD FFX Optical Flow memory**, 4K in/out: 28 MB (RX 7900 XTX, RX 6600), 26 MB (RTX 4080, RTX 3060) [M] https://gpuopen.com/manuals/fidelityfx_sdk/techniques/optical-flow/. The vector texture is the smallest part; the pyramids dominate. The page gives **no milliseconds**.
- **Measured (secondary): FSR 3.1 frame generation on RX 7900 XTX at 4K**, "up to" 2.4 ms (Native AA), 1.7 (Quality), 1.5 (Performance), rounded from the SDK sample with PIX, includes optical flow, requires game vectors/depth [M, AMD, https://gpuopen.com/fidelityfx-super-resolution-3/ via search summary]. FSR 3 total memory 427 MB at 4K Performance, 190 MB of which is frame generation (same source).
- **Measured, closest analogue to this project: protoHDMIcapture** (HDMI capture card, FFX optical flow ported to WGSL, then a custom interpolation pass): 0.43 ms median per generated frame at **1080p** on an RDNA4 class Navi 48 under RADV (60 frames, release build); ~0.6 ms at 3440x1440. Also 46-66 ms capture-to-display latency in the card session vs a 61.9 ms bound, with latency bursts at display peaks. Its author says generator cost is small and "the latency budget and bursty stutter ... matter more". https://github.com/mattiasbrandt/protoHDMIcapture/issues/68 [S, single-developer project, MIT].
- **Measured: afmf-linux (MIT)**: ~0.7 ms GPU per frame at 3440x1440 on an RX 9070 XT, flow at full resolution, ~10 µs game-thread CPU https://afmf-linux.digitalexperiments.dev/ [S].
- **Measured: Apple VideoToolbox 2x on M3 Pro**: ~13-14 ms per interpolation offline for 1080p60 (chiaki-ng PR) [S].
- **Measured: GPU class ratio.** RDNA4 9070-class is far faster than either reference machine. I have no published ms for the 3060 Ti or the M3 for this workload.

My estimates (scaling from the RDNA4 figures by roughly the FP32 throughput and memory-bandwidth gap; ±2x error bars):

| Method | RTX 3060 Ti (to 3440x1440) | M3 (to 3024x1964) | Extra GPU memory | CPU |
|---|---|---|---|---|
| Blend only | ~0.1 ms per generated frame [E] | ~0.2 ms [E] | 1 history frame (3-6 MB) | ~0 |
| Block matching, flow at 1/2 res (960x540), 3-4 pyramid levels, 8x8 or 16x16 blocks | ~0.5-1 ms flow + ~0.3 ms warp/blend [E] | ~1.5-3 ms flow + ~0.6 ms warp/blend [E] | luma pyramids ~3-6 MB + flow field <1 MB + history | ~0 (command encoding only) |
| FFX-class flow at full 1080p (7 levels, 7 iterations) | ~1-1.5 ms + 0.3 ms [E] | ~3-5 ms + 0.6 ms [E] | ~7-12 MB (28 MB at 4K scaled by area, 1080p is 1/4) [E from M] | ~0 |
| Learned (RIFE-lite) | several ms [E] | ~10 ms or more [E] | tens of MB for weights | ~0 |

Notes on reading those numbers:

- A generated frame also needs a draw into the drawable at 1440p-4K. The existing pass is 0.57 ms on M3 for 1080p to 3024x1964 [M, spec §3.4]; the warp-and-blend draw samples two sources plus a flow lookup, so ~1.5-2x that, ~1-1.2 ms [E]. Note that frame generation draws **twice as many drawables per second** (2x), so baseline presenting cost doubles by itself.
- On macOS, `gpu_pct` inflates at low clock (spec §3.4/§4). The current 7% for ~2.9% of true duty (0.57 ms x 50) shows the ~2x factor. Expect a 2x source-to-output at 50 fps to read roughly: 2 draws (14%) + flow (1.5-3 ms x 50 = 7.5-15% true, up to 2x inflated) → **~25-45% `gpu_pct` on M3** [E]. That is why the ceiling proposal has to be stated in the same units and why flow scale is the main control.
- On the 3060 Ti, expected total ≈ 2 draws (1.6% each→ ~4.4% at 2x) + flow 1 ms x 50 = 5% → **~10-12%** [E] against a 2.2% baseline. NVIDIA GPUs have no native `msad4`; AMD's optical flow relies on `msad4` heavily (AMD docs note it may be slower elsewhere: https://gpuopen.com/manuals/fidelityfx_sdk/techniques/super-resolution-interpolation/). MSL has no `msad4` either. Write SAD as 4 `abs()` accumulations on packed bytes; expect the 1.3-2x penalty to be in my ranges above.
- Memory fits: Windows dedicated GPU ceiling 290 MB fullscreen vs 224.8 MB measured (65 MB headroom), macOS 250 MB vs 194.8 MB (55 MB headroom); the estimate of <30 MB extra fits but is not slack-free, and the 2x presented drawable rate does not itself add memory.

## 7. Console-relevant artifacts

| Content | Behaviour of interpolation | Mitigation |
|---|---|---|
| HUD / text | Static HUD over moving world gets warped with the background (shimmer, "wobbling" minimap or health bar), worst with block matching. LSFG 3.1 lists "refined UI detection"; FSR 3 uses a HUD-less buffer when the game gives one (not available here); protoHDMIcapture "keeps HUD pixels static" via a mask | Temporal static mask: pixels with near-zero change over N frames are copied, not warped. Reject vectors that cross the mask. Cheap in the same flow pass (SAD of zero offset is already computed) |
| Fast pans / camera whips | Motion exceeds the search range → wrong vectors → smearing. AMD tracks to 512 px at full pyramid depth (flow doc) | Pyramid depth; confidence test; fall back to blend or repeat when SAD at best vector is high |
| Scene cuts | Interpolating across a cut yields a dissolve | Scene-change detection: AMD's FFX returns zero motion and holds a cut 4 frames (as noted in protoHDMIcapture); simplest is a luma histogram distance between N and N+1 → emit the new frame |
| Fades to/from black | Blend and flow both behave (lighting change violates brightness constancy, so flow is noisy) | Disable warp when global mean luma changes fast; plain blend is correct for fades |
| 50 fps sources | Interval is 20 ms (hold ~10-20 ms). Judder if the 2x output at 100 Hz ≠ display Hz: on 120 Hz (M3) and 180 Hz (PC) a 100 fps stream lands on a non-integer ratio → uneven cadence unless frames are repeated or paced by `presentedTime`. LSFG adaptive/fixed multipliers and the AFMF port both pace to the display | Needs pacing logic that the current spec says it avoids. A 3x for 50→150 on the 180 Hz PC and 2.4x on 120 Hz (not integer) show this is a real design cost; decide per display Hz |
| MJPEG compression noise (Windows USB2) | JPEG blocking and ringing change frame to frame, so SAD matches noise rather than motion; flat regions give random vectors; the result shimmers | Compute flow on a blurred/downscaled luma (flow scale ≤ 0.5 already does this); require a min SAD margin between best and second-best; vector smoothing (3x3 median as in FFX). MJPEG is 8x8 DCT blocks, so 8-pixel block grids can lock onto block boundaries; align or offset the grid |
| Variable capture timing | A late or dropped source frame changes the interval; generated frame is no longer mid-point | Use capture timestamps (spec §3.3) for the t of the blend rather than assuming 0.5 |
| Capture cadence breaks | Pair of non-adjacent frames after a stall | protoHDMIcapture's note: rebuild luma/histograms for both frames each call, and let a missing pair fall back to repeat |

## 8. Integration risks specific to xReveal

1. **"No intermediate textures" (§3.4)** is violated by any flow method. Define it as "no intermediate textures while frame generation is Off".
2. **History retention vs capture pool** (macOS, 2 buffers on USB2 cards): keeping N alive while waiting for N+1 holds one of the two buffers. Copy luma into a private texture on arrival (1080p R8 = 2 MB), or keep the full NV12 copy (3.1 MB); either avoids pool starvation. [E; verify in the prototype].
3. **Single-slot latest-frame drop (§3.3)**: with interpolation the video thread must see *every* source frame, or the pair is not adjacent. Windowed On mode may need a 1-2 deep slot. This is the largest code-level change.
4. **Present pacing**: two presents per source frame. Windows has `SetMaximumFrameLatency(1)` + waitable swap chain; macOS has 2 drawables and `displaySyncEnabled = false`. A second present per source interval must be scheduled mid-interval from the capture timestamps; on macOS use `present(afterMinimumDuration:)` / `presentedTime`; unverified.
5. **Both shaders in step**: MSL has no `msad4`; HLSL has. Write the SAD portably.

## 9. Open-source references (licences verified where marked)

| Project | What it offers | Licence |
|---|---|---|
| AMD FidelityFX SDK (`GPUOpen-LibrariesAndSDKs/FidelityFX-SDK`) | Reference optical flow HLSL under `Kits/FidelityFX/framegeneration/fsr3/internal/shaders/` (e.g. `ffx_opticalflow_compute_optical_flow_advanced_pass_v5.hlsl`) and headers `.../include/gpu/opticalflow/*` (found via the GitHub tree API). https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK | **MIT** (GitHub API; README: "AMD FSR Samples are open source, and available under the MIT license"). Keep AMD's notice in ported files, as protoHDMIcapture does. |
| protoHDMIcapture (`mattiasbrandt`) | HDMI-capture-specific port of FFX optical flow to WGSL compute + custom two-way warp, static-HUD mask, scene-cut handling, measured latency | Repo says SDK and both reference ports are MIT (issue #68). I did not locate a LICENSE file for the repo itself; check before copying. https://github.com/mattiasbrandt/protoHDMIcapture |
| afmf-linux (`serialexperimentslainnnn`) | Vulkan layer vendoring FFX optical flow + interpolation, pacing design | **MIT** (GitHub API) https://github.com/serialexperimentslainnnn/afmf-linux |
| rife-ncnn-vulkan (`nihui`) / Practical-RIFE (`hzwer`) | Learned interpolation (Vulkan/ncnn; PyTorch) | **MIT** both (GitHub API; README) |
| mpv `interpolation` | Display-sync temporal filtering (blend-class), not motion-compensated | GPLv2+ by default (LGPLv2.1+ build option); from general knowledge, not verified |
| SVP (SmoothVideo Project) | Real-time motion interpolation using GPU optical flow | Proprietary; behavioural reference only (general knowledge, not verified) |
| VapourSynth/AviSynth MVTools | CPU block-matching motion estimation | GPL; read for algorithm concepts only (general knowledge, not verified) |
| lsfg-vk / Lossless Scaling shaders | LSFG port | Loads proprietary shaders from the user's own `Lossless.dll`; **do not use** |

Reading order for the prototype: (1) the FFX optical flow manual page, (2) the v5 shaders in the SDK, (3) protoHDMIcapture issue #68 and its interpolation pass, (4) afmf-linux's pacing code.

## 10. Recommendation

**Primary prototype: block-matching optical flow on a reduced-resolution luma pyramid + bidirectional warp-and-blend (FFX Optical Flow family), flow scale 0.5 of 1080p (~960x540), 8x8 blocks, 3-4 levels.**

- Per generated frame [E]: RTX 3060 Ti ~1-1.5 ms total (flow + warp draw); M3 ~2-4 ms total.
- Added latency: one source interval plus generation: ~20 + ~2 = 22 ms at 50 fps, ~17 + 2 = ~19 ms at 60 (about 2.5x the normal budget; waived while On). The chiaki-ng M3 Pro measurement of ~23 ms added latency at 60 fps is the nearest measured anchor [S].
- Add scene-cut detection (luma histogram), a static-HUD mask, per-block confidence → blend fallback, and flow on a lightly blurred luma for MJPEG.
- Ship as an On-only mode with its own intermediate textures. Expose one control: **Off / On**, with flow scale chosen automatically.

**Fallback prototype: motion-guarded blend** (blend of N and N+1, replaced by the newest frame on a detected cut or large global motion). Near-free, no history textures beyond one frame. Useful as the lower-cost Performance step, and as the baseline against which the flow method must show a visible win on a PS5 clip.

**Proposed GPU ceiling while On** (CPU ≤5% and memory ceilings stay hard):

- **Windows (RTX 3060 Ti, busiest-engine %): ≤ 20%.** Expected ~10-12% [E], measured baseline 2.2%.
- **macOS (M3, xReveal `gpu_pct`): ≤ 25%.** Expected 25-45% at a naive full-quality setting [E], so the macOS version must start at flow scale 0.5 or lower and degrade: flow scale 0.5 → 0.35 → 0.25 → blend-only when 5 s `gpu_pct` exceeds the ceiling. The macOS number is reported, not judged, in §4 today because of clock-state noise; for On mode the real guard is "no late/dropped presents".
- Memory: stay inside the current ceilings (the extra ~10-30 MB [E] fits within the 55-65 MB headroom measured).

**First prototype measurement plan** (so the estimates here get replaced by numbers): on both machines, a 1080p50 PS5 clip, record (a) GPU ms per pass with Metal command-buffer GPU times / D3D11 timestamp queries, (b) `gpu_pct` / busiest-engine %, (c) capture → screen p50/p99, (d) dedicated GPU memory / footprint, (e) visual check on HUD, pan, cut, fade, MJPEG material.

## 11. Gaps and doubts

- No published ms for FFX optical flow on 3060 Ti or M3; all cost cells above for those GPUs are my scaling estimates from RDNA4 figures.
- The requested Steam news post (id 3874849112275096626) could not be read by my fetch tool; LSFG claims come from the developer's Steam announcement list and are unverified developer claims.
- NVOFA numbers are NVIDIA's own, 1080p only, "indicative".
- AMD's FSR 3 ms figures came through a search-result summary of the GPUOpen FSR 3 page, not a direct fetch.
- VTFrameProcessor limits (resolution, 8-bit) come from third-party notes; Apple has not documented them in the sources I could read.
- mpv/SVP/MVTools licences are from general knowledge, not fetched.
