// Browser-style tab strip with independent close/drag targets and fixed actions.
// Vector indices are transient. Keep the two visible documents by ID when reordering.
use super::*;
use crate::office_bridge::strip_verbatim_prefix;
use crate::theme::ThemePalette;
use egui::{Align2, StrokeKind, UiBuilder};

const HISTORY_LIMIT: usize = 12;
const TAB_GAP: f32 = 3.0;

#[derive(Default)]
pub(super) struct Strip {
    offset: f32,
    last_focus: Option<(u64, usize, usize, i32)>,
}

impl Strip {
    fn position(&mut self, id: u64, index: usize, count: usize, width: f32, step: f32, delta: f32) {
        let focus = (id, index, count, width.round() as i32);
        // Only follow when selection or geometry changes, never fight manual scrolling.
        if self.last_focus != Some(focus) {
            let start = index as f32 * step;
            self.offset = self.offset.min(start).max(start + step - TAB_GAP - width);
            self.last_focus = Some(focus);
        }
        self.offset =
            (self.offset + delta).clamp(0.0, (count as f32 * step - TAB_GAP - width).max(0.0));
    }
}

fn move_tab<T>(
    tabs: &mut [T],
    from: usize,
    to: usize,
    primary: &mut usize,
    right: &mut Option<usize>,
) {
    let remap = |index: usize| {
        if index == from {
            to
        } else if from < index && index <= to {
            index - 1
        } else if to <= index && index < from {
            index + 1
        } else {
            index
        }
    };
    if from < to {
        tabs[from..=to].rotate_left(1);
    } else {
        tabs[to..=from].rotate_right(1);
    }
    *primary = remap(*primary);
    *right = right.map(remap);
}

pub(super) fn remember(closed: &mut Vec<PathBuf>, path: PathBuf) {
    closed.retain(|p| !paths_equal_win(p, &path));
    closed.insert(0, path);
    closed.truncate(HISTORY_LIMIT);
}

pub(super) fn badge(ui: &Ui, pal: &ThemePalette, kind: FileKind, center: Pos2) {
    let tint = kind_badge_color(kind);
    let fg = tint.lerp_to_gamma(pal.text, if pal.text.r() > 140 { 0.49 } else { 0.23 });
    let rect = Rect::from_center_size(center, Vec2::new(34.0, 18.0));
    ui.painter().rect_filled(rect, 4, tint.gamma_multiply(0.13));
    ui.painter().text(
        center,
        Align2::CENTER_CENTER,
        kind.badge(),
        FontId::proportional(10.4),
        fg,
    );
}

#[derive(Clone, Copy)]
enum TabEvent {
    Select(usize),
    Close(usize),
    CloseOthers(usize),
    Compare(usize),
    CopyPath(usize),
    Reveal(usize),
    Move(usize, usize),
    Command(Command),
}

