//! Frame generation on macOS (docs/spec/v1.md §3.3, §3.4; ADR 0003; #265). The video thread runs
//! here while the setting is On, and goes back to today's frame-driven loop when it's Off.
//!
//! The timing (the cadence, the hold, what each refresh takes in and its phase) is shared with
//! Windows in `video::framegen::schedule`; this is the GPU and pacing side around it.
//!
//! - **Pacing:** while generating, the video view's display link (`surface::Clock`) on this
//!   thread's run loop wakes it once per refresh, pinned to the screen's highest rate. Each wake
//!   takes the newest capture without blocking, draws the video pass's blend mode (`video.metal`,
//!   `blend_fragment`) at its own phase between A and B into a drawable of its own, and presents at
//!   once, as Off does. Otherwise (finding the cadence, nothing to add, minimised) the link is paused
//!   and frames show as with it Off.
//! - **History:** a new game frame is copied on the GPU into planes xReveal owns, so the card's
//!   buffer goes back to its small pool at once (holding it would starve the pool). It waits there
//!   until the refresh's moment reaches the frame before it, then becomes B and gets the motion
//!   pre-pass (`framegen.metal`); A is the copy before.
//! - Each real frame is timed to when its own moment is on screen (`presentedTime`), so the lag
//!   counts the hold.

use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
use objc2_core_video::{CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidthOfPlane};
use objc2_foundation::{NSDefaultRunLoopMode, NSOperatingSystemVersion, NSProcessInfo, NSRunLoop};
use objc2_metal::{
    MTLCommandBufferStatus,
    MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLDrawable, MTLPixelFormat, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CACurrentMediaTime, CAFrameRateRange, CAMetalDrawable};

use super::framegen::{FINE_BUDGET_MS, Shaders, Sized, Tier, blend, copy, fine_offered, pre_pass, probe_fine, tier_for};
use super::super::metalfx;
use super::super::surface::Tick;
use super::{InFlight, Renderer, Texture, luma_step, record_gpu_time, with_luma};
use crate::platform::macos::capture::PixelBuffer;
use crate::setup::Engine;
use crate::video::framegen::schedule::{Capture, FormatKey, Schedule, Waiting};
use crate::video::framegen::{self as rules, State};
use crate::video::picture::{self, FrameInfo, Layout, Plan, PictureSettings};
use crate::video::slot::{FrameSlot, Taken};
use crate::video::timing::Stamps;
use crate::video::{VideoShared, lock};

/// Why [`run`] returned.
pub(super) enum Ended {
    Closed,
    Off,
}

/// Display links need macOS 14; before it, Frame generation stays Off (and hidden).
pub fn supported() -> bool {
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion { majorVersion: 14, minorVersion: 0, patchVersion: 0 })
}

/// One refresh: the drawable to draw it into.
struct Update {
    drawable: Retained<ProtocolObject<dyn CAMetalDrawable>>,
}

/// Paces generation by the view's display link (`surface::Clock`), on this thread's run loop,
/// pinned to the screen's highest refresh. It runs only while generating.
#[derive(Default)]
struct Pacer {
    hz: f64,
    added: bool,
    running: bool,
    /// The drawables the layer has while generating.
    drawables: usize,
}

impl Pacer {
    /// Follows the screen's highest refresh, so ProMotion doesn't slow the clock down.
    fn pin(&mut self, r: &Renderer, hz: f64) {
        if let Some(clock) = &r.target.clock
            && hz > 0.0
            && (hz - self.hz).abs() > 0.5
        {
            self.hz = hz;
            let hz = hz as f32;
            clock.link.setPreferredFrameRateRange(CAFrameRateRange { minimum: hz, maximum: hz, preferred: hz });
        }
    }

    /// No more refreshes until the next [`Pacer::wait`].
    fn stop(&mut self, r: &Renderer) {
        if let Some(clock) = &r.target.clock
            && self.running
        {
            clock.link.setPaused(true);
            self.drawables(r, 2);
            self.running = false;
        }
    }

    /// Sets how many drawables the layer keeps. Off has two (#56).
    fn drawables(&mut self, r: &Renderer, count: usize) {
        if self.drawables != count {
            self.drawables = count;
            r.target.layer.setMaximumDrawableCount(count);
        }
    }

