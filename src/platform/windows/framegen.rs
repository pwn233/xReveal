//! Frame generation on Windows (docs/spec/v1.md §3.3, §3.4; ADR 0003; #265). The video thread runs
//! here while the setting is On, and goes back to today's frame-driven loop when it's Off.
//!
//! - **Before the cadence locks, or with nothing to add** (or while minimised): frames show as with
//!   it Off, on arrival through the same delay stage, while every capture is judged new or repeated
//!   and the cadence watched.
//! - **Locked:** the waitable swap chain wakes once per refresh. Each wake takes the newest capture
//!   without blocking; a new game frame waits (as the capture's own sample) until the refresh's
//!   moment reaches the frame before it, then is uploaded and gets the motion pre-pass
//!   (`framegen.hlsl`). Every refresh draws the video pass's blend mode (`video.hlsl`, `ps_blend`)
//!   at its own phase between A and B and presents with `Present(1)`.
//! - **History in the source's own planes:** B is the renderer's upload planes, A the set before;
//!   each new game frame rotates them, so nothing is copied.
//! - Each real frame is timed to when its own moment is on screen, so the lag counts the hold.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS, DXGI_PRESENT};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow};
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::{PCWSTR, Result, s};

use super::super::media::{Frame, PixelFormat, host_seconds};
use super::{Planes, Renderer, VideoPass, compile, compile_source, layout};
use crate::video::framegen::{self as rules, Cadence, GameClock, Hold, State};
use crate::video::picture::{self, FrameInfo, Layout, Plan};
use crate::video::slot::{FrameSlot, Taken};
use crate::video::timing::{PictureDelay, Stamps};
use crate::video::{VideoShared, lock};

const SHADER: &str = include_str!("framegen.hlsl");
/// The pyramid's levels. Five, so the coarsest search (±8 texels at 1/32 size, ±256 px of the
/// source) covers a fast camera spin; with four it locked onto a repeating pattern instead (#265).
const LEVELS: usize = 5;
/// No capture for this long is No signal, or the card going: the last real frame stays.
const QUIET: f64 = 0.25;
/// How many new frames' lags the hold is set from (about 2.5 s at 30).
const LAGS: usize = 75;

/// Why [`run`] returned.
pub(super) enum Ended {
    Closed,
    Off,
}

/// The pre-pass's compute shaders and the video pass's blend mode, compiled once.
pub(super) struct Shaders {
    luma: ID3D11ComputeShader,
    luma_down: ID3D11ComputeShader,
    global: ID3D11ComputeShader,
    motion: ID3D11ComputeShader,
    median: ID3D11ComputeShader,
    select: ID3D11ComputeShader,
    blend: ID3D11PixelShader,
    /// The compute passes' uniforms, and the blend mode's own (phase, field valid).
    cs: ID3D11Buffer,
    blend_params: ID3D11Buffer,
}

/// The shaders' compiled bytecode: the pre-pass's six compute shaders, then the blend mode.
/// Compiling takes seconds (the motion search unrolls), so it runs off the video thread.
pub(super) type Bytecode = [Vec<u8>; 7];

/// Compiles every shader Frame generation needs.
pub(super) fn compile_all() -> Result<Bytecode> {
    let cs = |entry| compile_source(SHADER, s!("framegen.hlsl"), entry, s!("cs_5_0"));
    Ok([
        cs(s!("cs_luma"))?,
        cs(s!("cs_luma_down"))?,
        cs(s!("cs_global"))?,
        cs(s!("cs_motion"))?,
        cs(s!("cs_median"))?,
        cs(s!("cs_select"))?,
        compile(s!("ps_blend"), s!("ps_5_0"))?,
    ])
}

impl Shaders {
    pub(super) fn new(device: &ID3D11Device, bytecode: &Bytecode) -> Result<Self> {
        let cs = |bytes: &[u8]| -> Result<ID3D11ComputeShader> {
            let mut shader = None;
            unsafe { device.CreateComputeShader(bytes, None, Some(&mut shader))? };
            Ok(shader.expect("created"))
        };
        let mut blend = None;
        unsafe { device.CreatePixelShader(&bytecode[6], None, Some(&mut blend))? };
        Ok(Self {
            luma: cs(&bytecode[0])?,
            luma_down: cs(&bytecode[1])?,
            global: cs(&bytecode[2])?,
            motion: cs(&bytecode[3])?,
            median: cs(&bytecode[4])?,
            select: cs(&bytecode[5])?,
            blend: blend.expect("created"),
            cs: constants(device, 64)?,
            blend_params: constants(device, 16)?,
        })
    }
}

fn constants(device: &ID3D11Device, bytes: u32) -> Result<ID3D11Buffer> {
    let mut buffer = None;
    unsafe {
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: bytes,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut buffer),
        )?;
    }
    Ok(buffer.expect("created"))
}

fn write<T: Copy>(context: &ID3D11DeviceContext, buffer: &ID3D11Buffer, value: &T) -> Result<()> {
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
        std::ptr::copy_nonoverlapping(value as *const T as *const u8, mapped.pData as *mut u8, size_of::<T>());
        context.Unmap(buffer, 0);
    }
    Ok(())
}

/// An xReveal-owned texture the pre-pass writes and later passes read.
struct Tex {
    srv: ID3D11ShaderResourceView,
    uav: ID3D11UnorderedAccessView,
    w: u32,
    h: u32,
}

