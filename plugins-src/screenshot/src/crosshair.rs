//! 覆盖层十字准星：高对比度自绘光标（白芯 + 黑描边，按 DPI 生成原生 HCURSOR）
//! + 绘制用全屏十字参考线 + 强制前台窗口辅助。
//!
//! 背景：覆盖层窗口改为预热窗口/离屏搬运后，winit 不再可靠地应用
//! `set_cursor_icon(Crosshair)`；且系统 `IDC_CROSS` 是纯黑细线，在深色/压暗的
//! 截图上几乎看不见。这里直接子类化覆盖层窗口的 WndProc，在 `WM_SETCURSOR`
//! 中返回自绘十字光标，并每帧主动 `SetCursor`。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use eframe::egui::{Color32, Painter, Pos2, Rect, Stroke};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallWindowProcW, CreateIconIndirect, DefWindowProcW, DestroyIcon,
    GetForegroundWindow, GetWindowThreadProcessId, ICONINFO, IDC_ARROW, IDC_CROSS, LoadCursorW,
    SetCursor, SetForegroundWindow, SetWindowLongPtrW, GWLP_WNDPROC,
    HCURSOR, HICON, WM_SETCURSOR, WNDPROC,
};

static CROSSHAIR_ACTIVE: AtomicBool = AtomicBool::new(false);
static PREV_PROC: AtomicIsize = AtomicIsize::new(0);
static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
static CUSTOM_CURSOR: AtomicIsize = AtomicIsize::new(0);

/// 生成高对比度十字准星光标（白芯 + 黑描边，中心留空），返回 HCURSOR。
/// 失败时回退到系统 IDC_CROSS。
fn build_crosshair_cursor() -> Option<HCURSOR> {
    unsafe {
        let dpi = GetDpiForSystem().max(96) as f32;
        let scale = dpi / 96.0;
        let size = ((32.0 * scale).round() as i32).clamp(24, 96);
        let n = size as usize;
        let c = n as f32 / 2.0;
        // 中心留空半径、白芯半宽、黑描边外沿半径（像素）
        let gap = (2.2 * scale).max(2.0);
        let core = (0.85 * scale).max(0.8);
        let outline = core + (1.0 * scale).max(1.0);

        let mut bgra = vec![0u8; n * n * 4];
        for y in 0..n {
            for x in 0..n {
                let dx = x as f32 + 0.5 - c;
                let dy = y as f32 + 0.5 - c;
                let on_h = dx.abs() >= gap && dy.abs() <= outline;
                let on_v = dy.abs() >= gap && dx.abs() <= outline;
                if !(on_h || on_v) {
                    continue;
                }
                let dist = if on_h && on_v {
                    dy.abs().min(dx.abs())
                } else if on_h {
                    dy.abs()
                } else {
                    dx.abs()
                };
                let (b, g, r, a) = if dist <= core {
                    (255u8, 255u8, 255u8, 255u8)
                } else {
                    (0u8, 0u8, 0u8, 235u8)
                };
                let i = (y * n + x) * 4;
                bgra[i] = b;
                bgra[i + 1] = g;
                bgra[i + 2] = r;
                bgra[i + 3] = a;
            }
        }

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // 自顶向下
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm_color: HBITMAP =
            CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return None;
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        // AND 掩码全 0（使用 alpha 通道决定可见性）
        let mask_stride = ((n + 15) / 16) * 2;
        let mask_bits = vec![0u8; mask_stride * n];
        let hbm_mask: HBITMAP = CreateBitmap(
            size,
            size,
            1,
            1,
            Some(mask_bits.as_ptr() as *const core::ffi::c_void),
        );
        if hbm_mask.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return None;
        }

        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: (n / 2) as u32,
            yHotspot: (n / 2) as u32,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon: HICON = CreateIconIndirect(&info).ok()?;
        let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
        if icon.0.is_null() {
            return None;
        }
        Some(HCURSOR(icon.0))
    }
}

fn crosshair_cursor() -> Option<HCURSOR> {
    let cached = CUSTOM_CURSOR.load(Ordering::Relaxed);
    if cached != 0 {
        return Some(HCURSOR(cached as *mut core::ffi::c_void));
    }
    let cursor = match build_crosshair_cursor() {
        Some(c) => Some(c),
        None => unsafe { LoadCursorW(None, IDC_CROSS).ok() },
    }?;
    let raw = cursor.0 as isize;
    if CUSTOM_CURSOR
        .compare_exchange(0, raw, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = unsafe { DestroyIcon(HICON(cursor.0)) };
        let cur = CUSTOM_CURSOR.load(Ordering::Relaxed);
        return if cur != 0 {
            Some(HCURSOR(cur as *mut core::ffi::c_void))
        } else {
            None
        };
    }
    Some(cursor)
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
    // 预生成光标，避免首次 WM_SETCURSOR 时构造位图造成一顿
    let _ = crosshair_cursor();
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
    } else if !active && was {
        // 离开覆盖层/关闭时恢复系统箭头，避免十字残留在桌面上
        unsafe {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        }
    }
}

/// 强制把覆盖层窗口切到前台/获得键盘焦点。
/// 预热窗口不经过加亮显示，Windows 前台锁会拒绝普通 SetForegroundWindow，
/// 这里用 AttachThreadInput 临时挂到当前前台线程再切换。
pub fn force_foreground(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let target = HWND(hwnd as *mut core::ffi::c_void);
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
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
        let _ = SetActiveWindow(target);
        let _ = SetFocus(Some(target));
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

/// 绘制全屏十字参考线（水平 + 垂直），在指针处留出空隙。
/// 白芯 + 黑描边，亮/暗背景都清晰可见。
pub fn draw_guides(painter: &Painter, screen: Rect, pointer: Pos2, gap: f32) {
    let shadow = Stroke::new(3.0, Color32::from_black_alpha(130));
    let core = Stroke::new(1.0, Color32::from_white_alpha(235));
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
        if (b.x - a.x).abs() + (b.y - a.y).abs() > 1.0 {
            painter.line_segment([a, b], shadow);
            painter.line_segment([a, b], core);
        }
    }
}
