//! What the performance box says (docs/spec/v1.md §3.3, #257): its four styles, the Hiccups of
//! the last minute, and the health they add up to. Everything here is plain data and words; the
//! overlay only lays it out, so the main window and the Windows overlay window draw the same box.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{Div, FontWeight, Hsla, ParentElement, Styled, div, px, relative};

use crate::setup::{BoxStyle, StatsBox};
use crate::source::VideoFormat;
use crate::theme::{self, Palette};
use crate::video::timing::Summary;

/// The Hiccups strip: 30 cells of 2 s each, the last minute.
pub const CELLS: usize = 30;
pub const CELL: Duration = Duration::from_secs(2);
/// How far back Hiccups count.
pub const MINUTE: Duration = Duration::from_secs(60);

/// Frames skipped and frames shown late.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Count {
    pub skipped: u64,
    pub late: u64,
}

impl Count {
    pub fn total(self) -> u64 {
        self.skipped + self.late
    }
}

/// The last minute's Hiccups, from the pipeline's counts since it opened (which the driver's
/// `state` keeps reporting unchanged). Each look at the counts puts what's new since the last look
/// into the current 2 s cell; cells older than a minute fall away.
#[derive(Debug, Default)]
pub struct Hiccups {
    /// When the first cell started.
    origin: Option<Instant>,
    /// The previous look: when, and the counts then.
    last: Option<(Instant, Count)>,
    /// (cell number since `origin`, what happened in it), oldest first; only cells with something.
    cells: VecDeque<(u64, Count)>,
}

impl Hiccups {
    /// Notes the pipeline's counts at `now`. Counts that went down mean a new pipeline, which
    /// started from nothing, so all of its counts are new. After a gap longer than a minute (the
    /// box was hidden), there is no telling when they happened, so they only become the new start.
    pub fn observe(&mut self, now: Instant, counts: Count) {
        let origin = *self.origin.get_or_insert(now);
        let new = match self.last {
            Some((then, before)) if now.saturating_duration_since(then) <= MINUTE => {
                if counts.skipped < before.skipped || counts.late < before.late {
                    counts
                } else {
                    Count { skipped: counts.skipped - before.skipped, late: counts.late - before.late }
                }
            }
            _ => Count::default(),
        };
        self.last = Some((now, counts));
        let cell = cell_number(origin, now);
        if new.total() > 0 {
            match self.cells.back_mut() {
                Some((n, c)) if *n == cell => {
                    c.skipped += new.skipped;
                    c.late += new.late;
                }
                _ => self.cells.push_back((cell, new)),
            }
        }
        while self.cells.front().is_some_and(|(n, _)| n + (CELLS as u64) <= cell) {
            self.cells.pop_front();
        }
    }

    /// The strip, oldest cell first, the newest ending at `now`.
    pub fn strip(&self, now: Instant) -> [Count; CELLS] {
        let mut strip = [Count::default(); CELLS];
        let Some(origin) = self.origin else { return strip };
        let newest = cell_number(origin, now);
        for (n, c) in &self.cells {
            if let Some(back) = newest.checked_sub(*n).filter(|back| *back < CELLS as u64) {
                strip[CELLS - 1 - back as usize] = *c;
            }
        }
        strip
    }

    /// Everything in the strip: the last minute.
    pub fn last_minute(&self, now: Instant) -> Count {
        self.strip(now).iter().fold(Count::default(), |sum, c| Count { skipped: sum.skipped + c.skipped, late: sum.late + c.late })
    }
}

/// Which 2 s cell `now` falls in, counting from `origin`.
fn cell_number(origin: Instant, now: Instant) -> u64 {
    (now.saturating_duration_since(origin).as_millis() / CELL.as_millis()) as u64
}

/// How the last minute went (docs/spec/v1.md §3.3; to be tuned on the hardware pass).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Nothing skipped or late (green).
    Smooth,
    /// 1–5 (amber).
    AFewHiccups,
    /// 6 or more (red).
    Struggling,
}

impl Health {
    pub fn of(hiccups: Count) -> Health {
        match hiccups.total() {
            0 => Health::Smooth,
            1..=5 => Health::AFewHiccups,
            _ => Health::Struggling,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Health::Smooth => "Smooth",
            Health::AFewHiccups => "A few hiccups",
            Health::Struggling => "Struggling",
        }
    }
}

/// The picture the card sends: the device's name and the Video format.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub device: String,
    pub format: VideoFormat,
}

