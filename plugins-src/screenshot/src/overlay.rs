//! 截图覆盖层：捕获鼠标所在显示器画面，全屏显示进行区域/窗口选择与标注，
//! 完成后复制到剪贴板、保存 PNG 或固定到屏幕。
//!
//! 导出复用 egui 渲染结果：隐藏界面控件后请求视口截图，再按选区裁剪，
//! 因此预览与导出（含文字、马赛克等）完全一致。

use std::process::{Command, Stdio};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
    ViewportCommand,
};
use image::RgbaImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
    SetForegroundWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
};
use zephin_ui::theme::{palette, shadow_card};
use zephin_ui::widgets::{SoftButton, tilt_slider};

use crate::annot::{Annotation, Shape, Tool, TOOL_GROUPS};
use crate::scroll::ScrollAxis;
use crate::smart::SmartSelector;
use crate::{ShotConfig, default_save_dir, expand_env};

const TOOLBAR_W: f32 = 1040.0;
/// 预热待命窗口停靠的屏幕外坐标（窗口保持 winit 可见，渲染/光标状态全程一致；不用 cloak）。
const OFFSCREEN_X: i32 = -30000;
const OFFSCREEN_Y: i32 = -30000;

/// 预热链路诊断日志（写入 data_dir/logs/screenshot-warm.log，便于用户复现后定位）。
fn warm_log(cfg: &ShotConfig, msg: &str) {
    let dir = cfg.data_dir.trim();
    if dir.is_empty() {
        return;
    }
    let path = std::path::PathBuf::from(dir).join("logs").join("screenshot-warm.log");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write as _;
        let _ = writeln!(f, "[{stamp}] {msg}");
    }
}

/// 强制把窗口带到前台并取得键盘焦点（AttachThreadInput 技巧；绕过 Windows 前台锁定）。
fn force_foreground(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
        use windows::Win32::System::Threading::AttachThreadInput;
        use windows::Win32::UI::Input::KeyboardAndMouse as kbm;
        unsafe {
        let target = HWND(hwnd as *mut core::ffi::c_void);
        let fg = GetForegroundWindow();
        let cur_tid = windows::Win32::System::Threading::GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let attached = fg_tid != 0
            && fg_tid != cur_tid
            && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        let _ = kbm::SetFocus(Some(target));
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
        }
    }

const TOOLBAR_H_EST: f32 = 240.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverlayMode {
    Region,
    Fullscreen,
    Record,
    Scroll,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SmartMode {
    SubElement,
    Window,
    Disabled,
}

fn swatches() -> [Color32; 9] {
    [
        Color32::from_rgb(245, 34, 45),
        Color32::from_rgb(250, 140, 22),
        Color32::from_rgb(250, 219, 20),
        Color32::from_rgb(82, 196, 26),
        Color32::from_rgb(19, 194, 194),
        Color32::from_rgb(22, 119, 255),
        Color32::from_rgb(114, 46, 209),
        Color32::from_rgb(255, 255, 255),
        Color32::from_rgb(20, 20, 20),
    ]
}

fn capture_monitor_under_cursor() -> Result<((i32, i32), f32, RgbaImage), String> {
    // 优先走 WGC（合成器拷贝，不阻塞 DWM，避免 GDI 桌面 BitBlt 让整屏卡一下）
    if let Ok(cap) = zephin_capture::capture_monitor_under_cursor() {
        if let Some(image) = RgbaImage::from_raw(cap.width, cap.height, cap.rgba) {
            if image.width() > 0 && image.height() > 0 {
                return Ok((cap.origin, cap.scale.max(0.25), image));
            }
        }
    }
    // 回退：旧 xcap/GDI 路径（Windows 10 等不支持关闭捕获边框的场景）
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let monitor = match xcap::Monitor::from_point(pt.x, pt.y) {
        Ok(m) => m,
        Err(_) => {
            let mut all = xcap::Monitor::all().map_err(|e| format!("枚举显示器失败: {e}"))?;
            if all.is_empty() {
                return Err("没有可用显示器".into());
            }
            all.remove(0)
        }
    };
    let origin = (monitor.x().unwrap_or(0), monitor.y().unwrap_or(0));
    let scale = monitor.scale_factor().unwrap_or(1.0).max(0.25);
    let image = monitor.capture_image().map_err(|e| format!("抓屏失败: {e}"))?;
    if image.width() == 0 || image.height() == 0 {
        return Err("抓屏结果为空".into());
    }
    Ok((origin, scale, image))
}

/// 抓取整个虚拟桌面（所有显示器拼接成一张物理像素图），用于跨显示器框选。
fn capture_virtual_desktop() -> Result<((i32, i32), f32, RgbaImage), String> {
    let monitors = xcap::Monitor::all().map_err(|e| format!("枚举显示器失败: {e}"))?;
    if monitors.is_empty() {
        return capture_monitor_under_cursor();
    }
    let mut rects = Vec::new();
    for m in &monitors {
        let (Ok(x), Ok(y), Ok(w), Ok(h)) = (m.x(), m.y(), m.width(), m.height()) else {
            continue;
        };
        if w == 0 || h == 0 {
            continue;
        }
        rects.push((m.clone(), x, y, w, h));
    }
    if rects.is_empty() {
        return capture_monitor_under_cursor();
    }
    let min_x = rects.iter().map(|r| r.1).min().unwrap_or(0);
    let min_y = rects.iter().map(|r| r.2).min().unwrap_or(0);
    let max_x = rects.iter().map(|r| r.1 + r.3 as i32).max().unwrap_or(min_x + 1);
    let max_y = rects.iter().map(|r| r.2 + r.4 as i32).max().unwrap_or(min_y + 1);
    let (vw, vh) = ((max_x - min_x).max(1) as u32, (max_y - min_y).max(1) as u32);
    let mut canvas = RgbaImage::from_pixel(vw, vh, image::Rgba([0, 0, 0, 255]));
    // 光标所在显示器的缩放因子作为覆盖层统一缩放基准（与窗口 DPI 对齐）
    let mut cursor = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cursor);
    }
    let mut scale = rects[0].0.scale_factor().unwrap_or(1.0).max(0.25);
    for (m, x, y, w, h) in &rects {
        if cursor.x >= *x
            && cursor.x < *x + *w as i32
            && cursor.y >= *y
            && cursor.y < *y + *h as i32
        {
            scale = m.scale_factor().unwrap_or(scale).max(0.25);
        }
    }
    for (m, x, y, w, h) in &rects {
        let img: RgbaImage = if let Ok(cap) =
            zephin_capture::capture_monitor_at_point(*x + *w as i32 / 2, *y + *h as i32 / 2)
        {
            match RgbaImage::from_raw(cap.width, cap.height, cap.rgba) {
                Some(img) => img,
                None => RgbaImage::new(1, 1),
            }
        } else {
            m.capture_image().unwrap_or_else(|_| RgbaImage::new(1, 1))
        };
        let ox = (*x - min_x) as i64;
        let oy = (*y - min_y) as i64;
        for (ix, iy, p) in img.enumerate_pixels() {
            let tx = ox + ix as i64;
            let ty = oy + iy as i64;
            if tx >= 0 && ty >= 0 && tx < vw as i64 && ty < vh as i64 {
                canvas.put_pixel(tx as u32, ty as u32, *p);
            }
        }
    }
    Ok(((min_x, min_y), scale, canvas))
}

/// 当前前台窗口的物理像素矩形（DWM 可见边框，排除自身进程）。
fn foreground_focus_target() -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == std::process::id() {
            return None;
        }
        let mut rect = RECT::default();
        let ext_ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if !ext_ok {
            let _ = GetWindowRect(hwnd, &mut rect);
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w < 8 || h < 8 {
            return None;
        }
        Some((rect.left, rect.top, w, h))
    }
}

/// 抓取指定屏幕坐标所在显示器（聚焦窗口用）。
fn capture_monitor_at_point(x: i32, y: i32) -> Result<((i32, i32), f32, RgbaImage), String> {
    let m = zephin_capture::capture_monitor_at_point(x, y)?;
    let img = RgbaImage::from_raw(m.width, m.height, m.rgba)
        .ok_or_else(|| "抓屏结果尺寸不匹配".to_string())?;
    Ok((m.origin, m.scale.max(0.25), img))
}

/// 读取上次选区（物理像素绝对坐标 x, y, w, h）。
fn read_last_selection(cfg: &ShotConfig) -> Option<(i32, i32, i32, i32)> {
    let dir = cfg.data_dir.trim();
    if dir.is_empty() {
        return None;
    }
    let path = std::path::PathBuf::from(dir).join("last_selection.json");
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some((
        v.get("x")?.as_i64()? as i32,
        v.get("y")?.as_i64()? as i32,
        v.get("w")?.as_i64()? as i32,
        v.get("h")?.as_i64()? as i32,
    ))
}

pub fn run_overlay(mode: &str, warm: bool) -> i32 {
    let cfg: ShotConfig = std::env::var("ZEPHIN_SHOT_CFG")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if !warm && cfg.delay_secs > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(cfg.delay_secs.clamp(0.0, 30.0)));
    }
    let focus_target = if !warm && mode == "focused" {
        foreground_focus_target()
    } else {
        None
    };
    // 预热模式：不抓屏，按光标所在显示器把窗口建在屏幕外并保持 winit 可见待命
    // （不用 DWM cloak；可见性状态全程一致，渲染循环与光标机制不受影响）。
    let (origin, scale, image) = if warm {
        match cursor_monitor_metrics() {
            Some((o, s, _w, _h)) => (o, s, RgbaImage::new(1, 1)),
            None => ((0, 0), 1.0, RgbaImage::new(1, 1)),
        }
    } else {
        let last_point = if mode == "last" {
            read_last_selection(&cfg).map(|(x, y, w, h)| (x + w / 2, y + h / 2))
        } else {
            None
        };
        let virtual_ok = matches!(mode, "region" | "fullscreen");
        let captured = match (focus_target, last_point) {
            (Some((x, y, w, h)), _) => capture_monitor_at_point(x + w / 2, y + h / 2),
            (_, Some((cx, cy))) => capture_monitor_at_point(cx, cy),
            _ if virtual_ok => match capture_virtual_desktop() {
                Ok(v) => Ok(v),
                Err(err) => {
                    eprintln!("Zephin 截图: 虚拟桌面抓取失败，回退单屏: {err}");
                    capture_monitor_under_cursor()
                }
            },
            _ => capture_monitor_under_cursor(),
        };
        match captured {
            Ok(v) => v,
            Err(err) => {
                eprintln!("Zephin 截图: {err}");
                return 2;
            }
        }
    };
    let iw = image.width() as f32;
    let ih = image.height() as f32;
    let pos = if warm {
        egui::pos2(OFFSCREEN_X as f32 / scale.max(0.1), OFFSCREEN_Y as f32 / scale.max(0.1))
    } else {
        egui::pos2(origin.0 as f32 / scale, origin.1 as f32 / scale)
    };
    let size = egui::vec2((iw / scale).max(1.0), (ih / scale).max(1.0));
    let overlay_mode = match mode {
        "fullscreen" => OverlayMode::Fullscreen,
        "record" => OverlayMode::Record,
        "scroll" => OverlayMode::Scroll,
        _ => OverlayMode::Region,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zephin 截图")
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_active(!warm)
            .with_position(pos)
            .with_inner_size(size)
            .with_visible(!warm),
        ..Default::default()
    };
    let dark = zephin_ui::theme::system_prefers_dark();
    let warm_slot: Arc<Mutex<Option<WarmShot>>> = Arc::new(Mutex::new(None));
    let warm_busy = Arc::new(AtomicBool::new(false));
    match eframe::run_native(
        "Zephin 截图",
        options,
        Box::new(move |cc| {
            zephin_ui::theme::apply_theme(&cc.egui_ctx, dark);
            zephin_ui::theme::install_fonts(&cc.egui_ctx);
            if warm {
                let rctx = cc.egui_ctx.clone();
                let rslot = warm_slot.clone();
                let rbusy = warm_busy.clone();
                let rcfg = cfg.clone();
                let _ = std::thread::Builder::new()
                    .name("zephin-shot-stdin".into())
                    .spawn(move || warm_shot_reader(rctx, rslot, rbusy, rcfg));
            }
            let mut app = ShotApp::new(
                &cc.egui_ctx,
                image,
                origin,
                scale,
                cfg,
                overlay_mode,
                warm,
                warm_slot,
                warm_busy,
            );
            if !warm {
                if let Some(rect) = focus_target {
                    app.apply_focus_rect(rect);
                } else if mode == "last" {
                    app.apply_last_selection();
                }
            }
            Ok(Box::new(app))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 截图窗口启动失败: {err}");
            1
        }
    }
}

/// 预热覆盖层的一次截图任务（stdin 触发线程写入，ui 线程取走）。
struct WarmShot {
    origin: (i32, i32),
    scale: f32,
    image: RgbaImage,
    mode: OverlayMode,
    focus_rect: Option<(i32, i32, i32, i32)>,
    last: bool,
}

/// 预热模式的 stdin 触发线程：宿主写 `shot <mode>` 后立即抓屏（复用常驻 WGC 会话），
/// 结果放入任务槽并唤醒 ui。待命窗口保持 winit 可见（停靠屏幕外），全程无 cloak。
fn warm_shot_reader(
    ctx: egui::Context,
    slot: Arc<Mutex<Option<WarmShot>>>,
    busy: Arc<AtomicBool>,
    cfg: ShotConfig,
) {
    use std::io::BufRead;
    let warm_cap = zephin_capture::WarmCapture::new().ok();
    let stdin = std::io::stdin();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let line = line.trim().to_string();
        let Some(rest) = line.strip_prefix("shot") else {
            continue;
        };
        let mode_s = rest.trim();
        warm_log(&cfg, &format!("stdin shot {mode_s}"));
        if busy.swap(true, Ordering::SeqCst) {
            // 上一张还没结束：忽略本次触发
            warm_log(&cfg, "busy, ignored");
            continue;
        }
        if cfg.delay_secs > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(cfg.delay_secs.clamp(0.0, 30.0)));
        }
        // 聚焦窗口：必须在覆盖层显示前取前台窗口，矩形供预置选区
        let focus_rect = if mode_s == "focused" {
            foreground_focus_target()
        } else {
            None
        };
        let cap_point = focus_rect.map(|(x, y, w, h)| (x + w / 2, y + h / 2));
        let last_point = if mode_s == "last" {
            read_last_selection(&cfg).map(|(x, y, w, h)| (x + w / 2, y + h / 2))
        } else {
            None
        };
        let grab = |cx: i32, cy: i32| -> Result<((i32, i32), f32, RgbaImage), String> {
            if let Some(wc) = warm_cap.as_ref() {
                match wc.capture_at_point(cx, cy) {
                    Ok(m) => {
                        return Ok((m.origin, m.scale, RgbaImage::from_raw(m.width, m.height, m.rgba)
                            .unwrap_or_else(|| RgbaImage::new(1, 1))));
                    }
                    Err(err) => {
                        eprintln!("Zephin 截图: 预热捕获失败，回退单次抓取: {err}");
                    }
                }
            }
            capture_monitor_at_point(cx, cy)
        };
        let cap = if mode_s == "fullscreen" {
            capture_virtual_desktop().or_else(|err| {
                eprintln!("Zephin 截图: 虚拟桌面抓取失败，回退单屏: {err}");
                match cap_point {
                    Some((cx, cy)) => grab(cx, cy),
                    _ => match warm_cap.as_ref() {
                        Some(wc) => wc.capture_under_cursor().map(|m| {
                            (m.origin, m.scale, RgbaImage::from_raw(m.width, m.height, m.rgba)
                                .unwrap_or_else(|| RgbaImage::new(1, 1)))
                        }),
                        None => capture_monitor_under_cursor(),
                    },
                }
            })
        } else if let Some((cx, cy)) = cap_point.or(last_point) {
            grab(cx, cy)
        } else {
            match warm_cap.as_ref() {
                Some(wc) => wc.capture_under_cursor().map(|m| {
                    (m.origin, m.scale, RgbaImage::from_raw(m.width, m.height, m.rgba)
                        .unwrap_or_else(|| RgbaImage::new(1, 1)))
                }),
                None => capture_monitor_under_cursor(),
            }
        };
        match cap {
            Ok((origin, scale, image)) => {
                let mode = match mode_s {
                    "fullscreen" => OverlayMode::Fullscreen,
                    "record" => OverlayMode::Record,
                    "scroll" => OverlayMode::Scroll,
                    _ => OverlayMode::Region,
                };
                if let Ok(mut g) = slot.lock() {
                    *g = Some(WarmShot {
                        origin,
                        scale,
                        image,
                        mode,
                        focus_rect,
                        last: mode_s == "last",
                    });
                }
                warm_log(&cfg, "captured, task queued");
                ctx.request_repaint();
            }
            Err(err) => {
                eprintln!("Zephin 截图: {err}");
                warm_log(&cfg, &format!("capture failed: {err}"));
                busy.store(false, Ordering::SeqCst);
            }
        }
    }
    // 宿主断开（stdin 关闭）→ 退出，避免留下孤儿进程
    std::process::exit(0);
}

/// 光标所在显示器的物理矩形原点、DPI 缩放与物理尺寸（预热窗口启动定位用）。
fn cursor_monitor_metrics() -> Option<((i32, i32), f32, u32, u32)> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let mut pt = windows::Win32::Foundation::POINT::default();
        windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt).ok()?;
        let hm = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hm.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hm, &mut info).as_bool() {
            return None;
        }
        let mut dpi_x = 0u32;
        let _ = GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_x);
        let scale = (dpi_x as f32 / 96.0).max(0.1);
        Some((
            (info.rcMonitor.left, info.rcMonitor.top),
            scale,
            (info.rcMonitor.right - info.rcMonitor.left) as u32,
            (info.rcMonitor.bottom - info.rcMonitor.top) as u32,
        ))
    }
}