impl PeekViewApp {
    pub(super) fn copy_path(&mut self, idx: usize, ctx: &Context) {
        if let Some(tab) = self.tabs.get(idx) {
            ctx.copy_text(strip_verbatim_prefix(&tab.path));
            self.show_toast("已复制文件路径");
        }
    }
    pub(super) fn reveal_tab(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get(idx) {
            let path = strip_verbatim_prefix(&tab.path);
            if !tab.path.is_file()
                || std::process::Command::new("explorer.exe")
                    .arg(format!("/select,{path}"))
                    .spawn()
                    .is_err()
            {
                self.show_toast("无法在资源管理器中定位该文件");
            }
        }
    }
    pub(super) fn reopen_closed(&mut self, index: usize, ctx: &Context) {
        if index >= self.closed.len() {
            self.show_toast("本次使用中还没有关闭的文件");
            return;
        }
        let path = self.closed.remove(index);
        self.open_file(path, qpc_now(), true, ctx);
    }
    pub(super) fn swap_panes(&mut self, ctx: &Context) {
        if let Some(right) = &mut self.split_tab {
            std::mem::swap(&mut self.primary_tab, right);
            self.split_focus_right = !self.split_focus_right;
            self.update_window_title(ctx);
        }
    }
    fn tab_event(&mut self, event: TabEvent, ctx: &Context) {
        match event {
            TabEvent::Select(i) => self.select_tab(i, ctx),
            TabEvent::Close(i) => self.close_tab(i, ctx),
            TabEvent::Reveal(i) => self.reveal_tab(i),
            TabEvent::CopyPath(i) => self.copy_path(i, ctx),
            TabEvent::Compare(i) => {
                let current = self.focused_tab_idx().unwrap_or(0);
                if i == current {
                    return;
                }
                self.primary_tab = current;
                self.split_tab = Some(i);
                self.split_focus_right = false;
                self.update_window_title(ctx);
            }
            TabEvent::CloseOthers(i) => {
                for index in (0..self.tabs.len()).rev().filter(|&idx| idx != i) {
                    self.close_tab(index, ctx);
                }
            }
            TabEvent::Move(from, to) => {
                move_tab(
                    &mut self.tabs,
                    from,
                    to,
                    &mut self.primary_tab,
                    &mut self.split_tab,
                );
            }
            TabEvent::Command(cmd) => self.run_command(cmd, ctx),
        }
        ctx.request_repaint();
    }

