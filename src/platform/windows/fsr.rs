//! FSR 3 frame generation — the vendor filler behind xReveal's pacing (ADR 0004, #303, #307).
//!
//! The runtime (`amd_fidelityfx_loader_dx12.dll` and friends, beside the exe, SHA-256s recorded
//! in the vendor notes) exports the v2 key-value API: `ffxCreateContext` and friends. The
//! admissible provider is `ffxProvider_Fsr3FrameGeneration` — the app generates the intermediate
//! into its own D3D12 texture and presents itself; the swapchain-wrapping provider is not used
//! (provider-owned presentation, rejected by the pacing contract). `FFX_FRAMEGENERATION_FLAG_
//! NO_SWAPCHAIN_CONTEXT_NOTIFY` keeps the provider off the swapchain even when one is named.
//!
//! The API's C layouts are transcribed from the v2.3.0 headers (`vendor/fsr3/api`, MIT); the
//! struct types are the API's `ffxStructType_t` sub-ids, and chains link through `pNext`.

use std::ffi::{c_void, CString};
use std::path::PathBuf;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_12_0};
use windows::Win32::Graphics::Direct3D12::{D3D12CreateDevice, ID3D12Device};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH};
use windows::core::{PCSTR, PCWSTR};
use windows_core::Interface;

/// FFX_FRAMEGENERATION_VERSION (4.0.1): the API this file's layouts were transcribed from. The
/// version descriptor built from it crashes the shipped 3.1.6 provider (bisected live, see the
/// create chain below) — kept for when a 4.x runtime is staged.
#[allow(dead_code, clippy::identity_op)] // spelled major | minor | patch, minor 0 included
const FG_VERSION: u32 = (4 << 22) | (0 << 12) | 1;

const DLL: &str = "amd_fidelityfx_loader_dx12.dll";
/// The provider library exports the same five functions; loading it directly skips the loader's
/// provider-selection and pacing machinery (the bisect's next lever).
const PROVIDER_DLL: &str = "amd_fidelityfx_framegeneration_dx12.dll";
/// The vendor staging area, for builds run outside their install layout (the packaging puts the
/// DLLs beside the exe; see the vendor notes).
const STAGING: &str = r"C:\Users\astiw\fg-side-by-side\vendor\fsr3\runtime";

/// Whether FSR 3 can run on this machine, cached for the process (§4's hiding rule: `false`
/// keeps the Engine row to xReveal's alone).
/// What the probe has said so far, without ever blocking: `Pending` until the handshake child
/// lands its answer (§2.3 — the drawer renders with xReveal's engine alone until then).
pub fn probe_state() -> crate::platform::FsrProbe {
    match PROBED.get() {
        Some(Ok(())) => crate::platform::FsrProbe::Available,
        Some(Err(reason)) => crate::platform::FsrProbe::Unavailable(reason),
        None => crate::platform::FsrProbe::Pending,
    }
}

/// Starts the probe on a background thread if it hasn't started. Idempotent; the thread's
/// whole job is to fill the cache, so `available()`/`probe_state()` never has to spawn.
pub fn warm() {
    static KICKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !KICKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        std::thread::spawn(|| {
            let _ = probe();
        });
    }
}

static PROBED: std::sync::OnceLock<Result<(), &'static str>> = std::sync::OnceLock::new();

fn probe() -> Result<(), &'static str> {
    *PROBED.get_or_init(|| {
        // Under the unit-test harness a child would be a fork of the test runner, so the
        // honest answer is a cached "unknown": the hardware tests probe for real.
        #[cfg(test)]
        let answer = Err("FSR 3's availability isn't probed under the test harness.");
        #[cfg(not(test))]
        let answer = subprocess_probe();
        answer
    })
}

/// Whether the vendor runtime actually RUNS here is only knowable by attempting the full
/// handshake — and on machines where the provider faults (see the vendor notes), that attempt
/// access-violates inside AMD's binary. So the probe runs in a throwaway child of this exe
/// (`XREVEAL_FSR_SELF_PROBE`, handled first thing in `main`): a crash or a hang both read as
/// "unavailable", and the real app never dies finding out.
#[cfg(not(test))]
fn subprocess_probe() -> Result<(), &'static str> {
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().map_err(|_| "FSR 3 couldn't be checked.")?;
    let mut child = Command::new(exe)
        .env("XREVEAL_FSR_SELF_PROBE", "1")
        // A GUI app's child would flash a console otherwise.
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .map_err(|_| "FSR 3 couldn't be checked.")?;
    let started = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if started.elapsed() > Duration::from_secs(30) => {
                let _ = child.kill();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break None,
        }
    };
    match code {
        Some(0) => Ok(()),
        Some(3) => Err("The FSR 3 runtime isn't installed."),
        Some(4) => Err("This machine can't run FSR 3's D3D12 runtime."),
        _ => Err("FSR 3's frame generation doesn't run on this machine."),
    }
}

/// The child side of the probe: attempt everything for real. The exit code encodes the stage
/// that failed (3 runtime, 4 device, 5 create); a provider fault kills the process with
/// whatever the crash leaves — the parent reads any non-zero as "doesn't run".
pub fn self_probe_exit_code() -> i32 {
    match probe_once() {
        Ok(()) => 0,
        Err("The FSR 3 runtime isn't installed.") => 3,
        Err("This machine can't run FSR 3's D3D12 runtime.") => 4,
        Err(_) => 5,
    }
}

