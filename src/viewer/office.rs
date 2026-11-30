// Unified high-fidelity Office document viewer (`Word` via WordCraft, `Slides` via DeckCraft),
// with instant pure-Rust rendering by default (milliseconds to first page/slide, zero Office COM
// startup wait!) plus an optional 1-click "本机原版导出" comparison mode backed by `office_bridge`.

use crate::file_kind::format_bytes;
use crate::office_bridge::{self, CachedOfficePdf, OfficeDocKind};
use crate::pdf_ffi::PdfColorMode;
use crate::theme::AppTheme;
use crate::ui_kit::{self, Icon};
use crate::viewer::pdf::PdfViewer;
use crate::viewer::slides::SlidesViewer;
use crate::viewer::word::WordViewer;
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, unbounded};
use egui::{Context, CornerRadius, Frame, Margin, RichText, Stroke, Ui};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

enum ConvertMsg {
    Status(String),
    Ready(CachedOfficePdf),
    Failed(String),
}

enum OfficeViewState {
    /// Instant pure-Rust WordCraft paginated viewer (default for `.docx` / `.doc`).
    WordCraft(Box<WordViewer>),
    /// Instant pure-Rust DeckCraft slide renderer (default for `.pptx` / `.ppt`).
    DeckCraft(Box<SlidesViewer>),
    /// Optional on-demand local Office/WPS/LibreOffice PDF export in progress.
    ExportingNative {
        started_at: Instant,
        status_text: String,
        cancel: Arc<AtomicBool>,
        rx: Receiver<ConvertMsg>,
        theme: AppTheme,
    },
    /// Optional local Office/WPS/LibreOffice exported PDF rendered via PDFium.
    NativePdf {
        pdf: Box<PdfViewer>,
        engine_label: String,
        from_cache: bool,
    },
}

pub struct OfficeViewer {
    pub kind: OfficeDocKind,
    pub source_path: PathBuf,
    pub file_size: u64,
    pub has_rendered: bool,
    last_native_error: Option<String>,
    state: OfficeViewState,
}

impl Drop for OfficeViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl OfficeViewer {
    /// Opens instantly using pure-Rust WordCraft (`.docx`/`.doc`) or DeckCraft (`.pptx`/`.ppt`) —
    /// zero Office COM launch latency, full templates/layouts/themes/selection/search/translation!
    pub fn open(path: PathBuf, kind: OfficeDocKind, theme: AppTheme, ctx: &Context) -> Self {
        let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let state = match kind {
            OfficeDocKind::Word => {
                OfficeViewState::WordCraft(Box::new(WordViewer::open(path.clone(), theme, Some(ctx.clone()))))
            }
            OfficeDocKind::Slides => {
                OfficeViewState::DeckCraft(Box::new(SlidesViewer::open(path.clone(), Some(ctx.clone()))))
            }
        };
        Self {
            kind,
            source_path: path,
            file_size,
            has_rendered: false,
            last_native_error: None,
            state,
        }
    }

    fn mount_pdf_viewer(
        pdf_path: &PathBuf,
        kind: OfficeDocKind,
        theme: AppTheme,
        ctx: &Context,
    ) -> PdfViewer {
        let mut pdf = PdfViewer::new(ctx.clone());
        let color_mode = match kind {
            OfficeDocKind::Slides => PdfColorMode::Normal,
            OfficeDocKind::Word => theme.pdf_color_mode(),
        };
        pdf.set_color_mode(color_mode, ctx);
        pdf.open_path(pdf_path.clone(), ctx);
        if kind == OfficeDocKind::Slides {
            pdf.set_fit_page(ctx);
            pdf.show_sidebar = true;
        }
        pdf
    }

    /// Optional on-demand switch to local Office/WPS/LibreOffice PDF export (cached on disk).
    pub fn switch_to_native_export(&mut self, force_refresh: bool, theme: AppTheme, ctx: &Context) {
        self.cancel_background();
        self.last_native_error = None;

        if !force_refresh {
            if let Some(cached) = office_bridge::cache_lookup(&self.source_path) {
                let pdf = Self::mount_pdf_viewer(&cached.pdf_path, self.kind, theme, ctx);
                self.state = OfficeViewState::NativePdf {
                    pdf: Box::new(pdf),
                    engine_label: cached.engine_label,
                    from_cache: true,
                };
                ctx.request_repaint();
                return;
            }
        }

        let (tx, rx) = unbounded::<ConvertMsg>();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let src = self.source_path.clone();
        let kind = self.kind;
        let ctx_bg = ctx.clone();

        std::thread::Builder::new()
            .name("peekview-office-conv".to_string())
            .spawn(move || {
                let res = office_bridge::convert_to_cached_pdf(
                    &src,
                    kind,
                    force_refresh,
                    &cancel_bg,
                    |msg| {
                        let _ = tx.send(ConvertMsg::Status(msg));
                        ctx_bg.request_repaint();
                    },
                );
                match res {
                    Ok(cached) => {
                        let _ = tx.send(ConvertMsg::Ready(cached));
                    }
                    Err(e) if e == "cancelled" => {}
                    Err(e) => {
                        let _ = tx.send(ConvertMsg::Failed(e));
                    }
                }
                ctx_bg.request_repaint();
            })
            .ok();

        self.has_rendered = false;
        self.state = OfficeViewState::ExportingNative {
            started_at: Instant::now(),
            status_text: "正在调用本机 Office / WPS 导出原版对照…".to_string(),
            cancel,
            rx,
            theme,
        };
        ctx.request_repaint();
    }

