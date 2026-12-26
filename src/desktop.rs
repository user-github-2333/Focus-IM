use super::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    System::Registry::*,
    UI::{Controls::Dialogs::*, Shell::*},
};

pub const TRAY: u32 = WM_APP + 1;
pub const OPEN_ACCOUNT: u32 = WM_APP + 22;
pub const TRAY_UID: u32 = 1;
pub const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
pub const OPEN: usize = 201;
pub const EXIT: usize = 202;
pub const AUTOSTART: usize = 203;
pub const SYSTEM: usize = 204;
pub const LIGHT: usize = 205;
pub const DARK: usize = 206;
pub const RESTORE_NORMAL: usize = 207;
pub const OPEN_UNREAD: usize = 208;
pub const SCENARIOS: usize = 209;
pub const EXIT_CLOSE_CLIENTS: usize = 210;
const MENU_UNREAD_BASE: usize = 1000;
pub const MAX_UNREAD_MENU_ITEMS: usize = 8;

pub fn encode_client_id(id: u64) -> (usize, isize) {
    ((id & 0xffff_ffff) as usize, ((id >> 32) & 0xffff_ffff) as isize)
}

pub fn decode_client_id(wp: usize, lp: isize) -> u64 {
    ((wp as u64) & 0xffff_ffff) | (((lp as u64) & 0xffff_ffff) << 32)
}

pub unsafe fn post_open_account(host: HWND, client_id: u64) {
    let (wp, lp) = encode_client_id(client_id);
    PostMessageW(host, OPEN_ACCOUNT, wp, lp);
}

pub fn rank_unread_items(items: Vec<ui::ItemView>) -> Vec<ui::ItemView> {
    let mut out: Vec<ui::ItemView> = items
        .into_iter()
        .filter(|item| item.embedded && item.unread)
        .collect();
    // 有效未读数降序，同数保留原侧栏顺序（sort_by 为稳定排序）。
    out.sort_by(|a, b| b.effective_count().cmp(&a.effective_count()));
    out
}

pub fn format_unread_badge(count: u32) -> String {
    if count == 0 {
        "新消息".to_owned()
    } else if count > 99 {
        "99+".to_owned()
    } else {
        count.to_string()
    }
}

pub fn format_tray_tip(unread: &[ui::ItemView]) -> String {
    if unread.is_empty() {
        return "Focus-IM".to_owned();
    }
    let mut tip = format!("Focus-IM · {} 个账号有未读", unread.len());
    for item in unread {
        tip.push('\n');
        tip.push_str(&item.name);
        tip.push('：');
        tip.push_str(&format_unread_badge(item.count));
    }
    tip
}

// 安全截断到 max_units 个 UTF-16 单元以内，绝不劈开代理对，超长时末尾追加省略号。
pub fn truncate_utf16(text: &str, max_units: usize) -> Vec<u16> {
    if max_units == 0 {
        return Vec::new();
    }
    let full: Vec<u16> = text.encode_utf16().collect();
    if full.len() <= max_units {
        return full;
    }
    let limit = max_units.saturating_sub(1);
    let mut out = Vec::with_capacity(max_units);
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let slice = ch.encode_utf16(&mut buf);
        if out.len() + slice.len() > limit {
            break;
        }
        out.extend_from_slice(slice);
    }
    out.push('…' as u16);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Select { from_nin_select: bool },
    DoubleClick,
    ContextMenu,
    PopupOpen(Option<(i32, i32)>),
    PopupClose,
    Ignore,
}

pub fn parse_tray_callback(v4: bool, wp: usize, lp: isize) -> TrayEvent {
    let lp_u = lp as usize;
    let lo_msg = (lp_u & 0xffff) as u32;
    let hi_uid = ((lp_u >> 16) & 0xffff) as u32;
    let (msg, anchor) = if v4 {
        if hi_uid == TRAY_UID {
            let x = (wp & 0xffff) as i16 as i32;
            let y = ((wp >> 16) & 0xffff) as i16 as i32;
            (lo_msg, Some((x, y)))
        } else if hi_uid == 0 && wp == TRAY_UID as usize {
            // 兼容 v0 格式消息（及隔离桌面单测直接发送的旧式托盘消息）。
            (lp as u32, None)
        } else {
            return TrayEvent::Ignore;
        }
    } else {
        if wp != TRAY_UID as usize {
            return TrayEvent::Ignore;
        }
        (lp as u32, None)
    };
    match msg {
        WM_LBUTTONUP | NIN_KEYSELECT => TrayEvent::Select {
            from_nin_select: false,
        },
        WM_LBUTTONDBLCLK => TrayEvent::DoubleClick,
        NIN_SELECT => TrayEvent::Select {
            from_nin_select: true,
        },
        WM_RBUTTONUP | WM_CONTEXTMENU => TrayEvent::ContextMenu,
        NIN_POPUPOPEN => TrayEvent::PopupOpen(anchor),
        NIN_POPUPCLOSE => TrayEvent::PopupClose,
        _ => TrayEvent::Ignore,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeMode {
    Account,
    Initial,
    Local,
}

impl Default for BadgeMode {
    fn default() -> Self {
        Self::Account
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AccountProfile {
    pub tone: Option<usize>,
    pub show_name: bool,
    pub mode: Option<BadgeMode>,
    pub avatar_path: Option<String>,
}

impl AccountProfile {
    pub fn resolved_mode(&self) -> BadgeMode {
        if let Some(m) = self.mode {
            return m;
        }
        if !self.show_name && self.avatar_path.is_some() {
            BadgeMode::Local
        } else if self.show_name {
            BadgeMode::Initial
        } else {
            BadgeMode::Account
        }
    }
}

fn default_true() -> bool {
    true
}

pub const SCENARIO_MAX_SCENARIOS: usize = 6;
pub const SCENARIO_MAX_COUNT: u32 = 5;

// 场景配置：每个平台记录要启动的客户端数量。飞书系以润工作优先，且润工作为单实例，
// 因此 feishu 数量在保存与启动时都会收敛到最多 1 个。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Scenario {
    pub name: String,
    pub wechat: u32,
    pub qq: u32,
    pub feishu: u32,
    pub dingtalk: u32,
}

impl Scenario {
    pub fn count(&self, kind: Kind) -> u32 {
        match kind {
            Kind::WeChat => self.wechat,
            Kind::Qq => self.qq,
            Kind::Feishu => self.feishu,
            Kind::DingTalk => self.dingtalk,
        }
    }

    pub fn set_count(&mut self, kind: Kind, count: u32) {
        let count = match kind {
            Kind::Feishu => count.min(1),
            _ => count.min(SCENARIO_MAX_COUNT),
        };
        match kind {
            Kind::WeChat => self.wechat = count,
            Kind::Qq => self.qq = count,
            Kind::Feishu => self.feishu = count,
            Kind::DingTalk => self.dingtalk = count,
        }
    }

    pub fn normalized(&self) -> Self {
        let mut out = self.clone();
        out.name = out.name.trim().to_owned();
        out.set_count(Kind::WeChat, out.wechat);
        out.set_count(Kind::Qq, out.qq);
        out.set_count(Kind::Feishu, out.feishu);
        out.set_count(Kind::DingTalk, out.dingtalk);
        out
    }

    pub fn total(&self) -> u32 {
        self.wechat + self.qq + self.feishu + self.dingtalk
    }

    // 场景卡片的单行摘要。飞书系统一以「润工作」展示（未安装时启动逻辑会回退到飞书/Lark）。
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (kind, label) in [
            (Kind::WeChat, "微信"),
            (Kind::Qq, "QQ"),
            (Kind::Feishu, "润工作"),
            (Kind::DingTalk, "钉钉"),
        ] {
            let count = self.count(kind);
            if count > 0 {
                parts.push(format!("{label} {count}"));
            }
        }
        if parts.is_empty() {
            "未选择要启动的客户端".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

pub fn default_scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "办公日常".to_owned(),
            wechat: 1,
            qq: 1,
            feishu: 1,
            dingtalk: 0,
        },
        Scenario {
            name: "多开协作".to_owned(),
            wechat: 2,
            qq: 2,
            feishu: 1,
            dingtalk: 0,
        },
        Scenario {
            name: "全部平台".to_owned(),
            wechat: 1,
            qq: 1,
            feishu: 1,
            dingtalk: 1,
        },
    ]
}

// 旧版配置没有 scenarios 字段时返回 null，由 Settings 加载后补入默认场景；
// 这样用户主动清空/删除到最后一个场景的状态不会在重启后被默认值覆盖。
#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: usize,
    pub collapsed: bool,
    pub window: Option<[i32; 4]>,
    pub maximized: bool,
    pub order: Vec<(String, String)>,
    pub notes: BTreeMap<String, String>,
    pub profiles: BTreeMap<String, AccountProfile>,
    pub auto_attach_authorized: Option<bool>,
    #[serde(default = "default_true")]
    pub auto_check_update: bool,
    pub scenarios: Option<Vec<Scenario>>,
    // 微信「直达未读会话」通过系统输入队列真实点击会话项；设为 false 可关闭。
    pub wechat_unread_click: Option<bool>,
    // 用户在设置里选择的程序新位置：下次启动时把程序与配置移动过去。
    pub pending_move: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: 0,
            collapsed: false,
            window: None,
            maximized: false,
            order: Vec::new(),
            notes: BTreeMap::new(),
            profiles: BTreeMap::new(),
            auto_attach_authorized: None,
            auto_check_update: true,
            scenarios: Some(default_scenarios()),
            wechat_unread_click: None,
            pending_move: None,
        }
    }
}

fn is_account_key(key: &str) -> bool {
    key.starts_with("wechat:account:")
        || key.starts_with("qq:account:")
        || key.starts_with("feishu:account:")
        || key.starts_with("rwork:account:")
        || key.starts_with("lark:account:")
        || key.starts_with("dingtalk:account:")
}

fn account_matches(c: &client::Client, key: &str) -> bool {
    c.account.as_deref() == Some(key) || c.account_aliases.iter().any(|alias| alias == key)
}

fn file() -> io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_extension("json"))
}

// 配置加载结果：Loaded 表示一切正常；Notice 表示已尽力恢复，但需要把原因告诉用户。
pub enum LoadOutcome {
    Loaded(Settings),
    Notice(Settings, String),
}

fn write_synced(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    // 不截断其他实例或上次写入留下的临时文件。
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut f = fs::File::create_new(&temp)?;
    let result = f.write_all(data).and_then(|_| f.sync_all());
    drop(f);
    let result = result.and_then(|_| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

// 只认程序写出的完整配置。Settings 兼容缺字段的旧配置，单靠反序列化会把 {} 当作默认配置。
fn complete_config(data: &[u8]) -> Option<Settings> {
    let value = serde_json::from_slice::<serde_json::Value>(data).ok()?;
    let obj = value.as_object()?;
    if !["theme", "collapsed", "window", "maximized", "order", "notes", "profiles"]
        .iter().all(|key| obj.contains_key(*key))
    {
        return None;
    }
    Settings::decode(data).ok()
}

fn config_bytes(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("配置路径不是普通文件"));
    }
    fs::read(path)
}

fn read_backup(path: &Path) -> Option<Settings> {
    complete_config(&config_bytes(&path.with_extension("json.bak")).ok()?)
}

// 先记录本次正常启动时已有的备份，等宿主初始化成功后再清理。
// 不能在加载时就删除，也不能清理启动期间由其他程序替换过的文件。
pub struct StartupBackup {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl StartupBackup {
    pub fn pending() -> Option<Self> {
        Self::at(file().ok()?)
    }

    fn at(path: PathBuf) -> Option<Self> {
        let bytes = config_bytes(&path.with_extension("json.bak")).ok()?;
        complete_config(&bytes)?;
        complete_config(&config_bytes(&path).ok()?)?;
        Some(Self { path, bytes })
    }

