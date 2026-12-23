//! The Remembered setup and where it lives (docs/spec/v1.md §3.7).
//!
//! One `setup.toml` per machine, never roaming: macOS `~/Library/Application Support/xReveal/`,
//! Windows `%LOCALAPPDATA%\xReveal\`. Saved about a second after the last change and on quit,
//! always by writing a temporary file and renaming it over the old one. Read tolerantly: missing
//! fields take their defaults, unknown ones are ignored, and an unreadable file is set aside as
//! `setup.toml.bad` so xReveal starts as on first run.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::source::{SourceIdentity, VideoFormat};
use crate::video::picture::{Choice, ColourRange, ColourSpace, PictureSettings};
use crate::video::timing::DelaySettings;

pub const VERSION: u32 = 1;

/// What Frame generation's §4 probes measured, remembered between launches (#308). Each probe
/// runs on the video thread before it takes another frame, so the picture that has just started
/// holds while they run (on the M3, about 0.13 s for Fine motion and 0.23 s more for MetalFX).
/// The answers count only on the machine named by `machine`: xReveal's version, the OS build,
/// the GPU and the Fine block size. An update, a new OS or another GPU runs the probes again.
/// A probe that couldn't run leaves its answer missing, so it runs again at the next launch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct FrameGenProbes {
    pub machine: String,
    /// The Fine-motion pre-pass, median ms a pair at 1080p.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fine_ms: Option<f64>,
    /// The MetalFX engine, median ms a pair at 1080p.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metalfx_ms: Option<f64>,
}

impl FrameGenProbes {
    /// Nothing measured: nothing to save.
    pub fn is_empty(&self) -> bool {
        self.fine_ms.is_none() && self.metalfx_ms.is_none()
    }
}

/// The single saved set of choices xReveal applies on launch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Setup {
    pub version: u32,
    /// The Source last shown.
    pub source: Option<SourceIdentity>,
    pub video_format: Option<VideoFormat>,
    /// Target ratio, Fill mode, Smart stretch strength and Picture adjustments. Colour range and
    /// space are per Source (in `sources`), not here.
    pub picture: PictureSettings,
    /// Buffering and the A/V sync offset.
    pub delay: DelaySettings,
    pub audio: AudioRoute,
    /// The monitor xReveal was last on (and goes fullscreen on), by the display's own identity.
    pub monitor: Option<String>,
    /// A normal window (the default), a borderless one centred on `monitor`, or borderless
    /// fullscreen on it (docs/spec/v1.md §2.2).
    pub window_mode: WindowMode,
    /// Where the window last was on `monitor` in Windowed mode.
    pub window: Option<WindowPlacement>,
    pub drawer_side: DrawerSide,
    /// How xReveal's own panels look: theme, accent, opacity, density.
    pub look: Look,
    /// The performance box (F3): whether it shows, where, and what it lists.
    pub stats: StatsBox,
    /// Every Source ever seen, with its own colour choices. Never trimmed.
    pub sources: Vec<SourceEntry>,
    /// Audio buffer size per device ID, in frames, grown after dropouts.
    pub audio_buffers: BTreeMap<String, u32>,
    /// **Continue without sound** was chosen on the first screen (#143), so it doesn't wait for
    /// Microphone access again. Access can still be given later from the Audio tab.
    pub sound_skipped: bool,
    /// The last version whose What's new was seen (#144): a newer one shows its notes once.
    pub whats_new_seen: Option<String>,
    /// The Drawer swipe (#141): a sideways two-finger swipe on a trackpad opens and closes the
    /// Settings drawer. On unless turned off.
    pub drawer_swipe: bool,
    /// Stay awake (#256): keeps the screen and the computer awake for as long as xReveal is open.
    /// Off unless turned on.
    pub stay_awake: bool,
    /// Frame generation (#265, docs/spec/v1.md §3.3): in-between frames that fill the monitor's
    /// refresh. Off unless turned on.
    pub frame_generation: bool,
    /// Frame generation's Target in fps: a rate to generate to instead of filling the refresh.
    /// Missing means the refresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_generation_target: Option<u32>,
    /// Frame generation's engine (#303): whose shaders make the in-between frames. xReveal's own
    /// shaders everywhere by default; a vendor's only where the hardware exists (ADR 0004).
    pub frame_generation_engine: Engine,
    /// How xReveal's engine makes them, while Frame generation is On (#298, #302).
    pub frame_generation_quality: Quality,
    /// What Frame generation's §4 probes measured on this machine, so later launches skip them
    /// (#308). Missing until a probe has run.
    #[serde(skip_serializing_if = "FrameGenProbes::is_empty")]
    pub frame_generation_probes: FrameGenProbes,
    /// Update available (#145): the switch, when GitHub last answered, and the latest release.
    pub updates: crate::update::Updates,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            version: VERSION,
            source: None,
            video_format: None,
            picture: PictureSettings::default(),
            delay: DelaySettings::default(),
            audio: AudioRoute::default(),
            monitor: None,
            window_mode: WindowMode::Windowed,
            window: None,
            drawer_side: DrawerSide::Right,
            look: Look::default(),
            stats: StatsBox::default(),
            sources: Vec::new(),
            audio_buffers: BTreeMap::new(),
            sound_skipped: false,
            whats_new_seen: None,
            drawer_swipe: true,
            stay_awake: false,
            frame_generation: false,
            frame_generation_target: None,
            frame_generation_engine: Engine::Ours,
            frame_generation_quality: Quality::Flow,
            frame_generation_probes: FrameGenProbes::default(),
            updates: crate::update::Updates::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct AudioRoute {
    /// A chosen input device; `None` means the Source's own audio.
    pub input: Option<String>,
    /// A chosen output device; `None` means the system default.
    pub output: Option<String>,
    /// 0..=1.
    pub volume: f32,
    pub muted: bool,
}

