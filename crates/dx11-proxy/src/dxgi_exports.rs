//! `dxgi.dll` personality.
//!
//! The same DLL is installed as `dxgi.dll` next to DirectX 12 games (it is also harmless as
//! `d3d11.dll`, where these exports are simply never called). Factory creation is forwarded
//! to System32\dxgi.dll and the factory vtable is hooked, which gives DX12 games the same
//! Present hook as DX11 ones: frame-time stats, F10 benchmark, frame limiter, vsync unlock.
//!
//! Every other dxgi export is a naked x64 trampoline that resolves the real function on first
//! use and tail-jumps to it with all argument registers (including xmm0-3) preserved, so
//! internal callers such as d3d11.dll / d3d12core.dll keep working whatever the signature.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_FAIL, HMODULE, MAX_PATH};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{GUID, HRESULT, PCSTR, PCWSTR};

static REAL_DXGI: OnceLock<usize> = OnceLock::new();

fn real_dxgi() -> Option<HMODULE> {
    let addr = *REAL_DXGI.get_or_init(|| {
        let mut sys_dir = vec![0u16; MAX_PATH as usize];
        let len = unsafe { GetSystemDirectoryW(Some(&mut sys_dir)) } as usize;
        if len == 0 {
            return 0;
        }
        let mut full = String::from_utf16_lossy(&sys_dir[..len]);
        full.push_str("\\dxgi.dll\0");
        let wide: Vec<u16> = full.encode_utf16().collect();
        unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }.map_or(0, |h| h.0 as usize)
    });
    (addr != 0).then_some(HMODULE(addr as *mut c_void))
}

fn real_proc(name: &[u8]) -> usize {
    let Some(m) = real_dxgi() else {
        return 0;
    };
    unsafe { GetProcAddress(m, PCSTR(name.as_ptr())) }.map_or(0, |f| f as usize)
}

type FnCreateFactory = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;
type FnCreateFactory2 = unsafe extern "system" fn(u32, *const GUID, *mut *mut c_void) -> HRESULT;
type FnNoArgs = unsafe extern "system" fn() -> HRESULT;

fn after_factory(hr: HRESULT, pp: *mut *mut c_void) -> HRESULT {
    crate::iohook::install_exe_hooks();
    if hr.is_ok() && !pp.is_null() {
        let f = unsafe { *pp };
        if !f.is_null() {
            unsafe { crate::install_factory_vtable_hooks(f) };
        }
    }
    hr
}

