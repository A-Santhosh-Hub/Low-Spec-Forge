//! LowSpecForge graphics proxy: one DLL, installed as `d3d11.dll` (DX11 games) or as
//! `dxgi.dll` (DX12 games, see `dxgi_exports.rs`).
//!
//! Dropped next to a game's .exe, Windows loads this instead of the System32 DLL. We
//! forward device creation to the real DLL and patch a few COM vtable slots:
//!
//! * `ID3D11Device::CreateSamplerState`  -> LOD bias / anisotropy / filter tweaks
//! * `ID3D11Device::CreateRasterizerState` -> optional MSAA-line flag removal
//! * `ID3D11Device::CreateTexture2D`     -> VRAM accounting (format-aware)
//! * `IDXGIFactory(2)::CreateSwapChain*`  -> install swap-chain hooks, upscaler
//! * `IDXGISwapChain::Present`           -> frame timing, limiter, vsync, upscale pass
//! * `IDXGISwapChain::GetBuffer/GetDesc/ResizeBuffers` -> render-scale upscaler plumbing
//!
//! Design rules: nothing on the render thread touches the disk, allocates per frame, or
//! takes a lock that another thread holds for longer than a memcpy.

#![allow(non_snake_case, clippy::too_many_arguments, clippy::missing_safety_doc)]

mod config;
mod dxgi_exports;
mod iohook;
mod limiter;
mod stats;
mod upscale;

use std::ffi::c_void;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{E_FAIL, HMODULE, HWND, MAX_PATH};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_FEATURE_LEVEL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_FILTER_ANISOTROPIC, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0, D3D11_RTV_DIMENSION_TEXTURE2D,
    D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_RTV, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, ID3D11Device,
    ID3D11Device_Vtbl,
};
use windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    DXGI_PRESENT_PARAMETERS, IDXGIDevice, IDXGIFactory, IDXGIFactory_Vtbl, IDXGIFactory2,
    IDXGIFactory2_Vtbl, IDXGISwapChain1, IDXGISwapChain1_Vtbl, IDXGISwapChain_Vtbl,
};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    GetModuleHandleExW, GetProcAddress, LoadLibraryW,
};
use windows::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, VirtualProtect};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F10};
use windows::core::{BOOL, GUID, HRESULT, Interface, PCSTR, PCWSTR};

pub use config::ProxyConfig;

// ---------------------------------------------------------------------------------------------
// Function pointer types
// ---------------------------------------------------------------------------------------------

type FnD3D11CreateDevice = unsafe extern "system" fn(
    *mut c_void,
    D3D_DRIVER_TYPE,
    HMODULE,
    D3D11_CREATE_DEVICE_FLAG,
    *const D3D_FEATURE_LEVEL,
    u32,
    u32,
    *mut *mut c_void,
    *mut D3D_FEATURE_LEVEL,
    *mut *mut c_void,
) -> HRESULT;

type FnD3D11CreateDeviceAndSwapChain = unsafe extern "system" fn(
    *mut c_void,
    D3D_DRIVER_TYPE,
    HMODULE,
    D3D11_CREATE_DEVICE_FLAG,
    *const D3D_FEATURE_LEVEL,
    u32,
    u32,
    *const DXGI_SWAP_CHAIN_DESC,
    *mut *mut c_void,
    *mut *mut c_void,
    *mut D3D_FEATURE_LEVEL,
    *mut *mut c_void,
) -> HRESULT;

type FnD3D11On12CreateDevice = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const D3D_FEATURE_LEVEL,
    u32,
    *const *mut c_void,
    u32,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
    *mut D3D_FEATURE_LEVEL,
) -> HRESULT;

type FnD3D11CoreCreateDevice = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    *const D3D_FEATURE_LEVEL,
    u32,
    *mut *mut c_void,
) -> HRESULT;

type FnCreateFromDxgi = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;

type FnCreateSamplerState =
    unsafe extern "system" fn(*mut c_void, *const D3D11_SAMPLER_DESC, *mut *mut c_void) -> HRESULT;
type FnCreateRasterizerState = unsafe extern "system" fn(
    *mut c_void,
    *const D3D11_RASTERIZER_DESC,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateRenderTargetView = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const D3D11_RENDER_TARGET_VIEW_DESC,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateShaderResourceView = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const D3D11_SHADER_RESOURCE_VIEW_DESC,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateTexture2D = unsafe extern "system" fn(
    *mut c_void,
    *const D3D11_TEXTURE2D_DESC,
    *const D3D11_SUBRESOURCE_DATA,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateSwapChain = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const DXGI_SWAP_CHAIN_DESC,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateSwapChainForHwnd = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    HWND,
    *const DXGI_SWAP_CHAIN_DESC1,
    *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;
pub(crate) type FnPresent = unsafe extern "system" fn(*mut c_void, u32, DXGI_PRESENT) -> HRESULT;
type FnPresent1 =
    unsafe extern "system" fn(*mut c_void, u32, DXGI_PRESENT, *const DXGI_PRESENT_PARAMETERS) -> HRESULT;
pub(crate) type FnGetBuffer =
    unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT;
pub(crate) type FnGetDesc =
    unsafe extern "system" fn(*mut c_void, *mut DXGI_SWAP_CHAIN_DESC) -> HRESULT;
pub(crate) type FnResizeBuffers =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32) -> HRESULT;

// ---------------------------------------------------------------------------------------------
// Globals
// ---------------------------------------------------------------------------------------------

#[used]
static PROXY_MARKER: &[u8] = b"LOWSPECFORGE_DX11_PROXY_V1\0";
#[used]
static PROXY_VERSION: &[u8] = b"LOWSPECFORGE_PROXY_V3_DXGI_IO\0";

static REAL_D3D11: OnceLock<usize> = OnceLock::new();
static CONFIG: Mutex<Option<Arc<ProxyConfig>>> = Mutex::new(None);
static GAME_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
static DATA_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
/// `lowspec_timeline.csv` rows waiting to be appended (one per 0.5 s).
static TIMELINE: Mutex<String> = Mutex::new(String::new());
static TIMELINE_STARTED: AtomicBool = AtomicBool::new(false);
static DEVICE_HOOK_ONCE: Once = Once::new();
static FACTORY_HOOK_ONCE: Once = Once::new();
static SWAPCHAIN_HOOK_ONCE: Once = Once::new();
static WRITER_ONCE: Once = Once::new();

static ORIG_CREATE_SAMPLER: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_RASTERIZER: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_TEXTURE2D: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_RTV: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_SRV: OnceLock<usize> = OnceLock::new();
static VIEW_LOGS: AtomicU64 = AtomicU64::new(0);
static ORIG_CREATE_SWAPCHAIN: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_SWAPCHAIN_HWND: OnceLock<usize> = OnceLock::new();
pub(crate) static ORIG_PRESENT: OnceLock<usize> = OnceLock::new();
static ORIG_PRESENT1: OnceLock<usize> = OnceLock::new();
static FIRST_PRESENT_ONCE: Once = Once::new();
static STARTUP_TO_FIRST_FRAME_MS: AtomicU64 = AtomicU64::new(0);
pub(crate) static ORIG_GET_BUFFER: OnceLock<usize> = OnceLock::new();
pub(crate) static ORIG_GET_DESC: OnceLock<usize> = OnceLock::new();
pub(crate) static ORIG_RESIZE_BUFFERS: OnceLock<usize> = OnceLock::new();

static DEVICE_CREATED: AtomicBool = AtomicBool::new(false);
pub(crate) static SWAPCHAIN_W: AtomicU64 = AtomicU64::new(0);
pub(crate) static SWAPCHAIN_H: AtomicU64 = AtomicU64::new(0);
pub(crate) static OUTPUT_W: AtomicU64 = AtomicU64::new(0);
pub(crate) static OUTPUT_H: AtomicU64 = AtomicU64::new(0);
static SAMPLERS_INTERCEPTED: AtomicU64 = AtomicU64::new(0);
static SAMPLERS_COMPRESSED: AtomicU64 = AtomicU64::new(0);
static RASTERIZERS_OPTIMIZED: AtomicU64 = AtomicU64::new(0);
static TEXTURES_CREATED: AtomicU64 = AtomicU64::new(0);
static TEXTURE_BYTES_EST: AtomicU64 = AtomicU64::new(0);

pub(crate) fn game_dir() -> Option<&'static PathBuf> {
    GAME_DIR
        .get_or_init(|| {
            let mut buf = vec![0u16; 32768];
            let len = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
            if len == 0 {
                return None;
            }
            PathBuf::from(String::from_utf16_lossy(&buf[..len]))
                .parent()
                .map(PathBuf::from)
        })
        .as_ref()
}

