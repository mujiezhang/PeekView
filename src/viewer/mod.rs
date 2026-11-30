// Viewer module declarations, shared search state, and unified modifier-wheel actions.

pub mod image;
pub mod markdown;
pub mod office;
pub mod pdf;
pub mod slides;
pub mod spreadsheet;
pub mod table;
pub mod text;
pub mod word;

/// Shared search bar state driven from the main app chrome and consumed by active viewers.
#[derive(Clone, Debug, Default)]
pub struct SearchState {
    pub open: bool,
    pub focus_requested: bool,
    pub query: String,
    pub case_sensitive: bool,
    pub total_matches: usize,
    pub current_match: usize, // 1-based for display when total_matches > 0
    pub searching: bool,
}

impl SearchState {
    pub fn reset_results(&mut self) {
        self.total_matches = 0;
        self.current_match = 0;
        self.searching = false;
    }
}

/// Unified modifier + mouse-wheel actions captured in `raw_input_hook` across ALL file types:
/// - `Alt + Wheel`   -> `zoom_delta` (zoom in/out)
/// - `Ctrl + Wheel`  -> `horiz_delta` (scroll / pan horizontally)
/// - `Shift + Wheel` -> `vert_delta` (scroll / pan vertically)
#[derive(Clone, Copy, Debug, Default)]
pub struct ModifierWheel {
    pub zoom_delta: f32,
    pub horiz_delta: f32,
    pub vert_delta: f32,
}
