// Per-tab find controls, searchable commands and transient feedback. Input is the
// current frame's focus and document state. These overlays never persist queries.
use super::toolbar::{Tool, focus_value};
use super::*;
use crate::theme::ThemePalette;
use egui::{Align2, Response, StrokeKind};

#[derive(Default)]
pub(super) struct Palette {
    query: String,
    selected: usize,
    focus: bool,
    tabs_only: bool,
}

fn line(ui: &Ui, y: f32, pal: &ThemePalette) {
    ui.painter()
        .hline(ui.max_rect().x_range(), y, Stroke::new(1.0, pal.divider));
}

pub(super) fn menu_row(ui: &mut Ui, pal: &ThemePalette, t: Tool, selected: bool) -> Response {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let p = ui.painter();
        if selected || hovered {
            p.rect_filled(
                rect,
                6,
                if selected {
                    pal.active_pill_bg
                } else {
                    pal.hover_fill
                },
            );
        }
        let ink = if selected || t.active {
            pal.active_pill_text
        } else {
            pal.text
        };
        ui_kit::draw_icon(
            p,
            rect.left_center() + Vec2::new(17.0, 0.0),
            15.0,
            if t.active { Icon::Check } else { t.icon },
            if selected || t.active { ink } else { pal.muted },
        );
        p.text(
            rect.left_center() + Vec2::new(35.0, 0.0),
            Align2::LEFT_CENTER,
            t.label,
            FontId::proportional(13.0),
            ink,
        );
        p.text(
            rect.right_center() - Vec2::new(11.0, 0.0),
            Align2::RIGHT_CENTER,
            t.key,
            FontId::proportional(11.8),
            pal.muted,
        );
        ui_kit::focus_ring(ui, &resp, pal);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn tab_row(ui: &mut Ui, pal: &ThemePalette, tab: &Tab, active: bool, selected: bool) -> Response {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 46.0), Sense::click());
    if ui.is_rect_visible(rect) {
        if selected || resp.hovered() {
            ui.painter().rect_filled(
                rect,
                6,
                if selected {
                    pal.active_pill_bg
                } else {
                    pal.hover_fill
                },
            );
        }
        super::tabs::badge(ui, pal, tab.kind, rect.left_center() + Vec2::new(25.0, 0.0));
        let mut text = rect;
        text.min.x += 52.0;
        text.max.x -= 30.0;
        text.max.y -= 18.0;
        ui_kit::text_line(
            ui,
            text,
            &tab.title,
            13.4,
            if selected {
                pal.active_pill_text
            } else {
                pal.text
            },
        );
        if let Some(dir) = tab.path.parent() {
            ui_kit::text_line(
                ui,
                text.translate(Vec2::new(0.0, 18.0)),
                &crate::office_bridge::strip_verbatim_prefix(dir),
                11.5,
                pal.muted,
            );
        }
        if active {
            ui_kit::draw_icon(
                ui.painter(),
                rect.right_center() - Vec2::new(16.0, 0.0),
                14.0,
                Icon::Check,
                pal.accent,
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn matches_query(query: &str, text: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let text = text.to_lowercase();
    query.split_whitespace().all(|word| text.contains(word))
}

impl PeekViewApp {
    pub(super) fn open_palette(&mut self, tabs_only: bool, ctx: &Context) {
        egui::Popup::close_all(ctx);
        self.palette = Some(Palette {
            tabs_only,
            focus: true,
            ..Default::default()
        });
        ctx.request_repaint();
    }

    pub(super) fn draw_palette(&mut self, ctx: &Context) {
        let Some(mut state) = self.palette.take() else {
            return;
        };
        let pal = self.theme.palette();
        let size = ctx.content_rect().size();
        let mut command = None;
        let mut dismiss = false;
        let focus_requested = std::mem::take(&mut state.focus);
        let mut reveal_selection = focus_requested;
        let (up, down, enter) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::Enter),
            )
        });
        let popup = egui::Modal::new(egui::Id::unique("quick_switch"))
            .frame(ui_kit::popover_frame(&pal).inner_margin(10))
            .backdrop_color(Color32::from_black_alpha(if self.theme.is_dark() {
                140
            } else {
                68
            }))
            .show(ctx, |ui| {
                ui.set_width((size.x - 56.0).min(510.0));
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
                    ui_kit::draw_icon(ui.painter(), rect.center(), 17.0, Icon::Search, pal.accent);
                    let hint = if state.tabs_only {
                        "查找标签名称或路径"
                    } else {
                        "查找文件标签、操作或快捷键"
                    };
                    let edit = ui.add_sized(
                        [ui.available_width() - 39.0, 32.0],
                        egui::TextEdit::singleline(&mut state.query)
                            .frame(Frame::NONE)
                            .font(FontId::proportional(15.0))
                            .hint_text(hint),
                    );
                    if focus_requested || edit.changed() {
                        state.selected = 0;
                        reveal_selection = true;
                    }
                    if focus_requested || up || down {
                        edit.request_focus();
                    }
                    if ui_kit::close_circle_button(ui, &pal, 26.0, "关闭    Esc").clicked() {
                        dismiss = true;
                    }
                });
                line(ui, ui.cursor().top(), &pal);
                ui.add_space(6.0);
                let query = state.query.trim().to_lowercase();
                let tabs = self
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, tab)| {
                        matches_query(&query, &tab.title)
                            || matches_query(&query, &tab.path.to_string_lossy())
                    })
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>();
                let mut tools = if state.tabs_only {
                    Vec::new()
                } else {
                    self.action_list(ctx)
                };
                tools.retain(|t| matches_query(&query, &format!("{} {}", t.label, t.key)));
                let count = tabs.len() + tools.len();
                let visible = (size.y - 154.0).clamp(120.0, 390.0);
                state.selected = state.selected.min(count.saturating_sub(1));
                if count > 0 {
                    if up {
                        state.selected = (state.selected + count - 1) % count;
                    }
                    if down {
                        state.selected = (state.selected + 1) % count;
                    }
                }
                ScrollArea::vertical()
                    .id_salt("matches")
                    .max_height(visible)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        if count == 0 {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    RichText::new("没有匹配项，试试更短的关键词").color(pal.muted),
                                )
                            });
                        }
                        for index in 0..count {
                            let selected = state.selected == index;
                            let (resp, cmd) = if index < tabs.len() {
                                if index == 0 {
                                    ui.weak("已打开的文件");
                                }
                                let i = tabs[index];
                                (
                                    tab_row(
                                        ui,
                                        &pal,
                                        &self.tabs[i],
                                        self.focused_tab_idx() == Some(i),
                                        selected,
                                    ),
                                    Command::Switch(i),
                                )
                            } else {
                                if index == tabs.len() {
                                    ui.weak("可用操作");
                                }
                                let t = tools[index - tabs.len()];
                                (menu_row(ui, &pal, t, selected), t.cmd)
                            };
                            if selected && (up || down || reveal_selection) {
                                resp.scroll_to_me(None);
                            }
                            if resp.clicked() || (enter && selected) {
                                command = Some(cmd);
                            }
                        }
                    });
                line(ui, ui.cursor().top(), &pal);
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new("↑ ↓  选择      Enter  确认      Esc  关闭")
                            .size(12.0)
                            .color(pal.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.tabs.is_empty()
                            && ui
                                .small_button(if state.tabs_only {
                                    "全部操作"
                                } else {
                                    "只看标签"
                                })
                                .clicked()
                        {
                            state.tabs_only = !state.tabs_only;
                            state.selected = 0;
                            state.focus = true;
                            ctx.request_repaint();
                        }
                    });
                });
            });
        if let Some(cmd) = command {
            self.run_command(cmd, ctx);
        } else if !dismiss && !popup.should_close() {
            self.palette = Some(state);
        }
    }

    pub(super) fn draw_search_pill(&mut self, ctx: &Context) {
        let pal = self.theme.palette();
        let pane = if self.split_focus_right {
            self.right_pane_rect
        } else {
            self.left_pane_rect
        };
        let screen = ctx.content_rect();
        let width = (screen.width() - 34.0).min(438.0);
        let right = (pane.right() - 14.0)
            .max(screen.left() + width + 10.0)
            .min(screen.right() - 10.0);
        let Some(tab) = self.focused_tab_mut() else {
            return;
        };
        if !tab.search.open {
            return;
        }
        let mut close = false;
        egui::Area::new(tab.find_id().with("popup"))
            .order(Order::Foreground)
            .movable(false)
            .fixed_pos(Pos2::new(right - width, pane.top() + 10.0))
            .show(ctx, |ui| {
                ui_kit::popover_frame(&pal)
                    .inner_margin(Margin::symmetric(8, 7))
                    .show(ui, |ui| {
                        ui.set_width(width - 18.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(21.0), Sense::hover());
                            ui_kit::draw_icon(
                                ui.painter(),
                                rect.center(),
                                15.0,
                                Icon::Search,
                                pal.muted,
                            );
                            let id = tab.find_id();
                            let te = ui.add_sized(
                                [width - 286.0, 28.0],
                                egui::TextEdit::singleline(&mut tab.search.query)
                                    .id(id)
                                    .frame(Frame::NONE)
                                    .font(FontId::proportional(13.6))
                                    .hint_text("查找正文"),
                            );
                            if tab.search.focus_requested {
                                focus_value(&te, &tab.search.query);
                                tab.search.focus_requested = false;
                            }
                            if te.has_focus() {
                                ui.painter().hline(
                                    te.rect.x_range(),
                                    te.rect.bottom(),
                                    Stroke::new(1.5, pal.accent),
                                );
                            }
                            if te.changed() {
                                tab.search.reset_results();
                                ctx.request_repaint();
                            }
                            if !tab.search.query.is_empty() {
                                if ui_kit::close_circle_button(ui, &pal, 19.0, "清空关键词")
                                    .clicked()
                                {
                                    tab.search.query.clear();
                                    tab.search.reset_results();
                                    te.request_focus();
                                    ctx.request_repaint();
                                }
                            } else {
                                ui.allocate_exact_size(Vec2::splat(19.0), Sense::hover());
                            }
                            let search = &mut tab.search;
                            let count = if search.query.is_empty() {
                                String::new()
                            } else if search.searching {
                                format!("{}…", search.total_matches)
                            } else if search.total_matches == 0 && !te.changed() {
                                "无匹配".to_owned()
                            } else {
                                format!("{} / {}", search.current_match, search.total_matches)
                            };
                            let (r, resp) =
                                ui.allocate_exact_size(Vec2::new(69.0, 25.0), Sense::hover());
                            let ink = if count == "无匹配" {
                                pal.close_hover_fg
                            } else {
                                pal.muted
                            };
                            if ui_kit::text_line(ui, r, &count, 12.0, ink) {
                                resp.on_hover_text(count);
                            }
                            if ui_kit::tool_button(
                                ui,
                                &pal,
                                None,
                                Some("Aa"),
                                search.case_sensitive,
                                false,
                                "区分大小写",
                            )
                            .clicked()
                            {
                                search.case_sensitive = !search.case_sensitive;
                                search.reset_results();
                                te.request_focus();
                                ctx.request_repaint();
                            }
                            for (step, icon, tip) in [
                                (-1, Icon::ChevronLeft, "上一个    Shift+Enter / Shift+F3"),
                                (1, Icon::ChevronRight, "下一个    Enter / F3"),
                            ] {
                                if ui_kit::icon_button(ui, &pal, icon, false, tip).clicked() {
                                    tab.find_next(step, ctx);
                                    te.request_focus();
                                }
                            }
                            ui_kit::toolbar_divider(ui, &pal);
                            close = ui_kit::close_circle_button(ui, &pal, 24.0, "关闭查找    Esc")
                                .clicked();
                        });
                    });
            });
        if close {
            tab.close_find(ctx);
        }
    }
}

