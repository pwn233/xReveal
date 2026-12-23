//! Frame generation's loop on the video thread, the part both OSes share (docs/spec/v1.md §3.3;
//! #265): which captures are new game frames and when each one's moment is, the hold, what each
//! refresh takes in and at which phase it draws, the Target's pacing, the shown rate, late frames,
//! and which real frames have reached the screen. Each OS's renderer does the GPU side around it
//! (uploading or copying a new game frame, the pre-pass, the blend, presenting) and calls in here
//! in the same order: Windows from its waitable swap chain, macOS from its display link.
//!
//! - **Before the cadence locks, or with nothing to add** (or while minimised): frames show as with
//!   it Off, on arrival through the same delay stage, while every capture is judged new or repeated
//!   and the cadence watched ([`Schedule::as_with_it_off`]).
//! - **Locked:** each refresh takes the newest capture without blocking; a new game frame waits
//!   (in planes of the renderer's own, `P`) until the refresh's moment reaches the frame before it,
//!   then becomes B ([`Schedule::refresh`]). Every refresh draws at its own phase between A and B.
//! - Each real frame is timed to when its own moment is on screen, so the lag counts the hold.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{self as rules, Cadence, GameClock, Hold, State};
use crate::video::picture::{FrameInfo, Layout};
use crate::video::slot::{FrameSlot, Taken};
use crate::video::timing::{PictureDelay, Stamps, Timed};
use crate::video::{VideoShared, lock};

/// No capture for this long is No signal, or the card going: the last real frame stays.
pub const QUIET: f64 = 0.25;
/// How many new frames' lags the hold is set from (about 2.5 s at 30).
const LAGS: usize = 75;

/// What the history and the cadence are for: the layout, the size and the frame rate (in
/// thousandths of fps). The frame rate is part of it: 1440p30 -> 1440p25 kept the 30 fps lock for
/// seconds, and new frames came in at 25 against a 30 fps clock, each one counted late (#265).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatKey {
    pub layout: Layout,
    pub width: u32,
    pub height: u32,
    pub millifps: u64,
}

impl FormatKey {
    pub fn new(layout: Layout, width: u32, height: u32, fps: f64) -> Self {
        Self { layout, width, height, millifps: (fps * 1000.0).round() as u64 }
    }
}

/// One capture, as the schedule judges it.
pub struct Capture {
    pub key: FormatKey,
    /// Its [`rules::luma_grid`], or `None` when there's no luma without decoding (MJPEG): every
    /// capture then counts as new.
    pub grid: Option<Vec<u8>>,
    pub stamps: Stamps,
}

/// A new game frame: its stamps and its moment on the game's own clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Real {
    pub stamps: Stamps,
    pub moment: f64,
}

/// A new game frame in planes of the renderer's own (`P`), waiting for its turn as B.
pub struct Waiting<P> {
    pub planes: P,
    pub info: FrameInfo,
    pub real: Real,
}

/// What one refresh does, once [`Schedule::refresh`] has decided.
pub struct Tick<P> {
    /// A new game frame that becomes B on this refresh: the renderer makes it B's planes (A's
    /// become the ones before) and runs the pre-pass. A and B in the schedule have already moved on.
    pub take_in: Option<Waiting<P>>,
    /// Where this refresh's picture falls between A and B (0 is A, 1 is B).
    pub phase: f64,
    /// The moment this refresh shows.
    pub moment: f64,
    /// Whether it moves the picture on (with a Target below the refresh, only some do).
    pub new_picture: bool,
}

