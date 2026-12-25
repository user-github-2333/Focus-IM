// 飞书系（润工作 / 飞书 / Lark）未读数读取：系统 MSAA（IAccessible）接口。
//
// 润工作等 Chromium 类客户端带 --force-renderer-accessibility 启动后，「消息」视图左侧
// 导航栏上的未读角标是一个可访问的静态文本节点，直接读取它的名称就是未读数。
// 不截图、不调用 PrintWindow / WM_PRINT，也不读取会话列表或聊天内容；
// 窗口停在屏幕外、宿主收进托盘时同样有效，对客户端 UI 线程几乎没有负担。
use super::badge::Badge;
use super::*;
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_DISPATCH, VT_I4,
};
use windows::Win32::UI::Accessibility::{
    AccessibleChildren, AccessibleObjectFromWindow, IAccessible, ROLE_SYSTEM_GRAPHIC,
    ROLE_SYSTEM_STATICTEXT,
};

// 「消息」图标在窗口内的位置（DIP）：左侧边栏约 180 DIP + 图标栏内 24 DIP，距顶部约 166 DIP。
const TARGET_DIP: (i32, i32) = (204, 166);
// 导航栏图标项的尺寸上限（DIP）：每个图标约 48×36 DIP，比它宽的不是图标项。
const MAX_ITEM_DIP: (i32, i32) = (72, 64);
// 导航栏容器的宽度上限（DIP）：细长的竖条。
const MAX_RAIL_DIP: i32 = 72;
// 定期从当前窗口重新定位，防止旧的 Chromium 节点虽可访问，内容却已不再更新。
const REVALIDATE_AFTER: u8 = 12;

pub struct Reader {
    hwnd: usize,
    samples: Samples<Target>,
}

// 只缓存已验证的「消息」图标。窗口移动、缩放、切换页面后必须重新确认。
struct Target {
    root: IAccessible,
    bounds: (i32, i32, i32, i32),
    dpi: i32,
    item: IAccessible,
}

struct Samples<T> {
    cached: Option<T>,
    age: u8,
    empty_pending: bool,
    empty_confirmed: bool,
}

impl<T> Samples<T> {
    fn new() -> Self {
        Self { cached: None, age: 0, empty_pending: false, empty_confirmed: false }
    }

    // None 是未知，不投递。只有两次独立定位都确认图标存在且没有角标，才清零。
    fn sample(
        &mut self,
        reuse: impl FnOnce(&T) -> Option<Badge>,
        locate: impl FnOnce() -> Option<(T, Badge)>,
    ) -> Option<Badge> {
        if self.age < REVALIDATE_AFTER {
            if let Some(badge) = self.cached.as_ref().and_then(reuse) {
                if badge != Badge::None || self.empty_confirmed {
                    self.age += 1;
                    self.empty_confirmed = badge == Badge::None;
                    return Some(badge);
                }
            }
        }
        self.cached = None;
        self.age = 0;
        let Some((item, badge)) = locate() else {
            self.empty_pending = false;
            return None;
        };
        if badge == Badge::None && !self.empty_confirmed && !self.empty_pending {
            self.empty_pending = true;
            return None;
        }
        self.empty_pending = false;
        self.empty_confirmed = badge == Badge::None;
        self.cached = Some(item);
        Some(badge)
    }
}

struct Node {
    acc: IAccessible,
    l: i32,
    t: i32,
    w: i32,
    h: i32,
}

fn child_id(id: i32) -> VARIANT {
    let mut v = VARIANT::default();
    v.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
        vt: VT_I4,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 { lVal: id },
    });
    v
}

unsafe fn location(acc: &IAccessible) -> Option<(i32, i32, i32, i32)> {
    let (mut l, mut t, mut w, mut h) = (0, 0, 0, 0);
    acc.accLocation(&mut l, &mut t, &mut w, &mut h, &child_id(0)).ok()?;
    Some((l, t, w, h))
}

unsafe fn root_of(hwnd: HWND) -> Option<IAccessible> {
    let mut ptr: *mut core::ffi::c_void = null_mut();
    // OBJID_CLIENT：客户端内容自己的可访问对象（润工作带启动参数后即为完整界面树）。
    // 注意不能写成 OBJID_WINDOW(-1)，那只会拿到窗口框架的默认对象，没有内容。
    AccessibleObjectFromWindow(WinHwnd(hwnd), 0xFFFF_FFFCu32, &IAccessible::IID, &mut ptr).ok()?;
    if ptr.is_null() {
        return None;
    }
    Some(IAccessible::from_raw(ptr))
}

