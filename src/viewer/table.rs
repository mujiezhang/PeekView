// High-speed streaming TSV/CSV viewer for files up to hundreds of thousands of rows.
// Architecture:
// 1. Memory-maps the file via `memmap2` (zero full-file copy).
// 2. Synchronously scans ONLY the first 512 rows (< 5 ms) to render the header and initial screens immediately.
// 3. Continues SIMD `memchr` row-offset indexing on a cancellable background thread while the user scrolls freely.
// 4. Virtualizes both vertically and horizontally: only slices & decodes the ~35 visible rows per frame!
// 5. Supports horizontal scroll, resizable columns, click/drag cell selection, Ctrl+C copy, and streaming Ctrl+F search.

use crate::encoding::DetectedEncoding;
use crate::file_kind::format_bytes;
use crate::theme::AppTheme;
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align2, Color32, Context, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2,
};
use memmap2::Mmap;
use parking_lot::RwLock;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const INITIAL_SYNC_ROWS: usize = 512;
const ROW_HEIGHT: f32 = 24.0;
const HEADER_HEIGHT: f32 = 28.0;
const GUTTER_MIN_W: f32 = 54.0;
const DEFAULT_COL_W: f32 = 136.0;
const MIN_COL_W: f32 = 44.0;
const MAX_AUTO_COL_W: f32 = 340.0;

#[derive(Clone)]
enum RawBacking {
    Mmap(Arc<Mmap>),
    Owned(Arc<Vec<u8>>),
}