    /// Waits up to `timeout` seconds for the next refresh. `None` when none came (the window is
    /// hidden or on no screen: the link doesn't fire then).
    fn wait(&mut self, r: &Renderer, timeout: f64) -> Option<Tick> {
        let clock = r.target.clock.as_ref()?;
        if !self.added {
            unsafe { clock.link.addToRunLoop_forMode(&NSRunLoop::currentRunLoop(), NSDefaultRunLoopMode) };
            self.added = true;
        }
        if !self.running {
            clock.take();
            clock.link.setPaused(false);
            self.running = true;
        }
        // A third drawable while generating in Fullscreen: there the layer goes direct to the
        // display, and with two, presenting every refresh left no slack; one late refresh blocked
        // `nextDrawable` long enough for captures to be lost, and the cadence re-locked to the
        // capture rate. Windowed, the window server's compositing gives that slack, and a third
        // drawable only queued each picture two refreshes later (#265).
        self.drawables(r, if lock(&r.shared.framegen).fullscreen { 3 } else { 2 });
        let deadline = CACurrentMediaTime() + timeout;
        let tick = loop {
            if let Some(tick) = clock.take() {
                break tick;
            }
            let left = deadline - CACurrentMediaTime();
            if left <= 0.0 {
                return None;
            }
            if CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, left, true) == CFRunLoopRunResult::Finished {
                // Nothing on the run loop to wait for: don't spin.
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        Some(tick)
    }
}

/// A drawable the size of the layer; `None` while it has no area.
fn drawable(r: &Renderer) -> Option<Update> {
    r.follow_size()?;
    let drawable = r.target.layer.nextDrawable()?;
    Some(Update { drawable })
}

/// A new game frame's planes, copied into textures xReveal owns.
struct Owned {
    planes: [Texture; 2],
    key: (Layout, u32, u32),
}

fn owned(device: &ProtocolObject<dyn MTLDevice>, info: FrameInfo) -> Result<Owned, String> {
    let (w, h) = (info.width as usize, info.height as usize);
    let make = |format, w: usize, h: usize| -> Result<Texture, String> {
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, w.max(1), h.max(1), false) };
        // Render target: the copy into it is a render pass (`framegen::copy`).
        desc.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
        desc.setStorageMode(MTLStorageMode::Private);
        device.newTextureWithDescriptor(&desc).ok_or_else(|| "history texture failed".to_string())
    };
    let planes = match info.layout {
        Layout::Nv12 => [make(MTLPixelFormat::R8Unorm, w, h)?, make(MTLPixelFormat::RG8Unorm, w.div_ceil(2), h.div_ceil(2))?],
        Layout::Yuy2 => {
            let packed = make(MTLPixelFormat::RGBA8Unorm, w.div_ceil(2), h)?;
            [packed.clone(), packed]
        }
        Layout::Ycbcr444 => return Err("decoded 4:4:4 isn't captured on macOS".into()),
    };
    Ok(Owned { planes, key: (info.layout, info.width, info.height) })
}

/// Frame generation's state on the video thread. Dropped when it turns Off, with every texture it
/// made (Off has none); the display link is left paused.
struct Generator<'s> {
    shaders: &'s Shaders,
    sized: Option<Sized>,
    /// A's and B's owned planes.
    a_planes: Option<Owned>,
    b_planes: Option<Owned>,
    schedule: Schedule<Owned, PixelBuffer>,
    /// Which of `Sized::lum` is B's, and which of `Sized::block` is this pair's field.
    lum_b: usize,
    block_cur: usize,
    /// The Quality candidate running (#302's prototype switch).
    tier: Tier,
    link: Pacer,
    /// The last frame shown as with it Off, until the GPU is done with it.
    in_flight: Option<InFlight>,
    reported: bool,
    /// Which of `Sized`'s two field slots the blend reads, and the pre-pass already run for the
    /// next new game frame waiting, into the other.
    field: usize,
    ahead: Option<Ahead>,
    /// The engine making the in-betweens (ADR 0004): xReveal's shaders, or MetalFX. The UI
    /// writes the machine's answer; a vendor start that fails falls back to xReveal's with a
    /// plain line, and the video thread writes what actually runs back.
    engine: Engine,
    /// The MetalFX engine, made for the current source size. `None` on xReveal's engine.
    fx: Option<metalfx::Interpolator>,
    /// The capture each engine texture was decoded for (a = the pair's older frame, b = the
    /// newer), and the capture the engine's intermediate was encoded for: take-in compares and
    /// re-decodes or re-encodes inline when the ahead slot couldn't run (a frame arrived late,
    /// or was skipped without take-in).
    fx_a_capture: f64,
    fx_b_capture: f64,
    fx_encoded_for: f64,
    /// The pair's own captures, from take-in: `a_capture` is the frame before this one, `b_capture`
    /// this one. The fx decode checks compare against them.
    a_capture: f64,
    b_capture: f64,
    /// The engine's failed start said its plain line once this session.
    reported_engine: bool,
    /// Command buffers in flight, polled for completion each refresh (#307): the completed
    /// handlers stopped firing on this macOS (27.2.1) — a committed buffer's handler ran once,
    /// ever, and every GPU-time number read through them sat near zero (and each copy's held
    /// capture frame leaked, starving the pool for ~2100 drops a run). The buffers stay
    /// retained here until `status()` says Completed, then their GPU span counts; anything
    /// they hold (a capture frame, until its copy is done) goes with them.
    gpu_pending: std::collections::VecDeque<GpuPending>,
}

