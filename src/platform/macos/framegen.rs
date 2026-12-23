//! Frame generation's GPU half on macOS (docs/spec/v1.md §3.3, §3.4; ADR 0003; #265): the motion
//! pre-pass (`framegen.metal`, six compute kernels) and the video pass's blend mode
//! (`video.metal`, `blend_fragment`). Mirrors `windows/framegen.rs`: the same textures, the same
//! dispatch sequence and the same parameter values.

use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLLibrary, MTLOrigin, MTLPipelineOption,
    MTLResourceOptions, MTLTileRenderPipelineDescriptor, MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};

use super::{Texture, VideoPass};
use crate::video::picture::{FrameInfo, Layout, Plan, ShaderParams};

const SHADER: &str = include_str!("framegen.metal");
/// The pyramid's levels. Five, so the coarsest search (±8 texels at 1/32 size, ±256 px of the
/// source) covers a fast camera spin; with four it locked onto a repeating pattern instead (#265).
pub(super) const LEVELS: usize = 5;

/// The Quality candidate this build runs (#302's prototype): today's Flow, the motion-guarded
/// blend, or Fine motion. `XREVEAL_FG_TIER` picks it (`blend`, `flow`, `fine`; Flow when unset) —
/// the prototype's switch, until #303's build makes it a drawer setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tier {
    /// Blend: no motion search. The pre-pass shrinks to the stats kernel; every in-between frame
    /// is the guards and `lerp(A, B, t)` (the blend mode's no-field path, `gen.y < 0.5`).
    Blend,
    /// Flow: today's 8×8 block matching, unchanged — the default.
    Flow,
    /// Fine motion: the finest level's blocks (full 8×8 SAD patch), a quarter-texel refine
    /// ring, and the verification mask multiplying the warp weight (#298, §5).
    Fine,
}

impl From<crate::setup::Quality> for Tier {
    fn from(quality: crate::setup::Quality) -> Self {
        match quality {
            crate::setup::Quality::Blend => Tier::Blend,
            crate::setup::Quality::Flow => Tier::Flow,
            crate::setup::Quality::Fine => Tier::Fine,
        }
    }
}

/// The tier the video thread runs: the shared Quality, unless the developer override says
/// otherwise.
pub(super) fn tier_for(quality: crate::setup::Quality) -> Tier {
    match std::env::var("XREVEAL_FG_TIER").ok().as_deref() {
        Some("blend") => Tier::Blend,
        Some("fine") => Tier::Fine,
        Some("flow") => Tier::Flow,
        _ => quality.into(),
    }
}

/// Fine motion's finest-level block side, in half-res texels. 4×4 blocks with the full 8×8 SAD
/// patch measured best on the PC (#302); the M3 runs 8×8 first — #298's prediction for holding
/// 120 Hz — and #307's check 7 decides whether that stands or the PC's 4×4 fits. Both sizes run
/// the quarter-texel ring and the verification mask; the uniforms drive the size, so switching
/// needs no shader variants. `XREVEAL_FG_FINE_BLOCK=4|8` overrides it for the measurement.
pub(super) fn fine_block() -> f32 {
    #[cfg(target_os = "macos")]
    const DEFAULT: f32 = 8.0;
    #[cfg(target_os = "windows")]
    const DEFAULT: f32 = 4.0;
    match std::env::var("XREVEAL_FG_FINE_BLOCK").ok().and_then(|v| v.parse::<f32>().ok()) {
        Some(v) if v == 4.0 || v == 8.0 => v,
        _ => DEFAULT,
    }
}

/// The Fine-motion budget (§4): the fine pre-pass's median per game frame at 1080p, over which
/// the Quality chip hides and the session falls back to Flow. The PC's rig measured 2.99 ms
/// worst case all-moving (#302) and 0.97 ms on the reel's mixed content; 2.5 ms of budget
/// leaves the blend and the presentation their room inside 20%.
pub(super) const FINE_BUDGET_MS: f64 = 2.5;

/// Whether the probe's answer keeps Fine offered: within budget, or no answer at all — a probe
/// that couldn't run says nothing about the machine, so it never hides Fine (as documented).
/// The same rule as Windows' (#308).
pub(super) fn fine_offered(fine_ms: Option<f64>) -> bool {
    fine_ms.is_none_or(|ms| ms <= FINE_BUDGET_MS)
}

/// The one-shot Fine-motion probe (§4, #303): 24 timed pairs of the fine pre-pass at 1080p on
/// the real device, each pair the command buffer's own GPU start→end interval, median per pair.
/// Runs once, while Frame generation is still finding its cadence, so the frames it would have
/// generated don't matter yet. `None` on any failure — Fine then stays offered.
pub(super) fn probe_fine(device: &ProtocolObject<dyn MTLDevice>, queue: &ProtocolObject<dyn MTLCommandQueue>, sh: &Shaders) -> Option<f64> {
    let (w, h) = (1920u32, 1080u32);
    let sized = Sized::new(device, w, h, Tier::Fine).ok()?;
    // Content the search can chew on; its cost doesn't depend on what it finds. The planes go
    // in through a buffer blit — the pre-pass reads them as it reads the card's.
    let luma: Vec<u8> = (0..h as usize).flat_map(|row| std::iter::repeat_n((row * 7 % 235) as u8, w as usize)).collect();
    let chroma = vec![128u8; (w * h / 2) as usize];
    let y = bytes_texture(device, queue, w, h, MTLPixelFormat::R8Unorm, &luma)?;
    let uv = bytes_texture(device, queue, w / 2, h / 2, MTLPixelFormat::RG8Unorm, &chroma)?;
    let info = FrameInfo { width: w, height: h, layout: Layout::Nv12, os_squeezed: false };

    // Eight pairs warm the shaders up untimed; the median of the next 24 is the machine's number.
    let mut times = Vec::with_capacity(24);
    for pair in 0..32 {
        let lum_b = pair % 2;
        let command_buffer = queue.commandBuffer().ok_or("no probe command buffer").ok()?;
        let field = pair % 2;
        pre_pass(sh, &command_buffer, &sized, lum_b, [&y, &uv], info, Some((1 - lum_b, true)), field, Tier::Fine).ok()?;
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        if pair >= 8 {
            times.push((command_buffer.GPUEndTime() - command_buffer.GPUStartTime()) * 1000.0);
        }
    }
    times.sort_by(|a, b| a.total_cmp(b));
    Some(times[times.len() / 2])
}

