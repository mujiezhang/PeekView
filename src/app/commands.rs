// Viewer actions shared by the toolbar, overflow menu, keyboard and quick switcher.
// Keep viewer state in its owning tab so split panes never share page or search inputs.
use super::*;
use Command::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Open,
    Reopen,
    Reveal,
    CopyPath,
    ToggleSplit,
    Swap,
    Switch(usize),
    Translate,
    TranslationSettings,
    Theme(AppTheme),
    Fullscreen,
    Palette,
    Search,
    Jump,
    Sidebar,
    Single,
    Double,
    Width,
    Fit,
    Actual,
    Zoom(ZoomAction),
    Rotate,
    RotateBack,
    Checker,
    PlayPause,
    Copy,
    CopyHeaders,
    AutoFit,
    Freeze,
    Filter,
    PreviousSheet,
    NextSheet,
    Export,
    Read,
    Source,
    Wrap,
    Numbers,
    Markup,
    Stats,
    Present(bool),
    Grid,
    Notes,
    Native,
    Refresh,
    Fast,
    Go(usize),
    Step(isize),
}

impl Tab {
    pub(super) fn find_id(&self) -> egui::Id {
        egui::Id::unique(("find", self.id))
    }
    pub(super) fn jump_id(&self) -> egui::Id {
        egui::Id::unique(("jump", self.id))
    }

    pub(super) fn close_find(&mut self, ctx: &Context) {
        ctx.memory_mut(|m| m.surrender_focus(self.find_id()));
        self.search = SearchState {
            case_sensitive: self.search.case_sensitive,
            ..Default::default()
        };
        ctx.request_repaint();
    }

    pub(super) fn find_next(&mut self, delta: isize, ctx: &Context) {
        if self.search.total_matches == 0 {
            return;
        }
        match &mut self.viewer {
            TabViewer::Pdf(v) => v.jump_search_match(delta, &mut self.search, ctx),
            TabViewer::Table(v) => v.jump_search_match(delta, &mut self.search, ctx),
            TabViewer::Spreadsheet(v) => v.jump_search_match(delta, &mut self.search, ctx),
            TabViewer::Office(v) => v.jump_search_match(delta, &mut self.search, ctx),
            TabViewer::Text(v) => v.jump_search_match(delta, &mut self.search, ctx),
            TabViewer::Markdown(v) => v.jump_search_match(delta, &mut self.search, ctx),
            TabViewer::Image(_) => {}
        }
    }

    fn copy_text(&self, headers: bool) -> Option<String> {
        match &self.viewer {
            TabViewer::Table(v) => {
                if headers {
                    v.selected_text_with_headers()
                } else {
                    v.selected_text()
                }
            }
            TabViewer::Spreadsheet(v) => {
                if headers {
                    v.selected_text_with_headers()
                } else {
                    v.selected_text()
                }
            }
            TabViewer::Pdf(v) if !headers => v.selected_text(),
            TabViewer::Office(o) if !headers => o
                .word()
                .and_then(|w| w.selected_text())
                .or_else(|| {
                    o.slides()
                        .and_then(|s| s.selected_text().or_else(|| s.current_slide_text()))
                })
                .or_else(|| o.pdf().and_then(|p| p.selected_text())),
            _ => None,
        }
    }

    pub(super) fn navigate_image(&mut self, delta: isize, ctx: &Context) -> bool {
        if let TabViewer::Image(img) = &mut self.viewer
            && let Some(path) = img.step(delta, ctx)
        {
            self.title = Self::filename_of(&path);
            self.path = path;
            return true;
        }
        false
    }
}

// Use one-based page numbers throughout the UI. Page stepping respects spread layout.
fn page_target(action: Command, current: usize, total: usize, spread: bool) -> usize {
    let step = if spread { 2 } else { 1 };
    match action {
        Go(page) => page,
        Step(delta) => (current + 1).saturating_add_signed(delta * step),
        _ => current + 1,
    }
    .clamp(1, total.max(1))
}