/// The full handshake, attempted in earnest: load, device, and a real context create + teardown.
/// In-process this can crash the provider's way — the caller is the probe child (and the
/// hardware tests).
fn probe_once() -> Result<(), &'static str> {
    drop(Fsr::new(640, 360)?);
    Ok(())
}

/// The five v2 entry points, resolved once from the loader DLL.
struct Api {
    _module: HMODULE,
    create_context: unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader, *const FfxAllocationCallbacks) -> u32,
    destroy_context: unsafe extern "system" fn(*mut *mut c_void, *const FfxAllocationCallbacks) -> u32,
    configure: unsafe extern "system" fn(*mut c_void, *const FfxApiHeader) -> u32,
    /// The version and memory-usage queries go through here (the VRAM number for §4's budget).
    #[allow(dead_code)]
    query: unsafe extern "system" fn(*mut c_void, *mut FfxApiHeader) -> u32,
    dispatch: unsafe extern "system" fn(*mut c_void, *const FfxApiHeader) -> u32,
}

unsafe extern "system" fn on_message(kind: u32, message: *const u16) {
    let text = unsafe { windows::core::PCWSTR(message).to_string() }.unwrap_or_default();
    let _ = kind;
    eprintln!("fsr: {text}");
}

impl Api {
    fn load() -> Result<Self, &'static str> {
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.to_path_buf());
        }
        candidates.push(PathBuf::from(STAGING));
        // The A/B lever for vendor-side faults: point the handshake at another staged runtime
        // (e.g. the 3.1.0 DLLs beside this one) without rebuilding.
        if let Ok(other) = std::env::var("XREVEAL_FSR_RUNTIME") {
            candidates.insert(0, PathBuf::from(other));
        }
        let dir = candidates.iter().find(|d| d.join(DLL).is_file()).ok_or("The FSR 3 runtime isn't installed.")?;
        // The loader is a thin proxy: it finds its providers by NAME through the standard search
        // (which starts at the exe, not here). Preloading them holds the module table entries, so
        // the loader's own lookups resolve to the files beside it.
        for provider in ["amd_fidelityfx_framegeneration_dx12.dll", "amd_fidelityfx_upscaler_dx12.dll", "amd_acs_x64.dll", "amd_ags_x64.dll"] {
            let path = dir.join(provider);
            let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
            let handle = unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH) };
            eprintln!("fsr: preload {provider} -> {:?}", handle.is_ok());
        }
        // Which library serves the API: the provider DLL directly (the bisect's lever — the
        // loader's dispatch vintage may be the crasher), falling back to the loader.
        let api_dll = if std::env::var("XREVEAL_FSR_VIA_LOADER").is_ok() { DLL } else { PROVIDER_DLL };
        let path = dir.join(api_dll);
        let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
        // ALTERED_SEARCH_PATH: the runtime's own dependencies (ags, upscaler) load from the
        // DLL's directory, which the plain search path doesn't cover.
        let module = unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH) }
            .map_err(|_| "The FSR 3 runtime failed to load.")?;
        eprintln!("fsr: loader loaded");
        let resolve = |name: &str| -> Result<*const c_void, &'static str> {
            let narrow = CString::new(name).unwrap();
            let address = unsafe { GetProcAddress(module, PCSTR(narrow.as_ptr() as *const u8)) };
            address.map(|f| f as *const c_void).ok_or("The FSR 3 runtime is incomplete.")
        };
        // The exports are plain C functions; the v2.3.0 signatures are fixed and transcribed
        // into this file's types.
        Ok(Self {
            _module: module,
            create_context: unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader, *const FfxAllocationCallbacks) -> u32>(resolve("ffxCreateContext")?) },
            destroy_context: unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut *mut c_void, *const FfxAllocationCallbacks) -> u32>(resolve("ffxDestroyContext")?) },
            configure: unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut c_void, *const FfxApiHeader) -> u32>(resolve("ffxConfigure")?) },
            query: unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut c_void, *mut FfxApiHeader) -> u32>(resolve("ffxQuery")?) },
            dispatch: unsafe { std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut c_void, *const FfxApiHeader) -> u32>(resolve("ffxDispatch")?) },
        })
    }
}

fn d3d12_device() -> Result<ID3D12Device, windows::core::Error> {
    let level = match std::env::var("XREVEAL_FSR_FL").as_deref() {
        Ok("120") => D3D_FEATURE_LEVEL_12_0,
        _ => D3D_FEATURE_LEVEL_11_0,
    };
    let mut device: Option<ID3D12Device> = None;
    unsafe { D3D12CreateDevice(None, level, &mut device) }?;
    device.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(1)))
}

// --- The v2 API's C layouts (api/ffx_api_types.h, api/ffx_framegeneration.h, api/dx12/ffx_api_dx12.h) ---

#[repr(C)]
struct FfxApiHeader {
    kind: u64,
    next: *mut FfxApiHeader,
}

