//! 滚动长截图核心：向目标窗口注入滚轮，逐帧抓取选区并按重叠行/列拼接，
//! 同时更新实时缩略预览（横向通过转置复用纵向算法）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::{imageops::FilterType, RgbaImage};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScrollAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Default)]
pub struct ScrollLive {
    pub generation: u64,
    pub preview: Option<RgbaImage>,
    pub frames: u32,
    pub width: u32,
    pub height: u32,
    pub status: String,
}

#[derive(Clone)]
pub struct ScrollParams {
    /// 选区中心的物理屏幕坐标（用于定位显示器与放置光标）
    pub center_abs: (i32, i32),
    /// 选区在显示器物理坐标中的归一化范围 (x0, y0, x1, y1)
    pub norm: (f32, f32, f32, f32),
    pub axis: ScrollAxis,
    pub interval_ms: u64,
    pub max_frames: u32,
    /// 目标顶层窗口句柄（由覆盖层选区中心处取得，0 表示运行时现找）
    pub target_hwnd: isize,
    pub cancel: Arc<AtomicBool>,
    pub live: Arc<Mutex<ScrollLive>>,
}

pub struct ScrollOutcome {
    pub image: RgbaImage,
    pub frames: u32,
    pub detail: String,
}

const MAX_EXTENT: u32 = 8000;
const PREVIEW_MAX_W: u32 = 264;
const PREVIEW_MAX_H: u32 = 340;

fn update_live(
    params: &ScrollParams,
    canvas: &[u8],
    w: u32,
    h: u32,
    frames: u32,
    status: &str,
) {
    let raw_img = match RgbaImage::from_raw(w, h, canvas.to_vec()) {
        Some(i) => i,
        None => return,
    };
    let oriented = match params.axis {
        ScrollAxis::Vertical => raw_img,
        ScrollAxis::Horizontal => transpose_image(&raw_img),
    };
    let (ow, oh) = oriented.dimensions();
    let scale = (PREVIEW_MAX_W as f32 / ow.max(1) as f32)
        .min(PREVIEW_MAX_H as f32 / oh.max(1) as f32)
        .min(1.0);
    let pw = ((ow as f32 * scale).round() as u32).max(1);
    let ph = ((oh as f32 * scale).round() as u32).max(1);
    let preview = image::imageops::resize(&oriented, pw, ph, FilterType::Triangle);
    if let Ok(mut g) = params.live.lock() {
        g.generation = g.generation.wrapping_add(1);
        g.preview = Some(preview);
        g.frames = frames;
        g.width = ow;
        g.height = oh;
        g.status = status.to_string();
    }
}


/// 解析滚动目标顶层窗口：优先使用覆盖层按选区中心选出的窗口句柄（避免刚关闭的
/// 覆盖层被 `WindowFromPoint` 命中），失效时用光标下 `WindowFromPoint →
/// GetAncestor(GA_ROOT)` 现找；始终排除本进程自身窗口。
#[cfg(windows)]
fn resolve_target_window(hint: isize, point: (i32, i32)) -> isize {
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
        WindowFromPoint,
    };
    let my_pid = std::process::id();
    let external = |h: isize| -> bool {
        if h == 0 {
            return false;
        }
        unsafe {
            let hwnd = HWND(h as *mut core::ffi::c_void);
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            pid != 0 && pid != my_pid
        }
    };
    unsafe {
        if external(hint) {
            let root = GetAncestor(HWND(hint as *mut core::ffi::c_void), GA_ROOT);
            let root = root.0 as isize;
            return if external(root) { root } else { hint };
        }
        let under = WindowFromPoint(POINT {
            x: point.0,
            y: point.1,
        });
        if !under.0.is_null() {
            let root = GetAncestor(under, GA_ROOT);
            let root = if root.0.is_null() { under } else { root };
            let root = root.0 as isize;
            if external(root) {
                return root;
            }
        }
        let fg = GetForegroundWindow();
        let fg = fg.0 as isize;
        if external(fg) {
            return fg;
        }
    }
    0
}

