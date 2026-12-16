// High-fidelity, instant pure-Rust Word (`.docx` / `.doc`) paginated viewer powered by WordCraft
// (`wordcraft-docx`, `wordcraft-docbin`, `wordcraft-layout`, `wordcraft-render`, `wordcraft-doc`).
//
// Architecture:
// 1. Parses `.docx` (WordprocessingML, styles, numbering, tables, headers/footers, footnotes,
//    charts, SmartArt, OMML math, WMF/EMF, embedded images, tracked changes) and legacy `.doc`
//    (97-2003 binary) on a dedicated cancellable background worker thread (`peekview-word`).
// 2. Paginates with `wordcraft_layout::layout` (with `hide_deleted: true` like Word's Final view)
//    and immediately renders Page 0 via multithreaded `vello_cpu` (`wordcraft_render::render_page`).
// 3. Supports Light, EyeCare (Warm Linen paper), and Dark (WordCraft's HSL lightness-preserving
//    dark paper that keeps embedded figures & photos in natural colors!) themes seamlessly.
// 4. Provides Single-Page / Two-Page Spread (`1`/`2`), Fit Width (`W`) / Fit Page (`F`),
//    smooth 120 FPS continuous scrolling, sharp high-DPI zoom via `render_region`, collapsible
//    left sidebar with Page Thumbnails & Heading Outline (`Ctrl+B`), exact drag text selection
//    via `DocLayout::hit` + `DocLayout::selection_rects` + `Ctrl+C`, full-document `Ctrl+F`
//    search with highlights, and single-tap `Ctrl` hover AI translation!

use crate::file_kind::format_bytes;
use crate::theme::AppTheme;
use crate::viewer::pdf::{PdfFitMode, PdfPageLayout};
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align2, Color32, ColorImage, Context, CornerRadius, CursorIcon, FontId, Frame, Margin, Pos2,
    Rect, RichText, ScrollArea, Sense, Shadow, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui,
    Vec2,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use wordcraft_doc::props::Rgb;
use wordcraft_doc::{Block, Document, Path as DocPath, Pos, StoryRef};
use wordcraft_layout::{DocLayout, LayoutCache, LayoutOptions, outline as wc_outline};
use wordcraft_render::{RenderOptions, render_page, render_region};

const PAGE_GAP: f32 = 18.0;
const SPREAD_COL_GAP: f32 = 16.0;
const MAX_CACHED_PAGES: usize = 16;
const MAX_CACHED_THUMBS: usize = 64;
const BASE_RENDER_WIDTH_PX: f32 = 1600.0;
const THUMB_WIDTH_PX: f32 = 190.0;

