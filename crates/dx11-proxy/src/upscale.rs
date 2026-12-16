//! Render-scale upscaler.
//!
//! When a windowed game asks for a back buffer smaller than its window (e.g. 1280x720 in a
//! 1920x1080 borderless window), DXGI normally stretches it with a blurry bilinear filter.
//! Instead we:
//!
//! 1. create the *real* swap chain at the window size,
//! 2. hand the game a private texture of the size it asked for (via hooked `GetBuffer`),
//!    and report that size back from `GetDesc`,
//! 3. in `Present`, run `proxy_upscale.hlsl` (bicubic + de-ring + CAS) from the private
//!    texture into the real back buffer.
//!
//! The pass runs inside its own `ID3DDeviceContextState`, so the game's pipeline state is
//! untouched (no manual save/restore of 30 bindings). Because only we hold references to the
//! real back buffers, we can also follow window resizes ourselves.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_BIND_CONSTANT_BUFFER, D3D11_COMPARISON_NEVER,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    ID3D11Buffer, ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11DeviceContext1,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, ID3DDeviceContextState,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_DESC;
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetWindowLongW, GetWindowRect, IsIconic, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SetWindowPos, WS_CAPTION,
};
use windows::core::{GUID, HRESULT, IUnknown, Interface};

use crate::{FnGetBuffer, FnResizeBuffers, ORIG_GET_BUFFER, config, orig};

const VS_CSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/proxy_upscale_vs.cso"));
const PS_CSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/proxy_upscale_ps.cso"));
const DXGI_USAGE_UNORDERED_ACCESS: u32 = 0x400;
const DXGI_ERROR_INVALID_CALL: HRESULT = HRESULT(0x887A0001_u32 as i32);

#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub hwnd: HWND,
    /// Render size the game first asked for. With `fit_window` we keep rendering at this size
    /// even after the game reacts to the bigger window with ResizeBuffers(window size).
    pub locked_w: u32,
    pub locked_h: u32,
    pub game_w: u32,
    pub game_h: u32,
    pub output_w: u32,
    pub output_h: u32,
    pub format: DXGI_FORMAT,
    pub usage: u32,
    pub flags: u32,
}

struct Upscaler {
    plan: Plan,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext1,
    state: ID3DDeviceContextState,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,
    game_tex: Option<ID3D11Texture2D>,
    game_srv: Option<ID3D11ShaderResourceView>,
    out_rtv: Option<ID3D11RenderTargetView>,
    cbuffer_dirty: bool,
    sharpness: f32,
    frame: u64,
}

// COM pointers are only touched under the mutex; D3D11 devices are free-threaded and the
// immediate context is only used from the thread that calls Present.
unsafe impl Send for Upscaler {}

static STATE: Mutex<Option<Upscaler>> = Mutex::new(None);
static ACTIVE_SC: AtomicUsize = AtomicUsize::new(0);
static GAME_W: AtomicU32 = AtomicU32::new(0);
static GAME_H: AtomicU32 = AtomicU32::new(0);
/// Raw pointer of the texture we hand out as "back buffer" (for the view-creation hooks).
static GAME_TEX: AtomicUsize = AtomicUsize::new(0);
static GAME_FMT: AtomicU32 = AtomicU32::new(0);

/// Real DXGI back buffers accept both UNORM and UNORM_SRGB views; an ordinary texture only
/// does if it is TYPELESS. Games such as AnvilNext create an sRGB RTV on a UNORM swap chain,
/// so our stand-in texture must be typeless or the game's CreateRenderTargetView fails.
fn typeless_for(f: DXGI_FORMAT) -> DXGI_FORMAT {
    match f.0 {
        28 | 29 => DXGI_FORMAT(27), // R8G8B8A8
        87 | 91 => DXGI_FORMAT(90), // B8G8R8A8
        88 | 93 => DXGI_FORMAT(92), // B8G8R8X8
        24 | 25 => DXGI_FORMAT(23), // R10G10B10A2
        10 => DXGI_FORMAT(9),       // R16G16B16A16
        _ => f,
    }
}

