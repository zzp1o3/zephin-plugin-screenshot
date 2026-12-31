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
    Blur,
    HighlightPen,
    MosaicPen,
    Laser,
    EraserRect,
}

/// 工具栏工具分组：单工具组直接显示按钮，多工具组收纳为下拉菜单。
/// `default` 为该组的代表工具（未选中组内工具时按钮上显示它的名称）。
#[derive(Debug, Clone, Copy)]
pub struct ToolGroup {
    pub default: Tool,
    pub tools: &'static [Tool],
}

/// 工具栏从左到右的分组顺序（合并了文字/气泡、马赛克/模糊/马赛克笔、符号/括号、橡皮/框擦）。
pub const TOOL_GROUPS: &[ToolGroup] = &[
    ToolGroup { default: Tool::Move, tools: &[Tool::Move] },
    ToolGroup { default: Tool::Rect, tools: &[Tool::Rect] },
    ToolGroup { default: Tool::Ellipse, tools: &[Tool::Ellipse] },
    ToolGroup { default: Tool::Arrow, tools: &[Tool::Arrow] },
    ToolGroup { default: Tool::Line, tools: &[Tool::Line] },
    ToolGroup { default: Tool::Pen, tools: &[Tool::Pen] },
    ToolGroup { default: Tool::Highlight, tools: &[Tool::Highlight] },
    ToolGroup {
        default: Tool::Mosaic,
        tools: &[Tool::Mosaic, Tool::Blur, Tool::MosaicPen],
    },
    ToolGroup {
        default: Tool::Text,
        tools: &[Tool::Text, Tool::Bubble],
    },
    ToolGroup { default: Tool::Number, tools: &[Tool::Number] },
    ToolGroup {
        default: Tool::Symbol,
        tools: &[Tool::Symbol, Tool::Bracket],
    },
    ToolGroup { default: Tool::Spotlight, tools: &[Tool::Spotlight] },
    ToolGroup { default: Tool::Measure, tools: &[Tool::Measure] },
    ToolGroup { default: Tool::Watermark, tools: &[Tool::Watermark] },
    ToolGroup { default: Tool::HighlightPen, tools: &[Tool::HighlightPen] },
    ToolGroup { default: Tool::Laser, tools: &[Tool::Laser] },
    ToolGroup {
        default: Tool::Eraser,
        tools: &[Tool::Eraser, Tool::EraserRect],
    },
];

