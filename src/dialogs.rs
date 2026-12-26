use super::*;
use client::Kind;
use ui::{
    apply_rounded_window, clamp_to_monitor, palette, rect, scale, Canvas, PopoverIcon, F_ACC,
    F_BTN, F_HEAD, F_MENU, F_SUB, F_SUB_C,
};

#[derive(Clone)]
pub struct ManageRow {
    pub id: u64,
    pub kind: Kind,
    // 飞书系品牌（润工作/飞书/Lark），其余平台与 kind.label() 相同。
    pub label: &'static str,
    pub name: String,
    pub pid: u32,
    pub embedded: bool,
    pub failed: Option<String>,
    pub needs_elevation: bool,
    pub account_failure: Option<&'static str>,
    pub account_retryable: bool,
}

#[derive(Clone)]
pub struct SettingsSnap {
    pub theme: usize,
    pub dark: bool,
    pub collapsed: bool,
    pub autostart: bool,
    pub auto_attach: bool,
    pub auto_check_update: bool,
    pub current_version: String,
    pub update: updater::UpdateView,
    pub status: Option<String>,
    pub needs_elevation: bool,
    // 程序当前所在文件夹，以及设置里指定的“下次启动移动到”的文件夹。
    pub program_dir: String,
    pub pending_move: Option<String>,
}

pub enum SettingsAction {
    Refresh,
    SetTheme(usize),
    ToggleSidebar,
    ToggleAutostart,
    ToggleAutoAttach,
    ToggleAutoCheckUpdate,
    CheckUpdate,
    StartUpdate,
    CancelUpdate,
    OpenReleasePage,
    OpenManage,
    OpenShortcuts,
    OpenScenarios,
    ElevateRestart,
    RequestExit,
    RequestExitCloseClients,
    // 打开“程序位置”的选择流程（选文件夹 → 保存并重启 / 下次重启生效 / 取消）；
    // 选择“保存并重启”时由宿主关闭设置弹窗后执行移动。
    MoveProgram,
}

pub enum ManageAction {
    Refresh,
    OpenAdd,
    BackSettings,
    Attach(u64),
    Detach(u64),
    Locate(u64),
    AttachAll(Vec<u64>),
    RetryAccount(Vec<u64>),
}

pub enum AddAction {
    Launch(Kind),
    Attach(u64),
    Locate(u64),
    Refresh,
}

// 弹窗统一开启 TME_LEAVE 跟踪：光标移出窗口后清除悬停高亮，避免按钮一直保持 hover 态。
unsafe fn track_mouse_leave(w: HWND) {
    let mut ev = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: w,
        dwHoverTime: 0,
    };
    TrackMouseEvent(&mut ev);
}

// =========================================================================
// 1. 通用 400 DIP 显式二次确认弹窗（用于退出应用、开启自启、授权自启自动接入）
// =========================================================================
struct ConfirmState {
    dark: bool,
    title: String,
    body: String,
    confirm_label: String,
    ok_w: f32,
    danger: bool,
    hover: i32,
    accepted: bool,
    done: bool,
    canvas: Canvas,
}

// 确认按钮按文字宽度自适应（最小 88 DIP，右侧固定对齐 376），避免较长文案溢出按钮或被截断。
fn confirm_ok_width(label_w: f32) -> f32 {
    (label_w + 36.0).max(88.0)
}

fn confirm_rects(ok_w: f32) -> ([f32; 4], [f32; 4]) {
    let ok = [376.0 - ok_w, 144.0, ok_w, 38.0];
    let cancel = [ok[0] - 10.0 - 84.0, 144.0, 84.0, 38.0];
    (cancel, ok)
}

fn confirm_hit(ok_w: f32, dx: f32, dy: f32) -> i32 {
    if (352.0..=384.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        return 1;
    }
    let (cancel, ok) = confirm_rects(ok_w);
    if (cancel[0]..=cancel[0] + cancel[2]).contains(&dx) && (cancel[1]..=cancel[1] + cancel[3]).contains(&dy) {
        2
    } else if (ok[0]..=ok[0] + ok[2]).contains(&dx) && (ok[1]..=ok[1] + ok[3]).contains(&dy) {
        3
    } else {
        0
    }
}

