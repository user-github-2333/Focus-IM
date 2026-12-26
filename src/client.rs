use super::*;
use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

// 账号自动识别最大尝试次数；超过后保留手动“重新识别账号”入口并展示失败原因。
pub const ACCOUNT_AUTO_PROBES: u8 = 8;
pub const ACCOUNT_FAIL_WINDOW: &str = "窗口已变化或无响应";
pub const ACCOUNT_FAIL_UIA: &str = "系统 UIA 不可用";
pub const ACCOUNT_FAIL_CONTROL: &str = "未找到账号控件";
pub const ACCOUNT_FAIL_EMPTY: &str = "未读取到账号信息";
pub const ACCOUNT_FAIL_FEISHU_PROFILE: &str = "本机资料无账号信息";
pub const ACCOUNT_FAIL_FEISHU_ID: &str = "资料缺少账号标识";
pub const ACCOUNT_FAIL_EXHAUSTED: &str = "多次尝试后仍未识别";

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static FOCUS_CANCEL_GEN: AtomicU64 = AtomicU64::new(0);
static PANE_DARK: AtomicBool = AtomicBool::new(false);
// 微信 4.x 的 UIA 选择是空实现，「直达未读会话」只能真实点击会话项；
// 配置里写 "wechat_unread_click": false 可关闭（见 README）。
static WECHAT_UNREAD_CLICK: AtomicBool = AtomicBool::new(true);
static PANE_GLASS: AtomicBool = AtomicBool::new(false);
static PANE_MODAL_OPEN: AtomicBool = AtomicBool::new(false);
static PANE_CLIENT_DRAG: AtomicBool = AtomicBool::new(false);
#[derive(Clone, Copy)]
struct SynthClick {
    pane: usize,
    x: i32,
    y: i32,
    cancel_gen: u64,
    expire_ms: u64,
}

static SYNTH_CLICK: Mutex<Option<SynthClick>> = Mutex::new(None);
const SYNTH_CLICK_TTL_MS: u64 = 80;

unsafe fn primary_mouse_down() -> bool {
    let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
        VK_RBUTTON
    } else {
        VK_LBUTTON
    };
    GetAsyncKeyState(button as i32) < 0
}

fn record_synth_click_at(pane: usize, x: i32, y: i32, cancel_gen: u64, now_ms: u64) {
    if let Ok(mut slot) = SYNTH_CLICK.lock() {
        *slot = Some(SynthClick {
            pane,
            x,
            y,
            cancel_gen,
            expire_ms: now_ms.saturating_add(SYNTH_CLICK_TTL_MS),
        });
    }
}

fn clear_synth_click(pane: usize, x: i32, y: i32, cancel_gen: u64) {
    if let Ok(mut slot) = SYNTH_CLICK.lock() {
        if slot.is_some_and(|s| s.pane == pane && s.x == x && s.y == y && s.cancel_gen == cancel_gen)
        {
            *slot = None;
        }
    }
}

fn take_matching_synth_click_at(
    pane: usize,
    x: i32,
    y: i32,
    now_ms: u64,
    cur_cancel_gen: u64,
    physical_primary_down: bool,
) -> bool {
    let Ok(mut slot) = SYNTH_CLICK.lock() else {
        return false;
    };
    let Some(s) = *slot else {
        return false;
    };
    if now_ms > s.expire_ms || s.cancel_gen != cur_cancel_gen {
        *slot = None;
        return false;
    }
    if physical_primary_down {
        return false;
    }
    if s.pane == pane && (x - s.x).abs() <= 2 && (y - s.y).abs() <= 2 {
        *slot = None;
        return true;
    }
    false
}

pub fn set_pane_modal_open(open: bool) {
    PANE_MODAL_OPEN.store(open, Ordering::Relaxed);
}

pub fn set_pane_client_drag(dragging: bool) {
    PANE_CLIENT_DRAG.store(dragging, Ordering::Relaxed);
}

fn should_focus_on_pane_click(
    modal_open: bool,
    client_drag: bool,
    cur_equals_child: bool,
    cur_is_descendant: bool,
) -> bool {
    !modal_open && !client_drag && !cur_equals_child && !cur_is_descendant
}

pub fn cancel_focus_unread() -> u64 {
    FOCUS_CANCEL_GEN.fetch_add(1, Ordering::SeqCst) + 1
}

fn focus_gen_active(expected: u64) -> bool {
    FOCUS_CANCEL_GEN.load(Ordering::SeqCst) == expected
}

fn sleep_until_cancel(total_ms: u64, cancel_gen: u64) -> bool {
    let mut left = total_ms;
    while left > 0 {
        if !focus_gen_active(cancel_gen) {
            return false;
        }
        let step = left.min(20);
        std::thread::sleep(Duration::from_millis(step));
        left -= step;
    }
    focus_gen_active(cancel_gen)
}

pub fn set_pane_theme(dark: bool) {
    PANE_DARK.store(dark, Ordering::Relaxed);
}

pub fn set_wechat_unread_click(enabled: bool) {
    WECHAT_UNREAD_CLICK.store(enabled, Ordering::Relaxed);
}

pub fn set_pane_glass(enabled: bool) {
    PANE_GLASS.store(enabled, Ordering::Relaxed);
}

const PANE_KIND_WECHAT: isize = 1;
const PANE_KIND_QQ: isize = 2;
const PANE_KIND_FEISHU: isize = 3;
const PANE_KIND_DINGTALK: isize = 4;

fn pane_uses_glass_brush(pane_kind: isize, glass_host: bool) -> bool {
    glass_host && pane_kind == PANE_KIND_WECHAT
}

unsafe fn fill_pane_bg(w: HWND, dc: HDC, r: &RECT) {
    let kind = GetWindowLongPtrW(w, GWLP_USERDATA);
    if pane_uses_glass_brush(kind, PANE_GLASS.load(Ordering::Relaxed)) {
        // DWM 玻璃宿主上纯黑刷 = alpha 0 透明，让宿主 Mica 透给微信半透明边框/导航栏。
        FillRect(dc, r, GetStockObject(BLACK_BRUSH) as HBRUSH);
        return;
    }
    let rgb = if PANE_DARK.load(Ordering::Relaxed) {
        0x141414
    } else {
        0xF0F4FB
    };
    let brush = CreateSolidBrush(ui::colorref(rgb));
    FillRect(dc, r, brush);
    DeleteObject(brush as _);
}

// 客户区右上角原生关闭按钮 × 的实测几何（96 DPI 下的 DIP，贴客户区右边界与顶边）：
// 微信 4.2.x 标题栏高 40 px @125%、按钮宽约 55 px（44×32 DIP）；
// 飞书系（润工作 / 飞书 / Lark）标题栏高 35 px @125%、按钮宽约 42 px（34×28 DIP）。
// 关闭热区与原生 × 命中区一一对应，悬停 chip（30×26 DIP）在热区内居中，
// 因而 chip 中心与原生 × 中心对齐，且不会溢出标题栏。
const WECHAT_CLOSE_BTN_W_DIP: i32 = 44;
const WECHAT_CLOSE_BTN_H_DIP: i32 = 32;
const FEISHU_CLOSE_BTN_W_DIP: i32 = 34;
const FEISHU_CLOSE_BTN_H_DIP: i32 = 28;

fn close_btn_size_dip(kind: Kind) -> (i32, i32) {
    match kind {
        Kind::Feishu => (FEISHU_CLOSE_BTN_W_DIP, FEISHU_CLOSE_BTN_H_DIP),
        _ => (WECHAT_CLOSE_BTN_W_DIP, WECHAT_CLOSE_BTN_H_DIP),
    }
}
const OVERLAY_CLASS: *const u16 = w!("FocusWindow.CloseOverlay");
const CLOSE_HOVER_CLASS: *const u16 = w!("FocusWindow.CloseHover");
const OVERLAY_HOST_PROP: *const u16 = w!("FocusWindow.CloseOverlayHost");
const OVERLAY_LAYERED_PROP: *const u16 = w!("FocusWindow.CloseOverlayLayered");
const OVERLAY_HOVER_PROP: *const u16 = w!("FocusWindow.CloseOverlayHover");
const OVERLAY_POPUP_PROP: *const u16 = w!("FocusWindow.CloseOverlayPopup");
const OVERLAY_PANE_PROP: *const u16 = w!("FocusWindow.CloseOverlayPane");
const CLOSE_CHIP_W_DIP: f32 = 30.0;
const CLOSE_CHIP_H_DIP: f32 = 26.0;
const CLOSE_CHIP_RADIUS_DIP: f32 = 8.0;
const CLOSE_GLYPH_HALF_DIP: f32 = 4.2;
const CLOSE_GLYPH_STROKE_DIP: f32 = 0.72;
const CLOSE_COLOR_HOVER: [u8; 3] = [0xC4, 0x2B, 0x1C];
const CLOSE_COLOR_PRESSED: [u8; 3] = [0xA0, 0x20, 0x14];
const EDGE_OVERLAY_CLASS: *const u16 = w!("FocusWindow.EdgeOverlay");
const EDGE_BORDER_DIP: i32 = 6;
const EDGE_CORNER_DIP: i32 = 12;

// 嵌入区覆盖宿主上/右/下外边缘与右上、右下角；左侧是宿主侧栏，不设缩放条带。
fn edge_resize_code(x: i32, y: i32, width: i32, height: i32, dpi: i32) -> Option<usize> {
    if x < 0 || y < 0 || x >= width || y >= height || width <= 0 || height <= 0 {
        return None;
    }
    let border = ui::scale(EDGE_BORDER_DIP, dpi).max(EDGE_BORDER_DIP);
    let corner = ui::scale(EDGE_CORNER_DIP, dpi).max(EDGE_CORNER_DIP);
    let top = y < border;
    let bottom = y >= height - border;
    let right = x >= width - border;
    if top && x >= width - corner {
        return Some(HTTOPRIGHT as usize);
    }
    if bottom && x >= width - corner {
        return Some(HTBOTTOMRIGHT as usize);
    }
    if right && y < corner {
        return Some(HTTOPRIGHT as usize);
    }
    if right && y >= height - corner {
        return Some(HTBOTTOMRIGHT as usize);
    }
    if top {
        return Some(HTTOP as usize);
    }
    if bottom {
        return Some(HTBOTTOM as usize);
    }
    if right {
        return Some(HTRIGHT as usize);
    }
    None
}

fn edge_resize_cursor(ht: u32) -> Option<*const u16> {
    match ht {
        HTLEFT | HTRIGHT => Some(IDC_SIZEWE),
        HTTOP | HTBOTTOM => Some(IDC_SIZENS),
        HTTOPLEFT | HTBOTTOMRIGHT => Some(IDC_SIZENWSE),
        HTTOPRIGHT | HTBOTTOMLEFT => Some(IDC_SIZENESW),
        _ => None,
    }
}

unsafe fn edge_overlay_ht(w: HWND, lp: isize) -> Option<usize> {
    let pane = overlay_pane(w);
    if pane.is_null() {
        return None;
    }
    let host = GetParent(pane);
    if host.is_null() || IsZoomed(host) != 0 {
        return None;
    }
    let mut pt = POINT {
        x: (lp & 0xffff) as i16 as i32,
        y: ((lp >> 16) & 0xffff) as i16 as i32,
    };
    if ScreenToClient(pane, &mut pt) == 0 {
        return None;
    }
    let mut cr = RECT::default();
    if GetClientRect(pane, &mut cr) == 0 {
        return None;
    }
    let dpi = GetDpiForWindow(pane).max(96) as i32;
    edge_resize_code(pt.x, pt.y, cr.right, cr.bottom, dpi)
}

unsafe fn edge_overlay_nclbuttondown(w: HWND, wp: usize, lp: isize) -> Option<isize> {
    if edge_resize_cursor(wp as u32).is_none() {
        return None;
    }
    let pane = overlay_pane(w);
    let host = GetParent(pane);
    if host.is_null() || IsWindow(host) == 0 {
        return None;
    }
    // 走宿主原生 DefWindowProc 缩放循环，保留系统尺寸约束与贴边行为。
    SendMessageW(host, WM_NCLBUTTONDOWN, wp, lp);
    Some(0)
}

unsafe fn paint_close_overlay_fallback(w: HWND, dc: HDC) {
    let dark = PANE_DARK.load(Ordering::Relaxed);
    let mut r = RECT::default();
    GetClientRect(w, &mut r);
    let bg = CreateSolidBrush(ui::colorref(if dark { 0x1F1F1F } else { 0xF3F3F3 }));
    FillRect(dc, &r, bg);
    DeleteObject(bg as _);
    let fg = if dark { 0xD0D0D0 } else { 0x3A3A3A };
    let pen = CreatePen(PS_SOLID, 1, ui::colorref(fg));
    let old = SelectObject(dc, pen as _);
    let cx = (r.left + r.right) / 2;
    let cy = (r.top + r.bottom) / 2;
    let d = 5;
    MoveToEx(dc, cx - d, cy - d, null_mut());
    LineTo(dc, cx + d, cy + d);
    MoveToEx(dc, cx + d, cy - d, null_mut());
    LineTo(dc, cx - d, cy + d);
    SelectObject(dc, old);
    DeleteObject(pen as _);
}