/// Everything the box reads from, at one moment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// The pipeline's timings; `None` (or no timings yet) before the first picture.
    pub summary: Option<Summary>,
    pub picture: Option<Picture>,
    /// The last minute's Hiccups and their strip.
    pub hiccups: Count,
    pub strip: [Count; CELLS],
    /// Launch (or the Camera access grant) → the first picture.
    pub to_picture: Option<(&'static str, Duration)>,
    /// While Frame generation is On and locked (#265): the Game frame rate and the shown rate.
    pub frame_generation: Option<(f64, f64)>,
    /// While it's On (#303): what makes the in-between frames — xReveal's Quality ("Flow") or a
    /// vendor engine's label ("NVIDIA DLSS") — named on the Verdict and Table picture lines.
    pub frame_generation_maker: Option<String>,
}

/// How a piece of text is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Text,
    Dim,
    Warn,
}

/// One answer on the One line: a value and its word (`11 ms` `lag`).
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub value: String,
    pub label: &'static str,
    pub tone: Tone,
}

/// A Hiccups strip cell: what the worst thing in those 2 s was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Clear,
    Late,
    Skipped,
}

/// One Meters row.
#[derive(Clone, Debug, PartialEq)]
pub enum Meter {
    /// A bar spanning three Source frames (ticks at one and two), filled to the typical lag.
    Lag { fill: f32, value: String },
    /// A bar filling toward the Source's rate.
    Frames { fill: f32, value: String },
    /// The last minute, a cell per 2 s.
    Hiccups { marks: [Mark; CELLS], value: String, tone: Tone },
    /// A plain line.
    Picture(String),
}

/// One Table row: `label  value more`.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub label: &'static str,
    pub value: String,
    /// Quiet words after the value (`· up to 16`).
    pub more: Option<String>,
    /// Indented under the row before it.
    pub sub: bool,
    pub tone: Tone,
}

