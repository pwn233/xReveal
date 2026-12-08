# Presenting generated frames at the monitor's refresh (issue #254)

Question: how can xReveal present generated (in-between) frames at the monitor's refresh, on its own surfaces, without hurting latency or CPU? Per OS: vsync timing and one draw per refresh; non-integer ratios; VRR/ProMotion; CPU/wakeup cost and zero cost when Off; stats timestamps.

Scope of reading: `docs/spec/v1.md` §3.3, §3.4, §4; `src/video/timing.rs`, `slot.rs`; `src/platform/{macos,windows}/{render,surface}.rs`; Apple SDK headers (macOS 26+ SDK on this machine, read locally); Microsoft Learn; mpv source/manual.

Evidence legend: **[P]** primary source read directly. **[M]** measurement by a third party (not primary, but empirical). **[S]** secondary write-up. **[I]** my inference, needs a device test.

---

## 0. Short answer

- **macOS:** drive "On" from a display link (`NSView.displayLink` / `CAMetalDisplayLink`, macOS 14+), requesting a fixed rate with `preferredFrameRateRange`. Keep today's frame-driven loop untouched for Off. The unknown that decides the design is the **latency lead** of the display-link path (see 1.3); measure it before committing.
- **Windows:** the existing waitable swap chain already is a refresh-driven loop. When On, change only *what happens per wakeup*: draw a frame at the current phase and `Present(1)` every refresh. No timer or `WaitForVBlank` needed.
- **Non-integer ratios:** "On = fill the refresh" holds up, but only if generated frames are placed at **phase-correct positions** (the display-resample / SVP "uniform" approach), not by repeating or by "largest whole multiple". The whole-multiple fallback is *worse* than it looks on a fixed-rate display: 50 -> 100 fps on a 120 Hz screen repeats a frame every 6th refresh, which is judder. See section 3.
- **Cost:** CPU is fine (est. well under 1% of the machine for the loop itself). **GPU is the real risk**: the video pass runs 2-3.6x as often, plus the interpolation pass; the GPU ≤10% budget is not waived in the issue text, only latency. Flag this.

---

## 1. macOS

### 1.1 What the code does today

- `surface.rs:41-46`: `displaySyncEnabled = false`, `maximumDrawableCount = 2`.
- `render.rs:205-221`: `nextDrawable()` on the video thread, encode, `addPresentedHandler` reads `presentedTime`, `presentDrawable`. One present per real frame. No display link.
- `timing.rs::run_video_loop`: blocks on `slot.take()`. Zero wakeups when no frames arrive.

### 1.2 The APIs (all read from the local SDK headers [P])

| API | Availability | What it gives |
|---|---|---|
| `NSView/NSWindow/NSScreen.displayLink(target:selector:)` returning `CADisplayLink` | macOS 14.0+ (`CADisplayLink.h`: `API_AVAILABLE(macos(14.0))`; `+displayLinkWithTarget:` is `API_UNAVAILABLE(macos)`) | Callback each vsync, tracks screen changes for the view/window. "If the view is hidden, or not on any display, the callback will not be invoked." (`NSView.h:656-662`). Fields: `timestamp`, `duration`, `targetTimestamp` ("the next timestamp that the client should target their render for"), `paused`, `preferredFrameRateRange` |
| `CAMetalDisplayLink(metalLayer:)` | macOS 14.0+, iOS 17 (`CAMetalDisplayLink.h`) | Delegate gets a `CAMetalDisplayLinkUpdate` with the **drawable already acquired**, `targetTimestamp` and `targetPresentationTimestamp`. Properties: `preferredFrameLatency` (float), `preferredFrameRateRange`, `paused`. `addToRunLoop:forMode:` |
| `CVDisplayLink` | **Deprecated since macOS 15.0** (`CVDisplayLink.h`: "use NSView.displayLink..."). Fires on its own high-priority thread | Not recommended; also had pacing problems on ProMotion (Flutter issue below) |
| `MTLDrawable presentAtTime:` / `presentAfterMinimumDuration:` | `presentAtTime` old; `presentAfterMinimumDuration` macOS 10.15.4+ | `presentAtTime`: "Present this drawable at the given host time". Header note on `MTLDrawablePresentedHandler`: with `presentAtTime`/`presentAfterMinimumDuration`, `presentedTime` "might include delays to meet your specified present time" |
| `MTLDrawable.presentedTime` | macOS 10.15.4+ | "The host time that this drawable was presented on screen. Returns 0 if a frame has not been presented or has been skipped." (already used) |
| `CAMetalLayer.displaySyncEnabled` | macOS only | "controls if this layer and its drawables will be synchronized to the display's Vsync. Default YES" (`CAMetalLayer.h:140`). Already NO in xReveal |
| `NSScreen.maximumFramesPerSecond`, `minimumRefreshInterval`, `maximumRefreshInterval`, `displayUpdateGranularity` | macOS 12+ | Learn the refresh range without a link (`NSScreen.h:102-130`) |

