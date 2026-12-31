//! 录屏进程（`--record ...`）：xcap 采集帧 → ffmpeg 编码 MP4/GIF，
//! 同时显示一个不录入画面的置顶控制条（倒计时 / 暂停 / 继续 / 停止）。

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, CornerRadius, Layout, Pos2, Rect, Stroke, StrokeKind, ViewportCommand};
use zephin_ui::theme::palette;
use zephin_ui::widgets::SoftButton;

use crate::{default_save_dir, expand_env};

const BAR_TITLE: &str = "Zephin 录制控制条";
const BORDER_TITLE: &str = "Zephin 录制边框";

#[derive(Clone)]
enum RecState {
    Countdown {
        started: Instant,
        total: f64,
    },
    Recording {
        started: Instant,
        paused_at: Option<Instant>,
        paused_total: Duration,
    },
    Finishing,
    Done {
        path: String,
    },
    Error {
        message: String,
    },
}

struct Shared {
    state: Mutex<RecState>,
    pause: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
}

fn set_state(shared: &Shared, state: RecState) {
    if let Ok(mut g) = shared.state.lock() {
        *g = state;
    }
}

fn spawn_ffmpeg(args: &[String]) -> Result<Child, String> {
    let try_spawn = |program: &str| -> std::io::Result<Child> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn()
    };
    let mut last_err = String::new();
    let mut candidates = vec!["ffmpeg".to_string()];
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("ffmpeg.exe")
                .display()
                .to_string(),
        );
    }
    candidates.push(r"C:\ffmpeg\bin\ffmpeg.exe".to_string());
    for candidate in candidates {
        match try_spawn(&candidate) {
            Ok(child) => return Ok(child),
            Err(err) => last_err = format!("{candidate}: {err}"),
        }
    }
    Err(format!(
        "未找到 ffmpeg（请安装并加入 PATH）：{last_err}"
    ))
}

fn build_output_path(save_dir_raw: &str, format: &str) -> Result<PathBuf, String> {
    let raw = save_dir_raw.trim();
    let dir = if raw.is_empty() {
        default_save_dir()
    } else {
        PathBuf::from(expand_env(raw))
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建保存目录失败: {e}"))?;
    let base = chrono::Local::now()
        .format("Record_%Y%m%d_%H%M%S")
        .to_string();
    let ext = if format == "gif" { "gif" } else { "mp4" };
    let mut path = dir.join(format!("{base}.{ext}"));
    let mut n = 1u32;
    while path.exists() {
        path = dir.join(format!("{base}_{n}.{ext}"));
        n += 1;
    }
    Ok(path)
}

fn temp_sibling(path: &PathBuf, suffix: &str) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Record".to_string());
    path.with_file_name(format!("{stem}.{suffix}"))
}

fn mux_audio(
    video_tmp: &PathBuf,
    wavs: &[(PathBuf, String)],
    final_path: &PathBuf,
) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        video_tmp.display().to_string(),
    ];
    for (p, _) in wavs {
        args.push("-i".into());
        args.push(p.display().to_string());
    }
    let final_str = final_path.display().to_string();
    if wavs.len() == 1 {
        for a in [
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-af",
            "aresample=48000,aformat=channel_layouts=stereo",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
        ] {
            args.push(a.into());
        }
    } else {
        for a in [
            "-filter_complex",
            "[1:a]aresample=48000,aformat=channel_layouts=stereo[a1];[2:a]aresample=48000,aformat=channel_layouts=stereo[a2];[a1][a2]amix=inputs=2:duration=longest[aout]",
            "-map",
            "0:v:0",
            "-map",
            "[aout]",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
        ] {
            args.push(a.into());
        }
    }
    args.push(final_str);
    let mut child = spawn_ffmpeg(&args)?;
    drop(child.stdin.take());
    let status = child.wait().map_err(|e| format!("等待混流失败: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg 退出码 {}", status.code().unwrap_or(-1)))
    }
}

