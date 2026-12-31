//! 标注图形模型与 egui 绘制（预览与导出共用同一套渲染）。

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Stroke, StrokeKind};
use image::RgbaImage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Move,
    Rect,
    Ellipse,
    Arrow,
    Line,
    Pen,
    Highlight,
    Mosaic,
    Text,
    Number,
    Eraser,
    Symbol,
    Bubble,
    Bracket,
    Spotlight,
    Measure,
    Watermark,
}

impl Tool {
    pub const ALL: [Tool; 17] = [
        Tool::Move,
        Tool::Rect,
        Tool::Ellipse,
        Tool::Arrow,
        Tool::Line,
        Tool::Pen,
        Tool::Highlight,
        Tool::Mosaic,
        Tool::Text,
        Tool::Number,
        Tool::Symbol,
        Tool::Bubble,
        Tool::Bracket,
        Tool::Spotlight,
        Tool::Measure,
        Tool::Watermark,
        Tool::Eraser,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tool::Move => "移动",
            Tool::Rect => "矩形",
            Tool::Ellipse => "椭圆",
            Tool::Arrow => "箭头",
            Tool::Line => "直线",
            Tool::Pen => "画笔",
            Tool::Highlight => "高亮",
            Tool::Mosaic => "马赛克",
            Tool::Text => "文字",
            Tool::Number => "序号",
            Tool::Eraser => "橡皮",
            Tool::Symbol => "符号",
            Tool::Bubble => "气泡",
            Tool::Bracket => "括号",
            Tool::Spotlight => "聚光",
            Tool::Measure => "测距",
            Tool::Watermark => "水印",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Tool::Move => "V",
            Tool::Rect => "R",
            Tool::Ellipse => "O",
            Tool::Arrow => "A",
            Tool::Line => "L",
            Tool::Pen => "B",
            Tool::Highlight => "H",
            Tool::Mosaic => "M",
            Tool::Text => "T",
            Tool::Number => "N",
            Tool::Eraser => "E",
            Tool::Symbol => "F",
            Tool::Bubble => "Q",
            Tool::Bracket => "K",
            Tool::Spotlight => "S",
            Tool::Measure => "D",
            Tool::Watermark => "W",
        }
    }

    /// 是否依赖已在进行的拖拽绘制。
    pub fn is_draggable(self) -> bool {
        matches!(
            self,
            Tool::Rect
                | Tool::Ellipse
                | Tool::Arrow
                | Tool::Line
                | Tool::Pen
                | Tool::Highlight
                | Tool::Mosaic
                | Tool::Bracket
                | Tool::Spotlight
                | Tool::Measure
        )
    }
}

#[derive(Debug, Clone)]
pub enum Shape {
    Rect { a: Pos2, b: Pos2 },
    Ellipse { a: Pos2, b: Pos2 },
    Arrow { a: Pos2, b: Pos2 },
    Line { a: Pos2, b: Pos2 },
    Pen { points: Vec<Pos2> },
    Highlight { a: Pos2, b: Pos2 },
    Mosaic { a: Pos2, b: Pos2 },
    Text { pos: Pos2, text: String },
    Number { pos: Pos2, n: u32 },
    /// 印章符号：kind 0 勾 / 1 叉 / 2 问号 / 3 叹号 / 4 星 / 5 箭头
    Symbol { pos: Pos2, kind: u8 },
    /// 气泡对话框
    Bubble { pos: Pos2, text: String },
    /// 括号（大括号）标注
    Bracket { a: Pos2, b: Pos2 },
    /// 聚光圈（选区其余部分压暗）
    Spotlight { a: Pos2, b: Pos2 },
    /// 测距标注
    Measure { a: Pos2, b: Pos2 },
    /// 斜向重复水印
    Watermark { pos: Pos2, text: String },
}

#[derive(Debug, Clone)]
pub struct Annotation {
    pub shape: Shape,
    pub color: Color32,
    pub width: f32,
    pub font_size: f32,
    /// 线型：0 实线、1 虚线、2 点线
    pub dash: u8,
    /// 矩形/椭圆是否填充
    pub filled: bool,
    /// 箭头样式编码：path(0 直线/1 曲线/2 折线) + 3*head(0..4) + 15*双向
    pub arrow_kind: u8,
    /// 曲线箭头的弯曲系数（控制点相对 a→b 中点的垂直偏移，占长度的比例）
    pub arrow_bend: f32,
    /// 文字样式：加粗 / 斜体 / 下划线 / 删除线
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// 文字对齐：0 左 1 中 2 右
    pub align: u8,
    /// 文字底色
    pub text_bg: bool,
    /// 文字描边
    pub text_stroke: bool,
    /// 矩形圆角半径
    pub radius: f32,
    /// 马赛克块大小（0 = 自动）
    pub mosaic_block: f32,
}

impl Annotation {
    /// 带默认样式的便捷构造（供 overlay 使用）。
    pub fn plain(shape: Shape, color: Color32, width: f32, font_size: f32) -> Self {
        Self {
            shape,
            color,
            width,
            font_size,
            dash: 0,
            filled: false,
            arrow_kind: 0,
            arrow_bend: 0.22,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            align: 0,
            text_bg: false,
            text_stroke: false,
            radius: 0.0,
            mosaic_block: 0.0,
        }
    }
}

/// 箭头样式编码：path(0 直线/1 曲线/2 折线) + 3*head(0 实心/1 开放/2 空心/3 圆点/4 锥形) + 15*双向
fn arrow_parts(kind: u8) -> (u8, u8, bool) {
    (kind % 3, (kind / 3) % 5, kind >= 15)
}