/// Non-sRGB typed format used for our own SRV: we copy encoded values 1:1 like DXGI scan-out.
fn linear_view_of(f: DXGI_FORMAT) -> DXGI_FORMAT {
    match f.0 {
        29 => DXGI_FORMAT(28),
        91 => DXGI_FORMAT(87),
        93 => DXGI_FORMAT(88),
        _ => f,
    }
}

/// If `resource` is our stand-in back buffer, the typed format a NULL view desc should use.
pub fn view_format_for(resource: *mut c_void) -> Option<DXGI_FORMAT> {
    let t = GAME_TEX.load(Ordering::Relaxed);
    (t != 0 && t == resource as usize).then(|| DXGI_FORMAT(GAME_FMT.load(Ordering::Relaxed) as i32))
}

pub fn is_active() -> bool {
    ACTIVE_SC.load(Ordering::Relaxed) != 0
}

fn client_size(hwnd: HWND) -> Option<(u32, u32)> {
    if hwnd.is_invalid() || unsafe { IsIconic(hwnd) }.as_bool() {
        return None;
    }
    let mut r = RECT::default();
    unsafe { GetClientRect(hwnd, &mut r) }.ok()?;
    let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
    (w >= 64 && h >= 64).then_some((w, h))
}

/// Stretch a *borderless* window over its monitor (never touches normal captioned windows).
/// Async so we can never deadlock against the game's window thread.
fn fit_to_monitor(hwnd: HWND) {
    if hwnd.is_invalid() || unsafe { IsIconic(hwnd) }.as_bool() {
        return;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    if style & WS_CAPTION.0 == WS_CAPTION.0 {
        return;
    }
    let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        return;
    }
    let m = mi.rcMonitor;
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok()
        && (r.left, r.top, r.right, r.bottom) != (m.left, m.top, m.right, m.bottom)
    {
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                m.left,
                m.top,
                m.right - m.left,
                m.bottom - m.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
            )
        };
    }
}

/// Output size rule: follow the window, but never *down*scale below what the game renders.
fn output_for(game: (u32, u32), client: Option<(u32, u32)>) -> (u32, u32) {
    match client {
        Some((cw, ch)) if cw >= game.0 && ch >= game.1 => (cw, ch),
        _ => game,
    }
}

pub fn plan_for(desc: &DXGI_SWAP_CHAIN_DESC) -> Option<Plan> {
    let cfg = config();
    if !cfg.upscale || !desc.Windowed.as_bool() || desc.SampleDesc.Count > 1 {
        return None;
    }
    let client = client_size(desc.OutputWindow);
    let (mut gw, mut gh) = (desc.BufferDesc.Width, desc.BufferDesc.Height);
    if gw == 0 || gh == 0 {
        (gw, gh) = client?;
    }
    // Same HWND re-used for a new swap chain: drop our references to the old buffers first.
    detach();
    if cfg.fit_window {
        fit_to_monitor(desc.OutputWindow);
    }
    let (ow, oh) = output_for((gw, gh), client);
    Some(Plan {
        hwnd: desc.OutputWindow,
        locked_w: gw,
        locked_h: gh,
        game_w: gw,
        game_h: gh,
        output_w: ow,
        output_h: oh,
        format: desc.BufferDesc.Format,
        usage: desc.BufferUsage.0,
        flags: desc.Flags,
    })
}

fn detach() {
    ACTIVE_SC.store(0, Ordering::SeqCst);
    GAME_TEX.store(0, Ordering::SeqCst);
    if let Ok(mut g) = STATE.lock() {
        *g = None;
    }
}

fn is_linear_format(f: DXGI_FORMAT) -> bool {
    matches!(f.0, 1..=4 | 10 | 16 | 26) // R32G32B32A32 / R16G16B16A16_FLOAT / R32G32_FLOAT / R11G11B10_FLOAT
}