impl RawBacking {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            RawBacking::Mmap(m) => m.as_ref(),
            RawBacking::Owned(v) => v.as_slice(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellCoord {
    row: usize, // 0-based data row (excluding header row 0)
    col: usize,
}

#[derive(Clone, Debug)]
struct TableSearchHit {
    row: usize, // 0-based data row
    col: usize,
}

enum SearchMsg {
    Hits {
        search_id: u64,
        hits: Vec<TableSearchHit>,
        done: bool,
    },
}

/// Shared progressive row-offset index populated by the background SIMD scanner.
struct SharedRowIndex {
    /// `offsets[i]` is the starting byte offset of line `i` in `backing` (line 0 = header).
    /// `offsets[i + 1]` (or `total_bytes` for the last row) is the end of line `i`.
    offsets: RwLock<Vec<u64>>,
    indexed_rows: AtomicUsize,
    indexing_done: AtomicBool,
}

/// Parse a single row's bytes into cells (fast tab split for TSV, RFC-4180 quote-aware split for CSV).
fn split_row_cells(line: &str, delimiter: u8) -> Vec<String> {
    let trimmed = line.strip_suffix('\r').unwrap_or(line);
    if delimiter == b'\t' {
        return trimmed.split('\t').map(|s| s.to_owned()).collect();
    }

    // RFC-4180 quote-aware CSV splitter
    let sep = delimiter as char;
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = trimmed.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == sep {
            cells.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    cells.push(cur);
    cells
}

/// Scan the first `max_rows` line-start offsets synchronously in < 5ms for instant first screen.
fn scan_initial_offsets(bytes: &[u8], start_offset: usize, max_rows: usize) -> (Vec<u64>, usize, bool) {
    let mut offsets = Vec::with_capacity(max_rows.min(1024) + 1);
    if start_offset >= bytes.len() {
        return (offsets, bytes.len(), true);
    }
    offsets.push(start_offset as u64);
    let mut pos = start_offset;
    while offsets.len() < max_rows && pos < bytes.len() {
        if let Some(rel) = memchr::memchr(b'\n', &bytes[pos..]) {
            pos = pos + rel + 1;
            if pos < bytes.len() {
                offsets.push(pos as u64);
            } else {
                return (offsets, pos, true);
            }
        } else {
            return (offsets, bytes.len(), true);
        }
    }
    let done = pos >= bytes.len();
    (offsets, pos, done)
}

pub struct TableViewer {
    pub delimiter: u8,
    pub file_size: u64,
    pub encoding: DetectedEncoding,
    pub error: Option<String>,
    pub has_rendered: bool,

    backing: Option<RawBacking>,
    index: Arc<SharedRowIndex>,
    cancel_index: Arc<AtomicBool>,

    headers: Vec<String>,
    col_widths: Vec<f32>,
    resizing_col: Option<(usize, f32, f32)>, // (col_idx, start_x, start_width)
    pub scale: f32, // Zoom scale (Alt+Wheel / Ctrl+=/-) scaling row height, font, and column width!

    // Smooth 2D virtual scroll state
    scroll_y: f32,
    target_scroll_y: f32,
    scroll_x: f32,
    target_scroll_x: f32,
    dragging_hscroll: Option<f32>,
    dragging_vscroll: Option<f32>,
    last_viewport: Rect,

    // Selection state
    sel_anchor: Option<CellCoord>,
    sel_focus: Option<CellCoord>,
    is_dragging_sel: bool,
    selected_cell_preview: String,
    pub row_jump_input: String,

    // Cancellable background search
    search_id: u64,
    search_cancel: Arc<AtomicBool>,
    search_rx: Option<Receiver<SearchMsg>>,
    search_hits: Vec<TableSearchHit>,
    active_hit: usize,
    last_query: String,
    last_case: bool,
}

impl Drop for TableViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl TableViewer {
    pub fn open(path: PathBuf, delimiter: u8, ctx: Option<Context>) -> Self {
        let cancel_index = Arc::new(AtomicBool::new(false));
        let search_cancel = Arc::new(AtomicBool::new(false));
        let empty_index = Arc::new(SharedRowIndex {
            offsets: RwLock::new(Vec::new()),
            indexed_rows: AtomicUsize::new(0),
            indexing_done: AtomicBool::new(true),
        });

        let mut viewer = Self {
            delimiter,
            file_size: 0,
            encoding: DetectedEncoding::detect(&[]),
            error: None,
            has_rendered: false,
            backing: None,
            index: empty_index,
            cancel_index,
            headers: Vec::new(),
            col_widths: Vec::new(),
            resizing_col: None,
            scale: 1.0,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            dragging_hscroll: None,
            dragging_vscroll: None,
            last_viewport: Rect::NOTHING,
            sel_anchor: None,
            sel_focus: None,
            is_dragging_sel: false,
            selected_cell_preview: String::new(),
            row_jump_input: String::new(),
            search_id: 0,
            search_cancel,
            search_rx: None,
            search_hits: Vec::new(),
            active_hit: 0,
            last_query: String::new(),
            last_case: false,
        };

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                viewer.error = Some(format!("无法打开表格文件: {}", e));
                return viewer;
            }
        };
        let file_size = file.metadata().map(|m| m.len()).unwrap_or(0);
        viewer.file_size = file_size;
        if file_size == 0 {
            return viewer;
        }

        let backing = match unsafe { Mmap::map(&file) } {
            Ok(m) => RawBacking::Mmap(Arc::new(m)),
            Err(_) => match std::fs::read(&path) {
                Ok(v) => RawBacking::Owned(Arc::new(v)),
                Err(e) => {
                    viewer.error = Some(format!("读取文件失败: {}", e));
                    return viewer;
                }
            },
        };

        let detected = DetectedEncoding::detect(backing.as_bytes());
        viewer.encoding = detected;

        // If UTF-16 (rare), normalize to UTF-8 owned buffer so SIMD byte line indexing works seamlessly.
        let backing = if detected.is_utf16() {
            let decoded = detected.decode_full(backing.as_bytes()).into_owned();
            viewer.encoding = DetectedEncoding {
                encoding: encoding_rs::UTF_8,
                bom_len: 0,
                label: detected.label,
            };
            RawBacking::Owned(Arc::new(decoded.into_bytes()))
        } else {
            backing
        };

        let start_off = viewer.encoding.bom_len.min(backing.as_bytes().len());
        let (init_offsets, resume_pos, done) =
            scan_initial_offsets(backing.as_bytes(), start_off, INITIAL_SYNC_ROWS);

        // Extract header row (line 0) and estimate crisp initial column widths from first 120 rows.
        if !init_offsets.is_empty() {
            let bytes = backing.as_bytes();
            let line_slice = |row_idx: usize| -> &[u8] {
                let s = init_offsets[row_idx] as usize;
                let e = if row_idx + 1 < init_offsets.len() {
                    (init_offsets[row_idx + 1] as usize).saturating_sub(1)
                } else {
                    memchr::memchr(b'\n', &bytes[s..])
                        .map(|r| s + r)
                        .unwrap_or(bytes.len())
                };
                &bytes[s..e.min(bytes.len())]
            };

            let header_text = viewer.encoding.decode_slice(line_slice(0));
            let headers = split_row_cells(&header_text, delimiter);
            let mut max_chars: Vec<usize> = headers
                .iter()
                .map(|h| display_char_units(h).max(4))
                .collect();

            let sample_rows = init_offsets.len().min(120);
            for r in 1..sample_rows {
                let row_text = viewer.encoding.decode_slice(line_slice(r));
                let cells = split_row_cells(&row_text, delimiter);
                if cells.len() > max_chars.len() {
                    max_chars.resize(cells.len(), 6);
                }
                for (ci, cell) in cells.iter().enumerate() {
                    let u = display_char_units(cell);
                    if u > max_chars[ci] {
                        max_chars[ci] = u;
                    }
                }
            }

            let mut final_headers = headers;
            while final_headers.len() < max_chars.len() {
                final_headers.push(format!("Col {}", final_headers.len() + 1));
            }
            viewer.col_widths = max_chars
                .iter()
                .map(|&u| ((u as f32) * 8.2 + 24.0).clamp(64.0, MAX_AUTO_COL_W))
                .collect();
            viewer.headers = final_headers;
        }

        let init_count = init_offsets.len();
        let shared_index = Arc::new(SharedRowIndex {
            offsets: RwLock::new(init_offsets),
            indexed_rows: AtomicUsize::new(init_count),
            indexing_done: AtomicBool::new(done),
        });

        viewer.backing = Some(backing.clone());
        viewer.index = Arc::clone(&shared_index);

        // Phase 2: Cancellable SIMD background indexing of the remaining file!
        if !done {
            let cancel = Arc::clone(&viewer.cancel_index);
            let idx_arc = Arc::clone(&shared_index);
            let bg_backing = backing;
            std::thread::Builder::new()
                .name("peekview-tsv-index".to_string())
                .spawn(move || {
                    let bytes = bg_backing.as_bytes();
                    let mut pos = resume_pos;
                    let mut batch: Vec<u64> = Vec::with_capacity(65536);
                    let mut last_flush = Instant::now();

                    // Scan in 4 MiB chunks with SIMD memchr_iter for max throughput.
                    const CHUNK: usize = 4 * 1024 * 1024;
                    while pos < bytes.len() {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let end = (pos + CHUNK).min(bytes.len());
                        for rel in memchr::memchr_iter(b'\n', &bytes[pos..end]) {
                            let next_start = pos + rel + 1;
                            if next_start < bytes.len() {
                                batch.push(next_start as u64);
                            }
                        }
                        pos = end;

                        if batch.len() >= 50_000
                            || (last_flush.elapsed() >= Duration::from_millis(45) && !batch.is_empty())
                        {
                            {
                                let mut guard = idx_arc.offsets.write();
                                guard.extend_from_slice(&batch);
                                idx_arc.indexed_rows.store(guard.len(), Ordering::Release);
                            }
                            batch.clear();
                            last_flush = Instant::now();
                            if let Some(c) = &ctx {
                                c.request_repaint();
                            }
                        }
                    }

                    if !cancel.load(Ordering::Relaxed) {
                        if !batch.is_empty() {
                            let mut guard = idx_arc.offsets.write();
                            guard.extend_from_slice(&batch);
                            idx_arc.indexed_rows.store(guard.len(), Ordering::Release);
                        }
                        idx_arc.indexing_done.store(true, Ordering::Release);
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                })
                .ok();
        }

        viewer
    }

    pub fn cancel_background(&mut self) {
        self.cancel_index.store(true, Ordering::Release);
        self.search_cancel.store(true, Ordering::Release);
    }

    pub fn total_data_rows(&self) -> usize {
        self.index.indexed_rows.load(Ordering::Acquire).saturating_sub(1)
    }

    pub fn is_indexing(&self) -> bool {
        !self.index.indexing_done.load(Ordering::Acquire)
    }

    pub fn col_count(&self) -> usize {
        self.headers.len().max(self.col_widths.len())
    }

    /// Decode a single data row (`data_row_idx = 0` corresponds to physical line 1, right below header).
    fn read_data_row(&self, data_row_idx: usize) -> Vec<String> {
        let Some(backing) = &self.backing else {
            return Vec::new();
        };
        let bytes = backing.as_bytes();
        let line_idx = data_row_idx + 1;
        let (start, end) = {
            let guard = self.index.offsets.read();
            if line_idx >= guard.len() {
                return Vec::new();
            }
            let s = guard[line_idx] as usize;
            let e = if line_idx + 1 < guard.len() {
                (guard[line_idx + 1] as usize).saturating_sub(1)
            } else {
                memchr::memchr(b'\n', &bytes[s..])
                    .map(|r| s + r)
                    .unwrap_or(bytes.len())
            };
            (s, e.min(bytes.len()))
        };
        if start >= end {
            return Vec::new();
        }
        let cow = self.encoding.decode_slice(&bytes[start..end]);
        split_row_cells(&cow, self.delimiter)
    }

    pub fn auto_fit_visible_columns(&mut self) {
        let cols = self.col_count();
        if cols == 0 {
            return;
        }
        let mut widths: Vec<f32> = self
            .headers
            .iter()
            .map(|h| (display_char_units(h) as f32 * 8.2 + 28.0).clamp(64.0, MAX_AUTO_COL_W))
            .collect();
        widths.resize(cols, DEFAULT_COL_W);

        let first_row = (self.scroll_y / ROW_HEIGHT).floor().max(0.0) as usize;
        let end_row = (first_row + 80).min(self.total_data_rows());
        for r in first_row..end_row {
            let cells = self.read_data_row(r);
            for (ci, cell) in cells.iter().enumerate().take(cols) {
                let w = (display_char_units(cell) as f32 * 8.2 + 24.0).clamp(64.0, MAX_AUTO_COL_W);
                if w > widths[ci] {
                    widths[ci] = w;
                }
            }
        }
        self.col_widths = widths;
    }

    pub fn selected_text(&self) -> Option<String> {
        self.format_selected_text(false)
    }

    /// Copy selected cell(s) with their column headers prepended (`Ctrl+Shift+C`),
    /// ready to paste cleanly into Excel / RStudio / Origin.
    pub fn selected_text_with_headers(&self) -> Option<String> {
        self.format_selected_text(true)
    }

    fn format_selected_text(&self, include_headers: bool) -> Option<String> {
        let a = self.sel_anchor?;
        let b = self.sel_focus.unwrap_or(a);
        let r0 = a.row.min(b.row);
        let r1 = a.row.max(b.row);
        let c0 = a.col.min(b.col);
        let c1 = a.col.max(b.col);

        let r1 = r1.min(r0 + 50_000);
        let mut out = String::new();
        if include_headers {
            for c in c0..=c1 {
                if c > c0 {
                    out.push('\t');
                }
                if let Some(h) = self.headers.get(c) {
                    out.push_str(h);
                }
            }
            out.push('\n');
        }
        for r in r0..=r1 {
            if r > r0 {
                out.push('\n');
            }
            let cells = self.read_data_row(r);
            for c in c0..=c1 {
                if c > c0 {
                    out.push('\t');
                }
                if let Some(val) = cells.get(c) {
                    out.push_str(val);
                }
            }
        }
        Some(out)
    }

    pub fn jump_to_row(&mut self, row_1based: usize, ctx: &Context) {
        let total = self.total_data_rows();
        if total == 0 {
            return;
        }
        let target = row_1based.saturating_sub(1).min(total - 1);
        let col = self.sel_anchor.map(|c| c.col).unwrap_or(0);
        self.focus_cell(target, col, ctx);
    }

    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_focus = None;
        self.selected_cell_preview.clear();
    }

    pub fn zoom_scale(&mut self, delta: f32) {
        self.scale = (self.scale + delta).clamp(0.7, 2.2);
    }

    pub fn reset_scale(&mut self) {
        self.scale = 1.0;
    }

    #[inline]
    fn row_h(&self) -> f32 {
        (ROW_HEIGHT * self.scale).round().max(18.0)
    }

    #[inline]
    fn header_h(&self) -> f32 {
        (HEADER_HEIGHT * self.scale).round().max(22.0)
    }

    pub fn scroll_by_delta(&mut self, dy: f32, ctx: &Context) {
        let max_y = self.max_scroll_y();
        self.target_scroll_y = (self.target_scroll_y + dy).clamp(0.0, max_y);
        ctx.request_repaint();
    }

    fn max_scroll_y(&self) -> f32 {
        let content_h = self.total_data_rows() as f32 * self.row_h();
        let vis_h = (self.last_viewport.height() - self.header_h() - 16.0).max(20.0);
        (content_h - vis_h).max(0.0)
    }

    fn total_cols_width(&self) -> f32 {
        self.col_widths.iter().sum::<f32>() * self.scale
    }

    fn gutter_width(&self) -> f32 {
        let digits = self.total_data_rows().max(1).to_string().len();
        ((digits as f32 * 8.5 + 22.0) * self.scale).max(GUTTER_MIN_W)
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, ctx: &Context) {
        if search.query == self.last_query && search.case_sensitive == self.last_case {
            return;
        }
        self.last_query = search.query.clone();
        self.last_case = search.case_sensitive;
        self.search_cancel.store(true, Ordering::Release);
        self.search_hits.clear();
        self.active_hit = 0;

        if search.query.is_empty() || self.backing.is_none() {
            search.reset_results();
            self.search_rx = None;
            return;
        }

        self.search_id = self.search_id.wrapping_add(1);
        let sid = self.search_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Arc::clone(&cancel);
        let (tx, rx): (Sender<SearchMsg>, Receiver<SearchMsg>) = unbounded();
        self.search_rx = Some(rx);

        search.total_matches = 0;
        search.current_match = 0;
        search.searching = true;

        let backing = self.backing.clone().unwrap();
        let encoding = self.encoding;
        let delimiter = self.delimiter;
        let query = if search.case_sensitive {
            search.query.clone()
        } else {
            search.query.to_lowercase()
        };
        let case_sensitive = search.case_sensitive;
        let ctx_w = ctx.clone();

        std::thread::Builder::new()
            .name("peekview-tsv-search".to_string())
            .spawn(move || {
                let bytes = backing.as_bytes();
                let mut pos = encoding.bom_len.min(bytes.len());
                // Skip header line 0.
                if let Some(nl) = memchr::memchr(b'\n', &bytes[pos..]) {
                    pos = pos + nl + 1;
                } else {
                    let _ = tx.send(SearchMsg::Hits {
                        search_id: sid,
                        hits: Vec::new(),
                        done: true,
                    });
                    ctx_w.request_repaint();
                    return;
                }

                let mut data_row = 0usize;
                let mut batch = Vec::new();
                let mut total_sent = 0usize;
                let mut last_flush = Instant::now();
                const MAX_HITS: usize = 20_000;

                while pos < bytes.len() && total_sent < MAX_HITS {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let line_end = memchr::memchr(b'\n', &bytes[pos..])
                        .map(|r| pos + r)
                        .unwrap_or(bytes.len());
                    let raw_line = &bytes[pos..line_end];

                    // Fast prefilter for UTF-8 case-sensitive or ASCII lowercase query before splitting cells.
                    let decoded = encoding.decode_slice(raw_line);
                    let row_matches = if case_sensitive {
                        decoded.contains(&query)
                    } else {
                        decoded.to_lowercase().contains(&query)
                    };
                    if row_matches {
                        let cells = split_row_cells(&decoded, delimiter);
                        for (ci, cell) in cells.iter().enumerate() {
                            let hit = if case_sensitive {
                                cell.contains(&query)
                            } else {
                                cell.to_lowercase().contains(&query)
                            };
                            if hit {
                                batch.push(TableSearchHit {
                                    row: data_row,
                                    col: ci,
                                });
                                total_sent += 1;
                                if total_sent >= MAX_HITS {
                                    break;
                                }
                            }
                        }
                    }

                    pos = (line_end + 1).min(bytes.len());
                    data_row += 1;

                    if !batch.is_empty() && last_flush.elapsed() >= Duration::from_millis(50) {
                        let _ = tx.send(SearchMsg::Hits {
                            search_id: sid,
                            hits: std::mem::take(&mut batch),
                            done: false,
                        });
                        ctx_w.request_repaint();
                        last_flush = Instant::now();
                    }
                }

                if !cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(SearchMsg::Hits {
                        search_id: sid,
                        hits: batch,
                        done: true,
                    });
                    ctx_w.request_repaint();
                }
            })
            .ok();
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
        if self.search_hits.is_empty() {
            return;
        }
        let len = self.search_hits.len() as isize;
        self.active_hit = (self.active_hit as isize + delta).rem_euclid(len) as usize;
        search.current_match = self.active_hit + 1;
        let hit = self.search_hits[self.active_hit].clone();
        self.focus_cell(hit.row, hit.col, ctx);
    }

