//! 标注图形模型与 egui 绘制（预览与导出共用同一套渲染）。

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Stroke};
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
}

impl Tool {
    pub const ALL: [Tool; 11] = [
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
            Shape::Text { pos, .. } | Shape::Number { pos, .. } => {
                *pos += delta;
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
        }
    }

    pub fn paint(&self, painter: &egui::Painter, base: &RgbaImage, win_rect: Rect) {
        let stroke = Stroke::new(self.width.max(1.0), self.color);
        match &self.shape {
            Shape::Rect { a, b } => {
                let rect = Rect::from_two_pos(*a, *b);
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
                paint_mosaic(painter, base, win_rect, Rect::from_two_pos(*a, *b));
            }
            Shape::Text { pos, text } => {
                painter.text(
                    *pos,
                    Align2::LEFT_TOP,
                    text,
                    FontId::proportional(self.font_size.max(10.0)),
                    self.color,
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
    let rect = rect.intersect(win_rect);
    if rect.width() < 1.0 || rect.height() < 1.0 || win_rect.width() <= 0.0 || win_rect.height() <= 0.0 {
        return;
    }
    let mut block = 14.0_f32;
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
