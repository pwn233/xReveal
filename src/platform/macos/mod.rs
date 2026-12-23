//! macOS: AVFoundation capture → video thread → Metal layer under GPUI's view
//! (docs/spec/v1.md §3.1, §3.3, §3.4; ADR 0001).

pub mod access;
pub mod awake;
pub mod crash;
mod capture;
pub mod http;
pub mod icon;
pub mod install;
mod render;
pub mod screens;
pub mod sound_devices;
mod surface;

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::source::{self, LaunchPick, SourceIdentity, SourceInfo, VideoFormat};
use crate::video::picture::PictureSettings;
use crate::video::signal::{Observed, OpenError};
use crate::video::slot::FrameSlot;
use crate::video::timing::{DelaySettings, Summary};
use crate::video::{VideoShared, lock};
use capture::{Capture as DeviceCapture, PixelBuffer};

mod metalfx;
mod synth;

/// The developer synthetic source (`XREVEAL_SYNTH=1`): known ground-truth frames, no device.
fn synth_enabled() -> bool {
    std::env::var("XREVEAL_SYNTH").is_ok_and(|v| v == "1")
}

fn synth_sources() -> Vec<SourceInfo> {
    vec![SourceInfo {
        identity: SourceIdentity { os_id: "synth://reel".into(), serial: None, model: None, name: "Synthetic reel".into() },
        external: true,
        formats: vec![source::NativeFormat { width: 1280, height: 720, fps: synth::fps(), pixel: source::PixelKind::Nv12 }],
    }]
}

/// Every capture device, plus the synthetic reel when `XREVEAL_SYNTH=1`.
fn sources_with_synth() -> Vec<SourceInfo> {
    let mut sources = capture::list_sources();
    if synth_enabled() {
        sources.extend(synth_sources());
    }
    sources
}

/// The active capture: a capture device, or the developer synthetic source.
enum Capture {
    Device(DeviceCapture),
    Synth(synth::SynthCapture),
}

impl Capture {
    fn stop(&self) {
        match self {
            Self::Device(capture) => capture.stop(),
            Self::Synth(capture) => capture.stop(),
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Device(capture) => capture.description.clone(),
            Self::Synth(capture) => capture.description(),
        }
    }

    /// The (width, height, fps) the source runs at. The reel runs exactly what it says.
    fn running_format(&self) -> (u32, u32, f64) {
        match self {
            Self::Device(capture) => capture.running_format(),
            Self::Synth(_) => (1280, 720, synth::fps()),
        }
    }
}

/// Starts `os_id`: a capture device, or the synthetic reel when its `os_id` is asked for.
fn start_capture(slot: Arc<FrameSlot<PixelBuffer>>, os_id: &str, native: source::NativeFormat) -> Result<Capture, OpenError> {
    if os_id == "synth://reel" {
        return synth::SynthCapture::start(slot).map(Capture::Synth);
    }
    capture::Capture::start(slot, os_id, native).map(Capture::Device)
}

/// The live picture: the video surface and thread live as long as this does; the capture can be
/// switched to another Source or Video format without recreating them.
pub struct VideoPipeline {
    capture: Option<Capture>,
    status: String,
    sources: Vec<SourceInfo>,
    /// The Source and Video format on screen.
    current: Option<(SourceIdentity, VideoFormat)>,
    /// The Source and Video format xReveal is trying to show, even while it can't (busy, unplugged).
    wanted: Option<(SourceIdentity, VideoFormat)>,
    open_error: Option<OpenError>,
    /// When the current capture started.
    started: Option<Instant>,
    slot: Arc<FrameSlot<PixelBuffer>>,
    shared: Arc<VideoShared>,
    video_thread: Option<JoinHandle<()>>,
    /// The video layer, to keep its pixel density in step with the window's screen.
    layer: objc2::rc::Retained<objc2_quartz_core::CAMetalLayer>,
    /// GPUI's view, to ask AppKit about the window's screen and whether it's minimised (#265).
    view: objc2::rc::Retained<objc2_app_kit::NSView>,
    /// Whether this machine's GPU runs the MetalFX engine (ADR 0004's device query).
    metalfx_device: bool,
    /// What remembered probe answers must have been measured on (#308).
    probe_machine: String,
}

