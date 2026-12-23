//! Frame generation on Windows (docs/spec/v1.md §3.3, §3.4; ADR 0003; #265). The video thread runs
//! here while the setting is On, and goes back to today's frame-driven loop when it's Off.
//!
//! The timing (the cadence, the hold, what each refresh takes in and its phase) is shared with macOS
//! in `video::framegen::schedule`; this is the GPU side around it.
//!
//! - **Locked:** the waitable swap chain wakes once per refresh. Each wake takes the newest capture
//!   without blocking; a new game frame is uploaded into planes of its own (so the capture's sample
//!   goes back to the card at once) and waits until the refresh's moment reaches the frame before
//!   it, then gets the motion pre-pass (`framegen.hlsl`). Every refresh draws the video pass's blend
//!   mode (`video.hlsl`, `ps_blend`) at its own phase between A and B and presents with `Present(1)`.
//! - **History in the source's own planes:** B is the renderer's upload planes, A the set before;
//!   each new game frame rotates them, so nothing is copied.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::S_FALSE;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS, DXGI_PRESENT};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::{PCWSTR, Result, s};

use super::super::media::{Frame, PixelFormat, host_seconds};
use super::{Planes, Renderer, VideoPass, compile, compile_source, layout};
use crate::video::framegen::schedule::{Capture, FormatKey, Schedule, Waiting};
use crate::video::framegen::{self as rules, State};
use crate::video::picture::{self, FrameInfo, Layout, Plan};
use crate::video::slot::{FrameSlot, Taken};
use crate::video::timing::Stamps;
use crate::video::{VideoShared, lock};

const SHADER: &str = include_str!("framegen.hlsl");
/// The pyramid's levels. Five, so the coarsest search (±8 texels at 1/32 size, ±256 px of the
/// source) covers a fast camera spin; with four it locked onto a repeating pattern instead (#265).
const LEVELS: usize = 5;

/// The Quality candidate this build runs (#302's prototype, #303's setting): today's Flow, the
/// motion-guarded blend, or Fine motion. The drawer's Quality picks it; `XREVEAL_FG_TIER` still
/// overrides it (`blend`, `flow`, `fine`) as the developer switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tier {
    /// Blend: no motion search. The pre-pass shrinks to the stats kernel; every in-between frame
    /// is the guards and `lerp(A, B, t)` (the blend mode's no-field path, `gen.y < 0.5`).
    Blend,
    /// Flow: today's 8×8 block matching, unchanged — the default.
    Flow,
    /// Fine motion: 4×4 blocks on the finest level (full 8×8 SAD patch), a quarter-texel refine
    /// ring, and the verification mask multiplying the warp weight (#298, §5).
    Fine,
}

impl From<crate::setup::Quality> for Tier {
    fn from(quality: crate::setup::Quality) -> Self {
        match quality {
            crate::setup::Quality::Blend => Tier::Blend,
            crate::setup::Quality::Flow => Tier::Flow,
            crate::setup::Quality::Fine => Tier::Fine,
        }
    }
}

/// The tier the video thread runs: the shared Quality, unless the developer override says
/// otherwise.
fn tier_for(quality: crate::setup::Quality) -> Tier {
    match std::env::var("XREVEAL_FG_TIER").ok().as_deref() {
        Some("blend") => Tier::Blend,
        Some("fine") => Tier::Fine,
        Some("flow") => Tier::Flow,
        _ => quality.into(),
    }
}

/// Why [`run`] returned.
pub(super) enum Ended {
    Closed,
    Off,
}

/// The Fine-motion budget (§4): the fine pre-pass's median per game frame at 1080p, over which
/// the Quality chip hides and the session falls back to Flow. The rig measured 2.99 ms worst case
/// all-moving (#302) and 0.97 ms on the reel's mixed content; 2.5 ms of budget leaves the blend
/// and the presentation their room inside 20%.
const FINE_BUDGET_MS: f64 = 2.5;

