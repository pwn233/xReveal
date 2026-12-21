//! Windows: Media Foundation capture → video thread → Direct3D 11 swap chain in a child window over
//! GPUI's window (docs/spec/v1.md §3.1, §3.3, §3.4; ADR 0001, ADR 0002).

pub mod access;
pub mod awake;
pub mod crash;
pub mod container;
mod device_settings;
pub mod http;
pub mod icon;
pub mod install;
pub mod fsr;
pub mod media;
mod render;
pub mod screens;
mod surface;
mod synth;

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;

use crate::source::{self, LaunchPick, SourceIdentity, SourceInfo, VideoFormat};
use crate::video::picture::PictureSettings;
use crate::video::signal::{Observed, OpenError};
use crate::video::slot::FrameSlot;
use crate::video::timing::{DelaySettings, Summary};
use crate::video::{VideoShared, lock};
use media::{DeviceCapture, Frame};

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

/// The active capture: a Media Foundation device, or the developer synthetic source.
enum Capture {
    Device(DeviceCapture),
    Synth(synth::SynthCapture),
}

impl Capture {
    fn begin(&self) -> windows::core::Result<()> {
        match self {
            Self::Device(c) => c.begin(),
            Self::Synth(c) => c.begin(),
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Device(c) => c.description(),
            Self::Synth(c) => c.description(),
        }
    }

    fn failure(&self) -> Option<windows::core::HRESULT> {
        match self {
            Self::Device(c) => c.failure(),
            Self::Synth(c) => c.failure(),
        }
    }

    fn stop(&self) {
        match self {
            Self::Device(c) => c.stop(),
            Self::Synth(c) => c.stop(),
        }
    }

    /// Whether the source is still connected (the synthetic source always is).
    fn connected(&self, os_id: &str) -> bool {
        match self {
            Self::Device(_) => media::is_connected(os_id),
            Self::Synth(_) => true,
        }
    }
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
    /// The video surface's child window, hidden while a screen without a picture shows.
    child: HWND,
    /// The device offers its own settings window; and that window's state while open.
    has_device_settings: bool,
    device_settings: Option<Arc<AtomicU8>>,
    settings_owner: Option<isize>,
    /// The stream was closed so the settings window could open (it reopens when that closes).
    paused_for_settings: bool,
    /// A reopen of the wanted Source running off the UI thread (#238); dropping it cancels it.
    reopening: Option<mpsc::Receiver<Reopened>>,
    slot: Arc<FrameSlot<Frame>>,
    shared: Arc<VideoShared>,
    video_thread: Option<JoinHandle<()>>,
}

impl VideoPipeline {
    /// Puts a video surface over GPUI's content in `window` and starts showing a Source: the
    /// first device at its default Video format. The surface comes up even without a card (it
    /// shows black). Main thread only.
    pub fn start(window: &gpui_kit::Window, remembered: Option<(&SourceIdentity, Option<VideoFormat>)>, show: bool) -> Result<Self, String> {
        let handle = HasWindowHandle::window_handle(window).map_err(|e| format!("no native window: {e}"))?;
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return Err("expected a Win32 window".into());
        };
        let parent = HWND(win32.hwnd.get() as *mut _);
        let surface = surface::attach_over(parent).map_err(|e| format!("video surface: {e}"))?;
        let child = surface.child;

        let slot = Arc::new(FrameSlot::new());
        let shared = Arc::new(VideoShared::default());
        let video_thread = {
            let (slot, shared) = (slot.clone(), shared.clone());
            std::thread::Builder::new()
                .name("xreveal-video".into())
                .spawn(move || render::run(surface, &slot, shared))
                .map_err(|e| format!("could not start the video thread: {e}"))?
        };