    pub fn finish(self) {
        let bak = self.path.with_extension("json.bak");
        if config_bytes(&self.path).ok().and_then(|b| complete_config(&b)).is_some()
            && config_bytes(&bak).is_ok_and(|b| b == self.bytes)
        {
            let _ = fs::remove_file(bak);
        }
    }
}

// 旧文件名对应的配置文件路径，按时间由近到远。
fn legacy_config_paths(path: &Path) -> Vec<PathBuf> {
    LEGACY_EXE_NAMES
        .iter()
        .flat_map(|legacy| {
            let stem = legacy.trim_end_matches(".exe");
            [
                path.with_file_name(format!("{stem}.json")),
                path.with_file_name(format!("{legacy}.json")),
            ]
        })
        .collect()
}

impl Settings {
    pub fn auto_attach_enabled(&self) -> bool {
        self.auto_attach_authorized != Some(false)
    }
    pub fn scenarios(&self) -> Vec<Scenario> {
        self.scenarios
            .clone()
            .unwrap_or_else(default_scenarios)
            .into_iter()
            .take(SCENARIO_MAX_SCENARIOS)
            .map(|s| s.normalized())
            .collect()
    }
    pub fn scenarios_mut(&mut self) -> &mut Vec<Scenario> {
        if self.scenarios.is_none() {
            self.scenarios = Some(default_scenarios());
        }
        self.scenarios.as_mut().unwrap()
    }
    fn decode(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let mut settings: Self = serde_json::from_slice(bytes)?;
        if settings.scenarios.is_none() {
            settings.scenarios = Some(default_scenarios());
        }
        Ok(settings)
    }

    // 配置损坏时的处理顺序：先把原文件改名保留，再尝试上一代备份，最后才退回默认设置。
    // 绝不在原文件仍损坏时继续运行，否则下一次保存会把它永久覆盖。
    fn recover(path: &Path, reason: &str) -> LoadOutcome {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut kept = String::new();
        for attempt in 0..64u32 {
            let ext = if attempt == 0 {
                format!("json.corrupt-{stamp}")
            } else {
                format!("json.corrupt-{stamp}-{attempt}")
            };
            let preserved = path.with_extension(ext);
            // fs::rename 在 Windows 上会覆盖同名文件：已存在就换下一个名字，绝不丢掉更早的损坏副本。
            if preserved.exists() {
                continue;
            }
            if fs::rename(path, &preserved).is_ok() {
                let shown = preserved
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("备份文件");
                kept = format!("，损坏的原文件已保留为 {shown}");
                break;
            }
        }
        if let Some(mut settings) = read_backup(path) {
            // 旧备份中的移动指令可能早已取消，恢复时不能再次执行。
            settings.pending_move = None;
            let status = if kept.is_empty() {
                "未能保留损坏文件，仅本次使用上一版备份".to_owned()
            } else {
                match settings.save_to(path) {
                    Ok(()) => "已从上一版备份恢复".to_owned(),
                    Err(e) => format!("仅本次使用上一版备份，写回失败：{e}"),
                }
            };
            LoadOutcome::Notice(settings, format!("配置文件损坏（{reason}），{status}{kept}。"))
        } else {
            LoadOutcome::Notice(
                Self::default(),
                format!("配置文件损坏（{reason}），暂时使用默认设置{kept}。"),
            )
        }
    }

    pub fn load_from(path: &Path) -> LoadOutcome {
        match fs::read(path) {
            Ok(bytes) => match Self::decode(&bytes) {
                Ok(_) if read_backup(path).is_some()
                    && serde_json::from_slice::<serde_json::Value>(&bytes)
                        .is_ok_and(|v| v.as_object().is_none_or(|obj| obj.is_empty())) =>
                {
                    Self::recover(path, "配置为空")
                }
                Ok(settings) => LoadOutcome::Loaded(settings),
                Err(e) => Self::recover(path, &e.to_string()),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                LoadOutcome::Loaded(Self::default())
            }
            Err(err) => LoadOutcome::Notice(
                Self::default(),
                format!("无法读取配置文件，暂时使用默认设置：{err}"),
            ),
        }
    }

    pub fn load() -> LoadOutcome {
        match file() {
            Ok(path) => Self::load_at(&path),
            Err(err) => LoadOutcome::Notice(
                Self::default(),
                format!("无法确定配置文件位置：{err}"),
            ),
        }
    }

    // 当前文件名下没有配置、而旧文件名（focus.exe / FocusWindow.exe）的配置还在时：
    // 沿用旧配置并立即写入当前文件名；写入失败则本次照常使用，下次保存再写。
    pub fn load_at(path: &Path) -> LoadOutcome {
        if matches!(path.try_exists(), Ok(false)) {
            if let Some(mut settings) = read_backup(path) {
                settings.pending_move = None;
                let notice = match settings.save_to(path) {
                    Ok(()) => "配置文件缺失，已从升级备份恢复。".to_owned(),
                    Err(e) => format!("配置文件缺失，仅本次使用升级备份，写回失败：{e}"),
                };
                return LoadOutcome::Notice(settings, notice);
            }
            if let Some(legacy) = legacy_config_paths(path).into_iter().find(|p| p.is_file()) {
                return match Self::load_from(&legacy) {
                    LoadOutcome::Loaded(settings) => {
                        let _ = settings.save_to(path);
                        LoadOutcome::Loaded(settings)
                    }
                    other => other,
                };
            }
        }
        Self::load_from(path)
    }

    // 日常保存只做同目录原子替换，不写备份。
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let data = serde_json::to_vec_pretty(self)?;
        match fs::read(path) {
            Ok(old) if old == data => return Ok(()),
            Ok(old) => {
                // 读取或保留损坏文件失败时，不允许再用默认值覆盖原文件或可用备份。
                Self::decode(&old).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        write_synced(path, &data)
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&file()?)
    }
    // 下载校验已通过，在释放客户端和替换程序前保留最新配置，即便此次设置没有变化。
    pub fn save_for_update(&self) -> io::Result<()> {
        self.save_for_update_at(&file()?)
    }

    fn save_for_update_at(&self, path: &Path) -> io::Result<()> {
        self.save_to(path)?;
        let data = config_bytes(path)?;
        if data != serde_json::to_vec_pretty(self)? {
            return Err(io::Error::other("配置已被修改，请重新检查更新"));
        }
        let bak = path.with_extension("json.bak");
        match config_bytes(&bak) {
            Ok(old) if old == data => return Ok(()),
            Ok(old) if complete_config(&old).is_none() => {
                return Err(io::Error::other("同名 .bak 并非有效配置，请先移走该文件"));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        write_synced(&bak, &data)
    }
    // 把旧版 feishu:account: 键上的备注/标识偏好/排序迁移到品牌账号键（如 rwork:account:）。
    pub fn migrate_account_aliases(&mut self, c: &client::Client) -> bool {
        let Some(account) = c.account.as_deref() else {
            return false;
        };
        let mut changed = false;
        for alias in &c.account_aliases {
            if alias == account {
                continue;
            }
            if let Some(note) = self.notes.remove(alias) {
                self.notes.entry(account.to_owned()).or_insert(note);
                changed = true;
            }
            if let Some(profile) = self.profiles.remove(alias) {
                self.profiles.entry(account.to_owned()).or_insert(profile);
                changed = true;
            }
            if let Some(pos) = self.order.iter().position(|(key, _)| key == alias) {
                if self.order.iter().any(|(key, _)| key == account) {
                    let (_, old_note) = self.order.remove(pos);
                    if let Some(entry) = self.order.iter_mut().find(|(key, _)| key == account) {
                        if entry.1.is_empty() && !old_note.is_empty() {
                            entry.1 = old_note;
                        }
                    }
                } else {
                    self.order[pos].0 = account.to_owned();
                }
                changed = true;
            }
        }
        changed
    }
    pub fn set_note(&mut self, c: &client::Client, note: &str) {
        if let Some(account) = &c.account {
            if note.is_empty() {
                self.notes.remove(account);
            } else {
                self.notes.insert(account.clone(), note.to_string());
            }
        }
    }
    pub fn set_profile(&mut self, c: &client::Client, profile: AccountProfile) {
        // 仅对跨重启稳定的账号键持久化标识偏好；无稳定账号身份时仅保持当前窗口临时内存绑定。
        if let Some(account) = &c.account {
            self.profiles.insert(account.clone(), profile);
        }
    }
    pub fn profile_for(&self, c: &client::Client) -> Option<AccountProfile> {
        let account = c.account.as_deref()?;
        // 精确键优先，其次按旧版兼容键（feishu:account:/名称兜底）查找。
        self.profiles.get(account).cloned().or_else(|| {
            c.account_aliases
                .iter()
                .find_map(|alias| self.profiles.get(alias).cloned())
        })
    }
    pub fn account_note(&self, c: &client::Client) -> Option<String> {
        if let Some(account) = &c.account {
            for key in std::iter::once(account).chain(c.account_aliases.iter()) {
                if let Some(note) = self.notes.get(key) {
                    if !note.is_empty() {
                        return Some(note.clone());
                    }
                }
                if let Some((_, note)) = self.order.iter().find(|(k, _)| k == key) {
                    if !note.is_empty() {
                        return Some(note.clone());
                    }
                }
            }
        }
        None
    }
    pub fn note_for(&self, c: &client::Client) -> Option<String> {
        if let Some(note) = self.account_note(c) {
            return Some(note);
        }
        let prefix = format!("{}-", c.key);
        self.order
            .iter()
            .find(|(key, _)| key == &c.key || key.starts_with(&prefix))
            .map(|(_, note)| note.clone())
            .filter(|n| !n.is_empty())
    }
    pub fn remember(&mut self, clients: &[client::Client]) {
        if clients.is_empty() {
            return;
        }
        let mut next: Vec<(String, String)> =
            Vec::with_capacity(self.order.len().max(clients.len()));
        for c in clients {
            let key = c.account.as_deref().unwrap_or(&c.key).to_string();
            if let Some(account) = &c.account {
                if !c.note.is_empty() {
                    self.notes.insert(account.clone(), c.note.clone());
                }
            }
            if !next.iter().any(|(k, _)| k == &key) {
                next.push((key, c.note.clone()));
            }
        }
        // 保留暂时关闭/离线的稳定账号键顺序，避免重启微信或 QQ 后顺序丢失。
        for (key, note) in &self.order {
            if next.len() >= 64 {
                break;
            }
            if is_account_key(key) && !next.iter().any(|(k, _)| k == key) {
                let kept = self.notes.get(key).cloned().unwrap_or_else(|| note.clone());
                next.push((key.clone(), kept));
            }
        }
        self.order = next;
    }
    pub fn rank(&self, c: &client::Client) -> usize {
        if c.account.is_some() {
            if let Some(pos) = self.order.iter().position(|(key, _)| account_matches(c, key)) {
                return pos;
            }
        }
        let prefix = format!("{}-", c.key);
        self.order
            .iter()
            .position(|(key, _)| key == &c.key || key.starts_with(&prefix))
            .unwrap_or(usize::MAX)
    }
    pub unsafe fn dark(&self) -> bool {
        match self.theme {
            DARK => true,
            LIGHT => false,
            _ => {
                let mut value = 1u32;
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                    w!("AppsUseLightTheme"),
                    RRF_RT_REG_DWORD,
                    null_mut(),
                    (&mut value as *mut u32).cast(),
                    &mut 4,
                );
                value == 0
            }
        }
    }
}

unsafe fn string_value(root: HKEY, key: *const u16, name: *const u16) -> Option<String> {
    let mut buf = [0u16; 2048];
    let mut bytes = size_of_val(&buf) as u32;
    if RegGetValueW(
        root,
        key,
        name,
        RRF_RT_REG_SZ,
        null_mut(),
        buf.as_mut_ptr().cast(),
        &mut bytes,
    ) != 0
    {
        return None;
    }
    Some(String::from_utf16_lossy(
        &buf[..buf.iter().position(|&n| n == 0)?],
    ))
}
#[cfg(not(test))]
const RUN: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
#[cfg(test)]
const RUN: *const u16 = w!("Software\\FocusWindow.TestStartup");
const APP: *const u16 = w!("Focus-IM");
// 旧版（<= v1.3.14）使用的启动项值名；仅用于自动迁移。
const LEGACY_APP: *const u16 = w!("FocusWindow");
// 旧版使用过的程序文件名：v1.3.15–v1.3.19 叫 focus.exe，v1.3.14 及更早叫 FocusWindow.exe。
// 由这些文件名启动新版时会自动改名为 Focus-IM.exe，并沿用同名的旧配置。
pub const LEGACY_EXE_NAMES: [&str; 2] = ["focus.exe", "FocusWindow.exe"];
pub use updater::APP_EXE_NAME;

pub fn same_exe_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

// 由旧版程序文件名启动新版时需要自动改名为 Focus-IM.exe。
pub fn legacy_exe_rename_needed(cur_exe: &Path) -> bool {
    cur_exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| LEGACY_EXE_NAMES.iter().any(|l| same_exe_name(n, l)))
}

fn startup_command_for(exe: &Path) -> String {
    format!("\"{}\" --startup", exe.display())
}
fn startup_command() -> io::Result<String> {
    Ok(startup_command_for(&std::env::current_exe()?))
}
// 从注册表启动命令中提取可执行文件路径（兼容带引号与不带引号的写法）。
fn startup_command_path(command: &str) -> Option<&str> {
    let s = command.trim();
    if let Some(rest) = s.strip_prefix('"') {
        rest.find('"').map(|end| &rest[..end])
    } else {
        s.split_whitespace().next()
    }
}
fn startup_command_target_exists(command: &str) -> bool {
    startup_command_path(command).is_some_and(|p| Path::new(p).exists())
}
unsafe fn write_startup_command(command: &str) -> u32 {
    let data = wide(command);
    RegSetKeyValueW(
        HKEY_CURRENT_USER,
        RUN,
        APP,
        REG_SZ,
        data.as_ptr().cast(),
        (data.len() * 2) as u32,
    )
}
pub unsafe fn autostart() -> bool {
    string_value(HKEY_CURRENT_USER, RUN, APP).is_some_and(|v| Some(v) == startup_command().ok())
}
pub unsafe fn toggle_startup() -> io::Result<()> {
    let command = startup_command()?;
    let result = match string_value(HKEY_CURRENT_USER, RUN, APP) {
        Some(s) if s == command => RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, APP),
        // 旧版程序被移动/删除后遗留的失效路径启动项：允许直接替换为当前路径，避免永久卡在报错。
        // 若原路径仍存在（确为另一个 Focus-IM 副本），仍拒绝覆盖，避免两个版本争夺自启。
        Some(s) if !startup_command_target_exists(&s) => write_startup_command(&command),
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "已有其他路径的同名启动项，请先在原程序关闭自启。",
            ))
        }
        None => write_startup_command(&command),
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32));
    }
    Ok(())
}