fn arrow_head_len(width: f32) -> f32 {
    (width * 4.2).max(16.0)
}

struct ArrowGeom {
    path: Vec<Pos2>,
    heads: Vec<(Pos2, Pos2)>,
    head_style: u8,
}

fn trim_end(pts: &mut Vec<Pos2>, dist: f32) {
    if dist <= 0.0 || pts.len() < 2 {
        return;
    }
    let mut remain = dist;
    while pts.len() >= 2 {
        let n = pts.len();
        let a = pts[n - 2];
        let b = pts[n - 1];
        let seg = (b - a).length();
        if seg <= remain {
            pts.pop();
            remain -= seg;
        } else {
            let dir = (b - a) / seg.max(0.001);
            pts[n - 1] = b - dir * remain;
            break;
        }
    }
}

fn trim_start(pts: &mut Vec<Pos2>, dist: f32) {
    if dist <= 0.0 || pts.len() < 2 {
        return;
    }
    pts.reverse();
    trim_end(pts, dist);
    pts.reverse();
}

fn build_arrow(kind: u8, a: Pos2, b: Pos2, width: f32, bend: f32) -> ArrowGeom {
    let (path_kind, head_style, double) = arrow_parts(kind);
    let mut path = match path_kind {
        1 => {
            let delta = b - a;
            let len = delta.length().max(1.0);
            let perp = egui::vec2(-delta.y, delta.x) / len * (len * bend);
            let ctrl = Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5) + perp;
            let mut pts = Vec::with_capacity(21);
            for i in 0..=20 {
                let t = i as f32 / 20.0;
                let mt = 1.0 - t;
                pts.push(Pos2::new(
                    mt * mt * a.x + 2.0 * mt * t * ctrl.x + t * t * b.x,
                    mt * mt * a.y + 2.0 * mt * t * ctrl.y + t * t * b.y,
                ));
            }
            pts
        }
        2 => vec![a, Pos2::new(b.x, a.y), b],
        _ => vec![a, b],
    };
    let mut heads = Vec::new();
    if path.len() >= 2 {
        let n = path.len();
        heads.push((path[n - 1], path[n - 2]));
        if double {
            heads.push((path[0], path[1]));
        }
    }
    // 线杆在箭头根部收住，避免粗线从三角/空心/圆点头部里顶出来
    let head_len = arrow_head_len(width);
    let trim = match head_style {
        0 => head_len * 0.95,
        1 => head_len * 0.45,
        2 => head_len * 0.95,
        3 => (width * 1.8).max(6.0) * 0.6,
        4 => head_len * 0.95,
        _ => 0.0,
    };
    let n = path.len();
    if n >= 2 && heads.len() == 2 {
        trim_start(&mut path, trim);
        trim_end(&mut path, trim);
    } else if n >= 2 {
        trim_end(&mut path, trim);
    }
    ArrowGeom {
        path,
        heads,
        head_style,
    }
}

/// 计算箭头尖端三角形的底边中点和两翼点；尺寸随线宽同步缩放。
fn arrow_head_points(tip: Pos2, prev: Pos2, width: f32) -> (Pos2, Pos2, Pos2) {
    let delta = tip - prev;
    let len = delta.length().max(0.001);
    let dir = delta / len;
    let head = arrow_head_len(width).min(len.max(arrow_head_len(width) * 0.5));
    let perp = egui::vec2(-dir.y, dir.x);
    let base = tip - dir * head;
    let left = base + perp * head * 0.58;
    let right = base - perp * head * 0.58;
    (base, left, right)
}

fn paint_arrow_head(
    painter: &egui::Painter,
    tip: Pos2,
    prev: Pos2,
    width: f32,
    style: u8,
    color: Color32,
) {
    let stroke = Stroke::new(width.max(1.0), color);
    let (_, left, right) = arrow_head_points(tip, prev, width);
    match style {
        1 => {
            // 开放箭头：两翼与尖点组成一条折线，使用斜接拐角，粗细与线宽一致，整体更利落
            let s = Stroke::new((width * 1.05).max(1.6), color);
            painter.add(egui::Shape::line(vec![left, tip, right], s));
        }
        2 => {
            let sw = (width * 0.75).max(1.5);
            let s = Stroke::new(sw, color);
            painter.line_segment([tip, left], s);
            painter.line_segment([left, right], s);
            painter.line_segment([right, tip], s);
        }
        3 => {
            let r = (width * 1.8).max(6.0);
            painter.circle_filled(tip, r, color);
        }
        _ => {
            painter.add(egui::Shape::convex_polygon(vec![tip, left, right], color, Stroke::NONE));
        }
    }
}

