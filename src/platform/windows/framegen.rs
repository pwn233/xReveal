//! PROTOTYPE (xReveal#258), throwaway, never merged: frame generation on the live Windows video
//! thread, to judge Blend against Flow on the real PS5 picture.
//!
//! - `XREVEAL_FRAMEGEN=off|blend|flow` turns the prototype on and picks the first mode. Unset, the
//!   video thread is exactly today's.
//! - **F8** cycles Off → Blend → Flow (xReveal must be the foreground window). **F9** shows the
//!   motion vectors over the picture.
//! - The performance box (F3) gets a row: mode, real → shown fps, GPU ms per generated frame (D3D11
//!   timestamp queries), the hold. `capture → screen` counts when each real frame's moment is on
//!   screen, so the added lag reads straight off it.
//! - `XREVEAL_FRAMEGEN_LOG=<file>` appends one CSV line a second, for the measurement runs.
//!
//! While Blend or Flow is on, the waitable swap chain paces the loop: every refresh takes the newest
//! frame without blocking, works out this refresh's phase between the previous real frame (A) and
//! the newest (B) on a smoothed source clock, draws, and presents with `Present(1)`
//! (docs/research/frame-generation-pacing.md §2.3). Each real frame is turned into RGB at source
//! size by the normal video shader into a texture xReveal owns (that's the previous frame kept for
//! the next pair), then a luma pyramid, global stats and, in Flow, the motion field are computed.

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS, DXGI_PRESENT};
use windows::Win32::System::Threading::{GetCurrentProcessId, WaitForSingleObjectEx};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F7, VK_F8, VK_F9};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{Interface, PCSTR, Result, s};

use super::super::media::{Frame, host_seconds};
use super::{Renderer, layout};
use crate::video::fill::Rect;
use crate::video::picture::{self, FrameInfo, Plan, ShaderParams};
use crate::video::slot::{FrameSlot, Taken};
use crate::video::timing::Stamps;
use crate::video::{VideoShared, lock};

const SHADER: &str = include_str!("framegen.hlsl");
const LEVELS: usize = 4;
/// Score counters: see `cs_score`.
const SCORE: usize = 26;
const VARIANTS: [&str; 8] = ["repeat", "blend", "flow", "noguards", "noconf", "nostill", "nocutfade", "noocclusion"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Blend,
    Flow,
}

impl Mode {
    fn next(self) -> Self {
        match self {
            Mode::Off => Mode::Blend,
            Mode::Blend => Mode::Flow,
            Mode::Flow => Mode::Off,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Mode::Off => "Off",
            Mode::Blend => "Blend",
            Mode::Flow => "Flow",
        }
    }
}

/// `XREVEAL_FRAMEGEN`, if set: the first mode.
pub(super) fn wanted() -> Option<Mode> {
    let value = std::env::var("XREVEAL_FRAMEGEN").ok()?;
    Some(match value.to_ascii_lowercase().as_str() {
        "blend" => Mode::Blend,
        "off" | "0" => Mode::Off,
        _ => Mode::Flow,
    })
}

pub(super) fn run(mut r: Renderer, slot: &FrameSlot<Frame>, shared: Arc<VideoShared>, mut mode: Mode) {
    let mut fg = match FrameGen::new(&r.device) {
        Ok(fg) => fg,
        Err(error) => {
            eprintln!("framegen: {error}");
            return;
        }
    };
    let mut keys = Keys::default();
    let mut report = Report::new();
    loop {
        if keys.pressed(VK_F8.0) {
            mode = mode.next();
            fg.reset();
            report.reset();
        }
        if keys.pressed(VK_F7.0) {
            // Target frame rate: fill the refresh, or 60 / 90 / 120.
            fg.target = match fg.target {
                None => Some(60.0),
                Some(t) if t < 61.0 => Some(90.0),
                Some(t) if t < 91.0 => Some(120.0),
                _ => None,
            };
        }
        if keys.pressed(VK_F9.0) {
            fg.show_vectors = !fg.show_vectors;
        }
        let closed = match mode {
            // Today's path, unchanged: block on the slot, draw on arrival.
            Mode::Off => match slot.take_timeout(Duration::from_millis(100)) {
                Taken::Frame(frame) => {
                    let _ = r.draw(Some(&frame));
                    report.real += 1;
                    report.shown += 1;
                    false
                }
                Taken::TimedOut => false,
                Taken::Closed => true,
            },
            _ => match fg.step(&mut r, slot, &shared, mode, &mut report) {
                Ok(closed) => closed,
                Err(error) => {
                    eprintln!("framegen: {error}");
                    false
                }
            },
        };
        if closed {
            return;
        }
        report.tick(mode, &fg, &shared);
    }
}

/// F8 / F9 edges, only while one of xReveal's windows is in front.
struct Keys {
    down: [bool; 256],
}

impl Default for Keys {
    fn default() -> Self {
        Self { down: [false; 256] }
    }
}

impl Keys {
    fn pressed(&mut self, vk: u16) -> bool {
        let ours = unsafe {
            let window: HWND = GetForegroundWindow();
            let mut pid = 0;
            GetWindowThreadProcessId(window, Some(&mut pid));
            pid == GetCurrentProcessId()
        };
        let down = ours && unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
        let was = std::mem::replace(&mut self.down[vk as usize & 255], down);
        down && !was
    }
}

struct Tex {
    srv: ID3D11ShaderResourceView,
    uav: Option<ID3D11UnorderedAccessView>,
    rtv: Option<ID3D11RenderTargetView>,
    w: u32,
    h: u32,
}

