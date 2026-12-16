// Dynamic runtime loader and thin safe wrapper for PDFium (`pdfium.dll`).
// Loads PDF bytes via `FPDF_LoadMemDocument` (backed by mmap) to avoid Windows ANSI path issues,
// renders directly to RGBA8 using `FPDF_REVERSE_BYTE_ORDER`, and maps character bounding boxes
// via `FPDF_PageToDevice` for zoom-invariant text selection across CropBox & page rotations.

use libloading::{Library, Symbol};
use memmap2::Mmap;
use parking_lot::Mutex;
use std::ffi::{c_char, c_double, c_float, c_int, c_uint, c_void};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

type FpdfDocument = *mut c_void;
type FpdfPage = *mut c_void;
type FpdfBitmap = *mut c_void;
type FpdfTextPage = *mut c_void;
type FpdfBookmark = *mut c_void;
type FpdfDest = *mut c_void;
type FpdfAction = *mut c_void;
type FpdfBool = c_int;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfColorMode {
    Normal,
    Sepia,
    DarkInvert,
}

#[derive(Clone, Debug)]
pub struct PdfOutlineItem {
    pub title: String,
    pub page_index: usize,
    pub depth: usize,
}

const FPDF_ANNOT: c_int = 0x01;
const FPDF_REVERSE_BYTE_ORDER: c_int = 0x10;
const FPDF_RENDER_FORCEHALFTONE: c_int = 0x400;
/// Crisp publication-grade rendering flags:
/// - Intentionally omits `FPDF_LCD_TEXT` (ClearType RGB subpixel fringes blur & rainbow-fringe
///   under OpenGL linear filtering, fractional Windows DPI scaling, zooming, and 90°/180°/270° rotation).
/// - Enables `FPDF_RENDER_FORCEHALFTONE` so embedded raster scientific figures stretch smoothly.
const FPDF_CRISP_RENDER_FLAGS: c_int =
    FPDF_ANNOT | FPDF_REVERSE_BYTE_ORDER | FPDF_RENDER_FORCEHALFTONE;
