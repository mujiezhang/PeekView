// High-fidelity pure-Rust Excel & OpenDocument spreadsheet viewer powered by GridCraft
// (`gridcraft-xlsx`, `gridcraft-model`, `gridcraft-numfmt`, `gridcraft-core`).
//
// Features:
// 1. Supports `.xlsx`, `.xlsm`, `.xlsb`, `.xls` (BIFF8), and `.ods` on a cancellable background thread.
// 2. Preserves true Excel cell styling: solid fills, theme colors with tint, font colors, bold/italic/
//    underline/strikethrough, custom cell borders, horizontal & vertical alignment, exact Excel number
//    formatting via `gridcraft-numfmt` (currency, dates, percentages, scientific, `[Red]` negatives),
//    merged cell spans, true Excel column widths & row heights, sheet tab colors, and frozen panes!
// 3. Strictly virtualized on both axes for 120 FPS rendering + dedicated 13px smooth draggable
//    horizontal & vertical scrollbars (zero focus conflict with cell drag-selection).
// 4. Formula/cell preview bar (`B68`, underlying formula + full value), drag rectangular selection,
//    `Ctrl+C` / `Ctrl+Shift+C` (with first row), `Ctrl+G` jump row, `Ctrl+F` search, and `Alt/Ctrl/Shift+Wheel`.

use crate::file_kind::format_bytes;
use crate::theme::AppTheme;
use crate::ui_kit::{self, Icon};
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, unbounded};
use egui::{
    Align2, Color32, Context, CornerRadius, CursorIcon, FontId, Frame, Margin, Pos2, Rect,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use gridcraft_core::{CellRef, RangeRef, Value, col_to_letters};
use gridcraft_model::{
    BorderStyle, Color as GcColor, HAlign, PatternType, Sheet, Style, Theme as GcTheme, Workbook,
};
use gridcraft_numfmt::{NumberFormat, format_value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const HEADER_HEIGHT: f32 = 28.0;
const PREVIEW_BAR_H: f32 = 30.0;
const FILTER_BAR_H: f32 = 30.0;
const SHEET_BAR_H: f32 = 30.0;
const GUTTER_MIN_W: f32 = 54.0;
const MIN_COL_W: f32 = 36.0;
const MIN_ROW_H: f32 = 18.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Clone, Debug, Default)]
struct SheetViewState {
    sort_col: Option<(usize, SortDir)>,
    filter_text: String,
    filter_col: Option<usize>,
    freeze_rows_override: Option<usize>,
    visible_rows: Vec<usize>,
    view_dirty: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellCoord {
    row: usize,
    col: usize,
}

#[derive(Clone, Copy, Debug)]
struct SheetSearchHit {
    row: usize,
    col: usize,
}

struct SheetMeta {
    name: String,
    row_count: usize,
    col_count: usize,
    col_widths: Vec<f32>,
    row_heights: Vec<f32>,
    tab_color: Option<Color32>,
    freeze_rows: usize,
    merge_map: HashMap<(u32, u32), RangeRef>,
}

enum WorkerEvent {
    Ready {
        workbook: Arc<Workbook>,
        metas: Vec<SheetMeta>,
        file_size: u64,
        format_label: &'static str,
    },
    Error(String),
}

/// Convert a 0-based column index to Excel letters (`0 -> A`, `25 -> Z`, `26 -> AA`).
pub fn col_index_to_excel_name(idx: usize) -> String {
    col_to_letters(idx as u32)
}

fn gc_color_to_egui(c: GcColor, theme: &GcTheme) -> Option<Color32> {
    let [r, g, b] = c.resolve(theme)?;
    Some(Color32::from_rgb(r, g, b))
}

fn format_cell_display(
    val: &Value,
    style: &Style,
    wb: &Workbook,
) -> (String, Option<Color32>, bool) {
    if matches!(val, Value::Empty) {
        return (String::new(), None, false);
    }
    let nf = NumberFormat::parse_cached(style.num_fmt.as_str());
    let formatted = format_value(val, &nf, wb.date_system);
    let numfmt_col = formatted
        .color
        .and_then(|fc| fc.rgb())
        .map(|[r, g, b]| Color32::from_rgb(r, g, b));
    (formatted.text, numfmt_col, formatted.numeric)
}

fn build_sheet_meta(sheet: &Sheet, wb: &Workbook) -> SheetMeta {
    let used = sheet.used_range();
    let mut row_count = used.map(|r| r.end.row as usize + 1).unwrap_or(0);
    let mut col_count = used.map(|r| r.end.col as usize + 1).unwrap_or(1);

    for m in &sheet.merges {
        row_count = row_count.max(m.end.row as usize + 1);
        col_count = col_count.max(m.end.col as usize + 1);
    }
    row_count = row_count.min(1_048_576);
    col_count = col_count.clamp(1, 16_384);

    let mut col_widths = Vec::with_capacity(col_count);
    for c in 0..col_count {
        let c32 = c as u32;
        if sheet.is_col_hidden(c32) {
            col_widths.push(0.0);
        } else {
            let base = sheet.col_width(c32).max(72.0);
            col_widths.push(base.clamp(MIN_COL_W, 520.0));
        }
    }

    // Auto-fit unstyled default-width columns from first 120 rows so raw exports stay legible.
    let sample_rows = row_count.min(120);
    for r in 0..sample_rows {
        for (c32, cell) in sheet
            .cells
            .row(r as u32, 0, col_count.saturating_sub(1) as u32)
        {
            let ci = c32 as usize;
            if ci >= col_widths.len() || col_widths[ci] <= 0.0 {
                continue;
            }
            if sheet.cols.contains_key(&c32) {
                continue;
            }
            let st = wb.styles.get(cell.style);
            let (txt, _, _) = format_cell_display(&cell.value, st, wb);
            if txt.is_empty() {
                continue;
            }
            let first_line = txt.lines().next().unwrap_or("");
            let est: f32 = first_line
                .chars()
                .take(40)
                .map(|ch| if ch.is_ascii() { 7.4 } else { 13.4 })
                .sum();
            let desired = (est + 20.0).clamp(MIN_COL_W, 320.0);
            if desired > col_widths[ci] {
                col_widths[ci] = desired;
            }
        }
    }

    let mut row_heights = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let r32 = r as u32;
        if sheet.is_row_hidden(r32) {
            row_heights.push(0.0);
        } else {
            let rh = (sheet.row_height(r32) * 1.15).clamp(MIN_ROW_H, 240.0);
            row_heights.push(rh);
        }
    }

    let mut merge_map = HashMap::new();
    for &mr in &sheet.merges {
        if mr.count() <= 4096 {
            for r in mr.start.row..=mr.end.row {
                for c in mr.start.col..=mr.end.col {
                    merge_map.insert((r, c), mr);
                }
            }
        }
    }

    let tab_color = sheet
        .tab_color
        .and_then(|c| gc_color_to_egui(c, &wb.theme));
    let freeze_rows = sheet
        .freeze
        .map(|(fr, _)| (fr as usize).min(row_count).min(12))
        .unwrap_or(0);

    SheetMeta {
        name: sheet.name.clone(),
        row_count,
        col_count,
        col_widths,
        row_heights,
        tab_color,
        freeze_rows,
        merge_map,
    }
}

fn load_workbook_bytes(
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<(Workbook, &'static str), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "xlsb" => gridcraft_xlsx::read_xlsb(bytes)
            .map(|(wb, _)| (wb, "XLSB"))
            .map_err(|e| format!("解析 .xlsb 失败: {}", e)),
        "xls" => gridcraft_xlsx::read_xls(bytes)
            .map(|(wb, _)| (wb, "XLS"))
            .map_err(|e| format!("解析 .xls 失败: {}", e)),
        "ods" => gridcraft_xlsx::read_ods(bytes)
            .map(|(wb, _)| (wb, "ODS"))
            .map_err(|e| format!("解析 .ods 失败: {}", e)),
        _ => gridcraft_xlsx::read_xlsx(bytes)
            .map(|(wb, _)| (wb, "XLSX"))
            .map_err(|e| format!("解析 .xlsx 失败: {}", e)),
    }
}

pub struct SpreadsheetViewer {
    pub path: PathBuf,
    pub file_size: u64,
    pub error: Option<String>,
    pub has_rendered: bool,
    pub scale: f32,
    pub row_jump_input: String,
    pub show_filter_bar: bool,

    loading: bool,
    format_label: &'static str,
    workbook: Option<Arc<Workbook>>,
    metas: Vec<SheetMeta>,
    active_sheet: usize,
    sheet_views: HashMap<usize, SheetViewState>,
    pending_toast: Option<String>,
    last_header_click: Option<(usize, Instant)>,

    evt_rx: Receiver<WorkerEvent>,
    cancel: Arc<AtomicBool>,

    col_widths_override: HashMap<usize, Vec<f32>>,
    resizing_col: Option<(usize, f32, f32)>,
    scroll_y: f32,
    target_scroll_y: f32,
    scroll_x: f32,
    target_scroll_x: f32,
    dragging_hscroll: Option<f32>,
    dragging_vscroll: Option<f32>,
    last_viewport: Rect,

    sel_anchor: Option<CellCoord>,
    sel_focus: Option<CellCoord>,
    is_dragging_sel: bool,

    search_hits: Vec<SheetSearchHit>,
    active_hit: usize,
    last_search_query: String,
    last_search_case: bool,
    last_search_sheet: Option<usize>,

    last_scroll_time: Instant,
}