#[test]
fn startup_round_trip() {
    unsafe {
        let mut scratch = null_mut();
        let mut disposition = 0;
        assert_eq!(
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN,
                0,
                null(),
                REG_OPTION_VOLATILE,
                KEY_ALL_ACCESS,
                null(),
                &mut scratch,
                &mut disposition
            ),
            0
        );
        RegCloseKey(scratch);
        assert_eq!(
            disposition, REG_CREATED_NEW_KEY,
            "Refusing to touch an existing key"
        );
        assert!(!autostart());
        toggle_startup().unwrap();
        assert!(autostart());
        assert!(string_value(HKEY_CURRENT_USER, RUN, APP)
            .unwrap()
            .ends_with("\" --startup"));
        toggle_startup().unwrap();
        assert!(!autostart());

        // 旧版启动项（值名 FocusWindow）指向旧程序：改名/移动后迁移到新值名并指向新程序。
        // 同一个测试键被多个测试共用，迁移断言放在这里串行执行。
        let current = Path::new(r"C:\Apps\Focus-IM.exe");
        assert!(!retarget_autostart(
            Path::new(r"C:\Apps\FocusWindow.exe"),
            current
        ));
        let legacy_command = wide("\"C:\\Apps\\FocusWindow.exe\" --startup");
        assert_eq!(
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN,
                LEGACY_APP,
                REG_SZ,
                legacy_command.as_ptr().cast(),
                (legacy_command.len() * 2) as u32
            ),
            0
        );
        assert!(retarget_autostart(Path::new(r"C:\Apps\FocusWindow.exe"), current));
        assert!(string_value(HKEY_CURRENT_USER, RUN, LEGACY_APP).is_none());
        assert!(string_value(HKEY_CURRENT_USER, RUN, APP)
            .unwrap()
            .starts_with("\"C:\\Apps\\Focus-IM.exe\" --startup"));
        // 启动项指向的程序与给定旧路径不一致（确为另一副本）时不动。
        assert!(!retarget_autostart(
            Path::new(r"D:\Other\FocusWindow.exe"),
            Path::new(r"D:\Other\Focus-IM.exe")
        ));
        assert!(string_value(HKEY_CURRENT_USER, RUN, APP)
            .unwrap()
            .starts_with("\"C:\\Apps\\Focus-IM.exe\" --startup"));

        // v1.3.19 及更早版本叫 focus.exe：同目录旧文件名的启动项改为当前文件，旧文件已删除也一样。
        let set_app = |text: &str| {
            let data = wide(text);
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN,
                APP,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        };
        for legacy in LEGACY_EXE_NAMES {
            assert_eq!(set_app(&format!("\"C:\\Apps\\{legacy}\" --startup")), 0);
            assert!(migrate_autostart_for(current), "{legacy}");
            assert_eq!(
                string_value(HKEY_CURRENT_USER, RUN, APP).unwrap(),
                "\"C:\\Apps\\Focus-IM.exe\" --startup"
            );
        }
        // 已经指向当前文件时不重复写注册表。
        assert!(!migrate_autostart_for(current));
        assert_eq!(set_app(r#""C:\Apps\focus-im.exe" --startup"#), 0);
        assert!(!migrate_autostart_for(current));
        // 指向别处的同名程序（确为另一副本）时不动。
        let other = startup_command_for(&Path::new(r"D:\Other").join(LEGACY_EXE_NAMES[0]));
        assert_eq!(set_app(&other), 0);
        assert!(!migrate_autostart_for(current));
        assert_eq!(string_value(HKEY_CURRENT_USER, RUN, APP).unwrap(), other);
        // 旧值名 FocusWindow 指向同目录旧文件、且没有 Focus-IM 值时：迁移值名并指向当前文件。
        assert_eq!(RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, APP), 0);
        let legacy_only = wide(&startup_command_for(&current.with_file_name(LEGACY_EXE_NAMES[0])));
        assert_eq!(
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN,
                LEGACY_APP,
                REG_SZ,
                legacy_only.as_ptr().cast(),
                (legacy_only.len() * 2) as u32
            ),
            0
        );
        assert!(migrate_autostart_for(current));
        assert!(string_value(HKEY_CURRENT_USER, RUN, LEGACY_APP).is_none());
        assert_eq!(
            string_value(HKEY_CURRENT_USER, RUN, APP).unwrap(),
            "\"C:\\Apps\\Focus-IM.exe\" --startup"
        );
        assert_eq!(RegDeleteKeyW(HKEY_CURRENT_USER, RUN), 0);
    }
}

// 飞书系定制版（润工作等）安装信息位于 HKCU\Software\Feishu-<租户> 或 Lark-<租户>。
unsafe fn lark_installed_path() -> Option<PathBuf> {
    let mut root: HKEY = null_mut();
    if RegOpenKeyExW(
        HKEY_CURRENT_USER,
        w!("Software"),
        0,
        KEY_READ,
        &mut root,
    ) != 0
    {
        return None;
    }
    // 润工作优先：同机同时装有润工作与飞书/Lark 时，始终优先选择润工作路径；
    // 只有不存在可用润工作安装时才回退到飞书/Lark。
    let priority = |path: &Path| -> u8 {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name.starts_with("rwork") {
            0
        } else if name.starts_with("feishu") {
            1
        } else {
            2
        }
    };
    let mut best: Option<(u8, PathBuf)> = None;
    let mut consider = |path: PathBuf| {
        if path.is_absolute() && Kind::Feishu.matches_path(&path) && path.is_file() {
            let p = priority(&path);
            if best.as_ref().is_none_or(|(bp, _)| p < *bp) {
                best = Some((p, path));
            }
        }
    };
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 128];
        let mut len = name.len() as u32;
        if RegEnumKeyExW(
            root,
            index,
            name.as_mut_ptr(),
            &mut len,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        ) != 0
        {
            break;
        }
        index += 1;
        let sub = String::from_utf16_lossy(&name[..len as usize]);
        let lower = sub.to_ascii_lowercase();
        if !lower.starts_with("feishu") && !lower.starts_with("lark") && !lower.starts_with("rwork") {
            continue;
        }
        let key = wide(&format!("Software\\{sub}"));
        let Some(dir) = string_value(HKEY_CURRENT_USER, key.as_ptr(), w!("InstallDir")) else {
            continue;
        };
        let exe = string_value(HKEY_CURRENT_USER, key.as_ptr(), w!("ExeFileName"));
        let dir = PathBuf::from(dir.trim_matches('"'));
        if let Some(exe) = exe.filter(|e| !e.trim().is_empty()) {
            consider(dir.join(exe.trim_matches('"')));
        }
        // 官方启动器位于安装根目录，Electron 主程序位于 app 子目录；优先尝试根目录启动器。
        for rel in [
            "Rwork3.0.exe",
            "app\\Rwork3.0.exe",
            "Rwork.exe",
            "app\\Rwork.exe",
            "Feishu.exe",
            "app\\Feishu.exe",
            "Lark.exe",
            "app\\Lark.exe",
        ] {
            consider(dir.join(rel));
        }
    }
    RegCloseKey(root);
    if let Some((_, path)) = best {
        return Some(path);
    }
    // 兜底：读取润工作、飞书或 Lark 协议注册的打开命令；仍然润工作优先。
    for proto in ["rwork", "feishu", "lark"] {
        let key = wide(&format!("Software\\Classes\\{proto}\\shell\\open\\command"));
        let default_value = wide("");
        let Some(cmd) = string_value(HKEY_CURRENT_USER, key.as_ptr(), default_value.as_ptr())
        else {
            continue;
        };
        let trimmed = cmd.trim().trim_start_matches('"');
        let candidate = match trimmed.find('"') {
            Some(end) => &trimmed[..end],
            None => trimmed.split_whitespace().next().unwrap_or(""),
        };
        let path = PathBuf::from(candidate);
        if path.is_absolute() && Kind::Feishu.matches_path(&path) && path.is_file() {
            let p = if proto == "rwork" { 0 } else { priority(&path).max(1) };
            if best.as_ref().is_none_or(|(bp, _)| p < *bp) {
                best = Some((p, path));
            }
            if p == 0 {
                return best.map(|(_, path)| path);
            }
        }
    }
    best.map(|(_, path)| path)
}

// 从带引号或带参数的命令行里取出可执行文件路径。
fn command_exe(cmd: &str) -> Option<PathBuf> {
    let text = cmd.trim();
    let candidate = if let Some(rest) = text.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        text.split_whitespace().next().unwrap_or("")
    };
    (!candidate.is_empty()).then(|| PathBuf::from(candidate))
}