#[repr(C)]
struct FfxAllocationCallbacks {
    user_data: *mut c_void,
    alloc: Option<unsafe extern "system" fn(*mut c_void, u64) -> *mut c_void>,
    dealloc: Option<unsafe extern "system" fn(*mut c_void, *mut c_void)>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiDimensions2D {
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiRect2D {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiFloatCoords2D {
    x: f32,
    y: f32,
}

/// `FfxApiResourceDescription`: the C unions (width/size &c.) are same-sized u32s at the same
/// offsets, so plain fields carry the texture shape.
#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiResourceDescription {
    kind: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    mip_count: u32,
    flags: u32,
    usage: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiResource {
    resource: *mut c_void,
    description: FfxApiResourceDescription,
    state: u32,
}

const FFX_API_RESOURCE_TYPE_TEXTURE2D: u32 = 2;
const FFX_API_RESOURCE_STATE_COMMON: u32 = 1 << 0;
const FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM: u32 = 10;

// struct-type ids (ffx_api.h's MAKE_* combiners).
const CREATE_BACKEND_DX12: u64 = 0x00000002u64; // FFX_API_CREATE_CONTEXT_DESC_TYPE_BACKEND_DX12
const CREATE_CONTEXT_DESC_FRAMEGENERATION: u64 = 0x00020001u64; // EFFECT FRAMEGENERATION | sub 0x01
const CONFIGURE_DESC_TYPE_FRAMEGENERATION: u64 = 0x00020002u64;
const DISPATCH_DESC_TYPE_FRAMEGENERATION: u64 = 0x00020003u64;
const DISPATCH_DESC_TYPE_FRAMEGENERATION_PREPARE_V2: u64 = 0x0002000cu64;
/// Crashes the shipped 3.1.6 provider (an unknown type it dereferences); kept with its struct
/// for a 4.x runtime.
#[allow(dead_code)]
const CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATION_VERSION: u64 = 0x0002000eu64;
const CONFIGURE_DESC_TYPE_GLOBALDEBUG: u64 = 7u64;

/// `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`: only interpolate; never touch the
/// swapchain.
const FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY: u32 = 1 << 3;

/// `ffxCreateBackendDX12Desc`.
#[repr(C)]
struct FfxCreateBackendDx12Desc {
    header: FfxApiHeader,
    device: *mut c_void,
}

// --- The swapchain provider's create descs (api/dx12/ffx_api_framegeneration_dx12.h). Probe
// --- only: provider-owned presentation is ADR 0004-rejected for shipping, but this provider
// --- is the path AMD's sample exercises, so whether it runs here is a live question.
#[cfg(test)]
const CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATIONSWAPCHAIN_FOR_HWND: u64 = 0x00030006u64;
#[cfg(test)]
const CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATIONSWAPCHAIN_VERSION: u64 = 0x0003000bu64;

/// `ffxCreateContextDescFrameGenerationSwapChainForHwndDX12`: the provider creates (and owns)
/// the swapchain for `hwnd` and hands back the wrapped interface.
#[cfg(test)]
#[repr(C)]
struct FfxCreateContextDescFrameGenerationSwapChainForHwnd {
    header: FfxApiHeader,
    swapchain: *mut *mut c_void,
    hwnd: windows::Win32::Foundation::HWND,
    desc: *mut windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_DESC1,
    fullscreen_desc: *mut c_void,
    factory: *mut c_void,
    game_queue: *mut c_void,
}

/// `ffxCreateContextDescFrameGenerationSwapChainVersionDX12`.
#[cfg(test)]
#[repr(C)]
struct FfxCreateContextDescFrameGenerationSwapChainVersion {
    header: FfxApiHeader,
    version: u32,
}

/// `ffxCreateContextDescFrameGeneration`.
#[repr(C)]
struct FfxCreateContextDescFrameGeneration {
    header: FfxApiHeader,
    flags: u32,
    display_size: FfxApiDimensions2D,
    max_render_size: FfxApiDimensions2D,
    back_buffer_format: u32,
}

/// `ffxCreateContextDescFrameGenerationVersion`: names the API version the caller was built
/// against. Crashes the shipped 3.1.6 provider (an unknown type it dereferences) — used only
/// with a 4.x runtime.
#[allow(dead_code)]
#[repr(C)]
struct FfxCreateContextDescFrameGenerationVersion {
    header: FfxApiHeader,
    version: u32,
}

/// `ffxConfigureDescFrameGeneration`. The callbacks and swap chain drive the provider's
/// swapchain-wrapping mode; with `NO_SWAPCHAIN_CONTEXT_NOTIFY` on every dispatch the context
/// only interpolates (ADR 0004: presentation stays xReveal's).
#[repr(C)]
struct FfxConfigureDescFrameGeneration {
    header: FfxApiHeader,
    swap_chain: *mut c_void,
    present_callback: Option<unsafe extern "system" fn(*mut FfxApiHeader, *mut c_void) -> u32>,
    present_callback_context: *mut c_void,
    frame_generation_callback: Option<unsafe extern "system" fn(*mut FfxDispatchDescFrameGeneration, *mut c_void) -> u32>,
    frame_generation_callback_context: *mut c_void,
    frame_generation_enabled: bool,
    allow_async_workloads: bool,
    hud_less_color: FfxApiResource,
    flags: u32,
    only_present_generated: bool,
    generation_rect: FfxApiRect2D,
    frame_id: u64,
}

/// `ffxDispatchDescFrameGenerationPrepareV2`: the optical-flow pass for a pair. Console capture
/// has no game vectors — the runtime computes its own flow from the frames (the depth and motion
/// vector resources stay empty), so the camera fields are neutral.
#[repr(C)]
struct FfxDispatchDescFrameGenerationPrepareV2 {
    header: FfxApiHeader,
    frame_id: u64,
    flags: u32,
    command_list: *mut c_void,
    render_size: FfxApiDimensions2D,
    jitter_offset: FfxApiFloatCoords2D,
    motion_vector_scale: FfxApiFloatCoords2D,
    frame_time_delta: f32,
    reset: bool,
    camera_near: f32,
    camera_far: f32,
    camera_fov_angle_vertical: f32,
    view_space_to_meters_factor: f32,
    depth: FfxApiResource,
    motion_vectors: FfxApiResource,
    camera_position: [f32; 3],
    camera_up: [f32; 3],
    camera_right: [f32; 3],
    camera_forward: [f32; 3],
}

/// `ffxDispatchDescFrameGeneration`: generates into `outputs[0]` from `present_color`.
#[repr(C)]
struct FfxDispatchDescFrameGeneration {
    header: FfxApiHeader,
    command_list: *mut c_void,
    present_color: FfxApiResource,
    outputs: [FfxApiResource; 4],
    num_generated_frames: u32,
    reset: bool,
    backbuffer_transfer_function: u32,
    min_max_luminance: [f32; 2],
    generation_rect: FfxApiRect2D,
    frame_id: u64,
}

/// `ffxConfigureDescGlobalDebug`, so the runtime's complaints land in the log instead of nowhere.
#[repr(C)]
struct FfxConfigureDescGlobalDebug {
    header: FfxApiHeader,
    effect_id: u64,
    message: Option<unsafe extern "system" fn(u32, *const u16)>,
    debug_level: u32,
}

/// `ffxQueryDescGetVersions`: enumerates the providers for an effect on this device — the DLL
/// carries more than one (FSR 3's own and a vendor ML one), and the query is how the direct
/// provider's id is found for an explicit override.
#[repr(C)]
struct FfxQueryDescGetVersions {
    header: FfxApiHeader,
    create_desc_type: u64,
    device: *mut c_void,
    output_count: *mut u64,
    version_ids: *mut u64,
    version_names: *mut *const u8,
}

/// `ffxOverrideVersion`: pins the context to one provider's version id.
#[repr(C)]
struct FfxOverrideVersion {
    header: FfxApiHeader,
    version_id: u64,
}

const QUERY_DESC_TYPE_GET_VERSIONS: u64 = 4u64;
const DESC_TYPE_OVERRIDE_VERSION: u64 = 5u64;

/// An initialized FSR 3 context on the machine's own D3D12 device.
pub struct Fsr {
    api: Api,
    _device: ID3D12Device,
    context: *mut c_void,
    frame_id: u64,
    width: u32,
    height: u32,
}

// The context is owned by the video thread alone (like the rest of the GPU state).
unsafe impl Send for Fsr {}

impl Fsr {
    /// Opens the runtime, creates the D3D12 device and the frame generation context for a source
    /// of `width` × `height`. The intermediate lands in an R8G8B8A8 texture we allocate (the
    /// bridge converts to and from the source's NV12 planes). Called from the video thread's
    /// per-pair path, wired as the Engine::Fsr integration lands (#307's next step).
    #[allow(dead_code)]
    pub fn new(width: u32, height: u32) -> Result<Self, &'static str> {
        let api = Api::load()?;
        let device = d3d12_device().map_err(|_| "This machine can't run FSR 3's D3D12 runtime.")?;
        let device_raw = device.as_raw();

        // The DLL carries more than one frame-generation provider (FSR 3's own and a vendor ML
        // one that needs newer hardware). Query what this device can run — a two-step query, per
        // the API: count first (arrays untouched), then the ids and names into buffers sized to
        // that count — and pin the direct FSR 3 provider explicitly.
        let versions = |count: &mut u64, ids: *mut u64, names: *mut *const u8| {
            let mut query = FfxQueryDescGetVersions {
                header: FfxApiHeader { kind: QUERY_DESC_TYPE_GET_VERSIONS, next: std::ptr::null_mut() },
                create_desc_type: CREATE_CONTEXT_DESC_FRAMEGENERATION,
                device: device_raw,
                output_count: count,
                version_ids: ids,
                version_names: names,
            };
            unsafe { (api.query)(std::ptr::null_mut(), &mut query as *mut _ as *mut FfxApiHeader) }
        };
        let mut count: u64 = 0;
        let code = versions(&mut count, std::ptr::null_mut(), std::ptr::null_mut());
        if code != 0 {
            return Err("FSR 3's provider query failed.");
        }
        let mut ids = [0u64; 8];
        let mut names: [*const u8; 8] = [std::ptr::null(); 8];
        let mut capacity = count.min(8);
        let code = versions(&mut capacity, ids.as_mut_ptr(), names.as_mut_ptr());
        if code != 0 {
            return Err("FSR 3's provider query failed.");
        }
        // The provider's name is its bare version ("3.1.6" on the Reference PC) — on an RTX 30
        // the loader offers exactly one frame-generation provider, FSR 3's own (the vendor ML
        // one needs RTX 40+ and isn't offered here). Pin the first offered; the machine's list
        // decides, per the hiding rule.
        let mut picked: Option<(u64, String)> = None;
        for i in 0..capacity as usize {
            let name = unsafe { std::ffi::CStr::from_ptr(names[i] as *const i8) }.to_string_lossy().into_owned();
            eprintln!("fsr: provider {i}: {} ({name})", ids[i]);
            if picked.is_none() {
                picked = Some((ids[i], name));
            }
        }
        let Some((version_id, name)) = picked else {
            return Err("No FSR 3 provider for this device.");
        };
        eprintln!("fsr: pinned provider {name} (id {version_id:#x})");

        // The create chain, in the SDK sample's exact order: effect desc → backend → version →
        // override — and zero-initialized like the C++ helpers build them (padding included: the
        // runtime copies whole descriptors).
        let max = FfxApiDimensions2D { width, height };
        let chain_zeroed = |zero: &mut [u8]| zero.fill(0);
        let mut override_version = unsafe {
            let mut d: FfxOverrideVersion = std::mem::zeroed();
            chain_zeroed(std::slice::from_raw_parts_mut(&mut d as *mut _ as *mut u8, std::mem::size_of_val(&d)));
            d
        };
        override_version.header.kind = DESC_TYPE_OVERRIDE_VERSION;
        override_version.version_id = version_id;
        let mut version = unsafe {
            let mut d: FfxCreateContextDescFrameGenerationVersion = std::mem::zeroed();
            chain_zeroed(std::slice::from_raw_parts_mut(&mut d as *mut _ as *mut u8, std::mem::size_of_val(&d)));
            d
        };
        version.header.kind = CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATION_VERSION;
        version.header.next = &mut override_version as *mut _ as *mut FfxApiHeader;
        version.version = FG_VERSION;
        let mut backend = unsafe {
            let mut d: FfxCreateBackendDx12Desc = std::mem::zeroed();
            chain_zeroed(std::slice::from_raw_parts_mut(&mut d as *mut _ as *mut u8, std::mem::size_of_val(&d)));
            d
        };
        backend.header.kind = CREATE_BACKEND_DX12;
        backend.header.next = &mut version as *mut _ as *mut FfxApiHeader;
        backend.device = device_raw;
        let mut create = unsafe {
            let mut d: FfxCreateContextDescFrameGeneration = std::mem::zeroed();
            chain_zeroed(std::slice::from_raw_parts_mut(&mut d as *mut _ as *mut u8, std::mem::size_of_val(&d)));
            d
        };
        create.header.kind = CREATE_CONTEXT_DESC_FRAMEGENERATION;
        create.header.next = &mut backend as *mut _ as *mut FfxApiHeader;
        create.flags = 0;
        create.display_size = max;
        create.max_render_size = max;
        create.back_buffer_format = FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM;
        eprintln!("fsr: creating context (provider {name}, sample order, zeroed)");

        let mut context: *mut c_void = std::ptr::null_mut();
        let code = unsafe { (api.create_context)(&mut context, &mut create as *mut _ as *mut FfxApiHeader, std::ptr::null()) };
        if code != 0 || context.is_null() {
            eprintln!("fsr: create returned {code}");
            return Err("FSR 3's frame generation context failed to start.");
        }

        // The context's debug hook: the runtime's complaints land in the log instead of nowhere.
        let debug = FfxConfigureDescGlobalDebug {
            header: FfxApiHeader { kind: CONFIGURE_DESC_TYPE_GLOBALDEBUG, next: std::ptr::null_mut() },
            effect_id: CREATE_CONTEXT_DESC_FRAMEGENERATION,
            message: Some(on_message),
            debug_level: 0xfffffffu32,
        };
        unsafe { (api.configure)(context, &debug as *const _ as *const FfxApiHeader) };

        let configure = FfxConfigureDescFrameGeneration {
            header: FfxApiHeader { kind: CONFIGURE_DESC_TYPE_FRAMEGENERATION, next: std::ptr::null_mut() },
            swap_chain: std::ptr::null_mut(),
            present_callback: None,
            present_callback_context: std::ptr::null_mut(),
            frame_generation_callback: None,
            frame_generation_callback_context: std::ptr::null_mut(),
            frame_generation_enabled: false,
            allow_async_workloads: false,
            hud_less_color: empty_resource(),
            flags: FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY,
            only_present_generated: false,
            generation_rect: FfxApiRect2D { left: 0, top: 0, width: width as i32, height: height as i32 },
            frame_id: 0,
        };
        let code = unsafe { (api.configure)(context, &configure as *const _ as *const FfxApiHeader) };
        if code != 0 {
            unsafe { (api.destroy_context)(&mut context, std::ptr::null()) };
            return Err("FSR 3's frame generation configuration was refused.");
        }
        Ok(Self { api, _device: device, context, frame_id: 0, width, height })
    }

    /// Generates the pair's intermediate into `output` (an ID3D12Resource of R8G8B8A8 at the
    /// source size) from `present_color` (same shape). `command_list` records the work; the
    /// caller submits and waits. `reset` marks a scene cut. The bridge on the D3D11 side converts
    /// to and from the source's NV12 planes. Wired as the Engine::Fsr integration lands.
    #[allow(dead_code)]
    pub fn generate(
        &mut self,
        command_list: *mut c_void,
        present_color: *mut c_void,
        output: *mut c_void,
        frame_time_delta_ms: f32,
        reset: bool,
    ) -> Result<(), &'static str> {
        self.frame_id += 1;
        let size = FfxApiDimensions2D { width: self.width, height: self.height };
        let resource = |pointer: *mut c_void| FfxApiResource {
            resource: pointer,
            description: FfxApiResourceDescription {
                kind: FFX_API_RESOURCE_TYPE_TEXTURE2D,
                format: FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM,
                width: self.width,
                height: self.height,
                depth: 0,
                mip_count: 1,
                flags: 0,
                usage: 0,
            },
            state: FFX_API_RESOURCE_STATE_COMMON,
        };
        let mut prepare = FfxDispatchDescFrameGenerationPrepareV2 {
            header: FfxApiHeader { kind: DISPATCH_DESC_TYPE_FRAMEGENERATION_PREPARE_V2, next: std::ptr::null_mut() },
            frame_id: self.frame_id,
            flags: FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY,
            command_list,
            render_size: size,
            jitter_offset: FfxApiFloatCoords2D { x: 0.0, y: 0.0 },
            motion_vector_scale: FfxApiFloatCoords2D { x: 1.0, y: 1.0 },
            frame_time_delta: frame_time_delta_ms,
            reset,
            camera_near: 0.0,
            camera_far: 0.0,
            camera_fov_angle_vertical: 0.0,
            view_space_to_meters_factor: 1.0,
            depth: empty_resource(),
            motion_vectors: empty_resource(),
            camera_position: [0.0; 3],
            camera_up: [0.0, 1.0, 0.0],
            camera_right: [1.0, 0.0, 0.0],
            camera_forward: [0.0, 0.0, -1.0],
        };
        let mut outputs = [empty_resource(); 4];
        outputs[0] = resource(output);
        let dispatch = FfxDispatchDescFrameGeneration {
            header: FfxApiHeader { kind: DISPATCH_DESC_TYPE_FRAMEGENERATION, next: &mut prepare as *mut _ as *mut FfxApiHeader },
            command_list,
            present_color: resource(present_color),
            outputs,
            num_generated_frames: 1,
            reset,
            backbuffer_transfer_function: 0, // sRGB
            min_max_luminance: [0.0, 12.5],
            generation_rect: FfxApiRect2D { left: 0, top: 0, width: self.width as i32, height: self.height as i32 },
            frame_id: self.frame_id,
        };
        let code = unsafe { (self.api.dispatch)(self.context, &dispatch as *const _ as *const FfxApiHeader) };
        if code != 0 {
            return Err("FSR 3's frame generation dispatch failed.");
        }
        Ok(())
    }
}

impl Drop for Fsr {
    fn drop(&mut self) {
        if !self.context.is_null() {
            unsafe { (self.api.destroy_context)(&mut self.context, std::ptr::null()) };
            self.context = std::ptr::null_mut();
        }
    }
}

fn empty_resource() -> FfxApiResource {
    FfxApiResource {
        resource: std::ptr::null_mut(),
        description: FfxApiResourceDescription {
            kind: FFX_API_RESOURCE_TYPE_TEXTURE2D,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            mip_count: 1,
            flags: 0,
            usage: 0,
        },
        state: FFX_API_RESOURCE_STATE_COMMON,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_QUEUE_DESC, ID3D12CommandQueue};
    use windows::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RtlCaptureStackBackTrace, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    use windows::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    use windows::core::w;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, RegisterClassExW, CW_USEDEFAULT, WNDCLASSEXW, WINDOW_EX_STYLE,
        WS_OVERLAPPEDWINDOW,
    };

