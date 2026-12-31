//! 覆盖层十字准星：直接使用系统十字准星光标（LoadCursorW IDC_CROSS）。
//! 子类化窗口 WndProc 拦截 WM_SETCURSOR 并主动 SetCursor，避免预热窗口搬运后
//! winit 光标状态机不生效；另提供强制前台窗口辅助。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallWindowProcW, DefWindowProcW, GetForegroundWindow,
    GetWindowThreadProcessId, IDC_ARROW, IDC_CROSS, LoadCursorW, SetCursor, SetForegroundWindow,
    SetWindowLongPtrW, GWLP_WNDPROC, HCURSOR, WM_SETCURSOR, WNDPROC,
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

/// 切换当前是否使用系统十字准星光标。`true` 时立即 SetCursor。
pub fn set_active(active: bool) {
    let was = CROSSHAIR_ACTIVE.swap(active, Ordering::Relaxed);
    if active && !was {
        if let Some(cur) = crosshair_cursor() {
            unsafe {
                SetCursor(Some(cur));
            }
        }
    } else if !active && was {
        unsafe {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        }
    }
}

/// 强制把覆盖层窗口切到前台/获得键盘焦点（预热窗口不经过加亮显示，前台锁会拒绝普通 SetForegroundWindow）。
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
