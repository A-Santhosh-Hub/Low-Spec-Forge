#![allow(non_snake_case, clippy::too_many_arguments)]

use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Once, OnceLock};

use windows::Win32::Foundation::{E_FAIL, HMODULE, MAX_PATH};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_FEATURE_LEVEL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, ID3D11Device_Vtbl,
};
use windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_DESC;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, VirtualProtect};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{BOOL, HRESULT, PCSTR, PCWSTR};

type FnD3D11CreateDevice = unsafe extern "system" fn(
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
) -> HRESULT;

type FnD3D11CreateDeviceAndSwapChain = unsafe extern "system" fn(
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
) -> HRESULT;

type FnCreateSamplerState = unsafe extern "system" fn(
    this: *mut c_void,
    psamplerdesc: *const D3D11_SAMPLER_DESC,
    ppsamplerstate: *mut *mut c_void,
) -> HRESULT;

type FnCreateRasterizerState = unsafe extern "system" fn(
    this: *mut c_void,
    prasterizerdesc: *const D3D11_RASTERIZER_DESC,
    pprasterizerstate: *mut *mut c_void,
) -> HRESULT;

type FnCreateTexture2D = unsafe extern "system" fn(
    this: *mut c_void,
    pdesc: *const D3D11_TEXTURE2D_DESC,
    pinitialdata: *const D3D11_SUBRESOURCE_DATA,
    pptexture2d: *mut *mut c_void,
) -> HRESULT;

type FnCreateFromDxgi = unsafe extern "system" fn(
    dxgi_device: *mut c_void,
    graphics_device: *mut *mut c_void,
) -> HRESULT;

type FnD3D11CoreCreateDevice = unsafe extern "system" fn(
    p_factory: *mut c_void,
    p_adapter: *mut c_void,
    flags: u32,
    p_feature_levels: *const D3D_FEATURE_LEVEL,
    feature_levels: u32,
    pp_device: *mut *mut c_void,
) -> HRESULT;

#[derive(Debug, Clone, Copy)]
struct ProxyConfig {
    enabled: bool,
    mip_lod_bias: f32,
    max_anisotropy: u32,
    disable_msaa: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mip_lod_bias: 2.0,
            max_anisotropy: 1,
            disable_msaa: true,
        }
    }
}

static REAL_D3D11: OnceLock<usize> = OnceLock::new();
static CONFIG: OnceLock<ProxyConfig> = OnceLock::new();
static HOOK_ONCE: Once = Once::new();
static ORIG_CREATE_SAMPLER: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_RASTERIZER: OnceLock<usize> = OnceLock::new();
static ORIG_CREATE_TEXTURE2D: OnceLock<usize> = OnceLock::new();

static DEVICE_CREATED: AtomicBool = AtomicBool::new(false);
static SAMPLERS_INTERCEPTED: AtomicU64 = AtomicU64::new(0);
static SAMPLERS_COMPRESSED: AtomicU64 = AtomicU64::new(0);
static RASTERIZERS_OPTIMIZED: AtomicU64 = AtomicU64::new(0);
static TEXTURES_CREATED: AtomicU64 = AtomicU64::new(0);
static TEXTURE_BYTES_EST: AtomicU64 = AtomicU64::new(0);

fn exe_dir() -> Option<PathBuf> {
    let mut buf = vec![0u16; MAX_PATH as usize];
    let len = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    if len == 0 {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    path.parent().map(PathBuf::from)
}

fn load_config() -> ProxyConfig {
    let mut cfg = ProxyConfig::default();
    let Some(dir) = exe_dir() else {
        return cfg;
    };
    let ini_path = dir.join("lowspec_proxy.ini");
    let Ok(contents) = fs::read_to_string(ini_path) else {
        return cfg;
    };

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let val = v.trim();
            match k.trim() {
                "enabled" => cfg.enabled = val == "1" || val.eq_ignore_ascii_case("true"),
                "mip_lod_bias" => {
                    if let Ok(parsed) = val.parse::<f32>() {
                        cfg.mip_lod_bias = parsed.clamp(-4.0, 8.0);
                    }
                }
                "max_anisotropy" => {
                    if let Ok(parsed) = val.parse::<u32>() {
                        cfg.max_anisotropy = parsed.clamp(1, 16);
                    }
                }
                "disable_msaa" => cfg.disable_msaa = val == "1" || val.eq_ignore_ascii_case("true"),
                _ => {}
            }
        }
    }
    cfg
}

fn config() -> ProxyConfig {
    *CONFIG.get_or_init(load_config)
}