/// 确保目标顶层窗口处于前台并把光标放回选区内，避免滚轮落到滚动工具窗自己身上。
#[cfg(windows)]
fn ensure_target_foreground(target: isize, point: (i32, i32)) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{
        AttachThreadInput, GetCurrentThreadId,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MENU, keybd_event,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
        SetCursorPos, SetForegroundWindow,
    };
    if target == 0 {
        return false;
    }
    unsafe {
        let hwnd = HWND(target as *mut core::ffi::c_void);
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        if GetForegroundWindow() == hwnd {
            return true;
        }
        // 需要重新夺回前台时把光标放回选区内，确保滚轮落在目标窗口
        let _ = SetCursorPos(point.0, point.1);
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() == hwnd {
            return true;
        }
        // 后台进程直接 SetForegroundWindow 会被前台锁拒绝：先 AttachThreadInput
        let fg = GetForegroundWindow();
        let current_tid = GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        if fg_tid != 0 && fg_tid != current_tid {
            let _ = AttachThreadInput(fg_tid, current_tid, true);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(fg_tid, current_tid, false);
        }
        if GetForegroundWindow() == hwnd {
            return true;
        }
        // 仍失败时注入一次 Alt 按下/抬起解除系统前台锁定
        keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        GetForegroundWindow() == hwnd
    }
}

#[cfg(not(windows))]
fn resolve_target_window(_hint: isize, _point: (i32, i32)) -> isize {
    0
}

#[cfg(not(windows))]
fn ensure_target_foreground(_target: isize, _point: (i32, i32)) -> bool {
    false
}

pub fn capture_scrolling(params: &ScrollParams) -> Result<ScrollOutcome, String> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, VK_ESCAPE, mouse_event,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

    let monitor = xcap::Monitor::from_point(params.center_abs.0, params.center_abs.1)
        .or_else(|_| {
            let mut all = xcap::Monitor::all()?;
            if all.is_empty() {
                return Err(xcap::XCapError::new("no monitor"));
            }
            Ok(all.remove(0))
        })
        .map_err(|e| format!("定位显示器失败: {e}"))?;

    let grab = || -> Result<RgbaImage, String> {
        let full = monitor.capture_image().map_err(|e| format!("抓屏失败: {e}"))?;
        crop_normalized(&full, params.norm)
    };

    std::thread::sleep(Duration::from_millis(200));
    let mut orig_cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut orig_cursor);
        // 先把光标放到选区中心，后续 WindowFromPoint 与滚轮都落在这块区域内
        let _ = SetCursorPos(params.center_abs.0, params.center_abs.1);
    }
    let target = resolve_target_window(params.target_hwnd, params.center_abs);
    if target == 0 {
        unsafe {
            let _ = SetCursorPos(orig_cursor.x, orig_cursor.y);
        }
        return Err("未找到可滚动的目标窗口".into());
    }
    if !ensure_target_foreground(target, params.center_abs) {
        unsafe {
            let _ = SetCursorPos(orig_cursor.x, orig_cursor.y);
        }
        return Err("无法激活目标窗口，滚动截图中止".into());
    }

    let result = (|| -> Result<ScrollOutcome, String> {
        let first_orient = grab()?;
        let first = match params.axis {
            ScrollAxis::Vertical => first_orient,
            ScrollAxis::Horizontal => transpose_image(&first_orient),
        };
        let w = first.width();
        let h = first.height();
        if w < 8 || h < 24 {
            return Err("选区太小，无法滚动截图".into());
        }
        let mut canvas: Vec<u8> = first.as_raw().clone();
        let mut total_extent = h;
        let mut prev = first;
        let mut frames = 1u32;
        let mut unchanged = 0u32;
        let mut detail = "达到最大页数".to_string();
        update_live(params, &canvas, w, total_extent, frames, "准备滚动…");
        let interval = Duration::from_millis(params.interval_ms.clamp(120, 1000));
        let wheel_delta = match params.axis {
            ScrollAxis::Vertical => -240,
            ScrollAxis::Horizontal => 240,
        };

        for _step in 0..params.max_frames {
            if params.cancel.load(Ordering::Relaxed)
                || unsafe { ((GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16) & 0x8000) != 0 }
            {
                if frames <= 1 {
                    return Err("已取消滚动截图".into());
                }
                detail = "已停止，保留当前内容".into();
                break;
            }
            if total_extent + 16 > MAX_EXTENT {
                detail = "达到最大长度限制".into();
                break;
            }
            update_live(
                params,
                &canvas,
                w,
                total_extent,
                frames,
                &format!("正在滚动拼接… 第 {} 帧", frames + 1),
            );
            // 注入前确认目标窗口仍在前面（用户可能切走窗口或工具窗意外抢到前台）
            if !ensure_target_foreground(target, params.center_abs) {
                if frames <= 1 {
                    return Err("目标窗口失去焦点，滚动截图中止".into());
                }
                detail = "目标窗口失去焦点，已停止".into();
                break;
            }
            // 向下/向右滚动（滚轮事件落到当前前台的目标窗口）
            unsafe {
                if params.axis == ScrollAxis::Horizontal {
                    mouse_event(MOUSEEVENTF_HWHEEL, 0, 0, wheel_delta, 0);
                } else {
                    mouse_event(MOUSEEVENTF_WHEEL, 0, 0, wheel_delta, 0);
                }
            }
            std::thread::sleep(interval);
            let next_raw = grab()?;
            let next = match params.axis {
                ScrollAxis::Vertical => next_raw,
                ScrollAxis::Horizontal => transpose_image(&next_raw),
            };
            if next.dimensions() != (w, h) {
                detail = "显示器尺寸变化，已停止".into();
                break;
            }
            if row_diff(&prev, &next, 0) <= 1.8 {
                std::thread::sleep(Duration::from_millis(260));
                let again_raw = grab()?;
                let again = match params.axis {
                    ScrollAxis::Vertical => again_raw,
                    ScrollAxis::Horizontal => transpose_image(&again_raw),
                };
                if again.dimensions() != (w, h) || row_diff(&prev, &again, 0) <= 1.8 {
                    unchanged += 1;
                    if unchanged >= 2 || frames > 1 {
                        detail = "页面未继续滚动，已到底部".into();
                        break;
                    }
                    continue;
                }
                if let Some((shift, cost)) = best_shift(&prev, &again) {
                    if cost <= 10.0 && shift >= 2 && total_extent + shift <= MAX_EXTENT {
                        let src_start = (h - shift) as usize;
                        if append_rows(&mut canvas, &again, src_start, shift as usize) {
                            total_extent += shift;
                            frames += 1;
                            prev = again;
                            unchanged = 0;
                            continue;
                        }
                    }
                }
                unchanged += 1;
                if unchanged >= 2 {
                    detail = "无法识别重叠区域，已停止".into();
                    break;
                }
                continue;
            }
            match best_shift(&prev, &next) {
                Some((shift, cost)) if cost <= 10.0 && shift >= 2 && shift < h => {
                    if total_extent + shift > MAX_EXTENT {
                        detail = "达到最大长度限制".into();
                        break;
                    }
                    let src_start = (h - shift) as usize;
                    if append_rows(&mut canvas, &next, src_start, shift as usize) {
                        total_extent += shift;
                        frames += 1;
                        prev = next;
                        unchanged = 0;
                    } else {
                        detail = "拼接失败".into();
                        break;
                    }
                }
                _ => {
                    unchanged += 1;
                    if unchanged >= 2 {
                        detail = "无法识别重叠区域，已停止".into();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(260));
                }
            }
        }
        let raw = RgbaImage::from_raw(w, total_extent, canvas)
            .ok_or_else(|| "生成长图失败".to_string())?;
        update_live(params, raw.as_raw(), w, total_extent, frames, "完成");
        let image = match params.axis {
            ScrollAxis::Vertical => raw,
            ScrollAxis::Horizontal => transpose_image(&raw),
        };
        Ok(ScrollOutcome {
            image,
            frames,
            detail,
        })
    })();

    unsafe {
        let _ = SetCursorPos(orig_cursor.x, orig_cursor.y);
    }
    result
}