// 钉钉安装位置：卸载项 DisplayIcon/UninstallString，或 dingtalk 协议注册的打开命令。
unsafe fn dingtalk_installed_path() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for (hive, key) in [
        (
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\DingTalk"),
        ),
        (
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\DingTalk"),
        ),
        (
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\DingTalk"),
        ),
    ] {
        if let Some(icon) = string_value(hive, key, w!("DisplayIcon")) {
            let path = PathBuf::from(icon.split(',').next().unwrap_or(&icon).trim_matches('"'));
            // DisplayIcon 通常为 <root>\main\current\logo.ico，上溯两级得到安装根目录。
            if let Some(dir) = path.parent() {
                if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                    roots.push(root.to_path_buf());
                }
                roots.push(dir.to_path_buf());
            }
        }
        if let Some(exe) = string_value(hive, key, w!("UninstallString"))
            .and_then(|cmd| command_exe(&cmd))
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            roots.push(exe);
        }
    }
    for proto in ["dingtalk", "dingtalkscheme"] {
        for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            let key = wide(&format!(
                "Software\\Classes\\{proto}\\shell\\open\\command"
            ));
            let default_value = wide("");
            if let Some(dir) = string_value(hive, key.as_ptr(), default_value.as_ptr())
                .and_then(|cmd| command_exe(&cmd))
                .and_then(|p| p.parent().map(Path::to_path_buf))
            {
                roots.push(dir);
            }
        }
    }
    for root in &roots {
        for rel in [
            "main\\current\\DingTalk.exe",
            "main\\current_new\\DingTalk.exe",
            "main\\DingTalk.exe",
            "DingTalk.exe",
        ] {
            let path = root.join(rel);
            if path.is_absolute() && Kind::DingTalk.matches_path(&path) && path.is_file() {
                return Some(path);
            }
        }
        // 版本目录名变化时兜底扫描 main\*。
        if let Ok(entries) = fs::read_dir(root.join("main")) {
            for entry in entries.flatten() {
                let path = entry.path().join("DingTalk.exe");
                if path.is_absolute() && Kind::DingTalk.matches_path(&path) && path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    None
}

unsafe fn installed_path(kind: Kind) -> Option<PathBuf> {
    match kind {
        Kind::WeChat => ["Weixin", "WeChat"].into_iter().find_map(|name| {
            let key = wide(&format!("Software\\Tencent\\{name}"));
            let dir = string_value(HKEY_CURRENT_USER, key.as_ptr(), w!("InstallPath"))?;
            let path = PathBuf::from(dir.trim_matches('"')).join(format!("{name}.exe"));
            (path.is_absolute() && path.is_file()).then_some(path)
        }),
        Kind::Qq => [
            w!("SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\QQ"),
            w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\QQ"),
        ]
        .into_iter()
        .find_map(|key| {
            let icon = string_value(HKEY_LOCAL_MACHINE, key, w!("DisplayIcon"))?;
            let path = PathBuf::from(icon.strip_suffix(",0").unwrap_or(&icon).trim_matches('"'));
            (path.is_absolute() && kind.matches_path(&path) && path.is_file()).then_some(path)
        }),
        Kind::Feishu => lark_installed_path(),
        Kind::DingTalk => dingtalk_installed_path(),
    }
}

// 只跟踪“添加账号”明确启动的进程。单实例转交给旧进程时，不按平台猜测账号。
pub struct Launch {
    pub label: &'static str,
    pub kind: Kind,
    pub pid: u32,
    pub start_time: Option<u64>,
    pub requested: Instant,
}

impl Launch {
    pub fn target(&self, fresh: &[Client]) -> Option<u64> {
        let stamp = self.start_time?;
        let mut candidates = fresh.iter().filter(|c| {
            c.kind == self.kind && c.pid == self.pid && c.start_time == stamp
        });
        let id = candidates.next()?.id;
        candidates.next().is_none().then_some(id)
    }
}

pub unsafe fn launch(host: HWND, kind: Kind) -> io::Result<Option<Launch>> {
    let mut path = installed_path(kind);
    if path.is_none() {
        let mut buf = [0u16; 1024];
        let filter = wide(match kind {
            Kind::WeChat => "微信主程序\0Weixin.exe;WeChat.exe\0",
            Kind::Qq => "QQ 主程序\0QQ.exe\0",
            Kind::Feishu => {
                "飞书系主程序\0Rwork3.0.exe;Rwork.exe;Feishu.exe;Lark.exe\0"
            }
            Kind::DingTalk => "钉钉主程序\0DingTalk.exe\0",
        });
        let title = wide(&format!("选择{}安装目录中的主程序", kind.add_label()));
        let mut ofn = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: host,
            lpstrFilter: filter.as_ptr(),
            lpstrFile: buf.as_mut_ptr(),
            nMaxFile: buf.len() as u32,
            lpstrTitle: title.as_ptr(),
            Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };
        if GetOpenFileNameW(&mut ofn) == 0 {
            return Ok(None);
        }
        let len = buf.iter().position(|&x| x == 0).unwrap_or(buf.len());
        path = Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
    }
    let path = path.unwrap();
    if !path.is_absolute() || !kind.matches_path(&path) {
        return Err(io::Error::other(match kind {
            Kind::WeChat => "请选择 Weixin.exe 或 WeChat.exe",
            Kind::Qq => "请选择 QQ.exe",
            Kind::Feishu => "请选择 Rwork3.0.exe、Feishu.exe 或 Lark.exe",
            Kind::DingTalk => "请选择 DingTalk.exe",
        }));
    }
    let label = kind.label_for_path(&path);
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let child = spawn_client_path(kind, &path)?;
    let mut creation = FILETIME::default();
    let ok = GetProcessTimes(
        child.as_raw_handle(),
        &mut creation,
        &mut FILETIME::default(),
        &mut FILETIME::default(),
        &mut FILETIME::default(),
    );
    let start_time = (ok != 0).then_some(
        ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64
    );
    Ok(Some(Launch { label, kind, pid: child.id(), start_time, requested: Instant::now() }))
}

// 润工作等 Chromium 类客户端带此参数启动后会开放辅助功能树，
// FocusWindow 才能在后台（托盘、屏幕外）经 MSAA 读取「未读」角标，无需截图或 PrintWindow。
pub const FEISHU_ACCESSIBILITY_SWITCH: &str = "--force-renderer-accessibility";

fn spawn_client_path(kind: Kind, path: &Path) -> io::Result<std::process::Child> {
    let mut command = std::process::Command::new(path);
    command.current_dir(path.parent().unwrap_or_else(|| Path::new(".")));
    if kind == Kind::Feishu {
        command.arg(FEISHU_ACCESSIBILITY_SWITCH);
    }
    command.spawn()
}

pub struct ScenarioLaunchResult {
    pub summary: String,
    pub ok: bool,
}

// 场景批量启动：始终使用已安装路径，缺失的平台跳过并在结果里说明，不弹出阻塞式文件选择框。
// 微信/QQ/钉钉按场景数量多次启动；飞书系只尝试一次且优先润工作（单实例客户端）。
pub unsafe fn launch_scenario(host: HWND, scenario: &Scenario) -> ScenarioLaunchResult {
    let _ = host;
    let requested_feishu = scenario.feishu;
    let sc = scenario.normalized();
    let name = if sc.name.is_empty() { "未命名场景" } else { &sc.name };
    let mut started = Vec::new();
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    if requested_feishu > 1 {
        notes.push("润工作/飞书系为单实例客户端，场景中最多启动 1 个".to_owned());
    }

    for kind in [Kind::WeChat, Kind::Qq, Kind::Feishu, Kind::DingTalk] {
        let count = sc.count(kind);
        if count == 0 {
            continue;
        }
        let generic = kind.add_label();
        let Some(path) = installed_path(kind) else {
            let missing = match kind {
                Kind::WeChat => "未找到微信安装路径，已跳过",
                Kind::Qq => "未找到 QQ 安装路径，已跳过",
                Kind::Feishu => "未找到润工作/飞书/Lark 安装路径，已跳过",
                Kind::DingTalk => "未找到钉钉安装路径，已跳过",
            };
            notes.push(missing.to_owned());
            continue;
        };
        if !path.is_absolute() || !kind.matches_path(&path) {
            errors.push(format!("{generic}安装路径无效，已跳过"));
            continue;
        }
        let label = kind.label_for_path(&path);
        let mut launched = 0u32;
        for i in 0..count {
            if i > 0 {
                // 给微信/QQ 的原生多开互斥留出一点错峰时间。
                std::thread::sleep(Duration::from_millis(260));
            }
            match spawn_client_path(kind, &path) {
                Ok(_) => launched += 1,
                Err(e) => {
                    errors.push(format!("启动{label}失败：{e}"));
                    break;
                }
            }
        }
        if launched > 0 {
            started.push(if launched > 1 {
                format!("{label}×{launched}")
            } else {
                label.to_owned()
            });
        }
    }

    let mut summary = if started.is_empty() {
        if sc.total() == 0 {
            format!("场景「{name}」未配置要启动的客户端")
        } else {
            format!("场景「{name}」未启动任何客户端")
        }
    } else {
        format!("场景「{name}」已启动：{}", started.join("、"))
    };
    for note in &notes {
        summary.push_str("；");
        summary.push_str(note);
    }
    for err in &errors {
        summary.push_str("；");
        summary.push_str(err);
    }
    ScenarioLaunchResult {
        summary,
        ok: !started.is_empty() && errors.is_empty(),
    }
}

pub fn is_client_process_name(name: &str) -> bool {
    [
        "Weixin.exe",
        "WeChat.exe",
        "QQ.exe",
        "Rwork3.0.exe",
        "Rwork.exe",
        "Feishu.exe",
        "Lark.exe",
        "DingTalk.exe",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

#[derive(Default, Debug)]
pub struct CloseClientsReport {
    pub matched: usize,
    pub terminated: usize,
    pub remaining: Vec<(u32, String)>,
}

// 枚举并终止所有已安装客户端进程（含 Electron 多进程子进程与润工作启动器）。
// 仅按精确进程名匹配并排除 FocusWindow 自身 PID，不会触碰其它程序。
pub unsafe fn close_all_clients() -> CloseClientsReport {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    let mut report = CloseClientsReport::default();
    let me = std::process::id();
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return report;
    }
    let mut targets: Vec<(u32, String)> = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = Process32FirstW(snap, &mut entry) != 0;
    while ok {
        if entry.th32ProcessID != 0 && entry.th32ProcessID != me {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if is_client_process_name(&name) {
                targets.push((entry.th32ProcessID, name));
            }
        }
        ok = Process32NextW(snap, &mut entry) != 0;
    }
    CloseHandle(snap);
    report.matched = targets.len();

    for (pid, name) in targets {
        let mut handle = OpenProcess(
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if handle.is_null() {
            handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        }
        if handle.is_null() {
            // 进程在快照后已自行退出时 OpenProcess 返回 ERROR_INVALID_PARAMETER，不算失败。
            if GetLastError() != ERROR_INVALID_PARAMETER {
                report.remaining.push((pid, name));
            }
            continue;
        }
        if TerminateProcess(handle, 1) != 0 {
            // 稍等进程真正退出，避免残留子进程/文件锁；最多等待 800ms。
            let _ = WaitForSingleObject(handle, 800);
            report.terminated += 1;
        } else if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
            // 竞争窗口内已退出。
            report.terminated += 1;
        } else {
            report.remaining.push((pid, name));
        }
        CloseHandle(handle);
    }
    report
}

pub unsafe fn tray_set_version_v4(host: HWND) -> bool {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as _,
        hWnd: host,
        uID: TRAY_UID,
        Anonymous: NOTIFYICONDATAW_0 {
            uVersion: NOTIFYICON_VERSION_4,
        },
        ..Default::default()
    };
    Shell_NotifyIconW(NIM_SETVERSION, &mut data) != 0
}

pub unsafe fn tray_icon_rect(host: HWND) -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: host,
        uID: TRAY_UID,
        ..Default::default()
    };
    let mut rect = RECT::default();
    if Shell_NotifyIconGetRect(&id, &mut rect) == 0
        && rect.right > rect.left
        && rect.bottom > rect.top
    {
        Some(rect)
    } else {
        None
    }
}

pub unsafe fn tray_flags(use_custom_popup: bool, has_unread: bool) -> u32 {
    let base = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    // v4 有未读且启用自绘浮层时省略 NIF_SHOWTIP，避免与系统原生 Tooltip 双重叠加。
    if use_custom_popup && has_unread {
        base
    } else {
        base | NIF_SHOWTIP
    }
}

pub unsafe fn tray(
    host: HWND,
    op: u32,
    unread: &[ui::ItemView],
    icon: HICON,
    use_custom_popup: bool,
) -> bool {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as _,
        hWnd: host,
        uID: TRAY_UID,
        uFlags: tray_flags(use_custom_popup, !unread.is_empty()),
        uCallbackMessage: TRAY,
        hIcon: icon,
        ..Default::default()
    };
    let tip = format_tray_tip(unread);
    let units = truncate_utf16(&tip, data.szTip.len().saturating_sub(1));
    data.szTip[..units.len()].copy_from_slice(&units);
    Shell_NotifyIconW(op, &data) != 0
}

// NIM_ADD 成功后自动尝试升级到 NOTIFYICON_VERSION_4，失败时安全退回 v0。
pub unsafe fn tray_add(host: HWND, unread: &[ui::ItemView], icon: HICON) -> (bool, bool) {
    if !tray(host, NIM_ADD, unread, icon, false) {
        return (false, false);
    }
    let v4 = tray_set_version_v4(host);
    if v4 && !unread.is_empty() {
        let _ = tray(host, NIM_MODIFY, unread, icon, true);
    }
    (true, v4)
}

// 隔离桌面通常没有 Explorer。在交互桌面仅使用本测试的隐藏窗口验证托盘 API。
#[test]
fn tray_lifecycle() {
    unsafe {
        if FindWindowW(w!("Shell_TrayWnd"), null()).is_null() {
            return;
        }
        let w = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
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
        let mut pulse = notify::Pulse::new();
        let base = pulse.icon();
        let (added, v4) = tray_add(w, &[], base);
        let sample_unread = vec![ui::ItemView {
            id: 1,
            kind: Kind::WeChat,
            label: "微信",
            tint: ui::TONES[0],
            badge_mode: BadgeMode::Initial,
            avatar_path: None,
            account_avatar: None,
            pid: 1,
            name: "工作微信".into(),
            status: "微信 · 已接入".into(),
            badge_text: "工".into(),
            embedded: true,
            failed: None,
            needs_elevation: false,
            account_failure: None,
            unread: true,
            count: 3,
        }];
        if let Some(rect) = tray_icon_rect(w) {
            assert!(rect.right > rect.left && rect.bottom > rect.top);
        }
        pulse.sync(w, true);
        let blank = pulse.icon();
        let changed = added && tray(w, NIM_MODIFY, &sample_unread, blank, v4);
        pulse.tick();
        let normal = pulse.icon();
        pulse.sync(w, false);
        let removed = added && tray(w, NIM_DELETE, &[], base, false);
        DestroyWindow(w);
        assert!(!blank.is_null() && base != blank);
        assert_eq!(normal, base);
        assert!(
            added && v4 && changed && removed,
            "interactive Windows taskbar required"
        );
    }
}

