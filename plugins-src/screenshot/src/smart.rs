//! 智能自动框选：参考上游 `snow-ui-selector` 的 Windows UI Automation 实现。
//! 使用缓存请求（ControlView + BoundingRectangle/IsOffscreen/ControlType/Name）从目标窗口根元素
//! 沿命中子元素下钻；当同尺寸的结构容器（Chromium/Electron 常见的冗余 Pane/Group 叶子）
//! 没有更深层细节时回溯到前一个同边界兄弟。返回「最深元素 → 父级」的矩形路径（不含窗口根）。

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct SmartCandidate {
    /// 物理屏幕坐标 (left, top, width, height)
    pub rect: (i32, i32, i32, i32),
    pub label: String,
}

struct Req {
    seq: u64,
    hwnd: isize,
    x: i32,
    y: i32,
}

struct Reply {
    seq: u64,
    candidates: Vec<SmartCandidate>,
}

pub struct SmartSelector {
    tx: mpsc::Sender<Req>,
    slot: Arc<Mutex<Option<Reply>>>,
    next_seq: u64,
    last_consumed: u64,
}

impl SmartSelector {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Req>();
        let slot: Arc<Mutex<Option<Reply>>> = Arc::new(Mutex::new(None));
        let slot_worker = slot.clone();
        std::thread::Builder::new()
            .name("zephin-shot-uia".into())
            .spawn(move || worker(rx, slot_worker))
            .ok();
        Self {
            tx,
            slot,
            next_seq: 0,
            last_consumed: 0,
        }
    }

    pub fn request(&mut self, hwnd: isize, x: i32, y: i32) {
        self.next_seq += 1;
        let _ = self.tx.send(Req {
            seq: self.next_seq,
            hwnd,
            x,
            y,
        });
    }

    /// 取回最新一次请求的结果（若已就绪）。
    pub fn poll(&mut self) -> Option<Vec<SmartCandidate>> {
        let mut guard = self.slot.lock().ok()?;
        let reply = guard.as_ref()?;
        if reply.seq != self.next_seq || reply.seq <= self.last_consumed {
            return None;
        }
        let seq = reply.seq;
        let candidates = reply.candidates.clone();
        *guard = None;
        self.last_consumed = seq;
        Some(candidates)
    }
}

impl Drop for SmartSelector {
    fn drop(&mut self) {
        // 释放发送端会让工作线程退出；线程为 detached，不影响覆盖层退出。
    }
}

fn worker(rx: mpsc::Receiver<Req>, slot: Arc<Mutex<Option<Reply>>>) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        };
        use windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation2};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let automation: Option<IUIAutomation2> = unsafe {
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()
        };
        let provider = automation.as_ref().map(build_provider);

        while let Ok(mut req) = rx.recv() {
            // 只处理最新请求，丢弃排队中的过期光标位置
            while let Ok(newer) = rx.try_recv() {
                req = newer;
            }
            let mut out: Vec<SmartCandidate> = Vec::new();
            if req.hwnd != 0 {
                if let (Some(automation), Some((uia, request))) = (&automation, &provider) {
                    unsafe {
                        let _ = automation.SetConnectionTimeout(220);
                        let _ = automation.SetTransactionTimeout(220);
                        out = query_path(uia, request, HWND(req.hwnd as *mut core::ffi::c_void), req.x, req.y);
                    }
                }
            }
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(Reply {
                    seq: req.seq,
                    candidates: out,
                });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (rx, slot);
    }
}

#[cfg(windows)]
fn build_provider(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation2,
) -> (
    windows::Win32::UI::Accessibility::IUIAutomation,
    windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
) {
    use windows::Win32::UI::Accessibility::{
        AutomationElementMode_Full, IUIAutomation, TreeScope, TreeScope_Children, TreeScope_Element,
        UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_IsOffscreenPropertyId,
        UIA_NamePropertyId,
    };
    let uia: IUIAutomation = automation.clone().into();
    let request = unsafe { uia.CreateCacheRequest() }.expect("创建 UIA 缓存请求失败");
    unsafe {
        let _ = request.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0));
        if let Ok(cond) = uia.ControlViewCondition() {
            let _ = request.SetTreeFilter(&cond);
        }
        let _ = request.SetAutomationElementMode(AutomationElementMode_Full);
        let _ = request.AddProperty(UIA_BoundingRectanglePropertyId);
        let _ = request.AddProperty(UIA_IsOffscreenPropertyId);
        let _ = request.AddProperty(UIA_ControlTypePropertyId);
        let _ = request.AddProperty(UIA_NamePropertyId);
    }
    (uia, request)
}

