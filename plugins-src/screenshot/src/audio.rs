//! 录屏音频采集：WASAPI 系统回环（默认播放设备）与默认麦克风，各自写入临时 WAV，
//! 停止后由 ffmpeg 与视频混流（单源直接映射，双源 amix）。
//!
//! 采集口径照 mediabar 的 WASAPI 回环实现：共享模式、设备混音格式、MTA 线程。
//! 暂停时丢弃数据，按实际活动时间补齐静音，保证音轨时长与视频一致。

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioKind {
    System,
    Microphone,
}

pub fn spawn_capture(
    kind: AudioKind,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
) -> JoinHandle<Result<u64, String>> {
    std::thread::Builder::new()
        .name(match kind {
            AudioKind::System => "zephin-shot-audio-sys".into(),
            AudioKind::Microphone => "zephin-shot-audio-mic".into(),
        })
        .spawn(move || {
            use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let result = run_capture(kind, &path, &stop, &pause);
            if hr.is_ok() {
                unsafe { CoUninitialize() };
            }
            result
        })
        .expect("spawn audio capture thread")
}

struct WavFile {
    file: File,
    block_align: u16,
    channels: u16,
    rate: u32,
    bits: u16,
    is_float: bool,
    data_bytes: u64,
}

impl WavFile {
    fn create(
        path: &PathBuf,
        channels: u16,
        rate: u32,
        bits: u16,
        block_align: u16,
        is_float: bool,
    ) -> Result<Self, String> {
        let file = File::create(path).map_err(|e| format!("创建音频临时文件失败: {e}"))?;
        let mut wav = Self {
            file,
            block_align,
            channels,
            rate,
            bits,
            is_float,
            data_bytes: 0,
        };
        wav.write_header(0)?;
        Ok(wav)
    }