/// Frame generation's timing on the video thread, while the setting is On. `P` is the renderer's
/// planes for a new game frame waiting its turn, `F` the frames the slot carries.
pub struct Schedule<P, F> {
    format: Option<FormatKey>,
    cadence: Cadence,
    clock: GameClock,
    /// The last new frame's luma grid, for the repeat test.
    grid: Option<Vec<u8>>,
    /// Each recent new frame's arrival minus its moment.
    lags: VecDeque<f64>,
    hold: Option<Hold>,
    /// New game frames taken from the slot, in planes of their own, waiting for their turn as B;
    /// and a set of planes to reuse.
    waiting: VecDeque<Waiting<P>>,
    spare: Option<P>,
    a: Option<Real>,
    b: Option<Real>,
    /// The last new game frame taken in, as B.
    info: Option<FrameInfo>,
    /// Last pair's field is there to be a candidate.
    pub field_history: bool,
    /// This pair has a motion field.
    pub flow_valid: bool,
    last_capture_at: f64,
    /// Frames shown as with it Off, held by the delay stage.
    held: PictureDelay<F>,
    /// The refresh rate it paces to (the renderer follows the screen and sets it).
    pub refresh_hz: f64,
    /// The capture time of the last real frame timed to the screen.
    timed: f64,
    /// Pictures since `counted_since`, and the shown rate from the last full second.
    presents: u32,
    counted_since: Instant,
    shown_fps: Option<f64>,
    /// A refresh reached B's moment with no new frame waiting.
    starved: bool,
    /// Which refreshes move the picture on under a Target, and the moment last shown.
    pace: rules::Pace,
    shown_moment: Option<f64>,
    /// Corrects each lock's stated lag once from what's measured on screen (macOS sets it: there
    /// a generated frame reaches the screen anywhere from half a refresh to two refreshes after
    /// its wake, as fast as the GPU finishes it, #265). Windows states the formula, which matched
    /// its measurement.
    pub measure_lag: bool,
    /// This lock's lag has been measured; the held frames timed for the last lock are to be
    /// forgotten.
    lag_measured: bool,
    forget_held: bool,
}

/// How long a lock generates before its stated lag is corrected from the measurement, in seconds
/// of new game frames.
const MEASURE_FOR: f64 = 2.0;

impl<P, F: Timed> Schedule<P, F> {
    /// A schedule starting at `now` (host seconds), pacing to 60 Hz until told the refresh.
    pub fn new(now: f64) -> Self {
        Self {
            format: None,
            cadence: Cadence::default(),
            clock: GameClock::default(),
            grid: None,
            lags: VecDeque::new(),
            hold: None,
            waiting: VecDeque::new(),
            spare: None,
            a: None,
            b: None,
            info: None,
            field_history: false,
            flow_valid: false,
            last_capture_at: now,
            held: PictureDelay::default(),
            refresh_hz: 60.0,
            timed: 0.0,
            presents: 0,
            counted_since: Instant::now(),
            shown_fps: None,
            starved: false,
            pace: rules::Pace::default(),
            shown_moment: None,
            measure_lag: false,
            lag_measured: false,
            forget_held: false,
        }
    }

    fn refresh_period(&self) -> f64 {
        1.0 / self.refresh_hz.max(1.0)
    }

    /// What it's doing: finding the cadence, generating, or nothing to add.
    pub fn state(&mut self, aim: Option<f64>) -> State {
        let Some(rate) = self.cadence.rate() else { return State::Finding };
        // With a Target, that's the rate to fill.
        let fill = aim.map_or(self.refresh_hz, |aim| aim.min(self.refresh_hz));
        if rules::nothing_to_add(rate, fill) {
            return State::NothingToAdd { game: rate, by_target: aim.is_some_and(|aim| aim < self.refresh_hz) };
        }
        // The hold is set once the lags have been measured on the locked clock for a second: the
        // ones from before the lock follow a different clock (at 1080p50 they once left the
        // margin 5 ms short, and every third game frame came in late).
        if self.hold.is_none() {
            if (self.lags.len() as f64) < rate * rules::SETTLE {
                return State::Finding;
            }
            let period = self.refresh_period();
            self.hold = Some(Hold::for_lock(rate, self.lags.make_contiguous(), period));
        }
        let hold = self.hold.expect("set above");
        // A window on a slower second screen still wakes at the main screen's rate, and the extra
        // presents never reach the screen: what's shown is at most its own refresh.
        State::Generating { game: rate, shown: self.shown_fps.map_or(fill, |shown| shown.min(fill)), added: hold.lag }
    }

    /// Works out the state for `aim` (the Target) and hands it, with the refresh it paces to, to
    /// the UI.
    pub fn publish(&mut self, shared: &VideoShared) -> State {
        if self.measure_lag {
            self.measure_the_lag(shared);
        }
        let aim = lock(&shared.framegen).target;
        let state = self.state(aim);
        let mut framegen = lock(&shared.framegen);
        framegen.state = state;
        framegen.refresh_hz = self.refresh_hz;
        state
    }