    fn focus_cell(&mut self, row: usize, col: usize, ctx: &Context) {
        let coord = CellCoord { row, col };
        self.sel_anchor = Some(coord);
        self.sel_focus = Some(coord);
        let cells = self.read_data_row(row);
        self.selected_cell_preview = cells.get(col).cloned().unwrap_or_default();

        let row_h = self.row_h();
        let vis_h = (self.last_viewport.height() - self.header_h() - 20.0).max(40.0);
        let target_y = (row as f32 * row_h - vis_h * 0.35).clamp(0.0, self.max_scroll_y());
        self.target_scroll_y = target_y;

        // Scroll horizontally so target column is visible.
        let col_x: f32 = self.col_widths.iter().take(col).sum::<f32>() * self.scale;
        let col_w = self.col_widths.get(col).copied().unwrap_or(DEFAULT_COL_W) * self.scale;
        let vis_w = (self.last_viewport.width() - self.gutter_width() - 16.0).max(100.0);
        if col_x < self.target_scroll_x {
            self.target_scroll_x = col_x;
        } else if col_x + col_w > self.target_scroll_x + vis_w {
            self.target_scroll_x = (col_x + col_w - vis_w + 24.0).max(0.0);
        }
        ctx.request_repaint();
    }

    pub fn status_text(&self) -> String {
        let rows = self.total_data_rows();
        let cols = self.col_count();
        let indexing = if self.is_indexing() {
            " (后台索引中...)"
        } else {
            ""
        };
        let sel = match (self.sel_anchor, self.sel_focus) {
            (Some(a), Some(b)) if a != b => {
                let dr = a.row.abs_diff(b.row) + 1;
                let dc = a.col.abs_diff(b.col) + 1;
                format!(" · 选区 {}×{}", dr, dc)
            }
            (Some(a), _) => format!(" · R{}:C{}", a.row + 1, a.col + 1),
            _ => String::new(),
        };
        let scale_txt = if (self.scale - 1.0).abs() > 0.02 {
            format!(" · 缩放 {:.0}%", self.scale * 100.0)
        } else {
            String::new()
        };
        format!(
            "{} 行{} × {} 列 · {} · {}{}{}",
            format_count(rows),
            indexing,
            cols,
            self.encoding.label,
            format_bytes(self.file_size),
            scale_txt,
            sel
        )
    }

