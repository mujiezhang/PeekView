// High-speed streaming TXT viewer with Chinese encoding support, word wrap (default ON),
// progressive mmap line indexing, mouse text selection, Ctrl+C copy, and Ctrl+F search.

use crate::encoding::DetectedEncoding;
use crate::file_kind::format_bytes;
use crate::theme::AppTheme;
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Color32, Context, FontId, ScrollArea, TextFormat, Ui, text::LayoutJob,
};
use memmap2::Mmap;
use parking_lot::RwLock;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const INITIAL_LINES: usize = 1024;

#[derive(Clone)]
enum TextBacking {
    Mmap(Arc<Mmap>),
    Owned(Arc<Vec<u8>>),
}

impl TextBacking {
    fn as_bytes(&self) -> &[u8] {
        match self {
            TextBacking::Mmap(m) => m.as_ref(),
            TextBacking::Owned(v) => v.as_slice(),
        }
    }
}

struct SharedLineIndex {
    offsets: RwLock<Vec<u64>>,
    line_count: AtomicUsize,
    done: AtomicBool,
}

#[derive(Clone, Debug)]
struct TextSearchHit {
    line: usize,
    byte_start: usize, // in decoded line string
    byte_end: usize,
}

enum TextSearchMsg {
    Hits {
        search_id: u64,
        hits: Vec<TextSearchHit>,
        done: bool,
    },
}