    /// Once a lock has generated for [`MEASURE_FOR`], its stated lag becomes the measured one: the
    /// share of the frames it held minus that of frames shown as with it Off. The hold itself
    /// doesn't change.
    fn measure_the_lag(&mut self, shared: &VideoShared) {
        if std::mem::take(&mut self.forget_held) {
            lock(&shared.stats).forget_held();
        }
        let (Some(rate), Some(hold)) = (self.cadence.rate(), self.hold.as_mut()) else { return };
        if self.lag_measured {
            return;
        }
        let Some(measured) = lock(&shared.stats).added_by_holding((rate * MEASURE_FOR) as usize) else { return };
        // Never less than the hold, and a measurement past a few refreshes more is something else
        // (a stall) rather than the screen.
        let lag = measured.clamp(hold.added, hold.added + 4.0 / self.refresh_hz.max(1.0));
        crate::log::info("video", format!("Frame generation adds {:.1} ms (measured; the formula said {:.1})", lag * 1000.0, hold.lag * 1000.0));
        hold.lag = lag;
        self.lag_measured = true;
    }

    /// A new lock: its hold and its lag are set afresh.
    fn relock(&mut self) {
        self.lags.clear();
        self.hold = None;
        self.lag_measured = false;
        self.forget_held = true;
    }

    /// Back to Off: whatever's held still shows, as Off would.
    pub fn leave(&mut self) -> Option<F> {
        self.held.drain().last()
    }

    fn capture_interval(&self) -> f64 {
        1.0 / self.cadence.capture_rate().filter(|r| *r > 1.0).unwrap_or(60.0)
    }

    /// The history goes (No signal, the card unplugged, a new Video format): real frames only
    /// until there's a pair again.
    pub fn drop_history(&mut self) {
        self.a = None;
        self.b = None;
        while let Some(waiting) = self.waiting.pop_front() {
            self.spare = Some(waiting.planes);
        }
        self.field_history = false;
        self.flow_valid = false;
        self.starved = false;
        self.shown_moment = None;
    }

    /// Judges one capture: new or a Repeated frame, and what it does to the cadence. Returns the
    /// moment of a capture that counts as a new game frame.
    fn judge(&mut self, capture: Capture) -> Option<f64> {
        if self.format != Some(capture.key) {
            // A new Video format or Source: the history goes and the cadence locks again.
            let reset = rules::reset_for(rules::Event::NewFormat);
            if reset.drop_history {
                self.drop_history();
            }
            if reset.lock_again {
                self.cadence.reset();
                self.clock.reset();
                self.relock();
                self.grid = None;
            }
            self.format = Some(capture.key);
        }
        let new = match (&capture.grid, &self.grid) {
            (Some(now), Some(last)) => rules::change(last, now).is_none_or(|c| !rules::is_repeat(c)),
            _ => true,
        };
        if new && capture.grid.is_some() {
            self.grid = capture.grid;
        }
        let at = capture.stamps.capture;
        if let Some(rate) = self.cadence.capture(at, new) {
            // A new lock: its hold is set from the lags measured from now on, and stays until the
            // next one.
            self.relock();
            crate::log::info("video", format!("Frame generation locked to {rate:.2} fps"));
        }
        if !(new || self.cadence.every_capture()) {
            return None;
        }
        let moment = self.clock.new_frame(at, self.cadence.rate(), self.capture_interval());
        self.lags.push_back(capture.stamps.arrival - moment);
        while self.lags.len() > LAGS {
            self.lags.pop_front();
        }
        Some(moment)
    }

    /// One step while frames show as with it Off: the newest frame on arrival, through the delay
    /// stage, judged by `capture_of` and drawn by `draw`. Returns `true` once the slot is closed.
    pub fn as_with_it_off(&mut self, slot: &FrameSlot<F>, shared: &VideoShared, now: impl Fn() -> f64, capture_of: impl Fn(&F) -> Capture, draw: impl FnOnce(&F)) -> bool {
        // Leaving generation: the pair is gone, and the next frame shows as Off would.
        if self.b.is_some() || !self.waiting.is_empty() {
            self.drop_history();
        }
        let delay = lock(&shared.delay).seconds(self.capture_interval());
        let wait = self.held.next_due(delay).map_or(Duration::from_millis(100), |due| Duration::from_secs_f64((due - now()).clamp(0.0, 0.1)));
        match slot.take_timeout(wait) {
            Taken::Frame(frame) => {
                self.last_capture_at = now();
                self.judge(capture_of(&frame));
                self.held.push(frame);
            }
            Taken::TimedOut => {}
            Taken::Closed => return true,
        }
        let (due, skipped) = self.held.take_due(now(), delay);
        if skipped > 0 {
            lock(&shared.stats).dropped(skipped);
        }
        if let Some(frame) = due {
            draw(&frame);
        }
        false
    }

