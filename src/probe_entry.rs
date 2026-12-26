// Diagnostic window only. Never start the app, attach clients, read settings or access the tray.
#[path="probe_baseline.rs"]
mod baseline;

unsafe extern "system" fn lab_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    if m == WM_GETICON && FORCE_CLASS.load(Ordering::Relaxed) == 1 {
        let icon = GetClassLongPtrW(w, if wp == ICON_BIG as usize { GCLP_HICON } else { GCLP_HICONSM });
        return if icon != 0 { icon as isize } else { GetClassLongPtrW(w, GCLP_HICON) as isize };
    }
    DefWindowProcW(w,m,wp,lp)
}
static FORCE_CLASS: AtomicU32 = AtomicU32::new(0);
fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mode=std::env::args().nth(1).unwrap_or_default();
        FORCE_CLASS.store(mode.contains("class") as u32, Ordering::Relaxed);
        let module = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: CS_DBLCLKS, hInstance: module, lpfnWndProc: Some(lab_proc),
            lpszClassName: w!("BadgeLab.TestButton"),
            hIcon: LoadIconW(module, 101 as _), hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 { return; }
        let create = |name| CreateWindowExW(WS_EX_APPWINDOW, wc.lpszClassName, name,
            WS_OVERLAPPEDWINDOW, -8192, -8192, 180, 100, null_mut(), null_mut(), module, null());
        let host = create(w!("BadgeLab"));
        if host.is_null() { return; }
        let ready = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        let mut group: HWND = null_mut();
        let mut count = 0;
        let mut target: Option<(u32,u64)> = None;
        let legacy = mode.starts_with("--baseline");
        let mut old = baseline::TaskbarBadge::new();
        let mut new = notify::TaskbarBadge::new();
        ShowWindow(host, SW_SHOWNOACTIVATE);
        SetTimer(host, 1, 450, None);
        SetTimer(host, 2, 120000, None);
        SetTimer(host, 16, 350, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0)>0 {
            if msg.hwnd != host {
                DispatchMessageW(&msg);
                continue;
            }
            let mut force = false;
            match msg.message {
                m if m == WM_APP+315 => {
                    count = msg.lParam as u32;
                    target = (msg.wParam != 0).then_some((msg.wParam as u32, 1));
                }
                m if m == WM_APP+316 => { ShowWindow(host, SW_HIDE); continue; }
                m if m == WM_APP+317 => {
                    ShowWindow(host, SW_SHOWNOACTIVATE);
                    if !legacy { SetTimer(host, 16, 350, None); }
                    continue;
                }
                m if m == WM_APP+318 && group.is_null() => {
                    group = create(w!("BadgeLab secondary"));
                    ShowWindow(group, SW_SHOWNOACTIVATE);
                    continue;
                }
                m if m == WM_APP+319 && !group.is_null() => {
                    DestroyWindow(group); group = null_mut(); continue;
                }
                WM_TIMER if msg.wParam == 2 => break,
                WM_TIMER if msg.wParam == 1 => {}
                WM_TIMER if msg.wParam == 16 => {
                    KillTimer(host,16);
                    if legacy || IsWindowVisible(host) == 0 { continue; }
                    force = true;
                }
                WM_CLOSE => break,
                m if m == ready => { force = true; }
                _ => { DispatchMessageW(&msg); continue; }
            }
            macro_rules! draw {
                ($tb:expr) => {{
                    $tb.set_client(target);
                    if force { $tb.reapply(host,count); } else { $tb.sync(host,count); }
                }};
            }
            if legacy { draw!(old); } else { draw!(new); }
        }
        if !group.is_null() { DestroyWindow(group); }
        DestroyWindow(host);
    }
}
