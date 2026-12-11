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
    MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLDrawable, MTLPixelFormat, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CACurrentMediaTime, CAFrameRateRange, CAMetalDrawable};

use super::framegen::{Shaders, Sized, blend, copy, pre_pass};
use super::super::surface::Tick;
use super::{InFlight, Renderer, Texture, luma_step, record_gpu_time, with_luma};
use crate::platform::macos::capture::PixelBuffer;
use crate::video::framegen::schedule::{Capture, FormatKey, Schedule, Waiting};
use crate::video::framegen::{self as rules, State};
use crate::video::picture::{self, FrameInfo, Layout};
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
    link: Pacer,
    /// The last frame shown as with it Off, until the GPU is done with it.
    in_flight: Option<InFlight>,
    reported: bool,
}

/// Runs Frame generation until it turns Off or the slot closes.
pub(super) fn run(r: &mut Renderer, slot: &FrameSlot<PixelBuffer>, shared: &Arc<VideoShared>, shaders: &Shaders) -> Result<Ended, String> {
    let mut g = Generator::new(shaders);
    loop {
        let (on, screen_hz, minimised) = {
            let framegen = lock(&shared.framegen);
            (framegen.on, framegen.screen_hz, framegen.minimised)
        };
        if !on {
            g.leave(r);
            return Ok(Ended::Off);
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
    fn new(shaders: &'s Shaders) -> Self {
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
            link: Pacer::default(),
            in_flight: None,
            reported: false,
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
                    record_gpu_time(&r.shared, &previous.command_buffer);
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
                    self.draw(r, shared, &update, 1.0, None, &[])?;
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
        let take_in = tick.take_in.map(|next| self.take_in(r, next)).transpose()?;
        // Each real frame is timed to when its own moment is on screen.
        let on_screen = self.schedule.shown(tick.moment, tick.new_picture);
        self.draw(r, shared, &update, tick.phase, take_in, &on_screen)?;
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
        // The capture buffer stays retained until the copy is done, then goes back to the card.
        let shared = r.shared.clone();
        let done = RcBlock::new(move |done: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
            let _held = &frame;
            record_gpu_time(&shared, unsafe { done.as_ref() });
        });
        unsafe { command_buffer.addCompletedHandler(RcBlock::as_ptr(&done)) };
        command_buffer.commit();
        self.schedule.push_waiting(Waiting { planes, info, real });
        Ok(())
    }

    /// A new game frame becomes B: B's planes become A's, the old A's are kept for the next copy.
    /// Returns its info, for the pre-pass this refresh encodes before drawing.
    fn take_in(&mut self, r: &Renderer, next: Waiting<Owned>) -> Result<FrameInfo, String> {
        let Waiting { planes, info, .. } = next;
        if let Some(old_a) = std::mem::replace(&mut self.a_planes, self.b_planes.replace(planes)) {
            self.schedule.give_back(old_a);
        }
        let (w, h) = (info.width, info.height);
        if self.sized.as_ref().map(|s| s.key) != Some((w, h)) {
            self.sized = None;
            self.sized = Some(Sized::new(&r.target.device, w, h)?);
            self.schedule.field_history = false;
        }
        self.lum_b = 1 - self.lum_b;
        Ok(info)
    }

    /// One refresh's command buffer: the pre-pass when a new B came in (`take_in`), then the video
    /// pass's blend mode at `phase` between A and B into the link's drawable, presented; the real
    /// frames in `on_screen` are timed to when it reaches the screen.
    fn draw(&mut self, r: &Renderer, shared: &Arc<VideoShared>, update: &Update, phase: f64, take_in: Option<FrameInfo>, on_screen: &[Stamps]) -> Result<(), String> {
        let command_buffer = r.pass.queue.commandBuffer().ok_or("no command buffer")?;
        if let (Some(info), Some(sized), Some(b)) = (take_in, self.sized.as_ref(), self.b_planes.as_ref()) {
            let pair = self.schedule.has_pair().then_some((self.block_cur, self.schedule.field_history));
            let flow_valid = pre_pass(self.shaders, &command_buffer, sized, self.lum_b, [&b.planes[0], &b.planes[1]], info, pair)?;
            self.schedule.flow_valid = flow_valid;
            if flow_valid {
                self.block_cur = 1 - self.block_cur;
                self.schedule.field_history = true;
            }
        }
        let target = update.drawable.texture();
        match (self.schedule.info(), self.b_planes.as_ref(), self.sized.as_ref()) {
            (Some(info), Some(b), Some(sized)) => {
                let settings = *lock(&shared.picture);
                let plan = picture::plan(info, &settings, (target.width() as f64, target.height() as f64));
                let pair = self.schedule.has_pair();
                let a = if pair { self.a_planes.as_ref().unwrap_or(b) } else { b };
                let phase = if pair { phase } else { 1.0 };
                blend(self.shaders, &r.pass, &command_buffer, &target, &plan, [&a.planes[0], &a.planes[1]], [&b.planes[0], &b.planes[1]], sized, phase, self.schedule.flow_valid)?;
            }
            _ => return Ok(()),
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
        let gpu_shared = shared.clone();
        let done = RcBlock::new(move |done: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| record_gpu_time(&gpu_shared, unsafe { done.as_ref() }));
        unsafe { command_buffer.addCompletedHandler(RcBlock::as_ptr(&done)) };
        // At once, as Off does: presenting at the clock's target time put each picture on screen
        // ~25 ms after it (#265).
        command_buffer.presentDrawable(ProtocolObject::from_ref(&*update.drawable));
        command_buffer.commit();
        crate::video::mark_first_present();
        Ok(())
    }
}
