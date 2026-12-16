// Build each document's actions once. Use the same labels, states and handlers in
// the full toolbar, the compact overflow list and Ctrl+K.
use super::commands::Command::*;
use super::*;
use crate::theme::ThemePalette;
use egui::{Align2, StrokeKind, UiBuilder};

#[derive(Clone, Copy)]
pub(super) struct Tool {
    pub cmd: Command,
    pub icon: Icon,
    pub label: &'static str,
    pub key: &'static str,
    pub active: bool,
}
impl Tool {
    pub(super) fn new(cmd: Command, icon: Icon, label: &'static str, key: &'static str) -> Self {
        Self {
            cmd,
            icon,
            label,
            key,
            active: false,
        }
    }
    fn selected(mut self, value: bool) -> Self {
        self.active = value;
        self
    }
    fn tip(self) -> String {
        match self.cmd {
            Translate => "翻译选区 · 右键打开翻译设置".into(),
            Native => "调用本机 Office 或 WPS 导出 PDF，对照原版排版".into(),
            AutoFit => "按内容调整列宽".into(),
            _ if self.key.is_empty() => self.label.into(),
            _ => format!("{}    {}", self.label, self.key),
        }
    }
}

#[derive(Clone, Copy)]
enum Control {
    Button(Tool),
    Choice([Tool; 2]),
    Themes,
    Page,
    Row,
    Images,
    Scale(f32),
    More,
}
use Control::*;

const THEMES: [(AppTheme, Icon, &str); 3] = [
    (AppTheme::Light, Icon::Sun, "明亮"),
    (AppTheme::EyeCare, Icon::EyeCare, "护眼"),
    (AppTheme::Dark, Icon::Moon, "夜间"),
];
const GAP: f32 = 5.0;
const PAGE_W: f32 = 146.0;
const ROW_W: f32 = 98.0;
const IMAGE_W: f32 = 125.0;

impl Control {
    fn width(self, ui: &Ui, labeled: bool) -> f32 {
        match self {
            Button(t) => ui_kit::button_width(ui, true, labeled.then_some(t.label)),
            Choice(pair) => {
                ui_kit::segments_width(ui, true, &pair.map(|t| if labeled { t.label } else { "" }))
            }
            Themes => {
                ui_kit::segments_width(ui, true, &THEMES.map(|t| if labeled { t.2 } else { "" }))
            }
            More => ui_kit::BUTTON_SIZE,
            Scale(_) => ui_kit::ZOOM_WIDTH,
            Page => PAGE_W,
            Row => ROW_W,
            Images => IMAGE_W,
        }
    }

    fn tools(self, theme: AppTheme, out: &mut Vec<Tool>) {
        match self {
            Button(b) => out.push(b),
            Choice(pair) => out.extend(pair),
            Themes => out
                .extend(THEMES.map(|(t, i, l)| Tool::new(Theme(t), i, l, "").selected(theme == t))),
            Page => out.push(Tool::new(Jump, Icon::SinglePage, "跳至页码", "Ctrl+G")),
            Row => out.push(Tool::new(Jump, Icon::LineNumbers, "跳至行号", "Ctrl+G")),
            Images => out.extend([
                Tool::new(Step(-1), Icon::ChevronLeft, "上一张图片", "←"),
                Tool::new(Step(1), Icon::ChevronRight, "下一张图片", "→"),
            ]),
            Scale(_) => out.extend([
                Tool::new(Zoom(ZoomAction::In), Icon::ZoomIn, "放大", "+"),
                Tool::new(Zoom(ZoomAction::Out), Icon::ZoomOut, "缩小", "−"),
                Tool::new(
                    Zoom(ZoomAction::Reset),
                    Icon::ActualSize,
                    "重置缩放",
                    "Ctrl+0",
                ),
            ]),
            More => {}
        }
    }
}