    /// The provider accepts the direct model on this machine: context + configuration with no
    /// swapchain named and `NO_SWAPCHAIN_CONTEXT_NOTIFY` set. Runs against the real GPU and the
    /// staged runtime — `cargo test fsr -- --ignored`.
    #[test]
    #[ignore]
    fn the_runtime_accepts_the_direct_model() {
        unsafe { AddVectoredExceptionHandler(1, Some(fault_logger)) };
        let mut fsr = Fsr::new(1920, 1080).expect("FSR 3 context with a null swapchain and the notify-off flag");
        let _ = &mut fsr;
    }

    /// The swapchain provider — the path AMD's own sample exercises, and the one the direct
    /// provider's defect doesn't touch. Its create makes the provider build its own swapchain
    /// for a window we hand it (never shown), on a throwaway D3D12 queue. Question answered
    /// here: does the vendor's swapchain route run on this machine at all?
    /// `cargo test the_swapchain_provider -- --ignored --no-capture -- --test-threads=1` —
    /// alone, and after the direct probe: the loader's provider slots are global state, and two
    /// context creates racing in one process is not a measurement.
    #[test]
    #[ignore]
    fn the_swapchain_provider_creates_on_this_machine() {
        unsafe { AddVectoredExceptionHandler(1, Some(fault_logger)) };
        let api = Api::load().expect("the FSR 3 runtime loads");
        let device = d3d12_device().expect("a D3D12 device");
        let device_raw = device.as_raw();
        let queue: ID3D12CommandQueue = unsafe {
            // Type defaults to DIRECT (0): game frames render here, the provider interpolates.
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())
        }
        .expect("a direct command queue");