#[cfg(windows)]
fn query_path(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    request: &windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
    hwnd: windows::Win32::Foundation::HWND,
    px: i32,
    py: i32,
) -> Vec<SmartCandidate> {
    unsafe {
        let Ok(root) = uia.ElementFromHandleBuildCache(hwnd, request) else {
            return Vec::new();
        };
        let root_rect = root.CachedBoundingRectangle().unwrap_or_default();
        let point = windows::Win32::Foundation::POINT { x: px, y: py };
        let chain = walk(&root, root_rect, String::new(), point, 0, request);

        // chain 为「根 → 最深」；反转为「最深 → 根子级」，过滤根窗口矩形、重复矩形和过小元素。
        let mut out: Vec<SmartCandidate> = Vec::new();
        let root_w = (root_rect.right - root_rect.left).max(1);
        let root_h = (root_rect.bottom - root_rect.top).max(1);
        let mut last: Option<windows::Win32::Foundation::RECT> = None;
        for (rect, label) in chain.into_iter().skip(1).rev() {
            if let Some(prev) = last {
                if same_rect(prev, rect) {
                    continue;
                }
            }
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w < 8 || h < 8 {
                continue;
            }
            // 与窗口几乎同尺寸的容器由覆盖层统一追加为「窗口」候选，避免重复一档
            let near_window = (rect.left - root_rect.left).abs() <= 12
                && (rect.top - root_rect.top).abs() <= 12
                && (rect.right - root_rect.right).abs() <= 12
                && (rect.bottom - root_rect.bottom).abs() <= 12;
            let covers_window = w >= root_w - 24 && h >= root_h - 24;
            if near_window || covers_window {
                continue;
            }
            out.push(SmartCandidate {
                rect: (rect.left, rect.top, w, h),
                label,
            });
            last = Some(rect);
            if out.len() >= 12 {
                break;
            }
        }
        out
    }
}

/// 沿包含光标的子元素下钻（返回「当前元素 → 最深」链）。
/// 选择顺序与上游一致：优先取 UIA 顺序最靠后的命中子元素；若它是与父元素同边界的结构容器
/// 且内部没有产生任何新矩形（Chromium 等窗口的冗余 Pane/Group 叶子），则回溯尝试前一个
/// 同边界兄弟，直到找到真正含内容的分支。
#[cfg(windows)]
fn walk(
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    rect: windows::Win32::Foundation::RECT,
    label: String,
    point: windows::Win32::Foundation::POINT,
    depth: usize,
    request: &windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
) -> Vec<(windows::Win32::Foundation::RECT, String)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::Accessibility::IUIAutomationElement;

    const MAX_DEPTH: usize = 48;
    const MAX_CHILDREN_PER_LEVEL: usize = 600;
    const PANE: i32 = 50033;
    const GROUP: i32 = 50026;

    let mut chain = vec![(rect, label)];
    if depth >= MAX_DEPTH {
        return chain;
    }
    let Ok(updated) = (unsafe { element.BuildUpdatedCache(request) }) else {
        return chain;
    };
    let Ok(children) = (unsafe { updated.GetCachedChildren() }) else {
        return chain;
    };
    let count = unsafe { children.Length() }
        .ok()
        .unwrap_or(0)
        .clamp(0, MAX_CHILDREN_PER_LEVEL as i32);
    if count == 0 {
        return chain;
    }
    struct Hit {
        index: i32,
        rect: RECT,
        label: String,
        structural: bool,
    }
    let mut matches: Vec<Hit> = Vec::new();
    for i in 0..count {
        let Some(child) = (unsafe { children.GetElement(i) }).ok() else {
            continue;
        };
        let Ok(r) = (unsafe { child.CachedBoundingRectangle() }) else {
            continue;
        };
        if r.right <= r.left || r.bottom <= r.top {
            continue;
        }
        if point.x < r.left || point.x >= r.right || point.y < r.top || point.y >= r.bottom {
            continue;
        }
        if unsafe { child.CachedIsOffscreen() }
            .map(|b| b.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let kind = unsafe { child.CachedControlType() }
            .map(|k| k.0)
            .unwrap_or(0);
        let structural = kind == PANE || kind == GROUP;
        let name = unsafe { child.CachedName() }
            .map(|b| b.display().to_string())
            .unwrap_or_default();
        let name: String = name.trim().chars().take(24).collect();
        matches.push(Hit {
            index: i,
            rect: r,
            label: name,
            structural,
        });
    }

    for m in matches.iter().rev() {
        let Some(child): Option<IUIAutomationElement> = (unsafe { children.GetElement(m.index) }).ok() else {
            continue;
        };
        let child_chain = walk(&child, m.rect, m.label.clone(), point, depth + 1, request);
        // 子分支是否带来了比当前元素更细的矩形（更深层或不同边界）
        let has_detail = !same_rect(m.rect, rect)
            || child_chain.iter().skip(1).any(|(r, _)| !same_rect(*r, rect));
        if m.structural && same_rect(m.rect, rect) && !has_detail {
            // 冗余结构叶子/容器：回溯尝试前一个命中兄弟
            continue;
        }
        chain.extend(child_chain);
        return chain;
    }
    chain
}

#[cfg(windows)]
fn same_rect(a: windows::Win32::Foundation::RECT, b: windows::Win32::Foundation::RECT) -> bool {
    (a.left - b.left).abs() <= 3
        && (a.top - b.top).abs() <= 3
        && (a.right - b.right).abs() <= 3
        && (a.bottom - b.bottom).abs() <= 3
}