struct Slot {
    control: Control,
    priority: u8,
    right: bool,
    visible: bool,
    labeled: bool,
    width: f32,
}
#[derive(Default)]
struct Bar {
    slots: Vec<Slot>,
    right: bool,
}
impl Bar {
    fn add(&mut self, control: Control, priority: u8) {
        self.slots.push(Slot {
            control,
            priority,
            right: self.right,
            visible: true,
            labeled: false,
            width: 0.0,
        });
    }
    fn button(&mut self, tool: Tool, priority: u8) {
        self.add(Button(tool), priority)
    }
    fn pages(&mut self, sidebar: bool, layout: PdfPageLayout, fit: PdfFitMode, zoom: f32) {
        self.button(
            Tool::new(Sidebar, Icon::Sidebar, "侧栏", "Ctrl+B").selected(sidebar),
            1,
        );
        self.add(Page, 0);
        self.add(
            Choice([
                Tool::new(Single, Icon::SinglePage, "单页", "1")
                    .selected(layout == PdfPageLayout::SinglePage),
                Tool::new(Double, Icon::DoublePage, "双页", "2")
                    .selected(layout == PdfPageLayout::TwoPageSpread),
            ]),
            3,
        );
        self.add(
            Choice([
                Tool::new(Width, Icon::FitWidth, "适合宽度", "W")
                    .selected(fit == PdfFitMode::FitWidth),
                Tool::new(Fit, Icon::FitPage, "适合整页", "F").selected(fit == PdfFitMode::FitPage),
            ]),
            2,
        );
        self.add(Scale(zoom), 0);
    }
    fn pdf(&mut self, p: &PdfViewer) {
        self.pages(p.show_sidebar, p.page_layout, p.fit_mode, p.zoom_percent());
        self.button(Tool::new(Rotate, Icon::RotateCw, "旋转", "R"), 5);
    }
    fn viewer(&mut self, tab: &Tab, ctx: &Context) {
        match &tab.viewer {
            TabViewer::Image(img) => {
                if img.siblings.len() > 1 {
                    self.add(Images, 0);
                }
                self.add(
                    Choice([
                        Tool::new(Fit, Icon::FitPage, "适应窗口", "F")
                            .selected(img.fit_mode == FitMode::FitWindow),
                        Tool::new(Actual, Icon::ActualSize, "原始大小", "1")
                            .selected(img.fit_mode == FitMode::ActualSize),
                    ]),
                    1,
                );
                self.add(Scale(img.zoom_percent(ctx)), 0);
                if crate::file_kind::is_gif_path(&tab.path) {
                    let paused = img.gif_paused;
                    self.button(
                        Tool::new(
                            PlayPause,
                            if paused { Icon::Play } else { Icon::Pause },
                            if paused { "播放" } else { "暂停" },
                            "Space",
                        ),
                        1,
                    );
                }
                self.button(Tool::new(Rotate, Icon::RotateCw, "旋转", "R"), 2);
                self.button(
                    Tool::new(Checker, Icon::Checkerboard, "透明网格", "C")
                        .selected(img.show_checkerboard),
                    4,
                );
                self.button(Tool::new(Copy, Icon::Copy, "复制图片", "Ctrl+C"), 3);
            }
            TabViewer::Pdf(p) => self.pdf(p),
            TabViewer::Markdown(m) => {
                if !m.show_raw {
                    self.button(
                        Tool::new(Sidebar, Icon::Outline, "目录", "Ctrl+B")
                            .selected(m.show_outline),
                        1,
                    );
                }
                self.add(
                    Choice([
                        Tool::new(Read, Icon::BookOpen, "阅读", "Ctrl+U").selected(!m.show_raw),
                        Tool::new(Source, Icon::Code, "原文", "Ctrl+U").selected(m.show_raw),
                    ]),
                    1,
                );
                self.add(Scale(m.zoom_percent()), 0);
            }
            TabViewer::Text(t) => {
                self.button(
                    Tool::new(Wrap, Icon::Wrap, "自动换行", "Alt+Z").selected(t.word_wrap),
                    1,
                );
                self.button(
                    Tool::new(Numbers, Icon::LineNumbers, "行号", "").selected(t.show_line_numbers),
                    2,
                );
                self.add(Scale(t.zoom_percent()), 0);
            }
            TabViewer::Table(t) => {
                self.add(Row, 0);
                self.button(Tool::new(AutoFit, Icon::Columns, "自动列宽", ""), 1);
                self.add(Scale(t.scale * 100.0), 0);
                self.button(
                    Tool::new(CopyHeaders, Icon::Copy, "含表头复制", "Ctrl+Shift+C"),
                    2,
                );
            }
            TabViewer::Spreadsheet(s) => {
                if s.sheet_count() > 1 {
                    self.button(
                        Tool::new(PreviousSheet, Icon::ChevronLeft, "上一工作表", ""),
                        8,
                    );
                    self.button(
                        Tool::new(NextSheet, Icon::ChevronRight, "下一工作表", ""),
                        8,
                    );
                }
                self.add(Row, 0);
                self.button(
                    Tool::new(Freeze, Icon::Freeze, "冻结首行", "").selected(s.is_top_row_frozen()),
                    2,
                );
                self.button(
                    Tool::new(Filter, Icon::Filter, "筛选", "")
                        .selected(s.show_filter_bar || s.has_active_sort_or_filter()),
                    1,
                );
                self.button(Tool::new(AutoFit, Icon::Columns, "自动列宽", ""), 4);
                self.add(Scale(s.scale * 100.0), 0);
                self.button(
                    Tool::new(CopyHeaders, Icon::Copy, "含首行复制", "Ctrl+Shift+C"),
                    5,
                );
                self.button(Tool::new(Export, Icon::Download, "导出表格", ""), 5);
            }
            TabViewer::Office(o) => {
                if let Some(w) = o.word() {
                    self.pages(w.show_sidebar, w.page_layout, w.fit_mode, w.zoom_percent());
                    self.button(
                        Tool::new(Markup, Icon::Markup, "修订", "").selected(w.show_markup),
                        5,
                    );
                    self.button(
                        Tool::new(Stats, Icon::Info, "统计", "").selected(w.show_stats),
                        6,
                    );
                    self.button(Tool::new(Export, Icon::Download, "导出本页", ""), 7);
                } else if let Some(s) = o.slides() {
                    self.button(
                        Tool::new(Sidebar, Icon::Sidebar, "缩略图", "Ctrl+B")
                            .selected(s.show_sidebar),
                        1,
                    );
                    self.add(Page, 0);
                    self.button(Tool::new(Present(false), Icon::Play, "放映", "Shift+F5"), 1);
                    self.button(
                        Tool::new(Grid, Icon::Grid, "概览", "G").selected(s.show_grid),
                        2,
                    );
                    self.button(
                        Tool::new(Fit, Icon::FitPage, "适应窗口", "F")
                            .selected(s.fit_mode == SlidesFitMode::FitStage),
                        3,
                    );
                    self.add(Scale(s.zoom_percent()), 0);
                    self.button(
                        Tool::new(Notes, Icon::BookOpen, "备注", "").selected(s.show_notes),
                        4,
                    );
                    self.button(Tool::new(Export, Icon::Download, "导出本页", ""), 6);
                    self.button(Tool::new(Copy, Icon::Copy, "复制文字", "Ctrl+C"), 7);
                } else {
                    if let Some(p) = o.pdf() {
                        self.pdf(p);
                        self.button(Tool::new(Refresh, Icon::Refresh, "刷新原版", ""), 7);
                    }
                    self.button(Tool::new(Fast, Icon::BookOpen, "返回极速引擎", ""), 1);
                    return;
                }
                self.button(Tool::new(Native, Icon::Refresh, "原版对照", ""), 7);
            }
        }
    }