/// Where the ini, stats, logs and I/O profile live: the game folder, or the folder the
/// LowSpecForge launcher passes in `LOWSPECFORGE_DATA_DIR` when the game folder is read-only
/// (games installed by an admin installer; injection launch mode).
pub(crate) fn data_dir() -> Option<&'static PathBuf> {
    DATA_DIR
        .get_or_init(|| {
            if let Ok(d) = std::env::var("LOWSPECFORGE_DATA_DIR")
                && !d.trim().is_empty()
            {
                let p = PathBuf::from(d.trim());
                if fs::create_dir_all(&p).is_ok() {
                    return Some(p);
                }
            }
            game_dir().cloned()
        })
        .as_ref()
}

/// Base name of this DLL. As `d3d11.dll` / `dxgi.dll` the game's imports already reach us;
/// under any other name we were injected by the launcher and redirect the exe's imports.
fn own_module_name() -> String {
    let mut h = HMODULE::default();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(own_module_name as *const () as *const u16),
            &mut h,
        )
    };
    if ok.is_err() {
        return String::new();
    }
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(h), &mut buf) } as usize;
    let full = String::from_utf16_lossy(&buf[..len]);
    full.rsplit('\\').next().unwrap_or("").to_ascii_lowercase()
}

fn is_injected() -> bool {
    let name = own_module_name();
    !(name.is_empty() || name == "d3d11.dll" || name == "dxgi.dll")
}

/// Injected mode, from the init thread: hook the DXGI factory class (and the D3D11 device
/// class for DX11 games) through a throw-away instance. Vtables are shared by every object of
/// the class, so the game's own factory / device / swap chain are hooked too.
pub(crate) fn hook_graphics_classes(d3d11_game: bool) {
    dxgi_exports::hook_factory_class();
    if d3d11_game {
        let mut dev: *mut c_void = core::ptr::null_mut();
        let mut ctx: *mut c_void = core::ptr::null_mut();
        let hr = unsafe {
            D3D11CreateDevice(
                core::ptr::null_mut(),
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                core::ptr::null(),
                0,
                7, // D3D11_SDK_VERSION
                &mut dev,
                core::ptr::null_mut(),
                &mut ctx,
            )
        };
        if hr.is_ok() {
            unsafe {
                release_raw(ctx);
                release_raw(dev);
            }
        }
    }
    log_event("injected: graphics classes hooked");
}

/// Injected mode: point the exe's DXGI / D3D11 imports at our exports (protected exes may
/// rebuild their IAT later; `hook_graphics_classes` covers that case).
pub(crate) fn install_injected_redirects() {
    if !is_injected() {
        return;
    }
    let Ok(exe) = (unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()) }) else {
        return;
    };
    let targets: [(&[u8], usize); 5] = [
        (b"CreateDXGIFactory", dxgi_exports::CreateDXGIFactory as *const () as usize),
        (b"CreateDXGIFactory1", dxgi_exports::CreateDXGIFactory1 as *const () as usize),
        (b"CreateDXGIFactory2", dxgi_exports::CreateDXGIFactory2 as *const () as usize),
        (b"D3D11CreateDevice", D3D11CreateDevice as *const () as usize),
        (b"D3D11CreateDeviceAndSwapChain", D3D11CreateDeviceAndSwapChain as *const () as usize),
    ];
    for (func, hook) in targets {
        unsafe { iohook::patch_iat(exe, func, hook) };
    }
}

/// Current config. Hot-reloaded: the telemetry thread re-reads `lowspec_proxy.ini` when it
/// changes, so FPS cap / vsync / sharpness / sampler settings can be tuned while playing.
pub(crate) fn config() -> Arc<ProxyConfig> {
    let Ok(mut g) = CONFIG.lock() else {
        return Arc::new(ProxyConfig::default());
    };
    g.get_or_insert_with(|| Arc::new(config::load(data_dir().map(|p| p.as_path()))))
        .clone()
}

fn reload_config() {
    let fresh = Arc::new(config::load(data_dir().map(|p| p.as_path())));
    if let Ok(mut g) = CONFIG.lock() {
        *g = Some(fresh);
    }
}

fn ini_mtime() -> Option<std::time::SystemTime> {
    fs::metadata(data_dir()?.join("lowspec_proxy.ini")).ok()?.modified().ok()
}

fn real_d3d11() -> Option<HMODULE> {
    let addr = *REAL_D3D11.get_or_init(|| {
        let mut sys_dir = vec![0u16; MAX_PATH as usize];
        let len = unsafe { GetSystemDirectoryW(Some(&mut sys_dir)) } as usize;
        if len == 0 {
            return 0;
        }
        let mut full = String::from_utf16_lossy(&sys_dir[..len]);
        full.push_str("\\d3d11.dll\0");
        let wide: Vec<u16> = full.encode_utf16().collect();
        match unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) } {
            Ok(h) => h.0 as usize,
            Err(_) => 0,
        }
    });
    (addr != 0).then_some(HMODULE(addr as *mut c_void))
}

