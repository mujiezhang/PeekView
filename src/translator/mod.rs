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

use crate::settings::PeekViewSettings;
use crate::theme::AppTheme;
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
            popup_width: settings.translate_popup_width.clamp(490.0, 860.0),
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
        self.modal_status = Some((
            "正在新增大模型接口：填写 Base URL、API Key 与模型后点击「保存」加入列表".to_string(),
            false,
        ));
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
            self.error_msg = Some(
                "尚未配置大模型 API Key。点击下方「打开翻译设置」添加接口与密钥后即可翻译。"
                    .to_string(),
            );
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
        let card_w = self
            .popup_width
            .clamp(490.0, (screen.width() - 32.0).max(490.0));

        // Smart placement: prefer cleanly BELOW anchor (never overlapping the highlighted text!),
        // flip ABOVE if space below is too tight, or place at top-right if anchor is huge.
        let est_h = if self.popup_rect.height() > 60.0 {
            self.popup_rect.height().clamp(110.0, 380.0)
        } else {
            190.0
        };
        let top_safe = screen.min.y + 84.0;
        let bottom_safe = screen.max.y - 34.0;

        let default_pos = if let Some(custom) = self.custom_pos {
            Pos2::new(
                custom
                    .x
                    .clamp(screen.min.x + 12.0, (screen.max.x - card_w - 12.0).max(12.0)),
                custom
                    .y
                    .clamp(top_safe, (bottom_safe - 100.0).max(top_safe)),
            )
        } else if let Some(anchor) = self.anchor_rect {
            let x = anchor
                .min
                .x
                .clamp(screen.min.x + 14.0, (screen.max.x - card_w - 14.0).max(14.0));
            let space_below = bottom_safe - (anchor.max.y + 8.0);
            let space_above = (anchor.min.y - 8.0) - top_safe;
            let y = if space_below >= est_h || (space_below >= 165.0 && space_below >= space_above) {
                (anchor.max.y + 8.0).min((bottom_safe - 140.0).max(top_safe))
            } else if space_above >= est_h {
                (anchor.min.y - est_h - 8.0).max(top_safe)
            } else if space_below >= space_above {
                (anchor.max.y + 8.0).min((bottom_safe - 160.0).max(top_safe))
            } else {
                top_safe
            };
            Pos2::new(x, y)
        } else {
            Pos2::new((screen.max.x - card_w - 20.0).max(16.0), top_safe + 8.0)
        };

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

        let area_resp = egui::Area::new(egui::Id::NULL.with("peekview_translate_card"))
            .order(Order::Foreground)
            .fixed_pos(default_pos)
            .show(ctx, |ui| {
                ui_kit::popover_frame(&pal)
                    .inner_margin(Margin::same(0))
                    .show(ui, |ui| {
                        ui.set_width(card_w);

                        // 1. Sleek header bar with STRICTLY DISJOINT drag grip & clickable buttons!
                        // Never place an overlapping `ui.interact(header_rect)` on top of buttons!
                        let header_frame = Frame::NONE
                            .fill(pal.surface_odd)
                            .corner_radius(CornerRadius {
                                nw: 10,
                                ne: 10,
                                sw: 0,
                                se: 0,
                            })
                            .inner_margin(Margin::symmetric(10, 6));

                        let header_resp = header_frame
                            .show(ui, |ui| {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(card_w - 20.0, 28.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;

                                        // Dedicated left 6-dot drag grip handle (disjoint from all buttons!)
                                        let (grip_r, grip_resp) = ui.allocate_exact_size(
                                            Vec2::new(16.0, 24.0),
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
                                        let _ = grip_resp.on_hover_text("按住拖动可自由移动译文卡片位置");

                                        // Source badge pill (also safely draggable — not a click button!)
                                        let badge_start = ui.cursor().min;
                                        ui_kit::pill_badge(
                                            ui,
                                            &self.source_badge,
                                            pal.active_pill_text,
                                            pal.active_pill_bg,
                                        );
                                        let badge_rect = Rect::from_min_max(
                                            badge_start,
                                            Pos2::new(ui.cursor().min.x - 5.0, badge_start.y + 24.0),
                                        );
                                        let badge_drag = ui.interact(
                                            badge_rect,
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

                                        // One-click bidirectional language flip pill (`英→中` / `中→英`)
                                        let dir_label = if self.active_dir_badge.is_empty() {
                                            "中↔英"
                                        } else {
                                            self.active_dir_badge.as_str()
                                        };
                                        let next_dir_desc = if is_english_target(&self.active_target_lang) {
                                            "简体中文"
                                        } else {
                                            "English"
                                        };
                                        let dir_tip = format!(
                                            "当前翻译方向：{dir_label}（目标：{})\n点击一键切换为「{next_dir_desc}」并重新翻译",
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

                                        // Clickable quick model switcher pill (crisp vector ChevronDown, zero tofu!)
                                        let model_display = if self.cfg.model.chars().count() > 13 {
                                            let s: String = self.cfg.model.chars().take(11).collect();
                                            format!("{s}…")
                                        } else if self.cfg.model.is_empty() {
                                            "选择模型".to_string()
                                        } else {
                                            self.cfg.model.clone()
                                        };
                                        let model_tip = if self.cfg.model.is_empty() {
                                            "点击选择或新增大模型接口".to_string()
                                        } else {
                                            format!(
                                                "当前模型：{}\n点击快捷切换其他已保存模型",
                                                self.cfg.model
                                            )
                                        };
                                        if ui_kit::dropdown_button(
                                            ui,
                                            &pal,
                                            &model_display,
                                            self.model_picker_open,
                                            &model_tip,
                                        )
                                        .clicked()
                                        {
                                            self.model_picker_open = !self.model_picker_open;
                                        }

                                        // Right-aligned action buttons (each owns its own clean click rect!)
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = 3.0;

                                            if ui_kit::close_circle_button(
                                                ui,
                                                &pal,
                                                22.0,
                                                "关闭译文窗 (Esc)",
                                            )
                                            .clicked()
                                            {
                                                want_close = true;
                                            }

                                            if ui_kit::icon_button(
                                                ui,
                                                &pal,
                                                Icon::Settings,
                                                false,
                                                "打开翻译设置（新增/管理大模型接口与 API Key）",
                                            )
                                            .clicked()
                                            {
                                                want_open_settings = true;
                                            }

                                            if ui_kit::icon_button(
                                                ui,
                                                &pal,
                                                Icon::Pin,
                                                self.pinned,
                                                if self.pinned {
                                                    "已固定：点击外部不自动关闭（点击取消固定）"
                                                } else {
                                                    "固定窗口：点击外部时不自动关闭"
                                                },
                                            )
                                            .clicked()
                                            {
                                                self.pinned = !self.pinned;
                                            }

                                            if self.custom_pos.is_some()
                                                && ui_kit::tool_button(
                                                    ui,
                                                    &pal,
                                                    None,
                                                    Some("跟随"),
                                                    false,
                                                    false,
                                                    "恢复弹窗自动跟随当前段落/选区位置",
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
                                                "复制译文到剪贴板",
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

                                            if ui_kit::tool_button(
                                                ui,
                                                &pal,
                                                None,
                                                Some("原文"),
                                                self.show_source,
                                                false,
                                                "展开或收起原始文本",
                                            )
                                            .clicked()
                                            {
                                                self.show_source = !self.show_source;
                                                settings.translate_show_source = self.show_source;
                                                settings.save();
                                            }

                                            // Remaining blank gap between left & right acts as a clean drag bar!
                                            let rem_w = ui.available_width();
                                            if rem_w > 6.0 {
                                                let (_, mid_drag) = ui.allocate_exact_size(
                                                    Vec2::new(rem_w, 24.0),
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

                        // Subtle header separator
                        let hr = header_resp.rect;
                        ui.painter().line_segment(
                            [Pos2::new(hr.min.x, hr.max.y), Pos2::new(hr.max.x, hr.max.y)],
                            Stroke::new(1.0, pal.divider),
                        );

                        // 2. Inline Quick Model Switcher Drawer (when toggled)
                        if self.model_picker_open {
                            Frame::NONE
                                .fill(pal.surface_odd)
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("快捷切换模型")
                                                .size(11.3)
                                                .color(pal.muted),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui_kit::tool_button(
                                                ui,
                                                &pal,
                                                Some(Icon::Plus),
                                                Some("新增接口 / 模型"),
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
                                    ui.add_space(4.0);
                                    let candidates = self.cfg.quick_model_candidates();
                                    if candidates.is_empty() {
                                        ui.label(
                                            RichText::new("尚未添加大模型接口，请点击右上角「新增接口 / 模型」")
                                                .size(11.8)
                                                .color(pal.muted),
                                        );
                                    } else {
                                        ScrollArea::vertical()
                                            .id_salt("pv_quick_model_scroll")
                                            .max_height(180.0)
                                            .show(ui, |ui| {
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                for cand in &candidates {
                                                    let is_cur = cand
                                                        .base_url
                                                        .eq_ignore_ascii_case(
                                                            &self.cfg.normalized_base_url(),
                                                        )
                                                        && cand.model == self.cfg.model;
                                                    let row_w = ui.available_width();
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        Vec2::new(row_w, 26.0),
                                                        Sense::click(),
                                                    );
                                                    if resp.hovered() {
                                                        ui.set_cursor_icon(CursorIcon::PointingHand);
                                                    }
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
                                                    let host = short_host_label(&cand.base_url);
                                                    if is_cur {
                                                        ui_kit::draw_icon(
                                                            p,
                                                            Pos2::new(r.min.x + 13.0, r.center().y),
                                                            11.5,
                                                            Icon::Check,
                                                            pal.accent,
                                                        );
                                                    }
                                                    p.text(
                                                        Pos2::new(r.min.x + 24.0, r.center().y),
                                                        egui::Align2::LEFT_CENTER,
                                                        &cand.model,
                                                        FontId::proportional(12.0),
                                                        if is_cur {
                                                            pal.active_pill_text
                                                        } else {
                                                            pal.text
                                                        },
                                                    );
                                                    p.text(
                                                        Pos2::new(r.max.x - 8.0, r.center().y),
                                                        egui::Align2::RIGHT_CENTER,
                                                        host,
                                                        FontId::proportional(10.8),
                                                        pal.muted,
                                                    );
                                                    if resp.clicked() {
                                                        switch_to = Some((
                                                            cand.base_url.clone(),
                                                            cand.model.clone(),
                                                        ));
                                                    }
                                                }
                                            });
                                    }
                                });
                            let lr = ui.available_rect_before_wrap();
                            ui.painter().line_segment(
                                [Pos2::new(lr.min.x, lr.min.y), Pos2::new(lr.max.x, lr.min.y)],
                                Stroke::new(1.0, pal.divider),
                            );
                        }

                        // 3. Body content (optional source + streaming translation)
                        Frame::NONE
                            .inner_margin(Margin::symmetric(14, 11))
                            .show(ui, |ui| {
                                ScrollArea::vertical()
                                    .id_salt("pv_trans_body_scroll")
                                    .max_height(320.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        if self.show_source {
                                            Frame::NONE
                                                .fill(pal.quote_bg)
                                                .stroke(Stroke::new(1.0, pal.divider))
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(10, 7))
                                                .show(ui, |ui| {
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
                                            ui.add_space(9.0);
                                        }

                                        if let Some(err) = &self.error_msg {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(err)
                                                        .size(13.0)
                                                        .color(Color32::from_rgb(220, 68, 68)),
                                                )
                                                .wrap(),
                                            );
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
                                            ui.label(
                                                RichText::new("正在思考并流式翻译中…")
                                                    .size(13.2)
                                                    .color(pal.muted),
                                            );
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

                                ui.add_space(8.0);

                                // Subtle footer with status + width resize handle (fixed 20px height)
                                ui.allocate_ui_with_layout(
                                    Vec2::new(card_w - 28.0, 20.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(&self.status_line)
                                                .size(11.0)
                                                .color(pal.muted),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            let (grip_r, grip_resp) = ui.allocate_exact_size(
                                                Vec2::new(16.0, 14.0),
                                                Sense::drag(),
                                            );
                                            if grip_resp.hovered() || grip_resp.dragged() {
                                                ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
                                            }
                                            let p = ui.painter();
                                            let st =
                                                Stroke::new(1.2, pal.muted.linear_multiply(0.7));
                                            p.line_segment(
                                                [
                                                    Pos2::new(
                                                        grip_r.max.x - 2.0,
                                                        grip_r.max.y - 9.0,
                                                    ),
                                                    Pos2::new(
                                                        grip_r.max.x - 9.0,
                                                        grip_r.max.y - 2.0,
                                                    ),
                                                ],
                                                st,
                                            );
                                            p.line_segment(
                                                [
                                                    Pos2::new(
                                                        grip_r.max.x - 2.0,
                                                        grip_r.max.y - 5.0,
                                                    ),
                                                    Pos2::new(
                                                        grip_r.max.x - 5.0,
                                                        grip_r.max.y - 2.0,
                                                    ),
                                                ],
                                                st,
                                            );
                                            if grip_resp.dragged() {
                                                self.popup_width = (self.popup_width
                                                    + grip_resp.drag_delta().x)
                                                    .clamp(490.0, 860.0);
                                            }
                                            if grip_resp.drag_stopped() {
                                                settings.translate_popup_width = self.popup_width;
                                                settings.save();
                                            }
                                        });
                                    },
                                );
                            });
                    });
            });

        self.popup_rect = area_resp.response.rect;

        if drag_delta != Vec2::ZERO {
            let cur = self.custom_pos.unwrap_or(default_pos);
            self.custom_pos = Some(cur + drag_delta);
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

        // Subtle backdrop scrim
        let screen = ctx.content_rect();
        egui::Area::new(egui::Id::NULL.with("pv_trans_settings_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    screen,
                    0.0,
                    Color32::from_rgba_unmultiplied(
                        0,
                        0,
                        0,
                        if theme.is_dark() { 130 } else { 72 },
                    ),
                );
                if resp.clicked() {
                    want_close = true;
                }
            });

        egui::Area::new(egui::Id::NULL.with("pv_trans_settings_modal"))
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui_kit::popover_frame(&pal)
                    .inner_margin(Margin::same(18))
                    .show(ui, |ui| {
                        ui.set_width(530.0);

                        // Modal Header
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("PeekView 翻译设置")
                                    .size(15.0)
                                    .strong()
                                    .color(pal.text),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui_kit::close_circle_button(ui, &pal, 22.0, "关闭 (Esc)")
                                    .clicked()
                                {
                                    want_close = true;
                                }
                            });
                        });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("完全内置独立运行：配置存于 %APPDATA%\\PeekView\\translator.json，API Key 加密保存在 Windows 凭据管理器。")
                                .size(11.3)
                                .color(pal.muted),
                        );
                        ui.add_space(10.0);

                        // Saved profiles bar + unmistakable `+ 新增接口` button
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("大模型接口配置")
                                    .size(12.0)
                                    .strong()
                                    .color(pal.text),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui_kit::outlined_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Plus),
                                    "新增接口",
                                    self.adding_new_profile,
                                    "清空表单以添加新的大模型 Base URL 与 API Key",
                                )
                                .clicked()
                                {
                                    want_new_profile = true;
                                }
                            });
                        });
                        ui.add_space(5.0);

                        if !self.cfg.api_profiles.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                                for prof in &self.cfg.api_profiles {
                                    let active = !self.adding_new_profile
                                        && make_profile_id(&self.edit_base_url) == prof.id;
                                    let lbl = short_host_label(&prof.base_url);
                                    Frame::NONE
                                        .fill(if active {
                                            pal.active_pill_bg
                                        } else {
                                            pal.control_bg
                                        })
                                        .stroke(Stroke::new(
                                            1.0,
                                            if active { pal.accent } else { pal.border },
                                        ))
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(Margin::symmetric(7, 3))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                let r = ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&lbl).size(11.6).color(
                                                            if active {
                                                                pal.active_pill_text
                                                            } else {
                                                                pal.text
                                                            },
                                                        ),
                                                    )
                                                    .sense(Sense::click()),
                                                );
                                                if r.hovered() {
                                                    ui.set_cursor_icon(CursorIcon::PointingHand);
                                                }
                                                if r.clicked() {
                                                    select_profile = Some(prof.id.clone());
                                                }
                                                if ui_kit::close_circle_button(
                                                    ui,
                                                    &pal,
                                                    15.0,
                                                    "删除该接口配置及对应凭据",
                                                )
                                                .clicked()
                                                {
                                                    delete_profile = Some(prof.id.clone());
                                                }
                                            });
                                        });
                                }
                            });
                            ui.add_space(8.0);
                        }

                        // Quick 1-click provider presets when adding a new endpoint
                        if self.adding_new_profile {
                            Frame::NONE
                                .fill(pal.surface_odd)
                                .stroke(Stroke::new(1.0, pal.border.linear_multiply(0.75)))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                                        ui.label(
                                            RichText::new("常用模板：")
                                                .size(11.3)
                                                .color(pal.muted),
                                        );
                                        for (name, url, default_model) in [
                                            ("OpenAI", "https://api.openai.com/v1", "gpt-4o-mini"),
                                            ("DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat"),
                                            (
                                                "阿里云 DashScope",
                                                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                                                "qwen-plus",
                                            ),
                                            ("本地 Ollama", "http://127.0.0.1:11434/v1", ""),
                                            ("LM Studio", "http://127.0.0.1:1234/v1", ""),
                                        ] {
                                            if ui_kit::tool_button(
                                                ui,
                                                &pal,
                                                None,
                                                Some(name),
                                                false,
                                                false,
                                                url,
                                            )
                                            .clicked()
                                            {
                                                apply_preset = Some((url, default_model));
                                            }
                                        }
                                    });
                                });
                            ui.add_space(8.0);
                        }

                        // Form fields with crisp hairline-bordered input boxes
                        let input_frame = |pal: &crate::theme::ThemePalette| {
                            Frame::NONE
                                .fill(pal.control_bg)
                                .stroke(Stroke::new(1.0, pal.border))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(8, 4))
                        };

                        egui::Grid::new("pv_trans_settings_grid")
                            .num_columns(2)
                            .spacing([12.0, 9.0])
                            .show(ui, |ui| {
                                ui.label(RichText::new("Base URL").size(12.2).color(pal.text));
                                input_frame(&pal).show(ui, |ui| {
                                    let url_te = ui.add_sized(
                                        [390.0, 18.0],
                                        egui::TextEdit::singleline(&mut self.edit_base_url)
                                            .frame(Frame::NONE)
                                            .hint_text("例如 https://api.deepseek.com/v1 或 http://127.0.0.1:11434/v1"),
                                    );
                                    if self.focus_url_input {
                                        url_te.request_focus();
                                        self.focus_url_input = false;
                                    }
                                });
                                ui.end_row();

                                ui.label(RichText::new("API Key").size(12.2).color(pal.text));
                                ui.horizontal(|ui| {
                                    input_frame(&pal).show(ui, |ui| {
                                        ui.add_sized(
                                            [330.0, 18.0],
                                            egui::TextEdit::singleline(&mut self.edit_api_key)
                                                .frame(Frame::NONE)
                                                .password(!self.edit_show_key)
                                                .hint_text("本机/局域网接口可留空；保存时加密写入系统凭据"),
                                        );
                                    });
                                    if ui_kit::outlined_button(
                                        ui,
                                        &pal,
                                        None,
                                        if self.edit_show_key { "隐藏" } else { "显示" },
                                        self.edit_show_key,
                                        "切换明文显示",
                                    )
                                    .clicked()
                                    {
                                        self.edit_show_key = !self.edit_show_key;
                                    }
                                });
                                ui.end_row();

                                ui.label(RichText::new("模型名称").size(12.2).color(pal.text));
                                ui.horizontal(|ui| {
                                    input_frame(&pal).show(ui, |ui| {
                                        ui.add_sized(
                                            [296.0, 18.0],
                                            egui::TextEdit::singleline(&mut self.edit_model)
                                                .frame(Frame::NONE)
                                                .hint_text("输入或点击右侧「获取模型」自动拉取"),
                                        );
                                    });
                                    if ui_kit::outlined_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Refresh),
                                        if self.fetching_models {
                                            "获取中…"
                                        } else {
                                            "获取模型"
                                        },
                                        false,
                                        "从当前接口 /models 拉取可用模型列表",
                                    )
                                    .clicked()
                                        && !self.fetching_models
                                    {
                                        want_fetch = true;
                                    }
                                });
                                ui.end_row();

                                ui.label(RichText::new("翻译方向").size(12.2).color(pal.text));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    if let Some(next_lang) = ui_kit::segmented_control(
                                        ui,
                                        &pal,
                                        "trans_target_lang_seg",
                                        self.edit_target_lang.as_str(),
                                        &[
                                            (
                                                TARGET_LANG_AUTO,
                                                None,
                                                "自动 中↔英",
                                                "默认：自动检测语言，英文/外文译为中文，中文译为英文",
                                            ),
                                            (
                                                TARGET_LANG_ZH,
                                                None,
                                                "译为中文",
                                                "始终翻译为简体中文",
                                            ),
                                            (
                                                TARGET_LANG_EN,
                                                None,
                                                "译为英文",
                                                "始终翻译为学术英文",
                                            ),
                                            (
                                                "custom",
                                                None,
                                                "其他",
                                                "自定义任意目标语言（如 日本語、Français）",
                                            ),
                                        ],
                                    ) {
                                        self.edit_target_lang = next_lang.to_string();
                                    }
                                    if self.edit_target_lang == "custom" {
                                        input_frame(&pal).show(ui, |ui| {
                                            ui.add_sized(
                                                [112.0, 18.0],
                                                egui::TextEdit::singleline(
                                                    &mut self.edit_custom_lang,
                                                )
                                                .frame(Frame::NONE)
                                                .hint_text("如 日本語"),
                                            );
                                        });
                                    } else if self.edit_target_lang == TARGET_LANG_AUTO {
                                        ui.label(
                                            RichText::new("中→英 · 英→中")
                                                .size(11.2)
                                                .color(pal.muted),
                                        );
                                    }
                                });
                                ui.end_row();

                                ui.label(RichText::new("触发快捷键").size(12.2).color(pal.text));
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
                                            "仅 Ctrl+Alt+T",
                                            "仅通过 Ctrl+Alt+T 组合键触发翻译",
                                        ),
                                    ],
                                ) {
                                    self.edit_hotkey_mode = next_mode.to_string();
                                }
                                ui.end_row();
                            });

                        // Quick selectable model list when models are available
                        if !self.edit_models_list.is_empty() {
                            ui.add_space(8.0);
                            Frame::NONE
                                .fill(pal.surface_odd)
                                .stroke(Stroke::new(1.0, pal.border))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "可用模型 ({})",
                                                self.edit_models_list.len()
                                            ))
                                            .size(11.3)
                                            .color(pal.muted),
                                        );
                                        if self.edit_models_list.len() > 6 {
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.add_sized(
                                                        [180.0, 20.0],
                                                        egui::TextEdit::singleline(
                                                            &mut self.model_filter,
                                                        )
                                                        .hint_text("筛选模型…"),
                                                    );
                                                },
                                            );
                                        }
                                    });
                                    ui.add_space(5.0);
                                    let flt = self.model_filter.trim().to_ascii_lowercase();
                                    ScrollArea::vertical()
                                        .id_salt("pv_settings_models_scroll")
                                        .max_height(108.0)
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                                                for m in &self.edit_models_list {
                                                    if !flt.is_empty()
                                                        && !m.to_ascii_lowercase().contains(&flt)
                                                    {
                                                        continue;
                                                    }
                                                    let sel = self.edit_model == *m;
                                                    if ui_kit::tool_button(
                                                        ui,
                                                        &pal,
                                                        None,
                                                        Some(m),
                                                        sel,
                                                        false,
                                                        "",
                                                    )
                                                    .clicked()
                                                    {
                                                        self.edit_model = m.clone();
                                                    }
                                                }
                                            });
                                        });
                                });
                        }

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.checkbox(
                                &mut self.edit_hover_para,
                                RichText::new("无选区时悬停翻译鼠标所在 PDF 段落").size(12.0),
                            );
                            ui.add_space(10.0);
                            ui.checkbox(
                                &mut self.edit_highlight_para,
                                RichText::new("高亮正在翻译的原文段落").size(12.0),
                            );
                        });

                        if let Some((msg, is_err)) = &self.modal_status {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(msg).size(11.8).color(if *is_err {
                                    Color32::from_rgb(220, 68, 68)
                                } else {
                                    pal.accent
                                }),
                            );
                        }

                        ui.add_space(14.0);
                        ui.horizontal(|ui| {
                            if ui_kit::outlined_button(
                                ui,
                                &pal,
                                None,
                                if self.testing_conn {
                                    "测试中…"
                                } else {
                                    "测试连接"
                                },
                                false,
                                "发送一条简短英文验证接口与模型可用性",
                            )
                            .clicked()
                                && !self.testing_conn
                            {
                                want_test = true;
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if ui_kit::tool_button(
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
                                    "保存到 PeekView 独立翻译配置与 Windows 凭据管理器",
                                )
                                .clicked()
                                {
                                    want_save = true;
                                }
                                if ui_kit::outlined_button(
                                    ui,
                                    &pal,
                                    None,
                                    "取消",
                                    false,
                                    "",
                                )
                                .clicked()
                                {
                                    want_close = true;
                                }
                            });
                        });
                    });
            });

        if want_new_profile {
            self.begin_new_profile();
        }
        if let Some((preset_url, preset_model)) = apply_preset {
            self.edit_base_url = preset_url.to_string();
            if !preset_model.is_empty() {
                self.edit_model = preset_model.to_string();
            }
            self.edit_api_key = cred::resolve_api_key_for_url(preset_url, &self.cfg.base_url);
            self.modal_status = None;
        }
        if let Some(pid) = select_profile {
            if let Some(prof) = self.cfg.api_profiles.iter().find(|p| p.id == pid).cloned() {
                self.adding_new_profile = false;
                self.edit_base_url = prof.base_url.clone();
                self.edit_model = prof.model.clone();
                self.edit_models_list = prof.models.clone();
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
