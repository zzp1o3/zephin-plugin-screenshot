//! Zephin 截图插件主进程：JSON-RPC 2.0 over stdio 与宿主通信；
//! 收到截图命令后拉起独立的 `--overlay` 子进程（独立 eframe 事件循环），
//! 固定到屏幕时由 overlay 再拉起 `--pin` 子进程。

mod annot;
mod audio;
mod cursor;
mod ocr;
mod overlay;
mod pin;
mod recorder;
mod scroll;
mod scrollwin;
mod smart;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

pub(crate) const PLUGIN_ID: &str = "com.zephin.screenshot";

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ShotConfig {
    pub save_dir: String,
    pub auto_save: bool,
    pub delay_secs: f64,
    pub data_dir: String,
    #[serde(default = "default_rec_fps")]
    pub record_fps: u32,
    #[serde(default = "default_rec_format")]
    pub record_format: String,
    #[serde(default = "default_rec_countdown")]
    pub record_countdown: f64,
    #[serde(default = "default_rec_mouse")]
    pub record_mouse: bool,
    #[serde(default = "default_rec_audio")]
    pub record_audio: String,
    #[serde(default = "default_smart_mode")]
    pub smart_mode: String,
    #[serde(default = "default_scroll_interval")]
    pub scroll_interval_ms: u32,
    #[serde(default = "default_ocr_model")]
    pub ocr_model: String,
    #[serde(default)]
    pub shared_dir: String,
}

fn default_ocr_model() -> String {
    "small".to_string()
}

fn default_smart_mode() -> String {
    "window_sub_element".to_string()
}
fn default_scroll_interval() -> u32 {
    380
}

fn default_rec_fps() -> u32 {
    30
}
fn default_rec_format() -> String {
    "mp4".to_string()
}
fn default_rec_countdown() -> f64 {
    3.0
}
fn default_rec_mouse() -> bool {
    true
}
fn default_rec_audio() -> String {
    "none".to_string()
}

impl Default for ShotConfig {
    fn default() -> Self {
        Self {
            save_dir: String::new(),
            auto_save: false,
            delay_secs: 0.0,
            data_dir: String::new(),
            record_fps: 30,
            record_format: "mp4".to_string(),
            record_countdown: 3.0,
            record_mouse: true,
            record_audio: "none".to_string(),
            smart_mode: "window_sub_element".to_string(),
            scroll_interval_ms: 380,
            ocr_model: "small".to_string(),
            shared_dir: String::new(),
        }
    }
}

#[derive(Clone)]
struct Settings {
    save_dir: String,
    auto_save: bool,
    delay_sec: f64,
    data_dir: PathBuf,
    record_fps: u32,
    record_format: String,
    record_countdown: f64,
    record_mouse: bool,
    record_audio: String,
    smart_mode: String,
    scroll_interval_ms: u32,
    ocr_model: String,
    shared_dir: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            save_dir: String::new(),
            auto_save: false,
            delay_sec: 0.0,
            data_dir: PathBuf::from("."),
            record_fps: 30,
            record_format: "mp4".to_string(),
            record_countdown: 3.0,
            record_mouse: true,
            record_audio: "none".to_string(),
            smart_mode: "window_sub_element".to_string(),
            scroll_interval_ms: 380,
            ocr_model: "small".to_string(),
            shared_dir: PathBuf::from("shared"),
        }
    }
}