fn get_proc(name: &[u8]) -> Option<*const c_void> {
    let module = real_d3d11()?;
    let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }?;
    Some(proc as *const c_void)
}

/// Fetch an original function stored by `patch_vtable_slot`.
#[inline]
pub(crate) fn orig<T: Copy>(slot: &OnceLock<usize>) -> Option<T> {
    let addr = *slot.get()?;
    debug_assert_eq!(size_of::<T>(), size_of::<usize>());
    Some(unsafe { core::mem::transmute_copy::<usize, T>(&addr) })
}

/// Patch one vtable entry. Refuses to patch a slot that already points at our hook,
/// which would otherwise store the hook as "original" and recurse forever.
unsafe fn patch_vtable_slot<T: Copy>(slot_ptr: *mut T, hook_fn: T, storage: &OnceLock<usize>) {
    let current = unsafe { *(slot_ptr as *const usize) };
    let hook_addr = unsafe { core::mem::transmute_copy::<T, usize>(&hook_fn) };
    if current == hook_addr || current == 0 {
        return;
    }
    let mut old_protect = PAGE_PROTECTION_FLAGS(0);
    let ok = unsafe {
        VirtualProtect(
            slot_ptr.cast::<c_void>(),
            size_of::<T>(),
            PAGE_EXECUTE_READWRITE,
            &mut old_protect,
        )
    };
    if ok.is_err() {
        return;
    }
    if storage.set(current).is_ok() || storage.get() == Some(&current) {
        unsafe { *slot_ptr = hook_fn };
    }
    let mut dummy = PAGE_PROTECTION_FLAGS(0);
    let _ = unsafe { VirtualProtect(slot_ptr.cast::<c_void>(), size_of::<T>(), old_protect, &mut dummy) };
}

// ---------------------------------------------------------------------------------------------
// Texture size accounting
// ---------------------------------------------------------------------------------------------

/// Bits per pixel for a DXGI format (block-compressed formats use their average rate).
pub fn format_bits_per_pixel(format: u32) -> u64 {
    match format {
        1..=4 => 128,
        5..=8 => 96,
        9..=22 => 64,
        23..=47 | 67..=69 | 87..=93 => 32,
        48..=59 | 85 | 86 | 115 => 16,
        60..=65 => 8,
        66 => 1,
        70..=72 | 79..=81 => 4,          // BC1, BC4
        73..=78 | 82..=84 | 94..=99 => 8, // BC2, BC3, BC5, BC6H, BC7
        _ => 32,
    }
}

pub fn estimate_texture_bytes(desc: &D3D11_TEXTURE2D_DESC) -> u64 {
    let bpp = format_bits_per_pixel(desc.Format.0 as u32);
    let block_compressed = matches!(desc.Format.0, 70..=84 | 94..=99);
    let (w0, h0) = (desc.Width.max(1) as u64, desc.Height.max(1) as u64);
    let full_chain = 64 - w0.max(h0).leading_zeros() as u64; // floor(log2)+1
    let levels = if desc.MipLevels == 0 { full_chain } else { (desc.MipLevels as u64).min(full_chain) };
    let mut total = 0u64;
    for lvl in 0..levels {
        let (mut w, mut h) = ((w0 >> lvl).max(1), (h0 >> lvl).max(1));
        if block_compressed {
            w = w.div_ceil(4) * 4;
            h = h.div_ceil(4) * 4;
        }
        total = total.saturating_add(w * h * bpp / 8);
    }
    total
        .saturating_mul(desc.ArraySize.max(1) as u64)
        .saturating_mul(desc.SampleDesc.Count.max(1) as u64)
}

// ---------------------------------------------------------------------------------------------
// Device hooks
// ---------------------------------------------------------------------------------------------

unsafe extern "system" fn hooked_create_sampler_state(
    this: *mut c_void,
    psamplerdesc: *const D3D11_SAMPLER_DESC,
    ppsamplerstate: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateSamplerState>(&ORIG_CREATE_SAMPLER) else {
        return E_FAIL;
    };
    SAMPLERS_INTERCEPTED.fetch_add(1, Ordering::Relaxed);
    let cfg = config();
    if !cfg.enabled || psamplerdesc.is_null() {
        return unsafe { orig_fn(this, psamplerdesc, ppsamplerstate) };
    }

    let mut d = unsafe { *psamplerdesc };
    let filter = d.Filter.0;
    // 0x80.. = comparison (shadow-map PCF) samplers, 0x100.. = min/max reductions: never touch.
    let is_plain_color_sampler = filter <= 0x55;
    if is_plain_color_sampler {
        // A sampler with MaxLOD == 0 is a "no mips" sampler (post-process / G-buffer reads):
        // biasing it is pointless and point/linear changes there can break effects.
        let samples_mips = d.MaxLOD > 0.0;
        if samples_mips {
            d.MipLODBias = (d.MipLODBias + cfg.mip_lod_bias).clamp(-16.0, 15.99);
            if cfg.min_mip_lod > 0.0 && d.MinLOD < cfg.min_mip_lod {
                d.MinLOD = cfg.min_mip_lod.min(d.MaxLOD);
            }
        }
        if d.MaxAnisotropy > cfg.max_anisotropy {
            d.MaxAnisotropy = cfg.max_anisotropy;
        }
        if samples_mips {
            if cfg.fast_filter >= 2 {
                d.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
            } else if cfg.fast_filter == 1 && cfg.max_anisotropy <= 1 && d.Filter == D3D11_FILTER_ANISOTROPIC {
                d.Filter = if cfg.mip_lod_bias >= 1.5 {
                    D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT
                } else {
                    D3D11_FILTER_MIN_MAG_MIP_LINEAR
                };
            }
        }
        SAMPLERS_COMPRESSED.fetch_add(1, Ordering::Relaxed);
    }
    unsafe { orig_fn(this, &d, ppsamplerstate) }
}

unsafe extern "system" fn hooked_create_rasterizer_state(
    this: *mut c_void,
    prasterizerdesc: *const D3D11_RASTERIZER_DESC,
    pprasterizerstate: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateRasterizerState>(&ORIG_CREATE_RASTERIZER) else {
        return E_FAIL;
    };
    let cfg = config();
    if cfg.enabled && cfg.disable_msaa && !prasterizerdesc.is_null() {
        let mut d = unsafe { *prasterizerdesc };
        if d.MultisampleEnable.as_bool() || d.AntialiasedLineEnable.as_bool() {
            d.MultisampleEnable = BOOL(0);
            d.AntialiasedLineEnable = BOOL(0);
            RASTERIZERS_OPTIMIZED.fetch_add(1, Ordering::Relaxed);
        }
        return unsafe { orig_fn(this, &d, pprasterizerstate) };
    }
    unsafe { orig_fn(this, prasterizerdesc, pprasterizerstate) }
}