#[derive(Clone)]
struct WinRect {
    rect: Rect,
    title: String,
    hwnd: isize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Handle {
    TL,
    TR,
    BL,
    BR,
    L,
    R,
    T,
    B,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AnnHandle {
    TL,
    T,
    TR,
    R,
    BR,
    B,
    BL,
    L,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NodeKind {
    Start,
    End,
    Ctrl,
}
fn is_node_edited(ann: &Annotation) -> bool {
    matches!(ann.shape, Shape::Arrow { .. } | Shape::Line { .. })
}
fn node_handles(ann: &Annotation) -> Vec<(NodeKind, Pos2)> {
    match &ann.shape {
        Shape::Arrow { a, b } => {
            let mut v = vec![(NodeKind::Start, *a), (NodeKind::End, *b)];
            if let Some((_, _, ctrl)) = ann.arrow_control() {
                v.push((NodeKind::Ctrl, ctrl));
            }
            v
        }
        Shape::Line { a, b } => vec![(NodeKind::Start, *a), (NodeKind::End, *b)],
        _ => Vec::new(),
    }
}
/// 选中元素旋转手柄的位置：元素本地包围框上边中点再向上偏移，并随元素一起旋转。
fn rotation_handle_pos(ann: &Annotation, painter: &egui::Painter) -> Pos2 {
    let lb = ann.local_bounds(painter);
    let pivot = ann.pivot(painter);
    let local = Pos2::new(pivot.x, lb.top() - 26.0);
    crate::annot::rot_pt(local, pivot, ann.rotation)
}

/// 旋转后的 8 向手柄位置（本地手柄坐标绕 pivot 旋转）。
fn rotated_handles(lb: Rect, pivot: Pos2, rot: f32) -> Vec<Pos2> {
    let local = [
        lb.left_top(),
        Pos2::new(lb.center().x, lb.top()),
        lb.right_top(),
        Pos2::new(lb.right(), lb.center().y),
        lb.right_bottom(),
        Pos2::new(lb.center().x, lb.bottom()),
        lb.left_bottom(),
        Pos2::new(lb.left(), lb.center().y),
    ];
    local
        .into_iter()
        .map(|p| crate::annot::rot_pt(p, pivot, rot))
        .collect()
}

fn dashes_polyline(painter: &egui::Painter, pts: &[Pos2], color: Color32, width: f32, dash: f32, gap: f32) {
    painter.extend(egui::Shape::dashed_line(&pts.to_vec(), Stroke::new(width, color), dash, gap));
}

fn hit_node_handle(ann: &Annotation, pos: Pos2, radius: f32) -> Option<NodeKind> {
    node_handles(ann)
        .into_iter()
        .find(|(_, p)| (*p - pos).length() <= radius + 2.0)
        .map(|(k, _)| k)
}

/// 标注元素编辑手柄：4 个角 + 4 条边中点（8 个）。
fn hit_ann_handle(rect: Rect, pos: Pos2, radius: f32) -> Option<AnnHandle> {
    let pts = [
        (AnnHandle::TL, rect.left_top()),
        (AnnHandle::T, Pos2::new(rect.center().x, rect.top())),
        (AnnHandle::TR, rect.right_top()),
        (AnnHandle::R, Pos2::new(rect.right(), rect.center().y)),
        (AnnHandle::BR, rect.right_bottom()),
        (AnnHandle::B, Pos2::new(rect.center().x, rect.bottom())),
        (AnnHandle::BL, rect.left_bottom()),
        (AnnHandle::L, Pos2::new(rect.left(), rect.center().y)),
    ];
    pts.into_iter()
        .find(|(_, p)| (*p - pos).length() <= radius + 2.0)
        .map(|(h, _)| h)
}

fn hit_handle(rect: Rect, pos: Pos2, radius: f32) -> Option<Handle> {
    let corners = [
        (Handle::TL, rect.left_top()),
        (Handle::TR, rect.right_top()),
        (Handle::BL, rect.left_bottom()),
        (Handle::BR, rect.right_bottom()),
    ];
    for (h, p) in corners {
        if (p - pos).length() <= radius + 2.0 {
            return Some(h);
        }
    }
    let edge = 5.0_f32;
    let within_x = pos.x >= rect.left() - edge && pos.x <= rect.right() + edge;
    let within_y = pos.y >= rect.top() - edge && pos.y <= rect.bottom() + edge;
    if within_x && (pos.y - rect.top()).abs() <= edge {
        return Some(Handle::T);
    }
    if within_x && (pos.y - rect.bottom()).abs() <= edge {
        return Some(Handle::B);
    }
    if within_y && (pos.x - rect.left()).abs() <= edge {
        return Some(Handle::L);
    }
    if within_y && (pos.x - rect.right()).abs() <= edge {
        return Some(Handle::R);
    }
    None
}

enum SelDrag {
    New { start: Pos2 },
    Move { start_ptr: Pos2, orig: Rect },
    Resize { handle: Handle, orig: Rect },
}

struct Drawing {
    start: Pos2,
    current: Pos2,
    points: Vec<Pos2>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    NewText,
    NewBubble,
    NewWatermark,
    Existing(usize),
}

struct TextEditState {
    pos: Pos2,
    text: String,
    color: Color32,
    font_size: f32,
    request_focus: bool,
    target: EditTarget,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    align: u8,
    text_bg: bool,
    text_stroke: bool,
}

struct Toast {
    text: String,
    error: bool,
    born: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportKind {
    Copy,
    Save,
    Pin,
    Ocr,
}

#[derive(Clone)]
struct SmartCand {
    rect: Rect,
    label: String,
}

#[derive(Clone)]
struct StyleSnapshot {
    color: Color32,
    width: f32,
    font_size: f32,
    dash: u8,
    filled: bool,
    arrow_kind: u8,
    radius: f32,
    mosaic_block: f32,
    font_bold: bool,
    font_italic: bool,
    font_underline: bool,
    font_strike: bool,
    font_align: u8,
    font_mono: bool,
    text_bg: bool,
    text_stroke: bool,
    opacity: f32,
}

impl StyleSnapshot {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "color": [self.color.r(), self.color.g(), self.color.b(), self.color.a()],
            "width": self.width, "font_size": self.font_size, "dash": self.dash,
            "filled": self.filled, "arrow_kind": self.arrow_kind,
            "radius": self.radius, "mosaic_block": self.mosaic_block,
            "font_bold": self.font_bold, "font_italic": self.font_italic,
            "font_underline": self.font_underline, "font_strike": self.font_strike,
            "font_align": self.font_align, "font_mono": self.font_mono,
            "text_bg": self.text_bg, "text_stroke": self.text_stroke,
            "opacity": self.opacity,
        })
    }
    fn from_json(v: &serde_json::Value) -> Self {
        let c = v.get("color").and_then(|a| a.as_array());
        let get_u8 = |i: usize, d: u8| c.and_then(|a| a.get(i)).and_then(|x| x.as_u64()).map(|x| x as u8).unwrap_or(d);
        Self {
            color: Color32::from_rgba_unmultiplied(get_u8(0, 245), get_u8(1, 34), get_u8(2, 45), get_u8(3, 255)),
            width: v.get("width").and_then(|x| x.as_f64()).unwrap_or(4.0) as f32,
            font_size: v.get("font_size").and_then(|x| x.as_f64()).unwrap_or(22.0) as f32,
            dash: v.get("dash").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
            filled: v.get("filled").and_then(|x| x.as_bool()).unwrap_or(false),
            arrow_kind: v.get("arrow_kind").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
            radius: v.get("radius").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
            mosaic_block: v.get("mosaic_block").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
            font_bold: v.get("font_bold").and_then(|x| x.as_bool()).unwrap_or(false),
            font_italic: v.get("font_italic").and_then(|x| x.as_bool()).unwrap_or(false),
            font_underline: v.get("font_underline").and_then(|x| x.as_bool()).unwrap_or(false),
            font_strike: v.get("font_strike").and_then(|x| x.as_bool()).unwrap_or(false),
            font_align: v.get("font_align").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
            font_mono: v.get("font_mono").and_then(|x| x.as_bool()).unwrap_or(false),
            text_bg: v.get("text_bg").and_then(|x| x.as_bool()).unwrap_or(false),
            text_stroke: v.get("text_stroke").and_then(|x| x.as_bool()).unwrap_or(false),
            opacity: v.get("opacity").and_then(|x| x.as_f64()).unwrap_or(1.0) as f32,
        }
    }
}

struct ShotApp {
    img: RgbaImage,
    tex: egui::TextureHandle,
    origin: (i32, i32),
    scale: f32,
    /// 当前窗口客户区逻辑尺寸到物理像素的实际比例（覆盖层实际显示尺寸计算）
    view_scale: f32,
    /// 是否已按物理像素精确摆放到虚拟桌面范围
    placed_window: bool,
    mode: OverlayMode,
    cfg: ShotConfig,
    windows: Vec<WinRect>,
    hover_window: Option<usize>,
    smart: SmartSelector,
    smart_mode: SmartMode,
    smart_candidates: Vec<SmartCand>,
    smart_index: usize,
    smart_anim: Option<Rect>,
    smart_last_request: Instant,
    wheel_accum: f32,
    last_frame_at: Instant,
    snap_x: Vec<f32>,
    snap_y: Vec<f32>,
    snap_guides: Vec<(bool, f32)>,
    press_candidate: Option<Rect>,
    smart_query_pos: Option<Pos2>,
    record_window: Option<(isize, String)>,
    scroll_axis: ScrollAxis,
    selection: Option<Rect>,
    /// 多区域选区：每个增/减区域（true=加选，false=减选），首个区域为 selection 本身
    region_ops: Vec<(Rect, bool)>,
    /// 正在拖拽新区域时：Some(true)=加选，Some(false)=减选，None=替换式新建
    sel_region_mode: Option<bool>,
    sel_drag: Option<SelDrag>,
    sel_drag_current: Pos2,
    tool: Tool,
    color: Color32,
    width: f32,
    font_size: f32,
    /// 后续绘制默认样式：线型 / 填充 / 箭头样式
    dash_style: u8,
    filled: bool,
    arrow_kind: u8,
    /// 当前符号种类（0 勾 / 1 叉 / 2 问号 / 3 叹号 / 4 星 / 5 箭头）
    symbol_kind: u8,
    /// 默认字体族：false 默认 / true 等宽
    font_mono: bool,
    /// 每个工具上次使用的默认样式
    tool_styles: Vec<(Tool, StyleSnapshot)>,
    /// 上次写入磁盘的工具栏偏好 JSON（用于变更检测，避免每帧重复写文件）
    prefs_saved: Option<String>,
    /// 文字样式默认值
    font_bold: bool,
    font_italic: bool,
    font_underline: bool,
    font_strike: bool,
    font_align: u8,
    text_bg: bool,
    text_stroke: bool,
    /// 矩形圆角默认半径
    radius: f32,
    /// 马赛克块大小默认值（0=自动）
    mosaic_block: f32,
    /// 聚光灯形状默认值：0 椭圆 / 1 矩形 / 2 圆角矩形 / 3 手绘
    spotlight_kind: u8,
    /// 选中文字类元素时的快捷输入框（单行实时编辑）
    quick_edit_active: Option<usize>,
    quick_focus: bool,
    /// 最近使用的颜色
    recent_colors: Vec<Color32>,
    /// OCR 异步识别
    ocr_busy: bool,
    ocr_rx: Option<mpsc::Receiver<Result<crate::ocr::OcrResult, String>>>,
    ocr_result: Option<crate::ocr::OcrResult>,
    ocr_text: String,
    ocr_panel: bool,
    annotations: Vec<Annotation>,
    /// 当前选中的标注元素（主选中，多选时为首个）
    selected_ann: Option<usize>,
    /// 多选附加的元素索引（不含 selected_ann）
    multi_sel: Vec<usize>,
    /// 多选整体拖动：(按下时各选中元素快照, 起始指针)
    group_drag: Option<(Vec<(usize, Annotation)>, Pos2)>,
    /// Ctrl 拖动框选元素矩形：(起点, 当前点)
    ann_marquee: Option<(Pos2, Pos2)>,
    /// 内部元素剪贴板
    ann_clipboard: Vec<Annotation>,
    /// 激光笔轨迹（仅交互预览，不参与导出）：(位置, 时间)
    laser: Vec<(Pos2, Instant)>,
    /// 新绘制元素的默认透明度
    opacity: f32,
    /// 透明度滑杆是否已在本次拖动中压入撤销点
    opacity_edit_active: bool,
    /// 正在拖动标注： (元素索引, 上一次指针位置)
    ann_drag: Option<(usize, Pos2)>,
    /// 正在通过 8 向手柄缩放标注： (元素索引, 手柄, 原始外接框, 起始指针, 原始标注副本)
    ann_resize: Option<(usize, AnnHandle, Rect, Pos2, Annotation)>,
    /// 正在拖拽箭头/直线节点：(元素索引, 节点, 原始标注副本)
    ann_node: Option<(usize, NodeKind, Annotation)>,
    /// 正在旋转元素：(元素索引, 旋转中心, 起始角, 起始旋转角, 原始标注副本)
    ann_rotate: Option<(usize, Pos2, f32, f32, Annotation)>,
    undo_stack: Vec<Vec<Annotation>>,
    redo_stack: Vec<Vec<Annotation>>,
    drawing: Option<Drawing>,
    editing: Option<TextEditState>,
    edit_rect: Rect,
    next_number: u32,
    toolbar_rect: Rect,
    /// 当前展开的工具组下拉菜单（TOOL_GROUPS 下标）
    tool_menu_open: Option<usize>,
    /// 上一帧工具组下拉菜单的区域（用于屏蔽穿透到画布）
    tool_menu_rect: Rect,
    /// 上一帧工具栏实际高度（用于把工具栏紧贴选区上下边摆放）
    toolbar_height: f32,
    toast: Option<Toast>,
    pending_export: Option<ExportKind>,
    export_started: Option<Instant>,
    shot_result: Option<Arc<Mutex<Option<Arc<egui::ColorImage>>>>>,
    shot_requested: bool,
    frozen: bool,
    first_frame: bool,
    shown: bool,
    hwnd_cache: isize,
    focus_until: Option<Instant>,
    /// 非绘制的测量用 egui Context（对齐/粘贴/碰撞测量）
    measure_ctx: Option<egui::Context>,
    /// 常驻预热模式：完成一次截图后把窗口停回屏幕外（保持可见）而不是退出进程
    warm: bool,
    /// 预热待命状态（窗口停靠屏幕外，等待下一次 shot 触发）
    idle: bool,
    /// 预热触发任务槽（stdin 线程写入，ui 线程取走）
    warm_slot: Arc<Mutex<Option<WarmShot>>>,
    /// 与 stdin 线程共享的忙碌标志
    warm_busy: Arc<AtomicBool>,
    /// 待应用的预热任务（等待窗口按目标尺寸完成布局后渲染）
    pending_shot: Option<WarmShot>,
    /// Win32 层窗口当前物理矩形（屏幕外/屏幕内跟踪）
    phys_win: Option<(i32, i32, i32, i32)>,
    /// 下一次显形的目标物理矩形（屏幕内）
    onscreen_geom: (i32, i32, i32, i32),
    /// 已在屏幕外渲染好完整画面，下一帧搬回屏幕显示
    reveal_pending: bool,
    /// 截图前的系统前台窗口（完成时归还焦点）
    prev_foreground: isize,
}

impl ShotApp {
    fn new(
        ctx: &egui::Context,
        image: RgbaImage,
        origin: (i32, i32),
        scale: f32,
        cfg: ShotConfig,
        mode: OverlayMode,
        warm: bool,
        warm_slot: Arc<Mutex<Option<WarmShot>>>,
        warm_busy: Arc<AtomicBool>,
    ) -> Self {
        let (w, h) = image.dimensions();
        let color_image = egui::ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            image.as_raw(),
        );
        let tex = ctx.load_texture("zephin_shot_bg", color_image, egui::TextureOptions::LINEAR);
        let logical = egui::vec2(w as f32 / scale.max(0.1), h as f32 / scale.max(0.1));
        let windows = collect_windows(origin, scale, logical);
        let smart_mode = if mode == OverlayMode::Record {
            SmartMode::Window
        } else {
            match cfg.smart_mode.as_str() {
                "window" => SmartMode::Window,
                "disabled" => SmartMode::Disabled,
                _ => SmartMode::SubElement,
            }
        };
        let selection = if mode == OverlayMode::Fullscreen {
            Some(Rect::from_min_size(Pos2::ZERO, logical))
        } else {
            None
        };
        let mut app = Self {
            img: image,
            tex,
            origin,
            scale,
            view_scale: scale,
            placed_window: false,
            mode,
            cfg,
            windows,
            hover_window: None,
            smart: SmartSelector::new(),
            smart_mode,
            smart_candidates: Vec::new(),
            smart_index: 0,
            smart_anim: None,
            smart_last_request: Instant::now() - Duration::from_secs(1),
            wheel_accum: 0.0,
            last_frame_at: Instant::now(),
            snap_x: Vec::new(),
            snap_y: Vec::new(),
            snap_guides: Vec::new(),
            press_candidate: None,
            smart_query_pos: None,
            record_window: None,
            scroll_axis: ScrollAxis::Vertical,
            selection,
            region_ops: selection.map(|r| vec![(r, true)]).unwrap_or_default(),
            sel_region_mode: None,
            sel_drag: None,
            sel_drag_current: Pos2::ZERO,
            tool: Tool::Move,
            color: Color32::from_rgb(245, 34, 45),
            width: 4.0,
            font_size: 22.0,
            dash_style: 0,
            filled: false,
            arrow_kind: 0,
            symbol_kind: 0,
            font_mono: false,
            tool_styles: Vec::new(),
            prefs_saved: None,
            font_bold: false,
            font_italic: false,
            font_underline: false,
            font_strike: false,
            font_align: 0,
            text_bg: false,
            text_stroke: false,
            radius: 0.0,
            mosaic_block: 0.0,
            spotlight_kind: 0,
            quick_edit_active: None,
            quick_focus: false,
            recent_colors: Vec::new(),
            ocr_busy: false,
            ocr_rx: None,
            ocr_result: None,
            ocr_text: String::new(),
            ocr_panel: false,
            annotations: Vec::new(),
            selected_ann: None,
            multi_sel: Vec::new(),
            group_drag: None,
            ann_marquee: None,
            ann_clipboard: Vec::new(),
            laser: Vec::new(),
            opacity: 1.0,
            opacity_edit_active: false,
            ann_drag: None,
            ann_resize: None,
            ann_node: None,
            ann_rotate: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            drawing: None,
            editing: None,
            edit_rect: Rect::NOTHING,
            next_number: 1,
            toolbar_rect: Rect::NOTHING,
            tool_menu_open: None,
            tool_menu_rect: Rect::NOTHING,
            toolbar_height: TOOLBAR_H_EST,
            toast: None,
            pending_export: None,
            export_started: None,
            shot_result: None,
            shot_requested: false,
            frozen: false,
            first_frame: true,
            shown: false,
            hwnd_cache: 0,
            focus_until: None,
            measure_ctx: None,
            warm,
            idle: warm,
            warm_slot,
            warm_busy,
            pending_shot: None,
            phys_win: None,
            onscreen_geom: (OFFSCREEN_X, OFFSCREEN_Y, 1, 1),
            reveal_pending: false,
            prev_foreground: 0,
        };
        let mut app = app;
        app.load_toolbar_prefs();
        app
    }

    fn snapshot_style(&self) -> StyleSnapshot {
        StyleSnapshot {
            color: self.color,
            width: self.width,
            font_size: self.font_size,
            dash: self.dash_style,
            filled: self.filled,
            arrow_kind: self.arrow_kind,
            radius: self.radius,
            mosaic_block: self.mosaic_block,
            font_bold: self.font_bold,
            font_italic: self.font_italic,
            font_underline: self.font_underline,
            font_strike: self.font_strike,
            font_align: self.font_align,
            font_mono: self.font_mono,
            text_bg: self.text_bg,
            text_stroke: self.text_stroke,
            opacity: self.opacity,
        }
    }

    fn apply_style_snapshot(&mut self, s: &StyleSnapshot) {
        self.color = s.color;
        self.width = s.width;
        self.font_size = s.font_size;
        self.dash_style = s.dash;
        self.filled = s.filled;
        self.arrow_kind = s.arrow_kind;
        self.radius = s.radius;
        self.mosaic_block = s.mosaic_block;
        self.font_bold = s.font_bold;
        self.font_italic = s.font_italic;
        self.font_underline = s.font_underline;
        self.font_strike = s.font_strike;
        self.font_align = s.font_align;
        self.font_mono = s.font_mono;
        self.text_bg = s.text_bg;
        self.text_stroke = s.text_stroke;
        self.opacity = s.opacity;
    }

    /// 工具栏样式记忆文件（跨多次截图保留上次使用的颜色/线宽/文字样式等）。
    fn toolbar_prefs_path(&self) -> Option<std::path::PathBuf> {
        let dir = self.cfg.data_dir.trim();
        if dir.is_empty() {
            return None;
        }
        Some(std::path::PathBuf::from(dir).join("toolbar_prefs.json"))
    }

    fn toolbar_prefs_json(&self) -> serde_json::Value {
        let recent: Vec<serde_json::Value> = self
            .recent_colors
            .iter()
            .map(|c| serde_json::json!([c.r(), c.g(), c.b(), c.a()]))
            .collect();
        let styles: Vec<serde_json::Value> = self
            .tool_styles
            .iter()
            .map(|(t, s)| serde_json::json!({ "tool": t.label(), "style": s.to_json() }))
            .collect();
        serde_json::json!({
            "style": self.snapshot_style().to_json(),
            "symbol_kind": self.symbol_kind,
            "spotlight_kind": self.spotlight_kind,
            "recent_colors": recent,
            "tool_styles": styles,
        })
    }