/// The one-shot Fine-motion probe (§4, #303): 24 timed pairs of the fine pre-pass at 1080p on the
/// real device, wall clock around a completing query, median per pair. Runs once, while Frame
/// generation is still finding its cadence, so the frames it would have generated don't matter
/// yet. `None` on any failure — Fine then stays offered (the M3 decides its own by hands-on).
fn probe_fine(r: &Renderer, shaders: &Shaders) -> Option<f64> {
    let (w, h) = (1920u32, 1080u32);
    let sized = Sized::new(&r.device, w, h, Tier::Fine).ok()?;
    let planes = Planes::new(&r.device, Layout::Nv12, w, h).ok()?;
    let (luma, chroma) = probe_frame(w as usize, h as usize);
    super::write_rows(&r.context, &planes.textures[0], &luma, w as usize, w as usize, h as usize).ok()?;
    super::write_rows(&r.context, &planes.textures[1], &chroma, w as usize, w as usize, (h / 2) as usize).ok()?;
    let info = FrameInfo { width: w, height: h, layout: Layout::Nv12, os_squeezed: false };

    let query_desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    let mut query: Option<ID3D11Query> = None;
    unsafe { r.device.CreateQuery(&query_desc, Some(&mut query)) }.ok()?;
    let Some(query) = query else { return None };

    // Eight pairs warm the shaders up untimed; the median of the next 24 is the machine's number.
    let mut times = Vec::with_capacity(24);
    for pair in 0..32 {
        let timed = pair >= 8;
        let start = timed.then(std::time::Instant::now);
        let lum_b = pair % 2;
        let other = 1 - lum_b;
        let result = pre_pass(shaders, &r.context, &r.pass.bilinear, &sized, lum_b, &planes, info, Some((other, true)), Tier::Fine);
        result.ok()?;
        unsafe {
            r.context.End(&query);
            r.context.Flush();
        }
        // Wait for the batch to actually finish, so the clock covers the GPU's work. `Ok(())` is
        // S_OK; `S_FALSE` comes back as the error code while the query is still running.
        loop {
            match unsafe { r.context.GetData(&query, None, 0, 0) } {
                Ok(()) => break,
                Err(error) if error.code() == S_FALSE => std::thread::yield_now(),
                Err(_) => return None,
            }
        }
        if let Some(start) = start {
            times.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    times.sort_by(|a, b| a.total_cmp(b));
    Some(times[times.len() / 2])
}

/// The probe's NV12 frame: full planes (a luma byte per pixel, interleaved chroma for half the
/// rows), with content the search can chew on — its cost doesn't depend on what it finds. The
/// luma plane was once built one byte per *row*, which `write_rows` rightly refused, so the
/// probe never ran on Windows and (with the old `None` rule) hid Fine everywhere.
fn probe_frame(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let luma = (0..w * h).map(|i| ((i % w) * 3 + (i / w) * 7) % 235).map(|v| v as u8).collect();
    (luma, vec![128u8; w * h / 2])
}

/// Whether the probe's answer keeps Fine offered: within budget, or no answer at all — a probe
/// that couldn't run says nothing about the machine, so it never hides Fine (as documented).
fn fine_offered(fine_ms: Option<f64>) -> bool {
    fine_ms.is_none_or(|ms| ms <= FINE_BUDGET_MS)
}

/// The pre-pass's compute shaders and the video pass's blend mode, compiled once.
pub(super) struct Shaders {
    luma: ID3D11ComputeShader,
    luma_down: ID3D11ComputeShader,
    global: ID3D11ComputeShader,
    motion: ID3D11ComputeShader,
    median: ID3D11ComputeShader,
    select: ID3D11ComputeShader,
    /// Fine motion's verification kernel (#298).
    verify: ID3D11ComputeShader,
    blend: ID3D11PixelShader,
    /// A 1×1 R8 texture of 255s: the blend mode's verify slot on the tiers without a
    /// verification mask (Flow, Blend) — the weight must not change there.
    ones: ID3D11ShaderResourceView,
    /// The compute passes' uniforms, and the blend mode's own (phase, field valid).
    cs: ID3D11Buffer,
    blend_params: ID3D11Buffer,
}

/// The shaders' compiled bytecode: the pre-pass's seven compute shaders, then the blend mode.
/// Compiling takes seconds (the motion search unrolls), so it runs off the video thread.
pub(super) type Bytecode = [Vec<u8>; 8];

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
        cs(s!("cs_verify"))?,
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
        unsafe { device.CreatePixelShader(&bytecode[7], None, Some(&mut blend))? };
        Ok(Self {
            luma: cs(&bytecode[0])?,
            luma_down: cs(&bytecode[1])?,
            global: cs(&bytecode[2])?,
            motion: cs(&bytecode[3])?,
            median: cs(&bytecode[4])?,
            select: cs(&bytecode[5])?,
            verify: cs(&bytecode[6])?,
            blend: blend.expect("created"),
            ones: ones(device)?,
            cs: constants(device, 64)?,
            blend_params: constants(device, 16)?,
        })
    }
}

/// A 1×1 R8 texture holding 255 everywhere, read-only.
fn ones(device: &ID3D11Device) -> Result<ID3D11ShaderResourceView> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let pixel = [255u8];
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: pixel.as_ptr() as *const _, SysMemPitch: 1, SysMemSlicePitch: 1 };
        let mut texture = None;
        device.CreateTexture2D(&desc, Some(&init), Some(&mut texture))?;
        let mut view = None;
        device.CreateShaderResourceView(&texture.expect("created"), None, Some(&mut view))?;
        Ok(view.expect("created"))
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

/// The pre-pass's textures for one source size and tier.
struct Sized {
    key: (u32, u32),
    /// Half-res luma pyramids: A's and B's, swapped on each new game frame.
    lum: [[Tex; LEVELS]; 2],
    /// Scratch: one block field per level. None on Blend (no motion search).
    flow: Option<[Tex; LEVELS]>,
    /// This pair's block field after the median, and last pair's (a candidate for this one).
    block: Option<[Tex; 2]>,
    /// This pair's per-pixel field, at half res.
    dense: Option<Tex>,
    /// Fine motion's verification mask, at half res.
    verify: Option<Tex>,
    /// Mean A, mean B, mean |A − B|, mean block residual.
    global: Tex,
}

impl Sized {
    fn new(device: &ID3D11Device, w: u32, h: u32, tier: Tier) -> Result<Self> {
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
        let (flow, block, dense, verify) = match tier {
            Tier::Blend => (None, None, None, None),
            tier => {
                // The finest level's block grid: 4×4 blocks on Fine motion, 8×8 otherwise.
                let at = |lw: u32, lh: u32, k: usize| {
                    if tier == Tier::Fine && k == 0 {
                        (lw.div_ceil(4), lh.div_ceil(4))
                    } else {
                        (lw.div_ceil(8), lh.div_ceil(8))
                    }
                };
                let flow = sizes.iter().enumerate().map(|(k, &(lw, lh))| at(lw, lh, k)).map(|(fw, fh)| field(fw, fh)).collect::<Result<Vec<_>>>()?;
                let flow = flow.try_into().ok().expect("LEVELS");
                let (bw, bh) = at(sizes[0].0, sizes[0].1, 0);
                let dense = field(sizes[0].0, sizes[0].1)?;
                let verify = (tier == Tier::Fine).then(|| tex(device, sizes[0].0, sizes[0].1, DXGI_FORMAT_R8_UNORM)).transpose()?;
                (Some(flow), Some([field(bw, bh)?, field(bw, bh)?]), Some(dense), verify)
            }
        };
        Ok(Self { key: (w, h), lum: [levels(&luma)?, levels(&luma)?], flow, block, dense, verify, global: tex(device, 1, 1, DXGI_FORMAT_R32G32B32A32_FLOAT)? })
    }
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
    /// The timing both OSes share: the cadence, the hold, the waiting frames, A and B.
    schedule: Schedule<Planes, Frame>,
    /// Which of `Sized::lum` is B's, and which of `Sized::block` is this pair's field.
    lum_b: usize,
    block_cur: usize,
    /// The Quality candidate running (#302's prototype switch).
    tier: Tier,
    refresh: Refresh,
    pending: VecDeque<(u32, Stamps)>,
    last_sync: Option<(u32, f64)>,
    period: f64,
    reported: bool,
}

