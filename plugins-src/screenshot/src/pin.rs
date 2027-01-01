//! 固定到屏幕的置顶图片窗口（`--pin <png> <x> <y> <w> <h> <scale>`）。
//! 参考上游 Snow Shot：滚轮中等步进（10%）、Ctrl 细微（1%）、Shift 快速（25%），以光标位置为锚点缩放；
//! 边框使用上游固定贴图激活态颜色 #69B1FF（1px），不绘制外侧光晕/阴影。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind,
    ViewportCommand,
};
use image::RgbaImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

const MIN_ZOOM_PCT: f32 = 10.0;
const MAX_ZOOM_PCT: f32 = 500.0;

/// 贴图边框颜色（上游固定贴图激活态 #69B1FF）。
const BORDER_COLOR: (u8, u8, u8) = (105, 177, 255);
/// 贴图外围蓝色边框宽度（2 物理像素，绘制在图片外侧）。
const BORDER_WIDTH_PX: f32 = 2.0;

/// 分层窗口显形：设置 WS_EX_LAYERED 并把不透明度设为 `alpha`（0=完全不可见，255=正常）。
fn set_window_alpha(hwnd: isize, alpha: u8) {
    if hwnd == 0 {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongPtrW,
        WS_EX_LAYERED,
    };
    unsafe {
        let h = windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as isize);
        let _ = SetLayeredWindowAttributes(
            h,
            windows::Win32::Foundation::COLORREF(0),
            alpha,
            LWA_ALPHA,
        );
    }
}

/// 关闭窗口的 DWM 过渡动画（淡入淡出/缩放），避免贴图出现/关闭时闪一下。
fn disable_dwm_transitions(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED};
    unsafe {
        let disabled: i32 = 1;
        let _ = DwmSetWindowAttribute(
            windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void),
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &disabled as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

struct PinApp {
    tex: egui::TextureHandle,
    /// 图片四周为外描边预留的逻辑边距（2 物理像素 / dpr）
    pad: f32,
    /// 原始图像（用于复制/保存）
    image: RgbaImage,
    save_dir: String,
    feedback: Option<(String, bool, Instant)>,
    /// 当前图片显示尺寸（逻辑像素）
    image_size: egui::Vec2,
    /// 100% 缩放时的图片尺寸（逻辑像素）
    base_size: egui::Vec2,
    zoom_pct: f32,
    wheel_acc: f32,
    wheel_mode: u8,
    /// 贴图整体透明度（0.2~1.0）
    opacity: f32,
    /// 共享 OCR 资源
    shared_dir: String,
    ocr_model: String,
    data_dir: String,
    ocr_busy: bool,
    ocr_rx: Option<std::sync::mpsc::Receiver<Result<crate::ocr::OcrResult, String>>>,
    /// 首帧绘制完成后才显示窗口（避免空窗/白帧闪现）
    shown: bool,
    hwnd: isize,
    /// 显示后的帧计数：等到第 2 次 ui 调用（显示后首帧 swap 完成）再拉回不透明度 255
    alpha_frames: u8,
}

impl PinApp {
    fn new(
        ctx: &egui::Context,
        img: RgbaImage,
        size: egui::Vec2,
        pad: f32,
        save_dir: String,
        shared_dir: String,
        ocr_model: String,
        data_dir: String,
    ) -> Self {
        let (w, h) = img.dimensions();
        let color_image = egui::ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            img.as_raw(),
        );
        let tex = ctx.load_texture("zephin_pin_image", color_image, egui::TextureOptions::LINEAR);
        Self {
            tex,
            pad,
            image: img,
            save_dir,
            feedback: None,
            image_size: size,
            base_size: size,
            zoom_pct: 100.0,
            wheel_acc: 0.0,
            wheel_mode: 0,
            opacity: 1.0,
            shared_dir,
            ocr_model,
            data_dir,
            ocr_busy: false,
            ocr_rx: None,
            shown: false,
            hwnd: 0,
            alpha_frames: 0,
        }
    }

    fn start_ocr(&mut self, ctx: &egui::Context) {
        if self.ocr_busy {
            return;
        }
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "zephin-pin-ocr-{}-{}.png",
            std::process::id(),
            chrono::Local::now().timestamp_millis()
        ));
        if let Err(err) = self.image.save_with_format(&path, image::ImageFormat::Png) {
            self.feedback = Some((format!("OCR 准备失败：{err}"), true, Instant::now()));
            return;
        }
        let shared = self.shared_dir.clone();
        let data = self.data_dir.clone();
        let model = self.ocr_model.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = crate::ocr::recognize(&shared, &data, &model, &path);
            let _ = std::fs::remove_file(&path);
            let _ = tx.send(res);
        });
        self.ocr_rx = Some(rx);
        self.ocr_busy = true;
        self.feedback = Some(("正在识别文字…".into(), false, Instant::now()));
        ctx.request_repaint();
    }

    fn poll_ocr(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.ocr_rx else { return; };
        match rx.try_recv() {
            Ok(res) => {
                self.ocr_rx = None;
                self.ocr_busy = false;
                match res {
                    Ok(out) => {
                        let text = out.joined_text();
                        if text.trim().is_empty() {
                            self.feedback = Some(("未识别到文字".into(), true, Instant::now()));
                        } else if let Ok(mut cb) = arboard::Clipboard::new() {
                            match cb.set_text(text.clone()) {
                                Ok(()) => {
                                    self.feedback = Some((
                                        format!("OCR 已复制（{} 行）", out.lines.len()),
                                        false,
                                        Instant::now(),
                                    ));
                                }
                                Err(err) => {
                                    self.feedback = Some((format!("复制失败：{err}"), true, Instant::now()));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        self.feedback = Some((err, true, Instant::now()));
                    }
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(80));
            }
            Err(_) => {
                self.ocr_rx = None;
                self.ocr_busy = false;
            }
        }
    }

    fn apply_zoom(&mut self, ctx: &egui::Context, steps: i32, step: f32, outer: Rect, pointer: Pos2) {
        let current = self.zoom_pct.round();
        let level = current / step;
        let from = if steps > 0 {
            level.floor()
        } else {
            level.ceil()
        };
        let target = ((from + steps as f32) * step).clamp(MIN_ZOOM_PCT, MAX_ZOOM_PCT);
        if (target - current).abs() < 0.01 {
            return;
        }
        let new_size = self.base_size * (target / 100.0);
        let pad = self.pad;
        let old_image = Rect::from_min_size(Pos2::new(pad, pad), self.image_size);
        // 以光标在图片中的相对位置为锚点（落在阴影/窗口外时夹到边缘）
        let fx = ((pointer.x - old_image.left()) / old_image.width().max(1.0)).clamp(0.0, 1.0);
        let fy = ((pointer.y - old_image.top()) / old_image.height().max(1.0)).clamp(0.0, 1.0);
        let cursor_global = outer.min + (pointer - Pos2::ZERO);
        let new_outer_min = Pos2::new(
            cursor_global.x - (pad + fx * new_size.x),
            cursor_global.y - (pad + fy * new_size.y),
        );
        self.zoom_pct = target;
        self.image_size = new_size;
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(
            new_size.x + pad * 2.0,
            new_size.y + pad * 2.0,
        )));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(new_outer_min));
    }
}