impl Default for AudioRoute {
    fn default() -> Self {
        Self { input: None, output: None, volume: 1.0, muted: false }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DrawerSide {
    #[default]
    Right,
    Left,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowMode {
    /// A normal window with a title bar: close, minimise, maximise, resize.
    #[default]
    Windowed,
    /// The window's size with no title bar or border, centred on the monitor.
    Borderless,
    /// Borderless, covering the whole monitor.
    Fullscreen,
}

impl WindowMode {
    /// The modes the Window setting offers, in order.
    pub const OFFERED: &'static [WindowMode] = &[WindowMode::Windowed, WindowMode::Borderless, WindowMode::Fullscreen];

    pub fn label(self) -> &'static str {
        match self {
            WindowMode::Windowed => "Windowed",
            WindowMode::Borderless => "Borderless",
            WindowMode::Fullscreen => "Fullscreen",
        }
    }
}

/// Frame generation's engine (#303, ADR 0004): whose shaders make the in-between frames. The
/// cadence lock, the game clock, the hold and the Target are xReveal's under every one of them;
/// a vendor engine only fills the picture, at twice the game's rate. XeSS FG isn't offered: its
/// provider owns the presentation, and the per-refresh phase-true drawing is a contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// xReveal's own shaders, on every OS and GPU.
    #[default]
    Ours,
    /// NVIDIA DLSS FG: RTX 40 and later, Windows.
    Dlss,
    /// AMD FSR 3 FG: any DX12 GPU, Windows.
    Fsr,
    /// Apple's MetalFX Frame Interpolation: Apple Silicon, macOS 14 and later.
    MetalFx,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Engine::Ours => "xReveal",
            // Company and technology, so the chip says who makes it (the person, 2026-12-23).
            Engine::Dlss => "NVIDIA DLSS",
            Engine::Fsr => "AMD FSR 3",
            Engine::MetalFx => "Apple MetalFX",
        }
    }
}

/// How xReveal's engine makes the in-between frames while Frame generation is On (#298, #302).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    /// The motion-guarded crossfade: the cheapest, motion looks softer.
    Blend,
    /// The motion search and two-way warp (ADR 0003). The default.
    #[default]
    Flow,
    /// The finer motion search: the sharpest, only on machines that can hold it.
    Fine,
}

impl Quality {
    /// The order the Quality chips offer, in.
    pub const OFFERED: &'static [Quality] = &[Quality::Blend, Quality::Flow, Quality::Fine];

    pub fn label(self) -> &'static str {
        match self {
            Quality::Blend => "Performance",
            Quality::Flow => "Balanced",
            Quality::Fine => "Quality",
        }
    }

    /// The chip's hint (§2.3), measured in #302.
    pub fn hint(self) -> &'static str {
        match self {
            Quality::Blend => "Crossfades the last two frames. The cheapest; motion looks softer.",
            Quality::Flow => "Follows the motion and warps it. The balance of cost and sharpness.",
            Quality::Fine => "A finer motion search. The sharpest; shown only on machines that can hold it.",
        }
    }
}

/// How xReveal's own panels look (the Interface tab). The picture is never affected.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Look {
    pub theme: ThemeChoice,
    pub accent: Accent,
    /// How solid the panels over the picture are, 0.6..=1.
    pub opacity: f32,
    pub density: Density,
}

impl Look {
    pub const OPACITY: (f32, f32) = (0.6, 1.0);

    /// The opacity, kept within its range (a hand-edited file may say anything).
    pub fn opacity(&self) -> f32 {
        if self.opacity.is_finite() { self.opacity.clamp(Self::OPACITY.0, Self::OPACITY.1) } else { Look::default().opacity }
    }
}