/// One private texture filled with `bytes` through a buffer blit, the way the pre-pass reads it.
fn bytes_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    queue: &ProtocolObject<dyn MTLCommandQueue>,
    w: u32,
    h: u32,
    format: MTLPixelFormat,
    bytes: &[u8],
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, w as usize, h as usize, false) };
    desc.setUsage(MTLTextureUsage::ShaderRead);
    desc.setStorageMode(MTLStorageMode::Private);
    let texture = device.newTextureWithDescriptor(&desc)?;
    let row = w as usize * format_bytes(format);
    // SAFETY: the buffer copies from `bytes`, which outlives the call.
    let buffer = unsafe { device.newBufferWithBytes_length_options(NonNull::new_unchecked(bytes.as_ptr() as *mut std::ffi::c_void), bytes.len(), MTLResourceOptions(MTLResourceOptions::StorageModeShared.0))? };
    let command_buffer = queue.commandBuffer()?;
    let blit = command_buffer.blitCommandEncoder()?;
    unsafe {
        use objc2_metal::MTLBlitCommandEncoder as _;
        blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
            &buffer,
            0,
            row,
            row * h as usize,
            MTLSize { width: w as usize, height: h as usize, depth: 1 },
            &texture,
            0,
            0,
            MTLOrigin { x: 0, y: 0, z: 0 },
        );
    }
    blit.endEncoding();
    command_buffer.commit();
    command_buffer.waitUntilCompleted();
    Some(texture)
}

/// Bytes per pixel for the probe's two formats.
fn format_bytes(format: MTLPixelFormat) -> usize {
    match format {
        MTLPixelFormat::R8Unorm => 1,
        MTLPixelFormat::RG8Unorm => 2,
        _ => 0,
    }
}

/// One pre-pass kernel as a tile pipeline: its threads per threadgroup (the HLSL's `numthreads`) and
/// the threadgroup memory it declares, in bytes, by index.
struct Pipeline {
    state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    threads: (usize, usize),
    groupshared: &'static [usize],
}
type CommandBuffer = ProtocolObject<dyn MTLCommandBuffer>;

/// The pre-pass's kernels and the video pass's blend mode, compiled once.
pub(super) struct Shaders {
    luma: Pipeline,
    luma_down: Pipeline,
    global: Pipeline,
    motion: Pipeline,
    median: Pipeline,
    select: Pipeline,
    /// Fine motion's verification kernel (#298).
    verify: Pipeline,
    blend: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// Plane copies into R8, RG8 and RGBA8 textures.
    copy: [(MTLPixelFormat, Retained<ProtocolObject<dyn MTLRenderPipelineState>>); 3],
}

impl Shaders {
    /// Compiles `framegen.metal`; the blend mode comes from the video pass's own library.
    pub(super) fn new(device: &ProtocolObject<dyn MTLDevice>, pass: &VideoPass) -> Result<Self, String> {
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
            .map_err(|e| format!("Frame generation's shaders failed to compile: {}", e.localizedDescription()))?;
        let tile = |name: &str, threads: (usize, usize), groupshared: &'static [usize]| -> Result<Pipeline, String> {
            let function = library.newFunctionWithName(&NSString::from_str(name)).ok_or(format!("missing {name}"))?;
            let descriptor = MTLTileRenderPipelineDescriptor::new();
            unsafe { descriptor.setTileFunction(&function) };
            descriptor.setThreadgroupSizeMatchesTileSize(false);
            let state = device
                .newRenderPipelineStateWithTileDescriptor_options_reflection_error(&descriptor, MTLPipelineOption::None, None)
                .map_err(|e| format!("{name} failed: {}", e.localizedDescription()))?;
            Ok(Pipeline { state, threads, groupshared })
        };
        let descriptor = MTLRenderPipelineDescriptor::new();
        let vertex = pass.library.newFunctionWithName(&NSString::from_str("fullscreen_vertex")).ok_or("missing fullscreen_vertex")?;
        let fragment = pass.library.newFunctionWithName(&NSString::from_str("blend_fragment")).ok_or("missing blend_fragment")?;
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let blend = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|e| format!("blend pipeline failed: {}", e.localizedDescription()))?;
        let copy_vertex = library.newFunctionWithName(&NSString::from_str("copy_vertex")).ok_or("missing copy_vertex")?;
        let copy_fragment = library.newFunctionWithName(&NSString::from_str("copy_fragment")).ok_or("missing copy_fragment")?;
        let copy = |format: MTLPixelFormat| -> Result<_, String> {
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(Some(&copy_vertex));
            descriptor.setFragmentFunction(Some(&copy_fragment));
            unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(format);
            let state = device.newRenderPipelineStateWithDescriptor_error(&descriptor).map_err(|e| format!("copy pipeline failed: {}", e.localizedDescription()))?;
            Ok((format, state))
        };
        let copy = [copy(MTLPixelFormat::R8Unorm)?, copy(MTLPixelFormat::RG8Unorm)?, copy(MTLPixelFormat::RGBA8Unorm)?];
        Ok(Self {
            luma: tile("cs_luma", (8, 8), &[])?,
            luma_down: tile("cs_luma_down", (8, 8), &[])?,
            // 256 threads and a float4 each, for the sums.
            global: tile("cs_global", (16, 16), &[256 * 16])?,
            // 64 threads: a cost, a residual and a vector each, for the argmin.
            motion: tile("cs_motion", (8, 8), &[64 * 4, 64 * 4, 64 * 8])?,
            median: tile("cs_median", (8, 8), &[])?,
            select: tile("cs_select", (8, 8), &[])?,
            verify: tile("cs_verify", (8, 8), &[])?,
            blend,
            copy,
        })
    }
}

/// An xReveal-owned texture the pre-pass writes and later passes read.
pub(super) struct Tex {
    texture: Texture,
    w: usize,
    h: usize,
}

fn tex(device: &ProtocolObject<dyn MTLDevice>, w: u32, h: u32, format: MTLPixelFormat) -> Result<Tex, String> {
    let (w, h) = (w.max(1) as usize, h.max(1) as usize);
    let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, w, h, false) };
    desc.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
    desc.setStorageMode(MTLStorageMode::Private);
    let texture = device.newTextureWithDescriptor(&desc).ok_or("texture failed")?;
    Ok(Tex { texture, w, h })
}