    fn load_toolbar_prefs(&mut self) {
        let Some(path) = self.toolbar_prefs_path() else { return; };
        let Ok(text) = std::fs::read_to_string(path) else { return; };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return; };
        if let Some(style) = v.get("style") {
            let snap = StyleSnapshot::from_json(style);
            self.apply_style_snapshot(&snap);
        }
        if let Some(k) = v.get("symbol_kind").and_then(|x| x.as_u64()) {
            self.symbol_kind = (k as u8).min(5);
        }
        if let Some(k) = v.get("spotlight_kind").and_then(|x| x.as_u64()) {
            self.spotlight_kind = (k as u8).min(3);
        }
        if let Some(arr) = v.get("recent_colors").and_then(|x| x.as_array()) {
            self.recent_colors = arr
                .iter()
                .filter_map(|c| {
                    let a = c.as_array()?;
                    let g = |i: usize, d: u8| {
                        a.get(i).and_then(|x| x.as_u64()).map(|x| x as u8).unwrap_or(d)
                    };
                    Some(Color32::from_rgba_unmultiplied(g(0, 245), g(1, 34), g(2, 45), g(3, 255)))
                })
                .take(8)
                .collect();
        }
        if let Some(arr) = v.get("tool_styles").and_then(|x| x.as_array()) {
            self.tool_styles = arr
                .iter()
                .filter_map(|item| {
                    let name = item.get("tool").and_then(|x| x.as_str())?;
                    let tool = Tool::ALL.iter().copied().find(|t| t.label() == name)?;
                    let style = item.get("style")?;
                    Some((tool, StyleSnapshot::from_json(style)))
                })
                .collect();
        }
    }

    /// 每帧检查工具栏偏好是否变化；有变化才写盘，实现跨截图会话的样式记忆。
    fn save_toolbar_prefs_if_changed(&mut self) {
        let text = self.toolbar_prefs_json().to_string();
        if self.prefs_saved.as_deref() == Some(text.as_str()) {
            return;
        }
        self.prefs_saved = Some(text.clone());
        let Some(path) = self.toolbar_prefs_path() else { return; };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, text);
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(self.annotations.clone());
        self.redo_stack.clear();
    }

    fn undo(&mut self) {
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_drag = None;
        self.ann_resize = None;
        if let Some(prev) = self.undo_stack.pop() {
            let cur = std::mem::replace(&mut self.annotations, prev);
            self.redo_stack.push(cur);
        }
    }

    fn redo(&mut self) {
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_drag = None;
        self.ann_resize = None;
        if let Some(next) = self.redo_stack.pop() {
            let cur = std::mem::replace(&mut self.annotations, next);
            self.undo_stack.push(cur);
        }
    }

    fn set_tool(&mut self, tool: Tool) {
        if self.tool == Tool::Text && tool != Tool::Text {
            self.commit_text();
        }
        if tool != Tool::Move {
            self.selected_ann = None;
            self.multi_sel.clear();
            self.group_drag = None;
            self.ann_marquee = None;
            self.ann_drag = None;
        }
        if self.tool != tool {
            // 记住每个工具上次的样式，切回时自动恢复
            let old = self.tool;
            let snap = self.snapshot_style();
            if let Some(entry) = self.tool_styles.iter_mut().find(|(t, _)| *t == old) {
                entry.1 = snap;
            } else {
                self.tool_styles.push((old, snap));
            }
            self.tool = tool;
            if let Some((_, snap)) = self.tool_styles.iter().find(|(t, _)| *t == tool).cloned() {
                self.apply_style_snapshot(&snap);
            }
        } else {
            self.tool = tool;
        }
    }

    fn apply_selection(&mut self, rect: Rect) {
        self.selection = Some(rect);
        self.region_ops = vec![(rect, true)];
        self.save_last_selection(rect);
        self.hover_window = None;
        self.smart_candidates.clear();
        self.smart_index = 0;
        self.smart_anim = None;
        self.annotations.clear();
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_drag = None;
        self.ann_resize = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.drawing = None;
        self.editing = None;
        self.next_number = 1;
        self.tool = Tool::Move;
    }

    /// 追加一个加选/减选区域并更新整体包围选区（保留已有标注）。
    fn add_region_op(&mut self, rect: Rect, add: bool) {
        if self.region_ops.is_empty() {
            if let Some(sel) = self.selection {
                self.region_ops.push((sel, true));
            }
        }
        if add {
            self.region_ops.push((rect, true));
            let mut bound = Rect::NOTHING;
            for (r, is_add) in &self.region_ops {
                if *is_add {
                    bound = bound.union(*r);
                }
            }
            if bound.is_finite() {
                self.selection = Some(bound);
                self.save_last_selection(bound);
            }
        } else {
            self.region_ops.push((rect, false));
        }
    }

    /// 应用预热任务：换图/换显示器/复位状态；本帧在屏幕外渲染完整画面，
    /// 下一帧开头由 reveal 搬回屏幕显示（上游“先渲染帧再显示”的时序原则）。
    fn apply_shot(&mut self, ctx: &egui::Context, hwnd: isize, shot: WarmShot) {
        let image = shot.image;
        let (w, h) = image.dimensions();
        let color_image = egui::ColorImage::from_rgba_premultiplied(
            [w as usize, h as usize],
            image.as_raw(),
        );
        self.tex.set(color_image, egui::TextureOptions::LINEAR);
        self.img = image;
        self.origin = shot.origin;
        self.scale = shot.scale;
        self.view_scale = shot.scale;
        self.mode = shot.mode;
        let logical = egui::vec2(w as f32 / self.scale.max(0.1), h as f32 / self.scale.max(0.1));
        self.windows = collect_windows(self.origin, self.scale, logical);
        self.smart_mode = if self.mode == OverlayMode::Record {
            SmartMode::Window
        } else {
            match self.cfg.smart_mode.as_str() {
                "window" => SmartMode::Window,
                "disabled" => SmartMode::Disabled,
                _ => SmartMode::SubElement,
            }
        };
        // 复位上一张截图残留的交互状态
        self.selection = if self.mode == OverlayMode::Fullscreen {
            Some(Rect::from_min_size(Pos2::ZERO, logical))
        } else {
            None
        };
        self.region_ops = self.selection.map(|r| vec![(r, true)]).unwrap_or_default();
        self.sel_region_mode = None;
        self.sel_drag = None;
        self.sel_drag_current = Pos2::ZERO;
        self.hover_window = None;
        self.smart_candidates.clear();
        self.smart_index = 0;
        self.smart_anim = None;
        self.smart_query_pos = None;
        self.press_candidate = None;
        self.record_window = None;
        self.scroll_axis = ScrollAxis::Vertical;
        self.wheel_accum = 0.0;
        self.last_frame_at = Instant::now();
        self.snap_x.clear();
        self.snap_y.clear();
        self.snap_guides.clear();
        self.annotations.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.drawing = None;
        self.editing = None;
        self.edit_rect = Rect::NOTHING;
        self.next_number = 1;
        self.ann_drag = None;
        self.ann_resize = None;
        self.ann_node = None;
        self.ann_rotate = None;
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_clipboard.clear();
        self.laser.clear();
        self.toolbar_rect = Rect::NOTHING;
        self.tool_menu_open = None;
        self.tool_menu_rect = Rect::NOTHING;
        self.toast = None;
        self.pending_export = None;
        self.export_started = None;
        self.shot_result = None;
        self.shot_requested = false;
        self.ocr_busy = false;
        self.ocr_rx = None;
        self.ocr_result = None;
        self.ocr_text.clear();
        self.ocr_panel = false;
        self.quick_edit_active = None;
        self.quick_focus = false;
        self.opacity_edit_active = false;
        self.frozen = false;
        // 记录截图前的系统前台窗口，完成时归还焦点
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && fg.0 as isize != hwnd {
                self.prev_foreground = fg.0 as isize;
            }
        }
        self.onscreen_geom = (self.origin.0, self.origin.1, w as i32, h as i32);
        // 确保窗口停靠屏幕外：本帧渲染新内容并 swap，下一帧开头搬回屏幕显示
        self.park_offscreen(hwnd);
        self.reveal_pending = true;
        warm_log(
            &self.cfg,
            &format!("apply shot {}x{} origin {:?}", w, h, self.origin),
        );
        if let Some(rect) = shot.focus_rect {
            self.apply_focus_rect(rect);
        }
        if shot.last {
            self.apply_last_selection();
        }
        ctx.request_repaint();
    }

    /// 把窗口停靠到屏幕外（保持 winit 可见状态，位置在可视区之外）。
    fn park_offscreen(&mut self, hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let (w, h) = self.img.dimensions();
        let target = (OFFSCREEN_X, OFFSCREEN_Y, w.max(1) as i32, h.max(1) as i32);
        if self.phys_win != Some(target) {
            unsafe {
                let _ = SetWindowPos(
                    HWND(hwnd as *mut core::ffi::c_void),
                    None,
                    target.0,
                    target.1,
                    target.2,
                    target.3,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            self.phys_win = Some(target);
        }
    }

    /// 完成一次截图：预热模式把窗口停回屏幕外待命，冷启动模式关闭进程。
    fn close_or_idle(&mut self, ctx: &egui::Context) {
        if self.warm {
            self.enter_idle(ctx);
        } else {
            self.close_or_idle(&ctx);
        }
    }

    /// 预热待命：先把窗口搬回屏幕外（同步生效，屏幕内图层瞬间消失），
    /// 再复位内容，并归还焦点。窗口保持 winit 可见状态（不用 cloak、不 SW_HIDE）。
    fn enter_idle(&mut self, ctx: &egui::Context) {
        let hwnd = self.hwnd_cache;
        if hwnd != 0 {
            self.park_offscreen(hwnd);
        }
        self.annotations.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.selection = None;
        self.region_ops.clear();
        self.sel_region_mode = None;
        self.sel_drag = None;
        self.sel_drag_current = Pos2::ZERO;
        self.drawing = None;
        self.editing = None;
        self.edit_rect = Rect::NOTHING;
        self.ann_drag = None;
        self.ann_resize = None;
        self.ann_node = None;
        self.ann_rotate = None;
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_clipboard.clear();
        self.laser.clear();
        self.toast = None;
        self.pending_export = None;
        self.export_started = None;
        self.shot_result = None;
        self.shot_requested = false;
        self.ocr_busy = false;
        self.ocr_rx = None;
        self.ocr_result = None;
        self.ocr_text.clear();
        self.ocr_panel = false;
        self.quick_edit_active = None;
        self.quick_focus = false;
        self.next_number = 1;
        self.hover_window = None;
        self.smart_candidates.clear();
        self.smart_index = 0;
        self.smart_anim = None;
        self.toolbar_rect = Rect::NOTHING;
        self.tool_menu_open = None;
        self.tool_menu_rect = Rect::NOTHING;
        self.opacity_edit_active = false;
        self.frozen = false;
        self.reveal_pending = false;
        self.idle = true;
        if self.prev_foreground != 0 && self.prev_foreground != hwnd {
            force_foreground(self.prev_foreground);
        }
        self.prev_foreground = 0;
        self.warm_busy.store(false, Ordering::SeqCst);
        println!("idle");
        let _ = std::io::stdout().flush();
        warm_log(&self.cfg, "enter idle");
    }

    /// 把物理像素矩形（聚焦窗口）换算为逻辑坐标并预置为当前选区。
    fn apply_focus_rect(&mut self, rect: (i32, i32, i32, i32)) {
        let (iw, ih) = self.img.dimensions();
        if iw <= 8 || ih <= 8 {
            return;
        }
        let scale = self.view_scale.max(0.1);
        let lw = iw as f32 / scale;
        let lh = ih as f32 / scale;
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(lw, lh));
        let (x, y, w, h) = rect;
        let lx0 = (x - self.origin.0) as f32 / scale;
        let ly0 = (y - self.origin.1) as f32 / scale;
        let lx1 = lx0 + w as f32 / scale;
        let ly1 = ly0 + h as f32 / scale;
        let sel = Rect::from_min_max(Pos2::new(lx0, ly0), Pos2::new(lx1, ly1)).intersect(screen);
        if sel.width() > 8.0 && sel.height() > 8.0 {
            self.apply_selection(sel);
        }
    }

    fn last_selection_path(&self) -> Option<std::path::PathBuf> {
        let dir = self.cfg.data_dir.trim();
        if dir.is_empty() {
            return None;
        }
        Some(std::path::PathBuf::from(dir).join("last_selection.json"))
    }

    /// 用当前选区更新“上次选区”（物理像素绝对坐标）。
    fn save_last_selection(&self, sel: Rect) {
        let Some(path) = self.last_selection_path() else {
            return;
        };
        if sel.width() < 4.0 || sel.height() < 4.0 {
            return;
        }
        let scale = self.view_scale.max(0.1);
        let x = self.origin.0 + (sel.left() * scale).round() as i32;
        let y = self.origin.1 + (sel.top() * scale).round() as i32;
        let w = (sel.width() * scale).round().max(1.0) as i32;
        let h = (sel.height() * scale).round().max(1.0) as i32;
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
        let _ = std::fs::write(
            &path,
            serde_json::json!({ "x": x, "y": y, "w": w, "h": h }).to_string(),
        );
    }

    /// 把“上次选区”换算到当前显示器逻辑坐标并应用（与当前屏幕无交集则忽略）。
    fn apply_last_selection(&mut self) {
        let Some(path) = self.last_selection_path() else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        let Some(x) = v.get("x").and_then(|n| n.as_i64()) else { return; };
        let Some(y) = v.get("y").and_then(|n| n.as_i64()) else { return; };
        let Some(w) = v.get("w").and_then(|n| n.as_i64()) else { return; };
        let Some(h) = v.get("h").and_then(|n| n.as_i64()) else { return; };
        let (iw, ih) = self.img.dimensions();
        if iw <= 8 || ih <= 8 {
            return;
        }
        let scale = self.view_scale.max(0.1);
        let lw = iw as f32 / scale;
        let lh = ih as f32 / scale;
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(lw, lh));
        let lx0 = (x as f32 - self.origin.0 as f32) / scale;
        let ly0 = (y as f32 - self.origin.1 as f32) / scale;
        let lx1 = lx0 + w as f32 / scale;
        let ly1 = ly0 + h as f32 / scale;
        let sel = Rect::from_min_max(Pos2::new(lx0, ly0), Pos2::new(lx1, ly1)).intersect(screen);
        if sel.width() > 8.0 && sel.height() > 8.0 {
            self.apply_selection(sel);
        }
    }

    fn window_at(&self, pos: Pos2) -> Option<usize> {
        self.windows
            .iter()
            .position(|w| w.rect.contains(pos) && w.rect.width() >= 24.0 && w.rect.height() >= 24.0)
    }

    fn clamp_to_selection(&self, p: Pos2, sel: Rect) -> Pos2 {
        Pos2::new(
            p.x.clamp(sel.left() + 1.0, (sel.right() - 1.0).max(sel.left() + 1.0)),
            p.y.clamp(sel.top() + 1.0, (sel.bottom() - 1.0).max(sel.top() + 1.0)),
        )
    }

    fn preview_annotation(&self, d: &Drawing) -> Option<Annotation> {
        let a = d.start;
        let b = d.current;
        let shape = match self.tool {
            Tool::Rect => Shape::Rect { a, b },
            Tool::Ellipse => Shape::Ellipse { a, b },
            Tool::Arrow => Shape::Arrow { a, b },
            Tool::Line => Shape::Line { a, b },
            Tool::Pen => Shape::Pen {
                points: d.points.clone(),
            },
            Tool::Highlight => Shape::Highlight { a, b },
            Tool::Mosaic => Shape::Mosaic { a, b },
            Tool::Bracket => Shape::Bracket { a, b },
            Tool::Spotlight => Shape::Spotlight { a, b, kind: self.spotlight_kind, points: d.points.clone() },
            Tool::Measure => Shape::Measure { a, b },
            Tool::Blur => Shape::Blur { a, b },
            Tool::HighlightPen => Shape::HighlightPen { points: d.points.clone() },
            Tool::MosaicPen => Shape::MosaicPen { points: d.points.clone() },
            _ => return None,
        };
        Some(Annotation {
            shape,
            color: self.color,
            width: self.width,
            font_size: self.font_size,
            dash: self.dash_style,
            filled: self.filled,
            arrow_kind: self.arrow_kind,
            arrow_u: 0.5,
            arrow_bend: 0.22,
            rotation: 0.0,
            rot_center: None,
            bold: self.font_bold,
            italic: self.font_italic,
            underline: self.font_underline,
            strike: self.font_strike,
            align: self.font_align,
            text_bg: self.text_bg,
            text_stroke: self.text_stroke,
            radius: self.radius,
            mosaic_block: self.mosaic_block,
            spot_shape: self.spotlight_kind,
            opacity: self.opacity,
            font_mono: self.font_mono,
        })
    }

    fn finish_drawing(&mut self) {
        let Some(d) = self.drawing.take() else {
            return;
        };
        if self.tool == Tool::EraserRect {
            let rect = Rect::from_two_pos(d.start, d.current);
            if rect.width() > 3.0 || rect.height() > 3.0 {
                let painter = self.measure_painter();
                let ids: Vec<usize> = self
                    .annotations
                    .iter()
                    .enumerate()
                    .filter(|(_, ann)| ann.bounds(&painter).intersects(rect))
                    .map(|(i, _)| i)
                    .collect();
                if !ids.is_empty() {
                    self.push_undo();
                    for i in ids.into_iter().rev() {
                        self.annotations.remove(i);
                    }
                    self.selected_ann = None;
                    self.multi_sel.clear();
                }
            }
            return;
        }
        let valid = match self.tool {
            Tool::Pen | Tool::HighlightPen | Tool::MosaicPen => d.points.len() >= 2,
            Tool::Spotlight if self.spotlight_kind == 3 => d.points.len() >= 3,
            _ => (d.current - d.start).length() >= 2.5,
        };
        if !valid {
            return;
        }
        if let Some(ann) = self.preview_annotation(&d) {
            self.push_undo();
            self.annotations.push(ann);
        }
    }

    fn start_text(&mut self, pos: Pos2) {
        self.commit_text();
        self.editing = Some(TextEditState {
            pos,
            text: String::new(),
            color: self.color,
            font_size: self.font_size.max(14.0),
            request_focus: true,
            target: EditTarget::NewText,
            bold: self.font_bold,
            italic: self.font_italic,
            underline: self.font_underline,
            strike: self.font_strike,
            align: self.font_align,
            text_bg: self.text_bg,
            text_stroke: self.text_stroke,
        });
    }

    fn start_bubble(&mut self, pos: Pos2) {
        self.commit_text();
        self.editing = Some(TextEditState {
            pos,
            text: String::new(),
            color: self.color,
            font_size: self.font_size.max(14.0),
            request_focus: true,
            target: EditTarget::NewBubble,
            bold: self.font_bold,
            italic: self.font_italic,
            underline: self.font_underline,
            strike: self.font_strike,
            align: self.font_align,
            text_bg: false,
            text_stroke: false,
        });
    }

    fn start_watermark(&mut self, pos: Pos2) {
        self.commit_text();
        self.editing = Some(TextEditState {
            pos,
            text: "机密".to_string(),
            color: self.color,
            font_size: self.font_size.max(20.0),
            request_focus: true,
            target: EditTarget::NewWatermark,
            bold: true,
            italic: false,
            underline: false,
            strike: false,
            align: 0,
            text_bg: false,
            text_stroke: false,
        });
    }

    /// 双击进入已有文字/气泡/水印的重新编辑。
    fn start_edit_existing(&mut self, idx: usize) -> bool {
        let Some(ann) = self.annotations.get(idx) else {
            return false;
        };
        let (pos, text, color, font_size, bold, italic, underline, strike, align, text_bg, text_stroke) =
            match &ann.shape {
                Shape::Text { pos, text } | Shape::Bubble { pos, text } | Shape::Watermark { pos, text } => (
                    *pos,
                    text.clone(),
                    ann.color,
                    ann.font_size.max(12.0),
                    ann.bold,
                    ann.italic,
                    ann.underline,
                    ann.strike,
                    ann.align,
                    ann.text_bg,
                    ann.text_stroke,
                ),
                _ => return false,
            };
        self.commit_text();
        self.editing = Some(TextEditState {
            pos,
            text,
            color,
            font_size,
            request_focus: true,
            target: EditTarget::Existing(idx),
            bold,
            italic,
            underline,
            strike,
            align,
            text_bg,
            text_stroke,
        });
        true
    }

    fn finish_text_edit(&mut self, edit: TextEditState) {
        let text = edit.text.clone();
        if let EditTarget::Existing(idx) = edit.target {
            if idx >= self.annotations.len() {
                return;
            }
            if text.trim().is_empty() {
                self.push_undo();
                self.annotations.remove(idx);
                self.selected_ann = None;
                return;
            }
            self.push_undo();
            match &mut self.annotations[idx].shape {
                Shape::Text { pos, text: t }
                | Shape::Bubble { pos, text: t }
                | Shape::Watermark { pos, text: t } => {
                    *pos = edit.pos;
                    *t = text;
                }
                _ => {}
            }
            return;
        }
        let text = if text.trim().is_empty() && edit.target == EditTarget::NewWatermark {
            "水印".to_string()
        } else {
            text
        };
        if text.trim().is_empty() {
            return;
        }
        let shape = match edit.target {
            EditTarget::NewBubble => Shape::Bubble {
                pos: edit.pos,
                text: text.clone(),
            },
            EditTarget::NewWatermark => Shape::Watermark {
                pos: edit.pos,
                text: text.clone(),
            },
            _ => Shape::Text {
                pos: edit.pos,
                text: text.clone(),
            },
        };
        let mut ann = Annotation::plain(shape, edit.color, self.width, edit.font_size.max(12.0));
        ann.bold = edit.bold;
        ann.italic = edit.italic;
        ann.underline = edit.underline;
        ann.strike = edit.strike;
        ann.align = edit.align;
        ann.text_bg = edit.text_bg;
        ann.text_stroke = edit.text_stroke;
        self.push_undo();
        self.annotations.push(ann);
        self.remember_color(edit.color);
    }

    fn remember_color(&mut self, color: Color32) {
        self.recent_colors.retain(|c| *c != color);
        self.recent_colors.insert(0, color);
        self.recent_colors.truncate(8);
    }

    /// 所有选中元素索引（升序去重，主选中 + 多选）。
    fn selected_indices(&self) -> Vec<usize> {
        let mut v = Vec::new();
        if let Some(p) = self.selected_ann {
            if p < self.annotations.len() {
                v.push(p);
            }
        }
        for i in &self.multi_sel {
            if *i < self.annotations.len() && !v.contains(i) {
                v.push(*i);
            }
        }
        v.sort_unstable();
        v
    }

    fn clear_ann_selection(&mut self) {
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_drag = None;
        self.ann_resize = None;
        self.ann_node = None;
        self.ann_rotate = None;
    }

    fn set_single_selection(&mut self, idx: usize) {
        self.selected_ann = Some(idx);
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_marquee = None;
        self.ann_drag = None;
        self.ann_resize = None;
        self.ann_node = None;
        self.ann_rotate = None;
    }

    fn is_ann_selected(&self, idx: usize) -> bool {
        self.selected_ann == Some(idx) || self.multi_sel.contains(&idx)
    }

    fn is_ann_selected_hit(&self, p: Pos2, painter: &egui::Painter) -> bool {
        self.selected_indices()
            .iter()
            .any(|i| self.annotations.get(*i).is_some_and(|a| a.hit_test(p, painter)))
    }

    /// Shift 点击：在选中集合里加入/移除某个元素。
    fn toggle_ann_selection(&mut self, idx: usize) {
        if self.selected_ann == Some(idx) {
            if let Some(next) = self.multi_sel.pop() {
                self.selected_ann = Some(next);
            } else {
                self.selected_ann = None;
            }
        } else if self.multi_sel.contains(&idx) {
            self.multi_sel.retain(|i| *i != idx);
        } else if self.selected_ann.is_none() {
            self.selected_ann = Some(idx);
        } else {
            self.multi_sel.push(idx);
        }
        self.group_drag = None;
        self.ann_drag = None;
        self.ann_resize = None;
        self.ann_node = None;
        self.ann_rotate = None;
    }

    /// 复制选中元素到内部剪贴板。
    fn copy_selected(&mut self) {
        let ids = self.selected_indices();
        if ids.is_empty() {
            return;
        }
        self.ann_clipboard = ids
            .iter()
            .filter_map(|i| self.annotations.get(*i).cloned())
            .collect();
        self.show_toast(format!("已复制 {} 个元素", self.ann_clipboard.len()), false);
    }

    /// 粘贴/副本：复制剪贴板元素，偏移后加入并选中。
    fn paste_clipboard(&mut self, offset: f32) {
        if self.ann_clipboard.is_empty() {
            return;
        }
        self.push_undo();
        let sel = self.selection;
        let painter = self.measure_painter();
        let mut added = Vec::new();
        for src in self.ann_clipboard.clone() {
            let mut ann = src;
            let mut delta = egui::vec2(offset, offset);
            let b = ann.bounds(&painter);
            if let Some(sel) = sel {
                if b.right() + delta.x > sel.right() - 4.0 {
                    delta.x = (sel.right() - 4.0) - b.right();
                }
                if b.bottom() + delta.y > sel.bottom() - 4.0 {
                    delta.y = (sel.bottom() - 4.0) - b.bottom();
                }
            }
            ann.translate(delta);
            added.push(ann);
        }
        let base = self.annotations.len();
        self.annotations.extend(added);
        if self.annotations.len() > base {
            self.selected_ann = Some(base);
            self.multi_sel = (base + 1..self.annotations.len()).collect();
        }
    }

    fn measure_painter(&self) -> egui::Painter {
        self.measure_ctx
            .as_ref()
            .map(|c| {
                c.layer_painter(egui::LayerId::new(
                    egui::Order::Background,
                    egui::Id::new("zephin_ann_measure"),
                ))
            })
            .unwrap_or_else(|| {
                // 兜底：在无 Context 时不应发生（ui 中会注入 ctx）
                panic!("missing egui context for annotation measuring")
            })
    }

    /// 删除所有选中元素（一次撤销）。
    fn delete_selected(&mut self) {
        let mut ids = self.selected_indices();
        if ids.is_empty() {
            return;
        }
        self.push_undo();
        ids.sort_unstable();
        for i in ids.into_iter().rev() {
            if i < self.annotations.len() {
                self.annotations.remove(i);
            }
        }
        self.selected_ann = None;
        self.multi_sel.clear();
        self.group_drag = None;
        self.ann_drag = None;
        self.ann_resize = None;
        self.ann_node = None;
        self.ann_rotate = None;
    }

    /// 层级调整：0 上移一层 / 1 下移一层 / 2 置顶 / 3 置底。
    fn layer_selected(&mut self, action: u8) {
        let ids = self.selected_indices();
        if ids.is_empty() || self.annotations.len() <= 1 {
            return;
        }
        let n = self.annotations.len();
        match action {
            2 | 3 => {
                self.push_undo();
                let mut picked = Vec::new();
                let mut rest = Vec::new();
                for (i, a) in std::mem::take(&mut self.annotations).into_iter().enumerate() {
                    if ids.contains(&i) {
                        picked.push(a);
                    } else {
                        rest.push(a);
                    }
                }
                let count = picked.len();
                if action == 2 {
                    let base = rest.len();
                    rest.extend(picked);
                    self.annotations = rest;
                    self.selected_ann = Some(base);
                    self.multi_sel = (base + 1..base + count).collect();
                } else {
                    picked.extend(rest);
                    self.annotations = picked;
                    self.selected_ann = Some(0);
                    self.multi_sel = (1..count).collect();
                }
            }
            0 | 1 => {
                let mut old_sel = vec![false; n];
                for i in &ids {
                    old_sel[*i] = true;
                }
                let upward = action == 0;
                let mut arr = self.annotations.clone();
                if upward {
                    for i in (0..n.saturating_sub(1)).rev() {
                        if old_sel[i] && !old_sel[i + 1] {
                            arr.swap(i, i + 1);
                        }
                    }
                } else {
                    for i in 1..n {
                        if old_sel[i] && !old_sel[i - 1] {
                            arr.swap(i, i - 1);
                        }
                    }
                }
                // 根据相同交换规则跟踪每个选中元素的索引变化
                let mut new_pos: Vec<usize> = (0..n).collect();
                if upward {
                    for i in (0..n.saturating_sub(1)).rev() {
                        if old_sel[i] && !old_sel[i + 1] {
                            new_pos.swap(i, i + 1);
                        }
                    }
                } else {
                    for i in 1..n {
                        if old_sel[i] && !old_sel[i - 1] {
                            new_pos.swap(i, i - 1);
                        }
                    }
                }
                let mut new_ids: Vec<usize> = ids.iter().map(|i| new_pos[*i]).collect();
                new_ids.sort_unstable();
                self.push_undo();
                self.annotations = arr;
                if !new_ids.is_empty() {
                    self.selected_ann = Some(new_ids[0]);
                    self.multi_sel = new_ids[1..].to_vec();
                }
            }
            _ => {}
        }
    }

    /// 对齐/分布：0 左 1 水平居中 2 右 3 顶 4 垂直居中 5 底 6 水平等距 7 垂直等距。
    fn align_selected(&mut self, mode: u8) {
        let ids = self.selected_indices();
        if ids.len() < 2 {
            return;
        }
        let painter = self.measure_painter();
        let rects: Vec<Rect> = ids
            .iter()
            .map(|i| self.annotations[*i].bounds(&painter))
            .collect();
        self.push_undo();
        match mode {
            0 => {
                let left = rects.iter().map(|r| r.left()).fold(f32::INFINITY, f32::min);
                for (k, idx) in ids.iter().enumerate() {
                    let d = egui::vec2(left - rects[k].left(), 0.0);
                    if d != egui::Vec2::ZERO {
                        self.annotations[*idx].translate(d);
                    }
                }
            }
            1 => {
                let cx = rects.iter().map(|r| r.center().x).sum::<f32>() / rects.len() as f32;
                for (k, idx) in ids.iter().enumerate() {
                    let d = egui::vec2(cx - rects[k].center().x, 0.0);
                    if d != egui::Vec2::ZERO {
                        self.annotations[*idx].translate(d);
                    }
                }
            }
            2 => {
                let right = rects.iter().map(|r| r.right()).fold(f32::NEG_INFINITY, f32::max);
                for (k, idx) in ids.iter().enumerate() {
                    let d = egui::vec2(right - rects[k].right(), 0.0);
                    if d != egui::Vec2::ZERO {
                        self.annotations[*idx].translate(d);
                    }
                }
            }
            3 => {
                let top = rects.iter().map(|r| r.top()).fold(f32::INFINITY, f32::min);
                for (k, idx) in ids.iter().enumerate() {
                    let d = egui::vec2(0.0, top - rects[k].top());
                    if d != egui::Vec2::ZERO {
                        self.annotations[*idx].translate(d);
                    }
                }
            }
            4 => {
                let cy = rects.iter().map(|r| r.center().y).sum::<f32>() / rects.len() as f32;
                for (k, idx) in ids.iter().enumerate() {
                    let d = egui::vec2(0.0, cy - rects[k].center().y);
                    if d != egui::Vec2::ZERO {
                        self.annotations[*idx].translate(d);
                    }
                }
            }
            5 => {
                let bottom = rects.iter().map(|r| r.bottom()).fold(f32::NEG_INFINITY, f32::max);
                for (k, idx) in ids.iter().enumerate() {
                    let d = egui::vec2(0.0, bottom - rects[k].bottom());
                    if d != egui::Vec2::ZERO {
                        self.annotations[*idx].translate(d);
                    }
                }
            }
            6 | 7 => {
                let horizontal = mode == 6;
                let mut order: Vec<usize> = (0..ids.len()).collect();
                order.sort_by(|a, b| {
                    let ca = if horizontal { rects[*a].center().x } else { rects[*a].center().y };
                    let cb = if horizontal { rects[*b].center().x } else { rects[*b].center().y };
                    ca.partial_cmp(&cb).unwrap_or(std::cmp::Ordering::Equal)
                });
                let first = order[0];
                let last = *order.last().unwrap();
                let a0 = if horizontal { rects[first].center().x } else { rects[first].center().y };
                let a1 = if horizontal { rects[last].center().x } else { rects[last].center().y };
                let steps = (order.len() - 1) as f32;
                for (k, oi) in order.iter().enumerate() {
                    let target = a0 + (a1 - a0) * k as f32 / steps;
                    let cur = if horizontal { rects[*oi].center().x } else { rects[*oi].center().y };
                    let d = if horizontal {
                        egui::vec2(target - cur, 0.0)
                    } else {
                        egui::vec2(0.0, target - cur)
                    };
                    if d != egui::Vec2::ZERO {
                        self.annotations[ids[*oi]].translate(d);
                    }
                }
            }
            _ => {}
        }
    }

    fn commit_text(&mut self) {
        if let Some(edit) = self.editing.take() {
            self.finish_text_edit(edit);
        }
    }

    /// 命中测试：返回光标处最上层（最后绘制）的标注索引。
    /// 判定统一走 `Annotation::hit_test`（按元素实际线条/可见区域），不按外接框。
    fn eraser_target(&self, pos: Pos2, painter: &egui::Painter) -> Option<usize> {
        self.annotations
            .iter()
            .enumerate()
            .rev()
            .find(|(_, ann)| ann.hit_test(pos, painter))
            .map(|(i, _)| i)
    }

    fn erase_at(&mut self, pos: Pos2, painter: &egui::Painter) {
        if let Some(i) = self.eraser_target(pos, painter) {
            self.push_undo();
            self.annotations.remove(i);
            self.selected_ann = None;
            self.multi_sel.clear();
        }
    }

    fn start_ocr(&mut self, ctx: &egui::Context, _screen: Rect) {
        if self.pending_export.is_some() || self.frozen || self.ocr_busy {
            return;
        }
        self.commit_text();
        self.finish_drawing();
        if self.selection.is_none() {
            return;
        }
        self.pending_export = Some(ExportKind::Ocr);
        self.export_started = Some(Instant::now());
        self.frozen = true;
        self.shot_requested = false;
        self.shot_result = None;
        ctx.request_repaint();
    }

    fn poll_ocr(&mut self, ctx: &egui::Context) {
        if self.ocr_rx.is_none() {
            return;
        }
        let result = self
            .ocr_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some(res) = result {
            self.ocr_rx = None;
            self.ocr_busy = false;
            match res {
                Ok(out) => {
                    self.ocr_text = out.joined_text();
                    self.ocr_result = Some(out);
                    self.ocr_panel = true;
                    self.frozen = false;
                    ctx.request_repaint();
                }
                Err(err) => {
                    self.show_toast(err, true);
                    ctx.request_repaint();
                }
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    fn draw_ocr_panel(&mut self, ctx: &egui::Context, screen: Rect) {
        if !self.ocr_panel {
            return;
        }
        let dark = zephin_ui::theme::system_prefers_dark();
        let pal = palette(dark);
        let width = 380.0_f32.min(screen.width() - 24.0);
        let height = 320.0_f32.min(screen.height() - 24.0);
        let x = (screen.right() - width - 12.0).max(screen.left() + 12.0);
        let y = (screen.top() + 12.0).min((screen.bottom() - height - 12.0).max(screen.top() + 12.0));
        let mut do_copy = false;
        let mut do_close = false;
        egui::Area::new(egui::Id::new("zephin_ocr_panel"))
            .order(egui::Order::Tooltip)
            .fixed_pos(Pos2::new(x, y))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .corner_radius(10)
                    .inner_margin(egui::Margin::same(10))
                    .shadow(shadow_card(dark))
                    .show(ui, |ui| {
                        ui.set_width(width - 20.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("文字识别结果").strong());
                            if let Some(res) = &self.ocr_result {
                                ui.label(
                                    egui::RichText::new(format!("{} 行", res.lines.len()))
                                        .small()
                                        .color(pal.muted),
                                );
                            }
                        });
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical()
                            .max_height(height - 90.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.ocr_text)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(8)
                                        .frame(egui::Frame::NONE),
                                );
                            });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.add(SoftButton::primary("复制并关闭").small()).clicked() {
                                do_copy = true;
                                do_close = true;
                            }
                            if ui.add(SoftButton::new("复制").small()).clicked() {
                                do_copy = true;
                            }
                            if ui.add(SoftButton::new("关闭").small()).clicked() {
                                do_close = true;
                            }
                        });
                    });
            });
        if do_copy {
            if let Ok(mut cb) = arboard::Clipboard::new() {
                if cb.set_text(self.ocr_text.clone()).is_ok() {
                    self.show_toast("已复制识别文字", false);
                } else {
                    self.show_toast("复制失败", true);
                }
            }
        }
        if do_close {
            self.ocr_panel = false;
        }
    }

    fn begin_export(&mut self, kind: ExportKind, ctx: &egui::Context) {
        if self.pending_export.is_some() || self.frozen {
            return;
        }
        self.commit_text();
        self.finish_drawing();
        if self.selection.is_none() {
            return;
        }
        self.pending_export = Some(kind);
        self.export_started = Some(Instant::now());
        self.frozen = true;
        self.shot_requested = false;
        self.shot_result = None;
        ctx.request_repaint();
    }

    fn show_toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            born: Instant::now(),
        });
    }

    fn logical_size(&self) -> Vec2 {
        let (w, h) = self.img.dimensions();
        egui::vec2(w as f32 / self.view_scale.max(0.1), h as f32 / self.view_scale.max(0.1))
    }

    fn abs_origin_logical(&self) -> Pos2 {
        Pos2::new(
            self.origin.0 as f32 / self.view_scale.max(0.1),
            self.origin.1 as f32 / self.view_scale.max(0.1),
        )
    }

    fn local_to_abs(&self, screen: Rect, p: Pos2) -> (i32, i32) {
        let (iw, ih) = self.img.dimensions();
        let fx = (p.x - screen.left()) / screen.width().max(1.0);
        let fy = (p.y - screen.top()) / screen.height().max(1.0);
        (
            self.origin.0 + (fx * iw as f32).round() as i32,
            self.origin.1 + (fy * ih as f32).round() as i32,
        )
    }

    fn candidate_list(&self, screen: Rect) -> Vec<SmartCand> {
        let window_cand = self.hover_window.and_then(|i| self.windows.get(i)).map(|w| {
            let label = if w.title.trim().is_empty() {
                "窗口".to_string()
            } else {
                w.title.trim().chars().take(18).collect::<String>()
            };
            SmartCand {
                rect: w.rect.intersect(screen),
                label,
            }
        });
        match self.smart_mode {
            SmartMode::Disabled => Vec::new(),
            SmartMode::Window => {
                if let Some(w) = window_cand {
                    if w.rect.width() >= 8.0 && w.rect.height() >= 8.0 {
                        return vec![w];
                    }
                }
                vec![SmartCand {
                    rect: screen,
                    label: "整个屏幕".to_string(),
                }]
            }
            SmartMode::SubElement => {
                let mut list = self.smart_candidates.clone();
                let push_unique = |list: &mut Vec<SmartCand>, rect: Rect, label: String| {
                    if rect.width() < 8.0 || rect.height() < 8.0 {
                        return;
                    }
                    if list.iter().any(|c| {
                        (c.rect.min - rect.min).length() < 3.0
                            && (c.rect.max - rect.max).length() < 3.0
                    }) {
                        return;
                    }
                    list.push(SmartCand { rect, label });
                };
                if let Some(w) = window_cand {
                    push_unique(&mut list, w.rect, w.label);
                }
                push_unique(&mut list, screen, "整个屏幕".to_string());
                list
            }
        }
    }

    fn current_candidate(&self, screen: Rect) -> Option<SmartCand> {
        let list = self.candidate_list(screen);
        if list.is_empty() {
            None
        } else {
            Some(list[self.smart_index.min(list.len() - 1)].clone())
        }
    }

    fn cycle_candidate(&mut self, screen: Rect, steps: i32) {
        let len = self.candidate_list(screen).len();
        if len > 1 {
            let cur = self.smart_index.min(len - 1) as i32;
            self.smart_index = (cur + steps).clamp(0, len as i32 - 1) as usize;
        }
    }

    fn apply_smart_result(&mut self, cands: Vec<crate::smart::SmartCandidate>, screen: Rect) {
        if self.smart_mode != SmartMode::SubElement {
            return;
        }
        let mut list: Vec<SmartCand> = Vec::new();
        for c in cands {
            let (l, t, w, h) = c.rect;
            if w < 8 || h < 8 {
                continue;
            }
            let vs = self.view_scale.max(0.1);
            let x = (l - self.origin.0) as f32 / vs;
            let y = (t - self.origin.1) as f32 / vs;
            let rect = Rect::from_min_size(
                Pos2::new(x, y),
                egui::vec2(w as f32 / vs, h as f32 / vs),
            )
            .intersect(screen);
            if rect.width() < 8.0 || rect.height() < 8.0 {
                continue;
            }
            if list.iter().any(|e| {
                (e.rect.min - rect.min).length() < 3.0 && (e.rect.max - rect.max).length() < 3.0
            }) {
                continue;
            }
            let label = if c.label.trim().is_empty() {
                "UI 元素".to_string()
            } else {
                c.label.trim().chars().take(18).collect()
            };
            list.push(SmartCand { rect, label });
            if list.len() >= 10 {
                break;
            }
        }
        let same = list.len() == self.smart_candidates.len()
            && list.iter().zip(self.smart_candidates.iter()).all(|(a, b)| {
                (a.rect.min - b.rect.min).length() < 2.0
                    && (a.rect.max - b.rect.max).length() < 2.0
            });
        if same {
            return;
        }
        self.smart_candidates = list;
        // 与上游一致：命中路径变化时回到最深元素（索引 0）；路径不变时保留滚轮选择。
        self.smart_index = 0;
    }

    fn rebuild_snap_edges(&mut self, screen: Rect) {
        let mut xs = vec![screen.left(), screen.right(), screen.center().x];
        let mut ys = vec![screen.top(), screen.bottom(), screen.center().y];
        let mut add = |r: Rect| {
            xs.push(r.left());
            xs.push(r.right());
            ys.push(r.top());
            ys.push(r.bottom());
        };
        for w in &self.windows {
            if w.rect.intersects(screen) {
                add(w.rect.intersect(screen));
            }
        }
        for c in &self.smart_candidates {
            add(c.rect);
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        xs.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        ys.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        self.snap_x = xs;
        self.snap_y = ys;
    }

    fn snap_point(&self, p: Pos2, screen: Rect, disable: bool) -> (Pos2, Option<f32>, Option<f32>) {
        if disable {
            return (p, None, None);
        }
        let threshold = 8.0_f32;
        let mut sx = p.x;
        let mut gx = None;
        let mut best = threshold;
        for e in &self.snap_x {
            let d = (p.x - *e).abs();
            if d <= best {
                best = d;
                sx = *e;
                gx = Some(*e);
            }
        }
        let mut sy = p.y;
        let mut gy = None;
        let mut best = threshold;
        for e in &self.snap_y {
            let d = (p.y - *e).abs();
            if d <= best {
                best = d;
                sy = *e;
                gy = Some(*e);
            }
        }
        (
            Pos2::new(
                sx.clamp(screen.left(), screen.right()),
                sy.clamp(screen.top(), screen.bottom()),
            ),
            gx,
            gy,
        )
    }

    fn update_smart_anim(&mut self, ctx: &egui::Context, screen: Rect) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame_at)
            .as_secs_f32()
            .clamp(0.001, 0.05);
        self.last_frame_at = now;
        let target = if self.selection.is_none()
            && self.sel_drag.is_none()
            && self.smart_mode != SmartMode::Disabled
        {
            self.current_candidate(screen).map(|c| c.rect)
        } else {
            None
        };
        match target {
            Some(t) => match self.smart_anim {
                Some(cur) => {
                    let k = 1.0 - (-dt * 24.0).exp();
                    let r = Rect::from_min_max(
                        Pos2::new(
                            cur.min.x + (t.min.x - cur.min.x) * k,
                            cur.min.y + (t.min.y - cur.min.y) * k,
                        ),
                        Pos2::new(
                            cur.max.x + (t.max.x - cur.max.x) * k,
                            cur.max.y + (t.max.y - cur.max.y) * k,
                        ),
                    );
                    self.smart_anim = Some(r);
                    if (r.min - t.min).length() + (r.max - t.max).length() > 0.15 {
                        ctx.request_repaint();
                    }
                }
                None => self.smart_anim = Some(t),
            },
            None => self.smart_anim = None,
        }
    }

    fn spawn_scroll_proc(&mut self, ctx: &egui::Context, screen: Rect) -> Result<(), String> {
        let Some(sel) = self.selection else {
            return Err("请先选择滚动截图区域".into());
        };
        self.commit_text();
        self.finish_drawing();
        let norm = (
            (sel.left() - screen.left()) / screen.width().max(1.0),
            (sel.top() - screen.top()) / screen.height().max(1.0),
            (sel.right() - screen.left()) / screen.width().max(1.0),
            (sel.bottom() - screen.top()) / screen.height().max(1.0),
        );
        let center_abs = self.local_to_abs(screen, sel.center());
        let axis = if self.scroll_axis == ScrollAxis::Horizontal {
            "h"
        } else {
            "v"
        };
        let logical = self.logical_size();
        let origin_logical = self.abs_origin_logical();
        let bar_w = 300.0_f32;
        let bar_h = 430.0_f32;
        let mut bar_x = origin_logical.x + sel.right() + 10.0;
        if bar_x + bar_w > origin_logical.x + logical.x - 4.0 {
            if origin_logical.x + sel.left() - 10.0 - bar_w >= origin_logical.x + 4.0 {
                bar_x = origin_logical.x + sel.left() - 10.0 - bar_w;
            } else {
                bar_x = (origin_logical.x + logical.x - bar_w - 8.0).max(origin_logical.x + 4.0);
            }
        }
        let bar_y = (origin_logical.y + sel.top()).clamp(
            origin_logical.y + 4.0,
            (origin_logical.y + logical.y - bar_h - 4.0).max(origin_logical.y + 4.0),
        );
        let bx = origin_logical.x + sel.left();
        let by = origin_logical.y + sel.top();
        let save_dir = if self.cfg.save_dir.trim().is_empty() {
            default_save_dir().display().to_string()
        } else {
            expand_env(self.cfg.save_dir.trim())
        };
        let auto_save = if self.cfg.auto_save { "1" } else { "0" };
        // 选区中心所在的目标窗口句柄：滚动进程凭它显式激活目标窗口后再注入滚轮。
        let target_hwnd = self
            .window_at(sel.center())
            .and_then(|i| self.windows.get(i))
            .map(|w| w.hwnd)
            .unwrap_or(0);
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--scroll")
            .arg(center_abs.0.to_string())
            .arg(center_abs.1.to_string())
            .arg(format!("{:.6}", norm.0))
            .arg(format!("{:.6}", norm.1))
            .arg(format!("{:.6}", norm.2))
            .arg(format!("{:.6}", norm.3))
            .arg(axis)
            .arg(self.cfg.scroll_interval_ms.to_string())
            .arg("30")
            .arg(save_dir)
            .arg(auto_save)
            .arg(format!("{bar_x:.1}"))
            .arg(format!("{bar_y:.1}"))
            .arg(format!("{bx:.1}"))
            .arg(format!("{by:.1}"))
            .arg(format!("{:.1}", sel.width()))
            .arg(format!("{:.1}", sel.height()))
            .arg(target_hwnd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().map_err(|e| format!("启动滚动截图失败: {e}"))?;
        let _ = ctx;
        Ok(())
    }

    fn spawn_record_with(
        &self,
        screen: Rect,
        sel: Rect,
        target_window: Option<(isize, String)>,
    ) -> Result<(), String> {
        let (iw, ih) = self.img.dimensions();
        let fx0 = (sel.left() - screen.left()) / screen.width().max(1.0);
        let fy0 = (sel.top() - screen.top()) / screen.height().max(1.0);
        let fx1 = (sel.right() - screen.left()) / screen.width().max(1.0);
        let fy1 = (sel.bottom() - screen.top()) / screen.height().max(1.0);
        let sx = self.origin.0 + (fx0.clamp(0.0, 1.0) * iw as f32).round() as i32;
        let sy = self.origin.1 + (fy0.clamp(0.0, 1.0) * ih as f32).round() as i32;
        let sw = ((fx1 - fx0).clamp(0.0, 1.0) * iw as f32).round().max(16.0) as u32;
        let sh = ((fy1 - fy0).clamp(0.0, 1.0) * ih as f32).round().max(16.0) as u32;
        let logical = self.logical_size();
        let origin_logical = self.abs_origin_logical();
        let mut bar_x = origin_logical.x + sel.left() + 10.0;
        let mut bar_y = origin_logical.y + sel.top() + 10.0;
        bar_x = bar_x.clamp(
            origin_logical.x + 4.0,
            (origin_logical.x + logical.x - 390.0).max(origin_logical.x + 4.0),
        );
        bar_y = bar_y.clamp(
            origin_logical.y + 4.0,
            (origin_logical.y + logical.y - 64.0).max(origin_logical.y + 4.0),
        );
        let bx = origin_logical.x + sel.left();
        let by = origin_logical.y + sel.top();
        let mode = if target_window.is_some() {
            "window"
        } else {
            "region"
        };
        let hwnd = target_window.as_ref().map(|w| w.0).unwrap_or(0);
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--record")
            .arg(sx.to_string())
            .arg(sy.to_string())
            .arg(sw.to_string())
            .arg(sh.to_string())
            .arg(self.cfg.record_fps.to_string())
            .arg(&self.cfg.record_format)
            .arg(&self.cfg.save_dir)
            .arg(format!("{bar_x:.1}"))
            .arg(format!("{bar_y:.1}"))
            .arg(format!("{}", self.cfg.record_countdown))
            .arg("")
            .arg(mode)
            .arg(hwnd.to_string())
            .arg(format!("{bx:.1}"))
            .arg(format!("{by:.1}"))
            .arg(format!("{:.1}", sel.width()))
            .arg(format!("{:.1}", sel.height()))
            .arg(format!("{:.3}", self.view_scale.max(0.1)))
            .arg(if self.cfg.record_mouse { "1" } else { "0" })
            .arg(&self.cfg.record_audio)
            .env("ZEPHIN_DATA_DIR", &self.cfg.data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().map_err(|e| format!("启动录屏失败: {e}"))?;
        Ok(())
    }

    fn spawn_record(&self, screen: Rect) -> Result<(), String> {
        let Some(sel) = self.selection else {
            return Err("请先选择录屏区域".into());
        };
        self.spawn_record_with(screen, sel, self.record_window.clone())
    }

    fn spawn_record_fullscreen(&self, screen: Rect) -> Result<(), String> {
        self.spawn_record_with(screen, screen, None)
    }

    fn spawn_pin_buffer(
        &self,
        img: &RgbaImage,
        abs_x: i32,
        abs_y: i32,
        pw: u32,
        ph: u32,
        scale: f32,
    ) -> Result<(), String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "zephin-shot-pin-{}-{nanos}.png",
            std::process::id()
        ));
        img.save_with_format(&path, image::ImageFormat::Png)
            .map_err(|e| format!("写入临时图片失败: {e}"))?;
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--pin")
            .arg(&path)
            .arg(abs_x.to_string())
            .arg(abs_y.to_string())
            .arg(pw.to_string())
            .arg(ph.to_string())
            .arg(format!("{scale}"))
            .arg(&self.cfg.save_dir)
            .env("ZEPHIN_PIN_SHARED_DIR", &self.cfg.shared_dir)
            .env("ZEPHIN_PIN_OCR_MODEL", &self.cfg.ocr_model)
            .env("ZEPHIN_DATA_DIR", &self.cfg.data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().map_err(|e| format!("启动固定窗口失败: {e}"))?;
        Ok(())
    }

    fn save_to_disk(&self, img: &RgbaImage) -> Result<String, String> {
        crate::save_rgba_png(img, &self.cfg.save_dir, "Screenshot")
    }

    fn copy_to_clipboard(img: &RgbaImage) -> Result<(), String> {
        crate::copy_rgba_to_clipboard(img)
    }

    fn spawn_pin(&self, img: &RgbaImage, sel: Rect) -> Result<(), String> {
        let vs = self.view_scale.max(0.1);
        let px = self.origin.0 + (sel.min.x * vs).round() as i32;
        let py = self.origin.1 + (sel.min.y * vs).round() as i32;
        let pw = (sel.width() * vs).round().max(1.0) as u32;
        let ph = (sel.height() * vs).round().max(1.0) as u32;
        self.spawn_pin_buffer(img, px, py, pw, ph, vs)
    }

    fn handle_keys(&mut self, ctx: &egui::Context, screen: Rect) {
        if self.ocr_panel {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.ocr_panel = false;
            }
            return;
        }
        if self.pending_export.is_some() || self.frozen {
            // 冻结帧/等待导出期间其余快捷键失效，但始终允许 Esc 关闭窗口避免卡死。
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.close_or_idle(&ctx);
            }
            return;
        }
        if self.editing.is_some() {
            return;
        }
        // 快捷输入框（或取色器等）聚焦时不要把按键当成工具快捷键
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let ctrl = ctx.input(|i| i.modifiers.ctrl);
        let shift = ctx.input(|i| i.modifiers.shift);
        let pressed = |key: egui::Key| ctx.input(|i| i.key_pressed(key));
        if pressed(egui::Key::Tab)
            && self.selection.is_none()
            && self.smart_mode != SmartMode::Disabled
        {
            self.smart_mode = if self.smart_mode == SmartMode::SubElement {
                SmartMode::Window
            } else {
                SmartMode::SubElement
            };
            self.smart_candidates.clear();
            self.smart_index = 0;
            self.smart_query_pos = None;
            self.smart_anim = None;
            return;
        }
        if self.mode == OverlayMode::Record {
            if pressed(egui::Key::Escape) {
                self.close_or_idle(&ctx);
            } else if pressed(egui::Key::Enter) && self.selection.is_some() {
                match self.spawn_record(screen) {
                    Ok(()) => self.close_or_idle(&ctx),
                    Err(err) => self.show_toast(err, true),
                }
            }
            return;
        }
        if self.mode == OverlayMode::Scroll {
            if pressed(egui::Key::Escape) {
                self.close_or_idle(&ctx);
            } else if pressed(egui::Key::Enter) && self.selection.is_some() {
                match self.spawn_scroll_proc(ctx, screen) {
                    Ok(()) => self.close_or_idle(&ctx),
                    Err(err) => self.show_toast(err, true),
                }
            }
            return;
        }

        if ctrl && pressed(egui::Key::C) {
            if !self.selected_indices().is_empty() {
                self.copy_selected();
                return;
            }
            self.begin_export(ExportKind::Copy, ctx);
            return;
        }
        if ctrl && pressed(egui::Key::V) {
            if !self.ann_clipboard.is_empty() {
                self.paste_clipboard(14.0);
                return;
            }
        }
        if ctrl && pressed(egui::Key::D) {
            if !self.selected_indices().is_empty() {
                self.copy_selected();
                self.paste_clipboard(14.0);
                return;
            }
        }
        if ctrl && pressed(egui::Key::A) {
            if !self.annotations.is_empty() {
                self.selected_ann = Some(0);
                self.multi_sel = (1..self.annotations.len()).collect();
                return;
            }
        }
        if ctrl && pressed(egui::Key::S) {
            self.begin_export(ExportKind::Save, ctx);
            return;
        }
        if ctrl && pressed(egui::Key::Z) {
            if shift {
                self.redo();
            } else {
                self.undo();
            }
            return;
        }
        if ctrl && pressed(egui::Key::Y) {
            self.redo();
            return;
        }
        if pressed(egui::Key::Escape) {
            if self.ann_marquee.is_some() {
                self.ann_marquee = None;
            } else if self.group_drag.is_some() {
                self.group_drag = None;
            } else if self.ann_rotate.is_some() {
                self.ann_rotate = None;
            } else if self.ann_node.is_some() {
                self.ann_node = None;
            } else if self.ann_resize.is_some() {
                self.ann_resize = None;
            } else if self.ann_drag.is_some() {
                self.ann_drag = None;
            } else if self.sel_drag.is_some() || self.drawing.is_some() {
                self.sel_drag = None;
                self.drawing = None;
            } else if self.selected_ann.is_some() || !self.multi_sel.is_empty() {
                self.clear_ann_selection();
            } else {
                self.close_or_idle(&ctx);
            }
            return;
        }
        if pressed(egui::Key::Delete) || pressed(egui::Key::Backspace) {
            self.delete_selected();
            return;
        }
        // 方向键微调所有选中元素：1px，Shift+方向键 10px（拖手柄时的精确补充）
        {
            let ids = self.selected_indices();
            if !ids.is_empty() {
                let step = if shift { 10.0 } else { 1.0 };
                let mut d = egui::vec2(0.0, 0.0);
                if pressed(egui::Key::ArrowLeft) {
                    d.x -= step;
                }
                if pressed(egui::Key::ArrowRight) {
                    d.x += step;
                }
                if pressed(egui::Key::ArrowUp) {
                    d.y -= step;
                }
                if pressed(egui::Key::ArrowDown) {
                    d.y += step;
                }
                if d != egui::vec2(0.0, 0.0) {
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Background,
                        egui::Id::new("zephin_nudge_measure"),
                    ));
                    let mut union = Rect::NOTHING;
                    for idx in &ids {
                        union = union.union(self.annotations[*idx].bounds(&painter));
                    }
                    let mut delta = d;
                    if let Some(sel) = self.selection {
                        if union.left() + delta.x < sel.left() {
                            delta.x = sel.left() - union.left();
                        }
                        if union.right() + delta.x > sel.right() {
                            delta.x = sel.right() - union.right();
                        }
                        if union.top() + delta.y < sel.top() {
                            delta.y = sel.top() - union.top();
                        }
                        if union.bottom() + delta.y > sel.bottom() {
                            delta.y = sel.bottom() - union.bottom();
                        }
                    }
                    if delta != egui::vec2(0.0, 0.0) {
                        self.push_undo();
                        for idx in &ids {
                            self.annotations[*idx].translate(delta);
                        }
                    }
                    return;
                }
            }
        }
        if pressed(egui::Key::Enter) {
            if self.selection.is_some() {
                self.begin_export(ExportKind::Copy, ctx);
            }
            return;
        }
        if !ctrl {
            if pressed(egui::Key::P) {
                if self.selection.is_some() {
                    self.begin_export(ExportKind::Pin, ctx);
                }
                return;
            }
            let tool = if pressed(egui::Key::V) {
                Some(Tool::Move)
            } else if pressed(egui::Key::R) {
                Some(Tool::Rect)
            } else if pressed(egui::Key::O) {
                Some(Tool::Ellipse)
            } else if pressed(egui::Key::A) {
                Some(Tool::Arrow)
            } else if pressed(egui::Key::L) {
                Some(Tool::Line)
            } else if pressed(egui::Key::B) {
                Some(Tool::Pen)
            } else if pressed(egui::Key::H) {
                Some(Tool::Highlight)
            } else if pressed(egui::Key::M) {
                Some(Tool::Mosaic)
            } else if pressed(egui::Key::T) {
                Some(Tool::Text)
            } else if pressed(egui::Key::N) {
                Some(Tool::Number)
            } else if pressed(egui::Key::E) {
                Some(Tool::Eraser)
            } else if pressed(egui::Key::F) {
                Some(Tool::Symbol)
            } else if pressed(egui::Key::Q) {
                Some(Tool::Bubble)
            } else if pressed(egui::Key::K) {
                Some(Tool::Bracket)
            } else if pressed(egui::Key::S) {
                Some(Tool::Spotlight)
            } else if pressed(egui::Key::D) {
                Some(Tool::Measure)
            } else if pressed(egui::Key::W) {
                Some(Tool::Watermark)
            } else if pressed(egui::Key::G) {
                Some(Tool::Blur)
            } else if pressed(egui::Key::Y) {
                Some(Tool::HighlightPen)
            } else if pressed(egui::Key::U) {
                Some(Tool::MosaicPen)
            } else if pressed(egui::Key::J) {
                Some(Tool::Laser)
            } else if pressed(egui::Key::X) {
                Some(Tool::EraserRect)
            } else {
                None
            };
            if let Some(tool) = tool {
                self.set_tool(tool);
            }
        }
    }

    fn handle_pointer(&mut self, ui: &mut egui::Ui, screen: Rect) {
        if self.frozen || self.ocr_panel {
            return;
        }
        // 右键取消截图（PixPin/微信等通行交互；工具栏上不响应以免误触）
        if ui.ctx().input(|i| i.pointer.secondary_clicked()) {
            let p = ui
                .ctx()
                .input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos()));
            let over_toolbar = p.map(|q| self.toolbar_rect.contains(q)).unwrap_or(false);
            if !over_toolbar {
                warm_log(&self.cfg, "right-click cancel");
                self.close_or_idle(ui.ctx());
                return;
            }
        }
        // 指针位于任何 egui 浮层控件（工具栏、取色器弹窗、快捷输入框等）上时，
        // 不把事件透传给下方画布，避免拖动取色浮窗时误拖元素。
        let over_ui = ui.ctx().is_pointer_over_egui();
        let interacting = self.sel_drag.is_some()
            || self.drawing.is_some()
            || self.ann_drag.is_some()
            || self.ann_resize.is_some()
            || self.ann_node.is_some()
            || self.ann_rotate.is_some();
        if over_ui && !interacting {
            if self.editing.is_none() {
                ui.ctx().set_cursor_icon(CursorIcon::Default);
                return;
            }
        }
        if self.editing.is_some() {
            // 文字编辑中：点击输入框外才提交，避免误画
            let (p_pressed, p_pos) = ui.input(|i| {
                (
                    i.pointer.primary_pressed(),
                    i.pointer.interact_pos().or(i.pointer.hover_pos()),
                )
            });
            if p_pressed && p_pos.map(|p| !self.edit_rect.contains(p)).unwrap_or(true) {
                self.commit_text();
            }
            return;
        }
        let (hover_pos, interact_pos, pressed, released, down) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.interact_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.pointer.primary_down(),
            )
        });
        let pos = interact_pos.or(hover_pos);
        let pos = pos.map(|p| {
            Pos2::new(
                p.x.clamp(screen.left(), screen.right() - 1.0),
                p.y.clamp(screen.top(), screen.bottom() - 1.0),
            )
        });
        let over_toolbar = pos
            .map(|p| self.toolbar_rect.contains(p) || self.tool_menu_rect.contains(p))
            .unwrap_or(false);
        // 工具组下拉菜单打开时：点在菜单/按钮之外只关闭菜单，不把该次点击传给画布
        if self.tool_menu_open.is_some() && pressed && !over_toolbar {
            self.tool_menu_open = None;
            self.tool_menu_rect = Rect::NOTHING;
            return;
        }

        // 激光笔：按下拖动时记录轨迹点（自动淡出，不参与导出）
        if self.tool == Tool::Laser && down && !over_toolbar {
            if let (Some(p), Some(sel)) = (pos, self.selection) {
                if sel.contains(p) {
                    let add = self
                        .laser
                        .last()
                        .map(|(lp, _)| (*lp - p).length() >= 1.5)
                        .unwrap_or(true);
                    if add {
                        self.laser.push((p, Instant::now()));
                    }
                    ui.ctx().request_repaint();
                }
            }
        }

        // 悬停窗口识别 + 智能自动框选（UIA 缓存命中路径：最深元素 → 父级 → 窗口）
        if self.selection.is_none() && self.sel_drag.is_none() {
            let new_hover = if over_toolbar {
                None
            } else {
                pos.and_then(|p| self.window_at(p))
            };
            if new_hover != self.hover_window {
                self.hover_window = new_hover;
                self.smart_candidates.clear();
                self.smart_index = 0;
            }
            if !over_toolbar && self.smart_mode == SmartMode::SubElement {
                if let Some(p) = pos {
                    let moved = self
                        .smart_query_pos
                        .map(|q| (q - p).length())
                        .unwrap_or(1e9);
                    if moved > 2.0
                        || (moved > 0.15
                            && self.smart_last_request.elapsed() > Duration::from_millis(32))
                    {
                        let (ax, ay) = self.local_to_abs(screen, p);
                        let target_hwnd = self
                            .window_at(p)
                            .and_then(|i| self.windows.get(i))
                            .map(|w| w.hwnd)
                            .unwrap_or(0);
                        self.smart.request(target_hwnd, ax, ay);
                        self.smart_query_pos = Some(p);
                        self.smart_last_request = Instant::now();
                    }
                }
                if let Some(cands) = self.smart.poll() {
                    let stale = match (self.smart_query_pos, pos) {
                        (Some(q), Some(cur)) => (q - cur).length() > 96.0,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if !stale {
                        self.apply_smart_result(cands, screen);
                    }
                }
            } else if self.smart_mode == SmartMode::Disabled {
                self.smart_candidates.clear();
            }
        } else if self.selection.is_some() {
            self.smart_candidates.clear();
            self.smart_anim = None;
            self.smart_query_pos = None;
        }

        // 滚轮：直接按原始事件计步（每个滚轮刻度一步，无冷却；一帧多个刻度一次性生效，
        // 与上游 Qt 事件累积一致）。未选区切候选；移动工具下以中心缩放选区（每刻度每边 1px）；
        // 标注工具调线宽。
        let mut wheel_units = 0.0_f32;
        ui.input(|i| {
            for ev in &i.events {
                if let egui::Event::MouseWheel { unit, delta, .. } = ev {
                    let lines = match unit {
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Point => delta.y / 80.0,
                        egui::MouseWheelUnit::Page => delta.y * 3.0,
                    };
                    wheel_units += lines;
                }
            }
        });
        if wheel_units.abs() > 0.001 {
            self.wheel_accum += wheel_units;
        }
        let steps = if self.wheel_accum >= 1.0 || self.wheel_accum <= -1.0 {
            let n = self.wheel_accum.trunc() as i32;
            self.wheel_accum -= n as f32;
            n
        } else {
            0
        };
        if steps != 0 && !over_toolbar {
            if self.selection.is_none() && self.sel_drag.is_none() {
                if self.smart_mode != SmartMode::Disabled {
                    // 向上滚（正）= 扩大范围（向父级/窗口）；向下 = 缩小（向元素）
                    self.cycle_candidate(screen, steps);
                }
            } else if let Some(sel) = self.selection {
                // 选中了标注元素时，滚轮调整该元素大小（以元素中心为锚点缩放，每格约 6%）
                if let Some(idx) = self.selected_ann {
                    if idx < self.annotations.len() {
                        let painter = ui.painter().clone();
                        let old = self.annotations[idx].local_bounds(&painter);
                        let factor = if steps > 0 {
                            1.06_f32.powi(steps)
                        } else {
                            0.94_f32.powi(-steps)
                        };
                        let nw = (old.width() * factor)
                            .clamp(12.0, sel.width().max(12.0));
                        let nh = (old.height() * factor)
                            .clamp(12.0, sel.height().max(12.0));
                        let center = old.center();
                        let mut new_rect = Rect::from_center_size(center, egui::vec2(nw, nh));
                        let dx = if new_rect.left() < sel.left() {
                            sel.left() - new_rect.left()
                        } else if new_rect.right() > sel.right() {
                            sel.right() - new_rect.right()
                        } else {
                            0.0
                        };
                        let dy = if new_rect.top() < sel.top() {
                            sel.top() - new_rect.top()
                        } else if new_rect.bottom() > sel.bottom() {
                            sel.bottom() - new_rect.bottom()
                        } else {
                            0.0
                        };
                        new_rect = new_rect.translate(egui::vec2(dx, dy));
                        let mut updated = self.annotations[idx].clone();
                        updated.resize_to_bounds(old, new_rect);
                        self.push_undo();
                        self.annotations[idx] = updated;
                        ui.ctx().request_repaint();
                        if over_toolbar {
                            return;
                        }
                    }
                    ui.ctx().request_repaint();
                } else if self.tool == Tool::Move {
                    let min_size = 24.0_f32;
                    let max_inset = ((sel.width().min(sel.height()) - min_size) / 2.0)
                        .floor()
                        .max(0.0);
                    let max_outset = [
                        sel.left() - screen.left(),
                        sel.top() - screen.top(),
                        screen.right() - sel.right(),
                        screen.bottom() - sel.bottom(),
                    ]
                    .into_iter()
                    .fold(f32::INFINITY, f32::min)
                    .floor()
                    .max(0.0);
                    let mut delta = steps as f32;
                    if delta > 0.0 {
                        delta = delta.min(max_outset);
                    } else {
                        delta = delta.max(-max_inset);
                    }
                    if delta != 0.0 {
                        let grown = Rect::from_min_max(
                            Pos2::new(sel.left() - delta, sel.top() - delta),
                            Pos2::new(sel.right() + delta, sel.bottom() + delta),
                        );
                        self.selection = Some(grown);
                        self.region_ops = vec![(grown, true)];
                    }
                } else {
                    self.width = (self.width + steps as f32).clamp(1.0, 20.0);
                }
            }
            ui.ctx().request_repaint();
        }

        // 鼠标光标
        if !over_toolbar {
            let cursor = if self.selection.is_none() {
                CursorIcon::Crosshair
            } else if self.tool == Tool::Move {
                if let (Some(sel), Some(p)) = (self.selection, pos) {
                    // 1) 已选元素：旋转手柄 / 节点手柄 / 8 向缩放手柄（均按元素旋转后的位置判定）
                    let painter = ui.painter().clone();
                    let single_sel = self.multi_sel.is_empty();
                    let ann_handle_cursor = if !single_sel { None } else { self.selected_ann.and_then(|idx| {
                        let ann = self.annotations.get(idx)?;
                        let lb = ann.local_bounds(&painter);
                        let pivot = ann.pivot(&painter);
                        let rot = ann.rotation;
                        if self.ann_rotate.is_some()
                            || (rotation_handle_pos(ann, &painter) - p).length() <= 9.0
                        {
                            return Some(if self.ann_rotate.is_some() {
                                CursorIcon::Grabbing
                            } else {
                                CursorIcon::Grab
                            });
                        }
                        let lp = crate::annot::rot_pt(p, pivot, -rot);
                        if is_node_edited(ann) {
                            return hit_node_handle(ann, lp, 8.0).map(|_| CursorIcon::Move);
                        }
                        hit_ann_handle(lb, lp, 8.0).map(|h| match h {
                            AnnHandle::TL | AnnHandle::BR => CursorIcon::ResizeNwSe,
                            AnnHandle::TR | AnnHandle::BL => CursorIcon::ResizeNeSw,
                            AnnHandle::L | AnnHandle::R => CursorIcon::ResizeHorizontal,
                            AnnHandle::T | AnnHandle::B => CursorIcon::ResizeVertical,
                        })
                    }) };
                    if let Some(c) = ann_handle_cursor {
                        c
                    } else if self.is_ann_selected_hit(p, &painter) {
                        // 2) 悬停在已选元素本体上：移动光标
                        CursorIcon::Move
                    } else if self.selected_indices().is_empty()
                        && self.annotations.iter().rev().any(|ann| {
                            sel.contains(p) && ann.hit_test(p, &painter)
                        })
                    {
                        // 3) 未选中但悬停在任意标注元素上：提示可拖动
                        CursorIcon::Move
                    } else {
                        // 4) 选区手柄 / 选区内部 / 空白
                        match hit_handle(sel, p, 7.0) {
                            Some(Handle::TL | Handle::BR) => CursorIcon::ResizeNwSe,
                            Some(Handle::TR | Handle::BL) => CursorIcon::ResizeNeSw,
                            Some(Handle::L | Handle::R) => CursorIcon::ResizeHorizontal,
                            Some(Handle::T | Handle::B) => CursorIcon::ResizeVertical,
                            None if sel.contains(p) => CursorIcon::Move,
                            None => CursorIcon::Default,
                        }
                    }
                } else {
                    CursorIcon::Default
                }
            } else if self.selection.map(|s| s.contains(pos.unwrap_or(Pos2::ZERO))).unwrap_or(false)
            {
                CursorIcon::Crosshair
            } else {
                CursorIcon::Default
            };
            ui.ctx().set_cursor_icon(cursor);
        }

        if over_toolbar {
            return;
        }

        if pressed {
            if let Some(p) = pos {
                if let Some(sel) = self.selection {
                    if self.tool == Tool::Move {
                        let painter = ui.painter().clone();
                        // 双击文字/气泡/水印：重新进入文本编辑
                        let dbl = ui.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary));
                        if dbl && sel.contains(p) {
                            if let Some(idx) = self
                                .annotations
                                .iter()
                                .enumerate()
                                .rev()
                                .find(|(_, ann)| {
                                    matches!(
                                        ann.shape,
                                        Shape::Text { .. } | Shape::Bubble { .. } | Shape::Watermark { .. }
                                    ) && ann.hit_test(p, &painter)
                                })
                                .map(|(i, _)| i)
                            {
                                self.set_single_selection(idx);
                                self.start_edit_existing(idx);
                                return;
                            }
                        }
                        // 先检测已选元素的旋转手柄，再检测节点手柄 / 8 向缩放手柄（多选时不显示单元素手柄）
                        if self.multi_sel.is_empty() {
                        if let Some(idx) = self.selected_ann {
                            let rot_hit = self.annotations.get(idx).and_then(|ann| {
                                let rh = rotation_handle_pos(ann, &painter);
                                if (rh - p).length() <= 9.0 {
                                    let center = ann.pivot(&painter);
                                    let start = (p.y - center.y).atan2(p.x - center.x);
                                    Some((center, start, ann.rotation, ann.clone()))
                                } else {
                                    None
                                }
                            });
                            if let Some((center, start, rot0, original)) = rot_hit {
                                self.push_undo();
                                self.sel_drag = None;
                                self.ann_drag = None;
                                self.ann_resize = None;
                                self.ann_node = None;
                                self.ann_rotate = Some((idx, center, start, rot0, original));
                                return;
                            }
                            let node_hit = self.annotations.get(idx).and_then(|ann| {
                                if !is_node_edited(ann) {
                                    return None;
                                }
                                let pivot = ann.pivot(&painter);
                                let lp = crate::annot::rot_pt(p, pivot, -ann.rotation);
                                hit_node_handle(ann, lp, 8.0).map(|k| (k, ann.clone(), pivot))
                            });
                            if let Some((kind, original, _pivot)) = node_hit {
                                self.push_undo();
                                self.sel_drag = None;
                                self.ann_drag = None;
                                self.ann_resize = None;
                                self.ann_rotate = None;
                                self.ann_node = Some((idx, kind, original));
                                return;
                            }
                            let is_node = self.annotations.get(idx).is_some_and(is_node_edited);
                            let hit = if is_node {
                                None
                            } else {
                                self.annotations.get(idx).and_then(|ann| {
                                    let lb = ann.local_bounds(&painter);
                                    let pivot = ann.pivot(&painter);
                                    let lp = crate::annot::rot_pt(p, pivot, -ann.rotation);
                                    hit_ann_handle(lb, lp, 7.0).map(|h| (h, lb, ann.clone(), lp))
                                })
                            };
                            if let Some((h, b, original, lp)) = hit {
                                self.push_undo();
                                self.sel_drag = None;
                                self.ann_drag = None;
                                self.ann_resize = Some((idx, h, b, lp, original));
                                return;
                            }
                        }
                        }
                        // 再命中已有标注（按实际线条/可见区域），命中则选中并准备拖动（Shift 点选/取消，多选整体拖动）
                        if sel.contains(p) {
                            if let Some(idx) = self
                                .annotations
                                .iter()
                                .enumerate()
                                .rev()
                                .find(|(_, ann)| ann.hit_test(p, &painter))
                                .map(|(i, _)| i)
                            {
                                let mod_shift = ui.input(|i| i.modifiers.shift);
                                if mod_shift {
                                    self.toggle_ann_selection(idx);
                                    self.press_candidate = None;
                                    self.snap_guides.clear();
                                    self.sel_drag = None;
                                    self.ann_drag = None;
                                    return;
                                }
                                if !self.is_ann_selected(idx) {
                                    self.set_single_selection(idx);
                                    if matches!(
                                        self.annotations[idx].shape,
                                        Shape::Text { .. } | Shape::Bubble { .. } | Shape::Watermark { .. }
                                    ) {
                                        self.quick_focus = true;
                                    }
                                }
                                self.press_candidate = None;
                                self.snap_guides.clear();
                                self.sel_drag = None;
                                self.push_undo();
                                let ids = self.selected_indices();
                                let origs: Vec<(usize, Annotation)> = ids
                                    .iter()
                                    .filter_map(|i| {
                                        self.annotations.get(*i).cloned().map(|a| (*i, a))
                                    })
                                    .collect();
                                self.group_drag = Some((origs, p));
                                self.ann_drag = None;
                                return;
                            }
                        }
                        self.selected_ann = None;
                        self.multi_sel.clear();
                        let mod_shift = ui.input(|i| i.modifiers.shift);
                        let mod_alt = ui.input(|i| i.modifiers.alt);
                        let mod_ctrl = ui.input(|i| i.modifiers.ctrl);
                        if mod_ctrl && !mod_shift && !mod_alt {
                            // Ctrl+拖动：框选多个标注元素
                            self.ann_marquee = Some((p, p));
                            self.sel_drag = None;
                            self.group_drag = None;
                            return;
                        }
                        if mod_shift || mod_alt {
                            // Shift+拖动：加选区域；Alt+拖动：减选区域
                            self.record_window = None;
                            self.snap_guides.clear();
                            self.press_candidate = None;
                            self.sel_region_mode = Some(mod_shift);
                            self.sel_drag_current = p;
                            self.sel_drag = Some(SelDrag::New { start: p });
                            return;
                        }
                        if let Some(handle) = hit_handle(sel, p, 7.0) {
                            self.record_window = None;
                            self.rebuild_snap_edges(screen);
                            self.snap_guides.clear();
                            self.press_candidate = None;
                            self.sel_drag = Some(SelDrag::Resize { handle, orig: sel });
                        } else if sel.contains(p) {
                            self.record_window = None;
                            self.snap_guides.clear();
                            self.sel_drag = Some(SelDrag::Move {
                                start_ptr: p,
                                orig: sel,
                            });
                        } else {
                            self.rebuild_snap_edges(screen);
                            self.snap_guides.clear();
                            self.press_candidate = self.current_candidate(screen).map(|c| c.rect);
                            let snapped = self.snap_point(p, screen, false).0;
                            self.sel_drag_current = snapped;
                            self.sel_drag = Some(SelDrag::New { start: snapped });
                        }
                    } else if sel.contains(p) {
                        match self.tool {
                            Tool::Text => self.start_text(p),
                            Tool::Bubble => self.start_bubble(p),
                            Tool::Symbol => {
                                self.push_undo();
                                let mut ann = Annotation::plain(
                                    Shape::Symbol { pos: p, kind: self.symbol_kind },
                                    self.color,
                                    self.width,
                                    self.font_size,
                                );
                                ann.bold = self.font_bold;
                                self.annotations.push(ann);
                                self.remember_color(self.color);
                            }
                            Tool::Watermark => {
                                self.push_undo();
                                let mut ann = Annotation::plain(
                                    Shape::Watermark { pos: p, text: "机密".to_string() },
                                    self.color,
                                    self.width,
                                    self.font_size.max(20.0),
                                );
                                ann.bold = true;
                                self.annotations.push(ann);
                                let idx = self.annotations.len() - 1;
                                self.selected_ann = Some(idx);
                                self.tool = Tool::Move;
                                self.quick_focus = true;
                            }
                            Tool::Number => {
                                self.push_undo();
                                let n = self.next_number;
                                self.next_number += 1;
                                let mut ann = Annotation::plain(
                                    Shape::Number { pos: p, n },
                                    self.color,
                                    self.width,
                                    self.font_size,
                                );
                                ann.bold = self.font_bold;
                                ann.align = self.font_align;
                                self.annotations.push(ann);
                            }
                            Tool::Eraser => {
                                let painter = ui.painter().clone();
                                self.erase_at(p, &painter);
                            }
                            Tool::Laser => {}
                            Tool::Move => {}
                            tool if tool.is_draggable() => {
                                let cp = self.clamp_to_selection(p, sel);
                                self.drawing = Some(Drawing {
                                    start: cp,
                                    current: cp,
                                    points: vec![cp],
                                });
                            }
                            _ => {}
                        }
                    } else if self.tool == Tool::Text {
                        // 文字工具点击选区外：提交已有输入并忽略
                    }
                } else {
                    self.rebuild_snap_edges(screen);
                    self.snap_guides.clear();
                    let target = self.current_candidate(screen).map(|c| c.rect);
                    self.press_candidate = target;
                    self.record_window = if self.mode == OverlayMode::Record {
                        target.and_then(|tr| {
                            self.hover_window
                                .and_then(|i| self.windows.get(i))
                                .filter(|w| {
                                    (w.rect.min - tr.min).length() < 4.0
                                        && (w.rect.max - tr.max).length() < 4.0
                                })
                                .map(|w| (w.hwnd, w.title.clone()))
                        })
                    } else {
                        None
                    };
                    let snapped = self.snap_point(p, screen, false).0;
                    self.sel_drag_current = snapped;
                    self.sel_drag = Some(SelDrag::New { start: snapped });
                }
            }
        }

        if down {
            if let Some(p) = pos {
                if let Some((start, _)) = self.ann_marquee {
                    self.ann_marquee = Some((start, p));
                    return;
                }
                if let Some((origs, start)) = self.group_drag.clone() {
                    let total = p - start;
                    let painter = ui.painter().clone();
                    // 用未平移的原始包围框求并集，再对「总位移」做一次边界夹取，避免重复叠加导致反向跳
                    let mut union = Rect::NOTHING;
                    for (_, ann) in &origs {
                        union = union.union(ann.bounds(&painter));
                    }
                    let mut d = total;
                    if let Some(sel) = self.selection {
                        if union.left() + d.x < sel.left() {
                            d.x = sel.left() - union.left();
                        }
                        if union.right() + d.x > sel.right() {
                            d.x = sel.right() - union.right();
                        }
                        if union.top() + d.y < sel.top() {
                            d.y = sel.top() - union.top();
                        }
                        if union.bottom() + d.y > sel.bottom() {
                            d.y = sel.bottom() - union.bottom();
                        }
                    }
                    for (idx, ann) in &origs {
                        if *idx < self.annotations.len() {
                            let mut a = ann.clone();
                            a.translate(d);
                            self.annotations[*idx] = a;
                        }
                    }
                    ui.ctx().request_repaint();
                    return;
                }
                let rotate_state = self
                    .ann_rotate
                    .as_ref()
                    .map(|(i, c, s0, r0, a)| (*i, *c, *s0, *r0, a.clone()));
                if let Some((idx, center, start_ang, orig_rot, orig_ann)) = rotate_state {
                    if idx < self.annotations.len() {
                        let ang = (p.y - center.y).atan2(p.x - center.x);
                        let mut updated = orig_ann;
                        updated.rotation = orig_rot + (ang - start_ang);
                        updated.rot_center = Some(center);
                        self.annotations[idx] = updated;
                        ui.ctx().request_repaint();
                    } else {
                        self.ann_rotate = None;
                    }
                    return;
                }
                let node_state = self.ann_node.as_ref().map(|(i, k, a)| (*i, *k, a.clone()));
                if let Some((idx, kind, orig_ann)) = node_state {
                    if idx < self.annotations.len() {
                        let painter = ui.painter().clone();
                        let center = orig_ann.pivot(&painter);
                        let lp = crate::annot::rot_pt(p, center, -orig_ann.rotation);
                        let target = if orig_ann.rotation.abs() < 1e-4 {
                            self.selection
                                .map(|sel| Pos2::new(lp.x.clamp(sel.left(), sel.right()), lp.y.clamp(sel.top(), sel.bottom())))
                                .unwrap_or(lp)
                        } else {
                            lp
                        };
                        let mut updated = orig_ann;
                        match kind {
                            NodeKind::Start => updated.move_endpoint(true, target),
                            NodeKind::End => updated.move_endpoint(false, target),
                            NodeKind::Ctrl => updated.set_arrow_bend_from_point(target),
                        }
                        self.annotations[idx] = updated;
                        ui.ctx().request_repaint();
                    } else {
                        self.ann_node = None;
                    }
                    return;
                }
                let resize_state = self
                    .ann_resize
                    .as_ref()
                    .map(|(i, h, o, s, a)| (*i, *h, *o, *s, a.clone()));
                if let Some((idx, handle, orig, start, orig_ann)) = resize_state {
                    if idx < self.annotations.len() {
                        let (mut l, mut t, mut r, mut b) =
                            (orig.left(), orig.top(), orig.right(), orig.bottom());
                        // 指针换算到元素本地（未旋转）坐标系再计算缩放
                        let pivot = orig_ann.pivot(&ui.painter().clone());
                        let lp = crate::annot::rot_pt(p, pivot, -orig_ann.rotation);
                        let dx = lp.x - start.x;
                        let dy = lp.y - start.y;
                        match handle {
                            AnnHandle::TL => {
                                l = (l + dx).min(r - 8.0);
                                t = (t + dy).min(b - 8.0);
                            }
                            AnnHandle::T => t = (t + dy).min(b - 8.0),
                            AnnHandle::TR => {
                                r = (r + dx).max(l + 8.0);
                                t = (t + dy).min(b - 8.0);
                            }
                            AnnHandle::R => r = (r + dx).max(l + 8.0),
                            AnnHandle::BR => {
                                r = (r + dx).max(l + 8.0);
                                b = (b + dy).max(t + 8.0);
                            }
                            AnnHandle::B => b = (b + dy).max(t + 8.0),
                            AnnHandle::BL => {
                                l = (l + dx).min(r - 8.0);
                                b = (b + dy).max(t + 8.0);
                            }
                            AnnHandle::L => l = (l + dx).min(r - 8.0),
                        }
                        if orig_ann.rotation.abs() < 1e-4 {
                            if let Some(sel) = self.selection {
                                l = l.max(sel.left());
                                t = t.max(sel.top());
                                r = r.min(sel.right());
                                b = b.min(sel.bottom());
                            }
                        }
                        let new_bounds =
                            Rect::from_min_max(Pos2::new(l, t), Pos2::new(r.max(l + 8.0), b.max(t + 8.0)));
                        // 始终基于「按下时的原始标注副本」映射到新外接框，避免在已缩放结果上反复缩放导致指数级跳动
                        let mut updated = orig_ann;
                        updated.resize_to_bounds(orig, new_bounds);
                        self.annotations[idx] = updated;
                        ui.ctx().request_repaint();
                    } else {
                        self.ann_resize = None;
                    }
                    return;
                }
                if let Some((idx, last)) = self.ann_drag {
                    if idx < self.annotations.len() {
                        let delta = p - last;
                        if delta.length() > 0.0 {
                            if let Some(sel) = self.selection {
                                let b = {
                                    let painter = ui.painter().clone();
                                    let mut ann = self.annotations[idx].clone();
                                    ann.translate(delta);
                                    ann.bounds(&painter)
                                };
                                let dx = if b.left() < sel.left() {
                                    sel.left() - b.left()
                                } else if b.right() > sel.right() {
                                    sel.right() - b.right()
                                } else {
                                    0.0
                                };
                                let dy = if b.top() < sel.top() {
                                    sel.top() - b.top()
                                } else if b.bottom() > sel.bottom() {
                                    sel.bottom() - b.bottom()
                                } else {
                                    0.0
                                };
                                self.annotations[idx].translate(delta + egui::vec2(dx, dy));
                            } else {
                                self.annotations[idx].translate(delta);
                            }
                            ui.ctx().request_repaint();
                        }
                        self.ann_drag = Some((idx, p));
                    } else {
                        self.ann_drag = None;
                    }
                    return;
                }
                let alt = ui.input(|i| i.modifiers.alt);
                let snapping = matches!(
                    self.sel_drag,
                    Some(SelDrag::New { .. }) | Some(SelDrag::Resize { .. })
                );
                if snapping {
                    let (sp, gx, gy) = self.snap_point(p, screen, alt);
                    self.snap_guides.clear();
                    if let Some(x) = gx {
                        self.snap_guides.push((false, x));
                    }
                    if let Some(y) = gy {
                        self.snap_guides.push((true, y));
                    }
                    if matches!(self.sel_drag, Some(SelDrag::New { .. })) {
                        self.sel_drag_current = sp;
                    }
                    if let Some(SelDrag::Resize { handle, orig }) = self.sel_drag {
                        let (mut left, mut top, mut right, mut bottom) =
                            (orig.left(), orig.top(), orig.right(), orig.bottom());
                        match handle {
                            Handle::TL => {
                                left = sp.x.min(right - 8.0);
                                top = sp.y.min(bottom - 8.0);
                            }
                            Handle::TR => {
                                right = sp.x.max(left + 8.0);
                                top = sp.y.min(bottom - 8.0);
                            }
                            Handle::BL => {
                                left = sp.x.min(right - 8.0);
                                bottom = sp.y.max(top + 8.0);
                            }
                            Handle::BR => {
                                right = sp.x.max(left + 8.0);
                                bottom = sp.y.max(top + 8.0);
                            }
                            Handle::L => left = sp.x.min(right - 8.0),
                            Handle::R => right = sp.x.max(left + 8.0),
                            Handle::T => top = sp.y.min(bottom - 8.0),
                            Handle::B => bottom = sp.y.max(top + 8.0),
                        }
                        left = left.clamp(screen.left(), screen.right());
                        right = right.clamp(screen.left(), screen.right());
                        top = top.clamp(screen.top(), screen.bottom());
                        bottom = bottom.clamp(screen.top(), screen.bottom());
                        let new_sel =
                            Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, bottom));
                        self.selection = Some(new_sel);
                        self.region_ops = vec![(new_sel, true)];
                    }
                }
                match &self.sel_drag {
                    Some(SelDrag::New { .. }) => {}
                    Some(SelDrag::Move { start_ptr, orig }) => {
                        let dx = (p.x - start_ptr.x)
                            .clamp(screen.left() - orig.left(), screen.right() - orig.right());
                        let dy = (p.y - start_ptr.y)
                            .clamp(screen.top() - orig.top(), screen.bottom() - orig.bottom());
                        let new_sel = orig.translate(egui::vec2(dx, dy));
                        // 只平移「本帧相对上一帧」的增量，避免每帧重复叠加总位移导致高亮区域飞走
                        let prev_min = self.selection.map(|s| s.min).unwrap_or(orig.min);
                        let step = new_sel.min - prev_min;
                        if step != egui::Vec2::ZERO {
                            for (r, _) in &mut self.region_ops {
                                *r = r.translate(step);
                            }
                        }
                        self.selection = Some(new_sel);
                    }
                    Some(SelDrag::Resize { .. }) | None => {}
                }
                if self.drawing.is_some() {
                    if let Some(sel) = self.selection {
                        let cp = self.clamp_to_selection(p, sel);
                        if let Some(d) = &mut self.drawing {
                            d.current = cp;
                            if matches!(
                                self.tool,
                                Tool::Pen | Tool::HighlightPen | Tool::MosaicPen
                            ) || (self.tool == Tool::Spotlight && self.spotlight_kind == 3)
                            {
                                let last = d.points.last().copied().unwrap_or(cp);
                                if (cp - last).length() >= 1.5 {
                                    d.points.push(cp);
                                }
                            }
                        }
                    }
                }
            }
        }

        if released {
            self.ann_drag = None;
            self.ann_resize = None;
            self.ann_node = None;
            self.ann_rotate = None;
            self.group_drag = None;
            self.snap_guides.clear();
            if let Some((start, end)) = self.ann_marquee.take() {
                let mr = Rect::from_two_pos(start, end);
                if mr.width() > 3.0 || mr.height() > 3.0 {
                    let painter = ui.painter().clone();
                    let hits: Vec<usize> = self
                        .annotations
                        .iter()
                        .enumerate()
                        .filter(|(_, ann)| ann.bounds(&painter).intersects(mr))
                        .map(|(i, _)| i)
                        .collect();
                    if hits.is_empty() {
                        self.selected_ann = None;
                        self.multi_sel.clear();
                    } else {
                        self.selected_ann = Some(hits[0]);
                        self.multi_sel = hits[1..].to_vec();
                    }
                }
            }
            let region_mode = self.sel_region_mode.take();
            if let Some(drag) = self.sel_drag.take() {
                if let SelDrag::New { start } = drag {
                    let end = self.sel_drag_current;
                    let rect = Rect::from_two_pos(start, end);
                    if let Some(add) = region_mode {
                        if rect.width() > 4.0 && rect.height() > 4.0 {
                            self.add_region_op(rect.intersect(screen), add);
                        }
                    } else if rect.width() > 4.0 && rect.height() > 4.0 {
                        self.record_window = None;
                        self.apply_selection(rect.intersect(screen));
                    } else if let Some(target) = self.press_candidate.take() {
                        self.apply_selection(target);
                    } else if let Some(cand) = self.current_candidate(screen) {
                        self.apply_selection(cand.rect);
                    }
                }
            }
            self.press_candidate = None;
            self.finish_drawing();
        }
    }

    fn poll_export(&mut self, ctx: &egui::Context, screen: Rect) {
        // 导出等待超时（1s）：视口截图回调若始终不返回，解冻并恢复快捷键/交互，
        // 避免整个覆盖层永久冻住只能强杀。
        if self.pending_export.is_some() {
            let timed_out = self
                .export_started
                .map(|t| t.elapsed() >= Duration::from_millis(1000))
                .unwrap_or(true);
            if timed_out {
                self.pending_export = None;
                self.export_started = None;
                self.shot_result = None;
                self.shot_requested = false;
                self.frozen = false;
                self.show_toast("导出超时，请重试（Esc 可关闭）", true);
                ctx.request_repaint();
                return;
            }
        }
        let Some(slot) = self.shot_result.clone() else {
            return;
        };
        let taken = slot.lock().ok().and_then(|mut g| g.take());
        let Some(shot) = taken else {
            return;
        };
        let Some(sel) = self.selection else {
            return;
        };
        let Some(kind) = self.pending_export else {
            return;
        };
        let cropped = crop_screenshot_regions(&shot, screen, sel, &self.region_ops);
        self.pending_export = None;
        self.export_started = None;
        self.shot_result = None;
        self.shot_requested = false;

        if kind == ExportKind::Ocr {
            self.frozen = false;
            self.ocr_busy = true;
            let dir = std::env::temp_dir();
            let path = dir.join(format!(
                "zephin-ocr-{}-{}.png",
                std::process::id(),
                chrono::Local::now().timestamp_millis()
            ));
            if let Err(err) = cropped.save_with_format(&path, image::ImageFormat::Png) {
                self.ocr_busy = false;
                self.show_toast(format!("保存识别图片失败：{err}"), true);
                ctx.request_repaint();
                return;
            }
            let (tx, rx) = mpsc::channel();
            let shared = self.cfg.shared_dir.clone();
            let data = self.cfg.data_dir.clone();
            let model = self.cfg.ocr_model.clone();
            std::thread::spawn(move || {
                let res = crate::ocr::recognize(&shared, &data, &model, &path);
                let _ = std::fs::remove_file(&path);
                let _ = tx.send(res);
            });
            self.ocr_rx = Some(rx);
            self.show_toast("正在识别文字…", false);
            ctx.request_repaint();
            return;
        }

        // 导出前立刻藏起全屏覆盖层，让桌面先恢复实时画面；
        // 剪贴板写入 / PNG 编码 / 保存都在窗口隐藏后进行，避免“截图后再卡一下”。
        self.hide_window_now();
        let error: Option<String> = match kind {
            ExportKind::Copy => match Self::copy_to_clipboard(&cropped) {
                Ok(()) => {
                    // 自动保存时历史指向保存目录中的文件；否则记录一份历史副本
                    let saved = if self.cfg.auto_save {
                        self.save_to_disk(&cropped).ok()
                    } else {
                        None
                    };
                    record_shot_history(&self.cfg, &cropped, saved.as_deref());
                    self.close_or_idle(&ctx);
                    return;
                }
                Err(err) => Some(format!("复制失败：{err}")),
            },
            ExportKind::Save => match self.save_to_disk(&cropped) {
                Ok(path) => {
                    record_shot_history(&self.cfg, &cropped, Some(&path));
                    self.close_or_idle(&ctx);
                    return;
                }
                Err(err) => Some(format!("保存失败：{err}")),
            },
            ExportKind::Pin => match self.spawn_pin(&cropped, sel) {
                Ok(()) => {
                    record_shot_history(&self.cfg, &cropped, None);
                    self.close_or_idle(&ctx);
                    return;
                }
                Err(err) => Some(format!("固定失败：{err}")),
            },
            ExportKind::Ocr => None,
        };
        if let Some(err) = error {
            self.frozen = false;
            self.show_window_again();
            self.show_toast(err, true);
            ctx.request_repaint();
        }
    }

    fn hide_window_now(&self) {
        if self.hwnd_cache != 0 {
            unsafe {
                let _ = ShowWindow(HWND(self.hwnd_cache as *mut core::ffi::c_void), SW_HIDE);
            }
        }
    }

    fn show_window_again(&self) {
        if self.hwnd_cache != 0 {
            unsafe {
                let hwnd = HWND(self.hwnd_cache as *mut core::ffi::c_void);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    fn hwnd_cache_or_frame(&self, frame: &eframe::Frame) -> isize {
        if self.hwnd_cache != 0 {
            return self.hwnd_cache;
        }
        match frame.window_handle().ok().map(|h| h.as_raw()) {
            Some(RawWindowHandle::Win32(h)) => h.hwnd.get() as isize,
            _ => 0,
        }
    }

    fn draw_text_editor(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.editing.take() else {
            return;
        };
        let mut commit = false;
        let mut cancel = false;
        let area = egui::Area::new(egui::Id::unique("zephin_shot_text_edit"))
            .order(egui::Order::Foreground)
            .fixed_pos(edit.pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_black_alpha(30))
                    .stroke(Stroke::new(1.0, edit.color))
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(4, 2))
                    .show(ui, |ui| {
                        let max_line = edit
                            .text
                            .lines()
                            .map(|l| l.chars().count())
                            .max()
                            .unwrap_or(1);
                        let desired = (edit.font_size * max_line as f32 + 32.0).clamp(90.0, 560.0);
                        let rows = edit.text.lines().count().max(1);
                        let resp = ui.add(
                            egui::TextEdit::multiline(&mut edit.text)
                                .frame(egui::Frame::NONE)
                                .desired_width(desired)
                                .desired_rows(rows)
                                .font(FontId::proportional(edit.font_size.max(10.0)))
                                .text_color(edit.color),
                        );
                        if edit.request_focus {
                            resp.request_focus();
                            edit.request_focus = false;
                        }
                        if resp.lost_focus() {
                            commit = true;
                        }
                    });
            });
        self.edit_rect = area.response.rect;
        let ctrl_enter = ctx.input(|i| {
            i.modifiers.ctrl && i.key_pressed(egui::Key::Enter)
        });
        if ctrl_enter {
            commit = true;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel {
            // 丢弃本次输入
        } else if commit {
            self.finish_text_edit(edit);
        } else {
            self.editing = Some(edit);
        }
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, screen: Rect, sel: Rect) {
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let x = (sel.center().x - TOOLBAR_W * 0.5).clamp(
            screen.left() + 8.0,
            (screen.right() - TOOLBAR_W - 8.0).max(screen.left() + 8.0),
        );
        let below = sel.bottom() + 12.0;
        let bar_h = self.toolbar_height.max(40.0);
        let y = if below + bar_h <= screen.bottom() - 8.0 {
            below
        } else {
            (sel.top() - 12.0 - bar_h).max(screen.top() + 8.0)
        };
        let mut clicked_tool: Option<Tool> = None;
        let mut clicked_color: Option<Color32> = None;
        let mut do_undo = false;
        let mut do_redo = false;
        let mut do_cancel = false;
        let mut do_pin = false;
        let mut do_save = false;
        let mut do_copy = false;
        let mut do_scroll = false;
        let mut do_record = false;
        let mut do_ocr = false;
        let colors = swatches();
        let selected_ann = self.selected_ann.and_then(|i| self.annotations.get(i));
        let mut width = selected_ann.map(|a| a.width).unwrap_or(self.width);
        let orig_width = width;
        let mut font_size = selected_ann.map(|a| a.font_size).unwrap_or(self.font_size);
        let orig_font_size = font_size;
        let active_tool = self.tool;
        let sel_is_text = matches!(
            selected_ann.map(|a| &a.shape),
            Some(Shape::Text { .. } | Shape::Number { .. } | Shape::Bubble { .. } | Shape::Watermark { .. } | Shape::Symbol { .. })
        );
        let active_is_text = matches!(
            active_tool,
            Tool::Text | Tool::Number | Tool::Bubble | Tool::Watermark | Tool::Symbol
        );
        let show_text_row = sel_is_text || active_is_text;
        let show_font_slider = matches!(active_tool, Tool::Text | Tool::Number | Tool::Bubble | Tool::Symbol | Tool::Watermark)
            || sel_is_text;
        let sel_shape_is_stroke = matches!(
            selected_ann.map(|a| &a.shape),
            Some(Shape::Rect { .. } | Shape::Ellipse { .. } | Shape::Arrow { .. } | Shape::Line { .. } | Shape::Pen { .. })
        );
        let active_is_stroke = matches!(
            active_tool,
            Tool::Rect | Tool::Ellipse | Tool::Arrow | Tool::Line | Tool::Pen
        );
        let show_style_row = if let Some(a) = selected_ann {
            matches!(
                &a.shape,
                Shape::Rect { .. }
                    | Shape::Ellipse { .. }
                    | Shape::Arrow { .. }
                    | Shape::Line { .. }
                    | Shape::Pen { .. }
                    | Shape::Mosaic { .. }
                    | Shape::MosaicPen { .. }
                    | Shape::Spotlight { .. }
            )
        } else {
            active_is_stroke
                || matches!(active_tool, Tool::Mosaic | Tool::MosaicPen | Tool::Spotlight)
        };
        let show_dash = if let Some(a) = selected_ann {
            matches!(
                &a.shape,
                Shape::Rect { .. }
                    | Shape::Ellipse { .. }
                    | Shape::Arrow { .. }
                    | Shape::Line { .. }
                    | Shape::Pen { .. }
            )
        } else {
            active_is_stroke
        };
        let show_fill = match selected_ann.map(|a| &a.shape) {
            Some(Shape::Rect { .. } | Shape::Ellipse { .. }) => true,
            Some(_) => false,
            None => matches!(active_tool, Tool::Rect | Tool::Ellipse),
        };
        let show_arrow = match selected_ann.map(|a| &a.shape) {
            Some(Shape::Arrow { .. }) => true,
            Some(_) => false,
            None => active_tool == Tool::Arrow,
        };
        let _ = sel_shape_is_stroke;
        let mut dash_val = selected_ann.map(|a| a.dash).unwrap_or(self.dash_style);
        let mut filled_val = selected_ann.map(|a| a.filled).unwrap_or(self.filled);
        let mut arrow_val = selected_ann.map(|a| a.arrow_kind).unwrap_or(self.arrow_kind);
        let orig_dash = dash_val;
        let orig_filled = filled_val;
        let orig_arrow = arrow_val;
        let active_color = selected_ann.map(|a| a.color).unwrap_or(self.color);
        let mut custom_color = active_color;
        let quick_target: Option<(usize, String)> = self.selected_ann.and_then(|idx| {
            let ann = self.annotations.get(idx)?;
            match &ann.shape {
                Shape::Text { text, .. } | Shape::Bubble { text, .. } | Shape::Watermark { text, .. } => {
                    // 单行快捷输入框里把换行显示为字面量 \n，避免 egui 单行编辑框把换行画成特殊字符
                    Some((idx, text.replace('\r', "").replace('\n', "\\n")))
                }
                _ => None,
            }
        });
        let quick_idx = quick_target.as_ref().map(|(i, _)| *i);
        let mut quick_text = quick_target.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
        let orig_quick = quick_text.clone();
        let mut quick_focus_req = self.quick_focus;
        let sel_ids = self.selected_indices();
        let has_sel = !sel_ids.is_empty();
        let sel_count = sel_ids.len();
        let mut opacity_val = self
            .selected_ann
            .and_then(|i| self.annotations.get(i))
            .map(|a| a.opacity * 100.0)
            .unwrap_or(self.opacity * 100.0);
        let orig_opacity = opacity_val;
        let mut do_layer: Option<u8> = None;
        let mut do_align: Option<u8> = None;
        let mut do_copy_sel = false;
        let mut do_paste_sel = false;
        let mut do_dup_sel = false;
        let mut do_del_sel = false;
        let show_mosaic = match selected_ann.map(|a| &a.shape) {
            Some(Shape::Mosaic { .. } | Shape::MosaicPen { .. }) => true,
            Some(_) => false,
            None => matches!(active_tool, Tool::Mosaic | Tool::MosaicPen),
        };
        let show_radius = match selected_ann.map(|a| &a.shape) {
            Some(Shape::Rect { .. }) => true,
            Some(_) => false,
            None => active_tool == Tool::Rect,
        };
        let mut radius_val = selected_ann
            .filter(|a| matches!(a.shape, Shape::Rect { .. }))
            .map(|a| a.radius)
            .unwrap_or(self.radius);
        let orig_radius = radius_val;
        let mut mosaic_val = selected_ann
            .filter(|a| matches!(a.shape, Shape::Mosaic { .. } | Shape::MosaicPen { .. }))
            .map(|a| a.mosaic_block)
            .unwrap_or(self.mosaic_block);
        let orig_mosaic = mosaic_val;
        let show_spot = match selected_ann.map(|a| &a.shape) {
            Some(Shape::Spotlight { .. }) => true,
            Some(_) => false,
            None => active_tool == Tool::Spotlight,
        };
        let mut spot_val = selected_ann
            .filter(|a| matches!(a.shape, Shape::Spotlight { .. }))
            .map(|a| a.spot_shape)
            .unwrap_or(self.spotlight_kind);
        let orig_spot = spot_val;
        let mut symbol_val = self.symbol_kind;
        if let Some(Shape::Symbol { kind, .. }) = selected_ann.map(|a| &a.shape) {
            symbol_val = *kind;
        }
        let mut bold_val = selected_ann.map(|a| a.bold).unwrap_or(self.font_bold);
        let mut italic_val = selected_ann.map(|a| a.italic).unwrap_or(self.font_italic);
        let mut underline_val = selected_ann.map(|a| a.underline).unwrap_or(self.font_underline);
        let mut strike_val = selected_ann.map(|a| a.strike).unwrap_or(self.font_strike);
        let mut align_val = selected_ann.map(|a| a.align).unwrap_or(self.font_align);
        let mut bg_val = selected_ann.map(|a| a.text_bg).unwrap_or(self.text_bg);
        let mut stroke_val = selected_ann.map(|a| a.text_stroke).unwrap_or(self.text_stroke);
        let (orig_bold, orig_italic, orig_underline, orig_strike, orig_align, orig_bg, orig_stroke) =
            (bold_val, italic_val, underline_val, strike_val, align_val, bg_val, stroke_val);
        let mut mono_val = selected_ann.map(|a| a.font_mono).unwrap_or(self.font_mono);
        let orig_mono = mono_val;
        let mut menu_open = self.tool_menu_open;
        let mut tool_menu_btns: Vec<(usize, Rect)> = Vec::new();

        let area = egui::Area::new(egui::Id::unique("zephin_shot_toolbar"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(x, y))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .corner_radius(12)
                    .inner_margin(egui::Margin::same(10))
                    .shadow(shadow_card(dark))
                    .show(ui, |ui| {
                        ui.set_width(TOOLBAR_W - 20.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for (gi, group) in TOOL_GROUPS.iter().enumerate() {
                                let is_multi = group.tools.len() > 1;
                                let in_group = group.tools.contains(&active_tool);
                                let shown = if in_group { active_tool } else { group.default };
                                let label = if is_multi {
                                    format!("{} ▾", shown.label())
                                } else {
                                    shown.label().to_string()
                                };
                                let active_btn = if is_multi {
                                    in_group || menu_open == Some(gi)
                                } else {
                                    active_tool == group.default
                                };
                                let btn = if active_btn {
                                    SoftButton::primary(label)
                                } else {
                                    SoftButton::new(label)
                                };
                                let resp = ui.add(
                                    btn.small().min_size(egui::vec2(46.0, 26.0)),
                                );
                                let hover_text = if is_multi {
                                    let items: Vec<String> = group
                                        .tools
                                        .iter()
                                        .map(|t| format!("{}（{}）", t.label(), t.hint()))
                                        .collect();
                                    format!("{}：{}\n点击展开选择", group.default.label(), items.join(" / "))
                                } else {
                                    format!("{}（{}）", group.default.label(), group.default.hint())
                                };
                                let resp = resp.on_hover_text(hover_text);
                                if is_multi {
                                    tool_menu_btns.push((gi, resp.rect));
                                    if resp.clicked() {
                                        menu_open = if menu_open == Some(gi) { None } else { Some(gi) };
                                    }
                                } else if resp.clicked() {
                                    clicked_tool = Some(group.default);
                                    menu_open = None;
                                }
                            }
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            for c in colors {
                                if color_swatch(ui, c, active_color == c).clicked() {
                                    clicked_color = Some(c);
                                }
                            }
                            // 自定义取色器（支持任意颜色）
                            if ui.color_edit_button_srgba(&mut custom_color).changed() {
                                clicked_color = Some(custom_color);
                            }
                            // 最近使用的颜色
                            let recent = self.recent_colors.clone();
                            for c in recent.into_iter().take(5) {
                                if color_swatch(ui, c, active_color == c).clicked() {
                                    clicked_color = Some(c);
                                }
                            }
                            ui.add_space(2.0);
                            if show_font_slider {
                                tilt_slider(
                                    ui,
                                    "zephin_shot_font_size",
                                    &mut font_size,
                                    12.0..=72.0,
                                    2.0,
                                    108.0,
                                    "px",
                                );
                            } else {
                                tilt_slider(
                                    ui,
                                    "zephin_shot_width",
                                    &mut width,
                                    1.0..=20.0,
                                    1.0,
                                    108.0,
                                    "px",
                                );
                            }
                            ui.add_space(2.0);
                            if ui
                                .add(SoftButton::new("撤销").small().min_size(egui::vec2(46.0, 28.0)))
                                .clicked()
                            {
                                do_undo = true;
                            }
                            if ui
                                .add(SoftButton::new("重做").small().min_size(egui::vec2(46.0, 28.0)))
                                .clicked()
                            {
                                do_redo = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if ui
                                    .add(
                                        SoftButton::primary("复制完成")
                                            .small()
                                            .min_size(egui::vec2(70.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_copy = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("保存")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_save = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("固定")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_pin = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("录屏")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_record = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("长截")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_scroll = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new(if self.ocr_busy { "识别中…" } else { "识别文字" })
                                            .small()
                                            .min_size(egui::vec2(70.0, 28.0)),
                                    )
                                    .on_hover_text("对当前选区做 OCR 文字识别（使用共享 OCR 模型）")
                                    .clicked()
                                {
                                    do_ocr = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("取消")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_cancel = true;
                                }
                            });
                        });
                        if show_style_row {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                if show_dash {
                                    ui.label(egui::RichText::new("线型").small().color(pal.muted));
                                    for (label, val) in [("实线", 0u8), ("虚线", 1), ("点线", 2)] {
                                        let btn = if dash_val == val {
                                            SoftButton::primary(label)
                                        } else {
                                            SoftButton::new(label)
                                        };
                                        if ui.add(btn.small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                            dash_val = val;
                                        }
                                    }
                                }
                                if show_fill {
                                    let btn = if filled_val {
                                        SoftButton::primary("填充")
                                    } else {
                                        SoftButton::new("填充")
                                    };
                                    if ui.add(btn.small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                        filled_val = !filled_val;
                                    }
                                }
                                if show_radius {
                                    for (label, val) in [("直角", 0.0_f32), ("小圆角", 8.0), ("大圆角", 18.0)] {
                                        let active = if val == 0.0 { radius_val < 0.5 } else { (radius_val - val).abs() < 0.5 };
                                        let btn = if active { SoftButton::primary(label) } else { SoftButton::new(label) };
                                        if ui.add(btn.small().min_size(egui::vec2(46.0, 24.0))).clicked() {
                                            radius_val = val;
                                        }
                                    }
                                }
                                if show_spot {
                                    ui.label(egui::RichText::new("聚光").small().color(pal.muted));
                                    for (label, val) in [("椭圆", 0u8), ("矩形", 1), ("圆角", 2), ("手绘", 3)] {
                                        let btn = if spot_val == val { SoftButton::primary(label) } else { SoftButton::new(label) };
                                        if ui.add(btn.small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                            spot_val = val;
                                        }
                                    }
                                }
                                if show_mosaic {
                                    ui.label(egui::RichText::new("块大小").small().color(pal.muted));
                                    for (label, val) in [("小", 8.0_f32), ("中", 14.0), ("大", 24.0)] {
                                        let active = if val == 14.0 {
                                            mosaic_val < 0.5 || (mosaic_val - 14.0).abs() < 0.5
                                        } else {
                                            (mosaic_val - val).abs() < 0.5
                                        };
                                        let btn = if active { SoftButton::primary(label) } else { SoftButton::new(label) };
                                        if ui.add(btn.small().min_size(egui::vec2(34.0, 24.0))).clicked() {
                                            mosaic_val = val;
                                        }
                                    }
                                }
                                if show_arrow {
                                    ui.add_space(4.0);
                                    let (ap, ah, ad) = (
                                        arrow_val % 3,
                                        (arrow_val / 3) % 5,
                                        arrow_val >= 15,
                                    );
                                    ui.label(egui::RichText::new("路径").small().color(pal.muted));
                                    for (label, val) in [("直线", 0u8), ("曲线", 1), ("折线", 2)] {
                                        let btn = if ap == val {
                                            SoftButton::primary(label)
                                        } else {
                                            SoftButton::new(label)
                                        };
                                        if ui.add(btn.small().min_size(egui::vec2(40.0, 24.0))).clicked() {
                                            arrow_val = val + 3 * ah + if ad { 15 } else { 0 };
                                        }
                                    }
                                    ui.label(egui::RichText::new("箭头头").small().color(pal.muted));
                                    for (label, val) in [("实心", 0u8), ("开放", 1), ("空心", 2), ("圆点", 3), ("锥形", 4)] {
                                        let btn = if ah == val {
                                            SoftButton::primary(label)
                                        } else {
                                            SoftButton::new(label)
                                        };
                                        if ui.add(btn.small().min_size(egui::vec2(40.0, 24.0))).clicked() {
                                            arrow_val = ap + 3 * val + if ad { 15 } else { 0 };
                                        }
                                    }
                                    let btn = if ad { SoftButton::primary("双向") } else { SoftButton::new("双向") };
                                    if ui.add(btn.small().min_size(egui::vec2(40.0, 24.0))).clicked() {
                                        arrow_val = ap + 3 * ah + if ad { 0 } else { 15 };
                                    }
                                }
                            });
                        }
                        if show_text_row {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                ui.spacing_mut().item_spacing.y = 4.0;
                                if active_tool == Tool::Symbol || matches!(selected_ann.map(|a| &a.shape), Some(Shape::Symbol { .. })) {
                                    ui.label(egui::RichText::new("符号").small().color(pal.muted));
                                    for (label, val) in [("✓", 0u8), ("✗", 1), ("?", 2), ("!", 3), ("★", 4), ("→", 5)] {
                                        let btn = if symbol_val == val { SoftButton::primary(label) } else { SoftButton::new(label) };
                                        if ui.add(btn.small().min_size(egui::vec2(30.0, 24.0))).clicked() {
                                            symbol_val = val;
                                        }
                                    }
                                    ui.add_space(4.0);
                                }
                                ui.label(egui::RichText::new("字体").small().color(pal.muted));
                                let b = if !mono_val { SoftButton::primary("默认") } else { SoftButton::new("默认") };
                                if ui.add(b.small().min_size(egui::vec2(42.0, 24.0))).clicked() { mono_val = false; }
                                let b = if mono_val { SoftButton::primary("等宽") } else { SoftButton::new("等宽") };
                                if ui.add(b.small().min_size(egui::vec2(42.0, 24.0))).clicked() { mono_val = true; }
                                ui.add_space(4.0);
                                let b = if bold_val { SoftButton::primary("B") } else { SoftButton::new("B") };
                                if ui.add(b.small().min_size(egui::vec2(30.0, 24.0))).clicked() { bold_val = !bold_val; }
                                let b = if italic_val { SoftButton::primary("I") } else { SoftButton::new("I") };
                                if ui.add(b.small().min_size(egui::vec2(30.0, 24.0))).clicked() { italic_val = !italic_val; }
                                let b = if underline_val { SoftButton::primary("U") } else { SoftButton::new("U") };
                                if ui.add(b.small().min_size(egui::vec2(30.0, 24.0))).clicked() { underline_val = !underline_val; }
                                let b = if strike_val { SoftButton::primary("S") } else { SoftButton::new("S") };
                                if ui.add(b.small().min_size(egui::vec2(30.0, 24.0))).clicked() { strike_val = !strike_val; }
                                ui.add_space(4.0);
                                ui.label(egui::RichText::new("对齐").small().color(pal.muted));
                                for (label, val) in [("左", 0u8), ("中", 1), ("右", 2)] {
                                    let b = if align_val == val { SoftButton::primary(label) } else { SoftButton::new(label) };
                                    if ui.add(b.small().min_size(egui::vec2(30.0, 24.0))).clicked() { align_val = val; }
                                }
                                let b = if bg_val { SoftButton::primary("底色") } else { SoftButton::new("底色") };
                                if ui.add(b.small().min_size(egui::vec2(42.0, 24.0))).clicked() { bg_val = !bg_val; }
                                let b = if stroke_val { SoftButton::primary("描边") } else { SoftButton::new("描边") };
                                if ui.add(b.small().min_size(egui::vec2(42.0, 24.0))).clicked() { stroke_val = !stroke_val; }
                            });
                        }
                        if quick_idx.is_some() {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(egui::RichText::new("文字").small().color(pal.muted));
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut quick_text)
                                        .desired_width((TOOLBAR_W - 130.0).max(200.0))
                                        .hint_text("在此直接修改文字，实时生效；双击元素可多行编辑"),
                                );
                                if quick_focus_req {
                                    resp.request_focus();
                                    quick_focus_req = false;
                                }
                            });
                        }
                        if has_sel {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                ui.spacing_mut().item_spacing.y = 4.0;
                                let has_fadeable = sel_ids.iter().any(|i| {
                                    self.annotations
                                        .get(*i)
                                        .is_some_and(|a| !matches!(a.shape, Shape::Mosaic { .. }))
                                });
                                if has_fadeable {
                                    ui.label(egui::RichText::new("透明度").small().color(pal.muted));
                                    tilt_slider(
                                        ui,
                                        "zephin_ann_opacity",
                                        &mut opacity_val,
                                        10.0..=100.0,
                                        5.0,
                                        110.0,
                                        "%",
                                    );
                                    ui.add_space(4.0);
                                }
                                ui.label(egui::RichText::new("层级").small().color(pal.muted));
                                for (label, val) in [("上移", 0u8), ("下移", 1), ("置顶", 2), ("置底", 3)] {
                                    if ui.add(SoftButton::new(label).small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                        do_layer = Some(val);
                                    }
                                }
                                ui.add_space(4.0);
                                if ui.add(SoftButton::new("复制").small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                    do_copy_sel = true;
                                }
                                if ui.add(SoftButton::new("粘贴").small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                    do_paste_sel = true;
                                }
                                if ui.add(SoftButton::new("副本").small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                    do_dup_sel = true;
                                }
                                if ui.add(SoftButton::new("删除").small().min_size(egui::vec2(42.0, 24.0))).clicked() {
                                    do_del_sel = true;
                                }
                                if sel_count >= 2 {
                                    ui.add_space(4.0);
                                    ui.label(egui::RichText::new("对齐").small().color(pal.muted));
                                    for (label, val) in [
                                        ("左", 0u8),
                                        ("水平中", 1),
                                        ("右", 2),
                                        ("上", 3),
                                        ("垂直中", 4),
                                        ("下", 5),
                                        ("横等距", 6),
                                        ("纵等距", 7),
                                    ] {
                                        if ui.add(SoftButton::new(label).small().min_size(egui::vec2(46.0, 24.0))).clicked() {
                                            do_align = Some(val);
                                        }
                                    }
                                }
                            });
                        }
                    });
            });
        self.toolbar_rect = area.response.rect;
        self.toolbar_height = area.response.rect.height();
        // 工具组下拉菜单：在工具栏按钮下方展开
        if let Some(gi) = menu_open {
            if let Some(&(_, btn_rect)) = tool_menu_btns.iter().find(|(g, _)| *g == gi) {
                let group = &TOOL_GROUPS[gi];
                let menu_area = egui::Area::new(egui::Id::unique("zephin_shot_tool_menu"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(Pos2::new(btn_rect.left(), btn_rect.bottom() + 4.0))
                    .show(ctx, |ui| {
                        egui::Frame::NONE
                            .fill(pal.card)
                            .corner_radius(10)
                            .inner_margin(egui::Margin::same(6))
                            .shadow(shadow_card(dark))
                            .show(ui, |ui| {
                                ui.set_min_width(128.0);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    for &t in group.tools {
                                        let label = format!("{}  {}", t.label(), t.hint());
                                        let b = if active_tool == t {
                                            SoftButton::primary(label)
                                        } else {
                                            SoftButton::new(label)
                                        };
                                        let r = ui.add(b.small().min_size(egui::vec2(128.0, 28.0)));
                                        if r.on_hover_text(format!("{}（{}）", t.label(), t.hint())).clicked() {
                                            if active_tool != t {
                                                clicked_tool = Some(t);
                                            }
                                            menu_open = None;
                                        }
                                    }
                                });
                            });
                    });
                let menu_rect = menu_area.response.rect;
                self.tool_menu_rect = menu_rect;
                let pointer_clicked = ctx.input(|i| i.pointer.any_click());
                let pointer_pos = ctx.input(|i| i.pointer.interact_pos());
                let inside_menu = pointer_pos
                    .map(|p| menu_rect.contains(p) || btn_rect.contains(p))
                    .unwrap_or(false);
                if pointer_clicked && !inside_menu {
                    menu_open = None;
                }
            } else {
                menu_open = None;
            }
        } else {
            self.tool_menu_rect = Rect::NOTHING;
        }
        self.tool_menu_open = menu_open;
        if has_sel && (opacity_val - orig_opacity).abs() > 0.01 {
            let op = (opacity_val / 100.0).clamp(0.05, 1.0);
            if !self.opacity_edit_active {
                self.push_undo();
                self.opacity_edit_active = true;
            }
            for idx in &sel_ids {
                if *idx < self.annotations.len()
                    && !matches!(self.annotations[*idx].shape, Shape::Mosaic { .. })
                {
                    self.annotations[*idx].opacity = op;
                }
            }
            self.opacity = op;
        }
        if !ctx.input(|i| i.pointer.primary_down()) {
            self.opacity_edit_active = false;
        }
        if let Some(action) = do_layer {
            self.layer_selected(action);
        }
        if let Some(mode) = do_align {
            self.align_selected(mode);
        }
        if do_copy_sel {
            self.copy_selected();
        }
        if do_paste_sel {
            self.paste_clipboard(14.0);
        }
        if do_dup_sel && !self.selected_indices().is_empty() {
            self.copy_selected();
            self.paste_clipboard(14.0);
        }
        if do_del_sel {
            self.delete_selected();
        }
        if self.selected_ann.is_some() && self.quick_edit_active != quick_idx {
            self.quick_edit_active = None;
        }
        if self.quick_focus && quick_idx.is_some() {
            self.quick_focus = false;
        }
        if let Some(idx) = quick_idx {
            if quick_text != orig_quick && idx < self.annotations.len() {
                if self.quick_edit_active != Some(idx) {
                    self.push_undo();
                    self.quick_edit_active = Some(idx);
                }
                let new_text = quick_text.replace("\\n", "\n");
                match &mut self.annotations[idx].shape {
                    Shape::Text { text, .. }
                    | Shape::Bubble { text, .. }
                    | Shape::Watermark { text, .. } => {
                        *text = new_text;
                    }
                    _ => {}
                }
            }
        }
        let style_changed = dash_val != orig_dash || filled_val != orig_filled || arrow_val != orig_arrow;
        if style_changed {
            if let Some(idx) = self.selected_ann {
                if self.annotations.get(idx).is_some() {
                    self.push_undo();
                    if let Some(ann) = self.annotations.get_mut(idx) {
                        if show_style_row {
                            if sel_shape_is_stroke {
                                ann.dash = dash_val;
                            }
                            if show_fill {
                                ann.filled = filled_val;
                            }
                            if show_arrow {
                                ann.arrow_kind = arrow_val;
                            }
                        }
                    }
                }
            } else {
                self.dash_style = dash_val;
                self.filled = filled_val;
                self.arrow_kind = arrow_val;
            }
        }
        if show_font_slider && (font_size - orig_font_size).abs() > 0.01 {
            font_size = font_size.clamp(12.0, 72.0);
            let ids = self.selected_indices();
            if !ids.is_empty() {
                self.push_undo();
                for idx in ids {
                    if idx < self.annotations.len() {
                        self.annotations[idx].font_size = font_size;
                    }
                }
            } else {
                self.font_size = font_size;
            }
        }
        let width = width.clamp(1.0, 20.0);
        if !show_font_slider && (width - orig_width).abs() > 0.01 {
            let ids = self.selected_indices();
            if !ids.is_empty() {
                self.push_undo();
                for idx in ids {
                    if let Some(ann) = self.annotations.get_mut(idx) {
                        ann.width = width;
                    }
                }
            } else {
                self.width = width;
            }
        }
        if (radius_val - orig_radius).abs() > 0.01 {
            if let Some(idx) = self.selected_ann {
                if self.annotations.get(idx).is_some() {
                    self.push_undo();
                    self.annotations[idx].radius = radius_val;
                }
            } else {
                self.radius = radius_val;
            }
        }
        if (mosaic_val - orig_mosaic).abs() > 0.01 {
            if let Some(idx) = self.selected_ann {
                if self.annotations.get(idx).is_some() {
                    self.push_undo();
                    self.annotations[idx].mosaic_block = mosaic_val;
                }
            } else {
                self.mosaic_block = mosaic_val;
            }
        }
        if spot_val != orig_spot {
            if let Some(idx) = self.selected_ann {
                if self.annotations.get(idx).is_some() {
                    self.push_undo();
                    self.annotations[idx].spot_shape = spot_val;
                }
            }
            self.spotlight_kind = spot_val;
        }
        if symbol_val != self.symbol_kind {
            if let Some(idx) = self.selected_ann {
                let is_symbol = matches!(
                    self.annotations.get(idx).map(|a| &a.shape),
                    Some(Shape::Symbol { .. })
                );
                if is_symbol {
                    self.push_undo();
                    if let Some(Shape::Symbol { kind, .. }) = self
                        .annotations
                        .get_mut(idx)
                        .map(|a| &mut a.shape)
                    {
                        *kind = symbol_val;
                    }
                }
            }
            self.symbol_kind = symbol_val;
        }
        let text_changed = bold_val != orig_bold
            || italic_val != orig_italic
            || underline_val != orig_underline
            || strike_val != orig_strike
            || align_val != orig_align
            || bg_val != orig_bg
            || stroke_val != orig_stroke;
        if text_changed {
            if let Some(idx) = self.selected_ann {
                if self.annotations.get(idx).is_some() {
                    self.push_undo();
                    if let Some(ann) = self.annotations.get_mut(idx) {
                        ann.bold = bold_val;
                        ann.italic = italic_val;
                        ann.underline = underline_val;
                        ann.strike = strike_val;
                        ann.align = align_val;
                        ann.text_bg = bg_val;
                        ann.text_stroke = stroke_val;
                    }
                }
            }
            self.font_bold = bold_val;
            self.font_italic = italic_val;
            self.font_underline = underline_val;
            self.font_strike = strike_val;
            self.font_align = align_val;
            self.text_bg = bg_val;
            self.text_stroke = stroke_val;
        }
        if mono_val != orig_mono {
            let ids = self.selected_indices();
            if !ids.is_empty() {
                self.push_undo();
                for idx in ids {
                    if idx < self.annotations.len() {
                        self.annotations[idx].font_mono = mono_val;
                    }
                }
            }
            self.font_mono = mono_val;
        }
        if let Some(tool) = clicked_tool {
            self.set_tool(tool);
        }
        if let Some(color) = clicked_color {
            let ids = self.selected_indices();
            if !ids.is_empty() {
                self.push_undo();
                for idx in ids {
                    if idx < self.annotations.len() {
                        self.annotations[idx].color = color;
                    }
                }
            } else {
                self.color = color;
            }
            self.recent_colors.retain(|c| *c != color);
            self.recent_colors.insert(0, color);
            self.recent_colors.truncate(8);
        }
        if do_undo {
            self.undo();
        }
        if do_redo {
            self.redo();
        }
        if do_copy {
            self.begin_export(ExportKind::Copy, ctx);
        }
        if do_save {
            self.begin_export(ExportKind::Save, ctx);
        }
        if do_pin {
            self.begin_export(ExportKind::Pin, ctx);
        }
        if do_scroll {
            match self.spawn_scroll_proc(ctx, screen) {
                Ok(()) => self.close_or_idle(&ctx),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_record {
            match self.spawn_record(screen) {
                Ok(()) => self.close_or_idle(&ctx),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_cancel {
            self.close_or_idle(&ctx);
        }
        if do_ocr && !self.ocr_busy {
            self.start_ocr(ctx, screen);
        }
    }

    fn draw_record_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, screen: Rect, sel: Rect) {
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let bar_w = 560.0_f32;
        let bar_h = 58.0_f32;
        let x = (sel.center().x - bar_w * 0.5).clamp(
            screen.left() + 8.0,
            (screen.right() - bar_w - 8.0).max(screen.left() + 8.0),
        );
        let below = sel.bottom() + 12.0;
        let y = if below + bar_h <= screen.bottom() - 8.0 {
            below
        } else {
            (sel.top() - 12.0 - bar_h).max(screen.top() + 8.0)
        };
        let mut do_record = false;
        let mut do_full = false;
        let mut do_cancel = false;
        let dims = self.physical_size(sel, screen);
        let fmt = if self.cfg.record_format == "gif" {
            "GIF"
        } else {
            "MP4"
        };
        let target = match &self.record_window {
            Some((_, title)) if !title.trim().is_empty() => {
                format!("窗口：{}", title.trim().chars().take(16).collect::<String>())
            }
            Some(_) => "窗口".to_string(),
            None => format!("区域 {}×{}", dims.0, dims.1),
        };
        let info = format!("录制{target} · {fmt} · {} fps", self.cfg.record_fps);
        let area = egui::Area::new(egui::Id::unique("zephin_shot_record_bar"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(x, y))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .corner_radius(12)
                    .inner_margin(egui::Margin::same(10))
                    .shadow(shadow_card(dark))
                    .show(ui, |ui| {
                        ui.set_width(bar_w - 20.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(egui::RichText::new(info).small().color(pal.muted));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add(
                                        SoftButton::primary("开始录制")
                                            .small()
                                            .min_size(egui::vec2(74.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_record = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("整屏")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_full = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("取消")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_cancel = true;
                                }
                            });
                        });
                    });
            });
        self.toolbar_rect = area.response.rect;
        if do_full {
            match self.spawn_record_fullscreen(screen) {
                Ok(()) => self.close_or_idle(&ctx),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_record {
            match self.spawn_record(screen) {
                Ok(()) => self.close_or_idle(&ctx),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_cancel {
            self.close_or_idle(&ctx);
        }
    }

    fn draw_scroll_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, screen: Rect, sel: Rect) {
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let bar_w = 540.0_f32;
        let bar_h = 58.0_f32;
        let x = (sel.center().x - bar_w * 0.5).clamp(
            screen.left() + 8.0,
            (screen.right() - bar_w - 8.0).max(screen.left() + 8.0),
        );
        let below = sel.bottom() + 12.0;
        let y = if below + bar_h <= screen.bottom() - 8.0 {
            below
        } else {
            (sel.top() - 12.0 - bar_h).max(screen.top() + 8.0)
        };
        let mut do_start = false;
        let mut do_cancel = false;
        let mut set_axis: Option<ScrollAxis> = None;
        let dims = self.physical_size(sel, screen);
        let info = format!(
            "{} × {}  ·  间隔 {} ms",
            dims.0, dims.1, self.cfg.scroll_interval_ms
        );
        let axis = self.scroll_axis;
        let area = egui::Area::new(egui::Id::unique("zephin_shot_scroll_bar"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(x, y))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .corner_radius(12)
                    .inner_margin(egui::Margin::same(10))
                    .shadow(shadow_card(dark))
                    .show(ui, |ui| {
                        ui.set_width(bar_w - 20.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(egui::RichText::new(info).small().color(pal.muted));
                            if ui
                                .add(
                                    if axis == ScrollAxis::Vertical {
                                        SoftButton::primary("纵向")
                                    } else {
                                        SoftButton::new("纵向")
                                    }
                                    .small()
                                    .min_size(egui::vec2(46.0, 28.0)),
                                )
                                .clicked()
                            {
                                set_axis = Some(ScrollAxis::Vertical);
                            }
                            if ui
                                .add(
                                    if axis == ScrollAxis::Horizontal {
                                        SoftButton::primary("横向")
                                    } else {
                                        SoftButton::new("横向")
                                    }
                                    .small()
                                    .min_size(egui::vec2(46.0, 28.0)),
                                )
                                .clicked()
                            {
                                set_axis = Some(ScrollAxis::Horizontal);
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add(
                                        SoftButton::primary("开始滚动")
                                            .small()
                                            .min_size(egui::vec2(74.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_start = true;
                                }
                                if ui
                                    .add(
                                        SoftButton::new("取消")
                                            .small()
                                            .min_size(egui::vec2(46.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    do_cancel = true;
                                }
                            });
                        });
                    });
            });
        self.toolbar_rect = area.response.rect;
        if let Some(a) = set_axis {
            self.scroll_axis = a;
        }
        if do_start {
            match self.spawn_scroll_proc(ctx, screen) {
                Ok(()) => self.close_or_idle(&ctx),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_cancel {
            self.close_or_idle(&ctx);
        }
    }

    fn draw_toast(&mut self, ctx: &egui::Context, screen: Rect) {
        let Some(toast) = &self.toast else {
            return;
        };
        let age = toast.born.elapsed();
        if age > Duration::from_secs(2) {
            self.toast = None;
            return;
        }
        let dark = ctx.global_style().visuals.dark_mode;
        let pal = palette(dark);
        let color = if toast.error { pal.danger } else { pal.success };
        let text = toast.text.clone();
        let error = toast.error;
        let pos = Pos2::new(screen.center().x, screen.bottom() - 56.0);
        egui::Area::new(egui::Id::unique("zephin_shot_toast"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pos)
            .pivot(egui::Align2::CENTER_CENTER)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(20, 20, 24, 236))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .stroke(Stroke::new(1.0, color))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} {text}",
                                if error { "⚠" } else { "✓" }
                            ))
                            .color(color)
                            .size(14.0),
                        );
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(80));
    }
}