/// 锥形箭头：从尾部细逐渐变粗到箭头根部，再拼接实心三角头（视觉上更有冲击力）。
fn paint_tapered_arrow(
    painter: &egui::Painter,
    geom: &ArrowGeom,
    width: f32,
    color: Color32,
) {
    let pts = &geom.path;
    if pts.len() < 2 {
        return;
    }
    let w0 = (width * 0.22).max(0.8);
    let w1 = (width * 1.75).max(3.0);
    // 计算每个采样点的法线（取相邻段方向的平均），沿路径按比例确定半宽
    let mut lefts = Vec::with_capacity(pts.len());
    let mut rights = Vec::with_capacity(pts.len());
    let total_segs = (pts.len() - 1) as f32;
    for i in 0..pts.len() {
        let prev = pts[i.saturating_sub(1)];
        let next = pts[(i + 1).min(pts.len() - 1)];
        let mut dir = next - prev;
        if dir.length() < 0.001 {
            dir = *pts.last().unwrap() - pts[0];
        }
        let dir = dir / dir.length().max(0.001);
        let normal = egui::vec2(-dir.y, dir.x);
        let t = if total_segs > 0.0 { i as f32 / total_segs } else { 0.0 };
        let half = (w0 + (w1 - w0) * t) * 0.5;
        lefts.push(pts[i] + normal * half);
        rights.push(pts[i] - normal * half);
    }
    for i in 1..pts.len() {
        painter.add(egui::Shape::convex_polygon(
            vec![lefts[i - 1], rights[i - 1], rights[i], lefts[i]],
            color,
            Stroke::NONE,
        ));
    }
    for (tip, prev) in &geom.heads {
        let (_, l, r) = arrow_head_points(*tip, *prev, width);
        painter.add(egui::Shape::convex_polygon(
            vec![*tip, l, r],
            color,
            Stroke::NONE,
        ));
    }
}

fn dash_params(width: f32, dash: u8) -> (f32, f32) {
    match dash {
        1 => (width.mul_add(2.2, 4.0).max(6.0), (width * 1.4).max(4.0)),
        2 => ((width * 0.6).max(1.5), (width * 1.8).max(2.5)),
        _ => (0.0, 0.0),
    }
}

fn paint_path(painter: &egui::Painter, pts: &[Pos2], color: Color32, width: f32, dash: u8, closed: bool) {
    if pts.len() < 2 {
        return;
    }
    let stroke = Stroke::new(width.max(1.0), color);
    let mut path: Vec<Pos2> = pts.to_vec();
    if closed && path.first() != path.last() {
        path.push(path[0]);
    }
    if dash == 0 {
        painter.add(egui::Shape::line(path, stroke));
    } else {
        let (d, g) = dash_params(width, dash);
        painter.extend(egui::Shape::dashed_line(&path, stroke, d, g));
    }
}

/// 逐行排版文字（支持斜体/下划线/删除线），返回每行 galley。
fn layout_text_lines(
    painter: &egui::Painter,
    text: &str,
    font_size: f32,
    color: Color32,
    italic: bool,
    underline: bool,
    strike: bool,
) -> Vec<std::sync::Arc<egui::Galley>> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let mut job = egui::text::LayoutJob::default();
        let fmt = egui::TextFormat {
            font_id: FontId::proportional(font_size.max(10.0)),
            color,
            italics: italic,
            underline: if underline { Stroke::new(1.2, color) } else { Stroke::NONE },
            strikethrough: if strike { Stroke::new(1.2, color) } else { Stroke::NONE },
            ..Default::default()
        };
        job.append(if line.is_empty() { " " } else { line }, 0.0, fmt);
        out.push(painter.layout_job(job));
    }
    out
}

fn text_block_size(lines: &[std::sync::Arc<egui::Galley>]) -> egui::Vec2 {
    let w = lines.iter().map(|g| g.size().x).fold(0.0_f32, f32::max);
    let h = lines.iter().map(|g| g.size().y).sum::<f32>().max(1.0);
    egui::vec2(w, h)
}

/// 绘制带全部文字样式（对齐/描边/底色/加粗/斜体/下划线/删除线）的文本块。
fn paint_text_block(
    painter: &egui::Painter,
    pos: Pos2,
    text: &str,
    font_size: f32,
    color: Color32,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    align: u8,
    text_bg: bool,
    text_stroke: bool,
) {
    let lines = layout_text_lines(painter, text, font_size, color, italic, underline, strike);
    let size = text_block_size(&lines);
    if text_bg {
        let bg = Rect::from_min_size(pos, size).expand(4.0);
        painter.rect_filled(
            bg,
            egui::CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 64),
        );
    }
    let mut y = pos.y;
    for g in &lines {
        let lw = g.size().x;
        let lh = g.size().y;
        let x = match align {
            1 => pos.x + (size.x - lw) * 0.5,
            2 => pos.x + (size.x - lw),
            _ => pos.x,
        };
        let p = Pos2::new(x, y);
        if text_stroke {
            let sc = if color.r() as u32 + color.g() as u32 + color.b() as u32 > 380 {
                Color32::from_rgb(20, 20, 20)
            } else {
                Color32::WHITE
            };
            for (dx, dy) in [(-1.3, 0.0), (1.3, 0.0), (0.0, -1.3), (0.0, 1.3), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0)] {
                painter.galley(p + egui::vec2(dx, dy), g.clone(), sc);
            }
        }
        painter.galley(p, g.clone(), color);
        if bold {
            painter.galley(p + egui::vec2(0.7, 0.0), g.clone(), color);
        }
        y += lh;
    }
}

/// 括号路径点：大括号（沿 a→b 的外接框左侧），开口朝右。
fn bracket_points(a: Pos2, b: Pos2) -> Vec<Pos2> {
    let r = Rect::from_two_pos(a, b);
    let l = r.left();
    let rr = r.right();
    let t = r.top();
    let bt = r.bottom();
    let mid = (t + bt) * 0.5;
    let h = (bt - t) * 0.5;
    let w = (rr - l).max(2.0);
    let mut pts = Vec::new();
    fn push_quad(pts: &mut Vec<Pos2>, p0: Pos2, p1: Pos2, p2: Pos2, steps: usize) {
        for i in 1..=steps {
            let u = i as f32 / steps as f32;
            let v = 1.0 - u;
            pts.push(Pos2::new(
                v * v * p0.x + 2.0 * v * u * p1.x + u * u * p2.x,
                v * v * p0.y + 2.0 * v * u * p1.y + u * u * p2.y,
            ));
        }
    }
    pts.push(Pos2::new(rr, t));
    push_quad(&mut pts, Pos2::new(rr, t), Pos2::new(l, t), Pos2::new(l, t + h * 0.18), 10);
    push_quad(&mut pts, Pos2::new(l, t + h * 0.18), Pos2::new(l, mid - h * 0.12), Pos2::new(l - w * 0.25, mid), 10);
    push_quad(&mut pts, Pos2::new(l - w * 0.25, mid), Pos2::new(l, mid + h * 0.12), Pos2::new(l, bt - h * 0.18), 10);
    push_quad(&mut pts, Pos2::new(l, bt - h * 0.18), Pos2::new(l, bt), Pos2::new(rr, bt), 10);
    pts
}