fn transpose_image(img: &RgbaImage) -> RgbaImage {
    let (w, h) = img.dimensions();
    let src = img.as_raw();
    let mut out = vec![0u8; src.len()];
    let dst_stride = h as usize * 4;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let si = (y * w as usize + x) * 4;
            let di = (x * h as usize + y) * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    let _ = dst_stride;
    RgbaImage::from_raw(h, w, out).unwrap_or_else(|| RgbaImage::new(1, 1))
}

fn crop_normalized(img: &RgbaImage, norm: (f32, f32, f32, f32)) -> Result<RgbaImage, String> {
    let (iw, ih) = img.dimensions();
    let x0 = (norm.0.clamp(0.0, 1.0) * iw as f32).round() as u32;
    let y0 = (norm.1.clamp(0.0, 1.0) * ih as f32).round() as u32;
    let x1 = (norm.2.clamp(0.0, 1.0) * iw as f32).round().max(x0 as f32 + 1.0) as u32;
    let y1 = (norm.3.clamp(0.0, 1.0) * ih as f32).round().max(y0 as f32 + 1.0) as u32;
    let x1 = x1.min(iw);
    let y1 = y1.min(ih);
    if x1 <= x0 || y1 <= y0 {
        return Err("裁剪区域为空".into());
    }
    Ok(image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image())
}