        let started = media::startup();
        let mut pipeline = Self {
            capture: None,
            current: None,
            wanted: None,
            open_error: None,
            started: None,
            child,
            has_device_settings: false,
            device_settings: None,
            settings_owner: None,
            paused_for_settings: false,
            reopening: None,
            status: "No input found.".into(),
            sources: if synth_enabled() { synth_sources() } else if started.is_ok() { media::list_sources() } else { Vec::new() },
            slot,
            shared,
            video_thread: Some(video_thread),
        };
        if let Err(error) = started {
            pipeline.status = format!("Media Foundation didn't start: {error}");
        } else if show {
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

    /// Lists the capture devices again (e.g. after a card is plugged in). Not while a reopen runs:
    /// listing opens each device, which would block here as long as the reopen does (#238), and
    /// the reopen brings a fresh list.
    pub fn refresh_sources(&mut self) {
        if self.reopening.is_none() && !synth_enabled() {
            self.sources = media::list_sources();
        }
    }

    /// Shows Source `os_id` at `choice`, replacing the current capture. The video surface stays;
    /// the picture restarts briefly (docs/spec/v1.md §2.3).
    pub fn switch_to(&mut self, os_id: &str, choice: VideoFormat) -> Result<(), String> {
        let info = self.sources.iter().find(|s| s.identity.os_id == os_id).ok_or("That input isn't connected.")?;
        self.wanted = Some((info.identity.clone(), choice));
        self.release();
        let opened = open_capture(&self.sources, os_id, choice, self.slot.clone());
        self.install(opened)
    }

    /// Puts a capture opened for the wanted Source on screen, or keeps why it didn't open.
    fn install(&mut self, opened: Result<Opened, Failed>) -> Result<(), String> {
        let Some((identity, choice)) = self.wanted.clone() else { return Err("Nothing to show.".into()) };
        let opened = opened.and_then(|opened| match opened.capture.begin() {
            Ok(()) => Ok(opened),
            Err(e) => Err(Failed { has_device_settings: Some(opened.has_device_settings), ..Failed::from_open(&identity.name, &e) }),
        });
        let opened = match opened {
            Ok(opened) => opened,
            Err(failed) => {
                if let Some(settings) = failed.has_device_settings {
                    self.has_device_settings = settings;
                }
                if failed.error.is_some() {
                    self.open_error = failed.error;
                }
                return Err(failed.message);
            }
        };
        self.has_device_settings = opened.has_device_settings;
        self.open_error = None;
        self.current = Some((identity, choice));
        self.started = Some(Instant::now());
        lock(&self.shared.flat).reset();
        self.status = opened.capture.description();
        self.capture = Some(opened.capture);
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

    /// Stops the capture (the card is gone), and any reopen still running; the Source stays wanted.
    pub fn release(&mut self) {
        self.reopening = None;
        if let Some(old) = self.capture.take() {
            old.stop();
        }
        self.current = None;
        self.started = None;
    }

    /// Opens the wanted Source again (it came back, or is no longer busy), on a thread of its own:
    /// Windows' first open of a card after it's plugged back in blocks for about 5 s, and the
    /// window must keep working meanwhile (#238). Always `Err` here, as nothing has opened yet:
    /// [`poll_reopen`](Self::poll_reopen) says when it has. A retry while one runs does nothing.
    pub fn retry(&mut self) -> Result<(), String> {
        let (identity, choice) = self.wanted.clone().ok_or("Nothing to show.")?;
        if self.reopening.is_some() {
            return Err(format!("Opening {}…", identity.name));
        }
        // A capture another app took stays Source busy until the reopen says otherwise, rather
        // than showing another screen while it runs.
        if let Some(code) = self.capture.as_ref().and_then(|c| c.failure()).filter(|code| media::is_busy(*code)) {
            self.open_error = Failed::from_open(&identity.name, &code.into()).error;
        }
        self.release();
        let (tx, rx) = mpsc::channel();
        let slot = self.slot.clone();
        let os_id = identity.os_id.clone();
        std::thread::Builder::new()
            .name("xreveal-reopen".into())
            .spawn(move || {
                let _ = media::startup();
                // Listing reads each device's formats: that's the first, slow open.
                let sources = if synth_enabled() { synth_sources() } else { media::list_sources() };
                let opened = open_capture(&sources, &os_id, choice, slot);
                // Nobody waiting any more (released, switched, quit): the capture closes unstarted.
                let _ = tx.send(Reopened { sources, opened });
            })
            .map_err(|e| format!("could not start the reopen: {e}"))?;
        self.reopening = Some(rx);
        Err(format!("Opening {}…", identity.name))
    }

    /// A reopen started by [`retry`](Self::retry) finished: `true` when the Source opened and its
    /// picture is starting. Called on every signal check.
    pub fn poll_reopen(&mut self) -> bool {
        let Some(reopening) = &self.reopening else { return false };
        let reopened = match reopening.try_recv() {
            Ok(reopened) => reopened,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.reopening = None;
                return false;
            }
        };
        self.reopening = None;
        self.sources = reopened.sources;
        self.install(reopened.opened).is_ok()
    }

    /// The Source xReveal is trying to show, even while it can't.
    pub fn wanted(&self) -> Option<&(SourceIdentity, VideoFormat)> {
        self.wanted.as_ref()
    }

    /// What can be known for certain about the wanted Source (docs/spec/v1.md §2.8).
    pub fn observe(&self) -> Option<Observed> {
        let (identity, _) = self.wanted.as_ref()?;
        let started = self.started;
        let failure = self.capture.as_ref().and_then(|c| c.failure());
        let connected = self.capture.as_ref().is_some_and(|c| c.connected(&identity.os_id))
            || (self.capture.is_none() && synth_enabled());
        Some(Observed {
            connected: !failure.is_some_and(media::is_gone) && connected,
            busy: matches!(self.open_error, Some(OpenError::Busy(_))) || failure.is_some_and(media::is_busy),
            since_start: started.map_or_else(Default::default, |t| t.elapsed()),
            since_frame: self.slot.last_put().filter(|t| started.is_some_and(|s| *t >= s)).map(|t| t.elapsed()),
        })
    }

    /// The swap chain follows the parent window's size in pixels, so there's nothing to do here.
    pub fn set_scale(&self, _scale: f32) {}

    /// Whether the device on screen offers its own settings window (docs/spec/v1.md §2.3).
    pub fn has_device_settings(&self) -> bool {
        self.has_device_settings && self.current.is_some()
    }

    /// Opens the device's own settings window over `window`.
    pub fn open_device_settings(&mut self, window: &gpui_kit::Window) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Some((identity, _)) = self.current.clone().or_else(|| self.wanted.clone()) else { return };
        let Ok(handle) = HasWindowHandle::window_handle(window) else { return };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else { return };
        let state = Arc::new(AtomicU8::new(device_settings::OPEN));
        device_settings::open(&identity.os_id, &format!("{} settings", identity.name), HWND(win32.hwnd.get() as *mut _), state.clone());
        self.device_settings = Some(state);
        self.settings_owner = Some(win32.hwnd.get());
    }

