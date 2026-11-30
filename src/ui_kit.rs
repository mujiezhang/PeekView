// Custom high-craft desktop UI component kit for PeekView (`egui 0.37`):
// - Crisp geometric vector icons painted directly via `egui::Painter` (resolution-independent DPI)
// - Intrinsic-width segmented controls (immune to `Layout::right_to_left` box stretching)
// - Refined ghost/pill/primary buttons with soft hover & active states
// - Unified zoom capsule (`- | 100% | +`) and page stepper styling
// - Browser/Linear-grade document tabs with strictly disjoint body vs circular close (`×`) hit rects

use crate::theme::ThemePalette;
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Margin, Painter, Pos2, Rect,
    Response, Sense, Shadow, Stroke, StrokeKind, Ui, Vec2,
};
use std::f32::consts::TAU;
use std::hash::Hash;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    FolderOpen,
    Sidebar,
    SinglePage,
    DoublePage,
    FitWidth,
    FitPage,
    ActualSize,
    ZoomOut,
    ZoomIn,
    RotateCw,
    Search,
    Copy,
    Checkerboard,
    Wrap,
    LineNumbers,
    Outline,
    BookOpen,
    Code,
    Columns,
    SplitView,
    FolderLocate,
    Sun,
    EyeCare,
    Moon,
    Fullscreen,
    ExitFullscreen,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    Plus,
    Close,
    Translate,
    Settings,
    Refresh,
    Pin,
    Grip,
    Check,
    Play,
    Grid,
    Download,
    Filter,
    Info,
    Markup,
    Freeze,
}

