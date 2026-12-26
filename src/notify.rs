use super::*;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::core::GUID;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows_sys::Win32::UI::Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER};

pub const PULSE: usize = 3;
pub const TRAY_INPUT: usize = 5;
pub const PULSE_STATE: u32 = WM_APP + 7;
pub const TRAY_FLASH_READY: u32 = WM_APP + 17;
const INTERVAL: u32 = 450;
const FLASH_POLL_INTERVAL: Duration = Duration::from_millis(220);

// 创建 32bpp 带 1px alpha=1（0.39% 肉眼全透明）的现代透明图标，确保 Windows 11 托盘整体闪灭。
unsafe fn blank_icon(base: HICON) -> HICON {
    let mut info = ICONINFO::default();
    let (w, h) = if GetIconInfo(base, &mut info) != 0 {
        let mut bitmap = BITMAP::default();
        let size = if GetObjectW(
            info.hbmColor,
            size_of::<BITMAP>() as _,
            (&mut bitmap as *mut BITMAP).cast(),
        ) != 0
        {
            (bitmap.bmWidth.max(16), bitmap.bmHeight.max(16))
        } else {
            (32, 32)
        };
        DeleteObject(info.hbmColor);
        DeleteObject(info.hbmMask);
        size
    } else {
        (32, 32)
    };
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() {
        return null_mut();
    }
    let dib = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let color = CreateDIBSection(dc, &dib, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    let mask_stride = (w as usize).div_ceil(16) * 2;
    let mask_bits = vec![0xffu8; mask_stride * h as usize];
    let mask = CreateBitmap(w, h, 1, 1, mask_bits.as_ptr().cast());
    let mut result = null_mut();
    if !color.is_null() && !mask.is_null() {
        if !ptr.is_null() {
            let pixels = std::slice::from_raw_parts_mut(ptr.cast::<u32>(), (w * h) as usize);
            pixels.fill(0);
            pixels[0] = 0x0100_0000;
        }
        let blank_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        result = CreateIconIndirect(&blank_info);
    }
    if !color.is_null() {
        DeleteObject(color);
    }
    if !mask.is_null() {
        DeleteObject(mask);
    }
    DeleteDC(dc);
    result
}

// 托盘图标专职整体闪烁，不再让任务栏按钮闪烁或切换主窗口图标。
struct PulseAvatar {
    id: u64,
    ptr: usize,
    size: i32,
    icon: HICON,
}

pub struct Pulse {
    base: HICON,
    blank: HICON,
    running: bool,
    lit: bool,
    avatars: Vec<PulseAvatar>,
    retired: Vec<HICON>,
    // cycle 指向下一次亮起要展示的头像，shown 是本次亮起正在展示的头像。
    cycle: usize,
    shown: usize,
}
impl Pulse {
    pub unsafe fn new() -> Self {
        let base = LoadIconW(GetModuleHandleW(null()), 101 as _);
        Self {
            base,
            blank: blank_icon(base),
            running: false,
            lit: false,
            avatars: Vec::new(),
            retired: Vec::new(),
            cycle: 0,
            shown: 0,
        }
    }
    pub fn icon(&self) -> HICON {
        if self.running && !self.avatars.is_empty() {
            if self.lit {
                self.avatars[self.shown.min(self.avatars.len() - 1)].icon
            } else if !self.blank.is_null() {
                self.blank
            } else {
                self.base
            }
        } else if self.lit && !self.blank.is_null() {
            self.blank
        } else {
            self.base
        }
    }
    pub fn state_bits(&self) -> isize {
        (self.running as isize) | ((self.lit as isize) << 1)
    }
    pub fn tick(&mut self) {
        self.lit = self.running && !self.lit;
        if self.lit && !self.avatars.is_empty() {
            self.shown = self.cycle.min(self.avatars.len() - 1);
            self.cycle = (self.shown + 1) % self.avatars.len();
        }
    }
    pub unsafe fn sync(&mut self, w: HWND, pending: bool) {
        if pending == self.running {
            return;
        }
        self.running = pending;
        if pending {
            SetTimer(w, PULSE, INTERVAL, None);
        } else {
            KillTimer(w, PULSE);
        }
        self.cycle = 0;
        self.shown = 0;
        self.tick();
    }
    // 有未读的账号头像按未读排序轮流作为托盘图标；头像变化时只重建受影响的图标。
    pub unsafe fn sync_avatars(&mut self, items: &[ui::ItemView], size: i32) {
        let desired: Vec<(u64, usize, &std::sync::Arc<client::Avatar>)> = items
            .iter()
            .filter_map(|item| {
                item.account_avatar
                    .as_ref()
                    .map(|avatar| (item.id, std::sync::Arc::as_ptr(avatar) as usize, avatar))
            })
            .collect();
        let same = self.avatars.len() == desired.len()
            && self
                .avatars
                .iter()
                .zip(desired.iter())
                .all(|(icon, &(id, ptr, _))| {
                    icon.id == id && icon.ptr == ptr && icon.size == size
                });
        if same {
            return;
        }
        // 托盘可能短暂引用旧 HICON，延迟销毁并限制保留数量，避免切换瞬间图标空白或长期积累。
        for old in self.avatars.drain(..) {
            if self.retired.len() >= 32 {
                let stale = self.retired.remove(0);
                DestroyIcon(stale);
            }
            self.retired.push(old.icon);
        }
        self.cycle = 0;
        self.shown = 0;
        for (id, ptr, avatar) in desired {
            let icon = create_avatar_icon(avatar, size);
            if !icon.is_null() {
                self.avatars.push(PulseAvatar {
                    id,
                    ptr,
                    size,
                    icon,
                });
            }
        }
    }
}
impl Drop for Pulse {
    fn drop(&mut self) {
        unsafe {
            if !self.blank.is_null() {
                DestroyIcon(self.blank);
            }
            for avatar in self.avatars.drain(..) {
                DestroyIcon(avatar.icon);
            }
            for icon in self.retired.drain(..) {
                DestroyIcon(icon);
            }
        }
    }
}

// 1:1 复刻 Kettu 的任务栏数字角标算法（#FF3B30 红圆 + 白色矢量抗锯齿数字，1..9 / 9+），
// 通过 Windows 标准 ITaskbarList3::SetOverlayIcon 叠加显示，与 Kettu 在本机任务栏位置和观感一致。
pub fn badge_label(count: u32) -> Option<String> {
    if count == 0 {
        None
    } else if count > 9 {
        Some("9+".into())
    } else {
        Some(count.to_string())
    }
}

fn arc_points(cx: f32, cy: f32, rx: f32, ry: f32, from: f32, to: f32) -> Vec<(f32, f32)> {
    let steps = ((to - from).abs() / 15.0).ceil().max(4.0) as usize;
    (0..=steps)
        .map(|i| {
            let deg = from + (to - from) * (i as f32) / (steps as f32);
            let rad = deg.to_radians();
            (cx + rx * rad.cos(), cy + ry * rad.sin())
        })
        .collect()
}

fn glyph_strokes(ch: char) -> Vec<Vec<(f32, f32)>> {
    match ch {
        '0' => vec![arc_points(0.3, 0.5, 0.22, 0.4, 0.0, 360.0)],
        '1' => vec![vec![(0.14, 0.22), (0.34, 0.1), (0.34, 0.9)]],
        '2' => {
            let mut pts = arc_points(0.3, 0.32, 0.22, 0.22, 200.0, 400.0);
            pts.push((0.08, 0.9));
            pts.push((0.52, 0.9));
            vec![pts]
        }
        '3' => vec![
            arc_points(0.28, 0.29, 0.2, 0.19, 210.0, 450.0),
            arc_points(0.28, 0.69, 0.23, 0.21, 270.0, 510.0),
        ],
        '4' => vec![vec![(0.42, 0.9), (0.42, 0.1), (0.06, 0.66), (0.56, 0.66)]],
        '5' => {
            let mut pts = vec![(0.5, 0.1), (0.14, 0.1), (0.12, 0.46)];
            pts.extend(arc_points(0.3, 0.64, 0.22, 0.26, 235.0, 515.0));
            vec![pts]
        }
        '6' => vec![
            arc_points(0.3, 0.66, 0.22, 0.24, 0.0, 360.0),
            arc_points(0.5, 0.62, 0.42, 0.52, 180.0, 260.0),
        ],
        '7' => vec![vec![(0.06, 0.1), (0.54, 0.1), (0.22, 0.9)]],
        '8' => vec![
            arc_points(0.3, 0.29, 0.19, 0.19, 0.0, 360.0),
            arc_points(0.3, 0.69, 0.23, 0.21, 0.0, 360.0),
        ],
        '9' => vec![
            arc_points(0.3, 0.34, 0.22, 0.24, 0.0, 360.0),
            arc_points(0.1, 0.38, 0.42, 0.52, 0.0, 80.0),
        ],
        '+' => vec![
            vec![(0.3, 0.27), (0.3, 0.73)],
            vec![(0.07, 0.5), (0.53, 0.5)],
        ],
        _ => vec![],
    }
}

fn dist_to_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len_sq = dx * dx + dy * dy;
    let t = if len_sq == 0.0 {
        0.0
    } else {
        (((px - a.0) * dx + (py - a.1) * dy) / len_sq).clamp(0.0, 1.0)
    };
    (px - (a.0 + t * dx)).hypot(py - (a.1 + t * dy))
}