impl VideoPipeline {
    /// Puts a video surface under GPUI's content in `window` and starts showing a Source: the
    /// first card at its default Video format. Must be called on the main thread.
    pub fn start(window: &gpui_kit::Window, remembered: Option<(&SourceIdentity, Option<VideoFormat>)>, show: bool) -> Result<Self, String> {
        let handle = HasWindowHandle::window_handle(window).map_err(|e| format!("no native window: {e}"))?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return Err("expected an AppKit window".into());
        };
        let target = surface::attach_below(appkit.ns_view)?;
        let layer = target.layer.clone();
        // SAFETY: GPUI's raw window handle on macOS is a valid NSView for the window's lifetime;
        // retaining it keeps it so.
        let view = unsafe { objc2::rc::Retained::retain(appkit.ns_view.as_ptr().cast::<objc2_app_kit::NSView>()) }.ok_or("GPUI has no view")?;

        let slot = Arc::new(FrameSlot::new());
        let shared = Arc::new(VideoShared::default());
        // The MetalFX engine's device query (ADR 0004), answered once: the same GPU the video
        // thread renders with.
        let metalfx_device = metalfx::device_ok(&target.device);
        crate::log::info("video", &format!("MetalFX device query: {metalfx_device}"));
        let probe_machine = render::probe_machine(&target.device);
        let video_thread = {
            let (slot, shared) = (slot.clone(), shared.clone());
            std::thread::Builder::new()
                .name("xreveal-video".into())
                .spawn(move || render::run(target, &slot, shared))
                .map_err(|e| format!("could not start the video thread: {e}"))?
        };
        let mut pipeline = Self {
            capture: None,
            current: None,
            wanted: None,
            open_error: None,
            started: None,
            status: "No input found.".into(),
            sources: sources_with_synth(),
            slot,
            shared,
            video_thread: Some(video_thread),
            layer,
            view,
            metalfx_device,
            probe_machine,
        };
        if show {
            pipeline.show_launch(remembered);
        }
        Ok(pipeline)
    }

    /// Shows the remembered Source, as at launch (docs/spec/v1.md §2.1). With nothing remembered,
    /// the first card; when the remembered one isn't plugged in, nothing (the No-input screen waits).
    pub fn show_launch(&mut self, remembered: Option<(&SourceIdentity, Option<VideoFormat>)>) {
        match source::launch_pick(&self.sources, remembered) {
            LaunchPick::Show(index, choice) => {
                let os_id = self.sources[index].identity.os_id.clone();
                if let Err(error) = self.switch_to(&os_id, choice) {
                    self.status = error;
                }
            }
            LaunchPick::NotConnected(name) => self.status = format!("{name} isn't connected."),
            LaunchPick::Nothing => {}
        }
    }

    /// The Source and Video format on screen, if any.
    pub fn current(&self) -> Option<&(SourceIdentity, VideoFormat)> {
        self.current.as_ref()
    }

    /// Every capture device and its formats, as listed at start or the last [`refresh_sources`].
    pub fn sources(&self) -> &[SourceInfo] {
        &self.sources
    }

    /// Lists the capture devices again (e.g. after a card is plugged in).
    pub fn refresh_sources(&mut self) {
        self.sources = sources_with_synth();
    }

    /// Shows Source `os_id` at `choice`, replacing the current capture. The video surface stays;
    /// the picture restarts briefly (docs/spec/v1.md §2.3).
    pub fn switch_to(&mut self, os_id: &str, choice: VideoFormat) -> Result<(), String> {
        let (identity, formats) = {
            let info = self.sources.iter().find(|s| s.identity.os_id == os_id).ok_or("That input isn't connected.")?;
            (info.identity.clone(), info.formats.clone())
        };
        let native = source::best_native(&formats, choice).ok_or_else(|| format!("{} doesn't offer {choice}.", identity.name));
        self.wanted = Some((identity.clone(), choice));
        self.release();
        let capture = start_capture(self.slot.clone(), os_id, native?)
            .inspect_err(|e| self.open_error = Some(e.clone()))
            .map_err(|e| e.message().to_owned())?;
        self.open_error = None;
        self.current = Some((identity, choice));
        self.started = Some(Instant::now());
        lock(&self.shared.flat).reset();
        self.status = capture.description();
        self.capture = Some(capture);
        Ok(())
    }

    /// Stops showing anything and forgets the wanted Source ("None" in Source › Input).
    pub fn forget(&mut self) {
        self.release();
        self.wanted = None;
        self.open_error = None;
    }

    /// Why the wanted Source didn't open, if it didn't.
    pub fn open_error(&self) -> Option<&OpenError> {
        self.open_error.as_ref()
    }

    /// Stops the capture (the card is gone); the Source stays wanted.
    pub fn release(&mut self) {
        if let Some(old) = self.capture.take() {
            old.stop();
        }
        self.current = None;
        self.started = None;
    }

    /// Opens the wanted Source again (it came back, or is no longer busy).
    pub fn retry(&mut self) -> Result<(), String> {
        let (identity, choice) = self.wanted.clone().ok_or("Nothing to show.")?;
        self.refresh_sources();
        self.switch_to(&identity.os_id, choice)
    }

    /// A reopen finished since the last check: never here, as [`retry`](Self::retry) opens at once.
    pub fn poll_reopen(&mut self) -> bool {
        false
    }

    /// The Source xReveal is trying to show, even while it can't.
    pub fn wanted(&self) -> Option<&(SourceIdentity, VideoFormat)> {
        self.wanted.as_ref()
    }

    /// What can be known for certain about the wanted Source (docs/spec/v1.md §2.8).
    pub fn observe(&self) -> Option<Observed> {
        let (identity, _) = self.wanted.as_ref()?;
        let started = self.started;
        Some(Observed {
            // The synthetic reel is always "connected": it isn't an AVCaptureDevice, so the
            // device lookup can't see it (XREVEAL_SYNTH=1, developer-only).
            connected: (synth_enabled() && identity.os_id == "synth://reel") || capture::is_connected(&identity.os_id),
            busy: matches!(self.open_error, Some(OpenError::Busy(_))),
            since_start: started.map_or_else(Default::default, |t| t.elapsed()),
            since_frame: self.slot.last_put().filter(|t| started.is_some_and(|s| *t >= s)).map(|t| t.elapsed()),
        })
    }

    /// The Video format the card is running at, when another app changed it from xReveal's choice.
    pub fn taken_over(&self) -> Option<VideoFormat> {
        let (_, choice) = self.current.as_ref()?;
        let (width, height, fps) = self.capture.as_ref()?.running_format();
        let running = VideoFormat { width, height, fps };
        ((width, height) != (choice.width, choice.height) || (fps - choice.fps).abs() > 0.5).then_some(running)
    }

    /// macOS offers no driver settings windows for capture devices.
    pub fn has_device_settings(&self) -> bool {
        false
    }

    pub fn open_device_settings(&mut self, _window: &gpui_kit::Window) {}

    /// The stream is closed while the device's settings window is open.
    pub fn settings_paused(&self) -> bool {
        false
    }

    pub fn poll_device_settings(&mut self) -> bool {
        false
    }

    /// The window's pixel density changed (it moved between a Retina and a 1× screen): the video
    /// thread sizes its drawable from the layer's scale, so keep that in step (#82).
    pub fn set_scale(&self, scale: f32) {
        if (self.layer.contentsScale() - scale as f64).abs() > f64::EPSILON {
            self.layer.setContentsScale(scale as f64);
        }
    }

    /// Hands Frame generation's setting to the video thread (#265). Display links need macOS 14:
    /// before it, it stays Off (and its row is hidden). The Quality applies live (#303).
    pub fn set_frame_generation(&self, on: bool, target: Option<u32>, quality: crate::setup::Quality) {
        let on = on && frame_generation_supported();
        let mut shared = lock(&self.shared.framegen);
        shared.on = on;
        shared.target = target.map(f64::from);
        shared.quality = quality;
    }

    /// Whether this machine can hold Fine motion (§4's probe): `None` until the probe ran or its
    /// remembered answer was put in place, `Some(false)` when it hides Fine.
    pub fn fine_motion(&self) -> Option<bool> {
        lock(&self.shared.framegen).fine_ok
    }

    /// Puts the probes' remembered answers in place when they were measured on this same machine
    /// (#308). Call it before Frame generation is first applied: the video thread probes only
    /// once it's On, so the probes then don't run and the picture that has just started doesn't
    /// hold while they would.
    pub fn remember_probes(&self, remembered: &crate::setup::FrameGenProbes) {
        let used = render::seed_probes(&mut lock(&self.shared.framegen), remembered, &self.probe_machine);
        let ms = |v: Option<f64>, budget: f64| v.map_or("not measured yet".to_owned(), |ms| format!("{ms:.2} ms a pair (budget {budget})"));
        if used {
            let (fine, metalfx) = (ms(remembered.fine_ms, render::FINE_BUDGET_MS), ms(remembered.metalfx_ms, metalfx::METALFX_BUDGET_MS));
            crate::log::info("framegen", format!("the probes' answers are remembered from an earlier launch: Fine motion {fine}, MetalFX {metalfx}"));
        } else if !remembered.is_empty() {
            crate::log::info("framegen", format!("the remembered probe answers were measured on {:?}, not this machine; the probes run again", remembered.machine));
        }
    }

    /// The probes' answers to remember for the next launch (#308), once either has one.
    pub fn probes(&self) -> Option<crate::setup::FrameGenProbes> {
        let fg = lock(&self.shared.framegen);
        let probes = crate::setup::FrameGenProbes { machine: self.probe_machine.clone(), fine_ms: fg.fine_ms, metalfx_ms: fg.metalfx_ms };
        (!probes.is_empty()).then_some(probes)
    }

    /// Whether this machine can run the MetalFX engine (ADR 0004): the framework's own device
    /// query, answered once at construction. The §4 budget probe runs at Frame generation's
    /// start and lands in [`Self::metalfx_ok`].
    pub fn metalfx_device_ok(&self) -> bool {
        self.metalfx_device
    }

    /// Hands the effective engine to the video thread (ADR 0004): it runs it, and writes back
    /// what actually runs (a failed start falls back to xReveal's with a plain line).
    pub fn set_frame_generation_engine(&self, engine: crate::setup::Engine) {
        lock(&self.shared.framegen).engine = engine;
    }

    /// Which engine actually runs (the video thread writes back a fallback).
    pub fn frame_generation_engine(&self) -> crate::setup::Engine {
        lock(&self.shared.framegen).engine
    }

    /// The Quality the video thread runs (its Fine-motion fallback lives here too).
    pub fn frame_generation_quality(&self) -> crate::setup::Quality {
        lock(&self.shared.framegen).quality
    }

    /// Whether the machine can hold the MetalFX engine (§4's probe): `None` until the video
    /// thread probed it, `Some(false)` when it can't — the Engine row hides MetalFX and the
    /// session runs xReveal's.
    pub fn metalfx_ok(&self) -> Option<bool> {
        lock(&self.shared.framegen).metalfx_ok
    }

    /// The refresh rate Frame generation last saw, once it has run.
    pub fn frame_generation_refresh(&self) -> Option<f64> {
        Some(lock(&self.shared.framegen).refresh_hz).filter(|hz| *hz > 0.0)
    }

    /// What Frame generation is doing (Off while it's off).
    pub fn frame_generation(&self) -> crate::video::framegen::State {
        let shared = *lock(&self.shared.framegen);
        if shared.on { shared.state } else { crate::video::framegen::State::Off }
    }

    /// Tells the video thread the window's screen's highest refresh, and whether it's minimised or in
    /// Fullscreen:
    /// AppKit is asked on the main thread only (#265).
    pub fn follow_screen(&self) {
        let window = self.view.window();
        let minimised = window.as_ref().is_some_and(|w| w.isMiniaturized());
        let fullscreen = window.as_ref().is_some_and(|w| w.styleMask().contains(objc2_app_kit::NSWindowStyleMask::FullScreen));
        let screen_hz = window.and_then(|w| w.screen()).map_or(0.0, |s| s.maximumFramesPerSecond() as f64);
        let mut shared = lock(&self.shared.framegen);
        shared.minimised = minimised;
        shared.fullscreen = fullscreen;
        if screen_hz > 0.0 {
            shared.screen_hz = screen_hz;
        }
    }

    /// The video surface is under GPUI's view here, so GPUI's screens already cover it.
    pub fn set_surface_visible(&self, _visible: bool) {}

    /// Changes how the picture is drawn; applies from the next frame.
    pub fn set_picture(&self, settings: PictureSettings) {
        *lock(&self.shared.picture) = settings;
    }

    /// Changes Buffering / the negative A/V sync offset; applies from the next frame.
    pub fn set_delay(&self, delay: DelaySettings) {
        *lock(&self.shared.delay) = delay;
    }

    /// Timing for the Stats overlay.
    pub fn stats(&self) -> Summary {
        lock(&self.shared.stats).summary(self.slot.replaced_total())
    }

    /// The video pass's GPU busy share over the last 5 s, in percent (#218). `None` until 5 s of
    /// frames have been drawn, and on Windows, where the OS's own counters already match (#194).
    pub fn gpu_pct(&self) -> Option<f64> {
        lock(&self.shared.gpu).share(std::time::Instant::now())
    }

    /// How long the picture has been one flat colour (#108).
    pub fn flat_for(&self) -> std::time::Duration {
        lock(&self.shared.flat).flat_for(std::time::Instant::now())
    }

    /// What is being shown, e.g. `USB2 Video · 1280x720 @ 60 · 420v`, or why nothing is.
    pub fn description(&self) -> &str {
        &self.status
    }
}