impl eframe::App for ShotApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.measure_ctx.is_none() {
            self.measure_ctx = Some(ctx.clone());
        }
        let hwnd = self.hwnd_cache_or_frame(frame);
        self.hwnd_cache = hwnd;
        // ── 预热状态机（窗口停靠屏幕外且保持 winit 可见）──
        if self.warm {
            if self.reveal_pending {
                // 上一帧已在屏幕外渲染好完整画面并完成 swap；现在搬回屏幕显示。
                self.reveal_pending = false;
                if hwnd != 0 {
                    if self.phys_win.map(|p| p.0) == Some(OFFSCREEN_X) {
                        unsafe {
                            let _ = SetWindowPos(
                                HWND(hwnd as *mut core::ffi::c_void),
                                None,
                                self.onscreen_geom.0,
                                self.onscreen_geom.1,
                                self.onscreen_geom.2,
                                self.onscreen_geom.3,
                                SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                        self.phys_win = Some(self.onscreen_geom);
                    }
                    force_foreground(hwnd);
                }
                warm_log(&self.cfg, "reveal onscreen");
                self.focus_until = Some(Instant::now() + Duration::from_millis(900));
            } else if self.idle {
                let pending = self.warm_slot.lock().ok().and_then(|mut g| g.take());
                match pending {
                    Some(shot) => {
                        self.idle = false;
                        self.pending_shot = Some(shot);
                    }
                    None => {
                        // 待命：不渲染、不请求重绘（窗口在屏幕外，用户不可见）
                        return;
                    }
                }
            }
        }
        let screen = ui.max_rect().intersect(Rect::from_min_size(Pos2::ZERO, ui.max_rect().size()));
        // ── 预热任务：先在屏幕外按目标尺寸调整窗口，等 eframe 应用新布局后渲染/搬回 ──
        if self.warm && self.pending_shot.is_some() {
            let shot = self.pending_shot.as_ref().unwrap();
            let scale = shot.scale.max(0.25);
            let want = egui::vec2(
                shot.image.width() as f32 / scale,
                shot.image.height() as f32 / scale,
            );
            let have = ui.max_rect().size();
            if (have.x - want.x).abs() > 1.5 || (have.y - want.y).abs() > 1.5 {
                let target = (
                    OFFSCREEN_X,
                    OFFSCREEN_Y,
                    shot.image.width() as i32,
                    shot.image.height() as i32,
                );
                if self.phys_win != Some(target) && hwnd != 0 {
                    unsafe {
                        let _ = SetWindowPos(
                            HWND(hwnd as *mut core::ffi::c_void),
                            None,
                            target.0,
                            target.1,
                            target.2,
                            target.3,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    self.phys_win = Some(target);
                }
                ctx.request_repaint_after(Duration::from_millis(4));
                return;
            }
            let shot = self.pending_shot.take().unwrap();
            self.apply_shot(&ctx, hwnd, shot);
        }
        if screen.width() > 1.0 {
            let (iw, _) = self.img.dimensions();
            if iw > 0 {
                self.view_scale = iw as f32 / screen.width();
            }
        }
        if !self.warm && !self.placed_window && hwnd != 0 {
            // 按物理像素把覆盖层精确铺满抓到的桌面范围（多显示器时为整个虚拟桌面）
            let (iw, ih) = self.img.dimensions();
            if iw > 4 && ih > 4 {
                unsafe {
                    let _ = SetWindowPos(
                        HWND(hwnd as *mut core::ffi::c_void),
                        None,
                        self.origin.0,
                        self.origin.1,
                        iw as i32,
                        ih as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.placed_window = true;
                // 等 winit 应用新尺寸后再渲染/显示，避免首帧尺寸不匹配
                ctx.request_repaint();
                return;
            }
        }
        if self.first_frame {
            self.first_frame = false;
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }

        if !self.laser.is_empty() {
            let now = Instant::now();
            self.laser.retain(|(_, t)| now.duration_since(*t).as_secs_f32() < 0.9);
            if !self.laser.is_empty() {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        self.poll_export(&ctx, screen);
        self.poll_ocr(&ctx);
        self.handle_keys(&ctx, screen);
        self.handle_pointer(ui, screen);
        self.update_smart_anim(&ctx, screen);
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let painter = ui.painter().clone();
        let full_uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
        let pointer_pos = ui.input(|i| i.pointer.hover_pos());

        // 背景截图 + 选区外压暗
        painter.rect_filled(screen, egui::CornerRadius::ZERO, Color32::BLACK);
        painter.image(self.tex.id(), screen, full_uv, Color32::WHITE);
        let current_cand = self.current_candidate(screen);
        // 计算需要点亮（保持原亮度）的区域与需要重新压暗的减选区域
        let mut bright_regions: Vec<Rect> = Vec::new();
        let mut dim_regions: Vec<Rect> = Vec::new();
        if self.frozen {
            for (r, add) in &self.region_ops {
                if *add {
                    bright_regions.push(*r);
                } else {
                    dim_regions.push(*r);
                }
            }
        } else if let Some(SelDrag::New { start }) = &self.sel_drag {
            let end = ui
                .input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos()))
                .unwrap_or(*start);
            let preview = Rect::from_two_pos(*start, end).intersect(screen);
            if let Some(add) = self.sel_region_mode {
                for (r, is_add) in &self.region_ops {
                    if *is_add {
                        bright_regions.push(*r);
                    } else {
                        dim_regions.push(*r);
                    }
                }
                if add {
                    bright_regions.push(preview);
                } else {
                    dim_regions.push(preview);
                }
            } else {
                bright_regions.push(preview);
            }
        } else if self.selection.is_some() {
            if self.region_ops.is_empty() {
                if let Some(sel) = self.selection {
                    bright_regions.push(sel);
                }
            } else {
                for (r, add) in &self.region_ops {
                    if *add {
                        bright_regions.push(*r);
                    } else {
                        dim_regions.push(*r);
                    }
                }
            }
        } else if let Some(anim) = self.smart_anim {
            bright_regions.push(anim);
        }
        // 冻结帧期间保持选区外压暗，避免导出读帧时整屏突然变亮闪一下
        painter.rect_filled(
            screen,
            egui::CornerRadius::ZERO,
            Color32::from_black_alpha(104),
        );
        for region in &bright_regions {
            painter
                .with_clip_rect(*region)
                .image(self.tex.id(), screen, full_uv, Color32::WHITE);
        }
        for region in &dim_regions {
            painter.rect_filled(
                *region,
                egui::CornerRadius::ZERO,
                Color32::from_black_alpha(104),
            );
        }

        // 标注（裁剪在选区内）
        if let Some(sel) = self.selection {
            let clip = painter.with_clip_rect(sel);
            for ann in &self.annotations {
                ann.paint(&clip, &self.img, screen);
            }
            // 选中的标注元素：蓝色虚线框 + 8 个编辑手柄（仅交互时显示，冻结导出帧时不画）
            if !self.frozen {
                if self.multi_sel.is_empty() {
                if let Some(idx) = self.selected_ann {
                    if let Some(ann) = self.annotations.get(idx) {
                        let lb = ann.local_bounds(&painter);
                        let pivot = ann.pivot(&painter);
                        let rot = ann.rotation;
                        if is_node_edited(ann) {
                            for (kind, hp) in node_handles(ann) {
                                let hp = crate::annot::rot_pt(hp, pivot, rot);
                                if kind == NodeKind::Ctrl {
                                    painter.circle_filled(hp, 5.5, Color32::WHITE);
                                    painter.circle_stroke(hp, 5.5, Stroke::new(2.0, PREVIEW_DASH_COLOR));
                                } else {
                                    let hr = Rect::from_center_size(hp, egui::vec2(10.0, 10.0));
                                    painter.rect_filled(hr, egui::CornerRadius::same(1), Color32::WHITE);
                                    painter.rect_stroke(hr, egui::CornerRadius::same(1), Stroke::new(1.8, PREVIEW_DASH_COLOR), StrokeKind::Inside);
                                }
                            }
                        } else {
                            let b = lb.expand(4.0);
                            if b.width() > 1.0 && b.height() > 1.0 {
                                if rot.abs() < 1e-4 {
                                    dashed_rect_stroke(&painter, b, PREVIEW_DASH_COLOR, 2.0, 7.0, 5.0);
                                    for hp in rotated_handles(b, pivot, 0.0) {
                                        let hr = Rect::from_center_size(hp, egui::vec2(9.0, 9.0));
                                        painter.rect_filled(hr, egui::CornerRadius::same(1), Color32::WHITE);
                                        painter.rect_stroke(
                                            hr,
                                            egui::CornerRadius::same(1),
                                            Stroke::new(1.6, PREVIEW_DASH_COLOR),
                                            StrokeKind::Inside,
                                        );
                                    }
                                } else {
                                    let mut pts: Vec<Pos2> = [b.left_top(), b.right_top(), b.right_bottom(), b.left_bottom()]
                                        .iter()
                                        .map(|p| crate::annot::rot_pt(*p, pivot, rot))
                                        .collect();
                                    pts.push(pts[0]);
                                    dashes_polyline(&painter, &pts, PREVIEW_DASH_COLOR, 2.0, 7.0, 5.0);
                                    for hp in rotated_handles(b, pivot, rot) {
                                        let hr = Rect::from_center_size(hp, egui::vec2(9.0, 9.0));
                                        painter.rect_filled(hr, egui::CornerRadius::same(1), Color32::WHITE);
                                        painter.rect_stroke(
                                            hr,
                                            egui::CornerRadius::same(1),
                                            Stroke::new(1.6, PREVIEW_DASH_COLOR),
                                            StrokeKind::Inside,
                                        );
                                    }
                                }
                            }
                        }
                        // 旋转手柄：选中元素上方圆形按钮，随元素旋转一起摆放
                        let base_local = Pos2::new(pivot.x, lb.top() - 4.0);
                        let base = crate::annot::rot_pt(base_local, pivot, rot);
                        let rh = rotation_handle_pos(ann, &painter);
                        painter.line_segment([base, rh], Stroke::new(1.4, PREVIEW_DASH_COLOR));
                        let active = self.ann_rotate.is_some();
                        painter.circle_filled(rh, 8.5, if active { PREVIEW_DASH_COLOR } else { Color32::WHITE });
                        painter.circle_stroke(rh, 8.5, Stroke::new(1.8, PREVIEW_DASH_COLOR));
                        painter.text(
                            rh,
                            egui::Align2::CENTER_CENTER,
                            "↻",
                            FontId::proportional(12.0),
                            if active { Color32::WHITE } else { PREVIEW_DASH_COLOR },
                        );
                    }
                }
                } else {
                    let ids = self.selected_indices();
                    let mut union = Rect::NOTHING;
                    for i in &ids {
                        union = union.union(self.annotations[*i].bounds(&painter));
                    }
                    let b = union.expand(4.0).intersect(sel);
                    if b.width() > 1.0 && b.height() > 1.0 {
                        dashed_rect_stroke(&painter, b, PREVIEW_DASH_COLOR, 2.0, 7.0, 5.0);
                        draw_chip(&painter, screen, b.left_top(), &format!("已选 {} 个元素", ids.len()), pal);
                    }
                }
                // Ctrl 框选矩形提示
                if let Some((start, end)) = self.ann_marquee {
                    let r = Rect::from_two_pos(start, end);
                    dashed_rect_stroke(&painter, r, PREVIEW_DASH_COLOR, 1.8, 7.0, 5.0);
                }
            }
            // 激光笔轨迹：仅预览，按时间淡出
            if !self.frozen && !self.laser.is_empty() {
                let now = Instant::now();
                let pts: Vec<(Pos2, f32)> = self
                    .laser
                    .iter()
                    .filter(|(_, t)| now.duration_since(*t).as_secs_f32() < 0.9)
                    .map(|(p, t)| (*p, 1.0 - now.duration_since(*t).as_secs_f32() / 0.9))
                    .collect();
                for w in pts.windows(2) {
                    let a = (w[0].1.min(w[1].1) * 230.0).clamp(0.0, 230.0) as u8;
                    let col = Color32::from_rgba_unmultiplied(255, 45, 45, a);
                    painter.line_segment([w[0].0, w[1].0], Stroke::new(6.0, col));
                    painter.circle_filled(w[1].0, 4.0, col);
                }
            }
            if let Some(d) = &self.drawing {
                if let Some(ann) = self.preview_annotation(d) {
                    ann.paint(&clip, &self.img, screen);
                }
                // 马赛克 / 框擦 / 模糊 框选时用蓝色虚线框标出当前框选区域（预警式临时框）
                if matches!(self.tool, Tool::Mosaic | Tool::EraserRect | Tool::Blur)
                    && self.mode != OverlayMode::Record
                {
                    let rect = Rect::from_two_pos(d.start, d.current).intersect(sel);
                    if rect.width() > 1.0 && rect.height() > 1.0 {
                        dashed_rect_stroke(&painter, rect, PREVIEW_DASH_COLOR, 2.0, 8.0, 6.0);
                    }
                }
            }
            // 橡皮悬停删除预览：仅对即将被删除的元素做蓝色虚线描边（不填充）
            if !self.frozen && self.tool == Tool::Eraser {
                if let Some(p) = pointer_pos {
                    if sel.contains(p) {
                        if let Some(idx) = self.eraser_target(p, &painter) {
                            let b = self.annotations[idx].bounds(&painter).expand(4.0);
                            dashed_rect_stroke(&painter, b, PREVIEW_DASH_COLOR, 2.0, 7.0, 5.0);
                        }
                    }
                }
            }
        }

        if !self.frozen {
            // 选区边框 / 拖拽预览 / 自动框选候选高亮
            if let Some(sel) = self.selection {
                painter.rect_stroke(
                    sel,
                    egui::CornerRadius::ZERO,
                    Stroke::new(2.0, pal.accent),
                    StrokeKind::Middle,
                );
                if self.tool == Tool::Move && self.sel_drag.is_none() {
                    for p in [
                        sel.left_top(),
                        sel.right_top(),
                        sel.left_bottom(),
                        sel.right_bottom(),
                    ] {
                        handle_square(&painter, p, pal.accent);
                    }
                    for p in [
                        Pos2::new(sel.center().x, sel.top()),
                        Pos2::new(sel.center().x, sel.bottom()),
                        Pos2::new(sel.left(), sel.center().y),
                        Pos2::new(sel.right(), sel.center().y),
                    ] {
                        handle_square(&painter, p, pal.accent);
                    }
                }
                let dims = self.physical_size(sel, screen);
                let action = match self.mode {
                    OverlayMode::Record => "Enter 开始录制",
                    OverlayMode::Scroll => "Enter 开始滚动",
                    _ => "Enter 复制",
                };
                let text = format!("{} × {}  ·  {}", dims.0, dims.1, action);
                draw_chip(&painter, screen, sel.left_top(), &text, pal);
            } else if let Some(SelDrag::New { start }) = &self.sel_drag {
                let rect = Rect::from_two_pos(*start, self.sel_drag_current).intersect(screen);
                painter.rect_stroke(
                    rect,
                    egui::CornerRadius::ZERO,
                    Stroke::new(2.0, pal.accent),
                    StrokeKind::Middle,
                );
                let dims = self.physical_size(rect, screen);
                draw_chip(
                    &painter,
                    screen,
                    rect.left_top(),
                    &format!("{} × {}", dims.0, dims.1),
                    pal,
                );
            } else if let (Some(cand), Some(anim)) = (&current_cand, self.smart_anim) {
                let target = cand.rect.intersect(screen);
                let rect = anim.intersect(screen);
                painter.rect_stroke(
                    rect,
                    egui::CornerRadius::ZERO,
                    Stroke::new(2.0, pal.accent),
                    StrokeKind::Middle,
                );
                for p in [
                    rect.left_top(),
                    rect.right_top(),
                    rect.left_bottom(),
                    rect.right_bottom(),
                ] {
                    handle_square(&painter, p, pal.accent);
                }
                let dims = self.physical_size(target, screen);
                draw_chip(
                    &painter,
                    screen,
                    rect.left_top(),
                    &format!("{}  {} × {}", cand.label, dims.0, dims.1),
                    pal,
                );
                let list = self.candidate_list(screen);
                let total = list.len().max(1);
                let idx = self.smart_index.min(total - 1);
                let hint = if self.mode == OverlayMode::Record {
                    "单击选择窗口 · 拖动框选区域 · Esc 取消".to_string()
                } else if self.mode == OverlayMode::Scroll {
                    if total > 1 {
                        format!("自动选区 {}/{} · 滚轮切换 · 单击确认 · 拖动框选", idx + 1, total)
                    } else {
                        "单击确认 · 拖动框选区域".to_string()
                    }
                } else if total > 1 {
                    format!("自动选区 {}/{} · 滚轮切换 · 单击捕获 · 拖动框选", idx + 1, total)
                } else {
                    "单击捕获 · 拖动框选 · Esc 取消".to_string()
                };
                draw_chip_centered(&painter, screen, &hint, pal);
            }
        }

        if !self.frozen && !self.snap_guides.is_empty() {
            let stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(86, 190, 255, 220));
            for (horizontal, coord) in &self.snap_guides {
                if *horizontal {
                    painter.line_segment(
                        [Pos2::new(screen.left(), *coord), Pos2::new(screen.right(), *coord)],
                        stroke,
                    );
                } else {
                    painter.line_segment(
                        [Pos2::new(*coord, screen.top()), Pos2::new(*coord, screen.bottom())],
                        stroke,
                    );
                }
            }
        }

        if !self.frozen && self.editing.is_none() {
            self.draw_magnifier(&painter, screen, pointer_pos);
        }

        if !self.frozen {
            self.draw_text_editor(&ctx);
            if let Some(sel) = self.selection {
                if self.mode == OverlayMode::Record {
                    self.draw_record_bar(ui, &ctx, screen, sel);
                } else if self.mode == OverlayMode::Scroll {
                    self.draw_scroll_bar(ui, &ctx, screen, sel);
                } else {
                    self.draw_toolbar(ui, &ctx, screen, sel);
                }
            } else {
                self.toolbar_rect = Rect::NOTHING;
            }
        } else {
            self.toolbar_rect = Rect::NOTHING;
        }

        self.draw_toast(&ctx, screen);
        self.draw_ocr_panel(&ctx, screen);

        // 冻结帧后请求视口截图（复用当前渲染，包含标注）
        if let Some(_kind) = self.pending_export {
            if !self.shot_requested && self.shot_result.is_none() {
                let slot: Arc<Mutex<Option<Arc<egui::ColorImage>>>> = Arc::new(Mutex::new(None));
                let slot_cb = slot.clone();
                let ctx_cb = ctx.clone();
                ctx.request_screenshot(move |image| {
                    if let Ok(mut g) = slot_cb.lock() {
                        *g = Some(image);
                    }
                    ctx_cb.request_repaint();
                });
                self.shot_result = Some(slot);
                self.shot_requested = true;
            }
            ctx.request_repaint();
        }

        if !self.warm && !self.shown {
            // 窗口先隐藏渲染出第一帧（冻结截图已上传纹理），再显示，避免白/黑闪屏
            self.shown = true;
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            self.focus_until = Some(Instant::now() + Duration::from_millis(900));
            if hwnd != 0 {
                unsafe {
                    let _ = SetForegroundWindow(HWND(hwnd as *mut core::ffi::c_void));
                }
            }
            ctx.request_repaint();
        }
        // 抢焦点失败时短暂重试，确保 Esc / 方向键能落到覆盖层
        if let Some(until) = self.focus_until {
            if Instant::now() < until {
                if hwnd != 0 {
                    let fg = unsafe { GetForegroundWindow() };
                    if fg.0 as isize != hwnd {
                        unsafe {
                            let _ = SetForegroundWindow(HWND(hwnd as *mut core::ffi::c_void));
                        }
                    }
                }
                ctx.request_repaint_after(Duration::from_millis(50));
            } else {
                self.focus_until = None;
            }
        }
        self.save_toolbar_prefs_if_changed();
    }
}

impl ShotApp {
    fn draw_magnifier(&self, painter: &egui::Painter, screen: Rect, pointer: Option<Pos2>) {
        let Some(p) = pointer else {
            return;
        };
        if !screen.contains(p) || self.toolbar_rect.contains(p) || p.distance(screen.center()) < 1.0
        {
            // 仍然允许中心位置
        }
        let lens_w = 132.0_f32;
        let lens_h = 92.0_f32;
        let offset = 18.0_f32;
        let mut pos = Pos2::new(p.x + offset, p.y + offset);
        if pos.x + lens_w > screen.right() - 8.0 {
            pos.x = p.x - offset - lens_w;
        }
        if pos.y + lens_h > screen.bottom() - 8.0 {
            pos.y = p.y - offset - lens_h;
        }
        pos.x = pos.x.clamp(screen.left() + 4.0, (screen.right() - lens_w - 4.0).max(4.0));
        pos.y = pos.y.clamp(screen.top() + 4.0, (screen.bottom() - lens_h - 4.0).max(4.0));
        let lens = Rect::from_min_size(pos, egui::vec2(lens_w, lens_h));
        let zoom = 5.0_f32;
        let half = egui::vec2(lens_w / (2.0 * zoom), lens_h / (2.0 * zoom));
        let mut src = Rect::from_center_size(p, half * 2.0);
        if src.left() < screen.left() {
            src = src.translate(egui::vec2(screen.left() - src.left(), 0.0));
        }
        if src.right() > screen.right() {
            src = src.translate(egui::vec2(screen.right() - src.right(), 0.0));
        }
        if src.top() < screen.top() {
            src = src.translate(egui::vec2(0.0, screen.top() - src.top()));
        }
        if src.bottom() > screen.bottom() {
            src = src.translate(egui::vec2(0.0, screen.bottom() - src.bottom()));
        }
        let uv = Rect::from_min_max(
            Pos2::new(
                (src.left() - screen.left()) / screen.width().max(1.0),
                (src.top() - screen.top()) / screen.height().max(1.0),
            ),
            Pos2::new(
                (src.right() - screen.left()) / screen.width().max(1.0),
                (src.bottom() - screen.top()) / screen.height().max(1.0),
            ),
        );
        let dark = self.mode == OverlayMode::Region || true;
        let pal = palette(dark);
        painter.rect_filled(
            lens.expand(3.0),
            egui::CornerRadius::same(9),
            Color32::from_black_alpha(130),
        );
        painter.with_clip_rect(lens).image(self.tex.id(), lens, uv, Color32::WHITE);
        let c = lens.center();
        painter.line_segment(
            [Pos2::new(c.x - 10.0, c.y), Pos2::new(c.x + 10.0, c.y)],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 80, 80, 200)),
        );
        painter.line_segment(
            [Pos2::new(c.x, c.y - 10.0), Pos2::new(c.x, c.y + 10.0)],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 80, 80, 200)),
        );
        painter.rect_stroke(
            lens,
            egui::CornerRadius::same(7),
            Stroke::new(1.5, pal.accent),
            StrokeKind::Inside,
        );
        let (iw, ih) = self.img.dimensions();
        let fx = ((p.x - screen.left()) / screen.width().max(1.0)).clamp(0.0, 1.0);
        let fy = ((p.y - screen.top()) / screen.height().max(1.0)).clamp(0.0, 1.0);
        let px = ((fx * iw as f32) as u32).min(iw.saturating_sub(1));
        let py = ((fy * ih as f32) as u32).min(ih.saturating_sub(1));
        let pixel = self.img.get_pixel(px, py);
        let info = format!(
            "{px},{py}  #{:02X}{:02X}{:02X}",
            pixel[0], pixel[1], pixel[2]
        );
        let galley = painter.layout_no_wrap(info, FontId::proportional(11.0), Color32::WHITE);
        let pad = egui::vec2(5.0, 3.0);
        let bg = Rect::from_min_size(
            Pos2::new(lens.left() + 4.0, lens.bottom() - galley.size().y - pad.y * 2.0 - 4.0),
            galley.size() + pad * 2.0,
        );
        painter.rect_filled(
            bg,
            egui::CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(14, 14, 18, 210),
        );
        painter.galley(bg.min + pad, galley, Color32::WHITE);
    }


}