fn tex(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<Tex> {
    let (w, h) = (w.max(1), h.max(1));
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    unsafe {
        let mut texture = None;
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.expect("created");
        let (mut srv, mut uav) = (None, None);
        device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
        device.CreateUnorderedAccessView(&texture, None, Some(&mut uav))?;
        Ok(Tex { srv: srv.expect("created"), uav: uav.expect("created"), w, h })
    }
}

/// The pre-pass's textures for one source size.
struct Sized {
    key: (u32, u32),
    /// Half-res luma pyramids: A's and B's, swapped on each new game frame.
    lum: [[Tex; LEVELS]; 2],
    /// Scratch: one block field per level.
    flow: [Tex; LEVELS],
    /// This pair's block field after the median, and last pair's (a candidate for this one).
    block: [Tex; 2],
    /// This pair's per-pixel field, at half res.
    dense: Tex,
    /// Mean A, mean B, mean |A − B|, mean block residual.
    global: Tex,
}

impl Sized {
    fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self> {
        let mut sizes = [(0u32, 0u32); LEVELS];
        let (mut lw, mut lh) = (w.div_ceil(2), h.div_ceil(2));
        for size in sizes.iter_mut() {
            *size = (lw, lh);
            lw = lw.div_ceil(2);
            lh = lh.div_ceil(2);
        }
        let levels = |f: &dyn Fn(u32, u32) -> Result<Tex>| -> Result<[Tex; LEVELS]> {
            let v: Vec<Tex> = sizes.iter().map(|&(lw, lh)| f(lw, lh)).collect::<Result<_>>()?;
            Ok(v.try_into().ok().expect("LEVELS"))
        };
        let luma = |w, h| tex(device, w, h, DXGI_FORMAT_R8_UNORM);
        let field = |w, h| tex(device, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT);
        let (bw, bh) = (sizes[0].0.div_ceil(8), sizes[0].1.div_ceil(8));
        Ok(Self {
            key: (w, h),
            lum: [levels(&luma)?, levels(&luma)?],
            flow: levels(&|w: u32, h: u32| field(w.div_ceil(8), h.div_ceil(8)))?,
            block: [field(bw, bh)?, field(bw, bh)?],
            dense: field(sizes[0].0, sizes[0].1)?,
            global: tex(device, 1, 1, DXGI_FORMAT_R32G32B32A32_FLOAT)?,
        })
    }
}

/// A new game frame: its stamps and its moment on the game's own clock.
#[derive(Clone, Copy)]
struct Real {
    stamps: Stamps,
    moment: f64,
}

/// A new game frame uploaded on arrival (so the capture's sample goes back to the card at once),
/// waiting for its turn as B.
struct Waiting {
    planes: Planes,
    info: FrameInfo,
    real: Real,
}

/// The monitor's refresh, looked up again every second (a new monitor or mode only retargets).
struct Refresh {
    hz: f64,
    checked: Option<Instant>,
}

impl Refresh {
    fn follow(&mut self, r: &Renderer) {
        if self.checked.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.checked = Some(Instant::now());
        if let Some(hz) = refresh_rate(r) {
            self.hz = hz;
        }
    }

    fn period(&self) -> f64 {
        1.0 / self.hz.max(1.0)
    }
}

/// The refresh rate of the monitor the video surface is on.
fn refresh_rate(r: &Renderer) -> Option<f64> {
    unsafe {
        let monitor = MonitorFromWindow(r.surface.child, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
            return None;
        }
        let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        if !EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool() {
            return None;
        }
        // 0 and 1 mean "the hardware's default".
        (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency as f64)
    }
}

/// Frame generation's state on the video thread. Dropped when it turns Off, with every texture it
/// made: Off has none.
struct Generator<'s> {
    shaders: &'s Shaders,
    sized: Option<Sized>,
    /// A's upload planes; B's are the renderer's own.
    a_planes: Option<Planes>,
    /// The Video format the history and the cadence are for.
    format: Option<(PixelFormat, u32, u32, u64)>,
    cadence: Cadence,
    clock: GameClock,
    /// The last new frame's luma grid, for the repeat test.
    grid: Option<Vec<u8>>,
    /// Each recent new frame's arrival minus its moment.
    lags: VecDeque<f64>,
    hold: Option<Hold>,
    /// New game frames taken from the slot, uploaded into planes of their own, waiting for their
    /// turn as B; and a set of planes to reuse.
    waiting: VecDeque<Waiting>,
    spare: Option<Planes>,
    a: Option<Real>,
    b: Option<Real>,
    info: Option<FrameInfo>,
    /// Which of `Sized::lum` is B's, and which of `Sized::block` is this pair's field.
    lum_b: usize,
    block_cur: usize,
    /// Last pair's field is there to be a candidate.
    field_history: bool,
    /// This pair has a motion field.
    flow_valid: bool,
    last_capture_at: f64,
    /// Frames shown as with it Off, held by the delay stage.
    held: PictureDelay<Frame>,
    refresh: Refresh,
    /// The capture time of the last real frame timed to the screen.
    timed: f64,
    pending: VecDeque<(u32, Stamps)>,
    last_sync: Option<(u32, f64)>,
    period: f64,
    /// Presents since `counted_since`, and the shown rate from the last full second.
    presents: u32,
    counted_since: Instant,
    shown_fps: Option<f64>,
    reported: bool,
    /// A refresh reached B's moment with no new frame waiting.
    starved: bool,
    /// Which refreshes move the picture on under a Target, and the moment last shown.
    pace: rules::Pace,
    shown_moment: Option<f64>,
}

/// Runs Frame generation until it turns Off or the slot closes.
pub(super) fn run(r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &Arc<VideoShared>, shaders: &Shaders) -> Result<Ended> {
    let mut g = Generator::new(shaders);
    r.pending.clear();
    loop {
        if !lock(&shared.framegen).on {
            g.leave(r);
            drop(g);
            // Its textures go back to the driver now, not ~5 s later (#239): Off has none.
            super::trim(&r.device, &r.context);
            return Ok(Ended::Off);
        }
        g.refresh.follow(r);
        let aim = lock(&shared.framegen).target;
        let state = g.state(aim);
        {
            let mut framegen = lock(&shared.framegen);
            framegen.state = state;
            framegen.refresh_hz = g.refresh.hz;
        }
        // Minimised, generation pauses (frames show as with it Off, unseen).
        let paused = rules::reset_for(rules::Event::Minimised).pause && unsafe { IsIconic(r.surface.parent) }.as_bool();
        let closed = if matches!(state, State::Generating { .. }) && !paused { g.each_refresh(r, slot, shared)? } else { g.as_with_it_off(r, slot, shared) };
        if closed {
            return Ok(Ended::Closed);
        }
    }
}

