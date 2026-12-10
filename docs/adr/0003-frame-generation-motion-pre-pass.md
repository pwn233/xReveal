# Frame generation adds a motion pre-pass; the video pass stays one draw per refresh

ADR 0001 keeps the picture to one shader pass with no intermediate textures. Frame generation can't fit in that: it needs the last two game frames and a motion field. While Frame generation is On, xReveal therefore runs a **compute pre-pass once per new game frame**: a half-res luma pyramid, 8×8 block matching and a smoothed field sampled per half-res pixel, all written to xReveal-owned textures. **On each refresh, the existing video pass runs in a second mode**: it samples A and B along the field at the refresh's phase and blends them, before the same colour, Picture adjustments, Fill mode and bicubic steps. The motion search can't run inside a per-pixel pass, and doing the expensive part only on new game frames keeps the per-refresh cost low (~0.4–0.5 ms per generated frame on the RTX 3060 Ti, measured in [#258](https://github.com/pwn233/xReveal/issues/258)). With Frame generation Off, the path is exactly ADR 0001's. Decided in [Exactly how does Frame generation behave, and what are its budgets?](https://github.com/pwn233/xReveal/issues/259).

The history is kept **in the source's own planes**, not as RGB copies: on Windows the two NV12 upload textures are rotated as A and B, and the per-refresh pass does the YUV → RGB step itself. On macOS the newest frame is copied into an xReveal-owned NV12 texture, because holding the card's capture buffer would starve its small pool. That brought Fullscreen GPU memory on the Windows PC from 289.7 MB (at the 290 MB ceiling) to 255.7 MB.

## Considered Options

- **A per-pixel vector choice** (each half-res pixel picking the best of the nearby block vectors, the smoothed vector and zero), with stillness judged per pixel: built first, then dropped in [#265](https://github.com/pwn233/xReveal/issues/265). On real gameplay it tore moving edges into fragments and drew wavy outlines across panning textures. A smooth field, a patch-based still test and a cross-fade where neighbouring vectors disagree cut the tearing by ~99% on two recorded clips.
- **Warp into an RGB texture at source size, then run today's pass unchanged**: rejected. It leaves the video shader untouched, but adds an RGBA texture (~8 MB at 1080p) and a second pass every refresh.
- **Keep A and B as RGB copies** (the prototype's first round): rejected. ~8 MB each instead of ~3 MB as NV12, plus a conversion per new frame, and Fullscreen GPU memory reached 289.7 of 290 MB.
- **Everything in one per-refresh pass**: not possible. The block search needs the pyramid and a neighbourhood, and repeating it every refresh (up to 6× per game frame) would waste the GPU.
- **Vendor frame generation** (MetalFX Frame Interpolation, FSR 3, NVIDIA Optical Flow, DLSS FG): rejected while charting the map: no vendor SDKs, and the same shader on both OSes.

## Consequences

- The pre-pass's compute shaders exist twice, in MSL and HLSL, like the video shader.
- The video shader gains a blend mode that must stay identical in both languages.
- On macOS, Frame generation On costs one NV12 copy per new game frame.
- On macOS the pre-pass's kernels run as tile dispatches inside render passes, and that copy is a draw, not compute or blit: the first compute or blit encoder costs Metal ~40 MB of GPU-owned memory for the life of the process, which a render pass (already paid for by the video pass) doesn't. The kernels' maths stays the HLSL's line for line; only how threads are numbered differs ([#265](https://github.com/pwn233/xReveal/issues/265)).
