// Markdown Reader with clean formatted reading view + instant Raw Source toggle.
// Supports:
// - Headings H1-H6, paragraphs, bold/italic/strikethrough/inline code, clickable links
// - Bullet, numbered, and task checkbox lists (nested)
// - GFM tables with styled headers, borders, and alternating row fill
// - Blockquotes, horizontal rules, and fenced code blocks with one-click copy
// - Async local relative-path images (PNG/JPEG/WebP/GIF/BMP/TIFF/SVG) resolved against the .md directory
// - Ctrl+F search across both Reading View and Raw Source view

use crate::encoding::DetectedEncoding;
use crate::file_kind::format_bytes;
use crate::theme::{AppTheme, ThemePalette};
use crate::viewer::image::decode_static_rgba_for_embed;
use crate::viewer::text::TextViewer;
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Color32, ColorImage, Context, CornerRadius, FontId, Frame, Margin, Pos2, Rect, RichText,
    ScrollArea, Stroke, TextFormat, TextureHandle, TextureOptions, Ui, Vec2, text::LayoutJob,
};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
struct StyledSpan {
    text: String,
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<String>,
}

#[derive(Clone, Debug)]
struct MdListItem {
    depth: usize,
    ordered_num: Option<u64>,
    task_checked: Option<bool>,
    spans: Vec<StyledSpan>,
}

#[derive(Clone, Debug)]
enum MdBlock {
    Heading {
        level: u8,
        spans: Vec<StyledSpan>,
    },
    Paragraph {
        spans: Vec<StyledSpan>,
    },
    BlockQuote {
        spans: Vec<StyledSpan>,
    },
    ListItem(MdListItem),
    CodeBlock {
        lang: String,
        code: String,
    },
    Table {
        headers: Vec<Vec<StyledSpan>>,
        rows: Vec<Vec<Vec<StyledSpan>>>,
    },
    Image {
        alt: String,
        raw_url: String,
        resolved_path: Option<PathBuf>,
    },
    Rule,
}

impl MdBlock {
    /// Extract plain text preserving original case for case-sensitive (`Aa`) and
    /// case-insensitive search. Separate table cells and image fields with `\n` so
    /// single-line queries never spuriously match across unrelated cells.
    fn plain_text(&self) -> String {
        let mut s = String::new();
        let push_spans = |dst: &mut String, spans: &[StyledSpan]| {
            for sp in spans {
                dst.push_str(&sp.text);
            }
        };
        match self {
            MdBlock::Heading { spans, .. }
            | MdBlock::Paragraph { spans }
            | MdBlock::BlockQuote { spans } => push_spans(&mut s, spans),
            MdBlock::ListItem(it) => push_spans(&mut s, &it.spans),
            MdBlock::CodeBlock { code, .. } => s.push_str(code),
            MdBlock::Table { headers, rows, .. } => {
                for h in headers {
                    push_spans(&mut s, h);
                    s.push('\n');
                }
                for r in rows {
                    for c in r {
                        push_spans(&mut s, c);
                        s.push('\n');
                    }
                }
            }
            MdBlock::Image { alt, raw_url, .. } => {
                s.push_str(alt);
                s.push('\n');
                s.push_str(raw_url);
            }
            MdBlock::Rule => {}
        }
        s
    }
}

/// Cached per-block search corpus storing both original case (`Aa` ON) and
/// lowercased text (`Aa` OFF) for fast, consistent block matching.
struct BlockSearchText {
    raw: String,
    lower: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollTargetKind {
    Outline,
    Search,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrollRequest {
    block_idx: usize,
    kind: ScrollTargetKind,
}

/// Adaptive outline presentation chosen from the current Markdown pane width.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OutlineLayout {
    /// Docked resizable left sidebar when the pane can comfortably hold sidebar + prose.
    Docked {
        min_w: f32,
        default_w: f32,
        max_w: f32,
    },
    /// Non-full-width overlay drawer for narrow windows and tight split panes so the
    /// reading column keeps full width and a clickable backdrop strip stays visible.
    Overlay { width: f32 },
}

const OUTLINE_DOCK_MIN_PANE_W: f32 = 540.0;
const OUTLINE_MIN_CONTENT_W: f32 = 340.0;
const OUTLINE_DOCK_MIN_W: f32 = 148.0;
const OUTLINE_DOCK_MAX_W: f32 = 300.0;

enum EmbedImgEvent {
    Loaded {
        path: PathBuf,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    Failed {
        path: PathBuf,
        error: String,
    },
}

enum EmbedImgState {
    Loading,
    Ready(TextureHandle, Vec2),
    Failed(String),
}

pub struct MarkdownViewer {
    pub path: PathBuf,
    pub file_size: u64,
    pub encoding: DetectedEncoding,
    pub show_raw: bool,
    pub show_outline: bool,
    pub font_scale: f32,
    pub error: Option<String>,
    pub has_rendered: bool,

    blocks: Vec<MdBlock>,
    outline: Vec<(usize, u8, String)>, // (block_idx, heading_level, title)
    block_search_corpus: Vec<BlockSearchText>,
    raw_viewer: Option<TextViewer>,

    // Async local relative image cache
    img_tx: Sender<EmbedImgEvent>,
    img_rx: Receiver<EmbedImgEvent>,
    images: HashMap<PathBuf, EmbedImgState>,
    requested_images: HashSet<PathBuf>,

    // Search state in Reading View & mode-sync tracking across Reading <-> Raw toggles
    matched_blocks: Vec<usize>,
    active_match: usize,
    last_query: String,
    last_case: bool,
    search_synced_raw: Option<bool>,
    raw_search_dirty: bool,
    scroll_to_block: Option<ScrollRequest>,