impl Settings {
    fn from_value(v: &Value) -> Self {
        let mut s = Self::default();
        s.save_dir = v
            .get("save_dir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        s.auto_save = v.get("auto_save").and_then(Value::as_bool).unwrap_or(false);
        s.delay_sec = v
            .get("delay_sec")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .clamp(0.0, 30.0);
        s.record_fps = v
            .get("rec_fps")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(15, 60) as u32;
        s.record_format = match v.get("rec_format").and_then(Value::as_str) {
            Some("gif") => "gif".to_string(),
            _ => "mp4".to_string(),
        };
        s.record_countdown = v
            .get("rec_countdown")
            .and_then(Value::as_f64)
            .unwrap_or(3.0)
            .clamp(0.0, 5.0);
        s.record_mouse = v
            .get("rec_mouse")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        s.record_audio = match v.get("rec_audio").and_then(Value::as_str) {
            Some("system") => "system".to_string(),
            Some("mic") => "mic".to_string(),
            Some("both") => "both".to_string(),
            _ => "none".to_string(),
        };
        s.smart_mode = match v.get("smart_mode").and_then(Value::as_str) {
            Some("window") => "window".to_string(),
            Some("disabled") => "disabled".to_string(),
            _ => "window_sub_element".to_string(),
        };
        s.scroll_interval_ms = v
            .get("scroll_interval_ms")
            .and_then(Value::as_u64)
            .unwrap_or(380)
            .clamp(120, 1000) as u32;
        s.ocr_model = match v.get("ocr_model").and_then(Value::as_str) {
            Some("tiny") => "tiny".to_string(),
            _ => "small".to_string(),
        };
        s
    }

    fn resolved_save_dir(&self) -> PathBuf {
        let raw = self.save_dir.trim();
        if raw.is_empty() {
            default_save_dir()
        } else {
            PathBuf::from(expand_env(raw))
        }
    }

    fn shot_config(&self) -> ShotConfig {
        ShotConfig {
            save_dir: self.resolved_save_dir().display().to_string(),
            auto_save: self.auto_save,
            delay_secs: self.delay_sec,
            data_dir: self.data_dir.display().to_string(),
            record_fps: self.record_fps,
            record_format: self.record_format.clone(),
            record_countdown: self.record_countdown,
            record_mouse: self.record_mouse,
            record_audio: self.record_audio.clone(),
            smart_mode: self.smart_mode.clone(),
            scroll_interval_ms: self.scroll_interval_ms,
            ocr_model: self.ocr_model.clone(),
            shared_dir: self.shared_dir.display().to_string(),
        }
    }
}

/// 复制 RGBA 图片到系统剪贴板（带重试，部分剪贴板占用场景首次会失败）。
pub(crate) fn copy_rgba_to_clipboard(img: &image::RgbaImage) -> Result<(), String> {
    use std::borrow::Cow;
    let mut last_err = String::new();
    for _ in 0..3 {
        let result = arboard::Clipboard::new().and_then(|mut clipboard| {
            clipboard.set_image(arboard::ImageData {
                width: img.width() as usize,
                height: img.height() as usize,
                bytes: Cow::Owned(img.as_raw().clone()),
            })
        });
        match result {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = err.to_string();
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
        }
    }
    Err(last_err)
}

/// 将 RGBA 图片保存为 PNG 到指定目录（空 = 默认保存目录），返回最终路径。
pub(crate) fn save_rgba_png(
    img: &image::RgbaImage,
    save_dir_raw: &str,
    prefix: &str,
) -> Result<String, String> {
    let raw = save_dir_raw.trim();
    let dir = if raw.is_empty() {
        default_save_dir()
    } else {
        PathBuf::from(expand_env(raw))
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建保存目录失败: {e}"))?;
    let base = chrono::Local::now()
        .format(&format!("{prefix}_%Y%m%d_%H%M%S"))
        .to_string();
    let mut path = dir.join(format!("{base}.png"));
    let mut n = 1u32;
    while path.exists() {
        path = dir.join(format!("{base}_{n}.png"));
        n += 1;
    }
    img.save_with_format(&path, image::ImageFormat::Png)
        .map_err(|e| format!("写入图片失败: {e}"))?;
    Ok(path.display().to_string())
}

/// 默认保存目录：`%USERPROFILE%\Pictures\Screenshots`。
pub(crate) fn default_save_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Pictures").join("Screenshots")
}

/// 展开 `%VAR%` 形式的环境变量。
pub(crate) fn expand_env(value: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(end) = chars[i + 1..].iter().position(|c| *c == '%') {
                let name: String = chars[i + 1..i + 1 + end].iter().collect();
                if !name.is_empty() {
                    if let Some(v) = std::env::var_os(&name) {
                        out.push_str(&v.to_string_lossy());
                        i = i + end + 2;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(windows)]
pub(crate) struct InstanceGuard {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
pub(crate) struct InstanceGuard;

#[cfg(windows)]
fn instance_mutex_name(kind: &str) -> Vec<u16> {
    format!(r"Local\ZephinScreenshot.{kind}.Instance")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// 取得某类子进程的单实例互斥体；已有实例运行时返回 None。
#[cfg(windows)]
pub(crate) fn acquire_instance(kind: &str) -> Option<InstanceGuard> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    let name = instance_mutex_name(kind);
    unsafe {
        let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard { handle })
    }
}

#[cfg(not(windows))]
pub(crate) fn acquire_instance(_kind: &str) -> Option<InstanceGuard> {
    Some(InstanceGuard)
}

/// 探测某类子进程是否仍在运行（不创建新互斥体）。
#[cfg(windows)]
fn instance_active(kind: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    let name = instance_mutex_name(kind);
    unsafe {
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) {
            Ok(handle) => {
                let _ = CloseHandle(handle);
                true
            }
            Err(_) => false,
        }
    }
}

#[cfg(windows)]
fn create_kill_job() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    unsafe {
        let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .is_ok();
        if !ok {
            let _ = CloseHandle(job);
            return None;
        }
        Some(job)
    }
}

#[cfg(windows)]
fn assign_child_to_job(job: windows::Win32::Foundation::HANDLE, child: &Child) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::AssignProcessToJobObject;
    unsafe {
        let handle = HANDLE(child.as_raw_handle() as *mut core::ffi::c_void);
        AssignProcessToJobObject(job, handle).is_ok()
    }
}

#[cfg(windows)]
fn job_active_processes(job: windows::Win32::Foundation::HANDLE) -> u32 {
    use windows::Win32::System::JobObjects::{
        JobObjectBasicAccountingInformation, QueryInformationJobObject,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    };
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    let ok = unsafe {
        QueryInformationJobObject(
            Some(job),
            JobObjectBasicAccountingInformation,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            None,
        )
        .is_ok()
    };
    if ok { info.ActiveProcesses } else { 0 }
}

/// 常驻预热覆盖层进程：stdin 写 `shot <mode>` 触发，stdout 收 `idle` 表示空闲。
struct WarmProc {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    /// 与覆盖层进程共享的忙碌标志（stdout `idle` 行复位）
    busy: Arc<AtomicBool>,
}

struct Runner {
    settings: Settings,
    children: Vec<Child>,
    warm: Option<WarmProc>,
    #[cfg(windows)]
    job: Option<windows::Win32::Foundation::HANDLE>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.kill_warm();
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(job);
            }
        }
    }
}