        // The swapchain effect's provider slot is separate from the direct effect's: query what
        // this device is offered (same two-step shape), pin what comes back.
        let versions = |count: &mut u64, ids: *mut u64, names: *mut *const u8| {
            let mut query = FfxQueryDescGetVersions {
                header: FfxApiHeader { kind: QUERY_DESC_TYPE_GET_VERSIONS, next: std::ptr::null_mut() },
                create_desc_type: CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATIONSWAPCHAIN_FOR_HWND,
                device: device_raw,
                output_count: count,
                version_ids: ids,
                version_names: names,
            };
            unsafe { (api.query)(std::ptr::null_mut(), &mut query as *mut _ as *mut FfxApiHeader) }
        };
        let mut count: u64 = 0;
        assert_eq!(versions(&mut count, std::ptr::null_mut(), std::ptr::null_mut()), 0, "the swapchain provider query");
        let mut ids = [0u64; 8];
        let mut names: [*const u8; 8] = [std::ptr::null(); 8];
        let mut capacity = count.min(8);
        assert_eq!(versions(&mut capacity, ids.as_mut_ptr(), names.as_mut_ptr()), 0, "the swapchain provider query");
        for i in 0..capacity as usize {
            let name = unsafe { std::ffi::CStr::from_ptr(names[i] as *const i8) }.to_string_lossy().into_owned();
            eprintln!("fsr: swapchain provider {i}: {} ({name})", ids[i]);
        }
        let version_id = ids[0];
        assert_ne!(version_id, 0, "a swapchain provider is offered on this device");