fn tex(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT, uav: bool, rtv: bool) -> Result<Tex> {
    let mut bind = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    if uav {
        bind |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
    }
    if rtv {
        bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w.max(1),
        Height: h.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    unsafe {
        let mut texture = None;
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.expect("created");
        let (mut srv, mut u, mut r) = (None, None, None);
        device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
        if uav {
            device.CreateUnorderedAccessView(&texture, None, Some(&mut u))?;
        }
        if rtv {
            device.CreateRenderTargetView(&texture, None, Some(&mut r))?;
        }
        Ok(Tex { srv: srv.expect("created"), uav: u, rtv: r, w: w.max(1), h: h.max(1) })
    }
}

/// Textures for one source size.
struct Sized {
    key: (u32, u32, bool),
    /// NV12: the upload planes are the history (`FrameGen::hist`); no RGB copies.
    nv12: bool,
    n: usize,
    /// The real frames in RGB at source size, a ring (2, or 3 when scoring): `cur` is B.
    rgb: Vec<Tex>,
    /// Half-res luma pyramids, one per real frame in the ring.
    lum: Vec<[Tex; LEVELS]>,
    /// Scratch: one block field per level.
    flow: [Tex; LEVELS],
    /// The live pair's block field after the median, ping-pong: the other one is last pair's.
    block: [Tex; 2],
    /// The live pair's per-pixel field (half res).
    dense: Tex,
    score: Option<ScoreTex>,
}

/// What only the score needs.
struct ScoreTex {
    global: Tex,
    block_old: Tex,
    block_new: Tex,
    dense: Tex,
    buffer: ID3D11Buffer,
    uav: ID3D11UnorderedAccessView,
    staging: Vec<(ID3D11Buffer, bool)>,
    next: usize,
}

impl Sized {
    fn new(device: &ID3D11Device, w: u32, h: u32, score: bool, nv12: bool) -> Result<Self> {
        let mut sizes = [(0u32, 0u32); LEVELS];
        let (mut lw, mut lh) = (w.div_ceil(2), h.div_ceil(2));
        for size in sizes.iter_mut() {
            *size = (lw, lh);
            lw = lw.div_ceil(2);
            lh = lh.div_ceil(2);
        }
        let pyramid = || -> Result<[Tex; LEVELS]> {
            let v: Vec<Tex> = sizes.iter().map(|&(lw, lh)| tex(device, lw, lh, DXGI_FORMAT_R8_UNORM, true, false)).collect::<Result<_>>()?;
            Ok(v.try_into().ok().expect("LEVELS"))
        };
        let field = |w: u32, h: u32| tex(device, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, true, false);
        let flow: Vec<Tex> = sizes.iter().map(|&(lw, lh)| field(lw.div_ceil(8), lh.div_ceil(8))).collect::<Result<_>>()?;
        let (bw, bh) = (sizes[0].0.div_ceil(8), sizes[0].1.div_ceil(8));
        let n = if score { 3 } else { 2 };
        let score = if score {
            unsafe {
                let mut buffer = None;
                device.CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: 128,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut buffer),
                )?;
                let buffer = buffer.expect("created");
                let mut uav = None;
                device.CreateUnorderedAccessView(
                    &buffer,
                    Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_TYPELESS,
                        ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Buffer: D3D11_BUFFER_UAV { FirstElement: 0, NumElements: 32, Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32 },
                        },
                    }),
                    Some(&mut uav),
                )?;
                let mut staging = Vec::new();
                for _ in 0..4 {
                    let mut b = None;
                    device.CreateBuffer(
                        &D3D11_BUFFER_DESC { ByteWidth: 128, Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..Default::default() },
                        None,
                        Some(&mut b),
                    )?;
                    staging.push((b.expect("created"), false));
                }
                Some(ScoreTex {
                    global: tex(device, 1, 1, DXGI_FORMAT_R32G32B32A32_FLOAT, true, false)?,
                    block_old: field(bw, bh)?,
                    block_new: field(bw, bh)?,
                    dense: field(sizes[0].0, sizes[0].1)?,
                    buffer,
                    uav: uav.expect("created"),
                    staging,
                    next: 0,
                })
            }
        } else {
            None
        };
        Ok(Self {
            key: (w, h, nv12),
            nv12,
            n,
            rgb: (0..if nv12 { 0 } else { n }).map(|_| tex(device, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, false, true)).collect::<Result<_>>()?,
            lum: (0..n).map(|_| pyramid()).collect::<Result<_>>()?,
            flow: flow.try_into().ok().expect("LEVELS"),
            block: [field(bw, bh)?, field(bw, bh)?],
            dense: field(sizes[0].0, sizes[0].1)?,
            score,
        })
    }

    fn n(&self) -> usize {
        self.n
    }
}

/// One real frame: its stamps and its time on the smoothed source clock.
#[derive(Clone, Copy)]
struct Real {
    stamps: Stamps,
    smooth: f64,
}

/// One timestamp set per loop: draw (per refresh) and ingest (per real frame).
struct Timing {
    disjoint: ID3D11Query,
    stamps: [ID3D11Query; 4],
    ingest: bool,
    pending: bool,
}

struct FrameGen {
    device: ID3D11Device,
    luma_rgb: ID3D11ComputeShader,
    luma_down: ID3D11ComputeShader,
    global_cs: ID3D11ComputeShader,
    motion: ID3D11ComputeShader,
    median: ID3D11ComputeShader,
    select: ID3D11ComputeShader,
    score_cs: ID3D11ComputeShader,
    luma_y: ID3D11ComputeShader,
    score_nv12: ID3D11ComputeShader,
    ps_nv12: ID3D11PixelShader,
    /// NV12 path: the earlier frames' upload planes, newest first (A, then N-2 when scoring).
    hist: VecDeque<super::Planes>,
    force_rgb: bool,
    /// Shown frame rate: `None` fills the refresh; else new pictures only on that rate's grid
    /// (F7, or `XREVEAL_FRAMEGEN_TARGET`).
    target: Option<f64>,
    /// Live guards (bitmask, see `interpolate`): `XREVEAL_FRAMEGEN_GUARDS`, default all (15).
    guards: u32,
    /// Cadence: capture times of every frame and of new ones (last 6 s), the locked content rate,
    /// and a lower rate waiting to be confirmed (rate, since).
    all_times: VecDeque<f64>,
    new_times: VecDeque<f64>,
    locked: Option<f64>,
    /// Lag of each new frame at the refresh it was taken in (s): the hold comes from these.
    ingest_lags: VecDeque<f64>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    gen_cb: ID3D11Buffer,
    cs: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    rasterizer: ID3D11RasterizerState,
    global: Tex,
    sized: Option<Sized>,
    cur: usize,
    /// Real frames taken in since the last reset.
    count: u32,
    /// Which of `Sized::block` is this pair's; the other is last pair's when `history` is set.
    block_cur: usize,
    history: bool,
    scoring: bool,
    a: Option<Real>,
    b: Option<Real>,
    info: Option<FrameInfo>,
    flow_valid: bool,
    pub show_vectors: bool,
    /// Source clock: recent raw capture intervals, and the hold (s), adapted.
    intervals: VecDeque<f64>,
    lags: VecDeque<f64>,
    hold: Option<f64>,
    wakes: u32,
    last_recorded: f64,
    last_arrival: f64,
    timings: Vec<Timing>,
    next_timing: usize,
    pending: VecDeque<(u32, Stamps)>,
    cadence: Vec<u8>,
    dedup: bool,
    last_sync: Option<(u32, f64)>,
    period: f64,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    compile_with(entry, target, false)
}