/// 预警/临时预览统一用色（Ant Design 蓝），不填充，仅虚线描边。
const PREVIEW_DASH_COLOR: Color32 = Color32::from_rgb(24, 144, 255);

/// 沿矩形四边绘制等距虚线描边（无填充、不参与导出）。
fn dashed_rect_stroke(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    width: f32,
    dash: f32,
    gap: f32,
) {
    let pts = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    let shapes = egui::Shape::dashed_line(&pts, Stroke::new(width, color), dash, gap);
    painter.extend(shapes);
}

fn handle_square(painter: &egui::Painter, p: Pos2, accent: Color32) {
    let rect = Rect::from_center_size(p, egui::vec2(8.0, 8.0));
    painter.rect_filled(rect, egui::CornerRadius::same(1), Color32::WHITE);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(1),
        Stroke::new(1.5, accent),
        StrokeKind::Inside,
    );
}

fn draw_chip(
    painter: &egui::Painter,
    screen: Rect,
    anchor: Pos2,
    text: &str,
    pal: zephin_ui::theme::Palette,
) -> Rect {
    let galley = painter.layout_no_wrap(
        text.to_string(),
        FontId::proportional(12.0),
        Color32::WHITE,
    );
    let pad = egui::vec2(8.0, 4.0);
    let size = galley.size() + pad * 2.0;
    let mut pos = Pos2::new(anchor.x, anchor.y - size.y - 6.0);
    if pos.y < screen.top() + 4.0 {
        pos.y = anchor.y + 6.0;
    }
    pos.x = pos.x.clamp(screen.left() + 4.0, (screen.right() - size.x - 4.0).max(screen.left() + 4.0));
    pos.y = pos.y.clamp(screen.top() + 4.0, (screen.bottom() - size.y - 4.0).max(screen.top() + 4.0));
    let rect = Rect::from_min_size(pos, size);
    painter.rect_filled(rect, egui::CornerRadius::same(6), Color32::from_rgba_unmultiplied(18, 18, 22, 214));
    painter.galley(pos + pad, galley, Color32::WHITE);
    let _ = pal;
    rect
}

