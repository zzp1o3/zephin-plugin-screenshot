//! 滚动截图窗口（`--scroll`）：边滚动边显示实时缩略预览与进度，
//! 完成后在紧凑窗口中提供复制/保存/固定，不再弹出全屏大窗。

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Layout, Pos2, Rect, Stroke, StrokeKind, ViewportCommand,
};
use image::RgbaImage;
use zephin_ui::theme::palette;
use zephin_ui::widgets::SoftButton;

use crate::scroll::{ScrollAxis, ScrollLive, ScrollOutcome, ScrollParams, capture_scrolling};

const TITLE: &str = "Zephin 滚动截图";
const BORDER_TITLE: &str = "Zephin 滚动边框";

struct ScrollWin {
    live: Arc<Mutex<ScrollLive>>,
    last_gen: u64,
    live_tex: Option<egui::TextureHandle>,
    result: Arc<Mutex<Option<Result<ScrollOutcome, String>>>>,
    result_img: Option<RgbaImage>,
    result_tex: Option<egui::TextureHandle>,
    status: String,
    status_error: bool,
    finished: bool,
    saved_path: Option<String>,
    save_dir: String,
    auto_save: bool,
    cancel: Arc<AtomicBool>,
    center_abs: (i32, i32),
    border_rect: (f32, f32, f32, f32),
    show_border: bool,
    axis: ScrollAxis,
    /// 单实例标记：抓取完成后释放，允许用户保留结果窗的同时再次发起滚动截图。
    instance: Option<crate::InstanceGuard>,
}

impl ScrollWin {
    fn prepare_result(&mut self, ctx: &egui::Context, outcome: Result<ScrollOutcome, String>) {
        self.finished = true;
        self.show_border = false;
        self.instance = None;
        ctx.send_viewport_cmd_to(
            egui::ViewportId::from_hash_of("zephin_scroll_border_vp"),
            ViewportCommand::Close,
        );
        match outcome {
            Ok(out) => {
                let (w, h) = out.image.dimensions();
                let tex = make_fit_texture(ctx, "zephin_scroll_result", &out.image, 268.0, 300.0);
                self.result_tex = Some(tex);
                match copy_image(&out.image) {
                    Ok(()) => {
                        if self.auto_save {
                            if let Ok(path) = save_image(&self.save_dir, &out.image) {
                                self.saved_path = Some(path);
                            }
                        }
                        self.status = format!(
                            "已复制到剪贴板 · {} 帧 · {}×{} · {}",
                            out.frames, w, h, out.detail
                        );
                        self.status_error = false;
                    }
                    Err(err) => {
                        self.status = format!("复制失败：{err}");
                        self.status_error = true;
                    }
                }
                self.result_img = Some(out.image);
            }
            Err(err) => {
                self.status = err;
                self.status_error = true;
            }
        }
        ctx.request_repaint();
    }

    fn draw_border(&mut self, ctx: &egui::Context) {
        if !self.show_border || self.finished {
            return;
        }
        let (bx, by, bw, bh) = self.border_rect;
        if bw < 8.0 || bh < 8.0 {
            return;
        }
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
        let color = if self.finished {
            Color32::from_rgb(112, 202, 132)
        } else {
            Color32::from_rgb(86, 190, 255)
        };
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("zephin_scroll_border_vp"),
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
                let l = 16.0;
                let corners = [
                    rect.left_top(),
                    rect.right_top(),
                    rect.left_bottom(),
                    rect.right_bottom(),
                ];
                for p in corners {
                    painter.circle_filled(p, 3.5, color);
                }
                let _ = l;
            },
        );
    }
}

fn make_fit_texture(
    ctx: &egui::Context,
    name: &str,
    img: &RgbaImage,
    max_w: f32,
    max_h: f32,
) -> egui::TextureHandle {
    let (w, h) = img.dimensions();
    let scale = (max_w / w.max(1) as f32)
        .min(max_h / h.max(1) as f32)
        .min(1.0)
        .max(0.01);
    let pw = ((w as f32 * scale).round() as u32).max(1);
    let ph = ((h as f32 * scale).round() as u32).max(1);
    let small = if scale < 1.0 {
        image::imageops::resize(img, pw, ph, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    };
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [small.width() as usize, small.height() as usize],
        small.as_raw(),
    );
    ctx.load_texture(name, color, egui::TextureOptions::LINEAR)
}

