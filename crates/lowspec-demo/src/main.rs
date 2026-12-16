#![windows_subsystem = "windows"]
#![allow(non_snake_case)]

use std::env;
use std::ffi::c_void;
use std::fs;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_INDEX_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BUFFER_DESC, D3D11_CLEAR_DEPTH, D3D11_COMPARISON_ALWAYS,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_FLAG, D3D11_DEPTH_STENCIL_VIEW_DESC,
    D3D11_DSV_DIMENSION_TEXTURE2D, D3D11_FILTER_ANISOTROPIC, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_TEXTURE_ADDRESS_WRAP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_USAGE_IMMUTABLE,
    D3D11_VIEWPORT, D3D11CreateDeviceAndSwapChain, ID3D11Buffer, ID3D11DepthStencilView,
    ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_MODE_DESC, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGISwapChain,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SPACE;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW,
    MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SW_SHOW, SetWindowTextW,
    ShowWindow, TranslateMessage, WM_DESTROY, WM_KEYDOWN, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{PCSTR, PCWSTR, Result as WinResult};

const SCENE_VS_CSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/scene_vs.cso"));
const SCENE_PS_CSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/scene_ps.cso"));
const UPSCALE_VS_CSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/upscale_vs.cso"));
const UPSCALE_PS_CSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/upscale_ps.cso"));

/// Optimus / PowerXpress hints: make laptops run this benchmark on the dedicated GPU instead
/// of the integrated one (exported via /EXPORT in build.rs).
#[unsafe(no_mangle)]
#[used]
pub static NvOptimusEnablement: u32 = 1;
#[unsafe(no_mangle)]
#[used]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