/// 气泡框矩形（含尾巴预留）：pos 为左上角，文字排版决定宽高。
fn bubble_rect(pos: Pos2, text: &str, font_size: f32, painter: &egui::Painter) -> Rect {
    let lines = layout_text_lines(painter, text, font_size, Color32::WHITE, false, false, false);
    let size = text_block_size(&lines);
    Rect::from_min_size(pos, egui::vec2(size.x + 18.0, size.y + 14.0 + 8.0))
}

fn symbol_radius(font_size: f32) -> f32 {
    (font_size * 1.0).max(14.0)
}

fn paint_symbol(painter: &egui::Painter, center: Pos2, kind: u8, font_size: f32, color: Color32) {
    let r = symbol_radius(font_size);
    let stroke = Stroke::new((font_size * 0.16).max(2.0), color);
    match kind {
        0 => {
            painter.line_segment(
                [center + egui::vec2(-r * 0.6, 0.02 * r), center + egui::vec2(-0.15 * r, r * 0.5)],
                stroke,
            );
            painter.line_segment(
                [center + egui::vec2(-0.15 * r, r * 0.5), center + egui::vec2(r * 0.7, -r * 0.55)],
                stroke,
            );
        }
        1 => {
            painter.line_segment([center + egui::vec2(-r * 0.55, -r * 0.55), center + egui::vec2(r * 0.55, r * 0.55)], stroke);
            painter.line_segment([center + egui::vec2(r * 0.55, -r * 0.55), center + egui::vec2(-r * 0.55, r * 0.55)], stroke);
        }
        4 => {
            let mut pts = Vec::new();
            for i in 0..10 {
                let ang = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let rad = if i % 2 == 0 { r } else { r * 0.42 };
                pts.push(center + egui::vec2(ang.cos() * rad, ang.sin() * rad));
            }
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        5 => {
            let tip = center + egui::vec2(r * 0.8, 0.0);
            painter.line_segment([center + egui::vec2(-r * 0.7, 0.0), tip], stroke);
            painter.line_segment([tip, center + egui::vec2(r * 0.25, -r * 0.5)], stroke);
            painter.line_segment([tip, center + egui::vec2(r * 0.25, r * 0.5)], stroke);
        }
        _ => {
            let ch = if kind == 2 { "?" } else { "!" };
            painter.text(
                center,
                Align2::CENTER_CENTER,
                ch,
                FontId::proportional(font_size * 1.35),
                color,
            );
        }
    }
}

impl Annotation {
    pub fn bounds(&self, painter: &egui::Painter) -> Rect {
        let pad = self.width.max(2.0) * 0.5 + 2.0;
        match &self.shape {
            Shape::Rect { a, b }
            | Shape::Ellipse { a, b }
            | Shape::Line { a, b }
            | Shape::Highlight { a, b }
            | Shape::Mosaic { a, b } => Rect::from_two_pos(*a, *b).expand(pad),
            Shape::Arrow { a, b } => {
                let geom = build_arrow(self.arrow_kind, *a, *b, self.width, self.arrow_bend);
                let mut r = Rect::NOTHING;
                for p in geom.path.iter().copied().chain(geom.heads.iter().map(|h| h.0)) {
                    r = r.union(Rect::from_pos(p));
                }
                r.expand(pad.max(arrow_head_len(self.width) * 0.6))
            }
            Shape::Pen { points } => {
                let mut min = Pos2::new(f32::INFINITY, f32::INFINITY);
                let mut max = Pos2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
                for p in points {
                    min.x = min.x.min(p.x);
                    min.y = min.y.min(p.y);
                    max.x = max.x.max(p.x);
                    max.y = max.y.max(p.y);
                }
                if points.is_empty() {
                    Rect::NOTHING
                } else {
                    Rect::from_min_max(min, max).expand(pad)
                }
            }
            Shape::Text { pos, text } => {
                let galley = painter.layout_no_wrap(
                    text.clone(),
                    FontId::proportional(self.font_size.max(10.0)),
                    self.color,
                );
                Rect::from_min_size(*pos, galley.size()).expand(4.0)
            }
            Shape::Number { pos, .. } => {
                let r = number_radius(self.font_size);
                Rect::from_center_size(*pos, egui::vec2(r * 2.0, r * 2.0)).expand(2.0)
            }
            Shape::Symbol { pos, .. } => {
                let r = symbol_radius(self.font_size);
                Rect::from_center_size(*pos, egui::vec2(r * 2.0, r * 2.0)).expand(2.0)
            }
            Shape::Bubble { pos, text } => {
                bubble_rect(*pos, text, self.font_size, painter).expand(2.0)
            }
            Shape::Bracket { a, b } | Shape::Spotlight { a, b } | Shape::Measure { a, b } => {
                Rect::from_two_pos(*a, *b).expand(pad + 10.0)
            }
            Shape::Watermark { pos, .. } => {
                Rect::from_min_size(*pos, egui::vec2(320.0, 120.0))
            }
        }
    }

    /// 平移整个元素（用于选择工具拖动移动）。
    pub fn translate(&mut self, delta: egui::Vec2) {
        match &mut self.shape {
            Shape::Rect { a, b }
            | Shape::Ellipse { a, b }
            | Shape::Arrow { a, b }
            | Shape::Line { a, b }
            | Shape::Highlight { a, b }
            | Shape::Mosaic { a, b } => {
                *a += delta;
                *b += delta;
            }
            Shape::Pen { points } => {
                for p in points.iter_mut() {
                    *p += delta;
                }
            }
            Shape::Text { pos, .. }
            | Shape::Number { pos, .. }
            | Shape::Symbol { pos, .. }
            | Shape::Bubble { pos, .. }
            | Shape::Watermark { pos, .. } => {
                *pos += delta;
            }
            Shape::Bracket { a, b } | Shape::Spotlight { a, b } | Shape::Measure { a, b } => {
                *a += delta;
                *b += delta;
            }
        }
    }

    /// 把元素按旧外接框到新外接框做缩放/变换（8 向手柄拖拽用）。
    /// 所有几何坐标按比例映射；文字/序号同步缩放字号。
    pub fn resize_to_bounds(&mut self, old: Rect, new: Rect) {
        let ow = old.width().max(1.0);
        let oh = old.height().max(1.0);
        let map = |p: Pos2| -> Pos2 {
            let nx = (p.x - old.min.x) / ow;
            let ny = (p.y - old.min.y) / oh;
            Pos2::new(new.min.x + nx * new.width(), new.min.y + ny * new.height())
        };
        let sx = new.width() / ow;
        let sy = new.height() / oh;
        match &mut self.shape {
            Shape::Rect { a, b }
            | Shape::Ellipse { a, b }
            | Shape::Arrow { a, b }
            | Shape::Line { a, b }
            | Shape::Highlight { a, b }
            | Shape::Mosaic { a, b } => {
                *a = map(*a);
                *b = map(*b);
            }
            Shape::Pen { points } => {
                for p in points.iter_mut() {
                    *p = map(*p);
                }
            }
            Shape::Text { pos, .. } => {
                *pos = map(*pos);
                let scale = ((sx + sy) * 0.5).clamp(0.2, 8.0);
                self.font_size = (self.font_size * scale).clamp(8.0, 240.0);
            }
            Shape::Number { pos, .. } => {
                *pos = map(*pos);
                let scale = ((sx + sy) * 0.5).clamp(0.2, 8.0);
                self.font_size = (self.font_size * scale).clamp(8.0, 240.0);
            }
            Shape::Symbol { pos, .. } => {
                *pos = map(*pos);
                let scale = ((sx + sy) * 0.5).clamp(0.2, 8.0);
                self.font_size = (self.font_size * scale).clamp(8.0, 240.0);
            }
            Shape::Bubble { pos, .. } => {
                *pos = map(*pos);
                let scale = ((sx + sy) * 0.5).clamp(0.2, 8.0);
                self.font_size = (self.font_size * scale).clamp(8.0, 240.0);
            }
            Shape::Bracket { a, b } | Shape::Spotlight { a, b } | Shape::Measure { a, b } => {
                *a = map(*a);
                *b = map(*b);
            }
            Shape::Watermark { pos, .. } => {
                *pos = new.min;
            }
        }
    }

    /// 箭头曲线（贝塞尔）控制点；仅曲线路径返回 (a, b, ctrl)。
    pub fn arrow_control(&self) -> Option<(Pos2, Pos2, Pos2)> {
        match &self.shape {
            Shape::Arrow { a, b } => {
                let (path_kind, _, _) = arrow_parts(self.arrow_kind);
                if path_kind != 1 {
                    return None;
                }
                let delta = *b - *a;
                let len = delta.length().max(1.0);
                let perp = egui::vec2(-delta.y, delta.x) / len * (len * self.arrow_bend);
                let ctrl = Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5) + perp;
                Some((*a, *b, ctrl))
            }
            _ => None,
        }
    }

    /// 直接拖动箭头/直线端点（不经过包围框缩放）。
    pub fn move_endpoint(&mut self, is_start: bool, p: Pos2) {
        match &mut self.shape {
            Shape::Arrow { a, b } | Shape::Line { a, b } => {
                if is_start {
                    *a = p;
                } else {
                    *b = p;
                }
            }
            _ => {}
        }
    }

    /// 拖动曲线箭头控制点：按指针到 a→b 中点的垂直投影更新弯曲系数。
    pub fn set_arrow_bend_from_point(&mut self, p: Pos2) {
        if let Shape::Arrow { a, b } = &self.shape {
            let ab = *b - *a;
            let len = ab.length().max(1.0);
            let mid = Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
            let perp = egui::vec2(-ab.y, ab.x) / len;
            let bend = ((p - mid).dot(perp) / len).clamp(-1.2, 1.2);
            self.arrow_bend = bend;
        }
    }

    /// 统一的精确命中测试：以元素的实际可见几何为准。
    /// - 线性/描边元素（矩形、椭圆、箭头、直线、画笔）：只有指针靠近实际线条才命中，空心内部不命中；
    /// - 填充元素（高亮、马赛克）：命中其覆盖区域；
    /// - 文字/序号：命中其可见字形/圆形范围。
    /// 新增元素类型时必须在这里补充分支，橡皮擦预览与删除共用这一处判定。
    pub fn hit_test(&self, pos: Pos2, painter: &egui::Painter) -> bool {
        let tol = (self.width * 0.5 + 4.0).max(5.0);
        match &self.shape {
            Shape::Rect { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let pts = [
                    rect.left_top(),
                    rect.right_top(),
                    rect.right_bottom(),
                    rect.left_bottom(),
                    rect.left_top(),
                ];
                near_polyline(pos, &pts, tol)
            }
            Shape::Ellipse { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let c = rect.center();
                let rx = (rect.width() * 0.5).max(0.5);
                let ry = (rect.height() * 0.5).max(0.5);
                let mut pts = Vec::with_capacity(65);
                for i in 0..=64 {
                    let t = i as f32 / 64.0 * std::f32::consts::TAU;
                    pts.push(Pos2::new(c.x + rx * t.cos(), c.y + ry * t.sin()));
                }
                near_polyline(pos, &pts, tol)
            }
            Shape::Arrow { a, b } => {
                let geom = build_arrow(self.arrow_kind, *a, *b, self.width, self.arrow_bend);
                let tol = if geom.head_style == 4 { tol.max(self.width * 1.2) } else { tol };
                if near_polyline(pos, &geom.path, tol) {
                    return true;
                }
                for (tip, prev) in &geom.heads {
                    let (_, l, r) = arrow_head_points(*tip, *prev, self.width);
                    if geom.head_style == 3 {
                        if (pos - *tip).length() <= (self.width * 1.8).max(6.0) + 3.0 {
                            return true;
                        }
                    } else if near_segment(pos, *tip, l, tol)
                        || near_segment(pos, *tip, r, tol)
                        || near_segment(pos, l, r, tol)
                    {
                        return true;
                    }
                }
                false
            }
            Shape::Line { a, b } => near_segment(pos, *a, *b, tol),
            Shape::Pen { points } => {
                if points.len() >= 2 {
                    near_polyline(pos, points, tol)
                } else if let Some(p) = points.first() {
                    (pos - *p).length() <= self.width * 0.5 + tol
                } else {
                    false
                }
            }
            Shape::Highlight { a, b } | Shape::Mosaic { a, b } => {
                Rect::from_two_pos(*a, *b).expand(2.0).contains(pos)
            }
            Shape::Text { .. } => self.bounds(painter).contains(pos),
            Shape::Number { pos: center, .. } => {
                (*center - pos).length() <= number_radius(self.font_size) + 3.0
            }
            Shape::Symbol { pos: center, .. } => {
                (*center - pos).length() <= symbol_radius(self.font_size) + 3.0
            }
            Shape::Bubble { .. } => self.bounds(painter).contains(pos),
            Shape::Bracket { a, b } => near_polyline(pos, &bracket_points(*a, *b), tol),
            Shape::Spotlight { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let c = rect.center();
                let rx = (rect.width() * 0.5).max(0.5);
                let ry = (rect.height() * 0.5).max(0.5);
                let mut pts = Vec::with_capacity(65);
                for i in 0..=64 {
                    let t = i as f32 / 64.0 * std::f32::consts::TAU;
                    pts.push(Pos2::new(c.x + rx * t.cos(), c.y + ry * t.sin()));
                }
                near_polyline(pos, &pts, tol)
            }
            Shape::Measure { a, b } => near_segment(pos, *a, *b, tol),
            Shape::Watermark { pos: wp, .. } => {
                Rect::from_min_size(*wp, egui::vec2(320.0, 120.0)).contains(pos)
            }
        }
    }

    pub fn paint(&self, painter: &egui::Painter, base: &RgbaImage, win_rect: Rect) {
        let stroke = Stroke::new(self.width.max(1.0), self.color);
        match &self.shape {
            Shape::Rect { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let cr = egui::CornerRadius::same(self.radius.round().clamp(0.0, 64.0) as u8);
                if self.radius > 0.5 {
                    if self.filled {
                        let fill = Color32::from_rgba_unmultiplied(self.color.r(), self.color.g(), self.color.b(), 110);
                        painter.rect_filled(rect, cr, fill);
                    }
                    if self.dash == 0 {
                        painter.rect_stroke(rect, cr, stroke, StrokeKind::Middle);
                    } else {
                        let r = self.radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
                        let mut pts = Vec::new();
                        let corners = [
                            (Pos2::new(rect.right() - r, rect.top() + r), -std::f32::consts::FRAC_PI_2),
                            (Pos2::new(rect.right() - r, rect.bottom() - r), 0.0_f32),
                            (Pos2::new(rect.left() + r, rect.bottom() - r), std::f32::consts::FRAC_PI_2),
                            (Pos2::new(rect.left() + r, rect.top() + r), std::f32::consts::PI),
                        ];
                        for (c, start) in corners {
                            for i in 0..=8 {
                                let ang = start + i as f32 / 8.0 * std::f32::consts::FRAC_PI_2;
                                pts.push(Pos2::new(c.x + r * ang.cos(), c.y + r * ang.sin()));
                            }
                        }
                        paint_path(painter, &pts, self.color, self.width, self.dash, true);
                    }
                } else {
                    let pts = [
                        rect.left_top(),
                        rect.right_top(),
                        rect.right_bottom(),
                        rect.left_bottom(),
                    ];
                    if self.filled {
                        let fill = Color32::from_rgba_unmultiplied(self.color.r(), self.color.g(), self.color.b(), 110);
                        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
                    }
                    paint_path(painter, &pts, self.color, self.width, self.dash, true);
                }
            }
            Shape::Ellipse { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let center = rect.center();
                let rx = (rect.width() * 0.5).max(0.5);
                let ry = (rect.height() * 0.5).max(0.5);
                let mut pts = Vec::with_capacity(64);
                for i in 0..64 {
                    let t = i as f32 / 64.0 * std::f32::consts::TAU;
                    pts.push(Pos2::new(center.x + rx * t.cos(), center.y + ry * t.sin()));
                }
                if self.filled {
                    let fill = Color32::from_rgba_unmultiplied(self.color.r(), self.color.g(), self.color.b(), 110);
                    painter.add(egui::Shape::convex_polygon(pts.clone(), fill, Stroke::NONE));
                }
                paint_path(painter, &pts, self.color, self.width, self.dash, true);
            }
            Shape::Arrow { a, b } => {
                let geom = build_arrow(self.arrow_kind, *a, *b, self.width, self.arrow_bend);
                if geom.path.len() < 2 {
                    return;
                }
                if geom.head_style == 4 {
                    paint_tapered_arrow(painter, &geom, self.width, self.color);
                } else {
                    paint_path(painter, &geom.path, self.color, self.width, self.dash, false);
                    for (tip, prev) in &geom.heads {
                        paint_arrow_head(painter, *tip, *prev, self.width, geom.head_style, self.color);
                    }
                }
            }
            Shape::Line { a, b } => {
                paint_path(painter, &[*a, *b], self.color, self.width, self.dash, false);
            }
            Shape::Pen { points } => {
                if points.len() >= 2 {
                    paint_path(painter, points, self.color, self.width, self.dash, false);
                } else if let Some(p) = points.first() {
                    painter.circle_filled(*p, self.width * 0.5, self.color);
                }
            }
            Shape::Highlight { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let fill = Color32::from_rgba_unmultiplied(
                    self.color.r(),
                    self.color.g(),
                    self.color.b(),
                    88,
                );
                painter.rect_filled(rect, egui::CornerRadius::same(2), fill);
            }
            Shape::Mosaic { a, b } => {
                paint_mosaic_styled(painter, base, win_rect, Rect::from_two_pos(*a, *b), self.mosaic_block);
            }
            Shape::Text { pos, text } => {
                paint_text_block(
                    painter,
                    *pos,
                    text,
                    self.font_size,
                    self.color,
                    self.bold,
                    self.italic,
                    self.underline,
                    self.strike,
                    self.align,
                    self.text_bg,
                    self.text_stroke,
                );
            }
            Shape::Number { pos, n } => {
                let r = number_radius(self.font_size);
                painter.circle_filled(*pos, r, self.color);
                painter.text(
                    *pos,
                    Align2::CENTER_CENTER,
                    n.to_string(),
                    FontId::proportional((self.font_size * 0.9).max(10.0)),
                    Color32::WHITE,
                );
            }
            Shape::Symbol { pos, kind } => {
                paint_symbol(painter, *pos, *kind, self.font_size, self.color);
            }
            Shape::Bubble { pos, text } => {
                let rect = bubble_rect(*pos, text, self.font_size, painter);
                let body = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.bottom() - 8.0));
                let tail = vec![
                    Pos2::new(rect.left() + 16.0, body.bottom()),
                    Pos2::new(rect.left() + 30.0, body.bottom()),
                    Pos2::new(rect.left() + 14.0, rect.bottom()),
                ];
                painter.rect_filled(body, egui::CornerRadius::same(8), Color32::from_rgba_unmultiplied(255, 255, 255, 238));
                painter.add(egui::Shape::convex_polygon(tail, Color32::from_rgba_unmultiplied(255, 255, 255, 238), Stroke::NONE));
                painter.rect_stroke(body, egui::CornerRadius::same(8), Stroke::new(self.width.max(1.0), self.color), StrokeKind::Middle);
                paint_text_block(
                    painter,
                    body.min + egui::vec2(9.0, 7.0),
                    text,
                    self.font_size,
                    self.color,
                    self.bold,
                    self.italic,
                    self.underline,
                    self.strike,
                    self.align,
                    false,
                    false,
                );
            }
            Shape::Bracket { a, b } => {
                let pts = bracket_points(*a, *b);
                paint_path(painter, &pts, self.color, self.width, self.dash, false);
            }
            Shape::Spotlight { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let c = rect.center();
                let rx = (rect.width() * 0.5).max(1.0);
                let ry = (rect.height() * 0.5).max(1.0);
                let diag = win_rect.size().length().max(1.0);
                let n = 64;
                let mut pts = Vec::with_capacity(n + 1);
                for i in 0..=n {
                    let t = i as f32 / n as f32 * std::f32::consts::TAU;
                    let dir = egui::vec2(t.cos(), t.sin());
                    let inner = Pos2::new(c.x + rx * dir.x, c.y + ry * dir.y);
                    pts.push(inner);
                    let outer = Pos2::new(c.x + dir.x * diag, c.y + dir.y * diag);
                    let _ = outer;
                }
                for i in 0..n {
                    let t0 = i as f32 / n as f32 * std::f32::consts::TAU;
                    let t1 = (i + 1) as f32 / n as f32 * std::f32::consts::TAU;
                    let p0 = Pos2::new(c.x + rx * t0.cos(), c.y + ry * t0.sin());
                    let p1 = Pos2::new(c.x + rx * t1.cos(), c.y + ry * t1.sin());
                    let o0 = Pos2::new(c.x + t0.cos() * diag, c.y + t0.sin() * diag);
                    let o1 = Pos2::new(c.x + t1.cos() * diag, c.y + t1.sin() * diag);
                    painter.add(egui::Shape::convex_polygon(
                        vec![p0, p1, o1, o0],
                        Color32::from_black_alpha(150),
                        Stroke::NONE,
                    ));
                }
                let _ = pts;
                paint_path(painter, &{
                    let mut ring = Vec::with_capacity(65);
                    for i in 0..64 {
                        let t = i as f32 / 64.0 * std::f32::consts::TAU;
                        ring.push(Pos2::new(c.x + rx * t.cos(), c.y + ry * t.sin()));
                    }
                    ring
                }, self.color, self.width.max(2.0), 0, true);
            }
            Shape::Measure { a, b } => {
                paint_path(painter, &[*a, *b], self.color, self.width, self.dash, false);
                let delta = *b - *a;
                let len = delta.length().max(0.001);
                let dir = delta / len;
                let perp = egui::vec2(-dir.y, dir.x);
                let tick = 7.0;
                painter.line_segment([*a - perp * tick, *a + perp * tick], stroke);
                painter.line_segment([*b - perp * tick, *b + perp * tick], stroke);
                let label = format!("{:.0} px", len);
                let mid = Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5) - perp * 14.0;
                let galley = painter.layout_no_wrap(label, FontId::proportional(12.0), Color32::WHITE);
                let lrect = Rect::from_center_size(mid, galley.size() + egui::vec2(10.0, 4.0));
                painter.rect_filled(lrect, egui::CornerRadius::same(4), Color32::from_black_alpha(190));
                painter.galley(lrect.min + egui::vec2(5.0, 2.0), galley, Color32::WHITE);
            }
            Shape::Watermark { pos, text } => {
                let area = Rect::from_min_size(*pos, egui::vec2(320.0, 120.0));
                let lines = layout_text_lines(painter, text, self.font_size.max(12.0), self.color.gamma_multiply(0.35), self.italic, false, false);
                if let Some(g) = lines.first() {
                    let gw = g.size().x.max(40.0);
                    let step_x = gw + 40.0;
                    let step_y = g.size().y + 36.0;
                    let mut row = 0;
                    let mut y = area.top();
                    while y < area.bottom() + step_y {
                        let mut x = area.left() - if row % 2 == 0 { 0.0 } else { step_x * 0.5 };
                        while x < area.right() + step_x {
                            let mut ts = egui::epaint::TextShape::new(Pos2::new(x, y), g.clone(), self.color);
                            ts.angle = -0.45;
                            painter.add(egui::Shape::Text(ts));
                            x += step_x;
                        }
                        y += step_y;
                        row += 1;
                    }
                }
            }
        }
    }
}

