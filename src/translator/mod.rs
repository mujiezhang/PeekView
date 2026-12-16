// Built-in standalone immersive translation module for PeekView:
// - 100% independent storage (`%APPDATA%\PeekView\translator.json` + Windows Credential Manager
//   `PeekView:translator_api_key:*`), zero dependency on external apps
// - Zero-dependency native Windows WinHTTP real-time SSE streaming + LRU cache + local/TUN bypass
// - Immersive floating translation card with strictly disjoint drag grip vs clickable buttons,
//   inline quick model switcher, copy/retranslate/source/follow/pin/resize, Esc dismiss
// - Native Translation Settings modal with explicit `+ 新增接口`, provider presets, `/models`
//   auto-discovery, and live connection test

pub mod client;
pub mod config;
pub mod cred;
pub mod hotkey;

use crate::settings::{MAX_POPUP_WIDTH, MIN_POPUP_WIDTH, PeekViewSettings};
use crate::theme::{AppTheme, ThemePalette};
use crate::translator::client::{TranslateParams, TranslationCache};
use crate::translator::config::{
    TARGET_LANG_AUTO, TARGET_LANG_EN, TARGET_LANG_ZH, TranslatorConfig,
    build_chat_completions_url, is_auto_target, is_chinese_target, is_english_target,
    is_local_or_private_endpoint, make_profile_id, normalize_base_url, resolve_translation_target,
    short_host_label,
};
use crate::ui_kit::{self, Icon};
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align, Color32, Context, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin, Order, Pos2,
    Rect, RichText, ScrollArea, Sense, Stroke, Vec2,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

enum TranslatorEvent {
    StreamChunk { req_id: u64, delta: String },
    Done {
        req_id: u64,
        full_text: String,
        elapsed_ms: u64,
        from_cache: bool,
    },
    Error {
        req_id: u64,
        message: String,
        need_settings: bool,
    },
    ModelsFetched {
        base_url: String,
        models: Vec<String>,
    },
    ModelsError {
        message: String,
    },
    TestOk {
        reply: String,
        elapsed_ms: u64,
    },
    TestError {
        message: String,
    },
}

pub struct NativeTranslator {
    pub cfg: TranslatorConfig,
    cache: Arc<TranslationCache>,
    evt_tx: Sender<TranslatorEvent>,
    evt_rx: Receiver<TranslatorEvent>,

    // Active floating translation card state
    visible: bool,
    pinned: bool,
    show_source: bool,
    popup_width: f32,
    custom_pos: Option<Pos2>,
    anchor_rect: Option<Rect>,
    popup_rect: Rect,
    opened_at: Instant,

    source_text: String,
    translated_text: String,
    source_badge: String,
    active_target_lang: String,
    active_dir_badge: String,
    highlight_rects: Vec<(usize, [f32; 4])>,
    loading: bool,
    error_msg: Option<String>,
    need_settings: bool,
    status_line: String,
    model_picker_open: bool,

    active_req_id: u64,
    cancel_flag: Option<Arc<AtomicBool>>,

    // Native Settings Modal state
    settings_open: bool,
    adding_new_profile: bool,
    focus_url_input: bool,
    edit_base_url: String,
    edit_api_key: String,
    edit_show_key: bool,
    edit_model: String,
    edit_target_lang: String,
    edit_custom_lang: String,
    edit_hotkey_mode: String,
    edit_hover_para: bool,
    edit_highlight_para: bool,
    edit_models_list: Vec<String>,
    model_filter: String,
    fetching_models: bool,
    testing_conn: bool,
    modal_status: Option<(String, bool)>, // (message, is_error)

    #[cfg(test)]
    last_probe: UiTestProbe,
}

#[cfg(test)]
#[derive(Clone, Debug)]
struct UiTestProbe {
    card_rect: Rect,
    card_header_rect: Rect,
    card_left_max_x: f32,
    card_right_min_x: f32,
    card_model_btn_rect: Rect,
    card_close_btn_rect: Rect,
    card_footer_rect: Rect,
    card_resize_grip_rect: Rect,
    modal_rect: Rect,
    modal_header_rect: Rect,
    modal_close_btn_rect: Rect,
    modal_body_rect: Rect,
    modal_body_content_w: f32,
    modal_footer_rect: Rect,
    modal_test_btn_rect: Rect,
    modal_cancel_btn_rect: Rect,
    modal_save_btn_rect: Rect,
}

#[cfg(test)]
impl Default for UiTestProbe {
    fn default() -> Self {
        Self {
            card_rect: Rect::NOTHING,
            card_header_rect: Rect::NOTHING,
            card_left_max_x: 0.0,
            card_right_min_x: f32::INFINITY,
            card_model_btn_rect: Rect::NOTHING,
            card_close_btn_rect: Rect::NOTHING,
            card_footer_rect: Rect::NOTHING,
            card_resize_grip_rect: Rect::NOTHING,
            modal_rect: Rect::NOTHING,
            modal_header_rect: Rect::NOTHING,
            modal_close_btn_rect: Rect::NOTHING,
            modal_body_rect: Rect::NOTHING,
            modal_body_content_w: 0.0,
            modal_footer_rect: Rect::NOTHING,
            modal_test_btn_rect: Rect::NOTHING,
            modal_cancel_btn_rect: Rect::NOTHING,
            modal_save_btn_rect: Rect::NOTHING,
        }
    }
}

/// Responsive geometry for the floating translation card (`520×360` small windows up to `1280×840+`).
/// Inputs: viewport rect, preferred width, dragged custom pos, text anchor rect, last measured
/// card height, and whether the inline model switcher drawer is open.
/// Output: viewport-safe width/resize bounds, top-left position, drag clamp range, and scroll caps.
#[derive(Clone, Copy, Debug)]
struct CardLayout {
    width: f32,
    min_width: f32,
    max_width: f32,
    pos: Pos2,
    safe_min: Pos2,
    safe_max: Pos2,
    picker_max_height: f32,
    body_max_height: f32,
    compact: bool,
}

fn compute_card_layout(
    screen: Rect,
    preferred_width: f32,
    custom_pos: Option<Pos2>,
    anchor_rect: Option<Rect>,
    last_card_h: f32,
    model_picker_open: bool,
) -> CardLayout {
    let margin_x = if screen.width() < 600.0 { 10.0 } else { 14.0 };
    let max_width = (screen.width() - margin_x * 2.0)
        .clamp(220.0, MAX_POPUP_WIDTH)
        .min((screen.width() - 8.0).max(200.0));
    let min_width = MIN_POPUP_WIDTH.min(max_width);
    let width = preferred_width.clamp(min_width, max_width);

    let (top_inset, bottom_inset) = if screen.height() < 260.0 {
        (8.0, 8.0)
    } else if screen.height() < 460.0 {
        (42.0, 12.0)
    } else {
        (76.0, 28.0)
    };
    let top_safe = screen.min.y + top_inset;
    let bottom_safe = (screen.max.y - bottom_inset)
        .max(top_safe + 120.0)
        .min(screen.max.y - 4.0);
    let max_total_h = (bottom_safe - top_safe).clamp(140.0, 520.0);
    let compact = width < 510.0 || max_total_h < 340.0;

    // Reserve enough vertical estimate when the model drawer opens so cards near the bottom
    // nudge upward on frame 1 instead of clipping past `bottom_safe`.
    let min_est = if model_picker_open {
        260.0_f32.min(max_total_h)
    } else {
        160.0_f32.min(max_total_h)
    };
    let est_h = if last_card_h > 60.0 {
        last_card_h.max(min_est).clamp(110.0, max_total_h)
    } else {
        190.0_f32.max(min_est).min(max_total_h)
    };

    let x_min = screen.min.x + margin_x;
    let x_max = (screen.max.x - width - margin_x).max(x_min);
    let y_min = top_safe;
    let y_max = (bottom_safe - est_h).max(y_min);

    let pos = if let Some(custom) = custom_pos {
        Pos2::new(custom.x.clamp(x_min, x_max), custom.y.clamp(y_min, y_max))
    } else if let Some(anchor) = anchor_rect {
        let x = anchor.min.x.clamp(x_min, x_max);
        let space_below = bottom_safe - (anchor.max.y + 8.0);
        let space_above = (anchor.min.y - 8.0) - top_safe;
        let y = if space_below >= est_h || (space_below >= 150.0 && space_below >= space_above) {
            (anchor.max.y + 8.0).clamp(y_min, y_max)
        } else if space_above >= est_h {
            (anchor.min.y - est_h - 8.0).clamp(y_min, y_max)
        } else if space_below >= space_above {
            (anchor.max.y + 8.0).clamp(y_min, y_max)
        } else {
            (anchor.min.y - est_h - 8.0).clamp(y_min, y_max)
        };
        Pos2::new(x, y)
    } else {
        Pos2::new(x_max, (top_safe + 6.0).clamp(y_min, y_max))
    };

    let avail_h = (bottom_safe - pos.y).clamp(120.0, max_total_h);
    // Fixed card chrome: outer 2px border + 40px header + 2px dividers + body padding + 28px footer.
    let chrome_h = if compact { 96.0 } else { 104.0 };
    let (picker_max_height, body_max_height) = if model_picker_open {
        let content_h = (avail_h - chrome_h - 48.0).max(76.0);
        let picker_h = (content_h * 0.44).clamp(40.0, 176.0).min(content_h * 0.5);
        let body_h = (content_h - picker_h).clamp(36.0, 320.0);
        (picker_h, body_h)
    } else {
        let body_h = (avail_h - chrome_h).clamp(48.0, 340.0);
        (0.0, body_h)
    };

    CardLayout {
        width,
        min_width,
        max_width,
        pos,
        safe_min: Pos2::new(x_min, y_min),
        safe_max: Pos2::new(x_max, y_max),
        picker_max_height,
        body_max_height,
        compact,
    }
}

/// Responsive geometry for the Translation Settings modal (`520×360` small windows up to `1280×840+`).
/// Inputs: viewport rect and whether a status banner is active in the footer.
/// Output: clamped outer size, padding, form label strategy, and body/status scroll height caps so
/// the pinned header (close) and pinned footer (test/cancel/save) always stay reachable.
#[derive(Clone, Copy, Debug)]
struct SettingsModalLayout {
    outer_w: f32,
    #[cfg(test)]
    max_outer_h: f32,
    pad_h: i8,
    pad_v: f32,
    body_max_h: f32,
    status_max_h: f32,
    label_w: f32,
    stack_labels: bool,
    compact: bool,
}

fn compute_settings_modal_layout(screen: Rect, has_status: bool) -> SettingsModalLayout {
    let pad_x = if screen.width() < 580.0 { 12.0 } else { 24.0 };
    let pad_y = if screen.height() < 440.0 { 10.0 } else { 24.0 };

    let max_w_cap = (screen.width() - 8.0).max(200.0);
    let outer_w = (screen.width() - pad_x * 2.0)
        .clamp(280.0, 560.0)
        .min(max_w_cap);

    let max_h_cap = (screen.height() - 8.0).max(180.0);
    let max_outer_h = (screen.height() - pad_y * 2.0)
        .clamp(200.0, 680.0)
        .min(max_h_cap);

    let compact = outer_w < 510.0 || max_outer_h < 440.0;
    let stack_labels = outer_w < 430.0;
    let pad_h: i8 = if compact { 14 } else { 18 };
    let pad_v = if compact { 10.0 } else { 14.0 };
    let label_w = if compact { 62.0 } else { 68.0 };

    let header_h = if compact { 40.0 } else { 44.0 };
    let footer_btn_h = if compact { 42.0 } else { 48.0 };
    let status_max_h = if has_status {
        if compact { 32.0 } else { 44.0 }
    } else {
        0.0
    };
    let status_overhead = if has_status { status_max_h + 18.0 } else { 0.0 };
    // Outer 2px border + 2px header/footer dividers + pinned header & footer chrome.
    let fixed_h = 4.0 + header_h + footer_btn_h + status_overhead;
    let body_max_h = (max_outer_h - fixed_h - 4.0).max(80.0);

    SettingsModalLayout {
        outer_w,
        #[cfg(test)]
        max_outer_h,
        pad_h,
        pad_v,
        body_max_h,
        status_max_h,
        label_w,
        stack_labels,
        compact,
    }
}

/// Theme-matched backdrop scrim tint for the settings modal across Light / EyeCare / Dark.
fn modal_scrim_color(theme: AppTheme) -> Color32 {
    match theme {
        AppTheme::Light => Color32::from_rgba_unmultiplied(15, 23, 42, 72),
        AppTheme::EyeCare => Color32::from_rgba_unmultiplied(46, 36, 22, 78),
        AppTheme::Dark => Color32::from_rgba_unmultiplied(0, 0, 0, 142),
    }
}