/// One in-flight command buffer the GPU-time poll will record, with whatever must outlive it.
struct GpuPending {
    buffer: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    /// The capture frame whose IOSurface the copy reads, kept until the GPU is done with it.
    _held: Option<PixelBuffer>,
    /// What kind of work this buffer carries, for the XREVEAL_GPU_DEBUG span log (#307).
    tag: &'static str,
}

/// A pre-pass run ahead, after a refresh's draw, for the next new game frame waiting (#265): on the
/// refresh that takes it in, the pre-pass and the blend together took the GPU 7–12 ms of the
/// 8.3 ms refresh on the M3, and the picture reached the screen a refresh later. It records which
/// frame (its capture time), the field slot it filled and whether it made a field, and the
/// pyramid, block-field and history state from before it, to go back to if the frame is skipped.
struct Ahead {
    capture: f64,
    field: usize,
    flow_valid: bool,
    before: (usize, usize, bool),
}

/// Runs Frame generation until it turns Off or the slot closes.
pub(super) fn run(r: &mut Renderer, slot: &FrameSlot<PixelBuffer>, shared: &Arc<VideoShared>, shaders: &Shaders) -> Result<Ended, String> {
    // The Fine-motion probe (§4) runs once, before anything generates: over budget, Fine hides
    // and a session that asked for it uses Flow.
    if lock(&shared.framegen).fine_ok.is_none() {
        let fine_ms = probe_fine(&r.target.device, &r.pass.queue, shaders);
        match fine_ms {
            Some(ms) => crate::log::info("framegen", &format!("the Fine-motion probe measured {ms:.2} ms a pair (budget {FINE_BUDGET_MS})")),
            None => crate::log::info("framegen", "the Fine-motion probe couldn't run; Fine stays offered"),
        }
        let mut fg = lock(&shared.framegen);
        fg.fine_ms = fine_ms;
        fg.fine_ok = Some(fine_offered(fine_ms));
        if fg.fine_ok == Some(false) && fg.quality == crate::setup::Quality::Fine {
            fg.quality = crate::setup::Quality::Flow;
        }
    }
    let mut g = Generator::new(shaders, lock(&shared.framegen).quality);
    loop {
        let (on, screen_hz, minimised) = {
            let framegen = lock(&shared.framegen);
            (framegen.on, framegen.screen_hz, framegen.minimised)
        };
        if !on {
            g.leave(r);
            return Ok(Ended::Off);
        }
        // The MetalFX probe (§4, ADR 0004) runs once, when the machine is asked for the engine —
        // at generation's start, or live at the switch. Over budget, the Engine row hides
        // MetalFX and the session runs xReveal's.
        if lock(&shared.framegen).engine == Engine::MetalFx && lock(&shared.framegen).metalfx_ok.is_none() {
            let ms = metalfx::probe(&r.target.device, &r.pass.queue);
            if let Some(ms) = ms {
                crate::log::info("framegen", &format!("the MetalFX probe measured {ms:.2} ms a pair (budget {})", metalfx::METALFX_BUDGET_MS));
            }
            let mut fg = lock(&shared.framegen);
            fg.metalfx_ms = ms;
            fg.metalfx_ok = Some(ms.is_some_and(|ms| ms <= metalfx::METALFX_BUDGET_MS));
        }
        // The Quality applies live (#303): the next pair is made by the new tier, the lock and
        // the hold untouched. The developer override (`XREVEAL_FG_TIER`) still wins.
        let tier = tier_for(lock(&shared.framegen).quality);
        if tier != g.tier {
            g.set_quality(tier);
        }
        g.record_completed(&shared);
        // The Engine applies live too (ADR 0004): generation pauses a pair, the new engine
        // starts at the next pair, the lock and the hold untouched.
        let engine = lock(&shared.framegen).engine;
        if engine != g.engine {
            crate::log::info("framegen", &format!("the video thread switches engine to {engine:?}"));
            g.set_engine(engine);
        }
        if screen_hz > 0.0 {
            g.schedule.refresh_hz = screen_hz;
            g.link.pin(r, screen_hz);
        }
        let state = g.schedule.publish(shared);
        // Minimised, generation pauses (frames show as with it Off, unseen).
        let paused = rules::reset_for(rules::Event::Minimised).pause && minimised;
        let closed = autoreleasepool(|_| {
            if matches!(state, State::Generating { .. }) && !paused {
                g.each_refresh(r, slot, shared)
            } else {
                g.link.stop(r);
                Ok(g.as_with_it_off(r, slot, shared))
            }
        })?;
        if closed {
            g.leave(r);
            return Ok(Ended::Closed);
        }
    }
}