/// Paint a crisp, pixel-balanced 14–16px geometric vector icon centered at `c`.
pub fn draw_icon(painter: &Painter, c: Pos2, size: f32, icon: Icon, color: Color32) {
    let r = size * 0.5;
    let sw = (size * 0.105).clamp(1.25, 1.8);
    let st = Stroke::new(sw, color);
    let thin = Stroke::new((sw * 0.85).max(1.1), color);

    match icon {
        Icon::FolderOpen => {
            let pts = vec![
                Pos2::new(c.x - r * 0.82, c.y - r * 0.58),
                Pos2::new(c.x - r * 0.18, c.y - r * 0.58),
                Pos2::new(c.x + r * 0.02, c.y - r * 0.30),
                Pos2::new(c.x + r * 0.82, c.y - r * 0.30),
                Pos2::new(c.x + r * 0.82, c.y + r * 0.62),
                Pos2::new(c.x - r * 0.82, c.y + r * 0.62),
                Pos2::new(c.x - r * 0.82, c.y - r * 0.58),
            ];
            painter.add(egui::Shape::line(pts, st));
        }
        Icon::Sidebar => {
            let rect = Rect::from_center_size(c, Vec2::new(size * 0.90, size * 0.76));
            painter.rect_stroke(rect, CornerRadius::same(2), st, StrokeKind::Middle);
            let split_x = rect.min.x + rect.width() * 0.36;
            painter.line_segment(
                [Pos2::new(split_x, rect.min.y), Pos2::new(split_x, rect.max.y)],
                st,
            );
            let tx0 = rect.min.x + 2.2;
            let tx1 = split_x - 2.2;
            if tx1 > tx0 {
                painter.line_segment(
                    [Pos2::new(tx0, c.y - r * 0.22), Pos2::new(tx1, c.y - r * 0.22)],
                    thin,
                );
                painter.line_segment(
                    [Pos2::new(tx0, c.y + r * 0.14), Pos2::new(tx1, c.y + r * 0.14)],
                    thin,
                );
            }
        }
        Icon::SinglePage => {
            let rect = Rect::from_center_size(c, Vec2::new(size * 0.66, size * 0.84));
            painter.rect_stroke(rect, CornerRadius::same(2), st, StrokeKind::Middle);
            painter.line_segment(
                [
                    Pos2::new(rect.min.x + 2.5, c.y - r * 0.18),
                    Pos2::new(rect.max.x - 2.5, c.y - r * 0.18),
                ],
                thin,
            );
            painter.line_segment(
                [
                    Pos2::new(rect.min.x + 2.5, c.y + r * 0.20),
                    Pos2::new(rect.max.x - 3.5, c.y + r * 0.20),
                ],
                thin,
            );
        }
        Icon::DoublePage => {
            let gap = 1.4;
            let pw = size * 0.44;
            let ph = size * 0.76;
            let left = Rect::from_min_size(
                Pos2::new(c.x - pw - gap * 0.5, c.y - ph * 0.5),
                Vec2::new(pw, ph),
            );
            let right = Rect::from_min_size(
                Pos2::new(c.x + gap * 0.5, c.y - ph * 0.5),
                Vec2::new(pw, ph),
            );
            painter.rect_stroke(left, CornerRadius::same(1), st, StrokeKind::Middle);
            painter.rect_stroke(right, CornerRadius::same(1), st, StrokeKind::Middle);
        }
        Icon::FitWidth => {
            let x0 = c.x - r * 0.82;
            let x1 = c.x + r * 0.82;
            let yh = r * 0.58;
            painter.line_segment([Pos2::new(x0, c.y - yh), Pos2::new(x0, c.y + yh)], st);
            painter.line_segment([Pos2::new(x1, c.y - yh), Pos2::new(x1, c.y + yh)], st);
            let ax0 = c.x - r * 0.48;
            let ax1 = c.x + r * 0.48;
            painter.line_segment([Pos2::new(ax0, c.y), Pos2::new(ax1, c.y)], st);
            let tip = r * 0.26;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(ax0 + tip, c.y - tip),
                    Pos2::new(ax0, c.y),
                    Pos2::new(ax0 + tip, c.y + tip),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(ax1 - tip, c.y - tip),
                    Pos2::new(ax1, c.y),
                    Pos2::new(ax1 - tip, c.y + tip),
                ],
                st,
            ));
        }
        Icon::FitPage => {
            let d = r * 0.74;
            let arm = r * 0.42;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = Pos2::new(c.x + sx * d, c.y + sy * d);
                painter.add(egui::Shape::line(
                    vec![
                        Pos2::new(corner.x - sx * arm, corner.y),
                        corner,
                        Pos2::new(corner.x, corner.y - sy * arm),
                    ],
                    st,
                ));
            }
        }
        Icon::ActualSize => {
            let rect = Rect::from_center_size(c, Vec2::new(size * 0.90, size * 0.74));
            painter.rect_stroke(rect, CornerRadius::same(2), thin, StrokeKind::Middle);
            painter.text(
                c,
                Align2::CENTER_CENTER,
                "1:1",
                FontId::proportional((size * 0.54).max(8.0)),
                color,
            );
        }
        Icon::ZoomOut => {
            let d = r * 0.56;
            painter.line_segment([Pos2::new(c.x - d, c.y), Pos2::new(c.x + d, c.y)], st);
        }
        Icon::ZoomIn | Icon::Plus => {
            let d = r * 0.56;
            painter.line_segment([Pos2::new(c.x - d, c.y), Pos2::new(c.x + d, c.y)], st);
            painter.line_segment([Pos2::new(c.x, c.y - d), Pos2::new(c.x, c.y + d)], st);
        }
        Icon::RotateCw => {
            // Standard clockwise 270° circular arrow: starts at ~4 o'clock (0.24π), sweeps CW
            // through 6 -> 9 -> 12 and terminates at ~1:45 o'clock (1.74π) with arrowhead
            // pointing cleanly clockwise (down-right) into the open gap!
            let rad = r * 0.68;
            let a_start = std::f32::consts::PI * 0.24;
            let a_end = std::f32::consts::PI * 1.74;
            let mut pts = Vec::with_capacity(16);
            for i in 0..=14 {
                let a = a_start + (a_end - a_start) * (i as f32 / 14.0);
                pts.push(Pos2::new(c.x + a.cos() * rad, c.y + a.sin() * rad));
            }
            painter.add(egui::Shape::line(pts, st));
            // Clockwise arrowhead at the END of the arc pointing down-right along CW tangent
            let tip = Pos2::new(c.x + a_end.cos() * rad, c.y + a_end.sin() * rad);
            let tx = -a_end.sin();
            let ty = a_end.cos();
            let nx = a_end.cos();
            let ny = a_end.sin();
            let arm = r * 0.44;
            let wing1 = Pos2::new(
                tip.x - tx * arm * 0.85 - nx * arm * 0.65,
                tip.y - ty * arm * 0.85 - ny * arm * 0.65,
            );
            let wing2 = Pos2::new(
                tip.x - tx * arm * 0.85 + nx * arm * 0.65,
                tip.y - ty * arm * 0.85 + ny * arm * 0.65,
            );
            painter.add(egui::Shape::line(vec![wing1, tip, wing2], st));
        }
        Icon::Search => {
            let cc = Pos2::new(c.x - r * 0.16, c.y - r * 0.16);
            let cr = r * 0.52;
            painter.circle_stroke(cc, cr, st);
            let h0 = Pos2::new(cc.x + cr * 0.72, cc.y + cr * 0.72);
            let h1 = Pos2::new(c.x + r * 0.74, c.y + r * 0.74);
            painter.line_segment([h0, h1], Stroke::new(sw * 1.15, color));
        }
        Icon::Copy => {
            let back = Rect::from_min_size(
                Pos2::new(c.x - r * 0.72, c.y - r * 0.76),
                Vec2::new(size * 0.54, size * 0.62),
            );
            let front = Rect::from_min_size(
                Pos2::new(c.x - r * 0.26, c.y - r * 0.30),
                Vec2::new(size * 0.56, size * 0.64),
            );
            painter.rect_stroke(back, CornerRadius::same(2), thin, StrokeKind::Middle);
            painter.rect_stroke(front, CornerRadius::same(2), st, StrokeKind::Middle);
        }
        Icon::Checkerboard => {
            let rect = Rect::from_center_size(c, Vec2::splat(size * 0.80));
            painter.rect_stroke(rect, CornerRadius::same(2), thin, StrokeKind::Middle);
            let half = rect.size() * 0.5;
            painter.rect_filled(Rect::from_min_size(rect.min, half), 0.0, color);
            painter.rect_filled(Rect::from_min_size(rect.center(), half), 0.0, color);
        }
        Icon::Wrap => {
            let x0 = c.x - r * 0.75;
            let x1 = c.x + r * 0.72;
            painter.line_segment(
                [Pos2::new(x0, c.y - r * 0.52), Pos2::new(x1, c.y - r * 0.52)],
                st,
            );
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(x0, c.y),
                    Pos2::new(x1 - r * 0.12, c.y),
                    Pos2::new(x1, c.y + r * 0.16),
                    Pos2::new(x1, c.y + r * 0.38),
                    Pos2::new(x1 - r * 0.16, c.y + r * 0.52),
                    Pos2::new(c.x + r * 0.02, c.y + r * 0.52),
                ],
                st,
            ));
            let ax = c.x + r * 0.02;
            let ay = c.y + r * 0.52;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(ax + r * 0.24, ay - r * 0.22),
                    Pos2::new(ax, ay),
                    Pos2::new(ax + r * 0.24, ay + r * 0.22),
                ],
                st,
            ));
        }
        Icon::LineNumbers => {
            let x0 = c.x - r * 0.76;
            let x1 = c.x - r * 0.34;
            let x2 = c.x - r * 0.10;
            let x3 = c.x + r * 0.76;
            for dy in [-0.46, 0.0, 0.46] {
                let y = c.y + r * dy;
                painter.line_segment([Pos2::new(x0, y), Pos2::new(x1, y)], thin);
                painter.line_segment([Pos2::new(x2, y), Pos2::new(x3, y)], st);
            }
        }
        Icon::Outline => {
            let x0 = c.x - r * 0.74;
            let x1 = c.x + r * 0.74;
            painter.line_segment(
                [Pos2::new(x0, c.y - r * 0.48), Pos2::new(x1, c.y - r * 0.48)],
                st,
            );
            painter.line_segment([Pos2::new(x0 + r * 0.32, c.y), Pos2::new(x1, c.y)], st);
            painter.line_segment(
                [
                    Pos2::new(x0 + r * 0.32, c.y + r * 0.48),
                    Pos2::new(x1 - r * 0.2, c.y + r * 0.48),
                ],
                st,
            );
        }
        Icon::BookOpen => {
            let y0 = c.y - r * 0.56;
            let y1 = c.y + r * 0.58;
            painter.line_segment([Pos2::new(c.x, y0 + r * 0.14), Pos2::new(c.x, y1)], st);
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x, y0 + r * 0.14),
                    Pos2::new(c.x - r * 0.78, y0),
                    Pos2::new(c.x - r * 0.78, y1 - r * 0.12),
                    Pos2::new(c.x, y1),
                    Pos2::new(c.x + r * 0.78, y1 - r * 0.12),
                    Pos2::new(c.x + r * 0.78, y0),
                    Pos2::new(c.x, y0 + r * 0.14),
                ],
                st,
            ));
        }
        Icon::Code => {
            let dx = r * 0.78;
            let dy = r * 0.42;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - r * 0.32, c.y - dy),
                    Pos2::new(c.x - dx, c.y),
                    Pos2::new(c.x - r * 0.32, c.y + dy),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x + r * 0.32, c.y - dy),
                    Pos2::new(c.x + dx, c.y),
                    Pos2::new(c.x + r * 0.32, c.y + dy),
                ],
                st,
            ));
            painter.line_segment(
                [
                    Pos2::new(c.x + r * 0.12, c.y - r * 0.56),
                    Pos2::new(c.x - r * 0.12, c.y + r * 0.56),
                ],
                thin,
            );
        }
        Icon::Columns => {
            let rect = Rect::from_center_size(c, Vec2::new(size * 0.90, size * 0.76));
            painter.rect_stroke(rect, CornerRadius::same(2), st, StrokeKind::Middle);
            let x1 = rect.min.x + rect.width() / 3.0;
            let x2 = rect.min.x + rect.width() * 2.0 / 3.0;
            painter.line_segment([Pos2::new(x1, rect.min.y), Pos2::new(x1, rect.max.y)], thin);
            painter.line_segment([Pos2::new(x2, rect.min.y), Pos2::new(x2, rect.max.y)], thin);
        }
        Icon::SplitView => {
            let rect = Rect::from_center_size(c, Vec2::new(size * 0.92, size * 0.76));
            painter.rect_stroke(rect, CornerRadius::same(2), st, StrokeKind::Middle);
            painter.line_segment([Pos2::new(c.x, rect.min.y), Pos2::new(c.x, rect.max.y)], st);
        }
        Icon::FolderLocate => {
            let pts = vec![
                Pos2::new(c.x - r * 0.80, c.y - r * 0.55),
                Pos2::new(c.x - r * 0.20, c.y - r * 0.55),
                Pos2::new(c.x, c.y - r * 0.28),
                Pos2::new(c.x + r * 0.80, c.y - r * 0.28),
                Pos2::new(c.x + r * 0.80, c.y + r * 0.58),
                Pos2::new(c.x - r * 0.80, c.y + r * 0.58),
                Pos2::new(c.x - r * 0.80, c.y - r * 0.55),
            ];
            painter.add(egui::Shape::line(pts, st));
            let p0 = Pos2::new(c.x - r * 0.14, c.y + r * 0.34);
            let p1 = Pos2::new(c.x + r * 0.34, c.y - r * 0.04);
            painter.line_segment([p0, p1], thin);
        }
        Icon::Sun => {
            let cr = r * 0.38;
            painter.circle_stroke(c, cr, st);
            for i in 0..8 {
                let a = (i as f32 / 8.0) * TAU;
                let p0 = Pos2::new(c.x + a.cos() * (r * 0.62), c.y + a.sin() * (r * 0.62));
                let p1 = Pos2::new(c.x + a.cos() * (r * 0.88), c.y + a.sin() * (r * 0.88));
                painter.line_segment([p0, p1], thin);
            }
        }
        Icon::EyeCare => {
            let w = r * 0.78;
            let h = r * 0.72;
            let pts = vec![
                Pos2::new(c.x - w * 0.78, c.y + h * 0.78),
                Pos2::new(c.x - w * 0.68, c.y - h * 0.18),
                Pos2::new(c.x + w * 0.04, c.y - h * 0.82),
                Pos2::new(c.x + w * 0.84, c.y - h * 0.84),
                Pos2::new(c.x + w * 0.74, c.y + h * 0.12),
                Pos2::new(c.x + w * 0.08, c.y + h * 0.76),
                Pos2::new(c.x - w * 0.78, c.y + h * 0.78),
            ];
            painter.add(egui::Shape::line(pts, st));
            painter.line_segment(
                [
                    Pos2::new(c.x - w * 0.78, c.y + h * 0.78),
                    Pos2::new(c.x + w * 0.34, c.y - h * 0.34),
                ],
                thin,
            );
        }
        Icon::Moon => {
            let rad = r * 0.74;
            let mut pts = Vec::with_capacity(22);
            for i in 0..=11 {
                let a = -0.35 + (i as f32 / 11.0) * (std::f32::consts::PI * 1.38);
                pts.push(Pos2::new(c.x + a.cos() * rad, c.y + a.sin() * rad));
            }
            for i in (0..=9).rev() {
                let t = i as f32 / 9.0;
                let a = -0.15 + t * (std::f32::consts::PI * 1.02);
                pts.push(Pos2::new(
                    c.x + rad * 0.38 + a.cos() * (rad * 0.62),
                    c.y - rad * 0.24 + a.sin() * (rad * 0.62),
                ));
            }
            if let Some(&first) = pts.first() {
                pts.push(first);
            }
            painter.add(egui::Shape::line(pts, st));
        }
        Icon::Fullscreen => {
            let d = r * 0.74;
            let arm = r * 0.42;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = Pos2::new(c.x + sx * d, c.y + sy * d);
                painter.add(egui::Shape::line(
                    vec![
                        Pos2::new(corner.x - sx * arm, corner.y),
                        corner,
                        Pos2::new(corner.x, corner.y - sy * arm),
                    ],
                    st,
                ));
            }
        }
        Icon::ExitFullscreen => {
            let d = r * 0.30;
            let arm = r * 0.44;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = Pos2::new(c.x + sx * d, c.y + sy * d);
                painter.add(egui::Shape::line(
                    vec![
                        Pos2::new(corner.x + sx * arm, corner.y),
                        corner,
                        Pos2::new(corner.x, corner.y + sy * arm),
                    ],
                    st,
                ));
            }
        }
        Icon::ChevronLeft => {
            let dx = r * 0.26;
            let dy = r * 0.52;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x + dx, c.y - dy),
                    Pos2::new(c.x - dx, c.y),
                    Pos2::new(c.x + dx, c.y + dy),
                ],
                st,
            ));
        }
        Icon::ChevronRight => {
            let dx = r * 0.26;
            let dy = r * 0.52;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - dx, c.y - dy),
                    Pos2::new(c.x + dx, c.y),
                    Pos2::new(c.x - dx, c.y + dy),
                ],
                st,
            ));
        }
        Icon::ChevronDown => {
            let dx = r * 0.48;
            let dy = r * 0.24;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - dx, c.y - dy),
                    Pos2::new(c.x, c.y + dy),
                    Pos2::new(c.x + dx, c.y - dy),
                ],
                st,
            ));
        }
        Icon::Grip => {
            // Subtle 2×3 dot drag handle
            let dx = r * 0.32;
            let dy = r * 0.50;
            let dot_r = (size * 0.085).clamp(1.0, 1.4);
            for ix in [-1.0, 1.0] {
                for iy in [-1.0, 0.0, 1.0] {
                    painter.circle_filled(Pos2::new(c.x + ix * dx, c.y + iy * dy), dot_r, color);
                }
            }
        }
        Icon::Check => {
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - r * 0.62, c.y + r * 0.02),
                    Pos2::new(c.x - r * 0.14, c.y + r * 0.52),
                    Pos2::new(c.x + r * 0.66, c.y - r * 0.46),
                ],
                st,
            ));
        }
        Icon::Close => {
            let d = r * 0.48;
            painter.line_segment([Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)], st);
            painter.line_segment([Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)], st);
        }
        Icon::Translate => {
            // Crisp bilingual "文/A" glyph: left top-half stylized 文, right bottom-half A
            let x0 = c.x - r * 0.78;
            let x1 = c.x - r * 0.02;
            let y0 = c.y - r * 0.62;
            let ym = c.y - r * 0.34;
            let yb = c.y + r * 0.22;
            // Top horizontal bar + stem of 文
            painter.line_segment([Pos2::new(x0, ym), Pos2::new(x1, ym)], st);
            painter.line_segment([Pos2::new((x0 + x1) * 0.5, y0), Pos2::new((x0 + x1) * 0.5, ym)], st);
            // Crossing strokes of 文
            painter.line_segment([Pos2::new(x1 - r * 0.12, ym), Pos2::new(x0 + r * 0.08, yb)], thin);
            painter.line_segment([Pos2::new(x0 + r * 0.18, ym + r * 0.08), Pos2::new(x1 - r * 0.04, yb)], thin);
            // Bottom-right crisp 'A'
            let ax = c.x + r * 0.38;
            let ay0 = c.y - r * 0.16;
            let ay1 = c.y + r * 0.72;
            let aw = r * 0.38;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(ax - aw, ay1),
                    Pos2::new(ax, ay0),
                    Pos2::new(ax + aw, ay1),
                ],
                st,
            ));
            painter.line_segment(
                [
                    Pos2::new(ax - aw * 0.56, ay0 + (ay1 - ay0) * 0.65),
                    Pos2::new(ax + aw * 0.56, ay0 + (ay1 - ay0) * 0.65),
                ],
                thin,
            );
        }
        Icon::Settings => {
            // Clean geometric gear (inner circle + 6 crisp radial teeth)
            painter.circle_stroke(c, r * 0.34, st);
            for i in 0..6 {
                let a = (i as f32 / 6.0) * TAU;
                let p0 = Pos2::new(c.x + a.cos() * (r * 0.52), c.y + a.sin() * (r * 0.52));
                let p1 = Pos2::new(c.x + a.cos() * (r * 0.78), c.y + a.sin() * (r * 0.78));
                painter.line_segment([p0, p1], st);
            }
        }
        Icon::Refresh => {
            let rad = r * 0.66;
            let a_start = std::f32::consts::PI * 0.28;
            let a_end = std::f32::consts::PI * 1.80;
            let mut pts = Vec::with_capacity(14);
            for i in 0..=12 {
                let a = a_start + (a_end - a_start) * (i as f32 / 12.0);
                pts.push(Pos2::new(c.x + a.cos() * rad, c.y + a.sin() * rad));
            }
            painter.add(egui::Shape::line(pts, st));
            let tip = Pos2::new(c.x + a_end.cos() * rad, c.y + a_end.sin() * rad);
            let tx = -a_end.sin();
            let ty = a_end.cos();
            let nx = a_end.cos();
            let ny = a_end.sin();
            let arm = r * 0.40;
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(tip.x - tx * arm - nx * arm * 0.6, tip.y - ty * arm - ny * arm * 0.6),
                    tip,
                    Pos2::new(tip.x - tx * arm + nx * arm * 0.6, tip.y - ty * arm + ny * arm * 0.6),
                ],
                st,
            ));
        }
        Icon::Pin => {
            // Diagonal thumbtack pin
            painter.line_segment(
                [Pos2::new(c.x - r * 0.15, c.y - r * 0.70), Pos2::new(c.x + r * 0.68, c.y + r * 0.12)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x - r * 0.45, c.y + r * 0.45), Pos2::new(c.x + r * 0.25, c.y - r * 0.25)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x - r * 0.72, c.y + r * 0.72), Pos2::new(c.x - r * 0.30, c.y + r * 0.30)],
                thin,
            );
        }
        Icon::Play => {
            // Crisp right-pointing filled play triangle (for PPT slideshow presentation)
            let pts = vec![
                Pos2::new(c.x - r * 0.42, c.y - r * 0.64),
                Pos2::new(c.x + r * 0.66, c.y),
                Pos2::new(c.x - r * 0.42, c.y + r * 0.64),
            ];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Grid => {
            // 2x2 crisp slide-sorter grid
            let gap = r * 0.16;
            let cell = r * 0.54;
            for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let cx = c.x + dx * (cell * 0.5 + gap * 0.5);
                let cy = c.y + dy * (cell * 0.5 + gap * 0.5);
                let rr = Rect::from_center_size(Pos2::new(cx, cy), Vec2::splat(cell));
                painter.rect_stroke(rr, CornerRadius::same(2), thin, StrokeKind::Inside);
            }
        }
        Icon::Download => {
            // Downward arrow into clean tray
            painter.line_segment(
                [Pos2::new(c.x, c.y - r * 0.68), Pos2::new(c.x, c.y + r * 0.24)],
                st,
            );
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - r * 0.36, c.y - r * 0.08),
                    Pos2::new(c.x, c.y + r * 0.28),
                    Pos2::new(c.x + r * 0.36, c.y - r * 0.08),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - r * 0.64, c.y + r * 0.34),
                    Pos2::new(c.x - r * 0.64, c.y + r * 0.68),
                    Pos2::new(c.x + r * 0.64, c.y + r * 0.68),
                    Pos2::new(c.x + r * 0.64, c.y + r * 0.34),
                ],
                st,
            ));
        }
        Icon::Filter => {
            // Minimal geometric funnel
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - r * 0.68, c.y - r * 0.56),
                    Pos2::new(c.x + r * 0.68, c.y - r * 0.56),
                    Pos2::new(c.x + r * 0.16, c.y + r * 0.06),
                    Pos2::new(c.x + r * 0.16, c.y + r * 0.66),
                    Pos2::new(c.x - r * 0.16, c.y + r * 0.46),
                    Pos2::new(c.x - r * 0.16, c.y + r * 0.06),
                    Pos2::new(c.x - r * 0.68, c.y - r * 0.56),
                ],
                thin,
            ));
        }
        Icon::Info => {
            // Circle with subtle `i`
            painter.circle_stroke(c, r * 0.72, st);
            painter.circle_filled(Pos2::new(c.x, c.y - r * 0.30), (r * 0.13).max(1.1), color);
            painter.line_segment(
                [Pos2::new(c.x, c.y - r * 0.04), Pos2::new(c.x, c.y + r * 0.38)],
                st,
            );
        }
        Icon::Markup => {
            // Review comment / revision callout bubble
            let box_r = Rect::from_min_max(
                Pos2::new(c.x - r * 0.72, c.y - r * 0.62),
                Pos2::new(c.x + r * 0.72, c.y + r * 0.36),
            );
            painter.rect_stroke(box_r, CornerRadius::same(2), thin, StrokeKind::Inside);
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - r * 0.32, c.y + r * 0.36),
                    Pos2::new(c.x - r * 0.48, c.y + r * 0.70),
                    Pos2::new(c.x + r * 0.04, c.y + r * 0.36),
                ],
                thin,
            ));
            painter.line_segment(
                [Pos2::new(c.x - r * 0.40, c.y - r * 0.24), Pos2::new(c.x + r * 0.40, c.y - r * 0.24)],
                thin,
            );
            painter.line_segment(
                [Pos2::new(c.x - r * 0.40, c.y + r * 0.06), Pos2::new(c.x + r * 0.20, c.y + r * 0.06)],
                thin,
            );
        }
        Icon::Freeze => {
            // Spreadsheet with emphasized frozen top header bar
            let outer = Rect::from_center_size(c, Vec2::new(r * 1.44, r * 1.36));
            let top_band = Rect::from_min_max(
                outer.min,
                Pos2::new(outer.max.x, outer.min.y + outer.height() * 0.34),
            );
            painter.rect_filled(top_band, CornerRadius::same(1), color.gamma_multiply(0.35));
            painter.rect_stroke(outer, CornerRadius::same(2), thin, StrokeKind::Inside);
            painter.line_segment(
                [Pos2::new(outer.min.x, top_band.max.y), Pos2::new(outer.max.x, top_band.max.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x, top_band.max.y), Pos2::new(c.x, outer.max.y)],
                thin,
            );
        }
    }
}

