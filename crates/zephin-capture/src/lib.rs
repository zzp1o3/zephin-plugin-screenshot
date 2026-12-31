//! 单帧屏幕抓取（Windows Graphics Capture 路径）。
//!
//! 旧实现走 xcap 的 GDI `BitBlt(桌面 DC)`：它会强制 DWM 把当前帧回读到系统内存，
//! 硬件加速窗口/视频上会卡住合成器一拍，表现为截图瞬间整屏“卡一下”。
//! 这里改用 Windows.Graphics.Capture（WGC）：由合成器直接拷贝一帧到 GPU 纹理，
//! 再拷到 staging 纹理读回，不会打断桌面呈现；同时尽力关闭黄色捕获边框与光标。
//!
//! 调用方在失败时仍可回退到 xcap/GDI 旧路径（例如 Windows 10 不支持关闭边框）。
//! 进程须已声明 Per-Monitor V2 DPI 感知（两个插件入口都已设置）。

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// 抓取到的显示器画面（RGBA8，按物理像素）。
pub struct CapturedMonitor {
    /// 显示器左上角物理坐标（虚拟桌面坐标系）。
    pub origin: (i32, i32),
    /// 显示器 DPI 缩放（144dpi = 1.5）。
    pub scale: f32,
    pub width: u32,
    pub height: u32,
    /// 行优先 RGBA8888，长度 = width * height * 4。
    pub rgba: Vec<u8>,
}

fn capture_wgc(hmonitor: HMONITOR, width: u32, height: u32) -> Result<Vec<u8>, String> {
    unsafe {
        // 不在这里初始化 COM：覆盖层进程随后要由 winit 调用 OleInitialize(STA) 建窗口，
        // 这里若先 RoInitialize(MTA) 会导致 winit 的 OleInitialize 报 RPC_E_CHANGED_MODE 并 panic。
        // WGC / D3D11 的激活工厂在未显式初始化 COM 的 Win32 线程上也可用（与 xcap 一致）。

        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        let device = device.ok_or_else(|| "D3D11 设备为空".to_string())?;
        let context = context.ok_or_else(|| "D3D11 上下文为空".to_string())?;

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("IDXGIDevice: {e}"))?;
        let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
        let rt_device: IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| format!("IDirect3DDevice: {e}"))?;

        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("IGraphicsCaptureItemInterop: {e}"))?;
        let item: GraphicsCaptureItem = interop
            .CreateForMonitor(hmonitor)
            .map_err(|e| format!("CreateForMonitor: {e}"))?;
        let size = item.Size().map_err(|e| format!("item.Size: {e}"))?;

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &rt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            size,
        )
        .map_err(|e| format!("CreateFreeThreaded: {e}"))?;

        let (tx, rx) = mpsc::channel::<Result<Vec<u8>, String>>();
        let device_for_cb = device.clone();
        let context_for_cb = context.clone();
        let tx_for_cb = tx.clone();
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
                move |pool, _| {
                    let Some(pool) = pool.as_ref() else {
                        return Ok(());
                    };
                    match read_frame(pool, &device_for_cb, &context_for_cb, width, height) {
                        Ok(Some(bytes)) => {
                            let _ = tx_for_cb.send(Ok(bytes));
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = tx_for_cb.send(Err(err));
                        }
                    }
                    Ok(())
                },
            );
        let token = frame_pool
            .FrameArrived(&handler)
            .map_err(|e| format!("FrameArrived: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession: {e}"))?;
        // 关闭捕获边框需要在 Win11 上成功；Win10 会失败（此时调用方回退旧路径，
        // 避免出现黄色捕获边框）。光标不录入冻结图，与旧 GDI 路径一致。
        session
            .SetIsBorderRequired(false)
            .map_err(|e| format!("SetIsBorderRequired: {e}"))?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        session
            .StartCapture()
            .map_err(|e| format!("StartCapture: {e}"))?;

        let deadline = Instant::now() + Duration::from_millis(900);
        let result = loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break Err("WGC 等待首帧超时".to_string());
            };
            match rx.recv_timeout(remaining) {
                Ok(res) => break res,
                Err(RecvTimeoutError::Timeout) => break Err("WGC 等待首帧超时".to_string()),
                Err(RecvTimeoutError::Disconnected) => break Err("WGC 帧回调断开".to_string()),
            }
        };

        let _ = frame_pool.RemoveFrameArrived(token);
        let _ = session.Close();
        let _ = frame_pool.Close();
        result
    }
}

