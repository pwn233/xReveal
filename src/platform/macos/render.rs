//! The video thread on macOS: takes the newest frame, wraps its planes as Metal textures with no
//! copy (made once per capture buffer from its IOSurface), draws them in one shader pass planned by
//! `video::picture`, and presents on arrival (docs/spec/v1.md §3.3, §3.4).

use std::ptr::NonNull;
use std::sync::Arc;

use block2::RcBlock;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_io_surface::IOSurfaceRef;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetIOSurface,
    CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidthOfPlane, CVPixelBufferIsPlanar,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVReturnSuccess,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLLibrary, MTLLoadAction,
    MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use objc2_metal::MTLDrawable;
use objc2_quartz_core::{CACurrentMediaTime, CAMetalDrawable};

use super::capture::{PixelBuffer, fourcc};
use super::surface::RenderTarget;
use crate::video::flat;
use crate::video::picture::{self, FrameInfo, Layout, Plan, ShaderParams};
use crate::video::{VideoShared, lock, timing};
use crate::video::slot::FrameSlot;

// Frame generation's GPU half (docs/spec/v1.md §3.4; ADR 0003) and its loop on the video thread
// (§3.3; #265).
#[path = "framegen.rs"]
mod framegen;
#[path = "generate.rs"]
pub mod generate;

const SHADER: &str = include_str!("video.metal");

/// `420v`: bi-planar 4:2:0, video range (macOS squeezed the card's levels into it).
const NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");
/// `420f`: bi-planar 4:2:0, full range.
const NV12_FULL_RANGE: u32 = u32::from_be_bytes(*b"420f");
/// `yuvs`: packed 4:2:2 in Y0 Cb Y1 Cr order (YUY2), as the card delivers it uncompressed.
const YUY2: u32 = u32::from_be_bytes(*b"yuvs");

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

/// The Fine-motion budget (§4), for the remembered answers' log line.
pub(super) const FINE_BUDGET_MS: f64 = framegen::FINE_BUDGET_MS;

/// What the remembered probe answers are keyed by (#308): xReveal's version, the OS build, the
/// GPU and the Fine block size (a developer override changes what the Fine probe costs).
pub(super) fn probe_machine(device: &ProtocolObject<dyn MTLDevice>) -> String {
    let block = framegen::fine_block();
    format!("xReveal {} · {} · {} · Fine {block}×{block}", crate::whats_new::VERSION, super::crash::os_version(), device.name())
}

/// Puts remembered probe answers in place when they were measured on this same machine, before
/// Frame generation first starts (#308): the probes then don't run, so the picture that has just
/// started doesn't hold while they do. The same rules as the probes' own answers decide. Returns
/// whether they were used.
pub(super) fn seed_probes(fg: &mut crate::video::FrameGenShared, remembered: &crate::setup::FrameGenProbes, machine: &str) -> bool {
    if remembered.machine != machine || remembered.is_empty() {
        return false;
    }
    if let Some(ms) = remembered.fine_ms {
        fg.fine_ms = Some(ms);
        fg.fine_ok = Some(framegen::fine_offered(Some(ms)));
    }
    if let Some(ms) = remembered.metalfx_ms {
        fg.metalfx_ms = Some(ms);
        fg.metalfx_ok = Some(ms <= super::metalfx::METALFX_BUDGET_MS);
    }
    true
}