fn draw_chip_centered(
    painter: &egui::Painter,
    screen: Rect,
    text: &str,
    pal: zephin_ui::theme::Palette,
) {
    let galley = painter.layout_no_wrap(
        text.to_string(),
        FontId::proportional(13.0),
        Color32::WHITE,
    );
    let pad = egui::vec2(12.0, 6.0);
    let size = galley.size() + pad * 2.0;
    let pos = Pos2::new(
        (screen.center().x - size.x * 0.5).max(screen.left() + 4.0),
        screen.top() + 18.0,
    );
    let rect = Rect::from_min_size(pos, size);
    painter.rect_filled(rect, egui::CornerRadius::same(8), Color32::from_rgba_unmultiplied(18, 18, 22, 214));
    painter.galley(pos + pad, galley, Color32::WHITE);
    let _ = pal;
}

fn color_swatch(ui: &mut egui::Ui, color: Color32, selected: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), Sense::click());
    let painter = ui.painter();
    let center = rect.center();
    if selected {
        painter.circle_stroke(center, 9.5, Stroke::new(2.0, palette(ui.visuals().dark_mode).accent));
    } else if resp.hovered() {
        painter.circle_stroke(center, 9.5, Stroke::new(1.0, Color32::from_white_alpha(120)));
    }
    painter.circle_filled(center, 7.0, color);
    if color.r() > 220 && color.g() > 220 && color.b() > 220 {
        painter.circle_stroke(center, 7.0, Stroke::new(1.0, Color32::from_black_alpha(70)));
    }
    resp
}

