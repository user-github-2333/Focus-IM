use super::*;
use client::{Client, Kind};
use std::collections::HashMap;
use windows::core::{w as ws, Interface, Result};
use windows::Win32::Graphics::{
    Direct2D::{Common::*, *},
    Direct3D::*,
    Direct3D11::*,
    DirectComposition::*,
    DirectWrite::*,
    Dxgi::{Common::*, *},
};
use windows_sys::Win32::UI::{
    Controls::{EM_SETLIMITTEXT, WM_MOUSELEAVE},
    Shell::{DefSubclassProc, SetWindowSubclass},
};

pub const LAUNCH: usize = 102;
pub const SCAN: usize = 103;
pub const MENU: usize = 104;
pub const NOTE: usize = 105;
pub const LOCATE: usize = 106;
pub const DOCK: usize = 107;
pub const POP: usize = 108;
pub const DOCK_ALL: usize = 109;
pub const TOGGLE_SIDE: usize = 111;
pub const FILTER_UNREAD: usize = 112;
pub const NEXT_UNREAD: usize = 113;
pub const MANAGE_WINDOWS: usize = 114;
pub const SHORTCUTS: usize = 115;
pub const WIN_MIN: usize = 116;
pub const WIN_MAX: usize = 117;
pub const WIN_CLOSE: usize = 118;
pub const PIN_FIRST: usize = 119;
pub const DIALOG_REFRESH: u32 = WM_APP + 20;

pub const MOVE: u32 = WM_APP + 3;
pub const SELECT: u32 = WM_APP + 4;
pub const QUERY_STATE: u32 = WM_APP + 10;
pub const QUERY_HIT_POINT: u32 = WM_APP + 11;
pub const QUERY_ITEM_CHAR: u32 = WM_APP + 12;

pub unsafe fn reduced_motion() -> bool {
    let mut anim = 1i32;
    if SystemParametersInfoW(
        0x1042, // SPI_GETCLIENTAREAANIMATION
        0,
        (&mut anim as *mut i32).cast(),
        0,
    ) != 0
    {
        anim == 0
    } else {
        false
    }
}

pub fn validate_note(original: &str, candidate: &str) -> std::result::Result<String, &'static str> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return Err("请填写账号备注");
    }
    let len16 = trimmed.encode_utf16().count();
    // 新备注按 16 个 UTF-16 单元校验；旧的长备注若未被改写则原值保留，不静默截断。
    if len16 > 16 && trimmed != original.trim() {
        return Err("备注最多 16 个字符");
    }
    Ok(trimmed.to_owned())
}

fn initial_edit_text(original: &str, display_name: &str) -> String {
    if original.is_empty() {
        display_name.to_owned()
    } else {
        original.to_owned()
    }
}

fn resolve_note(
    original: &str,
    display_name: &str,
    candidate: &str,
) -> std::result::Result<String, &'static str> {
    // 未自定义备注时回填展示名；若未改文字仅改色调/标识，继续跟随默认编号而非固化。
    if original.is_empty() && candidate.trim() == display_name {
        return Ok(String::new());
    }
    validate_note(original, candidate)
}

// 内嵌应用图标（原型本身为 PNG，来自 docs/ui-design/assets）；微信与 QQ 图标改由 Direct2D 原生矢量精确绘制原型 SVG。
const ICON_APP_PNG: &[u8] = include_bytes!("assets/focus-window.png");

// 官方品牌图标：飞书/Lark（App Store 官方图标）、润工作 3.0 与钉钉（客户端自带官方图标）。
const ICON_FEISHU_PNG: &[u8] = include_bytes!("assets/platform/feishu.png");
const ICON_RWORK_PNG: &[u8] = include_bytes!("assets/platform/rwork.png");
const ICON_DINGTALK_PNG: &[u8] = include_bytes!("assets/platform/dingtalk.png");

// 官方 docs/ui-design/assets/wechat.svg (viewBox 0 0 50 50)
const WECHAT_SVG_GREEN: &str = "M4.77,20.83c0,3.73,1.97,7.09,5.06,9.36,.25,.18,.41,.47,.41,.81,0,.11-.02,.21-.05,.32-.25,.93-.64,2.43-.66,2.5-.03,.12-.08,.24-.08,.36,0,.27,.22,.5,.49,.5,.11,0,.19-.04,.28-.09l3.21-1.88c.24-.14,.5-.23,.78-.23,.15,0,.29,.02,.43,.07,1.5,.44,3.11,.68,4.78,.68,8.09,0,14.65-5.54,14.65-12.38s-6.56-12.38-14.65-12.38S4.77,13.99,4.77,20.83";
const WECHAT_SVG_WHITE: &str = "M20.82,30.03c0,5.7,5.46,10.31,12.2,10.31,1.39,0,2.74-.2,3.98-.57,.11-.03,.23-.05,.36-.05,.23,0,.45,.07,.65,.19l2.67,1.56c.07,.04,.15,.08,.23,.08,.22,0,.41-.18,.41-.41,0-.1-.04-.2-.07-.3-.02-.06-.34-1.3-.55-2.08-.02-.09-.04-.17-.04-.26,0-.28,.13-.52,.34-.67,2.57-1.89,4.22-4.69,4.22-7.79,0-5.7-5.46-10.31-12.2-10.31s-12.2,4.62-12.2,10.31";
const WECHAT_SVG_EYES_GRAY: &str = "M35.59,26.88c0,.92,.73,1.66,1.63,1.66s1.63-.74,1.63-1.66-.73-1.66-1.63-1.66-1.63,.74-1.63,1.66M27.43,26.88c0,.92,.73,1.66,1.63,1.66s1.63-.74,1.63-1.66-.73-1.66-1.63-1.66-1.63,.74-1.63,1.66";
const WECHAT_SVG_EYES_GREEN: &str = "M16.48,16.85c0,1.1-.88,1.99-1.96,1.99s-1.96-.89-1.96-1.99,.88-1.99,1.96-1.99,1.96,.89,1.96,1.99M26.28,16.85c0,1.1-.88,1.99-1.96,1.99s-1.96-.89-1.96-1.99,.88-1.99,1.96-1.99,1.96,.89,1.96,1.99";

// 官方 docs/ui-design/assets/qq.svg (viewBox 0 0 50 50)
const QQ_SVG_LAYERS: &[(u32, &str)] = &[
    (0xFAAB07, "M25,43.86c-3.36,0-6.45-1.13-8.44-2.81-1.01,.3-2.3,.79-3.12,1.39-.7,.51-.61,1.04-.48,1.25,.55,.93,9.47,.59,12.04,.3v-.14Zm0,0c3.36,0,6.45-1.13,8.44-2.81,1.01,.3,2.3,.79,3.12,1.39,.7,.51,.61,1.04,.48,1.25-.55,.93-9.47,.59-12.04,.3v-.14Z"),
    (0x000000, "M25.02,23.7c5.55-.04,10.01-1.11,11.52-1.53,.36-.1,.55-.27,.55-.27,0-.05,.02-.9,.02-1.34,0-7.42-3.5-14.87-12.11-14.87-8.61,0-12.11,7.45-12.11,14.87,0,.44,.02,1.29,.02,1.34,0,0,.16,.17,.44,.25,1.39,.39,5.93,1.52,11.62,1.56h.04Zm15.09,6.18c-.34-1.11-.81-2.4-1.29-3.64,0,0-.27-.03-.41,0-4.27,1.24-9.45,2.03-13.39,1.98h-.04c-3.92,.05-9.06-.73-13.32-1.96-.16-.05-.48-.03-.48-.03-.48,1.24-.95,2.53-1.29,3.64-1.64,5.28-1.11,7.47-.71,7.52,.87,.11,3.38-3.98,3.38-3.98,0,4.15,3.75,10.52,12.32,10.58h.23c8.58-.06,12.32-6.43,12.32-10.58,0,0,2.51,4.08,3.38,3.98,.4-.05,.94-2.24-.71-7.52"),
    (0xFFFFFF, "M21.94,16.65c-1.17,.05-2.17-1.28-2.23-2.97-.06-1.69,.83-3.11,2-3.16,1.17-.05,2.16,1.28,2.23,2.97,.06,1.69-.83,3.11-2,3.16m8.36-2.97c-.06,1.69-1.06,3.02-2.23,2.97-1.17-.05-2.06-1.47-2-3.16,.06-1.69,1.06-3.02,2.23-2.97,1.17,.05,2.06,1.47,2,3.16"),
    (0xFAAB07, "M32.37,19.04c-.31-.69-3.46-1.46-7.35-1.46h-.04c-3.89,0-7.03,.77-7.35,1.46-.01,.03-.02,.06-.02,.1,0,.05,.02,.09,.04,.13,.26,.38,3.75,2.28,7.33,2.28h.04c3.57,0,7.06-1.89,7.33-2.28,.03-.04,.04-.09,.04-.13,0-.03,0-.07-.02-.1"),
    (0x000000, "M23.37,13.7c.05,.67-.31,1.26-.82,1.33-.51,.06-.96-.42-1.01-1.09-.05-.67,.31-1.26,.82-1.33,.51-.07,.96,.42,1.01,1.09m3.21,.22c.1-.18,.81-1.16,2.26-.8,.38,.09,.56,.23,.6,.28,.06,.08,.07,.19,.01,.35-.11,.3-.34,.29-.47,.23-.08-.04-1.1-.71-2.03,.29-.06,.07-.18,.09-.29,.01-.11-.08-.15-.25-.09-.37"),
    (0xFFFFFF, "M25.02,27.99h-.04c-2.68,.03-5.94-.32-9.09-.94-.27,1.56-.43,3.52-.29,5.86,.35,5.92,3.87,9.63,9.29,9.69h.22c5.42-.05,8.94-3.77,9.29-9.69,.14-2.34-.02-4.3-.29-5.87-3.15,.62-6.4,.98-9.09,.94"),
    (0xEB1923, "M17.38,27.49v5.82s2.67,.54,5.34,.17v-5.37c-1.69-.1-3.52-.31-5.34-.62"),
    (0xEB1923, "M37.09,21.9s-5.19,1.64-12.07,1.68h-.04c-6.87-.05-12.05-1.68-12.07-1.68l-1.74,4.34c4.35,1.31,9.73,2.15,13.8,2.11h.04c4.07,.05,9.46-.8,13.8-2.11l-1.74-4.34Z"),
];

macro_rules! pt2 {
    ($x:expr, $y:expr) => {{
        let mut p = D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

// 极简标准 SVG Path `d` 解析器，支持官方平台图标全部指令 (M/m/L/l/H/h/V/v/C/c/S/s/Z/z)。
unsafe fn build_svg_geometry(factory: &ID2D1Factory, d: &str) -> Result<ID2D1PathGeometry> {
    let geom = factory.CreatePathGeometry()?;
    let sink = geom.Open()?;
    let bytes = d.as_bytes();
    let mut i = 0usize;
    let skip_sep = |i: &mut usize| {
        while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == b',') {
            *i += 1;
        }
    };
    let read_num = |i: &mut usize| -> Option<f32> {
        skip_sep(i);
        let start = *i;
        if *i < bytes.len() && (bytes[*i] == b'+' || bytes[*i] == b'-') {
            *i += 1;
        }
        let mut digits = false;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            digits = true;
            *i += 1;
        }
        if *i < bytes.len() && bytes[*i] == b'.' {
            *i += 1;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                digits = true;
                *i += 1;
            }
        }
        if !digits {
            *i = start;
            return None;
        }
        d[start..*i].parse::<f32>().ok()
    };

    let mut cmd = 0u8;
    let mut prev_cmd = 0u8;
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    let (mut last_cp2x, mut last_cp2y) = (0.0f32, 0.0f32);
    let mut open = false;

    loop {
        skip_sep(&mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        } else if cmd == 0 {
            break;
        }
        match cmd {
            b'M' | b'm' => {
                let Some(x) = read_num(&mut i) else { break };
                let Some(y) = read_num(&mut i) else { break };
                if open {
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                }
                if cmd == b'm' {
                    cx += x;
                    cy += y;
                } else {
                    cx = x;
                    cy = y;
                }
                sx = cx;
                sy = cy;
                sink.BeginFigure(pt2!(cx, cy), D2D1_FIGURE_BEGIN_FILLED);
                open = true;
                prev_cmd = cmd;
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let Some(x) = read_num(&mut i) else { break };
                let Some(y) = read_num(&mut i) else { break };
                if cmd == b'l' {
                    cx += x;
                    cy += y;
                } else {
                    cx = x;
                    cy = y;
                }
                sink.AddLine(pt2!(cx, cy));
                prev_cmd = cmd;
            }
            b'H' | b'h' => {
                let Some(x) = read_num(&mut i) else { break };
                cx = if cmd == b'h' { cx + x } else { x };
                sink.AddLine(pt2!(cx, cy));
                prev_cmd = cmd;
            }
            b'V' | b'v' => {
                let Some(y) = read_num(&mut i) else { break };
                cy = if cmd == b'v' { cy + y } else { y };
                sink.AddLine(pt2!(cx, cy));
                prev_cmd = cmd;
            }
            b'C' | b'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                ) else {
                    break;
                };
                let (ax1, ay1, ax2, ay2, ax, ay) = if cmd == b'c' {
                    (cx + x1, cy + y1, cx + x2, cy + y2, cx + x, cy + y)
                } else {
                    (x1, y1, x2, y2, x, y)
                };
                sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1: pt2!(ax1, ay1),
                    point2: pt2!(ax2, ay2),
                    point3: pt2!(ax, ay),
                });
                last_cp2x = ax2;
                last_cp2y = ay2;
                cx = ax;
                cy = ay;
                prev_cmd = cmd;
            }
            b'S' | b's' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                ) else {
                    break;
                };
                let (ax1, ay1) = if matches!(prev_cmd, b'C' | b'c' | b'S' | b's') {
                    (2.0 * cx - last_cp2x, 2.0 * cy - last_cp2y)
                } else {
                    (cx, cy)
                };
                let (ax2, ay2, ax, ay) = if cmd == b's' {
                    (cx + x2, cy + y2, cx + x, cy + y)
                } else {
                    (x2, y2, x, y)
                };
                sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1: pt2!(ax1, ay1),
                    point2: pt2!(ax2, ay2),
                    point3: pt2!(ax, ay),
                });
                last_cp2x = ax2;
                last_cp2y = ay2;
                cx = ax;
                cy = ay;
                prev_cmd = cmd;
            }
            b'Z' | b'z' => {
                if open {
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    open = false;
                }
                cx = sx;
                cy = sy;
                prev_cmd = cmd;
                cmd = 0;
            }
            _ => break,
        }
    }
    if open {
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    }
    sink.Close()?;
    Ok(geom)
}

struct PlatformVectors {
    wx_green: ID2D1PathGeometry,
    wx_white: ID2D1PathGeometry,
    wx_eyes_gray: ID2D1PathGeometry,
    wx_eyes_green: ID2D1PathGeometry,
    qq_layers: Vec<(u32, ID2D1PathGeometry)>,
}

struct PlatformGradients {
    wx_green: ID2D1LinearGradientBrush,
    wx_white: ID2D1LinearGradientBrush,
}

unsafe fn build_platform_vectors(factory: &ID2D1Factory) -> Option<PlatformVectors> {
    let wx_green = build_svg_geometry(factory, WECHAT_SVG_GREEN).ok()?;
    let wx_white = build_svg_geometry(factory, WECHAT_SVG_WHITE).ok()?;
    let wx_eyes_gray = build_svg_geometry(factory, WECHAT_SVG_EYES_GRAY).ok()?;
    let wx_eyes_green = build_svg_geometry(factory, WECHAT_SVG_EYES_GREEN).ok()?;
    let mut qq_layers = Vec::with_capacity(QQ_SVG_LAYERS.len());
    for &(rgb, d) in QQ_SVG_LAYERS {
        qq_layers.push((rgb, build_svg_geometry(factory, d).ok()?));
    }
    Some(PlatformVectors {
        wx_green,
        wx_white,
        wx_eyes_gray,
        wx_eyes_green,
        qq_layers,
    })
}

unsafe fn build_platform_gradients(dc: &ID2D1RenderTarget) -> Option<PlatformGradients> {
    let green_stops = [
        D2D1_GRADIENT_STOP { position: 0.06, color: color(0x05CD66) },
        D2D1_GRADIENT_STOP { position: 0.22, color: color(0x0DD068) },
        D2D1_GRADIENT_STOP { position: 0.48, color: color(0x26DA6F) },
        D2D1_GRADIENT_STOP { position: 0.81, color: color(0x4DEA7A) },
        D2D1_GRADIENT_STOP { position: 0.95, color: color(0x61F380) },
    ];
    let green_col = dc
        .CreateGradientStopCollection(&green_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        .ok()?;
    let wx_green = dc
        .CreateLinearGradientBrush(
            &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: pt2!(19.42, 34.67),
                endPoint: pt2!(19.42, 8.45),
            },
            None,
            &green_col,
        )
        .ok()?;
    let white_stops = [
        D2D1_GRADIENT_STOP { position: 0.08, color: color(0xD9D9D9) },
        D2D1_GRADIENT_STOP { position: 1.0, color: color(0xF0F0F0) },
    ];
    let white_col = dc
        .CreateGradientStopCollection(&white_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        .ok()?;
    let wx_white = dc
        .CreateLinearGradientBrush(
            &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: pt2!(33.03, 41.55),
                endPoint: pt2!(33.03, 19.71),
            },
            None,
            &white_col,
        )
        .ok()?;
    Some(PlatformGradients { wx_green, wx_white })
}

struct GdiplusApi {
    create_from_file: unsafe extern "system" fn(*const u16, *mut *mut std::ffi::c_void) -> i32,
    create_from_stream: unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut std::ffi::c_void) -> i32,
    get_w: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32,
    get_h: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32,
    lock_bits: unsafe extern "system" fn(*mut std::ffi::c_void, *const RectI, u32, i32, *mut BitmapData) -> i32,
    unlock_bits: unsafe extern "system" fn(*mut std::ffi::c_void, *mut BitmapData) -> i32,
    dispose: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32,
    mem_stream: Option<unsafe extern "system" fn(*const u8, u32) -> *mut std::ffi::c_void>,
}

#[repr(C)]
struct GdiplusStartupInput {
    version: u32,
    debug_cb: usize,
    suppress_bg: i32,
    suppress_codecs: i32,
}
#[repr(C)]
struct RectI {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}
#[repr(C)]
struct BitmapData {
    width: u32,
    height: u32,
    stride: i32,
    pixel_format: i32,
    scan0: *mut u8,
    reserved: usize,
}

unsafe fn gdiplus_api() -> Option<&'static GdiplusApi> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    type FnStartup = unsafe extern "system" fn(*mut usize, *const GdiplusStartupInput, *mut std::ffi::c_void) -> i32;
    static INIT: std::sync::OnceLock<Option<GdiplusApi>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let lib = LoadLibraryW(w!("gdiplus.dll"));
        if lib.is_null() {
            return None;
        }
        let startup: FnStartup = std::mem::transmute(GetProcAddress(lib, b"GdiplusStartup\0".as_ptr())?);
        let mut token = 0usize;
        let input = GdiplusStartupInput {
            version: 1,
            debug_cb: 0,
            suppress_bg: 0,
            suppress_codecs: 0,
        };
        if startup(&mut token, &input, null_mut()) != 0 {
            return None;
        }
        let shlwapi = LoadLibraryW(w!("shlwapi.dll"));
        let mem_stream = if !shlwapi.is_null() {
            GetProcAddress(shlwapi, b"SHCreateMemStream\0".as_ptr()).map(|f| std::mem::transmute(f))
        } else {
            None
        };
        Some(GdiplusApi {
            create_from_file: std::mem::transmute(GetProcAddress(lib, b"GdipCreateBitmapFromFile\0".as_ptr())?),
            create_from_stream: std::mem::transmute(GetProcAddress(lib, b"GdipCreateBitmapFromStream\0".as_ptr())?),
            get_w: std::mem::transmute(GetProcAddress(lib, b"GdipGetImageWidth\0".as_ptr())?),
            get_h: std::mem::transmute(GetProcAddress(lib, b"GdipGetImageHeight\0".as_ptr())?),
            lock_bits: std::mem::transmute(GetProcAddress(lib, b"GdipBitmapLockBits\0".as_ptr())?),
            unlock_bits: std::mem::transmute(GetProcAddress(lib, b"GdipBitmapUnlockBits\0".as_ptr())?),
            dispose: std::mem::transmute(GetProcAddress(lib, b"GdipDisposeImage\0".as_ptr())?),
            mem_stream,
        })
    })
    .as_ref()
}

unsafe fn decode_png_premul(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let api = gdiplus_api()?;
    let mem_stream = api.mem_stream?;
    let stream = mem_stream(png.as_ptr(), png.len() as u32);
    if stream.is_null() {
        return None;
    }
    let mut img = null_mut();
    let st = (api.create_from_stream)(stream, &mut img);
    // 释放 COM IStream (vtable slot 2 = Release)
    let vtbl = *(stream as *const *const usize);
    let release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
    release(stream);
    if st != 0 || img.is_null() {
        return None;
    }
    let (mut sw, mut sh) = (0u32, 0u32);
    if (api.get_w)(img, &mut sw) != 0 || (api.get_h)(img, &mut sh) != 0 || sw == 0 || sh == 0 {
        (api.dispose)(img);
        return None;
    }
    let mut data = BitmapData {
        width: 0,
        height: 0,
        stride: 0,
        pixel_format: 0,
        scan0: null_mut(),
        reserved: 0,
    };
    let rect = RectI { x: 0, y: 0, w: sw as i32, h: sh as i32 };
    if (api.lock_bits)(img, &rect, 1, 0x0026_200A, &mut data) != 0 || data.scan0.is_null() {
        (api.dispose)(img);
        return None;
    }
    let mut out = vec![0u8; (sw * sh * 4) as usize];
    for y in 0..sh as usize {
        let row = if data.stride >= 0 {
            data.scan0.add(y * data.stride as usize)
        } else {
            data.scan0.sub(y * (-data.stride) as usize)
        };
        for x in 0..sw as usize {
            let px = row.add(x * 4);
            let a = *px.add(3) as u32;
            let dst = (y * sw as usize + x) * 4;
            out[dst] = ((*px as u32 * a + 127) / 255) as u8;
            out[dst + 1] = ((*px.add(1) as u32 * a + 127) / 255) as u8;
            out[dst + 2] = ((*px.add(2) as u32 * a + 127) / 255) as u8;
            out[dst + 3] = a as u8;
        }
    }
    (api.unlock_bits)(img, &mut data);
    (api.dispose)(img);
    Some((sw, sh, out))
}

unsafe fn cached_app_icon() -> Option<&'static (u32, u32, Vec<u8>)> {
    static ICON: std::sync::OnceLock<Option<(u32, u32, Vec<u8>)>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| decode_png_premul(ICON_APP_PNG)).as_ref()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PlatformIcon {
    Feishu,
    Rwork,
    DingTalk,
}

impl PlatformIcon {
    fn for_badge(kind: Kind, label: &str) -> Option<Self> {
        match kind {
            Kind::Feishu if label == "润工作" => Some(Self::Rwork),
            Kind::Feishu => Some(Self::Feishu),
            Kind::DingTalk => Some(Self::DingTalk),
            _ => None,
        }
    }
}

unsafe fn cached_platform_icon(icon: PlatformIcon) -> Option<&'static (u32, u32, Vec<u8>)> {
    static FEISHU: std::sync::OnceLock<Option<(u32, u32, Vec<u8>)>> = std::sync::OnceLock::new();
    static RWORK: std::sync::OnceLock<Option<(u32, u32, Vec<u8>)>> = std::sync::OnceLock::new();
    static DINGTALK: std::sync::OnceLock<Option<(u32, u32, Vec<u8>)>> = std::sync::OnceLock::new();
    match icon {
        PlatformIcon::Feishu => FEISHU.get_or_init(|| decode_png_premul(ICON_FEISHU_PNG)).as_ref(),
        PlatformIcon::Rwork => RWORK.get_or_init(|| decode_png_premul(ICON_RWORK_PNG)).as_ref(),
        PlatformIcon::DingTalk => DINGTALK
            .get_or_init(|| decode_png_premul(ICON_DINGTALK_PNG))
            .as_ref(),
    }
}