fn read_frame(
    pool: &Direct3D11CaptureFramePool,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    width: u32,
    height: u32,
) -> Result<Option<Vec<u8>>, String> {
    let frame = match pool.TryGetNextFrame() {
        Ok(frame) => frame,
        // 空错误表示当前还没有可用帧，等下一次 FrameArrived
        Err(e) if e.code() == windows::core::Error::empty().code() => return Ok(None),
        Err(e) => return Err(format!("TryGetNextFrame: {e}")),
    };
    let surface = frame.Surface().map_err(|e| format!("Surface: {e}"))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|e| format!("IDirect3DDxgiInterfaceAccess: {e}"))?;
    let source: ID3D11Texture2D = unsafe { access.GetInterface() }
        .map_err(|e| format!("GetInterface<ID3D11Texture2D>: {e}"))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { source.GetDesc(&mut desc) };
    if desc.Width < width || desc.Height < height {
        return Err(format!(
            "WGC 帧尺寸过小：{}x{} < {width}x{height}",
            desc.Width, desc.Height
        ));
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|e| format!("CreateTexture2D(staging): {e}"))?;
    let staging = staging.ok_or_else(|| "staging 纹理为空".to_string())?;

    let region = D3D11_BOX {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
        front: 0,
        back: 1,
    };
    unsafe {
        context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &source, 0, Some(&region));
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| format!("Map: {e}"))?;
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    {
        let src_base = mapped.pData as *const u32;
        let dst = rgba.as_mut_ptr() as *mut u32;
        let row_pitch_u32 = mapped.RowPitch as usize / 4;
        // 按 u32 整像素重排 BGRA → RGBA 并强制不透明 alpha，比逐字节快数倍
        for y in 0..height as usize {
            let src_row = unsafe { src_base.add(y * row_pitch_u32) };
            let dst_row = unsafe { dst.add(y * width as usize) };
            for x in 0..width as usize {
                let v = unsafe { *src_row.add(x) };
                let out = ((v & 0xFF) << 16) | (v & 0xFF00) | ((v >> 16) & 0xFF) | 0xFF00_0000;
                unsafe { *dst_row.add(x) = out };
            }
        }
    }
    unsafe { context.Unmap(&staging, 0) };
    let _ = frame.Close();
    let _ = staging;
    let _ = device;
    Ok(Some(rgba))
}

/// 抓取光标所在显示器的一帧画面（物理像素、RGBA）。
pub fn capture_monitor_under_cursor() -> Result<CapturedMonitor, String> {
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt).map_err(|e| format!("GetCursorPos: {e}"))?;
        capture_monitor_at_point(pt.x, pt.y)
    }
}

/// 抓取指定屏幕坐标所在显示器的一帧画面（物理像素、RGBA）。
pub fn capture_monitor_at_point(x: i32, y: i32) -> Result<CapturedMonitor, String> {
    unsafe {
        let pt = POINT { x, y };
        let hmonitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hmonitor.is_invalid() {
            return Err("未找到光标所在显示器".to_string());
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmonitor, &mut info).as_bool() {
            return Err("GetMonitorInfoW 失败".to_string());
        }
        let width = (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32;
        let height = (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32;
        if width == 0 || height == 0 {
            return Err("显示器尺寸为空".to_string());
        }
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
            .map_err(|e| format!("GetDpiForMonitor: {e}"))?;
        let scale = if dpi_x > 0 {
            dpi_x as f32 / 96.0
        } else {
            1.0
        };
        let rgba = capture_wgc(hmonitor, width, height)?;
        if rgba.len() != width as usize * height as usize * 4 {
            return Err("WGC 输出尺寸不匹配".to_string());
        }
        Ok(CapturedMonitor {
            origin: (info.rcMonitor.left, info.rcMonitor.top),
            scale,
            width,
            height,
            rgba,
        })
    }
}


// ---------------------------------------------------------------------------
// 常驻预热捕获会话：提前建好 D3D11 设备、WGC 帧池与会话并保持运行，
// 截图时只取现成一帧（对应 PixPin 的 prepareCapture 预热思路），
// 把每次抓屏的建会话/首帧等待开销省掉。
// ---------------------------------------------------------------------------

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC};

unsafe extern "system" fn warm_enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
    list.push(hmon.0 as isize);
    BOOL(1)
}

struct WarmWorker {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    _session: windows::Graphics::Capture::GraphicsCaptureSession,
    _item: GraphicsCaptureItem,
    frames_rx: mpsc::Receiver<()>,
    width: u32,
    height: u32,
}

