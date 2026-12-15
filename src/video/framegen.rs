//! Frame generation's rules (docs/spec/v1.md §3.3, #265): which captures are Repeated frames, the
//! cadence lock that gives the Game frame rate, the fixed hold per lock, the picture-delay stage
//! it shares with Buffering and the A/V sync offset, each refresh's phase, when there's nothing to
//! add, and what each reset does. Plain numbers only: the GPU side lives with each platform's
//! renderer (ADR 0003).
//!
//! Every time is in seconds on the host clock, like `video::timing`.

use std::collections::VecDeque;

pub mod schedule;

/// The rates a game can lock to, lowest first. A rate equal to the capture rate always fits, so it
/// isn't one of these: when none of them fits, the lock is the capture rate.
pub const STANDARD_RATES: [f64; 6] = [24.0, 25.0, 30.0, 48.0, 50.0, 60.0];
/// How far back the cadence lock looks.
pub const LOCK_WINDOW: f64 = 2.5;
/// The share of new frames a rate's capture pattern must hold.
pub const LOCK_FIT: f64 = 0.95;
/// A gap between captures this many times the usual one is a stall.
const STALL: f64 = 2.5;
/// Enough new frames to tell a rate: this share of what the rate makes in the window.
const ENOUGH: f64 = 0.8;
/// A rate makes at most its own count of new frames; this much over it allows for the window's
/// edges.
const TOO_MANY: f64 = 1.03;

/// The coarse luma grid the repeat test compares (columns, rows).
pub const GRID: (usize, usize) = (96, 54);
/// A capture is a Repeated frame when its mean luma change from the last new frame is below this
/// (8-bit levels). On the Reference card repeats reach 0.90 and new frames go down to 0.88
/// (§3.3), so the margin is thin; checked on more games by hand.
pub const REPEAT_MEAN: f64 = 0.9;
/// …and fewer than this share of the grid changed by [`BIG_CHANGE`] levels or more (a small thing
/// moving over a still picture is new).
pub const REPEAT_BIG_SHARE: f64 = 0.01;
pub const BIG_CHANGE: u8 = 6;

/// The safety added to the hold, on top of the late new frames' spread.
const HOLD_SAFETY: f64 = 0.001;
/// How late a new frame can come, against the typical one, and still be on time: the 95th
/// percentile of the lags. A 30 fps game in a 50 fps capture lands new frames 0, 6.7 and 13.3 ms
/// after their moments in turn, so a third of them are the latest; the 90th percentile happened
/// to cover them and a slightly different lock didn't, and those frames were shown late (#265).
const LATE: f64 = 0.95;
/// How much later than that a new frame can come and still be on time, at the least. The
/// Reference card now and then delivers a frame about 7 ms later than usual (every 5–20 s at
/// 1080p50, #287), too rarely for a second's lags to show it. The refresh a new frame waits for,
/// plus the safety, covers that at 60 or 120 Hz; at 180 Hz it's 6.6 ms, and those frames came in
/// just after the refresh that wanted them and were counted late.
const LATE_ROOM: f64 = 0.0085;
/// How long the lags are measured on the locked clock before the hold is set.
pub const SETTLE: f64 = 1.0;
/// A game this close to the refresh already fills it.
const FILLS_WITHIN: f64 = 1.0;

/// Luma at the middle of each cell of a [`GRID`] over a `width`×`height` picture; `luma(x, y)`
/// reads one pixel.
pub fn luma_grid(width: usize, height: usize, luma: impl Fn(usize, usize) -> u8) -> Vec<u8> {
    let (columns, rows) = GRID;
    (0..rows)
        .flat_map(|row| (0..columns).map(move |column| (column, row)))
        .map(|(column, row)| luma((2 * column + 1) * width / (2 * columns), (2 * row + 1) * height / (2 * rows)))
        .collect()
}

/// How much one grid differs from another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    /// Mean |a − b|, in 8-bit levels.
    pub mean: f64,
    /// The share of samples that moved by [`BIG_CHANGE`] or more.
    pub big: f64,
}

/// The change from `before` to `after`; `None` when they aren't the same grid.
pub fn change(before: &[u8], after: &[u8]) -> Option<Change> {
    if before.len() != after.len() || before.is_empty() {
        return None;
    }
    let (sum, big) = before.iter().zip(after).fold((0u64, 0u64), |(sum, big), (a, b)| {
        let d = a.abs_diff(*b);
        (sum + d as u64, big + (d >= BIG_CHANGE) as u64)
    });
    let n = before.len() as f64;
    Some(Change { mean: sum as f64 / n, big: big as f64 / n })
}