impl eframe::App for PinApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.hwnd == 0 {
            if let Ok(h) = frame.window_handle() {
                if let RawWindowHandle::Win32(h) = h.as_raw() {
                    self.hwnd = h.hwnd.get() as isize;
                    disable_dwm_transitions(self.hwnd);
                }
            }
        }
        self.poll_ocr(&ctx);
        let full = ui.max_rect();
        let dark = ui.visuals().dark_mode;
        let painter = ui.painter().clone();
        let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
        let pad = self.pad;
        let image_rect = full.shrink(pad);

        let pointer = ui.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()));
        let hovering_image = pointer.map(|p| image_rect.contains(p)).unwrap_or(false);

        let op = self.opacity.clamp(0.2, 1.0);
        // 图片本体（带整体透明度）
        let img_tint = Color32::from_rgba_unmultiplied(255, 255, 255, (op * 255.0) as u8);
        painter.image(self.tex.id(), image_rect, uv, img_tint);
        // 2px 蓝色边框：画在贴图外围（On the outside），随整体透明度淡出
        let border = Color32::from_rgba_unmultiplied(
            BORDER_COLOR.0,
            BORDER_COLOR.1,
            BORDER_COLOR.2,
            (op * 255.0).round() as u8,
        );
        let border_w = if pad > 0.0 { pad } else { BORDER_WIDTH_PX };
        painter.rect_stroke(
            image_rect,
            CornerRadius::ZERO,
            Stroke::new(border_w, border),
            StrokeKind::Outside,
        );

        // 悬浮在固定图上时显示「复制 / 保存」按钮（位于图片左上角内）
        let btn_w = 46.0_f32;
        let btn_h = 26.0_f32;
        let btn_gap = 5.0_f32;
        let pill_pad = 5.0_f32;
        let pill_w = btn_w * 4.0 + btn_gap * 3.0 + pill_pad * 2.0;
        let pill_h = btn_h + pill_pad * 2.0;
        let pill = Rect::from_min_size(
            Pos2::new(image_rect.left() + 8.0, image_rect.top() + 8.0),
            egui::vec2(pill_w, pill_h),
        );
        let copy_rect = Rect::from_min_size(
            Pos2::new(pill.left() + pill_pad, pill.top() + pill_pad),
            egui::vec2(btn_w, btn_h),
        );
        let save_rect = Rect::from_min_size(
            Pos2::new(copy_rect.right() + btn_gap, pill.top() + pill_pad),
            egui::vec2(btn_w, btn_h),
        );
        let ocr_rect = Rect::from_min_size(
            Pos2::new(save_rect.right() + btn_gap, pill.top() + pill_pad),
            egui::vec2(btn_w, btn_h),
        );
        let alpha_rect = Rect::from_min_size(
            Pos2::new(ocr_rect.right() + btn_gap, pill.top() + pill_pad),
            egui::vec2(btn_w, btn_h),
        );

        // 拖动移动窗口（先注册图片区域手势，关闭/操作按钮后注册以优先命中）
        let drag_resp = ui.interact(
            image_rect,
            egui::Id::unique("zephin_pin_body"),
            Sense::click_and_drag(),
        );
        let close_sz = 24.0;
        let close_rect = Rect::from_min_size(
            Pos2::new(image_rect.right() - close_sz - 6.0, image_rect.top() + 6.0),
            egui::vec2(close_sz, close_sz),
        );
        let close_resp = ui.interact(
            close_rect,
            egui::Id::unique("zephin_pin_close"),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
        let hovered = close_resp.hovered();
        let bg = if hovered {
            Color32::from_rgba_unmultiplied(220, 60, 60, 235)
        } else {
            Color32::from_rgba_unmultiplied(20, 20, 24, 170)
        };
        painter.circle_filled(close_rect.center(), close_sz * 0.5, bg);
        let c = close_rect.center();
        let arm = 5.0;
        painter.line_segment(
            [Pos2::new(c.x - arm, c.y - arm), Pos2::new(c.x + arm, c.y + arm)],
            Stroke::new(2.0, Color32::WHITE),
        );
        painter.line_segment(
            [Pos2::new(c.x + arm, c.y - arm), Pos2::new(c.x - arm, c.y + arm)],
            Stroke::new(2.0, Color32::WHITE),
        );
        if close_resp.clicked() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        if drag_resp.hovered() && !hovered {
            ctx.set_cursor_icon(CursorIcon::Grab);
        }
        // 悬浮操作按钮：复制 / 保存
        let mut do_copy = false;
        let mut do_save = false;
        let mut do_ocr = false;
        let mut do_alpha = false;
        let copy_resp = ui
            .interact(copy_rect, egui::Id::unique("zephin_pin_copy"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let save_resp = ui
            .interact(save_rect, egui::Id::unique("zephin_pin_save"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let ocr_resp = ui
            .interact(ocr_rect, egui::Id::unique("zephin_pin_ocr"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let alpha_resp = ui
            .interact(alpha_rect, egui::Id::unique("zephin_pin_alpha"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if hovering_image {
            let pal = zephin_ui::theme::palette(dark);
            let pill_bg = if dark {
                Color32::from_rgba_unmultiplied(32, 32, 38, 235)
            } else {
                Color32::from_rgba_unmultiplied(250, 250, 252, 240)
            };
            painter.rect_filled(pill, CornerRadius::same(9), pill_bg);
            painter.rect_stroke(
                pill,
                CornerRadius::same(9),
                Stroke::new(1.0, pal.border),
                StrokeKind::Inside,
            );
            for (rect, label, hovered) in [
                (copy_rect, "复制", copy_resp.hovered()),
                (save_rect, "保存", save_resp.hovered()),
                (ocr_rect, if self.ocr_busy { "…" } else { "OCR" }, ocr_resp.hovered()),
                (alpha_rect, "透明", alpha_resp.hovered()),
            ] {
                let fill = if hovered {
                    pal.accent
                } else if dark {
                    Color32::from_rgba_unmultiplied(55, 55, 64, 235)
                } else {
                    Color32::from_rgb(232, 238, 247)
                };
                let text_color = if hovered {
                    Color32::WHITE
                } else if dark {
                    Color32::from_rgb(238, 238, 244)
                } else {
                    Color32::from_rgb(26, 32, 44)
                };
                painter.rect_filled(rect, CornerRadius::same(6), fill);
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::proportional(12.5),
                    text_color,
                );
            }
            if copy_resp.clicked() {
                do_copy = true;
            }
            if save_resp.clicked() {
                do_save = true;
            }
            if ocr_resp.clicked() {
                do_ocr = true;
            }
            if alpha_resp.clicked() {
                do_alpha = true;
            }
        }
        if do_ocr {
            self.start_ocr(&ctx);
        }
        if do_alpha {
            self.opacity = match self.opacity {
                x if x > 0.9 => 0.8,
                x if x > 0.7 => 0.6,
                x if x > 0.5 => 0.4,
                x if x > 0.3 => 0.25,
                _ => 1.0,
            };
            self.feedback = Some((
                format!("透明度 {}%", (self.opacity * 100.0).round() as i32),
                false,
                Instant::now(),
            ));
            ctx.request_repaint();
        }
        if do_copy {
            match crate::copy_rgba_to_clipboard(&self.image) {
                Ok(()) => self.feedback = Some(("已复制到剪贴板".into(), false, Instant::now())),
                Err(err) => self.feedback = Some((format!("复制失败：{err}"), true, Instant::now())),
            }
            ctx.request_repaint();
        }
        if do_save {
            match crate::save_rgba_png(&self.image, &self.save_dir, "Screenshot") {
                Ok(_) => self.feedback = Some(("已保存".into(), false, Instant::now())),
                Err(err) => self.feedback = Some((format!("保存失败：{err}"), true, Instant::now())),
            }
            ctx.request_repaint();
        }
        // 操作结果提示（1.6 秒后自动消失）
        if let Some((text, is_err, at)) = &self.feedback {
            let age = at.elapsed();
            if age >= Duration::from_millis(1600) {
                self.feedback = None;
            } else {
                let pal = zephin_ui::theme::palette(dark);
                let text_color = if *is_err { pal.danger } else { pal.text };
                let galley = painter.layout_no_wrap(
                    text.clone(),
                    FontId::proportional(12.0),
                    text_color,
                );
                let pad = egui::vec2(9.0, 5.0);
                let chip_size = galley.size() + pad * 2.0;
                let chip_pos = Pos2::new(
                    (image_rect.center().x - chip_size.x / 2.0)
                        .max(image_rect.left() + 6.0)
                        .min((image_rect.right() - chip_size.x - 6.0).max(image_rect.left() + 6.0)),
                    (image_rect.bottom() - chip_size.y - 10.0)
                        .max(image_rect.top() + 6.0),
                );
                let chip = Rect::from_min_size(chip_pos, chip_size);
                let chip_bg = if dark {
                    Color32::from_rgba_unmultiplied(24, 24, 28, 235)
                } else {
                    Color32::from_rgba_unmultiplied(252, 252, 255, 240)
                };
                painter.rect_filled(chip, CornerRadius::same(8), chip_bg);
                painter.rect_stroke(
                    chip,
                    CornerRadius::same(8),
                    Stroke::new(1.0, pal.border),
                    StrokeKind::Inside,
                );
                painter.galley(chip_pos + pad, galley, text_color);
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }

        let over_close = pointer.map(|p| close_rect.contains(p)).unwrap_or(false);
        let over_actions = hovering_image
            && pointer
                .map(|p| {
                    copy_rect.contains(p)
                        || save_rect.contains(p)
                        || ocr_rect.contains(p)
                        || alpha_rect.contains(p)
                })
                .unwrap_or(false);
        if drag_resp.drag_started() && !over_close && !over_actions {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }

        // 滚轮缩放：直接滚轮=中等（10%），Ctrl=细微（1%），Shift=快速（25%）
        let (ctrl, shift) = ui.input(|i| (i.modifiers.ctrl, i.modifiers.shift));
        let mode = if ctrl { 1u8 } else if shift { 2u8 } else { 0u8 };
        if mode != self.wheel_mode {
            self.wheel_mode = mode;
            self.wheel_acc = 0.0;
        }
        let step = match mode {
            1 => 1.0_f32,
            2 => 25.0_f32,
            _ => 10.0_f32,
        };
        let mut wheel_units = 0.0_f32;
        ui.input(|i| {
            for ev in &i.events {
                if let egui::Event::MouseWheel { unit, delta, .. } = ev {
                    let lines = match unit {
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Point => delta.y / 40.0,
                        egui::MouseWheelUnit::Page => delta.y * 3.0,
                    };
                    wheel_units += lines;
                }
            }
        });
        if wheel_units.abs() > 0.001 {
            self.wheel_acc += wheel_units;
        }
        let steps = if self.wheel_acc >= 1.0 || self.wheel_acc <= -1.0 {
            let n = self.wheel_acc.trunc() as i32;
            self.wheel_acc -= n as f32;
            n
        } else {
            0
        };
        if steps != 0 {
            let outer = ui
                .input(|i| i.viewport().outer_rect)
                .unwrap_or(Rect::from_min_size(Pos2::ZERO, full.size()));
            let pointer = ui
                .input(|i| i.pointer.hover_pos())
                .unwrap_or(full.center());
            self.apply_zoom(&ctx, steps, step, outer, pointer);
            ctx.request_repaint();
        }

        // Esc 关闭
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }

        // 三阶段显形：alpha=0 显示（透明）→ 显示后首帧渲染并 swap → 第 2 次 ui 再拉回 255。
        if self.shown && self.alpha_frames < 2 && self.hwnd != 0 {
            self.alpha_frames = self.alpha_frames.saturating_add(1);
            if self.alpha_frames == 2 {
                set_window_alpha(self.hwnd, 255);
            } else {
                ctx.request_repaint();
            }
        }
        // 首帧内容已绘制（贴图纹理已上传）后再显示窗口，避免先出现空窗再出图的一闪
        if !self.shown {
            self.shown = true;
            if self.hwnd != 0 {
                set_window_alpha(self.hwnd, 0);
                self.alpha_frames = 0;
            }
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            ctx.request_repaint();
        }
    }
}

/// 入口：args = [png_path, physical_x, physical_y, physical_w, physical_h, scale, save_dir]
pub fn run_pin(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("Zephin 截图: --pin 缺少图片路径");
        return 2;
    };
    let path = PathBuf::from(path);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("Zephin 截图: 读取固定图片失败: {err}");
            return 2;
        }
    };
    // 图片已读入内存，立即清理临时文件
    let _ = std::fs::remove_file(&path);
    let img = match image::load_from_memory(&bytes) {
        Ok(i) => i.to_rgba8(),
        Err(err) => {
            eprintln!("Zephin 截图: 解码固定图片失败: {err}");
            return 2;
        }
    };
    let px: f32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100.0);
    let py: f32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100.0);
    let pw: f32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(img.width() as f32);
    let ph: f32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(img.height() as f32);
    let scale: f32 = args
        .get(5)
        .and_then(|s| s.parse().ok())
        .unwrap_or(1.0_f32)
        .max(0.25);
    let save_dir = args.get(6).cloned().unwrap_or_default();
    let shared_dir = std::env::var("ZEPHIN_PIN_SHARED_DIR").unwrap_or_default();
    let ocr_model = std::env::var("ZEPHIN_PIN_OCR_MODEL").unwrap_or_else(|_| "small".into());
    let data_dir = std::env::var("ZEPHIN_DATA_DIR").unwrap_or_default();
    let img_size = egui::vec2((pw / scale).max(40.0), (ph / scale).max(40.0));
    // 外围蓝色边框：窗口四周预留 2 物理像素，图片位置/大小保持原屏幕坐标不变
    let pad = BORDER_WIDTH_PX / scale;
    let pos = egui::pos2(px / scale - pad, py / scale - pad);
    let win_size = egui::vec2(img_size.x + pad * 2.0, img_size.y + pad * 2.0);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zephin 固定截图")
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_position(pos)
            .with_inner_size(win_size)
            .with_visible(false)
            .with_active(false),
        ..Default::default()
    };
    let dark = zephin_ui::theme::system_prefers_dark();
    match eframe::run_native(
        "Zephin 固定截图",
        options,
        Box::new(move |cc| {
            zephin_ui::theme::apply_theme(&cc.egui_ctx, dark);
            Ok(Box::new(PinApp::new(
                &cc.egui_ctx,
                img,
                img_size,
                pad,
                save_dir,
                shared_dir,
                ocr_model,
                data_dir,
            )))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 截图: 固定窗口启动失败: {err}");
            1
        }
    }
}
