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
    Align2, Color32, ColorImage, Context, CornerRadius, CursorIcon, FontId, Frame, Margin, Pos2,
    Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const PAGE_GAP: f32 = 16.0;
const SPREAD_COL_GAP: f32 = 16.0;
const MAX_CACHED_PAGES: usize = 24;
const MAX_CACHED_THUMBS: usize = 48;
/// Crisp full-page base texture cap (covers 100%-250% reading in 1:1 physical pixels while keeping RAM lean).
const MAX_BASE_SIDE: u32 = 2400;
/// Viewport-cropped crisp vector patch cap for true "infinite" zoom (up to 10,000%+) with bounded memory.
const MAX_PATCH_SIDE: u32 = 3072;
const MIN_PDF_ZOOM: f32 = 0.15;
const MAX_PDF_ZOOM: f32 = 133.3334; // 10,000% at 96 DPI (96/72 * 100)
const THUMB_WIDTH_PX: u32 = 170;
const MAX_TEX_UPLOADS_PER_FRAME: usize = 2;
const MAX_THUMB_UPLOADS_PER_FRAME: usize = 4;

// Adaptive sidebar sizing & virtualized row geometry constants.
// Ensures main PDF canvas stays readable at 520x360 min window and ~220pt split panes.
const SIDEBAR_MIN_MAIN_CANVAS_W: f32 = 220.0;
const SIDEBAR_COMPACT_MIN_W: f32 = 116.0;
const SIDEBAR_AUTO_COLLAPSE_PANE_W: f32 = 340.0;
const SIDEBAR_DEFAULT_WIDE_W: f32 = 196.0;
const SIDEBAR_MAX_W: f32 = 320.0;
const THUMB_ROW_GAP: f32 = 6.0;
const THUMB_SLOT_CHROME_H: f32 = 30.0;
const OUTLINE_ROW_H: f32 = 26.0;
const OUTLINE_ROW_GAP: f32 = 2.0;
const SIDEBAR_MANUAL_SCROLL_COOLDOWN: Duration = Duration::from_millis(1200);

#[inline]
fn crisp_mipmap_tex_options() -> TextureOptions {
    TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))
}

#[inline]
fn snap_rect_to_pixels(r: Rect, ppp: f32) -> Rect {
    let p = ppp.max(0.5);
    Rect::from_min_max(
        Pos2::new((r.min.x * p).round() / p, (r.min.y * p).round() / p),
        Pos2::new((r.max.x * p).round() / p, (r.max.y * p).round() / p),
    )
}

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

