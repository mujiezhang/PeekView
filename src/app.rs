// Main application shell (`PeekViewApp`):
// - Multi-tab document manager so opening multiple files (via Explorer double-click, drag-drop,
//   Ctrl+O, or clicking embedded Markdown images) keeps every file open and instantaneously switchable
// - Optional Side-by-Side Split View (`Ctrl+\` / 「左右分屏」) to compare two files simultaneously
//   (e.g., academic PDF on the left + SVG chart or 300k-row TSV on the right)
// - Unified Light / EyeCare / Dark theme synchronized across the entire app & all tabs
// - Global modifier-wheel hook (`Alt`=zoom, `Ctrl`=left/right, `Shift`=up/down) for all file types

mod commands;
mod home;
#[cfg(test)]
mod interaction_tests;
mod overlays;
mod tabs;
mod toolbar;
use crate::file_kind::FileKind;
use crate::ipc::{IpcOpenRequest, apply_dwm_dark_mode};
use crate::office_bridge::OfficeDocKind;
use crate::perf::{BenchConfig, PerfTracker, qpc_now};
use crate::settings::PeekViewSettings;
use crate::theme::AppTheme;
use crate::translator::NativeTranslator;
use crate::translator::hotkey::{CtrlTapMonitor, HotkeyTrigger, cursor_pos_in_client_logical};
use crate::ui_kit::{self, Icon, ZoomAction};
use crate::viewer::image::{FitMode, ImagePreload, ImageViewer};
use crate::viewer::markdown::MarkdownViewer;
use crate::viewer::office::OfficeViewer;
use crate::viewer::pdf::{PdfFitMode, PdfPageLayout, PdfPreload, PdfViewer};
use crate::viewer::slides::SlidesFitMode;
use crate::viewer::spreadsheet::SpreadsheetViewer;
use crate::viewer::table::TableViewer;
use crate::viewer::text::TextViewer;
use crate::viewer::{ModifierWheel, SearchState};
use commands::Command;
use crossbeam_channel::Receiver;
use egui::{
    Align, Color32, ColorImage, Context, CornerRadius, CursorIcon, Event, FontDefinitions, FontId,
    Frame, Key, Layout, Margin, Modifiers, MouseWheelUnit, Order, Pos2, Rect, RichText, ScrollArea,
    Sense, Shadow, Stroke, TextureHandle, TextureOptions, Ui, Vec2, ViewportCommand,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Preloaded file state started on a worker thread before the OpenGL window opens.
pub enum StartupPreload {
    None,
    Image(ImagePreload),
    Pdf(PdfPreload),
    PendingPath(PathBuf),
}

enum TabViewer {
    Image(ImageViewer),
    Pdf(PdfViewer),
    Markdown(MarkdownViewer),
    Table(TableViewer),
    Spreadsheet(SpreadsheetViewer),
    Office(OfficeViewer),
    Text(TextViewer),
}

impl TabViewer {
    fn uses_egui_scroll(&self) -> bool {
        match self {
            TabViewer::Text(_) | TabViewer::Markdown(_) => true,
            TabViewer::Office(o) => o.uses_egui_scroll(),
            _ => false,
        }
    }

    fn is_readable(&self) -> bool {
        match self {
            TabViewer::Image(v) => v.has_rendered_content,
            TabViewer::Pdf(v) => v.has_rendered_page,
            TabViewer::Table(v) => v.has_rendered,
            TabViewer::Spreadsheet(v) => v.has_rendered,
            TabViewer::Office(v) => v.has_rendered,
            TabViewer::Text(v) => v.has_rendered,
            TabViewer::Markdown(v) => v.has_rendered,
        }
    }

    fn cancel_background(&mut self) {
        match self {
            TabViewer::Image(v) => v.cancel_pending(),
            TabViewer::Pdf(v) => v.cancel_pending(),
            TabViewer::Table(v) => v.cancel_background(),
            TabViewer::Spreadsheet(v) => v.cancel_background(),
            TabViewer::Office(v) => v.cancel_background(),
            TabViewer::Text(v) => v.cancel_background(),
            TabViewer::Markdown(v) => v.cancel_background(),
        }
    }
}

struct Tab {
    id: u64,
    path: PathBuf,
    kind: FileKind,
    title: String,
    viewer: TabViewer,
    search: SearchState,
}

impl Tab {
    fn filename_of(path: &Path) -> String {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    }

    fn open(id: u64, path: PathBuf, theme: AppTheme, ctx: &Context) -> Self {
        let kind = FileKind::detect(&path);
        let title = Self::filename_of(&path);
        let viewer = match kind {
            FileKind::Image => {
                let mut v = ImageViewer::new(ctx.clone());
                v.open_path(path.clone(), ctx);
                TabViewer::Image(v)
            }
            FileKind::Pdf => {
                let mut v = PdfViewer::new(ctx.clone());
                v.set_color_mode(theme.pdf_color_mode(), ctx);
                v.open_path(path.clone(), ctx);
                TabViewer::Pdf(v)
            }
            FileKind::Markdown => {
                TabViewer::Markdown(MarkdownViewer::open(path.clone(), Some(ctx.clone())))
            }
            FileKind::Table { delimiter } => TabViewer::Table(TableViewer::open(
                path.clone(),
                delimiter,
                Some(ctx.clone()),
            )),
            FileKind::Spreadsheet => {
                TabViewer::Spreadsheet(SpreadsheetViewer::open(path.clone(), Some(ctx.clone())))
            }
            FileKind::Word => TabViewer::Office(OfficeViewer::open(
                path.clone(),
                OfficeDocKind::Word,
                theme,
                ctx,
            )),
            FileKind::Slides => TabViewer::Office(OfficeViewer::open(
                path.clone(),
                OfficeDocKind::Slides,
                theme,
                ctx,
            )),
            FileKind::Text => TabViewer::Text(TextViewer::open(path.clone(), Some(ctx.clone()))),
        };
        Self {
            id,
            path,
            kind,
            title,
            viewer,
            search: SearchState::default(),
        }
    }

    fn status_text(&self, ctx: &Context) -> String {
        match &self.viewer {
            TabViewer::Image(v) => v.status_text(ctx),
            TabViewer::Pdf(v) => v.status_text(),
            TabViewer::Markdown(v) => v.status_text(),
            TabViewer::Table(v) => v.status_text(),
            TabViewer::Spreadsheet(v) => v.status_text(),
            TabViewer::Office(v) => v.status_text(),
            TabViewer::Text(v) => v.status_text(),
        }
    }
}

fn paths_equal_win(a: &Path, b: &Path) -> bool {
    crate::office_bridge::strip_verbatim_prefix(a)
        .eq_ignore_ascii_case(&crate::office_bridge::strip_verbatim_prefix(b))
}

fn kind_badge_color(kind: FileKind) -> Color32 {
    match kind {
        FileKind::Image => Color32::from_rgb(14, 165, 233),
        FileKind::Pdf => Color32::from_rgb(225, 29, 72),
        FileKind::Markdown => Color32::from_rgb(139, 92, 246),
        FileKind::Table { .. } => Color32::from_rgb(16, 185, 129),
        FileKind::Spreadsheet => Color32::from_rgb(5, 150, 105),
        FileKind::Word => Color32::from_rgb(37, 99, 235),
        FileKind::Slides => Color32::from_rgb(234, 88, 12),
        FileKind::Text => Color32::from_rgb(100, 116, 139),
    }
}

pub struct PeekViewApp {
    // Multi-tab state + optional side-by-side split pane
    tabs: Vec<Tab>,
    next_tab_id: u64,
    primary_tab: usize,
    split_tab: Option<usize>,
    split_focus_right: bool,
    split_ratio: f32,
    left_pane_rect: Rect,
    right_pane_rect: Rect,

    // Deferred font application (loaded in parallel with GPU init).
    font_loader: Option<JoinHandle<FontDefinitions>>,
    fonts_applied: bool,

    // Single-instance IPC receiver & native HWND for Win32 focus/DWM.
    ipc_rx: Option<Receiver<IpcOpenRequest>>,
    hwnd: Arc<AtomicIsize>,

    // Persisted user preferences & native `@pdfcraft-translator` engine
    settings: PeekViewSettings,
    translator: NativeTranslator,
    ctrl_monitor: CtrlTapMonitor,

    // Global synchronized theme (明亮 / 护眼 / 夜间) and UI state
    theme: AppTheme,
    fullscreen: bool,
    fullscreen_chrome_open: bool,
    toast: Option<(String, Instant)>,
    focus_jump: Option<u64>,
    strip: tabs::Strip,
    // Paths only, held in memory for this process. Never persist a browsing history.
    closed: Vec<PathBuf>,
    palette: Option<overlays::Palette>,
    translation_tab: Option<u64>,
    home_art: Option<TextureHandle>,
    logo_tex: Option<TextureHandle>,

    // Unified modifier-wheel deltas captured per frame in `raw_input_hook`
    wheel_override: ModifierWheel,

    // Performance & optional automated benchmark harness
    perf: PerfTracker,
    bench: BenchConfig,
    bench_stress_remaining: u32,
    bench_stress_started: bool,
    bench_report_written: bool,
    first_frame_done: bool,
}

impl PeekViewApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: PeekViewSettings,
        preload: StartupPreload,
        font_loader: JoinHandle<FontDefinitions>,
        ipc_rx: Option<Receiver<IpcOpenRequest>>,
        egui_ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,
        hwnd_slot: Arc<AtomicIsize>,
        process_start_qpc: i64,
        bench: BenchConfig,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        *egui_ctx_slot.lock() = Some(ctx.clone());

        let theme = settings.app_theme();
        let translator = NativeTranslator::new(&settings);

        let mut hwnd_val: isize = 0;
        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(wh) = cc.window_handle() {
                if let RawWindowHandle::Win32(h) = wh.as_raw() {
                    hwnd_val = h.hwnd.get();
                    hwnd_slot.store(hwnd_val, Ordering::Relaxed);
                    apply_dwm_dark_mode(hwnd_val, theme.is_dark());
                }
            }
        }

        // Install native Win32 WndProc subclass hotkey monitor directly on PeekView's HWND
        let ctrl_monitor =
            CtrlTapMonitor::install(hwnd_val, ctx.clone(), translator.ctrl_tap_max_ms());

        theme.apply_egui_visuals(&ctx);

        let mut font_loader_opt = Some(font_loader);
        let mut fonts_applied = false;
        if font_loader_opt
            .as_ref()
            .map(|h| h.is_finished())
            .unwrap_or(false)
        {
            if let Some(handle) = font_loader_opt.take() {
                if let Ok(defs) = handle.join() {
                    ctx.set_fonts(defs);
                    fonts_applied = true;
                }
            }
        }

        let mut perf = PerfTracker::new(process_start_qpc);
        let mut tabs = Vec::new();
        let mut next_tab_id = 1u64;

        match preload {
            StartupPreload::Image(pre) => {
                let v = ImageViewer::from_preload(pre, ctx.clone());
                let path = v.current_path.clone();
                let title = Tab::filename_of(&path);
                tabs.push(Tab {
                    id: next_tab_id,
                    path,
                    kind: FileKind::Image,
                    title,
                    viewer: TabViewer::Image(v),
                    search: SearchState::default(),
                });
                next_tab_id += 1;
            }
            StartupPreload::Pdf(pre) => {
                let v = PdfViewer::from_preload(pre, ctx.clone());
                let path = v.current_path.clone();
                let title = Tab::filename_of(&path);
                tabs.push(Tab {
                    id: next_tab_id,
                    path,
                    kind: FileKind::Pdf,
                    title,
                    viewer: TabViewer::Pdf(v),
                    search: SearchState::default(),
                });
                next_tab_id += 1;
            }
            StartupPreload::PendingPath(path) => {
                tabs.push(Tab::open(next_tab_id, path, theme, &ctx));
                next_tab_id += 1;
            }
            StartupPreload::None => {
                perf.active_open_qpc = None;
            }
        }

        let app = Self {
            tabs,
            next_tab_id,
            primary_tab: 0,
            split_tab: None,
            split_focus_right: false,
            split_ratio: 0.5,
            left_pane_rect: Rect::NOTHING,
            right_pane_rect: Rect::NOTHING,
            font_loader: font_loader_opt,
            fonts_applied,
            ipc_rx,
            hwnd: hwnd_slot,
            settings,
            translator,
            ctrl_monitor,
            theme,
            fullscreen: false,
            fullscreen_chrome_open: false,
            toast: None,
            focus_jump: None,
            strip: Default::default(),
            closed: Vec::new(),
            palette: None,
            translation_tab: None,
            home_art: None,
            logo_tex: None,
            wheel_override: ModifierWheel::default(),
            perf,
            bench_stress_remaining: bench.stress_scroll_frames,
            bench_stress_started: false,
            bench,
            bench_report_written: false,
            first_frame_done: false,
        };

        app.update_window_title(&ctx);
        app
    }

    fn focused_tab_idx(&self) -> Option<usize> {
        if self.tabs.is_empty() {
            return None;
        }
        if self.split_focus_right {
            if let Some(r) = self.split_tab {
                if r < self.tabs.len() {
                    return Some(r);
                }
            }
        }
        Some(self.primary_tab.min(self.tabs.len() - 1))
    }

    fn focused_tab(&self) -> Option<&Tab> {
        self.focused_tab_idx().and_then(|i| self.tabs.get(i))
    }

    fn focused_tab_mut(&mut self) -> Option<&mut Tab> {
        self.focused_tab_idx().and_then(|i| self.tabs.get_mut(i))
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn set_theme(&mut self, theme: AppTheme, ctx: &Context) {
        if self.theme == theme {
            return;
        }
        self.theme = theme;
        self.settings.set_app_theme(theme);
        self.settings.save();
        theme.apply_egui_visuals(ctx);
        let h = self.hwnd.load(Ordering::Relaxed);
        if h != 0 {
            apply_dwm_dark_mode(h, theme.is_dark());
        }
        let pdf_mode = theme.pdf_color_mode();
        for tab in &mut self.tabs {
            match &mut tab.viewer {
                TabViewer::Pdf(pdf) => pdf.set_color_mode(pdf_mode, ctx),
                TabViewer::Office(office) => office.set_theme(theme, ctx),
                _ => {}
            }
        }
        ctx.request_repaint();
    }

    /// Trigger native `@pdfcraft-translator` translation for current selection or hovered PDF paragraph.
    fn trigger_translate(&mut self, ctx: &Context, allow_open_settings_if_empty: bool) {
        let hover_pos = ctx.input(|i| i.pointer.hover_pos()).or_else(|| {
            cursor_pos_in_client_logical(self.hwnd.load(Ordering::Relaxed), ctx.pixels_per_point())
        });

        // Determine target tab (in Split View, prefer the pane under the mouse pointer!)
        let target_idx = if let Some(pos) = hover_pos {
            if let Some(r_idx) = self.split_tab {
                if self.right_pane_rect.contains(pos) && r_idx < self.tabs.len() {
                    Some(r_idx)
                } else if self.left_pane_rect.contains(pos) {
                    Some(self.primary_tab)
                } else {
                    self.focused_tab_idx()
                }
            } else {
                self.focused_tab_idx()
            }
        } else {
            self.focused_tab_idx()
        };

        let Some(idx) = target_idx else {
            if allow_open_settings_if_empty {
                self.translator.open_settings();
            }
            return;
        };

        let mut captured: Option<(String, String, Option<Rect>, Vec<(usize, [f32; 4])>)> = None;

        match &self.tabs[idx].viewer {
            TabViewer::Pdf(pdf) => {
                if let Some(sel) = pdf.selected_text() {
                    if !sel.trim().is_empty() {
                        let anchor = pdf.selection_screen_rect().or_else(|| {
                            hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)))
                        });
                        captured = Some((sel, "选区".to_string(), anchor, Vec::new()));
                    }
                }
                if captured.is_none() && self.translator.hover_paragraph_enabled() {
                    if let Some(pos) = hover_pos {
                        if let Some(hit) = pdf.paragraph_at_screen_pos(pos) {
                            captured = Some((
                                hit.text,
                                format!("第 {} 页", hit.page_index + 1),
                                Some(hit.anchor_screen_rect),
                                hit.highlight_rects,
                            ));
                        }
                    }
                }
            }
            TabViewer::Table(tbl) => {
                if let Some(sel) = tbl.selected_text() {
                    if !sel.trim().is_empty() {
                        let anchor =
                            hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)));
                        captured = Some((sel, "选区".to_string(), anchor, Vec::new()));
                    }
                }
            }
            TabViewer::Spreadsheet(xls) => {
                if let Some(sel) = xls.selected_text() {
                    if !sel.trim().is_empty() {
                        let anchor =
                            hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)));
                        captured = Some((sel, "单元格".to_string(), anchor, Vec::new()));
                    }
                }
            }
            TabViewer::Office(office) => {
                if let Some(w) = office.word() {
                    if let Some(sel) = w.selected_text() {
                        if !sel.trim().is_empty() {
                            let anchor = w.selection_screen_rect().or_else(|| {
                                hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)))
                            });
                            captured = Some((sel, "选区".to_string(), anchor, Vec::new()));
                        }
                    }
                    if captured.is_none() && self.translator.hover_paragraph_enabled() {
                        if let Some(pos) = hover_pos {
                            if let Some(hit) = w.paragraph_at_screen_pos(pos) {
                                captured = Some((
                                    hit.text,
                                    format!("第 {} 页", hit.page_index + 1),
                                    Some(hit.anchor_screen_rect),
                                    hit.highlight_rects,
                                ));
                            }
                        }
                    }
                } else if let Some(s) = office.slides() {
                    if let Some(sel) = s.selected_text() {
                        if !sel.trim().is_empty() {
                            let anchor = s.selection_screen_rect().or_else(|| {
                                hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)))
                            });
                            captured = Some((sel, "选区".to_string(), anchor, Vec::new()));
                        }
                    }
                    if captured.is_none() && self.translator.hover_paragraph_enabled() {
                        if let Some(pos) = hover_pos {
                            if let Some(hit) = s.paragraph_at_screen_pos(pos) {
                                captured = Some((
                                    hit.text,
                                    format!("第 {} 页幻灯片", hit.slide_index + 1),
                                    Some(hit.anchor_screen_rect),
                                    Vec::new(),
                                ));
                            }
                        }
                    }
                    if captured.is_none() {
                        if let Some(txt) = s.current_slide_text() {
                            let anchor =
                                hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)));
                            captured = Some((
                                txt,
                                format!("第 {} 页幻灯片", s.current_slide + 1),
                                anchor,
                                Vec::new(),
                            ));
                        }
                    }
                } else if let Some(pdf) = office.pdf() {
                    if let Some(sel) = pdf.selected_text() {
                        if !sel.trim().is_empty() {
                            let anchor = pdf.selection_screen_rect().or_else(|| {
                                hover_pos.map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)))
                            });
                            captured = Some((sel, "选区".to_string(), anchor, Vec::new()));
                        }
                    }
                    if captured.is_none() && self.translator.hover_paragraph_enabled() {
                        if let Some(pos) = hover_pos {
                            if let Some(hit) = pdf.paragraph_at_screen_pos(pos) {
                                captured = Some((
                                    hit.text,
                                    format!("第 {} 页", hit.page_index + 1),
                                    Some(hit.anchor_screen_rect),
                                    hit.highlight_rects,
                                ));
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some((text, badge, anchor, hl)) = captured {
            self.translation_tab = Some(self.tabs[idx].id);
            self.translator
                .start_translate(text, badge, anchor, hl, true, ctx);
        } else if allow_open_settings_if_empty {
            self.translator.open_settings();
        } else {
            self.show_toast("请先选中文字，或将鼠标移到 PDF 段落上再单按 Ctrl 翻译");
        }
    }

    fn copy_to_clipboard(&mut self, text: String, ctx: &Context) {
        let char_count = text.chars().count();
        let ok = arboard::Clipboard::new()
            .and_then(|mut cb| cb.set_text(text.clone()))
            .is_ok();
        if !ok {
            ctx.copy_text(text);
        }
        self.show_toast(format!("已复制 {} 个字符", char_count));
    }

    fn copy_active_image_to_clipboard(&mut self) {
        let res = match self.focused_tab().map(|t| &t.viewer) {
            Some(TabViewer::Image(img)) => img.current_image_rgba_for_clipboard(),
            _ => return,
        };
        match res {
            Ok((w, h, rgba)) => {
                let img_data = arboard::ImageData {
                    width: w,
                    height: h,
                    bytes: std::borrow::Cow::Owned(rgba),
                };
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_image(img_data)) {
                    Ok(()) => self.show_toast(format!("已复制图片 ({}×{}) 到剪贴板", w, h)),
                    Err(e) => self.show_toast(format!("复制图片失败: {}", e)),
                }
            }
            Err(e) => self.show_toast(e),
        }
    }

    fn reveal_in_explorer(&mut self) {
        if let Some(idx) = self.focused_tab_idx() {
            self.reveal_tab(idx);
        }
    }

    fn cancel_all_background_tasks(&mut self) {
        for tab in &mut self.tabs {
            tab.viewer.cancel_background();
        }
    }

    /// Open a file into a new tab (or switch to its existing tab if already open!).
    /// Never overwrites previously opened files.
    fn open_file(&mut self, path: PathBuf, origin_qpc: i64, is_hot: bool, ctx: &Context) {
        if !path.is_file() {
            self.show_toast(if path.is_dir() {
                "请拖入文件，暂不支持打开文件夹".to_owned()
            } else {
                format!("找不到文件  {}", Tab::filename_of(&path))
            });
            return;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path);
        self.closed.retain(|p| !paths_equal_win(p, &canon));

        // If already open in a tab, jump straight to it (preserving zoom, scroll, and page!).
        if let Some(existing_idx) = self
            .tabs
            .iter()
            .position(|t| paths_equal_win(&t.path, &canon))
        {
            self.select_tab(existing_idx, ctx);
            if is_hot {
                self.perf.begin_open(origin_qpc, true);
                self.perf.mark_first_readable();
            }
            return;
        }

        self.perf.begin_open(origin_qpc, is_hot);
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = Tab::open(id, canon, self.theme, ctx);
        self.tabs.push(tab);
        let new_idx = self.tabs.len() - 1;

        if self.split_tab.is_some() && self.split_focus_right {
            self.split_tab = Some(new_idx);
        } else {
            self.primary_tab = new_idx;
            self.split_focus_right = false;
        }

        self.update_window_title(ctx);
        ctx.request_repaint();
    }

    fn select_tab(&mut self, idx: usize, ctx: &Context) {
        if idx >= self.tabs.len() {
            return;
        }
        if let Some(right_idx) = self.split_tab {
            if idx == right_idx {
                self.split_focus_right = true;
            } else if idx == self.primary_tab {
                self.split_focus_right = false;
            } else if self.split_focus_right {
                self.split_tab = Some(idx);
            } else {
                self.primary_tab = idx;
            }
        } else {
            self.primary_tab = idx;
            self.split_focus_right = false;
        }
        self.update_window_title(ctx);
        ctx.request_repaint();
    }

    fn close_tab(&mut self, idx: usize, ctx: &Context) {
        if idx >= self.tabs.len() {
            return;
        }
        let mut removed = self.tabs.remove(idx);
        removed.viewer.cancel_background();
        if self.translation_tab == Some(removed.id) {
            self.translator.close_popup();
            self.translation_tab = None;
        }
        tabs::remember(&mut self.closed, removed.path);

        let (new_primary, new_split, new_focus_right) = reconcile_indices_after_close(
            self.tabs.len(),
            idx,
            self.primary_tab,
            self.split_tab,
            self.split_focus_right,
        );
        self.primary_tab = new_primary;
        self.split_tab = new_split;
        self.split_focus_right = new_focus_right;

        self.update_window_title(ctx);
        ctx.request_repaint();
    }

    fn toggle_split_view(&mut self, ctx: &Context) {
        if self.split_tab.is_some() {
            if self.split_focus_right {
                if let Some(r) = self.split_tab {
                    self.primary_tab = r;
                }
            }
            self.split_tab = None;
            self.split_focus_right = false;
            self.show_toast("已退出分屏");
        } else if self.tabs.len() >= 2 {
            // Pair the currently active tab with the previous (or next) tab for side-by-side comparison!
            let partner = if self.primary_tab > 0 {
                self.primary_tab - 1
            } else {
                1
            };
            self.split_tab = Some(partner);
            self.split_focus_right = false;
            self.show_toast("已开启分屏 · 点击窗格切换焦点");
        } else {
            self.show_toast("打开至少 2 个文件后即可使用左右分屏对比");
        }
        ctx.request_repaint();
    }

    fn cycle_tab(&mut self, delta: isize, ctx: &Context) {
        if self.tabs.len() <= 1 {
            return;
        }
        let cur = self.focused_tab_idx().unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(self.tabs.len() as isize) as usize;
        self.select_tab(next, ctx);
    }

    fn update_window_title(&self, ctx: &Context) {
        let title = match self.focused_tab() {
            Some(tab) if self.tabs.len() > 1 => {
                format!("{} ({} 个标签) — PeekView", tab.title, self.tabs.len())
            }
            Some(tab) => format!("{} — PeekView", tab.title),
            None => "PeekView".to_string(),
        };
        ctx.send_viewport_cmd(ViewportCommand::Title(title));
    }

    fn open_file_dialog(&mut self, ctx: &Context) {
        self.pick_files(None, ctx);
    }

    fn is_slides_presenting(&self) -> bool {
        self.focused_tab().is_some_and(|t| {
            matches!(&t.viewer, TabViewer::Office(o) if o.slides().is_some_and(|s| s.is_presenting()))
        })
    }

    fn start_slides_presentation(&mut self, from_beginning: bool, ctx: &Context) {
        let mut started = false;
        if let Some(tab) = self.focused_tab_mut() {
            if let TabViewer::Office(o) = &mut tab.viewer {
                if let Some(s) = o.slides_mut() {
                    s.start_presentation(from_beginning, ctx);
                    started = true;
                } else if o.kind == OfficeDocKind::Slides {
                    if let Some(pdf) = o.pdf_mut() {
                        pdf.show_sidebar = false;
                        pdf.set_fit_page(ctx);
                        if from_beginning {
                            pdf.jump_to_page(1, ctx);
                        }
                        started = true;
                    }
                }
            }
        }
        if started {
            if self.translator.is_popup_visible() {
                self.translator.close_popup();
            }
            self.fullscreen = true;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
            ctx.request_repaint();
        }
    }

    fn exit_slides_presentation(&mut self, ctx: &Context) {
        for tab in &mut self.tabs {
            if let TabViewer::Office(o) = &mut tab.viewer {
                if let Some(s) = o.slides_mut() {
                    s.exit_presentation(ctx);
                }
            }
        }
        self.fullscreen = false;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        ctx.request_repaint();
    }

    fn toggle_fullscreen(&mut self, ctx: &Context) {
        if self.is_slides_presenting() {
            self.exit_slides_presentation(ctx);
            return;
        }
        self.fullscreen = !self.fullscreen;
        self.fullscreen_chrome_open = false;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
        if self.fullscreen {
            self.show_toast("已进入全屏 · 移至顶部呼出工具栏 · 按 Esc 或 F11 退出".to_string());
        }
        ctx.request_repaint();
    }

    fn write_bench_report_if_configured(&mut self) {
        if self.bench_report_written {
            return;
        }
        if let Some(out_path) = &self.bench.out_json {
            let file_str = self.focused_tab().map(|t| t.path.display().to_string());
            let report = self.perf.build_report(file_str);
            if let Ok(json) = serde_json::to_string_pretty(&report) {
                let _ = std::fs::write(out_path, json);
                self.bench_report_written = true;
            }
        }
    }

    fn handle_global_shortcuts(&mut self, ctx: &Context) {
        let typing_in_widget = ctx.egui_wants_keyboard_input();
        let wnd_trigger = self.ctrl_monitor.take_trigger();
        self.ctrl_monitor
            .set_max_tap_ms(self.translator.ctrl_tap_max_ms());

        let (
            ctrl_o,
            ctrl_f,
            ctrl_w,
            ctrl_u,
            ctrl_g,
            ctrl_b,
            ctrl_backslash,
            ctrl_tab,
            ctrl_shift_tab,
            ctrl_shift_e,
            ctrl_shift_c,
            ctrl_a,
            ctrl_c,
            ctrl_0,
            ctrl_num,
            alt_z,
            f11,
            esc,
            enter,
            shift_enter,
            arrow_left,
            arrow_right,
            arrow_up,
            arrow_down,
            page_up,
            page_down,
            key_1,
            key_2,
            key_0,
            key_f,
            key_w,
            key_r,
            shift_r,
            key_c,
            key_i,
            key_space,
            zoom_in,
            zoom_out,
            dropped,
            close_req,
        ) = ctx.input(|i| {
            let ctrl = i.modifiers.ctrl || i.modifiers.command;
            let shift = i.modifiers.shift;
            let alt = i.modifiers.alt;
            let num_keys = [
                Key::Num1,
                Key::Num2,
                Key::Num3,
                Key::Num4,
                Key::Num5,
                Key::Num6,
                Key::Num7,
                Key::Num8,
                Key::Num9,
            ];
            let ctrl_digit = if ctrl && !alt && !shift {
                num_keys.iter().position(|&k| i.key_pressed(k))
            } else {
                None
            };
            (
                ctrl && i.key_pressed(Key::O),
                ctrl && i.key_pressed(Key::F),
                ctrl && i.key_pressed(Key::W),
                ctrl && i.key_pressed(Key::U),
                ctrl && !alt && i.key_pressed(Key::G),
                ctrl && i.key_pressed(Key::B),
                ctrl && i.key_pressed(Key::Backslash),
                ctrl && !shift && i.key_pressed(Key::Tab),
                ctrl && shift && i.key_pressed(Key::Tab),
                ctrl && shift && i.key_pressed(Key::E),
                ctrl && shift && i.key_pressed(Key::C),
                ctrl && i.key_pressed(Key::A),
                (ctrl && !shift && i.key_pressed(Key::C))
                    || (!shift && i.events.iter().any(|e| matches!(e, Event::Copy))),
                ctrl && i.key_pressed(Key::Num0),
                ctrl_digit,
                alt && i.key_pressed(Key::Z),
                i.key_pressed(Key::F11),
                i.key_pressed(Key::Escape),
                i.key_pressed(Key::Enter) && !shift,
                i.key_pressed(Key::Enter) && shift,
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::PageUp),
                i.key_pressed(Key::PageDown),
                !ctrl && !alt && i.key_pressed(Key::Num1),
                !ctrl && !alt && i.key_pressed(Key::Num2),
                !ctrl && !alt && i.key_pressed(Key::Num0),
                !ctrl && !alt && i.key_pressed(Key::F),
                !ctrl && !alt && i.key_pressed(Key::W),
                !ctrl && !alt && !shift && i.key_pressed(Key::R),
                !ctrl && !alt && shift && i.key_pressed(Key::R),
                !ctrl && !alt && i.key_pressed(Key::C),
                !ctrl && !alt && i.key_pressed(Key::I),
                !ctrl && !alt && i.key_pressed(Key::Space),
                i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals),
                i.key_pressed(Key::Minus),
                i.raw.dropped_files.clone(),
                i.viewport().close_requested(),
            )
        });

        let (f5, shift_f5, key_g, shift_held) = ctx.input(|i| {
            let ctrl = i.modifiers.ctrl || i.modifiers.command;
            let alt = i.modifiers.alt;
            let shift = i.modifiers.shift;
            (
                !ctrl && !alt && !shift && i.key_pressed(Key::F5),
                !ctrl && !alt && shift && i.key_pressed(Key::F5),
                !ctrl && !alt && i.key_pressed(Key::G),
                shift,
            )
        });

        if close_req {
            self.cancel_all_background_tasks();
            self.write_bench_report_if_configured();
            return;
        }

        // Modal layers own the keyboard, including Escape and the native Ctrl hook.
        if self.translator.is_settings_open() {
            if esc && !egui::Popup::is_any_open(ctx) {
                self.translator.close_settings();
            }
            return;
        }
        if self.palette.is_some() || (esc && egui::Popup::is_any_open(ctx)) {
            return;
        }
        if ctx.input(|i| {
            i.key_pressed(Key::F1)
                || (i.modifiers.ctrl && !i.modifiers.alt && i.key_pressed(Key::K))
        }) && !self.is_slides_presenting()
        {
            self.open_palette(false, ctx);
            return;
        }
        if ctx.input(|i| {
            i.modifiers.ctrl && i.modifiers.shift && !i.modifiers.alt && i.key_pressed(Key::T)
        }) && !self.is_slides_presenting()
        {
            self.run_command(Command::Reopen, ctx);
            return;
        }

        // Ctrl+W: closes focused tab when multiple tabs exist; closes window when 0/1 tab remains.
        if ctrl_w {
            if self.tabs.len() > 1 {
                if let Some(idx) = self.focused_tab_idx() {
                    self.close_tab(idx, ctx);
                }
            } else {
                self.cancel_all_background_tasks();
                self.write_bench_report_if_configured();
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            return;
        }

        // Drag-and-drop: support dropping one or multiple files at once as separate tabs!
        if !dropped.is_empty() {
            for f in dropped {
                self.open_file(f.path().to_path_buf(), qpc_now(), true, ctx);
            }
            return;
        }

        if ctrl_o {
            self.open_file_dialog(ctx);
            return;
        }

        if ctrl_backslash {
            self.toggle_split_view(ctx);
        }

        if ctrl_tab {
            self.cycle_tab(1, ctx);
        } else if ctrl_shift_tab {
            self.cycle_tab(-1, ctx);
        } else if let Some(d) = ctrl_num {
            if d < self.tabs.len() {
                self.select_tab(d, ctx);
            }
        }

        if ctrl_shift_e {
            self.reveal_in_explorer();
        }

        if ctrl_b {
            self.run_command(Command::Sidebar, ctx);
        }
        if ctrl_g
            && !self.is_slides_presenting()
            && self.focused_tab().is_some_and(|t| {
                matches!(
                    t.viewer,
                    TabViewer::Pdf(_)
                        | TabViewer::Table(_)
                        | TabViewer::Spreadsheet(_)
                        | TabViewer::Office(_)
                )
            })
        {
            self.run_command(Command::Jump, ctx);
            return;
        }

        if f11 {
            self.toggle_fullscreen(ctx);
        }

        if (f5 || shift_f5) && !typing_in_widget {
            let is_slides = self.focused_tab().is_some_and(
                |t| matches!(&t.viewer, TabViewer::Office(o) if o.kind == OfficeDocKind::Slides),
            );
            if is_slides {
                self.start_slides_presentation(f5, ctx);
                return;
            }
        }

        if ctrl_f && !self.is_slides_presenting() {
            self.run_command(Command::Search, ctx);
            return;
        }

        let ctrl_alt_t = ctx.input(|i| {
            (i.modifiers.ctrl || i.modifiers.command) && i.modifiers.alt && i.key_pressed(Key::T)
        });
        let fire_combo = ctrl_alt_t || wnd_trigger == Some(HotkeyTrigger::Combo);
        let fire_ctrl_tap = wnd_trigger == Some(HotkeyTrigger::CtrlTap);

        if fire_combo && !self.translator.is_settings_open() {
            self.trigger_translate(ctx, false);
            return;
        }
        if fire_ctrl_tap
            && !typing_in_widget
            && !self.translator.is_settings_open()
            && self.translator.hotkey_is_ctrl_tap()
        {
            self.trigger_translate(ctx, false);
        }

        if esc {
            if self.translator.is_settings_open() {
                self.translator.close_settings();
            } else if self.translator.is_popup_visible() {
                self.translator.close_popup();
            } else if self.is_slides_presenting() {
                let mut closed_grid = false;
                if let Some(tab) = self.focused_tab_mut() {
                    if let TabViewer::Office(o) = &mut tab.viewer {
                        if let Some(s) = o.slides_mut() {
                            if s.show_grid {
                                s.show_grid = false;
                                closed_grid = true;
                            }
                        }
                    }
                }
                if !closed_grid {
                    self.exit_slides_presentation(ctx);
                }
            } else if self.perf.show_details {
                self.perf.show_details = false;
            } else if self
                .focused_tab()
                .is_some_and(|t| ctx.memory(|m| m.had_focus_last_frame(t.jump_id())))
            {
                // TextEdit relinquishes keyboard focus before the frame's input handler.
                return;
            } else if self.focused_tab().is_some_and(|t| t.search.open) {
                self.focused_tab_mut().unwrap().close_find(ctx);
            } else if self.fullscreen {
                self.toggle_fullscreen(ctx);
            } else if let Some(tab) = self.focused_tab_mut() {
                match &mut tab.viewer {
                    TabViewer::Pdf(p) => p.clear_selection(),
                    TabViewer::Office(o) => {
                        if let Some(w) = o.word_mut() {
                            if w.show_stats {
                                w.show_stats = false;
                            } else {
                                w.clear_selection();
                            }
                        } else if let Some(s) = o.slides_mut() {
                            if s.show_grid {
                                s.show_grid = false;
                            } else {
                                s.clear_selection();
                            }
                        } else if let Some(p) = o.pdf_mut() {
                            p.clear_selection();
                        }
                    }
                    TabViewer::Table(t) => t.clear_selection(),
                    TabViewer::Spreadsheet(s) => s.clear_selection(),
                    _ => {}
                }
            }
            return;
        }

        // Do not let Enter in a page, row, or filter input also advance a search.
        let find_focused = self
            .focused_tab()
            .is_some_and(|t| ctx.memory(|m| m.has_focus(t.find_id())));
        let f3 = ctx.input(|i| i.key_pressed(Key::F3));
        if (f3 || ((enter || shift_enter) && (!typing_in_widget || find_focused)))
            && !self.is_slides_presenting()
        {
            if let Some(tab) = self.focused_tab_mut()
                && tab.search.open
            {
                ctx.input_mut(|i| {
                    i.events.retain(|e| {
                        !matches!(
                            e,
                            Event::Key {
                                key: Key::Enter,
                                ..
                            }
                        )
                    })
                });
                tab.find_next(if shift_held { -1 } else { 1 }, ctx);
                return;
            } else if f3 {
                self.run_command(Command::Search, ctx);
                return;
            }
        }
        if typing_in_widget {
            return;
        }
        if ctrl_shift_c {
            self.run_command(Command::CopyHeaders, ctx);
        } else if ctrl_c {
            self.run_command(Command::Copy, ctx);
        }

        // During PowerPoint-style fullscreen presentation, route arrow/space/page keys cleanly to presentation stepper
        if self.is_slides_presenting() {
            if let Some(tab) = self.focused_tab_mut() {
                if let TabViewer::Office(o) = &mut tab.viewer {
                    if let Some(s) = o.slides_mut() {
                        if !s.show_grid {
                            if arrow_left || page_up || arrow_up {
                                s.presentation_step(-1, ctx);
                            }
                            if arrow_right || page_down || arrow_down || key_space {
                                s.presentation_step(1, ctx);
                            }
                        }
                    }
                }
            }
            return;
        }

        if key_i {
            self.set_theme(self.theme.next(), ctx);
        }

        let mut command = if ctrl_0 {
            Some(Command::Zoom(ZoomAction::Reset))
        } else if zoom_in {
            Some(Command::Zoom(ZoomAction::In))
        } else if zoom_out {
            Some(Command::Zoom(ZoomAction::Out))
        } else {
            None
        };
        if let Some(tab) = self.focused_tab_mut() {
            use Command::*;
            let is_image = matches!(tab.viewer, TabViewer::Image(_));
            let native_slides = matches!(&tab.viewer,TabViewer::Office(o) if o.slides().is_some());
            let is_slides = tab.kind == FileKind::Slides;
            let preview_pdf = matches!(&tab.viewer,TabViewer::Office(o) if o.pdf().is_some());
            let paged =
                matches!(tab.viewer, TabViewer::Pdf(_) | TabViewer::Office(_)) && !native_slides;
            let grid = matches!(&tab.viewer,TabViewer::Office(o) if o.slides().is_some_and(|s|s.show_grid));
            if is_image || native_slides || paged {
                if key_g && native_slides {
                    command = Some(Grid);
                }
                if !grid {
                    if page_up
                        || ((is_image || is_slides) && arrow_left)
                        || (native_slides && arrow_up)
                    {
                        command = Some(Step(-1));
                    }
                    if page_down
                        || ((is_image || is_slides) && arrow_right)
                        || (is_slides && key_space)
                        || (native_slides && arrow_down)
                    {
                        command = Some(Step(1));
                    }
                    if key_f || (key_0 && (is_image || is_slides)) {
                        command = Some(Fit);
                    }
                    if key_1 && (paged || is_image) {
                        command = Some(if is_image { Actual } else { Single });
                    }
                    if key_2 && paged {
                        command = Some(Double);
                    }
                    if key_w && paged {
                        command = Some(Width);
                    }
                    if (key_r || shift_r) && (is_image || preview_pdf || tab.kind == FileKind::Pdf)
                    {
                        command = Some(if shift_r { RotateBack } else { Rotate });
                    }
                    if key_space && is_image {
                        command = Some(PlayPause);
                    }
                    if key_c && is_image {
                        command = Some(Checker);
                    }
                }
            }
            let dy = i32::from(arrow_down) - i32::from(arrow_up);
            let pages = i32::from(page_down) - i32::from(page_up);
            match &mut tab.viewer {
                TabViewer::Pdf(v) => {
                    if ctrl_a {
                        v.select_current_page();
                    }
                    if dy != 0 {
                        v.scroll_by_delta(dy as f32 * 96.0, ctx);
                    }
                }
                TabViewer::Office(o) => {
                    if let Some(w) = o.word_mut() {
                        if ctrl_a {
                            w.select_current_page();
                        }
                        if dy != 0 {
                            w.scroll_by_delta(dy as f32 * 96.0, ctx);
                        }
                    } else if let Some(p) = o.pdf_mut() {
                        if ctrl_a {
                            p.select_current_page();
                        }
                        if dy != 0 {
                            p.scroll_by_delta(dy as f32 * 96.0, ctx);
                        }
                    }
                }
                TabViewer::Markdown(m) if ctrl_u => {
                    command = Some(if m.show_raw { Read } else { Source })
                }
                TabViewer::Text(_) if alt_z => command = Some(Wrap),
                TabViewer::Table(t) if dy != 0 || pages != 0 => {
                    t.scroll_by_delta((dy * 72 + pages * 480) as f32, ctx)
                }
                TabViewer::Spreadsheet(s) => {
                    if ctrl_a {
                        s.select_all(ctx);
                    }
                    let dx = i32::from(arrow_right) - i32::from(arrow_left);
                    if dy != 0 || dx != 0 || pages != 0 {
                        s.move_selection((dy + pages * 18) as isize, dx as isize, shift_held, ctx);
                    }
                }
                _ => {}
            }
        }
        if let Some(action) = command {
            self.run_command(action, ctx);
        }
    }

    /// Render a single tab inside a uniquely namespaced `ui.push_id(tab.id)` scope
    /// so even two PDFs or two TSVs side-by-side in Split View never collide widget IDs!
    fn render_tab_contents(
        tab: &mut Tab,
        ui: &mut Ui,
        theme: AppTheme,
        wheel: ModifierWheel,
        translate_highlights: &[(usize, [f32; 4])],
        ctx: &Context,
    ) -> (bool, bool, Option<PathBuf>, bool) {
        let mut animating = false;
        let mut first_readable = false;
        let mut open_new_path = None;
        let mut title_changed = false;

        ui.push_id(tab.id, |ui| match &mut tab.viewer {
            TabViewer::Image(img) => {
                let (nav_delta, img_anim, first_paint) = img.ui(ui, theme, wheel);
                animating |= img_anim;
                first_readable |= first_paint;
                if nav_delta != 0 {
                    title_changed = tab.navigate_image(nav_delta, ctx);
                }
            }
            TabViewer::Pdf(pdf) => {
                animating |= pdf.ui(ui, theme, &mut tab.search, wheel, translate_highlights);
            }
            TabViewer::Markdown(m) => {
                open_new_path = m.ui(ui, theme, &mut tab.search, wheel);
                first_readable = true;
            }
            TabViewer::Table(t) => {
                animating |= t.ui(ui, theme, &mut tab.search, wheel);
                first_readable = true;
            }
            TabViewer::Spreadsheet(s) => {
                s.ui(ui, theme, &mut tab.search, wheel);
                first_readable = s.has_rendered;
            }
            TabViewer::Office(o) => {
                animating |= o.ui(ui, theme, &mut tab.search, wheel, translate_highlights);
                first_readable = o.has_rendered;
            }
            TabViewer::Text(t) => {
                t.ui(ui, theme, &mut tab.search, wheel);
                first_readable = true;
            }
        });

        (animating, first_readable, open_new_path, title_changed)
    }
}

