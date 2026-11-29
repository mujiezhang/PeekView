// High-performance PDF Reader powered by dynamic PDFium (`pdfium.dll`).
// Features:
// - Instant first-screen for large PDFs (reads page sizes only, renders Page 1 immediately)
// - Collapsible resizable left sidebar with virtualized page thumbnails (low-priority queue)
//   AND native PDF bookmark / outline tree navigation
// - Continuous virtualized scrolling with HiDPI crisp zoom re-render & LRU page cache
// - Page rotation (0/90/180/270 deg) with synchronized FPDF_PageToDevice text selection
// - Reading color modes (Normal / Sepia eye-care / Dark-inverted night mode)
// - Exact CJK & English text selection + Ctrl+C copy (zoom- & DPI-invariant)
// - Background full-document Ctrl+F text search with in-page highlights & jump navigation

use crate::pdf_ffi::{PdfColorMode, PdfDocument, PdfOutlineItem, PdfPageTextLayer, PdfiumLib};
use crate::theme::AppTheme;
use crate::ui_kit;
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, Sender, select_biased, unbounded};
use egui::{
    Align, Color32, ColorImage, Context, CursorIcon, FontId, Frame, Margin, Pos2,
    Rect, RichText, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const PAGE_GAP: f32 = 16.0;
const SPREAD_COL_GAP: f32 = 16.0;
const MAX_CACHED_PAGES: usize = 24;
const MAX_CACHED_THUMBS: usize = 48;
const MAX_RENDER_SIDE: u32 = 4096;
const THUMB_WIDTH_PX: u32 = 170;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfPageLayout {
    SinglePage,
    TwoPageSpread,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfFitMode {
    FitWidth,
    FitPage,
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarTab {
    Thumbnails,
    Outline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DocCharPos {
    page: usize,
    char_idx: usize,
}

#[derive(Clone, Debug)]
struct PdfSearchHit {
    page: usize,
    char_start: usize,
    char_end: usize, // exclusive in page text layer
}

struct CachedPageTex {
    tex: TextureHandle,
    pixel_w: u32,
}

enum PdfCommand {
    OpenDoc {
        gen_id: u64,
        path: PathBuf,
        initial_width_px: u32,
        color_mode: PdfColorMode,
    },
    RenderPage {
        gen_id: u64,
        page_index: usize,
        width: u32,
        height: u32,
        rotate: u8,
        color_mode: PdfColorMode,
        need_text: bool,
    },
    ExtractText {
        gen_id: u64,
        page_index: usize,
        rotate: u8,
    },
    Search {
        gen_id: u64,
        search_id: u64,
        query: String,
        case_sensitive: bool,
    },
    CloseDoc,
}

struct ThumbCommand {
    gen_id: u64,
    page_index: usize,
    width: u32,
    height: u32,
    rotate: u8,
    color_mode: PdfColorMode,
}

enum PdfEvent {
    DocOpened {
        gen_id: u64,
        page_sizes: Vec<(f32, f32)>,
        outline: Vec<PdfOutlineItem>,
    },
    DocError {
        gen_id: u64,
        error: String,
    },
    PageRendered {
        gen_id: u64,
        page_index: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        text_layer: Option<PdfPageTextLayer>,
    },
    ThumbRendered {
        gen_id: u64,
        page_index: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    TextReady {
        gen_id: u64,
        page_index: usize,
        text_layer: PdfPageTextLayer,
    },
    SearchProgress {
        gen_id: u64,
        search_id: u64,
        hits: Vec<PdfSearchHit>,
        done: bool,
    },
}

/// Preload handle created in `main()` before GPU init so Page 1 renders in parallel with window creation.
pub struct PdfPreload {
    active_gen: Arc<AtomicU64>,
    active_search: Arc<AtomicU64>,
    cmd_tx: Sender<PdfCommand>,
    thumb_tx: Sender<ThumbCommand>,
    evt_rx: Receiver<PdfEvent>,
    ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,
    path: PathBuf,
    color_mode: PdfColorMode,
}

impl PdfPreload {
    pub fn start(path: PathBuf, color_mode: PdfColorMode) -> Self {
        let active_gen = Arc::new(AtomicU64::new(1));
        let active_search = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = unbounded();
        let (thumb_tx, thumb_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();
        let ctx_slot = Arc::new(parking_lot::Mutex::new(None));

        spawn_pdf_worker(
            Arc::clone(&active_gen),
            Arc::clone(&active_search),
            cmd_rx,
            thumb_rx,
            evt_tx,
            Arc::clone(&ctx_slot),
        );

        let _ = cmd_tx.send(PdfCommand::OpenDoc {
            gen_id: 1,
            path: path.clone(),
            initial_width_px: 1400,
            color_mode,
        });

        Self {
            active_gen,
            active_search,
            cmd_tx,
            thumb_tx,
            evt_rx,
            ctx_slot,
            path,
            color_mode,
        }
    }
}

fn spawn_pdf_worker(
    active_gen: Arc<AtomicU64>,
    active_search: Arc<AtomicU64>,
    cmd_rx: Receiver<PdfCommand>,
    thumb_rx: Receiver<ThumbCommand>,
    evt_tx: Sender<PdfEvent>,
    ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,
) {
    std::thread::Builder::new()
        .name("peekview-pdfium".to_string())
        .spawn(move || {
            let wake = || {
                if let Some(ctx) = ctx_slot.lock().as_ref() {
                    ctx.request_repaint();
                }
            };

            let mut pdfium: Option<Arc<PdfiumLib>> = None;
            let mut doc: Option<PdfDocument> = None;
            let mut doc_gen: u64 = 0;

            loop {
                // Always prioritize main viewport commands over low-priority sidebar thumbnails.
                enum NextWork {
                    Main(PdfCommand),
                    Thumb(ThumbCommand),
                    Done,
                }
                let work = if let Ok(c) = cmd_rx.try_recv() {
                    NextWork::Main(c)
                } else {
                    select_biased! {
                        recv(cmd_rx) -> msg => match msg {
                            Ok(c) => NextWork::Main(c),
                            Err(_) => NextWork::Done,
                        },
                        recv(thumb_rx) -> msg => match msg {
                            Ok(t) => NextWork::Thumb(t),
                            Err(_) => NextWork::Done,
                        },
                    }
                };

                match work {
                    NextWork::Done => break,
                    NextWork::Thumb(t) => {
                        if active_gen.load(Ordering::Acquire) != t.gen_id || doc_gen != t.gen_id {
                            continue;
                        }
                        if let Some(d) = &doc {
                            if let Ok(rgba) = d.render_page_rgba(
                                t.page_index,
                                t.width,
                                t.height,
                                t.rotate,
                                t.color_mode,
                            ) {
                                if active_gen.load(Ordering::Acquire) == t.gen_id {
                                    let _ = evt_tx.send(PdfEvent::ThumbRendered {
                                        gen_id: t.gen_id,
                                        page_index: t.page_index,
                                        width: t.width,
                                        height: t.height,
                                        rgba,
                                    });
                                    wake();
                                }
                            }
                        }
                    }
                    NextWork::Main(cmd) => match cmd {
                        PdfCommand::CloseDoc => {
                            doc = None;
                        }
                        PdfCommand::OpenDoc {
                            gen_id,
                            path,
                            initial_width_px,
                            color_mode,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id {
                                continue;
                            }
                            if pdfium.is_none() {
                                match PdfiumLib::load() {
                                    Ok(lib) => pdfium = Some(Arc::new(lib)),
                                    Err(e) => {
                                        let _ = evt_tx.send(PdfEvent::DocError { gen_id, error: e });
                                        wake();
                                        continue;
                                    }
                                }
                            }
                            let lib = pdfium.as_ref().unwrap();
                            match lib.open_document(&path) {
                                Ok(opened) => {
                                    if active_gen.load(Ordering::Acquire) != gen_id {
                                        continue;
                                    }
                                    let sizes = opened.page_sizes.clone();
                                    let outline = opened.extract_outline();
                                    doc = Some(opened);
                                    doc_gen = gen_id;
                                    let _ = evt_tx.send(PdfEvent::DocOpened {
                                        gen_id,
                                        page_sizes: sizes.clone(),
                                        outline,
                                    });
                                    wake();

                                    // Immediately render Page 1 + text layer right away for fastest possible first screen!
                                    if let (Some(d), Some(&(pw, ph))) = (&doc, sizes.first()) {
                                        if active_gen.load(Ordering::Acquire) == gen_id {
                                            let w = initial_width_px.clamp(320, 2400);
                                            let h = ((w as f32 * ph / pw.max(1.0)).round() as u32)
                                                .clamp(320, 3600);
                                            if let Ok(rgba) =
                                                d.render_page_rgba(0, w, h, 0, color_mode)
                                            {
                                                let text_layer = d.extract_page_text(0, 0).ok();
                                                if active_gen.load(Ordering::Acquire) == gen_id {
                                                    let _ = evt_tx.send(PdfEvent::PageRendered {
                                                        gen_id,
                                                        page_index: 0,
                                                        width: w,
                                                        height: h,
                                                        rgba,
                                                        text_layer,
                                                    });
                                                    wake();
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    if active_gen.load(Ordering::Acquire) == gen_id {
                                        let _ = evt_tx.send(PdfEvent::DocError { gen_id, error: e });
                                        wake();
                                    }
                                }
                            }
                        }
                        PdfCommand::RenderPage {
                            gen_id,
                            page_index,
                            width,
                            height,
                            rotate,
                            color_mode,
                            need_text,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id || doc_gen != gen_id {
                                continue;
                            }
                            if let Some(d) = &doc {
                                if let Ok(rgba) = d.render_page_rgba(
                                    page_index,
                                    width,
                                    height,
                                    rotate,
                                    color_mode,
                                ) {
                                    if active_gen.load(Ordering::Acquire) != gen_id {
                                        continue;
                                    }
                                    let text_layer = if need_text {
                                        d.extract_page_text(page_index, rotate).ok()
                                    } else {
                                        None
                                    };
                                    if active_gen.load(Ordering::Acquire) == gen_id {
                                        let _ = evt_tx.send(PdfEvent::PageRendered {
                                            gen_id,
                                            page_index,
                                            width,
                                            height,
                                            rgba,
                                            text_layer,
                                        });
                                        wake();
                                    }
                                }
                            }
                        }
                        PdfCommand::ExtractText {
                            gen_id,
                            page_index,
                            rotate,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id || doc_gen != gen_id {
                                continue;
                            }
                            if let Some(d) = &doc {
                                if let Ok(text_layer) = d.extract_page_text(page_index, rotate) {
                                    if active_gen.load(Ordering::Acquire) == gen_id {
                                        let _ = evt_tx.send(PdfEvent::TextReady {
                                            gen_id,
                                            page_index,
                                            text_layer,
                                        });
                                        wake();
                                    }
                                }
                            }
                        }
                        PdfCommand::Search {
                            gen_id,
                            search_id,
                            query,
                            case_sensitive,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id
                                || active_search.load(Ordering::Acquire) != search_id
                                || doc_gen != gen_id
                            {
                                continue;
                            }
                            let Some(d) = &doc else { continue };
                            let total_pages = d.page_count();
                            let needle_chars: Vec<char> = if case_sensitive {
                                query.chars().collect()
                            } else {
                                query.to_lowercase().chars().collect()
                            };
                            if needle_chars.is_empty() {
                                let _ = evt_tx.send(PdfEvent::SearchProgress {
                                    gen_id,
                                    search_id,
                                    hits: Vec::new(),
                                    done: true,
                                });
                                wake();
                                continue;
                            }

                            let mut batch_hits: Vec<PdfSearchHit> = Vec::new();
                            let mut last_flush = Instant::now();

                            for p in 0..total_pages {
                                if active_gen.load(Ordering::Acquire) != gen_id
                                    || active_search.load(Ordering::Acquire) != search_id
                                {
                                    break;
                                }
                                if let Ok(page_chars) = d.extract_page_plain_chars(p) {
                                    let hay: Vec<char> = if case_sensitive {
                                        page_chars
                                    } else {
                                        page_chars
                                            .iter()
                                            .map(|c| c.to_lowercase().next().unwrap_or(*c))
                                            .collect()
                                    };
                                    let nlen = needle_chars.len();
                                    if hay.len() >= nlen {
                                        let mut i = 0usize;
                                        while i + nlen <= hay.len() {
                                            if hay[i..i + nlen] == needle_chars[..] {
                                                batch_hits.push(PdfSearchHit {
                                                    page: p,
                                                    char_start: i,
                                                    char_end: i + nlen,
                                                });
                                                i += nlen;
                                            } else {
                                                i += 1;
                                            }
                                        }
                                    }
                                }
                                if !batch_hits.is_empty()
                                    && last_flush.elapsed() >= Duration::from_millis(45)
                                {
                                    let _ = evt_tx.send(PdfEvent::SearchProgress {
                                        gen_id,
                                        search_id,
                                        hits: std::mem::take(&mut batch_hits),
                                        done: false,
                                    });
                                    wake();
                                    last_flush = Instant::now();
                                }
                            }

                            if active_gen.load(Ordering::Acquire) == gen_id
                                && active_search.load(Ordering::Acquire) == search_id
                            {
                                let _ = evt_tx.send(PdfEvent::SearchProgress {
                                    gen_id,
                                    search_id,
                                    hits: batch_hits,
                                    done: true,
                                });
                                wake();
                            }
                        }
                    },
                }
            }
        })
        .ok();
}

pub struct PdfViewer {
    active_gen: Arc<AtomicU64>,
    active_search: Arc<AtomicU64>,
    current_gen: u64,
    current_search_id: u64,
    cmd_tx: Sender<PdfCommand>,
    thumb_tx: Sender<ThumbCommand>,
    evt_rx: Receiver<PdfEvent>,
    _ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,

    pub current_path: PathBuf,
    pub page_sizes: Vec<(f32, f32)>,
    pub outline: Vec<PdfOutlineItem>,
    pub loading: bool,
    pub error: Option<String>,
    pub has_rendered_page: bool,

    // Collapsible left preview sidebar (Thumbnails + Outline)
    pub show_sidebar: bool,
    sidebar_user_toggled: bool,
    pub sidebar_tab: SidebarTab,
    thumb_textures: HashMap<usize, TextureHandle>,
    thumb_lru: VecDeque<usize>,
    in_flight_thumbs: HashSet<usize>,
    sidebar_follow_page: Option<usize>,

    // Rotation, page layout (Single vs Two-Page Spread), and reading tint
    pub page_layout: PdfPageLayout,
    pub rotation_quarters: u8,
    pub color_mode: PdfColorMode,

    // Cached page bitmaps & text layers
    page_textures: HashMap<usize, CachedPageTex>,
    page_lru: VecDeque<usize>,
    in_flight_renders: HashMap<usize, (u32, u32)>,
    text_layers: HashMap<usize, PdfPageTextLayer>,
    in_flight_text: HashSet<usize>,

    // Continuous scroll & zoom state (smooth 120 FPS motion)
    pub fit_mode: PdfFitMode,
    pub zoom: f32, // logical pixels per PDF point (1.0 = 72 DPI, 1.333 = 96 DPI 100%)
    target_zoom: f32,
    scroll_y: f32,
    target_scroll_y: f32,
    scroll_x: f32,
    target_scroll_x: f32,
    last_zoom_change: Instant,
    last_viewport_rect: Rect,

    pub current_page: usize, // 0-based page near top-center of viewport
    pub page_jump_input: String,
    pub page_jump_editing: bool,

    // Text selection state
    sel_anchor: Option<DocCharPos>,
    sel_focus: Option<DocCharPos>,
    is_selecting: bool,
    is_panning: bool,

    // Search hits
    search_hits: Vec<PdfSearchHit>,
    active_hit_idx: usize,
    last_search_query: String,
    last_search_case: bool,

    // Rendered visible pages cached from latest frame for instant hover-paragraph translation
    last_visible_pages: Vec<(usize, Rect)>,
}

/// Result of hovering a PDF paragraph for native `@pdfcraft-translator` translation.
#[derive(Clone, Debug)]
pub struct PdfParagraphHit {
    pub page_index: usize,
    pub text: String,
    pub highlight_rects: Vec<(usize, [f32; 4])>,
    pub anchor_screen_rect: Rect,
}

impl Drop for PdfViewer {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

impl PdfViewer {
    pub fn new(ctx: Context) -> Self {
        let active_gen = Arc::new(AtomicU64::new(0));
        let active_search = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = unbounded();
        let (thumb_tx, thumb_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();
        let ctx_slot = Arc::new(parking_lot::Mutex::new(Some(ctx)));
        spawn_pdf_worker(
            Arc::clone(&active_gen),
            Arc::clone(&active_search),
            cmd_rx,
            thumb_rx,
            evt_tx,
            Arc::clone(&ctx_slot),
        );
        Self::empty_with_handles(
            active_gen,
            active_search,
            0,
            cmd_tx,
            thumb_tx,
            evt_rx,
            ctx_slot,
            PathBuf::new(),
            false,
            PdfColorMode::Normal,
        )
    }

    pub fn from_preload(preload: PdfPreload, ctx: Context) -> Self {
        *preload.ctx_slot.lock() = Some(ctx);
        Self::empty_with_handles(
            preload.active_gen,
            preload.active_search,
            1,
            preload.cmd_tx,
            preload.thumb_tx,
            preload.evt_rx,
            preload.ctx_slot,
            preload.path,
            true,
            preload.color_mode,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn empty_with_handles(
        active_gen: Arc<AtomicU64>,
        active_search: Arc<AtomicU64>,
        current_gen: u64,
        cmd_tx: Sender<PdfCommand>,
        thumb_tx: Sender<ThumbCommand>,
        evt_rx: Receiver<PdfEvent>,
        ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,
        current_path: PathBuf,
        loading: bool,
        color_mode: PdfColorMode,
    ) -> Self {
        Self {
            active_gen,
            active_search,
            current_gen,
            current_search_id: 0,
            cmd_tx,
            thumb_tx,
            evt_rx,
            _ctx_slot: ctx_slot,
            current_path,
            page_sizes: Vec::new(),
            outline: Vec::new(),
            loading,
            error: None,
            has_rendered_page: false,
            show_sidebar: true,
            sidebar_user_toggled: false,
            sidebar_tab: SidebarTab::Thumbnails,
            thumb_textures: HashMap::new(),
            thumb_lru: VecDeque::new(),
            in_flight_thumbs: HashSet::new(),
            sidebar_follow_page: None,
            page_layout: PdfPageLayout::SinglePage,
            rotation_quarters: 0,
            color_mode,
            page_textures: HashMap::new(),
            page_lru: VecDeque::new(),
            in_flight_renders: HashMap::new(),
            text_layers: HashMap::new(),
            in_flight_text: HashSet::new(),
            fit_mode: PdfFitMode::FitWidth,
            zoom: 1.333,
            target_zoom: 1.333,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            last_zoom_change: Instant::now() - Duration::from_secs(1),
            last_viewport_rect: Rect::NOTHING,
            current_page: 0,
            page_jump_input: "1".to_string(),
            page_jump_editing: false,
            sel_anchor: None,
            sel_focus: None,
            is_selecting: false,
            is_panning: false,
            search_hits: Vec::new(),
            active_hit_idx: 0,
            last_search_query: String::new(),
            last_search_case: false,
            last_visible_pages: Vec::new(),
        }
    }

    pub fn cancel_pending(&mut self) {
        let next = self.current_gen.wrapping_add(1);
        self.current_gen = next;
        self.active_gen.store(next, Ordering::Release);
        let _ = self.cmd_tx.send(PdfCommand::CloseDoc);
    }

    pub fn open_path(&mut self, path: PathBuf, ctx: &Context) {
        let gen_id = self.current_gen.wrapping_add(1);
        self.current_gen = gen_id;
        self.active_gen.store(gen_id, Ordering::Release);
        self.current_path = path.clone();
        self.page_sizes.clear();
        self.outline.clear();
        self.page_textures.clear();
        self.page_lru.clear();
        self.in_flight_renders.clear();
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        self.in_flight_thumbs.clear();
        self.text_layers.clear();
        self.in_flight_text.clear();
        self.loading = true;
        self.error = None;
        self.has_rendered_page = false;
        self.rotation_quarters = 0;
        self.fit_mode = PdfFitMode::FitWidth;
        self.scroll_y = 0.0;
        self.target_scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
        self.current_page = 0;
        self.page_jump_input = "1".to_string();
        self.sidebar_user_toggled = false;
        self.sidebar_follow_page = Some(0);
        self.sel_anchor = None;
        self.sel_focus = None;
        self.search_hits.clear();
        self.last_search_query.clear();

        let initial_w = if self.last_viewport_rect.width() > 200.0 {
            ((self.last_viewport_rect.width() - 48.0) * ctx.pixels_per_point()).round() as u32
        } else {
            1400
        };
        let _ = self.cmd_tx.send(PdfCommand::OpenDoc {
            gen_id,
            path,
            initial_width_px: initial_w,
            color_mode: self.color_mode,
        });
        ctx.request_repaint();
    }

    pub fn toggle_sidebar(&mut self, ctx: &Context) {
        self.show_sidebar = !self.show_sidebar;
        self.sidebar_user_toggled = true;
        ctx.request_repaint();
    }

    pub fn rotate_cw(&mut self, ctx: &Context) {
        self.rotation_quarters = (self.rotation_quarters + 1) % 4;
        self.invalidate_rendered_caches(true, ctx);
    }

    pub fn rotate_ccw(&mut self, ctx: &Context) {
        self.rotation_quarters = (self.rotation_quarters + 3) % 4;
        self.invalidate_rendered_caches(true, ctx);
    }

    pub fn set_page_layout(&mut self, layout: PdfPageLayout, ctx: &Context) {
        if self.page_layout == layout {
            return;
        }
        let anchor_page = self.current_page;
        self.page_layout = layout;
        if self.fit_mode != PdfFitMode::Custom {
            self.recompute_fit_zoom();
        }
        let y = self.page_top_y(anchor_page, self.target_zoom);
        self.scroll_y = y;
        self.target_scroll_y = y;
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn set_color_mode(&mut self, mode: PdfColorMode, ctx: &Context) {
        if self.color_mode != mode {
            self.color_mode = mode;
            self.invalidate_rendered_caches(false, ctx);
        }
    }

    fn spread_rows(&self) -> Vec<(usize, Option<usize>)> {
        let n = self.page_sizes.len();
        match self.page_layout {
            PdfPageLayout::SinglePage => (0..n).map(|i| (i, None)).collect(),
            PdfPageLayout::TwoPageSpread => {
                let mut rows = Vec::with_capacity((n + 1) / 2);
                let mut i = 0;
                while i < n {
                    let right = if i + 1 < n { Some(i + 1) } else { None };
                    rows.push((i, right));
                    i += 2;
                }
                rows
            }
        }
    }

    fn spread_dimensions(&self, left: usize, right: Option<usize>, zoom: f32) -> (f32, f32) {
        let (lw, lh) = self.effective_page_size(left);
        if let Some(r) = right {
            let (rw, rh) = self.effective_page_size(r);
            (lw * zoom + SPREAD_COL_GAP + rw * zoom, lh.max(rh) * zoom)
        } else {
            (lw * zoom, lh * zoom)
        }
    }

    fn invalidate_rendered_caches(&mut self, clear_text: bool, ctx: &Context) {
        self.page_textures.clear();
        self.page_lru.clear();
        self.in_flight_renders.clear();
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        self.in_flight_thumbs.clear();
        if clear_text {
            self.text_layers.clear();
            self.in_flight_text.clear();
            self.clear_selection();
        }
        if self.fit_mode != PdfFitMode::Custom {
            self.recompute_fit_zoom();
        }
        ctx.request_repaint();
    }

    #[inline]
    fn effective_page_size(&self, page_index: usize) -> (f32, f32) {
        let (pw, ph) = self.page_sizes[page_index];
        if self.rotation_quarters % 2 == 1 {
            (ph, pw)
        } else {
            (pw, ph)
        }
    }

    pub fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    pub fn zoom_percent(&self) -> f32 {
        (self.zoom / (96.0 / 72.0)) * 100.0
    }

    pub fn set_fit_width(&mut self, ctx: &Context) {
        self.fit_mode = PdfFitMode::FitWidth;
        self.recompute_fit_zoom();
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn set_fit_page(&mut self, ctx: &Context) {
        self.fit_mode = PdfFitMode::FitPage;
        self.recompute_fit_zoom();
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn zoom_by(&mut self, factor: f32, anchor: Option<Pos2>, ctx: &Context) {
        self.fit_mode = PdfFitMode::Custom;
        let old_target = self.target_zoom;
        let new_target = (old_target * factor).clamp(0.3, 8.0);
        if (new_target - old_target).abs() < 1e-5 {
            return;
        }
        let ratio = new_target / old_target;
        let vp = self.last_viewport_rect;
        if vp.width() > 10.0 && vp.height() > 10.0 {
            let pt = anchor.unwrap_or(vp.center());
            let rel_y = pt.y - vp.min.y;
            let rel_x = pt.x - vp.center().x;
            self.target_scroll_y = ((self.target_scroll_y + rel_y) * ratio - rel_y).max(0.0);
            self.target_scroll_x = (self.target_scroll_x + rel_x) * ratio - rel_x;
        }
        self.target_zoom = new_target;
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn jump_to_page(&mut self, page_1based: usize, ctx: &Context) {
        if self.page_sizes.is_empty() {
            return;
        }
        let p = page_1based.saturating_sub(1).min(self.page_sizes.len() - 1);
        let y = self.page_top_y(p, self.target_zoom);
        self.target_scroll_y = y;
        self.scroll_y = y;
        self.current_page = p;
        self.page_jump_input = (p + 1).to_string();
        self.sidebar_follow_page = Some(p);
        ctx.request_repaint();
    }

    pub fn scroll_by_delta(&mut self, delta_y: f32, ctx: &Context) {
        let max_y = self.max_scroll_y(self.target_zoom);
        self.target_scroll_y = (self.target_scroll_y + delta_y).clamp(0.0, max_y);
        ctx.request_repaint();
    }

    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_focus = None;
        self.is_selecting = false;
    }

    pub fn select_current_page(&mut self) {
        if let Some(layer) = self.text_layers.get(&self.current_page) {
            if !layer.chars.is_empty() {
                self.sel_anchor = Some(DocCharPos {
                    page: self.current_page,
                    char_idx: 0,
                });
                self.sel_focus = Some(DocCharPos {
                    page: self.current_page,
                    char_idx: layer.chars.len() - 1,
                });
            }
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (a, b) = (self.sel_anchor?, self.sel_focus?);
        let (start, end) = if a <= b { (a, b) } else { (b, a) };

        let mut out = String::new();
        for p in start.page..=end.page {
            if p > start.page && !out.ends_with('\n') {
                out.push('\n');
            }
            let Some(layer) = self.text_layers.get(&p) else {
                continue;
            };
            if layer.chars.is_empty() {
                continue;
            }
            let c0 = if p == start.page {
                start.char_idx.min(layer.chars.len() - 1)
            } else {
                0
            };
            let c1 = if p == end.page {
                end.char_idx.min(layer.chars.len() - 1)
            } else {
                layer.chars.len() - 1
            };
            if c0 > c1 {
                continue;
            }
            out.push_str(&extract_text_range(layer, c0, c1));
        }
        if out.is_empty() { None } else { Some(out) }
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, ctx: &Context) {
        if search.query == self.last_search_query && search.case_sensitive == self.last_search_case
        {
            return;
        }
        self.last_search_query = search.query.clone();
        self.last_search_case = search.case_sensitive;
        self.search_hits.clear();
        self.active_hit_idx = 0;

        let sid = self.current_search_id.wrapping_add(1);
        self.current_search_id = sid;
        self.active_search.store(sid, Ordering::Release);

        if search.query.is_empty() || self.page_sizes.is_empty() {
            search.reset_results();
            return;
        }

        search.total_matches = 0;
        search.current_match = 0;
        search.searching = true;
        let _ = self.cmd_tx.send(PdfCommand::Search {
            gen_id: self.current_gen,
            search_id: sid,
            query: search.query.clone(),
            case_sensitive: search.case_sensitive,
        });
        ctx.request_repaint();
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
        if self.search_hits.is_empty() {
            return;
        }
        let len = self.search_hits.len() as isize;
        self.active_hit_idx = (self.active_hit_idx as isize + delta).rem_euclid(len) as usize;
        search.current_match = self.active_hit_idx + 1;
        let hit = self.search_hits[self.active_hit_idx].clone();
        self.scroll_to_search_hit(&hit, ctx);
    }

    fn scroll_to_search_hit(&mut self, hit: &PdfSearchHit, ctx: &Context) {
        let mut y = self.page_top_y(hit.page, self.target_zoom);
        if let Some(layer) = self.text_layers.get(&hit.page) {
            if let Some(ch) = layer.chars.get(hit.char_start) {
                if ch.has_box {
                    let (_, ph) = self.effective_page_size(hit.page);
                    y += ch.rect[1] * ph * self.target_zoom
                        - (self.last_viewport_rect.height() * 0.35).max(80.0);
                }
            }
        } else if !self.in_flight_text.contains(&hit.page) {
            self.in_flight_text.insert(hit.page);
            let _ = self.cmd_tx.send(PdfCommand::ExtractText {
                gen_id: self.current_gen,
                page_index: hit.page,
                rotate: self.rotation_quarters,
            });
        }
        let max_y = self.max_scroll_y(self.target_zoom);
        self.target_scroll_y = y.clamp(0.0, max_y);
        self.sidebar_follow_page = Some(hit.page);
        ctx.request_repaint();
    }

    fn recompute_fit_zoom(&mut self) {
        if self.page_sizes.is_empty() || self.last_viewport_rect.width() < 40.0 {
            return;
        }
        let cur = self.current_page.min(self.page_sizes.len() - 1);
        let avail_w = (self.last_viewport_rect.width() - 48.0).max(120.0);
        let avail_h = (self.last_viewport_rect.height() - 32.0).max(120.0);

        let (eff_w, eff_h, extra_gap) = match self.page_layout {
            PdfPageLayout::SinglePage => {
                let (pw, ph) = self.effective_page_size(cur);
                (pw, ph, 0.0)
            }
            PdfPageLayout::TwoPageSpread => {
                let left = (cur / 2) * 2;
                let (lw, lh) = self.effective_page_size(left);
                if left + 1 < self.page_sizes.len() {
                    let (rw, rh) = self.effective_page_size(left + 1);
                    (lw + rw, lh.max(rh), SPREAD_COL_GAP)
                } else {
                    (lw, lh, 0.0)
                }
            }
        };

        let z = match self.fit_mode {
            PdfFitMode::FitWidth => ((avail_w - extra_gap).max(80.0) / eff_w.max(1.0)).clamp(0.25, 6.0),
            PdfFitMode::FitPage => ((avail_w - extra_gap).max(80.0) / eff_w.max(1.0))
                .min(avail_h / eff_h.max(1.0))
                .clamp(0.25, 6.0),
            PdfFitMode::Custom => self.target_zoom,
        };
        let old = self.zoom.max(0.01);
        let ratio = z / old;
        self.zoom = z;
        self.target_zoom = z;
        self.scroll_y = (self.scroll_y * ratio).max(0.0);
        self.target_scroll_y = self.scroll_y;
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
    }

    fn page_top_y(&self, page_index: usize, zoom: f32) -> f32 {
        let mut y = PAGE_GAP;
        for (left, right) in self.spread_rows() {
            if left == page_index || right == Some(page_index) {
                return y;
            }
            let (_, rh) = self.spread_dimensions(left, right, zoom);
            y += rh + PAGE_GAP;
        }
        y
    }

    fn total_doc_height(&self, zoom: f32) -> f32 {
        let mut h = PAGE_GAP;
        for (left, right) in self.spread_rows() {
            let (_, rh) = self.spread_dimensions(left, right, zoom);
            h += rh + PAGE_GAP;
        }
        h
    }

    fn max_scroll_y(&self, zoom: f32) -> f32 {
        (self.total_doc_height(zoom) - self.last_viewport_rect.height()).max(0.0)
    }

    pub fn status_text(&self) -> String {
        if self.page_sizes.is_empty() {
            return if self.loading {
                "正在打开 PDF...".to_string()
            } else {
                String::new()
            };
        }
        let text_hint = match self.text_layers.get(&self.current_page) {
            Some(l) if !l.chars.is_empty() => "文本可选",
            Some(_) => "扫描页/无文本层",
            None => "正在提取文本层",
        };
        let layout_txt = match self.page_layout {
            PdfPageLayout::SinglePage => "单页",
            PdfPageLayout::TwoPageSpread => "双页并排",
        };
        let rot = if self.rotation_quarters != 0 {
            format!(" · 旋转 {}°", (self.rotation_quarters as u32) * 90)
        } else {
            String::new()
        };
        format!(
            "第 {} / {} 页 · {} · 缩放 {:.0}%{} · {}",
            self.current_page + 1,
            self.page_sizes.len(),
            layout_txt,
            self.zoom_percent(),
            rot,
            text_hint
        )
    }

    pub fn poll(&mut self, ctx: &Context, dt: f32, search: &mut SearchState) -> (bool, bool) {
        let mut animating = false;
        let mut newly_readable = false;

        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                PdfEvent::DocOpened {
                    gen_id,
                    page_sizes,
                    outline,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    let multi_page = page_sizes.len() > 1;
                    self.page_sizes = page_sizes;
                    self.outline = outline;
                    if !self.sidebar_user_toggled {
                        self.show_sidebar = multi_page;
                    }
                    self.loading = false;
                    self.recompute_fit_zoom();
                    ctx.request_repaint();
                }
                PdfEvent::DocError { gen_id, error } => {
                    if gen_id == self.current_gen {
                        self.loading = false;
                        self.error = Some(error);
                    }
                }
                PdfEvent::PageRendered {
                    gen_id,
                    page_index,
                    width,
                    height,
                    rgba,
                    text_layer,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.in_flight_renders.remove(&page_index);
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("peekview_pdf_p{}", page_index),
                        ci,
                        TextureOptions::LINEAR,
                    );
                    self.insert_page_texture(
                        page_index,
                        CachedPageTex {
                            tex,
                            pixel_w: width,
                        },
                    );
                    if let Some(layer) = text_layer {
                        self.in_flight_text.remove(&page_index);
                        self.text_layers.insert(page_index, layer);
                    }
                    if !self.has_rendered_page {
                        self.has_rendered_page = true;
                        newly_readable = true;
                    }
                    ctx.request_repaint();
                }
                PdfEvent::ThumbRendered {
                    gen_id,
                    page_index,
                    width,
                    height,
                    rgba,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.in_flight_thumbs.remove(&page_index);
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("peekview_pdf_thumb_{}", page_index),
                        ci,
                        TextureOptions::LINEAR,
                    );
                    self.insert_thumb_texture(page_index, tex);
                    ctx.request_repaint();
                }
                PdfEvent::TextReady {
                    gen_id,
                    page_index,
                    text_layer,
                } => {
                    if gen_id == self.current_gen {
                        self.in_flight_text.remove(&page_index);
                        self.text_layers.insert(page_index, text_layer);
                        ctx.request_repaint();
                    }
                }
                PdfEvent::SearchProgress {
                    gen_id,
                    search_id,
                    hits,
                    done,
                } => {
                    if gen_id == self.current_gen && search_id == self.current_search_id {
                        let was_empty = self.search_hits.is_empty();
                        self.search_hits.extend(hits);
                        search.total_matches = self.search_hits.len();
                        search.searching = !done;
                        if was_empty && !self.search_hits.is_empty() {
                            self.active_hit_idx = 0;
                            search.current_match = 1;
                            let first = self.search_hits[0].clone();
                            self.scroll_to_search_hit(&first, ctx);
                        }
                        ctx.request_repaint();
                    }
                }
            }
        }

        // Smooth zoom and scroll interpolation for 120 FPS responsive feel.
        let alpha = 1.0 - (-26.0 * dt).exp();
        if (self.target_zoom - self.zoom).abs() > 5e-4 {
            self.zoom += (self.target_zoom - self.zoom) * alpha;
            if (self.target_zoom - self.zoom).abs() < 1e-3 {
                self.zoom = self.target_zoom;
            }
            animating = true;
        }
        if (self.target_scroll_y - self.scroll_y).abs() > 0.35 {
            self.scroll_y += (self.target_scroll_y - self.scroll_y) * alpha;
            if (self.target_scroll_y - self.scroll_y).abs() < 0.5 {
                self.scroll_y = self.target_scroll_y;
            }
            animating = true;
        }
        if (self.target_scroll_x - self.scroll_x).abs() > 0.35 {
            self.scroll_x += (self.target_scroll_x - self.scroll_x) * alpha;
            if (self.target_scroll_x - self.scroll_x).abs() < 0.5 {
                self.scroll_x = self.target_scroll_x;
            }
            animating = true;
        }

        if animating {
            ctx.request_repaint();
        }
        (animating, newly_readable)
    }

    fn insert_page_texture(&mut self, page_index: usize, entry: CachedPageTex) {
        self.page_textures.insert(page_index, entry);
        self.page_lru.retain(|&p| p != page_index);
        self.page_lru.push_back(page_index);
        while self.page_lru.len() > MAX_CACHED_PAGES {
            if let Some(evict) = self.page_lru.pop_front() {
                self.page_textures.remove(&evict);
            }
        }
    }

    fn insert_thumb_texture(&mut self, page_index: usize, tex: TextureHandle) {
        self.thumb_textures.insert(page_index, tex);
        self.thumb_lru.retain(|&p| p != page_index);
        self.thumb_lru.push_back(page_index);
        while self.thumb_lru.len() > MAX_CACHED_THUMBS {
            if let Some(evict) = self.thumb_lru.pop_front() {
                self.thumb_textures.remove(&evict);
            }
        }
    }

    fn request_thumb_if_needed(&mut self, page_index: usize) {
        if self.thumb_textures.contains_key(&page_index)
            || self.in_flight_thumbs.contains(&page_index)
            || page_index >= self.page_sizes.len()
        {
            return;
        }
        let (pw, ph) = self.effective_page_size(page_index);
        let tw = THUMB_WIDTH_PX;
        let th = ((tw as f32 * ph / pw.max(1.0)).round() as u32).clamp(64, 340);
        self.in_flight_thumbs.insert(page_index);
        let _ = self.thumb_tx.send(ThumbCommand {
            gen_id: self.current_gen,
            page_index,
            width: tw,
            height: th,
            rotate: self.rotation_quarters,
            color_mode: self.color_mode,
        });
    }

    fn request_page_if_needed(&mut self, page_index: usize, disp_w: f32, disp_h: f32, ppp: f32) {
        let mut req_w = (disp_w * ppp).round().max(64.0);
        let mut req_h = (disp_h * ppp).round().max(64.0);
        let max_dim = req_w.max(req_h);
        if max_dim > MAX_RENDER_SIDE as f32 {
            let s = MAX_RENDER_SIDE as f32 / max_dim;
            req_w *= s;
            req_h *= s;
        }
        let target_w = (req_w.round() as u32).clamp(64, MAX_RENDER_SIDE);
        let target_h = (req_h.round() as u32).clamp(64, MAX_RENDER_SIDE);

        let needs_render = match self.page_textures.get(&page_index) {
            None => true,
            Some(cached) => {
                let ratio = (target_w as f32 / cached.pixel_w.max(1) as f32)
                    .max(cached.pixel_w as f32 / target_w.max(1) as f32);
                ratio > 1.15 && self.last_zoom_change.elapsed() >= Duration::from_millis(75)
            }
        };

        if !needs_render {
            if !self.text_layers.contains_key(&page_index)
                && !self.in_flight_text.contains(&page_index)
            {
                self.in_flight_text.insert(page_index);
                let _ = self.cmd_tx.send(PdfCommand::ExtractText {
                    gen_id: self.current_gen,
                    page_index,
                    rotate: self.rotation_quarters,
                });
            }
            return;
        }

        if let Some(&(fw, fh)) = self.in_flight_renders.get(&page_index) {
            if fw.abs_diff(target_w) <= 8 && fh.abs_diff(target_h) <= 8 {
                return;
            }
        }

        let need_text = !self.text_layers.contains_key(&page_index);
        if need_text {
            self.in_flight_text.insert(page_index);
        }
        self.in_flight_renders
            .insert(page_index, (target_w, target_h));
        let _ = self.cmd_tx.send(PdfCommand::RenderPage {
            gen_id: self.current_gen,
            page_index,
            width: target_w,
            height: target_h,
            rotate: self.rotation_quarters,
            color_mode: self.color_mode,
            need_text,
        });
    }

    fn draw_sidebar(&mut self, ui: &mut Ui, theme: AppTheme) {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();
        let bg = pal.sidebar_bg;
        let border = pal.border;
        let active_ring = pal.accent;
        let card_bg = pal.pdf_sheet_bg;
        let dark_mode = theme.is_dark();

        let mut jump_target: Option<usize> = None;

        egui::Panel::left("pdf_preview_sidebar")
            .resizable(true)
            .default_size(196.0)
            .size_range(148.0..=320.0)
            .frame(
                Frame::NONE
                    .fill(bg)
                    .inner_margin(Margin::symmetric(8, 8))
                    .stroke(Stroke::new(1.0, border)),
            )
            .show(ui, |ui| {
                // Top elevated segmented tabs: 缩略图 / 目录
                let thumb_lbl = format!("缩略图 ({})", self.page_sizes.len());
                let outline_lbl = if self.outline.is_empty() {
                    "目录".to_string()
                } else {
                    format!("目录 ({})", self.outline.len())
                };
                if let Some(next_tab) = ui_kit::segmented_control(
                    ui,
                    &pal,
                    "pdf_sidebar_seg",
                    self.sidebar_tab,
                    &[
                        (
                            SidebarTab::Thumbnails,
                            None,
                            &thumb_lbl,
                            "浏览每一页的缩略图，点击快速跳转",
                        ),
                        (
                            SidebarTab::Outline,
                            None,
                            &outline_lbl,
                            "按 PDF 内置章节书签快速跳转",
                        ),
                    ],
                ) {
                    self.sidebar_tab = next_tab;
                }
                ui.add_space(6.0);
                let lr = ui.available_rect_before_wrap();
                ui.painter().line_segment(
                    [
                        Pos2::new(lr.min.x, lr.min.y),
                        Pos2::new(lr.max.x, lr.min.y),
                    ],
                    Stroke::new(1.0, pal.divider),
                );
                ui.add_space(6.0);

                match self.sidebar_tab {
                    SidebarTab::Thumbnails => {
                        let total = self.page_sizes.len();
                        let avail_w = (ui.available_width() - 16.0).clamp(96.0, 260.0);
                        // Compute uniform row height from page 0 aspect ratio for O(1) virtualized sidebar scrolling.
                        let aspect = self
                            .page_sizes
                            .first()
                            .map(|_| {
                                let (pw, ph) = self.effective_page_size(0);
                                (ph / pw.max(1.0)).clamp(0.55, 1.65)
                            })
                            .unwrap_or(1.414);
                        let thumb_box_h = (avail_w * aspect).clamp(90.0, 260.0);
                        let row_h = thumb_box_h + 32.0;

                        let mut scroll = ScrollArea::vertical()
                            .id_salt("pdf_thumb_scroll")
                            .auto_shrink([false, false]);
                        if let Some(follow_p) = self.sidebar_follow_page.take() {
                            let target_y =
                                (follow_p as f32 * row_h - ui.available_height() * 0.35).max(0.0);
                            scroll = scroll.vertical_scroll_offset(target_y);
                        }

                        scroll.show_rows(ui, row_h, total, |ui, range| {
                            // Only request thumbnails for visible sidebar rows + 2 ahead/behind!
                            let req_start = range.start.saturating_sub(1);
                            let req_end = (range.end + 2).min(total);
                            for p in req_start..req_end {
                                self.request_thumb_if_needed(p);
                            }

                            for p in range {
                                let is_cur = match self.page_layout {
                                    PdfPageLayout::SinglePage => p == self.current_page,
                                    PdfPageLayout::TwoPageSpread => {
                                        let base = (self.current_page / 2) * 2;
                                        p == base || p == base + 1
                                    }
                                };
                                let (pw, ph) = self.effective_page_size(p);
                                let p_aspect = (ph / pw.max(1.0)).clamp(0.45, 2.0);
                                let mut w = avail_w;
                                let mut h = w * p_aspect;
                                if h > thumb_box_h {
                                    h = thumb_box_h;
                                    w = h / p_aspect;
                                }

                                let (slot_rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), row_h - 4.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ui.set_cursor_icon(CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    jump_target = Some(p);
                                }

                                let painter = ui.painter_at(slot_rect);
                                if is_cur || resp.hovered() {
                                    let hl = if is_cur {
                                        active_ring.gamma_multiply(0.14)
                                    } else {
                                        Color32::from_rgba_unmultiplied(140, 155, 175, 24)
                                    };
                                    painter.rect_filled(slot_rect.shrink(1.0), 6.0, hl);
                                }

                                let thumb_rect = Rect::from_center_size(
                                    Pos2::new(
                                        slot_rect.center().x,
                                        slot_rect.min.y + thumb_box_h * 0.5 + 4.0,
                                    ),
                                    Vec2::new(w, h),
                                );

                                // Subtle shadow + page thumbnail bitmap (or main page texture fallback!)
                                painter.rect_filled(
                                    thumb_rect.translate(Vec2::new(0.0, 2.0)),
                                    2.0,
                                    Color32::from_rgba_unmultiplied(0, 0, 0, 55),
                                );
                                painter.rect_filled(thumb_rect, 2.0, card_bg);

                                if let Some(tex) = self.thumb_textures.get(&p) {
                                    painter.image(
                                        tex.id(),
                                        thumb_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else if let Some(main_cached) = self.page_textures.get(&p) {
                                    painter.image(
                                        main_cached.tex.id(),
                                        thumb_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    painter.text(
                                        thumb_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        format!("{}", p + 1),
                                        FontId::monospace(12.0),
                                        Color32::from_gray(130),
                                    );
                                }

                                let frame_stroke = if is_cur {
                                    Stroke::new(2.0, active_ring)
                                } else {
                                    Stroke::new(1.0, border)
                                };
                                painter.rect_stroke(
                                    thumb_rect,
                                    2.0,
                                    frame_stroke,
                                    egui::StrokeKind::Outside,
                                );

                                // Page number label below thumbnail
                                painter.text(
                                    Pos2::new(slot_rect.center().x, slot_rect.max.y - 10.0),
                                    egui::Align2::CENTER_CENTER,
                                    format!("{}", p + 1),
                                    FontId::monospace(11.5),
                                    if is_cur {
                                        active_ring
                                    } else if dark_mode {
                                        Color32::from_gray(175)
                                    } else {
                                        Color32::from_gray(95)
                                    },
                                );
                            }
                        });
                    }
                    SidebarTab::Outline => {
                        if self.outline.is_empty() {
                            ui.add_space(20.0);
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new("该 PDF 未包含书签目录").size(12.5).weak());
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("可切换至「缩略图」快速预览跳转")
                                        .size(11.5)
                                        .weak(),
                                );
                            });
                        } else {
                            ScrollArea::vertical()
                                .id_salt("pdf_outline_scroll")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 3.0;
                                    for item in &self.outline {
                                        let is_cur = item.page_index == self.current_page;
                                        let indent = (item.depth.min(4) as f32) * 12.0;
                                        ui.horizontal(|ui| {
                                            ui.add_space(indent);
                                            let txt = RichText::new(&item.title)
                                                .size(if item.depth == 0 { 12.5 } else { 12.0 })
                                                .color(if is_cur {
                                                    active_ring
                                                } else if dark_mode {
                                                    Color32::from_gray(220)
                                                } else {
                                                    Color32::from_gray(38)
                                                });
                                            let r = ui.add(
                                                egui::Button::new(txt)
                                                    .frame(false)
                                                    .truncate(),
                                            );
                                            if r.hovered() {
                                                ui.set_cursor_icon(CursorIcon::PointingHand);
                                            }
                                            if r.clicked() {
                                                jump_target = Some(item.page_index);
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{}",
                                                            item.page_index + 1
                                                        ))
                                                        .font(FontId::monospace(10.5))
                                                        .weak(),
                                                    );
                                                },
                                            );
                                        });
                                    }
                                });
                        }
                    }
                }
            });

        if let Some(target_p) = jump_target {
            self.jump_to_page(target_p + 1, &ctx);
        }
    }

    /// Screen bounding rectangle of the active text selection (for anchoring translation card).
    pub fn selection_screen_rect(&self) -> Option<Rect> {
        let (start, end) = self.normalized_selection()?;
        let mut union: Option<Rect> = None;
        for &(idx, page_rect) in &self.last_visible_pages {
            if idx < start.page || idx > end.page {
                continue;
            }
            let Some(layer) = self.text_layers.get(&idx) else {
                continue;
            };
            if layer.chars.is_empty() {
                continue;
            }
            let c0 = if idx == start.page {
                start.char_idx.min(layer.chars.len() - 1)
            } else {
                0
            };
            let c1 = if idx == end.page {
                end.char_idx.min(layer.chars.len() - 1)
            } else {
                layer.chars.len() - 1
            };
            if c0 <= c1 {
                for r in merged_highlight_rects(layer, c0, c1) {
                    let sr = norm_to_screen(r, page_rect);
                    union = Some(match union {
                        Some(u) => u.union(sr),
                        None => sr,
                    });
                }
            }
        }
        union
    }

    /// Native in-process academic paragraph hit-testing directly on PDFium's text layer.
    /// Works seamlessly across single/dual-column papers, any zoom, 0/90/180/270° rotation,
    /// Two-Page Spread, and Split View — zero UIA scraping or clipboard hijacking!
    pub fn paragraph_at_screen_pos(&self, pos: Pos2) -> Option<PdfParagraphHit> {
        for &(page_idx, page_rect) in &self.last_visible_pages {
            if !page_rect.contains(pos) {
                continue;
            }
            let layer = self.text_layers.get(&page_idx)?;
            let nx = ((pos.x - page_rect.min.x) / page_rect.width().max(1.0)).clamp(0.0, 1.0);
            let ny = ((pos.y - page_rect.min.y) / page_rect.height().max(1.0)).clamp(0.0, 1.0);
            if let Some((text, line_rects)) = extract_paragraph_at_norm_pos(layer, nx, ny) {
                let mut union: Option<Rect> = None;
                let mut highlights = Vec::with_capacity(line_rects.len());
                for r in line_rects {
                    highlights.push((page_idx, r));
                    let sr = norm_to_screen(r, page_rect);
                    union = Some(match union {
                        Some(u) => u.union(sr),
                        None => sr,
                    });
                }
                let anchor_screen_rect = union.unwrap_or_else(|| {
                    Rect::from_center_size(pos, Vec2::new(120.0, 24.0))
                });
                return Some(PdfParagraphHit {
                    page_index: page_idx,
                    text,
                    highlight_rects: highlights,
                    anchor_screen_rect,
                });
            }
        }
        None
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
        let dark_mode = theme.is_dark();

        if search.open {
            self.trigger_search(search, &ctx);
        }

        // Render collapsible preview sidebar BEFORE computing main page viewport rect.
        if self.show_sidebar && !self.page_sizes.is_empty() && self.error.is_none() {
            self.draw_sidebar(ui, theme);
        }

        let rect = ui.available_rect_before_wrap();
        let size_changed = (rect.size() - self.last_viewport_rect.size()).length() > 1.0;
        self.last_viewport_rect = rect;

        if size_changed && self.fit_mode != PdfFitMode::Custom {
            self.recompute_fit_zoom();
        }

        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let painter = ui.painter_at(rect);

        if let Some(err) = &self.error {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("无法打开 PDF\n{}", err),
                FontId::proportional(15.0),
                Color32::from_rgb(235, 110, 110),
            );
            return false;
        }

        if self.page_sizes.is_empty() {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.loading {
                    "正在解析 PDF 文档..."
                } else {
                    "空白 PDF"
                },
                FontId::proportional(14.0),
                pal.muted,
            );
            return self.loading;
        }

        let mut animating = false;

        // Unified wheel controls: Alt=Zoom, Ctrl=Left/Right, Shift/Plain=Up/Down.
        if response.hovered() {
            let pointer_pos = ui.input(|i| i.pointer.hover_pos());
            if wheel.zoom_delta.abs() > 0.1 {
                let factor = (1.0022_f32).powf(wheel.zoom_delta * 1.45);
                self.zoom_by(factor, pointer_pos, &ctx);
                animating = true;
            }
            if wheel.horiz_delta.abs() > 0.1 {
                self.target_scroll_x -= wheel.horiz_delta * 1.35;
                animating = true;
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                let max_y = self.max_scroll_y(self.target_zoom);
                self.target_scroll_y =
                    (self.target_scroll_y - wheel.vert_delta * 1.35).clamp(0.0, max_y);
                animating = true;
                ctx.request_repaint();
            }
            let scroll_delta = ui.input(|i| i.smooth_scroll_delta);
            if scroll_delta != Vec2::ZERO
                && wheel.zoom_delta.abs() <= 0.1
                && wheel.horiz_delta.abs() <= 0.1
                && wheel.vert_delta.abs() <= 0.1
            {
                let max_y = self.max_scroll_y(self.target_zoom);
                self.target_scroll_y =
                    (self.target_scroll_y - scroll_delta.y * 1.15).clamp(0.0, max_y);
                self.target_scroll_x -= scroll_delta.x * 1.1;
                animating = true;
                ctx.request_repaint();
            }
        }

        let spreads = self.spread_rows();
        let total_h = self.total_doc_height(self.zoom);
        let max_y = (total_h - rect.height()).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, max_y);
        self.target_scroll_y = self.target_scroll_y.clamp(0.0, self.max_scroll_y(self.target_zoom));

        let max_row_w = spreads
            .iter()
            .map(|&(l, r)| self.spread_dimensions(l, r, self.zoom).0)
            .fold(0.0_f32, f32::max);
        let max_x_pan = ((max_row_w + 48.0 - rect.width()) * 0.5).max(0.0);
        self.scroll_x = self.scroll_x.clamp(-max_x_pan, max_x_pan);
        self.target_scroll_x = self.target_scroll_x.clamp(-max_x_pan, max_x_pan);

        // Compute visible pages (both SinglePage and TwoPageSpread!) and their exact screen rects.
        let mut visible_pages: Vec<(usize, Rect)> = Vec::new();
        let mut y_cursor = PAGE_GAP;
        let view_top = self.scroll_y;
        let view_bottom = self.scroll_y + rect.height();
        let view_mid = self.scroll_y + rect.height() * 0.35;
        let mut detected_current_page = self.current_page.min(self.page_sizes.len() - 1);

        for (left, right) in spreads {
            let (row_w, row_h) = self.spread_dimensions(left, right, self.zoom);
            let top = y_cursor;
            let bottom = y_cursor + row_h;

            if view_mid >= top - PAGE_GAP * 0.5 && view_mid <= bottom + PAGE_GAP * 0.5 {
                detected_current_page = left;
            }

            if bottom >= view_top - 40.0 && top <= view_bottom + 40.0 {
                let row_x = rect.center().x - row_w * 0.5 - self.scroll_x;
                let (lw, lh) = self.effective_page_size(left);
                let l_disp_w = lw * self.zoom;
                let l_disp_h = lh * self.zoom;
                let l_y = rect.min.y + top + (row_h - l_disp_h) * 0.5 - self.scroll_y;
                visible_pages.push((
                    left,
                    Rect::from_min_size(Pos2::new(row_x, l_y), Vec2::new(l_disp_w, l_disp_h)),
                ));

                if let Some(r_idx) = right {
                    let (rw, rh) = self.effective_page_size(r_idx);
                    let r_disp_w = rw * self.zoom;
                    let r_disp_h = rh * self.zoom;
                    let r_x = row_x + l_disp_w + SPREAD_COL_GAP;
                    let r_y = rect.min.y + top + (row_h - r_disp_h) * 0.5 - self.scroll_y;
                    visible_pages.push((
                        r_idx,
                        Rect::from_min_size(Pos2::new(r_x, r_y), Vec2::new(r_disp_w, r_disp_h)),
                    ));
                }
            }
            y_cursor = bottom + PAGE_GAP;
        }

        if detected_current_page != self.current_page {
            self.current_page = detected_current_page;
            self.sidebar_follow_page = Some(detected_current_page);
            if !self.page_jump_editing {
                self.page_jump_input = (self.current_page + 1).to_string();
            }
        }

        self.last_visible_pages = visible_pages.clone();

        // Request renders for visible pages + prefetch next spread (2 pages ahead) and previous page.
        let ppp = ctx.pixels_per_point();
        let first_vis = visible_pages.first().map(|(i, _)| *i);
        let last_vis = visible_pages.last().map(|(i, _)| *i);
        for &(idx, page_rect) in &visible_pages {
            self.request_page_if_needed(idx, page_rect.width(), page_rect.height(), ppp);
        }
        if let Some(last) = last_vis {
            let ahead = if self.page_layout == PdfPageLayout::TwoPageSpread { 2 } else { 1 };
            for off in 1..=ahead {
                if last + off < self.page_sizes.len() {
                    let (pw, ph) = self.effective_page_size(last + off);
                    self.request_page_if_needed(last + off, pw * self.zoom, ph * self.zoom, ppp);
                }
            }
        }
        if let Some(first) = first_vis {
            if first > 0 {
                let (pw, ph) = self.effective_page_size(first - 1);
                self.request_page_if_needed(first - 1, pw * self.zoom, ph * self.zoom, ppp);
            }
        }

        // Space+Drag or Middle-Drag panning vs Left-Drag text selection.
        let space_down = ui.input(|i| i.key_down(egui::Key::Space));
        let middle_drag = response.dragged_by(egui::PointerButton::Middle);
        if middle_drag || (space_down && response.dragged_by(egui::PointerButton::Primary)) {
            self.is_panning = true;
            let delta = response.drag_delta();
            self.scroll_y = (self.scroll_y - delta.y).clamp(0.0, max_y);
            self.target_scroll_y = self.scroll_y;
            self.scroll_x = (self.scroll_x - delta.x).clamp(-max_x_pan, max_x_pan);
            self.target_scroll_x = self.scroll_x;
            ui.set_cursor_icon(CursorIcon::Grabbing);
            animating = true;
        } else {
            self.is_panning = false;
            self.handle_text_selection(ui, &response, &visible_pages);
        }

        let shadow_soft = if dark_mode {
            Color32::from_rgba_unmultiplied(0, 0, 0, 92)
        } else {
            Color32::from_rgba_unmultiplied(15, 23, 42, 22)
        };
        let shadow_tight = if dark_mode {
            Color32::from_rgba_unmultiplied(0, 0, 0, 125)
        } else {
            Color32::from_rgba_unmultiplied(15, 23, 42, 34)
        };
        let sheet_border = Stroke::new(
            1.0,
            if dark_mode {
                Color32::from_rgba_unmultiplied(255, 255, 255, 18)
            } else {
                Color32::from_rgba_unmultiplied(15, 23, 42, 20)
            },
        );
        let sheet_bg = pal.pdf_sheet_bg;
        let sel_fill = Color32::from_rgba_unmultiplied(59, 130, 246, 92);
        let trans_hl_fill = if dark_mode {
            Color32::from_rgba_unmultiplied(56, 189, 248, 52)
        } else {
            Color32::from_rgba_unmultiplied(37, 99, 235, 36)
        };
        let trans_hl_stroke = Stroke::new(1.0, pal.accent.linear_multiply(0.55));
        let hit_fill = Color32::from_rgba_unmultiplied(250, 204, 21, 105);
        let active_hit_fill = Color32::from_rgba_unmultiplied(249, 115, 22, 155);

        let sel_range = self.normalized_selection();

        for &(idx, page_rect) in &visible_pages {
            // Layered editorial paper shadow for realistic depth on the studio stage
            painter.rect_filled(
                page_rect.translate(Vec2::new(0.0, 5.0)).expand(2.5),
                4.0,
                shadow_soft,
            );
            painter.rect_filled(
                page_rect.translate(Vec2::new(0.0, 1.5)).expand(0.5),
                2.0,
                shadow_tight,
            );
            painter.rect_filled(page_rect, 2.0, sheet_bg);

            if let Some(cached) = self.page_textures.get(&idx) {
                painter.image(
                    cached.tex.id(),
                    page_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                painter.text(
                    page_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("正在渲染第 {} 页...", idx + 1),
                    FontId::proportional(13.0),
                    pal.muted,
                );
            }
            painter.rect_stroke(
                page_rect,
                2.0,
                sheet_border,
                egui::StrokeKind::Outside,
            );

            if !translate_highlights.is_empty() {
                for &(hl_page, hl_rect) in translate_highlights {
                    if hl_page == idx {
                        let sr = norm_to_screen(hl_rect, page_rect).expand2(Vec2::new(2.0, 1.0));
                        painter.rect_filled(sr, 3.0, trans_hl_fill);
                        painter.rect_stroke(
                            sr,
                            3.0,
                            trans_hl_stroke,
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }

            if let Some(layer) = self.text_layers.get(&idx) {
                if !self.search_hits.is_empty() {
                    for (hit_i, hit) in self.search_hits.iter().enumerate() {
                        if hit.page != idx {
                            continue;
                        }
                        let fill = if hit_i == self.active_hit_idx {
                            active_hit_fill
                        } else {
                            hit_fill
                        };
                        let end_inclusive = hit.char_end.saturating_sub(1);
                        for r in merged_highlight_rects(layer, hit.char_start, end_inclusive) {
                            let sr = norm_to_screen(r, page_rect);
                            painter.rect_filled(sr, 2.0, fill);
                        }
                    }
                }

                if let Some((start, end)) = sel_range {
                    if idx >= start.page && idx <= end.page && !layer.chars.is_empty() {
                        let c0 = if idx == start.page {
                            start.char_idx.min(layer.chars.len() - 1)
                        } else {
                            0
                        };
                        let c1 = if idx == end.page {
                            end.char_idx.min(layer.chars.len() - 1)
                        } else {
                            layer.chars.len() - 1
                        };
                        if c0 <= c1 {
                            for r in merged_highlight_rects(layer, c0, c1) {
                                let sr = norm_to_screen(r, page_rect);
                                painter.rect_filled(sr, 2.0, sel_fill);
                            }
                        }
                    }
                }
            }
        }

        // Sleek draggable vertical scrollbar.
        if max_y > 1.0 {
            let track_w = 10.0;
            let track_rect = Rect::from_min_max(
                Pos2::new(rect.max.x - track_w - 2.0, rect.min.y + 4.0),
                Pos2::new(rect.max.x - 2.0, rect.max.y - 4.0),
            );
            let thumb_h =
                ((rect.height() / total_h) * track_rect.height()).clamp(28.0, track_rect.height());
            let frac = (self.scroll_y / max_y).clamp(0.0, 1.0);
            let thumb_y = track_rect.min.y + frac * (track_rect.height() - thumb_h);
            let thumb_rect = Rect::from_min_size(
                Pos2::new(track_rect.min.x + 1.0, thumb_y),
                Vec2::new(track_w - 2.0, thumb_h),
            );

            let sb_resp =
                ui.interact(track_rect, ui.scope_id().with("pdf_vscroll"), Sense::click_and_drag());
            if sb_resp.dragged() || sb_resp.clicked() {
                if let Some(pos) = sb_resp.interact_pointer_pos() {
                    let f = ((pos.y - track_rect.min.y - thumb_h * 0.5)
                        / (track_rect.height() - thumb_h).max(1.0))
                    .clamp(0.0, 1.0);
                    self.scroll_y = f * max_y;
                    self.target_scroll_y = self.scroll_y;
                    animating = true;
                    ctx.request_repaint();
                }
            }

            let thumb_col = if sb_resp.hovered() || sb_resp.dragged() {
                if dark_mode {
                    Color32::from_rgba_unmultiplied(180, 190, 205, 190)
                } else {
                    Color32::from_rgba_unmultiplied(100, 110, 125, 180)
                }
            } else if dark_mode {
                Color32::from_rgba_unmultiplied(140, 150, 165, 110)
            } else {
                Color32::from_rgba_unmultiplied(120, 130, 145, 110)
            };
            painter.rect_filled(thumb_rect, 4.0, thumb_col);
        }

        if self.last_zoom_change.elapsed() < Duration::from_millis(90) {
            ctx.request_repaint_after(Duration::from_millis(80));
        }

        animating
    }

    fn normalized_selection(&self) -> Option<(DocCharPos, DocCharPos)> {
        let a = self.sel_anchor?;
        let b = self.sel_focus?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    fn handle_text_selection(
        &mut self,
        ui: &mut Ui,
        response: &egui::Response,
        visible_pages: &[(usize, Rect)],
    ) {
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        if let Some(pos) = hover_pos {
            if self.is_over_text(pos, visible_pages) {
                ui.set_cursor_icon(CursorIcon::Text);
            }
        }

        if response.double_clicked() {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(hit) = self.hit_test_pages(pos, visible_pages) {
                    if let Some(layer) = self.text_layers.get(&hit.page) {
                        let (w0, w1) = expand_word_bounds(layer, hit.char_idx);
                        self.sel_anchor = Some(DocCharPos {
                            page: hit.page,
                            char_idx: w0,
                        });
                        self.sel_focus = Some(DocCharPos {
                            page: hit.page,
                            char_idx: w1,
                        });
                        self.is_selecting = false;
                        return;
                    }
                }
            }
        }

        if response.triple_clicked() {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(hit) = self.hit_test_pages(pos, visible_pages) {
                    if let Some(layer) = self.text_layers.get(&hit.page) {
                        for line in &layer.lines {
                            if hit.char_idx >= line.char_start && hit.char_idx < line.char_end {
                                self.sel_anchor = Some(DocCharPos {
                                    page: hit.page,
                                    char_idx: line.char_start,
                                });
                                self.sel_focus = Some(DocCharPos {
                                    page: hit.page,
                                    char_idx: line.char_end.saturating_sub(1),
                                });
                                self.is_selecting = false;
                                return;
                            }
                        }
                    }
                }
            }
        }

        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(hit) = self.hit_test_pages(pos, visible_pages) {
                    self.sel_anchor = Some(hit);
                    self.sel_focus = Some(hit);
                    self.is_selecting = true;
                } else {
                    self.clear_selection();
                }
            }
        } else if self.is_selecting && response.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(hit) = self.hit_test_pages(pos, visible_pages) {
                    self.sel_focus = Some(hit);
                }
                let vp = self.last_viewport_rect;
                if pos.y < vp.min.y + 32.0 {
                    self.target_scroll_y = (self.target_scroll_y - 12.0).max(0.0);
                    ui.ctx().request_repaint();
                } else if pos.y > vp.max.y - 32.0 {
                    let max_y = self.max_scroll_y(self.target_zoom);
                    self.target_scroll_y = (self.target_scroll_y + 12.0).min(max_y);
                    ui.ctx().request_repaint();
                }
            }
        } else if response.drag_stopped() {
            self.is_selecting = false;
        } else if response.clicked() && !response.double_clicked() && !response.triple_clicked() {
            self.clear_selection();
        }
    }

    fn is_over_text(&self, pos: Pos2, visible_pages: &[(usize, Rect)]) -> bool {
        for &(idx, page_rect) in visible_pages {
            if !page_rect.contains(pos) {
                continue;
            }
            let Some(layer) = self.text_layers.get(&idx) else {
                continue;
            };
            let nx = (pos.x - page_rect.min.x) / page_rect.width().max(1.0);
            let ny = (pos.y - page_rect.min.y) / page_rect.height().max(1.0);
            for line in &layer.lines {
                if nx >= line.min_x - 0.008
                    && nx <= line.max_x + 0.008
                    && ny >= line.min_y - 0.006
                    && ny <= line.max_y + 0.006
                {
                    return true;
                }
            }
        }
        false
    }

    fn hit_test_pages(&self, pos: Pos2, visible_pages: &[(usize, Rect)]) -> Option<DocCharPos> {
        // Prefer exact 2D containment (crucial in TwoPageSpread where left & right share the same Y band!),
        // falling back to closest 2D box distance for smooth cross-page / margin drags.
        let mut best_page: Option<(usize, Rect, f32)> = None;
        for &(idx, page_rect) in visible_pages {
            if !self
                .text_layers
                .get(&idx)
                .map(|l| !l.chars.is_empty())
                .unwrap_or(false)
            {
                continue;
            }
            let dx = if pos.x < page_rect.min.x {
                page_rect.min.x - pos.x
            } else if pos.x > page_rect.max.x {
                pos.x - page_rect.max.x
            } else {
                0.0
            };
            let dy = if pos.y < page_rect.min.y {
                page_rect.min.y - pos.y
            } else if pos.y > page_rect.max.y {
                pos.y - page_rect.max.y
            } else {
                0.0
            };
            let dist = dy * 2.0 + dx;
            if best_page.map(|(_, _, d)| dist < d).unwrap_or(true) {
                best_page = Some((idx, page_rect, dist));
            }
        }

        let (page_idx, page_rect, _) = best_page?;
        let layer = self.text_layers.get(&page_idx)?;
        if layer.chars.is_empty() {
            return None;
        }

        let nx = ((pos.x - page_rect.min.x) / page_rect.width().max(1.0)).clamp(0.0, 1.0);
        let ny = ((pos.y - page_rect.min.y) / page_rect.height().max(1.0)).clamp(0.0, 1.0);

        let char_idx = hit_test_layer(layer, nx, ny)?;
        Some(DocCharPos {
            page: page_idx,
            char_idx,
        })
    }
}

fn extract_text_range(layer: &PdfPageTextLayer, c0: usize, c1: usize) -> String {
    let mut out = String::new();
    if layer.chars.is_empty() || c0 > c1 {
        return out;
    }
    let end = c1.min(layer.chars.len() - 1);
    let mut i = c0;
    while i <= end {
        let c = layer.chars[i];
        if c.ch == '\0' || c.ch == '\r' {
            i += 1;
            continue;
        }
        if c.is_hyphen && i + 1 <= end {
            let next = layer.chars[i + 1].ch;
            if next == '\r' || next == '\n' {
                i += 1;
                while i <= end && (layer.chars[i].ch == '\r' || layer.chars[i].ch == '\n') {
                    i += 1;
                }
                continue;
            }
        }
        if c.ch == ' ' && c.is_generated {
            let prev_cjk = out.chars().last().map(is_cjk).unwrap_or(false);
            let next_cjk = (i + 1 <= end)
                .then(|| layer.chars[i + 1].ch)
                .map(is_cjk)
                .unwrap_or(false);
            if prev_cjk && next_cjk {
                i += 1;
                continue;
            }
        }
        out.push(c.ch);
        i += 1;
    }
    out
}

#[derive(Clone, Debug)]
struct VisualLine {
    rect: [f32; 4], // [x0, y0, x1, y1] normalized [0..1]
    text: String,
    height: f32,
}

/// Extract the full natural paragraph containing normalized page coordinates `(nx, ny)`
/// directly from PDFium's text layer, cleanly isolating multi-column academic layouts and
/// healing end-of-line English hyphenation.
fn extract_paragraph_at_norm_pos(
    layer: &PdfPageTextLayer,
    nx: f32,
    ny: f32,
) -> Option<(String, Vec<[f32; 4]>)> {
    let lines = build_visual_lines(layer);
    if lines.is_empty() {
        return None;
    }

    // 1. Find the line hit by pointer (strict containment first, then slight vertical/horizontal tolerance)
    let hit_idx = lines
        .iter()
        .position(|l| nx >= l.rect[0] && nx <= l.rect[2] && ny >= l.rect[1] && ny <= l.rect[3])
        .or_else(|| {
            let mut best: Option<(usize, f32)> = None;
            for (i, l) in lines.iter().enumerate() {
                let pad_x = (l.height * 0.9).clamp(0.008, 0.025);
                let pad_y = (l.height * 0.9).clamp(0.008, 0.022);
                if nx >= l.rect[0] - pad_x
                    && nx <= l.rect[2] + pad_x
                    && ny >= l.rect[1] - pad_y
                    && ny <= l.rect[3] + pad_y
                {
                    let cx = (l.rect[0] + l.rect[2]) * 0.5;
                    let cy = (l.rect[1] + l.rect[3]) * 0.5;
                    let d = (ny - cy).abs() * 3.0 + (nx - cx).abs();
                    if best.map(|(_, bd)| d < bd).unwrap_or(true) {
                        best = Some((i, d));
                    }
                }
            }
            best.map(|(i, _)| i)
        })?;

    let hit = &lines[hit_idx];

    // 2. Collect all lines belonging to the same visual column as `hit`
    let mut col_indices: Vec<usize> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if lines_same_column(hit, l) {
            col_indices.push(i);
        }
    }
    // Sort column lines top-to-bottom (tie-breaking by x0)
    col_indices.sort_by(|&a, &b| {
        let la = &lines[a];
        let lb = &lines[b];
        la.rect[1]
            .partial_cmp(&lb.rect[1])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                la.rect[0]
                    .partial_cmp(&lb.rect[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let pos_in_col = col_indices.iter().position(|&i| i == hit_idx)?;

    // Estimate typical column left margin, right margin, and inter-line vertical gap
    let mut col_x0s: Vec<f32> = col_indices.iter().map(|&i| lines[i].rect[0]).collect();
    col_x0s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let col_left = col_x0s[col_x0s.len() / 5]; // 20th percentile ignores indented first lines
    let col_right = col_indices
        .iter()
        .map(|&i| lines[i].rect[2])
        .fold(0.0f32, f32::max);
    let col_width = (col_right - col_left).max(0.05);

    let mut gaps: Vec<f32> = Vec::new();
    for w in col_indices.windows(2) {
        let a = &lines[w[0]];
        let b = &lines[w[1]];
        let g = b.rect[1] - a.rect[3];
        if g > -a.height * 0.3 && g < a.height * 2.2 {
            gaps.push(g.max(0.0));
        }
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_gap = if gaps.is_empty() {
        hit.height * 0.38
    } else {
        gaps[gaps.len() / 2]
    };
    let max_para_gap = (median_gap * 1.65).max(hit.height * 0.72);

    // 3. Expand UP and DOWN from `pos_in_col` to capture the complete natural paragraph
    let mut start_pos = pos_in_col;
    while start_pos > 0 {
        let prev = &lines[col_indices[start_pos - 1]];
        let cur = &lines[col_indices[start_pos]];
        if !should_merge_para_lines(prev, cur, col_left, col_width, max_para_gap) {
            break;
        }
        start_pos -= 1;
    }

    let mut end_pos = pos_in_col;
    while end_pos + 1 < col_indices.len() {
        let cur = &lines[col_indices[end_pos]];
        let next = &lines[col_indices[end_pos + 1]];
        if !should_merge_para_lines(cur, next, col_left, col_width, max_para_gap) {
            break;
        }
        end_pos += 1;
    }

    let para_lines: Vec<&VisualLine> = col_indices[start_pos..=end_pos]
        .iter()
        .map(|&i| &lines[i])
        .collect();
    let rects: Vec<[f32; 4]> = para_lines.iter().map(|l| l.rect).collect();
    let joined = join_visual_lines(&para_lines);
    if joined.is_empty() {
        None
    } else {
        Some((joined, rects))
    }
}

fn build_visual_lines(layer: &PdfPageTextLayer) -> Vec<VisualLine> {
    let mut lines: Vec<VisualLine> = Vec::new();
    let mut cur_rect: Option<[f32; 4]> = None;
    let mut cur_text = String::new();
    let mut cur_h: f32 = 0.0;

    let flush = |lines: &mut Vec<VisualLine>,
                 cur_rect: &mut Option<[f32; 4]>,
                 cur_text: &mut String,
                 cur_h: &mut f32| {
        if let Some(r) = cur_rect.take() {
            let trimmed = cur_text.trim().to_string();
            if !trimmed.is_empty() {
                lines.push(VisualLine {
                    rect: r,
                    text: trimmed,
                    height: (*cur_h).max((r[3] - r[1]).max(0.006)),
                });
            }
        }
        cur_text.clear();
        *cur_h = 0.0;
    };

    for c in &layer.chars {
        if c.ch == '\r' || c.ch == '\n' {
            flush(&mut lines, &mut cur_rect, &mut cur_text, &mut cur_h);
            continue;
        }
        if !c.has_box {
            if c.ch.is_whitespace() && !cur_text.is_empty() && !cur_text.ends_with(' ') {
                cur_text.push(' ');
            }
            continue;
        }

        let r = c.rect;
        let ch_h = (r[3] - r[1]).max(0.004);
        let ch_yc = (r[1] + r[3]) * 0.5;

        let start_new = if let Some(cr) = cur_rect {
            let line_yc = (cr[1] + cr[3]) * 0.5;
            let ref_h = cur_h.max(ch_h).max(0.008);
            let y_far = (ch_yc - line_yc).abs() > ref_h * 0.62;
            let x_back = r[0] + ref_h * 0.45 < cr[2] && r[0] < cr[0] + ref_h * 0.3;
            // Column gutter jump (e.g. 2-column academic paper left -> right column at same Y)
            let x_gutter = r[0] - cr[2] > ref_h * 2.6;
            y_far || x_back || x_gutter
        } else {
            false
        };

        if start_new {
            flush(&mut lines, &mut cur_rect, &mut cur_text, &mut cur_h);
        }

        if let Some(cr) = &mut cur_rect {
            // Insert space if there is a visible word gap without an explicit space char
            let ref_h = cur_h.max(ch_h).max(0.006);
            if r[0] - cr[2] > ref_h * 0.24
                && !cur_text.ends_with(' ')
                && !c.ch.is_whitespace()
                && !is_cjk(c.ch)
            {
                cur_text.push(' ');
            }
            cr[0] = cr[0].min(r[0]);
            cr[1] = cr[1].min(r[1]);
            cr[2] = cr[2].max(r[2]);
            cr[3] = cr[3].max(r[3]);
            cur_h = cur_h.max(ch_h);
        } else {
            cur_rect = Some(r);
            cur_h = ch_h;
        }

        if c.ch.is_whitespace() {
            if !cur_text.ends_with(' ') {
                cur_text.push(' ');
            }
        } else {
            cur_text.push(c.ch);
        }
    }
    flush(&mut lines, &mut cur_rect, &mut cur_text, &mut cur_h);
    lines
}

fn lines_same_column(anchor: &VisualLine, cand: &VisualLine) -> bool {
    let aw = (anchor.rect[2] - anchor.rect[0]).max(0.005);
    let cw = (cand.rect[2] - cand.rect[0]).max(0.005);
    let overlap = (anchor.rect[2].min(cand.rect[2]) - anchor.rect[0].max(cand.rect[0])).max(0.0);
    // Significant horizontal overlap OR aligned left margins within a single column (for short last lines)
    if overlap >= aw.min(cw) * 0.30 {
        // Avoid merging a full-width page header into a narrow half-page column
        if cw > aw * 1.95 && aw < 0.48 {
            return false;
        }
        return true;
    }
    // Short final line of a paragraph aligned near anchor's left margin
    let left_close = (cand.rect[0] - anchor.rect[0]).abs() <= anchor.height * 3.0;
    left_close && cand.rect[2] <= anchor.rect[2] + anchor.height * 2.0
}

fn should_merge_para_lines(
    prev: &VisualLine,
    next: &VisualLine,
    col_left: f32,
    col_width: f32,
    max_para_gap: f32,
) -> bool {
    let gap = next.rect[1] - prev.rect[3];
    if gap < -prev.height * 0.45 || gap > max_para_gap {
        return false;
    }
    // Distinct font size jump (e.g., Title/Heading -> Body paragraph)
    let ratio = next.height / prev.height.max(0.004);
    if !(0.72..=1.38).contains(&ratio) {
        return false;
    }
    let prev_w = (prev.rect[2] - prev.rect[0]).max(0.0);
    let prev_ends_sent = ends_sentence(&prev.text);
    // Indented first line of a new paragraph
    if next.rect[0] - col_left > prev.height * 0.85
        && (prev_ends_sent || prev_w < col_width * 0.88)
    {
        return false;
    }
    // Very short previous line ending a sentence -> paragraph end
    if prev_ends_sent && prev_w < col_width * 0.62 {
        return false;
    }
    true
}

fn ends_sentence(s: &str) -> bool {
    let t = s.trim_end().trim_end_matches(|c| matches!(c, '"' | '\'' | '”' | '’' | ')' | ']' | '}'));
    matches!(t.chars().last(), Some('.' | '!' | '?' | '。' | '！' | '？'))
}

fn join_visual_lines(lines: &[&VisualLine]) -> String {
    let mut out = String::new();
    for line in lines {
        let piece = line.text.trim();
        if piece.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(piece);
            continue;
        }
        let first_ch = piece.chars().next().unwrap_or(' ');
        // Heal hyphenated English word break across lines (e.g. "transcrip-" + "tomics")
        // while preserving compound terms ("anti-" + "PD-1")
        if out.ends_with('-') && first_ch.is_ascii_lowercase() {
            let before_hyphen = out[..out.len() - 1].chars().rev().take(2).collect::<String>();
            if before_hyphen.len() >= 2 && before_hyphen.chars().all(|c| c.is_ascii_lowercase()) {
                out.pop();
                out.push_str(piece);
                continue;
            }
        }
        if out.ends_with('-') || out.ends_with('–') || out.ends_with('—') {
            out.push_str(piece);
            continue;
        }
        let prev_ch = out.chars().last().unwrap_or(' ');
        if is_cjk(prev_ch) && is_cjk(first_ch) {
            out.push_str(piece);
        } else {
            out.push(' ');
            out.push_str(piece);
        }
    }
    out
}

fn norm_to_screen(r: [f32; 4], page_rect: Rect) -> Rect {
    Rect::from_min_max(
        Pos2::new(
            page_rect.min.x + r[0] * page_rect.width(),
            page_rect.min.y + r[1] * page_rect.height(),
        ),
        Pos2::new(
            page_rect.min.x + r[2] * page_rect.width(),
            page_rect.min.y + r[3] * page_rect.height(),
        ),
    )
}

fn hit_test_layer(layer: &PdfPageTextLayer, nx: f32, ny: f32) -> Option<usize> {
    if layer.chars.is_empty() {
        return None;
    }

    // Pass 1: Strict unpadded box containment (picking closest center if kerning/italics overlap).
    let mut exact_best: Option<(usize, f32)> = None;
    for (i, c) in layer.chars.iter().enumerate() {
        if !c.has_box {
            continue;
        }
        let [x0, y0, x1, y1] = c.rect;
        if nx >= x0 && nx <= x1 && ny >= y0 && ny <= y1 {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let d = (nx - cx).hypot(ny - cy);
            if exact_best.map(|(_, bd)| d < bd).unwrap_or(true) {
                exact_best = Some((i, d));
            }
        }
    }
    if let Some((i, _)) = exact_best {
        return Some(i);
    }

    // Pass 2: Gently padded box containment (picking closest center).
    let mut pad_best: Option<(usize, f32)> = None;
    for (i, c) in layer.chars.iter().enumerate() {
        if !c.has_box {
            continue;
        }
        let [x0, y0, x1, y1] = c.rect;
        let pad_x = ((x1 - x0) * 0.12).min(0.004);
        let pad_y = ((y1 - y0) * 0.15).min(0.004);
        if nx >= x0 - pad_x && nx <= x1 + pad_x && ny >= y0 - pad_y && ny <= y1 + pad_y {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let d = (nx - cx).hypot(ny - cy);
            if pad_best.map(|(_, bd)| d < bd).unwrap_or(true) {
                pad_best = Some((i, d));
            }
        }
    }
    if let Some((i, _)) = pad_best {
        return Some(i);
    }

    if !layer.lines.is_empty() {
        let mut best_line_idx = 0usize;
        let mut best_score = f32::INFINITY;
        for (li, line) in layer.lines.iter().enumerate() {
            let dy = if ny < line.min_y {
                line.min_y - ny
            } else if ny > line.max_y {
                ny - line.max_y
            } else {
                0.0
            };
            let dx = if nx < line.min_x {
                line.min_x - nx
            } else if nx > line.max_x {
                nx - line.max_x
            } else {
                0.0
            };
            let score = dy * 6.0 + dx;
            if score < best_score {
                best_score = score;
                best_line_idx = li;
            }
        }

        let line = &layer.lines[best_line_idx];
        let mut best_char: Option<(usize, f32)> = None;
        for ci in line.char_start..line.char_end.min(layer.chars.len()) {
            let c = &layer.chars[ci];
            if !c.has_box {
                continue;
            }
            let cx = (c.rect[0] + c.rect[2]) * 0.5;
            let dist = (nx - cx).abs();
            if best_char.map(|(_, d)| dist < d).unwrap_or(true) {
                best_char = Some((ci, dist));
            }
        }
        if let Some((ci, _)) = best_char {
            return Some(ci);
        }
    }

    let mut best: Option<(usize, f32)> = None;
    for (i, c) in layer.chars.iter().enumerate() {
        if !c.has_box {
            continue;
        }
        let cx = (c.rect[0] + c.rect[2]) * 0.5;
        let cy = (c.rect[1] + c.rect[3]) * 0.5;
        let d = (nx - cx).hypot((ny - cy) * 3.0);
        if best.map(|(_, bd)| d < bd).unwrap_or(true) {
            best = Some((i, d));
        }
    }
    best.map(|(i, _)| i)
}

fn merged_highlight_rects(layer: &PdfPageTextLayer, c0: usize, c1: usize) -> Vec<[f32; 4]> {
    let mut out: Vec<[f32; 4]> = Vec::new();
    let end = c1.min(layer.chars.len().saturating_sub(1));
    if c0 > end {
        return out;
    }

    let mut cur: Option<[f32; 4]> = None;
    for idx in c0..=end {
        let c = &layer.chars[idx];
        if c.ch == '\n' || c.ch == '\r' {
            if let Some(r) = cur.take() {
                out.push(r);
            }
            continue;
        }
        if !c.has_box {
            continue;
        }
        let r = c.rect;
        let h = (r[3] - r[1]).max(0.004);
        if let Some(ref mut prev) = cur {
            let ph = (prev[3] - prev[1]).max(0.004);
            let overlap_y = prev[3].min(r[3]) - prev[1].max(r[1]);
            let cy_diff = (((r[1] + r[3]) - (prev[1] + prev[3])) * 0.5).abs();
            let same_line = (overlap_y > 0.2 * h.min(ph) || cy_diff < 0.65 * h.max(ph))
                && r[0] + 0.015 >= prev[0]
                && (r[0] - prev[2]) < 0.08;
            if same_line {
                prev[0] = prev[0].min(r[0]);
                prev[1] = prev[1].min(r[1]);
                prev[2] = prev[2].max(r[2]);
                prev[3] = prev[3].max(r[3]);
            } else {
                out.push(*prev);
                *prev = r;
            }
        } else {
            cur = Some(r);
        }
    }
    if let Some(r) = cur {
        out.push(r);
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF)
}

fn is_latin_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn expand_word_bounds(layer: &PdfPageTextLayer, center: usize) -> (usize, usize) {
    let n = layer.chars.len();
    if n == 0 || center >= n {
        return (center, center);
    }
    let ch = layer.chars[center].ch;
    let mut start = center;
    let mut end = center;

    if is_latin_word(ch) {
        while start > 0 && is_latin_word(layer.chars[start - 1].ch) {
            start -= 1;
        }
        while end + 1 < n && is_latin_word(layer.chars[end + 1].ch) {
            end += 1;
        }
    } else if is_cjk(ch) {
        while start > 0 && center - start < 8 && is_cjk(layer.chars[start - 1].ch) {
            start -= 1;
        }
        while end + 1 < n && end - center < 8 && is_cjk(layer.chars[end + 1].ch) {
            end += 1;
        }
    }
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_ffi::{PdfChar, PdfTextLine};

    #[test]
    fn zoom_invariant_hit_test_and_highlight_rects() {
        let text = "单细胞 RNA-seq 分析";
        let mut chars = Vec::new();
        let mut x = 0.10_f32;
        for ch in text.chars() {
            let w = if ch == ' ' { 0.015 } else if is_cjk(ch) { 0.032 } else { 0.018 };
            chars.push(PdfChar {
                ch,
                rect: [x, 0.20, x + w, 0.23],
                has_box: ch != ' ',
                is_generated: ch == ' ',
                is_hyphen: false,
            });
            x += w;
        }
        let layer = PdfPageTextLayer {
            lines: vec![PdfTextLine {
                char_start: 0,
                char_end: chars.len(),
                min_x: 0.10,
                max_x: x,
                min_y: 0.20,
                max_y: 0.23,
            }],
            chars,
        };

        let base_w = 595.0_f32;
        let base_h = 842.0_f32;
        for zoom in [0.5_f32, 1.0, 2.5, 4.0] {
            let page_rect = Rect::from_min_size(
                Pos2::new(120.0, 40.0),
                Vec2::new(base_w * zoom, base_h * zoom),
            );
            for (idx, c) in layer.chars.iter().enumerate() {
                if !c.has_box {
                    continue;
                }
                let sr = norm_to_screen(c.rect, page_rect);
                let center = sr.center();
                let nx = (center.x - page_rect.min.x) / page_rect.width();
                let ny = (center.y - page_rect.min.y) / page_rect.height();
                assert_eq!(hit_test_layer(&layer, nx, ny), Some(idx));
            }
        }

        let merged = merged_highlight_rects(&layer, 0, layer.chars.len() - 1);
        assert_eq!(merged.len(), 1);
        assert!((merged[0][0] - 0.10).abs() < 1e-5);
        assert!((merged[0][2] - x).abs() < 1e-5);
    }

    #[test]
    fn real_bilingual_pdf_text_selection_and_zoom_accuracy() {
        let pdf_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_assets/paper_bilingual_20p.pdf");
        if !pdf_path.exists() {
            return;
        }
        let lib = Arc::new(PdfiumLib::load().expect("load pdfium.dll"));
        let doc = lib.open_document(&pdf_path).expect("open bilingual 20p PDF");
        assert_eq!(doc.page_count(), 20);

        let (pw, ph) = doc.page_sizes[0];
        let rgba = doc
            .render_page_rgba(0, 800, (800.0 * ph / pw).round() as u32, 0, PdfColorMode::Normal)
            .expect("render page 1");
        let dark_pixels = rgba
            .chunks_exact(4)
            .filter(|px| px[0] < 200 || px[1] < 200 || px[2] < 200)
            .count();
        assert!(dark_pixels > 5000);

        // Also test 90-degree rotated extraction stays geometrically aligned!
        for rot in [0u8, 1u8] {
            let layer = doc.extract_page_text(0, rot).expect("extract text");
            let full = extract_text_range(&layer, 0, layer.chars.len() - 1);
            assert!(full.contains("单细胞多组学空间转录组整合分析框架与高效可视化研究"));
            assert!(full.contains(
                "High-Resolution Spatial Transcriptomics and Single-Cell Multi-Omics Integration Framework"
            ));

            let plain = doc.extract_page_plain_chars(0).expect("plain chars");
            assert_eq!(plain.len(), layer.chars.len());
            let find_span = |target: &str| -> (usize, usize) {
                let needle: Vec<char> = target.chars().collect();
                for i in 0..=plain.len().saturating_sub(needle.len()) {
                    if plain[i..i + needle.len()] == needle[..] {
                        return (i, i + needle.len() - 1);
                    }
                }
                panic!("Missing: {target}");
            };

            let (zh_s, zh_e) = find_span("单细胞多组学空间转录组整合分析框架");
            let (en_s, en_e) = find_span("Spatial Transcriptomics and Single-Cell");
            let (eff_w, eff_h) = if rot % 2 == 1 { (ph, pw) } else { (pw, ph) };

            for zoom in [0.5_f32, 1.0, 1.75, 3.0] {
                let page_rect = Rect::from_min_size(
                    Pos2::new(80.0, 32.0),
                    Vec2::new(eff_w * zoom * 1.3333, eff_h * zoom * 1.3333),
                );
                for (s_idx, e_idx, expected) in [
                    (zh_s, zh_e, "单细胞多组学空间转录组整合分析框架"),
                    (en_s, en_e, "Spatial Transcriptomics and Single-Cell"),
                ] {
                    let p0 = norm_to_screen(layer.chars[s_idx].rect, page_rect).center();
                    let p1 = norm_to_screen(layer.chars[e_idx].rect, page_rect).center();
                    let h0 = hit_test_layer(
                        &layer,
                        (p0.x - page_rect.min.x) / page_rect.width(),
                        (p0.y - page_rect.min.y) / page_rect.height(),
                    )
                    .unwrap();
                    let h1 = hit_test_layer(
                        &layer,
                        (p1.x - page_rect.min.x) / page_rect.width(),
                        (p1.y - page_rect.min.y) / page_rect.height(),
                    )
                    .unwrap();
                    let copied = extract_text_range(&layer, h0.min(h1), h0.max(h1));
                    assert_eq!(copied, expected, "Mismatch at rot={rot} zoom={zoom}");
                }
            }
        }

        // Verify native hover-paragraph extraction isolates the full English Abstract cleanly!
        let layer0 = doc.extract_page_text(0, 0).expect("extract text p0");
        let plain0 = doc.extract_page_plain_chars(0).expect("plain p0");
        let needle: Vec<char> = "Spatial transcriptomics combined".chars().collect();
        let abs_idx = (0..=plain0.len().saturating_sub(needle.len()))
            .find(|&i| plain0[i..i + needle.len()] == needle[..])
            .expect("Abstract sentence present");
        let r = layer0.chars[abs_idx + 4].rect;
        let (para_text, para_rects) =
            extract_paragraph_at_norm_pos(&layer0, (r[0] + r[2]) * 0.5, (r[1] + r[3]) * 0.5)
                .expect("should hit Abstract paragraph");
        assert!(
            para_text.contains("Spatial transcriptomics combined with single-cell RNA sequencing"),
            "Unexpected paragraph: {para_text}"
        );
        assert!(
            para_text.contains("accurate ligand-receptor inference"),
            "Paragraph truncated early: {para_text}"
        );
        assert!(
            !para_text.contains("[P1-1]"),
            "Paragraph bled into next paragraph: {para_text}"
        );
        assert!(para_rects.len() >= 2, "Expected multi-line paragraph highlight rects");
    }
}