impl VideoPipeline {
    /// Every capture device and its formats (for `--report`).
    pub fn list_sources() -> Vec<SourceInfo> {
        capture::list_sources()
    }

    /// Captures from `os_id` at `native` for `seconds` without drawing anything, for `--report`:
    /// what the capture says it delivers, and the gaps between frames as they arrive, in ms.
    pub fn measure(os_id: &str, native: source::NativeFormat, seconds: f64) -> Result<(String, Vec<f64>), String> {
        use crate::video::slot::Taken;
        use std::time::Duration;
        let slot = Arc::new(FrameSlot::<PixelBuffer>::new());
        let capture = start_capture(slot.clone(), os_id, native).map_err(|e| e.message().to_owned())?;
        let started = Instant::now();
        let mut last = None::<Instant>;
        let mut gaps = Vec::new();
        while started.elapsed().as_secs_f64() < seconds {
            if let Taken::Frame(_) = slot.take_timeout(Duration::from_millis(250)) {
                let now = Instant::now();
                if let Some(previous) = last {
                    gaps.push(now.duration_since(previous).as_secs_f64() * 1000.0);
                }
                last = Some(now);
            }
        }
        capture.stop();
        Ok((capture.description(), gaps))
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        if let Some(capture) = &self.capture {
            capture.stop();
        }
        self.slot.close();
        if let Some(thread) = self.video_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Frame generation needs macOS 14, for its display link (#265).
pub fn frame_generation_supported() -> bool {
    render::generate::supported()
}