pub unsafe fn menu(
    host: HWND,
    theme: usize,
    dark: bool,
    unread_items: &[ui::ItemView],
    anchor: Option<RECT>,
) {
    let mut rows = Vec::new();
    let shown_unread: Vec<&ui::ItemView> = unread_items.iter().take(MAX_UNREAD_MENU_ITEMS).collect();
    if anchor.is_none() {
        rows.push(ui::PopoverRow::Action {
            id: RESTORE_NORMAL,
            label: "恢复窗口",
            icon: ui::PopoverIcon::Restore,
            checked: false,
            toggle: None,
            danger: false,
        });
        if !shown_unread.is_empty() {
            rows.push(ui::PopoverRow::Divider);
            rows.push(ui::PopoverRow::Header("未读消息"));
            for (i, item) in shown_unread.iter().enumerate() {
                rows.push(ui::PopoverRow::UnreadAccount {
                    id: MENU_UNREAD_BASE + i,
                    kind: item.kind,
                    label: item.name.clone(),
                    badge: format_unread_badge(item.count),
                });
            }
        }
        rows.push(ui::PopoverRow::Divider);
    }
    rows.push(ui::PopoverRow::Header("颜色模式"));
    for (id, label, icon, checked) in [
        (SYSTEM, "跟随系统", ui::PopoverIcon::ThemeSystem, !matches!(theme, LIGHT | DARK)),
        (LIGHT, "浅色", ui::PopoverIcon::ThemeLight, theme == LIGHT),
        (DARK, "深色", ui::PopoverIcon::ThemeDark, theme == DARK),
    ] {
        rows.push(ui::PopoverRow::Action {
            id,
            label,
            icon,
            checked,
            toggle: None,
            danger: false,
        });
    }
    rows.push(ui::PopoverRow::Divider);
    rows.push(ui::PopoverRow::Action {
        id: AUTOSTART,
        label: "开机自动启动",
        icon: ui::PopoverIcon::None,
        checked: false,
        toggle: Some(autostart()),
        danger: false,
    });
    rows.push(ui::PopoverRow::Action {
        id: SCENARIOS,
        label: "场景启动…",
        icon: ui::PopoverIcon::Scenario,
        checked: false,
        toggle: None,
        danger: false,
    });
    rows.push(ui::PopoverRow::Divider);
    rows.push(ui::PopoverRow::Action {
        id: EXIT_CLOSE_CLIENTS,
        label: "关闭客户端并退出",
        icon: ui::PopoverIcon::Exit,
        checked: false,
        toggle: None,
        danger: true,
    });
    rows.push(ui::PopoverRow::Action {
        id: EXIT,
        label: "退出并恢复所有窗口",
        icon: ui::PopoverIcon::Exit,
        checked: false,
        toggle: None,
        danger: true,
    });
    if let Some(choice) = ui::show_popover(host, dark, "设置", rows, anchor) {
        if choice >= MENU_UNREAD_BASE {
            if let Some(item) = shown_unread.get(choice - MENU_UNREAD_BASE) {
                post_open_account(host, item.id);
            }
        } else {
            PostMessageW(host, WM_COMMAND, choice, 0);
        }
    }
}

const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
const DWMSBT_NONE: i32 = 1;
const DWMSBT_MAINWINDOW: i32 = 2; // Mica：Win11 标准主窗口材质，壁纸染色最轻微且已由 g2 实测消除 #75757A

pub fn glass_host_supported(
    dcomp_active: bool,
    dwm_enabled: bool,
    backdrop_hr: i32,
    extend_hr: i32,
) -> bool {
    dcomp_active && dwm_enabled && backdrop_hr == 0 && extend_hr == 0
}

pub unsafe fn dwm_composition_enabled() -> bool {
    use windows_sys::Win32::Graphics::Dwm::DwmIsCompositionEnabled;
    let mut enabled = 0i32;
    DwmIsCompositionEnabled(&mut enabled) == 0 && enabled != 0
}

pub unsafe fn disable_glass_host(w: HWND) {
    use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::Controls::MARGINS;
    if !dwm_composition_enabled() {
        return;
    }
    let zero = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 0,
        cyBottomHeight: 0,
    };
    let _ = DwmExtendFrameIntoClientArea(w, &zero);
    let _ = DwmSetWindowAttribute(
        w,
        DWMWA_SYSTEMBACKDROP_TYPE,
        (&DWMSBT_NONE as *const i32).cast(),
        4,
    );
}

pub unsafe fn title_style(w: HWND, dark: bool, enable_glass: bool) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::Controls::MARGINS;
    let v = dark as i32;
    DwmSetWindowAttribute(w, 20, (&v as *const i32).cast(), 4);
    let corner = 2i32; // DWMWCP_ROUND
    DwmSetWindowAttribute(w, 33, (&corner as *const i32).cast(), 4);
    // DWMWA_COLOR_NONE (0xFFFFFFFE)：关闭系统默认 1px 外边框，彻底杜绝深色模式白边。
    let border = 0xFFFF_FFFEu32;
    DwmSetWindowAttribute(w, 34, (&border as *const u32).cast(), 4);

    let dwm_enabled = dwm_composition_enabled();
    if enable_glass && dwm_enabled {
        // 先设 Mica(2)，仅在系统支持系统材质（Win11 22H2+）时扩展玻璃，避免 Win10/无 backdrop 透出桌面壁纸。
        let backdrop_hr = DwmSetWindowAttribute(
            w,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&DWMSBT_MAINWINDOW as *const i32).cast(),
            4,
        );
        let extend_hr = if backdrop_hr == 0 {
            let full = MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            };
            DwmExtendFrameIntoClientArea(w, &full)
        } else {
            -1
        };
        if glass_host_supported(true, true, backdrop_hr, extend_hr) {
            return true;
        }
    }
    disable_glass_host(w);
    false
}

pub unsafe fn pick_avatar_file(owner: HWND) -> Option<String> {
    let mut buf = [0u16; 1024];
    let filter = wide("图片文件 (*.png;*.jpg;*.jpeg;*.bmp;*.gif)\0*.png;*.jpg;*.jpeg;*.bmp;*.gif\0所有文件 (*.*)\0*.*\0");
    let title = wide("选择本地账号头像");
    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if GetOpenFileNameW(&mut ofn) == 0 {
        return None;
    }
    let len = buf.iter().position(|&x| x == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

pub unsafe fn rename(
    host: HWND,
    value: &str,
    display_name: &str,
    tone: usize,
    mode: BadgeMode,
    has_account_avatar: bool,
    avatar_path: Option<&str>,
    dark: bool,
) -> Option<ui::EditResult> {
    ui::show_edit_account(host, value, display_name, tone, mode, has_account_avatar, avatar_path, dark)
}

// =========================================================================
// 程序位置：把程序与配置移动到用户选择的文件夹
// =========================================================================

// 传统的文件夹选择框（comdlg32 风格，调用方无需初始化 COM）。
pub unsafe fn pick_folder(owner: HWND, title: &str) -> Option<String> {
    use windows_sys::Win32::UI::Shell::{
        BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
        SHGetPathFromIDListW,
    };
    let title_w = wide(title);
    let mut display = [0u16; 260];
    let mut info = BROWSEINFOW {
        hwndOwner: owner,
        pidlRoot: null_mut(),
        pszDisplayName: display.as_mut_ptr(),
        lpszTitle: title_w.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
        lpfn: None,
        lParam: 0,
        iImage: 0,
    };
    let pidl = SHBrowseForFolderW(&mut info);
    if pidl.is_null() {
        return None;
    }
    let mut path = [0u16; 1024];
    let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr()) != 0;
    windows_sys::Win32::System::Com::CoTaskMemFree(pidl.cast());
    ok.then(|| {
        let len = path.iter().position(|&x| x == 0).unwrap_or(path.len());
        String::from_utf16_lossy(&path[..len])
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    norm(a)
        .as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&norm(b).as_os_str().to_string_lossy())
}

fn current_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

// 校验程序的新位置：必须是已存在的可写文件夹（否则以后无法自动更新），且不是当前位置。
pub fn validate_move_target(dir: &Path) -> Result<PathBuf, String> {
    let dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cur| cur.join(dir))
            .map_err(|e| format!("无法解析所选路径：{e}"))?
    };
    if !dir.is_dir() {
        return Err("所选位置不是已有的文件夹".to_owned());
    }
    if let Some(cur) = current_exe().and_then(|e| e.parent().map(Path::to_path_buf)) {
        if same_path(&cur, &dir) {
            return Err("程序已经在这个位置了".to_owned());
        }
    }
    let cur = std::env::current_exe().map_err(|e| e.to_string())?;
    let name = cur.file_name().ok_or("无法确定程序文件名")?;
    check_move_files(&dir.join(name)).map_err(|e| e.to_string())?;
    updater::check_dir_writable(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

// 新位置在临时目录下时提示：系统清理临时文件可能把程序和配置一起删掉。
pub fn move_target_is_temp(dir: &Path) -> bool {
    let text = dir.to_string_lossy().to_ascii_lowercase();
    std::env::var_os("TEMP")
        .or_else(|| std::env::var_os("TMP"))
        .is_some_and(|t| {
            let root = t.to_string_lossy().to_ascii_lowercase();
            let root = root.trim_end_matches('\\');
            !root.is_empty() && text.starts_with(root)
        })
}

// 把程序与配置复制到新位置（保留原文件名），返回新位置的程序路径。
pub fn stage_move_to(dir: &Path, cur_exe: &Path) -> io::Result<PathBuf> {
    stage_move_as(dir, cur_exe, None)
}

// 同上，但可以指定新的程序文件名（由旧文件名启动新版时自动改名为 Focus-IM.exe）。
pub fn stage_move_as(dir: &Path, cur_exe: &Path, new_name: Option<&std::ffi::OsStr>) -> io::Result<PathBuf> {
    let name = new_name
        .map(std::ffi::OsString::from)
        .or_else(|| cur_exe.file_name().map(ToOwned::to_owned))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "无法确定程序文件名"))?;
    let new_exe = dir.join(name);
    check_move_files(&new_exe)?;
    let config = cur_exe.with_extension("json");
    let has_config = config.try_exists()?;
    if has_config {
        copy_new(&config, &new_exe.with_extension("json"))?;
    }
    if let Err(e) = copy_new(cur_exe, &new_exe) {
        if has_config {
            remove_matching_copy(&new_exe.with_extension("json"), &config);
        }
        return Err(e);
    }
    Ok(new_exe)
}

fn check_move_files(exe: &Path) -> io::Result<()> {
    for file in [
        exe.to_owned(),
        updater::old_exe_path(exe),
        exe.with_extension("json"),
        exe.with_extension("json.bak"),
    ] {
        if file.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("目标位置已有 {}，请选择其他文件夹", file.display()),
            ));
        }
    }
    Ok(())
}