/// How the schedule judges a capture: its Video format, and its luma grid for the repeat test.
fn capture_of(frame: &PixelBuffer) -> Capture {
    let image = &*frame.image;
    let planar = objc2_core_video::CVPixelBufferIsPlanar(image);
    let (w, h) = if planar {
        (CVPixelBufferGetWidthOfPlane(image, 0), CVPixelBufferGetHeightOfPlane(image, 0))
    } else {
        (objc2_core_video::CVPixelBufferGetWidth(image), objc2_core_video::CVPixelBufferGetHeight(image))
    };
    let layout = if planar { Layout::Nv12 } else { Layout::Yuy2 };
    let grid = with_luma(image, (w, h), luma_step(layout), |luma| rules::luma_grid(w, h, luma));
    Capture { key: FormatKey::new(layout, w as u32, h as u32, frame.fps), grid, stamps: frame.stamps }
}

impl<'s> Generator<'s> {
    fn new(shaders: &'s Shaders, quality: crate::setup::Quality) -> Self {
        let mut schedule = Schedule::new(CACurrentMediaTime());
        // A generated frame reaches the screen half a refresh to two refreshes after its wake, as
        // fast as the GPU finishes it (#265): each lock's stated lag is measured, not assumed.
        schedule.measure_lag = true;
        Self {
            shaders,
            sized: None,
            a_planes: None,
            b_planes: None,
            schedule,
            lum_b: 0,
            block_cur: 0,
            tier: tier_for(quality),
            link: Pacer::default(),
            in_flight: None,
            reported: false,
            field: 0,
            ahead: None,
            engine: Engine::Ours,
            fx: None,
            fx_a_capture: 0.0,
            fx_b_capture: 0.0,
            fx_encoded_for: 0.0,
            a_capture: 0.0,
            b_capture: 0.0,
            reported_engine: false,
            gpu_pending: Default::default(),
        }
    }

    /// Records every in-flight command buffer that has completed, oldest first. Polled each
    /// refresh: the completed handlers stopped firing on this macOS (see `gpu_pending`).
    fn record_completed(&mut self, shared: &VideoShared) {
        while let Some(front) = self.gpu_pending.front()
            && front.buffer.status() == MTLCommandBufferStatus::Completed
        {
            if let Some(pending) = self.gpu_pending.pop_front() {
                record_gpu_time(shared, &pending.buffer, pending.tag);
            }
        }
    }

    /// The plan that maps the whole source into a target of its own size: the identity the
    /// engine's colour textures decode with (no letterboxing, no stretch — the engine wants
    /// the full picture).
    fn identity_plan(info: FrameInfo) -> Plan {
        let (w, h) = (info.width as f64, info.height as f64);
        let mut settings = PictureSettings::default();
        settings.target_ratio = picture::TargetRatio(w / h);
        picture::plan(info, &settings, (w, h))
    }

    /// The Quality changed in the drawer (#303): it applies at the next pair. The field textures
    /// are remade for the new tier (the size-change path), and what the old field held counts for
    /// nothing — one refresh blends as a plain crossfade. The lock, the hold and the sound delay
    /// don't change.
    fn set_quality(&mut self, tier: Tier) {
        if tier != self.tier {
            self.tier = tier;
            self.sized = None;
            self.schedule.field_history = false;
            self.schedule.flow_valid = false;
            self.ahead = None;
        }
    }

    /// The Engine changed in the drawer (ADR 0004): it applies at the next pair the same way —
    /// both sides' textures go (the pre-pass's and the engine's), one pair regenerates them, and
    /// the lock, the hold and the sound delay don't change.
    fn set_engine(&mut self, engine: Engine) {
        if engine != self.engine {
            self.engine = engine;
            self.fx = None;
            self.sized = None;
            self.schedule.field_history = false;
            self.schedule.flow_valid = false;
            self.ahead = None;
        }
    }

    /// Back to Off: the link stops and whatever's held still shows, as Off would.
    fn leave(&mut self, r: &mut Renderer) {
        self.link.stop(r);
        if let Some(frame) = self.schedule.leave() {
            self.show_as_off(r, frame);
        }
        if let Some(last) = self.in_flight.take() {
            last.command_buffer.waitUntilCompleted();
        }
    }

    /// Draws a frame as Off does, keeping it until the GPU is done with it.
    fn show_as_off(&mut self, r: &mut Renderer, frame: PixelBuffer) {
        match r.draw(frame) {
            Ok(Some(next)) => {
                crate::video::mark_first_present();
                if let Some(previous) = self.in_flight.replace(next) {
                    previous.command_buffer.waitUntilCompleted();
                    record_gpu_time(&r.shared, &previous.command_buffer, "off-draw");
                }
            }
            Ok(None) => {}
            Err(error) => {
                if !std::mem::replace(&mut self.reported, true) {
                    eprintln!("video: {error}");
                }
            }
        }
    }