/// Subtle 1px × 16px vertical hairline divider for toolbar sections.
pub fn toolbar_divider(ui: &mut Ui, pal: &ThemePalette) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(9.0, 26.0), Sense::hover());
    let x = rect.center().x.round() + 0.5;
    ui.painter().line_segment(
        [
            Pos2::new(x, rect.center().y - 7.5),
            Pos2::new(x, rect.center().y + 7.5),
        ],
        Stroke::new(1.0, pal.divider),
    );
}

/// Sleek ghost/active/primary toolbar button with exact intrinsic width and uniform 26px height.
pub fn tool_button(
    ui: &mut Ui,
    pal: &ThemePalette,
    icon: Option<Icon>,
    label: Option<&str>,
    active: bool,
    primary: bool,
    tooltip: &str,
) -> Response {
    let height = 26.0;
    let font_id = FontId::proportional(12.2);
    let icon_size = 13.5;

    let galley = label.map(|txt| {
        ui.painter()
            .layout_no_wrap(txt.to_owned(), font_id.clone(), Color32::WHITE)
    });
    let text_w = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
    let has_icon = icon.is_some();
    let has_text = galley.is_some();

    let total_w = match (has_icon, has_text) {
        (true, true) => 9.0 + icon_size + 5.5 + text_w + 10.0,
        (true, false) => 26.0,
        (false, true) => 10.0 + text_w + 10.0,
        (false, false) => 26.0,
    };

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w.ceil(), height), Sense::click());
    if resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let down = resp.is_pointer_button_down_on();

        let (bg, border, fg, icon_col) = if primary {
            let base = pal.accent;
            let fill = if down {
                darken_or_lighten(base, 0.86)
            } else if hovered {
                darken_or_lighten(base, 0.93)
            } else {
                base
            };
            (fill, Stroke::NONE, Color32::WHITE, Color32::WHITE)
        } else if active {
            (
                pal.active_pill_bg,
                Stroke::new(1.0, pal.accent.linear_multiply(0.38)),
                pal.active_pill_text,
                pal.accent,
            )
        } else if down || hovered {
            (pal.hover_fill, Stroke::NONE, pal.text, pal.text)
        } else {
            (Color32::TRANSPARENT, Stroke::NONE, pal.text, pal.muted)
        };

        let p = ui.painter();
        if bg != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(6), bg);
        }
        if border != Stroke::NONE {
            p.rect_stroke(rect, CornerRadius::same(6), border, StrokeKind::Inside);
        }

        let mut cur_x = rect.min.x
            + match (has_icon, has_text) {
                (true, true) => 9.0,
                (true, false) => (rect.width() - icon_size) * 0.5,
                (false, true) => (rect.width() - text_w) * 0.5,
                (false, false) => 0.0,
            };

        if let Some(ic) = icon {
            let ic_center = Pos2::new(cur_x + icon_size * 0.5, rect.center().y);
            draw_icon(p, ic_center, icon_size, ic, icon_col);
            cur_x += icon_size + 5.5;
        }
        if let Some(txt) = label {
            p.text(
                Pos2::new(cur_x, rect.center().y),
                Align2::LEFT_CENTER,
                txt,
                font_id,
                fg,
            );
        }
    }

    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}