/// Runs until the slot is closed. While Frame generation is On it runs [`generate::run`], and
/// today's frame-driven loop otherwise.
pub fn run(target: RenderTarget, slot: &FrameSlot<PixelBuffer>, shared: Arc<VideoShared>) {
    let mut renderer = match Renderer::new(target, shared.clone()) {
        Ok(renderer) => renderer,
        Err(error) => {
            eprintln!("video: {error}");
            return;
        }
    };
    // Frame generation's shaders: made the first time it turns on, and kept (they're not textures).
    let mut shaders: Option<framegen::Shaders> = None;
    let mut failed = !generate::supported();
    let wanted = |shared: &VideoShared| lock(&shared.framegen).on;
    loop {
        let setting = wanted(&shared);
        if setting && !failed && shaders.is_none() {
            match framegen::Shaders::new(&renderer.target.device, &renderer.pass) {
                Ok(made) => shaders = Some(made),
                Err(error) => {
                    crate::log::error("video", format!("Frame generation's shaders: {error}"));
                    failed = true;
                }
            }
        }
        let Some(ready) = shaders.as_ref().filter(|_| setting && !failed) else {
            lock(&shared.framegen).state = crate::video::framegen::State::Off;
            // Off: today's path exactly, until the setting changes.
            if off(&mut renderer, slot, &shared, || wanted(&shared) != setting) == timing::Ended::Closed {
                return;
            }
            continue;
        };
        match generate::run(&mut renderer, slot, &shared, ready) {
            Ok(generate::Ended::Closed) => return,
            Ok(generate::Ended::Off) => {}
            Err(error) => {
                crate::log::error("video", format!("Frame generation stopped: {error}"));
                failed = true;
            }
        }
        lock(&shared.framegen).state = crate::video::framegen::State::Off;
    }
}