    /// One step while frames show as with it Off. Returns `true` once the slot is closed.
    fn as_with_it_off(&mut self, r: &mut Renderer, slot: &FrameSlot<PixelBuffer>, shared: &VideoShared) -> bool {
        let mut due = None;
        let closed = self.schedule.as_with_it_off(slot, shared, || CACurrentMediaTime(), capture_of, |frame| due = Some(frame.clone()));
        if let Some(frame) = due {
            self.show_as_off(r, frame);
        }
        closed
    }

    /// One refresh while generating. Returns `true` once the slot is closed.
    fn each_refresh(&mut self, r: &mut Renderer, slot: &FrameSlot<PixelBuffer>, shared: &Arc<VideoShared>) -> Result<bool, String> {
        // The held moment's still is cheaper than waking every refresh with nothing new to show.
        if self.schedule.idle(CACurrentMediaTime()) {
            if self.schedule.has_b() && self.schedule.quiet(CACurrentMediaTime()) {
                // No signal, or the card went: the last real frame stays, never a generated one.
                let reset = rules::reset_for(rules::Event::Unplugged);
                if reset.last_real_frame
                    && let Some(update) = self.link.wait(r, 0.1).and_then(|_| drawable(r))
                {
                    let command_buffer = r.pass.queue.commandBuffer().ok_or("no command buffer")?;
                    self.draw(r, shared, command_buffer, &update, 1.0, &[])?;
                }
                self.schedule.drop_history();
            }
            self.link.stop(r);
            match slot.take_timeout(Duration::from_millis(100)) {
                Taken::Frame(frame) => self.take_from_slot(r, frame)?,
                Taken::TimedOut => return Ok(false),
                Taken::Closed => return Ok(true),
            }
            if !self.schedule.has_waiting() {
                return Ok(false);
            }
        }

        let Some(tick) = self.link.wait(r, 1.0) else { return Ok(false) };
        let now = tick.woke;
        match slot.take_timeout(Duration::ZERO) {
            Taken::Frame(frame) => self.take_from_slot(r, frame)?,
            Taken::TimedOut => {}
            Taken::Closed => return Ok(true),
        }
        if !matches!(self.schedule.state(lock(&shared.framegen).target), State::Generating { .. }) {
            // A new Video format or a new lock with nothing to add: show it as with it Off.
            return Ok(false);
        }
        // The drawable only now: waiting for it first let a second capture replace the first in the
        // slot, and the cadence read the gap as an unsteady game (Fullscreen, #265).
        let Some(update) = drawable(r) else { return Ok(false) };
        match slot.take_timeout(Duration::ZERO) {
            Taken::Frame(frame) => self.take_from_slot(r, frame)?,
            Taken::TimedOut => {}
            Taken::Closed => return Ok(true),
        }

        let tick = self.schedule.refresh(now, shared);
        let command_buffer = r.pass.queue.commandBuffer().ok_or("no command buffer")?;
        if let Some(next) = tick.take_in {
            self.take_in(r, &command_buffer, next, shared)?;
        }
        // Each real frame is timed to when its own moment is on screen.
        let on_screen = self.schedule.shown(tick.moment, tick.new_picture);
        self.draw(r, shared, command_buffer, &update, tick.phase, &on_screen)?;
        // The next frame's pre-pass now, after this refresh's picture, so the refresh that takes it
        // in only blends.
        self.pre_pass_ahead(r)?;
        Ok(false)
    }

    /// A capture from the slot: a new game frame is copied into planes of its own (so the card's
    /// buffer goes back to its pool) and waits for its turn; a repeat goes.
    fn take_from_slot(&mut self, r: &mut Renderer, frame: PixelBuffer) -> Result<(), String> {
        let Some((real, spare)) = self.schedule.take(CACurrentMediaTime(), capture_of(&frame)) else { return Ok(()) };
        let image = &*frame.image;
        let (info, source) = r.wrap(image)?;
        r.observe_flat(image, info);
        let planes = match spare {
            Some(spare) if spare.key == (info.layout, info.width, info.height) => spare,
            _ => owned(&r.target.device, info)?,
        };
        let command_buffer = r.pass.queue.commandBuffer().ok_or("no command buffer")?;
        for (from, to) in source.iter().zip(planes.planes.iter().take(source.len())) {
            copy(self.shaders, &command_buffer, from, to)?;
        }
        // The capture buffer stays retained (with the poll entry) until the copy is done, then
        // goes back to the card.
        self.gpu_pending.push_back(GpuPending { buffer: command_buffer.clone(), _held: Some(frame.clone()), tag: "fg-copy" });
        command_buffer.commit();
        self.schedule.push_waiting(Waiting { planes, info, real });
        Ok(())
    }