// 渲染预乘 BGRA u32 像素（0xAARRGGBB），与 Win32 32bpp 透明图标内存布局完全一致。
pub fn render_badge_pixels(label: &str, size: i32) -> Vec<u32> {
    let s = size.max(16) as f32;
    let chars: Vec<char> = label.chars().collect();
    let glyph_h = s * if chars.len() > 1 { 0.46 } else { 0.56 };
    let glyph_w = glyph_h * 0.6;
    let gap = glyph_h * 0.04;
    let total_w = chars.len() as f32 * glyph_w + chars.len().saturating_sub(1) as f32 * gap;
    let left = (s - total_w) / 2.0;
    let top = (s - glyph_h) / 2.0;
    let half_stroke = glyph_h * 0.17 / 2.0;
    let mut segs: Vec<((f32, f32), (f32, f32))> = Vec::new();
    for (idx, ch) in chars.into_iter().enumerate() {
        let x0 = left + idx as f32 * (glyph_w + gap);
        for stroke in glyph_strokes(ch) {
            let pts: Vec<(f32, f32)> = stroke
                .into_iter()
                .map(|(x, y)| (x0 + x * glyph_h, top + y * glyph_h))
                .collect();
            for pair in pts.windows(2) {
                segs.push((pair[0], pair[1]));
            }
        }
    }
    let dim = size.max(16) as usize;
    let mut pixels = vec![0u32; dim * dim];
    let center = s / 2.0;
    let radius = s / 2.0 - 0.25;
    for y in 0..dim {
        for x in 0..dim {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let disc = (radius - (px - center).hypot(py - center) + 0.5).clamp(0.0, 1.0);
            if disc == 0.0 {
                continue;
            }
            let mut nearest = f32::INFINITY;
            for &(a, b) in &segs {
                nearest = nearest.min(dist_to_segment(px, py, a, b));
            }
            let ink = (half_stroke - nearest + 0.5).clamp(0.0, 1.0);
            // #FF3B30 -> #FFFFFF 按 ink 混合，再与圆盘抗锯齿 alpha 预乘。
            let r = 255.0 * disc;
            let g = (59.0 + (255.0 - 59.0) * ink) * disc;
            let b = (48.0 + (255.0 - 48.0) * ink) * disc;
            let a = (disc * 255.0).round() as u32;
            let ru = r.round() as u32;
            let gu = g.round() as u32;
            let bu = b.round() as u32;
            pixels[y * dim + x] = (a << 24) | (ru << 16) | (gu << 8) | bu;
        }
    }
    pixels
}

unsafe fn create_badge_icon(label: &str, size: i32) -> HICON {
    let dim = size.max(16);
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() {
        return null_mut();
    }
    let dib = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: dim,
            biHeight: -dim,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let color = CreateDIBSection(dc, &dib, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    let mask_stride = (dim as usize).div_ceil(16) * 2;
    let mask_bits = vec![0u8; mask_stride * dim as usize];
    let mask = CreateBitmap(dim, dim, 1, 1, mask_bits.as_ptr().cast());
    let mut result = null_mut();
    if !color.is_null() && !mask.is_null() {
        if !ptr.is_null() {
            let src = render_badge_pixels(label, dim);
            std::slice::from_raw_parts_mut(ptr.cast::<u32>(), (dim * dim) as usize)
                .copy_from_slice(&src);
        }
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        result = CreateIconIndirect(&info);
    }
    if !color.is_null() {
        DeleteObject(color);
    }
    if !mask.is_null() {
        DeleteObject(mask);
    }
    DeleteDC(dc);
    result
}

unsafe fn create_icon_from_bgra(pixels: &[u8], dim: i32) -> HICON {
    let dim = dim.max(16);
    let expected = (dim * dim * 4) as usize;
    if pixels.len() < expected {
        return null_mut();
    }
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() {
        return null_mut();
    }
    let dib = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: dim,
            biHeight: -dim,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let color = CreateDIBSection(dc, &dib, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    let mask_stride = (dim as usize).div_ceil(16) * 2;
    let mask_bits = vec![0u8; mask_stride * dim as usize];
    let mask = CreateBitmap(dim, dim, 1, 1, mask_bits.as_ptr().cast());
    let mut result = null_mut();
    if !color.is_null() && !mask.is_null() {
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr.cast::<u8>(), expected);
        }
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        result = CreateIconIndirect(&info);
    }
    if !color.is_null() {
        DeleteObject(color);
    }
    if !mask.is_null() {
        DeleteObject(mask);
    }
    DeleteDC(dc);
    result
}

// 有未读的账号托盘图标：账号头像 + 红色未读圆环，避免与普通在线头像混淆。
unsafe fn create_avatar_icon(avatar: &client::Avatar, size: i32) -> HICON {
    let dim_i = size.max(16);
    let dim = dim_i as usize;
    let mut pixels = avatar.circle(dim);
    if pixels.len() < dim * dim * 4 {
        return null_mut();
    }
    let center = dim as f32 / 2.0;
    let outer = center - 0.5;
    let ring = (dim as f32 * 0.12).max(1.5);
    for y in 0..dim {
        for x in 0..dim {
            let dist = (x as f32 + 0.5 - center).hypot(y as f32 + 0.5 - center);
            if dist <= outer && dist >= outer - ring {
                let p = (y * dim + x) * 4;
                pixels[p] = 0x23;
                pixels[p + 1] = 0x11;
                pixels[p + 2] = 0xE8;
                pixels[p + 3] = 0xFF;
            }
        }
    }
    create_icon_from_bgra(&pixels, dim_i)
}

// 系统原生 overlay 固定在右下角，不能单独定位上下两个标识。
// 只更新 Focus 主窗的图标，不改快捷方式、原生客户端或通知区图标。
unsafe fn platform_logo(pid: u32) -> HICON {
    use windows_sys::Win32::UI::Shell::ExtractIconExW;
    let Some(path) = client::process_image_path(pid) else { return null_mut() };
    let path = wide(&path.to_string_lossy());
    let mut large = null_mut();
    let mut small = null_mut();
    ExtractIconExW(path.as_ptr(), 0, &mut large, &mut small, 1);
    if large.is_null() { return small; }
    if !small.is_null() && small != large { DestroyIcon(small); }
    large
}

unsafe fn taskbar_composite(base: HICON, logo: HICON, label: Option<&str>) -> HICON {
    if base.is_null() || logo.is_null() { return null_mut(); }
    const N: i32 = 64;
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() { return null_mut(); }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: N, biHeight: -N, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB,
            ..Default::default()
        }, ..Default::default()
    };
    let mut bits = null_mut();
    let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if bmp.is_null() || bits.is_null() {
        if !bmp.is_null() { DeleteObject(bmp); }
        DeleteDC(dc);
        return null_mut();
    }
    let old = SelectObject(dc, bmp);
    let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (N*N) as usize);
    pixels.fill(0);
    let mut ok = DrawIconEx(dc, 0, 6, base, 52, 52, 0, null_mut(), DI_NORMAL) != 0;
    GdiFlush();
    // 浅色衬底使深色应用图标在深色任务栏上也能看清。
    for y in 32usize..64 {
        for x in 32usize..64 {
            if x.abs_diff(48usize).pow(2) + y.abs_diff(48usize).pow(2) <= 16*16 {
                pixels[y*64+x] = 0xffffffff;
            }
        }
    }
    ok &= DrawIconEx(dc, 33, 33, logo, 30, 30, 0, null_mut(), DI_NORMAL) != 0;
    GdiFlush();
    if let Some(label) = label {
        for (i, color) in render_badge_pixels(label, 31).into_iter().enumerate() {
            if color >> 24 != 0 {
                pixels[(i / 31)*64 + 33 + i%31] = color;
            }
        }
    }
    let icon = if ok {
        create_icon_from_bgra(std::slice::from_raw_parts(bits.cast(), (N*N*4) as usize), N)
    } else { null_mut() };
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
    icon
}

// ---------------------------------------------------------------------------
// 任务栏分组标识
// ---------------------------------------------------------------------------