impl PeekViewApp {
    pub(super) fn draw_status_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();
        let Some(tab) = self.focused_tab() else {
            return;
        };
        let status = tab.status_text(&ctx);
        let kind = tab.kind;
        let mut quick = false;
        let mut toggle = false;
        egui::Panel::bottom("peekview_statusbar")
            .show_separator_line(false)
            .exact_size(30.0)
            .frame(
                Frame::NONE
                    .fill(pal.status_bar_bg)
                    .inner_margin(Margin::symmetric(12, 1)),
            )
            .show(ui, |ui| {
                let bounds = ui.available_rect_before_wrap();
                ui.painter().hline(
                    ui.clip_rect().x_range(),
                    bounds.top() - 0.5,
                    Stroke::new(1.0, pal.divider),
                );
                let mut controls = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(bounds)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                let wide = bounds.width() > 800.0;
                toggle = ui_kit::tool_button(
                    &mut controls,
                    &pal,
                    Some(Icon::Activity),
                    wide.then_some("运行状态"),
                    self.perf.show_details,
                    false,
                    "查看帧率、内存与打开耗时",
                )
                .clicked();
                quick = ui_kit::tool_button(
                    &mut controls,
                    &pal,
                    Some(Icon::Keyboard),
                    wide.then_some("快速操作  Ctrl+K"),
                    false,
                    false,
                    "快速操作与标签切换    Ctrl+K",
                )
                .clicked();
                let mut text = controls.available_rect_before_wrap();
                if text.width() > 480.0 {
                    super::tabs::badge(ui, &pal, kind, text.left_center() + Vec2::new(17.0, 0.0));
                    text.min.x += 44.0;
                }
                if ui_kit::text_line(ui, text, &status, 12.0, pal.muted) {
                    ui.interact(text, ui.scope_id().with("detail"), Sense::hover())
                        .on_hover_text(status);
                }
            });
        if quick {
            self.open_palette(false, &ctx);
        }
        if toggle {
            self.perf.show_details = !self.perf.show_details;
        }
        if self.perf.show_details {
            // Percentiles sort samples. Do that work only while diagnostics are open.
            let (_, med, p95, _) = self.perf.frame_percentiles_ms();
            let mut close = false;
            let panel = egui::Area::new(egui::Id::unique("peekview_perf_hud"))
                .order(Order::Foreground)
                .movable(false)
                .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-12.0, -37.0))
                .show(&ctx, |ui| {
                    ui_kit::popover_frame(&pal).show(ui, |ui| {
                        ui.set_width(306.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("运行状态").size(15.0));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                close =
                                    ui_kit::close_circle_button(ui, &pal, 22.0, "关闭").clicked();
                            });
                        });
                        ui.separator();
                        let mut row = |title: &str, value: String| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(title).size(12.5).color(pal.muted));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(RichText::new(value).size(12.7))
                                });
                            });
                        };
                        row(
                            "渲染",
                            if self.perf.is_idle() {
                                "空闲".into()
                            } else {
                                format!(
                                    "{:.0} FPS  ·  {:.1} ms / 帧",
                                    self.perf.live_fps(),
                                    self.perf.live_frame_ms()
                                )
                            },
                        );
                        if med > 0.0 {
                            row("帧耗时", format!("中位数 {med:.1} ms  ·  P95 {p95:.1} ms"));
                        }
                        row(
                            "内存",
                            format!(
                                "{:.0} MB  ·  {} 个标签",
                                self.perf.working_set_mb,
                                self.tabs.len()
                            ),
                        );
                        row("专用提交", format!("{:.0} MB", self.perf.private_commit_mb));
                        for (label, timing) in [
                            ("窗口显示", self.perf.timing.cold_window_appear_ms),
                            ("首次可读", self.perf.timing.cold_first_readable_ms),
                            ("最近唤起", self.perf.timing.last_hot_open_ipc_ms),
                            ("最近打开", self.perf.timing.last_hot_open_readable_ms),
                        ] {
                            if let Some(t) = timing {
                                row(label, format!("{t:.1} ms"));
                            }
                        }
                    });
                });
            if close || (!toggle && panel.response.clicked_elsewhere()) {
                self.perf.show_details = false;
            }
        }
    }

    pub(super) fn draw_feedback(&mut self, ctx: &Context, presenting: bool) {
        let pal = self.theme.palette();
        let screen = ctx.content_rect();
        // Notices also work in fullscreen, where there is no status bar.
        if let Some((text, started)) = &self.toast {
            let remaining = Duration::from_millis(2500).saturating_sub(started.elapsed());
            if remaining.is_zero() || presenting {
                self.toast = None;
            } else {
                egui::Area::new(egui::Id::unique("notice"))
                    .order(Order::Tooltip)
                    .interactable(false)
                    .fade_in(false)
                    .anchor(
                        Align2::CENTER_BOTTOM,
                        Vec2::new(
                            0.0,
                            if self.fullscreen || self.tabs.is_empty() {
                                -20.0
                            } else {
                                -48.0
                            },
                        ),
                    )
                    .show(ctx, |ui| {
                        let (fg, bg) = if self.theme.is_dark() {
                            (pal.text, pal.segment_active)
                        } else {
                            (pal.surface_even, pal.text)
                        };
                        ui_kit::popover_frame(&pal)
                            .fill(bg)
                            .stroke(Stroke::NONE)
                            .inner_margin(Margin::symmetric(17, 10))
                            .show(ui, |ui| {
                                ui.set_max_width((screen.width() - 80.0).min(560.0));
                                ui.label(RichText::new(text).color(fg).size(13.5));
                            });
                    });
                ctx.request_repaint_after(remaining);
            }
        }
        let count = ctx.input(|i| i.raw.hovered_files.len());
        if count > 0 && self.palette.is_none() && !self.translator.is_settings_open() {
            let p = ctx.layer_painter(egui::LayerId::new(Order::Tooltip, egui::Id::unique("drop")));
            p.rect_filled(screen, 0, pal.top_bar_bg.gamma_multiply(0.90));
            p.rect_stroke(
                screen.shrink(12.0),
                14,
                Stroke::new(2.0, pal.accent),
                StrokeKind::Inside,
            );
            ui_kit::draw_icon(
                &p,
                screen.center() - Vec2::new(0.0, 37.0),
                42.0,
                Icon::FolderOpen,
                pal.accent,
            );
            let label = if count == 1 {
                "松开即可打开文件".into()
            } else {
                format!("松开即可打开 {count} 个文件")
            };
            p.text(
                screen.center() + Vec2::new(0.0, 11.0),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(21.0),
                pal.text,
            );
            p.text(
                screen.center() + Vec2::new(0.0, 43.0),
                Align2::CENTER_CENTER,
                "每个文件使用独立标签",
                FontId::proportional(13.0),
                pal.muted,
            );
        }
    }
}