impl WarmWorker {
    fn new(hmon: HMONITOR, width: u32, height: u32) -> Result<Self, String> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device = device.ok_or_else(|| "D3D11 设备为空".to_string())?;
            let context = context.ok_or_else(|| "D3D11 上下文为空".to_string())?;
            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("IDXGIDevice: {e}"))?;
            let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
            let rt_device: IDirect3DDevice = inspectable
                .cast()
                .map_err(|e| format!("IDirect3DDevice: {e}"))?;
            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| format!("IGraphicsCaptureItemInterop: {e}"))?;
            let item: GraphicsCaptureItem = interop
                .CreateForMonitor(hmon)
                .map_err(|e| format!("CreateForMonitor: {e}"))?;
            let size = item.Size().map_err(|e| format!("item.Size: {e}"))?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &rt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )
            .map_err(|e| format!("CreateFreeThreaded: {e}"))?;
            let (tx, rx) = mpsc::channel::<()>();
            let handler =
                TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
                    move |_pool, _| {
                        let _ = tx.send(());
                        Ok(())
                    },
                );
            let _token = pool
                .FrameArrived(&handler)
                .map_err(|e| format!("FrameArrived: {e}"))?;
            let session = pool
                .CreateCaptureSession(&item)
                .map_err(|e| format!("CreateCaptureSession: {e}"))?;
            // Win10 不支持关边框 → 失败则放弃预热，调用方回退单次抓取
            session
                .SetIsBorderRequired(false)
                .map_err(|e| format!("SetIsBorderRequired: {e}"))?;
            let _ = session.SetIsCursorCaptureEnabled(false);
            session
                .StartCapture()
                .map_err(|e| format!("StartCapture: {e}"))?;
            Ok(Self {
                device,
                context,
                pool,
                _session: session,
                _item: item,
                frames_rx: rx,
                width,
                height,
            })
        }
    }

    /// 丢掉帧池里积压的旧帧，返回最新一帧（没有则 None）。
    fn take_latest(&self) -> Option<windows::Graphics::Capture::Direct3D11CaptureFrame> {
        let mut latest = None;
        loop {
            match unsafe { self.pool.TryGetNextFrame() } {
                Ok(f) => {
                    if let Some(old) = latest.replace(f) {
                        drop(old);
                    }
                }
                Err(_) => break,
            }
        }
        latest
    }

    fn grab(&mut self) -> Result<Vec<u8>, String> {
        // 丢弃旧帧与积压的到达通知，直接取最新现成帧；没有就等下一帧（最长 ~120ms）
        while self.frames_rx.try_recv().is_ok() {}
        let deadline = Instant::now() + Duration::from_millis(120);
        let frame = loop {
            if let Some(f) = self.take_latest() {
                break f;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("WGC 等待帧超时".to_string());
            }
            match self.frames_rx.recv_timeout(remaining) {
                Ok(()) => {}
                Err(_) => return Err("WGC 等待帧超时".to_string()),
            }
        };
        // 用 take_latest 的最后一帧（上面取到的可能就是最旧积压，重新取最新）
        let frame = match self.take_latest() {
            Some(newer) => newer,
            None => frame,
        };
        let result = self.read_frame(&frame);
        let _ = frame.Close();
        result
    }

    fn read_frame(
        &self,
        frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    ) -> Result<Vec<u8>, String> {
        let width = self.width;
        let height = self.height;
        let surface = frame.Surface().map_err(|e| format!("Surface: {e}"))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| format!("IDirect3DDxgiInterfaceAccess: {e}"))?;
        let source: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| format!("GetInterface<ID3D11Texture2D>: {e}"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        if desc.Width < width || desc.Height < height {
            return Err(format!(
                "WGC 帧尺寸过小：{}x{} < {width}x{height}",
                desc.Width, desc.Height
            ));
        }
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: desc.SampleDesc,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|e| format!("CreateTexture2D(staging): {e}"))?;
        let staging = staging.ok_or_else(|| "staging 纹理为空".to_string())?;
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
            front: 0,
            back: 1,
        };
        unsafe {
            self.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, &source, 0, Some(&region));
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .map_err(|e| format!("Map: {e}"))?;
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        {
            let src_base = mapped.pData as *const u32;
            let dst = rgba.as_mut_ptr() as *mut u32;
            let row_pitch_u32 = mapped.RowPitch as usize / 4;
            for y in 0..height as usize {
                let src_row = unsafe { src_base.add(y * row_pitch_u32) };
                let dst_row = unsafe { dst.add(y * width as usize) };
                for x in 0..width as usize {
                    let v = unsafe { *src_row.add(x) };
                    let out =
                        ((v & 0xFF) << 16) | (v & 0xFF00) | ((v >> 16) & 0xFF) | 0xFF00_0000;
                    unsafe { *dst_row.add(x) = out };
                }
            }
        }
        unsafe { self.context.Unmap(&staging, 0) };
        let _ = staging;
        Ok(rgba)
    }
}