    /// Nothing to generate from: no pair and nothing waiting, or no capture for [`QUIET`]. The
    /// held moment's still is cheaper than waking every refresh with nothing new to show.
    pub fn idle(&self, now: f64) -> bool {
        self.b.is_none() && self.waiting.is_empty() || self.quiet(now)
    }

    /// No capture for [`QUIET`].
    pub fn quiet(&self, now: f64) -> bool {
        now - self.last_capture_at > QUIET
    }

    /// There's a real frame on screen (B).
    pub fn has_b(&self) -> bool {
        self.b.is_some()
    }

    /// A new game frame is waiting for its turn.
    pub fn has_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The new game frame due to be taken in next, if one is waiting (macOS runs its pre-pass
    /// ahead).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn next_waiting(&self) -> Option<&Waiting<P>> {
        self.waiting.front()
    }

    /// A capture from the slot, taken at `now`. For a new game frame, returns its stamps and moment
    /// and the planes to put it in (a set to reuse, when there is one); the renderer fills them and
    /// hands them back with [`Schedule::push_waiting`]. A repeat goes.
    pub fn take(&mut self, now: f64, capture: Capture) -> Option<(Real, Option<P>)> {
        self.last_capture_at = now;
        let stamps = capture.stamps;
        let moment = self.judge(capture)?;
        // More than this waiting means the hold can't keep up: the oldest goes.
        if self.waiting.len() >= 2 {
            self.spare = self.waiting.pop_front().map(|w| w.planes);
        }
        Some((Real { stamps, moment }, self.spare.take()))
    }

    /// A new game frame, in its own planes, waits for its turn as B.
    pub fn push_waiting(&mut self, waiting: Waiting<P>) {
        self.waiting.push_back(waiting);
    }

    /// Planes that came back from the renderer (the old A's, when a new B is taken in), to reuse.
    pub fn give_back(&mut self, planes: P) {
        self.spare = Some(planes);
    }

    /// How far each refresh's moment trails the host clock: the hold, through the picture-delay
    /// stage it shares with Buffering and a negative A/V sync offset (§3.3).
    pub fn behind(&self, shared: &VideoShared) -> f64 {
        let hold = self.hold.unwrap_or_else(|| Hold::for_lock(self.cadence.rate().unwrap_or(60.0), &[], self.refresh_period()));
        let delay = *lock(&shared.delay);
        let buffering = delay.buffering_frames.min(2) as f64 * self.capture_interval();
        hold.behind(rules::stage(hold.added, buffering, delay.av_sync_offset_ms).picture)
    }

    /// One refresh, woken at `now`, while generating: which new game frame (if any) becomes B, and
    /// the moment and phase this refresh draws. Counts the frames skipped and those shown late.
    pub fn refresh(&mut self, now: f64, shared: &VideoShared) -> Tick<P> {
        let moment = now - self.behind(shared);
        // Catching up after a stall: only the newest due frame is worth a pre-pass.
        while self.waiting.len() >= 2 && self.waiting[1].real.moment <= moment {
            self.spare = self.waiting.pop_front().map(|w| w.planes);
            lock(&shared.stats).dropped(1);
        }
        let mut take_in = None;
        if self.b.is_none_or(|b| moment >= b.moment) {
            match self.waiting.pop_front() {
                Some(next) => {
                    // Its pair should have started on an earlier refresh and it wasn't there yet:
                    // shown late, a Hiccup. Not after a still stretch, when no new frame was due.
                    // (Comparing moments instead counted frames that were on time whenever the
                    // game's clock put two frames a little under a game frame apart.)
                    let interval = self.clock.interval(self.cadence.rate());
                    if self.starved && self.b.is_some_and(|b| next.real.moment - b.moment < 1.5 * interval) {
                        lock(&shared.stats).late_frame();
                    }
                    self.starved = false;
                    self.advance(&next);
                    take_in = Some(next);
                }
                None => self.starved = self.b.is_some(),
            }
        }

        // With a Target below the refresh, only some refreshes move the picture on, spread as
        // evenly as whole refreshes allow; the rest show the same moment again.
        let aim = lock(&shared.framegen).target;
        let new_picture = self.pace.tick(aim, self.refresh_hz) || self.shown_moment.is_none();
        if new_picture {
            self.shown_moment = Some(moment);
        }
        let moment = self.shown_moment.unwrap_or(moment);
        let phase = match (self.a, self.b) {
            (Some(a), Some(b)) => rules::phase(moment, a.moment, b.moment, self.clock.interval(self.cadence.rate())),
            _ => 1.0,
        };
        Tick { take_in, phase, moment, new_picture }
    }

