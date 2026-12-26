#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount64},
        UI::{
            Accessibility::*,
            Controls::WM_MOUSELEAVE,
            HiDpi::*,
            Input::{Ime::ImmAssociateContextEx, KeyboardAndMouse::*},
            Shell::{NIM_DELETE, NIM_MODIFY},
            WindowsAndMessaging::*,
        },
    },
};

mod badge;
mod client;
mod desktop;
mod dialogs;
mod msaa;
mod notify;
mod ui;
mod updater;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

use client::{Client, Kind};
use desktop::Settings;

const CLASS: *const u16 = w!("FocusWindow.Host");
const CLIENT_EVENT: u32 = WM_APP + 5;
const CLIENT_SELF_HIDE: u32 = WM_APP + 23;
const RESIZE: u32 = WM_APP + 6;
const MODAL_TRIGGER: u32 = WM_APP + 13;
const SCAN_TIMER: usize = 1;
const BADGE_TIMER: usize = 2;
const FIT_TIMER: usize = 6;
const TOAST_TIMER: usize = 8;
const ANIM_TIMER: usize = 9;
const CLIENT_DRAG_TIMER: usize = 10;
const PARK_TIMER: usize = 11;
const DBLCLK_MAX_TIMER: usize = 12;
const UPDATE_DELAY_TIMER: usize = 13;
const UPDATE_PERIOD_TIMER: usize = 14;
const FAST_BADGE_TIMER: usize = 15;
const TASKBAR_REFRESH_TIMER: usize = 16;
const TOAST_RETRY_TIMER: usize = 17;
const UPDATE_DELAY_MS: u32 = 30_000;
const UPDATE_PERIOD_MS: u32 = 6 * 60 * 60 * 1000;
const WECHAT_FAST_BADGE_MS: u32 = 280;
const QQ_FAST_BADGE_MS: u32 = 380;
const FIT_RETRY_MS: u32 = 120;
const FIT_MAX_RETRIES: u8 = 10;
const WECHAT_INPUT_QUIET_MS: u64 = 250;
const QQ_INPUT_QUIET_MS: u64 = 350;
const SWITCH_QUIET_MS: u64 = 750;
const WECHAT_SWITCH_QUIET_MS: u64 = 250;
// 飞书系只走屏幕 BitBlt 采样，切回账号后约 0.3s 即可读到新帧；
// 冷静期需短于快速补采间隔（380ms），让切回后的首次快速补采不被跳过。
const FEISHU_SWITCH_QUIET_MS: u64 = 320;
const QQ_PARKED_SAMPLE_MS: u64 = 1350;
static SHELL_MSG: AtomicU32 = AtomicU32::new(0);

fn next_fit_retry(current: u8, max: u8, need_retry: bool) -> Option<u8> {
    if !need_retry || current >= max {
        None
    } else {
        Some(current + 1)
    }
}

fn tray_dblclick_window_ms(sys_ms: u32) -> u64 {
    sys_ms.clamp(250, 500) as u64
}