const FPDF_BITMAP_BGRA: c_int = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FsSizeF {
    width: c_float,
    height: c_float,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FsRectF {
    left: c_float,
    top: c_float,
    right: c_float,
    bottom: c_float,
}

type FnInitLibrary = unsafe extern "C" fn();
type FnLoadMemDocument = unsafe extern "C" fn(*const c_void, c_int, *const c_char) -> FpdfDocument;
type FnCloseDocument = unsafe extern "C" fn(FpdfDocument);
type FnGetPageCount = unsafe extern "C" fn(FpdfDocument) -> c_int;
type FnGetPageSizeByIndexF = unsafe extern "C" fn(FpdfDocument, c_int, *mut FsSizeF) -> FpdfBool;
type FnLoadPage = unsafe extern "C" fn(FpdfDocument, c_int) -> FpdfPage;
type FnClosePage = unsafe extern "C" fn(FpdfPage);
type FnBitmapCreateEx =
    unsafe extern "C" fn(c_int, c_int, c_int, *mut c_void, c_int) -> FpdfBitmap;
type FnBitmapFillRect =
    unsafe extern "C" fn(FpdfBitmap, c_int, c_int, c_int, c_int, u32) -> FpdfBool;
type FnBitmapDestroy = unsafe extern "C" fn(FpdfBitmap);
type FnRenderPageBitmap =
    unsafe extern "C" fn(FpdfBitmap, FpdfPage, c_int, c_int, c_int, c_int, c_int, c_int);
type FnPageToDevice = unsafe extern "C" fn(
    FpdfPage,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    c_double,
    c_double,
    *mut c_int,
    *mut c_int,
) -> FpdfBool;
type FnTextLoadPage = unsafe extern "C" fn(FpdfPage) -> FpdfTextPage;
type FnTextClosePage = unsafe extern "C" fn(FpdfTextPage);
type FnTextCountChars = unsafe extern "C" fn(FpdfTextPage) -> c_int;
type FnTextGetUnicode = unsafe extern "C" fn(FpdfTextPage, c_int) -> c_uint;
type FnTextGetCharBox = unsafe extern "C" fn(
    FpdfTextPage,
    c_int,
    *mut c_double,
    *mut c_double,
    *mut c_double,
    *mut c_double,
) -> FpdfBool;
type FnTextGetLooseCharBox = unsafe extern "C" fn(FpdfTextPage, c_int, *mut FsRectF) -> FpdfBool;
type FnTextIsGenerated = unsafe extern "C" fn(FpdfTextPage, c_int) -> c_int;
type FnTextIsHyphen = unsafe extern "C" fn(FpdfTextPage, c_int) -> c_int;
type FnBookmarkGetFirstChild = unsafe extern "C" fn(FpdfDocument, FpdfBookmark) -> FpdfBookmark;
type FnBookmarkGetNextSibling = unsafe extern "C" fn(FpdfDocument, FpdfBookmark) -> FpdfBookmark;
type FnBookmarkGetTitle = unsafe extern "C" fn(FpdfBookmark, *mut c_void, std::ffi::c_ulong) -> std::ffi::c_ulong;
type FnBookmarkGetDest = unsafe extern "C" fn(FpdfDocument, FpdfBookmark) -> FpdfDest;
type FnBookmarkGetAction = unsafe extern "C" fn(FpdfBookmark) -> FpdfAction;
type FnActionGetDest = unsafe extern "C" fn(FpdfDocument, FpdfAction) -> FpdfDest;
type FnDestGetDestPageIndex = unsafe extern "C" fn(FpdfDocument, FpdfDest) -> c_int;

/// Single character extracted from a PDF page with normalized [0..1] visual bounding box
/// matching the rendered bitmap coordinate space.
#[derive(Clone, Copy, Debug)]
pub struct PdfChar {
    pub ch: char,
    /// `[min_x, min_y, max_x, max_y]` in normalized `[0.0..1.0]` rendered-page coordinates.
    pub rect: [f32; 4],
    pub has_box: bool,
    pub is_generated: bool,
    pub is_hyphen: bool,
}

#[derive(Clone, Debug)]
pub struct PdfPageTextLayer {
    pub chars: Vec<PdfChar>,
    /// Pre-grouped visual lines (indices into `chars`) for fast hit-testing and clean highlight merging.
    pub lines: Vec<PdfTextLine>,
}

#[derive(Clone, Debug)]
pub struct PdfTextLine {
    pub char_start: usize,
    pub char_end: usize, // exclusive
    pub min_x: f32,
    pub max_x: f32,
    pub min_y: f32,
    pub max_y: f32,
}

/// Process-wide PDFium shared library singleton and function table.
/// PDFium's C++ internals (FXGE/FreeType/AGG) are not thread-safe and `FPDF_InitLibrary` is
/// process-global; `api_lock` serializes every FFI call cleanly across multi-tab / Split View workers
/// while releasing immediately before Rust-side post-processing.
pub struct PdfiumLib {
    _lib: Library,
    destroy: unsafe extern "C" fn(),
    api_lock: Mutex<()>,
    f_load_mem_doc: FnLoadMemDocument,
    f_close_doc: FnCloseDocument,
    f_get_page_count: FnGetPageCount,
    f_get_page_size_f: FnGetPageSizeByIndexF,
    f_load_page: FnLoadPage,
    f_close_page: FnClosePage,
    f_bitmap_create_ex: FnBitmapCreateEx,
    f_bitmap_fill_rect: FnBitmapFillRect,
    f_bitmap_destroy: FnBitmapDestroy,
    f_render_page_bitmap: FnRenderPageBitmap,
    f_page_to_device: FnPageToDevice,
    f_text_load_page: FnTextLoadPage,
    f_text_close_page: FnTextClosePage,
    f_text_count_chars: FnTextCountChars,
    f_text_get_unicode: FnTextGetUnicode,
    f_text_get_char_box: FnTextGetCharBox,
    f_text_get_loose_char_box: Option<FnTextGetLooseCharBox>,
    f_text_is_generated: Option<FnTextIsGenerated>,
    f_text_is_hyphen: Option<FnTextIsHyphen>,
    f_bm_first_child: Option<FnBookmarkGetFirstChild>,
    f_bm_next_sibling: Option<FnBookmarkGetNextSibling>,
    f_bm_get_title: Option<FnBookmarkGetTitle>,
    f_bm_get_dest: Option<FnBookmarkGetDest>,
    f_bm_get_action: Option<FnBookmarkGetAction>,
    f_action_get_dest: Option<FnActionGetDest>,
    f_dest_get_page_index: Option<FnDestGetDestPageIndex>,
}

// Explorer can unload and later reload its thumbnail DLL in the same process.
// Only the last Arc can run this destructor, after all documents have closed.
impl Drop for PdfiumLib {
    fn drop(&mut self) {
        unsafe { (self.destroy)() };
    }
}

static PDFIUM_SINGLETON: OnceLock<Result<Arc<PdfiumLib>, String>> = OnceLock::new();

fn candidate_dll_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("pdfium.dll"));
            if let Some(parent) = dir.parent() {
                out.push(parent.join("pdfium.dll"));
                out.push(parent.join("third_party/pdfium/bin/pdfium.dll"));
                if let Some(grand) = parent.parent() {
                    out.push(grand.join("third_party/pdfium/bin/pdfium.dll"));
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd.join("pdfium.dll"));
        out.push(cwd.join("third_party/pdfium/bin/pdfium.dll"));
    }
    out.push(PathBuf::from("pdfium.dll"));
    out
}