    /// Switch back to the instant pure-Rust WordCraft / DeckCraft engine.
    pub fn switch_to_fast_engine(&mut self, theme: AppTheme, ctx: &Context) {
        self.cancel_background();
        self.has_rendered = false;
        self.last_native_error = None;
        self.state = match self.kind {
            OfficeDocKind::Word => OfficeViewState::WordCraft(Box::new(WordViewer::open(
                self.source_path.clone(),
                theme,
                Some(ctx.clone()),
            ))),
            OfficeDocKind::Slides => OfficeViewState::DeckCraft(Box::new(SlidesViewer::open(
                self.source_path.clone(),
                Some(ctx.clone()),
            ))),
        };
        ctx.request_repaint();
    }

    pub fn cancel_background(&mut self) {
        match &mut self.state {
            OfficeViewState::WordCraft(v) => v.cancel_background(),
            OfficeViewState::DeckCraft(v) => v.cancel_background(),
            OfficeViewState::ExportingNative { cancel, .. } => {
                cancel.store(true, Ordering::Release);
            }
            OfficeViewState::NativePdf { pdf, .. } => pdf.cancel_pending(),
        }
    }

    pub fn set_theme(&mut self, theme: AppTheme, ctx: &Context) {
        match &mut self.state {
            OfficeViewState::WordCraft(v) => v.set_theme(theme, ctx),
            OfficeViewState::DeckCraft(_) => {} // Slides always preserve 100% original colors!
            OfficeViewState::ExportingNative { theme: t, .. } => *t = theme,
            OfficeViewState::NativePdf { pdf, .. } => {
                let mode = match self.kind {
                    OfficeDocKind::Slides => PdfColorMode::Normal,
                    OfficeDocKind::Word => theme.pdf_color_mode(),
                };
                pdf.set_color_mode(mode, ctx);
            }
        }
    }

    pub fn uses_egui_scroll(&self) -> bool {
        false
    }

    pub fn word(&self) -> Option<&WordViewer> {
        match &self.state {
            OfficeViewState::WordCraft(v) => Some(v),
            _ => None,
        }
    }

    pub fn word_mut(&mut self) -> Option<&mut WordViewer> {
        match &mut self.state {
            OfficeViewState::WordCraft(v) => Some(v),
            _ => None,
        }
    }

    pub fn slides(&self) -> Option<&SlidesViewer> {
        match &self.state {
            OfficeViewState::DeckCraft(v) => Some(v),
            _ => None,
        }
    }

    pub fn slides_mut(&mut self) -> Option<&mut SlidesViewer> {
        match &mut self.state {
            OfficeViewState::DeckCraft(v) => Some(v),
            _ => None,
        }
    }

    pub fn pdf(&self) -> Option<&PdfViewer> {
        match &self.state {
            OfficeViewState::NativePdf { pdf, .. } => Some(pdf),
            _ => None,
        }
    }

    pub fn pdf_mut(&mut self) -> Option<&mut PdfViewer> {
        match &mut self.state {
            OfficeViewState::NativePdf { pdf, .. } => Some(pdf),
            _ => None,
        }
    }