fn should_skip_tray_restore(
    msg: u32,
    now: Instant,
    last_open: &mut Option<Instant>,
    skip_next_up: &mut bool,
    window_ms: u64,
) -> bool {
    match msg {
        WM_LBUTTONDBLCLK => {
            *skip_next_up = true;
            true
        }
        WM_LBUTTONUP => {
            if *skip_next_up {
                *skip_next_up = false;
                return true;
            }
            if last_open.is_some_and(|prev| {
                now.saturating_duration_since(prev) < Duration::from_millis(window_ms)
            }) {
                return true;
            }
            *last_open = Some(now);
            false
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredWork {
    SyncOnly,
    Switch { activate: bool },
}

#[derive(Clone, Copy, Default)]
struct SyncOutcome {
    restored: bool,
    deferred: bool,
}

fn input_quiet_ms(is_qq: bool) -> u64 {
    if is_qq {
        QQ_INPUT_QUIET_MS
    } else {
        WECHAT_INPUT_QUIET_MS
    }
}

fn fast_badge_ms(is_qq: bool) -> u32 {
    if is_qq {
        QQ_FAST_BADGE_MS
    } else {
        WECHAT_FAST_BADGE_MS
    }
}

fn fast_badge_allow_full(kind: Kind) -> bool {
    matches!(kind, Kind::WeChat | Kind::Qq | Kind::Feishu)
}

fn switch_quiet_ms(kind: Kind) -> u64 {
    match kind {
        Kind::WeChat => WECHAT_SWITCH_QUIET_MS,
        Kind::Feishu => FEISHU_SWITCH_QUIET_MS,
        _ => SWITCH_QUIET_MS,
    }
}

fn should_skip_badge_sample(
    kind: Kind,
    parked: bool,
    now: Instant,
    switch_quiet_at: Option<Instant>,
    last_sample: Option<Instant>,
) -> bool {
    if switch_quiet_at.is_some_and(|t| {
        now.saturating_duration_since(t) < Duration::from_millis(switch_quiet_ms(kind))
    }) {
        return true;
    }
    kind == Kind::Qq
        && parked
        && last_sample.is_some_and(|last| {
            now.saturating_duration_since(last) < Duration::from_millis(QQ_PARKED_SAMPLE_MS)
        })
}

// 空闲降频：只有宿主收进托盘 / 最小化、或查看别的账号时才降低未读采样与窗口扫描频率。
// 宿主可见时当前账号永远保持原采样节奏——用户可能只是没碰鼠标而在看消息。
const USER_IDLE_SLOW_MS: u64 = 300_000;

fn badge_sample_interval(host_live: bool, active_visible: bool, idle_ms: u64) -> Duration {
    let base = if !host_live {
        1200
    } else if active_visible {
        0
    } else {
        700
    };
    // 仅在宿主不可见（托盘、最小化）且用户长时间无输入时进一步放缓。
    let idle = if !host_live && idle_ms >= USER_IDLE_SLOW_MS {
        1500
    } else {
        0
    };
    Duration::from_millis(base + idle)
}

fn scan_interval_ms(host_live: bool) -> u32 {
    if host_live {
        1800
    } else {
        4000
    }
}

unsafe fn user_idle_ms() -> u64 {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // dwTime 为 0 表示本次会话还没有过任何输入（如无人值守的测试机），不做空闲判断。
    if GetLastInputInfo(&mut info) != 0 && info.dwTime != 0 {
        (GetTickCount64() as u32).wrapping_sub(info.dwTime) as u64
    } else {
        0
    }
}

unsafe fn primary_mouse_down() -> bool {
    let btn = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
        VK_RBUTTON
    } else {
        VK_LBUTTON
    };
    GetAsyncKeyState(btn as i32) < 0
}

struct ClientDrag {
    hwnd: HWND,
    start_cursor: POINT,
    start_host: POINT,
    last_host: POINT,
}

enum PendingModal {
    TrayMenu,
    SettingsDialog,
    ManageDialog,
    AddDialog,
    ShortcutsDialog,
    ScenarioDialog,
    ConfirmCloseClients,
    RenameAccount(u64),
    AccountMenu(u64, Option<RECT>),
}

enum UpdateState {
    Idle,
    Checking {
        manual: bool,
        had_available: bool,
    },
    UpToDate,
    Available(updater::ReleaseInfo),
    Downloading {
        info: updater::ReleaseInfo,
        downloaded: u64,
        total: u64,
    },
    Applying(updater::ReleaseInfo),
    Error {
        message: String,
        release_url: String,
        retry_info: Option<updater::ReleaseInfo>,
    },
}

struct Render {
    canvas: ui::Canvas,
    view: ui::HostView,
    layout: ui::Layout,
    pane_brush_light: HBRUSH,
    pane_brush_dark: HBRUSH,
    active_idx: isize,
    focused_vis: isize,
    total_clients: usize,
    vis_hwnds: Vec<usize>,
    toast_active: bool,
    pulse_bits: isize,
}

impl Render {
    unsafe fn new(dark: bool, collapsed: bool, canvas: ui::Canvas) -> Self {
        let mut view = ui::HostView::default();
        view.dark = dark;
        view.collapsed = collapsed;
        Self {
            canvas,
            view,
            layout: ui::Layout::default(),
            pane_brush_light: CreateSolidBrush(ui::colorref(0xF0F4FB)),
            pane_brush_dark: CreateSolidBrush(ui::colorref(0x141414)),
            active_idx: -1,
            focused_vis: -1,
            total_clients: 0,
            vis_hwnds: Vec::new(),
            toast_active: false,
            pulse_bits: 0,
        }
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        unsafe {
            if !self.pane_brush_light.is_null() {
                DeleteObject(self.pane_brush_light as _);
            }
            if !self.pane_brush_dark.is_null() {
                DeleteObject(self.pane_brush_dark as _);
            }
        }
    }
}

struct App {
    host: HWND,
    clients: Vec<Client>,
    qq_classic_count: usize,
    active_id: Option<u64>,
    focused_id: Option<u64>,
    only_unread: bool,
    scroll_y: f32,
    hover: ui::Hit,
    pressed: ui::Hit,
    focus: ui::Hit,
    keyboard_focus: bool,
    drag_start: Option<(u64, POINT, usize)>,
    drag_active: Option<(u64, usize)>,
    toast: Option<(String, Instant)>,
    pending_toast: Option<(String, Instant)>,
    toast_win: ui::ToastWindow,
    hover_card: ui::HoverCard,
    tray_popup: ui::TrayUnreadPopup,
    tile_scales: HashMap<u64, f32>,
    text_alpha: f32,
    anim_last: Instant,
    anim_running: bool,
    pending_modal: Option<PendingModal>,
    modal_open: bool,
    settings: Settings,
    dark: bool,
    tray: bool,
    last_tray_open: Option<Instant>,
    sidebar_click: Option<(u64, bool)>,
    skip_next_tray_up: bool,
    tray_v4: bool,
    tray_popup_available: bool,
    last_tray_lbuttonup: Option<Instant>,
    pulse: notify::Pulse,
    taskbar_badge: notify::TaskbarBadge,
    native_click: notify::NativeClick,
    tray_flash: notify::TrayFlash,
    startup: bool,
    startup_auto_attach: bool,
    auto_dock_primed: bool,
    shell: u32,
    taskbar: u32,
    taskbar_btn: u32,
    sampler: badge::Sender,
    badge_rx: std::sync::mpsc::Receiver<badge::SampleResult>,
    account_tx: std::sync::mpsc::SyncSender<client::UiaRequest>,
    account_rx: std::sync::mpsc::Receiver<client::AccountResult>,
    control_guard: Option<Instant>,
    client_drag: Option<ClientDrag>,
    last_pane_click: Option<(HWND, POINT, u64)>,
    last_pane_input: Option<Instant>,
    switch_quiet_at: Option<Instant>,
    fit_retries: u8,
    deferred_work: Option<DeferredWork>,
    resizing: bool,
    pending_reattach: Vec<updater::ReattachTarget>,
    pending_launches: Vec<desktop::Launch>,
    independent: Vec<updater::ReattachTarget>,
    pending_close_toast: Option<String>,
    update_tx: std::sync::mpsc::Sender<updater::WorkerEvent>,
    update_rx: std::sync::mpsc::Receiver<updater::WorkerEvent>,
    update_state: UpdateState,
    update_etag: Option<String>,
    last_available: Option<updater::ReleaseInfo>,
    download_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pending_apply: Option<(updater::ReleaseInfo, std::path::PathBuf)>,
    updating: bool,
    // 同一窗口重新接入后，旧一轮的采样结果和接管状态都不能复用。
    msaa: HashMap<(usize, u64), MsaaPoll>,
}

// available：客户端已确认开放辅助功能树（带启动参数启动）；last：上次请求时间；
// misses：连续读不到的次数（客户端没带启动参数时逐步拉长间隔，不再频繁探测）。
struct MsaaPoll {
    available: bool,
    last: Option<Instant>,
    misses: u32,
}

impl MsaaPoll {
    // 像素采样可能比 MSAA 请求更早发出、却更晚完成。
    fn accept(&mut self, accessibility: bool) -> bool {
        if accessibility {
            self.available = true;
            self.misses = 0;
        }
        accessibility || !self.available
    }
}

#[test]
fn late_screen_samples_cannot_clear_accessibility_counts() {
    let mut poll = MsaaPoll { available: false, last: None, misses: 3 };
    assert!(poll.accept(false));
    assert!(poll.accept(true));
    assert_eq!(poll.misses, 0);
    assert!(!poll.accept(false));
    assert!(poll.accept(true));
}

thread_local! {
    // Win32 可在 ShowWindow / SetParent 内重入：绘制状态独立存放，永不因业务逻辑重入丢帧。
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static RENDER: RefCell<Option<Render>> = const { RefCell::new(None) };
    static ACTIVE_DLG: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
}

unsafe fn alert(w: HWND, s: &str) {
    MessageBoxW(w, wide(s).as_ptr(), w!("Focus-IM"), MB_ICONWARNING);
}

impl App {
    unsafe fn new(
        host: HWND,
        mut canvas: ui::Canvas,
        settings: Settings,
        startup_args: updater::StartupArgs,
    ) -> Self {
        let dark = settings.dark();
        client::set_pane_theme(dark);
        client::set_wechat_unread_click(settings.wechat_unread_click != Some(false));
        let collapsed = settings.collapsed;
        let glass = desktop::title_style(host, dark, canvas.is_dcomp_active());
        client::set_pane_glass(glass);
        canvas.set_glass_host(glass);
        RENDER.with(|cell| *cell.borrow_mut() = Some(Render::new(dark, collapsed, canvas)));
        RegisterShellHookWindow(host);
        let pulse = notify::Pulse::new();
        let taskbar_badge = notify::TaskbarBadge::new();
        let (sampler, badge_rx) = badge::worker(host);
        let (account_tx, account_rx) = client::account_worker(host);
        let (update_tx, update_rx) = std::sync::mpsc::channel();
        let tray_flash = notify::TrayFlash::start(host);
        let (tray, tray_v4) = desktop::tray_add(host, &[], pulse.icon());
        let hidden_startup =
            startup_args.startup && tray && startup_args.updated_from.is_none();
        // 以管理员身份重启是用户明确的接入动作：按设置自动接入现有客户端，
        // 同时通过 --reattach 精确恢复重启前已嵌入的窗口。
        let elevated_restart = startup_args.elevated_from.is_some();
        let startup_auto_attach =
            (hidden_startup || elevated_restart) && settings.auto_attach_enabled()
                && startup_args.reattach.is_empty();
        Self {
            host,
            clients: vec![],
            qq_classic_count: 0,
            active_id: None,
            focused_id: None,
            only_unread: false,
            scroll_y: 0.0,
            hover: ui::Hit::None,
            pressed: ui::Hit::None,
            focus: ui::Hit::Fold,
            keyboard_focus: false,
            drag_start: None,
            drag_active: None,
            toast: None,
            pending_toast: None,
            toast_win: ui::ToastWindow::new(),
            hover_card: ui::HoverCard::new(),
            tray_popup: ui::TrayUnreadPopup::new(),
            tile_scales: HashMap::new(),
            text_alpha: 1.0,
            anim_last: Instant::now(),
            anim_running: false,
            pending_modal: None,
            modal_open: false,
            settings,
            dark,
            tray,
            last_tray_open: None,
            sidebar_click: None,
            skip_next_tray_up: false,
            tray_v4,
            tray_popup_available: true,
            last_tray_lbuttonup: None,
            pulse,
            taskbar_badge,
            native_click: notify::NativeClick::default(),
            tray_flash,
            startup: startup_args.startup,
            startup_auto_attach,
            auto_dock_primed: false,
            shell: {
                let s = RegisterWindowMessageW(w!("SHELLHOOK"));
                SHELL_MSG.store(s, Ordering::Relaxed);
                s
            },
            taskbar: RegisterWindowMessageW(w!("TaskbarCreated")),
            taskbar_btn: RegisterWindowMessageW(w!("TaskbarButtonCreated")),
            sampler,
            badge_rx,
            account_tx,
            account_rx,
            control_guard: None,
            client_drag: None,
            last_pane_click: None,
            last_pane_input: None,
            switch_quiet_at: None,
            fit_retries: 0,
            deferred_work: None,
            resizing: false,
            pending_reattach: startup_args.reattach,
            pending_launches: Vec::new(),
            independent: Vec::new(),
            pending_close_toast: None,
            update_tx,
            update_rx,
            update_state: UpdateState::Idle,
            update_etag: None,
            last_available: None,
            download_cancel: None,
            pending_apply: None,
            updating: false,
            msaa: HashMap::new(),
        }
    }

    // 请求一次飞书系未读数（MSAA）。返回 true 表示该账号已由 MSAA 接管未读检测，不再做像素采样。
    unsafe fn poll_msaa(&mut self, i: usize, idle_ms: u64, force: bool) -> bool {
        let (hwnd, pid, generation, pane) = {
            let Some(c) = self.clients.get(i) else {
                return false;
            };
            let Some(e) = &c.embedded else {
                return false;
            };
            (c.hwnd as usize, c.pid, c.generation, e.pane as usize)
        };
        let host_live = IsWindowVisible(self.host) != 0 && IsIconic(self.host) == 0;
        let active = self.active_index() == Some(i)
            && self.clients[i]
                .embedded
                .as_ref()
                .is_some_and(|e| !e.parked);
        let state = self
            .msaa
            .entry((hwnd, generation))
            .or_insert(MsaaPoll {
                available: false,
                last: None,
                misses: 0,
            });
        // 当前正在看的账号保持较快刷新；宿主收进托盘且长时间无输入时降频。
        let idle_slow = !host_live && idle_ms >= USER_IDLE_SLOW_MS;
        let interval = if !state.available {
            // 客户端没带启动参数时辅助功能树不会出现：连续读不到后逐步拉长间隔。
            if state.misses >= 8 {
                10_000
            } else {
                1_500
            }
        } else if active && host_live {
            600
        } else if idle_slow {
            3000
        } else {
            1500
        };
        let now = Instant::now();
        if !force
            && state
                .last
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(interval))
        {
            return state.available;
        }
        state.last = Some(now);
        if !state.available {
            state.misses = state.misses.saturating_add(1);
        }
        if self
            .account_tx
            .try_send(client::UiaRequest::FeishuUnread {
                hwnd,
                pid,
                generation,
                pane,
            })
            .is_err()
        {
            // 队列已满：下一次采样周期再试。
            state.last = None;
        }
        state.available
    }

    // 飞书系账号是否已由 MSAA 接管未读检测。
    fn msaa_active(&self, c: &Client) -> bool {
        self.msaa.get(&(c.hwnd as usize, c.generation)).is_some_and(|s| s.available)
    }

    fn has_available_update(&self) -> bool {
        match &self.update_state {
            UpdateState::Available(_)
            | UpdateState::Downloading { .. }
            | UpdateState::Applying(_) => true,
            UpdateState::Checking { had_available, .. } => *had_available,
            UpdateState::Error { retry_info, .. } => retry_info.is_some(),
            UpdateState::Idle | UpdateState::UpToDate => false,
        }
    }

    fn update_view(&self) -> updater::UpdateView {
        match &self.update_state {
            UpdateState::Idle => updater::UpdateView::Idle,
            UpdateState::Checking { manual: true, .. } => updater::UpdateView::Checking,
            UpdateState::Checking { manual: false, .. } => {
                if let Some(info) = &self.last_available {
                    updater::UpdateView::Available {
                        version: info.version.clone(),
                        html_url: info.html_url.clone(),
                    }
                } else {
                    updater::UpdateView::Idle
                }
            }
            UpdateState::UpToDate => updater::UpdateView::UpToDate,
            UpdateState::Available(info) => updater::UpdateView::Available {
                version: info.version.clone(),
                html_url: info.html_url.clone(),
            },
            UpdateState::Downloading {
                info,
                downloaded,
                total,
            } => updater::UpdateView::Downloading {
                version: info.version.clone(),
                downloaded: *downloaded,
                total: *total,
            },
            UpdateState::Applying(info) => updater::UpdateView::Applying {
                version: info.version.clone(),
            },
            UpdateState::Error {
                message,
                release_url,
                retry_info,
            } => updater::UpdateView::Error {
                message: message.clone(),
                release_url: release_url.clone(),
                can_retry_download: retry_info.is_some(),
            },
        }
    }

    unsafe fn scenario_snap(
        &self,
        status: Option<(String, bool)>,
    ) -> dialogs::ScenarioSnap {
        dialogs::ScenarioSnap {
            dark: self.dark,
            scenarios: self.settings.scenarios(),
            status,
        }
    }

    unsafe fn settings_snap(&self, status: Option<String>) -> dialogs::SettingsSnap {
        dialogs::SettingsSnap {
            theme: self.settings.theme,
            dark: self.dark,
            collapsed: self.settings.collapsed,
            autostart: desktop::autostart(),
            auto_attach: self.settings.auto_attach_enabled(),
            auto_check_update: self.settings.auto_check_update,
            current_version: updater::CURRENT_VERSION.to_owned(),
            update: self.update_view(),
            status,
            needs_elevation: !client::is_elevated()
                && self.clients.iter().any(|c| c.needs_elevation),
            program_dir: std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.display().to_string()))
                .unwrap_or_default(),
            pending_move: self.settings.pending_move.clone(),
        }
    }

    // 即将让新进程接管：保存现场并结束本进程（原地更新与程序位置移动共用）。
    unsafe fn shutdown_for_relaunch(&mut self) {
        let host = self.host;
        KillTimer(host, UPDATE_DELAY_TIMER);
        KillTimer(host, UPDATE_PERIOD_TIMER);
        DeregisterShellHookWindow(host);
        self.pulse.sync(host, false);
        self.taskbar_badge.set_client(None);
        self.taskbar_badge.sync(host, 0);
        self.tray_popup.hide();
        if self.tray {
            desktop::tray(host, NIM_DELETE, &[], self.pulse.icon(), false);
        }
        DestroyWindow(host);
    }

    // 第一个三元组表示重启前正在看的账号，保持侧栏排序不变。
    unsafe fn reattach_targets(&self) -> Vec<updater::ReattachTarget> {
        let mut targets: Vec<_> = self.clients
            .iter()
            .filter(|c| c.embedded.is_some() && c.valid())
            .map(|c| updater::ReattachTarget {
                hwnd: c.hwnd as usize,
                pid: c.pid,
                start_time: c.start_time,
            })
            .collect();
        if let Some(active) = self.current() {
            if let Some(index) = targets.iter().position(|t| {
                t.matches(active.hwnd as usize, active.pid, active.start_time)
            }) {
                targets.swap(0, index);
            }
        }
        targets
    }

    unsafe fn restore_after_failed_relaunch(&mut self, targets: &[updater::ReattachTarget]) {
        // 窗口可能只释放了一部分。严格匹配原窗口、进程和创建时间，不接入无关窗口。
        for c in &mut self.clients {
            if c.embedded.is_none() && c.valid()
                && targets.iter().any(|t| t.matches(c.hwnd as usize, c.pid, c.start_time))
                && c.attach(self.host).is_ok()
            {
                schedule_avatar_recheck_on_dock(c, Instant::now());
            }
        }
        self.tray_flash.refresh_ids();
        self.refresh_list();
        self.layout();
        self.probe_accounts();
    }

    unsafe fn set_pending_move(&mut self, target: Option<String>) {
        let old = std::mem::replace(&mut self.settings.pending_move, target);
        if let Err(e) = self.settings.save() {
            self.settings.pending_move = old;
            self.show_toast(format!("无法保存程序位置，原设置已保留：{e}"));
        }
    }

    unsafe fn move_program_now(&mut self, dir: &str) {
        let dir = match desktop::validate_move_target(std::path::Path::new(dir)) {
            Ok(dir) => dir,
            Err(msg) => {
                self.show_toast(msg);
                return;
            }
        };
        let Ok(cur_exe) = std::env::current_exe() else {
            return;
        };
        let reattach = self.reattach_targets();
        self.save_window_rect();
        self.settings.remember(&self.clients);
        let pending = self.settings.pending_move.take();
        if let Err(e) = self.settings.save() {
            self.settings.pending_move = pending;
            self.show_toast(format!("配置保存失败，已取消移动：{e}"));
            return;
        }
        // 先复制再恢复窗口：复制失败时一切保持原样。
        let new_exe = match desktop::stage_move_to(&dir, &cur_exe) {
            Ok(path) => path,
            Err(e) => {
                if pending.is_some() {
                    self.set_pending_move(pending);
                }
                self.show_toast(format!("无法把程序复制到新位置：{e}"));
                return;
            }
        };
        let error = if self.release() {
            updater::launch_moved_exe(&new_exe, std::process::id(), &cur_exe, false, &reattach)
                .err()
                .map(|e| e.to_string())
        } else {
            Some("有已嵌入窗口未能恢复，已取消移动。".to_owned())
        };
        if let Some(message) = error {
            desktop::cancel_staged_move(&new_exe, &cur_exe);
            if pending.is_some() {
                self.set_pending_move(pending);
            }
            self.restore_after_failed_relaunch(&reattach);
            self.show_toast(message);
            return;
        }
        self.shutdown_for_relaunch();
    }

    unsafe fn sync_update_timers(&self, initial: bool) {
        if self.settings.auto_check_update {
            if initial {
                SetTimer(self.host, UPDATE_DELAY_TIMER, UPDATE_DELAY_MS, None);
            }
            SetTimer(self.host, UPDATE_PERIOD_TIMER, UPDATE_PERIOD_MS, None);
        } else {
            KillTimer(self.host, UPDATE_DELAY_TIMER);
            KillTimer(self.host, UPDATE_PERIOD_TIMER);
        }
    }

    unsafe fn start_update_check(&mut self, manual: bool) {
        if self.updating
            || matches!(
                self.update_state,
                UpdateState::Checking { .. }
                    | UpdateState::Downloading { .. }
                    | UpdateState::Applying(_)
            )
        {
            return;
        }
        let had_available = self.last_available.is_some();
        self.update_state = UpdateState::Checking {
            manual,
            had_available,
        };
        updater::spawn_check(
            self.host,
            self.update_tx.clone(),
            updater::DEFAULT_RELEASE_PAGE.to_owned(),
            self.update_etag.clone(),
            manual,
        );
        if manual {
            self.redraw_host();
        }
    }

    unsafe fn start_update_download(&mut self) {
        if self.updating
            || matches!(
                self.update_state,
                UpdateState::Checking { .. } | UpdateState::Downloading { .. } | UpdateState::Applying(_)
            )
        {
            return;
        }
        let target = match &self.update_state {
            UpdateState::Available(info) => Some(info.clone()),
            UpdateState::Error {
                retry_info: Some(info),
                ..
            } => Some(info.clone()),
            _ => self.last_available.clone(),
        };
        let Some(info) = target else {
            return;
        };
        let Some(exe_dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        else {
            self.update_state = UpdateState::Error {
                message: "无法定位当前程序目录".into(),
                release_url: info.html_url,
                retry_info: None,
            };
            return;
        };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.download_cancel = Some(cancel.clone());
        self.update_state = UpdateState::Downloading {
            total: info.asset_size,
            downloaded: 0,
            info: info.clone(),
        };
        updater::spawn_download(self.host, self.update_tx.clone(), info, exe_dir, cancel);
        self.redraw_host();
    }

    fn cancel_update_download(&mut self) {
        if let Some(flag) = &self.download_cancel {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn current_release_url(&self) -> String {
        match &self.update_state {
            UpdateState::Available(info)
            | UpdateState::Downloading { info, .. }
            | UpdateState::Applying(info) => info.html_url.clone(),
            UpdateState::Error { release_url, .. } => release_url.clone(),
            _ => self
                .last_available
                .as_ref()
                .map_or_else(|| updater::DEFAULT_RELEASE_PAGE.to_owned(), |i| i.html_url.clone()),
        }
    }

    unsafe fn handle_update_events(&mut self) {
        let mut changed = false;
        while let Ok(ev) = self.update_rx.try_recv() {
            changed = true;
            match ev {
                updater::WorkerEvent::CheckDone { manual, result } => match result {
                    Ok(updater::CheckOutcome::UpdateAvailable { info, etag }) => {
                        if etag.is_some() {
                            self.update_etag = etag;
                        }
                        self.last_available = Some(info.clone());
                        self.update_state = UpdateState::Available(info);
                    }
                    Ok(updater::CheckOutcome::UpToDate { etag, .. }) => {
                        if etag.is_some() {
                            self.update_etag = etag;
                        }
                        self.last_available = None;
                        self.update_state = if manual {
                            UpdateState::UpToDate
                        } else {
                            UpdateState::Idle
                        };
                    }
                    Ok(updater::CheckOutcome::NotModified) => {
                        self.update_state = if let Some(info) = self.last_available.clone() {
                            UpdateState::Available(info)
                        } else if manual {
                            UpdateState::UpToDate
                        } else {
                            UpdateState::Idle
                        };
                    }
                    Err(e) => {
                        if manual {
                            self.update_state = UpdateState::Error {
                                message: e.to_string(),
                                release_url: updater::DEFAULT_RELEASE_PAGE.to_owned(),
                                retry_info: None,
                            };
                        } else {
                            // 定时静默检查失败时静默忽略，保留先前已知状态。
                            self.update_state = if let Some(info) = self.last_available.clone() {
                                UpdateState::Available(info)
                            } else {
                                UpdateState::Idle
                            };
                        }
                    }
                },
                updater::WorkerEvent::DownloadProgress { downloaded, total } => {
                    if let UpdateState::Downloading {
                        downloaded: d,
                        total: t,
                        ..
                    } = &mut self.update_state
                    {
                        *d = downloaded;
                        if total > 0 {
                            *t = total;
                        }
                    }
                }
                updater::WorkerEvent::DownloadDone { info, result } => {
                    // 即使下载线程已返回成功，只要处理完成消息之前用户点过取消，就不能继续安装。
                    if self.download_cancel.take().is_some_and(|f| f.load(Ordering::Relaxed)) {
                        if let Ok(path) = result {
                            let _ = std::fs::remove_file(path);
                        }
                        self.update_state = UpdateState::Available(info);
                        continue;
                    }
                    match result {
                        Ok(staged_path) => {
                            if !self.updating {
                                self.update_state = UpdateState::Applying(info.clone());
                                self.pending_apply = Some((info, staged_path));
                            }
                        }
                        Err(updater::UpdateError::Cancelled) => {
                            self.update_state = UpdateState::Available(info);
                        }
                        Err(e) => {
                            let retry_info = (!matches!(e, updater::UpdateError::ReadOnlyDir(_)))
                                .then_some(info.clone());
                            self.update_state = UpdateState::Error {
                                message: e.to_string(),
                                release_url: info.html_url,
                                retry_info,
                            };
                        }
                    }
                }
            }
        }
        if !changed {
            return;
        }
        self.redraw_host();
        let dlg = ACTIVE_DLG.get();
        if !dlg.is_null() && IsWindow(dlg) != 0 {
            PostMessageW(dlg, ui::DIALOG_REFRESH, 0, 0);
        }
        if self.pending_apply.is_some() && !self.modal_open {
            self.apply_staged_update();
        }
    }

    unsafe fn apply_staged_update(&mut self) {
        if self.updating {
            return;
        }
        let Some((info, staged_path)) = self.pending_apply.take() else {
            return;
        };
        let Ok(current_exe) = std::env::current_exe() else {
            let _ = std::fs::remove_file(&staged_path);
            self.update_state = UpdateState::Error {
                message: "无法获取当前程序路径".into(),
                release_url: info.html_url,
                retry_info: None,
            };
            self.redraw_host();
            return;
        };
        self.updating = true;
        let reattach = self.reattach_targets();
        self.save_window_rect();
        self.settings.remember(&self.clients);
        let result = if let Err(e) = self.settings.save_for_update() {
            Err(format!("保存配置或创建升级备份失败，已取消更新：{e}"))
        } else if !self.release() {
            self.restore_after_failed_relaunch(&reattach);
            Err("有已嵌入窗口未能恢复，已取消原地更新。".to_owned())
        } else {
            updater::replace_exe_files(&current_exe, &staged_path)
                .and_then(|old_exe| {
                    if let Err(e) = updater::launch_updated_exe(&current_exe, std::process::id(), &reattach) {
                        updater::rollback_exe_files(&current_exe, &old_exe)?;
                        return Err(e);
                    }
                    Ok(())
                })
                .map_err(|e| {
                    self.restore_after_failed_relaunch(&reattach);
                    e.to_string()
                })
        };
        if let Err(message) = result {
            self.updating = false;
            let _ = std::fs::remove_file(&staged_path);
            self.update_state = UpdateState::Error {
                message: message.clone(),
                release_url: info.html_url.clone(),
                retry_info: Some(info),
            };
            self.redraw_host();
            self.show_toast(message);
            return;
        }
        self.shutdown_for_relaunch();
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.clients.iter().position(|c| c.id == id)
    }

    fn active_index(&self) -> Option<usize> {
        self.active_id.and_then(|id| self.index_of(id))
    }

    fn ensure_active(&mut self) {
        if self.active_index().is_none() {
            self.active_id = self.clients.first().map(|c| c.id);
        }
        if self.focused_id.and_then(|id| self.index_of(id)).is_none() {
            self.focused_id = self.active_id;
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        self.clients
            .iter()
            .enumerate()
            .filter(|(_, c)| !self.only_unread || c.unread())
            .map(|(i, _)| i)
            .collect()
    }

    fn current(&self) -> Option<&Client> {
        self.active_index().and_then(|i| self.clients.get(i))
    }

    fn unread(&self) -> usize {
        self.clients.iter().filter(|c| c.unread()).count()
    }

    fn total_unread(&self) -> u32 {
        self.clients
            .iter()
            .map(Client::effective_unread_count)
            .fold(0, u32::saturating_add)
    }

    fn sync_toast_render(&self) {
        let active = self.toast.is_some();
        RENDER.with(|cell| {
            if let Ok(mut s) = cell.try_borrow_mut() {
                if let Some(r) = s.as_mut() {
                    r.toast_active = active;
                }
            }
        });
    }

    unsafe fn clear_toast(&mut self) {
        KillTimer(self.host, TOAST_RETRY_TIMER);
        self.pending_toast = None;
        KillTimer(self.host, TOAST_TIMER);
        self.toast = None;
        self.toast_win.hide();
        self.sync_toast_render();
    }

    unsafe fn expire_toast_if_due(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(2400))
        {
            self.clear_toast();
        } else if self.toast.is_none() && self.toast_win.is_visible() {
            self.toast_win.hide();
        }
    }

    unsafe fn show_toast(&mut self, msg: impl Into<String>) {
        self.try_show_toast(msg.into(), Instant::now());
    }

    unsafe fn try_show_toast(&mut self, text: String, requested: Instant) {
        KillTimer(self.host, TOAST_RETRY_TIMER);
        self.pending_toast = None;
        if IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0
            || requested.elapsed() >= Duration::from_millis(500)
        {
            self.clear_toast();
            return;
        }
        // 窗口还原后可能正好在采样。短暂冲突时异步重试，仅保留最新请求，
        // 不阻塞消息循环，也不在长期卡住的子窗口上显示提示。
        let pause = badge::pause_guard(Duration::ZERO);
        if !pause.is_drained() {
            self.clear_toast();
            self.pending_toast = Some((text, requested));
            SetTimer(self.host, TOAST_RETRY_TIMER, 40, None);
            return;
        }
        self.toast_win.show(self.host, self.dark, &text);
        self.toast = Some((text, Instant::now()));
        self.sync_toast_render();
        SetTimer(self.host, TOAST_TIMER, 2400, None);
    }

    unsafe fn queue_modal(&mut self, modal: PendingModal) {
        if self.modal_open {
            return;
        }
        self.hover_card.hide();
        self.tray_popup.hide();
        self.pending_modal = Some(modal);
        PostMessageW(self.host, MODAL_TRIGGER, 0, 0);
    }

    unsafe fn start_anim(&mut self) {
        if ui::reduced_motion() {
            self.tile_scales.clear();
            self.text_alpha = 1.0;
            if self.anim_running {
                KillTimer(self.host, ANIM_TIMER);
                self.anim_running = false;
            }
            return;
        }
        if !self.anim_running {
            self.anim_last = Instant::now();
            self.anim_running = true;
            SetTimer(self.host, ANIM_TIMER, 16, None);
        }
    }

    unsafe fn tick_anim(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.anim_last).as_secs_f32().clamp(0.001, 0.05);
        self.anim_last = now;
        if ui::reduced_motion() {
            self.tile_scales.clear();
            self.text_alpha = 1.0;
            KillTimer(self.host, ANIM_TIMER);
            self.anim_running = false;
            self.redraw_host();
            return;
        }
        let vis = self.visible_indices();
        let mut active = false;
        let mut next_scales = HashMap::new();
        for (vis_i, &idx) in vis.iter().enumerate() {
            let id = self.clients[idx].id;
            let target = if self.pressed == ui::Hit::Account(vis_i) {
                0.97f32
            } else if self.hover == ui::Hit::Account(vis_i) {
                1.09f32
            } else {
                1.0f32
            };
            let cur = self.tile_scales.get(&id).copied().unwrap_or(1.0);
            let dur = if target < cur { 0.12 } else { 0.18 };
            let step = (dt / dur).min(1.0);
            let next = cur + (target - cur) * (1.0 - (1.0 - step).powi(2));
            if (next - target).abs() > 0.002 {
                next_scales.insert(id, next);
                active = true;
            } else if (target - 1.0).abs() > 0.002 {
                next_scales.insert(id, target);
            }
        }
        self.tile_scales = next_scales;
        if !self.settings.collapsed && self.text_alpha < 0.995 {
            self.text_alpha = (self.text_alpha + dt / 0.18).min(1.0);
            if self.text_alpha < 0.995 {
                active = true;
            }
        } else {
            self.text_alpha = 1.0;
        }
        if !active {
            KillTimer(self.host, ANIM_TIMER);
            self.anim_running = false;
        }
        let area = ui::embed_area(self.host, self.settings.collapsed);
        self.sync_render();
        InvalidateRect(
            self.host,
            &RECT {
                left: 0,
                top: 0,
                right: area.left,
                bottom: area.bottom,
            },
            0,
        );
    }

    unsafe fn update_hover_card(&mut self) {
        if !self.settings.collapsed
            || self.modal_open
            || self.drag_active.is_some()
            || IsWindowVisible(self.host) == 0
            || IsIconic(self.host) != 0
        {
            self.hover_card.hide();
            return;
        }
        let target_vis = match self.hover {
            ui::Hit::Account(i) => Some(i),
            _ if self.keyboard_focus => match self.focus {
                ui::Hit::Account(i) => Some(i),
                _ => None,
            },
            _ => None,
        };
        let Some(vis_i) = target_vis else {
            self.hover_card.hide();
            return;
        };
        let vis = self.visible_indices();
        let Some(&idx) = vis.get(vis_i) else {
            self.hover_card.hide();
            return;
        };
        let Some(anchor) = self.screen_rect_for(ui::Hit::Account(vis_i)) else {
            self.hover_card.hide();
            return;
        };
        let c = &self.clients[idx];
        let state = if c.embedded.is_some() {
            "已接入"
        } else if c.failed.is_some() {
            "接入失败"
        } else {
            "独立窗口"
        };
        let unread_str = if c.unread_count() > 0 {
            format!(" · {} 条未读", c.unread_count())
        } else if c.unread() {
            " · 有新消息".to_owned()
        } else {
            String::new()
        };
        let title = c.name();
        let subtitle = format!("{} · {state}{unread_str}", c.label);
        self.hover_card
            .show(self.host, self.dark, c.id, &title, &subtitle, anchor);
    }

    unsafe fn ensure_visible_row(&mut self, vis_i: usize) {
        let l = self.current_layout();
        let Some(&row) = l.account_rows.get(vis_i) else {
            return;
        };
        let clip_top = l.account_clip[1];
        let clip_bot = clip_top + l.account_clip[3];
        if row[1] < clip_top {
            self.scroll_y = (self.scroll_y - (clip_top - row[1]) - 4.0).clamp(0.0, l.max_scroll);
        } else if row[1] + row[3] > clip_bot {
            self.scroll_y = (self.scroll_y + (row[1] + row[3] - clip_bot) + 4.0).clamp(0.0, l.max_scroll);
        }
    }

    unsafe fn current_layout(&self) -> ui::Layout {
        let r = ui::rect(self.host);
        let dpi = GetDpiForWindow(self.host).max(96) as i32;
        let vis = self.visible_indices();
        let pending_free = self.clients.iter().filter(|c| c.embedded.is_none()).count();
        let cur_state = self
            .current()
            .map(|c| (c.embedded.is_some(), pending_free));
        ui::compute_layout(
            r.right,
            r.bottom,
            dpi,
            self.settings.collapsed,
            vis.len(),
            self.only_unread,
            cur_state,
            self.scroll_y,
        )
    }

    unsafe fn screen_rect_for(&self, hit: ui::Hit) -> Option<RECT> {
        let l = self.current_layout();
        let dip_r = l.hit_rect(hit)?;
        let mut r = ui::dip_to_px_rect(dip_r, l.dpi);
        let mut tl = POINT { x: r.left, y: r.top };
        let mut br = POINT { x: r.right, y: r.bottom };
        ClientToScreen(self.host, &mut tl);
        ClientToScreen(self.host, &mut br);
        r.left = tl.x;
        r.top = tl.y;
        r.right = br.x;
        r.bottom = br.y;
        Some(r)
    }

    unsafe fn sync_render(&mut self) {
        self.ensure_active();
        let vis = self.visible_indices();
        let layout = self.current_layout();
        self.scroll_y = self.scroll_y.clamp(0.0, layout.max_scroll);
        let visible_items: Vec<ui::ItemView> = vis
            .iter()
            .map(|&i| ui::ItemView::from(&self.clients[i]))
            .collect();
        let active_item = self.current().map(ui::ItemView::from);
        let pending_free = self.clients.iter().filter(|c| c.embedded.is_none()).count();
        let view = ui::HostView {
            dark: self.dark,
            collapsed: self.settings.collapsed,
            only_unread: self.only_unread,
            maximized: IsZoomed(self.host) != 0,
            visible_items,
            active_id: self.active_id,
            active_item,
            pending_free,
            hover: self.hover,
            pressed: self.pressed,
            focus: self.focus,
            keyboard_focus: self.keyboard_focus,
            drag: self.drag_active,
            tile_scales: self.tile_scales.clone(),
            text_alpha: self.text_alpha,
            reduced_motion: ui::reduced_motion(),
            update_available: self.has_available_update(),
            qq_classic_count: self.qq_classic_count,
        };
        let active_idx = self.active_index().map_or(-1, |i| i as isize);
        let focused_vis = self
            .focused_id
            .and_then(|fid| vis.iter().position(|&i| self.clients[i].id == fid))
            .map_or(-1, |i| i as isize);
        let total_clients = self.clients.len();
        let vis_hwnds: Vec<usize> = vis.iter().map(|&i| self.clients[i].hwnd as usize).collect();
        let toast_active = self.toast.is_some();
        let pulse_bits = self.pulse.state_bits() | ((self.total_unread() as isize) << 8);
        RENDER.with(|cell| {
            if let Some(r) = cell.borrow_mut().as_mut() {
                r.view = view;
                r.layout = layout;
                r.active_idx = active_idx;
                r.focused_vis = focused_vis;
                r.total_clients = total_clients;
                r.vis_hwnds = vis_hwnds;
                r.toast_active = toast_active;
                r.pulse_bits = pulse_bits;
            }
        });
    }

    unsafe fn invalidate_host(&self) {
        if self.current().is_some_and(|c| c.embedded.is_some()) {
            let area = ui::embed_area(self.host, self.settings.collapsed);
            InvalidateRect(
                self.host,
                &RECT {
                    left: 0,
                    top: 0,
                    right: area.left,
                    bottom: area.bottom,
                },
                0,
            );
        } else {
            InvalidateRect(self.host, null(), 0);
        }
    }

    unsafe fn redraw_host(&mut self) {
        self.sync_render();
        self.invalidate_host();
    }

    unsafe fn save_window_rect(&mut self) {
        // 托盘启动时的隐藏窗口没有可靠的最大化状态。
        if IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0 {
            return;
        }
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(self.host, &mut wp) == 0 {
            return;
        }
        let r = wp.rcNormalPosition;
        if r.right - r.left < 300 || r.bottom - r.top < 200 {
            return;
        }
        let next_rect = Some([r.left, r.top, r.right, r.bottom]);
        let next_max = wp.showCmd == SW_SHOWMAXIMIZED as u32 || IsZoomed(self.host) != 0;
        if self.settings.window != next_rect || self.settings.maximized != next_max {
            self.settings.window = next_rect;
            self.settings.maximized = next_max;
            self.save();
        }
    }

    unsafe fn deactivate_all(&self) {
        for c in &self.clients {
            c.deactivate();
        }
    }

    unsafe fn focus_current_client(&self, notify_activate: bool) -> bool {
        if self.modal_open
            || self.keyboard_focus
            || self.client_drag.is_some()
            || IsWindowVisible(self.host) == 0
            || IsIconic(self.host) != 0
        {
            return false;
        }
        let Some(c) = self
            .current()
            .filter(|c| c.embedded.is_some() && !c.parked() && !c.hidden_by_close())
        else {
            return false;
        };
        let focused = c.focus_embedded();
        if notify_activate && focused {
            c.notify_active();
        }
        focused
    }

    unsafe fn save(&mut self) {
        if let Err(e) = self.settings.save() {
            self.show_toast(format!("配置保存失败，本次设置可能无法保留：{e}"));
        }
    }

    unsafe fn unread_items(&self) -> Vec<ui::ItemView> {
        let raw = self
            .clients
            .iter()
            .filter(|c| c.embedded.is_some() && c.unread() && c.valid())
            .map(ui::ItemView::from)
            .collect();
        desktop::rank_unread_items(raw)
    }

    fn use_custom_tray_popup(&self) -> bool {
        self.tray_v4 && self.tray_popup_available
    }

    unsafe fn pending(&self) -> Option<usize> {
        // 规范第 06 节：管理器托盘未读直达按有效未读数降序，同数按侧栏顺序优先（纯红点保底计 1）。
        let candidates: Vec<(usize, u32)> = self
            .clients
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.pending.is_some()
                    && c.embedded.is_some()
                    && c.valid()
                    && !c.hidden_by_close()
            })
            .map(|(i, c)| (i, c.effective_unread_count().max(1)))
            .collect();
        pick_unread_target(&candidates)
    }

    unsafe fn best_unread(&self) -> Option<usize> {
        let candidates: Vec<(usize, u32)> = self
            .clients
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.unread() && c.embedded.is_some() && c.valid() && !c.hidden_by_close()
            })
            .map(|(i, c)| (i, c.effective_unread_count().max(1)))
            .collect();
        pick_unread_target(&candidates)
    }

    unsafe fn update_tray(&mut self) {
        let unread = self.unread_items();
        let dpi = GetDpiForWindow(self.host).clamp(96, 480);
        let avatar_size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        self.pulse.sync_avatars(&unread, avatar_size);
        if self.tray
            && !desktop::tray(
                self.host,
                NIM_MODIFY,
                &unread,
                self.pulse.icon(),
                self.use_custom_tray_popup(),
            )
        {
            let (added, v4) = desktop::tray_add(self.host, &unread, self.pulse.icon());
            if added {
                self.tray_v4 = v4;
            }
        }
        self.tray_popup.update_items(self.host, self.dark, unread);
    }

    unsafe fn sync_taskbar(&mut self) {
        let key = self.current().filter(|c| c.embedded.is_some()).map(|c| (c.pid, c.start_time));
        self.taskbar_badge.set_client(key);
        self.taskbar_badge.sync(self.host, self.total_unread());
    }

    unsafe fn update_badges(&mut self) {
        // 有未读或待处理更新时闪烁托盘；有未读时图标轮流显示对应账号头像。
        self.pulse
            .sync(self.host, self.pending().is_some() || self.unread() > 0);
        self.sync_render();
        let unread = self.unread();
        let title = if unread > 0 {
            format!("Focus-IM · {unread} 个窗口有未读消息")
        } else {
            "Focus-IM".into()
        };
        let wanted = wide(&title);
        let mut cur = [0u16; 128];
        let len = GetWindowTextW(self.host, cur.as_mut_ptr(), cur.len() as i32) as usize;
        if cur[..len] != wanted[..wanted.len().saturating_sub(1)] {
            SetWindowTextW(self.host, wanted.as_ptr());
        }
        self.sync_taskbar();
        self.update_tray();
        self.invalidate_host();
    }

    unsafe fn refresh_list(&mut self) {
        self.ensure_active();
        self.tray_flash.sync_clients(&self.clients);
        if self.clients.iter().any(|c| c.embedded.is_some()) {
            self.hide_qq_tabs();
            SetTimer(self.host, notify::TRAY_INPUT, 15, None);
        } else {
            KillTimer(self.host, notify::TRAY_INPUT);
            self.native_click = notify::NativeClick::default();
        }
        self.update_badges();
    }

    unsafe fn layout(&mut self) {
        self.layout_inner(true);
    }

    unsafe fn schedule_fit_retry(&mut self, reset: bool) {
        let base = if reset { 0 } else { self.fit_retries };
        if let Some(next) = next_fit_retry(base, FIT_MAX_RETRIES, true) {
            self.fit_retries = next;
            SetTimer(self.host, FIT_TIMER, FIT_RETRY_MS, None);
        } else {
            KillTimer(self.host, FIT_TIMER);
        }
    }

    unsafe fn sync_surfaces(&mut self) -> SyncOutcome {
        let live = IsWindowVisible(self.host) != 0
            && IsIconic(self.host) == 0
            && self.current().is_some_and(|c| c.embedded.is_some());
        let mut outcome = SyncOutcome::default();
        let mut probe_parked = false;
        let area = ui::embed_area(self.host, self.settings.collapsed);
        let active_idx = self.active_index();
        // 先迁回并贴合显示活动窗，再停靠其余窗口，避免短暂暴露主窗 DComp 底色或标脏右侧客户区。
        if live {
            if let Some(a) = active_idx {
                let c = &mut self.clients[a];
                if c.embedded.is_some() && c.valid() && !c.hidden_by_close() {
                    match c.sync_surface(self.host, true, true, area) {
                        client::SurfaceSync::Restored => {
                            outcome.restored = true;
                            if !self.resizing {
                                c.place(area, true, true, false, true);
                            }
                        }
                        client::SurfaceSync::Deferred => outcome.deferred = true,
                        client::SurfaceSync::Unchanged => {}
                    }
                }
            }
        }
        for (i, c) in self.clients.iter_mut().enumerate() {
            if live && active_idx == Some(i) {
                continue;
            }
            if c.embedded.is_some() && c.valid() && !c.hidden_by_close() {
                let was_parked = c.parked();
                match c.sync_surface(self.host, live, active_idx == Some(i), area) {
                    client::SurfaceSync::Restored => outcome.restored = true,
                    client::SurfaceSync::Deferred => {
                        outcome.deferred = true;
                        // 单窗 PrintWindow 未排空时继续同步其余窗口，避免卡死窗拖死全局。
                        continue;
                    }
                    client::SurfaceSync::Unchanged => {}
                }
                // 新接入的 QQ 会先在前台账号后面初始化，再进入独立容器。
                // 容器就绪立即补采，不必等上一次空帧的重试时间。
                if live && !was_parked && c.parked() && c.account_avatar.is_none()
                    && c.badge_mode == desktop::BadgeMode::Account
                {
                    c.avatar_probe_at = None;
                    probe_parked = true;
                }
            }
        }
        if probe_parked {
            self.probe_accounts();
        }
        outcome
    }

    unsafe fn finish_deferred_work(&mut self, work: DeferredWork) {
        if !self.layout_inner(matches!(work, DeferredWork::Switch { .. })) {
            if matches!(work, DeferredWork::Switch { .. })
                && self.deferred_work == Some(DeferredWork::SyncOnly)
            {
                self.deferred_work = Some(work);
            }
            return;
        }
        if let DeferredWork::Switch { activate: true } = work {
            if let Some(i) = self.active_index() {
                if self.clients[i].embedded.is_some()
                    && !self.clients[i].parked()
                    && IsWindowVisible(self.host) != 0
                    && IsIconic(self.host) == 0
                    && !self.modal_open
                    && GetForegroundWindow() == self.host
                {
                    self.clients[i].activate();
                    let c = &mut self.clients[i];
                    if (c.account.is_none() && c.avatar_probe_at.is_none())
                        || (c.badge_mode == desktop::BadgeMode::Account && c.account_avatar.is_none())
                    {
                        c.avatar_probe_at = Some(Instant::now() + Duration::from_millis(100));
                    }
                }
            }
        }
        if matches!(work, DeferredWork::Switch { .. }) {
            self.schedule_fast_badge();
        }
    }

    unsafe fn layout_inner(&mut self, reorder: bool) -> bool {
        let sync = if self.resizing {
            SyncOutcome::default()
        } else {
            self.sync_surfaces()
        };
        if sync.deferred {
            self.deferred_work.get_or_insert(DeferredWork::SyncOnly);
            self.schedule_fit_retry(false);
        } else if self.deferred_work == Some(DeferredWork::SyncOnly) {
            self.deferred_work = None;
        }
        let reorder = reorder || sync.restored;
        self.sync_render();
        if IsIconic(self.host) != 0 || IsWindowVisible(self.host) == 0 {
            KillTimer(self.host, FIT_TIMER);
            return sync.restored;
        }
        let area = ui::embed_area(self.host, self.settings.collapsed);
        self.position_clients(area, reorder);
        self.invalidate_host();
        sync.restored
    }

    unsafe fn position_clients(&mut self, area: RECT, reorder: bool) {
        let visible = self.current().is_some_and(|c| c.embedded.is_some());
        let active_idx = self.active_index();
        if let Some(c) = self.current() {
            c.place(area, true, visible, self.resizing, reorder);
        }
        for (i, c) in self.clients.iter().enumerate() {
            if active_idx != Some(i) {
                c.place(area, false, visible, self.resizing, reorder);
            }
        }
        if visible && !self.resizing {
            self.schedule_fit_retry(true);
        } else {
            self.fit_retries = 0;
            KillTimer(self.host, FIT_TIMER);
        }
    }

    unsafe fn sync_client_positions(&self) {
        if IsIconic(self.host) != 0 || IsWindowVisible(self.host) == 0 {
            return;
        }
        for c in &self.clients {
            c.sync_screen_pos();
        }
    }

    unsafe fn hide_qq_tabs(&mut self) {
        for c in &self.clients {
            c.hide_qq_tab(&mut self.taskbar_badge, true);
        }
    }

    unsafe fn refit_embedded(&mut self) {
        KillTimer(self.host, FIT_TIMER);
        if self.resizing || IsIconic(self.host) != 0 || IsWindowVisible(self.host) == 0 {
            return;
        }
        let mut need_retry = false;
        if let Some(work) = self.deferred_work {
            let ready = match work {
                DeferredWork::Switch { .. } => self
                    .current()
                    .is_none_or(|c| {
                        badge::pause_guard_for(c.hwnd as usize, Duration::ZERO).is_drained()
                    }),
                DeferredWork::SyncOnly => true,
            };
            if ready {
                self.deferred_work = None;
                self.finish_deferred_work(work);
            } else {
                need_retry = true;
            }
        }
        if self.deferred_work.is_none() {
            for i in 0..self.clients.len() {
                if self.clients[i].embedded.is_some() && self.sync_client_control(i) {
                    return;
                }
            }
            if IsIconic(self.host) != 0 {
                return;
            }
            for c in &self.clients {
                if c.embedded.is_some() && !c.fit_child() {
                    need_retry = true;
                }
            }
            self.probe_accounts();
        } else {
            need_retry = true;
        }
        if need_retry {
            self.schedule_fit_retry(false);
        } else {
            self.fit_retries = 0;
            KillTimer(self.host, FIT_TIMER);
        }
    }

    // 有已嵌入子窗正卡在 PrintWindow（pause 未排空）时，避免同步 ShowWindow/激活拖死宿主。
    unsafe fn has_blocked_hidden_client(&self) -> bool {
        self.clients.iter().any(|c| {
            c.embedded.is_some()
                && c.valid()
                && !badge::pause_guard_for(c.hwnd as usize, Duration::ZERO).is_drained()
        })
    }

    unsafe fn flush_pending_close_toast(&mut self) {
        if IsWindowVisible(self.host) != 0
            && IsIconic(self.host) == 0
            && !self.has_blocked_hidden_client()
        {
            if let Some(msg) = self.pending_close_toast.take() {
                self.show_toast(msg);
            }
        }
    }

    fn embedded_qq_pids(&self) -> Vec<u32> {
        self.clients
            .iter()
            .filter(|c| c.kind == Kind::Qq && c.embedded.is_some())
            .map(|c| c.pid)
            .collect()
    }

    unsafe fn detach_classic_clients(&mut self) -> bool {
        let mut i = self.clients.len();
        let mut detached = 0usize;
        while i > 0 {
            i -= 1;
            if self.clients[i].classic_mode_while_embedded()
                && self.clients[i].detach_classic(&mut self.taskbar_badge)
            {
                let c = self.clients.remove(i);
                self.tray_flash.forget(c.number);
                self.native_click.forget(c.number);
                if self.active_id == Some(c.id) {
                    self.active_id = None;
                }
                if self.focused_id == Some(c.id) {
                    self.focused_id = None;
                }
                detached += 1;
            }
        }
        if detached == 0 {
            return false;
        }
        self.qq_classic_count = client::discover_qq_classic_count(&self.embedded_qq_pids());
        self.refresh_list();
        self.layout();
        let dlg = ACTIVE_DLG.get();
        if !dlg.is_null() && IsWindow(dlg) != 0 {
            PostMessageW(dlg, ui::DIALOG_REFRESH, 0, 0);
        }
        self.show_toast(ui::qq_classic_toast_text(self.qq_classic_count.max(1)));
        true
    }

    unsafe fn try_detach_closed_client(&mut self, i: usize) -> bool {
        let Some(c) = self.clients.get(i) else {
            return true;
        };
        let name = c.name();
        let closed_id = c.id;
        let closed_num = c.number;
        if self.clients[i].detach_keep_hidden(&mut self.taskbar_badge) {
            self.clients.remove(i);
            self.tray_flash.forget(closed_num);
            self.native_click.forget(closed_num);
            if self.active_id == Some(closed_id) {
                self.active_id = None;
            }
            if self.focused_id == Some(closed_id) {
                self.focused_id = None;
            }
            self.refresh_list();
            self.pending_close_toast = Some(format!("已将 {name} 收至原生托盘，请从系统托盘恢复"));
            true
        } else {
            self.pending_close_toast = Some(format!("正在将 {name} 收至原生托盘，请稍后重试"));
            false
        }
    }

    unsafe fn avoid_hidden_by_close(&mut self, idx: usize) {
        let Some(target_id) = self.clients.get(idx).map(|c| c.id) else {
            return;
        };
        if !self.clients[idx].hidden_by_close() {
            return;
        }
        if !self.try_detach_closed_client(idx) {
            if self.active_id == Some(target_id) {
                self.active_id = self
                    .clients
                    .iter()
                    .find(|c| !c.hidden_by_close())
                    .map(|c| c.id);
            }
            if self.focused_id == Some(target_id) {
                self.focused_id = self.active_id;
            }
        }
        self.sync_render();
    }

    unsafe fn sync_client_control(&mut self, i: usize) -> bool {
        if self.client_drag.is_some() {
            return false;
        }
        if self.clients.get(i).is_some_and(|c| {
            c.embedded
                .as_ref()
                .is_some_and(|e| GetTickCount64().saturating_sub(e.attached_at) < 300)
        }) {
            return false;
        }
        let Some(action) = self
            .clients
            .get(i)
            .and_then(|c| c.inspect_control(self.resizing))
        else {
            return false;
        };
        let host_active = IsWindowVisible(self.host) != 0 && IsIconic(self.host) == 0;
        let is_current = self.active_index() == Some(i);
        let guarded = self
            .control_guard
            .is_some_and(|t| t.elapsed() < Duration::from_millis(250));
        if action == client::ControlAction::Refit && IsIconic(self.host) == 0 {
            if let Some(c) = self.clients.get(i) {
                if !c.hidden_by_close() {
                    c.fit_child();
                }
            }
            return false;
        }
        if !host_active || !is_current || guarded || self.modal_open {
            if let Some(c) = self.clients.get(i) {
                if !c.hidden_by_close() && (IsIconic(c.hwnd) != 0 || IsZoomed(c.hwnd) != 0) {
                    ShowWindowAsync(c.hwnd, SW_RESTORE);
                }
            }
            return false;
        }
        match action {
            client::ControlAction::Minimize => {
                // 先让宿主在首帧立即最小化进任务栏，再后台静默恢复子窗正常态，彻底消除最小化瞬间的左下角小黑条和空白容器闪现。
                self.control_guard = Some(Instant::now());
                ShowWindow(self.host, SW_MINIMIZE);
                if let Some(c) = self.clients.get(i) {
                    if IsIconic(c.hwnd) != 0 {
                        ShowWindowAsync(c.hwnd, SW_RESTORE);
                    }
                }
            }
            client::ControlAction::Maximize => {
                // 绝不先 fit_child 把子窗缩回旧尺寸；直接一次性切换宿主最大化/还原，由 WM_SIZE 单步贴合最终目标尺寸，根治 QQ 白屏闪烁。
                self.control_guard = Some(Instant::now());
                ShowWindow(
                    self.host,
                    if IsZoomed(self.host) != 0 {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
            }
            client::ControlAction::Close => {
                // 不拦截 Esc。仅当主窗本身隐藏时收起宿主，保留父子关系。
                // 弹窗、预览、输入法取消等不会隐藏主窗的操作无需介入。
                let c = &self.clients[i];
                if c.kind.keep_on_hide() && IsWindow(c.hwnd) != 0 {
                    self.control_guard = Some(Instant::now());
                    PostMessageW(self.host, CLIENT_SELF_HIDE, c.hwnd as usize, 0);
                    return true;
                } else if self
                    .clients
                    .get(i)
                    .is_some_and(|c| IsWindow(c.hwnd) != 0 && !c.hidden_by_close())
                {
                    self.clients[i].set_hidden_by_close(true);
                    KillTimer(self.host, FIT_TIMER);
                    KillTimer(self.host, FAST_BADGE_TIMER);
                    let _ = self.try_detach_closed_client(i);
                    self.control_guard = Some(Instant::now());
                    PostMessageW(self.host, WM_CLOSE, 0, 0);
                    return true;
                }
            }
            client::ControlAction::Refit => {}
        }
        false
    }

    unsafe fn deactivate_client_to_host(&self, old: &Client) {
        let cur = GetFocus();
        if !cur.is_null()
            && (cur == old.hwnd || IsChild(old.hwnd, cur) != 0)
            && !old.hidden_by_close()
            && IsHungAppWindow(old.hwnd) == 0
        {
            // 短暂采样与切号相遇时，等本次采样结束并保持暂停至焦点交接完毕。
            // 仍在阻塞的窗口不能拖住宿主。
            let pause = badge::pause_guard_for(old.hwnd as usize, Duration::from_millis(40));
            if pause.is_drained() {
                SetFocus(self.host);
            }
        }
        old.deactivate();
    }

    unsafe fn select(&mut self, i: usize, activate: bool) {
        if i >= self.clients.len() {
            return;
        }
        if self.clients[i].hidden_by_close() {
            self.avoid_hidden_by_close(i);
            self.layout();
            self.flush_pending_close_toast();
            return;
        }
        let target_id = self.clients[i].id;
        let prev_idx = self.active_index();
        let same_account = prev_idx == Some(i);
        let switching = !same_account
            && self.current().is_some_and(|c| c.embedded.is_some())
            && self.clients[i].embedded.is_some()
            && IsIconic(self.host) == 0;
        if !same_account || activate {
            client::cancel_focus_unread();
        }
        if !same_account {
            if let Some(old) = prev_idx.and_then(|p| self.clients.get(p)) {
                // 切离旧账号（含 QQ 即将 park 离屏）前先将焦点归还宿主，对齐最小化/托盘隐藏语义。
                self.deactivate_client_to_host(old);
            }
            KillTimer(self.host, FAST_BADGE_TIMER);
            self.switch_quiet_at = Some(Instant::now());
        }
        self.active_id = Some(target_id);
        self.focused_id = Some(target_id);
        if activate && self.clients[i].embedded.is_some() {
            self.clients[i].acknowledge();
            self.tray_flash.acknowledge(self.clients[i].number);
        }
        self.update_badges();
        let already_laid_out = same_account
            && self.deferred_work.is_none()
            && self.clients[i]
                .embedded
                .as_ref()
                .is_none_or(|e| IsWindowVisible(e.pane) != 0 && !self.clients[i].parked());
        if switching {
            let new_hwnd = self.clients[i].hwnd as usize;
            let old_hwnd = prev_idx.map(|p| self.clients[p].hwnd as usize);
            let pause_new = badge::pause_guard_for(new_hwnd, badge::PAUSE_WAIT_TIMEOUT);
            let pause_old = old_hwnd
                .filter(|&h| h != new_hwnd)
                .map(|h| badge::pause_guard_for(h, badge::PAUSE_WAIT_TIMEOUT));
            let pair_drained = pause_new.is_drained()
                && pause_old.as_ref().is_none_or(|p| p.is_drained());
            if !pair_drained {
                self.deferred_work = Some(DeferredWork::Switch { activate });
                self.sync_render();
                self.invalidate_host();
                self.schedule_fit_retry(true);
                return;
            }
            self.deferred_work = None;
            let live = IsWindowVisible(self.host) != 0 && IsIconic(self.host) == 0;
            let area = ui::embed_area(self.host, self.settings.collapsed);
            // 先迁回并贴合显示新窗盖住旧窗，再移走旧窗离屏，避免露出 DComp 主窗底色或触发右侧标脏。
            if self.clients[i].embedded.is_some()
                && self.clients[i].valid()
                && !self.clients[i].hidden_by_close()
                && matches!(
                    self.clients[i].sync_surface(self.host, live, true, area),
                    client::SurfaceSync::Deferred
                )
            {
                self.deferred_work = Some(DeferredWork::Switch { activate });
                self.sync_render();
                self.invalidate_host();
                self.schedule_fit_retry(true);
                return;
            }
            self.clients[i].place(area, true, true, false, true);
            let mut old_deferred = false;
            if let Some(p) = prev_idx {
                if p != i
                    && self.clients[p].embedded.is_some()
                    && self.clients[p].valid()
                    && !self.clients[p].hidden_by_close()
                    && matches!(
                        self.clients[p].sync_surface(self.host, live, false, area),
                        client::SurfaceSync::Deferred
                    )
                {
                    old_deferred = true;
                }
            }
            for (idx, c) in self.clients.iter().enumerate() {
                if idx != i {
                    c.place(area, false, true, false, true);
                }
            }
            if old_deferred {
                self.deferred_work = Some(DeferredWork::SyncOnly);
            }
            self.schedule_fit_retry(true);
            // 只重绘左侧悬浮栏区域，绝不闪右侧已嵌入客户端。
            self.invalidate_host();
        } else if !already_laid_out {
            let pause = badge::pause_guard_for(
                self.clients[i].hwnd as usize,
                badge::PAUSE_WAIT_TIMEOUT,
            );
            if !pause.is_drained() {
                self.deferred_work = Some(DeferredWork::Switch { activate });
                self.sync_render();
                if IsIconic(self.host) == 0 {
                    let area = ui::embed_area(self.host, self.settings.collapsed);
                    InvalidateRect(
                        self.host,
                        &RECT {
                            left: 0,
                            top: 0,
                            right: area.left,
                            bottom: area.bottom,
                        },
                        0,
                    );
                }
                self.schedule_fit_retry(true);
                return;
            }
            self.deferred_work = None;
            self.layout();
        }
        if activate && self.clients[i].embedded.is_some() {
            if IsWindowVisible(self.host) != 0
                && IsIconic(self.host) == 0
                && GetForegroundWindow() != self.host
            {
                SetForegroundWindow(self.host);
            }
            self.clients[i].activate();
            // 仅当账号或有效头像缺失时才在切号后补采，已有账号与头像后切号不再重复全树 UIA ProbeAccount。
            let c = &mut self.clients[i];
            if (c.account.is_none() && c.avatar_probe_at.is_none())
                || (c.badge_mode == desktop::BadgeMode::Account && c.account_avatar.is_none())
            {
                c.avatar_probe_at = Some(Instant::now() + Duration::from_millis(100));
            }
            self.schedule_fit_retry(true);
        }
        // 切回/选中账号后立刻安排一次快速补采：飞书系此时已回到宿主可见区，可直接屏幕采样；
        // 微信/QQ 在有未读时也能尽快刷新，不再干等切号冷静期 + 450ms 轮询。
        // 若切号因采样暂停而延后，则由 finish_deferred_work 在布局完成后补排。
        self.schedule_fast_badge();
    }

    unsafe fn select_account(&mut self, i: usize) {
        // 单击和键盘切号只激活应用，保留客户端当前页面。
        self.select(i, true);
    }

    unsafe fn toggle_sidebar(&mut self) {
        let want_collapsed = !self.settings.collapsed;
        if !want_collapsed && IsZoomed(self.host) == 0 {
            let dpi = GetDpiForWindow(self.host).max(96) as i32;
            let need_client_w = ui::scale(ui::min_host_width(false), dpi);
            let cr = ui::rect(self.host);
            if cr.right < need_client_w {
                let mut wr = RECT::default();
                GetWindowRect(self.host, &mut wr);
                let extra_w = (wr.right - wr.left) - cr.right;
                let need_outer_w = need_client_w + extra_w;
                let mon = MonitorFromWindow(self.host, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(mon, &mut info) != 0 {
                    let work = info.rcWork;
                    if work.right - work.left < need_outer_w {
                        self.show_toast("窗口过窄，请拉宽后展开");
                        return;
                    }
                    let new_x = wr
                        .left
                        .clamp(work.left, (work.right - need_outer_w).max(work.left));
                    SetWindowPos(
                        self.host,
                        null_mut(),
                        new_x,
                        wr.top,
                        need_outer_w,
                        wr.bottom - wr.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
        self.settings.collapsed = want_collapsed;
        self.hover_card.hide();
        if !want_collapsed && !ui::reduced_motion() {
            self.text_alpha = 0.0;
            self.start_anim();
        } else {
            self.text_alpha = 1.0;
        }
        self.save();
        self.layout_inner(false);
        self.focus_current_client(false);
    }

    unsafe fn scan(&mut self) -> usize {
        if self.resizing || self.drag_start.is_some() {
            return 0;
        }
        self.detach_classic_clients();
        let before = self.current().map(|c| c.hwnd);
        let n = self.clients.len();
        self.clients.retain_mut(|c| {
            let keep = c.valid()
                || if c.hidden_by_close() {
                    !c.detach_keep_hidden(&mut self.taskbar_badge)
                } else {
                    !c.detach(&mut self.taskbar_badge, false)
                };
            if !keep {
                self.tray_flash.forget(c.number);
                self.native_click.forget(c.number);
            }
            keep
        });
        self.msaa.retain(|&(hwnd, generation), _| {
            self.clients.iter().any(|c| c.hwnd as usize == hwnd && c.generation == generation)
        });
        let reattach = std::mem::take(&mut self.pending_reattach);
        let startup_auto_attach = std::mem::take(&mut self.startup_auto_attach);
        // 首次扫描只处理启动策略（首启统一接入 / --startup 接入 / 更新后精确恢复），
        // 之后新发现（例如新登录、重新拉起）的客户端按「自动收入新客户端」设置决定是否自动接入。
        let runtime_auto_attach = self.auto_dock_primed && self.settings.auto_attach_enabled();
        let mut changed = self.clients.len() != n;
        let mut added = 0usize;
        let mut first_error = None;
        let mut fresh = client::discover();
        fresh.retain(|c| !self.clients.iter().any(|old| old.hwnd == c.hwnd));
        self.independent.retain(|t| IsWindow(t.hwnd as HWND) != 0);
        let mut launched = Vec::new();
        self.pending_launches.retain(|request| {
            if request.requested.elapsed() >= Duration::from_secs(180) {
                return false;
            }
            if let Some(id) = request.target(&fresh) {
                launched.push(id);
                return false;
            }
            true
        });
        let mut select_new = None;
        for mut c in fresh {
            if let Some(name) = self.settings.note_for(&c) {
                c.note = name;
            }
            let exact_reattach = reattach
                .iter()
                .any(|t| t.matches(c.hwnd as usize, c.pid, c.start_time));
            let manual = launched.contains(&c.id);
            let independent = self.independent.iter().any(|t| {
                t.matches(c.hwnd as usize, c.pid, c.start_time)
            });
            if exact_reattach || (!independent && (manual || startup_auto_attach || runtime_auto_attach)) {
                let foreground = GetForegroundWindow();
                match c.attach(self.host) {
                    Ok(()) if manual && (foreground == self.host || foreground == c.hwnd) => {
                        select_new = Some(c.id);
                    }
                    Ok(()) => {}
                    Err(reason) => {
                        first_error.get_or_insert_with(|| format!("{} · {reason}", c.label));
                    }
                }
            }
            self.clients.push(c);
            changed = true;
            added += 1;
        }
        self.auto_dock_primed = true;
        let qq_classic_count = client::discover_qq_classic_count(&self.embedded_qq_pids());
        let classic_changed = qq_classic_count != self.qq_classic_count;
        self.qq_classic_count = qq_classic_count;
        if changed {
            self.clients
                .sort_by_key(|c| (self.settings.rank(c), c.start_time, c.pid, c.hwnd));
            for i in 0..self.clients.len() {
                if self.clients[i].number == 0 {
                    let num = next_free_number(&self.clients);
                    self.clients[i].number = num;
                }
            }
            if self.settings.order.is_empty() && !self.clients.is_empty() {
                self.settings.remember(&self.clients);
                self.save();
            }
            self.active_id = before
                .and_then(|h| self.clients.iter().find(|c| c.hwnd == h).map(|c| c.id))
                .or_else(|| reattach.iter().find_map(|t| {
                    self.clients.iter()
                        .find(|c| c.embedded.is_some() && t.matches(c.hwnd as usize, c.pid, c.start_time))
                        .map(|c| c.id)
                }))
                .or_else(|| self.clients.first().map(|c| c.id));
            self.ensure_active();
            self.tray_flash.refresh_ids();
            self.refresh_list();
            self.layout();
            let dlg = ACTIVE_DLG.get();
            if !dlg.is_null() && IsWindow(dlg) != 0 {
                PostMessageW(dlg, ui::DIALOG_REFRESH, 0, 0);
            }
        } else if classic_changed {
            self.redraw_host();
            let dlg = ACTIVE_DLG.get();
            if !dlg.is_null() && IsWindow(dlg) != 0 {
                PostMessageW(dlg, ui::DIALOG_REFRESH, 0, 0);
            }
        }
        if !self.modal_open && !self.only_unread && IsWindowVisible(self.host) != 0
            && IsIconic(self.host) == 0
        {
            if let Some(i) = select_new.and_then(|id| self.index_of(id)) {
                self.select(i, true);
            }
        }
        if let Some(message) = first_error {
            self.show_toast(message);
        } else if classic_changed && qq_classic_count > 0
            && self.pending_launches.iter().any(|r| r.kind == Kind::Qq)
        {
            self.show_toast(ui::qq_classic_toast_text(qq_classic_count));
        }
        self.probe_accounts();
        added
    }

    unsafe fn manual_scan(&mut self) {
        let added = self.scan();
        if added == 0 && self.qq_classic_count > 0 {
            self.show_toast(ui::qq_classic_toast_text(self.qq_classic_count));
        }
    }

    unsafe fn probe_accounts(&mut self) {
        let now = Instant::now();
        let host_live = IsWindowVisible(self.host) != 0 && IsIconic(self.host) == 0;
        let active_id = self.active_id;
        for c in &mut self.clients {
            // 后台账号也要补采，但不能从重叠的桌面位置取图。
            // 飞书系禁止 PrintWindow，只有独立窗口或当前可见且未停靠的账号能屏幕取头像；
            // 其余情况先跳过，避免无头像的账号每 2 秒反复入队探测/下载。
            let feishu_can_capture = c.kind != Kind::Feishu
                || c.embedded.is_none()
                || (active_id == Some(c.id) && host_live && !c.parked());
            let need_avatar = prepare_avatar_probe(c, now)
                && feishu_can_capture
                && IsIconic(c.hwnd) == 0
                && IsWindowVisible(c.hwnd) != 0
                && IsIconic(GetAncestor(c.hwnd, GA_ROOT)) == 0;
            let need_account = should_probe_account(c, now);
            if !need_avatar && !need_account {
                continue;
            }
            // 下次允许重试的时间也标识本次请求。失败或没有回包时，保留重试。
            let avatar_at = need_avatar.then(|| now + Duration::from_secs(2));
            let next_attempt = c.account_attempt.wrapping_add(1);
            if self.account_tx.try_send(client::UiaRequest::ProbeAccount {
                id: c.id,
                avatar_at,
                allow_screen: c.embedded.is_none() || (self.active_id == Some(c.id) && !c.parked()),
                hwnd: c.hwnd as usize,
                pid: c.pid,
                kind: c.kind,
                want_account: need_account,
                account_attempt: need_account.then_some(next_attempt),
            }).is_ok() {
                if need_account {
                    c.account_probes += 1;
                    c.account_attempt = next_attempt;
                }
                if need_avatar {
                    record_avatar_probe_sent(c, avatar_at);
                }
            }
        }
    }

    // 手动重新识别账号：重置自动探测计数并让在途的旧结果失效。
    unsafe fn retry_accounts(&mut self, ids: &[u64]) -> usize {
        let mut requested = 0usize;
        for c in &mut self.clients {
            if c.account.is_some() || (!ids.is_empty() && !ids.contains(&c.id)) {
                continue;
            }
            c.account_probes = 0;
            c.account_attempt = c.account_attempt.wrapping_add(1);
            c.account_failure = None;
            c.account_failure_at = None;
            requested += 1;
        }
        if requested > 0 {
            self.probe_accounts();
            self.refresh_list();
            self.redraw_host();
            let dlg = ACTIVE_DLG.get();
            if !dlg.is_null() && IsWindow(dlg) != 0 {
                PostMessageW(dlg, ui::DIALOG_REFRESH, 0, 0);
            }
        }
        requested
    }

    unsafe fn apply_accounts(&mut self) {
        let before = self.current().map(|c| c.hwnd);
        let mut ui_changed = false;
        let mut sort_needed = false;
        let mut save_needed = false;
        let mut dialog_changed = false;
        let now = Instant::now();
        while let Ok(res) = self.account_rx.try_recv() {
            // id 跨接入保持不变，销毁后即使 HWND 和 PID 被复用也不会串号。
            let Some(i) = self
                .clients
                .iter()
                .position(|c| res.matches(c))
            else {
                continue;
            };
            let c = &mut self.clients[i];
            let switched = reset_changed_identity(c, res.account.as_deref(), &res.account_aliases);
            ui_changed |= switched;
            match res.avatar {
                Some(avatar) => {
                    ui_changed |= apply_avatar_update(c, avatar, now);
                }
                None if res.avatar_at.is_some() && c.account_avatar.is_none() => {
                    // 头像采集失败：保持延迟重试，避免每个扫描周期立刻重发。
                    if c.avatar_probe_at == res.avatar_at {
                        c.avatar_probe_at = Some(now + Duration::from_secs(2));
                    }
                }
                None => {}
            }
            if let Some(account) = res.account {
                if self.clients[i].account.as_deref() != Some(account.as_str()) {
                    self.clients[i].account = Some(account);
                    self.clients[i].account_aliases = res.account_aliases.clone();
                    self.clients[i].account_failure = None;
                    self.clients[i].account_failure_at = None;
                    if self.settings.migrate_account_aliases(&self.clients[i]) {
                        save_needed = true;
                    }
                    if let Some(prof) = self.settings.profile_for(&self.clients[i]) {
                        self.clients[i].tone = prof.tone;
                        self.clients[i].badge_mode = prof.resolved_mode();
                        self.clients[i].avatar_path = prof.avatar_path;
                        ui_changed = true;
                    }
                    if self.clients[i].note.is_empty() {
                        // 同一进程重登其他账号时不能再按窗口临时键取回上一个账号的备注。
                        let note = if switched {
                            self.settings.account_note(&self.clients[i])
                        } else {
                            self.settings.note_for(&self.clients[i])
                        };
                        if let Some(note) = note {
                            self.clients[i].note = note;
                            ui_changed = true;
                        }
                    } else {
                        let note = self.clients[i].note.clone();
                        self.settings.set_note(&self.clients[i], &note);
                        save_needed = true;
                    }
                    if self.settings.rank(&self.clients[i]) != usize::MAX {
                        sort_needed = true;
                        ui_changed = true;
                    }
                    dialog_changed = true;
                }
            } else if let Some(reason) = res.failure {
                if self.clients[i].account.is_none() {
                    let changed = self.clients[i].account_failure != Some(reason);
                    self.clients[i].account_failure = Some(reason);
                    self.clients[i].account_failure_at = Some(now);
                    ui_changed = true;
                    dialog_changed |= changed;
                }
            }
        }
        if sort_needed {
            self.clients
                .sort_by_key(|c| (self.settings.rank(c), c.start_time, c.pid, c.hwnd));
            if let Some(h) = before {
                if let Some(c) = self.clients.iter().find(|c| c.hwnd == h) {
                    self.active_id = Some(c.id);
                }
            }
        }
        if ui_changed {
            self.refresh_list();
            if sort_needed {
                self.layout();
            } else {
                self.redraw_host();
            }
        }
        if dialog_changed {
            let dlg = ACTIVE_DLG.get();
            if !dlg.is_null() && IsWindow(dlg) != 0 {
                PostMessageW(dlg, ui::DIALOG_REFRESH, 0, 0);
            }
        }
        if save_needed {
            self.settings.remember(&self.clients);
            self.save();
        }
    }

    fn manage_rows(&self) -> Vec<dialogs::ManageRow> {
        self.clients
            .iter()
            .map(|c| dialogs::ManageRow {
                id: c.id,
                kind: c.kind,
                label: c.label,
                name: c.name(),
                pid: c.pid,
                embedded: c.embedded.is_some(),
                failed: c.failed.clone(),
                needs_elevation: c.needs_elevation,
                account_failure: (c.account.is_none()
                    && c.account_probes >= client::ACCOUNT_AUTO_PROBES)
                    .then(|| c.account_failure.unwrap_or(client::ACCOUNT_FAIL_EXHAUSTED)),
                account_retryable: c.account.is_none()
                    && c.account_probes >= client::ACCOUNT_AUTO_PROBES,
            })
            .collect()
    }

    fn manage_summary(&self) -> String {
        let attached = self.clients.iter().filter(|c| c.embedded.is_some()).count();
        let free = self.clients.len().saturating_sub(attached);
        format!("已接入 {attached} 个，独立运行 {free} 个")
    }

    unsafe fn dock_ids(&mut self, ids: &[u64]) -> (usize, usize) {
        let host = self.host;
        let mut first_new = None;
        let mut first_failed = None;
        let mut ok_count = 0usize;
        let mut fail_count = 0usize;
        for &cid in ids {
            let Some(i) = self.index_of(cid) else {
                continue;
            };
            if self.clients[i].embedded.is_some() {
                continue;
            }
            match self.clients[i].attach(host) {
                Ok(()) => {
                    schedule_avatar_recheck_on_dock(&mut self.clients[i], Instant::now());
                    ok_count += 1;
                    if first_new.is_none() {
                        first_new = Some(i);
                    }
                }
                Err(_) => {
                    fail_count += 1;
                    if first_failed.is_none() {
                        first_failed = Some(i);
                    }
                }
            }
        }
        if let Some(first) = first_new {
            self.settings.remember(&self.clients);
            self.save();
            let target = if self.current().is_some_and(|c| c.embedded.is_some()) {
                self.active_index().unwrap_or(first)
            } else {
                first
            };
            for (i, c) in self.clients.iter().enumerate() {
                if i != target {
                    c.deactivate();
                }
            }
            self.tray_flash.refresh_ids();
            self.refresh_list();
            if target != first {
                self.layout();
            }
            self.select(target, true);
            self.probe_accounts();
        } else if let Some(failed_i) = first_failed {
            self.refresh_list();
            self.select(failed_i, false);
        } else if fail_count > 0 {
            self.refresh_list();
            self.layout();
        }
        if let Some(i) = first_failed {
            let reason = self.clients[i].failed.as_deref().unwrap_or("请刷新窗口后重试");
            self.show_toast(format!("已接入 {ok_count} 个，失败 {fail_count} 个。{reason}"));
        } else if ok_count == 1 {
            if let Some(name) = first_new.and_then(|i| self.clients.get(i)).map(Client::name) {
                self.show_toast(format!("已接入 {name}"));
            }
        } else if ok_count > 1 {
            self.show_toast(format!("已接入 {ok_count} 个窗口"));
        }
        (ok_count, fail_count)
    }

    unsafe fn dock_all(&mut self) {
        self.scan();
        let ids: Vec<u64> = self
            .clients
            .iter()
            .filter(|c| c.embedded.is_none())
            .map(|c| c.id)
            .collect();
        self.dock_ids(&ids);
    }

    unsafe fn dock_by_id(&mut self, id: u64) -> bool {
        let host = self.host;
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        if let Err(msg) = self.clients[idx].attach(host) {
            self.refresh_list();
            self.layout();
            self.show_toast(msg);
            return false;
        }
        schedule_avatar_recheck_on_dock(&mut self.clients[idx], Instant::now());
        self.settings.remember(&self.clients);
        self.save();
        self.refresh_list();
        self.select(idx, true);
        self.probe_accounts();
        true
    }

    unsafe fn pop_by_id(&mut self, id: u64) -> bool {
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        client::cancel_focus_unread();
        if self.clients[idx].hidden_by_close() {
            let ok = self.try_detach_closed_client(idx);
            self.layout();
            self.flush_pending_close_toast();
            return ok;
        }
        if !self.clients[idx].detach(&mut self.taskbar_badge, true) {
            self.show_toast("窗口未能弹出，请稍后重试");
            return false;
        }
        // 独立窗口收进原生托盘后可能从发现列表暂时消失，重新显示时仍尊重用户的弹出操作。
        let c = &self.clients[idx];
        let target = updater::ReattachTarget {
            hwnd: c.hwnd as usize,
            pid: c.pid,
            start_time: c.start_time,
        };
        if !self.independent.contains(&target) {
            self.independent.push(target);
        }
        let name = self.clients[idx].name();
        if self.clients[idx].valid() && IsHungAppWindow(self.clients[idx].hwnd) == 0 {
            SetForegroundWindow(self.clients[idx].hwnd);
        }
        self.settings.remember(&self.clients);
        self.save();
        self.refresh_list();
        self.layout();
        self.show_toast(format!("已弹出 {name}"));
        true
    }

    unsafe fn locate_by_id(&mut self, id: u64) {
        if let Some(idx) = self.index_of(id) {
            self.clients[idx].activate();
        }
    }

    unsafe fn pin_first_by_id(&mut self, id: u64) {
        if self.only_unread {
            return;
        }
        let Some(idx) = self.index_of(id) else {
            return;
        };
        if idx > 0 {
            let item = self.clients.remove(idx);
            self.clients.insert(0, item);
            self.settings.remember(&self.clients);
            self.save();
            self.refresh_list();
            self.layout();
            self.show_toast("已移到首位");
        }
    }

    unsafe fn sample(&mut self) {
        if self.resizing || self.clients.is_empty() {
            return;
        }
        if self.detach_classic_clients() {
            return;
        }
        let host_live = IsWindowVisible(self.host) != 0 && IsIconic(self.host) == 0;
        let hide_grace = !host_live
            && self
                .control_guard
                .is_some_and(|t| t.elapsed() < Duration::from_millis(220));
        if let Some(work) = self.deferred_work {
            let ready = match work {
                DeferredWork::Switch { .. } => self.current().is_none_or(|c| {
                    badge::pause_guard_for(c.hwnd as usize, Duration::ZERO).is_drained()
                }),
                DeferredWork::SyncOnly => true,
            };
            if ready {
                self.deferred_work = None;
                self.finish_deferred_work(work);
            }
        } else if !hide_grace {
            let sync = self.sync_surfaces();
            if sync.deferred {
                self.deferred_work.get_or_insert(DeferredWork::SyncOnly);
                self.schedule_fit_retry(false);
            } else if sync.restored {
                self.layout();
            }
        }
        for i in 0..self.clients.len() {
            if self.sync_client_control(i) {
                return;
            }
        }
        let mut changed = false;
        let mut refit_recovered = false;
        let mut clear_close_toast = false;
        let mut detached_closed = Vec::new();
        let active_idx = self.active_index();
        let idle_ms = user_idle_ms();
        // 飞书系未读数优先经 MSAA 读取（后台、托盘里同样有效）：先统一发起请求。
        let mut msaa_taken = vec![false; self.clients.len()];
        for i in 0..self.clients.len() {
            if self.clients[i].kind == Kind::Feishu
                && self.clients[i].embedded.is_some()
                && self.clients[i].valid()
            {
                msaa_taken[i] = self.poll_msaa(i, idle_ms, false);
            }
        }
        for (i, c) in self.clients.iter_mut().enumerate() {
            if c.embedded.is_none() || !c.valid() {
                continue;
            }
            if c.hidden_by_close() {
                if GetWindowLongW(c.hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
                    c.set_hidden_by_close(false);
                    clear_close_toast = true;
                    if host_live && active_idx == Some(i) {
                        c.fit_child();
                        refit_recovered = true;
                    }
                } else {
                    if badge::pause_guard_for(c.hwnd as usize, Duration::ZERO).is_drained() {
                        detached_closed.push(i);
                    }
                    continue;
                }
            }
            c.sync_pending_screen_pos();
            c.hide_qq_tab(&mut self.taskbar_badge, false);
            if let Some(n) = c.title_count() {
                if c.set_count(n) {
                    changed = true;
                }
            }
            let now = Instant::now();
            let is_chromium = c.kind.chromium();
            let is_parked = c.parked();
            if c.kind == Kind::Feishu {
                // 润工作只信「未读」行。仅其他品牌在 MSAA 不可用时允许前台像素补采。
                if c.unread_group_only() || msaa_taken[i] {
                    continue;
                }
                if !(active_idx == Some(i) && host_live && !is_parked) {
                    continue;
                }
            }
            // 用户正在与当前活跃前台窗口交互的静默期内（微信 250ms / Chromium 350ms）跳过其采样，后台窗口照常采样。
            if active_idx == Some(i)
                && host_live
                && !is_parked
                && self.last_pane_input.is_some_and(|t| {
                    now.saturating_duration_since(t) < Duration::from_millis(input_quiet_ms(is_chromium))
                })
            {
                continue;
            }
            let Some(e) = &mut c.embedded else { continue };
            let min_interval = badge_sample_interval(
                host_live,
                active_idx == Some(i) && !is_parked,
                idle_ms,
            );
            if should_skip_badge_sample(
                c.kind,
                is_parked,
                now,
                self.switch_quiet_at,
                e.last_badge_sample,
            ) || e
                .last_badge_sample
                .is_some_and(|last| now.saturating_duration_since(last) < min_interval)
            {
                continue;
            }
            self.sampler.send(badge::Request {
                kind: c.kind,
                hwnd: c.hwnd as usize,
                pid: c.pid,
                pane: e.pane as usize,
                generation: c.generation,
                root: if is_parked { e.surface } else { self.host } as usize,
                allow_full: is_parked || (active_idx == Some(i) && host_live),
            });
            e.last_badge_sample = Some(now);
        }
        if clear_close_toast {
            self.pending_close_toast = None;
        }
        if !detached_closed.is_empty() {
            for i in detached_closed.into_iter().rev() {
                self.try_detach_closed_client(i);
            }
            self.flush_pending_close_toast();
        }
        if refit_recovered {
            self.schedule_fit_retry(true);
        }
        if changed {
            self.update_badges();
        } else {
            self.sync_taskbar();
        }
    }

    // 安排一次当前账号的快速补采：切号、宿主从托盘/最小化恢复、重新激活、点击或焦点变化后，
    // 不必等下一个 450ms 轮询。微信/QQ 只在已有未读时快速补采（读后清零）；
    // 飞书系走毫秒级的屏幕 BitBlt，新消息 0→1 与读后清零都允许快速补采。
    unsafe fn schedule_fast_badge(&self) {
        if IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0 {
            return;
        }
        let Some(c) = self.current() else {
            return;
        };
        if !c.valid() || c.parked() || c.hidden_by_close() {
            return;
        }
        // 把连续焦点、点击和恢复事件合并成一次快速补读，避免阻塞同队列的账号切换。
        if c.kind == Kind::Feishu && (c.unread_group_only() || self.msaa_active(c)) {
            SetTimer(self.host, FAST_BADGE_TIMER, 90, None);
            return;
        }
        if c.kind != Kind::Feishu && !c.unread() {
            return;
        }
        let is_chromium = c.kind.chromium();
        // 飞书系冷静期（320ms）短于快速补采间隔（380ms），由 sample_fast_badge 再兜底校验。
        if c.kind != Kind::Feishu
            && is_chromium
            && should_skip_badge_sample(c.kind, false, Instant::now(), self.switch_quiet_at, None)
        {
            return;
        }
        SetTimer(self.host, FAST_BADGE_TIMER, fast_badge_ms(is_chromium), None);
    }

    unsafe fn sample_fast_badge(&mut self) {
        if self.resizing || IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0 {
            return;
        }
        let Some(i) = self.active_index() else {
            return;
        };
        // 飞书系未读已由 MSAA 提供时，像素补采不再参与，避免两路结果交替造成闪烁。
        if self.clients[i].kind == Kind::Feishu
            && (self.clients[i].unread_group_only() || self.msaa_active(&self.clients[i]))
        {
            if self.clients[i].valid() && !self.clients[i].parked() && !self.clients[i].hidden_by_close() {
                self.poll_msaa(i, 0, true);
            }
            return;
        }
        let now = Instant::now();
        let c = &mut self.clients[i];
        let is_chromium = c.kind.chromium();
        if self.last_pane_input.is_some_and(|t| {
            now.saturating_duration_since(t) < Duration::from_millis(input_quiet_ms(is_chromium))
        }) {
            return;
        }
        if !c.valid() || c.parked() || c.hidden_by_close() {
            return;
        }
        if c.kind != Kind::Feishu && !c.unread() {
            return;
        }
        let Some(e) = &mut c.embedded else {
            return;
        };
        if should_skip_badge_sample(c.kind, false, now, self.switch_quiet_at, e.last_badge_sample) {
            // 快速补采撞上切号冷静期时延迟到冷静期结束，而不是丢弃这次补采。
            if let Some(t) = self.switch_quiet_at {
                let quiet = Duration::from_millis(switch_quiet_ms(c.kind));
                let elapsed = now.saturating_duration_since(t);
                if elapsed < quiet {
                    let wait = (quiet - elapsed).as_millis().clamp(1, u32::MAX as u128) as u32;
                    SetTimer(self.host, FAST_BADGE_TIMER, wait, None);
                }
            }
            return;
        }
        self.sampler.send(badge::Request {
            kind: c.kind,
            hwnd: c.hwnd as usize,
            pid: c.pid,
            pane: e.pane as usize,
            generation: c.generation,
            root: self.host as usize,
            allow_full: fast_badge_allow_full(c.kind),
        });
        e.last_badge_sample = Some(now);
    }

    unsafe fn client_event(&mut self, event: u32, hwnd: HWND) {
        if hwnd.is_null() {
            return;
        }
        let matched = self.clients.iter().position(|c| {
            c.embedded.is_some() && (c.hwnd == hwnd || IsChild(c.hwnd, hwnd) != 0) && c.valid()
        });
        let Some(i) = matched.or_else(|| {
            if event == self.shell {
                notify::tray_owner(&self.clients, hwnd)
            } else {
                None
            }
        }) else {
            return;
        };
        let c = &mut self.clients[i];
        let parked_before = c.parked();
        if matches!(
            event,
            EVENT_SYSTEM_MINIMIZEEND | EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_SHOW
        ) {
            c.hide_qq_tab(&mut self.taskbar_badge, true);
        }
        if event == self.shell {
            if !c.unread_group_only() && !c.flash {
                c.flash = true;
                c.notify();
                self.update_badges();
            }
            return;
        }
        if event == EVENT_OBJECT_NAMECHANGE {
            if c.hwnd == hwnd {
                if let Some(n) = c.title_count() {
                    if c.set_count(n) {
                        self.update_badges();
                    }
                }
            }
            return;
        }
        if matches!(event, EVENT_SYSTEM_MOVESIZESTART | EVENT_OBJECT_LOCATIONCHANGE) {
            if c.hwnd == hwnd {
                // 0ms 即时响应客户端最大化/最小化按钮，绝不等待 450ms 定时器轮询。
                if IsIconic(c.hwnd) != 0 || IsZoomed(c.hwnd) != 0 {
                    let _ = self.sync_client_control(i);
                } else {
                    self.handle_client_drag_event(i, event);
                }
            }
            return;
        }
        if matches!(event, EVENT_SYSTEM_MINIMIZESTART | EVENT_OBJECT_HIDE) {
            if c.hwnd == hwnd {
                let _ = self.sync_client_control(i);
            }
            return;
        }
        let self_triggered = self
            .control_guard
            .is_some_and(|t| t.elapsed() < Duration::from_millis(400));
        if event == EVENT_OBJECT_SHOW {
            if c.hwnd != hwnd {
                return;
            }
            // 用户真点原生托盘恢复时即便仍在 400ms self_triggered 窗内也要立即复位 hidden_by_close。
            let cleared_hidden = c.hidden_by_close()
                && GetWindowLongW(c.hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
            if cleared_hidden {
                c.set_hidden_by_close(false);
                self.pending_close_toast = None;
            }
            if c.kind == Kind::Qq && !c.parked() && self.active_id == Some(c.id)
                && GetForegroundWindow() == self.host
                && (GetFocus() == self.host || GetFocus().is_null())
                && IsWindowVisible(c.hwnd) != 0
            {
                // SW_SHOW 可能晚于 activate() 完成，只给当前前台账号补焦点。
                self.focus_current_client(true);
                return;
            }
            if self_triggered || c.parked() {
                return;
            }
            if IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0 {
                let had_pending = self.clients[i].pending.is_some();
                self.show(Some(i));
                if had_pending {
                    self.focus_unread(i, false);
                }
            } else if cleared_hidden {
                c.fit_child();
                self.schedule_fit_retry(true);
            }
            return;
        }
        if event == EVENT_OBJECT_FOCUS {
            if c.parked()
                || (self_triggered
                    && (IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0))
            {
                return;
            }
            // 宿主可见且未最小化时，丢弃已隐藏旧账号的滞后焦点事件，防止切到失败/独立页或切号后被旧窗口抢回。
            if IsWindowVisible(self.host) != 0
                && IsIconic(self.host) == 0
                && c.embedded
                    .as_ref()
                    .is_some_and(|e| IsWindowVisible(e.pane) == 0)
            {
                return;
            }
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as _,
                ..Default::default()
            };
            if GetGUIThreadInfo(GetWindowThreadProcessId(hwnd, null_mut()), &mut gui) == 0
                || (gui.hwndFocus != hwnd && IsChild(hwnd, gui.hwndFocus) == 0)
            {
                return;
            }
            let is_chromium = c.kind.chromium();
            if !is_chromium && hwnd != c.hwnd {
                c.focus = hwnd;
            }
            if self.active_index() == Some(i)
                && IsIconic(self.host) == 0
                && IsWindowVisible(self.host) != 0
            {
                // 微信/QQ 内部焦点切换不再无限续杯静默期，改走单次快速补采。
                self.schedule_fast_badge();
                return;
            }
        }
        // 明确的原生还原事件可能紧跟最小化和离屏停靠发生。
        // 停靠中的微信、QQ 也可从原生托盘发出明确的主窗还原事件。
        // 子窗口、被动焦点和后台重绘不能借此唤醒已收起的宿主。
        let native_restore = event == EVENT_SYSTEM_MINIMIZEEND && self.clients[i].hwnd == hwnd
            && ((IsIconic(self.host) != 0 && IsWindowVisible(self.host) != 0)
                || (IsWindowVisible(self.host) == 0
                    && matches!(self.clients[i].kind, Kind::WeChat | Kind::Qq)
                    && !self.clients[i].hidden_by_close()));
        // 宿主代为最小化时会异步恢复子窗，它产生的 MINIMIZEEND 不能反向唤醒宿主。
        if self_triggered {
            return;
        }
        let host_hidden_or_min = IsWindowVisible(self.host) == 0 || IsIconic(self.host) != 0;
        if host_hidden_or_min && parked_before && !native_restore {
            // 已停靠到屏外表面的账号仍可能在迁移/重绘时产生前景或焦点事件；
            // 宿主已收起时必须忽略，否则会把 FocusWindow 从托盘自动弹出。
            return;
        }
        if host_hidden_or_min || self.active_index() != Some(i) {
            let had_pending = self.clients[i].pending.is_some();
            self.show(Some(i));
            if had_pending {
                self.focus_unread(i, false);
            }
        }
    }

    unsafe fn handle_client_drag_event(&mut self, i: usize, event: u32) {
        if self.resizing
            || self.modal_open
            || IsWindowVisible(self.host) == 0
            || IsIconic(self.host) != 0
            || self.active_index() != Some(i)
        {
            return;
        }
        if self.client_drag.is_some() {
            if let Some(c) = self.clients.get(i) {
                c.cancel_drag_and_fit();
            }
            return;
        }
        let Some(c) = self.clients.get(i) else {
            return;
        };
        if c.parked() {
            return;
        }
        let down = primary_mouse_down();
        if !down {
            return;
        }
        if self
            .control_guard
            .is_some_and(|t| t.elapsed() < Duration::from_millis(300))
        {
            return;
        }
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        let mut hr = RECT::default();
        GetWindowRect(self.host, &mut hr);
        let dpi = GetDpiForWindow(self.host).max(96) as i32;
        let offset = c.move_offset();
        // 仅当客户端已产生真实平移（>= 3px）才接管为宿主整体移动，避免双击顶部栏时微抖被拦截吞掉第二次点击。
        let triggered = match event {
            EVENT_OBJECT_LOCATIONCHANGE => {
                offset.is_some_and(|(dx, dy)| dx.abs() >= 3 || dy.abs() >= 3)
                    && c.embedded.as_ref().is_some_and(|e| {
                        let mut pr = RECT::default();
                        GetWindowRect(e.pane, &mut pr) != 0 && PtInRect(&pr, pt) != 0
                    })
            }
            EVENT_SYSTEM_MOVESIZESTART => {
                let edge = ui::scale(8, dpi);
                let on_resize_edge = IsZoomed(self.host) == 0
                    && (pt.x <= hr.left + edge
                        || pt.x >= hr.right - edge
                        || pt.y <= hr.top + edge
                        || pt.y >= hr.bottom - edge);
                !on_resize_edge && offset.is_some_and(|(dx, dy)| dx.abs() >= 3 || dy.abs() >= 3)
            }
            _ => false,
        };
        if !triggered {
            return;
        }
        let hwnd = c.hwnd;
        c.cancel_drag_and_fit();

        if IsZoomed(self.host) != 0 {
            let ratio = ((pt.x - hr.left) as f32 / (hr.right - hr.left).max(1) as f32).clamp(0.1, 0.9);
            ShowWindow(self.host, SW_RESTORE);
            let mut rr = RECT::default();
            GetWindowRect(self.host, &mut rr);
            let rw = rr.right - rr.left;
            let nx = pt.x - (rw as f32 * ratio).round() as i32;
            let ny = pt.y - ui::scale(18, dpi);
            SetWindowPos(
                self.host,
                null_mut(),
                nx,
                ny,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            self.layout_inner(false);
            GetWindowRect(self.host, &mut hr);
        } else if let Some((dx, dy)) = offset {
            let nx = hr.left + dx;
            let ny = hr.top + dy;
            SetWindowPos(
                self.host,
                null_mut(),
                nx,
                ny,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            hr.left = nx;
            hr.top = ny;
        }

        let start_host = POINT { x: hr.left, y: hr.top };
        self.client_drag = Some(ClientDrag {
            hwnd,
            start_cursor: pt,
            start_host,
            last_host: start_host,
        });
        client::set_pane_client_drag(true);
        badge::set_paused(true);
        SetCapture(self.host);
        SetTimer(self.host, CLIENT_DRAG_TIMER, 8, None);
    }

    unsafe fn finish_client_drag(&mut self) {
        let Some(drag) = self.client_drag.take() else {
            return;
        };
        KillTimer(self.host, CLIENT_DRAG_TIMER);
        if GetCapture() == self.host {
            ReleaseCapture();
        }
        client::set_pane_client_drag(false);
        badge::set_paused(false);
        if let Some(c) = self.clients.iter().find(|c| c.hwnd == drag.hwnd) {
            c.fit_child();
        }
        self.sync_client_positions();
        for c in &self.clients {
            c.refresh_close_hover();
        }
        self.save_window_rect();
    }

    unsafe fn tick_client_drag(&mut self) {
        let Some(mut drag) = self.client_drag.take() else {
            KillTimer(self.host, CLIENT_DRAG_TIMER);
            return;
        };
        if !primary_mouse_down()
            || IsWindowVisible(self.host) == 0
            || IsIconic(self.host) != 0
            || self.modal_open
        {
            self.client_drag = Some(drag);
            self.finish_client_drag();
            return;
        }
        if GetCapture() != self.host {
            SetCapture(self.host);
        }
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        let nx = drag.start_host.x + (pt.x - drag.start_cursor.x);
        let ny = drag.start_host.y + (pt.y - drag.start_cursor.y);
        if nx != drag.last_host.x || ny != drag.last_host.y {
            SetWindowPos(
                self.host,
                null_mut(),
                nx,
                ny,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            drag.last_host = POINT { x: nx, y: ny };
        }
        if let Some(c) = self.clients.iter().find(|c| c.hwnd == drag.hwnd) {
            if c.move_offset().is_some() {
                c.cancel_drag_and_fit();
            }
        }
        self.client_drag = Some(drag);
    }

    unsafe fn focus_clicked_pane(&mut self, pane: HWND) {
        if self.keyboard_focus {
            self.keyboard_focus = false;
            self.redraw_host();
        }
        if self
            .current()
            .is_some_and(|c| c.embedded.as_ref().is_some_and(|e| e.pane == pane))
        {
            self.focus_current_client(false);
        }
    }

    unsafe fn handle_pane_input(&mut self, pane: HWND) {
        client::cancel_focus_unread();
        self.last_pane_input = Some(Instant::now());
        self.last_pane_click = None;
        self.focus_clicked_pane(pane);
        self.schedule_fast_badge();
    }

    unsafe fn handle_pane_click(&mut self, pane: HWND, lp: isize) {
        // 第一时间取消挂起中的 UIA FocusUnread 并刷新前台交互静默期，绝不抢点或阻塞用户对话点击。
        client::cancel_focus_unread();
        self.last_pane_input = Some(Instant::now());
        self.focus_clicked_pane(pane);
        if self.resizing
            || self.modal_open
            || self.client_drag.is_some()
            || IsWindowVisible(self.host) == 0
            || IsIconic(self.host) != 0
        {
            return;
        }
        self.schedule_fast_badge();
        let Some(target_hwnd) = self
            .current()
            .filter(|c| c.embedded.as_ref().is_some_and(|e| e.pane == pane) && c.valid() && !c.parked())
            .map(|c| c.hwnd)
        else {
            return;
        };
        let pt = POINT {
            x: (lp & 0xffff) as i16 as i32,
            y: ((lp >> 16) & 0xffff) as i16 as i32,
        };
        let dpi = GetDpiForWindow(pane).max(96) as i32;
        if pt.y < 0 || pt.y > ui::scale(64, dpi) {
            self.last_pane_click = None;
            return;
        }
        let now = GetTickCount64();
        let is_dbl = self.last_pane_click.is_some_and(|(prev_pane, prev_pt, prev_t)| {
            prev_pane == pane
                && now.saturating_sub(prev_t) <= GetDoubleClickTime().max(200) as u64
                && (pt.x - prev_pt.x).abs() <= (GetSystemMetrics(SM_CXDOUBLECLK) / 2).max(4)
                && (pt.y - prev_pt.y).abs() <= (GetSystemMetrics(SM_CYDOUBLECLK) / 2).max(4)
        });
        if !is_dbl {
            self.last_pane_click = Some((pane, pt, now));
            return;
        }
        self.last_pane_click = None;
        let mut screen_pt = pt;
        if ClientToScreen(pane, &mut screen_pt) == 0 {
            return;
        }
        let screen_lp = ((screen_pt.y as u16 as usize) << 16 | (screen_pt.x as u16 as usize)) as isize;
        let mut ht = 0usize;
        let ok = SendMessageTimeoutW(
            target_hwnd,
            WM_NCHITTEST,
            0,
            screen_lp,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            30,
            &mut ht,
        ) != 0;
        if ok && ht == HTCAPTION as usize {
            SetTimer(self.host, DBLCLK_MAX_TIMER, 45, None);
        }
    }

    unsafe fn finish_pane_dblclk_maximize(&mut self) {
        KillTimer(self.host, DBLCLK_MAX_TIMER);
        if self.resizing
            || self.modal_open
            || self.client_drag.is_some()
            || IsWindowVisible(self.host) == 0
            || IsIconic(self.host) != 0
        {
            return;
        }
        // 若客户端原生 WS_MAXIMIZEBOX 通路已在 45ms 内触发最大化/还原，直接让位绝不双重切换。
        if self
            .control_guard
            .is_some_and(|t| t.elapsed() < Duration::from_millis(300))
        {
            return;
        }
        if self.current().is_some_and(|c| c.valid() && IsZoomed(c.hwnd) != 0) {
            return;
        }
        self.control_guard = Some(Instant::now());
        ShowWindow(
            self.host,
            if IsZoomed(self.host) != 0 {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            },
        );
    }

    unsafe fn focus_unread(&self, i: usize, after_current: bool) {
        if let Some(c) = self
            .clients
            .get(i)
            .filter(|c| c.valid() && !c.hidden_by_close())
        {
            if let Some(e) = &c.embedded {
                let cancel_gen = client::cancel_focus_unread();
                let _ = self.account_tx.try_send(client::UiaRequest::FocusUnread {
                    hwnd: c.hwnd as usize,
                    pid: c.pid,
                    generation: c.generation,
                    cancel_gen,
                    kind: c.kind,
                    pane: e.pane as usize,
                    after_current,
                });
            }
        }
    }

    unsafe fn focus_unread_by_id(&self, client_id: Option<u64>, after_current: bool) {
        if let Some(id) = client_id {
            if let Some(i) = self.index_of(id) {
                self.focus_unread(i, after_current);
            }
        }
    }

    unsafe fn open_unread_explicit(&mut self) {
        let target = self.pending().or_else(|| self.best_unread());
        let target_id = target.and_then(|i| self.clients.get(i)).map(|c| c.id);
        self.show(target);
        if target.is_some() {
            self.focus_unread_by_id(target_id, false);
        } else {
            self.show_toast("当前没有未读消息");
        }
    }

    unsafe fn open_unread_account(&mut self, client_id: u64) {
        self.tray_popup.hide();
        let states: Vec<(u64, bool, bool)> = self
            .clients
            .iter()
            .map(|c| (c.id, c.embedded.is_some(), c.valid()))
            .collect();
        let Some(idx) = resolve_open_account_target(&states, client_id) else {
            if IsWindowVisible(self.host) != 0 && IsIconic(self.host) == 0 {
                self.show_toast("该账号已弹出或关闭");
            }
            return;
        };
        let target_id = self.clients[idx].id;
        // show() 在主窗口已可见时可能提前 return，务必显式补调 focus_unread。
        self.show(Some(idx));
        self.focus_unread_by_id(Some(target_id), false);
    }

    unsafe fn next_unread_account_after(&mut self, start_idx: Option<usize>) {
        let attached: Vec<usize> = self
            .clients
            .iter()
            .enumerate()
            .filter(|(_, c)| c.embedded.is_some() && c.unread() && c.valid())
            .map(|(i, _)| i)
            .collect();
        if attached.is_empty() {
            self.show_toast("所有未读消息都看完了");
            return;
        }
        let next = match start_idx {
            Some(cur) => attached
                .iter()
                .copied()
                .find(|&i| i > cur)
                .unwrap_or(attached[0]),
            None => attached[0],
        };
        let switching_account = Some(next) != start_idx;
        if switching_account {
            self.select(next, true);
            self.focus_unread(next, false);
        } else {
            // 仅当前账号有未读且之后无更多会话：环绕回当前账号顶部尝试定位首个普通未读（不误清未读）。
            self.focus_unread(next, false);
        }
    }

    unsafe fn trigger_next_unread(&mut self) {
        let has_any = self
            .clients
            .iter()
            .any(|c| c.embedded.is_some() && c.unread() && c.valid());
        if !has_any {
            self.show_toast("所有未读消息都看完了");
            return;
        }
        if let Some(cur) = self.active_index() {
            let c = &self.clients[cur];
            if c.embedded.is_some() && c.unread() && c.valid() {
                self.focus_unread(cur, true);
                return;
            }
            self.next_unread_account_after(Some(cur));
        } else {
            self.next_unread_account_after(None);
        }
    }

    unsafe fn show(&mut self, target: Option<usize>) {
        client::cancel_focus_unread();
        KillTimer(self.host, PARK_TIMER);
        if let Some(i) = target.filter(|&i| i < self.clients.len()) {
            if self.clients[i].hidden_by_close() {
                self.avoid_hidden_by_close(i);
            } else {
                if IsWindowVisible(self.host) != 0
                    && IsIconic(self.host) == 0
                    && self.active_index() != Some(i)
                {
                    SetForegroundWindow(self.host);
                    self.select(i, true);
                    self.flush_pending_close_toast();
                    return;
                }
                if self.active_index() != Some(i) {
                    if let Some(old) = self.active_index().and_then(|p| self.clients.get(p)) {
                        self.deactivate_client_to_host(old);
                    }
                    KillTimer(self.host, FAST_BADGE_TIMER);
                    self.switch_quiet_at = Some(Instant::now());
                }
                self.active_id = Some(self.clients[i].id);
                self.focused_id = Some(self.clients[i].id);
                self.sync_render();
            }
        }
        if let Some(idx) = self.active_index() {
            self.avoid_hidden_by_close(idx);
        }
        // 只恢复窗口时保留待处理提醒，避免双击的首个 UP 改变未读优先级。
        if let Some(idx) = self.active_index().filter(|_| target.is_some()) {
            if self.clients[idx].embedded.is_some() && !self.clients[idx].hidden_by_close() {
                self.clients[idx].acknowledge();
                let num = self.clients[idx].number;
                self.tray_flash.acknowledge(num);
                self.update_badges();
            }
        }
        let has_blocked_hidden = self.has_blocked_hidden_client();
        if has_blocked_hidden && IsIconic(self.host) != 0 {
            // SWP_SHOWWINDOW 只改变可见性，不能还原最小化窗口。异步还原避免等待子窗口。
            ShowWindowAsync(self.host, SW_RESTORE);
            SetForegroundWindow(self.host);
        } else if has_blocked_hidden {
            SetWindowPos(
                self.host,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        } else {
            ShowWindow(
                self.host,
                if IsIconic(self.host) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            SetForegroundWindow(self.host);
        }
        self.layout();
        self.flush_pending_close_toast();
        // 从托盘/最小化恢复后立即补采当前账号，飞书系无需等下一轮 450ms 轮询。
        self.schedule_fast_badge();
        if !has_blocked_hidden {
            if let Some(idx) = self.active_index() {
                if self.clients[idx].embedded.is_some() && !self.clients[idx].hidden_by_close() {
                    self.clients[idx].activate();
                    self.update_badges();
                    return;
                }
            }
            SetFocus(self.host);
        } else {
            self.update_badges();
        }
    }

    unsafe fn release_impl(&mut self, announce_failure: bool) -> bool {
        client::cancel_focus_unread();
        let mut ok = true;
        for c in &mut self.clients {
            ok &= if c.hidden_by_close() {
                c.detach_keep_hidden(&mut self.taskbar_badge)
            } else {
                c.detach(&mut self.taskbar_badge, false)
            };
        }
        if !ok && announce_failure {
            self.refresh_list();
            self.show(None);
            self.show_toast("有窗口尚未恢复，已取消退出。请等应用响应后重试");
        }
        ok
    }

    unsafe fn release(&mut self) -> bool {
        self.release_impl(true)
    }

    unsafe fn prepare_shutdown(&mut self) {
        let host = self.host;
        DeregisterShellHookWindow(host);
        self.pulse.sync(host, false);
        self.taskbar_badge.set_client(None);
        self.taskbar_badge.sync(host, 0);
        self.tray_popup.hide();
        if self.tray {
            desktop::tray(host, NIM_DELETE, &[], self.pulse.icon(), false);
        }
    }

    unsafe fn shutdown_host(&mut self) {
        self.prepare_shutdown();
        DestroyWindow(self.host);
    }

    // 以管理员身份重启：通过 UAC 提权启动新进程（--elevated-from 旧 PID），
    // 成功后再释放已嵌入窗口并退出本进程，避免单实例检查把新进程挡回。
    unsafe fn restart_elevated(&mut self) {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        if client::is_elevated() {
            self.show_toast("Focus-IM 已以管理员身份运行");
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            self.show_toast("无法定位 Focus-IM 程序文件");
            return;
        };
        let exe_str = exe.to_string_lossy().into_owned();
        let reattach = self.reattach_targets();
        let mut params = format!("--elevated-from {}", std::process::id());
        if !reattach.is_empty() {
            params.push_str(" --reattach ");
            params.push_str(&updater::format_reattach_arg(&reattach));
        }
        let verb = wide("runas");
        let file = wide(&exe_str);
        let args = wide(&params);
        let dir = exe.parent().map(|p| wide(&p.to_string_lossy()));
        let result = ShellExecuteW(
            self.host,
            verb.as_ptr(),
            file.as_ptr(),
            args.as_ptr(),
            dir.as_ref().map_or(null(), |d| d.as_ptr()),
            SW_SHOWNORMAL,
        );
        if result as isize <= 32 {
            self.show_toast("未获得管理员授权，Focus-IM 保持原权限运行");
            return;
        }
        self.save_window_rect();
        let _ = self.release_impl(false);
        self.shutdown_host();
    }

    // 独立的一键退出：先尽力解除嵌入恢复窗口，再结束所有微信/QQ/飞书系/钉钉客户端进程。
    // 返回的 Some(..) 是仍有进程未能关闭时的提示文本，由调用方在释放 APP 借用后再弹窗，
    // 避免 MessageBox 嵌套消息循环期间重入宿主窗口过程。宿主窗口由调用方在提示后销毁。
    unsafe fn exit_close_clients(&mut self) -> Option<String> {
        self.save_window_rect();
        let _ = self.release_impl(false);
        let report = desktop::close_all_clients();
        self.prepare_shutdown();
        if report.remaining.is_empty() {
            return None;
        }
        let mut body = format!(
            "已结束 {} 个客户端进程，仍有 {} 个进程未能关闭：\n",
            report.terminated,
            report.remaining.len()
        );
        for (i, (pid, name)) in report.remaining.iter().take(8).enumerate() {
            if i > 0 {
                body.push('\n');
            }
            body.push_str(&format!("{name}（PID {pid}）"));
        }
        Some(body)
    }

    unsafe fn theme(&mut self) {
        self.dark = self.settings.dark();
        client::set_pane_theme(self.dark);
        let dcomp_active = RENDER.with(|cell| {
            cell.try_borrow()
                .ok()
                .and_then(|s| s.as_ref().map(|r| r.canvas.is_dcomp_active()))
                .unwrap_or(false)
        });
        let glass = desktop::title_style(self.host, self.dark, dcomp_active);
        client::set_pane_glass(glass);
        RENDER.with(|cell| {
            if let Ok(mut s) = cell.try_borrow_mut() {
                if let Some(r) = s.as_mut() {
                    r.canvas.set_glass_host(glass);
                }
            }
        });
        if self.tray_popup.is_visible() {
            let unread = self.unread_items();
            self.tray_popup.update_items(self.host, self.dark, unread);
        }
        self.sync_render();
        for c in &self.clients {
            if let Some(e) = &c.embedded {
                InvalidateRect(e.pane, null(), 1);
            }
        }
        RedrawWindow(
            self.host,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
        );
    }

    unsafe fn activate_hit(&mut self, hit: ui::Hit) {
        match hit {
            ui::Hit::Fold => self.toggle_sidebar(),
            ui::Hit::Account(vis_i) => {
                let vis = self.visible_indices();
                if let Some(&idx) = vis.get(vis_i) {
                    self.select_account(idx);
                }
            }
            ui::Hit::NoUnreadReset => {
                self.only_unread = false;
                self.redraw_host();
            }
            ui::Hit::Add => self.queue_modal(PendingModal::AddDialog),
            ui::Hit::Scenarios => self.queue_modal(PendingModal::ScenarioDialog),
            ui::Hit::Filter => {
                self.only_unread = !self.only_unread;
                self.redraw_host();
            }
            ui::Hit::NextUnread => self.command(ui::NEXT_UNREAD, 0),
            ui::Hit::Settings => self.queue_modal(PendingModal::SettingsDialog),
            ui::Hit::WinMin => {
                ShowWindow(self.host, SW_MINIMIZE);
            }
            ui::Hit::WinMax => {
                ShowWindow(
                    self.host,
                    if IsZoomed(self.host) != 0 {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
            }
            ui::Hit::WinClose => {
                PostMessageW(self.host, WM_CLOSE, 0, 0);
            }
            ui::Hit::HeroPrimary => {
                if let Some(c) = self.current() {
                    if c.failed.is_some() && c.needs_elevation && !client::is_elevated() {
                        self.restart_elevated();
                    } else if let Some(id) = self.active_id {
                        self.dock_by_id(id);
                    }
                } else {
                    self.queue_modal(PendingModal::AddDialog);
                }
            }
            ui::Hit::HeroSecondary => {
                if self.current().is_some() {
                    self.dock_all();
                } else {
                    self.manual_scan();
                }
            }
            ui::Hit::HeroLink => {
                let retry_account = self.current().is_some_and(|c| {
                    c.account.is_none() && c.account_probes >= client::ACCOUNT_AUTO_PROBES
                });
                if let Some(id) = self.active_id {
                    if retry_account {
                        let count = self.retry_accounts(&[id]);
                        if count > 0 {
                            self.show_toast("正在重新识别账号…");
                        }
                    } else {
                        self.locate_by_id(id);
                    }
                }
            }
            ui::Hit::None | ui::Hit::Caption => {}
        }
    }

    unsafe fn command(&mut self, id: usize, _code: u32) {
        let host = self.host;
        match id {
            ui::TOGGLE_SIDE => self.toggle_sidebar(),
            ui::DOCK_ALL => self.dock_all(),
            ui::LAUNCH => self.queue_modal(PendingModal::AddDialog),
            ui::SCAN => self.manual_scan(),
            ui::MENU => self.queue_modal(PendingModal::SettingsDialog),
            ui::MANAGE_WINDOWS => self.queue_modal(PendingModal::ManageDialog),
            ui::SHORTCUTS => self.queue_modal(PendingModal::ShortcutsDialog),
            ui::NOTE => {
                if let Some(cid) = self.focused_id.or(self.active_id) {
                    self.queue_modal(PendingModal::RenameAccount(cid));
                }
            }
            ui::LOCATE => {
                if let Some(cid) = self.active_id {
                    self.locate_by_id(cid);
                }
            }
            ui::DOCK => {
                if let Some(cid) = self.active_id {
                    self.dock_by_id(cid);
                }
            }
            ui::POP => {
                if let Some(cid) = self.active_id {
                    self.pop_by_id(cid);
                }
            }
            ui::PIN_FIRST => {
                if let Some(cid) = self.focused_id.or(self.active_id) {
                    self.pin_first_by_id(cid);
                }
            }
            ui::FILTER_UNREAD => {
                self.only_unread = !self.only_unread;
                self.redraw_host();
                self.show_toast(if self.only_unread {
                    "仅显示有未读的账号"
                } else {
                    "已显示全部账号"
                });
            }
            ui::NEXT_UNREAD => self.trigger_next_unread(),
            ui::WIN_MIN => {
                ShowWindow(host, SW_MINIMIZE);
            }
            ui::WIN_MAX => {
                ShowWindow(
                    host,
                    if IsZoomed(host) != 0 {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
            }
            ui::WIN_CLOSE => {
                PostMessageW(host, WM_CLOSE, 0, 0);
            }
            desktop::OPEN => self.show(None),
            desktop::RESTORE_NORMAL => self.show(None),
            desktop::OPEN_UNREAD => self.open_unread_explicit(),
            desktop::SCENARIOS => self.queue_modal(PendingModal::ScenarioDialog),
            desktop::EXIT_CLOSE_CLIENTS => self.queue_modal(PendingModal::ConfirmCloseClients),
            desktop::EXIT => {
                self.save_window_rect();
                if self.release() {
                    self.shutdown_host();
                }
            }
            desktop::AUTOSTART => {
                if let Err(e) = desktop::toggle_startup() {
                    self.show_toast(format!("自启设置未更改：{e}"));
                }
            }
            desktop::SYSTEM..=desktop::DARK => {
                self.settings.theme = id;
                self.theme();
                self.save();
            }
            _ => (),
        }
    }

    fn tab_stops(&self) -> Vec<ui::Hit> {
        let mut stops = vec![ui::Hit::Fold];
        let vis = self.visible_indices();
        if !vis.is_empty() {
            let focus_vis = self
                .focused_id
                .and_then(|fid| vis.iter().position(|&i| self.clients[i].id == fid))
                .unwrap_or(0);
            stops.push(ui::Hit::Account(focus_vis));
        } else if self.only_unread {
            stops.push(ui::Hit::NoUnreadReset);
        }
        stops.push(ui::Hit::Add);
        stops.push(ui::Hit::Scenarios);
        stops.push(ui::Hit::Filter);
        stops.push(ui::Hit::NextUnread);
        stops.push(ui::Hit::Settings);
        if self.current().is_none_or(|c| c.embedded.is_none()) {
            stops.push(ui::Hit::HeroPrimary);
            if self.current().is_none()
                || self.clients.iter().filter(|c| c.embedded.is_none()).count() > 1
            {
                stops.push(ui::Hit::HeroSecondary);
            }
            if self.current().is_some() {
                stops.push(ui::Hit::HeroLink);
            }
        }
        stops
    }

    unsafe fn handle_keydown(&mut self, vk: u16) -> bool {
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        let shift = GetKeyState(VK_SHIFT as i32) < 0;
        let alt = GetKeyState(VK_MENU as i32) < 0;
        if alt {
            match vk {
                0x42 /* 'B' */ => {
                    self.toggle_sidebar();
                    return true;
                }
                0x55 /* 'U' */ => {
                    self.command(ui::FILTER_UNREAD, 0);
                    return true;
                }
                VK_DOWN => {
                    self.command(ui::NEXT_UNREAD, 0);
                    return true;
                }
                _ => {}
            }
        }
        match vk {
            VK_TAB => {
                self.keyboard_focus = true;
                let stops = self.tab_stops();
                if let Some(pos) = stops.iter().position(|&h| h == self.focus) {
                    let next = if shift {
                        (pos + stops.len() - 1) % stops.len()
                    } else {
                        (pos + 1) % stops.len()
                    };
                    self.focus = stops[next];
                } else if let Some(&first) = stops.first() {
                    self.focus = first;
                }
                self.redraw_host();
                true
            }
            VK_UP | VK_DOWN => {
                self.keyboard_focus = true;
                let vis = self.visible_indices();
                if vis.is_empty() {
                    return false;
                }
                let cur_vis = match self.focus {
                    ui::Hit::Account(i) if i < vis.len() => i,
                    _ => self
                        .focused_id
                        .and_then(|fid| vis.iter().position(|&idx| self.clients[idx].id == fid))
                        .unwrap_or(0),
                };
                let next_vis = if vk == VK_UP {
                    cur_vis.saturating_sub(1)
                } else {
                    (cur_vis + 1).min(vis.len() - 1)
                };
                if ctrl && !self.only_unread && next_vis != cur_vis {
                    let from = vis[cur_vis];
                    let to = vis[next_vis];
                    let item = self.clients.remove(from);
                    let id = item.id;
                    self.clients.insert(to, item);
                    self.focused_id = Some(id);
                    self.focus = ui::Hit::Account(next_vis);
                    self.settings.remember(&self.clients);
                    self.save();
                    self.refresh_list();
                    self.layout();
                    return true;
                }
                // 方向键仅移动焦点，绝不自动切换当前账号！
                self.focused_id = Some(self.clients[vis[next_vis]].id);
                self.focus = ui::Hit::Account(next_vis);
                self.ensure_visible_row(next_vis);
                self.redraw_host();
                self.update_hover_card();
                true
            }
            VK_RETURN | VK_SPACE => {
                self.keyboard_focus = true;
                let target = self.focus;
                self.activate_hit(target);
                true
            }
            VK_F2 => {
                if let Some(cid) = self.focused_id.or(self.active_id) {
                    self.queue_modal(PendingModal::RenameAccount(cid));
                    return true;
                }
                false
            }
            VK_F5 => {
                self.manual_scan();
                true
            }
            VK_F10 if shift => {
                if let ui::Hit::Account(vis_i) = self.focus {
                    let vis = self.visible_indices();
                    if let Some(&idx) = vis.get(vis_i) {
                        let cid = self.clients[idx].id;
                        let anchor = self.screen_rect_for(ui::Hit::Account(vis_i));
                        self.queue_modal(PendingModal::AccountMenu(cid, anchor));
                        return true;
                    }
                }
                false
            }
            VK_ESCAPE => {
                if self.keyboard_focus {
                    self.keyboard_focus = false;
                    self.redraw_host();
                    self.focus_current_client(false);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    unsafe fn hit_at_lparam(&self, lp: isize) -> ui::Hit {
        let l = self.current_layout();
        let x = (lp & 0xffff) as i16 as f32 * 96.0 / l.dpi as f32;
        let y = ((lp >> 16) & 0xffff) as i16 as f32 * 96.0 / l.dpi as f32;
        l.hit_test_dip(x, y)
    }

    unsafe fn event(&mut self, m: u32, wp: usize, lp: isize) -> Option<isize> {
        let w = self.host;
        match m {
            WM_COMMAND => self.command(wp & 0xffff, (wp >> 16) as u32),
            ui::SELECT => self.select_account(wp),
            ui::MOVE => {
                let to = lp as usize;
                if !self.only_unread && wp < self.clients.len() && to < self.clients.len() && wp != to {
                    let item = self.clients.remove(wp);
                    let id = item.id;
                    self.clients.insert(to, item);
                    self.active_id = Some(id);
                    self.focused_id = Some(id);
                    self.settings.remember(&self.clients);
                    self.save();
                    self.refresh_list();
                    self.layout();
                }
            }
            ui::QUERY_STATE => {
                let vis = self.visible_indices();
                let res = match wp {
                    0 => vis.len() as isize,
                    1 => self.active_index().map_or(-1, |i| i as isize),
                    2 => self
                        .focused_id
                        .and_then(|fid| vis.iter().position(|&i| self.clients[i].id == fid))
                        .map_or(-1, |i| i as isize),
                    3 => self.clients.len() as isize,
                    4 => {
                        (self.settings.collapsed as isize)
                            | ((self.only_unread as isize) << 1)
                            | ((self.dark as isize) << 2)
                            | ((self.toast.is_some() as isize) << 3)
                    }
                    5 => self.current_layout().side_px as isize,
                    6 => self.current_layout().embed.top as isize,
                    7 => vis
                        .get(lp as usize)
                        .map_or(0, |&i| self.clients[i].hwnd as isize),
                    8 => RENDER.with(|c| {
                        c.try_borrow()
                            .ok()
                            .and_then(|s| s.as_ref().map(|r| r.canvas.is_dcomp_active() as isize))
                            .unwrap_or(0)
                    }),
                    9 => self.qq_classic_count as isize,
                    10 => RENDER.with(|c| {
                        c.try_borrow()
                            .ok()
                            .and_then(|s| s.as_ref().map(|r| r.canvas.is_glass_host() as isize))
                            .unwrap_or(0)
                    }),
                    11 => self.settings.scenarios().len() as isize,
                    _ => 0,
                };
                return Some(res);
            }
            ui::QUERY_HIT_POINT => {
                let hit = match wp {
                    0 => ui::Hit::Fold,
                    1 => ui::Hit::Account(lp as usize),
                    2 => ui::Hit::Add,
                    3 => ui::Hit::Filter,
                    4 => ui::Hit::NextUnread,
                    5 => ui::Hit::Settings,
                    6 => ui::Hit::WinMin,
                    7 => ui::Hit::WinMax,
                    8 => ui::Hit::WinClose,
                    9 => ui::Hit::HeroPrimary,
                    10 => ui::Hit::HeroSecondary,
                    11 => ui::Hit::HeroLink,
                    12 => ui::Hit::Scenarios,
                    _ => ui::Hit::None,
                };
                let l = self.current_layout();
                if let Some(r) = l.hit_rect(hit) {
                    let px_r = ui::dip_to_px_rect(r, l.dpi);
                    let cx = (px_r.left + px_r.right) / 2;
                    let cy = (px_r.top + px_r.bottom) / 2;
                    return Some((((cy as u16) as isize) << 16) | ((cx as u16) as isize));
                }
                return Some(-1);
            }
            ui::QUERY_ITEM_CHAR => {
                let vis = self.visible_indices();
                let Some(&idx) = vis.get(wp) else {
                    return Some(0);
                };
                let name = self.clients[idx].name();
                let code = name.encode_utf16().nth(lp as usize).unwrap_or(0);
                return Some(code as isize);
            }
            WM_MOUSEMOVE => {
                if self.client_drag.is_some() {
                    self.tick_client_drag();
                    return Some(0);
                }
                let mut ev = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: w,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut ev);
                let hit = self.hit_at_lparam(lp);
                if let Some((drag_id, start_pt, _)) = self.drag_start {
                    if GetCapture() == w && !self.only_unread {
                        let pt = POINT {
                            x: (lp & 0xffff) as i16 as i32,
                            y: ((lp >> 16) & 0xffff) as i16 as i32,
                        };
                        if (pt.x - start_pt.x).abs() > 4 || (pt.y - start_pt.y).abs() > 4 {
                            if let ui::Hit::Account(target_vis) = hit {
                                if self.drag_active != Some((drag_id, target_vis)) {
                                    self.drag_active = Some((drag_id, target_vis));
                                    self.redraw_host();
                                }
                            }
                        }
                        return Some(0);
                    }
                }
                if self.hover != hit {
                    self.hover = hit;
                    if matches!(hit, ui::Hit::Account(_)) || !self.tile_scales.is_empty() {
                        self.start_anim();
                    }
                    self.redraw_host();
                    self.update_hover_card();
                }
            }
            WM_MOUSELEAVE => {
                self.hover_card.hide();
                if self.hover != ui::Hit::None {
                    self.hover = ui::Hit::None;
                    if !self.tile_scales.is_empty() {
                        self.start_anim();
                    }
                    self.redraw_host();
                }
            }
            WM_NCMOUSEMOVE => {
                let mut ev = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: w,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut ev);
                let next_hover = if wp == HTMAXBUTTON as usize {
                    ui::Hit::WinMax
                } else {
                    ui::Hit::None
                };
                if self.hover != next_hover {
                    self.hover = next_hover;
                    self.redraw_host();
                }
                return None;
            }
            WM_NCMOUSELEAVE => {
                if self.hover == ui::Hit::WinMax || self.pressed == ui::Hit::WinMax {
                    self.hover = ui::Hit::None;
                    self.pressed = ui::Hit::None;
                    self.redraw_host();
                }
                return None;
            }
            WM_NCLBUTTONDOWN if wp == HTMAXBUTTON as usize => {
                self.pressed = ui::Hit::WinMax;
                self.redraw_host();
                return Some(0);
            }
            WM_NCLBUTTONUP if wp == HTMAXBUTTON as usize => {
                let was_max = self.pressed == ui::Hit::WinMax;
                self.pressed = ui::Hit::None;
                self.redraw_host();
                if was_max {
                    self.activate_hit(ui::Hit::WinMax);
                }
                return Some(0);
            }
            WM_NCLBUTTONDBLCLK if wp == HTCAPTION as usize => {
                ShowWindow(
                    w,
                    if IsZoomed(w) != 0 {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
                return Some(0);
            }
            WM_NCRBUTTONUP if wp == HTCAPTION as usize => {
                let x = (lp & 0xffff) as i16 as i32;
                let y = ((lp >> 16) & 0xffff) as i16 as i32;
                let sys = GetSystemMenu(w, 0);
                if !sys.is_null() {
                    let zoomed = IsZoomed(w) != 0;
                    EnableMenuItem(sys, SC_RESTORE, if zoomed { MF_ENABLED } else { MF_GRAYED });
                    EnableMenuItem(sys, SC_MAXIMIZE, if zoomed { MF_GRAYED } else { MF_ENABLED });
                    EnableMenuItem(sys, SC_SIZE, if zoomed { MF_GRAYED } else { MF_ENABLED });
                    EnableMenuItem(sys, SC_MOVE, if zoomed { MF_GRAYED } else { MF_ENABLED });
                    let cmd = TrackPopupMenu(
                        sys,
                        TPM_RETURNCMD | TPM_RIGHTBUTTON,
                        x,
                        y,
                        0,
                        w,
                        null(),
                    );
                    if cmd != 0 {
                        PostMessageW(w, WM_SYSCOMMAND, cmd as usize, 0);
                    }
                }
                return Some(0);
            }
            WM_LBUTTONDOWN => {
                self.sidebar_click = None;
                self.keyboard_focus = false;
                self.hover_card.hide();
                let hit = self.hit_at_lparam(lp);
                self.pressed = hit;
                if matches!(hit, ui::Hit::Account(_)) {
                    self.start_anim();
                }
                if let ui::Hit::Account(vis_i) = hit {
                    let vis = self.visible_indices();
                    if let Some(&idx) = vis.get(vis_i) {
                        let pt = POINT {
                            x: (lp & 0xffff) as i16 as i32,
                            y: ((lp >> 16) & 0xffff) as i16 as i32,
                        };
                        self.drag_start = Some((self.clients[idx].id, pt, vis_i));
                        SetCapture(w);
                    }
                } else if hit != ui::Hit::None && hit != ui::Hit::Caption {
                    SetCapture(w);
                }
                self.redraw_host();
            }
            WM_LBUTTONUP => {
                if self.client_drag.is_some() {
                    self.finish_client_drag();
                    return Some(0);
                }
                let hit = self.hit_at_lparam(lp);
                let pressed = std::mem::replace(&mut self.pressed, ui::Hit::None);
                let drag_start = self.drag_start.take();
                let drag_active = self.drag_active.take();
                if GetCapture() == w {
                    ReleaseCapture();
                }
                if let Some((drag_id, target_vis)) = drag_active {
                    let vis = self.visible_indices();
                    if !self.only_unread {
                        if let (Some(from_idx), Some(&to_idx)) =
                            (self.index_of(drag_id), vis.get(target_vis))
                        {
                            if from_idx != to_idx {
                                let item = self.clients.remove(from_idx);
                                self.clients.insert(to_idx, item);
                                self.active_id = Some(drag_id);
                                self.focused_id = Some(drag_id);
                                self.settings.remember(&self.clients);
                                self.save();
                                self.refresh_list();
                                self.layout();
                                return Some(0);
                            }
                        }
                    }
                    self.redraw_host();
                    return Some(0);
                }
                if let Some((drag_id, _, _)) = drag_start {
                    if let ui::Hit::Account(_) = hit {
                        if let Some(idx) = self.index_of(drag_id) {
                            let c = &self.clients[idx];
                            // 单击会确认纯闪烁提醒，双击时仍要允许查找该账号的未读会话。
                            let flash_only = !c.badge && c.unread_count() == 0
                                && (c.unread() || c.pending.is_some());
                            self.sidebar_click = Some((drag_id, flash_only));
                            self.select_account(idx);
                            return Some(0);
                        }
                    }
                }
                if pressed == hit && hit != ui::Hit::None && hit != ui::Hit::Caption {
                    self.activate_hit(hit);
                } else {
                    self.redraw_host();
                }
            }
            WM_LBUTTONDBLCLK => {
                let first = self.sidebar_click.take();
                let hit = self.hit_at_lparam(lp);
                if let ui::Hit::Account(vis_i) = hit {
                    let vis = self.visible_indices();
                    if let Some(&idx) = vis.get(vis_i) {
                        let c = &self.clients[idx];
                        if c.embedded.is_none() {
                            self.dock_by_id(c.id);
                        } else if self.active_id == Some(c.id)
                            && first.is_some_and(|(id, flash)| id == c.id && (flash || c.unread()))
                        {
                            // 未读筛选和异步刷新可能改变可见行，必须与首次单击的账号一致。
                            self.focus_unread(idx, false);
                        }
                    }
                }
            }
            WM_RBUTTONUP => {
                let hit = self.hit_at_lparam(lp);
                if let ui::Hit::Account(vis_i) = hit {
                    let vis = self.visible_indices();
                    if let Some(&idx) = vis.get(vis_i) {
                        let cid = self.clients[idx].id;
                        self.focused_id = Some(cid);
                        let mut pt = POINT {
                            x: (lp & 0xffff) as i16 as i32,
                            y: ((lp >> 16) & 0xffff) as i16 as i32,
                        };
                        ClientToScreen(w, &mut pt);
                        let anchor = RECT {
                            left: pt.x,
                            top: pt.y,
                            right: pt.x,
                            bottom: pt.y,
                        };
                        self.queue_modal(PendingModal::AccountMenu(cid, Some(anchor)));
                    }
                }
            }
            WM_CAPTURECHANGED => {
                self.pressed = ui::Hit::None;
                self.drag_start = None;
                self.drag_active = None;
                self.redraw_host();
            }
            WM_MOUSEWHEEL => {
                self.hover_card.hide();
                let delta = ((wp >> 16) as i16) as f32;
                let l = self.current_layout();
                if l.max_scroll > 0.0 {
                    self.scroll_y = (self.scroll_y - delta * 0.4).clamp(0.0, l.max_scroll);
                    self.redraw_host();
                }
            }
            WM_KEYDOWN => {
                if self.handle_keydown(wp as u16) {
                    return Some(0);
                }
                return None;
            }
            WM_SYSKEYDOWN => {
                if self.handle_keydown(wp as u16) {
                    return Some(0);
                }
                return None;
            }
            WM_TIMER if wp == SCAN_TIMER => {
                self.scan();
                let host_live = IsWindowVisible(w) != 0 && IsIconic(w) == 0;
                SetTimer(w, SCAN_TIMER, scan_interval_ms(host_live), None);
            }
            WM_TIMER if wp == BADGE_TIMER => {
                self.expire_toast_if_due();
                self.sample();
            }
            WM_TIMER if wp == FAST_BADGE_TIMER => {
                KillTimer(w, FAST_BADGE_TIMER);
                self.sample_fast_badge();
            }
            WM_TIMER if wp == TOAST_RETRY_TIMER => {
                KillTimer(w, TOAST_RETRY_TIMER);
                if let Some((text, requested)) = self.pending_toast.take() {
                    self.try_show_toast(text, requested);
                }
            }
            WM_TIMER if wp == TOAST_TIMER => self.clear_toast(),
            WM_TIMER if wp == ANIM_TIMER => self.tick_anim(),
            WM_TIMER if wp == CLIENT_DRAG_TIMER => self.tick_client_drag(),
            WM_TIMER if wp == DBLCLK_MAX_TIMER => self.finish_pane_dblclk_maximize(),
            WM_TIMER if wp == PARK_TIMER => {
                KillTimer(w, PARK_TIMER);
                if IsIconic(w) != 0 || IsWindowVisible(w) == 0 {
                    self.sync_surfaces();
                }
            }
            WM_TIMER if wp == FIT_TIMER => {
                self.refit_embedded();
                self.hide_qq_tabs();
            }
            WM_TIMER if wp == UPDATE_DELAY_TIMER => {
                KillTimer(w, UPDATE_DELAY_TIMER);
                if self.settings.auto_check_update {
                    self.start_update_check(false);
                }
            }
            WM_TIMER if wp == UPDATE_PERIOD_TIMER => {
                if self.settings.auto_check_update {
                    self.start_update_check(false);
                }
            }
            updater::UPDATE_EVENT => self.handle_update_events(),
            WM_TIMER if wp == notify::PULSE => {
                self.pulse.tick();
                let bits = self.pulse.state_bits() | ((self.total_unread() as isize) << 8);
                RENDER.with(|c| {
                    if let Ok(mut s) = c.try_borrow_mut() {
                        if let Some(r) = s.as_mut() {
                            r.pulse_bits = bits;
                        }
                    }
                });
                self.update_tray();
            }
            WM_TIMER if wp == notify::TRAY_INPUT => {
                if let Some(i) = self.native_click.poll(&self.clients, &self.tray_flash) {
                    let had_pending = self.clients[i].pending.is_some();
                    self.clients[i].hide_qq_tab(&mut self.taskbar_badge, true);
                    self.show(Some(i));
                    if had_pending {
                        self.focus_unread(i, false);
                    }
                }
            }
            notify::TRAY_FLASH_READY => {
                let updates = self.tray_flash.take_updates();
                let mut changed = false;
                for (num, active) in updates {
                    if let Some(c) = self.clients.iter_mut().find(|c| c.number == num) {
                        if c.set_tray_flash(active) {
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.update_badges();
                }
            }
            notify::PULSE_STATE => {
                return Some(self.pulse.state_bits() | ((self.total_unread() as isize) << 8));
            }
            WM_ACTIVATE if wp as u16 == WA_INACTIVE as u16 => {
                self.hover_card.hide();
                // 失活时收起顶层关闭热区，避免它残留为其它应用上方的可点击区域；
                // 重新激活时由下方分支按当前活动账号补回。
                for c in &self.clients {
                    c.clear_close_hover();
                }
                self.deactivate_all();
                return None;
            }
            WM_ACTIVATE if (wp & 0xffff) as u32 != WA_INACTIVE && (wp >> 16) == 0 => {
                if self.current().is_some_and(|c| c.parked())
                    && IsWindowVisible(w) != 0
                    && IsIconic(w) == 0
                {
                    self.layout_inner(false);
                }
                let active_idx = self.active_index();
                for (i, c) in self.clients.iter().enumerate() {
                    c.resync_close_overlay(active_idx == Some(i));
                }
                // 宿主重新激活/回到前台：被遮挡期间飞书系保留旧未读值，这里立即安排屏幕补采。
                self.schedule_fast_badge();
                if self.focus_current_client(true) {
                    return Some(0);
                }
                return None;
            }
            WM_SETFOCUS => {
                if self.focus_current_client(false) {
                    return Some(0);
                }
                return None;
            }
            badge::RESULT_READY => {
                let mut changed = false;
                while let Ok(res) = self.badge_rx.try_recv() {
                    if let Some(c) = self.clients.iter_mut().find(|c| {
                        c.kind == res.kind
                            && c.hwnd as usize == res.hwnd
                            && c.pid == res.pid
                            && c.generation == res.generation
                            && c.embedded.as_ref().is_some_and(|e| e.pane as usize == res.pane)
                            && c.valid()
                    }) {
                        if c.unread_group_only() && !res.accessibility {
                            continue;
                        }
                        if c.kind == Kind::Feishu {
                            if let Some(poll) = self.msaa.get_mut(&(res.hwnd, res.generation)) {
                                if !poll.accept(res.accessibility) {
                                    continue;
                                }
                            }
                        }
                        let (c_changed, _) = c.set_badge(res.badge);
                        changed |= c_changed;
                    }
                }
                if changed {
                    self.update_badges();
                }
            }
            badge::READY | badge::QQ_READY => {
                let kind = if m == badge::QQ_READY {
                    Kind::Qq
                } else {
                    Kind::WeChat
                };
                if let Some(c) = self.clients.iter_mut().find(|c| {
                    c.kind == kind
                        && c.embedded.as_ref().is_some_and(|e| e.pane as usize == wp)
                        && c.valid()
                }) {
                    let (changed, _) = c.set_badge(badge::Badge::from_lparam(lp));
                    if changed {
                        self.update_badges();
                    }
                }
            }
            client::NEXT_UNREAD_MISS => {
                // 工作线程找不到下一项后，宿主可能已经收起或失活，不能再跳到别的账号。
                let foreground = GetForegroundWindow();
                if self.modal_open || IsIconic(w) != 0 || IsWindowVisible(w) == 0
                    || (!foreground.is_null() && foreground != w)
                {
                    return Some(0);
                }
                let hwnd = wp;
                let gen = lp as u64;
                if let Some(cur) = self.active_index() {
                    let c = &self.clients[cur];
                    if c.hwnd as usize == hwnd && c.generation == gen {
                        self.next_unread_account_after(Some(cur));
                    }
                }
            }
            client::ACCOUNT_READY => self.apply_accounts(),
            client::PANE_CLICK => self.handle_pane_click(wp as HWND, lp),
            client::PANE_INPUT => self.handle_pane_input(wp as HWND),
            CLIENT_EVENT => self.client_event(wp as u32, lp as HWND),
            WM_ENTERSIZEMOVE => {
                self.resizing = true;
                badge::set_paused(true);
                for c in &self.clients {
                    c.clear_close_hover();
                }
                KillTimer(w, FIT_TIMER);
            }
            WM_SIZE if wp as u32 == SIZE_MINIMIZED => {
                KillTimer(w, FAST_BADGE_TIMER);
                self.clear_toast();
                for c in &self.clients {
                    c.clear_close_hover();
                }
                if GetFocus() != w {
                    SetFocus(w);
                }
                self.deactivate_all();
                // 延迟 220ms 离屏停靠，避免最小化动画首帧就抽走 QQ/微信画面造成白壳闪烁。
                SetTimer(w, PARK_TIMER, 220, None);
                self.taskbar_badge.reapply(w, self.total_unread());
            }
            WM_SIZE if wp as u32 != SIZE_MINIMIZED => {
                KillTimer(w, PARK_TIMER);
                self.expire_toast_if_due();
                let restored = self.layout_inner(false);
                if !self.resizing && matches!(wp as u32, SIZE_MAXIMIZED | SIZE_RESTORED) {
                    self.save_window_rect();
                    if (restored || GetFocus() == w) && (GetActiveWindow() == w || GetFocus() == w) {
                        self.focus_current_client(true);
                    }
                }
                // 取消最小化/恢复窗口后布局已把停靠的飞书系迁回宿主，立即补采当前账号。
                if !self.resizing {
                    self.schedule_fast_badge();
                }
            }
            WM_MOVE if !self.resizing && IsIconic(w) == 0 => {
                // 关闭热区是宿主拥有的顶层弹窗，不随宿主自动移动；拖动中也要跟随宿主位置。
                for c in &self.clients {
                    c.refresh_close_hover();
                }
                if self.client_drag.is_none() {
                    self.sync_client_positions();
                }
                return None;
            }
            WM_SHOWWINDOW if wp == 0 => {
                self.clear_toast();
                KillTimer(w, FIT_TIMER);
                KillTimer(w, FAST_BADGE_TIMER);
                for c in &self.clients {
                    c.clear_close_hover();
                }
                SetTimer(w, PARK_TIMER, 220, None);
                return None;
            }
            WM_SHOWWINDOW => {
                KillTimer(w, PARK_TIMER);
                PostMessageW(w, RESIZE, 0, 0);
                return None;
            }
            WM_DISPLAYCHANGE => {
                RENDER.with(|cell| {
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        if let Some(r) = s.as_mut() {
                            r.canvas.mark_dcomp_monitor_dirty();
                        }
                    }
                });
                InvalidateRect(w, null(), 0);
                PostMessageW(w, RESIZE, 0, 0);
                return None;
            }
            WM_EXITSIZEMOVE => {
                self.resizing = false;
                badge::set_paused(false);
                self.save_window_rect();
                self.layout_inner(false);
            }
            RESIZE if wp == WM_DPICHANGED as usize => {
                RENDER.with(|cell| {
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        if let Some(r) = s.as_mut() {
                            r.canvas.mark_dcomp_monitor_dirty();
                        }
                    }
                });
                self.layout_inner(false);
                self.taskbar_badge.reapply(w, self.total_unread());
            }
            RESIZE => {
                self.layout_inner(false);
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOMPOSITIONCHANGED => self.theme(),
            WM_CLOSE | CLIENT_SELF_HIDE => {
                // 客户端刚隐藏后可能已经切号或恢复。过期事件不能收起当前账号。
                if m == CLIENT_SELF_HIDE && !self.current().is_some_and(|c| {
                    c.hwnd as usize == wp && c.kind.keep_on_hide() && c.embedded.is_some()
                        && c.valid() && !c.parked()
                        && GetWindowLongW(c.hwnd, GWL_STYLE) as u32 & WS_VISIBLE == 0
                }) {
                    return Some(0);
                }
                KillTimer(w, FAST_BADGE_TIMER);
                KillTimer(w, FIT_TIMER);
                self.save_window_rect();
                let unread = self.unread_items();
                if self.tray
                    && desktop::tray(
                        w,
                        NIM_MODIFY,
                        &unread,
                        self.pulse.icon(),
                        self.use_custom_tray_popup(),
                    )
                {
                    self.clear_toast();
                    let cur_focus = GetFocus();
                    let focus_hung = !cur_focus.is_null()
                        && (IsHungAppWindow(cur_focus) != 0
                            || self.clients.iter().any(|c| {
                                c.embedded.is_some()
                                    && c.valid()
                                    && (cur_focus == c.hwnd || IsChild(c.hwnd, cur_focus) != 0)
                                    && (c.hidden_by_close()
                                        || IsHungAppWindow(c.hwnd) != 0
                                        || !badge::pause_guard_for(
                                            c.hwnd as usize,
                                            Duration::ZERO,
                                        )
                                        .is_drained())
                            }));
                    if cur_focus != w && !focus_hung {
                        SetFocus(w);
                    }
                    for c in &self.clients {
                        c.clear_close_hover();
                    }
                    self.deactivate_all();
                    let has_blocked_child = self.has_blocked_hidden_client();
                    self.control_guard = Some(Instant::now());
                    if has_blocked_child {
                        // 有子窗正卡在 PrintWindow 内时，同步 ShowWindow(SW_HIDE) 会经隐式输入队列等待该子窗。
                        SetWindowPos(
                            w,
                            null_mut(),
                            0,
                            0,
                            0,
                            0,
                            SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    } else {
                        ShowWindow(w, SW_HIDE);
                    }
                } else if m == CLIENT_SELF_HIDE {
                    // Explorer 重启等情况下托盘可能暂不可用。保留任务栏入口，不能因按 Esc 退出。
                    self.deactivate_all();
                    ShowWindow(w, SW_MINIMIZE);
                    SetTimer(w, PARK_TIMER, 220, None);
                } else {
                    self.command(desktop::EXIT, 0);
                }
            }
            WM_ENDSESSION if wp != 0 => {
                self.release();
            }
            desktop::OPEN_ACCOUNT => {
                self.open_unread_account(desktop::decode_client_id(wp, lp));
            }
            desktop::TRAY => match desktop::parse_tray_callback(self.tray_v4, wp, lp) {
                desktop::TrayEvent::DoubleClick => {
                    self.tray_popup.hide();
                    let window_ms = tray_dblclick_window_ms(GetDoubleClickTime());
                    let _ = should_skip_tray_restore(
                        WM_LBUTTONDBLCLK,
                        Instant::now(),
                        &mut self.last_tray_open,
                        &mut self.skip_next_tray_up,
                        window_ms,
                    );
                    self.open_unread_explicit();
                    return Some(0);
                }
                desktop::TrayEvent::Select { from_nin_select } => {
                    self.tray_popup.hide();
                    let now = Instant::now();
                    // v4 下单次左键点击会连续发 WM_LBUTTONUP + NIN_SELECT，仅跳过紧随其后的 NIN_SELECT。
                    if from_nin_select {
                        let dup = self.last_tray_lbuttonup.is_some_and(|last| {
                            now.saturating_duration_since(last) < Duration::from_millis(80)
                        });
                        if dup {
                            return Some(0);
                        }
                    } else {
                        // 在双击防抖前记录时间戳，保证被吞掉的双击余振 UP 之后的配对 NIN_SELECT 也会被去重。
                        self.last_tray_lbuttonup = Some(now);
                    }
                    let window_ms = tray_dblclick_window_ms(GetDoubleClickTime());
                    if should_skip_tray_restore(
                        WM_LBUTTONUP,
                        now,
                        &mut self.last_tray_open,
                        &mut self.skip_next_tray_up,
                        window_ms,
                    ) {
                        return Some(0);
                    }
                    self.show(None);
                }
                desktop::TrayEvent::ContextMenu => {
                    self.tray_popup.hide();
                    self.queue_modal(PendingModal::TrayMenu);
                }
                desktop::TrayEvent::PopupOpen(fallback_pt) => {
                    if self.modal_open {
                        self.tray_popup.hide();
                    } else {
                        let unread = self.unread_items();
                        if unread.is_empty() {
                            self.tray_popup.hide();
                        } else if !self.tray_popup.show(
                            w,
                            self.dark,
                            unread,
                            desktop::tray_icon_rect(w),
                            fallback_pt.map(|(x, y)| POINT { x, y }),
                        ) {
                            self.tray_popup_available = false;
                            self.update_tray();
                        }
                    }
                }
                desktop::TrayEvent::PopupClose => {
                    self.tray_popup.notify_popup_close();
                }
                desktop::TrayEvent::Ignore => (),
            },
            WM_TIMER if wp == TASKBAR_REFRESH_TIMER => {
                KillTimer(w, TASKBAR_REFRESH_TIMER);
                if IsWindowVisible(w) != 0 {
                    self.taskbar_badge.reapply(w, self.total_unread());
                }
            }
            _ if m == self.taskbar_btn && m != 0 => {
                self.taskbar_badge.reapply(w, self.total_unread());
            }
            _ if m == self.taskbar && m != 0 => {
                let unread = self.unread_items();
                // 重建托盘时先尝试修改现有图标，避免重复创建图标，也不抢占前台焦点。
                if desktop::tray(
                    w,
                    NIM_MODIFY,
                    &unread,
                    self.pulse.icon(),
                    self.use_custom_tray_popup(),
                ) {
                    self.tray = true;
                    self.tray_v4 = desktop::tray_set_version_v4(w);
                    if self.tray_v4 && !unread.is_empty() && self.tray_popup_available {
                        let _ = desktop::tray(w, NIM_MODIFY, &unread, self.pulse.icon(), true);
                    }
                } else {
                    let (added, v4) = desktop::tray_add(w, &unread, self.pulse.icon());
                    self.tray = added;
                    self.tray_v4 = v4;
                }
                self.hide_qq_tabs();
                self.taskbar_badge.reapply(w, self.total_unread());
                if !self.tray && IsWindowVisible(w) == 0 {
                    ShowWindow(w, SW_SHOWNOACTIVATE);
                    self.layout();
                    self.show_toast("系统托盘暂不可用，主窗口已保持可见");
                }
            }
            _ if m == self.shell && m != 0 && wp as u32 == HSHELL_WINDOWCREATED => {
                if let Some(c) = self.clients.iter().find(|c| c.hwnd == lp as HWND) {
                    c.hide_qq_tab(&mut self.taskbar_badge, true);
                }
            }
            _ if m == self.shell && m != 0 && wp as u32 == (HSHELL_REDRAW | HSHELL_HIGHBIT) => {
                self.client_event(m, lp as HWND);
            }
            _ => return None,
        }
        Some(0)
    }
}

// 在释放 APP 可变借用后执行弹窗，彻底避免重入期间丢事件，并在弹窗返回后按稳定 ID 再次验证目标。
unsafe fn run_pending_modal(host: HWND) {
    let extracted = APP.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        let app = state.as_mut()?;
        if app.modal_open {
            return None;
        }
        let modal = app.pending_modal.take()?;
        app.modal_open = true;
        client::set_pane_modal_open(true);
        let dark = app.dark;
        let theme = app.settings.theme;
        let unread_items = app.unread_items();
        let only_unread = app.only_unread;
        let settings_snap = app.settings_snap(None);
        let scenario_snap = app.scenario_snap(None);
        if matches!(modal, PendingModal::AddDialog) {
            app.scan();
        }
        let manage_init = (app.manage_rows(), app.manage_summary(), app.qq_classic_count);
        let rename_init = match &modal {
            PendingModal::RenameAccount(cid) => app.index_of(*cid).map(|i| {
                let c = &app.clients[i];
                let tone = c.tone.unwrap_or_else(|| c.number.saturating_sub(1)) % ui::TONES.len();
                (
                    c.note.clone(),
                    c.name().to_owned(),
                    tone,
                    c.badge_mode,
                    c.account_avatar.is_some(),
                    c.avatar_path.clone(),
                )
            }),
            _ => None,
        };
        let extra = match &modal {
            PendingModal::AccountMenu(cid, _) => app.index_of(*cid).map(|i| {
                let c = &app.clients[i];
                let st = if c.embedded.is_some() {
                    "已接入"
                } else {
                    "独立窗口"
                };
                let account_failure = if c.account.is_none()
                    && c.account_probes >= client::ACCOUNT_AUTO_PROBES
                {
                    c.account_failure.unwrap_or(client::ACCOUNT_FAIL_EXHAUSTED)
                } else {
                    ""
                };
                format!(
                    "{}\n{} · {st}\n{}\n{}",
                    c.name(),
                    c.label,
                    c.embedded.is_some() as u8,
                    account_failure
                )
            }),
            _ => None,
        };
        Some((
            modal,
            dark,
            theme,
            unread_items,
            only_unread,
            settings_snap,
            scenario_snap,
            manage_init,
            rename_init,
            extra,
        ))
    });
    let Some((
        modal,
        dark,
        theme,
        unread_items,
        only_unread,
        settings_snap,
        scenario_snap,
        manage_init,
        rename_init,
        extra,
    )) = extracted
    else {
        return;
    };
    let mut followup: Option<PendingModal> = None;
    let mut do_exit = false;
    let mut do_exit_close_clients = false;
    let mut do_restart_elevated = false;
    match modal {
        PendingModal::TrayMenu => {
            desktop::menu(host, theme, dark, &unread_items, None);
        }
        PendingModal::SettingsDialog => {
            // 用户在「程序位置」里选了“保存并重启”：设置弹窗关闭后立即执行。
            let mut move_now: Option<String> = None;
            let next = dialogs::show_settings(
                host,
                settings_snap,
                |dlg| ACTIVE_DLG.set(dlg),
                &mut |dlg, act| {
                    let mut status_msg = None;
                    match act {
                        dialogs::SettingsAction::Refresh => {}
                        dialogs::SettingsAction::SetTheme(id) => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        app.settings.theme = id;
                                        app.theme();
                                        app.save();
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::ToggleSidebar => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        app.toggle_sidebar();
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::ToggleAutostart => {
                            let currently_on = desktop::autostart();
                            let cur_dark = APP.with(|c| {
                                c.try_borrow()
                                    .ok()
                                    .and_then(|s| s.as_ref().map(|a| a.dark))
                                    .unwrap_or(dark)
                            });
                            let ok = if !currently_on {
                                dialogs::show_confirm(
                                    dlg,
                                    cur_dark,
                                    "启用开机自动启动？",
                                    "将在当前用户登录项添加 Focus-IM。\n不会自动登录微信、QQ、飞书系或钉钉账号。",
                                    "启用",
                                    false,
                                )
                            } else {
                                true
                            };
                            if ok {
                                if let Err(e) = desktop::toggle_startup() {
                                    status_msg = Some(format!("启动项未更改：{e}"));
                                }
                            }
                        }
                        dialogs::SettingsAction::ToggleAutoAttach => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        let next_val = !app.settings.auto_attach_enabled();
                                        app.settings.auto_attach_authorized = Some(next_val);
                                        app.save();
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::ToggleAutoCheckUpdate => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        app.settings.auto_check_update =
                                            !app.settings.auto_check_update;
                                        app.sync_update_timers(false);
                                        app.save();
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::CheckUpdate => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        app.start_update_check(true);
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::StartUpdate => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        app.start_update_download();
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::CancelUpdate => {
                            APP.with(|cell| {
                                if let Ok(mut s) = cell.try_borrow_mut() {
                                    if let Some(app) = s.as_mut() {
                                        app.cancel_update_download();
                                    }
                                }
                            });
                        }
                        dialogs::SettingsAction::OpenReleasePage => {
                            let url = APP.with(|cell| {
                                cell.try_borrow()
                                    .ok()
                                    .and_then(|s| s.as_ref().map(|a| a.current_release_url()))
                                    .unwrap_or_else(|| updater::DEFAULT_RELEASE_PAGE.to_owned())
                            });
                            updater::open_release_page(dlg, &url);
                        }
                        dialogs::SettingsAction::MoveProgram => {
                            let cur_dark = APP.with(|c| {
                                c.try_borrow()
                                    .ok()
                                    .and_then(|s| s.as_ref().map(|a| a.dark))
                                    .unwrap_or(dark)
                            });
                            if let Some(picked) =
                                desktop::pick_folder(dlg, "选择 Focus-IM 的新位置")
                            {
                                match desktop::validate_move_target(std::path::Path::new(&picked)) {
                                    Err(msg) => status_msg = Some(msg),
                                    Ok(dir) => {
                                        let shown = dir.display().to_string();
                                        let caution = if desktop::move_target_is_temp(&dir) {
                                            "\n注意：这是临时目录，可能被系统清理。"
                                        } else {
                                            ""
                                        };
                                        let rows = vec![
                                            ui::PopoverRow::Header("移动程序位置"),
                                            ui::PopoverRow::Note(format!(
                                                "程序和配置将移动到：{shown}{caution}"
                                            )),
                                            ui::PopoverRow::Action {
                                                id: 0,
                                                label: "保存并重启",
                                                icon: ui::PopoverIcon::None,
                                                checked: false,
                                                toggle: None,
                                                danger: false,
                                            },
                                            ui::PopoverRow::Action {
                                                id: 1,
                                                label: "下次重启生效",
                                                icon: ui::PopoverIcon::None,
                                                checked: false,
                                                toggle: None,
                                                danger: false,
                                            },
                                            ui::PopoverRow::Action {
                                                id: 2,
                                                label: "取消",
                                                icon: ui::PopoverIcon::None,
                                                checked: false,
                                                toggle: None,
                                                danger: false,
                                            },
                                        ];
                                        match ui::show_popover(dlg, cur_dark, "程序位置", rows, None) {
                                            Some(0) => {
                                                move_now = Some(shown);
                                                PostMessageW(dlg, WM_CLOSE, 0, 0);
                                            }
                                            Some(1) => APP.with(|cell| {
                                                if let Ok(mut s) = cell.try_borrow_mut() {
                                                    if let Some(app) = s.as_mut() {
                                                        app.set_pending_move(Some(shown));
                                                    }
                                                }
                                            }),
                                            Some(2) => APP.with(|cell| {
                                                if let Ok(mut s) = cell.try_borrow_mut() {
                                                    if let Some(app) = s.as_mut() {
                                                        if app.settings.pending_move.is_some() {
                                                            app.set_pending_move(None);
                                                        }
                                                    }
                                                }
                                            }),
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    APP.with(|cell| {
                        if let Ok(s) = cell.try_borrow() {
                            if let Some(app) = s.as_ref() {
                                return app.settings_snap(status_msg);
                            }
                        }
                        dialogs::SettingsSnap {
                            theme,
                            dark,
                            collapsed: false,
                            autostart: desktop::autostart(),
                            auto_attach: true,
                            auto_check_update: true,
                            current_version: updater::CURRENT_VERSION.to_owned(),
                            update: updater::UpdateView::Idle,
                            status: status_msg,
                            needs_elevation: false,
                            program_dir: String::new(),
                            pending_move: None,
                        }
                    })
                },
            );
            ACTIVE_DLG.set(null_mut());
            match next {
                Some(dialogs::SettingsAction::OpenManage) => {
                    followup = Some(PendingModal::ManageDialog);
                }
                Some(dialogs::SettingsAction::OpenShortcuts) => {
                    followup = Some(PendingModal::ShortcutsDialog);
                }
                Some(dialogs::SettingsAction::OpenScenarios) => {
                    followup = Some(PendingModal::ScenarioDialog);
                }
                Some(dialogs::SettingsAction::ElevateRestart) => {
                    do_restart_elevated = true;
                }
                Some(dialogs::SettingsAction::RequestExit) => {
                    let cur_dark = APP.with(|c| {
                        c.try_borrow()
                            .ok()
                            .and_then(|s| s.as_ref().map(|a| a.dark))
                            .unwrap_or(dark)
                    });
                    if dialogs::show_confirm(
                        host,
                        cur_dark,
                        "退出 Focus-IM？",
                        "已接入的窗口将恢复独立运行。\n微信、QQ、飞书系和钉钉会保持登录，不会被关闭。",
                        "退出",
                        true,
                    ) {
                        do_exit = true;
                    }
                }
                Some(dialogs::SettingsAction::RequestExitCloseClients) => {
                    let cur_dark = APP.with(|c| {
                        c.try_borrow()
                            .ok()
                            .and_then(|s| s.as_ref().map(|a| a.dark))
                            .unwrap_or(dark)
                    });
                    if dialogs::show_confirm(
                        host,
                        cur_dark,
                        "关闭所有客户端并退出？",
                        "将结束微信、QQ、飞书系（含润工作）和钉钉进程，\n并退出 Focus-IM。未发送的消息可能丢失。",
                        "全部关闭并退出",
                        true,
                    ) {
                        do_exit_close_clients = true;
                    }
                }
                _ => {}
            }
            if let Some(dir) = move_now.take() {
                APP.with(|cell| {
                    if let Ok(mut s) = cell.try_borrow_mut() {
                        if let Some(app) = s.as_mut() {
                            app.move_program_now(&dir);
                        }
                    }
                });
                return;
            }
        }
        PendingModal::ScenarioDialog => {
            dialogs::show_scenarios(
                host,
                scenario_snap,
                |dlg| ACTIVE_DLG.set(dlg),
                &mut |_dlg, act| {
                    APP.with(|cell| {
                        let Ok(mut state) = cell.try_borrow_mut() else {
                            return dialogs::ScenarioSnap {
                                dark,
                                scenarios: vec![],
                                status: Some(("场景暂不可用，请稍后重试".to_owned(), false)),
                            };
                        };
                        let Some(app) = state.as_mut() else {
                            return dialogs::ScenarioSnap {
                                dark,
                                scenarios: vec![],
                                status: Some(("场景暂不可用，请稍后重试".to_owned(), false)),
                            };
                        };
                        let status = match act {
                            dialogs::ScenarioAction::Refresh => None,
                            dialogs::ScenarioAction::Launch(idx) => {
                                let sc = app.settings.scenarios().get(idx).cloned();
                                match sc {
                                    Some(sc) => {
                                        let res = desktop::launch_scenario(host, &sc);
                                        Some((res.summary, res.ok))
                                    }
                                    None => Some(("场景不存在，可能已被删除".to_owned(), false)),
                                }
                            }
                            dialogs::ScenarioAction::Save(idx, draft) => {
                                let mut sc = draft.normalized();
                                let list = app.settings.scenarios_mut();
                                if idx == usize::MAX {
                                    if list.len() >= desktop::SCENARIO_MAX_SCENARIOS {
                                        Some(("最多保存 6 个场景".to_owned(), false))
                                    } else {
                                        if sc.name.is_empty() {
                                            let mut n = 1usize;
                                            loop {
                                                let candidate = format!("自定义场景 {n}");
                                                if !list.iter().any(|s| s.name == candidate) {
                                                    sc.name = candidate;
                                                    break;
                                                }
                                                n += 1;
                                            }
                                        }
                                        list.push(sc);
                                        app.save();
                                        Some(("场景已保存".to_owned(), true))
                                    }
                                } else if let Some(slot) = list.get_mut(idx) {
                                    if sc.name.is_empty() {
                                        sc.name = slot.name.clone();
                                    }
                                    *slot = sc;
                                    app.save();
                                    Some(("场景已保存".to_owned(), true))
                                } else {
                                    Some(("场景不存在，可能已被删除".to_owned(), false))
                                }
                            }
                            dialogs::ScenarioAction::Delete(idx) => {
                                let list = app.settings.scenarios_mut();
                                if idx < list.len() {
                                    if list.len() <= 1 {
                                        Some(("至少保留一个场景".to_owned(), false))
                                    } else {
                                        list.remove(idx);
                                        app.save();
                                        Some(("场景已删除".to_owned(), true))
                                    }
                                } else {
                                    Some(("场景不存在，可能已被删除".to_owned(), false))
                                }
                            }
                        };
                        app.scenario_snap(status)
                    })
                },
            );
            ACTIVE_DLG.set(null_mut());
        }
        PendingModal::ConfirmCloseClients => {
            let cur_dark = APP.with(|c| {
                c.try_borrow()
                    .ok()
                    .and_then(|s| s.as_ref().map(|a| a.dark))
                    .unwrap_or(dark)
            });
            if dialogs::show_confirm(
                host,
                cur_dark,
                "关闭所有客户端并退出？",
                "将结束微信、QQ、飞书系（含润工作）和钉钉进程，\n并退出 Focus-IM。未发送的消息可能丢失。",
                "全部关闭并退出",
                true,
            ) {
                do_exit_close_clients = true;
            }
        }
        PendingModal::ManageDialog => {
            let next = dialogs::show_manage(
                host,
                dark,
                manage_init.0,
                manage_init.1,
                manage_init.2,
                |dlg| ACTIVE_DLG.set(dlg),
                &mut |act| {
                    APP.with(|cell| {
                        let Ok(mut state) = cell.try_borrow_mut() else {
                            return (vec![], String::new(), 0);
                        };
                        let Some(app) = state.as_mut() else {
                            return (vec![], String::new(), 0);
                        };
                        let status = match act {
                            dialogs::ManageAction::Refresh => {
                                app.scan();
                                dialogs::manage_refresh_status(
                                    app.clients.len(),
                                    app.qq_classic_count,
                                )
                            }
                            dialogs::ManageAction::Attach(cid) => {
                                if app.index_of(cid).is_none() {
                                    "该窗口已关闭".to_owned()
                                } else if app.dock_by_id(cid) {
                                    app.manage_summary()
                                } else {
                                    app.index_of(cid)
                                        .and_then(|i| app.clients.get(i))
                                        .and_then(|c| c.failed.as_deref())
                                        .unwrap_or("接入失败，请确认窗口响应后重试")
                                        .to_owned()
                                }
                            }
                            dialogs::ManageAction::Detach(cid) => {
                                if app.index_of(cid).is_none() {
                                    "该窗口已关闭".to_owned()
                                } else if app.pop_by_id(cid) {
                                    app.manage_summary()
                                } else {
                                    "窗口未能弹出，请稍后重试".to_owned()
                                }
                            }
                            dialogs::ManageAction::Locate(cid) => {
                                if app.index_of(cid).is_none() {
                                    "该窗口已关闭".to_owned()
                                } else {
                                    app.locate_by_id(cid);
                                    "已将独立窗口置于前台".to_owned()
                                }
                            }
                            dialogs::ManageAction::AttachAll(ids) => {
                                let (ok, fail) = app.dock_ids(&ids);
                                if fail > 0 {
                                    format!("已接入 {ok} 个，{fail} 个需要重试")
                                } else {
                                    format!("已接入 {ok} 个窗口")
                                }
                            }
                            dialogs::ManageAction::RetryAccount(ids) => {
                                let count = app.retry_accounts(&ids);
                                if count > 0 {
                                    format!("正在重新识别 {count} 个账号…")
                                } else {
                                    "没有需要重新识别的账号".to_owned()
                                }
                            }
                            _ => app.manage_summary(),
                        };
                        (app.manage_rows(), status, app.qq_classic_count)
                    })
                },
            );
            ACTIVE_DLG.set(null_mut());
            match next {
                Some(dialogs::ManageAction::OpenAdd) => followup = Some(PendingModal::AddDialog),
                Some(dialogs::ManageAction::BackSettings) => {
                    followup = Some(PendingModal::SettingsDialog);
                }
                _ => {}
            }
        }
        PendingModal::AddDialog => {
            let candidates: Vec<dialogs::ManageRow> = manage_init
                .0
                .into_iter()
                .filter(|r| !r.embedded)
                .collect();
            dialogs::show_add(
                host,
                dark,
                candidates,
                manage_init.2,
                |dlg| ACTIVE_DLG.set(dlg),
                &mut |act| match act {
                    dialogs::AddAction::Launch(kind) => {
                        let launch = match desktop::launch(host, kind) {
                            Ok(Some(launch)) => launch,
                            Ok(None) => {
                                let (list, classic) = APP.with(|cell| {
                                    if let Ok(mut s) = cell.try_borrow_mut() {
                                        if let Some(app) = s.as_mut() {
                                            let list = app
                                                .manage_rows()
                                                .into_iter()
                                                .filter(|r| !r.embedded)
                                                .collect();
                                            return (list, app.qq_classic_count);
                                        }
                                    }
                                    (vec![], 0)
                                });
                                return (list, classic, false);
                            }
                            Err(e) => {
                                let (list, classic) = APP.with(|cell| {
                                    if let Ok(mut s) = cell.try_borrow_mut() {
                                        if let Some(app) = s.as_mut() {
                                            app.show_toast(format!(
                                                "无法启动{}：{e}",
                                                kind.add_label()
                                            ));
                                            let list = app
                                                .manage_rows()
                                                .into_iter()
                                                .filter(|r| !r.embedded)
                                                .collect();
                                            return (list, app.qq_classic_count);
                                        }
                                    }
                                    (vec![], 0)
                                });
                                return (list, classic, false);
                            }
                        };
                        APP.with(|cell| {
                            if let Ok(mut s) = cell.try_borrow_mut() {
                                if let Some(app) = s.as_mut() {
                                    let label = launch.label;
                                    if launch.start_time.is_some() {
                                        app.pending_launches.push(launch);
                                        app.show_toast(format!("正在启动{label}，登录后尝试接入新窗口"));
                                    } else {
                                        app.show_toast(format!("正在启动{label}，登录后可手动接入"));
                                    }
                                }
                            }
                        });
                        (vec![], 0, true)
                    }
                    dialogs::AddAction::Refresh => APP.with(|cell| {
                        let Ok(mut s) = cell.try_borrow_mut() else {
                            return (vec![], 0, false);
                        };
                        let Some(app) = s.as_mut() else {
                            return (vec![], 0, false);
                        };
                        app.scan();
                        let list = app.manage_rows().into_iter().filter(|r| !r.embedded).collect();
                        (list, app.qq_classic_count, false)
                    }),
                    dialogs::AddAction::Locate(cid) => APP.with(|cell| {
                        let Ok(mut s) = cell.try_borrow_mut() else {
                            return (vec![], 0, false);
                        };
                        let Some(app) = s.as_mut() else {
                            return (vec![], 0, false);
                        };
                        app.locate_by_id(cid);
                        let list = app.manage_rows().into_iter().filter(|r| !r.embedded).collect();
                        (list, app.qq_classic_count, false)
                    }),
                    dialogs::AddAction::Attach(cid) => APP.with(|cell| {
                        let Ok(mut s) = cell.try_borrow_mut() else {
                            return (vec![], 0, false);
                        };
                        let Some(app) = s.as_mut() else {
                            return (vec![], 0, false);
                        };
                        let ok = app.dock_by_id(cid);
                        let list = app.manage_rows().into_iter().filter(|r| !r.embedded).collect();
                        (list, app.qq_classic_count, ok)
                    }),
                },
            );
            ACTIVE_DLG.set(null_mut());
        }
        PendingModal::ShortcutsDialog => {
            if dialogs::show_shortcuts(host, dark) {
                followup = Some(PendingModal::SettingsDialog);
            }
        }
        PendingModal::RenameAccount(cid) => {
            if let Some((current_note, display_name, tone, mode, has_account_avatar, avatar_path)) =
                rename_init
            {
                if let Some(res) = desktop::rename(
                    host,
                    &current_note,
                    &display_name,
                    tone,
                    mode,
                    has_account_avatar,
                    avatar_path.as_deref(),
                    dark,
                ) {
                    APP.with(|cell| {
                        if let Ok(mut state) = cell.try_borrow_mut() {
                            if let Some(app) = state.as_mut() {
                                if let Some(idx) = app.index_of(cid) {
                                    app.clients[idx].note = res.note.clone();
                                    app.clients[idx].tone = Some(res.tone);
                                    app.clients[idx].badge_mode = res.mode;
                                    app.clients[idx].avatar_path = res.avatar_path.clone();
                                    let prof = desktop::AccountProfile {
                                        tone: Some(res.tone),
                                        show_name: res.mode == desktop::BadgeMode::Initial,
                                        mode: Some(res.mode),
                                        avatar_path: res.avatar_path,
                                    };
                                    let c = &app.clients[idx];
                                    app.settings.set_note(c, &res.note);
                                    app.settings.set_profile(c, prof);
                                    app.settings.remember(&app.clients);
                                    app.save();
                                    if res.mode == desktop::BadgeMode::Account {
                                        schedule_manual_avatar_refresh(
                                            &mut app.clients[idx],
                                            Instant::now(),
                                        );
                                        app.probe_accounts();
                                    }
                                    app.refresh_list();
                                    app.layout();
                                    app.show_toast("账号备注与标识已保存");
                                }
                            }
                        }
                    });
                }
            }
        }
        PendingModal::AccountMenu(cid, anchor) => {
            if let Some(packed) = extra {
                let mut lines = packed.lines();
                let title = lines.next().unwrap_or("").to_owned();
                let subtitle = lines.next().unwrap_or("").to_owned();
                let attached = lines.next() == Some("1");
                let account_failure = lines.next().unwrap_or("");
                let mut rows = vec![
                    ui::PopoverRow::Identity { title, subtitle },
                ];
                if !account_failure.is_empty() {
                    // 菜单宽度固定 188 DIP，说明行只放诊断原因本身，避免长前缀被截断。
                    rows.push(ui::PopoverRow::Note(account_failure.to_owned()));
                    rows.push(ui::PopoverRow::Action {
                        id: 7,
                        label: "重新识别账号",
                        icon: ui::PopoverIcon::Restore,
                        checked: false,
                        toggle: None,
                        danger: false,
                    });
                }
                rows.extend([
                    ui::PopoverRow::Action {
                        id: 1,
                        label: "切换到此账号",
                        icon: ui::PopoverIcon::Switch,
                        checked: false,
                        toggle: None,
                        danger: false,
                    },
                    ui::PopoverRow::Action {
                        id: 2,
                        label: "修改备注与标识",
                        icon: ui::PopoverIcon::Edit,
                        checked: false,
                        toggle: None,
                        danger: false,
                    },
                ]);
                if !only_unread {
                    rows.push(ui::PopoverRow::Action {
                        id: 3,
                        label: "移到首位",
                        icon: ui::PopoverIcon::Pin,
                        checked: false,
                        toggle: None,
                        danger: false,
                    });
                }
                if !attached {
                    rows.push(ui::PopoverRow::Action {
                        id: 4,
                        label: "定位窗口",
                        icon: ui::PopoverIcon::Locate,
                        checked: false,
                        toggle: None,
                        danger: false,
                    });
                }
                rows.push(ui::PopoverRow::Divider);
                rows.push(ui::PopoverRow::Action {
                    id: if attached { 5 } else { 6 },
                    label: if attached { "弹出窗口" } else { "接入窗口" },
                    icon: if attached {
                        ui::PopoverIcon::Detach
                    } else {
                        ui::PopoverIcon::Dock
                    },
                    checked: false,
                    toggle: None,
                    danger: false,
                });
                let choice = ui::show_popover_sized(host, dark, "账号菜单", rows, anchor, 188, true);
                if let Some(act) = choice {
                    APP.with(|cell| {
                        if let Ok(mut state) = cell.try_borrow_mut() {
                            if let Some(app) = state.as_mut() {
                                app.modal_open = false;
                                client::set_pane_modal_open(false);
                                match act {
                                    1 => {
                                        if let Some(idx) = app.index_of(cid) {
                                            app.select_account(idx);
                                        }
                                    }
                                    2 => app.queue_modal(PendingModal::RenameAccount(cid)),
                                    3 => {
                                        app.pin_first_by_id(cid);
                                        app.focus_current_client(false);
                                    }
                                    4 => app.locate_by_id(cid),
                                    5 => {
                                        app.pop_by_id(cid);
                                    }
                                    6 => {
                                        app.dock_by_id(cid);
                                    }
                                    7 => {
                                        if app.retry_accounts(&[cid]) > 0 {
                                            app.show_toast("正在重新识别账号…");
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    });
                    return;
                }
            }
        }
    }
    let mut close_clients_report: Option<String> = None;
    APP.with(|cell| {
        if let Ok(mut state) = cell.try_borrow_mut() {
            if let Some(app) = state.as_mut() {
                app.modal_open = false;
                client::set_pane_modal_open(false);
                if do_exit_close_clients {
                    close_clients_report = app.exit_close_clients();
                } else if do_restart_elevated {
                    app.restart_elevated();
                } else if app.pending_apply.is_some() {
                    app.apply_staged_update();
                } else if do_exit {
                    app.command(desktop::EXIT, 0);
                } else if let Some(next_modal) = followup {
                    app.queue_modal(next_modal);
                } else if GetActiveWindow() == host || GetFocus() == host {
                    app.focus_current_client(true);
                }
            }
        }
    });
    if do_exit_close_clients {
        if let Some(body) = close_clients_report {
            alert(host, &body);
        }
        if IsWindow(host) != 0 {
            DestroyWindow(host);
        }
    }
}

unsafe fn handle_nchittest(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    let default_hit = DefWindowProcW(w, m, wp, lp);
    let zoomed = IsZoomed(w) != 0;
    let mut pt = POINT {
        x: (lp & 0xffff) as i16 as i32,
        y: ((lp >> 16) & 0xffff) as i16 as i32,
    };
    ScreenToClient(w, &mut pt);
    let cr = ui::rect(w);
    let dpi = GetDpiForWindow(w).max(96) as i32;
    let border = ui::scale(6, dpi).max(6);
    let corner = ui::scale(12, dpi).max(12);

    if !zoomed {
        // 顶部、左右、底部 6 DIP 及 12 DIP 四角八向缩放命中
        let left = pt.x >= 0 && pt.x < border;
        let right = pt.x >= cr.right - border && pt.x < cr.right;
        let top = pt.y >= 0 && pt.y < border;
        let bottom = pt.y >= cr.bottom - border && pt.y < cr.bottom;
        if top && pt.x < corner {
            return HTTOPLEFT as isize;
        }
        if top && pt.x >= cr.right - corner {
            return HTTOPRIGHT as isize;
        }
        if bottom && pt.x < corner {
            return HTBOTTOMLEFT as isize;
        }
        if bottom && pt.x >= cr.right - corner {
            return HTBOTTOMRIGHT as isize;
        }
        if top {
            return HTTOP as isize;
        }
        if bottom {
            return HTBOTTOM as isize;
        }
        if left {
            return if pt.y < corner {
                HTTOPLEFT
            } else if pt.y >= cr.bottom - corner {
                HTBOTTOMLEFT
            } else {
                HTLEFT
            } as isize;
        }
        if right {
            return if pt.y < corner {
                HTTOPRIGHT
            } else if pt.y >= cr.bottom - corner {
                HTBOTTOMRIGHT
            } else {
                HTRIGHT
            } as isize;
        }
    }
    let _ = default_hit;

    let hit = RENDER.with(|cell| {
        if let Ok(state) = cell.try_borrow() {
            if let Some(r) = state.as_ref() {
                let x = pt.x as f32 * 96.0 / r.layout.dpi.max(96) as f32;
                let y = pt.y as f32 * 96.0 / r.layout.dpi.max(96) as f32;
                return r.layout.hit_test_dip(x, y);
            }
        }
        ui::Hit::None
    });

    match hit {
        ui::Hit::WinMax => HTMAXBUTTON as isize,
        ui::Hit::Caption => HTCAPTION as isize,
        _ => HTCLIENT as isize,
    }
}

unsafe extern "system" fn winproc(w: HWND, m: u32, wp: usize, lp: isize) -> isize {
    // 从托盘恢复常在借用 App 期间同步重入。按钮就绪事件若未送达，显示后再补交一次。
    if m == WM_SHOWWINDOW {
        KillTimer(w, TASKBAR_REFRESH_TIMER);
        if wp != 0 {
            SetTimer(w, TASKBAR_REFRESH_TIMER, 350, None);
        }
    }
    // ShowWindow 同步重入时 APP 可能正被借用，先取消仍在等待的会话操作。
    if (m == WM_ACTIVATE && wp as u16 == WA_INACTIVE as u16)
        || (m == WM_SIZE && wp as u32 == SIZE_MINIMIZED)
        || (m == WM_SHOWWINDOW && wp == 0)
    {
        client::cancel_focus_unread();
    }
    match m {
        WM_DPICHANGED if lp != 0 => {
            // 拖动嵌入窗口时 SetWindowPos 可同步重入，此时 App 仍被借用。
            // 建议矩形只在消息处理期间有效，先应用矩形，再异步重排并刷新任务栏。
            let r = *(lp as *const RECT);
            if r.right > r.left && r.bottom > r.top {
                SetWindowPos(
                    w, null_mut(), r.left, r.top,
                    r.right.saturating_sub(r.left), r.bottom.saturating_sub(r.top),
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            PostMessageW(w, RESIZE, WM_DPICHANGED as usize, 0);
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        WM_ERASEBKGND | WM_QUERYENDSESSION => return 1,
        WM_NCCALCSIZE if wp != 0 => {
            let params = &mut *(lp as *mut NCCALCSIZE_PARAMS);
            let dpi = GetDpiForWindow(w).max(96);
            if IsZoomed(w) != 0 {
                let fx = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
                    + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let fy = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi)
                    + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                params.rgrc[0].left += fx;
                params.rgrc[0].right -= fx;
                params.rgrc[0].top += fy;
                params.rgrc[0].bottom -= fy;
            }
            return 0;
        }
        WM_NCPAINT => {
            // 系统在窗口区域更新后才发 WM_NCPAINT；此时同步补画，避免缩放新暴露的侧栏
            // 在异步 WM_PAINT 排队期间显示纯黑空帧。
            UpdateWindow(w);
            return 0;
        }
        WM_NCACTIVATE if IsIconic(w) == 0 => return 1,
        WM_SETTEXT | WM_SETICON => {
            // DefWindowProc 更新标题或大小图标时会直接把系统标题栏画到无边框客户区，
            // 绕过 WM_NCPAINT。仅在默认处理期间去掉标题栏，保留宿主和子窗的可见性。
            let style = GetWindowLongW(w, GWL_STYLE) as u32;
            if style & WS_VISIBLE != 0 && style & WS_CAPTION == WS_CAPTION {
                SetWindowLongW(w, GWL_STYLE, (style & !WS_CAPTION) as i32);
                let res = DefWindowProcW(w, m, wp, lp);
                let current = GetWindowLongW(w, GWL_STYLE) as u32;
                SetWindowLongW(w, GWL_STYLE, (current | WS_CAPTION) as i32);
                return res;
            }
            return DefWindowProcW(w, m, wp, lp);
        }
        WM_NCHITTEST => return handle_nchittest(w, m, wp, lp),
        WM_GETMINMAXINFO => {
            let collapsed = RENDER.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|s| s.as_ref().map(|r| r.view.collapsed))
                    .unwrap_or(false)
            });
            let dpi = GetDpiForWindow(w).max(96) as i32;
            let fx = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi as u32)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi as u32);
            let fy = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi as u32)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi as u32);
            let info = &mut *(lp as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT {
                x: ui::scale(ui::min_host_width(collapsed), dpi),
                y: ui::scale(ui::MIN_HOST_H, dpi),
            };
            let mon = MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &mut mi) != 0 {
                let work = mi.rcWork;
                let full = mi.rcMonitor;
                info.ptMaxPosition = POINT {
                    x: (work.left - full.left) - fx,
                    y: (work.top - full.top) - fy,
                };
                info.ptMaxSize = POINT {
                    x: (work.right - work.left) + fx * 2,
                    y: (work.bottom - work.top) + fy * 2,
                };
            }
            return 0;
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(w, &mut ps);
            RENDER.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    if let Some(r) = state.as_mut() {
                        let view = r.view.clone();
                        let layout = r.layout.clone();
                        // 仅左侧栏被无效化时把 D2D 绑定限制在侧栏宽度内，避免整窗离屏缓冲拖慢拖拽帧。
                        let side_only = ps.rcPaint.right <= layout.side_px;
                        r.canvas.paint_host(w, dc, &view, &layout, side_only);
                    }
                }
            });
            EndPaint(w, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            RENDER.with(|cell| {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    if let Some(r) = state.as_mut() {
                        let view = r.view.clone();
                        let layout = r.layout.clone();
                        r.canvas.paint_host_dc(w, wp as _, &view, &layout, false);
                    }
                }
            });
            return 0;
        }
        WM_CTLCOLORSTATIC => {
            let brush = RENDER.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|s| {
                        s.as_ref().map(|r| {
                            if r.view.dark {
                                r.pane_brush_dark
                            } else {
                                r.pane_brush_light
                            }
                        })
                    })
                    .unwrap_or(null_mut())
            });
            if !brush.is_null() {
                return brush as isize;
            }
        }
        MODAL_TRIGGER => {
            run_pending_modal(w);
            return 0;
        }
        _ => (),
    }
    let result = APP.with(|cell| {
        if let Ok(mut state) = cell.try_borrow_mut() {
            state.as_mut()?.event(m, wp, lp)
        } else {
            match m {
            WM_SIZE => {
                PostMessageW(w, RESIZE, 0, 0);
                Some(0)
            }
            ui::QUERY_STATE => RENDER.with(|c| {
                let s = c.try_borrow().ok()?;
                let r = s.as_ref()?;
                let v = match wp {
                    0 => r.vis_hwnds.len() as isize,
                    1 => r.active_idx,
                    2 => r.focused_vis,
                    3 => r.total_clients as isize,
                    4 => {
                        (r.view.collapsed as isize)
                            | ((r.view.only_unread as isize) << 1)
                            | ((r.view.dark as isize) << 2)
                            | ((r.toast_active as isize) << 3)
                    }
                    5 => r.layout.side_px as isize,
                    6 => r.layout.embed.top as isize,
                    7 => r.vis_hwnds.get(lp as usize).copied().unwrap_or(0) as isize,
                    8 => r.canvas.is_dcomp_active() as isize,
                    9 => r.view.qq_classic_count as isize,
                    10 => r.canvas.is_glass_host() as isize,
                    _ => 0,
                };
                Some(v)
            }),
            ui::QUERY_ITEM_CHAR => RENDER.with(|c| {
                let s = c.try_borrow().ok()?;
                let r = s.as_ref()?;
                let item = r.view.visible_items.get(wp)?;
                Some(item.name.encode_utf16().nth(lp as usize).unwrap_or(0) as isize)
            }),
            notify::PULSE_STATE => RENDER.with(|c| {
                let s = c.try_borrow().ok()?;
                Some(s.as_ref()?.pulse_bits)
            }),
            desktop::TRAY
            | desktop::OPEN_ACCOUNT
            | ui::SELECT
            | ui::MOVE
            | CLIENT_EVENT
            | badge::RESULT_READY
            | notify::TRAY_FLASH_READY
            | client::ACCOUNT_READY
            | client::NEXT_UNREAD_MISS
            | client::PANE_CLICK
            | client::PANE_INPUT
            | updater::UPDATE_EVENT => {
                PostMessageW(w, m, wp, lp);
                Some(0)
            }
            WM_COMMAND if lp == 0 => {
                PostMessageW(w, m, wp, lp);
                Some(0)
            }
            _ if m != 0 && m == SHELL_MSG.load(Ordering::Relaxed) => {
                PostMessageW(w, m, wp, lp);
                Some(0)
            }
            WM_CLOSE | CLIENT_SELF_HIDE => {
                // 重入期间收到的关闭请求不丢弃，待当前事件返回后再处理。
                PostMessageW(w, m, wp, lp);
                Some(0)
            }
            WM_COMMAND | WM_ENDSESSION => Some(0),
                _ => None,
            }
        }
    });
    result.unwrap_or_else(|| DefWindowProcW(w, m, wp, lp))
}

unsafe extern "system" fn client_win_event(
    _: HWINEVENTHOOK,
    event: u32,
    w: HWND,
    object: i32,
    child: i32,
    _: u32,
    event_time: u32,
) {
    if w.is_null() {
        return;
    }
    if matches!(
        event,
        EVENT_OBJECT_NAMECHANGE
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_SHOW
            | EVENT_SYSTEM_MINIMIZESTART
            | EVENT_SYSTEM_MOVESIZESTART
            | EVENT_OBJECT_LOCATIONCHANGE
    ) && (object != OBJID_WINDOW || child != 0)
    {
        return;
    }
    if event == EVENT_OBJECT_LOCATIONCHANGE
        && !primary_mouse_down()
        && IsIconic(w) == 0
        && IsZoomed(w) == 0
    {
        return;
    }
    let root = GetAncestor(w, GA_ROOT);
    if matches!(
        event,
        EVENT_OBJECT_HIDE
            | EVENT_OBJECT_SHOW
            | EVENT_SYSTEM_MINIMIZESTART
            | EVENT_SYSTEM_MOVESIZESTART
            | EVENT_OBJECT_LOCATIONCHANGE
    ) {
        let pane = GetParent(w);
        if pane.is_null() || GetParent(pane) != root {
            return;
        }
    }
    APP.with(|cell| {
        if let Ok(state) = cell.try_borrow() {
            if let Some(app) = state.as_ref().filter(|a| {
                a.host == root
                    || a.clients.iter().any(|c| {
                        c.embedded
                            .as_ref()
                            .is_some_and(|e| e.parked && !e.surface.is_null() && e.surface == root)
                    })
            }) {
                if matches!(
                    event,
                    EVENT_SYSTEM_MINIMIZEEND | EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_SHOW
                ) {
                    if let Some(e) = app
                        .clients
                        .iter()
                        .find(|c| c.hwnd == w)
                        .and_then(|c| c.embedded.as_ref())
                    {
                        let now = GetTickCount64();
                        if (now as u32).wrapping_sub(event_time) as u64 >= now - e.attached_at {
                            return;
                        }
                    }
                }
                PostMessageW(app.host, CLIENT_EVENT, event as _, w as _);
            }
        }
    });
}

fn saved_bounds_on_monitor(saved: RECT, info: &MONITORINFO, min_w: i32, min_h: i32) -> (i32, i32, i32, i32) {
    // WINDOWPLACEMENT 使用工作区坐标，CreateWindowExW / SetWindowPos 使用屏幕坐标。
    let work = info.rcWork;
    let width = saved.right.saturating_sub(saved.left).max(min_w).min((work.right - work.left).max(1));
    let height = saved.bottom.saturating_sub(saved.top).max(min_h).min((work.bottom - work.top).max(1));
    let x = saved.left.saturating_add(work.left - info.rcMonitor.left);
    let y = saved.top.saturating_add(work.top - info.rcMonitor.top);
    (x.clamp(work.left, work.right - width), y.clamp(work.top, work.bottom - height), width, height)
}

#[test]
fn saved_bounds_respect_secondary_work_area() {
    let info = MONITORINFO {
        rcMonitor: RECT { left: -1600, top: -200, right: 0, bottom: 700 },
        rcWork: RECT { left: -1600, top: -160, right: 0, bottom: 700 },
        ..Default::default()
    };
    let saved = RECT { left: -1500, top: -100, right: -500, bottom: 550 };
    assert_eq!(saved_bounds_on_monitor(saved, &info, 800, 500), (-1500, -60, 1000, 650));
    assert_eq!(saved_bounds_on_monitor(saved, &info, 1800, 1200), (-1600, -160, 1600, 860));
}

unsafe fn initial_bounds(settings: &Settings, dpi: i32) -> (i32, i32, i32, i32) {
    let min_w = ui::scale(ui::min_host_width(settings.collapsed), dpi);
    let min_h = ui::scale(ui::MIN_HOST_H, dpi);
    if let Some([l, t, r, b]) = settings.window {
        let saved = RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        let mon = MonitorFromRect(&saved, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut info) != 0 {
            return saved_bounds_on_monitor(saved, &info, min_w, min_h);
        }
    }
    let mut area = RECT::default();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0);
    let width = ui::scale(1160, dpi).min(area.right - area.left);
    let height = ui::scale(770, dpi).min(area.bottom - area.top);
    (
        (area.left + area.right - width) / 2,
        (area.top + area.bottom - height) / 2,
        width,
        height,
    )
}

unsafe fn run() {
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let startup_args = updater::parse_startup_args(std::env::args());
    if let Some(moved) = startup_args.moved_from.clone() {
        // 仅等待旧进程退出。创建新宿主成功后再接管开机自启和清理文件。
        if let Ok(exe) = std::env::current_exe() {
            updater::wait_old_process_and_cleanup(moved.pid, &exe);
        }
    } else if let Some(old_pid) = startup_args.updated_from {
        if let Ok(exe) = std::env::current_exe() {
            updater::wait_old_process_and_cleanup(old_pid, &exe);
        }
    } else if let Some(old_pid) = startup_args.elevated_from {
        if let Ok(exe) = std::env::current_exe() {
            updater::wait_old_process_and_cleanup(old_pid, &exe);
        }
    } else if let Ok(exe) = std::env::current_exe() {
        updater::cleanup_old_exe_with_retry(&exe, 1, Duration::ZERO);
    }
    // 由旧文件名（focus.exe / FocusWindow.exe）启动新版时：自动改名为 Focus-IM.exe，并迁移配置与
    // 开机自启项，由新文件带上相同的启动参数重新启动；改名失败则按原文件名继续运行。
    if let Ok(cur_exe) = std::env::current_exe() {
        if desktop::legacy_exe_rename_needed(&cur_exe) {
            let dir = cur_exe
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            if let Ok(new_exe) = desktop::stage_move_as(
                &dir,
                &cur_exe,
                Some(std::ffi::OsStr::new(desktop::APP_EXE_NAME)),
            ) {
                if updater::launch_moved_exe(
                    &new_exe,
                    windows_sys::Win32::System::Threading::GetCurrentProcessId(),
                    &cur_exe,
                    startup_args.startup,
                    &startup_args.reattach,
                )
                .is_ok()
                {
                    return;
                }
                desktop::cancel_staged_move(&new_exe, &cur_exe);
            }
        } else if startup_args.moved_from.is_none() {
            desktop::migrate_legacy_autostart();
        }
    }
    let existing = FindWindowW(CLASS, null());
    if !existing.is_null() {
        PostMessageW(existing, WM_COMMAND, desktop::OPEN, 0);
        return;
    }
    let Ok(mut canvas) = ui::Canvas::new() else {
        alert(null_mut(), "Direct2D 初始化失败。");
        return;
    };
    let backup = desktop::StartupBackup::pending();
    let (mut settings, backup) = match Settings::load() {
        desktop::LoadOutcome::Loaded(settings) => (settings, backup),
        desktop::LoadOutcome::Notice(settings, notice) => {
            alert(null_mut(), &notice);
            (settings, None)
        }
    };
    // 设置里指定了“下次重启生效”的新位置：在接入任何窗口之前完成移动，由新位置的程序接管。
    match desktop::apply_pending_move(&mut settings, startup_args.startup) {
        desktop::DeferredMove::Moved => return,
        desktop::DeferredMove::Failed(msg) => alert(null_mut(), &msg),
        desktop::DeferredMove::NotNeeded => {}
    }
    let module = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        style: CS_DBLCLKS,
        hInstance: module,
        lpfnWndProc: Some(winproc),
        lpszClassName: CLASS,
        hIcon: LoadIconW(module, 101 as _),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let dpi = if settings.window.is_some() { 96 } else { GetDpiForSystem() as i32 };
    let (x, y, width, height) = initial_bounds(&settings, dpi);
    let previous = SetThreadDpiHostingBehavior(DPI_HOSTING_BEHAVIOR_MIXED);
    let host = CreateWindowExW(
        0,
        CLASS,
        w!("Focus-IM"),
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        module,
        null(),
    );
    if previous != DPI_HOSTING_BEHAVIOR_INVALID {
        SetThreadDpiHostingBehavior(previous);
    }
    if host.is_null() {
        alert(null_mut(), "窗口创建失败。");
        return;
    }
    // 仅禁用无文本输入的宿主自身的 IME，保留弹窗、输入框和外部客户端各自的输入上下文。
    ImmAssociateContextEx(host, null_mut(), 0);
    // 任务栏按分组标识决定按钮图标，必须在窗口显示之前设置：否则按钮会按程序路径与开始
    // 菜单里的快捷方式并成一组，显示成快捷方式的静态图标，而不是程序合成的动态图标。
    let _ = notify::set_taskbar_identity(host, std::env::current_exe().ok().as_deref());
    // 窗口创建后才有目标屏幕的实际缩放，重新校验保存的尺寸并触发无标题栏框架重算。
    let (x, y, width, height) = initial_bounds(&settings, GetDpiForWindow(host).max(96) as i32);
    SetWindowPos(
        host,
        null_mut(),
        x, y, width, height,
        SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE,
    );
    canvas.enable_dcomp_for_host(host);
    if let (Some(moved), Ok(exe)) = (&startup_args.moved_from, std::env::current_exe()) {
        desktop::finish_move(&moved.exe, &exe);
    }
    let maximized = settings.maximized;
    let is_updated = startup_args.updated_from.is_some();
    let restore_only = is_updated || !startup_args.reattach.is_empty();
    let mut app = App::new(host, canvas, settings, startup_args);
    let hidden = app.startup && app.tray && !is_updated;
    app.scan();
    app.layout();
    app.sync_update_timers(true);
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    let hooks = [
        EVENT_OBJECT_FOCUS,
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MINIMIZEEND,
        EVENT_SYSTEM_MINIMIZESTART,
        EVENT_SYSTEM_MOVESIZESTART,
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_HIDE,
        EVENT_OBJECT_SHOW,
    ]
    .map(|event| {
        SetWinEventHook(
            event,
            event,
            null_mut(),
            Some(client_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    });
    SetTimer(host, SCAN_TIMER, 1800, None);
    SetTimer(host, BADGE_TIMER, 450, None);
    if !hidden {
        ShowWindow(host, if maximized { SW_SHOWMAXIMIZED } else { SW_SHOW });
        // 扫描时宿主还没有显示，普通微信子窗可能沿用了发现顺序。
        // 显示后按恢复的活动账号重排一次，避免侧栏已选中但前台仍是另一个账号。
        if restore_only {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.layout();
                }
            });
        }
        SetFocus(host);
        if !restore_only {
            APP.with(|cell| {
                if let Ok(mut s) = cell.try_borrow_mut() {
                    if let Some(app) = s.as_mut() {
                        if app.settings.auto_attach_enabled() {
                            let ids: Vec<u64> = app
                                .clients
                                .iter()
                                .filter(|c| c.embedded.is_none())
                                .map(|c| c.id)
                                .collect();
                            if !ids.is_empty() {
                                app.dock_ids(&ids);
                            }
                        }
                    }
                }
            });
        }
    }
    // 正常显示或成功驻留托盘后再清理。早退、配置恢复和初始化失败都保留备份。
    if let Some(backup) = backup.filter(|_| IsWindow(host) != 0 && (hidden || IsWindowVisible(host) != 0)) {
        backup.finish();
    }
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    for hook in hooks {
        if !hook.is_null() {
            UnhookWinEvent(hook);
        }
    }
    APP.with(|cell| cell.take());
    RENDER.with(|cell| cell.take());
}

fn pick_unread_target(candidates: &[(usize, u32)]) -> Option<usize> {
    // 有效未读数降序，同数按侧栏顺序（索引升序）优先。
    candidates
        .iter()
        .copied()
        .max_by(|(ia, ca), (ib, cb)| ca.cmp(cb).then_with(|| ib.cmp(ia)))
        .map(|(i, _)| i)
}

fn resolve_open_account_target(clients: &[(u64, bool, bool)], target_id: u64) -> Option<usize> {
    clients
        .iter()
        .position(|&(id, embedded, valid)| id == target_id && embedded && valid)
}

fn next_free_number(clients: &[Client]) -> usize {
    (1usize..)
        .find(|&n| !clients.iter().any(|c| c.number == n))
        .unwrap()
}

// 首次识别保留用户刚输入的备注，账号键升级沿用旧标识；只有确认换号才清除临时绑定。
fn reset_changed_identity(c: &mut Client, next: Option<&str>, aliases: &[String]) -> bool {
    let (Some(old), Some(new)) = (c.account.as_deref(), next) else { return false };
    if old == new || aliases.iter().any(|s| s == old) || c.account_aliases.iter().any(|s| s == new) {
        return false;
    }
    c.note.clear();
    c.tone = None;
    c.badge_mode = desktop::BadgeMode::Account;
    c.avatar_path = None;
    c.account_avatar = None;
    c.avatar_rechecks_left = 0;
    c.avatar_probe_at = None;
    true
}

// 布局和扫描可能连续触发。已有首张头像请求时，单独查账号会递增请求序号，
// 导致尚在路上的头像即使取到了也被当作旧结果丢弃。
fn should_probe_account(c: &Client, now: Instant) -> bool {
    c.account.is_none() && c.account_probes < client::ACCOUNT_AUTO_PROBES
        && (c.account_avatar.is_some() || c.avatar_probe_at.is_none_or(|due| now >= due))
}

fn prepare_avatar_probe(c: &mut Client, now: Instant) -> bool {
    if c.badge_mode != desktop::BadgeMode::Account {
        return false;
    }
    if c.account_avatar.is_none() {
        return c.avatar_probe_at.is_none_or(|due| now >= due);
    }
    if c.avatar_probe_at.is_some_and(|due| now >= due) {
        if c.avatar_rechecks_left == 0 {
            c.avatar_probe_at = None;
            return false;
        }
        return true;
    }
    false
}

fn record_avatar_probe_sent(c: &mut Client, avatar_at: Option<Instant>) {
    if c.account_avatar.is_some() {
        c.avatar_rechecks_left = c.avatar_rechecks_left.saturating_sub(1);
    }
    c.avatar_probe_at = avatar_at;
}

fn apply_avatar_update(c: &mut Client, avatar: client::Avatar, now: Instant) -> bool {
    let first_capture = c.account_avatar.is_none();
    let achromatic = avatar.is_achromatic();
    let mut changed = false;
    if c.account_avatar.as_deref() != Some(&avatar) {
        c.account_avatar = Some(std::sync::Arc::new(avatar));
        changed = true;
    }
    if first_capture {
        if achromatic {
            c.avatar_rechecks_left = 2;
            c.avatar_probe_at = Some(now + Duration::from_secs(2));
        } else {
            c.avatar_rechecks_left = 1;
            c.avatar_probe_at = Some(now + Duration::from_secs(3));
        }
    } else if !achromatic {
        c.avatar_rechecks_left = 0;
        c.avatar_probe_at = None;
    } else if c.avatar_rechecks_left > 0 {
        c.avatar_probe_at = Some(now + Duration::from_secs(4));
    } else {
        c.avatar_probe_at = None;
    }
    changed
}

fn schedule_avatar_recheck_on_dock(c: &mut Client, now: Instant) {
    if c.account_avatar.is_none() {
        c.avatar_probe_at = None;
    } else {
        let min_rechecks = if c
            .account_avatar
            .as_deref()
            .is_some_and(client::Avatar::is_achromatic)
        {
            2
        } else {
            1
        };
        c.avatar_rechecks_left = c.avatar_rechecks_left.max(min_rechecks);
        c.avatar_probe_at = Some(now + Duration::from_millis(200));
    }
}

fn schedule_manual_avatar_refresh(c: &mut Client, now: Instant) {
    c.avatar_rechecks_left = c.avatar_rechecks_left.max(1);
    c.avatar_probe_at = Some(now);
}

fn main() {
    unsafe {
        run();
    }
}

#[test]
fn unread_target_prefers_higher_count_then_sidebar_order() {
    assert_eq!(pick_unread_target(&[]), None);
    // 甲有 8 条、乙有 1 条 -> 选甲(0)
    assert_eq!(pick_unread_target(&[(0, 8), (1, 1)]), Some(0));
    // 甲有 1 条、乙有 8 条 -> 选乙(1)
    assert_eq!(pick_unread_target(&[(0, 1), (1, 8)]), Some(1));
    // 同数按侧栏顺序靠前者优先 -> 选 0
    assert_eq!(pick_unread_target(&[(0, 3), (1, 3), (2, 1)]), Some(0));
    // 纯红点保底计 1，同为红点按侧栏顺序优先
    assert_eq!(pick_unread_target(&[(1, 1), (2, 1)]), Some(1));
}

#[test]
fn open_account_target_checks_stable_id_embedded_and_valid() {
    let clients = [
        (100u64, true, true),
        (200u64, false, true),  // 已弹出
        (300u64, true, false),  // 窗口已失效/退出
        (400u64, true, true),
    ];
    assert_eq!(resolve_open_account_target(&clients, 100), Some(0));
    assert_eq!(resolve_open_account_target(&clients, 400), Some(3));
    assert_eq!(resolve_open_account_target(&clients, 200), None);
    assert_eq!(resolve_open_account_target(&clients, 300), None);
    assert_eq!(resolve_open_account_target(&clients, 999), None);

    // 侧栏拖拽重排后按稳定 ID 仍精准路由到新下标，而非错位旧下标。
    let reordered = [(400u64, true, true), (100u64, true, true)];
    assert_eq!(resolve_open_account_target(&reordered, 400), Some(0));
    assert_eq!(resolve_open_account_target(&reordered, 100), Some(1));
}

#[test]
fn reentrant_dpi_change_applies_the_suggested_rect() {
    unsafe {
        let module = GetModuleHandleW(null());
        let name = w!("FocusWindow.DpiTest");
        let class = WNDCLASSW {
            hInstance: module,
            lpfnWndProc: Some(winproc),
            lpszClassName: name,
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let host = CreateWindowExW(
            WS_EX_NOACTIVATE, name, null(), WS_POPUP,
            0, 0, 480, 100, null_mut(), null_mut(), module, null(),
        );
        assert!(!host.is_null());
        let suggested = RECT { left: 30, top: 35, right: 1230, bottom: 835 };
        APP.with(|cell| {
            let _busy = cell.borrow_mut();
            SendMessageW(host, WM_DPICHANGED, 144 | (144 << 16), (&suggested as *const RECT) as isize);
        });
        let mut actual = RECT::default();
        assert_ne!(GetWindowRect(host, &mut actual), 0);
        assert_eq!((actual.left, actual.top, actual.right, actual.bottom), (30, 35, 1230, 835));
        DestroyWindow(host);
        UnregisterClassW(name, module);
    }
}

#[test]
fn taskbar_icon_changes_keep_the_host_caption_free() {
    unsafe {
        let module = GetModuleHandleW(null());
        let name = w!("FocusWindow.CaptionTest");
        let class = WNDCLASSW {
            hInstance: module,
            lpfnWndProc: Some(winproc),
            lpszClassName: name,
            hIcon: LoadIconW(null_mut(), IDI_APPLICATION),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let host = CreateWindowExW(
            WS_EX_NOACTIVATE, name, w!("Caption test"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            30, 30, 480, 100, null_mut(), null_mut(), module, null(),
        );
        assert!(!host.is_null());
        let icon = LoadIconW(null_mut(), IDI_INFORMATION);
        assert!(!icon.is_null());
        // 托盘隐藏期间更新图标不能把主窗口带出来。
        SendMessageW(host, WM_SETICON, ICON_BIG as usize, icon as isize);
        assert_eq!(IsWindowVisible(host), 0);
        // 与主窗口一样重算非客户区，避免并行运行的其他测试窗口裁掉采样点。
        assert_ne!(SetWindowPos(
            host, HWND_TOPMOST, 0, 0, 0, 0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        ), 0);
        UpdateWindow(host);
        let style = GetWindowLongW(host, GWL_STYLE);
        assert_ne!(style as u32 & WS_VISIBLE, 0);
        let other = LoadIconW(null_mut(), IDI_QUESTION);
        assert!(!other.is_null());
        // 直接读测试窗口顶部，单查 WM_GETICON 无法发现系统标题栏覆盖了客户区。
        assert_eq!(style as u32 & WS_CAPTION, WS_CAPTION);
        for (kind, image) in [(ICON_BIG, other), (ICON_SMALL, icon), (ICON_SMALL, other)] {
            let dc = GetWindowDC(host);
            assert!(!dc.is_null());
            let marker = SetPixel(dc, 240, 12, 0x00E4BE31);
            ReleaseDC(host, dc);
            assert_ne!(marker, u32::MAX);
            assert_ne!(SetWindowTextW(host, w!("Caption test - unread")), 0);
            SendMessageW(host, WM_SETICON, kind as usize, image as isize);
            assert_eq!(GetWindowLongW(host, GWL_STYLE), style);
            // 窗口样式变化可能让旧 DC 的剪裁区失效。只在 CLR_INVALID 时重取 DC，
            // 不重绘标记或重发消息，首个可读像素必须保持原色。
            let mut after = u32::MAX;
            for _ in 0..10 {
                let dc = GetWindowDC(host);
                assert!(!dc.is_null());
                after = GetPixel(dc, 240, 12);
                ReleaseDC(host, dc);
                if after != u32::MAX {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_ne!(after, u32::MAX, "caption pixel unreadable for icon {kind}");
            assert_eq!(after, marker, "caption painted for icon {kind}");
            assert_eq!(SendMessageW(host, WM_GETICON, kind as usize, 0), image as isize);
        }
        DestroyWindow(host);
        UnregisterClassW(name, module);
    }
}

#[cfg(test)]
fn test_client(number: usize) -> Client {
    Client {
        id: client::next_client_id(),
        generation: client::next_generation(),
        kind: client::Kind::WeChat,
        label: "微信",
        hwnd: null_mut(),
        pid: 1,
        start_time: 1,
        key: String::new(),
        account: None,
        account_aliases: Vec::new(),
        account_probes: 0,
        account_attempt: 0,
        account_failure: None,
        account_failure_at: None,
        number,
        note: String::new(),
        tone: None,
        badge_mode: desktop::BadgeMode::Account,
        avatar_path: None,
        account_avatar: None,
        avatar_probe_at: None,
        avatar_rechecks_left: 0,
        focus: null_mut(),
        badge: false,
        badge_count: 0,
        flash: false,
        tray_flash: false,
        count: 0,
        pending: None,
        failed: None,
        needs_elevation: false,
        embedded: None,
    }
}

#[test]
fn account_switch_drops_old_note_and_avatar_but_preserves_aliases() {
    let mut c = test_client(1);
    c.note = "旧备注".into();
    c.tone = Some(3);
    c.badge_mode = desktop::BadgeMode::Local;
    c.avatar_path = Some("old.png".into());
    let old = "wechat:account:old";
    let new = "wechat:account:new";
    assert!(!reset_changed_identity(&mut c, Some(old), &[]));
    c.account = Some(old.into());
    assert!(!reset_changed_identity(&mut c, Some(old), &[]));
    assert!(!reset_changed_identity(&mut c, Some(new), &[old.into()]));
    assert_eq!(c.note, "旧备注");
    assert!(reset_changed_identity(&mut c, Some(new), &[]));
    assert!(c.note.is_empty() && c.avatar_path.is_none() && c.tone.is_none());
    assert_eq!(c.badge_mode, desktop::BadgeMode::Account);
    c.account = Some(new.into());
    let mut settings = Settings::default();
    settings.notes.insert(new.into(), "新备注".into());
    assert_eq!(settings.account_note(&c).as_deref(), Some("新备注"));
}

#[test]
fn repeated_layout_does_not_invalidate_first_avatar_request() {
    let mut c = test_client(1);
    let now = Instant::now();
    assert!(should_probe_account(&c, now));
    let deadline = now + Duration::from_secs(2);
    record_avatar_probe_sent(&mut c, Some(deadline));
    assert!(!should_probe_account(&c, now + Duration::from_millis(50)));
    assert!(!prepare_avatar_probe(&mut c, now + Duration::from_millis(50)));
    assert!(should_probe_account(&c, deadline));
    assert!(prepare_avatar_probe(&mut c, deadline));
}

#[test]
fn avatar_result_rejects_old_request_or_reused_window() {
    let mut c = test_client(1);
    let at = Instant::now();
    c.avatar_probe_at = Some(at);
    let reply = client::AccountResult {
        id: c.id,
        hwnd: c.hwnd as usize,
        pid: c.pid,
        avatar_at: Some(at),
        account: None,
        account_aliases: Vec::new(),
        avatar: None,
        account_attempt: None,
        failure: None,
    };
    assert!(reply.matches(&c));
    c.avatar_probe_at = Some(at + Duration::from_millis(1));
    assert!(!reply.matches(&c));
    c.avatar_probe_at = Some(at);
    c.id = client::next_client_id();
    assert!(!reply.matches(&c));

    // 手动重新识别后，旧序号的账号失败结果必须被丢弃；未携带序号的纯头像结果仍可应用。
    let mut c = test_client(2);
    c.account_attempt = 3;
    let mut probe = client::AccountResult {
        id: c.id,
        hwnd: c.hwnd as usize,
        pid: c.pid,
        avatar_at: None,
        account: None,
        account_aliases: Vec::new(),
        avatar: None,
        account_attempt: Some(2),
        failure: Some(client::ACCOUNT_FAIL_UIA),
    };
    assert!(!probe.matches(&c));
    probe.account_attempt = Some(3);
    assert!(probe.matches(&c));
    probe.account_attempt = None;
    assert!(probe.matches(&c));
}

#[test]
fn free_number_reuses_smallest_gap() {
    let make = test_client;
    assert_eq!(next_free_number(&[]), 1);
    assert_eq!(next_free_number(&[make(1), make(2)]), 3);
    assert_eq!(next_free_number(&[make(1), make(3)]), 2);
    assert_eq!(next_free_number(&[make(2), make(3)]), 1);
}

#[test]
fn badge_sample_quiet_period_and_qq_parked_throttle() {
    assert_eq!(input_quiet_ms(false), 250);
    assert_eq!(input_quiet_ms(true), 350);
    assert_eq!(switch_quiet_ms(Kind::WeChat), 250);
    assert_eq!(switch_quiet_ms(Kind::Qq), 750);
    assert_eq!(switch_quiet_ms(Kind::Feishu), FEISHU_SWITCH_QUIET_MS);
    assert!(FEISHU_SWITCH_QUIET_MS < QQ_FAST_BADGE_MS as u64);
    assert_eq!(QQ_PARKED_SAMPLE_MS, 1350);
    assert_eq!(fast_badge_ms(false), 280);
    assert_eq!(fast_badge_ms(true), 380);
    assert!(fast_badge_allow_full(Kind::WeChat));
    assert!(fast_badge_allow_full(Kind::Qq));
    assert!(fast_badge_allow_full(Kind::Feishu));

    let t0 = Instant::now();
    let switch_at = Some(t0);
    // 微信切号冷静期 250ms：249ms 内跳过，250ms 放行。
    assert!(should_skip_badge_sample(Kind::WeChat, false, t0, switch_at, None));
    assert!(should_skip_badge_sample(
        Kind::WeChat,
        false,
        t0 + Duration::from_millis(WECHAT_SWITCH_QUIET_MS - 1),
        switch_at,
        None
    ));
    assert!(!should_skip_badge_sample(
        Kind::WeChat,
        false,
        t0 + Duration::from_millis(WECHAT_SWITCH_QUIET_MS),
        switch_at,
        None
    ));
    // 飞书系（润工作）切回后 320ms 放行，早于 380ms 的快速补采，切回后首帧补采不被跳过。
    assert!(should_skip_badge_sample(
        Kind::Feishu,
        false,
        t0 + Duration::from_millis(FEISHU_SWITCH_QUIET_MS - 1),
        switch_at,
        None
    ));
    assert!(!should_skip_badge_sample(
        Kind::Feishu,
        false,
        t0 + Duration::from_millis(QQ_FAST_BADGE_MS as u64),
        switch_at,
        None
    ));
    // 后台 parked 飞书系不受 QQ 的 1350ms 降频限制（实际也不会入队）。
    assert!(!should_skip_badge_sample(
        Kind::Feishu,
        true,
        t0 + Duration::from_millis(QQ_PARKED_SAMPLE_MS - 1),
        switch_at,
        Some(t0)
    ));
    // QQ 切号冷静期仍保持 750ms：250ms/749ms 跳过（含前台快速补采路径 parked=false），750ms 放行。
    assert!(should_skip_badge_sample(
        Kind::Qq,
        false,
        t0 + Duration::from_millis(QQ_FAST_BADGE_MS as u64),
        switch_at,
        None
    ));
    assert!(should_skip_badge_sample(
        Kind::Qq,
        true,
        t0 + Duration::from_millis(WECHAT_SWITCH_QUIET_MS),
        switch_at,
        None
    ));
    assert!(should_skip_badge_sample(
        Kind::Qq,
        true,
        t0 + Duration::from_millis(SWITCH_QUIET_MS - 1),
        switch_at,
        None
    ));
    let after_quiet = t0 + Duration::from_millis(SWITCH_QUIET_MS);
    assert!(!should_skip_badge_sample(Kind::WeChat, false, after_quiet, switch_at, None));
    assert!(!should_skip_badge_sample(Kind::Qq, true, after_quiet, switch_at, None));
    // 后台 parked QQ 在 1350ms 周期内降频跳过，非 parked QQ 或 parked 微信不受此限制。
    assert!(should_skip_badge_sample(
        Kind::Qq,
        true,
        after_quiet + Duration::from_millis(QQ_PARKED_SAMPLE_MS - 1),
        switch_at,
        Some(after_quiet)
    ));
    assert!(!should_skip_badge_sample(
        Kind::Qq,
        true,
        after_quiet + Duration::from_millis(QQ_PARKED_SAMPLE_MS),
        switch_at,
        Some(after_quiet)
    ));
    assert!(!should_skip_badge_sample(
        Kind::Qq,
        false,
        after_quiet + Duration::from_millis(100),
        switch_at,
        Some(after_quiet)
    ));
    assert!(!should_skip_badge_sample(
        Kind::WeChat,
        true,
        after_quiet + Duration::from_millis(100),
        switch_at,
        Some(after_quiet)
    ));
}

#[test]
fn background_sampling_slows_down_only_when_hidden() {
    // 宿主可见时永不降频：当前账号保持 450ms 轮询节奏，后台账号也只做小幅降频。
    assert_eq!(
        badge_sample_interval(true, true, 0),
        Duration::from_millis(0)
    );
    assert_eq!(
        badge_sample_interval(true, true, USER_IDLE_SLOW_MS * 4),
        Duration::from_millis(0)
    );
    assert_eq!(
        badge_sample_interval(true, false, USER_IDLE_SLOW_MS * 4),
        Duration::from_millis(700)
    );
    // 收进托盘：基准降频，长时间无输入时进一步放缓。
    assert_eq!(
        badge_sample_interval(false, true, 0),
        Duration::from_millis(1200)
    );
    assert_eq!(
        badge_sample_interval(false, true, USER_IDLE_SLOW_MS - 1),
        Duration::from_millis(1200)
    );
    assert_eq!(
        badge_sample_interval(false, false, USER_IDLE_SLOW_MS),
        Duration::from_millis(2700)
    );
    assert_eq!(scan_interval_ms(true), 1800);
    assert_eq!(scan_interval_ms(false), 4000);
}

#[test]
fn tray_double_click_debounce_and_window_boundary() {
    let t0 = Instant::now();
    let win = tray_dblclick_window_ms(500);
    assert_eq!(tray_dblclick_window_ms(0), 250);
    assert_eq!(tray_dblclick_window_ms(120), 250);
    assert_eq!(tray_dblclick_window_ms(380), 380);
    assert_eq!(tray_dblclick_window_ms(900), 500);

    // 真实 Win32 双击序列 UP -> DBLCLK -> UP：第一次 UP 恢复，DBLCLK 独立跳转，随后的 UP 不再恢复。
    let mut last_open = None;
    let mut skip_next_up = false;
    assert!(!should_skip_tray_restore(
        WM_LBUTTONUP,
        t0,
        &mut last_open,
        &mut skip_next_up,
        win
    ));
    assert!(should_skip_tray_restore(
        WM_LBUTTONDBLCLK,
        t0 + Duration::from_millis(60),
        &mut last_open,
        &mut skip_next_up,
        win
    ));
    assert!(skip_next_up);
    // 即使双击余振 UP 延迟超过时间窗，紧随 DBLCLK 的那一次 UP 仍被吞掉且复位标志。
    assert!(should_skip_tray_restore(
        WM_LBUTTONUP,
        t0 + Duration::from_millis(win + 200),
        &mut last_open,
        &mut skip_next_up,
        win
    ));
    assert!(!skip_next_up);
    // 复位后的独立单击（已超时间窗）正常放行。
    assert!(!should_skip_tray_restore(
        WM_LBUTTONUP,
        t0 + Duration::from_millis(win + 201),
        &mut last_open,
        &mut skip_next_up,
        win
    ));

    // 时间窗内连发 UP -> UP：窗口边界前忽略，到达窗口边界放行。
    let mut last_open = None;
    let mut skip_next_up = false;
    assert!(!should_skip_tray_restore(
        WM_LBUTTONUP,
        t0,
        &mut last_open,
        &mut skip_next_up,
        win
    ));
    assert!(should_skip_tray_restore(
        WM_LBUTTONUP,
        t0 + Duration::from_millis(win - 1),
        &mut last_open,
        &mut skip_next_up,
        win
    ));
    assert!(!should_skip_tray_restore(
        WM_LBUTTONUP,
        t0 + Duration::from_millis(win),
        &mut last_open,
        &mut skip_next_up,
        win
    ));
}

#[test]
fn fit_retry_budget_stops_at_max() {
    let mut retries = 0u8;
    for expected in 1..=FIT_MAX_RETRIES {
        let next = next_fit_retry(retries, FIT_MAX_RETRIES, true);
        assert_eq!(next, Some(expected));
        retries = next.unwrap();
    }
    assert_eq!(next_fit_retry(retries, FIT_MAX_RETRIES, true), None);
    assert_eq!(next_fit_retry(0, FIT_MAX_RETRIES, false), None);
}

#[test]
fn avatar_recheck_budget_and_convergence() {
    let make_avatar = |bg: [u8; 3], fg: [u8; 3]| -> client::Avatar {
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
        client::extract_avatar(&buf, side, side, 0, 0, side, side, client::Kind::WeChat)
            .expect("avatar should extract")
    };
    let gray = || make_avatar([128, 128, 128], [255, 255, 255]);
    let color = || make_avatar([24, 24, 237], [255, 255, 255]);
    let t0 = Instant::now();

    // 1) 灰阶首次捕获排 2 次复核，后续变彩色立即收敛清零。
    let mut c = test_client(1);
    assert!(apply_avatar_update(&mut c, gray(), t0));
    assert_eq!(c.avatar_rechecks_left, 2);
    assert_eq!(c.avatar_probe_at, Some(t0 + Duration::from_secs(2)));
    let t1 = t0 + Duration::from_secs(2);
    assert!(!prepare_avatar_probe(&mut c, t0 + Duration::from_secs(1)));
    assert!(prepare_avatar_probe(&mut c, t1));
    record_avatar_probe_sent(&mut c, Some(t1 + Duration::from_secs(2)));
    assert_eq!(c.avatar_rechecks_left, 1);
    assert!(apply_avatar_update(&mut c, color(), t1));
    assert_eq!(c.avatar_rechecks_left, 0);
    assert_eq!(c.avatar_probe_at, None);
    assert!(!prepare_avatar_probe(&mut c, t1 + Duration::from_secs(10)));

    // 2) 纯黑白真头像耗尽 2 次预算后置 None，不再轮询。
    let mut bw = test_client(2);
    assert!(apply_avatar_update(&mut bw, gray(), t0));
    let t1 = t0 + Duration::from_secs(2);
    assert!(prepare_avatar_probe(&mut bw, t1));
    record_avatar_probe_sent(&mut bw, Some(t1 + Duration::from_secs(2)));
    assert!(!apply_avatar_update(&mut bw, gray(), t1));
    assert_eq!(bw.avatar_rechecks_left, 1);
    assert_eq!(bw.avatar_probe_at, Some(t1 + Duration::from_secs(4)));
    let t2 = t1 + Duration::from_secs(4);
    assert!(prepare_avatar_probe(&mut bw, t2));
    record_avatar_probe_sent(&mut bw, Some(t2 + Duration::from_secs(2)));
    assert_eq!(bw.avatar_rechecks_left, 0);
    assert!(!apply_avatar_update(&mut bw, gray(), t2));
    assert_eq!(bw.avatar_probe_at, None);
    assert!(!prepare_avatar_probe(&mut bw, t2 + Duration::from_secs(10)));

    // 3) 后台丢包/返回 None 扣完预算后自动清 None 停止，不死循环。
    let mut dropped = test_client(3);
    assert!(apply_avatar_update(&mut dropped, gray(), t0));
    let t1 = t0 + Duration::from_secs(2);
    assert!(prepare_avatar_probe(&mut dropped, t1));
    record_avatar_probe_sent(&mut dropped, Some(t1 + Duration::from_secs(2)));
    assert_eq!(dropped.avatar_rechecks_left, 1);
    let t2 = t1 + Duration::from_secs(2);
    assert!(prepare_avatar_probe(&mut dropped, t2));
    record_avatar_probe_sent(&mut dropped, Some(t2 + Duration::from_secs(2)));
    assert_eq!(dropped.avatar_rechecks_left, 0);
    let t3 = t2 + Duration::from_secs(2);
    assert!(!prepare_avatar_probe(&mut dropped, t3));
    assert_eq!(dropped.avatar_probe_at, None);

    // 4) 接入后对已缓存灰阶图重排 2 次复核，且手动切回 BadgeMode::Account 仍立即刷新。
    schedule_avatar_recheck_on_dock(&mut bw, t3);
    assert_eq!(bw.avatar_rechecks_left, 2);
    assert_eq!(bw.avatar_probe_at, Some(t3 + Duration::from_millis(200)));
    assert!(prepare_avatar_probe(&mut bw, t3 + Duration::from_millis(200)));

    let mut manual = test_client(4);
    assert!(apply_avatar_update(&mut manual, color(), t0));
    manual.avatar_rechecks_left = 0;
    manual.avatar_probe_at = None;
    schedule_manual_avatar_refresh(&mut manual, t3);
    assert_eq!(manual.avatar_rechecks_left, 1);
    assert!(prepare_avatar_probe(&mut manual, t3));
    record_avatar_probe_sent(&mut manual, Some(t3 + Duration::from_secs(2)));
    assert_eq!(manual.avatar_rechecks_left, 0);
}


#[test]
fn rwork_rejects_title_and_tray_counts() {
    let mut c = test_client(1);
    c.kind = Kind::Feishu;
    c.label = "润工作";
    assert!(!c.set_count(13));
    assert!(!c.set_tray_flash(true));
    assert!(!c.flash && !c.tray_flash && c.count == 0);
    c.set_badge(badge::Badge::Count(3));
    assert!(!c.set_count(14));
    assert_eq!(c.badge_count, 3);
    c.label = "Lark";
    assert!(c.set_count(4));
}

#[test]
fn add_account_requires_one_new_window_from_the_exact_launched_process() {
    let mut request = desktop::Launch {
        label: "微信", kind: Kind::WeChat, pid: 12, start_time: Some(200), requested: Instant::now(),
    };
    let mut fresh = vec![test_client(1), test_client(2)];
    fresh[0].pid = 12;
    fresh[0].start_time = 100;
    fresh[1].pid = 17;
    fresh[1].start_time = 200;
    assert_eq!(request.target(&fresh), None);
    fresh[0].start_time = 200;
    assert_eq!(request.target(&fresh), Some(fresh[0].id));
    fresh[1].pid = 12;
    assert_eq!(request.target(&fresh), None);
    fresh[1].kind = Kind::Qq;
    assert_eq!(request.target(&fresh), Some(fresh[0].id));
    request.start_time = None;
    assert_eq!(request.target(&fresh), None);
}