impl Runner {
    fn new() -> Self {
        let mut settings = Settings::default();
        if let Ok(dir) = std::env::var("ZEPHIN_SHARED_DIR") {
            if !dir.trim().is_empty() {
                settings.shared_dir = PathBuf::from(dir);
            }
        }
        Self {
            settings,
            children: Vec::new(),
            warm: None,
            #[cfg(windows)]
            job: create_kill_job(),
        }
    }

    fn poll_children(&mut self) {
        self.children.retain_mut(|child| match child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => false,
        });
        if let Some(w) = self.warm.as_mut() {
            if matches!(w.child.try_wait(), Ok(Some(_)) | Err(_)) {
                self.warm = None;
            }
        }
    }

    fn kill_children(&mut self) {
        self.kill_warm();
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            // 子进程（含 overlay 再拉起的 --record/--scroll/--pin/ffmpeg）都在同一 Job 里，
            // 终止 Job 即按进程树一起结束，再等待并回收直接子进程与作业内残留进程。
            unsafe {
                let _ = windows::Win32::System::JobObjects::TerminateJobObject(job, 1);
            }
            for child in &mut self.children {
                let _ = child.wait();
            }
            self.children.clear();
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline && job_active_processes(job) > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(job);
            }
            self.job = create_kill_job();
            return;
        }
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.children.clear();
    }

    /// 启动常驻预热覆盖层进程（隐藏待命；不用 cloak、不搬窗）。
    fn spawn_warm(&mut self) -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Ok(cfg_json) = self.shot_cfg_json() else {
            return false;
        };
        let mut cmd = Command::new(exe);
        cmd.arg("--overlay")
            .arg("region")
            .arg("--warm")
            .env("ZEPHIN_SHOT_CFG", cfg_json)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        #[cfg(windows)]
        if let Some(job) = self.job {
            if !assign_child_to_job(job, &child) {
                eprintln!("Zephin 截图: 无法将预热进程加入作业对象");
            }
        }
        let stdin = child.stdin.take();
        let busy = Arc::new(AtomicBool::new(false));
        // stdout 监听：覆盖层每次回到待命打印 `idle`，这里同步忙碌状态
        if let Some(stdout) = child.stdout.take() {
            let busy_flag = busy.clone();
            std::thread::spawn(move || {
                use std::io::BufRead;
                for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.trim() == "idle" {
                        busy_flag.store(false, Ordering::SeqCst);
                    }
                }
            });
        }
        self.warm = Some(WarmProc { child, stdin, busy });
        true
    }

    fn ensure_warm(&mut self) {
        self.poll_children();
        if self.warm.is_none() {
            self.spawn_warm();
        }
    }

    fn kill_warm(&mut self) {
        if let Some(mut w) = self.warm.take() {
            drop(w.stdin.take());
            let _ = w.child.kill();
            let _ = w.child.wait();
        }
    }

    /// 把一次截图任务交给常驻预热进程；Err("busy")=上一张还没结束，其他=回退冷启动。
    fn warm_shot(&mut self, mode: &str) -> Result<(), &'static str> {
        self.ensure_warm();
        let Some(w) = self.warm.as_mut() else {
            return Err("dead");
        };
        if w.busy.load(Ordering::SeqCst) {
            return Err("busy");
        }
        let line = format!("shot {mode}\n");
        let ok = match w.stdin.as_mut() {
            Some(si) => si.write_all(line.as_bytes()).and_then(|_| si.flush()).is_ok(),
            None => false,
        };
        if !ok {
            self.kill_warm();
            return Err("dead");
        }
        w.busy.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn shot_cfg_json(&self) -> Result<String, String> {
        let cfg = self.settings.shot_config();
        serde_json::to_string(&json!({
            "save_dir": cfg.save_dir,
            "auto_save": cfg.auto_save,
            "delay_secs": cfg.delay_secs,
            "data_dir": cfg.data_dir,
            "record_fps": cfg.record_fps,
            "record_format": cfg.record_format,
            "record_countdown": cfg.record_countdown,
            "record_mouse": cfg.record_mouse,
            "record_audio": cfg.record_audio,
            "smart_mode": cfg.smart_mode,
            "scroll_interval_ms": cfg.scroll_interval_ms,
            "ocr_model": cfg.ocr_model,
            "shared_dir": cfg.shared_dir,
        }))
        .map_err(|e| e.to_string())
    }

    fn spawn_overlay(&mut self, mode: &str) -> Result<String, String> {
        self.poll_children();
        if !self.children.is_empty() {
            return Ok("截图窗口已打开".into());
        }
        #[cfg(windows)]
        if mode == "record" && instance_active("Record") {
            return Ok("录屏已在进行中".into());
        }
        #[cfg(windows)]
        if mode == "scroll" && instance_active("Scroll") {
            return Ok("滚动截图已在进行中".into());
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败: {e}"))?;
        let cfg_json = self.shot_cfg_json()?;
        let mut cmd = Command::new(exe);
        cmd.arg("--overlay")
            .arg(mode)
            .env("ZEPHIN_SHOT_CFG", cfg_json)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| format!("启动截图窗口失败: {e}"))?;
        #[cfg(windows)]
        if let Some(job) = self.job {
            if !assign_child_to_job(job, &child) {
                eprintln!("Zephin 截图: 无法将子进程加入作业对象");
            }
        }
        self.children.push(child);
        Ok(match mode {
            "fullscreen" => "整屏截图已启动".into(),
            "record" => "录屏选区已启动，框选/点击窗口后点「录制」".into(),
            "scroll" => "滚动长截图已启动，选择区域后自动滚动拼接".into(),
            "focused" => "聚焦窗口截图已启动".into(),
            "last" => "上次选区截图已启动".into(),
            _ => "截图已启动，拖动选择区域".into(),
        })
    }

    /// 优先把任务交给常驻预热进程；预热不可用/已忙时回退冷启动。
    fn warm_or_spawn(&mut self, mode: &str, ok_msg: &str) -> Value {
        self.poll_children();
        if !self.children.is_empty() {
            return json!({ "ok": true, "message": "截图窗口已打开" });
        }
        match self.warm_shot(mode) {
            Ok(()) => json!({ "ok": true, "message": ok_msg }),
            Err("busy") => json!({ "ok": true, "message": "截图窗口已打开" }),
            Err(_) => match self.spawn_overlay(mode) {
                Ok(message) => json!({ "ok": true, "message": message }),
                Err(err) => json!({ "ok": false, "message": err }),
            },
        }
    }

    fn invoke(&mut self, command: &str, args: &Value) -> Value {
        match command {
            "capture" => self.warm_or_spawn("region", "截图已启动，拖动选择区域"),
            "capture_fullscreen" => self.warm_or_spawn("fullscreen", "整屏截图已启动"),
            "capture_focused_window" => self.warm_or_spawn("focused", "聚焦窗口截图已启动"),
            "capture_last_selection" => self.warm_or_spawn("last", "上次选区截图已启动"),
            "record" => match self.spawn_overlay("record") {
                Ok(message) => json!({ "ok": true, "message": message }),
                Err(err) => json!({ "ok": false, "message": err }),
            },
            "scroll_capture" => match self.spawn_overlay("scroll") {
                Ok(message) => json!({ "ok": true, "message": message }),
                Err(err) => json!({ "ok": false, "message": err }),
            },
            "history_shots" => history_list(&self.settings, true),
            "history_recs" => history_list(&self.settings, false),
            "history_shots_action" => history_action(&self.settings, true, args),
            "history_recs_action" => history_action(&self.settings, false, args),
            "selftest" => selftest_json(&self.settings),
            other => json!({ "ok": false, "message": format!("未知命令: {other}") }),
        }
    }
}