fn close_hover_rounded_sdf(
    px: f32,
    py: f32,
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    radius: f32,
) -> f32 {
    let r = radius.min(hw).min(hh);
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn close_hover_segment_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (vx, vy) = (bx - ax, by - ay);
    let (wx, wy) = (px - ax, py - ay);
    let t = ((wx * vx + wy * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
    (px - (ax + t * vx)).hypot(py - (ay + t * vy))
}

// 预乘 alpha 的 BGRA 像素：紧凑圆角红底 + 抗锯齿白色 ×，供顶层透明弹出层使用。
fn close_hover_pixels(
    width: i32,
    height: i32,
    radius: f32,
    glyph: f32,
    stroke: f32,
    pressed: bool,
) -> Vec<u8> {
    let (w, h) = (width.max(1) as usize, height.max(1) as usize);
    let mut out = vec![0u8; w * h * 4];
    let bg = if pressed {
        CLOSE_COLOR_PRESSED
    } else {
        CLOSE_COLOR_HOVER
    };
    let hw = w as f32 * 0.5;
    let hh = h as f32 * 0.5;
    let (cx, cy) = (hw, hh);
    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let alpha =
                (0.5 - close_hover_rounded_sdf(px, py, cx, cy, hw, hh, radius)).clamp(0.0, 1.0);
            if alpha <= 0.0 {
                continue;
            }
            let d = close_hover_segment_dist(
                px,
                py,
                cx - glyph,
                cy - glyph,
                cx + glyph,
                cy + glyph,
            )
            .min(close_hover_segment_dist(
                px,
                py,
                cx + glyph,
                cy - glyph,
                cx - glyph,
                cy + glyph,
            ));
            let glyph_a = (stroke + 0.5 - d).clamp(0.0, 1.0);
            let p = (y * w + x) * 4;
            for (channel, dst) in [(0usize, 2usize), (1, 1), (2, 0)] {
                let base = bg[channel] as f32;
                let value = (base * (1.0 - glyph_a) + 255.0 * glyph_a) * alpha;
                out[p + dst] = value.round().clamp(0.0, 255.0) as u8;
            }
            out[p + 3] = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

unsafe fn ensure_close_hover_class() -> *const u16 {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        let wc = WNDCLASSW {
            hInstance: GetModuleHandleW(null()),
            lpfnWndProc: Some(DefWindowProcW),
            lpszClassName: CLOSE_HOVER_CLASS,
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
    CLOSE_HOVER_CLASS
}

// 子窗不支持 UpdateLayeredWindow 的逐像素透明，悬停视觉改由无激活、可穿透的顶层弹出层承载，
// 下面的覆盖子窗始终保留完整点击热区。
unsafe fn create_close_hover_popup(overlay: HWND, host: HWND) -> HWND {
    let popup = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        ensure_close_hover_class(),
        null(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        host,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if !popup.is_null() {
        SetPropW(overlay, OVERLAY_POPUP_PROP, popup as HANDLE);
    }
    popup
}

unsafe fn hide_close_hover_popup(overlay: HWND) {
    let popup = GetPropW(overlay, OVERLAY_POPUP_PROP) as HWND;
    if !popup.is_null() && IsWindow(popup) != 0 && IsWindowVisible(popup) != 0 {
        ShowWindow(popup, SW_HIDE);
    }
}

unsafe fn show_close_hover_popup(overlay: HWND, pressed: bool) {
    let popup = GetPropW(overlay, OVERLAY_POPUP_PROP) as HWND;
    if popup.is_null() || IsWindow(popup) == 0 {
        return;
    }
    let mut wr = RECT::default();
    if GetWindowRect(overlay, &mut wr) == 0 {
        return;
    }
    let (ow, oh) = (wr.right - wr.left, wr.bottom - wr.top);
    if ow <= 0 || oh <= 0 {
        return;
    }
    let dpi = GetDpiForWindow(overlay).max(96) as f32 / 96.0;
    let cw = (CLOSE_CHIP_W_DIP * dpi).round().max(16.0) as i32;
    let ch = (CLOSE_CHIP_H_DIP * dpi).round().max(14.0) as i32;
    let pixels = close_hover_pixels(
        cw,
        ch,
        CLOSE_CHIP_RADIUS_DIP * dpi,
        CLOSE_GLYPH_HALF_DIP * dpi,
        CLOSE_GLYPH_STROKE_DIP * dpi,
        pressed,
    );
    let mem_dc = CreateCompatibleDC(null_mut());
    if mem_dc.is_null() {
        return;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: cw,
            biHeight: -ch,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = null_mut();
    let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if dib.is_null() || bits.is_null() {
        DeleteDC(mem_dc);
        return;
    }
    std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());
    let old = SelectObject(mem_dc, dib as _);
    let dst = POINT {
        x: wr.left + (ow - cw) / 2,
        y: wr.top + (oh - ch) / 2,
    };
    let size = SIZE { cx: cw, cy: ch };
    let src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let ok = UpdateLayeredWindow(
        popup,
        null_mut(),
        &dst,
        &size,
        mem_dc,
        &src,
        0,
        &blend,
        ULW_ALPHA,
    );
    if ok != 0 && IsWindowVisible(popup) == 0 {
        ShowWindow(popup, SW_SHOWNOACTIVATE);
    }
    SelectObject(mem_dc, old);
    DeleteObject(dib as _);
    DeleteDC(mem_dc);
}

// 非分层回退：先铺底，再在中央画紧凑圆角关闭按钮（GDI 无抗锯齿）。
unsafe fn paint_close_overlay_hover(w: HWND, dc: HDC, pressed: bool) {
    paint_close_overlay_fallback(w, dc);
    let mut r = RECT::default();
    GetClientRect(w, &mut r);
    if r.right <= 0 || r.bottom <= 0 {
        return;
    }
    let scale = GetDpiForWindow(w).max(96) as f32 / 96.0;
    let cw = (CLOSE_CHIP_W_DIP * scale).round().max(16.0) as i32;
    let ch = (CLOSE_CHIP_H_DIP * scale).round().max(14.0) as i32;
    let radius = (CLOSE_CHIP_RADIUS_DIP * scale).round().max(2.0) as i32;
    let x = (r.left + r.right - cw) / 2;
    let y = (r.top + r.bottom - ch) / 2;
    let bg = if pressed { 0xA02014 } else { 0xC42B1C };
    let brush = CreateSolidBrush(ui::colorref(bg));
    let old_brush = SelectObject(dc, brush as _);
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    RoundRect(dc, x, y, x + cw, y + ch, radius * 2, radius * 2);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(brush as _);
    let cx = (r.left + r.right) / 2;
    let cy = (r.top + r.bottom) / 2;
    let g = (CLOSE_GLYPH_HALF_DIP * scale).round() as i32;
    let stroke = (CLOSE_GLYPH_STROKE_DIP * scale * 2.0).round().max(1.0) as i32;
    let pen = CreatePen(PS_SOLID, stroke, ui::colorref(0xFFFFFF));
    let old = SelectObject(dc, pen as _);
    MoveToEx(dc, cx - g, cy - g, null_mut());
    LineTo(dc, cx + g, cy + g);
    MoveToEx(dc, cx + g, cy - g, null_mut());
    LineTo(dc, cx - g, cy + g);
    SelectObject(dc, old);
    DeleteObject(pen as _);
}

unsafe fn size_close_overlay_region(w: HWND, width: i32, height: i32) {
    if width <= 1 || height <= 1 {
        return;
    }
    let radius = (height / 5).max(4);
    let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, radius, radius);
    if region.is_null() {
        return;
    }
    if SetWindowRgn(w, region, 0) == 0 {
        DeleteObject(region);
    }
}

unsafe fn close_overlay_state(w: HWND) -> u8 {
    GetPropW(w, OVERLAY_HOVER_PROP) as usize as u8
}

unsafe fn reset_close_overlay_hover(w: HWND) {
    set_close_overlay_state(w, 0);
    hide_close_hover_popup(w);
}

unsafe fn set_close_overlay_state(w: HWND, state: u8) {
    let old = close_overlay_state(w);
    if old == state {
        return;
    }
    if state == 0 {
        RemovePropW(w, OVERLAY_HOVER_PROP);
    } else {
        SetPropW(w, OVERLAY_HOVER_PROP, state as usize as HANDLE);
    }
    if !GetPropW(w, OVERLAY_LAYERED_PROP).is_null() {
        if state == 0 {
            hide_close_hover_popup(w);
        } else {
            show_close_hover_popup(w, state >= 2);
        }
    } else {
        InvalidateRect(w, null(), 0);
    }
}

unsafe extern "system" fn close_overlay_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    match m {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            if GetPropW(w, OVERLAY_LAYERED_PROP).is_null() {
                let state = close_overlay_state(w);
                if state > 0 {
                    paint_close_overlay_hover(w, dc, state >= 2);
                } else {
                    // 无 DWM 的隔离桌面回退自绘匹配 ×。
                    paint_close_overlay_fallback(w, dc);
                }
            }
            EndPaint(w, &ps);
            0
        }
        WM_SIZE => {
            let width = (lp & 0xffff) as i32;
            let height = ((lp >> 16) & 0xffff) as i32;
            size_close_overlay_region(w, width, height);
            let state = close_overlay_state(w);
            if state > 0 {
                show_close_hover_popup(w, state >= 2);
            }
            0
        }
        WM_MOVE => {
            let state = close_overlay_state(w);
            if state > 0 {
                show_close_hover_popup(w, state >= 2);
            }
            0
        }
        WM_MOUSEMOVE => {
            if close_overlay_state(w) == 0 {
                set_close_overlay_state(w, 1);
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: w,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut track);
            0
        }
        WM_MOUSELEAVE => {
            set_close_overlay_state(w, 0);
            0
        }
        WM_SHOWWINDOW if wp == 0 => {
            reset_close_overlay_hover(w);
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if close_overlay_state(w) != 0 {
                set_close_overlay_state(w, 2);
            }
            0
        }
        WM_LBUTTONUP => {
            set_close_overlay_state(w, 0);
            // 命中微信 / 飞书系自带 × 区域：仅通知宿主自身收至 Focus 托盘，绝不把点击透传给客户端。
            let host = GetPropW(w, OVERLAY_HOST_PROP) as HWND;
            if !host.is_null() && IsWindow(host) != 0 {
                PostMessageW(host, WM_CLOSE, 0, 0);
            }
            0
        }
        WM_NCDESTROY => {
            let popup = GetPropW(w, OVERLAY_POPUP_PROP) as HWND;
            if !popup.is_null() {
                RemovePropW(w, OVERLAY_POPUP_PROP);
                if IsWindow(popup) != 0 {
                    DestroyWindow(popup);
                }
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_NCHITTEST => edge_overlay_ht(w, lp).unwrap_or(HTCLIENT as usize) as isize,
        WM_SETCURSOR => {
            if let Some(cursor) = edge_resize_cursor((lp & 0xffff) as u32) {
                SetCursor(LoadCursorW(null_mut(), cursor));
                return 1;
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_NCLBUTTONDOWN => {
            if let Some(res) = edge_overlay_nclbuttondown(w, wp, lp) {
                set_close_overlay_state(w, 0);
                return res;
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP => 0,
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

unsafe extern "system" fn edge_overlay_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    match m {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(w, &mut ps);
            EndPaint(w, &ps);
            0
        }
        WM_PRINTCLIENT | WM_PRINT => 0,
        WM_NCHITTEST => edge_overlay_ht(w, lp).unwrap_or(HTCLIENT as usize) as isize,
        WM_SETCURSOR => {
            if let Some(cursor) = edge_resize_cursor((lp & 0xffff) as u32) {
                SetCursor(LoadCursorW(null_mut(), cursor));
                return 1;
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_NCLBUTTONDOWN => {
            if let Some(res) = edge_overlay_nclbuttondown(w, wp, lp) {
                return res;
            }
            DefWindowProcW(w, m, wp, lp)
        }
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

unsafe fn ensure_edge_overlay_class() -> *const u16 {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        let wc = WNDCLASSW {
            hInstance: GetModuleHandleW(null()),
            lpfnWndProc: Some(edge_overlay_proc),
            lpszClassName: EDGE_OVERLAY_CLASS,
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
    EDGE_OVERLAY_CLASS
}

unsafe fn create_edge_overlay(pane: HWND) -> HWND {
    let class = ensure_edge_overlay_class();
    let inst = GetModuleHandleW(null());
    let mut overlay = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_NOACTIVATE,
        class,
        null(),
        WS_CHILD | WS_CLIPSIBLINGS,
        0,
        0,
        1,
        1,
        pane,
        null_mut(),
        inst,
        null(),
    );
    if !overlay.is_null() && SetLayeredWindowAttributes(overlay, 0, 1, LWA_ALPHA) == 0 {
        DestroyWindow(overlay);
        overlay = null_mut();
    }
    // 应用 manifest 声明 Windows 10/11 supportedOS 后 layered 子窗可用；
    // 若仍不可用则不创建普通子窗，避免遮挡客户端像素形成灰/黑边（此时仅缺少边缘缩放热区）。
    if !overlay.is_null() {
        SetWindowPos(
            overlay,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    overlay
}

unsafe fn ensure_overlay_class() -> *const u16 {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        let wc = WNDCLASSW {
            hInstance: GetModuleHandleW(null()),
            lpfnWndProc: Some(close_overlay_proc),
            lpszClassName: OVERLAY_CLASS,
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
    OVERLAY_CLASS
}

// 微信与飞书系（润工作 / 飞书 / Lark）的右上角 × 由覆盖层拦截，仅通知宿主收至托盘，
// 避免客户端自行隐藏后被迫脱离嵌入、失去未读检测。
fn uses_close_overlay(kind: Kind) -> bool {
    matches!(kind, Kind::WeChat | Kind::Feishu)
}

unsafe fn create_close_overlay(pane: HWND, host: HWND) -> HWND {
    let class = ensure_overlay_class();
    let inst = GetModuleHandleW(null());
    // 关闭热区必须是宿主拥有的顶层无激活分层弹窗，而不是 pane 的兄弟子窗：
    // Chromium/Electron 客户端会自行把自身提升到兄弟子窗顶层，曾把子窗覆盖层压在下面，
    // 导致点击实际落到客户端自带 ×，客户端自行隐藏后恢复宿主出现白屏。
    let mut overlay = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        class,
        null(),
        WS_POPUP | WS_CLIPSIBLINGS,
        0,
        0,
        1,
        1,
        host,
        null_mut(),
        inst,
        null(),
    );
    let mut layered = !overlay.is_null();
    if overlay.is_null() {
        // 隔离桌面等无 DWM 环境不支持 layered 弹窗，回退普通弹窗自绘 ×。
        overlay = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class,
            null(),
            WS_POPUP | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            host,
            null_mut(),
            inst,
            null(),
        );
        layered = false;
    }
    if overlay.is_null() {
        return null_mut();
    }
    if layered && SetLayeredWindowAttributes(overlay, 0, 1, LWA_ALPHA) != 0 {
        let popup = create_close_hover_popup(overlay, host);
        if popup.is_null() {
            // 弹出层创建失败时退回覆盖层自绘，保持悬停反馈可见。
            SetLayeredWindowAttributes(overlay, 0, 255, LWA_ALPHA);
        } else {
            SetPropW(overlay, OVERLAY_LAYERED_PROP, 1 as HANDLE);
        }
    }
    SetPropW(overlay, OVERLAY_HOST_PROP, host as HANDLE);
    SetPropW(overlay, OVERLAY_PANE_PROP, pane as HANDLE);
    SetPropW(pane, OVERLAY_PANE_PROP, overlay as HANDLE);
    overlay
}

unsafe fn find_child_class(pane: HWND, wanted: &str) -> HWND {
    let mut child = GetWindow(pane, GW_CHILD);
    while !child.is_null() {
        let mut class = [0u16; 64];
        let n = GetClassNameW(child, class.as_mut_ptr(), class.len() as i32);
        if n > 0 {
            let name = String::from_utf16_lossy(&class[..n as usize]);
            if name == wanted {
                return child;
            }
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    null_mut()
}

unsafe fn find_close_overlay(pane: HWND) -> HWND {
    let overlay = GetPropW(pane, OVERLAY_PANE_PROP) as HWND;
    if !overlay.is_null() && IsWindow(overlay) != 0 {
        overlay
    } else {
        null_mut()
    }
}

unsafe fn find_edge_overlay(pane: HWND) -> HWND {
    find_child_class(pane, "FocusWindow.EdgeOverlay")
}

// 关闭热区是顶层弹窗，记录所属 pane；边缘覆盖子窗没有该属性，直接取父窗口。
unsafe fn overlay_pane(w: HWND) -> HWND {
    let pane = GetPropW(w, OVERLAY_PANE_PROP) as HWND;
    if !pane.is_null() && IsWindow(pane) != 0 {
        pane
    } else {
        GetParent(w)
    }
}

// 取 pane 下真正的客户端子窗（跳过关闭覆盖窗），供点击聚焦判断使用。
unsafe fn pane_client_child(pane: HWND) -> HWND {
    let mut child = GetWindow(pane, GW_CHILD);
    while !child.is_null() {
        let mut class = [0u16; 64];
        let n = GetClassNameW(child, class.as_mut_ptr(), class.len() as i32);
        if n > 0 {
            let name = String::from_utf16_lossy(&class[..n as usize]);
            if name != "FocusWindow.CloseOverlay" && name != "FocusWindow.EdgeOverlay" {
                return child;
            }
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    null_mut()
}

// 关闭热区矩形：对齐 pane 客户区右上角原生 × 命中区（微信 44×32 DIP，飞书系 34×28 DIP）；
// pane 过小时不显示，避免遮住主体内容。
fn close_overlay_rect(
    kind: Kind,
    origin_x: i32,
    origin_y: i32,
    width: i32,
    height: i32,
    dpi: i32,
) -> Option<(i32, i32, i32, i32)> {
    let dpi = dpi.max(96);
    let (w_dip, h_dip) = close_btn_size_dip(kind);
    let bw = ui::scale(w_dip, dpi);
    let bh = ui::scale(h_dip, dpi);
    if width <= bw || height <= bh {
        return None;
    }
    Some((origin_x + width - bw, origin_y, bw, bh))
}

// 关闭热区屏幕坐标：随宿主移动/缩放实时重算。
unsafe fn close_overlay_screen_rect(
    kind: Kind,
    pane: HWND,
) -> Option<(i32, i32, i32, i32)> {
    let mut pane_client = RECT::default();
    if GetClientRect(pane, &mut pane_client) == 0 {
        return None;
    }
    let mut origin = POINT { x: 0, y: 0 };
    if ClientToScreen(pane, &mut origin) == 0 {
        return None;
    }
    close_overlay_rect(
        kind,
        origin.x,
        origin.y,
        pane_client.right,
        pane_client.bottom,
        GetDpiForWindow(pane) as i32,
    )
}

unsafe fn overlay_hit_click(pane: HWND, lp: isize) -> bool {
    let px = (lp & 0xffff) as i16 as i32;
    let py = ((lp >> 16) & 0xffff) as i16 as i32;
    let overlay = find_close_overlay(pane);
    if !overlay.is_null() && IsWindowVisible(overlay) != 0 {
        let mut pt = POINT { x: px, y: py };
        if ClientToScreen(pane, &mut pt) != 0 {
            let mut r = RECT::default();
            if GetWindowRect(overlay, &mut r) != 0
                && pt.x >= r.left
                && pt.x < r.right
                && pt.y >= r.top
                && pt.y < r.bottom
            {
                return true;
            }
        }
    }
    // 边缘缩放覆盖层命中同样不触发 pane 聚焦/PANE_CLICK。
    let edge = find_edge_overlay(pane);
    if edge.is_null() || IsWindowVisible(edge) == 0 {
        return false;
    }
    let mut cr = RECT::default();
    if GetClientRect(pane, &mut cr) == 0 {
        return false;
    }
    let dpi = GetDpiForWindow(pane).max(96) as i32;
    edge_resize_code(px, py, cr.right, cr.bottom, dpi).is_some()
}

unsafe extern "system" fn pane_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    match m {
        WM_ERASEBKGND => {
            let dc = wp as HDC;
            let mut r = RECT::default();
            if !dc.is_null() && GetClientRect(w, &mut r) != 0 {
                fill_pane_bg(w, dc, &r);
            }
            return 1;
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            fill_pane_bg(w, dc, &ps.rcPaint);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PARENTNOTIFY => {
            let ev = (wp & 0xffff) as u32;
            if matches!(ev, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
                if ev == WM_LBUTTONDOWN {
                    let px = (lp & 0xffff) as i16 as i32;
                    let py = ((lp >> 16) & 0xffff) as i16 as i32;
                    let cur_gen = FOCUS_CANCEL_GEN.load(Ordering::SeqCst);
                    if take_matching_synth_click_at(
                        w as usize,
                        px,
                        py,
                        GetTickCount64(),
                        cur_gen,
                        primary_mouse_down(),
                    ) {
                        // 忽略 post_client_click 自己冒泡的 WM_PARENTNOTIFY，避免自杀取消 FocusUnread。
                        return DefWindowProcW(w, m, wp, lp);
                    }
                }
                let parent = GetParent(w);
                if !parent.is_null() {
                    // 关闭覆盖窗命中时由覆盖窗自行通知宿主收托盘，不触发 pane 聚焦/PANE_CLICK。
                    if overlay_hit_click(w, lp) {
                        return DefWindowProcW(w, m, wp, lp);
                    }
                    if IsWindowVisible(w) != 0
                        && IsWindowVisible(parent) != 0
                        && IsIconic(parent) == 0
                        && IsWindowEnabled(parent) != 0
                        && GetWindowLongW(parent, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE == 0
                    {
                        let child = pane_client_child(w);
                        if !child.is_null()
                            && IsWindowVisible(child) != 0
                            && IsHungAppWindow(child) == 0
                        {
                            let cur = GetFocus();
                            let modal_open = PANE_MODAL_OPEN.load(Ordering::Relaxed);
                            let client_drag = PANE_CLIENT_DRAG.load(Ordering::Relaxed);
                            let cur_is_descendant = !cur.is_null() && IsChild(child, cur) != 0;
                            if should_focus_on_pane_click(
                                modal_open,
                                client_drag,
                                cur == child,
                                cur_is_descendant,
                            ) {
                                SetFocus(child);
                            }
                        }
                    }
                    let msg = if ev == WM_LBUTTONDOWN {
                        PANE_CLICK
                    } else {
                        PANE_INPUT
                    };
                    PostMessageW(parent, msg, w as usize, lp);
                }
            }
            DefWindowProcW(w, m, wp, lp)
        }
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

unsafe fn ensure_pane_class() -> *const u16 {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    let cls = w!("FocusWindow.Pane");
    REGISTERED.call_once(|| {
        let wc = WNDCLASSW {
            hInstance: GetModuleHandleW(null()),
            lpfnWndProc: Some(pane_proc),
            lpszClassName: cls,
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
    cls
}

pub fn next_client_id() -> u64 {
    NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::*;

pub const ACCOUNT_READY: u32 = WM_APP + 9;
pub const NEXT_UNREAD_MISS: u32 = WM_APP + 15;
pub const PANE_CLICK: u32 = WM_APP + 16;
pub const PANE_INPUT: u32 = WM_APP + 18;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    WeChat,
    Qq,
    Feishu,
    DingTalk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceSync {
    Unchanged,
    Restored,
    Deferred,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::WeChat => "微信",
            Self::Qq => "QQ",
            Self::Feishu => "飞书",
            Self::DingTalk => "钉钉",
        }
    }

    // 添加账号等尚未区分具体客户端的场景，飞书系统一显示为「飞书系」。
    pub fn add_label(self) -> &'static str {
        match self {
            Self::Feishu => "飞书系",
            _ => self.label(),
        }
    }

    // 已知可执行文件路径时，飞书系按实际客户端返回品牌名（润工作/Lark/飞书）。
    pub fn label_for_path(self, path: &std::path::Path) -> &'static str {
        if self == Self::Feishu {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_ascii_lowercase();
                if lower.starts_with("rwork") {
                    return "润工作";
                }
                if lower.starts_with("lark") {
                    return "Lark";
                }
            }
            return "飞书";
        }
        self.label()
    }

    pub fn keep_on_hide(self) -> bool {
        matches!(self, Self::WeChat | Self::Qq | Self::Feishu)
    }

    // Electron/Chromium 客户端共享同一套嵌入、焦点与采样语义。
    pub fn chromium(self) -> bool {
        matches!(self, Self::Qq | Self::Feishu)
    }

    // 飞书系（润工作/飞书/Lark）共用同一进程文件名集合。
    pub fn matches_path(self, path: &std::path::Path) -> bool {
        path.file_name().is_some_and(|n| match self {
            Self::WeChat => {
                n.eq_ignore_ascii_case("Weixin.exe") || n.eq_ignore_ascii_case("WeChat.exe")
            }
            Self::Qq => n.eq_ignore_ascii_case("QQ.exe"),
            Self::Feishu => {
                n.eq_ignore_ascii_case("Rwork3.0.exe")
                    || n.eq_ignore_ascii_case("Rwork.exe")
                    || n.eq_ignore_ascii_case("Feishu.exe")
                    || n.eq_ignore_ascii_case("Lark.exe")
            }
            Self::DingTalk => n.eq_ignore_ascii_case("DingTalk.exe"),
        })
    }
}

pub struct Client {
    #[allow(dead_code)]
    pub id: u64,
    pub generation: u64,
    pub kind: Kind,
    // 飞书系按进程/标题区分品牌（润工作/飞书/Lark），其余平台与 Kind 默认名一致。
    pub label: &'static str,
    pub hwnd: HWND,
    pub pid: u32,
    pub start_time: u64,
    pub key: String,
    pub account: Option<String>,
    // 兼容旧版 feishu:account: 键，账号资料识别后同时记录，用于配置迁移读取。
    pub account_aliases: Vec<String>,
    pub account_probes: u8,
    // 每次账号识别请求的递增序号，用于丢弃过期结果。
    pub account_attempt: u64,
    // 最近一次账号识别失败原因与时间；识别成功后清空。
    pub account_failure: Option<&'static str>,
    pub account_failure_at: Option<Instant>,
    pub number: usize,
    pub note: String,
    pub tone: Option<usize>,
    pub badge_mode: desktop::BadgeMode,
    pub avatar_path: Option<String>,
    pub account_avatar: Option<Arc<Avatar>>,
    pub avatar_probe_at: Option<Instant>,
    pub avatar_rechecks_left: u8,
    pub focus: HWND,
    pub badge: bool,
    pub badge_count: u32,
    pub flash: bool,
    pub tray_flash: bool,
    pub count: u32,
    // 按窗口记录本次尚未查看的提醒，拖拽改变顺序不会改变目标。
    pub pending: Option<Instant>,
    pub failed: Option<String>,
    // 接入失败是否由“客户端为管理员、宿主为普通权限”导致，需要以管理员身份重启宿主。
    pub needs_elevation: bool,
    pub embedded: Option<Embedded>,
}

pub struct Embedded {
    pub pane: HWND,
    pub surface: HWND,
    pub overlay: HWND,
    pub edge_overlay: HWND,
    pub parked: bool,
    pub hidden_by_close: bool,
    // 飞书系停靠到后台时由宿主主动隐藏客户端窗口：停在屏幕外但“可见”会让客户端
    // 认为界面仍开着，把当前会话的新消息直接标成已读。
    pub hidden_parked: bool,
    pub last_badge_sample: Option<Instant>,
    gpu_child_missing_since: Option<(Instant, u8)>,
    pub attached_at: u64,
    orig_parent: HWND,
    was_visible: bool,
    placement: WINDOWPLACEMENT,
    style: u32,
    exstyle: u32,
    last_screen_pos: Cell<Option<(i32, i32)>>,
    // 首次接入后同步状态机：同尺寸再接入时通过真实异步 1px 宽扰动再恢复，
    // 迫使 Chromium/Electron 产生真实不同宽度的 resize 并重建跨进程 DComp/Viz 表面，避免白屏。
    post_attach_sync: Cell<PostAttachSync>,
}

const POST_ATTACH_NUDGE_TIMEOUT_MS: u64 = 350;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostAttachSync {
    None,
    Pending,
    Nudging {
        nudge_w: i32,
        target_w: i32,
        target_h: i32,
        started_at: Instant,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostAttachStep {
    Normal,
    StartNudge { nudge_w: i32, target_h: i32 },
    WaitNudge,
    RestoreTarget { target_w: i32, target_h: i32 },
}

fn step_post_attach_sync(
    state: PostAttachSync,
    cur_w: i32,
    cur_h: i32,
    target_w: i32,
    target_h: i32,
    now: Instant,
) -> (PostAttachSync, PostAttachStep) {
    match state {
        PostAttachSync::None => (PostAttachSync::None, PostAttachStep::Normal),
        PostAttachSync::Pending => {
            if cur_w != target_w || cur_h != target_h {
                (PostAttachSync::None, PostAttachStep::Normal)
            } else {
                let nudge_w = (target_w - 1).max(1);
                (
                    PostAttachSync::Nudging {
                        nudge_w,
                        target_w,
                        target_h,
                        started_at: now,
                    },
                    PostAttachStep::StartNudge { nudge_w, target_h },
                )
            }
        }
        PostAttachSync::Nudging {
            nudge_w,
            target_w: nudged_w,
            target_h: nudged_h,
            started_at,
        } => {
            if target_w != nudged_w || target_h != nudged_h {
                (PostAttachSync::None, PostAttachStep::Normal)
            } else if cur_w == nudge_w
                || now.saturating_duration_since(started_at)
                    >= Duration::from_millis(POST_ATTACH_NUDGE_TIMEOUT_MS)
            {
                (
                    PostAttachSync::None,
                    PostAttachStep::RestoreTarget { target_w, target_h },
                )
            } else {
                (state, PostAttachStep::WaitNudge)
            }
        }
    }
}

const GPU_MISSING_DEBOUNCE_COUNT: u8 = 3;
const GPU_MISSING_DEBOUNCE_MS: u64 = 1500;

// 飞书系在后台停靠并隐藏客户端，未读数由辅助功能接口提供。
fn should_park_feishu(live: bool, selected: bool) -> bool {
    !(live && selected)
}

fn should_unpark_on_missing_gpu_child(
    missing_state: &mut Option<(Instant, u8)>,
    now: Instant,
) -> bool {
    let (since, count) = match missing_state {
        Some((since, count)) => {
            *count = count.saturating_add(1);
            (*since, *count)
        }
        None => {
            *missing_state = Some((now, 1));
            (now, 1)
        }
    };
    count >= GPU_MISSING_DEBOUNCE_COUNT
        || now.saturating_duration_since(since) >= Duration::from_millis(GPU_MISSING_DEBOUNCE_MS)
}

fn parse_title(kind: Kind, s: &str) -> Option<u32> {
    let s = s.to_lowercase().replace(char::is_whitespace, "");
    let bases: &[&str] = match kind {
        Kind::WeChat => &["微信", "wechat", "weixin"],
        Kind::Qq => &["qq"],
        // 润工作主标题为「润工作3.0」，飞书/Lark 定制版可能只显示品牌名。
        Kind::Feishu => &[
            "润工作3.0", "润工作", "rwork3.0", "rwork", "飞书", "feishu", "lark",
        ],
        Kind::DingTalk => &["钉钉", "dingtalk"],
    };
    for &base in bases {
        let Some(extra) = s.strip_prefix(base).or_else(|| s.strip_suffix(base)) else {
            continue;
        };
        if extra.is_empty() {
            return Some(0);
        }
        for (a, b) in [('(', ')'), ('[', ']'), ('（', '）'), ('【', '】')] {
            if let Some(n) = extra.strip_prefix(a).and_then(|n| n.strip_suffix(b)) {
                let n = n.strip_suffix('+').unwrap_or(n);
                if n.bytes().all(|b| b.is_ascii_digit()) {
                    return n.parse().ok();
                }
            }
        }
    }
    // 飞书系/钉钉标题可能附带会话名或组织名，进程路径已严格校验，出现品牌名即可视为有效。
    if matches!(kind, Kind::Feishu | Kind::DingTalk) && bases.iter().any(|base| s.contains(base)) {
        return Some(0);
    }
    None
}

// 直接从内核读取窗口标题缓冲（绝不跨进程发 WM_GETTEXT），不可用时再走带超时的非阻塞回退。
unsafe fn read_window_text_nonblocking(w: HWND, buf: &mut [u16]) -> usize {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type InternalGetWindowTextFn = unsafe extern "system" fn(HWND, *mut u16, i32) -> i32;
    static INTERNAL_GET_TEXT: std::sync::OnceLock<Option<InternalGetWindowTextFn>> =
        std::sync::OnceLock::new();
    let func = *INTERNAL_GET_TEXT.get_or_init(|| {
        let module = GetModuleHandleW(w!("user32.dll"));
        if module.is_null() {
            return None;
        }
        GetProcAddress(module, b"InternalGetWindowText\0".as_ptr())
            .map(|p| std::mem::transmute::<_, InternalGetWindowTextFn>(p))
    });
    if let Some(f) = func {
        SetLastError(0);
        let len = f(w, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            return (len as usize).min(buf.len());
        }
        if GetLastError() == 0 {
            return 0;
        }
    }
    let mut copied = 0usize;
    if SendMessageTimeoutW(
        w,
        WM_GETTEXT,
        buf.len(),
        buf.as_mut_ptr() as isize,
        SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG,
        15,
        &mut copied,
    ) != 0
    {
        return copied.min(buf.len());
    }
    0
}

unsafe fn window_count(kind: Kind, w: HWND) -> Option<u32> {
    let mut buf = [0u16; 96];
    let len = read_window_text_nonblocking(w, &mut buf);
    parse_title(kind, &String::from_utf16_lossy(&buf[..len]))
}

#[test]
fn titles_and_paths() {
    for (s, n) in [
        ("微信", 0),
        ("[18] 微信", 18),
        ("WeChat (3)", 3),
        ("微信（99+）", 99),
        ("【6】Weixin", 6),
    ] {
        assert_eq!(parse_title(Kind::WeChat, s), Some(n));
        assert_eq!(parse_title(Kind::Qq, s), None);
    }
    for s in [
        "微信登录",
        "WeChat Login",
        "文件传输助手",
        "微信读书",
        "微信(1) 来信",
    ] {
        assert!(parse_title(Kind::WeChat, s).is_none());
    }
    for (s, n) in [("QQ", 0), ("[7] QQ", 7), ("QQ (99+)", 99), ("（4）QQ", 4)] {
        assert_eq!(parse_title(Kind::Qq, s), Some(n));
        assert_eq!(parse_title(Kind::WeChat, s), None);
    }
    for s in [
        "QQ 登录",
        "QQ音乐",
        "QQ (1) 设置",
        "QQ浏览器",
        "QQ (x)",
        "QQ (2++)",
        "QQ (99999999999)",
    ] {
        assert!(parse_title(Kind::Qq, s).is_none());
    }
    assert!(Kind::WeChat.matches_path(std::path::Path::new(r"C:\Program Files\Tencent\Weixin.exe")));
    assert!(!Kind::WeChat.matches_path(std::path::Path::new(r"C:\FakeWeixin.exe")));
    assert!(Kind::Qq.matches_path(std::path::Path::new(r"D:\QQ\qq.EXE")));
    assert!(!Kind::Qq.matches_path(std::path::Path::new(r"D:\QQ\QQMusic.exe")));
    for (s, n) in [
        ("润工作3.0", 0),
        ("润工作3.0 (7)", 7),
        ("润工作（99+）", 99),
        ("飞书", 0),
        ("Lark (5)", 5),
    ] {
        assert_eq!(parse_title(Kind::Feishu, s), Some(n));
        assert_eq!(parse_title(Kind::Qq, s), None);
    }
    assert_eq!(parse_title(Kind::Feishu, "润工作3.0 - 研发中心"), Some(0));
    assert_eq!(parse_title(Kind::Feishu, "Lark - 团队"), Some(0));
    assert!(parse_title(Kind::Feishu, "微信").is_none());
    assert!(Kind::Feishu.matches_path(std::path::Path::new(
        r"D:\software\Rwork3.0\app\Rwork3.0.exe"
    )));
    assert!(Kind::Feishu.matches_path(std::path::Path::new(r"C:\Lark\Lark.exe")));
    assert!(!Kind::Feishu.matches_path(std::path::Path::new(r"D:\QQ\QQ.exe")));
    for (s, n) in [("钉钉", 0), ("钉钉 (3)", 3), ("DingTalk（99+）", 99)] {
        assert_eq!(parse_title(Kind::DingTalk, s), Some(n));
    }
    assert_eq!(parse_title(Kind::DingTalk, "钉钉 - 研发中心"), Some(0));
    assert!(parse_title(Kind::DingTalk, "微信").is_none());
    assert!(Kind::DingTalk.matches_path(std::path::Path::new(
        r"D:\software\DingDing\main\current\DingTalk.exe"
    )));
    assert!(!Kind::DingTalk.matches_path(std::path::Path::new(
        r"D:\software\DingDing\DingtalkLauncher.exe"
    )));
}

// 只查询程序路径和启动时间，不请求读取进程内存的权限。
pub(crate) unsafe fn process_image_path(pid: u32) -> Option<PathBuf> {
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return None;
    }
    let mut path = [0; 1024];
    let mut len = path.len() as u32;
    let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) != 0;
    CloseHandle(process);
    ok.then(|| PathBuf::from(OsString::from_wide(&path[..len as usize])))
}

// 查询目标进程令牌是否处于提升（管理员）状态；无法打开令牌时返回 None。
unsafe fn process_is_elevated(pid: u32) -> Option<bool> {
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return None;
    }
    let mut token: HANDLE = null_mut();
    let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
    CloseHandle(process);
    if !opened || token.is_null() {
        return None;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0u32;
    let ok = GetTokenInformation(
        token,
        TokenElevation,
        (&mut elevation as *mut TOKEN_ELEVATION).cast(),
        size_of::<TOKEN_ELEVATION>() as u32,
        &mut returned,
    ) != 0;
    CloseHandle(token);
    ok.then_some(elevation.TokenIsElevated != 0)
}

pub fn is_elevated() -> bool {
    static ELEVATED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ELEVATED.get_or_init(|| unsafe { process_is_elevated(GetCurrentProcessId()).unwrap_or(false) })
}

// 根据当前进程与目标客户端令牌的权限级别，给出接入失败的明确原因。
// 返回 (文案, 是否需要“以管理员身份重启 Focus-IM”)。
fn privilege_failure(host: bool, client: Option<bool>) -> Option<(&'static str, bool)> {
    match (host, client) {
        (false, Some(true)) => Some((
            "需要管理员权限：请以管理员身份重启 Focus-IM 后重试。",
            true,
        )),
        (true, Some(false)) => Some((
            "权限不一致：请让 Focus-IM 与客户端以相同权限运行后重试。",
            false,
        )),
        _ => None,
    }
}

unsafe fn identity(kind: Kind, w: HWND, pid: u32) -> Option<(String, u64)> {
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return None;
    }
    let mut path = [0; 1024];
    let mut len = path.len() as u32;
    let mut start = FILETIME::default();
    let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) != 0
        && GetProcessTimes(
            process,
            &mut start,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
        ) != 0;
    CloseHandle(process);
    if !ok || !kind.matches_path(&PathBuf::from(OsString::from_wide(&path[..len as usize]))) {
        return None;
    }
    let ts = ((start.dwHighDateTime as u64) << 32) | start.dwLowDateTime as u64;
    // 保留旧微信配置键。QQ/飞书/钉钉的不同主窗口可以共用同一个进程和线程。
    let key = match kind {
        Kind::WeChat => format!("{pid}-{ts:016x}"),
        Kind::Qq => format!("qq-{pid}-{ts:016x}-{w:p}"),
        Kind::Feishu => format!("feishu-{pid}-{ts:016x}-{w:p}"),
        Kind::DingTalk => format!("dingtalk-{pid}-{ts:016x}-{w:p}"),
    };
    Some((key, ts))
}

// 飞书系按主程序名与窗口标题识别具体品牌；其余平台使用 Kind 默认名称。
unsafe fn display_label(kind: Kind, pid: u32, w: HWND) -> &'static str {
    if kind != Kind::Feishu {
        return kind.label();
    }
    let exe = process_image_path(pid)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if exe.starts_with("rwork") {
        return "润工作";
    }
    if exe.starts_with("lark") {
        return "Lark";
    }
    let mut buf = [0u16; 96];
    let len = read_window_text_nonblocking(w, &mut buf);
    let title = String::from_utf16_lossy(&buf[..len]);
    if title.contains("润工作") {
        return "润工作";
    }
    if title.to_lowercase().contains("lark") {
        return "Lark";
    }
    "飞书"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QqWindowMode {
    Efficiency,
    Classic,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowMatch {
    Client(Kind),
    QqClassic,
}

// 微信 4.x 的截图选区/标注浮层与“置顶截图”窗口和主窗口同进程、同类名甚至同标题，
// 只能靠窗口样式区分（Weixin 4.2 实测）：
// - 主窗口：style=0x96c70000（含 WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX），exstyle=0x100，不置顶；
// - 截图选区/标注浮层：style=0x96000000（无边框、不可缩放），exstyle=0x8（WS_EX_TOPMOST）；
// - 置顶截图：style 与主窗口相同，exstyle=0x108（额外带 WS_EX_TOPMOST）。
fn is_wechat_main_frame(style: u32, exstyle: u32) -> bool {
    style & (WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX)
        == (WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX)
        && exstyle & WS_EX_TOPMOST == 0
}

fn classify_qq_window(style: u32, width: i32, height: i32, dpi: i32) -> Option<QqWindowMode> {
    if style & WS_THICKFRAME == 0 {
        return None;
    }
    let dpi = dpi.max(96);
    if height < 350 * dpi / 96 {
        return None;
    }
    if style & WS_MAXIMIZEBOX != 0 && width >= 540 * dpi / 96 {
        return Some(QqWindowMode::Efficiency);
    }
    (width >= 260 * dpi / 96).then_some(QqWindowMode::Classic)
}

unsafe fn classify_window_raw(w: HWND, require_visible: bool) -> Option<WindowMatch> {
    let style = GetWindowLongW(w, GWL_STYLE) as u32;
    let exstyle = GetWindowLongW(w, GWL_EXSTYLE) as u32;
    if (require_visible && IsWindowVisible(w) == 0)
        || !GetWindow(w, GW_OWNER).is_null()
        || style & WS_CHILD != 0
        || exstyle & WS_EX_TOOLWINDOW != 0
    {
        return None;
    }
    let mut class = [0; 128];
    let n = GetClassNameW(w, class.as_mut_ptr(), class.len() as i32);
    let class = String::from_utf16_lossy(&class[..n as usize]);
    let mut pid = 0;
    GetWindowThreadProcessId(w, &mut pid);
    let path = process_image_path(pid);
    let wechat_qt = class.starts_with("Qt") && class.ends_with("QWindowIcon");
    let is_qt_like = wechat_qt || class == "WeChatMainWndForPC";
    let is_chrome = class == "Chrome_WidgetWin_1"
        && (style & WS_THICKFRAME != 0)
        && !FindWindowExW(w, null_mut(), w!("Chrome_RenderWidgetHostHWND"), null()).is_null();
    let (direct_kind, is_qq) = if is_qt_like {
        // 微信 4.x 与钉钉都是 Qt 窗口，用进程主程序名区分，绝不能按类名一律认作微信。
        let Some(path) = path.as_deref() else {
            return None;
        };
        if Kind::WeChat.matches_path(path) {
            // 排除微信 4.x 的截图选区浮层与置顶截图窗口，避免被自动收入成额外账号。
            if wechat_qt && !is_wechat_main_frame(style, exstyle) {
                return None;
            }
            (Some(Kind::WeChat), false)
        } else if Kind::DingTalk.matches_path(path) {
            (Some(Kind::DingTalk), false)
        } else {
            return None;
        }
    } else if is_chrome {
        // QQ 与飞书系 Electron 客户端窗口结构相同，用进程主程序名区分。
        let Some(path) = path.as_deref() else {
            return None;
        };
        if Kind::Feishu.matches_path(path) {
            if style & (WS_THICKFRAME | WS_MAXIMIZEBOX) != (WS_THICKFRAME | WS_MAXIMIZEBOX) {
                return None;
            }
            (Some(Kind::Feishu), false)
        } else if Kind::Qq.matches_path(path) {
            (None, true)
        } else {
            return None;
        }
    } else {
        return None;
    };
    let mut wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as _,
        ..Default::default()
    };
    if GetWindowPlacement(w, &mut wp) == 0 {
        return None;
    }
    let mut r = wp.rcNormalPosition;
    if IsZoomed(w) != 0 {
        GetWindowRect(w, &mut r);
    }
    let dpi = GetDpiForWindow(w).max(96) as i32;
    let (width, height) = (r.right - r.left, r.bottom - r.top);
    if let Some(kind) = direct_kind {
        return (width >= 540 * dpi / 96 && height >= 350 * dpi / 96)
            .then_some(WindowMatch::Client(kind));
    }
    if !is_qq {
        return None;
    }
    match classify_qq_window(style, width, height, dpi)? {
        QqWindowMode::Efficiency => Some(WindowMatch::Client(Kind::Qq)),
        QqWindowMode::Classic => Some(WindowMatch::QqClassic),
    }
}

unsafe fn classify_window(w: HWND) -> Option<WindowMatch> {
    classify_window_raw(w, true)
}

unsafe fn window_kind(w: HWND) -> Option<Kind> {
    match classify_window(w) {
        Some(WindowMatch::Client(kind)) => Some(kind),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QqWindowObs {
    pid: u32,
    mode: QqWindowMode,
    visible: bool,
}

fn count_qq_classic_windows(obs: &[QqWindowObs], embedded_qq_pids: &[u32]) -> usize {
    let mut visible_classic = 0usize;
    let mut excluded_hidden_pids = std::collections::HashSet::with_capacity(embedded_qq_pids.len());
    for &pid in embedded_qq_pids {
        excluded_hidden_pids.insert(pid);
    }
    for item in obs {
        if item.visible {
            match item.mode {
                QqWindowMode::Efficiency => {
                    excluded_hidden_pids.insert(item.pid);
                }
                QqWindowMode::Classic => {
                    visible_classic += 1;
                    excluded_hidden_pids.insert(item.pid);
                }
            }
        }
    }
    let mut hidden_classic_pids = std::collections::HashSet::new();
    for item in obs {
        if !item.visible
            && item.mode == QqWindowMode::Classic
            && !excluded_hidden_pids.contains(&item.pid)
        {
            hidden_classic_pids.insert(item.pid);
        }
    }
    visible_classic + hidden_classic_pids.len()
}

pub unsafe fn discover_qq_classic_count(embedded_qq_pids: &[u32]) -> usize {
    unsafe extern "system" fn visit(w: HWND, data: LPARAM) -> i32 {
        let visible = IsWindowVisible(w) != 0;
        let mode = match classify_window_raw(w, false) {
            Some(WindowMatch::QqClassic) => QqWindowMode::Classic,
            Some(WindowMatch::Client(Kind::Qq)) if visible => QqWindowMode::Efficiency,
            _ => return 1,
        };
        let mut pid = 0;
        GetWindowThreadProcessId(w, &mut pid);
        if identity(Kind::Qq, w, pid).is_some() && window_count(Kind::Qq, w).is_some() {
            let obs = &mut *(data as *mut Vec<QqWindowObs>);
            obs.push(QqWindowObs { pid, mode, visible });
        }
        1
    }
    let mut obs = Vec::new();
    EnumWindows(Some(visit), &mut obs as *mut Vec<QqWindowObs> as _);
    count_qq_classic_windows(&obs, embedded_qq_pids)
}

pub unsafe fn discover() -> Vec<Client> {
    unsafe extern "system" fn visit(w: HWND, data: LPARAM) -> i32 {
        if let Some(kind) = window_kind(w) {
            let mut pid = 0;
            GetWindowThreadProcessId(w, &mut pid);
            if let Some((key, start_time)) = identity(kind, w, pid) {
                // Chrome 类名也用于浏览器等程序，先确认可执行文件再检查标题。
                if window_count(kind, w).is_none() {
                    return 1;
                }
                let found = &mut *(data as *mut Vec<Client>);
                found.push(Client {
                    id: next_client_id(),
                    generation: next_generation(),
                    kind,
                    label: display_label(kind, pid, w),
                    hwnd: w,
                    pid,
                    start_time,
                    key,
                    account: None,
                    account_aliases: Vec::new(),
                    account_probes: 0,
                    account_attempt: 0,
                    account_failure: None,
                    account_failure_at: None,
                    number: 0,
                    note: String::new(),
                    tone: None,
                    badge_mode: desktop::BadgeMode::Account,
                    avatar_path: None,
                    account_avatar: None,
                    avatar_probe_at: None,
                    avatar_rechecks_left: 0,
                    focus: null_mut(),
                    count: 0,
                    badge: false,
                    badge_count: 0,
                    flash: false,
                    tray_flash: false,
                    pending: None,
                    failed: None,
                    needs_elevation: false,
                    embedded: None,
                });
            }
        }
        1
    }
    let mut found = Vec::new();
    EnumWindows(Some(visit), &mut found as *mut Vec<Client> as _);
    found
}

fn attach_diagnostic(stage: &str, code: u32, reason: &str) -> String {
    if code == 0 {
        format!("{stage}失败，{reason}")
    } else {
        format!("{stage}失败（系统错误 {code}），{reason}")
    }
}

fn access_denied_hint(host_elevated: bool, client_elevated: Option<bool>) -> &'static str {
    match (host_elevated, client_elevated) {
        (true, Some(true)) => "双方均已是管理员，请检查窗口占用或安全软件拦截",
        (false, Some(false)) => "双方权限一致，请检查窗口占用或安全软件拦截",
        _ => "访问被拒绝，请检查两个程序的运行权限",
    }
}

#[test]
fn attach_diagnostic_preserves_stage_and_real_errors_only() {
    assert!(privilege_failure(false, Some(true)).unwrap().1);
    assert!(!privilege_failure(true, Some(false)).unwrap().1);
    assert!(privilege_failure(true, Some(true)).is_none());
    assert!(access_denied_hint(true, Some(true)).contains("均已是管理员"));
    assert!(access_denied_hint(false, Some(false)).contains("权限一致"));
    assert!(!access_denied_hint(true, None).contains("均已是管理员"));
    assert_eq!(attach_diagnostic("嵌入窗口", 5, "访问被拒绝"), "嵌入窗口失败（系统错误 5），访问被拒绝");
    assert_eq!(attach_diagnostic("校验窗口", 0, "窗口已关闭"), "校验窗口失败，窗口已关闭");
}

unsafe fn set_style(w: HWND, index: i32, value: u32) -> bool {
    SetLastError(0);
    SetWindowLongW(w, index, value as i32) != 0 || GetLastError() == 0
}

pub unsafe fn nc_insets(w: HWND) -> RECT {
    let (mut wr, mut cr) = (RECT::default(), RECT::default());
    let mut origin = POINT::default();
    if GetWindowRect(w, &mut wr) == 0
        || GetClientRect(w, &mut cr) == 0
        || ClientToScreen(w, &mut origin) == 0
    {
        return RECT::default();
    }
    RECT {
        left: (origin.x - wr.left).clamp(0, 32),
        top: (origin.y - wr.top).clamp(0, 32),
        right: (wr.right - (origin.x + cr.right)).clamp(0, 32),
        bottom: (wr.bottom - (origin.y + cr.bottom)).clamp(0, 32),
    }
}

unsafe fn client_screen_rect(w: HWND) -> Option<RECT> {
    let mut cr = RECT::default();
    let mut origin = POINT::default();
    if GetClientRect(w, &mut cr) == 0 || ClientToScreen(w, &mut origin) == 0 {
        return None;
    }
    Some(RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + cr.right,
        bottom: origin.y + cr.bottom,
    })
}

fn restore_placement(
    mut placement: WINDOWPLACEMENT,
    reveal_if_minimized: bool,
) -> WINDOWPLACEMENT {
    if reveal_if_minimized
        && matches!(
            placement.showCmd as i32,
            SW_SHOWMINIMIZED | SW_MINIMIZE | SW_SHOWMINNOACTIVE | SW_FORCEMINIMIZE | SW_HIDE
        )
    {
        placement.showCmd = if placement.flags & WPF_RESTORETOMAXIMIZED != 0 {
            SW_SHOWMAXIMIZED as u32
        } else {
            SW_SHOWNORMAL as u32
        };
    }
    placement
}

impl Embedded {
    unsafe fn restore(&self, w: HWND, reveal_if_minimized: bool) {
        if IsWindow(w) == 0 {
            return;
        }
        if GetParent(w) != self.orig_parent {
            SetParent(w, self.orig_parent);
        }
        let policy = 0i32; // DWMNCRP_USEWINDOWSTYLE
        windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            w,
            2,
            (&policy as *const i32).cast(),
            4,
        );
        set_style(w, GWL_STYLE, self.style);
        set_style(w, GWL_EXSTYLE, self.exstyle);
        SetWindowPos(
            w,
            null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let placement = restore_placement(self.placement, reveal_if_minimized);
        // 由宿主主动隐藏（后台停靠）的窗口解除嵌入时必须重新显示。
        let want_visible = self.was_visible || reveal_if_minimized || self.hidden_parked;
        if SetWindowPlacement(w, &placement) == 0 && want_visible {
            ShowWindow(w, SW_SHOW);
        } else if want_visible && IsWindowVisible(w) == 0 && IsIconic(w) == 0 {
            ShowWindow(w, SW_SHOWNA);
        }
        if reveal_if_minimized && IsIconic(w) != 0 {
            ShowWindow(w, SW_RESTORE);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ControlAction {
    Minimize,
    Maximize,
    Close,
    Refit,
}

impl Client {
    pub fn name(&self) -> String {
        if self.note.is_empty() {
            format!("{} {}", self.label, self.number)
        } else {
            self.note.clone()
        }
    }
    pub fn unread_group_only(&self) -> bool {
        self.kind == Kind::Feishu && self.label == "润工作"
    }
    pub unsafe fn title_count(&self) -> Option<u32> {
        window_count(self.kind, self.hwnd)
    }
    pub fn unread_count(&self) -> u32 {
        if self.embedded.is_some() {
            self.count.max(self.badge_count)
        } else {
            0
        }
    }
    pub fn unread(&self) -> bool {
        self.embedded.is_some()
            && (self.unread_count() > 0 || self.flash || self.badge || self.tray_flash)
    }
    pub fn effective_unread_count(&self) -> u32 {
        let n = self.unread_count();
        if n > 0 {
            n
        } else if self.unread() {
            // 宿主最小化无法采样具体数字或仅有红点/托盘闪动时，该账号至少保底计 1。
            1
        } else {
            0
        }
    }
    pub fn notify(&mut self) {
        if self.embedded.is_some() {
            self.pending = Some(Instant::now());
        }
    }
    pub fn acknowledge(&mut self) {
        self.pending = None;
        self.flash = false;
        self.tray_flash = false;
    }
    pub fn set_count(&mut self, count: u32) -> bool {
        if self.unread_group_only() || self.count == count {
            return false;
        }
        if count > self.count {
            self.notify();
        } else if count == 0 && !self.badge && self.badge_count == 0 && !self.tray_flash {
            self.acknowledge();
        }
        self.count = count;
        true
    }
    pub fn set_badge(&mut self, value: badge::Badge) -> (bool, bool) {
        let (red, n) = match value {
            badge::Badge::None => (false, 0),
            // 已有精确数字时，单帧偶发识别为纯红点不清空数字，避免侧栏数字闪烁跳动。
            badge::Badge::Dot => (true, self.badge_count),
            badge::Badge::Count(k) => (true, k),
        };
        if self.badge == red && self.badge_count == n {
            return (false, false);
        }
        let mut notify = false;
        if n > self.badge_count || (red && !self.unread()) {
            self.notify();
            notify = true;
        } else if !red && self.count == 0 && !self.tray_flash {
            self.acknowledge();
        }
        self.badge = red;
        self.badge_count = n;
        (true, notify)
    }
    pub fn set_tray_flash(&mut self, active: bool) -> bool {
        if self.unread_group_only() || self.tray_flash == active {
            return false;
        }
        if active {
            self.notify();
        } else if self.unread_count() == 0 && !self.badge && !self.flash {
            self.acknowledge();
        }
        self.tray_flash = active;
        true
    }
    pub unsafe fn valid(&self) -> bool {
        let mut pid = 0;
        GetWindowThreadProcessId(self.hwnd, &mut pid) != 0
            && pid == self.pid
            && match &self.embedded {
                Some(e) => GetParent(self.hwnd) == e.pane,
                None => window_kind(self.hwnd) == Some(self.kind) && self.title_count().is_some(),
            }
    }
    // 已嵌入的 QQ 主窗若被 QQ 切回经典模式（丢失 attach 强制的 WS_MAXIMIZEBOX，或原地收窄到经典窄面板），
    // 需脱离嵌入并按经典模式窗口处理，避免被强行拉回嵌入尺寸或白屏。
    pub unsafe fn classic_mode_while_embedded(&self) -> bool {
        if self.kind != Kind::Qq {
            return false;
        }
        let Some(e) = &self.embedded else {
            return false;
        };
        if GetParent(self.hwnd) != e.pane {
            return false;
        }
        let style = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
        if style & WS_MAXIMIZEBOX == 0 {
            return true;
        }
        let mut r = RECT::default();
        if GetWindowRect(self.hwnd, &mut r) == 0 {
            return false;
        }
        let dpi = GetDpiForWindow(self.hwnd).max(96) as i32;
        let pad = self.frame_padding();
        let width = (r.right - r.left) - 2 * pad;
        let height = (r.bottom - r.top) - pad;
        width < 500 * dpi / 96 && height >= 350 * dpi / 96
    }
    unsafe fn attach_error(&mut self, stage: &str, code: u32, fallback: &str) -> String {
        // 系统错误在调用点立即保存，清理窗口和检查权限都会改变 GetLastError。
        let host = is_elevated();
        let client = process_is_elevated(self.pid);
        let (reason, elevate) = if let Some(pair) = privilege_failure(host, client) {
            pair
        } else {
            let hint = match code {
                ERROR_ACCESS_DENIED => access_denied_hint(host, client),
                ERROR_INVALID_WINDOW_HANDLE => "窗口已关闭或已更换，请刷新后重试",
                ERROR_TIMEOUT => "客户端未及时响应，请稍后重试",
                _ => fallback,
            };
            (hint, false)
        };
        let message = attach_diagnostic(stage, code, reason);
        self.failed = Some(message.clone());
        self.needs_elevation = elevate;
        message
    }

    pub unsafe fn attach(&mut self, host: HWND) -> Result<(), String> {
        let w = self.hwnd;
        if self.embedded.is_some() {
            return Ok(());
        }
        if IsWindow(w) == 0 {
            return Err(self.attach_error("校验窗口", 0, "窗口已关闭，请刷新后重试"));
        }
        if IsHungAppWindow(w) != 0 {
            return Err(self.attach_error("检查响应", 0, "客户端暂时无响应，请稍后重试"));
        }
        if !self.valid()
            || identity(self.kind, w, self.pid).map(|(k, _)| k).as_ref() != Some(&self.key)
        {
            return Err(self.attach_error("核对窗口身份", 0, "请刷新列表并重新选择主窗口"));
        }
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as _,
            ..Default::default()
        };
        SetLastError(0);
        if GetWindowPlacement(w, &mut placement) == 0 {
            return Err(self.attach_error("记录窗口位置", GetLastError(), "已保持独立窗口"));
        }
        // QQ NT 通常为 PMv1、钉钉为 SystemAware，而宿主是 PMv2；只在创建本进程的容器时
        // 临时切换到客户端自身的 DPI 上下文，让容器与客户端保持一致，避免跨感知级别重父化。
        let dpi = GetWindowDpiAwarenessContext(w);
        let mismatch = AreDpiAwarenessContextsEqual(dpi, GetWindowDpiAwarenessContext(host)) == 0;
        let compatible_mismatch = self.kind == Kind::DingTalk
            || (self.kind == Kind::Qq
                && AreDpiAwarenessContextsEqual(dpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) != 0);
        let previous = if mismatch && compatible_mismatch {
            SetThreadDpiAwarenessContext(dpi)
        } else {
            null_mut()
        };
        let pane_class = ensure_pane_class();
        let instance = GetModuleHandleW(null());
        SetLastError(0);
        let pane = CreateWindowExW(
            0,
            pane_class,
            null(),
            WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            host,
            null_mut(),
            instance,
            null(),
        );
        let pane_error = GetLastError();
        if !previous.is_null() {
            SetThreadDpiAwarenessContext(previous);
        }
        if pane.is_null() {
            return Err(self.attach_error("创建窗口容器", pane_error, "请稍后重试"));
        }
        if AreDpiAwarenessContextsEqual(GetWindowDpiAwarenessContext(pane), dpi) == 0 {
            DestroyWindow(pane);
            return Err(self.attach_error("匹配 DPI 模式", 0, "请检查应用兼容性设置"));
        }
        // 容器不接受文字输入。此时尚未接入外部窗口，不向子窗口递归。
        ImmAssociateContextEx(pane, null_mut(), 0);
        SetWindowLongPtrW(
            pane,
            GWLP_USERDATA,
            match self.kind {
                Kind::WeChat => PANE_KIND_WECHAT,
                Kind::Qq => PANE_KIND_QQ,
                Kind::Feishu => PANE_KIND_FEISHU,
                Kind::DingTalk => PANE_KIND_DINGTALK,
            },
        );
        let orig_parent = GetParent(w);
        let was_visible = IsWindowVisible(w) != 0;
        let style = GetWindowLongW(w, GWL_STYLE) as u32 & !(WS_MINIMIZE | WS_MAXIMIZE);
        let exstyle = GetWindowLongW(w, GWL_EXSTYLE) as u32;
        let mut saved = Embedded {
            pane,
            surface: null_mut(),
            overlay: null_mut(),
            edge_overlay: null_mut(),
            parked: false,
            hidden_by_close: false,
            hidden_parked: false,
            last_badge_sample: None,
            gpu_child_missing_since: None,
            attached_at: 0,
            orig_parent,
            was_visible,
            placement,
            style,
            exstyle,
            last_screen_pos: Cell::new(None),
            post_attach_sync: Cell::new(if self.kind == Kind::Qq {
                PostAttachSync::Pending
            } else {
                PostAttachSync::None
            }),
        };
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as _,
            ..Default::default()
        };
        if !self.kind.chromium()
            && GetGUIThreadInfo(GetWindowThreadProcessId(w, null_mut()), &mut gui) != 0
            && IsChild(w, gui.hwndFocus) != 0
        {
            self.focus = gui.hwndFocus;
        }
        if IsIconic(w) != 0 || IsZoomed(w) != 0 {
            ShowWindow(w, SW_RESTORE);
        }
        // Chromium (QQ NT) 仅对顶层窗口处理 WM_ACTIVATE；接入加上 WS_CHILD 后再发会被忽略。
        // 趁 QQ 仍是顶层窗口且宿主（或其弹窗）持有前台时，借助临时 AttachThreadInput + SetActiveWindow
        // 同步完成一次真实顶层激活（此时 GetActiveWindow() == w），使 InputMethodWinTSF::OnFocus 恢复。
        let prev_fg = if self.kind.chromium()
            && IsWindowVisible(host) != 0
            && IsIconic(host) == 0
            && IsWindowVisible(w) != 0
        {
            let tid = GetWindowThreadProcessId(w, null_mut());
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as _,
                ..Default::default()
            };
            let already_active = GetGUIThreadInfo(tid, &mut info) != 0 && info.hwndActive == w;
            let fg = GetForegroundWindow();
            let active = GetActiveWindow();
            let host_owns_fg = fg.is_null()
                || fg == host
                || GetWindow(fg, GW_OWNER) == host
                || active == host;
            if !already_active && host_owns_fg && fg != w {
                let cur_tid = GetCurrentThreadId();
                let attached = tid != 0 && tid != cur_tid && AttachThreadInput(cur_tid, tid, 1) != 0;
                if attached || tid == cur_tid {
                    SetActiveWindow(w);
                    if GetFocus() != w {
                        SetFocus(w);
                    }
                    if attached {
                        AttachThreadInput(cur_tid, tid, 0);
                    }
                    Some(if !fg.is_null() { fg } else { active })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        // 保留 WS_MAXIMIZEBOX（无 WS_CAPTION/WS_THICKFRAME 不会绘任何标题栏或边框），
        // 使微信 Qt 与 QQ Chromium 原生支持双击顶部标题栏触发最大化/还原联动。
        let child = (style
            & !(WS_POPUP
                | WS_CAPTION
                | WS_THICKFRAME
                | WS_SYSMENU
                | WS_MINIMIZEBOX
                | WS_BORDER
                | WS_DLGFRAME))
            | WS_CHILD
            | WS_VISIBLE
            | WS_MAXIMIZEBOX;
        let failure;
        if set_style(w, GWL_STYLE, child)
            && set_style(
                w,
                GWL_EXSTYLE,
                exstyle
                    & !(WS_EX_APPWINDOW
                        | WS_EX_WINDOWEDGE
                        | WS_EX_CLIENTEDGE
                        | WS_EX_DLGMODALFRAME
                        | WS_EX_STATICEDGE),
            )
        {
            SetLastError(0);
            let parent = SetParent(w, pane);
            let code = if parent.is_null() { GetLastError() } else { 0 };
            if GetParent(w) == pane {
                let policy = 1i32; // DWMNCRP_DISABLED
                windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                    w,
                    2,
                    (&policy as *const i32).cast(),
                    4,
                );
                SetWindowPos(
                    w,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                saved.attached_at = GetTickCount64();
                saved.edge_overlay = create_edge_overlay(pane);
                if uses_close_overlay(self.kind) {
                    saved.overlay = create_close_overlay(pane, host);
                }
                self.generation = next_generation();
                self.failed = None;
                self.needs_elevation = false;
                self.embedded = Some(saved);
                if let Some(fg) = prev_fg {
                    if !fg.is_null() && IsWindow(fg) != 0 {
                        SetForegroundWindow(fg);
                        if fg == host || GetWindow(fg, GW_OWNER) == host {
                            SetActiveWindow(fg);
                        }
                    }
                }
                return Ok(());
            }
            failure = ("嵌入窗口", code);
        } else {
            failure = ("修改窗口样式", GetLastError());
        }
        if let Some(fg) = prev_fg {
            if !fg.is_null() && IsWindow(fg) != 0 {
                SetForegroundWindow(fg);
                if fg == host || GetWindow(fg, GW_OWNER) == host {
                    SetActiveWindow(fg);
                }
            }
        }
        saved.restore(w, false);
        DestroyWindow(pane);
        Err(self.attach_error(failure.0, failure.1, "请确认窗口已从其他管理器弹出"))
    }
    pub unsafe fn hide_qq_tab(&self, taskbar: &mut notify::TaskbarBadge, force: bool) {
        if !self.kind.chromium() || self.embedded.is_none() || !self.valid() {
            return;
        }
        let ex = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
        let docked = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW;
        if ex != docked && IsHungAppWindow(self.hwnd) == 0 {
            set_style(self.hwnd, GWL_EXSTYLE, docked);
        }
        if force || ex != docked {
            taskbar.set_tab(self.hwnd, false);
        }
    }
    pub unsafe fn detach(
        &mut self,
        taskbar: &mut notify::TaskbarBadge,
        reveal_if_minimized: bool,
    ) -> bool {
        self.detach_inner(taskbar, reveal_if_minimized, false)
    }
    pub unsafe fn detach_keep_hidden(&mut self, taskbar: &mut notify::TaskbarBadge) -> bool {
        self.detach_inner(taskbar, false, true)
    }
    unsafe fn detach_inner(
        &mut self,
        taskbar: &mut notify::TaskbarBadge,
        reveal_if_minimized: bool,
        keep_hidden: bool,
    ) -> bool {
        let Some(e) = &self.embedded else { return true };
        let pause = badge::pause_guard_for(self.hwnd as usize, badge::PAUSE_WAIT_TIMEOUT);
        if !pause.is_drained() {
            return false;
        }
        if self.valid() {
            let hung = IsHungAppWindow(self.hwnd) != 0;
            if !hung {
                PostMessageW(self.hwnd, WM_CANCELMODE, 0, 0);
            }
            ShowWindow(e.pane, SW_HIDE);
            let target_parent = if !e.orig_parent.is_null() && IsWindow(e.orig_parent) != 0 {
                e.orig_parent
            } else {
                null_mut()
            };
            SetParent(self.hwnd, target_parent);
            // 有外部窗口仍在容器内时，绝不能销毁容器或离屏 surface（避免误杀 owned 弹窗）。
            if GetParent(self.hwnd) == e.pane {
                if !e.parked {
                    ShowWindow(e.pane, SW_SHOWNA);
                }
                return false;
            }
            // 目标窗口无响应时跳过同步还原与重绘，避免拖死全局弹出/退出。
            if !hung {
                if keep_hidden {
                    let policy = 0i32; // DWMNCRP_USEWINDOWSTYLE
                    windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                        self.hwnd,
                        2,
                        (&policy as *const i32).cast(),
                        4,
                    );
                    let cur_visible =
                        GetWindowLongW(self.hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
                    let style = if cur_visible {
                        e.style | WS_VISIBLE
                    } else {
                        e.style & !WS_VISIBLE
                    };
                    set_style(self.hwnd, GWL_EXSTYLE, e.exstyle);
                    set_style(self.hwnd, GWL_STYLE, style);
                    SetWindowPos(
                        self.hwnd,
                        null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                } else {
                    e.restore(self.hwnd, reveal_if_minimized);
                    if IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0 {
                        if let Some(cr) = client_screen_rect(self.hwnd) {
                            PostMessageW(
                                self.hwnd,
                                WM_MOVE,
                                0,
                                pack_screen_point(cr.left, cr.top),
                            );
                        }
                        let mut cr = RECT::default();
                        if GetClientRect(self.hwnd, &mut cr) != 0 && cr.right > 0 && cr.bottom > 0 {
                            let size_type = if IsZoomed(self.hwnd) != 0 {
                                SIZE_MAXIMIZED
                            } else {
                                SIZE_RESTORED
                            };
                            PostMessageW(
                                self.hwnd,
                                WM_SIZE,
                                size_type as usize,
                                pack_size(cr.right, cr.bottom),
                            );
                        }
                        RedrawWindow(
                            self.hwnd,
                            null(),
                            null_mut(),
                            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
                        );
                    }
                    if self.kind.chromium() && IsWindowVisible(self.hwnd) != 0 {
                        taskbar.set_tab(self.hwnd, true);
                    }
                }
            }
        }
        if !e.overlay.is_null() && IsWindow(e.overlay) != 0 {
            DestroyWindow(e.overlay);
        }
        DestroyWindow(e.pane);
        if !e.surface.is_null() && IsWindow(e.surface) != 0 {
            DestroyWindow(e.surface);
        }
        self.generation = next_generation();
        self.failed = None;
        self.embedded = None;
        self.count = 0;
        self.badge_count = 0;
        self.badge = false;
        self.acknowledge();
        true
    }
    // 将已切为经典模式的 QQ 窗口以独立顶层经典窗口形式弹出（不恢复旧的效率模式样式/几何），
    // 随后由 discover_qq_classic_count 识别并引导切回效率模式。
    pub unsafe fn detach_classic(&mut self, taskbar: &mut notify::TaskbarBadge) -> bool {
        let Some(e) = &self.embedded else { return true };
        let pause = badge::pause_guard_for(self.hwnd as usize, badge::PAUSE_WAIT_TIMEOUT);
        if !pause.is_drained() {
            return false;
        }
        let mut wr = RECT::default();
        GetWindowRect(self.hwnd, &mut wr);
        // 停靠在离屏 surface 时当前屏幕坐标为负，改按接入前的原始顶层位置弹出。
        let (out_x, out_y) = if e.parked {
            (e.placement.rcNormalPosition.left, e.placement.rcNormalPosition.top)
        } else {
            (wr.left, wr.top)
        };
        ShowWindow(e.pane, SW_HIDE);
        let policy = 0i32; // DWMNCRP_USEWINDOWSTYLE
        windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            self.hwnd,
            2,
            (&policy as *const i32).cast(),
            4,
        );
        let classic_style = (e.style & !(WS_MAXIMIZEBOX | WS_CHILD | WS_MINIMIZE | WS_MAXIMIZE))
            | WS_VISIBLE;
        // 先恢复顶层经典样式再解绑父容器，避免 WS_CHILD 窗口被 SetParent 到桌面后随容器销毁。
        set_style(self.hwnd, GWL_EXSTYLE, e.exstyle);
        set_style(self.hwnd, GWL_STYLE, classic_style);
        let target_parent = if !e.orig_parent.is_null() && IsWindow(e.orig_parent) != 0 {
            e.orig_parent
        } else {
            null_mut()
        };
        SetParent(self.hwnd, target_parent);
        if IsChild(e.pane, self.hwnd) != 0 || GetParent(self.hwnd) == e.pane {
            ShowWindow(e.pane, SW_SHOWNA);
            return false;
        }
        SetWindowPos(
            self.hwnd,
            null_mut(),
            out_x,
            out_y,
            wr.right - wr.left,
            wr.bottom - wr.top,
            SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if self.kind == Kind::Qq && IsWindowVisible(self.hwnd) != 0 {
            taskbar.set_tab(self.hwnd, true);
        }
        if !e.overlay.is_null() && IsWindow(e.overlay) != 0 {
            DestroyWindow(e.overlay);
        }
        DestroyWindow(e.pane);
        if !e.surface.is_null() && IsWindow(e.surface) != 0 {
            DestroyWindow(e.surface);
        }
        self.generation = next_generation();
        self.failed = None;
        self.embedded = None;
        self.count = 0;
        self.badge_count = 0;
        self.badge = false;
        self.acknowledge();
        true
    }
    pub fn parked(&self) -> bool {
        self.embedded.as_ref().is_some_and(|e| e.parked)
    }
    pub fn hidden_by_close(&self) -> bool {
        self.embedded.as_ref().is_some_and(|e| e.hidden_by_close)
    }
    // 宿主隐藏或最小化时主动收起顶层关闭热区与悬停按钮，避免它留在屏幕最上层遮挡其它窗口。
    pub unsafe fn clear_close_hover(&self) {
        if let Some(e) = &self.embedded {
            if !e.overlay.is_null() && IsWindow(e.overlay) != 0 {
                reset_close_overlay_hover(e.overlay);
                if IsWindowVisible(e.overlay) != 0 {
                    ShowWindow(e.overlay, SW_HIDE);
                }
            }
        }
    }
    // 宿主顶层移动时顶层关闭热区不会随子窗移动，由宿主调用它把热区与悬停按钮同步到新的屏幕位置。
    pub unsafe fn refresh_close_hover(&self) {
        if let Some(e) = &self.embedded {
            if !e.overlay.is_null()
                && IsWindow(e.overlay) != 0
                && IsWindowVisible(e.overlay) != 0
                && IsWindowVisible(e.pane) != 0
                && !e.parked
            {
                if let Some((x, y, w, h)) = close_overlay_screen_rect(self.kind, e.pane) {
                    SetWindowPos(
                        e.overlay,
                        null_mut(),
                        x,
                        y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                    );
                }
                let state = close_overlay_state(e.overlay);
                if state > 0 {
                    show_close_hover_popup(e.overlay, state >= 2);
                }
            }
        }
    }
    pub fn set_hidden_by_close(&mut self, hidden: bool) {
        if let Some(e) = &mut self.embedded {
            e.hidden_by_close = hidden;
            if hidden {
                e.last_screen_pos.set(None);
            }
        }
    }
    // 硬件渲染子窗或最小化的子窗可能不响应 WM_PRINT。给它们独立的合成表面，
    // 只移动本进程的容器，客户端的直接父窗口不变。返回是否需要重新布局。
    pub unsafe fn sync_surface(
        &mut self,
        host: HWND,
        live: bool,
        selected: bool,
        area: RECT,
    ) -> SurfaceSync {
        if !(live && selected) {
            // 非活动或宿主不可见时，先收起该账号的顶层关闭热区，避免停靠/隐藏过程中残留。
            self.sync_close_overlay(false);
        }
        let Some(e) = &mut self.embedded else {
            return SurfaceSync::Unchanged;
        };
        // 新接入的 QQ 先在当前账号后方按实际尺寸显示一次，初始化 D3D 子窗。
        // 等下一次采样再移入独立表面，不激活 QQ，也不改变选中的账号。
        if self.kind.chromium()
            && live
            && !selected
            && !e.parked
            && GetWindowLongW(e.pane, GWL_STYLE) as u32 & WS_VISIBLE == 0
        {
            return SurfaceSync::Unchanged;
        }
        let has_child = |class| !FindWindowExW(self.hwnd, null_mut(), class, null()).is_null();
        let park = if live && selected {
            e.gpu_child_missing_since = None;
            false
        } else {
            match self.kind {
                Kind::Qq => {
                    if has_child(w!("Intermediate D3D Window")) {
                        e.gpu_child_missing_since = None;
                        true
                    } else if e.parked {
                        if !should_unpark_on_missing_gpu_child(
                            &mut e.gpu_child_missing_since,
                            Instant::now(),
                        ) {
                            return SurfaceSync::Unchanged;
                        }
                        false
                    } else {
                        false
                    }
                }
                // 润工作不保证存在 Intermediate D3D Window 子窗，按宿主可见性和选中状态停靠。
                Kind::Feishu => should_park_feishu(live, selected),
                Kind::WeChat => {
                    has_child(w!("MMUIRenderSubWindowHW"))
                        || (!live && has_child(w!("MMUIRenderSubWindow")))
                }
                // 钉钉由 Qt 直接绘制在主窗口客户区，没有独立渲染子窗；非当前页时离屏停靠。
                Kind::DingTalk => true,
            }
        };
        if !park {
            if !e.parked {
                return SurfaceSync::Unchanged;
            }
            let pause = badge::pause_guard_for(self.hwnd as usize, badge::PAUSE_WAIT_TIMEOUT);
            if !pause.is_drained() {
                return SurfaceSync::Deferred;
            }
            // 屏幕外容器的原点是 (0,0)，先隐藏再换父窗口，避免短暂盖住侧栏。
            ShowWindow(e.pane, SW_HIDE);
            SetParent(e.pane, host);
            if GetParent(e.pane) != host {
                ShowWindow(e.pane, SW_SHOWNA);
                return SurfaceSync::Unchanged;
            }
            // 持久化复用 per-client e.surface，仅隐藏而不销毁，仅在 detach 时销毁。
            if !e.surface.is_null() && IsWindow(e.surface) != 0 {
                ShowWindow(e.surface, SW_HIDE);
            }
            if e.hidden_parked {
                // 从后台恢复：先重新显示客户端窗口（不激活），随后由宿主完成聚焦。
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                e.hidden_parked = false;
            }
            e.parked = false;
            e.gpu_child_missing_since = None;
            e.last_screen_pos.set(None);
            self.sync_close_overlay(false);
            return SurfaceSync::Restored;
        }
        let mut r = RECT::default();
        if GetClientRect(self.hwnd, &mut r) == 0 || r.right < 100 || r.bottom < 100 {
            return SurfaceSync::Unchanged;
        }
        let (width, height) = if self.kind.chromium() {
            // 直接最小化时宿主客户区为零，保留已排好的大小。隐藏自启则取正常布局。
            let mut pane = RECT::default();
            GetClientRect(e.pane, &mut pane);
            if pane.right >= 100 && pane.bottom >= 100 {
                (pane.right, pane.bottom)
            } else if area.right - area.left >= 100 && area.bottom - area.top >= 100 {
                (area.right - area.left, area.bottom - area.top)
            } else {
                (r.right, r.bottom)
            }
        } else {
            (r.right, r.bottom)
        };
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN) - width - 64;
        let dpi = GetWindowDpiAwarenessContext(e.pane);
        let valid_reuse = !e.surface.is_null()
            && IsWindow(e.surface) != 0
            && AreDpiAwarenessContextsEqual(GetWindowDpiAwarenessContext(e.surface), dpi) != 0;
        if valid_reuse && e.parked {
            // 显示器增减或位置变化后保持在虚拟桌面之外。
            let mut pos = RECT::default();
            if GetWindowRect(e.surface, &mut pos) != 0 && pos.left != x {
                SetWindowPos(e.surface, HWND_BOTTOM, x, 0, width, height, SWP_NOACTIVATE);
            }
            self.sync_close_overlay(false);
            return SurfaceSync::Unchanged;
        }
        let pause = badge::pause_guard_for(self.hwnd as usize, badge::PAUSE_WAIT_TIMEOUT);
        if !pause.is_drained() {
            return SurfaceSync::Deferred;
        }
        if !e.surface.is_null() && !valid_reuse {
            if IsWindow(e.surface) != 0 {
                DestroyWindow(e.surface);
            }
            e.surface = null_mut();
        }
        let created_new = e.surface.is_null();
        let surface = if created_new {
            // 后台宿主也必须与 QQ 的 PMv1 容器同模式，否则 SetParent 会失败。
            let previous = SetThreadDpiAwarenessContext(dpi);
            if previous.is_null() {
                return SurfaceSync::Unchanged;
            }
            let created = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                null(),
                WS_POPUP | WS_CLIPCHILDREN,
                x,
                0,
                width,
                height,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            SetThreadDpiAwarenessContext(previous);
            if created.is_null() {
                return SurfaceSync::Unchanged;
            }
            if AreDpiAwarenessContextsEqual(GetWindowDpiAwarenessContext(created), dpi) == 0 {
                DestroyWindow(created);
                return SurfaceSync::Unchanged;
            }
            created
        } else {
            e.surface
        };
        SetParent(e.pane, surface);
        if GetParent(e.pane) != surface {
            if created_new {
                DestroyWindow(surface);
            }
            return SurfaceSync::Unchanged;
        }
        e.surface = surface;
        e.parked = true;
        e.gpu_child_missing_since = None;
        e.last_screen_pos.set(None);
        SetWindowPos(
            e.pane,
            null_mut(),
            0,
            0,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        SetWindowPos(
            surface,
            HWND_BOTTOM,
            x,
            0,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if self.kind == Kind::Feishu {
            // 飞书系在后台必须真正隐藏：停在屏幕外但“可见”时，客户端会认为界面仍开着，
            // 把当前会话的新消息直接标成已读。未读数改由 MSAA 读取，窗口隐藏后同样有效。
            ShowWindow(self.hwnd, SW_HIDE);
            e.hidden_parked = true;
        }
        // 离屏停靠后原位置的顶层关闭热区必须收起，避免宿主隐藏/最小化时残留可点击热区。
        self.sync_close_overlay(false);
        if self.kind.chromium() {
            self.fit_child();
            RedrawWindow(
                self.hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ALLCHILDREN,
            );
        }
        SurfaceSync::Unchanged
    }
    // QQ NT 的左、右、下三边各有 4 DIP 的客户区内边框，不在 Win32 非客户区中。
    unsafe fn frame_padding(&self) -> i32 {
        if self.kind == Kind::Qq {
            ui::scale(4, GetDpiForWindow(self.hwnd).max(96) as i32)
        } else {
            0
        }
    }
    unsafe fn content_rect(&self) -> Option<RECT> {
        let mut r = client_screen_rect(self.hwnd)?;
        let pad = self.frame_padding();
        r.left += pad;
        r.right -= pad;
        r.bottom -= pad;
        Some(r)
    }
    // 跨进程 SetParent 后宿主移动、侧栏伸缩或离屏迁回均不会向 WS_CHILD 补发 WM_MOVE，
    // 导致微信(Qt)与 QQ(Electron/Chromium)内部缓存的屏幕坐标失步；按需异步补发真实客户区屏幕坐标。
    pub unsafe fn sync_screen_pos(&self) {
        let Some(e) = &self.embedded else { return };
        if self.parked() || !self.valid() || IsHungAppWindow(self.hwnd) != 0 {
            return;
        }
        let root = GetAncestor(self.hwnd, GA_ROOT);
        if root.is_null() || IsIconic(root) != 0 || IsWindowVisible(root) == 0 {
            return;
        }
        let Some(cr) = client_screen_rect(self.hwnd) else {
            return;
        };
        let pos = (cr.left, cr.top);
        if e.last_screen_pos.get() == Some(pos) {
            return;
        }
        e.last_screen_pos.set(Some(pos));
        PostMessageW(self.hwnd, WM_MOVE, 0, pack_screen_point(pos.0, pos.1));
    }
    // 异步缩放晚于 FIT_TIMER 重试预算时，sample() 兜底补发一次真实客户区屏幕坐标 WM_MOVE。
    pub unsafe fn sync_pending_screen_pos(&self) {
        let Some(e) = &self.embedded else { return };
        if self.parked()
            || e.last_screen_pos.get().is_some()
            || !self.valid()
            || IsHungAppWindow(self.hwnd) != 0
        {
            return;
        }
        let mut pane_r = RECT::default();
        if GetWindowRect(e.pane, &mut pane_r) != 0
            && pane_r.right - pane_r.left > 1
            && pane_r.bottom - pane_r.top > 1
            && self
                .content_rect()
                .is_some_and(|cr| EqualRect(&cr, &pane_r) != 0)
        {
            self.sync_screen_pos();
        }
    }
    // 返回 true 表示已对齐并完成同步（或无需重试）；false 表示刚投递异步缩放，需 FIT_TIMER 继续确认。
    pub unsafe fn fit_child(&self) -> bool {
        let Some(e) = &self.embedded else {
            return true;
        };
        let mut pane_r = RECT::default();
        // 新容器在首次布局前为 1×1 占位尺寸，禁止按占位尺寸缩放客户端。
        if e.hidden_by_close
            || (self.parked() && !self.kind.chromium())
            || !self.valid()
            || GetWindowRect(e.pane, &mut pane_r) == 0
            || pane_r.right - pane_r.left <= 1
            || pane_r.bottom - pane_r.top <= 1
            || IsHungAppWindow(self.hwnd) != 0
        {
            return true;
        }
        // 已嵌入 QQ 若已切为经典模式，停止强行拉回嵌入尺寸，交由主循环脱离并引导用户切回效率模式。
        if self.kind == Kind::Qq && self.classic_mode_while_embedded() {
            return true;
        }
        // Esc 等路径可能清除 WS_VISIBLE，只在迁回可见宿主后恢复，避免 Chromium 白屏。
        if self.kind.keep_on_hide()
            && !self.parked()
            && IsWindowVisible(e.pane) != 0
            && GetWindowLongW(self.hwnd, GWL_STYLE) as u32 & WS_VISIBLE == 0
        {
            ShowWindowAsync(self.hwnd, SW_SHOW);
            RedrawWindow(
                self.hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
        if !e.hidden_parked && (IsIconic(self.hwnd) != 0 || IsZoomed(self.hwnd) != 0) {
            ShowWindowAsync(self.hwnd, SW_RESTORE);
        }
        let (width, height) = (pane_r.right - pane_r.left, pane_r.bottom - pane_r.top);
        let ins = nc_insets(self.hwnd);
        let pad = self.frame_padding();
        let (target_w, target_h) = (
            width + ins.left + ins.right + 2 * pad,
            height + ins.top + ins.bottom + pad,
        );
        let mut cur = RECT::default();
        let (cur_w, cur_h) = if GetWindowRect(self.hwnd, &mut cur) != 0 {
            (cur.right - cur.left, cur.bottom - cur.top)
        } else {
            (0, 0)
        };
        let (next_sync, step) = step_post_attach_sync(
            e.post_attach_sync.get(),
            cur_w,
            cur_h,
            target_w,
            target_h,
            Instant::now(),
        );
        e.post_attach_sync.set(next_sync);
        match step {
            PostAttachStep::StartNudge { nudge_w, target_h } => {
                e.last_screen_pos.set(None);
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    -ins.left - pad,
                    -ins.top,
                    nudge_w,
                    target_h,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS,
                );
                return false;
            }
            PostAttachStep::WaitNudge => return false,
            PostAttachStep::RestoreTarget { target_w, target_h } => {
                e.last_screen_pos.set(None);
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    -ins.left - pad,
                    -ins.top,
                    target_w,
                    target_h,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS,
                );
                RedrawWindow(
                    self.hwnd,
                    null(),
                    null_mut(),
                    RDW_INVALIDATE | RDW_ALLCHILDREN,
                );
                return false;
            }
            PostAttachStep::Normal => {}
        }
        if self
            .content_rect()
            .is_some_and(|cr| EqualRect(&cr, &pane_r) != 0)
        {
            self.sync_screen_pos();
            return true;
        }
        e.last_screen_pos.set(None);
        // 永远使用纯异步 SWP_ASYNCWINDOWPOS 且不传 SWP_FRAMECHANGED，彻底杜绝跨进程 SetParent 缩放死锁。
        // 异步调用后不立即读取过期坐标，交由有限次 FIT_TIMER / sample() 兜底 / EqualRect 成立路径补发真实 WM_MOVE。
        SetWindowPos(
            self.hwnd,
            null_mut(),
            -ins.left - pad,
            -ins.top,
            target_w,
            target_h,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS,
        );
        false
    }
    // 判断已嵌入子窗口是否相对父容器发生了纯平移（宽高不变），用于识别拖动客户端标题栏。
    pub unsafe fn move_offset(&self) -> Option<(i32, i32)> {
        let e = self.embedded.as_ref()?;
        if self.parked() || !self.valid() || IsHungAppWindow(self.hwnd) != 0 {
            return None;
        }
        let mut pane_r = RECT::default();
        if GetWindowRect(e.pane, &mut pane_r) == 0 {
            return None;
        }
        let cr = self.content_rect()?;
        let dw = (cr.right - cr.left) - (pane_r.right - pane_r.left);
        let dh = (cr.bottom - cr.top) - (pane_r.bottom - pane_r.top);
        let dx = cr.left - pane_r.left;
        let dy = cr.top - pane_r.top;
        if dw.abs() <= 2 && dh.abs() <= 2 && (dx != 0 || dy != 0) {
            Some((dx, dy))
        } else {
            None
        }
    }
    // 中止跨进程子窗口的内部拖动循环并将其异步归位回容器原点。
    pub unsafe fn cancel_drag_and_fit(&self) {
        if self.embedded.is_some() && self.valid() && IsHungAppWindow(self.hwnd) == 0 {
            PostMessageW(self.hwnd, WM_CANCELMODE, 0, 0);
            self.fit_child();
        }
    }
    pub unsafe fn inspect_control(&self, resizing: bool) -> Option<ControlAction> {
        let e = self.embedded.as_ref()?;
        // 主动隐藏的窗口不应被当成用户点击关闭，也不应在后台触发 SW_RESTORE。
        if e.hidden_parked || resizing || !self.valid() || IsHungAppWindow(self.hwnd) != 0 {
            return None;
        }
        if IsIconic(self.hwnd) != 0 {
            return Some(ControlAction::Minimize);
        }
        if IsZoomed(self.hwnd) != 0 {
            return Some(ControlAction::Maximize);
        }
        if GetWindowLongW(self.hwnd, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
            return Some(ControlAction::Close);
        }
        // 用户按住鼠标左键拖动微信边缘时不抢尺寸，松手后再自动贴合容器。
        if primary_mouse_down() {
            return None;
        }
        // 同尺寸接入 1px 扰动期间跳过 Refit，由 FIT_TIMER 正常驱动恢复目标尺寸。
        if matches!(e.post_attach_sync.get(), PostAttachSync::Nudging { .. }) {
            return None;
        }
        let mut pane_r = RECT::default();
        if GetWindowRect(e.pane, &mut pane_r) != 0
            && (pane_r.right - pane_r.left) > 1
            && (pane_r.bottom - pane_r.top) > 1
            && self
                .content_rect()
                .is_some_and(|cr| EqualRect(&cr, &pane_r) == 0)
        {
            return Some(ControlAction::Refit);
        }
        None
    }
    pub unsafe fn place(
        &self,
        area: RECT,
        active: bool,
        visible: bool,
        resizing: bool,
        reorder: bool,
    ) {
        let Some(e) = &self.embedded else { return };
        if e.hidden_by_close || self.parked() || !self.valid() {
            self.sync_close_overlay(false);
            self.sync_edge_overlay(false, false);
            return;
        }
        if resizing && !active {
            self.sync_close_overlay(false);
            self.sync_edge_overlay(false, false);
            return;
        }
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        if !visible {
            if badge::pause_guard_for(self.hwnd as usize, Duration::ZERO).is_drained() {
                ShowWindow(e.pane, SW_HIDE);
            } else {
                // 子窗正卡在 PrintWindow 内时，同步 ShowWindow(SW_HIDE) 会经隐式输入队列等待该子窗。
                SetWindowPos(
                    e.pane,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            self.sync_close_overlay(false);
            self.sync_edge_overlay(false, false);
            return;
        }
        // 缩放期间不改 Z-order；子窗贴合始终使用 SWP_ASYNCWINDOWPOS 异步投递，拖拽中跟手且不阻塞宿主。
        let z_flags = if reorder && !resizing {
            SWP_NOACTIVATE | SWP_NOCOPYBITS
        } else {
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS
        };
        let show_flag = if GetWindowLongW(e.pane, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
            SWP_SHOWWINDOW
        } else {
            0
        };
        SetWindowPos(
            e.pane,
            if active { HWND_TOP } else { HWND_BOTTOM },
            area.left,
            area.top,
            width,
            height,
            z_flags | show_flag,
        );
        self.sync_edge_overlay(active, visible);
        self.fit_child();
        // 只有当前活动账号显示关闭热区，避免非活动账号的顶层热区盖住活动面板右上角。
        self.sync_close_overlay(active);
    }
    // 嵌入区边缘缩放覆盖层：覆盖宿主上/右/下外边缘 6 DIP 环（含右上/右下角 12 DIP 识别），
    // 位于微信关闭覆盖窗之下、客户端之上，仅当前活动客户端可见且宿主非最大化时显示。
    unsafe fn sync_edge_overlay(&self, active: bool, visible: bool) {
        let Some(e) = &self.embedded else { return };
        if e.edge_overlay.is_null() || IsWindow(e.edge_overlay) == 0 {
            return;
        }
        let host = GetAncestor(e.pane, GA_ROOT);
        let show = active
            && visible
            && !e.parked
            && !e.hidden_by_close
            && self.valid()
            && IsWindowVisible(e.pane) != 0
            && !host.is_null()
            && IsWindowVisible(host) != 0
            && IsIconic(host) == 0
            && IsZoomed(host) == 0;
        if !show {
            if IsWindowVisible(e.edge_overlay) != 0 {
                SetWindowPos(
                    e.edge_overlay,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            return;
        }
        let mut cr = RECT::default();
        if GetClientRect(e.pane, &mut cr) == 0 || cr.right <= 0 || cr.bottom <= 0 {
            if IsWindowVisible(e.edge_overlay) != 0 {
                ShowWindow(e.edge_overlay, SW_HIDE);
            }
            return;
        }
        let dpi = GetDpiForWindow(e.pane).max(96) as i32;
        let border = ui::scale(EDGE_BORDER_DIP, dpi).max(EDGE_BORDER_DIP);
        if cr.right <= border * 2 || cr.bottom <= border * 2 {
            if IsWindowVisible(e.edge_overlay) != 0 {
                ShowWindow(e.edge_overlay, SW_HIDE);
            }
            return;
        }
        let outer = CreateRectRgn(0, 0, cr.right, cr.bottom);
        if outer.is_null() {
            if IsWindowVisible(e.edge_overlay) != 0 {
                ShowWindow(e.edge_overlay, SW_HIDE);
            }
            return;
        }
        let inner = CreateRectRgn(0, border, cr.right - border, cr.bottom - border);
        if inner.is_null() || CombineRgn(outer, outer, inner, RGN_DIFF) == 0 {
            if !inner.is_null() {
                DeleteObject(inner);
            }
            DeleteObject(outer);
            if IsWindowVisible(e.edge_overlay) != 0 {
                ShowWindow(e.edge_overlay, SW_HIDE);
            }
            return;
        }
        DeleteObject(inner);
        if SetWindowRgn(e.edge_overlay, outer, 0) == 0 {
            DeleteObject(outer);
            if IsWindowVisible(e.edge_overlay) != 0 {
                ShowWindow(e.edge_overlay, SW_HIDE);
            }
            return;
        }
        // 客户端可能原生把自身提升到兄弟顶层；每次布局恢复边缘层在客户窗之上。
        // 关闭热区是宿主拥有的顶层弹窗，不参与这里的兄弟子窗 Z 序。
        SetWindowPos(
            e.edge_overlay,
            HWND_TOP,
            0,
            0,
            cr.right,
            cr.bottom,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    // 微信 / 飞书系关闭热区：宿主拥有的顶层无激活弹窗，贴在 pane 客户区右上角 × 区域之上，
    // 只在宿主可见、当前窗口未停靠时显示；不参与客户端兄弟子窗的 Z 序竞争。
    unsafe fn sync_close_overlay(&self, visible: bool) {
        let Some(e) = &self.embedded else { return };
        if !uses_close_overlay(self.kind) || e.overlay.is_null() || IsWindow(e.overlay) == 0 {
            return;
        }
        let host = GetParent(e.pane);
        let fg = GetForegroundWindow();
        let fg_root = if fg.is_null() {
            null_mut()
        } else {
            GetAncestor(fg, GA_ROOT)
        };
        // 非输入桌面没有系统前台窗口，此时关闭热区必须实际命中本宿主。
        let host_active = fg == host || fg_root == host || (fg.is_null() && {
            let hit = close_overlay_screen_rect(self.kind, e.pane)
                .map(|(x, y, w, h)| WindowFromPoint(POINT { x: x + w / 2, y: y + h / 2 }))
                .unwrap_or(null_mut());
            // 切换账号先显示新窗再移走旧窗，这一帧命中的可能仍是同一宿主的旧热区。
            !hit.is_null() && (GetAncestor(hit, GA_ROOT) == host
                || (GetWindow(hit, GW_OWNER) == host && GetPropW(hit, OVERLAY_HOST_PROP) as HWND == host))
        });
        let show = visible
            && !e.parked
            && !e.hidden_by_close
            && self.valid()
            && !host.is_null()
            && host_active
            && GetAncestor(e.pane, GA_ROOT) == host
            && IsWindowVisible(e.pane) != 0
            && IsWindowVisible(host) != 0
            && IsIconic(host) == 0;
        let rect = if show {
            close_overlay_screen_rect(self.kind, e.pane)
        } else {
            None
        };
        let Some((x, y, bw, bh)) = rect else {
            reset_close_overlay_hover(e.overlay);
            if IsWindowVisible(e.overlay) != 0 {
                ShowWindow(e.overlay, SW_HIDE);
            }
            return;
        };
        // 紧贴宿主之上：跳过宿主自己拥有的窗口（隐藏的其它账号热区、悬停按钮等），
        // 插在宿主上方最近一个非自有窗口之后（即其下方），这样热区始终高于宿主，
        // 又不会盖住原本位于宿主上方的其它应用；没有其它窗口时放到最上层。
        // 注意不能把 hWndInsertAfter 设为宿主自身：SetWindowPos 会把窗口压到宿主下方且不显示。
        let mut insert_after = GetWindow(host, GW_HWNDPREV);
        while !insert_after.is_null() && GetWindow(insert_after, GW_OWNER) == host {
            insert_after = GetWindow(insert_after, GW_HWNDPREV);
        }
        let host_topmost = (GetWindowLongW(host, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST) != 0;
        if !host_topmost
            && !insert_after.is_null()
            && (GetWindowLongW(insert_after, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST) != 0
        {
            // 宿主位于非置顶带顶部、紧邻其上的已是置顶窗口：此时放到非置顶带顶部即紧贴宿主之上。
            insert_after = null_mut();
        }
        SetWindowPos(
            e.overlay,
            insert_after,
            x,
            y,
            bw,
            bh,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if IsWindowVisible(e.overlay) == 0 {
            // 极端 Z 序变化下兜底强制显示，保证热区不会“逻辑可见但实际隐藏”。
            SetWindowPos(
                e.overlay,
                null_mut(),
                x,
                y,
                bw,
                bh,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
    // 宿主重新激活时补一次顶层关闭热区的 Z 序，避免被其它窗口夹在宿主之上。
    pub unsafe fn resync_close_overlay(&self, active: bool) {
        self.sync_close_overlay(active);
    }
    pub unsafe fn focus_embedded(&self) -> bool {
        let Some(e) = &self.embedded else {
            return false;
        };
        if self.parked()
            || !self.valid()
            || IsHungAppWindow(self.hwnd) != 0
            || IsWindowVisible(e.pane) == 0
            || IsWindowVisible(self.hwnd) == 0
        {
            return false;
        }
        let cur = GetFocus();
        if self.kind.chromium() {
            if cur == self.hwnd || (!cur.is_null() && IsChild(self.hwnd, cur) != 0) {
                return true;
            }
            SetFocus(self.hwnd);
            let after = GetFocus();
            after == self.hwnd || (!after.is_null() && IsChild(self.hwnd, after) != 0)
        } else {
            if cur == self.hwnd || (!cur.is_null() && IsChild(self.hwnd, cur) != 0) {
                return true;
            }
            let target = if IsChild(self.hwnd, self.focus) != 0 && IsWindowVisible(self.focus) != 0 {
                self.focus
            } else {
                self.hwnd
            };
            SetFocus(target);
            let after = GetFocus();
            after == target
                || after == self.hwnd
                || (!after.is_null() && IsChild(self.hwnd, after) != 0)
        }
    }
    unsafe fn notify_qq_activation(&self, active: bool) {
        // WA_ACTIVE 不能排队到下一个账号已获焦时才执行。只在 QQ 主窗真实获焦时同步通知。
        if active && (GetFocus() != self.hwnd || GetForegroundWindow() != GetAncestor(self.hwnd, GA_ROOT)) {
            return;
        }
        SendMessageTimeoutW(
            self.hwnd,
            WM_ACTIVATE,
            (if active { WA_ACTIVE } else { WA_INACTIVE }) as usize,
            0,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            50,
            null_mut(),
        );
    }

    pub unsafe fn notify_active(&self) {
        PostMessageW(self.hwnd, WM_NCACTIVATE, 1, 0);
        if self.kind == Kind::Qq {
            self.sync_screen_pos();
            self.notify_qq_activation(true);
        } else if !self.kind.chromium() {
            PostMessageW(self.hwnd, WM_ACTIVATE, WA_ACTIVE as usize, 0);
        }
    }

    pub unsafe fn deactivate(&self) {
        if let Some(e) = &self.embedded {
            if !self.valid() || IsHungAppWindow(self.hwnd) != 0 {
                return;
            }
            // 子窗口收不到系统的顶层失活通知，切号时主动更新通知状态。
            PostMessageW(self.hwnd, WM_NCACTIVATE, 0, 0);
            if self.kind == Kind::Qq {
                // 即使换回相同位置，也要刷新输入法候选窗的屏幕坐标。
                e.last_screen_pos.set(None);
                self.notify_qq_activation(false);
            } else if !self.kind.chromium() {
                PostMessageW(self.hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0);
            }
        }
    }
    // 激活只恢复窗口和输入焦点。由上层在明确选中账号或处理未读时确认提醒，
    // 避免托盘双击的首个 UP 清掉当前账号的待处理状态。
    pub unsafe fn activate(&self) {
        if !self.valid() || self.hidden_by_close() {
            return;
        }
        // 已嵌入客户端自身清除了 WS_VISIBLE（如点自带 × 藏入原生托盘锁态），严禁强拉外壳。
        if self.embedded.is_some()
            && GetWindowLongW(self.hwnd, GWL_STYLE) as u32 & WS_VISIBLE == 0
        {
            return;
        }
        if IsIconic(self.hwnd) != 0 || (self.embedded.is_some() && IsZoomed(self.hwnd) != 0) {
            ShowWindow(self.hwnd, SW_RESTORE);
        }
        if self.embedded.is_none() {
            SetForegroundWindow(self.hwnd);
            return;
        }
        if IsHungAppWindow(self.hwnd) != 0 {
            return;
        }
        let focused = self.focus_embedded();
        if focused || !self.kind.chromium() {
            self.notify_active();
        }
    }
}

pub fn parse_account_name(kind: Kind, raw: &str) -> Option<String> {
    let mut name = raw.trim();
    if kind == Kind::Qq {
        for suffix in ["的头像", "的个人头像", " avatar", "'s avatar"] {
            if let Some(stripped) = name.strip_suffix(suffix) {
                name = stripped.trim();
                break;
            }
        }
    }
    if name.is_empty() {
        return None;
    }
    let prefix = match kind {
        Kind::WeChat => "wechat:account:",
        Kind::Qq => "qq:account:",
        Kind::Feishu => "feishu:account:",
        Kind::DingTalk => "dingtalk:account:",
    };
    Some(format!("{prefix}{name}"))
}

pub enum UiaRequest {
    ProbeAccount {
        id: u64,
        avatar_at: Option<Instant>,
        allow_screen: bool,
        hwnd: usize,
        pid: u32,
        kind: Kind,
        want_account: bool,
        // 仅账号识别请求携带序号；纯头像刷新请求为 None。
        account_attempt: Option<u64>,
    },
    FocusUnread {
        hwnd: usize,
        pid: u32,
        generation: u64,
        cancel_gen: u64,
        kind: Kind,
        pane: usize,
        after_current: bool,
    },
    // 飞书系未读数：经 MSAA 读取「消息」图标上的角标，窗口在屏幕外时同样有效。
    FeishuUnread {
        hwnd: usize,
        pid: u32,
        generation: u64,
        pane: usize,
    },
}

pub struct AccountResult {
    pub id: u64,
    pub avatar_at: Option<Instant>,
    pub hwnd: usize,
    pub pid: u32,
    pub account: Option<String>,
    pub account_aliases: Vec<String>,
    pub avatar: Option<Avatar>,
    pub account_attempt: Option<u64>,
    // 仅当本次请求要求识别账号且未识别成功时携带诊断原因。
    pub failure: Option<&'static str>,
}

impl AccountResult {
    pub fn matches(&self, c: &Client) -> bool {
        c.id == self.id
            && c.hwnd as usize == self.hwnd
            && c.pid == self.pid
            && (self.avatar_at.is_none() || self.avatar_at == c.avatar_probe_at)
            && self
                .account_attempt
                .is_none_or(|attempt| attempt == c.account_attempt)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WeChatCellStatus {
    Muted,
    NormalUnread,
    NormalRead,
}

fn class_has_token(class_name: &str, token: &str) -> bool {
    class_name.split_whitespace().any(|t| t == token)
}

// 匹配独立未读标注（如 "1条未读"、"99+条未读"、"3 unread"），避免把摘要里的 "[3条]" 误当普通未读。
fn parse_unread_label(text: &str) -> bool {
    let s = text.trim();
    if s.is_empty() {
        return false;
    }
    if let Some(prefix) = s
        .strip_suffix("条未读")
        .or_else(|| s.strip_suffix("条新消息"))
    {
        let num = prefix.trim().strip_suffix('+').unwrap_or(prefix.trim());
        return !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && num.bytes().any(|b| b != b'0');
    }
    let lower = s.to_ascii_lowercase();
    if let Some(prefix) = lower
        .strip_suffix("unread messages")
        .or_else(|| lower.strip_suffix("unread message"))
        .or_else(|| lower.strip_suffix("unread"))
    {
        let num = prefix.trim().strip_suffix('+').unwrap_or(prefix.trim());
        return !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && num.bytes().any(|b| b != b'0');
    }
    false
}

fn wechat_cell_status(name: &str) -> WeChatCellStatus {
    let mut unread = false;
    for raw in name.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "消息免打扰"
            || line == "免打扰"
            || line.eq_ignore_ascii_case("muted")
            || line.contains("消息免打扰")
        {
            return WeChatCellStatus::Muted;
        }
        if parse_unread_label(line) {
            unread = true;
        }
    }
    if unread {
        WeChatCellStatus::NormalUnread
    } else {
        WeChatCellStatus::NormalRead
    }
}

fn qq_muted_marker(class: &str, label: &str) -> bool {
    let label = label.trim();
    class_has_token(class, "no-disturb-icon")
        || matches!(label, "免打扰" | "消息免打扰")
        || label.eq_ignore_ascii_case("muted")
        || label.eq_ignore_ascii_case("do not disturb")
}

fn qq_item_is_normal_unread(
    has_red_badge: bool,
    has_grey_badge: bool,
    has_unread_label: bool,
    has_no_disturb: bool,
) -> bool {
    (has_red_badge || has_unread_label) && !has_grey_badge && !has_no_disturb
}

unsafe fn variant_bstr(text: &str) -> windows::Win32::System::Variant::VARIANT {
    use windows::Win32::System::Variant::{VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_BSTR};
    let mut v = VARIANT::default();
    v.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
        vt: VT_BSTR,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 {
            bstrVal: ManuallyDrop::new(windows::core::BSTR::from(text)),
        },
    });
    v
}

unsafe fn variant_i4(val: i32) -> windows::Win32::System::Variant::VARIANT {
    use windows::Win32::System::Variant::{VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_I4};
    let mut v = VARIANT::default();
    v.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
        vt: VT_I4,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 { lVal: val },
    });
    v
}

// Lanczos-3 低通窗口：放大时覆盖 3 个源像素，缩小时按比例加宽以抑制混叠。
#[inline]
fn lanczos3(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1e-6 {
        return 1.0;
    }
    if ax >= 3.0 {
        return 0.0;
    }
    let px = std::f32::consts::PI * x;
    3.0 * px.sin() * (px / 3.0).sin() / (px * px)
}

// 一维重采样权重：每个输出像素中心在源图中的坐标，以及归一化后的卷积核。
struct ResampleAxis {
    centers: Vec<f32>,
    first: Vec<isize>,
    weights: Vec<Vec<f32>>,
}

fn resample_axis(dst_len: usize, inset: f32, span: f32) -> ResampleAxis {
    // 每个输出像素覆盖的源像素数。
    let scale = (span / dst_len.max(1) as f32).max(f32::EPSILON);
    let radius = 3.0 * scale.max(1.0);
    let mut centers = Vec::with_capacity(dst_len);
    let mut first = Vec::with_capacity(dst_len);
    let mut weights = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        // 以像素中心对齐，避免半像素偏移。
        let center = inset + (i as f32 + 0.5) * scale - 0.5;
        let start = (center - radius).floor() as isize + 1;
        let end = (center + radius).floor() as isize;
        let mut taps = Vec::with_capacity((end - start + 1).max(1) as usize);
        let mut sum = 0.0;
        for source in start..=end {
            let weight = lanczos3((center - source as f32) / scale) / scale;
            taps.push(weight);
            sum += weight;
        }
        for weight in &mut taps {
            *weight /= sum;
        }
        centers.push(center);
        first.push(start);
        weights.push(taps);
    }
    ResampleAxis {
        centers,
        first,
        weights,
    }
}

// 把方形头像重采样到 dim×dim 并做轻度锐化。只处理不透明颜色，圆形蒙版由调用方最后套上。
fn resample_avatar(src: &[u8], src_w: usize, dim: usize, inset: f32, span: f32) -> Vec<f32> {
    let axis = resample_axis(dim, inset, span);
    let clamp = |index: isize| index.clamp(0, src_w as isize - 1) as usize;
    // 插值结果允许的过冲：限制在紧邻源像素的取值范围附近，避免高对比边缘出现振铃白边。
    let overshoot = 3.0;
    // 横向：源图逐行卷积到中间图。
    let mut mid = vec![0.0f32; src_w * dim * 3];
    for y in 0..src_w {
        for x in 0..dim {
            let near = clamp(axis.centers[x].floor() as isize);
            let next = clamp(near as isize + 1);
            for channel in 0..3 {
                let mut sum = 0.0;
                for (offset, weight) in axis.weights[x].iter().enumerate() {
                    let index = clamp(axis.first[x] + offset as isize);
                    sum += weight * src[(y * src_w + index) * 4 + channel] as f32;
                }
                let a = src[(y * src_w + near) * 4 + channel] as f32;
                let b = src[(y * src_w + next) * 4 + channel] as f32;
                mid[(y * dim + x) * 3 + channel] = sum.clamp(a.min(b) - overshoot, a.max(b) + overshoot);
            }
        }
    }
    // 纵向：中间图逐列卷积到输出图。
    let mut out = vec![0.0f32; dim * dim * 3];
    for y in 0..dim {
        let near = clamp(axis.centers[y].floor() as isize);
        let next = clamp(near as isize + 1);
        for x in 0..dim {
            for channel in 0..3 {
                let mut sum = 0.0;
                for (offset, weight) in axis.weights[y].iter().enumerate() {
                    let index = clamp(axis.first[y] + offset as isize);
                    sum += weight * mid[(index * dim + x) * 3 + channel];
                }
                let a = mid[(near * dim + x) * 3 + channel];
                let b = mid[(next * dim + x) * 3 + channel];
                out[(y * dim + x) * 3 + channel] = sum.clamp(a.min(b) - overshoot, a.max(b) + overshoot);
            }
        }
    }
    sharpen_avatar(out, dim)
}

// 轻度锐化，补偿小图放大后损失的高频。结果限制在周围 3×3 像素的取值范围附近，不产生白边。
fn sharpen_avatar(image: Vec<f32>, dim: usize) -> Vec<f32> {
    let at = |x: isize, y: isize, channel: usize| {
        image[(y.clamp(0, dim as isize - 1) as usize * dim
            + x.clamp(0, dim as isize - 1) as usize)
            * 3
            + channel]
    };
    let mut out = image.clone();
    for y in 0..dim as isize {
        for x in 0..dim as isize {
            for channel in 0..3 {
                let value = at(x, y, channel);
                // 3×3 二项式低通。
                let blur = (4.0 * value
                    + 2.0 * (at(x - 1, y, channel)
                        + at(x + 1, y, channel)
                        + at(x, y - 1, channel)
                        + at(x, y + 1, channel))
                    + at(x - 1, y - 1, channel)
                    + at(x + 1, y - 1, channel)
                    + at(x - 1, y + 1, channel)
                    + at(x + 1, y + 1, channel))
                    / 16.0;
                let (mut low, mut high) = (value, value);
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        let neighbor = at(x + dx, y + dy, channel);
                        low = low.min(neighbor);
                        high = high.max(neighbor);
                    }
                }
                out[(y as usize * dim + x as usize) * 3 + channel] = (value + 0.35 * (value - blur))
                    .clamp(0.0, 255.0)
                    .clamp(low - 6.0, high + 6.0);
            }
        }
    }
    out
}

// 仅保留头像内的原始像素，绘制时直接采样到当前 DPI 的物理尺寸。
#[derive(Clone, PartialEq)]
pub struct Avatar {
    side: usize,
    pixels: Vec<u8>,
}

pub(crate) fn extract_avatar(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    ox: usize,
    oy: usize,
    rw: usize,
    rh: usize,
    kind: Kind,
) -> Option<Avatar> {
    if rw < 12 || rh < 12 || ox + rw > src_w || oy + rh > src_h || src.len() < src_w * src_h * 4 {
        return None;
    }
    let sample_px = |x: usize, y: usize| -> [u8; 3] {
        let p = (y * src_w + x) * 4;
        [src[p], src[p + 1], src[p + 2]]
    };
    let (mut l, mut t, mut r, mut b) = (ox, oy, ox + rw, oy + rh);
    // 仅对微信矩形圆角头像按外侧导航栏底色去除均匀 padding 外边；QQ 头像本身为圆形，避免深色边缘误裁偏心。
    if kind == Kind::WeChat {
        let nav_bg = sample_px(ox, oy);
        let is_bg = |x: usize, y: usize| -> bool {
            let c = sample_px(x, y);
            c[0].abs_diff(nav_bg[0]) <= 10
                && c[1].abs_diff(nav_bg[1]) <= 10
                && c[2].abs_diff(nav_bg[2]) <= 10
        };
        let max_tx = (rw * 22) / 100;
        let max_ty = (rh * 22) / 100;
        while l - ox < max_tx && r - l > 12 && (t..b).all(|y| is_bg(l, y)) {
            l += 1;
        }
        while (ox + rw) - r < max_tx && r - l > 12 && (t..b).all(|y| is_bg(r - 1, y)) {
            r -= 1;
        }
        while t - oy < max_ty && b - t > 12 && (l..r).all(|x| is_bg(x, t)) {
            t += 1;
        }
        while (oy + rh) - b < max_ty && b - t > 12 && (l..r).all(|x| is_bg(x, b - 1)) {
            b -= 1;
        }
    }
    let cw = r - l;
    let ch = b - t;

    // 内部有效像素方差检查，过滤未渲染黑块或纯色空白
    let (mut min_l, mut max_l, mut any_nonzero) = (255u8, 0u8, false);
    let pad_x = (cw / 5).max(1);
    let pad_y = (ch / 5).max(1);
    for y in (t + pad_y)..(b - pad_y).max(t + pad_y + 1) {
        for x in (l + pad_x)..(r - pad_x).max(l + pad_x + 1) {
            let c = sample_px(x, y);
            if (c[0] | c[1] | c[2]) != 0 {
                any_nonzero = true;
            }
            let luma = ((c[2] as u32 * 77 + c[1] as u32 * 150 + c[0] as u32 * 29) >> 8) as u8;
            min_l = min_l.min(luma);
            max_l = max_l.max(luma);
        }
    }
    if !any_nonzero || max_l.saturating_sub(min_l) < 12 {
        return None;
    }

    let side = cw.min(ch);
    l += (cw - side) / 2;
    t += (ch - side) / 2;
    let mut pixels = Vec::with_capacity(side * side * 4);
    for y in 0..side {
        let start = ((t + y) * src_w + l) * 4;
        pixels.extend_from_slice(&src[start..start + side * 4]);
    }
    if kind == Kind::Qq {
        // 24px 顶栏头像的状态圆点中心约 (20,20)，直径 10px。
        // 只沿对角线延伸遮挡边缘的颜色，避免插值混入状态色或放大全图。
        let center = side as f32 * (20.0 / 24.0);
        let radius = side as f32 * (5.0 / 24.0) + 0.8;
        for y in side / 2..side {
            for x in side / 2..side {
                if (x as f32 + 0.5 - center).hypot(y as f32 + 0.5 - center) <= radius {
                    let dst = (y * side + x) * 4;
                    let prev = dst - (side + 1) * 4;
                    pixels.copy_within(prev..prev + 4, dst);
                }
            }
        }
    }
    Some(Avatar { side, pixels })
}

impl Avatar {
    pub fn is_achromatic(&self) -> bool {
        if self.side == 0 || self.pixels.len() < self.side * self.side * 4 {
            return true;
        }
        let pad = (self.side / 5).max(1).min(self.side / 2);
        let end = self.side.saturating_sub(pad).max(pad + 1).min(self.side);
        let (mut total, mut colorful) = (0usize, 0usize);
        for y in pad..end {
            for x in pad..end {
                let p = (y * self.side + x) * 4;
                let b = self.pixels[p];
                let g = self.pixels[p + 1];
                let r = self.pixels[p + 2];
                total += 1;
                if r.max(g).max(b) - r.min(g).min(b) > 14 {
                    colorful += 1;
                }
            }
        }
        total == 0 || colorful * 20 <= total
    }

    // 渲染成 dim×dim 的预乘圆形头像。源图很小（QQ 顶栏只有 24–30 像素），放大时用
    // Lanczos-3 重采样并轻度锐化，边缘保持清晰且不出现振铃白边。
    pub fn circle(&self, dim: usize) -> Vec<u8> {
        let mut out = vec![0u8; dim * dim * 4];
        let src_w = self.side;
        if src_w == 0 || self.pixels.len() < src_w * src_w * 4 {
            return out;
        }
        let side = src_w as f32 * 0.96;
        let inset = (src_w as f32 - side) * 0.5;
        let center = dim as f32 * 0.5;
        let radius = center - 0.5;
        // 先在不透明的方形上完成重采样与锐化，最后再套圆形蒙版，边缘不会混入透明像素。
        let sharp = resample_avatar(&self.pixels, src_w, dim, inset, side);
        for y in 0..dim {
            for x in 0..dim {
                let dist = (x as f32 + 0.5 - center).hypot(y as f32 + 0.5 - center);
                let mask = (radius - dist + 0.5).clamp(0.0, 1.0);
                if mask <= 0.0 {
                    continue;
                }
                let (source, destination) = ((y * dim + x) * 3, (y * dim + x) * 4);
                out[destination] = (sharp[source] * mask).round().clamp(0.0, 255.0) as u8;
                out[destination + 1] = (sharp[source + 1] * mask).round().clamp(0.0, 255.0) as u8;
                out[destination + 2] = (sharp[source + 2] * mask).round().clamp(0.0, 255.0) as u8;
                out[destination + 3] = (mask * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        out
    }
}

// QQ NT 的效率模式有时只公开 Chromium 渲染窗口，没有头像控件。
// 仅在两种已知顶栏布局的头像小矩形内校验：三个外角为底色，右下有独立状态点。
// 不依赖在线状态颜色，不把普通的文字、工具按钮或空白帧当作账号头像。
fn qq_topbar_shape(src: &[u8], stride: usize, x: usize, y: usize, side: usize) -> bool {
    if side < 16 || x + side > stride || (y + side) * stride > src.len() / 4 {
        return false;
    }
    let pixel = |dx: usize, dy: usize| {
        let p = ((y + dy) * stride + x + dx) * 4;
        [src[p], src[p + 1], src[p + 2]]
    };
    let distance = |a: [u8; 3], b: [u8; 3]| {
        a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2]))
    };
    let pad = side / 20;
    let far = side - 1 - pad;
    let bg = pixel(pad, pad);
    if distance(bg, pixel(far, pad)) > 24 || distance(bg, pixel(pad, far)) > 24 {
        return false;
    }
    let dot = side * 20 / 24;
    let color = pixel(dot, dot);
    let d = (side / 16).max(1);
    if distance(bg, color) < 30
        || [(dot - d, dot), (dot + d, dot), (dot, dot - d), (dot, dot + d)]
            .into_iter().filter(|&(x, y)| distance(pixel(x, y), color) < 32).count() < 3
    {
        return false;
    }
    // 浅色头像的个别采样点可能恰好与背景同色，按中心区域占比判断。
    let core = side / 4..side - side / 4;
    let mut ink = 0;
    for dy in core.clone() {
        for dx in core.clone() {
            ink += usize::from(distance(pixel(dx, dy), bg) >= 12);
        }
    }
    ink * 10 >= core.len() * core.len()
}

fn qq_topbar_bounds(dpi: i32, left: i32) -> (i32, i32, i32) {
    let px = |dip: i32| (dip * dpi.clamp(96, 480) + 48) / 96;
    (px(left), px(8), px(24))
}

unsafe fn qq_topbar_avatar(hwnd: HWND, allow_screen: bool) -> Option<Avatar> {
    if FindWindowExW(hwnd, null_mut(), w!("Chrome_RenderWidgetHostHWND"), null()).is_null() {
        return None;
    }
    let dpi = GetDpiForWindow(hwnd) as i32;
    for left in [85, 68] {
        let (x, y, side) = qq_topbar_bounds(dpi, left);
        let mut pos = POINT { x, y };
        if ClientToScreen(hwnd, &mut pos) == 0 {
            return None;
        }
        let br = windows::Win32::Foundation::RECT {
            left: pos.x, top: pos.y, right: pos.x + side, bottom: pos.y + side,
        };
        if let Some(avatar) = capture_avatar_from_rect(hwnd, Kind::Qq, br, allow_screen, true) {
            return Some(avatar);
        }
    }
    None
}

// 仅在内存中采集左上角头像按钮小矩形。
unsafe fn capture_avatar_from_rect(
    hwnd: HWND,
    kind: Kind,
    br: windows::Win32::Foundation::RECT,
    allow_screen: bool,
    qq_topbar: bool,
) -> Option<Avatar> {
    use windows_sys::Win32::Storage::Xps::{PrintWindow, PW_CLIENTONLY};
    let sw = br.right - br.left;
    let sh = br.bottom - br.top;
    if !(16..=128).contains(&sw) || !(16..=128).contains(&sh) {
        return None;
    }
    if sw.max(sh) * 10 > sw.min(sh) * 16 {
        return None;
    }
    let mut tl = POINT { x: br.left, y: br.top };
    let mut rb = POINT { x: br.right, y: br.bottom };
    if ScreenToClient(hwnd, &mut tl) == 0 || ScreenToClient(hwnd, &mut rb) == 0 {
        return None;
    }
    let mut cr = RECT::default();
    if GetClientRect(hwnd, &mut cr) == 0 || cr.right < 120 || cr.bottom < 120 {
        return None;
    }
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let max_x = (if kind == Kind::WeChat { 96 } else { 260 } * dpi + 48) / 96;
    let max_y = (160 * dpi + 48) / 96;
    if tl.x < 0 || tl.y < 0 || rb.x > max_x || rb.y > max_y || rb.x <= tl.x || rb.y <= tl.y {
        return None;
    }

    let make_dib = |w: i32, h: i32| -> Option<(HDC, HBITMAP, HGDIOBJ, *mut u8)> {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as _,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp as _);
        Some((dc, bmp, old, bits.cast::<u8>()))
    };

    // 嵌入的微信共享同一块屏幕位置。采集前后核对窗口和矩形，拒收切号期间的旧帧。
    let root = GetAncestor(hwnd, GA_ROOT);
    let pane = GetParent(hwnd);
    let stable = || {
        let mut pt = tl;
        ClientToScreen(hwnd, &mut pt) != 0 && pt.x == br.left && pt.y == br.top
            && GetAncestor(hwnd, GA_ROOT) == root && GetParent(hwnd) == pane
            && IsWindowVisible(hwnd) != 0 && IsIconic(root) == 0
    };
    let exposed = || {
        let belongs = |x, y| {
            let hit = WindowFromPoint(POINT { x, y });
            hit == hwnd || (!hit.is_null() && IsChild(hwnd, hit) != 0)
        };
        stable() && belongs(br.left + sw / 2, br.top + sh / 2)
            && [br.left, br.right - 1].into_iter().all(|x| {
                belongs(x, br.top) && belongs(x, br.bottom - 1)
            })
    };
    let extract = |pixels: &[u8], w: usize, h: usize, x: usize, y: usize| {
        if qq_topbar && !qq_topbar_shape(pixels, w, x, y, sw as usize) {
            return None;
        }
        extract_avatar(pixels, w, h, x, y, sw as usize, sh as usize, kind)
    };
    // 优先取已确认归属的可见帧，避免合成窗口的 PrintWindow 返回旧内容。
    if allow_screen && exposed() {
        let screen = GetDC(null_mut());
        if !screen.is_null() {
            let result = make_dib(sw, sh).and_then(|(dc, bmp, old, bits)| {
                let ok = BitBlt(dc, 0, 0, sw, sh, screen, br.left, br.top, SRCCOPY) != 0
                    && GdiFlush() != 0 && exposed();
                let result = if ok {
                    let pixels = std::slice::from_raw_parts(bits, (sw * sh * 4) as usize);
                    extract(pixels, sw as usize, sh as usize, 0, 0)
                } else {
                    None
                };
                SelectObject(dc, old);
                DeleteObject(bmp as _);
                DeleteDC(dc);
                result
            });
            ReleaseDC(null_mut(), screen);
            if result.is_some() {
                return result;
            }
        }
    }
    // 飞书系（润工作 / 飞书 / Lark）绝不回退 PrintWindow：屏幕可见且未被遮挡时上面已用 BitBlt 取图，
    // 停靠到屏外、托盘隐藏或被遮挡时直接放弃本次像素头像采集（保留已有头像，切回前台后再补采），
    // 避免向运行中的 Chromium 客户端同步索要重绘帧造成卡顿。
    // QQ 的几何补采只用当前可见像素或独立停靠容器，切号时不向前台窗口同步索取重绘。
    if kind == Kind::Feishu || (qq_topbar && allow_screen) {
        return None;
    }
    if !stable() || rb.x > cr.right || rb.y > cr.bottom {
        return None;
    }
    if kind == Kind::WeChat && root == hwnd {
        let hit = WindowFromPoint(POINT { x: br.left + sw / 2, y: br.top + sh / 2 });
        let front = GetAncestor(hit, GA_ROOT);
        if !front.is_null() && front != GetAncestor(hwnd, GA_ROOT) && window_kind(front) == Some(kind) {
            return None;
        }
    }
    // 完整合成帧可能包含上层账号。只有独立窗口或所在容器的最上层客户端可用。
    // 离屏停靠的 QQ/微信各有独立容器，同样按头像坐标核对前后归属。
    let front_in_root = || {
        if root == hwnd {
            return true;
        }
        let mut pt = POINT { x: br.left + sw / 2, y: br.top + sh / 2 };
        !pane.is_null() && ScreenToClient(root, &mut pt) != 0
            && ChildWindowFromPointEx(root, pt, CWP_SKIPINVISIBLE) == pane
    };
    if qq_topbar && (root == hwnd || !front_in_root()) {
        return None;
    }
    let capture = |target: HWND, ox: i32, oy: i32, flags: u32| {
        let (left, top, right, bottom) = (tl.x - ox, tl.y - oy, rb.x - ox, rb.y - oy);
        if left < 0 || top < 0 || right > cr.right.min(max_x) || bottom > cr.bottom.min(max_y) {
            return None;
        }
        let valid = || {
            let mut origin = POINT { x: left, y: top };
            stable() && (target == hwnd || target == pane || IsChild(hwnd, target) != 0)
                && ClientToScreen(target, &mut origin) != 0
                && origin.x == br.left && origin.y == br.top
                && (flags == PW_CLIENTONLY || front_in_root())
        };
        if !valid() {
            return None;
        }
        let (dc, bmp, old, bits) = make_dib(right, bottom)?;
        let len = right as usize * bottom as usize * 4;
        std::ptr::write_bytes(bits, 0, len);
        let result = if IntersectClipRect(dc, left, top, right, bottom) > 1 {
            let printed = if let Some(_pw) = badge::try_enter_print_window_for(hwnd as usize) {
                PrintWindow(target, dc, flags) != 0 && GdiFlush() != 0
            } else {
                false
            };
            if printed && valid() {
                extract(
                    std::slice::from_raw_parts(bits, len), right as usize, bottom as usize,
                    left as usize, top as usize,
                )
            } else {
                None
            }
        } else {
            None
        };
        SelectObject(dc, old);
        DeleteObject(bmp as _);
        DeleteDC(dc);
        result
    };
    if kind == Kind::WeChat && !allow_screen {
        if let Some(avatar) = badge::find_render_subwindow(hwnd)
            .and_then(|(sub, ox, oy)| capture(sub, ox, oy, PW_CLIENTONLY))
        {
            return Some(avatar);
        }
    }
    // QQ 嵌入时左右各有 4 DIP 藏在容器外。合成帧按可见容器原点取图。
    if kind == Kind::Qq && root != hwnd && front_in_root() {
        let mut origin = POINT::default();
        if ClientToScreen(pane, &mut origin) != 0 && ScreenToClient(hwnd, &mut origin) != 0 {
            return capture(pane, origin.x, origin.y, PW_CLIENTONLY | PW_RENDERFULLCONTENT)
                .or_else(|| capture(hwnd, 0, 0, PW_CLIENTONLY));
        }
    }
    capture(hwnd, 0, 0, PW_CLIENTONLY | PW_RENDERFULLCONTENT)
        .or_else(|| capture(hwnd, 0, 0, PW_CLIENTONLY))
}

// 飞书系 Chromium 未开放 UIA 树，左上角账号头像按钮位置随 DPI 固定，按客户区几何裁剪。
unsafe fn feishu_avatar_rect(hwnd: HWND) -> Option<windows::Win32::Foundation::RECT> {
    let mut cr = RECT::default();
    if GetClientRect(hwnd, &mut cr) == 0 || cr.right < 1 || cr.bottom < 1 {
        return None;
    }
    let dpi = GetDpiForWindow(hwnd).clamp(96, 480) as i32;
    let px = |n: i32| (n * dpi + 48) / 96;
    if cr.right < px(120) || cr.bottom < px(120) {
        return None;
    }
    // 润工作/飞书/Lark 的导航头像按钮在客户区 (12,14)-(42,44) DIP，约 30 DIP 正方形。
    // 注意嵌入后取的是客户区原点，不能用带窗口边框的整窗截图坐标。
    let mut tl = POINT { x: px(12), y: px(14) };
    let mut br = POINT { x: px(42), y: px(44) };
    if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
        return None;
    }
    Some(windows::Win32::Foundation::RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    })
}

// ===== 润工作头像：读取本地 profile 中当前用户的 avatar 地址并下载真实头像 =====
// Local Storage(LevelDB) 中保存的是 base64 编码的当前用户资料 JSON，只提取头像 URL，不触碰或记录任何令牌。

fn base64_decode_loose(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() * 3 / 4 + 3);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &b in src {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn json_hex4(bytes: &[u8]) -> Option<u32> {
    if bytes.len() != 4 {
        return None;
    }
    let mut value = 0u32;
    for &b in bytes {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a' + 10) as u32,
            b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        value = (value << 4) | digit;
    }
    Some(value)
}

fn json_unescape(raw: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] != b'\\' {
            let start = i;
            while i < raw.len() && raw[i] != b'\\' {
                i += 1;
            }
            out.push_str(std::str::from_utf8(&raw[start..i]).ok()?);
            continue;
        }
        i += 1;
        let esc = *raw.get(i)?;
        i += 1;
        match esc {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let hi = json_hex4(raw.get(i..i + 4)?)?;
                i += 4;
                let code = if (0xD800..=0xDBFF).contains(&hi) {
                    if raw.get(i..i + 2)? != b"\\u" {
                        return None;
                    }
                    let lo = json_hex4(raw.get(i + 2..i + 6)?)?;
                    if !(0xDC00..=0xDFFF).contains(&lo) {
                        return None;
                    }
                    i += 6;
                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                } else if (0xDC00..=0xDFFF).contains(&hi) {
                    return None;
                } else {
                    hi
                };
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

fn json_string_field(bytes: &[u8], key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut pos = 0usize;
    while let Some(rel) = find_bytes(&bytes[pos..], needle.as_bytes()) {
        let after_key = pos + rel + needle.len();
        let mut i = after_key;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b':') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if bytes.get(i) == Some(&b'"') {
                i += 1;
                let start = i;
                let mut escaped = false;
                while i < bytes.len() {
                    if escaped {
                        escaped = false;
                        i += 1;
                        continue;
                    }
                    if bytes[i] == b'\\' {
                        escaped = true;
                        i += 1;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    return json_unescape(&bytes[start..i]).filter(|value| !value.is_empty());
                }
                return None;
            }
        }
        pos = after_key;
        if pos >= bytes.len() {
            break;
        }
    }
    None
}

fn avatar_url_from_profile_json(bytes: &[u8]) -> Option<String> {
    for key in ["avatar_middle", "avatar_big", "avatar_url"] {
        if let Some(url) = json_string_field(bytes, key) {
            let valid = (url.starts_with("https://") || url.starts_with("http://"))
                && url.len() <= 2048
                && !url.chars().any(|c| c.is_control() || c.is_whitespace());
            if valid {
                return Some(url);
            }
        }
    }
    None
}

// 飞书系客户端身份：仅从本地 profile 的 base64 JSON 记录提取稳定身份字段与头像 URL，
// 不读取也不保存 access_token 等任何令牌。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProfileIdentity {
    user_id: Option<String>,
    open_id: Option<String>,
    union_id: Option<String>,
    name: Option<String>,
    avatar_url: Option<String>,
}

impl ProfileIdentity {
    fn stable_id(&self) -> Option<&str> {
        [self.user_id.as_deref(), self.open_id.as_deref(), self.union_id.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|value| !value.is_empty())
    }

    fn display_name(&self) -> Option<&str> {
        self.name.as_deref().map(str::trim).filter(|name| !name.is_empty())
    }

    // 用于判断不同记录是否属于同一账号，避免非润工作客户端在多个身份间串号。
    fn discriminator(&self) -> Option<String> {
        self.stable_id()
            .map(str::to_owned)
            .or_else(|| self.display_name().map(|name| format!("name:{name}")))
    }
}

fn valid_profile_id(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty() && v.len() <= 256 && !v.chars().any(|c| c.is_control()))
}

fn profile_identity_from_json(bytes: &[u8]) -> Option<ProfileIdentity> {
    let ident = ProfileIdentity {
        user_id: valid_profile_id(json_string_field(bytes, "user_id")),
        open_id: valid_profile_id(json_string_field(bytes, "open_id")),
        union_id: valid_profile_id(json_string_field(bytes, "union_id")),
        name: valid_profile_id(json_string_field(bytes, "name")),
        avatar_url: avatar_url_from_profile_json(bytes),
    };
    (ident.discriminator().is_some() || ident.avatar_url.is_some()).then_some(ident)
}

fn base64_is_alphabet(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
}

// 扫描 LevelDB 文件里的 base64 记录，仅返回包含身份字段的记录。
fn identities_in_leveldb_bytes(data: &[u8]) -> Vec<ProfileIdentity> {
    let mut found = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        if !base64_is_alphabet(data[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < data.len() && base64_is_alphabet(data[i]) {
            i += 1;
        }
        let run = &data[start..i];
        if run.len() < 120 {
            continue;
        }
        let decoded = base64_decode_loose(run);
        if decoded.len() < 32 {
            continue;
        }
        if let Some(ident) = profile_identity_from_json(&decoded) {
            found.push(ident);
        }
    }
    found
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeishuBrand {
    Rwork,
    Lark,
    Feishu,
}

impl FeishuBrand {
    fn from_process(pid: u32) -> Self {
        let exe = unsafe { process_image_path(pid) }
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        if exe.starts_with("rwork") {
            Self::Rwork
        } else if exe.starts_with("lark") {
            Self::Lark
        } else {
            Self::Feishu
        }
    }

    fn account_prefix(self) -> &'static str {
        match self {
            Self::Rwork => "rwork:account:",
            Self::Lark => "lark:account:",
            Self::Feishu => "feishu:account:",
        }
    }
}

fn feishu_account_key(prefix: &str, ident: &ProfileIdentity) -> Option<(String, Vec<String>)> {
    // 稳定标识优先：user_id > open_id > union_id；仅当全部缺失时才退回昵称。
    let suffix = ident
        .stable_id()
        .map(str::to_owned)
        .or_else(|| ident.display_name().map(str::to_owned))?;
    let key = format!("{prefix}{suffix}");
    let mut aliases = Vec::new();
    if prefix != "feishu:account:" {
        let legacy = format!("feishu:account:{suffix}");
        if legacy != key {
            aliases.push(legacy);
        }
        if let Some(name) = ident.display_name() {
            let legacy_name = format!("feishu:account:{name}");
            if legacy_name != key && !aliases.contains(&legacy_name) {
                aliases.push(legacy_name);
            }
        }
    }
    Some((key, aliases))
}

// 扫描本机飞书系 profile：
// - 润工作：取最新（mtime 最大）的身份记录；
// - Lark/飞书：若存在多个不同身份则放弃，避免把其他账号的身份显示到当前窗口。
fn find_feishu_identity(brand: FeishuBrand) -> Option<ProfileIdentity> {
    use std::time::UNIX_EPOCH;
    let appdata = std::env::var_os("APPDATA")?;
    let mut files: Vec<(u128, PathBuf)> = Vec::new();
    let roots = std::fs::read_dir(&appdata).ok()?;
    for entry in roots.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("larkshell") && !name.starts_with("rwork") {
            continue;
        }
        let users = entry.path().join("aha").join("users");
        let Ok(users) = std::fs::read_dir(users) else {
            continue;
        };
        for user in users.flatten() {
            let Ok(profiles) = std::fs::read_dir(user.path()) else {
                continue;
            };
            for profile in profiles.flatten() {
                let pname = profile.file_name().to_string_lossy().to_ascii_lowercase();
                if !pname.starts_with("profile_") {
                    continue;
                }
                let leveldb = profile.path().join("Local Storage").join("leveldb");
                let Ok(entries) = std::fs::read_dir(&leveldb) else {
                    continue;
                };
                for f in entries.flatten() {
                    let path = f.path();
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase());
                    if !matches!(ext.as_deref(), Some("ldb") | Some("log")) {
                        continue;
                    }
                    let Ok(meta) = f.metadata() else {
                        continue;
                    };
                    if !meta.is_file() || meta.len() > 32 * 1024 * 1024 {
                        continue;
                    }
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    files.push((mtime, path));
                }
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut identities: Vec<ProfileIdentity> = Vec::new();
    for (_, path) in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        for ident in identities_in_leveldb_bytes(&bytes) {
            let same = ident.discriminator().is_some_and(|key| {
                identities
                    .iter()
                    .any(|seen| seen.discriminator().as_deref() == Some(key.as_str()))
            });
            if same {
                if let Some(pos) = identities.iter().position(|seen| {
                    seen.discriminator() == ident.discriminator()
                }) {
                    // 同一身份以较新的记录为准；保留旧记录里缺失的字段，
                    // 并移到末尾使顺序反映最近出现时间（润工作取最新一条）。
                    let slot = identities.remove(pos);
                    let merged = ProfileIdentity {
                        user_id: ident.user_id.clone().or_else(|| slot.user_id.clone()),
                        open_id: ident.open_id.clone().or_else(|| slot.open_id.clone()),
                        union_id: ident.union_id.clone().or_else(|| slot.union_id.clone()),
                        name: ident.name.clone().or_else(|| slot.name.clone()),
                        avatar_url: ident.avatar_url.clone().or_else(|| slot.avatar_url.clone()),
                    };
                    identities.push(merged);
                }
            } else {
                identities.push(ident);
            }
        }
    }
    select_feishu_identity(brand, identities)
}

// 按最近出现时间排序后选择身份：润工作取最新一条；Lark/飞书仅在唯一身份时采用，避免串号。
fn select_feishu_identity(
    brand: FeishuBrand,
    mut identities: Vec<ProfileIdentity>,
) -> Option<ProfileIdentity> {
    match brand {
        FeishuBrand::Rwork => identities.pop(),
        FeishuBrand::Lark | FeishuBrand::Feishu => {
            if identities.len() == 1 {
                identities.pop()
            } else {
                None
            }
        }
    }
}

struct GdiplusDecodeApi {
    create_from_stream: unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut std::ffi::c_void) -> i32,
    get_w: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32,
    get_h: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32,
    lock_bits: unsafe extern "system" fn(*mut std::ffi::c_void, *const GpRectI, u32, i32, *mut GpBitmapData) -> i32,
    unlock_bits: unsafe extern "system" fn(*mut std::ffi::c_void, *mut GpBitmapData) -> i32,
    dispose: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32,
    mem_stream: unsafe extern "system" fn(*const u8, u32) -> *mut std::ffi::c_void,
}

#[repr(C)]
struct GdiplusStartupInput {
    version: u32,
    debug_cb: usize,
    suppress_bg: i32,
    suppress_codecs: i32,
}
#[repr(C)]
struct GpRectI {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}
#[repr(C)]
struct GpBitmapData {
    width: u32,
    height: u32,
    stride: i32,
    pixel_format: i32,
    scan0: *mut u8,
    reserved: usize,
}

unsafe fn gdiplus_decode_api() -> Option<&'static GdiplusDecodeApi> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    type FnStartup = unsafe extern "system" fn(
        *mut usize,
        *const GdiplusStartupInput,
        *mut std::ffi::c_void,
    ) -> i32;
    static INIT: std::sync::OnceLock<Option<GdiplusDecodeApi>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let lib = LoadLibraryW(w!("gdiplus.dll"));
        if lib.is_null() {
            return None;
        }
        let startup: FnStartup =
            std::mem::transmute(GetProcAddress(lib, b"GdiplusStartup\0".as_ptr())?);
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
        if shlwapi.is_null() {
            return None;
        }
        let mem_stream: unsafe extern "system" fn(*const u8, u32) -> *mut std::ffi::c_void =
            std::mem::transmute(GetProcAddress(shlwapi, b"SHCreateMemStream\0".as_ptr())?);
        Some(GdiplusDecodeApi {
            create_from_stream: std::mem::transmute(GetProcAddress(
                lib,
                b"GdipCreateBitmapFromStream\0".as_ptr(),
            )?),
            get_w: std::mem::transmute(GetProcAddress(lib, b"GdipGetImageWidth\0".as_ptr())?),
            get_h: std::mem::transmute(GetProcAddress(lib, b"GdipGetImageHeight\0".as_ptr())?),
            lock_bits: std::mem::transmute(GetProcAddress(lib, b"GdipBitmapLockBits\0".as_ptr())?),
            unlock_bits: std::mem::transmute(GetProcAddress(
                lib,
                b"GdipBitmapUnlockBits\0".as_ptr(),
            )?),
            dispose: std::mem::transmute(GetProcAddress(lib, b"GdipDisposeImage\0".as_ptr())?),
            mem_stream,
        })
    })
    .as_ref()
}

unsafe fn decode_image_to_avatar(bytes: &[u8]) -> Option<Avatar> {
    let api = gdiplus_decode_api()?;
    let stream = (api.mem_stream)(bytes.as_ptr(), bytes.len() as u32);
    if stream.is_null() {
        return None;
    }
    let mut img = null_mut();
    let st = (api.create_from_stream)(stream, &mut img);
    // 释放 COM IStream (vtable slot 2 = Release)
    let vtbl = *(stream as *const *const usize);
    let release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 =
        std::mem::transmute(*vtbl.add(2));
    release(stream);
    if st != 0 || img.is_null() {
        return None;
    }
    let (mut sw, mut sh) = (0u32, 0u32);
    if (api.get_w)(img, &mut sw) != 0
        || (api.get_h)(img, &mut sh) != 0
        || sw < 16
        || sh < 16
        || sw > 2048
        || sh > 2048
    {
        (api.dispose)(img);
        return None;
    }
    let side = sw.min(sh);
    let rect = GpRectI {
        x: ((sw - side) / 2) as i32,
        y: ((sh - side) / 2) as i32,
        w: side as i32,
        h: side as i32,
    };
    let mut data = GpBitmapData {
        width: 0,
        height: 0,
        stride: 0,
        pixel_format: 0,
        scan0: null_mut(),
        reserved: 0,
    };
    // ImageLockModeRead=1, PixelFormat32bppARGB=0x26200A；内存顺序为 BGRA。
    if (api.lock_bits)(img, &rect, 1, 0x0026_200A, &mut data) != 0
        || data.scan0.is_null()
        || data.width != side
        || data.height != side
    {
        (api.dispose)(img);
        return None;
    }
    let mut pixels = vec![0u8; (side * side * 4) as usize];
    for y in 0..side as usize {
        let row = if data.stride >= 0 {
            data.scan0.add(y * data.stride as usize)
        } else {
            data.scan0.sub(y * (-data.stride) as usize)
        };
        for x in 0..side as usize {
            let px = row.add(x * 4);
            let a = *px.add(3) as u32;
            let dst = (y * side as usize + x) * 4;
            // 头像可能带透明通道；先合成到白底，保证后续圆形采样不出现黑边。
            let comp = |v: u8| ((v as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
            pixels[dst] = comp(*px);
            pixels[dst + 1] = comp(*px.add(1));
            pixels[dst + 2] = comp(*px.add(2));
            pixels[dst + 3] = 255;
        }
    }
    (api.unlock_bits)(img, &mut data);
    (api.dispose)(img);
    Some(Avatar {
        side: side as usize,
        pixels,
    })
}

fn feishu_profile_avatar(account_key: &str, url: &str) -> Option<Avatar> {
    // 按“账号键 + URL”缓存，切换账号或头像地址变化时不会复用旧图。
    static CACHE: Mutex<Option<(String, String, Option<Avatar>, Instant)>> = Mutex::new(None);
    if let Ok(cache) = CACHE.lock() {
        if let Some((cached_key, cached_url, cached_avatar, at)) = cache.as_ref() {
            if cached_key == account_key
                && cached_url == url
                && at.elapsed() < Duration::from_secs(90)
            {
                return cached_avatar.clone();
            }
        }
    }
    let bytes = unsafe { updater::download_small_file(url, 5000) };
    let avatar = bytes.and_then(|b| unsafe { decode_image_to_avatar(&b) });
    if avatar.as_ref().is_some_and(Avatar::is_achromatic) {
        // 纯色占位图不是真实头像，保留给下次探测继续刷新。
        return None;
    }
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((account_key.to_owned(), url.to_owned(), avatar.clone(), Instant::now()));
    }
    avatar
}

struct ProbeOutcome {
    account: Option<String>,
    account_aliases: Vec<String>,
    avatar: Option<Avatar>,
    // 请求了账号但未能确认时的诊断原因；用于手动重试时向用户说明。
    failure: Option<&'static str>,
}

unsafe fn probe_feishu_account(
    hwnd: HWND,
    pid: u32,
    want_avatar: bool,
    allow_screen: bool,
) -> Result<ProbeOutcome, &'static str> {
    let brand = FeishuBrand::from_process(pid);
    let identity = find_feishu_identity(brand);
    let mut account = None;
    let mut aliases = Vec::new();
    let mut failure: Option<&'static str> = None;
    match identity.as_ref() {
        None => failure = Some(ACCOUNT_FAIL_FEISHU_PROFILE),
        Some(ident) => match feishu_account_key(brand.account_prefix(), ident) {
            Some((key, alias_list)) => {
                account = Some(key);
                aliases = alias_list;
            }
            None => failure = Some(ACCOUNT_FAIL_FEISHU_ID),
        },
    }
    if !want_avatar {
        if account.is_some() {
            return Ok(ProbeOutcome {
                account,
                account_aliases: aliases,
                avatar: None,
                failure: None,
            });
        }
        return Err(failure.unwrap_or(ACCOUNT_FAIL_EMPTY));
    }
    // 优先使用同一身份记录中的头像 URL 下载真实头像；失败（未登录/网络不可达/占位图）回退像素采样。
    if let (Some(key), Some(ident)) = (account.as_deref(), identity.as_ref()) {
        if let Some(url) = ident.avatar_url.as_deref() {
            if let Some(avatar) = feishu_profile_avatar(key, url) {
                return Ok(ProbeOutcome {
                    account,
                    account_aliases: aliases,
                    avatar: Some(avatar),
                    failure: None,
                });
            }
        }
    }
    let avatar = feishu_avatar_rect(hwnd)
        .and_then(|br| capture_avatar_from_rect(hwnd, Kind::Feishu, br, allow_screen, false));
    if account.is_none() && avatar.is_none() {
        return Err(failure.unwrap_or(ACCOUNT_FAIL_FEISHU_PROFILE));
    }
    Ok(ProbeOutcome {
        account,
        account_aliases: aliases,
        avatar,
        failure,
    })
}

// 仅通过 Windows 标准 UIA 读取窗口左上角头像按钮的公开 Name 与头像小区域，绝不读进程内存或聊天内容。
// 飞书系仅读取本机客户端自身的登录资料（身份字段与头像地址）。
unsafe fn probe_account(
    uia: Option<&windows::Win32::UI::Accessibility::IUIAutomation>,
    hwnd: HWND,
    pid: u32,
    kind: Kind,
    want_avatar: bool,
    allow_screen: bool,
) -> Result<ProbeOutcome, &'static str> {
    use windows::Win32::System::Variant::VariantClear;
    use windows::Win32::UI::Accessibility::{
        TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_ClassNamePropertyId,
        UIA_ControlTypePropertyId, UIA_ImageControlTypeId,
    };
    if kind == Kind::Feishu {
        return probe_feishu_account(hwnd, pid, want_avatar, allow_screen);
    }
    let Some(uia) = uia else {
        return Err(ACCOUNT_FAIL_UIA);
    };
    let outcome = |account: Option<String>, avatar: Option<Avatar>| ProbeOutcome {
        failure: if account.is_none() {
            Some(if want_avatar && avatar.is_some() {
                ACCOUNT_FAIL_EMPTY
            } else {
                ACCOUNT_FAIL_CONTROL
            })
        } else {
            None
        },
        account,
        account_aliases: Vec::new(),
        avatar,
    };
    let root = uia
        .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd))
        .map_err(|_| ACCOUNT_FAIL_UIA)?;
    let find_by_class = |el: &windows::Win32::UI::Accessibility::IUIAutomationElement,
                         class_name: &str| {
        let mut val = variant_bstr(class_name);
        let cond = uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &val);
        let _ = VariantClear(&mut val);
        cond.ok()
            .and_then(|c| el.FindFirst(TreeScope_Descendants, &c).ok())
    };
    let target = match kind {
        Kind::WeChat => find_by_class(&root, "mmui::ContactHeadView"),
        Kind::Qq => find_by_class(&root, "avatar user-avatar user-avatar--clip").or_else(|| {
            let card = find_by_class(&root, "user-profile-card topbar-profile")?;
            let val = variant_i4(UIA_ButtonControlTypeId.0);
            let cond = uia
                .CreatePropertyCondition(UIA_ControlTypePropertyId, &val)
                .ok()?;
            card.FindFirst(TreeScope_Descendants, &cond).ok()
        }),
        // 飞书系（润工作/飞书/Lark）Chromium 默认未开放 UIA 树，账号名与头像改用本地资料与像素采样。
        Kind::Feishu => None,
        // 钉钉 Qt 树可访问：左侧身份按钮 Name 即昵称，头像标签是 45×45 的 QLabel。
        Kind::DingTalk => {
            find_by_class_aid_suffix(uia, &root, "QPushButton", "navigator_identity_view")
        }
    }
    .ok_or(ACCOUNT_FAIL_CONTROL)?;
    if kind == Kind::WeChat
        && target
            .CurrentProcessId()
            .ok()
            .zip(root.CurrentProcessId().ok())
            .is_none_or(|(a, b)| a != b)
    {
        return Err(ACCOUNT_FAIL_WINDOW);
    }
    let account = target
        .CurrentName()
        .ok()
        .and_then(|s| parse_account_name(kind, &s.to_string()));
    if !want_avatar {
        return if account.is_some() {
            Ok(outcome(account, None))
        } else {
            Err(ACCOUNT_FAIL_EMPTY)
        };
    }
    // QQ 优先定位头像容器内的纯图像子元素，避开外层容器角落的状态图标；微信直接取 ContactHeadView。
    let avatar_rect = match kind {
        Kind::Qq => {
            let img_el = find_by_class(&target, "avatar-span").or_else(|| {
                let val = variant_i4(UIA_ImageControlTypeId.0);
                let cond = uia
                    .CreatePropertyCondition(UIA_ControlTypePropertyId, &val)
                    .ok()?;
                target.FindFirst(TreeScope_Descendants, &cond).ok()
            });
            img_el
                .and_then(|el| el.CurrentBoundingRectangle().ok())
                .filter(|r| (r.right - r.left) >= 18 && (r.bottom - r.top) >= 18)
                .or_else(|| target.CurrentBoundingRectangle().ok())
        }
        // 身份按钮本身是 175×67 的宽条，必须取其中的正方形头像标签。
        Kind::DingTalk => find_by_class_aid_suffix(uia, &root, "QLabel", "identity_avatar")
            .and_then(|el| el.CurrentBoundingRectangle().ok())
            .or_else(|| target.CurrentBoundingRectangle().ok()),
        _ => target.CurrentBoundingRectangle().ok(),
    };
    let avatar = avatar_rect.and_then(|br| capture_avatar_from_rect(hwnd, kind, br, allow_screen, false));
    if avatar.is_some() && kind == Kind::WeChat
        && (target.CurrentBoundingRectangle().ok() != avatar_rect
            || target
                .CurrentName()
                .ok()
                .and_then(|name| parse_account_name(kind, &name.to_string()))
                != account)
    {
        // 采样期间账号切换：丢弃本次头像，避免把旧账号头像留给新账号。
        return if account.is_some() {
            Ok(outcome(account, None))
        } else {
            Err(ACCOUNT_FAIL_WINDOW)
        };
    }
    if account.is_none() && avatar.is_none() {
        return Err(ACCOUNT_FAIL_EMPTY);
    }
    Ok(outcome(account, avatar))
}

unsafe fn find_by_str_prop(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    el: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
    value: &str,
) -> Option<windows::Win32::UI::Accessibility::IUIAutomationElement> {
    use windows::Win32::System::Variant::VariantClear;
    use windows::Win32::UI::Accessibility::TreeScope_Descendants;
    let mut val = variant_bstr(value);
    let cond = uia.CreatePropertyCondition(prop, &val);
    let _ = VariantClear(&mut val);
    cond.ok()
        .and_then(|c| el.FindFirst(TreeScope_Descendants, &c).ok())
}

// 钉钉的自动化 ID 带完整窗口路径前缀，只按类名 + ID 后缀定位导航身份与头像。
unsafe fn find_by_class_aid_suffix(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    el: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    class_name: &str,
    aid_suffix: &str,
) -> Option<windows::Win32::UI::Accessibility::IUIAutomationElement> {
    use windows::Win32::System::Variant::VariantClear;
    use windows::Win32::UI::Accessibility::{TreeScope_Descendants, UIA_ClassNamePropertyId};
    let mut val = variant_bstr(class_name);
    let cond = uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &val);
    let _ = VariantClear(&mut val);
    let all = cond
        .ok()
        .and_then(|c| el.FindAll(TreeScope_Descendants, &c).ok())?;
    let len = all.Length().ok()?.min(64);
    for idx in 0..len {
        let Ok(item) = all.GetElement(idx) else {
            continue;
        };
        if item
            .CurrentAutomationId()
            .is_ok_and(|id| id.to_string().ends_with(aid_suffix))
        {
            return Some(item);
        }
    }
    None
}

#[derive(Clone, Copy)]
struct ClickScope {
    host: HWND,
    pane: HWND,
    hwnd: HWND,
    pid: u32,
}

fn allow_post_click_release(
    cancel_active: bool,
    window_alive: bool,
    window_visible: bool,
    parent_unchanged: bool,
    still_active_embedded: bool,
) -> bool {
    cancel_active && window_alive && window_visible && parent_unchanged && still_active_embedded
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PostClickAction {
    cancel_mode: bool,
    button_up: bool,
    ok: bool,
}

fn decide_post_click_cleanup(
    cancel_active: bool,
    window_alive: bool,
    window_visible: bool,
    parent_unchanged: bool,
    still_active_embedded: bool,
) -> PostClickAction {
    if !window_alive {
        return PostClickAction {
            cancel_mode: false,
            button_up: false,
            ok: false,
        };
    }
    let ok = allow_post_click_release(
        cancel_active,
        window_alive,
        window_visible,
        parent_unchanged,
        still_active_embedded,
    );
    PostClickAction {
        cancel_mode: !parent_unchanged || !still_active_embedded || !window_visible,
        button_up: true,
        ok,
    }
}

// 向目标窗口异步投递客户区坐标点击（不移动用户物理鼠标指针），解决微信 4.x Qt UIA Invoke/Select 为空实现的问题。
unsafe fn post_client_click(
    target: HWND,
    br: windows::Win32::Foundation::RECT,
    cancel_gen: u64,
    scope: ClickScope,
) -> bool {
    if !focus_gen_active(cancel_gen)
        || br.right <= br.left
        || br.bottom <= br.top
        || IsWindow(target) == 0
        || IsWindowVisible(target) == 0
        || !is_active_embedded(scope.host, scope.pane, scope.hwnd, scope.pid)
    {
        return false;
    }
    let expected_parent = GetParent(target);
    let mut pt = POINT {
        x: (br.left + br.right) / 2,
        y: (br.top + br.bottom) / 2,
    };
    if ScreenToClient(target, &mut pt) == 0 {
        return false;
    }
    let mut cr = RECT::default();
    if GetClientRect(target, &mut cr) == 0
        || pt.x < 0
        || pt.y < 0
        || pt.x >= cr.right
        || pt.y >= cr.bottom
    {
        return false;
    }
    let lp = (((pt.y as u16) as usize) << 16 | (pt.x as u16) as usize) as isize;
    let mut pane_pt = POINT {
        x: (br.left + br.right) / 2,
        y: (br.top + br.bottom) / 2,
    };
    let recorded = if ScreenToClient(scope.pane, &mut pane_pt) != 0 {
        record_synth_click_at(
            scope.pane as usize,
            pane_pt.x,
            pane_pt.y,
            cancel_gen,
            GetTickCount64(),
        );
        Some((scope.pane as usize, pane_pt.x, pane_pt.y))
    } else {
        None
    };
    PostMessageW(target, WM_MOUSEMOVE, 0, lp);
    if PostMessageW(target, WM_LBUTTONDOWN, 1, lp) == 0 {
        if let Some((pane, x, y)) = recorded {
            clear_synth_click(pane, x, y, cancel_gen);
        }
        return false;
    }
    let slept_ok = sleep_until_cancel(25, cancel_gen);
    let cancel_active = slept_ok && focus_gen_active(cancel_gen);
    let window_alive = IsWindow(target) != 0;
    let window_visible = window_alive && IsWindowVisible(target) != 0;
    let parent_unchanged = window_alive && GetParent(target) == expected_parent;
    let still_active_embedded =
        window_alive && is_active_embedded(scope.host, scope.pane, scope.hwnd, scope.pid);
    let action = decide_post_click_cleanup(
        cancel_active,
        window_alive,
        window_visible,
        parent_unchanged,
        still_active_embedded,
    );
    if action.cancel_mode {
        PostMessageW(target, WM_CANCELMODE, 0, 0);
    }
    if action.button_up {
        PostMessageW(target, WM_LBUTTONUP, 0, lp);
    }
    if let Some((pane, x, y)) = recorded {
        clear_synth_click(pane, x, y, cancel_gen);
    }
    action.ok
}

// 微信 4.x 的 UIA Invoke/Select 对外返回 S_OK 却不切换会话，只能真实点击会话项。
// 这里走系统输入队列（SendInput），而不是投递合成的按键消息：按键状态、窗口捕获与激活
// 流程和用户亲手点击完全一致，Qt 会话列表不会残留“按住 / 拖动”状态（合成消息会导致
// 该账号的会话列表既不能滚动也点不动）。点击后把光标放回原处。
unsafe fn send_real_click(scope: ClickScope, kind: Kind, br: windows::Win32::Foundation::RECT, cancel_gen: u64) -> bool {
    if (kind == Kind::WeChat && !WECHAT_UNREAD_CLICK.load(Ordering::Relaxed))
        || !focus_gen_active(cancel_gen)
        || br.right <= br.left
        || br.bottom <= br.top
        || GetForegroundWindow() != scope.host
        || !is_active_embedded(scope.host, scope.pane, scope.hwnd, scope.pid)
    {
        return false;
    }
    let (x, y) = ((br.left + br.right) / 2, (br.top + br.bottom) / 2);
    // Alt+↓ 松键可能比到达目标慢一拍。用户正在拖动、按键或遮住目标时不能发送点击。
    let modifiers = || [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .iter().any(|&k| GetAsyncKeyState(k as i32) < 0);
    for _ in 0..8 {
        if !modifiers() {
            break;
        }
        if !sleep_until_cancel(20, cancel_gen) {
            return false;
        }
    }
    // Chromium 可同时有多个渲染子窗口，交给系统命中当前可见的那个。
    let initial_hit = WindowFromPoint(POINT { x, y });
    let ready = || {
        let hit = WindowFromPoint(POINT { x, y });
        !hit.is_null() && hit == initial_hit && IsWindowEnabled(hit) != 0
            && (hit == scope.hwnd || IsChild(scope.hwnd, hit) != 0)
            && is_active_embedded(scope.host, scope.pane, scope.hwnd, scope.pid)
            && GetForegroundWindow() == scope.host
            && !modifiers()
            && [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
                .iter().all(|&k| GetAsyncKeyState(k as i32) >= 0)
            && focus_gen_active(cancel_gen)
    };
    if !ready() {
        return false;
    }
    let mut saved = POINT::default();
    if GetCursorPos(&mut saved) == 0 || SetCursorPos(x, y) == 0 {
        return false;
    }
    let mouse = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [mouse(MOUSEEVENTF_LEFTDOWN), mouse(MOUSEEVENTF_LEFTUP)];
    let mut current = POINT::default();
    let sent = if ready() && GetCursorPos(&mut current) != 0 && current.x == x && current.y == y {
        SendInput(2, inputs.as_ptr(), size_of::<INPUT>() as i32)
    } else {
        0
    };
    // 仅在系统接收按下但未接收抬起时补发，不干扰用户自己的鼠标状态。
    if sent == 1 {
        SendInput(1, &inputs[1], size_of::<INPUT>() as i32);
    }
    // 允许客户端先消费输入，避免点击还在队列里时就把悬停位置移出会话列表。
    if sent != 0 {
        std::thread::sleep(Duration::from_millis(30));
    }
    // 光标仍停在点击点时才还原；用户此刻正在移动鼠标则不打扰。
    let mut now = POINT::default();
    if GetCursorPos(&mut now) != 0 && now.x == x && now.y == y {
        let _ = SetCursorPos(saved.x, saved.y);
    }
    // WM_PARENTNOTIFY 也可能由这次点击触发，投递后禁止再次点击同一位置。
    sent != 0
}

// QQ NT 可以同时保留多个 Chromium 渲染子窗。只给目标行下方可见的实际窗口投递。
unsafe fn qq_click_target(scope: ClickScope, br: windows::Win32::Foundation::RECT) -> Option<HWND> {
    if GetForegroundWindow() != scope.host || br.left >= br.right || br.top >= br.bottom {
        return None;
    }
    let hit = WindowFromPoint(POINT { x: (br.left + br.right) / 2, y: (br.top + br.bottom) / 2 });
    if hit.is_null() || IsWindowVisible(hit) == 0 || IsWindowEnabled(hit) == 0 {
        return None;
    }
    if hit == scope.hwnd { return Some(hit); }
    let mut class = [0; 64];
    let n = GetClassNameW(hit, class.as_mut_ptr(), class.len() as i32);
    (IsChild(scope.hwnd, hit) != 0
        && String::from_utf16_lossy(&class[..n as usize]) == "Chrome_RenderWidgetHostHWND")
        .then_some(hit)
}

unsafe fn activate_uia_element(
    scope: ClickScope,
    kind: Kind,
    el: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    cancel_gen: u64,
) -> bool {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern,
        IUIAutomationSelectionItemPattern, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId,
        UIA_SelectionItemPatternId,
    };
    if !focus_gen_active(cancel_gen)
        || !is_active_embedded(scope.host, scope.pane, scope.hwnd, scope.pid)
    {
        return false;
    }
    let sel = el
        .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        .ok();
    let is_selected = || {
        sel.as_ref()
            .and_then(|p| p.CurrentIsSelected().ok())
            .is_some_and(|b| b.as_bool())
    };
    if is_selected() {
        return true;
    }
    if !focus_gen_active(cancel_gen) {
        return false;
    }
    let invoked = el
        .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
        .ok()
        .is_some_and(|p| p.Invoke().is_ok());
    if invoked {
        if kind == Kind::WeChat {
            // 真实微信 4.x Qt 的 Invoke/Select 对外返回 S_OK 但不切换会话，校验未选中则改走客户区坐标点击。
            if sel.is_some() {
                if !sleep_until_cancel(45, cancel_gen) {
                    return false;
                }
                if is_selected() {
                    return true;
                }
                if let Some(ref p) = sel {
                    if !focus_gen_active(cancel_gen) {
                        return false;
                    }
                    let _ = p.Select();
                    if !sleep_until_cancel(45, cancel_gen) {
                        return false;
                    }
                    if is_selected() {
                        return true;
                    }
                }
                // UIA 调用在真实微信 4.x 上不生效：改走系统输入队列的真实点击。
                // 合成按键消息会让 Qt 会话列表残留按压 / 滚动状态，这里不再使用。
                if let Ok(br) = el.CurrentBoundingRectangle() {
                    return send_real_click(scope, kind, br, cancel_gen);
                }
            }
            return true;
        }
        return true;
    }
    if let Some(ref p) = sel {
        if !focus_gen_active(cancel_gen) {
            return false;
        }
        if p.Select().is_ok() {
            if !sleep_until_cancel(45, cancel_gen) {
                return false;
            }
            if is_selected() {
                return true;
            }
        }
    }
    if !focus_gen_active(cancel_gen) {
        return false;
    }
    // 微信（UIA 不可用或未生效时）用系统输入队列的真实点击；其它客户端保留坐标点击消息。
    if let Ok(br) = el.CurrentBoundingRectangle() {
        if kind == Kind::WeChat {
            if send_real_click(scope, kind, br, cancel_gen) {
                return true;
            }
        } else if let Some(click_target) = qq_click_target(scope, br) {
            if post_client_click(click_target, br, cancel_gen, scope) {
                return true;
            }
        }
    }
    if !focus_gen_active(cancel_gen) {
        return false;
    }
    el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
        .ok()
        .is_some_and(|p| p.DoDefaultAction().is_ok())
}

unsafe fn is_active_embedded(host: HWND, pane: HWND, hwnd: HWND, pid: u32) -> bool {
    let mut cur_pid = 0;
    if GetWindowThreadProcessId(hwnd, &mut cur_pid) == 0
        || cur_pid != pid
        || IsHungAppWindow(hwnd) != 0
        || GetParent(hwnd) != pane
        || GetParent(pane) != host
        || IsWindowVisible(host) == 0
        || IsIconic(host) != 0
        || IsWindowVisible(pane) == 0
    {
        return false;
    }
    let mut r = RECT::default();
    if GetClientRect(pane, &mut r) == 0 || r.right <= 2 || r.bottom <= 2 {
        return false;
    }
    let mut pt = POINT {
        x: r.right / 2,
        y: r.bottom / 2,
    };
    ClientToScreen(pane, &mut pt) != 0
        && ScreenToClient(host, &mut pt) != 0
        && ChildWindowFromPointEx(host, pt, CWP_SKIPINVISIBLE) == pane
}

fn pack_screen_point(x: i32, y: i32) -> isize {
    (((y as i16 as u16) as usize) << 16 | (x as i16 as u16) as usize) as isize
}

fn pack_size(w: i32, h: i32) -> isize {
    (((h.clamp(0, u16::MAX as i32) as u16) as usize) << 16
        | (w.clamp(0, u16::MAX as i32) as u16) as usize) as isize
}

fn is_wechat_chat_tab_name(name: &str) -> bool {
    let t = name.trim().to_ascii_lowercase();
    ["微信", "聊天", "chats", "wechat"].iter().any(|prefix| {
        let Some(suffix) = t.strip_prefix(*prefix) else { return false };
        let suffix = suffix.trim();
        if suffix.is_empty() {
            return true;
        }
        let count = suffix.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
            .or_else(|| suffix.strip_prefix('（').and_then(|s| s.strip_suffix('）')))
            .unwrap_or(suffix).trim();
        let digits = count.strip_suffix('+').unwrap_or(count);
        !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
    })
}

unsafe fn wechat_table_has_session_cells(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    table: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> bool {
    let Ok(walker) = uia.ControlViewWalker() else {
        return false;
    };
    let mut cur = walker.GetFirstChildElement(table).ok();
    let mut checked = 0usize;
    while let Some(el) = cur {
        if checked >= 12 {
            break;
        }
        checked += 1;
        if el
            .CurrentClassName()
            .is_ok_and(|s| s.to_string() == "mmui::ChatSessionCell")
        {
            return true;
        }
        cur = walker.GetNextSiblingElement(&el).ok();
    }
    false
}

unsafe fn ensure_wechat_session_list(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    root: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    scope: ClickScope,
    cancel_gen: u64,
) -> Option<windows::Win32::UI::Accessibility::IUIAutomationElement> {
    let hwnd = scope.hwnd;
    use windows::Win32::System::Variant::VariantClear;
    use windows::Win32::UI::Accessibility::{
        TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_ClassNamePropertyId,
    };
    if !focus_gen_active(cancel_gen) {
        return None;
    }
    let has_valid_rect = |el: &windows::Win32::UI::Accessibility::IUIAutomationElement| {
        el.CurrentBoundingRectangle()
            .is_ok_and(|r| r.right > r.left && r.bottom > r.top)
    };
    let find_list = || {
        if !focus_gen_active(cancel_gen) {
            return None;
        }
        if let Some(list) =
            find_by_str_prop(uia, root, UIA_AutomationIdPropertyId, "session_list")
                .filter(&has_valid_rect)
        {
            return Some(list);
        }
        // 回退匹配 mmui::XTableView 时必须校验子项为 ChatSessionCell，避免误命中「发现」「通讯录」页的列表。
        let mut val = variant_bstr("mmui::XTableView");
        let cond = uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &val);
        let _ = VariantClear(&mut val);
        let all = cond
            .ok()
            .and_then(|c| root.FindAll(TreeScope_Descendants, &c).ok())?;
        let len = all.Length().unwrap_or(0).min(8);
        for idx in 0..len {
            if !focus_gen_active(cancel_gen) {
                return None;
            }
            let Ok(table) = all.GetElement(idx) else {
                continue;
            };
            if has_valid_rect(&table) && wechat_table_has_session_cells(uia, &table) {
                return Some(table);
            }
        }
        None
    };
    if let Some(list) = find_list() {
        return Some(list);
    }
    if !focus_gen_active(cancel_gen) {
        return None;
    }
    // 当前可能停在发现/通讯录/收藏等非消息页，先点左侧「微信/聊天」导航项切回会话列表。
    let mut wr = RECT::default();
    if GetWindowRect(hwnd, &mut wr) == 0 {
        return None;
    }
    let max_x = wr.left + (100 * GetDpiForWindow(hwnd).clamp(96, 480) as i32 + 48) / 96;
    let mut val = variant_bstr("mmui::XTabBarItem");
    let cond = uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &val);
    let _ = VariantClear(&mut val);
    let click_and_wait = |btn: &windows::Win32::UI::Accessibility::IUIAutomationElement| {
        if !focus_gen_active(cancel_gen) {
            return None;
        }
        // 切回消息页同样只使用 UIA 动作，避免合成点击打乱 Qt 会话列表的输入状态。
        activate_uia_element(scope, Kind::WeChat, btn, cancel_gen);
        // 热态切页约 80ms，从离屏恢复略慢；按 40ms 步进轮询至多 320ms 等待 session_list 就绪。
        for _ in 0..8 {
            if !sleep_until_cancel(40, cancel_gen) {
                return None;
            }
            if let Some(list) = find_list() {
                return Some(list);
            }
        }
        None
    };
    if let Ok(all) = cond
        .ok()
        .and_then(|c| root.FindAll(TreeScope_Descendants, &c).ok())
        .ok_or(())
    {
        let len = all.Length().unwrap_or(0).min(12);
        for idx in 0..len {
            if !focus_gen_active(cancel_gen) {
                return None;
            }
            let Ok(btn) = all.GetElement(idx) else {
                continue;
            };
            let Ok(br) = btn.CurrentBoundingRectangle() else {
                continue;
            };
            if br.right <= br.left || br.bottom <= br.top || br.left >= max_x {
                continue;
            }
            let name = btn.CurrentName().map(|s| s.to_string()).unwrap_or_default();
            if is_wechat_chat_tab_name(&name) {
                return click_and_wait(&btn);
            }
        }
    }
    None
}

unsafe fn uia_is_selected(el: &windows::Win32::UI::Accessibility::IUIAutomationElement) -> bool {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationSelectionItemPattern, UIA_SelectionItemPatternId,
    };
    el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        .ok()
        .and_then(|p| p.CurrentIsSelected().ok())
        .is_some_and(|b| b.as_bool())
}

unsafe fn focus_wechat_unread(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    scope: ClickScope,
    after_current: bool,
    last_pos: Option<usize>,
    templates: &mut Option<badge::Templates>,
    cancel_gen: u64,
) -> Option<usize> {
    let hwnd = scope.hwnd;
    if !focus_gen_active(cancel_gen) {
        return None;
    }
    let Ok(root) = uia.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd)) else {
        return None;
    };
    let Some(list) = ensure_wechat_session_list(uia, &root, scope, cancel_gen) else {
        return None;
    };
    let Ok(list_rect) = list.CurrentBoundingRectangle() else {
        return None;
    };
    let Ok(walker) = uia.ControlViewWalker() else {
        return None;
    };
    let mut items = Vec::new();
    let mut cur = walker.GetFirstChildElement(&list).ok();
    while let Some(el) = cur {
        if !focus_gen_active(cancel_gen) {
            return None;
        }
        if items.len() >= 40 {
            break;
        }
        if let Ok(br) = el.CurrentBoundingRectangle() {
            if br.right > br.left
                && br.bottom > br.top
                && br.bottom > list_rect.top
                && br.top < list_rect.bottom
            {
                items.push((br.top, br, el.clone()));
            }
        }
        cur = walker.GetNextSiblingElement(&el).ok();
    }
    items.sort_by_key(|(top, _, _)| *top);

    let start_pos = if after_current {
        items
            .iter()
            .position(|(_, _, el)| uia_is_selected(el))
            .or(last_pos)
            .map(|p| p + 1)
            .unwrap_or(0)
    } else {
        0
    };

    let mut fallback_els = Vec::new();
    let mut fallback_pos = Vec::new();
    let mut fallback_rects = Vec::new();
    for (pos, (_, br, el)) in items.into_iter().enumerate().skip(start_pos) {
        if !focus_gen_active(cancel_gen) {
            return None;
        }
        let name = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        match wechat_cell_status(&name) {
            WeChatCellStatus::Muted => continue,
            WeChatCellStatus::NormalUnread => {
                return activate_uia_element(scope, Kind::WeChat, &el, cancel_gen).then_some(pos);
            }
            WeChatCellStatus::NormalRead => {
                let mut tl = POINT {
                    x: br.left,
                    y: br.top,
                };
                let mut rb = POINT {
                    x: br.right,
                    y: br.bottom,
                };
                if ScreenToClient(hwnd, &mut tl) != 0 && ScreenToClient(hwnd, &mut rb) != 0 {
                    fallback_els.push(el);
                    fallback_pos.push(pos);
                    fallback_rects.push((tl.x, tl.y, rb.x, rb.y));
                }
            }
        }
    }
    if fallback_rects.is_empty() || !focus_gen_active(cancel_gen) {
        return None;
    }
    let tmpl = templates.get_or_insert_with(|| badge::Templates::build());
    let idx = badge::find_wechat_badge_row(hwnd, &fallback_rects, tmpl)?;
    if !focus_gen_active(cancel_gen) {
        return None;
    }
    activate_uia_element(scope, Kind::WeChat, &fallback_els[idx], cancel_gen)
        .then_some(fallback_pos[idx])
}

unsafe fn find_qq_session_list(
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    scope: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    cancel_gen: u64,
) -> Option<windows::Win32::UI::Accessibility::IUIAutomationElement> {
    let mut q = VecDeque::new();
    q.push_back(scope.clone());
    let mut visited = 0usize;
    while let Some(cur) = q.pop_front() {
        if !focus_gen_active(cancel_gen) || visited >= 2000 {
            break;
        }
        visited += 1;
        if let Ok(cls) = cur.CurrentClassName() {
            let s = cls.to_string();
            if class_has_token(&s, "recent-contact-list")
                && cur
                    .CurrentBoundingRectangle()
                    .is_ok_and(|r| r.right > r.left && r.bottom > r.top)
            {
                return Some(cur);
            }
            if class_has_token(&s, "ml-list") || class_has_token(&s, "chat-msg-area") {
                continue;
            }
        }
        let mut child = walker.GetFirstChildElement(&cur).ok();
        while let Some(ch) = child {
            if !focus_gen_active(cancel_gen) {
                return None;
            }
            q.push_back(ch.clone());
            child = walker.GetNextSiblingElement(&ch).ok();
        }
    }
    None
}

unsafe fn switch_qq_to_messages_tab(
    click_scope: ClickScope,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    scope: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    cancel_gen: u64,
) -> bool {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTogglePattern, ToggleState_On, UIA_ButtonControlTypeId, UIA_TogglePatternId,
    };
    let mut q = VecDeque::new();
    q.push_back(scope.clone());
    let mut visited = 0usize;
    while let Some(cur) = q.pop_front() {
        if !focus_gen_active(cancel_gen) || visited >= 1200 {
            break;
        }
        visited += 1;
        let is_btn = cur
            .CurrentControlType()
            .is_ok_and(|t| t == UIA_ButtonControlTypeId);
        if is_btn {
            let cls = cur
                .CurrentClassName()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let name = cur.CurrentName().map(|s| s.to_string()).unwrap_or_default();
            if class_has_token(&cls, "nav-item")
                && (name.contains("消息") || name.to_ascii_lowercase().contains("message"))
            {
                if !focus_gen_active(cancel_gen) {
                    return false;
                }
                if let Ok(tp) =
                    cur.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                {
                    if tp.CurrentToggleState().ok() != Some(ToggleState_On) && tp.Toggle().is_ok() {
                        return true;
                    }
                }
                return activate_uia_element(click_scope, Kind::Qq, &cur, cancel_gen);
            }
        }
        let mut child = walker.GetFirstChildElement(&cur).ok();
        while let Some(ch) = child {
            if !focus_gen_active(cancel_gen) {
                return false;
            }
            q.push_back(ch.clone());
            child = walker.GetNextSiblingElement(&ch).ok();
        }
    }
    false
}

unsafe fn qq_contact_item_unread(
    raw: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    item: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    cancel_gen: u64,
) -> bool {
    let mut q = VecDeque::new();
    q.push_back(item.clone());
    let (mut visited, mut has_red, mut has_grey, mut has_label, mut has_no_disturb) =
        (0usize, false, false, false, false);
    while let Some(cur) = q.pop_front() {
        if !focus_gen_active(cancel_gen) {
            return false;
        }
        if visited >= 80 {
            break;
        }
        visited += 1;
        let cls = cur
            .CurrentClassName()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let name = cur.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        if class_has_token(&cls, "q-badge__grey") || class_has_token(&cls, "q-badge__gray") {
            has_grey = true;
        } else if class_has_token(&cls, "q-badge__red") || class_has_token(&cls, "red-dot") {
            has_red = true;
        }
        if qq_muted_marker(&cls, &name) {
            has_no_disturb = true;
        }
        if parse_unread_label(&name) {
            has_label = true;
        }
        let mut child = raw.GetFirstChildElement(&cur).ok();
        while let Some(ch) = child {
            if !focus_gen_active(cancel_gen) {
                return false;
            }
            q.push_back(ch.clone());
            child = raw.GetNextSiblingElement(&ch).ok();
        }
    }
    qq_item_is_normal_unread(has_red, has_grey, has_label, has_no_disturb)
}

unsafe fn focus_qq_unread(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    click_scope: ClickScope,
    after_current: bool,
    last_pos: Option<usize>,
    cancel_gen: u64,
) -> Option<usize> {
    let hwnd = click_scope.hwnd;
    use windows::Win32::UI::Accessibility::UIA_AutomationIdPropertyId;
    if !focus_gen_active(cancel_gen) {
        return None;
    }
    let Ok(root) = uia.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd)) else {
        return None;
    };
    let scope =
        find_by_str_prop(uia, &root, UIA_AutomationIdPropertyId, "RootWebArea").unwrap_or(root);
    let Ok(walker) = uia.ControlViewWalker() else {
        return None;
    };
    let Ok(raw) = uia.RawViewWalker() else {
        return None;
    };
    let list = match find_qq_session_list(&walker, &scope, cancel_gen) {
        Some(el) => el,
        None => {
            if !switch_qq_to_messages_tab(click_scope, &walker, &scope, cancel_gen) {
                return None;
            }
            if !sleep_until_cancel(120, cancel_gen) {
                return None;
            }
            let Some(el) = find_qq_session_list(&walker, &scope, cancel_gen) else {
                return None;
            };
            el
        }
    };
    let Ok(list_rect) = list.CurrentBoundingRectangle() else {
        return None;
    };
    let mut items = Vec::new();
    let mut q = VecDeque::new();
    q.push_back(list);
    let mut visited = 0usize;
    while let Some(cur) = q.pop_front() {
        if !focus_gen_active(cancel_gen) {
            return None;
        }
        if visited >= 400 || items.len() >= 40 {
            break;
        }
        visited += 1;
        let cls = cur
            .CurrentClassName()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if class_has_token(&cls, "recent-contact-item") {
            if let Ok(br) = cur.CurrentBoundingRectangle() {
                if br.right > br.left
                    && br.bottom > br.top
                    && br.bottom > list_rect.top
                    && br.top < list_rect.bottom
                {
                    items.push((br.top, cls, cur));
                }
            }
            continue;
        }
        let mut child = walker.GetFirstChildElement(&cur).ok();
        while let Some(ch) = child {
            q.push_back(ch.clone());
            child = walker.GetNextSiblingElement(&ch).ok();
        }
    }
    items.sort_by_key(|(top, _, _)| *top);
    let start_pos = if after_current {
        items
            .iter()
            .position(|(_, cls, _)| class_has_token(cls, "recent-contact-item--selected"))
            .or(last_pos)
            .map(|p| p + 1)
            .unwrap_or(0)
    } else {
        0
    };
    for (pos, (_, cls, item)) in items.into_iter().enumerate().skip(start_pos) {
        if !focus_gen_active(cancel_gen) {
            return None;
        }
        if qq_contact_item_unread(&raw, &item, cancel_gen) {
            if class_has_token(&cls, "recent-contact-item--selected") {
                return (!after_current).then_some(pos);
            }
            if activate_uia_element(click_scope, Kind::Qq, &item, cancel_gen) {
                if !sleep_until_cancel(60, cancel_gen) {
                    return Some(pos);
                }
                let selected_now = item
                    .CurrentClassName()
                    .map(|s| class_has_token(&s.to_string(), "recent-contact-item--selected"))
                    .unwrap_or(true);
                if !selected_now && focus_gen_active(cancel_gen)
                    && qq_contact_item_unread(&raw, &item, cancel_gen)
                {
                    if let Ok(br) = item.CurrentBoundingRectangle() {
                        if let Some(target) = qq_click_target(click_scope, br) {
                            post_client_click(target, br, cancel_gen, click_scope);
                        }
                    }
                }
                return Some(pos);
            }
            return None;
        }
    }
    None
}

// 润工作用辅助功能测量实际列表行，钉钉只检查前台可见列表。均需在点击前复核红色数字。
type RowRect = msaa::RowRect;

fn dingtalk_rows(width: i32, height: i32, dpi: i32) -> Vec<RowRect> {
    let px = |n: i32| (n * dpi + 48) / 96;
    let (left, right) = (px(144), px(384));
    if width < right { return Vec::new(); }
    (0..48).map(|i| (left, px(92 + i*60), right, px(152 + i*60)))
        .take_while(|r| r.3 <= height).collect()
}

#[test]
fn dingtalk_requires_full_rows_and_scales_from_origin() {
    assert!(dingtalk_rows(479, 900, 120).is_empty());
    assert_eq!(dingtalk_rows(1200, 190, 120), [(180,115,480,190)]);
    assert_eq!(dingtalk_rows(1200, 940, 96).len(), 14);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelJump {
    Confirmed(usize),
    Dispatched,
}

unsafe fn focus_pixel_unread(
    scope: ClickScope,
    kind: Kind,
    after_current: bool,
    last_pos: Option<usize>,
    templates: &mut Option<badge::Templates>,
    cancel_gen: u64,
) -> Option<PixelJump> {
    let hwnd = scope.hwnd;
    let dpi = GetDpiForWindow(hwnd).clamp(96, 480) as i32;
    let px = |n: i32| (n * dpi + 48) / 96;
    let ready = || focus_gen_active(cancel_gen)
        && GetForegroundWindow() == scope.host && GetDpiForWindow(hwnd) as i32 == dpi
        && is_active_embedded(scope.host, scope.pane, hwnd, scope.pid);
    let measure = || -> Option<(badge::Badge, Vec<RowRect>)> {
        if !ready() { return None; }
        if kind == Kind::Feishu {
            return msaa::unread_session_rows(hwnd);
        }
        let mut rect = RECT::default();
        if kind != Kind::DingTalk || GetClientRect(hwnd, &mut rect) == 0 { return None; }
        Some((badge::Badge::None, dingtalk_rows(rect.right, rect.bottom, dpi)))
    };
    let (before, rows) = measure()?;
    let (offsets, click) = match kind {
        Kind::Feishu => ((34, 6, 62, 28), (85, 22)),
        Kind::DingTalk => ((-52, 20, -6, 52), (72, 30)),
        _ => return None,
    };
    let start = if after_current { last_pos.map_or(0, |n| n + 1) } else { 0 };
    let tmpl = templates.get_or_insert_with(|| badge::Templates::build());
    let idx = start + badge::find_row_badge(hwnd, kind, rows.get(start..)?, offsets, tmpl)?;
    let row = rows[idx];
    let mut origin = POINT::default();
    if ClientToScreen(hwnd, &mut origin) == 0 { return None; }
    let (now, fresh) = measure()?;
    if now != before || fresh.get(idx) != Some(&row) || !ready()
        || badge::find_row_badge(hwnd, kind, &[row], offsets, tmpl) != Some(0)
    {
        return None;
    }
    let mut point = POINT { x: row.0 + px(click.0), y: row.1 + px(click.1) };
    if point.x >= row.2 || point.y >= row.3 || ClientToScreen(hwnd, &mut point) == 0
        || point.x != origin.x + row.0 + px(click.0) || point.y != origin.y + row.1 + px(click.1)
        || !ready()
    {
        return None;
    }
    let br = windows::Win32::Foundation::RECT {
        left: point.x - 2, top: point.y - 2, right: point.x + 2, bottom: point.y + 2,
    };
    if !send_real_click(scope, kind, br, cancel_gen) { return None; }
    // 只确认观察得到的变化。收到点击后不重试，避免重排时误开下一条。
    for delay in [90, 150, 250] {
        std::thread::sleep(Duration::from_millis(delay));
        if GetForegroundWindow() != scope.host
            || !is_active_embedded(scope.host, scope.pane, hwnd, scope.pid) { break; }
        if kind == Kind::Feishu {
            let next = msaa::current_unread(hwnd);
            if next == Some(badge::Badge::None)
                || matches!((before, next), (badge::Badge::Count(n), Some(badge::Badge::Count(m))) if m < n)
            {
                return Some(PixelJump::Confirmed(idx));
            }
        }
        if badge::visible_row_cleared(hwnd, row, offsets, tmpl) {
            return Some(PixelJump::Confirmed(idx));
        }
    }
    Some(PixelJump::Dispatched)
}

unsafe fn focus_unread_with_retry(
    uia: Option<&windows::Win32::UI::Accessibility::IUIAutomation>,
    host: HWND,
    pane: HWND,
    hwnd: HWND,
    pid: u32,
    kind: Kind,
    after_current: bool,
    last_pos: Option<usize>,
    templates: &mut Option<badge::Templates>,
    cancel_gen: u64,
) -> Option<Option<usize>> {
    // 关闭微信直达时也禁止 UIA Invoke/Select 及导航切页，保留跨账号切换。
    if kind == Kind::WeChat && !WECHAT_UNREAD_CLICK.load(Ordering::Relaxed) {
        return None;
    }
    let delays: &[u64] = if after_current {
        &[30]
    } else {
        &[100, 180, 260]
    };
    for &delay_ms in delays {
        if !sleep_until_cancel(delay_ms, cancel_gen) {
            return Some(None); // 已被用户点击对话或新切号取消，立即中止
        }
        // 首次从托盘、最小化或后台停靠状态恢复时，等容器就位再查找。
        // 用户切号、隐藏或退出会改变 cancel_gen，旧任务不得重新激活窗口。
        for _ in 0..12 {
            if is_active_embedded(host, pane, hwnd, pid) { break; }
            if !sleep_until_cancel(30, cancel_gen) { return Some(None); }
        }
        let foreground = GetForegroundWindow();
        if !is_active_embedded(host, pane, hwnd, pid)
            || (!foreground.is_null() && foreground != host) || !focus_gen_active(cancel_gen)
        {
            return Some(None);
        }
        let scope = ClickScope {
            host,
            pane,
            hwnd,
            pid,
        };
        let found = match kind {
            Kind::WeChat => {
                focus_wechat_unread(uia?, scope, after_current, last_pos, templates, cancel_gen)
            }
            Kind::Qq => focus_qq_unread(uia?, scope, after_current, last_pos, cancel_gen),
            Kind::Feishu | Kind::DingTalk => {
                match focus_pixel_unread(scope, kind, after_current, last_pos, templates, cancel_gen) {
                    Some(PixelJump::Confirmed(pos)) => Some(pos),
                    Some(PixelJump::Dispatched) => return Some(None),
                    None => None,
                }
            }
        };
        if let Some(pos) = found {
            return Some(Some(pos));
        }
        if !focus_gen_active(cancel_gen) {
            return Some(None);
        }
    }
    None
}

pub fn account_worker(host: HWND) -> (SyncSender<UiaRequest>, Receiver<AccountResult>) {
    let owner = host as usize;
    let (tx, rx) = mpsc::sync_channel::<UiaRequest>(32);
    let (out_tx, out_rx) = mpsc::channel::<AccountResult>();
    std::thread::spawn(move || unsafe {
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        };
        use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let uia =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
        let mut templates: Option<badge::Templates> = None;
        let mut last_focused: std::collections::HashMap<(usize, u64), usize> =
            std::collections::HashMap::new();
        // 窗口重新接入时丢弃旧的 COM 节点和清零确认状态。接口指针只在本线程使用。
        let mut msaa_readers: std::collections::HashMap<(usize, u64), msaa::Reader> =
            std::collections::HashMap::new();
        while let Ok(job) = rx.recv() {
            match job {
                UiaRequest::ProbeAccount {
                    id,
                    avatar_at,
                    allow_screen,
                    hwnd,
                    pid,
                    kind,
                    want_account,
                    account_attempt,
                } => {
                    let send = |result: AccountResult| {
                        if out_tx.send(result).is_ok() {
                            PostMessageW(owner as _, ACCOUNT_READY, 0, 0);
                        }
                    };
                    let fail = |reason: &'static str| AccountResult {
                        id,
                        avatar_at,
                        hwnd,
                        pid,
                        account: None,
                        account_aliases: Vec::new(),
                        avatar: None,
                        account_attempt,
                        failure: (want_account || avatar_at.is_some()).then_some(reason),
                    };
                    let hwnd_ptr = hwnd as HWND;
                    let mut cur_pid = 0;
                    if GetWindowThreadProcessId(hwnd_ptr, &mut cur_pid) == 0
                        || cur_pid != pid
                        || IsHungAppWindow(hwnd_ptr) != 0
                    {
                        send(fail(ACCOUNT_FAIL_WINDOW));
                        continue;
                    }
                    let mut outcome = probe_account(
                        uia.as_ref(),
                        hwnd_ptr,
                        pid,
                        kind,
                        avatar_at.is_some(),
                        allow_screen,
                    );
                    // QQ 的账号识别与取头像相互独立。没有 UIA 节点也能显示头像，
                    // 但像素不能作为账号键，保留识别失败原因和已有的账号信息。
                    if kind == Kind::Qq && avatar_at.is_some()
                        && !outcome.as_ref().is_ok_and(|r| r.avatar.is_some())
                        && GetWindowThreadProcessId(hwnd_ptr, &mut cur_pid) != 0 && cur_pid == pid
                    {
                        if let Some(avatar) = qq_topbar_avatar(hwnd_ptr, allow_screen) {
                            let mut data = outcome.unwrap_or_else(|reason| ProbeOutcome {
                                account: None, account_aliases: Vec::new(),
                                avatar: None, failure: Some(reason),
                            });
                            data.avatar = Some(avatar);
                            outcome = Ok(data);
                        }
                    }
                    match outcome {
                        Ok(outcome) => {
                            let failure = if want_account && outcome.account.is_none() {
                                Some(outcome.failure.unwrap_or(ACCOUNT_FAIL_EMPTY))
                            } else {
                                None
                            };
                            send(AccountResult {
                                id,
                                avatar_at,
                                hwnd,
                                pid,
                                account: outcome.account,
                                account_aliases: outcome.account_aliases,
                                avatar: outcome.avatar,
                                account_attempt,
                                failure,
                            });
                        }
                        Err(reason) => send(fail(reason)),
                    }
                }
                UiaRequest::FocusUnread {
                    hwnd,
                    pid,
                    generation,
                    cancel_gen,
                    kind,
                    pane,
                    after_current,
                } => {
                    if !focus_gen_active(cancel_gen) {
                        continue;
                    }
                    let prev = last_focused.get(&(hwnd, generation)).copied();
                    match focus_unread_with_retry(
                        uia.as_ref(),
                        owner as HWND,
                        pane as HWND,
                        hwnd as HWND,
                        pid,
                        kind,
                        after_current,
                        prev,
                        &mut templates,
                        cancel_gen,
                    ) {
                        Some(Some(pos)) => {
                            last_focused.insert((hwnd, generation), pos);
                        }
                        Some(None) => {}
                        None => {
                            last_focused.remove(&(hwnd, generation));
                            if after_current && focus_gen_active(cancel_gen) {
                                PostMessageW(owner as _, NEXT_UNREAD_MISS, hwnd, generation as isize);
                            }
                        }
                    }
                }
                UiaRequest::FeishuUnread {
                    hwnd,
                    pid,
                    generation,
                    pane,
                } => {
                    let mut cur_pid = 0;
                    msaa_readers.retain(|&(h, gen), _| {
                        if h == hwnd { gen == generation } else { IsWindow(h as HWND) != 0 }
                    });
                    if GetWindowThreadProcessId(hwnd as HWND, &mut cur_pid) == 0
                        || cur_pid != pid
                        || GetParent(hwnd as HWND) as usize != pane
                    {
                        msaa_readers.remove(&(hwnd, generation));
                        continue;
                    }
                    let reader = msaa_readers
                        .entry((hwnd, generation))
                        .or_insert_with(|| msaa::Reader::new(hwnd));
                    // 读不到（接口未开放或页面切换）时不投递，宿主保留上一次未读结果。
                    if let Some(badge) = reader.read() {
                        badge::deliver(badge::SampleResult {
                            kind: Kind::Feishu,
                            hwnd,
                            pid,
                            pane,
                            generation,
                            badge,
                            accessibility: true,
                        });
                    }
                }
            }
        }
        if init {
            CoUninitialize();
        }
    });
    (tx, out_rx)
}

#[test]
fn account_name_parsing_and_platform_isolation() {
    assert_eq!(
        parse_account_name(Kind::WeChat, "Alice").as_deref(),
        Some("wechat:account:Alice")
    );
    assert_eq!(
        parse_account_name(Kind::Qq, "Alice的头像").as_deref(),
        Some("qq:account:Alice")
    );
    assert_eq!(
        parse_account_name(Kind::Qq, "Carol的个人头像").as_deref(),
        Some("qq:account:Carol")
    );
    assert_eq!(
        parse_account_name(Kind::Qq, "Bob avatar").as_deref(),
        Some("qq:account:Bob")
    );
    assert_ne!(
        parse_account_name(Kind::WeChat, "Alice"),
        parse_account_name(Kind::Qq, "Alice的头像")
    );
    assert_eq!(parse_account_name(Kind::WeChat, "   "), None);
    assert_eq!(parse_account_name(Kind::Qq, "的头像"), None);
}

#[test]
fn avatar_circle_extraction_fills_wechat_and_excludes_qq_status() {
    let (w, h) = (80usize, 80usize);
    // 1) 模拟微信 36x36 正方形头像 + 2px 导航栏底色 padding (38,37,37) + 4px 圆角
    let mut wx_buf = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) * 4;
            wx_buf[p] = 38;
            wx_buf[p + 1] = 37;
            wx_buf[p + 2] = 37;
            wx_buf[p + 3] = 255;
        }
    }
    for y in 14..50 {
        for x in 14..50 {
            let (lx, ly) = (x - 14, y - 14);
            let corner = (lx < 3 || lx >= 33) && (ly < 3 || ly >= 33);
            if !corner {
                let p = (y * w + x) * 4;
                wx_buf[p] = (80 + lx * 4) as u8;
                wx_buf[p + 1] = (140 + ly * 2) as u8;
                wx_buf[p + 2] = 220;
            }
        }
    }
    // 传入带 2px 外边距的 40x40 按钮矩形 (12..52)
    let wx_out = extract_avatar(&wx_buf, w, h, 12, 12, 40, 40, Kind::WeChat)
        .expect("wechat avatar should extract").circle(80);
    // 检查内切圆边缘（r=37）不含导航栏灰底
    let mut nav_leaks = 0;
    for deg in (0..360).step_by(10) {
        let rad = (deg as f32).to_radians();
        let x = (40.0 + 36.5 * rad.cos()).round() as usize;
        let y = (40.0 + 36.5 * rad.sin()).round() as usize;
        let p = (y * 80 + x) * 4;
        if wx_out[p + 2] < 120 {
            nav_leaks += 1;
        }
    }
    assert_eq!(nav_leaks, 0, "wechat circular fill leaked nav background");

    // 2) 模拟 QQ 36x36 圆形头像（蓝紫渐变）+ 右下角纯亮绿在线状态点 (B=0,G=255,R=0)
    let mut qq_buf = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) * 4;
            qq_buf[p] = 30;
            qq_buf[p + 1] = 30;
            qq_buf[p + 2] = 30;
            qq_buf[p + 3] = 255;
        }
    }
    for y in 12..48 {
        for x in 12..48 {
            let (lx, ly) = (x as f32 - 12.0, y as f32 - 12.0);
            let p = (y * w + x) * 4;
            if (lx - 18.0).hypot(ly - 18.0) <= 17.5 {
                qq_buf[p] = 220;
                qq_buf[p + 1] = (40.0 + ly * 2.0) as u8;
                qq_buf[p + 2] = (120.0 + lx * 2.0) as u8;
            }
            // 右下角状态圆点：中心在 (30.5, 30.5) ≈ 85%，半径 4.2px
            if (lx - 30.5).hypot(ly - 30.5) <= 4.2 {
                qq_buf[p] = 0;
                qq_buf[p + 1] = 255;
                qq_buf[p + 2] = 0;
            }
        }
    }
    let qq_out = extract_avatar(&qq_buf, w, h, 12, 12, 36, 36, Kind::Qq)
        .expect("qq avatar should extract").circle(80);
    let green_status_pixels = qq_out
        .chunks_exact(4)
        .filter(|px| px[3] > 200 && px[1] > 200 && px[0] < 80 && px[2] < 80)
        .count();
    assert_eq!(green_status_pixels, 0, "qq status dot leaked into avatar");

    // 3) 模拟实机 QQ NT 顶栏 24x24 头像 + (15..25, 15..25) 10x10 右下角在线状态圆点
    let (w24, h24) = (104usize, 48usize);
    let mut qq24 = vec![0u8; w24 * h24 * 4];
    for y in 0..h24 {
        for x in 0..w24 {
            let p = (y * w24 + x) * 4;
            qq24[p] = 4;
            qq24[p + 1] = 4;
            qq24[p + 2] = 4;
            qq24[p + 3] = 255;
        }
    }
    for y in 8..32 {
        for x in 68..92 {
            let (lx, ly) = ((x - 68) as f32, (y - 8) as f32);
            let p = (y * w24 + x) * 4;
            if (lx - 12.0).hypot(ly - 12.0) <= 11.5 {
                qq24[p] = 210;
                qq24[p + 1] = (50.0 + ly * 3.0) as u8;
                qq24[p + 2] = (110.0 + lx * 3.0) as u8;
            }
            if (lx - 20.0).hypot(ly - 20.0) <= 5.0 {
                qq24[p] = 0;
                qq24[p + 1] = 255;
                qq24[p + 2] = 0;
            }
        }
    }
    assert!(qq_topbar_shape(&qq24, w24, 68, 8, 24));
    assert!(!qq_topbar_shape(&qq24, w24, 60, 8, 24));
    let avatar = extract_avatar(&qq24, w24, h24, 68, 8, 24, 24, Kind::Qq)
        .expect("qq 24x24 avatar should extract");
    let qq24_out = avatar.circle(40);
    // 中心仍是源图中心，右侧细节未被旧的 76% 偏左裁剪框切掉。
    assert_eq!(qq24_out.len(), 40 * 40 * 4);
    assert!(qq24_out[(20 * 40 + 20) * 4 + 2].abs_diff(146) <= 1);
    assert!(qq24_out[(20 * 40 + 36) * 4 + 2] >= 171);
    let green24 = qq24_out
        .chunks_exact(4)
        .filter(|px| px[3] > 200 && px[1] > 200 && px[0] < 80 && px[2] < 80)
        .count();
    assert_eq!(green24, 0, "qq 24x24 status dot leaked into avatar");
}

#[test]
fn avatar_upscale_keeps_edges_sharp_without_halos() {
    // QQ 顶栏头像只有 24 像素。把左暗右亮的阶跃图放大到 62 像素：
    // 边缘要陡峭，两侧不能出现明显的振铃或锐化白边。
    let side = 24;
    let mut pixels = Vec::with_capacity(side * side * 4);
    for _y in 0..side {
        for x in 0..side {
            let value = if x < side / 2 { 40u8 } else { 220u8 };
            pixels.extend_from_slice(&[value, value, value, 255]);
        }
    }
    let out = Avatar { side, pixels }.circle(62);
    let row = |x: usize| out[(31 * 62 + x) * 4] as i32;
    let opaque = |x: usize| out[(31 * 62 + x) * 4 + 3] == 255;
    let values: Vec<i32> = (0..62).filter(|&x| opaque(x)).map(row).collect();
    // 远离边缘的平坦区域保持原值。
    assert_eq!((row(25), row(37)), (40, 220));
    // 过冲有上限：暗侧不低于 28，亮侧不高于 232。
    assert!(values.iter().min().copied().unwrap() >= 28, "{values:?}");
    assert!(values.iter().max().copied().unwrap() <= 232, "{values:?}");
    // 过渡只占约一个像素。
    let edge = (1..61).find(|&x| row(x) > 128).unwrap();
    assert!(row(edge - 1) <= 60, "{values:?}");
    assert!(row(edge + 1) >= 200, "{values:?}");
}

#[test]
fn avatar_resample_preserves_flat_areas_and_handles_downscale() {
    // 纯色放大后仍是同一颜色：锐化不改变平坦区域。
    let side = 30;
    let pixels = vec![90u8, 160, 200, 255].repeat(side * side);
    let out = Avatar { side, pixels }.circle(62);
    for (i, px) in out.chunks_exact(4).enumerate() {
        if px[3] == 255 {
            assert_eq!(&px[..3], &[90, 160, 200], "pixel {i}");
        }
    }
    // 缩小路径：输出尺寸正确，圆心完全不透明。
    let side = 64;
    let pixels: Vec<u8> = (0..side * side)
        .flat_map(|i| {
            let value = (i % 256) as u8;
            [value, value, value, 255]
        })
        .collect();
    let out = Avatar { side, pixels }.circle(40);
    assert_eq!(out.len(), 40 * 40 * 4);
    assert_eq!(out[(20 * 40 + 20) * 4 + 3], 255);
    assert!(out[3] == 0 && out[0] == 0, "corner stays transparent");
}

#[test]
fn qq_topbar_requires_avatar_and_status_at_the_same_scale() {
    assert_eq!(qq_topbar_bounds(120, 85), (106, 10, 30));
    for dpi in [96, 120, 144, 192] {
        let (_, _, side) = qq_topbar_bounds(dpi, 85);
        let s = side as usize;
        let mut frame = vec![248u8; s * s * 4];
        assert!(!qq_topbar_shape(&frame, s, 0, 0, s));
        let dot = s * 20 / 24;
        for y in dot - s / 10..=dot + s / 10 {
            for x in dot - s / 10..=dot + s / 10 {
                frame[(y * s + x) * 4] = 60;
            }
        }
        assert!(!qq_topbar_shape(&frame, s, 0, 0, s));
        for y in s / 4..s * 3 / 4 {
            for x in s / 3..s / 2 {
                frame[(y * s + x) * 4 + 1] = 112;
            }
        }
        assert!(qq_topbar_shape(&frame, s, 0, 0, s));
        frame[(dot * s + dot) * 4] = 248;
        assert!(!qq_topbar_shape(&frame, s, 0, 0, s));
    }
}

#[test]
fn unread_session_filtering_rules() {
    for label in ["免打扰", " 消息免打扰 ", "Muted", "Do Not Disturb"] {
        assert!(!qq_item_is_normal_unread(true, false, true, qq_muted_marker("", label)));
    }
    assert!(qq_muted_marker("toolbar no-disturb-icon", ""));
    assert!(!qq_muted_marker("", "取消消息免打扰"));
    assert!(!qq_muted_marker("", "如何设置免打扰"));
    assert!(parse_unread_label("1条未读"));
    assert!(parse_unread_label("99+条未读"));
    assert!(parse_unread_label("2条新消息"));
    assert!(parse_unread_label("3 unread"));
    assert!(parse_unread_label("1 unread message"));
    assert!(!parse_unread_label("0条未读"));
    assert!(!parse_unread_label("[3条] 通知内容"));
    assert!(!parse_unread_label("明天开会未读"));

    assert_eq!(
        wechat_cell_status("工作群\n[4条] 收到\n11:22\n消息免打扰\n"),
        WeChatCellStatus::Muted
    );
    assert_eq!(
        wechat_cell_status("通知群\n2条未读\n11:22\n消息免打扰"),
        WeChatCellStatus::Muted
    );
    assert_eq!(
        wechat_cell_status("Alice\n2条未读\n你好\n11:23"),
        WeChatCellStatus::NormalUnread
    );
    // 服务号摘要带 [3条] 但无独立未读行，交由后续头像红数字角标判定，避免误切纯红点服务号。
    assert_eq!(
        wechat_cell_status("服务号\n[3条] 账单提醒\n00:03"),
        WeChatCellStatus::NormalRead
    );

    assert!(qq_item_is_normal_unread(true, false, true, false));
    assert!(qq_item_is_normal_unread(true, false, false, false));
    assert!(!qq_item_is_normal_unread(true, false, true, true));
    assert!(!qq_item_is_normal_unread(true, true, true, false));
    assert!(qq_item_is_normal_unread(false, false, true, false));
    assert!(!qq_item_is_normal_unread(false, true, true, false));
    assert!(!qq_item_is_normal_unread(false, false, true, true));
    assert!(!qq_item_is_normal_unread(false, false, false, false));

    assert!(class_has_token(
        "q-badge-sub q-badge-num q-badge__red",
        "q-badge__red"
    ));
    assert!(!class_has_token(
        "q-badge-sub q-badge-num q-badge__grey",
        "q-badge__red"
    ));
    assert!(class_has_token(
        "recent-contact-item recent-contact-item--selected",
        "recent-contact-item"
    ));

    assert!(is_wechat_chat_tab_name("微信"));
    assert!(is_wechat_chat_tab_name("微信 3"));
    assert!(is_wechat_chat_tab_name("微信(99+)"));
    assert!(is_wechat_chat_tab_name("聊天 1"));
    assert!(is_wechat_chat_tab_name("Chats (2)"));
    assert!(is_wechat_chat_tab_name("WeChat"));
    assert!(!is_wechat_chat_tab_name("通讯录"));
    assert!(!is_wechat_chat_tab_name("发现"));
    assert!(is_wechat_chat_tab_name("微信（12）"));
    assert!(!is_wechat_chat_tab_name("微信支付"));
    assert!(!is_wechat_chat_tab_name("聊天记录"));
    assert!(!is_wechat_chat_tab_name("微信 (abc)"));

    for (x, y) in [(589, 184), (3225, 674), (-1920, -40), (0, 0)] {
        let lp = pack_screen_point(x, y);
        assert_eq!((lp & 0xffff) as i16 as i32, x);
        assert_eq!(((lp >> 16) & 0xffff) as i16 as i32, y);
    }
}

#[test]
fn nonblocking_window_count_reads_titles_accurately() {
    unsafe {
        let w = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("微信"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!w.is_null());
        for (title, kind, expected) in [
            ("微信", Kind::WeChat, Some(0)),
            ("[18] 微信", Kind::WeChat, Some(18)),
            ("WeChat (3)", Kind::WeChat, Some(3)),
            ("微信（99+）", Kind::WeChat, Some(99)),
            ("微信登录", Kind::WeChat, None),
            ("QQ", Kind::Qq, Some(0)),
            ("[7] QQ", Kind::Qq, Some(7)),
            ("QQ (99+)", Kind::Qq, Some(99)),
            ("QQ音乐", Kind::Qq, None),
        ] {
            let t = wide(title);
            assert_ne!(SetWindowTextW(w, t.as_ptr()), 0);
            assert_eq!(window_count(kind, w), expected, "title={title}");
        }
        DestroyWindow(w);
    }
}

#[cfg(test)]
static CLICK_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn pane_focus_gpu_debounce_and_post_click_release_guards() {
    let _serial = CLICK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // 焦点已在子窗、等于 child、模态打开或拖动期间均不抢焦；正常点击首次获焦仍放行。
    assert!(should_focus_on_pane_click(false, false, false, false));
    assert!(!should_focus_on_pane_click(false, false, true, false));
    assert!(!should_focus_on_pane_click(false, false, false, true));
    assert!(!should_focus_on_pane_click(true, false, false, false));
    assert!(!should_focus_on_pane_click(false, true, false, false));

    // GPU 子窗短暂消失防抖：连续 3 次或 >=1.5s 才允许解除 park。
    let t0 = Instant::now();
    let mut state = None;
    assert!(!should_unpark_on_missing_gpu_child(&mut state, t0));
    assert!(!should_unpark_on_missing_gpu_child(
        &mut state,
        t0 + Duration::from_millis(450)
    ));
    assert!(should_unpark_on_missing_gpu_child(
        &mut state,
        t0 + Duration::from_millis(900)
    ));
    let mut state2 = None;
    assert!(!should_unpark_on_missing_gpu_child(&mut state2, t0));
    assert!(should_unpark_on_missing_gpu_child(
        &mut state2,
        t0 + Duration::from_millis(GPU_MISSING_DEBOUNCE_MS)
    ));
    // 飞书系（含润工作）隐藏到托盘或切到其他账号时始终停靠屏外可见表面，
    // 保持 Chromium 出帧，避免润工作托盘图标位于折叠区时漏检未读角标。
    assert!(!should_park_feishu(true, true));
    assert!(should_park_feishu(false, true));
    assert!(should_park_feishu(true, false));
    assert!(should_park_feishu(false, false));
    // 微信与飞书系共用右上角关闭覆盖层，点击 × 只收宿主托盘，不把客户端脱离到原生托盘。
    assert!(uses_close_overlay(Kind::WeChat));
    assert!(uses_close_overlay(Kind::Feishu));
    assert!(!uses_close_overlay(Kind::Qq));
    assert!(!uses_close_overlay(Kind::DingTalk));

    // post_client_click 投递 WM_LBUTTONUP 前五项复查及 DOWN 后配对释放决策。
    assert!(allow_post_click_release(true, true, true, true, true));
    assert!(!allow_post_click_release(false, true, true, true, true));
    assert!(!allow_post_click_release(true, false, true, true, true));
    assert!(!allow_post_click_release(true, true, false, true, true));
    assert!(!allow_post_click_release(true, true, true, false, true));
    assert!(!allow_post_click_release(true, true, true, true, false));
    assert_eq!(
        decide_post_click_cleanup(true, true, true, true, true),
        PostClickAction {
            cancel_mode: false,
            button_up: true,
            ok: true,
        }
    );
    assert_eq!(
        decide_post_click_cleanup(false, true, true, true, true),
        PostClickAction {
            cancel_mode: false,
            button_up: true,
            ok: false,
        }
    );
    for (visible, parent_ok, embedded_ok) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        assert_eq!(
            decide_post_click_cleanup(true, true, visible, parent_ok, embedded_ok),
            PostClickAction {
                cancel_mode: true,
                button_up: true,
                ok: false,
            }
        );
    }
    assert_eq!(
        decide_post_click_cleanup(false, false, false, false, false),
        PostClickAction {
            cancel_mode: false,
            button_up: false,
            ok: false,
        }
    );

    // 自发合成点击严格受 cancel_gen、80ms TTL、物理主键未按下与返回清理约束，不误吞真实用户点击。
    record_synth_click_at(100, 50, 80, 7, 1000);
    assert!(!take_matching_synth_click_at(200, 50, 80, 1010, 7, false));
    assert!(!take_matching_synth_click_at(100, 60, 80, 1010, 7, false));
    assert!(!take_matching_synth_click_at(100, 50, 80, 1010, 7, true));
    assert!(take_matching_synth_click_at(100, 51, 79, 1050, 7, false));
    assert!(!take_matching_synth_click_at(100, 51, 79, 1060, 7, false));
    record_synth_click_at(100, 50, 80, 7, 1000);
    assert!(!take_matching_synth_click_at(100, 50, 80, 1010, 8, false));
    record_synth_click_at(100, 50, 80, 7, 1000);
    assert!(!take_matching_synth_click_at(
        100,
        50,
        80,
        1000 + SYNTH_CLICK_TTL_MS + 1,
        7,
        false
    ));
    record_synth_click_at(100, 50, 80, 7, 1000);
    clear_synth_click(100, 50, 80, 8);
    assert!(take_matching_synth_click_at(100, 50, 80, 1010, 7, false));
    record_synth_click_at(100, 50, 80, 7, 1000);
    clear_synth_click(100, 50, 80, 7);
    assert!(!take_matching_synth_click_at(100, 50, 80, 1010, 7, false));
}

#[test]
fn post_client_click_pairs_button_up_on_normal_and_cancel_paths() {
    let _serial = CLICK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let host = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
            0,
            0,
            240,
            240,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        let pane = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
            0,
            0,
            200,
            200,
            host,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        let child = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            200,
            200,
            pane,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        let mut rect = RECT::default();
        GetWindowRect(child, &mut rect);
        let br = windows::Win32::Foundation::RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        let scope = ClickScope {
            host,
            pane,
            hwnd: child,
            pid: GetCurrentProcessId(),
        };
        let drain_msgs = |w: HWND| -> Vec<u32> {
            let mut out = Vec::new();
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, w, 0, 0, PM_REMOVE) != 0 {
                if matches!(
                    msg.message,
                    WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CANCELMODE
                ) {
                    out.push(msg.message);
                }
            }
            out
        };

        // 1) 正常放行：MOVE -> DOWN -> UP，返回 true，且退出时清理 SYNTH_CLICK 槽位。
        let g1 = cancel_focus_unread();
        assert!(post_client_click(child, br, g1, scope));
        assert_eq!(drain_msgs(child), vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP]);
        assert!(SYNTH_CLICK.lock().unwrap().is_none());

        // 2) DOWN 后 cancel_gen 失效：仍配对补发 UP 且返回 false，并清理 SYNTH_CLICK 槽位。
        // 用「SYNTH_CLICK 已记录」作为取消触发条件并持续递增代次，直到调用返回，
        // 不再依赖固定 5ms sleep 去抢 25ms 等待窗口（繁忙机器上线程启动延迟会导致漏取消）。
        let g2 = cancel_focus_unread();
        let ready = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let ready_c = ready.clone();
        let stop_c = stop.clone();
        let canceller = std::thread::spawn(move || {
            ready_c.store(true, Ordering::SeqCst);
            while SYNTH_CLICK.lock().unwrap().is_none() {
                if stop_c.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::yield_now();
            }
            while !stop_c.load(Ordering::SeqCst) {
                cancel_focus_unread();
                std::thread::yield_now();
            }
        });
        while !ready.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let normal = post_client_click(child, br, g2, scope);
        stop.store(true, Ordering::SeqCst);
        canceller.join().unwrap();
        assert!(!normal);
        assert_eq!(drain_msgs(child), vec![WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP]);
        assert!(SYNTH_CLICK.lock().unwrap().is_none());

        // 3) 窗口销毁后：不发无效消息并返回 false。
        DestroyWindow(host);
        let g3 = cancel_focus_unread();
        assert!(!post_client_click(child, br, g3, scope));
    }
}

