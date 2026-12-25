// Windows Graphics Capture：飞书系客户端停靠在屏幕外时，从 DWM 合成结果读取其容器表面的最新帧。
// 只取合成后的像素，不向润工作发送 PrintWindow / WM_PRINT，因此不会阻塞它的 UI 线程。
// 同一份实现通过 `--probe-capture <容器窗口句柄> <输出目录> [秒数]` 在真机上做诊断验证。
use super::*;
use std::io::Write;
use windows::core::Interface;
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIResource, IDXGISurface};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::{
    Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
    Graphics::Capture::IGraphicsCaptureItemInterop,
};

unsafe fn create_d3d_device() -> windows::core::Result<ID3D11Device> {
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut dev = None;
        if D3D11CreateDevice(
            None,
            driver,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )
        .is_ok()
        {
            if let Some(d) = dev {
                return Ok(d);
            }
        }
    }
    Err(windows::core::Error::from_hresult(windows::core::HRESULT(
        0x80004005u32 as i32,
    )))
}

// 捕获一个顶层窗口的最新合成帧。对象在单个线程上使用；Drop 时结束捕获会话。
pub(crate) struct OffscreenCapture {
    context: ID3D11DeviceContext,
    _device: ID3D11Device,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    width: i32,
    height: i32,
    // 最近一帧的自有副本：窗口内容不变化时系统不再产生新帧，此时沿用上一帧。
    latest: Option<ID3D11Texture2D>,
    staging: Option<(ID3D11Texture2D, i32, i32)>,
}

impl Drop for OffscreenCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl OffscreenCapture {
    pub(crate) unsafe fn start(hwnd: HWND) -> windows::core::Result<Self> {
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem =
            interop.CreateForWindow(windows::Win32::Foundation::HWND(hwnd))?;
        let size = item.Size()?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x80070057u32 as i32,
            )));
        }
        let device = create_d3d_device()?;
        let context = device.GetImmediateContext()?;
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        // 以下两项在旧系统上没有对应接口，失败即可忽略。
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: 250 * 10_000,
        });
        session.StartCapture()?;
        Ok(Self {
            context,
            _device: device,
            _item: item,
            pool,
            session,
            width: size.Width,
            height: size.Height,
            latest: None,
            staging: None,
        })
    }

    pub(crate) fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.latest.is_some()
    }

    // 把已到达的新帧收入自有副本。返回 (取到的帧数, 帧尺寸是否仍与创建时一致)。
    pub(crate) unsafe fn pump(&mut self) -> (usize, bool) {
        let mut got = 0usize;
        let mut same_size = true;
        loop {
            let frame = match self.pool.TryGetNextFrame() {
                Ok(frame) => frame,
                Err(_) => break,
            };
            got += 1;
            if let Ok(size) = frame.ContentSize() {
                same_size &= size.Width == self.width && size.Height == self.height;
            }
            if let Ok(surface) = frame.Surface() {
                let texture = dxgi_texture_of(&surface);
                if let Some(texture) = texture {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    let mut recreate = true;
                    if let Some(cache) = &self.latest {
                        let mut have = D3D11_TEXTURE2D_DESC::default();
                        cache.GetDesc(&mut have);
                        recreate = have.Width != desc.Width
                            || have.Height != desc.Height
                            || have.Format != desc.Format
                            || have.SampleDesc.Count != desc.SampleDesc.Count;
                    }
                    if recreate {
                        desc.Usage = D3D11_USAGE_DEFAULT;
                        desc.BindFlags = 0;
                        desc.CPUAccessFlags = 0;
                        desc.MiscFlags = 0;
                        let mut cache = None;
                        if self
                            .context
                            .CreateTexture2D(&desc, None, Some(&mut cache))
                            .is_ok()
                        {
                            self.latest = cache.flatten();
                            self.staging = None;
                        }
                    }
                    if let Some(cache) = &self.latest {
                        self.context.CopyResource(cache, &texture);
                    }
                }
            }
            let _ = frame.Close();
            if got >= 8 {
                break;
            }
        }
        (got, same_size)
    }

    // 从最近一帧裁剪一块区域（窗口客户区物理像素坐标），返回 (BGRA 像素, 宽, 高)。
    pub(crate) unsafe fn crop(&mut self, l: i32, t: i32, r: i32, b: i32) -> Option<(Vec<u32>, i32, i32)> {
        let texture = self.latest.as_ref()?;
        let l = l.clamp(0, self.width);
        let t = t.clamp(0, self.height);
        let r = r.clamp(l, self.width);
        let b = b.clamp(t, self.height);
        if r <= l || b <= t {
            return None;
        }
        let (w, h) = (r - l, b - t);
        let fresh = match &self.staging {
            Some((_, sw, sh)) => *sw != w || *sh != h,
            None => true,
        };
        if fresh {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            self.context
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .ok()?;
            self.staging = staging.flatten().map(|s| (s, w, h));
        }
        let (staging, _, _) = self.staging.as_ref()?;
        let source_box = D3D11_BOX {
            left: l as u32,
            top: t as u32,
            front: 0,
            right: r as u32,
            bottom: b as u32,
            back: 1,
        };
        self.context
            .CopySubresourceRegion(staging, 0, 0, 0, 0, texture, 0, Some(&source_box));
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
        let mut out = Vec::with_capacity((w * h) as usize);
        let base = mapped.pData.cast::<u8>();
        for y in 0..h {
            let row = base.add(y as usize * mapped.RowPitch as usize).cast::<u32>();
            for x in 0..w {
                // 与屏幕 BitBlt 的结果保持一致：不带 alpha 通道。
                out.push(*row.add(x as usize) & 0x00ff_ffff);
            }
        }
        self.context.Unmap(staging, 0);
        Some((out, w, h))
    }
}