/// Whether a capture that changed this much from the last new frame is a Repeated frame: the same
/// game picture plus the card's compression noise.
pub fn is_repeat(change: Change) -> bool {
    change.mean < REPEAT_MEAN && change.big < REPEAT_BIG_SHARE
}

/// What the cadence makes of the last [`LOCK_WINDOW`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    /// The Game frame rate is this.
    Lock(f64),
    /// Not enough to tell (a still scene, or too soon): the last lock stays.
    Keep,
}

/// The share of `slots` (each new frame's capture number) that land where a `q`-to-one pattern
/// starts a new game frame, at its best phase.
fn fit(slots: &[f64], q: f64) -> f64 {
    if slots.is_empty() {
        return 0.0;
    }
    (0..50)
        .map(|j| {
            let phase = j as f64 / 50.0;
            slots.iter().filter(|k| ((*k * q + phase).floor() - ((*k - 1.0) * q + phase).floor()) >= 1.0).count()
        })
        .max()
        .unwrap_or(0) as f64
        / slots.len() as f64
}

/// The Game frame rate from where new frames land among the captures (§3.3): the lowest standard
/// rate whose capture pattern holds [`LOCK_FIT`] of the new frames, judged only with enough new
/// frames to tell. When enough came and no rate fits, the capture rate. `captures` are every
/// capture's time and `news` the new frames' times, both oldest first and within the window.
pub fn judge(captures: &[f64], news: &[f64]) -> Verdict {
    let (Some(&first), Some(&last)) = (captures.first(), captures.last()) else { return Verdict::Keep };
    if captures.len() < 20 || last - first < LOCK_WINDOW * 0.95 {
        return Verdict::Keep;
    }
    // A stall (the card or the console held frames back for a moment) says nothing about the
    // game's cadence: it threw the captures' spacing off and locked to "29 fps" for a few
    // seconds, with a second of no generation each way (#265). Keep the lock until it's out of
    // the window.
    let mut gaps: Vec<f64> = captures.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let typical = gaps[gaps.len() / 2];
    if gaps.last().is_some_and(|g| *g > STALL * typical) {
        return Verdict::Keep;
    }
    let interval = (last - first) / (captures.len() - 1) as f64;
    let capture_rate = 1.0 / interval;
    let span = last - first + interval;
    let slots: Vec<f64> = news.iter().filter(|t| **t >= first - interval / 2.0).map(|t| ((t - first) / interval).round()).collect();
    let count = slots.len() as f64;
    let mut sparse_fit = false;
    for rate in STANDARD_RATES {
        if rate >= capture_rate - 1.5 {
            break;
        }
        if count > rate * span * TOO_MANY {
            continue; // more new frames than this rate can make
        }
        if fit(&slots, rate / capture_rate) >= LOCK_FIT {
            if count >= ENOUGH * rate * span {
                return Verdict::Lock(rate);
            }
            sparse_fit = true;
        }
    }
    if sparse_fit || count < ENOUGH * STANDARD_RATES[0] * span {
        // A still scene: "no change" is nothing to interpolate, not a slower game.
        return Verdict::Keep;
    }
    // An unsteady game, or one as fast as the capture: every capture counts as new.
    Verdict::Lock(capture_rate)
}

/// The cadence lock over the captures as they come.
#[derive(Debug, Default)]
pub struct Cadence {
    captures: VecDeque<f64>,
    news: VecDeque<f64>,
    rate: Option<f64>,
    capture_rate: Option<f64>,
}

impl Cadence {
    /// Takes in one capture at `at`, `new` or repeated. Returns the rate when it locks to a
    /// different one (the first lock included).
    pub fn capture(&mut self, at: f64, new: bool) -> Option<f64> {
        self.captures.push_back(at);
        if new {
            self.news.push_back(at);
        }
        for times in [&mut self.captures, &mut self.news] {
            while times.front().is_some_and(|t| *t < at - LOCK_WINDOW) {
                times.pop_front();
            }
        }
        if !new {
            return None;
        }
        let captures = self.captures.make_contiguous();
        if let (Some(first), Some(last)) = (captures.first(), captures.last())
            && captures.len() > 1
        {
            self.capture_rate = Some((captures.len() - 1) as f64 / (last - first));
        }
        let Verdict::Lock(rate) = judge(self.captures.make_contiguous(), self.news.make_contiguous()) else { return None };
        let changed = self.rate.is_none_or(|old| (old - rate).abs() > 0.5);
        if changed {
            self.rate = Some(rate);
        }
        changed.then_some(rate)
    }