/// Crisp pill button with label + trailing vector chevron (avoids missing Unicode `▾` tofu boxes).
pub fn dropdown_button(
    ui: &mut Ui,
    pal: &ThemePalette,
    label: &str,
    active: bool,
    tooltip: &str,
) -> Response {
    let height = 24.0;
    let font_id = FontId::proportional(11.8);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_id.clone(), Color32::WHITE);
    let text_w = galley.size().x;
    let total_w = (9.0 + text_w + 5.0 + 10.0 + 7.0).ceil();

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::click());
    if resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let (bg, border, fg) = if active {
            (
                pal.active_pill_bg,
                Stroke::new(1.0, pal.accent.linear_multiply(0.4)),
                pal.active_pill_text,
            )
        } else if hovered {
            (pal.hover_fill, Stroke::new(1.0, pal.border), pal.text)
        } else {
            (pal.control_bg, Stroke::new(1.0, pal.border.linear_multiply(0.8)), pal.text)
        };

        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), bg);
        p.rect_stroke(rect, CornerRadius::same(6), border, StrokeKind::Inside);
        p.text(
            Pos2::new(rect.min.x + 9.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font_id,
            fg,
        );
        draw_icon(
            p,
            Pos2::new(rect.max.x - 11.0, rect.center().y),
            10.5,
            Icon::ChevronDown,
            if active { pal.accent } else { pal.muted },
        );
    }

    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}