// 不设置时系统按程序路径给任务栏按钮分组：开始菜单里指向同一程序的快捷方式会把自己的
// 静态图标套到整组按钮上，盖掉 TaskbarBadge 合成的动态图标。使用独立标识后，任务栏
// 始终读取主窗口当前的图标。系统要求不超过 128 个字符且不含空格。
pub const TASKBAR_APP_ID: &str = "Focus-IM.TaskbarButton";

// propkey.h 里 System.AppUserModel.* 的属性键；windows crate 没有导出这组常量。
const fn app_user_model_key(pid: u32) -> windows::Win32::Foundation::PROPERTYKEY {
    windows::Win32::Foundation::PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
        pid,
    }
}
const PKEY_APP_ID: windows::Win32::Foundation::PROPERTYKEY = app_user_model_key(5);
const PKEY_RELAUNCH_COMMAND: windows::Win32::Foundation::PROPERTYKEY = app_user_model_key(2);
const PKEY_RELAUNCH_ICON: windows::Win32::Foundation::PROPERTYKEY = app_user_model_key(3);

// 用户把按钮固定到任务栏后，系统用这两项重新启动本程序并显示图标。
pub fn relaunch_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

pub fn relaunch_icon_resource(exe: &Path) -> String {
    format!("{},0", exe.display())
}

unsafe fn set_window_property(
    store: &windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore,
    key: &windows::Win32::Foundation::PROPERTYKEY,
    text: &str,
) -> windows::core::Result<()> {
    use std::mem::ManuallyDrop;
    use std::ptr::copy_nonoverlapping;
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PROPVARIANT, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::PWSTR;
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SetValue 会复制字符串；这份缓冲区随后由 PropVariantClear 用同一个堆释放。
    let buffer = windows::Win32::System::Com::CoTaskMemAlloc(size_of::<u16>() * units.len()) as *mut u16;
    if buffer.is_null() {
        return Err(windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
    }
    copy_nonoverlapping(units.as_ptr(), buffer, units.len());
    let mut value = PROPVARIANT::default();
    value.Anonymous.Anonymous = ManuallyDrop::new(PROPVARIANT_0_0 {
        vt: VT_LPWSTR,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: PROPVARIANT_0_0_0 {
            pwszVal: PWSTR(buffer),
        },
    });
    let result = store.SetValue(key, &value);
    let _ = PropVariantClear(&mut value);
    result
}

#[cfg(test)]
unsafe fn window_property(
    store: &windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore,
    key: &windows::Win32::Foundation::PROPERTYKEY,
) -> windows::core::Result<String> {
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Variant::VT_LPWSTR;
    let mut value: PROPVARIANT = store.GetValue(key)?;
    let text = if value.Anonymous.Anonymous.vt == VT_LPWSTR {
        value.Anonymous.Anonymous.Anonymous.pwszVal.to_string().unwrap_or_default()
    } else {
        String::new()
    };
    let _ = PropVariantClear(&mut value);
    Ok(text)
}

// 设置主窗口的任务栏分组标识，必须在窗口显示之前调用。提供 exe 时一并登记
// “固定到任务栏”所需的重新启动命令和图标。
pub unsafe fn set_taskbar_identity(host: HWND, exe: Option<&Path>) -> windows::core::Result<()> {
    set_taskbar_group(host, TASKBAR_APP_ID, exe)
}

// 同上，但由调用方指定分组标识（不超过 128 个字符，不含空格）。
pub unsafe fn set_taskbar_group(
    host: HWND,
    app_id: &str,
    exe: Option<&Path>,
) -> windows::core::Result<()> {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let store: IPropertyStore =
        SHGetPropertyStoreForWindow(windows::Win32::Foundation::HWND(host))?;
    set_window_property(&store, &PKEY_APP_ID, app_id)?;
    if let Some(exe) = exe {
        set_window_property(&store, &PKEY_RELAUNCH_COMMAND, &relaunch_command(exe))?;
        set_window_property(&store, &PKEY_RELAUNCH_ICON, &relaunch_icon_resource(exe))?;
    }
    store.Commit()
}

pub struct TaskbarBadge {
    client: Option<(u32, u64)>,
    logo: HICON,
    logo_retry: Option<Instant>,
    composite: HICON,
    previous: HICON,
    original: Option<HICON>,
    native_overlay: bool,
    face: Option<u32>,
    list: Option<windows::Win32::UI::Shell::ITaskbarList3>,
    cache: HashMap<(String, i32), HICON>,
    shown: u32,
    shown_size: i32,
}

impl TaskbarBadge {
    pub unsafe fn new() -> Self {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        Self {
            client: None,
            logo: null_mut(),
            logo_retry: None,
            composite: null_mut(),
            previous: null_mut(),
            original: None,
            native_overlay: false,
            face: None,
            list: None,
            cache: HashMap::new(),
            shown: 0,
            shown_size: 0,
        }
    }
    unsafe fn connect() -> Option<windows::Win32::UI::Shell::ITaskbarList3> {
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList};
        CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            .ok()
            .filter(|tb| tb.HrInit().is_ok())
    }

    // Electron 可直接通过 AddTab 重新注册按钮，即使窗口仍是 WS_CHILD。
    pub unsafe fn set_tab(&mut self, hwnd: HWND, visible: bool) {
        if self.list.is_none() {
            self.list = Self::connect();
        }
        if let Some(tb) = &self.list {
            let w = windows::Win32::Foundation::HWND(hwnd);
            let result = if visible {
                tb.AddTab(w)
            } else {
                tb.DeleteTab(w)
            };
            if result.is_err() {
                self.list = None;
            }
        }
    }

    pub unsafe fn set_client(&mut self, key: Option<(u32, u64)>) {
        self.refresh_client(key, Instant::now(), |pid| platform_logo(pid));
    }

    unsafe fn refresh_client(
        &mut self,
        key: Option<(u32, u64)>,
        now: Instant,
        extract: impl FnOnce(u32) -> HICON,
    ) {
        let changed = key != self.client;
        if !changed && !self.logo_retry.is_some_and(|due| now >= due) {
            return;
        }
        let logo = key.map_or(null_mut(), |(pid, _)| extract(pid));
        self.logo_retry = (key.is_some() && logo.is_null())
            .then(|| now + Duration::from_secs(3));
        if !changed && logo.is_null() {
            return;
        }
        self.client = key;
        self.face = None;
        self.shown_size = 0;
        if !self.logo.is_null() {
            DestroyIcon(self.logo);
        }
        self.logo = logo;
    }

    unsafe fn update_face(&mut self, host: HWND, unread: u32) {
        let count = unread.min(10);
        if self.face == Some(count) { return; }
        // 仅主窗使用自己的窗口类。缓存初始资源，不能把上次的角标再合成一遍。
        let base = *self.original.get_or_insert_with(|| GetClassLongPtrW(host, GCLP_HICON) as HICON);
        let new = taskbar_composite(base, self.logo, badge_label(count).as_deref());
        if !new.is_null() || !self.composite.is_null() {
            let big_icon = if new.is_null() { base } else { new };
            // 主窗以 WNDCLASSW 注册，默认小图标由系统从大图标生成。更换大图标
            // 会使旧的小图标句柄失效，恢复时传空值让系统重新生成。
            let small_icon = new;
            // 让按窗口和按类取图标的路径一致。移除最后一个账号时还原类的默认图标。
            SetClassLongPtrW(host, GCLP_HICON, big_icon as isize);
            SetClassLongPtrW(host, GCLP_HICONSM, small_icon as isize);
            SendMessageW(host, WM_SETICON, ICON_BIG as usize, big_icon as isize);
            SendMessageW(host, WM_SETICON, ICON_SMALL as usize, small_icon as isize);
        }
        // 保留上一帧到下次切换，避免异步查询还在使用刚被替换的窗口图标。
        if !self.previous.is_null() {
            DestroyIcon(self.previous);
        }
        self.previous = std::mem::replace(&mut self.composite, new);
        self.face = (self.logo.is_null() || !new.is_null()).then_some(count);
    }

    pub unsafe fn sync(&mut self, host: HWND, total_unread: u32) {
        let dpi = GetDpiForWindow(host).clamp(96, 480);
        let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        if self.shown == total_unread && self.shown_size == size && self.face.is_some() {
            return;
        }
        let changed = self.face != Some(total_unread.min(10));
        self.apply(host, total_unread, size);
        if changed && self.face.is_some() && IsWindowVisible(host) != 0 {
            // 首次接入、切号或数字变化可能与按钮创建重叠。合并突发变更，仅补交最终状态。
            SetTimer(host, TASKBAR_REFRESH_TIMER, 350, None);
        }
    }

    pub unsafe fn reapply(&mut self, host: HWND, total_unread: u32) {
        // 同一窗口重新加入任务栏时，Explorer 的按钮是新的，不能沿用旧按钮的显示缓存。
        self.face = None;
        let dpi = GetDpiForWindow(host).clamp(96, 480);
        let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        self.apply(host, total_unread, size);
    }

    unsafe fn apply(&mut self, host: HWND, total_unread: u32, size: i32) {
        self.update_face(host, total_unread);
        // Win11 可把系统叠加标放到右上角。仅在没有复合图标时用它兜底显示数字，
        // 避免双重标识，以及每次切号都向 Explorer 发送无意义的清空请求。
        let overlay_label = badge_label(total_unread).filter(|_| self.composite.is_null());
        if overlay_label.is_none() && !self.native_overlay {
            self.shown = total_unread;
            self.shown_size = size;
            return;
        }
        self.shown_size = 0;
        if self.list.is_none() {
            self.list = Self::connect();
        }
        let Some(tb) = &self.list else {
            return;
        };
        let whwnd = windows::Win32::Foundation::HWND(host);
        let icon = if let Some(label) = overlay_label {
            let key = (label.clone(), size);
            let icon = *self
                .cache
                .entry(key.clone())
                .or_insert_with(|| create_badge_icon(&label, size));
            if icon.is_null() {
                self.cache.remove(&key);
                return;
            }
            icon
        } else {
            null_mut()
        };
        let desc = wide(&format!("{total_unread} 条未读消息"));
        if tb
            .SetOverlayIcon(
                whwnd,
                windows::Win32::UI::WindowsAndMessaging::HICON(icon),
                if icon.is_null() {
                    windows::core::PCWSTR::null()
                } else {
                    windows::core::PCWSTR(desc.as_ptr())
                },
            )
            .is_ok()
        {
            self.native_overlay = !icon.is_null();
            self.shown = total_unread;
            self.shown_size = size;
        } else {
            self.list = None;
        }
    }
}