fn copy_image(img: &RgbaImage) -> Result<(), String> {
    crate::copy_rgba_to_clipboard(img)
}

fn save_image(save_dir_raw: &str, img: &RgbaImage) -> Result<String, String> {
    crate::save_rgba_png(img, save_dir_raw, "ScrollShot")
}

impl ScrollWin {
    fn spawn_pin(&self, img: &RgbaImage) -> Result<(), String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "zephin-scroll-pin-{}-{nanos}.png",
            std::process::id()
        ));
        img.save_with_format(&path, image::ImageFormat::Png)
            .map_err(|e| format!("写入临时图片失败: {e}"))?;
        let (w, h) = img.dimensions();
        let monitor = xcap::Monitor::from_point(self.center_abs.0, self.center_abs.1).ok();
        let mw = monitor.as_ref().and_then(|m| m.width().ok()).unwrap_or(1920) as f32;
        let mh = monitor.as_ref().and_then(|m| m.height().ok()).unwrap_or(1080) as f32;
        let mscale = monitor
            .as_ref()
            .and_then(|m| m.scale_factor().ok())
            .unwrap_or(1.0)
            .max(0.25);
        let fit = (mw * 0.85 / w.max(1) as f32)
            .min(mh * 0.85 / h.max(1) as f32)
            .min(1.0);
        let pw = (w as f32 * fit).round().max(40.0) as u32;
        let ph = (h as f32 * fit).round().max(40.0) as u32;
        let px = self.center_abs.0 - pw as i32 / 2;
        let py = self.center_abs.1 - ph as i32 / 2;
        let exe = std::env::current_exe().map_err(|e| format!("获取插件路径失败: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--pin")
            .arg(&path)
            .arg(px.to_string())
            .arg(py.to_string())
            .arg(pw.to_string())
            .arg(ph.to_string())
            .arg(format!("{mscale}"))
            .arg(&self.save_dir)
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
}

impl eframe::App for ScrollWin {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        let dark = ui.visuals().dark_mode;
        let pal = palette(dark);

        // 收集后台结果
        let done = self.result.lock().ok().and_then(|mut g| g.take());
        if let Some(res) = done {
            self.prepare_result(&ctx, res);
        }
        // 实时预览纹理
        let (live_tex_update, live_frames, live_status) = {
            let g = self.live.lock().unwrap_or_else(|e| e.into_inner());
            if g.generation != self.last_gen {
                (g.preview.clone(), g.frames, g.status.clone())
            } else {
                (None, g.frames, g.status.clone())
            }
        };
        if let Some(preview) = live_tex_update {
            self.last_gen = self.live.lock().map(|g| g.generation).unwrap_or(0);
            let color = egui::ColorImage::from_rgba_unmultiplied(
                [preview.width() as usize, preview.height() as usize],
                preview.as_raw(),
            );
            self.live_tex = Some(ctx.load_texture(
                "zephin_scroll_live",
                color,
                egui::TextureOptions::LINEAR,
            ));
        }

