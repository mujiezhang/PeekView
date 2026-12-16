// Headless shell regression tests. Replay native pointer and key events through
// egui at the minimum window size, using only the repository's small sample files.
use super::*;
use eframe::App;

struct Harness {
    ctx: Context,
    app: PeekViewApp,
    size: Vec2,
}
impl Harness {
    fn new() -> Self {
        let ctx = Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let app = PeekViewApp::new(
            &cc,
            PeekViewSettings::default(),
            StartupPreload::None,
            std::thread::spawn(FontDefinitions::default),
            None,
            Arc::default(),
            Arc::default(),
            qpc_now(),
            BenchConfig::default(),
        );
        Self {
            ctx,
            app,
            size: Vec2::new(520.0, 360.0),
        }
    }
    fn open(&mut self, name: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test_assets")
            .join(name);
        self.app.open_file(path, qpc_now(), true, &self.ctx);
        self.idle();
    }
    fn frame(&mut self, events: Vec<Event>, modifiers: Modifiers) {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            // Match a desktop GL backend. PDFium's first portrait texture is 1800×2329.
            max_texture_side: Some(8192),
            events: std::iter::once(Event::ModifiersChanged(modifiers))
                .chain(events)
                .collect(),
            ..Default::default()
        };
        self.app.raw_input_hook(&self.ctx, &mut input);
        let mut out = self.ctx.run_ui(input, |ui| {
            self.app.ui(ui, &mut eframe::Frame::_new_kittest())
        });
        out.textures_delta.clear();
    }
    fn idle(&mut self) {
        for _ in 0..3 {
            self.frame(vec![], Modifiers::NONE);
        }
    }
    fn click(&mut self, x: f32, y: f32) {
        let pos = Pos2::new(x, y);
        self.frame(vec![Event::PointerMoved(pos)], Modifiers::NONE);
        for pressed in [true, false] {
            self.frame(
                vec![Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
        }
        self.idle();
    }
    fn key(&mut self, key: Key, modifiers: Modifiers) {
        for pressed in [true, false] {
            self.frame(
                vec![Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat: false,
                    modifiers,
                }],
                modifiers,
            );
        }
        self.idle();
    }
    fn text(&mut self, value: &str) {
        self.frame(vec![Event::Text(value.into())], Modifiers::NONE);
        self.idle();
    }
}

#[test]
fn minimum_window_toolbar_clicks_and_find_focus() {
    let mut h = Harness::new();
    h.open("notes_gb18030.txt");
    let wrap = |app: &PeekViewApp| match &app.tabs[0].viewer {
        TabViewer::Text(t) => t.word_wrap,
        _ => unreachable!(),
    };
    let initial = wrap(&h.app);
    h.click(59.0, 22.0);
    assert_ne!(initial, wrap(&h.app), "toolbar click must reach its target");
    h.click(494.0, 22.0);
    assert!(egui::Popup::is_any_open(&h.ctx));
    h.key(Key::Escape, Modifiers::NONE);
    assert!(!egui::Popup::is_any_open(&h.ctx));
    h.key(Key::F, Modifiers::CTRL);
    h.text("gene");
    h.key(Key::Enter, Modifiers::NONE);
    h.text("s");
    assert_eq!(h.app.tabs[0].search.query, "genes");
    h.key(Key::F, Modifiers::CTRL);
    h.text("all");
    assert_eq!(h.app.tabs[0].search.query, "all");
    h.key(Key::Escape, Modifiers::NONE);
    assert!(!h.app.tabs[0].search.open);
}

#[test]
fn palette_switches_tabs_without_leaking_keys_and_restores_closed_file() {
    let mut h = Harness::new();
    h.open("notes_gb18030.txt");
    h.open("report.md");
    h.key(Key::K, Modifiers::CTRL);
    h.text("gb18030");
    h.key(Key::Enter, Modifiers::NONE);
    assert_eq!(h.app.focused_tab_idx(), Some(0));
    assert!(h.app.palette.is_none());
    h.key(Key::Backslash, Modifiers::CTRL);
    assert_eq!(h.app.split_tab, Some(1));
    assert!(h.app.left_pane_rect.width() >= 215.0 && h.app.right_pane_rect.width() >= 215.0);
    h.click(401.0, 198.0);
    assert_eq!(h.app.focused_tab_idx(), Some(1));
    h.app.run_command(Command::Swap, &h.ctx);
    assert_eq!(h.app.focused_tab_idx(), Some(1));
    h.key(Key::W, Modifiers::CTRL);
    assert_eq!(h.app.tabs.len(), 1);
    h.key(Key::T, Modifiers::CTRL | Modifiers::SHIFT);
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.focused_tab().unwrap().title, "report.md");
    assert!(h.app.closed.is_empty());
}