impl Tool {
    pub const ALL: [Tool; 22] = [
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
        Tool::Blur,
        Tool::HighlightPen,
        Tool::MosaicPen,
        Tool::Laser,
        Tool::EraserRect,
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
            Tool::Blur => "模糊",
            Tool::HighlightPen => "荧光笔",
            Tool::MosaicPen => "马赛克笔",
            Tool::Laser => "激光",
            Tool::EraserRect => "框擦",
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
            Tool::Blur => "G",
            Tool::HighlightPen => "Y",
            Tool::MosaicPen => "U",
            Tool::Laser => "J",
            Tool::EraserRect => "X",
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
                | Tool::Blur
                | Tool::HighlightPen
                | Tool::MosaicPen
                | Tool::EraserRect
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
    Spotlight { a: Pos2, b: Pos2, kind: u8, points: Vec<Pos2> },
    /// 测距标注
    Measure { a: Pos2, b: Pos2 },
    /// 斜向重复水印
    Watermark { pos: Pos2, text: String },
    /// 高斯模糊（区域）
    Blur { a: Pos2, b: Pos2 },
    /// 荧光笔（半透明粗笔画）
    HighlightPen { points: Vec<Pos2> },
    /// 马赛克画笔
    MosaicPen { points: Vec<Pos2> },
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
    /// 曲线控制点（位于曲线自身上）相对 a→b 的归一化坐标：
    /// arrow_u 为沿方向比例（默认 0.5=中线），arrow_bend 为垂直偏移比例。
    pub arrow_u: f32,
    pub arrow_bend: f32,
    /// 元素旋转角（弧度，正=顺时针），绕 `rot_center` 旋转
    pub rotation: f32,
    /// 旋转中心（本地坐标，绝对位置）；旋转后固定不变，拖端点/曲线点时不会漂移
    pub rot_center: Option<Pos2>,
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
    /// 聚光灯形状：0 椭圆 / 1 矩形 / 2 圆角矩形 / 3 手绘
    pub spot_shape: u8,
    /// 元素整体透明度（0~1），对所有元素（含文字、水印、聚光等）统一生效
    pub opacity: f32,
    /// 字体族：false 默认无衬线 / true 等宽
    pub font_mono: bool,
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
            arrow_u: 0.5,
            arrow_bend: 0.22,
            rotation: 0.0,
            rot_center: None,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            align: 0,
            text_bg: false,
            text_stroke: false,
            radius: 0.0,
            mosaic_block: 0.0,
            spot_shape: 0,
            opacity: 1.0,
            font_mono: false,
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

fn build_arrow(kind: u8, a: Pos2, b: Pos2, width: f32, bend: f32, arrow_u: f32) -> ArrowGeom {
    let (path_kind, head_style, double) = arrow_parts(kind);
    let mut path = match path_kind {
        1 => {
            let delta = b - a;
            let len = delta.length().max(1.0);
            let dir = delta / len;
            let perp_dir = egui::vec2(-dir.y, dir.x);
            // 曲线中点 M（手柄所在位置，始终位于曲线上）：由归一化 u/v 给出任意位置
            // 二次贝塞尔控制点 C 满足 B(0.5)=M，因此 C = 2M - (a+b)/2
            let mid_on_curve = Pos2::new(
                a.x + dir.x * len * arrow_u + perp_dir.x * len * bend,
                a.y + dir.y * len * arrow_u + perp_dir.y * len * bend,
            );
            let ctrl = Pos2::new(
                2.0 * mid_on_curve.x - (a.x + b.x) * 0.5,
                2.0 * mid_on_curve.y - (a.y + b.y) * 0.5,
            );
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
#[allow(clippy::too_many_arguments)]
fn layout_text_lines(
    painter: &egui::Painter,
    text: &str,
    font_size: f32,
    color: Color32,
    italic: bool,
    underline: bool,
    strike: bool,
    mono: bool,
) -> Vec<std::sync::Arc<egui::Galley>> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        let mut job = egui::text::LayoutJob::default();
        let family = if mono {
            egui::FontFamily::Monospace
        } else {
            egui::FontFamily::Proportional
        };
        let fmt = egui::TextFormat {
            font_id: FontId::new(font_size.max(10.0), family),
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

/// 绕 pivot 旋转点（弧度，正=顺时针，屏幕坐标系）。
pub fn rot_pt(p: Pos2, pivot: Pos2, ang: f32) -> Pos2 {
    if ang.abs() < 1e-5 {
        return p;
    }
    let v = p - pivot;
    let (s, c) = ang.sin_cos();
    pivot + egui::vec2(v.x * c - v.y * s, v.x * s + v.y * c)
}

fn rot_vec(v: egui::Vec2, ang: f32) -> egui::Vec2 {
    if ang.abs() < 1e-5 {
        return v;
    }
    let (s, c) = ang.sin_cos();
    egui::vec2(v.x * c - v.y * s, v.x * s + v.y * c)
}

fn rect_corners(rect: Rect) -> [Pos2; 4] {
    [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ]
}

fn convex_poly_contains(poly: &[Pos2], p: Pos2) -> bool {
    let mut sign = 0.0_f32;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let cross = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
        if cross.abs() < 1e-5 {
            continue;
        }
        if sign == 0.0 {
            sign = cross.signum();
        } else if cross.signum() != sign {
            return false;
        }
    }
    sign != 0.0
}

fn draw_text_line(
    painter: &egui::Painter,
    local: Pos2,
    galley: std::sync::Arc<egui::Galley>,
    color: Color32,
    rot: f32,
    pivot: Pos2,
) {
    if rot.abs() < 1e-4 {
        painter.galley(local, galley, color);
    } else {
        let rp = rot_pt(local, pivot, rot);
        let mut ts = egui::epaint::TextShape::new(rp, galley, color);
        ts.angle = rot;
        painter.add(egui::Shape::Text(ts));
    }
}

/// 绘制带全部文字样式（对齐/描边/底色/加粗/斜体/下划线/删除线）的文本块。
/// `rot` 为绕 `pivot` 的旋转角（弧度）。
#[allow(clippy::too_many_arguments)]
fn paint_text_block_ex(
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
    rot: f32,
    pivot: Pos2,
    mono: bool,
) {
    let lines = layout_text_lines(painter, text, font_size, color, italic, underline, strike, mono);
    let size = text_block_size(&lines);
    if text_bg {
        let bg = Rect::from_min_size(pos, size).expand(4.0);
        let a = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 64);
        if rot.abs() < 1e-4 {
            painter.rect_filled(bg, egui::CornerRadius::same(4), a);
        } else {
            let poly: Vec<Pos2> = rect_corners(bg).iter().map(|p| rot_pt(*p, pivot, rot)).collect();
            painter.add(egui::Shape::convex_polygon(poly, a, Stroke::NONE));
        }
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
                draw_text_line(painter, p + egui::vec2(dx, dy), g.clone(), sc, rot, pivot);
            }
        }
        draw_text_line(painter, p, g.clone(), color, rot, pivot);
        if bold {
            let off = rot_vec(egui::vec2(0.7, 0.0), rot);
            draw_text_line(painter, p + off, g.clone(), color, rot, pivot);
        }
        y += lh;
    }
}

#[allow(clippy::too_many_arguments)]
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
    paint_text_block_ex(
        painter, pos, text, font_size, color, bold, italic, underline, strike, align, text_bg,
        text_stroke, 0.0, pos, false,
    );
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
    // 拖动方向决定开口：从右往左拖（a.x > b.x）时镜像为左开口括号 "}"
    if a.x > b.x {
        for p in &mut pts {
            p.x = l + rr - p.x;
        }
    }
    pts
}

/// 气泡框矩形（含尾巴预留）：pos 为左上角，文字排版决定宽高。
fn bubble_rect(pos: Pos2, text: &str, font_size: f32, painter: &egui::Painter) -> Rect {
    let lines = layout_text_lines(painter, text, font_size, Color32::WHITE, false, false, false, false);
    let size = text_block_size(&lines);
    Rect::from_min_size(pos, egui::vec2(size.x + 18.0, size.y + 14.0 + 8.0))
}

fn symbol_radius(font_size: f32) -> f32 {
    (font_size * 1.0).max(14.0)
}

#[allow(clippy::too_many_arguments)]
fn paint_symbol(
    painter: &egui::Painter,
    center: Pos2,
    kind: u8,
    font_size: f32,
    color: Color32,
    rot: f32,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    text_bg: bool,
    text_stroke: bool,
) {
    let r = symbol_radius(font_size);
    let base_w = (font_size * 0.16).max(2.0) * if bold { 1.65 } else { 1.0 };
    let skew = if italic { 0.20 } else { 0.0 };
    // 本地坐标 -> 屏幕：先斜切（模拟斜体）再绕中心旋转
    let rp = |x: f32, y: f32| -> Pos2 {
        let lx = x - y * skew;
        center + rot_vec(egui::vec2(lx, y), rot)
    };
    let lum = color.r() as u32 + color.g() as u32 + color.b() as u32;
    let contrast = if lum > 380 { Color32::from_rgb(20, 20, 20) } else { Color32::WHITE };
    if text_bg {
        let corners = [rp(-r * 1.2, -r * 1.2), rp(r * 1.2, -r * 1.2), rp(r * 1.2, r * 1.2), rp(-r * 1.2, r * 1.2)];
        painter.add(egui::Shape::convex_polygon(
            corners.to_vec(),
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 64),
            Stroke::NONE,
        ));
    }
    // 矢量符号绘制（可叠加描边层）
    let draw_vec = |stroke_w: f32, col: Color32| {
        let stroke = Stroke::new(stroke_w, col);
        match kind {
            2 | 3 => {
                let ch = if kind == 2 { "?" } else { "!" };
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    ch,
                    0.0,
                    egui::TextFormat {
                        font_id: FontId::proportional(font_size * 1.35),
                        color: col,
                        italics: italic,
                        underline: if underline { Stroke::new(1.5, col) } else { Stroke::NONE },
                        strikethrough: if strike { Stroke::new(1.5, col) } else { Stroke::NONE },
                        ..Default::default()
                    },
                );
                let galley = painter.layout_job(job);
                let local = center - galley.size() * 0.5;
                let rpos = if rot.abs() < 1e-4 { local } else { rot_pt(local, center, rot) };
                let mut ts = egui::epaint::TextShape::new(rpos, galley, col);
                ts.angle = rot;
                painter.add(egui::Shape::Text(ts));
            }
            4 => {
                let mut pts = Vec::new();
                for i in 0..10 {
                    let ang = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                    let rad = if i % 2 == 0 { r } else { r * 0.42 };
                    pts.push(rp(ang.cos() * rad, ang.sin() * rad));
                }
                painter.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
            }
            5 => {
                let tip = rp(r * 0.8, 0.0);
                painter.line_segment([rp(-r * 0.7, 0.0), tip], stroke);
                painter.line_segment([tip, rp(r * 0.25, -r * 0.5)], stroke);
                painter.line_segment([tip, rp(r * 0.25, r * 0.5)], stroke);
            }
            1 => {
                painter.line_segment([rp(-r * 0.55, -r * 0.55), rp(r * 0.55, r * 0.55)], stroke);
                painter.line_segment([rp(r * 0.55, -r * 0.55), rp(-r * 0.55, r * 0.55)], stroke);
            }
            _ => {
                painter.line_segment([rp(-r * 0.6, 0.02 * r), rp(-0.15 * r, r * 0.5)], stroke);
                painter.line_segment([rp(-0.15 * r, r * 0.5), rp(r * 0.7, -r * 0.55)], stroke);
            }
        }
    };
    if text_stroke {
        draw_vec(base_w + (font_size * 0.22).max(3.0), contrast);
    }
    draw_vec(base_w, color);
    if underline {
        let u = Stroke::new((font_size * 0.1).max(1.5), color);
        painter.line_segment([rp(-r * 0.8, r * 1.05), rp(r * 0.8, r * 1.05)], u);
    }
    if strike {
        let u = Stroke::new((font_size * 0.1).max(1.5), color);
        painter.line_segment([rp(-r * 0.85, 0.0), rp(r * 0.85, 0.0)], u);
    }
}