    /// Start with compact versions. Demote low-priority actions as a unit, then
    /// spend remaining width on useful labels in descending order of importance.
    fn arrange(&mut self, ui: &Ui, width: f32) {
        let mut remaining = width - 12.0;
        for slot in &mut self.slots {
            slot.width = slot.control.width(ui, false);
            remaining -= slot.width + GAP;
        }
        let mut order: Vec<_> = (0..self.slots.len()).collect();
        order.sort_by_key(|&i| self.slots[i].priority);
        for &i in order.iter().rev() {
            if remaining >= 0.0 {
                break;
            }
            let slot = &mut self.slots[i];
            if slot.priority == 0 {
                break;
            }
            remaining += slot.width + GAP;
            slot.visible = false;
        }
        for i in order {
            let slot = &mut self.slots[i];
            if !slot.visible
                || matches!(
                    slot.control,
                    Button(Tool {
                        cmd: PreviousSheet | NextSheet | Fullscreen | Reveal,
                        ..
                    })
                )
            {
                continue;
            }
            let full = slot.control.width(ui, true);
            if full > slot.width && full - slot.width <= remaining {
                remaining -= full - slot.width;
                slot.labeled = true;
                slot.width = full;
            }
        }
    }
}

impl PeekViewApp {
    fn toolbar(&self, ctx: &Context) -> Bar {
        let mut bar = Bar::default();
        let tab = self.focused_tab();
        if let Some(tab) = tab {
            bar.button(Tool::new(Open, Icon::FolderOpen, "打开", "Ctrl+O"), 0);
            bar.viewer(tab, ctx);
        }
        bar.right = true;
        if let Some(tab) = tab {
            if !matches!(tab.viewer, TabViewer::Image(_)) {
                bar.button(
                    Tool::new(Search, Icon::Search, "查找", "Ctrl+F").selected(tab.search.open),
                    0,
                );
            }
            bar.button(
                Tool::new(Translate, Icon::Translate, "翻译", "Ctrl+Alt+T")
                    .selected(self.translator.is_popup_visible()),
                3,
            );
            bar.button(
                Tool::new(Reveal, Icon::FolderLocate, "所在文件夹", "Ctrl+Shift+E"),
                8,
            );
        } else {
            bar.button(Tool::new(Palette, Icon::Keyboard, "快速操作", "Ctrl+K"), 2);
            bar.button(
                Tool::new(TranslationSettings, Icon::Translate, "翻译设置", ""),
                3,
            );
        }
        bar.add(Themes, 6);
        bar.button(
            Tool::new(
                Fullscreen,
                if self.fullscreen {
                    Icon::ExitFullscreen
                } else {
                    Icon::Fullscreen
                },
                if self.fullscreen {
                    "退出全屏"
                } else {
                    "全屏"
                },
                "F11",
            ),
            4,
        );
        if tab.is_some() {
            bar.add(More, 0);
        }
        bar
    }