impl PdfiumLib {
    /// Return the process-wide initialized PDFium library singleton.
    pub fn global() -> Result<Arc<Self>, String> {
        PDFIUM_SINGLETON
            .get_or_init(|| Self::load_once().map(Arc::new))
            .clone()
    }

    fn load_once() -> Result<Self, String> {
        let mut last_err = String::from("未找到 pdfium.dll");
        let mut loaded: Option<Library> = None;

        for candidate in candidate_dll_paths() {
            if candidate != Path::new("pdfium.dll") && !candidate.exists() {
                continue;
            }
            match unsafe { Library::new(&candidate) } {
                Ok(lib) => {
                    loaded = Some(lib);
                    break;
                }
                Err(e) => {
                    last_err = format!("加载 {} 失败: {}", candidate.display(), e);
                }
            }
        }

        Self::from_library(loaded.ok_or(last_err)?)
    }

    // The shell host must load PDFium from the registered DLL's directory only.
    pub(crate) fn from_library(lib: Library) -> Result<Self, String> {
        unsafe {
            let load_sym = |name: &[u8]| -> Result<*const c_void, String> {
                let sym: Symbol<*const c_void> = lib
                    .get(name)
                    .map_err(|e| format!("PDFium 缺少导出符号 {:?}: {}", String::from_utf8_lossy(name), e))?;
                Ok(*sym)
            };

            let f_init: FnInitLibrary = std::mem::transmute(load_sym(b"FPDF_InitLibrary\0")?);
            let f_load_mem_doc: FnLoadMemDocument =
                std::mem::transmute(load_sym(b"FPDF_LoadMemDocument\0")?);
            let f_close_doc: FnCloseDocument =
                std::mem::transmute(load_sym(b"FPDF_CloseDocument\0")?);
            let f_get_page_count: FnGetPageCount =
                std::mem::transmute(load_sym(b"FPDF_GetPageCount\0")?);
            let f_get_page_size_f: FnGetPageSizeByIndexF =
                std::mem::transmute(load_sym(b"FPDF_GetPageSizeByIndexF\0")?);
            let f_load_page: FnLoadPage = std::mem::transmute(load_sym(b"FPDF_LoadPage\0")?);
            let f_close_page: FnClosePage = std::mem::transmute(load_sym(b"FPDF_ClosePage\0")?);
            let f_bitmap_create_ex: FnBitmapCreateEx =
                std::mem::transmute(load_sym(b"FPDFBitmap_CreateEx\0")?);
            let f_bitmap_fill_rect: FnBitmapFillRect =
                std::mem::transmute(load_sym(b"FPDFBitmap_FillRect\0")?);
            let f_bitmap_destroy: FnBitmapDestroy =
                std::mem::transmute(load_sym(b"FPDFBitmap_Destroy\0")?);
            let f_render_page_bitmap: FnRenderPageBitmap =
                std::mem::transmute(load_sym(b"FPDF_RenderPageBitmap\0")?);
            let f_page_to_device: FnPageToDevice =
                std::mem::transmute(load_sym(b"FPDF_PageToDevice\0")?);
            let f_text_load_page: FnTextLoadPage =
                std::mem::transmute(load_sym(b"FPDFText_LoadPage\0")?);
            let f_text_close_page: FnTextClosePage =
                std::mem::transmute(load_sym(b"FPDFText_ClosePage\0")?);
            let f_text_count_chars: FnTextCountChars =
                std::mem::transmute(load_sym(b"FPDFText_CountChars\0")?);
            let f_text_get_unicode: FnTextGetUnicode =
                std::mem::transmute(load_sym(b"FPDFText_GetUnicode\0")?);
            let f_text_get_char_box: FnTextGetCharBox =
                std::mem::transmute(load_sym(b"FPDFText_GetCharBox\0")?);

            let f_text_get_loose_char_box = lib
                .get::<FnTextGetLooseCharBox>(b"FPDFText_GetLooseCharBox\0")
                .ok()
                .map(|s| *s);
            let f_text_is_generated = lib
                .get::<FnTextIsGenerated>(b"FPDFText_IsGenerated\0")
                .ok()
                .map(|s| *s);
            let f_text_is_hyphen = lib
                .get::<FnTextIsHyphen>(b"FPDFText_IsHyphen\0")
                .ok()
                .map(|s| *s);
            let f_bm_first_child = lib
                .get::<FnBookmarkGetFirstChild>(b"FPDFBookmark_GetFirstChild\0")
                .ok()
                .map(|s| *s);
            let f_bm_next_sibling = lib
                .get::<FnBookmarkGetNextSibling>(b"FPDFBookmark_GetNextSibling\0")
                .ok()
                .map(|s| *s);
            let f_bm_get_title = lib
                .get::<FnBookmarkGetTitle>(b"FPDFBookmark_GetTitle\0")
                .ok()
                .map(|s| *s);
            let f_bm_get_dest = lib
                .get::<FnBookmarkGetDest>(b"FPDFBookmark_GetDest\0")
                .ok()
                .map(|s| *s);
            let f_bm_get_action = lib
                .get::<FnBookmarkGetAction>(b"FPDFBookmark_GetAction\0")
                .ok()
                .map(|s| *s);
            let f_action_get_dest = lib
                .get::<FnActionGetDest>(b"FPDFAction_GetDest\0")
                .ok()
                .map(|s| *s);
            let f_dest_get_page_index = lib
                .get::<FnDestGetDestPageIndex>(b"FPDFDest_GetDestPageIndex\0")
                .ok()
                .map(|s| *s);

            let destroy = *lib
                .get::<unsafe extern "C" fn()>(b"FPDF_DestroyLibrary\0")
                .map_err(|e| format!("PDFium 缺少 FPDF_DestroyLibrary: {e}"))?;
            f_init();

            Ok(Self {
                _lib: lib,
                destroy,
                api_lock: Mutex::new(()),
                f_load_mem_doc,
                f_close_doc,
                f_get_page_count,
                f_get_page_size_f,
                f_load_page,
                f_close_page,
                f_bitmap_create_ex,
                f_bitmap_fill_rect,
                f_bitmap_destroy,
                f_render_page_bitmap,
                f_page_to_device,
                f_text_load_page,
                f_text_close_page,
                f_text_count_chars,
                f_text_get_unicode,
                f_text_get_char_box,
                f_text_get_loose_char_box,
                f_text_is_generated,
                f_text_is_hyphen,
                f_bm_first_child,
                f_bm_next_sibling,
                f_bm_get_title,
                f_bm_get_dest,
                f_bm_get_action,
                f_action_get_dest,
                f_dest_get_page_index,
            })
        }
    }

