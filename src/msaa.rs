// 飞书系（润工作 / 飞书 / Lark）未读数读取：系统 MSAA（IAccessible）接口。
//
// 润工作带 --force-renderer-accessibility 启动后，可在窗口隐藏时读取消息分组。
// 只读取「未读」行。第一行只用于几何校验，绝不访问其文字、会话或第三行「标记」。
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

// 先定位 messenger 文档，再从文档左边界定位分组。主导航栏和分组栏可以独立收起。
// 第三行 166 DIP 是「标记」。这里只定位前两行，不能把其它带数字的分组当成未读。
const DOCUMENT_PROBE_X: i32 = 204;
const GROUP_INSET: i32 = 24;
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
    document: IAccessible,
    origin: (i32, i32),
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

    // None 是未知，不投递。只有两次独立定位都确认「未读」行没有角标，才清零。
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

// 文档顶部到第一行和第二行图标中心分别为 66、102 DIP。
fn icon_point((x, y): (i32, i32), dpi: i32, slot: usize) -> (i32, i32) {
    (x + scale(GROUP_INSET, dpi), y + scale(ROW_Y[slot] - 28, dpi))
}

#[derive(Default)]
struct Row {
    graphic: bool,
    unread_label: bool,
    badge: Option<Badge>,
}

impl Row {
    fn text(&mut self, name: &str) -> Option<()> {
        if matches!(name.trim(), "未读" | "Unread") {
            if self.unread_label {
                return None;
            }
            self.unread_label = true;
        } else {
            let badge = parse_badge_name(name)?;
            if self.badge.replace(badge).is_some() {
                return None;
            }
        }
        Some(())
    }

