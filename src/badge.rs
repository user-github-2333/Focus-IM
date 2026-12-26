use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use windows_sys::Win32::Storage::Xps::{PrintWindow, PW_CLIENTONLY};

pub const READY: u32 = WM_APP + 2;
pub const QQ_READY: u32 = WM_APP + 8;
pub const RESULT_READY: u32 = WM_APP + 14;
pub const PAUSE_WAIT_TIMEOUT: Duration = Duration::from_millis(300);
// 供 notify.rs 只读快查，由 PRINT_GATE 同步维护。
pub static PAUSED: AtomicBool = AtomicBool::new(false);

struct GateState {
    paused: bool,
    guard_depth: usize,
    paused_hwnds: Vec<(usize, usize)>,
    in_flight: Vec<(usize, usize)>,
}

fn inc_count(list: &mut Vec<(usize, usize)>, key: usize) {
    if let Some((_, count)) = list.iter_mut().find(|(k, _)| *k == key) {
        *count += 1;
    } else {
        list.push((key, 1));
    }
}

fn dec_count(list: &mut Vec<(usize, usize)>, key: usize) {
    if let Some(pos) = list.iter().position(|(k, _)| *k == key) {
        if list[pos].1 <= 1 {
            list.swap_remove(pos);
        } else {
            list[pos].1 -= 1;
        }
    }
}

fn get_count(list: &[(usize, usize)], key: usize) -> usize {
    list.iter()
        .find(|(k, _)| *k == key)
        .map_or(0, |&(_, count)| count)
}

impl GateState {
    fn is_globally_paused(&self) -> bool {
        self.paused || self.guard_depth > 0
    }

    fn is_hwnd_paused(&self, hwnd: usize) -> bool {
        self.is_globally_paused() || get_count(&self.paused_hwnds, hwnd) > 0
    }

    fn in_flight_for(&self, hwnd: usize) -> usize {
        get_count(&self.in_flight, hwnd)
    }

    fn total_in_flight(&self) -> usize {
        self.in_flight.iter().map(|&(_, c)| c).sum()
    }
}

pub(crate) struct PrintGate {
    state: Mutex<GateState>,
    idle: Condvar,
    flag: Option<&'static AtomicBool>,
}

pub(crate) struct PrintWindowGuard<'a> {
    gate: &'a PrintGate,
    hwnd: usize,
}

impl Drop for PrintWindowGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gate.gate_lock();
        dec_count(&mut st.in_flight, self.hwnd);
        if st.in_flight_for(self.hwnd) == 0 {
            self.gate.idle.notify_all();
        }
    }
}

pub(crate) struct PauseGuard<'a> {
    gate: &'a PrintGate,
    hwnd: Option<usize>,
    drained: bool,
}

impl PauseGuard<'_> {
    pub(crate) fn is_drained(&self) -> bool {
        self.drained
    }
}

thread_local! {
    // 按 (PrintGate 地址, 目标 hwnd) 记录本线程重入深度；hwnd 为 None 表示全局暂停。
    // 同线程嵌套 pause_guard / pause_guard_for 不重复等待超时。
    static THREAD_PAUSE_DEPTHS: std::cell::RefCell<Vec<(usize, Option<usize>, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn enter_thread_pause(gate_key: usize, hwnd: Option<usize>) -> bool {
    THREAD_PAUSE_DEPTHS.with(|depths| {
        let mut list = depths.borrow_mut();
        let covered_by_global = hwnd.is_some()
            && list.iter().any(|&(k, h, _)| k == gate_key && h.is_none());
        if let Some((_, _, count)) = list
            .iter_mut()
            .find(|(k, h, _)| *k == gate_key && *h == hwnd)
        {
            *count += 1;
            false
        } else {
            list.push((gate_key, hwnd, 1));
            !covered_by_global
        }
    })
}

fn leave_thread_pause(gate_key: usize, hwnd: Option<usize>) {
    THREAD_PAUSE_DEPTHS.with(|depths| {
        let mut list = depths.borrow_mut();
        if let Some(pos) = list
            .iter()
            .position(|&(k, h, _)| k == gate_key && h == hwnd)
        {
            if list[pos].2 <= 1 {
                list.swap_remove(pos);
            } else {
                list[pos].2 -= 1;
            }
        }
    });
}

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gate.gate_lock();
        if let Some(hwnd) = self.hwnd {
            dec_count(&mut st.paused_hwnds, hwnd);
        } else {
            st.guard_depth = st.guard_depth.saturating_sub(1);
        }
        if let Some(flag) = self.gate.flag {
            flag.store(st.is_globally_paused(), Ordering::Release);
        }
        drop(st);
        leave_thread_pause(self.gate as *const PrintGate as usize, self.hwnd);
    }
}

impl PrintGate {
    #[cfg(test)]
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                paused: false,
                guard_depth: 0,
                paused_hwnds: Vec::new(),
                in_flight: Vec::new(),
            }),
            idle: Condvar::new(),
            flag: None,
        }
    }

    fn set_paused(&self, paused: bool) {
        let mut st = self.gate_lock();
        st.paused = paused;
        if let Some(flag) = self.flag {
            flag.store(st.is_globally_paused(), Ordering::Release);
        }
    }

    fn try_enter_for(&self, hwnd: usize) -> Option<PrintWindowGuard<'_>> {
        let mut st = self.gate_lock();
        if st.is_hwnd_paused(hwnd) {
            return None;
        }
        inc_count(&mut st.in_flight, hwnd);
        // 绝不持锁跨进程调用 PrintWindow，计数登记后立即放锁。
        drop(st);
        Some(PrintWindowGuard { gate: self, hwnd })
    }

    fn pause_guard_inner(&self, hwnd: Option<usize>, timeout: Duration) -> PauseGuard<'_> {
        let mut st = self.gate_lock();
        if let Some(h) = hwnd {
            inc_count(&mut st.paused_hwnds, h);
        } else {
            st.guard_depth += 1;
            if let Some(flag) = self.flag {
                flag.store(true, Ordering::Release);
            }
        }
        let is_outer = enter_thread_pause(self as *const Self as usize, hwnd);
        let busy = |s: &GateState| match hwnd {
            Some(h) => s.in_flight_for(h) > 0,
            None => s.total_in_flight() > 0,
        };
        let drained = if !busy(&st) || !is_outer {
            !busy(&st)
        } else {
            match self.idle.wait_timeout_while(st, timeout, |s| busy(s)) {
                Ok((guard, _)) => !busy(&guard),
                Err(poisoned) => !busy(&poisoned.into_inner().0),
            }
        };
        PauseGuard {
            gate: self,
            hwnd,
            drained,
        }
    }

    fn pause_guard(&self, timeout: Duration) -> PauseGuard<'_> {
        self.pause_guard_inner(None, timeout)
    }

    fn pause_guard_for(&self, hwnd: usize, timeout: Duration) -> PauseGuard<'_> {
        self.pause_guard_inner(Some(hwnd), timeout)
    }

    fn gate_lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

static PRINT_GATE: PrintGate = PrintGate {
    state: Mutex::new(GateState {
        paused: false,
        guard_depth: 0,
        paused_hwnds: Vec::new(),
        in_flight: Vec::new(),
    }),
    idle: Condvar::new(),
    flag: Some(&PAUSED),
};

pub(crate) fn set_paused(paused: bool) {
    PRINT_GATE.set_paused(paused);
}

pub(crate) fn try_enter_print_window_for(hwnd: usize) -> Option<PrintWindowGuard<'static>> {
    PRINT_GATE.try_enter_for(hwnd)
}

#[allow(dead_code)]
pub(crate) fn pause_guard(timeout: Duration) -> PauseGuard<'static> {
    PRINT_GATE.pause_guard(timeout)
}

pub(crate) fn pause_guard_for(hwnd: usize, timeout: Duration) -> PauseGuard<'static> {
    PRINT_GATE.pause_guard_for(hwnd, timeout)
}

pub struct SampleResult {
    pub kind: Kind,
    pub hwnd: usize,
    pub pid: u32,
    pub pane: usize,
    pub generation: u64,
    pub badge: Badge,
    // true 表示来自辅助功能接口（MSAA）而非像素采样；宿主据此切换飞书系的后台检测方式。
    pub accessibility: bool,
}

// 采样结果通道的共享投递口：像素采样线程与账号识别线程（MSAA 读未读数）都经此送到宿主。
static RESULT_TX: Mutex<Option<(mpsc::Sender<SampleResult>, usize)>> = Mutex::new(None);