    pub(super) fn action_list(&self, ctx: &Context) -> Vec<Tool> {
        let mut list = Vec::new();
        if self.tabs.is_empty() {
            list.push(Tool::new(Open, Icon::FolderOpen, "打开文件", "Ctrl+O"));
        }
        for slot in self.toolbar(ctx).slots {
            if !matches!(slot.control, Button(Tool { cmd: Palette, .. })) {
                slot.control.tools(self.theme, &mut list);
            }
        }
        if self
            .focused_tab()
            .is_some_and(|t| t.kind == FileKind::Slides)
        {
            list.push(Tool::new(Present(true), Icon::Play, "从头放映", "F5"));
        }
        if list.iter().any(|t| t.cmd == Rotate) {
            list.push(Tool::new(
                RotateBack,
                Icon::RotateCw,
                "逆时针旋转",
                "Shift+R",
            ));
        }
        if let Some(t) = self.focused_tab() {
            list.push(Tool::new(CopyPath, Icon::Copy, "复制文件路径", ""));
            list.push(Tool::new(
                TranslationSettings,
                Icon::Settings,
                "翻译设置",
                "",
            ));
            if matches!(
                t.viewer,
                TabViewer::Table(_)
                    | TabViewer::Spreadsheet(_)
                    | TabViewer::Pdf(_)
                    | TabViewer::Office(_)
            ) && !list.iter().any(|x| x.cmd == Copy)
            {
                list.push(Tool::new(Copy, Icon::Copy, "复制选区", "Ctrl+C"));
            }
        }
        if !self.closed.is_empty() {
            list.push(Tool::new(
                Reopen,
                Icon::Restore,
                "重新打开关闭的文件",
                "Ctrl+Shift+T",
            ));
        }
        if self.tabs.len() >= 2 {
            list.push(Tool::new(
                ToggleSplit,
                Icon::SplitView,
                if self.split_tab.is_some() {
                    "退出分屏"
                } else {
                    "左右分屏"
                },
                "Ctrl+\\",
            ));
        }
        if self.split_tab.is_some() {
            list.push(Tool::new(Swap, Icon::Columns, "交换左右窗格", ""));
        }
        list
    }
}

