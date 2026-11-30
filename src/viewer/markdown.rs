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
use crate::theme::AppTheme;
use crate::viewer::{ModifierWheel, SearchState};
use crate::viewer::image::decode_static_rgba_for_embed;
use crate::viewer::text::TextViewer;
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Color32, ColorImage, Context, CornerRadius, FontId, Frame, Margin, Rect, RichText, ScrollArea,
    Stroke, TextFormat, TextureHandle, TextureOptions, Ui, Vec2, text::LayoutJob,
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
    fn plain_text_lower(&self) -> String {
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
                    s.push(' ');
                }
                for r in rows {
                    for c in r {
                        push_spans(&mut s, c);
                        s.push(' ');
                    }
                }
            }
            MdBlock::Image { alt, raw_url, .. } => {
                s.push_str(alt);
                s.push(' ');
                s.push_str(raw_url);
            }
            MdBlock::Rule => {}
        }
        s.to_lowercase()
    }
}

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
    block_search_corpus: Vec<String>,
    raw_viewer: Option<TextViewer>,

    // Async local relative image cache
    img_tx: Sender<EmbedImgEvent>,
    img_rx: Receiver<EmbedImgEvent>,
    images: HashMap<PathBuf, EmbedImgState>,
    requested_images: HashSet<PathBuf>,

    // Search state in Reading View
    matched_blocks: Vec<usize>,
    active_match: usize,
    last_query: String,
    last_case: bool,
    scroll_to_block: Option<usize>,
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
            scroll_to_block: None,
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
                MdBlock::Heading { level, spans } if *level <= 3 => {
                    let title: String = spans.iter().map(|s| s.text.as_str()).collect();
                    let trimmed = title.trim().to_owned();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some((idx, *level, trimmed))
                    }
                }
                _ => None,
            })
            .collect();
        viewer.show_outline = outline.len() >= 3;
        viewer.outline = outline;
        viewer.block_search_corpus = blocks.iter().map(|b| b.plain_text_lower()).collect();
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
        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                active |= raw.poll(search);
            }
        }
        active
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, ctx: &Context) {
        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                raw.trigger_search(search, ctx);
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

        if search.query.is_empty() {
            search.reset_results();
            return;
        }

        let q = search.query.to_lowercase();
        for (idx, corpus) in self.block_search_corpus.iter().enumerate() {
            if corpus.contains(&q) {
                self.matched_blocks.push(idx);
            }
        }
        search.total_matches = self.matched_blocks.len();
        search.searching = false;
        if !self.matched_blocks.is_empty() {
            search.current_match = 1;
            self.scroll_to_block = Some(self.matched_blocks[0]);
        } else {
            search.current_match = 0;
        }
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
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
        self.scroll_to_block = Some(self.matched_blocks[self.active_match]);
        ctx.request_repaint();
    }

    pub fn status_text(&self) -> String {
        format!(
            "{} · {} · {} · {:.0}%",
            if self.show_raw { "Markdown 原文" } else { "Markdown 阅读视图" },
            self.encoding.label,
            format_bytes(self.file_size),
            self.font_scale * 100.0
        )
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
        if search.open {
            self.trigger_search(search, &ctx);
        }

        if let Some(err) = &self.error {
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return None;
        }

        if self.show_raw {
            if let Some(raw) = &mut self.raw_viewer {
                raw.ui(ui, theme, search, wheel);
            }
            self.has_rendered = true;
            return None;
        }

        // Collapsible left outline sidebar for quick section navigation in long Markdown notes.
        if self.show_outline && !self.outline.is_empty() {
            let mut jump_block: Option<usize> = None;
            egui::Panel::left("md_outline_sidebar")
                .resizable(true)
                .default_size(210.0)
                .size_range(150.0..=320.0)
                .frame(
                    Frame::NONE
                        .fill(tp.sidebar_bg)
                        .inner_margin(Margin::symmetric(10, 10))
                        .stroke(Stroke::new(1.0, tp.border)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (ic_r, _) =
                            ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                        crate::ui_kit::draw_icon(
                            ui.painter(),
                            ic_r.center(),
                            13.0,
                            crate::ui_kit::Icon::Outline,
                            tp.accent,
                        );
                        ui.label(RichText::new("文档目录").size(12.5).strong().color(tp.text));
                    });
                    ui.add_space(8.0);
                    let line_r = ui.available_rect_before_wrap();
                    ui.painter().line_segment(
                        [
                            egui::Pos2::new(line_r.min.x, line_r.min.y),
                            egui::Pos2::new(line_r.max.x, line_r.min.y),
                        ],
                        Stroke::new(1.0, tp.divider),
                    );
                    ui.add_space(8.0);
                    ScrollArea::vertical()
                        .id_salt("md_outline_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (b_idx, lvl, title) in &self.outline {
                                let indent = (lvl.saturating_sub(1) as f32) * 12.0;
                                let row_w = ui.available_width();
                                let (row_r, resp) = ui.allocate_exact_size(
                                    Vec2::new(row_w, 24.0),
                                    egui::Sense::click(),
                                );
                                if resp.hovered() {
                                    ui.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        row_r,
                                        CornerRadius::same(5),
                                        tp.hover_fill,
                                    );
                                }
                                let clip = egui::Rect::from_min_max(
                                    egui::Pos2::new(row_r.min.x + 6.0 + indent, row_r.min.y),
                                    egui::Pos2::new(row_r.max.x - 4.0, row_r.max.y),
                                );
                                ui.painter().with_clip_rect(clip).text(
                                    egui::Pos2::new(row_r.min.x + 6.0 + indent, row_r.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    title,
                                    egui::FontId::proportional(if *lvl == 1 { 12.6 } else { 11.8 }),
                                    if *lvl == 1 { tp.text } else { tp.muted },
                                );
                                if resp.clicked() {
                                    jump_block = Some(*b_idx);
                                }
                            }
                        });
                });
            if let Some(jb) = jump_block {
                self.scroll_to_block = Some(jb);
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
        let query_lower = if search.open && !search.query.is_empty() {
            Some(search.query.to_lowercase())
        } else {
            None
        };
        let active_block_idx = self.matched_blocks.get(self.active_match).copied();
        let scroll_target = self.scroll_to_block.take();

        ScrollArea::both()
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail = ui.available_width();
                let content_w = ((avail - 64.0).clamp(320.0, 900.0) * scale.max(1.0)).max(320.0);
                let side_pad = ((avail - content_w) * 0.5).max(16.0);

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
                                            query_lower.as_deref(),
                                            is_active_match,
                                        );
                                        let r = ui.add(egui::Label::new(job).selectable(true).wrap());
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
                                            query_lower.as_deref(),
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
                                                    (content_w - 30.0).max(160.0),
                                                    &palette,
                                                    query_lower.as_deref(),
                                                    is_active_match,
                                                );
                                                ui.add(egui::Label::new(job).selectable(true).wrap());
                                            });
                                        let bar = Rect::from_min_max(
                                            frame_resp.response.rect.min,
                                            egui::Pos2::new(
                                                frame_resp.response.rect.min.x + 3.5,
                                                frame_resp.response.rect.max.y,
                                            ),
                                        );
                                        ui.painter().rect_filled(bar, 1.5, palette.accent);
                                        frame_resp.response
                                    }
                                    MdBlock::ListItem(item) => {
                                        let indent = (item.depth as f32) * 20.0;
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
                                            let w = (content_w - indent - 34.0).max(140.0);
                                            let job = build_spans_job(
                                                &item.spans,
                                                15.0 * scale,
                                                false,
                                                w,
                                                &palette,
                                                query_lower.as_deref(),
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
                                                ui.horizontal(|ui| {
                                                    let tag = if lang.is_empty() { "code" } else { lang.as_str() };
                                                    ui.label(
                                                        RichText::new(tag)
                                                            .size(11.5 * scale)
                                                            .color(palette.muted),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            if ui.small_button("复制").clicked() {
                                                                ui.ctx().copy_text(code.clone());
                                                            }
                                                        },
                                                    );
                                                });
                                                ScrollArea::horizontal()
                                                    .id_salt(("md_code", b_idx))
                                                    .show(ui, |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(code)
                                                                    .font(FontId::monospace(13.2 * scale))
                                                                    .color(palette.code_text),
                                                            )
                                                            .selectable(true)
                                                            .extend(),
                                                        );
                                                    });
                                            })
                                            .response
                                    }
                                    MdBlock::Table {
                                        headers, rows, ..
                                    } => {
                                        let num_cols = headers
                                            .len()
                                            .max(rows.iter().map(|r| r.len()).max().unwrap_or(0));
                                        let col_w = ((content_w - 24.0) / num_cols.max(1) as f32)
                                            .clamp(90.0, 320.0);
                                        Frame::NONE
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(5))
                                            .show(ui, |ui| {
                                                ScrollArea::horizontal()
                                                    .id_salt(("md_tbl", b_idx))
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
                                                                        query_lower.as_deref(),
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
                                                                            query_lower.as_deref(),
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
                                                if let Some(p) = resolved_path {
                                                    match self.images.get(p) {
                                                        Some(EmbedImgState::Ready(tex, sz)) => {
                                                            let max_w = (content_w - 20.0).max(160.0);
                                                            let ratio = (max_w / sz.x.max(1.0)).min(1.0);
                                                            let disp = *sz * ratio;
                                                            let img_resp = ui
                                                                .add(
                                                                    egui::Image::new((tex.id(), disp))
                                                                        .sense(egui::Sense::click()),
                                                                )
                                                                .on_hover_text("点击在图片查看器中放大查看");
                                                            if img_resp.hovered() {
                                                                ui.set_cursor_icon(egui::CursorIcon::PointingHand);
                                                            }
                                                            if img_resp.clicked() {
                                                                clicked_embed_image = Some(p.clone());
                                                            }
                                                        }
                                                        Some(EmbedImgState::Loading) | None => {
                                                            ui.label(
                                                                RichText::new(format!("正在加载图片: {}", raw_url))
                                                                    .color(palette.muted),
                                                            );
                                                        }
                                                        Some(EmbedImgState::Failed(err)) => {
                                                            ui.colored_label(
                                                                Color32::from_rgb(230, 120, 120),
                                                                format!("图片加载失败 ({}): {}", raw_url, err),
                                                            );
                                                        }
                                                    }
                                                } else {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "[外部/未定位图片] {} ({})",
                                                            alt, raw_url
                                                        ))
                                                        .color(palette.muted),
                                                    );
                                                }
                                                if !alt.is_empty() {
                                                    ui.label(
                                                        RichText::new(alt)
                                                            .size(12.0 * scale)
                                                            .italics()
                                                            .color(palette.muted),
                                                    );
                                                }
                                            })
                                            .response
                                    }
                                    MdBlock::Rule => ui.add(egui::Separator::default().spacing(12.0)),
                                };

                                if scroll_target == Some(b_idx) {
                                    resp.scroll_to_me(Some(egui::Align::Center));
                                }
                            }
                            ui.add_space(40.0);
                        },
                    );
                });
            });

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
    active_hit_bg: Color32,
}