impl<'s> Generator<'s> {
    fn new(shaders: &'s Shaders) -> Self {
        Self {
            shaders,
            sized: None,
            a_planes: None,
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
            lum_b: 0,
            block_cur: 0,
            field_history: false,
            flow_valid: false,
            last_capture_at: host_seconds(),
            held: PictureDelay::default(),
            refresh: Refresh { hz: 60.0, checked: None },
            timed: 0.0,
            pending: VecDeque::new(),
            last_sync: None,
            period: 0.0,
            presents: 0,
            counted_since: Instant::now(),
            shown_fps: None,
            reported: false,
            starved: false,
            pace: rules::Pace::default(),
            shown_moment: None,
        }
    }

    /// What it's doing: finding the cadence, generating, or nothing to add.
    fn state(&mut self, aim: Option<f64>) -> State {
        let Some(rate) = self.cadence.rate() else { return State::Finding };
        // With a Target, that's the rate to fill.
        let fill = aim.map_or(self.refresh.hz, |aim| aim.min(self.refresh.hz));
        if rules::nothing_to_add(rate, fill) {
            return State::NothingToAdd { game: rate, by_target: aim.is_some_and(|aim| aim < self.refresh.hz) };
        }
        // The hold is set once the lags have been measured on the locked clock for a second: the
        // ones from before the lock follow a different clock (at 1080p50 they once left the
        // margin 5 ms short, and every third game frame came in late).
        if self.hold.is_none() {
            if (self.lags.len() as f64) < rate * rules::SETTLE {
                return State::Finding;
            }
            self.hold = Some(Hold::for_lock(rate, self.lags.make_contiguous(), self.refresh.period()));
        }
        let hold = self.hold.expect("set above");
        // A window on a slower second screen still wakes at the main screen's rate, and the extra
        // presents never reach the screen: what's shown is at most its own refresh.
        State::Generating { game: rate, shown: self.shown_fps.map_or(fill, |shown| shown.min(fill)), added: hold.lag }
    }

    /// Back to Off: the last picture stays as it is; everything made here goes.
    fn leave(&mut self, r: &mut Renderer) {
        // Whatever's held still shows, as Off would.
        if let Some(frame) = self.held.drain().last() {
            let _ = r.draw(Some(&frame));
        }
        unbind(&r.context);
    }

    fn capture_interval(&self) -> f64 {
        1.0 / self.cadence.capture_rate().filter(|r| *r > 1.0).unwrap_or(60.0)
    }