pub fn deliver(result: SampleResult) {
    if let Ok(guard) = RESULT_TX.lock() {
        if let Some((tx, owner)) = guard.as_ref() {
            if tx.send(result).is_ok() {
                unsafe {
                    PostMessageW(*owner as HWND, RESULT_READY, 0, 0);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    None,
    Dot,
    Count(u32),
}

impl Badge {
    pub fn from_lparam(lp: isize) -> Self {
        if lp < 0 {
            Self::Dot
        } else if lp > 0 {
            Self::Count(lp as u32)
        } else {
            Self::None
        }
    }
}

pub struct Request {
    pub kind: Kind,
    pub hwnd: usize,
    pub pid: u32,
    pub pane: usize,
    pub generation: u64,
    pub root: usize,
    pub allow_full: bool,
}

impl Request {
    unsafe fn current(&self) -> bool {
        let (w, pane, root) = (self.hwnd as HWND, self.pane as HWND, self.root as HWND);
        if GetParent(w) != pane || GetParent(pane) != root {
            return false;
        }
        if !self.allow_full {
            return true;
        }
        let dpi = GetDpiForWindow(w).clamp(96, 480) as i32;
        let mut pt = POINT {
            x: 40 * dpi / 96,
            y: match self.kind {
                Kind::Qq => 55 * dpi / 96,
                // 飞书系与钉钉左侧「消息」导航行都位于约 120 DIP 高处。
                Kind::Feishu | Kind::DingTalk => 120 * dpi / 96,
                Kind::WeChat => 80 * dpi / 96,
            },
        };
        IsWindowVisible(pane) != 0
            && IsIconic(root) == 0
            && ClientToScreen(w, &mut pt) != 0
            && ScreenToClient(root, &mut pt) != 0
            && ChildWindowFromPointEx(root, pt, CWP_SKIPINVISIBLE) == pane
    }
}

const TW: usize = 8;
const TH: usize = 12;

pub(crate) struct Templates {
    items: Vec<(char, [f32; TW * TH], f32)>,
}

fn normalize_patch(raw: &[f32], w: usize, h: usize) -> [f32; TW * TH] {
    let mut out = [0.0f32; TW * TH];
    if w == 0 || h == 0 {
        return out;
    }
    for ty in 0..TH {
        let sy = (ty as f32 + 0.5) * h as f32 / TH as f32 - 0.5;
        let y0 = sy.floor().clamp(0.0, (h - 1) as f32) as usize;
        let y1 = (y0 + 1).min(h - 1);
        let fy = (sy - y0 as f32).clamp(0.0, 1.0);
        for tx in 0..TW {
            let sx = (tx as f32 + 0.5) * w as f32 / TW as f32 - 0.5;
            let x0 = sx.floor().clamp(0.0, (w - 1) as f32) as usize;
            let x1 = (x0 + 1).min(w - 1);
            let fx = (sx - x0 as f32).clamp(0.0, 1.0);
            let v00 = raw[y0 * w + x0];
            let v10 = raw[y0 * w + x1];
            let v01 = raw[y1 * w + x0];
            let v11 = raw[y1 * w + x1];
            let top = v00 * (1.0 - fx) + v10 * fx;
            let bot = v01 * (1.0 - fx) + v11 * fx;
            out[ty * TW + tx] = top * (1.0 - fy) + bot * fy;
        }
    }
    let mean = out.iter().sum::<f32>() / (TW * TH) as f32;
    let mut norm = 0.0f32;
    for v in &mut out {
        *v -= mean;
        norm += *v * *v;
    }
    let inv = if norm > 1e-6 { 1.0 / norm.sqrt() } else { 0.0 };
    for v in &mut out {
        *v *= inv;
    }
    out
}

impl Templates {
    pub(crate) unsafe fn build() -> Self {
        let mut items = Vec::new();
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Self { items };
        }
        let (bw, bh) = (32i32, 32i32);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bw,
                biHeight: -bh,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        if bmp.is_null() {
            DeleteDC(dc);
            return Self { items };
        }
        let old_bmp = SelectObject(dc, bmp);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00ffffff);
        for (face, height, weight) in [
            (w!("Microsoft YaHei UI"), -12, 400),
            (w!("Microsoft YaHei UI"), -12, 600),
            (w!("Segoe UI"), -12, 400),
            (w!("Segoe UI"), -12, 600),
            (w!("Arial"), -11, 700),
        ] {
            let font = CreateFontW(height, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 4, 0, face);
            if font.is_null() {
                continue;
            }
            let old_font = SelectObject(dc, font as _);
            for ch in ['0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '+'] {
                let buf = std::slice::from_raw_parts_mut(ptr.cast::<u32>(), (bw * bh) as usize);
                buf.fill(0);
                let mut r = RECT {
                    left: 0,
                    top: 0,
                    right: bw,
                    bottom: bh,
                };
                let u = [ch as u16];
                DrawTextW(
                    dc,
                    u.as_ptr(),
                    1,
                    &mut r,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                GdiFlush();
                let (mut x0, mut x1, mut y0, mut y1) = (bw as usize, 0usize, bh as usize, 0usize);
                for y in 0..bh as usize {
                    for x in 0..bw as usize {
                        let b = (buf[y * bw as usize + x] & 0xff) as u8;
                        if b > 30 {
                            x0 = x0.min(x);
                            x1 = x1.max(x);
                            y0 = y0.min(y);
                            y1 = y1.max(y);
                        }
                    }
                }
                if x1 >= x0 && y1 >= y0 {
                    let (cw, ch_h) = (x1 - x0 + 1, y1 - y0 + 1);
                    let mut raw = Vec::with_capacity(cw * ch_h);
                    for y in y0..=y1 {
                        for x in x0..=x1 {
                            raw.push((buf[y * bw as usize + x] & 0xff) as f32 / 255.0);
                        }
                    }
                    let aspect = cw as f32 / ch_h as f32;
                    items.push((ch, normalize_patch(&raw, cw, ch_h), aspect));
                }
            }
            SelectObject(dc, old_font);
            DeleteObject(font as _);
        }
        SelectObject(dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(dc);
        Self { items }
    }

    fn classify(&self, raw: &[f32], w: usize, h: usize) -> Option<(char, f32)> {
        let patch = normalize_patch(raw, w, h);
        let aspect = w as f32 / h.max(1) as f32;
        let mut best: Option<(char, f32)> = None;
        for &(ch, ref tmpl, t_aspect) in &self.items {
            let dot: f32 = patch.iter().zip(tmpl.iter()).map(|(a, b)| a * b).sum();
            let aspect_penalty = (aspect - t_aspect).abs() * 0.28;
            let score = dot - aspect_penalty;
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((ch, score));
            }
        }
        best
    }
}

#[derive(Default)]
struct QueueState {
    pending: Vec<Request>,
    closed: bool,
}

impl QueueState {
    fn push(&mut self, req: Request) {
        if let Some(slot) = self
            .pending
            .iter_mut()
            .find(|r| r.hwnd == req.hwnd && r.pane == req.pane)
        {
            *slot = req;
        } else {
            self.pending.push(req);
        }
    }

    fn pop(&mut self) -> Option<Request> {
        if self.pending.is_empty() {
            None
        } else {
            Some(self.pending.remove(0))
        }
    }
}

pub struct Sender {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
}

impl Sender {
    pub fn send(&self, req: Request) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            if !q.closed {
                q.push(req);
                cvar.notify_one();
            }
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.closed = true;
            cvar.notify_one();
        }
    }
}

pub fn worker(host: HWND) -> (Sender, Receiver<SampleResult>) {
    let owner = host as usize;
    let shared = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
    let worker_shared = Arc::clone(&shared);
    let (out_tx, out_rx) = mpsc::channel::<SampleResult>();
    if let Ok(mut guard) = RESULT_TX.lock() {
        *guard = Some((out_tx.clone(), owner));
    }
    std::thread::spawn(move || {
        let templates = unsafe { Templates::build() };
        let (lock, cvar) = &*worker_shared;
        loop {
            let job = {
                let Ok(mut q) = lock.lock() else {
                    break;
                };
                while q.pending.is_empty() && !q.closed {
                    q = match cvar.wait(q) {
                        Ok(guard) => guard,
                        Err(_) => return,
                    };
                }
                if q.closed && q.pending.is_empty() {
                    break;
                }
                let Some(job) = q.pop() else {
                    continue;
                };
                job
            };
            if PAUSED.load(Ordering::Relaxed) {
                continue;
            }
            unsafe {
                let hwnd = job.hwnd as HWND;
                let mut pid = 0;
                if GetWindowThreadProcessId(hwnd, &mut pid) == 0
                    || job.pid != pid
                    || IsHungAppWindow(hwnd) != 0
                    || !job.current()
                {
                    continue;
                }
                if let Some(badge) = sample(hwnd, job.kind, job.allow_full, &templates) {
                    if job.current() {
                        if out_tx
                            .send(SampleResult {
                                kind: job.kind,
                                hwnd: job.hwnd,
                                pid: job.pid,
                                pane: job.pane,
                                generation: job.generation,
                                badge,
                                accessibility: false,
                            })
                            .is_ok()
                        {
                            PostMessageW(owner as _, RESULT_READY, 0, 0);
                        }
                    }
                }
            }
        }
    });
    (Sender { shared }, out_rx)
}

fn is_hw_render_class(name: &str) -> bool {
    name.starts_with("MMUIRenderSubWindow") && name != "MMUIRenderSubWindow"
}

// 返回 (left, top, right, bottom)，单位均为相对客户区的物理像素。
fn badge_roi(kind: Kind, dpi: i32) -> (i32, i32, i32, i32) {
    let px = |n: i32| (n * dpi + 48) / 96;
    match kind {
        // 保持 top=56 兼容微信 4.0/4.1，下沿扩至 132 覆盖 4.2 聊天红点并距通讯录红点(142)留 10 DIP 隔离。
        Kind::WeChat => (px(20), px(56), px(76), px(132)),
        // QQ NT 96 DPI 的消息角标中心约 (42, 55)，位于微信采样范围上方。
        Kind::Qq => (px(20), px(40), px(64), px(74)),
        // 飞书系左侧「消息」导航行：实测润工作角标中心约 (158, 117) DIP，通用/旧布局约 (171, 125) DIP；
        // 行本身约在 y=102..134 DIP。旧实现把 96 当成 bottom，只采到 78..96 DIP，完全错过真实角标。
        // 这里收紧到 y=100..140 DIP，既覆盖两个角标中心，也不把下方「日历」导航行的红点误算成消息未读。
        // 右沿截到 190 DIP，避开右侧模块栏/会话列表里同样显示数字的角标。
        Kind::Feishu => (px(0), px(100), px(190), px(140)),
        // 钉钉左侧「消息」导航项在 120 DPI 下约 (10,128)-(165,170) 物理像素；
        // 旧实现把 60 当成 bottom 导致区域倒置，恒不采样。这里按 top=98、bottom=158 覆盖。
        Kind::DingTalk => (px(0), px(98), px(140), px(158)),
    }
}

fn sample_wechat(
    has_sub: bool,
    is_hw_sub: bool,
    allow_full: bool,
    mut cap_sub: impl FnMut() -> Option<Badge>,
    mut cap_main: impl FnMut() -> Option<Badge>,
    mut cap_composed: impl FnMut() -> Option<Badge>,
) -> Option<Badge> {
    let mut cap_client = || {
        if has_sub {
            cap_sub().or_else(&mut cap_main)
        } else {
            cap_main()
        }
    };
    if is_hw_sub && allow_full {
        return cap_composed().or_else(cap_client);
    }
    match cap_client() {
        Some(b @ (Badge::Dot | Badge::Count(_))) => Some(b),
        Some(Badge::None) if allow_full => match cap_composed() {
            Some(b @ (Badge::Dot | Badge::Count(_))) => Some(b),
            _ => Some(Badge::None),
        },
        Some(Badge::None) => Some(Badge::None),
        None if allow_full => cap_composed(),
        None => None,
    }
}

fn find_wechat_badge_row_with(
    has_sub: bool,
    is_hw_sub: bool,
    mut grab_sub: impl FnMut() -> Option<Vec<u32>>,
    mut grab_main: impl FnMut() -> Option<Vec<u32>>,
    mut grab_composed: impl FnMut() -> Option<Vec<u32>>,
    mut find_in_strip: impl FnMut(&[u32]) -> Option<usize>,
) -> Option<usize> {
    let mut grab_client = || {
        if has_sub {
            grab_sub().or_else(&mut grab_main)
        } else {
            grab_main()
        }
    };
    if is_hw_sub {
        return grab_composed()
            .or_else(grab_client)
            .and_then(|s| find_in_strip(&s));
    }
    grab_client()
        .and_then(|s| find_in_strip(&s))
        .or_else(|| grab_composed().and_then(|s| find_in_strip(&s)))
}

unsafe fn find_render_subwindow_info(w: HWND) -> Option<(HWND, i32, i32, bool)> {
    unsafe extern "system" fn visit(child: HWND, data: LPARAM) -> i32 {
        let mut cls = [0u16; 64];
        let len = GetClassNameW(child, cls.as_mut_ptr(), cls.len() as i32);
        let name = String::from_utf16_lossy(&cls[..len as usize]);
        if !name.starts_with("MMUIRenderSubWindow") {
            return 1;
        }
        let mut r = RECT::default();
        if GetClientRect(child, &mut r) != 0 && r.right >= 100 && r.bottom >= 100 {
            *(data as *mut (HWND, bool)) = (child, is_hw_render_class(&name));
            return 0;
        }
        1
    }
    let mut found: (HWND, bool) = (null_mut(), false);
    EnumChildWindows(w, Some(visit), &mut found as *mut (HWND, bool) as _);
    let (sub, is_hw) = found;
    if sub.is_null() {
        return None;
    }
    let (mut p_main, mut p_sub) = (POINT::default(), POINT::default());
    if ClientToScreen(w, &mut p_main) == 0 || ClientToScreen(sub, &mut p_sub) == 0 {
        return Some((sub, 0, 0, is_hw));
    }
    Some((sub, p_sub.x - p_main.x, p_sub.y - p_main.y, is_hw))
}

// 查找微信 4.x 内部的实际渲染子窗口（MMUIRenderSubWindow / MMUIRenderSubWindowHW）及其相对主窗口客户区的偏移。
pub(crate) unsafe fn find_render_subwindow(w: HWND) -> Option<(HWND, i32, i32)> {
    find_render_subwindow_info(w).map(|(sub, ox, oy, _)| (sub, ox, oy))
}

// ClientToScreen 在原坐标上累加窗口偏移，每次校验都必须从客户区原点开始。
fn same_origin(expected: POINT, translate: impl FnOnce(&mut POINT) -> bool) -> bool {
    let mut current = POINT::default();
    translate(&mut current) && current.x == expected.x && current.y == expected.y
}

#[test]
fn origin_check_does_not_accumulate_sidebar_or_monitor_offset() {
    let expected = POINT { x: 110, y: -212 };
    for _ in 0..3 {
        assert!(same_origin(expected, |p| {
            p.x += 110;
            p.y -= 212;
            true
        }));
    }
    assert!(!same_origin(expected, |p| { p.x += 111; p.y -= 212; true }));
    assert!(!same_origin(POINT::default(), |_| false));
}

// 飞书系和钉钉仅在可见区域读取角标窄条。遮挡、移位时放弃，绝不回退 PrintWindow。
unsafe fn visible_strip(
    w: HWND,
    dc: HDC,
    (left, top, right, bottom): (i32, i32, i32, i32),
    dpi: i32,
    rows: &[Option<(i32, i32, i32, i32)>],
) -> Option<Vec<u32>> {
    let mut origin = POINT::default();
    if ClientToScreen(w, &mut origin) == 0 {
        return None;
    }
    let (sl, st, sr, sb) = (
        origin.x + left,
        origin.y + top,
        origin.x + right,
        origin.y + bottom,
    );
    let (vx, vy) = (
        GetSystemMetrics(SM_XVIRTUALSCREEN),
        GetSystemMetrics(SM_YVIRTUALSCREEN),
    );
    let (vw, vh) = (
        GetSystemMetrics(SM_CXVIRTUALSCREEN),
        GetSystemMetrics(SM_CYVIRTUALSCREEN),
    );
    if sl < vx || st < vy || sr > vx + vw || sb > vy + vh {
        return None;
    }
    let belongs = |x: i32, y: i32| {
        let hit = WindowFromPoint(POINT { x, y });
        hit == w || (!hit.is_null() && IsChild(w, hit) != 0)
    };
    let uncovered = || {
        // 采样框左沿贴着客户区边缘，会被宿主的 6 DIP 边缘缩放层（兄弟窗）压住；
        // 校验点向内缩 8 DIP，既能确认角标区未被其它窗口遮挡，也不会误判成被遮挡。
        let inset = if rows.is_empty() { (8 * dpi + 48) / 96 } else { 1 };
        let (il, it, ir, ib) = (sl + inset, st + inset, sr - 1 - inset, sb - 1 - inset);
        let cx = (sl + sr) / 2;
        let cy = (st + sb) / 2;
        [(il, it), (ir, it), (il, ib), (ir, ib), (cx, cy)]
            .into_iter()
            .all(|(x, y)| belongs(x, y))
            && rows.iter().flatten().all(|&(l, t, r, b)| {
                let cy = st + (t + b) / 2 - top;
                [l, (l + r) / 2, r - 1].iter().all(|x| belongs(sl + x - left, cy))
            })
    };
    let stable = || same_origin(origin, |p| ClientToScreen(w, p) != 0);
    if !uncovered() || !stable() {
        return None;
    }
    let (tl, tt, tr, tb) = (0, 0, right - left, bottom - top);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: tr,
            biHeight: -tb,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    if bmp.is_null() {
        return None;
    }
    let old = SelectObject(dc, bmp);
    std::slice::from_raw_parts_mut(ptr.cast::<u32>(), (tr * tb) as usize).fill(0);
    let mut out = None;
    let screen = GetDC(null_mut());
    if !screen.is_null() {
        let ready = IntersectClipRect(dc, tl, tt, tr, tb) > 1;
        let blit = ready
            && BitBlt(
                dc,
                tl,
                tt,
                tr - tl,
                tb - tt,
                screen,
                sl,
                st,
                SRCCOPY,
            ) != 0
            && GdiFlush() != 0
            && uncovered()
            && stable();
        ReleaseDC(null_mut(), screen);
        if blit {
            let mut pixels = Vec::with_capacity(((tr - tl) * (tb - tt)) as usize);
            for y in tt..tb {
                let row = ptr.cast::<u32>().add((y * tr + tl) as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(row, (tr - tl) as usize));
            }
            out = Some(pixels);
        }
    }
    SelectObject(dc, old);
    DeleteObject(bmp);
    out
}

// 按客户区坐标裁剪并只读取左上角消息图标的角标区，不落盘。
// 注意 badge_roi 返回 (left, top, right, bottom)，不是宽高，避免再次漏掉飞书系/钉钉角标。
unsafe fn sample(w: HWND, kind: Kind, allow_full: bool, templates: &Templates) -> Option<Badge> {
    let dpi = GetDpiForWindow(w).clamp(96, 480) as i32;
    let (left, top, right, bottom) = badge_roi(kind, dpi);
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() {
        return None;
    }
    let capture = |target: HWND, flags: u32, ox: i32, oy: i32| -> Option<Badge> {
        let (tl, tt, tr, tb) = (left - ox, top - oy, right - ox, bottom - oy);
        if tl < 0 || tt < 0 || tr <= tl || tb <= tt {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tr,
                biHeight: -tb,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        if bmp.is_null() {
            return None;
        }
        let old = SelectObject(dc, bmp);
        let len = (tr * tb) as usize;
        std::slice::from_raw_parts_mut(ptr.cast::<u32>(), len).fill(0);
        let out = if IntersectClipRect(dc, tl, tt, tr, tb) > 1 {
            let printed = if let Some(_pw) = try_enter_print_window_for(w as usize) {
                PrintWindow(target, dc, flags) != 0 && GdiFlush() != 0
            } else {
                false
            };
            if printed {
                let mut pixels = Vec::with_capacity(((tr - tl) * (tb - tt)) as usize);
                for y in tt..tb {
                    let row = ptr.cast::<u32>().add((y * tr + tl) as usize);
                    pixels.extend_from_slice(std::slice::from_raw_parts(row, (tr - tl) as usize));
                }
                detect(&pixels, (tr - tl) as usize, dpi as usize, templates)
            } else {
                None
            }
        } else {
            None
        };
        SelectObject(dc, old);
        DeleteObject(bmp);
        out
    };
    // QQ 的 D3D 窗口仅在合成帧中绘制角标。读取前后都校验容器归属。
    let composed = || capture(w, PW_CLIENTONLY | PW_RENDERFULLCONTENT, 0, 0);
    let result = match kind {
        Kind::Qq if allow_full => composed(),
        Kind::Qq => capture(w, PW_CLIENTONLY, 0, 0),
        // 飞书系只走屏幕 BitBlt：返回 None 时调用方保留上一次未读结果，绝不回退 PrintWindow。
        Kind::Feishu if allow_full => visible_strip(w, dc, (left, top, right, bottom), dpi, &[])
            .and_then(|pixels| detect(&pixels, (right - left) as usize, dpi as usize, templates)),
        Kind::Feishu => None,
        Kind::DingTalk if allow_full => {
            composed().or_else(|| capture(w, PW_CLIENTONLY, 0, 0))
        }
        Kind::DingTalk => capture(w, PW_CLIENTONLY, 0, 0),
        Kind::WeChat => {
            let sub = find_render_subwindow_info(w);
            sample_wechat(
                sub.is_some(),
                sub.is_some_and(|(_, _, _, is_hw)| is_hw),
                allow_full,
                || sub.and_then(|(s, ox, oy, _)| capture(s, PW_CLIENTONLY, ox, oy)),
                || capture(w, PW_CLIENTONLY, 0, 0),
                composed,
            )
        }
    };
    DeleteDC(dc);
    result
}

// 仅在窄条缓冲内按每行头像右上角小块查找第一个带红色数字角标的非免打扰会话。
// 同时接受模板识别出的 Badge::Count 与“大红圆 + 内部白色笔画”几何特征，避免抗锯齿漏判且 100% 排除 8x8 纯小红点。
fn is_numbered_red_badge(pixels: &[u32], width: usize, dpi: usize, templates: &Templates) -> bool {
    if matches!(detect(pixels, width, dpi, templates), Some(Badge::Count(_))) {
        return true;
    }
    let mut red = 0usize;
    let (mut x0, mut x1, mut y0, mut y1) = (width, 0usize, usize::MAX, 0usize);
    for (i, &p) in pixels.iter().enumerate() {
        if is_badge_red(p) {
            let (x, y) = (i % width, i / width);
            x0 = x0.min(x);
            x1 = x1.max(x);
            y0 = y0.min(y);
            y1 = y1.max(y);
            red += 1;
        }
    }
    if red == 0 || x1 <= x0 + 2 || y1 <= y0 + 2 {
        return false;
    }
    let (dx, dy) = (x1 - x0 + 1, y1 - y0 + 1);
    let min_side = (11 * dpi) / 96;
    let max_w = (36 * dpi) / 96;
    let max_h = (24 * dpi) / 96;
    if dx < min_side || dy < min_side || dx > max_w || dy > max_h || red * 100 < dx * dy * 25 {
        return false;
    }
    let mut bright = 0usize;
    for y in (y0 + 1)..y1 {
        for x in (x0 + 1)..x1 {
            let [b, g, r, _] = pixels[y * width + x].to_le_bytes();
            if r > 170 && g.min(b) >= 132 {
                bright += 1;
            }
        }
    }
    bright >= 5
}

fn find_badge_row_in_strip(
    strip: &[u32],
    strip_w: usize,
    strip_h: usize,
    origin: (i32, i32),
    boxes: &[Option<(i32, i32, i32, i32)>],
    dpi: usize,
    templates: &Templates,
) -> Option<usize> {
    let mut patch = Vec::new();
    for (idx, item) in boxes.iter().enumerate() {
        let Some((l, t, r, b)) = *item else {
            continue;
        };
        let x0 = (l - origin.0).max(0) as usize;
        let y0 = (t - origin.1).max(0) as usize;
        let x1 = (r - origin.0).min(strip_w as i32).max(0) as usize;
        let y1 = (b - origin.1).min(strip_h as i32).max(0) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let pw = x1 - x0;
        patch.clear();
        patch.reserve(pw * (y1 - y0));
        for y in y0..y1 {
            let row_start = y * strip_w + x0;
            patch.extend_from_slice(&strip[row_start..row_start + pw]);
        }
        if is_numbered_red_badge(&patch, pw, dpi, templates) {
            return Some(idx);
        }
    }
    None
}

// 微信 4.x 会话列表 UIA 文本未标注单条未读时，仅采样非免打扰可见行头像右上角窄条角标区（不落盘、不读聊天区）。
pub(crate) unsafe fn find_wechat_badge_row(
    w: HWND,
    rows: &[(i32, i32, i32, i32)],
    templates: &Templates,
) -> Option<usize> {
    // 实测微信 4.x 会话头像右上角角标中心在相对行左上角 (48, 14) DIP；避开 y>=28 头像中下部图案。
    find_row_badge(w, Kind::WeChat, rows, (34, 3, 66, 26), templates)
}

// 负偏移相对于行的右边或下边。识别与点击后复核使用完全相同的像素范围。
fn row_badge_box(
    (l, t, r, b): (i32, i32, i32, i32),
    (x, y, x2, y2): (i32, i32, i32, i32),
    dpi: i32,
) -> (i32, i32, i32, i32) {
    let edge = |lo: i32, hi: i32, d: i32| {
        let offset = (d.abs() * dpi + 48) / 96;
        if d < 0 { hi - offset } else { lo + offset }
    };
    (edge(l, r, x), edge(t, b, y), edge(l, r, x2), edge(t, b, y2))
}

#[test]
fn session_badges_follow_the_correct_edge_at_scaled_dpi() {
    assert_eq!(row_badge_box((144, 92, 384, 152), (-52, 20, -6, 52), 96),
        (332, 112, 378, 144));
    assert_eq!(row_badge_box((180, 115, 480, 190), (-52, 20, -6, 52), 120),
        (415, 140, 472, 180));
    assert_eq!(row_badge_box((168, 64, 420, 126), (34, 6, 62, 28), 96),
        (202, 70, 230, 92));
}

// 必须拿到正常的可见帧才能确认数字消失。接口失败、遮挡或纯色空帧均返回未确认。
pub(crate) unsafe fn visible_row_cleared(
    w: HWND,
    row: (i32, i32, i32, i32),
    offsets: (i32, i32, i32, i32),
    templates: &Templates,
) -> bool {
    let (l, t, r, b) = row;
    let dpi = GetDpiForWindow(w).clamp(96, 480) as i32;
    let rect @ (x, y, x2, y2) = row_badge_box(row, offsets, dpi);
    if x < l || x2 > r || y < t || y2 > b || x2 <= x || y2 <= y {
        return false;
    }
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() { return false; }
    let frame = visible_strip(w, dc, rect, dpi, &[Some(rect)]);
    DeleteDC(dc);
    frame.is_some_and(|p| {
        p.windows(2).any(|v| (v[0] & 0xffffff) != (v[1] & 0xffffff))
            && !is_numbered_red_badge(&p, (x2 - x) as usize, dpi as usize, templates)
    })
}

pub(crate) unsafe fn find_row_badge(
    w: HWND,
    kind: Kind,
    rows: &[(i32, i32, i32, i32)],
    badge: (i32, i32, i32, i32),
    templates: &Templates,
) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let mut client = RECT::default();
    if GetClientRect(w, &mut client) == 0 || client.right <= 0 || client.bottom <= 0 {
        return None;
    }
    let dpi = GetDpiForWindow(w).clamp(96, 480) as i32;
    let mut boxes = Vec::with_capacity(rows.len());
    let (mut min_l, mut min_t, mut max_r, mut max_b) = (i32::MAX, i32::MAX, 0i32, 0i32);
    for &row @ (l, t, r, b) in rows {
        let (bl, bt, br, bb) = row_badge_box(row, badge, dpi);
        let bl = bl.max(l).clamp(0, client.right);
        let bt = bt.max(t).clamp(0, client.bottom);
        let br = br.min(r).clamp(0, client.right);
        let bb = bb.min(b).clamp(0, client.bottom);
        if br > bl + 4 && bb > bt + 4 {
            min_l = min_l.min(bl);
            min_t = min_t.min(bt);
            max_r = max_r.max(br);
            max_b = max_b.max(bb);
            boxes.push(Some((bl, bt, br, bb)));
        } else {
            boxes.push(None);
        }
    }
    if min_l >= max_r || min_t >= max_b {
        return None;
    }
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() {
        return None;
    }
    let find = |strip: &[u32]| {
        find_badge_row_in_strip(
            strip,
            (max_r - min_l) as usize,
            (max_b - min_t) as usize,
            (min_l, min_t),
            &boxes,
            dpi as usize,
            templates,
        )
    };
    // 点击目标必须与用户眼前的内容一致，不能使用可能已过期的后台帧。
    if matches!(kind, Kind::Feishu | Kind::DingTalk) {
        let pixels = visible_strip(w, dc, (min_l, min_t, max_r, max_b), dpi, &boxes);
        DeleteDC(dc);
        return pixels.as_deref().and_then(find);
    }
    let grab = |target: HWND, flags: u32, ox: i32, oy: i32| -> Option<Vec<u32>> {
        let (tl, tt, tr, tb) = (min_l - ox, min_t - oy, max_r - ox, max_b - oy);
        if tl < 0 || tt < 0 || tr <= tl || tb <= tt {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tr,
                biHeight: -tb,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        if bmp.is_null() {
            return None;
        }
        let old = SelectObject(dc, bmp);
        let len = (tr * tb) as usize;
        std::slice::from_raw_parts_mut(ptr.cast::<u32>(), len).fill(0);
        let sw = (tr - tl) as usize;
        let sh = (tb - tt) as usize;
        let mut out = None;
        let printed = if IntersectClipRect(dc, tl, tt, tr, tb) > 1 {
            if let Some(_pw) = try_enter_print_window_for(w as usize) {
                PrintWindow(target, dc, flags) != 0 && GdiFlush() != 0
            } else {
                false
            }
        } else {
            false
        };
        if printed {
            let mut pixels = Vec::with_capacity(sw * sh);
            for y in tt..tb {
                let row = ptr.cast::<u32>().add((y * tr + tl) as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(row, sw));
            }
            if let Some(&first) = pixels.first() {
                if pixels.iter().any(|&p| (p & 0xffffff) != (first & 0xffffff)) {
                    out = Some(pixels);
                }
            }
        }
        SelectObject(dc, old);
        DeleteObject(bmp);
        out
    };
    let sub = find_render_subwindow_info(w);
    let result = find_wechat_badge_row_with(
        sub.is_some(),
        sub.is_some_and(|(_, _, _, is_hw)| is_hw),
        || sub.and_then(|(s, ox, oy, _)| grab(s, PW_CLIENTONLY, ox, oy)),
        || grab(w, PW_CLIENTONLY, 0, 0),
        || grab(w, PW_CLIENTONLY | PW_RENDERFULLCONTENT, 0, 0),
        find,
    );
    DeleteDC(dc);
    result
}

fn is_badge_red(p: u32) -> bool {
    let [b, g, r, _] = p.to_le_bytes();
    r > 190 && g < 128 && b < 145 && r.saturating_sub(g) > 95 && g.abs_diff(b) < 65
}

fn recognize_count(
    pixels: &[u32],
    stride: usize,
    bbox: (usize, usize, usize, usize),
    templates: &Templates,
) -> Option<u32> {
    let (x0, x1, y0, y1) = bbox;
    let bw = x1 - x0 + 1;
    let bh = y1 - y0 + 1;
    if bw < 7 || bh < 7 {
        return None;
    }
    // 去掉红圆外缘 1px，避免外侧亮背景混入数字统计。
    let ix0 = x0 + 1;
    let ix1 = x1 - 1;
    let iy0 = y0 + 1;
    let iy1 = y1 - 1;
    let iw = ix1 - ix0 + 1;
    let ih = iy1 - iy0 + 1;
    // 每行红色圆角边界的左右跨度：只有落在红色实心角标内部（左右均被红底包住）的亮像素
    // 才是白色数字；圆角外/背景（如 QQ 效率模式浅色 #F5F5F5 底）不能计入，否则会被切出额外“字符”。
    let mut row_span = vec![(usize::MAX, 0usize); bh];
    for ry in 0..bh {
        let row = (y0 + ry) * stride;
        for x in x0..=x1 {
            if is_badge_red(pixels[row + x]) {
                let span = &mut row_span[ry];
                span.0 = span.0.min(x);
                span.1 = span.1.max(x);
            }
        }
    }

    let mut mask = vec![0.0f32; iw * ih];
    let mut col_sum = vec![0.0f32; iw];
    let mut bright_px = 0usize;
    for y in 0..ih {
        let (rl, rr) = row_span[iy0 + y - y0];
        if rl == usize::MAX {
            continue;
        }
        for x in 0..iw {
            let ax = ix0 + x;
            if ax < rl || ax > rr {
                continue;
            }
            let [b, g, r, _] = pixels[(iy0 + y) * stride + ax].to_le_bytes();
            let v = g.min(b);
            if r > 170 && v >= 132 {
                let a = ((v as f32 - 115.0) / 140.0).clamp(0.0, 1.0);
                mask[y * iw + x] = a;
                col_sum[x] += a;
                bright_px += 1;
            }
        }
    }
    if bright_px < 4 {
        return None;
    }
    // 按列投影切分字符段
    let mut segs: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (x, &sum) in col_sum.iter().enumerate() {
        if sum >= 0.35 {
            if start.is_none() {
                start = Some(x);
            }
        } else if let Some(s) = start.take() {
            segs.push((s, x - 1));
        }
    }
    if let Some(s) = start {
        segs.push((s, iw - 1));
    }
    if segs.is_empty() || segs.len() > 4 {
        return None;
    }
    let mut chars = String::new();
    for (sx0, sx1) in segs {
        let (mut ry0, mut ry1) = (ih, 0usize);
        for y in 0..ih {
            for x in sx0..=sx1 {
                if mask[y * iw + x] >= 0.15 {
                    ry0 = ry0.min(y);
                    ry1 = ry1.max(y);
                }
            }
        }
        if ry1 < ry0 {
            continue;
        }
        let cw = sx1 - sx0 + 1;
        let ch = ry1 - ry0 + 1;
        if ch < 3 {
            continue;
        }
        let mut patch = Vec::with_capacity(cw * ch);
        for y in ry0..=ry1 {
            for x in sx0..=sx1 {
                patch.push(mask[y * iw + x]);
            }
        }
        if let Some((c, score)) = templates.classify(&patch, cw, ch) {
            if score >= 0.35 {
                chars.push(c);
            }
        }
    }
    if chars.is_empty() {
        return None;
    }
    if chars.ends_with('+') {
        let prefix = chars.trim_end_matches('+');
        if let Ok(n) = prefix.parse::<u32>() {
            return Some(if n >= 99 { 100 } else { n.max(1) });
        }
        return Some(100);
    }
    chars
        .parse::<u32>()
        .ok()
        .filter(|&n| n > 0)
        .map(|n| n.min(100))
}

// 按红色连通域判定角标并识别数字，防止头像红像素与聊天角标合并误杀；空白帧不能作为已读依据。
fn detect(pixels: &[u32], width: usize, dpi: usize, templates: &Templates) -> Option<Badge> {
    if width == 0 || pixels.len() < width {
        return None;
    }
    let height = pixels.len() / width;
    let total = width * height;
    let mut total_red = 0usize;
    let mut contrast = false;
    let first = pixels[0] & 0xffffff;
    for &p in &pixels[..total] {
        contrast |= (p & 0xffffff) != first;
        if is_badge_red(p) {
            total_red += 1;
        }
    }
    if !contrast {
        return None;
    }
    if total_red == 0 {
        return Some(Badge::None);
    }
    let max_badge_area = ((40 * dpi) / 96).max(1) * ((24 * dpi) / 96).max(1);
    if total_red * 2 > total && total_red > max_badge_area {
        return Some(Badge::None);
    }

    let mut visited = vec![false; total];
    let mut queue = Vec::with_capacity(64);
    let target_y = (height * 55) / 100;
    let mut best_count: Option<((usize, usize), u32)> = None;
    let mut best_dot: Option<(usize, usize)> = None;

    for start in 0..total {
        if visited[start] || !is_badge_red(pixels[start]) {
            continue;
        }
        visited[start] = true;
        queue.clear();
        queue.push(start);
        let (mut x0, mut x1, mut y0, mut y1) = (width, 0usize, height, 0usize);
        let mut comp_red = 0usize;
        let mut head = 0usize;
        while head < queue.len() {
            let idx = queue[head];
            head += 1;
            let (x, y) = (idx % width, idx / width);
            x0 = x0.min(x);
            x1 = x1.max(x);
            y0 = y0.min(y);
            y1 = y1.max(y);
            comp_red += 1;
            // 允许 1px 抗锯齿/笔画间隙（切比雪夫距离 <= 2），绝不跨越头像与聊天角标间 15+px 间隙。
            let nx0 = x.saturating_sub(2);
            let nx1 = (x + 2).min(width - 1);
            let ny0 = y.saturating_sub(2);
            let ny1 = (y + 2).min(height - 1);
            for ny in ny0..=ny1 {
                let row = ny * width;
                for nx in nx0..=nx1 {
                    let nidx = row + nx;
                    if !visited[nidx] && is_badge_red(pixels[nidx]) {
                        visited[nidx] = true;
                        queue.push(nidx);
                    }
                }
            }
        }
        let (dx, dy) = (x1 - x0 + 1, y1 - y0 + 1);
        let valid_shape = (4 * dpi..=40 * dpi).contains(&(dx * 96))
            && (4 * dpi..=24 * dpi).contains(&(dy * 96))
            && comp_red * 100 >= dx * dy * 25
            && dx * 2 >= dy
            && dx <= dy * 4;
        if !valid_shape {
            continue;
        }
        let cy = (y0 + y1) / 2;
        let rank = (cy.abs_diff(target_y), dx * dy);
        if let Some(n) = recognize_count(pixels, width, (x0, x1, y0, y1), templates) {
            if best_count.is_none_or(|(r, _)| rank < r) {
                best_count = Some((rank, n));
            }
        } else if best_dot.is_none_or(|r| rank < r) {
            best_dot = Some(rank);
        }
    }

    if let Some((_, n)) = best_count {
        Some(Badge::Count(n))
    } else if best_dot.is_some() {
        Some(Badge::Dot)
    } else {
        Some(Badge::None)
    }
}

#[test]
fn dot_empty_and_blank_frames() {
    let templates = unsafe { Templates::build() };
    let mut b = vec![0x202024; 56 * 68];
    assert_eq!(detect(&b, 56, 96, &templates), None);
    b[10] = 0xffffff;
    assert_eq!(detect(&b, 56, 96, &templates), Some(Badge::None));
    // 仅有孤立红噪点不得误报为红点。
    b[3700] = 0xfa5151;
    assert_eq!(detect(&b, 56, 96, &templates), Some(Badge::None));
    // 合法红点与远处孤立噪点共存时，连通域分离不再误杀红点。
    for y in 16..24 {
        b[y * 56 + 12..y * 56 + 20].fill(0xfa5151);
    }
    assert_eq!(detect(&b, 56, 96, &templates), Some(Badge::Dot));
    // 超出角标尺寸上限的大红块不得误报。
    let mut big = vec![0x202024; 56 * 76];
    big[0] = 0x2a2a2c;
    for y in 10..40 {
        big[y * 56 + 4..y * 56 + 50].fill(0xfa5151);
    }
    assert_eq!(detect(&big, 56, 96, &templates), Some(Badge::None));
}

#[test]
fn sample_wechat_strategy_handles_hw_stale_and_soft_recheck() {
    assert!(is_hw_render_class("MMUIRenderSubWindowHW"));
    assert!(is_hw_render_class("MMUIRenderSubWindowGPU"));
    assert!(!is_hw_render_class("MMUIRenderSubWindow"));
    assert!(!is_hw_render_class("Chrome_WidgetWin_1"));

    // 1) 硬渲染子窗 + allow_full=true：直接优先 composed()，不被 PW_CLIENTONLY 陈旧 Badge::None 短路。
    let (mut sub_calls, mut main_calls, mut comp_calls) = (0, 0, 0);
    let got = sample_wechat(
        true,
        true,
        true,
        || {
            sub_calls += 1;
            Some(Badge::None)
        },
        || {
            main_calls += 1;
            Some(Badge::None)
        },
        || {
            comp_calls += 1;
            Some(Badge::Count(8))
        },
    );
    assert_eq!(got, Some(Badge::Count(8)));
    assert_eq!((sub_calls, main_calls, comp_calls), (0, 0, 1));

    // 2) 硬渲染子窗 + allow_full=true：composed() 明确无未读时直接采信，不回退陈旧子窗。
    let (mut sub_calls, mut comp_calls) = (0, 0);
    let got = sample_wechat(
        true,
        true,
        true,
        || {
            sub_calls += 1;
            Some(Badge::Count(8))
        },
        || None,
        || {
            comp_calls += 1;
            Some(Badge::None)
        },
    );
    assert_eq!(got, Some(Badge::None));
    assert_eq!((sub_calls, comp_calls), (0, 1));

    // 3) 硬渲染子窗 + allow_full=true 且 composed() 返回 None（无 DWM 降级）：回退 sub -> main。
    let (mut sub_calls, mut main_calls, mut comp_calls) = (0, 0, 0);
    let got = sample_wechat(
        true,
        true,
        true,
        || {
            sub_calls += 1;
            None
        },
        || {
            main_calls += 1;
            Some(Badge::Dot)
        },
        || {
            comp_calls += 1;
            None
        },
    );
    assert_eq!(got, Some(Badge::Dot));
    assert_eq!((sub_calls, main_calls, comp_calls), (1, 1, 1));

    // 4) 硬渲染子窗 + allow_full=false：绝不调 composed()，仅走 client 通道。
    let mut comp_calls = 0;
    let got = sample_wechat(
        true,
        true,
        false,
        || Some(Badge::None),
        || None,
        || {
            comp_calls += 1;
            Some(Badge::Count(8))
        },
    );
    assert_eq!(got, Some(Badge::None));
    assert_eq!(comp_calls, 0);

    // 5) 软渲染子窗 + allow_full=true：PW_CLIENTONLY 返回陈旧 Badge::None 时调 composed() 复核。
    let mut comp_calls = 0;
    let got = sample_wechat(
        true,
        false,
        true,
        || Some(Badge::None),
        || None,
        || {
            comp_calls += 1;
            Some(Badge::Count(8))
        },
    );
    assert_eq!(got, Some(Badge::Count(8)));
    assert_eq!(comp_calls, 1);

    // 6) 软渲染子窗 + allow_full=true：composed() 返回 None（无 DWM 隔离桌面）时保留原 Badge::None。
    let got = sample_wechat(true, false, true, || Some(Badge::None), || None, || None);
    assert_eq!(got, Some(Badge::None));

    // 7) 软渲染子窗已检出角标时不额外调 composed()；无子窗时 main 返回 Badge::None 也走 composed() 复核。
    let mut comp_calls = 0;
    let got = sample_wechat(
        true,
        false,
        true,
        || Some(Badge::Dot),
        || None,
        || {
            comp_calls += 1;
            Some(Badge::Count(9))
        },
    );
    assert_eq!(got, Some(Badge::Dot));
    assert_eq!(comp_calls, 0);

    let got = sample_wechat(
        false,
        false,
        true,
        || unreachable!("no subwindow"),
        || Some(Badge::None),
        || Some(Badge::Dot),
    );
    assert_eq!(got, Some(Badge::Dot));
}

#[test]
fn find_wechat_badge_row_strategy_handles_hw_and_stale_recheck() {
    // 1) 硬渲染子窗优先 composed，不调 PW_CLIENTONLY 子窗。
    let (mut sub_calls, mut comp_calls) = (0, 0);
    let row = find_wechat_badge_row_with(
        true,
        true,
        || {
            sub_calls += 1;
            Some(vec![0])
        },
        || None,
        || {
            comp_calls += 1;
            Some(vec![2])
        },
        |s| (s[0] == 2).then_some(2),
    );
    assert_eq!(row, Some(2));
    assert_eq!((sub_calls, comp_calls), (0, 1));

    // 2) 硬渲染子窗 composed 抓空时回退 sub -> main。
    let (mut sub_calls, mut main_calls) = (0, 0);
    let row = find_wechat_badge_row_with(
        true,
        true,
        || {
            sub_calls += 1;
            None
        },
        || {
            main_calls += 1;
            Some(vec![1])
        },
        || None,
        |s| (s[0] == 1).then_some(1),
    );
    assert_eq!(row, Some(1));
    assert_eq!((sub_calls, main_calls), (1, 1));

    // 3) 软渲染子窗首次 PW_CLIENTONLY 返回陈旧无角标 strip（find 返回 None），必须回退 composed 复核。
    let (mut sub_calls, mut comp_calls) = (0, 0);
    let row = find_wechat_badge_row_with(
        true,
        false,
        || {
            sub_calls += 1;
            Some(vec![0])
        },
        || None,
        || {
            comp_calls += 1;
            Some(vec![3])
        },
        |s| (s[0] == 3).then_some(3),
    );
    assert_eq!(row, Some(3));
    assert_eq!((sub_calls, comp_calls), (1, 1));

    // 4) 软渲染子窗首次已命中时不再调 composed。
    let mut comp_calls = 0;
    let row = find_wechat_badge_row_with(
        true,
        false,
        || Some(vec![1]),
        || None,
        || {
            comp_calls += 1;
            Some(vec![2])
        },
        |s| (s[0] == 1).then_some(1),
    );
    assert_eq!(row, Some(1));
    assert_eq!(comp_calls, 0);
}

#[test]
fn real_wechat_digit_one_and_multi_digits() {
    let templates = unsafe { Templates::build() };
    // 来自真实微信 4.x 侧栏 96 DPI 截图的 15×15 红色数字「1」角标点阵
    let art = [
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
    let (w, h) = (56usize, 68usize);
    let mut buf = vec![0x1f1f20u32; w * h];
    buf[0] = 0x2a2a2c;
    for (dy, row) in art.iter().enumerate() {
        for (dx, ch) in row.chars().enumerate() {
            let px = match ch {
                '.' => 0xfa5151,
                '+' => 0xfca8a8,
                '#' => 0xffffff,
                _ => continue,
            };
            buf[(20 + dy) * w + (14 + dx)] = px;
        }
    }
    assert_eq!(detect(&buf, w, 96, &templates), Some(Badge::Count(1)));
}

#[test]
fn wechat_strip_picks_first_numbered_badge_and_skips_dot() {
    let templates = unsafe { Templates::build() };
    let (sw, sh) = (36usize, 195usize);
    let mut strip = vec![0x1f1f20u32; sw * sh];
    strip[0] = 0x2a2a2c;
    // 第 0 行：空白已读；第 1 行：纯红点（如服务号通知，不应命中）；第 2 行：红色数字「1」（应命中）。
    for y in 72..80 {
        strip[y * sw + 14..y * sw + 22].fill(0xfa5151);
    }
    let art = [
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
    for (dy, row) in art.iter().enumerate() {
        for (dx, ch) in row.chars().enumerate() {
            let px = match ch {
                '.' => 0xfa5151,
                '+' => 0xfca8a8,
                '#' => 0xffffff,
                _ => continue,
            };
            strip[(136 + dy) * sw + (10 + dx)] = px;
        }
    }
    let boxes = [
        Some((100, 81, 136, 110)),
        Some((100, 146, 136, 175)),
        Some((100, 211, 136, 240)),
    ];
    assert_eq!(
        find_badge_row_in_strip(&strip, sw, sh, (100, 81), &boxes, 96, &templates),
        Some(2)
    );
}

#[test]
fn queue_coalesces_by_hwnd_and_pane() {
    let make = |hwnd, pane, generation, allow_full| Request {
        kind: Kind::WeChat,
        hwnd,
        pid: 100,
        pane,
        generation,
        root: 1,
        allow_full,
    };
    let mut q = QueueState::default();
    for g in 1..=20 {
        q.push(make(1, 10, g, g % 2 == 0));
        if g <= 10 {
            q.push(make(2, 20, g, false));
        }
    }
    assert_eq!(q.pending.len(), 2);
    let first = q.pop().unwrap();
    assert_eq!((first.hwnd, first.pane, first.generation, first.allow_full), (1, 10, 20, true));
    let second = q.pop().unwrap();
    assert_eq!((second.hwnd, second.pane, second.generation), (2, 20, 10));
    assert!(q.pop().is_none());
}

#[test]
fn print_gate_drains_in_flight_and_times_out_safely() {
    let gate = PrintGate::new();
    let g1 = gate.try_enter_for(1).expect("g1 enter");
    let g2 = gate.try_enter_for(2).expect("g2 enter");
    std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(35));
            drop(g1);
        });
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            drop(g2);
        });
        let start = std::time::Instant::now();
        let pause = gate.pause_guard(Duration::from_millis(400));
        assert!(pause.drained);
        assert!(start.elapsed() >= Duration::from_millis(60));
        assert!(gate.try_enter_for(1).is_none());
        drop(pause);
    });

    // 嵌套持久暂停（WM_ENTERSIZEMOVE / client_drag）时，pause_guard 退出不得提前恢复。
    gate.set_paused(true);
    let nested = gate.pause_guard(Duration::from_millis(50));
    assert!(nested.drained);
    drop(nested);
    assert!(gate.try_enter_for(1).is_none());
    gate.set_paused(false);

    // 模拟卡住的 in_flight：有限超时返回且不死锁。
    let stuck = gate.try_enter_for(1).expect("stuck enter");
    let timeout_pause = gate.pause_guard(Duration::from_millis(40));
    assert!(!timeout_pause.is_drained());
    assert!(gate.try_enter_for(1).is_none());
    drop(timeout_pause);
    drop(stuck);
    assert!(gate.try_enter_for(1).is_some());
}