        let hwnd = unsafe { probe_window() };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 320,
            Height: 240,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
            ..Default::default()
        };
        let factory: IDXGIFactory = unsafe { CreateDXGIFactory1() }.expect("a DXGI factory");

        let mut version = unsafe { std::mem::zeroed::<FfxCreateContextDescFrameGenerationSwapChainVersion>() };
        version.header.kind = CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATIONSWAPCHAIN_VERSION;
        version.version = 0x00C01007; // FFX_FRAMEGENERATION_SWAPCHAIN_DX12_VERSION: (3<<22)|(1<<12)|7
        let mut override_version = unsafe { std::mem::zeroed::<FfxOverrideVersion>() };
        override_version.header.kind = DESC_TYPE_OVERRIDE_VERSION;
        override_version.version_id = version_id;
        // Linked before `create` takes its pointer to `version`: a write after that is one rustc
        // can't see read, and CI's -D warnings refuses it.
        version.header.next = &mut override_version as *mut _ as *mut FfxApiHeader;
        let mut wrapped: *mut c_void = std::ptr::null_mut();
        let mut create = unsafe { std::mem::zeroed::<FfxCreateContextDescFrameGenerationSwapChainForHwnd>() };
        create.header.kind = CREATE_CONTEXT_DESC_TYPE_FRAMEGENERATIONSWAPCHAIN_FOR_HWND;
        create.header.next = &mut version as *mut _ as *mut FfxApiHeader;
        create.swapchain = &mut wrapped;
        create.hwnd = hwnd;
        create.desc = &desc as *const _ as *mut windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_DESC1;
        create.fullscreen_desc = std::ptr::null_mut();
        create.factory = &factory as *const _ as *mut c_void;
        create.game_queue = &queue as *const _ as *mut c_void;

        eprintln!("fsr: creating the swapchain context (provider-owned swapchain for our hidden window)");
        let mut context: *mut c_void = std::ptr::null_mut();
        let code = unsafe { (api.create_context)(&mut context, &mut create as *mut _ as *mut FfxApiHeader, std::ptr::null()) };
        eprintln!("fsr: swapchain create returned {code:#x}, context {:p}", context);
        assert_eq!(code, 0, "the swapchain provider's context creates");
        assert!(!wrapped.is_null(), "the wrapped swapchain comes back");
        unsafe { (api.destroy_context)(&mut context, std::ptr::null()) };
        eprintln!("fsr: swapchain context destroyed cleanly");
    }

    /// The probe window's proc: everything to the default handler (windows-rs's
    /// `DefWindowProcW` is a Rust fn; the class registration wants an `extern "system"` one).
    unsafe extern "system" fn probe_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// A never-shown window for the swapchain probe (the provider needs an HWND to build its
    /// swapchain against).
    unsafe fn probe_window() -> HWND {
        let class = w!("xreveal_fsr_probe");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(probe_wndproc),
            lpszClassName: class,
            ..Default::default()
        };
        unsafe { RegisterClassExW(&wc) };
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("xreveal fsr probe"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                320,
                240,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        }
    }

    /// Names the faulting module and offset before the process dies: the AV's address mapped
    /// through the loaded-module list, with registers, AV kind, the stack walk, and the runtime
    /// bytes. Ordered so the fragile reads come last — a null rip once nested the logger into
    /// its own access violation.
    unsafe extern "system" fn fault_logger(info: *mut EXCEPTION_POINTERS) -> i32 {
        let record = unsafe { &*(*info).ExceptionRecord };
        if record.ExceptionCode.0 != 0xc0000005u32 as i32 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let address = record.ExceptionAddress as usize;
        let mut module: HMODULE = HMODULE(std::ptr::null_mut());
        let named = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(address as *const u16),
                &mut module,
            )
        };
        let fault_base = module.0 as usize;
        let mut path = [0u16; 512];
        if named.is_ok() {
            let len = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
            let file = String::from_utf16_lossy(&path[..len.min(512)]);
            eprintln!("fsr: AV at {address:#x} = {} + {:#x}", file, address.wrapping_sub(fault_base));
        } else {
            eprintln!("fsr: AV at {address:#x} (module unknown)");
        }
        let ctx = unsafe { &*(*info).ContextRecord };
        eprintln!(
            "fsr: registers rip {:#x} rax {:#x} rcx {:#x} rdx {:#x} r8 {:#x} r9 {:#x} rsp {:#x}",
            ctx.Rip, ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.R8, ctx.R9, ctx.Rsp,
        );
        // Access-violation detail: [0] = 0 read / 1 write / 8 DEP-execute, [1] = the accessed
        // (or, for DEP, the target) address. Distinguishes a bad load from a null call.
        let info0 = *record.ExceptionInformation.first().unwrap_or(&0);
        let info1 = *record.ExceptionInformation.get(1).unwrap_or(&0);
        eprintln!("fsr: av kind {info0} accessed {info1:#x}");
        // The handler runs on the faulting thread: frames past the exception dispatcher are the
        // provider's own call chain — the artifact for the upstream conversation.
        let mut frames = [std::ptr::null_mut::<c_void>(); 24];
        let got = unsafe { RtlCaptureStackBackTrace(2, &mut frames, None) };
        for (i, frame) in frames.iter().enumerate().take(got as usize) {
            let frame = *frame as usize;
            let mut module: HMODULE = HMODULE(std::ptr::null_mut());
            let named = unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    PCWSTR(frame as *const u16),
                    &mut module,
                )
            };
            let mut path = [0u16; 512];
            let file = if named.is_ok() {
                let len = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
                let name = String::from_utf16_lossy(&path[..len.min(512)]);
                name.rsplit(['\\']).next().unwrap_or(&name).to_string()
            } else {
                "?".to_string()
            };
            let base = module.0 as usize;
            eprintln!("fsr:   #{i} {:#x} {} + {:#x}", frame, file, frame.wrapping_sub(base));
        }
        // Runtime bytes at RIP and across the dispatch slot: if they differ from the on-disk
        // image, the provider patches its own code pages — the file's static bytes then say
        // nothing about what executed. Only when the addresses are mapped and sane.
        let rip = ctx.Rip as usize;
        if rip > 0x10000 {
            let bytes: [u8; 16] = unsafe { std::ptr::read_unaligned(rip as *const [u8; 16]) };
            eprintln!("fsr: bytes at rip {}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
        } else {
            eprintln!("fsr: rip is null — a null function pointer was called");
            // The `call` pushed its return address before the target died: [rsp] names the
            // caller inside the provider. rdx held a module-adjacent code pointer both runs.
            let resolve = |what: &str, addr: usize| {
                let mut m: HMODULE = HMODULE(std::ptr::null_mut());
                let ok = unsafe {
                    GetModuleHandleExW(
                        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                        PCWSTR(addr as *const u16),
                        &mut m,
                    )
                };
                let mut p = [0u16; 512];
                if ok.is_ok() {
                    let len = unsafe { GetModuleFileNameW(Some(m), &mut p) } as usize;
                    let name = String::from_utf16_lossy(&p[..len.min(512)]);
                    let base = m.0 as usize;
                    eprintln!("fsr:   {what} {addr:#x} = {} + {:#x}", name.rsplit(['\\']).next().unwrap_or(&name), addr.wrapping_sub(base));
                } else {
                    eprintln!("fsr:   {what} {addr:#x} (module unknown)");
                }
            };
            for off in [0usize, 8, 16, 24] {
                let ret = unsafe { std::ptr::read_unaligned((ctx.Rsp as usize + off) as *const usize) };
                resolve(&format!("rsp+{off}"), ret);
            }
            resolve("rdx", ctx.Rdx as usize);
        }
        let rax = ctx.Rax as usize;
        if named.is_ok() && rax >= fault_base && rax < fault_base + 0x263c000 {
            let slot = unsafe { std::ptr::read_unaligned((rax + 0x28) as *const u64) };
            let vtable = unsafe { std::ptr::read_unaligned(rax as *const u64) };
            eprintln!("fsr: [rax] {vtable:#x}  [rax+0x28] {slot:#x}");
        }
        EXCEPTION_CONTINUE_SEARCH
    }
}