fn compile_with(entry: PCSTR, target: PCSTR, nv12: bool) -> Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::D3D_SHADER_MACRO;
    let macros = [D3D_SHADER_MACRO { Name: s!("NV12"), Definition: s!("1") }, D3D_SHADER_MACRO { Name: PCSTR::null(), Definition: PCSTR::null() }];
    unsafe {
        let (mut blob, mut errors) = (None, None);
        let result = windows::Win32::Graphics::Direct3D::Fxc::D3DCompile(
            SHADER.as_ptr() as *const _,
            SHADER.len(),
            s!("framegen.hlsl"),
            if nv12 { Some(macros.as_ptr()) } else { None },
            None,
            entry,
            target,
            0,
            0,
            &mut blob,
            Some(&mut errors),
        );
        if let Err(error) = result {
            let message = errors
                .map(|e: windows::Win32::Graphics::Direct3D::ID3DBlob| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize())).into_owned()
                })
                .unwrap_or_default();
            eprintln!("framegen: shader compile failed: {message}");
            return Err(error);
        }
        let blob = blob.expect("compiled");
        Ok(std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec())
    }
}

fn buffer(device: &ID3D11Device, bytes: u32) -> Result<ID3D11Buffer> {
    let mut b = None;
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
            Some(&mut b),
        )?;
    }
    Ok(b.expect("created"))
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

/// PROTOTYPE debugging: a texture's bytes, after a `w h bytes-per-texel` line.
fn dump(device: &ID3D11Device, ctx: &ID3D11DeviceContext, t: &Tex, path: &std::path::Path) -> Result<()> {
    unsafe {
        let resource = t.srv.GetResource()?;
        let texture: ID3D11Texture2D = resource.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let bpp = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT { 8 } else { 4 };
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.expect("created");
        ctx.CopyResource(&staging, &texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let mut out = format!("{} {} {}\n", desc.Width, desc.Height, bpp).into_bytes();
        for y in 0..desc.Height as usize {
            out.extend_from_slice(std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), desc.Width as usize * bpp));
        }
        ctx.Unmap(&staging, 0);
        let _ = std::fs::write(path, out);
    }
    Ok(())
}

fn query(device: &ID3D11Device, kind: D3D11_QUERY) -> Result<ID3D11Query> {
    let mut q = None;
    unsafe { device.CreateQuery(&D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 }, Some(&mut q))? };
    Ok(q.expect("created"))
}