    /// A new game frame becomes B, and B becomes A. When the picture changed shape there's no pair
    /// across it.
    fn advance(&mut self, next: &Waiting<P>) {
        let info = next.info;
        if self.info.is_some_and(|i| (i.width, i.height, i.layout) != (info.width, info.height, info.layout)) {
            self.a = None;
            self.b = None;
            self.field_history = false;
        }
        self.info = Some(info);
        self.a = self.b;
        self.b = Some(next.real);
    }

    /// There's a pair (A and B) to draw between; without one, B alone shows.
    pub fn has_pair(&self) -> bool {
        self.a.is_some()
    }

    /// The pair's game-clock interval: B's moment minus A's. The engine's `deltaTime` (ADR 0004)
    /// scales its motion by it. MetalFX's, so macOS only.
    #[cfg(target_os = "macos")]
    pub fn pair_interval(&self) -> f64 {
        match (&self.a, &self.b) {
            (Some(a), Some(b)) => (b.moment - a.moment).max(0.001),
            _ => 0.033,
        }
    }

    /// The moment of the frame the pair runs to (`b`), if there is one yet. MetalFX's, so macOS
    /// only.
    #[cfg(target_os = "macos")]
    pub fn b_moment(&self) -> Option<f64> {
        self.b.as_ref().map(|b| b.moment)
    }

    /// The last new game frame taken in.
    pub fn info(&self) -> Option<FrameInfo> {
        self.info
    }

    /// After a refresh was presented: counts the pictures shown, for the shown rate (every
    /// refresh, or with a Target only those that move the picture on), and returns the real frames
    /// whose own moment this refresh's `moment` has reached, to time them to the screen. A's moment
    /// has passed once a refresh is past phase 0 (a new B is taken in just as it does), B's at
    /// phase 1.
    pub fn shown(&mut self, moment: f64, new_picture: bool) -> Vec<Stamps> {
        self.presents += new_picture as u32;
        let elapsed = self.counted_since.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            self.shown_fps = Some(self.presents as f64 / elapsed);
            self.presents = 0;
            self.counted_since = Instant::now();
        }
        let mut on_screen = Vec::new();
        for real in [self.a, self.b].into_iter().flatten() {
            if moment >= real.moment && real.stamps.capture > self.timed {
                self.timed = real.stamps.capture;
                on_screen.push(real.stamps);
            }
        }
        on_screen
    }
}

#[cfg(test)]
mod tests {
    //! The loop's timing against synthetic captures: a 30 fps game in a 60 fps capture, into a
    //! 120 Hz screen, with no GPU.
    use super::*;
    use crate::video::framegen::State;

    #[derive(Clone, Copy)]
    struct Frame(Stamps);
    impl Timed for Frame {
        fn stamps(&self) -> Stamps {
            self.0
        }
    }

    const KEY: FormatKey = FormatKey { layout: Layout::Nv12, width: 64, height: 36, millifps: 60_000 };

    /// A grid whose every sample is `level`.
    fn grid(level: u8) -> Vec<u8> {
        vec![level; rules::GRID.0 * rules::GRID.1]
    }

    fn info() -> FrameInfo {
        FrameInfo { width: 64, height: 36, layout: Layout::Nv12, os_squeezed: false }
    }

    /// Feeds the captures of a 30 fps game at 60 fps for `seconds` from `start`, arriving `lag`
    /// after capture, and steps 120 Hz refreshes in between. Returns the ticks' phases (and whether each
    /// moved the picture on) and how many frames were taken in.
    fn run(s: &mut Schedule<u32, Frame>, shared: &VideoShared, start: f64, seconds: f64, lag: f64) -> (Vec<(f64, bool)>, usize) {
        let mut phases = Vec::new();
        let mut taken = 0;
        let mut next_planes = 0u32;
        let captures = (seconds * 60.0) as usize;
        for i in 0..captures {
            let at = start + i as f64 / 60.0;
            let level = (i / 2 % 200) as u8;
            let stamps = Stamps { capture: at, arrival: at + lag };
            if let Some((real, spare)) = s.take(at + lag, Capture { key: KEY, grid: Some(grid(level)), stamps }) {
                let planes = spare.unwrap_or_else(|| {
                    next_planes += 1;
                    next_planes
                });
                s.push_waiting(Waiting { planes, info: info(), real });
            }
            for k in 0..2 {
                let now = at + lag + k as f64 / 120.0;
                if !matches!(s.publish(shared), State::Generating { .. }) {
                    continue;
                }
                let tick = s.refresh(now, shared);
                if tick.take_in.is_some() {
                    taken += 1;
                }
                phases.push((tick.phase, tick.new_picture));
                s.shown(tick.moment, tick.new_picture);
            }
        }
        (phases, taken)
    }