unsafe fn create_game_target(
    device: &ID3D11Device,
    plan: &Plan,
) -> windows::core::Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    let mut bind = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
    if plan.usage & DXGI_USAGE_UNORDERED_ACCESS != 0 {
        bind |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: plan.game_w,
        Height: plan.game_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: typeless_for(plan.format),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    let tex = tex.ok_or_else(windows::core::Error::empty)?;
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: linear_view_of(plan.format),
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
        },
    };
    let mut srv = None;
    unsafe { device.CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))? };
    GAME_TEX.store(tex.as_raw() as usize, Ordering::Relaxed);
    GAME_FMT.store(plan.format.0 as u32, Ordering::Relaxed);
    Ok((tex, srv.ok_or_else(windows::core::Error::empty)?))
}

unsafe fn create_output_rtv(device: &ID3D11Device, sc: *mut c_void) -> Option<ID3D11RenderTargetView> {
    let get_buffer = orig::<FnGetBuffer>(&ORIG_GET_BUFFER)?;
    let mut raw: *mut c_void = core::ptr::null_mut();
    if unsafe { get_buffer(sc, 0, &ID3D11Texture2D::IID, &mut raw) }.is_err() || raw.is_null() {
        return None;
    }
    let tex = unsafe { ID3D11Texture2D::from_raw(raw) };
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&tex, None, Some(&mut rtv)) }.ok()?;
    rtv
}

/// Called right after the real swap chain was created at `plan.output_*` size.
pub unsafe fn attach(sc: *mut c_void, pdevice: *mut c_void, plan: Plan) {
    match unsafe { build(sc, pdevice, plan) } {
        Ok(up) => {
            GAME_W.store(plan.game_w, Ordering::Relaxed);
            GAME_H.store(plan.game_h, Ordering::Relaxed);
            if let Ok(mut g) = STATE.lock() {
                *g = Some(up);
            }
            ACTIVE_SC.store(sc as usize, Ordering::SeqCst);
            crate::log_event("  upscaler attached");
        }
        Err(e) => {
            crate::log_event(&format!("  upscaler attach FAILED: {e:?}"));
            // Could not build the pass: give the game the exact buffer size it asked for.
            if let Some(resize) = orig::<FnResizeBuffers>(&crate::ORIG_RESIZE_BUFFERS) {
                let _ = unsafe { resize(sc, 0, plan.game_w, plan.game_h, DXGI_FORMAT_UNKNOWN, plan.flags) };
            }
        }
    }
}

unsafe fn build(sc: *mut c_void, pdevice: *mut c_void, plan: Plan) -> windows::core::Result<Upscaler> {
    let unk = unsafe { IUnknown::from_raw_borrowed(&pdevice) }.ok_or_else(windows::core::Error::empty)?;
    let device: ID3D11Device = unk.cast()?;
    let device1: ID3D11Device1 = device.cast()?;
    let ctx: ID3D11DeviceContext1 = unsafe { device.GetImmediateContext()? }.cast()?;

    let single_threaded = unsafe { device.GetCreationFlags() } & 0x1 != 0;
    let levels = [unsafe { device.GetFeatureLevel() }];
    let mut state = None;
    unsafe {
        device1.CreateDeviceContextState(
            if single_threaded { 0x1 } else { 0 },
            &levels,
            D3D11_SDK_VERSION,
            &ID3D11Device1::IID,
            None,
            Some(&mut state),
        )?
    };

    let mut vs = None;
    let mut ps = None;
    unsafe {
        device.CreateVertexShader(VS_CSO, None, Some(&mut vs))?;
        device.CreatePixelShader(PS_CSO, None, Some(&mut ps))?;
    }
    let samp_desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: 0.0,
    };
    let mut sampler = None;
    unsafe { device.CreateSamplerState(&samp_desc, Some(&mut sampler))? };
    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: 32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut cbuffer = None;
    unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cbuffer))? };

    let (game_tex, game_srv) = unsafe { create_game_target(&device, &plan)? };
    let out_rtv = unsafe { create_output_rtv(&device, sc) };
    if out_rtv.is_none() {
        return Err(windows::core::Error::empty());
    }
    Ok(Upscaler {
        plan,
        device,
        ctx,
        state: state.ok_or_else(windows::core::Error::empty)?,
        vs: vs.ok_or_else(windows::core::Error::empty)?,
        ps: ps.ok_or_else(windows::core::Error::empty)?,
        sampler: sampler.ok_or_else(windows::core::Error::empty)?,
        cbuffer: cbuffer.ok_or_else(windows::core::Error::empty)?,
        game_tex: Some(game_tex),
        game_srv: Some(game_srv),
        out_rtv,
        cbuffer_dirty: true,
        sharpness: -1.0,
        frame: 0,
    })
}