#[derive(Clone, Copy, Debug, PartialEq)]
enum SidebarLayoutPlan {
    /// Narrow/split pane (~220..339pt): auto-collapsed temporarily without mutating `show_sidebar`.
    AutoCollapsed,
    Expanded {
        min_w: f32,
        default_w: f32,
        max_w: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarHeaderStyle {
    WithCounts,
    ShortLabels,
    IconsOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarFollowKind {
    Passive,  // Main-viewport scroll: respects manual sidebar browsing & hover
    Explicit, // Toolbar jump, search hit, tab switch, file open, locate button
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SidebarFollowRequest {
    page: usize,
    kind: SidebarFollowKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveRowPosition {
    Visible,
    Above,
    Below,
}

#[derive(Clone, Debug, Default)]
struct SidebarScrollTracker {
    offset_y: f32,
    viewport_h: f32,
    last_row_stride: f32,
    initialized: bool,
    /// True once the user manually scrolls the active page/section out of the sidebar viewport.
    detached: bool,
    last_manual_scroll: Option<Instant>,
}

impl SidebarScrollTracker {
    fn reset_detach(&mut self) {
        self.detached = false;
        self.last_manual_scroll = None;
    }

    /// Compute `(programmatic_offset_y, active_pos, show_locate_bar)` for the current frame.
    #[allow(clippy::too_many_arguments)]
    fn plan_frame(
        &self,
        follow_kind: Option<SidebarFollowKind>,
        follow_rows: Option<(usize, usize)>,
        current_rows: Option<(usize, usize)>,
        row_h: f32,
        row_stride: f32,
        total_rows: usize,
        body_h: f32,
        sidebar_hovered: bool,
        now: Instant,
    ) -> (Option<f32>, ActiveRowPosition, bool) {
        let prev_offset = if self.initialized { self.offset_y } else { 0.0 };
        let prev_view_h = if self.initialized && self.viewport_h > 1.0 {
            self.viewport_h
        } else {
            body_h
        };
        let in_cooldown = self
            .last_manual_scroll
            .is_some_and(|t| now.duration_since(t) < SIDEBAR_MANUAL_SCROLL_COOLDOWN);
        let programmatic_offset = decide_sidebar_follow_offset(
            follow_kind,
            follow_rows,
            row_h,
            row_stride,
            total_rows,
            prev_offset,
            prev_view_h,
            self.detached,
            sidebar_hovered,
            in_cooldown,
        );
        let active_pos =
            classify_active_row_position(current_rows, row_h, row_stride, prev_offset, prev_view_h);
        let explicit = follow_kind == Some(SidebarFollowKind::Explicit);
        let show_locate = self.initialized
            && self.detached
            && !explicit
            && programmatic_offset.is_none()
            && active_pos != ActiveRowPosition::Visible;
        (programmatic_offset, active_pos, show_locate)
    }

    /// Update scroll state after `ScrollArea::show_rows`, distinguishing manual scrolling from resizes.
    #[allow(clippy::too_many_arguments)]
    fn finish_frame(
        &mut self,
        active_rows: Option<(usize, usize)>,
        row_h: f32,
        row_stride: f32,
        new_offset_y: f32,
        new_viewport_h: f32,
        was_programmatic: bool,
        explicit_follow: bool,
        now: Instant,
    ) {
        if explicit_follow {
            self.reset_detach();
        } else if self.initialized
            && !was_programmatic
            && (self.last_row_stride - row_stride).abs() <= 0.5
            && (self.viewport_h - new_viewport_h).abs() <= 1.0
            && (new_offset_y - self.offset_y).abs() > 0.75
        {
            self.last_manual_scroll = Some(now);
            let pos = classify_active_row_position(
                active_rows,
                row_h,
                row_stride,
                new_offset_y,
                new_viewport_h,
            );
            self.detached = pos != ActiveRowPosition::Visible;
        }
        self.offset_y = new_offset_y;
        self.viewport_h = new_viewport_h;
        self.last_row_stride = row_stride;
        self.initialized = true;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct OutlineRowMetrics {
    indent: f32,
    title_x: f32,
    title_max_w: f32,
    page_right_x: f32,
}

/// Compute adaptive sidebar panel bounds so the main PDF canvas stays readable at 520x360 and ~220pt split.
fn compute_sidebar_layout(pane_width: f32) -> SidebarLayoutPlan {
    if !pane_width.is_finite() || pane_width < SIDEBAR_AUTO_COLLAPSE_PANE_W {
        return SidebarLayoutPlan::AutoCollapsed;
    }
    let max_w = (pane_width - SIDEBAR_MIN_MAIN_CANVAS_W)
        .min(pane_width * if pane_width < 660.0 { 0.33 } else { 0.42 })
        .clamp(SIDEBAR_COMPACT_MIN_W, SIDEBAR_MAX_W);
    let min_w = if pane_width >= 720.0 {
        136.0
    } else {
        SIDEBAR_COMPACT_MIN_W
    }
    .min(max_w);
    let default_w = if pane_width >= 760.0 {
        SIDEBAR_DEFAULT_WIDE_W
    } else {
        pane_width * 0.31
    }
    .clamp(min_w, max_w);
    SidebarLayoutPlan::Expanded {
        min_w,
        default_w,
        max_w,
    }
}

fn select_sidebar_header_style(
    avail_w: f32,
    with_counts_w: f32,
    short_labels_w: f32,
) -> SidebarHeaderStyle {
    if with_counts_w <= avail_w {
        SidebarHeaderStyle::WithCounts
    } else if short_labels_w <= avail_w {
        SidebarHeaderStyle::ShortLabels
    } else {
        SidebarHeaderStyle::IconsOnly
    }
}

/// Inclusive active page span (SinglePage -> `(p, p)`, TwoPageSpread -> `(base, base+1)`).
fn active_page_span(
    current_page: usize,
    layout: PdfPageLayout,
    total_pages: usize,
) -> Option<(usize, usize)> {
    if total_pages == 0 {
        return None;
    }
    let cur = current_page.min(total_pages - 1);
    match layout {
        PdfPageLayout::SinglePage => Some((cur, cur)),
        PdfPageLayout::TwoPageSpread => {
            let base = (cur / 2) * 2;
            Some((base, (base + 1).min(total_pages - 1)))
        }
    }
}

/// Resolve active outline entry: clicked item on current spread -> first match on page/spread -> enclosing section.
fn resolve_active_outline_index(
    outline: &[PdfOutlineItem],
    current_page: usize,
    layout: PdfPageLayout,
    total_pages: usize,
    selected_outline_idx: Option<usize>,
) -> Option<usize> {
    if outline.is_empty() || total_pages == 0 {
        return None;
    }
    let (span_start, span_end) = active_page_span(current_page, layout, total_pages)?;
    let cur = current_page.min(total_pages - 1);
    if let Some(sel) = selected_outline_idx
        && outline
            .get(sel)
            .is_some_and(|it| it.page_index >= span_start && it.page_index <= span_end)
    {
        return Some(sel);
    }
    if let Some(idx) = outline.iter().position(|it| it.page_index == cur) {
        return Some(idx);
    }
    if span_start != span_end
        && let Some(idx) = outline
            .iter()
            .position(|it| it.page_index >= span_start && it.page_index <= span_end)
    {
        return Some(idx);
    }
    let mut best: Option<(usize, usize)> = None;
    for (idx, it) in outline.iter().enumerate() {
        if it.page_index < span_start && best.map(|(bp, _)| it.page_index >= bp).unwrap_or(true) {
            best = Some((it.page_index, idx));
        }
    }
    best.map(|(_, idx)| idx)
}

/// Normalize embedded newlines/tabs in PDF bookmark titles into single-line display text.
fn normalize_outline_title(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Cow::Borrowed("未命名书签");
    }
    if !trimmed
        .chars()
        .any(|c| c.is_control() || (c.is_whitespace() && c != ' '))
        && !trimmed.contains("  ")
    {
        return Cow::Borrowed(trimmed);
    }
    let cleaned = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        Cow::Borrowed("未命名书签")
    } else {
        Cow::Owned(cleaned)
    }
}

/// Reserve right page-number column first so long titles never push page numbers off-screen.
fn compute_outline_row_metrics(row_w: f32, depth: usize, page_num_w: f32) -> OutlineRowMetrics {
    let left_pad = if row_w < 135.0 { 7.0 } else { 9.0 };
    let right_pad = 6.0;
    let indent_step = if row_w < 135.0 {
        6.0
    } else if row_w < 175.0 {
        8.5
    } else {
        11.0
    };
    let indent = (depth.min(4) as f32 * indent_step).min((row_w * 0.26).max(0.0));
    let title_x = left_pad + indent;
    let title_max_w = (row_w - title_x - (page_num_w.max(12.0) + 6.0 + right_pad)).max(16.0);
    OutlineRowMetrics {
        indent,
        title_x,
        title_max_w,
        page_right_x: (row_w - right_pad).max(title_x + 16.0),
    }
}

#[inline]
fn row_span_bounds(first_row: usize, last_row: usize, row_h: f32, row_stride: f32) -> (f32, f32) {
    (
        first_row as f32 * row_stride,
        last_row as f32 * row_stride + row_h,
    )
}

fn classify_active_row_position(
    active_rows: Option<(usize, usize)>,
    row_h: f32,
    row_stride: f32,
    offset_y: f32,
    viewport_h: f32,
) -> ActiveRowPosition {
    let Some((first_row, last_row)) = active_rows else {
        return ActiveRowPosition::Visible;
    };
    if viewport_h <= 1.0 || row_h <= 0.0 || row_stride <= 0.0 {
        return ActiveRowPosition::Visible;
    }
    let (top, bottom) = row_span_bounds(first_row, last_row, row_h, row_stride);
    if bottom <= offset_y + 2.0 {
        ActiveRowPosition::Above
    } else if top >= offset_y + viewport_h - 2.0 {
        ActiveRowPosition::Below
    } else {
        ActiveRowPosition::Visible
    }
}

/// Decide sidebar scroll adjustment without overriding manual browsing or jittering visible rows.
#[allow(clippy::too_many_arguments)]
fn decide_sidebar_follow_offset(
    req: Option<SidebarFollowKind>,
    active_rows: Option<(usize, usize)>,
    row_h: f32,
    row_stride: f32,
    total_rows: usize,
    current_offset_y: f32,
    viewport_h: f32,
    detached: bool,
    sidebar_hovered: bool,
    in_manual_cooldown: bool,
) -> Option<f32> {
    let kind = req?;
    let (first_row, last_row) = active_rows?;
    if total_rows == 0 || viewport_h <= 1.0 || row_h <= 0.0 || row_stride <= 0.0 {
        return None;
    }
    if kind == SidebarFollowKind::Passive && (detached || sidebar_hovered || in_manual_cooldown) {
        return None;
    }
    let max_offset =
        (total_rows as f32 * row_stride - (row_stride - row_h).max(0.0) - viewport_h).max(0.0);
    let (top, bottom) = row_span_bounds(first_row, last_row, row_h, row_stride);
    let already_visible = if bottom - top >= viewport_h {
        top >= current_offset_y - 2.0 && top <= current_offset_y + viewport_h * 0.5
    } else {
        top >= current_offset_y - 1.0 && bottom <= current_offset_y + viewport_h + 1.0
    };
    if already_visible {
        return None;
    }
    let target = match kind {
        SidebarFollowKind::Explicit => top - viewport_h * 0.35,
        SidebarFollowKind::Passive => {
            let pad = (viewport_h * 0.12).clamp(8.0, 28.0);
            if top < current_offset_y {
                if current_offset_y - top > viewport_h * 1.5 {
                    top - viewport_h * 0.35
                } else {
                    top - pad
                }
            } else if bottom - (current_offset_y + viewport_h) > viewport_h * 1.5 {
                top - viewport_h * 0.35
            } else {
                (bottom - viewport_h + pad).min(top)
            }
        }
    }
    .clamp(0.0, max_offset);
    ((target - current_offset_y).abs() > 0.5).then_some(target)
}

/// Compact bottom button shown only while detached from the active page/section to re-center in one click.
fn draw_sidebar_locate_pill(
    ui: &mut Ui,
    pal: &crate::theme::ThemePalette,
    pos: ActiveRowPosition,
    cur_page_1based: usize,
    is_outline: bool,
) -> bool {
    let arrow = match pos {
        ActiveRowPosition::Above => "↑",
        ActiveRowPosition::Below => "↓",
        ActiveRowPosition::Visible => return false,
    };
    let avail_w = ui.available_width();
    let label = if avail_w >= 142.0 {
        if is_outline {
            format!("{arrow} 定位当前章节")
        } else {
            format!("{arrow} 回到第 {cur_page_1based} 页")
        }
    } else {
        format!("{arrow} 第 {cur_page_1based} 页")
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail_w, 24.0), Sense::click());
    if resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let border = if resp.hovered() {
            pal.accent
        } else {
            pal.accent.linear_multiply(0.45)
        };
        p.rect_filled(rect, CornerRadius::same(6), pal.active_pill_bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            pal.active_pill_text,
        );
    }
    ui_kit::focus_ring(ui, &resp, pal);
    let clicked = resp.clicked();
    let _ = resp.on_hover_text(format!(
        "定位到当前阅读页（第 {cur_page_1based} 页）并恢复自动跟随"
    ));
    clicked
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
    pixel_h: u32,
    rendered_rot: u8,
    rendered_color: PdfColorMode,
    epoch: u64,
}

struct ActivePdfPatch {
    patch_id: u64,
    crop_norm: [f32; 4],
    pixel_w: u32,
    pixel_h: u32,
    epoch: u64,
    tex: TextureHandle,
}

#[derive(Clone, Copy, Debug)]
struct RequestedPdfPatch {
    patch_id: u64,
    crop_norm: [f32; 4],
    pixel_w: u32,
    pixel_h: u32,
    epoch: u64,
}

enum PdfCommand {
    OpenDoc {
        gen_id: u64,
        epoch: u64,
        path: PathBuf,
        initial_width_px: u32,
        color_mode: PdfColorMode,
    },
    RenderPage {
        gen_id: u64,
        epoch: u64,
        page_index: usize,
        width: u32,
        height: u32,
        rotate: u8,
        color_mode: PdfColorMode,
        need_text: bool,
    },
    RenderPatch {
        gen_id: u64,
        epoch: u64,
        patch_id: u64,
        page_index: usize,
        crop_norm: [f32; 4],
        width: u32,
        height: u32,
        rotate: u8,
        color_mode: PdfColorMode,
    },
    ExtractText {
        gen_id: u64,
        epoch: u64,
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
    epoch: u64,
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
        epoch: u64,
        page_index: usize,
        width: u32,
        height: u32,
        rotate: u8,
        color_mode: PdfColorMode,
        rgba: Vec<u8>,
        text_layer: Option<PdfPageTextLayer>,
    },
    PatchRendered {
        gen_id: u64,
        epoch: u64,
        patch_id: u64,
        page_index: usize,
        crop_norm: [f32; 4],
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    ThumbRendered {
        gen_id: u64,
        epoch: u64,
        page_index: usize,
        width: u32,
        height: u32,
        rotate: u8,
        rgba: Vec<u8>,
    },
    TextReady {
        gen_id: u64,
        epoch: u64,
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
    view_epoch: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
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
        let view_epoch = Arc::new(AtomicU64::new(0));
        let active_patch_id = Arc::new(AtomicU64::new(0));
        let active_search = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = unbounded();
        let (thumb_tx, thumb_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();
        let ctx_slot = Arc::new(parking_lot::Mutex::new(None));

        spawn_pdf_worker(
            Arc::clone(&active_gen),
            Arc::clone(&view_epoch),
            Arc::clone(&active_patch_id),
            Arc::clone(&active_search),
            cmd_rx,
            thumb_rx,
            evt_tx,
            Arc::clone(&ctx_slot),
        );

        let _ = cmd_tx.send(PdfCommand::OpenDoc {
            gen_id: 1,
            epoch: 0,
            path: path.clone(),
            initial_width_px: 1800,
            color_mode,
        });

        Self {
            active_gen,
            view_epoch,
            active_patch_id,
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

struct PendingSearch {
    gen_id: u64,
    search_id: u64,
    needle_chars: Vec<char>,
    case_sensitive: bool,
    next_page: usize,
    total_pages: usize,
}

#[allow(clippy::too_many_arguments)]
fn spawn_pdf_worker(
    active_gen: Arc<AtomicU64>,
    view_epoch: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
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
            let mut pending_search: Option<PendingSearch> = None;
            let mut cmd_queue: VecDeque<PdfCommand> = VecDeque::new();

            loop {
                while let Ok(c) = cmd_rx.try_recv() {
                    cmd_queue.push_back(c);
                }

                // Priority: 1. Main viewport commands  2. Chunked search slice  3. Sidebar thumbnails
                enum NextWork {
                    Main(PdfCommand),
                    SearchSlice,
                    Thumb(ThumbCommand),
                    Done,
                }
                let work = if let Some(c) = cmd_queue.pop_front() {
                    NextWork::Main(c)
                } else if pending_search.is_some() {
                    NextWork::SearchSlice
                } else {
                    select_biased! {
                        recv(cmd_rx) -> msg => match msg {
                            Ok(c) => {
                                cmd_queue.push_back(c);
                                while let Ok(more) = cmd_rx.try_recv() {
                                    cmd_queue.push_back(more);
                                }
                                NextWork::Main(cmd_queue.pop_front().unwrap())
                            }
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
                    NextWork::SearchSlice => {
                        let Some(mut st) = pending_search.take() else {
                            continue;
                        };
                        if active_gen.load(Ordering::Acquire) != st.gen_id
                            || active_search.load(Ordering::Acquire) != st.search_id
                            || doc_gen != st.gen_id
                        {
                            continue;
                        }
                        let Some(d) = &doc else { continue };
                        let mut batch_hits: Vec<PdfSearchHit> = Vec::new();
                        let end_p = (st.next_page + 4).min(st.total_pages);
                        let nlen = st.needle_chars.len();
                        for p in st.next_page..end_p {
                            if active_gen.load(Ordering::Acquire) != st.gen_id
                                || active_search.load(Ordering::Acquire) != st.search_id
                            {
                                break;
                            }
                            if let Ok(page_chars) = d.extract_page_plain_chars(p) {
                                let hay: Vec<char> = if st.case_sensitive {
                                    page_chars
                                } else {
                                    page_chars
                                        .iter()
                                        .map(|c| c.to_lowercase().next().unwrap_or(*c))
                                        .collect()
                                };
                                if hay.len() >= nlen {
                                    let mut i = 0usize;
                                    while i + nlen <= hay.len() {
                                        if hay[i..i + nlen] == st.needle_chars[..] {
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
                        }
                        st.next_page = end_p;
                        let done = st.next_page >= st.total_pages;
                        if active_gen.load(Ordering::Acquire) == st.gen_id
                            && active_search.load(Ordering::Acquire) == st.search_id
                        {
                            if !batch_hits.is_empty() || done {
                                let _ = evt_tx.send(PdfEvent::SearchProgress {
                                    gen_id: st.gen_id,
                                    search_id: st.search_id,
                                    hits: batch_hits,
                                    done,
                                });
                                wake();
                            }
                            if !done {
                                pending_search = Some(st);
                            }
                        }
                    }
                    NextWork::Thumb(t) => {
                        if active_gen.load(Ordering::Acquire) != t.gen_id
                            || doc_gen != t.gen_id
                            || view_epoch.load(Ordering::Acquire) != t.epoch
                        {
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
                                if active_gen.load(Ordering::Acquire) == t.gen_id
                                    && view_epoch.load(Ordering::Acquire) == t.epoch
                                {
                                    let _ = evt_tx.send(PdfEvent::ThumbRendered {
                                        gen_id: t.gen_id,
                                        epoch: t.epoch,
                                        page_index: t.page_index,
                                        width: t.width,
                                        height: t.height,
                                        rotate: t.rotate,
                                        rgba,
                                    });
                                    wake();
                                }
                            }
                        }
                    }
                    NextWork::Main(cmd) => match cmd {
                        PdfCommand::CloseDoc => {
                            pending_search = None;
                            doc = None;
                        }
                        PdfCommand::OpenDoc {
                            gen_id,
                            epoch,
                            path,
                            initial_width_px,
                            color_mode,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id {
                                continue;
                            }
                            pending_search = None;
                            if pdfium.is_none() {
                                match PdfiumLib::global() {
                                    Ok(lib) => pdfium = Some(lib),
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
                                        if active_gen.load(Ordering::Acquire) == gen_id
                                            && view_epoch.load(Ordering::Acquire) == epoch
                                        {
                                            let w = initial_width_px.clamp(320, MAX_BASE_SIDE);
                                            let h = ((w as f32 * ph / pw.max(1.0)).round() as u32)
                                                .clamp(320, MAX_BASE_SIDE);
                                            if let Ok(rgba) =
                                                d.render_page_rgba(0, w, h, 0, color_mode)
                                            {
                                                let text_layer = d.extract_page_text(0, 0).ok();
                                                if active_gen.load(Ordering::Acquire) == gen_id
                                                    && view_epoch.load(Ordering::Acquire) == epoch
                                                {
                                                    let _ = evt_tx.send(PdfEvent::PageRendered {
                                                        gen_id,
                                                        epoch,
                                                        page_index: 0,
                                                        width: w,
                                                        height: h,
                                                        rotate: 0,
                                                        color_mode,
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
                            epoch,
                            page_index,
                            width,
                            height,
                            rotate,
                            color_mode,
                            need_text,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id
                                || doc_gen != gen_id
                                || view_epoch.load(Ordering::Acquire) != epoch
                            {
                                continue;
                            }
                            // Coalesce superseded renders for the same page queued during rapid resize/zoom.
                            let superseded = cmd_queue.iter().any(|later| match later {
                                PdfCommand::CloseDoc | PdfCommand::OpenDoc { .. } => true,
                                PdfCommand::RenderPage { page_index: p, .. } => *p == page_index,
                                _ => false,
                            });
                            if superseded {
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
                                    if active_gen.load(Ordering::Acquire) != gen_id
                                        || view_epoch.load(Ordering::Acquire) != epoch
                                    {
                                        continue;
                                    }
                                    let text_layer = if need_text {
                                        d.extract_page_text(page_index, rotate).ok()
                                    } else {
                                        None
                                    };
                                    if active_gen.load(Ordering::Acquire) == gen_id
                                        && view_epoch.load(Ordering::Acquire) == epoch
                                    {
                                        let _ = evt_tx.send(PdfEvent::PageRendered {
                                            gen_id,
                                            epoch,
                                            page_index,
                                            width,
                                            height,
                                            rotate,
                                            color_mode,
                                            rgba,
                                            text_layer,
                                        });
                                        wake();
                                    }
                                }
                            }
                        }
                        PdfCommand::RenderPatch {
                            gen_id,
                            epoch,
                            patch_id,
                            page_index,
                            crop_norm,
                            width,
                            height,
                            rotate,
                            color_mode,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id
                                || doc_gen != gen_id
                                || view_epoch.load(Ordering::Acquire) != epoch
                                || active_patch_id.load(Ordering::Acquire) > patch_id + 1
                            {
                                continue;
                            }
                            let superseded = cmd_queue.iter().any(|later| match later {
                                PdfCommand::CloseDoc | PdfCommand::OpenDoc { .. } => true,
                                PdfCommand::RenderPatch { page_index: p, .. } => *p == page_index,
                                _ => false,
                            });
                            if superseded {
                                continue;
                            }
                            if let Some(d) = &doc {
                                if let Ok(rgba) = d.render_page_crop_rgba(
                                    page_index,
                                    crop_norm,
                                    width,
                                    height,
                                    rotate,
                                    color_mode,
                                ) {
                                    if active_gen.load(Ordering::Acquire) == gen_id
                                        && view_epoch.load(Ordering::Acquire) == epoch
                                    {
                                        let _ = evt_tx.send(PdfEvent::PatchRendered {
                                            gen_id,
                                            epoch,
                                            patch_id,
                                            page_index,
                                            crop_norm,
                                            width,
                                            height,
                                            rgba,
                                        });
                                        wake();
                                    }
                                }
                            }
                        }
                        PdfCommand::ExtractText {
                            gen_id,
                            epoch,
                            page_index,
                            rotate,
                        } => {
                            if active_gen.load(Ordering::Acquire) != gen_id
                                || doc_gen != gen_id
                                || view_epoch.load(Ordering::Acquire) != epoch
                            {
                                continue;
                            }
                            if let Some(d) = &doc {
                                if let Ok(text_layer) = d.extract_page_text(page_index, rotate) {
                                    if active_gen.load(Ordering::Acquire) == gen_id
                                        && view_epoch.load(Ordering::Acquire) == epoch
                                    {
                                        let _ = evt_tx.send(PdfEvent::TextReady {
                                            gen_id,
                                            epoch,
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
                            if needle_chars.is_empty() || total_pages == 0 {
                                pending_search = None;
                                let _ = evt_tx.send(PdfEvent::SearchProgress {
                                    gen_id,
                                    search_id,
                                    hits: Vec::new(),
                                    done: true,
                                });
                                wake();
                                continue;
                            }
                            pending_search = Some(PendingSearch {
                                gen_id,
                                search_id,
                                needle_chars,
                                case_sensitive,
                                next_page: 0,
                                total_pages,
                            });
                        }
                    },
                }
            }
        })
        .ok();
}

pub struct PdfViewer {
    active_gen: Arc<AtomicU64>,
    view_epoch: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
    active_search: Arc<AtomicU64>,
    current_gen: u64,
    current_epoch: u64,
    patch_seq: u64,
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
    thumb_textures: HashMap<usize, (TextureHandle, u8, u64)>,
    thumb_lru: VecDeque<usize>,
    in_flight_thumbs: HashSet<usize>,
    sidebar_follow: Option<SidebarFollowRequest>,
    thumb_scroll: SidebarScrollTracker,
    outline_scroll: SidebarScrollTracker,
    selected_outline_idx: Option<usize>,

    // Rotation, page layout (Single vs Two-Page Spread), and reading tint
    pub page_layout: PdfPageLayout,
    pub rotation_quarters: u8,
    pub color_mode: PdfColorMode,
    last_view_invalidation: Instant,

    // Cached page bitmaps, crisp zoomed vector patches & text layers
    page_textures: HashMap<usize, CachedPageTex>,
    page_lru: VecDeque<usize>,
    in_flight_renders: HashMap<usize, (u32, u32, u64)>,
    page_patches: HashMap<usize, ActivePdfPatch>,
    in_flight_patches: HashMap<usize, RequestedPdfPatch>,
    last_patch_dispatch: Instant,
    text_layers: HashMap<usize, PdfPageTextLayer>,
    in_flight_text: HashSet<usize>,

    // Continuous scroll & zoom state (f64 scroll for sub-pixel accuracy at 10,000% zoom!)
    pub fit_mode: PdfFitMode,
    pub zoom: f32, // logical pixels per PDF point (1.0 = 72 DPI, 1.333 = 96 DPI 100%)
    target_zoom: f32,
    scroll_y: f64,
    target_scroll_y: f64,
    scroll_x: f64,
    target_scroll_x: f64,
    dragging_vscroll: Option<f32>,
    dragging_hscroll: Option<f32>,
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
        let view_epoch = Arc::new(AtomicU64::new(0));
        let active_patch_id = Arc::new(AtomicU64::new(0));
        let active_search = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = unbounded();
        let (thumb_tx, thumb_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();
        let ctx_slot = Arc::new(parking_lot::Mutex::new(Some(ctx)));
        spawn_pdf_worker(
            Arc::clone(&active_gen),
            Arc::clone(&view_epoch),
            Arc::clone(&active_patch_id),
            Arc::clone(&active_search),
            cmd_rx,
            thumb_rx,
            evt_tx,
            Arc::clone(&ctx_slot),
        );
        Self::empty_with_handles(
            active_gen,
            view_epoch,
            active_patch_id,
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
            preload.view_epoch,
            preload.active_patch_id,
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
        view_epoch: Arc<AtomicU64>,
        active_patch_id: Arc<AtomicU64>,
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
            view_epoch,
            active_patch_id,
            active_search,
            current_gen,
            current_epoch: 0,
            patch_seq: 0,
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
            sidebar_follow: None,
            thumb_scroll: SidebarScrollTracker::default(),
            outline_scroll: SidebarScrollTracker::default(),
            selected_outline_idx: None,
            page_layout: PdfPageLayout::SinglePage,
            rotation_quarters: 0,
            color_mode,
            last_view_invalidation: Instant::now() - Duration::from_secs(1),
            page_textures: HashMap::new(),
            page_lru: VecDeque::new(),
            in_flight_renders: HashMap::new(),
            page_patches: HashMap::new(),
            in_flight_patches: HashMap::new(),
            last_patch_dispatch: Instant::now() - Duration::from_secs(1),
            text_layers: HashMap::new(),
            in_flight_text: HashSet::new(),
            fit_mode: PdfFitMode::FitWidth,
            zoom: 1.333,
            target_zoom: 1.333,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            dragging_vscroll: None,
            dragging_hscroll: None,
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

    fn bump_view_epoch(&mut self) -> u64 {
        self.current_epoch = self.current_epoch.wrapping_add(1);
        self.view_epoch.store(self.current_epoch, Ordering::Release);
        self.current_epoch
    }

    pub fn cancel_pending(&mut self) {
        let next = self.current_gen.wrapping_add(1);
        self.current_gen = next;
        self.active_gen.store(next, Ordering::Release);
        self.bump_view_epoch();
        let sid = self.current_search_id.wrapping_add(1);
        self.current_search_id = sid;
        self.active_search.store(sid, Ordering::Release);
        self.search_hits.clear();
        self.active_hit_idx = 0;
        self.last_search_query.clear();
        let _ = self.cmd_tx.send(PdfCommand::CloseDoc);
    }

    pub fn open_path(&mut self, path: PathBuf, ctx: &Context) {
        let gen_id = self.current_gen.wrapping_add(1);
        self.current_gen = gen_id;
        self.active_gen.store(gen_id, Ordering::Release);
        let epoch = self.bump_view_epoch();
        self.current_path = path.clone();
        self.page_sizes.clear();
        self.outline.clear();
        self.page_textures.clear();
        self.page_lru.clear();
        self.in_flight_renders.clear();
        self.page_patches.clear();
        self.in_flight_patches.clear();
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
        self.sidebar_follow = Some(SidebarFollowRequest {
            page: 0,
            kind: SidebarFollowKind::Explicit,
        });
        self.thumb_scroll = SidebarScrollTracker::default();
        self.outline_scroll = SidebarScrollTracker::default();
        self.selected_outline_idx = None;
        self.sel_anchor = None;
        self.sel_focus = None;
        let sid = self.current_search_id.wrapping_add(1);
        self.current_search_id = sid;
        self.active_search.store(sid, Ordering::Release);
        self.search_hits.clear();
        self.active_hit_idx = 0;
        self.last_search_query.clear();

        let initial_w = if self.last_viewport_rect.width() > 200.0 {
            (((self.last_viewport_rect.width() - 48.0) * ctx.pixels_per_point()).round() as u32)
                .clamp(640, MAX_BASE_SIDE)
        } else {
            1800
        };
        let _ = self.cmd_tx.send(PdfCommand::OpenDoc {
            gen_id,
            epoch,
            path,
            initial_width_px: initial_w,
            color_mode: self.color_mode,
        });
        ctx.request_repaint();
    }

    pub fn toggle_sidebar(&mut self, ctx: &Context) {
        self.show_sidebar = !self.show_sidebar;
        self.sidebar_user_toggled = true;
        if self.show_sidebar {
            self.sidebar_follow = Some(SidebarFollowRequest {
                page: self.current_page,
                kind: SidebarFollowKind::Explicit,
            });
        }
        ctx.request_repaint();
    }

    fn apply_rotation_delta(&mut self, delta_quarters: u8, ctx: &Context) {
        // Capture current reading position (page + normalized vertical fraction inside that page)
        // so rotating never jumps the user away from the page they are reading.
        let anchor = if !self.page_sizes.is_empty() {
            let p = self.current_page.min(self.page_sizes.len() - 1);
            let top = self.page_top_y(p, self.zoom);
            let (_, ph) = self.effective_page_size(p);
            let page_h = (ph as f64 * self.zoom as f64).max(1.0);
            let frac = ((self.scroll_y - top) / page_h).clamp(0.0, 1.0);
            Some((p, frac))
        } else {
            None
        };

        self.rotation_quarters = (self.rotation_quarters + delta_quarters) % 4;
        self.invalidate_rendered_caches(true, true, ctx);

        if let Some((p, frac)) = anchor {
            let new_top = self.page_top_y(p, self.target_zoom);
            let (_, ph) = self.effective_page_size(p);
            let new_h = (ph as f64 * self.target_zoom as f64).max(1.0);
            let max_y = self.max_scroll_y(self.target_zoom);
            let restored_y = (new_top + frac * new_h).clamp(0.0, max_y);
            self.scroll_y = restored_y;
            self.target_scroll_y = restored_y;
            self.scroll_x = 0.0;
            self.target_scroll_x = 0.0;
        }
    }

    pub fn rotate_cw(&mut self, ctx: &Context) {
        self.apply_rotation_delta(1, ctx);
    }

    pub fn rotate_ccw(&mut self, ctx: &Context) {
        self.apply_rotation_delta(3, ctx);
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
            self.invalidate_rendered_caches(false, false, ctx);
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

    fn spread_dimensions(&self, left: usize, right: Option<usize>, zoom: f32) -> (f64, f64) {
        let z = zoom as f64;
        let (lw, lh) = self.effective_page_size(left);
        if let Some(r) = right {
            let (rw, rh) = self.effective_page_size(r);
            (
                lw as f64 * z + SPREAD_COL_GAP as f64 + rw as f64 * z,
                (lh.max(rh)) as f64 * z,
            )
        } else {
            (lw as f64 * z, lh as f64 * z)
        }
    }

    /// Cancel all queued stale renders/thumbnails via `view_epoch` (preventing worker backlog hangs).
    /// When `keep_gpu_preview` is true (rotation), existing page textures remain temporarily as
    /// zero-latency GPU-rotated previews until the crisp newly-rotated pages replace them.
    fn invalidate_rendered_caches(&mut self, clear_text: bool, keep_gpu_preview: bool, ctx: &Context) {
        self.bump_view_epoch();
        self.last_view_invalidation = Instant::now();
        self.in_flight_renders.clear();
        self.page_patches.clear();
        self.in_flight_patches.clear();
        self.in_flight_thumbs.clear();
        if !keep_gpu_preview {
            self.page_textures.clear();
            self.page_lru.clear();
            self.thumb_textures.clear();
            self.thumb_lru.clear();
        }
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
        let new_target = (old_target * factor).clamp(MIN_PDF_ZOOM, MAX_PDF_ZOOM);
        if (new_target - old_target).abs() < 1e-5 {
            return;
        }
        let ratio = (new_target as f64) / (old_target as f64);
        let vp = self.last_viewport_rect;
        if vp.width() > 10.0 && vp.height() > 10.0 {
            let pt = anchor.unwrap_or(vp.center());
            let rel_y = (pt.y - vp.min.y) as f64;
            let rel_x = (pt.x - vp.center().x) as f64;
            self.target_scroll_y = ((self.target_scroll_y + rel_y) * ratio - rel_y).max(0.0);
            self.target_scroll_x = (self.target_scroll_x + rel_x) * ratio - rel_x;
        }
        self.target_zoom = new_target;
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn jump_to_page(&mut self, page_1based: usize, ctx: &Context) {
        self.jump_to_page_internal(page_1based, ctx, Some(SidebarFollowKind::Explicit), None);
    }

    fn jump_to_page_from_sidebar(
        &mut self,
        page_0based: usize,
        outline_idx: Option<usize>,
        ctx: &Context,
    ) {
        // Clicking an item already visible in the sidebar must NOT yank sidebar scroll position.
        self.thumb_scroll.detached = false;
        self.thumb_scroll.last_manual_scroll = None;
        self.outline_scroll.detached = false;
        self.outline_scroll.last_manual_scroll = None;
        self.jump_to_page_internal(page_0based.saturating_add(1), ctx, None, outline_idx);
    }

    fn jump_to_page_internal(
        &mut self,
        page_1based: usize,
        ctx: &Context,
        follow_kind: Option<SidebarFollowKind>,
        outline_idx: Option<usize>,
    ) {
        if self.page_sizes.is_empty() {
            return;
        }
        let p = page_1based.saturating_sub(1).min(self.page_sizes.len() - 1);
        let y = self.page_top_y(p, self.target_zoom);
        self.target_scroll_y = y;
        self.scroll_y = y;
        self.current_page = p;
        self.page_jump_input = (p + 1).to_string();
        self.selected_outline_idx = outline_idx;
        if let Some(kind) = follow_kind {
            self.sidebar_follow = Some(SidebarFollowRequest { page: p, kind });
        }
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

    fn clear_search(&mut self, search: &mut SearchState, ctx: &Context) {
        self.last_search_query.clear();
        self.search_hits.clear();
        self.active_hit_idx = 0;

        let sid = self.current_search_id.wrapping_add(1);
        self.current_search_id = sid;
        self.active_search.store(sid, Ordering::Release);

        search.reset_results();
        ctx.request_repaint();
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, ctx: &Context) {
        if !search.open {
            if !self.last_search_query.is_empty()
                || !self.search_hits.is_empty()
                || search.searching
                || search.total_matches != 0
                || search.current_match != 0
            {
                self.clear_search(search, ctx);
            }
            return;
        }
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
            ctx.request_repaint();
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
                    y += ch.rect[1] as f64 * ph as f64 * self.target_zoom as f64
                        - (self.last_viewport_rect.height() * 0.35).max(80.0) as f64;
                }
            }
        } else if !self.in_flight_text.contains(&hit.page) {
            self.in_flight_text.insert(hit.page);
            let _ = self.cmd_tx.send(PdfCommand::ExtractText {
                gen_id: self.current_gen,
                epoch: self.current_epoch,
                page_index: hit.page,
                rotate: self.rotation_quarters,
            });
        }
        let max_y = self.max_scroll_y(self.target_zoom);
        self.target_scroll_y = y.clamp(0.0, max_y);
        self.selected_outline_idx = None;
        self.sidebar_follow = Some(SidebarFollowRequest {
            page: hit.page,
            kind: SidebarFollowKind::Explicit,
        });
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
            PdfFitMode::FitWidth => {
                ((avail_w - extra_gap).max(80.0) / eff_w.max(1.0)).clamp(MIN_PDF_ZOOM, 12.0)
            }
            PdfFitMode::FitPage => ((avail_w - extra_gap).max(80.0) / eff_w.max(1.0))
                .min(avail_h / eff_h.max(1.0))
                .clamp(MIN_PDF_ZOOM, 12.0),
            PdfFitMode::Custom => self.target_zoom,
        };
        let old = self.zoom.max(0.01) as f64;
        let ratio = (z as f64) / old;
        self.zoom = z;
        self.target_zoom = z;
        self.scroll_y = (self.scroll_y * ratio).max(0.0);
        self.target_scroll_y = self.scroll_y;
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
    }

    fn page_top_y(&self, page_index: usize, zoom: f32) -> f64 {
        let mut y = PAGE_GAP as f64;
        for (left, right) in self.spread_rows() {
            if left == page_index || right == Some(page_index) {
                return y;
            }
            let (_, rh) = self.spread_dimensions(left, right, zoom);
            y += rh + PAGE_GAP as f64;
        }
        y
    }

    fn total_doc_height(&self, zoom: f32) -> f64 {
        let mut h = PAGE_GAP as f64;
        for (left, right) in self.spread_rows() {
            let (_, rh) = self.spread_dimensions(left, right, zoom);
            h += rh + PAGE_GAP as f64;
        }
        h
    }

    fn max_scroll_y(&self, zoom: f32) -> f64 {
        (self.total_doc_height(zoom) - self.last_viewport_rect.height() as f64).max(0.0)
    }

    fn max_scroll_x(&self, zoom: f32, viewport_w: f32) -> f64 {
        let max_row_w = self
            .spread_rows()
            .iter()
            .map(|&(l, r)| self.spread_dimensions(l, r, zoom).0)
            .fold(0.0_f64, f64::max);
        ((max_row_w + 48.0 - viewport_w as f64) * 0.5).max(0.0)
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
        let mut page_uploads = 0usize;
        let mut thumb_uploads = 0usize;

        // If search was closed before this poll tick, cancel stale worker batches immediately so
        // late SearchProgress events cannot repopulate highlights or jump the viewport.
        if !search.open
            && (!self.last_search_query.is_empty()
                || !self.search_hits.is_empty()
                || search.searching)
        {
            self.clear_search(search, ctx);
        }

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
                    self.thumb_scroll = SidebarScrollTracker::default();
                    self.outline_scroll = SidebarScrollTracker::default();
                    self.selected_outline_idx = None;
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
                    epoch,
                    page_index,
                    width,
                    height,
                    rotate,
                    color_mode,
                    rgba,
                    text_layer,
                } => {
                    if gen_id != self.current_gen || epoch != self.current_epoch {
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
                        crisp_mipmap_tex_options(),
                    );
                    self.insert_page_texture(
                        page_index,
                        CachedPageTex {
                            tex,
                            pixel_w: width,
                            pixel_h: height,
                            rendered_rot: rotate,
                            rendered_color: color_mode,
                            epoch,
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
                    page_uploads += 1;
                    ctx.request_repaint();
                }
                PdfEvent::PatchRendered {
                    gen_id,
                    epoch,
                    patch_id,
                    page_index,
                    crop_norm,
                    width,
                    height,
                    rgba,
                } => {
                    if gen_id != self.current_gen || epoch != self.current_epoch {
                        continue;
                    }
                    if self
                        .in_flight_patches
                        .get(&page_index)
                        .map(|r| r.patch_id <= patch_id)
                        .unwrap_or(false)
                    {
                        self.in_flight_patches.remove(&page_index);
                    }
                    let is_newer = self
                        .page_patches
                        .get(&page_index)
                        .map(|p| patch_id >= p.patch_id)
                        .unwrap_or(true);
                    if !is_newer {
                        continue;
                    }
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("peekview_pdf_patch_{}", page_index),
                        ci,
                        TextureOptions::LINEAR,
                    );
                    self.page_patches.insert(
                        page_index,
                        ActivePdfPatch {
                            patch_id,
                            crop_norm,
                            pixel_w: width,
                            pixel_h: height,
                            epoch,
                            tex,
                        },
                    );
                    page_uploads += 1;
                    ctx.request_repaint();
                }
                PdfEvent::ThumbRendered {
                    gen_id,
                    epoch,
                    page_index,
                    width,
                    height,
                    rotate,
                    rgba,
                } => {
                    if gen_id != self.current_gen || epoch != self.current_epoch {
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
                        crisp_mipmap_tex_options(),
                    );
                    self.insert_thumb_texture(page_index, tex, rotate, epoch);
                    thumb_uploads += 1;
                    ctx.request_repaint();
                }
                PdfEvent::TextReady {
                    gen_id,
                    epoch,
                    page_index,
                    text_layer,
                } => {
                    if gen_id == self.current_gen && epoch == self.current_epoch {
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
                    if gen_id == self.current_gen
                        && search_id == self.current_search_id
                        && search.open
                        && !search.query.is_empty()
                    {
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
            if page_uploads >= MAX_TEX_UPLOADS_PER_FRAME
                || thumb_uploads >= MAX_THUMB_UPLOADS_PER_FRAME
            {
                animating = true;
                ctx.request_repaint();
                break;
            }
        }

        // Smooth zoom and scroll interpolation for 120 FPS responsive feel.
        let alpha = 1.0 - (-26.0 * dt).exp();
        let alpha_f64 = alpha as f64;
        if (self.target_zoom - self.zoom).abs() > 2e-4 * self.zoom.max(0.5) {
            self.zoom += (self.target_zoom - self.zoom) * alpha;
            if (self.target_zoom - self.zoom).abs() < 6e-4 * self.target_zoom.max(0.5) {
                self.zoom = self.target_zoom;
            }
            animating = true;
        }
        if (self.target_scroll_y - self.scroll_y).abs() > 0.35 {
            self.scroll_y += (self.target_scroll_y - self.scroll_y) * alpha_f64;
            if (self.target_scroll_y - self.scroll_y).abs() < 0.5 {
                self.scroll_y = self.target_scroll_y;
            }
            animating = true;
        }
        if (self.target_scroll_x - self.scroll_x).abs() > 0.35 {
            self.scroll_x += (self.target_scroll_x - self.scroll_x) * alpha_f64;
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

    fn insert_thumb_texture(&mut self, page_index: usize, tex: TextureHandle, rot: u8, epoch: u64) {
        self.thumb_textures.insert(page_index, (tex, rot, epoch));
        self.thumb_lru.retain(|&p| p != page_index);
        self.thumb_lru.push_back(page_index);
        while self.thumb_lru.len() > MAX_CACHED_THUMBS {
            if let Some(evict) = self.thumb_lru.pop_front() {
                self.thumb_textures.remove(&evict);
            }
        }
    }

    fn request_thumb_if_needed(&mut self, page_index: usize) {
        // After a rotation/theme change, let the primary visible page render first before thumbnails!
        if self.last_view_invalidation.elapsed() < Duration::from_millis(120) {
            return;
        }
        let has_current_thumb = self
            .thumb_textures
            .get(&page_index)
            .map(|(_, _, ep)| *ep == self.current_epoch)
            .unwrap_or(false);
        if has_current_thumb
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
            epoch: self.current_epoch,
            page_index,
            width: tw,
            height: th,
            rotate: self.rotation_quarters,
            color_mode: self.color_mode,
        });
    }

    fn is_zoom_animating(&self) -> bool {
        (self.target_zoom - self.zoom).abs() > 2e-4 * self.zoom.max(0.5)
    }

    fn request_page_if_needed(
        &mut self,
        page_index: usize,
        disp_w: f32,
        disp_h: f32,
        ppp: f32,
        is_prefetch: bool,
    ) {
        // Don't waste worker time on offscreen prefetch pages right after a rotation click!
        if is_prefetch && self.last_view_invalidation.elapsed() < Duration::from_millis(140) {
            return;
        }
        let mut req_w = (disp_w * ppp).round().max(64.0);
        let mut req_h = (disp_h * ppp).round().max(64.0);
        let max_dim = req_w.max(req_h);
        if max_dim > MAX_BASE_SIDE as f32 {
            let s = MAX_BASE_SIDE as f32 / max_dim;
            req_w *= s;
            req_h *= s;
        }
        let target_w = (req_w.round() as u32).clamp(64, MAX_BASE_SIDE);
        let target_h = (req_h.round() as u32).clamp(64, MAX_BASE_SIDE);

        let needs_render = match self.page_textures.get(&page_index) {
            None => true,
            Some(cached) => {
                if cached.epoch != self.current_epoch
                    || cached.rendered_rot != self.rotation_quarters
                    || cached.rendered_color != self.color_mode
                {
                    true
                } else {
                    // Tight 2% threshold ensures exact 1:1 physical-pixel crispness on HiDPI screens!
                    let ratio_w = (target_w as f32 / cached.pixel_w.max(1) as f32)
                        .max(cached.pixel_w as f32 / target_w.max(1) as f32);
                    let ratio_h = (target_h as f32 / cached.pixel_h.max(1) as f32)
                        .max(cached.pixel_h as f32 / target_h.max(1) as f32);
                    ratio_w.max(ratio_h) > 1.02
                        && !self.is_zoom_animating()
                        && self.last_zoom_change.elapsed() >= Duration::from_millis(45)
                }
            }
        };

        if !needs_render {
            if !self.text_layers.contains_key(&page_index)
                && !self.in_flight_text.contains(&page_index)
            {
                self.in_flight_text.insert(page_index);
                let _ = self.cmd_tx.send(PdfCommand::ExtractText {
                    gen_id: self.current_gen,
                    epoch: self.current_epoch,
                    page_index,
                    rotate: self.rotation_quarters,
                });
            }
            return;
        }

        if let Some(&(fw, fh, fep)) = self.in_flight_renders.get(&page_index) {
            if fep == self.current_epoch
                && fw.abs_diff(target_w) <= 6
                && fh.abs_diff(target_h) <= 6
            {
                return;
            }
        }

        let need_text = !self.text_layers.contains_key(&page_index);
        if need_text {
            self.in_flight_text.insert(page_index);
        }
        self.in_flight_renders
            .insert(page_index, (target_w, target_h, self.current_epoch));
        let _ = self.cmd_tx.send(PdfCommand::RenderPage {
            gen_id: self.current_gen,
            epoch: self.current_epoch,
            page_index,
            width: target_w,
            height: target_h,
            rotate: self.rotation_quarters,
            color_mode: self.color_mode,
            need_text,
        });
    }

    /// Request a crisp 1:1 physical-pixel vector crop patch whenever a visible page is zoomed
    /// beyond its base texture resolution (enabling razor-sharp "infinite" zoom up to 10,000%!).
    fn request_patch_if_needed(
        &mut self,
        page_index: usize,
        page_rect: Rect,
        viewport: Rect,
        ppp: f32,
        ctx: &Context,
    ) {
        let desired_full_w = page_rect.width() * ppp;
        let desired_full_h = page_rect.height() * ppp;
        let base_w = self
            .page_textures
            .get(&page_index)
            .filter(|c| c.epoch == self.current_epoch)
            .map(|c| c.pixel_w as f32)
            .unwrap_or(0.0);
        let base_h = self
            .page_textures
            .get(&page_index)
            .filter(|c| c.epoch == self.current_epoch)
            .map(|c| c.pixel_h as f32)
            .unwrap_or(0.0);

        // Only need a high-res crop patch when zoomed past the base page texture resolution.
        if desired_full_w <= (MAX_BASE_SIDE as f32) * 1.03
            && desired_full_h <= (MAX_BASE_SIDE as f32) * 1.03
            && (base_w == 0.0 || (desired_full_w <= base_w * 1.04 && desired_full_h <= base_h * 1.04))
        {
            self.page_patches.remove(&page_index);
            self.in_flight_patches.remove(&page_index);
            return;
        }

        let vis = page_rect.intersect(viewport);
        if vis.width() < 4.0 || vis.height() < 4.0 || page_rect.width() < 1.0 || page_rect.height() < 1.0 {
            return;
        }

        let vu0 = ((vis.min.x - page_rect.min.x) / page_rect.width()).clamp(0.0, 1.0);
        let vv0 = ((vis.min.y - page_rect.min.y) / page_rect.height()).clamp(0.0, 1.0);
        let vu1 = ((vis.max.x - page_rect.min.x) / page_rect.width()).clamp(vu0 + 1e-6, 1.0);
        let vv1 = ((vis.max.y - page_rect.min.y) / page_rect.height()).clamp(vv0 + 1e-6, 1.0);

        // 12% overscan margin around visible crop so small pans stay instant without immediate re-renders.
        let pad_u = (vu1 - vu0) * 0.12;
        let pad_v = (vv1 - vv0) * 0.12;
        let ru0 = (vu0 - pad_u).max(0.0);
        let rv0 = (vv0 - pad_v).max(0.0);
        let ru1 = (vu1 + pad_u).min(1.0);
        let rv1 = (vv1 + pad_v).min(1.0);

        let mut pw_f = ((ru1 - ru0) * desired_full_w).round().max(32.0);
        let mut ph_f = ((rv1 - rv0) * desired_full_h).round().max(32.0);
        let max_side = pw_f.max(ph_f);
        if max_side > MAX_PATCH_SIDE as f32 {
            let s = MAX_PATCH_SIDE as f32 / max_side;
            pw_f *= s;
            ph_f *= s;
        }
        let target_w = (pw_f.round() as u32).clamp(32, MAX_PATCH_SIDE);
        let target_h = (ph_f.round() as u32).clamp(32, MAX_PATCH_SIDE);
        let target_dx = target_w as f32 / (ru1 - ru0).max(1e-6);
        let target_dy = target_h as f32 / (rv1 - rv0).max(1e-6);

        let is_stale = |crop: [f32; 4], pw: u32, ph: u32, ep: u64| -> bool {
            if ep != self.current_epoch {
                return true;
            }
            let eps_u = (vu1 - vu0) * 0.002;
            let eps_v = (vv1 - vv0) * 0.002;
            let covers = crop[0] <= vu0 + eps_u
                && crop[1] <= vv0 + eps_v
                && crop[2] >= vu1 - eps_u
                && crop[3] >= vv1 - eps_v;
            if !covers {
                return true;
            }
            let cdx = pw as f32 / (crop[2] - crop[0]).max(1e-6);
            let cdy = ph as f32 / (crop[3] - crop[1]).max(1e-6);
            let rx = (target_dx / cdx.max(1e-3)).max(cdx / target_dx.max(1e-3));
            let ry = (target_dy / cdy.max(1e-3)).max(cdy / target_dy.max(1e-3));
            rx > 1.05 || ry > 1.05
        };

        let patch_stale = match self.page_patches.get(&page_index) {
            None => true,
            Some(p) => is_stale(p.crop_norm, p.pixel_w, p.pixel_h, p.epoch),
        };
        if !patch_stale {
            return;
        }

        if let Some(req) = self.in_flight_patches.get(&page_index) {
            if !is_stale(req.crop_norm, req.pixel_w, req.pixel_h, req.epoch) {
                return;
            }
        }

        let settled = !self.is_zoom_animating()
            && self.last_zoom_change.elapsed() >= Duration::from_millis(40);
        let periodic = self.last_patch_dispatch.elapsed() >= Duration::from_millis(140);
        if !(settled || periodic) {
            ctx.request_repaint_after(Duration::from_millis(45));
            return;
        }

        self.last_patch_dispatch = Instant::now();
        self.patch_seq = self.patch_seq.wrapping_add(1);
        let patch_id = self.patch_seq;
        self.active_patch_id.store(patch_id, Ordering::Release);
        let crop_norm = [ru0, rv0, ru1, rv1];
        self.in_flight_patches.insert(
            page_index,
            RequestedPdfPatch {
                patch_id,
                crop_norm,
                pixel_w: target_w,
                pixel_h: target_h,
                epoch: self.current_epoch,
            },
        );
        let _ = self.cmd_tx.send(PdfCommand::RenderPatch {
            gen_id: self.current_gen,
            epoch: self.current_epoch,
            patch_id,
            page_index,
            crop_norm,
            width: target_w,
            height: target_h,
            rotate: self.rotation_quarters,
            color_mode: self.color_mode,
        });
    }

    fn draw_sidebar(&mut self, ui: &mut Ui, theme: AppTheme) {
        let SidebarLayoutPlan::Expanded {
            min_w,
            default_w,
            max_w,
        } = compute_sidebar_layout(ui.available_width())
        else {
            // Temporarily collapse in narrow/split panes (~220..339pt) without mutating `show_sidebar`.
            return;
        };

        let ctx = ui.ctx().clone();
        let pal = theme.palette();
        let pane_id = ui.scope_id();
        let margin_x: i8 = if max_w < 148.0 { 6 } else { 8 };
        let now = Instant::now();

        let mut jump_target: Option<(usize, Option<usize>)> = None;
        let mut locate_clicked = false;
        let mut switch_to_thumbnails = false;

        egui::Panel::left(("pdf_preview_sidebar", pane_id))
            .resizable(true)
            .default_size(default_w)
            .size_range(min_w..=max_w)
            .frame(
                Frame::NONE
                    .fill(pal.sidebar_bg)
                    .inner_margin(Margin::symmetric(margin_x, 8))
                    .stroke(Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                let panel_rect = ui.max_rect().expand(8.0);
                let sidebar_hovered = ctx.input(|i| {
                    i.pointer
                        .hover_pos()
                        .is_some_and(|p| panel_rect.contains(p))
                });

                let total_pages = self.page_sizes.len();
                let avail_header_w = ui.available_width();
                let thumb_tip = format!("缩略图（共 {} 页）— 点击快速跳转", total_pages);
                let outline_tip = if self.outline.is_empty() {
                    "目录（当前文档无书签）".to_string()
                } else {
                    format!("目录（共 {} 项书签）— 按章节快速跳转", self.outline.len())
                };

                // Adaptive 28pt segmented header: counts -> short labels -> icons-only, never overflows.
                let thumb_count_lbl = format!("缩略图 ({})", total_pages);
                let outline_count_lbl = if self.outline.is_empty() {
                    "目录".to_string()
                } else {
                    format!("目录 ({})", self.outline.len())
                };
                let with_counts_w =
                    ui_kit::segments_width(ui, false, &[&thumb_count_lbl, &outline_count_lbl]);
                let short_w = ui_kit::segments_width(ui, false, &["缩略图", "目录"]);
                let icons_w = ui_kit::segments_width(ui, true, &["", ""]);
                let header_style =
                    select_sidebar_header_style(avail_header_w, with_counts_w, short_w);
                let (seg_w, seg_items) = match header_style {
                    SidebarHeaderStyle::WithCounts => (
                        with_counts_w,
                        [
                            (
                                SidebarTab::Thumbnails,
                                None,
                                thumb_count_lbl.as_str(),
                                thumb_tip.as_str(),
                            ),
                            (
                                SidebarTab::Outline,
                                None,
                                outline_count_lbl.as_str(),
                                outline_tip.as_str(),
                            ),
                        ],
                    ),
                    SidebarHeaderStyle::ShortLabels => (
                        short_w,
                        [
                            (SidebarTab::Thumbnails, None, "缩略图", thumb_tip.as_str()),
                            (SidebarTab::Outline, None, "目录", outline_tip.as_str()),
                        ],
                    ),
                    SidebarHeaderStyle::IconsOnly => (
                        icons_w,
                        [
                            (
                                SidebarTab::Thumbnails,
                                Some(ui_kit::Icon::Grid),
                                "",
                                thumb_tip.as_str(),
                            ),
                            (
                                SidebarTab::Outline,
                                Some(ui_kit::Icon::Outline),
                                "",
                                outline_tip.as_str(),
                            ),
                        ],
                    ),
                };

                let pad_left = ((avail_header_w - seg_w) * 0.5).max(0.0).floor();
                let mut next_tab_opt = None;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if pad_left > 0.0 {
                        ui.add_space(pad_left);
                    }
                    next_tab_opt = ui_kit::segmented_control(
                        ui,
                        &pal,
                        "pdf_sidebar_seg",
                        self.sidebar_tab,
                        &seg_items,
                    );
                });
                if let Some(next_tab) = next_tab_opt {
                    self.sidebar_tab = next_tab;
                    self.sidebar_follow = Some(SidebarFollowRequest {
                        page: self.current_page,
                        kind: SidebarFollowKind::Explicit,
                    });
                }

                ui.add_space(6.0);
                let lr = ui.available_rect_before_wrap();
                ui.painter().line_segment(
                    [Pos2::new(lr.min.x, lr.min.y), Pos2::new(lr.max.x, lr.min.y)],
                    Stroke::new(1.0, pal.divider),
                );
                ui.add_space(6.0);

                let body_h = ui.available_height().max(40.0);

                match self.sidebar_tab {
                    SidebarTab::Thumbnails => {
                        let total = total_pages;
                        let content_w = (ui.available_width()
                            - ui.spacing().scroll.allocated_width())
                        .max(56.0);
                        let thumb_max_w = (content_w - 20.0).clamp(48.0, 220.0);
                        // Uniform virtualized row height (bounded for 520x360 short windows).
                        let aspect = self
                            .page_sizes
                            .first()
                            .map(|_| {
                                let (pw, ph) = self.effective_page_size(0);
                                (ph / pw.max(1.0)).clamp(0.55, 1.65)
                            })
                            .unwrap_or(1.414);
                        let max_thumb_h = (body_h - THUMB_SLOT_CHROME_H - 12.0).clamp(56.0, 220.0);
                        let thumb_box_h = (thumb_max_w * aspect).clamp(44.0, max_thumb_h);
                        let slot_h = thumb_box_h + THUMB_SLOT_CHROME_H;
                        let row_stride = slot_h + THUMB_ROW_GAP;

                        let current_rows =
                            active_page_span(self.current_page, self.page_layout, total);
                        let follow_req = self.sidebar_follow.take();
                        let explicit_follow =
                            follow_req.is_some_and(|r| r.kind == SidebarFollowKind::Explicit);
                        let follow_rows = follow_req
                            .and_then(|r| active_page_span(r.page, self.page_layout, total))
                            .or(current_rows);

                        let (programmatic_offset, active_pos, show_locate_bar) =
                            self.thumb_scroll.plan_frame(
                                follow_req.map(|r| r.kind),
                                follow_rows,
                                current_rows,
                                slot_h,
                                row_stride,
                                total,
                                body_h,
                                sidebar_hovered,
                                now,
                            );

                        let mut scroll = ScrollArea::vertical()
                            .id_salt(("pdf_thumb_scroll", pane_id, &self.current_path))
                            .max_height(
                                (body_h - if show_locate_bar { 30.0 } else { 0.0 }).max(40.0),
                            )
                            .auto_shrink([false, false]);
                        if let Some(target_y) = programmatic_offset {
                            scroll = scroll.vertical_scroll_offset(target_y);
                        }

                        let scroll_out = ui
                            .scope(|ui| {
                                ui.spacing_mut().item_spacing.y = THUMB_ROW_GAP;
                                scroll.show_rows(ui, slot_h, total, |ui, range| {
                                    for p in
                                        range.start.saturating_sub(1)..(range.end + 2).min(total)
                                    {
                                        self.request_thumb_if_needed(p);
                                    }
                                    let draw_max_w =
                                        (ui.available_width() - 20.0).max(36.0).min(thumb_max_w);

                                    for p in range {
                                        let is_cur =
                                            current_rows.is_some_and(|(s, e)| p >= s && p <= e);
                                        let (pw, ph) = self.effective_page_size(p);
                                        let p_aspect = (ph / pw.max(1.0)).clamp(0.45, 2.0);
                                        let mut w = draw_max_w;
                                        let mut h = w * p_aspect;
                                        if h > thumb_box_h {
                                            h = thumb_box_h;
                                            w = (h / p_aspect).min(draw_max_w);
                                        }

                                        // Allocate exact `slot_h` so `show_rows` stride has zero cumulative drift.
                                        let (slot_rect, resp) = ui.allocate_exact_size(
                                            Vec2::new(ui.available_width(), slot_h),
                                            Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ui.set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        if resp.clicked() {
                                            jump_target = Some((p, None));
                                        }

                                        let painter = ui.painter_at(slot_rect);
                                        let card = slot_rect.shrink(1.0);
                                        if is_cur {
                                            painter.rect_filled(
                                                card,
                                                CornerRadius::same(7),
                                                pal.active_pill_bg,
                                            );
                                            painter.rect_stroke(
                                                card,
                                                CornerRadius::same(7),
                                                Stroke::new(1.0, pal.accent.linear_multiply(0.32)),
                                                StrokeKind::Inside,
                                            );
                                            let bar = Rect::from_min_size(
                                                Pos2::new(card.min.x + 2.0, card.min.y + 6.0),
                                                Vec2::new(3.0, (card.height() - 12.0).max(8.0)),
                                            );
                                            painter.rect_filled(
                                                bar,
                                                CornerRadius::same(2),
                                                pal.accent,
                                            );
                                        } else if resp.hovered() {
                                            painter.rect_filled(
                                                card,
                                                CornerRadius::same(7),
                                                pal.hover_fill,
                                            );
                                        }

                                        let thumb_rect = Rect::from_center_size(
                                            Pos2::new(
                                                slot_rect.center().x + 1.0,
                                                slot_rect.min.y + 6.0 + thumb_box_h * 0.5,
                                            ),
                                            Vec2::new(w, h),
                                        );
                                        painter.rect_filled(
                                            thumb_rect.translate(Vec2::new(0.0, 1.5)),
                                            CornerRadius::same(2),
                                            pal.shadow_color.linear_multiply(0.65),
                                        );
                                        painter.rect_filled(
                                            thumb_rect,
                                            CornerRadius::same(2),
                                            pal.pdf_sheet_bg,
                                        );

                                        if let Some((tex, rot, _)) = self.thumb_textures.get(&p) {
                                            paint_page_tex_with_rot(
                                                &painter,
                                                tex.id(),
                                                thumb_rect,
                                                (self.rotation_quarters + 4 - *rot) % 4,
                                            );
                                        } else if let Some(main_cached) = self.page_textures.get(&p)
                                        {
                                            paint_page_tex_with_rot(
                                                &painter,
                                                main_cached.tex.id(),
                                                thumb_rect,
                                                (self.rotation_quarters + 4
                                                    - main_cached.rendered_rot)
                                                    % 4,
                                            );
                                        } else {
                                            // Quiet paper skeleton while thumbnail renders.
                                            let inner = thumb_rect.shrink2(Vec2::new(
                                                (thumb_rect.width() * 0.14).max(4.0),
                                                (thumb_rect.height() * 0.14).max(5.0),
                                            ));
                                            if inner.width() >= 18.0 && inner.height() >= 22.0 {
                                                let skel = pal.divider.gamma_multiply(0.75);
                                                for (li, frac) in
                                                    [0.62_f32, 0.84, 0.52].iter().enumerate()
                                                {
                                                    let ly = inner.min.y + li as f32 * 6.0;
                                                    if ly + 2.5 < inner.center().y {
                                                        painter.rect_filled(
                                                            Rect::from_min_size(
                                                                Pos2::new(inner.min.x, ly),
                                                                Vec2::new(
                                                                    inner.width() * *frac,
                                                                    2.2,
                                                                ),
                                                            ),
                                                            CornerRadius::same(1),
                                                            skel,
                                                        );
                                                    }
                                                }
                                            }
                                            painter.text(
                                                Pos2::new(
                                                    thumb_rect.center().x,
                                                    thumb_rect.center().y
                                                        + thumb_rect.height() * 0.10,
                                                ),
                                                Align2::CENTER_CENTER,
                                                format!("{}", p + 1),
                                                FontId::monospace(11.5),
                                                pal.muted,
                                            );
                                        }

                                        let frame_stroke = if is_cur {
                                            Stroke::new(2.0, pal.accent)
                                        } else if resp.hovered() {
                                            Stroke::new(1.2, pal.accent.linear_multiply(0.55))
                                        } else {
                                            Stroke::new(1.0, pal.border)
                                        };
                                        painter.rect_stroke(
                                            thumb_rect,
                                            CornerRadius::same(2),
                                            frame_stroke,
                                            StrokeKind::Outside,
                                        );

                                        let page_str = format!("{}", p + 1);
                                        let page_font = FontId::monospace(11.2);
                                        let lbl_center =
                                            Pos2::new(slot_rect.center().x, slot_rect.max.y - 11.5);
                                        if is_cur {
                                            let tw = painter
                                                .layout_no_wrap(
                                                    page_str.clone(),
                                                    page_font.clone(),
                                                    pal.on_accent,
                                                )
                                                .size()
                                                .x;
                                            let pill = Rect::from_center_size(
                                                lbl_center,
                                                Vec2::new((tw + 14.0).max(26.0), 16.5),
                                            );
                                            painter.rect_filled(
                                                pill,
                                                CornerRadius::same(8),
                                                pal.accent,
                                            );
                                            painter.text(
                                                lbl_center,
                                                Align2::CENTER_CENTER,
                                                page_str,
                                                page_font,
                                                pal.on_accent,
                                            );
                                        } else {
                                            painter.text(
                                                lbl_center,
                                                Align2::CENTER_CENTER,
                                                page_str,
                                                page_font,
                                                if resp.hovered() { pal.text } else { pal.muted },
                                            );
                                        }
                                        ui_kit::focus_ring(ui, &resp, &pal);
                                        let _ = resp.on_hover_text(format!(
                                            "第 {} / {} 页",
                                            p + 1,
                                            total
                                        ));
                                    }
                                })
                            })
                            .inner;

                        self.thumb_scroll.finish_frame(
                            current_rows,
                            slot_h,
                            row_stride,
                            scroll_out.state.clamped_offset().y,
                            scroll_out.inner_rect.height(),
                            programmatic_offset.is_some(),
                            explicit_follow,
                            now,
                        );
                        if show_locate_bar {
                            ui.add_space(4.0);
                            locate_clicked = draw_sidebar_locate_pill(
                                ui,
                                &pal,
                                active_pos,
                                self.current_page.min(total.saturating_sub(1)) + 1,
                                false,
                            );
                        }
                    }
                    SidebarTab::Outline => {
                        if self.outline.is_empty() {
                            self.sidebar_follow = None;
                            let compact = ui.available_width() < 138.0;
                            ui.add_space((body_h * 0.14).clamp(14.0, 44.0));
                            ui.vertical_centered(|ui| {
                                let (icon_r, _) =
                                    ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                                ui.painter()
                                    .circle_filled(icon_r.center(), 17.0, pal.control_bg);
                                ui.painter().circle_stroke(
                                    icon_r.center(),
                                    17.0,
                                    Stroke::new(1.0, pal.border),
                                );
                                ui_kit::draw_icon(
                                    ui.painter(),
                                    icon_r.center(),
                                    16.0,
                                    ui_kit::Icon::Outline,
                                    pal.muted,
                                );
                                ui.add_space(10.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if compact {
                                            "无目录书签"
                                        } else {
                                            "当前 PDF 无目录书签"
                                        })
                                        .size(12.2)
                                        .color(pal.text),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if compact {
                                            "可用缩略图跳转"
                                        } else {
                                            "可切换至缩略图按页预览与跳转"
                                        })
                                        .size(11.3)
                                        .color(pal.muted),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(12.0);
                                if ui_kit::outlined_button(
                                    ui,
                                    &pal,
                                    Some(ui_kit::Icon::Grid),
                                    if compact {
                                        "缩略图"
                                    } else {
                                        "切换至缩略图"
                                    },
                                    false,
                                    "切换到页面缩略图导航",
                                )
                                .clicked()
                                {
                                    switch_to_thumbnails = true;
                                }
                            });
                        } else {
                            let total_items = self.outline.len();
                            let row_h = OUTLINE_ROW_H;
                            let row_stride = OUTLINE_ROW_H + OUTLINE_ROW_GAP;
                            let active_outline_idx = resolve_active_outline_index(
                                &self.outline,
                                self.current_page,
                                self.page_layout,
                                total_pages,
                                self.selected_outline_idx,
                            );
                            let current_rows = active_outline_idx.map(|i| (i, i));
                            let follow_req = self.sidebar_follow.take();
                            let explicit_follow =
                                follow_req.is_some_and(|r| r.kind == SidebarFollowKind::Explicit);
                            let follow_rows = follow_req
                                .and_then(|r| {
                                    resolve_active_outline_index(
                                        &self.outline,
                                        r.page,
                                        self.page_layout,
                                        total_pages,
                                        self.selected_outline_idx,
                                    )
                                    .map(|i| (i, i))
                                })
                                .or(current_rows);

                            let (programmatic_offset, active_pos, show_locate_bar) =
                                self.outline_scroll.plan_frame(
                                    follow_req.map(|r| r.kind),
                                    follow_rows,
                                    current_rows,
                                    row_h,
                                    row_stride,
                                    total_items,
                                    body_h,
                                    sidebar_hovered,
                                    now,
                                );

                            let page_font = FontId::monospace(10.5);
                            let base_page_num_w = ui
                                .painter()
                                .layout_no_wrap(
                                    format!("{}", total_pages.max(1)),
                                    page_font.clone(),
                                    pal.muted,
                                )
                                .size()
                                .x
                                .ceil();

                            let mut scroll = ScrollArea::vertical()
                                .id_salt(("pdf_outline_scroll", pane_id, &self.current_path))
                                .max_height(
                                    (body_h - if show_locate_bar { 30.0 } else { 0.0 }).max(40.0),
                                )
                                .auto_shrink([false, false]);
                            if let Some(target_y) = programmatic_offset {
                                scroll = scroll.vertical_scroll_offset(target_y);
                            }

                            let scroll_out = ui
                                .scope(|ui| {
                                    ui.spacing_mut().item_spacing.y = OUTLINE_ROW_GAP;
                                    scroll.show_rows(ui, row_h, total_items, |ui, range| {
                                        for idx in range {
                                            let item = &self.outline[idx];
                                            let is_cur = active_outline_idx == Some(idx);
                                            let (row_rect, resp) = ui.allocate_exact_size(
                                                Vec2::new(ui.available_width(), row_h),
                                                Sense::click(),
                                            );
                                            let hovered = resp.hovered();
                                            if hovered {
                                                ui.set_cursor_icon(CursorIcon::PointingHand);
                                            }
                                            if resp.clicked() {
                                                jump_target = Some((item.page_index, Some(idx)));
                                            }

                                            let p = ui.painter();
                                            if is_cur {
                                                p.rect_filled(
                                                    row_rect,
                                                    CornerRadius::same(6),
                                                    pal.active_pill_bg,
                                                );
                                                let bar = Rect::from_min_size(
                                                    Pos2::new(
                                                        row_rect.min.x + 1.5,
                                                        row_rect.min.y + 4.0,
                                                    ),
                                                    Vec2::new(
                                                        2.5,
                                                        (row_rect.height() - 8.0).max(8.0),
                                                    ),
                                                );
                                                p.rect_filled(
                                                    bar,
                                                    CornerRadius::same(1),
                                                    pal.accent,
                                                );
                                            } else if hovered {
                                                p.rect_filled(
                                                    row_rect,
                                                    CornerRadius::same(6),
                                                    pal.hover_fill,
                                                );
                                            }

                                            let page_label = format!("{}", item.page_index + 1);
                                            let page_num_w = if item.page_index + 1 > total_pages {
                                                p.layout_no_wrap(
                                                    page_label.clone(),
                                                    page_font.clone(),
                                                    pal.muted,
                                                )
                                                .size()
                                                .x
                                                .ceil()
                                                .max(base_page_num_w)
                                            } else {
                                                base_page_num_w
                                            };
                                            let metrics = compute_outline_row_metrics(
                                                row_rect.width(),
                                                item.depth,
                                                page_num_w,
                                            );

                                            if item.depth > 0 && metrics.indent >= 5.0 {
                                                p.circle_filled(
                                                    Pos2::new(
                                                        row_rect.min.x + metrics.title_x - 4.5,
                                                        row_rect.center().y,
                                                    ),
                                                    1.4,
                                                    if is_cur { pal.accent } else { pal.divider },
                                                );
                                            }

                                            let display_title =
                                                normalize_outline_title(&item.title);
                                            let title_size =
                                                if item.depth == 0 { 12.2 } else { 11.6 };
                                            let title_color = if is_cur {
                                                pal.active_pill_text
                                            } else if hovered || item.depth == 0 {
                                                pal.text
                                            } else {
                                                pal.muted
                                            };
                                            let title_rect = Rect::from_min_size(
                                                Pos2::new(
                                                    row_rect.min.x + metrics.title_x,
                                                    row_rect.min.y,
                                                ),
                                                Vec2::new(metrics.title_max_w, row_rect.height()),
                                            );
                                            let elided = ui_kit::text_line(
                                                ui,
                                                title_rect,
                                                &display_title,
                                                title_size,
                                                title_color,
                                            );

                                            p.text(
                                                Pos2::new(
                                                    row_rect.min.x + metrics.page_right_x,
                                                    row_rect.center().y,
                                                ),
                                                Align2::RIGHT_CENTER,
                                                page_label,
                                                page_font.clone(),
                                                if is_cur {
                                                    pal.active_pill_text
                                                } else {
                                                    pal.muted
                                                },
                                            );
                                            ui_kit::focus_ring(ui, &resp, &pal);
                                            if elided || item.depth > 4 {
                                                let _ = resp.on_hover_text(format!(
                                                    "{}\n第 {} 页",
                                                    display_title,
                                                    item.page_index + 1
                                                ));
                                            }
                                        }
                                    })
                                })
                                .inner;

                            self.outline_scroll.finish_frame(
                                current_rows,
                                row_h,
                                row_stride,
                                scroll_out.state.clamped_offset().y,
                                scroll_out.inner_rect.height(),
                                programmatic_offset.is_some(),
                                explicit_follow,
                                now,
                            );
                            if show_locate_bar {
                                ui.add_space(4.0);
                                locate_clicked = draw_sidebar_locate_pill(
                                    ui,
                                    &pal,
                                    active_pos,
                                    self.current_page.min(total_pages.saturating_sub(1)) + 1,
                                    true,
                                );
                            }
                        }
                    }
                }
            });

        if switch_to_thumbnails {
            self.sidebar_tab = SidebarTab::Thumbnails;
            self.sidebar_follow = Some(SidebarFollowRequest {
                page: self.current_page,
                kind: SidebarFollowKind::Explicit,
            });
            ctx.request_repaint();
        } else if let Some((target_p, outline_idx)) = jump_target {
            self.jump_to_page_from_sidebar(target_p, outline_idx, &ctx);
        } else if locate_clicked {
            match self.sidebar_tab {
                SidebarTab::Thumbnails => self.thumb_scroll.reset_detach(),
                SidebarTab::Outline => self.outline_scroll.reset_detach(),
            }
            self.sidebar_follow = Some(SidebarFollowRequest {
                page: self.current_page,
                kind: SidebarFollowKind::Explicit,
            });
            ctx.request_repaint();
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

        if search.open || !self.last_search_query.is_empty() || !self.search_hits.is_empty() {
            self.trigger_search(search, &ctx);
        }

        // Render collapsible preview sidebar BEFORE computing main page viewport rect.
        if self.show_sidebar && !self.page_sizes.is_empty() && self.error.is_none() {
            self.draw_sidebar(ui, theme);
        }

        let outer_rect = ui.available_rect_before_wrap();
        const SB_SIZE: f32 = 13.0;
        let prelim_total_h = self.total_doc_height(self.zoom);
        let has_vscroll = !self.page_sizes.is_empty()
            && prelim_total_h > (outer_rect.height() as f64 - SB_SIZE as f64).max(1.0);
        let prelim_w = (outer_rect.width() - if has_vscroll { SB_SIZE } else { 0.0 }).max(60.0);
        let has_hscroll = !self.page_sizes.is_empty()
            && self.max_scroll_x(self.zoom, prelim_w) > 1.0;
        let sb_right = if has_vscroll { SB_SIZE } else { 0.0 };
        let sb_bottom = if has_hscroll { SB_SIZE } else { 0.0 };
        let rect = Rect::from_min_max(
            outer_rect.min,
            Pos2::new(
                (outer_rect.max.x - sb_right).max(outer_rect.min.x + 60.0),
                (outer_rect.max.y - sb_bottom).max(outer_rect.min.y + 60.0),
            ),
        );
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
                self.target_scroll_x -= (wheel.horiz_delta * 1.35) as f64;
                animating = true;
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                let max_y = self.max_scroll_y(self.target_zoom);
                self.target_scroll_y =
                    (self.target_scroll_y - (wheel.vert_delta * 1.35) as f64).clamp(0.0, max_y);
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
                    (self.target_scroll_y - (scroll_delta.y * 1.15) as f64).clamp(0.0, max_y);
                self.target_scroll_x -= (scroll_delta.x * 1.1) as f64;
                animating = true;
                ctx.request_repaint();
            }
        }

        let spreads = self.spread_rows();
        let total_h = self.total_doc_height(self.zoom);
        let max_y = (total_h - rect.height() as f64).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, max_y);
        self.target_scroll_y = self.target_scroll_y.clamp(0.0, self.max_scroll_y(self.target_zoom));

        let max_x_pan = self.max_scroll_x(self.zoom, rect.width());
        let target_max_x_pan = self.max_scroll_x(self.target_zoom, rect.width());
        self.scroll_x = self.scroll_x.clamp(-max_x_pan, max_x_pan);
        self.target_scroll_x = self.target_scroll_x.clamp(-target_max_x_pan, target_max_x_pan);

        // Compute visible pages (both SinglePage and TwoPageSpread!) using f64 doc coords
        // so positioning stays sub-pixel accurate even at 10,000% zoom on huge multi-page PDFs.
        let mut visible_pages: Vec<(usize, Rect)> = Vec::new();
        let mut y_cursor = PAGE_GAP as f64;
        let view_top = self.scroll_y;
        let view_bottom = self.scroll_y + rect.height() as f64;
        let view_mid = self.scroll_y + rect.height() as f64 * 0.35;
        let mut detected_current_page = self.current_page.min(self.page_sizes.len() - 1);
        let z64 = self.zoom as f64;

        for (left, right) in spreads {
            let (row_w, row_h) = self.spread_dimensions(left, right, self.zoom);
            let top = y_cursor;
            let bottom = y_cursor + row_h;

            if view_mid >= top - PAGE_GAP as f64 * 0.5 && view_mid <= bottom + PAGE_GAP as f64 * 0.5
            {
                detected_current_page = left;
            }

            if bottom >= view_top - 40.0 && top <= view_bottom + 40.0 {
                let row_x = rect.center().x as f64 - row_w * 0.5 - self.scroll_x;
                let (lw, lh) = self.effective_page_size(left);
                let l_disp_w = lw as f64 * z64;
                let l_disp_h = lh as f64 * z64;
                let l_y = rect.min.y as f64 + top + (row_h - l_disp_h) * 0.5 - self.scroll_y;
                visible_pages.push((
                    left,
                    Rect::from_min_size(
                        Pos2::new(row_x as f32, l_y as f32),
                        Vec2::new(l_disp_w as f32, l_disp_h as f32),
                    ),
                ));

                if let Some(r_idx) = right {
                    let (rw, rh) = self.effective_page_size(r_idx);
                    let r_disp_w = rw as f64 * z64;
                    let r_disp_h = rh as f64 * z64;
                    let r_x = row_x + l_disp_w + SPREAD_COL_GAP as f64;
                    let r_y = rect.min.y as f64 + top + (row_h - r_disp_h) * 0.5 - self.scroll_y;
                    visible_pages.push((
                        r_idx,
                        Rect::from_min_size(
                            Pos2::new(r_x as f32, r_y as f32),
                            Vec2::new(r_disp_w as f32, r_disp_h as f32),
                        ),
                    ));
                }
            }
            y_cursor = bottom + PAGE_GAP as f64;
        }

        if detected_current_page != self.current_page {
            let same_spread = self.page_layout == PdfPageLayout::TwoPageSpread
                && (detected_current_page / 2) == (self.current_page / 2);
            self.current_page = detected_current_page;
            if !same_spread {
                self.selected_outline_idx = None;
                // Do not clobber a pending explicit navigation jump with a passive scroll tick.
                if !matches!(
                    self.sidebar_follow.map(|r| r.kind),
                    Some(SidebarFollowKind::Explicit)
                ) {
                    self.sidebar_follow = Some(SidebarFollowRequest {
                        page: detected_current_page,
                        kind: SidebarFollowKind::Passive,
                    });
                }
            }
            if !self.page_jump_editing {
                self.page_jump_input = (self.current_page + 1).to_string();
            }
            ctx.request_repaint();
        }

        self.last_visible_pages = visible_pages.clone();

        // Request renders for visible pages + crisp vector zoom patches + bounded neighbor prefetch.
        let ppp = ctx.pixels_per_point();
        let vis_set: HashSet<usize> = visible_pages.iter().map(|(i, _)| *i).collect();
        self.page_patches.retain(|p, _| vis_set.contains(p));
        self.in_flight_patches.retain(|p, _| vis_set.contains(p));

        let first_vis = visible_pages.first().map(|(i, _)| *i);
        let last_vis = visible_pages.last().map(|(i, _)| *i);
        for &(idx, page_rect) in &visible_pages {
            self.request_page_if_needed(idx, page_rect.width(), page_rect.height(), ppp, false);
            self.request_patch_if_needed(idx, page_rect, rect, ppp, &ctx);
        }
        if let Some(last) = last_vis {
            let ahead = if self.page_layout == PdfPageLayout::TwoPageSpread { 2 } else { 1 };
            for off in 1..=ahead {
                if last + off < self.page_sizes.len() {
                    let (pw, ph) = self.effective_page_size(last + off);
                    self.request_page_if_needed(
                        last + off,
                        pw * self.zoom,
                        ph * self.zoom,
                        ppp,
                        true,
                    );
                }
            }
        }
        if let Some(first) = first_vis {
            if first > 0 {
                let (pw, ph) = self.effective_page_size(first - 1);
                self.request_page_if_needed(
                    first - 1,
                    pw * self.zoom,
                    ph * self.zoom,
                    ppp,
                    true,
                );
            }
        }

        // Space+Drag or Middle-Drag panning vs Left-Drag text selection.
        let space_down = ui.input(|i| i.key_down(egui::Key::Space));
        let middle_drag = response.dragged_by(egui::PointerButton::Middle);
        if middle_drag || (space_down && response.dragged_by(egui::PointerButton::Primary)) {
            self.is_panning = true;
            let delta = response.drag_delta();
            self.scroll_y = (self.scroll_y - delta.y as f64).clamp(0.0, max_y);
            self.target_scroll_y = self.scroll_y;
            self.scroll_x = (self.scroll_x - delta.x as f64).clamp(-max_x_pan, max_x_pan);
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
            let snapped_rect = snap_rect_to_pixels(page_rect, ppp);
            // Layered editorial paper shadow for realistic depth on the studio stage
            painter.rect_filled(
                snapped_rect.translate(Vec2::new(0.0, 5.0)).expand(2.5),
                4.0,
                shadow_soft,
            );
            painter.rect_filled(
                snapped_rect.translate(Vec2::new(0.0, 1.5)).expand(0.5),
                2.0,
                shadow_tight,
            );
            painter.rect_filled(snapped_rect, 2.0, sheet_bg);

            let vis_page = snapped_rect.intersect(rect);
            let patch_covers_vis = self
                .page_patches
                .get(&idx)
                .filter(|p| p.epoch == self.current_epoch)
                .map(|p| {
                    let [u0, v0, u1, v1] = p.crop_norm;
                    let pr = Rect::from_min_max(
                        Pos2::new(
                            page_rect.min.x + u0 * page_rect.width(),
                            page_rect.min.y + v0 * page_rect.height(),
                        ),
                        Pos2::new(
                            page_rect.min.x + u1 * page_rect.width(),
                            page_rect.min.y + v1 * page_rect.height(),
                        ),
                    );
                    pr.min.x <= vis_page.min.x + 1.0
                        && pr.min.y <= vis_page.min.y + 1.0
                        && pr.max.x >= vis_page.max.x - 1.0
                        && pr.max.y >= vis_page.max.y - 1.0
                })
                .unwrap_or(false);

            if !patch_covers_vis {
                if let Some(cached) = self.page_textures.get(&idx) {
                    let delta_rot = (self.rotation_quarters + 4 - cached.rendered_rot) % 4;
                    paint_page_tex_with_rot(&painter, cached.tex.id(), snapped_rect, delta_rot);
                } else {
                    painter.text(
                        snapped_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("正在渲染第 {} 页...", idx + 1),
                        FontId::proportional(13.0),
                        pal.muted,
                    );
                }
            }

            // Overlay crisp 1:1 physical-pixel vector crop patch when zoomed past base resolution!
            if let Some(patch) = self.page_patches.get(&idx) {
                if patch.epoch == self.current_epoch {
                    let [u0, v0, u1, v1] = patch.crop_norm;
                    let pr = Rect::from_min_max(
                        Pos2::new(
                            page_rect.min.x + u0 * page_rect.width(),
                            page_rect.min.y + v0 * page_rect.height(),
                        ),
                        Pos2::new(
                            page_rect.min.x + u1 * page_rect.width(),
                            page_rect.min.y + v1 * page_rect.height(),
                        ),
                    );
                    painter.image(
                        patch.tex.id(),
                        snap_rect_to_pixels(pr, ppp),
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
            }

            painter.rect_stroke(
                snapped_rect,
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
                if search.open && !self.search_hits.is_empty() {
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

        // Strictly disjoint 13px clickable & draggable vertical + horizontal scrollbars
        let full_painter = ui.painter_at(outer_rect);
        let (sb_hover_pos, sb_interact_pos, sb_pressed, sb_down) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
            )
        });

        if has_vscroll && max_y > 1.0 {
            let vtrack = Rect::from_min_max(
                Pos2::new(rect.max.x, outer_rect.min.y),
                Pos2::new(outer_rect.max.x, rect.max.y),
            );
            let _ = ui.allocate_rect(vtrack, Sense::hover());
            let pad = 2.0;
            let usable_h = (vtrack.height() - pad * 2.0).max(1.0);
            let ratio = (rect.height() as f64 / total_h.max(1.0)).clamp(0.04, 1.0) as f32;
            let thumb_h = (usable_h * ratio).clamp(30.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let frac = (self.scroll_y / max_y).clamp(0.0, 1.0) as f32;
            let thumb_y = vtrack.min.y + pad + frac * travel;
            let thumb_rect = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new((SB_SIZE - 4.0).max(4.0), thumb_h),
            );

            let mut v_hovered = false;
            if self.dragging_vscroll.is_none() && self.dragging_hscroll.is_none() {
                if let Some(p) = sb_hover_pos {
                    if vtrack.contains(p) {
                        v_hovered = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if sb_pressed {
                            if thumb_rect.contains(p) {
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
                    if let Some(p) = sb_interact_pos {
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
            let thumb_col = if self.dragging_vscroll.is_some() {
                pal.accent
            } else if v_hovered {
                pal.muted.gamma_multiply(0.9)
            } else if dark_mode {
                Color32::from_rgba_unmultiplied(150, 160, 178, 150)
            } else {
                Color32::from_rgba_unmultiplied(120, 130, 145, 145)
            };
            full_painter.rect_filled(thumb_rect, 4.0, thumb_col);

            // Floating page indicator bubble while dragging vertical scrollbar
            if self.dragging_vscroll.is_some() {
                let pill_text = format!(
                    "第 {} / {} 页",
                    self.current_page + 1,
                    self.page_sizes.len().max(1)
                );
                let pill_w = (pill_text.chars().count() as f32 * 8.5 + 20.0).max(82.0);
                let pill_h = 24.0;
                let py = thumb_rect
                    .center()
                    .y
                    .clamp(rect.min.y + 18.0, rect.max.y - 18.0);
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
                    egui::Align2::CENTER_CENTER,
                    pill_text,
                    FontId::proportional(11.8),
                    pal.text,
                );
            }
        } else {
            self.dragging_vscroll = None;
        }

        if has_hscroll && max_x_pan > 1.0 {
            let htrack = Rect::from_min_max(
                Pos2::new(outer_rect.min.x, rect.max.y),
                Pos2::new(rect.max.x, outer_rect.max.y),
            );
            let _ = ui.allocate_rect(htrack, Sense::hover());
            let pad = 2.0;
            let usable_w = (htrack.width() - pad * 2.0).max(1.0);
            let span_w = (rect.width() as f64 + max_x_pan * 2.0).max(1.0);
            let ratio = (rect.width() as f64 / span_w).clamp(0.06, 1.0) as f32;
            let thumb_w = (usable_w * ratio).clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let frac = ((self.scroll_x + max_x_pan) / (max_x_pan * 2.0)).clamp(0.0, 1.0) as f32;
            let thumb_x = htrack.min.x + pad + frac * travel;
            let thumb_rect = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, (SB_SIZE - 4.0).max(4.0)),
            );

            let mut h_hovered = false;
            if self.dragging_hscroll.is_none() && self.dragging_vscroll.is_none() {
                if let Some(p) = sb_hover_pos {
                    if htrack.contains(p) {
                        h_hovered = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if sb_pressed {
                            if thumb_rect.contains(p) {
                                self.dragging_hscroll = Some(p.x - thumb_x);
                            } else {
                                let grab = thumb_w * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.x - grab - (htrack.min.x + pad)) / travel).clamp(0.0, 1.0)
                                        as f64
                                } else {
                                    0.5
                                };
                                self.scroll_x = -max_x_pan + f * (max_x_pan * 2.0);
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
                    if let Some(p) = sb_interact_pos {
                        let f = if travel > 0.5 {
                            ((p.x - grab - (htrack.min.x + pad)) / travel).clamp(0.0, 1.0) as f64
                        } else {
                            0.5
                        };
                        self.scroll_x = -max_x_pan + f * (max_x_pan * 2.0);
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
                pal.muted.gamma_multiply(0.9)
            } else if dark_mode {
                Color32::from_rgba_unmultiplied(150, 160, 178, 150)
            } else {
                Color32::from_rgba_unmultiplied(120, 130, 145, 145)
            };
            full_painter.rect_filled(thumb_rect, 4.0, hcol);
        } else {
            self.dragging_hscroll = None;
        }

        if has_vscroll && has_hscroll {
            let corner = Rect::from_min_max(Pos2::new(rect.max.x, rect.max.y), outer_rect.max);
            full_painter.rect_filled(corner, 0.0, pal.sidebar_bg);
        }

        if self.last_zoom_change.elapsed() < Duration::from_millis(80)
            || self.last_view_invalidation.elapsed() < Duration::from_millis(160)
        {
            ctx.request_repaint_after(Duration::from_millis(50));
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

/// Paint a PDF page texture into `rect`, rotating its UVs by `delta_rot` quarters CW
/// so rotating a page produces an instant 0 ms GPU preview with zero white flash!
fn paint_page_tex_with_rot(
    painter: &egui::Painter,
    tex_id: egui::TextureId,
    rect: Rect,
    delta_rot: u8,
) {
    let r = delta_rot % 4;
    if r == 0 {
        painter.image(
            tex_id,
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        return;
    }
    let uvs = match r {
        1 => [
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
        ],
        2 => [
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
        ],
        _ => [
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
        ],
    };
    let positions = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let mut mesh = egui::Mesh::with_texture(tex_id);
    for i in 0..4 {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: positions[i],
            uv: uvs[i],
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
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
        let lib = PdfiumLib::global().expect("load pdfium.dll");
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

    #[test]
    fn pdf_extreme_zoom_crop_and_multithread_rotation_safety() {
        let pdf_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_assets/paper_bilingual_20p.pdf");
        if !pdf_path.exists() {
            return;
        }
        let lib = PdfiumLib::global().expect("load global pdfium");
        let doc = lib.open_document(&pdf_path).expect("open bilingual PDF");

        // Locate a known glyph ("单") on page 0 at each rotation 0/1/2/3 and verify
        // extreme vector crop rendering (equivalent to ~2,000% and ~10,000% zoom!) produces crisp ink.
        for rot in 0..4u8 {
            let layer = doc.extract_page_text(0, rot).expect("extract text");
            let glyph = layer
                .chars
                .iter()
                .find(|c| c.ch == '单' && c.has_box)
                .expect("find glyph 单");
            let cx = (glyph.rect[0] + glyph.rect[2]) * 0.5;
            let cy = (glyph.rect[1] + glyph.rect[3]) * 0.5;

            for span in [0.06_f32, 0.012_f32] {
                let crop = [
                    (cx - span * 0.5).clamp(0.0, 0.99),
                    (cy - span * 0.5).clamp(0.0, 0.99),
                    (cx + span * 0.5).clamp(0.01, 1.0),
                    (cy + span * 0.5).clamp(0.01, 1.0),
                ];
                let rgba = doc
                    .render_page_crop_rgba(0, crop, 320, 320, rot, PdfColorMode::Normal)
                    .expect("render extreme zoomed PDF crop");
                let dark_px = rgba
                    .chunks_exact(4)
                    .filter(|px| px[0] < 160 && px[1] < 160 && px[2] < 160)
                    .count();
                let light_px = rgba
                    .chunks_exact(4)
                    .filter(|px| px[0] > 235 && px[1] > 235 && px[2] > 235)
                    .count();
                assert!(
                    dark_px > 500 && light_px > 500,
                    "Expected crisp zoomed glyph ink + paper at rot={rot} span={span}, got dark={dark_px}, light={light_px}"
                );
            }
        }

        // Stress-test multi-tab concurrent PDFium open + rotate + render + drop across 3 threads!
        let handles: Vec<_> = (0..3)
            .map(|tid| {
                let p = pdf_path.clone();
                std::thread::spawn(move || {
                    let lib = PdfiumLib::global().expect("global pdfium in worker");
                    let d = lib.open_document(&p).expect("open doc in worker");
                    for step in 0..8u8 {
                        let rot = (step + tid) % 4;
                        let page = (step as usize) % d.page_count();
                        let rgba = d
                            .render_page_rgba(page, 400, 520, rot, PdfColorMode::Normal)
                            .expect("concurrent render");
                        assert_eq!(rgba.len(), 400 * 520 * 4);
                        let _ = d.extract_page_text(page, rot).expect("concurrent text");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("worker thread completed without panic or hang");
        }
    }

    #[test]
    fn sidebar_layout_adapts_for_min_window_and_split_pane() {
        for w in [0.0_f32, 220.0, 280.0, 339.5, f32::NAN] {
            assert_eq!(compute_sidebar_layout(w), SidebarLayoutPlan::AutoCollapsed);
        }
        for w in [340.0_f32, 400.0, 520.0, 720.0, 960.0, 1440.0] {
            let SidebarLayoutPlan::Expanded {
                min_w,
                default_w,
                max_w,
            } = compute_sidebar_layout(w)
            else {
                panic!("Expected expanded sidebar at pane_w={w}");
            };
            assert!(min_w >= SIDEBAR_COMPACT_MIN_W && min_w <= default_w && default_w <= max_w);
            assert!(w - default_w >= SIDEBAR_MIN_MAIN_CANVAS_W - 0.1);
            assert!(w - max_w >= SIDEBAR_MIN_MAIN_CANVAS_W - 0.1);
        }
        assert_eq!(
            select_sidebar_header_style(180.0, 165.0, 104.0),
            SidebarHeaderStyle::WithCounts
        );
        assert_eq!(
            select_sidebar_header_style(140.0, 165.0, 104.0),
            SidebarHeaderStyle::ShortLabels
        );
        assert_eq!(
            select_sidebar_header_style(96.0, 165.0, 104.0),
            SidebarHeaderStyle::IconsOnly
        );
    }

    #[test]
    fn active_page_span_outline_and_row_metrics() {
        assert_eq!(active_page_span(0, PdfPageLayout::SinglePage, 0), None);
        assert_eq!(
            active_page_span(3, PdfPageLayout::SinglePage, 10),
            Some((3, 3))
        );
        assert_eq!(
            active_page_span(3, PdfPageLayout::TwoPageSpread, 5),
            Some((2, 3))
        );
        assert_eq!(
            active_page_span(4, PdfPageLayout::TwoPageSpread, 5),
            Some((4, 4))
        );

        let outline = vec![
            PdfOutlineItem {
                title: "Chapter 1".into(),
                page_index: 1,
                depth: 0,
            },
            PdfOutlineItem {
                title: "1.1 Intro".into(),
                page_index: 1,
                depth: 1,
            },
            PdfOutlineItem {
                title: "1.2 Methods".into(),
                page_index: 3,
                depth: 1,
            },
            PdfOutlineItem {
                title: "Chapter 2".into(),
                page_index: 7,
                depth: 0,
            },
        ];
        assert_eq!(
            resolve_active_outline_index(&outline, 0, PdfPageLayout::SinglePage, 12, None),
            None
        );
        assert_eq!(
            resolve_active_outline_index(&outline, 1, PdfPageLayout::SinglePage, 12, None),
            Some(0)
        );
        assert_eq!(
            resolve_active_outline_index(&outline, 1, PdfPageLayout::SinglePage, 12, Some(1)),
            Some(1)
        );
        assert_eq!(
            resolve_active_outline_index(&outline, 2, PdfPageLayout::SinglePage, 12, None),
            Some(1)
        );
        assert_eq!(
            resolve_active_outline_index(&outline, 5, PdfPageLayout::SinglePage, 12, None),
            Some(2)
        );
        assert_eq!(
            resolve_active_outline_index(&outline, 6, PdfPageLayout::TwoPageSpread, 12, None),
            Some(3)
        );

        assert!(matches!(
            normalize_outline_title("Overview"),
            Cow::Borrowed("Overview")
        ));
        assert_eq!(
            normalize_outline_title(" Line 1\r\n\t Line 2 "),
            "Line 1 Line 2"
        );
        assert_eq!(normalize_outline_title(" \t\n "), "未命名书签");

        for row_w in [88.0_f32, 120.0, 160.0, 260.0] {
            for depth in 0..=6 {
                let m = compute_outline_row_metrics(row_w, depth, 24.0);
                assert!(m.title_max_w >= 16.0);
                assert!(m.title_x + m.title_max_w <= m.page_right_x - 24.0 + 0.1);
            }
        }
    }

    #[test]
    fn sidebar_follow_respects_manual_scroll_and_avoids_jitter() {
        let (row_h, row_stride, total, view_h) =
            (150.0_f32, 150.0 + THUMB_ROW_GAP, 250usize, 460.0_f32);
        // Already visible -> no jump.
        assert_eq!(
            decide_sidebar_follow_offset(
                Some(SidebarFollowKind::Passive),
                Some((1, 1)),
                row_h,
                row_stride,
                total,
                0.0,
                view_h,
                false,
                false,
                false
            ),
            None
        );
        // Detached / hovered / cooldown -> passive follow MUST NOT pull the user back.
        for (det, hov, cd) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert_eq!(
                decide_sidebar_follow_offset(
                    Some(SidebarFollowKind::Passive),
                    Some((80, 80)),
                    row_h,
                    row_stride,
                    total,
                    0.0,
                    view_h,
                    det,
                    hov,
                    cd
                ),
                None
            );
        }
        // Passive scroll past bottom reveals row cleanly; explicit jump centers exact page 201 with zero drift.
        let reveal_y = decide_sidebar_follow_offset(
            Some(SidebarFollowKind::Passive),
            Some((3, 3)),
            row_h,
            row_stride,
            total,
            0.0,
            view_h,
            false,
            false,
            false,
        )
        .unwrap();
        let (p3_top, p3_bot) = row_span_bounds(3, 3, row_h, row_stride);
        assert!(p3_top >= reveal_y && p3_bot <= reveal_y + view_h);

        let jump_y = decide_sidebar_follow_offset(
            Some(SidebarFollowKind::Explicit),
            Some((200, 200)),
            row_h,
            row_stride,
            total,
            0.0,
            view_h,
            true,
            true,
            true,
        )
        .unwrap();
        let (p200_top, p200_bot) = row_span_bounds(200, 200, row_h, row_stride);
        assert!(p200_top >= jump_y && p200_bot <= jump_y + view_h);

        // Tracker: resize does not detach; manual scroll away detaches; scrolling back re-attaches.
        let mut tracker = SidebarScrollTracker::default();
        let t0 = Instant::now();
        tracker.finish_frame(
            Some((0, 0)),
            row_h,
            row_stride,
            0.0,
            view_h,
            false,
            false,
            t0,
        );
        tracker.finish_frame(
            Some((0, 0)),
            130.0,
            136.0,
            240.0,
            view_h,
            false,
            false,
            t0 + Duration::from_millis(20),
        );
        assert!(!tracker.detached, "resize must not detach");
        tracker.finish_frame(
            Some((0, 0)),
            130.0,
            136.0,
            2800.0,
            view_h,
            false,
            false,
            t0 + Duration::from_millis(60),
        );
        assert!(tracker.detached);
        assert_eq!(
            classify_active_row_position(Some((0, 0)), 130.0, 136.0, tracker.offset_y, view_h),
            ActiveRowPosition::Above
        );
        tracker.finish_frame(
            Some((0, 0)),
            130.0,
            136.0,
            10.0,
            view_h,
            false,
            false,
            t0 + Duration::from_millis(120),
        );
        assert!(!tracker.detached);
    }

    #[test]
    fn pdf_sidebar_headless_ui_and_search_close_cleanup() {
        let ctx = Context::default();
        let mut viewer = PdfViewer::new(ctx.clone());
        viewer.page_sizes = vec![(595.0, 842.0); 12];
        viewer.outline = vec![
            PdfOutlineItem {
                title:
                    "1. Very Long Academic Chapter Title That Must Ellipsize Without Hiding Page"
                        .into(),
                page_index: 0,
                depth: 0,
            },
            PdfOutlineItem {
                title: "1.1 Deeply Nested\nSubsection".into(),
                page_index: 4,
                depth: 5,
            },
        ];
        viewer.show_sidebar = true;
        viewer.sidebar_user_toggled = true;

        let mut search = SearchState::default();
        let run_frame =
            |v: &mut PdfViewer, s: &mut SearchState, theme: AppTheme, w: f32, h: f32| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    // The app gives the reader an unpadded pane. The default panel adds
                    // extra margins on both sides, shrinking a 220 pt split before layout.
                    egui::CentralPanel::default()
                        .frame(Frame::NONE)
                        .show(ui, |ui| {
                            v.ui(ui, theme, s, ModifierWheel::default(), &[]);
                        });
                });
                out.textures_delta.clear();
            };

        // 220x360 narrow split: auto-collapses sidebar without mutating user's `show_sidebar`.
        run_frame(&mut viewer, &mut search, AppTheme::Light, 220.0, 360.0);
        assert!(viewer.show_sidebar);
        // Only the 13 pt vertical scrollbar should consume space in a collapsed split.
        assert!((viewer.last_viewport_rect.width() - 207.0).abs() <= 0.5);

        // 520x360 min window across all 3 themes & both tabs + empty outline state.
        for theme in [AppTheme::Light, AppTheme::EyeCare, AppTheme::Dark] {
            theme.apply_egui_visuals(&ctx);
            for tab in [SidebarTab::Thumbnails, SidebarTab::Outline] {
                viewer.sidebar_tab = tab;
                run_frame(&mut viewer, &mut search, theme, 520.0, 360.0);
                assert!(viewer.last_viewport_rect.width() >= SIDEBAR_MIN_MAIN_CANVAS_W - 20.0);
            }
        }
        viewer.outline.clear();
        viewer.sidebar_tab = SidebarTab::Outline;
        run_frame(&mut viewer, &mut search, AppTheme::Dark, 520.0, 360.0);

        // Sidebar click does not yank sidebar scroll; external jump_to_page requests Explicit follow.
        viewer.sidebar_follow = None;
        viewer.jump_to_page_from_sidebar(5, None, &ctx);
        assert_eq!(viewer.current_page, 5);
        assert!(viewer.sidebar_follow.is_none());
        viewer.jump_to_page(10, &ctx);
        assert_eq!(
            viewer.sidebar_follow,
            Some(SidebarFollowRequest {
                page: 9,
                kind: SidebarFollowKind::Explicit
            })
        );

        // Closing search (both with cleared query and with preserved query) clears stale highlights & cancels worker.
        for closed_query in ["", "cell"] {
            viewer.last_search_query = "cell".to_string();
            viewer.search_hits.push(PdfSearchHit {
                page: 0,
                char_start: 0,
                char_end: 4,
            });
            let sid_before = viewer.active_search.load(Ordering::Acquire);
            let mut closed = SearchState {
                open: false,
                query: closed_query.to_string(),
                total_matches: 1,
                current_match: 1,
                searching: true,
                ..Default::default()
            };
            run_frame(&mut viewer, &mut closed, AppTheme::Light, 640.0, 480.0);
            assert!(viewer.last_search_query.is_empty());
            assert!(viewer.search_hits.is_empty());
            assert_eq!(closed.total_matches, 0);
            assert!(!closed.searching);
            assert_ne!(viewer.active_search.load(Ordering::Acquire), sid_before);
        }

        // Re-opening search with same query re-triggers cleanly, and closing before `poll()` also clears immediately.
        let mut reopened = SearchState {
            open: true,
            query: "cell".into(),
            ..Default::default()
        };
        viewer.trigger_search(&mut reopened, &ctx);
        assert_eq!(viewer.last_search_query, "cell");
        assert!(reopened.searching);
        reopened.open = false;
        let _ = viewer.poll(&ctx, 0.016, &mut reopened);
        assert!(viewer.last_search_query.is_empty());
        assert!(viewer.search_hits.is_empty());
        assert!(!reopened.searching);
    }
}