impl ShotApp {
    fn physical_size(&self, rect: Rect, screen: Rect) -> (u32, u32) {
        let (iw, ih) = self.img.dimensions();
        let w = (rect.width() / screen.width().max(1.0) * iw as f32).round().max(1.0) as u32;
        let h = (rect.height() / screen.height().max(1.0) * ih as f32).round().max(1.0) as u32;
        (w.min(iw.max(1)), h.min(ih.max(1)))
    }
}

fn collect_windows(origin: (i32, i32), scale: f32, logical: Vec2) -> Vec<WinRect> {
    let my_pid = std::process::id();
    let bounds = Rect::from_min_size(Pos2::ZERO, logical);
    let mut out = Vec::new();
    let Ok(list) = xcap::Window::all() else {
        return out;
    };
    for w in list {
        if w.pid().ok() == Some(my_pid) {
            continue;
        }
        if w.is_minimized().ok().unwrap_or(false) {
            continue;
        }
        let (Ok(x), Ok(y), Ok(width), Ok(height)) = (w.x(), w.y(), w.width(), w.height()) else {
            continue;
        };
        if width < 32 || height < 32 {
            continue;
        }
        let lx = (x - origin.0) as f32 / scale;
        let ly = (y - origin.1) as f32 / scale;
        let lw = width as f32 / scale;
        let lh = height as f32 / scale;
        let rect = Rect::from_min_size(Pos2::new(lx, ly), egui::vec2(lw, lh)).intersect(bounds);
        if rect.width() < 24.0 || rect.height() < 24.0 {
            continue;
        }
        out.push(WinRect {
            rect,
            title: w.title().unwrap_or_default(),
            hwnd: w.id().map(|id| id as isize).unwrap_or(0),
        });
    }
    out
}