    /// A new game frame becomes B: B's planes become A's, the old A's are kept for the next copy.
    /// Its pre-pass was usually run ahead; if not (it came in on this refresh, or a new size), it's
    /// encoded into `command_buffer` before the blend. On the MetalFX engine the same moment is
    /// the pair swap (and, when the ahead slot couldn't run, the inline decode and interpolation).
    fn take_in(&mut self, r: &Renderer, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>, next: Waiting<Owned>, shared: &VideoShared) -> Result<(), String> {
        let Waiting { planes, info, real } = next;
        let (w, h) = (info.width, info.height);
        if self.engine == Engine::MetalFx {
            return self.take_in_fx(r, command_buffer, planes, info, real.stamps.capture, shared);
        }
        if self.sized.as_ref().map(|s| s.key) != Some((w, h)) {
            self.sized = None;
            self.sized = Some(Sized::new(&r.target.device, w, h, self.tier)?);
            self.schedule.field_history = false;
            self.ahead = None;
        }
        let ahead = match self.ahead.take() {
            Some(ahead) if ahead.capture == real.stamps.capture => ahead,
            skipped => {
                if let Some(skipped) = skipped {
                    self.undo(skipped);
                }
                // B is still the old one here: it becomes A.
                let pair = self.schedule.has_pair();
                self.run_pre_pass(command_buffer, &planes, info, real.stamps.capture, pair)?
            }
        };
        self.field = ahead.field;
        self.schedule.flow_valid = ahead.flow_valid;
        if let Some(old_a) = std::mem::replace(&mut self.a_planes, self.b_planes.replace(planes)) {
            self.schedule.give_back(old_a);
        }
        Ok(())
    }

    /// Take-in on the MetalFX engine: the engine textures keep mirroring the schedule's pair —
    /// `a` the pair's older decode, `b` the newer's — so take-in only fills what the ahead slot
    /// couldn't (a frame arrived late, or was skipped without take-in): the missing decode, or
    /// this pair's interpolation, inline, as the ours path's inline pre-pass does. The engine is
    /// made for the source size; one that won't start falls back to xReveal's with a plain line.
    fn take_in_fx(&mut self, r: &Renderer, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>, planes: Owned, info: FrameInfo, capture: f64, shared: &VideoShared) -> Result<(), String> {
        let (w, h) = (info.width, info.height);
        if self.fx.as_ref().map(|fx| fx.size) != Some((w, h)) {
            self.fx = None;
            self.fx_a_capture = 0.0;
            self.fx_b_capture = 0.0;
            self.fx_encoded_for = 0.0;
            match metalfx::Interpolator::new(&r.target.device, w, h) {
                Some(fx) => self.fx = Some(fx),
                None => {
                    if !std::mem::replace(&mut self.reported_engine, true) {
                        eprintln!("video: MetalFX didn't start; Frame generation runs xReveal's engine");
                    }
                    self.engine = Engine::Ours;
                    lock(&shared.framegen).engine = Engine::Ours;
                    self.sized = None;
                    return self.take_in_ours_fallback(r, command_buffer, planes, info, capture);
                }
            }
        }
        // The pair's older side: its decode was prepared by the previous ahead slot (the swap),
        // unless what it decoded wasn't this frame (a skip) — then decode A's own planes here.
        // The pair's own captures (`a_capture`, `b_capture`) are the generator's truth; the fx
        // captures say which decode each engine texture holds.
        let plan = Self::identity_plan(info);
        if self.fx_a_capture != self.a_capture
            && let (Some(fx), Some(a_planes)) = (self.fx.as_mut(), self.a_planes.as_ref())
        {
            r.pass.encode(command_buffer, &fx.a, [&a_planes.planes[0], &a_planes.planes[1]], &plan)?;
            self.fx_a_capture = self.a_capture;
        }
        if self.fx_b_capture != capture {
            let fx = self.fx.as_mut().expect("matched size just now");
            r.pass.encode(command_buffer, &fx.b, [&planes.planes[0], &planes.planes[1]], &plan)?;
            self.fx_b_capture = capture;
        }
        if self.fx_encoded_for != capture {
            let fx = self.fx.as_mut().expect("matched size just now");
            fx.encode_pair(command_buffer, self.schedule.pair_interval() as f32, !self.schedule.field_history)?;
            self.fx_encoded_for = capture;
        }
        self.a_capture = self.b_capture;
        self.b_capture = capture;
        if let Some(old_a) = std::mem::replace(&mut self.a_planes, self.b_planes.replace(planes)) {
            self.schedule.give_back(old_a);
        }
        Ok(())
    }

