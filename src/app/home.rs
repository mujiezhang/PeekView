// Start screen. Shared format groups drive both the clickable shortcuts and the
// native Windows picker. Artwork is decoded once, only for an empty window.
use super::*;
use crate::theme::ThemePalette;
use egui::{Align2, StrokeKind};

struct Group {
    title: &'static str,
    description: &'static str,
    extensions: &'static [&'static str],
    icon: Icon,
    kind: FileKind,
}
const GROUPS: [Group; 4] = [
    Group {
        title: "文档",
        description: "PDF · Word · PPT",
        extensions: &["pdf", "docx", "doc", "pptx", "ppt"],
        icon: Icon::BookOpen,
        kind: FileKind::Pdf,
    },
    Group {
        title: "图片",
        description: "PNG · JPG · SVG",
        extensions: &[
            "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "svg",
        ],
        icon: Icon::Photo,
        kind: FileKind::Image,
    },
    Group {
        title: "表格",
        description: "Excel · CSV · TSV",
        extensions: &["xlsx", "xlsm", "xlsb", "xls", "ods", "tsv", "tab", "csv"],
        icon: Icon::Grid,
        kind: FileKind::Spreadsheet,
    },
    Group {
        title: "文本",
        description: "Markdown · TXT",
        extensions: &[
            "md", "markdown", "mkd", "mdown", "txt", "log", "json", "toml", "yaml", "yml", "xml",
            "ini", "cfg", "rs", "py", "r", "sh", "ps1", "c", "cpp", "h", "hpp", "js", "ts", "css",
            "html", "sql", "bed", "gff", "gtf", "vcf", "sam",
        ],
        icon: Icon::Code,
        kind: FileKind::Markdown,
    },
];

fn illustration(ctx: &Context) -> Option<TextureHandle> {
    let tree = resvg::usvg::Tree::from_data(
        include_bytes!("../../assets/home/files.svg"),
        &Default::default(),
    )
    .ok()?;
    let size = tree.size().to_int_size();
    let mut pix = resvg::tiny_skia::Pixmap::new(size.width() * 2, size.height() * 2)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(2.0, 2.0),
        &mut pix.as_mut(),
    );
    let image = ColorImage::from_rgba_premultiplied(
        [pix.width() as usize, pix.height() as usize],
        pix.data(),
    );
    Some(ctx.load_texture("welcome", image, TextureOptions::LINEAR))
}