    /// Twice a second: if the driver wouldn't open its settings while Media Foundation streamed,
    /// closes the stream and opens them again; reopens the stream once they close. `true` when
    /// the stream was reopened.
    /// The stream is closed while the device's settings window is open.
    pub fn settings_paused(&self) -> bool {
        self.paused_for_settings
    }

    pub fn poll_device_settings(&mut self) -> bool {
        let Some(state) = &self.device_settings else { return false };
        match state.load(Ordering::SeqCst) {
            device_settings::REFUSED if !self.paused_for_settings => {
                self.release();
                self.paused_for_settings = true;
                if let (Some((identity, _)), Some(owner)) = (self.wanted.clone(), self.settings_owner) {
                    let state = Arc::new(AtomicU8::new(device_settings::OPEN));
                    device_settings::open(&identity.os_id, &format!("{} settings", identity.name), HWND(owner as *mut _), state.clone());
                    self.device_settings = Some(state);
                }
                false
            }
            device_settings::CLOSED | device_settings::REFUSED => {
                self.device_settings = None;
                std::mem::take(&mut self.paused_for_settings) && self.retry().is_ok()
            }
            _ => false,
        }
    }

    /// Windows gives a card to one app at a time, so no other app can change its format under us.
    pub fn taken_over(&self) -> Option<VideoFormat> {
        None
    }