const WINDOW_W: u32 = 1280;
const WINDOW_H: u32 = 720;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SceneConstants {
    mvp: [[f32; 4]; 4],
    model: [[f32; 4]; 4],
    light_dir: [f32; 4],
    time: f32,
    quality_mode: f32,
    resolution_scale: f32,
    pad: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UpscaleConstants {
    texel_size: [f32; 2],
    sharpness: f32,
    enable_sharpen: f32,
}

#[derive(Clone, Copy)]
struct DemoConfig {
    compressed: bool,
    render_scale: f32,
    cas_sharpen: bool,
    sharpness: f32,
    benchmark_secs: Option<f32>,
}

impl Default for DemoConfig {
    fn default() -> Self {
        Self {
            compressed: false,
            render_scale: 1.0,
            cas_sharpen: false,
            sharpness: 0.85,
            benchmark_secs: None,
        }
    }
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn load_config() -> DemoConfig {
    let mut cfg = DemoConfig::default();
    let ini_path = exe_dir().join("lowspec_demo.ini");
    if let Ok(contents) = fs::read_to_string(ini_path) {
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let val = v.trim();
                match k.trim() {
                    "compressed" => cfg.compressed = val == "1" || val.eq_ignore_ascii_case("true"),
                    "render_scale" => {
                        if let Ok(s) = val.parse::<f32>() {
                            cfg.render_scale = s.clamp(0.35, 1.0);
                        }
                    }
                    "cas_sharpen" => cfg.cas_sharpen = val == "1" || val.eq_ignore_ascii_case("true"),
                    "sharpness" => {
                        if let Ok(s) = val.parse::<f32>() {
                            cfg.sharpness = s.clamp(0.0, 1.0);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--compressed" => {
                cfg.compressed = true;
                if cfg.render_scale > 0.99 {
                    cfg.render_scale = 0.55;
                }
                cfg.cas_sharpen = true;
            }
            "--high" => {
                cfg.compressed = false;
                cfg.render_scale = 1.0;
                cfg.cas_sharpen = false;
            }
            "--scale" if i + 1 < args.len() => {
                if let Ok(s) = args[i + 1].parse::<f32>() {
                    cfg.render_scale = s.clamp(0.35, 1.0);
                }
                i += 1;
            }
            "--benchmark" if i + 1 < args.len() => {
                if let Ok(s) = args[i + 1].parse::<f32>() {
                    cfg.benchmark_secs = Some(s.clamp(1.0, 60.0));
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    cfg
}

fn mat_mul(a: [[f32; 4]; 4], b: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = a[r][0] * b[0][c]
                + a[r][1] * b[1][c]
                + a[r][2] * b[2][c]
                + a[r][3] * b[3][c];
        }
    }
    out
}

fn mat_translation(x: f32, y: f32, z: f32) -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [x, y, z, 1.0],
    ]
}

fn mat_rotation_y(angle: f32) -> [[f32; 4]; 4] {
    let (s, c) = angle.sin_cos();
    [
        [c, 0.0, -s, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [s, 0.0, c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat_perspective_lh(fov_y: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let y_scale = 1.0 / (fov_y * 0.5).tan();
    let x_scale = y_scale / aspect;
    let q = far / (far - near);
    [
        [x_scale, 0.0, 0.0, 0.0],
        [0.0, y_scale, 0.0, 0.0],
        [0.0, 0.0, q, 1.0],
        [0.0, 0.0, -near * q, 0.0],
    ]
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
    [v[0] / len, v[1] / len, v[2] / len]
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn mat_look_at_lh(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> [[f32; 4]; 4] {
    let z = normalize3([target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]]);
    let x = normalize3(cross3(up, z));
    let y = cross3(z, x);
    [
        [x[0], y[0], z[0], 0.0],
        [x[1], y[1], z[1], 0.0],
        [x[2], y[2], z[2], 0.0],
        [-dot3(x, eye), -dot3(y, eye), -dot3(z, eye), 1.0],
    ]
}

fn cube_geometry() -> ([Vertex; 24], [u16; 36]) {
    let s = 0.42_f32;
    let vertices = [
        // Front (-Z)
        Vertex { pos: [-s, -s, -s], normal: [0.0, 0.0, -1.0], uv: [0.0, 1.0] },
        Vertex { pos: [-s, s, -s], normal: [0.0, 0.0, -1.0], uv: [0.0, 0.0] },
        Vertex { pos: [s, s, -s], normal: [0.0, 0.0, -1.0], uv: [1.0, 0.0] },
        Vertex { pos: [s, -s, -s], normal: [0.0, 0.0, -1.0], uv: [1.0, 1.0] },
        // Back (+Z)
        Vertex { pos: [s, -s, s], normal: [0.0, 0.0, 1.0], uv: [0.0, 1.0] },
        Vertex { pos: [s, s, s], normal: [0.0, 0.0, 1.0], uv: [0.0, 0.0] },
        Vertex { pos: [-s, s, s], normal: [0.0, 0.0, 1.0], uv: [1.0, 0.0] },
        Vertex { pos: [-s, -s, s], normal: [0.0, 0.0, 1.0], uv: [1.0, 1.0] },
        // Top (+Y)
        Vertex { pos: [-s, s, -s], normal: [0.0, 1.0, 0.0], uv: [0.0, 1.0] },
        Vertex { pos: [-s, s, s], normal: [0.0, 1.0, 0.0], uv: [0.0, 0.0] },
        Vertex { pos: [s, s, s], normal: [0.0, 1.0, 0.0], uv: [1.0, 0.0] },
        Vertex { pos: [s, s, -s], normal: [0.0, 1.0, 0.0], uv: [1.0, 1.0] },
        // Bottom (-Y)
        Vertex { pos: [-s, -s, s], normal: [0.0, -1.0, 0.0], uv: [0.0, 1.0] },
        Vertex { pos: [-s, -s, -s], normal: [0.0, -1.0, 0.0], uv: [0.0, 0.0] },
        Vertex { pos: [s, -s, -s], normal: [0.0, -1.0, 0.0], uv: [1.0, 0.0] },
        Vertex { pos: [s, -s, s], normal: [0.0, -1.0, 0.0], uv: [1.0, 1.0] },
        // Left (-X)
        Vertex { pos: [-s, -s, s], normal: [-1.0, 0.0, 0.0], uv: [0.0, 1.0] },
        Vertex { pos: [-s, s, s], normal: [-1.0, 0.0, 0.0], uv: [0.0, 0.0] },
        Vertex { pos: [-s, s, -s], normal: [-1.0, 0.0, 0.0], uv: [1.0, 0.0] },
        Vertex { pos: [-s, -s, -s], normal: [-1.0, 0.0, 0.0], uv: [1.0, 1.0] },
        // Right (+X)
        Vertex { pos: [s, -s, -s], normal: [1.0, 0.0, 0.0], uv: [0.0, 1.0] },
        Vertex { pos: [s, s, -s], normal: [1.0, 0.0, 0.0], uv: [0.0, 0.0] },
        Vertex { pos: [s, s, s], normal: [1.0, 0.0, 0.0], uv: [1.0, 0.0] },
        Vertex { pos: [s, -s, s], normal: [1.0, 0.0, 0.0], uv: [1.0, 1.0] },
    ];
    let mut indices = [0u16; 36];
    for face in 0..6 {
        let base = (face * 4) as u16;
        let idx = face * 6;
        indices[idx] = base;
        indices[idx + 1] = base + 1;
        indices[idx + 2] = base + 2;
        indices[idx + 3] = base;
        indices[idx + 4] = base + 2;
        indices[idx + 5] = base + 3;
    }
    (vertices, indices)
}

fn generate_procedural_texture(size: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            let checker = ((x / 64) ^ (y / 64)) & 1;
            let grid = x % 64 < 3 || y % 64 < 3;
            let (r, g, b) = if grid {
                (249, 115, 22)
            } else if checker == 0 {
                (38, 52, 82)
            } else {
                (70, 95, 138)
            };
            pixels[idx] = r;
            pixels[idx + 1] = g;
            pixels[idx + 2] = b;
            pixels[idx + 3] = 255;
        }
    }
    pixels
}

static mut TOGGLE_REQUESTED: bool = false;

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_SPACE.0 {
                unsafe { TOGGLE_REQUESTED = true };
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct OffscreenTarget {
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
    dsv: ID3D11DepthStencilView,
}

unsafe fn create_offscreen_target(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> WinResult<OffscreenTarget> {
    let color_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..unsafe { zeroed() }
    };
    let mut color_tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&color_desc, None, Some(&mut color_tex))? };
    let color_tex = color_tex.unwrap();

    let mut rtv: Option<ID3D11RenderTargetView> = None;
    unsafe { device.CreateRenderTargetView(&color_tex, None, Some(&mut rtv))? };
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&color_tex, None, Some(&mut srv))? };

    let depth_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
        ..unsafe { zeroed() }
    };
    let mut depth_tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&depth_desc, None, Some(&mut depth_tex))? };
    let depth_tex = depth_tex.unwrap();

    let dsv_desc = D3D11_DEPTH_STENCIL_VIEW_DESC {
        Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
        ViewDimension: D3D11_DSV_DIMENSION_TEXTURE2D,
        ..unsafe { zeroed() }
    };
    let mut dsv: Option<ID3D11DepthStencilView> = None;
    unsafe { device.CreateDepthStencilView(&depth_tex, Some(&dsv_desc), Some(&mut dsv))? };

    Ok(OffscreenTarget {
        rtv: rtv.unwrap(),
        srv: srv.unwrap(),
        dsv: dsv.unwrap(),
    })
}