    /// The Game frame rate, once locked.
    pub fn rate(&self) -> Option<f64> {
        self.rate
    }

    /// The capture rate over the window, once there are two captures.
    pub fn capture_rate(&self) -> Option<f64> {
        self.capture_rate
    }

    /// Locked at the capture rate: every capture counts as new, and repeats show as with it Off.
    pub fn every_capture(&self) -> bool {
        matches!((self.rate, self.capture_rate), (Some(rate), Some(capture)) if (rate - capture).abs() < 1.5)
    }

    /// Forgets everything: the next lock starts from nothing.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The new frames' own clock: each new frame's moment, evened out from its capture time. A
/// 30 fps game in a 50 fps capture lands 40, 40 and 20 ms apart; its moments are 33.3 ms apart.
#[derive(Debug, Default)]
pub struct GameClock {
    last: Option<(f64, f64)>,
    intervals: VecDeque<f64>,
}

impl GameClock {
    /// How far apart new frames are: the locked rate's interval, else the recent mean.
    pub fn interval(&self, rate: Option<f64>) -> f64 {
        match rate {
            Some(rate) => 1.0 / rate,
            None if self.intervals.is_empty() => 1.0 / 60.0,
            None => self.intervals.iter().sum::<f64>() / self.intervals.len() as f64,
        }
    }

    /// The moment of a new frame captured at `capture`.
    pub fn new_frame(&mut self, capture: f64, rate: Option<f64>) -> f64 {
        if let Some((last_capture, _)) = self.last {
            let raw = capture - last_capture;
            if raw > 0.0 && raw < 0.2 {
                self.intervals.push_back(raw);
                while self.intervals.len() > 32 {
                    self.intervals.pop_front();
                }
            }
        }
        let interval = self.interval(rate);
        let moment = match self.last {
            Some((last_capture, last_moment)) => {
                let predicted = last_moment + interval * ((capture - last_capture) / interval).round().max(1.0);
                // Far off (after a stall): start again from the capture; else follow it gently.
                if (capture - predicted).abs() > interval * 0.5 { capture } else { predicted + 0.05 * (capture - predicted) }
            }
            None => capture,
        };
        self.last = Some((capture, moment));
        moment
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// How long Frame generation holds the picture, fixed per lock (§3.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hold {
    /// How long the picture is held: one game frame plus a margin for new frames that come in
    /// later than usual, and the refresh a new frame waits for before it's taken in.
    pub added: f64,
    /// What Frame generation adds to the lag, compared with it Off: the hold, plus the refresh
    /// each generated frame waits after the moment it draws before it reaches the screen (Off
    /// shows a frame on the next refresh after it arrives). The hint, the performance box and
    /// the sound delay say this; measured on the Windows PC as 44.6 ms at 30 fps on 180 Hz,
    /// against a hold of 39.7 ms (#265).
    pub lag: f64,
    /// How far behind a new frame's moment it typically comes in: what Off has too.
    pub typical: f64,
}

impl Hold {
    /// The hold for a lock at `rate` on a screen refreshing every `refresh_period`, from `lags`
    /// (each recent new frame's arrival minus its moment).
    pub fn for_lock(rate: f64, lags: &[f64], refresh_period: f64) -> Hold {
        let mut lags: Vec<f64> = lags.iter().copied().filter(|l| l.is_finite()).collect();
        lags.sort_by(f64::total_cmp);
        let at = |p: f64| if lags.is_empty() { 0.0 } else { lags[((lags.len() - 1) as f64 * p).round() as usize] };
        let (typical, late) = (at(0.5), at(LATE));
        let added = 1.0 / rate + (late - typical).max(0.0) + (refresh_period + HOLD_SAFETY).max(LATE_ROOM);
        Hold { added, lag: added + refresh_period, typical }
    }