// 精确面积加权盒滤波（Area-Averaging Box Filter）降采样 Premultiplied BGRA，
// 彻底消除 Direct2D 1.0 LINEAR 在 >2x 缩小（如 128px -> 36px/17px）时的走样锯齿与过度锐化。
fn downsample_premul(src: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<u8> {
    let (sw_f, sh_f, tw_f, th_f) = (sw as f32, sh as f32, tw as f32, th as f32);
    let scale_x = sw_f / tw_f;
    let scale_y = sh_f / th_f;
    let mut out = vec![0u8; (tw * th * 4) as usize];
    for ty in 0..th {
        let sy0 = ty as f32 * scale_y;
        let sy1 = ((ty + 1) as f32 * scale_y).min(sh_f);
        let iy0 = sy0.floor() as u32;
        let iy1 = (sy1.ceil() as u32).min(sh);
        for tx in 0..tw {
            let sx0 = tx as f32 * scale_x;
            let sx1 = ((tx + 1) as f32 * scale_x).min(sw_f);
            let ix0 = sx0.floor() as u32;
            let ix1 = (sx1.ceil() as u32).min(sw);
            let mut sum = [0.0f32; 4];
            let mut area = 0.0f32;
            for sy in iy0..iy1 {
                let wy = ((sy + 1) as f32).min(sy1) - (sy as f32).max(sy0);
                if wy <= 0.0 {
                    continue;
                }
                let row = (sy * sw) as usize;
                for sx in ix0..ix1 {
                    let wx = ((sx + 1) as f32).min(sx1) - (sx as f32).max(sx0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let w = wx * wy;
                    let p = (row + sx as usize) * 4;
                    sum[0] += src[p] as f32 * w;
                    sum[1] += src[p + 1] as f32 * w;
                    sum[2] += src[p + 2] as f32 * w;
                    sum[3] += src[p + 3] as f32 * w;
                    area += w;
                }
            }
            if area > 0.0 {
                let dst = ((ty * tw + tx) * 4) as usize;
                out[dst] = (sum[0] / area).round().clamp(0.0, 255.0) as u8;
                out[dst + 1] = (sum[1] / area).round().clamp(0.0, 255.0) as u8;
                out[dst + 2] = (sum[2] / area).round().clamp(0.0, 255.0) as u8;
                out[dst + 3] = (sum[3] / area).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

// 通过系统自带 gdiplus.dll 动态加载解码本地图片（零外部 crate 依赖，绝不截取客户端画面），
// 居中裁剪方形缩放为 80×80 并做圆形抗锯齿 alpha 预乘，输出 BGRA 字节供 Direct2D CreateBitmap 使用。
unsafe fn load_circular_avatar_bgra(path: &str, out_dim: u32) -> Option<Vec<u8>> {
    let api = gdiplus_api()?;
    let wpath = wide(path);
    let mut img = null_mut();
    if (api.create_from_file)(wpath.as_ptr(), &mut img) != 0 || img.is_null() {
        return None;
    }
    let (mut sw, mut sh) = (0u32, 0u32);
    if (api.get_w)(img, &mut sw) != 0 || (api.get_h)(img, &mut sh) != 0 || sw == 0 || sh == 0 || sw > 8192 || sh > 8192 {
        (api.dispose)(img);
        return None;
    }
    let mut data = BitmapData {
        width: 0,
        height: 0,
        stride: 0,
        pixel_format: 0,
        scan0: null_mut(),
        reserved: 0,
    };
    let rect = RectI { x: 0, y: 0, w: sw as i32, h: sh as i32 };
    // PixelFormat32bppARGB = 0x26200A
    if (api.lock_bits)(img, &rect, 1 /* Read */, 0x0026_200A, &mut data) != 0 || data.scan0.is_null() {
        (api.dispose)(img);
        return None;
    }
    let side = sw.min(sh) as usize;
    let ox = (sw as usize - side) / 2;
    let oy = (sh as usize - side) / 2;
    let mut sq = vec![0u8; side * side * 4];
    for y in 0..side {
        let row = if data.stride >= 0 {
            data.scan0.add((oy + y) * data.stride as usize)
        } else {
            data.scan0.sub((oy + y) * (-data.stride) as usize)
        };
        for x in 0..side {
            let px = row.add((ox + x) * 4);
            let a = *px.add(3) as u32;
            let dst = (y * side + x) * 4;
            sq[dst] = ((*px as u32 * a + 127) / 255) as u8;
            sq[dst + 1] = ((*px.add(1) as u32 * a + 127) / 255) as u8;
            sq[dst + 2] = ((*px.add(2) as u32 * a + 127) / 255) as u8;
            sq[dst + 3] = a as u8;
        }
    }
    (api.unlock_bits)(img, &mut data);
    (api.dispose)(img);
    let mut out = downsample_premul(&sq, side as u32, side as u32, out_dim, out_dim);
    let d = out_dim as usize;
    let center = out_dim as f32 * 0.5;
    let radius = center - 0.5;
    for y in 0..d {
        for x in 0..d {
            let dist = (x as f32 + 0.5 - center).hypot(y as f32 + 0.5 - center);
            let mask = (radius - dist + 0.5).clamp(0.0, 1.0);
            let dst = (y * d + x) * 4;
            if mask <= 0.0 {
                out[dst..dst + 4].fill(0);
            } else if mask < 1.0 {
                out[dst] = (out[dst] as f32 * mask).round() as u8;
                out[dst + 1] = (out[dst + 1] as f32 * mask).round() as u8;
                out[dst + 2] = (out[dst + 2] as f32 * mask).round() as u8;
                out[dst + 3] = (out[dst + 3] as f32 * mask).round() as u8;
            }
        }
    }
    Some(out)
}

pub const SIDE_COLLAPSED: i32 = 88;
pub const SIDE_OPEN: i32 = 216;
pub const MIN_CLIENT_W: i32 = 696;
pub const MIN_HOST_H: i32 = 560;

pub const TONES: [u32; 6] = [0x137956, 0x4764AA, 0xA75C3F, 0x9367AD, 0xA03963, 0x3D5363];

const D2DERR_RECREATE_TARGET: windows::core::HRESULT = windows::core::HRESULT(0x8899000Cu32 as i32);

pub fn side_width(collapsed: bool) -> i32 {
    if collapsed {
        SIDE_COLLAPSED
    } else {
        SIDE_OPEN
    }
}

pub fn min_host_width(collapsed: bool) -> i32 {
    MIN_CLIENT_W + side_width(collapsed)
}

pub fn item_height(collapsed: bool) -> i32 {
    if collapsed {
        56
    } else {
        60
    }
}

pub fn scale(n: i32, dpi: i32) -> i32 {
    (n * dpi + 48) / 96
}

pub fn colorref(rgb: u32) -> u32 {
    (rgb & 0xff00) | (rgb >> 16) | ((rgb & 0xff) << 16)
}

pub unsafe fn rect(w: HWND) -> RECT {
    let mut r = RECT::default();
    GetClientRect(w, &mut r);
    r
}

pub unsafe fn embed_area(host: HWND, collapsed: bool) -> RECT {
    let r = rect(host);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    RECT {
        left: scale(side_width(collapsed), dpi),
        top: 0,
        right: r.right,
        bottom: r.bottom,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Hit {
    #[default]
    None,
    Caption,
    Fold,
    Account(usize),
    NoUnreadReset,
    Add,
    Scenarios,
    Filter,
    NextUnread,
    Settings,
    WinMin,
    WinMax,
    WinClose,
    HeroPrimary,
    HeroSecondary,
    HeroLink,
}

#[derive(Clone)]
pub struct ItemView {
    pub id: u64,
    pub kind: Kind,
    // 实际客户端品牌（润工作/飞书/Lark），空态与托盘弹层不能退回 kind.label()。
    pub label: &'static str,
    pub tint: u32,
    pub badge_mode: desktop::BadgeMode,
    pub avatar_path: Option<String>,
    pub account_avatar: Option<std::sync::Arc<client::Avatar>>,
    #[allow(dead_code)]
    pub pid: u32,
    pub name: String,
    pub status: String,
    pub badge_text: String,
    pub embedded: bool,
    pub failed: Option<String>,
    pub needs_elevation: bool,
    pub account_failure: Option<&'static str>,
    pub unread: bool,
    pub count: u32,
}

impl ItemView {
    pub fn effective_count(&self) -> u32 {
        if self.count > 0 {
            self.count
        } else if self.unread {
            1
        } else {
            0
        }
    }
}

fn note_initial(note: &str) -> String {
    match note.trim().chars().next() {
        Some(ch) if ch.is_ascii_lowercase() => ch.to_ascii_uppercase().to_string(),
        Some(ch) => ch.to_string(),
        None => String::new(),
    }
}

impl From<&Client> for ItemView {
    fn from(c: &Client) -> Self {
        let initial = note_initial(&c.note);
        let badge_text = if !initial.is_empty() {
            initial
        } else {
            match c.kind {
                Kind::Qq => format!("Q{}", c.number),
                Kind::WeChat => format!("{:02}", c.number),
                Kind::DingTalk => format!("D{}", c.number),
                // 飞书系按实际品牌区分编号前缀：润工作 R、Lark L、飞书 F。
                Kind::Feishu => match c.label {
                    "润工作" => format!("R{}", c.number),
                    "Lark" => format!("L{}", c.number),
                    _ => format!("F{}", c.number),
                },
            }
        };
        let state = if c.embedded.is_some() {
            "已接入"
        } else if c.failed.is_some() {
            "接入失败"
        } else {
            "独立窗口"
        };
        let tone_idx = c.tone.unwrap_or_else(|| c.number.saturating_sub(1)) % TONES.len();
        let account_failure = if c.account.is_none()
            && c.account_probes >= client::ACCOUNT_AUTO_PROBES
        {
            Some(c.account_failure.unwrap_or(client::ACCOUNT_FAIL_EXHAUSTED))
        } else {
            None
        };
        Self {
            id: c.id,
            kind: c.kind,
            label: c.label,
            tint: TONES[tone_idx],
            badge_mode: c.badge_mode,
            avatar_path: c.avatar_path.clone(),
            account_avatar: c.account_avatar.clone(),
            pid: c.pid,
            name: c.name(),
            status: format!("{} · {state}", c.label),
            badge_text,
            embedded: c.embedded.is_some(),
            failed: c.failed.clone(),
            needs_elevation: c.needs_elevation,
            account_failure,
            unread: c.unread(),
            count: c.unread_count(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Layout {
    pub dpi: i32,
    pub w_dip: f32,
    pub h_dip: f32,
    pub side_px: i32,
    pub embed: RECT,
    pub rail: [f32; 4],
    pub rail_radius: f32,
    pub fold_btn: [f32; 4],
    pub rail_title: [f32; 4],
    pub account_clip: [f32; 4],
    pub account_rows: Vec<[f32; 4]>,
    pub no_unread_btn: Option<[f32; 4]>,
    pub add_btn: [f32; 4],
    pub scenarios_btn: [f32; 4],
    pub filter_btn: [f32; 4],
    pub next_btn: [f32; 4],
    pub divider_y: f32,
    pub settings_btn: [f32; 4],
    pub max_scroll: f32,
    pub show_vacant: bool,
    pub win_min: [f32; 4],
    pub win_max: [f32; 4],
    pub win_close: [f32; 4],
    pub hero_primary: Option<[f32; 4]>,
    pub hero_secondary: Option<[f32; 4]>,
    pub hero_link: Option<[f32; 4]>,
}

fn contains(r: [f32; 4], x: f32, y: f32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

pub fn dip_to_px_rect(r: [f32; 4], dpi: i32) -> RECT {
    let f = dpi as f32 / 96.0;
    RECT {
        left: (r[0] * f).round() as i32,
        top: (r[1] * f).round() as i32,
        right: ((r[0] + r[2]) * f).round() as i32,
        bottom: ((r[1] + r[3]) * f).round() as i32,
    }
}

pub fn compute_layout(
    client_w: i32,
    client_h: i32,
    dpi: i32,
    collapsed: bool,
    visible_count: usize,
    only_unread: bool,
    current_state: Option<(bool, usize)>, // None = empty, Some((embedded, pending_free))
    scroll_y: f32,
) -> Layout {
    let dpi = dpi.max(96);
    let side_px = scale(side_width(collapsed), dpi);
    let w_dip = client_w as f32 * 96.0 / dpi as f32;
    let h_dip = client_h as f32 * 96.0 / dpi as f32;
    let rail_w = if collapsed { 64.0 } else { 192.0 };
    let rail = [12.0, 12.0, rail_w, (h_dip - 24.0).max(160.0)];
    let rail_radius = if collapsed { 32.0 } else { 24.0 };
    let top_h = if h_dip < 480.0 { 44.0 } else { 64.0 };
    let fold_btn = if collapsed {
        [rail[0] + (rail_w - 40.0) / 2.0, rail[1] + (top_h - 40.0) / 2.0, 40.0, 40.0]
    } else {
        [rail[0] + rail_w - 10.0 - 40.0, rail[1] + (top_h - 40.0) / 2.0, 40.0, 40.0]
    };
    let rail_title = [rail[0] + 20.0, rail[1], rail_w - 72.0, top_h];

    let compact_h = h_dip < 520.0;
    let bot_gap = if compact_h { 2.0 } else { 6.0 };
    let bot_pad_top = if compact_h { 4.0 } else { 10.0 };
    let bot_pad_end = if compact_h { 8.0 } else { 14.0 };
    let btn_h = 40.0;
    let div_h = 9.0;
    let bot_total = bot_pad_top + btn_h * 4.0 + bot_gap * 4.0 + div_h + bot_pad_end;
    let bot_top = (rail[1] + rail[3] - bot_total).max(rail[1] + top_h + 56.0);

    let bot_btn = |y: f32| -> [f32; 4] {
        if collapsed {
            [rail[0] + (rail_w - 40.0) / 2.0, y, 40.0, btn_h]
        } else {
            [rail[0] + 8.0, y, rail_w - 16.0, btn_h]
        }
    };
    let scenarios_y = bot_top + bot_pad_top;
    let filter_y = scenarios_y + btn_h + bot_gap;
    let next_y = filter_y + btn_h + bot_gap;
    let divider_y = next_y + btn_h + bot_gap + 4.0;
    let settings_y = divider_y + 5.0 + bot_gap;

    let account_clip = [rail[0], rail[1] + top_h, rail_w, (bot_top - (rail[1] + top_h)).max(0.0)];
    let row_h = item_height(collapsed) as f32;
    let row_gap = if h_dip < 620.0 { 4.0 } else { 8.0 };

    let mut content_h = 0.0f32;
    if visible_count == 0 && only_unread {
        content_h += 72.0;
    } else if visible_count > 0 {
        content_h += visible_count as f32 * row_h + (visible_count.saturating_sub(1)) as f32 * row_gap;
    }
    let add_gap = if content_h > 0.0 { 8.0 } else { 0.0 };
    let add_y_unscrolled = content_h + add_gap;
    let total_content = add_y_unscrolled + row_h + 8.0;
    let max_scroll = (total_content - account_clip[3]).max(0.0);
    let scroll = scroll_y.clamp(0.0, max_scroll);

    let mut account_rows = Vec::with_capacity(visible_count);
    for i in 0..visible_count {
        let y = account_clip[1] + i as f32 * (row_h + row_gap) - scroll;
        account_rows.push([rail[0], y, rail_w, row_h]);
    }
    let no_unread_btn = if visible_count == 0 && only_unread {
        Some([rail[0] + 6.0, account_clip[1] + 8.0 - scroll, rail_w - 12.0, 56.0])
    } else {
        None
    };
    let add_btn = [rail[0], account_clip[1] + add_y_unscrolled - scroll, rail_w, row_h];

    let show_vacant = !current_state.is_some_and(|(embedded, _)| embedded);
    let win_y = 14.0;
    let win_close = [(w_dip - 16.0 - 40.0).max(side_width(collapsed) as f32), win_y, 40.0, 36.0];
    let win_max = [win_close[0] - 42.0, win_y, 40.0, 36.0];
    let win_min = [win_max[0] - 42.0, win_y, 40.0, 36.0];

    let side_dip = side_width(collapsed) as f32;
    let cx = side_dip + (w_dip - side_dip).max(0.0) / 2.0;
    let cy = h_dip / 2.0;
    let (hero_primary, hero_secondary, hero_link) = if !show_vacant {
        (None, None, None)
    } else if let Some((_, pending_free)) = current_state {
        let primary = Some([cx - 85.0, cy + 28.0, 170.0, 38.0]);
        let secondary = if pending_free > 1 {
            Some([cx - 85.0, cy + 76.0, 170.0, 38.0])
        } else {
            None
        };
        let link_y = if secondary.is_some() { cy + 124.0 } else { cy + 76.0 };
        (primary, secondary, Some([cx - 72.0, link_y, 144.0, 30.0]))
    } else {
        (
            Some([cx - 85.0, cy + 28.0, 170.0, 38.0]),
            Some([cx - 85.0, cy + 76.0, 170.0, 38.0]),
            None,
        )
    };

    Layout {
        dpi,
        w_dip,
        h_dip,
        side_px,
        embed: RECT {
            left: side_px,
            top: 0,
            right: client_w,
            bottom: client_h,
        },
        rail,
        rail_radius,
        fold_btn,
        rail_title,
        account_clip,
        account_rows,
        no_unread_btn,
        add_btn,
        scenarios_btn: bot_btn(scenarios_y),
        filter_btn: bot_btn(filter_y),
        next_btn: bot_btn(next_y),
        divider_y,
        settings_btn: bot_btn(settings_y),
        max_scroll,
        show_vacant,
        win_min,
        win_max,
        win_close,
        hero_primary,
        hero_secondary,
        hero_link,
    }
}

impl Layout {
    pub fn hit_test_dip(&self, x: f32, y: f32) -> Hit {
        if self.show_vacant {
            if contains(self.win_close, x, y) {
                return Hit::WinClose;
            }
            if contains(self.win_max, x, y) {
                return Hit::WinMax;
            }
            if contains(self.win_min, x, y) {
                return Hit::WinMin;
            }
            if self.hero_primary.is_some_and(|r| contains(r, x, y)) {
                return Hit::HeroPrimary;
            }
            if self.hero_secondary.is_some_and(|r| contains(r, x, y)) {
                return Hit::HeroSecondary;
            }
            if self.hero_link.is_some_and(|r| contains(r, x, y)) {
                return Hit::HeroLink;
            }
        }
        if contains(self.fold_btn, x, y) {
            return Hit::Fold;
        }
        if contains(self.scenarios_btn, x, y) {
            return Hit::Scenarios;
        }
        if contains(self.filter_btn, x, y) {
            return Hit::Filter;
        }
        if contains(self.next_btn, x, y) {
            return Hit::NextUnread;
        }
        if contains(self.settings_btn, x, y) {
            return Hit::Settings;
        }
        if contains(self.account_clip, x, y) {
            for (i, &r) in self.account_rows.iter().enumerate() {
                if contains(r, x, y) {
                    return Hit::Account(i);
                }
            }
            if self.no_unread_btn.is_some_and(|r| contains(r, x, y)) {
                return Hit::NoUnreadReset;
            }
            if contains(self.add_btn, x, y) {
                return Hit::Add;
            }
            return Hit::Caption;
        }
        if x < self.side_px as f32 * 96.0 / self.dpi as f32 {
            return Hit::Caption;
        }
        if self.show_vacant && y < 68.0 {
            return Hit::Caption;
        }
        Hit::None
    }

    pub fn hit_rect(&self, hit: Hit) -> Option<[f32; 4]> {
        match hit {
            Hit::Fold => Some(self.fold_btn),
            Hit::Account(i) => self.account_rows.get(i).copied(),
            Hit::NoUnreadReset => self.no_unread_btn,
            Hit::Add => Some(self.add_btn),
            Hit::Scenarios => Some(self.scenarios_btn),
            Hit::Filter => Some(self.filter_btn),
            Hit::NextUnread => Some(self.next_btn),
            Hit::Settings => Some(self.settings_btn),
            Hit::WinMin => self.show_vacant.then_some(self.win_min),
            Hit::WinMax => self.show_vacant.then_some(self.win_max),
            Hit::WinClose => self.show_vacant.then_some(self.win_close),
            Hit::HeroPrimary => self.hero_primary,
            Hit::HeroSecondary => self.hero_secondary,
            Hit::HeroLink => self.hero_link,
            Hit::None | Hit::Caption => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub frame: u32,
    pub rail: u32,
    pub ground: u32,
    pub paper: u32,
    pub muted: u32,
    pub rail_hover: u32,
    pub hover: u32,
    pub ink: u32,
    pub minor: u32,
    pub rail_icon: u32,
    pub accent: u32,
    pub on_accent: u32,
    pub indicator: u32,
    pub focus: u32,
    pub badge: u32,
    pub divider: u32,
    pub danger: u32,
    pub close_hover: u32,
    pub dark: bool,
    pub high_contrast: bool,
}

unsafe fn is_high_contrast() -> bool {
    #[repr(C)]
    struct HighContrastW {
        cb_size: u32,
        dw_flags: u32,
        lpsz_default_scheme: *mut u16,
    }
    let mut hc = HighContrastW {
        cb_size: size_of::<HighContrastW>() as u32,
        dw_flags: 0,
        lpsz_default_scheme: null_mut(),
    };
    SystemParametersInfoW(
        0x0042, // SPI_GETHIGHCONTRAST
        hc.cb_size,
        (&mut hc as *mut HighContrastW).cast(),
        0,
    ) != 0
        && (hc.dw_flags & 1) != 0
}

unsafe fn sys_rgb(index: i32) -> u32 {
    let c = GetSysColor(index);
    ((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff)
}

pub fn palette(dark: bool) -> Palette {
    if unsafe { is_high_contrast() } {
        let win = unsafe { sys_rgb(COLOR_WINDOW) };
        let text = unsafe { sys_rgb(COLOR_WINDOWTEXT) };
        let hi = unsafe { sys_rgb(COLOR_HIGHLIGHT) };
        let hi_text = unsafe { sys_rgb(COLOR_HIGHLIGHTTEXT) };
        let btn = unsafe { sys_rgb(COLOR_BTNFACE) };
        let gray = unsafe { sys_rgb(COLOR_GRAYTEXT) };
        return Palette {
            frame: win,
            rail: win,
            ground: win,
            paper: win,
            muted: btn,
            rail_hover: hi,
            hover: hi,
            ink: text,
            minor: gray,
            rail_icon: text,
            accent: hi,
            on_accent: hi_text,
            indicator: hi,
            focus: hi,
            badge: hi,
            divider: text,
            danger: hi,
            close_hover: hi,
            dark,
            high_contrast: true,
        };
    }
    if dark {
        Palette {
            frame: 0x101010,
            rail: 0x292929,
            ground: 0x141414,
            paper: 0x242424,
            muted: 0x2A2A2A,
            rail_hover: 0x3B3B3B,
            hover: 0x343434,
            ink: 0xF2F2F2,
            minor: 0xBDBDBD,
            rail_icon: 0xD0D0D0,
            accent: 0xAABFFF,
            on_accent: 0x171717,
            indicator: 0xAABFFF,
            focus: 0xAABFFF,
            badge: 0xCA244C,
            divider: 0x383838,
            danger: 0xFF9BAD,
            close_hover: 0xC52640,
            dark: true,
            high_contrast: false,
        }
    } else {
        Palette {
            frame: 0xE2EBFA,
            rail: 0xFFFFFF,
            ground: 0xF0F4FB,
            paper: 0xFFFFFF,
            muted: 0xE9EFF9,
            rail_hover: 0xE5EDFF,
            hover: 0xE4EDFF,
            ink: 0x1C2B4E,
            minor: 0x586987,
            rail_icon: 0x455477,
            accent: 0x315ECA,
            on_accent: 0xFFFFFF,
            indicator: 0x3566D7,
            focus: 0x344FBB,
            badge: 0xC62948,
            divider: 0xDCE3F0,
            danger: 0xC62948,
            close_hover: 0xC52640,
            dark: false,
            high_contrast: false,
        }
    }
}

pub unsafe fn apply_rounded_window(w: HWND, dark: bool, _p: Palette) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    let dark_v = dark as i32;
    DwmSetWindowAttribute(w, 20, (&dark_v as *const i32).cast(), 4);
    let corner = 2i32; // DWMWCP_ROUND
    DwmSetWindowAttribute(w, 33, (&corner as *const i32).cast(), 4);
    let border = 0xFFFF_FFFEu32; // DWMWA_COLOR_NONE，禁止深色模式白边
    DwmSetWindowAttribute(w, 34, (&border as *const u32).cast(), 4);
}

// =========================================================================
// 统一模态遮罩：覆盖主窗，随弹窗创建/销毁；嵌套弹窗复用外层遮罩不叠加。
// =========================================================================
thread_local! {
    static ACTIVE_SCRIM: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn scrim_alpha(dark: bool) -> u8 {
    if dark { 0x7A } else { 0x47 }
}

struct ScrimState {
    dlg: HWND,
    pressed: bool,
}

pub(crate) struct Scrim {
    hwnd: HWND,
    state: Option<Box<ScrimState>>,
}

unsafe extern "system" fn scrim_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut ScrimState;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        WM_LBUTTONDOWN => {
            st.pressed = true;
            SetCapture(w);
            return 0;
        }
        WM_LBUTTONUP => {
            if st.pressed {
                st.pressed = false;
                ReleaseCapture();
                let mut cr = RECT::default();
                GetClientRect(w, &mut cr);
                let pt = POINT {
                    x: (lp & 0xffff) as i16 as i32,
                    y: ((lp >> 16) & 0xffff) as i16 as i32,
                };
                if PtInRect(&cr, pt) != 0
                    && !st.dlg.is_null()
                    && IsWindow(st.dlg) != 0
                    && IsWindowEnabled(st.dlg) != 0
                {
                    PostMessageW(st.dlg, WM_CLOSE, 0, 0);
                }
            }
            return 0;
        }
        WM_CAPTURECHANGED => {
            st.pressed = false;
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

impl Scrim {
    pub(crate) fn none() -> Self {
        Self {
            hwnd: null_mut(),
            state: None,
        }
    }

    pub(crate) unsafe fn create(host: HWND, dlg: HWND, dark: bool) -> Self {
        // 嵌套弹窗（如设置里的确认框）复用外层遮罩，绝不叠第二层。
        if ACTIVE_SCRIM.with(|c| c.get()) != 0 {
            return Self::none();
        }
        let module = GetModuleHandleW(null());
        let cls = w!("FocusWindow.Scrim");
        let wc = WNDCLASSW {
            hInstance: module,
            lpfnWndProc: Some(scrim_proc),
            lpszClassName: cls,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let mut r = RECT::default();
        GetWindowRect(host, &mut r);
        let zoomed = IsZoomed(host) != 0;
        if zoomed {
            // 最大化时主窗含隐形缩放边框，改用显示器工作区，避免溢出副屏/任务栏。
            let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !mon.is_null() && GetMonitorInfoW(mon, &mut info) != 0 {
                r = info.rcWork;
            }
        }
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE,
            cls,
            w!(""),
            WS_POPUP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            host,
            null_mut(),
            module,
            null(),
        );
        if hwnd.is_null() {
            return Self::none();
        }
        SetLayeredWindowAttributes(hwnd, 0, scrim_alpha(dark), LWA_ALPHA);
        if !zoomed {
            apply_rounded_window(hwnd, dark, palette(dark));
        }
        let mut state = Box::new(ScrimState {
            dlg,
            pressed: false,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&mut *state as *mut ScrimState) as isize);
        ACTIVE_SCRIM.with(|c| c.set(1));
        Self {
            hwnd,
            state: Some(state),
        }
    }

    pub(crate) unsafe fn show(&self) {
        if self.hwnd.is_null() {
            return;
        }
        SetWindowPos(
            self.hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
    }

    pub(crate) unsafe fn set_dark(&mut self, dark: bool) {
        if !self.hwnd.is_null() {
            SetLayeredWindowAttributes(self.hwnd, 0, scrim_alpha(dark), LWA_ALPHA);
        }
    }
}

impl Drop for Scrim {
    fn drop(&mut self) {
        if self.hwnd.is_null() {
            return;
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            if IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
        self.state = None;
        ACTIVE_SCRIM.with(|c| c.set(0));
    }
}

fn color_a(value: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((value >> 16) & 255) as f32 / 255.0,
        g: ((value >> 8) & 255) as f32 / 255.0,
        b: (value & 255) as f32 / 255.0,
        a,
    }
}

pub(crate) fn color(value: u32) -> D2D1_COLOR_F {
    color_a(value, 1.0)
}

#[derive(Clone, Default)]
pub struct HostView {
    pub dark: bool,
    pub collapsed: bool,
    pub only_unread: bool,
    pub maximized: bool,
    pub visible_items: Vec<ItemView>,
    pub active_id: Option<u64>,
    pub active_item: Option<ItemView>,
    pub pending_free: usize,
    pub hover: Hit,
    pub pressed: Hit,
    pub focus: Hit,
    pub keyboard_focus: bool,
    pub drag: Option<(u64, usize)>,
    pub tile_scales: HashMap<u64, f32>,
    pub text_alpha: f32,
    pub reduced_motion: bool,
    pub update_available: bool,
    pub qq_classic_count: usize,
}

pub(crate) const QQ_EFFICIENCY_TIP: &str = "QQ 仅支持「效率模式」嵌入，经典模式暂不支持";

pub(crate) const QQ_CLASSIC_HINT_LINE2: &str =
    "在 QQ 设置→通用→界面模式 切为「效率模式」后刷新";

pub(crate) fn qq_classic_warn_fg(p: Palette) -> u32 {
    if p.high_contrast {
        p.accent
    } else if p.dark {
        0xF5C97B
    } else {
        0x8A5300
    }
}

pub(crate) fn qq_classic_hint_line1(count: usize) -> String {
    format!("检测到 {count} 个 QQ 经典模式窗口（暂不支持嵌入）")
}

pub(crate) fn qq_classic_toast_text(count: usize) -> String {
    format!("检测到 {count} 个 QQ 经典模式窗口，请在 QQ 切换为「效率模式」后刷新")
}

// 字体索引常量
pub(crate) const F_SUB: usize = 0;       // 12.5 常规 左对齐
pub(crate) const F_ACC: usize = 1;       // 15.0 常规 左对齐（YaHei UI 无原生 600）
const F_ACC_BOLD: usize = 2;             // 15.0 粗体 左对齐
pub(crate) const F_MENU: usize = 3;      // 14.0 半粗 左对齐
pub(crate) const F_BTN: usize = 4;       // 14.0 半粗 居中
const F_HERO: usize = 5;                 // 21.0 粗体 居中
pub(crate) const F_SUB_C: usize = 6;     // 13.5 常规 居中
const F_TITLE: usize = 7;                // 16.0 常规 左对齐（YaHei UI 无原生 600）
const F_AVATAR: usize = 8;               // 14.5 半粗 居中
const F_BADGE: usize = 9;                // 11.5 粗体 居中
pub(crate) const F_HEAD: usize = 10;     // 18.0 半粗 左对齐
const F_TINY_C: usize = 11;              // 11.0 半粗 居中

pub(crate) fn is_default_desktop_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("Default")
}

pub(crate) fn dcomp_disabled_by_env(val: Option<&std::ffi::OsStr>) -> bool {
    matches!(val.and_then(|v| v.to_str()).map(str::trim), Some("1"))
}

pub(crate) unsafe fn current_desktop_name() -> Option<String> {
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
    };
    let desk = GetThreadDesktop(windows_sys::Win32::System::Threading::GetCurrentThreadId());
    if desk.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    if GetUserObjectInformationW(
        desk as _,
        UOI_NAME,
        buf.as_mut_ptr().cast(),
        (buf.len() * 2) as u32,
        &mut needed,
    ) == 0
    {
        return None;
    }
    let units = (needed as usize / 2).min(buf.len());
    let end = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
    Some(String::from_utf16_lossy(&buf[..end]))
}

unsafe fn should_enable_dcomp() -> bool {
    !dcomp_disabled_by_env(std::env::var_os("MOW_DISABLE_DCOMP").as_deref())
        && current_desktop_name().is_some_and(|n| is_default_desktop_name(&n))
}

unsafe fn desired_surface_size(cw: i32, ch: i32, max_dim: u32) -> Option<(u32, u32)> {
    unsafe extern "system" fn mon_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: isize,
    ) -> i32 {
        let out = &mut *(data as *mut (i32, i32));
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi) != 0 {
            out.0 = out.0.max(mi.rcMonitor.right - mi.rcMonitor.left);
            out.1 = out.1.max(mi.rcMonitor.bottom - mi.rcMonitor.top);
        }
        1
    }
    let mut max_mon = (0i32, 0i32);
    EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(mon_cb),
        (&mut max_mon as *mut (i32, i32)) as isize,
    );
    let w = max_mon.0.max(cw).max(1) as u32;
    let h = max_mon.1.max(ch).max(1) as u32;
    if w > max_dim || h > max_dim {
        return None;
    }
    Some((w, h))
}

struct TargetCache {
    brush: ID2D1SolidColorBrush,
    gradients: Option<PlatformGradients>,
    avatars: HashMap<(String, u32), Option<ID2D1Bitmap>>,
    mem_avatars: HashMap<(usize, u32), (std::sync::Weak<client::Avatar>, ID2D1Bitmap)>,
    scaled_app_icons: std::cell::RefCell<HashMap<u32, ID2D1Bitmap>>,
    scaled_platform_icons: std::cell::RefCell<HashMap<(u8, u32), ID2D1Bitmap>>,
}

impl TargetCache {
    unsafe fn new(rt: &ID2D1RenderTarget) -> Result<Self> {
        let brush = rt.CreateSolidColorBrush(&color(0), None)?;
        let gradients = build_platform_gradients(rt);
        Ok(Self {
            brush,
            gradients,
            avatars: HashMap::new(),
            mem_avatars: HashMap::new(),
            scaled_app_icons: std::cell::RefCell::new(HashMap::new()),
            scaled_platform_icons: std::cell::RefCell::new(HashMap::new()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SurfaceBg {
    pub frame_rgb: u32,
    pub transparent_from_x: Option<i32>,
}

pub(crate) fn compute_surface_bg(
    frame_rgb: u32,
    glass_host: bool,
    show_vacant: bool,
    active_item: Option<&ItemView>,
    side_px: i32,
) -> SurfaceBg {
    // 仅在玻璃宿主生效且当前右侧实际显示已嵌入微信时对嵌入区打透明孔，空态/QQ/非玻璃均保持全不透明。
    let transparent_from_x = if glass_host
        && !show_vacant
        && active_item.is_some_and(|item| item.embedded && item.kind == Kind::WeChat)
    {
        Some(side_px.max(0))
    } else {
        None
    };
    SurfaceBg {
        frame_rgb,
        transparent_from_x,
    }
}

struct DCompSurface {
    _d3d: ID3D11Device,
    _d2d_device: ID2D1Device,
    d2d_dc: ID2D1DeviceContext,
    device: IDCompositionDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual,
    surface: IDCompositionSurface,
    cache: TargetCache,
    max_dim: u32,
    surf_w: u32,
    surf_h: u32,
    filled_bg: Option<SurfaceBg>,
    dirty_outer: bool,
    monitor_dirty: bool,
}

impl Drop for DCompSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = self.target.SetRoot(None);
            let _ = self.device.Commit();
        }
    }
}

impl DCompSurface {
    unsafe fn create_d3d_device() -> Result<ID3D11Device> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut dev = None;
            if D3D11CreateDevice(
                None,
                driver,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
            .is_ok()
            {
                if let Some(d) = dev {
                    return Ok(d);
                }
            }
        }
        Err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x80004005u32 as i32,
        )))
    }

    unsafe fn set_translation(&self, tx: f32, ty: f32) {
        let mut xf = Default::default();
        self.d2d_dc.GetTransform(&mut xf);
        xf.M11 = 1.0;
        xf.M12 = 0.0;
        xf.M21 = 0.0;
        xf.M22 = 1.0;
        xf.M31 = tx;
        xf.M32 = ty;
        self.d2d_dc.SetTransform(&xf);
    }

    unsafe fn new(factory: &ID2D1Factory, host: HWND) -> Option<Self> {
        let r = rect(host);
        let d3d = Self::create_d3d_device().ok()?;
        let fl = d3d.GetFeatureLevel();
        let max_dim = if fl.0 >= D3D_FEATURE_LEVEL_11_0.0 {
            16384
        } else if fl.0 >= D3D_FEATURE_LEVEL_10_0.0 {
            8192
        } else if fl.0 >= D3D_FEATURE_LEVEL_9_3.0 {
            4096
        } else {
            2048
        };
        let (surf_w, surf_h) = desired_surface_size(r.right, r.bottom, max_dim)?;
        let dxgi: IDXGIDevice = d3d.cast().ok()?;
        let f1: ID2D1Factory1 = factory.cast().ok()?;
        let d2d_device = f1.CreateDevice(&dxgi).ok()?;
        let d2d_dc = d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .ok()?;
        d2d_dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let cache = TargetCache::new(&d2d_dc).ok()?;
        let device: IDCompositionDevice = DCompositionCreateDevice(&dxgi).ok()?;
        let target = device
            .CreateTargetForHwnd(windows::Win32::Foundation::HWND(host), false)
            .ok()?;
        let visual = device.CreateVisual().ok()?;
        let surface = device
            .CreateSurface(
                surf_w,
                surf_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_PREMULTIPLIED,
            )
            .ok()?;
        visual.SetContent(&surface).ok()?;
        target.SetRoot(&visual).ok()?;
        device.Commit().ok()?;
        Some(Self {
            _d3d: d3d,
            _d2d_device: d2d_device,
            d2d_dc,
            device,
            target,
            visual,
            surface,
            cache,
            max_dim,
            surf_w,
            surf_h,
            filled_bg: None,
            dirty_outer: false,
            monitor_dirty: false,
        })
    }

    unsafe fn ensure_size(&mut self, cw: i32, ch: i32) -> Result<()> {
        let need_grow = cw > self.surf_w as i32 || ch > self.surf_h as i32;
        if !need_grow && !self.monitor_dirty {
            return Ok(());
        }
        let Some((want_w, want_h)) = desired_surface_size(cw, ch, self.max_dim) else {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x80070057u32 as i32,
            )));
        };
        self.monitor_dirty = false;
        if want_w == self.surf_w && want_h == self.surf_h {
            return Ok(());
        }
        let new_surf = self.device.CreateSurface(
            want_w,
            want_h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ALPHA_MODE_PREMULTIPLIED,
        )?;
        self.visual.SetContent(&new_surf)?;
        self.surface = new_surf;
        self.surf_w = want_w;
        self.surf_h = want_h;
        self.filled_bg = None;
        self.dirty_outer = false;
        Ok(())
    }

    unsafe fn fill_bg_rects(
        &self,
        left: f32,
        top: f32,
        width: f32,
        height: f32,
        split_x: Option<f32>,
        frame_rgb: u32,
    ) {
        // 使用 PRIMITIVE_BLEND_COPY 精确写入 alpha=1.0（侧栏/非玻璃）与 alpha=0.0（微信透明区），
        // 严格遵守 PushAxisAlignedClip，绝不调用会越界污染 DComp 共享图集的 Clear()。
        self.d2d_dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
        match split_x {
            Some(sx) if sx < width => {
                let split = sx.clamp(0.0, width);
                if split > 0.0 {
                    self.cache.brush.SetColor(&color(frame_rgb));
                    self.d2d_dc.FillRectangle(
                        &D2D_RECT_F {
                            left,
                            top,
                            right: left + split,
                            bottom: top + height,
                        },
                        &self.cache.brush,
                    );
                }
                self.cache.brush.SetColor(&D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                });
                self.d2d_dc.FillRectangle(
                    &D2D_RECT_F {
                        left: left + split,
                        top,
                        right: left + width,
                        bottom: top + height,
                    },
                    &self.cache.brush,
                );
            }
            _ => {
                self.cache.brush.SetColor(&color(frame_rgb));
                self.d2d_dc.FillRectangle(
                    &D2D_RECT_F {
                        left,
                        top,
                        right: left + width,
                        bottom: top + height,
                    },
                    &self.cache.brush,
                );
            }
        }
        self.d2d_dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
    }

    unsafe fn fill_surface_bg(&mut self, bg: SurfaceBg) -> Result<()> {
        let mut offset = windows::Win32::Foundation::POINT::default();
        let dxgi_surf: IDXGISurface = self.surface.BeginDraw(None, &mut offset)?;
        let res = (|| -> Result<()> {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let target_bmp = self
                .d2d_dc
                .CreateBitmapFromDxgiSurface(&dxgi_surf, Some(&props))?;
            self.d2d_dc.SetTarget(&target_bmp);
            self.d2d_dc.SetDpi(96.0, 96.0);
            self.set_translation(0.0, 0.0);
            self.d2d_dc.BeginDraw();
            let rect_f = D2D_RECT_F {
                left: offset.x as f32,
                top: offset.y as f32,
                right: (offset.x as u32 + self.surf_w) as f32,
                bottom: (offset.y as u32 + self.surf_h) as f32,
            };
            self.d2d_dc
                .PushAxisAlignedClip(&rect_f, D2D1_ANTIALIAS_MODE_ALIASED);
            self.fill_bg_rects(
                offset.x as f32,
                offset.y as f32,
                self.surf_w as f32,
                self.surf_h as f32,
                bg.transparent_from_x.map(|x| x as f32),
                bg.frame_rgb,
            );
            self.d2d_dc.PopAxisAlignedClip();
            let end_res = self.d2d_dc.EndDraw(None, None);
            self.d2d_dc.SetTarget(None);
            end_res
        })();
        let surf_res = self.surface.EndDraw();
        res.and(surf_res)?;
        self.filled_bg = Some(bg);
        self.dirty_outer = false;
        Ok(())
    }

    unsafe fn begin_region(
        &mut self,
        update_w: i32,
        update_h: i32,
        dpi_f: f32,
        bg: SurfaceBg,
    ) -> Result<(IDXGISurface, ID2D1Bitmap1, bool)> {
        let update_rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: update_w,
            bottom: update_h,
        };
        let mut offset = windows::Win32::Foundation::POINT::default();
        let dxgi_surf: IDXGISurface = self.surface.BeginDraw(Some(&update_rect), &mut offset)?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi_f,
            dpiY: dpi_f,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let target_bmp = match self
            .d2d_dc
            .CreateBitmapFromDxgiSurface(&dxgi_surf, Some(&props))
        {
            Ok(b) => b,
            Err(e) => {
                let _ = self.surface.EndDraw();
                return Err(e);
            }
        };
        let scale = 96.0 / dpi_f;
        self.d2d_dc.SetTarget(&target_bmp);
        self.d2d_dc.SetDpi(dpi_f, dpi_f);
        self.set_translation(0.0, 0.0);
        self.d2d_dc.BeginDraw();
        // 严格裁剪在本次 BeginDraw 分配的图集子矩形内，避免描边越界污染共享图集。
        self.d2d_dc.PushAxisAlignedClip(
            &D2D_RECT_F {
                left: offset.x as f32 * scale,
                top: offset.y as f32 * scale,
                right: (offset.x + update_w) as f32 * scale,
                bottom: (offset.y + update_h) as f32 * scale,
            },
            D2D1_ANTIALIAS_MODE_ALIASED,
        );
        self.set_translation(offset.x as f32 * scale, offset.y as f32 * scale);
        let split_dip = bg.transparent_from_x.map(|x| x as f32 * scale);
        self.fill_bg_rects(
            0.0,
            0.0,
            update_w as f32 * scale,
            update_h as f32 * scale,
            split_dip,
            bg.frame_rgb,
        );
        // 透明微信态整窗重绘时把后续侧栏绘制额外裁剪在侧栏宽度内，确保右侧嵌入区 100% 保持 alpha=0。
        let extra_clip = if let Some(sx) = bg.transparent_from_x {
            if update_w > sx {
                self.d2d_dc.PushAxisAlignedClip(
                    &D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: sx as f32 * scale,
                        bottom: update_h as f32 * scale,
                    },
                    D2D1_ANTIALIAS_MODE_ALIASED,
                );
                true
            } else {
                false
            }
        } else {
            false
        };
        Ok((dxgi_surf, target_bmp, extra_clip))
    }

    unsafe fn end_region(
        &mut self,
        dxgi_surf: IDXGISurface,
        target_bmp: ID2D1Bitmap1,
        extra_clip: bool,
    ) -> Result<()> {
        if extra_clip {
            self.d2d_dc.PopAxisAlignedClip();
        }
        self.d2d_dc.PopAxisAlignedClip();
        self.set_translation(0.0, 0.0);
        let end_res = self.d2d_dc.EndDraw(None, None);
        self.d2d_dc.SetTarget(None);
        drop(target_bmp);
        drop(dxgi_surf);
        let surf_res = self.surface.EndDraw();
        end_res.and(surf_res)?;
        self.device.Commit()
    }
}

pub struct Canvas {
    factory: ID2D1Factory,
    write: IDWriteFactory,
    dc: ID2D1DCRenderTarget,
    dc_cache: TargetCache,
    dcomp: Option<DCompSurface>,
    dcomp_retried: bool,
    active_dcomp: std::cell::Cell<bool>,
    glass_host: bool,
    dashed: Option<ID2D1StrokeStyle>,
    fonts: Vec<IDWriteTextFormat>,
    vectors: Option<PlatformVectors>,
    current_dpi: std::cell::Cell<u32>,
}

impl Canvas {
    #[inline]
    fn active_target(&self) -> (&ID2D1RenderTarget, &TargetCache) {
        if self.active_dcomp.get() {
            if let Some(d) = &self.dcomp {
                return (&d.d2d_dc, &d.cache);
            }
        }
        (&self.dc, &self.dc_cache)
    }

    #[inline]
    fn active_target_mut(&mut self) -> (&ID2D1RenderTarget, &mut TargetCache) {
        if self.active_dcomp.get() {
            if let Some(d) = &mut self.dcomp {
                return (&d.d2d_dc, &mut d.cache);
            }
        }
        (&self.dc, &mut self.dc_cache)
    }

    unsafe fn app_icon_bitmap_for(&self, dip_size: f32) -> Option<ID2D1Bitmap> {
        let dpi = self.current_dpi.get().max(96) as f32;
        let phys = ((dip_size * dpi / 96.0).round() as u32).clamp(16, 256);
        let (rt, cache) = self.active_target();
        if let Some(bmp) = cache.scaled_app_icons.borrow().get(&phys) {
            return Some(bmp.clone());
        }
        let (sw, sh, raw) = cached_app_icon()?;
        let (bw, bh, owned);
        let pixels: &[u8] = if phys < *sw {
            owned = downsample_premul(raw, *sw, *sh, phys, phys);
            bw = phys;
            bh = phys;
            &owned
        } else {
            bw = *sw;
            bh = *sh;
            raw
        };
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let bmp = rt
            .CreateBitmap(
                D2D_SIZE_U { width: bw, height: bh },
                Some(pixels.as_ptr().cast()),
                bw * 4,
                &props,
            )
            .ok()?;
        let mut icons = cache.scaled_app_icons.borrow_mut();
        if icons.len() >= 16 {
            icons.clear();
        }
        icons.insert(phys, bmp.clone());
        Some(bmp)
    }

    unsafe fn draw_platform_icon(
        &self,
        icon: PlatformIcon,
        x: f32,
        y: f32,
        size: f32,
    ) -> bool {
        let dpi = self.current_dpi.get().max(96) as f32;
        let phys = ((size * dpi / 96.0).round() as u32).clamp(12, 256);
        let key = (icon as u8, phys);
        let (rt, target_cache) = self.active_target();
        let cached = target_cache
            .scaled_platform_icons
            .borrow()
            .get(&key)
            .cloned();
        let bmp = if let Some(bmp) = cached {
            bmp
        } else {
            let Some((sw, sh, raw)) = cached_platform_icon(icon) else {
                return false;
            };
            let (bw, bh, owned);
            let pixels: &[u8] = if phys < *sw {
                owned = downsample_premul(raw, *sw, *sh, phys, phys);
                bw = phys;
                bh = phys;
                &owned
            } else {
                bw = *sw;
                bh = *sh;
                raw
            };
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            let Ok(bmp) = rt.CreateBitmap(
                D2D_SIZE_U { width: bw, height: bh },
                Some(pixels.as_ptr().cast()),
                bw * 4,
                &props,
            ) else {
                return false;
            };
            let mut cache = target_cache.scaled_platform_icons.borrow_mut();
            if cache.len() >= 48 {
                cache.clear();
            }
            cache.insert(key, bmp.clone());
            bmp
        };
        let rect = D2D_RECT_F {
            left: x,
            top: y,
            right: x + size,
            bottom: y + size,
        };
        rt.DrawBitmap(
            &bmp,
            Some(&rect),
            1.0,
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            None,
        );
        true
    }

    unsafe fn create_target(
        factory: &ID2D1Factory,
    ) -> Result<(ID2D1DCRenderTarget, TargetCache)> {
        let target = D2D1_RENDER_TARGET_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            ..Default::default()
        };
        let dc = factory.CreateDCRenderTarget(&target)?;
        dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let cache = TargetCache::new(&dc)?;
        Ok((dc, cache))
    }

    pub unsafe fn new() -> Result<Self> {
        let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let (dc, dc_cache) = Self::create_target(&factory)?;
        let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            dashStyle: D2D1_DASH_STYLE_CUSTOM,
            ..Default::default()
        };
        let dashed = factory
            .CreateStrokeStyle(&stroke_props, Some(&[3.0f32, 3.0f32]))
            .ok();

        let specs = [
            (12.5, DWRITE_FONT_WEIGHT_NORMAL, false, true),    // F_SUB
            (15.0, DWRITE_FONT_WEIGHT_NORMAL, false, true),    // F_ACC
            (15.0, DWRITE_FONT_WEIGHT_BOLD, false, true),      // F_ACC_BOLD
            (14.0, DWRITE_FONT_WEIGHT_MEDIUM, false, true),    // F_MENU
            (14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, true, false), // F_BTN
            (21.0, DWRITE_FONT_WEIGHT_BOLD, true, false),      // F_HERO
            (13.5, DWRITE_FONT_WEIGHT_NORMAL, true, false),    // F_SUB_C
            (16.0, DWRITE_FONT_WEIGHT_NORMAL, false, true),    // F_TITLE
            (14.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, true, false), // F_AVATAR
            (11.5, DWRITE_FONT_WEIGHT_BOLD, true, false),      // F_BADGE
            (18.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, false, true), // F_HEAD
            (11.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, true, false), // F_TINY_C
        ];
        let mut fonts = Vec::with_capacity(specs.len());
        for (size, weight, center, ellipsis) in specs {
            let font = write.CreateTextFormat(
                ws!("Microsoft YaHei UI"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                ws!("zh-CN"),
            )?;
            font.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            font.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            if center {
                font.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            }
            if ellipsis {
                if let Ok(sign) = write.CreateEllipsisTrimmingSign(&font) {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = font.SetTrimming(&trim, &sign);
                }
            }
            fonts.push(font);
        }
        let vectors = build_platform_vectors(&factory);
        Ok(Self {
            factory,
            write,
            dc,
            dc_cache,
            dcomp: None,
            dcomp_retried: false,
            active_dcomp: std::cell::Cell::new(false),
            glass_host: false,
            dashed,
            fonts,
            vectors,
            current_dpi: std::cell::Cell::new(96),
        })
    }

    pub unsafe fn enable_dcomp_for_host(&mut self, host: HWND) -> bool {
        if !should_enable_dcomp() {
            self.dcomp = None;
            return false;
        }
        self.dcomp_retried = false;
        self.dcomp = DCompSurface::new(&self.factory, host);
        self.dcomp.is_some()
    }

    pub fn is_dcomp_active(&self) -> bool {
        self.dcomp.is_some()
    }

    pub fn set_glass_host(&mut self, enabled: bool) {
        self.glass_host = enabled && self.dcomp.is_some();
    }

    pub fn is_glass_host(&self) -> bool {
        self.glass_host && self.dcomp.is_some()
    }

    pub fn mark_dcomp_monitor_dirty(&mut self) {
        if let Some(d) = &mut self.dcomp {
            d.monitor_dirty = true;
        }
    }

    pub(crate) unsafe fn begin(&self, dc: HDC, r: RECT, dpi: u32) -> bool {
        use windows::Win32::{Foundation::RECT as R, Graphics::Gdi::HDC as D};
        if r.right <= r.left || r.bottom <= r.top {
            return false;
        }
        if self
            .dc
            .BindDC(
                D(dc),
                &R {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                },
            )
            .is_err()
        {
            return false;
        }
        let dpi_u = dpi.max(96);
        self.current_dpi.set(dpi_u);
        let dpi = dpi_u as f32;
        self.dc.SetDpi(dpi, dpi);
        self.dc.BeginDraw();
        true
    }

    pub(crate) unsafe fn finish(&mut self, w: HWND) {
        if let Err(err) = self.dc.EndDraw(None, None) {
            if err.code() == D2DERR_RECREATE_TARGET {
                if let Ok((dc, dc_cache)) = Self::create_target(&self.factory) {
                    self.dc = dc;
                    self.dc_cache = dc_cache;
                    InvalidateRect(w, null(), 0);
                }
            }
        }
    }

    unsafe fn avatar_bitmap(&mut self, path: &str, dip_size: f32) -> Option<ID2D1Bitmap> {
        let dpi = self.current_dpi.get().max(96) as f32;
        let dim = ((dip_size * dpi / 96.0).round() as u32).clamp(32, 128);
        let key = (path.to_owned(), dim);
        let (rt, cache) = self.active_target_mut();
        if let Some(entry) = cache.avatars.get(&key) {
            return entry.clone();
        }
        let bmp = load_circular_avatar_bgra(path, dim).and_then(|bytes| {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            rt.CreateBitmap(
                D2D_SIZE_U { width: dim, height: dim },
                Some(bytes.as_ptr().cast()),
                dim * 4,
                &props,
            )
            .ok()
        });
        if cache.avatars.len() >= 32 {
            cache.avatars.clear();
        }
        cache.avatars.insert(key, bmp.clone());
        bmp
    }

    unsafe fn mem_avatar_bitmap(&mut self, avatar: &std::sync::Arc<client::Avatar>, dip_size: f32) -> Option<ID2D1Bitmap> {
        let dpi = self.current_dpi.get().max(96) as f32;
        let bw = ((dip_size * dpi / 96.0).round() as u32).clamp(32, 160);
        // 弱引用保留分配地址，旧图释放后新头像无法复用仍在缓存中的地址。
        let key = (std::sync::Arc::as_ptr(avatar) as usize, bw);
        let (rt, cache) = self.active_target_mut();
        if let Some((_, bmp)) = cache.mem_avatars.get(&key) {
            return Some(bmp.clone());
        }
        let pixels = avatar.circle(bw as usize);
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let bmp = rt
            .CreateBitmap(
                D2D_SIZE_U { width: bw, height: bw },
                Some(pixels.as_ptr().cast()),
                bw * 4,
                &props,
            )
            .ok()?;
        if cache.mem_avatars.len() >= 32 {
            cache.mem_avatars.clear();
        }
        cache.mem_avatars.retain(|_, (src, _)| src.strong_count() != 0);
        cache.mem_avatars.insert(key, (std::sync::Arc::downgrade(avatar), bmp.clone()));
        Some(bmp)
    }

    unsafe fn text_a(&self, s: &str, box_: [f32; 4], font: usize, rgb: u32, alpha: f32) {
        let [x, y, w, h] = box_;
        if w <= 0.0 || h <= 0.0 || alpha <= 0.01 {
            return;
        }
        let (rt, cache) = self.active_target();
        cache.brush.SetColor(&color_a(rgb, alpha));
        rt.DrawText(
            &s.encode_utf16().collect::<Vec<_>>(),
            &self.fonts[font],
            &D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            &cache.brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    pub(crate) unsafe fn clear(&self, rgb: u32) {
        self.active_target().0.Clear(Some(&color(rgb)));
    }

    pub(crate) unsafe fn measure_text(&self, s: &str, font: usize) -> f32 {
        let utf16: Vec<u16> = s.encode_utf16().collect();
        if let Ok(layout) = self
            .write
            .CreateTextLayout(&utf16, &self.fonts[font], 1000.0, 100.0)
        {
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut m).is_ok() {
                return m.widthIncludingTrailingWhitespace;
            }
        }
        (s.chars().count() as f32) * 13.0
    }

    unsafe fn fill_a(&self, box_: [f32; 4], radius: f32, rgb: u32, alpha: f32) {
        let [x, y, w, h] = box_;
        let rad = radius.min(w / 2.0).min(h / 2.0).max(0.0);
        let (rt, cache) = self.active_target();
        cache.brush.SetColor(&color_a(rgb, alpha));
        rt.FillRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                },
                radiusX: rad,
                radiusY: rad,
            },
            &cache.brush,
        );
    }

    pub(crate) unsafe fn fill(&self, box_: [f32; 4], radius: f32, rgb: u32) {
        self.fill_a(box_, radius, rgb, 1.0);
    }

    unsafe fn stroke_a(&self, box_: [f32; 4], radius: f32, width: f32, rgb: u32, alpha: f32) {
        let [x, y, w, h] = box_;
        let rad = radius.min(w / 2.0).min(h / 2.0).max(0.0);
        let (rt, cache) = self.active_target();
        cache.brush.SetColor(&color_a(rgb, alpha));
        rt.DrawRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                },
                radiusX: rad,
                radiusY: rad,
            },
            &cache.brush,
            width,
            None,
        );
    }

    pub(crate) unsafe fn stroke(&self, box_: [f32; 4], radius: f32, width: f32, rgb: u32) {
        self.stroke_a(box_, radius, width, rgb, 1.0);
    }

    pub(crate) unsafe fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, rgb: u32) {
        let (rt, cache) = self.active_target();
        cache.brush.SetColor(&color(rgb));
        let mut p0 = D2D1_ELLIPSE::default().point;
        p0.X = x1;
        p0.Y = y1;
        let mut p1 = D2D1_ELLIPSE::default().point;
        p1.X = x2;
        p1.Y = y2;
        rt.DrawLine(p0, p1, &cache.brush, width, None);
    }

    pub(crate) unsafe fn draw_qq_efficiency_tip(&self, box_: [f32; 4], p: Palette) {
        let [x, y, w, h] = box_;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.fill(box_, 8.0, p.muted);
        if p.high_contrast {
            self.stroke(
                [x + 0.5, y + 0.5, (w - 1.0).max(0.0), (h - 1.0).max(0.0)],
                7.5,
                1.0,
                p.divider,
            );
        }
        let fg = if p.high_contrast { p.ink } else { p.minor };
        self.text(
            QQ_EFFICIENCY_TIP,
            [x + 10.0, y, (w - 20.0).max(0.0), h],
            F_SUB,
            fg,
        );
    }

    pub(crate) unsafe fn draw_qq_classic_banner(&self, box_: [f32; 4], count: usize, p: Palette) {
        let [x, y, w, h] = box_;
        if count == 0 || w <= 0.0 || h <= 0.0 {
            return;
        }
        let (bg, border, title_fg, body_fg) = if p.high_contrast {
            (p.muted, p.accent, p.ink, p.minor)
        } else if p.dark {
            (0x2F291D, 0x5C4B28, qq_classic_warn_fg(p), 0xD8CCB5)
        } else {
            (0xFFF8EB, 0xE6CFA1, qq_classic_warn_fg(p), 0x5E4B2C)
        };
        self.fill(box_, 12.0, bg);
        self.stroke(
            [x + 0.5, y + 0.5, (w - 1.0).max(0.0), (h - 1.0).max(0.0)],
            11.5,
            1.0,
            border,
        );
        let tw = (w - 20.0).max(0.0);
        let line1 = qq_classic_hint_line1(count);
        self.text(&line1, [x + 10.0, y + 7.0, tw, 18.0], F_SUB, title_fg);
        self.text(
            QQ_CLASSIC_HINT_LINE2,
            [x + 10.0, y + 27.0, tw, 18.0],
            F_SUB,
            body_fg,
        );
    }

    pub(crate) unsafe fn dot(&self, cx: f32, cy: f32, radius: f32, rgb: u32) {
        self.fill(
            [cx - radius, cy - radius, radius * 2.0, radius * 2.0],
            radius,
            rgb,
        );
    }

    pub(crate) unsafe fn text(&self, s: &str, box_: [f32; 4], font: usize, rgb: u32) {
        let [x, y, w, h] = box_;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let (rt, cache) = self.active_target();
        cache.brush.SetColor(&color(rgb));
        rt.DrawText(
            &s.encode_utf16().collect::<Vec<_>>(),
            &self.fonts[font],
            &D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            &cache.brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    unsafe fn draw_fold_icon(&self, cx: f32, cy: f32, collapsed: bool, rgb: u32) {
        // 对应 orbit.html 的 pane / closepane 图标
        self.stroke([cx - 8.5, cy - 7.5, 17.0, 15.0], 2.2, 1.6, rgb);
        self.line(cx - 3.5, cy - 7.5, cx - 3.5, cy + 7.5, 1.5, rgb);
        if collapsed {
            self.line(cx + 0.8, cy - 2.6, cx + 3.8, cy, 1.6, rgb);
            self.line(cx + 3.8, cy, cx + 0.8, cy + 2.6, 1.6, rgb);
        } else {
            self.line(cx + 3.8, cy - 2.6, cx + 0.8, cy, 1.6, rgb);
            self.line(cx + 0.8, cy, cx + 3.8, cy + 2.6, 1.6, rgb);
        }
    }

    unsafe fn draw_plus_icon(&self, cx: f32, cy: f32, r: f32, rgb: u32) {
        self.line(cx - r, cy, cx + r, cy, 1.7, rgb);
        self.line(cx, cy - r, cx, cy + r, 1.7, rgb);
    }

    unsafe fn draw_inbox_icon(&self, cx: f32, cy: f32, rgb: u32, stroke_w: f32) {
        self.stroke([cx - 8.5, cy - 6.5, 17.0, 13.0], 2.0, stroke_w, rgb);
        self.line(cx - 7.5, cy - 5.2, cx, cy + 0.8, stroke_w, rgb);
        self.line(cx, cy + 0.8, cx + 7.5, cy - 5.2, stroke_w, rgb);
    }

    unsafe fn draw_scenario_icon(&self, cx: f32, cy: f32, rgb: u32) {
        // 闪电：表示一键按场景批量启动。
        self.line(cx + 2.6, cy - 7.2, cx - 3.6, cy + 0.8, 1.7, rgb);
        self.line(cx - 3.6, cy + 0.8, cx + 1.0, cy + 0.8, 1.7, rgb);
        self.line(cx + 1.0, cy + 0.8, cx - 2.6, cy + 7.2, 1.7, rgb);
    }

    unsafe fn draw_next_icon(&self, cx: f32, cy: f32, rgb: u32) {
        self.line(cx - 5.5, cy - 5.5, cx, cy - 0.5, 1.7, rgb);
        self.line(cx, cy - 0.5, cx + 5.5, cy - 5.5, 1.7, rgb);
        self.line(cx - 5.5, cy + 1.0, cx, cy + 6.0, 1.7, rgb);
        self.line(cx, cy + 6.0, cx + 5.5, cy + 1.0, 1.7, rgb);
    }

    unsafe fn draw_settings_icon(&self, cx: f32, cy: f32, rgb: u32) {
        self.stroke([cx - 3.2, cy - 3.2, 6.4, 6.4], 3.2, 1.6, rgb);
        self.stroke([cx - 7.0, cy - 7.0, 14.0, 14.0], 7.0, 1.5, rgb);
        for deg in [0.0f32, 60.0, 120.0, 180.0, 240.0, 300.0] {
            let rad = deg.to_radians();
            let (dx, dy) = (rad.cos(), rad.sin());
            self.line(
                cx + dx * 6.5,
                cy + dy * 6.5,
                cx + dx * 9.0,
                cy + dy * 9.0,
                1.8,
                rgb,
            );
        }
    }

    pub(crate) unsafe fn draw_platform_badge(
        &self,
        x: f32,
        y: f32,
        size: f32,
        kind: Kind,
        label: &str,
    ) {
        // 飞书系（润工作/飞书/Lark）与钉钉优先绘制官方品牌图标；图片解码失败时才退回几何图形。
        if let Some(icon) = PlatformIcon::for_badge(kind, label) {
            if self.draw_platform_icon(icon, x, y, size) {
                return;
            }
        }
        // 微信/QQ 使用预置矢量路径。
        if matches!(kind, Kind::WeChat | Kind::Qq) {
            if let Some(vec) = &self.vectors {
                let (rt, cache) = self.active_target();
                let mut prev = Default::default();
                rt.GetTransform(&mut prev);
                let mut xf = prev;
                let s = size / 50.0;
                xf.M11 = s;
                xf.M12 = 0.0;
                xf.M21 = 0.0;
                xf.M22 = s;
                xf.M31 = prev.M31 + x;
                xf.M32 = prev.M32 + y;
                rt.SetTransform(&xf);
                match kind {
                    Kind::WeChat => {
                        if let Some(grad) = &cache.gradients {
                            rt.FillGeometry(&vec.wx_green, &grad.wx_green, None);
                            rt.FillGeometry(&vec.wx_white, &grad.wx_white, None);
                        } else {
                            cache.brush.SetColor(&color(0x26DA6F));
                            rt.FillGeometry(&vec.wx_green, &cache.brush, None);
                            cache.brush.SetColor(&color(0xEAEAEA));
                            rt.FillGeometry(&vec.wx_white, &cache.brush, None);
                        }
                        cache.brush.SetColor(&color(0x919191));
                        rt.FillGeometry(&vec.wx_eyes_gray, &cache.brush, None);
                        cache.brush.SetColor(&color(0x168743));
                        rt.FillGeometry(&vec.wx_eyes_green, &cache.brush, None);
                    }
                    Kind::Qq => {
                        for (rgb, geom) in &vec.qq_layers {
                            cache.brush.SetColor(&color(*rgb));
                            rt.FillGeometry(geom, &cache.brush, None);
                        }
                    }
                    _ => {}
                }
                rt.SetTransform(&prev);
                return;
            }
        }
        match kind {
            Kind::WeChat => {
                self.fill([x, y, size, size], size * 0.34, 0x07C160);
                let s = size / 17.0;
                self.fill([x + 2.8 * s, y + 3.6 * s, 8.2 * s, 6.6 * s], 3.3 * s, 0xFFFFFF);
                self.fill([x + 6.8 * s, y + 7.2 * s, 7.4 * s, 5.8 * s], 2.9 * s, 0xE6FFF0);
            }
            Kind::Qq => {
                self.fill([x, y, size, size], size * 0.34, 0xFFFFFF);
                let s = size / 17.0;
                self.fill([x + 3.5 * s, y + 2.5 * s, 10.0 * s, 11.5 * s], 5.0 * s, 0x1F2329);
                self.fill([x + 5.3 * s, y + 8.0 * s, 6.4 * s, 5.4 * s], 2.7 * s, 0xFFFFFF);
                self.fill([x + 4.4 * s, y + 7.0 * s, 8.2 * s, 2.2 * s], 1.1 * s, 0xE53935);
            }
            Kind::Feishu => {
                // 官方图标解码失败时的兜底：蓝色圆角底 + 飞鸟轮廓。
                self.fill([x, y, size, size], size * 0.24, 0xFFFFFF);
                let s = size / 17.0;
                self.fill([x + 3.2 * s, y + 6.8 * s, 6.6 * s, 5.6 * s], 2.4 * s, 0x3370FF);
                self.fill([x + 7.2 * s, y + 4.0 * s, 5.6 * s, 5.2 * s], 2.2 * s, 0x14C9C2);
                self.fill([x + 7.4 * s, y + 6.2 * s, 6.0 * s, 4.4 * s], 2.0 * s, 0x245BDB);
            }
            Kind::DingTalk => {
                // 官方图标解码失败时的兜底：钉钉蓝圆角底 + 白色飞翼。
                self.fill([x, y, size, size], size * 0.24, 0x0089FF);
                let s = size / 17.0;
                self.fill([x + 3.8 * s, y + 4.0 * s, 9.2 * s, 3.2 * s], 1.5 * s, 0xFFFFFF);
                self.fill([x + 5.4 * s, y + 6.8 * s, 7.6 * s, 3.2 * s], 1.5 * s, 0xE6F4FF);
                self.fill([x + 7.4 * s, y + 9.6 * s, 5.6 * s, 3.0 * s], 1.4 * s, 0xFFFFFF);
            }
        }
    }

    unsafe fn draw_app_emblem(&self, cx: f32, cy: f32, p: Palette) {
        if let Some(bmp) = self.app_icon_bitmap_for(60.0) {
            let half = 30.0;
            self.active_target().0.DrawBitmap(
                &bmp,
                Some(&D2D_RECT_F {
                    left: cx - half,
                    top: cy - half,
                    right: cx + half,
                    bottom: cy + half,
                }),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
            return;
        }
        let back = if p.dark { 0x4A78E0 } else { 0x5B8AF0 };
        let front = if p.dark { 0x7BA4FF } else { 0x315ECA };
        self.fill([cx - 24.0, cy - 22.0, 34.0, 30.0], 8.0, back);
        self.fill([cx - 10.0, cy - 10.0, 34.0, 30.0], 8.0, front);
        self.fill([cx - 2.0, cy - 1.0, 18.0, 3.0], 1.5, 0xFFFFFF);
        self.fill([cx - 2.0, cy + 6.0, 11.0, 3.0], 1.5, 0xFFFFFF);
    }

    unsafe fn draw_win_buttons(&self, l: &Layout, v: &HostView, p: Palette) {
        if !l.show_vacant {
            return;
        }
        for (hit, rect, kind) in [
            (Hit::WinMin, l.win_min, 0),
            (Hit::WinMax, l.win_max, 1),
            (Hit::WinClose, l.win_close, 2),
        ] {
            let hovered = v.hover == hit;
            let pressed = v.pressed == hit;
            let mut fg = p.ink;
            if kind == 2 && (hovered || pressed) {
                self.fill(rect, 18.0, p.close_hover);
                fg = 0xFFFFFF;
            } else if hovered || pressed {
                self.fill(rect, 18.0, p.muted);
            }
            let cx = rect[0] + rect[2] / 2.0;
            let cy = rect[1] + rect[3] / 2.0;
            match kind {
                0 => self.line(cx - 5.5, cy, cx + 5.5, cy, 1.5, fg),
                1 => {
                    if v.maximized {
                        self.stroke([cx - 5.0, cy - 3.0, 8.0, 8.0], 1.2, 1.4, fg);
                        self.line(cx - 2.5, cy - 5.5, cx + 5.5, cy - 5.5, 1.4, fg);
                        self.line(cx + 5.5, cy - 5.5, cx + 5.5, cy + 2.5, 1.4, fg);
                    } else {
                        self.stroke([cx - 5.0, cy - 5.0, 10.0, 10.0], 1.4, 1.5, fg);
                    }
                }
                _ => {
                    self.line(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0, 1.6, fg);
                    self.line(cx + 5.0, cy - 5.0, cx - 5.0, cy + 5.0, 1.6, fg);
                }
            }
            if v.keyboard_focus && v.focus == hit {
                self.stroke(rect, 18.0, 2.0, p.focus);
            }
        }
    }

    pub unsafe fn paint_host(
        &mut self,
        host: HWND,
        dc: HDC,
        v: &HostView,
        l: &Layout,
        side_only: bool,
    ) {
        if self.dcomp.is_some() {
            if self.paint_host_dcomp(host, v, l, side_only).is_ok() {
                return;
            }
            if !self.dcomp_retried {
                self.dcomp_retried = true;
                self.dcomp = None;
                self.dcomp = DCompSurface::new(&self.factory, host);
                if self.dcomp.is_some() && self.paint_host_dcomp(host, v, l, side_only).is_ok() {
                    return;
                }
            }
            self.dcomp = None;
            if self.glass_host {
                // DComp 永久降级到 GDI DCRenderTarget 时立即关闭宿主玻璃，防止 GDI(alpha=0) 把窗口画透明。
                self.glass_host = false;
                desktop::disable_glass_host(host);
                client::set_pane_glass(false);
            }
        }
        self.paint_host_dc(host, dc, v, l, side_only);
    }

    pub unsafe fn paint_host_dc(
        &mut self,
        host: HWND,
        dc: HDC,
        v: &HostView,
        l: &Layout,
        side_only: bool,
    ) {
        let prev = self.active_dcomp.replace(false);
        let mut r = rect(host);
        if side_only {
            r.right = r.right.min(l.side_px).max(r.left + 1);
        }
        let dpi = l.dpi as u32;
        if self.begin(dc, r, dpi) {
            let p = palette(v.dark);
            self.dc.Clear(Some(&color(p.frame)));
            self.draw_host_body(v, l, p);
            self.finish(host);
        }
        self.active_dcomp.set(prev);
    }

    unsafe fn paint_host_dcomp(
        &mut self,
        host: HWND,
        v: &HostView,
        l: &Layout,
        side_only: bool,
    ) -> Result<()> {
        let r = rect(host);
        if r.right <= r.left || r.bottom <= r.top {
            return Ok(());
        }
        let dpi_u = (l.dpi as u32).max(96);
        let dpi_f = dpi_u as f32;
        self.current_dpi.set(dpi_u);
        let p = palette(v.dark);
        let want_bg = compute_surface_bg(
            p.frame,
            self.glass_host,
            l.show_vacant,
            v.active_item.as_ref(),
            l.side_px,
        );
        let (dxgi_surf, target_bmp, extra_clip) = {
            let Some(d) = &mut self.dcomp else {
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                    0x80004005u32 as i32,
                )));
            };
            d.ensure_size(r.right, r.bottom)?;
            if d.filled_bg != Some(want_bg) || (!l.show_vacant && d.dirty_outer) {
                d.fill_surface_bg(want_bg)?;
            }
            if l.show_vacant {
                d.dirty_outer = true;
            }
            let update_w = if side_only {
                r.right.min(l.side_px).max(1)
            } else {
                r.right
            };
            let update_h = r.bottom;
            d.begin_region(update_w, update_h, dpi_f, want_bg)?
        };
        let prev = self.active_dcomp.replace(true);
        self.draw_host_body(v, l, p);
        self.active_dcomp.set(prev);
        let Some(d) = &mut self.dcomp else {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x80004005u32 as i32,
            )));
        };
        d.end_region(dxgi_surf, target_bmp, extra_clip)
    }

    unsafe fn draw_host_body(&mut self, v: &HostView, l: &Layout, p: Palette) {

        // 右侧承载区（空态或独立/失败态）从 (side_dip, 0) 铺满，左侧带 20 DIP 圆角衔接外框
        let side_dip = side_width(v.collapsed) as f32;
        if l.show_vacant {
            let gw = (l.w_dip - side_dip).max(0.0);
            if gw > 0.0 {
                self.fill([side_dip, 0.0, gw + 24.0, l.h_dip], 20.0, p.ground);
            }
            self.draw_win_buttons(l, v, p);
            let cx = side_dip + gw / 2.0;
            let cy = l.h_dip / 2.0;
            if let Some(item) = &v.active_item {
                self.draw_platform_badge(cx - 22.0, cy - 96.0, 44.0, item.kind, item.label);
                self.text(&item.name, [side_dip + 24.0, cy - 40.0, (gw - 48.0).max(0.0), 30.0], F_HERO, p.ink);
                let account_msg = item
                    .account_failure
                    .map(|reason| format!("账号未识别：{reason}"));
                if let Some(err) = item.failed.as_deref() {
                    self.text(err, [side_dip + 24.0, cy - 6.0, (gw - 48.0).max(0.0), 26.0], F_SUB_C, p.danger);
                } else if let Some(msg) = account_msg.as_deref() {
                    self.text(msg, [side_dip + 24.0, cy - 6.0, (gw - 48.0).max(0.0), 26.0], F_SUB_C, p.danger);
                } else {
                    let msg = format!("{} 正在独立运行。接入后，可以在侧栏切换到这个窗口。", item.label);
                    self.text(&msg, [side_dip + 24.0, cy - 6.0, (gw - 48.0).max(0.0), 26.0], F_SUB_C, p.minor);
                }
                if let Some(btn) = l.hero_primary {
                    let bg = if v.hover == Hit::HeroPrimary { p.indicator } else { p.accent };
                    self.fill(btn, 19.0, bg);
                    let label = if item.failed.is_some() && item.needs_elevation {
                        "以管理员身份重启"
                    } else if item.failed.is_some() {
                        "重新接入"
                    } else {
                        "接入窗口"
                    };
                    self.text(label, btn, F_BTN, p.on_accent);
                    if v.keyboard_focus && v.focus == Hit::HeroPrimary {
                        self.stroke([btn[0] - 2.0, btn[1] - 2.0, btn[2] + 4.0, btn[3] + 4.0], 21.0, 2.0, p.focus);
                    }
                }
                if let Some(btn) = l.hero_secondary {
                    let bg = if v.hover == Hit::HeroSecondary { p.hover } else { p.muted };
                    self.fill(btn, 19.0, bg);
                    let label = format!("一键接入全部 ({})", v.pending_free);
                    self.text(&label, btn, F_BTN, p.ink);
                    if v.keyboard_focus && v.focus == Hit::HeroSecondary {
                        self.stroke([btn[0] - 2.0, btn[1] - 2.0, btn[2] + 4.0, btn[3] + 4.0], 21.0, 2.0, p.focus);
                    }
                }
                if let Some(btn) = l.hero_link {
                    if v.hover == Hit::HeroLink {
                        self.fill(btn, 15.0, p.hover);
                    }
                    let link_label = if account_msg.is_some() {
                        "重新识别账号"
                    } else {
                        "定位独立窗口"
                    };
                    self.text(link_label, btn, F_BTN, p.accent);
                    if v.keyboard_focus && v.focus == Hit::HeroLink {
                        self.stroke(btn, 15.0, 2.0, p.focus);
                    }
                }
            } else {
                self.draw_app_emblem(cx, cy - 82.0, p);
                self.text("添加第一个窗口", [side_dip + 24.0, cy - 40.0, (gw - 48.0).max(0.0), 30.0], F_HERO, p.ink);
                self.text(
                    "选择微信、QQ、飞书系或钉钉，把已登录的窗口放到这里。",
                    [side_dip + 24.0, cy - 6.0, (gw - 48.0).max(0.0), 26.0],
                    F_SUB_C,
                    p.minor,
                );
                if let Some(btn) = l.hero_primary {
                    let bg = if v.hover == Hit::HeroPrimary { p.indicator } else { p.accent };
                    self.fill(btn, 19.0, bg);
                    self.text("添加账号", btn, F_BTN, p.on_accent);
                    if v.keyboard_focus && v.focus == Hit::HeroPrimary {
                        self.stroke([btn[0] - 2.0, btn[1] - 2.0, btn[2] + 4.0, btn[3] + 4.0], 21.0, 2.0, p.focus);
                    }
                }
                if let Some(btn) = l.hero_secondary {
                    let bg = if v.hover == Hit::HeroSecondary { p.hover } else { p.muted };
                    self.fill(btn, 19.0, bg);
                    self.text("重新查找窗口", btn, F_BTN, p.ink);
                    if v.keyboard_focus && v.focus == Hit::HeroSecondary {
                        self.stroke([btn[0] - 2.0, btn[1] - 2.0, btn[2] + 4.0, btn[3] + 4.0], 21.0, 2.0, p.focus);
                    }
                }
                if v.qq_classic_count > 0 {
                    let bw = (gw - 48.0).min(388.0).max(0.0);
                    let bh = 52.0;
                    let by = (cy + 134.0).min(l.h_dip - bh - 12.0).max(cy + 122.0);
                    self.draw_qq_classic_banner([cx - bw / 2.0, by, bw, bh], v.qq_classic_count, p);
                }
            }
        }

        // 悬浮栏柔和投影（浅色 0 8 16 #3B5D8B19，深色 0 10 20 #00000066；绝不画白色描边）
        if !p.high_contrast {
            let shadow_rgb = if p.dark { 0x000000 } else { 0x3B5D8B };
            let layers: &[(f32, f32, f32)] = if p.dark {
                &[(3.0, 5.0, 0.14), (6.0, 8.0, 0.10), (9.0, 10.0, 0.06)]
            } else {
                &[(2.0, 3.0, 0.05), (4.0, 6.0, 0.035), (7.0, 9.0, 0.02)]
            };
            for &(spread, dy, alpha) in layers {
                self.fill_a(
                    [
                        l.rail[0] - spread * 0.4,
                        l.rail[1] + dy - spread * 0.2,
                        l.rail[2] + spread * 0.8,
                        l.rail[3] + spread * 0.5,
                    ],
                    l.rail_radius + spread * 0.3,
                    shadow_rgb,
                    alpha,
                );
            }
        }

        // 悬浮栏主体（无白色描边/内高光）
        self.fill(l.rail, l.rail_radius, p.rail);
        if p.high_contrast {
            self.stroke(l.rail, l.rail_radius, 1.5, p.divider);
        }

        // 顶部折叠按钮与展开标题
        let ta = if v.reduced_motion { 1.0 } else { v.text_alpha.clamp(0.0, 1.0) };
        if !v.collapsed {
            self.text_a("我的账号", l.rail_title, F_TITLE, p.ink, ta);
        }
        if v.hover == Hit::Fold || v.pressed == Hit::Fold {
            self.fill(l.fold_btn, 20.0, p.rail_hover);
        }
        self.draw_fold_icon(
            l.fold_btn[0] + l.fold_btn[2] / 2.0,
            l.fold_btn[1] + l.fold_btn[3] / 2.0,
            v.collapsed,
            p.rail_icon,
        );
        if v.keyboard_focus && v.focus == Hit::Fold {
            self.stroke(
                [l.fold_btn[0] + 1.5, l.fold_btn[1] + 1.5, l.fold_btn[2] - 3.0, l.fold_btn[3] - 3.0],
                18.5,
                2.0,
                p.focus,
            );
        }

        // 账号滚动区裁剪绘制
        self.active_target().0.PushAxisAlignedClip(
            &D2D_RECT_F {
                left: l.account_clip[0],
                top: l.account_clip[1],
                right: l.account_clip[0] + l.account_clip[2],
                bottom: l.account_clip[1] + l.account_clip[3],
            },
            D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
        );

        for (idx, item) in v.visible_items.iter().enumerate() {
            let Some(&row) = l.account_rows.get(idx) else {
                continue;
            };
            if row[1] + row[3] < l.account_clip[1] || row[1] > l.account_clip[1] + l.account_clip[3] {
                continue;
            }
            let is_active = v.active_id == Some(item.id);
            let is_hover = v.hover == Hit::Account(idx);
            let is_pressed = v.pressed == Hit::Account(idx);
            let is_dragging = v.drag.is_some_and(|(id, _)| id == item.id);
            let drop_target = v.drag.is_some_and(|(id, target)| id != item.id && target == idx);

            if !v.collapsed && (is_active || is_hover || drop_target) {
                self.fill(row, 0.0, p.rail_hover);
            }
            if drop_target {
                self.fill([row[0] + 8.0, row[1], row[2] - 16.0, 2.5], 1.2, p.indicator);
            }

            let tile_base = 40.0f32;
            let scale_k = if v.reduced_motion {
                1.0
            } else if let Some(&anim_s) = v.tile_scales.get(&item.id) {
                anim_s
            } else if is_pressed {
                0.97
            } else if is_hover {
                1.09
            } else {
                1.0
            };
            let tile_s = tile_base * scale_k;
            let tile_cx = if v.collapsed {
                row[0] + row[2] / 2.0
            } else {
                row[0] + 16.0 + tile_base / 2.0
            };
            let tile_cy = row[1] + row[3] / 2.0;
            let tile = [tile_cx - tile_s / 2.0, tile_cy - tile_s / 2.0, tile_s, tile_s];

            if is_active {
                let ring = [tile[0] - 1.5, tile[1] - 1.5, tile[2] + 3.0, tile[3] + 3.0];
                self.stroke(ring, (tile_s + 3.0) / 2.0, 3.0, p.indicator);
            }

            let tile_alpha = if is_dragging {
                0.48
            } else if !item.embedded {
                0.68
            } else {
                1.0
            };
            self.draw_item_avatar(item, tile, tile_base, tile_alpha);

            // 右下角 17 DIP 平台小标
            self.draw_platform_badge(
                tile[0] + tile[2] - 14.0,
                tile[1] + tile[3] - 14.0,
                17.0,
                item.kind,
                item.label,
            );

            // 独立窗口右上角 ↗ 标记；已接入有未读时右上角红数字角标(高18)或红点(9)
            if !item.embedded {
                let mark = [tile[0] + tile[2] - 14.0, tile[1] - 5.0, 18.0, 18.0];
                self.fill(mark, 9.0, p.muted);
                self.text("↗", mark, F_TINY_C, p.ink);
            } else if item.unread {
                if item.count > 0 {
                    let label = if item.count > 99 {
                        "99+".to_owned()
                    } else {
                        item.count.to_string()
                    };
                    let bw = if label.len() >= 3 {
                        28.0
                    } else if label.len() == 2 {
                        22.0
                    } else {
                        18.0
                    };
                    let bx = (tile[0] + tile[2] - bw + 6.0).min(row[0] + row[2] - bw - 2.0);
                    let by = (tile[1] - 5.0).max(row[1] + 1.0);
                    self.fill([bx, by, bw, 18.0], 9.0, p.badge);
                    self.text(&label, [bx, by, bw, 18.0], F_BADGE, 0xFFFFFF);
                } else {
                    let cx = (tile[0] + tile[2] - 1.5).min(row[0] + row[2] - 6.0);
                    let cy = (tile[1] + 2.5).max(row[1] + 5.5);
                    self.dot(cx, cy, 4.5, p.badge);
                }
            }

            if !v.collapsed {
                let tx = row[0] + 16.0 + 40.0 + 11.0;
                let tw = (row[0] + row[2] - tx - 12.0).max(0.0);
                self.text_a(
                    &item.name,
                    [tx, row[1] + 9.0, tw, 22.0],
                    if is_active { F_ACC_BOLD } else { F_ACC },
                    p.ink,
                    ta,
                );
                self.text_a(
                    &item.status,
                    [tx, row[1] + 32.0, tw, 18.0],
                    F_SUB,
                    if item.failed.is_some() { p.danger } else { p.minor },
                    ta,
                );
            }

            if v.keyboard_focus && v.focus == Hit::Account(idx) {
                self.stroke([row[0] + 3.0, row[1] + 2.0, row[2] - 6.0, row[3] - 4.0], 14.0, 2.0, p.focus);
            }
        }

        if let Some(btn) = l.no_unread_btn {
            if v.hover == Hit::NoUnreadReset {
                self.fill(btn, 14.0, p.rail_hover);
            }
            self.text("✓ 无未读", btn, F_SUB_C, p.rail_icon);
            if v.keyboard_focus && v.focus == Hit::NoUnreadReset {
                self.stroke(btn, 14.0, 2.0, p.focus);
            }
        }

        // 添加账号按钮（虚线圆 + 符号，可滚达）
        let add_r = l.add_btn;
        if add_r[1] + add_r[3] >= l.account_clip[1] && add_r[1] <= l.account_clip[1] + l.account_clip[3] {
            if !v.collapsed && v.hover == Hit::Add {
                self.fill(add_r, 0.0, p.rail_hover);
            }
            let cx = if v.collapsed {
                add_r[0] + add_r[2] / 2.0
            } else {
                add_r[0] + 16.0 + 20.0
            };
            let cy = add_r[1] + add_r[3] / 2.0;
            if v.collapsed && v.hover == Hit::Add {
                self.fill([cx - 20.0, cy - 20.0, 40.0, 40.0], 20.0, p.rail_hover);
            }
            let (rt, cache) = self.active_target();
            cache.brush.SetColor(&color_a(p.rail_icon, 0.5));
            let mut center = D2D1_ELLIPSE::default().point;
            center.X = cx;
            center.Y = cy;
            rt.DrawEllipse(
                &D2D1_ELLIPSE {
                    point: center,
                    radiusX: 19.2,
                    radiusY: 19.2,
                },
                &cache.brush,
                1.5,
                self.dashed.as_ref(),
            );
            self.draw_plus_icon(cx, cy, 6.5, p.rail_icon);
            if !v.collapsed {
                self.text_a("添加账号", [add_r[0] + 67.0, add_r[1], add_r[2] - 78.0, add_r[3]], F_MENU, p.rail_icon, ta);
            }
            if v.keyboard_focus && v.focus == Hit::Add {
                self.stroke([add_r[0] + 3.0, add_r[1] + 2.0, add_r[2] - 6.0, add_r[3] - 4.0], 14.0, 2.0, p.focus);
            }
        }

        self.active_target().0.PopAxisAlignedClip();

        // 底部固定操作区：场景启动、只看未读、下一个未读、分隔线、设置
        for (hit, btn, active_on, label) in [
            (Hit::Scenarios, l.scenarios_btn, false, "场景启动"),
            (Hit::Filter, l.filter_btn, v.only_unread, if v.only_unread { "显示全部" } else { "只看未读" }),
            (Hit::NextUnread, l.next_btn, false, "下一个未读"),
            (Hit::Settings, l.settings_btn, false, "设置"),
        ] {
            let hovered = v.hover == hit;
            if active_on || hovered {
                self.fill(btn, 20.0, p.rail_hover);
            }
            if active_on {
                self.stroke(
                    [btn[0] + 0.75, btn[1] + 0.75, btn[2] - 1.5, btn[3] - 1.5],
                    19.25,
                    1.5,
                    p.indicator,
                );
            }
            let icon_rgb = if active_on { p.indicator } else { p.rail_icon };
            let icx = if v.collapsed { btn[0] + btn[2] / 2.0 } else { btn[0] + 26.0 };
            let icy = btn[1] + btn[3] / 2.0;
            match hit {
                Hit::Scenarios => self.draw_scenario_icon(icx, icy, icon_rgb),
                Hit::Filter => self.draw_inbox_icon(icx, icy, icon_rgb, if active_on { 2.2 } else { 1.65 }),
                Hit::NextUnread => self.draw_next_icon(icx, icy, icon_rgb),
                Hit::Settings => self.draw_settings_icon(icx, icy, icon_rgb),
                _ => {}
            }
            if !v.collapsed {
                self.text_a(label, [btn[0] + 49.0, btn[1], btn[2] - 58.0, btn[3]], F_MENU, if active_on { p.indicator } else { p.ink }, ta);
            }
            if hit == Hit::Settings && v.update_available {
                let (dx, dy) = if v.collapsed {
                    (btn[0] + btn[2] - 9.0, btn[1] + 9.0)
                } else {
                    (btn[0] + btn[2] - 12.0, btn[1] + 10.0)
                };
                let ring = if hovered { p.rail_hover } else { p.rail };
                self.dot(dx, dy, 4.8, ring);
                self.dot(dx, dy, 3.4, p.badge);
            }
            if v.keyboard_focus && v.focus == hit {
                self.stroke([btn[0] + 1.5, btn[1] + 1.5, btn[2] - 3.0, btn[3] - 3.0], 18.5, 2.0, p.focus);
            }
        }
        self.fill([l.rail[0] + 14.0, l.divider_y, l.rail[2] - 28.0, 1.0], 0.0, p.divider);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PopoverIcon {
    None,
    Switch,
    Edit,
    Pin,
    Locate,
    Detach,
    Dock,
    Restore,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    Scenario,
    Exit,
}

impl Canvas {
    pub(crate) unsafe fn draw_item_avatar(
        &mut self,
        item: &ItemView,
        box_: [f32; 4],
        dip_base: f32,
        alpha: f32,
    ) {
        let pic_bmp = match item.badge_mode {
            desktop::BadgeMode::Account => item
                .account_avatar
                .as_ref()
                .and_then(|bytes| self.mem_avatar_bitmap(bytes, dip_base)),
            desktop::BadgeMode::Local => item
                .avatar_path
                .as_deref()
                .and_then(|path| self.avatar_bitmap(path, dip_base)),
            desktop::BadgeMode::Initial => None,
        };
        if let Some(bmp) = pic_bmp {
            self.active_target().0.DrawBitmap(
                &bmp,
                Some(&D2D_RECT_F {
                    left: box_[0],
                    top: box_[1],
                    right: box_[0] + box_[2],
                    bottom: box_[1] + box_[3],
                }),
                alpha,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
            return;
        }
        self.fill_a(box_, box_[2] / 2.0, item.tint, alpha);
        let font = if box_[2] >= 36.0 { F_AVATAR } else { F_BADGE };
        self.text_a(&item.badge_text, box_, font, 0xFFFFFF, alpha);
    }

    pub(crate) unsafe fn draw_menu_icon(&self, icon: PopoverIcon, cx: f32, cy: f32, rgb: u32) {
        match icon {
            PopoverIcon::None => {}
            PopoverIcon::Switch => self.draw_fold_icon(cx, cy, true, rgb),
            PopoverIcon::Edit => {
                self.line(cx - 5.5, cy + 5.5, cx + 4.5, cy - 4.5, 1.5, rgb);
                self.line(cx - 5.5, cy + 5.5, cx - 2.0, cy + 5.5, 1.4, rgb);
                self.line(cx + 1.5, cy - 4.5, cx + 4.5, cy - 1.5, 1.4, rgb);
            }
            PopoverIcon::Pin => {
                self.line(cx - 5.5, cy + 5.5, cx + 1.0, cy - 1.0, 1.5, rgb);
                self.stroke([cx - 1.5, cy - 6.0, 7.5, 7.5], 2.0, 1.5, rgb);
            }
            PopoverIcon::Locate => {
                self.stroke([cx - 7.0, cy - 5.5, 14.0, 10.0], 1.8, 1.5, rgb);
                self.line(cx, cy + 4.5, cx, cy + 7.0, 1.5, rgb);
                self.line(cx - 3.5, cy + 7.0, cx + 3.5, cy + 7.0, 1.5, rgb);
            }
            PopoverIcon::Detach => {
                self.stroke([cx - 6.5, cy - 4.5, 11.0, 11.0], 2.0, 1.5, rgb);
                self.line(cx - 1.0, cy + 1.0, cx + 6.5, cy - 6.5, 1.5, rgb);
                self.line(cx + 2.0, cy - 6.5, cx + 6.5, cy - 6.5, 1.5, rgb);
                self.line(cx + 6.5, cy - 6.5, cx + 6.5, cy - 2.0, 1.5, rgb);
            }
            PopoverIcon::Dock => {
                self.stroke([cx - 6.5, cy - 4.5, 11.0, 11.0], 2.0, 1.5, rgb);
                self.line(cx + 6.5, cy - 6.5, cx - 1.0, cy + 1.0, 1.5, rgb);
                self.line(cx - 1.0, cy + 1.0, cx + 3.5, cy + 1.0, 1.5, rgb);
                self.line(cx - 1.0, cy + 1.0, cx - 1.0, cy - 3.5, 1.5, rgb);
            }
            PopoverIcon::Restore => {
                self.stroke([cx - 6.5, cy - 5.5, 13.0, 11.0], 2.0, 1.5, rgb);
                self.line(cx - 6.5, cy - 2.0, cx + 6.5, cy - 2.0, 1.3, rgb);
            }
            PopoverIcon::ThemeSystem => {
                self.stroke([cx - 7.0, cy - 5.5, 14.0, 10.0], 1.8, 1.5, rgb);
                self.line(cx - 3.0, cy + 6.5, cx + 3.0, cy + 6.5, 1.5, rgb);
            }
            PopoverIcon::ThemeLight => {
                self.stroke([cx - 3.5, cy - 3.5, 7.0, 7.0], 3.5, 1.5, rgb);
                for deg in [0.0f32, 45.0, 90.0, 135.0, 180.0, 225.0, 270.0, 315.0] {
                    let rad = deg.to_radians();
                    self.line(cx + rad.cos() * 5.6, cy + rad.sin() * 5.6, cx + rad.cos() * 7.6, cy + rad.sin() * 7.6, 1.3, rgb);
                }
            }
            PopoverIcon::ThemeDark => {
                self.stroke([cx - 5.5, cy - 5.5, 11.0, 11.0], 5.5, 1.5, rgb);
                self.line(cx - 1.0, cy - 5.0, cx + 3.5, cy + 3.5, 1.3, rgb);
            }
            PopoverIcon::Scenario => {
                self.line(cx + 2.6, cy - 7.2, cx - 3.6, cy + 0.8, 1.7, rgb);
                self.line(cx - 3.6, cy + 0.8, cx + 1.0, cy + 0.8, 1.7, rgb);
                self.line(cx + 1.0, cy + 0.8, cx - 2.6, cy + 7.2, 1.7, rgb);
            }
            PopoverIcon::Exit => {
                self.line(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0, 1.6, rgb);
                self.line(cx + 5.0, cy - 5.0, cx - 5.0, cy + 5.0, 1.6, rgb);
            }
        }
    }
}

pub enum PopoverRow {
    Header(&'static str),
    Note(String),
    Identity {
        title: String,
        subtitle: String,
    },
    Divider,
    Action {
        id: usize,
        label: &'static str,
        icon: PopoverIcon,
        checked: bool,
        toggle: Option<bool>,
        danger: bool,
    },
    UnreadAccount {
        id: usize,
        kind: Kind,
        label: String,
        badge: String,
    },
}

impl PopoverRow {
    fn height(&self) -> f32 {
        match self {
            Self::Header(_) => 26.0,
            Self::Note(_) => 30.0,
            Self::Identity { .. } => 56.0,
            Self::Divider => 9.0,
            Self::Action { .. } | Self::UnreadAccount { .. } => 36.0,
        }
    }
    fn action_id(&self) -> Option<usize> {
        match self {
            Self::Action { id, .. } | Self::UnreadAccount { id, .. } => Some(*id),
            _ => None,
        }
    }
}

struct PopoverState {
    rows: Vec<PopoverRow>,
    dark: bool,
    hover: Option<usize>,
    result: Option<usize>,
    done: bool,
    canvas: Canvas,
}

fn popover_hit(rows: &[PopoverRow], dip_y: f32) -> Option<usize> {
    let mut y = 6.0;
    for (i, row) in rows.iter().enumerate() {
        let h = row.height();
        if dip_y >= y && dip_y < y + h {
            return row.action_id().map(|_| i);
        }
        y += h;
    }
    None
}

unsafe fn paint_popover(w: HWND, dc: HDC, st: &mut PopoverState) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let scale_dip = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * scale_dip, r.bottom as f32 * scale_dip);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if p.high_contrast {
        st.canvas.stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 14.0, 1.5, p.divider);
    } else if !p.dark {
        st.canvas.stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 14.0, 1.0, p.divider);
    }
    let mut y = 6.0;
    for (i, row) in st.rows.iter().enumerate() {
        let h = row.height();
        match row {
            PopoverRow::Header(title) => {
                st.canvas.text(title, [12.0, y + 2.0, cw - 24.0, h - 2.0], F_SUB, p.minor);
            }
            PopoverRow::Note(text) => {
                st.canvas.text(text, [12.0, y + 2.0, cw - 24.0, h - 4.0], F_SUB, p.danger);
            }
            PopoverRow::Identity { title, subtitle } => {
                st.canvas.text(title, [12.0, y + 7.0, cw - 24.0, 22.0], F_ACC, p.ink);
                st.canvas.text(subtitle, [12.0, y + 29.0, cw - 24.0, 18.0], F_SUB, p.minor);
                st.canvas.fill([12.0, y + h - 1.0, cw - 24.0, 1.0], 0.0, p.divider);
            }
            PopoverRow::Divider => {
                st.canvas.fill([12.0, y + 4.0, cw - 24.0, 1.0], 0.0, p.divider);
            }
            PopoverRow::Action {
                label,
                icon,
                checked,
                toggle,
                danger,
                ..
            } => {
                let hovered = st.hover == Some(i);
                if hovered {
                    st.canvas.fill([6.0, y + 1.0, cw - 12.0, h - 2.0], 10.0, p.hover);
                }
                let text_rgb = if *danger {
                    p.danger
                } else if *checked {
                    p.accent
                } else {
                    p.ink
                };
                let text_x = if *icon != PopoverIcon::None {
                    st.canvas.draw_menu_icon(*icon, 20.5, y + h / 2.0, text_rgb);
                    41.0 // 左边 12 + 图标 17 + 间距 12
                } else {
                    14.0
                };
                let right_pad = if toggle.is_some() { 56.0 } else { 14.0 };
                st.canvas.text(
                    label,
                    [text_x, y, (cw - text_x - right_pad).max(0.0), h],
                    F_MENU,
                    text_rgb,
                );
                if let Some(on) = *toggle {
                    let (tw, th) = (36.0, 20.0);
                    let tx = cw - 14.0 - tw;
                    let ty = y + (h - th) / 2.0;
                    st.canvas.fill([tx, ty, tw, th], th / 2.0, if on { p.accent } else { p.minor });
                    let knob_x = if on { tx + tw - 10.0 } else { tx + 10.0 };
                    st.canvas.dot(knob_x, ty + th / 2.0, 7.0, if on { p.on_accent } else { p.paper });
                } else if *checked {
                    st.canvas.dot(cw - 18.0, y + h / 2.0, 3.5, p.accent);
                }
            }
            PopoverRow::UnreadAccount {
                kind,
                label,
                badge,
                ..
            } => {
                let hovered = st.hover == Some(i);
                if hovered {
                    st.canvas.fill([6.0, y + 1.0, cw - 12.0, h - 2.0], 10.0, p.hover);
                }
                st.canvas.draw_platform_badge(
                    13.0,
                    y + (h - 16.0) / 2.0,
                    16.0,
                    *kind,
                    label,
                );
                let bw = (st.canvas.measure_text(badge, F_BADGE) + 12.0).clamp(20.0, 62.0);
                let bh = 18.0;
                let bx = cw - 12.0 - bw;
                let by = y + (h - bh) / 2.0;
                st.canvas.fill([bx, by, bw, bh], bh / 2.0, p.badge);
                st.canvas.text(badge, [bx, by, bw, bh], F_BADGE, 0xFFFFFF);
                let text_x = 37.0;
                let text_w = (bx - text_x - 8.0).max(0.0);
                st.canvas.text(label, [text_x, y, text_w, h], F_MENU, p.ink);
            }
        }
        y += h;
    }
    st.canvas.finish(w);
}