unsafe extern "system" fn hooked_create_texture2d(
    this: *mut c_void,
    pdesc: *const D3D11_TEXTURE2D_DESC,
    pinitialdata: *const D3D11_SUBRESOURCE_DATA,
    pptexture2d: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateTexture2D>(&ORIG_CREATE_TEXTURE2D) else {
        return E_FAIL;
    };
    let hr = unsafe { orig_fn(this, pdesc, pinitialdata, pptexture2d) };
    if hr.is_ok() && !pdesc.is_null() {
        TEXTURES_CREATED.fetch_add(1, Ordering::Relaxed);
        TEXTURE_BYTES_EST.fetch_add(estimate_texture_bytes(unsafe { &*pdesc }), Ordering::Relaxed);
    }
    hr
}

/// Views on our stand-in back buffer: a NULL desc must resolve to the swap chain's typed
/// format (the texture itself is TYPELESS, see `upscale::typeless_for`).
unsafe extern "system" fn hooked_create_rtv(
    this: *mut c_void,
    resource: *mut c_void,
    pdesc: *const D3D11_RENDER_TARGET_VIEW_DESC,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateRenderTargetView>(&ORIG_CREATE_RTV) else {
        return E_FAIL;
    };
    let Some(fmt) = upscale::view_format_for(resource) else {
        return unsafe { orig_fn(this, resource, pdesc, out) };
    };
    let filled = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: fmt,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let used = if pdesc.is_null() { &filled as *const _ } else { pdesc };
    let hr = unsafe { orig_fn(this, resource, used, out) };
    if VIEW_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
        log_event(&format!("CreateRenderTargetView on upscaler texture fmt={} hr=0x{:08x}", unsafe { (*used).Format.0 }, hr.0));
    }
    hr
}

unsafe extern "system" fn hooked_create_srv(
    this: *mut c_void,
    resource: *mut c_void,
    pdesc: *const D3D11_SHADER_RESOURCE_VIEW_DESC,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateShaderResourceView>(&ORIG_CREATE_SRV) else {
        return E_FAIL;
    };
    let Some(fmt) = upscale::view_format_for(resource) else {
        return unsafe { orig_fn(this, resource, pdesc, out) };
    };
    let filled = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: fmt,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
        },
    };
    let used = if pdesc.is_null() { &filled as *const _ } else { pdesc };
    let hr = unsafe { orig_fn(this, resource, used, out) };
    if VIEW_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
        log_event(&format!("CreateShaderResourceView on upscaler texture fmt={} hr=0x{:08x}", unsafe { (*used).Format.0 }, hr.0));
    }
    hr
}

// ---------------------------------------------------------------------------------------------
// Swap chain hooks
// ---------------------------------------------------------------------------------------------