impl Default for Look {
    fn default() -> Self {
        Self { theme: ThemeChoice::Dark, accent: Accent::Violet, opacity: 0.98, density: Density::Default }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeChoice {
    /// Follows the OS's light or dark appearance.
    System,
    /// Graphite, for playing in a dark room. The default.
    #[default]
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Accent {
    /// The app icon's purple (#130), the default.
    #[default]
    Violet,
    Blue,
    Teal,
    Green,
    Amber,
    Pink,
}

impl Accent {
    pub const ALL: [Accent; 6] = [Accent::Violet, Accent::Blue, Accent::Teal, Accent::Green, Accent::Amber, Accent::Pink];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Density {
    Compact,
    #[default]
    Default,
    Spacious,
}

impl StatsBox {
    pub const OPACITY: (f32, f32) = (0.2, 1.0);

    /// The opacity, kept within its range (a hand-edited file may say anything).
    pub fn opacity(&self) -> f32 {
        if self.opacity.is_finite() { self.opacity.clamp(Self::OPACITY.0, Self::OPACITY.1) } else { StatsBox::default().opacity }
    }

    /// Switches item `index` (Lag, Frame rate, Hiccups, Picture) on or off, except the last one
    /// on: the box always shows something.
    pub fn flip(self, index: usize) -> StatsBox {
        let mut next = self;
        let flag = match index {
            0 => &mut next.latency,
            1 => &mut next.fps,
            2 => &mut next.frames,
            _ => &mut next.format,
        };
        *flag = !*flag;
        if [next.latency, next.fps, next.frames, next.format].iter().any(|on| *on) { next } else { self }
    }
}

/// The performance box over the picture (docs/spec/v1.md §3.3). Hidden by default.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct StatsBox {
    pub shown: bool,
    pub corner: Corner,
    /// How much the box says (#257). A file from before the styles reads as One line.
    pub style: BoxStyle,
    /// Lag: capture → screen and xReveal's part of it. (The keys keep their old names, so a
    /// remembered setup keeps its choices.)
    pub latency: bool,
    /// Frame rate.
    pub fps: bool,
    /// Hiccups: frames skipped or shown late in the last minute.
    pub frames: bool,
    /// Picture: what the card sends (size, frame rate and device).
    pub format: bool,
    /// How solid the box is over the picture, `OPACITY`'s range.
    pub opacity: f32,
}

impl Default for StatsBox {
    fn default() -> Self {
        Self { shown: false, corner: Corner::TopLeft, style: BoxStyle::OneLine, latency: true, fps: true, frames: true, format: true, opacity: 0.9 }
    }
}

/// The performance box's four styles (docs/spec/v1.md §3.3), from the quietest to everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BoxStyle {
    #[default]
    OneLine,
    Verdict,
    Meters,
    Table,
}

impl BoxStyle {
    pub const ALL: [BoxStyle; 4] = [BoxStyle::OneLine, BoxStyle::Verdict, BoxStyle::Meters, BoxStyle::Table];

    /// Its chip in Display › Performance box › Style.
    pub fn label(self) -> &'static str {
        match self {
            BoxStyle::OneLine => "One line",
            BoxStyle::Verdict => "Verdict",
            BoxStyle::Meters => "Meters",
            BoxStyle::Table => "Table",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Corner; 4] = [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight];

    pub fn is_left(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::BottomLeft)
    }

    pub fn is_top(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::TopRight)
    }
}

/// A window's place and size on its monitor, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct WindowPlacement {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl WindowPlacement {
    /// The smallest window worth restoring; anything smaller opens at the default size instead.
    pub const MIN: (f32, f32) = (480.0, 270.0);

    /// Room the window frame takes around the content: both side borders, and the title bar with
    /// the bottom border. GPUI on Windows puts half of it before `x`/`y` and half after the content.
    pub const FRAME: (f32, f32) = (16.0, 40.0);

    pub fn usable(&self) -> bool {
        self.width >= Self::MIN.0 && self.height >= Self::MIN.1 && [self.x, self.y, self.width, self.height].iter().all(|v| v.is_finite())
    }

    /// The same window, made to fit inside `area` (a screen's visible part: x, y, width, height):
    /// shrunk if bigger, then moved in from any edge it hangs over. A window that fits stays put.
    pub fn fit_into(self, (ax, ay, aw, ah): (f32, f32, f32, f32)) -> Self {
        let width = self.width.min(aw - Self::FRAME.0).max(Self::MIN.0);
        let height = self.height.min(ah - Self::FRAME.1).max(Self::MIN.1);
        let (half_w, half_h) = (Self::FRAME.0 / 2.0, Self::FRAME.1 / 2.0);
        let x = self.x.min(ax + aw - width - half_w).max(ax + half_w);
        let y = self.y.min(ay + ah - height - half_h).max(ay + half_h);
        Self { x, y, width, height }
    }
}

/// One Source xReveal has shown, with the choices that belong to it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct SourceEntry {
    pub identity: SourceIdentity,
    pub colour_range: Choice<ColourRange>,
    pub colour_space: Choice<ColourSpace>,
    /// The one-time "Blacks look grey?" tip has been shown for this Source.
    pub tip_shown: bool,
}