    fn shared(target: Option<f64>) -> VideoShared {
        let shared = VideoShared::default();
        {
            let mut framegen = lock(&shared.framegen);
            framegen.on = true;
            framegen.target = target;
        }
        shared
    }

    #[test]
    fn a_30_fps_game_locks_holds_and_fills_120_hz_with_four_phases_per_frame() {
        let shared = shared(None);
        let mut s: Schedule<u32, Frame> = Schedule::new(0.0);
        s.refresh_hz = 120.0;
        let (phases, taken) = run(&mut s, &shared, 1.0, 8.0, 0.004);
        let State::Generating { game, added, .. } = s.state(None) else { panic!("generating: {:?}", s.state(None)) };
        assert_eq!(game, 30.0);
        // One game frame, no spread in the lags, a refresh and the safety; then one more refresh.
        let hold = 1.0 / 30.0 + 1.0 / 120.0 + 0.001;
        assert!((added - (hold + 1.0 / 120.0)).abs() < 1e-6, "{added}");
        assert!(taken > 100, "{taken} frames taken in");
        // Settled: phases step by a quarter (120 / 30).
        let tail = &phases[phases.len() - 40..];
        for w in tail.windows(2) {
            let step = (w[1].0 - w[0].0).rem_euclid(1.0);
            assert!((step - 0.25).abs() < 0.02 || w[1].0 == 1.0 || w[0].0 == 1.0, "phases {w:?}");
        }
        assert_eq!(lock(&shared.stats).summary(0).late, 0, "nothing late on a steady clock");
    }

    #[test]
    fn a_frame_the_card_delivers_7_ms_late_is_on_time_at_180_hz() {
        // #287: the Reference card now and then delivers a frame about 7 ms later than usual. At
        // 180 Hz the hold left 6.6 ms for that, and such frames came in just after the refresh
        // that wanted them. Every capture here is a new game frame (a 50 fps game), and every 37th
        // comes in 7.2 ms late, so they fall at every phase against the refreshes.
        let shared = shared(None);
        let mut s: Schedule<u32, Frame> = Schedule::new(0.0);
        s.refresh_hz = 180.0;
        let key = FormatKey { millifps: 50_000, ..KEY };
        let arrival = |i: usize| 1.0 + i as f64 / 50.0 + 0.004 + if i > 200 && i.is_multiple_of(37) { 0.0072 } else { 0.0 };
        let mut refresh = 1.0;
        let mut taken = 0;
        for i in 0..50 * 60 {
            let at = 1.0 + i as f64 / 50.0;
            let stamps = Stamps { capture: at, arrival: arrival(i) };
            if let Some((real, planes)) = s.take(stamps.arrival, Capture { key, grid: Some(grid((i % 200) as u8)), stamps }) {
                s.push_waiting(Waiting { planes: planes.unwrap_or(0), info: info(), real });
            }
            // The refreshes before the next capture comes in.
            while refresh + 1.0 / 180.0 < arrival(i + 1) {
                refresh += 1.0 / 180.0;
                if matches!(s.publish(&shared), State::Generating { .. }) {
                    let tick = s.refresh(refresh, &shared);
                    taken += tick.take_in.is_some() as usize;
                    s.shown(tick.moment, tick.new_picture);
                }
            }
        }
        assert!(taken > 2500, "{taken} frames taken in");
        assert_eq!(lock(&shared.stats).summary(0).late, 0, "a 7 ms late delivery is still on time");
        // What that costs: one game frame, and 8.5 ms past the usual arrival instead of a refresh
        // and the safety (6.6 ms); then the refresh to reach the screen.
        let State::Generating { added, .. } = s.state(None) else { panic!("generating") };
        assert!((added - (0.02 + 0.0085 + 1.0 / 180.0)).abs() < 1e-6, "{added}");
    }