fn pdf_action(pdf: &mut PdfViewer, action: Command, slides: bool, ctx: &Context) {
    match action {
        Sidebar => pdf.toggle_sidebar(ctx),
        Single => pdf.set_page_layout(PdfPageLayout::SinglePage, ctx),
        Double => pdf.set_page_layout(PdfPageLayout::TwoPageSpread, ctx),
        Width => pdf.set_fit_width(ctx),
        Fit => pdf.set_fit_page(ctx),
        Rotate => pdf.rotate_cw(ctx),
        RotateBack => pdf.rotate_ccw(ctx),
        Zoom(ZoomAction::In) => pdf.zoom_by(1.18, None, ctx),
        Zoom(ZoomAction::Out) => pdf.zoom_by(1.0 / 1.18, None, ctx),
        Zoom(ZoomAction::Reset) if slides => pdf.set_fit_page(ctx),
        Zoom(ZoomAction::Reset) => pdf.set_fit_width(ctx),
        Go(_) | Step(_) => pdf.jump_to_page(
            page_target(
                action,
                pdf.current_page,
                pdf.page_count(),
                pdf.page_layout == PdfPageLayout::TwoPageSpread,
            ),
            ctx,
        ),
        _ => {}
    }
}

impl PeekViewApp {
    pub(super) fn run_command(&mut self, action: Command, ctx: &Context) {
        ctx.request_repaint();
        match action {
            Open => return self.open_file_dialog(ctx),
            Reopen => return self.reopen_closed(0, ctx),
            Reveal => return self.reveal_in_explorer(),
            CopyPath => {
                if let Some(idx) = self.focused_tab_idx() {
                    return self.copy_path(idx, ctx);
                }
            }
            Switch(i) => return self.select_tab(i, ctx),
            ToggleSplit => return self.toggle_split_view(ctx),
            Swap => return self.swap_panes(ctx),
            Palette => return self.open_palette(false, ctx),
            Translate => return self.trigger_translate(ctx, true),
            TranslationSettings => return self.translator.open_settings(),
            Fullscreen => return self.toggle_fullscreen(ctx),
            Theme(t) => return self.set_theme(t, ctx),
            Present(start) => return self.start_slides_presentation(start, ctx),
            Search => {
                if let Some(tab) = self.focused_tab_mut()
                    && !matches!(tab.viewer, TabViewer::Image(_))
                {
                    tab.search.open = true;
                    tab.search.focus_requested = true;
                }
                return;
            }
            Jump => {
                self.focus_jump = self.focused_tab().map(|t| t.id);
                self.fullscreen_chrome_open = self.fullscreen;
                return;
            }
            Copy | CopyHeaders => {
                let Some(tab) = self.focused_tab() else {
                    return;
                };
                if matches!(tab.viewer, TabViewer::Image(_)) && action == Copy {
                    return self.copy_active_image_to_clipboard();
                }
                if let Some(text) = tab.copy_text(action == CopyHeaders) {
                    self.copy_to_clipboard(text, ctx);
                } else if matches!(tab.viewer, TabViewer::Table(_) | TabViewer::Spreadsheet(_)) {
                    self.show_toast("请先选择要复制的单元格");
                }
                return;
            }
            _ => {}
        }
        let Some(idx) = self.focused_tab_idx() else {
            return;
        };
        let tab = &mut self.tabs[idx];
        let mut message = None;
        match &mut tab.viewer {
            TabViewer::Image(img) => match action {
                Fit | Zoom(ZoomAction::Reset) => img.set_fit_window(ctx),
                Actual => img.set_actual_size(ctx),
                Zoom(ZoomAction::In) => img.zoom_by(1.22, None, ctx),
                Zoom(ZoomAction::Out) => img.zoom_by(1.0 / 1.22, None, ctx),
                Rotate => img.rotate_cw(ctx),
                RotateBack => img.rotate_ccw(ctx),
                Checker => img.show_checkerboard = !img.show_checkerboard,
                PlayPause => img.gif_paused = !img.gif_paused,
                Step(delta) if tab.navigate_image(delta, ctx) => self.update_window_title(ctx),
                _ => {}
            },
            TabViewer::Pdf(v) => pdf_action(v, action, false, ctx),
            TabViewer::Markdown(m) => match action {
                Sidebar => m.show_outline = !m.show_outline,
                Read | Source if (action == Source) != m.show_raw => m.toggle_raw(ctx),
                Zoom(ZoomAction::In) => m.zoom_scale(0.1),
                Zoom(ZoomAction::Out) => m.zoom_scale(-0.1),
                Zoom(ZoomAction::Reset) => m.reset_scale(),
                _ => {}
            },
            TabViewer::Text(t) => match action {
                Wrap => t.word_wrap = !t.word_wrap,
                Numbers => t.show_line_numbers = !t.show_line_numbers,
                Zoom(ZoomAction::In) => t.zoom_font(1.5),
                Zoom(ZoomAction::Out) => t.zoom_font(-1.5),
                Zoom(ZoomAction::Reset) => t.reset_font(),
                _ => {}
            },
            TabViewer::Table(t) => match action {
                AutoFit => t.auto_fit_visible_columns(),
                Go(row) => t.jump_to_row(row, ctx),
                Zoom(ZoomAction::In) => t.zoom_scale(0.1),
                Zoom(ZoomAction::Out) => t.zoom_scale(-0.1),
                Zoom(ZoomAction::Reset) => t.reset_scale(),
                _ => {}
            },
            TabViewer::Spreadsheet(s) => match action {
                AutoFit => s.auto_fit_all_columns(ctx),
                PreviousSheet => s.step_sheet(-1, ctx),
                NextSheet => s.step_sheet(1, ctx),
                Go(row) => s.jump_to_row(row, ctx),
                Freeze => s.toggle_freeze_top_row(ctx),
                Filter => s.toggle_filter_bar(ctx),
                Export => message = s.export_current_sheet_csv(),
                Zoom(ZoomAction::In) => s.zoom_scale(0.1),
                Zoom(ZoomAction::Out) => s.zoom_scale(-0.1),
                Zoom(ZoomAction::Reset) => s.reset_scale(),
                _ => {}
            },
            TabViewer::Office(o) => {
                let slides = o.kind == OfficeDocKind::Slides;
                if action == Native || action == Refresh {
                    o.switch_to_native_export(action == Refresh, self.theme, ctx);
                } else if action == Fast {
                    o.switch_to_fast_engine(self.theme, ctx);
                } else if let Some(w) = o.word_mut() {
                    match action {
                        Sidebar => w.toggle_sidebar(ctx),
                        Single => w.set_page_layout(PdfPageLayout::SinglePage, ctx),
                        Double => w.set_page_layout(PdfPageLayout::TwoPageSpread, ctx),
                        Width | Zoom(ZoomAction::Reset) => w.set_fit_width(ctx),
                        Fit => w.set_fit_page(ctx),
                        Go(_) | Step(_) => w.jump_to_page(
                            page_target(
                                action,
                                w.current_page,
                                w.page_count(),
                                w.page_layout == PdfPageLayout::TwoPageSpread,
                            ),
                            ctx,
                        ),
                        Zoom(ZoomAction::In) => w.zoom_by(1.18, None, ctx),
                        Zoom(ZoomAction::Out) => w.zoom_by(1.0 / 1.18, None, ctx),
                        Markup => w.toggle_markup(ctx),
                        Stats => w.show_stats = !w.show_stats,
                        Export => message = w.export_current_page_png(),
                        _ => {}
                    }
                } else if let Some(s) = o.slides_mut() {
                    match action {
                        Sidebar => s.show_sidebar = !s.show_sidebar,
                        Go(page) => s.jump_to_slide(page, ctx),
                        Step(delta) => s.step_slide(delta, ctx),
                        Grid => s.show_grid = !s.show_grid,
                        Notes => s.show_notes = !s.show_notes,
                        Fit | Zoom(ZoomAction::Reset) => s.set_fit_stage(ctx),
                        Zoom(ZoomAction::In) => s.zoom_by(1.2, None, ctx),
                        Zoom(ZoomAction::Out) => s.zoom_by(1.0 / 1.2, None, ctx),
                        Export => s.export_current_slide_png(),
                        _ => {}
                    }
                } else if let Some(pdf) = o.pdf_mut() {
                    pdf_action(pdf, action, slides, ctx);
                }
            }
        }
        if matches!(action, Rotate | RotateBack) && self.translator.is_popup_visible() {
            self.translator.close_popup();
        }
        if let Some(msg) = message {
            self.show_toast(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_numbers_are_one_based_and_bound_spreads() {
        assert_eq!(page_target(Step(-1), 0, 20, true), 1);
        assert_eq!(page_target(Step(1), 0, 20, true), 3);
        assert_eq!(page_target(Step(1), 19, 20, false), 20);
        assert_eq!(page_target(Go(42), 2, 10, false), 10);
    }
}