impl Default for SourceEntry {
    fn default() -> Self {
        Self {
            identity: SourceIdentity { os_id: String::new(), serial: None, model: None, name: String::new() },
            colour_range: Choice::Auto,
            colour_space: Choice::Auto,
            tip_shown: false,
        }
    }
}

impl Setup {
    /// The entry for `identity` (same OS ID, or same serial), created if this Source is new.
    /// Its identity is refreshed, so a card moved to another port keeps its colour choices.
    pub fn source_entry(&mut self, identity: &SourceIdentity) -> &mut SourceEntry {
        let same = |e: &SourceEntry| {
            e.identity.os_id == identity.os_id || (identity.serial.is_some() && e.identity.serial == identity.serial)
        };
        let index = match self.sources.iter().position(same) {
            Some(i) => i,
            None => {
                self.sources.push(SourceEntry { identity: identity.clone(), ..Default::default() });
                self.sources.len() - 1
            }
        };
        let entry = &mut self.sources[index];
        entry.identity = identity.clone();
        entry
    }

    /// The picture settings for showing `identity`: the shared ones plus that Source's colour.
    pub fn picture_for(&self, identity: &SourceIdentity) -> PictureSettings {
        let mut picture = self.picture;
        if let Some(entry) = self
            .sources
            .iter()
            .find(|e| e.identity.os_id == identity.os_id || (identity.serial.is_some() && e.identity.serial == identity.serial))
        {
            picture.colour_range = entry.colour_range;
            picture.colour_space = entry.colour_space;
        }
        picture
    }
}

/// What was found on disk at launch.
#[derive(Debug, PartialEq)]
pub enum Loaded {
    Setup(Box<Setup>),
    /// No setup yet: the first launch (docs/spec/v1.md §2.1).
    FirstRun,
    /// The file couldn't be read; it was renamed to `setup.toml.bad`. Start as on first run and
    /// say so (`notice`).
    Recovered { notice: String },
    /// Read, but some values weren't understood and took their defaults (#153); say which.
    Partly { setup: Box<Setup>, notice: String },
}

/// `setup.toml` in the per-machine app data folder, or `None` if the OS gives no such folder.
pub fn default_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"));
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let base = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"));
    base.map(|dir| dir.join("xReveal").join("setup.toml"))
}

pub fn load(path: &Path) -> Loaded {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Loaded::FirstRun,
        Err(error) => return set_aside(path, &error.to_string()),
    };
    match parse(&text) {
        Ok((setup, reset)) if reset.is_empty() => Loaded::Setup(Box::new(setup)),
        // Some values weren't understood (say, a choice from a newer xReveal): only those went back
        // to their defaults (#153).
        Ok((setup, reset)) => Loaded::Partly { setup: Box::new(setup), notice: format!("Some saved settings weren't understood, so they're back to their defaults ({}).", reset.join(", ")) },
        Err(error) => set_aside(path, &error),
    }
}

/// Reads `text` as a Setup. A value that doesn't fit (an unknown choice, a wrong type) is dropped,
/// so that setting takes its default, and everything else is kept; the dropped keys are returned.
/// Only text that isn't TOML at all fails.
fn parse(text: &str) -> Result<(Setup, Vec<String>), String> {
    let mut table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut reset = Vec::new();
    // Each round drops the one value serde stopped at; a handful is the most a real file needs.
    for _ in 0..32 {
        match serde_path_to_error::deserialize::<_, Setup>(table.clone()) {
            Ok(setup) => return Ok((setup, reset)),
            Err(error) => {
                let at = error.path().to_string();
                if !drop_at(&mut table, error.path()) {
                    return Err(error.into_inner().to_string());
                }
                reset.push(at);
            }
        }
    }
    Err("too many settings weren't understood".into())
}

/// Removes the value at `path` from `table`. False when there's nothing there to remove.
fn drop_at(table: &mut toml::Table, path: &serde_path_to_error::Path) -> bool {
    use serde_path_to_error::Segment;
    fn step<'a>(value: &'a mut toml::Value, segment: &Segment) -> Option<&'a mut toml::Value> {
        match (segment, value) {
            (Segment::Map { key }, toml::Value::Table(t)) => t.get_mut(key.as_str()),
            (Segment::Seq { index }, toml::Value::Array(a)) => a.get_mut(*index),
            _ => None,
        }
    }
    let segments: Vec<&Segment> = path.iter().collect();
    let Some((last, parents)) = segments.split_last() else { return false };
    let mut root = toml::Value::Table(std::mem::take(table));
    let mut at = Some(&mut root);
    for segment in parents {
        at = at.and_then(|value| step(value, segment));
    }
    let removed = match (last, at) {
        (Segment::Map { key }, Some(toml::Value::Table(t))) => t.remove(key.as_str()).is_some(),
        (Segment::Seq { index }, Some(toml::Value::Array(a))) if *index < a.len() => {
            a.remove(*index);
            true
        }
        _ => false,
    };
    if let toml::Value::Table(t) = root {
        *table = t;
    }
    removed
}