impl eframe::App for PeekViewApp {
    fn raw_input_hook(&mut self, ctx: &Context, raw_input: &mut egui::RawInput) {
        self.wheel_override = ModifierWheel::default();

        // Check which pane the pointer is currently hovering over so Split View routes
        // ScrollArea vs custom canvas wheel handling accurately per hovered pane!
        let hover_tab_idx = ctx.input(|i| i.pointer.hover_pos()).and_then(|pos| {
            if let Some(r_idx) = self.split_tab {
                if self.right_pane_rect.contains(pos) {
                    return Some(r_idx);
                }
            }
            if !self.tabs.is_empty() {
                Some(self.primary_tab.min(self.tabs.len() - 1))
            } else {
                None
            }
        });
        let uses_egui_scroll = hover_tab_idx
            .and_then(|i| self.tabs.get(i))
            .map(|t| t.viewer.uses_egui_scroll())
            .unwrap_or(false);

        let top_mods = ctx.input(|i| i.modifiers);

        let mut rewritten = Vec::with_capacity(raw_input.events.len());
        for ev in std::mem::take(&mut raw_input.events) {
            match ev {
                Event::Zoom(_) if top_mods.ctrl || top_mods.command || top_mods.alt => {}
                Event::MouseWheel {
                    unit,
                    delta,
                    phase,
                    source,
                    modifiers,
                } => {
                    let alt = modifiers.alt || top_mods.alt;
                    let ctrl =
                        modifiers.ctrl || modifiers.command || top_mods.ctrl || top_mods.command;
                    let shift = modifiers.shift || top_mods.shift;

                    let unit_scale = match unit {
                        MouseWheelUnit::Point => 1.0,
                        MouseWheelUnit::Line => 36.0,
                        MouseWheelUnit::Page => 320.0,
                    };
                    let dx = delta.x * unit_scale;
                    let dy = delta.y * unit_scale;
                    let dominant = if dy.abs() >= dx.abs() { dy } else { dx };

                    if alt {
                        self.wheel_override.zoom_delta += dominant;
                    } else if ctrl {
                        if uses_egui_scroll {
                            rewritten.push(Event::MouseWheel {
                                unit: MouseWheelUnit::Point,
                                delta: Vec2::new(dominant * 1.45, 0.0),
                                phase,
                                source,
                                modifiers: Modifiers::NONE,
                            });
                        } else {
                            self.wheel_override.horiz_delta += dominant;
                        }
                    } else if shift {
                        if uses_egui_scroll {
                            rewritten.push(Event::MouseWheel {
                                unit: MouseWheelUnit::Point,
                                delta: Vec2::new(0.0, dominant * 1.45),
                                phase,
                                source,
                                modifiers: Modifiers::NONE,
                            });
                        } else {
                            self.wheel_override.vert_delta += dominant;
                        }
                    } else {
                        rewritten.push(Event::MouseWheel {
                            unit,
                            delta,
                            phase,
                            source,
                            modifiers,
                        });
                    }
                }
                other => rewritten.push(other),
            }
        }
        raw_input.events = rewritten;
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let wheel = if self.palette.is_some()
            || self.translator.is_settings_open()
            || egui::Popup::is_any_open(&ctx)
        {
            ModifierWheel::default()
        } else {
            self.wheel_override
        };

        if !self.first_frame_done {
            self.perf.mark_window_appeared();
            self.first_frame_done = true;
        }

        if !self.fonts_applied {
            if let Some(handle) = self.font_loader.as_ref() {
                if handle.is_finished() {
                    if let Some(h) = self.font_loader.take() {
                        if let Ok(defs) = h.join() {
                            ctx.set_fonts(defs);
                            self.fonts_applied = true;
                            ctx.request_repaint();
                        }
                    }
                } else {
                    ctx.request_repaint_after(Duration::from_millis(8));
                }
            }
        }

        // Open incoming double-clicked files from Windows Explorer as NEW tabs (never losing open tabs!).
        let mut incoming_reqs = Vec::new();
        if let Some(rx) = &self.ipc_rx {
            while let Ok(req) = rx.try_recv() {
                incoming_reqs.push(req);
            }
        }
        for req in incoming_reqs {
            if let Some(path) = req.path {
                self.bench_report_written = false;
                self.open_file(path, req.send_qpc, true, &ctx);
            }
        }

        self.handle_global_shortcuts(&ctx);

        let dt = self.perf.on_frame(false);

        // Poll background workers for visible tabs (focused + optional split partner).
        let mut animating = false;
        let focused_idx = self.focused_tab_idx();
        let mut poll_indices = Vec::new();
        if !self.tabs.is_empty() {
            let p = self.primary_tab.min(self.tabs.len() - 1);
            poll_indices.push(p);
            if let Some(r) = self.split_tab {
                if r < self.tabs.len() && r != p {
                    poll_indices.push(r);
                }
            }
        }
        for idx in poll_indices {
            let is_focused = focused_idx == Some(idx);
            let tab = &mut self.tabs[idx];
            match &mut tab.viewer {
                TabViewer::Image(img) => {
                    let (anim, ready) = img.poll(&ctx, dt);
                    animating |= anim;
                    if ready && is_focused {
                        self.perf.mark_first_readable();
                    }
                }
                TabViewer::Pdf(pdf) => {
                    let (anim, ready) = pdf.poll(&ctx, dt, &mut tab.search);
                    animating |= anim;
                    if ready && is_focused {
                        self.perf.mark_first_readable();
                    }
                }
                TabViewer::Table(t) => {
                    animating |= t.poll(&ctx, dt, &mut tab.search);
                }
                TabViewer::Spreadsheet(s) => {
                    animating |= s.poll(&ctx, dt, &mut tab.search);
                }
                TabViewer::Office(o) => {
                    let (anim, ready) = o.poll(&ctx, dt, &mut tab.search);
                    animating |= anim;
                    if ready && is_focused {
                        self.perf.mark_first_readable();
                    }
                }
                TabViewer::Text(t) => {
                    animating |= t.poll(&mut tab.search);
                }
                TabViewer::Markdown(m) => {
                    animating |= m.poll(&ctx, &mut tab.search);
                }
            }
        }

        animating |= self.translator.poll(&ctx);

        // Optional automated interactive stress pass (`--bench-stress N`)
        let content_ready = self
            .focused_tab()
            .map(|t| t.viewer.is_readable())
            .unwrap_or(true);
        if content_ready && self.bench_stress_remaining > 0 {
            if !self.bench_stress_started {
                self.bench_stress_started = true;
                self.perf.reset_frame_samples();
            }
            self.bench_stress_remaining -= 1;
            let remain = self.bench_stress_remaining;
            if let Some(tab) = self.focused_tab_mut() {
                match &mut tab.viewer {
                    TabViewer::Image(img) => {
                        let f = if remain % 2 == 0 { 1.015 } else { 1.0 / 1.015 };
                        img.zoom_by(f, None, &ctx);
                    }
                    TabViewer::Pdf(pdf) => pdf.scroll_by_delta(28.0, &ctx),
                    TabViewer::Table(t) => t.scroll_by_delta(48.0, &ctx),
                    TabViewer::Spreadsheet(s) => s.scroll_by_delta(48.0, &ctx),
                    _ => {}
                }
            }
            animating = true;
            ctx.request_repaint();
        }

        let presenting_now = self.is_slides_presenting();
        let show_chrome = if presenting_now {
            self.fullscreen_chrome_open = false;
            false
        } else if !self.fullscreen {
            self.fullscreen_chrome_open = false;
            true
        } else {
            let py = ctx.input(|i| i.pointer.hover_pos().map(|p| p.y));
            let editing = self
                .focused_tab()
                .is_some_and(|t| ctx.memory(|m| m.has_focus(t.jump_id())));
            if self.focus_jump.is_some() || editing || egui::Popup::is_any_open(&ctx) {
                self.fullscreen_chrome_open = true;
            } else if let Some(y) = py {
                if y < 22.0 {
                    self.fullscreen_chrome_open = true;
                } else if y > 94.0 {
                    self.fullscreen_chrome_open = false;
                }
            }
            self.fullscreen_chrome_open
        };

        if show_chrome {
            // Row 1: Settings & Action Toolbar on top; Row 2: Document Filename Tab Strip below!
            self.draw_top_bar(ui);
            self.draw_tab_bar(ui);
        }

        if !self.fullscreen && !presenting_now && !self.tabs.is_empty() {
            self.draw_status_bar(ui);
        }

        let pal = self.theme.palette();
        let mut open_from_md: Option<PathBuf> = None;
        let mut title_changed = false;
        let mut mark_readable = false;

        // Detect pointer press inside left/right split pane to switch active focus immediately.
        let click_pos = ui.input(|i| {
            if i.pointer.primary_pressed()
                && self.palette.is_none()
                && !self.translator.is_settings_open()
            {
                i.pointer.interact_pos()
            } else {
                None
            }
        });
        if let (Some(pos), Some(_)) = (click_pos, self.split_tab) {
            if !presenting_now
                && ctx
                    .layer_id_at(pos)
                    .is_none_or(|l| l.order == Order::Background)
            {
                if self.right_pane_rect.contains(pos) && !self.split_focus_right {
                    self.split_focus_right = true;
                    title_changed = true;
                } else if self.left_pane_rect.contains(pos) && self.split_focus_right {
                    self.split_focus_right = false;
                    title_changed = true;
                }
            }
        }

        let hover_pos = ui.input(|i| i.pointer.hover_pos());

        // Render Split Right Pane (if enabled & not in fullscreen PPT presentation) BEFORE CentralPanel
        let valid_split = if presenting_now {
            None
        } else {
            self.split_tab
                .filter(|&r| r < self.tabs.len() && r != self.primary_tab)
        };
        if let Some(right_idx) = valid_split {
            let right_focused = self.split_focus_right;
            let right_wheel = if hover_pos
                .map(|p| self.right_pane_rect.contains(p))
                .unwrap_or(false)
            {
                wheel
            } else {
                ModifierWheel::default()
            };
            // egui remembers a panel in points. Keep the user's chosen ratio on
            // window resizes, including a temporary clamp at the minimum width.
            let width = ui.available_width();
            let previous_width = self.left_pane_rect.width() + self.right_pane_rect.width();
            let resized = (previous_width - width).abs() > 1.0;
            let minimum = 220.0;
            let maximum = (width - minimum).max(minimum);
            let preferred = (width * self.split_ratio).clamp(minimum, maximum);
            let range = if resized {
                preferred..=preferred
            } else {
                minimum..=maximum
            };
            let panel_resp = egui::Panel::right("peekview_split_right")
                .resizable(true)
                .default_size(preferred)
                .size_range(range)
                .frame(
                    Frame::NONE
                        .fill(pal.stage_bg)
                        .stroke(Stroke::new(1.0, pal.border)),
                )
                .show(ui, |ui| {
                    // Subtle 2px top focus indicator bar so user always sees which pane is focused.
                    let top_r = ui.available_rect_before_wrap();
                    let bar = Rect::from_min_size(top_r.min, Vec2::new(top_r.width(), 2.5));
                    ui.painter().rect_filled(
                        bar,
                        0.0,
                        if right_focused {
                            pal.accent
                        } else {
                            Color32::TRANSPARENT
                        },
                    );
                    ui.add_space(2.5);

                    let tab = &mut self.tabs[right_idx];
                    let hl = if self.translation_tab == Some(tab.id) {
                        self.translator.active_pdf_highlights()
                    } else {
                        &[]
                    };
                    let (anim, ready, md_open, t_chg) =
                        Self::render_tab_contents(tab, ui, self.theme, right_wheel, hl, &ctx);
                    animating |= anim;
                    if ready && right_focused {
                        mark_readable = true;
                    }
                    if md_open.is_some() {
                        open_from_md = md_open;
                    }
                    title_changed |= t_chg;
                });
            let right_rect = panel_resp.response.rect;
            if !resized && (right_rect.width() - self.right_pane_rect.width()).abs() > 0.1 {
                self.split_ratio = right_rect.width() / width;
            }
            self.right_pane_rect = right_rect;
        } else {
            self.right_pane_rect = Rect::NOTHING;
        }

        let left_panel_resp = egui::CentralPanel::default()
            .frame(Frame::NONE.fill(pal.stage_bg))
            .show(ui, |ui| {
                if self.tabs.is_empty() {
                    self.draw_empty_home(ui);
                    return;
                }
                let left_idx = if presenting_now {
                    self.focused_tab_idx()
                        .unwrap_or(self.primary_tab)
                        .min(self.tabs.len() - 1)
                } else {
                    self.primary_tab.min(self.tabs.len() - 1)
                };
                let left_focused = valid_split.is_none() || !self.split_focus_right;
                let left_wheel = if valid_split.is_none()
                    || hover_pos
                        .map(|p| self.left_pane_rect.contains(p))
                        .unwrap_or(true)
                {
                    wheel
                } else {
                    ModifierWheel::default()
                };

                if valid_split.is_some() {
                    let top_r = ui.available_rect_before_wrap();
                    let bar = Rect::from_min_size(top_r.min, Vec2::new(top_r.width(), 2.5));
                    ui.painter().rect_filled(
                        bar,
                        0.0,
                        if left_focused {
                            pal.accent
                        } else {
                            Color32::TRANSPARENT
                        },
                    );
                    ui.add_space(2.5);
                }

                let tab = &mut self.tabs[left_idx];
                let hl = if self.translation_tab == Some(tab.id) {
                    self.translator.active_pdf_highlights()
                } else {
                    &[]
                };
                let (anim, ready, md_open, t_chg) =
                    Self::render_tab_contents(tab, ui, self.theme, left_wheel, hl, &ctx);
                animating |= anim;
                if ready && left_focused {
                    mark_readable = true;
                }
                if md_open.is_some() {
                    open_from_md = md_open;
                }
                title_changed |= t_chg;
            });
        self.left_pane_rect = left_panel_resp.response.rect;

        // Drain viewer-initiated presentation & toast requests cleanly
        let mut req_start_present: Option<bool> = None;
        let mut req_exit_present = false;
        let mut viewer_toast: Option<String> = None;
        for tab in &mut self.tabs {
            match &mut tab.viewer {
                TabViewer::Office(o) => {
                    if let Some(s) = o.slides_mut() {
                        if let Some(from_beg) = s.take_present_start_request() {
                            req_start_present = Some(from_beg);
                        }
                        if s.take_present_exit_request() {
                            req_exit_present = true;
                        }
                        if let Some(msg) = s.take_pending_toast() {
                            viewer_toast = Some(msg);
                        }
                    } else if let Some(w) = o.word_mut() {
                        if let Some(msg) = w.take_pending_toast() {
                            viewer_toast = Some(msg);
                        }
                    }
                }
                TabViewer::Spreadsheet(xls) => {
                    if let Some(msg) = xls.take_pending_toast() {
                        viewer_toast = Some(msg);
                    }
                }
                _ => {}
            }
        }
        if req_exit_present {
            self.exit_slides_presentation(&ctx);
        } else if let Some(from_beg) = req_start_present {
            self.start_slides_presentation(from_beg, &ctx);
        }
        if let Some(msg) = viewer_toast {
            self.show_toast(msg);
        }

        if mark_readable {
            self.perf.mark_first_readable();
        }
        if title_changed {
            self.update_window_title(&ctx);
        }
        if let Some(img_path) = open_from_md {
            // Opening an embedded image from Markdown creates a new tab without losing the Markdown!
            self.open_file(img_path, qpc_now(), true, &ctx);
        }

        if !presenting_now {
            self.draw_search_pill(&ctx);
        }

        if let Some(msg) = self
            .translator
            .draw_ui(&ctx, self.theme, &mut self.settings)
        {
            self.show_toast(msg);
        }

        self.draw_feedback(&ctx, presenting_now);
        self.draw_palette(&ctx);

        if animating {
            self.perf.note_active();
            ctx.request_repaint();
        } else if !self.perf.is_idle() {
            ctx.request_repaint_after(Duration::from_millis(360));
        }

        let ready_after_paint = self
            .focused_tab()
            .map(|t| t.viewer.is_readable())
            .unwrap_or(true);
        if ready_after_paint && self.bench_stress_remaining == 0 {
            if self.bench.exit_after_hot_open {
                if self.perf.timing.last_hot_open_readable_ms.is_some() {
                    self.write_bench_report_if_configured();
                    self.cancel_all_background_tasks();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            } else {
                if self.bench.out_json.is_some() && !self.bench_report_written {
                    self.write_bench_report_if_configured();
                }
                if self.bench.auto_exit_after_readable {
                    self.cancel_all_background_tasks();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cancel_all_background_tasks();
        self.write_bench_report_if_configured();
    }
}

fn reconcile_indices_after_close(
    len_after: usize,
    removed_idx: usize,
    primary_tab: usize,
    split_tab: Option<usize>,
    split_focus_right: bool,
) -> (usize, Option<usize>, bool) {
    if len_after == 0 {
        return (0, None, false);
    }

    let new_primary = if primary_tab == removed_idx {
        removed_idx.min(len_after - 1)
    } else if primary_tab > removed_idx {
        primary_tab - 1
    } else {
        primary_tab
    };

    let (new_split, new_focus_right) = if let Some(r) = split_tab {
        let candidate = if r == removed_idx {
            (0..len_after).find(|&i| i != new_primary)
        } else if r > removed_idx {
            Some(r - 1)
        } else {
            Some(r)
        };
        let valid_r = candidate.filter(|&ri| ri != new_primary);
        if valid_r.is_none() {
            (None, false)
        } else {
            (valid_r, split_focus_right)
        }
    } else {
        (None, false)
    };

    (new_primary, new_split, new_focus_right)
}

#[cfg(test)]
mod tests {
    use super::reconcile_indices_after_close;

    #[test]
    fn tab_close_index_reconciliation() {
        // Closing the only tab resets cleanly to empty state
        assert_eq!(
            reconcile_indices_after_close(0, 0, 0, None, false),
            (0, None, false)
        );
        // Closing tab before active shifts active index down by 1
        assert_eq!(
            reconcile_indices_after_close(2, 0, 2, None, false),
            (1, None, false)
        );
        // Closing active last tab clamps to new last tab
        assert_eq!(
            reconcile_indices_after_close(2, 2, 2, None, false),
            (1, None, false)
        );
        // Closing right split tab when 2 remain exits split view cleanly
        assert_eq!(
            reconcile_indices_after_close(1, 1, 0, Some(1), true),
            (0, None, false)
        );
        // Closing middle tab in 3-tab split (primary=0, split=2) shifts split down to 1
        assert_eq!(
            reconcile_indices_after_close(2, 1, 0, Some(2), true),
            (0, Some(1), true)
        );
    }
}