#[derive(Clone, Debug)]
pub struct WordParagraphHit {
    pub page_index: usize,
    pub text: String,
    pub highlight_rects: Vec<(usize, [f32; 4])>,
    pub anchor_screen_rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarTab {
    Outline,
    Thumbnails,
}

#[derive(Clone, Debug)]
struct WordOutlineItem {
    level: u8,
    title: String,
    page_idx: usize,
}

#[derive(Clone, Debug)]
struct WordSearchHit {
    page_idx: usize,
    rects_pt: Vec<(usize, [f32; 4])>,
}

struct ZoomPatchTex {
    page_idx: usize,
    norm_rect: [f32; 4],
    scale_px_per_pt: f32,
    tex: TextureHandle,
}

enum WordCmd {
    Open {
        gen_id: u64,
        epoch: u64,
        path: PathBuf,
        theme: AppTheme,
    },
    RenderPage {
        gen_id: u64,
        epoch: u64,
        page_idx: usize,
        width_px: f32,
        theme: AppTheme,
    },
    RenderThumb {
        gen_id: u64,
        epoch: u64,
        page_idx: usize,
        theme: AppTheme,
    },
    RenderZoomPatch {
        gen_id: u64,
        epoch: u64,
        patch_id: u64,
        page_idx: usize,
        norm_rect: [f32; 4],
        scale_px_per_pt: f32,
        out_w: u32,
        out_h: u32,
        theme: AppTheme,
    },
    Relayout {
        gen_id: u64,
        epoch: u64,
        show_markup: bool,
        anchor_page: usize,
        theme: AppTheme,
    },
    Shutdown,
}

enum WordEvent {
    Loaded {
        gen_id: u64,
        file_size: u64,
        word_count: usize,
        format_label: &'static str,
        doc: Arc<Document>,
        layout: Arc<DocLayout>,
        outline: Vec<WordOutlineItem>,
    },
    RelayoutDone {
        gen_id: u64,
        epoch: u64,
        layout: Arc<DocLayout>,
        outline: Vec<WordOutlineItem>,
    },
    PageRendered {
        gen_id: u64,
        epoch: u64,
        page_idx: usize,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    ThumbRendered {
        gen_id: u64,
        epoch: u64,
        page_idx: usize,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    ZoomPatchRendered {
        gen_id: u64,
        epoch: u64,
        patch_id: u64,
        page_idx: usize,
        norm_rect: [f32; 4],
        scale_px_per_pt: f32,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    Error {
        gen_id: u64,
        message: String,
    },
}

fn render_opts_for_theme(theme: AppTheme) -> RenderOptions {
    match theme {
        AppTheme::Light => RenderOptions {
            paper: Rgb::WHITE,
            dark: false,
            read_paper: None,
            ..Default::default()
        },
        AppTheme::EyeCare => RenderOptions {
            paper: Rgb(0xF7, 0xF1, 0xE3),
            dark: false,
            read_paper: Some(Rgb(0xF7, 0xF1, 0xE3)),
            ..Default::default()
        },
        AppTheme::Dark => RenderOptions {
            paper: Rgb::WHITE,
            dark: true,
            dark_paper: 0x20,
            read_paper: None,
            ..Default::default()
        },
    }
}

fn extract_outline(doc: &Document, layout: &DocLayout) -> Vec<WordOutlineItem> {
    let levels = wc_outline::levels(doc);
    let mut items = Vec::new();
    for (idx, &lvl) in levels.iter().enumerate() {
        if lvl <= 3 {
            if let Some(block) = doc.body.get(idx) {
                if let Block::Para(p) = block.as_ref() {
                    let txt = p.final_text();
                    let trimmed = txt.trim();
                    if !trimmed.is_empty() {
                        let page_idx = layout.page_of(&Pos::body(idx, 0)).unwrap_or(0);
                        items.push(WordOutlineItem {
                            level: lvl,
                            title: trimmed.chars().take(72).collect(),
                            page_idx,
                        });
                    }
                }
            }
        }
    }
    items
}

fn extract_text_between(doc: &Document, a: &Pos, b: &Pos) -> String {
    if a.story != b.story {
        return String::new();
    }
    let (start, end) = if a <= b { (a, b) } else { (b, a) };
    if start == end {
        return String::new();
    }
    let paths = doc.para_paths(start.story);
    let mut out = String::new();
    let mut inside = false;
    for path in paths {
        if path == start.path {
            inside = true;
        }
        if !inside {
            continue;
        }
        if let Some(para) = doc.para(start.story, &path) {
            let raw = &para.text;
            let lo = if path == start.path {
                floor_char_boundary(raw, start.off)
            } else {
                0
            };
            let hi = if path == end.path {
                floor_char_boundary(raw, end.off)
            } else {
                raw.len()
            };
            if lo <= hi {
                let seg = clean_raw_slice(&raw[lo..hi]);
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&seg);
            }
        }
        if path == end.path {
            break;
        }
    }
    out
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn clean_raw_slice(s: &str) -> String {
    s.chars().filter(|&c| c != '\u{FFFC}').collect()
}

fn spawn_word_worker(
    active_gen: Arc<AtomicU64>,
    view_epoch: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
    cmd_rx: Receiver<WordCmd>,
    evt_tx: Sender<WordEvent>,
    ctx: Option<Context>,
) {
    std::thread::Builder::new()
        .name("peekview-word".to_string())
        .spawn(move || {
            let mut cur_doc: Option<Arc<Document>> = None;
            let mut cur_layout: Option<Arc<DocLayout>> = None;
            let mut loaded_gen: u64 = 0;

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    WordCmd::Shutdown => break,
                    WordCmd::Open {
                        gen_id,
                        epoch,
                        path,
                        theme,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id {
                            continue;
                        }
                        let bytes = match std::fs::read(&path) {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = evt_tx.send(WordEvent::Error {
                                    gen_id,
                                    message: format!("无法读取 Word 文档: {}", e),
                                });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }
                                continue;
                            }
                        };
                        let file_size = bytes.len() as u64;
                        let is_doc_bin = path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("doc"))
                            && !bytes.starts_with(b"PK");

                        let parsed = if is_doc_bin {
                            if wordcraft_docbin::is_encrypted(&bytes) {
                                Err("此 .doc 文档已设置密码保护，暂不支持加密文件。".to_string())
                            } else {
                                wordcraft_docbin::read(&bytes)
                                    .map(|d| (d, "DOC"))
                                    .map_err(|e| format!("解析 .doc 文档失败: {}", e))
                            }
                        } else if wordcraft_docx::is_encrypted(&bytes) {
                            Err("此 .docx 文档已设置密码保护，暂不支持加密文件。".to_string())
                        } else {
                            wordcraft_docx::read(&bytes)
                                .map(|d| (d, "DOCX"))
                                .map_err(|e| format!("解析 .docx 文档失败: {}", e))
                        };

                        if active_gen.load(Ordering::Acquire) != gen_id {
                            continue;
                        }

                        match parsed {
                            Ok((doc, fmt_label)) => {
                                let mut cache = LayoutCache::default();
                                let mut opts = LayoutOptions::default();
                                opts.hide_deleted = true;
                                opts.output_page_refs = true;
                                let lay = wordcraft_layout::layout(&doc, &mut cache, &opts);
                                let word_count = doc.word_count();
                                let outline = extract_outline(&doc, &lay);

                                let arc_doc = Arc::new(doc);
                                let arc_lay = Arc::new(lay);
                                cur_doc = Some(Arc::clone(&arc_doc));
                                cur_layout = Some(Arc::clone(&arc_lay));
                                loaded_gen = gen_id;

                                let _ = evt_tx.send(WordEvent::Loaded {
                                    gen_id,
                                    file_size,
                                    word_count,
                                    format_label: fmt_label,
                                    doc: Arc::clone(&arc_doc),
                                    layout: Arc::clone(&arc_lay),
                                    outline,
                                });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }

                                // Immediately render Page 0 so first screen appears right away!
                                if let Some(page0) = arc_lay.pages.first() {
                                    if active_gen.load(Ordering::Acquire) == gen_id
                                        && view_epoch.load(Ordering::Acquire) == epoch
                                    {
                                        let scale = (BASE_RENDER_WIDTH_PX / page0.w.max(100.0))
                                            .clamp(1.0, 4.0);
                                        let ropts = render_opts_for_theme(theme);
                                        let rendered = render_page(&arc_doc, page0, scale, &ropts);
                                        let rgba = rendered.to_straight();
                                        let _ = evt_tx.send(WordEvent::PageRendered {
                                            gen_id,
                                            epoch,
                                            page_idx: 0,
                                            w: rendered.width,
                                            h: rendered.height,
                                            rgba,
                                        });
                                        if let Some(c) = &ctx {
                                            c.request_repaint();
                                        }
                                    }
                                }
                            }
                            Err(message) => {
                                let _ = evt_tx.send(WordEvent::Error { gen_id, message });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }
                            }
                        }
                    }
                    WordCmd::Relayout {
                        gen_id,
                        epoch,
                        show_markup,
                        anchor_page,
                        theme,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || loaded_gen != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        let Some(doc) = cur_doc.as_ref() else {
                            continue;
                        };
                        let mut cache = LayoutCache::default();
                        let mut opts = LayoutOptions::default();
                        opts.hide_deleted = !show_markup;
                        opts.comment_balloons = show_markup;
                        opts.output_page_refs = true;
                        let lay = wordcraft_layout::layout(doc, &mut cache, &opts);
                        let outline = extract_outline(doc, &lay);
                        let arc_lay = Arc::new(lay);
                        cur_layout = Some(Arc::clone(&arc_lay));
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        let _ = evt_tx.send(WordEvent::RelayoutDone {
                            gen_id,
                            epoch,
                            layout: Arc::clone(&arc_lay),
                            outline,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                        let target_p = anchor_page.min(arc_lay.pages.len().saturating_sub(1));
                        if let Some(page) = arc_lay.pages.get(target_p) {
                            if active_gen.load(Ordering::Acquire) == gen_id
                                && view_epoch.load(Ordering::Acquire) == epoch
                            {
                                let scale = (BASE_RENDER_WIDTH_PX / page.w.max(100.0)).clamp(1.0, 4.0);
                                let ropts = render_opts_for_theme(theme);
                                let rendered = render_page(doc, page, scale, &ropts);
                                let rgba = rendered.to_straight();
                                let _ = evt_tx.send(WordEvent::PageRendered {
                                    gen_id,
                                    epoch,
                                    page_idx: target_p,
                                    w: rendered.width,
                                    h: rendered.height,
                                    rgba,
                                });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }
                            }
                        }
                    }
                    WordCmd::RenderPage {
                        gen_id,
                        epoch,
                        page_idx,
                        width_px,
                        theme,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || loaded_gen != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        let (Some(doc), Some(lay)) = (cur_doc.as_ref(), cur_layout.as_ref()) else {
                            continue;
                        };
                        let Some(page) = lay.pages.get(page_idx) else {
                            continue;
                        };
                        let scale = (width_px / page.w.max(100.0)).clamp(0.75, 4.0);
                        let ropts = render_opts_for_theme(theme);
                        let rendered = render_page(doc, page, scale, &ropts);
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        let rgba = rendered.to_straight();
                        let _ = evt_tx.send(WordEvent::PageRendered {
                            gen_id,
                            epoch,
                            page_idx,
                            w: rendered.width,
                            h: rendered.height,
                            rgba,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                    WordCmd::RenderThumb {
                        gen_id,
                        epoch,
                        page_idx,
                        theme,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || loaded_gen != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        let (Some(doc), Some(lay)) = (cur_doc.as_ref(), cur_layout.as_ref()) else {
                            continue;
                        };
                        let Some(page) = lay.pages.get(page_idx) else {
                            continue;
                        };
                        let scale = (THUMB_WIDTH_PX / page.w.max(100.0)).clamp(0.15, 1.0);
                        let ropts = render_opts_for_theme(theme);
                        let rendered = render_page(doc, page, scale, &ropts);
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        let rgba = rendered.to_straight();
                        let _ = evt_tx.send(WordEvent::ThumbRendered {
                            gen_id,
                            epoch,
                            page_idx,
                            w: rendered.width,
                            h: rendered.height,
                            rgba,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                    WordCmd::RenderZoomPatch {
                        gen_id,
                        epoch,
                        patch_id,
                        page_idx,
                        norm_rect,
                        scale_px_per_pt,
                        out_w,
                        out_h,
                        theme,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || loaded_gen != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                            || active_patch_id.load(Ordering::Acquire) != patch_id
                        {
                            continue;
                        }
                        let (Some(doc), Some(lay)) = (cur_doc.as_ref(), cur_layout.as_ref()) else {
                            continue;
                        };
                        let Some(page) = lay.pages.get(page_idx) else {
                            continue;
                        };
                        let tx =
                            -(norm_rect[0] as f64) * (page.w as f64) * (scale_px_per_pt as f64);
                        let ty =
                            -(norm_rect[1] as f64) * (page.h as f64) * (scale_px_per_pt as f64);
                        let view = kurbo::Affine::translate((tx, ty))
                            * kurbo::Affine::scale(scale_px_per_pt as f64);
                        let ropts = render_opts_for_theme(theme);
                        let rendered =
                            render_region(doc, page, out_w.max(1), out_h.max(1), view, &ropts);
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || view_epoch.load(Ordering::Acquire) != epoch
                            || active_patch_id.load(Ordering::Acquire) != patch_id
                        {
                            continue;
                        }
                        let rgba = rendered.to_straight();
                        let _ = evt_tx.send(WordEvent::ZoomPatchRendered {
                            gen_id,
                            epoch,
                            patch_id,
                            page_idx,
                            norm_rect,
                            scale_px_per_pt,
                            w: rendered.width,
                            h: rendered.height,
                            rgba,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                }
            }
        })
        .ok();
}

pub struct WordViewer {
    pub path: PathBuf,
    pub file_size: u64,
    pub error: Option<String>,
    pub loading: bool,
    pub has_rendered: bool,

    pub show_sidebar: bool,
    pub show_markup: bool,
    pub show_stats: bool,
    pub page_layout: PdfPageLayout,
    pub fit_mode: PdfFitMode,
    pub current_page: usize,
    pub page_jump_input: String,
    pub page_jump_editing: bool,

    theme: AppTheme,
    format_label: &'static str,
    word_count: usize,
    sidebar_tab: SidebarTab,
    doc: Option<Arc<Document>>,
    layout: Option<Arc<DocLayout>>,
    outline: Vec<WordOutlineItem>,

    active_gen: Arc<AtomicU64>,
    view_epoch: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
    current_gen: u64,
    current_epoch: u64,
    cmd_tx: Sender<WordCmd>,
    evt_rx: Receiver<WordEvent>,

    page_textures: HashMap<usize, TextureHandle>,
    page_lru: VecDeque<usize>,
    in_flight_pages: HashSet<usize>,
    thumb_textures: HashMap<usize, TextureHandle>,
    thumb_lru: VecDeque<usize>,
    in_flight_thumbs: HashSet<usize>,
    zoom_patch: Option<ZoomPatchTex>,
    last_zoom_change: Instant,

    zoom: f32,
    target_zoom: f32,
    scroll_y: f64,
    target_scroll_y: f64,
    scroll_x: f64,
    target_scroll_x: f64,
    dragging_vscroll: Option<f32>,
    dragging_hscroll: Option<f32>,
    last_viewport_rect: Rect,
    last_visible_pages: Vec<(usize, Rect)>,

    sel_anchor: Option<Pos>,
    sel_focus: Option<Pos>,
    sel_page_hint: usize,
    is_dragging_sel: bool,

    search_hits: Vec<WordSearchHit>,
    active_hit: usize,
    last_search_query: String,
    last_search_case: bool,
    pending_toast: Option<String>,
}

impl Drop for WordViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl WordViewer {
    pub fn open(path: PathBuf, theme: AppTheme, ctx: Option<Context>) -> Self {
        let active_gen = Arc::new(AtomicU64::new(1));
        let view_epoch = Arc::new(AtomicU64::new(1));
        let active_patch_id = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();

        spawn_word_worker(
            Arc::clone(&active_gen),
            Arc::clone(&view_epoch),
            Arc::clone(&active_patch_id),
            cmd_rx,
            evt_tx,
            ctx,
        );

        let _ = cmd_tx.send(WordCmd::Open {
            gen_id: 1,
            epoch: 1,
            path: path.clone(),
            theme,
        });

        Self {
            path,
            file_size: 0,
            error: None,
            loading: true,
            has_rendered: false,
            show_sidebar: false,
            show_markup: false,
            show_stats: false,
            page_layout: PdfPageLayout::SinglePage,
            fit_mode: PdfFitMode::FitWidth,
            current_page: 0,
            page_jump_input: "1".to_string(),
            page_jump_editing: false,
            theme,
            format_label: "DOCX",
            word_count: 0,
            sidebar_tab: SidebarTab::Outline,
            doc: None,
            layout: None,
            outline: Vec::new(),
            active_gen,
            view_epoch,
            active_patch_id,
            current_gen: 1,
            current_epoch: 1,
            cmd_tx,
            evt_rx,
            page_textures: HashMap::new(),
            page_lru: VecDeque::new(),
            in_flight_pages: HashSet::new(),
            thumb_textures: HashMap::new(),
            thumb_lru: VecDeque::new(),
            in_flight_thumbs: HashSet::new(),
            zoom_patch: None,
            last_zoom_change: Instant::now() - Duration::from_secs(5),
            zoom: 1.25,
            target_zoom: 1.25,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            dragging_vscroll: None,
            dragging_hscroll: None,
            last_viewport_rect: Rect::NOTHING,
            last_visible_pages: Vec::new(),
            sel_anchor: None,
            sel_focus: None,
            sel_page_hint: 0,
            is_dragging_sel: false,
            search_hits: Vec::new(),
            active_hit: 0,
            last_search_query: String::new(),
            last_search_case: false,
            pending_toast: None,
        }
    }

    pub fn take_pending_toast(&mut self) -> Option<String> {
        self.pending_toast.take()
    }

    pub fn cancel_background(&mut self) {
        self.active_gen.fetch_add(1, Ordering::Release);
        self.view_epoch.fetch_add(1, Ordering::Release);
        self.active_patch_id.fetch_add(1, Ordering::Release);
        let _ = self.cmd_tx.send(WordCmd::Shutdown);
    }

    pub fn set_theme(&mut self, theme: AppTheme, ctx: &Context) {
        if self.theme == theme {
            return;
        }
        self.theme = theme;
        self.current_epoch = self.view_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.page_textures.clear();
        self.page_lru.clear();
        self.in_flight_pages.clear();
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        self.in_flight_thumbs.clear();
        self.zoom_patch = None;
        self.active_patch_id.fetch_add(1, Ordering::Release);
        ctx.request_repaint();
    }

    pub fn page_count(&self) -> usize {
        self.layout.as_ref().map(|l| l.pages.len()).unwrap_or(0)
    }

    pub fn zoom_percent(&self) -> f32 {
        (self.target_zoom / 1.3333334) * 100.0
    }

    pub fn toggle_sidebar(&mut self, ctx: &Context) {
        self.show_sidebar = !self.show_sidebar;
        ctx.request_repaint();
    }

    pub fn toggle_markup(&mut self, ctx: &Context) {
        self.show_markup = !self.show_markup;
        self.current_epoch = self.view_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.page_textures.clear();
        self.page_lru.clear();
        self.in_flight_pages.clear();
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        self.in_flight_thumbs.clear();
        self.zoom_patch = None;
        self.active_patch_id.fetch_add(1, Ordering::Release);
        self.sel_anchor = None;
        self.sel_focus = None;
        let _ = self.cmd_tx.send(WordCmd::Relayout {
            gen_id: self.current_gen,
            epoch: self.current_epoch,
            show_markup: self.show_markup,
            anchor_page: self.current_page,
            theme: self.theme,
        });
        ctx.request_repaint();
    }

    pub fn full_text(&self) -> Option<String> {
        let doc = self.doc.as_ref()?;
        let t = clean_raw_slice(&doc.final_text(StoryRef::Body));
        if t.trim().is_empty() { None } else { Some(t) }
    }

    pub fn current_page_text(&self) -> Option<String> {
        let doc = self.doc.as_ref()?;
        let lay = self.layout.as_ref()?;
        let page = lay.pages.get(self.current_page)?;
        let start = lay.hit(self.current_page, 0.0, 0.0, StoryRef::Body)?;
        let end = lay.hit(self.current_page, page.w, page.h, StoryRef::Body)?;
        let (a, b) = if start <= end { (start, end) } else { (end, start) };
        let txt = extract_text_between(doc, &a, &b);
        if txt.trim().is_empty() { None } else { Some(txt) }
    }

    pub fn export_current_page_png(&self) -> Option<String> {
        let doc = self.doc.as_ref()?;
        let lay = self.layout.as_ref()?;
        let page = lay.pages.get(self.current_page)?;
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("document");
        let default_name = format!("{}_page{}.png", stem, self.current_page + 1);
        let save_path = rfd::FileDialog::new()
            .add_filter("PNG 图片", &["png"])
            .set_file_name(&default_name)
            .save_file()?;
        let scale = (2400.0 / page.w.max(100.0)).clamp(1.5, 4.5);
        let rendered = render_page(doc, page, scale, &RenderOptions::default());
        let rgba = rendered.to_straight();
        match image::save_buffer(
            &save_path,
            &rgba,
            rendered.width,
            rendered.height,
            image::ColorType::Rgba8,
        ) {
            Ok(()) => Some(format!(
                "已导出第 {} 页 PNG（{}×{}）",
                self.current_page + 1,
                rendered.width,
                rendered.height
            )),
            Err(e) => Some(format!("导出 PNG 失败: {}", e)),
        }
    }

    fn max_scroll_x(&self, zoom: f32, view_w: f32) -> f64 {
        let rows = self.spread_rows();
        let max_row_w = rows
            .iter()
            .map(|(l, r)| self.spread_dims(*l, *r, zoom).0)
            .fold(0.0_f64, f64::max);
        ((max_row_w + 48.0 - view_w as f64) * 0.5).max(0.0)
    }

    pub fn set_page_layout(&mut self, layout: PdfPageLayout, ctx: &Context) {
        if self.page_layout == layout {
            return;
        }
        let anchor = self.current_page;
        self.page_layout = layout;
        if self.fit_mode != PdfFitMode::Custom {
            self.recompute_fit_zoom();
        }
        let y = self.page_top_y(anchor, self.target_zoom);
        self.scroll_y = y;
        self.target_scroll_y = y;
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
        ctx.request_repaint();
    }

    pub fn set_fit_width(&mut self, ctx: &Context) {
        self.fit_mode = PdfFitMode::FitWidth;
        self.recompute_fit_zoom();
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
        ctx.request_repaint();
    }

    pub fn set_fit_page(&mut self, ctx: &Context) {
        self.fit_mode = PdfFitMode::FitPage;
        self.recompute_fit_zoom();
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
        ctx.request_repaint();
    }

    pub fn zoom_by(&mut self, factor: f32, anchor: Option<Pos2>, ctx: &Context) {
        let old_z = self.target_zoom;
        let new_z = (old_z * factor).clamp(0.35, 8.0);
        if (new_z - old_z).abs() < 1e-4 {
            return;
        }
        self.fit_mode = PdfFitMode::Custom;
        let ratio = (new_z / old_z.max(1e-4)) as f64;
        if let Some(pos) = anchor {
            if self.last_viewport_rect.width() > 20.0 {
                let rel_y = (pos.y - self.last_viewport_rect.min.y) as f64;
                self.target_scroll_y = ((self.target_scroll_y + rel_y) * ratio - rel_y).max(0.0);
                let rel_x = (pos.x - self.last_viewport_rect.center().x) as f64;
                self.target_scroll_x = (self.target_scroll_x + rel_x) * ratio - rel_x;
            }
        } else {
            let half_h = (self.last_viewport_rect.height() * 0.5) as f64;
            self.target_scroll_y = ((self.target_scroll_y + half_h) * ratio - half_h).max(0.0);
        }
        self.target_zoom = new_z;
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn jump_to_page(&mut self, page_1based: usize, ctx: &Context) {
        let total = self.page_count();
        if total == 0 {
            return;
        }
        let target = page_1based.saturating_sub(1).min(total - 1);
        self.current_page = target;
        self.page_jump_input = (target + 1).to_string();
        let y = self.page_top_y(target, self.target_zoom);
        self.scroll_y = y;
        self.target_scroll_y = y;
        ctx.request_repaint();
    }

    pub fn scroll_by_delta(&mut self, delta_y: f32, ctx: &Context) {
        let max_y = self.max_scroll_y(self.target_zoom);
        self.target_scroll_y = (self.target_scroll_y + delta_y as f64).clamp(0.0, max_y);
        ctx.request_repaint();
    }

    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_focus = None;
        self.is_dragging_sel = false;
    }

    pub fn select_current_page(&mut self) {
        let (Some(doc), Some(lay)) = (&self.doc, &self.layout) else {
            return;
        };
        if let Some(p) = lay.pages.get(self.current_page) {
            let first = Pos::body(p.first_block, 0);
            let end_block = lay
                .pages
                .get(self.current_page + 1)
                .map(|np| np.first_block.saturating_sub(1))
                .unwrap_or_else(|| doc.body.len().saturating_sub(1));
            let end_len = doc
                .para(StoryRef::Body, &DocPath::top(end_block))
                .map(|pa| pa.text.len())
                .unwrap_or(0);
            self.sel_anchor = Some(first);
            self.sel_focus = Some(Pos::body(end_block, end_len));
            self.sel_page_hint = self.current_page;
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (Some(doc), Some(a), Some(b)) = (&self.doc, &self.sel_anchor, &self.sel_focus) else {
            return None;
        };
        let txt = extract_text_between(doc, a, b);
        if txt.trim().is_empty() { None } else { Some(txt) }
    }

    pub fn selection_screen_rect(&self) -> Option<Rect> {
        let (Some(doc), Some(lay), Some(a), Some(b)) =
            (&self.doc, &self.layout, &self.sel_anchor, &self.sel_focus)
        else {
            return None;
        };
        let rects = lay.selection_rects(doc, a, b, self.sel_page_hint);
        let (pi, r) = rects.first()?;
        let (_, page_sr) = self.last_visible_pages.iter().find(|(p, _)| p == pi)?;
        let page = lay.pages.get(*pi)?;
        Some(page_pt_rect_to_screen(
            *page_sr,
            page.w,
            page.h,
            [r.x, r.y, r.x + r.w, r.y + r.h],
        ))
    }

    pub fn paragraph_at_screen_pos(&self, screen_pos: Pos2) -> Option<WordParagraphHit> {
        let (Some(doc), Some(lay)) = (&self.doc, &self.layout) else {
            return None;
        };
        let &(page_idx, page_sr) = self
            .last_visible_pages
            .iter()
            .find(|(_, r)| r.contains(screen_pos))?;
        let page = lay.pages.get(page_idx)?;
        let pt_x = (screen_pos.x - page_sr.min.x) / page_sr.width().max(1.0) * page.w;
        let pt_y = (screen_pos.y - page_sr.min.y) / page_sr.height().max(1.0) * page.h;
        let pos = lay.hit(page_idx, pt_x, pt_y, StoryRef::Body)?;
        let para = doc.para_at(&pos)?;
        let text = para.final_text();
        if text.trim().is_empty() {
            return None;
        }
        let a = Pos::new(pos.story, pos.path.clone(), 0);
        let b = Pos::new(pos.story, pos.path.clone(), para.text.len());
        let sel_rects = lay.selection_rects(doc, &a, &b, page_idx);
        let mut hl = Vec::new();
        let mut anchor_rect: Option<Rect> = None;
        for (pi, r) in sel_rects {
            let arr = [r.x, r.y, r.x + r.w, r.y + r.h];
            hl.push((pi, arr));
            if pi == page_idx {
                let sr = page_pt_rect_to_screen(page_sr, page.w, page.h, arr);
                anchor_rect = Some(match anchor_rect {
                    Some(prev) => prev.union(sr),
                    None => sr,
                });
            }
        }
        let anchor_screen_rect = anchor_rect
            .unwrap_or_else(|| Rect::from_center_size(screen_pos, Vec2::new(120.0, 24.0)));
        Some(WordParagraphHit {
            page_index: page_idx,
            text,
            highlight_rects: hl,
            anchor_screen_rect,
        })
    }

    fn spread_rows(&self) -> Vec<(usize, Option<usize>)> {
        let n = self.page_count();
        match self.page_layout {
            PdfPageLayout::SinglePage => (0..n).map(|i| (i, None)).collect(),
            PdfPageLayout::TwoPageSpread => {
                let mut rows = Vec::with_capacity((n + 1) / 2);
                let mut i = 0;
                while i < n {
                    rows.push((i, if i + 1 < n { Some(i + 1) } else { None }));
                    i += 2;
                }
                rows
            }
        }
    }

    fn page_size_pt(&self, idx: usize) -> (f32, f32) {
        self.layout
            .as_ref()
            .and_then(|l| l.pages.get(idx))
            .map(|p| (p.w.max(100.0), p.h.max(100.0)))
            .unwrap_or((595.0, 842.0))
    }

    fn spread_dims(&self, left: usize, right: Option<usize>, zoom: f32) -> (f64, f64) {
        let z = zoom as f64;
        let (lw, lh) = self.page_size_pt(left);
        if let Some(r) = right {
            let (rw, rh) = self.page_size_pt(r);
            (
                lw as f64 * z + SPREAD_COL_GAP as f64 + rw as f64 * z,
                lh.max(rh) as f64 * z,
            )
        } else {
            (lw as f64 * z, lh as f64 * z)
        }
    }

    fn total_doc_height(&self, zoom: f32) -> f64 {
        let rows = self.spread_rows();
        let mut y = PAGE_GAP as f64;
        for (l, r) in rows {
            let (_, rh) = self.spread_dims(l, r, zoom);
            y += rh + PAGE_GAP as f64;
        }
        y
    }

    fn max_scroll_y(&self, zoom: f32) -> f64 {
        let view_h = self.last_viewport_rect.height().max(100.0) as f64;
        (self.total_doc_height(zoom) - view_h).max(0.0)
    }

    fn page_top_y(&self, target_page: usize, zoom: f32) -> f64 {
        let rows = self.spread_rows();
        let mut y = PAGE_GAP as f64;
        for (l, r) in rows {
            if l == target_page || r == Some(target_page) {
                return (y - PAGE_GAP as f64 * 0.5).max(0.0);
            }
            let (_, rh) = self.spread_dims(l, r, zoom);
            y += rh + PAGE_GAP as f64;
        }
        0.0
    }

    fn recompute_fit_zoom(&mut self) {
        let vw = self.last_viewport_rect.width();
        let vh = self.last_viewport_rect.height();
        if vw < 80.0 || vh < 80.0 || self.page_count() == 0 {
            return;
        }
        let (pw, ph) = self.page_size_pt(self.current_page);
        let target_w = match self.page_layout {
            PdfPageLayout::SinglePage => pw,
            PdfPageLayout::TwoPageSpread => pw * 2.0 + SPREAD_COL_GAP,
        };
        let z = match self.fit_mode {
            PdfFitMode::FitWidth => ((vw - 48.0).max(120.0) / target_w).clamp(0.4, 4.0),
            PdfFitMode::FitPage => ((vw - 48.0).max(120.0) / target_w)
                .min((vh - 36.0).max(120.0) / ph)
                .clamp(0.35, 4.0),
            PdfFitMode::Custom => self.target_zoom,
        };
        self.target_zoom = z;
        self.zoom = z;
    }

    fn insert_page_tex(&mut self, idx: usize, tex: TextureHandle) {
        self.page_textures.insert(idx, tex);
        self.page_lru.retain(|&i| i != idx);
        self.page_lru.push_back(idx);
        while self.page_lru.len() > MAX_CACHED_PAGES {
            if let Some(old) = self.page_lru.pop_front() {
                if old != self.current_page {
                    self.page_textures.remove(&old);
                }
            }
        }
    }

    fn insert_thumb_tex(&mut self, idx: usize, tex: TextureHandle) {
        self.thumb_textures.insert(idx, tex);
        self.thumb_lru.retain(|&i| i != idx);
        self.thumb_lru.push_back(idx);
        while self.thumb_lru.len() > MAX_CACHED_THUMBS {
            if let Some(old) = self.thumb_lru.pop_front() {
                self.thumb_textures.remove(&old);
            }
        }
    }

    pub fn poll(&mut self, ctx: &Context, dt: f32, search: &mut SearchState) -> bool {
        let mut animating = false;
        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                WordEvent::Loaded {
                    gen_id,
                    file_size,
                    word_count,
                    format_label,
                    doc,
                    layout,
                    outline,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.file_size = file_size;
                    self.word_count = word_count;
                    self.format_label = format_label;
                    self.show_sidebar = !outline.is_empty() || layout.pages.len() > 1;
                    self.sidebar_tab = if !outline.is_empty() {
                        SidebarTab::Outline
                    } else {
                        SidebarTab::Thumbnails
                    };
                    self.doc = Some(doc);
                    self.layout = Some(layout);
                    self.outline = outline;
                    self.loading = false;
                    self.in_flight_pages.insert(0);
                    self.recompute_fit_zoom();
                    ctx.request_repaint();
                }
                WordEvent::RelayoutDone {
                    gen_id,
                    epoch,
                    layout,
                    outline,
                } => {
                    if gen_id != self.current_gen || epoch != self.current_epoch {
                        continue;
                    }
                    let total = layout.pages.len().max(1);
                    self.current_page = self.current_page.min(total - 1);
                    self.page_jump_input = (self.current_page + 1).to_string();
                    self.layout = Some(layout);
                    self.outline = outline;
                    if self.fit_mode != PdfFitMode::Custom {
                        self.recompute_fit_zoom();
                    }
                    let y = self.page_top_y(self.current_page, self.target_zoom);
                    self.scroll_y = y;
                    self.target_scroll_y = y;
                    ctx.request_repaint();
                }
                WordEvent::PageRendered {
                    gen_id,
                    epoch,
                    page_idx,
                    w,
                    h,
                    rgba,
                } => {
                    if gen_id != self.current_gen || epoch != self.current_epoch {
                        continue;
                    }
                    self.in_flight_pages.remove(&page_idx);
                    if w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4 {
                        let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                        let tex = ctx.load_texture(
                            format!("wc_page_{}_{}_{}", gen_id, epoch, page_idx),
                            ci,
                            TextureOptions::LINEAR
                                .with_mipmap_mode(Some(egui::TextureFilter::Linear)),
                        );
                        self.insert_page_tex(page_idx, tex);
                        self.has_rendered = true;
                    }
                    ctx.request_repaint();
                }
                WordEvent::ThumbRendered {
                    gen_id,
                    epoch,
                    page_idx,
                    w,
                    h,
                    rgba,
                } => {
                    if gen_id != self.current_gen || epoch != self.current_epoch {
                        continue;
                    }
                    self.in_flight_thumbs.remove(&page_idx);
                    if w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4 {
                        let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                        let tex = ctx.load_texture(
                            format!("wc_thumb_{}_{}_{}", gen_id, epoch, page_idx),
                            ci,
                            TextureOptions::LINEAR,
                        );
                        self.insert_thumb_tex(page_idx, tex);
                    }
                    ctx.request_repaint();
                }
                WordEvent::ZoomPatchRendered {
                    gen_id,
                    epoch,
                    patch_id,
                    page_idx,
                    norm_rect,
                    scale_px_per_pt,
                    w,
                    h,
                    rgba,
                } => {
                    if gen_id != self.current_gen
                        || epoch != self.current_epoch
                        || patch_id != self.active_patch_id.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4 {
                        let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                        let tex = ctx.load_texture(
                            format!("wc_patch_{}_{}", gen_id, patch_id),
                            ci,
                            TextureOptions::LINEAR,
                        );
                        self.zoom_patch = Some(ZoomPatchTex {
                            page_idx,
                            norm_rect,
                            scale_px_per_pt,
                            tex,
                        });
                    }
                    ctx.request_repaint();
                }
                WordEvent::Error { gen_id, message } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.loading = false;
                    self.error = Some(message);
                    self.has_rendered = true;
                    ctx.request_repaint();
                }
            }
        }

        let alpha = (1.0 - (-22.0 * dt.clamp(0.001, 0.05)).exp()).clamp(0.15, 1.0) as f64;
        if (self.target_scroll_y - self.scroll_y).abs() > 0.4 {
            self.scroll_y += (self.target_scroll_y - self.scroll_y) * alpha;
            animating = true;
        } else {
            self.scroll_y = self.target_scroll_y;
        }
        if (self.target_scroll_x - self.scroll_x).abs() > 0.4 {
            self.scroll_x += (self.target_scroll_x - self.scroll_x) * alpha;
            animating = true;
        } else {
            self.scroll_x = self.target_scroll_x;
        }
        if (self.target_zoom - self.zoom).abs() > 0.001 {
            self.zoom += (self.target_zoom - self.zoom) * alpha as f32;
            animating = true;
        } else {
            self.zoom = self.target_zoom;
        }

        if search.open || !self.last_search_query.is_empty() {
            self.trigger_search(search, ctx);
        }

        animating
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, ctx: &Context) {
        if search.query == self.last_search_query && search.case_sensitive == self.last_search_case {
            return;
        }
        self.last_search_query = search.query.clone();
        self.last_search_case = search.case_sensitive;
        self.search_hits.clear();
        self.active_hit = 0;

        if search.query.is_empty() {
            search.reset_results();
            return;
        }
        let (Some(doc), Some(lay)) = (&self.doc, &self.layout) else {
            search.reset_results();
            return;
        };

        let needle = if search.case_sensitive {
            search.query.clone()
        } else {
            search.query.to_lowercase()
        };
        let needle_chars: Vec<char> = needle.chars().collect();
        if needle_chars.is_empty() {
            search.reset_results();
            return;
        }

        const MAX_HITS: usize = 2000;
        for path in doc.para_paths(StoryRef::Body) {
            if self.search_hits.len() >= MAX_HITS {
                break;
            }
            let Some(para) = doc.para(StoryRef::Body, &path) else {
                continue;
            };
            if para.text.is_empty() {
                continue;
            }
            let char_byte_offsets: Vec<(usize, char)> = para.text.char_indices().collect();
            let norm_chars: Vec<char> = if search.case_sensitive {
                char_byte_offsets.iter().map(|&(_, c)| c).collect()
            } else {
                char_byte_offsets
                    .iter()
                    .map(|&(_, c)| c.to_lowercase().next().unwrap_or(c))
                    .collect()
            };
            if norm_chars.len() < needle_chars.len() {
                continue;
            }
            let mut i = 0usize;
            while i + needle_chars.len() <= norm_chars.len() {
                if norm_chars[i..i + needle_chars.len()] == needle_chars[..] {
                    let b0 = char_byte_offsets[i].0;
                    let last_i = i + needle_chars.len() - 1;
                    let b1 = char_byte_offsets[last_i].0 + char_byte_offsets[last_i].1.len_utf8();
                    let a = Pos::new(StoryRef::Body, path.clone(), b0);
                    let b = Pos::new(StoryRef::Body, path.clone(), b1);
                    let page_idx = lay.page_of(&a).unwrap_or(0);
                    let rects_pt: Vec<(usize, [f32; 4])> = lay
                        .selection_rects(doc, &a, &b, page_idx)
                        .into_iter()
                        .map(|(pi, r)| (pi, [r.x, r.y, r.x + r.w, r.y + r.h]))
                        .collect();
                    self.search_hits.push(WordSearchHit { page_idx, rects_pt });
                    if self.search_hits.len() >= MAX_HITS {
                        break;
                    }
                    i += needle_chars.len();
                } else {
                    i += 1;
                }
            }
        }

        search.total_matches = self.search_hits.len();
        search.searching = false;
        if let Some(first) = self.search_hits.first() {
            search.current_match = 1;
            let p = first.page_idx;
            self.jump_to_page(p + 1, ctx);
        } else {
            search.current_match = 0;
        }
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
        if self.search_hits.is_empty() {
            return;
        }
        let len = self.search_hits.len() as isize;
        self.active_hit = (self.active_hit as isize + delta).rem_euclid(len) as usize;
        search.current_match = self.active_hit + 1;
        let target = self.search_hits[self.active_hit].page_idx;
        self.jump_to_page(target + 1, ctx);
    }

    pub fn status_text(&self) -> String {
        if self.loading {
            return "正在极速排版 Word 文档…".to_string();
        }
        if self.error.is_some() {
            return format!("{} 加载失败", self.format_label);
        }
        format!(
            "{} · 第 {} / {} 页 · {} 词 · {} · {:.0}% · WordCraft 极速排版",
            self.format_label,
            self.current_page + 1,
            self.page_count().max(1),
            self.word_count,
            format_bytes(self.file_size),
            self.zoom_percent()
        )
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        search: &mut SearchState,
        wheel: ModifierWheel,
        translate_highlights: &[(usize, [f32; 4])],
    ) -> bool {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();

        if self.theme != theme {
            self.set_theme(theme, &ctx);
        }

        if let Some(err) = &self.error {
            self.has_rendered = true;
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return false;
        }

        if self.loading || self.layout.is_none() {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("正在用 WordCraft 引擎分页排版…").color(pal.muted));
                });
            });
            return true;
        }