impl Drop for TaskbarBadge {
    fn drop(&mut self) {
        for icon in self.cache.values().copied().chain([self.logo, self.composite, self.previous]) {
            if !icon.is_null() {
                unsafe {
                    DestroyIcon(icon);
                }
            }
        }
    }
}

unsafe fn class(w: HWND) -> String {
    let mut name = [0u16; 128];
    let len = GetClassNameW(w, name.as_mut_ptr(), name.len() as i32);
    String::from_utf16_lossy(&name[..len as usize])
}

pub unsafe fn tray_owner(clients: &[Client], w: HWND) -> Option<usize> {
    let name = class(w);
    let kind = if name == "Electron_NotifyIconHostWindow" {
        Kind::Qq
    } else if name == "Lark_StatusTrayWindow" || name == "Chrome_StatusTrayWindow" {
        Kind::Feishu
    } else if name == "CTrayUIMgr_ClassName" {
        // 钉钉托盘宿主（同进程隐藏窗口，标题「钉钉」）。
        Kind::DingTalk
    } else if name.ends_with("TrayIconMessageWindowClass") {
        Kind::WeChat
    } else {
        return None;
    };
    let thread = GetWindowThreadProcessId(w, null_mut());
    let mut matches = clients.iter().enumerate().filter(|(_, c)| {
        c.kind == kind && GetWindowThreadProcessId(c.hwnd, null_mut()) == thread && c.valid()
    });
    // 同线程还有独立 QQ 时也不能将公共托盘信号分配给已接入的账号。
    let (i, c) = matches.next()?;
    (c.embedded.is_some() && matches.next().is_none()).then_some(i)
}

// 解析形如 "{F915B2DC-3F33-4112-8006-438F93D7A316}" 的 Windows GUID 字符串。
pub fn parse_guid(text: &str) -> Option<GUID> {
    let s = text.trim().trim_start_matches('{').trim_end_matches('}');
    let mut parts = s.split('-');
    let p1 = parts.next()?;
    let p2 = parts.next()?;
    let p3 = parts.next()?;
    let p4 = parts.next()?;
    let p5 = parts.next()?;
    if parts.next().is_some()
        || p1.len() != 8
        || p2.len() != 4
        || p3.len() != 4
        || p4.len() != 4
        || p5.len() != 12
    {
        return None;
    }
    let data1 = u32::from_str_radix(p1, 16).ok()?;
    let data2 = u16::from_str_radix(p2, 16).ok()?;
    let data3 = u16::from_str_radix(p3, 16).ok()?;
    let tail = format!("{p4}{p5}");
    let mut data4 = [0u8; 8];
    for i in 0..8 {
        data4[i] = u8::from_str_radix(&tail[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(GUID {
        data1,
        data2,
        data3,
        data4,
    })
}

unsafe fn reg_string(parent: HKEY, subkey: *const u16, value: *const u16) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut bytes = size_of_val(&buf) as u32;
    if RegGetValueW(
        parent,
        subkey,
        value,
        RRF_RT_REG_SZ,
        null_mut(),
        buf.as_mut_ptr().cast(),
        &mut bytes,
    ) != 0
    {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

#[derive(Default)]
struct TrayIds {
    wechat: Vec<GUID>,
    qq: Vec<u32>,
    feishu: Vec<u32>,
    dingtalk: Vec<u32>,
}

// 分开读取微信的 IconGuid 和各平台托盘图标的 UID，不能按托盘排列顺序混用。
unsafe fn tray_ids() -> TrayIds {
    let mut ids = TrayIds::default();
    let mut root: HKEY = null_mut();
    if RegOpenKeyExW(
        HKEY_CURRENT_USER,
        w!("Control Panel\\NotifyIconSettings"),
        0,
        KEY_READ,
        &mut root,
    ) != 0
    {
        return ids;
    }
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 128];
        let mut name_len = name.len() as u32;
        if RegEnumKeyExW(
            root,
            index,
            name.as_mut_ptr(),
            &mut name_len,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        ) != 0
        {
            break;
        }
        index += 1;
        let Some(exe) = reg_string(root, name.as_ptr(), w!("ExecutablePath")) else {
            continue;
        };
        let path = Path::new(&exe);
        let tray_bucket = if Kind::Qq.matches_path(path) {
            Some(&mut ids.qq)
        } else if Kind::Feishu.matches_path(path) {
            Some(&mut ids.feishu)
        } else if Kind::DingTalk.matches_path(path) {
            Some(&mut ids.dingtalk)
        } else {
            None
        };
        if let Some(bucket) = tray_bucket {
            let mut uid = 0u32;
            if RegGetValueW(
                root,
                name.as_ptr(),
                w!("UID"),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut uid as *mut u32).cast(),
                &mut 4,
            ) == 0
                && !bucket.contains(&uid)
            {
                bucket.push(uid);
            }
        }
        if !Kind::WeChat.matches_path(path) {
            continue;
        }
        if let Some(guid) =
            reg_string(root, name.as_ptr(), w!("IconGuid")).and_then(|s| parse_guid(&s))
        {
            if !ids.wechat.iter().any(|g: &GUID| {
                g.data1 == guid.data1
                    && g.data2 == guid.data2
                    && g.data3 == guid.data3
                    && g.data4 == guid.data4
            }) {
                ids.wechat.push(guid);
            }
        }
    }
    RegCloseKey(root);
    ids
}

#[derive(Clone, Copy)]
struct TrayClient {
    number: usize,
    kind: Kind,
    hwnd: usize,
    pid: u32,
    embedded: bool,
}

impl TrayClient {
    unsafe fn alive(self) -> bool {
        let mut pid = 0;
        GetWindowThreadProcessId(self.hwnd as HWND, &mut pid) != 0 && pid == self.pid
    }
}

// QQ/飞书系的图标属于 Electron/Chromium 托盘宿主窗口，钉钉是 CTrayUIMgr_ClassName 隐藏窗口。
// 线程或图标不唯一时只依赖窗口自己的角标。
unsafe fn chromium_tray_rect_snap(
    c: TrayClient,
    clients: &[TrayClient],
    uids: &[u32],
    owner_class: &str,
) -> Option<RECT> {
    unsafe extern "system" fn visit(w: HWND, data: LPARAM) -> i32 {
        let (name, out) = &mut *(data as *mut (&str, Vec<HWND>));
        if class(w) == *name {
            out.push(w);
        }
        1
    }
    let mut owners: Vec<HWND> = Vec::new();
    let thread = GetWindowThreadProcessId(c.hwnd as HWND, null_mut());
    if thread == 0 {
        return None;
    }
    let mut data = (owner_class, owners);
    EnumThreadWindows(thread, Some(visit), &mut data as *mut _ as _);
    owners = data.1;
    let [owner] = owners.as_slice() else {
        return None;
    };
    let owner_thread = GetWindowThreadProcessId(*owner, null_mut());
    let mut matches = clients.iter().filter(|other| {
        other.kind == c.kind
            && GetWindowThreadProcessId(other.hwnd as HWND, null_mut()) == owner_thread
            && other.alive()
    });
    let first = matches.next()?;
    if !first.embedded || matches.next().is_some() || first.number != c.number {
        return None;
    }
    let mut found = None;
    for &uid in uids {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as _,
            hWnd: *owner,
            uID: uid,
            ..Default::default()
        };
        let mut rect = RECT::default();
        if Shell_NotifyIconGetRect(&id, &mut rect) == 0
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            if found.is_some() {
                return None;
            }
            found = Some(rect);
        }
    }
    found
}