fn write_demo_stats(cfg: &DemoConfig, internal_w: u32, internal_h: u32, fps: f64, frame_ms: f64) {
    let payload = format!(
        "{{\n  \"mode\": \"{}\",\n  \"compressed\": {},\n  \"render_scale\": {:.2},\n  \"internal_width\": {},\n  \"internal_height\": {},\n  \"display_width\": {},\n  \"display_height\": {},\n  \"cas_sharpen\": {},\n  \"fps\": {:.1},\n  \"frame_ms\": {:.2}\n}}\n",
        if cfg.compressed { "Low-Spec Compressed" } else { "High-Spec Native" },
        cfg.compressed,
        cfg.render_scale,
        internal_w,
        internal_h,
        WINDOW_W,
        WINDOW_H,
        cfg.cas_sharpen,
        fps,
        frame_ms,
    );
    let _ = fs::write(exe_dir().join("lowspec_demo_stats.json"), payload);
}

fn main() -> WinResult<()> {
    let mut cfg = load_config();

    let hinstance = unsafe { GetModuleHandleW(None)? };
    let class_name: Vec<u16> = "LowSpecDemoWnd\0".encode_utf16().collect();
    let wnd_class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..unsafe { zeroed() }
    };
    unsafe { RegisterClassW(&wnd_class) };

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: WINDOW_W as i32,
        bottom: WINDOW_H as i32,
    };
    unsafe { AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)? };

    let title: Vec<u16> = "LowSpecForge DX11 3D Demo (Loading...)\0".encode_utf16().collect();
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            100,
            80,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(hinstance.into()),
            None,
        )?
    };
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };

    let swap_desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: WINDOW_W,
            Height: WINDOW_H,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ..unsafe { zeroed() }
        },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 1,
        OutputWindow: hwnd,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
        ..unsafe { zeroed() }
    };

    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let mut swap_chain: Option<IDXGISwapChain> = None;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&swap_desc),
            Some(&mut swap_chain),
            Some(&mut device),
            None,
            Some(&mut context),
        )?
    };

    let swap_chain = swap_chain.unwrap();
    let device = device.unwrap();
    let context = context.unwrap();

    let backbuffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0)? };
    let mut backbuffer_rtv: Option<ID3D11RenderTargetView> = None;
    unsafe { device.CreateRenderTargetView(&backbuffer, None, Some(&mut backbuffer_rtv))? };
    let backbuffer_rtv = backbuffer_rtv.unwrap();

    // Compile/load embedded HLSL bytecode shaders
    let mut scene_vs: Option<ID3D11VertexShader> = None;
    let mut scene_ps: Option<ID3D11PixelShader> = None;
    let mut upscale_vs: Option<ID3D11VertexShader> = None;
    let mut upscale_ps: Option<ID3D11PixelShader> = None;
    unsafe {
        device.CreateVertexShader(SCENE_VS_CSO, None, Some(&mut scene_vs))?;
        device.CreatePixelShader(SCENE_PS_CSO, None, Some(&mut scene_ps))?;
        device.CreateVertexShader(UPSCALE_VS_CSO, None, Some(&mut upscale_vs))?;
        device.CreatePixelShader(UPSCALE_PS_CSO, None, Some(&mut upscale_ps))?;
    }
    let scene_vs = scene_vs.unwrap();
    let scene_ps = scene_ps.unwrap();
    let upscale_vs = upscale_vs.unwrap();
    let upscale_ps = upscale_ps.unwrap();

    let pos_name = b"POSITION\0";
    let norm_name = b"NORMAL\0";
    let uv_name = b"TEXCOORD\0";
    let layout_desc = [
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(pos_name.as_ptr()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(norm_name.as_ptr()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 12,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(uv_name.as_ptr()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 24,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
    ];
    let mut input_layout: Option<ID3D11InputLayout> = None;
    unsafe {
        device.CreateInputLayout(&layout_desc, SCENE_VS_CSO, Some(&mut input_layout))?;
    }
    let input_layout = input_layout.unwrap();

    let (vertices, indices) = cube_geometry();
    let vb_desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<[Vertex; 24]>() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        ..unsafe { zeroed() }
    };
    let vb_init = D3D11_SUBRESOURCE_DATA {
        pSysMem: vertices.as_ptr().cast::<c_void>(),
        ..unsafe { zeroed() }
    };
    let mut vb: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&vb_desc, Some(&vb_init), Some(&mut vb))? };
    let vb = vb.unwrap();

    let ib_desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<[u16; 36]>() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
        ..unsafe { zeroed() }
    };
    let ib_init = D3D11_SUBRESOURCE_DATA {
        pSysMem: indices.as_ptr().cast::<c_void>(),
        ..unsafe { zeroed() }
    };
    let mut ib: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&ib_desc, Some(&ib_init), Some(&mut ib))? };
    let ib = ib.unwrap();

    let cb_scene_desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<SceneConstants>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..unsafe { zeroed() }
    };
    let mut cb_scene: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&cb_scene_desc, None, Some(&mut cb_scene))? };
    let cb_scene = cb_scene.unwrap();

    let cb_upscale_desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<UpscaleConstants>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..unsafe { zeroed() }
    };
    let mut cb_upscale: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&cb_upscale_desc, None, Some(&mut cb_upscale))? };
    let cb_upscale = cb_upscale.unwrap();

    // 1024x1024 procedural texture with full mip chain so DX11 proxy MipLODBias takes visible effect
    let tex_size = 1024u32;
    let pixels = generate_procedural_texture(tex_size);
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: tex_size,
        Height: tex_size,
        MipLevels: 0,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        ..unsafe { zeroed() }
    };
    let mut albedo_tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut albedo_tex))? };
    let albedo_tex = albedo_tex.unwrap();
    unsafe {
        context.UpdateSubresource(
            &albedo_tex,
            0,
            None,
            pixels.as_ptr().cast::<c_void>(),
            tex_size * 4,
            0,
        );
    }
    let mut albedo_srv: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&albedo_tex, None, Some(&mut albedo_srv))? };
    let albedo_srv = albedo_srv.unwrap();
    unsafe { context.GenerateMips(&albedo_srv) };

    // Anisotropic 16x sampler (intercepted by dx11-proxy when installed)
    let scene_samp_desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_ANISOTROPIC,
        AddressU: D3D11_TEXTURE_ADDRESS_WRAP,
        AddressV: D3D11_TEXTURE_ADDRESS_WRAP,
        AddressW: D3D11_TEXTURE_ADDRESS_WRAP,
        MipLODBias: 0.0,
        MaxAnisotropy: 16,
        ComparisonFunc: D3D11_COMPARISON_ALWAYS,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut scene_sampler: Option<ID3D11SamplerState> = None;
    unsafe { device.CreateSamplerState(&scene_samp_desc, Some(&mut scene_sampler))? };
    let scene_sampler = scene_sampler.unwrap();

    let linear_samp_desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_ALWAYS,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut linear_sampler: Option<ID3D11SamplerState> = None;
    unsafe { device.CreateSamplerState(&linear_samp_desc, Some(&mut linear_sampler))? };
    let linear_sampler = linear_sampler.unwrap();

    let mut internal_w = ((WINDOW_W as f32) * cfg.render_scale).round().max(320.0) as u32;
    let mut internal_h = ((WINDOW_H as f32) * cfg.render_scale).round().max(180.0) as u32;
    let mut offscreen = unsafe { create_offscreen_target(&device, internal_w, internal_h)? };

    let start_time = Instant::now();
    let mut fps_timer = Instant::now();
    let mut frames_in_window: u32 = 0;
    let mut total_frames: u64 = 0;

    let mut msg = MSG::default();
    loop {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                if let Some(secs) = cfg.benchmark_secs {
                    let avg = total_frames as f64 / secs.max(0.1) as f64;
                    println!("BENCHMARK_AVG_FPS={avg:.1}");
                }
                return Ok(());
            }
            let _ = unsafe { TranslateMessage(&msg) };
            unsafe { DispatchMessageW(&msg) };
        }

        if unsafe { TOGGLE_REQUESTED } {
            unsafe { TOGGLE_REQUESTED = false };
            cfg.compressed = !cfg.compressed;
            cfg.render_scale = if cfg.compressed { 0.55 } else { 1.0 };
            cfg.cas_sharpen = cfg.compressed;
            internal_w = ((WINDOW_W as f32) * cfg.render_scale).round().max(320.0) as u32;
            internal_h = ((WINDOW_H as f32) * cfg.render_scale).round().max(180.0) as u32;
            offscreen = unsafe { create_offscreen_target(&device, internal_w, internal_h)? };
        }

        let elapsed = start_time.elapsed().as_secs_f32();
        if let Some(limit) = cfg.benchmark_secs
            && elapsed >= limit
        {
            let avg_fps = total_frames as f64 / elapsed as f64;
            let frame_ms = if avg_fps > 0.0 { 1000.0 / avg_fps } else { 0.0 };
            write_demo_stats(&cfg, internal_w, internal_h, avg_fps, frame_ms);
            println!(
                "BENCHMARK mode={} scale={:.2} res={}x{} avg_fps={:.1} frame_ms={:.2}",
                if cfg.compressed { "compressed" } else { "high" },
                cfg.render_scale,
                internal_w,
                internal_h,
                avg_fps,
                frame_ms
            );
            return Ok(());
        }

        // Pass 1: Render 3D scene (8x8 = 64 cubes) into offscreen low/native render target
        let clear_color = [0.043_f32, 0.059_f32, 0.094_f32, 1.0_f32];
        unsafe {
            context.ClearRenderTargetView(&offscreen.rtv, &clear_color);
            context.ClearDepthStencilView(&offscreen.dsv, D3D11_CLEAR_DEPTH.0 as u32, 1.0, 0);
            context.OMSetRenderTargets(Some(&[Some(offscreen.rtv.clone())]), &offscreen.dsv);
        }

        let internal_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: internal_w as f32,
            Height: internal_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            context.RSSetViewports(Some(&[internal_vp]));
            context.IASetInputLayout(&input_layout);
            let stride = size_of::<Vertex>() as u32;
            let offset = 0u32;
            context.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&stride), Some(&offset));
            context.IASetIndexBuffer(&ib, DXGI_FORMAT_R16_UINT, 0);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&scene_vs, None);
            context.PSSetShader(&scene_ps, None);
            context.VSSetConstantBuffers(0, Some(&[Some(cb_scene.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(cb_scene.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(albedo_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(scene_sampler.clone())]));
        }

        let view = mat_look_at_lh(
            [0.0, 5.2, -10.5],
            [0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
        );
        let proj = mat_perspective_lh(
            45.0_f32.to_radians(),
            internal_w as f32 / internal_h as f32,
            0.1,
            100.0,
        );
        let vp = mat_mul(view, proj);

        for gz in 0..8 {
            for gx in 0..8 {
                let px = (gx as f32 - 3.5) * 1.45;
                let pz = (gz as f32 - 3.5) * 1.45;
                let py = ((elapsed * 1.8) + (gx + gz) as f32 * 0.45).sin() * 0.35;
                let rot = mat_rotation_y(elapsed * 0.9 + (gx * 3 + gz) as f32 * 0.25);
                let model = mat_mul(rot, mat_translation(px, py, pz));
                let mvp = mat_mul(model, vp);

                let constants = SceneConstants {
                    mvp,
                    model,
                    light_dir: [-0.45, -0.8, 0.4, 0.0],
                    time: elapsed,
                    quality_mode: if cfg.compressed { 1.0 } else { 0.0 },
                    resolution_scale: cfg.render_scale,
                    pad: 0.0,
                };
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                unsafe {
                    context.Map(&cb_scene, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
                    core::ptr::copy_nonoverlapping(&constants, mapped.pData.cast::<SceneConstants>(), 1);
                    context.Unmap(&cb_scene, 0);
                    context.DrawIndexed(36, 0, 0);
                }
            }
        }

        // Pass 2: Fullscreen HLSL CAS Spatial Upscaler -> Swapchain Backbuffer
        let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
        unsafe {
            context.PSSetShaderResources(0, Some(&null_srv));
            context.OMSetRenderTargets(Some(&[Some(backbuffer_rtv.clone())]), None);
        }
        let display_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: WINDOW_W as f32,
            Height: WINDOW_H as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let upscale_consts = UpscaleConstants {
            texel_size: [1.0 / internal_w as f32, 1.0 / internal_h as f32],
            sharpness: cfg.sharpness,
            enable_sharpen: if cfg.cas_sharpen { 1.0 } else { 0.0 },
        };
        let mut mapped_up = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.Map(&cb_upscale, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_up))?;
            core::ptr::copy_nonoverlapping(
                &upscale_consts,
                mapped_up.pData.cast::<UpscaleConstants>(),
                1,
            );
            context.Unmap(&cb_upscale, 0);

            context.RSSetViewports(Some(&[display_vp]));
            context.IASetInputLayout(None);
            context.VSSetShader(&upscale_vs, None);
            context.PSSetShader(&upscale_ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(cb_upscale.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(offscreen.srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(linear_sampler.clone())]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&null_srv));
        }

        // Present with SyncInterval = 0 (unlocked framerate so FPS gains are visible immediately)
        unsafe { swap_chain.Present(0, Default::default()).ok()? };

        frames_in_window += 1;
        total_frames += 1;
        let fps_elapsed = fps_timer.elapsed();
        if fps_elapsed >= Duration::from_millis(500) {
            let last_fps = frames_in_window as f64 / fps_elapsed.as_secs_f64();
            let frame_ms = if last_fps > 0.0 { 1000.0 / last_fps } else { 0.0 };
            write_demo_stats(&cfg, internal_w, internal_h, last_fps, frame_ms);

            let mode_str = if cfg.compressed {
                "LOW-SPEC COMPRESSED + HLSL CAS"
            } else {
                "HIGH-SPEC NATIVE"
            };
            let title_str = format!(
                "LowSpecForge DX11 Demo | {mode_str} | Internal: {internal_w}x{internal_h} -> {WINDOW_W}x{WINDOW_H} | FPS: {last_fps:.1} ({frame_ms:.2} ms) | [SPACE] Toggle\0"
            );
            let title_w: Vec<u16> = title_str.encode_utf16().collect();
            let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(title_w.as_ptr())) };

            frames_in_window = 0;
            fps_timer = Instant::now();
        }
    }
}