fn history_meta_path(settings: &Settings, shots: bool) -> PathBuf {
    settings
        .data_dir
        .join("history")
        .join(if shots { "shots.json" } else { "recs.json" })
}

fn history_read(settings: &Settings, shots: bool) -> Vec<Value> {
    std::fs::read_to_string(history_meta_path(settings, shots))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn history_list(settings: &Settings, shots: bool) -> Value {
    let arr = history_read(settings, shots);
    let items: Vec<Value> = arr
        .iter()
        .take(60)
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            let path = item.get("path").and_then(Value::as_str).unwrap_or("");
            if !path.is_empty() && !std::path::Path::new(path).exists() {
                return None;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(if shots { "截图" } else { "录屏" });
            let time = item.get("time").and_then(Value::as_str).unwrap_or("");
            let mut subtitle = time.to_string();
            if shots {
                if let (Some(w), Some(h)) = (
                    item.get("w").and_then(Value::as_u64),
                    item.get("h").and_then(Value::as_u64),
                ) {
                    subtitle = format!("{time} · {w}×{h}");
                }
            }
            // 是否只是历史副本（未保存到用户保存目录）：有 stored 字段则看它是否非空，
            // 旧格式条目没有 stored 字段，path 本身就是历史副本。
            let copy_only = match item.get("stored") {
                Some(Value::String(s)) => !s.is_empty(),
                Some(_) => true,
                None => true,
            };
            let description = if shots && copy_only {
                "未保存到保存目录（历史副本）".to_string()
            } else {
                path.to_string()
            };
            Some(json!({
                "id": id,
                "title": title,
                "subtitle": subtitle,
                "description": description,
                "status": if shots { "截图" } else { "录屏" },
                "status_kind": "info",
                "preview": if shots { path } else { "" },
            }))
        })
        .collect();
    json!({ "items": items })
}