    /// The ours path of take-in, after the engine fell back: the pre-pass textures may need
    /// making, and this pair's pre-pass runs inline (no ahead slot was kept for the engine).
    fn take_in_ours_fallback(&mut self, r: &Renderer, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>, planes: Owned, info: FrameInfo, capture: f64) -> Result<(), String> {
        let (w, h) = (info.width, info.height);
        if self.sized.as_ref().map(|s| s.key) != Some((w, h)) {
            self.sized = Some(Sized::new(&r.target.device, w, h, self.tier)?);
            self.schedule.field_history = false;
        }
        let pair = self.schedule.has_pair();
        let ahead = self.run_pre_pass(command_buffer, &planes, info, capture, pair)?;
        self.field = ahead.field;
        self.schedule.flow_valid = ahead.flow_valid;
        if let Some(old_a) = std::mem::replace(&mut self.a_planes, self.b_planes.replace(planes)) {
            self.schedule.give_back(old_a);
        }
        Ok(())
    }

    /// The pre-pass for `planes` (a new game frame about to become B) into the field slot the blend
    /// isn't reading: its luma pyramid, and the field from the current B when `pair`.
    fn run_pre_pass(&mut self, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>, planes: &Owned, info: FrameInfo, capture: f64, pair: bool) -> Result<Ahead, String> {
        let sized = self.sized.as_ref().ok_or("no pre-pass textures")?;
        let before = (self.lum_b, self.block_cur, self.schedule.field_history);
        let (lum_b, field) = (1 - self.lum_b, 1 - self.field);
        let pair = pair.then_some((self.block_cur, self.schedule.field_history));
        let flow_valid = pre_pass(self.shaders, command_buffer, sized, lum_b, [&planes.planes[0], &planes.planes[1]], info, pair, field, self.tier)?;
        self.lum_b = lum_b;
        if flow_valid {
            self.block_cur = 1 - self.block_cur;
            self.schedule.field_history = true;
        }
        Ok(Ahead { capture, field, flow_valid, before })
    }

    /// A frame pre-passed ahead was skipped or dropped: the pyramid and block-field slots go back
    /// to where they were (its field slot is simply written again). History dropped since stays
    /// dropped.
    fn undo(&mut self, skipped: Ahead) {
        let (lum_b, block_cur, field_history) = skipped.before;
        self.lum_b = lum_b;
        self.block_cur = block_cur;
        self.schedule.field_history = field_history && self.schedule.field_history;
    }

    /// Runs the next waiting frame's pre-pass in a command buffer of its own, unless it has run.
    /// The ahead-running slot (ADR 0003/0004): the next waiting frame's pre-pass on xReveal's
    /// engine, or the engine's decode + interpolation for the next pair on MetalFX.
    fn pre_pass_ahead(&mut self, r: &Renderer) -> Result<(), String> {
        if self.engine == Engine::MetalFx {
            return self.interp_ahead(r);
        }
        self.pre_pass_ours_ahead(r)
    }

    /// The MetalFX ahead slot: the next waiting frame decodes into the engine's newer colour
    /// texture (the older one rotated there first), then the NEXT pair's interpolation encodes —
    /// the intermediate its generated refreshes will show, ready one pair early, exactly where
    /// the ours path's ahead pre-pass sits. One command buffer, the GPU time it records counts
    /// toward the video pass's `gpu_pct` like every other frame-generation command buffer.
    fn interp_ahead(&mut self, r: &Renderer) -> Result<(), String> {
        let Some(next) = self.schedule.next_waiting() else { return Ok(()) };
        let capture = next.real.stamps.capture;
        if self.fx.as_ref().map(|fx| fx.size) != Some((next.info.width, next.info.height)) {
            return Ok(()); // a new size gets its textures when it's taken in
        }
        if self.fx_b_capture == capture {
            return Ok(()); // this frame's decode is already in
        }
        let Some(fx) = self.fx.as_mut() else { return Ok(()) };
        let (planes, info) = (Owned { planes: next.planes.planes.clone(), key: next.planes.key }, next.info);
        let plan = Self::identity_plan(info);
        fx.swap();
        self.fx_a_capture = self.fx_b_capture;
        let command_buffer = r.pass.queue.commandBuffer().ok_or("no command buffer")?;
        r.pass.encode(&command_buffer, &fx.b, [&planes.planes[0], &planes.planes[1]], &plan)?;
        self.fx_b_capture = capture;
        // The pair (schedule.b, waiting): its interval, and a history reset when the schedule
        // dropped the field (a cut, a new format).
        let dt = (capture - self.schedule.b_moment().unwrap_or(capture)).max(0.001) as f32;
        fx.encode_pair(&command_buffer, dt, !self.schedule.field_history)?;
        self.fx_encoded_for = capture;
        self.gpu_pending.push_back(GpuPending { buffer: command_buffer.clone(), _held: None, tag: "fg-interp" });
        command_buffer.commit();
        Ok(())
    }