    pub fn open_document(self: &Arc<Self>, path: &Path) -> Result<PdfDocument, String> {
        let file = File::open(path).map_err(|e| format!("无法打开 PDF 文件: {}", e))?;
        let meta = file.metadata().map_err(|e| format!("读取文件信息失败: {}", e))?;
        if meta.len() == 0 {
            return Err("PDF 文件为空".to_string());
        }
        if meta.len() > i32::MAX as u64 {
            return Err("PDF 文件超过 2GB，暂不支持内存映射加载".to_string());
        }

        let backing = match unsafe { Mmap::map(&file) } {
            Ok(mmap) => PdfBacking::Mmap(mmap),
            Err(_) => {
                let bytes = std::fs::read(path).map_err(|e| format!("读取 PDF 失败: {}", e))?;
                PdfBacking::Vec(bytes)
            }
        };

        self.open_backing(backing, usize::MAX)
    }

    // Explorer supplies a stream, not a file path. A thumbnail only needs the
    // first page, so do not enumerate the rest of a potentially large document.
    pub(crate) fn open_backing(
        self: &Arc<Self>,
        backing: PdfBacking,
        page_limit: usize,
    ) -> Result<PdfDocument, String> {
        let slice = backing.as_slice();
        if slice.is_empty() || slice.len() > i32::MAX as usize {
            return Err("无效的 PDF 文件长度".into());
        }
        let (doc, page_sizes) = {
            let _guard = self.api_lock.lock();
            let doc = unsafe {
                (self.f_load_mem_doc)(
                    slice.as_ptr() as *const c_void,
                    slice.len() as c_int,
                    std::ptr::null(),
                )
            };
            if doc.is_null() {
                return Err("PDFium 无法解析该 PDF（可能已损坏或受密码保护）".to_string());
            }

            let page_count = (unsafe { (self.f_get_page_count)(doc) }.max(0) as usize).min(page_limit);
            let mut page_sizes = Vec::with_capacity(page_count);
            for i in 0..page_count {
                let mut sz = FsSizeF::default();
                let ok = unsafe { (self.f_get_page_size_f)(doc, i as c_int, &mut sz) };
                if ok != 0 && sz.width > 1.0 && sz.height > 1.0 {
                    page_sizes.push((sz.width, sz.height));
                } else {
                    // Default A4 size in PDF points if metadata is missing.
                    page_sizes.push((595.0, 842.0));
                }
            }
            (doc, page_sizes)
        };

        Ok(PdfDocument {
            lib: Arc::clone(self),
            handle: doc,
            _backing: backing,
            page_sizes,
        })
    }
}

