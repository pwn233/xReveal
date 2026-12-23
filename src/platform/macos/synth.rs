//! A developer-only synthetic Source (`XREVEAL_SYNTH=1`, not part of any release path):
//! renders the shared reel (`video::synth_content` — the same renderer both OSes run) as a
//! 1280×720 NV12 signal straight into the video pipeline, so frame generation and the meters
//! can be measured on known ground truth with no capture card attached. This side is the
//! CVPixelBuffer plumbing; the picture is `video::synth_content`. The macOS twin of
//! `windows/synth.rs`.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use objc2_core_foundation::{CFDictionary, CFRetained, CFString};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_quartz_core::CACurrentMediaTime;

use super::capture::PixelBuffer;
use crate::video::signal::OpenError;
use crate::video::slot::FrameSlot;
use crate::video::synth_content::{self, HEIGHT, WIDTH};
use crate::video::timing::Stamps;

pub use crate::video::synth_content::fps;

/// One frame of the reel, as a CoreVideo pixel buffer the video pass wraps like any capture.
/// The attributes ask for IOSurface backing: the renderer wraps frames by their IOSurface, and
/// a plain (memory-only) pixel buffer isn't wrappable.
fn make_pixel_buffer(bytes: &[u8]) -> Option<CFRetained<CVPixelBuffer>> {
    unsafe {
        let key = CFString::from_str("IOSurfaceProperties"); // kCVPixelBufferIOSurfacePropertiesAllocationDictionary
        let props = CFDictionary::<CFString, CFString>::empty();
        let attrs = CFDictionary::from_slices(&[&*key], &[&*props]);
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let ret = CVPixelBufferCreate(
            None,
            WIDTH,
            HEIGHT,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            Some(attrs.as_ref()),
            NonNull::from(&mut out),
        );
        if ret != 0 || out.is_null() {
            return None;
        }
        // SAFETY: CVPixelBufferCreate returns a +1 reference we take over.
        let buffer = CFRetained::from_raw(NonNull::new_unchecked(out));
        const LOCK: CVPixelBufferLockFlags = CVPixelBufferLockFlags(0); // read-write
        CVPixelBufferLockBaseAddress(&buffer, LOCK);
        // The Y plane, then the interleaved UV plane; the scratch layout is contiguous NV12,
        // the buffer's planes may be padded, so copy row by row.
        let (y, uv) = bytes.split_at(WIDTH * HEIGHT);
        let y_row = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0) as *mut u8;
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0) as usize;
        let uv_row = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1) as *mut u8;
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1) as usize;
        if y_row.is_null() || uv_row.is_null() {
            CVPixelBufferUnlockBaseAddress(&buffer, LOCK);
            return None;
        }
        for (row, src) in y.as_chunks::<WIDTH>().0.iter().enumerate() {
            std::ptr::copy_nonoverlapping(src.as_ptr(), y_row.add(row * y_stride), WIDTH);
        }
        for (row, src) in uv.as_chunks::<WIDTH>().0.iter().enumerate() {
            std::ptr::copy_nonoverlapping(src.as_ptr(), uv_row.add(row * uv_stride), WIDTH);
        }
        CVPixelBufferUnlockBaseAddress(&buffer, LOCK);
        Some(buffer)
    }
}

/// The synthetic source's thread parks until `stop`. It has no failure plumbing (unlike the
/// Windows twin, whose Media Foundation failures are polled): the only failure here is the
/// allocator refusing a pixel buffer, where the stream simply goes quiet and the picture
/// reads as no signal.
pub struct SynthCapture {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl SynthCapture {
    /// Starts rendering the synthetic signal into `slot` at the reel's rate.
    pub fn start(slot: Arc<FrameSlot<PixelBuffer>>) -> Result<Self, OpenError> {
        let fps = fps();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("xreveal-synth".into())
            .spawn(move || {
                let mut frame = vec![0u8; synth_content::FRAME_BYTES];
                let t0 = CACurrentMediaTime();
                let mut n: u64 = 0;
                loop {
                    let target = t0 + (n as f64 + 1.0) / fps;
                    let rest = target - CACurrentMediaTime();
                    if rest > 0.002 {
                        std::thread::sleep(Duration::from_secs_f64(rest - 0.0015));
                    }
                    while CACurrentMediaTime() < target {
                        std::hint::spin_loop();
                    }
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    synth_content::render_content(n, fps, &mut frame);
                    let capture = CACurrentMediaTime();
                    if let Some(image) = make_pixel_buffer(&frame) {
                        let stamps = Stamps { capture, arrival: capture };
                        slot.put(PixelBuffer { image, stamps, fps });
                    } else {
                        break;
                    }
                    n += 1;
                }
            })
            .map_err(|e| OpenError::Failed(format!("could not start the synthetic source: {e}")))?;
        Ok(Self { stop, thread: Mutex::new(Some(thread)) })
    }

    pub fn description(&self) -> String {
        format!("Synthetic reel · 1280x720 @ {} · NV12 (developer signal)", fps().round() as i64)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut thread) = self.thread.lock()
            && let Some(thread) = thread.take()
        {
            let _ = thread.join();
        }
    }
}

impl Drop for SynthCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::make_pixel_buffer;
    use crate::video::synth_content::{self, HEIGHT, WIDTH};

    #[test]
    fn a_reel_frame_lands_in_a_wrappable_nv12_buffer() {
        let mut frame = vec![0u8; synth_content::FRAME_BYTES];
        synth_content::render_content(0, 30.0, &mut frame);
        let buffer = make_pixel_buffer(&frame).expect("buffer");
        unsafe {
            assert_eq!(objc2_core_video::CVPixelBufferGetWidth(&buffer), WIDTH);
            assert_eq!(objc2_core_video::CVPixelBufferGetHeight(&buffer), HEIGHT);
            // The base address is only valid locked, as in make_pixel_buffer itself.
            objc2_core_video::CVPixelBufferLockBaseAddress(&buffer, objc2_core_video::CVPixelBufferLockFlags(0));
            let base = objc2_core_video::CVPixelBufferGetBaseAddressOfPlane(&buffer, 0) as *const u8;
            assert_eq!(*base, 16);
            objc2_core_video::CVPixelBufferUnlockBaseAddress(&buffer, objc2_core_video::CVPixelBufferLockFlags(0));
        }
    }
}