fn copy_new(src: &Path, dest: &Path) -> io::Result<()> {
    let mut input = fs::File::open(src)?;
    let expected = input.metadata()?.len();
    // 校验目录后仍可能出现同名文件，最终以独占创建为准。
    let mut output = fs::File::create_new(dest)?;
    let result = io::copy(&mut input, &mut output).and_then(|n| {
        if n != expected {
            return Err(io::Error::other("文件复制不完整"));
        }
        output.sync_all()
    });
    drop(output);
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

fn matching_copy(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let compare = || -> io::Result<bool> {
        let mut left = fs::File::open(a)?;
        let mut right = fs::File::open(b)?;
        let mut remaining = left.metadata()?.len();
        if remaining != right.metadata()?.len() {
            return Ok(false);
        }
        let (mut x, mut y) = ([0u8; 16384], [0u8; 16384]);
        while remaining != 0 {
            let n = remaining.min(x.len() as u64) as usize;
            left.read_exact(&mut x[..n])?;
            right.read_exact(&mut y[..n])?;
            if x[..n] != y[..n] {
                return Ok(false);
            }
            remaining -= n as u64;
        }
        Ok(true)
    };
    !same_path(a, b) && compare().unwrap_or(false)
}

fn remove_matching_copy(path: &Path, other: &Path) {
    if matching_copy(path, other) {
        let _ = fs::remove_file(path);
    }
}

// 启动失败只撤销本次创建且内容仍相同的文件。
pub fn cancel_staged_move(new: &Path, old: &Path) {
    remove_matching_copy(new, old);
    remove_matching_copy(&new.with_extension("json"), &old.with_extension("json"));
}

fn verified_move(old: &Path, new: &Path) -> bool {
    let renamed = legacy_exe_rename_needed(old)
        && new.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(APP_EXE_NAME))
        && old.parent() == new.parent();
    let old_json = old.with_extension("json");
    let new_json = new.with_extension("json");
    old.is_absolute()
        && old.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        && (old.file_name() == new.file_name() || renamed)
        && matching_copy(old, new)
        && (matches!(old_json.try_exists(), Ok(false)) || matching_copy(&old_json, &new_json))
}

// 新宿主创建成功后才移交启动项。路径或文件内容有变化时保留原件。
pub unsafe fn finish_move(old: &Path, new: &Path) {
    if !verified_move(old, new) {
        return;
    }
    let needs_update = [APP, LEGACY_APP].iter().any(|&name| {
        string_value(HKEY_CURRENT_USER, RUN, name)
            .as_deref()
            .and_then(startup_command_path)
            .is_some_and(|p| same_path(Path::new(p), old))
    });
    if needs_update && !retarget_autostart(old, new) {
        return;
    }
    if fs::remove_file(old).is_ok() {
        remove_matching_copy(&old.with_extension("json"), &new.with_extension("json"));
    }
}

// 开机自启指向旧位置时改为新位置；其它情况不动启动项。
// 同时把旧版的启动项（值名 FocusWindow）迁移到新的值名。
pub unsafe fn retarget_autostart(old_exe: &Path, new_exe: &Path) -> bool {
    let points_to = |command: Option<String>| {
        command
            .as_deref()
            .and_then(startup_command_path)
            .is_some_and(|p| same_path(Path::new(p), old_exe))
    };
    let legacy_points = points_to(string_value(HKEY_CURRENT_USER, RUN, LEGACY_APP));
    let current = string_value(HKEY_CURRENT_USER, RUN, APP);
    if !points_to(current.clone()) && (!legacy_points || current.is_some()) {
        return false;
    }
    if write_startup_command(&startup_command_for(new_exe)) != 0 {
        return false;
    }
    if legacy_points {
        RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, LEGACY_APP);
    }
    true
}

// 开机自启仍指向旧文件名（focus.exe / FocusWindow.exe，无论旧文件是否还在）
// 或旧值名（FocusWindow）时改为当前文件；其它情况不动启动项。
pub unsafe fn migrate_legacy_autostart() -> bool {
    let Ok(cur_exe) = std::env::current_exe() else {
        return false;
    };
    migrate_autostart_for(&cur_exe)
}

pub unsafe fn migrate_autostart_for(cur_exe: &Path) -> bool {
    let Some(dir) = cur_exe.parent() else {
        return false;
    };
    // 已经指向当前文件：不重复写注册表。
    if string_value(HKEY_CURRENT_USER, RUN, APP)
        .is_some_and(|cmd| cmd.eq_ignore_ascii_case(&startup_command_for(cur_exe)))
    {
        return false;
    }
    // 旧值名 FocusWindow 仍指向当前文件：迁移到值名 Focus-IM。
    if retarget_autostart(cur_exe, cur_exe) {
        return true;
    }
    // 同目录下旧文件名的启动项：改为当前文件。
    for legacy in LEGACY_EXE_NAMES {
        if retarget_autostart(&dir.join(legacy), cur_exe) {
            return true;
        }
    }
    false
}

pub enum DeferredMove {
    NotNeeded,
    Moved,
    Failed(String),
}

// 启动时处理设置里“下次重启生效”的程序位置：把程序与配置复制过去，由新位置的程序接管。
pub fn apply_pending_move(settings: &mut Settings, startup: bool) -> DeferredMove {
    let Some(target) = settings.pending_move.clone() else {
        return DeferredMove::NotNeeded;
    };
    let Ok(cur_exe) = std::env::current_exe() else {
        return DeferredMove::NotNeeded;
    };
    // 已到达目标位置：清掉标记即可。
    let arrived = Path::new(&target)
        .canonicalize()
        .ok()
        .zip(cur_exe.parent().and_then(|p| p.canonicalize().ok()))
        .is_some_and(|(a, b)| {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        });
    settings.pending_move = None;
    if let Err(e) = settings.save() {
        return DeferredMove::Failed(format!("无法保存配置，已取消移动：{e}"));
    }
    if arrived {
        return DeferredMove::NotNeeded;
    }
    let dir = match validate_move_target(Path::new(&target)) {
        Ok(dir) => dir,
        Err(msg) => return DeferredMove::Failed(format!("已取消原定的移动：{msg}")),
    };
    let new_exe = match stage_move_to(&dir, &cur_exe) {
        Ok(path) => path,
        Err(e) => return DeferredMove::Failed(format!("无法把程序复制到新位置：{e}")),
    };
    match updater::launch_moved_exe(&new_exe, std::process::id(), &cur_exe, startup, &[]) {
        Ok(()) => DeferredMove::Moved,
        Err(e) => {
            cancel_staged_move(&new_exe, &cur_exe);
            DeferredMove::Failed(format!("无法从新位置启动程序：{e}"))
        }
    }
}

#[test]
fn account_notes_persist_across_offline_and_restart() {
    let make = |kind: client::Kind, key: &str, account: Option<&str>, note: &str| client::Client {
        id: client::next_client_id(),
        generation: client::next_generation(),
        kind,
        label: kind.label(),
        hwnd: null_mut(),
        pid: 1,
        start_time: 1,
        key: key.into(),
        account: account.map(str::to_string),
        account_aliases: Vec::new(),
        account_probes: 0,
        account_attempt: 0,
        account_failure: None,
        account_failure_at: None,
        number: 1,
        note: note.into(),
        tone: None,
        badge_mode: BadgeMode::Account,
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
    };
    let mut s = Settings::default();
    let wx = make(
        client::Kind::WeChat,
        "100-aaa",
        Some("wechat:account:Alice"),
        "小绿",
    );
    let qq = make(
        client::Kind::Qq,
        "200-bbb-0x1",
        Some("qq:account:Alice"),
        "小企鹅",
    );
    s.set_note(&wx, &wx.note);
    s.set_note(&qq, &qq.note);
    s.remember(&[wx, qq]);

    // QQ 关闭离线后，仅对在线微信调用 remember 绝不能擦除 QQ 的账号备注与顺序。
    let wx_online = make(
        client::Kind::WeChat,
        "100-aaa",
        Some("wechat:account:Alice"),
        "小绿",
    );
    s.remember(&[wx_online]);
    assert_eq!(
        s.notes.get("qq:account:Alice").map(String::as_str),
        Some("小企鹅")
    );
    assert!(s.order.iter().any(|(k, _)| k == "qq:account:Alice"));

    // QQ 重登产生全新 PID/HWND，仅靠账号键即可恢复上次备注且不与同名微信串号。
    let qq_relogged = make(
        client::Kind::Qq,
        "999-zzz-0x99",
        Some("qq:account:Alice"),
        "",
    );
    let wx_relogged = make(
        client::Kind::WeChat,
        "888-yyy",
        Some("wechat:account:Alice"),
        "",
    );
    assert_eq!(s.note_for(&qq_relogged).as_deref(), Some("小企鹅"));
    assert_eq!(s.note_for(&wx_relogged).as_deref(), Some("小绿"));
    assert!(s.rank(&wx_relogged) < s.rank(&qq_relogged));

    // 用户主动清空备注后移除该账号的持久化记忆。
    s.set_note(&qq_relogged, "");
    s.remember(&[wx_relogged, qq_relogged]);
    let qq_again = make(
        client::Kind::Qq,
        "777-xxx-0x77",
        Some("qq:account:Alice"),
        "",
    );
    assert_eq!(s.note_for(&qq_again), None);
}

#[test]
fn legacy_feishu_account_aliases_migrate_to_brand_key() {
    let client = |account: Option<&str>, aliases: Vec<&str>, note: &str| client::Client {
        id: client::next_client_id(),
        generation: client::next_generation(),
        kind: client::Kind::Feishu,
        label: "\u{6da6}\u{5de5}\u{4f5c}",
        hwnd: null_mut(),
        pid: 1,
        start_time: 1,
        key: "300-ccc".into(),
        account: account.map(str::to_string),
        account_aliases: aliases.into_iter().map(str::to_owned).collect(),
        account_probes: 0,
        account_attempt: 0,
        account_failure: None,
        account_failure_at: None,
        number: 1,
        note: note.into(),
        tone: None,
        badge_mode: BadgeMode::Account,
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
    };
    let mut s = Settings::default();
    let legacy_name = "feishu:account:\u{5218}\u{4fca}\u{6770}";
    let legacy_id = "feishu:account:user_123";
    let brand_key = "rwork:account:user_123";
    s.notes.insert(legacy_name.to_owned(), "旧备注".into());
    s.profiles.insert(
        legacy_id.to_owned(),
        AccountProfile {
            tone: Some(3),
            show_name: true,
            mode: Some(BadgeMode::Initial),
            avatar_path: Some("a.png".into()),
        },
    );
    s.order.push(("wechat:account:Someone".into(), String::new()));
    s.order.push((legacy_name.to_owned(), "旧备注".into()));

    // 账号刚识别、尚未迁移时仍能通过旧键读到备注、头像标识与排序。
    let before = client(
        Some(brand_key),
        vec![legacy_id, legacy_name],
        "",
    );
    assert_eq!(s.note_for(&before).as_deref(), Some("旧备注"));
    assert_eq!(s.profile_for(&before).map(|p| p.tone), Some(Some(3)));
    assert_eq!(s.rank(&before), 1);
    assert!(s.migrate_account_aliases(&before));
    assert!(!s.migrate_account_aliases(&before));
    assert!(!s.notes.contains_key(legacy_name));
    assert!(!s.profiles.contains_key(legacy_id));
    assert_eq!(s.notes.get(brand_key).map(String::as_str), Some("旧备注"));
    assert_eq!(s.profiles.get(brand_key).and_then(|p| p.tone), Some(3));
    assert_eq!(s.order[1].0, brand_key);
    assert_eq!(s.order[1].1, "旧备注");

    // 迁移后按新键记住备注与顺序，旧键不再重复保留。
    let after = client(Some(brand_key), vec![legacy_id, legacy_name], "旧备注");
    s.remember(&[after]);
    assert_eq!(s.order.iter().filter(|(k, _)| k == brand_key).count(), 1);
    assert!(!s.order.iter().any(|(k, _)| k == legacy_name));
    let renamed = client(Some(brand_key), vec![legacy_name], "");
    assert_eq!(s.note_for(&renamed).as_deref(), Some("旧备注"));
}

#[test]
fn legacy_settings_json_preserves_long_notes_and_falls_back_unknown_theme() {
    let raw = r#"{
        "theme": 999,
        "collapsed": true,
        "window": [100, 80, 1260, 850],
        "maximized": false,
        "order": [["wechat:account:Legacy", "这是一个超过十六个字符的旧版超长备注名称"]],
        "notes": {"wechat:account:Legacy": "这是一个超过十六个字符的旧版超长备注名称"}
    }"#;
    let parsed: Settings = serde_json::from_str(raw).unwrap();
    assert!(parsed.collapsed);
    assert!(parsed.auto_check_update);
    assert!(Settings::default().auto_check_update);
    assert_eq!(parsed.window, Some([100, 80, 1260, 850]));
    assert!(!matches!(parsed.theme, LIGHT | DARK));
    assert_eq!(
        parsed.notes.get("wechat:account:Legacy").map(String::as_str),
        Some("这是一个超过十六个字符的旧版超长备注名称")
    );
    let disabled: Settings = serde_json::from_str(r#"{"auto_check_update": false}"#).unwrap();
    assert!(!disabled.auto_check_update);
}