#[test]
fn nested_pause_guards_wait_once_and_report_drained() {
    let gate = PrintGate::new();
    let stuck = gate.try_enter_for(1).expect("in_flight enter");
    let start = std::time::Instant::now();
    let outer = gate.pause_guard(PAUSE_WAIT_TIMEOUT);
    let inner1 = gate.pause_guard(PAUSE_WAIT_TIMEOUT);
    let inner2 = gate.pause_guard(PAUSE_WAIT_TIMEOUT);
    let elapsed = start.elapsed();
    assert!(!outer.is_drained());
    assert!(!inner1.is_drained());
    assert!(!inner2.is_drained());
    assert!(
        elapsed >= Duration::from_millis(250) && elapsed < Duration::from_millis(600),
        "nested pause_guards should wait only once (~300ms), got {elapsed:?}"
    );
    assert!(gate.try_enter_for(1).is_none());
    drop(inner2);
    assert!(gate.try_enter_for(1).is_none());
    drop(inner1);
    assert!(gate.try_enter_for(1).is_none());
    drop(outer);

    // 跨线程并发调用仍独立等待，不跳过阻塞保护。
    let other_elapsed = std::thread::scope(|s| {
        s.spawn(|| {
            let t = std::time::Instant::now();
            let other = gate.pause_guard(Duration::from_millis(120));
            assert!(!other.is_drained());
            t.elapsed()
        })
        .join()
        .unwrap()
    });
    assert!(other_elapsed >= Duration::from_millis(90));

    drop(stuck);
    let t = std::time::Instant::now();
    let ready = gate.pause_guard(PAUSE_WAIT_TIMEOUT);
    assert!(ready.is_drained());
    assert!(t.elapsed() < Duration::from_millis(100));
}