pub(crate) enum PdfBacking {
    Mmap(Mmap),
    Vec(Vec<u8>),
}

impl PdfBacking {
    fn as_slice(&self) -> &[u8] {
        match self {
            PdfBacking::Mmap(m) => m.as_ref(),
            PdfBacking::Vec(v) => v.as_slice(),
        }
    }
}

pub struct PdfDocument {
    lib: Arc<PdfiumLib>,
    handle: FpdfDocument,
    // Keep backing buffer alive until AFTER FPDF_CloseDocument runs in Drop.
    _backing: PdfBacking,
    pub page_sizes: Vec<(f32, f32)>,
}

impl Drop for PdfDocument {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            let _guard = self.lib.api_lock.lock();
            unsafe { (self.lib.f_close_doc)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

impl PdfDocument {
    pub fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    /// Render a single full page directly into an RGBA8 buffer (`width * height * 4` bytes).
    /// `rotate` follows PDFium convention: 0 = 0°, 1 = 90° CW, 2 = 180°, 3 = 270° CW.
    pub fn render_page_rgba(
        &self,
        page_index: usize,
        width: u32,
        height: u32,
        rotate: u8,
        color_mode: PdfColorMode,
    ) -> Result<Vec<u8>, String> {
        self.render_page_crop_rgba(page_index, [0.0, 0.0, 1.0, 1.0], width, height, rotate, color_mode)
    }

    /// Render an arbitrary normalized sub-rectangle `crop_norm = [u0, v0, u1, v1]` (in visually
    /// rotated `[0..1]` page space) directly from PDF vector curves & fonts into `pixel_w × pixel_h`.
    /// Enables true vector-crisp "infinite" zoom (up to 10,000%+) with bounded memory (<16 MiB).
    pub fn render_page_crop_rgba(
        &self,
        page_index: usize,
        crop_norm: [f32; 4],
        pixel_w: u32,
        pixel_h: u32,
        rotate: u8,
        color_mode: PdfColorMode,
    ) -> Result<Vec<u8>, String> {
        if page_index >= self.page_sizes.len() {
            return Err("页码越界".to_string());
        }
        let w = pixel_w.clamp(1, 8192) as c_int;
        let h = pixel_h.clamp(1, 8192) as c_int;
        let rot = (rotate % 4) as c_int;

        let u0 = (crop_norm[0] as f64).clamp(0.0, 0.999_999);
        let v0 = (crop_norm[1] as f64).clamp(0.0, 0.999_999);
        let u1 = (crop_norm[2] as f64).clamp(u0 + 1e-6, 1.0);
        let v1 = (crop_norm[3] as f64).clamp(v0 + 1e-6, 1.0);
        let span_u = (u1 - u0).max(1e-6);
        let span_v = (v1 - v0).max(1e-6);

        // Compute virtual full-page device dimensions & negative top-left offset in bitmap space.
        // Capped well below i32::MAX (1e9 px ≈ >1,000,000% zoom on A4) to prevent overflow.
        let full_w = ((w as f64) / span_u).round().clamp(w as f64, 1_000_000_000.0);
        let full_h = ((h as f64) / span_v).round().clamp(h as f64, 1_000_000_000.0);
        let start_x = -(u0 * full_w).round() as c_int;
        let start_y = -(v0 * full_h).round() as c_int;
        let size_x = full_w as c_int;
        let size_y = full_h as c_int;

        let mut rgba = vec![255u8; (w as usize) * (h as usize) * 4];
        let stride = w * 4;

        {
            let _guard = self.lib.api_lock.lock();
            let page = unsafe { (self.lib.f_load_page)(self.handle, page_index as c_int) };
            if page.is_null() {
                return Err(format!("加载第 {} 页失败", page_index + 1));
            }
            let bitmap = unsafe {
                (self.lib.f_bitmap_create_ex)(
                    w,
                    h,
                    FPDF_BITMAP_BGRA,
                    rgba.as_mut_ptr() as *mut c_void,
                    stride,
                )
            };
            if bitmap.is_null() {
                unsafe { (self.lib.f_close_page)(page) };
                return Err("创建 PDF 位图失败".to_string());
            }

            unsafe {
                // White paper background (0xFFFFFFFF ARGB).
                (self.lib.f_bitmap_fill_rect)(bitmap, 0, 0, w, h, 0xFFFF_FFFF);
                (self.lib.f_render_page_bitmap)(
                    bitmap,
                    page,
                    start_x,
                    start_y,
                    size_x,
                    size_y,
                    rot,
                    FPDF_CRISP_RENDER_FLAGS,
                );
                (self.lib.f_bitmap_destroy)(bitmap);
                (self.lib.f_close_page)(page);
            }
        }

        apply_pdf_color_mode(&mut rgba, color_mode);
        Ok(rgba)
    }

    /// Extract all Unicode characters and their normalized [0..1] visual bounding boxes
    /// using `FPDF_PageToDevice` with the exact same `rotate` parameter as `render_page_rgba`.
    pub fn extract_page_text(&self, page_index: usize, rotate: u8) -> Result<PdfPageTextLayer, String> {
        if page_index >= self.page_sizes.len() {
            return Err("页码越界".to_string());
        }
        let rot = (rotate % 4) as c_int;
        let (raw_w, raw_h) = self.page_sizes[page_index];
        let (pw, ph) = if rot % 2 == 1 {
            (raw_h, raw_w)
        } else {
            (raw_w, raw_h)
        };
        // Virtual high-precision device space (100 sub-units per PDF point -> 0.01pt accuracy).
        let dev_w = ((pw * 100.0).round() as c_int).clamp(1000, 1_000_000);
        let dev_h = ((ph * 100.0).round() as c_int).clamp(1000, 1_000_000);
        let inv_w = 1.0 / (dev_w as f32);
        let inv_h = 1.0 / (dev_h as f32);

        let chars = {
            let _guard = self.lib.api_lock.lock();
            let page = unsafe { (self.lib.f_load_page)(self.handle, page_index as c_int) };
            if page.is_null() {
                return Err(format!("加载第 {} 页失败", page_index + 1));
            }

            let text_page = unsafe { (self.lib.f_text_load_page)(page) };
            if text_page.is_null() {
                unsafe { (self.lib.f_close_page)(page) };
                return Ok(PdfPageTextLayer {
                    chars: Vec::new(),
                    lines: Vec::new(),
                });
            }

            let count = unsafe { (self.lib.f_text_count_chars)(text_page) }.max(0) as usize;
            let mut chars = Vec::with_capacity(count);

            for i in 0..count {
                let idx = i as c_int;
                let code = unsafe { (self.lib.f_text_get_unicode)(text_page, idx) };
                let ch = char::from_u32(code).unwrap_or('\0');
                let is_generated = self
                    .lib
                    .f_text_is_generated
                    .map(|f| unsafe { f(text_page, idx) == 1 })
                    .unwrap_or(false);
                let is_hyphen = self
                    .lib
                    .f_text_is_hyphen
                    .map(|f| unsafe { f(text_page, idx) == 1 })
                    .unwrap_or(false);

                let mut box_pdf: Option<(f64, f64, f64, f64)> = None;
                if let Some(f_loose) = self.lib.f_text_get_loose_char_box {
                    let mut r = FsRectF::default();
                    if unsafe { f_loose(text_page, idx, &mut r) } != 0
                        && (r.right - r.left).abs() > 0.05
                        && (r.top - r.bottom).abs() > 0.05
                    {
                        box_pdf = Some((r.left as f64, r.bottom as f64, r.right as f64, r.top as f64));
                    }
                }
                if box_pdf.is_none() {
                    let (mut l, mut r, mut b, mut t) = (0.0, 0.0, 0.0, 0.0);
                    if unsafe { (self.lib.f_text_get_char_box)(text_page, idx, &mut l, &mut r, &mut b, &mut t) } != 0
                        && (r - l).abs() > 0.05
                        && (t - b).abs() > 0.05
                    {
                        box_pdf = Some((l, b, r, t));
                    }
                }

                let (rect, has_box) = if let Some((l, b, r, t)) = box_pdf {
                    let (mut dx1, mut dy1) = (0, 0);
                    let (mut dx2, mut dy2) = (0, 0);
                    let ok1 = unsafe {
                        (self.lib.f_page_to_device)(page, 0, 0, dev_w, dev_h, rot, l, t, &mut dx1, &mut dy1)
                    };
                    let ok2 = unsafe {
                        (self.lib.f_page_to_device)(page, 0, 0, dev_w, dev_h, rot, r, b, &mut dx2, &mut dy2)
                    };
                    if ok1 != 0 && ok2 != 0 {
                        let x0 = (dx1.min(dx2) as f32 * inv_w).clamp(0.0, 1.0);
                        let x1 = (dx1.max(dx2) as f32 * inv_w).clamp(0.0, 1.0);
                        let y0 = (dy1.min(dy2) as f32 * inv_h).clamp(0.0, 1.0);
                        let y1 = (dy1.max(dy2) as f32 * inv_h).clamp(0.0, 1.0);
                        if (x1 - x0) > 1e-5 && (y1 - y0) > 1e-5 {
                            ([x0, y0, x1, y1], true)
                        } else {
                            ([0.0; 4], false)
                        }
                    } else {
                        ([0.0; 4], false)
                    }
                } else {
                    ([0.0; 4], false)
                };

                chars.push(PdfChar {
                    ch,
                    rect,
                    has_box,
                    is_generated,
                    is_hyphen,
                });
            }

            unsafe {
                (self.lib.f_text_close_page)(text_page);
                (self.lib.f_close_page)(page);
            }
            chars
        };

        let lines = group_chars_into_lines(&chars);
        Ok(PdfPageTextLayer { chars, lines })
    }

    /// Extract the PDF document's bookmark / table-of-contents outline tree safely.
    pub fn extract_outline(&self) -> Vec<PdfOutlineItem> {
        let (
            Some(f_first),
            Some(f_next),
            Some(f_title),
            Some(f_dest),
            Some(f_action),
            Some(f_act_dest),
            Some(f_page_idx),
        ) = (
            self.lib.f_bm_first_child,
            self.lib.f_bm_next_sibling,
            self.lib.f_bm_get_title,
            self.lib.f_bm_get_dest,
            self.lib.f_bm_get_action,
            self.lib.f_action_get_dest,
            self.lib.f_dest_get_page_index,
        )
        else {
            return Vec::new();
        };

        let mut items = Vec::new();
        let mut visited = std::collections::HashSet::<usize>::new();

        #[allow(clippy::too_many_arguments)]
        fn walk(
            doc: FpdfDocument,
            parent: FpdfBookmark,
            depth: usize,
            page_count: usize,
            visited: &mut std::collections::HashSet<usize>,
            out: &mut Vec<PdfOutlineItem>,
            f_first: FnBookmarkGetFirstChild,
            f_next: FnBookmarkGetNextSibling,
            f_title: FnBookmarkGetTitle,
            f_dest: FnBookmarkGetDest,
            f_action: FnBookmarkGetAction,
            f_act_dest: FnActionGetDest,
            f_page_idx: FnDestGetDestPageIndex,
        ) {
            if depth > 6 || out.len() >= 1500 {
                return;
            }
            let mut cur = unsafe { f_first(doc, parent) };
            while !cur.is_null() && out.len() < 1500 {
                if !visited.insert(cur as usize) {
                    break;
                }
                let bytes_len = unsafe { f_title(cur, std::ptr::null_mut(), 0) } as usize;
                let title = if bytes_len >= 2 && bytes_len <= 4096 {
                    let mut u16_buf = vec![0u16; bytes_len / 2];
                    unsafe { f_title(cur, u16_buf.as_mut_ptr() as *mut c_void, bytes_len as _) };
                    while u16_buf.last() == Some(&0) {
                        u16_buf.pop();
                    }
                    String::from_utf16_lossy(&u16_buf).trim().to_owned()
                } else {
                    String::new()
                };

                let mut dest = unsafe { f_dest(doc, cur) };
                if dest.is_null() {
                    let act = unsafe { f_action(cur) };
                    if !act.is_null() {
                        dest = unsafe { f_act_dest(doc, act) };
                    }
                }
                let page_idx = if !dest.is_null() {
                    let pi = unsafe { f_page_idx(doc, dest) };
                    if pi >= 0 && (pi as usize) < page_count {
                        Some(pi as usize)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if !title.is_empty() {
                    if let Some(p) = page_idx {
                        out.push(PdfOutlineItem {
                            title,
                            page_index: p,
                            depth,
                        });
                    }
                }

                walk(
                    doc,
                    cur,
                    depth + 1,
                    page_count,
                    visited,
                    out,
                    f_first,
                    f_next,
                    f_title,
                    f_dest,
                    f_action,
                    f_act_dest,
                    f_page_idx,
                );
                cur = unsafe { f_next(doc, cur) };
            }
        }

        let _guard = self.lib.api_lock.lock();
        walk(
            self.handle,
            std::ptr::null_mut(),
            0,
            self.page_sizes.len(),
            &mut visited,
            &mut items,
            f_first,
            f_next,
            f_title,
            f_dest,
            f_action,
            f_act_dest,
            f_page_idx,
        );
        items
    }

    /// Fast plain-text extraction for background full-document search (avoids PageToDevice calls).
    /// Returns a `Vec<char>` aligned 1-to-1 with `FPDFText_CountChars` indices in `extract_page_text`.
    pub fn extract_page_plain_chars(&self, page_index: usize) -> Result<Vec<char>, String> {
        if page_index >= self.page_sizes.len() {
            return Err("页码越界".to_string());
        }
        let _guard = self.lib.api_lock.lock();
        let page = unsafe { (self.lib.f_load_page)(self.handle, page_index as c_int) };
        if page.is_null() {
            return Ok(Vec::new());
        }
        let text_page = unsafe { (self.lib.f_text_load_page)(page) };
        if text_page.is_null() {
            unsafe { (self.lib.f_close_page)(page) };
            return Ok(Vec::new());
        }
        let count = unsafe { (self.lib.f_text_count_chars)(text_page) }.max(0) as usize;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let code = unsafe { (self.lib.f_text_get_unicode)(text_page, i as c_int) };
            out.push(char::from_u32(code).unwrap_or('\0'));
        }
        unsafe {
            (self.lib.f_text_close_page)(text_page);
            (self.lib.f_close_page)(page);
        }
        Ok(out)
    }
}

fn apply_pdf_color_mode(rgba: &mut [u8], color_mode: PdfColorMode) {
    match color_mode {
        PdfColorMode::Normal => {}
        PdfColorMode::Sepia => {
            // Warm eye-care paper tint (#F6EFE0) via fast integer multiply.
            for px in rgba.chunks_exact_mut(4) {
                px[0] = ((px[0] as u32 * 246) / 255) as u8;
                px[1] = ((px[1] as u32 * 239) / 255) as u8;
                px[2] = ((px[2] as u32 * 224) / 255) as u8;
            }
        }
        PdfColorMode::DarkInvert => {
            // Comfortable night reading: map white paper -> charcoal (#1C2028) & dark ink -> soft light (#E2E7F0).
            for px in rgba.chunks_exact_mut(4) {
                let r = 255 - px[0];
                let g = 255 - px[1];
                let b = 255 - px[2];
                px[0] = (28 + (r as u32 * 198) / 255).min(255) as u8;
                px[1] = (32 + (g as u32 * 199) / 255).min(255) as u8;
                px[2] = (40 + (b as u32 * 200) / 255).min(255) as u8;
            }
        }
    }
}

/// Group sequential characters with valid bounding boxes into visual lines for smooth
/// line-level hit testing and gap-free highlight rectangles.
fn group_chars_into_lines(chars: &[PdfChar]) -> Vec<PdfTextLine> {
    let mut lines: Vec<PdfTextLine> = Vec::new();
    let mut cur: Option<PdfTextLine> = None;

    for (idx, c) in chars.iter().enumerate() {
        if c.ch == '\n' || c.ch == '\r' {
            if let Some(line) = cur.take() {
                lines.push(line);
            }
            continue;
        }
        if !c.has_box {
            // Extend current line range to include spaces that lack glyph boxes.
            if let Some(ref mut line) = cur {
                line.char_end = idx + 1;
            }
            continue;
        }
        let [x0, y0, x1, y1] = c.rect;
        let h = (y1 - y0).max(0.004);

        let same_line = if let Some(ref line) = cur {
            let line_h = (line.max_y - line.min_y).max(0.004);
            let overlap_y = line.max_y.min(y1) - line.min_y.max(y0);
            let cy_diff = (((y0 + y1) - (line.min_y + line.max_y)) * 0.5).abs();
            // Same visual line if vertically overlapping (or close centers) and not jumping far backwards.
            let vertically_aligned = overlap_y > 0.25 * h.min(line_h) || cy_diff < 0.6 * h.max(line_h);
            let not_new_column = x0 + 0.02 >= line.min_x && (x0 - line.max_x) < 0.35;
            vertically_aligned && not_new_column
        } else {
            false
        };

        if same_line {
            if let Some(ref mut line) = cur {
                line.char_end = idx + 1;
                line.min_x = line.min_x.min(x0);
                line.max_x = line.max_x.max(x1);
                line.min_y = line.min_y.min(y0);
                line.max_y = line.max_y.max(y1);
            }
        } else {
            if let Some(line) = cur.take() {
                lines.push(line);
            }
            cur = Some(PdfTextLine {
                char_start: idx,
                char_end: idx + 1,
                min_x: x0,
                max_x: x1,
                min_y: y0,
                max_y: y1,
            });
        }
    }

    if let Some(line) = cur {
        lines.push(line);
    }
    lines
}