    /// Shows or hides the video surface. It covers everything GPUI draws in the window, so it is
    /// hidden while a screen without a picture (No signal, Source busy…) shows.
    pub fn set_surface_visible(&self, visible: bool) {
        use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNA, ShowWindow};
        unsafe {
            let _ = ShowWindow(self.child, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    /// Changes how the picture is drawn; applies from the next frame.
    pub fn set_picture(&self, settings: PictureSettings) {
        *lock(&self.shared.picture) = settings;
    }

    /// Changes Buffering / the negative A/V sync offset; applies from the next frame.
    pub fn set_delay(&self, delay: DelaySettings) {
        *lock(&self.shared.delay) = delay;
    }

    /// Timing for the Stats overlay.
    /// Frame generation on or off (#265): the video thread follows within a refresh or a frame.
    /// The Quality applies live too (#303): the Generator rebuilds its textures within a pair.
    pub fn set_frame_generation(&self, on: bool, target: Option<u32>, quality: crate::setup::Quality) {
        let mut shared = lock(&self.shared.framegen);
        shared.on = on;
        shared.target = target.map(f64::from);
        shared.quality = quality;
    }

    /// Whether this machine can hold Fine motion (§4's probe): `None` until the video thread has
    /// probed it, `Some(false)` when it can't — the Quality chip hides and the session uses Flow.
    pub fn fine_motion(&self) -> Option<bool> {
        lock(&self.shared.framegen).fine_ok
    }

    /// Hands the effective engine to the video thread (ADR 0004). The vendor bridge is parked,
    /// so the video thread writes xReveal's back — see its run loop.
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

    /// The MetalFX budget probe's answer: `None` — MetalFX is macOS's own, never offered here.
    pub fn metalfx_ok(&self) -> Option<bool> {
        None
    }

    /// The MetalFX device query: false — MetalFX is macOS's own, never offered here.
    pub fn metalfx_device_ok(&self) -> bool {
        false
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
        lock(&self.shared.flat).flat_for(Instant::now())
    }

    /// What is being shown, e.g. `USB2 Video · 1280x720 @ 60 · NV12`, or why nothing is.
    pub fn description(&self) -> &str {
        &self.status
    }
}

/// A capture opened for a Source, not started yet.
struct Opened {
    capture: Capture,
    /// The device offers its own settings window.
    has_device_settings: bool,
}

/// Why a Source didn't open: the message, and which screen it means when it's one of them.
struct Failed {
    message: String,
    error: Option<OpenError>,
    has_device_settings: Option<bool>,
}

impl Failed {
    fn message(message: String) -> Self {
        Self { message, error: None, has_device_settings: None }
    }

    fn from_open(name: &str, e: &windows::core::Error) -> Self {
        let error = if e.code() == windows::Win32::Foundation::E_ACCESSDENIED {
            OpenError::Blocked("Windows is blocking camera access for desktop apps".into())
        } else if media::is_busy(e.code()) {
            OpenError::Busy(format!("{name} is being used by another app (OBS, Discord, a browser…). Close it to continue."))
        } else {
            OpenError::Failed(format!("Couldn't open {name}: {e}"))
        };
        Self { message: error.message().to_owned(), error: Some(error), has_device_settings: None }
    }
}

/// What a reopen off the UI thread found: the devices now, and the wanted one opened, or why not.
struct Reopened {
    sources: Vec<SourceInfo>,
    opened: Result<Opened, Failed>,
}

/// Opens Source `os_id` from `sources` at `choice`, without starting it. Blocks while Windows opens
/// the device, so the UI thread only calls it when that's quick (a Video format or Source picked).
fn open_capture(sources: &[SourceInfo], os_id: &str, choice: VideoFormat, slot: Arc<FrameSlot<Frame>>) -> Result<Opened, Failed> {
    let info = sources.iter().find(|s| s.identity.os_id == os_id).ok_or_else(|| Failed::message("That input isn't connected.".into()))?;
    if os_id == "synth://reel" {
        let native = source::best_native(&info.formats, choice).ok_or_else(|| Failed::message("The synthetic source doesn't offer that.".into()))?;
        let _ = native;
        return synth::SynthCapture::start(slot).map(|capture| Opened { capture: Capture::Synth(capture), has_device_settings: false })
            .map_err(|e| Failed::message(format!("The synthetic source didn't start: {e}")));
    }
    let name = info.identity.name.clone();
    let native = source::best_native(&info.formats, choice).ok_or_else(|| Failed::message(format!("{name} doesn't offer {choice}.")))?;
    // Asked before Media Foundation opens the device: the check creates its DirectShow filter.
    let has_device_settings = device_settings::available(os_id);
    match DeviceCapture::open(os_id, name.clone(), native, slot) {
        Ok(capture) => Ok(Opened { capture: Capture::Device(capture), has_device_settings }),
        Err(e) => Err(Failed { has_device_settings: Some(has_device_settings), ..Failed::from_open(&name, &e) }),
    }
}

impl VideoPipeline {
    /// Every capture device and its formats (for `--report`).
    pub fn list_sources() -> Vec<SourceInfo> {
        if media::startup().is_err() {
            return Vec::new();
        }
        media::list_sources()
    }

    /// Captures from `os_id` at `native` for `seconds` without drawing anything, for `--report`:
    /// what the capture says it delivers, and the gaps between frames as they arrive, in ms.
    pub fn measure(os_id: &str, native: source::NativeFormat, seconds: f64) -> Result<(String, Vec<f64>), String> {
        use crate::video::slot::Taken;
        use std::time::Duration;
        media::startup().map_err(|e| e.to_string())?;
        let slot = Arc::new(FrameSlot::<Frame>::new());
        let capture = DeviceCapture::start(os_id, String::from("input"), native, slot.clone()).map_err(|e| e.to_string())?;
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

    /// Whether the device offers its own settings window (for `--report`).
    pub fn offers_device_settings(link: &str) -> bool {
        device_settings::available(link)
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
