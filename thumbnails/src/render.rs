// Render an Explorer-supplied SVG or PDF stream to a bounded premultiplied RGBA
// buffer. No GUI, external SVG references, additional files or network requests.
use crate::pdf_ffi::{PdfBacking, PdfColorMode, PdfiumLib};
use crate::svg_fonts;
use parking_lot::Mutex;
use resvg::{tiny_skia, usvg};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf, ptr, sync::Arc};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};

pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

// Keep the renderer caches warm while Explorer works through a directory. Drop
// them at COM unload, outside DllMain and the Windows loader lock.
static FONTS: Mutex<Option<Arc<usvg::fontdb::Database>>> = Mutex::new(None);
static PDFIUM: Mutex<Option<Arc<PdfiumLib>>> = Mutex::new(None);

pub fn clear_caches() {
    FONTS.lock().take();
    PDFIUM.lock().take();
}

fn library_path() -> Option<PathBuf> {
    // current_exe() is normally dllhost.exe. Resolve the registered module by
    // address and never search the working directory of a document for code.
    let mut module = ptr::null_mut();
    let flags =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    if unsafe { GetModuleHandleExW(flags, library_path as *const u16, &mut module) } == 0 {
        return None;
    }
    let mut buf = vec![0; 32768];
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let dll = PathBuf::from(OsString::from_wide(&buf[..len]));
    Some(dll.with_file_name("pdfium.dll"))
}

fn fit(width: f32, height: f32, side: u32) -> Option<(u32, u32)> {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 && side > 0) {
        return None;
    }
    let side = side.min(1024);
    let dimension = |v: f32| ((v / width.max(height) * side as f32).round() as u32).clamp(1, side);
    Some((dimension(width), dimension(height)))
}

pub fn render(bytes: Vec<u8>, side: u32) -> Option<Bitmap> {
    if bytes.starts_with(b"%PDF-") {
        let mut cached = PDFIUM.lock();
        if cached.is_none() {
            let library = unsafe { libloading::Library::new(library_path()?) }.ok()?;
            *cached = Some(Arc::new(PdfiumLib::from_library(library).ok()?));
        }
        let doc = cached
            .as_ref()?
            .open_backing(PdfBacking::Vec(bytes), 1)
            .ok()?;
        let &(w, h) = doc.page_sizes.first()?;
        let (width, height) = fit(w, h, side)?;
        let rgba = doc
            .render_page_rgba(0, width, height, 0, PdfColorMode::Normal)
            .ok()?;
        return Some(Bitmap {
            width,
            height,
            rgba,
        });
    }

    // SVGs exported by R and Illustrator can contain large embedded images.
    // Limit automatic previews separately from files explicitly opened by users.
    if bytes.len() > 32 * 1024 * 1024 {
        return None;
    }
    let xml = std::str::from_utf8(&bytes).ok()?;
    let mut options = usvg::Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    if xml.contains("<text") || xml.contains(":text") {
        options.fontdb = Arc::clone(FONTS.lock().get_or_insert_with(svg_fonts::load));
    }
    let tree = usvg::Tree::from_str(xml, &options).ok()?;
    let size = tree.size();
    let (width, height) = fit(size.width(), size.height(), side)?;
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    let transform = tiny_skia::Transform::from_scale(
        width as f32 / size.width(),
        height as f32 / size.height(),
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // A fully transparent preview (e.g. only an external <image>) is less useful
    // than letting Explorer fall back to the application's normal file icon.
    if !pixmap.pixels().iter().any(|px| px.alpha() != 0) {
        return None;
    }
    Some(Bitmap {
        width,
        height,
        rgba: pixmap.take(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_keeps_aspect_ratio_and_premultiplied_alpha() {
        let img = render(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 4 2"><rect width="2" height="2" fill="red" opacity="0.5"/></svg>"#.to_vec(), 128).unwrap();
        assert_eq!((img.width, img.height), (128, 64));
        assert!((127..=128).contains(&img.rgba[0]));
        assert_eq!(img.rgba[0], img.rgba[3]);
        assert_eq!(img.rgba[127 * 4 + 3], 0);
        assert_eq!(fit(1.0, 1e6, 8192), Some((1, 1024)));
        assert!(fit(f32::NAN, 1.0, 10).is_none());
    }

    #[test]
    fn malformed_or_external_only_svg_is_not_rendered() {
        assert!(render(b"not an SVG".to_vec(), 128).is_none());
        assert!(render(br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><image href="file:///missing.png" width="40" height="40"/></svg>"#.to_vec(),128).is_none());
    }

    #[test]
    fn first_page_only_matches_the_reader() {
        let bytes = include_bytes!("../../test_assets/paper_bilingual_20p.pdf");
        let library = unsafe {
            libloading::Library::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../third_party/pdfium/bin/pdfium.dll"
            ))
        }
        .unwrap();
        let lib = Arc::new(PdfiumLib::from_library(library).unwrap());
        let first = lib
            .open_backing(PdfBacking::Vec(bytes.to_vec()), 1)
            .unwrap();
        assert_eq!(first.page_count(), 1);
        let (w, h) = first.page_sizes[0];
        let (w, h) = fit(w, h, 256).unwrap();
        let preview = first
            .render_page_rgba(0, w, h, 0, PdfColorMode::Normal)
            .unwrap();
        let full = lib
            .open_backing(PdfBacking::Vec(bytes.to_vec()), usize::MAX)
            .unwrap();
        assert_eq!(full.page_count(), 20);
        assert_eq!(
            preview,
            full.render_page_rgba(0, w, h, 0, PdfColorMode::Normal)
                .unwrap()
        );
        assert_ne!(
            preview,
            full.render_page_rgba(1, w, h, 0, PdfColorMode::Normal)
                .unwrap()
        );
    }
}
