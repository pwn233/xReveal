//! The MetalFX frame interpolator — macOS's own vendor engine (ADR 0004, #303): two rendered
//! frames in, one intermediate out at a fraction of the cost. The engine estimates its own
//! motion from the frames alone; xReveal keeps the cadence lock, the game clock, the hold and
//! the Target, and asks it once per locked pair in the same ahead-running slot the motion
//! pre-pass uses. xReveal's planes are NV12; the engine wants rendered frames, so each pair's
//! A and B decode into BGRA8 through the video pass's own shader first (the intermediate comes
//! back the same way), and the refreshes that aren't the pair's real frame show the intermediate.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLPixelFormat, MTLTexture, MTLTextureDescriptor, MTLTextureUsage};
use objc2_metal_fx::{MTLFXFrameInterpolator, MTLFXFrameInterpolatorBase, MTLFXFrameInterpolatorDescriptor};

/// Whether this machine can run MetalFX frame interpolation: the framework's own device query,
/// asked once per process (the video pipeline's device, at construction — cheap and safe).
pub fn device_ok(device: &ProtocolObject<dyn MTLDevice>) -> bool {
    unsafe { MTLFXFrameInterpolatorDescriptor::supportsDevice(device) }
}

/// The §4 budget for an engine's per-pair cost (ADR 0004: "the same probe that hides Fine
/// motion"): the interpolation's median GPU time per pair at 1080p, over which the Engine row
/// hides and the session falls back to xReveal's engine. The budget leaves the conversion, the
/// presentable draw and the presentation their room inside the refresh.
pub const METALFX_BUDGET_MS: f64 = 2.5;

/// One interpolation slot: the engine textures for one source size. The textures mirror the
/// schedule's pair — `a` the older frame's decode (the real frame, shown at phase 0), `b` the
/// newer's (whose moment is ahead) — and `out` holds the pair's intermediate. The capture-time
/// bookkeeping lives on the Generator (it knows its own plane rotations).
pub(super) struct Interpolator {
    inner: Retained<ProtocolObject<dyn MTLFXFrameInterpolator>>,
    pub(super) size: (u32, u32),
    pub(super) a: Retained<ProtocolObject<dyn MTLTexture>>,
    pub(super) b: Retained<ProtocolObject<dyn MTLTexture>>,
    /// Two intermediate slots, like the dense field: the next pair's interpolation runs while
    /// this pair's intermediate still draws.
    pub(super) out: [Retained<ProtocolObject<dyn MTLTexture>>; 2],
    /// The slot the NEXT encode writes; the pair's intermediate is the other one.
    pub(super) slot: usize,
}

impl Interpolator {
    /// Makes the engine for one source size. `None` when the device or the engine refuses —
    /// the caller falls back to xReveal's engine with a plain line.
    pub(super) fn new(device: &ProtocolObject<dyn MTLDevice>, w: u32, h: u32) -> Option<Self> {
        if !device_ok(device) {
            return None;
        }
        let desc = unsafe { MTLFXFrameInterpolatorDescriptor::new() };
        unsafe {
            desc.setColorTextureFormat(MTLPixelFormat::BGRA8Unorm);
            desc.setOutputTextureFormat(MTLPixelFormat::BGRA8Unorm);
            desc.setInputWidth(w as usize);
            desc.setInputHeight(h as usize);
            desc.setOutputWidth(w as usize);
            desc.setOutputHeight(h as usize);
        }
        // 2× is the contract (ADR 0004): the intermediate sits halfway between the pair's frames.
        let inner = unsafe { desc.newFrameInterpolatorWithDevice(device) }?;
        let tex = || {
            let d = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, w as usize, h as usize, false) };
            d.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
            d.setStorageMode(objc2_metal::MTLStorageMode::Private);
            device.newTextureWithDescriptor(&d)
        };
        let a = tex()?;
        let b = tex()?;
        let out = [tex()?, tex()?];
        Some(Self { inner, size: (w, h), a, b, out, slot: 0 })
    }

    /// One pair's interpolation, encoded into `command_buffer`: the engine estimates the motion
    /// between A and B and writes the intermediate into this pair's slot. `dt` is the pair's
    /// game-clock interval; `reset` drops the engine's history (a cut, a new format). The
    /// intermediate the refreshes show is the slot just written.
    pub(super) fn encode_pair(
        &mut self,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
        dt: f32,
        reset: bool,
    ) -> Result<(), String> {
        let out = &self.out[self.slot];
        unsafe {
            self.inner.setPrevColorTexture(Some(&self.a));
            self.inner.setColorTexture(Some(&self.b));
            self.inner.setOutputTexture(Some(out));
            self.inner.setDeltaTime(dt);
            self.inner.setShouldResetHistory(reset);
            self.inner.encodeToCommandBuffer(command_buffer);
        }
        self.slot = 1 - self.slot;
        Ok(())
    }

    /// The intermediate of the pair just encoded — what its refreshes show.
    pub(super) fn intermediate(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.out[self.slot ^ 1]
    }

    /// The textures rotate in the ahead-running slot: the pair's newer decode becomes the next
    /// pair's older one.
    pub(super) fn swap(&mut self) {
        std::mem::swap(&mut self.a, &mut self.b);
    }
}