    pub fn poll(&mut self, ctx: &Context, dt: f32, search: &mut SearchState) -> (bool, bool) {
        let mut ready_pdf: Option<(CachedOfficePdf, AppTheme)> = None;
        let mut failed_info: Option<(AppTheme, String)> = None;

        match &mut self.state {
            OfficeViewState::WordCraft(w) => {
                let prev_ready = w.has_rendered;
                let anim = w.poll(ctx, dt, search);
                self.has_rendered = w.has_rendered;
                return (anim, !prev_ready && w.has_rendered);
            }
            OfficeViewState::DeckCraft(s) => {
                let prev_ready = s.has_rendered;
                let anim = s.poll(ctx, dt, search);
                self.has_rendered = s.has_rendered;
                return (anim, !prev_ready && s.has_rendered);
            }
            OfficeViewState::NativePdf { pdf, .. } => {
                let (anim, ready) = pdf.poll(ctx, dt, search);
                if pdf.has_rendered_page {
                    self.has_rendered = true;
                }
                return (anim, ready);
            }
            OfficeViewState::ExportingNative {
                status_text,
                rx,
                theme,
                ..
            } => {
                while let Ok(msg) = rx.try_recv() {
                    match msg {
                        ConvertMsg::Status(s) => *status_text = s,
                        ConvertMsg::Ready(cached) => ready_pdf = Some((cached, *theme)),
                        ConvertMsg::Failed(err) => failed_info = Some((*theme, err)),
                    }
                }
                if ready_pdf.is_none() && failed_info.is_none() {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }

        if let Some((cached, theme)) = ready_pdf {
            let pdf = Self::mount_pdf_viewer(&cached.pdf_path, self.kind, theme, ctx);
            self.state = OfficeViewState::NativePdf {
                pdf: Box::new(pdf),
                engine_label: cached.engine_label,
                from_cache: cached.from_cache,
            };
            ctx.request_repaint();
            return (true, false);
        }

        if let Some((theme, err)) = failed_info {
            self.switch_to_fast_engine(theme, ctx);
            self.last_native_error = Some(err);
            return (true, false);
        }

        (false, false)
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
        match &mut self.state {
            OfficeViewState::WordCraft(w) => w.jump_search_match(delta, search, ctx),
            OfficeViewState::DeckCraft(s) => s.jump_search_match(delta, search, ctx),
            OfficeViewState::NativePdf { pdf, .. } => pdf.jump_search_match(delta, search, ctx),
            OfficeViewState::ExportingNative { .. } => {}
        }
    }

    pub fn status_text(&self) -> String {
        let base = match &self.state {
            OfficeViewState::WordCraft(w) => w.status_text(),
            OfficeViewState::DeckCraft(s) => s.status_text(),
            OfficeViewState::ExportingNative {
                started_at,
                status_text,
                ..
            } => format!(
                "{} · {} · {} ({:.1}s)",
                self.kind.display_name(),
                format_bytes(self.file_size),
                status_text,
                started_at.elapsed().as_secs_f32()
            ),
            OfficeViewState::NativePdf {
                pdf,
                engine_label,
                from_cache,
            } => {
                let cache_tag = if *from_cache { " · 缓存" } else { "" };
                format!(
                    "第 {} / {} 页 · {} · {:.0}% · {}（原版对照{}）",
                    pdf.current_page + 1,
                    pdf.page_count().max(1),
                    format_bytes(self.file_size),
                    pdf.zoom_percent(),
                    engine_label,
                    cache_tag
                )
            }
        };
        if let Some(err) = &self.last_native_error {
            format!("{} · 原版导出失败: {}", base, err)
        } else {
            base
        }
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
        let mut back_to_fast = false;

        let animating = match &mut self.state {
            OfficeViewState::WordCraft(w) => {
                let anim = w.ui(ui, theme, search, wheel, translate_highlights);
                self.has_rendered = w.has_rendered;
                anim
            }
            OfficeViewState::DeckCraft(s) => {
                let anim = s.ui(ui, theme, search, wheel);
                self.has_rendered = s.has_rendered;
                anim
            }
            OfficeViewState::NativePdf { pdf, .. } => {
                let anim = pdf.ui(ui, theme, search, wheel, translate_highlights);
                if pdf.has_rendered_page {
                    self.has_rendered = true;
                }
                anim
            }
            OfficeViewState::ExportingNative {
                started_at,
                status_text,
                ..
            } => {
                let elapsed = started_at.elapsed().as_secs_f32();
                ui.centered_and_justified(|ui| {
                    Frame::NONE
                        .fill(pal.surface_even)
                        .stroke(Stroke::new(1.0, pal.border))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(32, 26))
                        .show(ui, |ui| {
                            ui.set_max_width(460.0);
                            ui.vertical_centered(|ui| {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("正在调用本机 Office / WPS 导出原版对照")
                                            .size(15.0)
                                            .strong()
                                            .color(pal.text),
                                    );
                                });
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new(format!("{}（{:.1}s）", status_text, elapsed))
                                        .size(12.6)
                                        .color(pal.accent),
                                );
                                ui.add_space(16.0);
                                if ui_kit::tool_button(
                                    ui,
                                    &pal,
                                    Some(Icon::BookOpen),
                                    Some("返回纯 Rust 极速引擎"),
                                    false,
                                    false,
                                    "取消等待，立即切回内置极速渲染引擎",
                                )
                                .clicked()
                                {
                                    back_to_fast = true;
                                }
                            });
                        });
                });
                false
            }
        };

        if back_to_fast {
            self.switch_to_fast_engine(theme, &ctx);
        }

        animating
    }
}