        let painter = ui.painter().clone();
        painter.rect_filled(rect, CornerRadius::same(12), pal.card);
        painter.rect_stroke(
            rect,
            CornerRadius::same(12),
            Stroke::new(1.0, pal.border),
            StrokeKind::Inside,
        );
        let mut do_copy = false;
        let mut do_save = false;
        let mut do_pin = false;
        let mut do_stop = false;
        let mut do_close = false;

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(egui::vec2(12.0, 10.0)))
                .layout(Layout::top_down(Align::LEFT)),
        );
        child.spacing_mut().item_spacing.y = 6.0;
        child.horizontal(|ui| {
            ui.label(
                egui::RichText::new("滚动长截图")
                    .strong()
                    .color(pal.text),
            );
            let axis_text = if self.axis == ScrollAxis::Vertical {
                "纵向"
            } else {
                "横向"
            };
            ui.label(egui::RichText::new(axis_text).small().color(pal.muted));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.finished && self.result_img.is_none() {
                    if ui
                        .add(SoftButton::danger("停止").small().min_size(egui::vec2(46.0, 26.0)))
                        .clicked()
                    {
                        do_stop = true;
                    }
                } else if self.result_img.is_none() {
                    if ui
                        .add(SoftButton::new("关闭").small().min_size(egui::vec2(46.0, 26.0)))
                        .clicked()
                    {
                        do_close = true;
                    }
                }
            });
        });

        // 预览区
        let area_size = egui::vec2(rect.width() - 24.0, rect.height() - 128.0);
        let (area_rect, _) = child.allocate_exact_size(area_size, egui::Sense::hover());
        let p = child.painter().clone();
        p.rect_filled(
            area_rect,
            CornerRadius::same(8),
            Color32::from_rgb(18, 18, 22),
        );
        let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
        let tex = if self.finished {
            self.result_tex.as_ref()
        } else {
            self.live_tex.as_ref()
        };
        if let Some(tex) = tex {
            let ts = tex.resolution_vec2();
            let avail = area_rect.shrink(6.0).size();
            let scale = (avail.x / ts.x.max(1.0))
                .min(avail.y / ts.y.max(1.0))
                .min(1.5);
            let size = ts * scale;
            let dest = Rect::from_center_size(area_rect.center(), size);
            p.image(tex.id(), dest, uv, Color32::WHITE);
            p.rect_stroke(
                dest,
                CornerRadius::ZERO,
                Stroke::new(1.0, pal.border),
                StrokeKind::Inside,
            );
        } else {
            p.text(
                area_rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.finished { "无预览" } else { "准备滚动…" },
                egui::FontId::proportional(13.0),
                pal.muted,
            );
        }

        // 状态行
        let status_text = if self.finished {
            self.status.clone()
        } else if !self.status_error && !self.status.is_empty() {
            self.status.clone()
        } else if live_frames > 0 {
            format!("{} · 已拼接 {} 帧", live_status, live_frames)
        } else {
            live_status
        };
        if !status_text.is_empty() {
            child.add(
                egui::Label::new(
                    egui::RichText::new(status_text)
                        .small()
                        .color(if self.status_error { pal.danger } else { pal.muted }),
                )
                .truncate(),
            );
        }

        // 操作行
        child.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let has_result = self.result_img.is_some();
            if self.finished && has_result {
                if ui
                    .add(SoftButton::primary("复制").small().min_size(egui::vec2(56.0, 28.0)))
                    .clicked()
                {
                    do_copy = true;
                }
                if ui
                    .add(SoftButton::new("保存").small().min_size(egui::vec2(56.0, 28.0)))
                    .clicked()
                {
                    do_save = true;
                }
                if ui
                    .add(SoftButton::new("固定").small().min_size(egui::vec2(56.0, 28.0)))
                    .clicked()
                {
                    do_pin = true;
                }
                if ui
                    .add(SoftButton::new("关闭").small().min_size(egui::vec2(56.0, 28.0)))
                    .clicked()
                {
                    do_close = true;
                }
            } else if !self.finished {
                ui.label(
                    egui::RichText::new("Esc 停止")
                        .small()
                        .color(pal.muted),
                );
            }
        });

        if do_copy {
            if let Some(img) = &self.result_img {
                match copy_image(img) {
                    Ok(()) => {
                        self.status = "已复制到剪贴板".into();
                        self.status_error = false;
                    }
                    Err(err) => {
                        self.status = format!("复制失败：{err}");
                        self.status_error = true;
                    }
                }
            }
        }
        if do_save {
            if let Some(img) = &self.result_img {
                match save_image(&self.save_dir, img) {
                    Ok(path) => {
                        self.saved_path = Some(path.clone());
                        self.status = format!("已保存：{path}");
                        self.status_error = false;
                    }
                    Err(err) => {
                        self.status = format!("保存失败：{err}");
                        self.status_error = true;
                    }
                }
            }
        }
        if do_pin {
            if let Some(img) = &self.result_img {
                match self.spawn_pin(img) {
                    Ok(()) => {
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                    Err(err) => {
                        self.status = err;
                        self.status_error = true;
                    }
                }
            }
        }
        if do_stop {
            self.cancel.store(true, Ordering::Relaxed);
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.finished {
                do_close = true;
            } else {
                self.cancel.store(true, Ordering::Relaxed);
            }
        }
        if do_close {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        self.draw_border(&ctx);
        ctx.request_repaint_after(Duration::from_millis(60));
    }
}