impl Annotation {
    /// 未旋转状态下元素的外接框（手柄编辑的本地坐标系）。
    pub fn local_bounds(&self, painter: &egui::Painter) -> Rect {
        let pad = self.width.max(2.0) * 0.5 + 2.0;
        match &self.shape {
            Shape::Rect { a, b }
            | Shape::Ellipse { a, b }
            | Shape::Line { a, b }
            | Shape::Highlight { a, b }
            | Shape::Mosaic { a, b } => Rect::from_two_pos(*a, *b).expand(pad),
            Shape::Arrow { a, b } => {
                let geom = build_arrow(self.arrow_kind, *a, *b, self.width, self.arrow_bend, self.arrow_u);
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
            Shape::Bracket { a, b } | Shape::Measure { a, b } => {
                Rect::from_two_pos(*a, *b).expand(pad + 10.0)
            }
            Shape::Spotlight { a, b, kind, points } => {
                if *kind == 3 && !points.is_empty() {
                    let mut min = Pos2::new(f32::INFINITY, f32::INFINITY);
                    let mut max = Pos2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
                    for p in points {
                        min.x = min.x.min(p.x);
                        min.y = min.y.min(p.y);
                        max.x = max.x.max(p.x);
                        max.y = max.y.max(p.y);
                    }
                    Rect::from_min_max(min, max).expand(pad + 10.0)
                } else {
                    Rect::from_two_pos(*a, *b).expand(pad + 10.0)
                }
            }
            Shape::Watermark { pos, .. } => {
                Rect::from_min_size(*pos, egui::vec2(320.0, 120.0))
            }
            Shape::Blur { a, b } => Rect::from_two_pos(*a, *b).expand(pad),
            Shape::HighlightPen { points } | Shape::MosaicPen { points } => {
                if points.is_empty() {
                    Rect::NOTHING
                } else {
                    let mut min = Pos2::new(f32::INFINITY, f32::INFINITY);
                    let mut max = Pos2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
                    for p in points {
                        min.x = min.x.min(p.x);
                        min.y = min.y.min(p.y);
                        max.x = max.x.max(p.x);
                        max.y = max.y.max(p.y);
                    }
                    let extra = if matches!(self.shape, Shape::MosaicPen { .. }) {
                        self.width * 2.0
                    } else {
                        self.width * 2.0
                    };
                    Rect::from_min_max(min, max).expand(pad + extra)
                }
            }
        }
    }

    /// 元素旋转中心：旋转时显式记录，未旋转时取本地包围框中心。
    pub fn pivot(&self, painter: &egui::Painter) -> Pos2 {
        self.rot_center.unwrap_or_else(|| self.local_bounds(painter).center())
    }

    /// 旋转后的轴对齐包围框（用于拖动夹取、吸附与整体范围）。
    pub fn bounds(&self, painter: &egui::Painter) -> Rect {
        let lb = self.local_bounds(painter);
        if self.rotation.abs() < 1e-4 {
            return lb;
        }
        let c = self.pivot(painter);
        let mut r = Rect::NOTHING;
        for p in rect_corners(lb) {
            r = r.union(Rect::from_pos(rot_pt(p, c, self.rotation)));
        }
        r.expand(2.0)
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
            Shape::Bracket { a, b } | Shape::Measure { a, b } => {
                *a += delta;
                *b += delta;
            }
            Shape::Spotlight { a, b, points, .. } => {
                *a += delta;
                *b += delta;
                for p in points.iter_mut() {
                    *p += delta;
                }
            }
            Shape::Blur { a, b } => {
                *a += delta;
                *b += delta;
            }
            Shape::HighlightPen { points } | Shape::MosaicPen { points } => {
                for p in points.iter_mut() {
                    *p += delta;
                }
            }
        }
        if let Some(c) = &mut self.rot_center {
            *c += delta;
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
            Shape::Bracket { a, b } | Shape::Measure { a, b } => {
                *a = map(*a);
                *b = map(*b);
            }
            Shape::Spotlight { a, b, points, .. } => {
                *a = map(*a);
                *b = map(*b);
                for p in points.iter_mut() {
                    *p = map(*p);
                }
            }
            Shape::Blur { a, b } => {
                *a = map(*a);
                *b = map(*b);
            }
            Shape::HighlightPen { points } | Shape::MosaicPen { points } => {
                for p in points.iter_mut() {
                    *p = map(*p);
                }
            }
            Shape::Watermark { pos, .. } => {
                *pos = new.min;
            }
        }
        if let Some(c) = &mut self.rot_center {
            *c = map(*c);
        }
    }