impl FrameGen {
    fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let cs = |entry| -> Result<ID3D11ComputeShader> {
                let bytes = compile(entry, s!("cs_5_0"))?;
                let mut shader = None;
                device.CreateComputeShader(&bytes, None, Some(&mut shader))?;
                Ok(shader.expect("created"))
            };
            let (mut vs, mut ps, mut sampler, mut rasterizer) = (None, None, None, None);
            device.CreateVertexShader(&compile(s!("vs_main"), s!("vs_5_0"))?, None, Some(&mut vs))?;
            device.CreatePixelShader(&compile(s!("ps_gen"), s!("ps_5_0"))?, None, Some(&mut ps))?;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() },
                Some(&mut rasterizer),
            )?;
            let mut timings = Vec::new();
            for _ in 0..12 {
                timings.push(Timing {
                    disjoint: query(device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                    stamps: [query(device, D3D11_QUERY_TIMESTAMP)?, query(device, D3D11_QUERY_TIMESTAMP)?, query(device, D3D11_QUERY_TIMESTAMP)?, query(device, D3D11_QUERY_TIMESTAMP)?],
                    ingest: false,
                    pending: false,
                });
            }
            Ok(Self {
                device: device.clone(),
                luma_rgb: cs(s!("cs_luma_rgb"))?,
                luma_down: cs(s!("cs_luma_down"))?,
                global_cs: cs(s!("cs_global"))?,
                motion: cs(s!("cs_motion"))?,
                median: cs(s!("cs_median"))?,
                select: cs(s!("cs_select"))?,
                score_cs: cs(s!("cs_score"))?,
                luma_y: cs(s!("cs_luma_y"))?,
                score_nv12: {
                    let bytes = compile_with(s!("cs_score"), s!("cs_5_0"), true)?;
                    let mut shader = None;
                    device.CreateComputeShader(&bytes, None, Some(&mut shader))?;
                    shader.expect("created")
                },
                ps_nv12: {
                    let bytes = compile_with(s!("ps_gen"), s!("ps_5_0"), true)?;
                    let mut shader = None;
                    device.CreatePixelShader(&bytes, None, Some(&mut shader))?;
                    shader.expect("created")
                },
                hist: VecDeque::new(),
                guards: std::env::var("XREVEAL_FRAMEGEN_GUARDS").ok().and_then(|v| v.parse().ok()).unwrap_or(15),
                target: std::env::var("XREVEAL_FRAMEGEN_TARGET").ok().and_then(|v| v.parse().ok()),
                force_rgb: std::env::var_os("XREVEAL_FRAMEGEN_RGB").is_some_and(|v| v == "1"),
                all_times: VecDeque::new(),
                new_times: VecDeque::new(),
                locked: None,
                ingest_lags: VecDeque::new(),
                vs: vs.expect("created"),
                ps: ps.expect("created"),
                params: buffer(device, size_of::<ShaderParams>() as u32)?,
                gen_cb: buffer(device, 32)?,
                cs: buffer(device, 64)?,
                sampler: sampler.expect("created"),
                rasterizer: rasterizer.expect("created"),
                global: tex(device, 1, 1, DXGI_FORMAT_R32G32B32A32_FLOAT, true, false)?,
                sized: None,
                cur: 0,
                count: 0,
                block_cur: 0,
                history: false,
                scoring: std::env::var_os("XREVEAL_FRAMEGEN_SCORE").is_some_and(|v| v == "1"),
                a: None,
                b: None,
                info: None,
                flow_valid: false,
                show_vectors: false,
                intervals: VecDeque::new(),
                lags: VecDeque::new(),
                hold: None,
                wakes: 0,
                last_recorded: 0.0,
                last_arrival: 0.0,
                timings,
                next_timing: 0,
                pending: VecDeque::new(),
                cadence: Vec::new(),
                dedup: std::env::var_os("XREVEAL_FRAMEGEN_DEDUP").is_none_or(|v| v != "0"),
                last_sync: None,
                period: 0.0,
            })
        }
    }

    fn reset(&mut self) {
        self.hist.clear();
        self.ingest_lags.clear();
        self.count = 0;
        self.history = false;
        self.a = None;
        self.b = None;
        self.flow_valid = false;
        self.lags.clear();
        self.hold = None;
    }

    fn interval(&self) -> f64 {
        if let Some(rate) = self.locked {
            return 1.0 / rate;
        }
        let v: Vec<f64> = self.intervals.iter().copied().collect();
        if v.is_empty() {
            return 1.0 / 60.0;
        }
        v.iter().sum::<f64>() / v.len() as f64
    }

    /// One refresh: wait, take in a new real frame if one came, draw this refresh's phase, present.
    /// Returns `true` once the slot is closed.
    fn step(&mut self, r: &mut Renderer, slot: &FrameSlot<Frame>, shared: &VideoShared, mode: Mode, report: &mut Report) -> Result<bool> {
        unsafe {
            // Block on the slot only when the Source has gone quiet, so No signal doesn't spin.
            let quiet = host_seconds() - self.last_arrival > 0.25;
            let mut early = None;
            if quiet {
                match slot.take_timeout(Duration::from_millis(100)) {
                    Taken::Frame(frame) => early = Some(frame),
                    Taken::TimedOut => {}
                    Taken::Closed => return Ok(true),
                }
            }
            WaitForSingleObjectEx(r.frame_latency, 1000, true);
            let now = host_seconds();
            r.follow_window_size()?;
            if r.target.is_none() {
                let back_buffer: ID3D11Texture2D = r.swap_chain.GetBuffer(0)?;
                let mut target = None;
                r.device.CreateRenderTargetView(&back_buffer, None, Some(&mut target))?;
                r.target = target;
            }
            let target = r.target.clone().expect("created above");
            let timing = self.begin_timing(&r.context);

            // The newest real frame, taken in before drawing so it counts from this refresh.
            let frame = match slot.take_timeout(Duration::ZERO) {
                Taken::Frame(frame) => Some(frame),
                Taken::TimedOut => early,
                Taken::Closed => return Ok(true),
            };
            let mut ingested = false;
            if let Some(frame) = frame {
                self.last_arrival = host_seconds();
                ingested = self.ingest(r, &frame, shared, mode, timing, report)?;
                if ingested {
                    report.real += 1;
                }
            }
            if !ingested && let Some(t) = timing {
                r.context.End(&self.timings[t].stamps[1]);
            }
            if let Some(t) = timing {
                r.context.End(&self.timings[t].stamps[2]);
            }

            // This refresh's moment on the source clock, and where it falls between A and B.
            let mut shown: Option<Real> = None;
            let mut phase = 1.0;
            if ingested && let Some(b) = self.b {
                self.ingest_lags.push_back(now - b.smooth);
                while self.ingest_lags.len() > 60 {
                    self.ingest_lags.pop_front();
                }
                let mut lags: Vec<f64> = self.ingest_lags.iter().copied().collect();
                lags.sort_by(f64::total_cmp);
                // The newest frame's lag when it's taken in, plus one content interval: its arrival
                // lands at phase 0 of its pair, on average. Still scenes bring no new frames, so
                // they leave the hold alone.
                let target_hold = lags[lags.len() / 2] + self.interval() + 0.0005;
                self.hold = Some(match self.hold {
                    None => target_hold,
                    Some(h) => h + 0.2 * (target_hold - h),
                });
            }
            if let Some(b) = self.b {
                let mut moment = now - self.hold.unwrap_or(0.0);
                if let Some(target) = self.target {
                    // Hold each picture until the next step of the target's grid.
                    moment = (moment * target).floor() / target;
                }
                if let Some(a) = self.a {
                    // After a still stretch A is old; the picture stood still until about one
                    // content interval before B.
                    let a_time = a.smooth.max(b.smooth - self.interval());
                    let span = b.smooth - a_time;
                    phase = if span > 0.0 { ((moment - a_time) / span).clamp(0.0, 1.0) } else { 1.0 };
                    shown = if moment >= b.smooth { Some(b) } else if moment >= a_time { Some(a) } else { None };
                } else {
                    shown = Some(b);
                }
            }

            match (self.info, self.sized.as_ref()) {
                (Some(info), Some(_)) if self.b.is_some() => {
                    let settings = *lock(&shared.picture);
                    let plan = picture::plan(info, &settings, (r.size.0 as f64, r.size.1 as f64));
                    self.draw(&r.context, &target, &plan, phase, mode, r.planes.as_ref())?;
                }
                _ => r.context.ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]),
            }
            if let Some(t) = timing {
                let ctx = &r.context;
                ctx.End(&self.timings[t].stamps[3]);
                ctx.End(&self.timings[t].disjoint);
                self.timings[t].ingest = ingested;
                self.timings[t].pending = true;
            }
            r.swap_chain.Present(1, DXGI_PRESENT(0)).ok()?;
            report.shown += 1;
            if self.a.is_some() && phase > 0.001 && phase < 0.999 {
                report.generated += 1;
            }
            // capture → screen: when each real frame's own moment reaches the screen.
            if let Some(real) = shown
                && real.stamps.capture > self.last_recorded
            {
                self.last_recorded = real.stamps.capture;
                if let Ok(id) = r.swap_chain.GetLastPresentCount() {
                    self.pending.push_back((id, real.stamps));
                }
            }
            self.match_presents(r, shared);
            self.collect(&r.context, report);
            Ok(false)
        }
    }

    /// Matches recorded presents to DXGI's frame statistics, every refresh: the present that reached
    /// the screen gets its vblank time; one the statistics skipped over gets it extrapolated.
    fn match_presents(&mut self, r: &Renderer, shared: &VideoShared) {
        let mut fs = DXGI_FRAME_STATISTICS::default();
        if unsafe { r.swap_chain.GetFrameStatistics(&mut fs) }.is_err() || fs.SyncQPCTime == 0 {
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
            stats.presented(stamps, at - (fs.PresentCount - id) as f64 * self.period, false);
        }
        while self.pending.len() > 16 {
            self.pending.pop_front();
        }
    }

    fn begin_timing(&mut self, context: &ID3D11DeviceContext) -> Option<usize> {
        let t = self.next_timing;
        if self.timings[t].pending {
            return None; // results not back yet: skip timing this refresh
        }
        self.next_timing = (t + 1) % self.timings.len();
        unsafe {
            context.Begin(&self.timings[t].disjoint);
            context.End(&self.timings[t].stamps[0]);
        }
        Some(t)
    }

    /// Reads back finished timestamp sets (never waits).
    fn collect(&mut self, context: &ID3D11DeviceContext, report: &mut Report) {
        for timing in self.timings.iter_mut().filter(|t| t.pending) {
            unsafe {
                let mut disjoint = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT { Frequency: 0, Disjoint: true.into() };
                let flags = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
                if context.GetData(&timing.disjoint, Some(&mut disjoint as *mut _ as *mut _), size_of_val(&disjoint) as u32, flags).is_err()
                    || disjoint.Frequency == 0
                {
                    continue;
                }
                let mut t = [u64::MAX; 4];
                for (i, q) in timing.stamps.iter().enumerate() {
                    let _ = context.GetData(q, Some(&mut t[i] as *mut u64 as *mut _), 8, flags);
                }
                if t.contains(&u64::MAX) {
                    continue;
                }
                timing.pending = false;
                if disjoint.Disjoint.as_bool() {
                    continue;
                }
                let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / disjoint.Frequency as f64 * 1000.0;
                report.draw_ms.push(ms(t[2], t[3]));
                if timing.ingest {
                    report.ingest_ms.push(ms(t[1], t[2]));
                }
            }
        }
    }

    /// A new real frame: upload, turn into RGB at source size (B), luma pyramid, stats, motion.
    fn ingest(&mut self, r: &mut Renderer, frame: &Frame, shared: &VideoShared, mode: Mode, timing: Option<usize>, report: &mut Report) -> Result<bool> {
        // A repeated frame (30 fps content in a 50/60 fps capture): the same picture plus the card's
        // compression noise. It carries no new moment, so it's left out of the content timeline.
        let capture = frame.stamps.capture;
        let fmt = frame.format;
        self.all_times.push_back(capture);
        while self.all_times.front().is_some_and(|t| *t < capture - 6.0) {
            self.all_times.pop_front();
        }
        if fmt.pixel_format != super::super::media::PixelFormat::Mjpeg {
            let step = if fmt.pixel_format == super::super::media::PixelFormat::Yuy2 { 2 } else { 1 };
            let grid: Vec<u8> = frame
                .with_pixels(|bytes, pitch| {
                    let mut g = Vec::with_capacity(96 * 54);
                    for gy in 0..54 {
                        for gx in 0..96 {
                            let (x, y) = (gx * fmt.width as usize / 96 + 3, gy * fmt.height as usize / 54 + 3);
                            g.push(bytes.get(y * pitch + x * step).copied().unwrap_or(0));
                        }
                    }
                    g
                })
                .unwrap_or_default();
            let same_size = self.cadence.len() == grid.len() && self.info.is_some_and(|i| (i.width, i.height) == (fmt.width, fmt.height));
            let diffs = self.cadence.iter().zip(&grid).map(|(a, b)| (*a as i32 - *b as i32).unsigned_abs());
            let (sum, big) = diffs.fold((0u32, 0u32), |(s, n), d| (s + d, n + (d >= 6) as u32));
            let mean = sum as f64 / grid.len().max(1) as f64;
            let frac = big as f64 / grid.len().max(1) as f64;
            let repeat = self.dedup && same_size && self.b.is_some() && mean < 0.9 && frac < 0.01;
            if std::env::var_os("XREVEAL_FRAMEGEN_DEBUG").is_some() {
                eprintln!(
                    "fgdbg capture {:.6} delta {:.3} ms change {:.2} big {:.4} {}",
                    capture,
                    self.b.map_or(0.0, |b| (capture - b.stamps.capture) * 1000.0),
                    mean,
                    frac,
                    if repeat { "repeat" } else { "new" }
                );
            }
            if repeat {
                report.repeats += 1;
                return Ok(false);
            }
            self.cadence = grid;
        }
        self.new_times.push_back(capture);
        while self.new_times.front().is_some_and(|t| *t < capture - 6.0) {
            self.new_times.pop_front();
        }
        self.update_lock(capture);
        let nv12 = fmt.pixel_format == super::super::media::PixelFormat::Nv12 && !self.force_rgb;
        if nv12 {
            // The planes just drawn become A; the oldest kept set is overwritten by this upload.
            if let Some(planes) = r.planes.take() {
                self.hist.push_front(planes);
            }
            let keep = if self.scoring { 2 } else { 1 };
            if self.hist.len() > keep {
                r.planes = self.hist.pop_back();
            }
        } else {
            self.hist.clear();
        }
        let (w, h) = r.upload(frame)?;
        // GPU time from here: the CPU decode and the upload copy are today's work too.
        if let Some(t) = timing {
            unsafe { r.context.End(&self.timings[t].stamps[1]) };
        }
        let info = FrameInfo { width: w, height: h, layout: layout(frame.format.pixel_format), os_squeezed: false };
        if self.sized.as_ref().map(|s| s.key) != Some((w, h, nv12)) {
            self.sized = None;
            self.sized = Some(Sized::new(&self.device, w, h, self.scoring, nv12)?);
            self.reset();
        }
        self.info = Some(info);
        // Content clock: mean interval of new frames, phase-locked gently to their captures.
        if let Some(b) = self.b {
            let raw = capture - b.stamps.capture;
            if raw > 0.0 && raw < 0.2 {
                self.intervals.push_back(raw);
                while self.intervals.len() > 32 {
                    self.intervals.pop_front();
                }
            }
        }
        let interval = self.interval();
        let smooth = match self.b {
            Some(b) => {
                let predicted = b.smooth + interval * ((capture - b.stamps.capture) / interval).round().max(1.0);
                if (capture - predicted).abs() > interval * 0.5 { capture } else { predicted + 0.05 * (capture - predicted) }
            }
            None => capture,
        };
        self.a = self.b;
        self.b = Some(Real { stamps: frame.stamps, smooth });
        self.count += 1;
        self.collect_score(&r.context, report);

        let settings = *lock(&shared.picture);
        let plan = picture::plan(info, &settings, (w as f64, h as f64));
        let sized = self.sized.as_ref().expect("made above");
        let n = sized.n();
        self.cur = (self.cur + 1) % n;
        let (cur, prev, prev2) = (self.cur, (self.cur + n - 1) % n, (self.cur + n - 2) % n);
        let ctx = &r.context;
        // The normal video shader, at source size with no Fill mapping: colour only.
        let resolve = Plan {
            viewport: Rect { x: 0.0, y: 0.0, width: w as f64, height: h as f64 },
            params: ShaderParams { mapping: [0.0, 0.0, 1.0, 1.0], smart: [0.0; 4], ..plan.params },
        };
        if !nv12 {
            r.pass.encode(ctx, sized.rgb[cur].rtv.as_ref().expect("rtv"), r.planes.as_ref().expect("uploaded"), &resolve)?;
        }
        write(ctx, &self.params, &plan.params)?;
        unsafe {
            ctx.OMSetRenderTargets(None, None);
            ctx.CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            ctx.CSSetConstantBuffers(2, Some(&[Some(self.cs.clone())]));
        }
        let lum = &sized.lum[cur];
        let l0 = [lum[0].w as f32, lum[0].h as f32, 0.0, 0.0];
        let groups0 = (lum[0].w.div_ceil(8), lum[0].h.div_ceil(8));
        if nv12 {
            let y = r.planes.as_ref().expect("uploaded").views[0].clone().expect("view");
            let y = Tex { srv: y, uav: None, rtv: None, w, h };
            self.dispatch(ctx, &self.luma_y, [lum[0].w as f32, lum[0].h as f32, w as f32, h as f32], [0.0; 4], [0.0; 4], &[(4, &y)], (0, &lum[0]), groups0)?;
        } else {
            self.dispatch(ctx, &self.luma_rgb, [lum[0].w as f32, lum[0].h as f32, w as f32, h as f32], [0.0; 4], [0.0; 4], &[(4, &sized.rgb[cur])], (0, &lum[0]), groups0)?;
        }
        for k in 1..LEVELS {
            let size = [lum[k].w as f32, lum[k].h as f32, lum[k - 1].w as f32, lum[k - 1].h as f32];
            self.dispatch(ctx, &self.luma_down, size, [0.0; 4], [0.0; 4], &[(6, &lum[k - 1])], (0, &lum[k]), (lum[k].w.div_ceil(8), lum[k].h.div_ceil(8)))?;
        }
        let top = LEVELS - 1;
        let last_block = &sized.block[self.block_cur];

        // Score first: it reads last pair's block field as history before this pair replaces it.
        let mut scored = false;
        if let Some(score) = sized.score.as_ref().filter(|_| self.count >= 3 && mode != Mode::Off && (!nv12 || self.hist.len() >= 2)) {
            let (la, lb) = (&sized.lum[prev2], &sized.lum[cur]);
            self.motion_field(ctx, sized, la, lb, None, &score.block_old, l0)?;
            let history = self.history.then_some((last_block, 2.0));
            self.motion_field(ctx, sized, la, lb, history, &score.block_new, l0)?;
            self.dispatch(ctx, &self.global_cs, [1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [1.0, 0.0, 0.0, 0.0], &[(5, &la[top]), (6, &lb[top]), (7, &score.block_new)], (2, &score.global), (1, 1))?;
            self.dispatch(ctx, &self.select, [la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], &[(5, &la[0]), (6, &lb[0]), (7, &score.block_new)], (1, &score.dense), (la[0].w.div_ceil(8), la[0].h.div_ceil(8)))?;
            unsafe {
                ctx.ClearUnorderedAccessViewUint(&score.uav, &[0; 4]);
                write(ctx, &self.cs, &[[0.0, 0.0, w as f32, h as f32], [0.0; 4], [0.0; 4], l0])?;
                if nv12 {
                    let (bp, mp, ap) = (r.planes.as_ref().expect("uploaded"), &self.hist[0], &self.hist[1]);
                    ctx.CSSetShader(&self.score_nv12, None);
                    ctx.CSSetShaderResources(2, Some(&[Some(score.dense.srv.clone()), Some(score.global.srv.clone())]));
                    ctx.CSSetShaderResources(11, Some(&[Some(score.block_old.srv.clone())]));
                    ctx.CSSetShaderResources(12, Some(&[ap.views[0].clone(), ap.views[1].clone(), bp.views[0].clone(), bp.views[1].clone(), mp.views[0].clone(), mp.views[1].clone()]));
                } else {
                    ctx.CSSetShader(&self.score_cs, None);
                    ctx.CSSetShaderResources(0, Some(&[Some(sized.rgb[prev2].srv.clone()), Some(sized.rgb[cur].srv.clone()), Some(score.dense.srv.clone()), Some(score.global.srv.clone())]));
                    ctx.CSSetShaderResources(10, Some(&[Some(sized.rgb[prev].srv.clone()), Some(score.block_old.srv.clone())]));
                }
                let uav = [Some(score.uav.clone())];
                ctx.CSSetUnorderedAccessViews(3, 1, Some(uav.as_ptr()), None);
                ctx.Dispatch(w.div_ceil(2).div_ceil(8), h.div_ceil(2).div_ceil(8), 1);
                let none: [Option<ID3D11UnorderedAccessView>; 1] = [None];
                ctx.CSSetUnorderedAccessViews(3, 1, Some(none.as_ptr()), None);
                ctx.CSSetShaderResources(0, Some(&[None, None, None, None, None, None, None, None, None, None, None, None, None, None, None, None, None, None]));
                let slot = score.next;
                if !score.staging[slot].1 {
                    ctx.CopyResource(&score.staging[slot].0, &score.buffer);
                    scored = true;
                }
            }
        }
        if scored && !nv12 && self.count.is_multiple_of(250) && self.count <= 1000
            && let Some(dir) = std::env::var_os("XREVEAL_FRAMEGEN_DUMP")
        {
            let sized = self.sized.as_ref().expect("made above");
            let score = sized.score.as_ref().expect("scored");
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            for (name, t) in [("n0", &sized.rgb[prev2]), ("n1", &sized.rgb[prev]), ("n2", &sized.rgb[cur]), ("dense", &score.dense), ("block", &score.block_new), ("block_old", &score.block_old)] {
                let _ = dump(&self.device, &r.context, t, &dir.join(format!("{}-{name}.raw", self.count)));
            }
        }
        if scored {
            let score = self.sized.as_mut().and_then(|s| s.score.as_mut()).expect("checked");
            score.staging[score.next].1 = true;
            score.next = (score.next + 1) % score.staging.len();
        }

        let sized = self.sized.as_ref().expect("made above");
        let ctx = &r.context;
        self.flow_valid = false;
        if self.count >= 2 {
            let (la, lb) = (&sized.lum[prev], &sized.lum[cur]);
            if mode != Mode::Flow {
                self.dispatch(ctx, &self.global_cs, [1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [0.0; 4], &[(5, &la[top]), (6, &lb[top])], (2, &self.global), (1, 1))?;
            }
            if mode == Mode::Flow {
                let new_block = 1 - self.block_cur;
                let history = self.history.then_some((&sized.block[self.block_cur], 1.0));
                self.motion_field(ctx, sized, la, lb, history, &sized.block[new_block], l0)?;
                self.dispatch(ctx, &self.select, [la[0].w as f32, la[0].h as f32, 0.0, 0.0], [0.0; 4], [0.0; 4], &[(5, &la[0]), (6, &lb[0]), (7, &sized.block[new_block])], (1, &sized.dense), (la[0].w.div_ceil(8), la[0].h.div_ceil(8)))?;
                self.dispatch(ctx, &self.global_cs, [1.0, 1.0, lb[top].w as f32, lb[top].h as f32], [0.0; 4], [1.0, 0.0, 0.0, 0.0], &[(5, &la[top]), (6, &lb[top]), (7, &sized.block[new_block])], (2, &self.global), (1, 1))?;
                self.block_cur = new_block;
                self.history = true;
                self.flow_valid = true;
            }
        }
        if mode != Mode::Flow {
            self.history = false;
        }
        Ok(true)
    }

    /// The block field from `la` to `lb`, coarse to fine, then the 3x3 median into `out`.
    #[allow(clippy::too_many_arguments)]
    fn motion_field(&self, ctx: &ID3D11DeviceContext, sized: &Sized, la: &[Tex; LEVELS], lb: &[Tex; LEVELS], history: Option<(&Tex, f32)>, out: &Tex, l0: [f32; 4]) -> Result<()> {
        for k in (0..LEVELS).rev() {
            let coarsest = k == LEVELS - 1;
            let f = &sized.flow[k];
            let size = [f.w as f32, f.h as f32, lb[k].w as f32, lb[k].h as f32];
            let search = if coarsest { [8.0, 1.0, 0.0005, 0.9] } else { [2.0, 0.0, 0.002, 0.9] };
            let extra = [if k == 0 { 1.0 } else { 0.0 }, history.map_or(0.0, |h| h.1), history.is_some() as u8 as f32, 0.0];
            let mut inputs = vec![(5, &la[k]), (6, &lb[k])];
            if !coarsest {
                inputs.push((7, &sized.flow[k + 1]));
            }
            if let Some((h, _)) = history {
                inputs.push((8, h));
            }
            self.dispatch_more(ctx, &self.motion, [size, search, extra, l0], &inputs, (1, f), (f.w, f.h))?;
        }
        self.dispatch(ctx, &self.median, [out.w as f32, out.h as f32, out.w as f32, out.h as f32], [0.0; 4], [0.0; 4], &[(7, &sized.flow[0])], (1, out), (out.w.div_ceil(8), out.h.div_ceil(8)))
    }

    /// Reads back finished scores (never waits).
    fn collect_score(&mut self, ctx: &ID3D11DeviceContext, report: &mut Report) {
        let Some(score) = self.sized.as_mut().and_then(|s| s.score.as_mut()) else { return };
        for (buffer, pending) in score.staging.iter_mut().filter(|(_, p)| *p) {
            unsafe {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx.Map(&*buffer, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped)).is_err() {
                    continue;
                }
                let v = std::slice::from_raw_parts(mapped.pData as *const u32, SCORE);
                for (acc, x) in report.score.iter_mut().zip(v) {
                    *acc += *x as u64;
                }
                ctx.Unmap(&*buffer, 0);
                *pending = false;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &self,
        ctx: &ID3D11DeviceContext,
        shader: &ID3D11ComputeShader,
        size: [f32; 4],
        search: [f32; 4],
        extra: [f32; 4],
        inputs: &[(u32, &Tex)],
        output: (u32, &Tex),
        groups: (u32, u32),
    ) -> Result<()> {
        self.dispatch_more(ctx, shader, [size, search, extra, [0.0; 4]], inputs, output, groups)
    }

    fn dispatch_more(&self, ctx: &ID3D11DeviceContext, shader: &ID3D11ComputeShader, params: [[f32; 4]; 4], inputs: &[(u32, &Tex)], output: (u32, &Tex), groups: (u32, u32)) -> Result<()> {
        write(ctx, &self.cs, &params)?;
        unsafe {
            ctx.CSSetShader(shader, None);
            for &(slot, t) in inputs {
                ctx.CSSetShaderResources(slot, Some(&[Some(t.srv.clone())]));
            }
            let uav = [output.1.uav.clone()];
            ctx.CSSetUnorderedAccessViews(output.0, 1, Some(uav.as_ptr()), None);
            ctx.Dispatch(groups.0.max(1), groups.1.max(1), 1);
            // Unbind, so the output can be read and the inputs written next.
            let none: [Option<ID3D11UnorderedAccessView>; 1] = [None];
            ctx.CSSetUnorderedAccessViews(output.0, 1, Some(none.as_ptr()), None);
            ctx.CSSetShaderResources(4, Some(&[None, None, None, None, None]));
        }
        Ok(())
    }

    /// This refresh's picture, at `phase` between A and B, into the swap chain.
    fn draw(&self, ctx: &ID3D11DeviceContext, target: &ID3D11RenderTargetView, plan: &Plan, phase: f64, mode: Mode, b_planes: Option<&super::Planes>) -> Result<()> {
        let sized = self.sized.as_ref().expect("checked");
        let info = self.info.expect("checked");
        let mode_code = if mode == Mode::Flow { 2.0 } else { 1.0 };
        let gen_params: [[f32; 4]; 2] = [
            [if self.a.is_some() { phase as f32 } else { 1.0 }, mode_code, info.width as f32, info.height as f32],
            [self.show_vectors as u8 as f32, self.flow_valid as u8 as f32, self.guards as f32, 0.0],
        ];
        write(ctx, &self.params, &plan.params)?;
        write(ctx, &self.gen_cb, &gen_params)?;
        unsafe {
            ctx.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]);
            let vp = plan.viewport;
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: vp.x as f32, TopLeftY: vp.y as f32, Width: vp.width as f32, Height: vp.height as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
            ctx.RSSetState(&self.rasterizer);
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone()), Some(self.gen_cb.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let flow = sized.dense.srv.clone();
            if sized.nv12 {
                let b = b_planes.expect("uploaded");
                let a = if self.a.is_some() { self.hist.front().unwrap_or(b) } else { b };
                ctx.PSSetShader(&self.ps_nv12, None);
                ctx.PSSetShaderResources(2, Some(&[Some(flow), Some(self.global.srv.clone())]));
                ctx.PSSetShaderResources(12, Some(&[a.views[0].clone(), a.views[1].clone(), b.views[0].clone(), b.views[1].clone()]));
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(12, Some(&[None, None, None, None]));
            } else {
                let (cur, prev) = (self.cur, (self.cur + sized.n() - 1) % sized.n());
                let a = if self.a.is_some() { &sized.rgb[prev] } else { &sized.rgb[cur] };
                let b = &sized.rgb[cur];
                ctx.PSSetShader(&self.ps, None);
                ctx.PSSetShaderResources(0, Some(&[Some(a.srv.clone()), Some(b.srv.clone()), Some(flow), Some(self.global.srv.clone())]));
                ctx.Draw(3, 0);
            }
            // The RGB textures become render targets again on the next real frame.
            ctx.PSSetShaderResources(0, Some(&[None, None, None, None]));
        }
        Ok(())
    }

    /// The content rate, from where new frames land among the captures: a 30 fps game in a 60 fps
    /// capture puts them on every other capture, in a 50 fps capture on a fixed 5-capture pattern.
    /// A still scene only takes frames away, so the ones left still fit. Over the last 2.5 s, the
    /// lowest standard rate whose pattern (at some phase) holds 95% of the new frames; judged only
    /// when there are enough of them to tell (80% of that rate), else the last lock stays.
    fn update_lock(&mut self, now: f64) {
        const WINDOW: f64 = 2.5;
        let recent: Vec<f64> = self.all_times.iter().copied().filter(|t| *t > now - WINDOW).collect();
        if recent.len() < 20 {
            return;
        }
        let capture_interval = (recent[recent.len() - 1] - recent[0]) / (recent.len() - 1) as f64;
        let capture_rate = 1.0 / capture_interval;
        let t0 = recent[0];
        let slots: Vec<f64> = self.new_times.iter().filter(|t| **t >= t0).map(|t| ((t - t0) / capture_interval).round()).collect();
        for rate in [24.0, 25.0, 30.0, 48.0, 50.0, 60.0] {
            if rate > capture_rate + 1.5 {
                break;
            }
            if (slots.len() as f64) < 0.8 * rate * (now - t0) {
                continue;
            }
            let q = (rate / capture_rate).min(1.0);
            let fit = (0..50)
                .map(|j| {
                    let phase = j as f64 / 50.0;
                    let hits = slots.iter().filter(|k| ((*k * q + phase).floor() - ((*k - 1.0) * q + phase).floor()) >= 1.0).count();
                    hits as f64 / slots.len() as f64
                })
                .fold(0.0, f64::max);
            if fit >= 0.95 {
                self.locked = Some(rate);
                return;
            }
        }
    }
}