    /// How far each refresh's moment trails the host clock, given what the picture-delay stage
    /// holds (see [`stage`]): the typical arrival, then the hold.
    pub fn behind(&self, picture: f64) -> f64 {
        self.typical + picture
    }
}

/// The picture-delay stage while Frame generation holds the picture (§3.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stage {
    /// How much later than with it Off the picture shows.
    pub picture: f64,
    /// How much the sound is delayed, the person's own positive offset included.
    pub sound: f64,
}

/// The picture is held by the larger of Frame generation's hold (`added`) and Buffering's
/// (`buffering`, seconds), plus a negative A/V sync offset. The sound is delayed by what Frame
/// generation adds beyond Buffering (Buffering alone never delays the sound), plus a positive
/// offset.
pub fn stage(added: f64, buffering: f64, offset_ms: i32) -> Stage {
    let held = added.max(buffering);
    Stage { picture: held + (-offset_ms).max(0) as f64 / 1000.0, sound: held - buffering + offset_ms.max(0) as f64 / 1000.0 }
}

/// Where a refresh whose moment is `moment` falls between the new frames A (at `a`) and B (at
/// `b`): 0 is A, 1 is B. After a still stretch A is old; the picture stood still until about one
/// game frame before B, so A counts from there.
pub fn phase(moment: f64, a: f64, b: f64, interval: f64) -> f64 {
    let a = a.max(b - interval);
    let span = b - a;
    if span <= 0.0 { 1.0 } else { ((moment - a) / span).clamp(0.0, 1.0) }
}

/// The game already fills the screen's refresh: there's nothing to add.
pub fn nothing_to_add(game_rate: f64, refresh: f64) -> bool {
    game_rate >= refresh - FILLS_WITHIN
}

/// Which refreshes show a new picture when a Target below the refresh is set: spread as evenly
/// as whole refreshes allow (60 on 180 Hz: every third; 100 on 180 Hz: every second or third).
#[derive(Debug, Default)]
pub struct Pace {
    owed: f64,
}

impl Pace {
    /// One refresh: whether it shows a new picture. With no target, or one at or above the
    /// refresh, every refresh does.
    pub fn tick(&mut self, target: Option<f64>, refresh_hz: f64) -> bool {
        match target {
            Some(target) if target > 0.0 && target < refresh_hz - 0.5 => {
                self.owed += target / refresh_hz;
                let due = self.owed >= 1.0 - 1e-9;
                if due {
                    self.owed -= 1.0;
                }
                due
            }
            _ => {
                self.owed = 0.0;
                true
            }
        }
    }
}

/// What the Target row warns about: a target the screen can't show, or one it can only show
/// unevenly.
pub fn target_warning(target: u32, refresh_hz: f64) -> Option<String> {
    let refresh = refresh_hz.round();
    let target = target as f64;
    if target > refresh {
        Some(format!("Above your screen's {refresh} Hz refresh: it shows at most {refresh} fps."))
    } else if (refresh / target).fract().abs() > 1e-6 {
        Some(format!("{target} doesn't divide your screen's {refresh} Hz, so pictures stay up for uneven times and motion judders a little."))
    } else {
        None
    }
}

/// What Frame generation is doing, for the hint and the performance box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Off,
    /// On, before the cadence first locks: frames show as with it Off.
    Finding,
    /// On and locked: `game` → `shown` fps, adding `added` seconds of lag.
    Generating { game: f64, shown: f64, added: f64 },
    /// On, but the game already fills the refresh: frames show as with it Off.
    NothingToAdd { game: f64, by_target: bool },
}

impl State {
    /// The sound delay Frame generation asks for, in whole ms, given Buffering's hold in seconds:
    /// only while it holds the picture, and only what it adds beyond Buffering.
    pub fn sound_delay_ms(&self, buffering: f64) -> u32 {
        match self {
            State::Generating { added, .. } => (stage(*added, buffering, 0).sound * 1000.0).round() as u32,
            _ => 0,
        }
    }

    /// The frame rate for the performance box while On and locked: Game frame rate → shown.
    pub fn rates(&self) -> Option<(f64, f64)> {
        match self {
            State::Generating { game, shown, .. } => Some((*game, *shown)),
            _ => None,
        }
    }
}

/// The hint's second line (§2.3), following the state.
pub fn hint_line(state: State) -> Option<String> {
    match state {
        State::Off => None,
        State::Finding => Some("Finding the game's frame rate…".into()),
        State::Generating { game, shown, added } => {
            Some(format!("Now {} → {} fps, adding {} ms.", game.round(), shown.round(), (added * 1000.0).round()))
        }
        State::NothingToAdd { game, by_target: false } => Some(format!("Your game already runs at {} fps, your screen's refresh, so there's nothing to add.", game.round())),
        State::NothingToAdd { game, by_target: true } => Some(format!("Your game already runs at {} fps, your Target, so there's nothing to add.", game.round())),
    }
}

/// Something that happens to the picture while Frame generation is On (§3.3's resets table). Every
/// row is here, though the video thread only acts on the ones that do something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Event {
    /// The Video format or the Source changed.
    NewFormat,
    NoSignal,
    Unplugged,
    SceneCut,
    StillScene,
    /// The monitor or its refresh changed.
    NewRefresh,
    Minimised,
    /// The drawer opened (Windows draws it in a window of its own).
    DrawerOpen,
}