fn paint_texture(ui: &Ui, tex: &TextureHandle, rect: Rect) {
    ui.painter().image(
        tex.id(),
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
}

fn group_button(ui: &Ui, pal: &ThemePalette, rect: Rect, index: usize) -> bool {
    let g = &GROUPS[index];
    let resp = ui
        .interact(
            rect,
            ui.scope_id().with(("open_group", index)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    let p = ui.painter();
    let hover = resp.hovered() || resp.has_focus();
    let ink = kind_badge_color(g.kind)
        .lerp_to_gamma(pal.text, if pal.text.r() > 140 { 0.38 } else { 0.12 });
    let fill = if resp.is_pointer_button_down_on() {
        pal.header_bg
    } else {
        pal.top_bar_bg
    };
    p.rect_filled(rect, 11, fill);
    p.rect_stroke(
        rect,
        11,
        Stroke::new(1.0, if hover { ink } else { pal.border }),
        StrokeKind::Inside,
    );
    let small = rect.width() < 161.0;
    let icon = Rect::from_center_size(
        rect.left_center() + Vec2::new(if small { 23.0 } else { 31.0 }, 0.0),
        Vec2::splat(if small { 29.0 } else { 35.0 }),
    );
    p.rect_filled(icon, 9, ink.gamma_multiply(0.12));
    ui_kit::draw_icon(
        p,
        icon.center(),
        if small { 17.0 } else { 20.0 },
        g.icon,
        ink,
    );
    let anchor = icon.right_center() + Vec2::new(if small { 7.0 } else { 11.0 }, 0.0);
    p.text(
        anchor - Vec2::new(0.0, if small { 0.0 } else { 10.0 }),
        Align2::LEFT_CENTER,
        g.title,
        FontId::proportional(14.0),
        if hover { ink } else { pal.text },
    );
    if !small {
        p.text(
            anchor + Vec2::new(0.0, 11.5),
            Align2::LEFT_CENTER,
            g.description,
            FontId::proportional(11.8),
            pal.muted,
        );
    }
    resp.on_hover_text(format!("选择{}文件\n{}", g.title, g.extensions.join("  ")))
        .clicked()
}

impl PeekViewApp {
    pub(super) fn pick_files(&mut self, group: Option<usize>, ctx: &Context) {
        let mut picker = rfd::FileDialog::new();
        if let Some(i) = group {
            let g = &GROUPS[i];
            picker = picker.add_filter(g.title, g.extensions);
        }
        let supported: Vec<_> = GROUPS
            .iter()
            .flat_map(|g| g.extensions.iter().copied())
            .collect();
        picker = picker.add_filter("支持的文件", &supported);
        for (i, g) in GROUPS.iter().enumerate() {
            if group != Some(i) {
                picker = picker.add_filter(g.title, g.extensions);
            }
        }
        if let Some(files) = picker.add_filter("所有文件", &["*"]).pick_files() {
            for path in files {
                self.open_file(path, qpc_now(), true, ctx);
            }
        }
    }

    pub(super) fn draw_brand(&mut self, ui: &Ui, origin: Pos2) {
        if self.logo_tex.is_none()
            && let Ok(img) =
                image::load_from_memory(include_bytes!("../../assets/icons/peekview_64.png"))
        {
            let rgba = img.to_rgba8();
            let image = ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            );
            self.logo_tex = Some(ui.ctx().load_texture("logo", image, TextureOptions::LINEAR));
        }
        if let Some(tex) = &self.logo_tex {
            paint_texture(
                ui,
                tex,
                Rect::from_center_size(origin + Vec2::new(14.0, 0.0), Vec2::splat(30.0)),
            );
        }
        ui.painter().text(
            origin + Vec2::new(36.0, -0.5),
            Align2::LEFT_CENTER,
            "PeekView",
            FontId::proportional(17.0),
            self.theme.palette().text,
        );
    }

    pub(super) fn draw_empty_home(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let pal = self.theme.palette();
        if self.home_art.is_none() {
            self.home_art = illustration(&ctx);
        }
        // Reflow vertically for a short window. The file picker remains on the first screen.
        let available = ui.available_size();
        let short = available.y < 490.0;
        let narrow = available.x < 715.0;
        let panel_h = if short {
            162.0
        } else if narrow {
            219.0
        } else {
            260.0
        };
        let group_h = if short { 54.0 } else { 78.0 };
        let gap = if short { 12.0 } else { 18.0 };
        let basics = panel_h + gap + group_h;
        let recent_h = if self.closed.is_empty() {
            0.0
        } else {
            55.0 + 45.0 * self.closed.len().min(3) as f32
        };
        let pad = ((available.y - basics - recent_h) * 0.42).max(if short { 16.0 } else { 28.0 });
        let mut pick = None;
        let mut restore = None;
        let mut clear = false;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let w = (ui.available_width() - if narrow { 36.0 } else { 72.0 }).min(812.0);
                let origin = Pos2::new(ui.max_rect().center().x - w * 0.5, ui.cursor().top() + pad);
                let panel = Rect::from_min_size(origin, Vec2::new(w, panel_h));
                let p = ui.painter();
                let surface = pal
                    .top_bar_bg
                    .lerp_to_gamma(pal.accent, if self.theme.is_dark() { 0.075 } else { 0.026 });
                let radius = CornerRadius::same(16);
                p.add(
                    Shadow {
                        offset: [0, 5],
                        blur: 22,
                        spread: 0,
                        color: pal.shadow_color.gamma_multiply(0.56),
                    }
                    .as_shape(panel, radius),
                );
                p.rect_filled(panel, radius, surface);
                p.rect_stroke(
                    panel,
                    radius,
                    Stroke::new(1.0, pal.border),
                    StrokeKind::Inside,
                );
                let x = panel.left() + if narrow { 24.0 } else { 43.0 };
                let y = panel.center().y;
                let art_w = (w * if narrow { 0.38 } else { 0.45 }).min(panel_h * 1.41);
                if let Some(tex) = &self.home_art {
                    let image = Rect::from_center_size(
                        Pos2::new(panel.right() - art_w * 0.54, y),
                        Vec2::new(art_w, art_w * 246.0 / 352.0),
                    );
                    paint_texture(ui, tex, image);
                }
                p.text(
                    Pos2::new(x, y - if short { 45.0 } else { 57.0 }),
                    Align2::LEFT_CENTER,
                    "拖入文件，开始阅读",
                    FontId::proportional(if narrow || short { 22.0 } else { 30.0 }),
                    pal.text,
                );
                p.text(
                    Pos2::new(x, y - if short { 13.0 } else { 14.0 }),
                    Align2::LEFT_CENTER,
                    if narrow {
                        "支持多选、标签切换与左右分屏"
                    } else {
                        "一次打开多个文件，分标签阅读或左右对照。"
                    },
                    FontId::proportional(if narrow { 12.5 } else { 14.0 }),
                    pal.muted,
                );
                let button = Rect::from_min_size(
                    Pos2::new(x, y + if short { 14.0 } else { 24.0 }),
                    Vec2::new(180.0, 41.0),
                );
                let resp = ui
                    .interact(button, ui.scope_id().with("open"), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let fill = if resp.is_pointer_button_down_on() {
                    pal.accent.lerp_to_gamma(Color32::BLACK, 0.19)
                } else if resp.hovered() {
                    pal.accent.lerp_to_gamma(Color32::BLACK, 0.09)
                } else {
                    pal.accent
                };
                p.rect_filled(button, 9, fill);
                ui_kit::draw_icon(
                    p,
                    button.left_center() + Vec2::new(22.0, 0.0),
                    18.0,
                    Icon::FolderOpen,
                    pal.on_accent,
                );
                p.text(
                    button.left_center() + Vec2::new(40.0, 0.0),
                    Align2::LEFT_CENTER,
                    "打开文件",
                    FontId::proportional(14.5),
                    pal.on_accent,
                );
                let key = Rect::from_center_size(
                    button.right_center() - Vec2::new(37.0, 0.0),
                    Vec2::new(52.0, 22.0),
                );
                p.rect_filled(key, 5, pal.on_accent.gamma_multiply(0.16));
                p.text(
                    key.center(),
                    Align2::CENTER_CENTER,
                    "Ctrl+O",
                    FontId::proportional(11.8),
                    pal.on_accent,
                );
                if resp.has_focus() {
                    p.rect_stroke(
                        button.expand(3.0),
                        11,
                        Stroke::new(1.5, pal.accent),
                        StrokeKind::Outside,
                    );
                }
                if resp.clicked() {
                    pick = Some(None);
                }
                let space = if narrow { 8.0 } else { 12.0 };
                let item_w = (w - 3.0 * space) / 4.0;
                for i in 0..4 {
                    let pos = panel.left_bottom() + Vec2::new(i as f32 * (item_w + space), gap);
                    if group_button(
                        ui,
                        &pal,
                        Rect::from_min_size(pos, Vec2::new(item_w, group_h)),
                        i,
                    ) {
                        pick = Some(Some(i));
                    }
                }
                if self.closed.is_empty() {
                    if !short {
                        p.text(
                            Pos2::new(panel.center().x, origin.y + basics + 39.0),
                            Align2::CENTER_CENTER,
                            "Alt + 滚轮  缩放       Ctrl + K  快速操作       F11  全屏阅读",
                            FontId::proportional(12.5),
                            pal.muted,
                        );
                    }
                } else {
                    let label = origin + Vec2::new(2.0, basics + 32.0);
                    p.text(
                        label,
                        Align2::LEFT_CENTER,
                        "最近关闭",
                        FontId::proportional(14.0),
                        pal.text,
                    );
                    p.text(
                        label + Vec2::new(68.0, 0.0),
                        Align2::LEFT_CENTER,
                        "仅本次使用",
                        FontId::proportional(11.8),
                        pal.muted,
                    );
                    let clear_rect = Rect::from_center_size(
                        Pos2::new(panel.right() - 24.0, label.y),
                        Vec2::new(48.0, 27.0),
                    );
                    let r = ui
                        .interact(clear_rect, ui.scope_id().with("forget"), Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand);
                    p.text(
                        clear_rect.center(),
                        Align2::CENTER_CENTER,
                        "清空",
                        FontId::proportional(12.2),
                        if r.hovered() {
                            pal.active_pill_text
                        } else {
                            pal.muted
                        },
                    );
                    clear = r
                        .on_hover_text("清除本次关闭记录，保留磁盘上的文件")
                        .clicked();
                    for (i, path) in self.closed.iter().take(3).enumerate() {
                        let rect = Rect::from_min_size(
                            origin + Vec2::new(0.0, basics + 53.0 + i as f32 * 45.0),
                            Vec2::new(w, 42.0),
                        );
                        let response = ui
                            .interact(rect, ui.scope_id().with(("recover", i)), Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand);
                        p.rect_filled(
                            rect,
                            8,
                            if response.hovered() {
                                pal.top_bar_bg
                            } else {
                                pal.status_bar_bg
                            },
                        );
                        ui_kit::draw_icon(
                            p,
                            rect.left_center() + Vec2::new(22.0, 0.0),
                            15.0,
                            Icon::Restore,
                            pal.muted,
                        );
                        let mut name = rect.shrink2(Vec2::new(40.0, 0.0));
                        if i == 0 {
                            name.max.x -= 80.0;
                            p.text(
                                rect.right_center() - Vec2::new(15.0, 0.0),
                                Align2::RIGHT_CENTER,
                                "Ctrl+Shift+T",
                                FontId::proportional(12.0),
                                pal.muted,
                            );
                        }
                        ui_kit::text_line(ui, name, &Tab::filename_of(path), 13.5, pal.text);
                        ui_kit::focus_ring(ui, &response, &pal);
                        if response
                            .on_hover_text(crate::office_bridge::strip_verbatim_prefix(path))
                            .clicked()
                        {
                            restore = Some(i);
                        }
                    }
                }
                ui.allocate_space(Vec2::new(
                    1.0,
                    pad + basics + recent_h + if short { 16.0 } else { 55.0 },
                ));
            });
        if clear {
            self.closed.clear();
        }
        if let Some(index) = restore {
            self.reopen_closed(index, &ctx);
        }
        if let Some(filter) = pick {
            self.pick_files(filter, &ctx);
        }
    }
}