// 查询微信主窗口所在线程或进程的 Qt 托盘图标矩形（uID 路径）。
unsafe fn tray_rect_for_window(w: HWND) -> Option<RECT> {
    let mut pid = 0u32;
    let thread = GetWindowThreadProcessId(w, &mut pid);
    if thread == 0 {
        return None;
    }
    if let Some(r) = tray_rect_for_thread(thread) {
        return Some(r);
    }
    unsafe extern "system" fn visit_proc(hwnd: HWND, data: LPARAM) -> i32 {
        let (target_pid, result) = &mut *(data as *mut (u32, Option<RECT>));
        let mut wpid = 0;
        GetWindowThreadProcessId(hwnd, &mut wpid);
        if wpid != *target_pid || !class(hwnd).ends_with("TrayIconMessageWindowClass") {
            return 1;
        }
        for uid in [0u32, 1] {
            let id = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as _,
                hWnd: hwnd,
                uID: uid,
                ..Default::default()
            };
            let mut rect = RECT::default();
            if Shell_NotifyIconGetRect(&id, &mut rect) == 0
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                *result = Some(rect);
                return 0;
            }
        }
        1
    }
    let mut found = (pid, None);
    EnumWindows(
        Some(visit_proc),
        &mut found as *mut (u32, Option<RECT>) as _,
    );
    found.1
}

unsafe fn tray_rect_for_thread(thread: u32) -> Option<RECT> {
    unsafe extern "system" fn visit(w: HWND, data: LPARAM) -> i32 {
        if !class(w).ends_with("TrayIconMessageWindowClass") {
            return 1;
        }
        let result = &mut *(data as *mut Option<RECT>);
        for uid in [0u32, 1] {
            let id = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as _,
                hWnd: w,
                uID: uid,
                ..Default::default()
            };
            let mut rect = RECT::default();
            if Shell_NotifyIconGetRect(&id, &mut rect) == 0
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                *result = Some(rect);
                return 0;
            }
        }
        1
    }
    let mut found = None;
    EnumThreadWindows(thread, Some(visit), &mut found as *mut Option<RECT> as _);
    found
}

fn same_rect(a: RECT, b: RECT) -> bool {
    a.left == b.left && a.top == b.top && a.right == b.right && a.bottom == b.bottom
}

// 统一解析所有已嵌入微信的可见托盘矩形：先精确绑定 uID 图标，再按活 IconGuid 补齐多开微信。
unsafe fn wechat_tray_rects_snap(clients: &[TrayClient], guids: &[GUID]) -> Vec<(usize, RECT)> {
    let mut assigned = Vec::new();
    let mut unmatched = Vec::new();
    for &c in clients
        .iter()
        .filter(|c| c.kind == Kind::WeChat && c.embedded && c.alive())
    {
        if let Some(rect) = tray_rect_for_window(c.hwnd as HWND) {
            assigned.push((c.number, rect));
        } else {
            unmatched.push(c.number);
        }
    }
    if unmatched.is_empty() || guids.is_empty() {
        return assigned;
    }
    let mut guid_rects = Vec::new();
    for &guid in guids {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as _,
            hWnd: null_mut(),
            uID: 0,
            guidItem: guid,
        };
        let mut rect = RECT::default();
        if Shell_NotifyIconGetRect(&id, &mut rect) == 0
            && rect.right > rect.left
            && rect.bottom > rect.top
            && (rect.right - rect.left) <= 96
            && (rect.bottom - rect.top) <= 96
            && !assigned.iter().any(|&(_, r)| same_rect(r, rect))
            && !guid_rects.iter().any(|&r| same_rect(r, rect))
        {
            guid_rects.push(rect);
        }
    }
    guid_rects.sort_by_key(|r| (r.left, r.top));
    for (num, rect) in unmatched.into_iter().zip(guid_rects) {
        assigned.push((num, rect));
    }
    assigned
}

#[cfg(test)]
unsafe fn icon_at(w: HWND, point: POINT) -> Option<RECT> {
    tray_rect_for_window(w).filter(|rect| PtInRect(rect, point) != 0)
}

unsafe fn is_taskbar_surface(point: POINT) -> bool {
    let shell = GetAncestor(WindowFromPoint(point), GA_ROOT);
    matches!(
        class(shell).as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

// Windows 11 在折叠区关闭时，会把隐藏图标的位置统一报成通知区入口。
fn overflow_slot(icon: RECT, tray: RECT, rtl: bool) -> bool {
    if rtl {
        (tray.right - icon.right).abs() <= 2
    } else {
        (icon.left - tray.left).abs() <= 2
    }
}

unsafe fn is_overflow_button(rect: RECT) -> bool {
    let point = POINT {
        x: (rect.left + rect.right) / 2,
        y: (rect.top + rect.bottom) / 2,
    };
    let window = WindowFromPoint(point);
    let root = GetAncestor(window, GA_ROOT);
    if !matches!(
        class(root).as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return false;
    }
    let tray = FindWindowExW(root, null_mut(), w!("TrayNotifyWnd"), null());
    if tray.is_null() {
        return false;
    }
    let mut bounds = RECT::default();
    GetWindowRect(tray, &mut bounds) != 0
        && overflow_slot(
            rect,
            bounds,
            GetWindowLongW(tray, GWL_EXSTYLE) as u32 & WS_EX_LAYOUTRTL != 0,
        )
}

// QQ 通知图标颜色不固定。与上下边缘背景比较，折算成 20×20 的前景面积。
fn qq_ink(pixels: &[u32], width: usize) -> usize {
    let mut bg = [0usize; 3];
    for p in pixels[..width]
        .iter()
        .chain(&pixels[pixels.len() - width..])
    {
        for (v, channel) in bg.iter_mut().zip(p.to_le_bytes()) {
            *v += channel as usize;
        }
    }
    let bg = bg.map(|v| (v / (2 * width)) as u8);
    pixels
        .iter()
        .filter(|p| {
            p.to_le_bytes()
                .into_iter()
                .zip(bg)
                .any(|(a, b)| a.abs_diff(b) > 45)
        })
        .count()
        * 400
        / pixels.len()
}

unsafe fn tray_pixels(mut rect: RECT, kind: Kind) -> Option<usize> {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 || w > 96 || h > 96 {
        return None;
    }
    let center = POINT {
        x: (rect.left + rect.right) / 2,
        y: (rect.top + rect.bottom) / 2,
    };
    if !is_taskbar_surface(center) || is_overflow_button(rect) {
        return None;
    }
    // 钉钉托盘托盘矩形同 Chromium 一样是贴边槽位（40×60），只取居中图标区域。
    if kind.chromium() || kind == Kind::DingTalk {
        let side = w.min(h) * 5 / 8;
        if side < 10 {
            return None;
        }
        rect.left = center.x - side / 2;
        rect.top = center.y - side / 2;
        rect.right = rect.left + side;
        rect.bottom = rect.top + side;
    }
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let screen = GetDC(null_mut());
    if screen.is_null() {
        return None;
    }
    let mem = CreateCompatibleDC(screen);
    if mem.is_null() {
        ReleaseDC(null_mut(), screen);
        return None;
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr = null_mut();
    let bmp = CreateDIBSection(mem, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
    let mut result = None;
    if !bmp.is_null() {
        let old = SelectObject(mem, bmp);
        if BitBlt(mem, 0, 0, w, h, screen, rect.left, rect.top, SRCCOPY) != 0 {
            GdiFlush();
            let pixels = std::slice::from_raw_parts(ptr.cast::<u32>(), (w * h) as usize);
            result = Some(match kind {
                Kind::Qq | Kind::Feishu | Kind::DingTalk => qq_ink(pixels, w as usize),
                Kind::WeChat => pixels
                    .iter()
                    .filter(|p| {
                        let [b, g, r, _] = p.to_le_bytes();
                        g > 130 && g.saturating_sub(r) > 30 && g.saturating_sub(b) > 30
                    })
                    .count(),
            });
        }
        SelectObject(mem, old);
        DeleteObject(bmp);
    }
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);
    result
}

#[derive(Default)]
struct FlashState {
    number: usize,
    peak_ink: usize,
    last_visible: Option<Instant>,
    last_blank: Option<Instant>,
    ack_until: Option<Instant>,
    flashing: bool,
}

impl FlashState {
    fn feed(&mut self, ink: usize, now: Instant) -> Option<bool> {
        if ink >= 16 {
            self.peak_ink = self.peak_ink.max(ink);
        }
        let is_visible = ink >= (self.peak_ink / 2).max(16);
        let is_blank = (self.peak_ink >= 20
            && ink * 4 <= self.peak_ink
            && self.peak_ink.saturating_sub(ink) >= 20)
            || (self.peak_ink < 20 && ink <= 2);
        if is_visible {
            self.last_visible = Some(now);
        }
        if self.ack_until.is_some_and(|until| now < until) {
            return None;
        }
        if is_blank {
            self.last_blank = Some(now);
        }
        let seen_icon = self
            .last_visible
            .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(3200));
        let seen_blank = self
            .last_blank
            .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(3200));
        let active = seen_icon && seen_blank;
        if self.flashing != active {
            self.flashing = active;
            Some(active)
        } else {
            None
        }
    }
    fn acknowledge(&mut self, now: Instant) {
        self.flashing = false;
        self.last_blank = None;
        self.ack_until = Some(now + Duration::from_millis(1200));
    }
}

#[derive(Default)]
struct TrayFlashShared {
    clients: Vec<TrayClient>,
    states: Vec<FlashState>,
    rects: Vec<(usize, RECT)>,
    updates: Vec<(usize, bool)>,
    refresh_ids: bool,
    stop: bool,
}

pub struct TrayFlash {
    shared: Arc<(Mutex<TrayFlashShared>, Condvar)>,
}

impl Default for TrayFlash {
    fn default() -> Self {
        Self {
            shared: Arc::new((Mutex::new(TrayFlashShared::default()), Condvar::new())),
        }
    }
}

impl Drop for TrayFlash {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.stop = true;
            cvar.notify_one();
        }
    }
}

