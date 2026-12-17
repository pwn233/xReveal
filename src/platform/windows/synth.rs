//! A developer-only synthetic Source (`XREVEAL_SYNTH=1`, not part of any release path):
//! renders a 1280×720 60 fps NV12 signal whose picture carries 30-in-60 cadence content —
//! panning gratings, a static HUD with live stepping elements, hard scene cuts, per-content-
//! frame flicker and flashes — straight into the video pipeline, so frame generation and the
//! meters can be measured on known ground truth with no capture card attached. The frame
//! shape matches the side-by-side harness's benchmark reel (fg-side-by-side/manifest.json).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFSample, MFCreateMemoryBuffer, MFCreateSample, MFSampleExtension_DeviceTimestamp,
};

use super::media::{host_seconds, Frame, PixelFormat, StreamFormat};
use crate::video::slot::FrameSlot;
use crate::video::timing::Stamps;

const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
/// The reel presents at a TRUE 30 fps (one slot per content frame), mirroring the harness's
/// reel-30.mp4: frame generation then has real work (fill 30 -> 60), and the 60 fps capture
/// can see the generated intermediates. A duplicated 60 fps feed would make the input claim
/// the target already and every interpolation an identity. `XREVEAL_SYNTH_FPS` overrides it
/// for measurement — 60 fps content is the prototype's binding go/no-go case (#302).
pub fn fps() -> f64 {
    std::env::var("XREVEAL_SYNTH_FPS").ok().and_then(|v| v.parse().ok()).filter(|f| *f > 0.0).unwrap_or(30.0)
}
/// NV12: the Y plane, then the interleaved UV plane at half resolution.
const Y_LEN: usize = WIDTH * HEIGHT;
const FRAME_BYTES: usize = Y_LEN + Y_LEN / 2;
/// The picture is 64 s of content, then it loops.
const LOOP_S: f64 = 64.0;

pub struct SynthCapture {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    failure: Arc<Mutex<Option<windows::core::Error>>>,
    format: StreamFormat,
}