#[test]
fn auto_attach_enabled_defaults_true_and_respects_explicit_false() {
    let mut s = Settings::default();
    assert_eq!(s.auto_attach_authorized, None);
    assert!(s.auto_attach_enabled());

    s.auto_attach_authorized = Some(true);
    assert!(s.auto_attach_enabled());

    s.auto_attach_authorized = Some(false);
    assert!(!s.auto_attach_enabled());

    let legacy: Settings = serde_json::from_str(r#"{"theme": 206}"#).unwrap();
    assert_eq!(legacy.auto_attach_authorized, None);
    assert!(legacy.auto_attach_enabled());

    let enabled: Settings =
        serde_json::from_str(r#"{"auto_attach_authorized": true}"#).unwrap();
    assert!(enabled.auto_attach_enabled());

    let disabled: Settings =
        serde_json::from_str(r#"{"auto_attach_authorized": false}"#).unwrap();
    assert!(!disabled.auto_attach_enabled());
}

#[test]
fn unread_ranking_badges_and_tray_tip_utf16_truncation() {
    let mk = |id: u64, kind: Kind, name: &str, embedded: bool, unread: bool, count: u32| ui::ItemView {
        id,
        kind,
        label: kind.label(),
        tint: ui::TONES[0],
        badge_mode: BadgeMode::Initial,
        avatar_path: None,
        account_avatar: None,
        pid: 1,
        name: name.into(),
        status: String::new(),
        badge_text: "A".into(),
        embedded,
        failed: None,
        needs_elevation: false,
        account_failure: None,
        unread,
        count,
    };
    let ranked = rank_unread_items(vec![
        mk(10, Kind::WeChat, "未知号", true, true, 0),
        mk(11, Kind::Qq, "高未读QQ", true, true, 120),
        mk(12, Kind::WeChat, "未接入", false, true, 99),
        mk(13, Kind::WeChat, "同数先", true, true, 5),
        mk(14, Kind::Qq, "同数后", true, true, 5),
        mk(15, Kind::WeChat, "已读号", true, false, 0),
        mk(16, Kind::Qq, "另一未知号", true, true, 0),
    ]);
    let ids: Vec<u64> = ranked.iter().map(|i| i.id).collect();
    assert_eq!(ids, vec![11, 13, 14, 10, 16]);
    assert_eq!(format_unread_badge(0), "新消息");
    assert_eq!(format_unread_badge(1), "1");
    assert_eq!(format_unread_badge(99), "99");
    assert_eq!(format_unread_badge(100), "99+");

    assert_eq!(format_tray_tip(&[]), "Focus-IM");
    let tip = format_tray_tip(&ranked[..2]);
    assert!(tip.contains("高未读QQ：99+"));
    assert!(tip.contains("同数先：5"));
    assert!(format_tray_tip(&ranked[3..4]).contains("未知号：新消息"));

    // UTF-16 127 单元安全截断：代理对 emoji（占 2 UTF-16 单元）落在边界时绝不被劈开。
    let mut s = "a".repeat(125);
    s.push('🔥'); // 125 + 2 = 127 单元：恰好放得下，不截断
    let exact = truncate_utf16(&s, 127);
    assert_eq!(exact.len(), 127);
    assert_eq!(String::from_utf16(&exact).unwrap(), s);

    s.push('!'); // 128 单元：触发截断，留 1 单元给 '…'，剩余 126 单元中 '🔥' 占 125..127 超出 126，必须整字丢弃
    let cut = truncate_utf16(&s, 127);
    assert!(cut.len() <= 127);
    let decoded = String::from_utf16(&cut).expect("must not split UTF-16 surrogate pair");
    assert!(decoded.ends_with('…'));
    assert!(!decoded.contains('🔥'));
    assert_eq!(cut.len(), 126); // 125 个 'a' + 1 个 '…'

    // 大量超长账号名汇总也不超过 127 UTF-16 单元且合法 UTF-16。
    let many: Vec<ui::ItemView> = (0..20)
        .map(|i| mk(i, Kind::WeChat, &format!("🔥长备注账号名称{i}"), true, true, i as u32))
        .collect();
    let long_tip = format_tray_tip(&many);
    let u16_tip = truncate_utf16(&long_tip, 127);
    assert!(u16_tip.len() <= 127);
    assert!(String::from_utf16(&u16_tip).is_ok());
}

#[test]
fn tray_callback_parsing_flags_and_client_id_roundtrip() {
    let make_v4_lp = |msg: u32, uid: u32| (((uid as usize) << 16) | (msg as usize)) as isize;
    let make_v4_wp = |x: i16, y: i16| ((x as u16) as usize) | (((y as u16) as usize) << 16);

    // v4 解析：左键、键盘选中、右键、弹窗开/关（含负坐标多屏）、忽略其他 uID
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(1800, 1050), make_v4_lp(WM_LBUTTONUP, TRAY_UID)),
        TrayEvent::Select {
            from_nin_select: false
        }
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(1800, 1050), make_v4_lp(WM_LBUTTONDBLCLK, TRAY_UID)),
        TrayEvent::DoubleClick
    );
    assert_eq!(
        parse_tray_callback(false, TRAY_UID as usize, WM_LBUTTONDBLCLK as isize),
        TrayEvent::DoubleClick
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(1800, 1050), make_v4_lp(NIN_SELECT, TRAY_UID)),
        TrayEvent::Select {
            from_nin_select: true
        }
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(1800, 1050), make_v4_lp(NIN_KEYSELECT, TRAY_UID)),
        TrayEvent::Select {
            from_nin_select: false
        }
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(1800, 1050), make_v4_lp(WM_RBUTTONUP, TRAY_UID)),
        TrayEvent::ContextMenu
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(1800, 1050), make_v4_lp(WM_CONTEXTMENU, TRAY_UID)),
        TrayEvent::ContextMenu
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(-240, 1040), make_v4_lp(NIN_POPUPOPEN, TRAY_UID)),
        TrayEvent::PopupOpen(Some((-240, 1040)))
    );
    assert_eq!(
        parse_tray_callback(true, 0, make_v4_lp(NIN_POPUPCLOSE, TRAY_UID)),
        TrayEvent::PopupClose
    );
    assert_eq!(
        parse_tray_callback(true, make_v4_wp(100, 100), make_v4_lp(NIN_POPUPOPEN, 99)),
        TrayEvent::Ignore
    );
    // v4 模式下兼容旧式 v0 回调（HIWORD(lp) == 0 && wp == TRAY_UID）
    assert_eq!(
        parse_tray_callback(true, TRAY_UID as usize, WM_LBUTTONUP as isize),
        TrayEvent::Select {
            from_nin_select: false
        }
    );

    // v0 解析
    assert_eq!(
        parse_tray_callback(false, TRAY_UID as usize, WM_LBUTTONUP as isize),
        TrayEvent::Select {
            from_nin_select: false
        }
    );
    assert_eq!(
        parse_tray_callback(false, TRAY_UID as usize, WM_RBUTTONUP as isize),
        TrayEvent::ContextMenu
    );
    assert_eq!(
        parse_tray_callback(false, 2, WM_LBUTTONUP as isize),
        TrayEvent::Ignore
    );

    // NIF_SHOWTIP 防双弹窗重叠
    unsafe {
        assert_eq!(tray_flags(true, true) & NIF_SHOWTIP, 0);
        assert_ne!(tray_flags(true, false) & NIF_SHOWTIP, 0);
        assert_ne!(tray_flags(false, true) & NIF_SHOWTIP, 0);
        assert_ne!(tray_flags(false, false) & NIF_SHOWTIP, 0);
    }

    // 稳定 u64 client.id 编解码往返
    for id in [0u64, 1, 0x0000_0001_0000_0002, 0xDEAD_BEEF_CAFE_BABE, u64::MAX] {
        let (wp, lp) = encode_client_id(id);
        assert_eq!(decode_client_id(wp, lp), id);
    }
}

#[test]
fn glass_host_enable_and_fallback_contracts() {
    assert!(glass_host_supported(true, true, 0, 0));
    assert!(!glass_host_supported(false, true, 0, 0));
    assert!(!glass_host_supported(true, false, 0, 0));
    assert!(!glass_host_supported(true, true, -2147024809, 0)); // E_INVALIDARG (Win10)
    assert!(!glass_host_supported(true, true, 0, -2147467259)); // E_FAIL

    unsafe {
        let tmp = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("GlassHostProbe"),
            WS_POPUP,
            0,
            0,
            320,
            240,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!tmp.is_null());
        // 关闭玻璃时无论系统版本均返回 false
        assert!(!title_style(tmp, false, false));
        let enabled = title_style(tmp, false, true);
        if enabled {
            // 启用成功后 DWMWA_SYSTEMBACKDROP_TYPE(38) 必须为 Mica(2)，且切换深色保持生效
            let mut backdrop = 0i32;
            let hr = windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                tmp,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&mut backdrop as *mut i32).cast(),
                4,
            );
            assert_eq!(hr, 0);
            assert_eq!(backdrop, DWMSBT_MAINWINDOW);
            assert!(title_style(tmp, true, true));
            disable_glass_host(tmp);
            let _ = windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                tmp,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&mut backdrop as *mut i32).cast(),
                4,
            );
            assert_eq!(backdrop, DWMSBT_NONE);
            println!("PASS: glass host Mica(2) enabled and cleanly disabled on DWM desktop");
        } else {
            println!("PASS: glass host gracefully fell back (non-DWM or pre-Win11-22H2)");
        }
        DestroyWindow(tmp);
    }
}

#[test]
fn startup_command_path_parsing_contract() {
    assert_eq!(
        startup_command_path("\"C:\\Apps\\Focus-IM.exe\" --startup"),
        Some("C:\\Apps\\Focus-IM.exe")
    );
    assert_eq!(startup_command_path("Focus-IM.exe --startup"), Some("Focus-IM.exe"));
    assert_eq!(startup_command_path(""), None);
    assert_eq!(startup_command_path("\"C:\\unterminated"), None);
    assert!(!startup_command_target_exists(
        "\"C:\\definitely-missing-focus-window\\Focus-IM.exe\" --startup"
    ));
    assert!(startup_command_target_exists(&format!(
        "\"{}\" --startup",
        std::env::current_exe().unwrap().display()
    )));
}

#[test]
fn scenario_normalization_and_defaults_contract() {
    let mut sc = Scenario {
        name: "  办公  ".to_owned(),
        wechat: 99,
        qq: 2,
        feishu: 3,
        dingtalk: 5,
    };
    let normalized = sc.normalized();
    assert_eq!(normalized.name, "办公");
    assert_eq!(normalized.wechat, SCENARIO_MAX_COUNT);
    assert_eq!(normalized.qq, 2);
    assert_eq!(normalized.feishu, 1);
    assert_eq!(normalized.dingtalk, 5);
    assert_eq!(normalized.total(), SCENARIO_MAX_COUNT + 2 + 1 + 5);
    assert_eq!(normalized.summary(), "微信 5 · QQ 2 · 润工作 1 · 钉钉 5");

    sc.set_count(Kind::Feishu, 4);
    assert_eq!(sc.feishu, 1);
    sc.set_count(Kind::Feishu, 0);
    assert_eq!(sc.feishu, 0);
    assert_eq!(
        Scenario::default().summary(),
        "未选择要启动的客户端"
    );

    let defaults = Settings::default().scenarios();
    assert!(!defaults.is_empty());
    for item in &defaults {
        assert!(item.feishu <= 1);
        assert!(item.total() > 0);
    }
}

#[test]
fn settings_scenarios_backward_compatible_and_round_trip() {
    // 旧版配置没有 scenarios 字段：容器级 serde(default) 应补入默认场景。
    let legacy = r#"{"theme":1,"collapsed":true,"window":null,"maximized":false,"order":[],"notes":{},"profiles":{}}"#;
    let parsed: Settings = serde_json::from_str(legacy).expect("legacy settings");
    assert_eq!(parsed.theme, 1);
    assert!(parsed.collapsed);
    assert!(!parsed.scenarios().is_empty());

    // 用户主动清空场景列表时应保留为空，而不是重启后被默认值覆盖。
    let mut cleared = Settings::default();
    cleared.scenarios = Some(Vec::new());
    let json = serde_json::to_string(&cleared).unwrap();
    let round: Settings = serde_json::from_str(&json).unwrap();
    assert!(round.scenarios().is_empty());

    // 新增与编辑后的场景可完整往返，且保存时飞书系数量收敛到 1。
    let mut edited = Settings::default();
    edited.scenarios_mut().push(Scenario {
        name: "多开".to_owned(),
        wechat: 3,
        qq: 2,
        feishu: 5,
        dingtalk: 1,
    });
    let json = serde_json::to_string(&edited).unwrap();
    let round: Settings = serde_json::from_str(&json).unwrap();
    let last = round.scenarios().pop().unwrap();
    assert_eq!(last.name, "多开");
    assert_eq!((last.wechat, last.qq, last.feishu, last.dingtalk), (3, 2, 1, 1));
}