/// The pre-pass's textures for one source size and tier.
pub(super) struct Sized {
    pub(super) key: (u32, u32),
    /// Half-res luma pyramids: A's and B's, swapped on each new game frame.
    lum: [[Tex; LEVELS]; 2],
    /// Scratch: one block field per level. None on Blend (no motion search).
    flow: Option<[Tex; LEVELS]>,
    /// This pair's block field after the median, and last pair's (a candidate for this one).
    block: Option<[Tex; 2]>,
    /// A pair's per-pixel field, at half res: two of each, so the next pair's pre-pass can run
    /// while this pair still draws.
    dense: Option<[Tex; 2]>,
    /// Fine motion's verification mask, at half res.
    verify: Option<Tex>,
    /// Mean A, mean B, mean |A − B| and mean block residual: two of each, so the next pair's
    /// pre-pass can run while this pair still draws.
    global: [Tex; 2],
}

impl Sized {
    pub(super) fn new(device: &ProtocolObject<dyn MTLDevice>, w: u32, h: u32, tier: Tier) -> Result<Self, String> {
        let mut sizes = [(0u32, 0u32); LEVELS];
        let (mut lw, mut lh) = (w.div_ceil(2), h.div_ceil(2));
        for size in sizes.iter_mut() {
            *size = (lw, lh);
            lw = lw.div_ceil(2);
            lh = lh.div_ceil(2);
        }
        let levels = |f: &dyn Fn(u32, u32) -> Result<Tex, String>| -> Result<[Tex; LEVELS], String> {
            let v: Vec<Tex> = sizes.iter().map(|&(lw, lh)| f(lw, lh)).collect::<Result<_, _>>()?;
            Ok(v.try_into().ok().expect("LEVELS"))
        };
        let luma = |w, h| tex(device, w, h, MTLPixelFormat::R8Unorm);
        let field = |w, h| tex(device, w, h, MTLPixelFormat::RGBA16Float);
        let (flow, block, dense, verify) = match tier {
            Tier::Blend => (None, None, None, None),
            tier => {
                // The finest level's block grid: Fine motion's block size (`fine_block`), 8×8 otherwise.
                let at = |lw: u32, lh: u32, k: usize| {
                    if tier == Tier::Fine && k == 0 {
                        (lw.div_ceil(fine_block() as u32), lh.div_ceil(fine_block() as u32))
                    } else {
                        (lw.div_ceil(8), lh.div_ceil(8))
                    }
                };
                let flow = sizes.iter().enumerate().map(|(k, &(lw, lh))| at(lw, lh, k)).map(|(fw, fh)| field(fw, fh)).collect::<Result<Vec<_>, _>>()?;
                let flow = flow.try_into().ok().expect("LEVELS");
                let (bw, bh) = at(sizes[0].0, sizes[0].1, 0);
                let dense = [field(sizes[0].0, sizes[0].1)?, field(sizes[0].0, sizes[0].1)?];
                let verify = (tier == Tier::Fine).then(|| tex(device, sizes[0].0, sizes[0].1, MTLPixelFormat::R8Unorm)).transpose()?;
                (Some(flow), Some([field(bw, bh)?, field(bw, bh)?]), Some(dense), verify)
            }
        };
        Ok(Self {
            key: (w, h),
            lum: [levels(&luma)?, levels(&luma)?],
            flow,
            block,
            dense,
            verify,
            global: [tex(device, 1, 1, MTLPixelFormat::RGBA32Float)?, tex(device, 1, 1, MTLPixelFormat::RGBA32Float)?],
        })
    }
}

/// Texture slots in `framegen.metal`.
const PLANE: usize = 0;
const LUM_A: usize = 1;
const LUM_B: usize = 2;
const PARENT: usize = 3;
const HISTORY: usize = 4;
const OUT_LUM: usize = 5;
const OUT_FLOW: usize = 6;
const OUT_GLOBAL: usize = 7;