    fn pre_pass_ours_ahead(&mut self, r: &Renderer) -> Result<(), String> {
        let Some(next) = self.schedule.next_waiting() else { return Ok(()) };
        let capture = next.real.stamps.capture;
        if self.ahead.as_ref().is_some_and(|ahead| ahead.capture == capture) {
            return Ok(());
        }
        // A new size gets its textures when it's taken in.
        if self.sized.as_ref().map(|s| s.key) != Some((next.info.width, next.info.height)) {
            return Ok(());
        }
        let (planes, info) = (Owned { planes: next.planes.planes.clone(), key: next.planes.key }, next.info);
        if let Some(skipped) = self.ahead.take() {
            self.undo(skipped);
        }
        let command_buffer = r.pass.queue.commandBuffer().ok_or("no command buffer")?;
        // The current B becomes A when this frame is taken in.
        let pair = self.schedule.has_b();
        self.ahead = Some(self.run_pre_pass(&command_buffer, &planes, info, capture, pair)?);
        self.gpu_pending.push_back(GpuPending { buffer: command_buffer.clone(), _held: None, tag: "fg-prepass" });
        command_buffer.commit();
        Ok(())
    }

    /// One refresh's command buffer (with B's pre-pass in it if it wasn't run ahead): the video
    /// pass's blend mode at `phase` between A and B into the link's drawable, presented; the real
    /// frames in `on_screen` are timed to when it reaches the screen.
    fn draw(&mut self, r: &Renderer, shared: &Arc<VideoShared>, command_buffer: Retained<ProtocolObject<dyn MTLCommandBuffer>>, update: &Update, phase: f64, on_screen: &[Stamps]) -> Result<(), String> {
        let target = update.drawable.texture();
        let Some(info) = self.schedule.info() else { return Ok(()) };
        let settings = *lock(&shared.picture);
        let plan = picture::plan(info, &settings, (target.width() as f64, target.height() as f64));
        // The engine's refreshes (ADR 0004): phase 0 is the pair's real frame (its own moment has
        // just passed — schedule.a), the pair's intermediate covers the phases between, and past
        // the pair's end the real frame holds (as the ours blend's t ≥ 1 does). The refreshes
        // between repeat the one intermediate — a 2× engine's shown rate is twice the game's.
        if self.engine == Engine::MetalFx
            && let Some(fx) = self.fx.as_ref()
        {
            let picture = if phase <= 0.0 {
                &fx.a
            } else if phase >= 1.0 {
                &fx.b
            } else {
                fx.intermediate()
            };
            r.pass.encode_passthrough(&command_buffer, &target, picture, &plan)?;
        } else {
            let (Some(b), Some(sized)) = (self.b_planes.as_ref(), self.sized.as_ref()) else { return Ok(()) };
            let pair = self.schedule.has_pair();
            let a = if pair { self.a_planes.as_ref().unwrap_or(b) } else { b };
            let phase = if pair { phase } else { 1.0 };
            blend(self.shaders, &r.pass, &command_buffer, &target, &plan, [&a.planes[0], &a.planes[1]], [&b.planes[0], &b.planes[1]], sized, self.field, phase, self.schedule.flow_valid, self.tier)?;
        }

        let (stats_shared, stamps) = (shared.clone(), on_screen.to_vec());
        let on_presented = RcBlock::new(move |presented: NonNull<ProtocolObject<dyn MTLDrawable>>| {
            let at = unsafe { presented.as_ref() }.presentedTime();
            let mut stats = lock(&stats_shared.stats);
            for stamps in &stamps {
                stats.presented_held(*stamps, at, false);
            }
        });
        unsafe { update.drawable.addPresentedHandler(RcBlock::as_ptr(&on_presented)) };
        self.gpu_pending.push_back(GpuPending { buffer: command_buffer.clone(), _held: None, tag: "fg-draw" });
        // At once, as Off does: presenting at the clock's target time put each picture on screen
        // ~25 ms after it (#265).
        // NOTE (#307): the present rides IN this buffer, deliberately. A split-present buffer
        // was tried and measured worse (42% → 72%): the buffer windows are scheduler residency,
        // not pure execution, so the buffer after the present absorbs the remaining flip wait —
        // the wait moved into the pre-pass spans instead of leaving the metric. A work-only
        // number needs per-encoder counter sampling, not window arithmetic.
        command_buffer.presentDrawable(ProtocolObject::from_ref(&*update.drawable));
        command_buffer.commit();
        crate::video::mark_first_present();
        Ok(())
    }
}