#[inline]
fn is_ours(sc: *mut c_void) -> bool {
    let active = ACTIVE_SC.load(Ordering::Relaxed);
    active != 0 && active == sc as usize
}

/// `IDXGISwapChain::GetBuffer` -> our low-resolution texture.
pub unsafe fn get_buffer(sc: *mut c_void, _idx: u32, riid: *const GUID, out: *mut *mut c_void) -> Option<HRESULT> {
    if !is_ours(sc) {
        return None;
    }
    let g = STATE.lock().ok()?;
    let tex = g.as_ref()?.game_tex.as_ref()?;
    Some(unsafe { tex.query(riid, out) })
}

/// Report the size the game asked for, not the real (window-sized) buffers.
pub unsafe fn patch_desc(sc: *mut c_void, d: &mut DXGI_SWAP_CHAIN_DESC) {
    patch_desc_static(sc, d);
}

pub fn patch_desc_static(sc: *mut c_void, d: &mut DXGI_SWAP_CHAIN_DESC) {
    if is_ours(sc) {
        d.BufferDesc.Width = GAME_W.load(Ordering::Relaxed);
        d.BufferDesc.Height = GAME_H.load(Ordering::Relaxed);
    }
}

pub unsafe fn resize_buffers(
    sc: *mut c_void,
    orig_resize: FnResizeBuffers,
    count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
) -> Option<HRESULT> {
    if !is_ours(sc) {
        return None;
    }
    let mut g = STATE.lock().ok()?;
    let up = g.as_mut()?;
    up.out_rtv = None;
    up.game_srv = None;
    up.game_tex = None;
    GAME_TEX.store(0, Ordering::SeqCst);
    unsafe { up.ctx.Flush() };

    let client = client_size(up.plan.hwnd);
    let (mut gw, mut gh) = if width == 0 || height == 0 {
        client.unwrap_or((up.plan.game_w, up.plan.game_h))
    } else {
        (width, height)
    };
    // The game is only following the window we stretched: keep its original render size.
    if config().fit_window && (gw > up.plan.locked_w || gh > up.plan.locked_h) {
        (gw, gh) = (up.plan.locked_w, up.plan.locked_h);
    }
    let (ow, oh) = output_for((gw, gh), client);
    let hr = unsafe { orig_resize(sc, count, ow, oh, format, flags) };
    if hr.is_ok() {
        up.plan.game_w = gw;
        up.plan.game_h = gh;
        up.plan.output_w = ow;
        up.plan.output_h = oh;
        up.plan.flags = flags;
        if format != DXGI_FORMAT_UNKNOWN {
            up.plan.format = format;
        }
    }
    // Rebuild against whatever the swap chain now is (also after a failed resize).
    match unsafe { create_game_target(&up.device, &up.plan) } {
        Ok((t, s)) => {
            up.game_tex = Some(t);
            up.game_srv = Some(s);
        }
        Err(_) => {
            drop(g);
            detach();
            return Some(if hr.is_ok() { DXGI_ERROR_INVALID_CALL } else { hr });
        }
    }
    up.out_rtv = unsafe { create_output_rtv(&up.device, sc) };
    up.cbuffer_dirty = true;
    GAME_W.store(up.plan.game_w, Ordering::Relaxed);
    GAME_H.store(up.plan.game_h, Ordering::Relaxed);
    Some(hr)
}