#[test]
fn avatar_is_achromatic_distinguishes_grayscale_and_color() {
    let make_bgra = |bg: [u8; 3], fg: [u8; 3]| -> Avatar {
        let side = 36usize;
        let mut buf = vec![0u8; side * side * 4];
        for y in 0..side {
            for x in 0..side {
                let p = (y * side + x) * 4;
                let head = (x as i32 - 18).pow(2) + (y as i32 - 13).pow(2) <= 25;
                let body = y >= 22 && (9..27).contains(&x);
                let c = if head || body { fg } else { bg };
                buf[p] = c[0];
                buf[p + 1] = c[1];
                buf[p + 2] = c[2];
                buf[p + 3] = 255;
            }
        }
        extract_avatar(&buf, side, side, 0, 0, side, side, Kind::WeChat)
            .expect("avatar should extract")
    };
    // 微信默认灰色人像占位图：纯灰底 + 浅灰/白人像剪影
    let gray_placeholder = make_bgra([212, 212, 212], [250, 250, 250]);
    assert!(gray_placeholder.is_achromatic());
    // 略带轻微偏色的灰阶占位（最大通道差 <= 14）仍判为灰阶
    let warm_gray = make_bgra([205, 210, 215], [140, 144, 148]);
    assert!(warm_gray.is_achromatic());
    // 真实彩色头像（BGR 红色/蓝色等，通道差 > 14）判为非灰阶
    let color_avatar = make_bgra([24, 24, 237], [255, 255, 255]);
    assert!(!color_avatar.is_achromatic());
}