/// 比较 prev[s..h] 与 next[0..h-s] 的平均通道差（越小越相似）。
fn row_diff(prev: &RgbaImage, next: &RgbaImage, shift: u32) -> f64 {
    let (pw, ph) = prev.dimensions();
    let (nw, nh) = next.dimensions();
    if shift >= ph || shift >= nh {
        return 255.0;
    }
    let rows = (ph - shift).min(nh - shift).min(nh);
    if rows < 8 {
        return 255.0;
    }
    let w = pw.min(nw);
    let col_step = (w / 40).max(1) as usize;
    let row_step = (rows / 18).max(1);
    let pb = prev.as_raw();
    let nb = next.as_raw();
    let p_stride = pw as usize * 4;
    let n_stride = nw as usize * 4;
    let mut sum = 0u64;
    let mut count = 0u64;
    let mut r = 0u32;
    while r < rows {
        let pr = (shift + r) as usize;
        let nr = r as usize;
        let mut x = 0usize;
        while x < w as usize {
            let i1 = pr * p_stride + x * 4;
            let i2 = nr * n_stride + x * 4;
            sum += (pb[i1] as i32 - nb[i2] as i32).unsigned_abs() as u64;
            sum += (pb[i1 + 1] as i32 - nb[i2 + 1] as i32).unsigned_abs() as u64;
            sum += (pb[i1 + 2] as i32 - nb[i2 + 2] as i32).unsigned_abs() as u64;
            count += 3;
            x += col_step;
        }
        r += row_step;
    }
    if count == 0 {
        255.0
    } else {
        sum as f64 / count as f64
    }
}

fn best_shift(prev: &RgbaImage, next: &RgbaImage) -> Option<(u32, f64)> {
    let h = prev.height().min(next.height());
    if h < 48 {
        return None;
    }
    let max_s = (h.saturating_sub(24)).min(h * 9 / 10);
    if max_s < 2 {
        return None;
    }
    let mut best: Option<(u32, f64)> = None;
    for s in 2..=max_s {
        let d = row_diff(prev, next, s);
        if best.map_or(true, |b| d < b.1) {
            best = Some((s, d));
        }
    }
    best
}

/// 把 src 从 start_row 开始的 rows 行追加到 canvas 底部。
fn append_rows(canvas: &mut Vec<u8>, src: &RgbaImage, start_row: usize, rows: usize) -> bool {
    let (sw, sh) = src.dimensions();
    if start_row + rows > sh as usize || sw == 0 {
        return false;
    }
    let raw = src.as_raw();
    let stride = sw as usize * 4;
    let start = start_row * stride;
    let end = start + rows * stride;
    if end > raw.len() {
        return false;
    }
    canvas.extend_from_slice(&raw[start..end]);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_image(w: u32, h: u32, seed: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let h1 = y
                    .wrapping_mul(2654435761)
                    .wrapping_add(x.wrapping_mul(40503))
                    .wrapping_add(seed.wrapping_mul(97));
                let v = (h1 >> 16) as u8;
                let v2 = (h1 >> 8) as u8;
                let v3 = h1 as u8;
                img.put_pixel(x, y, image::Rgba([v, v2, v3, 255]));
            }
        }
        img
    }

    #[test]
    fn best_shift_finds_vertical_scroll_offset() {
        let full = pattern_image(48, 140, 5);
        let prev = image::imageops::crop_imm(&full, 0, 0, 48, 100).to_image();
        let next = image::imageops::crop_imm(&full, 0, 27, 48, 100).to_image();
        let (shift, cost) = best_shift(&prev, &next).expect("应检测到滚动偏移");
        assert!((shift as i32 - 27).abs() <= 1, "shift={shift}");
        assert!(cost < 1.0, "cost={cost}");
        assert!(row_diff(&prev, &next, 0) > 10.0);
    }

    #[test]
    fn append_rows_extends_canvas() {
        let a = pattern_image(16, 20, 1);
        let b = pattern_image(16, 20, 2);
        let mut canvas = a.as_raw().clone();
        assert!(append_rows(&mut canvas, &b, 15, 5));
        assert_eq!(canvas.len(), 16 * 25 * 4);
        let b_raw = b.as_raw();
        assert_eq!(&canvas[16 * 20 * 4..], &b_raw[15 * 16 * 4..]);
    }

    #[test]
    fn transpose_roundtrip() {
        let img = pattern_image(12, 20, 3);
        let back = transpose_image(&transpose_image(&img));
        assert_eq!(img.dimensions(), back.dimensions());
        assert_eq!(img.as_raw(), back.as_raw());
    }
}