fn worker(
    shared: Arc<Shared>,
    region_abs: (i32, i32, u32, u32),
    fps: u32,
    format: String,
    save_dir: String,
    countdown: f64,
    window_hwnd: isize,
    rec_mouse: bool,
    rec_audio: String,
) {
    // 倒计时
    let countdown_start = Instant::now();
    while (countdown_start.elapsed().as_secs_f64()) < countdown {
        if shared.abort.load(Ordering::Relaxed) {
            set_state(&shared, RecState::Error { message: "已取消录制".into() });
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    if shared.abort.load(Ordering::Relaxed) {
        set_state(&shared, RecState::Error { message: "已取消录制".into() });
        return;
    }

    let path = match build_output_path(&save_dir, &format) {
        Ok(p) => p,
        Err(err) => {
            set_state(&shared, RecState::Error { message: err });
            return;
        }
    };
    let (sx, sy, sw, sh) = region_abs;
    let width = sw.max(2);
    let height = sh.max(2);
    // 仅当选区完整落在某一块显示器内时才可用该显示器的 xcap 录制；
    // 跨屏或越出单显示器边界时改走全局虚拟屏物理坐标逐帧裁剪。
    let containing_monitor = xcap::Monitor::all().ok().and_then(|list| {
        list.into_iter().find(|m| {
            let (Ok(mx), Ok(my), Ok(mw), Ok(mh)) =
                (m.x(), m.y(), m.width(), m.height())
            else {
                return false;
            };
            let mx2 = mx.saturating_add(mw as i32);
            let my2 = my.saturating_add(mh as i32);
            sx >= mx
                && sy >= my
                && sx + width as i32 <= mx2
                && sy + height as i32 <= my2
        })
    });
    let size_str = format!("{width}x{height}");
    let fps_str = fps.to_string();
    let want_audio = format != "gif"
        && matches!(rec_audio.as_str(), "system" | "mic" | "both");
    let video_tmp = if want_audio {
        temp_sibling(&path, "video.tmp.mp4")
    } else {
        path.clone()
    };
    let path_str = video_tmp.display().to_string();
    let args: Vec<String> = if format == "gif" {
        vec![
            "-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
            "-f".into(), "rawvideo".into(),
            "-pixel_format".into(), "rgba".into(),
            "-video_size".into(), size_str.clone(),
            "-framerate".into(), fps_str.clone(),
            "-i".into(), "-".into(),
            "-vf".into(), "fps=12,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse".into(),
            "-loop".into(), "0".into(),
            path_str.clone(),
        ]
    } else {
        vec![
            "-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
            "-f".into(), "rawvideo".into(),
            "-pixel_format".into(), "rgba".into(),
            "-video_size".into(), size_str.clone(),
            "-framerate".into(), fps_str.clone(),
            "-i".into(), "-".into(),
            "-an".into(),
            "-c:v".into(), "libx264".into(),
            "-preset".into(), "ultrafast".into(),
            "-crf".into(), "20".into(),
            "-pix_fmt".into(), "yuv420p".into(),
            "-vf".into(), "pad=ceil(iw/2)*2:ceil(ih/2)*2".into(),
            "-movflags".into(), "+faststart".into(),
            path_str.clone(),
        ]
    };
    let mut ffmpeg = match spawn_ffmpeg(&args) {
        Ok(child) => child,
        Err(err) => {
            set_state(&shared, RecState::Error { message: err });
            return;
        }
    };
    let mut stdin = ffmpeg.stdin.take();

    // 录屏音频：与视频采集中断/暂停同步，各自写临时 WAV，结束后混流。
    let audio_stop = Arc::new(AtomicBool::new(false));
    let mut audio_jobs: Vec<(
        std::thread::JoinHandle<Result<u64, String>>,
        PathBuf,
        String,
    )> = Vec::new();
    if want_audio {
        if rec_audio == "system" || rec_audio == "both" {
            let p = temp_sibling(&path, "sys.tmp.wav");
            audio_jobs.push((
                crate::audio::spawn_capture(
                    crate::audio::AudioKind::System,
                    p.clone(),
                    audio_stop.clone(),
                    shared.pause.clone(),
                ),
                p,
                "系统声音".into(),
            ));
        }
        if rec_audio == "mic" || rec_audio == "both" {
            let p = temp_sibling(&path, "mic.tmp.wav");
            audio_jobs.push((
                crate::audio::spawn_capture(
                    crate::audio::AudioKind::Microphone,
                    p.clone(),
                    audio_stop.clone(),
                    shared.pause.clone(),
                ),
                p,
                "麦克风".into(),
            ));
        }
    }

    let mut failure: Option<String> = None;
    let mut wrote_frames = 0u64;
    if window_hwnd != 0 {
        // 窗口录制：逐帧抓取窗口内容（PrintWindow/BitBlt），对齐到目标帧率
        set_state(
            &shared,
            RecState::Recording {
                started: Instant::now(),
                paused_at: None,
                paused_total: Duration::ZERO,
            },
        );
        let start = Instant::now();
        let mut paused_total = Duration::ZERO;
        let mut pause_since: Option<Instant> = None;
        let mut frame_idx = 0u64;
        let target_hwnd = window_hwnd as u32;
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if shared.abort.load(Ordering::Relaxed) {
                failure = Some("已取消录制".into());
                break;
            }
            if shared.pause.load(Ordering::Relaxed) {
                if pause_since.is_none() {
                    pause_since = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            } else if let Some(ps) = pause_since.take() {
                paused_total += ps.elapsed();
            }
            let active = start.elapsed().saturating_sub(paused_total);
            let target_frames = (active.as_secs_f64() * fps as f64).floor() as u64 + 1;
            if frame_idx >= target_frames {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            }
            let win = xcap::Window::all().ok().and_then(|list| {
                list.into_iter()
                    .find(|w| w.id().ok() == Some(target_hwnd))
            });
            let Some(win) = win else {
                failure = Some("目标窗口已关闭".into());
                break;
            };
            if win.is_minimized().ok().unwrap_or(false) {
                failure = Some("目标窗口已最小化".into());
                break;
            }
            let img = match win.capture_image() {
                Ok(i) => i,
                Err(err) => {
                    failure = Some(format!("抓取窗口失败: {err}"));
                    break;
                }
            };
            let mut raw: Vec<u8> = if img.dimensions() == (width, height) {
                img.into_raw()
            } else {
                image::imageops::resize(
                    &img,
                    width,
                    height,
                    image::imageops::FilterType::Triangle,
                )
                .into_raw()
            };
            if rec_mouse {
                if let Some(cur) = crate::cursor::capture_cursor() {
                    let wx = win.x().unwrap_or(sx);
                    let wy = win.y().unwrap_or(sy);
                    crate::cursor::composite(&mut raw, width, height, &cur, wx, wy);
                }
            }
            let mut written_this_tick = 0u32;
            while frame_idx < target_frames && written_this_tick < 4 {
                if let Some(out) = stdin.as_mut() {
                    if let Err(err) = out.write_all(&raw) {
                        failure = Some(format!("写入编码器失败: {err}"));
                        break;
                    }
                    wrote_frames += 1;
                }
                frame_idx += 1;
                written_this_tick += 1;
            }
            if failure.is_some() {
                break;
            }
        }
    } else if let Some(monitor) = containing_monitor {
        let rx = (sx - monitor.x().unwrap_or(0)).max(0) as u32;
        let ry = (sy - monitor.y().unwrap_or(0)).max(0) as u32;
        let options = xcap::VideoRecorderOptions::default()
            .fps(fps)
            .region(xcap::CaptureRegion {
                x: rx,
                y: ry,
                width,
                height,
            })
            .channel_capacity(2);
        let (recorder, receiver) = match monitor.video_recorder_with_options(options) {
            Ok(pair) => pair,
            Err(err) => {
                drop(stdin);
                let _ = ffmpeg.kill();
                set_state(
                    &shared,
                    RecState::Error {
                        message: format!("初始化屏幕采集失败: {err}"),
                    },
                );
                return;
            }
        };
        if let Err(err) = recorder.start() {
            drop(stdin);
            let _ = ffmpeg.kill();
            set_state(
                &shared,
                RecState::Error {
                    message: format!("启动屏幕采集失败: {err}"),
                },
            );
            return;
        }
        set_state(
            &shared,
            RecState::Recording {
                started: Instant::now(),
                paused_at: None,
                paused_total: Duration::ZERO,
            },
        );
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            match receiver.recv_timeout(Duration::from_millis(70)) {
                Ok(mut frame) => {
                    if !shared.pause.load(Ordering::Relaxed) {
                        if rec_mouse {
                            if let Some(cur) = crate::cursor::capture_cursor() {
                                crate::cursor::composite(
                                    &mut frame.raw,
                                    width,
                                    height,
                                    &cur,
                                    sx,
                                    sy,
                                );
                            }
                        }
                        if let Some(out) = stdin.as_mut() {
                            if let Err(err) = out.write_all(&frame.raw) {
                                failure = Some(format!("写入编码器失败: {err}"));
                                break;
                            }
                            wrote_frames += 1;
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    failure = Some("屏幕采集意外停止".into());
                    break;
                }
            }
        }
        let _ = recorder.stop();
        drop(receiver);
    } else {
        // 跨屏/越界区域：按全局虚拟屏物理坐标 BitBlt 裁剪，保证多 DPI/多显示器坐标准确
        set_state(
            &shared,
            RecState::Recording {
                started: Instant::now(),
                paused_at: None,
                paused_total: Duration::ZERO,
            },
        );
        let start = Instant::now();
        let mut paused_total = Duration::ZERO;
        let mut pause_since: Option<Instant> = None;
        let mut frame_idx = 0u64;
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if shared.abort.load(Ordering::Relaxed) {
                failure = Some("已取消录制".into());
                break;
            }
            if shared.pause.load(Ordering::Relaxed) {
                if pause_since.is_none() {
                    pause_since = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            } else if let Some(ps) = pause_since.take() {
                paused_total += ps.elapsed();
            }
            let active = start.elapsed().saturating_sub(paused_total);
            let target_frames = (active.as_secs_f64() * fps as f64).floor() as u64 + 1;
            if frame_idx >= target_frames {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            }
            let mut raw = match capture_region_global(sx, sy, width, height) {
                Ok(bytes) => bytes,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };
            if rec_mouse {
                if let Some(cur) = crate::cursor::capture_cursor() {
                    crate::cursor::composite(&mut raw, width, height, &cur, sx, sy);
                }
            }
            let mut written_this_tick = 0u32;
            while frame_idx < target_frames && written_this_tick < 4 {
                if let Some(out) = stdin.as_mut() {
                    if let Err(err) = out.write_all(&raw) {
                        failure = Some(format!("写入编码器失败: {err}"));
                        break;
                    }
                    wrote_frames += 1;
                }
                frame_idx += 1;
                written_this_tick += 1;
            }
            if failure.is_some() {
                break;
            }
        }
    }
    drop(stdin);
    audio_stop.store(true, Ordering::Relaxed);
    let mut audio_wavs: Vec<(PathBuf, String)> = Vec::new();
    for (handle, p, label) in audio_jobs {
        match handle.join() {
            Ok(Ok(bytes)) if bytes > 0 => audio_wavs.push((p, label)),
            Ok(Ok(_)) => {
                eprintln!("[Zephin 录屏] {label}未采集到数据，已跳过");
                let _ = std::fs::remove_file(&p);
            }
            Ok(Err(err)) => {
                eprintln!("[Zephin 录屏] {label}采集失败: {err}");
                let _ = std::fs::remove_file(&p);
            }
            Err(_) => {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    set_state(&shared, RecState::Finishing);
    let status = ffmpeg.wait();
    if failure.is_none() {
        match status {
            Ok(s) if s.success() && wrote_frames > 0 => {
                if want_audio {
                    let mut muxed = false;
                    if !audio_wavs.is_empty() {
                        match mux_audio(&video_tmp, &audio_wavs, &path) {
                            Ok(()) => muxed = true,
                            Err(err) => {
                                eprintln!("[Zephin 录屏] 音频混流失败，保留无音频视频: {err}");
                            }
                        }
                    }
                    if !muxed {
                        if let Err(err) = std::fs::rename(&video_tmp, &path) {
                            failure = Some(format!("保存录屏文件失败: {err}"));
                        }
                    }
                    let _ = std::fs::remove_file(&video_tmp);
                }
                if failure.is_none() {
                    set_state(
                        &shared,
                        RecState::Done {
                            path: path.display().to_string(),
                        },
                    );
                }
            }
            Ok(s) if !s.success() => {
                failure = Some(format!("ffmpeg 退出码 {}", s.code().unwrap_or(-1)));
            }
            Ok(_) => {
                failure = Some("未采集到任何视频帧".into());
            }
            Err(err) => {
                failure = Some(format!("等待编码器失败: {err}"));
            }
        }
    }
    if want_audio {
        for (p, _) in &audio_wavs {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(&video_tmp);
    }
    if let Some(message) = failure {
        set_state(&shared, RecState::Error { message });
    }
}

fn start_capture_exclusion() {
    #[cfg(windows)]
    for title in [BAR_TITLE, BORDER_TITLE] {
        std::thread::spawn(move || {
            use windows::core::PCWSTR;
            use windows::Win32::UI::WindowsAndMessaging::{
                FindWindowW, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
            };
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            for _ in 0..100 {
                unsafe {
                    if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())) {
                        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
}

fn window_bounds_physical(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    #[cfg(windows)]
    unsafe {
        use std::ffi::c_void;
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
        use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let h = HWND(hwnd as *mut core::ffi::c_void);
        let mut rect = RECT::default();
        // 与 xcap/覆盖层选区的窗口边界保持一致（DWM 可见外框，不含不可见缩放边框）
        let mut ok = DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if !ok || rect.right <= rect.left || rect.bottom <= rect.top {
            rect = RECT::default();
            ok = GetWindowRect(h, &mut rect).is_ok();
        }
        if !ok || rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        Some((
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        None
    }
}

/// 某点所在显示器的当前 DPI 缩放（目标窗跨屏或区域跨屏时按落点显示器实时换算）。
fn scale_at_point(x: i32, y: i32, fallback: f32) -> f32 {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
        use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_invalid() {
            let mut dx = 0u32;
            let mut dy = 0u32;
            if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
                return (dx as f32 / 96.0).max(0.25);
            }
        }
    }
    fallback.max(0.25)
}

/// 用全局虚拟屏物理坐标 BitBlt 抓取区域（跨屏/混合 DPI 时位置与尺寸不偏移）。
#[cfg(windows)]
fn capture_region_global(sx: i32, sy: i32, width: u32, height: u32) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HGDIOBJ,
        ReleaseDC, ROP_CODE, SRCCOPY, SelectObject,
    };
    if width == 0 || height == 0 {
        return Err("录屏区域为空".into());
    }
    unsafe {
        let screen = GetDC(None);
        if screen.0.is_null() {
            return Err("获取屏幕 DC 失败".into());
        }
        let mem = CreateCompatibleDC(Some(screen));
        if mem.0.is_null() {
            let _ = ReleaseDC(None, screen);
            return Err("创建内存 DC 失败".into());
        }
        let bmp = CreateCompatibleBitmap(screen, width as i32, height as i32);
        if bmp.0.is_null() {
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
            return Err("创建录屏位图失败".into());
        }
        let old = SelectObject(mem, HGDIOBJ(bmp.0));
        let rop = ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0);
        let blt = BitBlt(
            mem,
            0,
            0,
            width as i32,
            height as i32,
            Some(screen),
            sx,
            sy,
            rop,
        );
        let _ = SelectObject(mem, old);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; width as usize * height as usize * 4];
        let lines = GetDIBits(
            mem,
            bmp,
            0,
            height,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
        blt.map_err(|e| format!("抓取跨屏区域失败: {e}"))?;
        if lines != height as i32 {
            return Err("读取跨屏区域像素失败".into());
        }
        // GDI 32bpp BI_RGB 是 BGRA，转成编码器需要的 RGBA
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        Ok(buf)
    }
}

#[cfg(not(windows))]
fn capture_region_global(_sx: i32, _sy: i32, _width: u32, _height: u32) -> Result<Vec<u8>, String> {
    Err("仅支持 Windows".into())
}

struct RecApp {
    shared: Arc<Shared>,
    hotkey_armed: bool,
    close_at: Option<Instant>,
    saved_path: Option<String>,
    history_logged: bool,
    border_rect: (f32, f32, f32, f32),
    border_hwnd: isize,
    /// 区域录制时的物理选区 (x, y, w, h)，用于按当前显示器 DPI 重算边框。
    region_phys: (i32, i32, u32, u32),
    border_scale: f32,
    bar_width: f32,
    /// 控制条相对录制边框的物理像素偏移（跨 DPI 时按当前缩放折算回逻辑坐标）。
    bar_offset_px: (f32, f32),
    last_bar_pos: (f32, f32),
    last_border_sent: (f32, f32, f32, f32),
    border_closed: bool,
    instance: Option<crate::InstanceGuard>,
}

impl RecApp {
    fn draw_border(&mut self, ctx: &egui::Context, state: &RecState) {
        let border_vp = egui::ViewportId::from_hash_of("zephin_record_border_vp");
        let (bx, by, bw, bh) = self.border_rect;
        if bw < 8.0 || bh < 8.0 {
            return;
        }
        if matches!(state, RecState::Done { .. } | RecState::Error { .. }) {
            if !self.border_closed {
                self.border_closed = true;
                ctx.send_viewport_cmd_to(border_vp, ViewportCommand::Close);
            }
            return;
        }
        let color = match state {
            RecState::Countdown { .. } => Color32::from_rgb(250, 180, 50),
            RecState::Recording { paused_at: Some(_), .. } => Color32::from_rgb(250, 219, 20),
            _ => Color32::from_rgb(245, 34, 45),
        };
        let builder = egui::ViewportBuilder::default()
            .with_title(BORDER_TITLE)
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_position(Pos2::new(bx, by))
            .with_inner_size([bw, bh])
            .with_active(false);
        ctx.show_viewport_immediate(
            border_vp,
            builder,
            |ui, _class| {
                ui.ctx().send_viewport_cmd(ViewportCommand::MousePassthrough(true));
                let rect = ui.max_rect();
                let painter = ui.painter();
                painter.rect_stroke(
                    rect,
                    CornerRadius::ZERO,
                    Stroke::new(2.5, color),
                    StrokeKind::Inside,
                );
                // 四角 L 形加粗标记
                let len = 18.0_f32;
                let w = 4.0_f32;
                for (corner, sx, sy) in [
                    (rect.left_top(), 1.0, 1.0),
                    (rect.right_top(), -1.0, 1.0),
                    (rect.left_bottom(), 1.0, -1.0),
                    (rect.right_bottom(), -1.0, -1.0),
                ] {
                    let hrect = Rect::from_min_size(
                        Pos2::new(
                            if sx > 0.0 { corner.x } else { corner.x - len },
                            if sy > 0.0 { corner.y - w * 0.5 } else { corner.y - w * 0.5 },
                        ),
                        egui::vec2(len, w),
                    );
                    let vrect = Rect::from_min_size(
                        Pos2::new(
                            if sx > 0.0 { corner.x - w * 0.5 } else { corner.x - w * 0.5 },
                            if sy > 0.0 { corner.y } else { corner.y - len },
                        ),
                        egui::vec2(w, len),
                    );
                    painter.rect_filled(hrect, CornerRadius::ZERO, color);
                    painter.rect_filled(vrect, CornerRadius::ZERO, color);
                }
                let _ = Rect::NOTHING;
            },
        );
        let geom = (bx, by, bw, bh);
        if self.last_border_sent != geom {
            self.last_border_sent = geom;
            ctx.send_viewport_cmd_to(border_vp, ViewportCommand::OuterPosition(Pos2::new(bx, by)));
            ctx.send_viewport_cmd_to(
                border_vp,
                ViewportCommand::InnerSize(egui::vec2(bw, bh)),
            );
        }
    }

    fn timer_text(state: &RecState) -> String {
        let elapsed = match state {
            RecState::Recording {
                started,
                paused_at,
                paused_total,
            } => {
                let now = Instant::now();
                let total_pause = *paused_total
                    + paused_at.map(|p| now.saturating_duration_since(p)).unwrap_or_default();
                now.saturating_duration_since(*started).saturating_sub(total_pause)
            }
            _ => Duration::ZERO,
        };
        format!("{:02}:{:02}", elapsed.as_secs() / 60, elapsed.as_secs() % 60)
    }
}

impl eframe::App for RecApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        // 每帧按当前目标 DPI 重算边框逻辑矩形：窗口拖到不同 DPI 屏或区域跨屏时不偏移。
        let current_scale;
        if self.border_hwnd != 0 {
            if let Some((lx, ly, lw, lh)) = window_bounds_physical(self.border_hwnd) {
                let cx = lx + lw / 2;
                let cy = ly + lh / 2;
                current_scale = scale_at_point(cx, cy, self.border_scale);
                self.border_scale = current_scale;
                self.border_rect = (
                    lx as f32 / current_scale,
                    ly as f32 / current_scale,
                    lw as f32 / current_scale,
                    lh as f32 / current_scale,
                );
            } else {
                current_scale = self.border_scale.max(0.25);
            }
        } else {
            let (sx, sy, sw, sh) = self.region_phys;
            let cx = sx + sw as i32 / 2;
            let cy = sy + sh as i32 / 2;
            current_scale = scale_at_point(cx, cy, self.border_scale);
            self.border_scale = current_scale;
            self.border_rect = (
                sx as f32 / current_scale,
                sy as f32 / current_scale,
                sw as f32 / current_scale,
                sh as f32 / current_scale,
            );
        }
        // 控制条保持与边框的相对物理偏移，跟随窗口移动与 DPI 变化
        {
            let b = self.border_rect;
            let tx = b.0 + self.bar_offset_px.0 / current_scale;
            let ty = b.1 + self.bar_offset_px.1 / current_scale;
            if (tx - self.last_bar_pos.0).abs() > 0.35
                || (ty - self.last_bar_pos.1).abs() > 0.35
            {
                self.last_bar_pos = (tx, ty);
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(tx, ty)));
            }
        }

        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);
        let painter = ui.painter().clone();
        painter.rect_filled(rect, CornerRadius::same(12), pal.card);
        painter.rect_stroke(
            rect,
            CornerRadius::same(12),
            Stroke::new(1.0, pal.border),
            egui::StrokeKind::Inside,
        );

        let state = self
            .shared
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(RecState::Error {
                message: "状态不可用".into(),
            });
        // 录制结束/出错后释放单实例标记，允许立刻发起下一次录制
        if matches!(state, RecState::Done { .. } | RecState::Error { .. }) {
            self.instance = None;
        }
        self.draw_border(&ctx, &state);

        // 全局快捷键 Ctrl+Alt+R：开始后再次按下停止（需先松开一次避免误触）
        #[cfg(windows)]
        {
            use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
            unsafe {
                let ctrl = ((GetAsyncKeyState(0x11) as u16) & 0x8000) != 0;
                let alt = ((GetAsyncKeyState(0x12) as u16) & 0x8000) != 0;
                let r = ((GetAsyncKeyState(0x52) as u16) & 0x8000) != 0;
                if !ctrl && !alt && !r {
                    self.hotkey_armed = true;
                } else if self.hotkey_armed && ctrl && alt && r {
                    self.hotkey_armed = false;
                    match state {
                        RecState::Recording { .. } | RecState::Finishing => {
                            self.shared.stop.store(true, Ordering::Relaxed);
                        }
                        RecState::Countdown { .. } => {
                            self.shared.abort.store(true, Ordering::Relaxed);
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                        RecState::Done { .. } | RecState::Error { .. } => {
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                    }
                }
            }
        }

        let mut request_stop = false;
        let mut request_abort = false;
        let mut request_pause = false;
        let mut request_close = false;

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(egui::vec2(12.0, 8.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        child.spacing_mut().item_spacing.x = 8.0;

        match &state {
            RecState::Countdown { started, total } => {
                let remain = (*total - started.elapsed().as_secs_f64()).max(0.0);
                child.label(
                    egui::RichText::new(format!("⏺ {} 秒后开始录制…", remain.ceil() as i32))
                        .strong()
                        .color(pal.danger),
                );
                if child
                    .add(SoftButton::new("取消").small().min_size(egui::vec2(52.0, 28.0)))
                    .clicked()
                {
                    request_abort = true;
                }
            }
            RecState::Recording {
                paused_at, ..
            } => {
                let paused = paused_at.is_some();
                let dot = if paused { "⏸" } else { "⏺" };
                child.label(
                    egui::RichText::new(format!("{dot} {}", Self::timer_text(&state)))
                        .strong()
                        .monospace()
                        .color(if paused { pal.muted } else { pal.danger }),
                );
                if child
                    .add(
                        SoftButton::new(if paused { "继续" } else { "暂停" })
                            .small()
                            .min_size(egui::vec2(48.0, 28.0)),
                    )
                    .clicked()
                {
                    request_pause = true;
                }
                if child
                    .add(SoftButton::danger("停止").small().min_size(egui::vec2(48.0, 28.0)))
                    .clicked()
                {
                    request_stop = true;
                }
                child.label(
                    egui::RichText::new("Ctrl+Alt+R 停止")
                        .small()
                        .color(pal.muted),
                );
            }
            RecState::Finishing => {
                child.label(
                    egui::RichText::new("正在保存录屏…").color(pal.text),
                );
            }
            RecState::Done { path } => {
                self.saved_path = Some(path.clone());
                if !self.history_logged {
                    self.history_logged = true;
                    record_rec_history(path);
                }
                let name = PathBuf::from(path)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.clone());
                let text = format!("✓ 已保存：{name}");
                // 按标题/按钮实际宽度扩展控制条；同时给文本预留按钮宽度并截断，
                // 保证「打开文件夹」按钮永远不会被挤出窗口。
                let text_w = ui
                    .painter()
                    .layout_no_wrap(
                        text.clone(),
                        egui::FontId::proportional(14.0),
                        pal.success,
                    )
                    .size()
                    .x;
                let needed = (24.0 + text_w + 8.0 + 78.0 + 8.0 + 46.0 + 16.0).ceil();
                if needed > self.bar_width {
                    self.bar_width = needed;
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(needed, 56.0)));
                }
                let label_w = (child.available_width() - 78.0 - 8.0 - 46.0 - 16.0).max(60.0);
                child.allocate_ui_with_layout(
                    egui::vec2(label_w, 32.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_max_width(label_w);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text).strong().color(pal.success),
                            )
                            .truncate(),
                        );
                    },
                );
                if child
                    .add(SoftButton::new("打开文件夹").small().min_size(egui::vec2(78.0, 26.0)))
                    .clicked()
                {
                    if let Some(p) = &self.saved_path {
                        let _ = Command::new("explorer")
                            .arg(format!("/select,{p}"))
                            .spawn();
                    }
                }
                if child
                    .add(SoftButton::new("关闭").small().min_size(egui::vec2(46.0, 26.0)))
                    .clicked()
                {
                    request_close = true;
                }
                if self.close_at.is_none() {
                    self.close_at = Some(Instant::now() + Duration::from_millis(6000));
                }
            }
            RecState::Error { message } => {
                child.label(
                    egui::RichText::new(format!("⚠ {message}"))
                        .color(pal.danger)
                        .size(12.5),
                );
                if child
                    .add(SoftButton::new("关闭").small().min_size(egui::vec2(48.0, 28.0)))
                    .clicked()
                {
                    request_close = true;
                }
            }
        }

        if request_pause {
            if let Ok(mut g) = self.shared.state.lock() {
                if let RecState::Recording {
                    paused_at,
                    paused_total,
                    ..
                } = &mut *g
                {
                    if let Some(since) = paused_at.take() {
                        *paused_total += Instant::now().saturating_duration_since(since);
                        self.shared.pause.store(false, Ordering::Relaxed);
                    } else {
                        *paused_at = Some(Instant::now());
                        self.shared.pause.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        if request_stop {
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        if request_abort {
            self.shared.abort.store(true, Ordering::Relaxed);
            request_close = true;
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            match state {
                RecState::Recording { .. } => self.shared.stop.store(true, Ordering::Relaxed),
                _ => {
                    self.shared.abort.store(true, Ordering::Relaxed);
                    request_close = true;
                }
            }
        }
        if request_close {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if let Some(close_at) = self.close_at {
            if Instant::now() >= close_at {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
        ctx.request_repaint_after(Duration::from_millis(if self.border_hwnd != 0 { 16 } else { 50 }));
        let _ = Pos2::ZERO;
    }
}

/// 入口：args = [sel_abs_x, sel_abs_y, sel_w, sel_h, fps, format, save_dir, bar_x, bar_y, countdown]
pub fn run_record(args: &[String]) -> i32 {
    let Some(instance) = crate::acquire_instance("Record") else {
        eprintln!("Zephin 录屏: 已有录屏实例在运行");
        return 0;
    };
    let parse_i32 = |i: usize, default: i32| -> i32 {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or(default)
    };
    let parse_u32 = |i: usize, default: u32| -> u32 {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or(default)
    };
    let sx = parse_i32(0, 0);
    let sy = parse_i32(1, 0);
    let sw = parse_u32(2, 640).max(16);
    let sh = parse_u32(3, 480).max(16);
    let fps = parse_u32(4, 30).clamp(15, 60);
    let format = args.get(5).cloned().unwrap_or_else(|| "mp4".into());
    let save_dir = args.get(6).cloned().unwrap_or_default();
    let bar_x: f32 = args.get(7).and_then(|s| s.parse().ok()).unwrap_or(40.0);
    let bar_y: f32 = args.get(8).and_then(|s| s.parse().ok()).unwrap_or(40.0);
    let countdown: f64 = args
        .get(9)
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(3.0_f64)
        .clamp(0.0, 5.0);
    let auto_stop: Option<f64> = args
        .get(10)
        .and_then(|s| s.parse::<f64>().ok());
    let mode = args.get(11).map(String::as_str).unwrap_or("region");
    let window_hwnd: isize = args
        .get(12)
        .and_then(|s| s.parse::<isize>().ok())
        .unwrap_or(0);
    let window_hwnd = if mode == "window" { window_hwnd } else { 0 };
    let border_x: f32 = args.get(13).and_then(|s| s.parse().ok()).unwrap_or(bar_x);
    let border_y: f32 = args.get(14).and_then(|s| s.parse().ok()).unwrap_or(bar_y);
    let border_w: f32 = args.get(15).and_then(|s| s.parse().ok()).unwrap_or(sw as f32);
    let border_h: f32 = args.get(16).and_then(|s| s.parse().ok()).unwrap_or(sh as f32);
    let border_scale: f32 = args
        .get(17)
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(1.0_f32)
        .max(0.25);
    let rec_mouse = args.get(18).map(|s| s != "0").unwrap_or(true);
    let rec_audio = args.get(19).cloned().unwrap_or_else(|| "none".into());

    let shared = Arc::new(Shared {
        state: Mutex::new(RecState::Countdown {
            started: Instant::now(),
            total: countdown,
        }),
        pause: Arc::new(AtomicBool::new(false)),
        stop: Arc::new(AtomicBool::new(false)),
        abort: Arc::new(AtomicBool::new(false)),
    });
    start_capture_exclusion();
    {
        let shared_worker = shared.clone();
        let _ = std::thread::Builder::new()
            .name("zephin-shot-recorder".into())
            .spawn(move || {
                worker(
                    shared_worker,
                    (sx, sy, sw, sh),
                    fps,
                    format,
                    save_dir,
                    countdown,
                    window_hwnd,
                    rec_mouse,
                    rec_audio,
                );
            });
    }
    if let Some(secs) = auto_stop {
        let shared_stop = shared.clone();
        let _ = std::thread::Builder::new()
            .name("zephin-shot-rec-auto-stop".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs_f64(countdown + secs.max(0.2)));
                shared_stop.stop.store(true, Ordering::Relaxed);
            });
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(BAR_TITLE)
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_position(egui::pos2(bar_x, bar_y))
            .with_inner_size([420.0, 56.0])
            .with_active(true),
        ..Default::default()
    };
    let dark = zephin_ui::theme::system_prefers_dark();
    let bar_offset_px = (
        (bar_x - border_x) * border_scale,
        (bar_y - border_y) * border_scale,
    );
    let app = RecApp {
        shared,
        hotkey_armed: false,
        close_at: None,
        saved_path: None,
        history_logged: false,
        border_rect: (border_x, border_y, border_w, border_h),
        border_hwnd: window_hwnd,
        region_phys: (sx, sy, sw, sh),
        border_scale,
        bar_width: 420.0,
        bar_offset_px,
        last_bar_pos: (bar_x, bar_y),
        last_border_sent: (border_x, border_y, border_w, border_h),
        border_closed: false,
        instance: Some(instance),
    };
    let result = eframe::run_native(
        BAR_TITLE,
        options,
        Box::new(move |cc| {
            zephin_ui::theme::apply_theme(&cc.egui_ctx, dark);
            zephin_ui::theme::install_fonts(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    );
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 录屏窗口启动失败: {err}");
            1
        }
    }
}


/// 把录屏文件追加到历史记录 `<data_dir>/history/recs.json`。
fn record_rec_history(path: &str) {
    let Ok(dir) = std::env::var("ZEPHIN_DATA_DIR") else {
        return;
    };
    let dir = dir.trim();
    if dir.is_empty() {
        return;
    }
    let base = std::path::Path::new(dir).join("history");
    if std::fs::create_dir_all(&base).is_err() {
        return;
    }
    let meta = base.join("recs.json");
    let mut arr: Vec<serde_json::Value> = std::fs::read_to_string(&meta)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let now = chrono::Local::now();
    let name = PathBuf::from(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "录屏".to_string());
    arr.insert(
        0,
        serde_json::json!({
            "id": now.format("%Y%m%d%H%M%S%3f").to_string(),
            "path": path,
            "title": name,
            "time": now.format("%Y-%m-%d %H:%M:%S").to_string(),
        }),
    );
    arr.truncate(80);
    if let Ok(text) = serde_json::to_string(&arr) {
        let _ = std::fs::write(meta, text);
    }
}