/// 从视口截图中按归一化选区裁剪出 RGBA 图像。
fn crop_screenshot(shot: &egui::ColorImage, screen: Rect, sel: Rect) -> RgbaImage {
    let size = shot.resolution();
    let (sw, sh) = (size[0].max(1), size[1].max(1));
    let nx0 = (sel.left() - screen.left()) / screen.width().max(1.0);
    let ny0 = (sel.top() - screen.top()) / screen.height().max(1.0);
    let nx1 = (sel.right() - screen.left()) / screen.width().max(1.0);
    let ny1 = (sel.bottom() - screen.top()) / screen.height().max(1.0);
    let x0 = (nx0.clamp(0.0, 1.0) * sw as f32).round().clamp(0.0, (sw - 1) as f32) as u32;
    let y0 = (ny0.clamp(0.0, 1.0) * sh as f32).round().clamp(0.0, (sh - 1) as f32) as u32;
    let x1 = (nx1.clamp(0.0, 1.0) * sw as f32).round().clamp((x0 + 1) as f32, sw as f32) as u32;
    let y1 = (ny1.clamp(0.0, 1.0) * sh as f32).round().clamp((y0 + 1) as f32, sh as f32) as u32;
    let (w, h) = (x1 - x0, y1 - y0);
    let mut out = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let sx = x0 + x;
            let sy = y0 + y;
            if sx < sw as u32 && sy < sh as u32 {
                let px = shot.pixels()[sy as usize * sw + sx as usize];
                let [r, g, b, a] = px.to_array();
                out.put_pixel(x, y, image::Rgba([r, g, b, a]));
            }
        }
    }
    out
}


/// 记录截图历史：图片副本存到 `<data_dir>/history/shots/`，元数据追加到 `shots.json`。
/// 记录一条截图历史。
/// - 已保存到用户保存目录（`saved_path` 非空）：历史条目直接指向保存目录里的文件，不再复制副本；
/// - 未保存（仅复制且未开自动保存 / 固定）：把图片存一份历史副本到 `<data_dir>/history/shots`，
///   条目 `path` 指向该副本，`stored` 记录副本路径以便删除历史时一并清理。
fn record_shot_history(cfg: &ShotConfig, img: &RgbaImage, saved_path: Option<&str>) {
    let dir = cfg.data_dir.trim();
    if dir.is_empty() {
        return;
    }
    let base = std::path::PathBuf::from(dir).join("history");
    let shots_dir = base.join("shots");
    if std::fs::create_dir_all(&shots_dir).is_err() {
        return;
    }
    let now = chrono::Local::now();
    let id = now.format("%Y%m%d%H%M%S%3f").to_string();
    let (path, stored) = match saved_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => (p.to_string(), String::new()),
        None => {
            let file = shots_dir.join(format!("shot_{id}.png"));
            if img.save_with_format(&file, image::ImageFormat::Png).is_err() {
                return;
            }
            let p = file.display().to_string();
            (p.clone(), p)
        }
    };
    let meta = base.join("shots.json");
    let mut arr: Vec<serde_json::Value> = std::fs::read_to_string(&meta)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    arr.insert(
        0,
        serde_json::json!({
            "id": id,
            "path": path,
            "stored": stored,
            "title": format!("截图_{}", now.format("%Y%m%d_%H%M%S")),
            "time": now.format("%Y-%m-%d %H:%M:%S").to_string(),
            "w": img.width(),
            "h": img.height(),
        }),
    );
    arr.truncate(80);
    if let Ok(text) = serde_json::to_string(&arr) {
        let _ = std::fs::write(meta, text);
    }
}

/// 多区域导出：按选区包围盒裁剪，并按 加选/减选 区域生成 alpha 遮罩（区域外透明）。
fn crop_screenshot_regions(
    shot: &egui::ColorImage,
    screen: Rect,
    sel: Rect,
    region_ops: &[(Rect, bool)],
) -> RgbaImage {
    let mut out = crop_screenshot(shot, screen, sel);
    if region_ops.iter().all(|(_, add)| *add) && region_ops.len() <= 1 {
        return out;
    }
    let (iw, ih) = out.dimensions();
    let sx = screen.width().max(1.0);
    let sy = screen.height().max(1.0);
    for (y, x) in (0..ih).zip(0..iw) {
        let p = Pos2::new(
            sel.left() + (x as f32 + 0.5) / iw as f32 * sel.width(),
            sel.top() + (y as f32 + 0.5) / ih as f32 * sel.height(),
        );
        let _ = (sx, sy);
        let mut inside = false;
        for (r, add) in region_ops {
            if r.contains(p) {
                inside = *add;
            }
        }
        if !inside {
            let px = out.get_pixel_mut(x, y);
            px[3] = 0;
        }
    }
    out
}