    /// The history goes (No signal, the card unplugged, a new Video format): real frames only
    /// until there's a pair again.
    fn drop_history(&mut self) {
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
    fn judge(&mut self, frame: &Frame) -> Option<f64> {
        let f = frame.format;
        // The frame rate is part of it: 1440p30 -> 1440p25 kept the 30 fps lock for seconds, and
        // new frames came in at 25 against a 30 fps clock, each one counted late (#265).
        let key = (f.pixel_format, f.width, f.height, (f.fps * 1000.0).round() as u64);
        if self.format != Some(key) {
            // A new Video format or Source: the history goes and the cadence locks again.
            let reset = rules::reset_for(rules::Event::NewFormat);
            if reset.drop_history {
                self.drop_history();
            }
            if reset.lock_again {
                self.cadence.reset();
                self.clock.reset();
                self.lags.clear();
                self.hold = None;
                self.grid = None;
            }
            self.format = Some(key);
        }
        let (w, h) = (f.width as usize, f.height as usize);
        let step = match f.pixel_format {
            PixelFormat::Nv12 => Some(1),
            PixelFormat::Yuy2 => Some(2),
            // Compressed: no luma without decoding, so every capture counts as new.
            PixelFormat::Mjpeg => None,
        };
        let grid = step.and_then(|step| frame.with_pixels(|bytes, pitch| rules::luma_grid(w, h, |x, y| bytes.get(y * pitch + x * step).copied().unwrap_or(0))).ok());
        let new = match (&grid, &self.grid) {
            (Some(now), Some(last)) => rules::change(last, now).is_none_or(|c| !rules::is_repeat(c)),
            _ => true,
        };
        if new && grid.is_some() {
            self.grid = grid;
        }
        let capture = frame.stamps.capture;
        if let Some(rate) = self.cadence.capture(capture, new) {
            // A new lock: its hold is set from the lags measured from now on, and stays until the
            // next one.
            self.lags.clear();
            self.hold = None;
            crate::log::info("video", format!("Frame generation locked to {rate:.2} fps"));
        }
        if !(new || self.cadence.every_capture()) {
            return None;
        }
        let moment = self.clock.new_frame(capture, self.cadence.rate());
        self.lags.push_back(frame.stamps.arrival - moment);
        while self.lags.len() > LAGS {
            self.lags.pop_front();
        }
        Some(moment)
    }

    /// One step while frames show as with it Off: the newest frame on arrival, through the delay
    /// stage. Returns `true` once the slot is closed.
    fn as_with_it_off(&mut self, r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &VideoShared) -> bool {
        // Leaving generation: the pair is gone, and the next frame shows as Off would.
        if self.b.is_some() || !self.waiting.is_empty() {
            self.drop_history();
        }
        let delay = lock(&shared.delay).seconds(self.capture_interval());
        let wait = self.held.next_due(delay).map_or(Duration::from_millis(100), |due| Duration::from_secs_f64((due - host_seconds()).clamp(0.0, 0.1)));
        match slot.take_timeout(wait) {
            Taken::Frame(frame) => {
                self.last_capture_at = host_seconds();
                self.judge(&frame);
                self.held.push(frame);
            }
            Taken::TimedOut => {}
            Taken::Closed => return true,
        }
        let (due, skipped) = self.held.take_due(host_seconds(), delay);
        if skipped > 0 {
            lock(&shared.stats).dropped(skipped);
        }
        if let Some(frame) = due
            && let Err(error) = r.draw(Some(&frame))
            && !std::mem::replace(&mut self.reported, true)
        {
            eprintln!("video: {error}");
        }
        false
    }

    /// How far each refresh's moment trails the host clock: the hold, through the picture-delay
    /// stage it shares with Buffering and a negative A/V sync offset (§3.3).
    fn behind(&self, shared: &VideoShared) -> f64 {
        let hold = self.hold.unwrap_or_else(|| Hold::for_lock(self.cadence.rate().unwrap_or(60.0), &[], self.refresh.period()));
        let delay = *lock(&shared.delay);
        let buffering = delay.buffering_frames.min(2) as f64 * self.capture_interval();
        hold.behind(rules::stage(hold.added, buffering, delay.av_sync_offset_ms).picture)
    }

    /// One refresh while generating. Returns `true` once the slot is closed.
    fn each_refresh(&mut self, r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &VideoShared) -> Result<bool> {
        // The held moment's still is cheaper than waking every refresh with nothing new to show.
        if self.b.is_none() && self.waiting.is_empty() || host_seconds() - self.last_capture_at > QUIET {
            if self.b.is_some() && host_seconds() - self.last_capture_at > QUIET {
                // No signal, or the card went: the last real frame stays, never a generated one.
                let reset = rules::reset_for(rules::Event::Unplugged);
                if reset.last_real_frame {
                    let target = r.target()?;
                    self.draw(r, &target, shared, 1.0)?;
                    unsafe { r.swap_chain.Present(1, DXGI_PRESENT(0)).ok()? };
                }
                self.drop_history();
            }
            match slot.take_timeout(Duration::from_millis(100)) {
                Taken::Frame(frame) => self.take_from_slot(r, frame)?,
                Taken::TimedOut => return Ok(false),
                Taken::Closed => return Ok(true),
            }
            if self.waiting.is_empty() {
                return Ok(false);
            }
        }

        unsafe { WaitForSingleObjectEx(r.frame_latency, 1000, true) };
        let now = host_seconds();
        r.follow_window_size()?;
        let target = r.target()?;
        match slot.take_timeout(Duration::ZERO) {
            Taken::Frame(frame) => self.take_from_slot(r, frame)?,
            Taken::TimedOut => {}
            Taken::Closed => return Ok(true),
        }
        if !matches!(self.state(lock(&shared.framegen).target), State::Generating { .. }) {
            // A new Video format or a new lock with nothing to add: show it as with it Off.
            return Ok(false);
        }

        let moment = now - self.behind(shared);
        // Catching up after a stall: only the newest due frame is worth a pre-pass.
        while self.waiting.len() >= 2 && self.waiting[1].real.moment <= moment {
            self.spare = self.waiting.pop_front().map(|w| w.planes);
            lock(&shared.stats).dropped(1);
        }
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
                    self.take_in(r, next)?;
                }
                None => self.starved = self.b.is_some(),
            }
        }

        // With a Target below the refresh, only some refreshes move the picture on, spread as
        // evenly as whole refreshes allow; the rest show the same moment again.
        let aim = lock(&shared.framegen).target;
        let new_picture = self.pace.tick(aim, self.refresh.hz) || self.shown_moment.is_none();
        if new_picture {
            self.shown_moment = Some(moment);
        }
        let moment = self.shown_moment.unwrap_or(moment);
        let phase = match (self.a, self.b) {
            (Some(a), Some(b)) => rules::phase(moment, a.moment, b.moment, self.clock.interval(self.cadence.rate())),
            _ => 1.0,
        };
        self.draw(r, &target, shared, phase)?;
        unsafe { r.swap_chain.Present(1, DXGI_PRESENT(0)).ok()? };
        self.count_picture(new_picture);
        // Each real frame is timed to when its own moment is on screen: A's moment has passed
        // once this refresh is past phase 0 (a new B is taken in just as it does), B's at phase 1.
        for real in [self.a, self.b].into_iter().flatten() {
            if moment >= real.moment && real.stamps.capture > self.timed {
                self.timed = real.stamps.capture;
                if let Ok(id) = unsafe { r.swap_chain.GetLastPresentCount() } {
                    self.pending.push_back((id, real.stamps));
                }
            }
        }
        self.match_presents(r, shared);
        Ok(false)
    }

    /// A capture from the slot: a new game frame is uploaded into planes of its own and waits for
    /// its turn; a repeat goes.
    fn take_from_slot(&mut self, r: &mut Renderer, frame: Frame) -> Result<()> {
        self.last_capture_at = host_seconds();
        let Some(moment) = self.judge(&frame) else { return Ok(()) };
        // More than this waiting means the hold can't keep up: the oldest goes.
        if self.waiting.len() >= 2 {
            self.spare = self.waiting.pop_front().map(|w| w.planes);
        }
        let mut planes = self.spare.take();
        let (width, height) = r.upload_to(&mut planes, &frame)?;
        let info = FrameInfo { width, height, layout: layout(frame.format.pixel_format), os_squeezed: false };
        self.waiting.push_back(Waiting { planes: planes.expect("uploaded"), info, real: Real { stamps: frame.stamps, moment } });
        Ok(())
    }

    /// Counts the pictures shown, for the shown rate: every refresh, or with a Target only those
    /// that move the picture on.
    fn count_picture(&mut self, new_picture: bool) {
        self.presents += new_picture as u32;
        let elapsed = self.counted_since.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            self.shown_fps = Some(self.presents as f64 / elapsed);
            self.presents = 0;
            self.counted_since = Instant::now();
        }
    }

    /// A new game frame becomes B: the planes rotate (B's become A's, the old A's are kept for the
    /// next upload), then the pre-pass builds B's pyramid and the motion field from A to B.
    fn take_in(&mut self, r: &mut Renderer, next: Waiting) -> Result<()> {
        let Waiting { planes, info, real } = next;
        let old_a = std::mem::replace(&mut self.a_planes, r.planes.replace(planes));
        if old_a.is_some() {
            self.spare = old_a;
        }
        let (w, h) = (info.width, info.height);
        if self.info.is_some_and(|i| (i.width, i.height, i.layout) != (w, h, info.layout)) || self.a_planes.as_ref().is_some_and(|a| a.key != r.planes.as_ref().expect("uploaded").key) {
            // The picture changed shape: no pair across it.
            self.a = None;
            self.b = None;
            self.field_history = false;
        }
        self.info = Some(info);
        if self.sized.as_ref().map(|s| s.key) != Some((w, h)) {
            self.sized = None;
            self.sized = Some(Sized::new(&r.device, w, h)?);
            self.field_history = false;
        }
        self.a = self.b;
        self.b = Some(real);
        self.lum_b = 1 - self.lum_b;
        self.pre_pass(r, info)
    }

    /// The motion pre-pass for the pair (A, B) (ADR 0003).
    fn pre_pass(&mut self, r: &Renderer, info: FrameInfo) -> Result<()> {
        let sized = self.sized.as_ref().expect("made in take_in");
        let b = r.planes.as_ref().expect("uploaded");
        let pair = self.a.is_some().then_some((self.block_cur, self.field_history));
        self.flow_valid = pre_pass(self.shaders, &r.context, &r.pass.bilinear, sized, self.lum_b, b, info, pair)?;
        if self.flow_valid {
            self.block_cur = 1 - self.block_cur;
            self.field_history = true;
        }
        Ok(())
    }

    /// This refresh's picture at `phase` between A and B: the video pass in its blend mode.
    fn draw(&self, r: &Renderer, target: &ID3D11RenderTargetView, shared: &VideoShared, phase: f64) -> Result<()> {
        let (Some(info), Some(b), Some(sized)) = (self.info, r.planes.as_ref(), self.sized.as_ref()) else {
            unsafe { r.context.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]) };
            return Ok(());
        };
        let settings = *lock(&shared.picture);
        let plan = picture::plan(info, &settings, (r.size.0 as f64, r.size.1 as f64));
        let a = if self.a.is_some() { self.a_planes.as_ref().unwrap_or(b) } else { b };
        let phase = if self.a.is_some() { phase } else { 1.0 };
        blend(self.shaders, &r.pass, &r.context, target, &plan, a, b, sized, phase, self.flow_valid)
    }

    /// Matches recorded presents to DXGI's frame statistics, every refresh: the present that
    /// reached the screen gets its vblank time; one the statistics skipped over gets it
    /// extrapolated from the refresh period.
    fn match_presents(&mut self, r: &Renderer, shared: &VideoShared) {
        let mut fs = DXGI_FRAME_STATISTICS::default();
        if unsafe { r.swap_chain.GetFrameStatistics(&mut fs) }.is_err() || fs.SyncQPCTime == 0 {
            // No statistics (a composed window): the time of the Present call, marked as estimated.
            let mut stats = lock(&shared.stats);
            for (_, stamps) in self.pending.drain(..) {
                stats.presented_held(stamps, host_seconds(), true);
            }
            return;
        }
        let frequency = {
            let mut f = 0i64;
            let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
            f.max(1) as f64
        };
        let at = fs.SyncQPCTime as f64 / frequency;
        if let Some((count, t)) = self.last_sync
            && fs.PresentCount > count
            && at > t
        {
            let p = (at - t) / (fs.PresentCount - count) as f64;
            self.period = if self.period == 0.0 { p } else { self.period + 0.05 * (p - self.period) };
        }
        self.last_sync = Some((fs.PresentCount, at));
        let mut stats = lock(&shared.stats);
        while let Some(&(id, stamps)) = self.pending.front() {
            if id > fs.PresentCount {
                break;
            }
            self.pending.pop_front();
            stats.presented_held(stamps, at - (fs.PresentCount - id) as f64 * self.period, false);
        }
        while self.pending.len() > 16 {
            self.pending.pop_front();
        }
    }
}