/// Requesting Ctrl+G or Ctrl+F selects the current value so typing replaces it.
pub(super) fn focus_value(response: &egui::Response, text: &str) {
    response.request_focus();
    let mut state = egui::TextEdit::load_state(&response.ctx, response.id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::select_all_str(text)));
    state.store(&response.ctx, response.id);
}

fn jump_field(
    ui: &mut Ui,
    pal: &ThemePalette,
    tab: &mut Tab,
    focus: bool,
) -> Result<Option<Command>, String> {
    let ctx = ui.ctx().clone();
    let id = tab.jump_id();
    let mut is_editing = false;
    // A row number belongs to the source sheet, even when the view is filtered.
    let (value, current, total, editing) = match &mut tab.viewer {
        TabViewer::Pdf(v) => {
            let total = v.page_count();
            (
                &mut v.page_jump_input,
                Some(v.current_page + 1),
                total,
                &mut v.page_jump_editing,
            )
        }
        TabViewer::Office(o) => {
            if o.word().is_some() {
                let w = o.word_mut().unwrap();
                let total = w.page_count();
                (
                    &mut w.page_jump_input,
                    Some(w.current_page + 1),
                    total,
                    &mut w.page_jump_editing,
                )
            } else if o.slides().is_some() {
                let s = o.slides_mut().unwrap();
                let total = s.slide_count();
                (
                    &mut s.slide_jump_input,
                    Some(s.current_slide + 1),
                    total,
                    &mut s.slide_jump_editing,
                )
            } else if let Some(p) = o.pdf_mut() {
                let total = p.page_count();
                (
                    &mut p.page_jump_input,
                    Some(p.current_page + 1),
                    total,
                    &mut p.page_jump_editing,
                )
            } else {
                return Ok(None);
            }
        }
        TabViewer::Table(v) => {
            let count = v.total_data_rows();
            (&mut v.row_jump_input, None, count, &mut is_editing)
        }
        TabViewer::Spreadsheet(v) => {
            let count = v.active_row_count();
            (&mut v.row_jump_input, None, count, &mut is_editing)
        }
        _ => return Ok(None),
    };
    let rect = ui.max_rect();
    let pages = current.is_some();
    let mut command = None;
    let field = if pages {
        if ui_kit::icon_button(ui, pal, Icon::ChevronLeft, false, "上一页    PageUp").clicked() {
            command = Some(Step(-1));
        }
        Rect::from_min_size(rect.min + Vec2::new(29.0, 2.0), Vec2::new(41.0, 24.0))
    } else {
        ui.painter().text(
            rect.left_center() + Vec2::new(9.0, 0.0),
            Align2::LEFT_CENTER,
            "行",
            FontId::proportional(12.5),
            pal.muted,
        );
        Rect::from_min_max(rect.min + Vec2::new(24.0, 2.0), rect.max - Vec2::splat(2.0))
    };
    let focused = focus || ctx.memory(|m| m.has_focus(id));
    if focused || ui.rect_contains_pointer(field) {
        ui.painter().rect_filled(field, 5, pal.surface_even);
        ui.painter().rect_stroke(
            field,
            5,
            Stroke::new(1.0, if focused { pal.accent } else { pal.border }),
            StrokeKind::Inside,
        );
    }
    let before = ui.input(|i| i.key_pressed(Key::Enter));
    let response = ui.place(
        field,
        egui::TextEdit::singleline(value)
            .id(id)
            .margin(Margin::ZERO)
            .desired_width(field.width())
            .frame(Frame::NONE)
            .font(FontId::proportional(12.8))
            .align(Align2::CENTER_CENTER)
            .hint_text(if pages { "" } else { "跳至行号" }),
    );
    if focus || response.gained_focus() {
        focus_value(&response, value);
    }
    *editing = response.has_focus() || focus;
    if response.lost_focus() && !focus {
        if before {
            let target = value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|&n| (1..=total).contains(&n));
            if let Some(n) = target {
                *value = n.to_string();
                command = Some(Go(n));
            } else {
                focus_value(&response, value);
                *editing = true;
                let unit = if pages { "页码" } else { "行号" };
                return Err(match total {
                    0 => "内容尚未就绪".into(),
                    n => format!("请输入 1 到 {n} 之间的{unit}"),
                });
            }
        } else if let Some(n) = current {
            *value = n.to_string();
        }
    }
    response.on_hover_text(if pages {
        "跳至页码    Ctrl+G"
    } else {
        "跳至行号    Ctrl+G"
    });
    if pages {
        let total_text = format!("/ {total}");
        let range = Rect::from_min_max(
            Pos2::new(field.right() + 2.0, rect.top()),
            rect.right_bottom() - Vec2::new(28.0, 0.0),
        );
        if ui_kit::text_line(ui, range, &total_text, 12.2, pal.muted) {
            ui.interact(range, id.with("total"), Sense::hover())
                .on_hover_text(total_text);
        }
        ui.advance_cursor_after_rect(range);
        if ui_kit::icon_button(ui, pal, Icon::ChevronRight, false, "下一页    PageDown").clicked()
        {
            command = Some(Step(1));
        }
    }
    Ok(command)
}