#[test]
fn restore_placement_reveals_minimized_only_when_requested() {
    let make = |cmd: SHOW_WINDOW_CMD, flags: u32| WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        flags,
        showCmd: cmd as u32,
        ..Default::default()
    };
    for cmd in [
        SW_SHOWMINIMIZED,
        SW_MINIMIZE,
        SW_SHOWMINNOACTIVE,
        SW_FORCEMINIMIZE,
        SW_HIDE,
    ] {
        // 退出释放（reveal = false）保留原始最小化/隐藏态
        assert_eq!(restore_placement(make(cmd, 0), false).showCmd, cmd as u32);
        // 主动弹出（reveal = true）普通最小化还原为 SW_SHOWNORMAL
        assert_eq!(
            restore_placement(make(cmd, 0), true).showCmd,
            SW_SHOWNORMAL as u32
        );
        // 带 WPF_RESTORETOMAXIMIZED 还原为 SW_SHOWMAXIMIZED
        assert_eq!(
            restore_placement(make(cmd, WPF_RESTORETOMAXIMIZED), true).showCmd,
            SW_SHOWMAXIMIZED as u32
        );
    }
    // 正常态与最大化态保持不变
    assert_eq!(
        restore_placement(make(SW_SHOWNORMAL, 0), true).showCmd,
        SW_SHOWNORMAL as u32
    );
    assert_eq!(
        restore_placement(make(SW_SHOWMAXIMIZED, 0), true).showCmd,
        SW_SHOWMAXIMIZED as u32
    );
}

