// Diagnostic window only. Never start the app, attach clients, read settings or access the tray.
static LEGACY: AtomicU32 = AtomicU32::new(0);
unsafe extern "system" fn lab_proc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    if m == WM_GETICON && FORCE_CLASS.load(Ordering::Relaxed) == 1 {
        let icon = GetClassLongPtrW(w, if wp == ICON_BIG as usize { GCLP_HICON } else { GCLP_HICONSM });
        return if icon != 0 { icon as isize } else { GetClassLongPtrW(w, GCLP_HICON) as isize };
    }
    if m == WM_DESTROY { return 0; }
    if m == WM_SETICON && LEGACY.load(Ordering::Relaxed) != 0 {
        return DefWindowProcW(w,m,wp,lp);
    }
    winproc(w,m,wp,lp)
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
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, 180, 155, 480, 120, null_mut(), null_mut(), module, null());
        let host = create(w!("BadgeLab"));
        if host.is_null() { return; }
        SetWindowPos(host, null_mut(), 180, 155, 480, 120, SWP_FRAMECHANGED | SWP_NOACTIVATE);
        let ready = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        let mut group: HWND = null_mut();
        let mut count = 0;
        let mut target: Option<(u32,u64)> = None;
        let legacy = mode.starts_with("--baseline");
        LEGACY.store(legacy as u32, Ordering::Relaxed);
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
                    SetTimer(host, 16, 350, None);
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
                    if IsWindowVisible(host) == 0 { continue; }
                    force = true;
                }
                WM_CLOSE => break,
                m if m == ready => { force = true; }
                _ => { DispatchMessageW(&msg); continue; }
            }
            let style = GetWindowLongW(host,GWL_STYLE);
            let visible = style as u32 & WS_VISIBLE != 0;
            let dc=GetWindowDC(host);
            if dc.is_null() { std::process::exit(7); }
            let brush=CreateSolidBrush(0x00E4BE31);
            FillRect(dc,&RECT{left:0,top:0,right:480,bottom:80},brush);
            DeleteObject(brush);
            ReleaseDC(host,dc);
            let pending = msg.message == WM_APP+315;
            if pending {
                let title = wide(&format!("BadgeLab - {count}"));
                SetWindowTextW(host,title.as_ptr());
            }
            new.set_client(target);
            if force { new.reapply(host,count); } else { new.sync(host,count); }
            if style != GetWindowLongW(host,GWL_STYLE) { std::process::exit(8); }
            if visible && (pending || force) && !target.is_none() {
                let dc=GetWindowDC(host);
                if dc.is_null() { std::process::exit(11); }
                let mut changed=0;
                for y in 4..36 {
                    for x in (12..468).step_by(6) {
                        let color=GetPixel(dc,x,y);
                        if color==u32::MAX {std::process::exit(9);}
                        if color!=0x00E4BE31 { changed+=1; }
                    }
                }
                let n=GetPropW(host,w!("FrameChecks")) as usize;
                SetPropW(host,w!("FrameChecks"),(n+1) as _);
                if changed>0 {
                    let n=GetPropW(host,w!("FrameErrors")) as usize;
                    SetPropW(host,w!("FrameErrors"),(n+1) as _);
                    SetPropW(host,w!("FramePixels"),changed as usize as _);
                }
                ReleaseDC(host,dc);
            }
        }
        if !group.is_null() { DestroyWindow(group); }
        DestroyWindow(host);
    }
}
