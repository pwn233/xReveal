//! A developer-only synthetic Source (`XREVEAL_SYNTH=1`, not part of any release path):
//! renders the shared reel (`video::synth_content` — the same renderer both OSes run) as a
//! 1280×720 NV12 signal straight into the video pipeline, so frame generation and the meters
//! can be measured on known ground truth with no capture card attached. This side is the
//! Media Foundation plumbing; the picture is `video::synth_content`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFSample, MFCreateMemoryBuffer, MFCreateSample, MFSampleExtension_DeviceTimestamp,
};

use super::media::{host_seconds, Frame, PixelFormat, StreamFormat};
use crate::video::slot::FrameSlot;
use crate::video::synth_content::{self, FRAME_BYTES};
use crate::video::timing::Stamps;

pub use crate::video::synth_content::fps;

pub struct SynthCapture {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    failure: Arc<Mutex<Option<windows::core::Error>>>,
}

impl SynthCapture {
    /// Starts rendering the synthetic signal into `slot` at the reel's rate.
    pub fn start(slot: Arc<FrameSlot<Frame>>) -> windows::core::Result<Self> {
        let fps = fps();
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let format = StreamFormat { pixel_format: PixelFormat::Nv12, width: synth_content::WIDTH as u32, height: synth_content::HEIGHT as u32, fps, decoded: false };
        let thread_stop = stop.clone();
        let thread_failure = failure.clone();
        let thread = std::thread::Builder::new()
            .name("xreveal-synth".into())
            .spawn(move || {
                let mut frame = vec![0u8; FRAME_BYTES];
                let t0 = host_seconds();
                let mut n: u64 = 0;
                loop {
                    let target = t0 + (n as f64 + 1.0) / fps;
                    let rest = target - host_seconds();
                    if rest > 0.002 {
                        std::thread::sleep(Duration::from_secs_f64(rest - 0.0015));
                    }
                    while host_seconds() < target {
                        std::hint::spin_loop();
                    }
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    synth_content::render_content(n, fps, &mut frame);
                    let capture = host_seconds();
                    match make_sample(&frame, capture, fps) {
                        Ok(sample) => {
                            let stamps = Stamps { capture, arrival: capture };
                            slot.put(Frame { sample, format, stamps });
                        }
                        Err(e) => {
                            *thread_failure.lock().unwrap() = Some(e);
                            break;
                        }
                    }
                    n += 1;
                }
            })
            .map_err(|e| windows::core::Error::new(windows::core::HRESULT(-2147024894), format!("could not start the synthetic source: {e}")))?;
        Ok(Self { stop, thread: Mutex::new(Some(thread)), failure })
    }

    pub fn begin(&self) -> windows::core::Result<()> {
        Ok(())
    }

    pub fn description(&self) -> String {
        format!("Synthetic reel · 1280x720 @ {} · NV12 (developer signal)", fps().round() as i64)
    }

    pub fn failure(&self) -> Option<windows::core::HRESULT> {
        self.failure.lock().ok()?.clone().map(Into::into)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut thread) = self.thread.lock() {
            if let Some(thread) = thread.take() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for SynthCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Builds one NV12 MF sample holding `bytes`.
fn make_sample(bytes: &[u8], capture: f64, fps: f64) -> windows::core::Result<IMFSample> {
    unsafe {
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        {
            let mut dst = std::ptr::null_mut::<u8>();
            let mut length = 0u32;
            buffer.Lock(&mut dst, Some(&mut length), None)?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            buffer.SetCurrentLength(bytes.len() as u32)?;
            buffer.Unlock()?;
        }
        let sample: IMFSample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        let _ = sample.SetSampleTime((capture * 1e7) as i64);
        let _ = sample.SetSampleDuration((1e7 / fps) as i64);
        let _ = sample.DeleteItem(&MFSampleExtension_DeviceTimestamp);
        Ok(sample)
    }
}
