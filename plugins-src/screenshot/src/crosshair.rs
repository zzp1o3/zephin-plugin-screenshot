//! 覆盖层十字准星：原生 `HCURSOR`（不依赖 winit 的光标状态机）+ 绘制用十字参考线。
//!
//! 背景：覆盖层窗口改为预热窗口/离屏搬运后，winit 不再可靠地应用
//! `set_cursor_icon(Crosshair)`（截图与录屏共用同一覆盖层，一起丢失）。
//! 这里直接子类化覆盖层窗口的 WndProc，在 `WM_SETCURSOR` 中返回系统十字光标，
//! 并在每帧主动 `SetCursor`，保证窗口移动/无鼠标进入事件时也能立刻显示。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use eframe::egui::{Color32, Painter, Pos2, Rect, Stroke};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, IDC_CROSS, LoadCursorW, SetCursor, SetWindowLongPtrW,
    GWLP_WNDPROC, HCURSOR, WM_SETCURSOR, WNDPROC,
};

static CROSSHAIR_ACTIVE: AtomicBool = AtomicBool::new(false);
static PREV_PROC: AtomicIsize = AtomicIsize::new(0);
static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);

fn crosshair_cursor() -> Option<HCURSOR> {
    unsafe { LoadCursorW(None, IDC_CROSS).ok() }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_SETCURSOR && CROSSHAIR_ACTIVE.load(Ordering::Relaxed) {
        if let Some(cur) = crosshair_cursor() {
            unsafe {
                SetCursor(Some(cur));
            }
            return LRESULT(1);
        }
    }
    let raw = PREV_PROC.load(Ordering::Relaxed);
    let prev: WNDPROC = unsafe { std::mem::transmute(raw) };
    if let Some(f) = prev {
        unsafe { CallWindowProcW(Some(f), hwnd, msg, wparam, lparam) }
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

/// 给某个覆盖层窗口安装光标子类。同一 hwnd 只安装一次；hwnd 变化时重新安装。
pub fn install(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    if SUBCLASSED_HWND.load(Ordering::Relaxed) == hwnd {
        return;
    }
    let hwnd_raw = HWND(hwnd as *mut core::ffi::c_void);
    let new_proc = subclass_proc as *const () as isize;
    let prev = unsafe { SetWindowLongPtrW(hwnd_raw, GWLP_WNDPROC, new_proc) };
    PREV_PROC.store(prev, Ordering::Relaxed);
    SUBCLASSED_HWND.store(hwnd, Ordering::Relaxed);
}

/// 切换当前是否使用十字准星光标。`true` 时立即 SetCursor，不等下一次 WM_SETCURSOR。
pub fn set_active(active: bool) {
    let was = CROSSHAIR_ACTIVE.swap(active, Ordering::Relaxed);
    if active && !was {
        if let Some(cur) = crosshair_cursor() {
            unsafe {
                SetCursor(Some(cur));
            }
        }
    }
}

/// 绘制全屏十字参考线（水平 + 垂直），在指针处留出空隙。
/// 白芯 + 黑描边，亮/暗背景都清晰可见。
pub fn draw_guides(painter: &Painter, screen: Rect, pointer: Pos2, gap: f32) {
    let shadow = Stroke::new(3.0, Color32::from_black_alpha(110));
    let core = Stroke::new(1.0, Color32::from_white_alpha(230));
    let gap = gap.max(4.0);
    let segments = [
        (
            Pos2::new(screen.left(), pointer.y),
            Pos2::new(pointer.x - gap, pointer.y),
        ),
        (
            Pos2::new(pointer.x + gap, pointer.y),
            Pos2::new(screen.right(), pointer.y),
        ),
        (
            Pos2::new(pointer.x, screen.top()),
            Pos2::new(pointer.x, pointer.y - gap),
        ),
        (
            Pos2::new(pointer.x, pointer.y + gap),
            Pos2::new(pointer.x, screen.bottom()),
        ),
    ];
    for (a, b) in segments {
        if (b.x - a.x).abs() + (b.y - b.y).abs() > 1.0 {
            painter.line_segment([a, b], shadow);
            painter.line_segment([a, b], core);
        }
    }
}