fn write_stats() {
    let Some(dir) = exe_dir() else {
        return;
    };
    let cfg = config();
    let tex_mb = TEXTURE_BYTES_EST.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let payload = format!(
        "{{\n  \"proxy_active\": {},\n  \"enabled\": {},\n  \"mip_lod_bias\": {:.2},\n  \"max_anisotropy\": {},\n  \"disable_msaa\": {},\n  \"samplers_intercepted\": {},\n  \"samplers_compressed\": {},\n  \"rasterizers_optimized\": {},\n  \"textures_created\": {},\n  \"estimated_texture_vram_mb\": {:.2}\n}}\n",
        DEVICE_CREATED.load(Ordering::Relaxed),
        cfg.enabled,
        cfg.mip_lod_bias,
        cfg.max_anisotropy,
        cfg.disable_msaa,
        SAMPLERS_INTERCEPTED.load(Ordering::Relaxed),
        SAMPLERS_COMPRESSED.load(Ordering::Relaxed),
        RASTERIZERS_OPTIMIZED.load(Ordering::Relaxed),
        TEXTURES_CREATED.load(Ordering::Relaxed),
        tex_mb,
    );
    let _ = fs::write(dir.join("lowspec_proxy_stats.json"), payload);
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
    if addr == 0 {
        None
    } else {
        Some(HMODULE(addr as *mut c_void))
    }
}

fn get_proc(name: &[u8]) -> Option<*const c_void> {
    let module = real_d3d11()?;
    let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }?;
    Some(proc as *const c_void)
}

unsafe extern "system" fn hooked_create_sampler_state(
    this: *mut c_void,
    psamplerdesc: *const D3D11_SAMPLER_DESC,
    ppsamplerstate: *mut *mut c_void,
) -> HRESULT {
    let Some(&orig_addr) = ORIG_CREATE_SAMPLER.get() else {
        return E_FAIL;
    };
    let orig: FnCreateSamplerState = unsafe { core::mem::transmute(orig_addr) };

    SAMPLERS_INTERCEPTED.fetch_add(1, Ordering::Relaxed);
    let cfg = config();

    if cfg.enabled && !psamplerdesc.is_null() {
        let mut modified = unsafe { *psamplerdesc };
        modified.MipLODBias = (modified.MipLODBias + cfg.mip_lod_bias).clamp(-16.0, 15.99);
        if modified.MaxAnisotropy > cfg.max_anisotropy {
            modified.MaxAnisotropy = cfg.max_anisotropy;
        }
        SAMPLERS_COMPRESSED.fetch_add(1, Ordering::Relaxed);
        write_stats();
        return unsafe { orig(this, &modified, ppsamplerstate) };
    }

    write_stats();
    unsafe { orig(this, psamplerdesc, ppsamplerstate) }
}

unsafe extern "system" fn hooked_create_rasterizer_state(
    this: *mut c_void,
    prasterizerdesc: *const D3D11_RASTERIZER_DESC,
    pprasterizerstate: *mut *mut c_void,
) -> HRESULT {
    let Some(&orig_addr) = ORIG_CREATE_RASTERIZER.get() else {
        return E_FAIL;
    };
    let orig: FnCreateRasterizerState = unsafe { core::mem::transmute(orig_addr) };

    let cfg = config();
    if cfg.enabled && cfg.disable_msaa && !prasterizerdesc.is_null() {
        let mut modified = unsafe { *prasterizerdesc };
        if modified.MultisampleEnable.as_bool() || modified.AntialiasedLineEnable.as_bool() {
            modified.MultisampleEnable = BOOL(0);
            modified.AntialiasedLineEnable = BOOL(0);
            RASTERIZERS_OPTIMIZED.fetch_add(1, Ordering::Relaxed);
            write_stats();
        }
        return unsafe { orig(this, &modified, pprasterizerstate) };
    }

    unsafe { orig(this, prasterizerdesc, pprasterizerstate) }
}

unsafe extern "system" fn hooked_create_texture2d(
    this: *mut c_void,
    pdesc: *const D3D11_TEXTURE2D_DESC,
    pinitialdata: *const D3D11_SUBRESOURCE_DATA,
    pptexture2d: *mut *mut c_void,
) -> HRESULT {
    let Some(&orig_addr) = ORIG_CREATE_TEXTURE2D.get() else {
        return E_FAIL;
    };
    let orig: FnCreateTexture2D = unsafe { core::mem::transmute(orig_addr) };
    let hr = unsafe { orig(this, pdesc, pinitialdata, pptexture2d) };
    if hr.is_ok() && !pdesc.is_null() {
        let desc = unsafe { *pdesc };
        let w = desc.Width as u64;
        let h = desc.Height as u64;
        let slices = desc.ArraySize.max(1) as u64;
        let samples = desc.SampleDesc.Count.max(1) as u64;
        // Approximate 4 bytes/pixel (or ~1.3x for mipmapped textures) for telemetry
        let base_bytes = w.saturating_mul(h).saturating_mul(4).saturating_mul(slices).saturating_mul(samples);
        let mip_adjusted = if desc.MipLevels != 1 {
            base_bytes.saturating_mul(4) / 3
        } else {
            base_bytes
        };
        TEXTURES_CREATED.fetch_add(1, Ordering::Relaxed);
        TEXTURE_BYTES_EST.fetch_add(mip_adjusted, Ordering::Relaxed);
        write_stats();
    }
    hr
}