fn track(ui: &Ui, pal: &ThemePalette) {
    ui.painter().rect_filled(ui.max_rect(), 7, pal.control_bg);
    ui.painter().rect_stroke(
        ui.max_rect(),
        7,
        Stroke::new(1.0, pal.border),
        StrokeKind::Inside,
    );
}

impl PeekViewApp {
    pub(super) fn draw_top_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();
        let mut bar = self.toolbar(&ctx);
        let mut action = None;
        egui::Panel::top("peekview_topbar")
            .exact_size(44.0)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(pal.top_bar_bg)
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                let rect = ui.available_rect_before_wrap();
                let home = self.tabs.is_empty();
                let reserve = if home {
                    self.draw_brand(ui, rect.left_center());
                    124.0
                } else {
                    0.0
                };
                bar.arrange(ui, rect.width() - reserve);
                let mut left = rect.left();
                let mut right = rect.right() + GAP
                    - bar
                        .slots
                        .iter()
                        .filter(|s| s.visible && s.right)
                        .map(|s| s.width + GAP)
                        .sum::<f32>();
                for (i, slot) in bar.slots.iter().enumerate().filter(|(_, s)| s.visible) {
                    let cursor = if slot.right { &mut right } else { &mut left };
                    let cell = Rect::from_center_size(
                        Pos2::new(*cursor + slot.width * 0.5, rect.center().y),
                        Vec2::new(slot.width, ui_kit::BUTTON_SIZE),
                    );
                    *cursor += slot.width + GAP;
                    let ui = &mut ui.new_child(
                        UiBuilder::new()
                            .id_salt(("tool", i))
                            .max_rect(cell)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let label = slot.labeled;
                    let cmd = match slot.control {
                        Button(t) => {
                            let resp = ui_kit::tool_button(
                                ui,
                                &pal,
                                Some(t.icon),
                                label.then_some(t.label),
                                t.active,
                                matches!(t.cmd, Present(_)),
                                &t.tip(),
                            );
                            if t.cmd == Translate && resp.secondary_clicked() {
                                Some(TranslationSettings)
                            } else if resp.clicked() {
                                if t.cmd == Search && t.active {
                                    if let Some(tab) = self.focused_tab_mut() {
                                        tab.close_find(&ctx);
                                    }
                                    None
                                } else {
                                    Some(t.cmd)
                                }
                            } else {
                                None
                            }
                        }
                        Choice(pair) => {
                            let tips = pair.map(Tool::tip);
                            let items = [0, 1].map(|n| {
                                let t = pair[n];
                                (
                                    Some(t.cmd),
                                    Some(t.icon),
                                    if label { t.label } else { "" },
                                    tips[n].as_str(),
                                )
                            });
                            ui_kit::segmented_control(
                                ui,
                                &pal,
                                "mode",
                                pair.iter().find(|b| b.active).map(|b| b.cmd),
                                &items,
                            )
                            .flatten()
                        }
                        Themes => {
                            let themes = THEMES.map(|(t, icon, name)| {
                                (
                                    t,
                                    Some(icon),
                                    if label { name } else { "" },
                                    match t {
                                        AppTheme::Light => "明亮    I",
                                        AppTheme::EyeCare => "护眼    I",
                                        AppTheme::Dark => "夜间    I",
                                    },
                                )
                            });
                            ui_kit::segmented_control(ui, &pal, "theme", self.theme, &themes)
                                .map(Theme)
                        }
                        Scale(factor) => match ui_kit::zoom_capsule(
                            ui,
                            &pal,
                            "zoom",
                            factor,
                            "缩小    − / Alt+滚轮",
                            "重置缩放    Ctrl+0",
                            "放大    + / Alt+滚轮",
                        ) {
                            ZoomAction::None => None,
                            a => Some(Zoom(a)),
                        },
                        Page | Row => {
                            track(ui, &pal);
                            let focus = self.focus_jump.take();
                            if let Some(tab) = self.focused_tab_mut() {
                                match jump_field(ui, &pal, tab, focus == Some(tab.id)) {
                                    Ok(cmd) => cmd,
                                    Err(msg) => {
                                        self.show_toast(msg);
                                        None
                                    }
                                }
                            } else {
                                None
                            }
                        }
                        Images => {
                            track(ui, &pal);
                            if let Some(Tab {
                                viewer: TabViewer::Image(img),
                                ..
                            }) = self.focused_tab()
                            {
                                let prev = ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::ChevronLeft,
                                    false,
                                    "上一张    ←",
                                )
                                .clicked();
                                let range = cell.shrink2(Vec2::new(ui_kit::BUTTON_SIZE, 0.0));
                                let s = format!("{} / {}", img.sibling_idx + 1, img.siblings.len());
                                let g = ui.painter().layout_no_wrap(
                                    s,
                                    FontId::proportional(12.2),
                                    pal.text,
                                );
                                ui.painter_at(range).galley(
                                    range.center() - g.size() * 0.5,
                                    g,
                                    pal.text,
                                );
                                ui.advance_cursor_after_rect(range);
                                let next = ui_kit::icon_button(
                                    ui,
                                    &pal,
                                    Icon::ChevronRight,
                                    false,
                                    "下一张    →",
                                )
                                .clicked();
                                if prev {
                                    Some(Step(-1))
                                } else if next {
                                    Some(Step(1))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        More => {
                            let id = egui::Id::unique("peekview_more");
                            let resp = ui_kit::icon_button(
                                ui,
                                &pal,
                                Icon::More,
                                egui::Popup::is_id_open(&ctx, id),
                                "更多操作",
                            );
                            let mut clicked = None;
                            egui::Popup::menu(&resp)
                                .id(id)
                                .align(egui::RectAlign::BOTTOM_END)
                                .gap(6.0)
                                .frame(ui_kit::popover_frame(&pal).inner_margin(6))
                                .layout(Layout::top_down(Align::Min))
                                .width(246.0)
                                .show(|ui| {
                                    let mut tools = Vec::new();
                                    for slot in bar.slots.iter().filter(|s| !s.visible) {
                                        slot.control.tools(self.theme, &mut tools);
                                    }
                                    let extra = self.action_list(&ctx);
                                    let extras = extra.into_iter().filter(|t| {
                                        matches!(
                                            t.cmd,
                                            Reopen
                                                | TranslationSettings
                                                | CopyPath
                                                | RotateBack
                                                | Present(true)
                                        )
                                    });
                                    ui.set_width(246.0);
                                    ScrollArea::vertical()
                                        .max_height((ctx.content_rect().height() - 90.0).min(540.0))
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            for item in
                                                tools.into_iter().chain(extras).chain([Tool::new(
                                                    Palette,
                                                    Icon::Keyboard,
                                                    "快速操作",
                                                    "Ctrl+K",
                                                )])
                                            {
                                                if super::overlays::menu_row(ui, &pal, item, false)
                                                    .clicked()
                                                {
                                                    clicked = Some(item.cmd);
                                                    ui.close();
                                                }
                                            }
                                        });
                                });
                            clicked
                        }
                    };
                    if cmd.is_some() {
                        action = cmd;
                    }
                }
                ui.painter().hline(
                    ui.clip_rect().x_range(),
                    rect.bottom() + 7.5,
                    Stroke::new(1.0, pal.divider),
                );
            });
        if let Some(cmd) = action {
            self.run_command(cmd, &ctx);
        }
    }
}
