// 飞书系（润工作 / 飞书 / Lark）未读数读取：系统 MSAA（IAccessible）接口。
//
// 润工作带 --force-renderer-accessibility 启动后，可在窗口隐藏时读取消息分组。
// 只访问「消息」「未读」两行的文字，不读取会话内容或「标记」「@我」等分组的计数。
use super::badge::Badge;
use super::*;
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_DISPATCH, VT_I4,
};
use windows::Win32::UI::Accessibility::{
    AccessibleChildren, AccessibleObjectFromWindow, IAccessible, ROLE_SYSTEM_DOCUMENT,
    ROLE_SYSTEM_GRAPHIC,
    ROLE_SYSTEM_STATICTEXT,
};

// 润工作分组栏的图标横坐标约 204 DIP，前两行中心距顶部分别为 94、130 DIP。
// 第三行 166 DIP 是「标记」。这里只定位前两行，不能把其它带数字的分组当成未读。
const ICON_X: i32 = 204;
const ROW_Y: [i32; 2] = [94, 130];
// 定期从当前窗口重新定位，防止旧的 Chromium 节点虽可访问，内容却已不再更新。
const REVALIDATE_AFTER: u8 = 12;

pub struct Reader {
    hwnd: usize,
    samples: Samples<Target>,
}

// 只缓存已验证的两行分组。窗口移动、缩放、切换页面后必须重新确认。
struct Target {
    root: IAccessible,
    bounds: (i32, i32, i32, i32),
    dpi: i32,
    rows: [IAccessible; 2],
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

    // None 是未知，不投递。只有两次独立定位都确认两行都没有角标，才清零。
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

}

// 缩进、展开/折叠及 Windows 缩放会改变行宽和绝对坐标，行的中心和高度必须匹配。
fn row_slot(top: i32, height: i32, dpi: i32) -> Option<usize> {
    if !(scale(30, dpi)..=scale(42, dpi)).contains(&height) {
        return None;
    }
    ROW_Y.iter().position(|&y| (top + height / 2 - scale(y, dpi)).abs() <= scale(5, dpi))
}