    /// 曲线中点控制手柄位置（位于曲线上）；非曲线箭头返回 None。
    pub fn arrow_control(&self) -> Option<(Pos2, Pos2, Pos2)> {
        match &self.shape {
            Shape::Arrow { a, b } => {
                let (path_kind, _, _) = arrow_parts(self.arrow_kind);
                if path_kind != 1 {
                    return None;
                }
                let delta = *b - *a;
                let len = delta.length().max(1.0);
                let dir = delta / len;
                let perp = egui::vec2(-dir.y, dir.x);
                let mid = Pos2::new(
                    a.x + dir.x * len * self.arrow_u + perp.x * len * self.arrow_bend,
                    a.y + dir.y * len * self.arrow_u + perp.y * len * self.arrow_bend,
                );
                Some((*a, *b, mid))
            }
            _ => None,
        }
    }

    /// 由任意曲线上的点反算归一化 u/v（不限制在垂直中线上，可拖到任意位置）。
    fn set_curve_point_from_abs(&mut self, point: Pos2) {
        if let Shape::Arrow { a, b } = &self.shape {
            let ab = *b - *a;
            let len = ab.length().max(1.0);
            let dir = ab / len;
            let perp = egui::vec2(-dir.y, dir.x);
            let v = point - *a;
            self.arrow_u = (v.dot(dir) / len).clamp(-2.0, 3.0);
            self.arrow_bend = (v.dot(perp) / len).clamp(-3.0, 3.0);
        }
    }

    /// 直接拖动箭头/直线端点（不经过包围框缩放）。拖动端点时曲线中点保持原绝对位置。
    pub fn move_endpoint(&mut self, is_start: bool, p: Pos2) {
        let prev_mid = match self.arrow_control() {
            Some((_, _, mid)) => Some(mid),
            None => None,
        };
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
        if let Some(mid) = prev_mid {
            self.set_curve_point_from_abs(mid);
        }
    }

    /// 拖动曲线箭头中点手柄：可移动到任意位置，曲线始终穿过该点。
    pub fn set_arrow_bend_from_point(&mut self, p: Pos2) {
        self.set_curve_point_from_abs(p);
    }