#[test]
fn print_gate_isolates_pause_and_wait_by_hwnd() {
    const A: usize = 0x1001;
    const B: usize = 0x2002;
    let gate = PrintGate::new();
    let stuck_a = gate.try_enter_for(A).expect("A enter");

    // B 窗不被 A 窗在飞 PrintWindow 阻塞，且 A 窗暂停期间 B 窗仍可正常进入。
    let t_b = std::time::Instant::now();
    let pause_b = gate.pause_guard_for(B, Duration::from_millis(300));
    assert!(pause_b.is_drained());
    assert!(t_b.elapsed() < Duration::from_millis(80));
    drop(pause_b);

    // A 窗自身有限超时返回 false，且同线程嵌套只等待一次超时。
    let t_a = std::time::Instant::now();
    let outer_a = gate.pause_guard_for(A, Duration::from_millis(40));
    let inner_a = gate.pause_guard_for(A, Duration::from_millis(300));
    assert!(!outer_a.is_drained());
    assert!(!inner_a.is_drained());
    assert!(
        t_a.elapsed() >= Duration::from_millis(30) && t_a.elapsed() < Duration::from_millis(200),
        "nested pause_guard_for(A) should wait only once, got {:?}",
        t_a.elapsed()
    );
    assert!(gate.try_enter_for(A).is_none());
    assert!(gate.try_enter_for(B).is_some());
    drop(inner_a);
    assert!(gate.try_enter_for(A).is_none());
    drop(outer_a);
    drop(stuck_a);
    assert!(gate.pause_guard_for(A, Duration::from_millis(40)).is_drained());
    assert!(gate.pause_guard(Duration::from_millis(40)).is_drained());
}

