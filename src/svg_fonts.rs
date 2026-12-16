// Shared system font selection for SVG text in the reader and Explorer thumbnails.
use std::sync::Arc;

pub fn load() -> Arc<resvg::usvg::fontdb::Database> {
    let mut db = resvg::usvg::fontdb::Database::new();
    db.load_system_fonts();
    // Configure clean generic font families so scientific SVGs (R ggplot2 / Matplotlib / Illustrator)
    // using `sans-serif` / `monospace` match standard publication metrics instead of serif fallback.
    db.set_sans_serif_family("Arial");
    db.set_serif_family("Times New Roman");
    db.set_monospace_family("Consolas");
    Arc::new(db)
}