#[test]
fn classify_qq_window_distinguishes_efficiency_classic_and_ignored() {
    // 1) 真机实测经典模式：style=0x14C60000（含 WS_THICKFRAME，无 WS_MAXIMIZEBOX），400×1173 @ 96 DPI
    let classic_real_style = 0x14C6_0000u32;
    assert_ne!(classic_real_style & WS_THICKFRAME, 0);
    assert_eq!(classic_real_style & WS_MAXIMIZEBOX, 0);
    assert_eq!(
        classify_qq_window(classic_real_style, 400, 1173, 96),
        Some(QqWindowMode::Classic)
    );
    // 缺 WS_MAXIMIZEBOX 但宽度较宽仍属于非效率模式 -> Classic
    assert_eq!(
        classify_qq_window(classic_real_style, 640, 720, 96),
        Some(QqWindowMode::Classic)
    );
    // 2) 有 WS_MAXIMIZEBOX 但正常宽 < 540 DIP（如 400×1173）-> Classic
    let eff_style = WS_THICKFRAME | WS_MAXIMIZEBOX | WS_VISIBLE;
    assert_eq!(
        classify_qq_window(eff_style, 400, 1173, 96),
        Some(QqWindowMode::Classic)
    );
    assert_eq!(
        classify_qq_window(eff_style, 539, 350, 96),
        Some(QqWindowMode::Classic)
    );
    // 3) 效率模式不误报为经典模式
    assert_eq!(
        classify_qq_window(eff_style, 540, 350, 96),
        Some(QqWindowMode::Efficiency)
    );
    assert_eq!(
        classify_qq_window(eff_style, 860, 620, 96),
        Some(QqWindowMode::Efficiency)
    );
    // 4) 缺少 WS_THICKFRAME 或尺寸过小不误报
    assert_eq!(classify_qq_window(WS_VISIBLE | WS_MAXIMIZEBOX, 400, 800, 96), None);
    assert_eq!(classify_qq_window(classic_real_style, 259, 600, 96), None);
    assert_eq!(classify_qq_window(classic_real_style, 260, 349, 96), None);
    assert_eq!(classify_qq_window(classic_real_style, 260, 350, 96), Some(QqWindowMode::Classic));
    // 5) 高 DPI 缩放边界（125%/150%/200%）
    for dpi in [120, 144, 192] {
        let min_classic_w = 260 * dpi / 96;
        let min_eff_w = 540 * dpi / 96;
        let min_h = 350 * dpi / 96;
        assert_eq!(classify_qq_window(classic_real_style, min_classic_w - 1, min_h, dpi), None);
        assert_eq!(
            classify_qq_window(classic_real_style, min_classic_w, min_h, dpi),
            Some(QqWindowMode::Classic)
        );
        assert_eq!(classify_qq_window(classic_real_style, min_classic_w, min_h - 1, dpi), None);
        assert_eq!(
            classify_qq_window(eff_style, min_eff_w - 1, min_h, dpi),
            Some(QqWindowMode::Classic)
        );
        assert_eq!(
            classify_qq_window(eff_style, min_eff_w, min_h, dpi),
            Some(QqWindowMode::Efficiency)
        );
        assert_eq!(classify_qq_window(eff_style, min_eff_w, min_h - 1, dpi), None);
    }
}