/// Runs Frame generation until it turns Off or the slot closes.
pub(super) fn run(r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &Arc<VideoShared>, shaders: &Shaders) -> Result<Ended> {
    // No vendor engine runs here yet — the D3D11↔D3D12 bridge is parked until a vendor runtime
    // that can create a context exists (#307) — so whatever the UI handed in, xReveal's engine
    // runs, with a plain line. (MetalFX is macOS's own; FSR 3's create faults in AMD's binary.)
    if lock(&shared.framegen).engine != crate::setup::Engine::Ours {
        eprintln!("video: no vendor engine is integrated on Windows yet; xReveal's engine runs");
        lock(&shared.framegen).engine = crate::setup::Engine::Ours;
    }
    // The Fine-motion probe (§4) runs once, before anything generates: over budget, Fine hides
    // and a session that asked for it uses Flow.
    if lock(&shared.framegen).fine_ok.is_none() {
        let fine_ms = probe_fine(r, shaders);
        // Logged like macOS's (generate.rs): without it nothing says whether Fine was hidden.
        match fine_ms {
            Some(ms) => crate::log::info("framegen", &format!("the Fine-motion probe measured {ms:.2} ms a pair (budget {FINE_BUDGET_MS})")),
            None => crate::log::info("framegen", "the Fine-motion probe couldn't run; Fine stays offered"),
        }
        let mut fg = lock(&shared.framegen);
        fg.fine_ok = Some(fine_offered(fine_ms));
        if fg.fine_ok == Some(false) && fg.quality == crate::setup::Quality::Fine {
            fg.quality = crate::setup::Quality::Flow;
        }
    }
    let mut g = Generator::new(shaders, lock(&shared.framegen).quality);
    r.pending.clear();
    loop {
        if !lock(&shared.framegen).on {
            g.leave(r);
            drop(g);
            // Its textures go back to the driver now, not ~5 s later (#239): Off has none.
            super::trim(&r.device, &r.context);
            return Ok(Ended::Off);
        }
        // The Quality applies live (#303): the next pair is made by the new tier, the lock and
        // the hold untouched. The developer override (`XREVEAL_FG_TIER`) still wins.
        let tier = tier_for(lock(&shared.framegen).quality);
        if tier != g.tier {
            g.set_quality(tier);
        }
        g.refresh.follow(r);
        g.schedule.refresh_hz = g.refresh.hz;
        let state = g.schedule.publish(shared);
        // Minimised, generation pauses (frames show as with it Off, unseen).
        let paused = rules::reset_for(rules::Event::Minimised).pause && unsafe { IsIconic(r.surface.parent) }.as_bool();
        let closed = if matches!(state, State::Generating { .. }) && !paused {
            g.each_refresh(r, slot, shared)?
        } else {
            g.settle_presents(r, shared);
            g.as_with_it_off(r, slot, shared)
        };
        if closed {
            return Ok(Ended::Closed);
        }
    }
}

/// How the schedule judges a capture: its Video format, and its luma grid for the repeat test.
fn capture_of(frame: &Frame) -> Capture {
    let f = frame.format;
    let (w, h) = (f.width as usize, f.height as usize);
    let step = match f.pixel_format {
        PixelFormat::Nv12 => Some(1),
        PixelFormat::Yuy2 => Some(2),
        // Compressed: no luma without decoding, so every capture counts as new.
        PixelFormat::Mjpeg => None,
    };
    let grid = step.and_then(|step| frame.with_pixels(|bytes, pitch| rules::luma_grid(w, h, |x, y| bytes.get(y * pitch + x * step).copied().unwrap_or(0))).ok());
    Capture { key: FormatKey::new(layout(f.pixel_format), f.width, f.height, f.fps), grid, stamps: frame.stamps }
}

impl<'s> Generator<'s> {
    fn new(shaders: &'s Shaders, quality: crate::setup::Quality) -> Self {
        Self {
            shaders,
            sized: None,
            a_planes: None,
            schedule: Schedule::new(host_seconds()),
            lum_b: 0,
            block_cur: 0,
            tier: tier_for(quality),
            refresh: Refresh { hz: 60.0, checked: None },
            pending: VecDeque::new(),
            last_sync: None,
            period: 0.0,
            reported: false,
        }
    }

    /// The Quality changed in the drawer (#303): it applies at the next pair. The field textures
    /// are remade for the new tier (the size-change path in `take_in`), and what the old field
    /// held counts for nothing — one refresh blends as a plain crossfade, exactly as when the
    /// cadence hasn't locked. The lock, the hold and the sound delay don't change.
    fn set_quality(&mut self, tier: Tier) {
        if tier != self.tier {
            self.tier = tier;
            self.sized = None;
            self.schedule.field_history = false;
            self.schedule.flow_valid = false;
        }
    }

    /// Back to Off: the last picture stays as it is; everything made here goes.
    fn leave(&mut self, r: &mut Renderer) {
        // Whatever's held still shows, as Off would.
        if let Some(frame) = self.schedule.leave() {
            let _ = r.draw(Some(&frame));
        }
        unbind(&r.context);
    }

    /// One step while frames show as with it Off. Returns `true` once the slot is closed.
    fn as_with_it_off(&mut self, r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &VideoShared) -> bool {
        let reported = &mut self.reported;
        self.schedule.as_with_it_off(slot, shared, host_seconds, capture_of, |frame| {
            if let Err(error) = r.draw(Some(frame))
                && !std::mem::replace(reported, true)
            {
                eprintln!("video: {error}");
            }
        })
    }