unsafe fn paint_confirm(w: HWND, dc: HDC, st: &mut ConfirmState) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 16.0, 1.0, p.divider);
    }
    st.canvas.text(&st.title, [24.0, 20.0, 316.0, 28.0], F_HEAD, p.ink);
    if st.hover == 1 {
        st.canvas.fill([352.0, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [352.0, 17.0, 32.0, 32.0], F_BTN, p.minor);
    let mut y = 62.0;
    for line in st.body.lines() {
        st.canvas.text(line, [24.0, y, cw - 48.0, 22.0], F_SUB, p.minor);
        y += 22.0;
    }
    let (cancel, ok) = confirm_rects(st.ok_w);
    st.canvas.fill(
        cancel,
        19.0,
        if st.hover == 2 { p.hover } else { p.muted },
    );
    st.canvas.text("取消", cancel, F_BTN, p.ink);
    let ok_bg = if st.danger {
        if st.hover == 3 { 0xD93654 } else { p.badge }
    } else if st.hover == 3 {
        p.indicator
    } else {
        p.accent
    };
    let ok_fg = if st.danger { 0xFFFFFF } else { p.on_accent };
    st.canvas.fill(ok, 19.0, ok_bg);
    st.canvas.text(&st.confirm_label, ok, F_BTN, ok_fg);
    st.canvas.finish(w);
}

unsafe extern "system" fn confirm_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut ConfirmState;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_confirm(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_confirm(w, wp as HDC, st);
            return 0;
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(w);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = confirm_hit(
                st.ok_w,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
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
            match confirm_hit(
                st.ok_w,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            ) {
                1 | 2 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                3 => {
                    st.accepted = true;
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                _ => {}
            }
            return 0;
        }
        WM_COMMAND => match wp as u16 {
            x if x == IDOK as u16 => {
                st.accepted = true;
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
                return 0;
            }
            x if x == IDCANCEL as u16 => {
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
                return 0;
            }
            _ => {}
        },
        WM_KEYDOWN if wp as u16 == VK_RETURN => {
            st.accepted = true;
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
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
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_confirm(
    owner: HWND,
    dark: bool,
    title: &str,
    body: &str,
    confirm_label: &str,
    danger: bool,
) -> bool {
    let Ok(canvas) = Canvas::new() else { return false };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Confirm");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(confirm_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(owner).max(96) as i32;
    let (dw, dh) = (scale(400, dpi), scale(206, dpi));
    let mut hr = RECT::default();
    GetWindowRect(owner, &mut hr);
    let (x, y) = clamp_to_monitor(
        (hr.left + hr.right - dw) / 2,
        (hr.top + hr.bottom - dh) / 2,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let ok_w = confirm_ok_width(canvas.measure_text(confirm_label, F_BTN));
    let mut state = ConfirmState {
        dark,
        title: title.to_owned(),
        body: body.to_owned(),
        confirm_label: confirm_label.to_owned(),
        ok_w,
        danger,
        hover: 0,
        accepted: false,
        done: false,
        canvas,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        wide(title).as_ptr(),
        WS_POPUP | WS_CLIPCHILDREN,
        x,
        y,
        dw,
        dh,
        owner,
        null_mut(),
        module,
        null(),
    );
    if dlg.is_null() {
        return false;
    }
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut ConfirmState) as isize);
    apply_rounded_window(dlg, dark, palette(dark));
    let scrim = ui::Scrim::create(owner, dlg, dark);
    EnableWindow(owner, 0);
    scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(dlg);
    let mut msg = MSG::default();
    while !state.done && IsWindow(dlg) != 0 && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    EnableWindow(owner, 1);
    if IsWindow(dlg) != 0 {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        DestroyWindow(dlg);
    }
    drop(scrim);
    SetForegroundWindow(owner);
    state.accepted
}

// =========================================================================
// 2. 432 DIP 设置弹窗（对齐 orbit.html#settings，排除重置示例与模拟发送）
// =========================================================================
struct SettingsState<'a> {
    snap: SettingsSnap,
    hover: i32,
    done: bool,
    next: Option<SettingsAction>,
    canvas: Canvas,
    scrim: ui::Scrim,
    on_action: &'a mut dyn FnMut(HWND, SettingsAction) -> SettingsSnap,
}

unsafe fn draw_switch(c: &Canvas, x: f32, y: f32, on: bool, p: ui::Palette) {
    let (tw, th) = (38.0, 23.0);
    c.fill([x, y, tw, th], th / 2.0, if on { p.accent } else if p.dark { 0x757575 } else { p.minor });
    let knob_x = if on { x + tw - 11.5 } else { x + 11.5 };
    let knob_rgb = if on {
        p.on_accent
    } else if p.dark {
        0xE4E4E4
    } else {
        p.paper
    };
    c.dot(knob_x, y + th / 2.0, 8.5, knob_rgb);
}

// hit codes:
// 1=close, 2=done, 3=exit, 4=exit after closing all clients,
// 10=system, 11=light, 12=dark,
// 20=toggle sidebar, 21=toggle autostart, 22=toggle auto_attach, 23=toggle auto_check_update,
// 30=manage windows, 31=shortcuts, 32=scenarios,
// 33=restart as administrator (only when a window needs elevation),
// 40=check update, 41=start/retry download, 42=cancel download, 43=open release page
fn settings_hit(snap: &SettingsSnap, dx: f32, dy: f32) -> i32 {
    let update = &snap.update;
    if (380.0..=412.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        return 1;
    }
    if (86.0..=152.0).contains(&dy) {
        if (24.0..=146.0).contains(&dx) {
            return 10;
        }
        if (154.0..=276.0).contains(&dx) {
            return 11;
        }
        if (284.0..=408.0).contains(&dx) {
            return 12;
        }
    }
    // 与绘制的高亮底板 [18, y + 3, 396, 52] 完全一致：有悬停反馈的地方都可点击。
    for (top, hit) in [(171.0f32, 20), (229.0, 21), (287.0, 22), (345.0, 23)] {
        if (18.0..=414.0).contains(&dx) && (top..=top + 52.0).contains(&dy) {
            return hit;
        }
    }
    if (416.0..=444.0).contains(&dy) {
        match update {
            updater::UpdateView::Idle | updater::UpdateView::UpToDate => {
                if (312.0..=396.0).contains(&dx) {
                    return 40;
                }
            }
            updater::UpdateView::Available { .. } => {
                if (242.0..=298.0).contains(&dx) {
                    return 43;
                }
                if (304.0..=396.0).contains(&dx) {
                    return 41;
                }
            }
            updater::UpdateView::Downloading { .. } => {
                if (332.0..=396.0).contains(&dx) {
                    return 42;
                }
            }
            updater::UpdateView::Error {
                can_retry_download, ..
            } => {
                if (242.0..=298.0).contains(&dx) {
                    return 43;
                }
                if (308.0..=396.0).contains(&dx) {
                    return if *can_retry_download { 41 } else { 40 };
                }
            }
            updater::UpdateView::Checking | updater::UpdateView::Applying { .. } => {}
        }
    }
    if (498.0..=530.0).contains(&dy) {
        // 三个文字入口的命中区与悬停底板 [x - 8, 498, w + 16, 32] 一致。
        if (16.0..=120.0).contains(&dx) {
            return 30;
        }
        if (148.0..=244.0).contains(&dx) {
            return 31;
        }
        if (278.0..=398.0).contains(&dx) {
            return 32;
        }
    }
    // 「程序位置」行的“更改…”按钮，命中区与悬停底板 [308, 574, 100, 30] 一致。
    if (308.0..=408.0).contains(&dx) && (574.0..=604.0).contains(&dy) {
        return 34;
    }
    if (622.0..=660.0).contains(&dy) {
        if (18.0..=114.0).contains(&dx) {
            return 3;
        }
        if (120.0..=308.0).contains(&dx) {
            return 4;
        }
        if (324.0..=408.0).contains(&dx) {
            return 2;
        }
    }
    if snap.needs_elevation && snap.status.is_none() && (532.0..=558.0).contains(&dy) {
        if (18.0..=414.0).contains(&dx) {
            return 33;
        }
    }
    0
}

unsafe fn paint_settings(w: HWND, dc: HDC, st: &mut SettingsState<'_>) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.snap.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 18.0, 1.0, p.divider);
    }
    st.canvas.text("设置", [24.0, 20.0, 240.0, 28.0], F_HEAD, p.ink);
    if st.hover == 1 {
        st.canvas.fill([380.0, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [380.0, 17.0, 32.0, 32.0], F_BTN, p.minor);

    st.canvas.text("颜色模式", [24.0, 58.0, 120.0, 22.0], F_MENU, p.ink);
    for (hit, x, label, icon, active) in [
        (
            10,
            24.0,
            "跟随系统",
            PopoverIcon::ThemeSystem,
            !matches!(st.snap.theme, desktop::LIGHT | desktop::DARK),
        ),
        (11, 154.0, "浅色", PopoverIcon::ThemeLight, st.snap.theme == desktop::LIGHT),
        (12, 284.0, "深色", PopoverIcon::ThemeDark, st.snap.theme == desktop::DARK),
    ] {
        let box_ = [x, 86.0, 122.0, 66.0];
        let bg = if active && p.dark {
            0x383C46
        } else if st.hover == hit {
            p.hover
        } else {
            p.muted
        };
        st.canvas.fill(box_, 16.0, bg);
        if active {
            st.canvas.stroke(
                [box_[0] + 0.75, box_[1] + 0.75, box_[2] - 1.5, box_[3] - 1.5],
                15.25,
                1.5,
                p.accent,
            );
        }
        let fg = if active { p.accent } else { p.ink };
        st.canvas.draw_menu_icon(icon, x + 61.0, 108.0, fg);
        st.canvas.text(label, [x + 4.0, 124.0, 114.0, 22.0], F_SUB_C, fg);
    }

    for (hit, y, title, desc, on) in [
        (20, 168.0, "展开账号侧栏", "显示备注、平台与窗口状态", !st.snap.collapsed),
        (21, 226.0, "开机自动启动", "登录 Windows 时在后台启动 Focus-IM", st.snap.autostart),
        (
            22,
            284.0,
            "自动收入新客户端",
            "启动及登录后自动收入；关闭则新窗口保持独立",
            st.snap.auto_attach,
        ),
        (
            23,
            342.0,
            "自动检查更新",
            "启动后静默检查并每 6 小时自动检测新版本",
            st.snap.auto_check_update,
        ),
    ] {
        if st.hover == hit {
            st.canvas.fill([18.0, y + 3.0, cw - 36.0, 52.0], 12.0, p.hover);
        }
        st.canvas.text(title, [24.0, y + 8.0, 326.0, 22.0], F_MENU, p.ink);
        st.canvas.text(desc, [24.0, y + 30.0, 326.0, 18.0], F_SUB, p.minor);
        draw_switch(&st.canvas, cw - 24.0 - 38.0, y + 17.0, on, p);
        st.canvas.fill([24.0, y + 57.0, cw - 48.0, 1.0], 0.0, p.divider);
    }

    // 版本与原地更新区块
    let card = [24.0, 410.0, cw - 48.0, 78.0];
    st.canvas.fill(card, 14.0, p.muted);
    if !p.dark || p.high_contrast {
        st.canvas.stroke(
            [card[0] + 0.5, card[1] + 0.5, card[2] - 1.0, card[3] - 1.0],
            13.5,
            1.0,
            p.divider,
        );
    }
    let ver_title = format!("Focus-IM v{}", st.snap.current_version);
    st.canvas.text(&ver_title, [36.0, 419.0, 198.0, 22.0], F_MENU, p.ink);

    match &st.snap.update {
        updater::UpdateView::Idle => {
            st.canvas.fill(
                [312.0, 416.0, 84.0, 28.0],
                14.0,
                if st.hover == 40 { p.hover } else { p.paper },
            );
            st.canvas.text("检查更新", [312.0, 416.0, 84.0, 28.0], F_SUB_C, p.ink);
            st.canvas.text(
                "仅请求 GitHub Releases，不上传用户数据。",
                [36.0, 449.0, 360.0, 20.0],
                F_SUB,
                p.minor,
            );
        }
        updater::UpdateView::Checking => {
            st.canvas.text("检查中…", [312.0, 416.0, 84.0, 28.0], F_SUB_C, p.minor);
            st.canvas.text(
                "正在检查更新…",
                [36.0, 449.0, 360.0, 20.0],
                F_SUB,
                p.minor,
            );
        }
        updater::UpdateView::UpToDate => {
            st.canvas.fill(
                [312.0, 416.0, 84.0, 28.0],
                14.0,
                if st.hover == 40 { p.hover } else { p.paper },
            );
            st.canvas.text("检查更新", [312.0, 416.0, 84.0, 28.0], F_SUB_C, p.ink);
            st.canvas.text(
                "当前已是最新版本",
                [36.0, 449.0, 360.0, 20.0],
                F_SUB,
                p.accent,
            );
        }
        updater::UpdateView::Available { version, .. } => {
            if st.hover == 43 {
                st.canvas.fill([242.0, 416.0, 56.0, 28.0], 12.0, p.hover);
            }
            st.canvas.text("发布页", [242.0, 416.0, 56.0, 28.0], F_SUB_C, p.accent);
            st.canvas.fill(
                [304.0, 416.0, 92.0, 28.0],
                14.0,
                if st.hover == 41 { p.indicator } else { p.accent },
            );
            st.canvas
                .text("立即更新", [304.0, 416.0, 92.0, 28.0], F_SUB_C, p.on_accent);
            let msg = format!("发现新版本 v{version}，支持原地更新并自动恢复窗口");
            st.canvas.text(&msg, [36.0, 449.0, 360.0, 20.0], F_SUB, p.accent);
        }
        updater::UpdateView::Downloading {
            version,
            downloaded,
            total,
        } => {
            st.canvas.fill(
                [332.0, 416.0, 64.0, 28.0],
                14.0,
                if st.hover == 42 { p.hover } else { p.paper },
            );
            st.canvas.text("取消", [332.0, 416.0, 64.0, 28.0], F_SUB_C, p.ink);
            let d_mb = *downloaded as f64 / (1024.0 * 1024.0);
            let (msg, frac) = if *total > 0 {
                let t_mb = *total as f64 / (1024.0 * 1024.0);
                let ratio = (*downloaded as f32 / *total as f32).clamp(0.0, 1.0);
                let pct = (ratio * 100.0).round() as u32;
                (
                    format!("正在下载 v{version} · {pct}% ({d_mb:.1} / {t_mb:.1} MB)"),
                    ratio,
                )
            } else {
                (format!("正在下载 v{version} · {d_mb:.1} MB"), 0.25)
            };
            st.canvas.text(&msg, [36.0, 446.0, 360.0, 18.0], F_SUB, p.minor);
            st.canvas.fill([36.0, 471.0, 360.0, 6.0], 3.0, p.divider);
            let fill_w = (360.0 * frac).max(6.0).min(360.0);
            st.canvas.fill([36.0, 471.0, fill_w, 6.0], 3.0, p.accent);
        }
        updater::UpdateView::Applying { version } => {
            st.canvas.text("重启中…", [312.0, 416.0, 84.0, 28.0], F_SUB_C, p.accent);
            let msg = format!("v{version} 校验通过，正在安全恢复窗口并重启…");
            st.canvas.text(&msg, [36.0, 449.0, 360.0, 20.0], F_SUB, p.accent);
        }
        updater::UpdateView::Error { message, .. } => {
            if st.hover == 43 {
                st.canvas.fill([242.0, 416.0, 56.0, 28.0], 12.0, p.hover);
            }
            st.canvas.text("下载页", [242.0, 416.0, 56.0, 28.0], F_SUB_C, p.accent);
            st.canvas.fill(
                [308.0, 416.0, 88.0, 28.0],
                14.0,
                if st.hover == 40 || st.hover == 41 { p.hover } else { p.paper },
            );
            st.canvas.text("重试", [308.0, 416.0, 88.0, 28.0], F_SUB_C, p.ink);
            st.canvas.text(message, [36.0, 449.0, 360.0, 24.0], F_SUB, p.danger);
        }
    }

    for (hit, x, w_, label) in [
        (30, 24.0, 88.0, "窗口管理"),
        (31, 156.0, 80.0, "快捷键"),
        (32, 286.0, 96.0, "场景启动"),
    ] {
        if st.hover == hit {
            st.canvas.fill([x - 8.0, 498.0, w_ + 16.0, 32.0], 14.0, p.hover);
        }
        st.canvas.text(label, [x, 498.0, w_, 32.0], F_MENU, p.accent);
    }

    if let Some(msg) = &st.snap.status {
        st.canvas.text(msg, [24.0, 534.0, cw - 48.0, 20.0], F_SUB, p.danger);
    } else if st.snap.needs_elevation {
        if st.hover == 33 {
            st.canvas.fill([18.0, 532.0, cw - 36.0, 26.0], 12.0, p.hover);
        }
        st.canvas.text(
            "有窗口需要管理员权限，点此以管理员身份重启。",
            [24.0, 534.0, cw - 48.0, 20.0],
            F_SUB,
            p.danger,
        );
    } else {
        st.canvas.text(
            "配置保存于程序同目录 Focus-IM.json，不含聊天内容。",
            [24.0, 534.0, cw - 48.0, 20.0],
            F_SUB,
            p.minor,
        );
    }

    // 程序位置：当前位置（或下次启动要移动到的位置）与「更改…」入口。
    st.canvas
        .fill([24.0, 560.0, cw - 48.0, 1.0], 0.0, p.divider);
    let moving = st.snap.pending_move.is_some();
    let location = match &st.snap.pending_move {
        Some(dir) => format!("下次启动时移动到：{dir}"),
        None => st.snap.program_dir.clone(),
    };
    st.canvas.text("程序位置", [24.0, 566.0, 270.0, 22.0], F_MENU, p.ink);
    st.canvas.text(
        &location,
        [24.0, 588.0, 270.0, 18.0],
        F_SUB,
        if moving { p.accent } else { p.minor },
    );
    if st.hover == 34 {
        st.canvas.fill([308.0, 574.0, 100.0, 30.0], 15.0, p.hover);
    }
    st.canvas
        .text("更改…", [308.0, 574.0, 100.0, 30.0], F_SUB_C, p.accent);

    if st.hover == 3 {
        st.canvas.fill([18.0, 622.0, 96.0, 38.0], 19.0, p.hover);
    }
    st.canvas.text("退出应用", [24.0, 622.0, 84.0, 38.0], F_MENU, p.danger);
    if st.hover == 4 {
        st.canvas.fill([120.0, 622.0, 188.0, 38.0], 19.0, p.hover);
    }
    st.canvas.text(
        "关闭客户端并退出",
        [124.0, 622.0, 180.0, 38.0],
        F_MENU,
        p.danger,
    );
    st.canvas.fill(
        [324.0, 622.0, 84.0, 38.0],
        19.0,
        if st.hover == 2 { p.indicator } else { p.accent },
    );
    st.canvas.text("完成", [324.0, 622.0, 84.0, 38.0], F_BTN, p.on_accent);
    st.canvas.finish(w);
}

unsafe extern "system" fn settings_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut SettingsState<'static>;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_settings(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_settings(w, wp as HDC, st);
            return 0;
        }
        ui::DIALOG_REFRESH => {
            st.snap = (st.on_action)(w, SettingsAction::Refresh);
            apply_rounded_window(w, st.snap.dark, palette(st.snap.dark));
            st.scrim.set_dark(st.snap.dark);
            if matches!(st.snap.update, updater::UpdateView::Applying { .. }) {
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
            } else {
                InvalidateRect(w, null(), 0);
            }
            return 0;
        }
        WM_NCHITTEST => {
            let mut pt = POINT {
                x: (lp & 0xffff) as i16 as i32,
                y: ((lp >> 16) & 0xffff) as i16 as i32,
            };
            ScreenToClient(w, &mut pt);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let (dx, dy) = (pt.x as f32 * 96.0 / dpi, pt.y as f32 * 96.0 / dpi);
            if dy < 54.0 && settings_hit(&st.snap, dx, dy) == 0 {
                return HTCAPTION as isize;
            }
            return HTCLIENT as isize;
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(w);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = settings_hit(
                &st.snap,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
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
            match settings_hit(
                &st.snap,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            ) {
                1 | 2 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                3 => {
                    st.next = Some(SettingsAction::RequestExit);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                4 => {
                    st.next = Some(SettingsAction::RequestExitCloseClients);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                10 => {
                    st.snap = (st.on_action)(w, SettingsAction::SetTheme(desktop::SYSTEM));
                    apply_rounded_window(w, st.snap.dark, palette(st.snap.dark));
                    st.scrim.set_dark(st.snap.dark);
                    InvalidateRect(w, null(), 0);
                }
                11 => {
                    st.snap = (st.on_action)(w, SettingsAction::SetTheme(desktop::LIGHT));
                    apply_rounded_window(w, st.snap.dark, palette(st.snap.dark));
                    st.scrim.set_dark(st.snap.dark);
                    InvalidateRect(w, null(), 0);
                }
                12 => {
                    st.snap = (st.on_action)(w, SettingsAction::SetTheme(desktop::DARK));
                    apply_rounded_window(w, st.snap.dark, palette(st.snap.dark));
                    st.scrim.set_dark(st.snap.dark);
                    InvalidateRect(w, null(), 0);
                }
                20 => {
                    st.snap = (st.on_action)(w, SettingsAction::ToggleSidebar);
                    InvalidateRect(w, null(), 0);
                }
                21 => {
                    st.snap = (st.on_action)(w, SettingsAction::ToggleAutostart);
                    InvalidateRect(w, null(), 0);
                }
                22 => {
                    st.snap = (st.on_action)(w, SettingsAction::ToggleAutoAttach);
                    InvalidateRect(w, null(), 0);
                }
                23 => {
                    st.snap = (st.on_action)(w, SettingsAction::ToggleAutoCheckUpdate);
                    InvalidateRect(w, null(), 0);
                }
                30 => {
                    st.next = Some(SettingsAction::OpenManage);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                31 => {
                    st.next = Some(SettingsAction::OpenShortcuts);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                32 => {
                    st.next = Some(SettingsAction::OpenScenarios);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                40 => {
                    st.snap = (st.on_action)(w, SettingsAction::CheckUpdate);
                    InvalidateRect(w, null(), 0);
                }
                41 => {
                    st.snap = (st.on_action)(w, SettingsAction::StartUpdate);
                    InvalidateRect(w, null(), 0);
                }
                42 => {
                    st.snap = (st.on_action)(w, SettingsAction::CancelUpdate);
                    InvalidateRect(w, null(), 0);
                }
                43 => {
                    st.snap = (st.on_action)(w, SettingsAction::OpenReleasePage);
                    InvalidateRect(w, null(), 0);
                }
                33 => {
                    st.next = Some(SettingsAction::ElevateRestart);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                34 => {
                    st.snap = (st.on_action)(w, SettingsAction::MoveProgram);
                    apply_rounded_window(w, st.snap.dark, palette(st.snap.dark));
                    st.scrim.set_dark(st.snap.dark);
                    InvalidateRect(w, null(), 0);
                }
                _ => {}
            }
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
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_settings(
    host: HWND,
    init: SettingsSnap,
    on_hwnd: impl FnOnce(HWND),
    on_action: &mut dyn FnMut(HWND, SettingsAction) -> SettingsSnap,
) -> Option<SettingsAction> {
    let Ok(canvas) = Canvas::new() else { return None };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Settings");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(settings_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let (dw, dh) = (scale(432, dpi), scale(680, dpi));
    let mut hr = RECT::default();
    GetWindowRect(host, &mut hr);
    let (x, y) = clamp_to_monitor(
        (hr.left + hr.right - dw) / 2,
        (hr.top + hr.bottom - dh) / 2,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let dark = init.dark;
    let mut state = SettingsState {
        snap: init,
        hover: 0,
        done: false,
        next: None,
        canvas,
        scrim: ui::Scrim::none(),
        on_action,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        w!("设置"),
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
    on_hwnd(dlg);
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut SettingsState<'_>) as isize);
    apply_rounded_window(dlg, dark, palette(dark));
    state.scrim = ui::Scrim::create(host, dlg, dark);
    EnableWindow(host, 0);
    state.scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(dlg);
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
    state.scrim = ui::Scrim::none();
    SetForegroundWindow(host);
    state.next
}

unsafe fn sync_dialog_size(w: HWND, width_dip: i32, height_dip: i32) {
    let dpi = GetDpiForWindow(w).max(96) as i32;
    let (dw, dh) = (scale(width_dip, dpi), scale(height_dip, dpi));
    let mut wr = RECT::default();
    if GetWindowRect(w, &mut wr) == 0 {
        return;
    }
    if wr.right - wr.left == dw && wr.bottom - wr.top == dh {
        return;
    }
    let (x, y) = clamp_to_monitor(
        wr.left,
        wr.top,
        dw,
        dh,
        POINT {
            x: (wr.left + wr.right) / 2,
            y: (wr.top + wr.bottom) / 2,
        },
    );
    SetWindowPos(w, null_mut(), x, y, dw, dh, SWP_NOZORDER | SWP_NOACTIVATE);
}

// =========================================================================
// 2b. 400 DIP 场景启动/编辑弹窗（场景保存在 Focus-IM.json）
// =========================================================================
pub struct ScenarioSnap {
    pub dark: bool,
    pub scenarios: Vec<desktop::Scenario>,
    pub status: Option<(String, bool)>,
}

pub enum ScenarioAction {
    Refresh,
    Launch(usize),
    Save(usize, desktop::Scenario),
    Delete(usize),
}

const SCENARIO_W: f32 = 400.0;
const SCENARIO_MAX: usize = desktop::SCENARIO_MAX_SCENARIOS;
const SCENARIO_LIST_TOP: f32 = 64.0;
const SCENARIO_ROW_H: f32 = 58.0;
const SCENARIO_ROW_PITCH: f32 = 66.0;
const SCENARIO_EDIT_TOP: f32 = 80.0;
const SCENARIO_EDIT_PITCH: f32 = 64.0;
const SCENARIO_EDIT_H: i32 = 416;
const SCENARIO_NEW: usize = usize::MAX;

struct ScenarioState<'a> {
    snap: ScenarioSnap,
    hover: i32,
    editing: Option<usize>,
    draft: desktop::Scenario,
    done: bool,
    canvas: Canvas,
    on_action: &'a mut dyn FnMut(HWND, ScenarioAction) -> ScenarioSnap,
}

fn scenario_list_height(count: usize) -> i32 {
    let n = count as f32;
    let new_y = SCENARIO_LIST_TOP + n * SCENARIO_ROW_PITCH + 4.0;
    // 新建按钮 40 + 间距 8 + 状态区 56（允许 2~3 行启动结果）+ 底部 14
    (new_y + 40.0 + 8.0 + 56.0 + 14.0) as i32
}

fn scenario_kinds() -> [(Kind, &'static str, &'static str); 4] {
    [
        (Kind::WeChat, "微信", "原生多开，可同时启动多个窗口"),
        (Kind::Qq, "QQ", "原生多开，可同时启动多个窗口"),
        (Kind::Feishu, "润工作 / 飞书系", "润工作优先 · 单实例最多 1 个"),
        (Kind::DingTalk, "钉钉", "按数量依次启动，实际支持取决于钉钉"),
    ]
}

// hit codes:
// 1=close, 2=new, 3=save, 4=cancel/back, 5=delete,
// 100+i*2=edit, 100+i*2+1=launch, 200+i=minus, 300+i=plus
fn scenario_hit(st: &ScenarioState<'_>, dx: f32, dy: f32) -> i32 {
    if (SCENARIO_W - 48.0..=SCENARIO_W - 16.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        return 1;
    }
    if let Some(edit_idx) = st.editing {
        for i in 0..4 {
            let y = SCENARIO_EDIT_TOP + i as f32 * SCENARIO_EDIT_PITCH;
            if (y + 14.0..=y + 44.0).contains(&dy) {
                if (272.0..=302.0).contains(&dx) {
                    return 200 + i as i32;
                }
                if (344.0..=374.0).contains(&dx) {
                    return 300 + i as i32;
                }
            }
        }
        let fy = SCENARIO_EDIT_H as f32 - 56.0;
        if (fy..=fy + 38.0).contains(&dy) {
            if (190.0..=278.0).contains(&dx) {
                return 4;
            }
            if (288.0..=376.0).contains(&dx) {
                return 3;
            }
            if edit_idx != SCENARIO_NEW && (18.0..=150.0).contains(&dx) {
                return 5;
            }
        }
        return 0;
    }
    let n = st.snap.scenarios.len();
    for i in 0..n {
        let y = SCENARIO_LIST_TOP + i as f32 * SCENARIO_ROW_PITCH;
        if (y..y + SCENARIO_ROW_H).contains(&dy) && (y + 14.0..=y + 44.0).contains(&dy) {
            if (300.0..=374.0).contains(&dx) {
                return 100 + i as i32 * 2 + 1;
            }
            if (232.0..=298.0).contains(&dx) {
                return 100 + i as i32 * 2;
            }
        }
    }
    let new_y = SCENARIO_LIST_TOP + n as f32 * SCENARIO_ROW_PITCH + 4.0;
    if n < SCENARIO_MAX && (new_y..=new_y + 40.0).contains(&dy) && (24.0..=376.0).contains(&dx) {
        return 2;
    }
    0
}

unsafe fn paint_scenarios(w: HWND, dc: HDC, st: &mut ScenarioState<'_>) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.snap.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 18.0, 1.0, p.divider);
    }
    let close_x = cw - 48.0;
    if st.hover == 1 {
        st.canvas.fill([close_x, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [close_x, 17.0, 32.0, 32.0], F_BTN, p.minor);

    if let Some(edit_idx) = st.editing {
        let title = if edit_idx == SCENARIO_NEW { "新建场景" } else { "编辑场景" };
        st.canvas.text(title, [24.0, 20.0, 280.0, 28.0], F_HEAD, p.ink);
        let sub = if edit_idx == SCENARIO_NEW && st.draft.name.is_empty() {
            "保存后自动命名"
        } else if st.draft.name.is_empty() {
            "未命名场景"
        } else {
            st.draft.name.as_str()
        };
        st.canvas.text(sub, [24.0, 50.0, cw - 48.0, 20.0], F_SUB, p.minor);
        for (i, (kind, label, desc)) in scenario_kinds().into_iter().enumerate() {
            let y = SCENARIO_EDIT_TOP + i as f32 * SCENARIO_EDIT_PITCH;
            let count = st.draft.count(kind);
            let minus_h = 200 + i as i32;
            let plus_h = 300 + i as i32;
            let max = if kind == Kind::Feishu { 1 } else { desktop::SCENARIO_MAX_COUNT };
            st.canvas.fill([24.0, y, cw - 48.0, 58.0], 14.0, p.muted);
            st.canvas.text(label, [36.0, y + 7.0, 224.0, 22.0], F_MENU, p.ink);
            st.canvas.text(desc, [36.0, y + 30.0, 224.0, 18.0], F_SUB, p.minor);
            st.canvas.fill(
                [272.0, y + 14.0, 30.0, 30.0],
                15.0,
                if st.hover == minus_h { p.hover } else { p.paper },
            );
            st.canvas.text("-", [272.0, y + 13.0, 30.0, 30.0], F_BTN, if count == 0 { p.divider } else { p.ink });
            st.canvas.text(&count.to_string(), [302.0, y + 13.0, 42.0, 30.0], F_MENU, p.ink);
            st.canvas.fill(
                [344.0, y + 14.0, 30.0, 30.0],
                15.0,
                if st.hover == plus_h { p.hover } else { p.paper },
            );
            st.canvas.text("+", [344.0, y + 13.0, 30.0, 30.0], F_BTN, if count >= max { p.divider } else { p.ink });
        }
        let cy = SCENARIO_EDIT_H as f32 - 56.0;
        if edit_idx != SCENARIO_NEW {
            if st.hover == 5 {
                st.canvas.fill([18.0, cy, 132.0, 38.0], 19.0, p.hover);
            }
            st.canvas.text("删除场景", [24.0, cy, 120.0, 38.0], F_MENU, p.danger);
        }
        st.canvas.fill(
            [190.0, cy, 88.0, 38.0],
            19.0,
            if st.hover == 4 { p.hover } else { p.muted },
        );
        st.canvas.text("取消", [190.0, cy, 88.0, 38.0], F_BTN, p.ink);
        st.canvas.fill(
            [288.0, cy, 88.0, 38.0],
            19.0,
            if st.hover == 3 { p.indicator } else { p.accent },
        );
        st.canvas.text("保存", [288.0, cy, 88.0, 38.0], F_BTN, p.on_accent);
    } else {
        st.canvas.text("场景启动", [24.0, 20.0, 280.0, 28.0], F_HEAD, p.ink);
        let n = st.snap.scenarios.len();
        for (i, sc) in st.snap.scenarios.iter().enumerate() {
            let y = SCENARIO_LIST_TOP + i as f32 * SCENARIO_ROW_PITCH;
            let edit_h = 100 + i as i32 * 2;
            let launch_h = edit_h + 1;
            st.canvas.fill([24.0, y, cw - 48.0, SCENARIO_ROW_H], 14.0, p.muted);
            if !p.dark || p.high_contrast {
                st.canvas.stroke(
                    [24.5, y + 0.5, cw - 49.0, SCENARIO_ROW_H - 1.0],
                    13.5,
                    1.0,
                    p.divider,
                );
            }
            // 文本区止于右侧「编辑」按钮前 8 DIP，避免长名称/摘要与按钮重叠或抢走命中区。
            st.canvas.text(&sc.name, [36.0, y + 7.0, 188.0, 22.0], F_MENU, p.ink);
            st.canvas.text(&sc.summary(), [36.0, y + 30.0, 188.0, 18.0], F_SUB, p.minor);
            if st.hover == edit_h {
                st.canvas.fill([232.0, y + 14.0, 66.0, 30.0], 15.0, p.hover);
            }
            st.canvas.text("编辑", [236.0, y + 14.0, 58.0, 30.0], F_SUB_C, p.accent);
            st.canvas.fill(
                [300.0, y + 14.0, 74.0, 30.0],
                15.0,
                if st.hover == launch_h { p.indicator } else { p.accent },
            );
            st.canvas.text("启动", [300.0, y + 14.0, 74.0, 30.0], F_SUB_C, p.on_accent);
        }
        let new_y = SCENARIO_LIST_TOP + n as f32 * SCENARIO_ROW_PITCH + 4.0;
        if n < SCENARIO_MAX {
            st.canvas.fill(
                [24.0, new_y, cw - 48.0, 40.0],
                20.0,
                if st.hover == 2 { p.hover } else { p.muted },
            );
            st.canvas.text("+ 新建场景", [24.0, new_y, cw - 48.0, 40.0], F_MENU, p.accent);
        } else {
            st.canvas.fill([24.0, new_y, cw - 48.0, 40.0], 20.0, p.muted);
            st.canvas.text("已达 6 个场景上限", [24.0, new_y, cw - 48.0, 40.0], F_SUB, p.minor);
        }
        let status_y = new_y + 40.0 + 8.0;
        if let Some((msg, ok)) = &st.snap.status {
            st.canvas.text(
                msg,
                [24.0, status_y, cw - 48.0, 56.0],
                F_SUB,
                if *ok { p.accent } else { p.danger },
            );
        } else {
            st.canvas.text(
                "场景保存于 Focus-IM.json；点击「启动」按配置批量打开客户端。",
                [24.0, status_y, cw - 48.0, 56.0],
                F_SUB,
                p.minor,
            );
        }
    }
    st.canvas.finish(w);
}

unsafe extern "system" fn scenario_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut ScenarioState<'static>;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_scenarios(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_scenarios(w, wp as HDC, st);
            return 0;
        }
        ui::DIALOG_REFRESH => {
            st.snap = (st.on_action)(w, ScenarioAction::Refresh);
            apply_rounded_window(w, st.snap.dark, palette(st.snap.dark));
            let h = if st.editing.is_some() {
                SCENARIO_EDIT_H
            } else {
                scenario_list_height(st.snap.scenarios.len())
            };
            sync_dialog_size(w, SCENARIO_W as i32, h);
            InvalidateRect(w, null(), 0);
            return 0;
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(w);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = scenario_hit(
                st,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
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
            let hit = scenario_hit(
                st,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
            match hit {
                1 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                2 => {
                    if st.snap.scenarios.len() < SCENARIO_MAX {
                        st.editing = Some(SCENARIO_NEW);
                        st.draft = desktop::Scenario {
                            name: String::new(),
                            wechat: 1,
                            qq: 1,
                            feishu: 0,
                            dingtalk: 0,
                        };
                        st.hover = 0;
                        sync_dialog_size(w, SCENARIO_W as i32, SCENARIO_EDIT_H);
                        InvalidateRect(w, null(), 0);
                    }
                }
                h @ 200..=203 => {
                    let kind = scenario_kinds()[(h - 200) as usize].0;
                    let cur = st.draft.count(kind);
                    st.draft.set_count(kind, cur.saturating_sub(1));
                    InvalidateRect(w, null(), 0);
                }
                h @ 300..=303 => {
                    let kind = scenario_kinds()[(h - 300) as usize].0;
                    let cur = st.draft.count(kind);
                    let max = if kind == Kind::Feishu { 1 } else { desktop::SCENARIO_MAX_COUNT };
                    if cur < max {
                        st.draft.set_count(kind, cur + 1);
                    }
                    InvalidateRect(w, null(), 0);
                }
                3 => {
                    if let Some(idx) = st.editing {
                        let draft = st.draft.clone();
                        st.snap = (st.on_action)(w, ScenarioAction::Save(idx, draft));
                        st.editing = None;
                        st.hover = 0;
                        sync_dialog_size(
                            w,
                            SCENARIO_W as i32,
                            scenario_list_height(st.snap.scenarios.len()),
                        );
                        InvalidateRect(w, null(), 0);
                    }
                }
                4 => {
                    st.editing = None;
                    st.hover = 0;
                    st.snap = (st.on_action)(w, ScenarioAction::Refresh);
                    sync_dialog_size(
                        w,
                        SCENARIO_W as i32,
                        scenario_list_height(st.snap.scenarios.len()),
                    );
                    InvalidateRect(w, null(), 0);
                }
                5 => {
                    if let Some(idx) = st.editing {
                        if idx != SCENARIO_NEW {
                            st.snap = (st.on_action)(w, ScenarioAction::Delete(idx));
                            st.editing = None;
                            st.hover = 0;
                            sync_dialog_size(
                                w,
                                SCENARIO_W as i32,
                                scenario_list_height(st.snap.scenarios.len()),
                            );
                            InvalidateRect(w, null(), 0);
                        }
                    }
                }
                h if h >= 100 => {
                    let idx = ((h - 100) / 2) as usize;
                    let is_launch = (h - 100) % 2 == 1;
                    if is_launch {
                        st.snap = (st.on_action)(w, ScenarioAction::Launch(idx));
                        InvalidateRect(w, null(), 0);
                    } else if let Some(sc) = st.snap.scenarios.get(idx).cloned() {
                        st.draft = sc;
                        st.editing = Some(idx);
                        st.hover = 0;
                        sync_dialog_size(w, SCENARIO_W as i32, SCENARIO_EDIT_H);
                        InvalidateRect(w, null(), 0);
                    }
                }
                _ => {}
            }
            return 0;
        }
        WM_KEYDOWN if wp as u16 == VK_ESCAPE => {
            if st.editing.is_some() {
                st.editing = None;
                st.hover = 0;
                sync_dialog_size(
                    w,
                    SCENARIO_W as i32,
                    scenario_list_height(st.snap.scenarios.len()),
                );
                InvalidateRect(w, null(), 0);
            } else {
                st.done = true;
                PostMessageW(w, WM_NULL, 0, 0);
            }
            return 0;
        }
        WM_CLOSE => {
            st.done = true;
            PostMessageW(w, WM_NULL, 0, 0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_scenarios(
    host: HWND,
    init: ScenarioSnap,
    on_open: impl FnOnce(HWND),
    on_action: &mut dyn FnMut(HWND, ScenarioAction) -> ScenarioSnap,
) {
    let Ok(canvas) = Canvas::new() else { return };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Scenarios");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(scenario_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let count = init.scenarios.len();
    let dark = init.dark;
    let (dw, dh) = (
        scale(SCENARIO_W as i32, dpi),
        scale(scenario_list_height(count), dpi),
    );
    let mut hr = RECT::default();
    GetWindowRect(host, &mut hr);
    let (x, y) = clamp_to_monitor(
        (hr.left + hr.right - dw) / 2,
        (hr.top + hr.bottom - dh) / 2,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let mut state = ScenarioState {
        snap: init,
        hover: 0,
        editing: None,
        draft: desktop::Scenario::default(),
        done: false,
        canvas,
        on_action,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        w!("场景启动"),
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
        return;
    }
    on_open(dlg);
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut ScenarioState<'_>) as isize);
    apply_rounded_window(dlg, dark, palette(dark));
    let scrim = ui::Scrim::create(host, dlg, dark);
    EnableWindow(host, 0);
    scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(dlg);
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
}

// =========================================================================
// 3. 400 DIP 窗口管理弹窗（对齐 orbit.html#manage，含 PID、实时刷新与批量防重入）
// =========================================================================
struct ManageState<'a> {
    dark: bool,
    rows: Vec<ManageRow>,
    status: String,
    qq_classic_count: usize,
    scroll: f32,
    hover: i32,
    busy: bool,
    done: bool,
    next: Option<ManageAction>,
    canvas: Canvas,
    on_action: &'a mut dyn FnMut(ManageAction) -> (Vec<ManageRow>, String, usize),
}

pub(crate) fn manage_refresh_status(total: usize, qq_classic_count: usize) -> String {
    if qq_classic_count > 0 {
        format!("已刷新，共 {total} 个窗口（检测到 {qq_classic_count} 个 QQ 经典模式）")
    } else {
        format!("已刷新，共 {total} 个窗口")
    }
}

fn manage_extra(qq_classic_count: usize) -> f32 {
    if qq_classic_count > 0 { 62.0 } else { 0.0 }
}

fn manage_height_dip(qq_classic_count: usize) -> i32 {
    if qq_classic_count > 0 { 520 } else { 458 }
}

// hit codes:
// 1=close, 2=refresh, 3=add, 4=back settings, 5=primary (attach all / done),
// 6=retry unrecognized accounts
// 100 + i*2 = row primary (detach/attach/retry), 100 + i*2 + 1 = row locate
fn manage_hit(st: &ManageState<'_>, dx: f32, dy: f32) -> i32 {
    if (352.0..=384.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        return 1;
    }
    if (88.0..=334.0).contains(&dy) {
        for (i, row) in st.rows.iter().enumerate() {
            let y = 88.0 + i as f32 * 60.0 - st.scroll;
            if dy >= y && dy < y + 60.0 {
                if (312.0..=376.0).contains(&dx) && (y + 12.0..=y + 46.0).contains(&dy) {
                    return 100 + (i as i32) * 2;
                }
                if !row.embedded && (246.0..=304.0).contains(&dx) && (y + 12.0..=y + 46.0).contains(&dy)
                {
                    return 100 + (i as i32) * 2 + 1;
                }
            }
        }
    }
    let extra = manage_extra(st.qq_classic_count);
    if (348.0 + extra..=378.0 + extra).contains(&dy) {
        // 命中区与底部悬停底板一致：刷新 [18, 114]、重新识别 [124, 284]、添加 [296, 380]。
        if (18.0..=114.0).contains(&dx) {
            return 2;
        }
        if (296.0..=380.0).contains(&dx) {
            return 3;
        }
        if (124.0..=284.0).contains(&dx) && st.rows.iter().any(|r| r.account_retryable) {
            return 6;
        }
    }
    if (398.0 + extra..=436.0 + extra).contains(&dy) {
        if (154.0..=244.0).contains(&dx) {
            return 4;
        }
        if (254.0..=376.0).contains(&dx) {
            return 5;
        }
    }
    0
}

unsafe fn paint_manage(w: HWND, dc: HDC, st: &mut ManageState<'_>) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 18.0, 1.0, p.divider);
    }
    st.canvas.text("窗口管理", [24.0, 20.0, 280.0, 28.0], F_HEAD, p.ink);
    if st.hover == 1 {
        st.canvas.fill([352.0, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [352.0, 17.0, 32.0, 32.0], F_BTN, p.minor);
    let any_elevation = st
        .rows
        .iter()
        .any(|r| r.failed.is_some() && r.needs_elevation);
    let failed_accounts: Vec<&ManageRow> = st
        .rows
        .iter()
        .filter(|r| !r.embedded && r.failed.is_none() && r.account_failure.is_some())
        .collect();
    let status_line = if any_elevation {
        Some(("有窗口需要管理员权限，请返回设置以管理员身份重启".to_owned(), p.danger))
    } else if let Some(first) = failed_accounts.first() {
        let reason = first.account_failure.unwrap_or("");
        let text = if failed_accounts.len() > 1 {
            format!("有 {} 个账号未识别，例如：{reason}", failed_accounts.len())
        } else {
            format!("账号未识别：{reason}")
        };
        Some((text, p.danger))
    } else {
        None
    };
    if let Some((text, color)) = &status_line {
        st.canvas.text(text, [24.0, 56.0, cw - 48.0, 22.0], F_SUB, *color);
    } else {
        st.canvas.text(&st.status, [24.0, 56.0, cw - 48.0, 22.0], F_SUB, p.minor);
    }

    if st.rows.is_empty() {
        // 两行居中短文案：352 DIP 宽度内完整显示，不做硬裁切。
        st.canvas.text(
            "未发现可接入的客户端窗口",
            [24.0, 172.0, cw - 48.0, 24.0],
            F_SUB_C,
            p.ink,
        );
        st.canvas.text(
            "请打开微信、QQ、飞书系或钉钉后，点「刷新列表」",
            [24.0, 202.0, cw - 48.0, 22.0],
            F_SUB_C,
            p.minor,
        );
    } else {
        for (i, row) in st.rows.iter().enumerate() {
            let y = 88.0 + i as f32 * 60.0 - st.scroll;
            if y + 60.0 < 88.0 || y > 334.0 {
                continue;
            }
            st.canvas
                .draw_platform_badge(24.0, y + 15.0, 28.0, row.kind, row.label);
            let text_w = if row.embedded { 244.0 } else { 180.0 };
            st.canvas.text(&row.name, [62.0, y + 10.0, text_w, 22.0], F_ACC, p.ink);
            let state_str = if row.embedded {
                "已接入"
            } else if row.failed.is_some() && row.needs_elevation {
                "需要管理员权限"
            } else if row.failed.is_some() {
                "接入失败"
            } else {
                "独立窗口"
            };
            let sub = if row.failed.is_some() && row.needs_elevation {
                format!("需要管理员权限 · PID {}", row.pid)
            } else if let Some(reason) = row.failed.as_deref() {
                reason.to_owned()
            } else if !row.embedded && row.failed.is_none() && row.account_failure.is_some() {
                format!("账号未识别 · PID {}", row.pid)
            } else {
                format!("{} · {state_str} · PID {}", row.label, row.pid)
            };
            let sub_danger = row.failed.is_some() || row.account_failure.is_some();
            st.canvas.text(
                &sub,
                [62.0, y + 32.0, text_w, 18.0],
                F_SUB,
                if sub_danger { p.danger } else { p.minor },
            );
            let pri_hit = 100 + (i as i32) * 2;
            let loc_hit = pri_hit + 1;
            if !row.embedded {
                st.canvas.fill(
                    [246.0, y + 13.0, 58.0, 32.0],
                    16.0,
                    if st.hover == loc_hit { p.hover } else { p.muted },
                );
                st.canvas.text("定位", [246.0, y + 13.0, 58.0, 32.0], F_SUB_C, p.ink);
            }
            let lbl = if row.embedded {
                "弹出"
            } else if row.failed.is_some() {
                "重试"
            } else {
                "接入"
            };
            st.canvas.fill(
                [312.0, y + 13.0, 64.0, 32.0],
                16.0,
                if st.hover == pri_hit { p.hover } else { p.muted },
            );
            st.canvas.text(lbl, [312.0, y + 13.0, 64.0, 32.0], F_SUB_C, p.ink);
            st.canvas.fill([24.0, y + 59.0, cw - 48.0, 1.0], 0.0, p.divider);
        }
    }

    // 底部遮挡带防止列表文字溢出覆盖底部提示条与动作栏
    st.canvas.fill([1.0, 336.0, cw - 2.0, ch - 337.0], 0.0, p.paper);
    let extra = manage_extra(st.qq_classic_count);
    if st.qq_classic_count > 0 {
        st.canvas
            .draw_qq_classic_banner([24.0, 344.0, cw - 48.0, 52.0], st.qq_classic_count, p);
    }
    if st.hover == 2 {
        st.canvas.fill([18.0, 348.0 + extra, 96.0, 30.0], 14.0, p.hover);
    }
    st.canvas.text("刷新列表", [24.0, 348.0 + extra, 84.0, 30.0], F_MENU, p.accent);
    let retry_count = st.rows.iter().filter(|r| r.account_retryable).count();
    if retry_count > 0 {
        if st.hover == 6 {
            st.canvas.fill([124.0, 348.0 + extra, 160.0, 30.0], 14.0, p.hover);
        }
        let retry_label = if retry_count > 1 {
            format!("重新识别账号 ({retry_count})")
        } else {
            "重新识别账号".to_owned()
        };
        st.canvas.text(
            &retry_label,
            [130.0, 348.0 + extra, 150.0, 30.0],
            F_MENU,
            p.accent,
        );
    }
    if st.hover == 3 {
        st.canvas.fill([296.0, 348.0 + extra, 84.0, 30.0], 14.0, p.hover);
    }
    st.canvas.text("添加账号", [304.0, 348.0 + extra, 72.0, 30.0], F_MENU, p.accent);

    let pending: usize = st.rows.iter().filter(|r| !r.embedded).count();
    st.canvas.fill(
        [154.0, 398.0 + extra, 90.0, 38.0],
        19.0,
        if st.hover == 4 { p.hover } else { p.muted },
    );
    st.canvas.text("返回设置", [154.0, 398.0 + extra, 90.0, 38.0], F_BTN, p.ink);
    let ok_label = if pending > 0 {
        format!("一键接入 ({pending})")
    } else {
        "完成".to_owned()
    };
    st.canvas.fill(
        [254.0, 398.0 + extra, 122.0, 38.0],
        19.0,
        if st.busy {
            p.muted
        } else if st.hover == 5 {
            p.indicator
        } else {
            p.accent
        },
    );
    st.canvas.text(
        &ok_label,
        [254.0, 398.0 + extra, 122.0, 38.0],
        F_BTN,
        if st.busy { p.minor } else { p.on_accent },
    );
    st.canvas.finish(w);
}

unsafe extern "system" fn manage_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut ManageState<'static>;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_manage(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_manage(w, wp as HDC, st);
            return 0;
        }
        ui::DIALOG_REFRESH => {
            let (rows, status, qq_classic_count) = (st.on_action)(ManageAction::Refresh);
            st.rows = rows;
            st.status = status;
            st.qq_classic_count = qq_classic_count;
            sync_dialog_size(w, 400, manage_height_dip(st.qq_classic_count));
            InvalidateRect(w, null(), 0);
            return 0;
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) as i16) as f32;
            let max_s = (st.rows.len() as f32 * 60.0 - 246.0).max(0.0);
            st.scroll = (st.scroll - delta * 0.35).clamp(0.0, max_s);
            InvalidateRect(w, null(), 0);
            return 0;
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(w);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = manage_hit(
                st,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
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
            if st.busy {
                return 0;
            }
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = manage_hit(
                st,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
            match hit {
                1 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                2 => {
                    let (rows, status, qq_classic_count) = (st.on_action)(ManageAction::Refresh);
                    st.rows = rows;
                    st.status = status;
                    st.qq_classic_count = qq_classic_count;
                    sync_dialog_size(w, 400, manage_height_dip(st.qq_classic_count));
                    InvalidateRect(w, null(), 0);
                }
                3 => {
                    st.next = Some(ManageAction::OpenAdd);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                4 => {
                    st.next = Some(ManageAction::BackSettings);
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                5 => {
                    // 仅提交确认这一刻处于独立状态的候选窗口 ID，禁用重复提交
                    let ids: Vec<u64> = st
                        .rows
                        .iter()
                        .filter(|r| !r.embedded)
                        .map(|r| r.id)
                        .collect();
                    if ids.is_empty() {
                        st.done = true;
                        PostMessageW(w, WM_NULL, 0, 0);
                    } else {
                        st.busy = true;
                        InvalidateRect(w, null(), 0);
                        let (rows, status, qq_classic_count) =
                            (st.on_action)(ManageAction::AttachAll(ids));
                        st.busy = false;
                        st.rows = rows;
                        st.status = status;
                        st.qq_classic_count = qq_classic_count;
                        sync_dialog_size(w, 400, manage_height_dip(st.qq_classic_count));
                        InvalidateRect(w, null(), 0);
                    }
                }
                6 => {
                    let ids: Vec<u64> = st
                        .rows
                        .iter()
                        .filter(|r| r.account_retryable)
                        .map(|r| r.id)
                        .collect();
                    if !ids.is_empty() {
                        let (rows, status, qq_classic_count) =
                            (st.on_action)(ManageAction::RetryAccount(ids));
                        st.rows = rows;
                        st.status = status;
                        st.qq_classic_count = qq_classic_count;
                        sync_dialog_size(w, 400, manage_height_dip(st.qq_classic_count));
                        InvalidateRect(w, null(), 0);
                    }
                }
                h if h >= 100 => {
                    let idx = ((h - 100) / 2) as usize;
                    let is_locate = (h - 100) % 2 == 1;
                    if let Some(row) = st.rows.get(idx) {
                        let act = if is_locate {
                            ManageAction::Locate(row.id)
                        } else if row.embedded {
                            ManageAction::Detach(row.id)
                        } else {
                            ManageAction::Attach(row.id)
                        };
                        let (rows, status, qq_classic_count) = (st.on_action)(act);
                        st.rows = rows;
                        st.status = status;
                        st.qq_classic_count = qq_classic_count;
                        sync_dialog_size(w, 400, manage_height_dip(st.qq_classic_count));
                        InvalidateRect(w, null(), 0);
                    }
                }
                _ => {}
            }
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
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_manage(
    host: HWND,
    dark: bool,
    rows: Vec<ManageRow>,
    status: String,
    qq_classic_count: usize,
    on_open: impl FnOnce(HWND),
    on_action: &mut dyn FnMut(ManageAction) -> (Vec<ManageRow>, String, usize),
) -> Option<ManageAction> {
    let Ok(canvas) = Canvas::new() else { return None };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Manage");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(manage_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let (dw, dh) = (scale(400, dpi), scale(manage_height_dip(qq_classic_count), dpi));
    let mut hr = RECT::default();
    GetWindowRect(host, &mut hr);
    let (x, y) = clamp_to_monitor(
        (hr.left + hr.right - dw) / 2,
        (hr.top + hr.bottom - dh) / 2,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let mut state = ManageState {
        dark,
        rows,
        status,
        qq_classic_count,
        scroll: 0.0,
        hover: 0,
        busy: false,
        done: false,
        next: None,
        canvas,
        on_action,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        w!("窗口管理"),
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
    on_open(dlg);
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut ManageState<'_>) as isize);
    apply_rounded_window(dlg, dark, palette(dark));
    let scrim = ui::Scrim::create(host, dlg, dark);
    EnableWindow(host, 0);
    scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(dlg);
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
    state.next
}

// =========================================================================
// 4. 400 DIP 添加账号与具体候选窗口选择弹窗（对齐 orbit.html#add）
// =========================================================================
struct AddState<'a> {
    dark: bool,
    candidates: Vec<ManageRow>,
    qq_classic_count: usize,
    refresh_seq: u32,
    feedback: Option<(String, bool)>,
    hover: i32,
    done: bool,
    canvas: Canvas,
    on_action: &'a mut dyn FnMut(AddAction) -> (Vec<ManageRow>, usize, bool),
}

impl AddState<'_> {
    fn sync_feedback(&mut self) {
        if self.refresh_seq > 0 {
            self.feedback = Some(add_refresh_feedback(
                self.candidates.len(),
                self.qq_classic_count,
                self.refresh_seq,
            ));
        }
    }
}

const ADD_TIP_Y: f32 = 206.0;
const ADD_TIP_H: f32 = 28.0;
const ADD_BANNER_H: f32 = 52.0;
const ADD_TRAY_HINT: &str = "收起到系统托盘的微信/QQ 无法识别，请先打开主窗口";

fn add_banner_h(qq_classic_count: usize) -> f32 {
    if qq_classic_count > 0 {
        ADD_BANNER_H
    } else {
        ADD_TIP_H
    }
}

fn add_section_y(qq_classic_count: usize) -> f32 {
    ADD_TIP_Y + add_banner_h(qq_classic_count) + 12.0
}

fn add_tray_hint_y(qq_classic_count: usize) -> f32 {
    add_section_y(qq_classic_count) + 22.0
}

fn add_list_y(qq_classic_count: usize) -> f32 {
    add_tray_hint_y(qq_classic_count) + 24.0
}

fn add_status_y(qq_classic_count: usize) -> f32 {
    add_list_y(qq_classic_count) + 160.0
}

fn add_footer_y(qq_classic_count: usize) -> f32 {
    add_status_y(qq_classic_count) + 26.0
}

fn add_height_dip(qq_classic_count: usize) -> i32 {
    (add_footer_y(qq_classic_count) + 38.0 + 20.0) as i32
}

fn add_refresh_feedback(
    candidates: usize,
    qq_classic_count: usize,
    refresh_seq: u32,
) -> (String, bool) {
    let prefix = if refresh_seq > 1 {
        format!("已刷新({refresh_seq})")
    } else {
        "已刷新".to_owned()
    };
    if qq_classic_count > 0 {
        let msg = if candidates > 0 {
            format!("{prefix}：待接入 {candidates} 个，另有 {qq_classic_count} 个 QQ 经典模式")
        } else {
            format!("{prefix}：检测到 {qq_classic_count} 个 QQ 经典模式，请切换「效率模式」")
        };
        (msg, true)
    } else if candidates > 0 {
        (format!("{prefix}，发现 {candidates} 个待接入窗口"), false)
    } else {
        (format!("{prefix}，暂未发现窗口（请确认未隐藏到托盘）"), false)
    }
}

// 添加账号弹窗基准宽度（DIP），四张平台卡片横排。
const ADD_W: f32 = 480.0;
const ADD_CARD_W: f32 = 96.0;
const ADD_CARD_X: [f32; 4] = [24.0, 136.0, 248.0, 360.0];

// 1=close, 2=launch wechat, 3=launch qq, 6=launch feishu, 7=launch dingtalk,
// 4=refresh, 5=done, 100+i*2=attach, 100+i*2+1=locate
fn add_hit_raw(candidates_len: usize, qq_classic_count: usize, dx: f32, dy: f32) -> i32 {
    if (ADD_W - 48.0..=ADD_W - 16.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        return 1;
    }
    if (92.0..=196.0).contains(&dy) {
        for (i, &x) in ADD_CARD_X.iter().enumerate() {
            if (x..=x + ADD_CARD_W).contains(&dx) {
                return match i {
                    0 => 2,
                    1 => 3,
                    2 => 6,
                    _ => 7,
                };
            }
        }
    }
    let list_y = add_list_y(qq_classic_count);
    for i in 0..candidates_len.min(3) {
        let y = list_y + i as f32 * 52.0;
        if dy >= y && dy < y + 52.0 {
            if (392.0..=456.0).contains(&dx) && (y + 10.0..=y + 42.0).contains(&dy) {
                return 100 + (i as i32) * 2;
            }
            if (326.0..=384.0).contains(&dx) && (y + 10.0..=y + 42.0).contains(&dy) {
                return 100 + (i as i32) * 2 + 1;
            }
        }
    }
    let footer_y = add_footer_y(qq_classic_count);
    if (footer_y..=footer_y + 38.0).contains(&dy) {
        if (18.0..=114.0).contains(&dx) {
            return 4;
        }
        if (ADD_W - 108.0..=ADD_W - 24.0).contains(&dx) {
            return 5;
        }
    }
    0
}

fn add_hit(st: &AddState<'_>, dx: f32, dy: f32) -> i32 {
    add_hit_raw(st.candidates.len(), st.qq_classic_count, dx, dy)
}

unsafe fn paint_add(w: HWND, dc: HDC, st: &mut AddState<'_>) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 18.0, 1.0, p.divider);
    }
    st.canvas.text("添加账号", [24.0, 20.0, 280.0, 28.0], F_HEAD, p.ink);
    let close_x = cw - 48.0;
    if st.hover == 1 {
        st.canvas.fill([close_x, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [close_x, 17.0, 32.0, 32.0], F_BTN, p.minor);
    st.canvas.text("启动并接入新账号，或选择下方的独立窗口。", [24.0, 56.0, cw - 48.0, 22.0], F_SUB, p.minor);

    for (i, kind) in [Kind::WeChat, Kind::Qq, Kind::Feishu, Kind::DingTalk]
        .into_iter()
        .enumerate()
    {
        let hit = [2, 3, 6, 7][i];
        let x = ADD_CARD_X[i];
        let box_ = [x, 92.0, ADD_CARD_W, 104.0];
        st.canvas.fill(box_, 16.0, if st.hover == hit { p.hover } else { p.muted });
        let label = kind.add_label();
        st.canvas
            .draw_platform_badge(x + (ADD_CARD_W - 36.0) / 2.0, 112.0, 36.0, kind, label);
        st.canvas.text(label, [x, 156.0, ADD_CARD_W, 24.0], F_BTN, p.ink);
    }

    // 双层互斥提示：无经典模式时展示轻量常驻行，检出经典模式时同位展开为黄色引导横幅。
    if st.qq_classic_count > 0 {
        st.canvas.draw_qq_classic_banner(
            [24.0, ADD_TIP_Y, cw - 48.0, ADD_BANNER_H],
            st.qq_classic_count,
            p,
        );
    } else {
        st.canvas
            .draw_qq_efficiency_tip([24.0, ADD_TIP_Y, cw - 48.0, ADD_TIP_H], p);
    }

    let section_y = add_section_y(st.qq_classic_count);
    let tray_hint_y = add_tray_hint_y(st.qq_classic_count);
    let list_y = add_list_y(st.qq_classic_count);
    let status_y = add_status_y(st.qq_classic_count);
    let footer_y = add_footer_y(st.qq_classic_count);

    st.canvas.text("已发现的独立窗口", [24.0, section_y, 240.0, 20.0], F_MENU, p.ink);
    let tray_hint_fg = if p.high_contrast { p.ink } else { p.minor };
    st.canvas.text(
        ADD_TRAY_HINT,
        [24.0, tray_hint_y, cw - 48.0, 18.0],
        F_SUB,
        tray_hint_fg,
    );
    if st.candidates.is_empty() {
        st.canvas.text(
            "暂无待接入窗口，登录后点下方「刷新发现」。",
            [24.0, list_y + 64.0, cw - 48.0, 24.0],
            F_SUB_C,
            p.minor,
        );
    } else {
        for (i, row) in st.candidates.iter().take(3).enumerate() {
            let y = list_y + i as f32 * 52.0;
            st.canvas
                .draw_platform_badge(24.0, y + 12.0, 26.0, row.kind, row.label);
            st.canvas.text(&row.name, [58.0, y + 6.0, 250.0, 22.0], F_ACC, p.ink);
            st.canvas.text(
                &format!("{} · PID {}", row.label, row.pid),
                [58.0, y + 28.0, 250.0, 18.0],
                F_SUB,
                p.minor,
            );
            let att = 100 + (i as i32) * 2;
            let loc = att + 1;
            st.canvas.fill([326.0, y + 10.0, 58.0, 30.0], 15.0, if st.hover == loc { p.hover } else { p.muted });
            st.canvas.text("定位", [326.0, y + 10.0, 58.0, 30.0], F_SUB_C, p.ink);
            st.canvas.fill([392.0, y + 10.0, 64.0, 30.0], 15.0, if st.hover == att { p.indicator } else { p.accent });
            st.canvas.text("接入", [392.0, y + 10.0, 64.0, 30.0], F_SUB_C, p.on_accent);
            st.canvas.fill([24.0, y + 51.0, cw - 48.0, 1.0], 0.0, p.divider);
        }
    }

    if let Some((msg, is_warn)) = &st.feedback {
        let fg = if *is_warn {
            ui::qq_classic_warn_fg(p)
        } else if !st.candidates.is_empty() {
            p.accent
        } else if p.high_contrast {
            p.ink
        } else {
            p.minor
        };
        st.canvas.text(msg, [24.0, status_y, cw - 48.0, 20.0], F_SUB, fg);
    }

    if st.hover == 4 {
        st.canvas.fill([18.0, footer_y, 96.0, 38.0], 19.0, p.hover);
    }
    st.canvas.text("刷新发现", [24.0, footer_y, 84.0, 38.0], F_MENU, p.accent);
    let done_x = cw - 108.0;
    st.canvas.fill([done_x, footer_y, 84.0, 38.0], 19.0, if st.hover == 5 { p.hover } else { p.muted });
    st.canvas.text("完成", [done_x, footer_y, 84.0, 38.0], F_BTN, p.ink);
    st.canvas.finish(w);
}

unsafe extern "system" fn add_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut AddState<'static>;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_add(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_add(w, wp as HDC, st);
            return 0;
        }
        ui::DIALOG_REFRESH => {
            let (rows, qq_classic_count, _) = (st.on_action)(AddAction::Refresh);
            st.candidates = rows;
            st.qq_classic_count = qq_classic_count;
            st.sync_feedback();
            sync_dialog_size(w, ADD_W as i32, add_height_dip(st.qq_classic_count));
            InvalidateRect(w, null(), 0);
            return 0;
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(w);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = add_hit(
                st,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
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
            match add_hit(
                st,
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            ) {
                1 | 5 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                2 => {
                    let (rows, qq_classic_count, close) =
                        (st.on_action)(AddAction::Launch(Kind::WeChat));
                    st.candidates = rows;
                    st.qq_classic_count = qq_classic_count;
                    if close {
                        st.done = true;
                        PostMessageW(w, WM_NULL, 0, 0);
                    } else {
                        st.sync_feedback();
                        sync_dialog_size(w, ADD_W as i32, add_height_dip(st.qq_classic_count));
                        InvalidateRect(w, null(), 0);
                    }
                }
                h @ (3 | 6 | 7) => {
                    let kind = match h {
                        3 => Kind::Qq,
                        6 => Kind::Feishu,
                        _ => Kind::DingTalk,
                    };
                    let (rows, qq_classic_count, close) =
                        (st.on_action)(AddAction::Launch(kind));
                    st.candidates = rows;
                    st.qq_classic_count = qq_classic_count;
                    if close {
                        st.done = true;
                        PostMessageW(w, WM_NULL, 0, 0);
                    } else {
                        st.sync_feedback();
                        sync_dialog_size(w, ADD_W as i32, add_height_dip(st.qq_classic_count));
                        InvalidateRect(w, null(), 0);
                    }
                }
                4 => {
                    let (rows, qq_classic_count, _) = (st.on_action)(AddAction::Refresh);
                    st.candidates = rows;
                    st.qq_classic_count = qq_classic_count;
                    st.refresh_seq = st.refresh_seq.saturating_add(1);
                    st.sync_feedback();
                    sync_dialog_size(w, ADD_W as i32, add_height_dip(st.qq_classic_count));
                    InvalidateRect(w, null(), 0);
                }
                h if h >= 100 => {
                    let idx = ((h - 100) / 2) as usize;
                    let is_locate = (h - 100) % 2 == 1;
                    if let Some(row) = st.candidates.get(idx) {
                        let act = if is_locate {
                            AddAction::Locate(row.id)
                        } else {
                            AddAction::Attach(row.id)
                        };
                        let (rows, qq_classic_count, close) = (st.on_action)(act);
                        st.candidates = rows;
                        st.qq_classic_count = qq_classic_count;
                        if close {
                            st.done = true;
                            PostMessageW(w, WM_NULL, 0, 0);
                        } else {
                            st.sync_feedback();
                            sync_dialog_size(w, ADD_W as i32, add_height_dip(st.qq_classic_count));
                            InvalidateRect(w, null(), 0);
                        }
                    }
                }
                _ => {}
            }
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
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_add(
    host: HWND,
    dark: bool,
    candidates: Vec<ManageRow>,
    qq_classic_count: usize,
    on_open: impl FnOnce(HWND),
    on_action: &mut dyn FnMut(AddAction) -> (Vec<ManageRow>, usize, bool),
) {
    let Ok(canvas) = Canvas::new() else { return };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Add");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(add_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let (dw, dh) = (
        scale(ADD_W as i32, dpi),
        scale(add_height_dip(qq_classic_count), dpi),
    );
    let mut hr = RECT::default();
    GetWindowRect(host, &mut hr);
    let (x, y) = clamp_to_monitor(
        (hr.left + hr.right - dw) / 2,
        (hr.top + hr.bottom - dh) / 2,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let mut state = AddState {
        dark,
        candidates,
        qq_classic_count,
        refresh_seq: 0,
        feedback: None,
        hover: 0,
        done: false,
        canvas,
        on_action,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        w!("添加窗口"),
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
        return;
    }
    on_open(dlg);
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut AddState<'_>) as isize);
    apply_rounded_window(dlg, dark, palette(dark));
    let scrim = ui::Scrim::create(host, dlg, dark);
    EnableWindow(host, 0);
    scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(dlg);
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
}

// =========================================================================
// 5. 400 DIP 快捷键说明弹窗（对齐 orbit.html#keys）
// =========================================================================
struct ShortcutsState {
    dark: bool,
    hover: i32,
    back_to_settings: bool,
    done: bool,
    canvas: Canvas,
}

fn shortcuts_hit(dx: f32, dy: f32) -> i32 {
    if (352.0..=384.0).contains(&dx) && (18.0..=50.0).contains(&dy) {
        1
    } else if (188.0..=278.0).contains(&dx) && (418.0..=456.0).contains(&dy) {
        2
    } else if (288.0..=376.0).contains(&dx) && (418.0..=456.0).contains(&dy) {
        3
    } else {
        0
    }
}

unsafe fn paint_shortcuts(w: HWND, dc: HDC, st: &mut ShortcutsState) {
    let r = rect(w);
    let dpi = GetDpiForWindow(w).max(96);
    if !st.canvas.begin(dc, r, dpi) {
        return;
    }
    let s = 96.0 / dpi as f32;
    let (cw, ch) = (r.right as f32 * s, r.bottom as f32 * s);
    let p = palette(st.dark);
    st.canvas.clear(p.paper);
    if !p.dark || p.high_contrast {
        st.canvas
            .stroke([0.5, 0.5, (cw - 1.0).max(0.0), (ch - 1.0).max(0.0)], 18.0, 1.0, p.divider);
    }
    st.canvas.text("快捷键", [24.0, 20.0, 260.0, 28.0], F_HEAD, p.ink);
    if st.hover == 1 {
        st.canvas.fill([352.0, 18.0, 32.0, 32.0], 16.0, p.hover);
    }
    st.canvas.text("×", [352.0, 17.0, 32.0, 32.0], F_BTN, p.minor);
    st.canvas.text(
        "仅焦点在侧栏时生效，进入聊天后由客户端处理。",
        [24.0, 56.0, cw - 48.0, 20.0],
        F_SUB,
        p.minor,
    );

    let keys = [
        ("只看未读 / 显示全部", "Alt + U"),
        ("下一个未读", "Alt + ↓"),
        ("收展侧栏", "Alt + B"),
        ("打开账号菜单", "Shift + F10"),
        ("修改备注与标识", "F2"),
        ("移动账号顺序", "Ctrl + ↑ / ↓"),
        ("刷新发现窗口", "F5"),
        ("关闭浮层 / 取消", "Esc"),
    ];
    for (i, (label, combo)) in keys.iter().enumerate() {
        let y = 90.0 + i as f32 * 39.0;
        st.canvas.text(label, [24.0, y, 220.0, 38.0], F_MENU, p.ink);
        let kw = (st.canvas.measure_text(combo, F_SUB) + 18.0).max(46.0);
        let kx = cw - 24.0 - kw;
        st.canvas.fill([kx, y + 7.0, kw, 24.0], 6.0, p.muted);
        st.canvas.stroke([kx, y + 7.0, kw, 24.0], 6.0, 1.0, p.divider);
        st.canvas.text(combo, [kx, y + 7.0, kw, 24.0], F_SUB_C, p.ink);
        st.canvas.fill([24.0, y + 38.0, cw - 48.0, 1.0], 0.0, p.divider);
    }

    st.canvas.fill([188.0, 418.0, 90.0, 38.0], 19.0, if st.hover == 2 { p.hover } else { p.muted });
    st.canvas.text("返回设置", [188.0, 418.0, 90.0, 38.0], F_BTN, p.ink);
    st.canvas.fill([288.0, 418.0, 88.0, 38.0], 19.0, if st.hover == 3 { p.indicator } else { p.accent });
    st.canvas.text("完成", [288.0, 418.0, 88.0, 38.0], F_BTN, p.on_accent);
    st.canvas.finish(w);
}

unsafe extern "system" fn shortcuts_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(w, GWLP_USERDATA) as *mut ShortcutsState;
    if ptr.is_null() {
        return DefWindowProcW(w, m, wp, lp);
    }
    let st = &mut *ptr;
    match m {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            paint_shortcuts(w, dc, st);
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_shortcuts(w, wp as HDC, st);
            return 0;
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(w);
            let dpi = GetDpiForWindow(w).max(96) as f32;
            let hit = shortcuts_hit(
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            );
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
            match shortcuts_hit(
                (lp & 0xffff) as i16 as f32 * 96.0 / dpi,
                ((lp >> 16) as i16 as f32) * 96.0 / dpi,
            ) {
                1 | 3 => {
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                2 => {
                    st.back_to_settings = true;
                    st.done = true;
                    PostMessageW(w, WM_NULL, 0, 0);
                }
                _ => {}
            }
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
        _ => {}
    }
    DefWindowProcW(w, m, wp, lp)
}

pub unsafe fn show_shortcuts(host: HWND, dark: bool) -> bool {
    let Ok(canvas) = Canvas::new() else { return false };
    let module = GetModuleHandleW(null());
    let cls = w!("FocusWindow.Shortcuts");
    let wc = WNDCLASSW {
        hInstance: module,
        lpfnWndProc: Some(shortcuts_proc),
        lpszClassName: cls,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = GetDpiForWindow(host).max(96) as i32;
    let (dw, dh) = (scale(400, dpi), scale(476, dpi));
    let mut hr = RECT::default();
    GetWindowRect(host, &mut hr);
    let (x, y) = clamp_to_monitor(
        (hr.left + hr.right - dw) / 2,
        (hr.top + hr.bottom - dh) / 2,
        dw,
        dh,
        POINT {
            x: (hr.left + hr.right) / 2,
            y: (hr.top + hr.bottom) / 2,
        },
    );
    let mut state = ShortcutsState {
        dark,
        hover: 0,
        back_to_settings: false,
        done: false,
        canvas,
    };
    let dlg = CreateWindowExW(
        0,
        cls,
        w!("快捷键"),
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
        return false;
    }
    SetWindowLongPtrW(dlg, GWLP_USERDATA, (&mut state as *mut ShortcutsState) as isize);
    apply_rounded_window(dlg, dark, palette(dark));
    let scrim = ui::Scrim::create(host, dlg, dark);
    EnableWindow(host, 0);
    scrim.show();
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
    SetFocus(dlg);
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
    state.back_to_settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_dialog_layout_and_hit_coordinates() {
        assert_eq!(add_height_dip(0), 536);
        assert_eq!(add_height_dip(1), 560);
        assert_eq!(add_height_dip(3), 560);
        assert_eq!(add_footer_y(0), 478.0);
        assert_eq!(add_footer_y(1), 502.0);
        assert!(add_tray_hint_y(0) >= add_section_y(0) + 20.0);
        assert!(add_list_y(0) >= add_tray_hint_y(0) + 18.0);
        assert_eq!(add_tray_hint_y(1) - add_tray_hint_y(0), 24.0);

        // 公共上部：关闭区在 480 DIP 布局右上角，四张平台卡片横排。
        assert_eq!(add_hit_raw(0, 0, 448.0, 34.0), 1);
        assert_eq!(add_hit_raw(0, 0, 432.0, 18.0), 1);
        assert_eq!(add_hit_raw(0, 0, 464.0, 50.0), 1);
        assert_eq!(add_hit_raw(0, 0, 368.0, 34.0), 0);
        assert_eq!(add_hit_raw(0, 0, 431.0, 34.0), 0);
        assert_eq!(add_hit_raw(0, 0, 100.0, 140.0), 2); // 微信
        assert_eq!(add_hit_raw(0, 0, 290.0, 140.0), 6); // 润工作/飞书系
        assert_eq!(add_hit_raw(0, 0, 160.0, 140.0), 3); // QQ
        assert_eq!(add_hit_raw(0, 0, 400.0, 140.0), 7); // 钉钉

        // qq_classic_count == 0：候选列表与底栏命中（480 DIP 布局）。
        let y0 = add_list_y(0);
        assert_eq!(add_hit_raw(3, 0, 420.0, y0 + 20.0), 100);
        assert_eq!(add_hit_raw(3, 0, 350.0, y0 + 20.0), 101);
        assert_eq!(add_hit_raw(3, 0, 420.0, y0 + 52.0 * 2.0 + 20.0), 104);
        assert_eq!(add_hit_raw(3, 0, 60.0, add_footer_y(0) + 18.0), 4);
        assert_eq!(add_hit_raw(3, 0, 18.0, add_footer_y(0) + 18.0), 4);
        assert_eq!(add_hit_raw(3, 0, 17.0, add_footer_y(0) + 18.0), 0);
        assert_eq!(add_hit_raw(3, 0, 420.0, add_footer_y(0) + 18.0), 5);
        assert_eq!(add_hit_raw(3, 0, 371.0, add_footer_y(0) + 18.0), 0);
        // 常驻托盘提示行与状态行区域不误触按钮
        assert_eq!(add_hit_raw(3, 0, 60.0, add_tray_hint_y(0) + 9.0), 0);
        assert_eq!(add_hit_raw(3, 0, 60.0, add_status_y(0) + 10.0), 0);

        // qq_classic_count > 0：横幅展开后下移 24 DIP，旧底栏坐标不再命中
        let y1 = add_list_y(1);
        assert_eq!(y1 - y0, 24.0);
        assert_eq!(add_hit_raw(2, 1, 420.0, y1 + 20.0), 100);
        assert_eq!(add_hit_raw(2, 1, 350.0, y1 + 52.0 + 20.0), 103);
        assert_eq!(add_hit_raw(2, 1, 60.0, add_footer_y(1) + 18.0), 4);
        assert_eq!(add_hit_raw(2, 1, 420.0, add_footer_y(1) + 18.0), 5);
        assert_eq!(add_hit_raw(2, 1, 60.0, add_tray_hint_y(1) + 9.0), 0);
        assert_eq!(add_hit_raw(2, 1, 60.0, add_footer_y(0) + 10.0), 0);
    }

    #[test]
    fn manage_and_scenario_hit_regions_match_hover_fills() {
        let mut noop_manage = |_: ManageAction| (Vec::new(), String::new(), 0usize);
        let mut manage = unsafe {
            ManageState {
                dark: false,
                rows: vec![ManageRow {
                    id: 1,
                    kind: Kind::WeChat,
                    label: "微信",
                    name: "测试账号".to_owned(),
                    pid: 1,
                    embedded: false,
                    failed: None,
                    needs_elevation: false,
                    account_failure: None,
                    account_retryable: true,
                }],
                status: String::new(),
                qq_classic_count: 0,
                scroll: 0.0,
                hover: 0,
                busy: false,
                done: false,
                next: None,
                canvas: Canvas::new().expect("Canvas::new for ManageState"),
                on_action: &mut noop_manage,
            }
        };
        // 底栏悬停底板：刷新 [18, 114]、重新识别 [124, 284]、添加 [296, 380]。
        assert_eq!(manage_hit(&manage, 18.0, 360.0), 2);
        assert_eq!(manage_hit(&manage, 114.0, 360.0), 2);
        assert_eq!(manage_hit(&manage, 17.0, 360.0), 0);
        assert_eq!(manage_hit(&manage, 124.0, 360.0), 6);
        assert_eq!(manage_hit(&manage, 284.0, 360.0), 6);
        assert_eq!(manage_hit(&manage, 285.0, 360.0), 0);
        assert_eq!(manage_hit(&manage, 296.0, 360.0), 3);
        assert_eq!(manage_hit(&manage, 380.0, 360.0), 3);
        assert_eq!(manage_hit(&manage, 381.0, 360.0), 0);
        manage.rows[0].account_retryable = false;
        assert_eq!(manage_hit(&manage, 200.0, 360.0), 0);
        // QQ 经典模式横幅出现时底栏整体下移 62 DIP。
        manage.qq_classic_count = 1;
        assert_eq!(manage_hit(&manage, 100.0, 348.0 + 62.0 + 15.0), 2);
        assert_eq!(manage_hit(&manage, 100.0, 360.0), 0);

        let mut noop_scenario = |_: HWND, _: ScenarioAction| ScenarioSnap {
            dark: false,
            scenarios: Vec::new(),
            status: None,
        };
        let mut scen = unsafe {
            ScenarioState {
                snap: ScenarioSnap {
                    dark: false,
                    scenarios: desktop::default_scenarios(),
                    status: None,
                },
                hover: 0,
                editing: None,
                draft: desktop::Scenario::default(),
                done: false,
                canvas: Canvas::new().expect("Canvas::new for ScenarioState"),
                on_action: &mut noop_scenario,
            }
        };
        // 列表行：文本止于 x=224，「编辑」底板 [232, 298]、「启动」[300, 374]。
        let y = SCENARIO_LIST_TOP;
        assert_eq!(scenario_hit(&scen, 232.0, y + 14.0), 100);
        assert_eq!(scenario_hit(&scen, 298.0, y + 44.0), 100);
        assert_eq!(scenario_hit(&scen, 224.0, y + 29.0), 0);
        assert_eq!(scenario_hit(&scen, 299.0, y + 29.0), 0);
        assert_eq!(scenario_hit(&scen, 300.0, y + 29.0), 101);
        assert_eq!(scenario_hit(&scen, 374.0, y + 29.0), 101);
        assert_eq!(scenario_hit(&scen, 375.0, y + 29.0), 0);
        // 编辑页：「删除场景」底板 [18, 150]，「取消」[190, 278]，「保存」[288, 376]。
        scen.editing = Some(0);
        let cy = SCENARIO_EDIT_H as f32 - 56.0;
        assert_eq!(scenario_hit(&scen, 18.0, cy + 19.0), 5);
        assert_eq!(scenario_hit(&scen, 150.0, cy + 19.0), 5);
        assert_eq!(scenario_hit(&scen, 151.0, cy + 19.0), 0);
        assert_eq!(scenario_hit(&scen, 190.0, cy + 19.0), 4);
        assert_eq!(scenario_hit(&scen, 278.0, cy + 19.0), 4);
        assert_eq!(scenario_hit(&scen, 288.0, cy + 19.0), 3);
        assert_eq!(scenario_hit(&scen, 376.0, cy + 19.0), 3);
    }

    #[test]
    fn confirm_button_auto_widths_long_labels() {
        // 较长文案（如「全部关闭并退出」）时确认按钮应随文字加宽，且仍与取消按钮、弹窗边缘保持间距。
        let ok_w = confirm_ok_width(105.0);
        assert!(ok_w >= 141.0);
        let (cancel, ok) = confirm_rects(ok_w);
        assert_eq!(ok[0] + ok[2], 376.0);
        assert!(cancel[0] >= 24.0);
        assert!(cancel[0] + cancel[2] < ok[0]);
        assert_eq!(confirm_hit(ok_w, ok[0] + ok[2] - 4.0, 160.0), 3);
        assert_eq!(confirm_hit(ok_w, cancel[0] + 4.0, 160.0), 2);
        // 默认短文案保持原有最小 88 DIP 布局（文字宽 50 时 50+36 < 88，取最小值 88）。
        assert_eq!(confirm_ok_width(50.0), 88.0);
        let (cancel, ok) = confirm_rects(confirm_ok_width(50.0));
        assert_eq!((ok[0], ok[2]), (288.0, 88.0));
        assert_eq!(cancel[0], 194.0);
        unsafe {
            let canvas = Canvas::new().expect("Direct2D canvas for text measurement");
            let tw = canvas.measure_text("全部关闭并退出", F_BTN);
            assert!(tw > 0.0);
            assert!(tw + 24.0 <= confirm_ok_width(tw));
            let (cancel, _) = confirm_rects(confirm_ok_width(tw));
            assert!(cancel[0] >= 24.0);
        }
    }

    #[test]
    fn settings_entry_and_exit_hit_regions_stay_distinct() {
        let snap = SettingsSnap {
            theme: desktop::SYSTEM,
            dark: false,
            collapsed: false,
            autostart: false,
            auto_attach: true,
            auto_check_update: true,
            current_version: String::new(),
            update: updater::UpdateView::Idle,
            status: None,
            needs_elevation: false,
            program_dir: String::new(),
            pending_move: None,
        };
        // 底部按钮整体下移 58 DIP，给「程序位置」一行让位；左右位置与顺序保持不变。
        assert_eq!(settings_hit(&snap, 64.0, 641.0), 3);
        assert_eq!(settings_hit(&snap, 360.0, 641.0), 2);
        // 原 y=583 现在是「程序位置」行：中间不可点，右侧是「更改…」按钮。
        assert_eq!(settings_hit(&snap, 200.0, 583.0), 0);
        assert_eq!(settings_hit(&snap, 358.0, 589.0), 34);
        assert_eq!(settings_hit(&snap, 308.0, 574.0), 34);
        assert_eq!(settings_hit(&snap, 408.0, 604.0), 34);
        assert_eq!(settings_hit(&snap, 307.0, 589.0), 0);
        assert_eq!(settings_hit(&snap, 358.0, 573.0), 0);
        assert_eq!(settings_hit(&snap, 358.0, 605.0), 0);
        assert_eq!(settings_hit(&snap, 32.0, 514.0), 30);
        assert_eq!(settings_hit(&snap, 180.0, 514.0), 31);
        assert_eq!(settings_hit(&snap, 310.0, 514.0), 32);
        // 普通权限下状态行不可点；检测到需要提权时点击状态行执行提权重启。
        assert_eq!(settings_hit(&snap, 200.0, 545.0), 0);
        let mut need = snap.clone();
        need.needs_elevation = true;
        assert_eq!(settings_hit(&need, 200.0, 545.0), 33);
        // 独立的一键「关闭客户端并退出」入口不与其它按钮重叠。
        assert_eq!(settings_hit(&snap, 200.0, 641.0), 4);
        assert_eq!(settings_hit(&snap, 116.0, 641.0), 0);
        assert_eq!(settings_hit(&snap, 312.0, 641.0), 0);
        // 场景列表高度随条数变化，且默认 3 条场景在屏幕内。
        assert_eq!(scenario_list_height(3), 384);
        assert_eq!(scenario_list_height(0), 186);
        assert!(scenario_list_height(SCENARIO_MAX) <= 600);
    }

    #[test]
    fn add_and_manage_feedback_texts_fit_dialog_width() {
        let (none1, warn0) = add_refresh_feedback(0, 0, 1);
        let (none2, _) = add_refresh_feedback(0, 0, 2);
        assert!(!warn0);
        assert_eq!(none1, "已刷新，暂未发现窗口（请确认未隐藏到托盘）");
        assert!(none2.contains("托盘"));
        assert_ne!(none1, none2, "repeated refresh must visibly update feedback");

        let (found1, warn_found) = add_refresh_feedback(3, 0, 1);
        assert!(!warn_found);
        assert!(found1.contains("3"));

        let (classic_only, warn_c1) = add_refresh_feedback(0, 2, 1);
        assert!(warn_c1);
        assert!(classic_only.contains("2") && classic_only.contains("效率模式"));

        let (classic_both, warn_c2) = add_refresh_feedback(3, 2, 2);
        assert!(warn_c2);
        assert!(classic_both.contains("3") && classic_both.contains("2"));

        unsafe {
            let canvas = Canvas::new().expect("Canvas::new");
            let cases = [
                ADD_TRAY_HINT.to_owned(),
                add_refresh_feedback(0, 0, 1).0,
                add_refresh_feedback(0, 0, 99).0,
                add_refresh_feedback(99, 0, 99).0,
                add_refresh_feedback(0, 99, 1).0,
                add_refresh_feedback(0, 99, 99).0,
                add_refresh_feedback(99, 99, 1).0,
                add_refresh_feedback(99, 99, 99).0,
                manage_refresh_status(99, 0),
                manage_refresh_status(99, 99),
            ];
            // 400 DIP 弹窗内左右各 24 DIP 边距 -> 文本区宽 352 DIP
            for text in cases {
                let w = canvas.measure_text(&text, F_SUB);
                println!("dialog F_SUB width: {w:.2} / 352.0 DIP | {text}");
                assert!(
                    w <= 352.0,
                    "dialog status text too wide for 400 DIP dialog ({w} > 352): {text}"
                );
            }
            // 窗口管理空态改为两行居中短文案，每行必须在 352 DIP 文本区内完整显示。
            for text in [
                "未发现可接入的客户端窗口",
                "请打开微信、QQ、飞书系或钉钉后，点「刷新列表」",
            ] {
                let w = canvas.measure_text(text, F_SUB_C);
                println!("manage empty-state width: {w:.2} / 352.0 DIP | {text}");
                assert!(
                    w <= 352.0,
                    "manage empty-state line too wide for 400 DIP dialog ({w} > 352): {text}"
                );
            }
            // 场景列表文本区收窄到 188 DIP（右侧留给编辑/启动按钮）；名称与摘要都启用了省略号裁剪。
            let long_name = "这是一个非常非常长的自定义场景名称用于验证省略号裁剪不会碰到编辑按钮";
            let w = canvas.measure_text(long_name, F_MENU);
            assert!(w > 188.0);
            let max_summary = desktop::Scenario {
                name: String::new(),
                wechat: 5,
                qq: 5,
                feishu: 1,
                dingtalk: 5,
            }
            .summary();
            println!(
                "scenario max summary width: {:.2} / 188.0 DIP | {max_summary}",
                canvas.measure_text(&max_summary, F_SUB)
            );
        }
    }
}