/// Grow / shrink the real buffers when the window size changes (borderless toggles, etc.).
unsafe fn follow_window(sc: *mut c_void, up: &mut Upscaler) {
    if config().fit_window {
        fit_to_monitor(up.plan.hwnd);
    }
    let target = output_for((up.plan.game_w, up.plan.game_h), client_size(up.plan.hwnd));
    if target == (up.plan.output_w, up.plan.output_h) {
        return;
    }
    let Some(resize) = orig::<FnResizeBuffers>(&crate::ORIG_RESIZE_BUFFERS) else {
        return;
    };
    up.out_rtv = None;
    unsafe { up.ctx.Flush() };
    if unsafe { resize(sc, 0, target.0, target.1, DXGI_FORMAT_UNKNOWN, up.plan.flags) }.is_ok() {
        up.plan.output_w = target.0;
        up.plan.output_h = target.1;
        crate::OUTPUT_W.store(target.0 as u64, Ordering::Relaxed);
        crate::OUTPUT_H.store(target.1 as u64, Ordering::Relaxed);
    }
    up.out_rtv = unsafe { create_output_rtv(&up.device, sc) };
}

/// Called at the start of every (non-test) Present.
pub unsafe fn on_present(sc: *mut c_void) {
    if !is_ours(sc) {
        return;
    }
    let Ok(mut g) = STATE.lock() else {
        return;
    };
    let Some(up) = g.as_mut() else {
        return;
    };
    up.frame += 1;
    if up.frame == 1 {
        crate::log_event("first upscaled Present");
    }
    if up.frame.is_multiple_of(30) {
        unsafe { follow_window(sc, up) };
    }
    if up.out_rtv.is_none() {
        up.out_rtv = unsafe { create_output_rtv(&up.device, sc) };
    }
    let (Some(rtv), Some(srv)) = (up.out_rtv.clone(), up.game_srv.clone()) else {
        return;
    };

    let ctx = &up.ctx;
    let cfg = config();
    if up.cbuffer_dirty || cfg.sharpness != up.sharpness {
        up.sharpness = cfg.sharpness;
        let (w, h) = (up.plan.game_w as f32, up.plan.game_h as f32);
        let data: [f32; 8] = [
            w,
            h,
            1.0 / w,
            1.0 / h,
            cfg.sharpness,
            if is_linear_format(up.plan.format) { 1.0 } else { 0.0 },
            0.0,
            0.0,
        ];
        unsafe { ctx.UpdateSubresource(&up.cbuffer, 0, None, data.as_ptr().cast(), 0, 0) };
        up.cbuffer_dirty = false;
    }

    let viewport = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: up.plan.output_w as f32,
        Height: up.plan.output_h as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let mut previous: Option<ID3DDeviceContextState> = None;
    unsafe {
        ctx.SwapDeviceContextState(&up.state, Some(&mut previous));
        let c: &ID3D11DeviceContext = ctx;
        c.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        c.RSSetViewports(Some(&[viewport]));
        c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        c.IASetInputLayout(None);
        c.VSSetShader(&up.vs, None);
        c.PSSetShader(&up.ps, None);
        c.PSSetShaderResources(0, Some(&[Some(srv)]));
        c.PSSetSamplers(0, Some(&[Some(up.sampler.clone())]));
        c.PSSetConstantBuffers(0, Some(&[Some(up.cbuffer.clone())]));
        c.Draw(3, 0);
        // Unbind so the game can render into its texture again and so ResizeBuffers works.
        c.PSSetShaderResources(0, Some(&[None]));
        c.OMSetRenderTargets(None, None);
        if let Some(prev) = previous {
            ctx.SwapDeviceContextState(&prev, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_downscales() {
        assert_eq!(output_for((1280, 720), Some((1920, 1080))), (1920, 1080));
        assert_eq!(output_for((1280, 720), Some((800, 600))), (1280, 720));
        assert_eq!(output_for((1280, 720), None), (1280, 720));
    }
}