unsafe fn patch_vtable_slot<T: Copy>(slot_ptr: *mut T, hook_fn: T, storage: &OnceLock<usize>) {
    let mut old_protect = PAGE_PROTECTION_FLAGS(0);
    let ok = unsafe {
        VirtualProtect(
            slot_ptr.cast::<c_void>(),
            core::mem::size_of::<T>(),
            PAGE_EXECUTE_READWRITE,
            &mut old_protect,
        )
    };
    if ok.is_ok() {
        let orig_ptr = unsafe { *(&slot_ptr.read() as *const T as *const usize) };
        let _ = storage.set(orig_ptr);
        unsafe {
            *slot_ptr = hook_fn;
        }
        let mut dummy = PAGE_PROTECTION_FLAGS(0);
        let _ = unsafe {
            VirtualProtect(
                slot_ptr.cast::<c_void>(),
                core::mem::size_of::<T>(),
                old_protect,
                &mut dummy,
            )
        };
    }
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
    write_stats();

    HOOK_ONCE.call_once(|| {
        let vtbl_ptr = unsafe { *(dev_ptr as *const *mut ID3D11Device_Vtbl) };
        if vtbl_ptr.is_null() {
            return;
        }
        unsafe {
            patch_vtable_slot(
                &mut (*vtbl_ptr).CreateSamplerState as *mut FnCreateSamplerState,
                hooked_create_sampler_state,
                &ORIG_CREATE_SAMPLER,
            );
            patch_vtable_slot(
                &mut (*vtbl_ptr).CreateRasterizerState as *mut FnCreateRasterizerState,
                hooked_create_rasterizer_state,
                &ORIG_CREATE_RASTERIZER,
            );
            patch_vtable_slot(
                &mut (*vtbl_ptr).CreateTexture2D as *mut FnCreateTexture2D,
                hooked_create_texture2d,
                &ORIG_CREATE_TEXTURE2D,
            );
        }
    });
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
    let Some(proc_ptr) = get_proc(b"D3D11CreateDevice\0") else {
        return E_FAIL;
    };
    let func: FnD3D11CreateDevice = unsafe { core::mem::transmute(proc_ptr) };
    let hr = unsafe {
        func(
            padapter,
            drivertype,
            software,
            flags,
            pfeaturelevels,
            featurelevels,
            sdkversion,
            ppdevice,
            pfeaturelevel,
            ppimmediatecontext,
        )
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
    let Some(proc_ptr) = get_proc(b"D3D11CreateDeviceAndSwapChain\0") else {
        return E_FAIL;
    };
    let func: FnD3D11CreateDeviceAndSwapChain = unsafe { core::mem::transmute(proc_ptr) };
    let hr = unsafe {
        func(
            padapter,
            drivertype,
            software,
            flags,
            pfeaturelevels,
            featurelevels,
            sdkversion,
            pswapchaindesc,
            ppswapchain,
            ppdevice,
            pfeaturelevel,
            ppimmediatecontext,
        )
    };
    if hr.is_ok() {
        unsafe { install_device_hooks(ppdevice) };
    }
    hr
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
    let Some(proc_ptr) = get_proc(b"D3D11CoreCreateDevice\0") else {
        return E_FAIL;
    };
    let func: FnD3D11CoreCreateDevice = unsafe { core::mem::transmute(proc_ptr) };
    let hr = unsafe {
        func(
            p_factory,
            p_adapter,
            flags,
            p_feature_levels,
            feature_levels,
            pp_device,
        )
    };
    if hr.is_ok() {
        unsafe { install_device_hooks(pp_device) };
    }
    hr
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDirect3D11DeviceFromDXGIDevice(
    dxgi_device: *mut c_void,
    graphics_device: *mut *mut c_void,
) -> HRESULT {
    let Some(proc_ptr) = get_proc(b"CreateDirect3D11DeviceFromDXGIDevice\0") else {
        return E_FAIL;
    };
    let func: FnCreateFromDxgi = unsafe { core::mem::transmute(proc_ptr) };
    unsafe { func(dxgi_device, graphics_device) }
}