unsafe fn dxgi_texture_of(surface: &IDirect3DSurface) -> Option<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
    let dxgi_surface: IDXGISurface = access.GetInterface().ok()?;
    let resource: IDXGIResource = dxgi_surface.cast().ok()?;
    resource.GetResource(&mut 0).ok()
}

// =========================================================================
// 真机诊断：验证屏幕外容器能否被捕获、帧内容是否正确、捕获期间目标窗口的 UI 线程是否被阻塞。
// =========================================================================

#[derive(Default)]
struct LatStats {
    samples: usize,
    timeouts: usize,
    max_us: f64,
    sum_us: f64,
}

impl LatStats {
    fn add(&mut self, v: Option<f64>) {
        match v {
            Some(us) => {
                self.samples += 1;
                self.sum_us += us;
                self.max_us = self.max_us.max(us);
            }
            None => self.timeouts += 1,
        }
    }
    fn line(&self, label: &str) -> String {
        let avg = if self.samples > 0 {
            self.sum_us / self.samples as f64
        } else {
            0.0
        };
        format!(
            "\"{label}\": {{\"samples\": {}, \"timeouts\": {}, \"avg_us\": {avg:.1}, \"max_us\": {}}}",
            self.samples,
            self.timeouts,
            self.max_us as u64
        )
    }
}

unsafe fn ping(target: HWND) -> Option<f64> {
    let mut result = 0isize;
    let t = Instant::now();
    let ok = SendMessageTimeoutW(
        target,
        WM_NULL,
        0,
        0,
        SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG,
        1000,
        &mut result,
    );
    (ok != 0).then(|| t.elapsed().as_secs_f64() * 1e6)
}

// 容器下的第一个其它进程窗口，即被承载的客户端主窗口。
unsafe fn first_foreign_descendant(root: HWND) -> HWND {
    let me = std::process::id();
    let mut stack = vec![root];
    while let Some(w) = stack.pop() {
        let mut c = GetWindow(w, GW_CHILD);
        while !c.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(c, &mut pid);
            if pid != 0 && pid != me {
                return c;
            }
            stack.push(c);
            c = GetWindow(c, GW_HWNDNEXT);
        }
    }
    null_mut()
}

fn write_bmp(path: &str, pixels: &[u32], w: i32, h: i32) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    let row_bytes = (w * 4) as u32;
    let image_bytes = row_bytes.wrapping_mul(h as u32);
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&(54 + image_bytes).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&w.to_le_bytes());
    header.extend_from_slice(&(-h).to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&32u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&image_bytes.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    f.write_all(&header)?;
    for p in pixels {
        f.write_all(&p.to_le_bytes())?;
    }
    f.flush()
}