/// The one-shot MetalFX probe (§4, ADR 0004): 24 timed interpolation pairs at 1080p on the real
/// device, each pair the command buffer's own GPU start→end interval, median per pair — the
/// same shape as the Fine-motion probe. Runs once, at Frame generation's start while the
/// cadence is still finding itself. `None` on any failure, and MetalFX then hides as if over
/// budget: a probe that can't even build the interpolator means the engine can't run here.
/// (Unlike the Fine-motion probe's failure, which says nothing about the machine and keeps
/// Fine offered, #308.)
pub(super) fn probe(device: &ProtocolObject<dyn MTLDevice>, queue: &ProtocolObject<dyn MTLCommandQueue>) -> Option<f64> {
    let (w, h) = (1920u32, 1080u32);
    let mut interp = Interpolator::new(device, w, h)?;
    // Content the engine can chew on: two striped frames a fraction apart, A then B. The engine
    // estimates its own motion; the cost doesn't depend on what it finds. The textures fill
    // through a buffer blit, as the Fine probe's planes do.
    let frame = |phase: usize| -> Vec<u8> {
        (0..h as usize)
            .flat_map(|row| {
                (0..w as usize).flat_map(move |col| {
                    let v = ((row * 7 + col * 3 + phase * 17) % 235) as u8;
                    [v, (v + 40) % 235, (235 - v) % 235, 255]
                })
            })
            .collect()
    };
    let a_bytes = frame(0);
    let b_bytes = frame(1);
    fill_texture(queue, &interp.a, &a_bytes);
    fill_texture(queue, &interp.b, &b_bytes);

    let mut times = Vec::with_capacity(24);
    for pair in 0..32 {
        let command_buffer = queue.commandBuffer()?;
        interp.encode_pair(&command_buffer, 1.0 / 30.0, false).ok()?;
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        if pair >= 8 {
            times.push((command_buffer.GPUEndTime() - command_buffer.GPUStartTime()) * 1000.0);
        }
    }
    times.sort_by(|a, b| a.total_cmp(b));
    Some(times[times.len() / 2])
}

/// Fills one BGRA8 texture with `bytes` through a buffer blit (the Fine probe's route).
fn fill_texture(queue: &ProtocolObject<dyn MTLCommandQueue>, texture: &ProtocolObject<dyn MTLTexture>, bytes: &[u8]) -> bool {
    use objc2_metal::{MTLBlitCommandEncoder as _, MTLCommandEncoder as _, MTLResource as _, MTLResourceOptions, MTLTexture as _};
    let device = texture.device();
    let Some(buffer) = (unsafe {
        device.newBufferWithBytes_length_options(
            std::ptr::NonNull::new_unchecked(bytes.as_ptr() as *mut std::ffi::c_void),
            bytes.len(),
            MTLResourceOptions(MTLResourceOptions::StorageModeShared.0),
        )
    }) else {
        return false;
    };
    let Some(command_buffer) = queue.commandBuffer() else { return false };
    let Some(blit) = command_buffer.blitCommandEncoder() else { return false };
    let row = texture.width() * 4;
    unsafe {
        blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
            &buffer,
            0,
            row,
            row * texture.height(),
            objc2_metal::MTLSize { width: texture.width(), height: texture.height(), depth: 1 },
            texture,
            0,
            0,
            objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
        );
    }
    blit.endEncoding();
    command_buffer.commit();
    command_buffer.waitUntilCompleted();
    true
}