    // Outline responsive state & scroll-spy tracking
    last_show_outline: bool,
    last_pane_was_narrow: Option<bool>,
    outline_collapsed_for_narrow: bool,
    active_outline_idx: Option<usize>,
    outline_follow_idx: Option<usize>,
    outline_click_locked: bool,
    outline_click_lock_y: Option<f32>,
}

impl Drop for MarkdownViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl MarkdownViewer {
    pub fn open(path: PathBuf, ctx: Option<Context>) -> Self {
        let (img_tx, img_rx) = unbounded();
        let mut viewer = Self {
            path: path.clone(),
            file_size: 0,
            encoding: DetectedEncoding::detect(&[]),
            show_raw: false,
            show_outline: false,
            font_scale: 1.0,
            error: None,
            has_rendered: false,
            blocks: Vec::new(),
            outline: Vec::new(),
            block_search_corpus: Vec::new(),
            raw_viewer: None,
            img_tx,
            img_rx,
            images: HashMap::new(),
            requested_images: HashSet::new(),
            matched_blocks: Vec::new(),
            active_match: 0,
            last_query: String::new(),
            last_case: false,
            search_synced_raw: None,
            raw_search_dirty: false,
            scroll_to_block: None,
            last_show_outline: false,
            last_pane_was_narrow: None,
            outline_collapsed_for_narrow: false,
            active_outline_idx: None,
            outline_follow_idx: None,
            outline_click_locked: false,
            outline_click_lock_y: None,
        };

        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                viewer.error = Some(format!("无法读取 Markdown 文件: {}", e));
                return viewer;
            }
        };
        viewer.file_size = bytes.len() as u64;
        viewer.encoding = DetectedEncoding::detect(&bytes);
        let text = viewer.encoding.decode_full(&bytes);
        let base_dir = path.parent().map(|p| p.to_path_buf());
        let blocks = parse_markdown_blocks(&text, base_dir.as_deref());
        let outline: Vec<(usize, u8, String)> = blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, b)| match b {
                MdBlock::Heading { level, spans } if *level <= 6 => {
                    let title = normalize_outline_title(spans);
                    if title.is_empty() {
                        None
                    } else {
                        Some((idx, *level, title))
                    }
                }
                _ => None,
            })
            .collect();
        viewer.show_outline = outline.len() >= 3;
        viewer.last_show_outline = viewer.show_outline;
        viewer.active_outline_idx = (!outline.is_empty()).then_some(0);
        viewer.outline = outline;
        viewer.block_search_corpus = blocks
            .iter()
            .map(|b| {
                let raw = b.plain_text();
                let lower = raw.to_lowercase();
                BlockSearchText { raw, lower }
            })
            .collect();
        viewer.blocks = blocks;

        // Kick off async loading of any referenced local images immediately!
        let embed_paths: Vec<PathBuf> = viewer
            .blocks
            .iter()
            .filter_map(|b| match b {
                MdBlock::Image {
                    resolved_path: Some(img_path),
                    ..
                } => Some(img_path.clone()),
                _ => None,
            })
            .collect();
        for img_path in embed_paths {
            viewer.request_embed_image(img_path, ctx.clone());
        }

        viewer
    }

    pub fn cancel_background(&mut self) {
        if let Some(raw) = &mut self.raw_viewer {
            raw.cancel_background();
        }
    }

    pub fn toggle_raw(&mut self, ctx: &Context) {
        self.show_raw = !self.show_raw;
        // Invalidate search caches across both modes so Switching Reading <-> Raw
        // always recomputes accurate match counts and clears stale highlights.
        self.clear_all_search(ctx);
        self.search_synced_raw = None;
        if self.show_raw && self.raw_viewer.is_none() {
            self.raw_viewer = Some(TextViewer::open(self.path.clone(), Some(ctx.clone())));
        }
        ctx.request_repaint();
    }

    pub fn zoom_scale(&mut self, delta: f32) {
        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                raw.zoom_font(delta * 10.0);
            }
        } else {
            self.font_scale = (self.font_scale + delta).clamp(0.7, 2.2);
        }
    }

    pub fn reset_scale(&mut self) {
        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                raw.reset_font();
            }
        } else {
            self.font_scale = 1.0;
        }
    }

    /// Unified zoom percentage for the active mode (used by main toolbar & status bar).
    pub fn zoom_percent(&self) -> f32 {
        if self.show_raw {
            self.raw_viewer
                .as_ref()
                .map_or(100.0, TextViewer::zoom_percent)
        } else {
            self.font_scale * 100.0
        }
    }

    fn request_embed_image(&mut self, img_path: PathBuf, ctx: Option<Context>) {
        if self.requested_images.contains(&img_path) {
            return;
        }
        self.requested_images.insert(img_path.clone());
        self.images.insert(img_path.clone(), EmbedImgState::Loading);
        let tx = self.img_tx.clone();
        std::thread::Builder::new()
            .name("peekview-md-img".to_string())
            .spawn(move || {
                match decode_static_rgba_for_embed(&img_path, 2400) {
                    Ok((w, h, rgba)) => {
                        let _ = tx.send(EmbedImgEvent::Loaded {
                            path: img_path,
                            w,
                            h,
                            rgba,
                        });
                    }
                    Err(error) => {
                        let _ = tx.send(EmbedImgEvent::Failed {
                            path: img_path,
                            error,
                        });
                    }
                }
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .ok();
    }

    fn clear_reading_search(&mut self) {
        self.matched_blocks.clear();
        self.active_match = 0;
        self.last_query.clear();
        self.last_case = false;
        if matches!(
            self.scroll_to_block,
            Some(ScrollRequest {
                kind: ScrollTargetKind::Search,
                ..
            })
        ) {
            self.scroll_to_block = None;
        }
    }

    fn clear_raw_search(&mut self, ctx: &Context) {
        if self.raw_search_dirty {
            if let Some(raw) = &mut self.raw_viewer {
                // Passing an empty SearchState cancels any background search thread in
                // TextViewer and clears its cached hits/highlights without modifying text.rs.
                let mut empty = SearchState::default();
                raw.trigger_search(&mut empty, ctx);
            }
            self.raw_search_dirty = false;
        }
    }

    fn clear_all_search(&mut self, ctx: &Context) {
        self.clear_reading_search();
        self.clear_raw_search(ctx);
    }

    /// Keep search results and highlights synchronized with the active mode (Reading vs Raw),
    /// and immediately clear stale highlights when the search bar closes or its query is emptied.
    fn sync_search(&mut self, search: &mut SearchState, ctx: &Context) {
        if !search.open {
            self.clear_all_search(ctx);
            search.reset_results();
            self.search_synced_raw = Some(self.show_raw);
            return;
        }
        self.trigger_search(search, ctx);
    }

    pub fn poll(&mut self, ctx: &Context, search: &mut SearchState) -> bool {
        let mut active = false;
        while let Ok(evt) = self.img_rx.try_recv() {
            match evt {
                EmbedImgEvent::Loaded { path, w, h, rgba } => {
                    let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                    let tex = ctx.load_texture(
                        format!("md_img_{}", path.display()),
                        ci,
                        TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
                    );
                    self.images.insert(
                        path,
                        EmbedImgState::Ready(tex, Vec2::new(w as f32, h as f32)),
                    );
                    ctx.request_repaint();
                }
                EmbedImgEvent::Failed { path, error } => {
                    self.images.insert(path, EmbedImgState::Failed(error));
                }
            }
        }
        self.sync_search(search, ctx);
        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                active |= raw.poll(search);
            }
        }
        active
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, ctx: &Context) {
        // Detect Reading <-> Raw mode switches (including direct `show_raw` flips) so
        // the new mode never reuses stale match counts or leaves the other mode's hits behind.
        if self.search_synced_raw != Some(self.show_raw) {
            self.clear_all_search(ctx);
            search.reset_results();
            self.search_synced_raw = Some(self.show_raw);
        }

        if search.query.is_empty() {
            self.clear_all_search(ctx);
            search.reset_results();
            return;
        }

        if self.show_raw {
            if self.raw_viewer.is_none() {
                self.raw_viewer = Some(TextViewer::open(self.path.clone(), Some(ctx.clone())));
            }
            if let Some(raw) = &mut self.raw_viewer {
                raw.trigger_search(search, ctx);
                self.raw_search_dirty = true;
            }
            return;
        }

        if search.query == self.last_query && search.case_sensitive == self.last_case {
            return;
        }
        self.last_query = search.query.clone();
        self.last_case = search.case_sensitive;
        self.matched_blocks.clear();
        self.active_match = 0;

        let query = search.query.as_str();
        let query_lower = if search.case_sensitive {
            String::new()
        } else {
            query.to_lowercase()
        };
        for (idx, corpus) in self.block_search_corpus.iter().enumerate() {
            if block_matches_query(corpus, query, &query_lower, search.case_sensitive) {
                self.matched_blocks.push(idx);
            }
        }
        search.total_matches = self.matched_blocks.len();
        search.searching = false;
        if !self.matched_blocks.is_empty() {
            search.current_match = 1;
            self.scroll_to_block = Some(ScrollRequest {
                block_idx: self.matched_blocks[0],
                kind: ScrollTargetKind::Search,
            });
            self.outline_click_locked = false;
            self.outline_click_lock_y = None;
        } else {
            search.current_match = 0;
        }
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
        if search.query.is_empty() {
            self.clear_all_search(ctx);
            search.reset_results();
            return;
        }
        let needs_resync = self.search_synced_raw != Some(self.show_raw)
            || (!self.show_raw
                && (search.query != self.last_query || search.case_sensitive != self.last_case));
        if needs_resync {
            self.trigger_search(search, ctx);
            return;
        }
        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                raw.jump_search_match(delta, search, ctx);
            }
            return;
        }
        if self.matched_blocks.is_empty() {
            return;
        }
        let len = self.matched_blocks.len() as isize;
        self.active_match = (self.active_match as isize + delta).rem_euclid(len) as usize;
        search.current_match = self.active_match + 1;
        self.scroll_to_block = Some(ScrollRequest {
            block_idx: self.matched_blocks[self.active_match],
            kind: ScrollTargetKind::Search,
        });
        self.outline_click_locked = false;
        self.outline_click_lock_y = None;
        ctx.request_repaint();
    }

    pub fn status_text(&self) -> String {
        format!(
            "{} · {} · {} · {:.0}%",
            if self.show_raw {
                "Markdown 原文"
            } else {
                "Markdown 阅读视图"
            },
            self.encoding.label,
            format_bytes(self.file_size),
            self.zoom_percent()
        )
    }

    /// Adapt `show_outline` when crossing between wide and narrow/split panes:
    /// - Entering narrow mode auto-collapses an open outline so it never crushes or covers text.
    /// - Explicitly opening `目录` (`Ctrl+B`) while narrow shows a non-full-width overlay drawer.
    /// - Widening back restores an outline that was auto-collapsed for narrow width.
    fn reconcile_outline_for_width(&mut self, is_narrow: bool) {
        let user_toggled = self.show_outline != self.last_show_outline;
        if user_toggled {
            self.outline_collapsed_for_narrow = false;
            if self.show_outline {
                self.outline_follow_idx = self.active_outline_idx;
            }
        }

        let entered_narrow = matches!(self.last_pane_was_narrow, None | Some(false)) && is_narrow;
        let left_narrow = self.last_pane_was_narrow == Some(true) && !is_narrow;

        if entered_narrow && !user_toggled && self.show_outline {
            self.show_outline = false;
            self.outline_collapsed_for_narrow = true;
        } else if left_narrow
            && !user_toggled
            && !self.show_outline
            && self.outline_collapsed_for_narrow
        {
            self.show_outline = true;
            self.outline_collapsed_for_narrow = false;
            self.outline_follow_idx = self.active_outline_idx;
        }

        self.last_pane_was_narrow = Some(is_narrow);
        self.last_show_outline = self.show_outline;
    }

    fn request_outline_jump(&mut self, o_idx: usize, b_idx: usize, ctx: &Context) {
        self.scroll_to_block = Some(ScrollRequest {
            block_idx: b_idx,
            kind: ScrollTargetKind::Outline,
        });
        self.active_outline_idx = Some(o_idx);
        self.outline_click_locked = true;
        self.outline_click_lock_y = None;
        ctx.request_repaint();
    }

    fn render_outline_contents(
        &mut self,
        ui: &mut Ui,
        tp: &ThemePalette,
        jump_target: &mut Option<(usize, usize)>,
        close_outline: &mut bool,
        is_overlay: bool,
    ) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (ic_r, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
            crate::ui_kit::draw_icon(
                ui.painter(),
                ic_r.center(),
                13.0,
                crate::ui_kit::Icon::Outline,
                tp.accent,
            );
            ui.label(RichText::new("文档目录").size(12.5).strong().color(tp.text));
            if ui.available_width() > 64.0 {
                ui.label(
                    RichText::new(format!("({})", self.outline.len()))
                        .size(11.2)
                        .color(tp.muted),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if crate::ui_kit::close_circle_button(ui, tp, 20.0, "收起目录 (Ctrl+B)").clicked()
                {
                    *close_outline = true;
                }
            });
        });
        ui.add_space(6.0);
        let line_r = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [
                Pos2::new(line_r.min.x, line_r.min.y),
                Pos2::new(line_r.max.x, line_r.min.y),
            ],
            Stroke::new(1.0, tp.divider),
        );
        ui.add_space(6.0);

        let follow_idx = self.outline_follow_idx.take();
        let min_level = self
            .outline
            .iter()
            .map(|(_, lvl, _)| *lvl)
            .min()
            .unwrap_or(1);

        ScrollArea::vertical()
            .id_salt(("md_outline_scroll", &self.path))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (o_idx, (b_idx, lvl, title)) in self.outline.iter().enumerate() {
                    let rel_depth = lvl.saturating_sub(min_level);
                    let row_w = ui.available_width().max(1.0);
                    let indent = outline_item_indent(rel_depth, row_w);
                    let row_h = if rel_depth == 0 { 26.0 } else { 24.0 };
                    let (row_r, resp) =
                        ui.allocate_exact_size(Vec2::new(row_w, row_h), egui::Sense::click());
                    let is_active = self.active_outline_idx == Some(o_idx);

                    let mut elided = false;
                    if ui.is_rect_visible(row_r) {
                        if is_active {
                            ui.painter().rect_filled(
                                row_r,
                                CornerRadius::same(5),
                                tp.active_pill_bg,
                            );
                            let bar = Rect::from_min_max(
                                Pos2::new(row_r.min.x + 1.0, row_r.min.y + 4.0),
                                Pos2::new(row_r.min.x + 3.5, row_r.max.y - 4.0),
                            );
                            ui.painter()
                                .rect_filled(bar, CornerRadius::same(2), tp.accent);
                        } else if resp.hovered() {
                            ui.painter()
                                .rect_filled(row_r, CornerRadius::same(5), tp.hover_fill);
                        }
                        if resp.hovered() {
                            ui.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }

                        let text_left = (row_r.min.x + 8.0 + indent).min(row_r.max.x - 12.0);
                        let text_right = (row_r.max.x - 6.0).max(text_left + 1.0);
                        let text_rect = Rect::from_min_max(
                            Pos2::new(text_left, row_r.min.y),
                            Pos2::new(text_right, row_r.max.y),
                        );
                        let font_size = match rel_depth {
                            0 => 12.6,
                            1 => 11.9,
                            _ => 11.4,
                        };
                        let text_color = if is_active {
                            tp.active_pill_text
                        } else if rel_depth == 0 {
                            tp.text
                        } else {
                            tp.muted
                        };
                        elided =
                            crate::ui_kit::text_line(ui, text_rect, title, font_size, text_color);
                        crate::ui_kit::focus_ring(ui, &resp, tp);
                    }

                    // Show the full heading on hover whenever narrow width elides a long title.
                    let resp = if elided {
                        resp.on_hover_text(title)
                    } else {
                        resp
                    };

                    if follow_idx == Some(o_idx) {
                        resp.scroll_to_me(if is_overlay {
                            Some(egui::Align::Center)
                        } else {
                            None
                        });
                    }
                    if resp.clicked() {
                        *jump_target = Some((o_idx, *b_idx));
                        if is_overlay {
                            *close_outline = true;
                        }
                    }
                }
            });
    }

    /// Render Markdown Reading View (with optional outline sidebar) or Raw Source.
    /// Returns `Some(path)` if the user clicks an embedded local image to inspect it in full Image Viewer.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        search: &mut SearchState,
        wheel: ModifierWheel,
    ) -> Option<PathBuf> {
        let ctx = ui.ctx().clone();
        let tp = theme.palette();
        self.sync_search(search, &ctx);

        if let Some(err) = &self.error {
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return None;
        }

        if self.show_raw {
            if self.raw_viewer.is_none() {
                self.raw_viewer = Some(TextViewer::open(self.path.clone(), Some(ctx.clone())));
            }
            if let Some(raw) = &mut self.raw_viewer {
                raw.ui(ui, theme, search, wheel);
            }
            self.has_rendered = true;
            return None;
        }

        let pane_rect = ui.available_rect_before_wrap();
        let pane_w = pane_rect.width();
        let outline_layout = compute_outline_layout(pane_w);
        if pane_w >= 60.0 && !self.outline.is_empty() {
            self.reconcile_outline_for_width(matches!(
                outline_layout,
                OutlineLayout::Overlay { .. }
            ));
        }

        let mut outline_jump: Option<(usize, usize)> = None;
        let mut close_outline = false;
        let show_outline_now = self.show_outline && !self.outline.is_empty() && pane_w >= 60.0;

        // Wide / comfortable split panes: render docked left outline with width strictly bounded
        // so the sidebar never crowds out or consumes the full pane width.
        if show_outline_now
            && let OutlineLayout::Docked {
                min_w,
                default_w,
                max_w,
            } = outline_layout
        {
            egui::Panel::left(("md_outline_sidebar", &self.path))
                .resizable(true)
                .default_size(default_w)
                .size_range(min_w..=max_w)
                .frame(
                    Frame::NONE
                        .fill(tp.sidebar_bg)
                        .inner_margin(Margin::symmetric(10, 10))
                        .stroke(Stroke::new(1.0, tp.border)),
                )
                .show(ui, |ui| {
                    self.render_outline_contents(
                        ui,
                        &tp,
                        &mut outline_jump,
                        &mut close_outline,
                        false,
                    );
                });
            if let Some((o_idx, b_idx)) = outline_jump.take() {
                self.request_outline_jump(o_idx, b_idx, &ctx);
            }
        }

        let mut clicked_embed_image: Option<PathBuf> = None;

        // Alt+Wheel zooms reading scale cleanly across Markdown reading view.
        if wheel.zoom_delta.abs() > 0.1 && ui.rect_contains_pointer(ui.max_rect()) {
            self.zoom_scale(wheel.zoom_delta * 0.0022);
            ctx.request_repaint();
        }

        let palette = MdPalette::for_theme(theme);
        let scale = self.font_scale;
        let active_search = if search.open && !search.query.is_empty() {
            Some((search.query.as_str(), search.case_sensitive))
        } else {
            None
        };
        let active_block_idx = if active_search.is_some() {
            self.matched_blocks.get(self.active_match).copied()
        } else {
            None
        };
        let scroll_target = self.scroll_to_block.take();
        let mut heading_tops: Vec<(usize, f32)> = Vec::with_capacity(self.outline.len());
        let mut next_outline_pos = 0usize;
        let mut viewport_top = pane_rect.top();

        let scroll_out = ScrollArea::vertical()
            .id_salt(("md_read_scroll", &self.path))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                viewport_top = ui.clip_rect().top();
                let avail = ui.available_width();
                let (content_w, side_pad) = compute_reading_content_layout(avail, scale);

                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.add_space(side_pad);
                    ui.allocate_ui_with_layout(
                        Vec2::new(content_w, ui.available_height()),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_max_width(content_w);
                            ui.spacing_mut().item_spacing.y = 10.0 * scale;

                            for (b_idx, block) in self.blocks.iter().enumerate() {
                                let is_active_match = active_block_idx == Some(b_idx);
                                let block_search = if active_search.is_some()
                                    && self.matched_blocks.binary_search(&b_idx).is_ok()
                                {
                                    active_search
                                } else {
                                    None
                                };
                                let resp = match block {
                                    MdBlock::Heading { level, spans } => {
                                        let size = match level {
                                            1 => 28.0,
                                            2 => 22.5,
                                            3 => 18.5,
                                            4 => 16.0,
                                            _ => 14.5,
                                        } * scale;
                                        ui.add_space(if *level <= 2 { 10.0 } else { 4.0 });
                                        let job = build_spans_job(
                                            spans,
                                            size,
                                            true,
                                            content_w,
                                            &palette,
                                            block_search,
                                            is_active_match,
                                        );
                                        let r =
                                            ui.add(egui::Label::new(job).selectable(true).wrap());
                                        if *level <= 2 {
                                            ui.add(egui::Separator::default().spacing(6.0));
                                        }
                                        r
                                    }
                                    MdBlock::Paragraph { spans } => {
                                        let job = build_spans_job(
                                            spans,
                                            15.0 * scale,
                                            false,
                                            content_w,
                                            &palette,
                                            block_search,
                                            is_active_match,
                                        );
                                        ui.add(egui::Label::new(job).selectable(true).wrap())
                                    }
                                    MdBlock::BlockQuote { spans } => {
                                        let frame_resp = Frame::NONE
                                            .fill(palette.quote_bg)
                                            .inner_margin(Margin {
                                                left: 14,
                                                right: 12,
                                                top: 8,
                                                bottom: 8,
                                            })
                                            .corner_radius(CornerRadius::same(4))
                                            .show(ui, |ui| {
                                                let job = build_spans_job(
                                                    spans,
                                                    14.5 * scale,
                                                    false,
                                                    (content_w - 30.0).max(80.0),
                                                    &palette,
                                                    block_search,
                                                    is_active_match,
                                                );
                                                ui.add(
                                                    egui::Label::new(job).selectable(true).wrap(),
                                                );
                                            });
                                        let bar = Rect::from_min_max(
                                            frame_resp.response.rect.min,
                                            Pos2::new(
                                                frame_resp.response.rect.min.x + 3.5,
                                                frame_resp.response.rect.max.y,
                                            ),
                                        );
                                        ui.painter().rect_filled(bar, 1.5, palette.accent);
                                        frame_resp.response
                                    }
                                    MdBlock::ListItem(item) => {
                                        let indent = ((item.depth as f32) * 20.0)
                                            .min((content_w * 0.35).max(0.0));
                                        ui.horizontal_top(|ui| {
                                            ui.add_space(indent + 6.0);
                                            let bullet = if let Some(checked) = item.task_checked {
                                                if checked { "☑" } else { "☐" }.to_string()
                                            } else if let Some(n) = item.ordered_num {
                                                format!("{}.", n)
                                            } else {
                                                "•".to_string()
                                            };
                                            ui.label(
                                                RichText::new(bullet)
                                                    .size(15.0 * scale)
                                                    .color(palette.accent),
                                            );
                                            let w = (content_w - indent - 34.0).max(80.0);
                                            let job = build_spans_job(
                                                &item.spans,
                                                15.0 * scale,
                                                false,
                                                w,
                                                &palette,
                                                block_search,
                                                is_active_match,
                                            );
                                            ui.add(egui::Label::new(job).selectable(true).wrap());
                                        })
                                        .response
                                    }
                                    MdBlock::CodeBlock { lang, code } => {
                                        Frame::NONE
                                            .fill(palette.code_bg)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(Margin::same(10))
                                            .show(ui, |ui| {
                                                let inner_w = (content_w - 22.0).max(80.0);
                                                ui.set_max_width(inner_w);
                                                ui.horizontal(|ui| {
                                                    let tag = if lang.is_empty() {
                                                        "code"
                                                    } else {
                                                        lang.as_str()
                                                    };
                                                    ui.label(
                                                        RichText::new(tag)
                                                            .size(11.5 * scale)
                                                            .color(palette.muted),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if ui.small_button("复制").clicked() {
                                                                ui.ctx().copy_text(code.clone());
                                                            }
                                                        },
                                                    );
                                                });
                                                ScrollArea::horizontal()
                                                    .id_salt(("md_code", b_idx))
                                                    .max_width(inner_w)
                                                    .show(ui, |ui| {
                                                        let job = build_plain_job(
                                                            code,
                                                            FontId::monospace(13.2 * scale),
                                                            false,
                                                            f32::INFINITY,
                                                            palette.code_text,
                                                            &palette,
                                                            block_search,
                                                            is_active_match,
                                                        );
                                                        ui.add(
                                                            egui::Label::new(job)
                                                                .selectable(true)
                                                                .extend(),
                                                        );
                                                    });
                                            })
                                            .response
                                    }
                                    MdBlock::Table { headers, rows, .. } => {
                                        let num_cols = headers
                                            .len()
                                            .max(rows.iter().map(|r| r.len()).max().unwrap_or(0));
                                        let col_w = ((content_w - 24.0) / num_cols.max(1) as f32)
                                            .clamp(80.0, 320.0);
                                        Frame::NONE
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(5))
                                            .show(ui, |ui| {
                                                let inner_w = (content_w - 4.0).max(80.0);
                                                ui.set_max_width(inner_w);
                                                ScrollArea::horizontal()
                                                    .id_salt(("md_tbl", b_idx))
                                                    .max_width(inner_w)
                                                    .show(ui, |ui| {
                                                        egui::Grid::new(("md_grid", b_idx))
                                                            .striped(true)
                                                            .spacing([12.0, 6.0])
                                                            .min_col_width(col_w.min(140.0))
                                                            .show(ui, |ui| {
                                                                for cell in headers {
                                                                    let job = build_spans_job(
                                                                        cell,
                                                                        13.5 * scale,
                                                                        true,
                                                                        col_w,
                                                                        &palette,
                                                                        block_search,
                                                                        is_active_match,
                                                                    );
                                                                    ui.add(
                                                                        egui::Label::new(job)
                                                                            .selectable(true)
                                                                            .wrap(),
                                                                    );
                                                                }
                                                                ui.end_row();
                                                                for row in rows {
                                                                    for cell in row {
                                                                        let job = build_spans_job(
                                                                            cell,
                                                                            13.5 * scale,
                                                                            false,
                                                                            col_w,
                                                                            &palette,
                                                                            block_search,
                                                                            is_active_match,
                                                                        );
                                                                        ui.add(
                                                                            egui::Label::new(job)
                                                                                .selectable(true)
                                                                                .wrap(),
                                                                        );
                                                                    }
                                                                    ui.end_row();
                                                                }
                                                            });
                                                    });
                                            })
                                            .response
                                    }
                                    MdBlock::Image {
                                        alt,
                                        raw_url,
                                        resolved_path,
                                    } => {
                                        Frame::NONE
                                            .fill(palette.code_bg)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(Margin::same(8))
                                            .show(ui, |ui| {
                                                let img_inner_w = (content_w - 20.0).max(80.0);
                                                ui.set_max_width(img_inner_w);
                                                if let Some(p) = resolved_path {
                                                    match self.images.get(p) {
                                                        Some(EmbedImgState::Ready(tex, sz)) => {
                                                            let ratio = (img_inner_w
                                                                / sz.x.max(1.0))
                                                            .min(1.0);
                                                            let disp = *sz * ratio;
                                                            let img_resp = ui
                                                                .add(
                                                                    egui::Image::new((
                                                                        tex.id(),
                                                                        disp,
                                                                    ))
                                                                    .sense(egui::Sense::click()),
                                                                )
                                                                .on_hover_text(
                                                                    "点击在图片查看器中放大查看",
                                                                );
                                                            if img_resp.hovered() {
                                                                ui.set_cursor_icon(
                                                                    egui::CursorIcon::PointingHand,
                                                                );
                                                            }
                                                            if img_resp.clicked() {
                                                                clicked_embed_image =
                                                                    Some(p.clone());
                                                            }
                                                        }
                                                        Some(EmbedImgState::Loading) | None => {
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "正在加载图片: {}",
                                                                    raw_url
                                                                ))
                                                                .color(palette.muted),
                                                            );
                                                        }
                                                        Some(EmbedImgState::Failed(err)) => {
                                                            ui.colored_label(
                                                                Color32::from_rgb(230, 120, 120),
                                                                format!(
                                                                    "图片加载失败 ({}): {}",
                                                                    raw_url, err
                                                                ),
                                                            );
                                                        }
                                                    }
                                                } else {
                                                    let label_txt = format!(
                                                        "[外部/未定位图片] {} ({})",
                                                        alt, raw_url
                                                    );
                                                    let job = build_plain_job(
                                                        &label_txt,
                                                        FontId::proportional(13.0 * scale),
                                                        false,
                                                        img_inner_w,
                                                        palette.muted,
                                                        &palette,
                                                        block_search,
                                                        is_active_match,
                                                    );
                                                    ui.add(
                                                        egui::Label::new(job)
                                                            .selectable(true)
                                                            .wrap(),
                                                    );
                                                }
                                                if !alt.is_empty() {
                                                    let job = build_plain_job(
                                                        alt,
                                                        FontId::proportional(12.0 * scale),
                                                        true,
                                                        img_inner_w,
                                                        palette.muted,
                                                        &palette,
                                                        block_search,
                                                        is_active_match,
                                                    );
                                                    ui.add(
                                                        egui::Label::new(job)
                                                            .selectable(true)
                                                            .wrap(),
                                                    );
                                                }
                                            })
                                            .response
                                    }
                                    MdBlock::Rule => {
                                        ui.add(egui::Separator::default().spacing(12.0))
                                    }
                                };

                                if next_outline_pos < self.outline.len()
                                    && self.outline[next_outline_pos].0 == b_idx
                                {
                                    heading_tops.push((next_outline_pos, resp.rect.top()));
                                    next_outline_pos += 1;
                                }

                                if let Some(req) = scroll_target
                                    && req.block_idx == b_idx
                                {
                                    let (target_rect, align) = match req.kind {
                                        // Land outline headings cleanly near the top with breathing room.
                                        ScrollTargetKind::Outline => (
                                            Rect::from_min_max(
                                                Pos2::new(resp.rect.min.x, resp.rect.min.y - 12.0),
                                                resp.rect.max,
                                            ),
                                            egui::Align::TOP,
                                        ),
                                        ScrollTargetKind::Search => {
                                            (resp.rect, egui::Align::Center)
                                        }
                                    };
                                    ui.scroll_to_rect_animation(
                                        target_rect,
                                        Some(align),
                                        egui::style::ScrollAnimation::none(),
                                    );
                                    ctx.request_repaint();
                                }
                            }
                            ui.add_space(40.0);
                        },
                    );
                });
            });

        // Update scroll-spy active heading, preserving an explicit outline click until the
        // user manually scrolls (so clicking a short heading near the bottom stays highlighted).
        let scroll_y = scroll_out.state.clamped_offset().y;
        if scroll_target.is_none() {
            if self.outline_click_locked {
                match self.outline_click_lock_y {
                    None => self.outline_click_lock_y = Some(scroll_y),
                    Some(lock_y) if (scroll_y - lock_y).abs() > 4.0 => {
                        self.outline_click_locked = false;
                        self.outline_click_lock_y = None;
                    }
                    Some(_) => {}
                }
            }
            if !self.outline_click_locked
                && let Some(new_active) = active_outline_index(&heading_tops, viewport_top)
                && self.active_outline_idx != Some(new_active)
            {
                self.active_outline_idx = Some(new_active);
                self.outline_follow_idx = Some(new_active);
            }
        }

        // Narrow window / tight split pane: render outline as a non-full-width overlay drawer
        // bounded strictly inside this pane, leaving a clickable scrim strip on the right.
        if show_outline_now && let OutlineLayout::Overlay { width: overlay_w } = outline_layout {
            let drawer_w = overlay_w.min(pane_rect.width());
            let scrim_w = (pane_rect.width() - drawer_w).max(0.0);
            let area_id = ui.scope_id().with(("md_outline_overlay", &self.path));
            egui::Area::new(area_id)
                .order(egui::Order::Middle)
                .movable(false)
                .fixed_pos(pane_rect.min)
                .constrain_to(pane_rect)
                .show(&ctx, |ui| {
                    ui.set_clip_rect(pane_rect);
                    ui.set_min_size(pane_rect.size());
                    ui.set_max_size(pane_rect.size());
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    ui.horizontal_top(|ui| {
                        Frame::NONE
                            .fill(tp.sidebar_bg)
                            .inner_margin(Margin::symmetric(10, 10))
                            .stroke(Stroke::new(1.0, tp.border))
                            .shadow(egui::Shadow {
                                offset: [6, 0],
                                blur: 18,
                                spread: 0,
                                color: tp.shadow_color,
                            })
                            .show(ui, |ui| {
                                let inner_w = (drawer_w - 22.0).max(60.0);
                                let inner_h = (pane_rect.height() - 22.0).max(40.0);
                                ui.set_min_size(Vec2::new(inner_w, inner_h));
                                ui.set_max_size(Vec2::new(inner_w, inner_h));
                                self.render_outline_contents(
                                    ui,
                                    &tp,
                                    &mut outline_jump,
                                    &mut close_outline,
                                    true,
                                );
                            });

                        if scrim_w > 1.0 {
                            let (scrim_r, scrim_resp) = ui.allocate_exact_size(
                                Vec2::new(scrim_w, pane_rect.height()),
                                egui::Sense::click(),
                            );
                            let scrim_col = if theme.is_dark() {
                                Color32::from_rgba_unmultiplied(0, 0, 0, 90)
                            } else {
                                Color32::from_rgba_unmultiplied(15, 23, 42, 34)
                            };
                            ui.painter().rect_filled(scrim_r, 0.0, scrim_col);
                            if scrim_resp.clicked() {
                                close_outline = true;
                            }
                        }
                    });
                });

            if let Some((o_idx, b_idx)) = outline_jump.take() {
                self.request_outline_jump(o_idx, b_idx, &ctx);
            }
        }

        if close_outline {
            self.show_outline = false;
            self.last_show_outline = false;
            self.outline_collapsed_for_narrow = false;
            ctx.request_repaint();
        }

        self.has_rendered = true;
        clicked_embed_image
    }
}

