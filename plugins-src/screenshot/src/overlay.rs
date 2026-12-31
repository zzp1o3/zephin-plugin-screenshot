//! 截图覆盖层：捕获鼠标所在显示器画面，全屏显示进行区域/窗口选择与标注，
//! 完成后复制到剪贴板、保存 PNG 或固定到屏幕。
//!
//! 导出复用 egui 渲染结果：隐藏界面控件后请求视口截图，再按选区裁剪，
//! 因此预览与导出（含文字、马赛克等）完全一致。

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
    ViewportCommand,
};
use image::RgbaImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_TRANSITIONS_FORCEDISABLED,
    DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId,
    SM_CXCURSOR, SM_CYCURSOR, SWP_NOACTIVATE, SWP_NOZORDER, SW_SHOW, SW_HIDE, SetForegroundWindow,
    SetWindowPos, ShowWindow,
};
use zephin_ui::theme::{palette, shadow_card};
use zephin_ui::widgets::{SoftButton, tilt_slider};

use crate::annot::{Annotation, Shape, Tool};
use crate::scroll::ScrollAxis;
use crate::smart::SmartSelector;
use crate::{ShotConfig, default_save_dir, expand_env};

const TOOLBAR_W: f32 = 860.0;
const TOOLBAR_H_EST: f32 = 108.0;
/// 热备待机时窗口停放位置（物理像素，屏幕外）。
const OFFSCREEN_X: i32 = -30000;
const OFFSCREEN_Y: i32 = -30000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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