        let total_pages = self.page_count();
        if total_pages == 0 {
            self.has_rendered = true;
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("此 Word 文档不包含可显示页面。").color(pal.muted));
            });
            return false;
        }

        // Collapsible left sidebar: Document Outline + Rendered Page Thumbnails (`Ctrl+B`)
        // Hide the rail temporarily when there is no room for a readable canvas.
        let rail_max = (ui.available_width() * 0.35).min(320.0);
        if self.show_sidebar && rail_max >= 160.0 {
            let mut jump_page: Option<usize> = None;
            let mut need_thumbs: Vec<usize> = Vec::new();
            egui::Panel::left(("wc_sidebar", &self.path))
                .resizable(true)
                .default_size(216.0)
                .size_range(160.0..=rail_max)
                .frame(
                    Frame::NONE
                        .fill(pal.sidebar_bg)
                        .inner_margin(Margin::symmetric(8, 8)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(tab) = crate::ui_kit::segmented_control(
                            ui,
                            &pal,
                            "wc_sidebar_tabs",
                            self.sidebar_tab,
                            &[
                                (SidebarTab::Outline, None, "目录", "按标题大纲快速跳转"),
                                (SidebarTab::Thumbnails, None, "页面", "按页面缩略图预览跳转"),
                            ],
                        ) {
                            self.sidebar_tab = tab;
                        }
                    });
                    ui.add_space(8.0);
                    ScrollArea::vertical()
                        .id_salt(("wc_sidebar_scroll", &self.path, self.sidebar_tab as u8))
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .auto_shrink([false, false])
                        .show(ui, |ui| match self.sidebar_tab {
                            SidebarTab::Outline => {
                                if self.outline.is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "文档未设置标题大纲，可切换到「页面」浏览缩略图。",
                                        )
                                        .size(11.8)
                                        .color(pal.muted),
                                    );
                                } else {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    for item in &self.outline {
                                        let indent = (item.level.saturating_sub(1) as f32) * 12.0;
                                        let row_w = ui.available_width();
                                        let (r, resp) = ui.allocate_exact_size(
                                            Vec2::new(row_w, 24.0),
                                            Sense::click(),
                                        );
                                        let is_cur = item.page_idx == self.current_page;
                                        if is_cur {
                                            ui.painter().rect_filled(
                                                r,
                                                CornerRadius::same(5),
                                                pal.active_pill_bg,
                                            );
                                        } else if resp.hovered() {
                                            ui.set_cursor_icon(CursorIcon::PointingHand);
                                            ui.painter().rect_filled(
                                                r,
                                                CornerRadius::same(5),
                                                pal.hover_fill,
                                            );
                                        }
                                        let clip = Rect::from_min_max(
                                            Pos2::new(r.min.x + 6.0 + indent, r.min.y),
                                            Pos2::new(r.max.x - 28.0, r.max.y),
                                        );
                                        ui.painter().with_clip_rect(clip).text(
                                            Pos2::new(r.min.x + 6.0 + indent, r.center().y),
                                            Align2::LEFT_CENTER,
                                            &item.title,
                                            FontId::proportional(if item.level == 1 {
                                                12.4
                                            } else {
                                                11.6
                                            }),
                                            if is_cur {
                                                pal.accent
                                            } else if item.level == 1 {
                                                pal.text
                                            } else {
                                                pal.muted
                                            },
                                        );
                                        ui.painter().text(
                                            Pos2::new(r.max.x - 6.0, r.center().y),
                                            Align2::RIGHT_CENTER,
                                            format!("{}", item.page_idx + 1),
                                            FontId::monospace(10.5),
                                            pal.muted,
                                        );
                                        if resp.clicked() {
                                            jump_page = Some(item.page_idx);
                                        }
                                    }
                                }
                            }
                            SidebarTab::Thumbnails => {
                                ui.spacing_mut().item_spacing.y = 10.0;
                                let card_w = (ui.available_width() - 12.0).clamp(96.0, 172.0);
                                for pi in 0..total_pages {
                                    let (pw, ph) = self.page_size_pt(pi);
                                    let card_h = (card_w * (ph / pw.max(1.0))).clamp(64.0, 260.0);
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), card_h + 18.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ui.set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let tr = Rect::from_center_size(
                                        Pos2::new(r.center().x, r.min.y + card_h * 0.5),
                                        Vec2::new(card_w, card_h),
                                    );
                                    if ui.clip_rect().intersects(r.expand(260.0)) {
                                        if let Some(tex) = self.thumb_textures.get(&pi) {
                                            ui.painter().image(
                                                tex.id(),
                                                tr,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().rect_filled(
                                                tr,
                                                CornerRadius::same(3),
                                                pal.pdf_sheet_bg,
                                            );
                                            if !self.in_flight_thumbs.contains(&pi) {
                                                need_thumbs.push(pi);
                                            }
                                        }
                                        let stroke = if pi == self.current_page {
                                            Stroke::new(2.0, pal.accent)
                                        } else {
                                            Stroke::new(1.0, pal.border)
                                        };
                                        ui.painter().rect_stroke(
                                            tr,
                                            CornerRadius::same(3),
                                            stroke,
                                            StrokeKind::Outside,
                                        );
                                        ui.painter().text(
                                            Pos2::new(r.center().x, tr.max.y + 9.0),
                                            Align2::CENTER_CENTER,
                                            format!("{}", pi + 1),
                                            FontId::monospace(11.0),
                                            if pi == self.current_page {
                                                pal.accent
                                            } else {
                                                pal.muted
                                            },
                                        );
                                    }
                                    if resp.clicked() {
                                        jump_page = Some(pi);
                                    }
                                }
                            }
                        });
                });

            for pi in need_thumbs.into_iter().take(6) {
                self.in_flight_thumbs.insert(pi);
                let _ = self.cmd_tx.send(WordCmd::RenderThumb {
                    gen_id: self.current_gen,
                    epoch: self.current_epoch,
                    page_idx: pi,
                    theme: self.theme,
                });
            }
            if let Some(p) = jump_page {
                self.jump_to_page(p + 1, &ctx);
            }
        }

        // Main continuous paginated viewport with strictly disjoint 13px draggable scrollbars
        let outer_rect = ui.available_rect_before_wrap();
        const SB_SIZE: f32 = 13.0;
        let prelim_total_h = self.total_doc_height(self.zoom);
        let has_vscroll = prelim_total_h > (outer_rect.height() as f64 - SB_SIZE as f64).max(1.0);
        let prelim_w = (outer_rect.width() - if has_vscroll { SB_SIZE } else { 0.0 }).max(80.0);
        let has_hscroll = self.max_scroll_x(self.zoom, prelim_w) > 1.0;
        let sb_right = if has_vscroll { SB_SIZE } else { 0.0 };
        let sb_bottom = if has_hscroll { SB_SIZE } else { 0.0 };

        let view_rect = Rect::from_min_max(
            outer_rect.min,
            Pos2::new(
                (outer_rect.max.x - sb_right).max(outer_rect.min.x + 80.0),
                (outer_rect.max.y - sb_bottom).max(outer_rect.min.y + 80.0),
            ),
        );
        let size_changed = (view_rect.width() - self.last_viewport_rect.width()).abs() > 2.0
            || (view_rect.height() - self.last_viewport_rect.height()).abs() > 2.0;
        self.last_viewport_rect = view_rect;
        if size_changed && self.fit_mode != PdfFitMode::Custom {
            self.recompute_fit_zoom();
        }

        let response = ui.allocate_rect(view_rect, Sense::click_and_drag());
        let painter = ui.painter_at(view_rect);
        painter.rect_filled(view_rect, 0.0, pal.stage_bg);

        let total_doc_h = self.total_doc_height(self.zoom);
        let max_y = self.max_scroll_y(self.target_zoom);
        let max_x = self.max_scroll_x(self.target_zoom, view_rect.width());
        let hover_pos = ui.input(|i| i.pointer.hover_pos());

        if ui.rect_contains_pointer(view_rect) {
            if wheel.zoom_delta.abs() > 0.1 {
                let factor = (1.0 + wheel.zoom_delta * 0.0022).clamp(0.75, 1.35);
                self.zoom_by(factor, hover_pos, &ctx);
            }
            if wheel.horiz_delta.abs() > 0.1 {
                self.target_scroll_x =
                    (self.target_scroll_x - wheel.horiz_delta as f64 * 1.6).clamp(-max_x, max_x);
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                self.target_scroll_y =
                    (self.target_scroll_y - wheel.vert_delta as f64 * 1.8).clamp(0.0, max_y);
                ctx.request_repaint();
            }
            let raw = ui.input(|i| i.smooth_scroll_delta);
            if (raw.y.abs() > 0.1 || raw.x.abs() > 0.1)
                && wheel.zoom_delta.abs() <= 0.1
                && wheel.horiz_delta.abs() <= 0.1
                && wheel.vert_delta.abs() <= 0.1
            {
                self.target_scroll_y =
                    (self.target_scroll_y - raw.y as f64 * 1.6).clamp(0.0, max_y);
                self.target_scroll_x =
                    (self.target_scroll_x - raw.x as f64 * 1.4).clamp(-max_x, max_x);
                ctx.request_repaint();
            }
        }

        self.target_scroll_y = self.target_scroll_y.clamp(0.0, max_y);
        self.scroll_y = self.scroll_y.clamp(0.0, max_y);
        self.target_scroll_x = self.target_scroll_x.clamp(-max_x, max_x);
        self.scroll_x = self.scroll_x.clamp(-max_x, max_x);

        let rows = self.spread_rows();
        let mut visible_pages: Vec<(usize, Rect)> = Vec::new();
        let mut cursor_y = PAGE_GAP as f64;
        let center_x = view_rect.center().x as f64 - self.scroll_x;
        let view_h = view_rect.height() as f64;
        let mid_doc_y = self.scroll_y + view_h * 0.35;
        let mut new_cur_page = self.current_page;

        for (left, right) in &rows {
            let (rw, rh) = self.spread_dims(*left, *right, self.zoom);
            if mid_doc_y >= cursor_y - PAGE_GAP as f64 && mid_doc_y <= cursor_y + rh + PAGE_GAP as f64 {
                new_cur_page = *left;
            }
            let screen_top = view_rect.min.y as f64 + (cursor_y - self.scroll_y);
            let screen_bot = screen_top + rh;
            if screen_bot >= view_rect.min.y as f64 - 300.0
                && screen_top <= view_rect.max.y as f64 + 300.0
            {
                let (lw, lh) = self.page_size_pt(*left);
                let l_disp_w = lw * self.zoom;
                let l_disp_h = lh * self.zoom;
                let left_x = (center_x - rw * 0.5) as f32;
                let left_rect = Rect::from_min_size(
                    Pos2::new(left_x, screen_top as f32),
                    Vec2::new(l_disp_w, l_disp_h),
                );
                visible_pages.push((*left, left_rect));

                if let Some(r_idx) = right {
                    let (rpw, rph) = self.page_size_pt(*r_idx);
                    let r_rect = Rect::from_min_size(
                        Pos2::new(left_x + l_disp_w + SPREAD_COL_GAP, screen_top as f32),
                        Vec2::new(rpw * self.zoom, rph * self.zoom),
                    );
                    visible_pages.push((*r_idx, r_rect));
                }
            }
            cursor_y += rh + PAGE_GAP as f64;
        }

        if new_cur_page != self.current_page {
            self.current_page = new_cur_page;
            if !self.page_jump_editing {
                self.page_jump_input = (new_cur_page + 1).to_string();
            }
        }
        self.last_visible_pages = visible_pages.clone();

        // Interaction: Middle / Space+drag = pan; Left drag = WordCraft exact text selection
        let space_down = ui.input(|i| i.key_down(egui::Key::Space));
        let hit_at = |p: Pos2, lay: &DocLayout| -> Option<(usize, Pos)> {
            for &(pi, sr) in &visible_pages {
                if sr.contains(p) {
                    let page = lay.pages.get(pi)?;
                    let x = (p.x - sr.min.x) / sr.width().max(1.0) * page.w;
                    let y = (p.y - sr.min.y) / sr.height().max(1.0) * page.h;
                    if let Some(pos) = lay.hit(pi, x, y, StoryRef::Body) {
                        return Some((pi, pos));
                    }
                }
            }
            None
        };

        if response.dragged_by(egui::PointerButton::Middle)
            || (space_down && response.dragged_by(egui::PointerButton::Primary))
        {
            ui.set_cursor_icon(CursorIcon::Grabbing);
            let d = response.drag_delta();
            self.scroll_y = (self.scroll_y - d.y as f64).clamp(0.0, max_y);
            self.target_scroll_y = self.scroll_y;
            self.scroll_x -= d.x as f64;
            self.target_scroll_x = self.scroll_x;
            ctx.request_repaint();
        } else if let Some(lay) = self.layout.clone() {
            if response.drag_started_by(egui::PointerButton::Primary) {
                if let Some(p) = response.interact_pointer_pos() {
                    if let Some((pi, pos)) = hit_at(p, &lay) {
                        self.sel_anchor = Some(pos.clone());
                        self.sel_focus = Some(pos);
                        self.sel_page_hint = pi;
                        self.is_dragging_sel = true;
                        ctx.request_repaint();
                    }
                }
            } else if self.is_dragging_sel && response.dragged_by(egui::PointerButton::Primary) {
                if let Some(p) = response.interact_pointer_pos() {
                    if let Some((pi, pos)) = hit_at(p, &lay) {
                        self.sel_focus = Some(pos);
                        self.sel_page_hint = pi;
                        ctx.request_repaint();
                    }
                }
            } else if response.drag_stopped() {
                self.is_dragging_sel = false;
            } else if response.clicked() {
                self.sel_anchor = None;
                self.sel_focus = None;
            } else if let Some(p) = hover_pos {
                if !space_down && visible_pages.iter().any(|(_, r)| r.contains(p)) {
                    ui.set_cursor_icon(CursorIcon::Text);
                }
            }
        }

        let active_sel_rects: Vec<(usize, [f32; 4])> = match (
            &self.doc,
            &self.layout,
            &self.sel_anchor,
            &self.sel_focus,
        ) {
            (Some(doc), Some(lay), Some(a), Some(b)) if a != b => lay
                .selection_rects(doc, a, b, self.sel_page_hint)
                .into_iter()
                .map(|(pi, r)| (pi, [r.x, r.y, r.x + r.w, r.y + r.h]))
                .collect(),
            _ => Vec::new(),
        };

        let ppp = ctx.pixels_per_point();
        let mut pages_to_request = Vec::new();
        for &(pi, pr) in &visible_pages {
            let (pw, ph) = self.page_size_pt(pi);
            painter.add(
                Shadow {
                    offset: [0, 4],
                    blur: 14,
                    spread: 0,
                    color: pal.shadow_color,
                }
                .as_shape(pr, CornerRadius::same(2)),
            );
            painter.rect_filled(pr, 2.0, pal.pdf_sheet_bg);

            if let Some(tex) = self.page_textures.get(&pi) {
                painter.image(
                    tex.id(),
                    pr,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
                self.has_rendered = true;
            } else {
                painter.text(
                    pr.center(),
                    Align2::CENTER_CENTER,
                    format!("第 {} 页渲染中…", pi + 1),
                    FontId::proportional(13.0),
                    pal.muted,
                );
                if !self.in_flight_pages.contains(&pi) {
                    pages_to_request.push(pi);
                }
            }

            // Sharp high-DPI viewport crop when zoomed beyond base texture density
            let screen_px_per_pt = self.zoom * ppp;
            let base_px_per_pt = BASE_RENDER_WIDTH_PX / pw.max(100.0);
            if pi == self.current_page && screen_px_per_pt > base_px_per_pt * 1.25 {
                let vis = pr.intersect(view_rect);
                if vis.width() > 8.0 && vis.height() > 8.0 {
                    let vis_norm = [
                        ((vis.min.x - pr.min.x) / pr.width()).clamp(0.0, 1.0),
                        ((vis.min.y - pr.min.y) / pr.height()).clamp(0.0, 1.0),
                        ((vis.max.x - pr.min.x) / pr.width()).clamp(0.0, 1.0),
                        ((vis.max.y - pr.min.y) / pr.height()).clamp(0.0, 1.0),
                    ];
                    let mut need_patch = true;
                    if let Some(patch) = &self.zoom_patch {
                        if patch.page_idx == pi {
                            let [pu0, pv0, pu1, pv1] = patch.norm_rect;
                            let patch_sr = Rect::from_min_max(
                                Pos2::new(pr.min.x + pu0 * pr.width(), pr.min.y + pv0 * pr.height()),
                                Pos2::new(
                                    pr.min.x + pu1 * pr.width(),
                                    pr.min.y + pv1 * pr.height(),
                                ),
                            );
                            painter.image(
                                patch.tex.id(),
                                patch_sr,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                            let covers = pu0 <= vis_norm[0] + 0.005
                                && pv0 <= vis_norm[1] + 0.005
                                && pu1 >= vis_norm[2] - 0.005
                                && pv1 >= vis_norm[3] - 0.005;
                            let ratio = (screen_px_per_pt / patch.scale_px_per_pt)
                                .max(patch.scale_px_per_pt / screen_px_per_pt);
                            if covers && ratio < 1.12 {
                                need_patch = false;
                            }
                        }
                    }
                    if need_patch && self.last_zoom_change.elapsed() > Duration::from_millis(90) {
                        let pad_u = (vis_norm[2] - vis_norm[0]) * 0.12;
                        let pad_v = (vis_norm[3] - vis_norm[1]) * 0.12;
                        let req_norm = [
                            (vis_norm[0] - pad_u).clamp(0.0, 1.0),
                            (vis_norm[1] - pad_v).clamp(0.0, 1.0),
                            (vis_norm[2] + pad_u).clamp(0.0, 1.0),
                            (vis_norm[3] + pad_v).clamp(0.0, 1.0),
                        ];
                        let max_side = 2600.0_f32;
                        let raw_w = (req_norm[2] - req_norm[0]) * pw * screen_px_per_pt;
                        let raw_h = (req_norm[3] - req_norm[1]) * ph * screen_px_per_pt;
                        let clamp_k = (max_side / raw_w.max(raw_h).max(1.0)).min(1.0);
                        let eff_scale = screen_px_per_pt * clamp_k;
                        let out_w = (raw_w * clamp_k).round().clamp(1.0, max_side) as u32;
                        let out_h = (raw_h * clamp_k).round().clamp(1.0, max_side) as u32;
                        let pid = self.active_patch_id.fetch_add(1, Ordering::AcqRel) + 1;
                        self.last_zoom_change = Instant::now();
                        let _ = self.cmd_tx.send(WordCmd::RenderZoomPatch {
                            gen_id: self.current_gen,
                            epoch: self.current_epoch,
                            patch_id: pid,
                            page_idx: pi,
                            norm_rect: req_norm,
                            scale_px_per_pt: eff_scale,
                            out_w,
                            out_h,
                            theme: self.theme,
                        });
                    }
                }
            }

            if search.open && !self.search_hits.is_empty() {
                for (hi, hit) in self.search_hits.iter().enumerate() {
                    for &(hpi, r_pt) in &hit.rects_pt {
                        if hpi == pi {
                            let sr = page_pt_rect_to_screen(pr, pw, ph, r_pt);
                            let col = if hi == self.active_hit {
                                Color32::from_rgba_unmultiplied(249, 115, 22, 130)
                            } else {
                                Color32::from_rgba_unmultiplied(250, 204, 21, 95)
                            };
                            painter.rect_filled(sr, CornerRadius::same(2), col);
                        }
                    }
                }
            }

            for &(tpi, r_pt) in translate_highlights {
                if tpi == pi {
                    let sr = page_pt_rect_to_screen(pr, pw, ph, r_pt);
                    painter.rect_filled(
                        sr,
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(56, 189, 248, 52),
                    );
                }
            }

            for &(spi, r_pt) in &active_sel_rects {
                if spi == pi {
                    let sr = page_pt_rect_to_screen(pr, pw, ph, r_pt);
                    painter.rect_filled(sr, CornerRadius::same(2), pal.selection_bg);
                }
            }

            painter.rect_stroke(
                pr,
                CornerRadius::same(2),
                Stroke::new(1.0, pal.border),
                StrokeKind::Outside,
            );
        }

        if let Some((last_vis, _)) = visible_pages.last() {
            let next_p = last_vis + 1;
            if next_p < total_pages
                && !self.page_textures.contains_key(&next_p)
                && !self.in_flight_pages.contains(&next_p)
            {
                pages_to_request.push(next_p);
            }
        }
        for pi in pages_to_request {
            self.in_flight_pages.insert(pi);
            let _ = self.cmd_tx.send(WordCmd::RenderPage {
                gen_id: self.current_gen,
                epoch: self.current_epoch,
                page_idx: pi,
                width_px: BASE_RENDER_WIDTH_PX,
                theme: self.theme,
            });
        }

        // Right-click context menu on Word canvas
        let mut ctx_action: Option<u8> = None;
        let has_sel = self.selected_text().is_some();
        response.context_menu(|ui| {
            ui.set_min_width(172.0);
            if has_sel && ui.button("复制选中文字   Ctrl+C").clicked() {
                ctx_action = Some(1);
                ui.close();
            }
            if ui.button("复制当前页文字").clicked() {
                ctx_action = Some(2);
                ui.close();
            }
            if ui.button("复制全文").clicked() {
                ctx_action = Some(3);
                ui.close();
            }
            ui.separator();
            if ui.button("导出当前页为 PNG…").clicked() {
                ctx_action = Some(4);
                ui.close();
            }
            ui.separator();
            if ui.button("适合宽度   W").clicked() {
                ctx_action = Some(5);
                ui.close();
            }
            if ui.button("适合整页   F").clicked() {
                ctx_action = Some(6);
                ui.close();
            }
            let markup_label = if self.show_markup {
                "✓ 隐藏修订与批注（最终版）"
            } else {
                "显示修订与批注标记"
            };
            if ui.button(markup_label).clicked() {
                ctx_action = Some(7);
                ui.close();
            }
            if ui.button("文档字数统计…").clicked() {
                ctx_action = Some(8);
                ui.close();
            }
        });
        match ctx_action {
            Some(1) => {
                if let Some(t) = self.selected_text() {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(t.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(t);
                    }
                    self.pending_toast = Some("已复制选中文字".to_string());
                }
            }
            Some(2) => {
                if let Some(t) = self.current_page_text() {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(t.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(t);
                    }
                    self.pending_toast = Some(format!("已复制第 {} 页文字", self.current_page + 1));
                }
            }
            Some(3) => {
                if let Some(t) = self.full_text() {
                    let chars = t.chars().count();
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(t.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(t);
                    }
                    self.pending_toast = Some(format!("已复制全文（{} 字）", chars));
                }
            }
            Some(4) => {
                if let Some(msg) = self.export_current_page_png() {
                    self.pending_toast = Some(msg);
                }
            }
            Some(5) => self.set_fit_width(&ctx),
            Some(6) => self.set_fit_page(&ctx),
            Some(7) => self.toggle_markup(&ctx),
            Some(8) => self.show_stats = !self.show_stats,
            _ => {}
        }

        // Disjoint 13px clickable & draggable vertical + horizontal scrollbars
        let full_painter = ui.painter_at(outer_rect);
        let (sb_hover, sb_interact, sb_pressed, sb_down) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
            )
        });
        let mut animating = false;

        if has_vscroll && max_y > 1.0 {
            let vtrack = Rect::from_min_max(
                Pos2::new(view_rect.max.x, outer_rect.min.y),
                Pos2::new(outer_rect.max.x, view_rect.max.y),
            );
            let _ = ui.allocate_rect(vtrack, Sense::hover());
            let pad = 2.0;
            let usable_h = (vtrack.height() - pad * 2.0).max(1.0);
            let ratio = (view_rect.height() as f64 / total_doc_h.max(1.0)).clamp(0.04, 1.0) as f32;
            let thumb_h = (usable_h * ratio).clamp(30.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let frac = (self.scroll_y / max_y).clamp(0.0, 1.0) as f32;
            let thumb_y = vtrack.min.y + pad + frac * travel;
            let vthumb = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new((SB_SIZE - 4.0).max(4.0), thumb_h),
            );

            let mut v_hovered = false;
            if self.dragging_vscroll.is_none() && self.dragging_hscroll.is_none() {
                if let Some(p) = sb_hover {
                    if vtrack.contains(p) {
                        v_hovered = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if sb_pressed {
                            if vthumb.contains(p) {
                                self.dragging_vscroll = Some(p.y - thumb_y);
                            } else {
                                let grab = thumb_h * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.y - grab - (vtrack.min.y + pad)) / travel).clamp(0.0, 1.0)
                                        as f64
                                } else {
                                    0.0
                                };
                                self.scroll_y = f * max_y;
                                self.target_scroll_y = self.scroll_y;
                                self.dragging_vscroll = Some(grab);
                                animating = true;
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
            if let Some(grab) = self.dragging_vscroll {
                v_hovered = true;
                ui.set_cursor_icon(CursorIcon::Grabbing);
                if sb_down {
                    if let Some(p) = sb_interact {
                        let f = if travel > 0.5 {
                            ((p.y - grab - (vtrack.min.y + pad)) / travel).clamp(0.0, 1.0) as f64
                        } else {
                            0.0
                        };
                        self.scroll_y = f * max_y;
                        self.target_scroll_y = self.scroll_y;
                        animating = true;
                        ctx.request_repaint();
                    }
                } else {
                    self.dragging_vscroll = None;
                }
            }

            full_painter.rect_filled(vtrack, 0.0, pal.sidebar_bg);
            full_painter.vline(
                vtrack.min.x + 0.5,
                vtrack.min.y..=vtrack.max.y,
                Stroke::new(1.0, pal.border),
            );
            let vcol = if self.dragging_vscroll.is_some() {
                pal.accent
            } else if v_hovered {
                pal.muted.gamma_multiply(0.95)
            } else {
                pal.muted.gamma_multiply(0.70)
            };
            full_painter.rect_filled(vthumb, CornerRadius::same(4), vcol);

            // Floating page indicator bubble while dragging vertical scrollbar
            if self.dragging_vscroll.is_some() {
                let pill_text = format!("第 {} / {} 页", self.current_page + 1, total_pages.max(1));
                let pill_w = (pill_text.chars().count() as f32 * 8.5 + 20.0).max(82.0);
                let pill_h = 24.0;
                let py = vthumb
                    .center()
                    .y
                    .clamp(view_rect.min.y + 18.0, view_rect.max.y - 18.0);
                let pill_r = Rect::from_center_size(
                    Pos2::new(vtrack.min.x - pill_w * 0.5 - 8.0, py),
                    Vec2::new(pill_w, pill_h),
                );
                full_painter.rect_filled(pill_r, CornerRadius::same(6), pal.header_bg);
                full_painter.rect_stroke(
                    pill_r,
                    CornerRadius::same(6),
                    Stroke::new(1.0, pal.accent),
                    StrokeKind::Inside,
                );
                full_painter.text(
                    pill_r.center(),
                    Align2::CENTER_CENTER,
                    pill_text,
                    FontId::proportional(11.8),
                    pal.text,
                );
            }
        } else {
            self.dragging_vscroll = None;
        }

        if has_hscroll && max_x > 1.0 {
            let htrack = Rect::from_min_max(
                Pos2::new(outer_rect.min.x, view_rect.max.y),
                Pos2::new(view_rect.max.x, outer_rect.max.y),
            );
            let _ = ui.allocate_rect(htrack, Sense::hover());
            let pad = 2.0;
            let usable_w = (htrack.width() - pad * 2.0).max(1.0);
            let span_w = (view_rect.width() as f64 + max_x * 2.0).max(1.0);
            let ratio = (view_rect.width() as f64 / span_w).clamp(0.06, 1.0) as f32;
            let thumb_w = (usable_w * ratio).clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let frac = ((self.scroll_x + max_x) / (max_x * 2.0)).clamp(0.0, 1.0) as f32;
            let thumb_x = htrack.min.x + pad + frac * travel;
            let hthumb = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, (SB_SIZE - 4.0).max(4.0)),
            );

            let mut h_hovered = false;
            if self.dragging_hscroll.is_none() && self.dragging_vscroll.is_none() {
                if let Some(p) = sb_hover {
                    if htrack.contains(p) {
                        h_hovered = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if sb_pressed {
                            if hthumb.contains(p) {
                                self.dragging_hscroll = Some(p.x - thumb_x);
                            } else {
                                let grab = thumb_w * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.x - grab - (htrack.min.x + pad)) / travel).clamp(0.0, 1.0)
                                        as f64
                                } else {
                                    0.5
                                };
                                self.scroll_x = -max_x + f * (max_x * 2.0);
                                self.target_scroll_x = self.scroll_x;
                                self.dragging_hscroll = Some(grab);
                                animating = true;
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
            if let Some(grab) = self.dragging_hscroll {
                h_hovered = true;
                ui.set_cursor_icon(CursorIcon::Grabbing);
                if sb_down {
                    if let Some(p) = sb_interact {
                        let f = if travel > 0.5 {
                            ((p.x - grab - (htrack.min.x + pad)) / travel).clamp(0.0, 1.0) as f64
                        } else {
                            0.5
                        };
                        self.scroll_x = -max_x + f * (max_x * 2.0);
                        self.target_scroll_x = self.scroll_x;
                        animating = true;
                        ctx.request_repaint();
                    }
                } else {
                    self.dragging_hscroll = None;
                }
            }

            full_painter.rect_filled(htrack, 0.0, pal.sidebar_bg);
            full_painter.hline(
                htrack.min.x..=htrack.max.x,
                htrack.min.y + 0.5,
                Stroke::new(1.0, pal.border),
            );
            let hcol = if self.dragging_hscroll.is_some() {
                pal.accent
            } else if h_hovered {
                pal.muted.gamma_multiply(0.95)
            } else {
                pal.muted.gamma_multiply(0.70)
            };
            full_painter.rect_filled(hthumb, CornerRadius::same(4), hcol);
        } else {
            self.dragging_hscroll = None;
        }

        if has_vscroll && has_hscroll {
            let corner = Rect::from_min_max(
                Pos2::new(view_rect.max.x, view_rect.max.y),
                outer_rect.max,
            );
            full_painter.rect_filled(corner, 0.0, pal.sidebar_bg);
        }

        // Optional Word Document Statistics floating modal
        if self.show_stats {
            if let Some(doc) = &self.doc {
                let raw_text = clean_raw_slice(&doc.final_text(StoryRef::Body));
                let chars_all = raw_text.chars().count();
                let chars_no_ws = raw_text.chars().filter(|c| !c.is_whitespace()).count();
                let cjk_count = raw_text
                    .chars()
                    .filter(|&c| {
                        ('\u{4E00}'..='\u{9FFF}').contains(&c)
                            || ('\u{3400}'..='\u{4DBF}').contains(&c)
                    })
                    .count();
                let paragraphs = doc.paragraph_count();
                let tables = doc
                    .body
                    .iter()
                    .filter(|b| matches!(b.as_ref(), Block::Table(_)))
                    .count();
                let images = doc.media.len();
                let comments = doc.comments.len();
                let words = doc.word_count_including_notes();

                let mut close_stats = false;
                egui::Area::new(egui::Id::NULL.with(("wc_stats_modal", &self.path)))
                    .order(egui::Order::Foreground)
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(&ctx, |ui| {
                        Frame::NONE
                            .fill(pal.header_bg)
                            .stroke(Stroke::new(1.0, pal.border))
                            .corner_radius(CornerRadius::same(10))
                            .shadow(Shadow {
                                offset: [0, 8],
                                blur: 24,
                                spread: 0,
                                color: pal.shadow_color,
                            })
                            .inner_margin(Margin::symmetric(20, 16))
                            .show(ui, |ui| {
                                ui.set_min_width(300.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Word 文档字数统计")
                                            .size(14.5)
                                            .strong()
                                            .color(pal.text),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if crate::ui_kit::close_circle_button(
                                                ui,
                                                &pal,
                                                22.0,
                                                "关闭统计",
                                            )
                                            .clicked()
                                            {
                                                close_stats = true;
                                            }
                                        },
                                    );
                                });
                                ui.add_space(10.0);
                                egui::Grid::new("wc_stats_grid")
                                    .num_columns(2)
                                    .spacing([28.0, 6.0])
                                    .show(ui, |ui| {
                                        for (label, val) in [
                                            ("总页数", format!("{} 页", total_pages)),
                                            ("字数（含脚注/尾注）", format!("{}", words)),
                                            ("字符数（含空格）", format!("{}", chars_all)),
                                            ("字符数（不含空格）", format!("{}", chars_no_ws)),
                                            ("中文汉字", format!("{}", cjk_count)),
                                            ("段落数", format!("{}", paragraphs)),
                                            ("表格数", format!("{}", tables)),
                                            ("嵌入图片/媒体", format!("{}", images)),
                                            ("批注数", format!("{}", comments)),
                                            ("文件大小", format_bytes(self.file_size)),
                                        ] {
                                            ui.label(
                                                RichText::new(label).size(12.4).color(pal.muted),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(val)
                                                            .size(12.4)
                                                            .strong()
                                                            .color(pal.text),
                                                    );
                                                },
                                            );
                                            ui.end_row();
                                        }
                                    });
                            });
                    });
                if close_stats {
                    self.show_stats = false;
                }
            }
        }

        animating
    }
}