fn red_pixels(pixels: &[u32]) -> usize {
    pixels
        .iter()
        .filter(|&&p| {
            let (r, g, b) = ((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
            r >= 200 && g <= 90 && b <= 90
        })
        .count()
}

pub fn probe(args: &[String]) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Some(hwnd) = args.first().and_then(|s| s.parse::<usize>().ok()) else {
            eprintln!("usage: --probe-capture <container_hwnd> <out_dir> [seconds]");
            return;
        };
        let hwnd = hwnd as HWND;
        let out_dir = args.get(1).cloned().unwrap_or_else(|| ".".to_owned());
        let seconds: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(6);
        if std::fs::create_dir_all(&out_dir).is_err() {
            eprintln!("cannot create {out_dir}");
            return;
        }
        let report_path = format!("{out_dir}\\report.json");
        let mut report = String::new();
        let wr = |report: &str| {
            if let Ok(mut f) = std::fs::File::create(&report_path) {
                let _ = f.write_all(report.as_bytes());
            }
        };
        let client = first_foreign_descendant(hwnd);
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect);
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let _ = GetDpiForMonitor(
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            MDT_EFFECTIVE_DPI,
            &mut dpi_x,
            &mut dpi_y,
        );
        let dpi = dpi_x;
        let mut head = format!(
            "{{\n\"hwnd\": {}, \"client_hwnd\": {}, \"rect\": [{}, {}, {}, {}], \"visible\": {}, \"dpi\": {dpi}, ",
            hwnd as usize,
            client as usize,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            IsWindowVisible(hwnd)
        );
        let mut before = LatStats::default();
        if !client.is_null() {
            let end = Instant::now() + Duration::from_millis(1000);
            while Instant::now() < end {
                before.add(ping(client));
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let started = Instant::now();
        let mut capture = match OffscreenCapture::start(hwnd) {
            Ok(c) => c,
            Err(e) => {
                head.push_str(&format!(
                    "\"error\": \"{:?}\",\n{}", e.code().0 as u32, before.line("before")
                ));
                head.push_str("\n}\n");
                wr(&head);
                eprintln!("capture start failed: {e:?}");
                return;
            }
        };
        let start_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (w, h) = capture.size();
        head.push_str(&format!(
            "\"size\": [{w}, {h}], \"start_ms\": {start_ms:.1}, \"seconds\": {seconds},\n{}, ",
            before.line("before")
        ));
        report = head.clone();
        wr(&format!("{report}\n}}\n"));
        let mut during = LatStats::default();
        let mut frames = 0usize;
        let mut first_frame_ms: Option<f64> = None;
        let mut sizes_ok = true;
        let mut saved = Vec::new();
        let end = started + Duration::from_secs(seconds);
        let mut next_save = started + Duration::from_millis(300);
        let mut saved_index = 0usize;
        while Instant::now() < end {
            let (got, same) = capture.pump();
            frames += got;
            sizes_ok &= same;
            if first_frame_ms.is_none() && capture.has_frame() {
                first_frame_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            }
            if !client.is_null() {
                during.add(ping(client));
            }
            if Instant::now() >= next_save {
                if let Some((pixels, cw, ch)) = capture.crop(0, 0, w, h) {
                    let scale = dpi.max(96) as i32;
                    let px = |n: i32| (n * scale + 48) / 96;
                    let (l, t, r, b) = (px(0), px(100), px(190), px(140));
                    let mut roi_red = 0usize;
                    for y in t..b.min(ch) {
                        let row = &pixels[(y * cw + l) as usize..(y * cw + r.min(cw)) as usize];
                        roi_red += red_pixels(row);
                    }
                    let name = format!("frame_{saved_index}.bmp");
                    if write_bmp(&format!("{out_dir}\\{name}"), &pixels, cw, ch).is_ok() {
                        let mean = pixels.iter().map(|p| (p & 0xffffff) as u64).sum::<u64>() / pixels.len() as u64;
                        saved.push(format!(
                            "{{\"file\": \"{name}\", \"at_ms\": {}, \"roi_red\": {roi_red}, \"mean_rgb\": {mean}}}",
                            started.elapsed().as_secs_f64() * 1000.0
                        ));
                        saved_index += 1;
                    }
                }
                next_save += Duration::from_millis(1000);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let total_frames = frames;
        drop(capture);
        let mut after = LatStats::default();
        if !client.is_null() {
            let end = Instant::now() + Duration::from_millis(600);
            while Instant::now() < end {
                after.add(ping(client));
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        report.push_str(&format!(
            "\n\"frames\": {total_frames}, \"sizes_stable\": {sizes_ok}, \"first_frame_ms\": {}, ",
            first_frame_ms.map_or("null".to_owned(), |v| format!("{v:.1}"))
        ));
        report.push_str(&during.line("during"));
        report.push_str(",\n");
        report.push_str(&after.line("after"));
        report.push_str(&format!(",\n\"saved\": [{}\n]\n}}\n", saved.join(",\n")));
        wr(&report);
        print!("{report}");
    }
}
