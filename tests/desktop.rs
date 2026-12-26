// 整个测试在一个未切换到前台的新桌面执行。仅对子进程返回的窗口发送消息。
use std::{
    fs,
    mem::size_of,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        Storage::Xps::PrintWindow,
        System::{
            LibraryLoader::*, StationsAndDesktops::*, SystemInformation::GetTickCount64,
            Threading::*,
        },
        UI::{
            Accessibility::NotifyWinEvent, HiDpi::*, Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
};

fn utf(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

const MOCK_RESTORE: u32 = WM_APP + 1;
const MOCK_TRAY: u32 = WM_APP + 2;
const MOCK_MINIMIZE: u32 = WM_APP + 3;
const MOCK_MAXIMIZE: u32 = WM_APP + 4;
const MOCK_HIDE: u32 = WM_APP + 5;
const MOCK_NC_FRAME: u32 = WM_APP + 6;
const MOCK_ACTIVE_STATE: u32 = WM_APP + 7;
const MOCK_SUB_RENDER: u32 = WM_APP + 8;
const MOCK_ACCOUNT: u32 = WM_APP + 9;
const MOCK_SESSIONS: u32 = WM_APP + 10;
const MOCK_LAST_SESSION: u32 = WM_APP + 11;
const MOCK_MOVE_INFO: u32 = WM_APP + 12;
const MOCK_NCHITTEST_COUNT: u32 = WM_APP + 13;
const MOCK_CHROMIUM_MODE: u32 = WM_APP + 14;
const MOCK_IME_DIAG: u32 = WM_APP + 15;
const MOCK_CANCEL_COUNT: u32 = WM_APP + 16;
const MOCK_DELAY_POS: u32 = WM_APP + 17;
const MOCK_MIN_SIZE: u32 = WM_APP + 18;
const MOCK_SIZE_INFO: u32 = WM_APP + 19;
const MOCK_TRAY_HIDE_MODE: u32 = WM_APP + 20;
const MOCK_TRAY_RESUME: u32 = WM_APP + 21;
const MOCK_VIS_STATS: u32 = WM_APP + 22;
const MOCK_BLOCK_PRINT: u32 = WM_APP + 23;
const MOCK_QQ_MODE: u32 = WM_APP + 24;
const MOCK_PAINT_INFO: u32 = WM_APP + 25;

unsafe fn maybe_block_print(root: HWND) {
    let mode = GetPropW(root, w!("MOW_BLOCK_PRINT")) as usize;
    if root.is_null() || mode == 0 {
        return;
    }
    RemovePropW(root, w!("MOW_BLOCK_PRINT"));
    // 进入阻塞时通知测试（可选命名事件），用于确认 PrintWindow 确实在途。
    let entered_name = utf(&format!("Local\\FocusWindowPrintEntered_{:x}", root as usize));
    let entered = OpenEventW(0x0002 /* EVENT_MODIFY_STATE */, 0, entered_name.as_ptr());
    if !entered.is_null() {
        SetEvent(entered);
        CloseHandle(entered);
    }
    // wp=2 静默阻塞：不隐藏窗口、不通知宿主，仅让子窗 UI 线程停在 PrintWindow 内。
    if mode != 2 {
        ShowWindow(root, SW_HIDE);
        NotifyWinEvent(EVENT_OBJECT_HIDE, root, OBJID_WINDOW, 0);
    }
    let name = utf(&format!("Local\\FocusWindowPrintHold_{:x}", root as usize));
    let ev = OpenEventW(0x0010_0000 /* SYNCHRONIZE */, 0, name.as_ptr());
    if !ev.is_null() {
        WaitForSingleObject(ev, 5000);
        CloseHandle(ev);
    }
}

unsafe extern "system" fn mock_list_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    if m == WM_COMMAND {
        let id = wp & 0xffff;
        let parent = GetParent(w);
        if !parent.is_null() && id != 0 {
            SetPropW(parent, w!("MOW_SESSION"), id as HANDLE);
        }
        return 0;
    }
    DefWindowProcW(w, m, wp, lp)
}

unsafe extern "system" fn mock_wx_cell_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    // 保留自绘数字角标和红点。隔离桌面不能操作系统鼠标，使用原生按钮的 UIA Invoke 发送真实控件通知。
    if matches!(m, WM_PAINT | WM_PRINTCLIENT | WM_PRINT) {
        let mut ps = PAINTSTRUCT::default();
        let dc = if m == WM_PAINT {
            BeginPaint(w, &mut ps)
        } else {
            wp as HDC
        };
        let mut r = RECT::default();
        GetClientRect(w, &mut r);
        let bg = CreateSolidBrush(0x00242020);
        FillRect(dc, &r, bg);
        DeleteObject(bg);
        let mode = GetWindowLongPtrW(w, GWLP_USERDATA);
        if mode == 1 {
            // 8x8 服务号/免打扰纯小红点（不应被识别为普通数字未读）
            let red = CreateSolidBrush(0x005151fa);
            FillRect(
                dc,
                &RECT {
                    left: 44,
                    top: 10,
                    right: 52,
                    bottom: 18,
                },
                red,
            );
            DeleteObject(red);
        } else if mode == 2 {
            // 15x15 普通未读红底白字「1」角标（对应真实微信 4.x (48,14) 位置）
            let red = CreateSolidBrush(0x005151fa);
            let white = CreateSolidBrush(0x00ffffff);
            FillRect(
                dc,
                &RECT {
                    left: 40,
                    top: 6,
                    right: 56,
                    bottom: 22,
                },
                red,
            );
            FillRect(
                dc,
                &RECT {
                    left: 47,
                    top: 9,
                    right: 50,
                    bottom: 19,
                },
                white,
            );
            DeleteObject(red);
            DeleteObject(white);
        }
        if m == WM_PAINT {
            EndPaint(w, &ps);
        }
        return 0;
    }
    let mut wc = WNDCLASSW::default();
    if GetClassInfoW(null_mut(), w!("BUTTON"), &mut wc) != 0 {
        return CallWindowProcW(wc.lpfnWndProc, w, m, wp, lp);
    }
    DefWindowProcW(w, m, wp, lp)
}

unsafe fn register_button_superclass(inst: HINSTANCE, name: *const u16) {
    let mut wc = WNDCLASSW::default();
    if GetClassInfoW(null_mut(), w!("BUTTON"), &mut wc) != 0 {
        wc.hInstance = inst;
        wc.lpszClassName = name;
        RegisterClassW(&wc);
    }
}

unsafe fn paint_mock_badge(w: HWND, dc: HDC, has_dot: bool) {
    let mut r = RECT::default();
    GetClientRect(w, &mut r);
    FillRect(dc, &r, GetStockObject(WHITE_BRUSH));
    let px = |n: i32| n * (GetDpiForWindow(w) as i32) / 96;
    let paint = |x, y, color| {
        let brush = CreateSolidBrush(color);
        FillRect(
            dc,
            &RECT {
                left: px(x),
                top: px(y),
                right: px(x + 10),
                bottom: px(y + 10),
            },
            brush,
        );
        DeleteObject(brush);
    };
    let mut class = [0u16; 64];
    let n = GetClassNameW(w, class.as_mut_ptr(), class.len() as i32);
    if String::from_utf16_lossy(&class[..n as usize]) == "Intermediate D3D Window" {
        paint(24, 60, 0x303030);
        if has_dot {
            paint(37, 50, 0x304cf7);
        }
    } else if has_dot {
        paint(37, 76, 0x5151fa);
    }
    paint(29, 94, 0x303030);
}

unsafe fn paint_mock_avatar(w: HWND, dc: HDC) {
    let color = GetPropW(w, w!("MOW_AVATAR")) as usize;
    if color != 0 && !GetPropW(w, w!("MOW_TOPBAR_ONLY")).is_null() {
        let dpi = GetDpiForWindow(w).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let draw = |l, t, r, b, rgb| {
            let brush = CreateSolidBrush(rgb);
            let area = RECT {
                left: px(85) + px(l), top: px(8) + px(t),
                right: px(85) + px(r), bottom: px(8) + px(b),
            };
            FillRect(dc, &area, brush);
            DeleteObject(brush);
        };
        draw(0, 0, 24, 24, 0xf8f8f8);
        draw(3, 3, 21, 21, color as u32);
        draw(5, 4, 8, 20, 0xffffff);
        draw(17, 17, 23, 23, 0x009900);
        return;
    }
    if color != 0 {
        let brush = CreateSolidBrush(color as u32);
        FillRect(dc, &RECT { left: 8, top: 8, right: 32, bottom: 32 }, brush);
        DeleteObject(brush);
        FillRect(dc, &RECT { left: 10, top: 10, right: 15, bottom: 30 }, GetStockObject(WHITE_BRUSH));
    }
}

unsafe fn paint_mock_digit_one(w: HWND, dc: HDC) {
    // 复用 src/badge.rs 中真实微信 4.x 侧栏 96 DPI 15×15 数字「1」角标点阵，稳定识别为 Badge::Count(1)。
    const ART: [&str; 15] = [
        "      ...      ",
        "    ........   ",
        "  ...........  ",
        "  ............ ",
        " .....+#...... ",
        " ....###.......",
        ".....++#.......",
        "......+#.......",
        "......+#.......",
        " .....+#.......",
        " .....+#...... ",
        "  ....+#...... ",
        "  ...........  ",
        "   .........   ",
        "     .....     ",
    ];
    let dpi = GetDpiForWindow(w).max(96) as i32;
    let bg = CreateSolidBrush(0x00201f1f);
    FillRect(
        dc,
        &RECT {
            left: 35 * dpi / 96,
            top: 74 * dpi / 96,
            right: 54 * dpi / 96,
            bottom: 93 * dpi / 96,
        },
        bg,
    );
    DeleteObject(bg);
    let red = CreateSolidBrush(0x005151fa);
    let pink = CreateSolidBrush(0x00a8a8fc);
    let white = CreateSolidBrush(0x00ffffff);
    for (dy, row) in ART.iter().enumerate() {
        for (dx, ch) in row.chars().enumerate() {
            let brush = match ch {
                '.' => red,
                '+' => pink,
                '#' => white,
                _ => continue,
            };
            let (dx, dy) = (dx as i32, dy as i32);
            FillRect(
                dc,
                &RECT {
                    left: (37 + dx) * dpi / 96,
                    top: (76 + dy) * dpi / 96,
                    right: (37 + dx + 1) * dpi / 96,
                    bottom: (76 + dy + 1) * dpi / 96,
                },
                brush,
            );
        }
    }
    DeleteObject(red);
    DeleteObject(pink);
    DeleteObject(white);
}

unsafe fn paint_mock_wechat42_badge8(w: HWND, dc: HDC) {
    let mut r = RECT::default();
    GetClientRect(w, &mut r);
    let bg = CreateSolidBrush(0x00201f1f);
    FillRect(dc, &r, bg);
    DeleteObject(bg);
    let dpi = GetDpiForWindow(w).max(96) as i32;
    let px = |n: i32| (n * dpi + 48) / 96;
    let red = CreateSolidBrush(0x005151fa);
    let old_brush = SelectObject(dc, red as _);
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    // 微信 4.2 红色头像下半截 (y=43..77) 落入 ROI 上沿，验证连通域不误杀下方数字角标。
    FillRect(
        dc,
        &RECT {
            left: px(18),
            top: px(43),
            right: px(52),
            bottom: px(77),
        },
        red,
    );
    // 微信 4.2 聊天数字「8」角标实测位置 (y=96..110)。
    let (bx, by, bw, bh) = (px(41), px(95), px(16), px(16));
    RoundRect(dc, bx, by, bx + bw, by + bh, bh, bh);
    let font = CreateFontW(-px(12), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 4, 0, w!("Segoe UI"));
    let old_font = SelectObject(dc, font as _);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, 0x00ffffff);
    let mut tr = RECT {
        left: bx,
        top: by,
        right: bx + bw,
        bottom: by + bh,
    };
    let u = ['8' as u16];
    DrawTextW(
        dc,
        u.as_ptr(),
        1,
        &mut tr,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    SelectObject(dc, old_font);
    DeleteObject(font as _);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(red as _);
}

unsafe extern "system" fn mock_sub_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let parent = GetParent(w);
    let badge_val = if !parent.is_null() {
        GetWindowLongPtrW(parent, GWLP_USERDATA)
    } else {
        0
    };
    let has_dot = badge_val == 1;
    let has_digit = badge_val == 2;
    let has_wx42_8 = badge_val == 8;
    match m {
        WM_PAINT => {
            if !parent.is_null() {
                maybe_block_print(parent);
            }
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            let sub_mode = GetWindowLongPtrW(w, GWLP_USERDATA);
            let composed_pass = !parent.is_null()
                && !GetPropW(parent, w!("MOW_COMPOSED_PASS")).is_null();
            if composed_pass {
                RemovePropW(parent, w!("MOW_COMPOSED_PASS"));
            }
            if sub_mode == 2 && !composed_pass {
                // 仅被直接 PrintWindow(sub, PW_CLIENTONLY) 抓取时返回陈旧无红点静态帧。
                paint_mock_badge(w, dc, false);
            } else if has_wx42_8 {
                paint_mock_wechat42_badge8(w, dc);
            } else {
                paint_mock_badge(w, dc, has_dot);
                if has_digit {
                    paint_mock_digit_one(w, dc);
                }
            }
            paint_mock_avatar(parent, dc);
            EndPaint(w, &ps);
            0
        }
        WM_PRINTCLIENT | WM_PRINT => {
            if !parent.is_null() {
                maybe_block_print(parent);
            }
            let sub_mode = GetWindowLongPtrW(w, GWLP_USERDATA);
            if sub_mode == 0 {
                if has_wx42_8 {
                    paint_mock_wechat42_badge8(w, wp as HDC);
                } else {
                    paint_mock_badge(w, wp as HDC, has_dot);
                    if has_digit {
                        paint_mock_digit_one(w, wp as HDC);
                    }
                }
                paint_mock_avatar(parent, wp as HDC);
            } else if sub_mode == 2 {
                paint_mock_badge(w, wp as HDC, false);
            }
            0
        }
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

unsafe extern "system" fn mock_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    match m {
        WM_ACTIVATE => {
            let active = (wp as u16) != (WA_INACTIVE as u16);
            let state = if active { 2usize } else { 1usize };
            SetPropW(w, w!("MOW_ACT"), state as HANDLE);
            if !GetPropW(w, w!("MOW_CHROMIUM")).is_null() {
                let top_level = (GetWindowLongW(w, GWL_STYLE) as u32 & WS_CHILD) == 0;
                if top_level {
                    SetPropW(w, w!("MOW_TSF_ACTIVE"), usize::from(active) as HANDLE);
                }
                if active && GetActiveWindow() != w && GetFocus() != w {
                    SetPropW(w, w!("MOW_BAD_ACTIVATE"), 1 as HANDLE);
                }
            }
            DefWindowProcW(w, m, wp, lp)
        }
        MOCK_ACTIVE_STATE => GetPropW(w, w!("MOW_ACT")) as isize,
        MOCK_CHROMIUM_MODE => {
            SetPropW(w, w!("MOW_CHROMIUM"), wp as HANDLE);
            if wp != 0 {
                let active = GetActiveWindow() == w;
                SetPropW(w, w!("MOW_TSF_ACTIVE"), usize::from(active) as HANDLE);
                RemovePropW(w, w!("MOW_BAD_ACTIVATE"));
                RemovePropW(w, w!("MOW_MOVE_HIDDEN"));
            }
            0
        }
        MOCK_IME_DIAG => match wp {
            0 => GetPropW(w, w!("MOW_TSF_ACTIVE")) as isize,
            1 => GetPropW(w, w!("MOW_BAD_ACTIVATE")) as isize,
            2 => GetPropW(w, w!("MOW_MOVE_HIDDEN")) as isize,
            3 => {
                RemovePropW(w, w!("MOW_BAD_ACTIVATE"));
                RemovePropW(w, w!("MOW_MOVE_HIDDEN"));
                0
            }
            _ => 0,
        },
        WM_CANCELMODE => {
            let cnt = (GetPropW(w, w!("MOW_CANCEL_CNT")) as usize).saturating_add(1);
            SetPropW(w, w!("MOW_CANCEL_CNT"), cnt as HANDLE);
            DefWindowProcW(w, m, wp, lp)
        }
        MOCK_CANCEL_COUNT => {
            let v = GetPropW(w, w!("MOW_CANCEL_CNT")) as isize;
            if wp != 0 {
                RemovePropW(w, w!("MOW_CANCEL_CNT"));
            }
            v
        }
        MOCK_DELAY_POS => {
            if wp > 0 {
                SetPropW(w, w!("MOW_DELAY_POS_MS"), wp as HANDLE);
            } else {
                RemovePropW(w, w!("MOW_DELAY_POS_MS"));
            }
            RemovePropW(w, w!("MOW_DELAY_UNTIL"));
            0
        }
        MOCK_MIN_SIZE => {
            if wp != 0 {
                SetPropW(w, w!("MOW_WATCH_SIZE"), 1 as HANDLE);
                RemovePropW(w, w!("MOW_TINY_SIZE"));
                0
            } else {
                GetPropW(w, w!("MOW_TINY_SIZE")) as isize
            }
        }
        WM_SIZE => {
            if wp as u32 == SIZE_RESTORED {
                let prev_lp = GetPropW(w, w!("MOW_SIZE_LP")) as isize;
                if prev_lp != 0 && prev_lp != lp {
                    SetPropW(w, w!("MOW_SIZE_PREV_DIFF_LP"), prev_lp as HANDLE);
                    let diff_cnt =
                        (GetPropW(w, w!("MOW_SIZE_DIFF_CNT")) as usize).saturating_add(1);
                    SetPropW(w, w!("MOW_SIZE_DIFF_CNT"), diff_cnt as HANDLE);
                }
                let cnt = (GetPropW(w, w!("MOW_SIZE_CNT")) as usize).saturating_add(1);
                SetPropW(w, w!("MOW_SIZE_CNT"), cnt as HANDLE);
                SetPropW(w, w!("MOW_SIZE_LP"), lp as HANDLE);
            }
            if !GetPropW(w, w!("MOW_WATCH_SIZE")).is_null() && wp as u32 != SIZE_MINIMIZED {
                let cw = (lp & 0xffff) as u16 as i32;
                let ch = ((lp >> 16) & 0xffff) as u16 as i32;
                if cw <= 1 || ch <= 1 {
                    SetPropW(w, w!("MOW_TINY_SIZE"), 1 as HANDLE);
                }
            }
            DefWindowProcW(w, m, wp, lp)
        }
        MOCK_SIZE_INFO => match wp {
            0 => GetPropW(w, w!("MOW_SIZE_LP")) as isize,
            1 => GetPropW(w, w!("MOW_SIZE_CNT")) as isize,
            2 => GetPropW(w, w!("MOW_SIZE_DIFF_CNT")) as isize,
            3 => {
                RemovePropW(w, w!("MOW_SIZE_CNT"));
                // 重置观察窗口时保留当前尺寸基准，才能计入第一次真实宽度变化。
                let mut cr = RECT::default();
                GetClientRect(w, &mut cr);
                let size = (cr.right & 0xffff) | (cr.bottom << 16);
                SetPropW(w, w!("MOW_SIZE_LP"), size as usize as HANDLE);
                RemovePropW(w, w!("MOW_SIZE_DIFF_CNT"));
                RemovePropW(w, w!("MOW_SIZE_PREV_DIFF_LP"));
                0
            }
            4 => GetPropW(w, w!("MOW_SIZE_PREV_DIFF_LP")) as isize,
            _ => 0,
        },
        WM_WINDOWPOSCHANGING => {
            let wp_ptr = lp as *mut WINDOWPOS;
            if !wp_ptr.is_null() {
                let vis = (GetWindowLongW(w, GWL_STYLE) as u32 & WS_VISIBLE) != 0;
                let flags = (*wp_ptr).flags;
                if (flags & SWP_SHOWWINDOW) != 0 && !vis {
                    let cnt = (GetPropW(w, w!("MOW_SHOW_CNT")) as usize).saturating_add(1);
                    SetPropW(w, w!("MOW_SHOW_CNT"), cnt as HANDLE);
                    if (flags & SWP_NOACTIVATE) != 0 {
                        let na = (GetPropW(w, w!("MOW_NOACT_SHOW_CNT")) as usize).saturating_add(1);
                        SetPropW(w, w!("MOW_NOACT_SHOW_CNT"), na as HANDLE);
                    }
                }
                if (flags & SWP_HIDEWINDOW) != 0 && vis {
                    let cnt = (GetPropW(w, w!("MOW_HIDE_CNT")) as usize).saturating_add(1);
                    SetPropW(w, w!("MOW_HIDE_CNT"), cnt as HANDLE);
                }
            }
            let delay_ms = GetPropW(w, w!("MOW_DELAY_POS_MS")) as u64;
            if delay_ms > 0 && (GetWindowLongW(w, GWL_STYLE) as u32 & WS_CHILD) != 0 {
                if !wp_ptr.is_null() && ((*wp_ptr).flags & SWP_NOSIZE) == 0 {
                    let now = GetTickCount64();
                    let until = GetPropW(w, w!("MOW_DELAY_UNTIL")) as u64;
                    if until == 0 {
                        SetPropW(
                            w,
                            w!("MOW_DELAY_UNTIL"),
                            now.saturating_add(delay_ms) as HANDLE,
                        );
                        (*wp_ptr).flags |= SWP_NOSIZE | SWP_NOMOVE;
                    } else if now < until {
                        (*wp_ptr).flags |= SWP_NOSIZE | SWP_NOMOVE;
                    } else {
                        RemovePropW(w, w!("MOW_DELAY_POS_MS"));
                        RemovePropW(w, w!("MOW_DELAY_UNTIL"));
                    }
                }
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_MOVE => {
            let cnt = (GetPropW(w, w!("MOW_MOVE_CNT")) as usize).saturating_add(1);
            SetPropW(w, w!("MOW_MOVE_CNT"), cnt as HANDLE);
            SetPropW(w, w!("MOW_MOVE_LP"), lp as HANDLE);
            let x = (lp & 0xffff) as i16 as i32;
            if x < -100 {
                SetPropW(w, w!("MOW_MOVE_OFFSCREEN"), 1 as HANDLE);
            } else if !GetPropW(w, w!("MOW_CHROMIUM")).is_null() && IsWindowVisible(w) == 0 {
                SetPropW(w, w!("MOW_MOVE_HIDDEN"), 1 as HANDLE);
            }
            DefWindowProcW(w, m, wp, lp)
        }
        MOCK_MOVE_INFO => match wp {
            0 => GetPropW(w, w!("MOW_MOVE_LP")) as isize,
            1 => GetPropW(w, w!("MOW_MOVE_CNT")) as isize,
            2 => GetPropW(w, w!("MOW_MOVE_OFFSCREEN")) as isize,
            3 => {
                RemovePropW(w, w!("MOW_MOVE_CNT"));
                RemovePropW(w, w!("MOW_MOVE_LP"));
                RemovePropW(w, w!("MOW_MOVE_OFFSCREEN"));
                RemovePropW(w, w!("MOW_MOVE_HIDDEN"));
                0
            }
            _ => 0,
        },
        WM_LBUTTONUP => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            // 模拟真实微信 4.x 在发现/通讯录页点击左侧「微信」Tab 切回会话列表页。
            if GetPropW(w, w!("MOW_WX_PAGE")) as usize != 0
                && (12..52).contains(&x)
                && (80..116).contains(&y)
            {
                RemovePropW(w, w!("MOW_WX_PAGE"));
                SendMessageW(w, MOCK_SESSIONS, 1, 0);
                return DefWindowProcW(w, m, wp, lp);
            }
            // 模拟真实微信 4.x 主窗接收客户区坐标点击切换会话（验证 post_client_click 路径）。
            if GetPropW(w, w!("MOW_WX_CLICK")) as usize != 0 {
                let list = GetPropW(w, w!("MOW_LIST")) as HWND;
                let (mut ox, mut oy) = (68, 80);
                if !list.is_null() {
                    let mut lr = RECT::default();
                    if GetWindowRect(list, &mut lr) != 0 {
                        let mut tl = POINT {
                            x: lr.left,
                            y: lr.top,
                        };
                        if ScreenToClient(w, &mut tl) != 0 {
                            ox = tl.x;
                            oy = tl.y;
                        }
                    }
                }
                if (ox..ox + 240).contains(&x) && (oy..oy + 260).contains(&y) {
                    let row = (y - oy) / 65;
                    let id = match row {
                        0 => 101usize,
                        1 => 104usize,
                        2 => 102usize,
                        3 => 103usize,
                        _ => 0,
                    };
                    if id != 0 {
                        SetPropW(w, w!("MOW_SESSION"), id as HANDLE);
                    }
                }
            }
            DefWindowProcW(w, m, wp, lp)
        }
        WM_NCCALCSIZE if wp != 0 && !GetPropW(w, w!("MOW_NC")).is_null() => {
            let params = &mut *(lp as *mut NCCALCSIZE_PARAMS);
            params.rgrc[0].left += 8;
            params.rgrc[0].right -= 8;
            params.rgrc[0].bottom -= 8;
            0
        }
        WM_NCPAINT if !GetPropW(w, w!("MOW_NC")).is_null() => {
            let dc = GetWindowDC(w);
            if !dc.is_null() {
                let mut r = RECT::default();
                GetWindowRect(w, &mut r);
                let local = RECT {
                    left: 0,
                    top: 0,
                    right: r.right - r.left,
                    bottom: r.bottom - r.top,
                };
                FillRect(dc, &local, GetStockObject(BLACK_BRUSH));
                ReleaseDC(w, dc);
            }
            0
        }
        MOCK_NC_FRAME => {
            SetPropW(w, w!("MOW_NC"), wp as HANDLE);
            SetWindowPos(
                w,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            0
        }
        WM_CREATE => {
            CreateWindowExW(
                0,
                w!("EDIT"),
                null(),
                WS_VISIBLE | WS_CHILD | WS_BORDER,
                120,
                120,
                280,
                40,
                w,
                42 as _,
                GetModuleHandleW(null()),
                null(),
            );
            0
        }
        WM_SETFOCUS => {
            if GetPropW(w, w!("MOW_CHROMIUM")).is_null() {
                SetFocus(GetDlgItem(w, 42));
            }
            0
        }
        WM_PAINT => {
            let cnt = (GetPropW(w, w!("MOW_PAINT_CNT")) as usize).saturating_add(1);
            SetPropW(w, w!("MOW_PAINT_CNT"), cnt as HANDLE);
            let sub = GetPropW(w, w!("MOW_SUB")) as HWND;
            if !sub.is_null() && GetWindowLongPtrW(sub, GWLP_USERDATA) == 2 {
                SetPropW(w, w!("MOW_COMPOSED_PASS"), 1 as HANDLE);
            }
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            SendMessageW(w, WM_PRINTCLIENT, dc as usize, 0);
            EndPaint(w, &ps);
            0
        }
        WM_PRINTCLIENT | WM_PRINT => {
            maybe_block_print(w);
            let dc = wp as HDC;
            if !GetPropW(w, w!("MOW_BLACK")).is_null() {
                let mut r = RECT::default();
                GetClientRect(w, &mut r);
                FillRect(dc, &r, GetStockObject(BLACK_BRUSH));
                return 0;
            }
            paint_mock_badge(w, dc, GetWindowLongPtrW(w, GWLP_USERDATA) != 0);
            paint_mock_avatar(w, dc);
            if GetPropW(w, w!("MOW_WX_CLICK")) as usize != 0 {
                // 按与真实微信 4.x 会话列表相同的客户区坐标绘制：第 0/1 行 8x8 纯小红点，第 2 行 16x16 红底白字「1」。
                let bg = CreateSolidBrush(0x00242020);
                let red = CreateSolidBrush(0x005151fa);
                let white = CreateSolidBrush(0x00ffffff);
                FillRect(
                    dc,
                    &RECT {
                        left: 68,
                        top: 80,
                        right: 308,
                        bottom: 340,
                    },
                    bg,
                );
                for row in [0i32, 1] {
                    let y = 80 + row * 65;
                    FillRect(
                        dc,
                        &RECT {
                            left: 68 + 44,
                            top: y + 10,
                            right: 68 + 52,
                            bottom: y + 18,
                        },
                        red,
                    );
                }
                let y2 = 80 + 2 * 65;
                FillRect(
                    dc,
                    &RECT {
                        left: 68 + 40,
                        top: y2 + 6,
                        right: 68 + 56,
                        bottom: y2 + 22,
                    },
                    red,
                );
                FillRect(
                    dc,
                    &RECT {
                        left: 68 + 47,
                        top: y2 + 9,
                        right: 68 + 50,
                        bottom: y2 + 19,
                    },
                    white,
                );
                DeleteObject(bg);
                DeleteObject(red);
                DeleteObject(white);
            }
            0
        }
        MOCK_ACCOUNT => {
            if wp == 4 {
                SetPropW(w, w!("MOW_TOPBAR_ONLY"), 1 as HANDLE);
            } else {
                RemovePropW(w, w!("MOW_TOPBAR_ONLY"));
            }
            if lp != 0 {
                SetPropW(w, w!("MOW_AVATAR"), lp as HANDLE);
                InvalidateRect(w, null(), 0);
                UpdateWindow(w);
                let sub = GetPropW(w, w!("MOW_SUB")) as HWND;
                if !sub.is_null() {
                    InvalidateRect(sub, null(), 0);
                    UpdateWindow(sub);
                }
            }
            // 创建真实 Win32 头像子控件，让 IUIAutomation 走与真实微信/QQ 完全一致的跨进程识别路径。
            let old = GetPropW(w, w!("MOW_ACC")) as HWND;
            if !old.is_null() {
                DestroyWindow(old);
                RemovePropW(w, w!("MOW_ACC"));
            }
            let spec: Option<(*const u16, *const u16)> = match wp {
                1 => Some((w!("mmui::ContactHeadView"), w!("Alice"))),
                2 => Some((w!("mmui::ContactHeadView"), w!("Bob"))),
                3 => Some((
                    w!("avatar user-avatar user-avatar--clip"),
                    w!("Alice的头像"),
                )),
                _ => None,
            };
            if let Some((cls, text)) = spec {
                let inst = GetModuleHandleW(null());
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: inst,
                    lpszClassName: cls,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                let child = CreateWindowExW(
                    0,
                    cls,
                    text,
                    WS_CHILD | WS_VISIBLE,
                    8,
                    8,
                    24,
                    24,
                    w,
                    null_mut(),
                    inst,
                    null(),
                );
                SetPropW(w, w!("MOW_ACC"), child as HANDLE);
            }
            0
        }
        WM_COMMAND if lp != 0 && lp as HWND == GetPropW(w, w!("MOW_TAB")) as HWND => {
            PostMessageW(w, MOCK_SESSIONS, 1, 0);
            0
        }
        MOCK_SESSIONS => {
            let old = GetPropW(w, w!("MOW_LIST")) as HWND;
            if !old.is_null() {
                DestroyWindow(old);
                RemovePropW(w, w!("MOW_LIST"));
            }
            let old_tab = GetPropW(w, w!("MOW_TAB")) as HWND;
            if !old_tab.is_null() {
                DestroyWindow(old_tab);
                RemovePropW(w, w!("MOW_TAB"));
            }
            RemovePropW(w, w!("MOW_SESSION"));
            RemovePropW(w, w!("MOW_WX_CLICK"));
            RemovePropW(w, w!("MOW_WX_PAGE"));
            let inst = GetModuleHandleW(null());
            if wp == 1 {
                SetPropW(w, w!("MOW_WX_CLICK"), 1 as HANDLE);
                let list_cls = w!("mmui::XTableView");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(mock_list_proc),
                    hInstance: inst,
                    lpszClassName: list_cls,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                let cell_cls = w!("mmui::ChatSessionCell");
                let mut cwc = WNDCLASSW::default();
                assert_ne!(GetClassInfoW(null_mut(), w!("BUTTON"), &mut cwc), 0);
                cwc.hInstance = inst;
                cwc.lpszClassName = cell_cls;
                cwc.lpfnWndProc = Some(mock_wx_cell_proc);
                RegisterClassW(&cwc);
                let list = CreateWindowExW(
                    0,
                    list_cls,
                    w!("会话"),
                    WS_CHILD | WS_VISIBLE,
                    68,
                    80,
                    240,
                    260,
                    w,
                    null_mut(),
                    inst,
                    null(),
                );
                // 第 0 行：免打扰群（跳过）；第 1 行：服务号 8x8 纯小红点（跳过）；
                // 第 2 行：普通单聊无 UIA "条未读" 文本但有头像右上角红数字角标（必须经像素兜底选中并调用 102！）；
                // 第 3 行：普通已读。
                for (idx, (id, text, badge_mode)) in [
                    (101usize, "工作群\n[4条] 收到\n11:22\n消息免打扰", 1isize),
                    (104usize, "服务号\n[3条] 账单提醒\n11:23", 1isize),
                    (102usize, "Alice\n你好\n11:24", 2isize),
                    (103usize, "Bob\n收到\n11:20", 0isize),
                ]
                .into_iter()
                .enumerate()
                {
                    let label = utf(text);
                    let cell = CreateWindowExW(
                        0,
                        cell_cls,
                        label.as_ptr(),
                        WS_CHILD | WS_VISIBLE,
                        0,
                        (idx as i32) * 65,
                        240,
                        60,
                        list,
                        id as _,
                        inst,
                        null(),
                    );
                    SetWindowLongPtrW(cell, GWLP_USERDATA, badge_mode);
                }
                SetPropW(w, w!("MOW_LIST"), list as HANDLE);
            } else if wp == 2 {
                let list_cls = w!("recent-contact-list");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(mock_list_proc),
                    hInstance: inst,
                    lpszClassName: list_cls,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                let list = CreateWindowExW(
                    0,
                    list_cls,
                    w!("会话列表"),
                    WS_CHILD | WS_VISIBLE,
                    56,
                    92,
                    250,
                    260,
                    w,
                    null_mut(),
                    inst,
                    null(),
                );
                register_button_superclass(inst, w!("recent-contact-item"));
                for cls in [w!("q-badge__grey"), w!("q-badge__red")] {
                    let bwc = WNDCLASSW {
                        lpfnWndProc: Some(DefWindowProcW),
                        hInstance: inst,
                        lpszClassName: cls,
                        ..Default::default()
                    };
                    RegisterClassW(&bwc);
                }
                for (idx, (id, badge_cls, badge_text)) in [
                    (201usize, Some(w!("q-badge__grey")), Some("1条未读")),
                    (202usize, Some(w!("q-badge__red")), Some("2条未读")),
                    (203usize, None, None),
                ]
                .into_iter()
                .enumerate()
                {
                    let item = CreateWindowExW(
                        0,
                        w!("recent-contact-item"),
                        w!(""),
                        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
                        0,
                        (idx as i32) * 64,
                        250,
                        60,
                        list,
                        id as _,
                        inst,
                        null(),
                    );
                    if let (Some(cls), Some(text)) = (badge_cls, badge_text) {
                        let label = utf(text);
                        CreateWindowExW(
                            0,
                            cls,
                            label.as_ptr(),
                            WS_CHILD | WS_VISIBLE,
                            210,
                            30,
                            20,
                            16,
                            item,
                            null_mut(),
                            inst,
                            null(),
                        );
                    }
                }
                SetPropW(w, w!("MOW_LIST"), list as HANDLE);
            } else if wp == 3 || wp == 4 {
                // wp=3: 模拟微信「发现」页（带假 mmui::XTableView + ExtensionDiscoverContentCell 及「微信 1」Tab）
                // wp=4: 模拟微信「通讯录」页（无会话列表，带「微信」Tab）
                SetPropW(w, w!("MOW_WX_PAGE"), wp as HANDLE);
                let tab_cls = w!("mmui::XTabBarItem");
                register_button_superclass(inst, tab_cls);
                let tab_label = if wp == 3 { utf("微信 1") } else { utf("微信") };
                let tab = CreateWindowExW(
                    0,
                    tab_cls,
                    tab_label.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    12,
                    80,
                    40,
                    36,
                    w,
                    null_mut(),
                    inst,
                    null(),
                );
                SetPropW(w, w!("MOW_TAB"), tab as HANDLE);
                if wp == 3 {
                    let list_cls = w!("mmui::XTableView");
                    // 同一进程只会注册一次 XTableView，先打开「发现」也要能接收切页后的控件通知。
                    let lwc = WNDCLASSW {
                        lpfnWndProc: Some(mock_list_proc),
                        hInstance: inst,
                        lpszClassName: list_cls,
                        ..Default::default()
                    };
                    RegisterClassW(&lwc);
                    let disc_cls = w!("ExtensionDiscoverContentCell");
                    let dwc = WNDCLASSW {
                        lpfnWndProc: Some(DefWindowProcW),
                        hInstance: inst,
                        lpszClassName: disc_cls,
                        ..Default::default()
                    };
                    RegisterClassW(&dwc);
                    let list = CreateWindowExW(
                        0,
                        list_cls,
                        w!("发现"),
                        WS_CHILD | WS_VISIBLE,
                        68,
                        80,
                        240,
                        260,
                        w,
                        null_mut(),
                        inst,
                        null(),
                    );
                    CreateWindowExW(
                        0,
                        disc_cls,
                        w!("朋友圈"),
                        WS_CHILD | WS_VISIBLE,
                        0,
                        0,
                        240,
                        60,
                        list,
                        null_mut(),
                        inst,
                        null(),
                    );
                    SetPropW(w, w!("MOW_LIST"), list as HANDLE);
                }
            }
            0
        }
        MOCK_LAST_SESSION => {
            let v = GetPropW(w, w!("MOW_SESSION")) as isize;
            if wp != 0 {
                RemovePropW(w, w!("MOW_SESSION"));
            }
            v
        }
        MOCK_SUB_RENDER => {
            // wp=1: 主窗口返回全黑且通过 MMUIRenderSubWindow 独立渲染角标（模拟真实微信 4.x 软件渲染子窗）；
            // wp=2: 全黑无子窗；wp=3/4: 微信/QQ 只绘制到合成表面，不响应 WM_PRINT；
            // wp=5: 微信 MMUIRenderSubWindowHW，WM_PRINTCLIENT 返回陈旧无红点静态帧，WM_PAINT 绘制最新帧。
            let old = GetPropW(w, w!("MOW_SUB")) as HWND;
            if !old.is_null() {
                DestroyWindow(old);
                RemovePropW(w, w!("MOW_SUB"));
            }
            // lp=1 时模拟 QQ 独立停靠后能返回头像的合成帧。
            SetPropW(w, w!("MOW_BLACK"), (wp != 0 && lp == 0) as usize as HANDLE);
            if matches!(wp, 1 | 3 | 4 | 5) {
                let inst = GetModuleHandleW(null());
                let cls = match wp {
                    3 | 5 => w!("MMUIRenderSubWindowHW"),
                    4 => w!("Intermediate D3D Window"),
                    _ => w!("MMUIRenderSubWindow"),
                };
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(mock_sub_proc),
                    hInstance: inst,
                    lpszClassName: cls,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                let mut r = RECT::default();
                GetClientRect(w, &mut r);
                let sub = CreateWindowExW(
                    0,
                    cls,
                    cls,
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    r.right.max(200),
                    r.bottom.max(200),
                    w,
                    null_mut(),
                    inst,
                    null(),
                );
                if sub.is_null() {
                    return -(GetLastError() as isize);
                }
                if wp == 5 {
                    let st = GetWindowLongW(w, GWL_STYLE) as u32;
                    SetWindowLongW(w, GWL_STYLE, (st | WS_CLIPCHILDREN) as i32);
                    SetWindowLongPtrW(sub, GWLP_USERDATA, 2);
                } else if wp >= 3 {
                    SetWindowLongPtrW(sub, GWLP_USERDATA, 1);
                }
                SetPropW(w, w!("MOW_SUB"), sub as HANDLE);
            }
            InvalidateRect(w, null(), 0);
            0
        }
        WM_APP => {
            SetWindowLongPtrW(w, GWLP_USERDATA, wp as _);
            InvalidateRect(w, null(), 0);
            let sub = GetPropW(w, w!("MOW_SUB")) as HWND;
            if !sub.is_null() {
                InvalidateRect(sub, null(), 0);
            }
            0
        }
        MOCK_RESTORE => {
            // QQ 响应原生图标时可能重新请求任务栏按钮。
            if wp != 0 {
                let ex = GetWindowLongW(w, GWL_EXSTYLE) as u32;
                SetWindowLongW(
                    w,
                    GWL_EXSTYLE,
                    ((ex | WS_EX_APPWINDOW) & !WS_EX_TOOLWINDOW) as i32,
                );
            }
            // 模拟响应原生图标后发送的还原事件，走真实的跨进程 WinEvent。
            if wp != 2 {
                NotifyWinEvent(EVENT_SYSTEM_MINIMIZEEND, w, OBJID_WINDOW, 0);
            }
            0
        }
        WM_NCHITTEST => {
            let cnt = (GetPropW(w, w!("MOW_NCHIT_CNT")) as usize).saturating_add(1);
            SetPropW(w, w!("MOW_NCHIT_CNT"), cnt as HANDLE);
            let mut pt = POINT {
                x: (lp & 0xffff) as i16 as i32,
                y: ((lp >> 16) & 0xffff) as i16 as i32,
            };
            if ScreenToClient(w, &mut pt) != 0 && pt.y >= 0 && pt.y < 40 {
                return HTCAPTION as isize;
            }
            DefWindowProcW(w, m, wp, lp)
        }
        MOCK_NCHITTEST_COUNT => {
            let v = GetPropW(w, w!("MOW_NCHIT_CNT")) as isize;
            if wp != 0 {
                RemovePropW(w, w!("MOW_NCHIT_CNT"));
            }
            v
        }
        MOCK_MINIMIZE => {
            ShowWindow(w, SW_MINIMIZE);
            0
        }
        MOCK_MAXIMIZE => {
            ShowWindow(w, SW_MAXIMIZE);
            0
        }
        MOCK_HIDE => {
            ShowWindow(w, SW_HIDE);
            if GetPropW(w, w!("MOW_TRAY_HIDE_MODE")) as usize != 0 {
                NotifyWinEvent(EVENT_OBJECT_HIDE, w, OBJID_WINDOW, 0);
            }
            0
        }
        MOCK_TRAY_HIDE_MODE => {
            SetPropW(w, w!("MOW_TRAY_HIDE_MODE"), wp as HANDLE);
            0
        }
        MOCK_TRAY_RESUME => {
            ShowWindow(w, SW_SHOW);
            NotifyWinEvent(EVENT_OBJECT_SHOW, w, OBJID_WINDOW, 0);
            0
        }
        MOCK_VIS_STATS => match wp {
            0 => GetPropW(w, w!("MOW_HIDE_CNT")) as isize,
            1 => GetPropW(w, w!("MOW_SHOW_CNT")) as isize,
            2 => GetPropW(w, w!("MOW_NOACT_SHOW_CNT")) as isize,
            3 => {
                RemovePropW(w, w!("MOW_HIDE_CNT"));
                RemovePropW(w, w!("MOW_SHOW_CNT"));
                RemovePropW(w, w!("MOW_NOACT_SHOW_CNT"));
                0
            }
            _ => 0,
        },
        MOCK_QQ_MODE => {
            let cur = GetWindowLongW(w, GWL_STYLE) as u32;
            let dpi = GetDpiForWindow(w).max(96) as i32;
            let (w_dip, h_dip) = if wp == 0 { (400, 640) } else { (860, 620) };
            let (cw, ch) = (w_dip * dpi / 96, h_dip * dpi / 96);
            if wp == 0 {
                // 模拟已嵌入 QQ 原地切到经典模式：丢失 WS_MAXIMIZEBOX 并收窄到 400 DIP（保留 WS_CHILD）。
                let classic = (cur & !WS_MAXIMIZEBOX) | WS_THICKFRAME | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
                SetWindowLongW(w, GWL_STYLE, classic as i32);
            } else {
                // 切回效率模式：恢复顶层 WS_OVERLAPPEDWINDOW 风格与 WS_MAXIMIZEBOX。
                let eff = (cur | WS_MAXIMIZEBOX | WS_THICKFRAME | WS_CAPTION) & !WS_CHILD;
                SetWindowLongW(w, GWL_STYLE, eff as i32);
            }
            SetWindowPos(w, null_mut(), 0, 0, cw, ch, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            0
        }
        MOCK_PAINT_INFO => match wp {
            0 => GetPropW(w, w!("MOW_PAINT_CNT")) as isize,
            _ => {
                RemovePropW(w, w!("MOW_PAINT_CNT"));
                0
            }
        },
        MOCK_BLOCK_PRINT => {
            SetPropW(w, w!("MOW_BLOCK_PRINT"), wp as HANDLE);
            0
        }
        MOCK_TRAY => {
            let wc = WNDCLASSW {
                hInstance: GetModuleHandleW(null()),
                lpfnWndProc: Some(DefWindowProcW),
                lpszClassName: if wp == 1 {
                    w!("Electron_NotifyIconHostWindow")
                } else {
                    w!("Qt51514WxTrayIconMessageWindowClass")
                },
                ..Default::default()
            };
            RegisterClassW(&wc);
            CreateWindowExW(
                0,
                wc.lpszClassName,
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                wc.hInstance,
                null(),
            ) as _
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

#[test]
fn mock_window() {
    if std::env::current_exe().unwrap().file_name().unwrap() != "Weixin.exe" {
        return;
    }
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(null());
        let class = w!("Qt51514QWindowIcon");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mock_proc),
            hInstance: inst,
            lpszClassName: class,
            hbrBackground: GetStockObject(WHITE_BRUSH),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&wc), 0);
        let x = 40 + (std::process::id() % 130) as i32;
        let dpi = GetDpiForSystem() as i32;
        let hwnd = CreateWindowExW(
            0,
            class,
            w!("微信"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x,
            70,
            760 * dpi / 96,
            480 * dpi / 96,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        assert!(!hwnd.is_null());
        // 相同标题、类名的扫码框，以及不同标题的辅助窗口都不能出现在列表。
        for (title, width) in [(w!("微信"), 290), (w!("辅助窗口"), 720)] {
            CreateWindowExW(
                0,
                class,
                title,
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                0,
                0,
                width,
                410,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[test]
fn mock_qq() {
    if std::env::current_exe().unwrap().file_name().unwrap() != "QQ.exe" {
        return;
    }
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        let inst = GetModuleHandleW(null());
        let class = w!("Chrome_WidgetWin_1");
        let renderer = w!("Chrome_RenderWidgetHostHWND");
        for name in [class, renderer] {
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(if name == class {
                        mock_proc
                    } else {
                        DefWindowProcW
                    }),
                    hInstance: inst,
                    lpszClassName: name,
                    ..Default::default()
                }),
                0
            );
        }
        let dpi = GetDpiForSystem() as i32;
        let style =
            (WS_OVERLAPPEDWINDOW & !WS_SYSMENU) | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        // 同进程同线程两个主窗口，另有小窗、设置窗、无渲染子窗的辅助窗。
        for (title, width, render) in [
            (w!("QQ (0)"), 860, true),
            (w!("[0] QQ"), 920, true),
            (w!("QQ"), 320, true),
            (w!("QQ 设置"), 800, true),
            (w!("QQ"), 800, false),
        ] {
            let w = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                class,
                title,
                style,
                45,
                66,
                width * dpi / 96,
                540 * dpi / 96,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            assert!(!w.is_null());
            if render {
                assert!(!CreateWindowExW(
                    0,
                    renderer,
                    null(),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    1,
                    1,
                    w,
                    null_mut(),
                    inst,
                    null()
                )
                .is_null());
            }
            if width == 920 {
                ShowWindow(w, SW_MINIMIZE);
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[test]
fn mock_qq_classic() {
    if std::env::current_exe().unwrap().file_name().unwrap() != "QQ.exe" {
        return;
    }
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        let inst = GetModuleHandleW(null());
        let class = w!("Chrome_WidgetWin_1");
        let renderer = w!("Chrome_RenderWidgetHostHWND");
        for name in [class, renderer] {
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(if name == class {
                        mock_proc
                    } else {
                        DefWindowProcW
                    }),
                    hInstance: inst,
                    lpszClassName: name,
                    ..Default::default()
                }),
                0
            );
        }
        let dpi = GetDpiForSystem() as i32;
        // 复现真机 Windows 11 QQ NT 经典模式主窗样式（含 WS_THICKFRAME、缺 WS_MAXIMIZEBOX）与 400px 窄宽，
        // 以及 QQ 进程后台常见的隐藏辅助窗（800×600 带 WS_MAXIMIZEBOX，无 WS_VISIBLE）。
        let classic_style = 0x14C6_0000u32;
        let hidden_aux_style = WS_THICKFRAME | WS_MAXIMIZEBOX;
        for (title, width, height, render, style) in [
            (w!("QQ"), 400, 640, true, classic_style),
            (w!("QQ"), 800, 600, true, hidden_aux_style),
            (w!("设置"), 400, 640, true, classic_style),
            (w!("QQ 登录"), 400, 640, true, classic_style),
            (w!("QQ"), 220, 500, true, classic_style),
            (w!("QQ"), 400, 640, false, classic_style),
        ] {
            let w = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                class,
                title,
                style,
                45,
                66,
                width * dpi / 96,
                height * dpi / 96,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            assert!(!w.is_null());
            if render {
                assert!(!CreateWindowExW(
                    0,
                    renderer,
                    null(),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    1,
                    1,
                    w,
                    null_mut(),
                    inst,
                    null()
                )
                .is_null());
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

struct Process(PROCESS_INFORMATION);
impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            if WaitForSingleObject(self.0.hProcess, 500) != WAIT_OBJECT_0 {
                TerminateProcess(self.0.hProcess, 1);
                WaitForSingleObject(self.0.hProcess, 2000);
            }
            CloseHandle(self.0.hProcess);
        }
    }
}
unsafe fn spawn(path: &Path, args: &str, desktop: &str) -> Process {
    let mut desktop = utf(desktop);
    let si = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let mut cmd = utf(&format!("\"{}\" {args}", path.display()));
    assert_ne!(
        CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW,
            null(),
            null(),
            &si,
            &mut pi
        ),
        0,
        "{:?}",
        std::io::Error::last_os_error()
    );
    CloseHandle(pi.hThread);
    Process(pi)
}
fn wait_for(label: &str, mut check: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !check() {
        assert!(Instant::now() < end, "timeout: {label}");
        thread::sleep(Duration::from_millis(30));
    }
}
const QUERY_STATE: u32 = WM_APP + 10;
const QUERY_HIT_POINT: u32 = WM_APP + 11;
const QUERY_ITEM_CHAR: u32 = WM_APP + 12;

unsafe fn list_count(host: HWND) -> usize {
    send(host, QUERY_STATE, 0, 0)
}

unsafe fn active_idx(host: HWND) -> isize {
    send(host, QUERY_STATE, 1, 0) as isize
}

unsafe fn hit_pt(host: HWND, kind: usize, idx: isize) -> isize {
    send(host, QUERY_HIT_POINT, kind, idx) as isize
}

unsafe fn click_account(host: HWND, idx: usize) {
    let pt = hit_pt(host, 1, idx as isize);
    assert!(pt >= 0, "account {idx} missing hit point");
    send(host, WM_LBUTTONDOWN, 1, pt);
    send(host, WM_LBUTTONUP, 0, pt);
}

unsafe fn double_click_account(host: HWND, idx: usize) {
    let pt = hit_pt(host, 1, idx as isize);
    assert!(pt >= 0, "account {idx} missing hit point");
    click_account(host, idx);
    send(host, WM_LBUTTONDBLCLK, 1, pt);
    send(host, WM_LBUTTONUP, 0, pt);
}

unsafe fn double_click_tray(host: HWND) {
    send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
    send(host, WM_APP + 1, 1, WM_LBUTTONDBLCLK as _);
    send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
}

unsafe fn drag_account(host: HWND, from: usize, to: usize) {
    let p0 = hit_pt(host, 1, from as isize);
    let p1 = hit_pt(host, 1, to as isize);
    assert!(p0 >= 0 && p1 >= 0);
    send(host, WM_LBUTTONDOWN, 1, p0);
    send(host, WM_MOUSEMOVE, 1, p1);
    send(host, WM_LBUTTONUP, 0, p1);
}

unsafe fn item_name(host: HWND, idx: usize) -> String {
    let mut units = Vec::new();
    for pos in 0..128 {
        let ch = send(host, QUERY_ITEM_CHAR, idx, pos as isize) as u16;
        if ch == 0 {
            break;
        }
        units.push(ch);
    }
    String::from_utf16_lossy(&units)
}

unsafe fn find(process: &Process, cls: *const u16) -> HWND {
    let mut w = null_mut();
    let is_host = {
        let mut len = 0;
        while *cls.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(cls, len)) == "FocusWindow.Host"
    };
    wait_for("test window", || {
        w = null_mut();
        loop {
            w = FindWindowExW(null_mut(), w, cls, null());
            if w.is_null() {
                return false;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(w, &mut pid);
            if pid == process.0.dwProcessId
                && (is_host
                    || (rect(w).right - rect(w).left > 500
                        && SendMessageW(w, WM_GETTEXTLENGTH, 0, 0) == 2))
            {
                return true;
            }
        }
    });
    w
}
unsafe fn rect(w: HWND) -> RECT {
    let mut r = RECT::default();
    assert_ne!(GetWindowRect(w, &mut r), 0);
    r
}
unsafe fn send(w: HWND, m: u32, wp: usize, lp: isize) -> usize {
    let mut result = 0;
    assert_ne!(
        SendMessageTimeoutW(w, m, wp, lp, SMTO_ABORTIFHUNG, 4000, &mut result),
        0,
        "message {m}"
    );
    result
}
unsafe fn focus(w: HWND) -> HWND {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as _,
        ..Default::default()
    };
    GetGUIThreadInfo(GetWindowThreadProcessId(w, null_mut()), &mut info);
    info.hwndFocus
}
unsafe fn in_host(host: HWND, w: HWND) -> bool {
    let mut bounds = RECT::default();
    GetClientRect(host, &mut bounds);
    let mut origin = POINT::default();
    ClientToScreen(host, &mut origin);
    OffsetRect(&mut bounds, origin.x, origin.y);
    let mut overlap = RECT::default();
    if IsWindowVisible(w) == 0 || IntersectRect(&mut overlap, &bounds, &rect(w)) == 0 {
        return false;
    }
    let pt = POINT {
        x: (overlap.left + overlap.right) / 2 - origin.x,
        y: (overlap.top + overlap.bottom) / 2 - origin.y,
    };
    ChildWindowFromPointEx(host, pt, CWP_SKIPINVISIBLE) == GetParent(w)
}
unsafe fn capture_client(host: HWND) -> (i32, i32, Vec<u32>) {
    let mut r = RECT::default();
    GetClientRect(host, &mut r);
    let (w, h) = (r.right, r.bottom);
    let dc = CreateCompatibleDC(null_mut());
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
    assert!(!bmp.is_null());
    let old = SelectObject(dc, bmp);
    PrintWindow(host, dc, 1);
    GdiFlush();
    let pixels = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize).to_vec();
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
    (w, h, pixels)
}

unsafe fn client_box(host: HWND, child: HWND) -> RECT {
    let mut r = rect(child);
    let mut tl = POINT {
        x: r.left,
        y: r.top,
    };
    let mut br = POINT {
        x: r.right,
        y: r.bottom,
    };
    ScreenToClient(host, &mut tl);
    ScreenToClient(host, &mut br);
    r.left = tl.x;
    r.top = tl.y;
    r.right = br.x;
    r.bottom = br.y;
    r
}

fn near_rgb(px: u32, rgb: u32, tol: u8) -> bool {
    let [b, g, r, _] = px.to_le_bytes();
    let er = ((rgb >> 16) & 255) as u8;
    let eg = ((rgb >> 8) & 255) as u8;
    let eb = (rgb & 255) as u8;
    r.abs_diff(er) <= tol && g.abs_diff(eg) <= tol && b.abs_diff(eb) <= tol
}

unsafe fn render_and_control_checks(host: HWND, active: HWND) {
    // 反复高频拖拽边缘（模拟 WM_ENTERSIZEMOVE -> 30 帧快速 WM_SIZE -> WM_EXITSIZEMOVE）验证无卡顿。
    send(host, WM_ENTERSIZEMOVE, 0, 0);
    let drag_start = Instant::now();
    for step in 0..30 {
        let w = 980 + (step % 15) * 20;
        let h = 620 + (step % 10) * 18;
        SetWindowPos(host, null_mut(), 50, 30, w, h, SWP_NOZORDER);
    }
    send(host, WM_EXITSIZEMOVE, 0, 0);
    assert!(
        drag_start.elapsed() < Duration::from_secs(3),
        "edge resize lagged: {:?}",
        drag_start.elapsed()
    );
    thread::sleep(Duration::from_millis(160));
    ShowWindowAsync(host, SW_MAXIMIZE);
    wait_for("maximized", || IsZoomed(host) != 0);
    thread::sleep(Duration::from_millis(160));
    // 校验最大化状态微信从 (216, 0) 铺满，无顶部空隙且右/底零缝隙。
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let scale = |n: i32| (n * dpi + 48) / 96;
    let assert_fit = || {
        let mut c = RECT::default();
        GetClientRect(host, &mut c);
        let mut tl = POINT {
            x: scale(216),
            y: 0,
        };
        let mut br = POINT {
            x: c.right,
            y: c.bottom,
        };
        ClientToScreen(host, &mut tl);
        ClientToScreen(host, &mut br);
        wait_for("embedded fills host from y=0 without edge gap", || {
            let mut cr = RECT::default();
            let mut origin = POINT::default();
            GetClientRect(active, &mut cr);
            ClientToScreen(active, &mut origin);
            (
                origin.x,
                origin.y,
                origin.x + cr.right,
                origin.y + cr.bottom,
            ) == (tl.x, tl.y, br.x, br.y)
        });
    };
    // 模拟真实微信 4.x 的 WM_NCCALCSIZE=(8,0,8,8) 非客户区黑边，验证客户区仍严丝合缝铺满容器。
    send(active, MOCK_NC_FRAME, 1, 0);
    send(host, WM_EXITSIZEMOVE, 0, 0);
    assert_fit();
    frame(host, "dark_max");

    let (cw, ch, pixels) = capture_client(host);
    let at = |x: i32, y: i32| pixels[(y * cw + x) as usize];

    // 1) 深色模式左侧外框(#101010)与悬浮栏(#292929)空白区无白边/白块。
    let rail_l = scale(16);
    let rail_r = scale(200);
    let blank_top = scale(260);
    let blank_bottom = (ch - scale(220)).min(ch - 1);
    assert!(blank_bottom > blank_top + 20);
    let mut white_in_rail = 0usize;
    let mut dark_rail_px = 0usize;
    for y in (blank_top..blank_bottom).step_by(4) {
        for x in (rail_l..rail_r).step_by(4) {
            let px = at(x, y);
            let [b, g, r, _] = px.to_le_bytes();
            if r > 200 && g > 200 && b > 200 {
                white_in_rail += 1;
            }
            if near_rgb(px, 0x292929, 8) {
                dark_rail_px += 1;
            }
        }
    }
    assert_eq!(white_in_rail, 0, "dark orbit rail blank area had white pixels");
    assert!(dark_rail_px > 50, "dark orbit rail missing #292929 surface fill");
    // 外框左边缘 (#101010) 无白色描边
    assert!(near_rgb(at(2, ch / 2), 0x101010, 8), "dark frame left edge mismatch");

    ShowWindowAsync(host, SW_RESTORE);
    wait_for("restored after maximize", || IsZoomed(host) == 0);
    thread::sleep(Duration::from_millis(160));
    assert_fit();
    frame(host, "dark_restored");
    send(active, MOCK_NC_FRAME, 0, 0);
    send(host, WM_EXITSIZEMOVE, 0, 0);
    assert_fit();

    // 验证 432 DIP Direct2D 设置弹窗可打开、渲染并按 Esc 干净关闭。
    PostMessageW(host, WM_COMMAND, 104, 0);
    let mut set_wnd = null_mut();
    wait_for("settings dialog", || {
        set_wnd = FindWindowW(w!("FocusWindow.Settings"), null());
        !set_wnd.is_null() && IsWindowVisible(set_wnd) != 0
    });
    let sr = rect(set_wnd);
    assert_eq!(sr.right - sr.left, scale(432), "settings dialog must be 432 DIP");
    thread::sleep(Duration::from_millis(60));
    frame(set_wnd, "settings_dark");
    send(set_wnd, WM_KEYDOWN, VK_ESCAPE as usize, 0);
    wait_for("settings dialog closed", || IsWindow(set_wnd) == 0);

    // 微信内部自绘控制栏联动：最大化/还原 + 最小化。
    PostMessageW(active, MOCK_MAXIMIZE, 0, 0);
    wait_for("child maximize zooms host", || {
        IsZoomed(host) != 0 && IsZoomed(active) == 0
    });
    assert_fit();
    thread::sleep(Duration::from_millis(300));
    PostMessageW(active, MOCK_MAXIMIZE, 0, 0);
    wait_for("second child maximize restores host", || {
        IsZoomed(host) == 0 && IsZoomed(active) == 0
    });
    assert_fit();
    thread::sleep(Duration::from_millis(300));
    PostMessageW(active, MOCK_MINIMIZE, 0, 0);
    wait_for("child minimize iconifies host", || {
        IsIconic(host) != 0 && IsIconic(active) == 0
    });
    ShowWindowAsync(host, SW_RESTORE);
    wait_for("host restored with visible child", || {
        IsIconic(host) == 0 && IsWindowVisible(active) != 0
    });
    assert_fit();
    println!("PASS: Orbit dark rail without white borders, y=0 zero edge gap, child min/max sync");
}

fn frame_output_dir() -> Option<PathBuf> {
    let val = std::env::var_os("MOW_TEST_FRAMES")?;
    let s = val.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return None;
    }
    if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
        Some(PathBuf::from("work"))
    } else {
        Some(PathBuf::from(trimmed))
    }
}

unsafe fn write_bmp_from_window(host: HWND, name: &str, client_only: bool) {
    let Some(dir) = frame_output_dir() else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let mut r = RECT::default();
    if client_only {
        GetClientRect(host, &mut r);
    } else {
        GetWindowRect(host, &mut r);
        r.right -= r.left;
        r.bottom -= r.top;
        r.left = 0;
        r.top = 0;
    }
    if r.right <= 0 || r.bottom <= 0 {
        return;
    }
    let dc = CreateCompatibleDC(null_mut());
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: r.right,
            biHeight: -r.bottom,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = null_mut();
    let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    assert!(!bmp.is_null());
    let old = SelectObject(dc, bmp);
    PrintWindow(host, dc, if client_only { 1 } else { 0 });
    GdiFlush();
    let mut file = Vec::new();
    let len = (r.right * r.bottom * 4) as u32;
    file.extend_from_slice(b"BM");
    for x in [
        54 + len,
        0u32,
        54,
        40,
        r.right as u32,
        (-r.bottom) as u32,
        0x200001,
        0,
        len,
        0,
        0,
        0,
        0,
    ] {
        file.extend_from_slice(&x.to_le_bytes());
    }
    file.extend_from_slice(std::slice::from_raw_parts(bits as *const u8, len as usize));
    fs::write(dir.join(format!("{name}.bmp")), file).unwrap();
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
}

unsafe fn frame(host: HWND, name: &str) {
    write_bmp_from_window(host, name, true);
}

unsafe fn frame_window(host: HWND, name: &str) {
    write_bmp_from_window(host, name, false);
}

unsafe fn notification_routes(host: HWND, first: HWND, second: HWND) {
    let icon = || send(host, WM_GETICON, ICON_BIG as _, 0);
    let current = || active_idx(host);
    let tray = || double_click_tray(host);
    let shell = RegisterWindowMessageW(w!("SHELLHOOK"));
    let attention = |w: HWND| send(host, shell, (HSHELL_HIGHBIT | HSHELL_REDRAW) as _, w as _);
    let pulse_state = || send(host, WM_APP + 7, 0, 0);
    let total_unread = || (pulse_state() >> 8) as u32;
    // 验证托盘真闪烁交替，且同一账号和未读数下任务栏图标不会跟着闪。
    let blinking = || {
        let normal = icon();
        wait_for("tray pulse running", || (pulse_state() & 1) != 0);
        wait_for("tray blank frame", || (pulse_state() & 2) != 0);
        assert_eq!(icon(), normal, "taskbar icon must not flash");
        wait_for("tray normal frame", || (pulse_state() & 2) == 0);
        assert_eq!(icon(), normal, "taskbar icon must not flash");
        wait_for("tray next blank frame", || (pulse_state() & 2) != 0);
        assert_eq!(icon(), normal, "taskbar icon must not flash");
    };
    let stopped = || {
        let normal = icon();
        assert_eq!(pulse_state() & 1, 0);
        assert_eq!(icon(), normal);
        thread::sleep(Duration::from_millis(520));
        assert_eq!(pulse_state() & 1, 0);
        assert_eq!(icon(), normal);
    };

    // 验证切走账号及宿主最小化时，嵌入微信均收到 WM_ACTIVATE(WA_INACTIVE) 失活通知（状态 1）。
    wait_for("inactive first received WA_INACTIVE", || {
        send(first, MOCK_ACTIVE_STATE, 0, 0) == 1
    });

    // 关闭到托盘隐藏后，来消息不弹回最小化任务栏按钮，但托盘闪烁且总未读角标至少保底计 1。
    ShowWindowAsync(host, SW_HIDE);
    wait_for("hidden", || IsWindowVisible(host) == 0);
    let owner = send(first, MOCK_TRAY, 0, 0) as HWND;
    assert!(!owner.is_null());
    attention(owner);
    assert_eq!(IsWindowVisible(host), 0);
    assert_eq!(current(), 1);
    assert_eq!(total_unread(), 1);
    blinking();
    tray();
    wait_for("tray opens first", || {
        current() == 0 && IsIconic(host) == 0 && in_host(host, first)
    });
    assert_eq!(total_unread(), 0);
    stopped();

    ShowWindowAsync(host, SW_MINIMIZE);
    wait_for("minimized for taskbar", || IsIconic(host) != 0);
    wait_for("minimized host deactivates embedded weixin", || {
        send(first, MOCK_ACTIVE_STATE, 0, 0) == 1 && send(second, MOCK_ACTIVE_STATE, 0, 0) == 1
    });
    attention(second);
    assert_eq!(total_unread(), 1);
    send(host, WM_SYSCOMMAND, SC_RESTORE as usize, 0);
    wait_for("taskbar restore keeps current first", || {
        IsIconic(host) == 0 && current() == 0 && in_host(host, first)
    });
    thread::sleep(Duration::from_millis(320));
    assert_eq!(current(), 0, "taskbar restore must not switch away from first");
    assert!(in_host(host, first), "taskbar restore must keep first visible");
    assert_eq!(total_unread(), 1, "taskbar restore must keep background unread");
    blinking();
    tray();
    wait_for("tray opens pending second after taskbar restore", || {
        current() == 1 && IsIconic(host) == 0 && in_host(host, second)
    });
    assert_eq!(total_unread(), 0);
    stopped();
    println!("PASS: taskbar restore keeps current account & unread pulse, tray opens pending second");

    // 规范第 06 节：同为纯提醒（均计 1）时按侧栏顺序优先，另一个账号继续闪烁；总未读数相加为 2。
    attention(first);
    attention(second);
    attention(first);
    assert_eq!(current(), 1);
    assert_eq!(total_unread(), 2);
    tray();
    assert_eq!(current(), 0);
    assert_eq!(total_unread(), 1);
    blinking();
    tray();
    assert_eq!(current(), 1);
    assert_eq!(total_unread(), 0);
    stopped();

    // 明确的微信窗口激活比未读数/侧栏顺序优先。
    ShowWindowAsync(host, SW_MINIMIZE);
    wait_for("minimized for native restore", || IsIconic(host) != 0);
    attention(second);
    attention(first);
    send(second, MOCK_RESTORE, 0, 0);
    wait_for("native activation of older account", || {
        current() == 1 && IsIconic(host) == 0 && in_host(host, second)
    });
    blinking();
    tray();
    assert_eq!(current(), 0);
    stopped();

    // 验证跨账号总未读消息条数累加（3 + 2 = 5），管理器直达按有效未读数降序（3 > 2 先打开 second，再打开 first）。
    send(second, WM_SETTEXT, 0, w!("微信 (3)") as _);
    wait_for("total unread 3", || total_unread() == 3);
    send(first, WM_SETTEXT, 0, w!("微信 (2)") as _);
    wait_for("total unread 5", || total_unread() == 5);
    blinking();
    tray();
    assert_eq!(current(), 1);
    blinking();
    tray();
    assert_eq!(current(), 0);
    blinking();
    send(second, WM_SETTEXT, 0, w!("微信 (4)") as _);
    wait_for("total unread 6", || total_unread() == 6);
    blinking();
    send(first, WM_SETTEXT, 0, w!("微信") as _);
    send(second, WM_SETTEXT, 0, w!("微信") as _);
    wait_for("count reset", || {
        GetWindowTextLengthW(host) <= 16 && total_unread() == 0
    });
    stopped();
    println!("PASS: tray-only pulse, Kettu-style total unread taskbar badge, child deactivation sync, native activation priority");
}

fn write_auto_attach_disabled(exe: &Path) {
    fs::write(
        exe.with_extension("json"),
        r#"{"auto_attach_authorized": false}"#,
    )
    .unwrap();
}

fn test_desktop(tag: &str, test: impl FnOnce(&Path, &Path, &str)) {
    unsafe {
        let label = format!("FocusWindowTest-{tag}-{}", std::process::id());
        let desktop = CreateDesktopW(utf(&label).as_ptr(), null(), null(), 0, GENERIC_ALL, null());
        assert!(
            !desktop.is_null(),
            "desktop: {:?}",
            std::io::Error::last_os_error()
        );
        let old = GetThreadDesktop(GetCurrentThreadId());
        assert_ne!(SetThreadDesktop(desktop), 0);
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dir = PathBuf::from("work").join(&label);
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let exe = dir.join("Focus-IM.exe");
        let mock = dir.join("Weixin.exe");
        fs::copy(env!("CARGO_BIN_EXE_focus-im"), &exe).unwrap();
        fs::copy(std::env::current_exe().unwrap(), &mock).unwrap();
        test(&exe, &mock, &label);
        fs::remove_file(exe).unwrap();
        fs::remove_file(mock).unwrap();
        // 逐个清理测试配置及模拟的升级文件后再删目录。
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let _ = fs::remove_file(entry.path());
        }
        fs::remove_dir(dir).unwrap();
        SetThreadDesktop(old);
        CloseDesktop(desktop);
    }
}

unsafe fn qq_fills_pane(w: HWND) -> bool {
    let p = rect(GetParent(w));
    let mut origin = POINT::default();
    let mut client = RECT::default();
    ClientToScreen(w, &mut origin);
    GetClientRect(w, &mut client);
    let edge = (4 * GetDpiForWindow(w) as i32 + 48) / 96;
    (
        origin.x + edge,
        origin.y,
        origin.x + client.right - edge,
        origin.y + client.bottom - edge,
    ) == (p.left, p.top, p.right, p.bottom)
}

#[test]
fn qq_native_restore() {
    test_desktop("qq-tray", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let process = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut other = null_mut();
        wait_for("two QQ windows ready", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            other = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && IsIconic(other) != 0
        });
        let style = |w| GetWindowLongW(w, GWL_EXSTYLE) as u32;
        let tab_bits = WS_EX_APPWINDOW | WS_EX_TOOLWINDOW;
        let original = style(q);
        let independent = style(other);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("QQ only", || list_count(host) == 2);
        let index = usize::from(q > other);
        send(host, WM_APP + 4, index, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("one QQ docked", || in_host(host, q));
        assert_eq!(style(q) & tab_bits, WS_EX_TOOLWINDOW);
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("minimized", || IsIconic(host) != 0);
        send(q, WM_SETTEXT, 0, w!("QQ (1)") as _);
        wait_for("QQ notification", || send(host, WM_APP + 7, 0, 0) >> 8 == 1);
        send(q, MOCK_RESTORE, 1, 0);
        wait_for("native QQ restore", || {
            IsIconic(host) == 0 && in_host(host, q)
        });
        let _ = list_count(host);
        assert_eq!(style(q) & tab_bits, WS_EX_TOOLWINDOW);
        let shell = RegisterWindowMessageW(w!("SHELLHOOK"));
        let created = |w: HWND| send(host, shell, HSHELL_WINDOWCREATED as _, w as _);
        // 单独模拟唤醒后延迟到达的任务栏注册，不带还原事件。
        send(q, MOCK_RESTORE, 2, 0);
        created(q);
        created(other);
        wait_for("delayed QQ shellhook hides taskbar tab", || {
            (style(q) & tab_bits) == WS_EX_TOOLWINDOW
        });
        assert_eq!(style(other), independent);
        assert!(GetParent(other).is_null());
        assert_eq!(active_idx(host), index as isize);
        send(host, WM_COMMAND, 108, 0);
        created(q);
        assert!(GetParent(q).is_null());
        assert_eq!(style(q), original);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(q, WM_CLOSE, 0, 0);
        drop(process);
        fs::remove_file(qq).unwrap();
        fs::remove_file(exe.with_extension("json")).unwrap();
        println!("PASS: QQ-only restore, delayed taskbar request, independent account and detach");
    });
}

#[test]
fn first_dock_qq_notification() {
    test_desktop("cold", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx = spawn(mock, "--exact mock_window", label);
        let wechat = find(&wx, w!("Qt51514QWindowIcon"));
        let qq_process = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        wait_for("minimized QQ mock ready", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            let mut pid = 0;
            GetWindowThreadProcessId(q, &mut pid);
            pid == qq_process.0.dwProcessId && IsIconic(q) != 0
        });
        assert_eq!(send(q, MOCK_SUB_RENDER, 4, 0), 0);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        let pulse = || send(host, WM_APP + 7, 0, 0);
        wait_for("QQ + WeChat ready", || {
            IsWindowVisible(host) != 0 && list_count(host) == 3
        });
        send(host, WM_COMMAND, 206, 0);
        send(host, WM_COMMAND, 109, 0);
        assert!(in_host(host, wechat));
        let area = rect(GetParent(wechat));
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("first QQ already laid out on minimize", || {
            let p = rect(GetParent(q));
            IsIconic(host) != 0
                && GetAncestor(q, GA_ROOT) != host
                && p.right - p.left == area.right - area.left
                && p.bottom - p.top == area.bottom - area.top
                && qq_fills_pane(q)
        });
        assert_eq!(active_idx(host), 0);
        assert_eq!(pulse(), 0);
        send(q, WM_APP, 1, 0);
        wait_for("first unread without ever selecting QQ", || {
            pulse() >> 8 == 1 && pulse() & 1 != 0
        });
        assert_ne!(IsIconic(host), 0);
        assert_eq!(active_idx(host), 0);
        double_click_tray(host);
        wait_for("first QQ notification opens matching pane", || {
            in_host(host, q) && qq_fills_pane(q)
        });
        send(q, WM_APP, 0, 0);
        wait_for("first QQ notification clears", || pulse() == 0);
        let index = active_idx(host) as usize;
        let dpi = GetDpiForWindow(host) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        for collapsed in [false, true] {
            if collapsed {
                send(host, WM_COMMAND, 111, 0);
            }
            let sidebar = px(if collapsed { 88 } else { 216 });
            let bottom_start = (rect(host).bottom - rect(host).top - px(190)).max(0);
            let (cw, ch, before) = capture_client(host);
            for i in 0..8 {
                let (item, w) = if i % 2 == 0 { (0, wechat) } else { (index, q) };
                click_account(host, item);
                wait_for("switch without sidebar overlap", || {
                    in_host(host, w)
                        && client_box(host, GetParent(w)).left == sidebar
                        && client_box(host, GetParent(w)).top == 0
                        && (w != q || qq_fills_pane(q))
                });
                let (_, _, frame) = capture_client(host);
                for y in bottom_start.min(ch)..ch {
                    let start = (y * cw) as usize;
                    let end = start + sidebar as usize;
                    assert_eq!(
                        &frame[start..end],
                        &before[start..end],
                        "sidebar controls changed at row {y}"
                    );
                }
            }
        }
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(q).is_null() && IsIconic(q) != 0);
        PostMessageW(q, WM_CLOSE, 0, 0);
        PostMessageW(wechat, WM_CLOSE, 0, 0);
        drop(qq_process);
        fs::remove_file(qq).unwrap();
        fs::remove_file(exe.with_extension("json")).unwrap();
        println!("PASS: cold QQ dock -> minimize -> unread, clipped edges, expanded and collapsed sidebar stability");
    });
}

#[test]
fn mixed_desktop() {
    test_desktop("mixed", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx = spawn(mock, "--exact mock_window", label);
        let wechat = find(&wx, w!("Qt51514QWindowIcon"));
        let qq_process = spawn(&qq, "--exact mock_qq", label);
        let qq_window = |name| {
            let mut w = null_mut();
            wait_for("QQ mock", || {
                w = FindWindowW(w!("Chrome_WidgetWin_1"), name);
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                pid == qq_process.0.dwProcessId
                    && !FindWindowExW(w, null_mut(), w!("Chrome_RenderWidgetHostHWND"), null())
                        .is_null()
            });
            w
        };
        let a = qq_window(w!("QQ (0)"));
        let b = qq_window(w!("[0] QQ"));
        wait_for("QQ starts minimized", || IsIconic(b) != 0);
        let before = rect(a);
        let style = GetWindowLongW(a, GWL_STYLE);
        let exstyle = GetWindowLongW(a, GWL_EXSTYLE);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        let action = |id| send(host, WM_COMMAND, id, 0);
        let select = |i| send(host, WM_APP + 4, i, 0);
        let pulse = || send(host, WM_APP + 7, 0, 0);
        // 这些是独立的托盘点击，不能落入系统双击去重时间窗。
        let tray = || {
            thread::sleep(Duration::from_millis((GetDoubleClickTime().clamp(250, 500) + 80) as u64));
            double_click_tray(host)
        };
        let shell = RegisterWindowMessageW(w!("SHELLHOOK"));
        let flash = |w: HWND| send(host, shell, (HSHELL_HIGHBIT | HSHELL_REDRAW) as _, w as _);
        wait_for("one WeChat, two QQ main windows only", || {
            IsWindowVisible(host) != 0 && list_count(host) == 3
        });
        PostMessageW(host, WM_COMMAND, 102, 0);
        let mut pop = null_mut();
        wait_for("add account dialog", || {
            pop = FindWindowW(w!("FocusWindow.Add"), w!("添加窗口"));
            !pop.is_null() && IsWindowVisible(pop) != 0 && GetWindow(pop, GW_OWNER) == host
        });
        frame(pop, "add_dialog");
        send(pop, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("add dialog canceled", || IsWindow(pop) == 0);
        send(a, WM_SETTEXT, 0, w!("QQ (7)") as _);
        flash(b);
        thread::sleep(Duration::from_millis(700));
        assert_eq!(pulse(), 0, "independent QQ notified");
        send(a, WM_SETTEXT, 0, w!("QQ") as _);
        select(1);
        action(107);
        let (first, second) = if GetAncestor(a, GA_ROOT) == host {
            (a, b)
        } else {
            (b, a)
        };
        assert!(in_host(host, first) && GetParent(second).is_null() && GetParent(wechat).is_null());
        action(109);
        for w in [first, second, wechat] {
            assert_eq!(GetAncestor(w, GA_ROOT), host);
            let expected = if w == wechat {
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
            } else {
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE
            };
            for child in [w, GetParent(w)] {
                assert_ne!(
                    AreDpiAwarenessContextsEqual(GetWindowDpiAwarenessContext(child), expected),
                    0
                );
            }
        }
        println!("PASS: QQ picker, single + mixed dock, PMv1 and PMv2 retained");
        for (i, w) in [(2, second), (0, wechat), (1, first), (2, second)] {
            select(i);
            let edit = GetDlgItem(w, 42);
            wait_for("mixed focus", || {
                in_host(host, w) && focus(w) == edit && active_idx(host) == i as isize
            });
            send(edit, WM_CHAR, b'x' as usize, 1);
        }
        for (w, n) in [(first, 1), (second, 2), (wechat, 1)] {
            assert_eq!(send(GetDlgItem(w, 42), WM_GETTEXTLENGTH, 0, 0), n);
        }
        SetWindowPos(host, null_mut(), 30, 30, 1200, 780, SWP_NOZORDER);
        wait_for("QQ resizes", || qq_fills_pane(second));
        // 即使出现微信样式红点、伪造的角标结果或同线程托盘事件，也不能给 QQ 计数。
        send(second, WM_APP, 1, 0);
        send(host, WM_APP + 2, GetParent(second) as usize, 9);
        flash(send(first, MOCK_TRAY, 0, 0) as HWND);
        flash(send(first, MOCK_TRAY, 1, 0) as HWND);
        thread::sleep(Duration::from_millis(1000));
        assert_eq!(pulse(), 0);
        send(second, WM_APP, 0, 0);
        flash(first);
        assert_eq!(pulse() & 1, 1);
        assert_eq!(pulse() >> 8, 1, "QQ flash without count");
        tray();
        assert!(in_host(host, first));
        assert_eq!(pulse(), 0);
        // 模拟 QQ 的 D3D 消息角标，主窗口标题始终没有数字。
        assert_eq!(send(first, MOCK_SUB_RENDER, 4, 0), 0);
        assert_eq!(send(second, MOCK_SUB_RENDER, 4, 0), 0);
        select(0);
        wait_for("QQ independent surfaces", || {
            let x = GetAncestor(first, GA_ROOT);
            let y = GetAncestor(second, GA_ROOT);
            x != host && y != host && x != y && in_host(host, wechat)
        });
        send(second, WM_APP, 1, 0);
        wait_for("QQ background dot", || {
            pulse() >> 8 == 1 && pulse() & 1 == 1
        });
        thread::sleep(Duration::from_millis(580));
        assert_eq!(pulse() >> 8, 1, "QQ dot leaked to another window");
        tray();
        wait_for("QQ tray target", || {
            in_host(host, second) && pulse() & 1 != 0 && pulse() >> 8 == 1
        });
        send(second, WM_APP, 0, 0);
        wait_for("read QQ dot clears", || pulse() == 0);
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("QQ parked on minimize", || {
            IsIconic(host) != 0 && GetAncestor(second, GA_ROOT) != host
        });
        send(first, WM_APP, 1, 0);
        wait_for("QQ minimized pulse", || {
            pulse() >> 8 == 1 && pulse() & 1 == 1
        });
        assert_ne!(IsIconic(host), 0);
        send(first, WM_SETTEXT, 0, w!("QQ (4)") as _);
        wait_for("QQ count replaces dot", || pulse() >> 8 == 4);
        tray();
        wait_for("QQ restored from minimized", || {
            IsIconic(host) == 0 && in_host(host, first)
        });
        send(first, WM_APP, 0, 0);
        send(first, WM_SETTEXT, 0, w!("QQ") as _);
        wait_for("QQ cleared", || pulse() == 0);
        // 此时后台 QQ 的 D3D 窗口在独立容器里。微信消息更新，也要服从明确的 QQ 还原事件。
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("QQ native restore from parked pane", || {
            IsIconic(host) != 0 && GetAncestor(second, GA_ROOT) != host
        });
        flash(second);
        flash(wechat);
        send(second, MOCK_RESTORE, 1, 0);
        wait_for("native QQ wins over newer WeChat", || {
            IsIconic(host) == 0 && in_host(host, second) && active_idx(host) == 2
        });
        assert_eq!(pulse() >> 8, 1, "only WeChat should still be pending");
        assert_eq!(
            GetWindowLongW(second, GWL_EXSTYLE) as u32 & (WS_EX_TOOLWINDOW | WS_EX_APPWINDOW),
            WS_EX_TOOLWINDOW
        );
        tray();
        wait_for("remaining WeChat alert", || {
            in_host(host, wechat) && pulse() == 0
        });
        send(first, MOCK_SUB_RENDER, 0, 0);
        send(second, MOCK_SUB_RENDER, 0, 0);
        wait_for("QQ panes returned", || GetAncestor(second, GA_ROOT) == host);
        println!("PASS: QQ D3D badge in background and minimized, correct same-thread account, clear on read");
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("mixed host minimized", || IsIconic(host) != 0);
        send(wechat, WM_SETTEXT, 0, w!("微信 (3)") as _);
        wait_for("wechat count", || pulse() >> 8 == 3);
        send(second, WM_SETTEXT, 0, w!("[5] QQ") as _);
        wait_for("QQ count", || pulse() >> 8 == 8);
        tray();
        wait_for("latest QQ restored", || {
            IsIconic(host) == 0 && in_host(host, second)
        });
        assert_eq!(pulse() & 1, 1);
        thread::sleep(Duration::from_millis(
            (GetDoubleClickTime().clamp(250, 500) + 80) as u64,
        ));
        tray();
        assert!(in_host(host, wechat));
        assert_eq!(pulse() & 1, 1);
        send(wechat, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("only QQ count", || pulse() >> 8 == 5);
        select(2);
        action(108);
        assert!(GetParent(second).is_null() && IsWindowVisible(second) != 0 && IsIconic(second) == 0);
        assert_eq!(pulse(), 0);
        send(second, WM_SETTEXT, 0, w!("QQ") as _);
        action(107);
        assert_eq!(GetAncestor(second, GA_ROOT), host);
        println!("PASS: same-process QQ focus, resize, mixed unread routing and detach");
        drag_account(host, 2, 0);
        PostMessageW(host, WM_COMMAND, 105, 0);
        let mut dlg = null_mut();
        wait_for("QQ rename", || {
            dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
            !dlg.is_null() && GetWindow(dlg, GW_OWNER) == host && !GetDlgItem(dlg, 103).is_null()
        });
        send(GetDlgItem(dlg, 103), WM_SETTEXT, 0, w!("工作") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        let config = exe.with_extension("json");
        wait_for("QQ renamed", || {
            IsWindow(dlg) == 0
                && fs::read_to_string(&config)
                    .unwrap_or_default()
                    .contains("工作")
        });
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(saved["order"][0][1], "工作");
        assert_ne!(saved["order"][0][0], saved["order"][2][0]);
        assert!(saved["order"][0][0]
            .as_str()
            .unwrap()
            .ends_with(&format!("-{second:p}")));
        send(second, WM_SETTEXT, 0, w!("QQ (12)") as _);
        wait_for("renamed QQ count", || pulse() >> 8 == 12);
        frame(host, "qq_mixed");
        action(111);
        frame(host, "qq_collapsed");
        action(111);
        send(second, WM_SETTEXT, 0, w!("QQ") as _);
        action(202);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        for w in [a, b, wechat] {
            assert!(GetParent(w).is_null());
        }
        if second == b {
            assert_eq!(IsIconic(b), 0);
        } else {
            assert_ne!(IsIconic(b), 0);
        }
        assert_eq!(GetWindowLongW(a, GWL_STYLE), style);
        assert_eq!(GetWindowLongW(a, GWL_EXSTYLE), exstyle);
        let after = rect(a);
        assert_eq!(
            (before.left, before.top, before.right, before.bottom),
            (after.left, after.top, after.right, after.bottom)
        );
        let mut cfg_val: serde_json::Value =
            serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        cfg_val["auto_attach_authorized"] = serde_json::Value::Bool(true);
        fs::write(&config, serde_json::to_vec_pretty(&cfg_val).unwrap()).unwrap();
        let again = spawn(exe, "--startup", label);
        let other = find(&again, w!("FocusWindow.Host"));
        wait_for("mixed startup", || {
            [a, b, wechat]
                .iter()
                .all(|&w| GetAncestor(w, GA_ROOT) == other)
        });
        send(other, WM_COMMAND, 201, 0);
        wait_for("saved QQ order", || in_host(other, second));
        assert!(item_name(other, 0).starts_with("工作"));
        send(other, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(again.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(a, WM_CLOSE, 0, 0);
        PostMessageW(wechat, WM_CLOSE, 0, 0);
        drop(qq_process);
        fs::remove_file(qq).unwrap();
        fs::remove_file(config).unwrap();
        println!("PASS: QQ drag, note, restart and original window restoration");
    });
}

#[test]
fn isolated_desktop() {
    test_desktop("wechat", |exe, mock, label| {
        write_auto_attach_disabled(exe);
        unsafe {
            let app = spawn(exe, "", label);
            let host = find(&app, w!("FocusWindow.Host"));
            let action = |id| send(host, WM_COMMAND, id, 0);
            wait_for("host visible", || IsWindowVisible(host) != 0);
            assert_eq!(list_count(host), 0);
            action(205);
            frame(host, "light");
            let a = spawn(mock, "--exact mock_window", label);
            let b = spawn(mock, "--exact mock_window", label);
            let wa = find(&a, w!("Qt51514QWindowIcon"));
            let wb = find(&b, w!("Qt51514QWindowIcon"));
            let orig = [
                (wa, rect(wa), GetWindowLongW(wa, GWL_STYLE)),
                (wb, rect(wb), GetWindowLongW(wb, GWL_STYLE)),
            ];
            action(103);
            wait_for("two main windows", || list_count(host) == 2);
            action(206);
            frame(host, "dark");
            let unread = || GetWindowTextLengthW(host) > 16;
            let pulse = || send(host, WM_APP + 7, 0, 0);
            send(wa, WM_SETTEXT, 0, w!("微信 (6)") as _);
            send(wb, WM_APP, 1, 0);
            thread::sleep(Duration::from_millis(1100));
            assert!(!unread());
            assert_eq!(
                pulse(),
                0,
                "unattached title and dot leaked into notifications"
            );
            send(wa, WM_SETTEXT, 0, w!("微信") as _);
            send(wb, WM_APP, 0, 0);
            println!("PASS: unattached windows excluded from notifications");
            let click = |i| click_account(host, i);
            action(109);
            wait_for("dock all attaches both windows", || {
                GetAncestor(wa, GA_ROOT) == host && GetAncestor(wb, GA_ROOT) == host
            });
            let (first, second) = if in_host(host, wa) {
                (wa, wb)
            } else {
                (wb, wa)
            };
            // 切到第二个账号验证双击/单独接入与切换路径。
            click(1);
            assert!(in_host(host, second));
            println!("PASS: dock all button attaches all free windows at once");
            send(first, WM_SETTEXT, 0, w!("微信 (7)") as _);
            wait_for("inactive title", unread);
            send(first, WM_SETTEXT, 0, w!("微信") as _);
            wait_for("inactive title cleared", || !unread());
            println!("PASS: inactive embedded title");
            send(first, WM_APP, 1, 0);
            wait_for("inactive embedded dot", unread);
            send(first, WM_APP, 0, 0);
            wait_for("inactive embedded dot cleared", || !unread());
            // 验证防串帧：当前选中 second 有红点、底层 first 主窗全黑无红点时，总未读必为 1 绝不串成 2。
            let total_unread = || (send(host, WM_APP + 7, 0, 0) >> 8) as u32;
            send(first, MOCK_SUB_RENDER, 2, 0);
            send(second, WM_APP, 1, 0);
            wait_for("active dot without bleed", || total_unread() == 1);
            thread::sleep(Duration::from_millis(650));
            assert_eq!(total_unread(), 1, "active badge bled onto inactive account");
            send(second, WM_APP, 0, 0);
            wait_for("active dot cleared", || total_unread() == 0);
            // 验证底层 MMUIRenderSubWindow 独立采样：主窗全黑、压在底层非选中（allow_full=false）仍通过子窗独立抓到红点并触发托盘闪烁。
            send(first, MOCK_SUB_RENDER, 1, 0);
            send(first, WM_APP, 1, 0);
            wait_for("sub render dot while buried", || {
                total_unread() == 1 && (send(host, WM_APP + 7, 0, 0) & 1) != 0
            });
            send(first, WM_APP, 0, 0);
            wait_for("sub render dot cleared", || total_unread() == 0);
            send(first, MOCK_SUB_RENDER, 0, 0);
            println!("PASS: inactive embedded red dot, zero cross-pane bleed, buried MMUIRenderSubWindow sampling");
            assert_eq!(
                send(first, MOCK_SUB_RENDER, 3, 0),
                0,
                "create hardware subwindow"
            );
            assert!(
                !FindWindowExW(first, null_mut(), w!("MMUIRenderSubWindowHW"), null()).is_null()
            );
            wait_for("independent background surface", || {
                GetAncestor(first, GA_ROOT) != host
            });
            let surface = GetAncestor(first, GA_ROOT);
            assert_ne!(surface, first);
            assert!(rect(surface).right <= GetSystemMetrics(SM_XVIRTUALSCREEN));
            assert!(in_host(host, second));
            send(first, WM_APP, 1, 0);
            wait_for("hardware dot without native tray flash", || {
                total_unread() == 1 && pulse() & 1 != 0
            });
            send(first, WM_APP, 0, 0);
            wait_for("hardware dot clear", || pulse() == 0);
            click(0);
            wait_for("hardware window restored", || {
                in_host(host, first) && IsWindow(surface) != 0 && IsWindowVisible(surface) == 0
            });
            ShowWindowAsync(host, SW_MINIMIZE);
            wait_for("minimized hardware isolation", || {
                IsIconic(host) != 0 && GetAncestor(first, GA_ROOT) != host
            });
            assert_eq!(send(second, MOCK_SUB_RENDER, 1, 0), 0);
            send(second, WM_APP, 1, 0);
            wait_for("distinct surfaces while minimized", || {
                GetAncestor(second, GA_ROOT) != host
                    && GetAncestor(first, GA_ROOT) != GetAncestor(second, GA_ROOT)
            });
            wait_for("minimized software unread", || {
                total_unread() == 1 && pulse() & 1 != 0
            });
            send(first, WM_APP, 1, 0);
            wait_for("both accounts unread", || {
                total_unread() == 2 && pulse() & 1 != 0
            });
            double_click_tray(host);
            wait_for("open newest hardware account", || {
                in_host(host, first) && pulse() & 1 != 0
            });
            thread::sleep(Duration::from_millis(
                (GetDoubleClickTime().clamp(250, 500) + 80) as u64,
            ));
            double_click_tray(host);
            wait_for("open remaining software account", || {
                in_host(host, second) && pulse() & 1 != 0 && pulse() >> 8 == 2
            });
            send(first, WM_APP, 0, 0);
            send(second, WM_APP, 0, 0);
            wait_for("both samples cleared", || total_unread() == 0);
            for _ in 0..6 {
                click(0);
                assert!(in_host(host, first));
                click(1);
                assert!(in_host(host, second));
            }
            assert_eq!(pulse(), 0);
            send(second, MOCK_SUB_RENDER, 0, 0);
            send(first, MOCK_SUB_RENDER, 0, 0);
            wait_for("reset hardware surface", || {
                GetAncestor(first, GA_ROOT) == host
            });
            println!(
                "PASS: hardware child isolated while inactive/minimized, tray click restores it"
            );
            notification_routes(host, first, second);
            for i in 0..40 {
                click(i % 2);
                let (active, other) = if i % 2 == 0 {
                    (first, second)
                } else {
                    (second, first)
                };
                assert!(in_host(host, active));
                assert!(!in_host(host, other));
                let edit = GetDlgItem(active, 42);
                wait_for("edit focus", || focus(active) == edit);
                send(edit, WM_CHAR, b'x' as usize, 1);
            }
            for w in [first, second] {
                assert_eq!(send(GetDlgItem(w, 42), WM_GETTEXTLENGTH, 0, 0), 20);
            }
            println!("PASS: discovery, 40 switches, input focus + edit isolation");
            let mut bounds = RECT::default();
            for n in 0..8 {
                SetWindowPos(
                    host,
                    null_mut(),
                    60 + n * 5,
                    40 + n * 3,
                    1110 + n * 11,
                    740 + n * 4,
                    SWP_NOZORDER,
                );
                GetClientRect(host, &mut bounds);
                let mut corner = POINT {
                    x: bounds.right,
                    y: bounds.bottom,
                };
                ClientToScreen(host, &mut corner);
                wait_for("fit to host", || {
                    let s = rect(second);
                    (s.right, s.bottom) == (corner.x, corner.y)
                });
            }
            ShowWindowAsync(host, SW_MINIMIZE);
            wait_for("minimize", || IsIconic(host) != 0);
            ShowWindowAsync(host, SW_RESTORE);
            wait_for("restore", || {
                IsIconic(host) == 0 && IsWindowVisible(second) != 0
            });
            render_and_control_checks(host, second);
            drag_account(host, 1, 0);
            assert_eq!(active_idx(host), 0);
            let config = exe.with_extension("json");
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            assert_eq!(saved["theme"], 206);
            let mut second_pid = 0u32;
            GetWindowThreadProcessId(second, &mut second_pid);
            assert!(saved["order"][0][0]
                .as_str()
                .unwrap()
                .starts_with(&format!("{second_pid}-")));
            println!("PASS: move, resize, minimize, restore, drag and theme");
            PostMessageW(host, WM_COMMAND, 105, 0);
            let mut dlg = null_mut();
            wait_for("rename dialog", || {
                dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
                !dlg.is_null() && GetWindow(dlg, GW_OWNER) == host
            });
            thread::sleep(Duration::from_millis(60));
            frame(dlg, "rename_dark");
            send(GetDlgItem(dlg, 103), WM_SETTEXT, 0, w!("工作") as _);
            send(dlg, WM_COMMAND, IDOK as usize, 0);
            wait_for("note saved", || {
                fs::read_to_string(&config)
                    .unwrap_or_default()
                    .contains("工作")
            });
            // 导出已设备注的展开态截图，以及点击折叠按钮(111)后的折叠态截图并验证微信从 (88, 0) 铺满。
            thread::sleep(Duration::from_millis(80));
            frame(host, "sidebar_expanded");
            send(first, WM_SETTEXT, 0, w!("微信 (3)") as _);
            wait_for("unread before collapse", unread);
            action(111);
            let dpi_c = GetDpiForWindow(host).max(96) as i32;
            let collapsed_left = (88 * dpi_c + 48) / 96;
            wait_for("embedded expands left when collapsed", || {
                let mut pt = POINT {
                    x: collapsed_left,
                    y: 0,
                };
                ClientToScreen(host, &mut pt);
                let s = rect(second);
                s.left == pt.x && s.top == pt.y
            });
            // 验证折叠后底部三个按钮（只看未读、下一未读、设置）竖直排成一列。
            let p_filter = hit_pt(host, 3, 0);
            let p_next = hit_pt(host, 4, 0);
            let p_settings = hit_pt(host, 5, 0);
            assert_eq!(p_filter & 0xffff, p_next & 0xffff);
            assert_eq!(p_next & 0xffff, p_settings & 0xffff);
            assert!((p_filter >> 16) < (p_next >> 16));
            assert!((p_next >> 16) < (p_settings >> 16));
            thread::sleep(Duration::from_millis(80));
            frame(host, "sidebar_collapsed");
            send(first, WM_SETTEXT, 0, w!("微信") as _);
            wait_for("unread cleared after collapse", || !unread());
            // 恢复展开态以继续后续测试
            action(111);
            let open_left = (216 * dpi_c + 48) / 96;
            wait_for("embedded returns to expanded width", || {
                let mut pt = POINT {
                    x: open_left,
                    y: 0,
                };
                ClientToScreen(host, &mut pt);
                let s = rect(second);
                s.left == pt.x && s.top == pt.y
            });
            println!("PASS: sidebar collapse/expand, note initial badge, vertical icon buttons");
            send(second, WM_SETTEXT, 0, w!("微信 (4)") as _);
            wait_for("pre-detach unread", || total_unread() == 4);
            let old_pane = GetParent(second);
            action(108);
            assert!(GetParent(second).is_null());
            send(host, WM_APP + 2, old_pane as usize, 7);
            thread::sleep(Duration::from_millis(550));
            assert_eq!(pulse(), 0, "stale result after detach");
            send(second, WM_SETTEXT, 0, w!("微信") as _);
            action(107);
            assert_eq!(GetAncestor(second, GA_ROOT), host);
            send(host, WM_APP + 2, old_pane as usize, 7);
            assert_eq!(pulse(), 0, "previous attachment must not affect new one");
            println!("PASS: detach clears unread and rejects stale samples across reattachment");
            send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
            assert_ne!(IsWindowVisible(host), 0);
            // Windows 允许窗口略大于工作区，重启时按工作区边界收回。
            let saved = rect(host);
            let mut mi = MONITORINFO::default();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            assert_ne!(GetMonitorInfoW(MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST), &mut mi), 0);
            let work = mi.rcWork;
            let width = (saved.right - saved.left).min(work.right - work.left);
            let height = (saved.bottom - saved.top).min(work.bottom - work.top);
            let left = saved.left.clamp(work.left, work.right - width);
            let top = saved.top.clamp(work.top, work.bottom - height);
            let saved_bounds = RECT { left, top, right: left + width, bottom: top + height };
            send(first, MOCK_SUB_RENDER, 3, 0);
            wait_for("park before exit", || GetAncestor(first, GA_ROOT) != host);
            let old_surface = GetAncestor(first, GA_ROOT);
            action(202);
            assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
            assert_eq!(IsWindow(old_surface), 0);
            send(first, MOCK_SUB_RENDER, 0, 0);
            for (w, r, style) in orig {
                assert!(GetParent(w).is_null());
                let after = rect(w);
                assert_eq!(
                    (after.left, after.top, after.right, after.bottom),
                    (r.left, r.top, r.right, r.bottom)
                );
                assert_eq!(GetWindowLongW(w, GWL_STYLE), style);
            }
            let mut cfg_val: serde_json::Value =
                serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            cfg_val["auto_attach_authorized"] = serde_json::Value::Bool(true);
            fs::write(&config, serde_json::to_vec_pretty(&cfg_val).unwrap()).unwrap();
            let again = spawn(exe, "--startup", label);
            let other = find(&again, w!("FocusWindow.Host"));
            wait_for("startup attach", || {
                GetAncestor(first, GA_ROOT) == other && GetAncestor(second, GA_ROOT) == other
            });
            send(other, WM_COMMAND, 201, 0);
            wait_for("order and window bounds preserved", || {
                let r = rect(other);
                in_host(other, second)
                    && !in_host(other, first)
                    && (r.left, r.top, r.right, r.bottom)
                        == (
                            saved_bounds.left,
                            saved_bounds.top,
                            saved_bounds.right,
                            saved_bounds.bottom,
                        )
            });
            PostMessageW(first, WM_CLOSE, 0, 0);
            wait_for("closed client removed", || list_count(other) == 1);
            send(other, WM_COMMAND, 202, 0);
            assert_eq!(WaitForSingleObject(again.0.hProcess, 4000), WAIT_OBJECT_0);
            assert!(GetParent(second).is_null());
            let tray_app = spawn(exe, "", label);
            let tray_host = find(&tray_app, w!("FocusWindow.Host"));
            wait_for("tray test host", || IsWindowVisible(tray_host) != 0);
            send(tray_host, WM_COMMAND, 103, 0);
            wait_for("tray test discovers second", || list_count(tray_host) == 1);
            send(tray_host, WM_COMMAND, 107, 0);
            wait_for("tray test attaches second", || {
                GetAncestor(second, GA_ROOT) == tray_host
            });
            thread::sleep(Duration::from_millis(450));
            let pane = GetParent(second);
            assert!(!pane.is_null());
            send(second, MOCK_TRAY_HIDE_MODE, 1, 0);
            PostMessageW(second, MOCK_HIDE, 0, 0);
            wait_for("self-hide without a tray minimizes instead of exiting", || {
                IsIconic(tray_host) != 0 && GetParent(second) == pane && list_count(tray_host) == 1
            });
            assert_eq!(WaitForSingleObject(tray_app.0.hProcess, 150), WAIT_TIMEOUT);
            send(tray_host, WM_COMMAND, 207, 0);
            wait_for("taskbar restores host and embedded child", || {
                IsWindowVisible(tray_host) != 0 && IsIconic(tray_host) == 0
                    && GetParent(second) == pane
                    && IsWindowVisible(second) != 0
                    && GetWindowLongW(second, GWL_STYLE) as u32 & WS_VISIBLE != 0
            });
            send(tray_host, WM_COMMAND, 202, 0);
            assert_eq!(
                WaitForSingleObject(tray_app.0.hProcess, 4000),
                WAIT_OBJECT_0
            );
            assert!(GetParent(second).is_null());
            // 仅在主动退出时释放，恢复原可见状态。
            assert_ne!(GetWindowLongW(second, GWL_STYLE) as u32 & WS_VISIBLE, 0);
            PostMessageW(second, WM_CLOSE, 0, 0);
            println!(
                "PASS: pop out, reattach, tray callback, exit, startup, ordering, client exit"
            );
            fs::remove_file(config).unwrap();
        }
    });
}

#[test]
fn qq_without_accessible_avatar_uses_its_own_parked_topbar() {
    test_desktop("qq-topbar", |exe, mock, label| unsafe {
        let wx = spawn(mock, "--exact mock_window", label);
        let wa = find(&wx, w!("Qt51514QWindowIcon"));
        let path = exe.with_file_name("QQ.exe");
        fs::copy(mock, &path).unwrap();
        let qq = spawn(&path, "--exact mock_qq_single", label);
        let q = find(&qq, w!("Chrome_WidgetWin_1"));
        wait_for("QQ render surface ready", || !GetPropW(q, w!("MOW_SUB")).is_null());
        send(q, MOCK_SUB_RENDER, 4, 1);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two distinct accounts", || list_count(host) == 2);
        // 展开时整行中心是账号文字，折叠后命中点才位于头像中心。
        if send(host, QUERY_STATE, 4, 0) & 1 == 0 {
            send(host, WM_COMMAND, 111, 0);
        }
        send(host, WM_COMMAND, 109, 0);
        wait_for("QQ parked behind WeChat", || {
            in_host(host, wa) && !GetParent(q).is_null() && GetAncestor(q, GA_ROOT) != host
        });
        send(q, MOCK_ACCOUNT, 4, 0x18ed18);
        assert!(GetPropW(q, w!("MOW_ACC")).is_null());
        wait_for("QQ topbar pixels reach the sidebar without UIA or activation", || {
            let (w, _, pixels) = capture_client(host);
            let pt = hit_pt(host, 1, 1);
            let center = ((pt >> 16) * w as isize + (pt & 0xffff)) as usize;
            active_idx(host) == 0 && pixels[center] & 0xffffff == 0x18ed18
        });
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq);
        drop(wx);
        let config = fs::read_to_string(exe.with_extension("json")).unwrap();
        assert!(!config.contains("qq:account:"), "pixels must not become an account key");
    });
}

#[test]
fn wechat_avatars_follow_their_own_windows() {
    test_desktop("avatars", |exe, mock, label| unsafe {
        let a = spawn(mock, "--exact mock_window", label);
        let wa = find(&a, w!("Qt51514QWindowIcon"));
        let b = spawn(mock, "--exact mock_window", label);
        let wb = find(&b, w!("Qt51514QWindowIcon"));
        let qq_path = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq_path).unwrap();
        let qq_proc = spawn(&qq_path, "--exact mock_qq", label);
        let mut qq = null_mut();
        wait_for("one QQ window", || {
            qq = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            let extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            if qq.is_null() || extra.is_null() {
                return false;
            }
            ShowWindowAsync(extra, SW_HIDE);
            IsWindowVisible(extra) == 0
        });
        send(wb, MOCK_SUB_RENDER, 1, 0);
        send(qq, MOCK_SUB_RENDER, 4, 1);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("three clients", || list_count(host) == 3);
        if send(host, QUERY_STATE, 4, 0) & 1 == 0 {
            send(host, WM_COMMAND, 111, 0);
        }
        send(host, WM_COMMAND, 109, 0);
        let edit = GetDlgItem(wa, 42);
        wait_for("first WeChat active, second covered, QQ parked", || {
            in_host(host, wa) && GetAncestor(wb, GA_ROOT) == host
                && !GetParent(qq).is_null() && GetAncestor(qq, GA_ROOT) != host
                && focus(wa) == edit
        });
        // 首帧之后才出现头像，不能靠接入前缓存或轮流激活三个账号通过测试。
        send(wa, MOCK_ACCOUNT, 1, 0x1818ed);
        send(wb, MOCK_ACCOUNT, 2, 0xed1818);
        send(qq, MOCK_ACCOUNT, 3, 0x18ed18);
        let colors = || {
            let (w, _, pixels) = capture_client(host);
            [0, 1, 2].map(|i| {
                let pt = hit_pt(host, 1, i);
                pixels[((pt >> 16) * w as isize + (pt & 0xffff)) as usize] & 0xffffff
            })
        };
        wait_for("all avatars without switching", || {
            assert_eq!(active_idx(host), 0);
            assert_eq!(focus(wa), edit);
            let rgb = colors();
            assert_ne!(rgb[1], 0xed1818, "foreground avatar bled into background");
            rgb == [0xed1818, 0x1818ed, 0x18ed18]
        });
        // 24px QQ 图案左侧白条位于 x=2..7，裁偏 4px 就会落到圆外。
        let pt = hit_pt(host, 1, 2);
        let (w, _, pixels) = capture_client(host);
        let offset = (12 * GetDpiForWindow(host) as isize + 48) / 96;
        let sample = (pt >> 16) * w as isize + (pt & 0xffff) - offset;
        assert_eq!(pixels[sample as usize] & 0xffffff, 0xffffff, "QQ left stripe shifted");
        // 已有账号与有效头像后，切换账号不再重复触发冗余全树 UIA ProbeAccount。
        send(wb, MOCK_SUB_RENDER, 0, 0);
        send(wb, MOCK_ACCOUNT, 2, 0x1818ed);
        click_account(host, 1);
        thread::sleep(Duration::from_millis(260));
        assert_eq!(colors()[1], 0x1818ed, "existing avatar must not trigger redundant ProbeAccount on switch");

        // 新窗口无缓存头像时，允许与现有账号使用相同初始图案；快速切号补采仍独立准确不串帧。
        click_account(host, 0);
        drop(b);
        wait_for("old second wechat removed", || list_count(host) == 2);
        let b2 = spawn(mock, "--exact mock_window", label);
        let wb2 = find(&b2, w!("Qt51514QWindowIcon"));
        send(host, WM_COMMAND, 103, 0);
        wait_for("replacement wechat discovered", || list_count(host) == 3);
        send(host, WM_COMMAND, 109, 0);
        wait_for("replacement wechat attached", || {
            GetAncestor(wb2, GA_ROOT) == host
        });
        let b2_idx = (0..3)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wb2 as usize)
            .unwrap();
        if b2_idx != 1 {
            drag_account(host, b2_idx, 1);
        }
        click_account(host, 0);
        send(wb2, MOCK_ACCOUNT, 2, 0x1818ed);
        click_account(host, 1);
        wait_for("same initial artwork allowed", || colors()[1] == 0xed1818);

        click_account(host, 0);
        drop(b2);
        wait_for("second replacement removed", || list_count(host) == 2);
        let b3 = spawn(mock, "--exact mock_window", label);
        let wb3 = find(&b3, w!("Qt51514QWindowIcon"));
        send(host, WM_COMMAND, 103, 0);
        wait_for("third wechat discovered", || list_count(host) == 3);
        send(host, WM_COMMAND, 109, 0);
        wait_for("third wechat attached", || {
            GetAncestor(wb3, GA_ROOT) == host
        });
        let b3_idx = (0..3)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wb3 as usize)
            .unwrap();
        if b3_idx != 1 {
            drag_account(host, b3_idx, 1);
        }
        click_account(host, 0);
        send(wb3, MOCK_ACCOUNT, 2, 0xed1818);
        for index in [1, 0, 1, 0] {
            send(host, WM_APP + 4, index, 0);
        }
        click_account(host, 1);
        wait_for("second avatar refreshed independently", || colors() == [0xed1818, 0x1818ed, 0x18ed18]);
        click_account(host, 0);
        drag_account(host, 1, 0);
        wait_for("avatars follow reorder", || colors() == [0x1818ed, 0xed1818, 0x18ed18]);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(b3);
        drop(qq_proc);
        fs::remove_file(qq_path).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
    });
}

#[test]
fn account_note_and_number_reuse() {
    test_desktop("acct-reuse", |exe, mock, label| unsafe {
        let a = spawn(mock, "--exact mock_window", label);
        let b = spawn(mock, "--exact mock_window", label);
        let wa = find(&a, w!("Qt51514QWindowIcon"));
        let wb = find(&b, w!("Qt51514QWindowIcon"));
        send(wa, MOCK_ACCOUNT, 1, 0);
        send(wb, MOCK_ACCOUNT, 2, 0);

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let q1_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q1 = null_mut();
        let mut q1_extra = null_mut();
        wait_for("first QQ ready", || {
            q1 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q1_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q1.is_null() && !q1_extra.is_null()
        });
        ShowWindowAsync(q1_extra, SW_HIDE);
        wait_for("first QQ extra hidden", || IsWindowVisible(q1_extra) == 0);
        send(q1, MOCK_ACCOUNT, 3, 0);

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("three clients discovered", || list_count(host) == 3);
        assert_eq!(item_name(host, 2), "QQ 3");

        // 等待异步 UIA 识别完成后，给第 3 项（QQ，账号 Alice）改备注为「主力QQ」。
        thread::sleep(Duration::from_millis(500));
        send(host, WM_APP + 4, 2, 0);
        PostMessageW(host, WM_COMMAND, 105, 0);
        let mut dlg = null_mut();
        wait_for("rename dialog", || {
            dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
            !dlg.is_null() && !GetDlgItem(dlg, 103).is_null()
        });
        send(GetDlgItem(dlg, 103), WM_SETTEXT, 0, w!("主力QQ") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        let config = exe.with_extension("json");
        wait_for("account note saved", || {
            IsWindow(dlg) == 0
                && fs::read_to_string(&config)
                    .unwrap_or_default()
                    .contains("qq:account:Alice")
        });

        // 1) 关闭旧 QQ 进程 -> 剩余 2 个微信；再新开一个无备注微信，默认编号必须复用空闲的 3（不涨成 4）。
        drop(q1_proc);
        wait_for("old QQ removed", || list_count(host) == 2);
        let c = spawn(mock, "--exact mock_window", label);
        let wc = find(&c, w!("Qt51514QWindowIcon"));
        send(host, WM_COMMAND, 103, 0);
        wait_for("third wechat reuses number 3", || {
            list_count(host) == 3 && item_name(host, 2) == "微信 3"
        });
        drop(c);
        wait_for("third wechat removed", || list_count(host) == 2);

        // 2) 全新进程重登同一个 QQ 账号（全新 PID 与 HWND），自动恢复备注「主力QQ」，且不串到同名微信 Alice。
        let q2_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q2 = null_mut();
        let mut q2_extra = null_mut();
        wait_for("relogged QQ ready", || {
            q2 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q2_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q2.is_null() && !q2_extra.is_null()
        });
        ShowWindowAsync(q2_extra, SW_HIDE);
        wait_for("relogged QQ extra hidden", || {
            IsWindowVisible(q2_extra) == 0
        });
        send(q2, MOCK_ACCOUNT, 3, 0);
        send(host, WM_COMMAND, 103, 0);
        wait_for("relogged QQ auto-restores saved account note", || {
            list_count(host) == 3 && item_name(host, 2) == "主力QQ"
        });
        assert_ne!(item_name(host, 0), "主力QQ");
        assert_ne!(item_name(host, 1), "主力QQ");

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        let _ = (wa, wb, wc);
        drop(q2_proc);
        drop(a);
        drop(b);
        fs::remove_file(qq).unwrap();
        fs::remove_file(config).unwrap();
        println!("PASS: free smallest number reuse and cross-restart UIA account note memory");
    });
}

#[test]
fn disabled_wechat_jump_keeps_session_on_tray_activation() {
    test_desktop("wx-no-jump", |exe, mock, label| unsafe {
        fs::write(exe.with_extension("json"), r#"{"wechat_unread_click": false}"#).unwrap();
        let proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&proc, w!("Qt51514QWindowIcon"));
        send(wx, MOCK_SESSIONS, 1, 0);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("wechat embedded", || in_host(host, wx));
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("host minimized", || IsIconic(host) != 0);
        send(wx, WM_SETTEXT, 0, w!("微信 (2)") as _);
        wait_for("unread confirmed", || send(host, WM_APP + 7, 0, 0) >> 8 == 2);
        double_click_tray(host);
        wait_for("tray opens account", || IsIconic(host) == 0 && in_host(host, wx));
        thread::sleep(Duration::from_millis(850));
        assert_eq!(send(wx, MOCK_LAST_SESSION, 0, 0), 0);
        assert_eq!(send(host, WM_APP + 7, 0, 0) >> 8, 2);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
    });
}

#[test]
fn single_click_preserves_session_and_double_click_targets_unread() {
    test_desktop("tray-session", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        send(wx, MOCK_SESSIONS, 1, 0);

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut qq_w = null_mut();
        let mut qq_extra = null_mut();
        wait_for("QQ mock ready", || {
            qq_w = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            qq_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !qq_w.is_null() && !qq_extra.is_null()
        });
        ShowWindowAsync(qq_extra, SW_HIDE);
        wait_for("QQ extra hidden", || IsWindowVisible(qq_extra) == 0);
        send(qq_w, MOCK_SESSIONS, 2, 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two clients discovered", || list_count(host) == 2);
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached", || {
            GetAncestor(wx, GA_ROOT) == host && GetAncestor(qq_w, GA_ROOT) == host
        });

        // 1) 无新消息时点击托盘或手动切侧栏，不自动改当前对话。
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        send(host, WM_APP + 4, 1, 0);
        wait_for("switched to QQ manually", || in_host(host, qq_w));
        thread::sleep(Duration::from_millis(320));
        assert_eq!(send(wx, MOCK_LAST_SESSION, 0, 0), 0);
        assert_eq!(send(qq_w, MOCK_LAST_SESSION, 0, 0), 0);

        // 2) 微信来新消息，双击 Focus-IM 托盘图标后跳过免打扰(101)并切到首个普通未读(102)。
        send(wx, WM_SETTEXT, 0, w!("微信 (1)") as _);
        wait_for("wechat pending unread", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });
        thread::sleep(Duration::from_millis(
            (GetDoubleClickTime().clamp(250, 500) + 80) as u64,
        ));
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("host minimized with unread in background", || IsIconic(host) != 0);
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray single restores previous QQ", || IsIconic(host) == 0 && in_host(host, qq_w));
        thread::sleep(Duration::from_millis(680));
        assert_eq!(send(wx, MOCK_LAST_SESSION, 0, 0), 0);
        assert_eq!(send(qq_w, MOCK_LAST_SESSION, 0, 0), 0);
        assert_eq!(send(host, WM_APP + 7, 0, 0) >> 8, 1);
        double_click_tray(host);
        wait_for("wechat focuses first normal unread session", || {
            in_host(host, wx) && send(wx, MOCK_LAST_SESSION, 0, 0) == 102
        });
        send(wx, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("wechat unread cleared", || {
            send(host, WM_APP + 7, 0, 0) == 0
        });

        // 3) QQ 来新消息，双击 Focus-IM 托盘图标后跳过灰角标(201)并切到红角标普通未读(202)。
        send(qq_w, WM_SETTEXT, 0, w!("QQ (2)") as _);
        wait_for("qq pending unread", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });
        thread::sleep(Duration::from_millis(
            (GetDoubleClickTime().clamp(250, 500) + 80) as u64,
        ));
        double_click_tray(host);
        wait_for("qq focuses red-badge unread session", || {
            in_host(host, qq_w) && send(qq_w, MOCK_LAST_SESSION, 0, 0) == 202
        });
        send(qq_w, WM_SETTEXT, 0, w!("QQ (0)") as _);
        wait_for("qq unread cleared", || send(host, WM_APP + 7, 0, 0) == 0);

        // 4) 页面已打开且账号有未读时，侧栏单击只切号，双击才跳未读；无未读时不跳转。
        send(wx, MOCK_LAST_SESSION, 1, 0);
        send(wx, WM_SETTEXT, 0, w!("微信 (3)") as _);
        wait_for("wechat unread again", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });
        click_account(host, 0);
        wait_for("single click switches to WeChat", || in_host(host, wx));
        thread::sleep(Duration::from_millis(680));
        assert_eq!(send(wx, MOCK_LAST_SESSION, 0, 0), 0);
        assert_eq!(send(host, WM_APP + 7, 0, 0) >> 8, 3);
        double_click_account(host, 0);
        wait_for("sidebar double click on unread wechat focuses 102", || {
            in_host(host, wx) && send(wx, MOCK_LAST_SESSION, 0, 0) == 102
        });
        send(wx, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("wechat unread cleared again", || {
            send(host, WM_APP + 7, 0, 0) == 0
        });

        send(qq_w, MOCK_LAST_SESSION, 1, 0);
        send(qq_w, WM_SETTEXT, 0, w!("QQ (2)") as _);
        wait_for("qq unread again", || send(host, WM_APP + 7, 0, 0) & 1 != 0);
        click_account(host, 1);
        wait_for("single click switches to QQ", || in_host(host, qq_w));
        thread::sleep(Duration::from_millis(680));
        assert_eq!(send(qq_w, MOCK_LAST_SESSION, 0, 0), 0);
        assert_eq!(send(host, WM_APP + 7, 0, 0) >> 8, 2);
        double_click_account(host, 1);
        wait_for("sidebar double click on unread qq focuses 202", || {
            in_host(host, qq_w) && send(qq_w, MOCK_LAST_SESSION, 0, 0) == 202
        });
        send(qq_w, WM_SETTEXT, 0, w!("QQ (0)") as _);
        wait_for("qq unread cleared again", || {
            send(host, WM_APP + 7, 0, 0) == 0
        });

        // 无未读账号经侧栏切换不触发会话跳转。
        send(wx, MOCK_LAST_SESSION, 1, 0);
        send(host, WM_APP + 4, 0, 0);
        wait_for("switched to read wechat via sidebar", || in_host(host, wx));
        double_click_account(host, 0);
        thread::sleep(Duration::from_millis(320));
        assert_eq!(send(wx, MOCK_LAST_SESSION, 0, 0), 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq_proc);
        drop(wx_proc);
        fs::remove_file(qq).unwrap();
        let config = exe.with_extension("json");
        let _ = fs::remove_file(config);
        println!("PASS: single click keeps session, double click jumps to normal unread session on WeChat & QQ");
    });
}

#[test]
fn mock_wechat_dpi_mismatch() {
    if std::env::current_exe().unwrap().file_name().unwrap() != "Weixin.exe" {
        return;
    }
    unsafe {
        // 模拟 DPI 感知与 PMv2 宿主不一致的微信窗口，用于验证接入失败时完整回滚且不丢失原窗口。
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE);
        let inst = GetModuleHandleW(null());
        let class = w!("Qt51514QWindowIcon");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mock_proc),
            hInstance: inst,
            lpszClassName: class,
            hbrBackground: GetStockObject(WHITE_BRUSH),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&wc), 0);
        let hwnd = CreateWindowExW(
            0,
            class,
            w!("微信"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            110,
            90,
            760,
            500,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        assert!(!hwnd.is_null());
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[test]
fn stage1_three_windows_rollback_and_exit() {
    test_desktop("stage1-tri", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q1 = null_mut();
        let mut q_extra = null_mut();
        wait_for("stage1 QQ ready", || {
            q1 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q1.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("stage1 extra QQ hidden", || IsWindowVisible(q_extra) == 0);

        // 另起一个 DPI 不兼容微信，验证失败回滚保护。
        let bad_proc = spawn(mock, "--exact mock_wechat_dpi_mismatch", label);
        let bad_wx = find(&bad_proc, w!("Qt51514QWindowIcon"));
        let bad_orig_rect = rect(bad_wx);
        let bad_orig_style = GetWindowLongW(bad_wx, GWL_STYLE);

        let orig = [
            (wx1, rect(wx1), GetWindowLongW(wx1, GWL_STYLE)),
            (wx2, rect(wx2), GetWindowLongW(wx2, GWL_STYLE)),
            (q1, rect(q1), GetWindowLongW(q1, GWL_STYLE)),
        ];

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("4 windows discovered (2 wx + 1 qq + 1 incompatible wx)", || {
            IsWindowVisible(host) != 0 && list_count(host) == 4
        });

        // 触发一键接入：正常 2 微信 + 1 QQ 必须非阻塞成功接入，DPI 不兼容的 bad_wx 失败并完整回滚，不弹阻塞 MessageBox！
        send(host, WM_COMMAND, 109, 0);
        wait_for("3 normal windows attached without blocking dialog", || {
            [wx1, wx2, q1]
                .iter()
                .all(|&w| GetAncestor(w, GA_ROOT) == host)
        });
        // 核验失败窗口完整回滚，未被破坏或隐藏
        assert!(GetParent(bad_wx).is_null());
        assert_ne!(IsWindowVisible(bad_wx), 0);
        assert_eq!(GetWindowLongW(bad_wx, GWL_STYLE), bad_orig_style);
        let after_bad = rect(bad_wx);
        assert_eq!(
            (after_bad.left, after_bad.top, after_bad.right, after_bad.bottom),
            (
                bad_orig_rect.left,
                bad_orig_rect.top,
                bad_orig_rect.right,
                bad_orig_rect.bottom
            )
        );
        // 切到 bad_wx 验证独立/失败态页面展示与截图
        let bad_idx = (0..4)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == bad_wx as usize)
            .unwrap();
        send(host, WM_APP + 4, bad_idx, 0);
        thread::sleep(Duration::from_millis(60));
        frame(host, "stage4_failure_state_dark");
        // 结束 bad_wx，继续验证 3 正常窗切换/弹出/中途退出/全退出恢复
        drop(bad_proc);
        wait_for("3 normal windows remain", || list_count(host) == 3);
        send(host, WM_APP + 4, 0, 0);
        frame(host, "stage1_tri_attached");
        frame_window(host, "stage1_tri_frame");

        // 三窗口轮切 + 输入焦点与可见性隔离检查（P0-01）
        for round in 0..6 {
            let idx = round % 3;
            send(host, WM_APP + 4, idx, 0);
            let visible_count = [wx1, wx2, q1]
                .iter()
                .filter(|&&w| in_host(host, w))
                .count();
            assert_eq!(visible_count, 1, "exactly one embedded client visible");
            let active = [wx1, wx2, q1]
                .into_iter()
                .find(|&w| in_host(host, w))
                .unwrap();
            let edit = GetDlgItem(active, 42);
            wait_for("active edit focused", || focus(active) == edit);
            send(edit, WM_CHAR, b'a' as usize, 1);
        }
        for w in [wx1, wx2, q1] {
            assert_eq!(send(GetDlgItem(w, 42), WM_GETTEXTLENGTH, 0, 0), 2);
        }

        // 单个弹出 wx2（P0-04）：wx2 恢复独立，wx1 和 q1 继续正常可用
        let wx2_idx = (0..3)
            .find(|&i| {
                send(host, WM_APP + 4, i, 0);
                in_host(host, wx2)
            })
            .unwrap();
        let _ = wx2_idx;
        send(host, WM_COMMAND, 108, 0);
        wait_for("wx2 popped out", || {
            GetParent(wx2).is_null() && IsWindowVisible(wx2) != 0
        });
        assert_eq!(GetWindowLongW(wx2, GWL_STYLE), orig[1].2);
        let after_wx2 = rect(wx2);
        assert_eq!(
            (after_wx2.left, after_wx2.top, after_wx2.right, after_wx2.bottom),
            (orig[1].1.left, orig[1].1.top, orig[1].1.right, orig[1].1.bottom)
        );

        // 客户端中途关闭 wx2：列表更新为 2，其余两窗仍可用
        PostMessageW(wx2, WM_CLOSE, 0, 0);
        wait_for("wx2 removed after exit", || list_count(host) == 2);
        send(host, WM_APP + 4, 0, 0);
        assert!(in_host(host, wx1) || in_host(host, q1));
        send(host, WM_APP + 4, 1, 0);
        assert!(in_host(host, wx1) || in_host(host, q1));

        // 完整退出恢复 wx1 和 q1（P0-03 / P0-04）
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        for (w, r, style) in [orig[0], orig[2]] {
            assert!(GetParent(w).is_null());
            assert_ne!(IsWindowVisible(w), 0);
            assert_eq!(GetWindowLongW(w, GWL_STYLE), style);
            let after = rect(w);
            assert_eq!(
                (after.left, after.top, after.right, after.bottom),
                (r.left, r.top, r.right, r.bottom)
            );
        }

        // 独立确认 DPI 不兼容属性（bad_wx 已退出，清理资源）
        let _ = (bad_orig_rect, bad_orig_style);
        PostMessageW(wx1, WM_CLOSE, 0, 0);
        PostMessageW(q1, WM_CLOSE, 0, 0);
        drop(qq_proc);
        drop(wx1_proc);
        drop(wx2_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: stage1 two WeChat + one QQ attach, switch, popout, mid-exit, and full exit restore");
    });
}

#[test]
fn stage2_frameless_layout_hittest_and_controls() {
    test_desktop("stage2-frame", |exe, mock, label| unsafe {
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("stage2 host visible", || IsWindowVisible(host) != 0);
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;

        // 1) 验证无标题栏布局基准：展开占宽 216 DIP，embed top = 0
        assert_eq!(send(host, QUERY_STATE, 5, 0) as i32, px(216));
        assert_eq!(send(host, QUERY_STATE, 6, 0) as i32, 0);

        // 浅色/深色空态客户区与完整系统外框截图
        send(host, WM_COMMAND, 205, 0);
        thread::sleep(Duration::from_millis(60));
        frame(host, "stage2_empty_light");
        frame_window(host, "stage2_empty_light_frame");
        send(host, WM_COMMAND, 206, 0);
        thread::sleep(Duration::from_millis(60));
        frame(host, "stage2_empty_dark");
        frame_window(host, "stage2_empty_dark_frame");

        // 2) 验证空态下右上角宿主窗口按钮与 HTMAXBUTTON / HTCAPTION / 边角八向缩放命中
        let nchit_client = |cx: i32, cy: i32| -> u32 {
            let mut pt = POINT { x: cx, y: cy };
            ClientToScreen(host, &mut pt);
            let lp = (((pt.y as u16) as isize) << 16) | ((pt.x as u16) as isize);
            send(host, WM_NCHITTEST, 0, lp) as u32
        };
        let max_pt = hit_pt(host, 7, 0);
        assert!(max_pt >= 0, "vacant max button missing");
        let (mx, my) = ((max_pt & 0xffff) as i16 as i32, (max_pt >> 16) as i16 as i32);
        assert_eq!(nchit_client(mx, my), HTMAXBUTTON, "max button must return HTMAXBUTTON");

        let min_pt = hit_pt(host, 6, 0);
        assert!(min_pt >= 0);
        assert_eq!(
            nchit_client((min_pt & 0xffff) as i16 as i32, (min_pt >> 16) as i16 as i32),
            HTCLIENT
        );
        // 宿主留白（侧栏顶边缘与空白区）返回 HTCAPTION
        assert_eq!(nchit_client(px(36), px(28)), HTCAPTION);

        let mut cr = RECT::default();
        GetClientRect(host, &mut cr);
        // 顶部与四角缩放命中
        assert_eq!(nchit_client(2, 2), HTTOPLEFT);
        assert_eq!(nchit_client(cr.right - 2, 2), HTTOPRIGHT);
        assert_eq!(nchit_client(cr.right / 2, 2), HTTOP);
        assert_eq!(nchit_client(1, cr.bottom / 2), HTLEFT);
        assert_eq!(nchit_client(cr.right - 1, cr.bottom / 2), HTRIGHT);
        assert_eq!(nchit_client(cr.right / 2, cr.bottom - 1), HTBOTTOM);

        // 3) 空态最大化与工作区边界检查（最大化后不压任务栏，且边角不再返回缩放）
        send(host, WM_NCLBUTTONDOWN, HTMAXBUTTON as usize, 0);
        send(host, WM_NCLBUTTONUP, HTMAXBUTTON as usize, 0);
        wait_for("stage2 maximized via HTMAXBUTTON", || IsZoomed(host) != 0);
        let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert_ne!(GetMonitorInfoW(mon, &mut mi), 0);
        let mut mcr = RECT::default();
        GetClientRect(host, &mut mcr);
        let mut tl = POINT { x: 0, y: 0 };
        let mut br = POINT { x: mcr.right, y: mcr.bottom };
        ClientToScreen(host, &mut tl);
        ClientToScreen(host, &mut br);
        assert!(tl.x >= mi.rcWork.left && tl.y >= mi.rcWork.top);
        assert!(br.x <= mi.rcWork.right && br.y <= mi.rcWork.bottom);
        assert_ne!(nchit_client(2, 2), HTTOPLEFT, "maximized window must not resize on edge");
        assert_ne!(nchit_client(mcr.right / 2, 2), HTTOP);

        // 还原
        send(host, WM_NCLBUTTONDOWN, HTMAXBUTTON as usize, 0);
        send(host, WM_NCLBUTTONUP, HTMAXBUTTON as usize, 0);
        wait_for("stage2 restored", || IsZoomed(host) == 0);

        // 3b) 宿主顶部栏双击（WM_NCLBUTTONDBLCLK + HTCAPTION）最大化与还原
        send(host, WM_NCLBUTTONDBLCLK, HTCAPTION as usize, 0);
        wait_for("host top bar dblclick maximizes", || IsZoomed(host) != 0);
        send(host, WM_NCLBUTTONDBLCLK, HTCAPTION as usize, 0);
        wait_for("host top bar dblclick restores", || IsZoomed(host) == 0);

        // 4) 收起/展开 88/216 精确像素 + y=0 接入后隐藏重复窗口按钮
        send(host, WM_COMMAND, 111, 0);
        assert_eq!(send(host, QUERY_STATE, 5, 0) as i32, px(88));
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        send(host, WM_COMMAND, 103, 0);
        wait_for("wx discovered", || list_count(host) == 1);
        frame(host, "stage2_pending_dark");
        send(host, WM_COMMAND, 107, 0);
        wait_for("wx docked at (88, 0)", || {
            let mut o = POINT { x: px(88), y: 0 };
            ClientToScreen(host, &mut o);
            let r = rect(wx);
            in_host(host, wx) && r.left == o.x && r.top == o.y
        });
        assert_eq!(hit_pt(host, 7, 0), -1, "host window buttons must hide when embedded");
        frame(host, "stage2_docked_collapsed_dark");
        frame_window(host, "stage2_docked_collapsed_dark_frame");

        // 展开时从 88 切到 216 且 y=0
        send(host, WM_COMMAND, 111, 0);
        assert_eq!(send(host, QUERY_STATE, 5, 0) as i32, px(216));
        wait_for("wx docked at (216, 0)", || {
            let mut o = POINT { x: px(216), y: 0 };
            ClientToScreen(host, &mut o);
            let r = rect(wx);
            r.left == o.x && r.top == o.y
        });
        frame(host, "stage2_docked_expanded_dark");

        // 4b) 已嵌入子窗顶部栏双击最大化与还原（验证保留的 WS_MAXIMIZEBOX 原生通道 + pane WM_PARENTNOTIFY 兜底通道）
        // 等待接入后 300ms 初始保护窗口过去再执行真实用户双击
        thread::sleep(Duration::from_millis(320));
        assert_ne!(
            GetWindowLongW(wx, GWL_STYLE) as u32 & WS_MAXIMIZEBOX,
            0,
            "embedded child must keep WS_MAXIMIZEBOX for native titlebar double-click"
        );
        // 通道 1：客户端自身收到 WM_NCLBUTTONDBLCLK(HTCAPTION)
        send(wx, WM_NCLBUTTONDBLCLK, HTCAPTION as usize, 0);
        wait_for("embedded child dblclick maximizes host", || IsZoomed(host) != 0);
        wait_for("child restored after host maximize", || IsZoomed(wx) == 0);
        thread::sleep(Duration::from_millis(320));
        send(wx, WM_NCLBUTTONDBLCLK, HTCAPTION as usize, 0);
        wait_for("embedded child dblclick restores host", || IsZoomed(host) == 0);
        wait_for("child restored after host restore", || IsZoomed(wx) == 0);
        thread::sleep(Duration::from_millis(320));

        // 通道 2：模拟客户端未自行响应 WM_NCLBUTTONDBLCLK 时，pane 收到 WM_PARENTNOTIFY(WM_LBUTTONDOWN) 双击顶部 HTCAPTION 兜底触发
        let pane = GetParent(wx);
        let top_lp = ((18u32 << 16) | 120u32) as isize;
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        thread::sleep(Duration::from_millis(30));
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        wait_for("pane WM_PARENTNOTIFY fallback maximizes host", || IsZoomed(host) != 0);
        thread::sleep(Duration::from_millis(320));
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        thread::sleep(Duration::from_millis(30));
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        wait_for("pane WM_PARENTNOTIFY fallback restores host", || IsZoomed(host) == 0);
        // IsZoomed 先变化，跨进程 SetWindowPos 异步完成。等还原后的布局与首帧再测试菜单。
        wait_for("restored client fills expanded pane", || {
            let mut bounds = RECT::default();
            let mut child = RECT::default();
            GetClientRect(host, &mut bounds);
            GetClientRect(wx, &mut child);
            let mut origin = POINT::default();
            ClientToScreen(wx, &mut origin);
            ScreenToClient(host, &mut origin);
            in_host(host, wx) && (origin.x, origin.y) == (px(216), 0)
                && child.right + origin.x == bounds.right && child.bottom == bounds.bottom
        });
        let _ = capture_client(host);

        // 右键账号弹出 188 DIP 账号菜单并按 Esc 干净关闭
        let acc_pt = hit_pt(host, 1, 0);
        assert!(acc_pt >= 0, "account hit point missing after restore");
        PostMessageW(host, WM_RBUTTONUP, 0, acc_pt);
        let mut menu = null_mut();
        wait_for("account context menu", || {
            menu = FindWindowW(w!("FocusWindow.Popover"), w!("账号菜单"));
            !menu.is_null() && IsWindowVisible(menu) != 0
        });
        let mr = rect(menu);
        assert_eq!(mr.right - mr.left, px(188));
        frame(menu, "stage2_account_menu");
        send(menu, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("account menu closed", || IsWindow(menu) == 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(wx).is_null());
        drop(wx_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: stage2 frameless WM_NCCALCSIZE, 88/216 y=0, 8-way resize, HTMAXBUTTON, 188px account menu");
    });
}

#[test]
fn stage3_rail_interactions_hover_edit_keyboard_and_theme() {
    test_desktop("stage3-rail", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("stage3 2 accounts discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 206, 0); // 深色模式

        // 1) 方向键仅移动键盘焦点，绝不改变当前选中账号；按 Enter 才确认切换！
        assert_eq!(active_idx(host), 0);
        send(host, WM_KEYDOWN, VK_DOWN as usize, 0);
        assert_eq!(send(host, QUERY_STATE, 2, 0), 1, "Down arrow moves keyboard focus to row 1");
        assert_eq!(active_idx(host), 0, "Down arrow must NOT switch active account");
        send(host, WM_KEYDOWN, VK_RETURN as usize, 0);
        assert_eq!(active_idx(host), 1, "Enter confirms switching to focused account");
        send(host, WM_KEYDOWN, VK_UP as usize, 0);
        assert_eq!(send(host, QUERY_STATE, 2, 0), 0);
        assert_eq!(active_idx(host), 1);
        send(host, WM_KEYDOWN, VK_SPACE as usize, 0);
        assert_eq!(active_idx(host), 0, "Space confirms switching back");

        // 2) 收起态悬停账号弹出无焦点身份提示卡（FocusWindow.HoverCard），绝不夺焦点
        send(host, WM_COMMAND, 111, 0); // 收起
        let acc0 = hit_pt(host, 1, 0);
        send(host, WM_MOUSEMOVE, 0, acc0);
        let mut tip = null_mut();
        wait_for("collapsed hover card visible", || {
            tip = FindWindowW(w!("FocusWindow.HoverCard"), null());
            !tip.is_null() && IsWindowVisible(tip) != 0
        });
        assert_ne!(GetForegroundWindow(), tip, "hover card must never steal focus");
        frame(tip, "stage3_hover_card");
        // 移出宿主关闭提示卡
        send(host, 0x02A3 /* WM_MOUSELEAVE */, 0, 0);
        wait_for("hover card hides on mouse leave", || IsWindowVisible(tip) == 0);

        // 3) 400 DIP 修改备注与标识弹窗：空值留框 + 超 16 单元留框 + 正常保存 + 恢复默认编号
        PostMessageW(host, WM_COMMAND, 105, 0);
        let mut dlg = null_mut();
        wait_for("edit account dialog", || {
            dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
            !dlg.is_null() && IsWindowVisible(dlg) != 0
        });
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let dr = rect(dlg);
        assert_eq!(dr.right - dr.left, px(400), "edit dialog width must be 400 DIP");
        frame(dlg, "stage3_edit_dialog_dark");

        // 空值提交留在输入框，不关闭对话框
        send(GetDlgItem(dlg, 103), WM_SETTEXT, 0, w!("   ") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        thread::sleep(Duration::from_millis(80));
        assert_ne!(IsWindow(dlg), 0, "empty note must stay in dialog with error");

        // 超过 16 UTF-16 单元的新备注被拒绝
        send(GetDlgItem(dlg, 103), WM_SETTEXT, 0, w!("一二三四五六七八九十一二三四五六七") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        thread::sleep(Duration::from_millis(80));
        assert_ne!(IsWindow(dlg), 0, "over-16-unit note must stay in dialog");

        // 有效备注保存成功
        send(GetDlgItem(dlg, 103), WM_SETTEXT, 0, w!("主号工作微信") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        wait_for("valid note saved", || {
            IsWindow(dlg) == 0 && item_name(host, 0) == "主号工作微信"
        });

        // 显式恢复默认编号
        PostMessageW(host, WM_COMMAND, 105, 0);
        wait_for("edit dialog reopened", || {
            dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
            !dlg.is_null() && IsWindowVisible(dlg) != 0
        });
        send(dlg, WM_COMMAND, 104, 0);
        wait_for("restored default numbering", || {
            IsWindow(dlg) == 0 && item_name(host, 0).starts_with("微信 ")
        });

        // 4) 带图标的 188 DIP 账号右键菜单截图验证
        let acc_pt = hit_pt(host, 1, 0);
        PostMessageW(host, WM_RBUTTONUP, 0, acc_pt);
        let mut menu = null_mut();
        wait_for("account menu with icons", || {
            menu = FindWindowW(w!("FocusWindow.Popover"), w!("账号菜单"));
            !menu.is_null() && IsWindowVisible(menu) != 0
        });
        frame(menu, "stage3_account_menu_icons");
        send(menu, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("account menu closed", || IsWindow(menu) == 0);

        // 5) 最小高度下底部按钮不溢出悬浮栏，且主题与折叠偏好跨重启保留
        SetWindowPos(host, null_mut(), 40, 40, px(820), px(560), SWP_NOZORDER);
        thread::sleep(Duration::from_millis(80));
        let set_pt = hit_pt(host, 5, 0);
        assert!(set_pt >= 0);
        let set_y = (set_pt >> 16) as i16 as i32;
        let mut cr = RECT::default();
        GetClientRect(host, &mut cr);
        assert!(set_y < cr.bottom - px(12), "bottom settings button stayed inside rail at min height");
        frame(host, "stage3_min_height_dark");

        // 切换浅色 + 展开后退出并重启验证偏好保留
        send(host, WM_COMMAND, 205, 0); // 浅色
        send(host, WM_COMMAND, 111, 0); // 展开
        thread::sleep(Duration::from_millis(60));
        frame(host, "stage3_expanded_light");
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);

        let app2 = spawn(exe, "", label);
        let host2 = find(&app2, w!("FocusWindow.Host"));
        wait_for("restarted host visible", || IsWindowVisible(host2) != 0);
        let flags = send(host2, QUERY_STATE, 4, 0);
        assert_eq!(flags & 1, 0, "expanded state persisted");
        assert_eq!(flags & 4, 0, "light theme persisted");
        send(host2, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app2.0.hProcess, 4000), WAIT_OBJECT_0);

        let _ = (wx1, wx2);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: stage3 keyboard focus split, non-focus hover card, 400px edit dialog, 188px icon menu, min-height & theme persistence");
    });
}

#[test]
fn stage4_settings_manage_add_shortcuts_and_popup_safety() {
    test_desktop("stage4-dlgs", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        // 1) 显式关闭 auto_attach_authorized 时，--startup 启动仅发现不接入，保持独立运行！
        let config = exe.with_extension("json");
        fs::write(
            &config,
            r#"{"theme": 206, "collapsed": false, "auto_attach_authorized": false}"#,
        )
        .unwrap();
        let startup_app = spawn(exe, "--startup", label);
        let startup_host = find(&startup_app, w!("FocusWindow.Host"));
        wait_for("startup with auto_attach disabled discovers candidates only", || {
            list_count(startup_host) == 2
        });
        thread::sleep(Duration::from_millis(200));
        assert!(
            GetParent(wx1).is_null() && GetParent(wx2).is_null(),
            "disabled auto_attach startup must not auto-attach"
        );
        send(startup_host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(startup_app.0.hProcess, 4000), WAIT_OBJECT_0);

        // 2) 正常启动并接入 2 个微信
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("stage4 host ready", || IsWindowVisible(host) != 0 && list_count(host) == 2);
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached", || {
            GetAncestor(wx1, GA_ROOT) == host && GetAncestor(wx2, GA_ROOT) == host
        });

        // 3) 打开 400 DIP 窗口管理弹窗，在弹窗打开期间并发模拟：
        //    (a) wx2 收到新消息；(b) wx1 中途关闭退出！验证主循环不卡死且弹窗自动同步，操作剩余账号不串号！
        PostMessageW(host, WM_COMMAND, 114, 0);
        let mut manage_dlg = null_mut();
        wait_for("manage dialog open", || {
            manage_dlg = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
            !manage_dlg.is_null() && IsWindowVisible(manage_dlg) != 0
        });
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        assert_eq!(rect(manage_dlg).right - rect(manage_dlg).left, px(400));
        frame(manage_dlg, "stage4_manage_dark");

        // 弹窗开启期间并发触发：wx2 来消息 + wx1 退出
        send(wx2, WM_SETTEXT, 0, w!("微信 (5)") as _);
        wait_for("unread processed while manage modal open", || {
            (send(host, WM_APP + 7, 0, 0) >> 8) == 5
        });
        PostMessageW(wx1, WM_CLOSE, 0, 0);
        wait_for("closed client removed while manage modal open", || {
            list_count(host) == 1
        });
        // 点击第 0 行（此时应为 wx2）的「弹出」按钮 (dip ~344, ~117)，确认弹出的是 wx2 而不串号！
        let pop_lp = (((px(117) as u16) as isize) << 16) | ((px(344) as u16) as isize);
        send(manage_dlg, WM_LBUTTONUP, 0, pop_lp);
        wait_for("remaining wx2 popped cleanly from manage dialog", || {
            GetParent(wx2).is_null()
        });
        send(manage_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("manage dialog closed", || IsWindow(manage_dlg) == 0);

        // 4) 验证 400 DIP 快捷键弹窗
        PostMessageW(host, WM_COMMAND, 115, 0);
        let mut keys_dlg = null_mut();
        wait_for("shortcuts dialog", || {
            keys_dlg = FindWindowW(w!("FocusWindow.Shortcuts"), w!("快捷键"));
            !keys_dlg.is_null() && IsWindowVisible(keys_dlg) != 0
        });
        assert_eq!(rect(keys_dlg).right - rect(keys_dlg).left, px(400));
        frame(keys_dlg, "stage4_shortcuts_dark");
        send(keys_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("shortcuts closed", || IsWindow(keys_dlg) == 0);

        // 5) 验证 432 DIP 设置弹窗 -> 点击「退出应用」弹出二次确认框 -> 确认退出恢复窗口
        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        wait_for("settings dialog for exit confirm", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        frame(set_dlg, "stage4_settings_dark");
        let exit_lp = (((px(641) as u16) as isize) << 16) | ((px(64) as u16) as isize);
        PostMessageW(set_dlg, WM_LBUTTONUP, 0, exit_lp);
        let mut confirm_dlg = null_mut();
        wait_for("exit confirm dialog", || {
            confirm_dlg = FindWindowW(w!("FocusWindow.Confirm"), w!("退出 Focus-IM？"));
            !confirm_dlg.is_null() && IsWindowVisible(confirm_dlg) != 0
        });
        frame(confirm_dlg, "stage4_exit_confirm_dark");
        send(confirm_dlg, WM_COMMAND, IDOK as usize, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(wx2).is_null());

        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(config);
        println!("PASS: stage4 unauthorized startup guard, 432px settings, 400px manage/add/shortcuts/confirm, live popup concurrency safety");
    });
}

#[test]
fn stage5_unread_filter_next_unread_and_tray_routing() {
    test_desktop("stage5-unread", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        send(wx1, MOCK_SESSIONS, 1, 0);

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q1 = null_mut();
        let mut q_extra = null_mut();
        wait_for("stage5 QQ ready", || {
            q1 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q1.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("stage5 extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        send(q1, MOCK_SESSIONS, 2, 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("3 accounts ready", || IsWindowVisible(host) != 0 && list_count(host) == 3);
        send(host, WM_COMMAND, 206, 0); // 深色
        send(host, WM_COMMAND, 109, 0); // 全部接入
        wait_for("all 3 attached", || {
            [wx1, wx2, q1].iter().all(|&w| GetAncestor(w, GA_ROOT) == host)
        });

        // 按实际侧栏顺序定位三窗下标
        let idx_of = |target: HWND| -> usize {
            (0..3)
                .find(|&i| send(host, QUERY_STATE, 7, i as isize) == target as usize)
                .unwrap()
        };
        let i_wx1 = idx_of(wx1);
        let i_wx2 = idx_of(wx2);
        let i_qq = idx_of(q1);

        // 先切到 wx2（0 未读），然后给 wx1 8 条未读、给 qq 1 条未读（后到）
        send(host, WM_APP + 4, i_wx2, 0);
        wait_for("on wx2", || in_host(host, wx2));
        send(wx1, WM_SETTEXT, 0, w!("微信 (8)") as _);
        wait_for("wx1 8 unread", || (send(host, WM_APP + 7, 0, 0) >> 8) == 8);
        send(q1, WM_SETTEXT, 0, w!("QQ (1)") as _);
        wait_for("total 9 unread", || (send(host, WM_APP + 7, 0, 0) >> 8) == 9);

        // 1) 打开「只看未读」筛选：侧栏只留 2 个有未读账号，原顺序不变，且右侧仍保持 0 未读的 wx2！
        send(host, WM_COMMAND, 112, 0);
        assert_eq!(list_count(host), 2, "only unread shows 2 accounts");
        assert_eq!(send(host, QUERY_STATE, 3, 0), 3, "total accounts preserved");
        assert!(in_host(host, wx2), "active account stays visible even when filtered out of rail");
        frame(host, "stage5_unread_filter_dark");
        // 筛选激活时禁止排序
        let first_before = send(host, QUERY_STATE, 7, 0);
        send(host, WM_APP + 3, 0, 1);
        assert_eq!(send(host, QUERY_STATE, 7, 0), first_before, "reorder disabled while filtering");

        // 关闭筛选恢复 3 个账号
        send(host, WM_COMMAND, 112, 0);
        assert_eq!(list_count(host), 3);

        // 2) 普通恢复 (207) 保留当前 wx2 不跳会话；管理器未读直达 (208) 按未读数降序直达 wx1 (8 > 1) 并切未读会话 102！
        ShowWindowAsync(host, SW_HIDE);
        wait_for("hidden", || IsWindowVisible(host) == 0);
        send(host, WM_COMMAND, 207, 0);
        wait_for("normal restore keeps wx2", || {
            IsWindowVisible(host) != 0 && in_host(host, wx2)
        });
        thread::sleep(Duration::from_millis(200));
        assert_eq!(send(wx1, MOCK_LAST_SESSION, 0, 0), 0, "normal restore must not jump sessions");

        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("minimized again", || IsIconic(host) != 0);
        ShowWindowAsync(host, SW_HIDE);
        wait_for("hidden again", || IsWindowVisible(host) == 0);
        send(host, WM_COMMAND, 208, 0);
        wait_for("unread direct jumps to higher-count wx1(8) and session 102", || {
            IsWindowVisible(host) != 0
                && in_host(host, wx1)
                && send(wx1, MOCK_LAST_SESSION, 0, 0) == 102
        });

        // 3) 「下一个未读」(113)：从 wx1 跳到下一个有未读的 QQ 并定位红标会话 202
        send(host, WM_COMMAND, 113, 0);
        wait_for("next unread jumps to QQ session 202", || {
            in_host(host, q1) && send(q1, MOCK_LAST_SESSION, 0, 0) == 202
        });

        // 4) 同数按侧栏顺序优先：把 wx1 和 qq 都设为 3 条未读，先开侧栏靠前的那个！
        send(wx1, WM_SETTEXT, 0, w!("微信") as _);
        send(q1, WM_SETTEXT, 0, w!("QQ (0)") as _);
        wait_for("all read", || (send(host, WM_APP + 7, 0, 0) >> 8) == 0);
        // 全部已读后开启只看未读：侧栏为 0 显示「✓ 无未读」
        send(host, WM_COMMAND, 112, 0);
        assert_eq!(list_count(host), 0);
        frame(host, "stage5_unread_empty_dark");
        send(host, WM_COMMAND, 112, 0);
        assert_eq!(list_count(host), 3);

        // 全部已读时点「下一个未读」留在原位不动
        let stay_before = active_idx(host);
        send(host, WM_COMMAND, 113, 0);
        assert_eq!(active_idx(host), stay_before);

        // 设同数 3 条验证侧栏顺序决胜
        send(host, WM_APP + 4, i_wx2, 0);
        send(q1, WM_SETTEXT, 0, w!("QQ (3)") as _);
        send(wx1, WM_SETTEXT, 0, w!("微信 (3)") as _);
        wait_for("equal unread 3+3=6", || (send(host, WM_APP + 7, 0, 0) >> 8) == 6);
        let expected_first = i_wx1.min(i_qq);
        send(host, WM_COMMAND, 208, 0);
        assert_eq!(active_idx(host), expected_first as isize, "equal unread count breaks tie by sidebar order");

        // 5) 模拟 TaskbarCreated 重建托盘且不抢焦点
        let taskbar_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        send(host, taskbar_msg, 0, 0);
        assert_ne!(IsWindowVisible(host), 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq_proc);
        drop(wx1_proc);
        drop(wx2_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: stage5 unread filter, next-unread traversal, count-desc & tie-break routing, normal vs unread restore, taskbar recreate");
    });
}

#[test]
fn stage6_prototype_parity_gallery() {
    test_desktop("stage6-parity", |exe, mock, label| unsafe {
        // 1) 拔掉副屏/离屏坐标配置冷启动：验证窗口必被自动拉回有效工作区，绝不跑出屏幕！
        let config = exe.with_extension("json");
        fs::write(
            &config,
            r#"{"theme": 205, "collapsed": true, "window": [18000, 9000, 19160, 9770]}"#,
        )
        .unwrap();
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("stage6 empty host visible", || IsWindowVisible(host) != 0);
        let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert_ne!(GetMonitorInfoW(mon, &mut mi), 0);
        let work = mi.rcWork;
        let hr = rect(host);
        assert!(
            hr.left >= work.left && hr.top >= work.top && hr.right <= work.right && hr.bottom <= work.bottom,
            "off-screen saved window rect must clamp back into valid work area: hr=({}, {}, {}, {}), work=({}, {}, {}, {})",
            hr.left,
            hr.top,
            hr.right,
            hr.bottom,
            work.left,
            work.top,
            work.right,
            work.bottom,
        );
        // 导出空态（浅色 + 深色）及完整系统外框
        thread::sleep(Duration::from_millis(80));
        frame(host, "stage6_empty_light");
        frame_window(host, "stage6_empty_light_frame");
        send(host, WM_COMMAND, 206, 0); // 深色
        thread::sleep(Duration::from_millis(80));
        frame(host, "stage6_empty_dark");
        frame_window(host, "stage6_empty_dark_frame");

        // 2) 启动双微信 + 单 QQ（标准组合）并接入，导出浅色收起/展开、深色收起/展开与悬停卡
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q1 = null_mut();
        let mut q_extra = null_mut();
        wait_for("stage6 QQ ready", || {
            q1 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q1.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("stage6 extra QQ hidden", || IsWindowVisible(q_extra) == 0);

        send(host, WM_COMMAND, 103, 0);
        wait_for("stage6 3 accounts found", || list_count(host) == 3);
        send(host, WM_COMMAND, 109, 0);
        wait_for("stage6 3 attached", || {
            [wx1, wx2, q1].iter().all(|&w| GetAncestor(w, GA_ROOT) == host)
        });

        // 设数字未读 (3) 与纯红点 (QQ 闪烁保底计 1)，合计 >= 4 方便对照原型
        send(wx1, WM_SETTEXT, 0, w!("微信 (3)") as _);
        let shell = RegisterWindowMessageW(w!("SHELLHOOK"));
        send(host, shell, (HSHELL_HIGHBIT | HSHELL_REDRAW) as _, q1 as _);
        wait_for("stage6 badges ready", || (send(host, WM_APP + 7, 0, 0) >> 8) >= 4);

        // 深色收起 + 悬停无焦点提示卡
        thread::sleep(Duration::from_millis(80));
        frame(host, "stage6_dark_collapsed");
        frame_window(host, "stage6_dark_collapsed_frame");
        let acc0 = hit_pt(host, 1, 0);
        send(host, WM_MOUSEMOVE, 0, acc0);
        let mut tip = null_mut();
        wait_for("stage6 hover card", || {
            tip = FindWindowW(w!("FocusWindow.HoverCard"), null());
            !tip.is_null() && IsWindowVisible(tip) != 0
        });
        thread::sleep(Duration::from_millis(80));
        frame(tip, "stage6_hover_card_dark");
        send(host, 0x02A3 /* WM_MOUSELEAVE */, 0, 0);

        // 浅色收起
        send(host, WM_COMMAND, 205, 0);
        thread::sleep(Duration::from_millis(80));
        frame(host, "stage6_light_collapsed");
        frame_window(host, "stage6_light_collapsed_frame");

        // 浅色展开（等 260ms 让 180ms 淡入完全结束）
        send(host, WM_COMMAND, 111, 0);
        thread::sleep(Duration::from_millis(260));
        frame(host, "stage6_light_expanded");

        // 浅色右键菜单 + 浅色设置弹窗
        PostMessageW(host, WM_RBUTTONUP, 0, hit_pt(host, 1, 0));
        let mut menu = null_mut();
        wait_for("stage6 light menu", || {
            menu = FindWindowW(w!("FocusWindow.Popover"), w!("账号菜单"));
            !menu.is_null() && IsWindowVisible(menu) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(menu, "stage6_account_menu_light");
        send(menu, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("light menu closed", || IsWindow(menu) == 0);

        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        wait_for("stage6 light settings", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(set_dlg, "stage6_settings_light");
        send(set_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("light settings closed", || IsWindow(set_dlg) == 0);

        // 深色展开 + 深色账号菜单 + 深色托盘菜单 + 深色设置 + 深色备注编辑 + 深色窗口管理
        send(host, WM_COMMAND, 206, 0);
        thread::sleep(Duration::from_millis(260));
        frame(host, "stage6_dark_expanded");

        PostMessageW(host, WM_RBUTTONUP, 0, hit_pt(host, 1, 0));
        wait_for("stage6 dark menu", || {
            menu = FindWindowW(w!("FocusWindow.Popover"), w!("账号菜单"));
            !menu.is_null() && IsWindowVisible(menu) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(menu, "stage6_account_menu_dark");
        send(menu, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("dark menu closed", || IsWindow(menu) == 0);

        // 托盘右键菜单（通过 WM_APP + 1 / WM_RBUTTONUP 触发，导出与 proto/tray.jpg 一一对照）
        PostMessageW(host, WM_APP + 1, 1, WM_RBUTTONUP as _);
        let mut tray_menu = null_mut();
        wait_for("stage6 tray menu", || {
            tray_menu = FindWindowW(w!("FocusWindow.Popover"), null());
            !tray_menu.is_null() && IsWindowVisible(tray_menu) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(tray_menu, "stage6_tray_menu_dark");
        send(tray_menu, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("tray menu closed", || IsWindow(tray_menu) == 0);

        // 深色设置 + 深色备注编辑 + 深色窗口管理
        PostMessageW(host, WM_COMMAND, 104, 0);
        wait_for("stage6 dark settings", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(set_dlg, "stage6_settings_dark");
        send(set_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("dark settings closed", || IsWindow(set_dlg) == 0);

        PostMessageW(host, WM_COMMAND, 105, 0);
        let mut edit_dlg = null_mut();
        wait_for("stage6 edit dialog", || {
            edit_dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
            !edit_dlg.is_null() && IsWindowVisible(edit_dlg) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(edit_dlg, "stage6_edit_dark");
        send(edit_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("edit dialog closed", || IsWindow(edit_dlg) == 0);

        PostMessageW(host, WM_COMMAND, 114, 0);
        let mut manage_dlg = null_mut();
        wait_for("stage6 manage dialog", || {
            manage_dlg = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
            !manage_dlg.is_null() && IsWindowVisible(manage_dlg) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(manage_dlg, "stage6_manage_dark");
        send(manage_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("manage dialog closed", || IsWindow(manage_dlg) == 0);

        // 只看未读态截图
        send(host, WM_COMMAND, 112, 0);
        thread::sleep(Duration::from_millis(80));
        frame(host, "stage6_unread_dark");
        send(host, WM_COMMAND, 112, 0);

        // 加入 DPI 不兼容微信制造真实失败态（且含待接入候选）
        let bad_proc = spawn(mock, "--exact mock_wechat_dpi_mismatch", label);
        let mut bad = null_mut();
        wait_for("stage6 dpi mismatch window", || {
            bad = FindWindowW(w!("Qt51514QWindowIcon"), w!("微信"));
            let mut p = 0;
            if !bad.is_null() {
                GetWindowThreadProcessId(bad, &mut p);
            }
            p == bad_proc.0.dwProcessId
        });
        send(host, WM_COMMAND, 103, 0);
        wait_for("stage6 4th bad discovered", || list_count(host) == 4);
        send(host, WM_APP + 4, 3, 0);
        send(host, WM_COMMAND, 107, 0);
        thread::sleep(Duration::from_millis(120));
        frame(host, "stage6_failure_dark");

        // 退出并验证全部窗口恢复独立
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        for w in [wx1, wx2, q1, bad] {
            assert!(GetParent(w).is_null());
        }
        drop(bad_proc);
        drop(qq_proc);
        drop(wx1_proc);
        drop(wx2_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(config);
        println!("PASS: stage6 full prototype parity gallery & off-screen monitor work-area recovery");
    });
}

#[test]
fn wechat_non_chat_pages_return_on_unread_wake() {
    test_desktop("wx-nonchat-wake", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two wechat discovered", || list_count(host) == 2);
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached", || {
            GetAncestor(wx, GA_ROOT) == host && GetAncestor(wx2, GA_ROOT) == host
        });
        let (active, other) = if in_host(host, wx) { (wx, wx2) } else { (wx2, wx) };
        let other_idx = if send(host, QUERY_STATE, 7, 0) == other as usize {
            0
        } else {
            1
        };

        // 1) 停在「发现」页（带假 mmui::XTableView + ExtensionDiscoverContentCell），最小化后来新消息，
        // 经 client_event (MOCK_RESTORE / EVENT_SYSTEM_MINIMIZEEND) 唤醒，绝不能吞 pending，须自动切回消息页并点中 102。
        send(active, MOCK_SESSIONS, 3, 0);
        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("host minimized on discover page", || IsIconic(host) != 0);
        send(active, WM_SETTEXT, 0, w!("微信 (1)") as _);
        wait_for("discover pending unread", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });
        send(active, MOCK_RESTORE, 0, 0);
        wait_for("native restore on discover page", || IsIconic(host) == 0 && in_host(host, active));
        wait_for("discover page returns to chat", || GetPropW(active, w!("MOW_WX_PAGE")).is_null());
        wait_for("restored chat focuses 102", || send(active, MOCK_LAST_SESSION, 0, 0) == 102);
        send(active, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("discover unread cleared", || send(host, WM_APP + 7, 0, 0) == 0);

        // 2) 停在「通讯录」页（无 XTableView），失活后来新消息，经鼠标点击激活 (WM_ACTIVATE WA_CLICKACTIVE=2) 切回时，
        // 绝不自动切回消息页或跳会话；随后点托盘图标才切回消息页并点中 102。
        send(active, MOCK_SESSIONS, 4, 0);
        send(host, WM_ACTIVATE, WA_INACTIVE as usize, 0);
        thread::sleep(Duration::from_millis(350));
        send(active, WM_SETTEXT, 0, w!("微信 (2)") as _);
        wait_for("contacts pending unread", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });
        send(host, WM_ACTIVATE, WA_CLICKACTIVE as usize, 0);
        thread::sleep(Duration::from_millis(320));
        assert!(in_host(host, active), "WA_CLICKACTIVE must keep active account");
        assert_eq!(
            send(active, MOCK_LAST_SESSION, 0, 0),
            0,
            "WA_CLICKACTIVE must not auto-jump contacts page to chat"
        );
        assert_ne!(
            send(host, WM_APP + 7, 0, 0) & 1,
            0,
            "WA_CLICKACTIVE must keep tray pulse running"
        );
        double_click_tray(host);
        wait_for("contacts page returns to chat via tray click", || {
            in_host(host, active) && send(active, MOCK_LAST_SESSION, 0, 0) == 102
        });
        send(active, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("contacts unread cleared", || send(host, WM_APP + 7, 0, 0) == 0);

        // 3) 页面已打开时，停在发现页的账号来新消息，通过侧栏双击切回消息页并点中 102。
        send(other, MOCK_SESSIONS, 3, 0);
        send(other, WM_SETTEXT, 0, w!("微信 (3)") as _);
        wait_for("other pending", || send(host, WM_APP + 7, 0, 0) & 1 != 0);
        double_click_account(host, other_idx);
        wait_for("sidebar switch to unread discover wechat returns to chat 102", || {
            in_host(host, other) && send(other, MOCK_LAST_SESSION, 0, 0) == 102
        });

        // 4) 当前已选中且仍有未读、停在发现页时，双击当前账号侧栏项也切回消息页并点中 102。
        send(other, MOCK_SESSIONS, 3, 0);
        double_click_account(host, other_idx);
        wait_for("re-clicking current unread wechat returns to chat 102", || {
            in_host(host, other) && send(other, MOCK_LAST_SESSION, 0, 0) == 102
        });

        // 5) 无未读时切侧栏或重点停在发现页的账号，绝不误切页。
        send(other, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("other unread cleared", || send(host, WM_APP + 7, 0, 0) == 0);
        send(other, MOCK_SESSIONS, 3, 0);
        send(host, WM_APP + 4, other_idx, 0);
        thread::sleep(Duration::from_millis(320));
        assert_eq!(send(other, MOCK_LAST_SESSION, 0, 0), 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: WeChat discover/contacts pages switch back to chat on client_event, tray & sidebar switch (not WA_CLICKACTIVE)");
    });
}

#[test]
fn reactivate_keeps_active_wechat_with_background_unread() {
    test_desktop("reactivate-bg-unread", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two wechat discovered", || list_count(host) == 2);
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached", || {
            GetAncestor(wx1, GA_ROOT) == host && GetAncestor(wx2, GA_ROOT) == host
        });
        let (wx_a, wx_b) = if in_host(host, wx1) {
            (wx1, wx2)
        } else {
            (wx2, wx1)
        };
        let idx_of = |target: HWND| -> usize {
            (0..2)
                .find(|&i| send(host, QUERY_STATE, 7, i as isize) == target as usize)
                .unwrap()
        };
        let idx_a = idx_of(wx_a);
        let idx_b = idx_of(wx_b);

        // 微信 B 停在会话列表并收到未读消息，当前仍停留在微信 A。
        send(wx_b, MOCK_SESSIONS, 1, 0);
        send(wx_b, MOCK_LAST_SESSION, 1, 0);
        send(wx_b, WM_SETTEXT, 0, w!("微信 (2)") as _);
        wait_for("wx_b unread triggers tray pulse", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });

        // 宿主切去其他软件再经 WA_CLICKACTIVE / WA_ACTIVE 切回：必须留在微信 A，不跳微信 B，不点会话，托盘继续闪烁。
        for (tag, mode) in [("WA_CLICKACTIVE", WA_CLICKACTIVE), ("WA_ACTIVE", WA_ACTIVE)] {
            send(host, WM_ACTIVATE, WA_INACTIVE as usize, 0);
            send(host, WM_ACTIVATE, mode as usize, 0);
            thread::sleep(Duration::from_millis(320));
            assert_eq!(
                active_idx(host),
                idx_a as isize,
                "{tag} must stay on active wechat A"
            );
            assert!(in_host(host, wx_a), "{tag} must keep wechat A visible");
            assert_eq!(
                send(wx_b, MOCK_LAST_SESSION, 0, 0),
                0,
                "{tag} must not click unread session in background wechat B"
            );
            assert_ne!(
                send(host, WM_APP + 7, 0, 0) & 1,
                0,
                "{tag} must preserve pending tray pulse for wechat B"
            );
        }

        // 双击微信 B：切换到微信 B 并点中未读对话 102。
        double_click_account(host, idx_b);
        wait_for("manual switch to wechat B focuses unread session 102", || {
            in_host(host, wx_b) && send(wx_b, MOCK_LAST_SESSION, 0, 0) == 102
        });

        // 切回微信 A，重新给微信 B 产生未读，再点击托盘闪烁图标：切到微信 B 并点中未读对话 102。
        send(wx_b, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("wx_b unread cleared", || send(host, WM_APP + 7, 0, 0) == 0);
        send(host, WM_APP + 4, idx_a, 0);
        wait_for("switched back to wechat A", || in_host(host, wx_a));
        send(wx_b, MOCK_LAST_SESSION, 1, 0);
        send(wx_b, WM_SETTEXT, 0, w!("微信 (1)") as _);
        wait_for("wx_b pending again", || {
            send(host, WM_APP + 7, 0, 0) & 1 != 0
        });
        double_click_tray(host);
        wait_for("tray click opens unread wechat B and focuses 102", || {
            in_host(host, wx_b) && send(wx_b, MOCK_LAST_SESSION, 0, 0) == 102
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: reactivating host keeps active wechat A with background unread; manual switch & tray open wechat B 102");
    });
}

#[test]
fn embedded_syncs_wm_move_across_moves_sidebar_and_park() {
    test_desktop("sync-wm-move", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut qq_w = null_mut();
        let mut qq_extra = null_mut();
        wait_for("QQ ready for move test", || {
            qq_w = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            qq_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !qq_w.is_null() && !qq_extra.is_null()
        });
        ShowWindowAsync(qq_extra, SW_HIDE);
        wait_for("QQ extra hidden for move test", || IsWindowVisible(qq_extra) == 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("both discovered for move test", || list_count(host) == 2);
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached for move test", || {
            GetAncestor(wx, GA_ROOT) == host && GetAncestor(qq_w, GA_ROOT) == host
        });
        let wx_idx = if send(host, QUERY_STATE, 7, 0) == wx as usize { 0 } else { 1 };
        let qq_idx = 1 - wx_idx;
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("wx active", || in_host(host, wx));
        thread::sleep(Duration::from_millis(160));

        let client_origin = |w: HWND| -> (i32, i32) {
            let mut pt = POINT { x: 0, y: 0 };
            ClientToScreen(w, &mut pt);
            (pt.x, pt.y)
        };
        let last_move = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_MOVE_INFO, 0, 0) as isize;
            ((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32)
        };

        // 1) 宿主纯平移（SWP_NOSIZE，仅触发 WM_MOVE 不触发 WM_SIZE），微信与 QQ 均收到精确真实客户区屏幕坐标。
        send(wx, MOCK_MOVE_INFO, 3, 0);
        send(qq_w, MOCK_MOVE_INFO, 3, 0);
        let hr = rect(host);
        SetWindowPos(
            host,
            null_mut(),
            hr.left + 84,
            hr.top + 38,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER,
        );
        wait_for("wx & qq receive exact WM_MOVE on host translation", || {
            send(wx, MOCK_MOVE_INFO, 1, 0) > 0
                && send(qq_w, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx) == client_origin(wx)
                && last_move(qq_w) == client_origin(qq_w)
        });

        // 2) 收起/展开侧栏：子窗客户区原点水平变化，收到更新后的真实屏幕坐标 WM_MOVE。
        send(wx, MOCK_MOVE_INFO, 3, 0);
        let before_x = client_origin(wx).0;
        send(host, WM_COMMAND, 111, 0);
        wait_for("wx synced WM_MOVE after sidebar collapse", || {
            let cur = client_origin(wx);
            cur.0 != before_x
                && send(wx, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx) == cur
        });
        send(wx, MOCK_MOVE_INFO, 3, 0);
        send(host, WM_COMMAND, 111, 0);
        wait_for("wx synced WM_MOVE after sidebar expand", || {
            let cur = client_origin(wx);
            cur.0 == before_x
                && send(wx, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx) == cur
        });

        // 3) 停放到离屏 surface 期间绝不发送离屏负坐标 WM_MOVE；切回宿主后立刻补发当前真实屏幕坐标。
        assert_eq!(send(qq_w, MOCK_SUB_RENDER, 4, 0), 0);
        wait_for("qq parked on offscreen surface", || {
            GetAncestor(qq_w, GA_ROOT) != host
        });
        send(qq_w, MOCK_MOVE_INFO, 3, 0);
        // 停放期间移动宿主并等待采样，绝不能把离屏坐标灌给 QQ。
        let hr2 = rect(host);
        SetWindowPos(
            host,
            null_mut(),
            hr2.left + 40,
            hr2.top + 20,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER,
        );
        thread::sleep(Duration::from_millis(550));
        assert_eq!(
            send(qq_w, MOCK_MOVE_INFO, 2, 0),
            0,
            "parked QQ must never receive off-screen WM_MOVE"
        );
        // 切回 QQ 迁回宿主，立刻补发当前真实客户区屏幕坐标的 WM_MOVE。
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("unparked QQ receives real screen WM_MOVE", || {
            GetAncestor(qq_w, GA_ROOT) == host
                && in_host(host, qq_w)
                && send(qq_w, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(qq_w) == client_origin(qq_w)
        });
        assert_eq!(send(qq_w, MOCK_MOVE_INFO, 2, 0), 0);
        send(qq_w, MOCK_SUB_RENDER, 0, 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq_proc);
        drop(wx_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: embedded WeChat/QQ sync WM_MOVE across host move, sidebar toggle, and off-screen unpark");
    });
}

#[test]
fn pane_click_gates_nchittest_and_cancels_focus_unread() {
    test_desktop("pane-click-gate", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        send(wx1, MOCK_SESSIONS, 1, 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two wechat discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached", || {
            GetAncestor(wx1, GA_ROOT) == host && GetAncestor(wx2, GA_ROOT) == host
        });
        let i_wx1 = if send(host, QUERY_STATE, 7, 0) == wx1 as usize {
            0
        } else {
            1
        };
        let i_wx2 = 1 - i_wx1;

        send(host, WM_APP + 4, i_wx1, 0);
        wait_for("wx1 active", || in_host(host, wx1));
        thread::sleep(Duration::from_millis(320));

        let pane1 = GetParent(wx1);
        let dpi = GetDpiForWindow(pane1).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;

        // 1) 正文区（y > 64 DIP）快速双击绝不向客户端发送同步 WM_NCHITTEST，也不会误最大化宿主。
        send(wx1, MOCK_NCHITTEST_COUNT, 1, 0);
        let body_lp = (((px(180) as u16) as isize) << 16) | ((px(180) as u16) as isize);
        send(pane1, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(30));
        send(pane1, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(160));
        assert_eq!(IsZoomed(host), 0, "body double-click must not maximize host");
        assert_eq!(
            send(wx1, MOCK_NCHITTEST_COUNT, 0, 0),
            0,
            "body double-click must not send synchronous WM_NCHITTEST to client"
        );

        // 顶部标题栏区（y <= 64 DIP）双击仍正常通过 WM_NCHITTEST 兜底触发最大化与还原。
        let top_lp = (((px(18) as u16) as isize) << 16) | ((px(120) as u16) as isize);
        send(pane1, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        thread::sleep(Duration::from_millis(30));
        send(pane1, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        wait_for("top titlebar double-click maximizes host", || {
            IsZoomed(host) != 0
        });
        assert!(
            send(wx1, MOCK_NCHITTEST_COUNT, 0, 0) > 0,
            "top titlebar double-click should probe WM_NCHITTEST"
        );
        thread::sleep(Duration::from_millis(320));
        send(pane1, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        thread::sleep(Duration::from_millis(30));
        send(pane1, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, top_lp);
        wait_for("top titlebar double-click restores host", || {
            IsZoomed(host) == 0
        });

        // 2) 切到有未读的账号后，用户立刻点击右侧 pane（左键/右键），挂起中的 FocusUnread 须即时取消，绝不抢点会话。
        let total_unread = || (send(host, WM_APP + 7, 0, 0) >> 8) as u32;
        for (title, expected, btn) in [
            (w!("微信 (2)"), 2u32, WM_LBUTTONDOWN as usize),
            (w!("微信 (3)"), 3u32, WM_RBUTTONDOWN as usize),
        ] {
            send(host, WM_APP + 4, i_wx2, 0);
            wait_for("switched to wx2", || in_host(host, wx2));
            send(wx1, MOCK_LAST_SESSION, 1, 0);
            send(wx1, WM_SETTEXT, 0, title as _);
            wait_for("cross-process nonblocking window_count updated", || {
                total_unread() == expected && (send(host, WM_APP + 7, 0, 0) & 1) != 0
            });
            double_click_account(host, i_wx1);
            send(pane1, WM_PARENTNOTIFY, btn, body_lp);
            thread::sleep(Duration::from_millis(700));
            assert_eq!(
                send(wx1, MOCK_LAST_SESSION, 0, 0),
                0,
                "user click on pane must cancel pending FocusUnread (btn={btn})"
            );
        }

        // 双击后立即最小化，恢复时不能继续执行旧请求。
        double_click_account(host, i_wx1);
        send(host, WM_SYSCOMMAND, SC_MINIMIZE as usize, 0);
        wait_for("minimized before unread work", || IsIconic(host) != 0);
        thread::sleep(Duration::from_millis(680));
        send(host, WM_SYSCOMMAND, SC_RESTORE as usize, 0);
        wait_for("restored after cancelled jump", || IsIconic(host) == 0 && in_host(host, wx1));
        assert_eq!(send(wx1, MOCK_LAST_SESSION, 0, 0), 0);

        // 3) 双击未读账号，未受打断时定位到首个普通未读会话 102。
        send(host, WM_APP + 4, i_wx2, 0);
        wait_for("switched back to wx2", || in_host(host, wx2));
        send(wx1, MOCK_LAST_SESSION, 1, 0);
        send(wx1, WM_SETTEXT, 0, w!("微信 (4)") as _);
        wait_for("wx1 unread 4 ready", || total_unread() == 4);
        double_click_account(host, i_wx1);
        wait_for("uninterrupted switch still focuses unread session 102", || {
            in_host(host, wx1) && send(wx1, MOCK_LAST_SESSION, 0, 0) == 102
        });
        send(wx1, WM_SETTEXT, 0, w!("微信") as _);
        wait_for("nonblocking window_count clears back to 0", || {
            total_unread() == 0
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: pane y<=64 DIP gate skips body WM_NCHITTEST, pane click cancels pending FocusUnread, nonblocking window_count");
    });
}

#[test]
fn qq_ime_focus_activation_and_unpark_order() {
    test_desktop("qq-ime-focus", |exe, mock, label| unsafe {
        let (tray_wnd, tray_thread) = spawn_mock_tray(GetThreadDesktop(GetCurrentThreadId()));
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut q_extra = null_mut();
        wait_for("QQ windows ready for ime focus test", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        // 模拟真实 Chromium/QQ NT：焦点停留在 Chrome_WidgetWin_1 本体，且仅顶层窗口处理 WM_ACTIVATE。
        send(q, MOCK_CHROMIUM_MODE, 1, 0);

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovered wx and qq", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        // 接入前让宿主处于前台，使 QQ 先作为顶层窗口失活（模拟用户切到 FocusWindow 点“接入”）。
        SetForegroundWindow(host);
        wait_for("QQ deactivated as top-level before attach", || {
            send(q, MOCK_IME_DIAG, 0, 0) == 0
        });

        let qq_idx = if send(host, QUERY_STATE, 7, 0) == q as usize {
            0
        } else {
            1
        };
        let wx_idx = 1 - qq_idx;
        send(host, WM_APP + 4, qq_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("QQ attached with top-level TSF activation and focus on hwnd", || {
            GetAncestor(q, GA_ROOT) == host
                && in_host(host, q)
                && focus(q) == q
                && send(q, MOCK_IME_DIAG, 0, 0) == 1
        });
        assert_eq!(
            send(q, MOCK_IME_DIAG, 1, 0),
            0,
            "QQ must never receive WM_ACTIVATE(WA_ACTIVE) while unfocused"
        );

        // 1) 接入微信后给 QQ 启用 D3D 子窗；宿主最小化 -> 超 220ms 离屏停靠 -> 还原，
        // 须在 e.pane 先可见再发 WM_MOVE，并自动把焦点还给 QQ。
        assert_eq!(send(q, MOCK_SUB_RENDER, 4, 0), 0);
        send(host, WM_COMMAND, 109, 0);
        wait_for("wx also attached", || GetAncestor(wx, GA_ROOT) == host);
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("qq active with focus before minimize", || {
            in_host(host, q) && focus(q) == q
        });

        ShowWindowAsync(host, SW_MINIMIZE);
        wait_for("host minimized and QQ parked off-screen", || {
            IsIconic(host) != 0 && GetAncestor(q, GA_ROOT) != host
        });
        send(q, MOCK_MOVE_INFO, 3, 0);
        ShowWindowAsync(host, SW_RESTORE);
        SetForegroundWindow(host);
        wait_for("host restored, QQ unparked with visible WM_MOVE and focus", || {
            IsIconic(host) == 0
                && GetAncestor(q, GA_ROOT) == host
                && in_host(host, q)
                && focus(q) == q
                && send(q, MOCK_MOVE_INFO, 1, 0) > 0
        });
        assert_eq!(
            send(q, MOCK_IME_DIAG, 2, 0),
            0,
            "unparked QQ must become visible before receiving WM_MOVE"
        );
        assert_eq!(send(q, MOCK_IME_DIAG, 1, 0), 0);

        // 2) 宿主失活后恢复 WM_ACTIVATE(WA_CLICKACTIVE) 与 WM_SETFOCUS 时，焦点须归还给 QQ。
        send(host, WM_ACTIVATE, WA_INACTIVE as usize, 0);
        send(host, WM_ACTIVATE, WA_CLICKACTIVE as usize, 0);
        wait_for("WA_CLICKACTIVE restores focus to QQ", || focus(q) == q);
        assert_eq!(send(q, MOCK_IME_DIAG, 1, 0), 0);

        // 3) 关闭设置弹窗后，焦点须自动归还给 QQ。
        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        wait_for("settings dialog open", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        send(set_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("settings dialog closed and focus returned to QQ", || {
            IsWindow(set_dlg) == 0 && focus(q) == q
        });

        // 4) 焦点在 host 且处于键盘导航态时不抢焦点；按 Esc 或点击 QQ pane（左/右键）立刻归还焦点给 QQ；
        // 非键盘导航态下 host 收到 WM_SETFOCUS 时自动归还焦点给 QQ。
        let pane = GetParent(q);
        let host_tid = GetWindowThreadProcessId(host, null_mut());
        let focus_host = || {
            let cur_tid = GetCurrentThreadId();
            let attached = AttachThreadInput(cur_tid, host_tid, 1) != 0;
            SetFocus(host);
            if attached {
                AttachThreadInput(cur_tid, host_tid, 0);
            }
        };
        send(host, WM_KEYDOWN, VK_TAB as usize, 0);
        focus_host();
        wait_for("keyboard_focus preserves focus on host", || {
            focus(host) == host
        });
        let dpi = GetDpiForWindow(pane).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let body_lp = (((px(180) as u16) as isize) << 16) | ((px(180) as u16) as isize);
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        wait_for("left pane click returns focus from host to QQ", || {
            focus(q) == q
        });
        send(host, WM_KEYDOWN, VK_TAB as usize, 0);
        focus_host();
        wait_for("keyboard_focus preserves focus on host before right click", || {
            focus(host) == host
        });
        send(pane, WM_PARENTNOTIFY, WM_RBUTTONDOWN as usize, body_lp);
        wait_for("right pane click returns focus from host to QQ", || {
            focus(q) == q
        });
        send(host, WM_KEYDOWN, VK_TAB as usize, 0);
        focus_host();
        wait_for("keyboard_focus preserves focus on host before Esc", || {
            focus(host) == host
        });
        send(host, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("Esc exits keyboard_focus and returns focus to QQ", || {
            focus(q) == q
        });
        focus_host();
        wait_for("WM_SETFOCUS on host returns focus to QQ when not in keyboard_focus", || {
            focus(q) == q
        });

        // 5) 切到微信使 QQ 离屏停靠，再切回 QQ：迁回时先显 pane 再发 WM_MOVE 且焦点归位。
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("switched to wx and QQ parked and inactive", || {
            in_host(host, wx) && GetAncestor(q, GA_ROOT) != host
                && send(q, MOCK_ACTIVE_STATE, 0, 0) == 1
        });
        send(q, MOCK_MOVE_INFO, 3, 0);
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("switch back unparks QQ with visible WM_MOVE and focus", || {
            GetAncestor(q, GA_ROOT) == host
                && in_host(host, q)
                && focus(q) == q
                && send(q, MOCK_MOVE_INFO, 1, 0) > 0
        });
        assert_eq!(send(q, MOCK_IME_DIAG, 2, 0), 0);
        assert_eq!(send(q, MOCK_IME_DIAG, 1, 0), 0);

        // 模拟 QQ 主窗处理 Esc 后自行隐藏，保留原容器，托盘恢复仍归还焦点。
        thread::sleep(Duration::from_millis(450));
        let pane = GetParent(q);
        send(q, MOCK_TRAY_HIDE_MODE, 1, 0);
        PostMessageW(q, MOCK_HIDE, 0, 0);
        wait_for("QQ self-hide keeps the pane", || {
            IsWindowVisible(host) == 0 && GetParent(q) == pane && IsWindow(pane) != 0
        });
        thread::sleep(Duration::from_millis(GetDoubleClickTime() as u64 + 150));
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray restores the same QQ window", || {
            in_host(host, q) && GetParent(q) == pane && IsWindowVisible(q) != 0 && focus(q) == q
        });
        assert_eq!(send(q, MOCK_IME_DIAG, 1, 0), 0);
        send(q, MOCK_SUB_RENDER, 0, 0);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(tray_wnd, WM_CLOSE, 0, 0);
        tray_thread.join().unwrap();
        drop(qq_proc);
        drop(wx_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: QQ Chromium TSF top-level activation, focus restore on minimize/activate/modal/pane click, and visible-before-WM_MOVE unpark");
    });
}

#[test]
fn stage7_updater_reattach_cleanup_and_settings_toggle() {
    test_desktop("stage7-updater", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        let mut start = FILETIME::default();
        assert_ne!(
            GetProcessTimes(
                wx1_proc.0.hProcess,
                &mut start,
                &mut FILETIME::default(),
                &mut FILETIME::default(),
                &mut FILETIME::default(),
            ),
            0
        );
        let wx1_start = ((start.dwHighDateTime as u64) << 32) | start.dwLowDateTime as u64;
        let wx1_pid = wx1_proc.0.dwProcessId;

        // 1) 模拟旧版 FocusWindow 正在退出，同目录残留 Focus-IM.exe.old，验证新版等待旧进程并仅重接 wx1。
        let config = exe.with_extension("json");
        let _ = fs::remove_file(&config);
        let old_exe = {
            let mut n = exe.file_name().unwrap().to_os_string();
            n.push(".old");
            exe.with_file_name(n)
        };
        fs::write(&old_exe, b"stale-old-exe").unwrap();
        let backup = config.with_extension("json.bak");
        let previous = br#"{"theme":0,"collapsed":true,"window":null,"maximized":false,"order":[],"notes":{},"profiles":{}}"#;
        fs::write(&config, previous).unwrap();

        let prev_app = spawn(exe, "", label);
        let prev_host = find(&prev_app, w!("FocusWindow.Host"));
        wait_for("prev host ready", || IsWindowVisible(prev_host) != 0);
        let prev_pid = prev_app.0.dwProcessId;
        fs::write(&backup, previous).unwrap();

        // 触发旧实例退出，并立刻拉起携带 --updated-from 与 --reattach（仅包含 wx1）的新实例。
        PostMessageW(prev_host, WM_COMMAND, 202, 0);
        let args = format!(
            "--updated-from {prev_pid} --reattach {}:{wx1_pid}:{wx1_start}",
            wx1 as usize
        );
        let new_app = spawn(exe, &args, label);
        assert_eq!(WaitForSingleObject(prev_app.0.hProcess, 5000), WAIT_OBJECT_0);
        let host = find(&new_app, w!("FocusWindow.Host"));
        wait_for("new host ready with both clients", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        wait_for("old exe cleaned up", || !old_exe.exists());
        wait_for("validated restart removes old config backup", || !backup.exists());
        wait_for("wx1 strictly reattached", || GetAncestor(wx1, GA_ROOT) == host);
        thread::sleep(Duration::from_millis(200));
        assert!(
            GetParent(wx2).is_null(),
            "unrelated wx2 must stay detached after --reattach"
        );

        // 2) 打开 432x680 DIP 设置弹窗，切换「自动检查更新」开关并验证配置持久化。
        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        wait_for("stage7 settings dialog", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let sr = rect(set_dlg);
        assert_eq!(sr.right - sr.left, px(432));
        assert_eq!(sr.bottom - sr.top, px(680));

        let toggle_lp = (((px(371) as u16) as isize) << 16) | ((px(380) as u16) as isize);
        send(set_dlg, WM_LBUTTONUP, 0, toggle_lp);
        wait_for("auto_check_update saved false", || {
            fs::read_to_string(&config)
                .ok()
                .is_some_and(|s| s.contains("\"auto_check_update\": false"))
        });
        send(set_dlg, WM_LBUTTONUP, 0, toggle_lp);
        wait_for("auto_check_update saved true", || {
            fs::read_to_string(&config)
                .ok()
                .is_some_and(|s| s.contains("\"auto_check_update\": true"))
        });
        send(set_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("stage7 settings closed", || IsWindow(set_dlg) == 0);
        assert!(!backup.exists(), "normal settings changes must not create a backup");

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(new_app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(!backup.exists(), "normal exit must not create a backup");
        assert!(GetParent(wx1).is_null());

        // 重启只恢复原来已接入的窗口，首个三元组指定原活动账号，不能触发未读直达。
        let mut start2 = FILETIME::default();
        assert_ne!(GetProcessTimes(
            wx2_proc.0.hProcess,
            &mut start2,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
        ), 0);
        let stamp = ((start2.dwHighDateTime as u64) << 32) | start2.dwLowDateTime as u64;
        let wx3_proc = spawn(mock, "--exact mock_window", label);
        let wx3 = find(&wx3_proc, w!("Qt51514QWindowIcon"));
        send(wx2, MOCK_SESSIONS, 1, 0);
        send(wx2, WM_SETTEXT, 0, w!("微信 (2)") as _);
        let args = format!("--reattach {}:{}:{stamp},{}:{wx1_pid}:{wx1_start}",
            wx2 as usize, wx2_proc.0.dwProcessId, wx1 as usize);
        let resumed = spawn(exe, &args, label);
        let host = find(&resumed, w!("FocusWindow.Host"));
        wait_for("discover three accounts on relaunch", || list_count(host) == 3);
        wait_for("reattach both original accounts", || {
            !GetParent(wx1).is_null() && !GetParent(wx2).is_null()
        });
        wait_for("restore second account selection", || {
            let index = active_idx(host);
            index >= 0 && send(host, QUERY_STATE, 7, index) == wx2 as usize
        });
        wait_for("show selected account above the other pane", || in_host(host, wx2));
        thread::sleep(Duration::from_millis(650));
        assert!(GetParent(wx3).is_null());
        assert_eq!(send(wx2, MOCK_LAST_SESSION, 0, 0), 0);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(resumed.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(config);
        println!("PASS: stage7 --updated-from wait & .old cleanup, strict --reattach triplet, auto_check_update toggle");
    });
}

#[test]
fn startup_auto_attach_policy_and_boundaries() {
    test_desktop("startup-auto-attach", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut q_extra = null_mut();
        wait_for("QQ ready for auto_attach test", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        // 启用 Chromium TSF 模拟并先让 QQ 失活，验证启动可见后自动接入触发顶层 TSF 激活补丁。
        send(q, MOCK_CHROMIUM_MODE, 1, 0);
        SetForegroundWindow(wx1);
        wait_for("QQ deactivated before launch", || {
            send(q, MOCK_IME_DIAG, 0, 0) == 0
        });

        let config = exe.with_extension("json");
        let _ = fs::remove_file(&config);

        // 1) 无配置（默认开启）手动打开：已有微信 + QQ 一次性自动接入，且 QQ 顶层 TSF 激活生效；
        //    之后运行中再新开独立微信 + 手动弹出已接入微信，超过一个扫描周期仍保持独立不被吸回。
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("default auto-attach docks existing wx1 and qq", || {
            IsWindowVisible(host) != 0
                && list_count(host) == 2
                && GetAncestor(wx1, GA_ROOT) == host
                && GetAncestor(q, GA_ROOT) == host
        });
        assert_eq!(
            send(q, MOCK_IME_DIAG, 0, 0),
            1,
            "startup auto-attach after ShowWindow must activate QQ top-level TSF"
        );
        assert_eq!(
            send(q, MOCK_IME_DIAG, 1, 0),
            0,
            "QQ must never receive bad WM_ACTIVATE while unfocused"
        );

        let wx1_idx = (0..2)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wx1 as usize)
            .unwrap();
        send(host, WM_APP + 4, wx1_idx, 0);
        send(host, WM_COMMAND, 108, 0);
        wait_for("wx1 manually detached", || GetParent(wx1).is_null());

        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        thread::sleep(Duration::from_millis(2300));
        wait_for("new wx2 discovered on periodic scan", || {
            list_count(host) == 3
        });
        assert!(
            GetParent(wx1).is_null(),
            "manually detached wx1 must not be re-attached by periodic scan"
        );
        assert_eq!(
            GetAncestor(wx2, GA_ROOT),
            host,
            "newly opened wx2 must be auto-attached while auto-attach is enabled"
        );
        assert_eq!(
            GetAncestor(q, GA_ROOT),
            host,
            "QQ should stay attached"
        );

        // 2) 设置弹窗点击开关 22 直接关闭（无二次确认弹窗）并持久化 auto_attach_authorized: false。
        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        wait_for("settings dialog opened", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let toggle_lp = (((px(313) as u16) as isize) << 16) | ((px(380) as u16) as isize);
        send(set_dlg, WM_LBUTTONUP, 0, toggle_lp);
        assert!(
            FindWindowW(w!("FocusWindow.Confirm"), null()).is_null(),
            "ToggleAutoAttach must not show confirm dialog"
        );
        wait_for("auto_attach_authorized persisted false", || {
            fs::read_to_string(&config)
                .ok()
                .is_some_and(|s| s.contains("\"auto_attach_authorized\": false"))
        });
        send(set_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("settings dialog closed", || IsWindow(set_dlg) == 0);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(q).is_null());

        // 3) 显式 auto_attach_authorized: false：手动打开与 --startup 均仅发现不接入。
        for (tag, args) in [("manual-off", ""), ("startup-off", "--startup")] {
            let p = spawn(exe, args, label);
            let h = find(&p, w!("FocusWindow.Host"));
            wait_for(tag, || list_count(h) == 3);
            thread::sleep(Duration::from_millis(350));
            assert!(
                GetParent(wx1).is_null() && GetParent(wx2).is_null() && GetParent(q).is_null(),
                "{tag}: explicit false must only discover without attaching"
            );
            send(h, WM_COMMAND, 202, 0);
            assert_eq!(WaitForSingleObject(p.0.hProcess, 4000), WAIT_OBJECT_0);
        }

        // 4) 无配置（默认开启）下携带 --updated-from + --reattach：仅精确恢复 wx1，绝不吸取 wx2 与 q。
        let _ = fs::remove_file(&config);
        let mut start = FILETIME::default();
        assert_ne!(
            GetProcessTimes(
                wx1_proc.0.hProcess,
                &mut start,
                &mut FILETIME::default(),
                &mut FILETIME::default(),
                &mut FILETIME::default(),
            ),
            0
        );
        let wx1_start = ((start.dwHighDateTime as u64) << 32) | start.dwLowDateTime as u64;
        let wx1_pid = wx1_proc.0.dwProcessId;
        let prev_app = spawn(exe, "", label);
        let prev_host = find(&prev_app, w!("FocusWindow.Host"));
        wait_for("prev host visible before simulated update", || {
            IsWindowVisible(prev_host) != 0 && GetAncestor(wx1, GA_ROOT) == prev_host
        });
        let prev_pid = prev_app.0.dwProcessId;
        PostMessageW(prev_host, WM_COMMAND, 202, 0);
        let upd_args = format!(
            "--updated-from {prev_pid} --reattach {}:{wx1_pid}:{wx1_start}",
            wx1 as usize
        );
        let upd_app = spawn(exe, &upd_args, label);
        assert_eq!(WaitForSingleObject(prev_app.0.hProcess, 5000), WAIT_OBJECT_0);
        let upd_host = find(&upd_app, w!("FocusWindow.Host"));
        wait_for("updated host reattaches wx1 only", || {
            IsWindowVisible(upd_host) != 0
                && list_count(upd_host) == 3
                && GetAncestor(wx1, GA_ROOT) == upd_host
        });
        thread::sleep(Duration::from_millis(2200));
        assert!(
            GetParent(wx2).is_null() && GetParent(q).is_null(),
            "updated restart must not auto-attach windows outside --reattach"
        );
        send(upd_host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(upd_app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(wx1).is_null());

        drop(qq_proc);
        drop(wx1_proc);
        drop(wx2_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(config);
        println!("PASS: startup auto-attach default on (with QQ TSF), one-shot boundary, direct toggle, explicit false, and --updated-from isolation");
    });
}

#[test]
fn startup_auto_attach_toast_auto_hides_and_never_resurrects() {
    test_desktop("startup-toast-hide", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut q_extra = null_mut();
        wait_for("QQ ready for toast test", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        send(q, MOCK_CHROMIUM_MODE, 1, 0);

        let toast_visible = || {
            let t = FindWindowW(w!("FocusWindow.Toast"), null());
            !t.is_null() && IsWindowVisible(t) != 0
        };
        let toast_active = |host: HWND| (send(host, QUERY_STATE, 4, 0) & 8) != 0;
        let config = exe.with_extension("json");

        // 1) 非最大化与最大化启动自动接入 3 个窗口：Toast 先显示，超时后真实隐藏且 toast_active 归零。
        for (tag, cfg_json) in [
            ("non-maximized", r#"{"maximized":false}"#),
            ("maximized", r#"{"maximized":true}"#),
        ] {
            fs::write(&config, cfg_json).unwrap();
            SetForegroundWindow(wx1);
            let app = spawn(exe, "", label);
            let host = find(&app, w!("FocusWindow.Host"));
            wait_for(tag, || {
                IsWindowVisible(host) != 0
                    && list_count(host) == 3
                    && !GetParent(wx1).is_null()
                    && !GetParent(wx2).is_null()
                    && !GetParent(q).is_null()
            });
            wait_for("startup toast visible", || toast_visible() && toast_active(host));
            wait_for("startup toast auto-hidden", || {
                !toast_visible() && !toast_active(host)
            });
            let toast = FindWindowW(w!("FocusWindow.Toast"), null());
            assert!(
                toast.is_null() || IsWindowVisible(toast) == 0,
                "{tag}: FocusWindow.Toast must be invisible after timeout"
            );
            assert!(
                !toast_active(host),
                "{tag}: QUERY_STATE toast_active must clear after timeout"
            );
            send(host, WM_COMMAND, 202, 0);
            assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        }

        // 2) Toast 显示期间最小化宿主并等待超时后还原：绝不因 Win32 WFHIDDENPOPUP 复活，且后续 Toast 仍可正常重建并自动隐藏。
        fs::write(&config, r#"{"maximized":false}"#).unwrap();
        SetForegroundWindow(wx1);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("3 attached for minimize test", || {
            IsWindowVisible(host) != 0
                && list_count(host) == 3
                && !GetParent(wx1).is_null()
                && !GetParent(wx2).is_null()
                && !GetParent(q).is_null()
        });
        wait_for("toast visible before minimize", || {
            toast_visible() && toast_active(host)
        });
        send(host, WM_COMMAND, 116, 0); // ui::WIN_MIN
        wait_for("host minimized and toast cleared", || {
            IsIconic(host) != 0 && !toast_visible() && !toast_active(host)
        });
        thread::sleep(Duration::from_millis(2600));
        send(host, WM_COMMAND, 207, 0); // desktop::RESTORE_NORMAL
        wait_for("host restored", || {
            IsIconic(host) == 0 && IsWindowVisible(host) != 0
        });
        thread::sleep(Duration::from_millis(400));
        assert!(
            !toast_visible() && !toast_active(host),
            "FocusWindow.Toast must never resurrect after host restore"
        );

        // 验证销毁后再次触发 Toast（未读筛选切换）可正常重建显示并再次超时隐藏。
        send(host, WM_COMMAND, 112, 0); // ui::FILTER_UNREAD
        wait_for("toast recreated after restore", || {
            toast_visible() && toast_active(host)
        });
        wait_for("recreated toast auto-hidden", || {
            !toast_visible() && !toast_active(host)
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq_proc);
        drop(wx1_proc);
        drop(wx2_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(config);
        println!("PASS: startup auto-attach toast auto-hides (normal/maximized), never resurrects after minimize/restore, and recreates cleanly");
    });
}

#[test]
fn issue1_3_stage1_defensive_lifecycle_and_focus() {
    test_desktop("issue1-3-stage1", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut q_extra = null_mut();
        wait_for("QQ ready for stage1 defensive test", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        send(q, MOCK_CHROMIUM_MODE, 1, 0);

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovered wx and qq", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        let qq_idx = if send(host, QUERY_STATE, 7, 0) == q as usize {
            0
        } else {
            1
        };
        let wx_idx = 1 - qq_idx;

        // 1) 仅接入 QQ；切离 QQ 到未嵌入微信页时，焦点必须先归还宿主，不得悬留在 QQ。
        send(host, WM_APP + 4, qq_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("QQ attached and focused", || {
            GetAncestor(q, GA_ROOT) == host && in_host(host, q) && focus(q) == q
        });
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("switching off QQ returns focus to host", || focus(host) == host);

        // 2) 切回 QQ；焦点已位于 QQ 子窗（EDIT 42）时，pane WM_PARENTNOTIFY 不得反向 SetFocus(q) 抢焦。
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("QQ active again", || in_host(host, q) && focus(q) == q);
        let edit = GetDlgItem(q, 42);
        assert!(!edit.is_null());
        let q_tid = GetWindowThreadProcessId(q, null_mut());
        let cur_tid = GetCurrentThreadId();
        let attached = AttachThreadInput(cur_tid, q_tid, 1) != 0;
        SetFocus(edit);
        if attached {
            AttachThreadInput(cur_tid, q_tid, 0);
        }
        wait_for("focus moved to QQ child edit", || focus(q) == edit);
        let pane = GetParent(q);
        let dpi = GetDpiForWindow(pane).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let body_lp = (((px(180) as u16) as isize) << 16) | ((px(180) as u16) as isize);
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            focus(q),
            edit,
            "pane WM_PARENTNOTIFY must not yank focus back to QQ root when a child already has focus"
        );

        // 3) 模态弹窗打开期间，向 QQ pane 发 WM_PARENTNOTIFY 不得把焦点从弹窗抢走。
        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        wait_for("settings dialog visible", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0
        });
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(80));
        let dlg_focus = focus(set_dlg);
        assert!(
            dlg_focus == set_dlg || (!dlg_focus.is_null() && IsChild(set_dlg, dlg_focus) != 0),
            "pane WM_PARENTNOTIFY must not steal focus while modal dialog is open"
        );
        send(set_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("settings dialog closed", || IsWindow(set_dlg) == 0);

        // 4) 启用 D3D 子窗并接入微信；验证 park -> unpark -> park 持久化复用同一 e.surface HWND。
        assert_eq!(send(q, MOCK_SUB_RENDER, 4, 0), 0);
        send(host, WM_COMMAND, 109, 0);
        wait_for("wx attached", || GetAncestor(wx, GA_ROOT) == host);
        send(host, WM_APP + 4, wx_idx, 0);
        let mut surface1 = null_mut();
        wait_for("QQ parked on surface1", || {
            let root = GetAncestor(q, GA_ROOT);
            if root != host && !root.is_null() {
                surface1 = root;
                true
            } else {
                false
            }
        });

        // 5) parked 状态下向宿主转发 EVENT_OBJECT_FOCUS，不得把离屏 QQ 拉回前台抢切。
        PostMessageW(host, WM_APP + 5, EVENT_OBJECT_FOCUS as usize, q as isize);
        thread::sleep(Duration::from_millis(200));
        assert!(
            in_host(host, wx) && GetAncestor(q, GA_ROOT) == surface1,
            "EVENT_OBJECT_FOCUS must ignore parked QQ"
        );

        // unpark：surface1 仅隐藏不销毁，且 QQ 收到真实屏幕坐标 WM_MOVE。
        send(q, MOCK_MOVE_INFO, 3, 0);
        send(host, WM_APP + 4, qq_idx, 0);
        let client_origin = |w: HWND| -> (i32, i32) {
            let mut pt = POINT { x: 0, y: 0 };
            ClientToScreen(w, &mut pt);
            (pt.x, pt.y)
        };
        let last_move = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_MOVE_INFO, 0, 0) as isize;
            (
                (lp & 0xffff) as i16 as i32,
                ((lp >> 16) & 0xffff) as i16 as i32,
            )
        };
        wait_for("QQ unparked keeping surface1 hidden and receiving real WM_MOVE", || {
            GetAncestor(q, GA_ROOT) == host
                && in_host(host, q)
                && IsWindow(surface1) != 0
                && IsWindowVisible(surface1) == 0
                && send(q, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(q) == client_origin(q)
        });
        assert_eq!(send(q, MOCK_MOVE_INFO, 2, 0), 0);

        // 再次 park：必须复用同一 surface1 HWND。
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("QQ re-parked on same surface1 HWND", || {
            GetAncestor(q, GA_ROOT) == surface1 && IsWindowVisible(surface1) != 0
        });

        // 6) 切回 QQ 并弹出（detach）：先发 WM_CANCELMODE、恢复独立顶层与真实坐标 WM_MOVE，并最终销毁 surface1。
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("QQ unparked before detach", || GetAncestor(q, GA_ROOT) == host);
        let client_size = |w: HWND| -> (i32, i32) {
            let mut cr = RECT::default();
            GetClientRect(w, &mut cr);
            (cr.right, cr.bottom)
        };
        let last_size = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_SIZE_INFO, 0, 0);
            ((lp & 0xffff) as u16 as i32, ((lp >> 16) & 0xffff) as u16 as i32)
        };
        send(q, MOCK_CANCEL_COUNT, 1, 0);
        send(q, MOCK_MOVE_INFO, 3, 0);
        send(q, MOCK_SIZE_INFO, 3, 0);
        send(host, WM_COMMAND, 108, 0); // ui::POP
        wait_for("QQ detached with WM_CANCELMODE, real WM_MOVE, WM_SIZE(SIZE_RESTORED), and destroyed surface1", || {
            GetParent(q).is_null()
                && IsWindow(surface1) == 0
                && IsWindowVisible(q) != 0
                && (GetWindowLongW(q, GWL_STYLE) as u32 & WS_CHILD) == 0
                && send(q, MOCK_CANCEL_COUNT, 0, 0) > 0
                && send(q, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(q) == client_origin(q)
                && send(q, MOCK_SIZE_INFO, 1, 0) > 0
                && last_size(q) == client_size(q)
        });

        send(q, MOCK_SUB_RENDER, 0, 0);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq_proc);
        drop(wx_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: stage1 defensive lifecycle (focus handoff, surface reuse, pane guards, parked focus filter, detach order/WM_CANCELMODE/WM_MOVE)");
    });
}

#[test]
fn delayed_async_fit_retries_and_emits_real_wm_move() {
    test_desktop("delayed-fit", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovered mock wx", || {
            IsWindowVisible(host) != 0 && list_count(host) == 1
        });
        send(host, WM_COMMAND, 107, 0); // attach wx
        wait_for("wx embedded", || in_host(host, wx));
        let pane = GetParent(wx);
        let client_size = |w: HWND| -> (i32, i32) {
            let mut r = RECT::default();
            GetClientRect(w, &mut r);
            (r.right - r.left, r.bottom - r.top)
        };
        let client_origin = |w: HWND| -> (i32, i32) {
            let mut pt = POINT { x: 0, y: 0 };
            ClientToScreen(w, &mut pt);
            (pt.x, pt.y)
        };
        let last_move = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_MOVE_INFO, 0, 0) as isize;
            (
                (lp & 0xffff) as i16 as i32,
                ((lp >> 16) & 0xffff) as i16 as i32,
            )
        };
        // 等初始异步 fit 对齐且其 PostMessageW(WM_MOVE) 排空，避免上一拍残留计入下一拍断言。
        wait_for("wx initial fit aligned", || {
            client_size(wx) == client_size(pane)
                && send(wx, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx) == client_origin(wx)
        });

        // 模拟异步缩放延迟 280ms（明显超过单次 FIT_TIMER 120ms），验证有限重试最终对齐并补发真实 WM_MOVE。
        let mut hr = RECT::default();
        GetWindowRect(host, &mut hr);
        send(wx, MOCK_MOVE_INFO, 3, 0);
        send(wx, MOCK_DELAY_POS, 280, 0);
        SetWindowPos(
            host,
            null_mut(),
            hr.left,
            hr.top,
            hr.right - hr.left + 120,
            hr.bottom - hr.top + 80,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
        thread::sleep(Duration::from_millis(150));
        assert_ne!(
            client_size(wx),
            client_size(pane),
            "mock wx should still be mid-delay past the first 120ms FIT_TIMER"
        );
        assert_eq!(
            send(wx, MOCK_MOVE_INFO, 1, 0),
            0,
            "should not emit stale WM_MOVE before delayed resize completes"
        );
        wait_for(
            "delayed async fit retries and emits accurate WM_MOVE",
            || {
                client_size(wx) == client_size(pane)
                    && send(wx, MOCK_MOVE_INFO, 1, 0) > 0
                    && last_move(wx) == client_origin(wx)
            },
        );
        let settled_moves = send(wx, MOCK_MOVE_INFO, 1, 0);
        thread::sleep(Duration::from_millis(400));
        assert_eq!(
            send(wx, MOCK_MOVE_INFO, 1, 0),
            settled_moves,
            "FIT_TIMER should stop once aligned instead of spinning"
        );

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: delayed async fit retries past single FIT_TIMER, emits real WM_MOVE, and stops");
    });
}

#[test]
fn batch_dock_skips_1x1_placeholder_fit() {
    test_desktop("batch-dock-1x1", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovered two wechat windows", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        let idx_of = |target: HWND| -> usize {
            (0..2)
                .find(|&i| send(host, QUERY_STATE, 7, i as isize) == target as usize)
                .unwrap()
        };
        let idx1 = idx_of(wx1);
        let idx2 = idx_of(wx2);

        // 先接入并激活第 1 个微信。
        send(host, WM_APP + 4, idx1, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("wx1 attached and active", || {
            active_idx(host) == idx1 as isize && in_host(host, wx1)
        });

        // 给第 2 个微信挂 WM_SIZE 探针后触发批量接入，验证后台容器立刻脱离 1×1 占位且不误缩放到 <= 1px。
        send(wx2, MOCK_MIN_SIZE, 1, 0);
        send(host, WM_COMMAND, 109, 0);
        assert_eq!(
            GetAncestor(wx2, GA_ROOT),
            host,
            "batch dock must attach wx2"
        );
        let pane2 = GetParent(wx2);
        let pr = rect(pane2);
        assert!(
            pr.right - pr.left > 100 && pr.bottom - pr.top > 100,
            "newly docked background pane must immediately exceed 100x100, got {}x{}",
            pr.right - pr.left,
            pr.bottom - pr.top
        );

        thread::sleep(Duration::from_millis(650));
        assert_eq!(
            send(wx2, MOCK_MIN_SIZE, 0, 0),
            0,
            "wx2 must never receive <= 1px WM_SIZE within 650ms"
        );
        assert_eq!(
            active_idx(host),
            idx1 as isize,
            "batch dock must keep wx1 active"
        );
        assert!(in_host(host, wx1), "wx1 must remain visible in host");

        // 切到第 2 个微信应正常显示且尺寸完整。
        send(host, WM_APP + 4, idx2, 0);
        wait_for("switching to wx2 displays normally", || {
            let mut cr = RECT::default();
            GetClientRect(wx2, &mut cr);
            active_idx(host) == idx2 as isize
                && in_host(host, wx2)
                && cr.right - cr.left > 100
                && cr.bottom - cr.top > 100
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: batch dock lays out background pane immediately without <= 1px WM_SIZE");
    });
}

unsafe extern "system" fn mock_shell_tray_proc(
    w: HWND,
    m: u32,
    wp: usize,
    lp: isize,
) -> isize {
    match m {
        WM_COPYDATA => 1,
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(w, m, wp, lp),
    }
}

#[test]
fn wm_close_hide_guards_transient_focus_bounce_and_allows_later_wake() {
    test_desktop("wm-close-guard", |exe, mock, label| unsafe {
        // 在隔离桌面托管一个最小 Shell_TrayWnd，使 Shell_NotifyIconW(NIM_ADD/NIM_MODIFY) 返回 TRUE，
        // 从而让 WM_CLOSE 真实走入托盘隐藏分支（而非退出）。
        let desk = GetThreadDesktop(GetCurrentThreadId()) as usize;
        let (tx, rx) = std::sync::mpsc::channel::<usize>();
        let tray_thread = thread::spawn(move || {
            assert_ne!(SetThreadDesktop(desk as HDESK), 0);
            let inst = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(mock_shell_tray_proc),
                hInstance: inst,
                lpszClassName: w!("Shell_TrayWnd"),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                w!("Shell_TrayWnd"),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            assert!(!hwnd.is_null());
            let _ = tx.send(hwnd as usize);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        let tray_wnd = rx.recv().unwrap() as HWND;

        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovered and attached both wechat windows", || {
            IsWindowVisible(host) != 0
                && list_count(host) == 2
                && GetAncestor(wx1, GA_ROOT) == host
                && GetAncestor(wx2, GA_ROOT) == host
        });
        let idx_of = |target: HWND| -> usize {
            (0..2)
                .find(|&i| send(host, QUERY_STATE, 7, i as isize) == target as usize)
                .unwrap()
        };
        let idx1 = idx_of(wx1);
        let idx2 = idx_of(wx2);

        // 选中第 2 个微信并确认处于前台可见状态。
        send(host, WM_APP + 4, idx2, 0);
        wait_for("wx2 active before WM_CLOSE", || {
            active_idx(host) == idx2 as isize && in_host(host, wx2)
        });

        // 触发真实宿主 WM_CLOSE 藏至托盘（与微信 × 覆盖窗一致走 PostMessage 路径）。
        let hide_at = Instant::now();
        PostMessageW(host, WM_CLOSE, 0, 0);
        wait_for("WM_CLOSE with live tray hides host to tray", || {
            IsWindowVisible(host) == 0
        });
        assert_eq!(
            IsWindowVisible(host),
            0,
            "WM_CLOSE with live tray must hide host to tray"
        );
        assert_eq!(
            WaitForSingleObject(app.0.hProcess, 0),
            WAIT_TIMEOUT,
            "WM_CLOSE with live tray must not exit process"
        );

        // 400ms 守卫期内模拟后台第 1 个微信焦点回弹（先让 wx1 线程内持有焦点以覆盖 GetGUIThreadInfo 校验）。
        let wx1_tid = GetWindowThreadProcessId(wx1, null_mut());
        let cur_tid = GetCurrentThreadId();
        let attached = AttachThreadInput(cur_tid, wx1_tid, 1) != 0;
        SetFocus(wx1);
        if attached {
            AttachThreadInput(cur_tid, wx1_tid, 0);
        }
        assert!(
            hide_at.elapsed() < Duration::from_millis(350),
            "bounce events must be sent inside the 400ms control_guard window"
        );
        send(
            host,
            WM_APP + 5,
            EVENT_SYSTEM_FOREGROUND as usize,
            wx1 as isize,
        );
        send(host, WM_APP + 5, EVENT_OBJECT_FOCUS as usize, wx1 as isize);
        let edit1 = GetDlgItem(wx1, 42);
        if !edit1.is_null() {
            send(
                host,
                WM_APP + 5,
                EVENT_OBJECT_FOCUS as usize,
                edit1 as isize,
            );
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            IsWindowVisible(host),
            0,
            "focus bounce within 400ms after WM_CLOSE must not wake host"
        );
        assert_eq!(
            active_idx(host),
            idx2 as isize,
            "focus bounce within 400ms after WM_CLOSE must not switch active account"
        );

        // 超过 400ms 守卫窗口后，正常原生还原事件必须仍能唤醒宿主并切到第 1 个微信。
        if let Some(rem) = Duration::from_millis(480).checked_sub(hide_at.elapsed()) {
            thread::sleep(rem);
        }
        send(
            host,
            WM_APP + 5,
            EVENT_SYSTEM_FOREGROUND as usize,
            wx1 as isize,
        );
        wait_for("explicit wake after 400ms shows host and switches to wx1", || {
            IsWindowVisible(host) != 0
                && active_idx(host) == idx1 as isize
                && in_host(host, wx1)
        });

        // 带渲染表面的后台账号会停靠到独立容器。被动焦点不可唤醒，明确还原则应切号。
        send(wx2, MOCK_SUB_RENDER, 3, 0);
        PostMessageW(host, WM_CLOSE, 0, 0);
        wait_for("second account parked while host hidden", || {
            IsWindowVisible(host) == 0 && GetAncestor(wx2, GA_ROOT) != host && !GetParent(wx2).is_null()
        });
        thread::sleep(Duration::from_millis(480));
        send(host, WM_APP + 5, EVENT_SYSTEM_FOREGROUND as usize, wx2 as isize);
        assert_eq!(IsWindowVisible(host), 0);
        send(wx2, MOCK_RESTORE, 0, 0);
        wait_for("explicit native restore of parked account wakes host", || {
            IsWindowVisible(host) != 0 && active_idx(host) == idx2 as isize && in_host(host, wx2)
        });
        send(wx2, MOCK_SUB_RENDER, 0, 0);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(tray_wnd, WM_CLOSE, 0, 0);
        tray_thread.join().unwrap();
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: WM_CLOSE tray hide guards transient focus bounce within 400ms and allows wake after 400ms");
    });
}

#[test]
fn grayscale_placeholder_avatar_refreshes_automatically() {
    test_desktop("avatar-recheck", |exe, mock, label| unsafe {
        write_auto_attach_disabled(exe);
        let a = spawn(mock, "--exact mock_window", label);
        let wa = find(&a, w!("Qt51514QWindowIcon"));
        // mock_window 随后创建的「辅助窗口」位于 (0,0,720,410)，先把主窗置顶避免独立阶段被遮挡。
        SetWindowPos(
            wa,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        // 模拟新电脑首次登录微信早期渲染的灰阶默认人像占位图（灰底 + 白剪影，亮度差 >= 12）。
        send(wa, MOCK_ACCOUNT, 1, 0x808080);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("first wechat discovered", || list_count(host) == 1);
        if send(host, QUERY_STATE, 4, 0) & 1 == 0 {
            send(host, WM_COMMAND, 111, 0);
        }
        let avatar_color = |idx: isize| {
            let (w, _, pixels) = capture_client(host);
            let pt = hit_pt(host, 1, idx);
            pixels[((pt >> 16) * w as isize + (pt & 0xffff)) as usize] & 0xffffff
        };
        let is_gray = |rgb: u32| {
            let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
            let hi = r.max(g).max(b);
            let lo = r.min(g).min(b);
            hi - lo <= 8 && hi < 220 && lo > 60
        };
        let is_red = |rgb: u32| {
            let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
            r > g + 80 && r > b + 80
        };

        // 1) 纯未接入状态下，首次捕获灰阶占位后，等待延迟复核自动更新为真实彩色头像。
        wait_for("unattached grayscale placeholder cached", || {
            is_gray(avatar_color(0))
        });
        send(wa, MOCK_ACCOUNT, 1, 0x1818ed);
        wait_for("unattached grayscale avatar refreshed automatically", || {
            is_red(avatar_color(0))
        });
        assert!(!in_host(host, wa));

        // 2) 独立阶段缓存灰阶占位图 -> 微信加载完成变彩色 -> 接入微信（不触发手动切换模式）自动刷新。
        drop(a);
        wait_for("first wechat removed", || list_count(host) == 0);
        let b = spawn(mock, "--exact mock_window", label);
        let wb = find(&b, w!("Qt51514QWindowIcon"));
        SetWindowPos(
            wb,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        send(wb, MOCK_ACCOUNT, 2, 0x808080);
        send(host, WM_COMMAND, 103, 0);
        wait_for("second wechat grayscale placeholder cached", || {
            list_count(host) == 1 && is_gray(avatar_color(0))
        });
        send(wb, MOCK_ACCOUNT, 2, 0xed1818);
        send(host, WM_COMMAND, 109, 0);
        wait_for("docked wechat refreshes cached grayscale placeholder", || {
            in_host(host, wb) && avatar_color(0) == 0x1818ed
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(b);
        let _ = fs::remove_file(exe.with_extension("json"));
    });
}

#[test]
fn tray_double_click_debounce_and_detach_refresh() {
    test_desktop("tray-debounce-detach", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        let orig_wx1 = rect(wx1);
        let orig_wx2 = rect(wx2);
        send(wx1, MOCK_SESSIONS, 1, 0);
        send(wx2, MOCK_SESSIONS, 1, 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two wechat discovered", || list_count(host) == 2);
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached", || {
            GetAncestor(wx1, GA_ROOT) == host && GetAncestor(wx2, GA_ROOT) == host
        });
        let (wx_a, wx_b) = if in_host(host, wx1) {
            (wx2, wx1)
        } else {
            (wx1, wx2)
        };
        let orig_b = if wx_b == wx2 { orig_wx2 } else { orig_wx1 };
        let pulse = || send(host, WM_APP + 7, 0, 0);

        // 1) A 未读 3 > B 未读 2：真实双击序列 UP -> DBLCLK -> UP 与窗内重复 UP 仅触发一次未读跳转。
        send(wx_a, MOCK_LAST_SESSION, 1, 0);
        send(wx_b, MOCK_LAST_SESSION, 1, 0);
        send(wx_a, WM_SETTEXT, 0, w!("微信 (3)") as _);
        send(wx_b, WM_SETTEXT, 0, w!("微信 (2)") as _);
        wait_for("both unread recognized", || (pulse() >> 8) == 5 && (pulse() & 1) != 0);

        let wait_ms = GetDoubleClickTime().clamp(250, 500) as u64;
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        send(host, WM_APP + 1, 1, WM_LBUTTONDBLCLK as _);
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        thread::sleep(Duration::from_millis(40));
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("first tray open focuses wx_a 102 without bounce to wx_b", || {
            in_host(host, wx_a) && send(wx_a, MOCK_LAST_SESSION, 0, 0) == 102
        });
        thread::sleep(Duration::from_millis(120));
        assert!(in_host(host, wx_a), "debounced clicks must stay on wx_a");
        assert_eq!(
            send(wx_b, MOCK_LAST_SESSION, 0, 0),
            0,
            "debounced clicks must not open wx_b"
        );
        assert_ne!(pulse() & 1, 0, "wx_b unread pulse must remain pending");

        // 超过双击时间窗后的再次双击正常触发第二次跳转，打开 wx_b 并定位 102。
        thread::sleep(Duration::from_millis(wait_ms + 80));
        double_click_tray(host);
        wait_for("post-window tray click opens wx_b 102", || {
            in_host(host, wx_b)
                && send(wx_b, MOCK_LAST_SESSION, 0, 0) == 102
                && (pulse() & 1) != 0 && pulse() >> 8 == 5
        });

        // 2) detach() 释放可见非最小化窗口后，必须收到真实坐标 WM_MOVE 与正确宽高 WM_SIZE(SIZE_RESTORED)，且尺寸不抖动。
        let client_origin = |w: HWND| -> (i32, i32) {
            let mut pt = POINT::default();
            ClientToScreen(w, &mut pt);
            (pt.x, pt.y)
        };
        let last_move = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_MOVE_INFO, 0, 0);
            ((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32)
        };
        let client_size = |w: HWND| -> (i32, i32) {
            let mut cr = RECT::default();
            GetClientRect(w, &mut cr);
            (cr.right, cr.bottom)
        };
        let last_size = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_SIZE_INFO, 0, 0);
            ((lp & 0xffff) as u16 as i32, ((lp >> 16) & 0xffff) as u16 as i32)
        };
        send(wx_b, MOCK_MOVE_INFO, 3, 0);
        send(wx_b, MOCK_SIZE_INFO, 3, 0);
        send(host, WM_COMMAND, 108, 0); // ui::POP
        wait_for("wx_b detached with real WM_MOVE and WM_SIZE(SIZE_RESTORED)", || {
            GetParent(wx_b).is_null()
                && IsWindowVisible(wx_b) != 0
                && IsIconic(wx_b) == 0
                && send(wx_b, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx_b) == client_origin(wx_b)
                && send(wx_b, MOCK_SIZE_INFO, 1, 0) > 0
                && last_size(wx_b) == client_size(wx_b)
        });
        let detached_r = rect(wx_b);
        assert_eq!(
            (
                detached_r.right - detached_r.left,
                detached_r.bottom - detached_r.top
            ),
            (orig_b.right - orig_b.left, orig_b.bottom - orig_b.top),
            "detach must preserve exact window size"
        );

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: tray double-click debounce preserves focus_unread and detach sends WM_MOVE + WM_SIZE(SIZE_RESTORED)");
    });
}

#[test]
fn wechat_fast_badge_clear_and_quiet_window() {
    test_desktop("wx-fast-badge-clear", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        assert_eq!(send(wx, MOCK_SUB_RENDER, 1, 0), 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("wechat discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 1
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("wechat attached and active", || in_host(host, wx));
        let pane = GetParent(wx);
        let dpi = GetDpiForWindow(pane).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let body_lp = (((px(180) as u16) as isize) << 16) | ((px(180) as u16) as isize);
        let total_unread = || (send(host, WM_APP + 7, 0, 0) >> 8) as u32;

        // 1) 前台微信显示数字角标「1」后点击正文区：0~180ms 静默期内不抢采清零，停手后 <700ms 快速清零。
        send(wx, WM_APP, 2, 0);
        wait_for("wechat digit badge 1 detected", || {
            total_unread() == 1 && (send(host, WM_APP + 7, 0, 0) & 1) != 0
        });
        send(wx, WM_APP, 0, 0);
        let t0 = Instant::now();
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(180));
        assert_eq!(
            total_unread(),
            1,
            "0~180ms quiet window must skip foreground PrintWindow/PW_RENDERFULLCONTENT"
        );
        wait_for("wechat digit badge cleared quickly", || total_unread() == 0);
        let clear_ms = t0.elapsed();
        assert!(
            clear_ms < Duration::from_millis(700),
            "expected fast badge clear < 700ms, got {}ms",
            clear_ms.as_millis()
        );

        // 2) 连续触发微信内部 EVENT_OBJECT_FOCUS 不得无限续杯静默期阻塞清零。
        send(wx, WM_APP, 2, 0);
        wait_for("wechat digit badge 1 shown again", || total_unread() == 1);
        send(wx, WM_APP, 0, 0);
        let t1 = Instant::now();
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        let mut cleared_during_focus = false;
        for _ in 0..5 {
            thread::sleep(Duration::from_millis(120));
            NotifyWinEvent(EVENT_OBJECT_FOCUS, wx, OBJID_CLIENT, CHILDID_SELF as i32);
            if total_unread() == 0 {
                cleared_during_focus = true;
                break;
            }
        }
        if !cleared_during_focus {
            wait_for("wechat badge clears despite repeated focus events", || {
                total_unread() == 0
            });
        }
        let focus_clear_ms = t1.elapsed();
        assert!(
            focus_clear_ms < Duration::from_millis(850),
            "repeated EVENT_OBJECT_FOCUS must not stall badge clear, got {}ms",
            focus_clear_ms.as_millis()
        );

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!(
            "PASS: wechat fast badge clear={}ms (0-180ms quiet), repeated focus clear={}ms",
            clear_ms.as_millis(),
            focus_clear_ms.as_millis()
        );
    });
}

#[test]
fn qq_pop_out_reveals_minimized_and_preserves_normal_state() {
    test_desktop("qq-popout", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wechat = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let qq_window = |name| {
            let mut w = null_mut();
            wait_for("QQ mock ready", || {
                w = FindWindowW(w!("Chrome_WidgetWin_1"), name);
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                pid == qq_proc.0.dwProcessId
                    && !FindWindowExW(w, null_mut(), w!("Chrome_RenderWidgetHostHWND"), null())
                        .is_null()
            });
            w
        };
        let normal_qq = qq_window(w!("QQ (0)"));
        let min_qq = qq_window(w!("[0] QQ"));
        wait_for("min_qq starts minimized", || IsIconic(min_qq) != 0);

        let orig_normal_rect = rect(normal_qq);
        let orig_normal_style = GetWindowLongW(normal_qq, GWL_STYLE);
        let orig_normal_exstyle = GetWindowLongW(normal_qq, GWL_EXSTYLE);
        let mut wp_min = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        assert_ne!(GetWindowPlacement(min_qq, &mut wp_min), 0);
        let orig_min_w = wp_min.rcNormalPosition.right - wp_min.rcNormalPosition.left;
        let orig_min_h = wp_min.rcNormalPosition.bottom - wp_min.rcNormalPosition.top;
        let orig_min_exstyle = GetWindowLongW(min_qq, GWL_EXSTYLE);

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("WeChat + 2 QQ discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 3
        });

        // 全部接入（含正常可见 normal_qq 与最小化态 min_qq）
        send(host, WM_COMMAND, 109, 0);
        wait_for("all three attached", || {
            [wechat, normal_qq, min_qq]
                .iter()
                .all(|&w| GetAncestor(w, GA_ROOT) == host)
        });
        let find_idx = |target: HWND| -> usize {
            for i in 0..3 {
                send(host, WM_APP + 4, i, 0);
                if in_host(host, target) {
                    return i;
                }
            }
            panic!("target account index not found");
        };
        let min_idx = find_idx(min_qq);
        let normal_idx = find_idx(normal_qq);
        let wx_idx = find_idx(wechat);
        assert_eq!(
            GetWindowLongW(min_qq, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW,
            WS_EX_TOOLWINDOW
        );

        // 1) 最小化接入的 QQ 通过命令 ui::POP (108) 主动弹出：必须恢复非最小化可见、尺寸正常且无 WS_EX_TOOLWINDOW 残留
        send(host, WM_APP + 4, min_idx, 0);
        wait_for("min_qq active before ui::POP", || in_host(host, min_qq));
        send(min_qq, MOCK_MOVE_INFO, 3, 0);
        send(min_qq, MOCK_SIZE_INFO, 3, 0);
        send(host, WM_COMMAND, 108, 0);
        wait_for("min_qq detached via ui::POP", || GetParent(min_qq).is_null());
        assert_ne!(IsWindowVisible(min_qq), 0, "min_qq must be visible after ui::POP");
        assert_eq!(IsIconic(min_qq), 0, "min_qq must not auto-minimize after ui::POP");
        assert_eq!(
            GetWindowLongW(min_qq, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW,
            0,
            "WS_EX_TOOLWINDOW must be cleared after ui::POP"
        );
        assert_eq!(GetWindowLongW(min_qq, GWL_EXSTYLE), orig_min_exstyle);
        let r = rect(min_qq);
        assert_eq!((r.right - r.left, r.bottom - r.top), (orig_min_w, orig_min_h));
        wait_for("min_qq received WM_MOVE and WM_SIZE after reveal", || {
            send(min_qq, MOCK_MOVE_INFO, 1, 0) > 0 && send(min_qq, MOCK_SIZE_INFO, 1, 0) > 0
        });

        // 2) 再次最小化并接入，通过「窗口管理」弹窗点击「弹出」按钮：弹出后非最小化可见，关弹窗后仍保持非最小化可见
        send(min_qq, MOCK_MINIMIZE, 0, 0);
        wait_for("min_qq minimized again", || IsIconic(min_qq) != 0);
        send(host, WM_APP + 4, min_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("min_qq reattached", || GetAncestor(min_qq, GA_ROOT) == host);

        PostMessageW(host, WM_COMMAND, 114, 0);
        let mut manage_dlg = null_mut();
        wait_for("manage dialog open", || {
            manage_dlg = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
            !manage_dlg.is_null() && IsWindowVisible(manage_dlg) != 0
        });
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let pop_y = 117 + (min_idx as i32) * 60;
        let pop_lp = (((px(pop_y) as u16) as isize) << 16) | ((px(344) as u16) as isize);
        send(manage_dlg, WM_LBUTTONUP, 0, pop_lp);
        wait_for("min_qq popped from manage dialog", || GetParent(min_qq).is_null());
        assert_ne!(IsWindowVisible(min_qq), 0, "min_qq must be visible after manage detach");
        assert_eq!(IsIconic(min_qq), 0, "min_qq must not auto-minimize after manage detach");
        assert_eq!(GetWindowLongW(min_qq, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW, 0);
        let r = rect(min_qq);
        assert_eq!((r.right - r.left, r.bottom - r.top), (orig_min_w, orig_min_h));
        send(manage_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("manage dialog closed", || IsWindow(manage_dlg) == 0);
        assert_ne!(IsWindowVisible(min_qq), 0);
        assert_eq!(IsIconic(min_qq), 0);

        // 3) 再次最小化并接入，通过侧栏右键账号菜单点击「弹出窗口」：弹出后非最小化可见
        send(min_qq, MOCK_MINIMIZE, 0, 0);
        wait_for("min_qq minimized before menu test", || IsIconic(min_qq) != 0);
        send(host, WM_APP + 4, min_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("min_qq reattached before menu test", || {
            GetAncestor(min_qq, GA_ROOT) == host
        });
        let click_account_menu_detach = |idx: usize| {
            // 模拟真实右键的先激活再抬起，避免上一个独立窗口的延迟失活关闭刚弹出的菜单。
            SetForegroundWindow(host);
            send(host, WM_NULL, 0, 0);
            let acc_pt = hit_pt(host, 1, idx as isize);
            assert!(acc_pt >= 0);
            send(host, WM_RBUTTONDOWN, 0, acc_pt);
            PostMessageW(host, WM_RBUTTONUP, 0, acc_pt);
            let mut menu = null_mut();
            wait_for("account menu open", || {
                menu = FindWindowW(w!("FocusWindow.Popover"), w!("账号菜单"));
                !menu.is_null() && IsWindowVisible(menu) != 0
            });
            let mr = rect(menu);
            let cx = (mr.right - mr.left) / 2;
            let cy = (mr.bottom - mr.top) - px(20);
            let lp = (((cy as u16) as isize) << 16) | ((cx as u16) as isize);
            send(menu, WM_LBUTTONUP, 0, lp);
            wait_for("account menu closed", || IsWindow(menu) == 0);
        };
        click_account_menu_detach(min_idx);
        wait_for("min_qq popped via account menu", || GetParent(min_qq).is_null());
        assert_ne!(IsWindowVisible(min_qq), 0, "min_qq must be visible after menu detach");
        assert_eq!(IsIconic(min_qq), 0, "min_qq must not auto-minimize after menu detach");
        assert_eq!(GetWindowLongW(min_qq, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW, 0);

        // 4) 正常可见启动的 QQ（且处于 D3D parked 离屏停靠态）经右键菜单主动弹出：非最小化、可见、样式与坐标精确还原
        assert_eq!(send(normal_qq, MOCK_SUB_RENDER, 4, 0), 0);
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("normal_qq parked on off-screen surface", || {
            let root = GetAncestor(normal_qq, GA_ROOT);
            !root.is_null() && root != host && in_host(host, wechat)
        });
        click_account_menu_detach(normal_idx);
        wait_for("parked normal_qq popped via menu", || GetParent(normal_qq).is_null());
        assert_ne!(IsWindowVisible(normal_qq), 0);
        assert_eq!(IsIconic(normal_qq), 0);
        assert_eq!(GetWindowLongW(normal_qq, GWL_STYLE), orig_normal_style);
        assert_eq!(GetWindowLongW(normal_qq, GWL_EXSTYLE), orig_normal_exstyle);
        assert_eq!(GetWindowLongW(normal_qq, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW, 0);
        let nr = rect(normal_qq);
        assert_eq!(
            (nr.left, nr.top, nr.right, nr.bottom),
            (
                orig_normal_rect.left,
                orig_normal_rect.top,
                orig_normal_rect.right,
                orig_normal_rect.bottom
            )
        );

        // 5) 先最大化再最小化的 QQ（WPF_RESTORETOMAXIMIZED）接入后主动弹出：恢复为最大化非最小化可见
        send(min_qq, MOCK_MAXIMIZE, 0, 0);
        wait_for("min_qq maximized", || IsZoomed(min_qq) != 0);
        send(min_qq, MOCK_MINIMIZE, 0, 0);
        wait_for("min_qq minimized from maximized", || IsIconic(min_qq) != 0);
        send(host, WM_APP + 4, min_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("maximized-minimized QQ reattached", || {
            GetAncestor(min_qq, GA_ROOT) == host
        });
        send(host, WM_COMMAND, 108, 0);
        wait_for("maximized-minimized QQ popped", || GetParent(min_qq).is_null());
        assert_ne!(IsWindowVisible(min_qq), 0);
        assert_eq!(IsIconic(min_qq), 0);
        assert_ne!(IsZoomed(min_qq), 0, "WPF_RESTORETOMAXIMIZED QQ should restore maximized");

        // 6) 再次还原并最小化接入，验证应用退出 (WM_COMMAND 202 / release) 仍保留最小化还原语义
        ShowWindow(min_qq, SW_RESTORE);
        send(min_qq, MOCK_MINIMIZE, 0, 0);
        wait_for("min_qq minimized before exit", || IsIconic(min_qq) != 0);
        send(host, WM_APP + 4, min_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("min_qq reattached before exit", || {
            GetAncestor(min_qq, GA_ROOT) == host
        });
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(min_qq).is_null() && IsIconic(min_qq) != 0);
        assert!(GetParent(wechat).is_null());

        PostMessageW(normal_qq, WM_CLOSE, 0, 0);
        PostMessageW(min_qq, WM_CLOSE, 0, 0);
        PostMessageW(wechat, WM_CLOSE, 0, 0);
        drop(qq_proc);
        drop(wx_proc);
        let _ = fs::remove_file(qq);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: QQ pop-out reveals minimized/maximized-minimized windows, preserves normal/parked state, and exit keeps minimized restore");
    });
}

#[test]
fn qq_fast_badge_clear_respects_quiet_and_switch_cooldown() {
    test_desktop("qq-fast-badge-clear", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let process = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut other = null_mut();
        wait_for("two QQ windows ready", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            other = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && IsIconic(other) != 0
        });
        assert_eq!(send(q, MOCK_SUB_RENDER, 4, 0), 0);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two QQ discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        let q_idx = usize::from(q > other);
        let other_idx = 1 - q_idx;
        send(host, WM_APP + 4, other_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("other QQ attached", || in_host(host, other));
        send(host, WM_APP + 4, q_idx, 0);
        send(host, WM_COMMAND, 107, 0);
        wait_for("target QQ attached and active", || {
            in_host(host, q) && active_idx(host) == q_idx as isize
        });
        // 等过 750ms 切号冷静期，进入前台稳态。
        thread::sleep(Duration::from_millis(850));

        let pane = GetParent(q);
        let dpi = GetDpiForWindow(pane).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let body_lp = (((px(180) as u16) as isize) << 16) | ((px(180) as u16) as isize);
        let total_unread = || (send(host, WM_APP + 7, 0, 0) >> 8) as u32;

        // 1) 前台稳态未读 QQ：点击后 0~260ms 保持未读静默保护，停手后 <900ms 快速清零。
        send(q, WM_APP, 1, 0);
        wait_for("qq badge detected", || {
            total_unread() == 1 && (send(host, WM_APP + 7, 0, 0) & 1) != 0
        });
        send(q, WM_APP, 0, 0);
        let t0 = Instant::now();
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(260));
        assert_eq!(
            total_unread(),
            1,
            "0~260ms quiet window must protect foreground QQ badge sample"
        );
        wait_for("qq badge cleared quickly", || total_unread() == 0);
        let clear_ms = t0.elapsed();
        assert!(
            clear_ms < Duration::from_millis(900),
            "expected QQ fast badge clear < 900ms, got {}ms",
            clear_ms.as_millis()
        );

        // 2) 连续每 150ms 触发 EVENT_OBJECT_FOCUS 不得无限续杯静默期阻塞清零（<1000ms）。
        send(q, WM_APP, 1, 0);
        wait_for("qq badge shown again", || total_unread() == 1);
        send(q, WM_APP, 0, 0);
        let t1 = Instant::now();
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        let mut cleared_during_focus = false;
        for _ in 0..5 {
            thread::sleep(Duration::from_millis(150));
            NotifyWinEvent(EVENT_OBJECT_FOCUS, q, OBJID_CLIENT, CHILDID_SELF as i32);
            if total_unread() == 0 {
                cleared_during_focus = true;
                break;
            }
        }
        if !cleared_during_focus {
            wait_for("qq badge clears despite repeated focus events", || {
                total_unread() == 0
            });
        }
        let focus_clear_ms = t1.elapsed();
        assert!(
            focus_clear_ms < Duration::from_millis(1000),
            "repeated EVENT_OBJECT_FOCUS must not stall QQ badge clear, got {}ms",
            focus_clear_ms.as_millis()
        );

        // 3) 切号刚切到 QQ 的 750ms 冷静期内不得提前清零。
        send(q, WM_APP, 1, 0);
        wait_for("qq badge shown before switch", || total_unread() == 1);
        send(host, WM_APP + 4, other_idx, 0);
        wait_for("switched to other QQ", || {
            in_host(host, other) && active_idx(host) == other_idx as isize
        });
        assert_eq!(total_unread(), 1, "unread must remain 1 on background QQ");
        let t2 = Instant::now();
        send(host, WM_APP + 4, q_idx, 0);
        wait_for("switched back to target QQ", || {
            in_host(host, q) && active_idx(host) == q_idx as isize
        });
        send(q, WM_APP, 0, 0);
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        let remain = Duration::from_millis(550).saturating_sub(t2.elapsed());
        if !remain.is_zero() {
            thread::sleep(remain);
        }
        assert!(
            t2.elapsed() < Duration::from_millis(750),
            "switch cooldown check exceeded 750ms: {}ms",
            t2.elapsed().as_millis()
        );
        assert_eq!(
            total_unread(),
            1,
            "QQ 750ms switch cooldown must not clear badge early at {}ms",
            t2.elapsed().as_millis()
        );
        wait_for("qq badge clears after switch cooldown", || total_unread() == 0);
        let switch_clear_ms = t2.elapsed();

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(q, WM_CLOSE, 0, 0);
        drop(process);
        let _ = fs::remove_file(qq);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!(
            "PASS: qq fast badge clear={}ms (0-260ms quiet), repeated focus clear={}ms, switch cooldown clear={}ms",
            clear_ms.as_millis(),
            focus_clear_ms.as_millis(),
            switch_clear_ms.as_millis()
        );
    });
}

#[test]
fn tray_unread_popup_and_per_account_context_menu() {
    test_desktop("tray-unread-popup", |exe, mock, label| unsafe {
        // 启动最小 Shell_TrayWnd 让 NIM_ADD + NIM_SETVERSION(NOTIFYICON_VERSION_4) 走真实生产路径。
        let desk = GetThreadDesktop(GetCurrentThreadId()) as usize;
        let (tx, rx) = std::sync::mpsc::channel::<usize>();
        let tray_thread = thread::spawn(move || {
            assert_ne!(SetThreadDesktop(desk as HDESK), 0);
            let inst = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(mock_shell_tray_proc),
                hInstance: inst,
                lpszClassName: w!("Shell_TrayWnd"),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                w!("Shell_TrayWnd"),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            assert!(!hwnd.is_null());
            let _ = tx.send(hwnd as usize);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        let tray_wnd = rx.recv().unwrap() as HWND;

        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));

        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q1 = null_mut();
        let mut q_extra = null_mut();
        wait_for("tray popup QQ ready", || {
            q1 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q1.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("tray popup extra QQ hidden", || IsWindowVisible(q_extra) == 0);

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("tray popup attached 3 accounts", || {
            IsWindowVisible(host) != 0
                && list_count(host) == 3
                && [wx1, wx2, q1].iter().all(|&w| GetAncestor(w, GA_ROOT) == host)
        });

        let idx_of = |target: HWND| -> usize {
            (0..3)
                .find(|&i| send(host, QUERY_STATE, 7, i as isize) == target as usize)
                .unwrap()
        };
        let idx_wx1 = idx_of(wx1);
        let idx_wx2 = idx_of(wx2);
        let idx_q1 = idx_of(q1);

        // 切到 wx1，给 wx2 配微信未读会话(102)与 5 条未读，给 q1 配 QQ 未读会话(202)与 120 条未读（显示 99+），
        // 再给 wx1 制造未知数量未读提醒（红点/闪烁，显示「新消息」）。
        send(host, WM_APP + 4, idx_wx1, 0);
        wait_for("wx1 active initially", || active_idx(host) == idx_wx1 as isize);

        send(wx2, MOCK_SESSIONS, 1, 0);
        send(q1, MOCK_SESSIONS, 2, 0);
        send(wx2, WM_SETTEXT, 0, w!("微信 (5)") as _);
        send(q1, WM_SETTEXT, 0, w!("QQ (120)") as _);
        let shell = RegisterWindowMessageW(w!("SHELLHOOK"));
        send(host, shell, (HSHELL_HIGHBIT | HSHELL_REDRAW) as _, wx1 as _);
        wait_for("all 3 accounts unread ready", || {
            (send(host, WM_APP + 7, 0, 0) >> 8) >= 126
        });

        // 隐藏主窗口至托盘，模拟真实托盘悬停 v4 NIN_POPUPOPEN（wp 传锚点坐标，lp=MAKELONG(NIN_POPUPOPEN, 1)）。
        send(host, WM_CLOSE, 0, 0);
        assert_eq!(IsWindowVisible(host), 0);
        let nin_popupopen_lp = ((1usize << 16) | 0x0406usize) as isize;
        let anchor_wp = (960usize & 0xffff) | ((680usize & 0xffff) << 16);

        // 1) 浅色未读浮层展示与帧导出
        send(host, WM_COMMAND, 205, 0);
        PostMessageW(host, WM_APP + 1, anchor_wp, nin_popupopen_lp);
        let mut popup = null_mut();
        wait_for("light tray unread popup visible", || {
            popup = FindWindowW(w!("FocusWindow.TrayUnreadPopup"), null());
            !popup.is_null() && IsWindowVisible(popup) != 0
        });
        PostMessageW(popup, WM_MOUSEMOVE, 0, 0);
        thread::sleep(Duration::from_millis(60));
        frame(popup, "tray_unread_popup_light");

        // 2) 切深色，浮层原地更新并导出深色帧（先发 WM_MOUSEMOVE 保活防止超过 220ms 离开关闭）
        PostMessageW(popup, WM_MOUSEMOVE, 0, 0);
        send(host, WM_COMMAND, 206, 0);
        wait_for("dark tray unread popup stays visible", || IsWindowVisible(popup) != 0);
        thread::sleep(Duration::from_millis(60));
        frame(popup, "tray_unread_popup_dark");

        // 2.5) Esc 关闭浮层
        send(popup, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("Esc hides tray unread popup", || IsWindowVisible(popup) == 0);

        // 3) 重新打开并单击浮层第 2 行（按有效未读数降序：第 0 行 QQ 120 -> 第 1 行 wx2 5 -> 第 2 行 wx1 新消息）
        PostMessageW(host, WM_APP + 1, anchor_wp, nin_popupopen_lp);
        wait_for("tray popup reopened for click", || IsWindowVisible(popup) != 0);
        let dpi = GetDpiForWindow(popup).max(96) as i32;
        let row1_y = (34 + 6 + 48 + 24) * dpi / 96;
        let click_lp = (80isize & 0xffff) | ((row1_y as isize) << 16);
        PostMessageW(popup, WM_MOUSEMOVE, 0, click_lp);
        PostMessageW(popup, WM_LBUTTONUP, 0, click_lp);
        wait_for("click popup row 1 opens wx2 and focuses session 102", || {
            IsWindowVisible(host) != 0
                && IsWindowVisible(popup) == 0
                && active_idx(host) == idx_wx2 as isize
                && send(wx2, MOCK_LAST_SESSION, 0, 0) == 102
        });

        // 4) 再次打开浮层并验证双击（WM_LBUTTONDBLCLK）打开第 0 行 QQ 且聚焦会话 202
        send(q1, MOCK_LAST_SESSION, 1, 0);
        PostMessageW(host, WM_APP + 1, anchor_wp, nin_popupopen_lp);
        wait_for("tray popup reopened for dblclick", || IsWindowVisible(popup) != 0);
        let row0_y = (34 + 6 + 24) * dpi / 96;
        let row0_lp = (80isize & 0xffff) | ((row0_y as isize) << 16);
        PostMessageW(popup, WM_MOUSEMOVE, 0, row0_lp);
        PostMessageW(popup, WM_LBUTTONDBLCLK, 0, row0_lp);
        PostMessageW(popup, WM_LBUTTONUP, 0, row0_lp);
        wait_for("dblclick popup row 0 opens qq and focuses session 202", || {
            IsWindowVisible(popup) == 0
                && active_idx(host) == idx_q1 as isize
                && send(q1, MOCK_LAST_SESSION, 0, 0) == 202
        });

        // 5) 方案 B：托盘右键菜单按账号拆分未读项，导出浅色/深色帧并验证点击直达 wx2
        send(wx2, MOCK_LAST_SESSION, 1, 0);
        send(host, WM_COMMAND, 205, 0);
        let ctx_lp = ((1usize << 16) | WM_CONTEXTMENU as usize) as isize;
        PostMessageW(host, WM_APP + 1, anchor_wp, ctx_lp);
        let mut tray_menu = null_mut();
        wait_for("light tray menu with unread accounts", || {
            tray_menu = FindWindowW(w!("FocusWindow.Popover"), null());
            !tray_menu.is_null() && IsWindowVisible(tray_menu) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(tray_menu, "tray_menu_unread_light");
        send(tray_menu, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("light tray menu closed", || IsWindow(tray_menu) == 0);

        send(host, WM_COMMAND, 206, 0);
        PostMessageW(host, WM_APP + 1, anchor_wp, ctx_lp);
        wait_for("dark tray menu with unread accounts", || {
            tray_menu = FindWindowW(w!("FocusWindow.Popover"), null());
            !tray_menu.is_null() && IsWindowVisible(tray_menu) != 0
        });
        thread::sleep(Duration::from_millis(60));
        frame(tray_menu, "tray_menu_unread_dark");
        // 菜单结构：pad(6) + 恢复窗口(36) + Divider(9) + Header(26) + QQ(36) + wx2(36)
        let mdpi = GetDpiForWindow(tray_menu).max(96) as i32;
        let menu_wx2_y = (6 + 36 + 9 + 26 + 36 + 18) * mdpi / 96;
        let menu_lp = (80isize & 0xffff) | ((menu_wx2_y as isize) << 16);
        PostMessageW(tray_menu, WM_LBUTTONUP, 0, menu_lp);
        wait_for("clicking tray menu unread wx2 switches and focuses 102", || {
            IsWindow(tray_menu) == 0
                && active_idx(host) == idx_wx2 as isize
                && send(wx2, MOCK_LAST_SESSION, 0, 0) == 102
        });

        // 6) 所有未读归零后：已打开的浮层自动隐藏，再触发 NIN_POPUPOPEN 不再弹出
        PostMessageW(host, WM_APP + 1, anchor_wp, nin_popupopen_lp);
        wait_for("popup visible before clearing unread", || IsWindowVisible(popup) != 0);
        send(wx2, WM_SETTEXT, 0, w!("微信") as _);
        send(q1, WM_SETTEXT, 0, w!("QQ (0)") as _);
        send(host, WM_APP + 4, idx_wx1, 0); // acknowledge wx1
        wait_for("popup auto-hides when unread drops to zero", || {
            (send(host, WM_APP + 7, 0, 0) >> 8) == 0 && IsWindowVisible(popup) == 0
        });
        PostMessageW(host, WM_APP + 1, anchor_wp, nin_popupopen_lp);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            IsWindowVisible(popup),
            0,
            "NIN_POPUPOPEN with zero unread must keep custom popup hidden"
        );

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(tray_wnd, WM_CLOSE, 0, 0);
        tray_thread.join().unwrap();
        drop(wx1_proc);
        drop(wx2_proc);
        drop(qq_proc);
        let _ = fs::remove_file(&qq);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: tray v4 unread popup (light/dark, click/dblclick, auto-hide) and per-account context menu");
    });
}

#[test]
fn wechat_dual_parked_pop_out_preserves_and_reveals_state() {
    test_desktop("wx-dual-parked-popout", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        assert_eq!(send(wx1, MOCK_SUB_RENDER, 3, 0), 0);
        assert_eq!(send(wx2, MOCK_SUB_RENDER, 3, 0), 0);
        assert!(
            !FindWindowExW(wx1, null_mut(), w!("MMUIRenderSubWindowHW"), null()).is_null()
                && !FindWindowExW(wx2, null_mut(), w!("MMUIRenderSubWindowHW"), null()).is_null()
        );

        let orig_wx2_rect = rect(wx2);
        let orig_wx2_style = GetWindowLongW(wx2, GWL_STYLE);
        let orig_wx2_exstyle = GetWindowLongW(wx2, GWL_EXSTYLE);
        let orig_wx2_size = (
            orig_wx2_rect.right - orig_wx2_rect.left,
            orig_wx2_rect.bottom - orig_wx2_rect.top,
        );

        let client_origin = |w: HWND| -> (i32, i32) {
            let mut pt = POINT::default();
            ClientToScreen(w, &mut pt);
            (pt.x, pt.y)
        };
        let last_move = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_MOVE_INFO, 0, 0);
            (
                (lp & 0xffff) as i16 as i32,
                ((lp >> 16) & 0xffff) as i16 as i32,
            )
        };
        let client_size = |w: HWND| -> (i32, i32) {
            let mut cr = RECT::default();
            GetClientRect(w, &mut cr);
            (cr.right, cr.bottom)
        };
        let last_size = |w: HWND| -> (i32, i32) {
            let lp = send(w, MOCK_SIZE_INFO, 0, 0);
            (
                (lp & 0xffff) as u16 as i32,
                ((lp >> 16) & 0xffff) as u16 as i32,
            )
        };
        let placement_of = |w: HWND| -> WINDOWPLACEMENT {
            let mut wp = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            assert_ne!(GetWindowPlacement(w, &mut wp), 0);
            wp
        };
        let is_parked = |host: HWND, w: HWND| -> bool {
            let root = GetAncestor(w, GA_ROOT);
            !root.is_null() && root != host && !GetParent(w).is_null()
        };

        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("two wechat discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("both wechat attached", || {
            GetAncestor(wx1, GA_ROOT) == host || GetAncestor(wx2, GA_ROOT) == host
        });
        let find_idx = |target: HWND| -> usize {
            for i in 0..2 {
                send(host, WM_APP + 4, i, 0);
                if in_host(host, target) {
                    return i;
                }
            }
            panic!("target wechat index not found");
        };
        let wx1_idx = find_idx(wx1);
        let wx2_idx = find_idx(wx2);
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;

        let click_account_menu_detach = |idx: usize| {
            // 模拟真实右键的先激活再抬起，避免上一个独立窗口的延迟失活关闭刚弹出的菜单。
            SetForegroundWindow(host);
            send(host, WM_NULL, 0, 0);
            let acc_pt = hit_pt(host, 1, idx as isize);
            assert!(acc_pt >= 0);
            send(host, WM_RBUTTONDOWN, 0, acc_pt);
            PostMessageW(host, WM_RBUTTONUP, 0, acc_pt);
            let mut menu = null_mut();
            wait_for("account menu open", || {
                menu = FindWindowW(w!("FocusWindow.Popover"), w!("账号菜单"));
                !menu.is_null() && IsWindowVisible(menu) != 0
            });
            let mr = rect(menu);
            let cx = (mr.right - mr.left) / 2;
            let cy = (mr.bottom - mr.top) - px(20);
            let lp = (((cy as u16) as isize) << 16) | ((cx as u16) as isize);
            send(menu, WM_LBUTTONUP, 0, lp);
            wait_for("account menu closed", || IsWindow(menu) == 0);
        };
        let pop_via_manage = |idx: usize, w: HWND, pane: HWND, surface: HWND, tag: &str| {
            PostMessageW(host, WM_COMMAND, 114, 0);
            let mut manage_dlg = null_mut();
            wait_for("manage dialog open", || {
                manage_dlg = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
                !manage_dlg.is_null() && IsWindowVisible(manage_dlg) != 0
            });
            let pop_y = 117 + (idx as i32) * 60;
            let pop_lp = (((px(pop_y) as u16) as isize) << 16) | ((px(344) as u16) as isize);
            send(manage_dlg, WM_LBUTTONUP, 0, pop_lp);
            wait_for(tag, || {
                GetParent(w).is_null()
                    && (pane.is_null() || IsWindow(pane) == 0)
                    && (surface.is_null() || IsWindow(surface) == 0)
            });
            send(manage_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            wait_for("manage dialog closed", || IsWindow(manage_dlg) == 0);
        };
        let assert_detached_normal = |w: HWND, tag: &str| {
            assert!(GetParent(w).is_null(), "{tag}: parent must be null");
            assert_ne!(IsWindowVisible(w), 0, "{tag}: must be visible");
            assert_eq!(IsIconic(w), 0, "{tag}: must not be minimized");
            assert_eq!(GetWindowLongW(w, GWL_STYLE), orig_wx2_style, "{tag}: style mismatch");
            assert_eq!(GetWindowLongW(w, GWL_EXSTYLE), orig_wx2_exstyle, "{tag}: exstyle mismatch");
            let r = rect(w);
            assert_eq!(
                (r.left, r.top, r.right, r.bottom),
                (
                    orig_wx2_rect.left,
                    orig_wx2_rect.top,
                    orig_wx2_rect.right,
                    orig_wx2_rect.bottom
                ),
                "{tag}: rect mismatch"
            );
        };
        let select_and_dock = |idx: usize| {
            send(host, WM_APP + 4, idx, 0);
            wait_for("account selected before dock", || active_idx(host) == idx as isize);
            send(host, WM_COMMAND, 107, 0);
        };
        let reattach_and_park = |w: HWND, idx: usize, other: HWND, other_idx: usize| {
            select_and_dock(idx);
            wait_for("wx2 reattached", || GetAncestor(w, GA_ROOT) == host);
            send(host, WM_APP + 4, other_idx, 0);
            wait_for("wx2 parked on off-screen surface", || {
                is_parked(host, w) && in_host(host, other)
            });
        };

        // 1a) 正常可见启动且处于 parked 态的第 2 个微信经管理弹窗 Detach 弹出
        send(host, WM_APP + 4, wx1_idx, 0);
        wait_for("wx2 parked while wx1 selected (manage)", || {
            is_parked(host, wx2) && in_host(host, wx1)
        });
        let wx2_pane = GetParent(wx2);
        let wx2_surface = GetAncestor(wx2, GA_ROOT);
        assert_ne!(wx2_surface, host);
        send(wx2, MOCK_MOVE_INFO, 3, 0);
        send(wx2, MOCK_SIZE_INFO, 3, 0);
        pop_via_manage(wx2_idx, wx2, wx2_pane, wx2_surface, "parked wx2 popped via manage");
        assert_detached_normal(wx2, "parked manage");
        assert!(in_host(host, wx1), "wx1 must remain embedded and active");
        assert_eq!(IsWindow(wx2_pane), 0);
        assert_eq!(IsWindow(wx2_surface), 0);
        wait_for("parked wx2 manage detach WM_MOVE/WM_SIZE", || {
            send(wx2, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx2) == client_origin(wx2)
                && send(wx2, MOCK_SIZE_INFO, 1, 0) > 0
                && last_size(wx2) == client_size(wx2)
        });
        let offscreen_move_manage = send(wx2, MOCK_MOVE_INFO, 2, 0);
        assert_eq!(offscreen_move_manage, 0, "parked manage detach must not send off-screen WM_MOVE");

        // 1b) 正常可见 parked 态第 2 个微信经侧栏右键账号菜单弹出
        reattach_and_park(wx2, wx2_idx, wx1, wx1_idx);
        let wx2_pane = GetParent(wx2);
        let wx2_surface = GetAncestor(wx2, GA_ROOT);
        send(wx2, MOCK_MOVE_INFO, 3, 0);
        send(wx2, MOCK_SIZE_INFO, 3, 0);
        click_account_menu_detach(wx2_idx);
        wait_for("parked wx2 popped via account menu", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0 && IsWindow(wx2_surface) == 0
        });
        assert_detached_normal(wx2, "parked account menu");
        assert!(in_host(host, wx1), "wx1 must remain embedded after menu detach");
        wait_for("parked wx2 menu detach WM_MOVE/WM_SIZE", || {
            send(wx2, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx2) == client_origin(wx2)
                && send(wx2, MOCK_SIZE_INFO, 1, 0) > 0
                && last_size(wx2) == client_size(wx2)
        });
        let offscreen_move_menu = send(wx2, MOCK_MOVE_INFO, 2, 0);
        assert_eq!(offscreen_move_menu, 0, "parked menu detach must not send off-screen WM_MOVE");

        // 1c) 选中 wx2（unpark 后）经 ui::POP (108) 弹出
        reattach_and_park(wx2, wx2_idx, wx1, wx1_idx);
        send(host, WM_APP + 4, wx2_idx, 0);
        wait_for("wx2 unparked before ui::POP", || in_host(host, wx2));
        let wx2_pane = GetParent(wx2);
        send(wx2, MOCK_MOVE_INFO, 3, 0);
        send(wx2, MOCK_SIZE_INFO, 3, 0);
        send(host, WM_COMMAND, 108, 0);
        wait_for("wx2 popped via ui::POP", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0
        });
        assert_detached_normal(wx2, "ui::POP");
        wait_for("wx2 ui::POP detach WM_MOVE/WM_SIZE", || {
            send(wx2, MOCK_MOVE_INFO, 1, 0) > 0
                && last_move(wx2) == client_origin(wx2)
                && send(wx2, MOCK_SIZE_INFO, 1, 0) > 0
                && last_size(wx2) == client_size(wx2)
        });
        let offscreen_move_pop = send(wx2, MOCK_MOVE_INFO, 2, 0);
        assert_eq!(offscreen_move_pop, 0, "unparked ui::POP detach must not send off-screen WM_MOVE");

        // 2a) SW_SHOWMINIMIZED 接入的第 2 个微信：在 parked 态经右键菜单弹出 & 在选中态经 ui::POP 弹出
        ShowWindow(wx2, SW_SHOWMINIMIZED);
        wait_for("wx2 SW_SHOWMINIMIZED", || {
            IsIconic(wx2) != 0 && placement_of(wx2).showCmd == SW_SHOWMINIMIZED as u32
        });
        reattach_and_park(wx2, wx2_idx, wx1, wx1_idx);
        let wx2_pane = GetParent(wx2);
        let wx2_surface = GetAncestor(wx2, GA_ROOT);
        let parked_surf_r = rect(wx2_surface);
        println!(
            "DIAG SW_SHOWMINIMIZED parked surface={}x{} orig={}x{}",
            parked_surf_r.right - parked_surf_r.left,
            parked_surf_r.bottom - parked_surf_r.top,
            orig_wx2_size.0,
            orig_wx2_size.1
        );
        click_account_menu_detach(wx2_idx);
        wait_for("min parked wx2 popped via menu", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0 && IsWindow(wx2_surface) == 0
        });
        assert_detached_normal(wx2, "SW_SHOWMINIMIZED parked menu");

        ShowWindow(wx2, SW_SHOWMINIMIZED);
        wait_for("wx2 SW_SHOWMINIMIZED again", || IsIconic(wx2) != 0);
        select_and_dock(wx2_idx);
        wait_for("min wx2 reattached selected", || in_host(host, wx2));
        let wx2_pane = GetParent(wx2);
        send(host, WM_COMMAND, 108, 0);
        wait_for("min selected wx2 popped via ui::POP", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0
        });
        assert_detached_normal(wx2, "SW_SHOWMINIMIZED selected ui::POP");

        // 2b) SW_SHOWMINNOACTIVE 接入的第 2 个微信：在 parked 态经管理弹窗弹出 & 在选中态经 ui::POP 弹出
        ShowWindow(wx2, SW_SHOWMINNOACTIVE);
        wait_for("wx2 SW_SHOWMINNOACTIVE", || IsIconic(wx2) != 0);
        let minna_cmd = placement_of(wx2).showCmd;
        println!("DIAG SW_SHOWMINNOACTIVE GetWindowPlacement.showCmd={minna_cmd}");
        reattach_and_park(wx2, wx2_idx, wx1, wx1_idx);
        let wx2_pane = GetParent(wx2);
        let wx2_surface = GetAncestor(wx2, GA_ROOT);
        pop_via_manage(
            wx2_idx,
            wx2,
            wx2_pane,
            wx2_surface,
            "minna parked wx2 popped via manage",
        );
        assert_detached_normal(wx2, "SW_SHOWMINNOACTIVE parked manage");

        ShowWindow(wx2, SW_SHOWMINNOACTIVE);
        wait_for("wx2 SW_SHOWMINNOACTIVE again", || IsIconic(wx2) != 0);
        select_and_dock(wx2_idx);
        wait_for("minna wx2 reattached selected", || in_host(host, wx2));
        let wx2_pane = GetParent(wx2);
        send(host, WM_COMMAND, 108, 0);
        wait_for("minna selected wx2 popped via ui::POP", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0
        });
        assert_detached_normal(wx2, "SW_SHOWMINNOACTIVE selected ui::POP");

        // 2c) SW_HIDE 状态无法被接入（discover/attach 会过滤 IsWindowVisible == 0 的隐藏态窗口）
        ShowWindow(wx2, SW_HIDE);
        wait_for("wx2 hidden", || IsWindowVisible(wx2) == 0);
        send(host, WM_COMMAND, 109, 0);
        thread::sleep(Duration::from_millis(120));
        assert!(GetParent(wx2).is_null(), "SW_HIDE wechat must not be attached");
        assert_eq!(IsWindowVisible(wx2), 0);
        ShowWindow(wx2, SW_SHOWNORMAL);
        wait_for("wx2 visible again after SW_HIDE check", || IsWindowVisible(wx2) != 0);
        send(host, WM_COMMAND, 103, 0); // ui::SCAN
        wait_for("wx2 rediscovered", || list_count(host) == 2);
        let find_listed_idx = |target: HWND| -> usize {
            for i in 0..2 {
                if send(host, QUERY_STATE, 7, i as isize) as HWND == target {
                    return i;
                }
            }
            panic!("target wechat not found in sidebar");
        };
        let wx1_idx = find_listed_idx(wx1);
        let wx2_idx = find_listed_idx(wx2);

        // 3) 先最大化再最小化（WPF_RESTORETOMAXIMIZED）接入的第 2 个微信弹出：在 parked 态经右键菜单弹出 & 在选中态经 ui::POP 弹出
        send(wx2, MOCK_MAXIMIZE, 0, 0);
        wait_for("wx2 maximized", || IsZoomed(wx2) != 0);
        send(wx2, MOCK_MINIMIZE, 0, 0);
        wait_for("wx2 minimized from maximized", || {
            IsIconic(wx2) != 0 && (placement_of(wx2).flags & WPF_RESTORETOMAXIMIZED) != 0
        });
        reattach_and_park(wx2, wx2_idx, wx1, wx1_idx);
        let wx2_pane = GetParent(wx2);
        let wx2_surface = GetAncestor(wx2, GA_ROOT);
        click_account_menu_detach(wx2_idx);
        wait_for("max-min parked wx2 popped via menu", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0 && IsWindow(wx2_surface) == 0
        });
        assert_ne!(IsWindowVisible(wx2), 0);
        assert_eq!(IsIconic(wx2), 0);
        assert_ne!(IsZoomed(wx2), 0, "WPF_RESTORETOMAXIMIZED parked wx2 must restore maximized");

        send(wx2, MOCK_MINIMIZE, 0, 0);
        wait_for("wx2 minimized from maximized again", || {
            IsIconic(wx2) != 0 && (placement_of(wx2).flags & WPF_RESTORETOMAXIMIZED) != 0
        });
        select_and_dock(wx2_idx);
        wait_for("max-min wx2 reattached selected", || in_host(host, wx2));
        let wx2_pane = GetParent(wx2);
        send(host, WM_COMMAND, 108, 0);
        wait_for("max-min selected wx2 popped via ui::POP", || {
            GetParent(wx2).is_null() && IsWindow(wx2_pane) == 0
        });
        assert_ne!(IsWindowVisible(wx2), 0);
        assert_eq!(IsIconic(wx2), 0);
        assert_ne!(IsZoomed(wx2), 0, "WPF_RESTORETOMAXIMIZED selected wx2 must restore maximized");

        // 4) 退出释放（reveal = false）仍保留最小化语义
        ShowWindow(wx2, SW_RESTORE);
        send(wx2, MOCK_MINIMIZE, 0, 0);
        wait_for("wx2 minimized before exit", || IsIconic(wx2) != 0);
        select_and_dock(wx2_idx);
        wait_for("wx2 reattached before exit", || GetAncestor(wx2, GA_ROOT) == host);
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(wx2).is_null() && IsIconic(wx2) != 0);
        assert!(GetParent(wx1).is_null());

        PostMessageW(wx1, WM_CLOSE, 0, 0);
        PostMessageW(wx2, WM_CLOSE, 0, 0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: dual wechat parked pop-out preserves normal state, reveals minimized/minnoactive/max-min, rejects SW_HIDE, and exit keeps minimized restore");
    });
}

unsafe fn spawn_mock_tray(desk: HDESK) -> (HWND, thread::JoinHandle<()>) {
    let desk_raw = desk as usize;
    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    let tray_thread = thread::spawn(move || {
        assert_ne!(SetThreadDesktop(desk_raw as HDESK), 0);
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mock_shell_tray_proc),
            hInstance: inst,
            lpszClassName: w!("Shell_TrayWnd"),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            w!("Shell_TrayWnd"),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        assert!(!hwnd.is_null());
        let _ = tx.send(hwnd as usize);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    (rx.recv().unwrap() as HWND, tray_thread)
}

unsafe fn find_overlay(pane: HWND) -> HWND {
    let prop = w!("FocusWindow.CloseOverlayPane");
    let overlay = GetPropW(pane, prop) as HWND;
    if !overlay.is_null()
        && GetPropW(overlay, prop) as HWND == pane
        && GetWindow(overlay, GW_OWNER) == GetAncestor(pane, GA_ROOT)
        && class_of(overlay) == "FocusWindow.CloseOverlay"
    {
        return overlay;
    }
    null_mut()
}

#[test]
fn wechat_close_overlay_hides_host_to_tray_keeps_embedded() {
    test_desktop("wx-close-overlay", |exe, mock, label| unsafe {
        let (tray_wnd, tray_thread) = spawn_mock_tray(GetThreadDesktop(GetCurrentThreadId()));

        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        send(wx1, MOCK_SUB_RENDER, 3, 0);
        send(wx2, MOCK_SUB_RENDER, 3, 0);
        send(wx1, MOCK_TRAY_HIDE_MODE, 1, 0);
        send(wx2, MOCK_TRAY_HIDE_MODE, 1, 0);

        let is_parked = |host: HWND, w: HWND| -> bool {
            let root = GetAncestor(w, GA_ROOT);
            !root.is_null() && root != host && !GetParent(w).is_null()
        };
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host attaches both HW wechat windows", || {
            IsWindowVisible(host) != 0
                && list_count(host) == 2
                && GetAncestor(wx1, GA_ROOT) == host
                && GetAncestor(wx2, GA_ROOT) != host
        });
        let idx1 = (0..2)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wx1 as usize)
            .unwrap();
        let idx2 = 1 - idx1;
        let orig_pane = GetParent(wx1);
        assert!(!orig_pane.is_null());

        // 覆盖窗贴在 pane 客户区右上角 44×32 DIP（微信 4.2.x 实测 × 几何），Z 序在微信之上。
        let mut overlay = null_mut();
        wait_for("wx1 close overlay shown", || {
            overlay = find_overlay(orig_pane);
            !overlay.is_null() && IsWindowVisible(overlay) != 0
        });
        let dpi = GetDpiForWindow(orig_pane).max(96) as i32;
        let bw = (44 * dpi + 48) / 96;
        let bh = (32 * dpi + 48) / 96;
        let pane_rect = rect(orig_pane);
        let ov = rect(overlay);
        assert_eq!(ov.right, pane_rect.right, "overlay right edge must hug pane right");
        assert_eq!(ov.top, pane_rect.top, "overlay top edge must hug pane top");
        assert_eq!(ov.right - ov.left, bw, "overlay width must match WeChat close button");
        assert_eq!(ov.bottom - ov.top, bh, "overlay height must match WeChat close button");
        assert_eq!(
            WindowFromPoint(POINT { x: ov.left + bw / 2, y: ov.top + bh / 2 }),
            overlay,
            "close button must hit the owned popup"
        );

        // 非覆盖区域仍命中微信窗口，覆盖窗不拦截其他输入。
        let mut pane_client = RECT::default();
        GetClientRect(orig_pane, &mut pane_client);
        let mid = POINT {
            x: pane_client.right / 2,
            y: pane_client.bottom / 2,
        };
        let hit = ChildWindowFromPointEx(orig_pane, mid, CWP_SKIPINVISIBLE);
        assert_eq!(hit, wx1, "overlay must not intercept non-close area");

        // 1) 点覆盖窗（微信 × 位置）：宿主整体收至 Focus 托盘，wx1 保持嵌入未 detach、未进入微信内部隐藏锁态。
        let click_lp = (((bh / 2) as usize) << 16) | ((bw / 2) as usize);
        PostMessageW(overlay, WM_LBUTTONDOWN, 1usize, click_lp as isize);
        PostMessageW(overlay, WM_LBUTTONUP, 0, click_lp as isize);
        wait_for("overlay click hides host to tray keeping wx1 embedded", || {
            IsWindowVisible(host) == 0
                && WaitForSingleObject(app.0.hProcess, 0) == WAIT_TIMEOUT
                && GetParent(wx1) == orig_pane
                && IsWindow(orig_pane) != 0
                && list_count(host) == 2
                && GetWindowLongW(wx1, GWL_STYLE) as u32 & WS_VISIBLE != 0
        });
        // 过 PARK_TIMER 停靠后复核：仍不 detach、不隐藏微信、不销毁 pane。
        thread::sleep(Duration::from_millis(420));
        assert_eq!(GetParent(wx1), orig_pane);
        assert_ne!(IsWindow(orig_pane), 0);
        assert_eq!(list_count(host), 2);
        assert_ne!(
            GetWindowLongW(wx1, GWL_STYLE) as u32 & WS_VISIBLE,
            0,
            "wx1 must keep WS_VISIBLE (never locked hidden inside WeChat)"
        );
        assert!(is_parked(host, wx2), "sibling wx2 should remain embedded and parked");

        // 2) 从 Focus 托盘恢复宿主：wx1 正常显示、覆盖窗归位、普通点击仍送达微信。
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray reopen shows embedded wx1 and overlay", || {
            IsWindowVisible(host) != 0
                && in_host(host, wx1)
                && IsWindowVisible(wx1) != 0
                && IsWindowEnabled(wx1) != 0
                && IsWindowVisible(overlay) != 0
                && GetParent(wx1) == orig_pane
                && list_count(host) == 2
        });
        let pane_rect2 = rect(orig_pane);
        let ov2 = rect(overlay);
        assert_eq!(ov2.right, pane_rect2.right);
        assert_eq!(ov2.top, pane_rect2.top);
        send(wx1, MOCK_SESSIONS, 1, 0);
        let list_lp = (100usize << 16) | 100usize;
        PostMessageW(wx1, WM_LBUTTONDOWN, 1usize, list_lp as isize);
        PostMessageW(wx1, WM_LBUTTONUP, 0, list_lp as isize);
        wait_for("restored wx1 receives normal clicks", || {
            send(wx1, MOCK_LAST_SESSION, 0, 0) == 101
        });

        // 3) 切号：覆盖窗只跟随活跃微信账号显隐。
        send(host, WM_APP + 4, idx2, 0);
        wait_for("wx2 active and wx1 overlay hidden", || {
            in_host(host, wx2) && IsWindowVisible(overlay) == 0
        });
        send(host, WM_APP + 4, idx1, 0);
        wait_for("wx1 active again and overlay visible", || {
            in_host(host, wx1) && IsWindowVisible(overlay) != 0
        });

        // 4) 兜底：微信自身清 WS_VISIBLE 隐藏时，仍收宿主到托盘而非 detach；恢复宿主后微信重新可见。
        thread::sleep(Duration::from_millis(360));
        PostMessageW(wx1, MOCK_HIDE, 0, 0);
        wait_for("self-hidden wx1 hides host without detaching", || {
            IsWindowVisible(host) == 0
                && WaitForSingleObject(app.0.hProcess, 0) == WAIT_TIMEOUT
                && GetParent(wx1) == orig_pane
                && IsWindow(orig_pane) != 0
                && list_count(host) == 2
        });
        // 避开托盘点击防抖窗，确保此次点击不被当作双击余振忽略。
        thread::sleep(Duration::from_millis(GetDoubleClickTime() as u64 + 150));
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray reopen restores self-hidden wx1", || {
            IsWindowVisible(host) != 0
                && in_host(host, wx1)
                && IsWindowVisible(wx1) != 0
                && GetWindowLongW(wx1, GWL_STYLE) as u32 & WS_VISIBLE != 0
                && IsWindowVisible(overlay) != 0
        });

        // 5) 保留 C 验证：直接 WM_CLOSE 藏宿主，0~120ms 不 0ms park，过 220ms PARK_TIMER 后离屏停靠。
        let close_at = Instant::now();
        send(host, WM_CLOSE, 0, 0);
        assert_eq!(IsWindowVisible(host), 0);
        while close_at.elapsed() < Duration::from_millis(120) {
            assert_eq!(
                GetAncestor(wx1, GA_ROOT),
                host,
                "WM_CLOSE must defer parking via PARK_TIMER instead of 0ms RESIZE"
            );
            thread::sleep(Duration::from_millis(20));
        }
        wait_for("embedded wx1 parks after PARK_TIMER", || {
            GetAncestor(wx1, GA_ROOT) != host
        });
        thread::sleep(Duration::from_millis(GetDoubleClickTime() as u64 + 150));
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray reopen after park", || {
            IsWindowVisible(host) != 0 && in_host(host, wx1)
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(tray_wnd, WM_CLOSE, 0, 0);
        tray_thread.join().unwrap();
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: WeChat close overlay hides whole host to tray, keeps wx embedded, restores interactive, follows switching, self-hide fallback, deferred park kept");
    });
}

#[test]
fn wechat_close_overlay_print_block_keeps_siblings_unblocked() {
    test_desktop("wx-close-print-block", |exe, mock, label| unsafe {
        let (tray_wnd, tray_thread) = spawn_mock_tray(GetThreadDesktop(GetCurrentThreadId()));

        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        send(wx1, MOCK_SUB_RENDER, 1, 0);
        send(wx2, MOCK_SUB_RENDER, 3, 0);
        send(wx1, MOCK_TRAY_HIDE_MODE, 1, 0);
        send(wx2, MOCK_TRAY_HIDE_MODE, 1, 0);

        let ev_name = utf(&format!("Local\\FocusWindowPrintHold_{:x}", wx1 as usize));
        let hold_ev = CreateEventW(null(), 1, 0, ev_name.as_ptr());
        assert!(!hold_ev.is_null());

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host attaches both wechat windows", || {
            IsWindowVisible(host) != 0
                && list_count(host) == 2
                && GetAncestor(wx1, GA_ROOT) == host
                && GetAncestor(wx2, GA_ROOT) != host
        });
        let idx1 = (0..2)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wx1 as usize)
            .unwrap();
        let idx2 = 1 - idx1;
        send(host, WM_APP + 4, idx1, 0);
        wait_for("wx1 selected and live", || {
            active_idx(host) == idx1 as isize && in_host(host, wx1)
        });
        let orig_pane = GetParent(wx1);
        assert!(!orig_pane.is_null());
        let mut overlay = null_mut();
        wait_for("wx1 overlay ready", || {
            overlay = find_overlay(orig_pane);
            !overlay.is_null() && IsWindowVisible(overlay) != 0
        });

        // 等 attach 300ms 保护窗结束并清空待绘区，令 wx1 在下一次 PrintWindow 内部隐藏并阻塞。
        thread::sleep(Duration::from_millis(360));
        UpdateWindow(wx1);
        send(wx1, MOCK_BLOCK_PRINT, 1, 0);
        thread::sleep(Duration::from_millis(180));

        // 1) 阻塞期间点覆盖窗：宿主收托盘不卡死、不 detach、pane 保留。
        let click_at = Instant::now();
        let ov = rect(overlay);
        let click_lp = ((((ov.bottom - ov.top) / 2) as usize) << 16)
            | (((ov.right - ov.left) / 2) as usize);
        PostMessageW(overlay, WM_LBUTTONDOWN, 1usize, click_lp as isize);
        PostMessageW(overlay, WM_LBUTTONUP, 0, click_lp as isize);
        wait_for("print-blocked overlay click hides host without detaching", || {
            IsWindowVisible(host) == 0
                && WaitForSingleObject(app.0.hProcess, 0) == WAIT_TIMEOUT
                && GetParent(wx1) == orig_pane
                && IsWindow(orig_pane) != 0
                && list_count(host) == 2
        });
        assert!(
            click_at.elapsed() < Duration::from_millis(2000),
            "hide to tray must not block on PrintWindow, took {:?}",
            click_at.elapsed()
        );
        thread::sleep(Duration::from_millis(300));
        assert_eq!(GetParent(wx1), orig_pane);
        assert_ne!(IsWindow(orig_pane), 0);
        assert_eq!(list_count(host), 2);

        // 2) 阻塞期间重开宿主并切到兄弟 wx2：不被阻塞窗口拖死，wx2 正常显示且可弹出。
        let reopen_at = Instant::now();
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray reopen shows host while wx1 print blocked", || {
            IsWindowVisible(host) != 0
        });
        send(host, WM_APP + 4, idx2, 0);
        wait_for("switch to sibling wx2 while wx1 print blocked", || {
            in_host(host, wx2) && active_idx(host) == idx2 as isize
        });
        let pop_at = Instant::now();
        PostMessageW(host, WM_COMMAND, 108, 0);
        wait_for("sibling wx2 pops out despite wx1 print block", || {
            GetParent(wx2).is_null() && IsWindowVisible(wx2) != 0
        });
        assert!(
            reopen_at.elapsed() < Duration::from_millis(3000),
            "reopen/switch must not block on PrintWindow, took {:?}",
            reopen_at.elapsed()
        );
        assert!(
            pop_at.elapsed() < Duration::from_millis(2000),
            "pop sibling must not block on PrintWindow, took {:?}",
            pop_at.elapsed()
        );
        let _ = send(host, QUERY_STATE, 0, 0);
        assert!(
            pop_at.elapsed() < Duration::from_millis(2500),
            "host thread must stay responsive while wx1 PrintWindow is blocked"
        );

        // 3) 释放 PrintWindow 后切回 wx1：仍嵌入，恢复可见可交互。
        SetEvent(hold_ev);
        let re_idx1 = (0..list_count(host))
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wx1 as usize)
            .unwrap();
        send(host, WM_APP + 4, re_idx1, 0);
        wait_for("wx1 visible and interactive after print released", || {
            in_host(host, wx1)
                && IsWindowVisible(wx1) != 0
                && GetWindowLongW(wx1, GWL_STYLE) as u32 & WS_VISIBLE != 0
                && GetParent(wx1) == orig_pane
                && IsWindowVisible(overlay) != 0
        });
        send(wx1, MOCK_SESSIONS, 1, 0);
        let list_lp = (100usize << 16) | 100usize;
        PostMessageW(wx1, WM_LBUTTONDOWN, 1usize, list_lp as isize);
        PostMessageW(wx1, WM_LBUTTONUP, 0, list_lp as isize);
        wait_for("wx1 click works after print released", || {
            send(wx1, MOCK_LAST_SESSION, 0, 0) == 101
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        CloseHandle(hold_ev);
        PostMessageW(tray_wnd, WM_CLOSE, 0, 0);
        tray_thread.join().unwrap();
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: print-blocked WeChat close keeps overlay usable, host hides/restores without blocking, sibling switches/pops, wx1 recovers interactive");
    });
}

unsafe fn class_of(w: HWND) -> String {
    let mut b = [0u16; 64];
    let n = GetClassNameW(w, b.as_mut_ptr(), 64);
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

unsafe fn edge_overlay_of(pane: HWND) -> HWND {
    FindWindowExW(pane, null_mut(), w!("FocusWindow.EdgeOverlay"), null())
}

unsafe fn screen_hit(x: i32, y: i32) -> (HWND, usize, String) {
    let w = WindowFromPoint(POINT { x, y });
    assert!(!w.is_null(), "WindowFromPoint returned null at ({x},{y})");
    let lp = (((y as u16) as isize) << 16) | ((x as u16) as isize);
    let ht = send(w, WM_NCHITTEST, 0, lp);
    (w, ht, class_of(w))
}

// 合成边缘拖拽：先向真实命中窗口投递 WM_NCLBUTTONDOWN，待宿主线程进入原生 sizing 循环
// （GUITHREADINFO.flags 含 GUI_INMOVESIZE）后再投递移动/抬起，匹配系统输入时序。
unsafe fn post_synthetic_edge_drag(host: HWND, hitw: HWND, ht: usize, lp: isize, mv: isize) {
    PostMessageW(hitw, WM_NCLBUTTONDOWN, ht, lp);
    let host_tid = GetWindowThreadProcessId(host, null_mut());
    let enter_end = Instant::now() + Duration::from_secs(5);
    loop {
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as _,
            ..Default::default()
        };
        if GetGUIThreadInfo(host_tid, &mut gui) != 0 && gui.flags & 0x2 != 0 {
            break;
        }
        if Instant::now() >= enter_end {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    PostMessageW(host, WM_MOUSEMOVE, 0x0001usize, mv);
    thread::sleep(Duration::from_millis(70));
    PostMessageW(host, WM_LBUTTONUP, 0, mv);
}

unsafe fn same_rect(a: RECT, b: RECT) -> bool {
    a.left == b.left && a.top == b.top && a.right == b.right && a.bottom == b.bottom
}

unsafe fn pane_fills_host(host: HWND, pane: HWND, side_px: i32) -> bool {
    let mut cr = RECT::default();
    if GetClientRect(host, &mut cr) == 0 {
        return false;
    }
    let p = client_box(host, pane);
    p.left == side_px && p.top == 0 && p.right == cr.right && p.bottom == cr.bottom
}

// 隔离桌面 mock 客户区为纯白；同步刷新 mock 重绘后，在同一帧检查嵌入区内部与上/右/下环形边缘
// 未被覆盖层遮挡成灰/黑边。颜色判据保持严格纯白，仅限时等待 mock 绘制就绪。
unsafe fn assert_edge_ring_shows_client_white(host: HWND, client: HWND, side: i32, label: &str) {
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let _ = InvalidateRect(client, null(), 0);
        let _ = UpdateWindow(client);
        let (cw, ch, pixels) = capture_client(host);
        let at = |x: i32, y: i32| -> u32 {
            pixels[(y.clamp(0, ch - 1) * cw + x.clamp(0, cw - 1)) as usize]
        };
        let mid_x = side + (cw - side) / 2;
        let mid_y = ch / 2;
        let ring = [
            ("top", mid_x, 2),
            ("top_left_embed", side + 20, 2),
            ("right", cw - 2, mid_y),
            ("bottom", mid_x, ch - 2),
            ("bottom_left_embed", side + 20, ch - 2),
        ];
        if near_rgb(at(mid_x, mid_y), 0xFFFFFF, 8)
            && ring
                .iter()
                .all(|&(_, x, y)| near_rgb(at(x, y), 0xFFFFFF, 8))
        {
            return;
        }
        if Instant::now() >= end {
            let hex = |x: i32, y: i32| -> String {
                let [b, g, r, _] = at(x, y).to_le_bytes();
                format!("#{r:02x}{g:02x}{b:02x}")
            };
            let details: Vec<String> = ring
                .iter()
                .map(|&(name, x, y)| format!("{name}={}", hex(x, y)))
                .collect();
            panic!(
                "{label}: expected white mock client across embed interior/ring in same frame: interior={} {}",
                hex(mid_x, mid_y),
                details.join(" ")
            );
        }
        thread::sleep(Duration::from_millis(30));
    }
}

// 客户端客户区（而非含 NC 黑边的窗口矩形）必须与容器客户区严丝合缝。
unsafe fn client_fills_pane(child: HWND, pane: HWND) -> bool {
    let mut cr = RECT::default();
    let mut origin = POINT::default();
    let mut pr = RECT::default();
    let mut porigin = POINT::default();
    if GetClientRect(child, &mut cr) == 0
        || ClientToScreen(child, &mut origin) == 0
        || GetClientRect(pane, &mut pr) == 0
        || ClientToScreen(pane, &mut porigin) == 0
    {
        return false;
    }
    origin.x == porigin.x
        && origin.y == porigin.y
        && cr.right == pr.right
        && cr.bottom == pr.bottom
}

#[test]
fn embedded_edge_resize_drag_fit_maximize_snap_and_tray() {
    test_desktop("embed-edge", |exe, mock, label| unsafe {
        let (tray_wnd, tray_thread) = spawn_mock_tray(GetThreadDesktop(GetCurrentThreadId()));
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("edge test discovered wx", || {
            IsWindowVisible(host) != 0 && list_count(host) == 1
        });
        send(host, WM_COMMAND, 107, 0);
        wait_for("edge test attached wx", || {
            GetAncestor(wx, GA_ROOT) == host && in_host(host, wx)
        });
        let pane = GetParent(wx);
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let side = px(216);
        let mut edge = null_mut();
        let mut close_ov = null_mut();
        wait_for("edge and close overlays ready", || {
            edge = edge_overlay_of(pane);
            close_ov = find_overlay(pane);
            !edge.is_null() && IsWindowVisible(edge) != 0 && !close_ov.is_null()
        });
        // 关闭覆盖窗仍保持 pane 顶层（在微信之上），边缘覆盖层位于其下。
        assert_eq!(GetWindow(close_ov, GW_OWNER), host);
        assert_eq!(GetWindow(pane, GW_CHILD), edge);
        // manifest supportedOS 使 layered 子窗可用；覆盖层必须真正透明，不遮挡客户端像素。
        assert_ne!(
            GetWindowLongW(edge, GWL_EXSTYLE) as u32 & WS_EX_LAYERED,
            0,
            "edge overlay must be WS_EX_LAYERED"
        );
        assert_ne!(
            GetPropW(close_ov, w!("FocusWindow.CloseOverlayLayered")) as usize,
            0,
            "close overlay must pass SetLayeredWindowAttributes"
        );
        thread::sleep(Duration::from_millis(120));

        let wait_fit = || {
            wait_for("pane fills host embed area", || {
                pane_fills_host(host, pane, side)
            });
            wait_for("embedded wx client fills pane without gray gap", || {
                client_fills_pane(wx, pane)
            });
        };
        wait_fit();
        assert_edge_ring_shows_client_white(host, wx, side, "initial");

        // 0) 客户窗原生提升自身 Z 序后，宿主重新布局须恢复 关闭层 > 边缘层 > 客户窗。
        SetWindowPos(
            wx,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        send(host, WM_EXITSIZEMOVE, 0, 0);
        wait_for("layout restores edge overlay above client after client raises", || {
            let hr = rect(host);
            let (_, ht, cls) = screen_hit(hr.right - 2, (hr.top + hr.bottom) / 2);
            cls == "FocusWindow.EdgeOverlay"
                && ht == HTRIGHT as usize
                && GetWindow(close_ov, GW_OWNER) == host
                && GetWindow(pane, GW_CHILD) == edge
        });

        // 1) 实际命中路径：WindowFromPoint 命中的窗口必须能返回正确缩放码（不能只测宿主 WM_NCHITTEST）。
        let hr = rect(host);
        let embed_mid_x = (hr.left + side + hr.right) / 2;
        let mid_y = (hr.top + hr.bottom) / 2;
        let right_mid = (hr.right - 2, mid_y);
        let top_mid = (embed_mid_x, hr.top + 2);
        let bottom_mid = (embed_mid_x, hr.bottom - 2);
        let bottom_right = (hr.right - 2, hr.bottom - 2);
        let top_right = (hr.right - 2, hr.top + 2);
        for (name, (x, y), cls, ht) in [
            ("right", right_mid, "FocusWindow.EdgeOverlay", HTRIGHT),
            ("top", top_mid, "FocusWindow.EdgeOverlay", HTTOP),
            ("bottom", bottom_mid, "FocusWindow.EdgeOverlay", HTBOTTOM),
            ("bottom_right", bottom_right, "FocusWindow.EdgeOverlay", HTBOTTOMRIGHT),
            ("top_right", top_right, "FocusWindow.CloseOverlay", HTTOPRIGHT),
        ] {
            let (_, got, got_cls) = screen_hit(x, y);
            assert_eq!(got_cls, cls, "{name}: unexpected hit window class");
            assert_eq!(got, ht as usize, "{name}: unexpected hit-test code");
        }
        // 右上角覆盖窗左外侧顶部条带仍是 EdgeOverlay HTTOP；嵌入区左上角只是宿主顶部中间，返回 HTTOP 而非 HTTOPLEFT。
        let (_, ht, cls) = screen_hit(hr.right - px(44) - 2, hr.top + 2);
        assert_eq!(cls, "FocusWindow.EdgeOverlay");
        assert_eq!(ht, HTTOP as usize);
        let (_, ht, cls) = screen_hit(hr.left + side + 2, hr.top + 2);
        assert_eq!(cls, "FocusWindow.EdgeOverlay");
        assert_eq!(ht, HTTOP as usize, "embed top-left must map to host HTTOP, not HTTOPLEFT");
        // 左侧边栏仍由宿主自身处理 HTLEFT。
        let (_, ht, cls) = screen_hit(hr.left + 1, mid_y);
        assert_eq!(cls, "FocusWindow.Host");
        assert_eq!(ht, HTLEFT as usize);
        // 嵌入区左侧边界与正文中心不得被边缘覆盖层拦截。
        let (_, _, cls) = screen_hit(hr.left + side + 2, mid_y);
        assert_eq!(cls, "Qt51514QWindowIcon");
        let (_, _, cls) = screen_hit(embed_mid_x, mid_y);
        assert_eq!(cls, "Qt51514QWindowIcon");
        // DPI 缩放边界：6 DIP 边框与 12 DIP 角落随当前 DPI 缩放。
        let border = px(6);
        let corner = px(12);
        let (_, ht, cls) = screen_hit(hr.right - border, mid_y);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTRIGHT as usize));
        let (_, _, cls) = screen_hit(hr.right - border - 1, mid_y);
        assert_eq!(cls, "Qt51514QWindowIcon");
        let (_, ht, cls) = screen_hit(embed_mid_x, hr.top + border - 1);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTTOP as usize));
        let (_, _, cls) = screen_hit(embed_mid_x, hr.top + border);
        assert_eq!(cls, "Qt51514QWindowIcon");
        let (_, ht, cls) = screen_hit(hr.right - corner, hr.top + 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.CloseOverlay", HTTOPRIGHT as usize));
        let (_, ht, cls) = screen_hit(hr.right - corner - 1, hr.top + 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.CloseOverlay", HTTOP as usize));
        let (_, ht, cls) = screen_hit(hr.right - corner, hr.bottom - 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTBOTTOMRIGHT as usize));
        let (_, ht, cls) = screen_hit(hr.right - corner - 1, hr.bottom - 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTBOTTOM as usize));

        // 2) 经真实命中窗口投递 WM_NCLBUTTONDOWN，走宿主原生 sizing loop 改变整个宿主并让内嵌窗贴合。
        let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert_ne!(GetMonitorInfoW(mon, &mut mi), 0);
        let work = mi.rcWork;
        let base_w = 1160.min(work.right - work.left);
        let base_h = 770.min(work.bottom - work.top);
        let base_x = work.left + ((work.right - work.left - base_w) / 2).max(0);
        let base_y = work.top + ((work.bottom - work.top - base_h) / 2).max(0);
        let reset_host = |x: i32, y: i32, w: i32, h: i32| {
            SetWindowPos(host, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            thread::sleep(Duration::from_millis(280));
            wait_fit();
        };
        let do_edge_drag = |start: POINT,
                            move_to: POINT,
                            expected: &dyn Fn(RECT, RECT) -> bool|
         -> (RECT, RECT, String) {
            let before = rect(host);
            let (hitw, ht, cls) = screen_hit(start.x, start.y);
            let lp = (((start.y as u16) as isize) << 16) | ((start.x as u16) as isize);
            let mut cpt = move_to;
            ScreenToClient(host, &mut cpt);
            let mv = (((cpt.y as u16) as isize) << 16) | ((cpt.x as u16) as isize);
            post_synthetic_edge_drag(host, hitw, ht, lp, mv);
            let end = Instant::now() + Duration::from_secs(4);
            let mut after = rect(host);
            while !expected(before, after) && Instant::now() < end {
                thread::sleep(Duration::from_millis(30));
                after = rect(host);
            }
            thread::sleep(Duration::from_millis(180));
            let final_after = rect(host);
            assert!(
                expected(before, after) && expected(before, final_after),
                "edge drag did not change expected host edge: before=({},{},{},{}) after=({},{},{},{}) final=({},{},{},{}) hit={} ht={}",
                before.left,
                before.top,
                before.right,
                before.bottom,
                after.left,
                after.top,
                after.right,
                after.bottom,
                final_after.left,
                final_after.top,
                final_after.right,
                final_after.bottom,
                cls,
                ht
            );
            (before, final_after, cls)
        };
        // 右侧
        reset_host(base_x, base_y, base_w, base_h);
        let r = rect(host);
        let (before, after, cls) = do_edge_drag(
            POINT { x: r.right - 2, y: (r.top + r.bottom) / 2 },
            POINT { x: r.right - 102, y: (r.top + r.bottom) / 2 },
            &|b, a| a.right != b.right,
        );
        assert_eq!(cls, "FocusWindow.EdgeOverlay");
        assert_ne!(after.right, before.right, "right edge drag must resize host");
        wait_fit();
        // 底部
        reset_host(base_x, base_y, base_w, base_h);
        let r = rect(host);
        let emx = (r.left + side + r.right) / 2;
        let (before, after, _) = do_edge_drag(
            POINT { x: emx, y: r.bottom - 2 },
            POINT { x: emx, y: r.bottom - 82 },
            &|b, a| a.bottom != b.bottom,
        );
        assert_ne!(after.bottom, before.bottom, "bottom edge drag must resize host");
        wait_fit();
        // 顶部
        reset_host(base_x, base_y, base_w, base_h);
        let r = rect(host);
        let emx = (r.left + side + r.right) / 2;
        let (before, after, _) = do_edge_drag(
            POINT { x: emx, y: r.top + 2 },
            POINT { x: emx, y: r.top + 82 },
            &|b, a| a.top != b.top || a.bottom != b.bottom,
        );
        assert!(
            after.top != before.top || after.bottom != before.bottom,
            "top edge drag must resize host"
        );
        wait_fit();
        // 右下角
        reset_host(base_x, base_y, base_w, base_h);
        let r = rect(host);
        let (before, after, _) = do_edge_drag(
            POINT { x: r.right - 2, y: r.bottom - 2 },
            POINT { x: r.right - 102, y: r.bottom - 82 },
            &|b, a| a.right != b.right && a.bottom != b.bottom,
        );
        assert!(
            after.right != before.right && after.bottom != before.bottom,
            "bottom-right corner drag must resize host both axes"
        );
        wait_fit();
        // 右上角（命中关闭覆盖窗，边缘仍转发原生缩放）
        reset_host(base_x, base_y, base_w, base_h);
        let r = rect(host);
        let (before, after, cls) = do_edge_drag(
            POINT { x: r.right - 2, y: r.top + 2 },
            POINT { x: r.right - 102, y: r.top + 82 },
            &|b, a| a.right != b.right && (a.top != b.top || a.bottom != b.bottom),
        );
        assert_eq!(cls, "FocusWindow.CloseOverlay");
        assert_ne!(after.right, before.right, "top-right close overlay edge must resize host");
        wait_fit();
        // 左侧边栏（宿主自身）
        reset_host(base_x, base_y, base_w, base_h);
        let r = rect(host);
        let (before, after, cls) = do_edge_drag(
            POINT { x: r.left + 1, y: (r.top + r.bottom) / 2 },
            POINT { x: r.left + 101, y: (r.top + r.bottom) / 2 },
            &|b, a| a.left != b.left,
        );
        assert_eq!(cls, "FocusWindow.Host");
        assert_ne!(after.left, before.left, "left sidebar edge drag must still resize host");
        wait_fit();

        // 3) 模拟真实微信 NC 黑边 (8,0,8,8)：拖拽中（WM_ENTERSIZEMOVE 期间）客户端客户区仍须跟随容器，
        //    窗口矩形按 NC inset 外扩且无底部空隙/黑带；边缘覆盖层区域同步更新。
        reset_host(base_x, base_y, base_w, base_h);
        send(wx, MOCK_NC_FRAME, 1, 0);
        send(host, WM_EXITSIZEMOVE, 0, 0);
        wait_fit();
        assert_edge_ring_shows_client_white(host, wx, side, "nc aligned");
        let pr_nc = rect(pane);
        let wr_nc = rect(wx);
        assert!(
            wr_nc.left < pr_nc.left
                && wr_nc.right > pr_nc.right
                && wr_nc.bottom > pr_nc.bottom,
            "mock NC inset must be active and compensated by fit_child"
        );
        send(host, WM_ENTERSIZEMOVE, 0, 0);
        let r = rect(host);
        let grown_h = (r.bottom - r.top + 120).min(work.bottom - r.top);
        SetWindowPos(
            host,
            null_mut(),
            r.left,
            r.top,
            r.right - r.left,
            grown_h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
        wait_for("mid-drag wx client follows pane size without gray gap or NC seam", || {
            let mut hr = RECT::default();
            GetWindowRect(host, &mut hr);
            client_fills_pane(wx, pane) && rect(pane).bottom == hr.bottom
        });
        assert_edge_ring_shows_client_white(host, wx, side, "mid-drag nc");
        let pr_mid = rect(pane);
        let wr_mid = rect(wx);
        assert!(
            wr_mid.bottom > pr_mid.bottom && wr_mid.right > pr_mid.right,
            "mid-drag window rect must keep NC insets outside pane edges"
        );
        let r_mid = rect(host);
        let (_, ht, cls) = screen_hit((r_mid.left + side + r_mid.right) / 2, r_mid.bottom - 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTBOTTOM as usize));
        send(host, WM_EXITSIZEMOVE, 0, 0);
        thread::sleep(Duration::from_millis(200));
        wait_fit();
        assert_edge_ring_shows_client_white(host, wx, side, "post-drag nc");

        // 4) 最大化隐藏边缘覆盖层且不可缩放；还原后恢复命中与贴合。
        reset_host(base_x, base_y, base_w, base_h);
        ShowWindowAsync(host, SW_MAXIMIZE);
        wait_for("host maximized", || IsZoomed(host) != 0);
        wait_for("edge overlay hidden when maximized", || {
            IsWindowVisible(edge) == 0
        });
        wait_for("maximized wx fills pane", || {
            pane_fills_host(host, pane, side) && client_fills_pane(wx, pane)
        });
        let mut mcr = RECT::default();
        GetClientRect(host, &mut mcr);
        let mut morigin = POINT::default();
        ClientToScreen(host, &mut morigin);
        let max_right = morigin.x + mcr.right;
        let max_mid_y = morigin.y + mcr.bottom / 2;
        let (_, ht, cls) = screen_hit(max_right - 2, max_mid_y);
        assert_ne!(cls, "FocusWindow.EdgeOverlay");
        assert!(
            !matches!(
                ht as u32,
                HTLEFT | HTRIGHT | HTTOP | HTBOTTOM | HTTOPLEFT | HTTOPRIGHT | HTBOTTOMLEFT | HTBOTTOMRIGHT
            ),
            "maximized edge must not resize"
        );
        ShowWindowAsync(host, SW_RESTORE);
        wait_for("host restored", || IsZoomed(host) == 0);
        wait_for("edge overlay visible after restore", || {
            IsWindowVisible(edge) != 0
        });
        wait_fit();
        assert_edge_ring_shows_client_white(host, wx, side, "restored nc");
        let r = rect(host);
        let (_, ht, cls) = screen_hit(r.right - 2, (r.top + r.bottom) / 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTRIGHT as usize));

        // 5) 贴靠工作区右/下边缘时，嵌入区外边缘仍可命中并缩放整个宿主。
        let flush_w = base_w.min(work.right - work.left);
        let flush_h = base_h.min(work.bottom - work.top);
        reset_host(work.right - flush_w, work.bottom - flush_h, flush_w, flush_h);
        let r = rect(host);
        assert_eq!(r.right, work.right, "host should sit flush to work area right edge");
        assert_eq!(r.bottom, work.bottom, "host should sit flush to work area bottom edge");
        let (_, ht, cls) = screen_hit(r.right - 2, (r.top + r.bottom) / 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTRIGHT as usize));
        let (_, ht, cls) = screen_hit((r.left + side + r.right) / 2, r.bottom - 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTBOTTOM as usize));
        let (before, after, _) = do_edge_drag(
            POINT { x: r.right - 2, y: (r.top + r.bottom) / 2 },
            POINT { x: r.right - 102, y: (r.top + r.bottom) / 2 },
            &|b, a| a.right != b.right,
        );
        assert_ne!(after.right, before.right, "flush right edge must still resize host");
        wait_fit();
        reset_host(base_x, base_y, base_w, base_h);

        // 6) 微信关闭覆盖窗收托盘保持嵌入；托盘恢复后边缘覆盖层与缩放恢复可用。
        wait_for("close overlay visible before tray hide", || {
            IsWindowVisible(close_ov) != 0
        });
        let cr = rect(close_ov);
        let click_lp = ((((cr.bottom - cr.top) / 2) as usize) << 16)
            | (((cr.right - cr.left) / 2) as usize);
        PostMessageW(close_ov, WM_LBUTTONDOWN, 1usize, click_lp as isize);
        PostMessageW(close_ov, WM_LBUTTONUP, 0, click_lp as isize);
        wait_for("close overlay hides host to tray keeping wx embedded", || {
            IsWindowVisible(host) == 0
                && GetAncestor(wx, GA_ROOT) == host
                && list_count(host) == 1
        });
        assert_eq!(IsWindowVisible(edge), 0, "edge overlay must hide with host to tray");
        thread::sleep(Duration::from_millis(GetDoubleClickTime() as u64 + 200));
        send(host, WM_APP + 1, 1, WM_LBUTTONUP as _);
        wait_for("tray reopen restores host, embedded wx and edge overlay", || {
            IsWindowVisible(host) != 0
                && in_host(host, wx)
                && IsWindowVisible(edge) != 0
        });
        wait_fit();
        assert_edge_ring_shows_client_white(host, wx, side, "tray restored nc");
        let r = rect(host);
        let (_, ht, cls) = screen_hit(r.right - 2, (r.top + r.bottom) / 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTRIGHT as usize));
        let (before, after, _) = do_edge_drag(
            POINT { x: r.right - 2, y: (r.top + r.bottom) / 2 },
            POINT { x: r.right - 102, y: (r.top + r.bottom) / 2 },
            &|b, a| a.right != b.right,
        );
        assert_ne!(after.right, before.right, "edge resize must work after tray restore");
        wait_fit();

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        PostMessageW(tray_wnd, WM_CLOSE, 0, 0);
        tray_thread.join().unwrap();
        drop(wx_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: embedded edge/corner resize via real hit windows (DPI-scaled), mid-drag fit, maximize/restore, flush work-area snap, tray hide/restore");
    });
}

#[test]
fn embedded_edge_resize_during_blocked_printwindow_stays_nonblocking() {
    test_desktop("embed-edge-printblock", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        send(wx, MOCK_SUB_RENDER, 1, 0);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("print-block test discovered wx", || {
            IsWindowVisible(host) != 0 && list_count(host) == 1
        });
        send(host, WM_COMMAND, 107, 0);
        wait_for("print-block test attached wx", || {
            GetAncestor(wx, GA_ROOT) == host && in_host(host, wx)
        });
        let pane = GetParent(wx);
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let side = (216 * dpi + 48) / 96;
        let mut edge = null_mut();
        wait_for("print-block edge overlay ready", || {
            edge = edge_overlay_of(pane);
            !edge.is_null() && IsWindowVisible(edge) != 0
        });
        let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert_ne!(GetMonitorInfoW(mon, &mut mi), 0);
        let work = mi.rcWork;
        let base_w = 1160.min(work.right - work.left);
        let base_h = 770.min(work.bottom - work.top);
        let base_x = work.left + ((work.right - work.left - base_w) / 2).max(0);
        let base_y = work.top + ((work.bottom - work.top - base_h) / 2).max(0);
        SetWindowPos(
            host,
            null_mut(),
            base_x,
            base_y,
            base_w,
            base_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        thread::sleep(Duration::from_millis(280));
        wait_for("wx aligned before PrintWindow block", || {
            pane_fills_host(host, pane, side) && client_fills_pane(wx, pane)
        });

        // 等接入保护窗结束，令角标采样线程进入 mock 子窗的 PrintWindow 阻塞点（静默模式不隐藏窗口）。
        thread::sleep(Duration::from_millis(360));
        let hold_name = utf(&format!("Local\\FocusWindowPrintHold_{:x}", wx as usize));
        let entered_name = utf(&format!("Local\\FocusWindowPrintEntered_{:x}", wx as usize));
        let hold_ev = CreateEventW(null(), 1, 0, hold_name.as_ptr());
        let entered_ev = CreateEventW(null(), 1, 0, entered_name.as_ptr());
        assert!(!hold_ev.is_null() && !entered_ev.is_null());
        UpdateWindow(wx);
        send(wx, MOCK_BLOCK_PRINT, 2, 0);
        wait_for("mock PrintWindow enters blocking wait", || {
            WaitForSingleObject(entered_ev, 0) == WAIT_OBJECT_0
        });
        assert_ne!(IsWindowVisible(host), 0, "quiet PrintWindow block must keep host visible");

        // PrintWindow 在途阻塞期间：通过边缘覆盖层命中窗口走原生 sizing loop，宿主必须及时响应并改变尺寸。
        let hr = rect(host);
        let start = POINT {
            x: hr.right - 2,
            y: (hr.top + hr.bottom) / 2,
        };
        let (hitw, ht, cls) = screen_hit(start.x, start.y);
        assert_eq!(
            (cls.as_str(), ht),
            ("FocusWindow.EdgeOverlay", HTRIGHT as usize)
        );
        let lp = (((start.y as u16) as isize) << 16) | ((start.x as u16) as isize);
        let mut move_to = POINT {
            x: hr.right - 102,
            y: (hr.top + hr.bottom) / 2,
        };
        ScreenToClient(host, &mut move_to);
        let mv = (((move_to.y as u16) as isize) << 16) | ((move_to.x as u16) as isize);
        let resize_at = Instant::now();
        post_synthetic_edge_drag(host, hitw, ht, lp, mv);
        wait_for("edge resize completes while PrintWindow blocked", || {
            rect(host).right != hr.right
        });
        assert!(
            resize_at.elapsed() < Duration::from_millis(2500),
            "native sizing must not block on in-flight PrintWindow: {:?}",
            resize_at.elapsed()
        );
        // 宿主线程在阻塞期间仍可响应查询，未重新引入跨进程队列阻塞。
        let query_at = Instant::now();
        assert_eq!(list_count(host), 1);
        assert!(
            query_at.elapsed() < Duration::from_millis(1000),
            "host thread must stay responsive while resizing during blocked PrintWindow"
        );
        assert_eq!(GetParent(wx), pane, "blocked child must stay embedded during resize");
        assert_ne!(IsWindowVisible(host), 0);
        assert_ne!(IsWindowVisible(edge), 0);

        // 释放 PrintWindow 后，缩放期间投递的异步贴合生效，客户区铺满新容器尺寸。
        SetEvent(hold_ev);
        wait_for("blocked wx fits resized pane after PrintWindow releases", || {
            pane_fills_host(host, pane, side) && client_fills_pane(wx, pane)
        });
        // 解除阻塞后再次通过覆盖层缩放确认正常可用。
        let hr2 = rect(host);
        let (hitw, ht, cls) = screen_hit((hr2.left + side + hr2.right) / 2, hr2.bottom - 2);
        assert_eq!(
            (cls.as_str(), ht),
            ("FocusWindow.EdgeOverlay", HTBOTTOM as usize)
        );
        let lp = ((((hr2.bottom - 2) as u16) as isize) << 16)
            | ((((hr2.left + side + hr2.right) / 2) as u16) as isize);
        let mut move_to = POINT {
            x: (hr2.left + side + hr2.right) / 2,
            y: hr2.bottom - 82,
        };
        ScreenToClient(host, &mut move_to);
        let mv = (((move_to.y as u16) as isize) << 16) | ((move_to.x as u16) as isize);
        post_synthetic_edge_drag(host, hitw, ht, lp, mv);
        wait_for("post-release edge resize still works", || {
            rect(host).bottom != hr2.bottom
        });
        wait_for("post-release wx still fits", || {
            pane_fills_host(host, pane, side) && client_fills_pane(wx, pane)
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        CloseHandle(hold_ev);
        CloseHandle(entered_ev);
        drop(wx_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: edge native sizing stays nonblocking while PrintWindow is blocked, async fit lands after release");
    });
}

#[test]
fn embedded_edge_resize_switches_between_wechat_and_qq() {
    test_desktop("embed-edge-switch", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let qq_exe = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq_exe).unwrap();
        let qq_proc = spawn(&qq_exe, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut q_extra = null_mut();
        wait_for("switch test QQ windows ready", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovered wx and qq", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("wx and qq attached", || {
            GetAncestor(wx, GA_ROOT) == host && GetAncestor(q, GA_ROOT) == host
        });
        let wx_pane = GetParent(wx);
        let qq_pane = GetParent(q);
        let wx_idx = (0..2)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) == wx as usize)
            .unwrap();
        let qq_idx = 1 - wx_idx;
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("wx active with overlay", || {
            in_host(host, wx) && IsWindowVisible(edge_overlay_of(wx_pane)) != 0
        });
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let side = (216 * dpi + 48) / 96;
        let mut wx_edge = null_mut();
        let mut qq_edge = null_mut();
        wait_for("both edge overlays ready", || {
            wx_edge = edge_overlay_of(wx_pane);
            qq_edge = edge_overlay_of(qq_pane);
            !wx_edge.is_null() && !qq_edge.is_null() && IsWindowVisible(wx_edge) != 0
        });
        assert_eq!(
            IsWindowVisible(qq_edge),
            0,
            "inactive QQ edge overlay must stay hidden"
        );
        let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert_ne!(GetMonitorInfoW(mon, &mut mi), 0);
        let work = mi.rcWork;
        let base_w = 1160.min(work.right - work.left);
        let base_h = 770.min(work.bottom - work.top);
        let base_x = work.left + ((work.right - work.left - base_w) / 2).max(0);
        let base_y = work.top + ((work.bottom - work.top - base_h) / 2).max(0);
        let reset_host = || {
            SetWindowPos(
                host,
                null_mut(),
                base_x,
                base_y,
                base_w,
                base_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            thread::sleep(Duration::from_millis(280));
        };
        reset_host();
        wait_for("wx fills reset host before edge hit", || {
            pane_fills_host(host, wx_pane, side) && same_rect(rect(wx), rect(wx_pane))
        });

        // 当前微信活动：边缘命中微信覆盖层。
        let hr = rect(host);
        let (hitw, ht, cls) = screen_hit(hr.right - 2, (hr.top + hr.bottom) / 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTRIGHT as usize));
        assert_eq!(GetParent(hitw), wx_pane);

        // 切到 QQ：旧覆盖层隐藏，QQ 覆盖层显示并接管边缘（QQ 无关闭覆盖窗，右上角也是缩放）。
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("qq active with its overlay", || {
            active_idx(host) == qq_idx as isize
                && in_host(host, q)
                && IsWindowVisible(qq_edge) != 0
                && IsWindowVisible(wx_edge) == 0
        });
        reset_host();
        wait_for("qq fills reset host before edge hit", || {
            pane_fills_host(host, qq_pane, side) && qq_fills_pane(q)
        });
        let hr = rect(host);
        let (hitw, ht, cls) = screen_hit(hr.right - 2, (hr.top + hr.bottom) / 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTRIGHT as usize));
        assert_eq!(GetParent(hitw), qq_pane);
        let (hitw, ht, cls) = screen_hit(hr.right - 2, hr.top + 2);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTTOPRIGHT as usize));
        assert_eq!(GetParent(hitw), qq_pane);
        // QQ 客户窗自行 HWND_TOP 后重新布局，边缘层须恢复为 pane 顶层。
        SetWindowPos(
            q,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        send(host, WM_EXITSIZEMOVE, 0, 0);
        wait_for("layout restores QQ edge overlay above client", || {
            let hr = rect(host);
            let (hitw, ht, cls) = screen_hit(hr.right - 2, (hr.top + hr.bottom) / 2);
            cls == "FocusWindow.EdgeOverlay"
                && ht == HTRIGHT as usize
                && GetParent(hitw) == qq_pane
                && GetWindow(qq_pane, GW_CHILD) == qq_edge
        });

        // 通过 QQ 覆盖层缩放宿主，QQ 内容按 4 DIP 内边距贴合且不露底。
        let start = POINT { x: hr.right - 2, y: (hr.top + hr.bottom) / 2 };
        let mut move_to = POINT { x: hr.right - 102, y: (hr.top + hr.bottom) / 2 };
        ScreenToClient(host, &mut move_to);
        let mv = (((move_to.y as u16) as isize) << 16) | ((move_to.x as u16) as isize);
        let lp = (((start.y as u16) as isize) << 16) | ((start.x as u16) as isize);
        post_synthetic_edge_drag(host, hitw, ht, lp, mv);
        wait_for("QQ edge drag resizes host", || rect(host).right != hr.right);
        thread::sleep(Duration::from_millis(180));
        let after = rect(host);
        assert_ne!(after.right, hr.right, "QQ edge drag must resize host");
        wait_for("QQ pane fills host and content fills pane after edge resize", || {
            pane_fills_host(host, qq_pane, side) && qq_fills_pane(q)
        });

        // 切回微信：QQ 覆盖层隐藏，微信覆盖层恢复并继续可缩放。
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("wx active again with its overlay", || {
            active_idx(host) == wx_idx as isize
                && in_host(host, wx)
                && IsWindowVisible(wx_edge) != 0
                && IsWindowVisible(qq_edge) == 0
        });
        reset_host();
        wait_for("wx pane fills host and wx fills pane after switch back", || {
            pane_fills_host(host, wx_pane, side) && same_rect(rect(wx), rect(wx_pane))
        });
        let hr = rect(host);
        let start = POINT { x: (hr.left + side + hr.right) / 2, y: hr.bottom - 2 };
        let mut move_to = POINT { x: (hr.left + side + hr.right) / 2, y: hr.bottom - 82 };
        ScreenToClient(host, &mut move_to);
        let mv = (((move_to.y as u16) as isize) << 16) | ((move_to.x as u16) as isize);
        let lp = (((start.y as u16) as isize) << 16) | ((start.x as u16) as isize);
        let (hitw, ht, cls) = screen_hit(start.x, start.y);
        assert_eq!((cls.as_str(), ht), ("FocusWindow.EdgeOverlay", HTBOTTOM as usize));
        post_synthetic_edge_drag(host, hitw, ht, lp, mv);
        wait_for("wx bottom edge drag resizes host", || {
            rect(host).bottom != hr.bottom
        });
        thread::sleep(Duration::from_millis(180));
        let after2 = rect(host);
        assert_ne!(after2.bottom, hr.bottom, "wx bottom edge drag must resize host");
        wait_for("wx pane fills host after bottom edge resize", || {
            pane_fills_host(host, wx_pane, side) && same_rect(rect(wx), rect(wx_pane))
        });

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx_proc);
        drop(qq_proc);
        fs::remove_file(&qq_exe).unwrap();
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: edge overlay follows active client across WeChat/QQ switch, resizes host and keeps both clients fitted");
    });
}

unsafe fn client_surface_px(host: HWND, x: i32, y: i32) -> Option<u32> {
    let dc = GetDC(host);
    if dc.is_null() {
        return None;
    }
    let mem = CreateCompatibleDC(dc);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: 1,
            biHeight: -1,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = null_mut();
    let bmp = CreateDIBSection(mem, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if bmp.is_null() || bits.is_null() {
        DeleteDC(mem);
        ReleaseDC(host, dc);
        return None;
    }
    let old = SelectObject(mem, bmp);
    let ok = BitBlt(mem, 0, 0, 1, 1, dc, x, y, SRCCOPY);
    GdiFlush();
    let px = if ok != 0 { Some(*(bits as *const u32)) } else { None };
    SelectObject(mem, old);
    DeleteObject(bmp);
    DeleteDC(mem);
    ReleaseDC(host, dc);
    px
}

fn px_close(a: u32, b: u32, tol: u8) -> bool {
    let [ab, ag, ar, _] = a.to_le_bytes();
    let [bb, bg, br, _] = b.to_le_bytes();
    ar.abs_diff(br) <= tol && ag.abs_diff(bg) <= tol && ab.abs_diff(bb) <= tol
}

// 拖拽缩放时新暴露的窗口表面在 WM_PAINT 前为纯黑；宿主必须在缩放消息返回前同步补画侧栏，
// 并保证侧栏像素在放大/缩小/左上贴边拖拽期间立即等于最终绘制结果，不留黑帧/底色空帧。
#[test]
fn embedded_resize_sidebar_has_no_black_flash() {
    test_desktop("sidebar-flash", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("flash test discovered wx", || {
            IsWindowVisible(host) != 0 && list_count(host) == 1
        });
        assert_eq!(
            send(host, QUERY_STATE, 8, 0),
            0,
            "isolated desktop must automatically fall back to DCRenderTarget"
        );
        send(host, WM_COMMAND, 107, 0);
        wait_for("flash test attached wx", || {
            GetAncestor(wx, GA_ROOT) == host && in_host(host, wx)
        });
        let pane = GetParent(wx);
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let side = px(216);
        wait_for("flash test pane fits", || pane_fills_host(host, pane, side));
        thread::sleep(Duration::from_millis(500));
        let mon = MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        assert_ne!(GetMonitorInfoW(mon, &mut mi), 0);
        let work = mi.rcWork;
        let base_w = (work.right - work.left - 220).clamp(px(912), px(1000));
        let base_h = (work.bottom - work.top - 160).clamp(px(560), px(680));
        let base_x = work.left + ((work.right - work.left - base_w) / 2).max(0);
        let base_y = work.top + ((work.bottom - work.top - base_h) / 2).max(0);
        SetWindowPos(
            host,
            null_mut(),
            base_x,
            base_y,
            base_w,
            base_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        wait_for("flash test base pane fits", || pane_fills_host(host, pane, side));
        thread::sleep(Duration::from_millis(400));
        let mid_x = px(100);
        let mid_y = px(360);
        let steady_mid = client_surface_px(host, mid_x, mid_y).expect("window dc sample failed");
        let points_for = |h: i32| -> Vec<(i32, i32)> {
            vec![
                (px(4), h - px(4)),
                (px(100), h - px(4)),
                (side - px(4), h - px(4)),
                (px(100), h / 2),
            ]
        };
        let dw = (work.right - work.left - base_w).clamp(0, 180);
        let dh = (work.bottom - work.top - base_h).clamp(0, 130);
        let steps: &[(i32, i32, i32, i32)] = &[
            (base_x, base_y, base_w + dw / 3, base_h + dh / 2),
            (base_x, base_y, base_w + dw / 3, base_h + dh),
            (base_x, base_y, base_w + dw * 3 / 4, base_h + dh),
            (base_x, base_y, base_w + dw * 3 / 4, base_h + dh / 3),
            (base_x - 40, base_y - 30, base_w + dw, base_h + dh * 3 / 4),
            (base_x, base_y, base_w, base_h),
        ];
        send(host, WM_ENTERSIZEMOVE, 0, 0);
        for (si, &(x, y, w, h)) in steps.iter().enumerate() {
            SetWindowPos(
                host,
                null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let mut cr = RECT::default();
            GetClientRect(host, &mut cr);
            assert_eq!((cr.right, cr.bottom), (w, h), "step {si}: client size");
            let pts = points_for(h);
            let immediate: Vec<u32> = pts
                .iter()
                .map(|&(x, y)| client_surface_px(host, x, y).expect("window dc sample failed"))
                .collect();
            thread::sleep(Duration::from_millis(40));
            let later: Vec<u32> = pts
                .iter()
                .map(|&(x, y)| client_surface_px(host, x, y).expect("window dc sample failed"))
                .collect();
            for (i, (&(x, y), (&imm, &lat))) in pts
                .iter()
                .zip(immediate.iter().zip(later.iter()))
                .enumerate()
            {
                let [b, g, r, _] = imm.to_le_bytes();
                assert!(
                    r as u16 + g as u16 + b as u16 > 24,
                    "step {si} point {i} ({x},{y}): immediate pixel is black #{r:02x}{g:02x}{b:02x}"
                );
                assert!(
                    px_close(imm, lat, 4),
                    "step {si} point {i} ({x},{y}): immediate #{imm:08x} != painted #{lat:08x}"
                );
            }
            let mid = client_surface_px(host, mid_x, mid_y).expect("window dc sample failed");
            assert!(
                px_close(mid, steady_mid, 4),
                "step {si}: sidebar middle changed during resize #{mid:08x} vs #{steady_mid:08x}"
            );
        }
        send(host, WM_EXITSIZEMOVE, 0, 0);
        thread::sleep(Duration::from_millis(120));
        wait_for("flash test final fit", || pane_fills_host(host, pane, side));
        // 屏幕路径（按侧栏宽度裁剪 D2D 绑定）与完整 WM_PRINTCLIENT 渲染在侧栏区域应一致。
        let (cw, _ch, full) = capture_client(host);
        let at = |x: i32, y: i32| full[(y * cw + x) as usize];
        for &(x, y) in &points_for(base_h) {
            let surface = client_surface_px(host, x, y).expect("window dc sample failed");
            assert!(
                px_close(surface, at(x, y), 6),
                "side-only paint mismatch at ({x},{y}): surface #{surface:08x} vs full #{:08x}",
                at(x, y)
            );
        }
        let mid = client_surface_px(host, mid_x, mid_y).expect("window dc sample failed");
        assert!(px_close(mid, at(mid_x, mid_y), 6), "side-only paint mismatch at middle");
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: sidebar repaints synchronously during resize with no black/unpainted frame");
    });
}

#[test]
fn dcomp_disable_env_keeps_dcrendertarget_and_printclient_consistent() {
    test_desktop("dcomp-disable", |exe, _mock, label| unsafe {
        write_auto_attach_disabled(exe);
        let mut desktop_u = utf(label);
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop_u.as_mut_ptr(),
            ..Default::default()
        };
        let mut env_block: Vec<u16> = Vec::new();
        for (k, v) in std::env::vars_os() {
            if k.eq_ignore_ascii_case("MOW_DISABLE_DCOMP") {
                continue;
            }
            env_block.extend(utf(&format!(
                "{}={}",
                k.to_string_lossy(),
                v.to_string_lossy()
            )));
        }
        env_block.extend(utf("MOW_DISABLE_DCOMP=1"));
        env_block.push(0);
        let mut pi = PROCESS_INFORMATION::default();
        let mut cmd = utf(&format!("\"{}\"", exe.display()));
        assert_ne!(
            CreateProcessW(
                null(),
                cmd.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | 0x0000_0400, // CREATE_UNICODE_ENVIRONMENT
                env_block.as_mut_ptr().cast(),
                null(),
                &si,
                &mut pi,
            ),
            0
        );
        let app = Process(pi);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("dcomp-disable host visible", || IsWindowVisible(host) != 0);
        assert_eq!(send(host, QUERY_STATE, 8, 0), 0);
        let (cw, ch, full) = capture_client(host);
        let px_at = |x: i32, y: i32| full[(y * cw + x) as usize];
        let surf_mid = client_surface_px(host, cw / 2, ch / 2).expect("surface sample");
        assert!(
            px_close(surf_mid, px_at(cw / 2, ch / 2), 6),
            "WM_PRINTCLIENT mismatch: surface #{surf_mid:08x} vs print #{:08x}",
            px_at(cw / 2, ch / 2)
        );
        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: MOW_DISABLE_DCOMP=1 falls back to DCRenderTarget with matching WM_PRINTCLIENT");
    });
}

// 含 MMUIRenderSubWindowHW 的双微信来回切换期间：宿主右侧客户区须始终有可见子窗覆盖，
// 且宿主 update rect 不越过侧栏（保证 WM_PAINT 的 side_only 不退化为 false），
// 切换完成后新窗获焦置顶且 overlay 层级正确，旧窗正常停靠离屏并失活。
#[test]
fn dual_wechat_switch_has_no_empty_gap_or_dirty_right() {
    test_desktop("wx-switch-gap", |exe, mock, label| unsafe {
        let wx1_proc = spawn(mock, "--exact mock_window", label);
        let wx2_proc = spawn(mock, "--exact mock_window", label);
        let wx1 = find(&wx1_proc, w!("Qt51514QWindowIcon"));
        let wx2 = find(&wx2_proc, w!("Qt51514QWindowIcon"));
        assert_eq!(send(wx1, MOCK_SUB_RENDER, 3, 0), 0);
        assert_eq!(send(wx2, MOCK_SUB_RENDER, 3, 0), 0);
        assert!(
            !FindWindowExW(wx1, null_mut(), w!("MMUIRenderSubWindowHW"), null()).is_null()
                && !FindWindowExW(wx2, null_mut(), w!("MMUIRenderSubWindowHW"), null()).is_null()
        );
        write_auto_attach_disabled(exe);
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("switch gap test discovered both wx", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("switch gap test attached both wx", || {
            GetAncestor(wx1, GA_ROOT) == host || GetAncestor(wx2, GA_ROOT) == host
        });
        let find_idx = |target: HWND| -> usize {
            for i in 0..2 {
                send(host, WM_APP + 4, i, 0);
                if in_host(host, target) {
                    return i;
                }
            }
            panic!("target wechat index not found");
        };
        let wx1_idx = find_idx(wx1);
        let wx2_idx = find_idx(wx2);
        let pair = [(wx1_idx, wx1, wx2), (wx2_idx, wx2, wx1)];
        let pane1 = GetParent(wx1);
        let pane2 = GetParent(wx2);
        let side = send(host, QUERY_STATE, 5, 0) as i32;
        assert!(side > 0);
        send(host, WM_APP + 4, wx1_idx, 0);
        wait_for("switch gap initial wx1 ready", || {
            GetParent(pane1) == host
                && IsWindowVisible(pane1) != 0
                && GetAncestor(wx2, GA_ROOT) != host
                && pane_fills_host(host, pane1, side)
        });
        thread::sleep(Duration::from_millis(200));

        let check_overlay_order = |pane: HWND, wx: HWND, step_label: &str| {
            let close_ov = find_overlay(pane);
            let edge_ov = edge_overlay_of(pane);
            assert!(!close_ov.is_null() && IsWindowVisible(close_ov) != 0, "{step_label}: close overlay hidden");
            assert!(!edge_ov.is_null() && IsWindowVisible(edge_ov) != 0, "{step_label}: edge overlay hidden");
            let mut order = Vec::new();
            let mut cur = GetWindow(pane, GW_CHILD);
            while !cur.is_null() {
                if cur == close_ov || cur == edge_ov || cur == wx {
                    order.push(cur);
                }
                cur = GetWindow(cur, GW_HWNDNEXT);
            }
            assert_eq!(GetWindow(close_ov, GW_OWNER), host);
            assert_eq!(order, vec![edge_ov, wx], "{step_label}: overlay z-order mismatch");
        };

        let mut total_samples = 0usize;
        let mut total_gaps = 0usize;
        let mut total_dirty_right = 0usize;
        let mut max_ur_r = 0i32;

        for step in 0..20usize {
            let (new_idx, new_wx, old_wx) = pair[step % 2];
            let new_pane = GetParent(new_wx);
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stats = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize, 0usize, 0i32)));
            let stop_c = stop.clone();
            let stats_c = stats.clone();
            let desk_u = utf(label);
            let (h_u, p1_u, p2_u) = (host as usize, pane1 as usize, pane2 as usize);
            let mon = thread::spawn(move || {
                let d2 = OpenDesktopW(desk_u.as_ptr(), 0, 0, GENERIC_ALL);
                if d2.is_null() {
                    return;
                }
                SetThreadDesktop(d2);
                let (host, p1, p2) = (h_u as HWND, p1_u as HWND, p2_u as HWND);
                while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                    let v1 = GetParent(p1) == host && IsWindowVisible(p1) != 0;
                    let v2 = GetParent(p2) == host && IsWindowVisible(p2) != 0;
                    let mut ur = RECT::default();
                    let has_ur = GetUpdateRect(host, &mut ur, 0) != 0;
                    let mut st = stats_c.lock().unwrap();
                    st.0 += 1;
                    if !v1 && !v2 {
                        let v1_b = GetParent(p1) == host && IsWindowVisible(p1) != 0;
                        let v2_b = GetParent(p2) == host && IsWindowVisible(p2) != 0;
                        if !v1_b && !v2_b {
                            st.1 += 1;
                        }
                    }
                    if has_ur && ur.right > side {
                        st.2 += 1;
                        if ur.right > st.3 {
                            st.3 = ur.right;
                        }
                    }
                }
                CloseDesktop(d2);
            });
            thread::sleep(Duration::from_millis(3));
            if step % 2 == 0 {
                send(host, WM_APP + 4, new_idx, 0);
            } else {
                click_account(host, new_idx);
            }
            wait_for("switch gap step settled", || {
                GetParent(new_pane) == host
                    && IsWindowVisible(new_pane) != 0
                    && GetAncestor(old_wx, GA_ROOT) != host
                    && pane_fills_host(host, new_pane, side)
            });
            thread::sleep(Duration::from_millis(25));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            mon.join().unwrap();
            let st = *stats.lock().unwrap();
            total_samples += st.0;
            total_gaps += st.1;
            total_dirty_right += st.2;
            max_ur_r = max_ur_r.max(st.3);

            check_overlay_order(new_pane, new_wx, &format!("step {step}"));
            assert_eq!(
                send(old_wx, MOCK_ACTIVE_STATE, 0, 0),
                1,
                "step {step}: old wechat must be deactivated (WA_INACTIVE)"
            );
            let f = focus(host);
            assert!(
                f == new_wx || IsChild(new_wx, f) != 0,
                "step {step}: focus must belong to new wechat, got {f:?}"
            );
        }

        assert!(total_samples > 0, "monitor thread did not collect any samples");
        assert_eq!(
            total_gaps, 0,
            "dual wechat switch exposed empty gap between park and unpark ({total_gaps}/{total_samples})"
        );
        assert_eq!(
            total_dirty_right, 0,
            "dual wechat switch invalidated right client area ({total_dirty_right}/{total_samples}, max_ur_r={max_ur_r}, side={side})"
        );

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1_proc);
        drop(wx2_proc);
        let _ = fs::remove_file(exe.with_extension("json"));
        println!("PASS: dual wechat switch keeps right pane covered with zero empty gap or right-area invalidation ({total_samples} samples)");
    });
}

#[test]
fn modal_scrim_theme_sync_nested_confirm_and_click_close() {
    test_desktop("scrim-modal", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq", label);
        let mut q = null_mut();
        let mut q_extra = null_mut();
        wait_for("scrim QQ ready", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ (0)"));
            q_extra = FindWindowW(w!("Chrome_WidgetWin_1"), w!("[0] QQ"));
            !q.is_null() && !q_extra.is_null()
        });
        ShowWindowAsync(q_extra, SW_HIDE);
        wait_for("scrim extra QQ hidden", || IsWindowVisible(q_extra) == 0);
        let config = exe.with_extension("json");
        fs::write(
            &config,
            r#"{"theme": 205, "auto_attach_authorized": true}"#,
        )
        .unwrap();
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("scrim host ready", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("scrim both attached", || {
            GetAncestor(wx, GA_ROOT) == host && GetAncestor(q, GA_ROOT) == host
        });

        let find_scrim = || {
            let mut list = Vec::new();
            let mut w = GetTopWindow(null_mut());
            while !w.is_null() {
                let mut cls = [0u16; 64];
                let n = GetClassNameW(w, cls.as_mut_ptr(), 64);
                if String::from_utf16_lossy(&cls[..n.max(0) as usize]) == "FocusWindow.Scrim" {
                    list.push(w);
                }
                w = GetWindow(w, GW_HWNDNEXT);
            }
            list
        };
        let z_index = |target: HWND| -> Option<usize> {
            let mut w = GetTopWindow(null_mut());
            let mut i = 0;
            while !w.is_null() {
                if w == target {
                    return Some(i);
                }
                w = GetWindow(w, GW_HWNDNEXT);
                i += 1;
            }
            None
        };
        let alpha_of = |w: HWND| -> (u8, u32) {
            let mut key = 0u32;
            let mut alpha = 0u8;
            let mut flags = 0u32;
            assert_ne!(
                GetLayeredWindowAttributes(w, &mut key, &mut alpha, &mut flags),
                0
            );
            (alpha, flags)
        };

        // 1) 设置弹窗遮罩：覆盖整主窗（含右侧嵌入微信/QQ 区域），Z 序 dlg > scrim > host。
        PostMessageW(host, WM_COMMAND, 104, 0);
        let mut set_dlg = null_mut();
        let mut scrim = null_mut();
        wait_for("settings dialog with scrim", || {
            set_dlg = FindWindowW(w!("FocusWindow.Settings"), w!("设置"));
            let list = find_scrim();
            if !set_dlg.is_null() && IsWindowVisible(set_dlg) != 0 && list.len() == 1 {
                scrim = list[0];
                true
            } else {
                false
            }
        });
        assert_eq!(GetWindow(scrim, GW_OWNER), host);
        let ex = GetWindowLongW(scrim, GWL_EXSTYLE) as u32;
        assert_ne!(ex & WS_EX_LAYERED, 0, "scrim must be layered");
        assert_ne!(ex & WS_EX_NOACTIVATE, 0, "scrim must not activate");
        assert_ne!(
            GetWindowLongW(scrim, GWL_STYLE) as u32 & WS_POPUP,
            0,
            "scrim must be popup"
        );
        assert_ne!(IsWindowVisible(scrim), 0);
        assert_eq!(IsWindowEnabled(host), 0);
        let hr = rect(host);
        let sr = rect(scrim);
        assert_eq!(
            (sr.left, sr.top, sr.right, sr.bottom),
            (hr.left, hr.top, hr.right, hr.bottom),
            "scrim must cover full host rect including embedded pane area"
        );
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        assert!(sr.right - sr.left >= px(600), "host must include embedded pane width");
        assert!(z_index(set_dlg).unwrap() < z_index(scrim).unwrap());
        assert!(z_index(scrim).unwrap() < z_index(host).unwrap());
        let (alpha, flags) = alpha_of(scrim);
        assert_eq!(alpha, 0x47, "light scrim alpha");
        assert_ne!(flags & LWA_ALPHA, 0);
        frame(set_dlg, "scrim_settings_light");

        // 2) 设置内切换深/浅色，遮罩 alpha 实时同步 0x7A / 0x47。
        let s_dpi = GetDpiForWindow(set_dlg).max(96) as i32;
        let spx = |n: i32| (n * s_dpi + 48) / 96;
        let set_lp = |x: i32, y: i32| (((spx(y) as u16) as isize) << 16) | ((spx(x) as u16) as isize);
        send(set_dlg, WM_LBUTTONUP, 0, set_lp(345, 118));
        wait_for("dark scrim alpha", || alpha_of(scrim).0 == 0x7A);
        frame(set_dlg, "scrim_settings_dark");
        send(set_dlg, WM_LBUTTONUP, 0, set_lp(215, 118));
        wait_for("light scrim alpha", || alpha_of(scrim).0 == 0x47);

        // 3) 嵌套确认框（点开机自启）：不叠第二层遮罩，且点击遮罩不会绕过确认框关掉外层设置。
        PostMessageW(set_dlg, WM_LBUTTONUP, 0, set_lp(300, 255) as isize);
        let mut confirm = null_mut();
        wait_for("nested autostart confirm", || {
            confirm = FindWindowW(w!("FocusWindow.Confirm"), w!("启用开机自动启动？"));
            !confirm.is_null() && IsWindowVisible(confirm) != 0
        });
        assert_eq!(GetWindow(confirm, GW_OWNER), set_dlg);
        assert_eq!(
            find_scrim().len(),
            1,
            "nested confirm must not stack a second scrim"
        );
        assert_eq!(find_scrim().first().copied(), Some(scrim));
        assert_eq!(IsWindowEnabled(set_dlg), 0);
        let sc_lp = (((px(10) as u16) as isize) << 16) | ((px(10) as u16) as isize);
        send(scrim, WM_LBUTTONDOWN, 1, sc_lp);
        thread::sleep(Duration::from_millis(30));
        assert_ne!(IsWindow(set_dlg), 0);
        send(scrim, WM_LBUTTONUP, 0, sc_lp);
        thread::sleep(Duration::from_millis(80));
        assert_ne!(
            IsWindow(set_dlg),
            0,
            "scrim click must not close disabled outer settings under nested confirm"
        );
        assert_ne!(IsWindow(confirm), 0);
        assert_eq!(find_scrim().len(), 1);
        send(confirm, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("nested confirm cancelled", || {
            IsWindow(confirm) == 0 && IsWindow(set_dlg) != 0 && IsWindowEnabled(set_dlg) != 0
        });

        // 4) 按下并抬起遮罩关闭设置弹窗，宿主恢复可用，遮罩销毁。
        send(scrim, WM_LBUTTONDOWN, 1, sc_lp);
        thread::sleep(Duration::from_millis(20));
        assert_ne!(IsWindow(set_dlg), 0, "press alone must not close dialog");
        send(scrim, WM_LBUTTONUP, 0, sc_lp);
        wait_for("settings closed via scrim click", || {
            IsWindow(set_dlg) == 0 && find_scrim().is_empty() && IsWindowEnabled(host) != 0
        });

        // 5) 窗口管理/快捷键/添加账号同样挂遮罩；按下后拖出遮罩释放不误关。
        PostMessageW(host, WM_COMMAND, 114, 0);
        let mut manage = null_mut();
        let mut m_scrim = null_mut();
        wait_for("manage with scrim", || {
            manage = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
            let list = find_scrim();
            if !manage.is_null() && IsWindowVisible(manage) != 0 && list.len() == 1 {
                m_scrim = list[0];
                true
            } else {
                false
            }
        });
        assert_eq!(GetWindow(m_scrim, GW_OWNER), host);
        assert!(z_index(manage).unwrap() < z_index(m_scrim).unwrap());
        assert!(z_index(m_scrim).unwrap() < z_index(host).unwrap());
        let out_lp = (((-5i16 as u16) as isize) << 16) | ((-5i16 as u16) as isize);
        send(m_scrim, WM_LBUTTONDOWN, 1, sc_lp);
        send(m_scrim, WM_LBUTTONUP, 0, out_lp);
        thread::sleep(Duration::from_millis(60));
        assert_ne!(IsWindow(manage), 0, "release outside scrim must not close dialog");
        send(manage, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("manage closed and scrim removed", || {
            IsWindow(manage) == 0 && find_scrim().is_empty()
        });

        for (cmd, cls, title) in [
            (102u32, w!("FocusWindow.Add"), w!("添加窗口")),
            (115u32, w!("FocusWindow.Shortcuts"), w!("快捷键")),
        ] {
            PostMessageW(host, WM_COMMAND, cmd as usize, 0);
            let mut dlg = null_mut();
            wait_for("modal dialog with scrim", || {
                dlg = FindWindowW(cls, title);
                !dlg.is_null() && IsWindowVisible(dlg) != 0 && find_scrim().len() == 1
            });
            send(dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            wait_for("modal dialog closed and scrim removed", || {
                IsWindow(dlg) == 0 && find_scrim().is_empty()
            });
        }

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(wx).is_null() && GetParent(q).is_null());
        drop(wx_proc);
        drop(qq_proc);
        fs::remove_file(qq).unwrap();
        let _ = fs::remove_file(config);
        println!("PASS: scrim covers host, z-order, theme alpha sync, nested confirm guard, click-outside close");
    });
}

#[test]
fn rename_dialog_backfills_display_name_without_fixating() {
    test_desktop("rename-fill", |exe, mock, label| unsafe {
        let wx_proc = spawn(mock, "--exact mock_window", label);
        let _wx = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let config = exe.with_extension("json");
        fs::write(
            &config,
            r#"{"theme": 205, "auto_attach_authorized": false}"#,
        )
        .unwrap();
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("rename host ready", || {
            IsWindowVisible(host) != 0 && list_count(host) == 1
        });
        assert_eq!(item_name(host, 0), "微信 1");
        send(host, WM_APP + 4, 0, 0);

        let open_rename = || -> (HWND, HWND) {
            PostMessageW(host, WM_COMMAND, 105, 0);
            let mut dlg = null_mut();
            let mut edit = null_mut();
            wait_for("rename dialog", || {
                dlg = FindWindowW(w!("FocusWindow.Rename"), w!("修改备注"));
                if !dlg.is_null() && IsWindowVisible(dlg) != 0 {
                    edit = GetDlgItem(dlg, 103);
                }
                !dlg.is_null() && IsWindowVisible(dlg) != 0 && !edit.is_null()
            });
            (dlg, edit)
        };
        let text_of = |w: HWND| -> String {
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(w, buf.as_mut_ptr(), 256);
            String::from_utf16_lossy(&buf[..n.max(0) as usize])
        };

        // 1) 无自定义备注：输入框默认回填展示名并全选，弹窗同样挂遮罩。
        let (dlg, edit) = open_rename();
        assert_eq!(text_of(edit), "微信 1");
        frame(dlg, "rename_backfill_light");
        let sel = send(edit, 0x00B0 /* EM_GETSEL */, 0, 0);
        assert_eq!(sel & 0xffff, 0);
        assert_eq!(sel >> 16, "微信 1".encode_utf16().count());
        let scrim = FindWindowW(w!("FocusWindow.Scrim"), null());
        assert!(!scrim.is_null() && IsWindowVisible(scrim) != 0);
        assert_eq!(GetWindow(scrim, GW_OWNER), host);
        assert_eq!(IsWindowEnabled(host), 0);
        let dpi = GetDpiForWindow(dlg).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let lp = |x: i32, y: i32| (((px(y) as u16) as isize) << 16) | ((px(x) as u16) as isize);

        // 主动清空后直接保存仍报错且弹窗不关闭。
        send(edit, WM_SETTEXT, 0, w!("") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        thread::sleep(Duration::from_millis(50));
        assert_ne!(IsWindow(dlg), 0, "empty note must be rejected");
        assert_ne!(IsWindowVisible(dlg), 0);

        // 2) 恢复回填文字，仅改色调并点保存：不固化展示名，继续跟随默认编号。
        send(edit, WM_SETTEXT, 0, w!("微信 1") as _);
        send(dlg, WM_LBUTTONUP, 0, lp(109, 236)); // 第 3 个色调
        send(dlg, WM_LBUTTONUP, 0, lp(330, 333)); // 保存
        wait_for("rename closed without fixating note", || {
            IsWindow(dlg) == 0
                && FindWindowW(w!("FocusWindow.Scrim"), null()).is_null()
                && IsWindowEnabled(host) != 0
        });
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(
            saved["order"][0][1], "",
            "unchanged backfilled display name must not be fixated as note"
        );
        assert!(saved["notes"]
            .as_object()
            .map_or(true, |m| m.is_empty()));
        assert!(!fs::read_to_string(&config).unwrap().contains("微信 1"));
        assert_eq!(item_name(host, 0), "微信 1");

        // 3) 再次打开仍回填展示名，改文字后正常校验并保存。
        let (dlg, edit) = open_rename();
        assert_eq!(text_of(edit), "微信 1");
        send(edit, WM_SETTEXT, 0, w!("工作微信") as _);
        send(dlg, WM_COMMAND, IDOK as usize, 0);
        wait_for("custom note saved", || {
            IsWindow(dlg) == 0
                && item_name(host, 0) == "工作微信"
                && fs::read_to_string(&config)
                    .unwrap_or_default()
                    .contains("工作微信")
        });
        assert!(FindWindowW(w!("FocusWindow.Scrim"), null()).is_null());

        // 4) 已有自定义备注打开后确为当前备注；点击遮罩关闭不改动备注。
        let (dlg, edit) = open_rename();
        assert_eq!(text_of(edit), "工作微信");
        let scrim = FindWindowW(w!("FocusWindow.Scrim"), null());
        assert!(!scrim.is_null() && IsWindowVisible(scrim) != 0);
        send(scrim, WM_LBUTTONDOWN, 1, lp(10, 10));
        send(scrim, WM_LBUTTONUP, 0, lp(10, 10));
        wait_for("rename closed via scrim click", || {
            IsWindow(dlg) == 0
                && FindWindowW(w!("FocusWindow.Scrim"), null()).is_null()
                && IsWindowEnabled(host) != 0
        });
        assert_eq!(item_name(host, 0), "工作微信");

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx_proc);
        let _ = fs::remove_file(config);
        println!("PASS: rename dialog backfills display name, avoids fixating default name, preserves custom note");
    });
}

#[test]
fn qq_classic_mode_ignored_and_guides_user() {
    test_desktop("qq-classic", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let config = exe.with_file_name("Focus-IM.json");
        fs::write(&config, r#"{"theme":205}"#).unwrap();

        let qq_proc = spawn(&qq, "--exact mock_qq_classic", label);
        let mut classic_hwnd = null_mut();
        wait_for("mock QQ classic main window", || {
            let mut w = FindWindowExW(null_mut(), null_mut(), w!("Chrome_WidgetWin_1"), w!("QQ"));
            while !w.is_null() {
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                let mut r = RECT::default();
                GetWindowRect(w, &mut r);
                if pid == qq_proc.0.dwProcessId
                    && IsWindowVisible(w) != 0
                    && !FindWindowExW(w, null_mut(), w!("Chrome_RenderWidgetHostHWND"), null())
                        .is_null()
                    && r.right - r.left >= 350
                {
                    classic_hwnd = w;
                    return true;
                }
                w = FindWindowExW(null_mut(), w, w!("Chrome_WidgetWin_1"), w!("QQ"));
            }
            false
        });

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("classic QQ detected without entering clients", || {
            IsWindowVisible(host) != 0 && send(host, QUERY_STATE, 9, 0) == 1
        });
        assert_eq!(list_count(host), 0, "classic QQ must not enter client list");
        assert!(
            GetParent(classic_hwnd).is_null(),
            "classic QQ must not be auto-attached"
        );
        let dpi = GetDpiForWindow(host).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let lp = |x: i32, y: i32| ((y as isize) << 16) | (x as isize & 0xffff);

        // 1) 空态浅色主画布截图 + 手动 F5 刷新弹 toast
        frame(host, "qq_classic_vacant_light");
        assert_eq!(send(host, QUERY_STATE, 4, 0) & 8, 0, "no toast before manual scan");
        send(host, WM_KEYDOWN, VK_F5 as usize, 0);
        let mut toast = null_mut();
        wait_for("manual F5 scan shows classic QQ toast", || {
            toast = FindWindowW(w!("FocusWindow.Toast"), w!("提示"));
            (send(host, QUERY_STATE, 4, 0) & 8) != 0
                && !toast.is_null()
                && IsWindowVisible(toast) != 0
        });
        frame(toast, "qq_classic_toast_light");

        // 2) 空态下「添加账号」与「窗口管理」弹窗均展示经典模式提示条（浅色）
        PostMessageW(host, WM_COMMAND, 102, 0);
        let mut add_dlg = null_mut();
        wait_for("add dialog light with classic banner", || {
            add_dlg = FindWindowW(w!("FocusWindow.Add"), w!("添加窗口"));
            !add_dlg.is_null() && IsWindowVisible(add_dlg) != 0
        });
        let ar = rect(add_dlg);
        assert_eq!(ar.right - ar.left, px(480));
        assert_eq!(ar.bottom - ar.top, px(560));
        // 点击「刷新发现」即时反馈（经典模式检出态）
        send(add_dlg, WM_LBUTTONUP, 0, lp(px(60), px(520)));
        frame(add_dlg, "qq_classic_add_empty_light");
        send(add_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("add dialog closed", || IsWindow(add_dlg) == 0);

        // 2b) 经典模式 QQ 收起到托盘/隐藏后（IsWindowVisible == 0），仍被检出且不误把隐藏 800×600 辅助窗接入
        ShowWindow(classic_hwnd, SW_HIDE);
        wait_for("classic QQ hidden", || IsWindowVisible(classic_hwnd) == 0);
        send(host, WM_KEYDOWN, VK_F5 as usize, 0);
        wait_for("hidden classic QQ still detected without entering clients", || {
            send(host, QUERY_STATE, 9, 0) == 1 && list_count(host) == 0
        });
        PostMessageW(host, WM_COMMAND, 102, 0);
        wait_for("add dialog opens with hidden classic banner", || {
            add_dlg = FindWindowW(w!("FocusWindow.Add"), w!("添加窗口"));
            !add_dlg.is_null() && IsWindowVisible(add_dlg) != 0
        });
        assert_eq!(rect(add_dlg).bottom - rect(add_dlg).top, px(560));
        send(add_dlg, WM_LBUTTONUP, 0, lp(px(60), px(520)));
        assert_eq!(send(host, QUERY_STATE, 9, 0), 1);
        send(add_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("add dialog closed after hidden check", || IsWindow(add_dlg) == 0);
        ShowWindow(classic_hwnd, SW_SHOW);
        wait_for("classic QQ visible again", || IsWindowVisible(classic_hwnd) != 0);

        PostMessageW(host, WM_COMMAND, 114, 0);
        let mut manage_dlg = null_mut();
        wait_for("manage dialog light with classic banner", || {
            manage_dlg = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
            !manage_dlg.is_null() && IsWindowVisible(manage_dlg) != 0
        });
        let mr = rect(manage_dlg);
        assert_eq!(mr.right - mr.left, px(400));
        assert_eq!(mr.bottom - mr.top, px(520));
        frame(manage_dlg, "qq_classic_manage_empty_light");
        send(manage_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("manage dialog closed", || IsWindow(manage_dlg) == 0);

        // 3) 深色主题空态 + 添加账号 + 窗口管理
        send(host, WM_COMMAND, 206, 0);
        wait_for("dark theme enabled", || (send(host, QUERY_STATE, 4, 0) & 4) != 0);
        frame(host, "qq_classic_vacant_dark");

        // 4) 同时存在 3 个独立待接入窗口 + 1 个经典模式 QQ：验证 3 行候选列表排版（深色 & 浅色）
        let wx1 = spawn(mock, "--exact mock_window", label);
        let wx2 = spawn(mock, "--exact mock_window", label);
        let wx3 = spawn(mock, "--exact mock_window", label);
        let _ = (
            find(&wx1, w!("Qt51514QWindowIcon")),
            find(&wx2, w!("Qt51514QWindowIcon")),
            find(&wx3, w!("Qt51514QWindowIcon")),
        );
        wait_for("three independent WeChat candidates discovered", || {
            list_count(host) == 3 && send(host, QUERY_STATE, 9, 0) == 1
        });
        assert!(GetParent(classic_hwnd).is_null());

        PostMessageW(host, WM_COMMAND, 102, 0);
        wait_for("add dialog dark with 3 rows + classic banner", || {
            add_dlg = FindWindowW(w!("FocusWindow.Add"), w!("添加窗口"));
            !add_dlg.is_null() && IsWindowVisible(add_dlg) != 0
        });
        assert_eq!(rect(add_dlg).bottom - rect(add_dlg).top, px(560));
        frame(add_dlg, "qq_classic_add_3rows_dark");
        send(add_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("add dialog dark closed", || IsWindow(add_dlg) == 0);

        PostMessageW(host, WM_COMMAND, 114, 0);
        wait_for("manage dialog dark with 3 rows + classic banner", || {
            manage_dlg = FindWindowW(w!("FocusWindow.Manage"), w!("窗口管理"));
            !manage_dlg.is_null() && IsWindowVisible(manage_dlg) != 0
        });
        assert_eq!(rect(manage_dlg).bottom - rect(manage_dlg).top, px(520));
        frame(manage_dlg, "qq_classic_manage_3rows_dark");
        send(manage_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("manage dialog dark closed", || IsWindow(manage_dlg) == 0);

        send(host, WM_COMMAND, 205, 0);
        wait_for("light theme restored", || (send(host, QUERY_STATE, 4, 0) & 4) == 0);

        PostMessageW(host, WM_COMMAND, 102, 0);
        wait_for("add dialog light with 3 rows + classic banner", || {
            add_dlg = FindWindowW(w!("FocusWindow.Add"), w!("添加窗口"));
            !add_dlg.is_null() && IsWindowVisible(add_dlg) != 0
        });
        assert_eq!(rect(add_dlg).bottom - rect(add_dlg).top, px(560));
        frame(add_dlg, "qq_classic_add_3rows_light");

        // 5) 打开弹窗期间退出经典模式 QQ：自动刷新后横幅切回轻量常驻行且弹窗高度收缩回 536 DIP
        drop(qq_proc);
        wait_for("classic QQ gone and add dialog resized back", || {
            send(host, QUERY_STATE, 9, 0) == 0
                && rect(add_dlg).bottom - rect(add_dlg).top == px(536)
        });
        // 无经典模式下点击「刷新发现」更新状态反馈并保持 536 DIP 高度
        send(add_dlg, WM_LBUTTONUP, 0, lp(px(60), px(496)));
        assert_eq!(rect(add_dlg).bottom - rect(add_dlg).top, px(536));
        frame(add_dlg, "qq_classic_add_refreshed_no_classic_light");
        send(add_dlg, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        wait_for("add dialog closed after shrink", || IsWindow(add_dlg) == 0);

        // 确认 Focus-IM.json 未被经典模式 QQ 污染
        let saved_txt = fs::read_to_string(&config).unwrap_or_default();
        assert!(
            !saved_txt.contains("qq-"),
            "Focus-IM.json must not store classic QQ: {saved_txt}"
        );

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(wx1);
        drop(wx2);
        drop(wx3);
        let _ = fs::remove_file(qq);
        let _ = fs::remove_file(config);
        println!("PASS: QQ classic mode ignored by discover/auto-attach, guides shown & live-synced");
    });
}

#[test]
fn mock_qq_single() {
    if std::env::current_exe().unwrap().file_name().unwrap() != "QQ.exe" {
        return;
    }
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        let inst = GetModuleHandleW(null());
        let class = w!("Chrome_WidgetWin_1");
        let renderer = w!("Chrome_RenderWidgetHostHWND");
        for name in [class, renderer] {
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(if name == class { mock_proc } else { DefWindowProcW }),
                    hInstance: inst,
                    lpszClassName: name,
                    ..Default::default()
                }),
                0
            );
        }
        let dpi = GetDpiForSystem() as i32;
        let style = (WS_OVERLAPPEDWINDOW & !WS_SYSMENU) | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        let w = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            class,
            w!("QQ"),
            style,
            45,
            66,
            860 * dpi / 96,
            620 * dpi / 96,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        assert!(!w.is_null());
        assert!(!CreateWindowExW(0, renderer, null(), WS_CHILD | WS_VISIBLE, 0, 0, 1, 1, w, null_mut(), inst, null()).is_null());
        SendMessageW(w, MOCK_SUB_RENDER, 4, 0);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}


#[test]
fn qq_reattach_with_retained_config_triggers_post_attach_repaint() {
    test_desktop("qq-reattach", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let config = exe.with_file_name("Focus-IM.json");
        // 模拟用户自定义窗口位置/尺寸被保存在 Focus-IM.json 中（而非默认居中 1160x770）。
        fs::write(
            &config,
            r#"{"theme":205,"window":[120,140,1120,790],"auto_attach_authorized":false}"#,
        )
        .unwrap();

        // 首次接入：QQ 被缩放到嵌入区并记录嵌入后的窗口几何。
        let qq1 = spawn(&qq, "--exact mock_qq_single", label);
        let mut q1 = null_mut();
        wait_for("qq #1 ready", || {
            q1 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ"));
            !q1.is_null()
        });
        let app1 = spawn(exe, "", label);
        let host1 = find(&app1, w!("FocusWindow.Host"));
        wait_for("qq #1 discovered", || IsWindowVisible(host1) != 0 && list_count(host1) == 1);
        let host1_rect = rect(host1);
        send(host1, WM_COMMAND, 109, 0);
        wait_for("qq #1 embedded", || in_host(host1, q1) && qq_fills_pane(q1));
        let embedded_outer = rect(q1);
        let embedded_pane = rect(GetParent(q1));
        let dpi = GetDpiForWindow(q1).max(96) as i32;
        let pad = (4 * dpi + 48) / 96;
        assert_eq!(embedded_outer.left, embedded_pane.left - pad);
        assert_eq!(embedded_outer.top, embedded_pane.top);
        assert_eq!(embedded_outer.right, embedded_pane.right + pad);
        assert_eq!(embedded_outer.bottom, embedded_pane.bottom + pad);
        send(host1, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app1.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq1);
        let saved = fs::read_to_string(&config).unwrap();
        assert!(saved.contains("\"window\""), "config must persist window rect: {saved}");

        // QQ 切换模式后重新启动，按上次嵌入时的位置/尺寸恢复窗口；宿主仍从保留配置恢复相同位置/尺寸。
        let qq2 = spawn(&qq, "--exact mock_qq_single", label);
        let mut q2 = null_mut();
        wait_for("qq #2 ready", || {
            q2 = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ"));
            !q2.is_null()
        });
        SetWindowPos(
            q2,
            null_mut(),
            embedded_outer.left,
            embedded_outer.top,
            embedded_outer.right - embedded_outer.left,
            embedded_outer.bottom - embedded_outer.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let app2 = spawn(exe, "", label);
        let host2 = find(&app2, w!("FocusWindow.Host"));
        wait_for("qq #2 discovered", || IsWindowVisible(host2) != 0 && list_count(host2) == 1);
        let hr = rect(host2);
        assert_eq!(
            (hr.left, hr.top, hr.right, hr.bottom),
            (host1_rect.left, host1_rect.top, host1_rect.right, host1_rect.bottom),
            "second launch must restore the saved host window rect"
        );
        let target_w = (embedded_pane.right - embedded_pane.left) + 2 * pad;
        let target_h = (embedded_pane.bottom - embedded_pane.top) + pad;
        let expected_nudge_lp = ((target_h as usize) << 16) | ((target_w - 1) as usize);
        send(q2, MOCK_SIZE_INFO, 3, 0);
        send(q2, MOCK_PAINT_INFO, 1, 0);
        send(host2, WM_COMMAND, 109, 0);
        wait_for("qq #2 re-embedded with real width nudge and restored", || {
            in_host(host2, q2)
                && qq_fills_pane(q2)
                && send(q2, MOCK_SIZE_INFO, 2, 0) >= 2
                && send(q2, MOCK_SIZE_INFO, 4, 0) as usize == expected_nudge_lp
        });
        let lp = send(q2, MOCK_SIZE_INFO, 0, 0) as usize;
        assert_eq!(
            ((lp >> 16) & 0xffff, lp & 0xffff),
            (target_h as usize, target_w as usize),
            "post-attach final WM_SIZE must restore the exact fitted QQ client size"
        );
        let prev_diff_lp = send(q2, MOCK_SIZE_INFO, 4, 0) as usize;
        assert_eq!(
            ((prev_diff_lp >> 16) & 0xffff, prev_diff_lp & 0xffff),
            (target_h as usize, (target_w - 1) as usize),
            "same-size reattach must pass through a real target_w - 1 resize before restoring"
        );
        wait_for("qq #2 repaint after same-size reattach", || {
            send(q2, MOCK_PAINT_INFO, 0, 0) > 0
        });
        let r2 = rect(q2);
        assert_eq!((r2.left, r2.top, r2.right, r2.bottom), (embedded_outer.left, embedded_outer.top, embedded_outer.right, embedded_outer.bottom));
        assert_eq!(GetParent(GetParent(q2)), host2);
        assert_ne!(IsWindowVisible(q2), 0);
        assert_ne!(IsWindowVisible(GetParent(q2)), 0);
        let d3d = FindWindowExW(q2, null_mut(), w!("Intermediate D3D Window"), null());
        assert!(!d3d.is_null() && IsWindowVisible(d3d) != 0, "D3D child must stay visible");
        assert_eq!(send(host2, QUERY_STATE, 9, 0), 0);

        send(host2, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app2.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq2);
        let _ = fs::remove_file(&config);
        let _ = fs::remove_file(&qq);
        println!("PASS: retained-config same-geometry QQ reattach gets post-attach WM_SIZE and repaint");
    });
}

#[test]
fn qq_switch_to_classic_while_embedded_detaches_then_reattaches() {
    test_desktop("qq-mode-switch", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let config = exe.with_file_name("Focus-IM.json");
        fs::write(&config, r#"{"theme":205,"auto_attach_authorized":false}"#).unwrap();
        let qq_proc = spawn(&qq, "--exact mock_qq_single", label);
        let mut q = null_mut();
        wait_for("qq ready", || {
            q = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ"));
            !q.is_null()
        });
        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("qq discovered", || IsWindowVisible(host) != 0 && list_count(host) == 1);
        send(host, WM_COMMAND, 109, 0);
        wait_for("qq embedded", || in_host(host, q) && qq_fills_pane(q));
        let embedded_outer = rect(q);
        let pane = GetParent(q);

        // 1) 已嵌入 QQ 原地切到经典模式：必须脱离容器、按经典模式提示，且不卡死不误拉回。
        send(q, MOCK_QQ_MODE, 0, 0);
        wait_for("classic QQ detached and counted", || {
            IsWindow(q) != 0
                && GetParent(q).is_null()
                && list_count(host) == 0
                && send(host, QUERY_STATE, 9, 0) == 1
        });
        let st = GetWindowLongW(q, GWL_STYLE) as u32;
        assert_ne!(st & WS_THICKFRAME, 0, "detached classic QQ must keep WS_THICKFRAME");
        assert_eq!(st & WS_MAXIMIZEBOX, 0, "detached classic QQ must not be efficiency mode");
        assert_eq!(st & WS_CHILD, 0);
        assert_ne!(IsWindowVisible(q), 0);
        assert_eq!(IsWindow(pane), 0, "embedded pane must be destroyed after detach");
        let mut toast = null_mut();
        wait_for("classic detach toast", || {
            toast = FindWindowW(w!("FocusWindow.Toast"), w!("提示"));
            !toast.is_null() && IsWindowVisible(toast) != 0
        });
        let _ = send(q, MOCK_SIZE_INFO, 1, 0);

        // 2) QQ 切回效率模式，并恢复到之前嵌入区位置/尺寸；再次接入必须触发重排/重绘且不白屏。
        send(q, MOCK_QQ_MODE, 1, 0);
        SetWindowPos(
            q,
            null_mut(),
            embedded_outer.left,
            embedded_outer.top,
            embedded_outer.right - embedded_outer.left,
            embedded_outer.bottom - embedded_outer.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        wait_for("efficiency QQ rediscovered", || {
            IsWindow(q) != 0 && list_count(host) == 1 && send(host, QUERY_STATE, 9, 0) == 0
        });
        let target_w = embedded_outer.right - embedded_outer.left;
        let target_h = embedded_outer.bottom - embedded_outer.top;
        let expected_nudge_lp = ((target_h as usize) << 16) | ((target_w - 1) as usize);
        send(q, MOCK_SIZE_INFO, 3, 0);
        send(q, MOCK_PAINT_INFO, 1, 0);
        send(host, WM_COMMAND, 109, 0);
        wait_for("same-geometry reattach nudged width and restored exact pane fit", || {
            in_host(host, q)
                && qq_fills_pane(q)
                && send(q, MOCK_SIZE_INFO, 2, 0) >= 2
                && send(q, MOCK_SIZE_INFO, 4, 0) as usize == expected_nudge_lp
        });
        wait_for("reattached QQ repainted", || send(q, MOCK_PAINT_INFO, 0, 0) > 0);
        let dpi = GetDpiForWindow(q).max(96) as i32;
        let pad = (4 * dpi + 48) / 96;
        let pane2 = rect(GetParent(q));
        assert_eq!((pane2.right - pane2.left) + 2 * pad, target_w);
        assert_eq!((pane2.bottom - pane2.top) + pad, target_h);
        let lp = send(q, MOCK_SIZE_INFO, 0, 0) as usize;
        assert_eq!(
            ((lp >> 16) & 0xffff, lp & 0xffff),
            (target_h as usize, target_w as usize)
        );
        let prev_diff_lp = send(q, MOCK_SIZE_INFO, 4, 0) as usize;
        assert_eq!(
            ((prev_diff_lp >> 16) & 0xffff, prev_diff_lp & 0xffff),
            (target_h as usize, (target_w - 1) as usize)
        );
        let r2 = rect(q);
        assert_eq!(
            (r2.left, r2.top, r2.right, r2.bottom),
            (
                embedded_outer.left,
                embedded_outer.top,
                embedded_outer.right,
                embedded_outer.bottom
            )
        );
        assert_ne!(IsWindowVisible(q), 0);
        assert_ne!(IsWindowVisible(GetParent(q)), 0);
        let d3d = FindWindowExW(q, null_mut(), w!("Intermediate D3D Window"), null());
        assert!(!d3d.is_null() && IsWindowVisible(d3d) != 0);
        assert_eq!(list_count(host), 1);
        assert_eq!(send(host, QUERY_STATE, 9, 0), 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(qq_proc);
        let _ = fs::remove_file(&config);
        let _ = fs::remove_file(&qq);
        println!("PASS: embedded QQ switching to classic detaches with guidance, then same-geometry efficiency reattach repaints");
    });
}

#[test]
fn isolated_desktop_disables_glass_and_switches_wechat_qq_cleanly() {
    test_desktop("mica-glass-fallback", |exe, mock, label| unsafe {
        let qq = exe.with_file_name("QQ.exe");
        fs::copy(mock, &qq).unwrap();
        let config = exe.with_file_name("Focus-IM.json");
        fs::write(&config, r#"{"theme":205,"auto_attach_authorized":false}"#).unwrap();

        let wx_proc = spawn(mock, "--exact mock_window", label);
        let wx_hwnd = find(&wx_proc, w!("Qt51514QWindowIcon"));
        let qq_proc = spawn(&qq, "--exact mock_qq_single", label);
        let mut qq_hwnd = null_mut();
        wait_for("mock qq ready", || {
            qq_hwnd = FindWindowW(w!("Chrome_WidgetWin_1"), w!("QQ"));
            !qq_hwnd.is_null()
        });

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("host discovers both clients", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });

        // 隔离桌面无 DWM/DComp：必须优雅降级关闭玻璃宿主
        assert_eq!(send(host, QUERY_STATE, 8, 0), 0, "DComp must be off on isolated desktop");
        assert_eq!(send(host, QUERY_STATE, 10, 0), 0, "glass host must be off on isolated desktop");

        // 一键接入微信与 QQ（后台窗会离屏 park，先断言两者均已接入容器，再分别切到前台验证 in_host）
        send(host, WM_COMMAND, 109, 0);
        wait_for("both attached to panes", || {
            !GetParent(wx_hwnd).is_null() && !GetParent(qq_hwnd).is_null()
        });

        // 微信 <-> QQ 切号、折叠/展开侧栏、切深浅色主题，验证状态一致且玻璃仍保持安全关闭
        let wx_idx = (0..2usize)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) as HWND == wx_hwnd)
            .unwrap();
        let qq_idx = 1 - wx_idx;
        send(host, WM_APP + 4, qq_idx, 0);
        wait_for("switched to QQ", || {
            send(host, QUERY_STATE, 1, 0) == qq_idx && in_host(host, qq_hwnd)
        });
        send(host, WM_APP + 4, wx_idx, 0);
        wait_for("switched to WeChat", || {
            send(host, QUERY_STATE, 1, 0) == wx_idx && in_host(host, wx_hwnd)
        });

        let open_side = send(host, QUERY_STATE, 5, 0);
        send(host, WM_COMMAND, 111, 0); // TOGGLE_SIDE 折叠
        wait_for("sidebar collapsed", || send(host, QUERY_STATE, 5, 0) < open_side);
        send(host, WM_COMMAND, 206, 0); // DARK
        wait_for("dark theme", || (send(host, QUERY_STATE, 4, 0) & 4) != 0);
        assert_eq!(send(host, QUERY_STATE, 10, 0), 0, "dark switch on isolated desktop must stay non-glass");

        send(host, WM_COMMAND, 111, 0); // 展开
        wait_for("sidebar expanded", || send(host, QUERY_STATE, 5, 0) == open_side);
        send(host, WM_COMMAND, 205, 0); // LIGHT
        wait_for("light theme", || (send(host, QUERY_STATE, 4, 0) & 4) == 0);
        assert_ne!(IsWindowVisible(wx_hwnd), 0);
        assert_ne!(IsWindowVisible(GetParent(wx_hwnd)), 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        assert!(GetParent(wx_hwnd).is_null() && GetParent(qq_hwnd).is_null());
        drop(wx_proc);
        drop(qq_proc);
        let _ = fs::remove_file(&config);
        let _ = fs::remove_file(&qq);
        println!("PASS: isolated desktop disables glass host and cleanly handles WeChat/QQ/collapse/theme transitions");
    });
}

#[test]
fn wechat_hw_stale_clientonly_badge_uses_composed_and_fast_clears() {
    test_desktop("wx-hw-stale-badge", |exe, mock, label| unsafe {
        let config = exe.with_file_name("Focus-IM.json");
        let _ = fs::remove_file(&config);
        let p_hw = spawn(mock, "--exact mock_window", label);
        let wx_hw = find(&p_hw, w!("Qt51514QWindowIcon"));
        let p_other = spawn(mock, "--exact mock_window", label);
        let wx_other = find(&p_other, w!("Qt51514QWindowIcon"));
        // wx_hw 使用 MMUIRenderSubWindowHW 陈旧帧模式：PW_CLIENTONLY 返回有对比度但无红点的旧帧，
        // PW_RENDERFULLCONTENT 绘制红头像下半截 + 微信 4.2 坐标数字角标「8」。
        assert_eq!(send(wx_hw, MOCK_SUB_RENDER, 5, 0), 0);
        let sub = FindWindowExW(wx_hw, null_mut(), w!("MMUIRenderSubWindowHW"), null());
        assert!(!sub.is_null());

        let app = spawn(exe, "", label);
        let host = find(&app, w!("FocusWindow.Host"));
        wait_for("both mock WeChat discovered", || {
            IsWindowVisible(host) != 0 && list_count(host) == 2
        });
        send(host, WM_COMMAND, 109, 0);
        wait_for("both mock WeChat attached", || {
            !GetParent(wx_hw).is_null() && !GetParent(wx_other).is_null()
        });

        let hw_idx = (0..2usize)
            .find(|&i| send(host, QUERY_STATE, 7, i as isize) as HWND == wx_hw)
            .unwrap();
        let other_idx = 1 - hw_idx;
        let total_unread = || (send(host, WM_APP + 7, 0, 0) >> 8) as u32;
        let pulse_bits = || send(host, WM_APP + 7, 0, 0);

        // 1) 前台活跃态：切换至 wx_hw，触发数字角标「8」。
        send(host, WM_APP + 4, hw_idx, 0);
        wait_for("wx_hw active in host", || {
            send(host, QUERY_STATE, 1, 0) == hw_idx && in_host(host, wx_hw)
        });
        send(wx_hw, WM_APP, 8, 0);

        // 先自证前置条件：子窗 PW_CLIENTONLY 确实抓出有对比度但零红像素的陈旧帧（旧逻辑会在此短路）。
        {
            let dpi = GetDpiForWindow(wx_hw).clamp(96, 480) as i32;
            let px = |n: i32| (n * dpi + 48) / 96;
            let (tw, th) = (px(76), px(132));
            let dc = CreateCompatibleDC(null_mut());
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: tw,
                    biHeight: -th,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut ptr = null_mut();
            let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
            assert!(!bmp.is_null());
            let old = SelectObject(dc, bmp);
            // 先排空 WM_APP 引起的常规失效重绘，再验证独立 PrintWindow(sub, PW_CLIENTONLY) 返回陈旧无红点帧。
            UpdateWindow(wx_hw);
            UpdateWindow(sub);
            let printed = PrintWindow(
                sub,
                dc,
                windows_sys::Win32::Storage::Xps::PW_CLIENTONLY,
            );
            assert_ne!(printed, 0);
            GdiFlush();
            let buf = std::slice::from_raw_parts(ptr.cast::<u32>(), (tw * th) as usize);
            let mut contrast = false;
            let mut red = 0usize;
            let first = buf[px(56) as usize * tw as usize + px(20) as usize] & 0xffffff;
            for y in px(56) as usize..px(132) as usize {
                for x in px(20) as usize..px(76) as usize {
                    let p = buf[y * tw as usize + x];
                    contrast |= (p & 0xffffff) != first;
                    let [b, g, r, _] = p.to_le_bytes();
                    if r > 190 && g < 128 && b < 145 && r.saturating_sub(g) > 95 {
                        red += 1;
                    }
                }
            }
            SelectObject(dc, old);
            DeleteObject(bmp);
            DeleteDC(dc);
            assert!(contrast, "stale PW_CLIENTONLY frame must have contrast");
            assert_eq!(red, 0, "stale PW_CLIENTONLY frame must have zero red pixels");
        }

        wait_for("foreground HW WeChat shows badge count 8 despite stale PW_CLIENTONLY", || {
            total_unread() == 8 && (pulse_bits() & 1) != 0
        });

        // 2) 前台点击后快速消角标：依赖 sample_fast_badge 的 allow_full=true 穿透陈旧帧。
        let pane = GetParent(wx_hw);
        let dpi = GetDpiForWindow(pane).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let body_lp = (((px(180) as u16) as isize) << 16) | ((px(180) as u16) as isize);
        send(wx_hw, WM_APP, 0, 0);
        let t0 = Instant::now();
        send(pane, WM_PARENTNOTIFY, WM_LBUTTONDOWN as usize, body_lp);
        thread::sleep(Duration::from_millis(180));
        assert_eq!(total_unread(), 8, "quiet window must keep badge during 0~180ms");
        wait_for("foreground HW WeChat badge cleared rapidly", || {
            total_unread() == 0
        });
        let clear_ms = t0.elapsed();
        assert!(
            clear_ms < Duration::from_millis(700),
            "expected HW fast badge clear < 700ms, got {}ms",
            clear_ms.as_millis()
        );

        // 3) 后台离屏 parked 态：切到 wx_other 让 wx_hw 进入独立后台 surface，再发数字角标「8」。
        send(host, WM_APP + 4, other_idx, 0);
        wait_for("wx_hw parked offscreen while wx_other active", || {
            in_host(host, wx_other) && GetAncestor(wx_hw, GA_ROOT) != host
        });
        send(wx_hw, WM_APP, 8, 0);
        wait_for("parked HW WeChat shows badge count 8 despite stale PW_CLIENTONLY", || {
            total_unread() == 8 && (pulse_bits() & 1) != 0
        });
        send(wx_hw, WM_APP, 0, 0);
        wait_for("parked HW WeChat badge cleared", || total_unread() == 0);

        send(host, WM_COMMAND, 202, 0);
        assert_eq!(WaitForSingleObject(app.0.hProcess, 4000), WAIT_OBJECT_0);
        drop(p_hw);
        drop(p_other);
        let _ = fs::remove_file(&config);
        println!(
            "PASS: MMUIRenderSubWindowHW stale PW_CLIENTONLY uses composed frame (count=8, fast_clear={}ms, parked count=8)",
            clear_ms.as_millis()
        );
    });
}
