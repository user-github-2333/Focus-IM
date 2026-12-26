use super::*;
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

pub struct TaskbarBadge {
    client: Option<(u32, u64)>,
    logo: HICON,
    composite: HICON,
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
            composite: null_mut(),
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
        if key == self.client { return; }
        self.client = key;
        self.face = None;
        self.shown_size = 0;
        if !self.logo.is_null() { DestroyIcon(self.logo); }
        self.logo = key.map_or(null_mut(), |(pid, _)| platform_logo(pid));
    }

    unsafe fn update_face(&mut self, host: HWND, unread: u32) {
        let count = unread.min(10);
        if self.face == Some(count) { return; }
        let base = GetClassLongPtrW(host, GCLP_HICON) as HICON;
        let new = taskbar_composite(base, self.logo, badge_label(count).as_deref());
        if !new.is_null() || !self.composite.is_null() {
            let icon = if new.is_null() { base } else { new };
            SendMessageW(host, WM_SETICON, ICON_BIG as usize, icon as isize);
            SendMessageW(host, WM_SETICON, ICON_SMALL as usize, icon as isize);
        }
        if !self.composite.is_null() { DestroyIcon(self.composite); }
        self.composite = new;
        self.face = Some(count);
    }

    pub unsafe fn sync(&mut self, host: HWND, total_unread: u32) {
        let dpi = GetDpiForWindow(host).clamp(96, 480);
        let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        if self.shown == total_unread && self.shown_size == size {
            return;
        }
        self.apply(host, total_unread, size);
    }

    pub unsafe fn reapply(&mut self, host: HWND, total_unread: u32) {
        let dpi = GetDpiForWindow(host).clamp(96, 480);
        let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        self.apply(host, total_unread, size);
    }

    unsafe fn apply(&mut self, host: HWND, total_unread: u32, size: i32) {
        self.update_face(host, total_unread);
        // Explorer 重建或按钮未就绪时可能失败，仅缓存成功的提交。
        self.shown_size = 0;
        if self.list.is_none() {
            self.list = Self::connect();
        }
        let Some(tb) = &self.list else {
            return;
        };
        let whwnd = windows::Win32::Foundation::HWND(host);
        // 复合图标已含右上角数字。取不到平台图标时保留 Windows 原生数字叠加。
        let icon = if let Some(label) = badge_label(total_unread).filter(|_| self.composite.is_null()) {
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
            self.shown = total_unread;
            self.shown_size = size;
        } else {
            self.list = None;
        }
    }
}

impl Drop for TaskbarBadge {
    fn drop(&mut self) {
        for icon in self.cache.values().copied().chain([self.logo, self.composite]) {
            if !icon.is_null() {
                unsafe {
                    DestroyIcon(icon);
                }
            }
        }
    }
}