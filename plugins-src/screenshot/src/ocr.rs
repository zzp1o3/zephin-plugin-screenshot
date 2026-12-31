//! 复用宿主共享 OCR 组件（ocr-worker + 共享 PP-OCRv6 模型）的一次性识别调用。
//! 协议见 plugins-src/translate-ocr：stdin 一行 JSON，stdout 一行 JSON 结果。

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct OcrLine {
    pub text: String,
    #[serde(default)]
    pub score: f32,
    #[serde(default)]
    pub points: Vec<[f32; 2]>,
}

#[derive(Debug, Deserialize)]
struct WorkerReply {
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    lines: Vec<OcrLine>,
}

#[derive(Debug, Clone)]
pub struct OcrResult {
    pub width: u32,
    pub height: u32,
    pub lines: Vec<OcrLine>,
}

impl OcrResult {
    /// 按行拼接的纯文本（保留换行）。
    pub fn joined_text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.text.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn preset_key(model: &str) -> &'static str {
    match model {
        "tiny" => "tiny",
        _ => "small",
    }
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

pub fn find_worker(shared_dir: &str) -> Option<PathBuf> {
    let shared = shared_dir.trim();
    if !shared.is_empty() {
        let p = Path::new(shared)
            .join("runtimes")
            .join("ocr-worker")
            .join("ocr-worker.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(env_path) = std::env::var("ZEPHIN_TRANSLATE_OCR_WORKER") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    exe_dir()
        .map(|d| d.join("ocr-worker.exe"))
        .filter(|p| p.is_file())
}

fn model_paths(shared_dir: &str, data_dir: &str, model: &str) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let preset = preset_key(model);
    let (det, rec, dict) = if preset == "tiny" {
        (
            "PP-OCRv6_det_tiny.onnx",
            "PP-OCRv6_rec_tiny.onnx",
            "ppocrv6_tiny_dict.txt",
        )
    } else {
        (
            "PP-OCRv6_det_small.onnx",
            "PP-OCRv6_rec_small.onnx",
            "ppocrv6_dict.txt",
        )
    };
    let mut candidates = Vec::new();
    if !shared_dir.trim().is_empty() {
        candidates.push(
            Path::new(shared_dir.trim())
                .join("assets")
                .join("ocr-models")
                .join(preset),
        );
    }
    if !data_dir.trim().is_empty() {
        let d = Path::new(data_dir.trim());
        candidates.push(d.join("translate").join("models").join(preset));
        candidates.push(d.join("ocr-models").join(preset));
    }
    for dir in candidates {
        let a = dir.join(det);
        let b = dir.join(rec);
        let c = dir.join(dict);
        if a.is_file() && b.is_file() && c.is_file() {
            return Ok((a, b, c));
        }
    }
    Err(format!(
        "未找到 PP-OCRv6 {} 共享模型。请到「共享组件」中下载对应 OCR 模型，或在截图设置里切换 OCR 模型。",
        if preset == "tiny" { "Tiny" } else { "Small" }
    ))
}

/// 对指定 PNG 图片执行 OCR（启动一次 worker 进程，识别后退出）。
pub fn recognize(
    shared_dir: &str,
    data_dir: &str,
    model: &str,
    image_path: &Path,
) -> Result<OcrResult, String> {
    let worker = find_worker(shared_dir).ok_or_else(|| {
        "未找到共享 OCR 引擎 ocr-worker.exe。请到「共享组件」中下载 OCR 引擎（ocr-worker）。".to_string()
    })?;
    let (det, rec, dict) = model_paths(shared_dir, data_dir, model)?;
    let image_str = image_path
        .to_str()
        .ok_or_else(|| "图片路径不是有效 UTF-8".to_string())?;

    let mut cmd = Command::new(&worker);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .arg("--det")
        .arg(&det)
        .arg("--rec")
        .arg(&rec)
        .arg("--dict")
        .arg(&dict)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 OCR 引擎失败：{e}"))?;

    {
        let request = serde_json::json!({ "id": 1, "image_path": image_str });
        if let Some(mut stdin) = child.stdin.take() {
            let line = serde_json::to_string(&request).map_err(|e| e.to_string())?;
            let _ = stdin.write_all(line.as_bytes());
            let _ = stdin.write_all(b"\n");
            let _ = stdin.flush();
        }
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stdout) = stdout {
            let mut reader = BufReader::new(stdout);
            let _ = reader.read_to_string(&mut text);
        }
        text
    });
    let err_handle = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stderr) = stderr {
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut text);
        }
        text
    });

    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("OCR 识别超时".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("等待 OCR 引擎失败：{e}")),
        }
    };
    let stdout_text = out_handle.join().unwrap_or_default();
    let stderr_text = err_handle.join().unwrap_or_default();
    let reply_line = stdout_text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    if reply_line.is_empty() {
        return Err(format!(
            "OCR 引擎没有返回结果（退出码 {:?}）：{}",
            status.code(),
            stderr_text.trim()
        ));
    }
    let reply: WorkerReply = serde_json::from_str(reply_line)
        .map_err(|e| format!("解析 OCR 结果失败：{e}；原始输出：{}", reply_line.chars().take(200).collect::<String>()))?;
    if !reply.ok {
        return Err(if reply.error.is_empty() {
            "OCR 识别失败".to_string()
        } else {
            reply.error
        });
    }
    Ok(OcrResult {
        width: reply.width,
        height: reply.height,
        lines: reply.lines,
    })
}