#[test]
fn wechat_main_frame_excludes_screenshot_overlay_and_pinned_window() {
    // 真机实测（Weixin 4.2.1 @120 DPI）：主窗口不置顶且具备可缩放/最小化/最大化边框。
    let main_style = 0x96c7_0000u32;
    let main_ex = WS_EX_WINDOWEDGE;
    assert!(is_wechat_main_frame(main_style, main_ex));
    // 截图选区/标注浮层：全屏无边框，缺少缩放与最大化边框且置顶。
    let overlay_style = 0x9600_0000u32;
    assert!(!is_wechat_main_frame(overlay_style, WS_EX_TOPMOST));
    // 置顶截图：样式与主窗口相同，但额外带 WS_EX_TOPMOST。
    assert!(!is_wechat_main_frame(
        main_style,
        WS_EX_WINDOWEDGE | WS_EX_TOPMOST
    ));
    // 缺少主窗口框架要素的 Qt 窗口同样不接入。
    assert!(!is_wechat_main_frame(main_style & !WS_THICKFRAME, main_ex));
    assert!(!is_wechat_main_frame(main_style & !WS_MAXIMIZEBOX, main_ex));
    assert!(!is_wechat_main_frame(main_style & !WS_MINIMIZEBOX, main_ex));
}

#[test]
fn count_qq_classic_windows_handles_hidden_and_dedup() {
    let obs = |pid, mode, visible| QqWindowObs { pid, mode, visible };

    // 1) 收起到托盘/靠边隐藏的经典模式 QQ 仍被检出；同进程隐藏的 800x600 辅助窗不屏蔽它
    assert_eq!(
        count_qq_classic_windows(
            &[
                obs(100, QqWindowMode::Classic, false),
                obs(100, QqWindowMode::Efficiency, false),
            ],
            &[]
        ),
        1
    );

    // 2) 同一 PID 多个隐藏经典窗不重复误算
    assert_eq!(
        count_qq_classic_windows(
            &[
                obs(100, QqWindowMode::Classic, false),
                obs(100, QqWindowMode::Classic, false),
            ],
            &[]
        ),
        1
    );

    // 3) 同一 PID 已有可见经典窗时，附加隐藏经典窗不重复计入
    assert_eq!(
        count_qq_classic_windows(
            &[
                obs(100, QqWindowMode::Classic, true),
                obs(100, QqWindowMode::Classic, false),
            ],
            &[]
        ),
        1
    );

    // 4) 同一 PID 存在可见效率模式 QQ 时，隐藏经典特征窗不误报
    assert_eq!(
        count_qq_classic_windows(
            &[
                obs(200, QqWindowMode::Efficiency, true),
                obs(200, QqWindowMode::Classic, false),
            ],
            &[]
        ),
        0
    );

    // 5) 同一 PID 存在已嵌入效率模式 QQ 时，隐藏经典特征窗不误报
    assert_eq!(
        count_qq_classic_windows(&[obs(300, QqWindowMode::Classic, false)], &[300]),
        0
    );

    // 6) 多 PID 混合：已嵌入 PID 300 忽略，可见效率 PID 200 忽略，隐藏经典 PID 100/101 各计 1，可见经典 PID 102 计 1
    assert_eq!(
        count_qq_classic_windows(
            &[
                obs(100, QqWindowMode::Classic, false),
                obs(100, QqWindowMode::Classic, false),
                obs(101, QqWindowMode::Classic, false),
                obs(102, QqWindowMode::Classic, true),
                obs(200, QqWindowMode::Efficiency, true),
                obs(200, QqWindowMode::Classic, false),
                obs(300, QqWindowMode::Classic, false),
            ],
            &[300]
        ),
        3
    );
}