/// The motion pre-pass (ADR 0003): B's half-res luma pyramid from its own first plane into
/// `sized.lum[lum_b]`, then, when there's a pair (`pair`: which block field is last pair's, and
/// whether it holds one), the motion field from A (the other pyramid) to B. Returns whether a field
/// was made.
#[allow(clippy::too_many_arguments)]
fn pre_pass(sh: &Shaders, ctx: &ID3D11DeviceContext, sampler: &ID3D11SamplerState, sized: &Sized, lum_b: usize, b: &Planes, info: FrameInfo, pair: Option<(usize, bool)>) -> Result<bool> {
    unsafe {
        ctx.OMSetRenderTargets(None, None);
        ctx.CSSetSamplers(0, Some(&[Some(sampler.clone())]));
        ctx.CSSetConstantBuffers(0, Some(&[Some(sh.cs.clone())]));
    }
    let (lb, la) = (&sized.lum[lum_b], &sized.lum[1 - lum_b]);
    let l0 = [lb[0].w as f32, lb[0].h as f32, 0.0, 0.0];
    let layout_code = match info.layout {
        Layout::Nv12 => 0.0,
        Layout::Yuy2 => 1.0,
        Layout::Ycbcr444 => 2.0,
    };
    let plane = b.views[0].clone().expect("view");
    dispatch(
        sh,
        ctx,
        &sh.luma,
        [[lb[0].w as f32, lb[0].h as f32, info.width as f32, info.height as f32], [0.0; 4], [0.0, 0.0, 0.0, layout_code], [0.0; 4]],
        &[(0, &plane)],
        (0, &lb[0]),
        (lb[0].w.div_ceil(8), lb[0].h.div_ceil(8)),
    )?;
    for k in 1..LEVELS {
        let size = [lb[k].w as f32, lb[k].h as f32, lb[k - 1].w as f32, lb[k - 1].h as f32];
        dispatch(sh, ctx, &sh.luma_down, [size, [0.0; 4], [0.0; 4], [0.0; 4]], &[(2, &lb[k - 1].srv)], (0, &lb[k]), (lb[k].w.div_ceil(8), lb[k].h.div_ceil(8)))?;
    }
    let Some((last, has_last)) = pair else { return Ok(false) };
    // Coarse to fine, two-way block matching, with last pair's field as a candidate.
    let history = has_last.then_some(&sized.block[last]);
    for k in (0..LEVELS).rev() {
        let coarsest = k == LEVELS - 1;
        let f = &sized.flow[k];
        let size = [f.w as f32, f.h as f32, lb[k].w as f32, lb[k].h as f32];
        let search = if coarsest { [8.0, 1.0, 0.0005, 0.9] } else { [2.0, 0.0, 0.002, 0.9] };
        let extra = [if k == 0 { 1.0 } else { 0.0 }, 1.0, history.is_some() as u8 as f32, 0.0];
        let mut inputs = vec![(1, &la[k].srv), (2, &lb[k].srv)];
        if !coarsest {
            inputs.push((3, &sized.flow[k + 1].srv));
        }
        if let Some(h) = history {
            inputs.push((4, &h.srv));
        }
        dispatch(sh, ctx, &sh.motion, [size, search, extra, l0], &inputs, (1, f), (f.w, f.h))?;
    }
    let out = &sized.block[1 - last];
    dispatch(sh, ctx, &sh.median, [[out.w as f32, out.h as f32, out.w as f32, out.h as f32], [0.0; 4], [0.0; 4], [0.0; 4]], &[(3, &sized.flow[0].srv)], (1, out), (out.w.div_ceil(8), out.h.div_ceil(8)))?;
    dispatch(
        sh,
        ctx,
        &sh.select,
        [[la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], [0.0; 4]],
        &[(1, &la[0].srv), (2, &lb[0].srv), (3, &out.srv)],
        (1, &sized.dense),
        (la[0].w.div_ceil(8), la[0].h.div_ceil(8)),
    )?;
    let top = LEVELS - 1;
    dispatch(
        sh,
        ctx,
        &sh.global,
        [[1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [1.0, 0.0, 0.0, 0.0], [0.0; 4]],
        &[(1, &la[top].srv), (2, &lb[top].srv), (3, &out.srv)],
        (2, &sized.global),
        (1, 1),
    )?;
    Ok(true)
}

fn dispatch(
    sh: &Shaders,
    ctx: &ID3D11DeviceContext,
    shader: &ID3D11ComputeShader,
    params: [[f32; 4]; 4],
    inputs: &[(u32, &ID3D11ShaderResourceView)],
    output: (u32, &Tex),
    groups: (u32, u32),
) -> Result<()> {
    write(ctx, &sh.cs, &params)?;
    unsafe {
        ctx.CSSetShader(shader, None);
        for &(slot, srv) in inputs {
            ctx.CSSetShaderResources(slot, Some(&[Some(srv.clone())]));
        }
        let uav = [Some(output.1.uav.clone())];
        ctx.CSSetUnorderedAccessViews(output.0, 1, Some(uav.as_ptr()), None);
        ctx.Dispatch(groups.0.max(1), groups.1.max(1), 1);
        // Unbound, so the output can be read and the inputs written next.
        let none: [Option<ID3D11UnorderedAccessView>; 1] = [None];
        ctx.CSSetUnorderedAccessViews(output.0, 1, Some(none.as_ptr()), None);
        ctx.CSSetShaderResources(0, Some(&[None, None, None, None, None]));
    }
    Ok(())
}

/// The video pass in its blend mode: the picture at `phase` between `a` and `b` along the field
/// in `sized`, through `plan`, into `target`.
#[allow(clippy::too_many_arguments)]
fn blend(sh: &Shaders, pass: &VideoPass, ctx: &ID3D11DeviceContext, target: &ID3D11RenderTargetView, plan: &Plan, a: &Planes, b: &Planes, sized: &Sized, phase: f64, flow_valid: bool) -> Result<()> {
    write(ctx, &pass.params, &plan.params)?;
    write(ctx, &sh.blend_params, &[phase as f32, flow_valid as u8 as f32, 0.0, 0.0])?;
    let second = |p: &Planes| p.views.get(1).unwrap_or(&p.views[0]).clone();
    unsafe {
        ctx.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]);
        let vp = plan.viewport;
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: vp.x as f32, TopLeftY: vp.y as f32, Width: vp.width as f32, Height: vp.height as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
        ctx.RSSetState(&pass.rasterizer);
        ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&pass.vertex_shader, None);
        ctx.PSSetShader(&sh.blend, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(pass.params.clone()), Some(sh.blend_params.clone())]));
        ctx.PSSetSamplers(0, Some(&[Some(pass.bilinear.clone())]));
        ctx.PSSetShaderResources(0, Some(&[b.views[0].clone(), second(b), a.views[0].clone(), second(a), Some(sized.dense.srv.clone()), Some(sized.global.srv.clone())]));
        ctx.Draw(3, 0);
    }
    unbind(ctx);
    Ok(())
}