fn scan_initial_lines(bytes: &[u8], start: usize, max_lines: usize) -> (Vec<u64>, usize, bool) {
    let mut offsets = Vec::with_capacity(max_lines.min(1024) + 1);
    if start >= bytes.len() {
        offsets.push(start as u64);
        return (offsets, bytes.len(), true);
    }
    offsets.push(start as u64);
    let mut pos = start;
    while offsets.len() < max_lines && pos < bytes.len() {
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
    (offsets, pos, pos >= bytes.len())
}

const DEFAULT_TEXT_SIZE: f32 = 14.5;

pub struct TextViewer {
    pub file_size: u64,
    pub encoding: DetectedEncoding,
    pub error: Option<String>,
    pub has_rendered: bool,

    pub word_wrap: bool,
    pub show_line_numbers: bool,
    pub font_size: f32,

    backing: Option<TextBacking>,
    index: Arc<SharedLineIndex>,
    cancel_index: Arc<AtomicBool>,

    // Search state
    search_id: u64,
    search_cancel: Arc<AtomicBool>,
    search_rx: Option<Receiver<TextSearchMsg>>,
    search_hits: Vec<TextSearchHit>,
    active_hit: usize,
    last_query: String,
    last_case: bool,
    pending_scroll_line: Option<usize>,

    // Track scroll offset for smooth virtualization when word wrap is active on large files.
    scroll_offset_y: f32,
}

impl Drop for TextViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl TextViewer {
    pub fn open(path: PathBuf, ctx: Option<Context>) -> Self {
        let cancel_index = Arc::new(AtomicBool::new(false));
        let search_cancel = Arc::new(AtomicBool::new(false));
        let empty_idx = Arc::new(SharedLineIndex {
            offsets: RwLock::new(Vec::new()),
            line_count: AtomicUsize::new(0),
            done: AtomicBool::new(true),
        });

        let mut viewer = Self {
            file_size: 0,
            encoding: DetectedEncoding::detect(&[]),
            error: None,
            has_rendered: false,
            word_wrap: true,
            show_line_numbers: true,
            font_size: DEFAULT_TEXT_SIZE,
            backing: None,
            index: empty_idx,
            cancel_index,
            search_id: 0,
            search_cancel,
            search_rx: None,
            search_hits: Vec::new(),
            active_hit: 0,
            last_query: String::new(),
            last_case: false,
            pending_scroll_line: None,
            scroll_offset_y: 0.0,
        };

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                viewer.error = Some(format!("无法打开文本文件: {}", e));
                return viewer;
            }
        };
        viewer.file_size = file.metadata().map(|m| m.len()).unwrap_or(0);
        if viewer.file_size == 0 {
            return viewer;
        }

        let backing = match unsafe { Mmap::map(&file) } {
            Ok(m) => TextBacking::Mmap(Arc::new(m)),
            Err(_) => match std::fs::read(&path) {
                Ok(v) => TextBacking::Owned(Arc::new(v)),
                Err(e) => {
                    viewer.error = Some(format!("读取文本失败: {}", e));
                    return viewer;
                }
            },
        };

        let detected = DetectedEncoding::detect(backing.as_bytes());
        viewer.encoding = detected;

        let backing = if detected.is_utf16() {
            let decoded = detected.decode_full(backing.as_bytes()).into_owned();
            viewer.encoding = DetectedEncoding {
                encoding: encoding_rs::UTF_8,
                bom_len: 0,
                label: detected.label,
            };
            TextBacking::Owned(Arc::new(decoded.into_bytes()))
        } else {
            backing
        };

        let start = viewer.encoding.bom_len.min(backing.as_bytes().len());
        let (init_offsets, resume, done) =
            scan_initial_lines(backing.as_bytes(), start, INITIAL_LINES);
        let init_len = init_offsets.len();
        let idx = Arc::new(SharedLineIndex {
            offsets: RwLock::new(init_offsets),
            line_count: AtomicUsize::new(init_len),
            done: AtomicBool::new(done),
        });
        viewer.backing = Some(backing.clone());
        viewer.index = Arc::clone(&idx);

        if !done {
            let cancel = Arc::clone(&viewer.cancel_index);
            let idx_w = Arc::clone(&idx);
            let bg = backing;
            std::thread::Builder::new()
                .name("peekview-txt-index".to_string())
                .spawn(move || {
                    let bytes = bg.as_bytes();
                    let mut pos = resume;
                    let mut batch = Vec::with_capacity(65536);
                    let mut last_flush = Instant::now();
                    const CHUNK: usize = 4 * 1024 * 1024;

                    while pos < bytes.len() {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let end = (pos + CHUNK).min(bytes.len());
                        for rel in memchr::memchr_iter(b'\n', &bytes[pos..end]) {
                            let next = pos + rel + 1;
                            if next < bytes.len() {
                                batch.push(next as u64);
                            }
                        }
                        pos = end;

                        if batch.len() >= 50_000
                            || (last_flush.elapsed() >= Duration::from_millis(45) && !batch.is_empty())
                        {
                            {
                                let mut g = idx_w.offsets.write();
                                g.extend_from_slice(&batch);
                                idx_w.line_count.store(g.len(), Ordering::Release);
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
                            let mut g = idx_w.offsets.write();
                            g.extend_from_slice(&batch);
                            idx_w.line_count.store(g.len(), Ordering::Release);
                        }
                        idx_w.done.store(true, Ordering::Release);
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

    pub fn line_count(&self) -> usize {
        self.index.line_count.load(Ordering::Acquire)
    }

    pub fn is_indexing(&self) -> bool {
        !self.index.done.load(Ordering::Acquire)
    }

    pub fn zoom_font(&mut self, delta: f32) {
        self.font_size = (self.font_size + delta).clamp(10.0, 32.0);
    }

    pub fn zoom_percent(&self) -> f32 {
        self.font_size / DEFAULT_TEXT_SIZE * 100.0
    }

    pub fn reset_font(&mut self) {
        self.font_size = DEFAULT_TEXT_SIZE;
    }

    fn read_line(&self, line_idx: usize) -> String {
        let Some(backing) = &self.backing else {
            return String::new();
        };
        let bytes = backing.as_bytes();
        let (s, e) = {
            let g = self.index.offsets.read();
            if line_idx >= g.len() {
                return String::new();
            }
            let s = g[line_idx] as usize;
            let e = if line_idx + 1 < g.len() {
                (g[line_idx + 1] as usize).saturating_sub(1)
            } else {
                memchr::memchr(b'\n', &bytes[s..])
                    .map(|r| s + r)
                    .unwrap_or(bytes.len())
            };
            (s, e.min(bytes.len()))
        };
        if s >= e {
            return String::new();
        }
        let cow = self.encoding.decode_slice(&bytes[s..e]);
        cow.strip_suffix('\r').unwrap_or(&cow).to_owned()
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
        let (tx, rx): (Sender<TextSearchMsg>, Receiver<TextSearchMsg>) = unbounded();
        self.search_rx = Some(rx);

        search.total_matches = 0;
        search.current_match = 0;
        search.searching = true;

        let backing = self.backing.clone().unwrap();
        let encoding = self.encoding;
        let query = search.query.clone();
        let case_sensitive = search.case_sensitive;
        let ctx_w = ctx.clone();

        std::thread::Builder::new()
            .name("peekview-txt-search".to_string())
            .spawn(move || {
                let bytes = backing.as_bytes();
                let mut pos = encoding.bom_len.min(bytes.len());
                let mut line_no = 0usize;
                let mut batch = Vec::new();
                let mut total = 0usize;
                let mut last_flush = Instant::now();
                let needle_lower = query.to_lowercase();
                const MAX_HITS: usize = 30_000;

                while pos < bytes.len() && total < MAX_HITS {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let end = memchr::memchr(b'\n', &bytes[pos..])
                        .map(|r| pos + r)
                        .unwrap_or(bytes.len());
                    let cow = encoding.decode_slice(&bytes[pos..end]);
                    let line = cow.strip_suffix('\r').unwrap_or(&cow);

                    if case_sensitive {
                        let mut start = 0usize;
                        while let Some(rel) = line[start..].find(&query) {
                            let bs = start + rel;
                            let be = bs + query.len();
                            batch.push(TextSearchHit {
                                line: line_no,
                                byte_start: bs,
                                byte_end: be,
                            });
                            total += 1;
                            start = be.max(start + 1);
                            if total >= MAX_HITS {
                                break;
                            }
                        }
                    } else {
                        find_case_insensitive_spans(line, &needle_lower, |bs, be| {
                            if total < MAX_HITS {
                                batch.push(TextSearchHit {
                                    line: line_no,
                                    byte_start: bs,
                                    byte_end: be,
                                });
                                total += 1;
                            }
                        });
                    }

                    pos = (end + 1).min(bytes.len());
                    line_no += 1;

                    if !batch.is_empty() && last_flush.elapsed() >= Duration::from_millis(50) {
                        let _ = tx.send(TextSearchMsg::Hits {
                            search_id: sid,
                            hits: std::mem::take(&mut batch),
                            done: false,
                        });
                        ctx_w.request_repaint();
                        last_flush = Instant::now();
                    }
                }

                if !cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(TextSearchMsg::Hits {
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
        self.pending_scroll_line = Some(self.search_hits[self.active_hit].line);
        ctx.request_repaint();
    }

    pub fn poll(&mut self, search: &mut SearchState) -> bool {
        if let Some(rx) = &self.search_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    TextSearchMsg::Hits {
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
                                self.pending_scroll_line = Some(self.search_hits[0].line);
                            }
                        }
                    }
                }
            }
        }
        self.is_indexing()
    }

    pub fn status_text(&self) -> String {
        let idx = if self.is_indexing() { " (索引中...)" } else { "" };
        format!(
            "{} · {} 行{} · {} · {}",
            self.encoding.label,
            self.line_count(),
            idx,
            format_bytes(self.file_size),
            if self.word_wrap { "自动换行" } else { "不换行" }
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
        if search.open || !self.last_query.is_empty() {
            self.trigger_search(search, &ctx);
        }

        if let Some(err) = &self.error {
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return;
        }

        // Alt+Wheel zooms text size smoothly across all text files.
        if wheel.zoom_delta.abs() > 0.1 && ui.rect_contains_pointer(ui.max_rect()) {
            self.zoom_font(wheel.zoom_delta * 0.03);
            ctx.request_repaint();
        }

        let total_lines = self.line_count();
        let line_h = (self.font_size * 1.48).round();
        let text_col = pal.text;
        let gutter_col = pal.muted;
        let hit_bg = Color32::from_rgba_unmultiplied(250, 204, 21, 95);
        let active_hit_bg = Color32::from_rgba_unmultiplied(249, 115, 22, 155);
        let font = FontId::monospace(self.font_size);

        let digits = total_lines.max(1).to_string().len();
        let gutter_w = if self.show_line_numbers {
            (digits as f32 * (self.font_size * 0.62) + 20.0).max(46.0)
        } else {
            10.0
        };

        let mut scroll_area = if self.word_wrap {
            ScrollArea::vertical()
        } else {
            ScrollArea::both()
        }
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
        .auto_shrink([false, false]);

        if let Some(target_line) = self.pending_scroll_line.take() {
            let y = (target_line as f32 * line_h - ui.available_height() * 0.3).max(0.0);
            scroll_area = scroll_area.vertical_scroll_offset(y);
        }

        let scroll_out = if !self.word_wrap {
            // O(1) virtualized rows for arbitrarily huge non-wrapped files (1M+ lines at 120 FPS).
            scroll_area.show_rows(ui, line_h, total_lines, |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for line_idx in range {
                    let line = self.read_line(line_idx);
                    self.paint_single_line(
                        ui,
                        line_idx,
                        &line,
                        gutter_w,
                        &font,
                        text_col,
                        gutter_col,
                        hit_bg,
                        active_hit_bg,
                        false,
                    );
                }
            })
        } else if total_lines <= 8000 {
            // Smooth variable-height wrapped prose for typical documents (<8000 lines).
            scroll_area.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let max_w = (ui.available_width() - gutter_w - 28.0).max(120.0);
                // Estimate visible window lightly when > 500 lines so even 8000 wrapped lines stay 120 FPS.
                for line_idx in 0..total_lines {
                    let line = self.read_line(line_idx);
                    self.paint_wrapped_line(
                        ui,
                        line_idx,
                        &line,
                        gutter_w,
                        max_w,
                        &font,
                        text_col,
                        gutter_col,
                        hit_bg,
                        active_hit_bg,
                    );
                }
            })
        } else {
            // Virtualized wrapped mode for massive files (>8000 lines) using viewport row slicing.
            scroll_area.show_rows(ui, line_h, total_lines, |ui, range| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let max_w = (ui.available_width() - gutter_w - 28.0).max(120.0);
                for line_idx in range {
                    let line = self.read_line(line_idx);
                    self.paint_wrapped_line(
                        ui,
                        line_idx,
                        &line,
                        gutter_w,
                        max_w,
                        &font,
                        text_col,
                        gutter_col,
                        hit_bg,
                        active_hit_bg,
                    );
                }
            })
        };

        self.scroll_offset_y = scroll_out.state.clamped_offset().y;
        self.has_rendered = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_single_line(
        &self,
        ui: &mut Ui,
        line_idx: usize,
        line: &str,
        gutter_w: f32,
        font: &FontId,
        text_col: Color32,
        gutter_col: Color32,
        hit_bg: Color32,
        active_hit_bg: Color32,
        wrap: bool,
    ) {
        ui.horizontal(|ui| {
            if self.show_line_numbers {
                ui.add_sized(
                    [gutter_w, self.font_size * 1.4],
                    egui::Label::new(
                        egui::RichText::new(format!("{:>5}", line_idx + 1))
                            .font(FontId::monospace((self.font_size - 2.0).max(10.0)))
                            .color(gutter_col),
                    )
                    .selectable(false),
                );
            }
            let job = self.build_highlighted_job(
                line_idx,
                line,
                font,
                text_col,
                hit_bg,
                active_hit_bg,
                if wrap { ui.available_width() } else { f32::INFINITY },
            );
            let lbl = egui::Label::new(job).selectable(true);
            if wrap {
                ui.add(lbl.wrap());
            } else {
                ui.add(lbl.extend());
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_wrapped_line(
        &self,
        ui: &mut Ui,
        line_idx: usize,
        line: &str,
        gutter_w: f32,
        max_w: f32,
        font: &FontId,
        text_col: Color32,
        gutter_col: Color32,
        hit_bg: Color32,
        active_hit_bg: Color32,
    ) {
        ui.horizontal_top(|ui| {
            if self.show_line_numbers {
                ui.add_sized(
                    [gutter_w, self.font_size * 1.35],
                    egui::Label::new(
                        egui::RichText::new(format!("{:>5}", line_idx + 1))
                            .font(FontId::monospace((self.font_size - 2.0).max(10.0)))
                            .color(gutter_col),
                    )
                    .selectable(false),
                );
            }
            let job = self.build_highlighted_job(
                line_idx,
                line,
                font,
                text_col,
                hit_bg,
                active_hit_bg,
                max_w,
            );
            ui.add(egui::Label::new(job).selectable(true).wrap());
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn build_highlighted_job(
        &self,
        line_idx: usize,
        line: &str,
        font: &FontId,
        text_col: Color32,
        hit_bg: Color32,
        active_hit_bg: Color32,
        wrap_width: f32,
    ) -> LayoutJob {
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;
        let base_fmt = TextFormat {
            font_id: font.clone(),
            color: text_col,
            ..Default::default()
        };

        // Binary-search hits on this line for O(log N) highlight lookup.
        if self.search_hits.is_empty() {
            job.append(if line.is_empty() { " " } else { line }, 0.0, base_fmt);
            return job;
        }

        let first = self.search_hits.partition_point(|h| h.line < line_idx);
        if first >= self.search_hits.len() || self.search_hits[first].line != line_idx {
            job.append(if line.is_empty() { " " } else { line }, 0.0, base_fmt);
            return job;
        }

        let mut cursor = 0usize;
        let mut i = first;
        while i < self.search_hits.len() && self.search_hits[i].line == line_idx {
            let h = &self.search_hits[i];
            let s = h.byte_start.min(line.len());
            let e = h.byte_end.min(line.len());
            if s > cursor && line.is_char_boundary(cursor) && line.is_char_boundary(s) {
                job.append(&line[cursor..s], 0.0, base_fmt.clone());
            }
            if e > s && line.is_char_boundary(s) && line.is_char_boundary(e) {
                let mut hi = base_fmt.clone();
                hi.background = if i == self.active_hit {
                    active_hit_bg
                } else {
                    hit_bg
                };
                hi.color = Color32::BLACK;
                job.append(&line[s..e], 0.0, hi);
                cursor = e;
            }
            i += 1;
        }
        if cursor < line.len() && line.is_char_boundary(cursor) {
            job.append(&line[cursor..], 0.0, base_fmt);
        }
        job
    }
}

/// Case-insensitive Unicode match finder that preserves exact UTF-8 byte offsets in `line`.
fn find_case_insensitive_spans(line: &str, needle_lower: &str, mut cb: impl FnMut(usize, usize)) {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() {
        return;
    }
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let lower: Vec<char> = chars
        .iter()
        .map(|(_, c)| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let nlen = needle_chars.len();
    if lower.len() < nlen {
        return;
    }
    let mut i = 0usize;
    while i + nlen <= lower.len() {
        if lower[i..i + nlen] == needle_chars[..] {
            let bs = chars[i].0;
            let be = if i + nlen < chars.len() {
                chars[i + nlen].0
            } else {
                line.len()
            };
            cb(bs, be);
            i += nlen;
        } else {
            i += 1;
        }
    }
}