/// What the box draws.
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    /// "Waiting for the picture…" (Verdict keeps its dot, grey).
    Waiting { dot: bool },
    OneLine { health: Health, segments: Vec<Segment> },
    Verdict {
        health: Health,
        /// The big number and the words after it (`11`, `ms behind the console · up to 16`).
        lag: Option<(String, String)>,
        /// `xReveal's part 4 ms`.
        part: Option<String>,
        /// `60 fps · 1080p · USB2 Video`.
        quiet: Option<String>,
        /// Only when there were some: `9 skipped · 4 late in the last minute`.
        hiccups: Option<String>,
    },
    Meters(Vec<Meter>),
    Table { rows: Vec<Row>, footer: Option<(&'static str, String)> },
}

pub const WAITING: &str = "Waiting for the picture…";

/// The box for `reading`, in `shows`' style, with only the items it ticks.
pub fn view(reading: &Reading, shows: StatsBox) -> View {
    let Some((summary, lag)) = reading.summary.and_then(|s| Some((s, s.capture_to_screen?))) else {
        return View::Waiting { dot: shows.style == BoxStyle::Verdict };
    };
    let health = Health::of(reading.hiccups);
    let some = reading.hiccups.total() > 0;
    // While Frame generation generates: Game frame rate → shown (30 → 180).
    let fps = match reading.frame_generation {
        Some((game, shown)) => format!("{} → {}", whole(game), whole(shown)),
        None => summary.fps.map_or_else(dash, whole),
    };
    let picture = reading.picture.as_ref();
    // `1080p60 · USB2 Video`, naming what makes the in-betweens while Frame generation is On.
    let picture_line = || {
        let base = picture.map_or_else(dash, |p| format!("{}{} · {}", size(p.format), whole(p.format.fps), p.device));
        match &reading.frame_generation_maker {
            Some(maker) => Some(format!("{base} · {maker}")),
            None => Some(base),
        }
    };
    let hiccup_tone = if some { Tone::Warn } else { Tone::Dim };
    match shows.style {
        BoxStyle::OneLine => {
            let mut segments = Vec::new();
            if shows.latency {
                segments.push(Segment { value: format!("{} ms", whole(lag.0)), label: "lag", tone: Tone::Text });
            }
            if shows.fps {
                segments.push(Segment { value: fps, label: "fps", tone: Tone::Text });
            }
            if shows.frames {
                let value = match reading.hiccups.total() {
                    0 => "no hiccups".to_owned(),
                    1 => "1 hiccup".to_owned(),
                    n => format!("{n} hiccups"),
                };
                segments.push(Segment { value, label: "", tone: hiccup_tone });
            }
            if shows.format {
                let value = picture.map_or_else(dash, |p| format!("{}{}", size(p.format), whole(p.format.fps)));
                segments.push(Segment { value, label: "", tone: Tone::Dim });
            }
            View::OneLine { health, segments }
        }
        BoxStyle::Verdict => {
            let mut quiet = Vec::new();
            if shows.fps {
                quiet.push(format!("{fps} fps"));
            }
            if shows.format {
                let base = picture.map_or_else(dash, |p| format!("{} · {}", size(p.format), p.device));
                quiet.push(match &reading.frame_generation_maker {
                    Some(maker) => format!("{base} · {maker}"),
                    None => base,
                });
            }
            let part = summary.arrival_to_screen.map_or_else(dash, |(p50, _)| format!("{} ms", whole(p50)));
            View::Verdict {
                health,
                lag: shows.latency.then(|| (whole(lag.0), format!("ms behind the console · up to {}", whole(lag.1)))),
                part: shows.latency.then(|| format!("xReveal's part {part}")),
                quiet: (!quiet.is_empty()).then(|| quiet.join(" · ")),
                hiccups: (shows.frames && some).then(|| format!("{} in the last minute", hiccup_text(reading.hiccups))),
            }
        }
        BoxStyle::Meters => {
            // The Source's own rate: what Frames fill toward, and how long a frame of lag is.
            let rate = picture.map(|p| p.format.fps).or(summary.fps).filter(|r| *r > 0.0).unwrap_or(60.0);
            let mut meters = Vec::new();
            if shows.latency {
                let three_frames = 3000.0 / rate;
                meters.push(Meter::Lag { fill: (lag.0 / three_frames).clamp(0.0, 1.0) as f32, value: format!("{} ms", whole(lag.0)) });
            }
            if shows.fps {
                let fill = match reading.frame_generation {
                    Some(_) => 1.0,
                    None => summary.fps.map_or(0.0, |f| (f / rate).clamp(0.0, 1.0)) as f32,
                };
                meters.push(Meter::Frames { fill, value: format!("{fps} fps") });
            }
            if shows.frames {
                let marks = reading.strip.map(|c| if c.skipped > 0 { Mark::Skipped } else if c.late > 0 { Mark::Late } else { Mark::Clear });
                meters.push(Meter::Hiccups { marks, value: hiccup_text(reading.hiccups), tone: hiccup_tone });
            }
            if shows.format {
                meters.push(Meter::Picture(picture_line().unwrap_or_else(dash)));
            }
            View::Meters(meters)
        }
        BoxStyle::Table => {
            let row = |label, (value, more): (String, Option<String>), sub, tone| Row { label, value, more, sub, tone };
            let ms = |pair: Option<(f64, f64)>| match pair {
                Some((p50, p99)) => (format!("{} ms", whole(p50)), Some(format!("· up to {}", whole(p99)))),
                None => (dash(), None),
            };
            let mut rows = Vec::new();
            if shows.latency {
                rows.push(row("Lag", ms(Some(lag)), false, Tone::Text));
                rows.push(row("from xReveal", ms(summary.arrival_to_screen), true, Tone::Text));
            }
            if shows.fps {
                rows.push(row("Frame rate", (format!("{fps} fps"), None), false, Tone::Text));
            }
            if shows.frames {
                let tone = if some { Tone::Warn } else { Tone::Text };
                rows.push(row("Hiccups", (hiccup_text(reading.hiccups), Some("· last min".into())), false, tone));
            }
            if shows.format {
                rows.push(row("Picture", (picture_line().unwrap_or_else(dash), None), false, Tone::Text));
            }
            // From launch it reads as how long xReveal took to start; after a wait for Camera
            // access it's timed from the grant and says so (#113).
            let footer = reading.to_picture.map(|(from, took)| {
                let label = if from.starts_with("launch") { "Started in" } else { from };
                (label, format!("{:.2} s", took.as_secs_f64()))
            });
            View::Table { rows, footer }
        }
    }
}

/// Lays `view` out: the box's contents, in Plex Sans with figures in Plex Mono. The overlay
/// gives it its panel, corner and opacity.
pub fn render(view: &View, pal: Palette) -> Div {
    let tone = |t: Tone| match t {
        Tone::Text => pal.text,
        Tone::Dim => pal.muted,
        Tone::Warn => pal.warn,
    };
    let health = |h: Health| match h {
        Health::Smooth => pal.good,
        Health::AFewHiccups => pal.warn,
        Health::Struggling => pal.danger,
    };
    let dot = |colour: Hsla| div().flex_none().size(px(8.)).rounded_full().bg(colour);
    let mono = || div().font_family(theme::mono_family());
    let quiet = |text: String| div().text_color(pal.muted).child(text);
    let separator = || div().h(px(1.)).bg(pal.line).my(px(5.));
    let caption = |text: &'static str| div().pl(px(METER_LABEL + 8.)).text_size(px(11.)).text_color(pal.muted).child(text);
    let root = div().font_family(theme::SANS).text_color(pal.text).whitespace_nowrap();
    match view {
        View::Waiting { dot: with_dot } => root.flex().items_center().gap(px(6.)).text_color(pal.muted).when(*with_dot, |d| d.child(dot(pal.muted))).child(WAITING),
        View::OneLine { health: h, segments } => {
            let mut line = root.flex().items_center().gap(px(10.)).child(dot(health(*h)));
            for (i, s) in segments.iter().enumerate() {
                if i > 0 {
                    line = line.child(div().text_color(pal.faint).child("·"));
                }
                line = line.child(if s.label.is_empty() {
                    div().text_color(tone(s.tone)).child(s.value.clone())
                } else {
                    div().flex().gap(px(4.)).child(mono().text_color(tone(s.tone)).child(s.value.clone())).child(quiet(s.label.into()))
                });
            }
            line
        }
        View::Verdict { health: h, lag, part, quiet: line, hiccups } => {
            let word = div().mb(px(2.)).flex().items_center().gap(px(6.)).child(dot(health(*h))).child(h.word());
            root.flex()
                .flex_col()
                .min_w(px(210.))
                .child(word)
                .children(lag.clone().map(|(big, rest)| {
                    let big = mono().text_size(px(26.)).line_height(px(30.)).font_weight(FontWeight::MEDIUM).child(big);
                    div().flex().items_baseline().gap(px(6.)).child(big).child(quiet(rest))
                }))
                .children(part.clone().map(quiet))
                .when_some(line.clone(), |d, line| d.child(separator()).child(quiet(line)))
                .children(hiccups.clone().map(|text| div().text_color(pal.warn).child(text)))
        }
        View::Meters(meters) => {
            let meter = |label: &'static str, track: Div, value: Div| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().w(px(METER_LABEL)).flex_none().text_color(pal.muted).child(label))
                    .child(track.w(px(METER_WIDTH)).flex_none())
                    .child(value)
            };
            let bar = |fill: f32| {
                div().relative().h(px(6.)).rounded(px(3.)).bg(pal.text.opacity(0.1)).child(div().absolute().left_0().top_0().bottom_0().w(relative(fill)).rounded(px(3.)).bg(pal.accent))
            };
            let tick = |at: f32| div().absolute().top(px(-3.)).bottom(px(-3.)).left(relative(at)).w(px(1.)).bg(pal.muted);
            root.flex().flex_col().gap(px(4.)).children(meters.iter().map(|m| match m {
                Meter::Lag { fill, value } => div()
                    .child(meter("Lag", bar(*fill).child(tick(1.0 / 3.0)).child(tick(2.0 / 3.0)), mono().child(value.clone())))
                    .child(caption("ticks = 1 and 2 frames")),
                Meter::Frames { fill, value } => div().child(meter("Frames", bar(*fill), mono().child(value.clone()))),
                Meter::Hiccups { marks, value, tone: t } => {
                    let cell = |mark: &Mark| {
                        let colour = match mark {
                            Mark::Clear => pal.good.opacity(0.35),
                            Mark::Late => pal.warn,
                            Mark::Skipped => pal.danger,
                        };
                        div().flex_1().h(px(8.)).rounded(px(1.)).bg(colour)
                    };
                    let strip = div().flex().gap(px(1.)).children(marks.iter().map(cell));
                    div().child(meter("Hiccups", strip, div().text_color(tone(*t)).child(value.clone()))).child(caption("last minute, 2 s per cell"))
                }
                Meter::Picture(text) => div().child(meter("Picture", quiet(text.clone()), div())),
            }))
        }
        View::Table { rows, footer } => {
            let line = |label: Div, value: Div| div().flex().justify_between().gap_4().child(label).child(value);
            root.flex()
                .flex_col()
                .children(rows.iter().map(|r| {
                    let label = div().text_color(pal.muted).when(r.sub, |d| d.pl(px(12.))).child(r.label);
                    let value = div()
                        .flex()
                        .gap(px(4.))
                        .child(mono().text_color(tone(r.tone)).child(r.value.clone()))
                        .children(r.more.clone().map(|more| mono().text_color(pal.muted).child(more)));
                    line(label, value)
                }))
                .when_some(footer.clone(), |d, (label, took)| {
                    d.child(separator()).child(line(div().text_color(pal.faint).child(label), mono().text_color(pal.faint).child(took)))
                })
        }
    }
}