    #[test]
    fn a_60_target_moves_the_picture_on_every_other_refresh() {
        let shared = shared(Some(60.0));
        let mut s: Schedule<u32, Frame> = Schedule::new(0.0);
        s.refresh_hz = 120.0;
        let (phases, _) = run(&mut s, &shared, 1.0, 8.0, 0.004);
        let tail = &phases[phases.len() - 40..];
        let new = tail.iter().filter(|(_, new)| *new).count();
        assert_eq!(new, 20, "{new} of 40 refreshes move the picture on");
        assert!(tail.windows(2).all(|w| w[0].1 != w[1].1), "every other one");
    }

    #[test]
    fn macos_states_the_lag_it_measures_once_per_lock() {
        let shared = shared(None);
        let mut s: Schedule<u32, Frame> = Schedule::new(0.0);
        s.refresh_hz = 120.0;
        s.measure_lag = true;
        // Frames shown as with it Off reached the screen 5 ms after they arrived.
        let shown = |share: f64, held: bool, n: usize| {
            let mut stats = lock(&shared.stats);
            for i in 0..n {
                let t = i as f64 / 60.0;
                let stamps = Stamps { capture: t, arrival: t };
                if held { stats.presented_held(stamps, t + share, false) } else { stats.presented(stamps, t + share, false) }
            }
        };
        shown(0.005, false, 60);
        run(&mut s, &shared, 1.0, 4.0, 0.004);
        let added = |s: &mut Schedule<u32, Frame>| match s.state(None) {
            State::Generating { added, .. } => added,
            other => panic!("generating: {other:?}"),
        };
        let formula = added(&mut s);
        assert!((formula - (1.0 / 30.0 + 2.0 / 120.0 + 0.001)).abs() < 1e-6, "the formula until measured: {formula}");
        // Held frames reached it 70 ms after they arrived: 65 ms more than Off, stated after two
        // seconds of new game frames.
        shown(0.070, true, 59);
        s.publish(&shared);
        assert_eq!(added(&mut s), formula, "not yet: 59 of 60");
        shown(0.070, true, 1);
        s.publish(&shared);
        assert!((added(&mut s) - 0.065).abs() < 1e-9, "{}", added(&mut s));
        // Once per lock: what the screen does later doesn't move it (nor the sound delay).
        shown(0.090, true, 200);
        s.publish(&shared);
        assert!((added(&mut s) - 0.065).abs() < 1e-9);
        // A new lock forgets the held frames timed for this one.
        let key = FormatKey { millifps: 50_000, ..KEY };
        s.take(7.104, Capture { key, grid: Some(grid(9)), stamps: Stamps { capture: 7.1, arrival: 7.104 } });
        s.publish(&shared);
        assert_eq!(lock(&shared.stats).added_by_holding(1), None);
    }

    #[test]
    fn a_new_format_drops_the_pair_and_locks_again() {
        let shared = shared(None);
        let mut s: Schedule<u32, Frame> = Schedule::new(0.0);
        s.refresh_hz = 120.0;
        run(&mut s, &shared, 1.0, 6.0, 0.004);
        assert!(matches!(s.state(None), State::Generating { .. }));
        let stamps = Stamps { capture: 7.1, arrival: 7.104 };
        let key = FormatKey { millifps: 50_000, ..KEY };
        s.take(7.104, Capture { key, grid: Some(grid(9)), stamps });
        assert!(!s.has_b() && !s.has_pair());
        assert_eq!(s.state(None), State::Finding);
    }

    #[test]
    fn repeats_are_left_out_and_quiet_means_idle() {
        let shared = shared(None);
        let mut s: Schedule<u32, Frame> = Schedule::new(0.0);
        let stamps = |t: f64| Stamps { capture: t, arrival: t };
        assert!(s.take(1.0, Capture { key: KEY, grid: Some(grid(10)), stamps: stamps(1.0) }).is_some(), "the first is new");
        assert!(s.take(1.02, Capture { key: KEY, grid: Some(grid(10)), stamps: stamps(1.02) }).is_none(), "the same picture again is a repeat");
        assert!(s.take(1.04, Capture { key: KEY, grid: None, stamps: stamps(1.04) }).is_some(), "no grid (MJPEG): new");
        assert!(!s.quiet(1.2) && s.quiet(1.3));
        let _ = shared;
    }
}