/// Truncates `text` at a valid UTF-8 char boundary with trailing `…` so its rendered width
/// in `font_id` fits within `max_width`. Returns `(display_text, was_truncated)`.
fn ellipsize_to_width(
    painter: &egui::Painter,
    text: &str,
    font_id: &FontId,
    max_width: f32,
) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }
    if max_width <= 0.0 {
        return (String::new(), true);
    }
    let full_w = painter
        .layout_no_wrap(text.to_owned(), font_id.clone(), Color32::WHITE)
        .size()
        .x;
    if full_w <= max_width {
        return (text.to_owned(), false);
    }

    let boundaries: Vec<usize> = text.char_indices().map(|(idx, _)| idx).collect();
    let mut lo = 0usize;
    let mut hi = boundaries.len();
    let mut best = 0usize;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let end_byte = boundaries[mid];
        let cand = format!("{}…", &text[..end_byte]);
        let w = painter
            .layout_no_wrap(cand, font_id.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_width {
            best = mid;
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if best == 0 {
        let ell_w = painter
            .layout_no_wrap("…".to_owned(), font_id.clone(), Color32::WHITE)
            .size()
            .x;
        if ell_w <= max_width {
            ("…".to_owned(), true)
        } else {
            (String::new(), true)
        }
    } else {
        (format!("{}…", &text[..boundaries[best]]), true)
    }
}

/// Uniform `28pt`-tall hairline text input box matching `ui_kit::BUTTON_SIZE` height and focus ring.
fn draw_input_box(
    ui: &mut egui::Ui,
    pal: &ThemePalette,
    outer_w: f32,
    id_salt: &str,
    add_edit: impl FnOnce(&mut egui::Ui, egui::Id, f32) -> egui::Response,
) -> egui::Response {
    let id = ui.make_persistent_id(id_salt);
    let focused = ui.ctx().memory(|m| m.has_focus(id));
    let stroke_w = if focused { 1.5 } else { 1.0 };
    // Account for both horizontal margin (8*2) and egui Frame stroke (stroke_w*2) so outer_w is exact.
    let inner_w = (outer_w - 16.0 - stroke_w * 2.0).max(36.0);
    let inner_h = (ui_kit::BUTTON_SIZE - 8.0 - stroke_w * 2.0).max(16.0);
    Frame::NONE
        .fill(pal.control_bg)
        .stroke(Stroke::new(
            stroke_w,
            if focused { pal.accent } else { pal.border },
        ))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_min_height(inner_h);
            add_edit(ui, id, inner_w)
        })
        .inner
}

/// Wrappable saved-profile pill with strictly disjoint select vs delete (`×`) hit rects.
/// Uses `allocate_exact_size` up front so `ui.horizontal_wrapped` wraps cleanly without overflow.
fn draw_profile_chip(
    ui: &mut egui::Ui,
    pal: &ThemePalette,
    id_salt: &str,
    label: &str,
    active: bool,
    tooltip: &str,
) -> (bool, bool) {
    let height = 24.0;
    let font = FontId::proportional(11.6);
    let text_w = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), pal.text)
        .size()
        .x;
    let close_zone_w = 20.0;
    let total_w = (9.0 + text_w + 4.0 + close_zone_w).ceil();

    let (chip_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());
    let split_x = (chip_rect.max.x - close_zone_w).max(chip_rect.min.x + 16.0);
    let body_rect = Rect::from_min_max(chip_rect.min, Pos2::new(split_x, chip_rect.max.y));
    let close_rect = Rect::from_min_max(Pos2::new(split_x, chip_rect.min.y), chip_rect.max);

    let base_id = ui.scope_id().with(("pv_prof_chip", id_salt));
    let body_resp = ui.interact(body_rect, base_id.with("sel"), Sense::click());
    let close_resp = ui.interact(close_rect, base_id.with("del"), Sense::click());

    if body_resp.hovered() || close_resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(chip_rect) {
        let p = ui.painter();
        let radius = CornerRadius::same(6);
        let (fill, border, fg) = if active {
            (pal.active_pill_bg, pal.accent, pal.active_pill_text)
        } else if body_resp.hovered() {
            (pal.hover_fill, pal.border, pal.text)
        } else {
            (pal.control_bg, pal.border, pal.text)
        };
        p.rect_filled(chip_rect, radius, fill);
        p.rect_stroke(
            chip_rect,
            radius,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        p.text(
            Pos2::new(chip_rect.min.x + 9.0, chip_rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );

        let close_center = Pos2::new(close_rect.center().x - 1.0, chip_rect.center().y);
        if close_resp.hovered() {
            p.circle_filled(close_center, 7.5, pal.close_hover_bg);
        }
        let close_col = if close_resp.hovered() {
            pal.close_hover_fg
        } else {
            pal.muted
        };
        ui_kit::draw_icon(p, close_center, 8.5, Icon::Close, close_col);
    }

    ui_kit::focus_ring(ui, &body_resp, pal);
    ui_kit::focus_ring(ui, &close_resp, pal);

    let selected = body_resp.clicked();
    let deleted = close_resp.clicked();
    if !tooltip.is_empty() {
        let _ = body_resp.on_hover_text(tooltip);
    }
    let _ = close_resp.on_hover_text("删除此接口及对应凭据");

    (selected, deleted)
}

/// Responsive settings form row: crisp 2-column alignment normally, auto-stacked below 430px width.
fn draw_form_row(
    ui: &mut egui::Ui,
    pal: &ThemePalette,
    layout: &SettingsModalLayout,
    row_w: f32,
    label: &str,
    add_field: impl FnOnce(&mut egui::Ui, f32),
) {
    let row_w = row_w.floor().max(120.0);
    if layout.stack_labels {
        ui.label(RichText::new(label).size(11.6).color(pal.muted));
        ui.add_space(3.0);
        add_field(ui, row_w);
    } else {
        let col_gap = 10.0;
        let field_w = (row_w - layout.label_w - col_gap).max(120.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = col_gap;
            ui.allocate_ui_with_layout(
                Vec2::new(layout.label_w, ui_kit::BUTTON_SIZE),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(RichText::new(label).size(12.2).color(pal.text));
                },
            );
            add_field(ui, field_w);
        });
    }
}

impl NativeTranslator {
    pub fn new(settings: &PeekViewSettings) -> Self {
        let cfg = TranslatorConfig::load();
        let (evt_tx, evt_rx) = unbounded();
        Self {
            cfg,
            cache: Arc::new(TranslationCache::default()),
            evt_tx,
            evt_rx,
            visible: false,
            pinned: false,
            show_source: settings.translate_show_source,
            popup_width: settings
                .translate_popup_width
                .clamp(MIN_POPUP_WIDTH, MAX_POPUP_WIDTH),
            custom_pos: settings.translate_custom_pos.map(|p| Pos2::new(p[0], p[1])),
            anchor_rect: None,
            popup_rect: Rect::NOTHING,
            opened_at: Instant::now(),
            source_text: String::new(),
            translated_text: String::new(),
            source_badge: String::new(),
            active_target_lang: String::new(),
            active_dir_badge: String::new(),
            highlight_rects: Vec::new(),
            loading: false,
            error_msg: None,
            need_settings: false,
            status_line: String::new(),
            model_picker_open: false,
            active_req_id: 0,
            cancel_flag: None,
            settings_open: false,
            adding_new_profile: false,
            focus_url_input: false,
            edit_base_url: String::new(),
            edit_api_key: String::new(),
            edit_show_key: false,
            edit_model: String::new(),
            edit_target_lang: TARGET_LANG_AUTO.to_string(),
            edit_custom_lang: String::new(),
            edit_hotkey_mode: "ctrl_tap".to_string(),
            edit_hover_para: true,
            edit_highlight_para: true,
            edit_models_list: Vec::new(),
            model_filter: String::new(),
            fetching_models: false,
            testing_conn: false,
            modal_status: None,
            #[cfg(test)]
            last_probe: UiTestProbe::default(),
        }
    }

    pub fn is_popup_visible(&self) -> bool {
        self.visible
    }

    pub fn is_settings_open(&self) -> bool {
        self.settings_open
    }

    pub fn hotkey_is_ctrl_tap(&self) -> bool {
        self.cfg.hotkey_mode == "ctrl_tap"
    }

    pub fn ctrl_tap_max_ms(&self) -> u64 {
        self.cfg.ctrl_tap_max_ms
    }

    pub fn hover_paragraph_enabled(&self) -> bool {
        self.cfg.enable_hover_paragraph
    }

    pub fn active_pdf_highlights(&self) -> &[(usize, [f32; 4])] {
        if self.visible && self.cfg.highlight_paragraph {
            &self.highlight_rects
        } else {
            &[]
        }
    }