fn set_aside(path: &Path, why: &str) -> Loaded {
    let bad = path.with_extension("toml.bad");
    let _ = std::fs::rename(path, &bad);
    Loaded::Recovered { notice: format!("Your saved settings couldn't be read, so xReveal started fresh ({why}).") }
}

/// Writes `setup` to `path` atomically: a temporary file next to it, then a rename over it.
pub fn save(path: &Path, setup: &Setup) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = toml::to_string_pretty(setup).map_err(io::Error::other)?;
    let temporary = path.with_extension("toml.tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

/// The Remembered setup in memory, saved in the background as it changes.
pub struct Store {
    path: Option<PathBuf>,
    pub setup: Setup,
    /// No setup was found: the first launch (docs/spec/v1.md §2.1).
    pub first_run: bool,
    /// Shown once when a broken file had to be set aside.
    pub notice: Option<String>,
    autosave: Option<Autosave>,
}

impl Store {
    /// Loads `setup.toml` from the per-machine folder.
    pub fn open() -> Self {
        Self::open_at(default_path())
    }

    pub fn open_at(path: Option<PathBuf>) -> Self {
        let (setup, first_run, notice) = match path.as_deref().map(load) {
            Some(Loaded::Setup(setup)) => (*setup, false, None),
            Some(Loaded::Partly { setup, notice }) => (*setup, false, Some(notice)),
            Some(Loaded::Recovered { notice }) => (Setup::default(), true, Some(notice)),
            Some(Loaded::FirstRun) | None => (Setup::default(), true, None),
        };
        let autosave = path.clone().map(|p| Autosave::new(p, Duration::from_secs(1)));
        crate::crash::remember_setup(&setup);
        Self { path, setup, first_run, notice, autosave }
    }

    /// Changes the setup; it is saved about a second after the last change.
    pub fn update(&mut self, change: impl FnOnce(&mut Setup)) {
        let before = self.setup.clone();
        change(&mut self.setup);
        if self.setup != before {
            // The panic file's setup line follows it (docs/spec/v1.md §2.11).
            crate::crash::remember_setup(&self.setup);
            if let Some(autosave) = &self.autosave {
                autosave.changed(&self.setup);
            }
        }
    }

    /// Saves any pending change now (on quit).
    pub fn flush(&mut self) {
        if let Some(autosave) = &mut self.autosave {
            autosave.flush();
        }
        self.autosave = self.path.clone().map(|p| Autosave::new(p, Duration::from_secs(1)));
    }
}

enum Message {
    Changed(Box<Setup>),
    Flush,
}

/// Saves on a background thread once changes have stopped for `quiet` (so dragging a slider
/// doesn't write 60 times a second), and immediately on [`flush`](Self::flush) or drop.
pub struct Autosave {
    sender: Option<Sender<Message>>,
    thread: Option<JoinHandle<()>>,
}

impl Autosave {
    pub fn new(path: PathBuf, quiet: Duration) -> Self {
        let (sender, receiver) = mpsc::channel::<Message>();
        let thread = std::thread::Builder::new()
            .name("xreveal-autosave".into())
            .spawn(move || {
                let mut pending: Option<Box<Setup>> = None;
                loop {
                    let message = match pending {
                        Some(_) => receiver.recv_timeout(quiet),
                        None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match message {
                        Ok(Message::Changed(setup)) => pending = Some(setup),
                        Ok(Message::Flush) | Err(RecvTimeoutError::Timeout) => write(&path, pending.take()),
                        Err(RecvTimeoutError::Disconnected) => {
                            write(&path, pending.take());
                            return;
                        }
                    }
                }
            })
            .ok();
        Self { sender: Some(sender), thread }
    }

    /// Remembers `setup`; it is written once nothing has changed for a moment.
    pub fn changed(&self, setup: &Setup) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(Message::Changed(Box::new(setup.clone())));
        }
    }

    /// Writes any pending change now and waits for it (on quit).
    pub fn flush(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Message::Flush);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Autosave {
    fn drop(&mut self) {
        self.flush();
    }
}

fn write(path: &Path, setup: Option<Box<Setup>>) {
    if let Some(setup) = setup
        && let Err(error) = save(path, &setup)
    {
        eprintln!("setup: couldn't save {}: {error}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::picture::{FillMode, TargetRatio};

    /// A fresh folder per test, removed afterwards.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("xreveal-setup-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join("setup.toml")
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn onten(os_id: &str) -> SourceIdentity {
        SourceIdentity { os_id: os_id.into(), serial: Some("93869598".into()), model: Some((0x345f, 0x2131)), name: "USB2 Video".into() }
    }

    fn sample() -> Setup {
        let mut setup = Setup {
            source: Some(onten("port-A")),
            video_format: Some(VideoFormat { width: 1280, height: 720, fps: 60.0 }),
            monitor: Some("ultrawide-uuid".into()),
            window_mode: WindowMode::Fullscreen,
            window: Some(WindowPlacement { x: 40.0, y: 60.0, width: 1600.0, height: 900.0 }),
            ..Default::default()
        };
        setup.picture.fill_mode = FillMode::SmartStretch;
        setup.picture.target_ratio = TargetRatio(64.0 / 27.0);
        setup.delay.av_sync_offset_ms = -20;
        setup.source_entry(&onten("port-A")).colour_range = Choice::Manual(ColourRange::Limited);
        setup.audio_buffers.insert("USB2 Digital Audio".into(), 256);
        setup
    }

    #[test]
    fn round_trips_and_leaves_no_temporary_file() {
        let dir = TempDir::new("round-trip");
        save(&dir.file(), &sample()).unwrap();
        assert_eq!(load(&dir.file()), Loaded::Setup(Box::new(sample())));
        assert!(!dir.file().with_extension("toml.tmp").exists());
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(text.contains("version = 1"), "{text}");
    }

    #[test]
    fn the_engine_and_quality_keys_round_trip_with_their_defaults() {
        assert_eq!(Setup::default().frame_generation_engine, Engine::Ours);
        assert_eq!(Setup::default().frame_generation_quality, Quality::Flow);
        let dir = TempDir::new("engine");
        std::fs::write(dir.file(), "frame-generation-engine = \"fsr\"\nframe-generation-quality = \"blend\"\n").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert_eq!(setup.frame_generation_engine, Engine::Fsr);
        assert_eq!(setup.frame_generation_quality, Quality::Blend);
        // Labels, for the drawer chips and the performance box's quiet line.
        assert_eq!((Engine::Dlss.label(), Engine::Fsr.label(), Engine::MetalFx.label()), ("NVIDIA DLSS", "AMD FSR 3", "Apple MetalFX"));
        assert_eq!(Quality::OFFERED, &[Quality::Blend, Quality::Flow, Quality::Fine]);
        assert_eq!((Quality::Blend.label(), Quality::Flow.label(), Quality::Fine.label()), ("Performance", "Balanced", "Quality"));
    }

    #[test]
    fn starts_in_a_window_and_ignores_a_window_too_small_to_use() {
        assert_eq!(Setup::default().window_mode, WindowMode::Windowed);
        let dir = TempDir::new("window");
        std::fs::write(dir.file(), "window-mode = \"fullscreen\"\n[window]\nx = 0.0\ny = 0.0\nwidth = 120.0\nheight = 80.0\n").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert_eq!(setup.window_mode, WindowMode::Fullscreen);
        assert!(!setup.window.unwrap().usable());
        std::fs::write(dir.file(), "window-mode = \"borderless\"\n").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert_eq!(setup.window_mode, WindowMode::Borderless);
        assert!(!setup.stats.shown && setup.stats.latency, "the performance box starts hidden, listing everything");
        assert_eq!(setup.look, Look::default(), "graphite dark by default");
        let only_fps = StatsBox { latency: false, frames: false, format: false, ..StatsBox::default() };
        assert_eq!(only_fps.flip(1), only_fps, "the last item stays on");
        assert_eq!(StatsBox { opacity: 0.0, ..StatsBox::default() }.opacity(), 0.2, "never invisible");
        assert!(only_fps.flip(0).latency && only_fps.flip(0).fps, "others still switch on");
        assert_eq!(Look { opacity: 0.1, ..Look::default() }.opacity(), 0.6, "never fully see-through");
        assert!(WindowPlacement { x: -1900.0, y: 30.0, width: 1280.0, height: 720.0 }.usable(), "a monitor left of the primary");
    }

    #[test]
    fn a_remembered_window_is_fitted_onto_its_screen() {
        let screen = (0.0, 0.0, 3440.0, 1392.0);
        let inside = WindowPlacement { x: 200.0, y: 100.0, width: 1280.0, height: 720.0 };
        assert_eq!(inside.fit_into(screen), inside, "a window that fits stays put");
        // Seen on the Windows test PC: as wide as the screen but starting at its middle.
        let hanging = WindowPlacement { x: 1532.0, y: 151.0, width: 3440.0, height: 1369.0 };
        assert_eq!(hanging.fit_into(screen), WindowPlacement { x: 8.0, y: 20.0, width: 3424.0, height: 1352.0 }, "title bar on screen");
        let past_right = WindowPlacement { x: 3000.0, y: 100.0, width: 1280.0, height: 720.0 };
        assert_eq!(past_right.fit_into(screen).x, 3440.0 - 1280.0 - 8.0, "moved in from the right edge, same size");
        // A screen above the primary has negative coordinates.
        let above = (450.0, -1440.0, 2560.0, 1392.0);
        let above_left = WindowPlacement { x: 0.0, y: -1500.0, width: 1280.0, height: 720.0 };
        assert_eq!(above_left.fit_into(above), WindowPlacement { x: 458.0, y: -1420.0, width: 1280.0, height: 720.0 });
    }

    #[test]
    fn stay_awake_is_off_unless_the_file_turns_it_on() {
        assert!(!Setup::default().stay_awake, "Off by default (#256)");
        let dir = TempDir::new("stay-awake");
        std::fs::write(dir.file(), "version = 1\n").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert!(!setup.stay_awake, "a file from before Stay awake reads as Off");
        let on = Setup { stay_awake: true, ..Setup::default() };
        save(&dir.file(), &on).unwrap();
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(text.contains("stay-awake = true"), "{text}");
        assert_eq!(load(&dir.file()), Loaded::Setup(Box::new(on)));
    }

    #[test]
    fn frame_generation_is_off_unless_the_file_turns_it_on() {
        assert!(!Setup::default().frame_generation, "Off by default (#265)");
        let dir = TempDir::new("frame-generation");
        std::fs::write(dir.file(), "version = 1
").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert!(!setup.frame_generation, "a file from before Frame generation reads as Off");
        let text = toml::to_string(&Setup::default()).unwrap();
        assert!(text.contains("frame-generation = false"), "saved at the top level: {text}");
        let on = Setup { frame_generation: true, ..Setup::default() };
        save(&dir.file(), &on).unwrap();
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(text.contains("frame-generation = true"), "{text}");
        assert_eq!(load(&dir.file()), Loaded::Setup(Box::new(on)));
    }

    #[test]
    fn probe_answers_are_saved_only_once_measured() {
        let text = toml::to_string(&Setup::default()).unwrap();
        assert!(!text.contains("frame-generation-probes"), "nothing measured, nothing saved: {text}");
        let dir = TempDir::new("frame-generation-probes");
        let probes = FrameGenProbes { machine: "xReveal 0.3.0 · macOS 27.2.1 (26B131) · Apple M3 · Fine 8×8".into(), fine_ms: Some(2.8), metalfx_ms: None };
        let measured = Setup { frame_generation_probes: probes, ..Setup::default() };
        save(&dir.file(), &measured).unwrap();
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(text.contains("[frame-generation-probes]") && text.contains("fine-ms = 2.8") && !text.contains("metalfx-ms"), "{text}");
        assert_eq!(load(&dir.file()), Loaded::Setup(Box::new(measured)));
    }

    #[test]
    fn frame_generation_fills_the_refresh_unless_a_target_is_saved() {
        assert_eq!(Setup::default().frame_generation_target, None);
        let text = toml::to_string(&Setup::default()).unwrap();
        assert!(!text.contains("frame-generation-target"), "the refresh needs no key: {text}");
        let dir = TempDir::new("frame-generation-target");
        let sixty = Setup { frame_generation_target: Some(60), ..Setup::default() };
        save(&dir.file(), &sixty).unwrap();
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(text.contains("frame-generation-target = 60"), "{text}");
        assert_eq!(load(&dir.file()), Loaded::Setup(Box::new(sixty)));
    }

    #[test]
    fn the_box_style_is_one_line_unless_the_file_says_otherwise() {
        assert_eq!(StatsBox::default().style, BoxStyle::OneLine, "One line by default (#257)");
        let dir = TempDir::new("box-style");
        // A file from before the styles: the box was on, in a corner, listing only the frame rate.
        std::fs::write(dir.file(), "version = 1
[stats]
shown = true
corner = \"top-right\"
latency = false
frames = false
format = false
").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert_eq!(setup.stats.style, BoxStyle::OneLine, "an upgrade reads as One line");
        assert!(setup.stats.shown && setup.stats.fps && !setup.stats.latency, "and keeps what it showed");
        for style in BoxStyle::ALL {
            let chosen = Setup { stats: StatsBox { style, ..StatsBox::default() }, ..Setup::default() };
            save(&dir.file(), &chosen).unwrap();
            assert_eq!(load(&dir.file()), Loaded::Setup(Box::new(chosen)), "{style:?} survives a restart");
        }
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert!(text.contains("style = \"table\""), "{text}");
        let names: Vec<String> = BoxStyle::ALL.iter().map(|s| toml::Value::try_from(s).unwrap().as_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["one-line", "verdict", "meters", "table"]);
        assert_eq!(BoxStyle::ALL.map(BoxStyle::label), ["One line", "Verdict", "Meters", "Table"]);
    }

    #[test]
    fn missing_file_is_a_first_run() {
        let dir = TempDir::new("missing");
        assert_eq!(load(&dir.file()), Loaded::FirstRun);
    }

    #[test]
    fn missing_fields_take_defaults_and_unknown_fields_are_ignored() {
        let dir = TempDir::new("tolerant");
        std::fs::write(dir.file(), "version = 7\nfrom-a-newer-xreveal = true\n[delay]\nbuffering-frames = 1\n").unwrap();
        let Loaded::Setup(setup) = load(&dir.file()) else { panic!("should load") };
        assert_eq!(setup.version, 7);
        assert_eq!(setup.delay.buffering_frames, 1);
        assert_eq!(setup.picture, PictureSettings::default());
        assert_eq!(setup.drawer_side, DrawerSide::Right);
    }

    #[test]
    fn a_value_that_isnt_understood_resets_only_that_setting() {
        // Seen with a build from before the violet accent (#153): the whole file used to be set aside.
        let dir = TempDir::new("partly");
        let mut text = toml::to_string_pretty(&sample()).unwrap();
        assert!(text.contains("drawer-side = \"right\"") && text.contains("accent = \"violet\""), "{text}");
        text = text.replace("drawer-side = \"right\"", "drawer-side = \"top\"");
        text = text.replace("accent = \"violet\"", "accent = \"ultraviolet\"");
        std::fs::write(dir.file(), text).unwrap();
        let Loaded::Partly { setup, notice } = load(&dir.file()) else { panic!("should load what it can") };
        assert_eq!(*setup, sample(), "the two take their defaults (which the sample uses), and everything else is kept");
        assert!(notice.contains("drawer-side") && notice.contains("look.accent"), "{notice}");
        assert!(dir.file().exists(), "not set aside");
    }

    #[test]
    fn unreadable_file_is_set_aside() {
        let dir = TempDir::new("corrupt");
        std::fs::write(dir.file(), "this is [not toml").unwrap();
        let Loaded::Recovered { notice } = load(&dir.file()) else { panic!("should recover") };
        assert!(notice.contains("couldn't be read"));
        assert!(!dir.file().exists());
        assert!(dir.file().with_extension("toml.bad").exists());
        assert_eq!(load(&dir.file()), Loaded::FirstRun, "the next launch starts fresh");
    }

    #[test]
    fn source_entries_follow_a_card_to_another_port() {
        let mut setup = sample();
        let moved = onten("port-B");
        assert_eq!(setup.picture_for(&moved).colour_range, Choice::Manual(ColourRange::Limited), "found by serial");
        setup.source_entry(&moved).tip_shown = true;
        assert_eq!(setup.sources.len(), 1, "same card, one entry");
        assert_eq!(setup.sources[0].identity.os_id, "port-B");
        let other = SourceIdentity { os_id: "elgato".into(), serial: None, model: None, name: "HD60 X".into() };
        assert_eq!(setup.picture_for(&other).colour_range, Choice::Auto);
        setup.source_entry(&other);
        assert_eq!(setup.sources.len(), 2, "every Source ever seen is kept");
    }

    #[test]
    fn autosave_waits_for_quiet_then_writes_the_latest() {
        let dir = TempDir::new("autosave");
        let quiet = Duration::from_millis(150);
        let mut autosave = Autosave::new(dir.file(), quiet);
        let mut setup = Setup::default();
        for offset in [-1, -2, -3] {
            setup.delay.av_sync_offset_ms = offset;
            autosave.changed(&setup);
        }
        let last_change = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        // Judged only if the look came inside the quiet period: a busy CI runner can wake this
        // thread after it, when the file is rightly there (it failed that way on PR #309's CI).
        let written = dir.file().exists();
        if last_change.elapsed() < quiet {
            assert!(!written, "not written while changes are still coming");
        }
        // Then written once things are quiet. Poll rather than sleep a fixed time: busy CI
        // machines (GPU tests on the software renderer) can wake the saver thread late.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let saved = loop {
            if let Loaded::Setup(saved) = load(&dir.file()) {
                break saved;
            }
            assert!(std::time::Instant::now() < deadline, "written after the quiet period");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(saved.delay.av_sync_offset_ms, -3, "only the latest change is written");

        setup.delay.av_sync_offset_ms = -4;
        autosave.changed(&setup);
        autosave.flush();
        let Loaded::Setup(saved) = load(&dir.file()) else { panic!("written on flush") };
        assert_eq!(saved.delay.av_sync_offset_ms, -4, "flush writes immediately (quit)");
    }

    #[test]
    fn store_saves_changes() {
        let dir = TempDir::new("store");
        let mut store = Store::open_at(Some(dir.file()));
        assert!(store.first_run);
        store.update(|s| s.monitor = Some("ultrawide".into()));
        store.flush();
        let reopened = Store::open_at(Some(dir.file()));
        assert!(!reopened.first_run);
        assert_eq!(reopened.setup.monitor.as_deref(), Some("ultrawide"));
    }

    #[test]
    fn default_path_is_per_machine() {
        let path = default_path().unwrap();
        assert!(path.ends_with("xReveal/setup.toml") || path.ends_with("xReveal\\setup.toml"));
        #[cfg(target_os = "macos")]
        assert!(path.to_string_lossy().contains("Library/Application Support"));
    }
}
