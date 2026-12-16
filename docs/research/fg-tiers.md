# Research: shader-only interpolation methods for a Fast and a Best tier around Flow

Ticket [#298](https://github.com/pwn233/xReveal/issues/298), part of the v0.3.0 map [#296](https://github.com/pwn233/xReveal/issues/296). Researched 2026-12-16. This file holds the full notes; the findings comment on #298 is the short form. Nothing here is decided — the verdict by eye comes from the prototype ticket (#302) on real console footage.

Every number below is marked: **[measured]** (xReveal's own runs, with the issue), **[literature]** (a published source, cited), or **[estimate]** (arithmetic from a measured anchor, with the assumption stated and a ±).

---

## 1. The question

Which shader-only interpolation methods could make a cheaper and a better tier around today's Flow, in xReveal's own HLSL and MSL, within the hard budgets (Windows GPU ≤ 20% while On on the RTX 3060 Ti; the M3 holds the refresh; Windows GPU memory ≤ 120 / 290 MB, macOS footprint ≤ 290 / 270 MB while generating; CPU ≤ 5%; no vendor SDKs; same maths in both shader languages; neural weights, if any, in the binary under a permissive license)?

## 2. What exists today (the default, working name **Flow**)

ADR 0003's design, as built in v0.2.0 (`src/platform/windows/framegen.hlsl`, `src/platform/macos/framegen.metal`, the blend mode in `video.hlsl`/`video.metal`):

- **Pre-pass, once per new game frame**: half-res luma pyramid (5 levels, 2×2 box), 8×8 block matching coarse-to-fine (exhaustive ±8 texels at the 1/32 level ≈ ±256 px of full-res reach; ±2 texels per finer level; half-texel refine on the finest), last pair's field as a candidate, 3×3 median of the finest field, per-half-res-pixel select (smoothed vector, match cost, in-place change), global stats (mean A, mean B, mean |A−B| on the coarsest level, mean block residual at the best vectors).
- **Per refresh**: the video pass's second mode samples A and B along the field at the refresh's phase, two-way warp and blend, with guards: scene cut (global residual), fade (unexplained brightness change), HUD still test (3×3 patch), vector-disagreement cross-fade (soft occlusion handling), low-confidence blend.
- macOS runs every pre-pass kernel as a **tile dispatch inside render passes** (threadgroup imaging) — never compute or blit encoders, which cost Metal ~40 MB of GPU-owned memory for the life of the process [#265](https://github.com/pwn233/xReveal/issues/265).

**Measured costs** (30 fps game in a 1080p50 capture, PS5 through the Reference card):

| | Windowed | Fullscreen | Source |
|---|---|---|---|
| Pre-pass, per new game frame | 0.4–0.5 ms (RTX 3060 Ti) | same | [measured] ADR 0003, #258 |
| GPU share, 3060 Ti, Off → On (30→180 Hz) | 2.0 → 8.9% | 2.7 → 10.7% | [measured] spec §4, #258 Round 2 |
| Dedicated GPU, 3060 Ti, Off → On | 89.7 → 98.9 MB | 226.3 → 255.7 MB | [measured] spec §4 |
| M3 refresh GPU busy, typical / pre-pass refresh | ~2.5–3.5 ms | +pre-pass: ~7 ms (worst stretches 12 ms) | [measured] spec §3.3, #265 |
| M3 footprint, Off → On | 173 → 206 MB | 198 → 254.5 MB | [measured] spec §4, #265 |
| macOS FG textures | ~22 MB (two owned NV12 copies + pyramid + field slots) + ~8 MB driver | same | [measured] spec §4 |

**Frame counts while On** (drives every cost below): a 30 fps game filling a 180 Hz screen asks for **150 generated frames/s** on the PC; the M3's 120 Hz screen asks for **90**. The pre-pass runs at the game's rate (30/s at 30 fps content; 60/s at 60); the blend runs every refresh.

**Pixel areas** the two passes see [computed]:
- Pre-pass scales with the **source**: 1080p half-res level 0 = 0.52 Mpix.
- Blend scales with the **window**: PC windowed 1711×974 = 1.67 Mpix; PC fullscreen 3440×1440 = 4.95 Mpix; M3 windowed (2× Retina) 2560×1774 = 4.54 Mpix; M3 fullscreen 3024×1964 = 5.94 Mpix. (xReveal renders at window size; the fill modes map the source into it.)

**GPU peaks** [literature/estimate]: RTX 3060 Ti ≈ 16.2 TFLOPS FP32 (4864 shaders × 2 × ~1.67 GHz boost). M3 (10-core GPU) ≈ 3.5–4 TFLOPS FP32 — an estimate; Apple publishes no TFLOPS (nanoReview lists 3.5; roofline arithmetic gives 3.5–4 at ~1.4–1.5 GHz). Two precision notes that matter below:
- Through **D3D11** there is no packed-fp16 speedup and no tensor-core path on GeForce — shader maths runs at the FP32 rate. (Tensor/matrix intrinsics arrive only via D3D12 Shader Model 6.9 cooperative vectors; xReveal is D3D11.)
- Metal on Apple silicon can execute packed fp16 faster than fp32 (commonly ~2×) — taken as an assumption; it does not change any verdict below.

## 3. Candidate A — the motion-guarded blend (working name **Fast**)

**What it is**: drop the motion search entirely. Keep the global-stats guard (mean A, mean B, mean |A−B| on a coarse luma — needs only a tiny 1/32-res luma reduce, ~0.02 ms [estimate]) and the cut/fade logic. Every in-between frame is `lerp(A, B, t)` with the guards: a cut shows A, then B; a fade blends, which is *the correct model* for a fade.

**Shader work**: the pre-pass shrinks to the luma reduce + stats kernel; `ps_blend`/`blend_fragment` loses the flow fetches, the still test, the disagreement cross-fade and the warp branch. Both languages, small diffs. The A and B history (owned NV12 on macOS, rotated uploads on Windows) stays — the blend needs both frames.

**Cost** [estimate, ±35% — derived by subtracting measured components]: of Flow's +6.9 points of GPU while On (windowed 2.0→8.9), the pre-pass is ~1.35 points (30 × 0.45 ms) and the blend increment ~5.5 points, of which the warp branch and flow fetches are roughly half (only moving pixels take the 4 extra bicubic `shade()` fetches; estimate). Blend keeps the A/B YUV→RGB (the dominant part), drops the rest:

| | Per generated frame @1080p→60 (share of 16.7 ms) | Steady GPU while On (reference setups) | Memory |
|---|---|---|---|
| PC 3060 Ti | ~0.15–0.25 ms (≈1–1.5%) | ≈ 4.5–6% windowed, ≈ 5.5–6.5% fullscreen | dedicated +~4 MB windowed, +~20 MB fullscreen [estimate] |
| M3 | ~0.3–0.5 ms (≈2–3%) | refreshes return to Off-level busy (~2.5–3.5 ms typical); holds 120 Hz easily; the +5 ms pre-pass cost disappears entirely | footprint ~198 windowed / ~246 fullscreen (drops pyramid + field slots ≈ 14 MB; keeps NV12 copies + stats) [estimate] |

**Artifacts on console footage** [reasoning from the shader's own structure; nothing new measured]:
- **Pans**: every moving edge is a double image at t≈0.5 — two frames 33 ms apart superimposed. Reads as permanent motion blur. This is the tier's defining look; some people prefer it (no interpolated textures ever swim), most call it smeary.
- **HUD text**: pixel-perfect — the HUD is identical in A and B, so the blend of identical pixels is the pixel. Best of all tiers on HUD.
- **Particles**: ghosted/double-exposed trails, worse than any warped tier.
- **Scene cuts**: the cut guard shows A then B — correct, as today.
- **Fades**: a blend *is* the fade's model — the strongest tier on fades.
- **Never**: torn fragments, wavy outlines, hole-punched flat walls, vector noise on compression artifacts. Nothing to misfire but the two thresholds.

**Verdict**: fits both machines trivially and removes the M3's tightest cost (the pre-pass). Worth having as the tier that can never warp-artifact — and as the honest answer for people whose games are mostly HUD/fades. Not "cheaper Flow" — a different look, priced at ~3–6% GPU.

## 4. Candidate B — today's Flow (working name **Balanced**, the default)

Unchanged; all measured costs in §2. The map already settled it stays the default and v0.2.0 setups behave identically after updating. Needs no shader work. Residual known artifacts (from #258/#265 tuning): soft cross-fade at occlusion edges, slight swim on fine textures during pans, guard thresholds tuned by eye on the PS5.

## 5. Candidate C — finer flow (working name **Best**)

**What it is**: keep ADR 0003's shape, sharpen the field, and handle occlusion with a principled mask:

1. **4×4 blocks on the finest level** (8×8 elsewhere): ×4 output vectors where detail lives. The finest level dominates the pre-pass — at 1080p it holds 8160 of ~9500 blocks with the heaviest candidate sets ≈ 85–90% of the motion-search fetches [estimate, from the shader's candidate arithmetic]. Two sub-variants, priced apart:
   - **4×4 grid, full 8×8 SAD patch** (overlapping patches — the quality-preserving variant, what block-matching FG conventionally does at finer grids): ≈ 5–6× today's finest-level fetches → **pre-pass ≈ 1.9–2.4 ms** on the 3060 Ti. This is the recommendation.
   - **4×4 grid, 4×4 SAD patch**: 4× the blocks at ¼ the per-candidate cost ≈ 1.4× today's finest-level fetches → **pre-pass ≈ 0.7–0.9 ms**, at visibly weaker matches (a 16-texel patch on the card's compressed luma is thin evidence). The fallback if the budget gets tight at 60 fps content fullscreen.
2. **Quarter-texel refine on the finest level** (today: half-texel; refine candidates ~8 → ~24).
3. **Occlusion handling without a second search**: a motion-verification residual — warp A along +v and B along −v and compare (the forward-backward consistency idea of Sundaram et al., ECCV 2010, applied cheaply) — into a per-half-res-pixel reliability that multiplies the blend's warp weight. A true second search (B→A) was priced and rejected: it nearly doubles the motion cost and would push the PC fullscreen share to the 20% line by itself [estimate].
4. **(Optional, marginal)** a 6th pyramid level: today's coarsest reach is already ±256 px per 33 ms pair ≈ 15,000 px/s [computed]; a 6th level's ±512 px adds little on console footage. Drop unless the prototype shows whip pans still hitting the radius.

**Shader work**: block size becomes a compile-time constant of the same source (HLSL `#define` / MSL function-constant — the maths stays line for line; today's `block_sad` `[unroll]` loops assume a compile-time size), one new verification kernel + a half-res R8 mask texture, the blend weight × verify, both languages. Porting note: 4×4 blocks at 64 threads/block puts 16 blocks in a 16×16 tile = 1024 threads per threadgroup — exactly Metal's limit; use 32 threads/block (512 per tile) [estimate]. The macOS port must stay render-pass tile dispatches — no compute encoders (§2, the 40 MB rule).

**Cost** [estimate, ±30% — fetch-count arithmetic scaled to the measured 0.45 ms anchor]:

| | Per generated frame @1080p→60 (share of 16.7 ms) | Steady GPU while On (reference setups) | Memory |
|---|---|---|---|
| PC 3060 Ti | pre-pass ~1.9–2.4 ms + blend ~0.15 ms ≈ **2.0–2.6 ms (≈12–16%)** | ≈ 13–14% windowed; ≈ 16–17% fullscreen at 30 fps content. **At 60 fps content fullscreen: ~19–20% — at the line.** | dedicated +2–5 MB over Flow ≈ 258–261 MB fullscreen (budget 290) ✅ |
| M3 | pre-pass ≈ 2–4× Flow's +4 ms ≈ **10–16 ms** (≈60–100% of 16.7 ms; pre-passes at 30 fps have 33 ms wall, so the constraint is the refresh, not the frame) | **4×4 likely breaks the 120 Hz hold**: +8–12 ms × 30 pre-passes/s ≈ +240–360 ms/s of GPU on top of today's ~480 ms/s typical — bad stretches (already observed at 8–8.5 ms/refresh) would overflow | footprint +2–5 MB ≈ 256–260 fullscreen (budget 270) ✅ — but only while it stays tile-dispatched |

**The macOS question** (the map's "not yet specified" render-path item): the same shader source at **8×8 blocks with quarter-texel refine + verification** (constants differ, maths identical) costs the M3 ≈ 1.2–1.5× Flow's pre-pass ≈ +4.5–7.5 ms per pre-pass refresh → ≈ 65–75% typical GPU occupancy [estimate, ±40%] — plausibly holds, must be measured. If it doesn't, a middle step down exists (8×8 grid + half-texel + verify, ≈ 1.1× Flow). The rule "an option that can't fit a machine is hidden there" allows hiding Best on macOS instead, but the map also holds "every option works on macOS and Windows"; the parameterized-same-maths route satisfies both, and hiding is the fallback if the prototype measures a miss. ADR 0003 would need a short amendment (same pre-pass shape, one more kernel, per-OS constants) — written when the prototype verdict lands.

**Artifacts vs Flow** [reasoning]:
- **Fixes**: sharper small-motion detail — scrolling text, slow pans, particle positions get their own vectors instead of borrowing an 8×8 block's; fewer torn pixels at occlusion edges (the verification mask replaces part of the disagreement cross-fade with a measured reliability).
- **Risks**: 4×4 SAD on the card's compression noise locks onto noise minima more easily (the 2×2 box downsample and the median fight this; today's zero-vector bias stays); the HUD still test sees finer patches. Net artifact change must be judged by eye in #302.
- **Cuts/fades**: unchanged guards.

**Verdict**: fits the PC (tight at fullscreen 60 fps content — the prototype's binding measurement). On the M3 it fits only as the parameterized variant, if the prototype holds the refresh.

## 6. Candidate D — a small neural interpolator (RIFE / IFRNet-style) — **rejected on cost**

The map allows researching a RIFE-style net in xReveal's own compute shaders as a Best tier. The published costs rule it out by a wide margin on both machines. **[Literature]** (see Sources for every number):

| Model | Params | FLOPs @ 720p (1280×720) | Time @ 720p | Source |
|---|---|---|---|---|
| IFRNet-S | 2.8 M | 0.12 T | 19 ms (V100) | IFRNet, CVPR 2022, Table 1 |
| IFRNet-M | 5.0 M | 0.21 T | 25 ms (V100) | same |
| RIFE (paper v2) | 9.8 M | 0.20 T | 26 ms (V100) | RIFE, arXiv 2011.06294 |
| Practical-RIFE v4.25 (current community line) | 5.66 M | ~0.15–0.25 T [estimate: 5 IFBlocks, channels [192,128,96,64,32]; between IFRNet-S and -M; not published] | — | weights card, Practical-RIFE |
| IFRNet-L (for contrast) | 19.7 M | 0.79 T | 79 ms (V100) | IFRNet Table 1 |

**The arithmetic** [computed from the literature numbers; the conclusion has >50× margin, so estimate error is irrelevant]:

- FLOPs scale per pixel: IFRNet-S ≈ 0.130 TFLOPs/Mpix [computed].
- One generated frame at PC **fullscreen** (4.95 Mpix): 0.64 TFLOPs → **40 ms at 100% util** on a 3060 Ti's 16.2 TFLOPS. Realistic hand-written compute-shader conv without tensor cores lands at 20–40% util → **100–200 ms/frame**. A single frame is already 2.4–12× the whole 16.7 ms budget.
- Steady state, 30→180 Hz = 150 generated frames/s: even the perfect-util 40 ms gives **6,000 ms of GPU per second = 3,700% share** (budget: 20%). Realistic: an order worse. M3 (≈3.75 TFLOPS, 4.54 Mpix windowed, 90 gen/s): ≈ 158 ms/frame at perfect util → **≈ 1,400% share**. Granting every optimistic assumption (perfect util, fp16 at 2× where Metal offers it, a Target cap of 60), it is still several hundred percent over.
- The obvious "cheat" — run the net once per game frame at half res (one t=0.5 frame, crossfade toward it at other phases): 0.32 TFLOPs at 2.48 Mpix → ~20 ms perfect-util on the 3060 Ti, 50–100 ms realistic, × 30/s ≈ **150–300% GPU**. Dead too.
- **Real-world agreement** [literature]: SVP (which ships RIFE for realtime playback) requires ≥ RTX 3080 for 1080p 60–72 fps with ncnn/Vulkan, and an RTX 3060 manages it only via TensorRT's tuned kernels — a full tuned inference engine, on the same card class as the reference PC, barely interpolating one stream at 1080p. xReveal would need 150 hand-written-shader inferences/s at ≥ window size.
- **Precision**: fp16 helps only where the hardware runs it packed (Metal, maybe 2×; not D3D11 on GeForce). INT8/VNNI is a tensor/D3D12-cooperative-vector path — banned. Quality effects of quantization on VFI nets are barely documented; irrelevant given the cost verdict.
- **License** (checked, and *not* the blocker): Practical-RIFE is MIT **including the released weights** (the repo states the linked resources are under the same MIT; Hugging Face mirrors state "MIT (upstream Practical-RIFE, © hzwer)"). IFRNet's repo is MIT. RIFE 4.25 weights are ~23 MB fp32 → ~11 MB fp16 in the binary (app size is tracked, no cap; starter 15.3 MB). IFRNet-S would be ~11 MB fp32 / 5.6 MB fp16. All fine — the cost rules it out before licensing matters.
- **Runtime rule**: "no external runtime dependencies" excludes ncnn/Vulkan (what rife-ncnn-vulkan and mpv use) and TensorRT (what SVP's fast path uses). Hand-porting a 5-block conv net (~50 3×3 conv layers) to HLSL and MSL with line-for-line parity has no known prior art (searched; nothing exists) — a large maintenance burden for a method already 50× over budget.
- Research continues in this direction on CUDA-class hardware (e.g. SG-RIFE, arXiv 2512.18241); none of it changes the shader-only arithmetic.
- A quality risk even if it were free [inference]: these nets train on natural video (Vimeo90K etc.); game HUD text and synthetic particles are out of distribution, so the refinement stage would likely smear the very content the tiers are judged on.

**Verdict: reject.** Not "not now" — it cannot fit the budgets on either machine in shader-only maths, at any precision reachable from xReveal's D3D11/Metal-render-pass stack. The license and weight-size questions the ticket asked are answered (MIT, fine) only to close them out.

## 7. Is a lower-lag mode worth a control? — **Recommendation: no**

The hold is one game frame + a margin (the 95th percentile of measured arrival lags, set a second after the lock) + a room of refresh + 1 ms (≥ 8.5 ms), ≈ +47 ms at 30 fps on the 180 Hz screen [measured, spec §3.3]. Three trims were priced:

1. **Drop the 8.5 ms late-frame room** (−8.5 ms): the Reference card delivers a frame ~7 ms late every 5–20 s [measured, #287]; without the room those were counted late "in bursts, 195 in 3½ minutes" at 180 Hz [measured, #287]. Trades an invisible 8.5 ms for a visible stutter roughly every 5–20 s. Bad trade on this card.
2. **Shorten the margin**: it is the measured 95th percentile of the locked clock; cutting it converts the 5% tail into late frames — the same trade as (1), plus it re-tunes per lock.
3. **Partial extrapolation** (show t > 1 beyond B using A→B): could cut up to ~half a frame of hold (−16 ms at 30 fps), but (a) the game clock's capture-landing jitter — new frames land 0–13.3 ms after their moments at 30-in-50 [measured, spec §3.3] — becomes direct phase error, i.e. judder exactly on pans, the content the tiers are judged on; (b) disocclusion is unrecoverable when predicting past the newest frame (the field knows what left, not what is revealed — the reason every interpolator, including xReveal's, guards rather than extrapolates); (c) the sound-delay machinery and the stated lag are tied to the hold per lock; a second movable term doubles the states. Real-world precedent agrees the trade lands badly: Lossless Scaling's lower-lag/sync settings trade visible artifacts for latency in community testing.

Also a design point: **Quality answers "how is the in-between frame made"; lag answers "when is it held"** — one control that changes both makes its hint line lie. If a future prototype wants to test trim (1) anyway, a temporary env flag in #302 measuring late frames/minute on the Reference card settles it with data; the expected result argues against shipping.

**Recommendation: no lower-lag control in v0.3.0.** Keep the hold fixed per lock; fold nothing into Quality.

## 8. Recommendation

Three tiers, the map's working names, today's Flow the default:

| Tier | What it is | PC while On | M3 | Default? |
|---|---|---|---|---|
| **Fast** (display name suggestion: *Blend*) | motion-guarded blend, no warp | ~4.5–6.5% GPU, no memory concerns | easiest — pre-pass gone; holds with the most headroom ever | no |
| **Balanced** (suggestion: *Motion*) | today's Flow, unchanged | measured 8.9% / 10.7% | measured: holds 120 Hz | **yes** (map-settled; v0.2.0 setups unchanged) |
| **Best** (suggestion: *Fine motion*) | 4×4 blocks + quarter-texel refine + verification-based occlusion mask | ~13–17% at 30 fps content; ~19–20% fullscreen at 60 fps content — the prototype's binding case | same maths at coarser constants (8×8 + quarter-texel + verify) if the prototype holds 120 Hz; else hidden on macOS per the budget rule | no |

**Neural: rejected** (§6). **Lower-lag: no control** (§7).

**What #302 must measure** (the prototype's checklist, in order of decisiveness):
1. **Best on the PC, fullscreen, 60 fps content**: pre-pass ms/frame at 4×4 + quarter-texel + verify; the GPU ≤ 20% line is the go/no-go.
2. **Best on the M3**: the parameterized variant (8×8 + quarter-texel + verify) must hold 120 Hz at the stated lag; measure the pre-pass delta. If cheap to try, 4×4 too.
3. **By eye on the standard clips** (pan, HUD/text, particles, cut, fade): Blend vs Flow (is the ghost look acceptable to the person), and Fine vs Flow (does 4×4 + the verification mask visibly beat 8×8 on scrolling text, particles and occlusion edges, without adding noise-driven wobble).
4. The existing `framegen.rs` unit tests (flow-error and tear tests) re-run against the Fine field.

**For the map's "not yet specified" items**: Best keeps ADR 0003's shape (pre-pass + blend mode) → amend ADR 0003 when the prototype verdict lands, rather than a new ADR; the render-path item resolves as "same maths, per-OS compile-time constants" (or "hidden on macOS" if the measurement fails); the performance box need not name the option for the methods themselves to ship (separate decision).

## 9. Sources

**xReveal (measured anchors):**
- [ADR 0003: Frame generation adds a motion pre-pass](https://github.com/pwn233/xReveal/blob/main/docs/adr/0003-frame-generation-motion-pre-pass.md) — design, 0.4–0.5 ms pre-pass, macOS tile-dispatch rule
- [spec v1 §3.3/§4](https://github.com/pwn233/xReveal/blob/main/docs/spec/v1.md) — cadence, hold, guards, measured budget tables (#258 Round 2, #265), FG texture memory
- [#258](https://github.com/pwn233/xReveal/issues/258) (method prototype), [#265](https://github.com/pwn233/xReveal/issues/265) (build + M3 measurements, 40 MB encoder cost), [#287](https://github.com/pwn233/xReveal/issues/287) (late-frame room), [#286](https://github.com/pwn233/xReveal/issues/286), [#293](https://github.com/pwn233/xReveal/issues/293) (cadence)
- Shaders: `src/platform/windows/framegen.hlsl`, `src/platform/macos/framegen.metal`, the blend mode in `src/platform/windows/video.hlsl` / `src/platform/macos/video.metal`, `src/platform/windows/framegen.rs` (5 levels, texture sizes)

**Methods and costs (literature):**
- RIFE: *Real-Time Intermediate Flow Estimation for Video Frame Interpolation* — [arXiv 2011.06294](https://arxiv.org/html/2011.06294v12) — 9.8 M params, 0.20 TFLOPs @720p, 26 ms @720p on V100; IFNet = 3 IFBlocks, no cost volume
- [Practical-RIFE](https://github.com/hzwer/practical-rife) — MIT, weights under the same MIT ("The content of these links is under the same MIT license as this project"); v4.25 weights: 5.66 M params, fp32 ~23 MB ([HF mirror card](https://huggingface.co/mlx-community/RIFE-4.25), 5 IFBlocks, channels [192,128,96,64,32]); [rife-ncnn-vulkan](https://github.com/nihui/rife-ncnn-vulkan) is the ncnn/Vulkan runtime route (external dependency)
- IFRNet: *Intermediate Feature Refine Network for Efficient Frame Interpolation*, CVPR 2022 — [arXiv 2205.14620](https://arxiv.org/abs/2205.14620), Table 1 (all Params/FLOPs/time rows quoted in §6; V100, 720p), [repo (MIT)](https://github.com/ltkong218/IFRNet)
- SVP RIFE docs: [svp-team.com/docs/rife-ai](https://www.svp-team.com/docs/rife-ai) — realtime 1080p needs ≥ RTX 3080 (ncnn) / ≥ RTX 3060 (TensorRT); 4.6 ~10–15% slower than 4.4
- Forward-backward consistency for occlusion: Sundaram, Brox, Keutzer, ECCV 2010 ([PDF](https://lmb.informatik.uni-freiburg.de/people/brox/pub/sundaram_eccv10.pdf)); also NVIDIA Optical Flow SDK ships FB-flow for the same reason ([blog](https://developer.nvidia.com/blog/whats-new-in-optical-flow-sdk-3-0))
- [FidelityFX Optical Flow 1.1.2](https://gpuopen.com/manuals/fidelityfx_sdk/techniques/optical-flow) — the MIT family xReveal's shader was designed after (8×8 blocks, hierarchical)
- SG-RIFE ([arXiv 2512.18241](https://arxiv.org/html/2512.18241)) — the real-time-neural direction continues on CUDA-class paths
- Apple M3 GPU ≈ 3.5–4 TFLOPS FP32 [estimate]: [nanoReview M3 vs M5 GPU](https://nanoreview.net/en/gpu-compare/apple-m5-gpu-10-core-vs-apple-m3-gpu-10-core), [M5 roofline analysis](https://www.michaelstinkerings.org/apple-m5-gpu-roofline-analysis) (128 lanes/core, ~1.4–1.5 GHz); RTX 3060 Ti 16.2 TFLOPS FP32 (NVIDIA spec)
- Lossless Scaling latency/artifact trade context: [r/losslessscaling slow-motion test](https://www.reddit.com/r/losslessscaling/comments/1ijd9m6/testing_input_lag_on_lossless_scaling_lsfg_30), [Tom's Hardware on LSFG 3 latency](https://www.tomshardware.com/video-games/pc-gaming/lossless-scaling-3-update-touts-greatly-improved-latency-and-performance-universal-frame-gen-tool-boasts-24-percent-reduced-latency)