/// The motion pre-pass (ADR 0003): B's half-res luma pyramid from its own first plane into
/// `sized.lum[lum_b]`, then, when there's a pair (`pair`: which block field is last pair's, and
/// whether it holds one), the motion field from A (the other pyramid) to B, into field slot `field`.
/// Returns whether a field was made. Each kernel runs as a tile dispatch in a render pass of its own, so each sees the
/// writes of the one before.
#[allow(clippy::too_many_arguments)]
pub(super) fn pre_pass(
    sh: &Shaders,
    command_buffer: &CommandBuffer,
    sized: &Sized,
    lum_b: usize,
    b: [&Texture; 2],
    info: FrameInfo,
    pair: Option<(usize, bool)>,
    field: usize,
    tier: Tier,
) -> Result<bool, String> {
    let (lb, la) = (&sized.lum[lum_b], &sized.lum[1 - lum_b]);
    let l0 = [lb[0].w as f32, lb[0].h as f32, 0.0, 0.0];
    let layout_code = match info.layout {
        Layout::Nv12 => 0.0,
        Layout::Yuy2 => 1.0,
        Layout::Ycbcr444 => 2.0,
    };
    let plane: &ProtocolObject<dyn MTLTexture> = b[0];
    dispatch(
        command_buffer,
        &sh.luma,
        [[lb[0].w as f32, lb[0].h as f32, info.width as f32, info.height as f32], [0.0; 4], [0.0, 0.0, 0.0, layout_code], [0.0; 4]],
        &[(PLANE, plane)],
        (OUT_LUM, &lb[0]),
        (lb[0].w.div_ceil(8), lb[0].h.div_ceil(8)),
    )?;
    for k in 1..LEVELS {
        let size = [lb[k].w as f32, lb[k].h as f32, lb[k - 1].w as f32, lb[k - 1].h as f32];
        dispatch(command_buffer, &sh.luma_down, [size, [0.0; 4], [0.0; 4], [0.0; 4]], &[(LUM_B, &*lb[k - 1].texture)], (OUT_LUM, &lb[k]), (lb[k].w.div_ceil(8), lb[k].h.div_ceil(8)))?;
    }
    let top = LEVELS - 1;
    if tier == Tier::Blend {
        // The guards' stats only (no residual wanted): the blend mode cross-fades.
        dispatch(
            command_buffer,
            &sh.global,
            [[1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [0.0; 4], [0.0; 4]],
            &[(LUM_A, &*la[top].texture), (LUM_B, &*lb[top].texture)],
            (OUT_GLOBAL, &sized.global[field]),
            (1, 1),
        )?;
        return Ok(false);
    }
    let Some((last, has_last)) = pair else { return Ok(false) };
    let (flow, block, dense) = (
        sized.flow.as_ref().expect("made for this tier"),
        sized.block.as_ref().expect("made for this tier"),
        sized.dense.as_ref().expect("made for this tier"),
    );
    let fine = tier == Tier::Fine;
    // Coarse to fine, two-way block matching, with last pair's field as a candidate. Fine motion's
    // finest level: 4×4 blocks (full 8×8 SAD patch) and the quarter-texel refine ring (#298).
    let history = has_last.then_some(&block[last]);
    // A texture for the slots a pass doesn't read (the coarsest level has no parent, and there may
    // be no history): the dense field, which the motion search never touches.
    let unused = &*dense[field].texture;
    for k in (0..LEVELS).rev() {
        let coarsest = k == LEVELS - 1;
        let f = &flow[k];
        let size = [f.w as f32, f.h as f32, lb[k].w as f32, lb[k].h as f32];
        let search = if coarsest { [8.0, 1.0, 0.0005, 0.9] } else { [2.0, 0.0, 0.002, 0.9] };
        let extra = [if k == 0 { 1.0 } else { 0.0 }, 1.0, history.is_some() as u8 as f32, 0.0];
        let more = [l0[0], l0[1], if fine && k == 0 { fine_block() } else { 8.0 }, if fine && k == 0 { 1.0 } else { 0.0 }];
        let inputs = [
            (LUM_A, &*la[k].texture),
            (LUM_B, &*lb[k].texture),
            (PARENT, if coarsest { unused } else { &*flow[k + 1].texture }),
            (HISTORY, history.map_or(unused, |h| &*h.texture)),
        ];
        dispatch(command_buffer, &sh.motion, [size, search, extra, more], &inputs, (OUT_FLOW, f), (f.w, f.h))?;
    }
    let out = &block[1 - last];
    dispatch(
        command_buffer,
        &sh.median,
        [[out.w as f32, out.h as f32, out.w as f32, out.h as f32], [0.0; 4], [0.0; 4], [0.0; 4]],
        &[(PARENT, &*flow[0].texture)],
        (OUT_FLOW, out),
        (out.w.div_ceil(8), out.h.div_ceil(8)),
    )?;
    let more = [l0[0], l0[1], if fine { fine_block() } else { 8.0 }, if fine { 1.0 } else { 0.0 }];
    dispatch(
        command_buffer,
        &sh.select,
        [[la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], more],
        &[(LUM_A, &*la[0].texture), (LUM_B, &*lb[0].texture), (PARENT, &*out.texture)],
        (OUT_FLOW, &dense[field]),
        (la[0].w.div_ceil(8), la[0].h.div_ceil(8)),
    )?;
    if let Some(mask) = sized.verify.as_ref() {
        // Fine motion's verification mask, from the dense field.
        dispatch(
            command_buffer,
            &sh.verify,
            [[la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], [0.0; 4]],
            &[(PARENT, &*dense[field].texture)],
            (OUT_LUM, mask),
            (la[0].w.div_ceil(8), la[0].h.div_ceil(8)),
        )?;
    }
    dispatch(
        command_buffer,
        &sh.global,
        [[1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [1.0, 0.0, 0.0, 0.0], [0.0; 4]],
        &[(LUM_A, &*la[top].texture), (LUM_B, &*lb[top].texture), (PARENT, &*out.texture)],
        (OUT_GLOBAL, &sized.global[field]),
        (1, 1),
    )?;
    Ok(true)
}

/// The tile size every pre-pass dispatch uses: each threadgroup covers one 16×16 tile of an
/// attachment-less render pass, with as many threads as the HLSL's `numthreads`.
const TILE: usize = 16;

/// One kernel as a tile dispatch: `groups` threadgroups (one per tile) of the pipeline's threads,
/// `params` as the uniforms, in a render pass of its own. Tile dispatch, not compute: the first
/// compute encoder costs Metal ~40 MB of GPU-owned memory for good, which a render pass (already
/// paid for by the video pass) doesn't (#265).
fn dispatch(
    command_buffer: &CommandBuffer,
    pipeline: &Pipeline,
    params: [[f32; 4]; 4],
    inputs: &[(usize, &ProtocolObject<dyn MTLTexture>)],
    output: (usize, &Tex),
    groups: (usize, usize),
) -> Result<(), String> {
    let pass = MTLRenderPassDescriptor::new();
    pass.setRenderTargetWidth(groups.0.max(1) * TILE);
    pass.setRenderTargetHeight(groups.1.max(1) * TILE);
    pass.setDefaultRasterSampleCount(1);
    pass.setTileWidth(TILE);
    pass.setTileHeight(TILE);
    pass.setThreadgroupMemoryLength(pipeline.groupshared.iter().sum());
    let encoder = command_buffer.renderCommandEncoderWithDescriptor(&pass).ok_or("no render encoder")?;
    encoder.setRenderPipelineState(&pipeline.state);
    unsafe {
        encoder.setTileBytes_length_atIndex(NonNull::from(&params).cast(), size_of::<[[f32; 4]; 4]>(), 0);
        for &(slot, texture) in inputs {
            encoder.setTileTexture_atIndex(Some(texture), slot);
        }
        encoder.setTileTexture_atIndex(Some(&*output.1.texture), output.0);
        let mut offset = 0;
        for (index, &length) in pipeline.groupshared.iter().enumerate() {
            encoder.setThreadgroupMemoryLength_offset_atIndex(length, offset, index);
            offset += length;
        }
    }
    encoder.dispatchThreadsPerTile(MTLSize { width: pipeline.threads.0, height: pipeline.threads.1, depth: 1 });
    encoder.endEncoding();
    Ok(())
}

/// The video pass in its blend mode: the picture at `phase` between `a` and `b` along the field
/// in `sized`, through `plan`, into `target` (cleared to black first, as [`VideoPass::encode`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn blend(
    sh: &Shaders,
    _pass: &VideoPass,
    command_buffer: &CommandBuffer,
    target: &ProtocolObject<dyn MTLTexture>,
    plan: &Plan,
    a: [&Texture; 2],
    b: [&Texture; 2],
    sized: &Sized,
    field: usize,
    phase: f64,
    flow_valid: bool,
    tier: Tier,
) -> Result<(), String> {
    let pass = MTLRenderPassDescriptor::new();
    let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setTexture(Some(target));
    attachment.setLoadAction(MTLLoadAction::Clear);
    attachment.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });
    attachment.setStoreAction(MTLStoreAction::Store);

    let encoder = command_buffer.renderCommandEncoderWithDescriptor(&pass).ok_or("no render encoder")?;
    let vp = plan.viewport;
    let dense = sized.dense.as_ref();
    let mask = if tier == Tier::Fine { sized.verify.as_ref().map(|m| &*m.texture) } else { None };
    let verify = mask.is_some() && flow_valid;
    let params = [phase as f32, flow_valid as u8 as f32, verify as u8 as f32, 0.0];
    encoder.setRenderPipelineState(&sh.blend);
    encoder.setViewport(MTLViewport { originX: vp.x, originY: vp.y, width: vp.width, height: vp.height, znear: 0.0, zfar: 1.0 });
    unsafe {
        // The verify slot takes the mask when Fine has one; otherwise the global stats texture
        // stands in (the shader samples it only when the mask is live).
        let textures: [&ProtocolObject<dyn MTLTexture>; 7] = [
            b[0],
            b[1],
            a[0],
            a[1],
            dense.map_or(&*sized.global[field].texture, |d| &*d[field].texture),
            &*sized.global[field].texture,
            mask.unwrap_or(&*sized.global[field].texture),
        ];
        for (slot, texture) in textures.into_iter().enumerate() {
            encoder.setFragmentTexture_atIndex(Some(texture), slot);
        }
        encoder.setFragmentBytes_length_atIndex(NonNull::from(&plan.params).cast(), size_of::<ShaderParams>(), 0);
        encoder.setFragmentBytes_length_atIndex(NonNull::from(&params).cast(), size_of::<[f32; 4]>(), 1);
        encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
    }
    encoder.endEncoding();
    Ok(())
}