impl TrayFlash {
    pub fn start(host: HWND) -> Self {
        let owner = host as usize;
        let shared = Arc::new((Mutex::new(TrayFlashShared::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        std::thread::spawn(move || unsafe {
            let mut ids = TrayIds::default();
            let mut guids_at: Option<Instant> = None;
            let (lock, cvar) = &*bg;
            loop {
                let (clients, need_refresh) = {
                    let Ok(mut st) = lock.lock() else {
                        break;
                    };
                    while !st.stop && !st.clients.iter().any(|c| c.embedded) {
                        st = match cvar.wait(st) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if st.stop {
                        break;
                    }
                    let refresh = std::mem::take(&mut st.refresh_ids);
                    (st.clients.clone(), refresh)
                };

                if !badge::PAUSED.load(Ordering::Relaxed) {
                    if need_refresh
                        || guids_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
                    {
                        ids = tray_ids();
                        guids_at = Some(Instant::now());
                    }
                    let mut rects = wechat_tray_rects_snap(&clients, &ids.wechat);
                    for &c in clients
                        .iter()
                        .filter(|c| c.kind == Kind::Qq && c.embedded && c.alive())
                    {
                        if let Some(r) = chromium_tray_rect_snap(
                            c,
                            &clients,
                            &ids.qq,
                            "Electron_NotifyIconHostWindow",
                        ) {
                            rects.push((c.number, r));
                        }
                    }
                    for &c in clients
                        .iter()
                        .filter(|c| c.kind == Kind::Feishu && c.embedded && c.alive())
                    {
                        // 飞书系托盘宿主有时是 Lark_StatusTrayWindow，有时退化为 Chromium 原生窗口。
                        let found = ["Lark_StatusTrayWindow", "Chrome_StatusTrayWindow"]
                            .into_iter()
                            .find_map(|owner| {
                                chromium_tray_rect_snap(c, &clients, &ids.feishu, owner)
                            });
                        if let Some(r) = found {
                            rects.push((c.number, r));
                        }
                    }
                    for &c in clients
                        .iter()
                        .filter(|c| c.kind == Kind::DingTalk && c.embedded && c.alive())
                    {
                        if let Some(r) = chromium_tray_rect_snap(
                            c,
                            &clients,
                            &ids.dingtalk,
                            "CTrayUIMgr_ClassName",
                        ) {
                            rects.push((c.number, r));
                        }
                    }

                    let mut cursor = POINT::default();
                    let has_cursor = GetCursorPos(&mut cursor) != 0;
                    let mut samples = Vec::with_capacity(rects.len());
                    for &(number, rect) in &rects {
                        // 鼠标停在图标上时系统提示或悬停底色可能遮挡，跳过本帧采样避免误判。
                        if has_cursor && PtInRect(&rect, cursor) != 0 {
                            continue;
                        }
                        let Some(c) = clients.iter().find(|c| c.number == number) else {
                            continue;
                        };
                        if let Some(ink) = tray_pixels(rect, c.kind) {
                            samples.push((number, ink));
                        }
                    }

                    let now = Instant::now();
                    let notify = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        let st = &mut *guard;
                        if st.stop {
                            break;
                        }
                        st.states.retain(|s| {
                            st.clients.iter().any(|c| c.number == s.number && c.embedded)
                        });
                        let mut new_updates = Vec::new();
                        for &c in clients
                            .iter()
                            .filter(|c| (c.kind.chromium() || c.kind == Kind::DingTalk) && c.embedded)
                        {
                            if !rects.iter().any(|&(number, _)| number == c.number) {
                                if let Some(pos) =
                                    st.states.iter().position(|s| s.number == c.number)
                                {
                                    let was = st.states.remove(pos).flashing;
                                    if was {
                                        new_updates.push((c.number, false));
                                    }
                                }
                            }
                        }
                        for (number, ink) in samples {
                            if !st
                                .clients
                                .iter()
                                .any(|c| c.number == number && c.embedded)
                            {
                                continue;
                            }
                            let entry = if let Some(pos) =
                                st.states.iter().position(|s| s.number == number)
                            {
                                &mut st.states[pos]
                            } else {
                                st.states.push(FlashState {
                                    number,
                                    ..Default::default()
                                });
                                st.states.last_mut().unwrap()
                            };
                            if let Some(active) = entry.feed(ink, now) {
                                new_updates.push((number, active));
                            }
                        }
                        st.rects = rects;
                        let had = !new_updates.is_empty();
                        if had {
                            st.updates.extend(new_updates);
                        }
                        had
                    };
                    if notify {
                        PostMessageW(owner as HWND, TRAY_FLASH_READY, 0, 0);
                    }
                }

                let Ok(st) = lock.lock() else {
                    break;
                };
                if st.stop {
                    break;
                }
                if st.refresh_ids {
                    continue;
                }
                let _ = cvar.wait_timeout(st, FLASH_POLL_INTERVAL);
            }
        });
        Self { shared }
    }

    pub fn acknowledge(&mut self, number: usize) {
        let now = Instant::now();
        if let Ok(mut st) = self.shared.0.lock() {
            if let Some(entry) = st.states.iter_mut().find(|s| s.number == number) {
                entry.acknowledge(now);
            }
            st.updates.retain(|&(n, _)| n != number);
        }
    }

    pub fn forget(&mut self, number: usize) {
        if let Ok(mut st) = self.shared.0.lock() {
            st.states.retain(|s| s.number != number);
            st.rects.retain(|&(n, _)| n != number);
            st.updates.retain(|&(n, _)| n != number);
        }
    }

    pub fn refresh_ids(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.refresh_ids = true;
            cvar.notify_one();
        }
    }

    pub fn sync_clients(&mut self, clients: &[Client]) {
        let snap: Vec<TrayClient> = clients
            .iter()
            .map(|c| TrayClient {
                number: c.number,
                kind: c.kind,
                hwnd: c.hwnd as usize,
                pid: c.pid,
                embedded: c.embedded.is_some(),
            })
            .collect();
        let has_embedded = snap.iter().any(|c| c.embedded);
        let (lock, cvar) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.clients = snap;
            if !has_embedded {
                st.states.clear();
                st.rects.clear();
                st.updates.clear();
            } else {
                cvar.notify_one();
            }
        }
    }

    pub fn take_updates(&mut self) -> Vec<(usize, bool)> {
        if let Ok(mut st) = self.shared.0.lock() {
            std::mem::take(&mut st.updates)
        } else {
            Vec::new()
        }
    }

    pub fn cached_rects(&self) -> Vec<(usize, RECT)> {
        if let Ok(st) = self.shared.0.lock() {
            st.rects.clone()
        } else {
            Vec::new()
        }
    }
}

#[derive(Default)]
pub struct NativeClick {
    down: bool,
    target: Option<(usize, RECT)>,
}
impl NativeClick {
    pub fn forget(&mut self, number: usize) {
        if self.target.is_some_and(|(n, _)| n == number) {
            self.target = None;
        }
    }
    // 不拦截原生点击。只有指针位于系统托盘时检查主鼠标键，直接查后台线程维护的矩形快照，绝不在 UI 线程阻塞。
    pub unsafe fn poll(&mut self, clients: &[Client], tray: &TrayFlash) -> Option<usize> {
        let mut point = POINT::default();
        if GetCursorPos(&mut point) == 0 {
            return None;
        }
        if self.target.is_none() {
            let shell = GetAncestor(WindowFromPoint(point), GA_ROOT);
            if !matches!(
                class(shell).as_str(),
                "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "NotifyIconOverflowWindow"
                    | "TopLevelWindowForOverflowXamlIsland"
            ) {
                *self = Self::default();
                return None;
            }
        }
        let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        // 低位的“曾经按过”不带原始按下坐标，不能用于定位图标。
        let down = GetAsyncKeyState(button as i32) < 0;
        if self.down == down {
            return None;
        }
        self.down = down;
        if down {
            self.target = None;
            let mut found = None;
            for (number, rect) in tray.cached_rects() {
                if PtInRect(&rect, point) != 0 && !is_overflow_button(rect) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((number, rect));
                }
            }
            self.target = found;
            return None;
        }
        let (number, rect) = self.target.take()?;
        if PtInRect(&rect, point) == 0 || is_overflow_button(rect) {
            return None;
        }
        clients
            .iter()
            .position(|c| c.number == number && c.embedded.is_some() && c.valid())
    }
}