    /// One refresh while generating. Returns `true` once the slot is closed.
    fn each_refresh(&mut self, r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &VideoShared) -> Result<bool> {
        // The held moment's still is cheaper than waking every refresh with nothing new to show.
        if self.schedule.idle(host_seconds()) {
            if self.schedule.has_b() && self.schedule.quiet(host_seconds()) {
                // No signal, or the card went: the last real frame stays, never a generated one.
                let reset = rules::reset_for(rules::Event::Unplugged);
                if reset.last_real_frame {
                    let target = r.target()?;
                    self.draw(r, &target, shared, 1.0)?;
                    unsafe { r.swap_chain.Present(1, DXGI_PRESENT(0)).ok()? };
                }
                self.schedule.drop_history();
            }
            match slot.take_timeout(Duration::from_millis(100)) {
                Taken::Frame(frame) => self.take_from_slot(r, frame)?,
                Taken::TimedOut => return Ok(false),
                Taken::Closed => return Ok(true),
            }
            if !self.schedule.has_waiting() {
                return Ok(false);
            }
        }

        r.wait_for_turn();
        let now = host_seconds();
        r.follow_window_size()?;
        let target = r.target()?;
        match slot.take_timeout(Duration::ZERO) {
            Taken::Frame(frame) => self.take_from_slot(r, frame)?,
            Taken::TimedOut => {}
            Taken::Closed => return Ok(true),
        }
        if !matches!(self.schedule.state(lock(&shared.framegen).target), State::Generating { .. }) {
            // A new Video format or a new lock with nothing to add: show it as with it Off. Nothing
            // is presented here, so the next present uses this refresh's wait (#265).
            r.turn.keep();
            return Ok(false);
        }

        let tick = self.schedule.refresh(now, shared);
        if let Some(next) = tick.take_in {
            self.take_in(r, next)?;
        }
        self.draw(r, &target, shared, tick.phase)?;
        unsafe { r.swap_chain.Present(1, DXGI_PRESENT(0)).ok()? };
        // Each real frame is timed to when its own moment is on screen.
        for stamps in self.schedule.shown(tick.moment, tick.new_picture) {
            if let Ok(id) = unsafe { r.swap_chain.GetLastPresentCount() } {
                self.pending.push_back((id, stamps));
            }
        }
        self.match_presents(r, shared);
        Ok(false)
    }

    /// A capture from the slot: a new game frame is uploaded into planes of its own and waits for
    /// its turn; a repeat goes.
    fn take_from_slot(&mut self, r: &mut Renderer, frame: Frame) -> Result<()> {
        let Some((real, mut planes)) = self.schedule.take(host_seconds(), capture_of(&frame)) else { return Ok(()) };
        let (width, height) = r.upload_to(&mut planes, &frame)?;
        let info = FrameInfo { width, height, layout: layout(frame.format.pixel_format), os_squeezed: false };
        self.schedule.push_waiting(Waiting { planes: planes.expect("uploaded"), info, real });
        Ok(())
    }

    /// A new game frame becomes B: the planes rotate (B's become A's, the old A's are kept for the
    /// next upload), then the pre-pass builds B's pyramid and the motion field from A to B.
    fn take_in(&mut self, r: &mut Renderer, next: Waiting<Planes>) -> Result<()> {
        let Waiting { planes, info, .. } = next;
        if let Some(old_a) = std::mem::replace(&mut self.a_planes, r.planes.replace(planes)) {
            self.schedule.give_back(old_a);
        }
        let (w, h) = (info.width, info.height);
        if self.sized.as_ref().map(|s| s.key) != Some((w, h)) {
            self.sized = None;
            self.sized = Some(Sized::new(&r.device, w, h, self.tier)?);
            self.schedule.field_history = false;
        }
        self.lum_b = 1 - self.lum_b;
        self.pre_pass(r, info)
    }

    /// The motion pre-pass for the pair (A, B) (ADR 0003).
    fn pre_pass(&mut self, r: &Renderer, info: FrameInfo) -> Result<()> {
        let sized = self.sized.as_ref().expect("made in take_in");
        let b = r.planes.as_ref().expect("uploaded");
        let pair = self.schedule.has_pair().then_some((self.block_cur, self.schedule.field_history));
        let flow_valid = pre_pass(self.shaders, &r.context, &r.pass.bilinear, sized, self.lum_b, b, info, pair, self.tier)?;
        self.schedule.flow_valid = flow_valid;
        if flow_valid {
            self.block_cur = 1 - self.block_cur;
            self.schedule.field_history = true;
        }
        Ok(())
    }

    /// This refresh's picture at `phase` between A and B: the video pass in its blend mode.
    fn draw(&self, r: &Renderer, target: &ID3D11RenderTargetView, shared: &VideoShared, phase: f64) -> Result<()> {
        let (Some(info), Some(b), Some(sized)) = (self.schedule.info(), r.planes.as_ref(), self.sized.as_ref()) else {
            unsafe { r.context.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]) };
            return Ok(());
        };
        let settings = *lock(&shared.picture);
        let plan = picture::plan(info, &settings, (r.size.0 as f64, r.size.1 as f64));
        let pair = self.schedule.has_pair();
        let a = if pair { self.a_planes.as_ref().unwrap_or(b) } else { b };
        let phase = if pair { phase } else { 1.0 };
        blend(self.shaders, &r.pass, &r.context, target, &plan, a, b, sized, phase, self.schedule.flow_valid, self.tier)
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

    /// Generation steps out (Finding a new lock, or paused): presents from here on are Off's, at the
    /// game's rate. The ones it left are timed now, as far as the statistics reach, and the rest
    /// go: matched later, they were placed as if every present since had come at the refresh
    /// period, and one read 0.7 s with nothing late (#286). The sync goes too, so the period isn't
    /// measured across Off's presents.
    fn settle_presents(&mut self, r: &Renderer, shared: &VideoShared) {
        if !self.pending.is_empty() {
            self.match_presents(r, shared);
            self.pending.clear();
        }
        self.last_sync = None;
    }
}