/// Outlined secondary button (subtle surface fill + 1px hairline border) for modal forms.
pub fn outlined_button(
    ui: &mut Ui,
    pal: &ThemePalette,
    icon: Option<Icon>,
    label: &str,
    active: bool,
    tooltip: &str,
) -> Response {
    let height = 26.0;
    let font_id = FontId::proportional(12.0);
    let icon_size = 13.0;
    let text_w = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_id.clone(), Color32::WHITE)
        .size()
        .x;
    let total_w = if icon.is_some() {
        9.0 + icon_size + 5.0 + text_w + 10.0
    } else {
        11.0 + text_w + 11.0
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w.ceil(), height), Sense::click());
    if resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let (bg, border, fg, ic_col) = if active {
            (
                pal.active_pill_bg,
                Stroke::new(1.0, pal.accent),
                pal.active_pill_text,
                pal.accent,
            )
        } else if hovered {
            (pal.hover_fill, Stroke::new(1.0, pal.border), pal.text, pal.text)
        } else {
            (pal.control_bg, Stroke::new(1.0, pal.border), pal.text, pal.muted)
        };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), bg);
        p.rect_stroke(rect, CornerRadius::same(6), border, StrokeKind::Inside);
        let mut x = rect.min.x + if icon.is_some() { 9.0 } else { (rect.width() - text_w) * 0.5 };
        if let Some(ic) = icon {
            draw_icon(p, Pos2::new(x + icon_size * 0.5, rect.center().y), icon_size, ic, ic_col);
            x += icon_size + 5.0;
        }
        p.text(Pos2::new(x, rect.center().y), Align2::LEFT_CENTER, label, font_id, fg);
    }
    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}