#[cfg(test)]
unsafe fn render_badge_for_test(text: &str, bg: u32) -> Vec<u32> {
    let (w, h) = (56usize, 68usize);
    let dc = CreateCompatibleDC(null_mut());
    assert!(!dc.is_null());
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    assert!(!bmp.is_null());
    let old_bmp = SelectObject(dc, bmp);
    std::slice::from_raw_parts_mut(ptr.cast::<u32>(), w * h).fill(bg);
    let bw = match text.chars().count() {
        0 | 1 => 16,
        2 => 23,
        _ => 29,
    };
    let bh = 16;
    let x0 = (w as i32 - bw) / 2;
    let y0 = (h as i32 - bh) / 2;
    let red = CreateSolidBrush(0x005151fa);
    let old_brush = SelectObject(dc, red as _);
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    RoundRect(dc, x0, y0, x0 + bw, y0 + bh, 16, 16);
    if !text.is_empty() {
        let font = CreateFontW(-12, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 4, 0, w!("Segoe UI"));
        let old_font = SelectObject(dc, font as _);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00ffffff);
        let mut r = RECT {
            left: x0,
            top: y0,
            right: x0 + bw,
            bottom: y0 + bh,
        };
        let u: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            dc,
            u.as_ptr(),
            u.len() as i32,
            &mut r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(dc, old_font);
        DeleteObject(font as _);
    }
    GdiFlush();
    let mut out = std::slice::from_raw_parts(ptr.cast::<u32>(), w * h).to_vec();
    out[0] = bg.wrapping_add(0x050505);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(red as _);
    SelectObject(dc, old_bmp);
    DeleteObject(bmp);
    DeleteDC(dc);
    out
}