fn page_pt_rect_to_screen(page_rect: Rect, page_w_pt: f32, page_h_pt: f32, r_pt: [f32; 4]) -> Rect {
    let sx = page_rect.width() / page_w_pt.max(1.0);
    let sy = page_rect.height() / page_h_pt.max(1.0);
    Rect::from_min_max(
        Pos2::new(page_rect.min.x + r_pt[0] * sx, page_rect.min.y + r_pt[1] * sy),
        Pos2::new(page_rect.min.x + r_pt[2] * sx, page_rect.min.y + r_pt[3] * sy),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wordcraft_roundtrip_layouts_and_renders_page_with_selection() {
        let mut doc = Document::from_text("Research Overview\n实验结果与讨论：PeekView 极速排版。");
        doc.ensure_nonempty();
        let bytes = wordcraft_docx::write(&doc).expect("write docx");
        let parsed = wordcraft_docx::read(&bytes).expect("read docx");
        let mut cache = LayoutCache::default();
        let lay = wordcraft_layout::layout(&parsed, &mut cache, &LayoutOptions::default());
        assert!(!lay.pages.is_empty());
        let rendered = render_page(&parsed, &lay.pages[0], 1.0, &RenderOptions::default());
        assert!(rendered.width > 300 && rendered.height > 400);
        let text = parsed.final_text(StoryRef::Body);
        assert!(text.contains("Research Overview"));
        assert!(text.contains("实验结果与讨论"));
    }
}