#[test]
fn pdf_jump_validates_replaces_and_does_not_advance_find() {
    let mut h = Harness::new();
    h.open("paper_bilingual_20p.pdf");
    let pdf = |h: &Harness| match &h.app.tabs[0].viewer {
        TabViewer::Pdf(p) => (p.page_count(), p.current_page, p.page_jump_input.clone()),
        _ => unreachable!(),
    };
    // PDFium and the other PDF tests share a worker lock. Wait for the actual page
    // metadata instead of tying the test to a fixed frame count or render speed.
    let started = Instant::now();
    while pdf(&h).0 == 0 && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(15));
        h.idle();
    }
    assert_eq!(pdf(&h).0, 20);
    h.key(Key::F, Modifiers::CTRL);
    h.text("no_such_phrase_12345");
    h.key(Key::G, Modifiers::CTRL);
    h.text("999");
    h.key(Key::Enter, Modifiers::NONE);
    assert_eq!(pdf(&h).1, 0);
    assert!(h.ctx.memory(|m| m.has_focus(h.app.tabs[0].jump_id())));
    h.text("8");
    h.key(Key::Enter, Modifiers::NONE);
    assert_eq!(pdf(&h), (20, 7, "8".to_owned()));
    assert!(h.app.tabs[0].search.open);
    h.key(Key::G, Modifiers::CTRL);
    h.text("4");
    h.key(Key::Escape, Modifiers::NONE);
    assert_eq!(pdf(&h).2, "8");
    assert!(h.app.tabs[0].search.open);
    h.key(Key::Escape, Modifiers::NONE);
    assert!(!h.app.tabs[0].search.open);
    h.key(Key::F11, Modifiers::NONE);
    assert!(h.app.fullscreen);
    h.key(Key::G, Modifiers::CTRL);
    assert!(h.app.fullscreen_chrome_open);
    h.text("12");
    h.key(Key::Enter, Modifiers::NONE);
    assert_eq!(pdf(&h).1, 11);
    h.key(Key::Escape, Modifiers::NONE);
    assert!(!h.app.fullscreen);
}

#[test]
fn dragging_a_tab_keeps_the_active_file_and_middle_click_restores_it() {
    let mut h = Harness::new();
    h.open("notes_gb18030.txt");
    h.open("report.md");
    let drag = |h: &mut Harness, x, pressed, button| {
        let pos = Pos2::new(x, 63.0);
        h.frame(vec![Event::PointerMoved(pos)], Modifiers::NONE);
        h.frame(
            vec![Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
    };
    drag(&mut h, 84.0, true, egui::PointerButton::Primary);
    drag(&mut h, 290.0, false, egui::PointerButton::Primary);
    h.idle();
    assert_eq!(h.app.tabs[0].title, "report.md");
    assert_eq!(h.app.focused_tab_idx(), Some(0));
    for pressed in [true, false] {
        drag(&mut h, 84.0, pressed, egui::PointerButton::Middle);
    }
    h.idle();
    assert_eq!(h.app.tabs.len(), 1);
    h.key(Key::T, Modifiers::CTRL | Modifiers::SHIFT);
    assert_eq!(h.app.focused_tab().unwrap().title, "report.md");
}

#[test]
fn input_text_and_scrollbars_follow_the_app_even_after_os_theme_change() {
    let ctx = Context::default();
    for theme in [AppTheme::Dark, AppTheme::EyeCare, AppTheme::Light] {
        theme.apply_egui_visuals(&ctx);
        let input = egui::RawInput {
            system_theme: Some(if theme.is_dark() {
                egui::Theme::Light
            } else {
                egui::Theme::Dark
            }),
            ..Default::default()
        };
        ctx.run_ui(input, |_| {}).textures_delta.clear();
        let style = ctx.global_style();
        assert_eq!(style.visuals.dark_mode, theme.is_dark());
        assert_eq!(
            style.visuals.override_text_color,
            Some(theme.palette().text)
        );
        assert!(style.spacing.scroll.foreground_color);
    }
}

#[test]
fn split_tracks_window_width_and_preserves_dragged_ratio_across_minimum() {
    let mut h = Harness::new();
    h.open("notes_utf8_bom.txt");
    h.open("report.md");
    h.key(Key::Backslash, Modifiers::CTRL);
    h.size.x = 1200.0;
    h.idle();
    let right_width = |h: &Harness| h.app.right_pane_rect.width();
    assert!((right_width(&h) - 600.0).abs() < 2.0);
    for (pressed, x) in [(true, h.app.right_pane_rect.left()), (false, 820.0)] {
        let pos = Pos2::new(x, 180.0);
        h.frame(vec![Event::PointerMoved(pos)], Modifiers::NONE);
        h.frame(
            vec![Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
    }
    h.idle();
    assert!(
        (right_width(&h) - 380.0).abs() < 2.0,
        "width {}",
        right_width(&h)
    );
    h.size.x = 520.0;
    h.idle();
    assert!((right_width(&h) - 220.0).abs() < 2.0);
    h.size.x = 1200.0;
    h.idle();
    assert!((right_width(&h) - 380.0).abs() < 2.0);
}