/// Create a throw-away factory from System32\dxgi.dll and hook its (shared) vtable.
pub(crate) fn hook_factory_class() {
    use windows::Win32::Graphics::Dxgi::IDXGIFactory1;
    use windows::core::Interface;
    let p = real_proc(b"CreateDXGIFactory1\0");
    if p == 0 {
        return;
    }
    let f: FnCreateFactory = unsafe { core::mem::transmute(p) };
    let mut out: *mut c_void = core::ptr::null_mut();
    if unsafe { f(&IDXGIFactory1::IID, &mut out) }.is_ok() && !out.is_null() {
        unsafe { crate::install_factory_vtable_hooks(out) };
        drop(unsafe { IDXGIFactory1::from_raw(out) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDXGIFactory(riid: *const GUID, pp: *mut *mut c_void) -> HRESULT {
    let p = real_proc(b"CreateDXGIFactory\0");
    if p == 0 {
        return E_FAIL;
    }
    let f: FnCreateFactory = unsafe { core::mem::transmute(p) };
    after_factory(unsafe { f(riid, pp) }, pp)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDXGIFactory1(riid: *const GUID, pp: *mut *mut c_void) -> HRESULT {
    let p = real_proc(b"CreateDXGIFactory1\0");
    if p == 0 {
        return E_FAIL;
    }
    let f: FnCreateFactory = unsafe { core::mem::transmute(p) };
    after_factory(unsafe { f(riid, pp) }, pp)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDXGIFactory2(flags: u32, riid: *const GUID, pp: *mut *mut c_void) -> HRESULT {
    let p = real_proc(b"CreateDXGIFactory2\0");
    if p == 0 {
        return E_FAIL;
    }
    let f: FnCreateFactory2 = unsafe { core::mem::transmute(p) };
    after_factory(unsafe { f(flags, riid, pp) }, pp)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DXGIGetDebugInterface1(flags: u32, riid: *const GUID, pp: *mut *mut c_void) -> HRESULT {
    let p = real_proc(b"DXGIGetDebugInterface1\0");
    if p == 0 {
        return E_FAIL;
    }
    let f: FnCreateFactory2 = unsafe { core::mem::transmute(p) };
    unsafe { f(flags, riid, pp) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DXGIDeclareAdapterRemovalSupport() -> HRESULT {
    let p = real_proc(b"DXGIDeclareAdapterRemovalSupport\0");
    if p == 0 {
        return E_FAIL;
    }
    let f: FnNoArgs = unsafe { core::mem::transmute(p) };
    unsafe { f() }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DXGIDisableVBlankVirtualization() -> HRESULT {
    let p = real_proc(b"DXGIDisableVBlankVirtualization\0");
    if p == 0 {
        return E_FAIL;
    }
    let f: FnNoArgs = unsafe { core::mem::transmute(p) };
    unsafe { f() }
}

// ---------------------------------------------------------------------------------------------
// Signature-agnostic trampolines
// ---------------------------------------------------------------------------------------------

const PASSTHROUGH: [&[u8]; 14] = [
    b"ApplyCompatResolutionQuirking\0",
    b"CompatString\0",
    b"CompatValue\0",
    b"DXGID3D10CreateDevice\0",
    b"DXGID3D10CreateLayeredDevice\0",
    b"DXGID3D10GetLayeredDeviceSize\0",
    b"DXGID3D10RegisterLayers\0",
    b"DXGIDumpJournal\0",
    b"DXGIReportAdapterConfiguration\0",
    b"PIXBeginCapture\0",
    b"PIXEndCapture\0",
    b"PIXGetCaptureState\0",
    b"SetAppCompatStringPointer\0",
    b"UpdateHMDEmulationStatus\0",
];

static PASSTHROUGH_ADDR: [OnceLock<usize>; 14] = [const { OnceLock::new() }; 14];

unsafe extern "system" fn fail_stub() -> HRESULT {
    E_FAIL
}

/// Called by the trampolines (registers already saved). Never returns 0.
extern "system" fn resolve_passthrough(index: u32) -> usize {
    let i = (index as usize).min(PASSTHROUGH.len() - 1);
    *PASSTHROUGH_ADDR[i].get_or_init(|| match real_proc(PASSTHROUGH[i]) {
        0 => fail_stub as *const () as usize,
        p => p,
    })
}

macro_rules! passthrough {
    ($name:ident, $idx:expr) => {
        #[unsafe(naked)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $name() {
            core::arch::naked_asm!(
                // entry: rsp = 8 mod 16. 4 pushes (32) + 0x68 = 136 -> rsp = 0 mod 16
                "push rcx",
                "push rdx",
                "push r8",
                "push r9",
                "sub rsp, 0x68",
                "movdqu [rsp + 0x20], xmm0",
                "movdqu [rsp + 0x30], xmm1",
                "movdqu [rsp + 0x40], xmm2",
                "movdqu [rsp + 0x50], xmm3",
                "mov ecx, {idx}",
                "call {resolve}",
                "movdqu xmm0, [rsp + 0x20]",
                "movdqu xmm1, [rsp + 0x30]",
                "movdqu xmm2, [rsp + 0x40]",
                "movdqu xmm3, [rsp + 0x50]",
                "add rsp, 0x68",
                "pop r9",
                "pop r8",
                "pop rdx",
                "pop rcx",
                "jmp rax",
                idx = const $idx,
                resolve = sym resolve_passthrough,
            )
        }
    };
}

passthrough!(ApplyCompatResolutionQuirking, 0);
passthrough!(CompatString, 1);
passthrough!(CompatValue, 2);
passthrough!(DXGID3D10CreateDevice, 3);
passthrough!(DXGID3D10CreateLayeredDevice, 4);
passthrough!(DXGID3D10GetLayeredDeviceSize, 5);
passthrough!(DXGID3D10RegisterLayers, 6);
passthrough!(DXGIDumpJournal, 7);
passthrough!(DXGIReportAdapterConfiguration, 8);
passthrough!(PIXBeginCapture, 9);
passthrough!(PIXEndCapture, 10);
passthrough!(PIXGetCaptureState, 11);
passthrough!(SetAppCompatStringPointer, 12);
passthrough!(UpdateHMDEmulationStatus, 13);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trampoline_forwards_to_real_dxgi() {
        // PIXGetCaptureState() takes no args and returns a DWORD; going through our naked
        // trampoline must land in System32\dxgi.dll without corrupting the stack.
        type F = unsafe extern "system" fn() -> u32;
        let ours: F = unsafe { core::mem::transmute(PIXGetCaptureState as *const () as usize) };
        let real: F = unsafe { core::mem::transmute(resolve_passthrough(11)) };
        assert_eq!(unsafe { ours() }, unsafe { real() });
    }

    #[test]
    fn creates_factory_through_proxy() {
        use windows::Win32::Graphics::Dxgi::IDXGIFactory1;
        use windows::core::Interface;
        let mut p: *mut c_void = core::ptr::null_mut();
        let hr = unsafe { CreateDXGIFactory1(&IDXGIFactory1::IID, &mut p) };
        assert!(hr.is_ok());
        assert!(!p.is_null());
        drop(unsafe { IDXGIFactory1::from_raw(p) });
    }
}