    fn write_header(&mut self, data_bytes: u32) -> Result<(), String> {
        let tag: u16 = if self.is_float { 3 } else { 1 };
        let byte_rate = self.rate.saturating_mul(self.block_align as u32);
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36u32.saturating_add(data_bytes)).to_le_bytes());
        h.extend_from_slice(b"WAVE");
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&tag.to_le_bytes());
        h.extend_from_slice(&self.channels.to_le_bytes());
        h.extend_from_slice(&self.rate.to_le_bytes());
        h.extend_from_slice(&byte_rate.to_le_bytes());
        h.extend_from_slice(&self.block_align.to_le_bytes());
        h.extend_from_slice(&self.bits.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data_bytes.to_le_bytes());
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("定位音频文件失败: {e}"))?;
        self.file
            .write_all(&h)
            .map_err(|e| format!("写入音频头失败: {e}"))?;
        self.file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("定位音频文件尾失败: {e}"))?;
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        self.file
            .write_all(data)
            .map_err(|e| format!("写入音频数据失败: {e}"))?;
        self.data_bytes = self.data_bytes.saturating_add(data.len() as u64);
        Ok(())
    }

    fn write_silence(&mut self, bytes: usize) -> Result<(), String> {
        let zeros = vec![0u8; bytes.min(64 * 1024)];
        let mut remain = bytes;
        while remain > 0 {
            let n = remain.min(zeros.len());
            self.write(&zeros[..n])?;
            remain -= n;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<u64, String> {
        let data_bytes = self.data_bytes.min(u32::MAX as u64) as u32;
        self.write_header(data_bytes)?;
        self.file
            .flush()
            .map_err(|e| format!("刷新音频文件失败: {e}"))?;
        Ok(self.data_bytes)
    }
}

fn run_capture(
    kind: AudioKind,
    path: &PathBuf,
    stop: &Arc<AtomicBool>,
    pause: &Arc<AtomicBool>,
) -> Result<u64, String> {
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
        IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
        eConsole, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};

    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("创建音频设备枚举器失败: {e}"))?;
        let (device, flags) = match kind {
            AudioKind::System => (
                enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| format!("获取默认播放设备失败: {e}"))?,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
            ),
            AudioKind::Microphone => (
                enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .map_err(|e| format!("获取默认麦克风失败: {e}"))?,
                0,
            ),
        };
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("激活 IAudioClient 失败: {e}"))?;
        let fmt_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("获取混音格式失败: {e}"))?;
        struct FormatGuard(*mut windows::Win32::Media::Audio::WAVEFORMATEX);
        impl Drop for FormatGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { CoTaskMemFree(Some(self.0 as *const std::ffi::c_void)) };
                }
            }
        }
        let _guard = FormatGuard(fmt_ptr);
        let format = *fmt_ptr;
        let channels = format.nChannels.max(1);
        let rate = format.nSamplesPerSec;
        let bits = format.wBitsPerSample;
        let block_align = format.nBlockAlign.max(1);
        let stride = block_align as usize;
        let mut is_float = format.wFormatTag == 3;
        if format.wFormatTag == 0xFFFE && format.cbSize >= 22 {
            let sub_tag = *(fmt_ptr.cast::<u8>().add(24).cast::<u32>());
            is_float = sub_tag == 3;
        }

        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_000_000,
                0,
                fmt_ptr,
                None,
            )
            .map_err(|e| format!("初始化音频流失败: {e}"))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("获取 IAudioCaptureClient 失败: {e}"))?;
        client.Start().map_err(|e| format!("启动音频采集失败: {e}"))?;

        let mut wav = WavFile::create(path, channels, rate, bits, block_align, is_float)?;
        let start = Instant::now();
        let mut paused_total = Duration::ZERO;
        let mut pause_since: Option<Instant> = None;
        let mut written_frames: u64 = 0;
        let mut zero_buf: Vec<u8> = Vec::new();

        loop {
            let stopping = stop.load(Ordering::Relaxed);
            let paused = pause.load(Ordering::Relaxed);
            if paused {
                if pause_since.is_none() {
                    pause_since = Some(Instant::now());
                }
            } else if let Some(ps) = pause_since.take() {
                paused_total += ps.elapsed();
            }

            let mut got_packet = false;
            loop {
                let packet = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(err) => {
                        let _ = client.Stop();
                        return Err(format!("取音频包大小失败: {err}"));
                    }
                };
                if packet == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut pkt_flags: u32 = 0;
                if let Err(err) =
                    capture.GetBuffer(&mut data, &mut frames, &mut pkt_flags, None, None)
                {
                    let _ = client.Stop();
                    return Err(format!("读取音频包失败: {err}"));
                }
                if frames > 0 {
                    got_packet = true;
                    if !paused && !stopping {
                        let bytes = frames as usize * stride;
                        let silent = (pkt_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                        if silent || data.is_null() {
                            wav.write_silence(bytes)?;
                        } else {
                            let slice = std::slice::from_raw_parts(data, bytes);
                            wav.write(slice)?;
                        }
                        written_frames += frames as u64;
                    }
                }
                let _ = capture.ReleaseBuffer(frames);
            }

            if stopping {
                break;
            }

            // 回环静音时没有数据包；按活动时间补静音，保持音轨时间轴与视频对齐。
            let active = start.elapsed().saturating_sub(paused_total);
            if !paused {
                let target_frames = (active.as_secs_f64() * rate as f64) as u64;
                let deficit = target_frames.saturating_sub(written_frames);
                if deficit > (rate as u64 / 8).max(1) {
                    let pad_frames = deficit.min(rate as u64 / 4).max(1);
                    let pad_bytes = (pad_frames as usize).saturating_mul(stride);
                    if zero_buf.len() < pad_bytes {
                        zero_buf.resize(pad_bytes, 0);
                    }
                    wav.write_silence(pad_bytes)?;
                    written_frames += pad_frames;
                }
            }

            if !got_packet {
                std::thread::sleep(Duration::from_millis(6));
            }
        }
        let _ = client.Stop();
        wav.finish()
    }
}

