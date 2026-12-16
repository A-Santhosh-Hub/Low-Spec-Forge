#![allow(non_snake_case)]

use std::mem::zeroed;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject, DrawTextW, DT_LEFT, DT_SINGLELINE, EndPaint,
    FW_BOLD, FW_NORMAL, FillRect, FrameRect, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_TOPMOST, LWA_ALPHA, MSG,
    PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, TranslateMessage,
    WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::optimizer;

#[derive(Debug, Clone)]
pub struct HudConfig {
    pub visible: bool,
    pub target_exe: Option<String>,
}

static HUD_STATE: OnceLock<Arc<Mutex<HudConfig>>> = OnceLock::new();

fn hud_state() -> &'static Arc<Mutex<HudConfig>> {
    HUD_STATE.get_or_init(|| {
        Arc::new(Mutex::new(HudConfig {
            visible: true,
            target_exe: None,
        }))
    })
}

pub fn update_hud_target(visible: bool, target_exe: Option<String>) {
    if let Ok(mut guard) = hud_state().lock() {
        guard.visible = visible;
        guard.target_exe = target_exe;
    }
}

fn colorref_rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            let visible = hud_state()
                .lock()
                .map(|s| s.visible)
                .unwrap_or(true);
            if visible {
                let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )
                };
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            } else {
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };

            let target_exe = hud_state()
                .lock()
                .ok()
                .and_then(|s| s.target_exe.clone());
            let telemetry = optimizer::read_telemetry(target_exe.as_deref());

            let proxy_fps = telemetry
                .proxy_stats
                .as_ref()
                .and_then(|v| v.get("fps"))
                .and_then(|v| v.as_f64())
                .filter(|&f| f > 0.0);
            let demo_fps = telemetry
                .demo_stats
                .as_ref()
                .and_then(|v| v.get("fps"))
                .and_then(|v| v.as_f64())
                .filter(|&f| f > 0.0);
            let fps = proxy_fps.or(demo_fps).unwrap_or(0.0);

            let frame_ms = telemetry
                .proxy_stats
                .as_ref()
                .and_then(|v| v.get("frame_ms"))
                .and_then(|v| v.as_f64())
                .or_else(|| {
                    telemetry
                        .demo_stats
                        .as_ref()
                        .and_then(|v| v.get("frame_ms"))
                        .and_then(|v| v.as_f64())
                })
                .unwrap_or(0.0);

            let proxy_on = telemetry
                .proxy_stats
                .as_ref()
                .and_then(|v| v.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let render_res = telemetry
                .proxy_stats
                .as_ref()
                .and_then(|v| v.get("render_res"))
                .and_then(|v| v.as_str())
                .unwrap_or("--");
            let vram_mb = telemetry
                .proxy_stats
                .as_ref()
                .and_then(|v| v.get("estimated_texture_vram_mb"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);

            let full_rect = RECT {
                left: 0,
                top: 0,
                right: 325,
                bottom: 58,
            };
            let bg_brush = unsafe { CreateSolidBrush(colorref_rgb(10, 14, 22)) };
            let border_brush = unsafe { CreateSolidBrush(colorref_rgb(249, 115, 22)) };
            unsafe {
                FillRect(hdc, &full_rect, bg_brush);
                FrameRect(hdc, &full_rect, border_brush);
                let _ = SetBkMode(hdc, TRANSPARENT);
            }

            let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
            let big_font = unsafe {
                CreateFontW(
                    22,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    PCWSTR(face.as_ptr()),
                )
            };
            let small_font = unsafe {
                CreateFontW(
                    15,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    PCWSTR(face.as_ptr()),
                )
            };

            let fps_color = if fps >= 45.0 {
                colorref_rgb(34, 197, 94)
            } else if fps >= 28.0 {
                colorref_rgb(250, 204, 21)
            } else if fps > 0.0 {
                colorref_rgb(248, 113, 113)
            } else {
                colorref_rgb(148, 163, 184)
            };

            let line1 = if fps > 0.0 {
                format!("{fps:.1} FPS   ({frame_ms:.1} ms)")
            } else {
                "-- FPS   (Waiting for DX11 game)".to_string()
            };
            let line2 = format!(
                "{} | {} | VRAM: {:.0} MB",
                render_res,
                if proxy_on { "COMPRESSED" } else { "BASELINE" },
                vram_mb
            );

            let mut w1: Vec<u16> = line1.encode_utf16().collect();
            let mut w2: Vec<u16> = line2.encode_utf16().collect();
            let mut r1 = RECT {
                left: 10,
                top: 6,
                right: 318,
                bottom: 32,
            };
            let mut r2 = RECT {
                left: 10,
                top: 32,
                right: 318,
                bottom: 54,
            };

            unsafe {
                let old_font = SelectObject(hdc, big_font.into());
                SetTextColor(hdc, fps_color);
                DrawTextW(hdc, &mut w1, &mut r1, DT_LEFT | DT_SINGLELINE);

                SelectObject(hdc, small_font.into());
                SetTextColor(hdc, colorref_rgb(203, 213, 225));
                DrawTextW(hdc, &mut w2, &mut r2, DT_LEFT | DT_SINGLELINE);

                SelectObject(hdc, old_font);
                let _ = DeleteObject(big_font.into());
                let _ = DeleteObject(small_font.into());
                let _ = DeleteObject(bg_brush.into());
                let _ = DeleteObject(border_brush.into());
                let _ = EndPaint(hwnd, &ps);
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

pub fn spawn_hud_thread() {
    thread::spawn(|| {
        let Ok(hinstance) = (unsafe { GetModuleHandleW(None) }) else {
            return;
        };
        let class_name: Vec<u16> = "LowSpecForgeFpsHud\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hud_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..unsafe { zeroed() }
        };
        unsafe { RegisterClassW(&wc) };

        let title: Vec<u16> = "LowSpecForge FPS HUD\0".encode_utf16().collect();
        let ex_style = WS_EX_TOPMOST
            | WS_EX_TRANSPARENT
            | WS_EX_LAYERED
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE;

        let Ok(hwnd) = (unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                18,
                18,
                325,
                58,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        }) else {
            return;
        };

        let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 228, LWA_ALPHA) };
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        unsafe { SetTimer(Some(hwnd), 1, 250, None) };

        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() } {
            let _ = unsafe { TranslateMessage(&msg) };
            unsafe { DispatchMessageW(&msg) };
        }
    });
}