/// Shared per-frame work for Present / Present1. Returns the sync interval to use.
#[inline]
unsafe fn on_frame(this: *mut c_void, sync: u32, flags: DXGI_PRESENT) -> u32 {
    let cfg = config();
    // DXGI_PRESENT_TEST (0x1) is a status query, not a frame.
    if flags.0 & 0x1 == 0 {
        FIRST_PRESENT_ONCE.call_once(|| {
            if let Some(start) = iohook::PROCESS_START.get() {
                STARTUP_TO_FIRST_FRAME_MS.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
        });
        unsafe { upscale::on_present(this) };
        limiter::wait(cfg.fps_cap);
        stats::on_present();
    }
    if cfg.unlock_vsync || cfg.fps_cap > 0.0 { 0 } else { sync }
}

unsafe extern "system" fn hooked_present(this: *mut c_void, sync: u32, flags: DXGI_PRESENT) -> HRESULT {
    let Some(orig_fn) = orig::<FnPresent>(&ORIG_PRESENT) else {
        return E_FAIL;
    };
    let sync = unsafe { on_frame(this, sync, flags) };
    unsafe { orig_fn(this, sync, flags) }
}

unsafe extern "system" fn hooked_present1(
    this: *mut c_void,
    sync: u32,
    flags: DXGI_PRESENT,
    params: *const DXGI_PRESENT_PARAMETERS,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnPresent1>(&ORIG_PRESENT1) else {
        return E_FAIL;
    };
    let sync = unsafe { on_frame(this, sync, flags) };
    unsafe { orig_fn(this, sync, flags, params) }
}

unsafe extern "system" fn hooked_create_swap_chain(
    this: *mut c_void,
    pdevice: *mut c_void,
    pdesc: *const DXGI_SWAP_CHAIN_DESC,
    ppswapchain: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateSwapChain>(&ORIG_CREATE_SWAPCHAIN) else {
        return E_FAIL;
    };
    if pdesc.is_null() {
        return unsafe { orig_fn(this, pdevice, pdesc, ppswapchain) };
    }
    let game_desc = unsafe { *pdesc };
    log_event(&format!(
        "CreateSwapChain {}x{} fmt={} windowed={} buffers={} swap_effect={} usage=0x{:x} flags=0x{:x}",
        game_desc.BufferDesc.Width,
        game_desc.BufferDesc.Height,
        game_desc.BufferDesc.Format.0,
        game_desc.Windowed.as_bool(),
        game_desc.BufferCount,
        game_desc.SwapEffect.0,
        game_desc.BufferUsage.0,
        game_desc.Flags
    ));
    // The upscaler is a D3D11 pass; for DX12 swap chains `pdevice` is a command queue.
    let is_d3d11 = unsafe { windows::core::IUnknown::from_raw_borrowed(&pdevice) }
        .is_some_and(|u| u.cast::<ID3D11Device>().is_ok());
    let plan = if is_d3d11 { upscale::plan_for(&game_desc) } else { None };
    if let Some(p) = &plan {
        log_event(&format!("  upscaler plan: game {}x{} -> output {}x{}", p.game_w, p.game_h, p.output_w, p.output_h));
    }
    let mut real_desc = game_desc;
    if let Some(p) = &plan {
        real_desc.BufferDesc.Width = p.output_w;
        real_desc.BufferDesc.Height = p.output_h;
    }
    let hr = unsafe { orig_fn(this, pdevice, &real_desc, ppswapchain) };
    log_event(&format!("  CreateSwapChain hr=0x{:08x}", hr.0));
    if hr.is_ok() && !ppswapchain.is_null() && !unsafe { *ppswapchain }.is_null() {
        let sc = unsafe { *ppswapchain };
        unsafe { install_swapchain_hooks(sc) };
        if let Some(p) = plan {
            unsafe { upscale::attach(sc, pdevice, p) };
        }
        record_swapchain_size(sc);
    } else if plan.is_some() {
        // Never let our resize break the game: retry exactly as the game asked.
        return unsafe { orig_fn(this, pdevice, pdesc, ppswapchain) };
    }
    hr
}

unsafe extern "system" fn hooked_create_swap_chain_for_hwnd(
    this: *mut c_void,
    pdevice: *mut c_void,
    hwnd: HWND,
    pdesc: *const DXGI_SWAP_CHAIN_DESC1,
    pfullscreendesc: *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    prestricttooutput: *mut c_void,
    ppswapchain: *mut *mut c_void,
) -> HRESULT {
    let Some(orig_fn) = orig::<FnCreateSwapChainForHwnd>(&ORIG_CREATE_SWAPCHAIN_HWND) else {
        return E_FAIL;
    };
    let hr = unsafe { orig_fn(this, pdevice, hwnd, pdesc, pfullscreendesc, prestricttooutput, ppswapchain) };
    if hr.is_ok() && !ppswapchain.is_null() && !unsafe { *ppswapchain }.is_null() {
        unsafe { install_swapchain_hooks(*ppswapchain) };
        record_swapchain_size(unsafe { *ppswapchain });
    }
    hr
}

unsafe extern "system" fn hooked_get_buffer(
    this: *mut c_void,
    buffer: u32,
    riid: *const GUID,
    surface: *mut *mut c_void,
) -> HRESULT {
    if let Some(hr) = unsafe { upscale::get_buffer(this, buffer, riid, surface) } {
        log_event(&format!("GetBuffer({buffer}, {:?}) -> upscaler texture hr=0x{:08x}", unsafe { riid.as_ref() }, hr.0));
        return hr;
    }
    match orig::<FnGetBuffer>(&ORIG_GET_BUFFER) {
        Some(f) => unsafe { f(this, buffer, riid, surface) },
        None => E_FAIL,
    }
}

unsafe extern "system" fn hooked_get_desc(this: *mut c_void, desc: *mut DXGI_SWAP_CHAIN_DESC) -> HRESULT {
    let Some(f) = orig::<FnGetDesc>(&ORIG_GET_DESC) else {
        return E_FAIL;
    };
    let hr = unsafe { f(this, desc) };
    if hr.is_ok() && !desc.is_null() {
        unsafe { upscale::patch_desc(this, &mut *desc) };
    }
    hr
}

unsafe extern "system" fn hooked_resize_buffers(
    this: *mut c_void,
    count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
) -> HRESULT {
    let Some(f) = orig::<FnResizeBuffers>(&ORIG_RESIZE_BUFFERS) else {
        return E_FAIL;
    };
    log_event(&format!("ResizeBuffers(count={count}, {width}x{height}, fmt={}, flags=0x{flags:x})", format.0));
    if let Some(hr) = unsafe { upscale::resize_buffers(this, f, count, width, height, format, flags) } {
        log_event(&format!("  upscaler resize hr=0x{:08x}", hr.0));
        record_swapchain_size(this);
        return hr;
    }
    let hr = unsafe { f(this, count, width, height, format, flags) };
    if hr.is_ok() {
        record_swapchain_size(this);
    }
    hr
}

fn record_swapchain_size(sc: *mut c_void) {
    let Some(get_desc) = orig::<FnGetDesc>(&ORIG_GET_DESC) else {
        return;
    };
    let mut d = DXGI_SWAP_CHAIN_DESC::default();
    if unsafe { get_desc(sc, &mut d) }.is_ok() {
        OUTPUT_W.store(d.BufferDesc.Width as u64, Ordering::Relaxed);
        OUTPUT_H.store(d.BufferDesc.Height as u64, Ordering::Relaxed);
        upscale::patch_desc_static(sc, &mut d);
        SWAPCHAIN_W.store(d.BufferDesc.Width as u64, Ordering::Relaxed);
        SWAPCHAIN_H.store(d.BufferDesc.Height as u64, Ordering::Relaxed);
    }
}

unsafe fn install_swapchain_hooks(sc_ptr: *mut c_void) {
    if sc_ptr.is_null() {
        return;
    }
    SWAPCHAIN_HOOK_ONCE.call_once(|| {
        let vtbl = unsafe { *(sc_ptr as *const *mut IDXGISwapChain_Vtbl) };
        if vtbl.is_null() {
            return;
        }
        unsafe {
            patch_vtable_slot(&raw mut (*vtbl).Present as *mut FnPresent, hooked_present, &ORIG_PRESENT);
            patch_vtable_slot(&raw mut (*vtbl).GetBuffer as *mut FnGetBuffer, hooked_get_buffer, &ORIG_GET_BUFFER);
            patch_vtable_slot(&raw mut (*vtbl).GetDesc as *mut FnGetDesc, hooked_get_desc, &ORIG_GET_DESC);
            patch_vtable_slot(
                &raw mut (*vtbl).ResizeBuffers as *mut FnResizeBuffers,
                hooked_resize_buffers,
                &ORIG_RESIZE_BUFFERS,
            );
        }
        let is_sc1 = unsafe { windows::core::IUnknown::from_raw_borrowed(&sc_ptr) }
            .is_some_and(|u| u.cast::<IDXGISwapChain1>().is_ok());
        if is_sc1 {
            let vtbl1 = vtbl as *mut IDXGISwapChain1_Vtbl;
            unsafe {
                patch_vtable_slot(&raw mut (*vtbl1).Present1 as *mut FnPresent1, hooked_present1, &ORIG_PRESENT1);
            }
        }
        log_event(&format!("swap-chain hooks installed (Present1: {is_sc1})"));
    });
    DEVICE_CREATED.store(true, Ordering::Relaxed);
    start_writer_thread();
}

unsafe fn install_factory_hooks(dev_ptr: *mut c_void) {
    let Some(dev) = (unsafe { ID3D11Device::from_raw_borrowed(&dev_ptr) }) else {
        return;
    };
    let factory = dev
        .cast::<IDXGIDevice>()
        .and_then(|d| unsafe { d.GetAdapter() })
        .and_then(|a| unsafe { a.GetParent::<IDXGIFactory>() });
    if let Ok(factory) = factory {
        unsafe { install_factory_vtable_hooks(factory.as_raw()) };
    }
}

/// Hook CreateSwapChain / CreateSwapChainForHwnd on a DXGI factory (any IDXGIFactory*).
pub(crate) unsafe fn install_factory_vtable_hooks(factory_ptr: *mut c_void) {
    FACTORY_HOOK_ONCE.call_once(|| {
        let Some(factory) = (unsafe { IDXGIFactory::from_raw_borrowed(&factory_ptr) }) else {
            return;
        };
        let vtbl = unsafe { *(factory.as_raw() as *const *mut IDXGIFactory_Vtbl) };
        if !vtbl.is_null() {
            unsafe {
                patch_vtable_slot(
                    &raw mut (*vtbl).CreateSwapChain as *mut FnCreateSwapChain,
                    hooked_create_swap_chain,
                    &ORIG_CREATE_SWAPCHAIN,
                );
            }
        }
        if let Ok(factory2) = factory.cast::<IDXGIFactory2>() {
            let vtbl2 = unsafe { *(factory2.as_raw() as *const *mut IDXGIFactory2_Vtbl) };
            if !vtbl2.is_null() {
                unsafe {
                    patch_vtable_slot(
                        &raw mut (*vtbl2).CreateSwapChainForHwnd as *mut FnCreateSwapChainForHwnd,
                        hooked_create_swap_chain_for_hwnd,
                        &ORIG_CREATE_SWAPCHAIN_HWND,
                    );
                }
            }
        }
    });
}

unsafe fn install_device_hooks(pp_device: *mut *mut c_void) {
    if pp_device.is_null() {
        return;
    }
    let dev_ptr = unsafe { *pp_device };
    if dev_ptr.is_null() {
        return;
    }
    DEVICE_CREATED.store(true, Ordering::Relaxed);
    start_writer_thread();

    DEVICE_HOOK_ONCE.call_once(|| {
        let vtbl = unsafe { *(dev_ptr as *const *mut ID3D11Device_Vtbl) };
        if !vtbl.is_null() {
            unsafe {
                patch_vtable_slot(
                    &raw mut (*vtbl).CreateSamplerState as *mut FnCreateSamplerState,
                    hooked_create_sampler_state,
                    &ORIG_CREATE_SAMPLER,
                );
                patch_vtable_slot(
                    &raw mut (*vtbl).CreateRasterizerState as *mut FnCreateRasterizerState,
                    hooked_create_rasterizer_state,
                    &ORIG_CREATE_RASTERIZER,
                );
                patch_vtable_slot(
                    &raw mut (*vtbl).CreateTexture2D as *mut FnCreateTexture2D,
                    hooked_create_texture2d,
                    &ORIG_CREATE_TEXTURE2D,
                );
                patch_vtable_slot(
                    &raw mut (*vtbl).CreateRenderTargetView as *mut FnCreateRenderTargetView,
                    hooked_create_rtv,
                    &ORIG_CREATE_RTV,
                );
                patch_vtable_slot(
                    &raw mut (*vtbl).CreateShaderResourceView as *mut FnCreateShaderResourceView,
                    hooked_create_srv,
                    &ORIG_CREATE_SRV,
                );
            }
        }
    });
    unsafe { install_factory_hooks(dev_ptr) };
}

// ---------------------------------------------------------------------------------------------
// Background telemetry / benchmark writer
// ---------------------------------------------------------------------------------------------

/// Append a line to `lowspec_proxy.log`. Only for rare events (creation, resize, errors),
/// never per frame.
pub(crate) fn log_event(msg: &str) {
    let Some(dir) = data_dir() else {
        return;
    };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join("lowspec_proxy.log")) {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = writeln!(f, "[{t}] {msg}");
    }
}