Apple's DTS engineer (forum) says to prefer `CAMetalDisplayLink` over `CADisplayLink` for frame pacing, and that two drawables are acceptable on macOS if the frame budget holds [S, Apple staff]: https://developer.apple.com/forums/thread/763426

URLs (docs pages are JS-rendered and could not be fetched as text; the headers above are the same content):
- https://developer.apple.com/documentation/quartzcore/cametaldisplaylink
- https://developer.apple.com/documentation/quartzcore/cadisplaylink
- https://developer.apple.com/documentation/quartzcore/cametallayer/displaysyncenabled
- https://developer.apple.com/documentation/metal/mtldrawable
- https://developer.apple.com/documentation/appkit/nsscreen (variable refresh properties)

### 1.3 The open problem: display-link lead time

A display link wants you to submit work *ahead* of the target time. Measured on a MacBook Pro M2 Max, **macOS 27 beta**, a minimal app [M]:
- Windowed `CAMetalDisplayLink` targets frames **3 refreshes ahead of the callback at 60 Hz (49.8 ms) and 5 ahead at 120 Hz (41.5 ms)**; windowed frames reach the screen one refresh *after* the target. Fullscreen lands on target (direct scan-out). Default `preferredFrameLatency` was 2; Apple accepts only 1.0 and 2.0. https://github.com/rrva/metal-display-link-pacing
- Chromium's own comment in `ca_metal_display_link_mac.mm` says the same order of magnitude (~5 frames ahead at 120 Hz, ~2 at 60 Hz) with `preferredFrameLatency = 1`: https://chromium.googlesource.com/chromium/src/+/refs/heads/main/ui/display/mac/ca_metal_display_link_mac.mm

What this means for xReveal [I]: the *target* is far in the future, but the lead is a property of the compositor pipeline, not of the link. Spec §3.3 already measured the same pipeline without a link: windowed composes two refreshes ahead (`min-quanta 2`), macOS fullscreen one, giving a ~5 ms xReveal share when present-on-arrival. So "waking on a display link" does not by itself add 40 ms; what costs is **presenting content that is timed for the target**. If xReveal uses the link only as a *clock* (wake, draw the interpolated frame for `targetPresentationTimestamp`, `present` immediately), end-to-end is roughly today's plus the interpolation hold (one source frame, 17-20 ms). If it uses `presentAtTime(targetPresentationTimestamp)`, it may wait out the lead. Which one holds is unknown; **run the three-way measurement in 1.6 before choosing.**

### 1.4 Driving one draw per refresh

Recommended on macOS (On only):