impl SynthCapture {
    /// Starts rendering the synthetic signal into `slot` at the reel's rate.
    pub fn start(slot: Arc<FrameSlot<Frame>>) -> windows::core::Result<Self> {
        let fps = fps();
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let format = StreamFormat { pixel_format: PixelFormat::Nv12, width: WIDTH as u32, height: HEIGHT as u32, fps, decoded: false };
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
                    render_content(n, fps, &mut frame);
                    let capture = host_seconds();
                    match make_sample(&frame, capture) {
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
        Ok(Self { stop, thread: Mutex::new(Some(thread)), failure, format })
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
fn make_sample(bytes: &[u8], capture: f64) -> windows::core::Result<IMFSample> {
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
        let _ = sample.SetSampleDuration((1e7 / fps()) as i64);
        let _ = sample.DeleteItem(&MFSampleExtension_DeviceTimestamp);
        Ok(sample)
    }
}

/// Renders content frame `n` (one slot per content frame at `fps`) into `out` as NV12.
fn render_content(n: u64, fps: f64, out: &mut [u8]) {
    let (y, uv) = out.split_at_mut(Y_LEN);
    let t = (n as f64 / fps) % LOOP_S; // content time, seconds
    let content_frame = n as i64;

    // The picture is quantised to content frames; with generation on, the frame generator
    // fills the gap between consecutive content frames with interpolation intermediates.
    match t {
        // 0-4 s: warm-up, a static vertical gradient.
        t if t < 4.0 => {
            for (row, row_bytes) in y.chunks_exact_mut(WIDTH).enumerate() {
                row_bytes.fill((16 + (row * 219 / HEIGHT) as i32) as u8);
            }
            uv.fill(128);
        }
        // 4-19 s: the ping-pong grating pan (200/900/1500 px per content second).
        t if t < 19.0 => {
            let s = t - 4.0;
            grating_pan(y, uv, 200.0 * s + 700.0 * (s - 5.0).max(0.0) + 300.0 * (s - 10.0).max(0.0));
        }
        // 19-29 s: slow pan under the HUD, with live stepping elements.
        t if t < 29.0 => {
            grating_pan(y, uv, 120.0 * (t - 19.0));
            draw_rect(y, 36, 36, 366, 84, 235);
            draw_rect(y, 1100, 40, 1240, 76, 235);
            draw_rect(y, 34, 682, 394, 708, 235);
            draw_rect(y, 44, 44, 356, 76, 235);
            let dot = 1108 + 13 * content_frame.rem_euclid(10);
            draw_rect(y, dot as u32, 58, (dot + 9) as u32, 68, 235);
            let bar = (12 * content_frame.rem_euclid(30)).min(348);
            draw_rect(y, 38, 686, (38 + bar) as u32, 704, 232);
        }
        // 29-34 s: five 1 s scenes, hard cuts between them.
        t if t < 34.0 => {
            let scene = (t - 29.0) as usize % 5;
            let (v, c) = match scene {
                0 => (64u8, 110u8),
                1 => (30, 128),
                2 => (16, 128),
                3 => (110, 120),
                _ => (45, 105),
            };
            y.fill(v);
            uv.fill(c);
            if scene == 0 {
                draw_rect(y, 600, 320, 680, 400, 235);
            }
        }
        // 34-49 s: vertical scroll + per-content-frame flicker.
        t if t < 49.0 => {
            grating_scroll(y, uv, 240.0 * (t - 34.0));
            let flick = if content_frame.rem_euclid(2) == 0 { 3 } else { -3 };
            shift_luma(y, flick);
        }
        // 49-64 s: reverse pan, flashes every 2 s, solid frames at 57/60/63.
        _ => {
            grating_pan_reverse(y, uv, 300.0 * (t - 49.0));
            if (t.floor() as i64).rem_euclid(2) == 0 {
                shift_luma(y, 30);
            }
            if (57.0..58.0).contains(&t) {
                y.fill(42);
                uv.fill(128);
            } else if (60.0..61.0).contains(&t) {
                y.fill(95);
                uv.fill(128);
            } else if (63.0..64.0).contains(&t) {
                y.fill(80);
                uv.fill(128);
            }
        }
    }
}

/// The mixed-frequency grating, offset `d` px through a 3840 px ping-pong strip. Luma only;
/// chroma stays neutral.
fn grating_pan(y: &mut [u8], uv: &mut [u8], d: f64) {
    let off = triangle(d, 3840.0) as f32;
    // Per-x: the x-only terms (fine 7 px grating only in every third 640 px zone).
    let mut cx = [0f32; WIDTH];
    for (i, c) in cx.iter_mut().enumerate() {
        let x = i as f32 + off;
        *c = 46.0 * (std::f32::consts::TAU * x / 16.0).sin()
            + 34.0 * (std::f32::consts::TAU * x / 97.0).sin()
            + (((x as i64 / 640).rem_euclid(3) == 0) as i32 as f32) * 18.0 * (std::f32::consts::TAU * x / 7.0).sin();
    }
    for (row, row_bytes) in y.chunks_exact_mut(WIDTH).enumerate() {
        let s = (std::f32::consts::TAU * row as f32 / 131.0).sin() * 0.25 + 0.75; // y shading
        for (col, b) in row_bytes.iter_mut().enumerate() {
            *b = clamp_luma(112.0 + cx[col] * s);
        }
    }
    uv.fill(128);
}

/// The tall strip scrolled vertically: vertical gratings plus a 2 px checkerboard patch.
fn grating_scroll(y: &mut [u8], uv: &mut [u8], d: f64) {
    let off = triangle(d, 1440.0);
    for (row, row_bytes) in y.chunks_exact_mut(WIDTH).enumerate() {
        let sy = row as f64 + off;
        let base = 118.0 + 40.0 * (std::f64::consts::TAU * sy / 23.0).sin();
        let fine = 26.0 * (std::f64::consts::TAU * sy / 61.0).sin();
        for (col, b) in row_bytes.iter_mut().enumerate() {
            let x = col as f64;
            let mut v = base + fine * (std::f64::consts::TAU * x / 89.0).sin();
            if (80.0..400.0).contains(&x) && (80.0..400.0).contains(&(sy % 2160.0)) {
                v = if ((x as i64 / 4 + sy as i64 / 4).rem_euclid(2)) == 0 { 200.0 } else { 40.0 };
            }
            *b = clamp_luma(v as f32);
        }
    }
    uv.fill(128);
}

/// The grating panning the other way (the strip runs right to left).
fn grating_pan_reverse(y: &mut [u8], uv: &mut [u8], d: f64) {
    let off = 3840.0 - triangle(d, 3840.0);
    let mut cx = [0f32; WIDTH];
    for (i, c) in cx.iter_mut().enumerate() {
        let x = i as f32 + off as f32;
        *c = 46.0 * (std::f32::consts::TAU * x / 16.0).sin()
            + (((x as i64 / 640).rem_euclid(3) == 0) as i32 as f32) * 18.0 * (std::f32::consts::TAU * x / 7.0).sin();
    }
    for (row, row_bytes) in y.chunks_exact_mut(WIDTH).enumerate() {
        let s = (std::f32::consts::TAU * row as f32 / 131.0).sin() * 0.25 + 0.75;
        for (col, b) in row_bytes.iter_mut().enumerate() {
            *b = clamp_luma(112.0 + cx[col] * s);
        }
    }
    uv.fill(128);
}

/// Triangle wave in [0, p): the smooth ping-pong of distance `d`.
fn triangle(d: f64, p: f64) -> f64 {
    let m = d % (2.0 * p);
    if m <= p {
        m
    } else {
        2.0 * p - m
    }
}

fn clamp_luma(v: f32) -> u8 {
    v.round().clamp(16.0, 235.0) as u8
}

/// Fills an inclusive-exclusive rectangle on the Y plane (chroma stays neutral: white).
fn draw_rect(y: &mut [u8], x1: u32, y1: u32, x2: u32, y2: u32, v: u8) {
    for row in y1..y2.min(HEIGHT as u32) {
        let base = row as usize * WIDTH;
        for col in x1..x2.min(WIDTH as u32) {
            y[base + col as usize] = v;
        }
    }
}

/// Shifts every luma value by `d`, clamped to limited range.
fn shift_luma(y: &mut [u8], d: i32) {
    for b in y.iter_mut() {
        *b = ((*b as i32) + d).clamp(16, 235) as u8;
    }
}