pub(crate) fn write_atomic(name: &str, payload: &str) {
    let Some(dir) = data_dir() else {
        return;
    };
    let final_path = dir.join(name);
    let tmp_path = dir.join(format!("{name}.tmp"));
    if fs::write(&tmp_path, payload).is_ok() && fs::rename(&tmp_path, &final_path).is_err() {
        let _ = fs::write(&final_path, payload);
    }
}

fn summary_json(s: &stats::Summary) -> String {
    format!(
        "{{\"frames\": {}, \"seconds\": {:.2}, \"avg_fps\": {:.1}, \"avg_frame_ms\": {:.2}, \"low1_fps\": {:.1}, \"low01_fps\": {:.1}, \"p99_frame_ms\": {:.2}, \"max_frame_ms\": {:.2}, \"stutters\": {}}}",
        s.frames, s.seconds, s.avg_fps, s.avg_ms, s.low1_fps, s.low01_fps, s.p99_ms, s.max_ms, s.stutters
    )
}

fn write_live_stats(last: &stats::Summary) {
    let cfg = config();
    let hitches = stats::session_hitches();
    let payload = format!(
        "{{\n  \"proxy_version\": 2,\n  \"proxy_active\": {},\n  \"enabled\": {},\n  \"render_res\": \"{}x{}\",\n  \"output_res\": \"{}x{}\",\n  \"upscaler_active\": {},\n  \"fps_cap\": {:.0},\n  \"unlock_vsync\": {},\n  \"mip_lod_bias\": {:.2},\n  \"max_anisotropy\": {},\n  \"samplers_intercepted\": {},\n  \"samplers_compressed\": {},\n  \"rasterizers_optimized\": {},\n  \"textures_created\": {},\n  \"estimated_texture_vram_mb\": {:.1},\n  \"total_frames\": {},\n  \"bench_running\": {},\n  \"fps\": {:.1},\n  \"frame_ms\": {:.2},\n  \"low1_fps\": {:.1},\n  \"stutters\": {},\n  \"startup_to_first_frame_s\": {:.1},\n  \"session_hitches_100ms\": {},\n  \"session_hitch_seconds\": {:.2},\n  \"session_worst_frame_ms\": {:.1},\n  {}\n}}\n",
        DEVICE_CREATED.load(Ordering::Relaxed),
        cfg.enabled,
        SWAPCHAIN_W.load(Ordering::Relaxed),
        SWAPCHAIN_H.load(Ordering::Relaxed),
        OUTPUT_W.load(Ordering::Relaxed),
        OUTPUT_H.load(Ordering::Relaxed),
        upscale::is_active(),
        cfg.fps_cap,
        cfg.unlock_vsync,
        cfg.mip_lod_bias,
        cfg.max_anisotropy,
        SAMPLERS_INTERCEPTED.load(Ordering::Relaxed),
        SAMPLERS_COMPRESSED.load(Ordering::Relaxed),
        RASTERIZERS_OPTIMIZED.load(Ordering::Relaxed),
        TEXTURES_CREATED.load(Ordering::Relaxed),
        TEXTURE_BYTES_EST.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
        stats::total_frames(),
        stats::bench_running(),
        last.avg_fps,
        last.avg_ms,
        last.low1_fps,
        last.stutters,
        STARTUP_TO_FIRST_FRAME_MS.load(Ordering::Relaxed) as f64 / 1000.0,
        hitches.0,
        hitches.1,
        hitches.2,
        iohook::status_json(),
    );
    write_atomic("lowspec_proxy_stats.json", &payload);
}