// 枚举失败或只返回部分子项时不能推断「没有角标」。VARIANT 的 Drop 释放 COM 引用。
unsafe fn children(acc: &IAccessible, max: usize) -> Option<Vec<IAccessible>> {
    let count = usize::try_from(acc.accChildCount().ok()?).ok()?;
    if count > max {
        return None;
    }
    if count == 0 {
        return Some(Vec::new());
    }
    let mut buf: Vec<VARIANT> = (0..count).map(|_| VARIANT::default()).collect();
    let mut got = 0i32;
    AccessibleChildren(acc, 0, &mut buf, &mut got).ok()?;
    if got != count as i32 {
        return None;
    }
    buf.iter().map(|v| {
        if v.Anonymous.Anonymous.vt != VT_DISPATCH {
            return None;
        }
        let dispatch = (*v.Anonymous.Anonymous.Anonymous.pdispVal).as_ref()?;
        dispatch.cast::<IAccessible>().ok()
    }).collect()
}

unsafe fn role(acc: &IAccessible) -> Option<u32> {
    let v = acc.get_accRole(&child_id(0)).ok()?;
    (v.Anonymous.Anonymous.vt == VT_I4).then(|| v.Anonymous.Anonymous.Anonymous.lVal as u32)
}

fn parse_badge_name(name: &str) -> Option<Badge> {
    let text = name.trim();
    if matches!(text, "·" | "•" | "●") {
        return Some(Badge::Dot);
    }
    let digits = text.trim_start_matches('@').trim_end_matches('+');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match digits.parse::<u32>().ok()? {
        0 => Some(Badge::None),
        n => Some(Badge::Count(n.min(999))),
    }
}

fn scale(dip: i32, dpi: i32) -> i32 {
    (dip * dpi + 48) / 96
}

impl Node {
    unsafe fn from_acc(acc: IAccessible) -> Option<Self> {
        let (l, t, w, h) = location(&acc)?;
        (w > 0 && h > 0).then_some(Self { acc, l, t, w, h })
    }

    fn contains(&self, (x, y): (i32, i32)) -> bool {
        x >= self.l && x < self.l.saturating_add(self.w)
            && y >= self.t && y < self.t.saturating_add(self.h)
    }

    fn small(&self, dpi: i32) -> bool {
        self.w <= scale(MAX_ITEM_DIP.0, dpi) && self.h <= scale(MAX_ITEM_DIP.1, dpi)
    }
}

// 只读取已确认图标内的小型静态文本，不扫其它导航项。接口错误、未知文本都保留旧值。
unsafe fn find_badge(acc: &IAccessible, depth: u8, dpi: i32) -> Option<Badge> {
    if role(acc)? == ROLE_SYSTEM_STATICTEXT {
        return parse_badge_name(&acc.get_accName(&child_id(0)).ok()?.to_string());
    }
    let kids = children(acc, 12)?;
    if depth == 0 && !kids.is_empty() {
        return None;
    }
    for child in kids {
        let node = Node::from_acc(child)?;
        if !node.small(dpi) {
            return None;
        }
        let badge = find_badge(&node.acc, depth - 1, dpi)?;
        if badge != Badge::None {
            return Some(badge);
        }
    }
    Some(Badge::None)
}

fn target_point((l, t, _, _): (i32, i32, i32, i32), dpi: i32) -> (i32, i32) {
    (l + scale(TARGET_DIP.0, dpi), t + scale(TARGET_DIP.1, dpi))
}

impl Target {
    unsafe fn read(&self, dpi: i32) -> Option<Badge> {
        if self.dpi != dpi || location(&self.root)? != self.bounds {
            return None;
        }
        let point = target_point(self.bounds, dpi);
        let item = Node::from_acc(self.item.clone())?;
        if !item.small(dpi) || !item.contains(point) {
            return None;
        }
        let mut graphic = false;
        let mut siblings = Vec::new();
        for acc in children(&item.acc, 12)? {
            let node = Node::from_acc(acc)?;
            if !node.small(dpi) {
                return None;
            }
            if role(&node.acc)? == ROLE_SYSTEM_GRAPHIC && node.contains(point) {
                graphic = true;
            } else {
                siblings.push(node);
            }
        }
        if !graphic {
            return None;
        }
        for node in siblings {
            let badge = find_badge(&node.acc, 3, dpi)?;
            if badge != Badge::None {
                return Some(badge);
            }
        }
        Some(Badge::None)
    }