#[test]
fn hidden_icons_share_the_overflow_button() {
    let tray = RECT {
        left: 2134,
        top: 1392,
        right: 2560,
        bottom: 1440,
    };
    let arrow = RECT {
        right: 2166,
        ..tray
    };
    let icon = RECT {
        left: 2230,
        right: 2262,
        ..tray
    };
    assert!(overflow_slot(arrow, tray, false));
    assert!(!overflow_slot(icon, tray, false));
    assert!(overflow_slot(RECT { left: 2528, ..tray }, tray, true));
    assert!(!overflow_slot(icon, tray, true));
}

#[test]
fn blank_icon_preserves_alpha_transparency() {
    unsafe {
        let base = LoadIconW(null_mut(), IDI_APPLICATION);
        let blank = blank_icon(base);
        assert!(!blank.is_null());
        let dc = CreateCompatibleDC(null_mut());
        let dib = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as _,
                biWidth: 32,
                biHeight: -32,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = null_mut();
        let surf = CreateDIBSection(dc, &dib, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        let old = SelectObject(dc, surf);
        let pixels = std::slice::from_raw_parts_mut(ptr.cast::<u32>(), 32 * 32);
        pixels.fill(0xff10aa50);
        assert_ne!(DrawIconEx(dc, 0, 0, blank, 32, 32, 0, null_mut(), 3), 0);
        let changed = pixels.iter().filter(|&&p| p != 0xff10aa50).count();
        assert!(
            changed <= 1,
            "blank icon was not transparent: changed={changed}"
        );
        SelectObject(dc, old);
        DeleteObject(surf);
        DeleteDC(dc);
        DestroyIcon(blank);
    }
}

#[test]
fn taskbar_logo_retries_transient_failures_and_invalidates_on_switch() {
    unsafe {
        let mut badge = TaskbarBadge::new();
        let key = Some((23, 100));
        let now = Instant::now();
        badge.refresh_client(key, now, |_| null_mut());
        let due = badge.logo_retry.unwrap();
        badge.refresh_client(key, now, |_| panic!("retry too early"));
        badge.face = Some(0);
        badge.shown_size = 16;
        badge.refresh_client(key, due, |_| create_badge_icon("1", 32));
        assert!(!badge.logo.is_null() && badge.logo_retry.is_none());
        assert_eq!((badge.face, badge.shown_size), (None, 0));
        badge.refresh_client(key, due + Duration::from_secs(60), |_| panic!("already loaded"));
        badge.refresh_client(Some((23, 101)), due, |_| null_mut());
        assert!(badge.logo.is_null() && badge.logo_retry.is_some());
        badge.refresh_client(None, due, |_| panic!("no client"));
        assert!(badge.logo_retry.is_none());
    }
}

#[test]
fn taskbar_window_and_class_icons_refresh_and_restore_together() {
    unsafe {
        let module = GetModuleHandleW(null());
        let name = w!("FocusWindow.TaskbarIconTest");
        let base = LoadIconW(null_mut(), IDI_APPLICATION);
        let class = WNDCLASSW {
            hInstance: module,
            lpfnWndProc: Some(DefWindowProcW),
            lpszClassName: name,
            hIcon: base,
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let host = CreateWindowExW(0, name, null(), WS_POPUP, 0, 0, 8, 8,
            null_mut(), null_mut(), module, null());
        assert!(!host.is_null());
        let had_default_small = GetClassLongPtrW(host, GCLP_HICONSM) != 0;
        let mut tb = TaskbarBadge::new();
        tb.refresh_client(Some((7, 1)), Instant::now(), |_| create_badge_icon("2", 32));
        tb.sync(host, 0);
        let initial = tb.composite;
        assert!(!initial.is_null() && initial != base);
        tb.reapply(host, 0);
        assert_ne!(tb.composite, initial);
        for unread in [0, 1, 0] {
            tb.sync(host, unread);
            for (slot, kind) in [(GCLP_HICON, ICON_BIG), (GCLP_HICONSM, ICON_SMALL)] {
                assert_eq!(GetClassLongPtrW(host, slot), tb.composite as usize);
                assert_eq!(SendMessageW(host, WM_GETICON, kind as usize, 0), tb.composite as isize);
            }
        }
        tb.set_client(None);
        tb.sync(host, 0);
        assert_eq!(GetClassLongPtrW(host, GCLP_HICON), base as usize);
        let restored = GetClassLongPtrW(host, GCLP_HICONSM) as HICON;
        if had_default_small {
            assert!(!restored.is_null());
        }
        if !restored.is_null() {
            let copy = CopyIcon(restored);
            assert!(!copy.is_null());
            DestroyIcon(copy);
        }
        assert_eq!(SendMessageW(host, WM_GETICON, ICON_SMALL as usize, 0), 0);
        DestroyWindow(host);
        UnregisterClassW(name, module);
    }
}

#[test]
fn taskbar_badge_keeps_logo_when_count_changes() {
    unsafe {
        // 用纯色图标验证两个角标彼此独立，不依赖测试机器安装任何聊天客户端。
        let solid = |color: [u8; 4]| create_icon_from_bgra(&color.repeat(32 * 32), 32);
        let base = solid([220, 25, 25, 255]);
        let green = solid([10, 230, 20, 255]);
        let blue = solid([230, 55, 10, 255]);
        let dc = CreateCompatibleDC(null_mut());
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as _,
                biWidth: 64, biHeight: -64, biPlanes: 1, biBitCount: 32,
                ..Default::default()
            }, ..Default::default()
        };
        let mut ptr = null_mut();
        let surface = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
        assert!(!surface.is_null() && !ptr.is_null());
        let old = SelectObject(dc, surface);
        for (logo, color, label) in [
            (green, 0x14e60a, None),
            (green, 0x14e60a, Some("2")),
            (blue, 0x0a37e6, Some("2")),
            (blue, 0x0a37e6, Some("9+")),
        ] {
            let icon = taskbar_composite(base, logo, label);
            assert!(!icon.is_null());
            std::ptr::write_bytes(ptr.cast::<u32>(), 0, 64 * 64);
            assert_ne!(DrawIconEx(dc, 0, 0, icon, 64, 64, 0, null_mut(), DI_NORMAL), 0);
            GdiFlush();
            let pixels = std::slice::from_raw_parts(ptr.cast::<u32>(), 64 * 64);
            assert_eq!(pixels[48 * 64 + 48] & 0xffffff, color);
            let red = pixels[..32 * 64].iter().filter(|p| {
                let [b, g, r, _] = p.to_le_bytes();
                r > 200 && b < 100 && g < 100
            }).count();
            assert_eq!(red > 250, label.is_some());
            DestroyIcon(icon);
        }
        SelectObject(dc, old);
        DeleteObject(surface);
        DeleteDC(dc);
        for icon in [green, blue, base] { DestroyIcon(icon); }
    }
}