/// Today's loop: each frame drawn and presented on arrival, through the delay stage, until `stop`.
fn off(renderer: &mut Renderer, slot: &FrameSlot<PixelBuffer>, shared: &Arc<VideoShared>, stop: impl Fn() -> bool) -> timing::Ended {
    let mut in_flight: Option<InFlight> = None;
    let mut reported = false;
    let ended = timing::run_video_loop_until(
        slot,
        &shared.delay,
        &shared.stats,
        || CACurrentMediaTime(),
        |frame| {
            autoreleasepool(|_| match renderer.draw(frame) {
                Ok(Some(next)) => {
                    crate::video::mark_first_present();
                    // Keep the previous frame's buffers alive until the GPU is done with them.
                    if let Some(previous) = in_flight.replace(next) {
                        previous.command_buffer.waitUntilCompleted();
                        record_gpu_time(shared, &previous.command_buffer, "off-draw");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    if !reported {
                        eprintln!("video: {error}");
                        reported = true;
                    }
                }
            })
        },
        stop,
    );
    if let Some(last) = in_flight {
        last.command_buffer.waitUntilCompleted();
        record_gpu_time(shared, &last.command_buffer, "off-draw");
    }
    ended
}

/// The compiled video shader, ready to draw a planned frame into any BGRA8 texture.
pub struct VideoPass {
    pub queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// The engine path (MetalFX, ADR 0004): an already-decoded colour frame through the plan.
    passthrough: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// The compiled video shader library, which Frame generation's blend mode is also built from.
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
}

impl VideoPass {
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Result<Self, String> {
        let queue = device.newCommandQueue().ok_or("no Metal command queue")?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
            .map_err(|e| format!("video shader failed to compile: {}", e.localizedDescription()))?;
        let function = |name: &str| library.newFunctionWithName(&NSString::from_str(name)).ok_or(format!("missing {name}"));
        let pipeline_for = |fragment: &str| -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, String> {
            let descriptor = MTLRenderPipelineDescriptor::new();
            let (vertex, fragment) = (function("fullscreen_vertex")?, function(fragment)?);
            descriptor.setVertexFunction(Some(&vertex));
            descriptor.setFragmentFunction(Some(&fragment));
            unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
            device
                .newRenderPipelineStateWithDescriptor_error(&descriptor)
                .map_err(|e| format!("video pipeline failed: {}", e.localizedDescription()))
        };
        let pipeline = pipeline_for("video_fragment")?;
        let passthrough = pipeline_for("passthrough_fragment")?;
        Ok(Self { queue, pipeline, passthrough, library })
    }

    /// Encodes one frame: clears `target` to black and draws `planes` through `plan`.
    pub fn encode(
        &self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        target: &ProtocolObject<dyn MTLTexture>,
        planes: [&ProtocolObject<dyn MTLTexture>; 2],
        plan: &Plan,
    ) -> Result<(), String> {
        let pass = MTLRenderPassDescriptor::new();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });
        attachment.setStoreAction(MTLStoreAction::Store);

        let encoder = command_buffer.renderCommandEncoderWithDescriptor(&pass).ok_or("no render encoder")?;
        let vp = plan.viewport;
        encoder.setRenderPipelineState(&self.pipeline);
        encoder.setViewport(MTLViewport { originX: vp.x, originY: vp.y, width: vp.width, height: vp.height, znear: 0.0, zfar: 1.0 });
        unsafe {
            encoder.setFragmentTexture_atIndex(Some(planes[0]), 0);
            encoder.setFragmentTexture_atIndex(Some(planes[1]), 1);
            encoder.setFragmentBytes_length_atIndex(NonNull::from(&plan.params).cast(), size_of::<ShaderParams>(), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        encoder.endEncoding();
        Ok(())
    }

    /// Encodes one already-decoded colour frame (the engine path, ADR 0004): `picture` through
    /// `plan` into `target`. The same geometry the planes would get.
    pub fn encode_passthrough(
        &self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        target: &ProtocolObject<dyn MTLTexture>,
        picture: &ProtocolObject<dyn MTLTexture>,
        plan: &Plan,
    ) -> Result<(), String> {
        let pass = MTLRenderPassDescriptor::new();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });
        attachment.setStoreAction(MTLStoreAction::Store);

        let encoder = command_buffer.renderCommandEncoderWithDescriptor(&pass).ok_or("no render encoder")?;
        let vp = plan.viewport;
        encoder.setRenderPipelineState(&self.passthrough);
        encoder.setViewport(MTLViewport { originX: vp.x, originY: vp.y, width: vp.width, height: vp.height, znear: 0.0, zfar: 1.0 });
        unsafe {
            encoder.setFragmentTexture_atIndex(Some(picture), 0);
            encoder.setFragmentBytes_length_atIndex(NonNull::from(&plan.params).cast(), size_of::<ShaderParams>(), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        encoder.endEncoding();
        Ok(())
    }
}

struct Renderer {
    target: RenderTarget,
    pass: VideoPass,
    /// Each capture buffer's planes as Metal textures, made the first time the buffer comes round
    /// (see [`Renderer::textures`]), by IOSurface ID. The surface is kept, so its ID stays its own.
    surfaces: Vec<(u32, CFRetained<IOSurfaceRef>, Vec<Texture>)>,
    shared: Arc<VideoShared>,
}

/// More buffers than any capture pool cycles through: past this the cache starts over (a new
/// Source or Video format brings a new pool).
const MAX_SURFACES: usize = 16;

/// Everything a submitted frame still needs until the GPU has finished with it.
/// Adds a completed frame's GPU time to the video pass's total (#218): what a Metal System Trace
/// shows for it, unlike macOS's per-process counter (#200). `tag` names the buffer's work for the
/// XREVEAL_GPU_DEBUG span log (#307).
fn record_gpu_time(shared: &VideoShared, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>, tag: &str) {
    let (start, end) = (command_buffer.GPUStartTime(), command_buffer.GPUEndTime());
    if start.is_finite() && end.is_finite() && end > start {
        if std::env::var_os("XREVEAL_GPU_DEBUG").is_some_and(|v| v == "1") {
            eprintln!("gpu: {tag} span {start:.3}..{end:.3} = {:.3}", end - start);
        }
        lock(&shared.gpu).span(std::time::Instant::now(), start, end);
    }
}

struct InFlight {
    command_buffer: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    /// The capture buffer stays retained while the GPU reads it, so the capture pool can't reuse it.
    _frame: PixelBuffer,
}

impl Renderer {
    fn new(target: RenderTarget, shared: Arc<VideoShared>) -> Result<Self, String> {
        let pass = VideoPass::new(&target.device)?;
        Ok(Self { target, pass, surfaces: Vec::new(), shared })
    }

    /// Draws one frame and presents it. `Ok(None)` when there is nothing to draw into yet.
    fn draw(&mut self, frame: PixelBuffer) -> Result<Option<InFlight>, String> {
        let image = &*frame.image;
        let (info, textures) = self.wrap(image)?;
        self.observe_flat(image, info);
        let Some(size) = self.follow_size() else {
            return Ok(None);
        };
        let Some(drawable) = self.target.layer.nextDrawable() else {
            return Ok(None);
        };

        let settings = *lock(&self.shared.picture);
        let plan = picture::plan(info, &settings, (size.width, size.height));
        let command_buffer = self.pass.queue.commandBuffer().ok_or("no command buffer")?;
        let second = textures.get(1).unwrap_or(&textures[0]);
        self.pass.encode(&command_buffer, &drawable.texture(), [&textures[0], second], &plan)?;
        // Record when the frame actually reached the screen (Metal's host-time present time).
        let (shared, stamps) = (self.shared.clone(), frame.stamps);
        let on_presented = RcBlock::new(move |presented: NonNull<ProtocolObject<dyn MTLDrawable>>| {
            let at = unsafe { presented.as_ref() }.presentedTime();
            lock(&shared.stats).presented(stamps, at, false);
        });
        unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&on_presented)) };
        // NOTE (#307): the present rides IN this buffer, deliberately. A split-present buffer
        // (work commits clean, a tiny buffer presents) was tried and measured worse: on this
        // OS the buffer windows are scheduler residency, not pure execution, and the buffer
        // after the present absorbs the remaining flip wait into its own window — the wait
        // moved into the pre-pass spans, the total went up (42% → 72%). Whatever counted
        // buffer follows the present in the in-order queue pays the wait; a work-only number
        // needs per-encoder counter sampling, not window arithmetic.
        command_buffer.presentDrawable(ProtocolObject::from_ref(&*drawable));
        command_buffer.commit();

        Ok(Some(InFlight { command_buffer, _frame: frame }))
    }

    /// The frame's planes as Metal textures, and what the shader needs to know about them.
    fn wrap(&mut self, image: &CVPixelBuffer) -> Result<(FrameInfo, Vec<Texture>), String> {
        match CVPixelBufferGetPixelFormatType(image) {
            format @ (NV12_VIDEO_RANGE | NV12_FULL_RANGE) => {
                let textures = self.textures(image, &[(0, MTLPixelFormat::R8Unorm, 1), (1, MTLPixelFormat::RG8Unorm, 1)])?;
                let size = (CVPixelBufferGetWidthOfPlane(image, 0) as u32, CVPixelBufferGetHeightOfPlane(image, 0) as u32);
                let info = FrameInfo { width: size.0, height: size.1, layout: Layout::Nv12, os_squeezed: format == NV12_VIDEO_RANGE };
                Ok((info, textures))
            }
            YUY2 if !CVPixelBufferIsPlanar(image) => {
                let width = objc2_core_video::CVPixelBufferGetWidth(image) as u32;
                let height = objc2_core_video::CVPixelBufferGetHeight(image) as u32;
                let textures = self.textures(image, &[(0, MTLPixelFormat::RGBA8Unorm, 2)])?;
                Ok((FrameInfo { width, height, layout: Layout::Yuy2, os_squeezed: false }, textures))
            }
            other => Err(format!("pixel format {} isn't drawn yet", fourcc(other))),
        }
    }

    /// A few luma samples, to notice a picture that stays one flat colour (#108).
    fn observe_flat(&self, image: &CVPixelBuffer, info: FrameInfo) {
        let size = (info.width as usize, info.height as usize);
        if let Some(samples) = with_luma(image, size, luma_step(info.layout), |luma| flat::luma_grid(size.0, size.1, luma)) {
            lock(&self.shared.flat).observe(&samples, std::time::Instant::now());
        }
    }

    /// Keeps the layer's drawables the size of its bounds in pixels; `None` while it has no area.
    fn follow_size(&self) -> Option<CGSize> {
        let layer = &self.target.layer;
        let bounds = layer.bounds();
        let scale = layer.contentsScale();
        let size = CGSize { width: (bounds.size.width * scale).round(), height: (bounds.size.height * scale).round() };
        if size.width < 1.0 || size.height < 1.0 {
            return None;
        }
        if layer.drawableSize() != size {
            layer.setDrawableSize(size);
        }
        Some(size)
    }

    /// The frame's planes as Metal textures, without copying: `planes` lists each plane's index,
    /// texel format and how many image pixels one texel holds across (2 for packed YUY2 viewed as
    /// RGBA). The capture card cycles through a small pool of buffers, so each buffer's textures
    /// are made the first time it comes round and reused after that. Wrapping the planes anew every
    /// frame (`CVMetalTextureCache`) was half of the video thread's CPU time (#118).
    fn textures(&mut self, image: &CVPixelBuffer, planes: &[(usize, MTLPixelFormat, usize)]) -> Result<Vec<Texture>, String> {
        let surface = CVPixelBufferGetIOSurface(Some(image)).ok_or("the frame isn't backed by an IOSurface")?;
        // By ID, not by object: frames come from macOS's camera service, and the same buffer can
        // arrive as a new IOSurfaceRef each time.
        let id = surface.id();
        if let Some((_, _, textures)) = self.surfaces.iter().find(|(known, _, _)| *known == id) {
            return Ok(textures.clone());
        }
        let textures = planes
            .iter()
            .map(|&(index, format, texel_pixels)| {
                let (width, height) = if CVPixelBufferIsPlanar(image) {
                    (CVPixelBufferGetWidthOfPlane(image, index), CVPixelBufferGetHeightOfPlane(image, index))
                } else {
                    (objc2_core_video::CVPixelBufferGetWidth(image), objc2_core_video::CVPixelBufferGetHeight(image))
                };
                let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, width.div_ceil(texel_pixels), height, false) };
                desc.setUsage(MTLTextureUsage::ShaderRead);
                desc.setStorageMode(MTLStorageMode::Shared);
                self.target.device.newTextureWithDescriptor_iosurface_plane(&desc, &surface, index).ok_or(format!("plane {index} texture failed"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if self.surfaces.len() >= MAX_SURFACES {
            self.surfaces.clear();
        }
        self.surfaces.push((id, surface, textures.clone()));
        Ok(textures)
    }
}

/// How far apart neighbouring luma values sit in the first plane: 1 byte for NV12, 2 for YUY2
/// (Y0 Cb Y1 Cr).
fn luma_step(layout: Layout) -> usize {
    if matches!(layout, Layout::Yuy2) { 2 } else { 1 }
}

/// Calls `f` with a reader of a `width`×`height` frame's luma, `luma(x, y)`, from its first plane,
/// where neighbouring luma values sit `step` bytes apart (see [`luma_step`]). The buffer is only
/// locked for reading, which doesn't copy it.
fn with_luma<R>(image: &CVPixelBuffer, (width, height): (usize, usize), step: usize, f: impl FnOnce(&dyn Fn(usize, usize) -> u8) -> R) -> Option<R> {
    let read_only = CVPixelBufferLockFlags::ReadOnly;
    if unsafe { CVPixelBufferLockBaseAddress(image, read_only) } != kCVReturnSuccess {
        return None;
    }
    let (base, row) = if CVPixelBufferIsPlanar(image) {
        (CVPixelBufferGetBaseAddressOfPlane(image, 0), CVPixelBufferGetBytesPerRowOfPlane(image, 0))
    } else {
        (CVPixelBufferGetBaseAddress(image), CVPixelBufferGetBytesPerRow(image))
    };
    let result = (!base.is_null() && row >= width * step).then(|| {
        // SAFETY: while the buffer is locked its first plane is `row` bytes for each of its `height` rows.
        let bytes = unsafe { std::slice::from_raw_parts(base as *const u8, row * height) };
        f(&|x, y| bytes[y * row + x * step])
    });
    unsafe { CVPixelBufferUnlockBaseAddress(image, read_only) };
    result
}

#[cfg(test)]
mod probe_seed_tests {
    use super::*;
    use crate::setup::FrameGenProbes;

    const HERE: &str = "xReveal 0.3.0 · macOS 27.2.1 (26B131) · Apple M3 · Fine 8×8";

    #[test]
    fn remembered_answers_count_only_on_the_same_machine() {
        let remembered = FrameGenProbes { machine: HERE.into(), fine_ms: Some(2.8), metalfx_ms: Some(4.8) };
        let mut fg = crate::video::FrameGenShared::default();
        assert!(!seed_probes(&mut fg, &remembered, "xReveal 0.3.1 · macOS 27.2.1 (26B131) · Apple M3 · Fine 8×8"), "an update probes again");
        assert_eq!((fg.fine_ok, fg.metalfx_ok, fg.fine_ms), (None, None, None));
        assert!(seed_probes(&mut fg, &remembered, HERE));
        assert_eq!((fg.fine_ok, fg.metalfx_ok), (Some(false), Some(false)), "both over the 2.5 ms budget");
        assert_eq!((fg.fine_ms, fg.metalfx_ms), (Some(2.8), Some(4.8)));
    }

    #[test]
    fn a_missing_answer_leaves_its_probe_to_run() {
        let remembered = FrameGenProbes { machine: HERE.into(), fine_ms: Some(1.9), metalfx_ms: None };
        let mut fg = crate::video::FrameGenShared::default();
        assert!(seed_probes(&mut fg, &remembered, HERE));
        assert_eq!(fg.fine_ok, Some(true));
        assert_eq!(fg.metalfx_ok, None, "MetalFX not measured yet: its probe runs when it's asked for");
        assert!(!seed_probes(&mut fg, &FrameGenProbes { machine: HERE.into(), ..Default::default() }, HERE));
    }
}

#[cfg(test)]
mod gpu_tests {
    //! The MSL shader against the CPU reference (`video::picture::gpu_check`), offscreen.
    use super::*;
    use crate::video::picture::{gpu_check, reference};
    use objc2_metal::{
        MTLBlitCommandEncoder, MTLBuffer, MTLCopyAllDevices, MTLCreateSystemDefaultDevice, MTLOrigin, MTLRegion,
        MTLResourceOptions, MTLSize, MTLStorageMode, MTLTextureDescriptor, MTLTextureUsage,
    };

    pub(super) fn device() -> Retained<ProtocolObject<dyn MTLDevice>> {
        // CI's paravirtual GPU isn't always the "default" device for a command-line process.
        MTLCreateSystemDefaultDevice()
            .or_else(|| MTLCopyAllDevices().firstObject())
            .expect("a Metal device (local GPU or CI's paravirtual one)")
    }

    pub(super) fn texture(device: &ProtocolObject<dyn MTLDevice>, format: MTLPixelFormat, (width, height): (usize, usize), bytes: &[u8], bpp: usize) -> Texture {
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, width, height, false) };
        desc.setUsage(MTLTextureUsage::ShaderRead);
        let t = device.newTextureWithDescriptor(&desc).expect("texture");
        let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width, height, depth: 1 } };
        unsafe { t.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, NonNull::new(bytes.as_ptr() as *mut _).unwrap(), width * bpp) };
        t
    }

    fn render(device: &ProtocolObject<dyn MTLDevice>, pass: &VideoPass, planes: &reference::Planes, plan: &Plan) -> Vec<[f32; 3]> {
        let (w, h) = (gpu_check::FRAME.0 as usize, gpu_check::FRAME.1 as usize);
        let (a, b) = match planes.layout {
            Layout::Nv12 => (
                texture(device, MTLPixelFormat::R8Unorm, (w, h), planes.first, 1),
                texture(device, MTLPixelFormat::RG8Unorm, (w.div_ceil(2), h.div_ceil(2)), planes.second, 2),
            ),
            Layout::Yuy2 => {
                let t = texture(device, MTLPixelFormat::RGBA8Unorm, (w.div_ceil(2), h), planes.first, 4);
                (t.clone(), t)
            }
            Layout::Ycbcr444 => {
                let t = texture(device, MTLPixelFormat::R8Unorm, (w * 3, h), planes.first, 1);
                (t.clone(), t)
            }
        };
        let (out_w, out_h) = (gpu_check::OUTPUT.0 as usize, gpu_check::OUTPUT.1 as usize);
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, out_w, out_h, false) };
        desc.setUsage(MTLTextureUsage::RenderTarget);
        desc.setStorageMode(MTLStorageMode::Private);
        let target = device.newTextureWithDescriptor(&desc).expect("target");
        let row_bytes = out_w * 4;
        let readback = device.newBufferWithLength_options(row_bytes * out_h, MTLResourceOptions::StorageModeShared).expect("buffer");

        let command_buffer = pass.queue.commandBuffer().expect("command buffer");
        pass.encode(&command_buffer, &target, [&a, &b], plan).expect("encode");
        let blit = command_buffer.blitCommandEncoder().expect("blit");
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &target,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: out_w, height: out_h, depth: 1 },
                &readback,
                0,
                row_bytes,
                row_bytes * out_h,
            );
        }
        blit.endEncoding();
        command_buffer.commit();
        command_buffer.waitUntilCompleted();

        let bytes = unsafe { std::slice::from_raw_parts(readback.contents().as_ptr() as *const u8, row_bytes * out_h) };
        bytes.as_chunks::<4>().0.iter().map(|p| [p[2] as f32 / 255.0, p[1] as f32 / 255.0, p[0] as f32 / 255.0]).collect()
    }

    /// GPU time of one frame at the real sizes: a 1920×1080 NV12 frame drawn to a 3024×1964
    /// Retina drawable (#56). Run by hand: `cargo test --release -- --ignored shader_gpu_time --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn shader_gpu_time() {
        use crate::video::picture::{FrameInfo, PictureSettings, plan};
        let device = device();
        let pass = VideoPass::new(&device).expect("video pass");
        let (w, h) = (1920usize, 1080usize);
        let luma: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
        let chroma: Vec<u8> = (0..w.div_ceil(2) * h.div_ceil(2) * 2).map(|i| (i % 241) as u8).collect();
        let a = texture(&device, MTLPixelFormat::R8Unorm, (w, h), &luma, 1);
        let b = texture(&device, MTLPixelFormat::RG8Unorm, (w.div_ceil(2), h.div_ceil(2)), &chroma, 2);
        let (out_w, out_h) = (3024usize, 1964usize);
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, out_w, out_h, false) };
        desc.setUsage(MTLTextureUsage::RenderTarget);
        desc.setStorageMode(MTLStorageMode::Private);
        let target = device.newTextureWithDescriptor(&desc).expect("target");
        let info = FrameInfo { width: w as u32, height: h as u32, layout: Layout::Nv12, os_squeezed: false };
        for (what, settings) in [
            ("fit", PictureSettings::default()),
            ("smart stretch to 21:9", PictureSettings { fill_mode: crate::video::picture::FillMode::SmartStretch, target_ratio: crate::video::picture::TargetRatio(64.0 / 27.0), ..Default::default() }),
        ] {
            let plan = plan(info, &settings, (out_w as f64, out_h as f64));
            let mut times = Vec::new();
            for _ in 0..120 {
                let command_buffer = pass.queue.commandBuffer().expect("command buffer");
                pass.encode(&command_buffer, &target, [&a, &b], &plan).expect("encode");
                command_buffer.commit();
                command_buffer.waitUntilCompleted();
                times.push((command_buffer.GPUEndTime() - command_buffer.GPUStartTime()) * 1000.0);
            }
            times.sort_by(f64::total_cmp);
            eprintln!("{what}: GPU {:.2} ms median, {:.2} ms p90 per frame", times[times.len() / 2], times[times.len() * 9 / 10]);
        }
    }

    #[test]
    fn msl_matches_reference() {
        let device = device();
        let pass = VideoPass::new(&device).expect("video pass");
        for layout in [Layout::Nv12, Layout::Yuy2, Layout::Ycbcr444] {
            gpu_check::assert_all_match(layout, |planes, plan| render(&device, &pass, planes, plan));
        }
    }
}