1. Create a `CAMetalDisplayLink` on the existing `CAMetalLayer` (or `NSView.displayLink` if the drawable acquisition must stay in xReveal's code). Add it to a run loop owned by the **video thread** (the thread already owns the layer and calls `nextDrawable`). Chromium does the same: link added to the creating thread's run loop, started paused, unpaused on register, `invalidate()` in the destructor because the run loop retains the target.
2. Delegate callback does: pick the interpolation phase from `targetPresentationTimestamp` (section 3), encode the frame, present.
3. `displaySyncEnabled = false` and 2 drawables stay. With `CAMetalDisplayLink` the system hands over the drawable in the callback, which removes the `nextDrawable()` stall that Apple-forum posters hit at 120 Hz.
4. Threading caveat [M]: moving the link off the main thread onto a dedicated thread raised missed refreshes from 0.0% to 1.6% at 60 Hz in the rrva test (run-loop wake latency on a plain thread); not isolated at 120 Hz. Plan to measure missed refreshes with xReveal's own `presentedTime` stats.
5. `CADisplayLink` from `NSView.displayLink` is the fallback if `CAMetalDisplayLink`'s drawable ownership clashes with xReveal's pool (the zero-copy IOSurface texture cache does not care which drawable it targets).
6. A third option avoids any link: derive the vsync grid from the `presentedTime` values xReveal already records plus `NSScreen.maximumFramesPerSecond`, and sleep to `next_grid - slack`. No new API, but needs a PLL and breaks on ProMotion rate changes. Keep as a fallback only.

Minimum OS: links need macOS 14. The spec's macOS floor decides whether On is hidden on older macOS (check the "Supported macOS" statement in spec §3.8).

### 1.5 ProMotion / VRR on the MacBook (120 Hz)

- ProMotion is not a fixed 120 Hz. `NSScreen.minimumRefreshInterval` / `maximumRefreshInterval` differ on it, and `displayUpdateGranularity` says: "The display will update at the next boundary defined by the granularity, after the minimum refresh interval has been reached. When 0, the display can update at any time between the minimum and maximum" (`NSScreen.h:122-126`) [P]. Fixed-rate modes return the refresh interval as granularity.
- The system chooses the rate from what content asks for. `CAFrameRateRange` is the request: `CADisplayLink.preferredFrameRateRange` "if the range contains the same minimum and maximum frame rate, this property is identical to preferredFramesPerSecond. Otherwise, the actual callback rate will be dynamically adjusted to better align with other animation sources" (`CADisplayLink.h`) [P]. So with a *range*, macOS may deliver fewer callbacks than the monitor maximum; with min = max = 120 it will not.
- Chromium notes the system "typically picks a frame rate that is a factor of the display's maximum refresh rate" [S via Chromium source].
- Apple said in the Chromium ProMotion bug that ProMotion adapts 24-120 Hz and is capped at 60 Hz in Low Power Mode: https://issues.chromium.org/issues/40202100 [S].

Consequences for xReveal [I]:
- While On, request a **fixed** range (`min = max = preferred = screen.maximumFramesPerSecond`, e.g. 120). Otherwise the generated frames can be wasted when the system settles to 60 or 80 Hz.
- On a ProMotion panel, a whole-multiple fallback like 100 fps cannot be presented at a clean 100 Hz: if granularity is 1/120 s, frame durations come in multiples of 8.33 ms, so 100 fps = a 5-6 pattern again. So VRR on the Mac does **not** rescue integer fallbacks; verify `displayUpdateGranularity` on the M3 (likely 1/120).
- Low Power Mode / external 60 Hz screen: the achievable ratio changes. Re-read `maximumFramesPerSecond` on screen change and on power-mode change; the On label should read the live refresh.
- Off: do nothing. No frame rate range is set, as today.

### 1.6 Experiments to run on the M3 (before building)

1. Same 50 and 60 fps source, three presenters: (a) today's present-on-arrival (baseline ~5 ms xReveal share windowed, ~4-6.5 fullscreen per spec §3.3); (b) `CAMetalDisplayLink` callback + immediate `present`; (c) `CAMetalDisplayLink` + `presentAtTime(targetPresentationTimestamp)`. Record `presentedTime - targetPresentationTimestamp` and missed refreshes, windowed and Fullscreen, `preferredFrameLatency` 1 vs 2.
2. `displayUpdateGranularity` and refresh actually used while presenting at 120 with `CAFrameRateRange(120,120,120)` and with the default range.
3. CPU of the video thread at 120 callbacks/s (Activity Monitor and xReveal's `state` driver).

---

## 2. Windows

### 2.1 What the code does today

- `render.rs:240-292`: flip-model (`FLIP_DISCARD`) swap chain, `FRAME_LATENCY_WAITABLE_OBJECT`, `SetMaximumFrameLatency(1)`; each frame: `WaitForSingleObjectEx(frame_latency, 1000)`, draw, `Present(1, 0)`.
- `record_present` (render.rs:303-329) matches presents to `GetFrameStatistics` `PresentCount` / `SyncQPCTime`.

### 2.2 The APIs

| API | Facts |
|---|---|
| Waitable object | "Returns a waitable handle that signals when the DXGI adapter has finished presenting a new frame... Use the waitable handle with `WaitForSingleObjectEx` to synchronize rendering of each new frame with the end of the previous frame. For every frame it renders, the app should wait on this handle before starting any rendering operations." https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_3/nf-dxgi1_3-idxgiswapchain2-getframelatencywaitableobject [P]. With `Present(1)` every refresh and max latency 1, the wait is released about once per refresh, so it *is* a vsync clock. |
| `Present(SyncInterval, flags)` flip model | 1..4: "Synchronize presentation for at least n vertical blanks"; 0: "Cancel the remaining time on the previously presented frame and discard this frame if a newer frame is queued". Queue example in the remarks. https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiswapchain-present [P] |
| `GetFrameStatistics` | Works for flip-model swap chains (windowed too); "Statistics are not reliable in many multiple monitor scenarios, as well as scenarios where other fullscreen apps are running"; may need `DwmFlush` first on Hardware Flip Queue systems. https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiswapchain-getframestatistics [P] |
| `DwmGetCompositionTimingInfo(NULL, &info)` | Windows 8.1+: hwnd "must be set to NULL". `DWM_TIMING_INFO` has `rateRefresh`, `qpcRefreshPeriod`, `qpcVBlank` ("QPC value before the vertical blank"), `cRefresh`, `cDXRefresh`, `cRefreshNextDisplayed`, `cFramesLate`, `cFramesMissed`. https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmgetcompositiontiminginfo and https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ns-dwmapi-dwm_timing_info [P]. DWM-wide, not per swap chain. |
| `IDXGIOutput::WaitForVBlank` | "Halt a thread until the next vertical blank occurs." No further guarantees in the docs. https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgioutput-waitforvblank [P]. Do **not** use: it blocks a thread with no latency guarantee versus the compositor, and the waitable object already provides the pacing. |
| Composition / flip | A flip-model windowed swap chain can go DirectFlip / Independent Flip (the DWM sleeps) when buffers match the screen and the window covers it; with MPO it can also work for a smaller window. "When in Independent Flip mode, you can get down to 1 frame of latency... with graceful fallback to the minimum possible when composed." https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/for-best-performance--use-dxgi-flip-model [P] |

### 2.3 Driving one draw per refresh

Recommended on Windows (On only), reusing the loop that exists:

```
loop {
    WaitForSingleObjectEx(frame_latency)           // released ~once per refresh
    slot.try_take()  -> if new real frame: B = new, A = previous B   // non-blocking
    phase = f(now/target vsync, A, B)              // section 3
    draw(A, B, phase)                              // interpolated or real
    Present(1, 0)
}
```

- The only change from today is `slot.take()` (block until a source frame) becoming a non-blocking take, with the waitable doing the blocking. No `timeBeginPeriod`, no timer, no `WaitForVBlank`.
- **Next vsync time:** it is the display time of the frame being submitted. With max latency 1 and an empty queue it is the next vblank after the wake. Get the grid from the stats xReveal already reads: `SyncQPCTime` is the vblank time of the last presented frame; add `n * period`, where `period` comes from `qpcRefreshPeriod` (DWM) or the median of `SyncQPCTime` deltas; `n` is calibrated by comparing predicted vs reported times (1 expected). [I]
- **Phase accuracy only needs to be ~0.1 of a refresh** to be smooth; the display time is not needed to the microsecond because the grid is regular.
- **Missed-refresh handling:** if `PresentCount` advance shows a skipped refresh (`SyncRefreshCount` jumps by 2), keep phase based on the *measured* display time rather than a counter, so motion stays correct after a hiccup.
- **VRR / G-Sync / FreeSync (3440x1440 @ 180 Hz monitor):** Microsoft's VRR page says VRR "requires tearing to be enabled" and `DXGI_PRESENT_ALLOW_TEARING` "can only be used with sync interval 0" https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/variable-refresh-rate-displays [P]. xReveal presents with sync interval 1, so the driver treats it as a fixed-rate refresh (at the mode's maximum, 180 Hz) and the app sees a fixed 180 Hz grid. VRR does not change the design. (Whether NVIDIA G-Sync "windowed" mode engages with sync-interval-1 flip presents is driver behaviour; check on the 3060 Ti by reading `SyncQPCTime` deltas.) [I]
- **An alternative that does use VRR:** presenting with sync 0 + `ALLOW_TEARING` at exactly the source-multiple rate (e.g. 100 fps on a 180 Hz G-Sync screen) would make integer multiples exact. It changes spec §3.3 "there is no tearing mode" and needs a precise sleeping loop; out of scope, but it is the only way integer fallbacks become judder-free on Windows. [I]
- **Windowed vs fullscreen:** presents do not need a different path; Independent Flip engages in Fullscreen (or a borderless window covering the screen with matching buffers) and removes composition latency. Spec's xReveal Windows child window (own swap chain, no redirection bitmap) is already flip-eligible.

### 2.4 Experiments on the PC

1. Log `SyncQPCTime` deltas while On at 180 Hz for 60 s: confirm 5.555 ms steps, count `SyncRefreshCount` skips.
2. Confirm that `WaitForSingleObjectEx` releases once per refresh when every wakeup presents with `Present(1)`, in Windowed and Fullscreen (Independent Flip), with PresentMon (named in the MS page above).
3. Per-refresh CPU of the video thread at 180 wakeups/s (Task Manager / ETW).

---

## 3. Non-integer ratios (50 -> 120, 60 -> 144, 50 -> 180)

### 3.1 How the references do it

- **mpv, `--interpolation` + `--tscale`** (`video/out/gpu/video.c`, `DOCS/man/options.rst`) [P]. mpv does **not** generate motion; it blends neighbouring real frames with a temporal filter. Per refresh it computes `mix = vsync_offset / ideal_frame_duration` (the refresh's position inside the source frame interval) and blends the two frames by that weight (`video.c` ~3486-3519; `--tscale=oversample` is the default and "sharpest/least smooth", `linear`, `catmull_rom`, `mitchell`, `gaussian`, `bicubic` get smoother/blurrier). Docs: "Reduce stuttering caused by mismatches in the video fps and display refresh rate (also known as judder)... requires `--video-sync` display-* modes." So: **every refresh gets its own phase; no repeat pattern is needed**.
- mpv `--video-sync=display-resample`: speeds the video by a small amount to make the source rate an exact multiple of the display rate when within `--video-sync-max-video-change` (default 1%), and "tries multiples as well: playing 30 fps video on a 60 Hz screen will duplicate every second frame. Playing 24 fps video on a 60 Hz screen will play video in a 2-3-2-3-... pattern." `--interpolation-threshold` (default 0.01): interpolation switches off when `abs(disphz/vfps - 1) < threshold`, e.g. 60.00 fps video on 59.94 Hz [P]. https://mpv.io/manual/master/#options-video-sync and https://github.com/mpv-player/mpv/blob/master/DOCS/man/options.rst
- **madVR smooth motion**: frame **blending** at the display rate, "not interpolation"; activates only when refresh is not (close to) a multiple of the frame rate. Weights are position-based. [S] (madVR is closed source; Doom9/AVS threads): https://forum.doom9.org/showthread.php?p=1709584
- **SVP** (motion-compensated): "Uniform" mode spaces generated frames evenly (24->60 = `1mmmm1mmmm`, i.e. 2.5x), while 1m/2m/adaptive modes trade smoothness for fewer artifacts. "Most frames end up interpolated, so artifacts are more visible" with fractional factors; best practice is to make the refresh a multiple of the source. Target options include x2, x2.5, x3, fixed rates, and a `frc.target.tolerance` to snap to an integer factor [S]: https://www.svp-team.com/wiki/Manual:All_settings and https://www.svp-team.com/forum/viewtopic.php?id=3549
- **Lossless Scaling (LSFG)**: "Fixed" multiplier (x2, x3...) vs "Adaptive" target FPS (it varies the multiplier to hit e.g. 144 from 60, a non-integer ratio, "smoothest pacing but the heaviest mode"; fixed is lighter and gives better image quality since a smaller proportion of frames is generated; adaptive introduced with LSFG 3) [S, not first party]: https://www.notebookcheck.net/You-Should-Be-Modding-Lossless-Scaling-Optimization-Guide.1295503.0.html . I could not reach the official Steam guide text.

### 3.2 What "good" means

Two failure modes at a non-integer ratio:
1. **Repeat judder (3:2 style):** the refresh shows the nearest real or generated frame, so some frames last longer. 50 -> 120: 2.4 refreshes per source frame, giving 2-3-2-3-2 holds. Visible as periodic stutter in pans.
2. **Phase-correct generation:** each refresh shows the image at its true time position. 50 -> 120 phases per refresh: 0, 0.417, 0.833, 0.25, 0.667, 0.083... (step = 50/120). Motion advances evenly; the cost is that *no refresh except phase 0 is a real frame*, so all but 1 in 12 are generated (see 3.4), which is how the SVP and LSFG adaptive modes behave and why they show more artifacts.

### 3.3 Verdict on "On = fill the monitor's refresh"

**It holds up, provided phase-correct generation is used for every ratio; the "whole multiple" fallback should not be the plan for fixed-rate displays.**

| Case | Ratio | Phase-correct | Whole multiple fallback |
|---|---|---|---|
| 60 -> 120 (Mac) | 2.0 | phases 0, 0.5 | same, exact |
| 60 -> 180 (PC) | 3.0 | 0, 1/3, 2/3 | same, exact |
| 50 -> 120 (Mac) | 2.4 | 0.417 steps, cycle of 5 source frames per 12 refreshes | 2x = 100 fps on a 120 Hz grid -> a repeated frame every 6th refresh (judder), unless the refresh itself can change (VRR / mode switch) |
| 50 -> 180 (PC) | 3.6 | 0.278 steps, cycle 5 source frames per 18 refreshes | 3x = 150 fps on 180 Hz -> repeat every 6th refresh |
| 60 -> 144 | 2.4 | 0.417 steps | 2x = 120 on 144 -> repeat every 6th refresh |

So the fallback is smooth *only* if it is allowed to run at a refresh the display can actually hold (a lower display mode or VRR), which xReveal does not control on either OS in v1. [I]

Recommendation: **keep On = fill the refresh and use phase-correct generation for all ratios.** Treat a pure repeat-free fallback only as an automatic degrade when the GPU cannot sustain generation at the refresh (fewer generated frames per refresh is not possible on a fixed grid, so the degrade is "turn Off with a notice"). The "adaptive" label in the decided design is then simply "uniform phases", not a separate algorithm.

### 3.4 Quality and cost notes (non-integer)

- With phase-correct pacing at 2.4x, only 1 of 12 refreshes at 120 Hz lands exactly on a real frame. Everything else is interpolated: quality (blur ghosting) matters more than at 2x/3x where half or a third of refreshes can be near-real. Offer no extra setting; ship the better quality algorithm.
- **Interpolation needs the *next* real frame (B).** Showing phase p between A and B means output lags capture by at least one source frame (17-20 ms) plus the compositor. This is the "latency budget waived" in the decision; the Stats overlay will show it, which is honest. The alternative, extrapolation from A and a motion estimate with no waiting, avoids the lag but is artifact-prone (mpv/madVR/SVP all wait for the next frame for this reason). [I]
- **Source jitter:** capture timestamps from the card are not perfectly regular (USB isochronous). Phase should be computed from a **smoothed source timeline** (fit `t_k = t_0 + k * interval` via the existing `frame_interval()` median) rather than raw `capture`, else jitter turns into visible wobble at fractional ratios. If the source frame count is skipped (dropped frame in `slot`), show the previous interval's phase stepping and fall back to repeat A once. [I]
- **Source rate detection:** On needs a stable `frame_interval`; `FrameStats::frame_interval()` already exists (median of recent capture intervals). Re-detect on Video format changes (spec §2.4).

---

## 4. CPU, wakeups and "zero cost when Off"

### 4.1 Cost model (estimates, [I]; to be measured)

Today the video thread wakes per real frame (50-60/s) and does decode (Windows MJPEG), upload, one draw, one present. On wakes: 120/s (Mac) or 180/s (Windows), each wake does one draw + present and, on ~2 of 5 refreshes, a decode/upload as well.
- A Metal encode + commit + present is on the order of 100-300 us of CPU; a D3D11 draw + `Present` likewise. 180 x ~0.3 ms ~ 5% of **one** core, well under the spec's 5% **of the whole machine** on any multi-core CPU, as long as nothing per-wake allocates. Decode and upload (Windows MJPEG, ADR 0002) stay at the source rate, not the refresh rate: decode once, keep the decoded `A` and `B` textures, run only the interpolation + draw per refresh.
- Timer/wake granularity: a display link or waitable wake is a kernel-signalled event, not a polling loop; no `sleep(1ms)` spin. Idle if the source stops: macOS `paused = true` when no frames arrived for ~250 ms (the existing IDLE constant in `timing.rs`); Windows: `WaitForSingleObjectEx` still returns every refresh, so after the source stops (No signal screen, spec §2.8) fall back to the blocking `slot.take_timeout`. Otherwise an idle On session burns 180 wakeups/s on a black frame.

### 4.2 GPU and memory (hard ceilings in the decision are CPU and memory)

- **GPU:** the one video pass costs ~6% - ~14.5% per spec §4 depending on macOS clocks. 3x the draws, plus an interpolation pass, can break the **GPU ≤ 10%** budget. The issue says latency is waived and "CPU and memory ceilings hard"; GPU is not mentioned. Decide explicitly whether the GPU budget is waived too, or add a fallback (generate at lower internal resolution, as LSFG does with its "resolution scale" setting [S]).
- **Memory:** needs a second source texture (the previous frame) at least, plus any interpolation intermediates. **macOS pitfall from spec §3.4:** capture buffers come from the card's small IOSurface pool (USB2 Video uses two buffers) and xReveal caches wrapped textures by IOSurface ID. Holding the previous capture buffer until the next one arrives would starve the card's pool. Copy `A` into an xReveal-owned texture on the GPU (blit) before the buffer is returned; ~8 MB at 1080p BGRA, ~3 MB NV12. That is fine against the ceilings (macOS 290 MB Windowed, Windows GPU 120 MB). The generated frame needs no extra drawable (draw straight into the layer's/swap chain's backbuffer). [I]

### 4.3 Zero cost when Off

- Keep `run_video_loop` as is for Off: it blocks in `slot.take()`; no display link exists; no extra textures allocated.
- On is a second loop mode behind the same surface. Switch by the control: create the display link (macOS: `CAMetalDisplayLink`, started paused, added to the video thread's run loop) and the second texture lazily, on enabling; `invalidate()` and free the texture on disabling. On Windows nothing new is created except the second texture, because the waitable object already exists.
- The Off path must not even test a refresh counter per frame. Take the mode decision once per loop iteration, as `run_video_loop` already does with the delay settings (`lock(delay)`).
- The picture-delay stage (§3.3) interacts: with Buffering or negative A/V offset the delay holds frames until `capture + delay`; in On, `A` and `B` must come out of that stage in order. Easiest: **On disables or integrates the delay stage's queue** (it is already a queue of timed frames and `take_due` returns only the newest due frame, which would drop `A`). Needs a design decision for the follow-up issue.

---

## 5. Stats and timestamps for generated frames

Spec §3.3: capture time and present time on one host clock feed the Stats overlay and latency budget. `FrameStats::presented(stamps, present, estimated)` records one sample per presented frame today.

Proposal [I]:
- **Real fps** (Stats "Real fps", from capture intervals): unchanged, computed from *real* frames only. Do not record generated frames there.
- **Shown fps** (new row only while On): count of presents per second (`presentedTime` on macOS, `SyncQPCTime` / `PresentCount` on Windows), expected = the monitor's refresh; shows missed refreshes.
- **Capture -> screen latency**: the generated frame at phase p between A and B represents source time `t_A + p * interval`; use that as its `capture` stamp. For *each presented frame* record `present - (t_A + p*interval)`. This is the real "content age" and includes the added hold (>= one source interval). Because most of the lag is the interpolation wait, p50 will read around one source frame more than Off; correct and expected. The latency budget (§4) is waived while On, so only report it.
- **xReveal's share (arrival -> screen)** for a generated frame: `present - B.arrival` (the time the data it needs completed the pair), keeping the metric about xReveal's processing and not about content age. Report both only if the overlay has room; otherwise only capture -> screen.
- **Late / dropped:** "late" today is `present - arrival > frame interval`; with generation On it would flag nearly every frame. Define late while On as `present - target_vsync > 1 refresh` (macOS: `presentedTime - targetPresentationTimestamp`; Windows: measured vs predicted `SyncQPCTime`), i.e. a **missed refresh**. Keep `dropped` for source frames replaced in the slot.
- **Estimated flag:** unchanged (`present_time_estimated`).
- Percentiles windows (`WINDOW = 240`) hold ~2 s at 120 Hz instead of 4 s at 60; consider raising to ~600 while On, or keep memory identical by sampling real frames only for latency and counting refreshes separately. Memory stays trivial either way.

---

## 6. Recommended pacing design per OS

### macOS (target: M3 ProMotion 120 Hz, macOS 26)
1. Off: unchanged.
2. On: video thread owns a `CAMetalDisplayLink` (paused until On). Callback: `targetPresentationTimestamp` -> phase from the smoothed source timeline -> encode (one pass if p = 0 else interpolation + colour pass) -> `presentDrawable`. Start with immediate `present` (not `presentAtTime`); run the 1.6 experiment before choosing.
3. Set `preferredFrameRateRange = (max, max, max)` with `max = NSScreen.maximumFramesPerSecond`, only while On. Re-evaluate on screen/power change.
4. Hold the previous frame in an xReveal-owned texture (GPU copy), not the card's IOSurface.
5. Pause the link if the source goes silent; invalidate it on Off.
6. Keep `displaySyncEnabled = false`, 2 drawables.
7. Fallback if the link's lead hurts more than expected: derive the grid from `presentedTime` and sleep (1.4 item 6).

### Windows (target: 3060 Ti, 3440x1440 @ 180 Hz)
1. Off: unchanged.
2. On: same loop shape, `WaitForSingleObjectEx(frame_latency)` -> non-blocking `slot.try_take()` -> phase from the smoothed source timeline and the predicted vblank (`SyncQPCTime` grid, optionally cross-checked with `DwmGetCompositionTimingInfo`) -> draw -> `Present(1, 0)`. `SetMaximumFrameLatency(1)` stays.
3. No `WaitForVBlank`, no tearing, no `ALLOW_TEARING`; VRR does not matter at sync interval 1.
4. Independent Flip in Fullscreen/borderless gives the lowest composition cost (verify with PresentMon).
5. Idle: fall back to blocking take when no source frames arrive.

### Both
- Same phase planner in `src/video/` (pure, unit-testable): input = source timeline + refresh grid + target time, output = (A, B, phase) or "repeat A". Platform code supplies the clock and presents.
- Show the real ratio (e.g. "50 -> 120, 2.4x") in the control's help text; no separate "adaptive" setting.

---

## 7. Open questions and where the evidence is weak

1. macOS display-link lead (1.3): only one third-party measurement, on macOS 27 beta / M2 Max; no Apple text beyond the header note "the final latency may be bigger... windowed modes" (as quoted in that repo). Needs the 1.6 experiment on the M3.
2. `displayUpdateGranularity` on the M3 ProMotion panel is unknown; assumed 1/120 s.
3. Whether `preferredFrameRateRange` min=max=120 is honoured and keeps the panel at 120 when other layers (GPUI) idle; Apple docs not fetchable as text here.
4. Windows: behaviour of G-Sync/FreeSync with sync-interval-1 flip presents in windowed borderless; the Microsoft VRR page covers the tearing path only.
5. Quality: simple blending (as mpv/madVR) vs motion-compensated interpolation is a separate research item; pacing design above is independent of it.
6. Unread: Apple WWDC session text (the Apple docs pages are client-rendered). The WWDC23 session "Bring your game to Mac, Part 1: Make a game plan" (https://developer.apple.com/videos/play/wwdc2023/10123/) is where CAMetalDisplayLink was introduced per Apple's search result summary; its transcript was not read.

## Sources

Apple (headers read locally from the macOS SDK: `CAMetalDisplayLink.h`, `CADisplayLink.h`, `CAFrameRateRange.h`, `CAMetalLayer.h`, `MTLDrawable.h`, `NSView.h`, `NSScreen.h`, `CVDisplayLink.h`):
- https://developer.apple.com/documentation/quartzcore/cametaldisplaylink
- https://developer.apple.com/documentation/quartzcore/cadisplaylink
- https://developer.apple.com/documentation/quartzcore/optimizing-iphone-and-ipad-apps-to-support-promotion-displays (not read as text)
- https://developer.apple.com/forums/thread/763426 (DTS reply on 2 drawables, CAMetalDisplayLink)
- https://developer.apple.com/forums/thread/743684

Microsoft Learn:
- https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_3/nf-dxgi1_3-idxgiswapchain2-getframelatencywaitableobject
- https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiswapchain-present
- https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiswapchain-getframestatistics
- https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgioutput-waitforvblank
- https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmgetcompositiontiminginfo
- https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ns-dwmapi-dwm_timing_info
- https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/for-best-performance--use-dxgi-flip-model
- https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/variable-refresh-rate-displays
- https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/dxgi-1-3-improvements

mpv: https://github.com/mpv-player/mpv/blob/master/DOCS/man/options.rst (`--video-sync`, `--interpolation`, `--interpolation-threshold`, `--tscale`, `--video-sync-max-video-change`), https://github.com/mpv-player/mpv/blob/master/video/out/gpu/video.c (interpolation mix, ~line 3486)

Third party (measurements and secondary): https://github.com/rrva/metal-display-link-pacing, https://chromium.googlesource.com/chromium/src/+/refs/heads/main/ui/display/mac/ca_metal_display_link_mac.mm, https://issues.chromium.org/issues/40202100, https://github.com/flutter/flutter/issues/190385 (CVDisplayLink pacing on ProMotion), https://forum.doom9.org/showthread.php?p=1709584 (madVR), https://www.svp-team.com/wiki/Manual:All_settings and https://www.svp-team.com/forum/viewtopic.php?id=3549 (SVP), https://www.notebookcheck.net/You-Should-Be-Modding-Lossless-Scaling-Optimization-Guide.1295503.0.html (LSFG modes).