#[test]
fn qq_light_background_badge_corners_not_misread() {
    let templates = unsafe { Templates::build() };
    // 真实 QQ 效率模式侧栏为浅色 #F5F5F5 底；微信既有用例为深色 #1f1f20 底。
    // 红圆角外的浅色背景不能当成白色数字像素，否则单个「1」会被切出额外段并误判为多位数字。
    let art = [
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
    for bg in [0xf5f5f5u32, 0xffffffu32, 0x1f1f20u32] {
        let (w, h) = (56usize, 68usize);
        let mut buf = vec![bg; w * h];
        buf[0] = bg.wrapping_add(0x050505);
        for (dy, row) in art.iter().enumerate() {
            for (dx, ch) in row.chars().enumerate() {
                let px = match ch {
                    '.' => 0xfa5151,
                    '+' => 0xfca8a8,
                    '#' => 0xffffff,
                    _ => continue,
                };
                buf[(20 + dy) * w + (14 + dx)] = px;
            }
        }
        assert_eq!(
            detect(&buf, w, 96, &templates),
            Some(Badge::Count(1)),
            "single digit on bg {bg:#x} must stay 1"
        );
    }
}

#[cfg(test)]
unsafe fn render_sidebar_and_crop_wechat_roi(
    bg: u32,
    red_avatar: bool,
    badge: Option<(i32, i32, &str)>,
    extra_red_rect: Option<(i32, i32, i32, i32)>,
) -> (Vec<u32>, usize) {
    let (cw, ch) = (80usize, 170usize);
    let dc = CreateCompatibleDC(null_mut());
    assert!(!dc.is_null());
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: cw as i32,
            biHeight: -(ch as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    assert!(!bmp.is_null());
    let old_bmp = SelectObject(dc, bmp);
    std::slice::from_raw_parts_mut(ptr.cast::<u32>(), cw * ch).fill(bg);
    let red = CreateSolidBrush(0x005151fa);
    let old_brush = SelectObject(dc, red as _);
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    if red_avatar {
        // 微信 4.2 头像实测位于 y = 43..77 DIP，其下半截 y = 56..77 落入 ROI 上沿。
        FillRect(
            dc,
            &RECT {
                left: 18,
                top: 43,
                right: 52,
                bottom: 77,
            },
            red,
        );
    }
    if let Some((l, t, r, b)) = extra_red_rect {
        FillRect(
            dc,
            &RECT {
                left: l,
                top: t,
                right: r,
                bottom: b,
            },
            red,
        );
    }
    if let Some((bx, by, text)) = badge {
        let bw = match text.chars().count() {
            0 | 1 => 15,
            2 => 22,
            _ => 28,
        };
        let bh = 15;
        RoundRect(dc, bx, by, bx + bw, by + bh, bh, bh);
        if !text.is_empty() {
            let font = CreateFontW(-11, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 4, 0, w!("Segoe UI"));
            let old_font = SelectObject(dc, font as _);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00ffffff);
            let mut r = RECT {
                left: bx,
                top: by,
                right: bx + bw,
                bottom: by + bh,
            };
            let u: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(
                dc,
                u.as_ptr(),
                u.len() as i32,
                &mut r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(dc, old_font);
            DeleteObject(font as _);
        }
    }
    GdiFlush();
    let full = std::slice::from_raw_parts(ptr.cast::<u32>(), cw * ch);
    let (l, t, r, b) = badge_roi(Kind::WeChat, 96);
    let rw = (r - l) as usize;
    let rh = (b - t) as usize;
    let mut roi = Vec::with_capacity(rw * rh);
    for y in t as usize..b as usize {
        roi.extend_from_slice(&full[y * cw + l as usize..y * cw + r as usize]);
    }
    roi[0] = bg.wrapping_add(0x050505);
    SelectObject(dc, old_pen);
    SelectObject(dc, old_brush);
    DeleteObject(red as _);
    SelectObject(dc, old_bmp);
    DeleteObject(bmp);
    DeleteDC(dc);
    (roi, rw)
}

#[test]
fn wechat_42_digit_8_red_avatar_shifted_y_and_contacts_isolation() {
    let templates = unsafe { Templates::build() };
    assert_eq!(badge_roi(Kind::WeChat, 96), (20, 56, 76, 132));

    // 1) 微信 4.2 真实坐标聊天数字「8」(y=96..110) 准确识别。
    let (roi, rw) = unsafe { render_sidebar_and_crop_wechat_roi(0x1f1f20, false, Some((42, 96, "8")), None) };
    assert_eq!(detect(&roi, rw, 96, &templates), Some(Badge::Count(8)));

    // 2) 红头像下半截 (y=43..77 落入 ROI y=56..77) + 聊天数字「8」(y=96..110) 共存不漏判。
    let (roi, rw) = unsafe { render_sidebar_and_crop_wechat_roi(0x1f1f20, true, Some((42, 96, "8")), None) };
    assert_eq!(detect(&roi, rw, 96, &templates), Some(Badge::Count(8)));

    // 3) 缩放/字号导致轻微下移至 y=115..129 仍落在 ROI [56,132) 内并命中数字「8」。
    let (roi, rw) = unsafe { render_sidebar_and_crop_wechat_roi(0x1f1f20, false, Some((42, 115, "8")), None) };
    assert_eq!(detect(&roi, rw, 96, &templates), Some(Badge::Count(8)));

    // 4) 大红块与大面积红背景不误报。
    let (roi, rw) = unsafe { render_sidebar_and_crop_wechat_roi(0x1f1f20, false, None, Some((22, 70, 72, 118))) };
    assert_eq!(detect(&roi, rw, 96, &templates), Some(Badge::None));

    // 5) 通讯录红点位于 y=142..156 框外不误报。
    let (roi, rw) = unsafe { render_sidebar_and_crop_wechat_roi(0x1f1f20, false, Some((42, 142, "8")), None) };
    assert_eq!(detect(&roi, rw, 96, &templates), Some(Badge::None));
}

#[test]
fn badge_roi_covers_feishu_and_dingtalk_nav_badges() {
    // badge_roi 返回 (left, top, right, bottom)：飞书系实测「消息」角标中心约 (158, 117) DIP，
    // 通用布局记录约 (171, 125) DIP；半径约 7 DIP 的完整角标必须落在采样框内。
    // 下方「日历」导航行从约 y=144 DIP 开始，不得纳入，避免日历红点被误判成消息未读。
    for dpi in [96, 120, 144, 192] {
        let (l, t, r, b) = badge_roi(Kind::Feishu, dpi);
        for (cx, cy) in [(158, 117), (171, 125)] {
            let (bx, by) = (cx * dpi / 96, cy * dpi / 96);
            let radius = 7 * dpi / 96;
            assert!(l <= bx - radius && bx + radius <= r && t <= by - radius && by + radius <= b, "feishu roi {dpi}: {:?} center ({cx}, {cy})", (l, t, r, b));
        }
        assert!(b < 144 * dpi / 96, "feishu roi reaches calendar row at {dpi} DPI: {:?}", (l, t, r, b));
        let (l, t, r, b) = badge_roi(Kind::DingTalk, dpi);
        let (bx0, by0, bx1, by1) = (
            10 * dpi / 120,
            128 * dpi / 120,
            165 * dpi / 120,
            170 * dpi / 120,
        );
        assert!(l <= bx0 && bx1 <= r && t <= by0 && by1 <= b, "dingtalk roi {dpi}: {:?}", (l, t, r, b));
    }
    assert_eq!(badge_roi(Kind::Feishu, 96), (0, 100, 190, 140));
    assert_eq!(badge_roi(Kind::DingTalk, 96), (0, 98, 140, 158));
}

#[test]
fn light_background_multi_digits_plus_and_dot() {
    let templates = unsafe { Templates::build() };
    for bg in [0xf5f5f5u32, 0x1f1f20u32] {
        let buf = unsafe { render_badge_for_test("1", bg) };
        assert_eq!(detect(&buf, 56, 96, &templates), Some(Badge::Count(1)), "bg {bg:#x}");
        let buf = unsafe { render_badge_for_test("8", bg) };
        assert_eq!(detect(&buf, 56, 96, &templates), Some(Badge::Count(8)), "bg {bg:#x}");
        let buf = unsafe { render_badge_for_test("12", bg) };
        assert_eq!(detect(&buf, 56, 96, &templates), Some(Badge::Count(12)), "bg {bg:#x}");
        let buf = unsafe { render_badge_for_test("99+", bg) };
        assert_eq!(detect(&buf, 56, 96, &templates), Some(Badge::Count(100)), "bg {bg:#x}");
        let buf = unsafe { render_badge_for_test("", bg) };
        assert_eq!(detect(&buf, 56, 96, &templates), Some(Badge::Dot), "bg {bg:#x}");
    }
}
