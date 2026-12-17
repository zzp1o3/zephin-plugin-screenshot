//! 固定到屏幕的置顶图片窗口（`--pin <png> <x> <y> <w> <h> <scale>`）。
//! 参考上游 Snow Shot 的固定窗缩放：滚轮中等步进（10%）、Ctrl 细微（1%）、Shift 快速（25%），
//! 以光标位置为锚点缩放；浅色模式使用黑色背景光晕、深色模式使用白色背景光晕。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, StrokeKind,
    ViewportCommand,
};
use image::RgbaImage;

/// 图片四周为背景光晕预留的逻辑像素。
const GLOW_PAD: f32 = 14.0;
const MIN_ZOOM_PCT: f32 = 10.0;
const MAX_ZOOM_PCT: f32 = 500.0;

struct PinApp {
    tex: egui::TextureHandle,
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
}

impl PinApp {
    fn new(ctx: &egui::Context, img: RgbaImage, size: egui::Vec2, save_dir: String) -> Self {
        let (w, h) = img.dimensions();
        let color_image = egui::ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            img.as_raw(),
        );
        let tex = ctx.load_texture("zephin_pin_image", color_image, egui::TextureOptions::LINEAR);
        Self {
            tex,
            image: img,
            save_dir,
            feedback: None,
            image_size: size,
            base_size: size,
            zoom_pct: 100.0,
            wheel_acc: 0.0,
            wheel_mode: 0,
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
        let old_image = Rect::from_min_size(
            Pos2::new(GLOW_PAD, GLOW_PAD),
            self.image_size,
        );
        // 以光标在图片中的相对位置为锚点（落在光晕/窗口外时夹到边缘）
        let fx = ((pointer.x - old_image.left()) / old_image.width().max(1.0)).clamp(0.0, 1.0);
        let fy = ((pointer.y - old_image.top()) / old_image.height().max(1.0)).clamp(0.0, 1.0);
        let cursor_global = outer.min + (pointer - Pos2::ZERO);
        let new_outer_min = Pos2::new(
            cursor_global.x - (GLOW_PAD + fx * new_size.x),
            cursor_global.y - (GLOW_PAD + fy * new_size.y),
        );
        self.zoom_pct = target;
        self.image_size = new_size;
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(
            new_size.x + GLOW_PAD * 2.0,
            new_size.y + GLOW_PAD * 2.0,
        )));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(new_outer_min));
    }
}

impl eframe::App for PinApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let full = ui.max_rect();
        let dark = ui.visuals().dark_mode;
        let painter = ui.painter().clone();
        let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
        let image_rect = full.shrink(GLOW_PAD);

        // 背景光晕：浅色模式黑色、深色模式白色；多层半透明矩形叠加出柔和过渡
        let glow_rgb = if dark { 255u8 } else { 0u8 };
        let layer_alpha = if dark { 10u8 } else { 12u8 };
        let layers = GLOW_PAD as i32;
        for k in (1..=layers).rev() {
            let spread = k as f32 * 0.9;
            let color = Color32::from_rgba_unmultiplied(glow_rgb, glow_rgb, glow_rgb, layer_alpha);
            painter.rect_filled(image_rect.expand(spread), CornerRadius::same(6), color);
        }

        painter.image(self.tex.id(), image_rect, uv, Color32::WHITE);
        let border = if dark {
            Color32::from_rgba_unmultiplied(255, 255, 255, 80)
        } else {
            Color32::from_rgba_unmultiplied(0, 0, 0, 45)
        };
        painter.rect_stroke(
            image_rect,
            CornerRadius::ZERO,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );

        let pointer = ui.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()));
        let hovering_image = pointer.map(|p| image_rect.contains(p)).unwrap_or(false);

        // 悬浮在固定图上时显示「复制 / 保存」按钮（位于图片左上角内）
        let btn_w = 48.0_f32;
        let btn_h = 26.0_f32;
        let btn_gap = 6.0_f32;
        let pill_pad = 5.0_f32;
        let pill_w = btn_w * 2.0 + btn_gap + pill_pad * 2.0;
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
        let copy_resp = ui
            .interact(copy_rect, egui::Id::unique("zephin_pin_copy"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let save_resp = ui
            .interact(save_rect, egui::Id::unique("zephin_pin_save"), Sense::click())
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
                .map(|p| copy_rect.contains(p) || save_rect.contains(p))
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
    let img_size = egui::vec2((pw / scale).max(40.0), (ph / scale).max(40.0));
    // 窗口比图片大一圈，留出透明光晕绘制区域
    let pos = egui::pos2(px / scale - GLOW_PAD, py / scale - GLOW_PAD);
    let win_size = egui::vec2(img_size.x + GLOW_PAD * 2.0, img_size.y + GLOW_PAD * 2.0);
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
            .with_active(true),
        ..Default::default()
    };
    let dark = zephin_ui::theme::system_prefers_dark();
    match eframe::run_native(
        "Zephin 固定截图",
        options,
        Box::new(move |cc| {
            zephin_ui::theme::apply_theme(&cc.egui_ctx, dark);
            Ok(Box::new(PinApp::new(&cc.egui_ctx, img, img_size, save_dir)))
        }),
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Zephin 截图: 固定窗口启动失败: {err}");
            1
        }
    }
}
