// Unified 3-mode application theme (`Light` 明亮 / `EyeCare` 护眼 / `Dark` 夜间)
// synchronized across window chrome, Windows DWM titlebar, PDF rendering, Markdown, TXT, and TSV tables.
// Palette follows a calm editorial desktop hierarchy (layered neutral surfaces + single crisp accent).

use crate::pdf_ffi::PdfColorMode;
use egui::{Color32, Context, CornerRadius, Shadow, Stroke, Visuals};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppTheme {
    Light,
    EyeCare,
    Dark,
}

impl AppTheme {
    pub fn next(self) -> Self {
        match self {
            AppTheme::Light => AppTheme::EyeCare,
            AppTheme::EyeCare => AppTheme::Dark,
            AppTheme::Dark => AppTheme::Light,
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(self, AppTheme::Dark)
    }

    pub fn pdf_color_mode(self) -> PdfColorMode {
        match self {
            AppTheme::Light => PdfColorMode::Normal,
            AppTheme::EyeCare => PdfColorMode::Sepia,
            AppTheme::Dark => PdfColorMode::DarkInvert,
        }
    }

    pub fn palette(self) -> ThemePalette {
        match self {
            AppTheme::Light => ThemePalette {
                // Porcelain Studio: crisp pure toolbar, cool recessed tab rail, airy studio canvas.
                top_bar_bg: Color32::from_rgb(255, 255, 255),
                tab_bar_bg: Color32::from_rgb(242, 244, 248),
                tab_active_bg: Color32::from_rgb(255, 255, 255),
                tab_hover_bg: Color32::from_rgba_unmultiplied(15, 23, 42, 11),
                status_bar_bg: Color32::from_rgb(248, 249, 252),
                sidebar_bg: Color32::from_rgb(248, 249, 252),
                stage_bg: Color32::from_rgb(236, 240, 246),
                surface_even: Color32::from_rgb(255, 255, 255),
                surface_odd: Color32::from_rgb(247, 249, 252),
                header_bg: Color32::from_rgb(241, 244, 249),
                code_bg: Color32::from_rgb(243, 246, 251),
                quote_bg: Color32::from_rgb(246, 248, 252),
                popup_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 252),
                segment_track: Color32::from_rgb(240, 243, 248),
                segment_active: Color32::from_rgb(255, 255, 255),
                control_bg: Color32::from_rgb(248, 249, 252),
                hover_fill: Color32::from_rgba_unmultiplied(15, 23, 42, 13),
                active_pill_bg: Color32::from_rgba_unmultiplied(43, 95, 218, 26),
                active_pill_text: Color32::from_rgb(29, 78, 216),
                border: Color32::from_rgb(216, 223, 234),
                divider: Color32::from_rgb(226, 231, 240),
                text: Color32::from_rgb(20, 26, 36),
                muted: Color32::from_rgb(86, 101, 122),
                accent: Color32::from_rgb(43, 95, 218),
                on_accent: Color32::WHITE,
                link: Color32::from_rgb(29, 78, 216),
                selection_bg: Color32::from_rgba_unmultiplied(43, 95, 218, 56),
                pdf_sheet_bg: Color32::WHITE,
                close_hover_bg: Color32::from_rgba_unmultiplied(225, 29, 72, 24),
                close_hover_fg: Color32::from_rgb(205, 28, 65),
                shadow_color: Color32::from_rgba_unmultiplied(15, 23, 42, 24),
            },
            AppTheme::EyeCare => ThemePalette {
                // Warm Linen & Botanical Sage: paper-inspired low-blue-light reading comfort.
                top_bar_bg: Color32::from_rgb(250, 246, 237),
                tab_bar_bg: Color32::from_rgb(238, 231, 215),
                tab_active_bg: Color32::from_rgb(250, 246, 237),
                tab_hover_bg: Color32::from_rgba_unmultiplied(64, 52, 34, 14),
                status_bar_bg: Color32::from_rgb(244, 238, 224),
                sidebar_bg: Color32::from_rgb(244, 238, 224),
                stage_bg: Color32::from_rgb(231, 223, 204),
                surface_even: Color32::from_rgb(249, 244, 232),
                surface_odd: Color32::from_rgb(242, 236, 221),
                header_bg: Color32::from_rgb(235, 227, 209),
                code_bg: Color32::from_rgb(239, 232, 216),
                quote_bg: Color32::from_rgb(243, 237, 222),
                popup_bg: Color32::from_rgba_unmultiplied(251, 247, 238, 252),
                segment_track: Color32::from_rgb(235, 228, 211),
                segment_active: Color32::from_rgb(252, 248, 240),
                control_bg: Color32::from_rgb(245, 240, 227),
                hover_fill: Color32::from_rgba_unmultiplied(64, 52, 34, 15),
                active_pill_bg: Color32::from_rgba_unmultiplied(46, 125, 91, 28),
                active_pill_text: Color32::from_rgb(31, 98, 69),
                border: Color32::from_rgb(214, 204, 182),
                divider: Color32::from_rgb(219, 210, 190),
                text: Color32::from_rgb(46, 39, 30),
                muted: Color32::from_rgb(103, 94, 78),
                accent: Color32::from_rgb(46, 125, 91),
                on_accent: Color32::WHITE,
                link: Color32::from_rgb(35, 106, 76),
                selection_bg: Color32::from_rgba_unmultiplied(46, 125, 91, 56),
                pdf_sheet_bg: Color32::from_rgb(247, 241, 227),
                close_hover_bg: Color32::from_rgba_unmultiplied(196, 56, 56, 26),
                close_hover_fg: Color32::from_rgb(176, 44, 44),
                shadow_color: Color32::from_rgba_unmultiplied(54, 42, 24, 28),
            },
            AppTheme::Dark => ThemePalette {
                // Linear Obsidian Slate: quiet low-glare theater surfaces with luminous sky accent.
                top_bar_bg: Color32::from_rgb(22, 25, 31),
                tab_bar_bg: Color32::from_rgb(18, 21, 28),
                tab_active_bg: Color32::from_rgb(26, 30, 38),
                tab_hover_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 13),
                status_bar_bg: Color32::from_rgb(18, 20, 26),
                sidebar_bg: Color32::from_rgb(18, 21, 27),
                stage_bg: Color32::from_rgb(12, 14, 19),
                surface_even: Color32::from_rgb(20, 23, 29),
                surface_odd: Color32::from_rgb(25, 29, 37),
                header_bg: Color32::from_rgb(29, 33, 42),
                code_bg: Color32::from_rgb(27, 31, 40),
                quote_bg: Color32::from_rgb(24, 28, 36),
                popup_bg: Color32::from_rgba_unmultiplied(26, 30, 38, 250),
                segment_track: Color32::from_rgb(15, 18, 24),
                segment_active: Color32::from_rgb(35, 40, 51),
                control_bg: Color32::from_rgb(27, 31, 40),
                hover_fill: Color32::from_rgba_unmultiplied(255, 255, 255, 16),
                active_pill_bg: Color32::from_rgba_unmultiplied(116, 187, 255, 34),
                active_pill_text: Color32::from_rgb(125, 211, 252),
                border: Color32::from_rgb(54, 63, 79),
                divider: Color32::from_rgb(42, 48, 60),
                text: Color32::from_rgb(232, 236, 244),
                muted: Color32::from_rgb(162, 174, 193),
                accent: Color32::from_rgb(116, 187, 255),
                on_accent: Color32::from_rgb(10, 26, 42),
                link: Color32::from_rgb(104, 186, 255),
                selection_bg: Color32::from_rgba_unmultiplied(116, 187, 255, 72),
                pdf_sheet_bg: Color32::from_rgb(28, 32, 40),
                close_hover_bg: Color32::from_rgba_unmultiplied(244, 63, 94, 42),
                close_hover_fg: Color32::from_rgb(251, 113, 133),
                shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 96),
            },
        }
    }

    pub fn apply_egui_visuals(self, ctx: &Context) {
        let pal = self.palette();
        let mut visuals = match self {
            AppTheme::Dark => Visuals::dark(),
            AppTheme::Light | AppTheme::EyeCare => Visuals::light(),
        };

        visuals.window_corner_radius = CornerRadius::same(10);
        visuals.menu_corner_radius = CornerRadius::same(8);
        visuals.panel_fill = pal.stage_bg;
        visuals.window_fill = pal.popup_bg;
        visuals.window_stroke = Stroke::new(1.0, pal.border);
        visuals.window_shadow = Shadow {
            offset: [0, 8],
            blur: 20,
            spread: 0,
            color: pal.shadow_color,
        };
        visuals.popup_shadow = Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: pal.shadow_color,
        };
        visuals.faint_bg_color = pal.surface_odd;
        visuals.extreme_bg_color = match self {
            AppTheme::Dark => Color32::from_rgb(14, 16, 22),
            AppTheme::EyeCare => Color32::from_rgb(245, 239, 225),
            AppTheme::Light => Color32::from_rgb(246, 248, 252),
        };
        visuals.override_text_color = Some(pal.text);
        visuals.selection.bg_fill = pal.selection_bg;
        visuals.selection.stroke = Stroke::new(1.0, pal.accent);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal.divider);

        // Crisp subtle native-feeling input & widget defaults (never harsh egui bevels)
        visuals.widgets.noninteractive.bg_fill = pal.control_bg;
        visuals.widgets.noninteractive.weak_bg_fill = pal.control_bg;
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, pal.text);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

        visuals.widgets.inactive.bg_fill = pal.control_bg;
        visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, pal.muted);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

        visuals.widgets.hovered.bg_fill = pal.hover_fill;
        visuals.widgets.hovered.weak_bg_fill = pal.hover_fill;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, pal.border);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, pal.text);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
        visuals.widgets.hovered.expansion = 0.0;

        visuals.widgets.active.bg_fill = pal.active_pill_bg;
        visuals.widgets.active.weak_bg_fill = pal.active_pill_bg;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, pal.accent);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, pal.active_pill_text);
        visuals.widgets.active.corner_radius = CornerRadius::same(6);
        visuals.widgets.active.expansion = 0.0;

        // The OS theme arrives with the first winit frame, after app initialization.
        // Pin egui to the same style as the painted shell even when Windows disagrees.
        let target = if self.is_dark() {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        ctx.set_theme(target);
        ctx.set_visuals_of(target, visuals);

        // Always-visible, easy-to-grab desktop scrollbars across all ScrollArea panels & text views
        for egui_theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.style_mut_of(egui_theme, |style| {
                style.spacing.button_padding = egui::vec2(8.0, 4.0);
                style.spacing.item_spacing = egui::vec2(6.0, 6.0);
                style.spacing.scroll.floating = false;
                style.spacing.scroll.foreground_color = true;
                style.spacing.scroll.bar_width = 9.0;
                style.spacing.scroll.floating_width = 10.0;
                style.spacing.scroll.handle_min_length = 32.0;
                style.spacing.scroll.bar_inner_margin = 2.0;
                style.spacing.scroll.bar_outer_margin = 2.0;
                style.interaction.tooltip_delay = 0.35;
            });
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub top_bar_bg: Color32,
    pub tab_bar_bg: Color32,
    pub tab_active_bg: Color32,
    pub tab_hover_bg: Color32,
    pub status_bar_bg: Color32,
    pub sidebar_bg: Color32,
    pub stage_bg: Color32,
    pub surface_even: Color32,
    pub surface_odd: Color32,
    pub header_bg: Color32,
    pub code_bg: Color32,
    pub quote_bg: Color32,
    pub popup_bg: Color32,
    pub segment_track: Color32,
    pub segment_active: Color32,
    pub control_bg: Color32,
    pub hover_fill: Color32,
    pub active_pill_bg: Color32,
    pub active_pill_text: Color32,
    pub border: Color32,
    pub divider: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    pub link: Color32,
    pub selection_bg: Color32,
    pub pdf_sheet_bg: Color32,
    pub close_hover_bg: Color32,
    pub close_hover_fg: Color32,
    pub shadow_color: Color32,
}