impl Drop for SpreadsheetViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl SpreadsheetViewer {
    pub fn open(path: PathBuf, ctx: Option<Context>) -> Self {
        let (evt_tx, evt_rx) = unbounded::<WorkerEvent>();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let bg_path = path.clone();

        std::thread::Builder::new()
            .name("peekview-gridcraft".to_string())
            .spawn(move || {
                let bytes = match std::fs::read(&bg_path) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ =
                            evt_tx.send(WorkerEvent::Error(format!("无法读取电子表格: {}", e)));
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                        return;
                    }
                };
                if cancel_bg.load(Ordering::Acquire) {
                    return;
                }
                let file_size = bytes.len() as u64;
                match load_workbook_bytes(&bg_path, &bytes) {
                    Ok((wb, fmt_label)) => {
                        if cancel_bg.load(Ordering::Acquire) {
                            return;
                        }
                        let metas: Vec<SheetMeta> =
                            wb.sheets.iter().map(|s| build_sheet_meta(s, &wb)).collect();
                        let _ = evt_tx.send(WorkerEvent::Ready {
                            workbook: Arc::new(wb),
                            metas,
                            file_size,
                            format_label: fmt_label,
                        });
                    }
                    Err(err) => {
                        let _ = evt_tx.send(WorkerEvent::Error(err));
                    }
                }
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            })
            .ok();

        Self {
            path,
            file_size: 0,
            error: None,
            has_rendered: false,
            scale: 1.0,
            row_jump_input: "1".to_string(),
            show_filter_bar: false,
            loading: true,
            format_label: "XLSX",
            workbook: None,
            metas: Vec::new(),
            active_sheet: 0,
            sheet_views: HashMap::new(),
            pending_toast: None,
            last_header_click: None,
            evt_rx,
            cancel,
            col_widths_override: HashMap::new(),
            resizing_col: None,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            dragging_hscroll: None,
            dragging_vscroll: None,
            last_viewport: Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0)),
            sel_anchor: None,
            sel_focus: None,
            is_dragging_sel: false,
            search_hits: Vec::new(),
            active_hit: 0,
            last_search_query: String::new(),
            last_search_case: false,
            last_search_sheet: None,
            last_scroll_time: Instant::now() - Duration::from_secs(10),
        }
    }

    pub fn cancel_background(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn sheet_count(&self) -> usize {
        self.metas.len()
    }

    pub fn take_pending_toast(&mut self) -> Option<String> {
        self.pending_toast.take()
    }

    pub fn effective_freeze_rows(&self, sheet_idx: usize) -> usize {
        let base = self.metas.get(sheet_idx).map(|m| m.freeze_rows).unwrap_or(0);
        let max_r = self.metas.get(sheet_idx).map(|m| m.row_count).unwrap_or(0);
        self.sheet_views
            .get(&sheet_idx)
            .and_then(|v| v.freeze_rows_override)
            .unwrap_or(base)
            .min(max_r)
    }

    pub fn is_top_row_frozen(&self) -> bool {
        self.effective_freeze_rows(self.active_sheet) > 0
    }

    pub fn toggle_freeze_top_row(&mut self, ctx: &Context) {
        let idx = self.active_sheet;
        let currently = self.effective_freeze_rows(idx);
        let view = self.sheet_views.entry(idx).or_default();
        view.freeze_rows_override = Some(if currently > 0 { 0 } else { 1 });
        view.view_dirty = true;
        ctx.request_repaint();
    }

    pub fn toggle_filter_bar(&mut self, ctx: &Context) {
        self.show_filter_bar = !self.show_filter_bar;
        ctx.request_repaint();
    }

    pub fn has_active_sort_or_filter(&self) -> bool {
        self.sheet_views
            .get(&self.active_sheet)
            .is_some_and(|v| v.sort_col.is_some() || !v.filter_text.trim().is_empty())
    }

    pub fn toggle_sort_column(&mut self, col: usize, ctx: &Context) {
        let idx = self.active_sheet;
        let view = self.sheet_views.entry(idx).or_default();
        view.sort_col = match view.sort_col {
            Some((c, SortDir::Asc)) if c == col => Some((col, SortDir::Desc)),
            Some((c, SortDir::Desc)) if c == col => None,
            _ => Some((col, SortDir::Asc)),
        };
        view.view_dirty = true;
        self.scroll_y = 0.0;
        self.target_scroll_y = 0.0;
        ctx.request_repaint();
    }

    pub fn set_sort_column(&mut self, col: Option<(usize, SortDir)>, ctx: &Context) {
        let idx = self.active_sheet;
        let view = self.sheet_views.entry(idx).or_default();
        view.sort_col = col;
        view.view_dirty = true;
        self.scroll_y = 0.0;
        self.target_scroll_y = 0.0;
        ctx.request_repaint();
    }

    pub fn clear_sort_and_filter(&mut self, ctx: &Context) {
        let idx = self.active_sheet;
        let view = self.sheet_views.entry(idx).or_default();
        view.sort_col = None;
        view.filter_text.clear();
        view.filter_col = None;
        view.view_dirty = true;
        self.scroll_y = 0.0;
        self.target_scroll_y = 0.0;
        ctx.request_repaint();
    }

    fn ensure_view_fresh(&mut self, sheet_idx: usize) {
        let Some(meta) = self.metas.get(sheet_idx) else {
            return;
        };
        let row_count = meta.row_count;
        let freeze_base = meta.freeze_rows;
        let need_rebuild = match self.sheet_views.get(&sheet_idx) {
            None => true,
            Some(v) => v.view_dirty || (v.visible_rows.is_empty() && row_count > 0 && v.filter_text.trim().is_empty()),
        };
        if !need_rebuild {
            return;
        }

        let Some(wb) = self.workbook.clone() else {
            return;
        };
        let Some(sheet) = wb.sheets.get(sheet_idx) else {
            return;
        };

        let view = self.sheet_views.entry(sheet_idx).or_default();
        let sort_col = view.sort_col;
        let filter_q = view.filter_text.trim().to_lowercase();
        let filter_col = view.filter_col;
        let freeze_n = view.freeze_rows_override.unwrap_or(freeze_base).min(row_count);
        let has_transform = sort_col.is_some() || !filter_q.is_empty();

        // Keep frozen header rows (or row 0 when transforming a table) pinned at top
        let pinned_rows = if has_transform && row_count > 1 {
            freeze_n.max(1).min(row_count)
        } else {
            0
        };

        let mut rows: Vec<usize> = Vec::with_capacity(row_count);
        for r in 0..pinned_rows {
            rows.push(r);
        }

        let mut body_rows: Vec<usize> = Vec::with_capacity(row_count.saturating_sub(pinned_rows));
        if filter_q.is_empty() {
            body_rows.extend(pinned_rows..row_count);
        } else {
            let max_col = meta.col_count.saturating_sub(1) as u32;
            for r in pinned_rows..row_count {
                let matched = if let Some(fc) = filter_col {
                    sheet
                        .cell(CellRef::new(r as u32, fc as u32))
                        .is_some_and(|cell| {
                            let st = wb.styles.get(cell.style);
                            let (txt, _, _) = format_cell_display(&cell.value, st, &wb);
                            txt.to_lowercase().contains(&filter_q)
                        })
                } else {
                    let mut hit = false;
                    for (_, cell) in sheet.cells.row(r as u32, 0, max_col) {
                        let st = wb.styles.get(cell.style);
                        let (txt, _, _) = format_cell_display(&cell.value, st, &wb);
                        if !txt.is_empty() && txt.to_lowercase().contains(&filter_q) {
                            hit = true;
                            break;
                        }
                    }
                    hit
                };
                if matched {
                    body_rows.push(r);
                }
            }
        }

        if let Some((col, dir)) = sort_col {
            let col32 = col as u32;
            let mut keyed: Vec<(usize, bool, Option<f64>, String)> = body_rows
                .into_iter()
                .map(|r| {
                    if let Some(cell) = sheet.cell(CellRef::new(r as u32, col32)) {
                        match &cell.value {
                            Value::Empty => (r, true, None, String::new()),
                            Value::Number(n) if n.is_finite() => (r, false, Some(*n), String::new()),
                            _ => {
                                let st = wb.styles.get(cell.style);
                                let (txt, _, _) = format_cell_display(&cell.value, st, &wb);
                                let trimmed = txt.trim();
                                if trimmed.is_empty() {
                                    (r, true, None, String::new())
                                } else {
                                    let num = trimmed.replace(',', "").parse::<f64>().ok();
                                    (r, false, num, trimmed.to_lowercase())
                                }
                            }
                        }
                    } else {
                        (r, true, None, String::new())
                    }
                })
                .collect();

            keyed.sort_by(|a, b| {
                // Blank cells always stay at bottom (just like Excel)
                match (a.1, b.1) {
                    (true, true) => return a.0.cmp(&b.0),
                    (true, false) => return std::cmp::Ordering::Greater,
                    (false, true) => return std::cmp::Ordering::Less,
                    (false, false) => {}
                }
                let ord = match (a.2, b.2) {
                    (Some(na), Some(nb)) => na.total_cmp(&nb),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => natord::compare_ignore_case(&a.3, &b.3),
                };
                let ord = match dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
                ord.then_with(|| a.0.cmp(&b.0))
            });
            rows.extend(keyed.into_iter().map(|k| k.0));
        } else {
            rows.extend(body_rows);
        }

        let view = self.sheet_views.entry(sheet_idx).or_default();
        view.visible_rows = rows;
        view.view_dirty = false;
    }

    fn source_row_at(&self, sheet_idx: usize, disp_row: usize) -> Option<usize> {
        if let Some(view) = self.sheet_views.get(&sheet_idx) {
            if !view.visible_rows.is_empty() || !view.filter_text.trim().is_empty() {
                return view.visible_rows.get(disp_row).copied();
            }
        }
        let row_count = self.metas.get(sheet_idx)?.row_count;
        if disp_row < row_count {
            Some(disp_row)
        } else {
            None
        }
    }

    fn visible_row_count(&self, sheet_idx: usize) -> usize {
        if let Some(view) = self.sheet_views.get(&sheet_idx) {
            if !view.visible_rows.is_empty() || !view.filter_text.trim().is_empty() {
                return view.visible_rows.len();
            }
        }
        self.metas.get(sheet_idx).map(|m| m.row_count).unwrap_or(0)
    }

    pub fn auto_fit_column(&mut self, col: usize, ctx: &Context) {
        let idx = self.active_sheet;
        let (Some(wb), Some(meta)) = (&self.workbook, self.metas.get(idx)) else {
            return;
        };
        let Some(sheet) = wb.sheets.get(idx) else {
            return;
        };
        if col >= meta.col_count {
            return;
        }
        let sample_n = meta.row_count.min(600);
        let mut best = 60.0f32;
        for r in 0..sample_n {
            if let Some(cell) = sheet.cell(CellRef::new(r as u32, col as u32)) {
                let st = wb.styles.get(cell.style);
                let (txt, _, _) = format_cell_display(&cell.value, st, wb);
                if txt.is_empty() {
                    continue;
                }
                let first_line = txt.lines().next().unwrap_or("");
                let est: f32 = first_line
                    .chars()
                    .take(80)
                    .map(|ch| if ch.is_ascii() { 7.6 } else { 13.8 })
                    .sum();
                best = best.max((est + 22.0).clamp(MIN_COL_W, 540.0));
            }
        }
        let widths = self
            .col_widths_override
            .entry(idx)
            .or_insert_with(|| meta.col_widths.clone());
        if col < widths.len() {
            widths[col] = best;
        }
        ctx.request_repaint();
    }

    pub fn auto_fit_all_columns(&mut self, ctx: &Context) {
        let idx = self.active_sheet;
        let col_count = self.metas.get(idx).map(|m| m.col_count).unwrap_or(0).min(128);
        for c in 0..col_count {
            self.auto_fit_column(c, ctx);
        }
        self.pending_toast = Some(format!("已自适应调整 {} 列宽度", col_count));
    }

    pub fn select_all(&mut self, ctx: &Context) {
        let rows = self.visible_row_count(self.active_sheet);
        let cols = self.metas.get(self.active_sheet).map(|m| m.col_count).unwrap_or(0);
        if rows > 0 && cols > 0 {
            self.sel_anchor = Some(CellCoord { row: 0, col: 0 });
            self.sel_focus = Some(CellCoord {
                row: rows - 1,
                col: cols - 1,
            });
            ctx.request_repaint();
        }
    }

    pub fn move_selection(&mut self, d_row: isize, d_col: isize, extend: bool, ctx: &Context) {
        let rows = self.visible_row_count(self.active_sheet);
        let cols = self.metas.get(self.active_sheet).map(|m| m.col_count).unwrap_or(0);
        if rows == 0 || cols == 0 {
            return;
        }
        let cur = if extend {
            self.sel_focus.or(self.sel_anchor)
        } else {
            self.sel_anchor
        }
        .unwrap_or(CellCoord { row: 0, col: 0 });
        let nr = (cur.row as isize + d_row).clamp(0, rows.saturating_sub(1) as isize) as usize;
        let nc = (cur.col as isize + d_col).clamp(0, cols.saturating_sub(1) as isize) as usize;
        let next = CellCoord { row: nr, col: nc };
        if extend && self.sel_anchor.is_some() {
            self.sel_focus = Some(next);
        } else {
            self.sel_anchor = Some(next);
            self.sel_focus = Some(next);
        }
        if let Some(src_r) = self.source_row_at(self.active_sheet, nr) {
            self.row_jump_input = (src_r + 1).to_string();
        }
        // Keep active cell scrolled inside viewport
        if let Some(meta) = self.metas.get(self.active_sheet) {
            let mut y = 0.0f32;
            for di in 0..nr {
                let sr = self.source_row_at(self.active_sheet, di).unwrap_or(di);
                y += meta.row_heights.get(sr).copied().unwrap_or(22.0) * self.scale;
            }
            let view_h = (self.last_viewport.height() - HEADER_HEIGHT * self.scale - 24.0).max(80.0);
            if y < self.target_scroll_y + 24.0 {
                self.target_scroll_y = (y - 24.0).max(0.0);
            } else if y > self.target_scroll_y + view_h - 32.0 {
                self.target_scroll_y = (y - view_h + 48.0).max(0.0);
            }

            let widths = self
                .col_widths_override
                .get(&self.active_sheet)
                .unwrap_or(&meta.col_widths);
            let x: f32 = widths.iter().take(nc).sum::<f32>() * self.scale;
            let cw = widths.get(nc).copied().unwrap_or(84.0) * self.scale;
            let view_w = (self.last_viewport.width() - GUTTER_MIN_W * self.scale - 24.0).max(120.0);
            if x < self.target_scroll_x {
                self.target_scroll_x = x.max(0.0);
            } else if x + cw > self.target_scroll_x + view_w {
                self.target_scroll_x = (x + cw - view_w + 16.0).max(0.0);
            }
        }
        self.last_scroll_time = Instant::now();
        ctx.request_repaint();
    }

    /// Export active sheet (respecting active filter & sort order) to UTF-8 CSV or TSV.
    pub fn export_current_sheet_csv(&mut self) -> Option<String> {
        let idx = self.active_sheet;
        self.ensure_view_fresh(idx);
        let meta = self.metas.get(idx)?;
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("sheet");
        let safe_sheet: String = meta
            .name
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '_' || c == '-' || !c.is_ascii() { c } else { '_' })
            .collect();
        let default_name = format!("{}_{}.csv", stem, safe_sheet);
        let save_path = rfd::FileDialog::new()
            .add_filter("CSV 表格 (UTF-8)", &["csv"])
            .add_filter("TSV 制表符分隔", &["tsv"])
            .set_file_name(&default_name)
            .save_file()?;

        let is_tsv = save_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("tsv"));
        let sep = if is_tsv { '\t' } else { ',' };
        let vis_n = self.visible_row_count(idx);
        let col_count = meta.col_count;

        let mut buf = String::with_capacity((vis_n.min(20000)) * col_count.min(32) * 8);
        if !is_tsv {
            buf.push('\u{FEFF}'); // UTF-8 BOM so Excel opens Chinese CSV cleanly!
        }
        for di in 0..vis_n {
            let Some(sr) = self.source_row_at(idx, di) else {
                continue;
            };
            for ci in 0..col_count {
                if ci > 0 {
                    buf.push(sep);
                }
                let val = self.formatted_cell_at(idx, sr, ci);
                if is_tsv {
                    buf.push_str(&val.replace(['\t', '\r', '\n'], " "));
                } else if val.contains(',') || val.contains('"') || val.contains('\n') || val.contains('\r') {
                    buf.push('"');
                    buf.push_str(&val.replace('"', "\"\""));
                    buf.push('"');
                } else {
                    buf.push_str(&val);
                }
            }
            buf.push('\n');
        }
        match std::fs::write(&save_path, buf.as_bytes()) {
            Ok(()) => Some(format!(
                "已导出工作表「{}」（{} 行 × {} 列）",
                meta.name, vis_n, col_count
            )),
            Err(e) => Some(format!("导出 CSV/TSV 失败: {}", e)),
        }
    }

    /// Excel-style quick numeric summary over selected range (capped at 10,000 cells for 120 FPS).
    fn selection_numeric_summary(&self) -> Option<String> {
        let (r0, r1, c0, c1) = self.selection_bounds()?;
        if r0 == r1 && c0 == c1 {
            return None;
        }
        let wb = self.workbook.as_ref()?;
        let sheet = wb.sheets.get(self.active_sheet)?;
        let mut non_empty = 0usize;
        let mut num_count = 0usize;
        let mut sum = 0.0f64;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        let mut scanned = 0usize;
        'outer: for dr in r0..=r1 {
            let Some(sr) = self.source_row_at(self.active_sheet, dr) else {
                continue;
            };
            for ci in c0..=c1 {
                scanned += 1;
                if scanned > 10_000 {
                    break 'outer;
                }
                if let Some(cell) = sheet.cell(CellRef::new(sr as u32, ci as u32)) {
                    match &cell.value {
                        Value::Empty => {}
                        Value::Number(n) if n.is_finite() => {
                            non_empty += 1;
                            num_count += 1;
                            sum += *n;
                            min_v = min_v.min(*n);
                            max_v = max_v.max(*n);
                        }
                        _ => {
                            let st = wb.styles.get(cell.style);
                            let (txt, _, _) = format_cell_display(&cell.value, st, wb);
                            let tr = txt.trim();
                            if !tr.is_empty() {
                                non_empty += 1;
                                if let Ok(n) = tr.replace(',', "").parse::<f64>() {
                                    if n.is_finite() {
                                        num_count += 1;
                                        sum += n;
                                        min_v = min_v.min(n);
                                        max_v = max_v.max(n);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if num_count > 0 {
            let avg = sum / num_count as f64;
            Some(format!(
                " · 计数 {} · 求和 {:.4} · 均值 {:.4} · 范围 {:.3}~{:.3}",
                non_empty,
                sum,
                avg,
                min_v,
                max_v
            ))
        } else if non_empty > 0 {
            Some(format!(" · 非空计数 {}", non_empty))
        } else {
            None
        }
    }

    pub fn select_sheet(&mut self, index: usize, ctx: &Context) {
        if index >= self.metas.len() || index == self.active_sheet {
            return;
        }
        self.active_sheet = index;
        self.scroll_x = 0.0;
        self.target_scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.target_scroll_y = 0.0;
        self.sel_anchor = None;
        self.sel_focus = None;
        self.is_dragging_sel = false;
        self.search_hits.clear();
        self.active_hit = 0;
        self.last_search_sheet = None;
        self.row_jump_input = "1".to_string();
        ctx.request_repaint();
    }

    pub fn step_sheet(&mut self, delta: isize, ctx: &Context) {
        if self.metas.is_empty() {
            return;
        }
        let next = (self.active_sheet as isize + delta).rem_euclid(self.metas.len() as isize)
            as usize;
        self.select_sheet(next, ctx);
    }

    pub fn zoom_scale(&mut self, delta: f32) {
        self.scale = (self.scale + delta).clamp(0.6, 2.4);
    }

    pub fn reset_scale(&mut self) {
        self.scale = 1.0;
    }

    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_focus = None;
        self.is_dragging_sel = false;
    }

    pub fn scroll_by_delta(&mut self, delta_y: f32, ctx: &Context) {
        self.target_scroll_y = (self.target_scroll_y + delta_y).max(0.0);
        self.last_scroll_time = Instant::now();
        ctx.request_repaint();
    }

    pub fn active_row_count(&self) -> usize {
        self.metas.get(self.active_sheet).map_or(0, |m| m.row_count)
    }

    pub fn jump_to_row(&mut self, row_1based: usize, ctx: &Context) {
        self.ensure_view_fresh(self.active_sheet);
        let Some(meta) = self.metas.get(self.active_sheet) else {
            return;
        };
        // The input uses original row labels. A filtered-out row has no display
        // coordinate, so jumping to its old index would select unrelated data.
        let wanted_src = row_1based.saturating_sub(1);
        if row_1based == 0 || wanted_src >= meta.row_count {
            return;
        }
        let disp_idx = if self.has_active_sort_or_filter() {
            let Some(idx) = self.sheet_views[&self.active_sheet]
                .visible_rows
                .iter()
                .position(|&sr| sr == wanted_src)
            else {
                self.pending_toast = Some(format!("第 {row_1based} 行已被筛除，请先调整筛选条件"));
                ctx.request_repaint();
                return;
            };
            idx
        } else {
            wanted_src
        };
        let mut y = 0.0f32;
        for di in 0..disp_idx {
            let sr = self.source_row_at(self.active_sheet, di).unwrap_or(di);
            y += meta.row_heights.get(sr).copied().unwrap_or(22.0) * self.scale;
        }
        self.target_scroll_y = (y - 36.0).max(0.0);
        self.scroll_y = self.target_scroll_y;
        self.sel_anchor = Some(CellCoord {
            row: disp_idx,
            col: 0,
        });
        self.sel_focus = self.sel_anchor;
        let actual_src = self.source_row_at(self.active_sheet, disp_idx).unwrap_or(disp_idx);
        self.row_jump_input = (actual_src + 1).to_string();
        ctx.request_repaint();
    }

    fn selection_bounds(&self) -> Option<(usize, usize, usize, usize)> {
        let a = self.sel_anchor?;
        let b = self.sel_focus.unwrap_or(a);
        Some((
            a.row.min(b.row),
            a.row.max(b.row),
            a.col.min(b.col),
            a.col.max(b.col),
        ))
    }

    fn formatted_cell_at(&self, sheet_idx: usize, row: usize, col: usize) -> String {
        let Some(wb) = &self.workbook else {
            return String::new();
        };
        let Some(sheet) = wb.sheets.get(sheet_idx) else {
            return String::new();
        };
        let Some(cell) = sheet.cell(CellRef::new(row as u32, col as u32)) else {
            return String::new();
        };
        let st = wb.styles.get(cell.style);
        format_cell_display(&cell.value, st, wb).0
    }

    pub fn selected_text(&self) -> Option<String> {
        let (r0, r1, c0, c1) = self.selection_bounds()?;
        let vis_rows = self.visible_row_count(self.active_sheet);
        let max_rows = (r1 - r0 + 1).min(5000);
        let mut out = String::new();
        for dr in r0..(r0 + max_rows).min(vis_rows) {
            let Some(sr) = self.source_row_at(self.active_sheet, dr) else {
                continue;
            };
            if dr > r0 {
                out.push('\n');
            }
            for ci in c0..=c1 {
                if ci > c0 {
                    out.push('\t');
                }
                out.push_str(&self.formatted_cell_at(self.active_sheet, sr, ci));
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    pub fn selected_text_with_headers(&self) -> Option<String> {
        let (r0, r1, c0, c1) = self.selection_bounds()?;
        let vis_rows = self.visible_row_count(self.active_sheet);
        let max_rows = (r1 - r0 + 1).min(5000);
        let mut out = String::new();
        if r0 > 0 && vis_rows > 0 {
            let hdr_r = self.source_row_at(self.active_sheet, 0).unwrap_or(0);
            for ci in c0..=c1 {
                if ci > c0 {
                    out.push('\t');
                }
                out.push_str(&self.formatted_cell_at(self.active_sheet, hdr_r, ci));
            }
            out.push('\n');
        }
        for dr in r0..(r0 + max_rows).min(vis_rows) {
            let Some(sr) = self.source_row_at(self.active_sheet, dr) else {
                continue;
            };
            if dr > r0 {
                out.push('\n');
            }
            for ci in c0..=c1 {
                if ci > c0 {
                    out.push('\t');
                }
                out.push_str(&self.formatted_cell_at(self.active_sheet, sr, ci));
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn run_search(&mut self, search: &mut SearchState, ctx: &Context) {
        self.search_hits.clear();
        self.active_hit = 0;
        self.last_search_query = search.query.clone();
        self.last_search_case = search.case_sensitive;
        self.last_search_sheet = Some(self.active_sheet);

        if search.query.is_empty() {
            search.reset_results();
            return;
        }
        let (Some(wb), Some(sheet)) = (
            &self.workbook,
            self.workbook
                .as_ref()
                .and_then(|w| w.sheets.get(self.active_sheet)),
        ) else {
            search.reset_results();
            return;
        };

        let q = if search.case_sensitive {
            search.query.clone()
        } else {
            search.query.to_lowercase()
        };

        const MAX_HITS: usize = 20_000;
        for (cref, cell) in sheet.cells.iter() {
            let st = wb.styles.get(cell.style);
            let (txt, _, _) = format_cell_display(&cell.value, st, wb);
            if txt.is_empty() {
                continue;
            }
            let matched = if search.case_sensitive {
                txt.contains(&q)
            } else {
                txt.to_lowercase().contains(&q)
            };
            if matched {
                self.search_hits.push(SheetSearchHit {
                    row: cref.row as usize,
                    col: cref.col as usize,
                });
                if self.search_hits.len() >= MAX_HITS {
                    break;
                }
            }
        }
        self.search_hits.sort_unstable_by_key(|h| (h.row, h.col));

        search.total_matches = self.search_hits.len();
        search.searching = false;
        if !self.search_hits.is_empty() {
            search.current_match = 1;
            self.scroll_to_hit(0, ctx);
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
        self.scroll_to_hit(self.active_hit, ctx);
    }

    fn scroll_to_hit(&mut self, hit_idx: usize, ctx: &Context) {
        let Some(hit) = self.search_hits.get(hit_idx).copied() else {
            return;
        };
        let Some(meta) = self.metas.get(self.active_sheet) else {
            return;
        };
        let disp_row = self
            .sheet_views
            .get(&self.active_sheet)
            .and_then(|v| {
                if v.visible_rows.is_empty() {
                    Some(hit.row)
                } else {
                    v.visible_rows.iter().position(|&sr| sr == hit.row)
                }
            })
            .unwrap_or(hit.row.min(meta.row_count.saturating_sub(1)));
        let mut y = 0.0f32;
        for di in 0..disp_row {
            let sr = self.source_row_at(self.active_sheet, di).unwrap_or(di);
            y += meta.row_heights.get(sr).copied().unwrap_or(22.0) * self.scale;
        }
        let view_h = (self.last_viewport.height() - HEADER_HEIGHT * self.scale).max(100.0);
        self.target_scroll_y = (y - view_h * 0.35).max(0.0);

        let widths = self
            .col_widths_override
            .get(&self.active_sheet)
            .unwrap_or(&meta.col_widths);
        let x: f32 = widths.iter().take(hit.col).sum::<f32>() * self.scale;
        let view_w = (self.last_viewport.width() - GUTTER_MIN_W * self.scale).max(160.0);
        if x < self.scroll_x || x > self.scroll_x + view_w - 80.0 {
            self.target_scroll_x = (x - view_w * 0.25).max(0.0);
        }
        self.sel_anchor = Some(CellCoord {
            row: disp_row,
            col: hit.col,
        });
        self.sel_focus = self.sel_anchor;
        ctx.request_repaint();
    }

    pub fn poll(&mut self, ctx: &Context, dt: f32, search: &mut SearchState) -> bool {
        let mut animating = false;
        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                WorkerEvent::Ready {
                    workbook,
                    metas,
                    file_size,
                    format_label,
                } => {
                    for (i, m) in metas.iter().enumerate() {
                        self.col_widths_override.insert(i, m.col_widths.clone());
                    }
                    self.workbook = Some(workbook);
                    self.metas = metas;
                    self.file_size = file_size;
                    self.format_label = format_label;
                    self.loading = false;
                    self.active_sheet = 0;
                    self.has_rendered = true;
                    ctx.request_repaint();
                }
                WorkerEvent::Error(err) => {
                    self.loading = false;
                    self.error = Some(err);
                    self.has_rendered = true;
                    ctx.request_repaint();
                }
            }
        }

        let alpha = (1.0 - (-22.0 * dt.clamp(0.001, 0.05)).exp()).clamp(0.18, 1.0);
        if (self.target_scroll_y - self.scroll_y).abs() > 0.35 {
            self.scroll_y += (self.target_scroll_y - self.scroll_y) * alpha;
            animating = true;
        } else {
            self.scroll_y = self.target_scroll_y;
        }
        if (self.target_scroll_x - self.scroll_x).abs() > 0.35 {
            self.scroll_x += (self.target_scroll_x - self.scroll_x) * alpha;
            animating = true;
        } else {
            self.scroll_x = self.target_scroll_x;
        }

        if (search.open || !self.last_search_query.is_empty())
            && (search.query != self.last_search_query
                || search.case_sensitive != self.last_search_case
                || self.last_search_sheet != Some(self.active_sheet))
        {
            self.run_search(search, ctx);
        }

        animating
    }

    pub fn status_text(&self) -> String {
        if self.loading {
            return "正在用 GridCraft 引擎解析电子表格…".to_string();
        }
        if self.error.is_some() {
            return "电子表格打开失败".to_string();
        }
        let Some(meta) = self.metas.get(self.active_sheet) else {
            return format!("{} · {}", self.format_label, format_bytes(self.file_size));
        };
        let vis_count = self.visible_row_count(self.active_sheet);
        let row_label = if vis_count != meta.row_count {
            format!("筛选 {}/{} 行", vis_count, meta.row_count)
        } else {
            format!("{} 行", meta.row_count)
        };
        let sel_info = if let Some((r0, r1, c0, c1)) = self.selection_bounds() {
            if r0 == r1 && c0 == c1 {
                let sr = self.source_row_at(self.active_sheet, r0).unwrap_or(r0);
                format!(" · {}{}", col_index_to_excel_name(c0), sr + 1)
            } else {
                let stats = self.selection_numeric_summary().unwrap_or_default();
                format!(" · 选区 {}行×{}列{}", r1 - r0 + 1, c1 - c0 + 1, stats)
            }
        } else {
            String::new()
        };
        format!(
            "{} · {} ({}/{}) · {} × {} 列{} · {} · {:.0}% · GridCraft",
            self.format_label,
            meta.name,
            self.active_sheet + 1,
            self.metas.len().max(1),
            row_label,
            meta.col_count,
            sel_info,
            format_bytes(self.file_size),
            self.scale * 100.0
        )
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        search: &mut SearchState,
        wheel: ModifierWheel,
    ) {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();

        if let Some(err) = &self.error {
            self.has_rendered = true;
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return;
        }

        if self.loading || self.workbook.is_none() {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("正在用 GridCraft 引擎解析电子表格…").color(pal.muted));
                });
            });
            return;
        }

        if self.metas.is_empty() {
            self.has_rendered = true;
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("此工作簿不包含任何工作表。").color(pal.muted));
            });
            return;
        }

        if (search.open || !self.last_search_query.is_empty())
            && (search.query != self.last_search_query
                || search.case_sensitive != self.last_search_case
                || self.last_search_sheet != Some(self.active_sheet))
        {
            self.run_search(search, &ctx);
        }

        self.ensure_view_fresh(self.active_sheet);

        let full_rect = ui.available_rect_before_wrap();
        let show_sheet_bar = self.metas.len() > 1;
        let sheet_h = if show_sheet_bar { SHEET_BAR_H } else { 0.0 };

        // 1. Top Formula & Selected-Cell Preview Bar
        let preview_rect = Rect::from_min_size(
            full_rect.min,
            Vec2::new(full_rect.width(), PREVIEW_BAR_H),
        );
        let p_painter = ui.painter_at(preview_rect);
        p_painter.rect_filled(preview_rect, 0.0, pal.sidebar_bg);
        p_painter.hline(
            preview_rect.min.x..=preview_rect.max.x,
            preview_rect.max.y - 0.5,
            Stroke::new(1.0, pal.border),
        );

        let (cell_ref_label, preview_val) = if let Some(a) = self.sel_anchor {
            let sr = self.source_row_at(self.active_sheet, a.row).unwrap_or(a.row);
            let coord = format!("{}{}", col_index_to_excel_name(a.col), sr + 1);
            let mut val = self.formatted_cell_at(self.active_sheet, sr, a.col);
            if let Some(wb) = &self.workbook {
                if let Some(cell) = wb
                    .sheets
                    .get(self.active_sheet)
                    .and_then(|s| s.cell(CellRef::new(sr as u32, a.col as u32)))
                {
                    if let Some(f) = &cell.formula {
                        val = format!("={}   →   {}", f.text, val);
                    }
                }
            }
            (coord, val.replace(['\r', '\n'], " ↵ "))
        } else {
            (
                "—".to_string(),
                "点击单元格查看完整内容或公式 · 点击列标题排序 · 拖动选区按 Ctrl+C 复制".to_string(),
            )
        };

        let ref_box = Rect::from_min_size(preview_rect.min, Vec2::new(66.0, PREVIEW_BAR_H));
        p_painter.text(
            ref_box.center(),
            Align2::CENTER_CENTER,
            &cell_ref_label,
            FontId::monospace(11.8),
            pal.accent,
        );
        p_painter.vline(
            ref_box.max.x,
            preview_rect.min.y + 4.0..=preview_rect.max.y - 4.0,
            Stroke::new(1.0, pal.border),
        );
        let has_sort_or_filter = self.has_active_sort_or_filter();
        let active_idx = self.active_sheet;
        let mut val_rect = Rect::from_min_max(
            Pos2::new(ref_box.max.x + 10.0, preview_rect.min.y),
            Pos2::new(preview_rect.max.x - 10.0, preview_rect.max.y),
        );
        // A collapsed filter still affects the rows. Keep it discoverable beside
        // the preview without forcing the entire control strip to stay open.
        if !self.show_filter_bar && has_sort_or_filter {
            let mut actions = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(val_rect)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            let count = self.visible_row_count(active_idx);
            let label = if val_rect.width() > 260.0 {
                format!("排序与筛选 · {count} 行")
            } else {
                "筛选".into()
            };
            let button = ui_kit::outlined_button(
                &mut actions,
                &pal,
                Some(Icon::Filter),
                &label,
                true,
                "已应用排序或筛选，点击展开",
            );
            val_rect.max.x = button.rect.left() - 8.0;
            if button.clicked() {
                self.toggle_filter_bar(&ctx);
            }
        }
        let color = if self.sel_anchor.is_some() {
            pal.text
        } else {
            pal.muted
        };
        if ui_kit::text_line(ui, val_rect, &preview_val, 12.0, color) {
            ui.interact(val_rect, ui.scope_id().with("cell_preview"), Sense::hover())
                .on_hover_text(&preview_val);
        }
        ui.allocate_rect(preview_rect, Sense::hover());

        // Reserve reset and close first, then fit the input to the actual pane.
        let mut top_after_bars = preview_rect.max.y;
        if self.show_filter_bar {
            let filter_rect = Rect::from_min_size(
                Pos2::new(full_rect.min.x, top_after_bars),
                Vec2::new(full_rect.width(), FILTER_BAR_H),
            );
            let fp = ui.painter_at(filter_rect);
            fp.rect_filled(filter_rect, 0.0, pal.header_bg);
            fp.hline(
                filter_rect.min.x..=filter_rect.max.x,
                filter_rect.max.y - 0.5,
                Stroke::new(1.0, pal.border),
            );

            let col_count = self.metas.get(active_idx).map(|m| m.col_count).unwrap_or(1);
            let total_rows_raw = self.metas.get(active_idx).map(|m| m.row_count).unwrap_or(0);
            let vis_n = self.visible_row_count(active_idx);
            let mut changed = false;
            let mut want_clear = false;

            let row = filter_rect.shrink2(Vec2::new(6.0, 1.0));
            let mut actions = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(row)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            actions.spacing_mut().item_spacing.x = 4.0;
            let want_close_bar =
                ui_kit::close_circle_button(&mut actions, &pal, 22.0, "收起筛选栏并保留当前结果")
                    .clicked();
            if has_sort_or_filter {
                want_clear = ui_kit::tool_button(
                    &mut actions,
                    &pal,
                    Some(Icon::Refresh),
                    (row.width() >= 450.0).then_some("重置"),
                    false,
                    false,
                    "清除排序和筛选",
                )
                .clicked();
            }
            let mut controls = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(actions.available_rect_before_wrap())
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            controls.spacing_mut().item_spacing.x = 5.0;
            let view = self.sheet_views.entry(active_idx).or_default();
            let sel_label = view.filter_col.map_or_else(
                || "全部列".to_string(),
                |c| format!("列 {}", col_index_to_excel_name(c)),
            );
            egui::ComboBox::from_id_salt(("gc_filter_col", active_idx))
                .width(76.0)
                .truncate()
                .selected_text(RichText::new(sel_label).size(11.6))
                .show_ui(&mut controls, |ui| {
                    changed |= ui
                        .selectable_value(&mut view.filter_col, None, "全部列")
                        .changed();
                    // Virtualize the list so columns beyond BL can be picked without
                    // allocating thousands of labels in large workbooks.
                    let height = ui.spacing().interact_size.y;
                    ScrollArea::vertical().max_height(180.0).show_rows(
                        ui,
                        height,
                        col_count,
                        |ui, range| {
                            for c in range {
                                let label = format!("列 {}", col_index_to_excel_name(c));
                                changed |= ui
                                    .selectable_value(&mut view.filter_col, Some(c), label)
                                    .changed();
                            }
                        },
                    );
                });
            let input_width = (controls.available_width() - 14.0).clamp(32.0, 196.0);
            Frame::NONE
                .fill(pal.surface_even)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(Margin::symmetric(6, 2))
                .show(&mut controls, |ui| {
                    let hint = if input_width < 128.0 {
                        "筛选"
                    } else {
                        "输入关键词筛选行"
                    };
                    changed |= ui
                        .add_sized(
                            [input_width, 18.0],
                            egui::TextEdit::singleline(&mut view.filter_text)
                                .frame(Frame::NONE)
                                .font(FontId::proportional(12.0))
                                .hint_text(hint),
                        )
                        .changed();
                });
            let mut status = format!("{vis_n} / {total_rows_raw} 行");
            if let Some((sc, dir)) = view.sort_col {
                let arrow = if dir == SortDir::Asc { "▲" } else { "▼" };
                status.push_str(&format!("  ·  {} {arrow}", col_index_to_excel_name(sc)));
            }
            let room = controls.available_rect_before_wrap();
            if room.width() >= 60.0 {
                ui_kit::text_line(&controls, room, &status, 11.6, pal.muted);
            }
            controls.response().on_hover_text(status);
            ui.allocate_rect(filter_rect, Sense::hover());

            if want_clear {
                self.clear_sort_and_filter(&ctx);
                self.ensure_view_fresh(active_idx);
            } else if changed {
                if let Some(v) = self.sheet_views.get_mut(&active_idx) {
                    v.view_dirty = true;
                }
                self.scroll_y = 0.0;
                self.target_scroll_y = 0.0;
                self.ensure_view_fresh(active_idx);
                ctx.request_repaint();
            }
            if want_close_bar {
                self.show_filter_bar = false;
            }
            top_after_bars = filter_rect.max.y;
        }

        // 2. Main 2D Virtualized Grid
        let grid_rect = Rect::from_min_max(
            Pos2::new(full_rect.min.x, top_after_bars),
            Pos2::new(
                full_rect.max.x,
                (full_rect.max.y - sheet_h).max(top_after_bars + 10.0),
            ),
        );
        self.last_viewport = grid_rect;
        self.render_grid(ui, grid_rect, theme, wheel);
        self.has_rendered = true;

        // 3. Bottom Sheet Tab Strip
        let mut switch_sheet_to: Option<usize> = None;
        if show_sheet_bar {
            let bar_rect = Rect::from_min_max(
                Pos2::new(full_rect.min.x, grid_rect.max.y),
                full_rect.max,
            );
            let bp = ui.painter_at(bar_rect);
            bp.rect_filled(bar_rect, 0.0, pal.tab_bar_bg);
            bp.hline(
                bar_rect.min.x..=bar_rect.max.x,
                bar_rect.min.y + 0.5,
                Stroke::new(1.0, pal.border),
            );

            ui.scope_builder(
                egui::UiBuilder::new().max_rect(bar_rect.shrink2(Vec2::new(8.0, 2.0))),
                |ui| {
                    // A normal 13 pt scrollbar would eat half the strip's height.
                    // Overlay a thin handle and reveal the current sheet only when
                    // switching sheets or resizing, so manual scrolling stays put.
                    let scroll = &mut ui.spacing_mut().scroll;
                    scroll.floating = true;
                    scroll.bar_width = 5.0;
                    scroll.floating_width = 2.0;
                    let active_id = ui.scope_id().with(("sheet_visible", &self.path));
                    let state = (self.active_sheet, bar_rect.width().round() as i32);
                    let reveal = ui.data_mut(|data| {
                        let previous = data.get_temp::<(usize, i32)>(active_id);
                        data.insert_temp(active_id, state);
                        previous != Some(state)
                    });
                    ScrollArea::horizontal()
                        .id_salt(("gc_sheet_tabs", &self.path))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                for (idx, meta) in self.metas.iter().enumerate() {
                                    let is_active = idx == self.active_sheet;
                                    let bg = if is_active {
                                        pal.tab_active_bg
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    let fg = if is_active { pal.accent } else { pal.muted };
                                    let stroke = if is_active {
                                        Stroke::new(1.0, pal.border)
                                    } else {
                                        Stroke::NONE
                                    };
                                    let btn = Frame::NONE
                                        .fill(bg)
                                        .stroke(stroke)
                                        .corner_radius(CornerRadius::same(5))
                                        .inner_margin(Margin::symmetric(10, 3))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(&meta.name)
                                                    .size(12.0)
                                                    .strong()
                                                    .color(fg),
                                            )
                                        });
                                    let resp = ui.interact(
                                        btn.response.rect,
                                        ui.scope_id().with(("sheet_tab", idx)),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ui.set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let underline_col = meta.tab_color.or_else(|| {
                                        if is_active { Some(pal.accent) } else { None }
                                    });
                                    if let Some(uc) = underline_col {
                                        ui.painter().line_segment(
                                            [
                                                Pos2::new(
                                                    btn.response.rect.min.x + 5.0,
                                                    btn.response.rect.max.y - 1.5,
                                                ),
                                                Pos2::new(
                                                    btn.response.rect.max.x - 5.0,
                                                    btn.response.rect.max.y - 1.5,
                                                ),
                                            ],
                                            Stroke::new(if is_active { 2.4 } else { 1.6 }, uc),
                                        );
                                    }
                                    if is_active && reveal {
                                        resp.scroll_to_me(None);
                                    }
                                    if resp.clicked() {
                                        switch_sheet_to = Some(idx);
                                    }
                                }
                            });
                        });
                },
            );
        }

        if let Some(next_idx) = switch_sheet_to {
            self.select_sheet(next_idx, &ctx);
        }
    }

    fn render_grid(&mut self, ui: &mut Ui, rect: Rect, theme: AppTheme, wheel: ModifierWheel) {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();
        let active_idx = self.active_sheet;
        let Some(wb) = self.workbook.clone() else {
            return;
        };
        let Some(sheet) = wb.sheets.get(active_idx) else {
            return;
        };
        let Some(meta) = self.metas.get(active_idx) else {
            return;
        };

        let is_transformed = self.has_active_sort_or_filter();
        let sort_state = self
            .sheet_views
            .get(&active_idx)
            .and_then(|v| v.sort_col);
        let display_rows: Vec<usize> = match self.sheet_views.get(&active_idx) {
            Some(v) if !v.visible_rows.is_empty() || !v.filter_text.trim().is_empty() => {
                v.visible_rows.clone()
            }
            _ => (0..meta.row_count).collect(),
        };
        let total_rows = display_rows.len();
        let col_count = meta.col_count;
        let freeze_rows = self.effective_freeze_rows(active_idx).min(total_rows);
        let scale = self.scale;
        let header_h = HEADER_HEIGHT * scale;
        let digit_len = meta.row_count.max(1).to_string().len();
        let gutter_w = ((digit_len as f32 * 8.5 + 22.0) * scale).max(GUTTER_MIN_W * scale);

        let widths = self
            .col_widths_override
            .entry(active_idx)
            .or_insert_with(|| meta.col_widths.clone());
        if widths.len() < col_count {
            widths.resize(col_count, 84.0);
        }

        let mut col_x_starts = Vec::with_capacity(col_count + 1);
        let mut acc_x = 0.0f32;
        for w in widths.iter().take(col_count) {
            col_x_starts.push(acc_x);
            acc_x += *w * scale;
        }
        col_x_starts.push(acc_x);
        let total_content_w = acc_x;

        let mut row_y_starts = Vec::with_capacity(total_rows + 1);
        let mut acc_y = 0.0f32;
        for &src_r in &display_rows {
            row_y_starts.push(acc_y);
            let h = meta.row_heights.get(src_r).copied().unwrap_or(22.0);
            acc_y += h * scale;
        }
        row_y_starts.push(acc_y);
        let total_content_h = acc_y;

        const SB_SIZE: f32 = 13.0;
        let has_vscroll = total_content_h > (rect.height() - header_h - SB_SIZE).max(1.0);
        let has_hscroll = total_content_w > (rect.width() - gutter_w - SB_SIZE).max(1.0);
        let sb_right = if has_vscroll { SB_SIZE } else { 0.0 };
        let sb_bottom = if has_hscroll { SB_SIZE } else { 0.0 };

        let data_view_rect = Rect::from_min_max(
            Pos2::new(rect.min.x, rect.min.y + header_h),
            Pos2::new(
                (rect.max.x - sb_right).max(rect.min.x + gutter_w + 16.0),
                (rect.max.y - sb_bottom).max(rect.min.y + header_h + 16.0),
            ),
        );
        let cells_rect = Rect::from_min_max(
            Pos2::new(rect.min.x + gutter_w, data_view_rect.min.y),
            data_view_rect.max,
        );
        let header_rect = Rect::from_min_max(
            Pos2::new(rect.min.x + gutter_w, rect.min.y),
            Pos2::new(data_view_rect.max.x, rect.min.y + header_h),
        );

        let max_scroll_y = (total_content_h - cells_rect.height() + 48.0).max(0.0);
        let max_scroll_x = (total_content_w - cells_rect.width() + 48.0).max(0.0);

        let vtrack = Rect::from_min_max(
            Pos2::new(data_view_rect.max.x, cells_rect.min.y),
            Pos2::new(rect.max.x, cells_rect.max.y),
        );
        let htrack = Rect::from_min_max(
            Pos2::new(cells_rect.min.x, data_view_rect.max.y),
            Pos2::new(cells_rect.max.x, rect.max.y),
        );

        let response = ui.allocate_rect(cells_rect, Sense::click_and_drag());
        if has_vscroll {
            let _ = ui.allocate_rect(vtrack, Sense::hover());
        }
        if has_hscroll {
            let _ = ui.allocate_rect(htrack, Sense::hover());
        }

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

        if has_vscroll && max_scroll_y > 1.0 && vtrack.height() > 24.0 {
            let pad = 2.0;
            let usable_h = (vtrack.height() - pad * 2.0).max(1.0);
            let ratio = (cells_rect.height() / total_content_h.max(1.0)).clamp(0.05, 1.0);
            let thumb_h = (usable_h * ratio).clamp(28.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let thumb_y =
                vtrack.min.y + pad + (self.scroll_y / max_scroll_y).clamp(0.0, 1.0) * travel;
            let vthumb = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new((SB_SIZE - 4.0).max(4.0), thumb_h),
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
                                self.scroll_y = f * max_scroll_y;
                                self.target_scroll_y = self.scroll_y;
                                self.dragging_vscroll = Some(grab);
                                self.last_scroll_time = Instant::now();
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
                        self.scroll_y = f * max_scroll_y;
                        self.target_scroll_y = self.scroll_y;
                        self.last_scroll_time = Instant::now();
                        ctx.request_repaint();
                    }
                } else {
                    self.dragging_vscroll = None;
                }
            }
        } else {
            self.dragging_vscroll = None;
        }

        if has_hscroll && max_scroll_x > 1.0 && htrack.width() > 36.0 {
            let pad = 2.0;
            let usable_w = (htrack.width() - pad * 2.0).max(1.0);
            let ratio = (cells_rect.width() / total_content_w.max(1.0)).clamp(0.05, 1.0);
            let thumb_w = (usable_w * ratio).clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let thumb_x =
                htrack.min.x + pad + (self.scroll_x / max_scroll_x).clamp(0.0, 1.0) * travel;
            let hthumb = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, (SB_SIZE - 4.0).max(4.0)),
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
                                self.scroll_x = f * max_scroll_x;
                                self.target_scroll_x = self.scroll_x;
                                self.dragging_hscroll = Some(grab);
                                self.last_scroll_time = Instant::now();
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
                        self.scroll_x = f * max_scroll_x;
                        self.target_scroll_x = self.scroll_x;
                        self.last_scroll_time = Instant::now();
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

        if ui.rect_contains_pointer(rect) {
            if wheel.zoom_delta.abs() > 0.1 {
                self.scale = (self.scale + wheel.zoom_delta * 0.0022).clamp(0.6, 2.4);
                ctx.request_repaint();
            }
            if wheel.horiz_delta.abs() > 0.1 {
                self.target_scroll_x =
                    (self.target_scroll_x - wheel.horiz_delta * 2.0).clamp(0.0, max_scroll_x);
                self.last_scroll_time = Instant::now();
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                self.target_scroll_y =
                    (self.target_scroll_y - wheel.vert_delta * 2.2).clamp(0.0, max_scroll_y);
                self.last_scroll_time = Instant::now();
                ctx.request_repaint();
            }
            let raw_scroll = ui.input(|i| i.smooth_scroll_delta);
            if (raw_scroll.y.abs() > 0.1 || raw_scroll.x.abs() > 0.1)
                && wheel.zoom_delta.abs() <= 0.1
                && wheel.horiz_delta.abs() <= 0.1
                && wheel.vert_delta.abs() <= 0.1
            {
                let shift = ui.input(|i| i.modifiers.shift);
                if shift && raw_scroll.x.abs() < 0.1 {
                    self.target_scroll_x =
                        (self.target_scroll_x - raw_scroll.y * 1.8).clamp(0.0, max_scroll_x);
                } else {
                    self.target_scroll_y =
                        (self.target_scroll_y - raw_scroll.y * 1.9).clamp(0.0, max_scroll_y);
                    self.target_scroll_x =
                        (self.target_scroll_x - raw_scroll.x * 1.8).clamp(0.0, max_scroll_x);
                }
                self.last_scroll_time = Instant::now();
                ctx.request_repaint();
            }
        }

        self.target_scroll_y = self.target_scroll_y.clamp(0.0, max_scroll_y);
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll_y);
        self.target_scroll_x = self.target_scroll_x.clamp(0.0, max_scroll_x);
        self.scroll_x = self.scroll_x.clamp(0.0, max_scroll_x);

        let mut want_sort_col: Option<usize> = None;
        let mut want_autofit_col: Option<usize> = None;
        if let Some(pos) = hover_pos {
            if self.resizing_col.is_none() && !scrollbar_busy && header_rect.contains(pos) {
                let mut near_edge = false;
                for ci in 0..col_count {
                    let edge_x = cells_rect.min.x + col_x_starts[ci + 1] - self.scroll_x;
                    if (pos.x - edge_x).abs() <= 5.0 {
                        near_edge = true;
                        ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
                        if primary_pressed {
                            let is_dbl = self
                                .last_header_click
                                .is_some_and(|(prev_c, t)| prev_c == ci && t.elapsed() < Duration::from_millis(360));
                            self.last_header_click = Some((ci, Instant::now()));
                            if is_dbl {
                                want_autofit_col = Some(ci);
                            } else {
                                let cur_w = self
                                    .col_widths_override
                                    .get(&active_idx)
                                    .and_then(|v| v.get(ci))
                                    .copied()
                                    .unwrap_or(84.0);
                                self.resizing_col = Some((ci, pos.x, cur_w));
                            }
                        }
                        break;
                    }
                }
                if !near_edge {
                    ui.set_cursor_icon(CursorIcon::PointingHand);
                    if primary_pressed {
                        let rx = pos.x - cells_rect.min.x + self.scroll_x;
                        let clicked_col = match col_x_starts.binary_search_by(|v| v.total_cmp(&rx)) {
                            Ok(i) => i.min(col_count.saturating_sub(1)),
                            Err(i) => i.saturating_sub(1).min(col_count.saturating_sub(1)),
                        };
                        want_sort_col = Some(clicked_col);
                    }
                }
            }
        }
        if let Some((ci, start_x, start_w)) = self.resizing_col {
            ui.set_cursor_icon(CursorIcon::ResizeHorizontal);
            if primary_down {
                if let Some(pos) = interact_pos {
                    if let Some(v) = self.col_widths_override.get_mut(&active_idx) {
                        if let Some(slot) = v.get_mut(ci) {
                            *slot = (start_w + (pos.x - start_x) / scale).clamp(MIN_COL_W, 900.0);
                        }
                    }
                    ctx.request_repaint();
                }
            } else {
                self.resizing_col = None;
            }
        }

        if self.resizing_col.is_none() && !scrollbar_busy {
            let coord_at = |p: Pos2| -> Option<CellCoord> {
                if !cells_rect.contains(p) || total_rows == 0 || col_count == 0 {
                    return None;
                }
                let ry = p.y - cells_rect.min.y + self.scroll_y;
                let row = match row_y_starts.binary_search_by(|v| v.total_cmp(&ry)) {
                    Ok(i) => i.min(total_rows.saturating_sub(1)),
                    Err(i) => i.saturating_sub(1).min(total_rows.saturating_sub(1)),
                };
                let rx = p.x - cells_rect.min.x + self.scroll_x;
                let col = match col_x_starts.binary_search_by(|v| v.total_cmp(&rx)) {
                    Ok(i) => i.min(col_count.saturating_sub(1)),
                    Err(i) => i.saturating_sub(1).min(col_count.saturating_sub(1)),
                };
                Some(CellCoord { row, col })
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
                        let src_r = display_rows.get(c.row).copied().unwrap_or(c.row);
                        self.row_jump_input = (src_r + 1).to_string();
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
                        let src_r = display_rows.get(c.row).copied().unwrap_or(c.row);
                        self.row_jump_input = (src_r + 1).to_string();
                    }
                }
            }
        }

        let vis_y0 = self.scroll_y;
        let vis_y1 = self.scroll_y + cells_rect.height();
        let first_row = match row_y_starts.binary_search_by(|v| v.total_cmp(&vis_y0)) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
        .min(total_rows);
        let mut vis_rows = Vec::new();
        for r in first_row..total_rows {
            if row_y_starts[r] > vis_y1 + 2.0 {
                break;
            }
            if row_y_starts[r + 1] > row_y_starts[r] {
                vis_rows.push(r);
            }
        }

        let vis_x0 = self.scroll_x;
        let vis_x1 = self.scroll_x + cells_rect.width();
        let first_col = match col_x_starts.binary_search_by(|v| v.total_cmp(&vis_x0)) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
        .min(col_count);
        let mut vis_cols = Vec::new();
        for ci in first_col..col_count {
            if col_x_starts[ci] > vis_x1 + 2.0 {
                break;
            }
            if col_x_starts[ci + 1] > col_x_starts[ci] {
                vis_cols.push(ci);
            }
        }

        let sel_bounds = self.selection_bounds();
        let hit_bg = Color32::from_rgba_unmultiplied(250, 204, 21, 95);
        let active_hit_bg = Color32::from_rgba_unmultiplied(249, 115, 22, 145);

        let cell_painter = ui.painter_at(cells_rect);
        cell_painter.rect_filled(cells_rect, 0.0, pal.surface_even);

        let paint_cell_block = |painter: &egui::Painter,
                                disp_r: usize,
                                src_r: usize,
                                ci: usize,
                                cr: Rect,
                                clip_bounds: Rect| {
            let cell_opt = sheet.cell(CellRef::new(src_r as u32, ci as u32));
            let style = cell_opt
                .map(|c| wb.styles.get(c.style))
                .unwrap_or_else(|| wb.styles.get(gridcraft_model::StyleId::DEFAULT));

            let explicit_fill = if style.fill.pattern == PatternType::Solid {
                gc_color_to_egui(style.fill.fg, &wb.theme)
            } else {
                None
            };
            if let Some(bg) = explicit_fill {
                painter.rect_filled(cr, 0.0, bg);
            } else if disp_r % 2 == 1 {
                painter.rect_filled(cr, 0.0, pal.surface_odd);
            }

            if !self.search_hits.is_empty() {
                let pos = self
                    .search_hits
                    .partition_point(|h| (h.row, h.col) < (src_r, ci));
                if let Some(h) = self.search_hits.get(pos) {
                    if h.row == src_r && h.col == ci {
                        painter.rect_filled(
                            cr,
                            0.0,
                            if pos == self.active_hit {
                                active_hit_bg
                            } else {
                                hit_bg
                            },
                        );
                    }
                }
            }

            if let Some((sr0, sr1, sc0, sc1)) = sel_bounds {
                if disp_r >= sr0 && disp_r <= sr1 && ci >= sc0 && ci <= sc1 {
                    painter.rect_filled(cr, 0.0, pal.selection_bg);
                    if disp_r == sr0 && disp_r == sr1 && ci == sc0 && ci == sc1 {
                        painter.rect_stroke(
                            cr.shrink(0.5),
                            0.0,
                            Stroke::new(1.6, pal.accent),
                            StrokeKind::Inside,
                        );
                    }
                }
            }

            if sheet.show_gridlines {
                painter.hline(
                    cr.min.x..=cr.max.x,
                    cr.max.y,
                    Stroke::new(1.0, pal.border.linear_multiply(0.65)),
                );
                painter.vline(
                    cr.max.x,
                    cr.min.y..=cr.max.y,
                    Stroke::new(1.0, pal.border.linear_multiply(0.65)),
                );
            }
            let draw_border = |line: &gridcraft_model::BorderLine, a: Pos2, b: Pos2| {
                if line.style != BorderStyle::None {
                    let col = gc_color_to_egui(line.color, &wb.theme).unwrap_or(pal.text);
                    painter.line_segment([a, b], Stroke::new(line.style.width().min(2.5), col));
                }
            };
            draw_border(&style.borders.top, cr.left_top(), cr.right_top());
            draw_border(&style.borders.bottom, cr.left_bottom(), cr.right_bottom());
            draw_border(&style.borders.left, cr.left_top(), cr.left_bottom());
            draw_border(&style.borders.right, cr.right_top(), cr.right_bottom());

            if let Some(cell) = cell_opt {
                let (val, numfmt_col, is_numeric) = format_cell_display(&cell.value, style, &wb);
                if !val.is_empty() {
                    let mut fg = numfmt_col
                        .or_else(|| gc_color_to_egui(style.font.color, &wb.theme))
                        .unwrap_or(pal.text);
                    if let Some(bg) = explicit_fill {
                        let bg_luma =
                            0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
                        let fg_luma =
                            0.299 * fg.r() as f32 + 0.587 * fg.g() as f32 + 0.114 * fg.b() as f32;
                        if (bg_luma - fg_luma).abs() < 48.0 {
                            fg = if bg_luma > 128.0 {
                                Color32::from_rgb(24, 28, 36)
                            } else {
                                Color32::from_rgb(240, 244, 250)
                            };
                        }
                    } else if theme.is_dark() {
                        let fg_luma =
                            0.299 * fg.r() as f32 + 0.587 * fg.g() as f32 + 0.114 * fg.b() as f32;
                        if fg_luma < 56.0 {
                            fg = pal.text;
                        }
                    }

                    let pt = (style.font.size.clamp(8.0, 26.0) * 1.12 * scale).clamp(9.0, 32.0);
                    let font = if is_numeric {
                        FontId::monospace(pt)
                    } else {
                        FontId::proportional(if style.font.bold { pt * 1.03 } else { pt })
                    };
                    let display: std::borrow::Cow<'_, str> =
                        if val.contains('\n') || val.contains('\r') {
                            std::borrow::Cow::Owned(val.replace(['\r', '\n'], " "))
                        } else {
                            std::borrow::Cow::Borrowed(val.as_str())
                        };

                    let (anchor_pos, align2) = match style.align.h {
                        HAlign::Center | HAlign::CenterAcross => {
                            (Pos2::new(cr.center().x, cr.center().y), Align2::CENTER_CENTER)
                        }
                        HAlign::Right => (
                            Pos2::new(cr.max.x - 7.0, cr.center().y),
                            Align2::RIGHT_CENTER,
                        ),
                        HAlign::General if is_numeric => (
                            Pos2::new(cr.max.x - 7.0, cr.center().y),
                            Align2::RIGHT_CENTER,
                        ),
                        _ => (
                            Pos2::new(cr.min.x + 7.0, cr.center().y),
                            Align2::LEFT_CENTER,
                        ),
                    };

                    let clipped = ui.painter_at(cr.intersect(clip_bounds));
                    clipped.text(anchor_pos, align2, display.as_ref(), font, fg);
                }
            }
        };

        if total_rows == 0 {
            cell_painter.text(
                cells_rect.center(),
                Align2::CENTER_CENTER,
                if is_transformed {
                    "没有符合筛选条件的数据行"
                } else {
                    "当前工作表为空"
                },
                FontId::proportional(13.5),
                pal.muted,
            );
        } else {
            let mut drawn_merges: HashSet<(u32, u32)> = HashSet::new();
            for &r in &vis_rows {
                let src_r = display_rows[r];
                let y0 = cells_rect.min.y + row_y_starts[r] - self.scroll_y;
                let rh = row_y_starts[r + 1] - row_y_starts[r];
                for &ci in &vis_cols {
                    if !is_transformed {
                        if let Some(&mr) = meta.merge_map.get(&(src_r as u32, ci as u32)) {
                            let key = (mr.start.row, mr.start.col);
                            if !drawn_merges.insert(key) {
                                continue;
                            }
                            let mr_r0 = mr.start.row as usize;
                            let mr_r1 = (mr.end.row as usize + 1).min(total_rows);
                            let mr_c0 = mr.start.col as usize;
                            let mr_c1 = (mr.end.col as usize + 1).min(col_count);
                            let mx0 = cells_rect.min.x + col_x_starts[mr_c0] - self.scroll_x;
                            let mx1 = cells_rect.min.x + col_x_starts[mr_c1] - self.scroll_x;
                            let my0 = cells_rect.min.y + row_y_starts[mr_r0] - self.scroll_y;
                            let my1 = cells_rect.min.y + row_y_starts[mr_r1] - self.scroll_y;
                            let mcr = Rect::from_min_max(Pos2::new(mx0, my0), Pos2::new(mx1, my1));
                            paint_cell_block(&cell_painter, mr_r0, mr_r0, mr_c0, mcr, cells_rect);
                            continue;
                        }
                    }
                    let x0 = cells_rect.min.x + col_x_starts[ci] - self.scroll_x;
                    let cw = col_x_starts[ci + 1] - col_x_starts[ci];
                    let cr = Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(cw, rh));
                    paint_cell_block(&cell_painter, r, src_r, ci, cr, cells_rect);
                }
            }

            if freeze_rows > 0 && self.scroll_y > 0.5 {
                let f_h = row_y_starts[freeze_rows].min(cells_rect.height() * 0.45);
                let frozen_rect =
                    Rect::from_min_size(cells_rect.min, Vec2::new(cells_rect.width(), f_h));
                let fp = ui.painter_at(frozen_rect);
                fp.rect_filled(frozen_rect, 0.0, pal.header_bg);
                for r in 0..freeze_rows {
                    let src_r = display_rows[r];
                    let y0 = cells_rect.min.y + row_y_starts[r];
                    let rh = row_y_starts[r + 1] - row_y_starts[r];
                    for &ci in &vis_cols {
                        let x0 = cells_rect.min.x + col_x_starts[ci] - self.scroll_x;
                        let cw = col_x_starts[ci + 1] - col_x_starts[ci];
                        let cr = Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(cw, rh));
                        paint_cell_block(&fp, r, src_r, ci, cr, frozen_rect);
                    }
                }
                cell_painter.hline(
                    frozen_rect.min.x..=frozen_rect.max.x,
                    frozen_rect.max.y,
                    Stroke::new(1.8, pal.accent.gamma_multiply(0.75)),
                );
            }
        }

        let gutter_rect = Rect::from_min_max(
            Pos2::new(rect.min.x, data_view_rect.min.y),
            Pos2::new(rect.min.x + gutter_w, data_view_rect.max.y),
        );
        let gp = ui.painter_at(gutter_rect);
        gp.rect_filled(gutter_rect, 0.0, pal.sidebar_bg);
        for &r in &vis_rows {
            let src_r = display_rows[r];
            let y0 = gutter_rect.min.y + row_y_starts[r] - self.scroll_y;
            let rh = row_y_starts[r + 1] - row_y_starts[r];
            gp.text(
                Pos2::new(gutter_rect.max.x - 8.0, y0 + rh * 0.5),
                Align2::RIGHT_CENTER,
                (src_r + 1).to_string(),
                FontId::monospace((11.5 * scale).clamp(8.5, 24.0)),
                pal.muted,
            );
            gp.hline(
                gutter_rect.min.x..=gutter_rect.max.x,
                y0 + rh,
                Stroke::new(1.0, pal.border),
            );
        }
        if freeze_rows > 0 && self.scroll_y > 0.5 && total_rows >= freeze_rows {
            let f_h = row_y_starts[freeze_rows].min(gutter_rect.height() * 0.45);
            let fg_r = Rect::from_min_size(gutter_rect.min, Vec2::new(gutter_w, f_h));
            let fgp = ui.painter_at(fg_r);
            fgp.rect_filled(fg_r, 0.0, pal.header_bg);
            for r in 0..freeze_rows {
                let src_r = display_rows[r];
                let y0 = gutter_rect.min.y + row_y_starts[r];
                let rh = row_y_starts[r + 1] - row_y_starts[r];
                fgp.text(
                    Pos2::new(gutter_rect.max.x - 8.0, y0 + rh * 0.5),
                    Align2::RIGHT_CENTER,
                    (src_r + 1).to_string(),
                    FontId::monospace((11.5 * scale).clamp(8.5, 24.0)),
                    pal.accent,
                );
                fgp.hline(
                    gutter_rect.min.x..=gutter_rect.max.x,
                    y0 + rh,
                    Stroke::new(1.0, pal.border),
                );
            }
            gp.hline(
                gutter_rect.min.x..=gutter_rect.max.x,
                fg_r.max.y,
                Stroke::new(1.8, pal.accent.gamma_multiply(0.75)),
            );
        }
        gp.vline(
            gutter_rect.max.x - 0.5,
            gutter_rect.min.y..=gutter_rect.max.y,
            Stroke::new(1.0, pal.border),
        );

        let corner_rect = Rect::from_min_size(rect.min, Vec2::new(gutter_w, header_h));
        let full_painter = ui.painter_at(rect);
        full_painter.rect_filled(corner_rect, 0.0, pal.header_bg);
        full_painter.text(
            corner_rect.center(),
            Align2::CENTER_CENTER,
            "#",
            FontId::proportional((12.2 * scale).clamp(9.5, 26.0)),
            pal.muted,
        );
        full_painter.rect_stroke(
            corner_rect,
            0.0,
            Stroke::new(1.0, pal.border),
            StrokeKind::Inside,
        );

        let hp = ui.painter_at(header_rect);
        hp.rect_filled(header_rect, 0.0, pal.header_bg);
        let font_header = FontId::proportional((12.2 * scale).clamp(9.5, 26.0));
        for &ci in &vis_cols {
            let x0 = cells_rect.min.x + col_x_starts[ci] - self.scroll_x;
            let cw = col_x_starts[ci + 1] - col_x_starts[ci];
            let hr = Rect::from_min_size(Pos2::new(x0, header_rect.min.y), Vec2::new(cw, header_h));
            let sort_glyph = match sort_state {
                Some((sc, SortDir::Asc)) if sc == ci => " ▲",
                Some((sc, SortDir::Desc)) if sc == ci => " ▼",
                _ => "",
            };
            let col_name = format!("{}{}", col_index_to_excel_name(ci), sort_glyph);
            let is_sorted = sort_state.is_some_and(|(sc, _)| sc == ci);
            let is_sel_col = sel_bounds.is_some_and(|(_, _, c0, c1)| ci >= c0 && ci <= c1);
            if is_sorted || is_sel_col {
                hp.rect_filled(hr, 0.0, pal.active_pill_bg);
            }
            hp.text(
                hr.center(),
                Align2::CENTER_CENTER,
                col_name,
                font_header.clone(),
                if is_sorted || is_sel_col {
                    pal.accent
                } else {
                    pal.text
                },
            );
            hp.vline(
                hr.max.x,
                header_rect.min.y..=header_rect.max.y,
                Stroke::new(1.0, pal.border),
            );
        }
        hp.hline(
            header_rect.min.x..=header_rect.max.x,
            header_rect.max.y - 0.5,
            Stroke::new(1.0, pal.border),
        );

        let scroll_active = self.last_scroll_time.elapsed() < Duration::from_millis(900);
        if has_vscroll && max_scroll_y > 1.0 && vtrack.height() > 24.0 {
            full_painter.rect_filled(vtrack, 0.0, pal.sidebar_bg);
            full_painter.vline(
                vtrack.min.x + 0.5,
                vtrack.min.y..=vtrack.max.y,
                Stroke::new(1.0, pal.border),
            );
            let pad = 2.0;
            let usable_h = (vtrack.height() - pad * 2.0).max(1.0);
            let ratio = (cells_rect.height() / total_content_h.max(1.0)).clamp(0.05, 1.0);
            let thumb_h = (usable_h * ratio).clamp(28.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let thumb_y =
                vtrack.min.y + pad + (self.scroll_y / max_scroll_y).clamp(0.0, 1.0) * travel;
            let thumb_r = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new((SB_SIZE - 4.0).max(4.0), thumb_h),
            );
            let vcol = if self.dragging_vscroll.is_some() {
                pal.accent
            } else if hovering_vscroll || scroll_active {
                pal.muted.gamma_multiply(0.95)
            } else {
                pal.muted.gamma_multiply(0.70)
            };
            full_painter.rect_filled(thumb_r, CornerRadius::same(4), vcol);

            if self.dragging_vscroll.is_some() {
                let top_src = vis_rows
                    .first()
                    .and_then(|&dr| display_rows.get(dr).copied())
                    .unwrap_or(0);
                let pill_text = format!("第 {} 行", top_src + 1);
                let pill_w = (pill_text.chars().count() as f32 * 8.5 + 18.0).max(74.0);
                let py = thumb_r
                    .center()
                    .y
                    .clamp(cells_rect.min.y + 18.0, cells_rect.max.y - 18.0);
                let pill_r = Rect::from_center_size(
                    Pos2::new(vtrack.min.x - pill_w * 0.5 - 8.0, py),
                    Vec2::new(pill_w, 24.0),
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
                    FontId::proportional(11.6),
                    pal.text,
                );
            }
        }
        if has_hscroll && max_scroll_x > 1.0 && htrack.width() > 36.0 {
            let h_gutter = Rect::from_min_max(
                Pos2::new(rect.min.x, htrack.min.y),
                Pos2::new(htrack.min.x, rect.max.y),
            );
            full_painter.rect_filled(h_gutter, 0.0, pal.sidebar_bg);
            full_painter.rect_filled(htrack, 0.0, pal.sidebar_bg);
            full_painter.hline(
                rect.min.x..=htrack.max.x,
                htrack.min.y + 0.5,
                Stroke::new(1.0, pal.border),
            );
            let pad = 2.0;
            let usable_w = (htrack.width() - pad * 2.0).max(1.0);
            let ratio = (cells_rect.width() / total_content_w.max(1.0)).clamp(0.05, 1.0);
            let thumb_w = (usable_w * ratio).clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let thumb_x =
                htrack.min.x + pad + (self.scroll_x / max_scroll_x).clamp(0.0, 1.0) * travel;
            let thumb_r = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, (SB_SIZE - 4.0).max(4.0)),
            );
            let hcol = if self.dragging_hscroll.is_some() {
                pal.accent
            } else if hovering_hscroll || scroll_active {
                pal.muted.gamma_multiply(0.95)
            } else {
                pal.muted.gamma_multiply(0.70)
            };
            full_painter.rect_filled(thumb_r, CornerRadius::same(4), hcol);

            if self.dragging_hscroll.is_some() {
                let left_ci = vis_cols.first().copied().unwrap_or(0);
                let pill_text = format!("列 {}", col_index_to_excel_name(left_ci));
                let pill_w = (pill_text.chars().count() as f32 * 8.5 + 18.0).max(58.0);
                let px = thumb_r
                    .center()
                    .x
                    .clamp(cells_rect.min.x + 34.0, cells_rect.max.x - 34.0);
                let pill_r = Rect::from_center_size(
                    Pos2::new(px, htrack.min.y - 18.0),
                    Vec2::new(pill_w, 24.0),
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
                    FontId::proportional(11.6),
                    pal.text,
                );
            }
        }
        if has_vscroll && has_hscroll {
            let sb_corner = Rect::from_min_max(
                Pos2::new(data_view_rect.max.x, data_view_rect.max.y),
                rect.max,
            );
            full_painter.rect_filled(sb_corner, 0.0, pal.sidebar_bg);
        }

        // Right-click context menu on Spreadsheet grid
        let active_col_for_menu = self.sel_anchor.map(|c| c.col).unwrap_or(0);
        let frozen_now = freeze_rows > 0;
        let mut ctx_action: Option<u8> = None;
        response.context_menu(|ui| {
            ui.set_min_width(184.0);
            if ui.button("复制选中区域 (Ctrl+C)").clicked() {
                ctx_action = Some(1);
                ui.close();
            }
            if ui.button("含首行复制 (Ctrl+Shift+C)").clicked() {
                ctx_action = Some(2);
                ui.close();
            }
            ui.separator();
            let col_lbl = col_index_to_excel_name(active_col_for_menu);
            if ui.button(format!("按列 {} 升序排列 ▲", col_lbl)).clicked() {
                ctx_action = Some(3);
                ui.close();
            }
            if ui.button(format!("按列 {} 降序排列 ▼", col_lbl)).clicked() {
                ctx_action = Some(4);
                ui.close();
            }
            if ui.button(format!("筛选列 {}…", col_lbl)).clicked() {
                ctx_action = Some(5);
                ui.close();
            }
            if is_transformed && ui.button("恢复原始顺序并清除筛选").clicked() {
                ctx_action = Some(6);
                ui.close();
            }
            ui.separator();
            if ui
                .button(if frozen_now {
                    "取消冻结首行"
                } else {
                    "冻结首行"
                })
                .clicked()
            {
                ctx_action = Some(7);
                ui.close();
            }
            if ui.button("自适应所有列宽").clicked() {
                ctx_action = Some(8);
                ui.close();
            }
            if ui.button("导出当前工作表为 CSV / TSV…").clicked() {
                ctx_action = Some(9);
                ui.close();
            }
        });

        if let Some(ci) = want_autofit_col {
            self.auto_fit_column(ci, &ctx);
        } else if let Some(ci) = want_sort_col {
            self.toggle_sort_column(ci, &ctx);
        }

        match ctx_action {
            Some(1) => {
                if let Some(txt) = self.selected_text() {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(txt.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(txt);
                    }
                    self.pending_toast = Some("已复制选中单元格".to_string());
                }
            }
            Some(2) => {
                if let Some(txt) = self.selected_text_with_headers() {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(txt.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(txt);
                    }
                    self.pending_toast = Some("已含首行复制选区".to_string());
                }
            }
            Some(3) => self.set_sort_column(Some((active_col_for_menu, SortDir::Asc)), &ctx),
            Some(4) => self.set_sort_column(Some((active_col_for_menu, SortDir::Desc)), &ctx),
            Some(5) => {
                self.show_filter_bar = true;
                let v = self.sheet_views.entry(active_idx).or_default();
                v.filter_col = Some(active_col_for_menu);
                v.view_dirty = true;
                ctx.request_repaint();
            }
            Some(6) => self.clear_sort_and_filter(&ctx),
            Some(7) => self.toggle_freeze_top_row(&ctx),
            Some(8) => self.auto_fit_all_columns(&ctx),
            Some(9) => {
                if let Some(msg) = self.export_current_sheet_csv() {
                    self.pending_toast = Some(msg);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn excel_column_letters_are_exact() {
        assert_eq!(col_index_to_excel_name(0), "A");
        assert_eq!(col_index_to_excel_name(25), "Z");
        assert_eq!(col_index_to_excel_name(26), "AA");
        assert_eq!(col_index_to_excel_name(27), "AB");
        assert_eq!(col_index_to_excel_name(701), "ZZ");
        assert_eq!(col_index_to_excel_name(702), "AAA");
    }

    #[test]
    fn gridcraft_reads_multisheet_xlsx_with_numfmt() {
        let dir = std::env::temp_dir().join(format!("peekview_gc_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.xlsx");
        {
            let f = std::fs::File::create(&path).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opt = SimpleFileOptions::default();

            z.start_file("[Content_Types].xml", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#,
            )
            .unwrap();
            z.start_file("_rels/.rels", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
            )
            .unwrap();
            z.start_file("xl/workbook.xml", opt).unwrap();
            z.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="实验结果" sheetId="1" r:id="rId1"/>
    <sheet name="Summary" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#
                    .as_bytes(),
            )
            .unwrap();
            z.start_file("xl/_rels/workbook.xml.rels", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#,
            )
            .unwrap();
            z.start_file("xl/worksheets/sheet1.xml", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>Gene</t></is></c><c r="B1" t="inlineStr"><is><t>Log2FC</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>TP53</t></is></c><c r="B2"><v>2.45</v></c></row>
  </sheetData>
</worksheet>"#,
            )
            .unwrap();
            z.start_file("xl/worksheets/sheet2.xml", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>Total</t></is></c><c r="B1"><v>100</v></c></row>
  </sheetData>
</worksheet>"#,
            )
            .unwrap();
            z.finish().unwrap();
        }

        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let (wb, fmt) = load_workbook_bytes(&path, &bytes).expect("gridcraft load");
        assert_eq!(fmt, "XLSX");
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(wb.sheets[0].name, "实验结果");
        let st = wb.styles.get(gridcraft_model::StyleId::DEFAULT);
        let (gene, _, _) = format_cell_display(&wb.sheets[0].value(CellRef::new(1, 0)), st, &wb);
        let (fc, _, num) = format_cell_display(&wb.sheets[0].value(CellRef::new(1, 1)), st, &wb);
        assert_eq!(gene, "TP53");
        assert_eq!(fc, "2.45");
        assert!(num);
    }

    fn sample_workbook() -> SpreadsheetViewer {
        let mut wb = Workbook::new();
        {
            let sheet = Arc::make_mut(&mut wb.sheets[0]);
            sheet.set_value(CellRef::new(0, 0), Value::Text("Sample".into()));
            sheet.set_value(CellRef::new(0, 1), Value::Text("Depth".into()));
            sheet.set_value(CellRef::new(1, 0), Value::Text("S10".into()));
            sheet.set_value(CellRef::new(1, 1), Value::Number(30.0));
            sheet.set_value(CellRef::new(2, 0), Value::Text("S2".into()));
            sheet.set_value(CellRef::new(2, 1), Value::Number(10.0));
            sheet.set_value(CellRef::new(3, 0), Value::Text("S3".into()));
            sheet.set_value(CellRef::new(3, 1), Value::Number(20.0));
            sheet.set_value(CellRef::new(4, 0), Value::Text("BlankDepth".into()));
        }
        let meta = build_sheet_meta(&wb.sheets[0], &wb);
        let (_tx, evt_rx) = unbounded();
        SpreadsheetViewer {
            path: PathBuf::from("test.xlsx"),
            file_size: 128,
            error: None,
            has_rendered: true,
            scale: 1.0,
            row_jump_input: "1".to_string(),
            show_filter_bar: false,
            loading: false,
            format_label: "XLSX",
            workbook: Some(Arc::new(wb)),
            metas: vec![meta],
            active_sheet: 0,
            sheet_views: HashMap::new(),
            pending_toast: None,
            last_header_click: None,
            evt_rx,
            cancel: Arc::new(AtomicBool::new(false)),
            col_widths_override: HashMap::new(),
            resizing_col: None,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            dragging_hscroll: None,
            dragging_vscroll: None,
            last_viewport: Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0)),
            sel_anchor: None,
            sel_focus: None,
            is_dragging_sel: false,
            search_hits: Vec::new(),
            active_hit: 0,
            last_search_query: String::new(),
            last_search_case: false,
            last_search_sheet: None,
            last_scroll_time: Instant::now(),
        }
    }

    #[test]
    fn compact_filter_can_fold_and_hidden_rows_do_not_redirect_jumps() {
        let ctx = Context::default();
        let mut viewer = sample_workbook();
        let view = viewer.sheet_views.entry(0).or_default();
        view.filter_text = "s2".to_string();
        view.view_dirty = true;
        viewer.toggle_filter_bar(&ctx);
        viewer.jump_to_row(2, &ctx);
        assert!(viewer.sel_anchor.is_none());
        assert!(viewer.take_pending_toast().is_some());
        viewer.jump_to_row(3, &ctx);
        assert_eq!(viewer.sel_anchor.unwrap().row, 1);
        let render = |v: &mut SpreadsheetViewer| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(220.0, 242.0))),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                v.ui(
                    ui,
                    AppTheme::Dark,
                    &mut SearchState::default(),
                    ModifierWheel::default(),
                );
                assert!(ui.min_rect().width() <= 220.5);
            })
            .textures_delta
            .clear();
        };
        render(&mut viewer);
        assert_eq!(viewer.last_viewport.top(), PREVIEW_BAR_H + FILTER_BAR_H);
        viewer.toggle_filter_bar(&ctx);
        render(&mut viewer);
        assert_eq!(viewer.last_viewport.top(), PREVIEW_BAR_H);
        assert_eq!(viewer.visible_row_count(0), 2);
    }

    #[test]
    fn spreadsheet_sort_filter_and_numeric_summary() {
        let mut v = sample_workbook();
        // Numeric ascending sort on column B: header row 0 stays pinned; numbers 10, 20, 30; blank row 4 last
        let sv = v.sheet_views.entry(0).or_default();
        sv.sort_col = Some((1, SortDir::Asc));
        sv.view_dirty = true;
        v.ensure_view_fresh(0);
        assert_eq!(v.sheet_views[&0].visible_rows, vec![0, 2, 3, 1, 4]);

        // Filter on column A for "s2" -> header row 0 pinned + row 2
        let sv = v.sheet_views.entry(0).or_default();
        sv.filter_col = Some(0);
        sv.filter_text = "s2".to_string();
        sv.view_dirty = true;
        v.ensure_view_fresh(0);
        assert_eq!(v.sheet_views[&0].visible_rows, vec![0, 2]);

        // Clear filter and verify selection numeric summary over rows 1..=3 col 1 (10 + 20 + 30 = 60, avg 20)
        let sv = v.sheet_views.entry(0).or_default();
        sv.filter_text.clear();
        sv.filter_col = None;
        sv.view_dirty = true;
        v.ensure_view_fresh(0);
        v.sel_anchor = Some(CellCoord { row: 1, col: 1 });
        v.sel_focus = Some(CellCoord { row: 3, col: 1 });
        let summary = v.selection_numeric_summary().expect("summary");
        assert!(summary.contains("求和 60.0000"), "got: {}", summary);
        assert!(summary.contains("均值 20.0000"), "got: {}", summary);
    }
}