impl MdPalette {
    fn for_theme(theme: AppTheme) -> Self {
        let p = theme.palette();
        Self {
            text: p.text,
            muted: p.muted,
            accent: p.accent,
            link: p.link,
            code_bg: p.code_bg,
            code_text: p.text,
            quote_bg: p.quote_bg,
            border: p.border,
            hit_bg: Color32::from_rgba_unmultiplied(250, 204, 21, 95),
            active_hit_bg: Color32::from_rgba_unmultiplied(249, 115, 22, 150),
        }
    }
}

fn build_spans_job(
    spans: &[StyledSpan],
    font_size: f32,
    force_heading: bool,
    wrap_width: f32,
    pal: &MdPalette,
    query_lower: Option<&str>,
    is_active_match: bool,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;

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
            fmt.color = if sp.link.is_some() { pal.link } else { pal.text };
        }

        if let Some(q) = query_lower {
            let lower = sp.text.to_lowercase();
            if lower.contains(q) {
                let mut hi = fmt.clone();
                hi.background = if is_active_match {
                    pal.active_hit_bg
                } else {
                    pal.hit_bg
                };
                hi.color = Color32::BLACK;
                job.append(&sp.text, 0.0, hi);
                continue;
            }
        }

        job.append(&sp.text, 0.0, fmt);
    }

    if job.is_empty() {
        job.append(" ", 0.0, TextFormat::simple(FontId::proportional(font_size), pal.text));
    }
    job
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