    fn finish(self, compact: bool) -> Option<Badge> {
        (self.graphic && (self.unread_label || compact))
            .then_some(self.badge.unwrap_or(Badge::None))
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

impl Target {
    unsafe fn read(&self, dpi: i32) -> Option<Badge> {
        if self.dpi != dpi || location(&self.root)? != self.bounds {
            return None;
        }
        let (x, y, _, _) = location(&self.document)?;
        if (x, y) != self.origin {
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
        for (slot, node) in [&first, &second].into_iter().enumerate() {
            if !node.contains(icon_point(self.origin, dpi, slot))
                || row_slot(node.t - y + scale(28, dpi), node.h, dpi) != Some(slot)
            {
                return None;
            }
        }
        // 第一行从不解析数字。即使它显示消息数，第二行确认空白也按零处理。
        let mut row = Row::default();
        row.collect(&second, icon_point(self.origin, dpi, 1), 5)?;
        row.finish(compact)
    }

    // 重新读取根坐标，沿消息文档中包含第一行图标的路径下降，找到两行的共同父节点。
    // 其它行只取矩形用于排除，绝不进入其子树查找数字。
    unsafe fn locate(hwnd: HWND, dpi: i32) -> Option<(Self, Badge)> {
        let root = root_of(hwnd)?;
        let bounds = location(&root)?;
        let mut point = (bounds.0 + scale(DOCUMENT_PROBE_X, dpi), bounds.1 + scale(ROW_Y[0], dpi));
        let mut cur = Node::from_acc(root.clone())?;
        let mut document: Option<IAccessible> = None;
        let mut origin = (0, 0);
        for _ in 0..40 {
            let kids: Vec<_> = children(&cur.acc, 100)?.into_iter()
                .filter_map(|acc| Node::from_acc(acc))
                .collect();
            if document.is_some() && cur.w <= scale(240, dpi) && cur.h >= scale(72, dpi) {
                let find = |slot: usize| kids.iter().find(|n| {
                    n.contains(icon_point(origin, dpi, slot))
                        && row_slot(n.t - origin.1 + scale(28, dpi), n.h, dpi) == Some(slot)
                });
                if let (Some(m), Some(u)) = (find(0), find(1)) {
                    let rows = [m.acc.clone(), u.acc.clone()];
                    let target = Self { root, bounds, dpi, rows, document: document?, origin };
                    let badge = target.read(dpi)?;
                    return Some((target, badge));
                }
            }
            cur = kids.into_iter().filter(|n| n.contains(point))
                .min_by_key(|n| i64::from(n.w) * i64::from(n.h))?;
            if document.is_none() && role(&cur.acc)? == ROLE_SYSTEM_DOCUMENT {
                if cur.acc.get_accName(&child_id(0)).ok()?.to_string() != "messenger" {
                    return None;
                }
                origin = (cur.l, cur.t);
                point = icon_point(origin, dpi, 0);
                document = Some(cur.acc.clone());
            }
        }
        None
    }
}

fn list_offset(root_x: i32, row_x: i32, row_width: i32, dpi: i32) -> Option<i32> {
    let left = row_x.checked_sub(root_x)?.checked_add(row_width)?;
    let rail = row_x.checked_sub(root_x)?;
    ((scale(48, dpi)..=scale(216, dpi)).contains(&rail)
        && (scale(40, dpi)..=scale(240, dpi)).contains(&row_width)
        && left <= scale(456, dpi)).then_some(left)
}

// 只在前台请求跳转时枚举 messenger 列表的行矩形，不读取会话名或正文。
// 不假定置顶区的高度、列表宽度或每行取整后的间距。
pub type RowRect = (i32, i32, i32, i32);

fn visible_session_rows(parent: RowRect, kids: &[RowRect], left: i32, dpi: i32) -> Vec<RowRect> {
    let (x, top, width, height) = parent;
    let near = |a: i32, b: i32| a.abs_diff(b) <= scale(3, dpi) as u32;
    if !near(x, left) || width < scale(160, dpi) || height < scale(90, dpi) {
        return Vec::new();
    }
    // 外层容器可能还包括一行置顶卡片和整个普通列表，不能把置顶区当成一条会话。
    if kids.iter().any(|&(l,_,w,h)| near(l,left) && near(w,width) && h > scale(86,dpi)) {
        return Vec::new();
    }
    let mut rows: Vec<_> = kids.iter().copied().filter(|&(l, t, w, h)| {
        near(l, left) && near(w, width)
            && (scale(48, dpi)..=scale(86, dpi)).contains(&h)
            && t >= top - 1 && t + h <= top + height + 1
    }).map(|(l,t,w,h)| (l,t,l+w,t+h)).collect();
    rows.sort_by_key(|r| r.1);
    if rows.windows(2).any(|pair| pair[1].1 < pair[0].3 - 1) {
        return Vec::new();
    }
    rows
}

impl Target {
    unsafe fn session_rows(&self, hwnd: HWND) -> Option<Vec<RowRect>> {
        let (x, _, width, _) = location(&self.rows[1])?;
        let mut origin = POINT::default();
        let mut area = RECT::default();
        if ClientToScreen(hwnd, &mut origin) == 0 || GetClientRect(hwnd, &mut area) == 0 {
            return None;
        }
        let dpi = self.dpi;
        let left = list_offset(origin.x, x, width, dpi)?;
        let mut queue = std::collections::VecDeque::from([self.document.clone()]);
        for _ in 0..36 {
            let parent = queue.pop_front()?;
            let (l,t,w,h) = location(&parent)?;
            let rect = (l-origin.x, t-origin.y, w,h);
            let mut kids = Vec::new();
            for child in children(&parent, 128)? {
                let Some((l,t,w,h)) = location(&child) else { continue };
                let (l,t) = (l-origin.x, t-origin.y);
                kids.push((l,t,w,h));
                // 沿列表的左边界查找容器，跳过头像、置顶卡片和右侧聊天区。
                if l <= left + scale(3, dpi) && l+w >= left+scale(160, dpi)
                    && h >= scale(90, dpi) && t < area.bottom && t+h > 0
                {
                    queue.push_back(child);
                }
            }
            let mut rows = visible_session_rows(rect, &kids, left, dpi);
            rows.retain(|&(l,t,r,b)| l>=0 && r<=area.right+1 && t>=scale(60,dpi) && b<=area.bottom);
            if !rows.is_empty() {
                if location(&self.root)? != self.bounds { return None; }
                return Some(rows);
            }
        }
        None
    }
}

pub unsafe fn unread_session_rows(hwnd: HWND) -> Option<(Badge, Vec<RowRect>)> {
    let dpi = GetDpiForWindow(hwnd).clamp(96, 480) as i32;
    let (target, badge) = Target::locate(hwnd, dpi)?;
    if badge == Badge::None { return None; }
    Some((badge, target.session_rows(hwnd)?))
}

pub unsafe fn current_unread(hwnd: HWND) -> Option<Badge> {
    Target::locate(hwnd, GetDpiForWindow(hwnd).clamp(96, 480) as i32).map(|(_, b)| b)
}

#[test]
fn measured_session_rows_exclude_pinned_and_clipped_items() {
    let kids = [(145,260,583,78), (145,338,583,77), (145,415,583,78),
        (145,183,583,77), (152,95,63,75), (145,493,583,78)];
    assert_eq!(visible_session_rows((145,260,583,300), &kids,145,120),
        [(145,260,728,338),(145,338,728,415),(145,415,728,493)]);
    assert!(visible_session_rows((145,260,583,300), &kids,285,120).is_empty());
    assert!(visible_session_rows((145,260,583,300), &[kids[0],kids[0]],145,120).is_empty());
    let shifted = [(340,125,310,60), (340,185,310,60)];
    assert_eq!(visible_session_rows((340,125,310,145), &shifted,340,96).len(), 2);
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
        assert_eq!(list_offset(-1405, -1320, 60, 120), Some(145));
        assert_eq!(list_offset(-1405, -1180, 60, 120), Some(285));
        assert_eq!(list_offset(100, 280, 160, 96), Some(340));
        assert_eq!(list_offset(0, 18, 24, 96), None);
        assert_eq!(list_offset(0, 900, 200, 120), None);
    }

    #[test]
    fn first_two_rows_are_relative_to_the_window_and_exclude_marked() {
        assert_eq!(icon_point((620, 91), 120, 0), (650, 174));
        assert_eq!(icon_point((-1649, 35), 120, 1), (-1619, 163));
        assert_eq!(icon_point((-1320, 35), 120, 1), (-1290, 163));
        for dpi in [96, 120, 144, 192] {
            for (top, expected) in [(76, Some(0)), (112, Some(1)), (148, None), (184, None)] {
                assert_eq!(row_slot(scale(top, dpi), scale(36, dpi), dpi), expected);
            }
        }
    }

    fn unread_row(compact: bool, texts: &[&str]) -> Option<Badge> {
        let mut r = Row { graphic: true, ..Row::default() };
        for &text in texts {
            r.text(text)?;
        }
        r.finish(compact)
    }

    #[test]
    fn only_unread_counts_even_when_messages_and_marked_have_numbers() {
        for compact in [true, false] {
            for dpi in [96, 120, 144, 168, 192] {
                for count in ["", "3", "13", "99+"] {
                    let mut sample = None;
                    for (top, name, value) in [(76, "消息", "8"), (112, "未读", count), (148, "标记", "13")] {
                        if row_slot(scale(top, dpi), scale(36, dpi), dpi) != Some(1) {
                            continue;
                        }
                        let mut texts = vec![];
                        if !compact { texts.push(name); }
                        if !value.is_empty() { texts.push(value); }
                        sample = unread_row(compact, &texts);
                    }
                    assert_eq!(sample, Some(parse_badge_name(count).unwrap_or(Badge::None)));
                }
            }
        }
    }

    #[test]
    fn wrong_or_ambiguous_row_is_unknown() {
        assert_eq!(unread_row(false, &["消息", "2"]), None);
        assert_eq!(unread_row(false, &["13"]), None);
        assert_eq!(unread_row(false, &["未读"]), Some(Badge::None));
        assert_eq!(unread_row(true, &["标记", "13"]), None);
        assert_eq!(unread_row(true, &["2", "3"]), None);
        assert_eq!(unread_row(false, &["Unread", "3"]), Some(Badge::Count(3)));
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