#[test]
fn corrupt_config_is_preserved_and_recovered_from_backup() {
    let dir = std::env::temp_dir().join(format!("focuswindow-cfg-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Focus-IM.json");
    let names = || -> Vec<String> {
        fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect()
    };
    let mut first = Settings::default();
    first.theme = 7;
    first.pending_move = Some("old request".to_owned());
    first.save_to(&path).unwrap();
    let mut second = Settings::default();
    second.theme = 9;
    second.save_to(&path).unwrap();
    // 日常保存不留副本；升级时即使内容未变也要有最新快照。
    assert_eq!(names(), ["Focus-IM.json"]);
    first.save_for_update_at(&path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), fs::read(path.with_extension("json.bak")).unwrap());
    second.save_to(&path).unwrap();
    let bak = Settings::decode(&fs::read(dir.join("Focus-IM.json.bak")).unwrap()).unwrap();
    assert_eq!(bak.theme, 7);
    assert!(matches!(
        Settings::load_from(&path),
        LoadOutcome::Loaded(ref s) if s.theme == 9
    ));

    // 配置损坏：原文件被改名保留，并从 .bak 恢复上一版内容。
    fs::write(&path, b"{ this is not json").unwrap();
    let LoadOutcome::Notice(settings, notice) = Settings::load_from(&path) else {
        panic!("expected a notice for corrupt config");
    };
    assert_eq!(settings.theme, 7);
    assert!(notice.contains("备份"), "{notice}");
    assert!(settings.pending_move.is_none());
    assert!(matches!(
        Settings::load_from(&path),
        LoadOutcome::Loaded(ref s) if s.theme == 7 && s.pending_move.is_none()
    ));
    let saved = fs::read(dir.join("Focus-IM.json.bak")).unwrap();
    assert_eq!(Settings::decode(&saved).unwrap().theme, 7);
    fs::write(&path, b"invalid").unwrap();
    assert_eq!(second.save_to(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&path).unwrap(), b"invalid");
    assert_eq!(fs::read(dir.join("Focus-IM.json.bak")).unwrap(), saved);
    assert_eq!(names().iter().filter(|n| n.contains("corrupt")).count(), 1);

    // 没有可用备份时退回默认设置，同样保留损坏文件而不是覆盖它。
    let _ = fs::remove_file(dir.join("Focus-IM.json.bak"));
    fs::write(&path, b"still not json").unwrap();
    let LoadOutcome::Notice(settings, notice) = Settings::load_from(&path) else {
        panic!("expected a notice for corrupt config");
    };
    assert_eq!(settings.theme, 0);
    assert!(notice.contains("默认设置"), "{notice}");
    assert_eq!(names().iter().filter(|n| n.contains("corrupt")).count(), 2);

    // 首次运行没有配置文件时静默使用默认值，首次保存不产生备份。
    let fresh = dir.join("fresh").join("Focus-IM.json");
    fs::create_dir_all(fresh.parent().unwrap()).unwrap();
    assert!(matches!(Settings::load_from(&fresh), LoadOutcome::Loaded(_)));
    Settings::default().save_to(&fresh).unwrap();
    assert!(!fresh.with_extension("json.bak").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn only_validated_startup_cleans_a_recognized_update_backup() {
    let dir = std::env::temp_dir().join(format!("focus-backup-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("Focus-IM.json");
    let bak = path.with_extension("json.bak");
    let unrelated = dir.join("other.json.bak");
    fs::write(&unrelated, b"untouched").unwrap();
    let mut s = Settings::default();
    s.theme = 205;
    s.save_to(&path).unwrap();
    assert!(!bak.exists());
    s.save_for_update_at(&path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), fs::read(&bak).unwrap());
    // 启动中止，尚未完成初始化。
    drop(StartupBackup::at(path.clone()).unwrap());
    assert!(bak.exists());
    // 主配置和备份是不同代的有效设置（旧版升级）。
    s.theme = 206;
    s.save_to(&path).unwrap();
    assert_eq!(read_backup(&path).unwrap().theme, 205);
    StartupBackup::at(path.clone()).unwrap().finish();
    assert!(!bak.exists());
    assert_eq!(complete_config(&fs::read(&path).unwrap()).unwrap().theme, 206);

    s.save_for_update_at(&path).unwrap();
    let cleanup = StartupBackup::at(path.clone()).unwrap();
    fs::write(&path, b" { } ").unwrap();
    cleanup.finish();
    assert!(StartupBackup::at(path.clone()).is_none());
    assert!(matches!(Settings::load_at(&path), LoadOutcome::Notice(s, _) if s.theme == 206));
    assert!(bak.exists());
    fs::remove_file(&path).unwrap();
    assert!(StartupBackup::at(path.clone()).is_none());
    assert!(matches!(Settings::load_at(&path), LoadOutcome::Notice(s, _) if s.theme == 206));
    let cleanup = StartupBackup::at(path.clone()).unwrap();
    fs::write(&bak, b"not our backup").unwrap();
    cleanup.finish();
    assert!(StartupBackup::at(path.clone()).is_none());
    assert!(s.save_for_update_at(&path).is_err());
    assert_eq!(fs::read(&bak).unwrap(), b"not our backup");
    assert_eq!(fs::read(&unrelated).unwrap(), b"untouched");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn move_target_is_validated_and_program_is_staged_with_config() {
    let root = std::env::temp_dir().join(format!("focuswindow-move-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (src, dst) = (root.join("src"), root.join("dst"));
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("Focus-IM.exe"), b"MZ-fake-program").unwrap();
    fs::write(src.join("Focus-IM.json"), b"{}").unwrap();
    let new_exe = stage_move_to(&dst, &src.join("Focus-IM.exe")).unwrap();
    assert_eq!(new_exe, dst.join("Focus-IM.exe"));
    assert_eq!(fs::read(&new_exe).unwrap(), b"MZ-fake-program");
    assert!(dst.join("Focus-IM.json").is_file());

    // 当前程序所在目录、不存在的文件夹都会被拒绝；临时目录会被识别出来用于提示。
    let cur_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    assert!(validate_move_target(&cur_dir).unwrap_err().contains("已经在"));
    assert!(validate_move_target(&root.join("missing")).is_err());
    assert!(move_target_is_temp(&std::env::temp_dir()));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn client_process_whitelist_matches_only_supported_clients() {
    for name in [
        "Weixin.exe",
        "WeChat.exe",
        "QQ.exe",
        "Rwork3.0.exe",
        "Rwork.exe",
        "Feishu.exe",
        "Lark.exe",
        "DingTalk.exe",
        "qq.EXE",
    ] {
        assert!(is_client_process_name(name), "expected client process: {name}");
    }
    for name in [
        "Focus-IM.exe",
        "explorer.exe",
        "Weixin.exe.bak",
        "QQProtect.exe",
        "DingTalkLauncher.exe",
        "notepad.exe",
        "",
    ] {
        assert!(!is_client_process_name(name), "unexpected client process: {name}");
    }
}

#[test]
fn move_refuses_collisions_and_preserves_changed_files() {
    let dir = std::env::temp_dir().join(format!("focus-move-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let dst = dir.join("target");
    fs::create_dir(&dst).unwrap();
    let old = dir.join("Focus-IM.exe");
    let old_json = old.with_extension("json");
    fs::write(&old_json, b"preferences").unwrap();
    assert!(stage_move_to(&dst, &old).is_err());
    assert!(fs::read_dir(&dst).unwrap().next().is_none());
    fs::write(&old, b"program").unwrap();
    for name in ["Focus-IM.exe", "Focus-IM.exe.old", "Focus-IM.json", "Focus-IM.json.bak"] {
        let path = dst.join(name);
        fs::write(&path, b"existing").unwrap();
        let err = stage_move_to(&dst, &old).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        fs::remove_file(path).unwrap();
    }
    let new = stage_move_to(&dst, &old).unwrap();
    assert!(verified_move(&old, &new));
    assert!(!verified_move(&old, &old));
    fs::write(&old_json, b"changed").unwrap();
    assert!(!verified_move(&old, &new));
    cancel_staged_move(&new, &old);
    assert!(!new.exists());
    assert_eq!(fs::read(new.with_extension("json")).unwrap(), b"preferences");
    assert_eq!(fs::read(&old_json).unwrap(), b"changed");
    assert_eq!(fs::read(&old).unwrap(), b"program");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_exe_names_are_renamed_to_current_name() {
    for legacy in LEGACY_EXE_NAMES.into_iter().chain(["FOCUS.EXE", "focuswindow.exe"]) {
        assert!(
            legacy_exe_rename_needed(&Path::new(r"C:\Apps").join(legacy)),
            "expected legacy name: {legacy}"
        );
    }
    for current in [APP_EXE_NAME, "focus-im.exe", "FOCUS-IM.EXE", "other.exe"] {
        assert!(
            !legacy_exe_rename_needed(&Path::new(r"C:\Apps").join(current)),
            "unexpected legacy name: {current}"
        );
    }

    // 由旧文件名启动新版：同目录复制出 Focus-IM.exe 并带上配置；校验通过后才允许清理旧文件。
    let dir = std::env::temp_dir().join(format!("focus-rename-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let old = dir.join(LEGACY_EXE_NAMES[0]);
    fs::write(&old, b"program").unwrap();
    fs::write(old.with_extension("json"), b"preferences").unwrap();
    let new = stage_move_as(&dir, &old, Some(std::ffi::OsStr::new(APP_EXE_NAME))).unwrap();
    assert_eq!(new, dir.join(APP_EXE_NAME));
    assert_eq!(fs::read(&new).unwrap(), b"program");
    assert_eq!(fs::read(new.with_extension("json")).unwrap(), b"preferences");
    assert!(verified_move(&old, &new));
    assert!(!verified_move(&new, &old));
    // 目标位置已有同名文件时放弃改名，原有文件保持不动。
    assert_eq!(
        stage_move_as(&dir, &old, Some(std::ffi::OsStr::new(APP_EXE_NAME)))
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&new).unwrap(), b"program");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn settings_adopt_config_from_legacy_exe_names() {
    let dir = std::env::temp_dir().join(format!("focus-legacy-cfg-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let current = dir.join(APP_EXE_NAME).with_extension("json");

    // 没有任何旧配置：照常使用默认值，不产生文件。
    assert!(matches!(Settings::load_at(&current), LoadOutcome::Loaded(_)));
    assert!(!current.exists());

    // v1.3.19 及更早版本的 focus.json：沿用内容并立即写入 Focus-IM.json，旧文件原样保留。
    let mut old = Settings::default();
    old.theme = 9;
    let legacy_config = dir.join(LEGACY_EXE_NAMES[0]).with_extension("json");
    old.save_to(&legacy_config).unwrap();
    let LoadOutcome::Loaded(adopted) = Settings::load_at(&current) else {
        panic!("expected loaded settings");
    };
    assert_eq!(adopted.theme, 9);
    assert!(current.is_file());
    assert_eq!(
        Settings::decode(&fs::read(&current).unwrap()).unwrap().theme,
        9
    );
    assert!(legacy_config.is_file());

    // 当前配置已存在时不再读取旧文件。
    let mut newer = Settings::default();
    newer.theme = 7;
    newer.save_to(&current).unwrap();
    let LoadOutcome::Loaded(kept) = Settings::load_at(&current) else {
        panic!("expected loaded settings");
    };
    assert_eq!(kept.theme, 7);
    fs::remove_dir_all(&dir).unwrap();

    // 更早的 FocusWindow.json 同样沿用。
    fs::create_dir_all(&dir).unwrap();
    let mut oldest = Settings::default();
    oldest.theme = 9;
    oldest.save_to(&dir.join("FocusWindow.json")).unwrap();
    let LoadOutcome::Loaded(adopted) = Settings::load_at(&current) else {
        panic!("expected loaded settings");
    };
    assert_eq!(adopted.theme, 9);
    assert!(current.is_file());
    fs::remove_dir_all(&dir).unwrap();
}