fn write_bench_result(frames: &[f32]) {
    let Some(s) = stats::summarize(frames) else {
        return;
    };
    let cfg = config();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = format!(
        "{{\n  \"label\": \"{}\",\n  \"unix_time\": {},\n  \"render_res\": \"{}x{}\",\n  \"output_res\": \"{}x{}\",\n  \"upscaler_active\": {},\n  \"fps_cap\": {:.0},\n  \"result\": {}\n}}\n",
        cfg.bench_label,
        ts,
        SWAPCHAIN_W.load(Ordering::Relaxed),
        SWAPCHAIN_H.load(Ordering::Relaxed),
        OUTPUT_W.load(Ordering::Relaxed),
        OUTPUT_H.load(Ordering::Relaxed),
        upscale::is_active(),
        cfg.fps_cap,
        summary_json(&s)
    );
    write_atomic("lowspec_bench_result.json", &payload);

    if let Some(dir) = data_dir() {
        let csv = dir.join("lowspec_bench_history.csv");
        let new_file = !csv.exists();
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(csv) {
            if new_file {
                let _ = writeln!(f, "unix_time,label,render_res,output_res,upscaler,fps_cap,frames,seconds,avg_fps,low1_fps,low01_fps,p99_ms,max_ms,stutters");
            }
            let _ = writeln!(
                f,
                "{ts},{},{}x{},{}x{},{},{:.0},{},{:.2},{:.1},{:.1},{:.1},{:.2},{:.2},{}",
                cfg.bench_label,
                SWAPCHAIN_W.load(Ordering::Relaxed),
                SWAPCHAIN_H.load(Ordering::Relaxed),
                OUTPUT_W.load(Ordering::Relaxed),
                OUTPUT_H.load(Ordering::Relaxed),
                upscale::is_active() as u8,
                cfg.fps_cap,
                s.frames,
                s.seconds,
                s.avg_fps,
                s.low1_fps,
                s.low01_fps,
                s.p99_ms,
                s.max_ms,
                s.stutters
            );
        }
    }
    // Keep the raw frame times too, for plotting frame-time graphs.
    let mut raw = String::with_capacity(frames.len() * 7);
    for ft in frames {
        raw.push_str(&format!("{ft:.3}\n"));
    }
    write_atomic("lowspec_bench_frametimes.txt", &raw);
}

/// Append buffered timeline rows (t_seconds, frames, fps, worst_frame_ms) to
/// `lowspec_timeline.csv`; the file is restarted at the first flush of each session.
fn flush_timeline() {
    let Some(dir) = data_dir() else {
        return;
    };
    let rows = TIMELINE.lock().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    let first = !TIMELINE_STARTED.swap(true, Ordering::Relaxed);
    let mut opts = fs::OpenOptions::new();
    if first {
        opts.write(true).create(true).truncate(true);
    } else {
        opts.append(true).create(true);
    }
    if let Ok(mut f) = opts.open(dir.join("lowspec_timeline.csv")) {
        if first {
            let _ = writeln!(f, "t_s,frames,fps,worst_ms");
        }
        let _ = f.write_all(rows.as_bytes());
    }
}

pub(crate) fn start_writer_thread() {
    WRITER_ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("lowspec-telemetry".into())
            .spawn(|| {
                let trigger = data_dir().map(|d| d.join("lowspec_bench.start"));
                let mut auto_bench_pending = config().bench_delay > 0.0;
                let mut mtime = ini_mtime();
                let mut f10_was_down = false;
                let mut last = stats::Summary::default();
                let mut tick: u64 = 0;
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                    tick += 1;
                    if tick.is_multiple_of(20) {
                        let now_mtime = ini_mtime();
                        if now_mtime != mtime {
                            mtime = now_mtime;
                            reload_config();
                        }
                    }
                    let cfg = config();
                    let bench_len = Duration::from_secs_f32(cfg.bench_duration);

                    // F10 = start a benchmark from inside the game.
                    let f10_down = unsafe { GetAsyncKeyState(VK_F10.0 as i32) } as u16 & 0x8000 != 0;
                    if f10_down && !f10_was_down {
                        stats::start_bench(bench_len);
                    }
                    f10_was_down = f10_down;

                    if let Some(t) = &trigger
                        && t.exists()
                    {
                        let _ = fs::remove_file(t);
                        stats::start_bench(bench_len);
                    }
                    if auto_bench_pending
                        && stats::seconds_since_first_frame().is_some_and(|s| s >= cfg.bench_delay)
                    {
                        auto_bench_pending = false;
                        stats::start_bench(bench_len);
                    }
                    if let Some(frames) = stats::take_finished_bench() {
                        write_bench_result(&frames);
                    }
                    if tick.is_multiple_of(100) {
                        iohook::flush_if_dirty();
                        flush_timeline();
                    }
                    if tick.is_multiple_of(10) {
                        let window = stats::take_window();
                        let t = iohook::PROCESS_START.get().map_or(0.0, |s| s.elapsed().as_secs_f64());
                        let (n, max) = (window.len(), window.iter().copied().fold(0.0f32, f32::max));
                        if let Some(s) = stats::summarize(&window) {
                            last = s;
                        }
                        if let Ok(mut tl) = TIMELINE.lock() {
                            let _ = std::fmt::Write::write_fmt(&mut *tl, format_args!("{t:.1},{n},{:.1},{max:.1}\n", n as f64 * 2.0));
                        }
                        write_live_stats(&last);
                    }
                }
            });
    });
}

// ---------------------------------------------------------------------------------------------
// Exports
// ---------------------------------------------------------------------------------------------