fn history_action(settings: &Settings, shots: bool, args: &Value) -> Value {
    let item = args.get("item").and_then(Value::as_str).unwrap_or("");
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    if item.is_empty() || action.is_empty() {
        return json!({ "ok": false, "message": "缺少历史条目或操作" });
    }
    let mut arr = history_read(settings, shots);
    let Some(pos) = arr
        .iter()
        .position(|x| x.get("id").and_then(Value::as_str) == Some(item))
    else {
        return json!({ "ok": false, "message": "历史记录不存在" });
    };
    let path = arr[pos]
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match action {
        "copy" => {
            if !shots {
                return json!({ "ok": false, "message": "仅截图支持复制" });
            }
            match image::open(&path) {
                Ok(img) => match copy_rgba_to_clipboard(&img.to_rgba8()) {
                    Ok(()) => json!({ "ok": true, "message": "已复制历史截图到剪贴板" }),
                    Err(err) => json!({ "ok": false, "message": format!("复制失败：{err}") }),
                },
                Err(err) => json!({ "ok": false, "message": format!("读取图片失败：{err}") }),
            }
        }
        "open" => {
            if !std::path::Path::new(&path).exists() {
                return json!({ "ok": false, "message": "文件已不存在" });
            }
            let spawned = if shots {
                Command::new("explorer").arg(&path).spawn()
            } else {
                Command::new("explorer").arg(format!("/select,{path}")).spawn()
            };
            match spawned {
                Ok(_) => json!({ "ok": true, "message": "已打开" }),
                Err(err) => json!({ "ok": false, "message": format!("打开失败：{err}") }),
            }
        }
        "delete" => {
            // 仅清理历史副本（stored）；已保存到用户保存目录的文件只移除历史条目，不删除用户文件。
            // 旧格式条目没有 stored 字段，path 本身就是历史副本，照旧删除。
            match arr[pos].get("stored") {
                Some(stored) => {
                    if let Some(s) = stored.as_str() {
                        if !s.is_empty() {
                            let _ = std::fs::remove_file(s);
                        }
                    }
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
            arr.remove(pos);
            let meta = history_meta_path(settings, shots);
            if let Some(parent) = meta.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&meta, Value::Array(arr).to_string());
            json!({ "ok": true, "message": "已删除历史记录" })
        }
        other => json!({ "ok": false, "message": format!("未知操作：{other}") }),
    }
}

fn selftest_json(settings: &Settings) -> Value {
    let monitors = xcap::Monitor::all()
        .map(|list| list.len())
        .unwrap_or(0);
    json!({
        "ok": monitors > 0,
        "monitors": monitors,
        "save_dir": settings.resolved_save_dir().display().to_string(),
        "exe": std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
    })
}

fn respond_result(id: &Value, result: Value) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    println!("{msg}");
    let _ = std::io::stdout().flush();
}