fn icon_point((l, t, _, _): (i32, i32, i32, i32), dpi: i32, slot: usize) -> (i32, i32) {
    (l + scale(ICON_X, dpi), t + scale(ROW_Y[slot], dpi))
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Group { Messages, Unread }

#[derive(Default)]
struct Row {
    graphic: bool,
    label: Option<Group>,
    badge: Option<Badge>,
}

impl Row {
    fn text(&mut self, name: &str) -> Option<()> {
        let label = match name.trim() {
            "消息" | "Messages" => Group::Messages,
            "未读" | "Unread" => Group::Unread,
            other => {
                let badge = parse_badge_name(other)?;
                if self.badge.replace(badge).is_some() {
                    return None;
                }
                return Some(());
            }
        };
        if self.label.replace(label).is_some() {
            return None;
        }
        Some(())
    }

    // 展开时必须有白名单中的名称。折叠时没有名称，只接受标准位置的两个图标。
    fn finish(self, slot: usize, compact: bool) -> Option<(Group, Badge)> {
        if !self.graphic {
            return None;
        }
        let group = match self.label {
            Some(group) => group,
            None if compact => *[Group::Messages, Group::Unread].get(slot)?,
            None => return None,
        };
        Some((group, self.badge.unwrap_or(Badge::None)))
    }

    unsafe fn collect(&mut self, parent: &Node, point: (i32, i32), depth: u8) -> Option<()> {
        let kids = children(&parent.acc, 12)?;
        if depth == 0 && !kids.is_empty() {
            return None;
        }
        for acc in kids {
            let node = Node::from_acc(acc)?;
            match role(&node.acc)? {
                ROLE_SYSTEM_GRAPHIC => self.graphic |= node.contains(point),
                ROLE_SYSTEM_STATICTEXT => {
                    self.text(&node.acc.get_accName(&child_id(0)).ok()?.to_string())?;
                }
                _ => self.collect(&node, point, depth - 1)?,
            }
        }
        Some(())
    }
}

fn group_badge(rows: [(Group, Badge); 2]) -> Option<Badge> {
    use Group::*;
    let (messages, unread) = match rows {
        [(Messages, m), (Unread, u)] | [(Unread, u), (Messages, m)] => (m, u),
        _ => return None,
    };
    // 两行可能指向相同的会话，优先使用「未读」数字，绝不叠加。
    match (messages, unread) {
        (_, Badge::Count(n)) | (Badge::Count(n), _) => Some(Badge::Count(n)),
        (Badge::Dot, _) | (_, Badge::Dot) => Some(Badge::Dot),
        _ => Some(Badge::None),
    }
}

impl Target {
    unsafe fn read(&self, dpi: i32) -> Option<Badge> {
        if self.dpi != dpi || location(&self.root)? != self.bounds {
            return None;
        }
        let first = Node::from_acc(self.rows[0].clone())?;
        let second = Node::from_acc(self.rows[1].clone())?;
        if first.l != second.l || first.w != second.w {
            return None;
        }
        let compact = (scale(40, dpi)..=scale(64, dpi)).contains(&first.w);
        if !compact && !(scale(100, dpi)..=scale(240, dpi)).contains(&first.w) {
            return None;
        }
        let read_row = |node: &Node, slot: usize| {
            let point = icon_point(self.bounds, dpi, slot);
            if !node.contains(point) || row_slot(node.t - self.bounds.1, node.h, dpi) != Some(slot) {
                return None;
            }
            let mut row = Row::default();
            row.collect(node, point, 5)?;
            row.finish(slot, compact)
        };
        group_badge([read_row(&first, 0)?, read_row(&second, 1)?])
    }

    // 重新读取根坐标，沿消息文档中包含第一行图标的路径下降，找到两行的共同父节点。
    // 其它行只取矩形用于排除，绝不进入其子树查找数字。
    unsafe fn locate(hwnd: HWND, dpi: i32) -> Option<(Self, Badge)> {
        let root = root_of(hwnd)?;
        let bounds = location(&root)?;
        let point = icon_point(bounds, dpi, 0);
        let mut cur = Node::from_acc(root.clone())?;
        let mut in_document = false;
        for _ in 0..40 {
            let kids: Vec<_> = children(&cur.acc, 100)?.into_iter()
                .filter_map(|acc| Node::from_acc(acc))
                .collect();
            if in_document && cur.w <= scale(240, dpi) && cur.h >= scale(72, dpi) {
                let find = |slot: usize| kids.iter().find(|n| {
                    n.contains(icon_point(bounds, dpi, slot))
                        && row_slot(n.t - bounds.1, n.h, dpi) == Some(slot)
                });
                if let (Some(m), Some(u)) = (find(0), find(1)) {
                    let rows = [m.acc.clone(), u.acc.clone()];
                    let target = Self { root, bounds, dpi, rows };
                    let badge = target.read(dpi)?;
                    return Some((target, badge));
                }
            }
            cur = kids.into_iter().filter(|n| n.contains(point))
                .min_by_key(|n| i64::from(n.w) * i64::from(n.h))?;
            if !in_document && role(&cur.acc)? == ROLE_SYSTEM_DOCUMENT {
                in_document = cur.acc.get_accName(&child_id(0)).ok()?.to_string() == "messenger";
                if !in_document {
                    return None;
                }
            }
        }
        None
    }
}

fn list_offset(root_x: i32, row_x: i32, row_width: i32, dpi: i32) -> Option<i32> {
    let left = row_x.checked_sub(root_x)?.checked_add(row_width)?;
    (scale(216, dpi)..=scale(440, dpi)).contains(&left).then_some(left)
}

// 只在用户请求直达时重新定位。分组栏展开/收起会改变右边界，不能沿用旧位置。
pub unsafe fn unread_list_left(hwnd: HWND) -> Option<i32> {
    let dpi = GetDpiForWindow(hwnd).clamp(96, 480) as i32;
    let (target, badge) = Target::locate(hwnd, dpi)?;
    if badge == Badge::None {
        return None;
    }
    let (x, _, width, _) = location(&target.rows[0])?;
    let mut origin = POINT::default();
    if ClientToScreen(hwnd, &mut origin) == 0 || location(&target.root)? != target.bounds {
        return None;
    }
    list_offset(origin.x, x, width, dpi)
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
    fn list_offset_tracks_group_width_dpi_and_negative_monitor_origins() {
        assert_eq!(list_offset(0, 225, 200, 120), Some(425));
        assert_eq!(list_offset(-1405, -1180, 60, 120), Some(285));
        assert_eq!(list_offset(100, 280, 160, 96), Some(340));
        assert_eq!(list_offset(0, 18, 24, 96), None);
        assert_eq!(list_offset(0, 900, 200, 120), None);
    }

    #[test]
    fn first_two_rows_are_relative_to_the_window_and_exclude_marked() {
        assert_eq!(icon_point((395, 56, 1340, 964), 120, 0), (650, 174));
        assert_eq!(icon_point((-1874, 0, 1810, 1020), 120, 1), (-1619, 163));
        for dpi in [96, 120, 144, 192] {
            for (top, expected) in [(76, Some(0)), (112, Some(1)), (148, None), (184, None)] {
                assert_eq!(row_slot(scale(top, dpi), scale(36, dpi), dpi), expected);
            }
        }
    }

    fn row(slot: usize, compact: bool, texts: &[&str]) -> Option<(Group, Badge)> {
        let mut r = Row { graphic: true, ..Row::default() };
        for text in texts {
            r.text(text)?;
        }
        r.finish(slot, compact)
    }

    #[test]
    fn marked_thirteen_is_not_unread_in_expanded_or_compact_layout() {
        use Badge::{Count, None as Empty};
        for compact in [false, true] {
            let mut rows = Vec::new();
            for (top, label, count) in [(95, "消息", ""), (140, "未读", ""), (185, "标记", "13")] {
                if let Some(slot) = row_slot(top, 45, 120) {
                    let mut texts = if compact { vec![] } else { vec![label] };
                    if !count.is_empty() { texts.push(count); }
                    rows.push(row(slot, compact, &texts).unwrap());
                }
            }
            assert_eq!(group_badge(rows.try_into().unwrap()), Some(Empty));
            assert_eq!(row(0, compact, &["标记", "13"]), None);
            assert_eq!(row(1, compact, &["@我", "5"]), None);
            assert_eq!(row(2, compact, &["13"]), None);
        }
        assert_eq!(row(1, false, &["13"]), None);
        assert_eq!(row(1, true, &["13"]), Some((Group::Unread, Count(13))));
    }

    #[test]
    fn unread_count_wins_and_is_never_added_to_messages() {
        let read = |left: &[&str], right: &[&str], compact| {
            group_badge([row(0, compact, left)?, row(1, compact, right)?])
        };
        assert_eq!(read(&["消息"], &["未读", "3"], false), Some(Badge::Count(3)));
        assert_eq!(read(&["消息", "5"], &["未读", "3"], false), Some(Badge::Count(3)));
        assert_eq!(read(&["消息", "2"], &["未读"], false), Some(Badge::Count(2)));
        assert_eq!(read(&["消息"], &["标记", "13"], false), None);
        assert_eq!(read(&["未读", "1"], &["未读", "3"], false), None);
        assert_eq!(read(&[], &["99+"], true), Some(Badge::Count(99)));
        assert_eq!(read(&["1"], &[], true), Some(Badge::Count(1)));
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