    pub fn cancel_active(&mut self) {
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn close_popup(&mut self) {
        self.cancel_active();
        self.visible = false;
        self.loading = false;
        self.model_picker_open = false;
        self.highlight_rects.clear();
        self.popup_rect = Rect::NOTHING;
    }

    pub fn close_settings(&mut self) {
        self.settings_open = false;
        self.adding_new_profile = false;
        self.modal_status = None;
    }

    pub fn open_settings(&mut self) {
        self.cfg = TranslatorConfig::load();
        self.adding_new_profile = self.cfg.api_profiles.is_empty();
        self.focus_url_input = self.adding_new_profile;
        self.edit_base_url = if self.adding_new_profile && self.cfg.base_url == "https://api.openai.com/v1" {
            self.cfg.base_url.clone()
        } else {
            self.cfg.normalized_base_url()
        };
        self.edit_api_key = cred::resolve_api_key_for_url(&self.edit_base_url, &self.cfg.base_url);
        self.edit_show_key = false;
        self.edit_model = self.cfg.model.clone();
        if is_auto_target(&self.cfg.target_language) {
            self.edit_target_lang = TARGET_LANG_AUTO.to_string();
            self.edit_custom_lang.clear();
        } else if is_chinese_target(&self.cfg.target_language) {
            self.edit_target_lang = TARGET_LANG_ZH.to_string();
            self.edit_custom_lang.clear();
        } else if is_english_target(&self.cfg.target_language) {
            self.edit_target_lang = TARGET_LANG_EN.to_string();
            self.edit_custom_lang.clear();
        } else {
            self.edit_target_lang = "custom".to_string();
            self.edit_custom_lang = self.cfg.target_language.clone();
        }
        self.edit_hotkey_mode = self.cfg.hotkey_mode.clone();
        self.edit_hover_para = self.cfg.enable_hover_paragraph;
        self.edit_highlight_para = self.cfg.highlight_paragraph;
        self.edit_models_list = self
            .cfg
            .api_profiles
            .iter()
            .find(|p| p.id == make_profile_id(&self.edit_base_url))
            .map(|p| p.models.clone())
            .unwrap_or_default();
        self.model_filter.clear();
        self.modal_status = None;
        self.settings_open = true;
        self.model_picker_open = false;
    }

    fn begin_new_profile(&mut self) {
        self.adding_new_profile = true;
        self.focus_url_input = true;
        self.edit_base_url.clear();
        self.edit_api_key.clear();
        self.edit_model.clear();
        self.edit_models_list.clear();
        self.model_filter.clear();
        self.modal_status = Some(("填写接口信息后点击「保存并添加」".to_string(), false));
    }

    /// Start translating `text` (selection or hovered paragraph) with real-time streaming.
    pub fn start_translate(
        &mut self,
        text: String,
        badge: String,
        anchor_rect: Option<Rect>,
        highlight_rects: Vec<(usize, [f32; 4])>,
        use_cache: bool,
        ctx: &Context,
    ) {
        self.start_translate_with_target(
            text,
            badge,
            anchor_rect,
            highlight_rects,
            None,
            use_cache,
            ctx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_translate_with_target(
        &mut self,
        text: String,
        badge: String,
        anchor_rect: Option<Rect>,
        highlight_rects: Vec<(usize, [f32; 4])>,
        target_override: Option<String>,
        use_cache: bool,
        ctx: &Context,
    ) {
        let cleaned = text.trim().to_string();
        if cleaned.is_empty() {
            return;
        }
        if !self.settings_open {
            self.cfg = TranslatorConfig::load();
        }

        self.cancel_active();
        self.active_req_id = self.active_req_id.wrapping_add(1);
        let req_id = self.active_req_id;

        self.visible = true;
        self.opened_at = Instant::now();
        self.source_text = cleaned.clone();
        self.translated_text.clear();
        self.source_badge = badge;
        self.anchor_rect = anchor_rect;
        self.highlight_rects = highlight_rects;
        self.error_msg = None;
        self.need_settings = false;
        self.model_picker_open = false;

        let base_url = self.cfg.normalized_base_url();
        let model = self.cfg.model.trim().to_string();
        let (target_lang, dir_badge) = match target_override {
            Some(explicit) if !explicit.trim().is_empty() => {
                resolve_translation_target(&explicit, &cleaned)
            }
            _ => resolve_translation_target(&self.cfg.target_language, &cleaned),
        };
        self.active_target_lang = target_lang.clone();
        self.active_dir_badge = dir_badge;
        let api_key = cred::resolve_api_key_for_url(&base_url, &self.cfg.base_url);
        let is_local = is_local_or_private_endpoint(&base_url);

        if api_key.is_empty() && !is_local {
            self.loading = false;
            self.error_msg = Some("尚未配置 API Key，请先在翻译设置中添加接口与密钥。".to_string());
            self.need_settings = true;
            self.status_line = "需要配置 API".to_string();
            ctx.request_repaint();
            return;
        }

        let endpoint = build_chat_completions_url(&base_url);
        if use_cache {
            if let Some(cached) = self.cache.get(&endpoint, &model, &target_lang, &cleaned) {
                self.loading = false;
                self.translated_text = cached;
                self.status_line = "缓存 · Esc 关闭".to_string();
                ctx.request_repaint();
                return;
            }
        }

        self.loading = true;
        self.status_line = "正在翻译…".to_string();

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(Arc::clone(&cancel));

        let tx = self.evt_tx.clone();
        let cache = Arc::clone(&self.cache);
        let ctx_clone = ctx.clone();
        let timeout_ms = (self.cfg.timeout_seconds * 1000.0).clamp(5_000.0, 180_000.0) as i32;
        let stream = self.cfg.stream;

        std::thread::Builder::new()
            .name("peekview-translate".to_string())
            .spawn(move || {
                let t0 = Instant::now();
                let params = TranslateParams {
                    text: cleaned.clone(),
                    base_url,
                    api_key,
                    model: model.clone(),
                    target_language: target_lang.clone(),
                    timeout_ms,
                    stream,
                };
                let res = client::translate_streaming(&params, &cancel, |delta| {
                    if !cancel.load(Ordering::Relaxed) {
                        let _ = tx.send(TranslatorEvent::StreamChunk {
                            req_id,
                            delta: delta.to_string(),
                        });
                        ctx_clone.request_repaint();
                    }
                });
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                match res {
                    Ok(full) => {
                        cache.put(&endpoint, &model, &target_lang, &cleaned, full.clone());
                        let _ = tx.send(TranslatorEvent::Done {
                            req_id,
                            full_text: full,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                            from_cache: false,
                        });
                    }
                    Err(msg) => {
                        let need_cfg = msg.contains("API Key")
                            || msg.contains("未授权")
                            || msg.contains("401");
                        let _ = tx.send(TranslatorEvent::Error {
                            req_id,
                            message: msg,
                            need_settings: need_cfg,
                        });
                    }
                }
                ctx_clone.request_repaint();
            })
            .ok();

        ctx.request_repaint();
    }

    fn switch_model_and_retranslate(&mut self, base_url: &str, model: &str, ctx: &Context) {
        let norm = normalize_base_url(base_url);
        let m = model.trim().to_string();
        if norm.is_empty() || m.is_empty() {
            return;
        }
        self.cfg.base_url = norm.clone();
        self.cfg.model = m.clone();
        self.cfg.upsert_profile(&norm, &m, Vec::new());
        self.cfg.record_recent_model(&norm, &m);
        let _ = self.cfg.save();

        let key = cred::resolve_api_key_for_url(&norm, &norm);
        if !key.is_empty() {
            let _ = cred::save_api_key(&key, cred::DEFAULT_TARGET_NAME);
        }

        self.model_picker_open = false;
        if self.visible && !self.source_text.is_empty() {
            let text = self.source_text.clone();
            let badge = self.source_badge.clone();
            let anchor = self.anchor_rect;
            let hl = self.highlight_rects.clone();
            let override_t = if self.active_target_lang.is_empty() {
                None
            } else {
                Some(self.active_target_lang.clone())
            };
            self.start_translate_with_target(text, badge, anchor, hl, override_t, true, ctx);
        }
    }

    fn trigger_fetch_models(&mut self, ctx: &Context) {
        let url = normalize_base_url(&self.edit_base_url);
        if url.is_empty() {
            self.modal_status = Some(("请先填写 Base URL".to_string(), true));
            return;
        }
        let key = self.edit_api_key.trim().to_string();
        self.fetching_models = true;
        self.modal_status = Some(("正在从 /models 获取可用模型…".to_string(), false));
        let tx = self.evt_tx.clone();
        let ctx_c = ctx.clone();
        std::thread::Builder::new()
            .name("peekview-fetch-models".to_string())
            .spawn(move || {
                match client::fetch_models(&url, &key) {
                    Ok(models) => {
                        let _ = tx.send(TranslatorEvent::ModelsFetched {
                            base_url: url,
                            models,
                        });
                    }
                    Err(message) => {
                        let _ = tx.send(TranslatorEvent::ModelsError { message });
                    }
                }
                ctx_c.request_repaint();
            })
            .ok();
    }

    fn trigger_test_connection(&mut self, ctx: &Context) {
        let url = normalize_base_url(&self.edit_base_url);
        let key = self.edit_api_key.trim().to_string();
        let model = self.edit_model.trim().to_string();
        if url.is_empty() || model.is_empty() {
            self.modal_status = Some(("请先填写 Base URL 与模型名称".to_string(), true));
            return;
        }
        self.testing_conn = true;
        self.modal_status = Some(("正在发送测试请求…".to_string(), false));
        let tx = self.evt_tx.clone();
        let ctx_c = ctx.clone();
        std::thread::Builder::new()
            .name("peekview-test-conn".to_string())
            .spawn(move || {
                let t0 = Instant::now();
                match client::test_connection(&url, &key, &model) {
                    Ok(reply) => {
                        let _ = tx.send(TranslatorEvent::TestOk {
                            reply,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                        });
                    }
                    Err(message) => {
                        let _ = tx.send(TranslatorEvent::TestError { message });
                    }
                }
                ctx_c.request_repaint();
            })
            .ok();
    }

    pub fn poll(&mut self, ctx: &Context) -> bool {
        let mut active = false;
        while let Ok(ev) = self.evt_rx.try_recv() {
            active = true;
            match ev {
                TranslatorEvent::StreamChunk { req_id, delta } => {
                    if req_id == self.active_req_id {
                        self.translated_text.push_str(&delta);
                    }
                }
                TranslatorEvent::Done {
                    req_id,
                    full_text,
                    elapsed_ms,
                    from_cache,
                } => {
                    if req_id == self.active_req_id {
                        self.loading = false;
                        self.translated_text = full_text;
                        self.status_line = if from_cache || elapsed_ms < 40 {
                            "缓存 · Esc 关闭".to_string()
                        } else {
                            format!("{:.1}s · Esc 关闭", elapsed_ms as f64 / 1000.0)
                        };
                    }
                }
                TranslatorEvent::Error {
                    req_id,
                    message,
                    need_settings,
                } => {
                    if req_id == self.active_req_id {
                        self.loading = false;
                        self.error_msg = Some(message);
                        self.need_settings = need_settings;
                        self.status_line = "翻译失败".to_string();
                    }
                }
                TranslatorEvent::ModelsFetched { base_url, models } => {
                    self.fetching_models = false;
                    let count = models.len();
                    if normalize_base_url(&self.edit_base_url).eq_ignore_ascii_case(&base_url) {
                        if self.edit_model.trim().is_empty() {
                            if let Some(first) = models.first() {
                                self.edit_model = first.clone();
                            }
                        }
                        self.edit_models_list = models;
                    }
                    self.modal_status = Some((
                        if count > 0 {
                            format!("已获取 {count} 个可用模型")
                        } else {
                            "接口未返回模型列表，请手动填写模型名称".to_string()
                        },
                        count == 0,
                    ));
                }
                TranslatorEvent::ModelsError { message } => {
                    self.fetching_models = false;
                    self.modal_status = Some((message, true));
                }
                TranslatorEvent::TestOk { reply, elapsed_ms } => {
                    self.testing_conn = false;
                    let short: String = reply.chars().take(28).collect();
                    self.modal_status = Some((
                        format!("连接成功 ({:.1}s)：{short}", elapsed_ms as f64 / 1000.0),
                        false,
                    ));
                }
                TranslatorEvent::TestError { message } => {
                    self.testing_conn = false;
                    self.modal_status = Some((message, true));
                }
            }
        }
        if active {
            ctx.request_repaint();
        }
        self.loading || self.fetching_models || self.testing_conn
    }

    pub fn draw_ui(
        &mut self,
        ctx: &Context,
        theme: AppTheme,
        settings: &mut PeekViewSettings,
    ) -> Option<String> {
        let mut toast: Option<String> = None;

        if self.visible {
            toast = self.draw_translation_card(ctx, theme, settings);
        }
        if self.settings_open {
            if let Some(t) = self.draw_settings_modal(ctx, theme) {
                toast = Some(t);
            }
        }
        toast
    }

    fn draw_translation_card(
        &mut self,
        ctx: &Context,
        theme: AppTheme,
        settings: &mut PeekViewSettings,
    ) -> Option<String> {
        let pal = theme.palette();
        let screen = ctx.content_rect();
        let layout = compute_card_layout(
            screen,
            self.popup_width,
            self.custom_pos,
            self.anchor_rect,
            self.popup_rect.height(),
            self.model_picker_open,
        );
        let card_w = layout.width;
        // Account for popover_frame's 1px stroke + 1px inner_margin on both sides (4px total).
        let content_w = (card_w - 4.0).max(200.0);

        let mut want_close = false;
        let mut want_retranslate = false;
        let mut want_flip_dir = false;
        let mut want_copy = false;
        let mut want_open_settings = false;
        let mut want_reset_pos = false;
        let mut drag_delta = Vec2::ZERO;
        let mut drag_stopped = false;
        let mut switch_to: Option<(String, String)> = None;
        let mut toast: Option<String> = None;

        #[cfg(test)]
        let (
            mut probe_header_rect,
            mut probe_left_max_x,
            mut probe_right_min_x,
            mut probe_model_btn_rect,
            mut probe_close_btn_rect,
            mut probe_footer_rect,
            mut probe_resize_grip_rect,
        ) = (
            Rect::NOTHING,
            0.0_f32,
            f32::INFINITY,
            Rect::NOTHING,
            Rect::NOTHING,
            Rect::NOTHING,
            Rect::NOTHING,
        );

        let area_resp = egui::Area::new(egui::Id::NULL.with("peekview_translate_card"))
            .order(Order::Foreground)
            .fixed_pos(layout.pos)
            .constrain_to(screen)
            .show(ctx, |ui| {
                ui_kit::popover_frame(&pal)
                    .inner_margin(Margin::same(1))
                    .show(ui, |ui| {
                        ui.set_width(content_w);
                        ui.set_max_width(content_w);
                        ui.spacing_mut().item_spacing.y = 0.0;

                        // Compute pixel-exact header budgets before laying out so left controls
                        // and right action buttons never collide even at 520×360 or with long IDs.
                        let header_inner_w = (content_w - 20.0).max(160.0);
                        let left_gap = if layout.compact { 4.0 } else { 5.0 };
                        let right_gap = if layout.compact { 2.0 } else { 3.0 };
                        let close_size = 24.0;
                        let grip_w = 14.0;

                        let orig_w = ui_kit::button_width(ui, false, Some("原文"));
                        let follow_w = ui_kit::button_width(ui, false, Some("跟随"));
                        let base_right_w =
                            close_size + ui_kit::BUTTON_SIZE * 4.0 + orig_w + right_gap * 5.0;
                        let right_w_with_follow = base_right_w + follow_w + right_gap;
                        let follow_in_header = self.custom_pos.is_some()
                            && (header_inner_w - right_w_with_follow - 8.0) >= 132.0;
                        let follow_in_footer = self.custom_pos.is_some() && !follow_in_header;
                        let right_w = if follow_in_header {
                            right_w_with_follow
                        } else {
                            base_right_w
                        };
                        let left_budget = (header_inner_w - right_w - 8.0).max(76.0);

                        let dir_label = if self.active_dir_badge.is_empty() {
                            "中↔英"
                        } else {
                            self.active_dir_badge.as_str()
                        };
                        let dir_w = ui_kit::outlined_button_width(ui, false, dir_label);

                        let badge_font = FontId::proportional(11.2);
                        let (badge_disp, badge_trunc) = ellipsize_to_width(
                            ui.painter(),
                            &self.source_badge,
                            &badge_font,
                            56.0,
                        );
                        let badge_pill_w = if badge_disp.is_empty() {
                            0.0
                        } else {
                            ui.painter()
                                .layout_no_wrap(
                                    badge_disp.clone(),
                                    badge_font,
                                    pal.active_pill_text,
                                )
                                .size()
                                .x
                                + 14.0
                        };
                        let show_badge_in_header = !badge_disp.is_empty()
                            && (left_budget
                                - grip_w
                                - left_gap
                                - dir_w
                                - left_gap
                                - badge_pill_w
                                - left_gap)
                                >= 88.0;

                        let used_left = grip_w
                            + left_gap
                            + dir_w
                            + left_gap
                            + if show_badge_in_header {
                                badge_pill_w + left_gap
                            } else {
                                0.0
                            };
                        let model_budget = (left_budget - used_left).max(52.0);
                        let model_raw = if self.cfg.model.trim().is_empty() {
                            "选择模型"
                        } else {
                            self.cfg.model.trim()
                        };
                        let (model_display, _) = ellipsize_to_width(
                            ui.painter(),
                            model_raw,
                            &FontId::proportional(11.8),
                            (model_budget - 31.0).max(20.0),
                        );

                        // 1. Sleek header bar with strictly disjoint drag grip & clickable buttons.
                        let header_frame = Frame::NONE
                            .fill(pal.surface_odd)
                            .corner_radius(CornerRadius {
                                nw: 9,
                                ne: 9,
                                sw: 0,
                                se: 0,
                            })
                            .inner_margin(Margin::symmetric(10, 6));

                        let header_resp = header_frame
                            .show(ui, |ui| {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(header_inner_w, ui_kit::BUTTON_SIZE),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = left_gap;

                                        // Dedicated left 6-dot drag grip handle
                                        let (grip_r, grip_resp) = ui.allocate_exact_size(
                                            Vec2::new(grip_w, ui_kit::BUTTON_SIZE),
                                            Sense::drag(),
                                        );
                                        if grip_resp.dragged() {
                                            ui.set_cursor_icon(CursorIcon::Grabbing);
                                            drag_delta += grip_resp.drag_delta();
                                        } else if grip_resp.hovered() {
                                            ui.set_cursor_icon(CursorIcon::Grab);
                                        }
                                        if grip_resp.drag_stopped() {
                                            drag_stopped = true;
                                        }
                                        ui_kit::draw_icon(
                                            ui.painter(),
                                            grip_r.center(),
                                            13.0,
                                            Icon::Grip,
                                            if grip_resp.hovered() || grip_resp.dragged() {
                                                pal.text
                                            } else {
                                                pal.muted
                                            },
                                        );
                                        let _ = grip_resp.on_hover_text("拖动移动译文卡片");

                                        // Source badge pill (moves to footer on tight widths)
                                        if show_badge_in_header {
                                            let badge_resp = ui
                                                .scope(|ui| {
                                                    ui_kit::pill_badge(
                                                        ui,
                                                        &badge_disp,
                                                        pal.active_pill_text,
                                                        pal.active_pill_bg,
                                                    );
                                                })
                                                .response;
                                            let badge_drag = ui.interact(
                                                badge_resp.rect,
                                                egui::Id::NULL.with("pv_trans_badge_drag"),
                                                Sense::drag(),
                                            );
                                            if badge_drag.dragged() {
                                                ui.set_cursor_icon(CursorIcon::Grabbing);
                                                drag_delta += badge_drag.drag_delta();
                                            } else if badge_drag.hovered() {
                                                ui.set_cursor_icon(CursorIcon::Grab);
                                            }
                                            if badge_drag.drag_stopped() {
                                                drag_stopped = true;
                                            }
                                            if badge_trunc {
                                                let _ = badge_drag.on_hover_text(format!(
                                                    "{}\n按住拖动可移动卡片",
                                                    self.source_badge
                                                ));
                                            }
                                        }

                                        // One-click bidirectional language flip pill (`英→中` / `中→英`)
                                        let next_dir_desc =
                                            if is_english_target(&self.active_target_lang) {
                                                "简体中文"
                                            } else {
                                                "English"
                                            };
                                        let dir_tip = format!(
                                            "当前：{dir_label}（目标：{})\n点击切换为「{next_dir_desc}」并重新翻译",
                                            if self.active_target_lang.is_empty() {
                                                "自动"
                                            } else {
                                                self.active_target_lang.as_str()
                                            }
                                        );
                                        if ui_kit::outlined_button(
                                            ui,
                                            &pal,
                                            None,
                                            dir_label,
                                            false,
                                            &dir_tip,
                                        )
                                        .clicked()
                                        {
                                            want_flip_dir = true;
                                        }

                                        // Clickable quick model switcher pill (ellipsized to budget)
                                        let model_tip = if self.cfg.model.trim().is_empty() {
                                            "点击选择或新增大模型接口".to_string()
                                        } else {
                                            format!("当前模型：{}\n点击切换模型", self.cfg.model)
                                        };
                                        let model_btn = ui_kit::dropdown_button(
                                            ui,
                                            &pal,
                                            &model_display,
                                            self.model_picker_open,
                                            &model_tip,
                                        );
                                        #[cfg(test)]
                                        {
                                            probe_model_btn_rect = model_btn.rect;
                                            probe_left_max_x = model_btn.rect.max.x;
                                        }
                                        if model_btn.clicked() {
                                            self.model_picker_open = !self.model_picker_open;
                                        }

                                        // Right-aligned action buttons
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = right_gap;

                                            let close_btn = ui_kit::close_circle_button(
                                                ui,
                                                &pal,
                                                close_size,
                                                "关闭译文窗 (Esc)",
                                            );
                                            #[cfg(test)]
                                            {
                                                probe_close_btn_rect = close_btn.rect;
                                                probe_right_min_x =
                                                    probe_right_min_x.min(close_btn.rect.min.x);
                                            }
                                            if close_btn.clicked() {
                                                want_close = true;
                                            }

                                            let settings_btn = ui_kit::icon_button(
                                                ui,
                                                &pal,
                                                Icon::Settings,
                                                false,
                                                "翻译设置",
                                            );
                                            if settings_btn.clicked() {
                                                want_open_settings = true;
                                            }

                                            if ui_kit::icon_button(
                                                ui,
                                                &pal,
                                                Icon::Pin,
                                                self.pinned,
                                                if self.pinned {
                                                    "已固定（点击取消固定）"
                                                } else {
                                                    "固定窗口（点击外部不关闭）"
                                                },
                                            )
                                            .clicked()
                                            {
                                                self.pinned = !self.pinned;
                                            }

                                            if follow_in_header
                                                && ui_kit::tool_button(
                                                    ui,
                                                    &pal,
                                                    None,
                                                    Some("跟随"),
                                                    false,
                                                    false,
                                                    "恢复自动跟随原文位置",
                                                )
                                                .clicked()
                                            {
                                                want_reset_pos = true;
                                            }

                                            if ui_kit::icon_button(
                                                ui,
                                                &pal,
                                                Icon::Copy,
                                                false,
                                                if self.translated_text.is_empty() {
                                                    "暂无译文可复制"
                                                } else {
                                                    "复制译文"
                                                },
                                            )
                                            .clicked()
                                            {
                                                want_copy = true;
                                            }

                                            if ui_kit::icon_button(
                                                ui,
                                                &pal,
                                                Icon::Refresh,
                                                false,
                                                "重新翻译（跳过缓存）",
                                            )
                                            .clicked()
                                            {
                                                want_retranslate = true;
                                            }

                                            let orig_btn = ui_kit::tool_button(
                                                ui,
                                                &pal,
                                                None,
                                                Some("原文"),
                                                self.show_source,
                                                false,
                                                "显示或隐藏原文",
                                            );
                                            #[cfg(test)]
                                            {
                                                probe_right_min_x =
                                                    probe_right_min_x.min(orig_btn.rect.min.x);
                                            }
                                            if orig_btn.clicked() {
                                                self.show_source = !self.show_source;
                                                settings.translate_show_source = self.show_source;
                                                settings.save();
                                            }

                                            // Remaining blank gap between left & right acts as drag bar
                                            let rem_w = ui.available_width();
                                            if rem_w > 6.0 {
                                                let (_, mid_drag) = ui.allocate_exact_size(
                                                    Vec2::new(rem_w, ui_kit::BUTTON_SIZE),
                                                    Sense::drag(),
                                                );
                                                if mid_drag.dragged() {
                                                    ui.set_cursor_icon(CursorIcon::Grabbing);
                                                    drag_delta += mid_drag.drag_delta();
                                                } else if mid_drag.hovered() {
                                                    ui.set_cursor_icon(CursorIcon::Grab);
                                                }
                                                if mid_drag.drag_stopped() {
                                                    drag_stopped = true;
                                                }
                                            }
                                        });
                                    },
                                );
                            })
                            .response;
                        #[cfg(test)]
                        {
                            probe_header_rect = header_resp.rect;
                        }
                        let _ = header_resp;

                        // Full-width hairline header divider
                        let (div_r, _) =
                            ui.allocate_exact_size(Vec2::new(content_w, 1.0), Sense::hover());
                        ui.painter().line_segment(
                            [
                                Pos2::new(div_r.min.x, div_r.center().y),
                                Pos2::new(div_r.max.x, div_r.center().y),
                            ],
                            Stroke::new(1.0, pal.divider),
                        );

                        // 2. Inline Quick Model Switcher Drawer (when toggled)
                        if self.model_picker_open {
                            Frame::NONE
                                .fill(pal.surface_odd)
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("切换模型")
                                                .size(11.5)
                                                .color(pal.muted),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui_kit::tool_button(
                                                ui,
                                                &pal,
                                                Some(Icon::Plus),
                                                Some("新增接口"),
                                                false,
                                                false,
                                                "添加新的大模型 URL 与 API Key",
                                            )
                                            .clicked()
                                            {
                                                want_open_settings = true;
                                            }
                                        });
                                    });
                                    let candidates = self.cfg.quick_model_candidates();
                                    if candidates.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(
                                                    "暂无已保存模型，可点击右上角「新增接口」添加",
                                                )
                                                .size(11.8)
                                                .color(pal.muted),
                                            )
                                            .wrap(),
                                        );
                                    } else {
                                        let picker_w = (content_w - 20.0).max(140.0);
                                        ScrollArea::vertical()
                                            .id_salt("pv_quick_model_scroll")
                                            .max_width(picker_w)
                                            .max_height(layout.picker_max_height)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                let list_w = ui.available_width().min(picker_w);
                                                ui.set_max_width(list_w);
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                let host_font = FontId::proportional(10.8);
                                                let model_font = FontId::proportional(12.0);
                                                for cand in &candidates {
                                                    let is_cur = cand
                                                        .base_url
                                                        .eq_ignore_ascii_case(
                                                            &self.cfg.normalized_base_url(),
                                                        )
                                                        && cand.model == self.cfg.model;
                                                    let row_w =
                                                        ui.available_width().floor().max(120.0);
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        Vec2::new(row_w, 26.0),
                                                        Sense::click(),
                                                    );
                                                    if resp.hovered() {
                                                        ui.set_cursor_icon(CursorIcon::PointingHand);
                                                    }
                                                    let host = short_host_label(&cand.base_url);
                                                    let host_max_w =
                                                        (row_w * 0.36).clamp(52.0, 148.0);
                                                    let (host_disp, _) = ellipsize_to_width(
                                                        ui.painter(),
                                                        &host,
                                                        &host_font,
                                                        host_max_w,
                                                    );
                                                    let host_w = ui
                                                        .painter()
                                                        .layout_no_wrap(
                                                            host_disp.clone(),
                                                            host_font.clone(),
                                                            pal.muted,
                                                        )
                                                        .size()
                                                        .x;
                                                    let model_max_w =
                                                        (row_w - 24.0 - host_w - 18.0).max(40.0);
                                                    let (model_disp, _) = ellipsize_to_width(
                                                        ui.painter(),
                                                        &cand.model,
                                                        &model_font,
                                                        model_max_w,
                                                    );

                                                    let p = ui.painter();
                                                    if is_cur {
                                                        p.rect_filled(
                                                            r,
                                                            CornerRadius::same(6),
                                                            pal.active_pill_bg,
                                                        );
                                                    } else if resp.hovered() {
                                                        p.rect_filled(
                                                            r,
                                                            CornerRadius::same(6),
                                                            pal.hover_fill,
                                                        );
                                                    }
                                                    if is_cur {
                                                        ui_kit::draw_icon(
                                                            p,
                                                            Pos2::new(r.min.x + 13.0, r.center().y),
                                                            11.5,
                                                            Icon::Check,
                                                            pal.accent,
                                                        );
                                                    }
                                                    let model_clip = Rect::from_min_max(
                                                        Pos2::new(r.min.x + 24.0, r.min.y),
                                                        Pos2::new(
                                                            (r.max.x - host_w - 14.0)
                                                                .max(r.min.x + 32.0),
                                                            r.max.y,
                                                        ),
                                                    );
                                                    p.with_clip_rect(model_clip).text(
                                                        Pos2::new(r.min.x + 24.0, r.center().y),
                                                        egui::Align2::LEFT_CENTER,
                                                        &model_disp,
                                                        model_font.clone(),
                                                        if is_cur {
                                                            pal.active_pill_text
                                                        } else {
                                                            pal.text
                                                        },
                                                    );
                                                    let host_clip = Rect::from_min_max(
                                                        Pos2::new(
                                                            (r.max.x - host_w - 10.0)
                                                                .max(model_clip.max.x + 2.0),
                                                            r.min.y,
                                                        ),
                                                        Pos2::new(r.max.x - 6.0, r.max.y),
                                                    );
                                                    p.with_clip_rect(host_clip).text(
                                                        Pos2::new(r.max.x - 8.0, r.center().y),
                                                        egui::Align2::RIGHT_CENTER,
                                                        &host_disp,
                                                        host_font.clone(),
                                                        pal.muted,
                                                    );
                                                    let clicked = resp.clicked();
                                                    let _ = resp.on_hover_text(format!(
                                                        "{}\n{}",
                                                        cand.model, cand.base_url
                                                    ));
                                                    if clicked {
                                                        switch_to = Some((
                                                            cand.base_url.clone(),
                                                            cand.model.clone(),
                                                        ));
                                                    }
                                                }
                                            });
                                    }
                                });
                            let (div_r, _) =
                                ui.allocate_exact_size(Vec2::new(content_w, 1.0), Sense::hover());
                            ui.painter().line_segment(
                                [
                                    Pos2::new(div_r.min.x, div_r.center().y),
                                    Pos2::new(div_r.max.x, div_r.center().y),
                                ],
                                Stroke::new(1.0, pal.divider),
                            );
                        }

                        // 3. Scrollable body content (optional source + streaming translation)
                        let body_pad_x: i8 = if layout.compact { 12 } else { 14 };
                        let body_pad_y: i8 = if layout.compact { 8 } else { 10 };
                        ScrollArea::vertical()
                            .id_salt("pv_trans_body_scroll")
                            .max_width(content_w)
                            .max_height(layout.body_max_height)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                let scroll_w = ui.available_width().min(content_w);
                                ui.set_max_width(scroll_w);
                                Frame::NONE
                                    .inner_margin(Margin::symmetric(body_pad_x, body_pad_y))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        let body_inner_w = (scroll_w - body_pad_x as f32 * 2.0)
                                            .floor()
                                            .max(120.0);
                                        ui.set_width(body_inner_w);
                                        ui.set_max_width(body_inner_w);

                                        if self.show_source {
                                            Frame::NONE
                                                .fill(pal.quote_bg)
                                                .stroke(Stroke::new(1.0, pal.divider))
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(10, 7))
                                                .show(ui, |ui| {
                                                    let box_inner_w =
                                                        (body_inner_w - 22.0).max(80.0);
                                                    ui.set_width(box_inner_w);
                                                    ui.set_max_width(box_inner_w);
                                                    ui.label(
                                                        RichText::new("原文")
                                                            .size(10.5)
                                                            .color(pal.muted),
                                                    );
                                                    ui.add_space(2.0);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&self.source_text)
                                                                .size(12.0)
                                                                .color(pal.muted),
                                                        )
                                                        .wrap()
                                                        .selectable(true),
                                                    );
                                                });
                                            ui.add_space(8.0);
                                        }

                                        if let Some(err) = &self.error_msg {
                                            Frame::NONE
                                                .fill(pal.close_hover_bg)
                                                .stroke(Stroke::new(
                                                    1.0,
                                                    pal.close_hover_fg.linear_multiply(0.45),
                                                ))
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(10, 8))
                                                .show(ui, |ui| {
                                                    let err_inner_w =
                                                        (body_inner_w - 22.0).max(80.0);
                                                    ui.set_width(err_inner_w);
                                                    ui.set_max_width(err_inner_w);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(err)
                                                                .size(12.6)
                                                                .color(pal.close_hover_fg),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                            if self.need_settings {
                                                ui.add_space(8.0);
                                                if ui_kit::tool_button(
                                                    ui,
                                                    &pal,
                                                    Some(Icon::Settings),
                                                    Some("打开翻译设置"),
                                                    false,
                                                    true,
                                                    "添加大模型接口地址与 API Key",
                                                )
                                                .clicked()
                                                {
                                                    want_open_settings = true;
                                                }
                                            }
                                        } else if self.translated_text.is_empty() && self.loading {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 7.0;
                                                ui.add(
                                                    egui::Spinner::new()
                                                        .size(13.0)
                                                        .color(pal.accent),
                                                );
                                                ui.label(
                                                    RichText::new("正在翻译…")
                                                        .size(13.0)
                                                        .color(pal.muted),
                                                );
                                            });
                                        } else {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&self.translated_text)
                                                        .size(13.6)
                                                        .color(pal.text),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        }
                                    });
                            });

                        // 4. Crisp footer bar with status + optional narrow-mode follow + resize grip
                        let (div_r, _) =
                            ui.allocate_exact_size(Vec2::new(content_w, 1.0), Sense::hover());
                        ui.painter().line_segment(
                            [
                                Pos2::new(div_r.min.x, div_r.center().y),
                                Pos2::new(div_r.max.x, div_r.center().y),
                            ],
                            Stroke::new(1.0, pal.divider),
                        );

                        let footer_resp = Frame::NONE
                            .fill(pal.surface_odd)
                            .corner_radius(CornerRadius {
                                nw: 0,
                                ne: 0,
                                sw: 9,
                                se: 9,
                            })
                            .inner_margin(Margin::symmetric(12, 5))
                            .show(ui, |ui| {
                                let footer_inner_w = (content_w - 24.0).max(120.0);
                                let row_h = if follow_in_footer {
                                    ui_kit::BUTTON_SIZE
                                } else {
                                    18.0
                                };
                                ui.allocate_ui_with_layout(
                                    Vec2::new(footer_inner_w, row_h),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        let status_full = if !show_badge_in_header
                                            && !self.source_badge.is_empty()
                                        {
                                            if self.status_line.is_empty() {
                                                self.source_badge.clone()
                                            } else {
                                                format!(
                                                    "{} · {}",
                                                    self.source_badge, self.status_line
                                                )
                                            }
                                        } else {
                                            self.status_line.clone()
                                        };
                                        let right_reserve = 26.0
                                            + if follow_in_footer {
                                                follow_w + 8.0
                                            } else {
                                                0.0
                                            };
                                        let status_font = FontId::proportional(11.0);
                                        let (status_disp, status_trunc) = ellipsize_to_width(
                                            ui.painter(),
                                            &status_full,
                                            &status_font,
                                            (footer_inner_w - right_reserve).max(40.0),
                                        );
                                        let status_lbl = ui.label(
                                            RichText::new(&status_disp)
                                                .size(11.0)
                                                .color(pal.muted),
                                        );
                                        if status_trunc {
                                            let _ = status_lbl.on_hover_text(&status_full);
                                        }

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let (grip_r, grip_resp) = ui.allocate_exact_size(
                                                Vec2::new(18.0, 16.0),
                                                Sense::drag(),
                                            );
                                            #[cfg(test)]
                                            {
                                                probe_resize_grip_rect = grip_r;
                                            }
                                            let grip_active =
                                                grip_resp.hovered() || grip_resp.dragged();
                                            if grip_active {
                                                ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
                                            }
                                            let p = ui.painter();
                                            let st = Stroke::new(
                                                1.25,
                                                if grip_active {
                                                    pal.text
                                                } else {
                                                    pal.muted.linear_multiply(0.68)
                                                },
                                            );
                                            p.line_segment(
                                                [
                                                    Pos2::new(
                                                        grip_r.max.x - 2.0,
                                                        grip_r.max.y - 10.0,
                                                    ),
                                                    Pos2::new(
                                                        grip_r.max.x - 10.0,
                                                        grip_r.max.y - 2.0,
                                                    ),
                                                ],
                                                st,
                                            );
                                            p.line_segment(
                                                [
                                                    Pos2::new(
                                                        grip_r.max.x - 2.0,
                                                        grip_r.max.y - 5.5,
                                                    ),
                                                    Pos2::new(
                                                        grip_r.max.x - 5.5,
                                                        grip_r.max.y - 2.0,
                                                    ),
                                                ],
                                                st,
                                            );
                                            if grip_resp.dragged() {
                                                self.popup_width = (layout.width
                                                    + grip_resp.drag_delta().x)
                                                    .clamp(layout.min_width, layout.max_width);
                                            }
                                            if grip_resp.drag_stopped() {
                                                settings.translate_popup_width = self.popup_width;
                                                settings.save();
                                            }
                                            let _ = grip_resp.on_hover_text("拖动调整卡片宽度");

                                            if follow_in_footer
                                                && ui_kit::tool_button(
                                                    ui,
                                                    &pal,
                                                    None,
                                                    Some("跟随"),
                                                    false,
                                                    false,
                                                    "恢复自动跟随原文位置",
                                                )
                                                .clicked()
                                            {
                                                want_reset_pos = true;
                                            }
                                        });
                                    },
                                );
                            })
                            .response;
                        #[cfg(test)]
                        {
                            probe_footer_rect = footer_resp.rect;
                        }
                        let _ = footer_resp;
                    });
            });

        self.popup_rect = area_resp.response.rect;
        #[cfg(test)]
        {
            self.last_probe.card_rect = self.popup_rect;
            self.last_probe.card_header_rect = probe_header_rect;
            self.last_probe.card_left_max_x = probe_left_max_x;
            self.last_probe.card_right_min_x = probe_right_min_x;
            self.last_probe.card_model_btn_rect = probe_model_btn_rect;
            self.last_probe.card_close_btn_rect = probe_close_btn_rect;
            self.last_probe.card_footer_rect = probe_footer_rect;
            self.last_probe.card_resize_grip_rect = probe_resize_grip_rect;
        }

        if drag_delta != Vec2::ZERO {
            let cur = self.custom_pos.unwrap_or(layout.pos);
            let next = cur + drag_delta;
            self.custom_pos = Some(Pos2::new(
                next.x.clamp(layout.safe_min.x, layout.safe_max.x),
                next.y.clamp(layout.safe_min.y, layout.safe_max.y),
            ));
        }
        if drag_stopped {
            if let Some(p) = self.custom_pos {
                settings.translate_custom_pos = Some([p.x, p.y]);
                settings.save();
            }
        }

        // Click outside when unpinned smoothly closes the translation card (with small grace window)
        if !self.pinned
            && !self.settings_open
            && !want_open_settings
            && self.opened_at.elapsed().as_millis() > 220
            && ctx.input(|i| i.pointer.primary_pressed())
        {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !self.popup_rect.contains(pos) {
                    want_close = true;
                }
            }
        }

        if let Some((u, m)) = switch_to {
            self.switch_model_and_retranslate(&u, &m, ctx);
        } else if want_close {
            self.close_popup();
        } else if want_flip_dir {
            let next_target = if is_english_target(&self.active_target_lang) {
                TARGET_LANG_ZH.to_string()
            } else {
                TARGET_LANG_EN.to_string()
            };
            let text = self.source_text.clone();
            let badge = self.source_badge.clone();
            let anchor = self.anchor_rect;
            let hl = self.highlight_rects.clone();
            self.start_translate_with_target(text, badge, anchor, hl, Some(next_target), true, ctx);
        } else if want_retranslate {
            let text = self.source_text.clone();
            let badge = self.source_badge.clone();
            let anchor = self.anchor_rect;
            let hl = self.highlight_rects.clone();
            let override_t = if self.active_target_lang.is_empty() {
                None
            } else {
                Some(self.active_target_lang.clone())
            };
            self.start_translate_with_target(text, badge, anchor, hl, override_t, false, ctx);
        }
        if want_copy && !self.translated_text.is_empty() {
            let txt = self.translated_text.clone();
            let ok = arboard::Clipboard::new()
                .and_then(|mut cb| cb.set_text(txt.clone()))
                .is_ok();
            if !ok {
                ctx.copy_text(txt);
            }
            toast = Some("已复制译文到剪贴板".to_string());
        }
        if want_reset_pos {
            self.custom_pos = None;
            settings.translate_custom_pos = None;
            settings.save();
            toast = Some("已恢复译文窗自动跟随原文".to_string());
        }
        if want_open_settings {
            self.open_settings();
        }

        toast
    }

    fn draw_settings_modal(&mut self, ctx: &Context, theme: AppTheme) -> Option<String> {
        let pal = theme.palette();
        let mut toast: Option<String> = None;
        let mut want_close = false;
        let mut want_save = false;
        let mut want_fetch = false;
        let mut want_test = false;
        let mut want_new_profile = false;
        let mut apply_preset: Option<(&str, &str)> = None;
        let mut select_profile: Option<String> = None;
        let mut delete_profile: Option<String> = None;

        // Theme-matched backdrop scrim (absorbs drags too so nothing bleeds through)
        let screen = ctx.content_rect();
        let layout = compute_settings_modal_layout(screen, self.modal_status.is_some());
        // Account for popover_frame's 1px stroke + 1px inner_margin on both sides (4px total).
        let inner_w = (layout.outer_w - 4.0).max(200.0);

        egui::Area::new(egui::Id::NULL.with("pv_trans_settings_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
                ui.painter()
                    .rect_filled(screen, 0.0, modal_scrim_color(theme));
                if resp.clicked() {
                    want_close = true;
                }
            });

        #[cfg(test)]
        let (
            mut probe_header_rect,
            mut probe_close_btn_rect,
            mut probe_body_rect,
            mut probe_body_content_w,
            mut probe_footer_rect,
            mut probe_test_btn_rect,
            mut probe_cancel_btn_rect,
            mut probe_save_btn_rect,
        ) = (
            Rect::NOTHING,
            Rect::NOTHING,
            Rect::NOTHING,
            0.0_f32,
            Rect::NOTHING,
            Rect::NOTHING,
            Rect::NOTHING,
            Rect::NOTHING,
        );

        let modal_area = egui::Area::new(egui::Id::NULL.with("pv_trans_settings_modal"))
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .constrain_to(screen)
            .show(ctx, |ui| {
                ui_kit::popover_frame(&pal)
                    .inner_margin(Margin::same(1))
                    .show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 0.0;

                        // 1. Pinned Header (always visible & close button always reachable)
                        let header_pad_y: i8 = if layout.compact { 6 } else { 8 };
                        let header_resp = Frame::NONE
                            .fill(pal.surface_odd)
                            .corner_radius(CornerRadius {
                                nw: 9,
                                ne: 9,
                                sw: 0,
                                se: 0,
                            })
                            .inner_margin(Margin::symmetric(layout.pad_h, header_pad_y))
                            .show(ui, |ui| {
                                let row_w = (inner_w - layout.pad_h as f32 * 2.0).max(160.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(row_w, ui_kit::BUTTON_SIZE),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        ui.label(
                                            RichText::new("翻译设置")
                                                .size(14.5)
                                                .strong()
                                                .color(pal.text),
                                        );
                                        if self.adding_new_profile {
                                            ui_kit::pill_badge(
                                                ui,
                                                "新增",
                                                pal.active_pill_text,
                                                pal.active_pill_bg,
                                            );
                                        }
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            let close_btn = ui_kit::close_circle_button(
                                                ui,
                                                &pal,
                                                24.0,
                                                "关闭 (Esc)",
                                            );
                                            #[cfg(test)]
                                            {
                                                probe_close_btn_rect = close_btn.rect;
                                            }
                                            if close_btn.clicked() {
                                                want_close = true;
                                            }
                                        });
                                    },
                                );
                            })
                            .response;
                        #[cfg(test)]
                        {
                            probe_header_rect = header_resp.rect;
                        }
                        let _ = header_resp;

                        let (div_r, _) =
                            ui.allocate_exact_size(Vec2::new(inner_w, 1.0), Sense::hover());
                        ui.painter().line_segment(
                            [
                                Pos2::new(div_r.min.x, div_r.center().y),
                                Pos2::new(div_r.max.x, div_r.center().y),
                            ],
                            Stroke::new(1.0, pal.divider),
                        );

                        // 2. Scrollable Middle Form Body (auto-shrinks on large windows, scrolls on 520×360)
                        let body_scroll = ScrollArea::vertical()
                            .id_salt("pv_trans_settings_body_scroll")
                            .max_width(inner_w)
                            .max_height(layout.body_max_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                let scroll_w = ui.available_width().min(inner_w);
                                ui.set_max_width(scroll_w);
                                Frame::NONE
                                    .inner_margin(Margin::symmetric(layout.pad_h, 0))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                                        let body_w = (scroll_w - layout.pad_h as f32 * 2.0)
                                            .floor()
                                            .max(160.0);
                                        ui.set_width(body_w);
                                        ui.set_max_width(body_w);

                                        ui.add_space(layout.pad_v);

                                        // Saved profiles header + `+ 新增接口`
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("接口配置")
                                                    .size(12.2)
                                                    .strong()
                                                    .color(pal.text),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui_kit::outlined_button(
                                                        ui,
                                                        &pal,
                                                        Some(Icon::Plus),
                                                        "新增接口",
                                                        self.adding_new_profile,
                                                        "清空表单以添加新的接口与 API Key",
                                                    )
                                                    .clicked()
                                                    {
                                                        want_new_profile = true;
                                                    }
                                                },
                                            );
                                        });

                                        if !self.cfg.api_profiles.is_empty() {
                                            let chip_font = FontId::proportional(11.6);
                                            let chip_max_w = (body_w - 48.0).clamp(72.0, 180.0);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                                                for prof in &self.cfg.api_profiles {
                                                    let active = !self.adding_new_profile
                                                        && make_profile_id(&self.edit_base_url)
                                                            == prof.id;
                                                    let raw_lbl = short_host_label(&prof.base_url);
                                                    let (lbl, _) = ellipsize_to_width(
                                                        ui.painter(),
                                                        &raw_lbl,
                                                        &chip_font,
                                                        chip_max_w,
                                                    );
                                                    let tip = format!(
                                                        "{}\n模型：{}",
                                                        prof.base_url, prof.model
                                                    );
                                                    let (sel, del) = draw_profile_chip(
                                                        ui, &pal, &prof.id, &lbl, active, &tip,
                                                    );
                                                    if sel {
                                                        select_profile = Some(prof.id.clone());
                                                    }
                                                    if del {
                                                        delete_profile = Some(prof.id.clone());
                                                    }
                                                }
                                            });
                                        }

                                        // Quick 1-click provider presets when adding a new endpoint
                                        if self.adding_new_profile {
                                            let cur_norm = normalize_base_url(&self.edit_base_url);
                                            Frame::NONE
                                                .fill(pal.surface_odd)
                                                .stroke(Stroke::new(
                                                    1.0,
                                                    pal.border.linear_multiply(0.85),
                                                ))
                                                .corner_radius(CornerRadius::same(7))
                                                .inner_margin(Margin::symmetric(10, 7))
                                                .show(ui, |ui| {
                                                    let preset_w = (body_w - 22.0).max(120.0);
                                                    ui.set_width(preset_w);
                                                    ui.set_max_width(preset_w);
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            Vec2::new(5.0, 4.0);
                                                        ui.label(
                                                            RichText::new("模板")
                                                                .size(11.5)
                                                                .color(pal.muted),
                                                        );
                                                        for (name, url, default_model, tip) in [
                                                            (
                                                                "OpenAI",
                                                                "https://api.openai.com/v1",
                                                                "gpt-4o-mini",
                                                                "https://api.openai.com/v1",
                                                            ),
                                                            (
                                                                "DeepSeek",
                                                                "https://api.deepseek.com/v1",
                                                                "deepseek-chat",
                                                                "https://api.deepseek.com/v1",
                                                            ),
                                                            (
                                                                "DashScope",
                                                                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                                                                "qwen-plus",
                                                                "阿里云 DashScope\nhttps://dashscope.aliyuncs.com/compatible-mode/v1",
                                                            ),
                                                            (
                                                                "Ollama",
                                                                "http://127.0.0.1:11434/v1",
                                                                "",
                                                                "本机 Ollama\nhttp://127.0.0.1:11434/v1",
                                                            ),
                                                            (
                                                                "LM Studio",
                                                                "http://127.0.0.1:1234/v1",
                                                                "",
                                                                "本机 LM Studio\nhttp://127.0.0.1:1234/v1",
                                                            ),
                                                        ] {
                                                            let is_sel =
                                                                cur_norm.eq_ignore_ascii_case(url);
                                                            if ui_kit::tool_button(
                                                                ui,
                                                                &pal,
                                                                None,
                                                                Some(name),
                                                                is_sel,
                                                                false,
                                                                tip,
                                                            )
                                                            .clicked()
                                                            {
                                                                apply_preset =
                                                                    Some((url, default_model));
                                                            }
                                                        }
                                                    });
                                                });
                                        }

                                        // Responsive form rows with pixel-aligned right edges
                                        draw_form_row(ui, &pal, &layout, body_w, "Base URL", |ui, fw| {
                                            let url_te = draw_input_box(
                                                ui,
                                                &pal,
                                                fw,
                                                "pv_trans_url_input",
                                                |ui, id, iw| {
                                                    ui.add_sized(
                                                        [iw, 18.0],
                                                        egui::TextEdit::singleline(
                                                            &mut self.edit_base_url,
                                                        )
                                                        .id(id)
                                                        .desired_width(iw)
                                                        .frame(Frame::NONE)
                                                        .hint_text("https://api.openai.com/v1"),
                                                    )
                                                },
                                            );
                                            if self.focus_url_input {
                                                url_te.request_focus();
                                                self.focus_url_input = false;
                                            }
                                        });

                                        draw_form_row(ui, &pal, &layout, body_w, "API Key", |ui, fw| {
                                            let toggle_lbl =
                                                if self.edit_show_key { "隐藏" } else { "显示" };
                                            let btn_w = ui_kit::outlined_button_width(ui, false, toggle_lbl);
                                            let gap = 6.0;
                                            let input_w = (fw - btn_w - gap).max(90.0);
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = gap;
                                                draw_input_box(
                                                    ui,
                                                    &pal,
                                                    input_w,
                                                    "pv_trans_key_input",
                                                    |ui, id, iw| {
                                                        ui.add_sized(
                                                            [iw, 18.0],
                                                            egui::TextEdit::singleline(
                                                                &mut self.edit_api_key,
                                                            )
                                                            .id(id)
                                                            .desired_width(iw)
                                                            .frame(Frame::NONE)
                                                            .password(!self.edit_show_key)
                                                            .hint_text(
                                                                "本机接口可留空（加密存于系统凭据）",
                                                            ),
                                                        )
                                                    },
                                                );
                                                if ui_kit::outlined_button(
                                                    ui,
                                                    &pal,
                                                    None,
                                                    toggle_lbl,
                                                    self.edit_show_key,
                                                    "切换明文显示",
                                                )
                                                .clicked()
                                                {
                                                    self.edit_show_key = !self.edit_show_key;
                                                }
                                            });
                                        });

                                        draw_form_row(ui, &pal, &layout, body_w, "模型名称", |ui, fw| {
                                            let fetch_lbl = if self.fetching_models {
                                                "获取中…"
                                            } else {
                                                "获取模型"
                                            };
                                            let btn_w = ui_kit::outlined_button_width(ui, true, fetch_lbl);
                                            let gap = 6.0;
                                            let input_w = (fw - btn_w - gap).max(90.0);
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = gap;
                                                draw_input_box(
                                                    ui,
                                                    &pal,
                                                    input_w,
                                                    "pv_trans_model_input",
                                                    |ui, id, iw| {
                                                        ui.add_sized(
                                                            [iw, 18.0],
                                                            egui::TextEdit::singleline(
                                                                &mut self.edit_model,
                                                            )
                                                            .id(id)
                                                            .desired_width(iw)
                                                            .frame(Frame::NONE)
                                                            .hint_text("输入或拉取模型名"),
                                                        )
                                                    },
                                                );
                                                if ui_kit::outlined_button(
                                                    ui,
                                                    &pal,
                                                    Some(Icon::Refresh),
                                                    fetch_lbl,
                                                    false,
                                                    "从 /models 拉取可用模型",
                                                )
                                                .clicked()
                                                    && !self.fetching_models
                                                {
                                                    want_fetch = true;
                                                }
                                            });
                                        });

                                        // Selectable model chips right below model input when available
                                        if !self.edit_models_list.is_empty() {
                                            Frame::NONE
                                                .fill(pal.surface_odd)
                                                .stroke(Stroke::new(1.0, pal.border))
                                                .corner_radius(CornerRadius::same(7))
                                                .inner_margin(Margin::same(8))
                                                .show(ui, |ui| {
                                                    let box_w = (body_w - 18.0).max(120.0);
                                                    ui.set_width(box_w);
                                                    ui.set_max_width(box_w);
                                                    ui.horizontal(|ui| {
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "可用模型 ({})",
                                                                self.edit_models_list.len()
                                                            ))
                                                            .size(11.4)
                                                            .color(pal.muted),
                                                        );
                                                        if self.edit_models_list.len() > 6 {
                                                            let filter_w =
                                                                (box_w - 110.0).clamp(92.0, 180.0);
                                                            ui.with_layout(
                                                                Layout::right_to_left(
                                                                    Align::Center,
                                                                ),
                                                                |ui| {
                                                                    draw_input_box(
                                                                        ui,
                                                                        &pal,
                                                                        filter_w,
                                                                        "pv_trans_model_filter",
                                                                        |ui, id, iw| {
                                                                            ui.add_sized(
                                                                                [iw, 18.0],
                                                                                egui::TextEdit::singleline(
                                                                                    &mut self.model_filter,
                                                                                )
                                                                                .id(id)
                                                                                .desired_width(iw)
                                                                                .frame(Frame::NONE)
                                                                                .hint_text("筛选模型…"),
                                                                            )
                                                                        },
                                                                    );
                                                                },
                                                            );
                                                        }
                                                    });
                                                    ui.add_space(4.0);
                                                    let flt = self
                                                        .model_filter
                                                        .trim()
                                                        .to_ascii_lowercase();
                                                    let chip_font = FontId::proportional(12.8);
                                                    let chip_max_text_w =
                                                        (box_w - 40.0).clamp(72.0, 260.0);
                                                    let mut shown = 0usize;
                                                    ScrollArea::vertical()
                                                        .id_salt("pv_settings_models_scroll")
                                                        .max_width(box_w)
                                                        .max_height(if layout.compact {
                                                            88.0
                                                        } else {
                                                            116.0
                                                        })
                                                        .auto_shrink([false, true])
                                                        .show(ui, |ui| {
                                                            let chips_w = ui
                                                                .available_width()
                                                                .min(box_w)
                                                                .floor()
                                                                .max(100.0);
                                                            ui.set_width(chips_w);
                                                            ui.set_max_width(chips_w);
                                                            ui.horizontal_wrapped(|ui| {
                                                                ui.spacing_mut().item_spacing =
                                                                    Vec2::new(5.0, 5.0);
                                                                for m in &self.edit_models_list {
                                                                    if !flt.is_empty()
                                                                        && !m
                                                                            .to_ascii_lowercase()
                                                                            .contains(&flt)
                                                                    {
                                                                        continue;
                                                                    }
                                                                    shown += 1;
                                                                    let sel =
                                                                        self.edit_model == *m;
                                                                    let (disp, trunc) =
                                                                        ellipsize_to_width(
                                                                            ui.painter(),
                                                                            m,
                                                                            &chip_font,
                                                                            chip_max_text_w,
                                                                        );
                                                                    let tip = if trunc {
                                                                        m.as_str()
                                                                    } else {
                                                                        ""
                                                                    };
                                                                    if ui_kit::tool_button(
                                                                        ui,
                                                                        &pal,
                                                                        None,
                                                                        Some(&disp),
                                                                        sel,
                                                                        false,
                                                                        tip,
                                                                    )
                                                                    .clicked()
                                                                    {
                                                                        self.edit_model =
                                                                            m.clone();
                                                                    }
                                                                }
                                                            });
                                                            if shown == 0 {
                                                                ui.label(
                                                                    RichText::new("无匹配模型")
                                                                        .size(11.6)
                                                                        .color(pal.muted),
                                                                );
                                                            }
                                                        });
                                                });
                                        }

                                        draw_form_row(ui, &pal, &layout, body_w, "翻译方向", |ui, fw| {
                                            let seg_labels = ["自动", "中文", "英文", "其他"];
                                            let seg_w = ui_kit::segments_width(ui, false, &seg_labels);
                                            let inline_custom = self.edit_target_lang == "custom"
                                                && (fw - seg_w - 8.0) >= 92.0;

                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 6.0;
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 8.0;
                                                    if let Some(next_lang) =
                                                        ui_kit::segmented_control(
                                                            ui,
                                                            &pal,
                                                            "trans_target_lang_seg",
                                                            self.edit_target_lang.as_str(),
                                                            &[
                                                                (
                                                                    TARGET_LANG_AUTO,
                                                                    None,
                                                                    "自动",
                                                                    "自动检测：外文译中文，中文译英文",
                                                                ),
                                                                (
                                                                    TARGET_LANG_ZH,
                                                                    None,
                                                                    "中文",
                                                                    "始终翻译为简体中文",
                                                                ),
                                                                (
                                                                    TARGET_LANG_EN,
                                                                    None,
                                                                    "英文",
                                                                    "始终翻译为学术英文",
                                                                ),
                                                                (
                                                                    "custom",
                                                                    None,
                                                                    "其他",
                                                                    "自定义目标语言（如 日本語、Français）",
                                                                ),
                                                            ],
                                                        )
                                                    {
                                                        self.edit_target_lang =
                                                            next_lang.to_string();
                                                    }
                                                    if inline_custom {
                                                        draw_input_box(
                                                            ui,
                                                            &pal,
                                                            (fw - seg_w - 8.0).max(92.0),
                                                            "pv_trans_custom_lang_input",
                                                            |ui, id, iw| {
                                                                ui.add_sized(
                                                                    [iw, 18.0],
                                                                    egui::TextEdit::singleline(
                                                                        &mut self.edit_custom_lang,
                                                                    )
                                                                    .id(id)
                                                                    .desired_width(iw)
                                                                    .frame(Frame::NONE)
                                                                    .hint_text("如 日本語"),
                                                                )
                                                            },
                                                        );
                                                    }
                                                });
                                                if self.edit_target_lang == "custom"
                                                    && !inline_custom
                                                {
                                                    draw_input_box(
                                                        ui,
                                                        &pal,
                                                        fw,
                                                        "pv_trans_custom_lang_input",
                                                        |ui, id, iw| {
                                                            ui.add_sized(
                                                                [iw, 18.0],
                                                                egui::TextEdit::singleline(
                                                                    &mut self.edit_custom_lang,
                                                                )
                                                                .id(id)
                                                                .desired_width(iw)
                                                                .frame(Frame::NONE)
                                                                .hint_text("输入目标语言，如 日本語"),
                                                            )
                                                        },
                                                    );
                                                }
                                            });
                                        });

                                        draw_form_row(ui, &pal, &layout, body_w, "触发热键", |ui, _fw| {
                                            if let Some(next_mode) = ui_kit::segmented_control(
                                                ui,
                                                &pal,
                                                "trans_hotkey_seg",
                                                self.edit_hotkey_mode.as_str(),
                                                &[
                                                    (
                                                        "ctrl_tap",
                                                        None,
                                                        "单按 Ctrl",
                                                        "按下并松开 Ctrl 即翻译（不影响 Ctrl+C / Ctrl+滚轮）",
                                                    ),
                                                    (
                                                        "combo",
                                                        None,
                                                        "Ctrl+Alt+T",
                                                        "仅通过 Ctrl+Alt+T 组合键触发翻译",
                                                    ),
                                                ],
                                            ) {
                                                self.edit_hotkey_mode = next_mode.to_string();
                                            }
                                        });

                                        ui.add_space(2.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(14.0, 6.0);
                                            ui.checkbox(
                                                &mut self.edit_hover_para,
                                                RichText::new("悬停翻译段落")
                                                    .size(12.0)
                                                    .color(pal.text),
                                            )
                                            .on_hover_text("无选区时按热键翻译鼠标所在文档段落");
                                            ui.checkbox(
                                                &mut self.edit_highlight_para,
                                                RichText::new("高亮原文段落")
                                                    .size(12.0)
                                                    .color(pal.text),
                                            )
                                            .on_hover_text("在文档中高亮正在翻译的段落");
                                        });

                                        ui.add_space(layout.pad_v);
                                    });
                            });
                        #[cfg(test)]
                        {
                            probe_body_rect = body_scroll.inner_rect;
                            probe_body_content_w = body_scroll.content_size.x;
                        }
                        let _ = body_scroll;

                        // 3. Pinned Footer (status strip + always-reachable Test / Cancel / Save)
                        let (div_r, _) =
                            ui.allocate_exact_size(Vec2::new(inner_w, 1.0), Sense::hover());
                        ui.painter().line_segment(
                            [
                                Pos2::new(div_r.min.x, div_r.center().y),
                                Pos2::new(div_r.max.x, div_r.center().y),
                            ],
                            Stroke::new(1.0, pal.divider),
                        );

                        let footer_pad_y: i8 = if layout.compact { 7 } else { 10 };
                        let footer_resp = Frame::NONE
                            .fill(pal.surface_odd)
                            .corner_radius(CornerRadius {
                                nw: 0,
                                ne: 0,
                                sw: 9,
                                se: 9,
                            })
                            .inner_margin(Margin::symmetric(layout.pad_h, footer_pad_y))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 7.0);
                                let footer_w = (inner_w - layout.pad_h as f32 * 2.0).max(160.0);
                                ui.set_min_width(footer_w);

                                if let Some((msg, is_err)) = &self.modal_status {
                                    let (bg, border, fg) = if *is_err {
                                        (
                                            pal.close_hover_bg,
                                            pal.close_hover_fg.linear_multiply(0.45),
                                            pal.close_hover_fg,
                                        )
                                    } else {
                                        (
                                            pal.active_pill_bg,
                                            pal.accent.linear_multiply(0.35),
                                            pal.active_pill_text,
                                        )
                                    };
                                    Frame::NONE
                                        .fill(bg)
                                        .stroke(Stroke::new(1.0, border))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(Margin::symmetric(9, 5))
                                        .show(ui, |ui| {
                                            let status_w = (footer_w - 20.0).max(100.0);
                                            ui.set_width(status_w);
                                            ui.set_max_width(status_w);
                                            ScrollArea::vertical()
                                                .id_salt("pv_trans_modal_status_scroll")
                                                .max_width(status_w)
                                                .max_height(layout.status_max_h)
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    let inner_sw = ui
                                                        .available_width()
                                                        .min(status_w)
                                                        .floor()
                                                        .max(80.0);
                                                    ui.set_width(inner_sw);
                                                    ui.set_max_width(inner_sw);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(msg).size(11.6).color(fg),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                        });
                                }

                                ui.allocate_ui_with_layout(
                                    Vec2::new(footer_w, ui_kit::BUTTON_SIZE),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        let test_btn = ui_kit::outlined_button(
                                            ui,
                                            &pal,
                                            None,
                                            if self.testing_conn {
                                                "测试中…"
                                            } else {
                                                "测试连接"
                                            },
                                            false,
                                            "发送简短测试请求验证接口可用性",
                                        );
                                        #[cfg(test)]
                                        {
                                            probe_test_btn_rect = test_btn.rect;
                                        }
                                        if test_btn.clicked() && !self.testing_conn {
                                            want_test = true;
                                        }

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            let save_btn = ui_kit::tool_button(
                                                ui,
                                                &pal,
                                                None,
                                                Some(if self.adding_new_profile {
                                                    "保存并添加"
                                                } else {
                                                    "保存"
                                                }),
                                                false,
                                                true,
                                                "保存翻译配置与系统凭据",
                                            );
                                            #[cfg(test)]
                                            {
                                                probe_save_btn_rect = save_btn.rect;
                                            }
                                            if save_btn.clicked() {
                                                want_save = true;
                                            }
                                            let cancel_btn = ui_kit::outlined_button(
                                                ui,
                                                &pal,
                                                None,
                                                "取消",
                                                false,
                                                "",
                                            );
                                            #[cfg(test)]
                                            {
                                                probe_cancel_btn_rect = cancel_btn.rect;
                                            }
                                            if cancel_btn.clicked() {
                                                want_close = true;
                                            }
                                        });
                                    },
                                );
                            })
                            .response;
                        #[cfg(test)]
                        {
                            probe_footer_rect = footer_resp.rect;
                        }
                        let _ = footer_resp;
                    });
            });

        #[cfg(test)]
        {
            self.last_probe.modal_rect = modal_area.response.rect;
            self.last_probe.modal_header_rect = probe_header_rect;
            self.last_probe.modal_close_btn_rect = probe_close_btn_rect;
            self.last_probe.modal_body_rect = probe_body_rect;
            self.last_probe.modal_body_content_w = probe_body_content_w;
            self.last_probe.modal_footer_rect = probe_footer_rect;
            self.last_probe.modal_test_btn_rect = probe_test_btn_rect;
            self.last_probe.modal_cancel_btn_rect = probe_cancel_btn_rect;
            self.last_probe.modal_save_btn_rect = probe_save_btn_rect;
        }
        let _ = modal_area;

        if want_new_profile {
            self.begin_new_profile();
        }
        if let Some((preset_url, preset_model)) = apply_preset {
            self.edit_base_url = preset_url.to_string();
            if !preset_model.is_empty() {
                self.edit_model = preset_model.to_string();
            }
            let preset_pid = make_profile_id(preset_url);
            self.edit_models_list = self
                .cfg
                .api_profiles
                .iter()
                .find(|p| p.id == preset_pid)
                .map(|p| p.models.clone())
                .unwrap_or_default();
            self.model_filter.clear();
            self.edit_api_key = cred::resolve_api_key_for_url(preset_url, &self.cfg.base_url);
            self.modal_status = None;
        }
        if let Some(pid) = select_profile {
            if let Some(prof) = self.cfg.api_profiles.iter().find(|p| p.id == pid).cloned() {
                self.adding_new_profile = false;
                self.edit_base_url = prof.base_url.clone();
                self.edit_model = prof.model.clone();
                self.edit_models_list = prof.models.clone();
                self.model_filter.clear();
                self.edit_api_key =
                    cred::resolve_api_key_for_url(&prof.base_url, &self.cfg.base_url);
                self.modal_status = None;
            }
        }
        if let Some(pid) = delete_profile {
            self.cfg.remove_profile(&pid);
            cred::delete_profile_api_key(&pid);
            let _ = self.cfg.save();
            if make_profile_id(&self.edit_base_url) == pid {
                self.begin_new_profile();
            }
        }
        if want_fetch {
            self.trigger_fetch_models(ctx);
        }
        if want_test {
            self.trigger_test_connection(ctx);
        }
        if want_save {
            let url = normalize_base_url(&self.edit_base_url);
            let model = self.edit_model.trim().to_string();
            if url.is_empty() || model.is_empty() {
                self.modal_status = Some(("Base URL 与模型名称不能为空".to_string(), true));
            } else {
                let prev_target_lang = self.cfg.target_language.clone();
                self.cfg.base_url = url.clone();
                self.cfg.model = model.clone();
                self.cfg.target_language = if self.edit_target_lang == "custom" {
                    let c = self.edit_custom_lang.trim();
                    if c.is_empty() {
                        TARGET_LANG_AUTO.to_string()
                    } else {
                        c.to_string()
                    }
                } else if self.edit_target_lang.trim().is_empty() {
                    TARGET_LANG_AUTO.to_string()
                } else {
                    self.edit_target_lang.trim().to_string()
                };
                self.cfg.hotkey_mode = self.edit_hotkey_mode.clone();
                self.cfg.enable_hover_paragraph = self.edit_hover_para;
                self.cfg.highlight_paragraph = self.edit_highlight_para;
                self.cfg
                    .upsert_profile(&url, &model, self.edit_models_list.clone());
                self.cfg.record_recent_model(&url, &model);

                match cred::save_profile_api_key(&url, &self.edit_api_key, true)
                    .and_then(|_| self.cfg.save())
                {
                    Ok(()) => {
                        self.settings_open = false;
                        self.adding_new_profile = false;
                        self.modal_status = None;
                        if self.visible
                            && !self.source_text.is_empty()
                            && prev_target_lang != self.cfg.target_language
                        {
                            let text = self.source_text.clone();
                            let badge = self.source_badge.clone();
                            let anchor = self.anchor_rect;
                            let hl = self.highlight_rects.clone();
                            self.start_translate_with_target(
                                text, badge, anchor, hl, None, true, ctx,
                            );
                        }
                        toast = Some("已保存翻译配置".to_string());
                    }
                    Err(e) => {
                        self.modal_status = Some((e, true));
                    }
                }
            }
        } else if want_close {
            self.close_settings();
        }

        toast
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translator::config::{ApiProfile, RecentModel};

    /// Pure in-memory constructor for headless UI tests (never reads/writes user disk or credentials).
    fn new_translator_for_test() -> NativeTranslator {
        let (evt_tx, evt_rx) = unbounded();
        NativeTranslator {
            cfg: TranslatorConfig::default(),
            cache: Arc::new(TranslationCache::default()),
            evt_tx,
            evt_rx,
            visible: false,
            pinned: false,
            show_source: false,
            popup_width: 520.0,
            custom_pos: None,
            anchor_rect: None,
            popup_rect: Rect::NOTHING,
            opened_at: Instant::now(),
            source_text: String::new(),
            translated_text: String::new(),
            source_badge: String::new(),
            active_target_lang: TARGET_LANG_ZH.to_string(),
            active_dir_badge: "英→中".to_string(),
            highlight_rects: Vec::new(),
            loading: false,
            error_msg: None,
            need_settings: false,
            status_line: "缓存 · Esc 关闭".to_string(),
            model_picker_open: false,
            active_req_id: 0,
            cancel_flag: None,
            settings_open: false,
            adding_new_profile: false,
            focus_url_input: false,
            edit_base_url: "https://api.openai.com/v1".to_string(),
            edit_api_key: String::new(),
            edit_show_key: false,
            edit_model: "gpt-4o-mini".to_string(),
            edit_target_lang: TARGET_LANG_AUTO.to_string(),
            edit_custom_lang: String::new(),
            edit_hotkey_mode: "ctrl_tap".to_string(),
            edit_hover_para: true,
            edit_highlight_para: true,
            edit_models_list: Vec::new(),
            model_filter: String::new(),
            fetching_models: false,
            testing_conn: false,
            modal_status: None,
            last_probe: UiTestProbe::default(),
        }
    }

    fn run_frame(
        ctx: &Context,
        screen_size: Vec2,
        events: Vec<egui::Event>,
        time: f64,
        theme: AppTheme,
        tr: &mut NativeTranslator,
        settings: &mut PeekViewSettings,
    ) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen_size)),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let ctx = ui.ctx();
            theme.apply_egui_visuals(ctx);
            let _ = tr.draw_ui(ctx, theme, settings);
        });
        out.textures_delta.clear();
    }

    fn simulate_click(
        ctx: &Context,
        screen_size: Vec2,
        pos: Pos2,
        t_start: f64,
        theme: AppTheme,
        tr: &mut NativeTranslator,
        settings: &mut PeekViewSettings,
    ) {
        run_frame(
            ctx,
            screen_size,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            t_start,
            theme,
            tr,
            settings,
        );
        run_frame(
            ctx,
            screen_size,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            t_start + 0.05,
            theme,
            tr,
            settings,
        );
    }

    fn assert_rect_inside(outer: Rect, inner: Rect, label: &str) {
        assert!(
            inner.width() > 0.0 && inner.height() > 0.0,
            "{label} should have positive size, got {inner:?}"
        );
        let tol = 1.5;
        assert!(
            inner.min.x >= outer.min.x - tol
                && inner.min.y >= outer.min.y - tol
                && inner.max.x <= outer.max.x + tol
                && inner.max.y <= outer.max.y + tol,
            "{label} ({inner:?}) overflowed screen ({outer:?})"
        );
    }

    #[test]
    fn card_layout_adapts_from_small_520x360_to_regular_1280x840() {
        for &(w, h) in &[(520.0, 360.0), (400.0, 300.0), (1280.0, 840.0)] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            for &picker_open in &[false, true] {
                // Off-screen custom_pos must clamp cleanly back into viewport bounds.
                let lay = compute_card_layout(
                    screen,
                    780.0,
                    Some(Pos2::new(2000.0, 2000.0)),
                    None,
                    320.0,
                    picker_open,
                );
                assert!(lay.width <= w - 8.0, "width {} exceeds {w}", lay.width);
                assert!(lay.pos.x >= screen.min.x && lay.pos.x + lay.width <= screen.max.x);
                assert!(lay.pos.y >= screen.min.y && lay.pos.y < screen.max.y);
                assert!(lay.body_max_height >= 36.0);
                if picker_open {
                    assert!(lay.picker_max_height >= 40.0);
                } else {
                    assert_eq!(lay.picker_max_height, 0.0);
                }
            }
        }

        // Anchor near bottom of 1280×840 should flip card cleanly ABOVE the anchor.
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 840.0));
        let bottom_anchor = Rect::from_min_max(Pos2::new(200.0, 720.0), Pos2::new(500.0, 760.0));
        let lay = compute_card_layout(screen, 520.0, None, Some(bottom_anchor), 200.0, false);
        assert!(
            lay.pos.y < bottom_anchor.min.y,
            "expected card above bottom anchor, pos.y={}, anchor.min.y={}",
            lay.pos.y,
            bottom_anchor.min.y
        );
    }

    #[test]
    fn settings_modal_layout_keeps_scrollable_body_within_viewport() {
        for &(w, h) in &[(520.0, 360.0), (400.0, 300.0), (1280.0, 840.0)] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            for &has_status in &[false, true] {
                let lay = compute_settings_modal_layout(screen, has_status);
                assert!(lay.outer_w <= w - 8.0);
                assert!(lay.max_outer_h <= h - 8.0);
                assert!(lay.body_max_h >= 80.0);
                assert_eq!(lay.stack_labels, lay.outer_w < 430.0);
            }
        }
    }

    #[test]
    fn ellipsize_to_width_handles_long_ascii_and_cjk_safely() {
        let ctx = Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let p = ui.painter();
            let font = FontId::proportional(12.0);
            let long_model =
                "accounts/fireworks/models/deepseek-r1-0528-extremely-long-identifier-v2";
            let (disp, trunc) = ellipsize_to_width(p, long_model, &font, 90.0);
            assert!(trunc);
            assert!(disp.ends_with('…'));
            let w = p
                .layout_no_wrap(disp, font.clone(), Color32::WHITE)
                .size()
                .x;
            assert!(w <= 90.5, "ellipsized width {w} exceeded 90.0");

            let cjk = "第 128 页幻灯片超长标题测试文本";
            let (disp_cjk, trunc_cjk) = ellipsize_to_width(p, cjk, &font, 60.0);
            assert!(trunc_cjk);
            assert!(disp_cjk.ends_with('…'));

            let (empty, trunc_empty) = ellipsize_to_width(p, "", &font, 60.0);
            assert!(empty.is_empty() && !trunc_empty);
        });
        out.textures_delta.clear();
    }

    #[test]
    fn settings_modal_headless_small_and_regular_all_themes_and_interactions() {
        for theme in [AppTheme::Light, AppTheme::EyeCare, AppTheme::Dark] {
            for &(w, h) in &[(520.0, 360.0), (400.0, 300.0), (1280.0, 840.0)] {
                let ctx = Context::default();
                let mut settings = PeekViewSettings::default();
                let mut tr = new_translator_for_test();
                tr.settings_open = true;
                tr.adding_new_profile = true;
                tr.edit_target_lang = "custom".to_string();
                tr.edit_custom_lang = "日本語".to_string();
                tr.edit_base_url =
                    "https://very-long-enterprise-ai-gateway.internal.example.com:8443/v1"
                        .to_string();
                tr.edit_model =
                    "accounts/fireworks/models/deepseek-r1-0528-extremely-long-model".to_string();
                tr.cfg.api_profiles = (0..12)
                    .map(|i| ApiProfile {
                        id: format!("prof-{i:02}"),
                        base_url: format!(
                            "https://gateway-cluster-{i:02}.very-long-corp-domain.example.com:8443/v1"
                        ),
                        model: format!("org/provider/super-long-model-identifier-version-{i:02}"),
                        models: Vec::new(),
                    })
                    .collect();
                tr.edit_models_list = (0..24)
                    .map(|i| {
                        format!(
                            "accounts/provider-long/models/academic-translator-xl-2026-build-{i:02}"
                        )
                    })
                    .collect();
                tr.modal_status = Some((
                    "连接失败：远程服务器返回 HTTP 502 Bad Gateway（请检查代理配置、Base URL 与接口密钥是否有效，然后重试连接）".to_string(),
                    true,
                ));

                let size = Vec2::new(w, h);
                let screen = Rect::from_min_size(Pos2::ZERO, size);
                let expected_lay = compute_settings_modal_layout(screen, true);
                // Two frames let egui's centered Area converge to exact final size & position.
                run_frame(&ctx, size, Vec::new(), 0.0, theme, &mut tr, &mut settings);
                run_frame(&ctx, size, Vec::new(), 0.05, theme, &mut tr, &mut settings);

                let p = tr.last_probe.clone();
                assert_rect_inside(screen, p.modal_rect, "settings modal");
                assert!(
                    p.modal_rect.width() <= expected_lay.outer_w + 4.0,
                    "modal width {} exceeded budget {} on {w}x{h} ({theme:?}) [hdr={}, body={}, body_content={}, ftr={}]",
                    p.modal_rect.width(),
                    expected_lay.outer_w,
                    p.modal_header_rect.width(),
                    p.modal_body_rect.width(),
                    p.modal_body_content_w,
                    p.modal_footer_rect.width(),
                );
                assert_rect_inside(screen, p.modal_close_btn_rect, "settings close button");
                assert_rect_inside(screen, p.modal_test_btn_rect, "settings test button");
                assert_rect_inside(screen, p.modal_cancel_btn_rect, "settings cancel button");
                assert_rect_inside(screen, p.modal_save_btn_rect, "settings save button");
                assert!(
                    p.modal_header_rect.max.y <= p.modal_body_rect.min.y + 2.5,
                    "header overlapped body on {w}x{h} ({theme:?})"
                );
                assert!(
                    p.modal_body_rect.max.y <= p.modal_footer_rect.min.y + 2.5,
                    "body overlapped footer on {w}x{h} ({theme:?})"
                );

                // Live resize transition: shrinking from 1280×840 directly to 520×360 must refit cleanly.
                if (w - 1280.0).abs() < 1.0 {
                    let small = Vec2::new(520.0, 360.0);
                    let small_screen = Rect::from_min_size(Pos2::ZERO, small);
                    run_frame(&ctx, small, Vec::new(), 0.07, theme, &mut tr, &mut settings);
                    run_frame(&ctx, small, Vec::new(), 0.09, theme, &mut tr, &mut settings);
                    assert_rect_inside(small_screen, tr.last_probe.modal_rect, "resized modal");
                    assert_rect_inside(
                        small_screen,
                        tr.last_probe.modal_save_btn_rect,
                        "resized save button",
                    );
                    assert_rect_inside(
                        small_screen,
                        tr.last_probe.modal_close_btn_rect,
                        "resized close button",
                    );
                    // Restore original viewport before interaction checks.
                    run_frame(&ctx, size, Vec::new(), 0.11, theme, &mut tr, &mut settings);
                    run_frame(&ctx, size, Vec::new(), 0.13, theme, &mut tr, &mut settings);
                }

                // Validation path: clicking Save with empty URL updates error status without closing
                // and never touches disk/credentials.
                tr.edit_base_url.clear();
                let save_center = tr.last_probe.modal_save_btn_rect.center();
                simulate_click(&ctx, size, save_center, 0.20, theme, &mut tr, &mut settings);
                assert!(tr.is_settings_open(), "empty URL should keep modal open");
                assert!(
                    matches!(tr.modal_status, Some((_, true))),
                    "empty URL should report error status"
                );
                assert_rect_inside(
                    screen,
                    tr.last_probe.modal_save_btn_rect,
                    "save after error",
                );

                // Clicking Cancel closes settings.
                let cancel_center = tr.last_probe.modal_cancel_btn_rect.center();
                simulate_click(
                    &ctx,
                    size,
                    cancel_center,
                    0.35,
                    theme,
                    &mut tr,
                    &mut settings,
                );
                assert!(!tr.is_settings_open(), "cancel click must close settings");

                // Re-open in-memory and verify header `×` closes settings too.
                tr.settings_open = true;
                run_frame(&ctx, size, Vec::new(), 0.50, theme, &mut tr, &mut settings);
                run_frame(&ctx, size, Vec::new(), 0.55, theme, &mut tr, &mut settings);
                let close_center = tr.last_probe.modal_close_btn_rect.center();
                simulate_click(
                    &ctx,
                    size,
                    close_center,
                    0.60,
                    theme,
                    &mut tr,
                    &mut settings,
                );
                assert!(
                    !tr.is_settings_open(),
                    "close button click must close settings"
                );

                // Re-open and verify clicking outside modal on backdrop scrim closes settings.
                tr.settings_open = true;
                run_frame(&ctx, size, Vec::new(), 0.75, theme, &mut tr, &mut settings);
                run_frame(&ctx, size, Vec::new(), 0.80, theme, &mut tr, &mut settings);
                simulate_click(
                    &ctx,
                    size,
                    Pos2::new(2.0, 2.0),
                    0.85,
                    theme,
                    &mut tr,
                    &mut settings,
                );
                assert!(!tr.is_settings_open(), "scrim click must close settings");
            }
        }
    }

    #[test]
    fn translation_card_headless_small_and_regular_all_themes_and_interactions() {
        for theme in [AppTheme::Light, AppTheme::EyeCare, AppTheme::Dark] {
            for &(w, h) in &[(520.0, 360.0), (400.0, 300.0), (1280.0, 840.0)] {
                let ctx = Context::default();
                let mut settings = PeekViewSettings::default();
                let mut tr = new_translator_for_test();
                tr.visible = true;
                tr.show_source = true;
                tr.model_picker_open = true;
                tr.custom_pos = Some(Pos2::new(900.0, 700.0));
                tr.source_badge = "第 128 页幻灯片".to_string();
                tr.cfg.model =
                    "accounts/fireworks/models/deepseek-r1-0528-extremely-long-identifier"
                        .to_string();
                tr.cfg.recent_models = (0..10)
                    .map(|i| RecentModel {
                        base_url: format!(
                            "https://gateway-{i:02}.very-long-enterprise-host.example.com:8443/v1"
                        ),
                        model: format!(
                            "accounts/provider/models/ultra-long-academic-model-name-{i:02}"
                        ),
                    })
                    .collect();
                tr.source_text = "Single-cell RNA sequencing reveals heterogeneous immune states across tumor microenvironments.\n".repeat(10);
                tr.translated_text =
                    "单细胞 RNA 测序揭示了肿瘤微环境中高度异质性的免疫细胞状态与动态演化轨迹。\n"
                        .repeat(14);

                let size = Vec2::new(w, h);
                let screen = Rect::from_min_size(Pos2::ZERO, size);
                run_frame(&ctx, size, Vec::new(), 0.0, theme, &mut tr, &mut settings);
                run_frame(&ctx, size, Vec::new(), 0.05, theme, &mut tr, &mut settings);

                let p = tr.last_probe.clone();
                assert_rect_inside(screen, p.card_rect, "translation card");
                assert_rect_inside(screen, p.card_close_btn_rect, "card close button");
                assert_rect_inside(screen, p.card_footer_rect, "card footer");
                assert_rect_inside(screen, p.card_resize_grip_rect, "card resize grip");
                assert!(
                    p.card_left_max_x <= p.card_right_min_x + 0.5,
                    "card header controls overlapped on {w}x{h} ({theme:?}): left_max={} > right_min={}",
                    p.card_left_max_x,
                    p.card_right_min_x
                );

                // Live resize transition from 1280×840 down to 520×360 must refit card inside screen.
                if (w - 1280.0).abs() < 1.0 {
                    let small = Vec2::new(520.0, 360.0);
                    let small_screen = Rect::from_min_size(Pos2::ZERO, small);
                    run_frame(&ctx, small, Vec::new(), 0.07, theme, &mut tr, &mut settings);
                    run_frame(&ctx, small, Vec::new(), 0.09, theme, &mut tr, &mut settings);
                    assert_rect_inside(small_screen, tr.last_probe.card_rect, "resized card");
                    assert!(
                        tr.last_probe.card_left_max_x <= tr.last_probe.card_right_min_x + 0.5,
                        "resized card header overlapped"
                    );
                    run_frame(&ctx, size, Vec::new(), 0.11, theme, &mut tr, &mut settings);
                    run_frame(&ctx, size, Vec::new(), 0.13, theme, &mut tr, &mut settings);
                }

                // Clicking model dropdown toggles quick model drawer.
                let model_center = tr.last_probe.card_model_btn_rect.center();
                simulate_click(
                    &ctx,
                    size,
                    model_center,
                    0.20,
                    theme,
                    &mut tr,
                    &mut settings,
                );
                assert!(
                    !tr.model_picker_open,
                    "clicking model dropdown should toggle drawer"
                );

                // Clicking header close button dismisses card.
                run_frame(&ctx, size, Vec::new(), 0.30, theme, &mut tr, &mut settings);
                let close_center = tr.last_probe.card_close_btn_rect.center();
                simulate_click(
                    &ctx,
                    size,
                    close_center,
                    0.35,
                    theme,
                    &mut tr,
                    &mut settings,
                );
                assert!(
                    !tr.is_popup_visible(),
                    "clicking close button must dismiss card"
                );
            }
        }
    }
}