fn start_capture_exclusion(titles: &[&'static str]) {
    #[cfg(windows)]
    for title in titles {
        let title: &'static str = *title;
        std::thread::spawn(move || {
            use windows::core::PCWSTR;
            use windows::Win32::UI::WindowsAndMessaging::{
                FindWindowW, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
            };
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            for _ in 0..80 {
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

/// args: [center_x, center_y, nx0, ny0, nx1, ny1, axis, interval_ms, max_frames,
///        save_dir, auto_save, bar_x, bar_y, border_x, border_y, border_w, border_h,
///        target_hwnd]
pub fn run_scroll(args: &[String]) -> i32 {
    let Some(instance) = crate::acquire_instance("Scroll") else {
        eprintln!("Zephin 滚动截图: 已有滚动截图实例在运行");
        return 0;
    };
    let f = |i: usize, d: f32| -> f32 {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d)
    };
    let i_f = |i: usize, d: i32| -> i32 {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d)
    };
    let center_abs = (i_f(0, 0), i_f(1, 0));
    let norm = (f(2, 0.0), f(3, 0.0), f(4, 1.0), f(5, 1.0));
    let axis = if args.get(6).map(String::as_str) == Some("h") {
        ScrollAxis::Horizontal
    } else {
        ScrollAxis::Vertical
    };
    let interval_ms = i_f(7, 380).clamp(120, 1000) as u64;
    let max_frames = i_f(8, 30).clamp(1, 80) as u32;
    let save_dir = args.get(9).cloned().unwrap_or_default();
    let auto_save = args.get(10).map(String::as_str) == Some("1");
    let bar_x = f(11, 80.0);
    let bar_y = f(12, 80.0);
    let border = (f(13, 0.0), f(14, 0.0), f(15, 0.0), f(16, 0.0));
    let target_hwnd = args
        .get(17)
        .and_then(|s| s.parse::<isize>().ok())
        .unwrap_or(0);

    let live = Arc::new(Mutex::new(ScrollLive::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let result_slot: Arc<Mutex<Option<Result<ScrollOutcome, String>>>> = Arc::new(Mutex::new(None));
    let params = ScrollParams {
        center_abs,
        norm,
        axis,
        interval_ms,
        max_frames,
        target_hwnd,
        cancel: cancel.clone(),
        live: live.clone(),
    };
    start_capture_exclusion(&[TITLE, BORDER_TITLE]);
    {
        let slot = result_slot.clone();
        std::thread::Builder::new()
            .name("zephin-scroll-capture".into())
            .spawn(move || {
                let res = capture_scrolling(&params);
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
            })
            .ok();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_position(Pos2::new(bar_x, bar_y))
            .with_inner_size([300.0, 430.0])
            // 不抢占前台：滚轮要注入给覆盖层之前的目标窗口
            .with_active(false),
        ..Default::default()
    };
    let dark = zephin_ui::theme::system_prefers_dark();
    let app = ScrollWin {
        live,
        last_gen: 0,
        live_tex: None,
        result: result_slot,
        result_img: None,
        result_tex: None,
        status: String::new(),
        status_error: false,
        finished: false,
        saved_path: None,
        save_dir,
        auto_save,
        cancel,
        center_abs,
        border_rect: border,
        show_border: true,
        axis,
        instance: Some(instance),
    };
    match eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| {
            zephin_ui::theme::apply_theme(&cc.egui_ctx, dark);
            zephin_ui::theme::install_fonts(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 滚动截图窗口启动失败: {err}");
            1
        }
    }
}
