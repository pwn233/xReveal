# Frame generation prototype: findings (xReveal#258)

Throwaway branch `prototype/frame-generation`, never merged. Windows reference PC (Ryzen 7 5800X,
RTX 3060 Ti, 3440×1440 @ 180 Hz), PS5 through USB2 Video. Code: `src/platform/windows/framegen.rs`
and `framegen.hlsl`, behind `XREVEAL_FRAMEGEN=off|blend|flow` (F8 cycles, F9 shows vectors).

## Answer

**Flow** (block-matching motion on half-res luma, then a two-way warp and blend with cut, fade
and HUD guards), plus two things the research didn't name:

1. **Per-pixel vector choice and last pair's field as a candidate (Flow v2).** Per half-res pixel,
   the best of the 3×3 nearby block vectors, the smoothed vector and zero. That keeps a moving
   edge from dragging its 16×16 block's background along.
2. **Repeat-aware content timeline.** The PS5 game here renders at 30 fps: 40% of captured frames
   at 1080p50 and 50% at 720p60 are exact repeats plus the card's compression noise. They must be
   left out, and the in-between frames placed on the content's own clock (30 → 180). Without this,
   every method interpolates a frame against its own copy.

Blend is not good enough as a method: on moving pixels it is barely better than repeating the
frame. The person delegated the visual verdict; the choice rests on the held-out score below, and
the visual checklist moves into the build issue's hands-on checks.

## Quality: held-out score

`XREVEAL_FRAMEGEN_SCORE=1`: for each new real frame N, frames N-2 and N are interpolated at
t = 0.5 and compared with the real N-1, for every variant on the same frames. Mean |error| in luma,
8-bit levels, on pixels that moved between N-2 and N (|Δ| > 10/255). Live PS5 gameplay, 57 s each,
repeats left out:

| | repeat | Blend | Flow v1 (block field) | **Flow v2** | Flow v2, guards off |
|---|---|---|---|---|---|
| 1080p50 | 24.6 | 18.3 | 9.8 | **9.0** | 8.3 |
| 720p60 | 19.9 | 15.5 | 6.9 | **6.1** | 5.6 |
| pixels > 20/255 off, 720p60 | 0.80% | 0.70% | 0.23% | **0.19%** | 0.13% |

- The GPU field matched an independent CPU block search (±48 px, full res) on 24 of 25 moving test
  blocks.
- With repeats **not** left out (first runs), all methods scored alike: the held-out frame was
  often a copy of a neighbour.
- Guards off scores better here, but this footage had no hard cuts or fades, which is what the
  guards are for. Tune them by eye in the build.
- This footage moved little (1–3% of pixels). Fast pans are not yet scored.

## Cost: Task Manager, 150 s per run, medians of the last 90 s

1080p50 capture (a 30 fps game, so ~30 new frames/s), 180 Hz, the card's setup.toml values
(window 1711×974, performance box on), score off. "Today" is the app with the prototype off
(`XREVEAL_FRAMEGEN` unset).

| | Windowed today | Blend | **Flow** | Fullscreen today | Blend | **Flow** | Budget (spec §4) |
|---|---|---|---|---|---|---|---|
| GPU, busiest engine | 2.0% | 4.1% | **7.3%** | 2.7% | 5.3% | **9.8%** | ≤ 10%; proposed ≤ 20% while On |
| GPU ms per generated frame (timestamps) | – | 0.10 | **0.32** | – | 0.20 | **0.50** | – |
| GPU ms per new real frame (flow, RGB copy, pyramid) | – | 0.14 | **0.95** | – | 0.13 | **0.81** | – |
| CPU, share of the machine | 0.43% | 0.35% | **0.83%** | 0.56% | 0.51% | **0.44%** | ≤ 5% ✅ |
| Memory (private working set) | 33.4 MB | 33.8 | **35.0** | 33.9 MB | 33.7 | **33.9** | ≤ 60 / 40 MB ✅ |
| Dedicated GPU memory | 89.7 MB | 113.2 | **113.8** | 226.3 MB | 270.0 | **289.7** | ≤ 120 / 290 MB ⚠️ |
| xReveal's share (arrival → screen), p50 | 3.6 ms | 39.9 | **44.0** | 3.6 ms | – ¹ | **42–50** ² | waived while On |

¹ The Fullscreen Blend run's lag is not usable: see "still scenes" below.
² Steady play; the run's median (54.9 ms) includes still-scene stretches.

- **Added lag:** about **+26 ms** for native 50 fps content (earlier runs, 50 → 180) and about
  **+40 ms** for 30 fps content: one content frame plus the hold's margin. Measured from each real
  frame's own moment reaching the screen (DXGI frame statistics, matched every refresh).
- **GPU memory is at the Fullscreen ceiling.** Flow adds ~24 MB Windowed (two RGB frames at source
  size, the pyramids, the per-pixel field), but +63 MB Fullscreen: presenting every refresh at
  3440×1440 costs about two more swap-chain-sized surfaces (Blend alone adds +44 MB). Steady, not
  a leak. Trimming candidates: keep A and B as NV12 (3 MB) rather than RGBA8 (8 MB); RG16F field.
- **Pacing holds:** 180.0 shown fps in every run. The waitable swap chain wakes once per refresh and
  `Present(1)` each wake works Windowed and Fullscreen.

## Problems found that the build must solve

1. **Still scenes break a content clock inferred from differences.** When the picture stops
   moving, new frames look like repeats; the measured content rate fell to 2–18 fps and the hold
   grew to 100–200 ms, so lag spiked and took seconds to recover. Lock to the detected cadence
   (30 / 50 / 60) and treat "no change" as "nothing to interpolate", not as a slower source.
2. **Repeat detection margin is thin** on this card: repeats measure up to 0.90 levels of mean
   change on a 96×54 grid, new frames down to 0.88. It was exact on this game (40.1% / 50.2%
   left out), but needs checking on other games and cards.
3. **1080p50 from a 60 Hz PS5** should drop one game frame in six; with a 30 fps game the pattern
   could not be confirmed. Check with a 60 fps game.
4. **Not measured here:** the M3 MacBook's cost and how far ahead macOS's display link targets
   frames (pacing research, issue #254).