#[test]
fn badge_icon_rendering_and_overlay_api() {
    assert_eq!(badge_label(0), None);
    assert_eq!(badge_label(1).as_deref(), Some("1"));
    assert_eq!(badge_label(9).as_deref(), Some("9"));
    assert_eq!(badge_label(10).as_deref(), Some("9+"));
    assert_eq!(badge_label(99).as_deref(), Some("9+"));
    unsafe {
        for label in ["1", "5", "9+"] {
            let icon = create_badge_icon(label, 32);
            assert!(!icon.is_null());
            let dc = CreateCompatibleDC(null_mut());
            let dib = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as _,
                    biWidth: 32,
                    biHeight: -32,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut ptr = null_mut();
            let surf = CreateDIBSection(dc, &dib, DIB_RGB_COLORS, &mut ptr, null_mut(), 0);
            let old = SelectObject(dc, surf);
            let pixels = std::slice::from_raw_parts_mut(ptr.cast::<u32>(), 32 * 32);
            pixels.fill(0xff102030);
            assert_ne!(DrawIconEx(dc, 0, 0, icon, 32, 32, 0, null_mut(), 3), 0);
            // 四个角保持透明底色，中间存在红色圆盘与白色数字像素。
            assert_eq!(pixels[0] & 0xffffff, 0x102030);
            assert_eq!(pixels[31] & 0xffffff, 0x102030);
            let mut red = 0usize;
            let mut white = 0usize;
            for &p in pixels.iter() {
                let [b, g, r, _] = p.to_le_bytes();
                if r > 220 && g < 90 && b < 80 {
                    red += 1;
                }
                if r > 235 && g > 235 && b > 235 {
                    white += 1;
                }
            }
            assert!(red > 300, "badge '{label}' missing red disc ({red})");
            assert!(white > 30, "badge '{label}' missing white glyph ({white})");
            SelectObject(dc, old);
            DeleteObject(surf);
            DeleteDC(dc);
            DestroyIcon(icon);
        }
        // 验证 ITaskbarList3 COM 初始化与安全设置/清除。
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
        let mut tb = TaskbarBadge::new();
        tb.sync(w, 3);
        assert_eq!(tb.shown, 3, "Windows did not accept the overlay");
        tb.sync(w, 12);
        assert_eq!(tb.shown, 12);
        tb.sync(w, 0);
        assert_eq!(tb.shown, 0);
        // 在测试容器下面模拟客户端重新注册按钮，不操作任何真实应用的任务栏按钮。
        let child = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            null(),
            WS_CHILD,
            0,
            0,
            1,
            1,
            w,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!child.is_null());
        tb.set_tab(child, true);
        let added = tb.list.is_some();
        tb.set_tab(child, false);
        DestroyWindow(w);
        assert!(
            added && tb.list.is_some(),
            "taskbar rejected AddTab or DeleteTab"
        );
    }
}

#[test]
fn guid_parser_handles_notify_icon_settings_format() {
    let g = parse_guid("{F915B2DC-3F33-4112-8006-438F93D7A316}").unwrap();
    assert_eq!(g.data1, 0xF915_B2DC);
    assert_eq!(g.data2, 0x3F33);
    assert_eq!(g.data3, 0x4112);
    assert_eq!(g.data4, [0x80, 0x06, 0x43, 0x8F, 0x93, 0xD7, 0xA3, 0x16]);
    assert!(parse_guid("not-a-guid").is_none());
}

#[test]
fn qq_tray_contrast_and_blink() {
    for bg in [0x222324, 0xf4f3f5] {
        let mut pixels = vec![bg; 400];
        let blank = qq_ink(&pixels, 20);
        assert_eq!(blank, 0);
        for row in 3..17 {
            pixels[row * 20 + 4..row * 20 + 16].fill(0xf74c30);
        }
        let icon = qq_ink(&pixels, 20);
        assert_eq!(icon, 168);
        let mut state = FlashState::default();
        let t = Instant::now();
        assert_eq!(state.feed(icon, t), None);
        assert_eq!(state.feed(icon, t + Duration::from_secs(1)), None);
        assert_eq!(
            state.feed(blank, t + Duration::from_millis(1250)),
            Some(true)
        );
        assert_eq!(state.feed(icon, t + Duration::from_millis(1500)), None);
        assert_eq!(state.feed(icon, t + Duration::from_secs(5)), Some(false));
    }
}

#[test]
fn tray_flash_peak_and_retrigger() {
    let t0 = Instant::now();
    let mut s = FlashState::default();
    assert_eq!(s.feed(180, t0), None);
    assert_eq!(s.feed(175, t0 + Duration::from_millis(150)), None);
    assert_eq!(s.feed(12, t0 + Duration::from_millis(300)), Some(true));
    s.acknowledge(t0 + Duration::from_millis(400));
    assert_eq!(s.feed(10, t0 + Duration::from_millis(800)), None);
    let t2 = t0 + Duration::from_millis(1800);
    assert_eq!(s.feed(180, t2), None);
    assert_eq!(s.feed(8, t2 + Duration::from_millis(150)), Some(true));
    assert_eq!(s.feed(180, t2 + Duration::from_millis(3500)), Some(false));
}

#[test]
fn qt_tray_rectangle() {
    use windows_sys::Win32::UI::Shell::*;
    unsafe {
        let class = w!("FocusWindowTestTrayIconMessageWindowClass");
        let module = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: module,
            lpszClassName: class,
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&wc), 0);
        let owner = CreateWindowExW(
            0,
            class,
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        assert!(!owner.is_null());
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as _,
            hWnd: owner,
            uID: 0,
            uFlags: NIF_ICON,
            hIcon: LoadIconW(module, 101 as _),
            ..Default::default()
        };
        assert_ne!(Shell_NotifyIconW(NIM_ADD, &data), 0);
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as _,
            hWnd: owner,
            uID: 0,
            ..Default::default()
        };
        let mut rect = RECT::default();
        let status = Shell_NotifyIconGetRect(&id, &mut rect);
        let inside = icon_at(
            owner,
            POINT {
                x: (rect.left + rect.right) / 2,
                y: (rect.top + rect.bottom) / 2,
            },
        );
        let outside = icon_at(
            owner,
            POINT {
                x: rect.right + 2,
                y: rect.bottom + 2,
            },
        );
        Shell_NotifyIconW(NIM_DELETE, &data);
        DestroyWindow(owner);
        UnregisterClassW(class, module);
        assert!(outside.is_none());
        assert_eq!(inside.is_some(), status == 0);
        println!(
            "Qt tray rectangle visible={}, matched={}",
            status == 0,
            inside.is_some()
        );
    }
}

#[test]
fn taskbar_identity_sets_group_id_and_relaunch_info() {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    assert!(TASKBAR_APP_ID.len() <= 128 && !TASKBAR_APP_ID.contains(' '));
    let exe = Path::new(r"D:\Apps\Focus-IM.exe");
    assert_eq!(relaunch_command(exe), "\"D:\\Apps\\Focus-IM.exe\"");
    assert_eq!(relaunch_icon_resource(exe), "D:\\Apps\\Focus-IM.exe,0");
    unsafe {
        let module = GetModuleHandleW(null_mut());
        let name = w!("FocusWindow.TaskbarIdentityTest");
        assert_ne!(
            RegisterClassW(&WNDCLASSW {
                hInstance: module,
                lpfnWndProc: Some(DefWindowProcW),
                lpszClassName: name,
                ..Default::default()
            }),
            0
        );
        let host = CreateWindowExW(
            0,
            name,
            null(),
            WS_OVERLAPPED,
            0,
            0,
            64,
            48,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        assert!(!host.is_null());
        let read = |key: &PROPERTYKEY| -> String {
            let store: IPropertyStore =
                SHGetPropertyStoreForWindow(windows::Win32::Foundation::HWND(host)).unwrap();
            window_property(&store, key).unwrap()
        };
        assert_eq!(read(&PKEY_APP_ID), "");
        set_taskbar_identity(host, Some(exe)).unwrap();
        assert_eq!(read(&PKEY_APP_ID), TASKBAR_APP_ID);
        assert_eq!(read(&PKEY_RELAUNCH_COMMAND), relaunch_command(exe));
        assert_eq!(read(&PKEY_RELAUNCH_ICON), relaunch_icon_resource(exe));
        // 不提供 exe 时只更新分组标识，已有的重新启动信息保持不变。
        set_taskbar_identity(host, None).unwrap();
        assert_eq!(read(&PKEY_APP_ID), TASKBAR_APP_ID);
        assert_eq!(read(&PKEY_RELAUNCH_COMMAND), relaunch_command(exe));
        DestroyWindow(host);
    }
}