    /// 统一的精确命中测试：以元素的实际可见几何为准。
    /// - 线性/描边元素（矩形、椭圆、箭头、直线、画笔）：只有指针靠近实际线条才命中，空心内部不命中；
    /// - 填充元素（高亮、马赛克）：命中其覆盖区域；
    /// - 文字/序号：命中其可见字形/圆形范围。
    /// 新增元素类型时必须在这里补充分支，橡皮擦预览与删除共用这一处判定。
    pub fn hit_test(&self, pos: Pos2, painter: &egui::Painter) -> bool {
        let tol = (self.width * 0.5 + 4.0).max(5.0);
        let center = self.pivot(painter);
        let pos = if self.rotation.abs() < 1e-4 {
            pos
        } else {
            rot_pt(pos, center, -self.rotation)
        };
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
                let geom = build_arrow(self.arrow_kind, *a, *b, self.width, self.arrow_bend, self.arrow_u);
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
            Shape::Text { .. } => self.local_bounds(painter).contains(pos),
            Shape::Number { pos: center, .. } => {
                (*center - pos).length() <= number_radius(self.font_size) + 3.0
            }
            Shape::Symbol { pos: center, .. } => {
                (*center - pos).length() <= symbol_radius(self.font_size) + 3.0
            }
            Shape::Bubble { .. } => self.local_bounds(painter).contains(pos),
            Shape::Bracket { a, b } => near_polyline(pos, &bracket_points(*a, *b), tol),
            Shape::Spotlight { a, b, kind, points } => {
                let poly = spotlight_polygon(*kind, *a, *b, points);
                near_polyline(pos, &poly, tol.max(4.0))
            }
            Shape::Measure { a, b } => near_segment(pos, *a, *b, tol),
            Shape::Watermark { pos: wp, .. } => {
                Rect::from_min_size(*wp, egui::vec2(320.0, 120.0)).contains(pos)
            }
            Shape::Blur { a, b } => Rect::from_two_pos(*a, *b).expand(2.0).contains(pos),
            Shape::HighlightPen { points } | Shape::MosaicPen { points } => {
                if points.len() >= 2 {
                    near_polyline(pos, points, tol.max(self.width * 2.0))
                } else if let Some(p) = points.first() {
                    (pos - *p).length() <= self.width * 2.0 + tol
                } else {
                    false
                }
            }
        }
    }

    pub fn paint(&self, painter: &egui::Painter, base: &RgbaImage, win_rect: Rect) {
        // 统一透明度：在独立克隆的 painter 上乘透明度，所有图元（含文字/水印/聚光）一并变淡
        let mut faded = painter.clone();
        // 马赛克是实心像素块，不参与透明度淡出
        let fade = if matches!(self.shape, Shape::Mosaic { .. }) {
            1.0
        } else {
            self.opacity.clamp(0.0, 1.0)
        };
        faded.multiply_opacity(fade);
        let painter = &faded;
        let stroke = Stroke::new(self.width.max(1.0), self.color);
        let pivot = self.pivot(painter);
        let rot = self.rotation;
        let fill_alpha = |a: u8| Color32::from_rgba_unmultiplied(self.color.r(), self.color.g(), self.color.b(), a);
        match &self.shape {
            Shape::Rect { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                let r = self.radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
                let mut local_pts: Vec<Pos2> = Vec::new();
                if r > 0.5 {
                    let corners = [
                        (Pos2::new(rect.right() - r, rect.top() + r), -std::f32::consts::FRAC_PI_2),
                        (Pos2::new(rect.right() - r, rect.bottom() - r), 0.0_f32),
                        (Pos2::new(rect.left() + r, rect.bottom() - r), std::f32::consts::FRAC_PI_2),
                        (Pos2::new(rect.left() + r, rect.top() + r), std::f32::consts::PI),
                    ];
                    for (c, start_a) in corners {
                        for i in 0..=8 {
                            let ang = start_a + i as f32 / 8.0 * std::f32::consts::FRAC_PI_2;
                            local_pts.push(Pos2::new(c.x + r * ang.cos(), c.y + r * ang.sin()));
                        }
                    }
                } else {
                    local_pts = rect_corners(rect).to_vec();
                }
                if rot.abs() < 1e-4 {
                    if self.radius > 0.5 {
                        let cr = egui::CornerRadius::same(self.radius.round().clamp(0.0, 64.0) as u8);
                        if self.filled {
                            painter.rect_filled(rect, cr, fill_alpha(110));
                        }
                        if self.dash == 0 {
                            painter.rect_stroke(rect, cr, stroke, StrokeKind::Middle);
                        } else {
                            paint_path(painter, &local_pts, self.color, self.width, self.dash, true);
                        }
                    } else {
                        if self.filled {
                            painter.rect_filled(rect, egui::CornerRadius::ZERO, fill_alpha(110));
                        }
                        paint_path(painter, &local_pts, self.color, self.width, self.dash, true);
                    }
                } else {
                    let pts: Vec<Pos2> = local_pts.iter().map(|p| rot_pt(*p, pivot, rot)).collect();
                    if self.filled {
                        painter.add(egui::Shape::convex_polygon(pts.clone(), fill_alpha(110), Stroke::NONE));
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
                    let p = Pos2::new(center.x + rx * t.cos(), center.y + ry * t.sin());
                    pts.push(if rot.abs() < 1e-4 { p } else { rot_pt(p, pivot, rot) });
                }
                if self.filled {
                    painter.add(egui::Shape::convex_polygon(pts.clone(), fill_alpha(110), Stroke::NONE));
                }
                paint_path(painter, &pts, self.color, self.width, self.dash, true);
            }
            Shape::Arrow { a, b } => {
                let (ra, rb) = if rot.abs() < 1e-4 {
                    (*a, *b)
                } else {
                    (rot_pt(*a, pivot, rot), rot_pt(*b, pivot, rot))
                };
                let geom = build_arrow(self.arrow_kind, ra, rb, self.width, self.arrow_bend, self.arrow_u);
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
                let (ra, rb) = if rot.abs() < 1e-4 {
                    (*a, *b)
                } else {
                    (rot_pt(*a, pivot, rot), rot_pt(*b, pivot, rot))
                };
                paint_path(painter, &[ra, rb], self.color, self.width, self.dash, false);
            }
            Shape::Pen { points } => {
                let pts: Vec<Pos2> = if rot.abs() < 1e-4 {
                    points.clone()
                } else {
                    points.iter().map(|p| rot_pt(*p, pivot, rot)).collect()
                };
                if pts.len() >= 2 {
                    paint_path(painter, &pts, self.color, self.width, self.dash, false);
                } else if let Some(p) = pts.first() {
                    painter.circle_filled(*p, self.width * 0.5, self.color);
                }
            }
            Shape::Highlight { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                if rot.abs() < 1e-4 {
                    painter.rect_filled(rect, egui::CornerRadius::same(2), fill_alpha(88));
                } else {
                    let pts: Vec<Pos2> = rect_corners(rect).iter().map(|p| rot_pt(*p, pivot, rot)).collect();
                    painter.add(egui::Shape::convex_polygon(pts, fill_alpha(88), Stroke::NONE));
                }
            }
            Shape::Mosaic { a, b } => {
                if rot.abs() < 1e-4 {
                    paint_mosaic_styled(painter, base, win_rect, Rect::from_two_pos(*a, *b), self.mosaic_block);
                } else {
                    paint_mosaic_rotated(
                        painter,
                        base,
                        win_rect,
                        Rect::from_two_pos(*a, *b),
                        self.mosaic_block,
                        pivot,
                        rot,
                    );
                }
            }
            Shape::Text { pos, text } => {
                paint_text_block_ex(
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
                    rot,
                    pivot,
                    self.font_mono,
                );
            }
            Shape::Number { pos, n } => {
                let r = number_radius(self.font_size);
                let c = if rot.abs() < 1e-4 { *pos } else { rot_pt(*pos, pivot, rot) };
                if self.text_bg {
                    let bg = Rect::from_center_size(c, egui::vec2(r * 2.3, r * 2.3));
                    painter.rect_filled(bg, egui::CornerRadius::same(4), fill_alpha(64));
                }
                painter.circle_filled(c, r, self.color);
                let lines = layout_text_lines(
                    painter,
                    &n.to_string(),
                    (self.font_size * 0.9).max(10.0),
                    Color32::WHITE,
                    self.italic,
                    self.underline,
                    self.strike,
                    self.font_mono,
                );
                let size = text_block_size(&lines);
                let lum = self.color.r() as u32 + self.color.g() as u32 + self.color.b() as u32;
                let outline_c = if lum > 380 { Color32::from_rgb(20, 20, 20) } else { Color32::from_rgb(40, 40, 40) };
                let mut y = c.y - size.y * 0.5;
                for g in &lines {
                    let p = Pos2::new(c.x - g.size().x * 0.5, y);
                    let lh = g.size().y;
                    if self.text_stroke {
                        for (dx, dy) in [(-1.2, 0.0), (1.2, 0.0), (0.0, -1.2), (0.0, 1.2)] {
                            draw_text_line(painter, p + egui::vec2(dx, dy), g.clone(), outline_c, rot, pivot);
                        }
                    }
                    draw_text_line(painter, p, g.clone(), Color32::WHITE, rot, pivot);
                    if self.bold {
                        let off = rot_vec(egui::vec2(0.7, 0.0), rot);
                        draw_text_line(painter, p + off, g.clone(), Color32::WHITE, rot, pivot);
                    }
                    y += lh;
                }
            }
            Shape::Symbol { pos, kind } => {
                let c = if rot.abs() < 1e-4 { *pos } else { rot_pt(*pos, pivot, rot) };
                paint_symbol(
                    painter,
                    c,
                    *kind,
                    self.font_size,
                    self.color,
                    rot,
                    self.bold,
                    self.italic,
                    self.underline,
                    self.strike,
                    self.text_bg,
                    self.text_stroke,
                );
            }
            Shape::Bubble { pos, text } => {
                let rect = bubble_rect(*pos, text, self.font_size, painter);
                let body = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.bottom() - 8.0));
                let tail = vec![
                    Pos2::new(rect.left() + 16.0, body.bottom()),
                    Pos2::new(rect.left() + 30.0, body.bottom()),
                    Pos2::new(rect.left() + 14.0, rect.bottom()),
                ];
                let white = Color32::from_rgba_unmultiplied(255, 255, 255, 238);
                if rot.abs() < 1e-4 {
                    painter.rect_filled(body, egui::CornerRadius::same(8), white);
                    painter.add(egui::Shape::convex_polygon(tail, white, Stroke::NONE));
                    painter.rect_stroke(body, egui::CornerRadius::same(8), Stroke::new(self.width.max(1.0), self.color), StrokeKind::Middle);
                } else {
                    let body_pts: Vec<Pos2> = rect_corners(body).iter().map(|p| rot_pt(*p, pivot, rot)).collect();
                    painter.add(egui::Shape::convex_polygon(body_pts.clone(), white, Stroke::NONE));
                    let tail_pts: Vec<Pos2> = tail.iter().map(|p| rot_pt(*p, pivot, rot)).collect();
                    painter.add(egui::Shape::convex_polygon(tail_pts, white, Stroke::NONE));
                    paint_path(painter, &body_pts, self.color, self.width, 0, true);
                }
                paint_text_block_ex(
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
                    rot,
                    pivot,
                    self.font_mono,
                );
            }
            Shape::Bracket { a, b } => {
                let pts: Vec<Pos2> = bracket_points(*a, *b)
                    .into_iter()
                    .map(|p| if rot.abs() < 1e-4 { p } else { rot_pt(p, pivot, rot) })
                    .collect();
                paint_path(painter, &pts, self.color, self.width, self.dash, false);
            }
            Shape::Spotlight { a, b, kind, points } => {
                let poly: Vec<Pos2> = spotlight_polygon(*kind, *a, *b, points)
                    .into_iter()
                    .map(|p| if rot.abs() < 1e-4 { p } else { rot_pt(p, pivot, rot) })
                    .collect();
                paint_spotlight(painter, &poly, win_rect, self.color, self.width.max(2.0));
            }
            Shape::Measure { a, b } => {
                let (ra, rb) = if rot.abs() < 1e-4 {
                    (*a, *b)
                } else {
                    (rot_pt(*a, pivot, rot), rot_pt(*b, pivot, rot))
                };
                paint_path(painter, &[ra, rb], self.color, self.width, self.dash, false);
                let delta = rb - ra;
                let len = delta.length().max(0.001);
                let dir = delta / len;
                let perp = egui::vec2(-dir.y, dir.x);
                let tick = 7.0;
                painter.line_segment([ra - perp * tick, ra + perp * tick], stroke);
                painter.line_segment([rb - perp * tick, rb + perp * tick], stroke);
                let label = format!("{:.0} px", (*b - *a).length());
                let mid = Pos2::new((ra.x + rb.x) * 0.5, (ra.y + rb.y) * 0.5) - perp * 14.0;
                let galley = painter.layout_no_wrap(label, FontId::proportional(12.0), Color32::WHITE);
                let lrect = Rect::from_center_size(mid, galley.size() + egui::vec2(10.0, 4.0));
                painter.rect_filled(lrect, egui::CornerRadius::same(4), Color32::from_black_alpha(190));
                painter.galley(lrect.min + egui::vec2(5.0, 2.0), galley, Color32::WHITE);
            }
            Shape::Blur { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
                if rot.abs() < 1e-4 {
                    paint_blur(painter, base, win_rect, rect);
                } else {
                    let poly: Vec<Pos2> = rect_corners(rect).iter().map(|p| rot_pt(*p, pivot, rot)).collect();
                    let mut aabb = Rect::NOTHING;
                    for p in &poly {
                        aabb = aabb.union(Rect::from_pos(*p));
                    }
                    paint_blur(painter, base, win_rect, aabb);
                }
            }
            Shape::HighlightPen { points } => {
                if points.len() >= 2 {
                    let pts: Vec<Pos2> = if rot.abs() < 1e-4 {
                        points.clone()
                    } else {
                        points.iter().map(|p| rot_pt(*p, pivot, rot)).collect()
                    };
                    let w = (self.width * 3.0).max(14.0);
                    let a = fill_alpha(92);
                    painter.add(egui::Shape::line(pts, Stroke::new(w, a)));
                }
            }
            Shape::MosaicPen { points } => {
                if !points.is_empty() {
                    let pts: Vec<Pos2> = if rot.abs() < 1e-4 {
                        points.clone()
                    } else {
                        points.iter().map(|p| rot_pt(*p, pivot, rot)).collect()
                    };
                    let radius = (self.width * 2.0).max(14.0);
                    paint_mosaic_pen(painter, base, win_rect, &pts, radius, self.mosaic_block);
                }
            }
            Shape::Watermark { pos, text } => {
                // 水印平铺覆盖整个选区（由外部裁剪到选区范围），pos 作为平铺起始锚点
                let area = win_rect;
                let lines = layout_text_lines(painter, text, self.font_size.max(12.0), self.color.gamma_multiply(0.35), self.italic, self.underline, self.strike, self.font_mono);
                if let Some(g) = lines.first() {
                    let gw = g.size().x.max(40.0);
                    let step_x = gw + 40.0;
                    let step_y = g.size().y + 36.0;
                    // 从锚点向四周平铺覆盖整个区域
                    let mut y0 = pos.y;
                    while y0 - step_y > area.top() {
                        y0 -= step_y;
                    }
                    let mut x0 = pos.x;
                    while x0 - step_x > area.left() {
                        x0 -= step_x;
                    }
                    let mut row = ((y0 - pos.y) / step_y).round() as i64;
                    let mut y = y0;
                    while y < area.bottom() + step_y {
                        let mut x = x0 - if row.rem_euclid(2) == 0 { 0.0 } else { step_x * 0.5 };
                        while x < area.right() + step_x {
                            let lp = Pos2::new(x, y);
                            let rp = if rot.abs() < 1e-4 { lp } else { rot_pt(lp, pivot, rot) };
                            let mut ts = egui::epaint::TextShape::new(rp, g.clone(), self.color);
                            ts.angle = -0.45 + rot;
                            painter.add(egui::Shape::Text(ts));
                            if self.bold {
                                let mut ts2 = egui::epaint::TextShape::new(rp + egui::vec2(0.8, 0.0), g.clone(), self.color);
                                ts2.angle = -0.45 + rot;
                                painter.add(egui::Shape::Text(ts2));
                            }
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

/// 聚光灯外形多边形：0 椭圆 / 1 矩形 / 2 圆角矩形 / 3 手绘多边形。
fn spotlight_polygon(kind: u8, a: Pos2, b: Pos2, points: &[Pos2]) -> Vec<Pos2> {
    match kind {
        3 => {
            if points.len() >= 3 {
                points.to_vec()
            } else {
                let r = Rect::from_two_pos(a, b);
                vec![r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()]
            }
        }
        1 => {
            let r = Rect::from_two_pos(a, b);
            vec![r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()]
        }
        2 => {
            let r = Rect::from_two_pos(a, b);
            let rad = (r.width().min(r.height()) * 0.18).max(2.0).min(r.width() * 0.5).min(r.height() * 0.5);
            let corners = [
                (Pos2::new(r.right() - rad, r.top() + rad), -std::f32::consts::FRAC_PI_2),
                (Pos2::new(r.right() - rad, r.bottom() - rad), 0.0_f32),
                (Pos2::new(r.left() + rad, r.bottom() - rad), std::f32::consts::FRAC_PI_2),
                (Pos2::new(r.left() + rad, r.top() + rad), std::f32::consts::PI),
            ];
            let mut pts = Vec::new();
            for (c, start_a) in corners {
                for i in 0..=8 {
                    let ang = start_a + i as f32 / 8.0 * std::f32::consts::FRAC_PI_2;
                    pts.push(Pos2::new(c.x + rad * ang.cos(), c.y + rad * ang.sin()));
                }
            }
            pts
        }
        _ => {
            let rect = Rect::from_two_pos(a, b);
            let c = rect.center();
            let rx = (rect.width() * 0.5).max(1.0);
            let ry = (rect.height() * 0.5).max(1.0);
            let mut pts = Vec::with_capacity(64);
            for i in 0..64 {
                let t = i as f32 / 64.0 * std::f32::consts::TAU;
                pts.push(Pos2::new(c.x + rx * t.cos(), c.y + ry * t.sin()));
            }
            pts
        }
    }
}

/// 聚光效果：在区域内把多边形外部压暗（扫描线求区间，任意凸/凹多边形都正确且不重复叠加），再描边。
fn paint_spotlight(painter: &egui::Painter, poly: &[Pos2], area: Rect, color: Color32, width: f32) {
    if poly.len() < 3 || area.width() <= 0.0 || area.height() <= 0.0 {
        return;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in poly {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    let dim = Color32::from_black_alpha(150);
    let step = 3.0_f32;
    let _ = (min_x, max_x, min_y, max_y);
    let mut y = area.top();
    let y_end = area.bottom();
    while y < y_end {
        let sy = y + step * 0.5;
        let mut xs: Vec<f32> = Vec::new();
        for i in 0..poly.len() {
            let p0 = poly[i];
            let p1 = poly[(i + 1) % poly.len()];
            if (p0.y <= sy && p1.y > sy) || (p1.y <= sy && p0.y > sy) {
                let t = (sy - p0.y) / (p1.y - p0.y);
                xs.push(p0.x + t * (p1.x - p0.x));
            }
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let row_top = y.max(area.top());
        let row_bottom = (y + step).min(area.bottom());
        if row_bottom > row_top {
            let mut cursor = area.left();
            let mut idx = 0;
            while idx + 1 < xs.len() {
                let x0 = xs[idx].max(area.left());
                let x1 = xs[idx + 1].min(area.right());
                if x0 > cursor {
                    painter.rect_filled(
                        Rect::from_min_max(Pos2::new(cursor, row_top), Pos2::new(x0, row_bottom)),
                        egui::CornerRadius::ZERO,
                        dim,
                    );
                }
                cursor = cursor.max(x1);
                idx += 2;
            }
            if cursor < area.right() {
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(cursor, row_top), Pos2::new(area.right(), row_bottom)),
                    egui::CornerRadius::ZERO,
                    dim,
                );
            }
        }
        y += step;
    }
    let mut path: Vec<Pos2> = poly.to_vec();
    path.push(poly[0]);
    paint_path(painter, &path, color, width, 0, false);
}

/// 区域模糊：对区域内做均值平滑采样（网格块均值），呈现模糊效果。
fn paint_blur(painter: &egui::Painter, base: &RgbaImage, win_rect: Rect, rect: Rect) {
    let rect = rect.intersect(win_rect);
    if rect.width() < 1.0 || rect.height() < 1.0 || win_rect.width() <= 0.0 || win_rect.height() <= 0.0 {
        return;
    }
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
    let cell = 10.0_f32;
    let mut y = rect.top();
    while y < rect.bottom() {
        let mut x = rect.left();
        while x < rect.right() {
            let cell_rect = Rect::from_min_max(
                Pos2::new(x, y),
                Pos2::new((x + cell).min(rect.right()), (y + cell).min(rect.bottom())),
            );
            // 3x3 邻域平均
            let mut sum = [0u32; 3];
            let mut cnt = 0u32;
            for oy in [-1.0_f32, 0.0, 1.0] {
                for ox in [-1.0_f32, 0.0, 1.0] {
                    let c = cell_rect.center() + egui::vec2(ox * cell, oy * cell);
                    let (px, py) = to_px(c);
                    let p = base.get_pixel(px, py);
                    sum[0] += p[0] as u32;
                    sum[1] += p[1] as u32;
                    sum[2] += p[2] as u32;
                    cnt += 1;
                }
            }
            let color = Color32::from_rgb((sum[0] / cnt) as u8, (sum[1] / cnt) as u8, (sum[2] / cnt) as u8);
            painter.rect_filled(cell_rect, egui::CornerRadius::ZERO, color);
            x += cell;
        }
        y += cell;
    }
}

/// 马赛克画笔：沿路径按块采样并铺马赛克块。
fn paint_mosaic_pen(
    painter: &egui::Painter,
    base: &RgbaImage,
    win_rect: Rect,
    points: &[Pos2],
    radius: f32,
    block_cfg: f32,
) {
    if points.is_empty() || win_rect.width() <= 0.0 || win_rect.height() <= 0.0 {
        return;
    }
    let (iw, ih) = base.dimensions();
    if iw == 0 || ih == 0 {
        return;
    }
    let block = if block_cfg > 0.5 { block_cfg } else { 12.0 };
    let to_px = |p: Pos2| -> (u32, u32) {
        let nx = ((p.x - win_rect.min.x) / win_rect.width()).clamp(0.0, 0.9999);
        let ny = ((p.y - win_rect.min.y) / win_rect.height()).clamp(0.0, 0.9999);
        (
            ((nx * iw as f32) as u32).min(iw - 1),
            ((ny * ih as f32) as u32).min(ih - 1),
        )
    };
    let mut drawn: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();
    for p in points {
        let gx0 = ((p.x - radius) / block).floor() as i32;
        let gy0 = ((p.y - radius) / block).floor() as i32;
        let gx1 = ((p.x + radius) / block).ceil() as i32;
        let gy1 = ((p.y + radius) / block).ceil() as i32;
        for gy in gy0..=gy1 {
            for gx in gx0..=gx1 {
                let center = Pos2::new((gx as f32 + 0.5) * block, (gy as f32 + 0.5) * block);
                if (center - *p).length() > radius {
                    continue;
                }
                if !drawn.insert((gx, gy)) {
                    continue;
                }
                let (px, py) = to_px(center);
                let src = base.get_pixel(px, py);
                let color = Color32::from_rgba_unmultiplied(src[0], src[1], src[2], 255);
                let cell = Rect::from_min_size(
                    Pos2::new(gx as f32 * block, gy as f32 * block),
                    egui::vec2(block, block),
                );
                painter.rect_filled(cell, egui::CornerRadius::ZERO, color);
            }
        }
    }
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


/// 旋转后的马赛克：在旋转矩形包围盒内按网格铺色块，仅填充落在旋转矩形内的格子。
fn paint_mosaic_rotated(
    painter: &egui::Painter,
    base: &RgbaImage,
    win_rect: Rect,
    rect: Rect,
    block_cfg: f32,
    pivot: Pos2,
    rot: f32,
) {
    let poly: Vec<Pos2> = rect_corners(rect).iter().map(|p| rot_pt(*p, pivot, rot)).collect();
    let mut aabb = Rect::NOTHING;
    for p in &poly {
        aabb = aabb.union(Rect::from_pos(*p));
    }
    let aabb = aabb.intersect(win_rect);
    if aabb.width() < 1.0 || aabb.height() < 1.0 || win_rect.width() <= 0.0 || win_rect.height() <= 0.0 {
        return;
    }
    let mut block = if block_cfg > 0.5 { block_cfg } else { 14.0 };
    block = block.max(aabb.width() / 180.0).max(aabb.height() / 120.0);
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
    let mut y = aabb.top();
    while y < aabb.bottom() {
        let mut x = aabb.left();
        while x < aabb.right() {
            let cell = Rect::from_min_max(
                Pos2::new(x, y),
                Pos2::new((x + block).min(aabb.right()), (y + block).min(aabb.bottom())),
            );
            if convex_poly_contains(&poly, cell.center()) {
                let (px, py) = to_px(cell.center());
                let p = base.get_pixel(px, py);
                let color = Color32::from_rgba_unmultiplied(p[0], p[1], p[2], 255);
                painter.rect_filled(cell, egui::CornerRadius::ZERO, color);
            }
            x += block;
        }
        y += block;
    }
}