/// Unbinds the blend mode's inputs, so the pre-pass can write them and Off holds none of them.
fn unbind(ctx: &ID3D11DeviceContext) {
    unsafe { ctx.PSSetShaderResources(0, Some(&[None, None, None, None, None, None])) };
}

#[cfg(test)]
mod gpu_tests {
    //! The pre-pass and the blend mode on WARP, offscreen: a textured patch moving 8 px between A
    //! and B must come out halfway at phase 0.5, and the ends must be the real frames.
    use super::super::{create_device_of, write_rows};
    use super::*;
    use crate::video::picture::{PictureSettings, TargetRatio};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    const W: u32 = 256;
    const H: u32 = 144;

    /// NV12 planes: a still gradient with a 64×64 textured patch whose left edge is at `x`, and a
    /// still "HUD" bar along the top.
    fn picture(x: u32) -> (Vec<u8>, Vec<u8>) {
        let hash = |a: u32, b: u32| ((a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)) % 160) as u8 + 48;
        let mut y = vec![0u8; (W * H) as usize];
        for row in 0..H {
            for col in 0..W {
                let gradient = (40 + col / 4) as u8;
                let inside = (x..x + 64).contains(&col) && (40..104).contains(&row);
                let hud = row < 12 && (16..120).contains(&col);
                y[(row * W + col) as usize] = if hud { 235 } else if inside { hash((col - x) / 3, row / 3) } else { gradient };
            }
        }
        (y, vec![128u8; (W * H / 2) as usize])
    }

    fn planes(device: &ID3D11Device, context: &ID3D11DeviceContext, (y, uv): &(Vec<u8>, Vec<u8>)) -> Planes {
        let planes = Planes::new(device, Layout::Nv12, W, H).unwrap();
        write_rows(context, &planes.textures[0], y, W as usize, W as usize, H as usize).unwrap();
        write_rows(context, &planes.textures[1], uv, W as usize, W as usize, (H / 2) as usize).unwrap();
        planes
    }

    struct Target {
        texture: ID3D11Texture2D,
        view: ID3D11RenderTargetView,
    }

    fn target(device: &ID3D11Device) -> Target {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            let (mut texture, mut view) = (None, None);
            device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap();
            let texture = texture.unwrap();
            device.CreateRenderTargetView(&texture, None, Some(&mut view)).unwrap();
            Target { texture, view: view.unwrap() }
        }
    }

    /// The target's green channel (grey pictures: the luma, after colour).
    fn read(device: &ID3D11Device, context: &ID3D11DeviceContext, target: &Target) -> Vec<f32> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            target.texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging)).unwrap();
            let staging = staging.unwrap();
            context.CopyResource(&staging, &target.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
            let mut out = Vec::new();
            for row in 0..H as usize {
                let line = std::slice::from_raw_parts((mapped.pData as *const u8).add(row * mapped.RowPitch as usize), W as usize * 4);
                out.extend(line.chunks(4).map(|p| p[1] as f32));
            }
            context.Unmap(&staging, 0);
            out
        }
    }

    /// Mean |a − b| over the rows the patch moves in, in 8-bit levels.
    fn mean_diff(a: &[f32], b: &[f32]) -> f32 {
        let rows = 40..104usize;
        let n = rows.len() * W as usize;
        rows.flat_map(|row| (0..W as usize).map(move |col| row * W as usize + col)).map(|i| (a[i] - b[i]).abs()).sum::<f32>() / n as f32
    }

    fn setup() -> (ID3D11Device, ID3D11DeviceContext, Shaders, VideoPass, FrameInfo, Plan, Sized) {
        let (device, context) = create_device_of(D3D_DRIVER_TYPE_WARP).expect("WARP device");
        let shaders = Shaders::new(&device, &compile_all().expect("Frame generation's shaders compile")).unwrap();
        let pass = VideoPass::new(&device).unwrap();
        let info = FrameInfo { width: W, height: H, layout: Layout::Nv12, os_squeezed: false };
        let settings = PictureSettings { target_ratio: TargetRatio(W as f64 / H as f64), ..Default::default() };
        let plan = picture::plan(info, &settings, (W as f64, H as f64));
        let sized = Sized::new(&device, W, H).unwrap();
        (device, context, shaders, pass, info, plan, sized)
    }

    #[test]
    fn a_moving_patch_comes_out_halfway_and_the_ends_are_the_real_frames() {
        let (device, context, shaders, pass, info, plan, sized) = setup();
        let (a, b, middle) = (planes(&device, &context, &picture(80)), planes(&device, &context, &picture(88)), planes(&device, &context, &picture(84)));
        let out = target(&device);
        let today = |p: &Planes| {
            pass.encode(&context, &out.view, p, &plan).unwrap();
            read(&device, &context, &out)
        };
        let (real_a, real_b, real_middle) = (today(&a), today(&b), today(&middle));

        // The pyramid of A, then that of B with the field from A to B.
        assert!(!pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None).unwrap(), "one frame: no field");
        assert!(pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false))).unwrap());
        let at = |phase: f64, flow: bool| {
            blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, phase, flow).unwrap();
            read(&device, &context, &out)
        };
        assert!(mean_diff(&at(1.0, true), &real_b) < 0.01, "phase 1 is B, exactly as with it Off");
        assert!(mean_diff(&at(0.0, true), &real_a) < 0.01, "phase 0 is A");
        let flow = at(0.5, true);
        let plain = at(0.5, false);
        let (flow_error, blend_error) = (mean_diff(&flow, &real_middle), mean_diff(&plain, &real_middle));
        assert!(flow_error < blend_error * 0.35, "halfway along the motion: {flow_error:.2} levels off, a plain blend {blend_error:.2}");
        // The HUD bar doesn't move.
        let hud: f32 = (2..10).map(|row| (flow[row * W as usize + 60] - real_middle[row * W as usize + 60]).abs()).sum();
        assert!(hud < 8.0, "{hud}");
    }

    /// NV12 planes: a fine, busy texture (leaves, gravel) panned by `pan`, behind a 64×64
    /// textured patch whose left edge is at `x` (a character the camera follows while it turns).
    fn busy(pan: i32, x: u32) -> (Vec<u8>, Vec<u8>) {
        let hash = |a: u32, b: u32| ((a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)) % 160) as u8 + 48;
        let mut y = vec![0u8; (W * H) as usize];
        for row in 0..H {
            for col in 0..W {
                let u = (col as i32 - pan + 1000) as u32;
                let inside = (x..x + 64).contains(&col) && (40..104).contains(&row);
                let ground = (hash(u / 2, row / 2) as u32 + hash(u / 5 + 7, row / 5 + 3) as u32) / 2;
                y[(row * W + col) as usize] = if inside { hash((col - x) / 3, row / 3) } else { ground as u8 };
            }
        }
        (y, vec![128u8; (W * H / 2) as usize])
    }

    /// How many pixels are torn: more than 48 levels off both the true middle picture and a plain
    /// cross-fade (the fallback where motion can't be trusted, soft rather than torn).
    fn torn(picture: &[f32], truth: &[f32], plain: &[f32]) -> usize {
        picture.iter().zip(truth).zip(plain).filter(|((p, t), c)| (*p - *t).abs() > 48.0 && (*p - *c).abs() > 48.0).count()
    }

    #[test]
    fn a_busy_pan_behind_a_moving_patch_doesnt_tear() {
        // #265: on a busy texture single pixels matched by chance and were left unwarped,
        // and per-pixel vector choices broke the patch's edges into fragments.
        let (device, context, shaders, pass, info, plan, sized) = setup();
        let (a, b, middle) = (planes(&device, &context, &busy(0, 80)), planes(&device, &context, &busy(-6, 82)), planes(&device, &context, &busy(-3, 81)));
        let out = target(&device);
        pass.encode(&context, &out.view, &middle, &plan).unwrap();
        let real_middle = read(&device, &context, &out);
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None).unwrap();
        assert!(pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false))).unwrap());
        blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, true).unwrap();
        let flow = read(&device, &context, &out);
        blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, false).unwrap();
        let plain = read(&device, &context, &out);
        let flow_torn = torn(&flow, &real_middle, &plain);
        // 24 with the old per-pixel choices and still test, 1 now.
        assert!(flow_torn < 8, "{flow_torn} torn pixels");
    }

    /// NV12 planes: a flat wall, a textured floor below it, and a thin textured post (8 px wide)
    /// with its left edge at `x`: a fast pan moves the post further than its own width.
    fn post(x: u32) -> (Vec<u8>, Vec<u8>) {
        let hash = |a: u32, b: u32| ((a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)) % 160) as u8 + 48;
        let mut y = vec![0u8; (W * H) as usize];
        for row in 0..H {
            for col in 0..W {
                let on_post = (x..x + 8).contains(&col) && row < 104;
                y[(row * W + col) as usize] = if on_post { 220 - (row % 7) as u8 * 10 } else if row >= 104 { hash(col / 3, row / 3) } else { 90 };
            }
        }
        (y, vec![128u8; (W * H / 2) as usize])
    }

    #[test]
    fn a_thin_post_panning_across_a_flat_wall_isnt_dropped() {
        // #265: where the post is halfway, the flat wall is flat in A and in B alike, and it was
        // judged still and left unwarped: the post vanished from the in-between frame.
        let (device, context, shaders, pass, info, plan, sized) = setup();
        let (a, b, middle) = (planes(&device, &context, &post(100)), planes(&device, &context, &post(124)), planes(&device, &context, &post(112)));
        let out = target(&device);
        pass.encode(&context, &out.view, &middle, &plan).unwrap();
        let real_middle = read(&device, &context, &out);
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None).unwrap();
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false))).unwrap();
        blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, true).unwrap();
        let flow = read(&device, &context, &out);
        // The post's middle position, on the wall, away from its edges.
        let missing = (20..90usize).flat_map(|row| (113..119usize).map(move |col| row * W as usize + col)).filter(|i| (flow[*i] - real_middle[*i]).abs() > 48.0).count();
        // All 420 went with the old still test, and 204 with a 5x5 median of the blocks, which
        // outvotes a post narrower than a block; 120 now. The rest cross-fade on this tiny picture.
        assert!(missing < 200, "{missing} of 420 post pixels missing halfway");
    }

    #[test]
    fn a_scene_cut_shows_a_then_b() {
        let (device, context, shaders, pass, info, plan, sized) = setup();
        let dark = (vec![20u8; (W * H) as usize], vec![128u8; (W * H / 2) as usize]);
        let (a, b) = (planes(&device, &context, &picture(80)), planes(&device, &context, &dark));
        let out = target(&device);
        let today = |p: &Planes| {
            pass.encode(&context, &out.view, p, &plan).unwrap();
            read(&device, &context, &out)
        };
        let (real_a, real_b) = (today(&a), today(&b));
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None).unwrap();
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false))).unwrap();
        let at = |phase: f64| {
            blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, phase, true).unwrap();
            read(&device, &context, &out)
        };
        assert!(mean_diff(&at(0.3), &real_a) < 0.01, "before the middle: A, no blend");
        assert!(mean_diff(&at(0.7), &real_b) < 0.01, "after it: B");
    }
}