/// Once a second: the performance box row and the CSV line.
struct Report {
    since: Instant,
    real: u32,
    shown: u32,
    generated: u32,
    draw_ms: Vec<f64>,
    ingest_ms: Vec<f64>,
    log: Option<std::fs::File>,
    started: Instant,
    /// Held-out score sums: |error| x 1000 for repeat, Blend, first Flow, new Flow; the same four
    /// as pixels > 20/255 off; samples.
    repeats: u32,
    score: [u64; SCORE],
    score_logged: [u64; SCORE],
}

/// Per variant: mean error in 8-bit levels, % of pixels more than 20/255 off, mean error on moving
/// pixels; and the moving share (%).
fn score_text(d: &[u64; SCORE]) -> Option<([f64; 8], [f64; 8], [f64; 8], f64)> {
    let n = d[25] as f64;
    if n == 0.0 {
        return None;
    }
    let m = (d[24] as f64).max(1.0);
    Some((
        std::array::from_fn(|k| d[k] as f64 * 0.255 / n),
        std::array::from_fn(|k| d[8 + k] as f64 * 100.0 / n),
        std::array::from_fn(|k| d[16 + k] as f64 * 0.255 / m),
        d[24] as f64 * 100.0 / n,
    ))
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

impl Report {
    fn new() -> Self {
        let log = std::env::var_os("XREVEAL_FRAMEGEN_LOG").and_then(|path| {
            let new = !std::path::Path::new(&path).exists();
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
            if new {
                let _ = writeln!(file, "t_s,mode,real_fps,shown_fps,generated_per_s,draw_ms,ingest_ms,per_generated_ms,gpu_busy_pct,hold_ms,capture_to_screen_p50,capture_to_screen_p99,share_p50,score_samples,moving_pct,{}", ["err", "bad", "mov"].iter().flat_map(|m| VARIANTS.iter().map(move |v| format!("{m}_{v}"))).collect::<Vec<_>>().join(","));
            }
            Some(file)
        });
        Self { since: Instant::now(), real: 0, shown: 0, generated: 0, draw_ms: Vec::new(), ingest_ms: Vec::new(), log, started: Instant::now(), repeats: 0, score: [0; SCORE], score_logged: [0; SCORE] }
    }

    fn reset(&mut self) {
        self.since = Instant::now();
        self.real = 0;
        self.shown = 0;
        self.generated = 0;
        self.repeats = 0;
        self.draw_ms.clear();
        self.ingest_ms.clear();
    }

    fn tick(&mut self, mode: Mode, fg: &FrameGen, shared: &VideoShared) {
        let elapsed = self.since.elapsed().as_secs_f64();
        if elapsed < 1.0 {
            return;
        }
        let real = self.real as f64 / elapsed;
        let shown = self.shown as f64 / elapsed;
        let generated = self.generated as f64 / elapsed;
        let draw = mean(&self.draw_ms);
        let ingest = mean(&self.ingest_ms);
        // Each generated frame's draw, plus the per-real-frame work spread over the generated ones.
        let per_generated = if generated > 0.0 { draw + ingest * real / generated } else { 0.0 };
        let busy = (draw * shown + ingest * real) / 10.0;
        let hold = fg.hold.unwrap_or(0.0) * 1000.0;
        let summary = lock(&shared.stats).summary(0);
        let (c50, c99) = summary.capture_to_screen.unwrap_or((0.0, 0.0));
        let share = summary.arrival_to_screen.map_or(0.0, |s| s.0);
        let row = if mode == Mode::Off {
            format!("Off · {real:.1} → {shown:.0} fps")
        } else {
            format!(
                "{} · {real:.1} → {} fps ({:.0} repeats/s left out, content locked at {}) · GPU {per_generated:.2} ms/gen (draw {draw:.2}, per real {ingest:.2}) · {busy:.1}% · hold {hold:.0} ms{}",
                mode.name(),
                fg.target.map_or(format!("{shown:.0}"), |t| format!("{t:.0} (target, F7)")),
                self.repeats as f64 / elapsed,
                fg.locked.map_or("–".into(), |l| format!("{l:.0}")),
                if fg.show_vectors { " · vectors" } else { "" }
            )
        };
        let mut row = row;
        if let Some((err, _, moving, _)) = score_text(&self.score) {
            row += " · held-out error, all / moving pixels (8-bit levels):";
            for k in 0..VARIANTS.len() {
                row += &format!(" {} {:.2}/{:.1}", VARIANTS[k], err[k], moving[k]);
            }
        }
        *lock(&crate::video::PROTO_FG) = row;
        let delta: [u64; SCORE] = std::array::from_fn(|k| self.score[k] - self.score_logged[k]);
        self.score_logged = self.score;
        let scored = score_text(&delta);
        let score_csv = match scored {
            Some((err, bad, moving, share)) => format!(
                "{},{share:.2},{},{},{}",
                delta[25],
                err.map(|x| format!("{x:.3}")).join(","),
                bad.map(|x| format!("{x:.2}")).join(","),
                moving.map(|x| format!("{x:.3}")).join(",")
            ),
            None => format!("0,0{}", ",".repeat(24)),
        };
        if let Some(log) = self.log.as_mut() {
            let _ = writeln!(
                log,
                "{:.1},{},{real:.2},{shown:.2},{generated:.2},{draw:.4},{ingest:.4},{per_generated:.4},{busy:.3},{hold:.2},{c50:.2},{c99:.2},{share:.2},{score_csv}",
                self.started.elapsed().as_secs_f64(),
                mode.name(),
            );
        }
        self.reset();
    }
}