/// PROCESS_ATTACH: note the start time and patch the exe's IAT for the HDD features (only if
/// enabled in the ini). No LoadLibrary, no threads: safe under the loader lock.
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(_module: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        install_injected_redirects();
        iohook::install_exe_hooks();
        iohook::spawn_early_init(is_injected());
    }
    BOOL(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D11CreateDevice(
    padapter: *mut c_void,
    drivertype: D3D_DRIVER_TYPE,
    software: HMODULE,
    flags: D3D11_CREATE_DEVICE_FLAG,
    pfeaturelevels: *const D3D_FEATURE_LEVEL,
    featurelevels: u32,
    sdkversion: u32,
    ppdevice: *mut *mut c_void,
    pfeaturelevel: *mut D3D_FEATURE_LEVEL,
    ppimmediatecontext: *mut *mut c_void,
) -> HRESULT {
    iohook::install_exe_hooks();
    let Some(p) = get_proc(b"D3D11CreateDevice\0") else {
        return E_FAIL;
    };
    let func: FnD3D11CreateDevice = unsafe { core::mem::transmute(p) };
    let hr = unsafe {
        func(padapter, drivertype, software, flags, pfeaturelevels, featurelevels, sdkversion, ppdevice, pfeaturelevel, ppimmediatecontext)
    };
    if hr.is_ok() {
        unsafe { install_device_hooks(ppdevice) };
    }
    hr
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D11CreateDeviceAndSwapChain(
    padapter: *mut c_void,
    drivertype: D3D_DRIVER_TYPE,
    software: HMODULE,
    flags: D3D11_CREATE_DEVICE_FLAG,
    pfeaturelevels: *const D3D_FEATURE_LEVEL,
    featurelevels: u32,
    sdkversion: u32,
    pswapchaindesc: *const DXGI_SWAP_CHAIN_DESC,
    ppswapchain: *mut *mut c_void,
    ppdevice: *mut *mut c_void,
    pfeaturelevel: *mut D3D_FEATURE_LEVEL,
    ppimmediatecontext: *mut *mut c_void,
) -> HRESULT {
    // Route through D3D11CreateDevice + our hooked factory so the upscaler sees the swap chain
    // creation exactly as it does for games that create the swap chain themselves.
    if !pswapchaindesc.is_null() && !ppswapchain.is_null() {
        let mut dev: *mut c_void = core::ptr::null_mut();
        let mut ctx: *mut c_void = core::ptr::null_mut();
        let hr = unsafe {
            D3D11CreateDevice(padapter, drivertype, software, flags, pfeaturelevels, featurelevels, sdkversion, &mut dev, pfeaturelevel, &mut ctx)
        };
        if hr.is_err() {
            return hr;
        }
        let sc_hr = unsafe { create_swapchain_for_device(dev, pswapchaindesc, ppswapchain) };
        if sc_hr.is_err() {
            unsafe {
                release_raw(dev);
                release_raw(ctx);
            }
            return sc_hr;
        }
        unsafe {
            if ppdevice.is_null() { release_raw(dev) } else { *ppdevice = dev }
            if ppimmediatecontext.is_null() { release_raw(ctx) } else { *ppimmediatecontext = ctx }
        }
        return hr;
    }

    let Some(p) = get_proc(b"D3D11CreateDeviceAndSwapChain\0") else {
        return E_FAIL;
    };
    let func: FnD3D11CreateDeviceAndSwapChain = unsafe { core::mem::transmute(p) };
    let hr = unsafe {
        func(padapter, drivertype, software, flags, pfeaturelevels, featurelevels, sdkversion, pswapchaindesc, ppswapchain, ppdevice, pfeaturelevel, ppimmediatecontext)
    };
    if hr.is_ok() {
        unsafe { install_device_hooks(ppdevice) };
    }
    hr
}

unsafe fn release_raw(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { windows::core::IUnknown::from_raw(p) });
    }
}

unsafe fn create_swapchain_for_device(
    dev: *mut c_void,
    desc: *const DXGI_SWAP_CHAIN_DESC,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(device) = (unsafe { ID3D11Device::from_raw_borrowed(&dev) }) else {
        return E_FAIL;
    };
    let factory = device
        .cast::<IDXGIDevice>()
        .and_then(|d| unsafe { d.GetAdapter() })
        .and_then(|a| unsafe { a.GetParent::<IDXGIFactory>() });
    let Ok(factory) = factory else {
        return E_FAIL;
    };
    // Calls through the (hooked) vtable, so the upscaler and swap-chain hooks apply.
    let vtbl = unsafe { *(factory.as_raw() as *const *const IDXGIFactory_Vtbl) };
    unsafe { ((*vtbl).CreateSwapChain)(factory.as_raw(), dev, desc, out) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D11CoreCreateDevice(
    p_factory: *mut c_void,
    p_adapter: *mut c_void,
    flags: u32,
    p_feature_levels: *const D3D_FEATURE_LEVEL,
    feature_levels: u32,
    pp_device: *mut *mut c_void,
) -> HRESULT {
    let Some(p) = get_proc(b"D3D11CoreCreateDevice\0") else {
        return E_FAIL;
    };
    let func: FnD3D11CoreCreateDevice = unsafe { core::mem::transmute(p) };
    let hr = unsafe { func(p_factory, p_adapter, flags, p_feature_levels, feature_levels, pp_device) };
    if hr.is_ok() {
        unsafe { install_device_hooks(pp_device) };
    }
    hr
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D11On12CreateDevice(
    p_device: *mut c_void,
    flags: u32,
    p_feature_levels: *const D3D_FEATURE_LEVEL,
    feature_levels: u32,
    pp_command_queues: *const *mut c_void,
    num_queues: u32,
    node_mask: u32,
    pp_device: *mut *mut c_void,
    pp_context: *mut *mut c_void,
    p_chosen: *mut D3D_FEATURE_LEVEL,
) -> HRESULT {
    let Some(p) = get_proc(b"D3D11On12CreateDevice\0") else {
        return E_FAIL;
    };
    let func: FnD3D11On12CreateDevice = unsafe { core::mem::transmute(p) };
    unsafe { func(p_device, flags, p_feature_levels, feature_levels, pp_command_queues, num_queues, node_mask, pp_device, pp_context, p_chosen) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDirect3D11DeviceFromDXGIDevice(
    dxgi_device: *mut c_void,
    graphics_device: *mut *mut c_void,
) -> HRESULT {
    let Some(p) = get_proc(b"CreateDirect3D11DeviceFromDXGIDevice\0") else {
        return E_FAIL;
    };
    let func: FnCreateFromDxgi = unsafe { core::mem::transmute(p) };
    unsafe { func(dxgi_device, graphics_device) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

    fn tex(w: u32, h: u32, mips: u32, fmt: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: mips,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    #[test]
    fn rgba8_no_mips() {
        assert_eq!(estimate_texture_bytes(&tex(1920, 1080, 1, DXGI_FORMAT_R8G8B8A8_UNORM)), 1920 * 1080 * 4);
    }

    #[test]
    fn bc1_is_8x_smaller_than_rgba8() {
        let rgba = estimate_texture_bytes(&tex(2048, 2048, 0, DXGI_FORMAT_R8G8B8A8_UNORM));
        let bc1 = estimate_texture_bytes(&tex(2048, 2048, 0, DXGI_FORMAT_BC1_UNORM));
        // full chain ~ 4/3 of top level
        assert!(rgba > 2048 * 2048 * 4 && rgba < 2048 * 2048 * 4 * 4 / 3 + 64);
        let ratio = rgba as f64 / bc1 as f64;
        assert!((7.9..8.1).contains(&ratio), "ratio {ratio}");
    }
}
