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
    VariantClear, VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_DISPATCH, VT_I4,
};
use windows::Win32::UI::Accessibility::{
    AccessibleChildren, AccessibleObjectFromWindow, IAccessible, ROLE_SYSTEM_STATICTEXT,
};

// 「消息」图标在窗口内的位置（DIP）：左侧边栏约 180 DIP + 图标栏内 24 DIP，距顶部约 166 DIP。
const TARGET_DIP: (i32, i32) = (204, 166);
// 导航栏图标项的尺寸上限（DIP）：每个图标约 48×36 DIP，比它宽的不是图标项。
const MAX_ITEM_DIP: (i32, i32) = (72, 64);
// 导航栏容器的宽度上限（DIP）：细长的竖条。
const MAX_RAIL_DIP: i32 = 72;
// 连续若干次读到“无未读”后重扫整条导航栏：页面或布局变化后角标可能换了位置。
const RESCAN_AFTER: u8 = 8;

// 每个飞书系窗口一个读取器，只在账号识别线程上使用（IAccessible 指针不可跨线程）。
pub struct Reader {
    hwnd: usize,
    dpi: i32,
    root: Option<Node>,
    // 上次带数字角标的图标项（即「消息」）：之后只读它自己的角标。
    item: Option<Node>,
    idle: u8,
}

#[derive(Clone)]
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

// 直接子对象（跳过简单子元素）。一次跨进程调用取回全部子项，再逐个取位置。
unsafe fn children(acc: &IAccessible, max: usize) -> Vec<Node> {
    let Ok(count) = acc.accChildCount() else {
        return Vec::new();
    };
    if count <= 0 || count as usize > max {
        return Vec::new();
    }
    let mut buf: Vec<VARIANT> = (0..count).map(|_| VARIANT::default()).collect();
    let mut got = 0i32;
    if AccessibleChildren(acc, 0, &mut buf, &mut got).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for v in buf.iter_mut().take(got.max(0) as usize) {
        let dispatch = (v.Anonymous.Anonymous.vt == VT_DISPATCH)
            .then(|| (*v.Anonymous.Anonymous.Anonymous.pdispVal).clone())
            .flatten();
        // 由 COM 写入的 VARIANT 必须显式清空，否则会一直持有客户端里的节点引用。
        let _ = VariantClear(v);
        if let Some(dispatch) = dispatch {
            if let Ok(child) = dispatch.cast::<IAccessible>() {
                if let Some((l, t, w, h)) = location(&child) {
                    out.push(Node { acc: child, l, t, w, h });
                }
            }
        }
    }
    out
}

// 静态文本节点的名称是角标内容："14" / "99+" 表示未读数，其它非空文本按红点处理。
fn parse_badge_name(name: &str) -> Option<Badge> {
    let text = name.trim();
    if text.is_empty() {
        return None;
    }
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        return Some(Badge::Count(digits.parse::<u32>().unwrap_or(u32::MAX).min(999)));
    }
    Some(Badge::Dot)
}

unsafe fn text_badge(node: &Node) -> Option<Badge> {
    let Ok(role) = node.acc.get_accRole(&child_id(0)) else {
        return None;
    };
    let is_text = role.Anonymous.Anonymous.vt == VT_I4
        && role.Anonymous.Anonymous.Anonymous.lVal as u32 == ROLE_SYSTEM_STATICTEXT;
    if !is_text {
        return None;
    }
    node.acc
        .get_accName(&child_id(0))
        .ok()
        .and_then(|name| parse_badge_name(&name.to_string()))
}

// 图标项内部逐层查找角标：图标项 → 可点击区域 → 角标容器 → 文本（最多 4 层，
// 只进入同样很小的子节点，不会碰会话列表或聊天区域）。返回 None 表示节点已失效。
unsafe fn find_badge(node: &Node, depth: u8, max_w: i32, max_h: i32) -> Option<Badge> {
    for kid in children(&node.acc, 12) {
        if kid.w <= 0 {
            continue;
        }
        if let Some(badge) = text_badge(&kid) {
            return Some(badge);
        }
        if depth > 0 && kid.w <= max_w && kid.h <= max_h {
            if let Some(badge) = find_badge(&kid, depth - 1, max_w, max_h) {
                return Some(badge);
            }
        }
    }
    None
}

unsafe fn badge_of_item(item: &Node, dpi: i32) -> Option<Badge> {
    let (max_w, max_h) = (
        scale(MAX_ITEM_DIP.0, dpi),
        scale(MAX_ITEM_DIP.1, dpi),
    );
    find_badge(item, 4, max_w, max_h).or(Some(Badge::None))
}

fn scale(dip: i32, dpi: i32) -> i32 {
    (dip * dpi + 48) / 96
}

impl Reader {
    pub fn new(hwnd: usize) -> Self {
        Self {
            hwnd,
            dpi: 0,
            root: None,
            item: None,
            idle: 0,
        }
    }