/// Crisp 26×26 square icon button for compact toolbar controls.
pub fn icon_button(
    ui: &mut Ui,
    pal: &ThemePalette,
    icon: Icon,
    active: bool,
    tooltip: &str,
) -> Response {
    tool_button(ui, pal, Some(icon), None, active, false, tooltip)
}

/// Crisp circular close button for floating popovers (search bar, performance panel).
pub fn close_circle_button(
    ui: &mut Ui,
    pal: &ThemePalette,
    size: f32,
    tooltip: &str,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    if resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        if hovered {
            p.circle_filled(rect.center(), size * 0.48, pal.close_hover_bg);
        }
        let fg = if hovered { pal.close_hover_fg } else { pal.muted };
        draw_icon(p, rect.center(), size * 0.54, Icon::Close, fg);
    }
    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}

/// Exact-width elevated pill segmented control (e.g. `明亮 | 护眼 | 夜间`, `单页 | 双页`, `适合宽度 | 适合整页`).
/// Uses exact allocated dimensions so it NEVER stretches inside `Layout::right_to_left`!
pub fn segmented_control<T: Copy + Eq>(
    ui: &mut Ui,
    pal: &ThemePalette,
    id_salt: impl Hash + std::fmt::Debug,
    current: T,
    items: &[(T, Option<Icon>, &str, &str)],
) -> Option<T> {
    if items.is_empty() {
        return None;
    }
    let height = 26.0;
    let pad_outer = 2.0;
    let seg_gap = 2.0;
    let font_id = FontId::proportional(12.0);
    let icon_size = 12.5;

    let mut widths = Vec::with_capacity(items.len());
    let mut total_w = pad_outer * 2.0;
    for (i, &(_, icon, label, _)) in items.iter().enumerate() {
        let tw = if label.is_empty() {
            0.0
        } else {
            ui.painter()
                .layout_no_wrap(label.to_owned(), font_id.clone(), Color32::WHITE)
                .size()
                .x
        };
        let w = match (icon.is_some(), !label.is_empty()) {
            (true, true) => 8.0 + icon_size + 4.5 + tw + 9.0,
            (true, false) => 26.0,
            (false, true) => 9.0 + tw + 9.0,
            (false, false) => 24.0,
        };
        let w = w.ceil();
        widths.push(w);
        total_w += w;
        if i + 1 < items.len() {
            total_w += seg_gap;
        }
    }

    let (track_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());
    let p = ui.painter();

    // Recessed track
    p.rect_filled(track_rect, CornerRadius::same(7), pal.segment_track);
    p.rect_stroke(
        track_rect,
        CornerRadius::same(7),
        Stroke::new(1.0, pal.border),
        StrokeKind::Inside,
    );

    let base_id = ui.scope_id().with(id_salt);
    let mut clicked_val: Option<T> = None;
    let mut cursor_x = track_rect.min.x + pad_outer;
    let inner_h = height - pad_outer * 2.0;

    for (idx, &(val, icon, label, tip)) in items.iter().enumerate() {
        let w = widths[idx];
        let seg_rect = Rect::from_min_size(
            Pos2::new(cursor_x, track_rect.min.y + pad_outer),
            Vec2::new(w, inner_h),
        );
        cursor_x += w + seg_gap;

        let resp = ui.interact(seg_rect, base_id.with(idx), Sense::click());
        let hovered = resp.hovered();
        if hovered {
            ui.set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() && val != current {
            clicked_val = Some(val);
        }
        if !tip.is_empty() {
            let _ = resp.on_hover_text(tip);
        }

        if ui.is_rect_visible(seg_rect) {
            let is_active = val == current;

            if is_active {
                p.rect_filled(
                    seg_rect.translate(Vec2::new(0.0, 0.8)),
                    CornerRadius::same(5),
                    pal.shadow_color.linear_multiply(0.5),
                );
                p.rect_filled(seg_rect, CornerRadius::same(5), pal.segment_active);
                p.rect_stroke(
                    seg_rect,
                    CornerRadius::same(5),
                    Stroke::new(1.0, pal.border.linear_multiply(0.85)),
                    StrokeKind::Inside,
                );
            } else if hovered {
                p.rect_filled(seg_rect, CornerRadius::same(5), pal.hover_fill);
            }

            let fg = if is_active || hovered {
                pal.text
            } else {
                pal.muted
            };
            let ic_col = if is_active { pal.accent } else { fg };

            let mut x = seg_rect.min.x
                + match (icon.is_some(), !label.is_empty()) {
                    (true, true) => 8.0,
                    (true, false) => (w - icon_size) * 0.5,
                    (false, true) => 9.0,
                    (false, false) => 0.0,
                };
            if let Some(ic) = icon {
                draw_icon(
                    p,
                    Pos2::new(x + icon_size * 0.5, seg_rect.center().y),
                    icon_size,
                    ic,
                    ic_col,
                );
                x += icon_size + 4.5;
            }
            if !label.is_empty() {
                p.text(
                    Pos2::new(x, seg_rect.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    font_id.clone(),
                    fg,
                );
            }
        }
    }

    clicked_val
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomAction {
    None,
    Out,
    Reset,
    In,
}

/// Sleek unified zoom capsule `[ − | 100% | + ]` with clickable percentage reset.
pub fn zoom_capsule(
    ui: &mut Ui,
    pal: &ThemePalette,
    id_salt: impl Hash + std::fmt::Debug,
    zoom_pct: f32,
    tip_minus: &str,
    tip_reset: &str,
    tip_plus: &str,
) -> ZoomAction {
    let height = 26.0;
    let btn_w = 24.0;
    let pct_label = format!("{:.0}%", zoom_pct);
    let pct_w = if pct_label.len() >= 6 {
        62.0
    } else if pct_label.len() >= 5 {
        54.0
    } else {
        46.0
    };
    let total_w = btn_w + pct_w + btn_w;

    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());
    let p = ui.painter();

    p.rect_filled(rect, CornerRadius::same(7), pal.control_bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(7),
        Stroke::new(1.0, pal.border),
        StrokeKind::Inside,
    );

    let r_minus = Rect::from_min_size(rect.min, Vec2::new(btn_w, height));
    let r_pct = Rect::from_min_size(Pos2::new(r_minus.max.x, rect.min.y), Vec2::new(pct_w, height));
    let r_plus = Rect::from_min_size(Pos2::new(r_pct.max.x, rect.min.y), Vec2::new(btn_w, height));

    let base_id = ui.scope_id().with(id_salt);
    let resp_m = ui.interact(r_minus, base_id.with("m"), Sense::click());
    let resp_c = ui.interact(r_pct, base_id.with("c"), Sense::click());
    let resp_p = ui.interact(r_plus, base_id.with("p"), Sense::click());

    if resp_m.hovered() || resp_c.hovered() || resp_p.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        if resp_m.hovered() {
            p.rect_filled(r_minus.shrink(2.0), CornerRadius::same(5), pal.hover_fill);
        }
        if resp_c.hovered() {
            p.rect_filled(r_pct.shrink(2.0), CornerRadius::same(5), pal.hover_fill);
        }
        if resp_p.hovered() {
            p.rect_filled(r_plus.shrink(2.0), CornerRadius::same(5), pal.hover_fill);
        }

        let y0 = rect.min.y + 6.0;
        let y1 = rect.max.y - 6.0;
        p.line_segment(
            [Pos2::new(r_minus.max.x, y0), Pos2::new(r_minus.max.x, y1)],
            Stroke::new(1.0, pal.divider),
        );
        p.line_segment(
            [Pos2::new(r_pct.max.x, y0), Pos2::new(r_pct.max.x, y1)],
            Stroke::new(1.0, pal.divider),
        );

        draw_icon(
            p,
            r_minus.center(),
            12.0,
            Icon::ZoomOut,
            if resp_m.hovered() { pal.text } else { pal.muted },
        );
        p.text(
            r_pct.center(),
            Align2::CENTER_CENTER,
            &pct_label,
            FontId::proportional(11.8),
            pal.text,
        );
        draw_icon(
            p,
            r_plus.center(),
            12.0,
            Icon::ZoomIn,
            if resp_p.hovered() { pal.text } else { pal.muted },
        );
    }

    let mut action = ZoomAction::None;
    if resp_m.clicked() {
        action = ZoomAction::Out;
    } else if resp_c.clicked() {
        action = ZoomAction::Reset;
    } else if resp_p.clicked() {
        action = ZoomAction::In;
    }
    if !tip_minus.is_empty() {
        let _ = resp_m.on_hover_text(tip_minus);
    }
    if !tip_reset.is_empty() {
        let _ = resp_c.on_hover_text(tip_reset);
    }
    if !tip_plus.is_empty() {
        let _ = resp_p.on_hover_text(tip_plus);
    }
    action
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabAction {
    None,
    Select,
    Close,
}

/// High-craft browser/Linear-style document tab.
/// **Strictly disjoint hit rects**: `body_rect` ends exactly where `close_rect` starts,
/// so clicking `×` ALWAYS closes this exact tab on the first click (never intercepted!).
#[allow(clippy::too_many_arguments)]
pub fn tab_item(
    ui: &mut Ui,
    pal: &ThemePalette,
    tab_id: u64,
    badge: &str,
    badge_color: Color32,
    title: &str,
    split_tag: Option<&str>,
    is_focused: bool,
    is_other_visible: bool,
    tooltip: &str,
) -> TabAction {
    let height = 28.0;
    let close_zone_w = 26.0;
    let title_font = FontId::proportional(12.2);
    let badge_font = FontId::proportional(9.8);

    let badge_galley = ui
        .painter()
        .layout_no_wrap(badge.to_owned(), badge_font.clone(), badge_color);
    let badge_pill_w = badge_galley.size().x + 8.0;

    let split_w = if split_tag.is_some() { 18.0 } else { 0.0 };

    let title_galley = ui
        .painter()
        .layout_no_wrap(title.to_owned(), title_font.clone(), pal.text);
    let max_title_w = 152.0;
    let desired_title_w = title_galley.size().x.min(max_title_w);

    let total_w = (10.0 + split_w + badge_pill_w + 6.0 + desired_title_w + 6.0 + close_zone_w)
        .clamp(112.0, 232.0);

    let (tab_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());

    // Strictly disjoint hit rectangles: body on left, close on right!
    let split_x = (tab_rect.max.x - close_zone_w).max(tab_rect.min.x + 20.0);
    let body_rect = Rect::from_min_max(tab_rect.min, Pos2::new(split_x, tab_rect.max.y));
    let close_rect = Rect::from_min_max(Pos2::new(split_x, tab_rect.min.y), tab_rect.max);

    let base_id = ui.scope_id().with(("pv_tab", tab_id));
    let body_resp = ui.interact(body_rect, base_id.with("body"), Sense::click());
    let close_resp = ui.interact(close_rect, base_id.with("close"), Sense::click());

    let tab_hovered = body_resp.hovered() || close_resp.hovered();
    if tab_hovered {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(tab_rect) {
        let p = ui.painter();
        let tab_radius = CornerRadius::same(7);

        if is_focused {
            // Subtle floating shadow + crisp elevated card tab (Linear / Arc style)
            p.rect_filled(
                tab_rect.translate(Vec2::new(0.0, 1.0)),
                tab_radius,
                pal.shadow_color.linear_multiply(0.55),
            );
            p.rect_filled(tab_rect, tab_radius, pal.tab_active_bg);
            p.rect_stroke(
                tab_rect,
                tab_radius,
                Stroke::new(1.0, pal.border),
                StrokeKind::Inside,
            );
            // Precision 2px accent bar along top edge of active tab
            let accent_bar = Rect::from_min_max(
                Pos2::new(tab_rect.min.x + 10.0, tab_rect.min.y + 0.5),
                Pos2::new(tab_rect.max.x - 10.0, tab_rect.min.y + 2.5),
            );
            p.rect_filled(accent_bar, CornerRadius::same(1), pal.accent);
        } else if is_other_visible {
            p.rect_filled(tab_rect, tab_radius, pal.surface_odd);
            p.rect_stroke(
                tab_rect,
                tab_radius,
                Stroke::new(1.0, pal.border.linear_multiply(0.85)),
                StrokeKind::Inside,
            );
        } else if tab_hovered {
            p.rect_filled(tab_rect, tab_radius, pal.tab_hover_bg);
        }

        let cy = tab_rect.center().y;
        let mut x = tab_rect.min.x + 9.0;

        if let Some(tag) = split_tag {
            let tag_rect = Rect::from_center_size(Pos2::new(x + 7.0, cy), Vec2::new(15.0, 15.0));
            p.rect_filled(tag_rect, CornerRadius::same(4), pal.active_pill_bg);
            p.text(
                tag_rect.center(),
                Align2::CENTER_CENTER,
                tag,
                FontId::proportional(9.5),
                pal.active_pill_text,
            );
            x += split_w;
        }

        let badge_rect = Rect::from_center_size(
            Pos2::new(x + badge_pill_w * 0.5, cy),
            Vec2::new(badge_pill_w, 16.0),
        );
        let badge_bg = Color32::from_rgba_unmultiplied(
            badge_color.r(),
            badge_color.g(),
            badge_color.b(),
            30,
        );
        p.rect_filled(badge_rect, CornerRadius::same(4), badge_bg);
        p.text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            badge,
            badge_font,
            badge_color,
        );
        x += badge_pill_w + 6.0;

        let title_clip = Rect::from_min_max(
            Pos2::new(x, tab_rect.min.y),
            Pos2::new((close_rect.min.x - 3.0).max(x + 8.0), tab_rect.max.y),
        );
        let title_col = if is_focused || tab_hovered || is_other_visible {
            pal.text
        } else {
            pal.muted
        };
        p.with_clip_rect(title_clip).text(
            Pos2::new(x, cy),
            Align2::LEFT_CENTER,
            title,
            title_font,
            title_col,
        );

        let close_center = Pos2::new(close_rect.center().x, cy);
        let close_hovered = close_resp.hovered();
        if close_hovered {
            p.circle_filled(close_center, 8.5, pal.close_hover_bg);
        }
        let close_col = if close_hovered {
            pal.close_hover_fg
        } else if is_focused || tab_hovered {
            pal.text.linear_multiply(0.75)
        } else {
            pal.muted.linear_multiply(0.75)
        };
        draw_icon(p, close_center, 9.5, Icon::Close, close_col);
    }

    let action = if close_resp.clicked() || close_resp.middle_clicked() || body_resp.middle_clicked()
    {
        TabAction::Close
    } else if body_resp.clicked() {
        TabAction::Select
    } else {
        TabAction::None
    };

    if !tooltip.is_empty() {
        let _ = body_resp.on_hover_text(tooltip);
    }
    let _ = close_resp.on_hover_text("关闭标签页 (Ctrl+W)");

    action
}

/// Soft-tinted inline pill badge (for empty home format tags, metadata pills, etc.).
pub fn pill_badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let font = FontId::proportional(11.2);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), fg);
    let size = Vec2::new(galley.size().x + 14.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(11), bg);
        p.text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
    }
}

/// Consistent elevated popover card frame (subtle shadow + hairline border + 10px corners).
pub fn popover_frame(pal: &ThemePalette) -> Frame {
    Frame::NONE
        .fill(pal.popup_bg)
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(10))
        .shadow(Shadow {
            offset: [0, 8],
            blur: 22,
            spread: 0,
            color: pal.shadow_color,
        })
        .inner_margin(Margin::same(12))
}

fn darken_or_lighten(c: Color32, factor: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        ((c.r() as f32) * factor).clamp(0.0, 255.0) as u8,
        ((c.g() as f32) * factor).clamp(0.0, 255.0) as u8,
        ((c.b() as f32) * factor).clamp(0.0, 255.0) as u8,
        c.a(),
    )
}