/// The Meters' label column and bar width, as in the prototype.
const METER_LABEL: f32 = 64.0;
const METER_WIDTH: f32 = 120.0;

/// A whole number of milliseconds or frames per second.
fn whole(value: f64) -> String {
    format!("{}", value.round() as i64)
}

fn dash() -> String {
    "–".to_owned()
}

/// The picture's size as players say it: `1080p`, `4K`.
fn size(format: VideoFormat) -> String {
    if format.height >= 2160 { "4K".to_owned() } else { format!("{}p", format.height) }
}

/// `none`, `9 skipped · 4 late`, `9 skipped` or `4 late`.
fn hiccup_text(hiccups: Count) -> String {
    let mut parts = Vec::new();
    if hiccups.skipped > 0 {
        parts.push(format!("{} skipped", hiccups.skipped));
    }
    if hiccups.late > 0 {
        parts.push(format!("{} late", hiccups.late));
    }
    if parts.is_empty() { "none".to_owned() } else { parts.join(" · ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The One line as plain text, segments joined the way the box shows them.
    fn one_line_text(segments: &[Segment]) -> String {
        segments.iter().map(|s| if s.label.is_empty() { s.value.clone() } else { format!("{} {}", s.value, s.label) }).collect::<Vec<_>>().join(" · ")
    }

    fn count(skipped: u64, late: u64) -> Count {
        Count { skipped, late }
    }

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    #[test]
    fn hiccups_count_over_the_last_minute_only() {
        let t0 = Instant::now();
        let mut h = Hiccups::default();
        assert_eq!(h.last_minute(t0), Count::default(), "nothing seen yet");
        // The pipeline had already counted some before the box first looked: not this minute's.
        h.observe(t0, count(37, 12));
        assert_eq!(h.last_minute(t0), Count::default());
        h.observe(t0 + secs(1.0), count(40, 13));
        assert_eq!(h.last_minute(t0 + secs(1.0)), count(3, 1));
        h.observe(t0 + secs(20.0), count(46, 16));
        assert_eq!(h.last_minute(t0 + secs(20.0)), count(9, 4));
        // The bad patch passes: still counted just under a minute later, gone once it's older.
        h.observe(t0 + secs(58.0), count(46, 16));
        assert_eq!(h.last_minute(t0 + secs(58.0)), count(9, 4));
        assert_eq!(h.last_minute(t0 + secs(61.0)), count(6, 3), "the first cell has dropped out");
        h.observe(t0 + secs(81.0), count(46, 16));
        assert_eq!(h.last_minute(t0 + secs(81.0)), Count::default(), "back to none a minute after");
        assert_eq!(h.last_minute(t0 + secs(200.0)), Count::default(), "also without another look");
    }

    #[test]
    fn hiccups_land_in_their_two_second_cell() {
        let t0 = Instant::now();
        let mut h = Hiccups::default();
        h.observe(t0, Count::default());
        h.observe(t0 + secs(1.0), count(2, 0));
        h.observe(t0 + secs(1.5), count(2, 1));
        h.observe(t0 + secs(5.0), count(2, 3));
        let strip = h.strip(t0 + secs(11.0));
        // Now is in cell 5; the strip ends with it.
        assert_eq!(strip[CELLS - 1], Count::default());
        assert_eq!(strip[CELLS - 1 - 5], count(2, 1), "both looks in the first 2 s share a cell");
        assert_eq!(strip[CELLS - 1 - 3], count(0, 2));
        assert_eq!(strip.iter().map(|c| c.total()).sum::<u64>(), 5);
    }

    #[test]
    fn a_new_pipeline_or_a_long_gap_starts_the_count_again() {
        let t0 = Instant::now();
        let mut h = Hiccups::default();
        h.observe(t0, count(10, 10));
        // The card reopened: its counts start from nothing, so all of them are new.
        h.observe(t0 + secs(1.0), count(1, 2));
        assert_eq!(h.last_minute(t0 + secs(1.0)), count(1, 2));
        // The box was hidden for two minutes: what piled up meanwhile isn't this minute's.
        h.observe(t0 + secs(121.0), count(50, 20));
        assert_eq!(h.last_minute(t0 + secs(121.0)), Count::default());
        h.observe(t0 + secs(122.0), count(51, 20));
        assert_eq!(h.last_minute(t0 + secs(122.0)), count(1, 0));
    }

    #[test]
    fn health_from_the_last_minute() {
        assert_eq!(Health::of(count(0, 0)), Health::Smooth);
        assert_eq!(Health::of(count(1, 0)), Health::AFewHiccups);
        assert_eq!(Health::of(count(0, 1)), Health::AFewHiccups);
        assert_eq!(Health::of(count(3, 2)), Health::AFewHiccups, "5 is still a few");
        assert_eq!(Health::of(count(3, 3)), Health::Struggling, "6 or more");
        assert_eq!(Health::of(count(9, 4)), Health::Struggling);
        assert_eq!([Health::Smooth, Health::AFewHiccups, Health::Struggling].map(Health::word), ["Smooth", "A few hiccups", "Struggling"]);
    }

    /// The prototype's Smooth scenario: USB2 Video at 1080p60, started in 0.48 s.
    fn smooth() -> Reading {
        Reading {
            summary: Some(Summary {
                capture_to_screen: Some((11.4, 15.6)),
                arrival_to_screen: Some((4.2, 6.0)),
                fps: Some(59.94),
                dropped: 37,
                late: 12,
                present_time_estimated: true,
            }),
            picture: Some(Picture { device: "USB2 Video".into(), format: VideoFormat { width: 1920, height: 1080, fps: 60.0 } }),
            hiccups: Count::default(),
            strip: [Count::default(); CELLS],
            to_picture: crate::video::time_to_picture(Some(Duration::from_millis(480)), None),
            frame_generation: None,
            frame_generation_maker: None,
        }
    }

    /// 9 skipped and 4 late in the last minute.
    fn hiccups() -> Reading {
        let mut strip = [Count::default(); CELLS];
        strip[3] = count(0, 4);
        strip[20] = count(9, 0);
        Reading { hiccups: count(9, 4), strip, ..smooth() }
    }

    fn styled(style: BoxStyle) -> StatsBox {
        StatsBox { style, ..StatsBox::default() }
    }

    fn only_frame_rate(style: BoxStyle) -> StatsBox {
        StatsBox { latency: false, frames: false, format: false, ..styled(style) }
    }

    #[test]
    fn one_line_is_the_default_and_says_it_in_two_words_each() {
        let View::OneLine { health, segments } = view(&smooth(), StatsBox::default()) else { panic!("One line by default") };
        assert_eq!(health, Health::Smooth);
        assert_eq!(one_line_text(&segments), "11 ms lag · 60 fps · no hiccups · 1080p60");
        assert_eq!(segments[0], Segment { value: "11 ms".into(), label: "lag", tone: Tone::Text });

        let View::OneLine { health, segments } = view(&hiccups(), StatsBox::default()) else { panic!() };
        assert_eq!(health, Health::Struggling);
        assert_eq!(segments[2], Segment { value: "13 hiccups".into(), label: "", tone: Tone::Warn });
        let one = Reading { hiccups: count(0, 1), ..smooth() };
        let View::OneLine { health, segments } = view(&one, StatsBox::default()) else { panic!() };
        assert_eq!((health, segments[2].value.as_str()), (Health::AFewHiccups, "1 hiccup"));

        let View::OneLine { segments, .. } = view(&smooth(), only_frame_rate(BoxStyle::OneLine)) else { panic!() };
        assert_eq!(one_line_text(&segments), "60 fps", "Shows drops the other segments");
    }

    #[test]
    fn verdict_leads_with_health_and_the_lag() {
        let all = view(&smooth(), styled(BoxStyle::Verdict));
        assert_eq!(
            all,
            View::Verdict {
                health: Health::Smooth,
                lag: Some(("11".into(), "ms behind the console · up to 16".into())),
                part: Some("xReveal's part 4 ms".into()),
                quiet: Some("60 fps · 1080p · USB2 Video".into()),
                hiccups: None,
            },
            "no hiccup line when there are none"
        );
        let View::Verdict { health, hiccups: line, .. } = view(&hiccups(), styled(BoxStyle::Verdict)) else { panic!() };
        assert_eq!(health, Health::Struggling);
        assert_eq!(line.as_deref(), Some("9 skipped · 4 late in the last minute"));
        let late_only = Reading { hiccups: count(0, 2), ..smooth() };
        let View::Verdict { hiccups: line, .. } = view(&late_only, styled(BoxStyle::Verdict)) else { panic!() };
        assert_eq!(line.as_deref(), Some("2 late in the last minute"));

        assert_eq!(
            view(&hiccups(), only_frame_rate(BoxStyle::Verdict)),
            View::Verdict { health: Health::Struggling, lag: None, part: None, quiet: Some("60 fps".into()), hiccups: None },
            "Shows drops the lag, the picture and the hiccup line; the health word stays"
        );
        let just_picture = StatsBox { latency: false, fps: false, frames: false, ..styled(BoxStyle::Verdict) };
        let View::Verdict { quiet, .. } = view(&smooth(), just_picture) else { panic!() };
        assert_eq!(quiet.as_deref(), Some("1080p · USB2 Video"));
    }

    #[test]
    fn meters_draw_lag_frames_hiccups_and_the_picture() {
        let View::Meters(meters) = view(&hiccups(), styled(BoxStyle::Meters)) else { panic!() };
        assert_eq!(meters.len(), 4);
        // Three 60 Hz frames are 50 ms: 11.4 ms fills just under a quarter.
        let Meter::Lag { fill, value } = &meters[0] else { panic!("Lag first") };
        assert!((fill - 11.4 / 50.0).abs() < 1e-4, "{fill}");
        assert_eq!(value, "11 ms");
        let Meter::Frames { fill, value } = &meters[1] else { panic!("Frames second") };
        assert!((fill - 59.94 / 60.0).abs() < 1e-4, "{fill}");
        assert_eq!(value, "60 fps");
        let Meter::Hiccups { marks, value, tone } = &meters[2] else { panic!("Hiccups third") };
        assert_eq!((value.as_str(), *tone), ("9 skipped · 4 late", Tone::Warn));
        assert_eq!((marks[3], marks[20], marks[0]), (Mark::Late, Mark::Skipped, Mark::Clear));
        assert_eq!(meters[3], Meter::Picture("1080p60 · USB2 Video".into()));

        let View::Meters(smooth) = view(&smooth(), styled(BoxStyle::Meters)) else { panic!() };
        assert_eq!(smooth[2], Meter::Hiccups { marks: [Mark::Clear; CELLS], value: "none".into(), tone: Tone::Dim });
        let slow = Reading { summary: Some(Summary { capture_to_screen: Some((80.0, 90.0)), ..self::smooth().summary.unwrap() }), ..self::smooth() };
        let View::Meters(slow) = view(&slow, styled(BoxStyle::Meters)) else { panic!() };
        assert!(matches!(&slow[0], Meter::Lag { fill, .. } if *fill == 1.0), "a full bar past three frames");

        let View::Meters(meters) = view(&hiccups(), only_frame_rate(BoxStyle::Meters)) else { panic!() };
        assert_eq!(meters.len(), 1, "Shows drops the other rows");
        assert!(matches!(meters[0], Meter::Frames { .. }));
    }

    #[test]
    fn table_lists_everything_with_launch_to_picture_last() {
        let View::Table { rows, footer } = view(&smooth(), styled(BoxStyle::Table)) else { panic!() };
        let row = |label, value: &str, more: Option<&str>, sub, tone| Row { label, value: value.into(), more: more.map(Into::into), sub, tone };
        assert_eq!(
            rows,
            vec![
                row("Lag", "11 ms", Some("· up to 16"), false, Tone::Text),
                row("from xReveal", "4 ms", Some("· up to 6"), true, Tone::Text),
                row("Frame rate", "60 fps", None, false, Tone::Text),
                row("Hiccups", "none", Some("· last min"), false, Tone::Text),
                row("Picture", "1080p60 · USB2 Video", None, false, Tone::Text),
            ]
        );
        assert_eq!(footer, Some(("Started in", "0.48 s".into())));

        let View::Table { rows, .. } = view(&hiccups(), styled(BoxStyle::Table)) else { panic!() };
        assert_eq!(rows[3], row("Hiccups", "9 skipped · 4 late", Some("· last min"), false, Tone::Warn));

        // After a wait for Camera access, timed from the grant (#113).
        let after_access = Reading { to_picture: crate::video::time_to_picture(Some(Duration::from_millis(9000)), Some(Duration::from_millis(8500))), ..smooth() };
        let View::Table { footer, .. } = view(&after_access, styled(BoxStyle::Table)) else { panic!() };
        assert_eq!(footer, Some(("access → picture", "0.50 s".into())));

        let View::Table { rows, footer } = view(&smooth(), only_frame_rate(BoxStyle::Table)) else { panic!() };
        assert_eq!(rows, vec![row("Frame rate", "60 fps", None, false, Tone::Text)], "Shows drops the other rows");
        assert!(footer.is_some(), "the footer isn't one of the Shows items");
    }

    #[test]
    fn launch_to_picture_shows_only_in_table() {
        for style in [BoxStyle::OneLine, BoxStyle::Verdict, BoxStyle::Meters] {
            let text = format!("{:?}", view(&smooth(), styled(style)));
            assert!(!text.contains("0.48") && !text.contains("Started"), "{style:?}: {text}");
        }
    }

    #[test]
    fn no_pixel_format_no_estimate_mark_and_whole_numbers() {
        for style in BoxStyle::ALL {
            let text = format!("{:?}", view(&smooth(), styled(style)));
            assert!(!text.contains('≈'), "{style:?}: {text}");
            assert!(!text.contains("420v") && !text.contains("NV12"), "{style:?}: {text}");
            assert!(!text.contains("11.4") && !text.contains("59.9"), "{style:?}: whole ms and fps: {text}");
        }
        let uhd = Reading { picture: Some(Picture { device: "4K X".into(), format: VideoFormat { width: 3840, height: 2160, fps: 59.94 } }), ..smooth() };
        let View::Table { rows, .. } = view(&uhd, styled(BoxStyle::Table)) else { panic!() };
        assert_eq!(rows[4].value, "4K60 · 4K X");
    }

    #[test]
    fn every_style_waits_for_the_picture() {
        let before = Reading { summary: None, picture: None, ..smooth() };
        let no_timings = Reading { summary: Some(Summary::default()), ..smooth() };
        for reading in [before, no_timings] {
            for style in BoxStyle::ALL {
                assert_eq!(view(&reading, styled(style)), View::Waiting { dot: style == BoxStyle::Verdict }, "{style:?}");
            }
        }
    }

    #[test]
    fn frame_generation_reads_game_frame_rate_to_shown() {
        // A 30 fps game at 1080p50 shown at 180: the lag already counts the hold (the pipeline
        // times each real frame to when its own moment is on screen), and only new frames count.
        let on = Reading {
            summary: Some(Summary { capture_to_screen: Some((52.3, 61.0)), fps: Some(29.97), ..smooth().summary.unwrap() }),
            picture: Some(Picture { device: "USB2 Video".into(), format: VideoFormat { width: 1920, height: 1080, fps: 50.0 } }),
            frame_generation: Some((30.0, 179.6)),
            ..smooth()
        };
        let View::OneLine { segments, .. } = view(&on, StatsBox::default()) else { panic!() };
        assert_eq!(one_line_text(&segments), "52 ms lag · 30 → 180 fps · no hiccups · 1080p50");
        let View::Verdict { quiet, .. } = view(&on, styled(BoxStyle::Verdict)) else { panic!() };
        assert_eq!(quiet.as_deref(), Some("30 → 180 fps · 1080p · USB2 Video"));
        let View::Meters(meters) = view(&on, styled(BoxStyle::Meters)) else { panic!() };
        assert_eq!(meters[1], Meter::Frames { fill: 1.0, value: "30 → 180 fps".into() }, "the screen's refresh is filled");
        let View::Table { rows, .. } = view(&on, styled(BoxStyle::Table)) else { panic!() };
        assert_eq!(rows[2].value, "30 → 180 fps");
        // Off, or On before the lock: the frame rate counts captured frames as before.
        let View::OneLine { segments, .. } = view(&smooth(), StatsBox::default()) else { panic!() };
        assert_eq!(segments[1].value, "60");
    }

    #[test]
    fn a_missing_number_reads_as_a_dash() {
        let first_frame = Reading { summary: Some(Summary { fps: None, arrival_to_screen: None, ..smooth().summary.unwrap() }), picture: None, ..smooth() };
        let View::OneLine { segments, .. } = view(&first_frame, StatsBox::default()) else { panic!() };
        assert_eq!(one_line_text(&segments), "11 ms lag · – fps · no hiccups · –");
        let View::Table { rows, .. } = view(&first_frame, styled(BoxStyle::Table)) else { panic!() };
        assert_eq!((rows[1].value.as_str(), rows[1].more.as_deref()), ("–", None));
    }
}