unsafe extern "system" fn popover_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut PopoverState;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_popover(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_popover(w, wp as HDC, st);
            return 0;
        }
        WM_MOUSEMOVE => {
            let mut ev = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: w,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut ev);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let py = ((lp >> 16) as i16 as f32) * 96.0 / dpi;
            let hit = popover_hit(&st.rows, py);
            if st.hover != hit {
                st.hover = hit;
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            if st.hover.take().is_some() {
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let py = ((lp >> 16) as i16 as f32) * 96.0 / dpi;
            if let Some(idx) = popover_hit(&st.rows, py) {
                st.result = st.rows[idx].action_id();
            }
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
            return 0;
        }
        WM_KEYDOWN => {
            let key = wp as u16;
            if key == VK_ESCAPE {
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
                return 0;
            }
            if key == VK_RETURN || key == VK_SPACE {
                if let Some(idx) = st.hover {
                    st.result = st.rows[idx].action_id();
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                return 0;
            }
            if key == VK_UP || key == VK_DOWN {
                let actions: Vec<usize> = st
                    .rows
                    .iter()
                    .enumerate()
                    .filter_map(|(i, r)| r.action_id().map(|_| i))
                    .collect();
                if !actions.is_empty() {
                    let next = match st.hover.and_then(|h| actions.iter().position(|&a| a == h)) {
                        Some(pos) if key == VK_DOWN => actions[(pos + 1) % actions.len()],
                        Some(pos) => actions[(pos + actions.len() - 1) % actions.len()],
                        None if key == VK_DOWN => actions[0],
                        None => *actions.last().unwrap(),
                    };
                    st.hover = Some(next);
                    InvalidateRect(w, null(), 0);
                }
                return 0;
            }
        }
        WM_ACTIVATE if wp as u16 == WA_INACTIVE as u16 => {
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
            return 0;
        }
        WM_CLOSE => {
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
            return 0;
        }
        _ => (),
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn clamp_to_monitor(x: i32, y: i32, w: i32, h: i32, pt: POINT) -> (i32, i32) {
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(mon, &mut info) == 0 {
        return (x, y);
    }
    let work = info.rcWork;
    let margin = 8;
    let cx = x.clamp(
        work.left + margin,
        (work.right - w - margin).max(work.left + margin),
    );
    let cy = y.clamp(
        work.top + margin,
        (work.bottom - h - margin).max(work.top + margin),
    );
    (cx, cy)
}

pub unsafe fn show_popover_sized(
    host: HWND,
    dark: bool,
    title: &str,
    rows: Vec<PopoverRow>,
    anchor: Option<RECT>,
    dip_width: i32,
    side_anchor: bool,
) -> Option<usize> {
    let Ok(canvas) = Canvas::new() else {
        return None;
    };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Popover");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(popover_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let mut actual_dip_w = dip_width as f32;
    for row in &rows {
        match row {
            PopoverRow::Action { label, icon, toggle, .. } => {
                let extra = if *icon != PopoverIcon::None { 56.0 } else { 30.0 }
                    + if toggle.is_some() { 48.0 } else { 0.0 };
                actual_dip_w = actual_dip_w.max(canvas.measure_text(label, F_MENU) + extra);
            }
            PopoverRow::UnreadAccount { label, badge, .. } => {
                let bw = (canvas.measure_text(badge, F_BADGE) + 12.0).clamp(20.0, 62.0);
                let need = (37.0 + canvas.measure_text(label, F_MENU) + 12.0 + bw + 14.0).min(320.0);
                actual_dip_w = actual_dip_w.max(need);
            }
            PopoverRow::Header(title) => {
                actual_dip_w = actual_dip_w.max((canvas.measure_text(title, F_SUB) + 24.0).min(336.0));
            }
            // 长账号名或诊断说明在窄菜单里不再被省略号吞掉，菜单随内容适度加宽。
            PopoverRow::Note(text) => {
                actual_dip_w = actual_dip_w.max((canvas.measure_text(text, F_SUB) + 24.0).min(336.0));
            }
            PopoverRow::Identity { title, subtitle } => {
                let need = canvas
                    .measure_text(title, F_ACC)
                    .max(canvas.measure_text(subtitle, F_SUB))
                    + 24.0;
                actual_dip_w = actual_dip_w.max(need.min(336.0));
            }
            PopoverRow::Divider => {}
        }
    }
    let total_dip_h: f32 = 12.0 + rows.iter().map(PopoverRow::height).sum::<f32>();
    let pw = scale(actual_dip_w.ceil() as i32, dpi);
    let ph = scale(total_dip_h.ceil() as i32, dpi);
    let (raw_x, raw_y, ref_pt) = if let Some(br) = anchor {
        let gap = scale(8, dpi);
        if side_anchor {
            (br.right + gap, br.top, POINT { x: br.right, y: br.top })
        } else {
            (br.left, br.top - ph - gap, POINT { x: br.left, y: br.top })
        }
    } else {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        (pt.x, pt.y - ph, pt)
    };
    let (x, y) = clamp_to_monitor(raw_x, raw_y, pw, ph, ref_pt);
    let mut state = PopoverState {
        rows,
        dark,
        hover: None,
        result: None,
        done: false,
        canvas,
    };
    let pop = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        cls,
        wide(title).as_ptr(),
        WS_POPUP | WS_CLIPCHILDREN,
        x,
        y,
        pw,
        ph,
        host,
        null_mut(),
        module,
        null(),
    );
    if pop.is_null() {
        return None;
    }
    SetWindowLongPtrW(pop, GWLP_USERDATA, (&mut state as *mut PopoverState) as isize);
    apply_rounded_window(pop, dark, palette(dark));
    ShowWindow(pop, SW_SHOW);
    SetForegroundWindow(pop);
    SetFocus(pop);
    let mut msg = MSG::default();
    while !state.done && IsWindow(pop) != 0 && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    if IsWindow(pop) != 0 {
        SetWindowLongPtrW(pop, GWLP_USERDATA, 0);
        DestroyWindow(pop);
    }
    state.result
}

pub unsafe fn show_popover(
    host: HWND,
    dark: bool,
    title: &str,
    rows: Vec<PopoverRow>,
    anchor: Option<RECT>,
) -> Option<usize> {
    show_popover_sized(host, dark, title, rows, anchor, 224, false)
}

// 无焦点身份提示卡（收起态悬停或键盘聚焦账号时在右侧显示完整名称与状态，绝不夺焦点）。
struct HoverCardData {
    dark: bool,
    title: String,
    subtitle: String,
    canvas: Canvas,
}

unsafe fn paint_hover_card(w: HWND, dc: HDC, st: &mut HoverCardData) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if st.canvas.begin(dc, r, dpi) {
        let s = 96.0 / dpi as f32;
        let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
        let p = palette(st.dark);
        st.canvas.clear(p.paper);
        if !p.dark || p.high_contrast {
            st.canvas.stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 14.0, 1.0, p.divider);
        }
        st.canvas.text(&st.title, [14.0, 10.0, (cw - 28.0).max(0.0), 22.0], F_ACC, p.ink);
        st.canvas.text(&st.subtitle, [14.0, 32.0, (cw - 28.0).max(0.0), 20.0], F_SUB, p.minor);
        st.canvas.finish(w);
    }
}