/// 点到线段的最近距离。
fn dist_point_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_sq();
    if len2 <= f32::EPSILON {
        return (p - a).length();
    }
    let t = (((p - a).dot(ab)) / len2).clamp(0.0, 1.0);
    let proj = a + ab * t;
    (p - proj).length()
}

fn near_segment(p: Pos2, a: Pos2, b: Pos2, tol: f32) -> bool {
    dist_point_segment(p, a, b) <= tol
}

fn near_polyline(p: Pos2, pts: &[Pos2], tol: f32) -> bool {
    pts.windows(2).any(|w| near_segment(p, w[0], w[1], tol))
}

pub fn number_radius(font_size: f32) -> f32 {
    (font_size * 0.78).max(11.0)
}

/// 马赛克：按逻辑网格采样原图像素并铺色块（预览与导出截图一致）。
fn paint_mosaic(painter: &egui::Painter, base: &RgbaImage, win_rect: Rect, rect: Rect) {
    paint_mosaic_styled(painter, base, win_rect, rect, 0.0);
}

fn paint_mosaic_styled(
    painter: &egui::Painter,
    base: &RgbaImage,
    win_rect: Rect,
    rect: Rect,
    block_cfg: f32,
) {
    let rect = rect.intersect(win_rect);
    if rect.width() < 1.0 || rect.height() < 1.0 || win_rect.width() <= 0.0 || win_rect.height() <= 0.0 {
        return;
    }
    let mut block = if block_cfg > 0.5 { block_cfg } else { 14.0_f32 };
    block = block.max(rect.width() / 180.0).max(rect.height() / 120.0);
    let (iw, ih) = base.dimensions();
    if iw == 0 || ih == 0 {
        return;
    }
    let to_px = |p: Pos2| -> (u32, u32) {
        let nx = ((p.x - win_rect.min.x) / win_rect.width()).clamp(0.0, 0.9999);
        let ny = ((p.y - win_rect.min.y) / win_rect.height()).clamp(0.0, 0.9999);
        (
            ((nx * iw as f32) as u32).min(iw - 1),
            ((ny * ih as f32) as u32).min(ih - 1),
        )
    };
    let mut y = rect.top();
    while y < rect.bottom() {
        let mut x = rect.left();
        while x < rect.right() {
            let cx = (x + block * 0.5).min(rect.right());
            let cy = (y + block * 0.5).min(rect.bottom());
            let (px, py) = to_px(Pos2::new(cx, cy));
            let p = base.get_pixel(px, py);
            let color = Color32::from_rgba_unmultiplied(p[0], p[1], p[2], 255);
            let cell = Rect::from_min_max(
                Pos2::new(x, y),
                Pos2::new((x + block).min(rect.right()), (y + block).min(rect.bottom())),
            );
            painter.rect_filled(cell, egui::CornerRadius::ZERO, color);
            x += block;
        }
        y += block;
    }
}