struct MdPalette {
    text: Color32,
    muted: Color32,
    accent: Color32,
    link: Color32,
    code_bg: Color32,
    code_text: Color32,
    quote_bg: Color32,
    border: Color32,
    hit_bg: Color32,
    hit_fg: Color32,
    active_hit_bg: Color32,
    active_hit_fg: Color32,
}

impl MdPalette {
    fn for_theme(theme: AppTheme) -> Self {
        let p = theme.palette();
        let (hit_bg, hit_fg, active_hit_bg, active_hit_fg) = if theme.is_dark() {
            (
                Color32::from_rgba_unmultiplied(250, 204, 21, 78),
                p.text,
                Color32::from_rgba_unmultiplied(249, 146, 38, 225),
                Color32::from_rgb(16, 18, 24),
            )
        } else {
            (
                Color32::from_rgba_unmultiplied(250, 204, 21, 110),
                Color32::from_rgb(20, 24, 32),
                Color32::from_rgba_unmultiplied(249, 115, 22, 175),
                Color32::from_rgb(20, 24, 32),
            )
        };
        Self {
            text: p.text,
            muted: p.muted,
            accent: p.accent,
            link: p.link,
            code_bg: p.code_bg,
            code_text: p.text,
            quote_bg: p.quote_bg,
            border: p.border,
            hit_bg,
            hit_fg,
            active_hit_bg,
            active_hit_fg,
        }
    }
}