/// Copies one plane, texel for texel, into `to` (the same size and pixel format, made with
/// render-target usage). A render pass rather than a blit: the first blit encoder costs Metal
/// ~40 MB of GPU-owned memory for good, as compute does (#265).
pub(super) fn copy(sh: &Shaders, command_buffer: &CommandBuffer, from: &ProtocolObject<dyn MTLTexture>, to: &ProtocolObject<dyn MTLTexture>) -> Result<(), String> {
    let format = to.pixelFormat();
    let (_, pipeline) = sh.copy.iter().find(|(f, _)| *f == format).ok_or("no copy for this pixel format")?;
    let pass = MTLRenderPassDescriptor::new();
    let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setTexture(Some(to));
    attachment.setLoadAction(MTLLoadAction::DontCare);
    attachment.setStoreAction(MTLStoreAction::Store);
    let encoder = command_buffer.renderCommandEncoderWithDescriptor(&pass).ok_or("no render encoder")?;
    encoder.setRenderPipelineState(pipeline);
    unsafe {
        encoder.setFragmentTexture_atIndex(Some(from), 0);
        encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
    }
    encoder.endEncoding();
    Ok(())
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn a_probe_that_could_not_run_keeps_fine_offered() {
        assert!(fine_offered(None), "no answer says nothing about the machine");
        assert!(fine_offered(Some(FINE_BUDGET_MS)));
        assert!(!fine_offered(Some(FINE_BUDGET_MS + 0.01)));
    }
}

#[cfg(test)]
mod gpu_tests {
    //! The pre-pass and the blend mode on the Metal device, offscreen: a textured patch moving 8 px
    //! between A and B must come out halfway at phase 0.5, and the ends must be the real frames.
    use super::super::gpu_tests::{device, texture};
    use super::*;
    use crate::video::picture::{self, PictureSettings, TargetRatio};
    use objc2_metal::{MTLBlitCommandEncoder, MTLBuffer, MTLCommandQueue, MTLOrigin, MTLResourceOptions};

    const W: u32 = 256;
    const H: u32 = 144;

