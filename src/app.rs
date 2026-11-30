// Main application shell (`PeekViewApp`):
// - Multi-tab document manager so opening multiple files (via Explorer double-click, drag-drop,
//   Ctrl+O, or clicking embedded Markdown images) keeps every file open and instantaneously switchable
// - Optional Side-by-Side Split View (`Ctrl+\` / 「左右分屏」) to compare two files simultaneously
//   (e.g., academic PDF on the left + SVG chart or 300k-row TSV on the right)
// - Unified Light / EyeCare / Dark theme synchronized across the entire app & all tabs
// - Global modifier-wheel hook (`Alt`=zoom, `Ctrl`=left/right, `Shift`=up/down) for all file types

use crate::file_kind::FileKind;
use crate::ipc::{IpcOpenRequest, apply_dwm_dark_mode};
use crate::office_bridge::OfficeDocKind;
use crate::perf::{BenchConfig, PerfTracker, qpc_now};
use crate::settings::PeekViewSettings;
use crate::theme::AppTheme;
use crate::translator::NativeTranslator;
use crate::translator::hotkey::{CtrlTapMonitor, HotkeyTrigger, cursor_pos_in_client_logical};
use crate::ui_kit::{self, Icon, TabAction, ZoomAction};
use crate::viewer::image::{FitMode, ImagePreload, ImageViewer};
use crate::viewer::markdown::MarkdownViewer;
use crate::viewer::office::OfficeViewer;
use crate::viewer::pdf::{PdfFitMode, PdfPageLayout, PdfPreload, PdfViewer};
use crate::viewer::slides::SlidesFitMode;
use crate::viewer::spreadsheet::SpreadsheetViewer;
use crate::viewer::table::TableViewer;
use crate::viewer::text::TextViewer;
use crate::viewer::{ModifierWheel, SearchState};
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
            FileKind::Table { delimiter } => {
                TabViewer::Table(TableViewer::open(path.clone(), delimiter, Some(ctx.clone())))
            }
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
    let sa = a.to_string_lossy();
    let sb = b.to_string_lossy();
    let ca = sa.strip_prefix(r"\\?\").unwrap_or(&sa);
    let cb = sb.strip_prefix(r"\\?\").unwrap_or(&sb);
    ca.eq_ignore_ascii_case(cb)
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
    focus_page_input: bool,
    focus_row_input: bool,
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
            focus_page_input: false,
            focus_row_input: false,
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
                            let anchor = hover_pos
                                .map(|p| Rect::from_center_size(p, Vec2::new(80.0, 20.0)));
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
        if let Some(tab) = self.focused_tab() {
            let raw = tab.path.display().to_string();
            let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
            let _ = std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", clean))
                .spawn();
            self.show_toast("已在资源管理器中选中当前文件");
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
        if !path.exists() {
            self.show_toast(format!("文件不存在: {}", path.display()));
            return;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path);

        // If already open in a tab, jump straight to it (preserving zoom, scroll, and page!).
        if let Some(existing_idx) = self.tabs.iter().position(|t| paths_equal_win(&t.path, &canon))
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
            self.show_toast("已开启左右分屏对比（点击任意一侧切换操作焦点）");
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
        let picked = rfd::FileDialog::new()
            .add_filter(
                "支持的文件",
                &[
                    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "svg", "pdf",
                    "xlsx", "xlsm", "xlsb", "xls", "ods", "docx", "doc", "pptx", "ppt", "md",
                    "markdown", "tsv", "csv", "txt", "log", "json", "toml", "yaml", "yml",
                ],
            )
            .add_filter("所有文件", &["*"])
            .pick_files();
        if let Some(files) = picked {
            for p in files {
                self.open_file(p, qpc_now(), true, ctx);
            }
        }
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
            let file_str = self
                .focused_tab()
                .map(|t| t.path.display().to_string());
            let report = self.perf.build_report(file_str);
            if let Ok(json) = serde_json::to_string_pretty(&report) {
                let _ = std::fs::write(out_path, json);
                self.bench_report_written = true;
            }
        }
    }

    fn handle_global_shortcuts(&mut self, ctx: &Context) {
        let typing_in_widget = ctx.egui_wants_keyboard_input();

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
                ctrl && i.key_pressed(Key::G),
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
            if let Some(tab) = self.focused_tab_mut() {
                match &mut tab.viewer {
                    TabViewer::Pdf(p) => p.toggle_sidebar(ctx),
                    TabViewer::Markdown(m) => m.show_outline = !m.show_outline,
                    TabViewer::Office(o) => {
                        if let Some(w) = o.word_mut() {
                            w.toggle_sidebar(ctx);
                        } else if let Some(s) = o.slides_mut() {
                            s.show_sidebar = !s.show_sidebar;
                        } else if let Some(p) = o.pdf_mut() {
                            p.toggle_sidebar(ctx);
                        }
                    }
                    _ => {}
                }
            }
        }

        if f11 {
            self.toggle_fullscreen(ctx);
        }

        if (f5 || shift_f5) && !typing_in_widget {
            let is_slides = self
                .focused_tab()
                .is_some_and(|t| matches!(&t.viewer, TabViewer::Office(o) if o.kind == OfficeDocKind::Slides));
            if is_slides {
                self.start_slides_presentation(f5, ctx);
                return;
            }
        }

        if ctrl_f {
            if let Some(tab) = self.focused_tab_mut() {
                if !matches!(tab.viewer, TabViewer::Image(_)) {
                    tab.search.open = true;
                    tab.search.focus_requested = true;
                    ctx.request_repaint();
                }
            }
        }

        let ctrl_alt_t = ctx.input(|i| {
            (i.modifiers.ctrl || i.modifiers.command) && i.modifiers.alt && i.key_pressed(Key::T)
        });
        let wnd_trigger = self.ctrl_monitor.take_trigger();
        self.ctrl_monitor
            .set_max_tap_ms(self.translator.ctrl_tap_max_ms());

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
            } else if self.fullscreen {
                self.toggle_fullscreen(ctx);
            } else if let Some(tab) = self.focused_tab_mut() {
                if tab.search.open {
                    tab.search.open = false;
                    tab.search.query.clear();
                    tab.search.reset_results();
                    ctx.request_repaint();
                } else {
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
            }
        }

        if enter || shift_enter {
            let delta = if shift_enter { -1 } else { 1 };
            if let Some(tab) = self.focused_tab_mut() {
                if tab.search.open {
                    match &mut tab.viewer {
                        TabViewer::Pdf(p) => p.jump_search_match(delta, &mut tab.search, ctx),
                        TabViewer::Table(t) => t.jump_search_match(delta, &mut tab.search, ctx),
                        TabViewer::Spreadsheet(s) => {
                            s.jump_search_match(delta, &mut tab.search, ctx)
                        }
                        TabViewer::Office(o) => o.jump_search_match(delta, &mut tab.search, ctx),
                        TabViewer::Text(t) => t.jump_search_match(delta, &mut tab.search, ctx),
                        TabViewer::Markdown(m) => m.jump_search_match(delta, &mut tab.search, ctx),
                        _ => {}
                    }
                }
            }
        }

        if ctrl_shift_c && !typing_in_widget {
            let copied = self.focused_tab().and_then(|t| match &t.viewer {
                TabViewer::Table(tbl) => tbl.selected_text_with_headers(),
                TabViewer::Spreadsheet(xls) => xls.selected_text_with_headers(),
                _ => None,
            });
            if let Some(sel) = copied {
                self.copy_to_clipboard(sel, ctx);
            }
        } else if ctrl_c && !typing_in_widget {
            enum CopyKind {
                Image,
                Text(String),
                None,
            }
            let action = match self.focused_tab().map(|t| &t.viewer) {
                Some(TabViewer::Image(_)) => CopyKind::Image,
                Some(TabViewer::Pdf(p)) => p
                    .selected_text()
                    .map(CopyKind::Text)
                    .unwrap_or(CopyKind::None),
                Some(TabViewer::Table(tbl)) => tbl
                    .selected_text()
                    .map(CopyKind::Text)
                    .unwrap_or(CopyKind::None),
                Some(TabViewer::Spreadsheet(xls)) => xls
                    .selected_text()
                    .map(CopyKind::Text)
                    .unwrap_or(CopyKind::None),
                Some(TabViewer::Office(o)) => {
                    if let Some(w) = o.word() {
                        w.selected_text()
                            .map(CopyKind::Text)
                            .unwrap_or(CopyKind::None)
                    } else if let Some(s) = o.slides() {
                        s.selected_text()
                            .or_else(|| s.current_slide_text())
                            .map(CopyKind::Text)
                            .unwrap_or(CopyKind::None)
                    } else if let Some(p) = o.pdf() {
                        p.selected_text()
                            .map(CopyKind::Text)
                            .unwrap_or(CopyKind::None)
                    } else {
                        CopyKind::None
                    }
                }
                _ => CopyKind::None,
            };
            match action {
                CopyKind::Image => self.copy_active_image_to_clipboard(),
                CopyKind::Text(sel) => self.copy_to_clipboard(sel, ctx),
                CopyKind::None => {}
            }
        }

        if typing_in_widget {
            return;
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

        if ctrl_0 {
            if let Some(tab) = self.focused_tab_mut() {
                match &mut tab.viewer {
                    TabViewer::Image(v) => v.set_fit_window(ctx),
                    TabViewer::Pdf(v) => v.set_fit_width(ctx),
                    TabViewer::Table(v) => v.reset_scale(),
                    TabViewer::Spreadsheet(v) => v.reset_scale(),
                    TabViewer::Office(o) => {
                        let is_slides = o.kind == OfficeDocKind::Slides;
                        if let Some(w) = o.word_mut() {
                            w.set_fit_width(ctx);
                        } else if let Some(s) = o.slides_mut() {
                            s.set_fit_stage(ctx);
                        } else if let Some(p) = o.pdf_mut() {
                            if is_slides {
                                p.set_fit_page(ctx);
                            } else {
                                p.set_fit_width(ctx);
                            }
                        }
                    }
                    TabViewer::Text(v) => v.reset_font(),
                    TabViewer::Markdown(v) => v.reset_scale(),
                }
            }
        }

        let mut title_changed = false;
        let mut focus_page = false;
        let mut focus_row = false;
        let mut close_translator = false;

        if let Some(tab) = self.focused_tab_mut() {
            match &mut tab.viewer {
                TabViewer::Image(img) => {
                    if arrow_left || page_up {
                        if let Some(p) = img.step(-1, ctx) {
                            tab.title = Tab::filename_of(&p);
                            tab.path = p;
                            title_changed = true;
                        }
                    }
                    if arrow_right || page_down {
                        if let Some(p) = img.step(1, ctx) {
                            tab.title = Tab::filename_of(&p);
                            tab.path = p;
                            title_changed = true;
                        }
                    }
                    if key_1 {
                        img.set_actual_size(ctx);
                    }
                    if key_0 || key_f {
                        img.set_fit_window(ctx);
                    }
                    if zoom_in {
                        img.zoom_by(1.22, None, ctx);
                    }
                    if zoom_out {
                        img.zoom_by(1.0 / 1.22, None, ctx);
                    }
                    if key_r {
                        img.rotate_cw(ctx);
                    }
                    if shift_r {
                        img.rotate_ccw(ctx);
                    }
                    if key_c {
                        img.show_checkerboard = !img.show_checkerboard;
                    }
                    if key_space {
                        img.gif_paused = !img.gif_paused;
                    }
                }
                TabViewer::Pdf(pdf) => {
                    if ctrl_a {
                        pdf.select_current_page();
                    }
                    if ctrl_g {
                        focus_page = true;
                    }
                    if key_1 {
                        pdf.set_page_layout(PdfPageLayout::SinglePage, ctx);
                    }
                    if key_2 {
                        pdf.set_page_layout(PdfPageLayout::TwoPageSpread, ctx);
                    }
                    if arrow_down {
                        pdf.scroll_by_delta(96.0, ctx);
                    }
                    if arrow_up {
                        pdf.scroll_by_delta(-96.0, ctx);
                    }
                    let step_pages = if pdf.page_layout == PdfPageLayout::TwoPageSpread {
                        2
                    } else {
                        1
                    };
                    if page_down {
                        let next = (pdf.current_page + 1 + step_pages).min(pdf.page_count());
                        pdf.jump_to_page(next, ctx);
                    }
                    if page_up {
                        let prev = (pdf.current_page + 1).saturating_sub(step_pages).max(1);
                        pdf.jump_to_page(prev, ctx);
                    }
                    if key_w {
                        pdf.set_fit_width(ctx);
                    }
                    if key_f {
                        pdf.set_fit_page(ctx);
                    }
                    if key_r {
                        pdf.rotate_cw(ctx);
                        close_translator = true;
                    }
                    if shift_r {
                        pdf.rotate_ccw(ctx);
                        close_translator = true;
                    }
                    if zoom_in {
                        pdf.zoom_by(1.18, None, ctx);
                    }
                    if zoom_out {
                        pdf.zoom_by(1.0 / 1.18, None, ctx);
                    }
                }
                TabViewer::Markdown(m) => {
                    if ctrl_u {
                        m.toggle_raw(ctx);
                    }
                    if zoom_in {
                        m.zoom_scale(0.1);
                    }
                    if zoom_out {
                        m.zoom_scale(-0.1);
                    }
                }
                TabViewer::Text(t) => {
                    if alt_z {
                        t.word_wrap = !t.word_wrap;
                    }
                    if zoom_in {
                        t.zoom_font(1.5);
                    }
                    if zoom_out {
                        t.zoom_font(-1.5);
                    }
                }
                TabViewer::Table(t) => {
                    if ctrl_g {
                        focus_row = true;
                    }
                    if zoom_in {
                        t.zoom_scale(0.1);
                    }
                    if zoom_out {
                        t.zoom_scale(-0.1);
                    }
                    if arrow_down {
                        t.scroll_by_delta(72.0, ctx);
                    }
                    if arrow_up {
                        t.scroll_by_delta(-72.0, ctx);
                    }
                    if page_down {
                        t.scroll_by_delta(480.0, ctx);
                    }
                    if page_up {
                        t.scroll_by_delta(-480.0, ctx);
                    }
                }
                TabViewer::Spreadsheet(s) => {
                    if ctrl_a {
                        s.select_all(ctx);
                    }
                    if ctrl_g {
                        focus_row = true;
                    }
                    if zoom_in {
                        s.zoom_scale(0.1);
                    }
                    if zoom_out {
                        s.zoom_scale(-0.1);
                    }
                    if arrow_down {
                        s.move_selection(1, 0, shift_held, ctx);
                    }
                    if arrow_up {
                        s.move_selection(-1, 0, shift_held, ctx);
                    }
                    if arrow_right {
                        s.move_selection(0, 1, shift_held, ctx);
                    }
                    if arrow_left {
                        s.move_selection(0, -1, shift_held, ctx);
                    }
                    if page_down {
                        s.move_selection(18, 0, shift_held, ctx);
                    }
                    if page_up {
                        s.move_selection(-18, 0, shift_held, ctx);
                    }
                }
                TabViewer::Office(o) => {
                    let is_slides = o.kind == OfficeDocKind::Slides;
                    if let Some(w) = o.word_mut() {
                        if ctrl_a {
                            w.select_current_page();
                        }
                        if ctrl_g {
                            focus_page = true;
                        }
                        if key_1 {
                            w.set_page_layout(PdfPageLayout::SinglePage, ctx);
                        }
                        if key_2 {
                            w.set_page_layout(PdfPageLayout::TwoPageSpread, ctx);
                        }
                        let step_pages = if w.page_layout == PdfPageLayout::TwoPageSpread {
                            2
                        } else {
                            1
                        };
                        if arrow_down {
                            w.scroll_by_delta(96.0, ctx);
                        }
                        if arrow_up {
                            w.scroll_by_delta(-96.0, ctx);
                        }
                        if page_down {
                            let next = (w.current_page + 1 + step_pages).min(w.page_count());
                            w.jump_to_page(next, ctx);
                        }
                        if page_up {
                            let prev = (w.current_page + 1).saturating_sub(step_pages).max(1);
                            w.jump_to_page(prev, ctx);
                        }
                        if key_w {
                            w.set_fit_width(ctx);
                        }
                        if key_f {
                            w.set_fit_page(ctx);
                        }
                        if zoom_in {
                            w.zoom_by(1.18, None, ctx);
                        }
                        if zoom_out {
                            w.zoom_by(1.0 / 1.18, None, ctx);
                        }
                    } else if let Some(s) = o.slides_mut() {
                        if ctrl_g {
                            focus_page = true;
                        }
                        if key_g {
                            s.show_grid = !s.show_grid;
                            ctx.request_repaint();
                        }
                        if !s.show_grid {
                            if arrow_left || page_up || arrow_up {
                                s.step_slide(-1, ctx);
                            }
                            if arrow_right || page_down || arrow_down || key_space {
                                s.step_slide(1, ctx);
                            }
                            if key_0 || key_f {
                                s.set_fit_stage(ctx);
                            }
                            if zoom_in {
                                s.zoom_by(1.2, None, ctx);
                            }
                            if zoom_out {
                                s.zoom_by(1.0 / 1.2, None, ctx);
                            }
                        }
                    } else if let Some(pdf) = o.pdf_mut() {
                        if ctrl_a {
                            pdf.select_current_page();
                        }
                        if ctrl_g {
                            focus_page = true;
                        }
                        if key_1 {
                            pdf.set_page_layout(PdfPageLayout::SinglePage, ctx);
                        }
                        if key_2 {
                            pdf.set_page_layout(PdfPageLayout::TwoPageSpread, ctx);
                        }
                        let step_pages = if pdf.page_layout == PdfPageLayout::TwoPageSpread {
                            2
                        } else {
                            1
                        };
                        if is_slides && (arrow_right || key_space) {
                            let next = (pdf.current_page + 1 + step_pages).min(pdf.page_count());
                            pdf.jump_to_page(next, ctx);
                        } else if is_slides && arrow_left {
                            let prev = (pdf.current_page + 1).saturating_sub(step_pages).max(1);
                            pdf.jump_to_page(prev, ctx);
                        }
                        if arrow_down {
                            pdf.scroll_by_delta(96.0, ctx);
                        }
                        if arrow_up {
                            pdf.scroll_by_delta(-96.0, ctx);
                        }
                        if page_down {
                            let next = (pdf.current_page + 1 + step_pages).min(pdf.page_count());
                            pdf.jump_to_page(next, ctx);
                        }
                        if page_up {
                            let prev = (pdf.current_page + 1).saturating_sub(step_pages).max(1);
                            pdf.jump_to_page(prev, ctx);
                        }
                        if key_w {
                            pdf.set_fit_width(ctx);
                        }
                        if key_f || (is_slides && key_0) {
                            pdf.set_fit_page(ctx);
                        }
                        if key_r {
                            pdf.rotate_cw(ctx);
                            close_translator = true;
                        }
                        if shift_r {
                            pdf.rotate_ccw(ctx);
                            close_translator = true;
                        }
                        if zoom_in {
                            pdf.zoom_by(1.18, None, ctx);
                        }
                        if zoom_out {
                            pdf.zoom_by(1.0 / 1.18, None, ctx);
                        }
                    }
                }
            }
        }

        if close_translator && self.translator.is_popup_visible() {
            self.translator.close_popup();
        }
        if focus_page {
            self.focus_page_input = true;
        }
        if focus_row {
            self.focus_row_input = true;
        }
        if title_changed {
            self.update_window_title(ctx);
        }
    }

    /// Row 2 (directly BELOW settings toolbar, attached cleanly to the document stage):
    /// Modern layered tab strip with strictly disjoint click vs circular close (`×`) regions.
    fn draw_tab_bar(&mut self, ui: &mut Ui) {
        if self.tabs.is_empty() {
            return;
        }
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();
        let focused_idx = self.focused_tab_idx();

        let mut click_select: Option<usize> = None;
        let mut click_close: Option<usize> = None;
        let mut click_open_new = false;
        let mut click_toggle_split = false;

        egui::Panel::top("peekview_tabbar")
            .exact_size(36.0)
            .frame(
                Frame::NONE
                    .fill(pal.tab_bar_bg)
                    .inner_margin(Margin {
                        left: 10,
                        right: 10,
                        top: 4,
                        bottom: 4,
                    }),
            )
            .show(ui, |ui| {
                // Full-width 1px hairline bottom border along the tab strip
                let pr = ui.clip_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(pr.min.x, pr.max.y - 0.5),
                        Pos2::new(pr.max.x, pr.max.y - 0.5),
                    ],
                    Stroke::new(1.0, pal.border),
                );

                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let right_controls_w = if self.tabs.len() >= 2 { 104.0 } else { 0.0 };
                    let tabs_max_w = (ui.available_width() - right_controls_w).max(160.0);

                    ui.allocate_ui_with_layout(
                        Vec2::new(tabs_max_w, 28.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ScrollArea::horizontal()
                                .id_salt("peekview_tabs_scroll")
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .show(ui, |ui| {
                                    ui.horizontal_centered(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        for (idx, tab) in self.tabs.iter().enumerate() {
                                            let is_focused = focused_idx == Some(idx);
                                            let is_visible_other = (self.split_tab == Some(idx)
                                                || self.primary_tab == idx)
                                                && !is_focused;

                                            let split_tag = if self.split_tab.is_some() {
                                                if idx == self.primary_tab {
                                                    Some("左")
                                                } else if self.split_tab == Some(idx) {
                                                    Some("右")
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            };

                                            let badge_col = kind_badge_color(tab.kind);
                                            let display_name = truncate_chars(&tab.title, 26);
                                            let tip = format!(
                                                "{}\n点击切换标签 · 中键或点 × 关闭",
                                                tab.path.display()
                                            );

                                            match ui_kit::tab_item(
                                                ui,
                                                &pal,
                                                tab.id,
                                                tab.kind.badge(),
                                                badge_col,
                                                &display_name,
                                                split_tag,
                                                is_focused,
                                                is_visible_other,
                                                &tip,
                                            ) {
                                                TabAction::Close => click_close = Some(idx),
                                                TabAction::Select => click_select = Some(idx),
                                                TabAction::None => {}
                                            }
                                        }

                                        ui.add_space(2.0);
                                        if ui_kit::icon_button(
                                            ui,
                                            &pal,
                                            Icon::Plus,
                                            false,
                                            "打开新文件标签页 (Ctrl+O)",
                                        )
                                        .clicked()
                                        {
                                            click_open_new = true;
                                        }
                                    });
                                });
                        },
                    );

                    if self.tabs.len() >= 2 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let is_split = self.split_tab.is_some();
                            if ui_kit::tool_button(
                                ui,
                                &pal,
                                Some(Icon::SplitView),
                                Some(if is_split { "退出分屏" } else { "左右分屏" }),
                                is_split,
                                false,
                                "左右并排同时对照查看两个文件 (Ctrl+\\)",
                            )
                            .clicked()
                            {
                                click_toggle_split = true;
                            }
                        });
                    }
                });
            });

        if let Some(c) = click_close {
            self.close_tab(c, &ctx);
        } else if let Some(s) = click_select {
            self.select_tab(s, &ctx);
        }
        if click_open_new {
            self.open_file_dialog(&ctx);
        }
        if click_toggle_split {
            self.toggle_split_view(&ctx);
        }
    }

    /// Row 1 (topmost): Calm editorial command & settings toolbar with crisp vector icons,
    /// intrinsic-width segmented pills, and responsive compact collapse so controls never clip.
    fn draw_top_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();

        let mut want_open_dialog = false;
        let mut want_copy_image = false;
        let mut want_reveal = false;
        let mut want_fullscreen = false;
        let mut want_start_present: Option<bool> = None;
        let mut want_translate_click = false;
        let mut want_translate_settings = false;
        let mut next_theme: Option<AppTheme> = None;
        let mut title_changed = false;
        let mut new_toast: Option<String> = None;

        let focused_idx = self.focused_tab_idx();
        let has_file = focused_idx.is_some();

        egui::Panel::top("peekview_topbar")
            .exact_size(42.0)
            .frame(
                Frame::NONE
                    .fill(pal.top_bar_bg)
                    .inner_margin(Margin::symmetric(12, 7)),
            )
            .show(ui, |ui| {
                // Crisp full-width 1px bottom hairline divider separating toolbar from tab rail/canvas
                let pr = ui.clip_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(pr.min.x, pr.max.y - 0.5),
                        Pos2::new(pr.max.x, pr.max.y - 0.5),
                    ],
                    Stroke::new(1.0, pal.border),
                );

                // Responsive layout mode: keep full readable Chinese labels on normal widths,
                // smoothly hide secondary text labels on narrower windows to guarantee 0 clipping!
                let avail_w = ui.available_width();
                let compact = avail_w < 1180.0;
                let ultra_compact = avail_w < 880.0;

                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;

                    if ui_kit::tool_button(
                        ui,
                        &pal,
                        Some(Icon::FolderOpen),
                        if ultra_compact { None } else { Some("打开") },
                        false,
                        false,
                        "打开本地文件作为新标签页 (Ctrl+O)",
                    )
                    .clicked()
                    {
                        want_open_dialog = true;
                    }

                    if let Some(idx) = focused_idx {
                        let tab = &mut self.tabs[idx];
                        ui_kit::toolbar_divider(ui, &pal);

                        match &mut tab.viewer {
                            TabViewer::Image(img) => {
                                if img.siblings.len() > 1 {
                                    Frame::NONE
                                        .fill(pal.control_bg)
                                        .stroke(Stroke::new(1.0, pal.border))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(3, 1))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 2.0;
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronLeft,
                                                    false,
                                                    "上一张图片 (←)",
                                                )
                                                .clicked()
                                                {
                                                    if let Some(p) = img.step(-1, &ctx) {
                                                        tab.title = Tab::filename_of(&p);
                                                        tab.path = p;
                                                        title_changed = true;
                                                    }
                                                }
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{}/{}",
                                                        img.sibling_idx + 1,
                                                        img.siblings.len()
                                                    ))
                                                    .size(11.8)
                                                    .color(pal.muted),
                                                );
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronRight,
                                                    false,
                                                    "下一张图片 (→)",
                                                )
                                                .clicked()
                                                {
                                                    if let Some(p) = img.step(1, &ctx) {
                                                        tab.title = Tab::filename_of(&p);
                                                        tab.path = p;
                                                        title_changed = true;
                                                    }
                                                }
                                            });
                                        });
                                    ui_kit::toolbar_divider(ui, &pal);
                                }

                                if let Some(fit) = ui_kit::segmented_control(
                                    ui,
                                    &pal,
                                    "img_fit_seg",
                                    img.fit_mode,
                                    &[
                                        (
                                            FitMode::FitWindow,
                                            Some(Icon::FitPage),
                                            if ultra_compact { "" } else { "适应窗口" },
                                            "自动缩放至完整显示在窗口内 (0 / F)",
                                        ),
                                        (
                                            FitMode::ActualSize,
                                            Some(Icon::ActualSize),
                                            if ultra_compact { "" } else { "原始大小" },
                                            "按 100% 原始像素比例显示 (快捷键 1)",
                                        ),
                                    ],
                                ) {
                                    match fit {
                                        FitMode::FitWindow => img.set_fit_window(&ctx),
                                        FitMode::ActualSize => img.set_actual_size(&ctx),
                                        FitMode::Custom => {}
                                    }
                                }

                                match ui_kit::zoom_capsule(
                                    ui,
                                    &pal,
                                    "img_zoom",
                                    img.zoom_percent(&ctx),
                                    "缩小 (Alt+滚轮 / -)",
                                    "点击重置为适应窗口 (0)",
                                    "放大 (Alt+滚轮 / +)",
                                ) {
                                    ZoomAction::Out => img.zoom_by(1.0 / 1.25, None, &ctx),
                                    ZoomAction::Reset => img.set_fit_window(&ctx),
                                    ZoomAction::In => img.zoom_by(1.25, None, &ctx),
                                    ZoomAction::None => {}
                                }

                                ui_kit::toolbar_divider(ui, &pal);

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::RotateCw,
                                    false,
                                    "顺时针旋转 90° (R / Shift+R)",
                                )
                                .clicked()
                                {
                                    img.rotate_cw(&ctx);
                                }
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Checkerboard),
                                    if compact { None } else { Some("透明背景") },
                                    img.show_checkerboard,
                                    false,
                                    "显示透明通道棋盘格 (C)",
                                )
                                .clicked()
                                {
                                    img.show_checkerboard = !img.show_checkerboard;
                                }
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Copy),
                                    if compact { None } else { Some("复制图片") },
                                    false,
                                    false,
                                    "复制当前图片到剪贴板 (Ctrl+C)",
                                )
                                .clicked()
                                {
                                    want_copy_image = true;
                                }
                            }
                            TabViewer::Pdf(pdf) => {
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Sidebar),
                                    if compact { None } else { Some("侧边预览") },
                                    pdf.show_sidebar,
                                    false,
                                    "展开/收起左侧页面缩略图与目录栏 (Ctrl+B)",
                                )
                                .clicked()
                                {
                                    pdf.toggle_sidebar(&ctx);
                                }

                                if let Some(layout) = ui_kit::segmented_control(
                                    ui,
                                    &pal,
                                    "pdf_layout_seg",
                                    pdf.page_layout,
                                    &[
                                        (
                                            PdfPageLayout::SinglePage,
                                            Some(Icon::SinglePage),
                                            if ultra_compact { "" } else { "单页" },
                                            "单页连续滚动阅读 (快捷键 1)",
                                        ),
                                        (
                                            PdfPageLayout::TwoPageSpread,
                                            Some(Icon::DoublePage),
                                            if ultra_compact { "" } else { "双页" },
                                            "双页并排对照阅读，适合宽屏论文对照公式与图表 (快捷键 2)",
                                        ),
                                    ],
                                ) {
                                    pdf.set_page_layout(layout, &ctx);
                                }

                                ui_kit::toolbar_divider(ui, &pal);

                                // Sleek unified page stepper capsule: [ ‹ 2 / 41 › ] (exact 26px outer height)
                                let total = pdf.page_count();
                                let step = if pdf.page_layout == PdfPageLayout::TwoPageSpread {
                                    2
                                } else {
                                    1
                                };
                                Frame::NONE
                                    .fill(pal.control_bg)
                                    .stroke(Stroke::new(1.0, pal.border))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(2, 1))
                                    .show(ui, |ui| {
                                        ui.set_height(24.0);
                                        ui.horizontal_centered(|ui| {
                                            ui.spacing_mut().item_spacing.x = 1.0;
                                            let (prev_r, prev_resp) = ui.allocate_exact_size(
                                                Vec2::new(22.0, 22.0),
                                                Sense::click(),
                                            );
                                            if prev_resp.hovered() {
                                                ui.set_cursor_icon(CursorIcon::PointingHand);
                                                ui.painter().rect_filled(
                                                    prev_r,
                                                    CornerRadius::same(5),
                                                    pal.hover_fill,
                                                );
                                            }
                                            ui_kit::draw_icon(
                                                ui.painter(),
                                                prev_r.center(),
                                                12.0,
                                                Icon::ChevronLeft,
                                                if prev_resp.hovered() { pal.text } else { pal.muted },
                                            );
                                            if prev_resp.on_hover_text("上一页 (PageUp)").clicked()
                                            {
                                                let prev = (pdf.current_page + 1)
                                                    .saturating_sub(step)
                                                    .max(1);
                                                pdf.jump_to_page(prev, &ctx);
                                            }

                                            let te = ui.add_sized(
                                                [34.0, 20.0],
                                                egui::TextEdit::singleline(&mut pdf.page_jump_input)
                                                    .frame(Frame::NONE)
                                                    .font(FontId::proportional(12.2))
                                                    .align(egui::Align2::CENTER_CENTER),
                                            );
                                            if self.focus_page_input {
                                                te.request_focus();
                                                self.focus_page_input = false;
                                            }
                                            pdf.page_jump_editing = te.has_focus();
                                            if te.lost_focus()
                                                && ui.input(|i| i.key_pressed(Key::Enter))
                                            {
                                                if let Ok(p) =
                                                    pdf.page_jump_input.trim().parse::<usize>()
                                                {
                                                    pdf.jump_to_page(p, &ctx);
                                                }
                                            }

                                            ui.label(
                                                RichText::new(format!("/ {} ", total))
                                                    .size(11.8)
                                                    .color(pal.muted),
                                            );

                                            let (next_r, next_resp) = ui.allocate_exact_size(
                                                Vec2::new(22.0, 22.0),
                                                Sense::click(),
                                            );
                                            if next_resp.hovered() {
                                                ui.set_cursor_icon(CursorIcon::PointingHand);
                                                ui.painter().rect_filled(
                                                    next_r,
                                                    CornerRadius::same(5),
                                                    pal.hover_fill,
                                                );
                                            }
                                            ui_kit::draw_icon(
                                                ui.painter(),
                                                next_r.center(),
                                                12.0,
                                                Icon::ChevronRight,
                                                if next_resp.hovered() { pal.text } else { pal.muted },
                                            );
                                            if next_resp
                                                .on_hover_text("下一页 (PageDown)")
                                                .clicked()
                                            {
                                                let next =
                                                    (pdf.current_page + 1 + step).min(total);
                                                pdf.jump_to_page(next, &ctx);
                                            }
                                        });
                                    });

                                ui_kit::toolbar_divider(ui, &pal);

                                if let Some(fit) = ui_kit::segmented_control(
                                    ui,
                                    &pal,
                                    "pdf_fit_seg",
                                    pdf.fit_mode,
                                    &[
                                        (
                                            PdfFitMode::FitWidth,
                                            Some(Icon::FitWidth),
                                            if compact { "" } else { "适合宽度" },
                                            "自动缩放以铺满窗口宽度 (快捷键 W)",
                                        ),
                                        (
                                            PdfFitMode::FitPage,
                                            Some(Icon::FitPage),
                                            if compact { "" } else { "适合整页" },
                                            "自动缩放以完整显示当前页 (快捷键 F)",
                                        ),
                                    ],
                                ) {
                                    match fit {
                                        PdfFitMode::FitWidth => pdf.set_fit_width(&ctx),
                                        PdfFitMode::FitPage => pdf.set_fit_page(&ctx),
                                        PdfFitMode::Custom => {}
                                    }
                                }

                                match ui_kit::zoom_capsule(
                                    ui,
                                    &pal,
                                    "pdf_zoom",
                                    pdf.zoom_percent(),
                                    "缩小页面 (Alt+滚轮 / -)",
                                    "点击恢复适合宽度 (W)",
                                    "放大页面 (Alt+滚轮 / +)",
                                ) {
                                    ZoomAction::Out => pdf.zoom_by(1.0 / 1.2, None, &ctx),
                                    ZoomAction::Reset => pdf.set_fit_width(&ctx),
                                    ZoomAction::In => pdf.zoom_by(1.2, None, &ctx),
                                    ZoomAction::None => {}
                                }

                                ui_kit::toolbar_divider(ui, &pal);

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::RotateCw,
                                    false,
                                    "顺时针旋转页面 90° (R / Shift+R)",
                                )
                                .clicked()
                                {
                                    pdf.rotate_cw(&ctx);
                                    if self.translator.is_popup_visible() {
                                        self.translator.close_popup();
                                    }
                                }
                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::Search,
                                    tab.search.open,
                                    "查找正文文字 (Ctrl+F)",
                                )
                                .clicked()
                                {
                                    tab.search.open = !tab.search.open;
                                    tab.search.focus_requested = tab.search.open;
                                }
                            }
                            TabViewer::Markdown(m) => {
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Outline),
                                    if compact { None } else { Some("目录") },
                                    m.show_outline,
                                    false,
                                    "展开/收起标题目录侧边栏 (Ctrl+B)",
                                )
                                .clicked()
                                {
                                    m.show_outline = !m.show_outline;
                                }

                                if let Some(is_raw) = ui_kit::segmented_control(
                                    ui,
                                    &pal,
                                    "md_mode_seg",
                                    m.show_raw,
                                    &[
                                        (
                                            false,
                                            Some(Icon::BookOpen),
                                            if ultra_compact { "" } else { "阅读视图" },
                                            "舒适排版阅读视图 (Ctrl+U)",
                                        ),
                                        (
                                            true,
                                            Some(Icon::Code),
                                            if ultra_compact { "" } else { "查看原文" },
                                            "切换 Markdown 源码原文 (Ctrl+U)",
                                        ),
                                    ],
                                ) {
                                    if is_raw != m.show_raw {
                                        m.toggle_raw(&ctx);
                                    }
                                }

                                ui_kit::toolbar_divider(ui, &pal);

                                match ui_kit::zoom_capsule(
                                    ui,
                                    &pal,
                                    "md_zoom",
                                    m.font_scale * 100.0,
                                    "缩小阅读比例 (Alt+滚轮)",
                                    "点击恢复 100% 比例 (Ctrl+0)",
                                    "放大阅读比例 (Alt+滚轮)",
                                ) {
                                    ZoomAction::Out => m.zoom_scale(-0.1),
                                    ZoomAction::Reset => m.reset_scale(),
                                    ZoomAction::In => m.zoom_scale(0.1),
                                    ZoomAction::None => {}
                                }

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::Search,
                                    tab.search.open,
                                    "查找内容 (Ctrl+F)",
                                )
                                .clicked()
                                {
                                    tab.search.open = !tab.search.open;
                                    tab.search.focus_requested = tab.search.open;
                                }
                            }
                            TabViewer::Table(t) => {
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Columns),
                                    if compact { None } else { Some("自动列宽") },
                                    false,
                                    false,
                                    "按当前可见内容自动调整列宽",
                                )
                                .clicked()
                                {
                                    t.auto_fit_visible_columns();
                                }

                                Frame::NONE
                                    .fill(pal.control_bg)
                                    .stroke(Stroke::new(1.0, pal.border))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(8, 3))
                                    .show(ui, |ui| {
                                        let te = ui.add_sized(
                                            [74.0, 18.0],
                                            egui::TextEdit::singleline(&mut t.row_jump_input)
                                                .frame(Frame::NONE)
                                                .font(FontId::proportional(12.0))
                                                .hint_text("跳至行号"),
                                        );
                                        if self.focus_row_input {
                                            te.request_focus();
                                            self.focus_row_input = false;
                                        }
                                        if te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
                                        {
                                            if let Ok(r) = t.row_jump_input.trim().parse::<usize>()
                                            {
                                                t.jump_to_row(r, &ctx);
                                            }
                                        }
                                    });

                                match ui_kit::zoom_capsule(
                                    ui,
                                    &pal,
                                    "tbl_zoom",
                                    t.scale * 100.0,
                                    "缩小表格 (Alt+滚轮)",
                                    "点击恢复 100% 缩放 (Ctrl+0)",
                                    "放大表格 (Alt+滚轮)",
                                ) {
                                    ZoomAction::Out => t.zoom_scale(-0.1),
                                    ZoomAction::Reset => t.reset_scale(),
                                    ZoomAction::In => t.zoom_scale(0.1),
                                    ZoomAction::None => {}
                                }

                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Copy),
                                    if compact { None } else { Some("含表头复制") },
                                    false,
                                    false,
                                    "连同列名复制选中区域，方便粘贴到 Excel (Ctrl+Shift+C)",
                                )
                                .clicked()
                                {
                                    if let Some(sel) = t.selected_text_with_headers() {
                                        let n = sel.chars().count();
                                        let ok = arboard::Clipboard::new()
                                            .and_then(|mut cb| cb.set_text(sel.clone()))
                                            .is_ok();
                                        if !ok {
                                            ctx.copy_text(sel);
                                        }
                                        new_toast = Some(format!("已含表头复制 {} 个字符", n));
                                    }
                                }

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::Search,
                                    tab.search.open,
                                    "搜索表格内容 (Ctrl+F)",
                                )
                                .clicked()
                                {
                                    tab.search.open = !tab.search.open;
                                    tab.search.focus_requested = tab.search.open;
                                }
                            }
                            TabViewer::Spreadsheet(s) => {
                                if s.sheet_count() > 1 {
                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::ChevronLeft,
                                        false,
                                        "上一个工作表",
                                    )
                                    .clicked()
                                    {
                                        s.step_sheet(-1, &ctx);
                                    }
                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::ChevronRight,
                                        false,
                                        "下一个工作表",
                                    )
                                    .clicked()
                                    {
                                        s.step_sheet(1, &ctx);
                                    }
                                    ui_kit::toolbar_divider(ui, &pal);
                                }

                                Frame::NONE
                                    .fill(pal.control_bg)
                                    .stroke(Stroke::new(1.0, pal.border))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(8, 3))
                                    .show(ui, |ui| {
                                        let te = ui.add_sized(
                                            [74.0, 18.0],
                                            egui::TextEdit::singleline(&mut s.row_jump_input)
                                                .frame(Frame::NONE)
                                                .font(FontId::proportional(12.0))
                                                .hint_text("跳至行号"),
                                        );
                                        if self.focus_row_input {
                                            te.request_focus();
                                            self.focus_row_input = false;
                                        }
                                        if te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
                                        {
                                            if let Ok(r) = s.row_jump_input.trim().parse::<usize>()
                                            {
                                                s.jump_to_row(r, &ctx);
                                            }
                                        }
                                    });

                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Freeze),
                                    if compact { None } else { Some("冻结首行") },
                                    s.is_top_row_frozen(),
                                    false,
                                    "冻结或取消冻结顶部首行，向下滚动时保留列标题",
                                )
                                .clicked()
                                {
                                    s.toggle_freeze_top_row(&ctx);
                                }

                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Filter),
                                    if compact { None } else { Some("筛选") },
                                    s.show_filter_bar || s.has_active_sort_or_filter(),
                                    false,
                                    "按关键词或指定列实时筛选与排序（也可直接点击列标题排序）",
                                )
                                .clicked()
                                {
                                    s.toggle_filter_bar(&ctx);
                                }

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::FitWidth,
                                    false,
                                    "按内容自适应所有列宽（也可双击列边界单列自适应）",
                                )
                                .clicked()
                                {
                                    s.auto_fit_all_columns(&ctx);
                                }

                                match ui_kit::zoom_capsule(
                                    ui,
                                    &pal,
                                    "xls_zoom",
                                    s.scale * 100.0,
                                    "缩小表格 (Alt+滚轮)",
                                    "点击恢复 100% 缩放 (Ctrl+0)",
                                    "放大表格 (Alt+滚轮)",
                                ) {
                                    ZoomAction::Out => s.zoom_scale(-0.1),
                                    ZoomAction::Reset => s.reset_scale(),
                                    ZoomAction::In => s.zoom_scale(0.1),
                                    ZoomAction::None => {}
                                }

                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Copy),
                                    if compact { None } else { Some("含首行复制") },
                                    false,
                                    false,
                                    "连同第 1 行标题一起复制选区 (Ctrl+Shift+C)",
                                )
                                .clicked()
                                {
                                    if let Some(sel) = s.selected_text_with_headers() {
                                        let n = sel.chars().count();
                                        let ok = arboard::Clipboard::new()
                                            .and_then(|mut cb| cb.set_text(sel.clone()))
                                            .is_ok();
                                        if !ok {
                                            ctx.copy_text(sel);
                                        }
                                        new_toast = Some(format!("已含首行复制 {} 个字符", n));
                                    }
                                }

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::Download,
                                    false,
                                    "将当前工作表（含当前排序/筛选结果）导出为 CSV / TSV",
                                )
                                .clicked()
                                {
                                    if let Some(msg) = s.export_current_sheet_csv() {
                                        new_toast = Some(msg);
                                    }
                                }

                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::Search,
                                    tab.search.open,
                                    "搜索当前工作表 (Ctrl+F)",
                                )
                                .clicked()
                                {
                                    tab.search.open = !tab.search.open;
                                    tab.search.focus_requested = tab.search.open;
                                }
                            }
                            TabViewer::Office(o) => {
                                let is_slides = o.kind == OfficeDocKind::Slides;
                                let mut want_native_export: Option<bool> = None;
                                let mut want_fast_engine = false;
                                if let Some(w) = o.word_mut() {
                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Sidebar,
                                        w.show_sidebar,
                                        "显示/隐藏左侧目录与页面缩略图 (Ctrl+B)",
                                    )
                                    .clicked()
                                    {
                                        w.toggle_sidebar(&ctx);
                                    }

                                    if let Some(layout) = ui_kit::segmented_control(
                                        ui,
                                        &pal,
                                        "word_layout_seg",
                                        w.page_layout,
                                        &[
                                            (
                                                PdfPageLayout::SinglePage,
                                                Some(Icon::SinglePage),
                                                if ultra_compact { "" } else { "单页" },
                                                "单页模式 (快捷键 1)",
                                            ),
                                            (
                                                PdfPageLayout::TwoPageSpread,
                                                Some(Icon::DoublePage),
                                                if ultra_compact { "" } else { "双页" },
                                                "双页并排对照模式 (快捷键 2)",
                                            ),
                                        ],
                                    ) {
                                        w.set_page_layout(layout, &ctx);
                                    }

                                    let step = if w.page_layout == PdfPageLayout::TwoPageSpread {
                                        2
                                    } else {
                                        1
                                    };
                                    let total = w.page_count().max(1);
                                    Frame::NONE
                                        .fill(pal.control_bg)
                                        .stroke(Stroke::new(1.0, pal.border))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(2, 1))
                                        .show(ui, |ui| {
                                            ui.set_height(24.0);
                                            ui.horizontal_centered(|ui| {
                                                ui.spacing_mut().item_spacing.x = 1.0;
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronLeft,
                                                    false,
                                                    "上一页 (PageUp)",
                                                )
                                                .clicked()
                                                {
                                                    let prev = (w.current_page + 1)
                                                        .saturating_sub(step)
                                                        .max(1);
                                                    w.jump_to_page(prev, &ctx);
                                                }
                                                let te = ui.add_sized(
                                                    [34.0, 20.0],
                                                    egui::TextEdit::singleline(
                                                        &mut w.page_jump_input,
                                                    )
                                                    .frame(Frame::NONE)
                                                    .font(FontId::proportional(12.2))
                                                    .align(egui::Align2::CENTER_CENTER),
                                                );
                                                if self.focus_page_input {
                                                    te.request_focus();
                                                    self.focus_page_input = false;
                                                }
                                                w.page_jump_editing = te.has_focus();
                                                if te.lost_focus()
                                                    && ui.input(|i| i.key_pressed(Key::Enter))
                                                {
                                                    if let Ok(p) =
                                                        w.page_jump_input.trim().parse::<usize>()
                                                    {
                                                        w.jump_to_page(p, &ctx);
                                                    }
                                                }
                                                ui.label(
                                                    RichText::new(format!("/ {} ", total))
                                                        .size(11.8)
                                                        .color(pal.muted),
                                                );
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronRight,
                                                    false,
                                                    "下一页 (PageDown)",
                                                )
                                                .clicked()
                                                {
                                                    let next =
                                                        (w.current_page + 1 + step).min(total);
                                                    w.jump_to_page(next, &ctx);
                                                }
                                            });
                                        });

                                    ui_kit::toolbar_divider(ui, &pal);

                                    if let Some(fit) = ui_kit::segmented_control(
                                        ui,
                                        &pal,
                                        "word_fit_seg",
                                        w.fit_mode,
                                        &[
                                            (
                                                PdfFitMode::FitWidth,
                                                Some(Icon::FitWidth),
                                                if compact { "" } else { "适合宽度" },
                                                "自动缩放以铺满窗口宽度 (快捷键 W)",
                                            ),
                                            (
                                                PdfFitMode::FitPage,
                                                Some(Icon::FitPage),
                                                if compact { "" } else { "适合整页" },
                                                "完整显示整页 (快捷键 F)",
                                            ),
                                        ],
                                    ) {
                                        match fit {
                                            PdfFitMode::FitWidth => w.set_fit_width(&ctx),
                                            PdfFitMode::FitPage => w.set_fit_page(&ctx),
                                            PdfFitMode::Custom => {}
                                        }
                                    }

                                    match ui_kit::zoom_capsule(
                                        ui,
                                        &pal,
                                        "word_zoom",
                                        w.zoom_percent(),
                                        "缩小页面 (Alt+滚轮 / -)",
                                        "点击恢复适合宽度 (W)",
                                        "放大页面 (Alt+滚轮 / +)",
                                    ) {
                                        ZoomAction::Out => w.zoom_by(1.0 / 1.2, None, &ctx),
                                        ZoomAction::Reset => w.set_fit_width(&ctx),
                                        ZoomAction::In => w.zoom_by(1.2, None, &ctx),
                                        ZoomAction::None => {}
                                    }

                                    ui_kit::toolbar_divider(ui, &pal);

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Markup),
                                        if compact { None } else { Some("修订") },
                                        w.show_markup,
                                        false,
                                        "切换显示或隐藏文档修订痕迹与批注气球",
                                    )
                                    .clicked()
                                    {
                                        w.toggle_markup(&ctx);
                                    }

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Info),
                                        if compact { None } else { Some("统计") },
                                        w.show_stats,
                                        false,
                                        "查看字数、汉字、段落、表格、图片与批注统计",
                                    )
                                    .clicked()
                                    {
                                        w.show_stats = !w.show_stats;
                                    }

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Refresh),
                                        if compact { None } else { Some("原版对照") },
                                        false,
                                        false,
                                        "按需调用本机 Office / WPS 导出 PDF 对照原版排版",
                                    )
                                    .clicked()
                                    {
                                        want_native_export = Some(false);
                                    }

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Search,
                                        tab.search.open,
                                        "全文搜索文档文字 (Ctrl+F)",
                                    )
                                    .clicked()
                                    {
                                        tab.search.open = !tab.search.open;
                                        tab.search.focus_requested = tab.search.open;
                                    }
                                } else if let Some(s) = o.slides_mut() {
                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Sidebar,
                                        s.show_sidebar,
                                        "显示/隐藏左侧幻灯片缩略导航 (Ctrl+B)",
                                    )
                                    .clicked()
                                    {
                                        s.show_sidebar = !s.show_sidebar;
                                    }

                                    let total = s.slide_count().max(1);
                                    Frame::NONE
                                        .fill(pal.control_bg)
                                        .stroke(Stroke::new(1.0, pal.border))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(2, 1))
                                        .show(ui, |ui| {
                                            ui.set_height(24.0);
                                            ui.horizontal_centered(|ui| {
                                                ui.spacing_mut().item_spacing.x = 1.0;
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronLeft,
                                                    false,
                                                    "上一张幻灯片 (← / PageUp)",
                                                )
                                                .clicked()
                                                {
                                                    s.step_slide(-1, &ctx);
                                                }
                                                let te = ui.add_sized(
                                                    [34.0, 20.0],
                                                    egui::TextEdit::singleline(
                                                        &mut s.slide_jump_input,
                                                    )
                                                    .frame(Frame::NONE)
                                                    .font(FontId::proportional(12.2))
                                                    .align(egui::Align2::CENTER_CENTER),
                                                );
                                                if self.focus_page_input {
                                                    te.request_focus();
                                                    self.focus_page_input = false;
                                                }
                                                s.slide_jump_editing = te.has_focus();
                                                if te.lost_focus()
                                                    && ui.input(|i| i.key_pressed(Key::Enter))
                                                {
                                                    if let Ok(p) =
                                                        s.slide_jump_input.trim().parse::<usize>()
                                                    {
                                                        s.jump_to_slide(p, &ctx);
                                                    }
                                                }
                                                ui.label(
                                                    RichText::new(format!("/ {} ", total))
                                                        .size(11.8)
                                                        .color(pal.muted),
                                                );
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronRight,
                                                    false,
                                                    "下一张幻灯片 (→ / Space / PageDown)",
                                                )
                                                .clicked()
                                                {
                                                    s.step_slide(1, &ctx);
                                                }
                                            });
                                        });

                                    ui_kit::toolbar_divider(ui, &pal);

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Play),
                                        if ultra_compact { None } else { Some("放映") },
                                        s.is_presenting(),
                                        true,
                                        "全屏幻灯片放映（从当前页开始 Shift+F5；按 F5 从头放映；放映内支持激光笔 L、黑屏 B、白屏 W、概览 G）",
                                    )
                                    .clicked()
                                    {
                                        want_start_present = Some(false);
                                    }

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Grid),
                                        if compact { None } else { Some("概览") },
                                        s.show_grid,
                                        false,
                                        "幻灯片多列网格概览，点击快速跳页 (快捷键 G)",
                                    )
                                    .clicked()
                                    {
                                        s.show_grid = !s.show_grid;
                                    }

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::FitPage),
                                        if compact { None } else { Some("适应窗口") },
                                        s.fit_mode == SlidesFitMode::FitStage,
                                        false,
                                        "完整显示当前幻灯片 (F / 0)",
                                    )
                                    .clicked()
                                    {
                                        s.set_fit_stage(&ctx);
                                    }

                                    match ui_kit::zoom_capsule(
                                        ui,
                                        &pal,
                                        "slides_zoom",
                                        s.zoom_percent(),
                                        "缩小幻灯片 (Alt+滚轮 / -)",
                                        "点击恢复适应窗口 (F / 0)",
                                        "放大幻灯片 (Alt+滚轮 / +)",
                                    ) {
                                        ZoomAction::Out => s.zoom_by(1.0 / 1.2, None, &ctx),
                                        ZoomAction::Reset => s.set_fit_stage(&ctx),
                                        ZoomAction::In => s.zoom_by(1.2, None, &ctx),
                                        ZoomAction::None => {}
                                    }

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::BookOpen),
                                        if compact { None } else { Some("备注") },
                                        s.show_notes,
                                        false,
                                        "展开或隐藏演讲者备注栏",
                                    )
                                    .clicked()
                                    {
                                        s.show_notes = !s.show_notes;
                                    }

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Download,
                                        false,
                                        "导出当前幻灯片为 2560px 高清 PNG 图片",
                                    )
                                    .clicked()
                                    {
                                        s.export_current_slide_png();
                                    }

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Copy,
                                        false,
                                        "复制选中文字或本页全部文字 (Ctrl+C)",
                                    )
                                    .clicked()
                                    {
                                        if let Some(txt) =
                                            s.selected_text().or_else(|| s.current_slide_text())
                                        {
                                            let ok = arboard::Clipboard::new()
                                                .and_then(|mut cb| cb.set_text(txt.clone()))
                                                .is_ok();
                                            if !ok {
                                                ctx.copy_text(txt);
                                            }
                                            new_toast = Some("已复制当前幻灯片文字".to_string());
                                        }
                                    }

                                    ui_kit::toolbar_divider(ui, &pal);

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::Refresh),
                                        if compact { None } else { Some("原版对照") },
                                        false,
                                        false,
                                        "按需调用本机 PowerPoint / WPS 导出 PDF 对照原版排版",
                                    )
                                    .clicked()
                                    {
                                        want_native_export = Some(false);
                                    }

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Search,
                                        tab.search.open,
                                        "全文搜索所有幻灯片 (Ctrl+F)",
                                    )
                                    .clicked()
                                    {
                                        tab.search.open = !tab.search.open;
                                        tab.search.focus_requested = tab.search.open;
                                    }
                                } else if let Some(pdf) = o.pdf_mut() {
                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Sidebar,
                                        pdf.show_sidebar,
                                        "显示/隐藏左侧缩略图与目录 (Ctrl+B)",
                                    )
                                    .clicked()
                                    {
                                        pdf.toggle_sidebar(&ctx);
                                    }

                                    if let Some(layout) = ui_kit::segmented_control(
                                        ui,
                                        &pal,
                                        "office_pdf_layout_seg",
                                        pdf.page_layout,
                                        &[
                                            (
                                                PdfPageLayout::SinglePage,
                                                Some(Icon::SinglePage),
                                                if ultra_compact { "" } else { "单页" },
                                                "单页模式 (快捷键 1)",
                                            ),
                                            (
                                                PdfPageLayout::TwoPageSpread,
                                                Some(Icon::DoublePage),
                                                if ultra_compact { "" } else { "双页" },
                                                "双页并排对照模式 (快捷键 2)",
                                            ),
                                        ],
                                    ) {
                                        pdf.set_page_layout(layout, &ctx);
                                    }

                                    let step = if pdf.page_layout == PdfPageLayout::TwoPageSpread {
                                        2
                                    } else {
                                        1
                                    };
                                    let total = pdf.page_count().max(1);
                                    Frame::NONE
                                        .fill(pal.control_bg)
                                        .stroke(Stroke::new(1.0, pal.border))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(2, 1))
                                        .show(ui, |ui| {
                                            ui.set_height(24.0);
                                            ui.horizontal_centered(|ui| {
                                                ui.spacing_mut().item_spacing.x = 1.0;
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronLeft,
                                                    false,
                                                    if is_slides {
                                                        "上一张幻灯片 (← / PageUp)"
                                                    } else {
                                                        "上一页 (PageUp)"
                                                    },
                                                )
                                                .clicked()
                                                {
                                                    let prev = (pdf.current_page + 1)
                                                        .saturating_sub(step)
                                                        .max(1);
                                                    pdf.jump_to_page(prev, &ctx);
                                                }
                                                let te = ui.add_sized(
                                                    [34.0, 20.0],
                                                    egui::TextEdit::singleline(
                                                        &mut pdf.page_jump_input,
                                                    )
                                                    .frame(Frame::NONE)
                                                    .font(FontId::proportional(12.2))
                                                    .align(egui::Align2::CENTER_CENTER),
                                                );
                                                if self.focus_page_input {
                                                    te.request_focus();
                                                    self.focus_page_input = false;
                                                }
                                                pdf.page_jump_editing = te.has_focus();
                                                if te.lost_focus()
                                                    && ui.input(|i| i.key_pressed(Key::Enter))
                                                {
                                                    if let Ok(p) =
                                                        pdf.page_jump_input.trim().parse::<usize>()
                                                    {
                                                        pdf.jump_to_page(p, &ctx);
                                                    }
                                                }
                                                ui.label(
                                                    RichText::new(format!("/ {} ", total))
                                                        .size(11.8)
                                                        .color(pal.muted),
                                                );
                                                if ui_kit::icon_button(
                                                    ui,
                                                    &pal,
                                                    Icon::ChevronRight,
                                                    false,
                                                    if is_slides {
                                                        "下一张幻灯片 (→ / PageDown)"
                                                    } else {
                                                        "下一页 (PageDown)"
                                                    },
                                                )
                                                .clicked()
                                                {
                                                    let next =
                                                        (pdf.current_page + 1 + step).min(total);
                                                    pdf.jump_to_page(next, &ctx);
                                                }
                                            });
                                        });

                                    ui_kit::toolbar_divider(ui, &pal);

                                    if let Some(fit) = ui_kit::segmented_control(
                                        ui,
                                        &pal,
                                        "office_pdf_fit_seg",
                                        pdf.fit_mode,
                                        &[
                                            (
                                                PdfFitMode::FitWidth,
                                                Some(Icon::FitWidth),
                                                if compact { "" } else { "适合宽度" },
                                                "自动缩放以铺满窗口宽度 (快捷键 W)",
                                            ),
                                            (
                                                PdfFitMode::FitPage,
                                                Some(Icon::FitPage),
                                                if compact { "" } else { "适合整页" },
                                                "完整显示整页/整张幻灯片 (快捷键 F)",
                                            ),
                                        ],
                                    ) {
                                        match fit {
                                            PdfFitMode::FitWidth => pdf.set_fit_width(&ctx),
                                            PdfFitMode::FitPage => pdf.set_fit_page(&ctx),
                                            PdfFitMode::Custom => {}
                                        }
                                    }

                                    match ui_kit::zoom_capsule(
                                        ui,
                                        &pal,
                                        "office_pdf_zoom",
                                        pdf.zoom_percent(),
                                        "缩小页面 (Alt+滚轮 / -)",
                                        if is_slides {
                                            "点击恢复适合整页 (F)"
                                        } else {
                                            "点击恢复适合宽度 (W)"
                                        },
                                        "放大页面 (Alt+滚轮 / +)",
                                    ) {
                                        ZoomAction::Out => pdf.zoom_by(1.0 / 1.2, None, &ctx),
                                        ZoomAction::Reset => {
                                            if is_slides {
                                                pdf.set_fit_page(&ctx);
                                            } else {
                                                pdf.set_fit_width(&ctx);
                                            }
                                        }
                                        ZoomAction::In => pdf.zoom_by(1.2, None, &ctx),
                                        ZoomAction::None => {}
                                    }

                                    ui_kit::toolbar_divider(ui, &pal);

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::RotateCw,
                                        false,
                                        "顺时针旋转 90° (R / Shift+R)",
                                    )
                                    .clicked()
                                    {
                                        pdf.rotate_cw(&ctx);
                                        if self.translator.is_popup_visible() {
                                            self.translator.close_popup();
                                        }
                                    }

                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::BookOpen),
                                        if compact { None } else { Some("极速引擎") },
                                        false,
                                        false,
                                        "切回内置纯 Rust 极速渲染引擎",
                                    )
                                    .clicked()
                                    {
                                        want_fast_engine = true;
                                    }

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Refresh,
                                        false,
                                        "强制重新调用本机 Office / WPS 刷新原版排版缓存",
                                    )
                                    .clicked()
                                    {
                                        want_native_export = Some(true);
                                    }

                                    if ui_kit::icon_button(
                                        ui,
                                        &pal,
                                        Icon::Search,
                                        tab.search.open,
                                        "全文搜索 (Ctrl+F)",
                                    )
                                    .clicked()
                                    {
                                        tab.search.open = !tab.search.open;
                                        tab.search.focus_requested = tab.search.open;
                                    }
                                } else {
                                    ui.label(
                                        RichText::new("正在导出原版对照…")
                                            .size(12.0)
                                            .color(pal.muted),
                                    );
                                    if ui_kit::tool_button(
                                        ui,
                                        &pal,
                                        Some(Icon::BookOpen),
                                        Some("返回极速引擎"),
                                        false,
                                        false,
                                        "取消等待并返回内置纯 Rust 极速渲染引擎",
                                    )
                                    .clicked()
                                    {
                                        want_fast_engine = true;
                                    }
                                }
                                if want_fast_engine {
                                    o.switch_to_fast_engine(self.theme, &ctx);
                                } else if let Some(force) = want_native_export {
                                    o.switch_to_native_export(force, self.theme, &ctx);
                                }
                            }
                            TabViewer::Text(t) => {
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::Wrap),
                                    if compact { None } else { Some("自动换行") },
                                    t.word_wrap,
                                    false,
                                    "长行自动折行显示 (Alt+Z)",
                                )
                                .clicked()
                                {
                                    t.word_wrap = !t.word_wrap;
                                }
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::LineNumbers),
                                    if compact { None } else { Some("显示行号") },
                                    t.show_line_numbers,
                                    false,
                                    "显示或隐藏左侧行号",
                                )
                                .clicked()
                                {
                                    t.show_line_numbers = !t.show_line_numbers;
                                }
                                ui_kit::toolbar_divider(ui, &pal);
                                match ui_kit::zoom_capsule(
                                    ui,
                                    &pal,
                                    "txt_zoom",
                                    (t.font_size / 14.0) * 100.0,
                                    "缩小字号 (Alt+滚轮)",
                                    "点击恢复默认字号 (Ctrl+0)",
                                    "放大字号 (Alt+滚轮)",
                                ) {
                                    ZoomAction::Out => t.zoom_font(-1.5),
                                    ZoomAction::Reset => t.reset_font(),
                                    ZoomAction::In => t.zoom_font(1.5),
                                    ZoomAction::None => {}
                                }
                                if ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::Search,
                                    tab.search.open,
                                    "搜索文本内容 (Ctrl+F)",
                                )
                                .clicked()
                                {
                                    tab.search.open = !tab.search.open;
                                    tab.search.focus_requested = tab.search.open;
                                }
                            }
                        }
                    }

                    // Right-aligned global cluster — strictly intrinsic-width widgets (ZERO stretched box!)
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;

                        if ui_kit::tool_button(
                            ui,
                            &pal,
                            Some(if self.fullscreen {
                                Icon::ExitFullscreen
                            } else {
                                Icon::Fullscreen
                            }),
                            if compact {
                                None
                            } else if self.fullscreen {
                                Some("退出全屏")
                            } else {
                                Some("全屏")
                            },
                            self.fullscreen,
                            false,
                            if self.fullscreen {
                                "退出全屏 (F11 / Esc)"
                            } else {
                                "切换全屏沉浸阅读 (F11；PPT 按 F5 / Shift+F5 进入放映)"
                            },
                        )
                        .clicked()
                        {
                            want_fullscreen = true;
                        }

                        ui_kit::toolbar_divider(ui, &pal);

                        if let Some(mode) = ui_kit::segmented_control(
                            ui,
                            &pal,
                            "global_theme_seg",
                            self.theme,
                            &[
                                (
                                    AppTheme::Light,
                                    Some(Icon::Sun),
                                    if ultra_compact { "" } else { "明亮" },
                                    "明亮原色外观，适合白天清晰阅读 (快捷键 I 切换)",
                                ),
                                (
                                    AppTheme::EyeCare,
                                    Some(Icon::EyeCare),
                                    if ultra_compact { "" } else { "护眼" },
                                    "温润亚麻纸张护眼外观，整套界面与 PDF 同步护眼 (快捷键 I 切换)",
                                ),
                                (
                                    AppTheme::Dark,
                                    Some(Icon::Moon),
                                    if ultra_compact { "" } else { "夜间" },
                                    "低眩光深色夜间外观，整套界面与文档同步暗化 (快捷键 I 切换)",
                                ),
                            ],
                        ) {
                            next_theme = Some(mode);
                        }

                        if has_file {
                            ui_kit::toolbar_divider(ui, &pal);
                            if ui_kit::tool_button(
                                ui,
                                &pal,
                                Some(Icon::FolderLocate),
                                if compact { None } else { Some("所在文件夹") },
                                false,
                                false,
                                "在 Windows 资源管理器中打开并选中当前文件 (Ctrl+Shift+E)",
                            )
                            .clicked()
                            {
                                want_reveal = true;
                            }
                        }

                        // Built-in standalone translation button (left click: translate / open settings; right click: settings)
                        let trans_resp = ui_kit::tool_button(
                            ui,
                            &pal,
                            Some(Icon::Translate),
                            if compact { None } else { Some("翻译") },
                            self.translator.is_popup_visible() || self.translator.is_settings_open(),
                            false,
                            "内置翻译（单按 Ctrl 或 Ctrl+Alt+T 翻译选区/悬停段落 · 点击或右键管理接口设置）",
                        );
                        if trans_resp.secondary_clicked() {
                            want_translate_settings = true;
                        } else if trans_resp.clicked() {
                            want_translate_click = true;
                        }
                    });
                });
            });

        if want_open_dialog {
            self.open_file_dialog(&ctx);
        }
        if want_copy_image {
            self.copy_active_image_to_clipboard();
        }
        if want_reveal {
            self.reveal_in_explorer();
        }
        if want_fullscreen {
            self.toggle_fullscreen(&ctx);
        }
        if let Some(from_beg) = want_start_present {
            self.start_slides_presentation(from_beg, &ctx);
        }
        if want_translate_settings {
            self.translator.open_settings();
        } else if want_translate_click {
            self.trigger_translate(&ctx, true);
        }
        if let Some(t) = next_theme {
            self.set_theme(t, &ctx);
        }
        if let Some(msg) = new_toast {
            self.show_toast(msg);
        }
        if title_changed {
            self.update_window_title(&ctx);
        }
    }

    fn draw_search_pill(&mut self, ctx: &Context) {
        let pal = self.theme.palette();
        let top_offset = if self.fullscreen {
            14.0
        } else if !self.tabs.is_empty() {
            84.0
        } else {
            50.0
        };

        let Some(tab) = self.focused_tab_mut() else {
            return;
        };
        if !tab.search.open {
            return;
        }

        egui::Area::new(egui::Id::NULL.with("peekview_search_pill"))
            .order(Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, Vec2::new(-16.0, top_offset))
            .show(ctx, |ui| {
                ui_kit::popover_frame(&pal)
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            let (ic_r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                            ui_kit::draw_icon(ui.painter(), ic_r.center(), 13.5, Icon::Search, pal.muted);

                            let te = ui.add_sized(
                                [200.0, 22.0],
                                egui::TextEdit::singleline(&mut tab.search.query)
                                    .frame(Frame::NONE)
                                    .font(FontId::proportional(12.5))
                                    .hint_text("搜索正文 (Enter 下一个)..."),
                            );
                            if tab.search.focus_requested {
                                te.request_focus();
                                tab.search.focus_requested = false;
                            }

                            let count_txt = if tab.search.query.is_empty() {
                                String::new()
                            } else if tab.search.searching {
                                format!("{}…", tab.search.total_matches)
                            } else if tab.search.total_matches == 0 {
                                "无匹配".to_string()
                            } else {
                                format!("{}/{}", tab.search.current_match, tab.search.total_matches)
                            };
                            if !count_txt.is_empty() {
                                ui.label(RichText::new(count_txt).size(11.8).color(pal.muted));
                            }

                            ui_kit::toolbar_divider(ui, &pal);

                            if ui_kit::tool_button(
                                ui,
                                &pal,
                                None,
                                Some("Aa"),
                                tab.search.case_sensitive,
                                false,
                                "区分英文大小写",
                            )
                            .clicked()
                            {
                                tab.search.case_sensitive = !tab.search.case_sensitive;
                            }

                            if ui_kit::icon_button(
                                ui,
                                &pal,
                                Icon::ChevronLeft,
                                false,
                                "上一个匹配 (Shift+Enter)",
                            )
                            .clicked()
                            {
                                match &mut tab.viewer {
                                    TabViewer::Pdf(p) => {
                                        p.jump_search_match(-1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Table(t) => {
                                        t.jump_search_match(-1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Spreadsheet(s) => {
                                        s.jump_search_match(-1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Office(o) => {
                                        o.jump_search_match(-1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Text(t) => {
                                        t.jump_search_match(-1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Markdown(m) => {
                                        m.jump_search_match(-1, &mut tab.search, ctx)
                                    }
                                    _ => {}
                                }
                            }
                            if ui_kit::icon_button(
                                ui,
                                &pal,
                                Icon::ChevronRight,
                                false,
                                "下一个匹配 (Enter)",
                            )
                            .clicked()
                            {
                                match &mut tab.viewer {
                                    TabViewer::Pdf(p) => {
                                        p.jump_search_match(1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Table(t) => {
                                        t.jump_search_match(1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Spreadsheet(s) => {
                                        s.jump_search_match(1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Office(o) => {
                                        o.jump_search_match(1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Text(t) => {
                                        t.jump_search_match(1, &mut tab.search, ctx)
                                    }
                                    TabViewer::Markdown(m) => {
                                        m.jump_search_match(1, &mut tab.search, ctx)
                                    }
                                    _ => {}
                                }
                            }
                            if ui_kit::close_circle_button(ui, &pal, 22.0, "关闭搜索 (Esc)")
                                .clicked()
                            {
                                tab.search.open = false;
                                tab.search.query.clear();
                                tab.search.reset_results();
                            }
                        });
                    });
            });
    }

    fn draw_status_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();

        let left_status = match self.focused_tab() {
            None => "拖入文件或按 Ctrl+O 打开 · Alt+滚轮 缩放 · Ctrl+滚轮 左右移 · Shift+滚轮 上下移"
                .to_string(),
            Some(tab) => tab.status_text(&ctx),
        };

        let toast_text = self.toast.as_ref().and_then(|(msg, t)| {
            if t.elapsed() < Duration::from_millis(1800) {
                Some(msg.clone())
            } else {
                None
            }
        });
        if toast_text.is_none() {
            self.toast = None;
        }

        let live_fps = self.perf.live_fps();
        let live_ms = self.perf.live_frame_ms();
        let is_idle = self.perf.is_idle();
        let (_, med_ms, p95_ms, _) = self.perf.frame_percentiles_ms();

        egui::Panel::bottom("peekview_statusbar")
            .exact_size(28.0)
            .frame(
                Frame::NONE
                    .fill(pal.status_bar_bg)
                    .inner_margin(Margin::symmetric(12, 4)),
            )
            .show(ui, |ui| {
                let pr = ui.clip_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(pr.min.x, pr.min.y + 0.5),
                        Pos2::new(pr.max.x, pr.min.y + 0.5),
                    ],
                    Stroke::new(1.0, pal.border),
                );

                ui.horizontal_centered(|ui| {
                    ui.label(RichText::new(left_status).size(11.5).color(pal.muted));

                    if let Some(toast) = toast_text {
                        ui.add_space(6.0);
                        ui_kit::pill_badge(ui, &toast, pal.active_pill_text, pal.active_pill_bg);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        let (fps_label, dot_col, text_col) = if is_idle {
                            ("静止省电 (0 FPS)".to_string(), pal.muted, pal.muted)
                        } else {
                            let col = if live_fps >= 90.0 {
                                if self.theme.is_dark() {
                                    Color32::from_rgb(52, 211, 153)
                                } else {
                                    Color32::from_rgb(16, 138, 86)
                                }
                            } else if live_fps >= 55.0 {
                                pal.accent
                            } else {
                                Color32::from_rgb(217, 119, 6)
                            };
                            (
                                format!("帧率 {:.0} FPS · 延迟 {:.1} ms", live_fps, live_ms),
                                col,
                                col,
                            )
                        };

                        // Clickable live status pill with colored pulse dot
                        let galley = ui.painter().layout_no_wrap(
                            fps_label.clone(),
                            FontId::proportional(11.5),
                            text_col,
                        );
                        let pill_size = Vec2::new(galley.size().x + 22.0, 20.0);
                        let (pill_r, resp) = ui.allocate_exact_size(pill_size, Sense::click());
                        if resp.hovered() {
                            ui.set_cursor_icon(CursorIcon::PointingHand);
                            ui.painter()
                                .rect_filled(pill_r, CornerRadius::same(5), pal.hover_fill);
                        }
                        ui.painter().circle_filled(
                            Pos2::new(pill_r.min.x + 8.0, pill_r.center().y),
                            3.0,
                            dot_col,
                        );
                        ui.painter().text(
                            Pos2::new(pill_r.min.x + 15.0, pill_r.center().y),
                            egui::Align2::LEFT_CENTER,
                            fps_label,
                            FontId::proportional(11.5),
                            text_col,
                        );
                        if resp
                            .on_hover_text("点击展开/收起详细运行状态（打开速度、流畅度与内存占用）")
                            .clicked()
                        {
                            self.perf.show_details = !self.perf.show_details;
                        }

                        if self.perf.working_set_mb > 0.5 {
                            let (sep_r, _) =
                                ui.allocate_exact_size(Vec2::new(4.0, 14.0), Sense::hover());
                            ui.painter().line_segment(
                                [
                                    Pos2::new(sep_r.center().x, sep_r.min.y + 1.0),
                                    Pos2::new(sep_r.center().x, sep_r.max.y - 1.0),
                                ],
                                Stroke::new(1.0, pal.divider),
                            );
                            ui.label(
                                RichText::new(format!("内存 {:.0} MB", self.perf.working_set_mb))
                                    .font(FontId::proportional(11.5))
                                    .color(pal.muted),
                            );
                        }
                    });
                });
            });

        if self.perf.show_details {
            egui::Area::new(egui::Id::NULL.with("peekview_perf_hud"))
                .order(Order::Foreground)
                .anchor(egui::Align2::RIGHT_BOTTOM, Vec2::new(-12.0, -34.0))
                .show(&ctx, |ui| {
                    ui_kit::popover_frame(&pal)
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_min_width(326.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("运行状态与性能")
                                        .strong()
                                        .size(13.5)
                                        .color(pal.text),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui_kit::close_circle_button(ui, &pal, 22.0, "关闭").clicked()
                                    {
                                        self.perf.show_details = false;
                                    }
                                });
                            });
                            ui.add_space(6.0);
                            let lr = ui.available_rect_before_wrap();
                            ui.painter().line_segment(
                                [Pos2::new(lr.min.x, lr.min.y), Pos2::new(lr.max.x, lr.min.y)],
                                Stroke::new(1.0, pal.divider),
                            );
                            ui.add_space(8.0);

                            egui::Grid::new("perf_human_grid")
                                .num_columns(2)
                                .spacing([16.0, 7.0])
                                .show(ui, |ui| {
                                    ui.label(RichText::new("渲染状态").color(pal.muted).size(12.0));
                                    ui.label(
                                        RichText::new(if is_idle {
                                            "静止省电（无操作时 0% CPU）"
                                        } else {
                                            "流畅交互中（目标 120 FPS）"
                                        })
                                        .size(12.0),
                                    );
                                    ui.end_row();

                                    ui.label(RichText::new("画面流畅度").color(pal.muted).size(12.0));
                                    let frame_desc = if med_ms > 0.1 {
                                        format!(
                                            "每帧通常 {:.1} ms（较慢帧 {:.1} ms）",
                                            med_ms, p95_ms
                                        )
                                    } else {
                                        "等待滚动或缩放后统计".to_string()
                                    };
                                    ui.label(RichText::new(frame_desc).size(12.0));
                                    ui.end_row();

                                    ui.label(RichText::new("内存占用").color(pal.muted).size(12.0));
                                    ui.label(
                                        RichText::new(format!(
                                            "当前 {:.0} MB（系统分配 {:.0} MB · {} 个标签）",
                                            self.perf.working_set_mb,
                                            self.perf.private_commit_mb,
                                            self.tabs.len()
                                        ))
                                        .size(12.0),
                                    );
                                    ui.end_row();

                                    if let Some(win_ms) = self.perf.timing.cold_window_appear_ms {
                                        ui.label(
                                            RichText::new("首次启动").color(pal.muted).size(12.0),
                                        );
                                        let desc = match self.perf.timing.cold_first_readable_ms {
                                            Some(r_ms) => format!(
                                                "窗口弹出 {:.0} ms → 内容可读 {:.0} ms",
                                                win_ms, r_ms
                                            ),
                                            None => format!("窗口弹出 {:.0} ms", win_ms),
                                        };
                                        ui.label(RichText::new(desc).size(12.0));
                                        ui.end_row();
                                    }

                                    if let Some(ipc_ms) = self.perf.timing.last_hot_open_ipc_ms {
                                        ui.label(
                                            RichText::new("双击秒开").color(pal.muted).size(12.0),
                                        );
                                        let desc = match self.perf.timing.last_hot_open_readable_ms
                                        {
                                            Some(r_ms) => format!(
                                                "唤起响应 {:.1} ms → 内容可读 {:.0} ms",
                                                ipc_ms, r_ms
                                            ),
                                            None => format!("唤起响应 {:.1} ms", ipc_ms),
                                        };
                                        ui.label(RichText::new(desc).size(12.0));
                                        ui.end_row();
                                    }
                                });

                            ui.add_space(8.0);
                            Frame::NONE
                                .fill(pal.surface_odd)
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(
                                            "滚轮：Alt 缩放 · Ctrl 左右移 · Shift 上下移",
                                        )
                                        .size(11.2)
                                        .color(pal.muted),
                                    );
                                });
                        });
                });
        }
    }

    fn draw_empty_home(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();

        // Lazily upload the embedded 64×64 Prism Layers logo icon only when viewing empty home.
        if self.logo_tex.is_none() {
            const ICON_PNG: &[u8] = include_bytes!("../assets/icons/peekview_64.png");
            if let Ok(img) = image::load_from_memory(ICON_PNG) {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
                self.logo_tex = Some(ctx.load_texture(
                    "peekview_home_logo",
                    ci,
                    TextureOptions::LINEAR,
                ));
            }
        }

        let card_w = (ui.available_width() - 48.0).clamp(360.0, 520.0);
        let top_pad = ((ui.available_height() - 360.0) * 0.42).max(24.0);

        ui.vertical_centered(|ui| {
            ui.add_space(top_pad);

            Frame::NONE
                .fill(pal.surface_even)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(CornerRadius::same(14))
                .shadow(Shadow {
                    offset: [0, 10],
                    blur: 28,
                    spread: 0,
                    color: pal.shadow_color,
                })
                .inner_margin(Margin::symmetric(32, 28))
                .show(ui, |ui| {
                    ui.set_width(card_w - 64.0);
                    ui.vertical_centered(|ui| {
                        if let Some(tex) = &self.logo_tex {
                            ui.image((tex.id(), Vec2::splat(52.0)));
                            ui.add_space(12.0);
                        }

                        ui.label(
                            RichText::new("PeekView")
                                .size(24.0)
                                .strong()
                                .color(pal.text),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("轻量、丝滑的 Windows 本地科研与文档查看器")
                                .size(13.2)
                                .color(pal.muted),
                        );

                        ui.add_space(20.0);

                        if ui_kit::tool_button(
                            ui,
                            &pal,
                            Some(Icon::FolderOpen),
                            Some("打开本地文件 (Ctrl+O)"),
                            false,
                            true,
                            "选择一个或多个本地文件在新标签页中打开",
                        )
                        .clicked()
                        {
                            self.open_file_dialog(&ctx);
                        }

                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("或将任意文件直接拖入窗口，支持多标签与左右分屏对照")
                                .size(11.8)
                                .color(pal.muted),
                        );

                        ui.add_space(18.0);

                        // Soft-tinted supported format pills
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            for (label, col) in [
                                ("PDF 论文", Color32::from_rgb(225, 29, 72)),
                                ("SVG / PNG / TIFF", Color32::from_rgb(14, 165, 233)),
                                ("Excel / ODS", Color32::from_rgb(5, 150, 105)),
                                ("Word (.docx)", Color32::from_rgb(37, 99, 235)),
                                ("PowerPoint (.pptx)", Color32::from_rgb(234, 88, 12)),
                                ("Markdown", Color32::from_rgb(139, 92, 246)),
                                ("TSV / CSV 大表", Color32::from_rgb(16, 185, 129)),
                                ("TXT / 日志", Color32::from_rgb(100, 116, 139)),
                            ] {
                                let bg = Color32::from_rgba_unmultiplied(
                                    col.r(),
                                    col.g(),
                                    col.b(),
                                    26,
                                );
                                ui_kit::pill_badge(ui, label, col, bg);
                            }
                        });

                        ui.add_space(18.0);

                        // Clean scannable shortcut cheat sheet
                        Frame::NONE
                            .fill(pal.surface_odd)
                            .stroke(Stroke::new(1.0, pal.border.linear_multiply(0.7)))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                egui::Grid::new("home_shortcuts_grid")
                                    .num_columns(2)
                                    .spacing([18.0, 6.0])
                                    .show(ui, |ui| {
                                        for (k, desc) in [
                                            ("Alt / Ctrl / Shift + 滚轮", "放大缩小 / 左右移动 / 上下移动"),
                                            ("F5 / Shift+F5 · F11 / Esc", "PPT 全屏放映（激光笔 L / 黑屏 B / 概览 G）· 全局全屏"),
                                            ("单按 Ctrl · Ctrl+Alt+T", "翻译 PDF / Word / PPT 选区或悬停段落"),
                                            ("Ctrl+Tab · Ctrl+\\ · I 键", "切换标签 · 左右分屏 · 明亮/护眼/夜间主题"),
                                        ] {
                                            ui.label(
                                                RichText::new(k)
                                                    .size(11.5)
                                                    .strong()
                                                    .color(pal.text),
                                            );
                                            ui.label(
                                                RichText::new(desc).size(11.5).color(pal.muted),
                                            );
                                            ui.end_row();
                                        }
                                    });
                            });
                    });
                });
        });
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
                    if let Some(p) = img.step(nav_delta, ctx) {
                        tab.title = Tab::filename_of(&p);
                        tab.path = p;
                        title_changed = true;
                    }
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
        let wheel = self.wheel_override;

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
            if let Some(y) = py {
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

        if !self.fullscreen && !presenting_now {
            self.draw_status_bar(ui);
        }

        let pal = self.theme.palette();
        let mut open_from_md: Option<PathBuf> = None;
        let mut title_changed = false;
        let mut mark_readable = false;

        // Detect pointer press inside left/right split pane to switch active focus immediately.
        let click_pos = ui.input(|i| {
            if i.pointer.primary_pressed() {
                i.pointer.interact_pos()
            } else {
                None
            }
        });
        if let (Some(pos), Some(_)) = (click_pos, self.split_tab) {
            if !presenting_now {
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
            let default_w = (ui.available_width() * 0.5).clamp(240.0, 1200.0);
            let panel_resp = egui::Panel::right("peekview_split_right")
                .resizable(true)
                .default_size(default_w)
                .min_size(220.0)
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
                    let hl = if right_focused {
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
            self.right_pane_rect = panel_resp.response.rect;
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
                let hl = if left_focused {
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

        self.draw_search_pill(&ctx);

        if let Some(msg) = self.translator.draw_ui(&ctx, self.theme, &mut self.settings) {
            self.show_toast(msg);
        }

        if let Some((_, t)) = &self.toast {
            let rem = Duration::from_millis(1850).saturating_sub(t.elapsed());
            if !rem.is_zero() {
                ctx.request_repaint_after(rem);
            }
        }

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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::reconcile_indices_after_close;

    #[test]
    fn tab_close_index_reconciliation() {
        // Closing the only tab resets cleanly to empty state
        assert_eq!(reconcile_indices_after_close(0, 0, 0, None, false), (0, None, false));
        // Closing tab before active shifts active index down by 1
        assert_eq!(reconcile_indices_after_close(2, 0, 2, None, false), (1, None, false));
        // Closing active last tab clamps to new last tab
        assert_eq!(reconcile_indices_after_close(2, 2, 2, None, false), (1, None, false));
        // Closing right split tab when 2 remain exits split view cleanly
        assert_eq!(reconcile_indices_after_close(1, 1, 0, Some(1), true), (0, None, false));
        // Closing middle tab in 3-tab split (primary=0, split=2) shifts split down to 1
        assert_eq!(reconcile_indices_after_close(2, 1, 0, Some(2), true), (0, Some(1), true));
    }
}