fn block_matches_query(
    corpus: &BlockSearchText,
    query: &str,
    query_lower: &str,
    case_sensitive: bool,
) -> bool {
    if query.is_empty() {
        return false;
    }
    if case_sensitive {
        corpus.raw.contains(query)
    } else {
        corpus.lower.contains(query_lower)
    }
}

/// Find all non-overlapping UTF-8 byte ranges `(start, end)` matching `query` in `text`.
/// Respects `case_sensitive` and always returns valid UTF-8 char boundaries for CJK/Unicode.
fn find_match_ranges(text: &str, query: &str, case_sensitive: bool) -> Vec<(usize, usize)> {
    if text.is_empty() || query.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    if case_sensitive {
        let mut start = 0usize;
        while let Some(rel) = text[start..].find(query) {
            let bs = start + rel;
            let be = bs + query.len();
            ranges.push((bs, be));
            start = be;
        }
        return ranges;
    }

    let needle_chars: Vec<char> = query.to_lowercase().chars().collect();
    let nlen = needle_chars.len();
    if nlen == 0 {
        return ranges;
    }

    let mut lower_chars: Vec<char> = Vec::with_capacity(text.len());
    let mut lower_spans: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (byte_start, ch) in text.char_indices() {
        let byte_end = byte_start + ch.len_utf8();
        for lc in ch.to_lowercase() {
            lower_chars.push(lc);
            lower_spans.push((byte_start, byte_end));
        }
    }

    if lower_chars.len() < nlen {
        return ranges;
    }

    let mut i = 0usize;
    while i + nlen <= lower_chars.len() {
        if lower_chars[i..i + nlen] == needle_chars[..] {
            let bs = lower_spans[i].0;
            let be = lower_spans[i + nlen - 1].1;
            ranges.push((bs, be));
            i += nlen;
            while i < lower_spans.len() && lower_spans[i].0 < be {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    ranges
}

fn highlight_format(base: &TextFormat, pal: &MdPalette, is_active_match: bool) -> TextFormat {
    let mut hi = base.clone();
    if is_active_match {
        hi.background = pal.active_hit_bg;
        hi.color = pal.active_hit_fg;
    } else {
        hi.background = pal.hit_bg;
        hi.color = pal.hit_fg;
    }
    hi
}

fn build_spans_job(
    spans: &[StyledSpan],
    font_size: f32,
    force_heading: bool,
    wrap_width: f32,
    pal: &MdPalette,
    search: Option<(&str, bool)>,
    is_active_match: bool,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;

    // Match against concatenated span text so queries spanning inline styles (e.g. bold + plain)
    // highlight only the exact matched characters instead of the entire span.
    let matches = if let Some((query, case_sensitive)) = search {
        let full_text: String = spans.iter().map(|s| s.text.as_str()).collect();
        find_match_ranges(&full_text, query, case_sensitive)
    } else {
        Vec::new()
    };

    let mut span_offset = 0usize;
    let mut match_idx = 0usize;

    for sp in spans {
        let mut fmt = TextFormat {
            font_id: if sp.code {
                FontId::monospace((font_size * 0.9).max(11.0))
            } else {
                FontId::proportional(font_size)
            },
            color: if sp.link.is_some() {
                pal.link
            } else if sp.code {
                pal.code_text
            } else {
                pal.text
            },
            italics: sp.italic,
            underline: if sp.link.is_some() {
                Stroke::new(1.0, pal.link)
            } else {
                Stroke::NONE
            },
            strikethrough: if sp.strike {
                Stroke::new(1.2, pal.muted)
            } else {
                Stroke::NONE
            },
            background: if sp.code {
                pal.code_bg
            } else {
                Color32::TRANSPARENT
            },
            ..Default::default()
        };
        if force_heading || sp.bold {
            // Subtle brightness emphasis since egui shares a single weight per font family.
            fmt.color = if sp.link.is_some() {
                pal.link
            } else {
                pal.text
            };
        }

        let span_start = span_offset;
        let span_end = span_start + sp.text.len();
        span_offset = span_end;

        if matches.is_empty() || sp.text.is_empty() {
            job.append(&sp.text, 0.0, fmt);
            continue;
        }

        while match_idx < matches.len() && matches[match_idx].1 <= span_start {
            match_idx += 1;
        }

        let hi = highlight_format(&fmt, pal, is_active_match);
        let mut cursor = span_start;
        let mut m = match_idx;
        while m < matches.len() && matches[m].0 < span_end {
            let hl_start = matches[m].0.max(span_start);
            let hl_end = matches[m].1.min(span_end);
            if hl_start > cursor {
                job.append(
                    &sp.text[(cursor - span_start)..(hl_start - span_start)],
                    0.0,
                    fmt.clone(),
                );
            }
            if hl_end > hl_start {
                job.append(
                    &sp.text[(hl_start - span_start)..(hl_end - span_start)],
                    0.0,
                    hi.clone(),
                );
                cursor = hl_end;
            }
            if matches[m].1 <= span_end {
                m += 1;
            } else {
                break;
            }
        }
        if cursor < span_end {
            job.append(&sp.text[(cursor - span_start)..], 0.0, fmt);
        }
        match_idx = m;
    }

    if job.is_empty() {
        job.append(
            " ",
            0.0,
            TextFormat::simple(FontId::proportional(font_size), pal.text),
        );
    }
    job
}

#[allow(clippy::too_many_arguments)]
fn build_plain_job(
    text: &str,
    font_id: FontId,
    italics: bool,
    wrap_width: f32,
    color: Color32,
    pal: &MdPalette,
    search: Option<(&str, bool)>,
    is_active_match: bool,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    let base = TextFormat {
        font_id,
        color,
        italics,
        ..Default::default()
    };
    let ranges = search
        .map(|(q, cs)| find_match_ranges(text, q, cs))
        .unwrap_or_default();
    if ranges.is_empty() {
        job.append(text, 0.0, base.clone());
    } else {
        let hi = highlight_format(&base, pal, is_active_match);
        let mut cursor = 0usize;
        for (s, e) in ranges {
            if s > cursor {
                job.append(&text[cursor..s], 0.0, base.clone());
            }
            if e > s {
                job.append(&text[s..e], 0.0, hi.clone());
                cursor = e;
            }
        }
        if cursor < text.len() {
            job.append(&text[cursor..], 0.0, base.clone());
        }
    }
    if job.is_empty() {
        job.append(" ", 0.0, base);
    }
    job
}

fn normalize_outline_title(spans: &[StyledSpan]) -> String {
    let raw: String = spans.iter().map(|s| s.text.as_str()).collect();
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn compute_outline_layout(pane_w: f32) -> OutlineLayout {
    let pane_w = pane_w.max(1.0);
    if pane_w >= OUTLINE_DOCK_MIN_PANE_W {
        let max_w = (pane_w * 0.34)
            .min(pane_w - OUTLINE_MIN_CONTENT_W)
            .clamp(OUTLINE_DOCK_MIN_W, OUTLINE_DOCK_MAX_W);
        let min_w = OUTLINE_DOCK_MIN_W.min(max_w);
        let default_w = (pane_w * 0.22).clamp(176.0, 220.0).clamp(min_w, max_w);
        OutlineLayout::Docked {
            min_w,
            default_w,
            max_w,
        }
    } else {
        // Keep the overlay drawer narrower than the pane so the user retains spatial context
        // and can dismiss it by clicking the remaining document strip.
        let target = (pane_w * 0.72).clamp(140.0, 260.0);
        let max_overlay = (pane_w - 36.0).max(pane_w * 0.78).min(pane_w * 0.82);
        let width = target.min(max_overlay).max(1.0);
        OutlineLayout::Overlay { width }
    }
}

fn compute_reading_content_layout(avail_w: f32, scale: f32) -> (f32, f32) {
    let avail = avail_w.max(1.0);
    let min_margin = if avail < 420.0 { 12.0 } else { 20.0 };
    let max_fit = (avail - min_margin * 2.0).max(120.0).min(avail);
    let ideal_max = (860.0 * scale.clamp(1.0, 1.35)).min(1040.0);
    let content_w = max_fit.min(ideal_max);
    let side_pad =
        ((avail - content_w) * 0.5).max(if avail >= content_w + 4.0 { 2.0 } else { 0.0 });
    (content_w, side_pad)
}

fn outline_item_indent(rel_depth: u8, row_w: f32) -> f32 {
    let step = if row_w < 175.0 { 9.0 } else { 12.0 };
    let max_indent = (row_w * 0.30).max(0.0);
    ((rel_depth as f32) * step).min(max_indent)
}

fn active_outline_index(heading_tops: &[(usize, f32)], viewport_top: f32) -> Option<usize> {
    if heading_tops.is_empty() {
        return None;
    }
    let threshold = viewport_top + 40.0;
    let mut active = heading_tops[0].0;
    for &(o_idx, top) in heading_tops {
        if top <= threshold {
            active = o_idx;
        } else {
            break;
        }
    }
    Some(active)
}

fn resolve_local_image_path(base_dir: Option<&Path>, raw_url: &str) -> Option<PathBuf> {
    let trimmed = raw_url.trim().trim_matches(|c| c == '<' || c == '>');
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
    {
        return None;
    }
    let no_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let decoded = percent_decode(no_query);
    let candidate = PathBuf::from(&decoded);
    if candidate.is_absolute() {
        return Some(candidate);
    }
    base_dir.map(|d| d.join(candidate))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_markdown_blocks(input: &str, base_dir: Option<&Path>) -> Vec<MdBlock> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);

    let parser = Parser::new_ext(input, opts);

    let mut blocks: Vec<MdBlock> = Vec::new();
    let mut cur_spans: Vec<StyledSpan> = Vec::new();
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut link: Option<String> = None;

    let mut heading_level: Option<u8> = None;
    let mut in_blockquote = false;
    let mut in_code_block: Option<(String, String)> = None;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_list_item = false;
    let mut cur_task: Option<bool> = None;
    let mut cur_item_num: Option<u64> = None;

    // Image state
    let mut in_image: Option<(String, String)> = None; // (raw_url, alt_acc)

    // Table state
    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_headers: Vec<Vec<StyledSpan>> = Vec::new();
    let mut table_rows: Vec<Vec<Vec<StyledSpan>>> = Vec::new();
    let mut cur_row: Vec<Vec<StyledSpan>> = Vec::new();

    let flush_spans = |spans: &mut Vec<StyledSpan>,
                       blocks: &mut Vec<MdBlock>,
                       in_blockquote: bool,
                       in_list_item: bool,
                       list_depth: usize,
                       cur_item_num: &mut Option<u64>,
                       cur_task: &mut Option<bool>| {
        if spans.is_empty() {
            return;
        }
        let taken = std::mem::take(spans);
        if in_list_item {
            blocks.push(MdBlock::ListItem(MdListItem {
                depth: list_depth.saturating_sub(1),
                ordered_num: cur_item_num.take(),
                task_checked: cur_task.take(),
                spans: taken,
            }));
        } else if in_blockquote {
            blocks.push(MdBlock::BlockQuote { spans: taken });
        } else {
            blocks.push(MdBlock::Paragraph { spans: taken });
        }
    };

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    heading_level = Some(level as u8);
                    cur_spans.clear();
                }
                Tag::Paragraph => {
                    if !in_list_item {
                        cur_spans.clear();
                    }
                }
                Tag::BlockQuote(_) => {
                    in_blockquote = true;
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    in_code_block = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    flush_spans(
                        &mut cur_spans,
                        &mut blocks,
                        in_blockquote,
                        in_list_item,
                        list_stack.len(),
                        &mut cur_item_num,
                        &mut cur_task,
                    );
                    list_stack.push(start);
                }
                Tag::Item => {
                    in_list_item = true;
                    cur_task = None;
                    cur_item_num = list_stack.last_mut().and_then(|opt| {
                        opt.map(|n| {
                            *opt = Some(n + 1);
                            n
                        })
                    });
                    cur_spans.clear();
                }
                Tag::Strong => bold = true,
                Tag::Emphasis => italic = true,
                Tag::Strikethrough => strike = true,
                Tag::Link { dest_url, .. } => link = Some(dest_url.to_string()),
                Tag::Image { dest_url, .. } => {
                    // Flush any text preceding the image so the image renders cleanly as its own block.
                    flush_spans(
                        &mut cur_spans,
                        &mut blocks,
                        in_blockquote,
                        in_list_item,
                        list_stack.len(),
                        &mut cur_item_num,
                        &mut cur_task,
                    );
                    in_image = Some((dest_url.to_string(), String::new()));
                }
                Tag::Table(_aligns) => {
                    in_table = true;
                    table_headers.clear();
                    table_rows.clear();
                }
                Tag::TableHead => {
                    in_table_head = true;
                    cur_row.clear();
                }
                Tag::TableRow => {
                    cur_row.clear();
                }
                Tag::TableCell => {
                    cur_spans.clear();
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    if let Some(level) = heading_level.take() {
                        blocks.push(MdBlock::Heading {
                            level,
                            spans: std::mem::take(&mut cur_spans),
                        });
                    }
                }
                TagEnd::Paragraph => {
                    if !in_list_item && !in_table {
                        flush_spans(
                            &mut cur_spans,
                            &mut blocks,
                            in_blockquote,
                            false,
                            0,
                            &mut cur_item_num,
                            &mut cur_task,
                        );
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_spans(
                        &mut cur_spans,
                        &mut blocks,
                        true,
                        false,
                        0,
                        &mut cur_item_num,
                        &mut cur_task,
                    );
                    in_blockquote = false;
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, code)) = in_code_block.take() {
                        blocks.push(MdBlock::CodeBlock {
                            lang,
                            code: code.trim_end_matches('\n').to_owned(),
                        });
                    }
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                }
                TagEnd::Item => {
                    flush_spans(
                        &mut cur_spans,
                        &mut blocks,
                        in_blockquote,
                        true,
                        list_stack.len(),
                        &mut cur_item_num,
                        &mut cur_task,
                    );
                    in_list_item = false;
                }
                TagEnd::Strong => bold = false,
                TagEnd::Emphasis => italic = false,
                TagEnd::Strikethrough => strike = false,
                TagEnd::Link => link = None,
                TagEnd::Image => {
                    if let Some((raw_url, alt)) = in_image.take() {
                        let resolved_path = resolve_local_image_path(base_dir, &raw_url);
                        blocks.push(MdBlock::Image {
                            alt,
                            raw_url,
                            resolved_path,
                        });
                    }
                }
                TagEnd::TableCell => {
                    cur_row.push(std::mem::take(&mut cur_spans));
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    table_headers = std::mem::take(&mut cur_row);
                }
                TagEnd::TableRow => {
                    if in_table_head {
                        table_headers = std::mem::take(&mut cur_row);
                    } else {
                        table_rows.push(std::mem::take(&mut cur_row));
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                    blocks.push(MdBlock::Table {
                        headers: std::mem::take(&mut table_headers),
                        rows: std::mem::take(&mut table_rows),
                    });
                }
                _ => {}
            },
            Event::Text(t) => {
                if let Some((_, ref mut alt)) = in_image {
                    alt.push_str(&t);
                } else if let Some((_, ref mut code)) = in_code_block {
                    code.push_str(&t);
                } else {
                    cur_spans.push(StyledSpan {
                        text: t.to_string(),
                        bold,
                        italic,
                        strike,
                        code: false,
                        link: link.clone(),
                    });
                }
            }
            Event::Code(c) => {
                if let Some((_, ref mut alt)) = in_image {
                    alt.push_str(&c);
                } else {
                    cur_spans.push(StyledSpan {
                        text: c.to_string(),
                        bold,
                        italic,
                        strike,
                        code: true,
                        link: link.clone(),
                    });
                }
            }
            Event::SoftBreak => {
                if let Some((_, ref mut code)) = in_code_block {
                    code.push('\n');
                } else {
                    cur_spans.push(StyledSpan {
                        text: " ".to_string(),
                        bold,
                        italic,
                        strike,
                        code: false,
                        link: link.clone(),
                    });
                }
            }
            Event::HardBreak => {
                cur_spans.push(StyledSpan {
                    text: "\n".to_string(),
                    bold,
                    italic,
                    strike,
                    code: false,
                    link: link.clone(),
                });
            }
            Event::Rule => {
                blocks.push(MdBlock::Rule);
            }
            Event::TaskListMarker(checked) => {
                cur_task = Some(checked);
            }
            _ => {}
        }
    }

    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempMdFile(PathBuf);

    impl TempMdFile {
        fn new(content: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "peekview_md_test_{}_{}.md",
                std::process::id(),
                n
            ));
            std::fs::write(&path, content).expect("write temp markdown file");
            Self(path)
        }
    }

    impl Drop for TempMdFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn search_case_sensitive_blocks_and_highlights_match_consistently() {
        let tmp = TempMdFile::new(
            "# Alpha 标题\n\nalpha paragraph\n\n```rust\nlet Alpha = 1;\nlet alpha = 2;\n```\n\n| Col |\n| --- |\n| ALPHA |\n",
        );
        let ctx = Context::default();
        let mut viewer = MarkdownViewer::open(tmp.0.clone(), None);
        let mut search = SearchState {
            open: true,
            query: "Alpha".to_string(),
            case_sensitive: false,
            ..Default::default()
        };

        viewer.trigger_search(&mut search, &ctx);
        assert_eq!(viewer.matched_blocks.len(), 4);
        assert_eq!(search.total_matches, 4);
        assert_eq!(search.current_match, 1);

        // Enabling `Aa` must narrow block matches to exact-case occurrences only.
        search.case_sensitive = true;
        viewer.trigger_search(&mut search, &ctx);
        assert_eq!(viewer.matched_blocks.len(), 2);
        assert_eq!(search.total_matches, 2);
        assert_eq!(search.current_match, 1);

        // Substring highlight ranges respect `Aa` and preserve UTF-8 char boundaries for CJK+EN.
        let text = "中文Alpha与alpha及ALPHA";
        let cs = find_match_ranges(text, "Alpha", true);
        assert_eq!(cs.len(), 1);
        assert_eq!(&text[cs[0].0..cs[0].1], "Alpha");

        let ci = find_match_ranges(text, "Alpha", false);
        assert_eq!(ci.len(), 3);
        assert_eq!(&text[ci[0].0..ci[0].1], "Alpha");
        assert_eq!(&text[ci[1].0..ci[1].1], "alpha");
        assert_eq!(&text[ci[2].0..ci[2].1], "ALPHA");

        // `build_spans_job` highlights only the matched substring (including across styled spans)
        // and respects `Aa`.
        let pal = MdPalette::for_theme(AppTheme::Light);
        let spans = vec![
            StyledSpan {
                text: "Hello ".to_string(),
                bold: true,
                italic: true,
                strike: false,
                code: false,
                link: None,
            },
            StyledSpan {
                text: "World alpha".to_string(),
                bold: false,
                italic: false,
                strike: false,
                code: false,
                link: None,
            },
        ];
        let job_cs = build_spans_job(
            &spans,
            15.0,
            false,
            400.0,
            &pal,
            Some(("lo Wo", true)),
            true,
        );
        let hl_cs: Vec<&str> = job_cs
            .sections
            .iter()
            .filter(|s| s.format.background == pal.active_hit_bg)
            .map(|s| &job_cs.text[s.byte_range.start.0..s.byte_range.end.0])
            .collect();
        assert_eq!(hl_cs, vec!["lo ", "Wo"]);

        let job_miss = build_spans_job(
            &spans,
            15.0,
            false,
            400.0,
            &pal,
            Some(("Alpha", true)),
            false,
        );
        assert!(
            job_miss
                .sections
                .iter()
                .all(|s| s.format.background == Color32::TRANSPARENT)
        );

        let code_job = build_plain_job(
            "let Alpha = alpha;",
            FontId::monospace(13.0),
            false,
            f32::INFINITY,
            pal.code_text,
            &pal,
            Some(("Alpha", true)),
            true,
        );
        let code_hl: Vec<&str> = code_job
            .sections
            .iter()
            .filter(|s| s.format.background == pal.active_hit_bg)
            .map(|s| &code_job.text[s.byte_range.start.0..s.byte_range.end.0])
            .collect();
        assert_eq!(code_hl, vec!["Alpha"]);
    }

    #[test]
    fn mode_switch_and_search_close_clear_stale_results_and_allow_reopen() {
        let tmp = TempMdFile::new("# Heading\n\nfoo bar foo\n\nfoo again\n");
        let ctx = Context::default();
        let mut viewer = MarkdownViewer::open(tmp.0.clone(), None);
        let mut search = SearchState {
            open: true,
            query: "foo".to_string(),
            ..Default::default()
        };

        // Reading view counts matching blocks (2 blocks).
        viewer.sync_search(&mut search, &ctx);
        assert_eq!(search.total_matches, 2);
        assert_eq!(search.current_match, 1);
        assert!(!search.searching);

        // Switching to Raw resets stale reading results and runs raw search cleanly.
        viewer.toggle_raw(&ctx);
        viewer.sync_search(&mut search, &ctx);
        assert!(viewer.show_raw);
        assert!(viewer.matched_blocks.is_empty());
        assert!(viewer.raw_search_dirty);

        // Switching back to Reading with the SAME query recomputes reading matches cleanly
        // instead of keeping raw counts or `searching = true`.
        viewer.toggle_raw(&ctx);
        viewer.sync_search(&mut search, &ctx);
        assert!(!viewer.show_raw);
        assert_eq!(search.total_matches, 2);
        assert_eq!(search.current_match, 1);
        assert!(!search.searching);
        assert!(!viewer.raw_search_dirty);

        // Closing search and clearing query wipes cached hits & highlights, while keeping
        // any pending outline jump intact; reopening with the same query works immediately.
        viewer.scroll_to_block = Some(ScrollRequest {
            block_idx: 0,
            kind: ScrollTargetKind::Outline,
        });
        search.open = false;
        search.query.clear();
        viewer.sync_search(&mut search, &ctx);
        assert!(viewer.matched_blocks.is_empty());
        assert!(viewer.last_query.is_empty());
        assert_eq!(search.total_matches, 0);
        assert_eq!(search.current_match, 0);
        assert_eq!(
            viewer.scroll_to_block,
            Some(ScrollRequest {
                block_idx: 0,
                kind: ScrollTargetKind::Outline,
            })
        );

        search.open = true;
        search.query = "foo".to_string();
        viewer.sync_search(&mut search, &ctx);
        assert_eq!(search.total_matches, 2);
        assert_eq!(search.current_match, 1);
    }

    #[test]
    fn zoom_percent_and_status_text_share_single_source_across_modes() {
        let tmp = TempMdFile::new("# Zoom Test\n\nBody text.\n");
        let ctx = Context::default();
        let mut viewer = MarkdownViewer::open(tmp.0.clone(), None);

        assert!((viewer.zoom_percent() - 100.0).abs() < 0.01);
        assert!(viewer.status_text().contains("Markdown 阅读视图"));
        assert!(viewer.status_text().ends_with("· 100%"));

        viewer.zoom_scale(0.25);
        assert!((viewer.zoom_percent() - 125.0).abs() < 0.01);
        assert!(viewer.status_text().ends_with("· 125%"));

        // The raw text viewer starts at its own default size, independent of reading zoom.
        viewer.toggle_raw(&ctx);
        let expected_default_raw = 100.0;
        assert!((viewer.zoom_percent() - expected_default_raw).abs() < 0.01);
        assert!(viewer.status_text().contains("Markdown 原文"));
        assert!(
            viewer
                .status_text()
                .ends_with(&format!("· {:.0}%", expected_default_raw))
        );

        viewer.zoom_scale(0.725); // 14.5 pt + 7.25 pt = 150%
        assert!((viewer.zoom_percent() - 150.0).abs() < 0.01);
        assert!(viewer.status_text().ends_with("· 150%"));
    }

    #[test]
    fn outline_layout_adapts_for_narrow_and_split_without_filling_width() {
        // Wide & comfortable split panes use bounded docked sidebar.
        for pane_w in [1280.0_f32, 800.0, 638.0, 540.0] {
            match compute_outline_layout(pane_w) {
                OutlineLayout::Docked {
                    min_w,
                    default_w,
                    max_w,
                } => {
                    assert!(min_w <= default_w && default_w <= max_w);
                    assert!(max_w <= pane_w * 0.35 + 0.1);
                    assert!(pane_w - max_w >= OUTLINE_MIN_CONTENT_W - 0.1);
                }
                OutlineLayout::Overlay { .. } => panic!("expected Docked at {pane_w}"),
            }
        }

        // Narrow windows & tight split panes switch to non-full-width overlay drawer.
        for pane_w in [520.0_f32, 420.0, 320.0, 220.0, 140.0] {
            match compute_outline_layout(pane_w) {
                OutlineLayout::Overlay { width } => {
                    assert!(
                        width > 0.0 && width < pane_w,
                        "overlay filled pane at {pane_w}: {width}"
                    );
                    assert!(width <= pane_w * 0.82 + 0.1);
                }
                OutlineLayout::Docked { .. } => panic!("expected Overlay at {pane_w}"),
            }
        }

        // Reading content layout never overflows horizontally even on narrow/zoomed panes.
        for (avail, scale) in [(1200.0, 1.0), (600.0, 1.4), (360.0, 1.5), (220.0, 1.8)] {
            let (content_w, side_pad) = compute_reading_content_layout(avail, scale);
            assert!(content_w > 0.0);
            assert!(content_w + side_pad * 2.0 <= avail + 0.5);
        }

        // Long titles normalize whitespace and deep heading indents stay bounded.
        let spans = vec![StyledSpan {
            text: "第三章  超长中文与English\n混合标题   ".to_string(),
            bold: false,
            italic: false,
            strike: false,
            code: false,
            link: None,
        }];
        assert_eq!(
            normalize_outline_title(&spans),
            "第三章 超长中文与English 混合标题"
        );
        assert!(outline_item_indent(5, 150.0) <= 45.0);

        // Scroll-spy selects the latest heading near/above the top edge.
        let tops = vec![(0, -180.0), (1, 20.0), (2, 260.0)];
        assert_eq!(active_outline_index(&tops, 0.0), Some(1));
        assert_eq!(
            active_outline_index(&[(0, 120.0), (1, 300.0)], 0.0),
            Some(0)
        );
    }

    #[test]
    fn outline_auto_collapses_when_narrow_and_respects_manual_overlay_toggle() {
        let tmp = TempMdFile::new("# H1\n\n## H2\n\n### H3\n\n#### H4\n");
        let mut viewer = MarkdownViewer::open(tmp.0.clone(), None);
        assert!(viewer.show_outline);
        assert_eq!(viewer.outline.len(), 4);

        // Entering narrow pane auto-collapses so text isn't covered.
        viewer.reconcile_outline_for_width(true);
        assert!(!viewer.show_outline);

        // Widening back restores the auto-collapsed docked outline.
        viewer.reconcile_outline_for_width(false);
        assert!(viewer.show_outline);

        // Narrow again -> auto-collapses; user manually opens `目录` -> stays open as overlay.
        viewer.reconcile_outline_for_width(true);
        assert!(!viewer.show_outline);
        viewer.show_outline = true;
        viewer.reconcile_outline_for_width(true);
        assert!(viewer.show_outline);
    }

    #[test]
    fn headless_ui_renders_cleanly_across_themes_and_widths() {
        let tmp = TempMdFile::new(
            "# 第一章 非常非常长的中英文混合标题用来验证省略号与提示框\n\nParagraph with **Alpha** and alpha.\n\n## Section 2\n\n```rust\nfn Alpha() {}\n```\n\n### Section 3\n\n| A | B |\n| - | - |\n| Alpha | beta |\n",
        );
        let mut viewer = MarkdownViewer::open(tmp.0.clone(), None);
        let mut search = SearchState {
            open: true,
            query: "Alpha".to_string(),
            case_sensitive: true,
            ..Default::default()
        };

        for (theme, size, force_outline) in [
            (AppTheme::Light, Vec2::new(1100.0, 720.0), true),
            (AppTheme::EyeCare, Vec2::new(620.0, 680.0), true),
            (AppTheme::Dark, Vec2::new(360.0, 640.0), true),
        ] {
            let ctx = Context::default();
            viewer.show_outline = force_outline;
            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = viewer.ui(ui, theme, &mut search, ModifierWheel::default());
                });
            });
            out.textures_delta.clear();
            assert!(viewer.has_rendered);
        }
    }
}