    pub fn poll(&mut self, ctx: &Context, dt: f32, search: &mut SearchState) -> bool {
        let mut animating = false;

        if let Some(rx) = &self.search_rx {
            let mut jump_first = None;
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    SearchMsg::Hits {
                        search_id,
                        hits,
                        done,
                    } => {
                        if search_id == self.search_id {
                            let was_empty = self.search_hits.is_empty();
                            self.search_hits.extend(hits);
                            search.total_matches = self.search_hits.len();
                            search.searching = !done;
                            if was_empty && !self.search_hits.is_empty() {
                                self.active_hit = 0;
                                search.current_match = 1;
                                jump_first = Some(self.search_hits[0].clone());
                            }
                        }
                    }
                }
            }
            if let Some(hit) = jump_first {
                self.focus_cell(hit.row, hit.col, ctx);
            }
        }

        // Smooth 120 FPS exponential scroll damping.
        let alpha = 1.0 - (-28.0 * dt).exp();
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
        if animating || self.is_indexing() {
            ctx.request_repaint();
        }
        animating
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        search: &mut SearchState,
        wheel: ModifierWheel,
    ) -> bool {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();
        if search.open || !self.last_query.is_empty() {
            self.trigger_search(search, &ctx);
        }

        if let Some(err) = &self.error {
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return false;
        }

        // Optional compact single-line full cell preview strip when a cell is selected.
        if !self.selected_cell_preview.is_empty() {
            egui::Frame::NONE
                .fill(pal.header_bg)
                .inner_margin(egui::Margin::symmetric(10, 4))
                .stroke(Stroke::new(1.0, pal.border))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(a) = self.sel_anchor {
                            let col_name = self
                                .headers
                                .get(a.col)
                                .map(|s| s.as_str())
                                .unwrap_or("");
                            ui.label(
                                egui::RichText::new(format!("第 {} 行 · {}:", a.row + 1, col_name))
                                    .size(12.0)
                                    .strong()
                                    .color(pal.accent),
                            );
                        }
                        let one_line = self.selected_cell_preview.replace('\n', " ↵ ");
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(one_line)
                                    .font(FontId::monospace(12.5))
                                    .color(pal.text),
                            )
                            .truncate(),
                        );
                    });
                });
        }

        let rect = ui.available_rect_before_wrap();
        self.last_viewport = rect;
        let sb_size = 12.0;
        let row_h = self.row_h();
        let header_h = self.header_h();
        let scale = self.scale;

        let data_view_rect = Rect::from_min_max(
            Pos2::new(rect.min.x, rect.min.y + header_h),
            Pos2::new(rect.max.x - sb_size, rect.max.y - sb_size),
        );
        let gutter_w = self.gutter_width();
        let cells_rect = Rect::from_min_max(
            Pos2::new(rect.min.x + gutter_w, data_view_rect.min.y),
            data_view_rect.max,
        );

        let total_rows = self.total_data_rows();
        let total_h = total_rows as f32 * row_h;
        let max_y = (total_h - cells_rect.height()).max(0.0);
        let total_w = self.total_cols_width();
        let max_x = (total_w - cells_rect.width()).max(0.0);

        let vtrack = Rect::from_min_max(
            Pos2::new(rect.max.x - sb_size, cells_rect.min.y),
            Pos2::new(rect.max.x, cells_rect.max.y),
        );
        let htrack = Rect::from_min_max(
            Pos2::new(cells_rect.min.x, rect.max.y - sb_size),
            Pos2::new(cells_rect.max.x, rect.max.y),
        );

        let response = ui.allocate_rect(cells_rect, Sense::click_and_drag());
        if max_y > 1.0 {
            let _ = ui.allocate_rect(vtrack, Sense::hover());
        }
        if max_x > 1.0 {
            let _ = ui.allocate_rect(htrack, Sense::hover());
        }
        let mut animating = false;

        let (hover_pos, interact_pos, primary_pressed, primary_down) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
            )
        });
        let mut hovering_vscroll = false;
        let mut hovering_hscroll = false;

        if max_y > 1.0 && vtrack.height() > 24.0 {
            let pad = 2.0;
            let usable_h = (vtrack.height() - pad * 2.0).max(1.0);
            let thumb_h = ((cells_rect.height() / total_h.max(1.0)) * usable_h)
                .clamp(28.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let thumb_y = vtrack.min.y + pad + (self.scroll_y / max_y).clamp(0.0, 1.0) * travel;
            let vthumb = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new((sb_size - 4.0).max(4.0), thumb_h),
            );
            if self.dragging_vscroll.is_none()
                && self.dragging_hscroll.is_none()
                && self.resizing_col.is_none()
            {
                if let Some(p) = hover_pos {
                    if vtrack.contains(p) {
                        hovering_vscroll = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if primary_pressed {
                            if vthumb.contains(p) {
                                self.dragging_vscroll = Some(p.y - thumb_y);
                            } else {
                                let grab = thumb_h * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.y - grab - (vtrack.min.y + pad)) / travel).clamp(0.0, 1.0)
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
                hovering_vscroll = true;
                ui.set_cursor_icon(CursorIcon::Grabbing);
                if primary_down {
                    if let Some(p) = interact_pos {
                        let f = if travel > 0.5 {
                            ((p.y - grab - (vtrack.min.y + pad)) / travel).clamp(0.0, 1.0)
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
        } else {
            self.dragging_vscroll = None;
        }

        if max_x > 1.0 && htrack.width() > 36.0 {
            let pad = 2.0;
            let usable_w = (htrack.width() - pad * 2.0).max(1.0);
            let thumb_w = ((cells_rect.width() / total_w.max(1.0)) * usable_w)
                .clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let thumb_x = htrack.min.x + pad + (self.scroll_x / max_x).clamp(0.0, 1.0) * travel;
            let hthumb = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, (sb_size - 4.0).max(4.0)),
            );
            if self.dragging_hscroll.is_none()
                && self.dragging_vscroll.is_none()
                && self.resizing_col.is_none()
            {
                if let Some(p) = hover_pos {
                    if htrack.contains(p) {
                        hovering_hscroll = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if primary_pressed {
                            if hthumb.contains(p) {
                                self.dragging_hscroll = Some(p.x - thumb_x);
                            } else {
                                let grab = thumb_w * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.x - grab - (htrack.min.x + pad)) / travel).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                self.scroll_x = f * max_x;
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
                hovering_hscroll = true;
                ui.set_cursor_icon(CursorIcon::Grabbing);
                if primary_down {
                    if let Some(p) = interact_pos {
                        let f = if travel > 0.5 {
                            ((p.x - grab - (htrack.min.x + pad)) / travel).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        self.scroll_x = f * max_x;
                        self.target_scroll_x = self.scroll_x;
                        animating = true;
                        ctx.request_repaint();
                    }
                } else {
                    self.dragging_hscroll = None;
                }
            }
        } else {
            self.dragging_hscroll = None;
        }

        let scrollbar_busy = self.dragging_hscroll.is_some()
            || self.dragging_vscroll.is_some()
            || hovering_hscroll
            || hovering_vscroll;

        // Unified wheel controls: Alt=Zoom, Ctrl=Left/Right, Shift/Plain=Up/Down.
        if ui.rect_contains_pointer(rect) {
            if wheel.zoom_delta.abs() > 0.1 {
                self.zoom_scale(wheel.zoom_delta * 0.0022);
                animating = true;
                ctx.request_repaint();
            }
            if wheel.horiz_delta.abs() > 0.1 {
                self.target_scroll_x =
                    (self.target_scroll_x - wheel.horiz_delta * 1.45).clamp(0.0, max_x);
                animating = true;
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                self.target_scroll_y =
                    (self.target_scroll_y - wheel.vert_delta * 1.45).clamp(0.0, max_y);
                animating = true;
                ctx.request_repaint();
            }
            let delta = ui.input(|i| i.smooth_scroll_delta);
            if delta != Vec2::ZERO
                && wheel.zoom_delta.abs() <= 0.1
                && wheel.horiz_delta.abs() <= 0.1
                && wheel.vert_delta.abs() <= 0.1
            {
                self.target_scroll_y = (self.target_scroll_y - delta.y * 1.35).clamp(0.0, max_y);
                self.target_scroll_x = (self.target_scroll_x - delta.x * 1.35).clamp(0.0, max_x);
                animating = true;
                ctx.request_repaint();
            }
        }

        self.scroll_y = self.scroll_y.clamp(0.0, max_y);
        self.target_scroll_y = self.target_scroll_y.clamp(0.0, max_y);
        self.scroll_x = self.scroll_x.clamp(0.0, max_x);
        self.target_scroll_x = self.target_scroll_x.clamp(0.0, max_x);

        let mut col_x_starts = Vec::with_capacity(self.col_widths.len() + 1);
        let mut acc_x = 0.0_f32;
        col_x_starts.push(0.0);
        for &w in &self.col_widths {
            acc_x += w * scale;
            col_x_starts.push(acc_x);
        }

        // Column header resize interaction.
        let header_rect = Rect::from_min_max(
            Pos2::new(rect.min.x + gutter_w, rect.min.y),
            Pos2::new(rect.max.x - sb_size, rect.min.y + header_h),
        );
        if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
            if header_rect.contains(pos) && self.resizing_col.is_none() {
                for ci in 0..self.col_widths.len() {
                    let edge_x = cells_rect.min.x + col_x_starts[ci + 1] - self.scroll_x;
                    if (pos.x - edge_x).abs() <= 5.0 {
                        ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
                        if ui.input(|i| i.pointer.primary_pressed()) {
                            self.resizing_col = Some((ci, pos.x, self.col_widths[ci]));
                        }
                        break;
                    }
                }
            }
        }
        if let Some((ci, start_x, start_w)) = self.resizing_col {
            ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
            if ui.input(|i| i.pointer.primary_down()) {
                if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                    self.col_widths[ci] =
                        (start_w + (pos.x - start_x) / scale).clamp(MIN_COL_W, 900.0);
                    ctx.request_repaint();
                }
            } else {
                self.resizing_col = None;
            }
        }

        // Cell selection (click, Shift+click, drag rectangular selection).
        if self.resizing_col.is_none() && !scrollbar_busy {
            let coord_at = |p: Pos2| -> Option<CellCoord> {
                if !cells_rect.contains(p) || total_rows == 0 || self.col_widths.is_empty() {
                    return None;
                }
                let row = ((p.y - cells_rect.min.y + self.scroll_y) / row_h).floor() as isize;
                if row < 0 || (row as usize) >= total_rows {
                    return None;
                }
                let rx = p.x - cells_rect.min.x + self.scroll_x;
                let col = match col_x_starts.binary_search_by(|v| v.total_cmp(&rx)) {
                    Ok(i) => i.min(self.col_widths.len().saturating_sub(1)),
                    Err(i) => i.saturating_sub(1).min(self.col_widths.len().saturating_sub(1)),
                };
                Some(CellCoord {
                    row: row as usize,
                    col,
                })
            };

            if response.drag_started_by(egui::PointerButton::Primary) {
                if let Some(p) = response.interact_pointer_pos() {
                    if let Some(c) = coord_at(p) {
                        if ui.input(|i| i.modifiers.shift) && self.sel_anchor.is_some() {
                            self.sel_focus = Some(c);
                        } else {
                            self.sel_anchor = Some(c);
                            self.sel_focus = Some(c);
                        }
                        self.is_dragging_sel = true;
                        let cells = self.read_data_row(c.row);
                        self.selected_cell_preview = cells.get(c.col).cloned().unwrap_or_default();
                    }
                }
            } else if self.is_dragging_sel && response.dragged_by(egui::PointerButton::Primary) {
                if let Some(p) = response.interact_pointer_pos() {
                    let clamped = Pos2::new(
                        p.x.clamp(cells_rect.min.x + 1.0, cells_rect.max.x - 1.0),
                        p.y.clamp(cells_rect.min.y + 1.0, cells_rect.max.y - 1.0),
                    );
                    if let Some(c) = coord_at(clamped) {
                        self.sel_focus = Some(c);
                    }
                }
            } else if response.drag_stopped() {
                self.is_dragging_sel = false;
            } else if response.clicked() {
                if let Some(p) = response.interact_pointer_pos() {
                    if let Some(c) = coord_at(p) {
                        if ui.input(|i| i.modifiers.shift) && self.sel_anchor.is_some() {
                            self.sel_focus = Some(c);
                        } else {
                            self.sel_anchor = Some(c);
                            self.sel_focus = Some(c);
                        }
                        let cells = self.read_data_row(c.row);
                        self.selected_cell_preview = cells.get(c.col).cloned().unwrap_or_default();
                    }
                }
            }
        }

        // Unified palette across Light / EyeCare / Dark!
        let bg_even = pal.surface_even;
        let bg_odd = pal.surface_odd;
        let header_bg = pal.header_bg;
        let gutter_bg = pal.sidebar_bg;
        let grid_col = pal.border;
        let text_col = pal.text;
        let muted_col = pal.muted;
        let sel_bg = pal.selection_bg;
        let sel_stroke = pal.accent;

        let hit_bg = Color32::from_rgba_unmultiplied(250, 204, 21, 90);
        let active_hit_bg = Color32::from_rgba_unmultiplied(249, 115, 22, 135);
        let font_cell = FontId::monospace((12.5 * scale).clamp(9.0, 28.0));
        let font_header = FontId::proportional((12.5 * scale).clamp(9.5, 28.0));

        let first_row = (self.scroll_y / row_h).floor().max(0.0) as usize;
        let vis_rows_count = (cells_rect.height() / row_h).ceil() as usize + 2;
        let end_row = (first_row + vis_rows_count).min(total_rows);

        let vis_x0 = self.scroll_x;
        let vis_x1 = self.scroll_x + cells_rect.width();
        let mut vis_cols: Vec<usize> = Vec::new();
        for ci in 0..self.col_widths.len() {
            if col_x_starts[ci + 1] >= vis_x0 && col_x_starts[ci] <= vis_x1 {
                vis_cols.push(ci);
            }
        }

        let sel_bounds = self.sel_anchor.map(|a| {
            let b = self.sel_focus.unwrap_or(a);
            (a.row.min(b.row), a.row.max(b.row), a.col.min(b.col), a.col.max(b.col))
        });

        let cell_painter = ui.painter_at(cells_rect);
        cell_painter.rect_filled(cells_rect, 0.0, bg_even);

        for r in first_row..end_row {
            let y0 = cells_rect.min.y + r as f32 * row_h - self.scroll_y;
            let row_rect = Rect::from_min_size(
                Pos2::new(cells_rect.min.x, y0),
                Vec2::new(cells_rect.width(), row_h),
            );
            if r % 2 == 1 {
                cell_painter.rect_filled(row_rect, 0.0, bg_odd);
            }

            let cells = self.read_data_row(r);
            for &ci in &vis_cols {
                let x0 = cells_rect.min.x + col_x_starts[ci] - self.scroll_x;
                let cw = self.col_widths[ci] * scale;
                let cr = Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(cw, row_h));

                if !self.search_hits.is_empty() {
                    let pos = self
                        .search_hits
                        .partition_point(|h| (h.row, h.col) < (r, ci));
                    if let Some(h) = self.search_hits.get(pos) {
                        if h.row == r && h.col == ci {
                            let bg = if pos == self.active_hit {
                                active_hit_bg
                            } else {
                                hit_bg
                            };
                            cell_painter.rect_filled(cr, 0.0, bg);
                        }
                    }
                }

                if let Some((sr0, sr1, sc0, sc1)) = sel_bounds {
                    if r >= sr0 && r <= sr1 && ci >= sc0 && ci <= sc1 {
                        cell_painter.rect_filled(cr, 0.0, sel_bg);
                        if r == sr0 && r == sr1 && ci == sc0 && ci == sc1 {
                            cell_painter.rect_stroke(
                                cr.shrink(0.5),
                                0.0,
                                Stroke::new(1.5, sel_stroke),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                }

                if let Some(val) = cells.get(ci) {
                    if !val.is_empty() {
                        let clipped = ui.painter_at(cr.intersect(cells_rect));
                        clipped.text(
                            Pos2::new(cr.min.x + 8.0, cr.center().y),
                            Align2::LEFT_CENTER,
                            val,
                            font_cell.clone(),
                            text_col,
                        );
                    }
                }
            }

            cell_painter.hline(
                cells_rect.min.x..=cells_rect.max.x,
                y0 + row_h,
                Stroke::new(1.0, grid_col),
            );
        }

        for &ci in &vis_cols {
            let x1 = cells_rect.min.x + col_x_starts[ci + 1] - self.scroll_x;
            cell_painter.vline(x1, cells_rect.min.y..=cells_rect.max.y, Stroke::new(1.0, grid_col));
        }

        let gutter_rect = Rect::from_min_max(
            Pos2::new(rect.min.x, data_view_rect.min.y),
            Pos2::new(rect.min.x + gutter_w, data_view_rect.max.y),
        );
        let gp = ui.painter_at(gutter_rect);
        gp.rect_filled(gutter_rect, 0.0, gutter_bg);
        for r in first_row..end_row {
            let y0 = gutter_rect.min.y + r as f32 * row_h - self.scroll_y;
            gp.text(
                Pos2::new(gutter_rect.max.x - 8.0, y0 + row_h * 0.5),
                Align2::RIGHT_CENTER,
                (r + 1).to_string(),
                FontId::monospace((11.5 * scale).clamp(8.5, 24.0)),
                muted_col,
            );
            gp.hline(
                gutter_rect.min.x..=gutter_rect.max.x,
                y0 + row_h,
                Stroke::new(1.0, grid_col),
            );
        }
        gp.vline(
            gutter_rect.max.x - 0.5,
            gutter_rect.min.y..=gutter_rect.max.y,
            Stroke::new(1.0, grid_col),
        );

        let corner_rect = Rect::from_min_size(rect.min, Vec2::new(gutter_w, header_h));
        let full_painter = ui.painter_at(rect);
        full_painter.rect_filled(corner_rect, 0.0, header_bg);
        full_painter.text(
            corner_rect.center(),
            Align2::CENTER_CENTER,
            "#",
            font_header.clone(),
            muted_col,
        );
        full_painter.rect_stroke(
            corner_rect,
            0.0,
            Stroke::new(1.0, grid_col),
            egui::StrokeKind::Inside,
        );

        let hp = ui.painter_at(header_rect);
        hp.rect_filled(header_rect, 0.0, header_bg);
        for &ci in &vis_cols {
            let x0 = cells_rect.min.x + col_x_starts[ci] - self.scroll_x;
            let cw = self.col_widths[ci] * scale;
            let hr = Rect::from_min_size(Pos2::new(x0, header_rect.min.y), Vec2::new(cw, header_h));
            if let Some(name) = self.headers.get(ci) {
                let hc = ui.painter_at(hr.intersect(header_rect));
                hc.text(
                    Pos2::new(hr.min.x + 8.0, hr.center().y),
                    Align2::LEFT_CENTER,
                    name,
                    font_header.clone(),
                    text_col,
                );
            }
            hp.vline(
                hr.max.x,
                header_rect.min.y..=header_rect.max.y,
                Stroke::new(1.0, grid_col),
            );
        }
        hp.hline(
            header_rect.min.x..=header_rect.max.x,
            header_rect.max.y - 0.5,
            Stroke::new(1.0, grid_col),
        );

        let base_thumb_col = if theme.is_dark() {
            Color32::from_rgba_unmultiplied(156, 166, 182, 175)
        } else {
            Color32::from_rgba_unmultiplied(105, 100, 92, 175)
        };
        if max_y > 1.0 {
            full_painter.rect_filled(vtrack, 0.0, gutter_bg);
            full_painter.vline(
                vtrack.min.x + 0.5,
                vtrack.min.y..=vtrack.max.y,
                Stroke::new(1.0, grid_col),
            );
            let pad = 2.0;
            let usable_h = (vtrack.height() - pad * 2.0).max(1.0);
            let thumb_h = ((cells_rect.height() / total_h.max(1.0)) * usable_h)
                .clamp(28.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let frac = (self.scroll_y / max_y).clamp(0.0, 1.0);
            let thumb_y = vtrack.min.y + pad + frac * travel;
            let vthumb = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new(sb_size - 4.0, thumb_h),
            );
            let vcol = if self.dragging_vscroll.is_some() {
                pal.accent
            } else if hovering_vscroll {
                pal.muted
            } else {
                base_thumb_col
            };
            full_painter.rect_filled(vthumb, 4.0, vcol);
        }

        if max_x > 1.0 {
            full_painter.rect_filled(htrack, 0.0, gutter_bg);
            full_painter.hline(
                htrack.min.x..=htrack.max.x,
                htrack.min.y + 0.5,
                Stroke::new(1.0, grid_col),
            );
            let pad = 2.0;
            let usable_w = (htrack.width() - pad * 2.0).max(1.0);
            let thumb_w = ((cells_rect.width() / total_w.max(1.0)) * usable_w)
                .clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let frac = (self.scroll_x / max_x).clamp(0.0, 1.0);
            let thumb_x = htrack.min.x + pad + frac * travel;
            let hthumb = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, sb_size - 4.0),
            );
            let hcol = if self.dragging_hscroll.is_some() {
                pal.accent
            } else if hovering_hscroll {
                pal.muted
            } else {
                base_thumb_col
            };
            full_painter.rect_filled(hthumb, 4.0, hcol);
        }

        self.has_rendered = true;
        animating
    }
}

fn display_char_units(s: &str) -> usize {
    let mut n = 0usize;
    for ch in s.chars().take(60) {
        n += if ch.is_ascii() { 1 } else { 2 };
    }
    n
}

fn format_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_tsv_and_quoted_csv() {
        assert_eq!(
            split_row_cells("gene\tlog2FC\tpadj\r", b'\t'),
            vec!["gene", "log2FC", "padj"]
        );
        assert_eq!(
            split_row_cells("\"TP53, human\",2.41,\"note \"\"high\"\"\"", b','),
            vec!["TP53, human", "2.41", "note \"high\""]
        );
    }

    #[test]
    fn scans_initial_512_rows_fast() {
        let mut data = Vec::new();
        for i in 0..2000 {
            data.extend_from_slice(format!("GENE_{i}\t0.{i}\t1e-5\n").as_bytes());
        }
        let (offsets, resume, done) = scan_initial_offsets(&data, 0, 512);
        assert_eq!(offsets.len(), 512);
        assert!(!done);
        assert!(resume < data.len());
    }
}