    /// NV12 planes: a still gradient with a 64×64 textured patch whose left edge is at `x`, and a
    /// still "HUD" bar along the top.
    fn picture(x: u32) -> (Vec<u8>, Vec<u8>) {
        let hash = |a: u32, b: u32| ((a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)) % 160) as u8 + 48;
        let mut y = vec![0u8; (W * H) as usize];
        for row in 0..H {
            for col in 0..W {
                let gradient = (40 + col / 4) as u8;
                let inside = (x..x + 64).contains(&col) && (40..104).contains(&row);
                let hud = row < 12 && (16..120).contains(&col);
                y[(row * W + col) as usize] = if hud { 235 } else if inside { hash((col - x) / 3, row / 3) } else { gradient };
            }
        }
        (y, vec![128u8; (W * H / 2) as usize])
    }

    type Planes = [Texture; 2];

    fn planes(device: &ProtocolObject<dyn MTLDevice>, (y, uv): &(Vec<u8>, Vec<u8>)) -> Planes {
        [
            texture(device, MTLPixelFormat::R8Unorm, (W as usize, H as usize), y, 1),
            texture(device, MTLPixelFormat::RG8Unorm, ((W / 2) as usize, (H / 2) as usize), uv, 2),
        ]
    }

    fn target(device: &ProtocolObject<dyn MTLDevice>) -> Texture {
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, W as usize, H as usize, false) };
        desc.setUsage(MTLTextureUsage::RenderTarget);
        desc.setStorageMode(MTLStorageMode::Private);
        device.newTextureWithDescriptor(&desc).expect("target")
    }

    /// Copies the target into a buffer, waits, and returns its green channel (grey pictures: the
    /// luma, after colour).
    fn finish(device: &ProtocolObject<dyn MTLDevice>, command_buffer: &Retained<ProtocolObject<dyn MTLCommandBuffer>>, target: &Texture) -> Vec<f32> {
        let (w, h) = (W as usize, H as usize);
        let readback = device.newBufferWithLength_options(w * 4 * h, MTLResourceOptions::StorageModeShared).expect("buffer");
        let blit = command_buffer.blitCommandEncoder().expect("blit");
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                target,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: w, height: h, depth: 1 },
                &readback,
                0,
                w * 4,
                w * 4 * h,
            );
        }
        blit.endEncoding();
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        let bytes = unsafe { std::slice::from_raw_parts(readback.contents().as_ptr() as *const u8, w * 4 * h) };
        bytes.chunks(4).map(|p| p[1] as f32).collect()
    }

    /// Mean |a − b| over the rows the patch moves in, in 8-bit levels.
    fn mean_diff(a: &[f32], b: &[f32]) -> f32 {
        let rows = 40..104usize;
        let n = rows.len() * W as usize;
        rows.flat_map(|row| (0..W as usize).map(move |col| row * W as usize + col)).map(|i| (a[i] - b[i]).abs()).sum::<f32>() / n as f32
    }

    struct Rig {
        device: Retained<ProtocolObject<dyn MTLDevice>>,
        shaders: Shaders,
        pass: VideoPass,
        info: FrameInfo,
        plan: Plan,
        sized: Sized,
        out: Texture,
        tier: Tier,
    }

    fn setup() -> Rig {
        setup_tier(Tier::Flow)
    }

    fn setup_tier(tier: Tier) -> Rig {
        let device = device();
        let pass = VideoPass::new(&device).unwrap();
        let shaders = Shaders::new(&device, &pass).expect("Frame generation's shaders compile");
        let info = FrameInfo { width: W, height: H, layout: Layout::Nv12, os_squeezed: false };
        let settings = PictureSettings { target_ratio: TargetRatio(W as f64 / H as f64), ..Default::default() };
        let plan = picture::plan(info, &settings, (W as f64, H as f64));
        let sized = Sized::new(&device, W, H, tier).unwrap();
        let out = target(&device);
        Rig { device, shaders, pass, info, plan, sized, out, tier }
    }

    impl Rig {
        /// The picture with it Off: the video pass on `p` alone.
        fn today(&self, p: &Planes) -> Vec<f32> {
            let command_buffer = self.pass.queue.commandBuffer().expect("command buffer");
            self.pass.encode(&command_buffer, &self.out, [&p[0], &p[1]], &self.plan).unwrap();
            finish(&self.device, &command_buffer, &self.out)
        }

        fn pre(&self, lum_b: usize, b: &Planes, pair: Option<(usize, bool)>) -> bool {
            self.pre_into(lum_b, b, pair, 0)
        }

        fn pre_into(&self, lum_b: usize, b: &Planes, pair: Option<(usize, bool)>, field: usize) -> bool {
            let command_buffer = self.pass.queue.commandBuffer().expect("command buffer");
            let made = pre_pass(&self.shaders, &command_buffer, &self.sized, lum_b, [&b[0], &b[1]], self.info, pair, field, self.tier).unwrap();
            command_buffer.commit();
            command_buffer.waitUntilCompleted();
            made
        }

        fn at(&self, a: &Planes, b: &Planes, phase: f64, flow: bool) -> Vec<f32> {
            self.at_from(a, b, 0, phase, flow)
        }

        fn at_from(&self, a: &Planes, b: &Planes, field: usize, phase: f64, flow: bool) -> Vec<f32> {
            let command_buffer = self.pass.queue.commandBuffer().expect("command buffer");
            blend(&self.shaders, &self.pass, &command_buffer, &self.out, &self.plan, [&a[0], &a[1]], [&b[0], &b[1]], &self.sized, field, phase, flow, self.tier).unwrap();
            finish(&self.device, &command_buffer, &self.out)
        }
    }

    #[test]
    fn a_moving_patch_comes_out_halfway_and_the_ends_are_the_real_frames() {
        // Both motion tiers: today's Flow, and Fine motion (#298's checklist, item 4).
        for tier in [Tier::Flow, Tier::Fine] {
            let rig = setup_tier(tier);
            let (a, b, middle) = (planes(&rig.device, &picture(80)), planes(&rig.device, &picture(88)), planes(&rig.device, &picture(84)));
            let (real_a, real_b, real_middle) = (rig.today(&a), rig.today(&b), rig.today(&middle));

            // The pyramid of A, then that of B with the field from A to B.
            assert!(!rig.pre(0, &a, None), "{tier:?}: one frame: no field");
            assert!(rig.pre(1, &b, Some((0, false))));
            assert!(mean_diff(&rig.at(&a, &b, 1.0, true), &real_b) < 0.01, "{tier:?}: phase 1 is B, exactly as with it Off");
            assert!(mean_diff(&rig.at(&a, &b, 0.0, true), &real_a) < 0.01, "{tier:?}: phase 0 is A");
            let flow = rig.at(&a, &b, 0.5, true);
            let plain = rig.at(&a, &b, 0.5, false);
            let (flow_error, blend_error) = (mean_diff(&flow, &real_middle), mean_diff(&plain, &real_middle));
            eprintln!("{tier:?} moving patch: {flow_error:.2} levels off, a plain blend {blend_error:.2}");
            assert!(flow_error < blend_error * 0.35, "{tier:?}: halfway along the motion: {flow_error:.2} levels off, a plain blend {blend_error:.2}");
            // The HUD bar doesn't move.
            let hud: f32 = (2..10).map(|row| (flow[row * W as usize + 60] - real_middle[row * W as usize + 60]).abs()).sum();
            eprintln!("{tier:?} hud: {hud}");
            assert!(hud < 8.0, "{tier:?}: {hud}");
        }
    }

    #[test]
    fn the_blend_tier_crossfades_and_keeps_the_hud_exact() {
        let rig = setup_tier(Tier::Blend);
        let (a, b, middle) = (planes(&rig.device, &picture(80)), planes(&rig.device, &picture(88)), planes(&rig.device, &picture(84)));
        let (real_b, real_middle) = (rig.today(&b), rig.today(&middle));
        assert!(!rig.pre(0, &a, None));
        assert!(!rig.pre(1, &b, Some((0, false))), "blend makes no field");
        assert!(mean_diff(&rig.at(&a, &b, 1.0, false), &real_b) < 0.01, "phase 1 is B");
        let mid = rig.at(&a, &b, 0.5, false);
        // A cross-fade is off the true middle on a moving patch (its double image is the tier's
        // whole point): the guards leave it there.
        let blend_error = mean_diff(&mid, &real_middle);
        assert!(blend_error > 1.0, "a cross-fade of an 8 px move isn't exact: {blend_error:.2}");
        // The HUD is identical in A and B, so the blend of it is the pixel.
        let hud: f32 = (2..10).map(|row| (mid[row * W as usize + 60] - real_middle[row * W as usize + 60]).abs()).sum();
        assert!(hud < 1.0, "{hud}");
    }

    #[test]
    fn the_next_pairs_pre_pass_leaves_this_pairs_picture_alone() {
        // Run ahead (#265): while A → B still draws from field slot 0, B → C's pre-pass fills
        // slot 1, and the next refresh draws from it.
        let rig = setup();
        let (a, b, c) = (planes(&rig.device, &picture(80)), planes(&rig.device, &picture(88)), planes(&rig.device, &picture(96)));
        assert!(!rig.pre(0, &a, None));
        assert!(rig.pre(1, &b, Some((0, false))));
        let before = rig.at_from(&a, &b, 0, 0.5, true);
        assert!(rig.pre_into(0, &c, Some((1, true)), 1), "B → C, with A → B's block field as history");
        let after = rig.at_from(&a, &b, 0, 0.5, true);
        assert_eq!(mean_diff(&before, &after), 0.0, "A → B's picture is untouched");
        let (real_b, real_c) = (rig.today(&b), rig.today(&c));
        let (between, middle) = (rig.at_from(&b, &c, 1, 0.5, true), rig.today(&planes(&rig.device, &picture(92))));
        assert!(mean_diff(&rig.at_from(&b, &c, 1, 1.0, true), &real_c) < 0.01 && mean_diff(&rig.at_from(&b, &c, 1, 0.0, true), &real_b) < 0.01);
        let plain = rig.at_from(&b, &c, 1, 0.5, false);
        assert!(mean_diff(&between, &middle) < mean_diff(&plain, &middle) * 0.35, "B → C's field is in slot 1");
    }

    /// NV12 planes: a fine, busy texture (leaves, gravel) panned by `pan`, behind a 64×64
    /// textured patch whose left edge is at `x` (a character the camera follows while it turns).
    fn busy(pan: i32, x: u32) -> (Vec<u8>, Vec<u8>) {
        let hash = |a: u32, b: u32| ((a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)) % 160) as u8 + 48;
        let mut y = vec![0u8; (W * H) as usize];
        for row in 0..H {
            for col in 0..W {
                let u = (col as i32 - pan + 1000) as u32;
                let inside = (x..x + 64).contains(&col) && (40..104).contains(&row);
                let ground = (hash(u / 2, row / 2) as u32 + hash(u / 5 + 7, row / 5 + 3) as u32) / 2;
                y[(row * W + col) as usize] = if inside { hash((col - x) / 3, row / 3) } else { ground as u8 };
            }
        }
        (y, vec![128u8; (W * H / 2) as usize])
    }

    /// How many pixels are torn: more than 48 levels off both the true middle picture and a plain
    /// cross-fade (the fallback where motion can't be trusted, soft rather than torn).
    fn torn(picture: &[f32], truth: &[f32], plain: &[f32]) -> usize {
        picture.iter().zip(truth).zip(plain).filter(|((p, t), c)| (*p - *t).abs() > 48.0 && (*p - *c).abs() > 48.0).count()
    }

    #[test]
    fn a_busy_pan_behind_a_moving_patch_doesnt_tear() {
        // #265: on a busy texture single pixels matched by chance and were left unwarped,
        // and per-pixel vector choices broke the patch's edges into fragments.
        for tier in [Tier::Flow, Tier::Fine] {
            let rig = setup_tier(tier);
            let (a, b, middle) = (planes(&rig.device, &busy(0, 80)), planes(&rig.device, &busy(-6, 82)), planes(&rig.device, &busy(-3, 81)));
            let real_middle = rig.today(&middle);
            rig.pre(0, &a, None);
            assert!(rig.pre(1, &b, Some((0, false))));
            let flow = rig.at(&a, &b, 0.5, true);
            let plain = rig.at(&a, &b, 0.5, false);
            let flow_torn = torn(&flow, &real_middle, &plain);
            eprintln!("{tier:?} busy pan: {flow_torn} torn pixels");
            // 24 with the old per-pixel choices and still test, 1 now.
            assert!(flow_torn < 8, "{tier:?}: {flow_torn} torn pixels");
        }
    }

    /// NV12 planes: a flat wall, a textured floor below it, and a thin textured post (8 px wide)
    /// with its left edge at `x`: a fast pan moves the post further than its own width.
    fn post(x: u32) -> (Vec<u8>, Vec<u8>) {
        let hash = |a: u32, b: u32| ((a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)) % 160) as u8 + 48;
        let mut y = vec![0u8; (W * H) as usize];
        for row in 0..H {
            for col in 0..W {
                let on_post = (x..x + 8).contains(&col) && row < 104;
                y[(row * W + col) as usize] = if on_post { 220 - (row % 7) as u8 * 10 } else if row >= 104 { hash(col / 3, row / 3) } else { 90 };
            }
        }
        (y, vec![128u8; (W * H / 2) as usize])
    }

    #[test]
    fn a_thin_post_panning_across_a_flat_wall_isnt_dropped() {
        // #265: where the post is halfway, the flat wall is flat in A and in B alike, and it was
        // judged still and left unwarped: the post vanished from the in-between frame.
        for tier in [Tier::Flow, Tier::Fine] {
            let rig = setup_tier(tier);
            let (a, b, middle) = (planes(&rig.device, &post(100)), planes(&rig.device, &post(124)), planes(&rig.device, &post(112)));
            let real_middle = rig.today(&middle);
            rig.pre(0, &a, None);
            rig.pre(1, &b, Some((0, false)));
            let flow = rig.at(&a, &b, 0.5, true);
            // The post's middle position, on the wall, away from its edges.
            let missing = (20..90usize).flat_map(|row| (113..119usize).map(move |col| row * W as usize + col)).filter(|i| (flow[*i] - real_middle[*i]).abs() > 48.0).count();
            eprintln!("{tier:?} thin post: {missing} of 420 post pixels missing");
            // All 420 went with the old still test, and 204 with a 5x5 median of the blocks, which
            // outvotes a post narrower than a block; 120 now. The rest cross-fade on this tiny picture.
            assert!(missing < 200, "{tier:?}: {missing} of 420 post pixels missing halfway");
        }
    }

    #[test]
    fn the_history_copy_is_exact() {
        // The new game frame's planes go into xReveal's own textures by a render pass (#265): every
        // byte must come through unchanged, as a blit would.
        let device = device();
        let pass = VideoPass::new(&device).unwrap();
        let shaders = Shaders::new(&device, &pass).unwrap();
        let (y, uv) = busy(5, 80);
        let from = planes(&device, &(y.clone(), (0..uv.len()).map(|i| (i * 37 % 256) as u8).collect()));
        let owned = |format, w: usize, h: usize| {
            let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, w, h, false) };
            desc.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
            desc.setStorageMode(MTLStorageMode::Private);
            device.newTextureWithDescriptor(&desc).unwrap()
        };
        let to = [owned(MTLPixelFormat::R8Unorm, W as usize, H as usize), owned(MTLPixelFormat::RG8Unorm, (W / 2) as usize, (H / 2) as usize)];
        let command_buffer = pass.queue.commandBuffer().unwrap();
        for (from, to) in from.iter().zip(&to) {
            copy(&shaders, &command_buffer, from, to).unwrap();
        }
        let read = |t: &Texture, bpp: usize| {
            let (w, h) = (t.width(), t.height());
            let buffer = device.newBufferWithLength_options(w * h * bpp, MTLResourceOptions::StorageModeShared).unwrap();
            let blit = command_buffer.blitCommandEncoder().unwrap();
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                    t, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 }, MTLSize { width: w, height: h, depth: 1 }, &buffer, 0, w * bpp, w * h * bpp,
                );
            }
            blit.endEncoding();
            buffer
        };
        let (y_back, uv_back) = (read(&to[0], 1), read(&to[1], 2));
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        let bytes = |b: &Retained<ProtocolObject<dyn MTLBuffer>>, n: usize| unsafe { std::slice::from_raw_parts(b.contents().as_ptr() as *const u8, n) }.to_vec();
        assert!(bytes(&y_back, y.len()) == y, "luma copied exactly");
        let uv_expected: Vec<u8> = (0..uv.len()).map(|i| (i * 37 % 256) as u8).collect();
        assert!(bytes(&uv_back, uv.len()) == uv_expected, "chroma copied exactly");
    }

    #[test]
    fn a_scene_cut_shows_a_then_b() {
        // Every tier: the cut guard (Flow/Fine from the residual, Blend from the mean change alone)
        // shows A, then B.
        for tier in [Tier::Blend, Tier::Flow, Tier::Fine] {
            let rig = setup_tier(tier);
            let dark = (vec![20u8; (W * H) as usize], vec![128u8; (W * H / 2) as usize]);
            let (a, b) = (planes(&rig.device, &picture(80)), planes(&rig.device, &dark));
            let (real_a, real_b) = (rig.today(&a), rig.today(&b));
            rig.pre(0, &a, None);
            rig.pre(1, &b, Some((0, false)));
            assert!(mean_diff(&rig.at(&a, &b, 0.3, tier != Tier::Blend), &real_a) < 0.01, "{tier:?}: before the middle: A, no blend");
            assert!(mean_diff(&rig.at(&a, &b, 0.7, tier != Tier::Blend), &real_b) < 0.01, "{tier:?}: after it: B");
        }
    }

    /// GPU time at the real sizes, per tier (#302's prototype): the pre-pass on a 1920×1080 NV12
    /// pair, and the blend mode into a 3024×1964 Retina drawable, with the steady pre-pass share
    /// at 30 and 60 fps content. The M3's hold-the-refresh check is #302's item 2. Run by hand:
    /// `cargo test --release -- --ignored framegen_gpu_time --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn framegen_gpu_time() {
        let device = device();
        let pass = VideoPass::new(&device).expect("video pass");
        let shaders = Shaders::new(&device, &pass).expect("shaders");
        let (w, h) = (1920usize, 1080usize);
        let frame = |shift: usize| -> Planes {
            let luma: Vec<u8> = (0..w * h).map(|i| (((i % w + shift) * 7 + (i / w) * 13) % 251) as u8).collect();
            let chroma: Vec<u8> = (0..w.div_ceil(2) * h.div_ceil(2) * 2).map(|i| (i % 241) as u8).collect();
            [texture(&device, MTLPixelFormat::R8Unorm, (w, h), &luma, 1), texture(&device, MTLPixelFormat::RG8Unorm, (w.div_ceil(2), h.div_ceil(2)), &chroma, 2)]
        };
        let (a, b) = (frame(0), frame(5));
        let info = FrameInfo { width: w as u32, height: h as u32, layout: Layout::Nv12, os_squeezed: false };
        let median = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        };
        let (out_w, out_h) = (3024usize, 1964usize);
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, out_w, out_h, false) };
        desc.setUsage(MTLTextureUsage::RenderTarget);
        desc.setStorageMode(MTLStorageMode::Private);
        let target = device.newTextureWithDescriptor(&desc).expect("target");
        let plan = picture::plan(info, &PictureSettings::default(), (out_w as f64, out_h as f64));
        for tier in [Tier::Blend, Tier::Flow, Tier::Fine] {
            let sized = Sized::new(&device, w as u32, h as u32, tier).expect("sized");
            let flow_valid = tier != Tier::Blend;
            let run = |frame: &Planes, lum_b: usize, pair: Option<(usize, bool)>| {
                let command_buffer = pass.queue.commandBuffer().expect("command buffer");
                pre_pass(&shaders, &command_buffer, &sized, lum_b, [&frame[0], &frame[1]], info, pair, 0, tier).expect("pre-pass");
                command_buffer.commit();
                command_buffer.waitUntilCompleted();
                (command_buffer.GPUEndTime() - command_buffer.GPUStartTime()) * 1000.0
            };
            run(&a, 0, None);
            // Alternating pairs, as the video loop does: B's pyramid and the field's slot swap each time.
            let mut times = Vec::new();
            let (mut lum_b, mut block_cur) = (1usize, 0usize);
            for n in 0..60 {
                let frame = if n % 2 == 0 { &b } else { &a };
                times.push(run(frame, lum_b, Some((block_cur, n > 0))));
                lum_b = 1 - lum_b;
                block_cur = 1 - block_cur;
            }
            let pre = median(times);
            // ms of GPU per second of wall time, as a share of the GPU, at the game's rate.
            eprintln!("pre-pass 1920x1080 {tier:?}: GPU {pre:.2} ms median of 60 | steady pre-pass ≈ {:.1}% at 30 fps, {:.1}% at 60", pre * 30.0 / 10.0, pre * 60.0 / 10.0);

            let mut times = Vec::new();
            for _ in 0..120 {
                let command_buffer = pass.queue.commandBuffer().expect("command buffer");
                blend(&shaders, &pass, &command_buffer, &target, &plan, [&a[0], &a[1]], [&b[0], &b[1]], &sized, 0, 0.5, flow_valid, tier).expect("blend");
                command_buffer.commit();
                command_buffer.waitUntilCompleted();
                times.push((command_buffer.GPUEndTime() - command_buffer.GPUStartTime()) * 1000.0);
            }
            let blend = median(times);
            eprintln!(
                "blend {tier:?} into {out_w}x{out_h}: GPU {blend:.2} ms median of 120 | steady while On ≈ {:.1}% at 30 fps, {:.1}% at 60 (pre-pass + blend, of 16.7 ms)",
                (pre * 30.0 + blend * 120.0) / 10.0,
                (pre * 60.0 + blend * 120.0) / 10.0
            );
        }
    }
}