    pub(super) fn draw_tab_bar(&mut self, ui: &mut Ui) {
        let Some(focused) = self.focused_tab_idx() else {
            return;
        };
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();
        let count = self.tabs.len();
        let split = self.split_tab.is_some();
        let mut event = None;
        egui::Panel::top("peekview_tabbar")
            .show_separator_line(false)
            .exact_size(38.0)
            .frame(
                Frame::NONE
                    .fill(pal.tab_bar_bg)
                    .inner_margin(Margin::symmetric(10, 4)),
            )
            .show(ui, |ui| {
                let row = ui.available_rect_before_wrap();
                let mut actions = ui.new_child(
                    UiBuilder::new()
                        .max_rect(row)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                actions.spacing_mut().item_spacing.x = 4.0;
                if count > 1 {
                    let label = if row.width() < 670.0 {
                        None
                    } else if split {
                        Some("退出分屏")
                    } else {
                        Some("左右分屏")
                    };
                    if ui_kit::tool_button(
                        &mut actions,
                        &pal,
                        Some(Icon::SplitView),
                        label,
                        split,
                        false,
                        "左右分屏    Ctrl+\\",
                    )
                    .clicked()
                    {
                        event = Some(TabEvent::Command(Command::ToggleSplit));
                    }
                    if split
                        && ui_kit::icon_button(
                            &mut actions,
                            &pal,
                            Icon::Columns,
                            false,
                            "交换左右窗格",
                        )
                        .clicked()
                    {
                        event = Some(TabEvent::Command(Command::Swap));
                    }
                    if ui_kit::icon_button(
                        &mut actions,
                        &pal,
                        Icon::ChevronDown,
                        false,
                        "查找打开的标签    Ctrl+K",
                    )
                    .clicked()
                    {
                        self.open_palette(true, &ctx);
                    }
                }
                let end = actions.available_rect_before_wrap().right();
                let room = end - row.left() - 35.0;
                let step = ((room + TAB_GAP) / count as f32).clamp(158.0, 232.0);
                let width = room.min(step * count as f32 - TAB_GAP);
                let rail = Rect::from_min_size(row.min, Vec2::new(width, 30.0));
                let plus_rect = Rect::from_center_size(
                    rail.right_center() + Vec2::new(19.0, 0.0),
                    Vec2::splat(28.0),
                );
                let mut plus = ui.new_child(UiBuilder::new().max_rect(plus_rect));
                if ui_kit::icon_button(&mut plus, &pal, Icon::Plus, false, "打开文件    Ctrl+O")
                    .clicked()
                {
                    event = Some(TabEvent::Command(Command::Open));
                }
                let scroll = if ui.rect_contains_pointer(rail) {
                    ui.input(|i| {
                        let d = i.smooth_scroll_delta();
                        -(d.x + d.y) * 1.65
                    })
                } else {
                    0.0
                };
                self.strip
                    .position(self.tabs[focused].id, focused, count, width, step, scroll);
                let ui = &mut ui.new_child(UiBuilder::new().max_rect(rail).id_salt("tabs"));
                ui.shrink_clip_rect(rail);
                let origin = rail.left() - self.strip.offset;
                let mut dragging = None;
                for (i, tab) in self.tabs.iter().enumerate() {
                    let rect = Rect::from_min_size(
                        Pos2::new(origin + step * i as f32, rail.top()),
                        Vec2::new(step - TAB_GAP, 30.0),
                    );
                    let id = ui.scope_id().with(tab.id);
                    let close_rect =
                        Rect::from_min_max(Pos2::new(rect.right() - 27.0, rect.top()), rect.max);
                    let body = ui.interact(
                        Rect::from_min_max(rect.min, close_rect.left_bottom()),
                        id.with("tab"),
                        Sense::click_and_drag(),
                    );
                    let close = ui.interact(close_rect, id.with("close"), Sense::click());
                    let selected = focused == i;
                    let side = if split && self.primary_tab == i {
                        Some("左")
                    } else if self.split_tab == Some(i) {
                        Some("右")
                    } else {
                        None
                    };
                    let hovered = body.hovered() || close.hovered() || body.context_menu_opened();
                    if hovered {
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if ui.is_rect_visible(rect) {
                        let p = ui.painter();
                        if selected || side.is_some() {
                            p.rect_filled(
                                rect,
                                7,
                                if selected {
                                    pal.tab_active_bg
                                } else {
                                    pal.surface_odd
                                },
                            );
                            p.rect_stroke(
                                rect,
                                7,
                                Stroke::new(
                                    1.0,
                                    if selected {
                                        pal.accent.gamma_multiply(0.54)
                                    } else {
                                        pal.border
                                    },
                                ),
                                StrokeKind::Inside,
                            );
                        } else if hovered {
                            p.rect_filled(rect, 7, pal.tab_hover_bg);
                        } else if i + 1 < count && i + 1 != focused {
                            p.vline(
                                rect.right() + 1.5,
                                rect.top() + 7.0..=rect.bottom() - 7.0,
                                Stroke::new(1.0, pal.border),
                            );
                        }
                        let mut text = rect.shrink2(Vec2::new(8.0, 0.0));
                        if let Some(side) = side {
                            p.text(
                                text.left_center(),
                                Align2::LEFT_CENTER,
                                side,
                                FontId::proportional(11.0),
                                pal.active_pill_text,
                            );
                            text.min.x += 16.0;
                        }
                        badge(
                            ui,
                            &pal,
                            tab.kind,
                            text.left_center() + Vec2::new(17.0, 0.0),
                        );
                        text.min.x += 41.0;
                        text.max.x = close_rect.left() - 1.0;
                        ui_kit::text_line(
                            ui,
                            text,
                            &tab.title,
                            12.8,
                            if selected || hovered || side.is_some() {
                                pal.text
                            } else {
                                pal.muted
                            },
                        );
                        if close.hovered() {
                            p.rect_filled(
                                Rect::from_center_size(close_rect.center(), Vec2::splat(20.0)),
                                5,
                                pal.close_hover_bg,
                            );
                        }
                        ui_kit::draw_icon(
                            p,
                            close_rect.center(),
                            11.0,
                            Icon::Close,
                            if close.hovered() {
                                pal.close_hover_fg
                            } else {
                                pal.muted.gamma_multiply(if hovered || selected {
                                    1.0
                                } else {
                                    0.68
                                })
                            },
                        );
                        ui_kit::focus_ring(ui, &body, &pal);
                        ui_kit::focus_ring(ui, &close, &pal);
                    }
                    if close.clicked() || body.middle_clicked() || close.middle_clicked() {
                        event = Some(TabEvent::Close(i));
                    } else if body.clicked() {
                        event = Some(TabEvent::Select(i));
                    }
                    if body.dragged() || body.drag_stopped() {
                        dragging = Some((i, body.drag_stopped()));
                    }
                    body.context_menu(|ui| {
                        ui.set_min_width(148.0);
                        let mut item = |label: &str, act: TabEvent| {
                            if ui.button(label).clicked() {
                                event = Some(act);
                                ui.close();
                            }
                        };
                        if !selected {
                            item("与当前文件分屏", TabEvent::Compare(i));
                        }
                        if split {
                            item("交换左右窗格", TabEvent::Command(Command::Swap));
                        }
                        item("复制文件路径", TabEvent::CopyPath(i));
                        item("打开所在文件夹", TabEvent::Reveal(i));
                        if !self.closed.is_empty() {
                            item("重新打开关闭的文件", TabEvent::Command(Command::Reopen));
                        }
                        if count > 1 {
                            item("关闭其他标签", TabEvent::CloseOthers(i));
                        }
                        item("关闭标签", TabEvent::Close(i));
                    });
                    body.on_hover_ui(|ui| {
                        ui.label(strip_verbatim_prefix(&tab.path));
                        ui.weak("拖动排序 · 右键更多 · 中键关闭");
                    });
                    close.on_hover_text("关闭标签");
                }
                if let Some((from, released)) = dragging
                    && let Some(pos) = ctx.pointer_interact_pos()
                {
                    ui.set_cursor_icon(CursorIcon::Grabbing);
                    if rail.expand2(Vec2::new(16.0, 24.0)).contains(pos) {
                        let to = (((pos.x - origin) / step).floor() as usize).min(count - 1);
                        if from != to {
                            let x = origin + step * (to + usize::from(to > from)) as f32 - 1.5;
                            ui.painter().vline(
                                x.clamp(rail.left() + 1.0, rail.right() - 1.0),
                                rail.y_range(),
                                Stroke::new(2.0, pal.accent),
                            );
                            if released {
                                event = Some(TabEvent::Move(from, to));
                            }
                        }
                        if !released && width < step * count as f32 - TAB_GAP {
                            let edge = if pos.x < rail.left() + 16.0 {
                                -1.0
                            } else if pos.x > rail.right() - 16.0 {
                                1.0
                            } else {
                                0.0
                            };
                            if edge != 0.0 {
                                self.strip.offset +=
                                    edge * ui.input(|i| i.stable_dt.min(0.05)) * 480.0;
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            });
        if let Some(event) = event {
            self.tab_event(event, &ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reordering_keeps_both_panes_on_the_same_documents() {
        for i in 0..5 {
            for j in 0..5 {
                let mut tabs = [0, 1, 2, 3, 4];
                let mut p = 1;
                let mut r = Some(3);
                move_tab(&mut tabs, i, j, &mut p, &mut r);
                assert_eq!(tabs[p], 1);
                assert_eq!(tabs[r.unwrap()], 3);
                assert_eq!(tabs[j], i);
            }
        }
    }
    #[test]
    fn follows_keyboard_focus_but_permits_manual_scroll() {
        let mut strip = Strip::default();
        strip.position(6, 5, 6, 300.0, 160.0, 0.0);
        assert_eq!(strip.offset, 657.0);
        strip.position(6, 5, 6, 300.0, 160.0, -180.0);
        assert_eq!(strip.offset, 477.0);
        strip.position(1, 0, 6, 300.0, 160.0, 0.0);
        assert_eq!(strip.offset, 0.0);
    }
    #[test]
    fn recent_closures_are_bounded_and_deduplicated() {
        let mut history = Vec::new();
        for n in 0..20 {
            remember(&mut history, format!("figure{n}.png").into());
        }
        remember(&mut history, "FIGURE15.png".into());
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert_eq!(history[0], Path::new("FIGURE15.png"));
        assert_eq!(history[1], Path::new("figure19.png"));
    }
}
