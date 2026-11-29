// Parallel Windows system font loader for crisp Chinese (Microsoft YaHei)
// + UI (Segoe UI) + code/table monospace (Consolas) rendering with minimal startup cost.

use egui::{FontData, FontDefinitions, FontFamily};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Start loading Windows font files on a background thread before window/GL creation
/// so disk reads overlap with GPU context initialization (near-zero cold-start cost).
pub fn spawn_font_loader() -> JoinHandle<FontDefinitions> {
    std::thread::Builder::new()
        .name("peekview-fonts".to_string())
        .spawn(build_windows_fonts)
        .expect("spawn font loader thread")
}

fn read_first_existing(candidates: &[&str]) -> Option<Vec<u8>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(bytes);
        }
    }
    None
}

fn build_windows_fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    // Load crisp Windows UI font, Chinese CJK font, and monospace font.
    let ui_font = read_first_existing(&[
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ]);
    let cjk_font = read_first_existing(&[
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ]);
    let mono_font = read_first_existing(&[
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\CascadiaMono.ttf",
    ]);

    if let Some(bytes) = ui_font {
        fonts
            .font_data
            .insert("win_ui".to_owned(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "win_ui".to_owned());
    }

    if let Some(bytes) = cjk_font {
        let mut data = FontData::from_owned(bytes);
        // Index 0 in msyh.ttc is Microsoft YaHei Regular.
        data.index = 0;
        fonts.font_data.insert("win_cjk".to_owned(), Arc::new(data));
        // Put CJK right after UI font for Proportional, and after Mono for Monospace.
        let prop = fonts.families.entry(FontFamily::Proportional).or_default();
        let insert_pos = usize::from(prop.first().map(|s| s == "win_ui").unwrap_or(false));
        prop.insert(insert_pos, "win_cjk".to_owned());
    }

    if let Some(bytes) = mono_font {
        fonts
            .font_data
            .insert("win_mono".to_owned(), Arc::new(FontData::from_owned(bytes)));
        let mono = fonts.families.entry(FontFamily::Monospace).or_default();
        mono.insert(0, "win_mono".to_owned());
        if fonts.font_data.contains_key("win_cjk") {
            mono.insert(1, "win_cjk".to_owned());
        }
    } else if fonts.font_data.contains_key("win_cjk") {
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push("win_cjk".to_owned());
    }

    fonts
}