unsafe extern "system" fn hover_card_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut HoverCardData;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_NCHITTEST => return HTTRANSPARENT as isize,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_hover_card(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_hover_card(w, wp as HDC, st);
            return 0;
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(w, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub struct HoverCard {
    hwnd: HWND,
    shown_key: Option<(u64, bool)>,
}

impl HoverCard {
    pub fn new() -> Self {
        Self {
            hwnd: null_mut(),
            shown_key: None,
        }
    }

    pub unsafe fn show(
        &mut self,
        host: HWND,
        dark: bool,
        account_id: u64,
        title: &str,
        subtitle: &str,
        anchor: RECT,
    ) {
        if self.hwnd.is_null() || IsWindow(self.hwnd) == 0 {
            let Ok(canvas) = Canvas::new() else { return };
            let module = GetModuleHandleW(null());
            let cls = w!("FocusWindow.HoverCard");
            let wc = WNDCLASSW {
                hInstance: module,
                lpfnWndProc: Some(hover_card_proc),
                lpszClassName: cls,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let data = Box::into_raw(Box::new(HoverCardData {
                dark,
                title: title.to_owned(),
                subtitle: subtitle.to_owned(),
                canvas,
            }));
            let w = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                cls,
                w!("账号提示"),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                host,
                null_mut(),
                module,
                null(),
            );
            if w.is_null() {
                drop(Box::from_raw(data));
                return;
            }
            SetWindowLongPtrW(w, GWLP_USERDATA, data as isize);
            apply_rounded_window(w, dark, palette(dark));
            self.hwnd = w;
        }
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut HoverCardData;
        if ptr.is_null() {
            return;
        }
        let st = &mut *ptr;
        if st.dark != dark {
            st.dark = dark;
            apply_rounded_window(self.hwnd, dark, palette(dark));
        }
        let same = self.shown_key == Some((account_id, dark))
            && st.title == title
            && st.subtitle == subtitle
            && IsWindowVisible(self.hwnd) != 0;
        if same {
            return;
        }
        st.title = title.to_owned();
        st.subtitle = subtitle.to_owned();
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let tw = st.canvas.measure_text(title, F_ACC);
        let sw = st.canvas.measure_text(subtitle, F_SUB);
        let dip_w = (tw.max(sw) + 32.0).clamp(132.0, 260.0);
        let pw = scale(dip_w.ceil() as i32, dpi);
        let ph = scale(62, dpi);
        let gap = scale(10, dpi);
        let raw_x = anchor.right + gap;
        let raw_y = anchor.top + (anchor.bottom - anchor.top - ph) / 2;
        let (x, y) = clamp_to_monitor(raw_x, raw_y, pw, ph, POINT { x: anchor.right, y: anchor.top });
        SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            x,
            y,
            pw,
            ph,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        InvalidateRect(self.hwnd, null(), 0);
        UpdateWindow(self.hwnd);
        self.shown_key = Some((account_id, dark));
    }

    pub unsafe fn hide(&mut self) {
        self.shown_key = None;
        if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 && IsWindowVisible(self.hwnd) != 0 {
            ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for HoverCard {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

// 独立无焦点底部提示条（即使右侧嵌入了微信/QQ 也能浮在上方可见，绝不夺焦点）。
struct ToastData {
    dark: bool,
    shown: bool,
    text: String,
    canvas: Canvas,
}

unsafe fn paint_toast(w: HWND, dc: HDC, st: &mut ToastData) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if st.canvas.begin(dc, r, dpi) {
        let s = 96.0 / dpi as f32;
        let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
        let p = palette(st.dark);
        st.canvas.clear(p.ink);
        st.canvas.text(&st.text, [16.0, 0.0, (cw - 32.0).max(0.0), ch], F_BTN, p.paper);
        st.canvas.finish(w);
    }
}

unsafe extern "system" fn toast_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut ToastData;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_NCHITTEST => return HTTRANSPARENT as isize,
        WM_WINDOWPOSCHANGING => {
            if !st.shown {
                let pos = &mut *(lp as *mut WINDOWPOS);
                pos.flags = (pos.flags & !SWP_SHOWWINDOW) | SWP_HIDEWINDOW;
            }
            return 0;
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_toast(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_toast(w, wp as HDC, st);
            return 0;
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(w, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub struct ToastWindow {
    hwnd: HWND,
}

impl ToastWindow {
    pub fn new() -> Self {
        Self { hwnd: null_mut() }
    }
    pub unsafe fn show(&mut self, host: HWND, dark: bool, text: &str) {
        if IsWindowVisible(host) == 0 || IsIconic(host) != 0 {
            self.hide();
            return;
        }
        if self.hwnd.is_null() || IsWindow(self.hwnd) == 0 {
            let Ok(canvas) = Canvas::new() else { return };
            let module = GetModuleHandleW(null());
            let cls = w!("FocusWindow.Toast");
            let wc = WNDCLASSW {
                hInstance: module,
                lpfnWndProc: Some(toast_proc),
                lpszClassName: cls,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let data = Box::into_raw(Box::new(ToastData {
                dark,
                shown: true,
                text: text.to_owned(),
                canvas,
            }));
            let w = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                cls,
                w!("提示"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                host,
                null_mut(),
                module,
                null(),
            );
            if w.is_null() {
                drop(Box::from_raw(data));
                return;
            }
            SetWindowLongPtrW(w, GWLP_USERDATA, data as isize);
            apply_rounded_window(w, dark, palette(dark));
            self.hwnd = w;
        }
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut ToastData;
        if ptr.is_null() {
            return;
        }
        let st = &mut *ptr;
        st.dark = dark;
        st.shown = true;
        st.text = text.to_owned();
        apply_rounded_window(self.hwnd, dark, palette(dark));
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let tw = (st.canvas.measure_text(text, F_BTN) + 40.0).clamp(160.0, 520.0);
        let pw = scale(tw.ceil() as i32, dpi);
        let ph = scale(40, dpi);
        let mut hr = RECT::default();
        GetWindowRect(host, &mut hr);
        let raw_x = (hr.left + hr.right - pw) / 2;
        let raw_y = hr.bottom - ph - scale(28, dpi);
        let (x, y) = clamp_to_monitor(raw_x, raw_y, pw, ph, POINT { x: raw_x, y: raw_y });
        SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            x,
            y,
            pw,
            ph,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        InvalidateRect(self.hwnd, null(), 0);
    }
    pub unsafe fn is_visible(&self) -> bool {
        !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 && IsWindowVisible(self.hwnd) != 0
    }
    pub unsafe fn hide(&mut self) {
        if self.hwnd.is_null() {
            return;
        }
        if IsWindow(self.hwnd) == 0 {
            self.hwnd = null_mut();
            return;
        }
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut ToastData;
        if !ptr.is_null() {
            (*ptr).shown = false;
        }
        if IsWindowVisible(self.hwnd) != 0 {
            ShowWindow(self.hwnd, SW_HIDE);
        } else {
            // 宿主最小化等场景会由内核给 owned popup 置位 WFHIDDENPOPUP 且清 WS_VISIBLE；
            // 此时 ShowWindow(SW_HIDE) 会早退不清除该标志，直接销毁句柄避免还原宿主后永久复活。
            DestroyWindow(self.hwnd);
            self.hwnd = null_mut();
        }
    }
}

impl Drop for ToastWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

// 系统托盘悬停未读浮层（方案 C）：无焦点展示各未读账号，支持单击/双击直达会话与光标移入保活。
const TRAY_POPUP_TIMER: usize = 1;
const TRAY_POPUP_POLL_MS: u32 = 75;
const TRAY_POPUP_GRACE_MS: u64 = 220;
const TRAY_POPUP_HEADER_H: f32 = 34.0;
const TRAY_POPUP_ROW_H: f32 = 48.0;
const TRAY_POPUP_FOOTER_H: f32 = 24.0;
const TRAY_POPUP_PAD_Y: f32 = 6.0;
const TRAY_POPUP_MAX_ROWS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepAliveAction {
    Keep,
    Close,
}

#[derive(Clone, Copy, Debug)]
pub struct PopupKeepAlive {
    pub leave_since_ms: Option<u64>,
    pub grace_ms: u64,
}

impl PopupKeepAlive {
    pub fn new(grace_ms: u64) -> Self {
        Self {
            leave_since_ms: None,
            grace_ms,
        }
    }
    pub fn reset(&mut self) {
        self.leave_since_ms = None;
    }
    pub fn step(&mut self, inside: bool, now_ms: u64) -> KeepAliveAction {
        if inside {
            self.leave_since_ms = None;
            KeepAliveAction::Keep
        } else {
            let since = *self.leave_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= self.grace_ms {
                KeepAliveAction::Close
            } else {
                KeepAliveAction::Keep
            }
        }
    }
}

fn pt_in_rect_i(r: RECT, pt: POINT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

// 光标位于「托盘图标矩形 ∪ 浮层矩形 ∪ 两者间窄桥接带」时保活，确保移向浮层时不因 8px 间隙秒关。
pub fn point_in_keepalive_zone(pt: POINT, icon: Option<RECT>, popup: RECT) -> bool {
    if pt_in_rect_i(popup, pt) {
        return true;
    }
    let Some(ir) = icon else {
        return false;
    };
    if pt_in_rect_i(ir, pt) {
        return true;
    }
    let v_gap = if popup.bottom <= ir.top {
        ir.top - popup.bottom
    } else if ir.bottom <= popup.top {
        popup.top - ir.bottom
    } else {
        0
    };
    if v_gap > 0 && v_gap <= 48 {
        let bridge = RECT {
            left: ir.left.min(popup.left),
            right: ir.right.max(popup.right),
            top: popup.bottom.min(ir.bottom),
            bottom: popup.top.max(ir.top),
        };
        if pt_in_rect_i(bridge, pt) {
            return true;
        }
    }
    let h_gap = if popup.right <= ir.left {
        ir.left - popup.right
    } else if ir.right <= popup.left {
        popup.left - ir.right
    } else {
        0
    };
    if h_gap > 0 && h_gap <= 48 {
        let bridge = RECT {
            left: popup.right.min(ir.right),
            right: popup.left.max(ir.left),
            top: ir.top.min(popup.top),
            bottom: ir.bottom.max(popup.bottom),
        };
        if pt_in_rect_i(bridge, pt) {
            return true;
        }
    }
    false
}

pub fn compute_tray_popup_pos(
    icon: RECT,
    popup_w: i32,
    popup_h: i32,
    gap: i32,
    work: RECT,
) -> (i32, i32) {
    let margin = 8;
    let cx = (icon.left + icon.right) / 2;
    let raw_x = cx - popup_w / 2;
    let above_y = icon.top - popup_h - gap;
    let below_y = icon.bottom + gap;
    let raw_y = if above_y >= work.top + margin {
        above_y
    } else if below_y + popup_h <= work.bottom - margin {
        below_y
    } else {
        above_y
    };
    let x = raw_x.clamp(
        work.left + margin,
        (work.right - popup_w - margin).max(work.left + margin),
    );
    let y = raw_y.clamp(
        work.top + margin,
        (work.bottom - popup_h - margin).max(work.top + margin),
    );
    (x, y)
}

fn tray_popup_hit(visible_rows: usize, dip_y: f32) -> Option<usize> {
    let start = TRAY_POPUP_HEADER_H + TRAY_POPUP_PAD_Y;
    if dip_y < start {
        return None;
    }
    let idx = ((dip_y - start) / TRAY_POPUP_ROW_H).floor() as usize;
    (idx < visible_rows).then_some(idx)
}

struct TrayPopupData {
    host: HWND,
    dark: bool,
    shown: bool,
    activated: bool,
    items: Vec<ItemView>,
    hover: Option<usize>,
    icon_rect: Option<RECT>,
    keepalive: PopupKeepAlive,
    canvas: Canvas,
}

unsafe fn paint_tray_popup(w: HWND, dc: HDC, st: &mut TrayPopupData) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 14.0, 1.5, p.divider);
    } else if !p.dark {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 14.0, 1.0, p.divider);
    }

    let head_title = format!("未读消息 · {}", st.items.len());
    st.canvas
        .text(&head_title, [14.0, 4.0, (cw - 28.0).max(0.0), TRAY_POPUP_HEADER_H - 6.0], F_SUB, p.minor);
    st.canvas
        .fill([12.0, TRAY_POPUP_HEADER_H - 1.0, (cw - 24.0).max(0.0), 1.0], 0.0, p.divider);

    let visible_count = st.items.len().min(TRAY_POPUP_MAX_ROWS);
    let mut y = TRAY_POPUP_HEADER_H + TRAY_POPUP_PAD_Y;
    for i in 0..visible_count {
        let item = st.items[i].clone();
        if st.hover == Some(i) {
            st.canvas
                .fill([6.0, y + 1.0, (cw - 12.0).max(0.0), TRAY_POPUP_ROW_H - 2.0], 10.0, p.hover);
        }
        let avatar_box = [14.0, y + (TRAY_POPUP_ROW_H - 30.0) / 2.0, 30.0, 30.0];
        st.canvas.draw_item_avatar(&item, avatar_box, 30.0, 1.0);
        st.canvas.draw_platform_badge(
            avatar_box[0] + 18.0,
            avatar_box[1] + 18.0,
            14.0,
            item.kind,
            item.label,
        );

        let badge_label = desktop::format_unread_badge(item.count);
        let bw = (st.canvas.measure_text(&badge_label, F_BADGE) + 14.0).clamp(22.0, 66.0);
        let bh = 20.0;
        let bx = cw - 14.0 - bw;
        let by = y + (TRAY_POPUP_ROW_H - bh) / 2.0;
        st.canvas.fill([bx, by, bw, bh], bh / 2.0, p.badge);
        st.canvas
            .text(&badge_label, [bx, by, bw, bh], F_BADGE, 0xFFFFFF);

        let tx = 54.0;
        let tw = (bx - tx - 10.0).max(0.0);
        st.canvas
            .text(&item.name, [tx, y + 6.0, tw, 20.0], F_MENU, p.ink);
        st.canvas
            .text(item.label, [tx, y + 25.0, tw, 17.0], F_SUB, p.minor);

        y += TRAY_POPUP_ROW_H;
    }

    if st.items.len() > visible_count {
        let more = format!("另有 {} 个未读账号", st.items.len() - visible_count);
        st.canvas
            .text(&more, [14.0, y, (cw - 28.0).max(0.0), TRAY_POPUP_FOOTER_H], F_SUB, p.minor);
    }

    st.canvas.finish(w);
}

unsafe fn hide_tray_popup_window(w: HWND, st: &mut TrayPopupData) {
    st.shown = false;
    st.hover = None;
    st.keepalive.reset();
    KillTimer(w, TRAY_POPUP_TIMER);
    if IsWindowVisible(w) != 0 {
        ShowWindow(w, SW_HIDE);
    }
}

unsafe fn activate_tray_popup_row(w: HWND, st: &mut TrayPopupData, lp: isize) {
    if st.activated || !st.shown {
        return;
    }
    let dpi = GetDpiForWindow(w).max(96) as f32;
    let py = ((lp >> 16) as i16 as f32) * 96.0 / dpi;
    let visible = st.items.len().min(TRAY_POPUP_MAX_ROWS);
    if let Some(idx) = tray_popup_hit(visible, py) {
        if let Some(item) = st.items.get(idx) {
            let client_id = item.id;
            st.activated = true;
            hide_tray_popup_window(w, st);
            desktop::post_open_account(st.host, client_id);
        }
    }
}

unsafe extern "system" fn tray_popup_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut TrayPopupData;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        WM_WINDOWPOSCHANGING => {
            if !st.shown {
                let pos = &mut *(lp as *mut WINDOWPOS);
                pos.flags = (pos.flags & !SWP_SHOWWINDOW) | SWP_HIDEWINDOW;
            }
            return 0;
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_tray_popup(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_tray_popup(w, wp as HDC, st);
            return 0;
        }
        WM_MOUSEMOVE => {
            let mut ev = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: w,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut ev);
            st.keepalive.reset();
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let py = ((lp >> 16) as i16 as f32) * 96.0 / dpi;
            let hit = tray_popup_hit(st.items.len().min(TRAY_POPUP_MAX_ROWS), py);
            if st.hover != hit {
                st.hover = hit;
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            if st.hover.take().is_some() {
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
            activate_tray_popup_row(w, st, lp);
            return 0;
        }
        WM_KEYDOWN if wp as u16 == VK_ESCAPE => {
            hide_tray_popup_window(w, st);
            return 0;
        }
        WM_ACTIVATE if wp as u16 == WA_INACTIVE as u16 => {
            hide_tray_popup_window(w, st);
            return 0;
        }
        WM_TIMER if wp == TRAY_POPUP_TIMER => {
            if !st.shown || IsWindowVisible(w) == 0 {
                KillTimer(w, TRAY_POPUP_TIMER);
                return 0;
            }
            if GetAsyncKeyState(VK_ESCAPE as i32) < 0 {
                hide_tray_popup_window(w, st);
                return 0;
            }
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt) != 0 {
                let mut pr = RECT::default();
                GetWindowRect(w, &mut pr);
                let live_icon = desktop::tray_icon_rect(st.host).or(st.icon_rect);
                let inside = point_in_keepalive_zone(pt, live_icon, pr);
                let outside_click = !inside
                    && (GetAsyncKeyState(VK_LBUTTON as i32) < 0
                        || GetAsyncKeyState(VK_RBUTTON as i32) < 0);
                if outside_click
                    || st.keepalive.step(inside, GetTickCount64()) == KeepAliveAction::Close
                {
                    hide_tray_popup_window(w, st);
                }
            }
            return 0;
        }
        WM_NCDESTROY => {
            KillTimer(w, TRAY_POPUP_TIMER);
            SetWindowLongPtrW(w, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub struct TrayUnreadPopup {
    hwnd: HWND,
    last_anchor: Option<RECT>,
}

impl TrayUnreadPopup {
    pub fn new() -> Self {
        Self {
            hwnd: null_mut(),
            last_anchor: None,
        }
    }

    pub unsafe fn is_visible(&self) -> bool {
        !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 && IsWindowVisible(self.hwnd) != 0
    }

    unsafe fn layout_and_position(
        w: HWND,
        host: HWND,
        st: &mut TrayPopupData,
        anchor: RECT,
        show_window: bool,
    ) {
        let ref_pt = POINT {
            x: (anchor.left + anchor.right) / 2,
            y: (anchor.top + anchor.bottom) / 2,
        };
        let mon = MonitorFromPoint(ref_pt, MONITOR_DEFAULTTONEAREST);
        let mut dpi = GetDpiForWindow(host).max(96) as i32;
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(mon, &mut info) != 0 {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN),
                bottom: GetSystemMetrics(SM_CYSCREEN),
            }
        };
        if !w.is_null() {
            let wd = GetDpiForWindow(w);
            if wd >= 96 {
                dpi = wd as i32;
            }
        }
        let visible = st.items.len().min(TRAY_POPUP_MAX_ROWS);
        let mut dip_w = 248.0f32;
        for item in st.items.iter().take(visible) {
            let badge = desktop::format_unread_badge(item.count);
            let bw = (st.canvas.measure_text(&badge, F_BADGE) + 14.0).clamp(22.0, 66.0);
            let name_w = st.canvas.measure_text(&item.name, F_MENU);
            dip_w = dip_w.max((54.0 + name_w + 14.0 + bw + 14.0).min(320.0));
        }
        let footer_h = if st.items.len() > visible {
            TRAY_POPUP_FOOTER_H
        } else {
            0.0
        };
        let dip_h = TRAY_POPUP_HEADER_H
            + TRAY_POPUP_PAD_Y * 2.0
            + visible as f32 * TRAY_POPUP_ROW_H
            + footer_h;
        let pw = scale(dip_w.ceil() as i32, dpi);
        let ph = scale(dip_h.ceil() as i32, dpi);
        let gap = scale(8, dpi);
        let (x, y) = compute_tray_popup_pos(anchor, pw, ph, gap, work);
        let (x, y) = clamp_to_monitor(x, y, pw, ph, ref_pt);
        let mut flags = SWP_NOACTIVATE;
        if show_window {
            flags |= SWP_SHOWWINDOW;
        }
        SetWindowPos(w, HWND_TOPMOST, x, y, pw, ph, flags);
        InvalidateRect(w, null(), 0);
        UpdateWindow(w);
    }

    pub unsafe fn show(
        &mut self,
        host: HWND,
        dark: bool,
        items: Vec<ItemView>,
        icon_rect: Option<RECT>,
        fallback_pt: Option<POINT>,
    ) -> bool {
        if items.is_empty() {
            self.hide();
            return false;
        }
        if self.hwnd.is_null() || IsWindow(self.hwnd) == 0 {
            let Ok(canvas) = Canvas::new() else {
                return false;
            };
            let module = GetModuleHandleW(null());
            let cls = w!("FocusWindow.TrayUnreadPopup");
            let wc = WNDCLASSW {
                style: CS_DBLCLKS,
                hInstance: module,
                lpfnWndProc: Some(tray_popup_proc),
                lpszClassName: cls,
                hCursor: LoadCursorW(null_mut(), IDC_HAND),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let data = Box::into_raw(Box::new(TrayPopupData {
                host,
                dark,
                shown: true,
                activated: false,
                items: Vec::new(),
                hover: None,
                icon_rect,
                keepalive: PopupKeepAlive::new(TRAY_POPUP_GRACE_MS),
                canvas,
            }));
            // 无 owner 的独立 TOPMOST 工具浮层，宿主隐藏到托盘或最小化时不受 WFHIDDENPOPUP 影响。
            let w = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                cls,
                w!("未读消息"),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                module,
                null(),
            );
            if w.is_null() {
                drop(Box::from_raw(data));
                return false;
            }
            SetWindowLongPtrW(w, GWLP_USERDATA, data as isize);
            apply_rounded_window(w, dark, palette(dark));
            self.hwnd = w;
        }
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut TrayPopupData;
        if ptr.is_null() {
            return false;
        }
        let st = &mut *ptr;
        if st.dark != dark {
            st.dark = dark;
            apply_rounded_window(self.hwnd, dark, palette(dark));
        }
        let anchor = icon_rect.unwrap_or_else(|| {
            let pt = fallback_pt.unwrap_or_else(|| {
                let mut cur = POINT::default();
                GetCursorPos(&mut cur);
                cur
            });
            RECT {
                left: pt.x - 16,
                top: pt.y - 16,
                right: pt.x + 16,
                bottom: pt.y + 16,
            }
        });
        st.items = items;
        st.shown = true;
        st.activated = false;
        st.hover = None;
        st.icon_rect = Some(anchor);
        st.keepalive.reset();
        self.last_anchor = Some(anchor);
        Self::layout_and_position(self.hwnd, host, st, anchor, true);
        SetTimer(self.hwnd, TRAY_POPUP_TIMER, TRAY_POPUP_POLL_MS, None);
        true
    }

    pub unsafe fn update_items(&mut self, host: HWND, dark: bool, items: Vec<ItemView>) {
        if !self.is_visible() {
            return;
        }
        if items.is_empty() {
            self.hide();
            return;
        }
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut TrayPopupData;
        if ptr.is_null() {
            return;
        }
        let st = &mut *ptr;
        if st.dark != dark {
            st.dark = dark;
            apply_rounded_window(self.hwnd, dark, palette(dark));
        }
        st.items = items;
        if st.hover.is_some_and(|h| h >= st.items.len().min(TRAY_POPUP_MAX_ROWS)) {
            st.hover = None;
        }
        if let Some(anchor) = desktop::tray_icon_rect(host).or(self.last_anchor) {
            st.icon_rect = Some(anchor);
            self.last_anchor = Some(anchor);
            Self::layout_and_position(self.hwnd, host, st, anchor, false);
        } else {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    pub unsafe fn notify_popup_close(&mut self) {
        if self.is_visible() {
            // 不立刻秒关，交由短延迟保活定时器判定光标是否已移入浮层。
            SetTimer(self.hwnd, TRAY_POPUP_TIMER, TRAY_POPUP_POLL_MS, None);
        }
    }

    pub unsafe fn hide(&mut self) {
        if self.hwnd.is_null() {
            return;
        }
        if IsWindow(self.hwnd) == 0 {
            self.hwnd = null_mut();
            return;
        }
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut TrayPopupData;
        if !ptr.is_null() {
            hide_tray_popup_window(self.hwnd, &mut *ptr);
        } else {
            KillTimer(self.hwnd, TRAY_POPUP_TIMER);
            ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for TrayUnreadPopup {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

pub struct EditResult {
    pub note: String,
    pub tone: usize,
    pub mode: desktop::BadgeMode,
    pub avatar_path: Option<String>,
}

const RENAME_EDIT_ID: i32 = 103;
const EM_SETSEL_MSG: u32 = 0x00B1;
struct EditState {
    dark: bool,
    original_note: String,
    display_name: String,
    value: String,
    tone: usize,
    mode: desktop::BadgeMode,
    has_account_avatar: bool,
    avatar_path: Option<String>,
    error: Option<&'static str>,
    accepted: bool,
    done: bool,
    edit: HWND,
    font: HFONT,
    input_brush: HBRUSH,
    hover: i32,
    edit_focused: bool,
    ime_composing: bool,
    canvas: Canvas,
}

impl Drop for EditState {
    fn drop(&mut self) {
        unsafe {
            if !self.font.is_null() {
                DeleteObject(self.font as _);
            }
            if !self.input_brush.is_null() {
                DeleteObject(self.input_brush as _);
            }
        }
    }
}

// hit codes:
// 1=close, 2=cancel, 3=save, 4=reset default, 5=radio account, 6=radio initial, 8=radio local, 7=pick avatar, 10..15=tones
fn edit_hit(dx: f32, dy: f32) -> i32 {
    if (352.0..=384.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        return 1;
    }
    if (180.0..=208.0).contains(&dy) {
        if (24.0..=122.0).contains(&dx) {
            return 5;
        }
        if (132.0..=230.0).contains(&dx) {
            return 6;
        }
        if (240.0..=360.0).contains(&dx) {
            return 8;
        }
    }
    if (246.0..=376.0).contains(&dx) && (220.0..=252.0).contains(&dy) {
        return 7;
    }
    for i in 0..TONES.len() {
        let cx = 37.0 + i as f32 * 36.0;
        let cy = 236.0;
        if (dx - cx).hypot(dy - cy) <= 14.0 {
            return 10 + i as i32;
        }
    }
    if (24.0..=132.0).contains(&dx) && (314.0..=352.0).contains(&dy) {
        return 4;
    }
    if (194.0..=278.0).contains(&dx) && (314.0..=352.0).contains(&dy) {
        return 2;
    }
    if (288.0..=376.0).contains(&dx) && (314.0..=352.0).contains(&dy) {
        return 3;
    }
    0
}

unsafe fn paint_edit(w: HWND, dc: HDC, st: &mut EditState) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let scale_dip = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * scale_dip, r.bottom as f32 * scale_dip);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas.stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 16.0, 1.0, p.divider);
    }
    st.canvas.text("修改备注与标识", [24.0, 20.0, 290.0, 28.0], F_HEAD, p.ink);
    if st.hover == 1 {
        st.canvas.fill([352.0, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [352.0, 17.0, 32.0, 32.0], F_BTN, p.minor);

    st.canvas.text("账号备注", [24.0, 62.0, 200.0, 20.0], F_MENU, p.ink);
    st.canvas.fill([24.0, 88.0, cw - 48.0, 42.0], 12.0, p.muted);
    st.canvas.stroke(
        [24.5, 88.5, cw - 49.0, 41.0],
        12.0,
        if st.edit_focused { 1.8 } else { 1.0 },
        if st.error.is_some() {
            p.danger
        } else if st.edit_focused {
            p.focus
        } else {
            p.divider
        },
    );
    if let Some(err) = st.error {
        st.canvas.text(err, [24.0, 134.0, cw - 48.0, 18.0], F_SUB, p.danger);
    } else {
        st.canvas.text("最多 16 个字符；留空点「恢复默认编号」", [24.0, 134.0, cw - 48.0, 18.0], F_SUB, p.minor);
    }

    st.canvas.text("侧栏标识", [24.0, 156.0, 200.0, 20.0], F_MENU, p.ink);
    // 三选一单选组：使用头像（账号真实头像） / 备注首字 / 本地头像
    for (hit, x, label, checked) in [
        (5, 24.0, "使用头像", st.mode == desktop::BadgeMode::Account),
        (6, 132.0, "备注首字", st.mode == desktop::BadgeMode::Initial),
        (8, 240.0, "本地头像", st.mode == desktop::BadgeMode::Local),
    ] {
        let cy = 194.0;
        let cx = x + 9.0;
        st.canvas.stroke([cx - 8.0, cy - 8.0, 16.0, 16.0], 8.0, 1.6, if checked { p.accent } else { p.minor });
        if checked {
            st.canvas.dot(cx, cy, 4.5, p.accent);
        }
        let fg = if st.hover == hit { p.accent } else { p.ink };
        st.canvas.text(label, [x + 22.0, 182.0, 82.0, 24.0], F_MENU, fg);
    }

    // 左侧 6 色色盘 + 右侧「选择本地头像」按钮
    for (i, &rgb) in TONES.iter().enumerate() {
        let cx = 37.0 + i as f32 * 36.0;
        let cy = 236.0;
        if st.tone == i {
            st.canvas.stroke([cx - 14.5, cy - 14.5, 29.0, 29.0], 14.5, 2.0, rgb);
        }
        st.canvas.dot(cx, cy, 12.0, rgb);
    }
    st.canvas.fill([246.0, 220.0, 130.0, 32.0], 16.0, if st.hover == 7 { p.hover } else { p.muted });
    let pic_lbl = if st.avatar_path.is_some() { "更换本地头像" } else { "选择本地头像" };
    st.canvas.text(pic_lbl, [246.0, 220.0, 130.0, 32.0], F_SUB_C, p.ink);

    // 当前模式状态说明
    let hint = match st.mode {
        desktop::BadgeMode::Account => {
            if st.has_account_avatar {
                "已读取该账号头像，直接显示在侧栏".to_owned()
            } else {
                "将自动读取该账号头像，未获取前显示备注首字".to_owned()
            }
        }
        desktop::BadgeMode::Initial => "显示备注首个字符（无备注时显示默认编号）".to_owned(),
        desktop::BadgeMode::Local => match &st.avatar_path {
            Some(path) => {
                let fname = std::path::Path::new(path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.clone());
                format!("已选本地图片：{fname}")
            }
            None => "尚未选择本地图片，请点击右侧「选择本地头像」".to_owned(),
        },
    };
    st.canvas.text(&hint, [24.0, 268.0, cw - 48.0, 20.0], F_SUB, p.minor);

    // 底部按钮行
    if st.hover == 4 {
        st.canvas.fill([24.0, 314.0, 108.0, 38.0], 19.0, p.hover);
    }
    st.canvas.text("恢复默认编号", [24.0, 314.0, 108.0, 38.0], F_BTN, p.accent);
    st.canvas.fill([194.0, 314.0, 84.0, 38.0], 19.0, if st.hover == 2 { p.hover } else { p.muted });
    st.canvas.text("取消", [194.0, 314.0, 84.0, 38.0], F_BTN, p.ink);
    st.canvas.fill([288.0, 314.0, 88.0, 38.0], 19.0, if st.hover == 3 { p.indicator } else { p.accent });
    st.canvas.text("保存", [288.0, 314.0, 88.0, 38.0], F_BTN, p.on_accent);
    st.canvas.finish(w);
}

unsafe fn commit_edit(w: HWND, st: &mut EditState) {
    let mut buf = [0u16; 129];
    let n = GetWindowTextW(st.edit, buf.as_mut_ptr(), 129);
    let raw = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    match resolve_note(&st.original_note, &st.display_name, &raw) {
        Ok(valid) => {
            st.value = valid;
            st.error = None;
            st.accepted = true;
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
        }
        Err(msg) => {
            st.error = Some(msg);
            SetFocus(st.edit);
            InvalidateRect(w, null(), 0);
        }
    }
}

unsafe extern "system" fn edit_input_proc(
    w: HWND,
    m: u32,
    wp: usize,
    lp: isize,
    _: usize,
    _: usize,
) -> isize {
    let parent = GetParent(w);
    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut EditState;
    match m {
        WM_IME_STARTCOMPOSITION => {
            if !ptr.is_null() {
                (*ptr).ime_composing = true;
            }
        }
        WM_IME_ENDCOMPOSITION => {
            if !ptr.is_null() {
                (*ptr).ime_composing = false;
            }
        }
        WM_KEYDOWN if wp as u16 == VK_RETURN => {
            if !ptr.is_null() && (*ptr).ime_composing {
                return DefSubclassProc(w, m, wp, lp);
            }
            PostMessageW(parent, WM_COMMAND, IDOK as usize, 0);
            return 0;
        }
        WM_KEYDOWN if wp as u16 == VK_ESCAPE => {
            PostMessageW(parent, WM_COMMAND, IDCANCEL as usize, 0);
            return 0;
        }
        WM_SETFOCUS | WM_KILLFOCUS => {
            if !ptr.is_null() {
                (*ptr).edit_focused = m == WM_SETFOCUS;
                InvalidateRect(parent, null(), 0);
            }
        }
        _ => (),
    }
    DefSubclassProc(w, m, wp, lp)
}

unsafe extern "system" fn edit_dlg_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut EditState;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_edit(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_edit(w, wp as HDC, st);
            return 0;
        }
        WM_CTLCOLOREDIT => {
            let p = palette(st.dark);
            SetTextColor(wp as HDC, colorref(p.ink));
            SetBkColor(wp as HDC, colorref(p.muted));
            return st.input_brush as isize;
        }
        WM_NCHITTEST => {
            let mut pt = POINT {
                x: (lp & 0xffff) as i16 as i32,
                y: ((lp >> 16) & 0xffff) as i16 as i32,
            };
            ScreenToClient(w, &mut pt);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let (dx, dy) = (pt.x as f32 * 96.0 / dpi, pt.y as f32 * 96.0 / dpi);
            if dy < 58.0 && edit_hit(dx, dy) == 0 {
                return HTCAPTION as isize;
            }
            return HTCLIENT as isize;
        }
        WM_MOUSEMOVE => {
            let mut ev = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: w,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut ev);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let dx = (lp & 0xffff) as i16 as f32 * 96.0 / dpi;
            let dy = ((lp >> 16) as i16 as f32) * 96.0 / dpi;
            let hit = edit_hit(dx, dy);
            if st.hover != hit {
                st.hover = hit;
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            if st.hover != 0 {
                st.hover = 0;
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let dx = (lp & 0xffff) as i16 as f32 * 96.0 / dpi;
            let dy = ((lp >> 16) as i16 as f32) * 96.0 / dpi;
            match edit_hit(dx, dy) {
                1 | 2 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                3 => commit_edit(w, st),
                4 => {
                    // 显式恢复默认编号
                    st.value.clear();
                    st.accepted = true;
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                5 => {
                    st.mode = desktop::BadgeMode::Account;
                    InvalidateRect(w, null(), 0);
                }
                6 => {
                    st.mode = desktop::BadgeMode::Initial;
                    InvalidateRect(w, null(), 0);
                }
                8 => {
                    if st.avatar_path.is_none() {
                        if let Some(path) = desktop::pick_avatar_file(w) {
                            st.avatar_path = Some(path);
                            st.mode = desktop::BadgeMode::Local;
                        }
                    } else {
                        st.mode = desktop::BadgeMode::Local;
                    }
                    InvalidateRect(w, null(), 0);
                }
                7 => {
                    if let Some(path) = desktop::pick_avatar_file(w) {
                        st.avatar_path = Some(path);
                        st.mode = desktop::BadgeMode::Local;
                        InvalidateRect(w, null(), 0);
                    }
                }
                t @ 10..=15 => {
                    st.tone = (t - 10) as usize;
                    // 手选色盘时同步切到「备注首字」
                    st.mode = desktop::BadgeMode::Initial;
                    InvalidateRect(w, null(), 0);
                }
                _ => (),
            }
            return 0;
        }
        WM_COMMAND => match wp as u16 {
            x if x == IDOK as u16 => {
                commit_edit(w, st);
                return 0;
            }
            x if x == IDCANCEL as u16 => {
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
                return 0;
            }
            x if x == 104 => {
                // 测试/快捷键触发显式恢复默认编号
                st.value.clear();
                st.accepted = true;
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
                return 0;
            }
            _ => (),
        },
        WM_KEYDOWN if wp as u16 == VK_RETURN => {
            commit_edit(w, st);
            return 0;
        }
        WM_KEYDOWN if wp as u16 == VK_ESCAPE => {
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
            return 0;
        }
        WM_CLOSE => {
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
            return 0;
        }
        _ => (),
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_edit_account(
    host: HWND,
    value: &str,
    display_name: &str,
    tone: usize,
    mode: desktop::BadgeMode,
    has_account_avatar: bool,
    avatar_path: Option<&str>,
    dark: bool,
) -> Option<EditResult> {
    let Ok(canvas) = Canvas::new() else {
        return None;
    };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Rename");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(edit_dlg_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let px = |n| scale(n, dpi);
    let (dw, dh) = (px(400), px(376));
    let mut hr = RECT::default();
    GetWindowRect(host, &mut hr);
    let cx = (hr.left + hr.right - dw) / 2;
    let cy = (hr.top + hr.bottom - dh) / 2;
    let (x, y) = clamp_to_monitor(
        cx,
        cy,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let p = palette(dark);
    let font = CreateFontW(
        -px(15),
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        w!("Microsoft YaHei UI"),
    );
    let mut state = EditState {
        dark,
        original_note: value.to_owned(),
        display_name: display_name.to_owned(),
        value: value.to_owned(),
        tone: tone % TONES.len(),
        mode,
        has_account_avatar,
        avatar_path: avatar_path.map(str::to_owned),
        error: None,
        accepted: false,
        done: false,
        edit: null_mut(),
        font,
        input_brush: CreateSolidBrush(colorref(p.muted)),
        hover: 0,
        edit_focused: true,
        ime_composing: false,
        canvas,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        w!("修改备注"),
        WS_POPUP | WS_CLIPCHILDREN,
        x,
        y,
        dw,
        dh,
        host,
        null_mut(),
        module,
        null(),
    );
    if dlg.is_null() {
        return None;
    }
    let edit_text = initial_edit_text(value, display_name);
    let edit = CreateWindowExW(
        0,
        w!("EDIT"),
        wide(&edit_text).as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
        px(36),
        px(99),
        px(328),
        px(22),
        dlg,
        RENAME_EDIT_ID as _,
        module,
        null(),
    );
    state.edit = edit;
    SendMessageW(edit, WM_SETFONT, font as usize, 1);
    SendMessageW(edit, EM_SETLIMITTEXT, 128, 0);
    SendMessageW(edit, EM_SETSEL_MSG, 0, -1);
    SetWindowSubclass(edit, Some(edit_input_proc), 1, 0);
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut EditState) as isize);
    apply_rounded_window(dlg, dark, p);
    let scrim = Scrim::create(host, dlg, dark);
    EnableWindow(host, 0);
    scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(edit);
    let mut msg = MSG::default();
    while !state.done && IsWindow(dlg) != 0 && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    EnableWindow(host, 1);
    if IsWindow(dlg) != 0 {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        DestroyWindow(dlg);
    }
    drop(scrim);
    SetForegroundWindow(host);
    state.accepted.then(|| EditResult {
        note: std::mem::take(&mut state.value),
        tone: state.tone,
        mode: state.mode,
        avatar_path: state.avatar_path.take(),
    })
}

#[test]
fn note_validation_rules() {
    assert!(validate_note("", "   ").is_err());
    assert_eq!(validate_note("", " 工作微信 ").unwrap(), "工作微信");
    // 恰好 16 UTF-16 单元允许
    assert_eq!(
        validate_note("", "一二三四五六七八九十一二三四五六").unwrap(),
        "一二三四五六七八九十一二三四五六"
    );
    // 新输入超 16 单元拒绝
    assert!(validate_note("旧名", "一二三四五六七八九十一二三四五六七").is_err());
    assert_eq!(initial_edit_text("", "微信 1"), "微信 1");
    assert_eq!(initial_edit_text("工作微信", "微信 1"), "工作微信");
    // 回填展示名未改文字时保存不固化，继续跟随默认编号
    assert_eq!(resolve_note("", "微信 1", "微信 1").unwrap(), "");
    assert_eq!(resolve_note("", "微信 1", " 微信 1 ").unwrap(), "");
    assert_eq!(resolve_note("", "微信 1", "工作微信").unwrap(), "工作微信");
    assert!(resolve_note("", "微信 1", "").is_err());
    assert_eq!(resolve_note("工作微信", "微信 1", "工作微信").unwrap(), "工作微信");
    // 旧的长备注未改动时保留允许，不静默截断
    assert_eq!(note_initial("Oct1AtJoe"), "O");
    assert_eq!(note_initial("工作微信"), "工");
    assert_eq!(note_initial("  主号 "), "主");
    assert_eq!(note_initial("   "), "");
}

#[test]
fn embedded_official_icons_decode_cleanly() {
    unsafe {
        let (w, h, bytes) = cached_app_icon().expect("app icon PNG failed to decode");
        assert!(*w >= 64 && *h >= 64, "app icon too small: {w}x{h}");
        assert_eq!(bytes.len(), (*w * *h * 4) as usize);
        let has_transparent = bytes.chunks_exact(4).any(|px| px[3] == 0);
        let has_opaque = bytes.chunks_exact(4).any(|px| px[3] > 200);
        assert!(has_transparent && has_opaque, "app icon missing expected alpha channel");

        let factory: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
        let vec = build_platform_vectors(&factory).expect("SVG vector build failed");
        for (name, g) in [
            ("wx_green", &vec.wx_green),
            ("wx_white", &vec.wx_white),
            ("wx_eyes_gray", &vec.wx_eyes_gray),
            ("wx_eyes_green", &vec.wx_eyes_green),
        ] {
            let b = g.GetBounds(None).unwrap();
            assert!(
                b.left >= 0.0 && b.top >= 0.0 && b.right <= 50.5 && b.bottom <= 50.5
                    && b.right > b.left && b.bottom > b.top,
                "{name} invalid bounds: {b:?}"
            );
        }
        assert_eq!(vec.qq_layers.len(), QQ_SVG_LAYERS.len());
        for (i, (_, g)) in vec.qq_layers.iter().enumerate() {
            let b = g.GetBounds(None).unwrap();
            assert!(
                b.left >= 0.0 && b.top >= 0.0 && b.right <= 50.5 && b.bottom <= 50.5
                    && b.right > b.left && b.bottom > b.top,
                "qq_layer[{i}] invalid bounds: {b:?}"
            );
        }

        // 验证 Direct2D 以当前物理尺寸直接绘出头像。
        let mut canvas = Canvas::new().expect("Canvas::new failed");
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 80,
                biHeight: -80,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        assert!(!dib.is_null() && !ptr.is_null());
        let old = SelectObject(dc, dib as _);
        let mut av = vec![0u8; 80 * 80 * 4];
        for px in av.chunks_exact_mut(4) {
            px[0] = 20;
            px[1] = 220;
            px[2] = 40;
            px[3] = 255;
        }
        av[(30 * 80 + 30) * 4 + 1] = 80;
        let arc_av = std::sync::Arc::new(client::extract_avatar(&av, 80, 80, 0, 0, 80, 80, Kind::WeChat).unwrap());
        assert!(canvas.begin(dc, RECT { left: 0, top: 0, right: 80, bottom: 80 }, 96));
        canvas.clear(0x101010);
        let bmp = canvas
            .mem_avatar_bitmap(&arc_av, 40.0)
            .expect("mem_avatar_bitmap returned None");
        canvas.dc.DrawBitmap(
            &bmp,
            Some(&D2D_RECT_F {
                left: 10.0,
                top: 10.0,
                right: 50.0,
                bottom: 50.0,
            }),
            1.0,
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            None,
        );
        canvas.dc.EndDraw(None, None).expect("EndDraw failed");
        GdiFlush();
        let center_px = *(ptr.cast::<u32>().add(30 * 80 + 30));
        let [b, g, r, _] = center_px.to_le_bytes();
        drop(arc_av);
        assert_eq!(canvas.dc_cache.mem_avatars.values().next().unwrap().0.strong_count(), 0);
        let next = std::sync::Arc::new(client::extract_avatar(&av, 80, 80, 0, 0, 80, 80, Kind::WeChat).unwrap());
        let fresh = canvas.mem_avatar_bitmap(&next, 40.0).unwrap();
        assert_ne!(fresh, bmp);
        assert_eq!(canvas.dc_cache.mem_avatars.len(), 1);
        SelectObject(dc, old);
        DeleteObject(dib as _);
        DeleteDC(dc);
        assert!(g > 200 && r < 80 && b < 80, "expected green avatar pixel, got RGB=({r},{g},{b})");
    }
}

#[test]
fn tray_popup_keepalive_positioning_and_hit_testing() {
    let icon = RECT { left: 1760, top: 1044, right: 1792, bottom: 1076 };
    let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
    let (px, py) = compute_tray_popup_pos(icon, 260, 160, 8, work);
    assert!(px >= 8 && px + 260 <= 1912);
    assert!(py >= 8 && py + 160 <= 1032);
    let popup = RECT { left: px, top: py, right: px + 260, bottom: py + 160 };

    // 顶部任务栏时自动放图标下方
    let top_icon = RECT { left: 1760, top: 4, right: 1792, bottom: 36 };
    let top_work = RECT { left: 0, top: 40, right: 1920, bottom: 1080 };
    let (_, ty) = compute_tray_popup_pos(top_icon, 260, 160, 8, top_work);
    assert_eq!(ty, 48);

    // 托盘图标内、浮层内、以及 8px 桥接间隙内都算保活热区
    assert!(point_in_keepalive_zone(POINT { x: 1776, y: 1060 }, Some(icon), popup));
    assert!(point_in_keepalive_zone(POINT { x: px + 20, y: py + 20 }, Some(icon), popup));
    assert!(point_in_keepalive_zone(POINT { x: 1776, y: popup.bottom + 4 }, Some(icon), popup));
    assert!(!point_in_keepalive_zone(POINT { x: 100, y: 100 }, Some(icon), popup));

    // 状态机：离开热区在宽限期内保活，重新移入重置，持续超出宽限期后关闭
    let mut ka = PopupKeepAlive::new(220);
    assert_eq!(ka.step(true, 1000), KeepAliveAction::Keep);
    assert_eq!(ka.step(false, 1100), KeepAliveAction::Keep);
    assert_eq!(ka.step(false, 1250), KeepAliveAction::Keep);
    assert_eq!(ka.step(true, 1300), KeepAliveAction::Keep);
    assert_eq!(ka.leave_since_ms, None);
    assert_eq!(ka.step(false, 1400), KeepAliveAction::Keep);
    assert_eq!(ka.step(false, 1619), KeepAliveAction::Keep);
    assert_eq!(ka.step(false, 1620), KeepAliveAction::Close);

    // 行命中测试
    assert_eq!(tray_popup_hit(3, 10.0), None);
    assert_eq!(tray_popup_hit(3, TRAY_POPUP_HEADER_H + TRAY_POPUP_PAD_Y + 4.0), Some(0));
    assert_eq!(
        tray_popup_hit(3, TRAY_POPUP_HEADER_H + TRAY_POPUP_PAD_Y + TRAY_POPUP_ROW_H + 10.0),
        Some(1)
    );
    assert_eq!(
        tray_popup_hit(3, TRAY_POPUP_HEADER_H + TRAY_POPUP_PAD_Y + TRAY_POPUP_ROW_H * 3.0 + 2.0),
        None
    );
}

#[test]
fn dcomp_font_and_fallback_contracts() {
    assert!(is_default_desktop_name("Default"));
    assert!(is_default_desktop_name("default"));
    assert!(!is_default_desktop_name("FocusWindowTest-sidebar-flash-123"));
    assert!(!is_default_desktop_name(""));
    assert!(!dcomp_disabled_by_env(None));
    assert!(!dcomp_disabled_by_env(Some(std::ffi::OsStr::new("0"))));
    assert!(dcomp_disabled_by_env(Some(std::ffi::OsStr::new("1"))));
    assert!(dcomp_disabled_by_env(Some(std::ffi::OsStr::new(" 1 "))));
    assert!(!dcomp_disabled_by_env(Some(std::ffi::OsStr::new("true"))));

    unsafe {
        let mut canvas = Canvas::new().expect("Canvas::new failed");
        assert_eq!(canvas.fonts[F_ACC].GetFontWeight(), DWRITE_FONT_WEIGHT_NORMAL);
        assert_eq!(canvas.fonts[F_TITLE].GetFontWeight(), DWRITE_FONT_WEIGHT_NORMAL);
        assert_eq!(canvas.fonts[F_ACC_BOLD].GetFontWeight(), DWRITE_FONT_WEIGHT_BOLD);
        assert_eq!(
            canvas.dc.GetTextAntialiasMode(),
            D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
        );

        let desk = current_desktop_name();
        if desk.as_deref().is_some_and(is_default_desktop_name) {
            let tmp = CreateWindowExW(
                0,
                w!("STATIC"),
                w!("DCompProbe"),
                WS_POPUP,
                0,
                0,
                960,
                600,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!tmp.is_null(), "probe hwnd creation failed");
            let enabled = canvas.enable_dcomp_for_host(tmp);
            assert!(enabled && canvas.is_dcomp_active(), "DComp failed on Default desktop");
            let (surf_w, surf_h, aa_mode) = {
                let d = canvas.dcomp.as_ref().unwrap();
                assert_eq!(
                    d.d2d_dc.GetTextAntialiasMode(),
                    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
                );
                (d.surf_w, d.surf_h, d.d2d_dc.GetTextAntialiasMode())
            };
            assert_eq!(aa_mode, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            assert!(surf_w >= 960 && surf_h >= 600);

            let mut view = HostView::default();
            view.visible_items.push(ItemView {
                id: 1,
                kind: Kind::WeChat,
                label: Kind::WeChat.label(),
                tint: TONES[0],
                badge_mode: desktop::BadgeMode::Initial,
                avatar_path: None,
                account_avatar: None,
                pid: 1,
                name: "微信 1".into(),
                status: "微信 · 已接入".into(),
                badge_text: "01".into(),
                embedded: true,
                failed: None,
                needs_elevation: false,
                account_failure: None,
                unread: true,
                count: 2,
            });
            view.active_id = Some(1);
            let mem_dc = CreateCompatibleDC(null_mut());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 960,
                    biHeight: -600,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut ptr = null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
            assert!(!dib.is_null());
            let old = SelectObject(mem_dc, dib as _);

            // 空态 -> 嵌入态 side_only -> 深色主题 -> 放大尺寸 -> WM_PRINTCLIENT(DC) 路径
            let l_vacant = compute_layout(960, 600, 96, false, 0, false, None, 0.0);
            canvas.paint_host(tmp, mem_dc, &view, &l_vacant, false);
            assert!(canvas.is_dcomp_active(), "DComp fell back on vacant paint");

            let l_emb = compute_layout(960, 600, 96, false, 1, false, Some((true, 0)), 0.0);
            canvas.paint_host(tmp, mem_dc, &view, &l_emb, true);
            assert!(canvas.is_dcomp_active(), "DComp fell back on embedded side paint");

            view.dark = true;
            canvas.paint_host(tmp, mem_dc, &view, &l_emb, false);
            assert!(canvas.is_dcomp_active(), "DComp fell back on dark theme paint");

            SetWindowPos(tmp, null_mut(), 0, 0, 1120, 720, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            let l_big = compute_layout(1120, 720, 96, false, 1, false, Some((true, 0)), 0.0);
            canvas.paint_host(tmp, mem_dc, &view, &l_big, true);
            assert!(canvas.is_dcomp_active(), "DComp fell back on resized side paint");

            canvas.paint_host_dc(tmp, mem_dc, &view, &l_emb, false);
            GdiFlush();
            let corner_px = *(ptr.cast::<u32>().add(10 * 960 + 10));
            assert_ne!(corner_px & 0x00ff_ffff, 0, "WM_PRINTCLIENT DC path painted black");
            assert!(canvas.is_dcomp_active(), "paint_host_dc must not disable DComp");

            SelectObject(mem_dc, old);
            DeleteObject(dib as _);
            DeleteDC(mem_dc);
            DestroyWindow(tmp);
            println!(
                "PASS: Default desktop DComp PureSurface active (surf={}x{}, grayscale, F_ACC=400, F_TITLE=400)",
                surf_w, surf_h
            );
        } else {
            println!("SKIP: non-Default desktop ({desk:?}), fallback verified");
        }
    }
}

#[test]
fn qq_classic_hint_fits_dialog_and_toast_width() {
    unsafe {
        let canvas = Canvas::new().expect("Canvas::new");
        let w_tip = canvas.measure_text(QQ_EFFICIENCY_TIP, F_SUB);
        let w1 = canvas.measure_text(&qq_classic_hint_line1(99), F_SUB);
        let w2 = canvas.measure_text(QQ_CLASSIC_HINT_LINE2, F_SUB);
        let wt = canvas.measure_text(&qq_classic_toast_text(99), F_BTN);
        // 400 DIP 弹窗卡片宽 352，左右内边距各 10 -> 文本区 332 DIP
        assert!(w_tip <= 324.0, "efficiency tip too wide for 400 DIP dialog: {w_tip}");
        assert!(w1 <= 324.0, "line1 too wide for 400 DIP dialog: {w1}");
        assert!(w2 <= 324.0, "line2 too wide for 400 DIP dialog: {w2}");
        // Toast 最大宽 520 DIP，左右内边距共 40 -> 文本区 480 DIP
        assert!(wt <= 480.0, "toast too wide: {wt}");
    }
}

#[test]
fn glass_surface_bg_and_dcomp_transparency_transitions() {
    let mk_item = |kind: Kind, embedded: bool| ItemView {
        id: if kind == Kind::WeChat { 1 } else { 2 },
        kind,
        label: kind.label(),
        tint: TONES[0],
        badge_mode: desktop::BadgeMode::Initial,
        avatar_path: None,
        account_avatar: None,
        pid: 1,
        name: kind.label().into(),
        status: String::new(),
        badge_text: "01".into(),
        embedded,
        failed: None,
        needs_elevation: false,
        account_failure: None,
        unread: false,
        count: 0,
    };
    let wx_emb = mk_item(Kind::WeChat, true);
    let wx_free = mk_item(Kind::WeChat, false);
    let qq_emb = mk_item(Kind::Qq, true);

    // 1) 状态矩阵：仅玻璃宿主 + 非空态 + 已接入微信才打透明孔
    assert_eq!(
        compute_surface_bg(0xE2EBFA, true, false, Some(&wx_emb), 216),
        SurfaceBg {
            frame_rgb: 0xE2EBFA,
            transparent_from_x: Some(216),
        }
    );
    assert_eq!(
        compute_surface_bg(0xE2EBFA, true, false, Some(&wx_emb), 88),
        SurfaceBg {
            frame_rgb: 0xE2EBFA,
            transparent_from_x: Some(88),
        }
    );
    assert_eq!(
        compute_surface_bg(0xE2EBFA, false, false, Some(&wx_emb), 216).transparent_from_x,
        None
    );
    assert_eq!(
        compute_surface_bg(0xE2EBFA, true, true, Some(&wx_emb), 216).transparent_from_x,
        None
    );
    assert_eq!(
        compute_surface_bg(0xE2EBFA, true, false, Some(&wx_free), 216).transparent_from_x,
        None
    );
    assert_eq!(
        compute_surface_bg(0xE2EBFA, true, false, Some(&qq_emb), 216).transparent_from_x,
        None
    );
    assert_eq!(
        compute_surface_bg(0xE2EBFA, true, false, None, 216).transparent_from_x,
        None
    );

    // 2) Default 桌面实测 DComp 表面状态切换（空态 -> 微信 -> 折叠 -> 深色 -> QQ -> 微信 -> 空态）
    unsafe {
        if !current_desktop_name()
            .as_deref()
            .is_some_and(is_default_desktop_name)
        {
            return;
        }
        let mut canvas = Canvas::new().expect("Canvas::new failed");
        let tmp = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("DCompGlassProbe"),
            WS_POPUP,
            0,
            0,
            960,
            600,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        assert!(!tmp.is_null());
        assert!(canvas.enable_dcomp_for_host(tmp));
        canvas.set_glass_host(true);
        assert!(canvas.is_glass_host());

        let mem_dc = CreateCompatibleDC(null_mut());
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 960,
                biHeight: -600,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = null_mut();
        let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        let old = SelectObject(mem_dc, dib as _);

        let mut view = HostView::default();
        // 空态：全不透明
        let l_vac = compute_layout(960, 600, 96, false, 0, false, None, 0.0);
        canvas.paint_host(tmp, mem_dc, &view, &l_vac, false);
        assert_eq!(
            canvas.dcomp.as_ref().unwrap().filled_bg.unwrap().transparent_from_x,
            None
        );

        // 切入微信嵌入态（即使仅 side_only 标脏左侧，表面也必须同步打出透明孔）
        view.active_id = Some(wx_emb.id);
        view.active_item = Some(wx_emb.clone());
        let l_wx_open = compute_layout(960, 600, 96, false, 1, false, Some((true, 0)), 0.0);
        canvas.paint_host(tmp, mem_dc, &view, &l_wx_open, true);
        assert_eq!(
            canvas.dcomp.as_ref().unwrap().filled_bg.unwrap().transparent_from_x,
            Some(SIDE_OPEN)
        );

        // 侧栏折叠：透明孔起点同步左移到 SIDE_COLLAPSED
        view.collapsed = true;
        let l_wx_fold = compute_layout(960, 600, 96, true, 1, false, Some((true, 0)), 0.0);
        canvas.paint_host(tmp, mem_dc, &view, &l_wx_fold, true);
        assert_eq!(
            canvas.dcomp.as_ref().unwrap().filled_bg.unwrap().transparent_from_x,
            Some(SIDE_COLLAPSED)
        );

        // 切深色主题：frame_rgb 同步更新且保留微信透明孔
        view.dark = true;
        canvas.paint_host(tmp, mem_dc, &view, &l_wx_fold, false);
        let bg_dark = canvas.dcomp.as_ref().unwrap().filled_bg.unwrap();
        assert_eq!(bg_dark.frame_rgb, palette(true).frame);
        assert_eq!(bg_dark.transparent_from_x, Some(SIDE_COLLAPSED));

        // 微信 -> QQ：必须清除透明孔恢复全不透明
        view.active_id = Some(qq_emb.id);
        view.active_item = Some(qq_emb);
        canvas.paint_host(tmp, mem_dc, &view, &l_wx_fold, true);
        assert_eq!(
            canvas.dcomp.as_ref().unwrap().filled_bg.unwrap().transparent_from_x,
            None
        );

        // QQ -> 微信：重新打透明孔
        view.active_id = Some(wx_emb.id);
        view.active_item = Some(wx_emb);
        canvas.paint_host(tmp, mem_dc, &view, &l_wx_fold, true);
        assert_eq!(
            canvas.dcomp.as_ref().unwrap().filled_bg.unwrap().transparent_from_x,
            Some(SIDE_COLLAPSED)
        );

        // 微信 -> 空态：恢复全不透明
        view.active_id = None;
        view.active_item = None;
        canvas.paint_host(tmp, mem_dc, &view, &l_vac, false);
        assert_eq!(
            canvas.dcomp.as_ref().unwrap().filled_bg.unwrap().transparent_from_x,
            None
        );
        assert!(canvas.is_dcomp_active() && canvas.is_glass_host());

        SelectObject(mem_dc, old);
        DeleteObject(dib as _);
        DeleteDC(mem_dc);
        DestroyWindow(tmp);
    }
}