/// 抓取指定坐标所在显示器（热备/聚焦窗口用），返回与 `capture_monitor_under_cursor` 一致的三元组。
fn capture_monitor_at_point_xy(x: i32, y: i32) -> Result<((i32, i32), f32, RgbaImage), String> {
    let m = zephin_capture::capture_monitor_at_point(x, y)?;
    let img = RgbaImage::from_raw(m.width, m.height, m.rgba)
        .ok_or_else(|| "抓屏结果尺寸不匹配".to_string())?;
    Ok((m.origin, m.scale, img))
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

pub fn run_overlay(mode: &str, warm: bool) -> i32 {
    let cfg: ShotConfig = std::env::var("ZEPHIN_SHOT_CFG")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if !warm && cfg.delay_secs > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(cfg.delay_secs.clamp(0.0, 30.0)));
    }
    let overlay_mode = overlay_mode_of(mode);
    // 聚焦窗口截图：先抓住前台窗口（在覆盖层显示之前），取其所在显示器画面并预置选区。
    let focus_target = if mode == "focused" {
        foreground_focus_target()
    } else {
        None
    };
    let cap_point = focus_target.map(|(x, y, w, h)| (x + w / 2, y + h / 2));
    // 热备模式启动时不抓屏：按光标所在显示器把窗口建好并隐藏待机，
    // 宿主发来 `shot <mode>` 后再抓屏、刷新内容并显示（与 PixPin 常驻遮罩窗口一致）。
    let (origin, scale, image, logical_w, logical_h) = if warm {
        match cursor_monitor_metrics() {
            Some((origin, scale, w, h)) => {
                let lw = w as f32 / scale.max(0.1);
                let lh = h as f32 / scale.max(0.1);
                (origin, scale, RgbaImage::new(1, 1), lw, lh)
            }
            None => ((0, 0), 1.0, RgbaImage::new(1, 1), 1280.0, 720.0),
        }
    } else {
        let captured = match cap_point {
            Some((cx, cy)) => capture_monitor_at_point_xy(cx, cy),
            None => capture_monitor_under_cursor(),
        };
        let (origin, scale, image) = match captured {
            Ok(v) => v,
            Err(err) => {
                eprintln!("Zephin 截图: {err}");
                return 2;
            }
        };
        let iw = image.width() as f32;
        let ih = image.height() as f32;
        (origin, scale, image, iw / scale, ih / scale)
    };
    // 热备模式：窗口直接建在屏幕外并保持 Win32/winit 可见（不在屏幕内，用户看不见），
    // 这样 eframe 走正常可见窗口的渲染/重绘通道（隐藏窗口会被框架节流 ~100ms 才响应一次），
    // 截图时先抓屏+渲染好新内容，再把整个窗口搬回目标显示器，瞬时显形。
    let pos = if warm {
        egui::pos2(
            OFFSCREEN_X as f32 / scale.max(0.1),
            OFFSCREEN_Y as f32 / scale.max(0.1),
        )
    } else {
        egui::pos2(origin.0 as f32 / scale, origin.1 as f32 / scale)
    };
    let size = egui::vec2(logical_w, logical_h);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zephin 截图")
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_position(pos)
            .with_inner_size(size)
            .with_visible(warm),
        ..Default::default()
    };
    let dark = zephin_ui::theme::system_prefers_dark();
    let shot_slot: Arc<Mutex<Option<WarmShot>>> = Arc::new(Mutex::new(None));
    let warm_busy = Arc::new(AtomicBool::new(false));
    let slot_for_app = shot_slot.clone();
    let busy_for_app = warm_busy.clone();
    match eframe::run_native(
        "Zephin 截图",
        options,
        Box::new(move |cc| {
            zephin_ui::theme::apply_theme(&cc.egui_ctx, dark);
            zephin_ui::theme::install_fonts(&cc.egui_ctx);
            if warm {
                let ctx = cc.egui_ctx.clone();
                let slot = slot_for_app.clone();
                let busy = busy_for_app.clone();
                let delay = cfg.delay_secs;
                let _ = std::thread::Builder::new()
                    .name("zephin-warm-shot".into())
                    .spawn(move || warm_shot_reader(ctx, slot, busy, delay));
            }
            let mut app = ShotApp::new(
                &cc.egui_ctx,
                image,
                origin,
                scale,
                cfg,
                overlay_mode,
                warm,
                slot_for_app,
                busy_for_app,
            );
            if let Some(rect) = focus_target {
                app.apply_focus_rect(rect);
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

/// 热备模式下宿主经 stdin 发来的截图任务。
struct WarmShot {
    origin: (i32, i32),
    scale: f32,
    image: RgbaImage,
    mode: OverlayMode,
    /// 聚焦窗口截图：目标窗口的物理矩形（x, y, w, h），供选区预置。
    focus_rect: Option<(i32, i32, i32, i32)>,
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


fn overlay_mode_of(mode: &str) -> OverlayMode {
    match mode {
        "fullscreen" => OverlayMode::Fullscreen,
        "record" => OverlayMode::Record,
        "scroll" => OverlayMode::Scroll,
        _ => OverlayMode::Region,
    }
}

/// 热备进程的命令线程：收到 `shot <mode>` → 抓屏 → 投递给界面线程。
/// 自身窗口处于 DWM cloak（不参与合成），不会被抓进截图里。
fn warm_shot_reader(
    ctx: egui::Context,
    slot: Arc<Mutex<Option<WarmShot>>>,
    busy: Arc<AtomicBool>,
    delay_secs: f64,
) {
    use std::io::BufRead;
    let tw = Instant::now();
    // 常驻 WGC 捕获会话（对应 PixPin 的 prepareCapture）：每块屏一个后台线程持有
    // D3D11 设备 + 帧池 + 会话，截图时直接取现成帧，省掉每次建会话/等首帧的 ~200ms。
    let _ = tw;
    let warm_cap = zephin_capture::WarmCapture::new().ok();
    let stdin = std::io::stdin();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let line = line.trim().to_string();
        let Some(rest) = line.strip_prefix("shot") else {
            continue;
        };
        let mode_s = rest.trim();
        if busy.swap(true, Ordering::SeqCst) {
            // 上一张还没结束：忽略本次触发
            continue;
        }
        if delay_secs > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(delay_secs.clamp(0.0, 30.0)));
        }
        // 聚焦窗口：必须在本进程覆盖层显示前取前台窗口，矩形供预置选区。
        let focus_rect = if mode_s == "focused" {
            foreground_focus_target()
        } else {
            None
        };
        let cap_point = focus_rect.map(|(x, y, w, h)| (x + w / 2, y + h / 2));
        let cap = match warm_cap.as_ref() {
            Some(wc) => {
                let grabbed = match cap_point {
                    Some((cx, cy)) => wc.capture_at_point(cx, cy),
                    None => wc.capture_under_cursor(),
                };
                match grabbed {
                    Ok(m) => {
                        let img = RgbaImage::from_raw(m.width, m.height, m.rgba)
                            .unwrap_or_else(|| RgbaImage::new(1, 1));
                        Ok((m.origin, m.scale, img))
                    }
                    Err(e) => {
                        eprintln!("Zephin 截图: 预热捕获失败，回退单次抓取: {e}");
                        match cap_point {
                            Some((cx, cy)) => capture_monitor_at_point_xy(cx, cy),
                            None => capture_monitor_under_cursor(),
                        }
                    }
                }
            }
            None => match cap_point {
                Some((cx, cy)) => capture_monitor_at_point_xy(cx, cy),
                None => capture_monitor_under_cursor(),
            },
        };
        match cap {
            Ok((origin, scale, image)) => {
                if let Ok(mut g) = slot.lock() {
                    *g = Some(WarmShot {
                        origin,
                        scale,
                        image,
                        mode: overlay_mode_of(mode_s),
                        focus_rect,
                    });
                }
                ctx.request_repaint();
            }
            Err(err) => {
                eprintln!("Zephin 截图: {err}");
                busy.store(false, Ordering::SeqCst);
            }
        }
    }
    // 宿主断开（stdin 关闭）→ 退出，避免留下孤儿进程
    std::process::exit(0);
}

/// 光标所在显示器的物理矩形原点、DPI 缩放与物理尺寸（热备窗口启动定位用）。
fn cursor_monitor_metrics() -> Option<((i32, i32), f32, u32, u32)> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt).ok()?;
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
        let w = (info.rcMonitor.right - info.rcMonitor.left).max(1) as u32;
        let h = (info.rcMonitor.bottom - info.rcMonitor.top).max(1) as u32;
        let (mut dx, mut dy) = (0u32, 0u32);
        let _ = GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let scale = if dx > 0 { dx as f32 / 96.0 } else { 1.0 };
        Some(((info.rcMonitor.left, info.rcMonitor.top), scale, w, h))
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

struct TextEditState {
    pos: Pos2,
    text: String,
    color: Color32,
    font_size: f32,
    request_focus: bool,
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
}

#[derive(Clone)]
struct SmartCand {
    rect: Rect,
    label: String,
}

struct ShotApp {
    img: RgbaImage,
    tex: egui::TextureHandle,
    origin: (i32, i32),
    scale: f32,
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
    sel_drag: Option<SelDrag>,
    sel_drag_current: Pos2,
    tool: Tool,
    color: Color32,
    width: f32,
    font_size: f32,
    annotations: Vec<Annotation>,
    undo_stack: Vec<Vec<Annotation>>,
    redo_stack: Vec<Vec<Annotation>>,
    drawing: Option<Drawing>,
    editing: Option<TextEditState>,
    edit_rect: Rect,
    next_number: u32,
    toolbar_rect: Rect,
    toast: Option<Toast>,
    pending_export: Option<ExportKind>,
    export_started: Option<Instant>,
    shot_result: Option<Arc<Mutex<Option<Arc<egui::ColorImage>>>>>,
    shot_requested: bool,
    frozen: bool,
    first_frame: bool,
    shown: bool,
    /// 是否已关闭本窗口的 DWM 打开/关闭过渡动画（防全屏遮罩首帧"闪一下"）。
    transitions_disabled: bool,
    /// 首帧防白闪（DWM cloak）：
    /// 0 未开始；1 已给隐藏窗口打上 cloak；
    /// 2 窗口已可见并完成一帧 swap，等智能选区首份结果（或超时）后解除 cloak。
    cloak_phase: u8,
    /// 是否已收到至少一次 UIA 检测结果（首帧解除 cloak 前等它，避免先亮后暗闪一下）。
    smart_settled: bool,
    /// 首帧等待超时的起点（窗口已可见+cloaked 时开始计时）。
    smart_wait_since: Option<Instant>,
    hwnd_cache: isize,
    focus_until: Option<Instant>,
    // ------------------------- 热备常驻模式 -------------------------
    /// 热备进程：窗口常驻、截一张后 cloak 隐藏待机，宿主经 shot_slot 投递新任务。
    warm: bool,
    shot_slot: Arc<Mutex<Option<WarmShot>>>,
    warm_busy: Arc<AtomicBool>,
    /// 已抓取、等待界面线程应用的下一张截图。
    pending_shot: Option<WarmShot>,
    /// 当前是否有截图任务在显示（热备待机时为 false）。
    has_shot: bool,
    /// 当前是否处于可交互显示状态（窗口已搬到屏幕上）。
    active: bool,
    /// 新内容已在屏幕外画好，待智能选区就绪后搬上屏幕。
    reveal_pending: bool,
    /// 允许搬上屏幕的最小 pass 编号（保证新内容先完成一次 swap）。
    reveal_after: u32,
    /// 当前帧 pass 计数（每次 ui 调用 +1）。
    pass_no: u32,
    /// 窗口当前物理几何（x, y, w, h），用于换显示器时判断要不要调整窗口。
    phys_win: Option<(i32, i32, i32, i32)>,
    /// 本次截图要搬上去的目标物理矩形 (x, y, w, h)。
    onscreen_geom: (i32, i32, i32, i32),
    /// 打开遮罩前的系统前景窗口，关闭时把焦点还给它。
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
        shot_slot: Arc<Mutex<Option<WarmShot>>>,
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
        let smart_settled = smart_mode != SmartMode::SubElement;
        let mut smart = SmartSelector::new();
        if warm && smart_mode == SmartMode::SubElement {
            // 预热 UIA：后台先对光标下窗口做一次完整查询，把 CUIAutomation 与跨进程
            // 连接/缓存在热键到来前建好，避免第一张截图等结果超过超时先露出“整个屏幕”。
            let mut pt = POINT::default();
            if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                let pos = Pos2::new(
                    (pt.x - origin.0) as f32 / scale.max(0.1),
                    (pt.y - origin.1) as f32 / scale.max(0.1),
                );
                if let Some(i) = windows.iter().position(|w| {
                    w.rect.contains(pos) && w.rect.width() >= 24.0 && w.rect.height() >= 24.0
                }) {
                    smart.request(windows[i].hwnd, pt.x, pt.y);
                }
            }
        }
        Self {
            img: image,
            tex,
            origin,
            scale,
            mode,
            cfg,
            windows,
            hover_window: None,
            smart,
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
            sel_drag: None,
            sel_drag_current: Pos2::ZERO,
            tool: Tool::Move,
            color: Color32::from_rgb(245, 34, 45),
            width: 4.0,
            font_size: 22.0,
            annotations: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            drawing: None,
            editing: None,
            edit_rect: Rect::NOTHING,
            next_number: 1,
            toolbar_rect: Rect::NOTHING,
            toast: None,
            pending_export: None,
            export_started: None,
            shot_result: None,
            shot_requested: false,
            frozen: false,
            first_frame: true,
            shown: false,
            transitions_disabled: false,
            cloak_phase: 0,
            smart_settled,
            smart_wait_since: None,
            hwnd_cache: 0,
            focus_until: None,
            warm,
            shot_slot,
            warm_busy,
            pending_shot: None,
            has_shot: !warm,
            active: !warm,
            reveal_pending: false,
            reveal_after: 0,
            pass_no: 0,
            phys_win: if warm {
                cursor_monitor_metrics()
                    .map(|(_, _, w, h)| (OFFSCREEN_X, OFFSCREEN_Y, w as i32, h as i32))
            } else {
                None
            },
            onscreen_geom: (origin.0, origin.1, 0, 0),
            prev_foreground: 0,
        }
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(self.annotations.clone());
        self.redo_stack.clear();
    }

    fn undo(&mut self) {
        if let Some(prev) = self.undo_stack.pop() {
            let cur = std::mem::replace(&mut self.annotations, prev);
            self.redo_stack.push(cur);
        }
    }

    fn redo(&mut self) {
        if let Some(next) = self.redo_stack.pop() {
            let cur = std::mem::replace(&mut self.annotations, next);
            self.undo_stack.push(cur);
        }
    }

    fn set_tool(&mut self, tool: Tool) {
        if self.tool == Tool::Text && tool != Tool::Text {
            self.commit_text();
        }
        self.tool = tool;
    }

    fn apply_selection(&mut self, rect: Rect) {
        self.selection = Some(rect);
        self.hover_window = None;
        self.smart_candidates.clear();
        self.smart_index = 0;
        self.smart_anim = None;
        self.annotations.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.drawing = None;
        self.editing = None;
        self.next_number = 1;
        self.tool = Tool::Move;
    }

    /// 把物理像素矩形（聚焦窗口）换算为逻辑坐标并预置为当前选区。
    fn apply_focus_rect(&mut self, rect: (i32, i32, i32, i32)) {
        let (iw, ih) = self.img.dimensions();
        if iw <= 8 || ih <= 8 {
            return;
        }
        let scale = self.scale.max(0.1);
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

    /// 用系统 API 直接读光标位置并换算成界面坐标。
    /// 覆盖层窗口在鼠标静止时弹出，egui 可能还没收到指针事件（首帧 hover_pos 为 None），
    /// 导致首帧框选退化到「整个屏幕」、放大镜也不显示；这里兜底保证首帧就知道鼠标在哪。
    fn os_pointer(&self, screen: Rect) -> Option<Pos2> {
        let mut pt = POINT::default();
        unsafe {
            GetCursorPos(&mut pt).ok()?;
        }
        let p = Pos2::new(
            (pt.x - self.origin.0) as f32 / self.scale.max(0.1),
            (pt.y - self.origin.1) as f32 / self.scale.max(0.1),
        );
        screen.contains(p).then_some(p)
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
            _ => return None,
        };
        Some(Annotation {
            shape,
            color: self.color,
            width: self.width,
            font_size: self.font_size,
        })
    }

    fn finish_drawing(&mut self) {
        let Some(d) = self.drawing.take() else {
            return;
        };
        let valid = match self.tool {
            Tool::Pen => d.points.len() >= 2,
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
        });
    }

    fn finish_text_edit(&mut self, edit: TextEditState) {
        if edit.text.trim().is_empty() {
            return;
        }
        self.push_undo();
        self.annotations.push(Annotation {
            shape: Shape::Text {
                pos: edit.pos,
                text: edit.text,
            },
            color: edit.color,
            width: self.width,
            font_size: edit.font_size,
        });
    }

    fn commit_text(&mut self) {
        if let Some(edit) = self.editing.take() {
            self.finish_text_edit(edit);
        }
    }

    fn erase_at(&mut self, pos: Pos2, painter: &egui::Painter) {
        let mut hit = None;
        for (i, ann) in self.annotations.iter().enumerate().rev() {
            if ann.bounds(painter).contains(pos) {
                hit = Some(i);
                break;
            }
        }
        if let Some(i) = hit {
            self.push_undo();
            self.annotations.remove(i);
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
        egui::vec2(w as f32 / self.scale.max(0.1), h as f32 / self.scale.max(0.1))
    }

    fn abs_origin_logical(&self) -> Pos2 {
        Pos2::new(
            self.origin.0 as f32 / self.scale.max(0.1),
            self.origin.1 as f32 / self.scale.max(0.1),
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
            let x = (l - self.origin.0) as f32 / self.scale.max(0.1);
            let y = (t - self.origin.1) as f32 / self.scale.max(0.1);
            let rect = Rect::from_min_size(
                Pos2::new(x, y),
                egui::vec2(
                    w as f32 / self.scale.max(0.1),
                    h as f32 / self.scale.max(0.1),
                ),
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
        // 热备模式在搬到屏幕前（offscreen 预渲染阶段）不做补间：直接对齐目标矩形。
        // 否则等 UIA 结果回来时选区还在从“整窗/整屏”缓缓收向元素，搬到屏幕后的
        // 第一眼会看到选区在滑动+压暗范围变化 —— 又是一次可见的"闪/跳"。
        let snap = self.warm && !self.active;
        match target {
            Some(t) => match self.smart_anim {
                Some(cur) if !snap => {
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
                _ => self.smart_anim = Some(t),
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
            .arg(format!("{:.3}", self.scale))
            .arg(if self.cfg.record_mouse { "1" } else { "0" })
            .arg(&self.cfg.record_audio)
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
        let px = self.origin.0 + (sel.min.x * self.scale).round() as i32;
        let py = self.origin.1 + (sel.min.y * self.scale).round() as i32;
        let pw = (sel.width() * self.scale).round().max(1.0) as u32;
        let ph = (sel.height() * self.scale).round().max(1.0) as u32;
        self.spawn_pin_buffer(img, px, py, pw, ph, self.scale)
    }

    fn handle_keys(&mut self, ctx: &egui::Context, screen: Rect) {
        if self.pending_export.is_some() || self.frozen {
            // 冻结帧/等待导出期间其余快捷键失效，但始终允许 Esc 关闭窗口避免卡死。
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.close(ctx);
            }
            return;
        }
        if self.editing.is_some() {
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
                self.close(ctx);
            } else if pressed(egui::Key::Enter) && self.selection.is_some() {
                match self.spawn_record(screen) {
                    Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                    Err(err) => self.show_toast(err, true),
                }
            }
            return;
        }
        if self.mode == OverlayMode::Scroll {
            if pressed(egui::Key::Escape) {
                self.close(ctx);
            } else if pressed(egui::Key::Enter) && self.selection.is_some() {
                match self.spawn_scroll_proc(ctx, screen) {
                    Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                    Err(err) => self.show_toast(err, true),
                }
            }
            return;
        }

        if ctrl && pressed(egui::Key::C) {
            self.begin_export(ExportKind::Copy, ctx);
            return;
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
            if self.sel_drag.is_some() || self.drawing.is_some() {
                self.sel_drag = None;
                self.drawing = None;
            } else {
                self.close(ctx);
            }
            return;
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
            } else {
                None
            };
            if let Some(tool) = tool {
                self.set_tool(tool);
            }
        }
    }

    fn handle_pointer(&mut self, ui: &mut egui::Ui, screen: Rect) {
        if self.frozen {
            crate::crosshair::set_active(false);
            return;
        }
        if self.editing.is_some() {
            crate::crosshair::set_active(false);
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
        let pos = interact_pos.or(hover_pos).or_else(|| self.os_pointer(screen));
        let pos = pos.map(|p| {
            Pos2::new(
                p.x.clamp(screen.left(), screen.right() - 1.0),
                p.y.clamp(screen.top(), screen.bottom() - 1.0),
            )
        });
        let over_toolbar = pos.map(|p| self.toolbar_rect.contains(p)).unwrap_or(false);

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
                        self.smart_wait_since.get_or_insert_with(Instant::now);
                    }
                }
                if let Some(cands) = self.smart.poll() {
                    self.smart_settled = true;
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
                if self.tool == Tool::Move {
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
                        self.selection = Some(Rect::from_min_max(
                            Pos2::new(sel.left() - delta, sel.top() - delta),
                            Pos2::new(sel.right() + delta, sel.bottom() + delta),
                        ));
                    }
                } else {
                    self.width = (self.width + steps as f32).clamp(1.0, 20.0);
                }
            }
            ui.ctx().request_repaint();
        }

        // 鼠标光标：十字准星走原生 HCURSOR 子类（不依赖 winit 光标状态机），
        // 其余形态（缩放/移动/默认）仍用 egui 光标。
        let want_crosshair = !over_toolbar
            && (self.selection.is_none()
                || (self.tool != Tool::Move
                    && pos
                        .zip(self.selection)
                        .map(|(p, sel)| sel.contains(p))
                        .unwrap_or(false)));
        crate::crosshair::set_active(want_crosshair);
        if !over_toolbar && !want_crosshair {
            let cursor = if self.tool == Tool::Move {
                if let (Some(sel), Some(p)) = (self.selection, pos) {
                    match hit_handle(sel, p, 7.0) {
                        Some(Handle::TL | Handle::BR) => CursorIcon::ResizeNwSe,
                        Some(Handle::TR | Handle::BL) => CursorIcon::ResizeNeSw,
                        Some(Handle::L | Handle::R) => CursorIcon::ResizeHorizontal,
                        Some(Handle::T | Handle::B) => CursorIcon::ResizeVertical,
                        None if sel.contains(p) => CursorIcon::Move,
                        None => CursorIcon::Default,
                    }
                } else {
                    CursorIcon::Default
                }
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
                            Tool::Number => {
                                self.push_undo();
                                let n = self.next_number;
                                self.next_number += 1;
                                self.annotations.push(Annotation {
                                    shape: Shape::Number { pos: p, n },
                                    color: self.color,
                                    width: self.width,
                                    font_size: self.font_size,
                                });
                            }
                            Tool::Eraser => {
                                let painter = ui.painter().clone();
                                self.erase_at(p, &painter);
                            }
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
                        self.selection =
                            Some(Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, bottom)));
                    }
                }
                match &self.sel_drag {
                    Some(SelDrag::New { .. }) => {}
                    Some(SelDrag::Move { start_ptr, orig }) => {
                        let dx = (p.x - start_ptr.x)
                            .clamp(screen.left() - orig.left(), screen.right() - orig.right());
                        let dy = (p.y - start_ptr.y)
                            .clamp(screen.top() - orig.top(), screen.bottom() - orig.bottom());
                        self.selection = Some(orig.translate(egui::vec2(dx, dy)));
                    }
                    Some(SelDrag::Resize { .. }) | None => {}
                }
                if self.drawing.is_some() {
                    if let Some(sel) = self.selection {
                        let cp = self.clamp_to_selection(p, sel);
                        if let Some(d) = &mut self.drawing {
                            d.current = cp;
                            if self.tool == Tool::Pen {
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
            self.snap_guides.clear();
            if let Some(drag) = self.sel_drag.take() {
                if let SelDrag::New { start } = drag {
                    let end = self.sel_drag_current;
                    let rect = Rect::from_two_pos(start, end);
                    if rect.width() > 4.0 && rect.height() > 4.0 {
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
        let cropped = crop_screenshot(&shot, screen, sel);
        self.pending_export = None;
        self.export_started = None;
        self.shot_result = None;
        self.shot_requested = false;

        // 导出前立刻藏起全屏覆盖层，让桌面先恢复实时画面；
        // 剪贴板写入 / PNG 编码 / 保存都在窗口隐藏后进行，避免“截图后再卡一下”。
        self.hide_window_now();
        let error: Option<String> = match kind {
            ExportKind::Copy => match Self::copy_to_clipboard(&cropped) {
                Ok(()) => {
                    if self.cfg.auto_save {
                        let _ = self.save_to_disk(&cropped);
                    }
                    self.close(ctx);
                    return;
                }
                Err(err) => Some(format!("复制失败：{err}")),
            },
            ExportKind::Save => match self.save_to_disk(&cropped) {
                Ok(_path) => {
                    self.close(ctx);
                    return;
                }
                Err(err) => Some(format!("保存失败：{err}")),
            },
            ExportKind::Pin => match self.spawn_pin(&cropped, sel) {
                Ok(()) => {
                    self.close(ctx);
                    return;
                }
                Err(err) => Some(format!("固定失败：{err}")),
            },
        };
        if let Some(err) = error {
            self.frozen = false;
            self.show_window_again();
            self.show_toast(err, true);
            ctx.request_repaint();
        }
    }

    fn hide_window_now(&mut self) {
        if self.hwnd_cache != 0 {
            if self.warm {
                // 热备：窗口留在原位，仅用 DWM cloak 隐藏，省掉搬移与重新布局。
                set_cloaked(self.hwnd_cache, true);
            } else {
                unsafe {
                    let _ = ShowWindow(HWND(self.hwnd_cache as *mut core::ffi::c_void), SW_HIDE);
                }
            }
        }
    }

    fn show_window_again(&mut self) {
        if self.hwnd_cache != 0 {
            let hwnd = self.hwnd_cache;
            if self.warm {
                let (x, y, w, h) = self.onscreen_geom;
                if w > 0 && h > 0 && self.phys_win != Some((x, y, w, h)) {
                    unsafe {
                        let _ = SetWindowPos(
                            HWND(hwnd as *mut core::ffi::c_void),
                            None,
                            x,
                            y,
                            w,
                            h,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    self.phys_win = Some((x, y, w, h));
                }
                set_cloaked(hwnd, false);
                self.active = true;
                self.focus_until = Some(Instant::now() + Duration::from_millis(900));
                unsafe {
                    let _ = SetForegroundWindow(HWND(hwnd as *mut core::ffi::c_void));
                }
            } else {
                unsafe {
                    let h = HWND(hwnd as *mut core::ffi::c_void);
                    let _ = ShowWindow(h, SW_SHOW);
                    let _ = SetForegroundWindow(h);
                }
            }
        }
    }

    /// 结束本次截图：冷启动关窗退出；热备模式把窗口搬回屏幕外待机并归还焦点，
    /// 窗口与进程保留给下一次热键复用（无重新 Show/销毁，无开窗/关窗动画、无首帧空窗）。
    fn close(&mut self, ctx: &egui::Context) {
        if self.warm {
            self.enter_idle(ctx);
        } else {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn enter_idle(&mut self, ctx: &egui::Context) {
        let hwnd = self.hwnd_cache;
        if hwnd != 0 {
            // 留在上次的显示器位置并 cloak，下次热键无需搬窗/重建布局。
            set_cloaked(hwnd, true);
        }
        self.reveal_pending = false;
        self.active = false;
        self.has_shot = false;
        self.frozen = false;
        self.editing = None;
        self.drawing = None;
        self.sel_drag = None;
        self.pending_export = None;
        self.export_started = None;
        self.shot_result = None;
        self.shot_requested = false;
        self.toast = None;
        self.toolbar_rect = Rect::NOTHING;
        self.focus_until = None;
        self.warm_busy.store(false, Ordering::SeqCst);
        if self.prev_foreground != 0 && self.prev_foreground != hwnd {
            unsafe {
                let _ = SetForegroundWindow(HWND(self.prev_foreground as *mut core::ffi::c_void));
            }
        }
        ctx.request_repaint();
    }

    /// 热备模式：取宿主投递的截图任务；尺寸/显示器变了先在屏幕外调整窗口，
    /// 等 eframe 按新尺寸布局后再应用。
    fn pump_warm_shot(&mut self, ui: &egui::Ui, ctx: &egui::Context, hwnd: isize) {
        if self.active || self.reveal_pending {
            return;
        }
        if self.pending_shot.is_none() {
            if let Ok(mut g) = self.shot_slot.lock() {
                self.pending_shot = g.take();
            }
        }
        let Some(shot) = self.pending_shot.take() else {
            return;
        };
        let _ = ui;
        self.apply_shot(ctx, hwnd, shot);
    }

    fn apply_shot(&mut self, ctx: &egui::Context, hwnd: isize, shot: WarmShot) {
        let WarmShot {
            origin,
            scale,
            image,
            mode,
            focus_rect,
        } = shot;
        let (w, h) = image.dimensions();
        // 截图数据 alpha 全不透明：走 premultiplied 构造省掉逐像素预乘
        let color =
            egui::ColorImage::from_rgba_premultiplied([w as usize, h as usize], image.as_raw());
        self.tex = ctx.load_texture("zephin_shot_bg", color, egui::TextureOptions::LINEAR);
        self.img = image;
        self.origin = origin;
        self.scale = scale;
        self.mode = mode;
        let logical = egui::vec2(w as f32 / scale.max(0.1), h as f32 / scale.max(0.1));
        self.windows = collect_windows(origin, scale, logical);
        self.smart_mode = if mode == OverlayMode::Record {
            SmartMode::Window
        } else {
            match self.cfg.smart_mode.as_str() {
                "window" => SmartMode::Window,
                "disabled" => SmartMode::Disabled,
                _ => SmartMode::SubElement,
            }
        };
        // 重置上一张截图残留的交互状态
        self.hover_window = None;
        self.smart_candidates.clear();
        self.smart_index = 0;
        self.smart_anim = None;
        self.smart_query_pos = None;
        self.smart_last_request = Instant::now() - Duration::from_secs(1);
        self.smart_settled = self.smart_mode != SmartMode::SubElement;
        self.smart_wait_since = Some(Instant::now());
        self.wheel_accum = 0.0;
        self.last_frame_at = Instant::now();
        self.snap_x.clear();
        self.snap_y.clear();
        self.snap_guides.clear();
        self.press_candidate = None;
        self.record_window = None;
        self.scroll_axis = ScrollAxis::Vertical;
        self.selection = if mode == OverlayMode::Fullscreen {
            Some(Rect::from_min_size(Pos2::ZERO, logical))
        } else {
            None
        };
        self.sel_drag = None;
        self.sel_drag_current = Pos2::ZERO;
        self.tool = Tool::Move;
        self.color = Color32::from_rgb(245, 34, 45);
        self.width = 4.0;
        self.font_size = 22.0;
        self.annotations.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.drawing = None;
        self.editing = None;
        self.edit_rect = Rect::NOTHING;
        self.next_number = 1;
        self.toolbar_rect = Rect::NOTHING;
        self.toast = None;
        self.pending_export = None;
        self.export_started = None;
        self.shot_result = None;
        self.shot_requested = false;
        self.frozen = false;
        self.has_shot = true;
        self.active = false;
        // 记住显示前的系统前景窗口，关闭时归还焦点
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() && fg.0 as isize != hwnd {
                self.prev_foreground = fg.0 as isize;
            }
        }
        if let Some(rect) = focus_rect {
            self.apply_focus_rect(rect);
        }
        // 热备显示路径：保持窗口原位并用 cloak 隐藏；只有分辨率/显示器变化时才在
        // cloak 期间搬移+改尺寸（多给一帧布局），内容就绪即直接解除 cloak 显形，
        // 不再等待 UIA 智能选区（异步到达后再更新选区高亮）。
        let target_geom = (origin.0, origin.1, w as i32, h as i32);
        self.onscreen_geom = target_geom;
        if hwnd != 0 {
            set_cloaked(hwnd, true);
            if self.phys_win != Some(target_geom) {
                unsafe {
                    let _ = SetWindowPos(
                        HWND(hwnd as *mut core::ffi::c_void),
                        None,
                        target_geom.0,
                        target_geom.1,
                        target_geom.2,
                        target_geom.3,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.phys_win = Some(target_geom);
                self.reveal_after = self.pass_no + 2;
            } else {
                self.reveal_after = self.pass_no + 1;
            }
        }
        self.reveal_pending = true;
        ctx.request_repaint();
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
                        let desired = (edit.font_size * edit.text.chars().count() as f32 + 32.0)
                            .clamp(90.0, 560.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut edit.text)
                                .frame(egui::Frame::NONE)
                                .desired_width(desired)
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
        if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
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
        let y = if below + TOOLBAR_H_EST <= screen.bottom() - 8.0 {
            below
        } else {
            (sel.top() - 12.0 - TOOLBAR_H_EST).max(screen.top() + 8.0)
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
        let colors = swatches();
        let mut width = self.width;
        let active_tool = self.tool;
        let active_color = self.color;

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
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            for tool in Tool::ALL {
                                let btn = if active_tool == tool {
                                    SoftButton::primary(tool.label())
                                } else {
                                    SoftButton::new(tool.label())
                                };
                                let resp = ui.add(
                                    btn.small().min_size(egui::vec2(52.0, 28.0)),
                                );
                                if resp
                                    .on_hover_text(format!("{}（{}）", tool.label(), tool.hint()))
                                    .clicked()
                                {
                                    clicked_tool = Some(tool);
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
                            ui.add_space(2.0);
                            tilt_slider(
                                ui,
                                "zephin_shot_width",
                                &mut width,
                                1.0..=20.0,
                                1.0,
                                108.0,
                                "px",
                            );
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
        self.width = width.clamp(1.0, 20.0);
        if let Some(tool) = clicked_tool {
            self.set_tool(tool);
        }
        if let Some(color) = clicked_color {
            self.color = color;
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
                Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_record {
            match self.spawn_record(screen) {
                Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_cancel {
            self.close(ctx);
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
                Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_record {
            match self.spawn_record(screen) {
                Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_cancel {
            self.close(ctx);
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
                Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                Err(err) => self.show_toast(err, true),
            }
        }
        if do_cancel {
            self.close(ctx);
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
        let hwnd = self.hwnd_cache_or_frame(frame);
        self.hwnd_cache = hwnd;
        if hwnd != 0 {
            crate::crosshair::install(hwnd);
        }
        self.pass_no = self.pass_no.wrapping_add(1);
        // 关闭本窗口的 DWM 打开/关闭过渡动画（否则窗口首次出现会有淡入/缩放动画）
        if !self.transitions_disabled && hwnd != 0 {
            disable_dwm_transitions(hwnd);
            self.transitions_disabled = true;
        }
        if self.warm {
            // 热备模式：窗口常驻屏幕外；收到新任务后在屏幕外画好新内容、等智能选区
            // 就绪，再把窗口整体搬到目标显示器上（瞬时显形，无 Show/动画/空窗）。
            self.pump_warm_shot(ui, &ctx, hwnd);
            if self.reveal_pending && hwnd != 0 && self.pass_no >= self.reveal_after {
                // 内容已在 cloak 下完成一帧 swap：立即显形，不等待 UIA。
                set_cloaked(hwnd, false);
                self.reveal_pending = false;
                self.active = true;
                self.focus_until = Some(Instant::now() + Duration::from_millis(900));
                ctx.send_viewport_cmd(ViewportCommand::Focus);
                unsafe {
                    let _ = SetForegroundWindow(HWND(hwnd as *mut core::ffi::c_void));
                }
                ctx.request_repaint();
            }
            if self.reveal_pending {
                ctx.request_repaint();
            }
            if !self.has_shot {
                // 热备待机（窗口在屏幕外）：不绘制
                return;
            }
        } else {
            // 冷启动首帧：窗口首次 Show 时先 cloak 挡住空白表面，等可见状态下完成一帧
            // swap + 智能选区就绪后再解除 → 无白帧、无渐变、无"先全屏后元素"的跳变。
            match self.cloak_phase {
                0 if hwnd != 0 => {
                    set_cloaked(hwnd, true);
                    self.cloak_phase = 1;
                }
                1 => {
                    self.cloak_phase = 2;
                    self.smart_wait_since.get_or_insert_with(Instant::now);
                    ctx.request_repaint();
                }
                2 if hwnd != 0 => {
                    let timed_out = self
                        .smart_wait_since
                        .is_some_and(|t| t.elapsed() > Duration::from_millis(280));
                    let settled = self.smart_settled
                        || self.smart_mode != SmartMode::SubElement
                        || self.selection.is_some()
                        || self.mode == OverlayMode::Fullscreen
                        || timed_out;
                    if settled {
                        set_cloaked(hwnd, false);
                        self.cloak_phase = 3;
                        ctx.request_repaint();
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(4));
                    }
                }
                _ => {}
            }
        }
        let screen = ui.max_rect().intersect(Rect::from_min_size(Pos2::ZERO, ui.max_rect().size()));
        if self.first_frame {
            self.first_frame = false;
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }

        self.poll_export(&ctx, screen);
        self.handle_keys(&ctx, screen);
        self.handle_pointer(ui, screen);
        self.update_smart_anim(&ctx, screen);
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let painter = ui.painter().clone();
        let full_uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
        let pointer_pos = ui
            .input(|i| i.pointer.hover_pos())
            .or_else(|| self.os_pointer(screen));

        // 背景截图 + 选区外压暗
        painter.rect_filled(screen, egui::CornerRadius::ZERO, Color32::BLACK);
        painter.image(self.tex.id(), screen, full_uv, Color32::WHITE);
        let current_cand = self.current_candidate(screen);
        let bright_region = if self.frozen {
            self.selection
        } else if let Some(SelDrag::New { start }) = &self.sel_drag {
            let end = ui
                .input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos()))
                .unwrap_or(*start);
            Some(Rect::from_two_pos(*start, end).intersect(screen))
        } else if let Some(sel) = self.selection {
            Some(sel)
        } else {
            self.smart_anim
        };
        // 冻结帧期间保持选区外压暗，避免导出读帧时整屏突然变亮闪一下
        painter.rect_filled(
            screen,
            egui::CornerRadius::ZERO,
            Color32::from_black_alpha(104),
        );
        if let Some(region) = bright_region {
            painter
                .with_clip_rect(region)
                .image(self.tex.id(), screen, full_uv, Color32::WHITE);
        }

        // 标注（裁剪在选区内）
        if let Some(sel) = self.selection {
            let clip = painter.with_clip_rect(sel);
            for ann in &self.annotations {
                ann.paint(&clip, &self.img, screen);
            }
            if let Some(d) = &self.drawing {
                if let Some(ann) = self.preview_annotation(d) {
                    ann.paint(&clip, &self.img, screen);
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
            if self.cfg.crosshair_guides {
                if let Some(p) = pointer_pos {
                    let over_tb = self.toolbar_rect.contains(p);
                    let on_sel_tool = self.tool != Tool::Move
                        && self
                            .selection
                            .map(|s| s.contains(p))
                            .unwrap_or(false);
                    if !over_tb && screen.contains(p) && (self.selection.is_none() || on_sel_tool) {
                        crate::crosshair::draw_guides(&painter, screen, p, 9.0);
                    }
                }
            }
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

        if !self.shown && self.has_shot && !self.warm {
            // 冷启动：窗口先隐藏渲染出第一帧，再显示（配合 cloak 避免白/黑闪屏）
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
        // 放大镜避让系统指针：偏移按系统光标实际尺寸（含高 DPI 放大后的光标）算，
        // 指针在热点右下方向占满 cursor 尺寸，镜头再让出 10pt，不再叠在指针上。
        let cursor_px = unsafe {
            GetSystemMetrics(SM_CXCURSOR).max(GetSystemMetrics(SM_CYCURSOR)) as f32
        };
        let offset = (cursor_px / self.scale.max(0.25)).max(24.0) + 10.0;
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

/// DWM cloak：让窗口对合成器不可见但仍是普通可见窗口（渲染/swap 正常进行），
/// 用来把「窗口显示」和「内容就绪」错开，避免首帧露白。
fn set_cloaked(hwnd: isize, cloak: bool) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let v = BOOL(i32::from(cloak));
        let _ = DwmSetWindowAttribute(
            HWND(hwnd as *mut core::ffi::c_void),
            DWMWA_CLOAK,
            &v as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// 关闭本窗口的 DWM 过渡动画（打开时的淡入/缩放、关闭时的淡出）。
/// 只影响该窗口，不改变系统全局动画设置。
fn disable_dwm_transitions(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let v = BOOL(1);
        let _ = DwmSetWindowAttribute(
            HWND(hwnd as *mut core::ffi::c_void),
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &v as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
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