    // 每次定位都重新取得根节点及其屏幕坐标。收进托盘后左上角通常会变成负坐标。
    unsafe fn locate(hwnd: HWND, dpi: i32) -> Option<(Self, Badge)> {
        let root = root_of(hwnd)?;
        let bounds = location(&root)?;
        let point = target_point(bounds, dpi);
        let mut cur = Node::from_acc(root.clone())?;
        let mut in_rail = false;
        for _ in 0..40 {
            let next = children(&cur.acc, 600)?.into_iter()
                .filter_map(|acc| Node::from_acc(acc))
                .filter(|n| n.contains(point))
                .min_by_key(|n| i64::from(n.w) * i64::from(n.h))?;
            if next.w <= scale(MAX_RAIL_DIP, dpi) && next.h >= scale(240, dpi) {
                in_rail = true;
            }
            if in_rail && cur.small(dpi) && role(&next.acc)? == ROLE_SYSTEM_GRAPHIC {
                let target = Self { root, bounds, dpi, item: cur.acc };
                let badge = target.read(dpi)?;
                return Some((target, badge));
            }
            cur = next;
        }
        None
    }
}

impl Reader {
    pub fn new(hwnd: usize) -> Self {
        Self { hwnd, samples: Samples::new() }
    }

    pub unsafe fn read(&mut self) -> Option<Badge> {
        let hwnd = self.hwnd as HWND;
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        self.samples.sample(|item| item.read(dpi), || Target::locate(hwnd, dpi))
    }
}

// 名称解析的纯逻辑部分可独立测试。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_name_parses_counts_dots_and_empty() {
        assert_eq!(parse_badge_name("14"), Some(Badge::Count(14)));
        assert_eq!(parse_badge_name(" 99+ "), Some(Badge::Count(99)));
        assert_eq!(parse_badge_name("@3"), Some(Badge::Count(3)));
        assert_eq!(parse_badge_name("·"), Some(Badge::Dot));
        assert_eq!(parse_badge_name("   "), None);
        assert_eq!(parse_badge_name("0"), Some(Badge::None));
        assert_eq!(parse_badge_name("日历 25"), None);
        assert_eq!(parse_badge_name("消息"), None);
    }

    #[test]
    fn target_is_relative_to_the_current_window() {
        assert_eq!(target_point((395, 56, 1340, 964), 120), (650, 264));
        assert_eq!(target_point((-1874, 0, 1810, 1020), 120), (-1619, 208));
        assert_eq!(target_point((0, 0, 1000, 720), 96), (204, 166));
    }

    #[test]
    fn stale_item_or_transient_empty_relocates_in_the_same_poll() {
        let mut s = Samples::new();
        let unread = Badge::Count(13);
        assert_eq!(s.sample(|_| unreachable!(), || Some((1, unread))), Some(unread));
        assert_eq!(s.sample(|_| None, || Some((2, unread))), Some(unread));
        assert_eq!(s.sample(|_| Some(Badge::None), || Some((3, unread))), Some(unread));
        assert_eq!(s.cached, Some(3));
    }

    #[test]
    fn only_two_consecutive_verified_empty_icons_can_clear_a_count() {
        let mut s = Samples::new();
        let empty = || Some(((), Badge::None));
        let count = Badge::Count(13);
        assert_eq!(s.sample(|_| None, || Some(((), count))), Some(count));
        assert_eq!(s.sample(|_| None, || None), None);
        assert_eq!(s.sample(|_| None, empty), None);
        assert_eq!(s.sample(|_| None, || None), None);
        assert_eq!(s.sample(|_| None, empty), None);
        assert_eq!(s.sample(|_| None, empty), Some(Badge::None));
        assert_eq!(s.sample(|_| Some(Badge::None), || unreachable!()), Some(Badge::None));
        assert_eq!(s.sample(|_| Some(count), || unreachable!()), Some(count));
        assert_eq!(s.sample(|_| None, empty), None);
        assert_eq!(s.sample(|_| None, || Some(((), count))), Some(count));
        assert_eq!(s.sample(|_| None, empty), None);
    }

    #[test]
    fn stale_but_readable_items_expire_even_when_the_count_never_changes() {
        let mut s = Samples::new();
        let old = Badge::Count(14);
        let new = Badge::Count(13);
        s.sample(|_| None, || Some(((), old)));
        for _ in 0..REVALIDATE_AFTER {
            assert_eq!(s.sample(|_| Some(old), || unreachable!()), Some(old));
        }
        assert_eq!(s.sample(|_| Some(old), || Some(((), new))), Some(new));
    }
}