fn respond_error(id: &Value, code: i32, message: &str) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    println!("{msg}");
    let _ = std::io::stdout().flush();
}

fn run_server() -> i32 {
    let mut runner = Runner::new();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(120)) {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let has_id = msg.get("id").is_some();
                match method {
                    "initialize" => {
                        if let Some(dir) = params.get("data_dir").and_then(Value::as_str) {
                            if !dir.trim().is_empty() {
                                runner.settings.data_dir = PathBuf::from(dir);
                            }
                        }
                        if let Some(shared) = params.get("shared_dir").and_then(Value::as_str) {
                            if !shared.trim().is_empty() {
                                runner.settings.shared_dir = PathBuf::from(shared);
                            }
                        }
                        if let Some(settings) = params.get("settings") {
                            let data_dir = runner.settings.data_dir.clone();
                            let shared_dir = runner.settings.shared_dir.clone();
                            runner.settings = Settings::from_value(settings);
                            runner.settings.data_dir = data_dir;
                            runner.settings.shared_dir = shared_dir;
                        }
                        // 配置就绪后启动常驻预热覆盖层（隐藏待命，不用 cloak/不搬窗）
                        runner.ensure_warm();
                        if has_id {
                            respond_result(
                                &id,
                                json!({
                                    "ok": true,
                                    "protocol_version": 1,
                                    "plugin_id": PLUGIN_ID,
                                    "version": env!("CARGO_PKG_VERSION")
                                }),
                            );
                        }
                    }
                    "activate" => {
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                    }
                    "deactivate" => {
                        runner.kill_children();
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                    }
                    "settings_changed" => {
                        if let Some(settings) = params.get("settings") {
                            let data_dir = runner.settings.data_dir.clone();
                            let shared_dir = runner.settings.shared_dir.clone();
                            runner.settings = Settings::from_value(settings);
                            runner.settings.data_dir = data_dir;
                            runner.settings.shared_dir = shared_dir;
                        }
                        // 配置变化：重启预热进程以带上新配置
                        runner.kill_warm();
                        runner.ensure_warm();
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                    }
                    "invoke" => {
                        let command = params
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let args = params.get("args").cloned().unwrap_or(Value::Null);
                        let result = runner.invoke(command, &args);
                        if has_id {
                            respond_result(&id, result);
                        }
                    }
                    "shutdown" => {
                        runner.kill_children();
                        if has_id {
                            respond_result(&id, json!({ "ok": true }));
                        }
                        break;
                    }
                    _ => {
                        if has_id {
                            respond_error(&id, -32601, &format!("Method not found: {method}"));
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => runner.poll_children(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                runner.kill_children();
                break;
            }
        }
    }
    runner.kill_children();
    0
}

fn selftest_cli() -> i32 {
    let mut runner = Runner::new();
    let result = runner.invoke("selftest", &Value::Null);
    println!("{result}");
    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        0
    } else {
        2
    }
}

fn main() {
    // 覆盖层/固定窗进程需要按物理像素对齐屏幕坐标。
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--overlay") => {
            let warm = args.iter().any(|a| a == "--warm");
            overlay::run_overlay(args.get(1).map(String::as_str).unwrap_or("region"), warm)
        }
        Some("--pin") => pin::run_pin(&args[1..]),
        Some("--record") => recorder::run_record(&args[1..]),
        Some("--scroll") => scrollwin::run_scroll(&args[1..]),
        Some("--selftest") => selftest_cli(),
        _ => run_server(),
    };
    std::process::exit(code);
}