struct WarmMonitor {
    origin: (i32, i32),
    scale: f32,
    width: u32,
    height: u32,
    req: Sender<mpsc::SyncSender<Result<Vec<u8>, String>>>,
    /// 最近一次抓帧是否成功（仅统计/调试用）。
    _busy: Arc<AtomicBool>,
}

/// 常驻 WGC 捕获会话（每块显示器一个后台线程），供热备截图进程反复取帧。
pub struct WarmCapture {
    monitors: Vec<WarmMonitor>,
}

impl WarmCapture {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut hmons: Vec<isize> = Vec::new();
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(warm_enum_monitor_proc),
                LPARAM(&mut hmons as *mut Vec<isize> as isize),
            );
            let mut monitors = Vec::new();
            let mut last_err = String::new();
            for hm in hmons {
                let hmon = HMONITOR(hm as *mut core::ffi::c_void);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                    continue;
                }
                let w = (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32;
                let h = (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32;
                if w == 0 || h == 0 {
                    continue;
                }
                let (mut dx, mut dy) = (0u32, 0u32);
                let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
                let scale = if dx > 0 { dx as f32 / 96.0 } else { 1.0 };
                let (req_tx, req_rx) =
                    mpsc::channel::<mpsc::SyncSender<Result<Vec<u8>, String>>>();
                let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
                let hm_addr = hm;
                let spawned = thread::Builder::new()
                    .name("zephin-warm-capture".into())
                    .spawn(move || {
                        let hmon = HMONITOR(hm_addr as *mut core::ffi::c_void);
                        let mut worker = match WarmWorker::new(hmon, w, h) {
                            Ok(w) => {
                                let _ = ready_tx.send(Ok(()));
                                w
                            }
                            Err(e) => {
                                let _ = ready_tx.send(Err(e));
                                return;
                            }
                        };
                        loop {
                            // 空闲时也丢弃旧帧，保持帧池流动
                            if let Some(f) = worker.take_latest() {
                                drop(f);
                            }
                            while worker.frames_rx.try_recv().is_ok() {}
                            match req_rx.recv_timeout(Duration::from_millis(4)) {
                                Ok(resp) => {
                                    let res = worker.grab();
                                    let _ = resp.send(res);
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    });
                if let Err(e) = spawned {
                    last_err = e.to_string();
                    continue;
                }
                match ready_rx.recv() {
                    Ok(Ok(())) => monitors.push(WarmMonitor {
                        origin: (info.rcMonitor.left, info.rcMonitor.top),
                        scale,
                        width: w,
                        height: h,
                        req: req_tx,
                        _busy: Arc::new(AtomicBool::new(false)),
                    }),
                    Ok(Err(e)) => last_err = e,
                    Err(e) => last_err = e.to_string(),
                }
            }
            if monitors.is_empty() {
                return Err(if last_err.is_empty() {
                    "没有可用的显示器捕获会话".to_string()
                } else {
                    last_err
                });
            }
            Ok(Self { monitors })
        }
    }

    /// 抓取光标所在显示器的当前画面（物理像素、RGBA）。
    pub fn capture_under_cursor(&self) -> Result<CapturedMonitor, String> {
        unsafe {
            let mut pt = POINT::default();
            GetCursorPos(&mut pt).map_err(|e| format!("GetCursorPos: {e}"))?;
            self.capture_at_point(pt.x, pt.y)
        }
    }

    /// 抓取指定屏幕坐标所在显示器的当前画面（物理像素、RGBA）。
    pub fn capture_at_point(&self, x: i32, y: i32) -> Result<CapturedMonitor, String> {
        let m = self
            .monitors
            .iter()
            .find(|m| {
                x >= m.origin.0
                    && x < m.origin.0 + m.width as i32
                    && y >= m.origin.1
                    && y < m.origin.1 + m.height as i32
            })
            .ok_or_else(|| "指定坐标不在已预热的显示器内".to_string())?;
            let (resp_tx, resp_rx) = mpsc::sync_channel(1);
            m.req
                .send(resp_tx)
                .map_err(|_| "捕获线程已退出".to_string())?;
            let rgba = resp_rx
                .recv_timeout(Duration::from_millis(400))
                .map_err(|_| "等待抓帧超时".to_string())??;
            if rgba.len() != m.width as usize * m.height as usize * 4 {
                return Err("WGC 输出尺寸不匹配".to_string());
            }
        Ok(CapturedMonitor {
            origin: m.origin,
            scale: m.scale,
            width: m.width,
            height: m.height,
            rgba,
        })
    }
}