/// The motion pre-pass (ADR 0003): B's half-res luma pyramid from its own first plane into
/// `sized.lum[lum_b]`, then, when there's a pair (`pair`: which block field is last pair's, and
/// whether it holds one), the tier's field work from A (the other pyramid) to B. Returns whether a
/// field was made (Blend never makes one — the blend mode's no-field path is its in-between frame).
#[allow(clippy::too_many_arguments)]
fn pre_pass(sh: &Shaders, ctx: &ID3D11DeviceContext, sampler: &ID3D11SamplerState, sized: &Sized, lum_b: usize, b: &Planes, info: FrameInfo, pair: Option<(usize, bool)>, tier: Tier) -> Result<bool> {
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
    let top = LEVELS - 1;
    if tier == Tier::Blend {
        // The guards' stats only (no residual wanted): the blend mode cross-fades.
        dispatch(
            sh,
            ctx,
            &sh.global,
            [[1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [0.0; 4], [0.0; 4]],
            &[(1, &la[top].srv), (2, &lb[top].srv)],
            (2, &sized.global),
            (1, 1),
        )?;
        return Ok(false);
    }
    let Some((last, has_last)) = pair else { return Ok(false) };
    let (flow, block, dense) =
        (sized.flow.as_ref().expect("made for this tier"), sized.block.as_ref().expect("made for this tier"), sized.dense.as_ref().expect("made for this tier"));
    let fine = tier == Tier::Fine;
    // Coarse to fine, two-way block matching, with last pair's field as a candidate. Fine motion's
    // finest level: 4×4 blocks (full 8×8 SAD patch) and the quarter-texel refine ring (#298).
    let history = has_last.then_some(&block[last]);
    for k in (0..LEVELS).rev() {
        let coarsest = k == LEVELS - 1;
        let f = &flow[k];
        let size = [f.w as f32, f.h as f32, lb[k].w as f32, lb[k].h as f32];
        let search = if coarsest { [8.0, 1.0, 0.0005, 0.9] } else { [2.0, 0.0, 0.002, 0.9] };
        let extra = [if k == 0 { 1.0 } else { 0.0 }, 1.0, history.is_some() as u8 as f32, 0.0];
        let more = [l0[0], l0[1], if fine && k == 0 { 4.0 } else { 8.0 }, if fine && k == 0 { 1.0 } else { 0.0 }];
        let mut inputs = vec![(1, &la[k].srv), (2, &lb[k].srv)];
        if !coarsest {
            inputs.push((3, &flow[k + 1].srv));
        }
        if let Some(h) = history {
            inputs.push((4, &h.srv));
        }
        dispatch(sh, ctx, &sh.motion, [size, search, extra, more], &inputs, (1, f), (f.w, f.h))?;
    }
    let out = &block[1 - last];
    dispatch(sh, ctx, &sh.median, [[out.w as f32, out.h as f32, out.w as f32, out.h as f32], [0.0; 4], [0.0; 4], [0.0; 4]], &[(3, &flow[0].srv)], (1, out), (out.w.div_ceil(8), out.h.div_ceil(8)))?;
    let more = [l0[0], l0[1], if fine { 4.0 } else { 8.0 }, if fine { 1.0 } else { 0.0 }];
    dispatch(
        sh,
        ctx,
        &sh.select,
        [[la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], more],
        &[(1, &la[0].srv), (2, &lb[0].srv), (3, &out.srv)],
        (1, dense),
        (la[0].w.div_ceil(8), la[0].h.div_ceil(8)),
    )?;
    if let Some(mask) = sized.verify.as_ref() {
        // Fine motion's verification mask, from the dense field.
        dispatch(
            sh,
            ctx,
            &sh.verify,
            [[la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], [0.0; 4]],
            &[(3, &dense.srv)],
            (0, mask),
            (la[0].w.div_ceil(8), la[0].h.div_ceil(8)),
        )?;
    }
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
/// in `sized`, through `plan`, into `target`. On Blend there is no field (`flow_valid` false, the
/// no-field path); on Fine the verification mask multiplies the warp weight.
#[allow(clippy::too_many_arguments)]
fn blend(sh: &Shaders, pass: &VideoPass, ctx: &ID3D11DeviceContext, target: &ID3D11RenderTargetView, plan: &Plan, a: &Planes, b: &Planes, sized: &Sized, phase: f64, flow_valid: bool, tier: Tier) -> Result<()> {
    write(ctx, &pass.params, &plan.params)?;
    let second = |p: &Planes| p.views.get(1).unwrap_or(&p.views[0]).clone();
    let flow = sized.dense.as_ref().map(|d| d.srv.clone());
    let mask = if tier == Tier::Fine { sized.verify.as_ref().map(|m| m.srv.clone()) } else { None };
    let verify = mask.is_some() && flow_valid;
    write(ctx, &sh.blend_params, &[phase as f32, flow_valid as u8 as f32, verify as u8 as f32, 0.0])?;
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
        ctx.PSSetShaderResources(0, Some(&[b.views[0].clone(), second(b), a.views[0].clone(), second(a), flow, Some(sized.global.srv.clone()), Some(mask.unwrap_or_else(|| sh.ones.clone()))]));
        ctx.Draw(3, 0);
    }
    unbind(ctx);
    Ok(())
}

/// Unbinds the blend mode's inputs, so the pre-pass can write them and Off holds none of them.
fn unbind(ctx: &ID3D11DeviceContext) {
    unsafe { ctx.PSSetShaderResources(0, Some(&[None, None, None, None, None, None, None])) };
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
        setup_tier(Tier::Flow)
    }

    fn setup_tier(tier: Tier) -> (ID3D11Device, ID3D11DeviceContext, Shaders, VideoPass, FrameInfo, Plan, Sized) {
        let (device, context) = create_device_of(D3D_DRIVER_TYPE_WARP).expect("WARP device");
        let shaders = Shaders::new(&device, &compile_all().expect("Frame generation's shaders compile")).unwrap();
        let pass = VideoPass::new(&device).unwrap();
        let info = FrameInfo { width: W, height: H, layout: Layout::Nv12, os_squeezed: false };
        let settings = PictureSettings { target_ratio: TargetRatio(W as f64 / H as f64), ..Default::default() };
        let plan = picture::plan(info, &settings, (W as f64, H as f64));
        let sized = Sized::new(&device, W, H, tier).unwrap();
        (device, context, shaders, pass, info, plan, sized)
    }

    #[test]
    fn a_moving_patch_comes_out_halfway_and_the_ends_are_the_real_frames() {
        // Both motion tiers: today's Flow, and Fine motion (#298's checklist, item 4).
        for tier in [Tier::Flow, Tier::Fine] {
            let (device, context, shaders, pass, info, plan, sized) = setup_tier(tier);
            let (a, b, middle) = (planes(&device, &context, &picture(80)), planes(&device, &context, &picture(88)), planes(&device, &context, &picture(84)));
            let out = target(&device);
            let today = |p: &Planes| {
                pass.encode(&context, &out.view, p, &plan).unwrap();
                read(&device, &context, &out)
            };
            let (real_a, real_b, real_middle) = (today(&a), today(&b), today(&middle));

            // The pyramid of A, then that of B with the field from A to B.
            assert!(!pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, tier).unwrap(), "one frame: no field");
            assert!(pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false)), tier).unwrap());
            let at = |phase: f64, flow: bool| {
                blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, phase, flow, tier).unwrap();
                read(&device, &context, &out)
            };
            assert!(mean_diff(&at(1.0, true), &real_b) < 0.01, "{tier:?}: phase 1 is B, exactly as with it Off");
            assert!(mean_diff(&at(0.0, true), &real_a) < 0.01, "{tier:?}: phase 0 is A");
            let flow = at(0.5, true);
            let plain = at(0.5, false);
            let (flow_error, blend_error) = (mean_diff(&flow, &real_middle), mean_diff(&plain, &real_middle));
            assert!(flow_error < blend_error * 0.35, "{tier:?}: halfway along the motion: {flow_error:.2} levels off, a plain blend {blend_error:.2}");
            // The HUD bar doesn't move.
            let hud: f32 = (2..10).map(|row| (flow[row * W as usize + 60] - real_middle[row * W as usize + 60]).abs()).sum();
            assert!(hud < 8.0, "{tier:?}: {hud}");
        }
    }

    #[test]
    fn the_blend_tier_crossfades_and_keeps_the_hud_exact() {
        let (device, context, shaders, pass, info, plan, sized) = setup_tier(Tier::Blend);
        let (a, b, middle) = (planes(&device, &context, &picture(80)), planes(&device, &context, &picture(88)), planes(&device, &context, &picture(84)));
        let out = target(&device);
        let today = |p: &Planes| {
            pass.encode(&context, &out.view, p, &plan).unwrap();
            read(&device, &context, &out)
        };
        let (real_b, real_middle) = (today(&b), today(&middle));
        assert!(!pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, Tier::Blend).unwrap());
        assert!(!pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false)), Tier::Blend).unwrap(), "blend makes no field");
        let at = |phase: f64| {
            blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, phase, false, Tier::Blend).unwrap();
            read(&device, &context, &out)
        };
        assert!(mean_diff(&at(1.0), &real_b) < 0.01, "phase 1 is B");
        let mid = at(0.5);
        // A cross-fade is off the true middle on a moving patch (its double image is the tier's
        // whole point): the guards leave it there.
        let blend_error = mean_diff(&mid, &real_middle);
        assert!(blend_error > 1.0, "a cross-fade of an 8 px move isn't exact: {blend_error:.2}");
        // The HUD is identical in A and B, so the blend of it is the pixel.
        let hud: f32 = (2..10).map(|row| (mid[row * W as usize + 60] - real_middle[row * W as usize + 60]).abs()).sum();
        assert!(hud < 1.0, "{hud}");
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
        for tier in [Tier::Flow, Tier::Fine] {
            let (device, context, shaders, pass, info, plan, sized) = setup_tier(tier);
            let (a, b, middle) = (planes(&device, &context, &busy(0, 80)), planes(&device, &context, &busy(-6, 82)), planes(&device, &context, &busy(-3, 81)));
            let out = target(&device);
            pass.encode(&context, &out.view, &middle, &plan).unwrap();
            let real_middle = read(&device, &context, &out);
            pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, tier).unwrap();
            assert!(pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false)), tier).unwrap());
            blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, true, tier).unwrap();
            let flow = read(&device, &context, &out);
            blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, false, tier).unwrap();
            let plain = read(&device, &context, &out);
            let flow_torn = torn(&flow, &real_middle, &plain);
            // 24 with the old per-pixel choices and still test, 1 now.
            assert!(flow_torn < 8, "{tier:?}: {flow_torn} torn pixels");
        }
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
    fn the_quality_applies_live_at_the_next_pair() {
        // #303: the drawer's Quality reaches the Generator mid-run — the tier changes, the field
        // textures are marked for remaking, and the next pair still follows the motion.
        let (device, context) = create_device_of(D3D_DRIVER_TYPE_WARP).expect("WARP device");
        let shaders = Shaders::new(&device, &compile_all().expect("Frame generation's shaders compile")).unwrap();
        let mut g = Generator::new(&shaders, crate::setup::Quality::Flow);
        assert_eq!(g.tier, Tier::Flow);
        g.set_quality(Tier::Fine);
        assert_eq!(g.tier, Tier::Fine);
        assert!(g.sized.is_none(), "the field textures are remade for the new tier");
        assert!(!g.schedule.field_history && !g.schedule.flow_valid, "what the old field held counts for nothing");
        g.set_quality(Tier::Fine);
        assert_eq!(g.tier, Tier::Fine, "no change, no rebuild");
        // And after the switch, the fine chain still blends the moving patch halfway.
        let pass = VideoPass::new(&device).unwrap();
        let info = FrameInfo { width: W, height: H, layout: Layout::Nv12, os_squeezed: false };
        let settings = PictureSettings { target_ratio: TargetRatio(W as f64 / H as f64), ..Default::default() };
        let plan = picture::plan(info, &settings, (W as f64, H as f64));
        let sized = Sized::new(&device, W, H, g.tier).unwrap();
        let (a, b, middle) = (planes(&device, &context, &picture(80)), planes(&device, &context, &picture(88)), planes(&device, &context, &picture(84)));
        let out = target(&device);
        let today = |p: &Planes| {
            pass.encode(&context, &out.view, p, &plan).unwrap();
            read(&device, &context, &out)
        };
        let real_middle = today(&middle);
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, Tier::Fine).unwrap();
        pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false)), Tier::Fine).unwrap();
        blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, true, Tier::Fine).unwrap();
        let flow = read(&device, &context, &out);
        blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, false, Tier::Fine).unwrap();
        let plain = read(&device, &context, &out);
        let (flow_error, blend_error) = (mean_diff(&flow, &real_middle), mean_diff(&plain, &real_middle));
        assert!(flow_error < blend_error * 0.35, "after the switch: {flow_error:.2} levels off, a plain blend {blend_error:.2}");
    }

    #[test]
    fn a_thin_post_panning_across_a_flat_wall_isnt_dropped() {
        // #265: where the post is halfway, the flat wall is flat in A and in B alike, and it was
        // judged still and left unwarped: the post vanished from the in-between frame.
        for tier in [Tier::Flow, Tier::Fine] {
            let (device, context, shaders, pass, info, plan, sized) = setup_tier(tier);
            let (a, b, middle) = (planes(&device, &context, &post(100)), planes(&device, &context, &post(124)), planes(&device, &context, &post(112)));
            let out = target(&device);
            pass.encode(&context, &out.view, &middle, &plan).unwrap();
            let real_middle = read(&device, &context, &out);
            pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, tier).unwrap();
            pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false)), tier).unwrap();
            blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, 0.5, true, tier).unwrap();
            let flow = read(&device, &context, &out);
            // The post's middle position, on the wall, away from its edges.
            let missing = (20..90usize).flat_map(|row| (113..119usize).map(move |col| row * W as usize + col)).filter(|i| (flow[*i] - real_middle[*i]).abs() > 48.0).count();
            // All 420 went with the old still test, and 204 with a 5x5 median of the blocks, which
            // outvotes a post narrower than a block; 120 now. The rest cross-fade on this tiny picture.
            assert!(missing < 200, "{tier:?}: {missing} of 420 post pixels missing halfway");
        }
    }

    #[test]
    fn a_scene_cut_shows_a_then_b() {
        // Every tier: the cut guard (Flow/Fine from the residual, Blend from the mean change alone)
        // shows A, then B.
        for tier in [Tier::Blend, Tier::Flow, Tier::Fine] {
            let (device, context, shaders, pass, info, plan, sized) = setup_tier(tier);
            let dark = (vec![20u8; (W * H) as usize], vec![128u8; (W * H / 2) as usize]);
            let (a, b) = (planes(&device, &context, &picture(80)), planes(&device, &context, &dark));
            let out = target(&device);
            let today = |p: &Planes| {
                pass.encode(&context, &out.view, p, &plan).unwrap();
                read(&device, &context, &out)
            };
            let (real_a, real_b) = (today(&a), today(&b));
            pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, tier).unwrap();
            pre_pass(&shaders, &context, &pass.bilinear, &sized, 1, &b, info, Some((0, false)), tier).unwrap();
            let at = |phase: f64| {
                blend(&shaders, &pass, &context, &out.view, &plan, &a, &b, &sized, phase, tier != Tier::Blend, tier).unwrap();
                read(&device, &context, &out)
            };
            assert!(mean_diff(&at(0.3), &real_a) < 0.01, "{tier:?}: before the middle: A, no blend");
            assert!(mean_diff(&at(0.7), &real_b) < 0.01, "{tier:?}: after it: B");
        }
    }

    /// The GPU milliseconds `work` takes, from timestamp queries around it.
    fn gpu_ms(device: &ID3D11Device, context: &ID3D11DeviceContext, work: impl FnOnce()) -> f64 {
        use windows::core::Interface;
        let query = |kind| unsafe {
            let mut query = None;
            device.CreateQuery(&D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 }, Some(&mut query)).unwrap();
            query.unwrap()
        };
        let (disjoint, start, end) = (query(D3D11_QUERY_TIMESTAMP_DISJOINT), query(D3D11_QUERY_TIMESTAMP), query(D3D11_QUERY_TIMESTAMP));
        unsafe {
            context.Begin(&disjoint);
            context.End(&start);
        }
        work();
        unsafe {
            context.End(&end);
            context.End(&disjoint);
            context.Flush();
        }
        // GetData answers S_FALSE until the GPU is done, which windows-rs reads as Ok: ask it raw.
        let get = |q: &ID3D11Query, out: *mut std::ffi::c_void, size: usize| loop {
            let hr = unsafe { (Interface::vtable(context).GetData)(Interface::as_raw(context), Interface::as_raw(q), out, size as u32, 0) };
            assert!(hr.is_ok(), "{hr:?}");
            if hr.0 == 0 {
                break;
            }
        };
        let (mut t0, mut t1, mut clock) = (0u64, 0u64, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default());
        get(&start, &mut t0 as *mut u64 as _, 8);
        get(&end, &mut t1 as *mut u64 as _, 8);
        get(&disjoint, &mut clock as *mut _ as _, size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>());
        (t1 - t0) as f64 / clock.Frequency as f64 * 1000.0
    }

    /// GPU time on this PC's own GPU at the real sizes, per tier (#302's prototype): the pre-pass
    /// on a 1920×1080 NV12 pair, and the blend mode into a Windowed (1711×974) and a Fullscreen
    /// (3440×1440) back buffer, with the steady GPU share while On at 30 and 60 fps content on a
    /// 180 Hz screen (pre-passes at the game's rate, the blend every refresh). Flow's anchors: 0.6,
    /// 0.3 and 0.6 ms, ~8.9–10.7% steady at 30 fps content (#287, spec §4). Run by hand:
    /// `cargo test --release -- --ignored framegen_gpu_time --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn framegen_gpu_time() {
        let (device, context) = create_device_of(windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE).expect("hardware device");
        let shaders = Shaders::new(&device, &compile_all().expect("Frame generation's shaders compile")).unwrap();
        let pass = VideoPass::new(&device).unwrap();
        let (w, h) = (1920u32, 1080u32);
        let frame = |shift: u32| {
            let planes = Planes::new(&device, Layout::Nv12, w, h).unwrap();
            let luma: Vec<u8> = (0..w * h).map(|i| (((i % w + shift) * 7 + (i / w) * 13) % 251) as u8).collect();
            let chroma: Vec<u8> = (0..w * h / 2).map(|i| (i % 241) as u8).collect();
            write_rows(&context, &planes.textures[0], &luma, w as usize, w as usize, h as usize).unwrap();
            write_rows(&context, &planes.textures[1], &chroma, w as usize, w as usize, (h / 2) as usize).unwrap();
            planes
        };
        let (a, b) = (frame(0), frame(5));
        let info = FrameInfo { width: w, height: h, layout: Layout::Nv12, os_squeezed: false };
        let median_of = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            (times[times.len() / 2], times[times.len() - 1])
        };
        for tier in [Tier::Blend, Tier::Flow, Tier::Fine] {
            let sized = Sized::new(&device, w, h, tier).unwrap();
            let flow_valid = tier != Tier::Blend;
            pre_pass(&shaders, &context, &pass.bilinear, &sized, 0, &a, info, None, tier).unwrap();
            // Alternating pairs, as the video loop does: B's pyramid and the field's slot swap each time.
            let mut times = Vec::new();
            let (mut lum_b, mut block_cur) = (1usize, 0usize);
            for n in 0..60 {
                let frame = if n % 2 == 0 { &b } else { &a };
                times.push(gpu_ms(&device, &context, || {
                    pre_pass(&shaders, &context, &pass.bilinear, &sized, lum_b, frame, info, Some((block_cur, n > 0)), tier).unwrap();
                }));
                lum_b = 1 - lum_b;
                block_cur = 1 - block_cur;
            }
            let (median, slowest) = median_of(times);
            let pre = median;
            // ms of GPU per second of wall time, as a share of the GPU: pre-passes at the game's rate.
            let own = |game: f64| median * game / 10.0;
            eprintln!(
                "pre-pass {w}x{h} {tier:?}: GPU {median:.2} ms median of 60, slowest {slowest:.2} | steady pre-pass ≈ {:.1}% at 30 fps, {:.1}% at 60",
                own(30.0),
                own(60.0)
            );

            for (out_w, out_h, name) in [(1711u32, 974u32, "windowed"), (3440, 1440, "fullscreen")] {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: out_w,
                    Height: out_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let view = unsafe {
                    let (mut texture, mut view) = (None, None);
                    device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap();
                    device.CreateRenderTargetView(&texture.unwrap(), None, Some(&mut view)).unwrap();
                    view.unwrap()
                };
                let plan = picture::plan(info, &PictureSettings::default(), (out_w as f64, out_h as f64));
                let times = (0..120).map(|_| gpu_ms(&device, &context, || blend(&shaders, &pass, &context, &view, &plan, &a, &b, &sized, 0.5, flow_valid, tier).unwrap())).collect();
                let (median, slowest) = median_of(times);
                // The steady share while On at 30 and 60 fps content on the 180 Hz screen: the
                // pre-pass at the game's rate plus the blend every refresh (ms of GPU per second,
                // as a % of the GPU). This rig blends a noise pattern — every moving pixel warps —
                // so it is the worst case; the video pass's own share (~2.7% fullscreen, spec §4)
                // isn't included.
                let steady = |game: f64| (pre * game + median * 180.0) / 10.0;
                let note = if name == "fullscreen" {
                    format!(" | steady while On ≈ {:.1}% at 30 fps, {:.1}% at 60 (pre-pass + blend, of 16.7 ms)", steady(30.0), steady(60.0))
                } else {
                    String::new()
                };
                eprintln!("blend {tier:?} into {out_w}x{out_h} ({name}): GPU {median:.2} ms median of 120, slowest {slowest:.2}{note}");
            }
        }
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn the_probe_frame_fills_both_planes_write_rows_needs() {
        let (w, h) = (1920, 1080);
        let (luma, chroma) = probe_frame(w, h);
        // write_rows reads (rows - 1) × pitch + row_bytes bytes per plane.
        assert!(luma.len() >= (h - 1) * w + w, "luma {} bytes", luma.len());
        assert!(chroma.len() >= (h / 2 - 1) * w + w, "chroma {} bytes", chroma.len());
        assert!(luma.iter().any(|&v| v != luma[0]), "content to search, not a flat plane");
    }

    #[test]
    fn a_probe_that_could_not_run_keeps_fine_offered() {
        assert!(fine_offered(None), "no answer says nothing about the machine");
        assert!(fine_offered(Some(FINE_BUDGET_MS)));
        assert!(!fine_offered(Some(FINE_BUDGET_MS + 0.01)));
    }
}