    // 读取一次未读状态。返回 None 表示接口不可用或节点暂时失效，调用方保留上一次结果。
    pub unsafe fn read(&mut self) -> Option<Badge> {
        let dpi = GetDpiForWindow(self.hwnd as HWND).max(96) as i32;
        if dpi != self.dpi {
            self.dpi = dpi;
            self.root = None;
            self.item = None;
        }
        if self
            .root
            .as_ref()
            .is_none_or(|root| root.acc.accChildCount().is_err())
        {
            let acc = root_of(self.hwnd as HWND)?;
            let (l, t, w, h) = location(&acc)?;
            self.root = Some(Node { acc, l, t, w, h });
            self.item = None;
        }
        if self.item.is_none() {
            self.item = self.locate_item();
        }
        let item = self.item.clone()?;
        let badge = badge_of_item(&item, self.dpi)?;
        if badge == Badge::None {
            // 定期重扫整条导航栏：页面或布局变化后，新的未读角标可能出现在别的图标上。
            self.idle = self.idle.saturating_add(1);
            if self.idle >= RESCAN_AFTER {
                self.idle = 0;
                if let Some(found) = self.scan_rail() {
                    self.item = Some(found.0);
                    return Some(found.1);
                }
            }
        } else {
            self.idle = 0;
        }
        Some(badge)
    }

    // 从窗口根节点出发，沿“包含目标点且面积最小的子节点”逐层下降，返回最内层的图标项。
    unsafe fn descend(&self) -> (Option<Node>, Option<Node>) {
        let Some(root) = self.root.clone() else {
            return (None, None);
        };
        let (px, py) = (scale(TARGET_DIP.0, self.dpi), scale(TARGET_DIP.1, self.dpi));
        let (max_w, max_h) = (
            scale(MAX_ITEM_DIP.0, self.dpi),
            scale(MAX_ITEM_DIP.1, self.dpi),
        );
        let max_rail = scale(MAX_RAIL_DIP, self.dpi);
        let mut cur = root.clone();
        let mut rail: Option<Node> = None;
        for _ in 0..40 {
            let kids = children(&cur.acc, 600);
            let mut next: Option<Node> = None;
            for kid in kids {
                let (rx, ry) = (kid.l - root.l, kid.t - root.t);
                if px >= rx && px < rx + kid.w && py >= ry && py < ry + kid.h {
                    let smaller = |n: &Node| {
                        (kid.w as i64) * (kid.h as i64) < (n.w as i64) * (n.h as i64)
                    };
                    if next.as_ref().is_none_or(smaller) {
                        next = Some(kid);
                    }
                }
            }
            let Some(kid) = next else {
                break;
            };
            if kid.w <= max_rail && kid.h >= 300 {
                rail = Some(kid.clone());
            }
            let leaf = kid.acc.accChildCount().unwrap_or(0) == 0;
            if leaf {
                // 最内层的小节点是图标本身；带角标的是它的上一层。
                return (
                    (kid.w <= max_w && kid.h <= max_h).then(|| cur),
                    rail,
                );
            }
            cur = kid;
        }
        (None, rail)
    }

    unsafe fn locate_item(&self) -> Option<Node> {
        self.descend().0
    }

    // 在导航栏容器里找到各图标项，逐个查找数字角标，返回 (图标项, 未读状态)。
    unsafe fn scan_rail(&mut self) -> Option<(Node, Badge)> {
        let mut node = self.descend().1?;
        let (max_w, max_h) = (
            scale(MAX_ITEM_DIP.0, self.dpi),
            scale(MAX_ITEM_DIP.1, self.dpi),
        );
        // 图标栏可能套了几层容器：逐层向下，直到某层的子节点是图标大小的项。
        for _ in 0..8 {
            let kids = children(&node.acc, 64);
            let items: Vec<Node> = kids
                .iter()
                .filter(|k| k.w > 0 && k.w <= max_w && k.h > 0 && k.h <= max_h)
                .cloned()
                .collect();
            if !items.is_empty() {
                for item in items {
                    if let Some(badge @ (Badge::Count(_) | Badge::Dot)) =
                        badge_of_item(&item, self.dpi)
                    {
                        return Some((item, badge));
                    }
                }
                return None;
            }
            node = kids.into_iter().find(|k| k.w > 0 && k.w <= max_w)?;
        }
        None
    }
}

// 名称解析的纯逻辑部分可独立测试。
#[cfg(test)]
mod tests {
    use super::{parse_badge_name, Badge};

    #[test]
    fn badge_name_parses_counts_dots_and_empty() {
        assert_eq!(parse_badge_name("14"), Some(Badge::Count(14)));
        assert_eq!(parse_badge_name(" 99+ "), Some(Badge::Count(99)));
        assert_eq!(parse_badge_name("@3"), Some(Badge::Count(3)));
        assert_eq!(parse_badge_name("·"), Some(Badge::Dot));
        assert_eq!(parse_badge_name("   "), None);
    }
}