/// What an [`Event`] does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reset {
    /// A and B and the motion field go.
    pub drop_history: bool,
    /// The cadence locks again from nothing (real frames show until it does).
    pub lock_again: bool,
    /// What stays on screen is the last real frame, never a generated one.
    pub last_real_frame: bool,
    /// Generation pauses until it's over.
    pub pause: bool,
}

pub fn reset_for(event: Event) -> Reset {
    let none = Reset::default();
    match event {
        Event::NewFormat => Reset { drop_history: true, lock_again: true, ..none },
        Event::NoSignal => Reset { drop_history: true, ..none },
        Event::Unplugged => Reset { drop_history: true, last_real_frame: true, ..none },
        // The cut guard shows A, then B; a still scene keeps the lock and the picture holds; a new
        // refresh only retargets; the drawer's slower present path is accepted (§3.5).
        Event::SceneCut | Event::StillScene | Event::NewRefresh | Event::DrawerOpen => none,
        Event::Minimised => Reset { pause: true, ..none },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Capture times at `capture_rate` for `seconds`, and which of them are new for a game at
    /// `game_rate` (a new game frame is caught by the first capture at or after it).
    fn pattern(capture_rate: f64, game_rate: f64, seconds: f64) -> Vec<(f64, bool)> {
        let n = (capture_rate * seconds) as usize;
        let mut last_game = -1i64;
        (0..n)
            .map(|i| {
                let t = 1.0 + i as f64 / capture_rate;
                let game = ((i as f64 / capture_rate) * game_rate + 1e-9).floor() as i64;
                let new = game != last_game;
                last_game = game;
                (t, new)
            })
            .collect()
    }

    fn lock_of(captures: &[(f64, bool)]) -> Option<f64> {
        let mut cadence = Cadence::default();
        for (t, new) in captures {
            cadence.capture(*t, *new);
        }
        cadence.rate()
    }

    #[test]
    fn locks_to_the_games_rate_from_where_new_frames_land() {
        assert_eq!(lock_of(&pattern(60.0, 30.0, 3.0)), Some(30.0), "30 in 60: every other capture");
        assert_eq!(lock_of(&pattern(50.0, 30.0, 3.0)), Some(30.0), "30 in 50: 3 captures in 5");
        assert_eq!(lock_of(&pattern(50.0, 25.0, 3.0)), Some(25.0));
        assert_eq!(lock_of(&pattern(60.0, 24.0, 3.0)), Some(24.0));
        assert_eq!(lock_of(&pattern(60.0, 48.0, 3.0)), Some(48.0));
    }

    #[test]
    fn a_game_as_fast_as_the_capture_locks_at_the_capture_rate() {
        // A 60 fps game at 1080p50: every capture is new (one game frame in six never arrives).
        let rate = lock_of(&pattern(50.0, 60.0, 3.0)).expect("locked");
        assert!((rate - 50.0).abs() < 0.1, "{rate}");
        let rate = lock_of(&pattern(60.0, 60.0, 3.0)).expect("locked");
        assert!((rate - 60.0).abs() < 0.1, "{rate}");
    }

    #[test]
    fn nothing_locks_before_the_window_has_filled() {
        assert_eq!(lock_of(&pattern(60.0, 30.0, 1.0)), None);
    }

    #[test]
    fn a_still_scene_keeps_the_lock() {
        let mut cadence = Cadence::default();
        for (t, new) in pattern(60.0, 30.0, 3.0) {
            cadence.capture(t, new);
        }
        assert_eq!(cadence.rate(), Some(30.0));
        // Ten seconds of a still picture, then a scene where only some frames change.
        for (i, (t, new)) in pattern(60.0, 30.0, 13.0).into_iter().enumerate().skip(180) {
            let new = if i < 780 { false } else { new && i % 3 != 0 };
            assert_eq!(cadence.capture(t, new), None, "no new lock at {t:.2}");
        }
        assert_eq!(cadence.rate(), Some(30.0), "a still scene is nothing to interpolate, not a slower game");
    }

    #[test]
    fn a_pattern_change_locks_again() {
        // Menus at 60, then gameplay at 30.
        let mut cadence = Cadence::default();
        let menus = pattern(60.0, 60.0, 3.0);
        for (t, new) in &menus {
            cadence.capture(*t, *new);
        }
        assert!((cadence.rate().unwrap() - 60.0).abs() < 0.1);
        let mut relocked = None;
        for (t, new) in pattern(60.0, 30.0, 4.0).into_iter().map(|(t, new)| (t + 3.0, new)) {
            if let Some(rate) = cadence.capture(t, new) {
                relocked = Some(rate);
            }
        }
        assert_eq!(relocked, Some(30.0));
        assert_eq!(cadence.rate(), Some(30.0));
    }

    #[test]
    fn an_unsteady_game_locks_at_the_capture_rate() {
        // About 40 fps with no steady pattern: new frames on 2 or 3 of every 4 captures, unevenly.
        let mut seed = 7u32;
        let captures: Vec<(f64, bool)> = (0..180)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (1.0 + i as f64 / 60.0, !(seed >> 16).is_multiple_of(3))
            })
            .collect();
        let mut cadence = Cadence::default();
        for (t, new) in &captures {
            cadence.capture(*t, *new);
        }
        let rate = cadence.rate().expect("locked");
        assert!((rate - 60.0).abs() < 0.1, "{rate}");
        assert!(cadence.every_capture(), "every capture counts as new");
    }

    #[test]
    fn repeats_are_told_from_new_frames_by_their_mean_change() {
        let before = vec![100u8; 96 * 54];
        let mut noise = before.clone();
        for (i, v) in noise.iter_mut().enumerate() {
            *v = v.wrapping_add((i % 3) as u8); // 0, 1, 2: a mean of 1 level
        }
        let c = change(&before, &noise).unwrap();
        assert!((c.mean - 1.0).abs() < 0.01);
        assert!(!is_repeat(c), "a mean change of 1.0 level is a new frame");
        let quiet: Vec<u8> = before.iter().enumerate().map(|(i, v)| v + (i % 5 == 0) as u8 * 4).collect();
        let c = change(&before, &quiet).unwrap();
        assert!((c.mean - 0.8).abs() < 0.01);
        assert!(is_repeat(c), "0.8 levels of compression noise is a Repeated frame");
        // A small thing moving over a still picture is new, though the mean barely moves.
        let mut moved = before.clone();
        for v in moved.iter_mut().take(60) {
            *v += 10;
        }
        let c = change(&before, &moved).unwrap();
        assert!(c.mean < REPEAT_MEAN);
        assert!(!is_repeat(c));
        assert_eq!(change(&before, &before[1..]), None, "a different grid can't be compared");
        assert!(is_repeat(Change { mean: 0.89, big: 0.0 }));
        assert!(!is_repeat(Change { mean: 0.9, big: 0.0 }), "the threshold itself is new");
    }

    #[test]
    fn the_grid_samples_each_cells_middle() {
        let grid = luma_grid(1920, 1080, |x, y| ((x / 20) as u8).wrapping_add((y / 20) as u8));
        assert_eq!(grid.len(), 96 * 54);
        assert_eq!(grid[0], 0, "(10, 10)");
        assert_eq!(grid[1], 1, "(30, 10)");
        assert_eq!(grid[96], 1, "(10, 30)");
    }

    #[test]
    fn the_hold_is_one_game_frame_plus_a_margin() {
        // New frames come in 4–12 ms after their moment; the margin covers the late ones.
        let lags: Vec<f64> = (0..60).map(|i| 0.004 + 0.008 * (i % 10) as f64 / 9.0).collect();
        let refresh = 1.0 / 180.0;
        let at_30 = Hold::for_lock(30.0, &lags, refresh);
        let at_50 = Hold::for_lock(50.0, &lags, refresh);
        assert!((at_30.added - at_50.added - (1.0 / 30.0 - 1.0 / 50.0)).abs() < 1e-9, "the same margin, a longer frame");
        // Past the frame: the spread of late frames, then room for a rarer late one. On a 180 Hz
        // screen that's more than a refresh and the safety (#287).
        let spread = at_50.added - 0.02 - LATE_ROOM;
        assert!(spread > 0.003 && spread < 0.005, "the spread of late frames: {spread}");
        // On a 60 Hz screen the refresh and the safety already leave more than that room.
        let at_60_hz = Hold::for_lock(50.0, &lags, 1.0 / 60.0);
        assert!((at_60_hz.added - 0.02 - spread - (1.0 / 60.0 + HOLD_SAFETY)).abs() < 1e-9, "{at_60_hz:?}");
        assert!((at_30.typical - 0.008).abs() < 0.001);
        // The lag it adds is the hold plus the refresh a generated frame waits to reach the screen.
        assert!((at_30.lag - at_30.added - refresh).abs() < 1e-9);
        // With the Reference card's steady arrivals: about +47 ms at 30 fps content on the 180 Hz
        // screen and about +34 ms at 50 (§3.3, §4). Before the room for a late delivery they were
        // +45 (measured: +44.6) and +32.
        let steady: Vec<f64> = (0..60).map(|i| 0.008 + 0.0003 * (i % 2) as f64).collect();
        let (steady_30, steady_50) = (Hold::for_lock(30.0, &steady, refresh), Hold::for_lock(50.0, &steady, refresh));
        assert!((steady_30.lag * 1000.0 - 47.0).abs() < 1.5, "{}", steady_30.lag);
        assert!((steady_50.lag * 1000.0 - 34.0).abs() < 1.5, "{}", steady_50.lag);
        // The refresh's moment trails by the typical arrival, then the hold.
        assert!((at_30.behind(at_30.added) - (at_30.typical + at_30.added)).abs() < 1e-9);
        // With nothing measured yet, a game frame and the room for a late one.
        assert!((Hold::for_lock(30.0, &[], refresh).added - (1.0 / 30.0 + LATE_ROOM)).abs() < 1e-9);
        // A 30 fps game in a 50 fps capture: new frames land 0, 6.7 and 13.3 ms after their
        // moments in turn, plus jitter. The latest must still be on time.
        let pattern: Vec<f64> = (0..30).map(|i| 0.017 + [0.0, 0.0067, 0.0133][i % 3] + 0.0002 * (i % 5) as f64).collect();
        let hold = Hold::for_lock(30.0, &pattern, refresh);
        let latest = pattern.iter().copied().fold(0.0, f64::max);
        assert!(hold.added - 1.0 / 30.0 - refresh >= latest - hold.typical, "{hold:?}");
    }

    #[test]
    fn the_picture_delay_stage_shares_one_hold() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // Frame generation alone: the picture and the sound wait the same.
        let s = stage(0.045, 0.0, 0);
        assert!(close(s.picture, 0.045) && close(s.sound, 0.045));
        // Buffering 2 frames at 50 (40 ms) under the hold: the picture waits for the hold only,
        // and the sound for what the hold adds beyond Buffering.
        let s = stage(0.045, 0.040, 0);
        assert!(close(s.picture, 0.045) && close(s.sound, 0.005), "{s:?}");
        // Buffering more than the hold: Buffering wins, and never delays the sound.
        let s = stage(0.026, 0.040, 0);
        assert!(close(s.picture, 0.040) && close(s.sound, 0.0), "{s:?}");
        // A negative offset adds to the picture; a positive one to the sound.
        let s = stage(0.045, 0.0, -30);
        assert!(close(s.picture, 0.075) && close(s.sound, 0.045), "{s:?}");
        let s = stage(0.045, 0.0, 20);
        assert!(close(s.picture, 0.045) && close(s.sound, 0.065), "{s:?}");
    }

    #[test]
    fn the_sound_delay_follows_the_lock_only() {
        let generating = State::Generating { game: 30.0, shown: 180.0, added: 0.0452 };
        assert_eq!(generating.sound_delay_ms(0.0), 45);
        assert_eq!(generating.sound_delay_ms(0.040), 5, "only what it adds beyond Buffering");
        assert_eq!(State::Finding.sound_delay_ms(0.0), 0, "before the lock, frames show as with it Off");
        assert_eq!(State::NothingToAdd { game: 120.0, by_target: false }.sound_delay_ms(0.0), 0);
        assert_eq!(State::Off.sound_delay_ms(0.0), 0);
    }

    #[test]
    fn every_refresh_gets_its_own_phase() {
        let (a, b, interval) = (1.0, 1.0 + 1.0 / 30.0, 1.0 / 30.0);
        // 30 → 180: six refreshes per game frame, each at its own true moment.
        let phases: Vec<f64> = (0..6).map(|i| phase(a + i as f64 / 180.0, a, b, interval)).collect();
        for (i, p) in phases.iter().enumerate() {
            assert!((p - i as f64 / 6.0).abs() < 1e-9, "refresh {i}: {p}");
        }
        assert_eq!(phase(a - 0.01, a, b, interval), 0.0, "before A, A");
        assert_eq!(phase(b + 0.01, a, b, interval), 1.0, "past B, B");
        // After a still stretch A is old: the picture stood still until one game frame before B.
        let old_a = 0.5;
        assert_eq!(phase(b - interval, old_a, b, interval), 0.0);
        assert!((phase(b - interval / 2.0, old_a, b, interval) - 0.5).abs() < 1e-9);
        assert_eq!(phase(b, b, b, interval), 1.0, "no span: B");
    }

    #[test]
    fn nothing_to_add_when_the_game_meets_the_refresh() {
        assert!(nothing_to_add(120.0, 120.0));
        assert!(nothing_to_add(59.94, 60.0));
        assert!(nothing_to_add(60.0, 59.0), "a 59 Hz mode is a 60 Hz screen");
        assert!(!nothing_to_add(30.0, 180.0));
        assert!(!nothing_to_add(50.0, 60.0));
    }

    #[test]
    fn the_hint_line_follows_the_state() {
        assert_eq!(hint_line(State::Off), None);
        assert_eq!(hint_line(State::Finding).as_deref(), Some("Finding the game's frame rate…"));
        assert_eq!(hint_line(State::Generating { game: 30.0, shown: 179.8, added: 0.0451 }).as_deref(), Some("Now 30 → 180 fps, adding 45 ms."));
        assert_eq!(
            hint_line(State::NothingToAdd { game: 120.0, by_target: false }).as_deref(),
            Some("Your game already runs at 120 fps, your screen's refresh, so there's nothing to add.")
        );
        assert_eq!(State::Generating { game: 30.0, shown: 180.0, added: 0.045 }.rates(), Some((30.0, 180.0)));
        assert_eq!(State::Finding.rates(), None);
    }

    #[test]
    fn resets_follow_the_table() {
        let r = reset_for(Event::NewFormat);
        assert!(r.drop_history && r.lock_again && !r.pause);
        let r = reset_for(Event::NoSignal);
        assert!(r.drop_history && !r.lock_again);
        let r = reset_for(Event::Unplugged);
        assert!(r.drop_history && r.last_real_frame && !r.lock_again);
        for event in [Event::SceneCut, Event::StillScene, Event::NewRefresh, Event::DrawerOpen] {
            assert_eq!(reset_for(event), Reset::default(), "{event:?} is not a reset");
        }
        assert_eq!(reset_for(Event::Minimised), Reset { pause: true, ..Reset::default() });
    }

    #[test]
    fn the_game_clock_evens_out_a_30_in_50_pattern() {
        let mut clock = GameClock::default();
        let captures: Vec<f64> = pattern(50.0, 30.0, 2.0).into_iter().filter(|(_, new)| *new).map(|(t, _)| t).collect();
        let moments: Vec<f64> = captures.iter().map(|c| clock.new_frame(*c, Some(30.0))).collect();
        for w in moments[20..].windows(2) {
            assert!((w[1] - w[0] - 1.0 / 30.0).abs() < 0.002, "{:.4}", w[1] - w[0]);
        }
        clock.reset();
        assert_eq!(clock.new_frame(5.0, Some(30.0)), 5.0, "a fresh clock starts from the capture");
    }

    #[test]
    fn a_target_spreads_new_pictures_evenly_over_the_refreshes() {
        let run = |target: Option<f64>, refresh: f64, n: usize| {
            let mut pace = Pace::default();
            (0..n).map(|_| pace.tick(target, refresh)).collect::<Vec<_>>()
        };
        let pattern = |v: &[bool]| v.iter().map(|b| if *b { '1' } else { '.' }).collect::<String>();
        assert_eq!(pattern(&run(Some(60.0), 180.0, 9)), "..1..1..1", "60 on 180 Hz: every third refresh");
        assert_eq!(pattern(&run(Some(90.0), 180.0, 6)), ".1.1.1");
        assert_eq!(run(Some(100.0), 180.0, 180).iter().filter(|b| **b).count(), 100, "100 a second, every second or third");
        assert!(run(None, 180.0, 5).iter().all(|b| *b), "no target: every refresh");
        assert!(run(Some(240.0), 180.0, 5).iter().all(|b| *b), "above the refresh: every refresh");
    }

    #[test]
    fn the_target_warns_above_the_refresh_and_when_uneven() {
        assert_eq!(target_warning(60, 180.0), None);
        assert_eq!(target_warning(180, 179.96), None);
        assert_eq!(target_warning(240, 180.0).as_deref(), Some("Above your screen's 180 Hz refresh: it shows at most 180 fps."));
        assert!(target_warning(100, 180.0).is_some_and(|w| w.starts_with("100 doesn't divide")));
    }

    #[test]
    fn a_stall_in_the_captures_keeps_the_lock() {
        // 30 fps captures for 2.5 s with every one new, but 120 ms with none in the middle.
        let captures: Vec<f64> = (0..76).map(|i| i as f64 / 30.0).filter(|t| !(1.2..1.32).contains(t)).collect();
        assert_eq!(judge(&captures, &captures), Verdict::Keep, "a stall isn't a slower game");
        let steady: Vec<f64> = (0..76).map(|i| i as f64 / 30.0).collect();
        assert!(matches!(judge(&steady, &steady), Verdict::Lock(rate) if (rate - 30.0).abs() < 0.5));
    }
}