#[test]
fn step_post_attach_sync_transitions() {
    let t0 = Instant::now();

    // 1) None 状态直通
    assert_eq!(
        step_post_attach_sync(PostAttachSync::None, 1490, 949, 1490, 949, t0),
        (PostAttachSync::None, PostAttachStep::Normal)
    );

    // 2) Pending 且宽高不同 -> 直接置 None 走常规贴合
    assert_eq!(
        step_post_attach_sync(PostAttachSync::Pending, 860, 620, 1490, 949, t0),
        (PostAttachSync::None, PostAttachStep::Normal)
    );
    assert_eq!(
        step_post_attach_sync(PostAttachSync::Pending, 1490, 948, 1490, 949, t0),
        (PostAttachSync::None, PostAttachStep::Normal)
    );

    // 3) Pending 且同尺寸 -> 进入 Nudging 并减 1px 宽
    let (nudging, step) =
        step_post_attach_sync(PostAttachSync::Pending, 1490, 949, 1490, 949, t0);
    assert_eq!(
        nudging,
        PostAttachSync::Nudging {
            nudge_w: 1489,
            target_w: 1490,
            target_h: 949,
            started_at: t0,
        }
    );
    assert_eq!(
        step,
        PostAttachStep::StartNudge {
            nudge_w: 1489,
            target_h: 949,
        }
    );
    // 宽度边界保底 >= 1
    assert_eq!(
        step_post_attach_sync(PostAttachSync::Pending, 1, 100, 1, 100, t0).1,
        PostAttachStep::StartNudge {
            nudge_w: 1,
            target_h: 100,
        }
    );

    // 4) 超时窗内未观测到 nudge_w -> WaitNudge 不抢跑恢复
    assert_eq!(
        step_post_attach_sync(
            nudging,
            1490,
            949,
            1490,
            949,
            t0 + Duration::from_millis(5)
        ),
        (nudging, PostAttachStep::WaitNudge)
    );
    assert_eq!(
        step_post_attach_sync(
            nudging,
            1490,
            949,
            1490,
            949,
            t0 + Duration::from_millis(POST_ATTACH_NUDGE_TIMEOUT_MS - 1)
        ),
        (nudging, PostAttachStep::WaitNudge)
    );

    // 5) 观测到 cur_w == nudge_w -> 立刻置 None 并恢复 target_w
    assert_eq!(
        step_post_attach_sync(
            nudging,
            1489,
            949,
            1490,
            949,
            t0 + Duration::from_millis(12)
        ),
        (
            PostAttachSync::None,
            PostAttachStep::RestoreTarget {
                target_w: 1490,
                target_h: 949,
            }
        )
    );

    // 6) 达到 350ms 超时未观测到 nudge_w -> 兜底置 None 并恢复 target_w
    assert_eq!(
        step_post_attach_sync(
            nudging,
            1490,
            949,
            1490,
            949,
            t0 + Duration::from_millis(POST_ATTACH_NUDGE_TIMEOUT_MS)
        ),
        (
            PostAttachSync::None,
            PostAttachStep::RestoreTarget {
                target_w: 1490,
                target_h: 949,
            }
        )
    );

    // 7) 目标尺寸变更（宽或高变化） -> 取消 nudge，置 None 走常规贴合
    assert_eq!(
        step_post_attach_sync(
            nudging,
            1489,
            949,
            1500,
            949,
            t0 + Duration::from_millis(20)
        ),
        (PostAttachSync::None, PostAttachStep::Normal)
    );
    assert_eq!(
        step_post_attach_sync(
            nudging,
            1489,
            949,
            1490,
            960,
            t0 + Duration::from_millis(20)
        ),
        (PostAttachSync::None, PostAttachStep::Normal)
    );
}

#[cfg(test)]
mod edge_tests {
    use super::*;

    #[test]
    fn edge_resize_code_scales_with_dpi() {
        for dpi in [96, 120, 144, 192] {
            let (w, h) = (800, 600);
            let border = ui::scale(EDGE_BORDER_DIP, dpi).max(EDGE_BORDER_DIP);
            let corner = ui::scale(EDGE_CORNER_DIP, dpi).max(EDGE_CORNER_DIP);
            // 无左侧条带、正文内部不拦截
            assert_eq!(edge_resize_code(0, h / 2, w, h, dpi), None);
            assert_eq!(edge_resize_code(2, h / 2, w, h, dpi), None);
            assert_eq!(edge_resize_code(w / 2, h / 2, w, h, dpi), None);
            // 右侧条带按 DPI 缩放
            assert_eq!(
                edge_resize_code(w - border, h / 2, w, h, dpi),
                Some(HTRIGHT as usize)
            );
            assert_eq!(edge_resize_code(w - border - 1, h / 2, w, h, dpi), None);
            // 顶部条带：嵌入区左上角是宿主顶部中间，不是宿主左上角
            assert_eq!(edge_resize_code(0, 0, w, h, dpi), Some(HTTOP as usize));
            assert_eq!(
                edge_resize_code(w / 2, border - 1, w, h, dpi),
                Some(HTTOP as usize)
            );
            assert_eq!(edge_resize_code(w / 2, border, w, h, dpi), None);
            // 底部条带
            assert_eq!(
                edge_resize_code(w / 2, h - border, w, h, dpi),
                Some(HTBOTTOM as usize)
            );
            assert_eq!(edge_resize_code(w / 2, h - border - 1, w, h, dpi), None);
            // 右上/右下角沿边 12 DIP 随 DPI 缩放
            assert_eq!(
                edge_resize_code(w - corner, border - 1, w, h, dpi),
                Some(HTTOPRIGHT as usize)
            );
            assert_eq!(
                edge_resize_code(w - corner - 1, border - 1, w, h, dpi),
                Some(HTTOP as usize)
            );
            assert_eq!(
                edge_resize_code(w - border, corner - 1, w, h, dpi),
                Some(HTTOPRIGHT as usize)
            );
            assert_eq!(
                edge_resize_code(w - border, corner, w, h, dpi),
                Some(HTRIGHT as usize)
            );
            assert_eq!(
                edge_resize_code(w - corner, h - border, w, h, dpi),
                Some(HTBOTTOMRIGHT as usize)
            );
            assert_eq!(
                edge_resize_code(w - corner - 1, h - border, w, h, dpi),
                Some(HTBOTTOM as usize)
            );
            assert_eq!(
                edge_resize_code(w - border, h - corner, w, h, dpi),
                Some(HTBOTTOMRIGHT as usize)
            );
            assert_eq!(
                edge_resize_code(w - border, h - corner - 1, w, h, dpi),
                Some(HTRIGHT as usize)
            );
            assert_eq!(edge_resize_code(-1, 0, w, h, dpi), None);
            assert_eq!(edge_resize_code(w, 0, w, h, dpi), None);
        }
    }

    #[test]
    fn pane_glass_brush_routing_and_render() {
        assert!(pane_uses_glass_brush(PANE_KIND_WECHAT, true));
        assert!(!pane_uses_glass_brush(PANE_KIND_WECHAT, false));
        assert!(!pane_uses_glass_brush(PANE_KIND_QQ, true));
        assert!(!pane_uses_glass_brush(PANE_KIND_QQ, false));
        assert!(!pane_uses_glass_brush(0, true));

        unsafe {
            let host = CreateWindowExW(
                0,
                w!("STATIC"),
                w!("PaneGlassHost"),
                WS_POPUP,
                0,
                0,
                64,
                64,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!host.is_null());
            let cls = ensure_pane_class();
            let mk_pane = |kind: isize| {
                let p = CreateWindowExW(
                    0,
                    cls,
                    null(),
                    WS_CHILD,
                    0,
                    0,
                    16,
                    16,
                    host,
                    null_mut(),
                    GetModuleHandleW(null()),
                    null(),
                );
                assert!(!p.is_null());
                SetWindowLongPtrW(p, GWLP_USERDATA, kind);
                p
            };
            let wx_pane = mk_pane(PANE_KIND_WECHAT);
            let qq_pane = mk_pane(PANE_KIND_QQ);

            let dc = CreateCompatibleDC(null_mut());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 16,
                    biHeight: -16,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let dib = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            assert!(!dib.is_null() && !bits.is_null());
            let old = SelectObject(dc, dib as _);
            let rc = RECT {
                left: 0,
                top: 0,
                right: 16,
                bottom: 16,
            };
            let sample_rgb = || -> u32 {
                GdiFlush();
                *(bits.cast::<u32>().add(8 * 16 + 8)) & 0x00ff_ffff
            };

            let prev_glass = PANE_GLASS.load(Ordering::Relaxed);
            let prev_dark = PANE_DARK.load(Ordering::Relaxed);

            // 1) 玻璃宿主开启 + 浅色：微信 pane 刷纯黑(玻璃透明)，QQ pane 保持浅色实体刷
            set_pane_glass(true);
            set_pane_theme(false);
            fill_pane_bg(wx_pane, dc, &rc);
            assert_eq!(sample_rgb(), 0x000000);
            fill_pane_bg(qq_pane, dc, &rc);
            assert_eq!(sample_rgb(), 0xF0F4FB);

            // 2) 玻璃宿主开启 + 深色：微信仍刷纯黑，QQ 保持深色实体刷
            set_pane_theme(true);
            fill_pane_bg(wx_pane, dc, &rc);
            assert_eq!(sample_rgb(), 0x000000);
            fill_pane_bg(qq_pane, dc, &rc);
            assert_eq!(sample_rgb(), 0x141414);

            // 3) 玻璃宿主关闭（无 DWM / 隔离桌面 / Win10 降级）：微信恢复实体刷
            set_pane_glass(false);
            set_pane_theme(false);
            fill_pane_bg(wx_pane, dc, &rc);
            assert_eq!(sample_rgb(), 0xF0F4FB);

            set_pane_glass(prev_glass);
            set_pane_theme(prev_dark);
            SelectObject(dc, old);
            DeleteObject(dib as _);
            DeleteDC(dc);
            DestroyWindow(wx_pane);
            DestroyWindow(qq_pane);
            DestroyWindow(host);
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    fn b64_encode(src: &[u8]) -> String {
        const ALPHABET: &[u8] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in src.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            out.push(ALPHABET[(b[0] >> 2) as usize] as char);
            out.push(ALPHABET[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[(b[2] & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn json_string_field_handles_escapes_and_unicode() {
        let raw = br#"{"other":"a\"b\\c","name":"\u5218\u4fca\u6770","url":"https:\/\/example.com\/a\/b.png","broken":"\uD83D","token":"x"}"#;
        let text = String::from_utf8_lossy(raw);
        assert_eq!(json_string_field(text.as_bytes(), "name").as_deref(), Some("刘俊杰"));
        assert_eq!(
            json_string_field(text.as_bytes(), "url").as_deref(),
            Some("https://example.com/a/b.png")
        );
        assert_eq!(json_string_field(text.as_bytes(), "other").as_deref(), Some("a\"b\\c"));
        assert_eq!(json_string_field(text.as_bytes(), "broken"), None);
        assert_eq!(json_string_field(text.as_bytes(), "missing"), None);
    }

    #[test]
    fn profile_identity_extracts_only_identity_fields_not_tokens() {
        let json = br#"{
            "open_id":"ou_abc",
            "avatar_big":"https://example.com/big.png",
            "avatar_middle":"https://example.com/mid.png",
            "access_token":"secret-token",
            "refresh_token":"secret-refresh",
            "App_Token":"secret-app",
            "user_id":"user_123",
            "union_id":"on_xyz",
            "name":"\u5218\u4fca\u6770"
        }"#;
        let ident = profile_identity_from_json(json).expect("identity");
        assert_eq!(ident.user_id.as_deref(), Some("user_123"));
        assert_eq!(ident.open_id.as_deref(), Some("ou_abc"));
        assert_eq!(ident.union_id.as_deref(), Some("on_xyz"));
        assert_eq!(ident.name.as_deref(), Some("刘俊杰"));
        assert_eq!(ident.avatar_url.as_deref(), Some("https://example.com/mid.png"));
        assert_eq!(ident.stable_id(), Some("user_123"));
        // 只有令牌等非身份字段时不产生身份，也绝不把令牌当作账号标识。
        let token_only = br#"{"access_token":"secret-token","refresh_token":"secret-refresh"}"#;
        assert_eq!(profile_identity_from_json(token_only), None);
    }

    #[test]
    fn profile_avatar_url_rejects_non_http_and_control_chars() {
        let bad_scheme = br#"{"user_id":"u1","avatar_middle":"file:///c:/x.png"}"#;
        let ident = profile_identity_from_json(bad_scheme).unwrap();
        assert_eq!(ident.avatar_url, None);
        let bad_chars = br#"{"user_id":"u1","avatar_middle":"https://example.com/a b.png"}"#;
        let ident = profile_identity_from_json(bad_chars).unwrap();
        assert_eq!(ident.avatar_url, None);
        let id = json_string_field(br#"{"user_id":" bad\u0001 "}"#, "user_id").unwrap();
        assert_eq!(valid_profile_id(Some(id)), None);
    }

    #[test]
    fn leveldb_scan_finds_base64_identity_record_among_noise() {
        let json = br#"{"open_id":"ou_abc","avatar_big":"https://example.com/a.png","access_token":"secret-token","user_id":"user_123","union_id":"on_xyz","name":"\u5218\u4fca\u6770","padding":"...................................................................................................."}"#;
        let encoded = b64_encode(json);
        assert!(encoded.len() >= 120);
        let mut blob = vec![0u8, 1, 2, 0xff];
        blob.extend_from_slice(encoded.as_bytes());
        blob.extend_from_slice(b"\x00\x00\xfftail");
        let found = identities_in_leveldb_bytes(&blob);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].user_id.as_deref(), Some("user_123"));
        assert_eq!(found[0].open_id.as_deref(), Some("ou_abc"));
        assert_eq!(found[0].name.as_deref(), Some("刘俊杰"));
        assert_eq!(found[0].avatar_url.as_deref(), Some("https://example.com/a.png"));
        // 不含身份记录的普通数据不产生结果。
        assert!(identities_in_leveldb_bytes(b"\x00random base64 run ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/====\xff").is_empty());
    }

    #[test]
    fn feishu_account_key_uses_brand_prefix_and_legacy_aliases() {
        let ident = ProfileIdentity {
            user_id: Some("user_123".into()),
            open_id: Some("ou_abc".into()),
            union_id: Some("on_xyz".into()),
            name: Some("刘俊杰".into()),
            avatar_url: None,
        };
        let (key, aliases) = feishu_account_key("rwork:account:", &ident).unwrap();
        assert_eq!(key, "rwork:account:user_123");
        assert!(aliases.contains(&"feishu:account:user_123".to_owned()));
        assert!(aliases.contains(&"feishu:account:刘俊杰".to_owned()));
        assert!(!aliases.contains(&key));
        let (key, aliases) = feishu_account_key("lark:account:", &ident).unwrap();
        assert_eq!(key, "lark:account:user_123");
        assert!(aliases.contains(&"feishu:account:user_123".to_owned()));
        let (key, aliases) = feishu_account_key("feishu:account:", &ident).unwrap();
        assert_eq!(key, "feishu:account:user_123");
        assert!(aliases.is_empty());

        let only_open = ProfileIdentity {
            open_id: Some("ou_only".into()),
            ..Default::default()
        };
        let (key, aliases) = feishu_account_key("rwork:account:", &only_open).unwrap();
        assert_eq!(key, "rwork:account:ou_only");
        assert!(aliases.contains(&"feishu:account:ou_only".to_owned()));

        let only_name = ProfileIdentity {
            name: Some("同名用户".into()),
            ..Default::default()
        };
        let (key, aliases) = feishu_account_key("rwork:account:", &only_name).unwrap();
        assert_eq!(key, "rwork:account:同名用户");
        assert!(aliases.contains(&"feishu:account:同名用户".to_owned()));

        let empty = ProfileIdentity::default();
        assert_eq!(feishu_account_key("rwork:account:", &empty), None);
    }

    #[test]
    fn feishu_identity_selection_picks_latest_for_rwork_only() {
        let a = ProfileIdentity {
            user_id: Some("a".into()),
            ..Default::default()
        };
        let b = ProfileIdentity {
            user_id: Some("b".into()),
            ..Default::default()
        };
        assert_eq!(
            select_feishu_identity(FeishuBrand::Rwork, vec![a.clone(), b.clone()])
                .and_then(|i| i.user_id),
            Some("b".to_owned())
        );
        assert_eq!(
            select_feishu_identity(FeishuBrand::Lark, vec![a.clone(), b.clone()]),
            None
        );
        assert_eq!(
            select_feishu_identity(FeishuBrand::Feishu, vec![a.clone(), b.clone()]),
            None
        );
        assert_eq!(
            select_feishu_identity(FeishuBrand::Lark, vec![a.clone()])
                .and_then(|i| i.user_id),
            Some("a".to_owned())
        );
        assert_eq!(select_feishu_identity(FeishuBrand::Rwork, Vec::new()), None);
    }

    #[test]
    fn process_elevation_query_matches_current_process() {
        let me = std::process::id();
        unsafe {
            assert_eq!(process_is_elevated(me), Some(is_elevated()));
            // 无效 PID 无法打开进程令牌时不误报为普通权限。
            assert_eq!(process_is_elevated(0), None);
        }
    }

    #[test]
    fn close_overlay_rect_sticks_to_top_right_and_scales_with_dpi() {
        // 关闭热区贴 pane 客户区右上角，尺寸对齐各自原生标题栏的 × 命中区：
        // 微信 44×32 DIP，飞书系（润工作 / 飞书 / Lark）34×28 DIP。
        assert_eq!(
            close_overlay_rect(Kind::WeChat, 110, 0, 1810, 1020, 96),
            Some((1876, 0, 44, 32))
        );
        assert_eq!(
            close_overlay_rect(Kind::Feishu, 110, 0, 1810, 1020, 96),
            Some((1886, 0, 34, 28))
        );
        // 125% DPI 实测：微信 55×40 px（标题栏高 40 px），润工作 43×35 px（标题栏高 35 px）。
        assert_eq!(
            close_overlay_rect(Kind::WeChat, 0, 0, 1000, 800, 120),
            Some((945, 0, 55, 40))
        );
        assert_eq!(
            close_overlay_rect(Kind::Feishu, 0, 0, 1000, 800, 120),
            Some((957, 0, 43, 35))
        );
        for (kind, w_dip, h_dip) in [
            (Kind::WeChat, WECHAT_CLOSE_BTN_W_DIP, WECHAT_CLOSE_BTN_H_DIP),
            (Kind::Feishu, FEISHU_CLOSE_BTN_W_DIP, FEISHU_CLOSE_BTN_H_DIP),
        ] {
            for dpi in [96, 120, 144, 192] {
                let bw = ui::scale(w_dip, dpi);
                let bh = ui::scale(h_dip, dpi);
                let (x, y, w, h) = close_overlay_rect(kind, -9, 20, 1000, 800, dpi).unwrap();
                assert_eq!((w, h), (bw, bh));
                assert_eq!((x + w, y), (-9 + 1000, 20));
                // 悬停 chip（30×26 DIP）在热区内居中后必须完整落在热区（即原生标题栏）内。
                let chip_w = (CLOSE_CHIP_W_DIP * dpi as f32 / 96.0).round() as i32;
                let chip_h = (CLOSE_CHIP_H_DIP * dpi as f32 / 96.0).round() as i32;
                assert!(chip_w <= bw && chip_h <= bh);
                // pane 小到放不下热区时隐藏，不遮挡主体内容。
                assert_eq!(close_overlay_rect(kind, -9, 20, bw, 800, dpi), None);
                assert_eq!(close_overlay_rect(kind, -9, 20, 1000, bh, dpi), None);
            }
        }
    }
}
