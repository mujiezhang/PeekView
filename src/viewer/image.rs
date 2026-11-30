// High-performance Image, Animated GIF, and Vector-Crisp SVG viewer.
// Features:
// - PNG, JPEG (SIMD zune-jpeg fast path), WebP, animated GIF (full disposal compositing), BMP, TIFF, SVG
// - Automatic 2048x2048 GPU tiling for oversized scientific figures (>4096px)
// - Viewport-cropped crisp vector re-rasterization for zoomed SVGs (stays razor-sharp at 1600%+)
// - Natural-sorted sibling navigation with generation-ID cancellation (zero stale-image flash-back)
// - Spiral neighbor prefetch (+1, -1, +2) with bounded LRU memory cache
// - Cursor-anchored smooth 120 FPS wheel zoom and 1:1 drag pan

use crate::file_kind::{format_bytes, is_gif_path, is_svg_path, list_sibling_images};
use crate::theme::AppTheme;
use crate::viewer::ModifierWheel;
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Color32, ColorImage, Context, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke,
    TextureHandle, TextureOptions, Ui, Vec2,
};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const TILE_SIZE: u32 = 2048;
const SINGLE_TEX_LIMIT: u32 = 4096;
const MAX_CACHE_BYTES: usize = 192 * 1024 * 1024; // 192 MiB LRU decoded-image cache
const SVG_BASE_MAX_SIDE: u32 = 2048;
const SVG_PATCH_MAX_SIDE: u32 = 3200;
const MAX_RASTER_ZOOM: f32 = 100.0;
const MAX_SVG_ZOOM: f32 = 500.0;

#[inline]
fn crisp_mipmap_tex_options() -> TextureOptions {
    TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))
}

#[inline]
fn snap_rect_to_pixels(r: Rect, ppp: f32) -> Rect {
    let p = ppp.max(0.5);
    Rect::from_min_max(
        Pos2::new((r.min.x * p).round() / p, (r.min.y * p).round() / p),
        Pos2::new((r.max.x * p).round() / p, (r.max.y * p).round() / p),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitMode {
    FitWindow,
    ActualSize,
    Custom,
}

#[derive(Clone, Debug)]
struct DecodedFrame {
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
    delay: Duration,
}

#[derive(Clone)]
enum DecodedPayload {
    Static {
        width: u32,
        height: u32,
        rgba: Arc<Vec<u8>>,
        format_label: &'static str,
    },
    AnimatedGif {
        width: u32,
        height: u32,
        frames: Arc<Vec<DecodedFrame>>,
    },
    Svg {
        width: f32,
        height: f32,
        tree: Arc<resvg::usvg::Tree>,
        base_w: u32,
        base_h: u32,
        base_rgba: Arc<Vec<u8>>,
    },
}

#[derive(Clone)]
struct DecodedImage {
    path: PathBuf,
    file_size: u64,
    payload: DecodedPayload,
}

impl DecodedImage {
    fn approx_bytes(&self) -> usize {
        match &self.payload {
            DecodedPayload::Static { rgba, .. } => rgba.len(),
            DecodedPayload::AnimatedGif { frames, .. } => {
                frames.iter().map(|f| f.rgba.len()).sum()
            }
            DecodedPayload::Svg { base_rgba, .. } => base_rgba.len() + 256 * 1024,
        }
    }

    fn dimensions(&self) -> (f32, f32) {
        match &self.payload {
            DecodedPayload::Static { width, height, .. } => (*width as f32, *height as f32),
            DecodedPayload::AnimatedGif { width, height, .. } => (*width as f32, *height as f32),
            DecodedPayload::Svg { width, height, .. } => (*width, *height),
        }
    }

    fn format_label(&self) -> &'static str {
        match &self.payload {
            DecodedPayload::Static { format_label, .. } => format_label,
            DecodedPayload::AnimatedGif { .. } => "GIF",
            DecodedPayload::Svg { .. } => "SVG",
        }
    }
}

enum DecodeJob {
    LoadPrimary {
        gen_id: u64,
        path: PathBuf,
    },
    Prefetch {
        gen_id: u64,
        path: PathBuf,
    },
    RenderSvgPatch {
        gen_id: u64,
        patch_id: u64,
        tree: Arc<resvg::usvg::Tree>,
        /// Visible crop rectangle in normalized rotated-display `[0..1]` space: `[u0, v0, u1, v1]`.
        norm_crop: [f32; 4],
        rotation_quarters: u8,
        pixel_w: u32,
        pixel_h: u32,
    },
}

enum DecodeEvent {
    PrimaryReady {
        gen_id: u64,
        image: DecodedImage,
    },
    PrimaryError {
        gen_id: u64,
        error: String,
    },
    PrefetchReady {
        image: DecodedImage,
    },
    SvgPatchReady {
        gen_id: u64,
        patch_id: u64,
        norm_crop: [f32; 4],
        rotation_quarters: u8,
        pixel_w: u32,
        pixel_h: u32,
        rgba: Vec<u8>,
    },
}

struct ImageTile {
    /// Tile position in full image pixel space.
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    tex: TextureHandle,
}

struct ActiveSvgPatch {
    /// Normalized `[u0, v0, u1, v1]` inside the rotated display `img_rect`.
    norm_crop: [f32; 4],
    rotation_quarters: u8,
    pixel_w: u32,
    pixel_h: u32,
    tex: TextureHandle,
}

#[derive(Clone, Copy, Debug)]
struct RequestedSvgPatch {
    norm_crop: [f32; 4],
    rotation_quarters: u8,
    pixel_w: u32,
    pixel_h: u32,
}

/// Shared lazy-initialized system font database for SVG text rendering (never loaded unless an SVG is opened).
fn svg_fontdb() -> &'static Arc<resvg::usvg::fontdb::Database> {
    static DB: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        // Configure clean generic font families so scientific SVGs (R ggplot2 / Matplotlib / Illustrator)
        // using `sans-serif` / `monospace` match standard publication metrics instead of serif fallback.
        db.set_sans_serif_family("Arial");
        db.set_serif_family("Times New Roman");
        db.set_monospace_family("Consolas");
        Arc::new(db)
    })
}

/// Public helper also reused by Markdown viewer to decode local PNG/JPEG/WebP/GIF/BMP/TIFF/SVG images.
pub fn decode_static_rgba_for_embed(path: &Path, max_svg_side: u32) -> Result<(u32, u32, Vec<u8>), String> {
    if is_svg_path(path) {
        let bytes = std::fs::read(path).map_err(|e| format!("读取 SVG 失败: {}", e))?;
        let mut opt = resvg::usvg::Options::default();
        opt.fontdb = Arc::clone(svg_fontdb());
        opt.resources_dir = path.parent().map(|p| p.to_path_buf());
        let tree = resvg::usvg::Tree::from_data(&bytes, &opt)
            .map_err(|e| format!("解析 SVG 失败: {}", e))?;
        let sz = tree.size();
        let sw = sz.width().max(1.0);
        let sh = sz.height().max(1.0);
        let scale = (max_svg_side as f32 / sw.max(sh)).clamp(0.1, 8.0);
        let pw = ((sw * scale).round() as u32).clamp(1, max_svg_side);
        let ph = ((sh * scale).round() as u32).clamp(1, max_svg_side);
        let rgba = render_svg_norm_crop(&tree, [0.0, 0.0, 1.0, 1.0], 0, pw, ph)?;
        return Ok((pw, ph, rgba));
    }

    let decoded = decode_image_file(path, None)?;
    match decoded.payload {
        DecodedPayload::Static { width, height, rgba, .. } => {
            Ok((width, height, (*rgba).clone()))
        }
        DecodedPayload::AnimatedGif { width, height, frames } => {
            if let Some(first) = frames.first() {
                Ok((width, height, (*first.rgba).clone()))
            } else {
                Err("GIF 无有效帧".to_string())
            }
        }
        DecodedPayload::Svg { base_w, base_h, base_rgba, .. } => {
            Ok((base_w, base_h, (*base_rgba).clone()))
        }
    }
}

/// Rasterize an arbitrary normalized sub-rectangle `norm_crop = [u0, v0, u1, v1]` of an SVG
/// directly from its vector tree at any rotation (`0/90/180/270°` CW) into exact screen-aligned
/// physical pixels (`pixel_w × pixel_h`). Stays 100% vector-crisp up to 50,000%+ zoom.
fn render_svg_norm_crop(
    tree: &resvg::usvg::Tree,
    norm_crop: [f32; 4],
    rotation_quarters: u8,
    pixel_w: u32,
    pixel_h: u32,
) -> Result<Vec<u8>, String> {
    let pw = pixel_w.clamp(1, 4096);
    let ph = pixel_h.clamp(1, 4096);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)
        .ok_or_else(|| "创建 SVG 光栅画布失败".to_string())?;

    let sz = tree.size();
    let sw = sz.width().max(1e-3);
    let sh = sz.height().max(1e-3);

    let u0 = norm_crop[0].clamp(0.0, 0.999_999);
    let v0 = norm_crop[1].clamp(0.0, 0.999_999);
    let u1 = norm_crop[2].clamp(u0 + 1e-6, 1.0);
    let v1 = norm_crop[3].clamp(v0 + 1e-6, 1.0);
    let du = (u1 - u0).max(1e-6);
    let dv = (v1 - v0).max(1e-6);

    let full_rw = pw as f32 / du;
    let full_rh = ph as f32 / dv;
    let ox = -u0 * full_rw;
    let oy = -v0 * full_rh;

    let transform = match rotation_quarters % 4 {
        0 => resvg::tiny_skia::Transform::from_row(
            full_rw / sw,
            0.0,
            0.0,
            full_rh / sh,
            ox,
            oy,
        ),
        1 => resvg::tiny_skia::Transform::from_row(
            0.0,
            full_rh / sw,
            -full_rw / sh,
            0.0,
            full_rw + ox,
            oy,
        ),
        2 => resvg::tiny_skia::Transform::from_row(
            -full_rw / sw,
            0.0,
            0.0,
            -full_rh / sh,
            full_rw + ox,
            full_rh + oy,
        ),
        _ => resvg::tiny_skia::Transform::from_row(
            0.0,
            -full_rh / sw,
            full_rw / sh,
            0.0,
            ox,
            full_rh + oy,
        ),
    };

    resvg::render(tree, transform, &mut pixmap.as_mut());

    // Convert premultiplied RGBA from tiny-skia to straight RGBA for egui.
    let mut out = pixmap.take();
    for px in out.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    Ok(out)
}

/// Evaluate whether an existing cached SVG viewport patch still covers `vis_norm` at matching
/// rotation and effective pixel density (physical pixels per normalized image width/height).
/// Returns `(covers_visible_rect, needs_rerender)`.
fn evaluate_svg_patch_state(
    patch: Option<([f32; 4], u32, u32, u8)>,
    vis_norm: [f32; 4],
    rotation_quarters: u8,
    target_density_x: f32,
    target_density_y: f32,
) -> (bool, bool) {
    let Some(([pu0, pv0, pu1, pv1], pw, ph, prot)) = patch else {
        return (false, true);
    };
    if prot != rotation_quarters {
        return (false, true);
    }
    let vis_du = (vis_norm[2] - vis_norm[0]).max(1e-6);
    let vis_dv = (vis_norm[3] - vis_norm[1]).max(1e-6);
    let eps_u = vis_du * 0.002;
    let eps_v = vis_dv * 0.002;
    let covers = pu0 <= vis_norm[0] + eps_u
        && pv0 <= vis_norm[1] + eps_v
        && pu1 >= vis_norm[2] - eps_u
        && pv1 >= vis_norm[3] - eps_v;

    let cached_dx = pw as f32 / (pu1 - pu0).max(1e-6);
    let cached_dy = ph as f32 / (pv1 - pv0).max(1e-6);
    let rx = (target_density_x / cached_dx.max(1e-3)).max(cached_dx / target_density_x.max(1e-3));
    let ry = (target_density_y / cached_dy.max(1e-3)).max(cached_dy / target_density_y.max(1e-3));
    let needs_rerender = !covers || rx > 1.04 || ry > 1.04;
    (covers, needs_rerender)
}

fn decode_image_file(path: &Path, cancel_check: Option<(&AtomicU64, u64)>) -> Result<DecodedImage, String> {
    let is_cancelled = || -> bool {
        if let Some((atom, expected)) = cancel_check {
            atom.load(Ordering::Acquire) != expected
        } else {
            false
        }
    };

    let meta = std::fs::metadata(path).map_err(|e| format!("无法访问图片: {}", e))?;
    let file_size = meta.len();

    if is_cancelled() {
        return Err("cancelled".to_string());
    }

    // 1. SVG path (keep vector Tree for infinite zoom sharpness)
    if is_svg_path(path) {
        let bytes = std::fs::read(path).map_err(|e| format!("读取 SVG 失败: {}", e))?;
        if is_cancelled() {
            return Err("cancelled".to_string());
        }
        let mut opt = resvg::usvg::Options::default();
        opt.fontdb = Arc::clone(svg_fontdb());
        opt.resources_dir = path.parent().map(|p| p.to_path_buf());
        let tree = resvg::usvg::Tree::from_data(&bytes, &opt)
            .map_err(|e| format!("解析 SVG 失败: {}", e))?;
        let sz = tree.size();
        let sw = sz.width().max(1.0);
        let sh = sz.height().max(1.0);
        // Rasterize crisp initial base bitmap up to SVG_BASE_MAX_SIDE (supports even tiny icons).
        let scale = (SVG_BASE_MAX_SIDE as f32 / sw.max(sh)).clamp(0.05, 32.0);
        let bw = ((sw * scale).round() as u32).clamp(1, SVG_BASE_MAX_SIDE);
        let bh = ((sh * scale).round() as u32).clamp(1, SVG_BASE_MAX_SIDE);
        let base_rgba = render_svg_norm_crop(&tree, [0.0, 0.0, 1.0, 1.0], 0, bw, bh)?;
        return Ok(DecodedImage {
            path: path.to_path_buf(),
            file_size,
            payload: DecodedPayload::Svg {
                width: sw,
                height: sh,
                tree: Arc::new(tree),
                base_w: bw,
                base_h: bh,
                base_rgba: Arc::new(base_rgba),
            },
        });
    }

    // 2. GIF path (with full animated frame compositing & disposal handling)
    if is_gif_path(path) {
        if let Ok(decoded) = decode_gif_animated(path, file_size, &is_cancelled) {
            return Ok(decoded);
        }
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // 3. Fast SIMD JPEG path via zune-jpeg (2-4x faster on large JPEGs!)
    if matches!(ext.as_str(), "jpg" | "jpeg") {
        if let Ok(bytes) = std::fs::read(path) {
            if is_cancelled() {
                return Err("cancelled".to_string());
            }
            if let Some((w, h, rgba)) = try_decode_jpeg_fast(&bytes) {
                return Ok(DecodedImage {
                    path: path.to_path_buf(),
                    file_size,
                    payload: DecodedPayload::Static {
                        width: w,
                        height: h,
                        rgba: Arc::new(rgba),
                        format_label: "JPEG",
                    },
                });
            }
        }
    }

    // 4. General image crate decoder (PNG, WebP, BMP, TIFF, JPEG fallback, non-animated GIF fallback)
    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("打开图片失败: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败: {}", e))?;

    let fmt = reader.format();
    let format_label = match fmt {
        Some(image::ImageFormat::Png) => "PNG",
        Some(image::ImageFormat::Jpeg) => "JPEG",
        Some(image::ImageFormat::WebP) => "WebP",
        Some(image::ImageFormat::Gif) => "GIF",
        Some(image::ImageFormat::Bmp) => "BMP",
        Some(image::ImageFormat::Tiff) => "TIFF",
        _ => "IMG",
    };

    if is_cancelled() {
        return Err("cancelled".to_string());
    }

    let dyn_img = reader
        .decode()
        .map_err(|e| format!("解码图片失败: {}", e))?;
    if is_cancelled() {
        return Err("cancelled".to_string());
    }

    let rgba_img = dyn_img.to_rgba8();
    let (w, h) = rgba_img.dimensions();
    Ok(DecodedImage {
        path: path.to_path_buf(),
        file_size,
        payload: DecodedPayload::Static {
            width: w,
            height: h,
            rgba: Arc::new(rgba_img.into_raw()),
            format_label,
        },
    })
}

fn try_decode_jpeg_fast(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(std::io::Cursor::new(bytes), opts);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    // Fall back to `image` crate if EXIF orientation might be non-standard or colorspace exotic.
    let pixels = decoder.decode().ok()?;
    let w = info.width as u32;
    let h = info.height as u32;
    if pixels.len() == (w as usize) * (h as usize) * 4 {
        Some((w, h, pixels))
    } else {
        None
    }
}

fn decode_gif_animated(
    path: &Path,
    file_size: u64,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    let file = File::open(path).map_err(|e| format!("打开 GIF 失败: {}", e))?;
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = opts
        .read_info(BufReader::new(file))
        .map_err(|e| format!("解析 GIF 失败: {}", e))?;

    let canvas_w = decoder.width().max(1) as u32;
    let canvas_h = decoder.height().max(1) as u32;
    let canvas_bytes = (canvas_w as usize) * (canvas_h as usize) * 4;

    let mut canvas = vec![0u8; canvas_bytes];
    let mut frames: Vec<DecodedFrame> = Vec::new();
    // Cap decoded GIF memory to avoid pathological huge GIF OOMs while handling real animations smoothly.
    let max_gif_mem = 256 * 1024 * 1024usize;
    let mut used_mem = 0usize;

    while let Some(frame) = decoder
        .read_next_frame()
        .map_err(|e| format!("解码 GIF 帧失败: {}", e))?
    {
        if is_cancelled() {
            return Err("cancelled".to_string());
        }

        let prev_canvas = if frame.dispose == gif::DisposalMethod::Previous {
            Some(canvas.clone())
        } else {
            None
        };

        let fx = frame.left as u32;
        let fy = frame.top as u32;
        let fw = frame.width as u32;
        let fh = frame.height as u32;
        let buf = &frame.buffer;

        for row in 0..fh {
            let cy = fy + row;
            if cy >= canvas_h {
                break;
            }
            for col in 0..fw {
                let cx = fx + col;
                if cx >= canvas_w {
                    break;
                }
                let src_idx = ((row * fw + col) as usize) * 4;
                if src_idx + 3 >= buf.len() {
                    continue;
                }
                let alpha = buf[src_idx + 3];
                if alpha > 0 {
                    let dst_idx = ((cy * canvas_w + cx) as usize) * 4;
                    canvas[dst_idx..dst_idx + 4].copy_from_slice(&buf[src_idx..src_idx + 4]);
                }
            }
        }

        // GIF delay is in centiseconds; browsers clamp 0/1cs frames to 100ms for legacy GIFs or 20ms min.
        let delay_ms = if frame.delay <= 1 {
            100u64
        } else {
            (frame.delay as u64) * 10
        };

        frames.push(DecodedFrame {
            width: canvas_w,
            height: canvas_h,
            rgba: Arc::new(canvas.clone()),
            delay: Duration::from_millis(delay_ms),
        });
        used_mem += canvas_bytes;

        match frame.dispose {
            gif::DisposalMethod::Background => {
                for row in 0..fh {
                    let cy = fy + row;
                    if cy >= canvas_h {
                        break;
                    }
                    for col in 0..fw {
                        let cx = fx + col;
                        if cx >= canvas_w {
                            break;
                        }
                        let dst_idx = ((cy * canvas_w + cx) as usize) * 4;
                        canvas[dst_idx..dst_idx + 4].fill(0);
                    }
                }
            }
            gif::DisposalMethod::Previous => {
                if let Some(prev) = prev_canvas {
                    canvas = prev;
                }
            }
            _ => {}
        }

        if used_mem >= max_gif_mem {
            break;
        }
    }

    if frames.is_empty() {
        return Err("GIF 不含可显示帧".to_string());
    }

    if frames.len() == 1 {
        let f = frames.pop().unwrap();
        return Ok(DecodedImage {
            path: path.to_path_buf(),
            file_size,
            payload: DecodedPayload::Static {
                width: f.width,
                height: f.height,
                rgba: f.rgba,
                format_label: "GIF",
            },
        });
    }

    Ok(DecodedImage {
        path: path.to_path_buf(),
        file_size,
        payload: DecodedPayload::AnimatedGif {
            width: canvas_w,
            height: canvas_h,
            frames: Arc::new(frames),
        },
    })
}

/// Handle returned when preloading an image before the window opens.
pub struct ImagePreload {
    active_gen: Arc<AtomicU64>,
    active_svg_patch_id: Arc<AtomicU64>,
    job_tx: Sender<DecodeJob>,
    evt_rx: Receiver<DecodeEvent>,
    ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,
    path: PathBuf,
    siblings: Vec<PathBuf>,
    sibling_idx: usize,
}

impl ImagePreload {
    pub fn start(path: PathBuf) -> Self {
        let active_gen = Arc::new(AtomicU64::new(1));
        let active_svg_patch_id = Arc::new(AtomicU64::new(0));
        let (job_tx, job_rx) = unbounded::<DecodeJob>();
        let (evt_tx, evt_rx) = unbounded::<DecodeEvent>();
        let ctx_slot: Arc<parking_lot::Mutex<Option<Context>>> =
            Arc::new(parking_lot::Mutex::new(None));

        spawn_image_workers(
            Arc::clone(&active_gen),
            Arc::clone(&active_svg_patch_id),
            job_rx,
            evt_tx,
            Arc::clone(&ctx_slot),
        );

        let _ = job_tx.send(DecodeJob::LoadPrimary {
            gen_id: 1,
            path: path.clone(),
        });

        let (siblings, sibling_idx) = list_sibling_images(&path);

        Self {
            active_gen,
            active_svg_patch_id,
            job_tx,
            evt_rx,
            ctx_slot,
            path,
            siblings,
            sibling_idx,
        }
    }
}

fn spawn_image_workers(
    active_gen: Arc<AtomicU64>,
    active_svg_patch_id: Arc<AtomicU64>,
    job_rx: Receiver<DecodeJob>,
    evt_tx: Sender<DecodeEvent>,
    ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,
) {
    // Two decode workers let primary decode + prefetch/SVG patch overlap smoothly.
    for worker_idx in 0..2 {
        let rx = job_rx.clone();
        let tx = evt_tx.clone();
        let gen_atom = Arc::clone(&active_gen);
        let patch_atom = Arc::clone(&active_svg_patch_id);
        let ctx_w = Arc::clone(&ctx_slot);
        std::thread::Builder::new()
            .name(format!("peekview-img-{}", worker_idx))
            .spawn(move || {
                let wake = || {
                    if let Some(ctx) = ctx_w.lock().as_ref() {
                        ctx.request_repaint();
                    }
                };
                while let Ok(job) = rx.recv() {
                    match job {
                        DecodeJob::LoadPrimary { gen_id, path } => {
                            if gen_atom.load(Ordering::Acquire) != gen_id {
                                continue;
                            }
                            match decode_image_file(&path, Some((&gen_atom, gen_id))) {
                                Ok(image) => {
                                    if gen_atom.load(Ordering::Acquire) == gen_id {
                                        let _ = tx.send(DecodeEvent::PrimaryReady { gen_id, image });
                                        wake();
                                    }
                                }
                                Err(e) if e == "cancelled" => {}
                                Err(error) => {
                                    if gen_atom.load(Ordering::Acquire) == gen_id {
                                        let _ = tx.send(DecodeEvent::PrimaryError {
                                            gen_id,
                                            error,
                                        });
                                        wake();
                                    }
                                }
                            }
                        }
                        DecodeJob::Prefetch { gen_id, path } => {
                            if gen_atom.load(Ordering::Acquire) != gen_id {
                                continue;
                            }
                            if let Ok(image) = decode_image_file(&path, Some((&gen_atom, gen_id))) {
                                if gen_atom.load(Ordering::Acquire) == gen_id {
                                    let _ = tx.send(DecodeEvent::PrefetchReady { image });
                                }
                            }
                        }
                        DecodeJob::RenderSvgPatch {
                            gen_id,
                            patch_id,
                            tree,
                            norm_crop,
                            rotation_quarters,
                            pixel_w,
                            pixel_h,
                        } => {
                            if gen_atom.load(Ordering::Acquire) != gen_id
                                || patch_atom.load(Ordering::Acquire) != patch_id
                            {
                                continue;
                            }
                            if let Ok(rgba) = render_svg_norm_crop(
                                &tree,
                                norm_crop,
                                rotation_quarters,
                                pixel_w,
                                pixel_h,
                            ) {
                                if gen_atom.load(Ordering::Acquire) == gen_id
                                    && patch_atom.load(Ordering::Acquire) == patch_id
                                {
                                    let _ = tx.send(DecodeEvent::SvgPatchReady {
                                        gen_id,
                                        patch_id,
                                        norm_crop,
                                        rotation_quarters,
                                        pixel_w,
                                        pixel_h,
                                        rgba,
                                    });
                                    wake();
                                }
                            }
                        }
                    }
                }
            })
            .ok();
    }
}

pub struct ImageViewer {
    active_gen: Arc<AtomicU64>,
    active_svg_patch_id: Arc<AtomicU64>,
    current_gen: u64,
    job_tx: Sender<DecodeJob>,
    evt_rx: Receiver<DecodeEvent>,
    _ctx_slot: Arc<parking_lot::Mutex<Option<Context>>>,

    pub current_path: PathBuf,
    pub siblings: Vec<PathBuf>,
    pub sibling_idx: usize,

    // Decoded image & GPU texture(s)
    current_image: Option<DecodedImage>,
    tiles: Vec<ImageTile>,
    gif_textures: Vec<TextureHandle>,
    gif_frame_idx: usize,
    gif_last_advance: Instant,
    pub gif_paused: bool,

    // Crisp zoomed SVG viewport patch state
    svg_patch: Option<ActiveSvgPatch>,
    svg_requested: Option<RequestedSvgPatch>,
    svg_patch_seq: u64,
    svg_pending_patch_id: u64,
    svg_last_zoom_change: Instant,
    svg_last_dispatch: Instant,
    svg_needs_refresh: bool,

    // LRU cache of recently decoded / prefetched sibling images
    cache: HashMap<PathBuf, DecodedImage>,
    cache_order: VecDeque<PathBuf>,
    cache_bytes: usize,

    // View transform (smooth 120 FPS zoom & pan)
    pub fit_mode: FitMode,
    pub zoom: f32,
    target_zoom: f32,
    zoom_anchor_screen: Option<Pos2>,
    pan: Vec2,
    pub rotation_quarters: u8, // 0, 1, 2, 3 (x90 deg CW)
    pub show_checkerboard: bool,

    // Status & subtle fade-in (never delays initial content visibility)
    pub loading: bool,
    loading_since: Instant,
    pub error: Option<String>,
    pub has_rendered_content: bool,
    last_viewport_rect: Rect,
    hover_pixel: Option<(u32, u32)>,
}

impl Drop for ImageViewer {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

impl ImageViewer {
    pub fn new(ctx: Context) -> Self {
        let active_gen = Arc::new(AtomicU64::new(0));
        let active_svg_patch_id = Arc::new(AtomicU64::new(0));
        let (job_tx, job_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();
        let ctx_slot = Arc::new(parking_lot::Mutex::new(Some(ctx)));
        spawn_image_workers(
            Arc::clone(&active_gen),
            Arc::clone(&active_svg_patch_id),
            job_rx,
            evt_tx,
            Arc::clone(&ctx_slot),
        );

        Self {
            active_gen,
            active_svg_patch_id,
            current_gen: 0,
            job_tx,
            evt_rx,
            _ctx_slot: ctx_slot,
            current_path: PathBuf::new(),
            siblings: Vec::new(),
            sibling_idx: 0,
            current_image: None,
            tiles: Vec::new(),
            gif_textures: Vec::new(),
            gif_frame_idx: 0,
            gif_last_advance: Instant::now(),
            gif_paused: false,
            svg_patch: None,
            svg_requested: None,
            svg_patch_seq: 0,
            svg_pending_patch_id: 0,
            svg_last_zoom_change: Instant::now(),
            svg_last_dispatch: Instant::now() - Duration::from_secs(1),
            svg_needs_refresh: false,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            cache_bytes: 0,
            fit_mode: FitMode::FitWindow,
            zoom: 1.0,
            target_zoom: 1.0,
            zoom_anchor_screen: None,
            pan: Vec2::ZERO,
            rotation_quarters: 0,
            show_checkerboard: false,
            loading: false,
            loading_since: Instant::now(),
            error: None,
            has_rendered_content: false,
            last_viewport_rect: Rect::NOTHING,
            hover_pixel: None,
        }
    }

    pub fn from_preload(preload: ImagePreload, ctx: Context) -> Self {
        *preload.ctx_slot.lock() = Some(ctx);
        Self {
            active_gen: preload.active_gen,
            active_svg_patch_id: preload.active_svg_patch_id,
            current_gen: 1,
            job_tx: preload.job_tx,
            evt_rx: preload.evt_rx,
            _ctx_slot: preload.ctx_slot,
            current_path: preload.path,
            siblings: preload.siblings,
            sibling_idx: preload.sibling_idx,
            current_image: None,
            tiles: Vec::new(),
            gif_textures: Vec::new(),
            gif_frame_idx: 0,
            gif_last_advance: Instant::now(),
            gif_paused: false,
            svg_patch: None,
            svg_requested: None,
            svg_patch_seq: 0,
            svg_pending_patch_id: 0,
            svg_last_zoom_change: Instant::now(),
            svg_last_dispatch: Instant::now() - Duration::from_secs(1),
            svg_needs_refresh: false,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            cache_bytes: 0,
            fit_mode: FitMode::FitWindow,
            zoom: 1.0,
            target_zoom: 1.0,
            zoom_anchor_screen: None,
            pan: Vec2::ZERO,
            rotation_quarters: 0,
            show_checkerboard: false,
            loading: true,
            loading_since: Instant::now(),
            error: None,
            has_rendered_content: false,
            last_viewport_rect: Rect::NOTHING,
            hover_pixel: None,
        }
    }

    pub fn cancel_pending(&mut self) {
        let next = self.current_gen.wrapping_add(1);
        self.current_gen = next;
        self.active_gen.store(next, Ordering::Release);
    }

    pub fn open_path(&mut self, path: PathBuf, ctx: &Context) {
        let same_dir = self
            .current_path
            .parent()
            .zip(path.parent())
            .map(|(a, b)| a == b)
            .unwrap_or(false);
        if !same_dir || self.siblings.is_empty() {
            let (siblings, idx) = list_sibling_images(&path);
            self.siblings = siblings;
            self.sibling_idx = idx;
        } else if let Some(pos) = self.siblings.iter().position(|p| p == &path) {
            self.sibling_idx = pos;
        } else {
            let (siblings, idx) = list_sibling_images(&path);
            self.siblings = siblings;
            self.sibling_idx = idx;
        }
        self.navigate_to_current(ctx);
    }

    pub fn step(&mut self, delta: isize, ctx: &Context) -> Option<PathBuf> {
        if self.siblings.len() <= 1 {
            return None;
        }
        let len = self.siblings.len() as isize;
        let next_idx = (self.sibling_idx as isize + delta).rem_euclid(len) as usize;
        self.sibling_idx = next_idx;
        self.navigate_to_current(ctx);
        Some(self.current_path.clone())
    }

    fn navigate_to_current(&mut self, ctx: &Context) {
        if let Some(p) = self.siblings.get(self.sibling_idx).cloned() {
            self.current_path = p.clone();
            let gen_id = self.current_gen.wrapping_add(1);
            self.current_gen = gen_id;
            self.active_gen.store(gen_id, Ordering::Release);
            self.error = None;
            self.rotation_quarters = 0;
            self.fit_mode = FitMode::FitWindow;
            self.pan = Vec2::ZERO;
            self.zoom_anchor_screen = None;
            self.svg_patch = None;
            self.svg_requested = None;
            self.svg_needs_refresh = false;
            self.has_rendered_content = false;

            if let Some(cached) = self.cache.get(&p).cloned() {
                self.loading = false;
                self.install_decoded_image(cached, ctx);
                self.schedule_spiral_prefetch(gen_id);
            } else {
                self.loading = true;
                self.loading_since = Instant::now();
                let _ = self.job_tx.send(DecodeJob::LoadPrimary { gen_id, path: p });
            }
            ctx.request_repaint();
        }
    }

    fn schedule_spiral_prefetch(&self, gen_id: u64) {
        if self.siblings.len() <= 1 {
            return;
        }
        let offsets: [isize; 3] = [1, -1, 2];
        let len = self.siblings.len() as isize;
        for off in offsets {
            let idx = (self.sibling_idx as isize + off).rem_euclid(len) as usize;
            if let Some(path) = self.siblings.get(idx) {
                if path != &self.current_path && !self.cache.contains_key(path) {
                    let _ = self.job_tx.send(DecodeJob::Prefetch {
                        gen_id,
                        path: path.clone(),
                    });
                }
            }
        }
    }

    fn cache_insert(&mut self, img: DecodedImage) {
        let bytes = img.approx_bytes();
        // Skip caching oversized bitmaps (>32 MiB raw RGBA) so huge scientific plots keep working set lean.
        if bytes > 32 * 1024 * 1024 {
            return;
        }
        let path = img.path.clone();
        if let Some(old) = self.cache.remove(&path) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.approx_bytes());
            self.cache_order.retain(|p| p != &path);
        }
        self.cache.insert(path.clone(), img);
        self.cache_order.push_back(path);
        self.cache_bytes += bytes;

        while self.cache_bytes > MAX_CACHE_BYTES {
            if let Some(oldest) = self.cache_order.pop_front() {
                if oldest == self.current_path && self.cache_order.len() > 0 {
                    self.cache_order.push_back(oldest);
                    continue;
                }
                if let Some(evicted) = self.cache.remove(&oldest) {
                    self.cache_bytes = self.cache_bytes.saturating_sub(evicted.approx_bytes());
                }
            } else {
                break;
            }
        }
    }

    fn install_decoded_image(&mut self, img: DecodedImage, ctx: &Context) {
        self.tiles.clear();
        self.gif_textures.clear();
        self.svg_patch = None;
        self.svg_requested = None;
        self.gif_frame_idx = 0;
        self.gif_last_advance = Instant::now();
        self.gif_paused = false;

        match &img.payload {
            DecodedPayload::Static { width, height, rgba, .. } => {
                self.upload_raster_tiles(ctx, *width, *height, rgba);
            }
            DecodedPayload::AnimatedGif { frames, .. } => {
                // Upload frame 0 immediately; remaining frames upload lazily on demand to keep first-screen latency minimal.
                if let Some(f0) = frames.first() {
                    let ci = ColorImage::from_rgba_unmultiplied(
                        [f0.width as usize, f0.height as usize],
                        &f0.rgba,
                    );
                    let tex = ctx.load_texture("peekview_gif_0", ci, crisp_mipmap_tex_options());
                    self.gif_textures.push(tex);
                }
            }
            DecodedPayload::Svg {
                base_w,
                base_h,
                base_rgba,
                ..
            } => {
                let ci = ColorImage::from_rgba_unmultiplied(
                    [*base_w as usize, *base_h as usize],
                    base_rgba,
                );
                let tex = ctx.load_texture("peekview_svg_base", ci, crisp_mipmap_tex_options());
                self.tiles.push(ImageTile {
                    x: 0,
                    y: 0,
                    w: *base_w,
                    h: *base_h,
                    tex,
                });
                self.svg_needs_refresh = true;
                self.svg_last_zoom_change = Instant::now() - Duration::from_millis(200);
            }
        }

        self.cache_insert(img.clone());
        // Release raw CPU pixel buffer for static raster images once uploaded to GPU tiles.
        let mut active_img = img;
        if let DecodedPayload::Static { ref mut rgba, .. } = active_img.payload {
            *rgba = Arc::new(Vec::new());
        }
        self.current_image = Some(active_img);
        self.loading = false;
        self.error = None;
        if self.last_viewport_rect.width() > 10.0 && self.last_viewport_rect.height() > 10.0 {
            self.apply_fit(self.last_viewport_rect, ctx.pixels_per_point());
        }
    }

    fn upload_raster_tiles(&mut self, ctx: &Context, width: u32, height: u32, rgba: &[u8]) {
        if width <= SINGLE_TEX_LIMIT && height <= SINGLE_TEX_LIMIT {
            let ci = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], rgba);
            let tex = ctx.load_texture("peekview_img_single", ci, crisp_mipmap_tex_options());
            self.tiles.push(ImageTile {
                x: 0,
                y: 0,
                w: width,
                h: height,
                tex,
            });
            return;
        }

        // Oversized scientific figures: split cleanly into 2048x2048 GPU tiles with zero downscale loss.
        let mut tile_idx = 0usize;
        let stride = (width as usize) * 4;
        let mut y = 0u32;
        while y < height {
            let th = TILE_SIZE.min(height - y);
            let mut x = 0u32;
            while x < width {
                let tw = TILE_SIZE.min(width - x);
                let mut tile_buf = vec![0u8; (tw as usize) * (th as usize) * 4];
                for row in 0..th {
                    let src_start = ((y + row) as usize) * stride + (x as usize) * 4;
                    let src_end = src_start + (tw as usize) * 4;
                    let dst_start = (row as usize) * (tw as usize) * 4;
                    let dst_end = dst_start + (tw as usize) * 4;
                    tile_buf[dst_start..dst_end].copy_from_slice(&rgba[src_start..src_end]);
                }
                let ci = ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], &tile_buf);
                let tex = ctx.load_texture(
                    format!("peekview_tile_{}", tile_idx),
                    ci,
                    crisp_mipmap_tex_options(),
                );
                self.tiles.push(ImageTile {
                    x,
                    y,
                    w: tw,
                    h: th,
                    tex,
                });
                tile_idx += 1;
                x += TILE_SIZE;
            }
            y += TILE_SIZE;
        }
    }

    pub fn set_fit_window(&mut self, ctx: &Context) {
        self.fit_mode = FitMode::FitWindow;
        self.pan = Vec2::ZERO;
        self.zoom_anchor_screen = None;
        self.svg_patch = None;
        self.svg_requested = None;
        if self.last_viewport_rect.width() > 10.0 {
            self.apply_fit(self.last_viewport_rect, ctx.pixels_per_point());
        }
        self.mark_svg_dirty();
        ctx.request_repaint();
    }

    pub fn set_actual_size(&mut self, ctx: &Context) {
        self.fit_mode = FitMode::ActualSize;
        let ppp = ctx.pixels_per_point().max(0.5);
        // 1 image pixel == 1 physical monitor pixel.
        let z = 1.0 / ppp;
        self.zoom = z;
        self.target_zoom = z;
        self.pan = Vec2::ZERO;
        self.zoom_anchor_screen = None;
        self.svg_patch = None;
        self.svg_requested = None;
        self.mark_svg_dirty();
        ctx.request_repaint();
    }

    pub fn toggle_fit_or_actual(&mut self, ctx: &Context) {
        if self.fit_mode == FitMode::ActualSize {
            self.set_fit_window(ctx);
        } else {
            self.set_actual_size(ctx);
        }
    }

    fn is_svg_active(&self) -> bool {
        matches!(
            self.current_image.as_ref().map(|i| &i.payload),
            Some(DecodedPayload::Svg { .. })
        )
    }

    pub fn zoom_by(&mut self, factor: f32, anchor: Option<Pos2>, ctx: &Context) {
        self.fit_mode = FitMode::Custom;
        let max_z = if self.is_svg_active() {
            MAX_SVG_ZOOM
        } else {
            MAX_RASTER_ZOOM
        };
        self.target_zoom = (self.target_zoom * factor).clamp(0.02, max_z);
        self.zoom_anchor_screen = anchor;
        self.mark_svg_dirty();
        ctx.request_repaint();
    }

    pub fn rotate_cw(&mut self, ctx: &Context) {
        self.rotation_quarters = (self.rotation_quarters + 1) % 4;
        self.svg_patch = None;
        self.svg_requested = None;
        if self.fit_mode == FitMode::FitWindow && self.last_viewport_rect.width() > 10.0 {
            self.apply_fit(self.last_viewport_rect, ctx.pixels_per_point());
        }
        self.mark_svg_dirty();
        ctx.request_repaint();
    }

    pub fn rotate_ccw(&mut self, ctx: &Context) {
        self.rotation_quarters = (self.rotation_quarters + 3) % 4;
        self.svg_patch = None;
        self.svg_requested = None;
        if self.fit_mode == FitMode::FitWindow && self.last_viewport_rect.width() > 10.0 {
            self.apply_fit(self.last_viewport_rect, ctx.pixels_per_point());
        }
        self.mark_svg_dirty();
        ctx.request_repaint();
    }

    fn mark_svg_dirty(&mut self) {
        self.svg_needs_refresh = true;
        self.svg_last_zoom_change = Instant::now();
    }

    fn is_zoom_animating(&self) -> bool {
        (self.target_zoom - self.zoom).abs() > 1e-4 * self.zoom.max(0.1)
    }

    fn rotated_dimensions(&self) -> (f32, f32) {
        let Some(img) = &self.current_image else {
            return (1.0, 1.0);
        };
        let (w, h) = img.dimensions();
        if self.rotation_quarters % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }

    fn apply_fit(&mut self, rect: Rect, _ppp: f32) {
        let (w, h) = self.rotated_dimensions();
        if w <= 0.0 || h <= 0.0 || rect.width() <= 4.0 || rect.height() <= 4.0 {
            return;
        }
        let pad = 16.0;
        let avail_w = (rect.width() - pad).max(16.0);
        let avail_h = (rect.height() - pad).max(16.0);
        let fit = (avail_w / w).min(avail_h / h);
        self.zoom = fit;
        self.target_zoom = fit;
        self.pan = Vec2::ZERO;
        self.mark_svg_dirty();
    }

    /// Percentage relative to physical pixels (100% = 1 image pixel per physical screen pixel).
    pub fn zoom_percent(&self, ctx: &Context) -> f32 {
        self.zoom * ctx.pixels_per_point() * 100.0
    }

    /// Return RGBA8 pixels of the current image (including current GIF frame or crisp SVG raster)
    /// for copying directly into the Windows clipboard (`Ctrl+C`).
    pub fn current_image_rgba_for_clipboard(&self) -> Result<(usize, usize, Vec<u8>), String> {
        let img = self
            .current_image
            .as_ref()
            .ok_or_else(|| "当前没有可复制的图片".to_string())?;
        match &img.payload {
            DecodedPayload::Static { width, height, rgba, .. } => {
                if !rgba.is_empty() {
                    Ok((*width as usize, *height as usize, (**rgba).clone()))
                } else {
                    // Oversized static image freed its CPU buffer after GPU upload; re-decode cleanly on demand.
                    let (w, h, buf) = decode_static_rgba_for_embed(&self.current_path, 2048)?;
                    Ok((w as usize, h as usize, buf))
                }
            }
            DecodedPayload::AnimatedGif { width, height, frames } => {
                let idx = self.gif_frame_idx.min(frames.len().saturating_sub(1));
                let f = frames.get(idx).ok_or_else(|| "GIF 无可用帧".to_string())?;
                Ok((*width as usize, *height as usize, (*f.rgba).clone()))
            }
            DecodedPayload::Svg {
                base_w,
                base_h,
                base_rgba,
                ..
            } => Ok((*base_w as usize, *base_h as usize, (**base_rgba).clone())),
        }
    }

    pub fn status_text(&self, ctx: &Context) -> String {
        let nav = if self.siblings.len() > 1 {
            format!("{} / {}  ·  ", self.sibling_idx + 1, self.siblings.len())
        } else {
            String::new()
        };
        if let Some(img) = &self.current_image {
            let (w, h) = img.dimensions();
            let extra = match &img.payload {
                DecodedPayload::AnimatedGif { frames, .. } => {
                    format!(
                        " · 帧 {}/{}{}",
                        self.gif_frame_idx + 1,
                        frames.len(),
                        if self.gif_paused { " (暂停)" } else { "" }
                    )
                }
                DecodedPayload::Svg { .. } => " · 矢量清晰".to_string(),
                _ => String::new(),
            };
            let px_info = if let Some((px, py)) = self.hover_pixel {
                format!(" · ({}, {})", px, py)
            } else {
                String::new()
            };
            format!(
                "{}{}×{} · {} · {} · {:.0}%{}{}",
                nav,
                w.round() as u32,
                h.round() as u32,
                img.format_label(),
                format_bytes(img.file_size),
                self.zoom_percent(ctx),
                extra,
                px_info
            )
        } else if self.loading {
            format!("{}正在解码...", nav)
        } else {
            nav
        }
    }

    /// Poll worker events and advance animations. Returns `(is_animating, newly_readable)`.
    pub fn poll(&mut self, ctx: &Context, dt: f32) -> (bool, bool) {
        let mut animating = false;
        let mut newly_readable = false;

        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                DecodeEvent::PrimaryReady { gen_id, image } => {
                    if gen_id == self.current_gen {
                        self.install_decoded_image(image, ctx);
                        self.schedule_spiral_prefetch(gen_id);
                        newly_readable = true;
                    }
                }
                DecodeEvent::PrimaryError { gen_id, error } => {
                    if gen_id == self.current_gen {
                        self.loading = false;
                        self.error = Some(error);
                    }
                }
                DecodeEvent::PrefetchReady { image } => {
                    self.cache_insert(image);
                }
                DecodeEvent::SvgPatchReady {
                    gen_id,
                    patch_id,
                    norm_crop,
                    rotation_quarters,
                    pixel_w,
                    pixel_h,
                    rgba,
                } => {
                    if gen_id == self.current_gen && patch_id >= self.svg_pending_patch_id {
                        self.svg_requested = None;
                        if rotation_quarters == self.rotation_quarters {
                            let ci = ColorImage::from_rgba_unmultiplied(
                                [pixel_w as usize, pixel_h as usize],
                                &rgba,
                            );
                            let tex = ctx.load_texture(
                                "peekview_svg_patch",
                                ci,
                                TextureOptions::LINEAR,
                            );
                            self.svg_patch = Some(ActiveSvgPatch {
                                norm_crop,
                                rotation_quarters,
                                pixel_w,
                                pixel_h,
                                tex,
                            });
                            ctx.request_repaint();
                        }
                    }
                }
            }
        }

        // Smooth exponential cursor-anchored zoom interpolation (120 FPS buttery feel).
        if self.is_zoom_animating() {
            let old_zoom = self.zoom;
            let alpha = 1.0 - (-28.0 * dt).exp();
            let new_zoom = old_zoom + (self.target_zoom - old_zoom) * alpha;
            let new_zoom = if (self.target_zoom - new_zoom).abs() < 5e-4 * self.target_zoom.max(0.1) {
                self.target_zoom
            } else {
                new_zoom
            };

            if let Some(anchor) = self.zoom_anchor_screen {
                let center = self.last_viewport_rect.center();
                let img_pt = (anchor - center - self.pan) / old_zoom;
                self.pan = anchor - center - img_pt * new_zoom;
            }
            self.zoom = new_zoom;
            if !self.is_zoom_animating() {
                self.svg_needs_refresh = true;
            }
            animating = true;
            ctx.request_repaint();
        }

        // Animated GIF timeline advancement.
        if !self.gif_paused {
            if let Some(DecodedImage {
                payload: DecodedPayload::AnimatedGif { frames, .. },
                ..
            }) = &self.current_image
            {
                if frames.len() > 1 {
                    let delay = frames[self.gif_frame_idx].delay;
                    let elapsed = self.gif_last_advance.elapsed();
                    if elapsed >= delay {
                        self.gif_frame_idx = (self.gif_frame_idx + 1) % frames.len();
                        self.gif_last_advance = Instant::now();
                        // Lazily upload GIF frame texture the first time it is reached.
                        if self.gif_textures.len() <= self.gif_frame_idx {
                            let f = &frames[self.gif_frame_idx];
                            let ci = ColorImage::from_rgba_unmultiplied(
                                [f.width as usize, f.height as usize],
                                &f.rgba,
                            );
                            let tex = ctx.load_texture(
                                format!("peekview_gif_{}", self.gif_frame_idx),
                                ci,
                                crisp_mipmap_tex_options(),
                            );
                            self.gif_textures.push(tex);
                        }
                        ctx.request_repaint();
                    } else {
                        let remain = delay.saturating_sub(elapsed);
                        ctx.request_repaint_after(remain.min(Duration::from_millis(16)));
                    }
                    animating = true;
                }
            }
        }

        if self.loading {
            animating = true;
        }

        (animating, newly_readable)
    }

    /// Render the image canvas and handle mouse zoom/pan/double-click/hover nav arrows.
    /// Supports unified wheel bindings:
    /// - `Alt + Wheel` (or plain wheel): cursor-centered zoom
    /// - `Ctrl + Wheel`: pan left/right
    /// - `Shift + Wheel`: pan up/down
    /// Returns `(nav_delta, animating, first_frame_painted)`.
    pub fn ui(&mut self, ui: &mut Ui, theme: AppTheme, wheel: ModifierWheel) -> (isize, bool, bool) {
        let dark_mode = theme.is_dark();
        let ctx = ui.ctx().clone();
        let rect = ui.available_rect_before_wrap();
        let size_changed = (rect.size() - self.last_viewport_rect.size()).length() > 1.0;
        self.last_viewport_rect = rect;

        if self.fit_mode == FitMode::FitWindow && (size_changed || !self.has_rendered_content) {
            self.apply_fit(rect, ctx.pixels_per_point());
        }

        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let mut nav_delta: isize = 0;
        let mut animating = false;

        // Unified modifier-wheel controls + natural cursor-centered zoom.
        if response.hovered() {
            if wheel.zoom_delta.abs() > 0.1 {
                let factor = (1.0022_f32).powf(wheel.zoom_delta * 1.45);
                let anchor = ui.input(|i| i.pointer.hover_pos()).or(Some(rect.center()));
                self.zoom_by(factor, anchor, &ctx);
                animating = true;
            }
            if wheel.horiz_delta.abs() > 0.1 {
                self.fit_mode = FitMode::Custom;
                self.pan.x += wheel.horiz_delta * 1.35;
                self.mark_svg_dirty();
                animating = true;
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                self.fit_mode = FitMode::Custom;
                self.pan.y += wheel.vert_delta * 1.35;
                self.mark_svg_dirty();
                animating = true;
                ctx.request_repaint();
            }
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll.abs() > 0.1
                && wheel.zoom_delta.abs() <= 0.1
                && wheel.horiz_delta.abs() <= 0.1
                && wheel.vert_delta.abs() <= 0.1
            {
                let factor = (1.0022_f32).powf(scroll * 1.45);
                let anchor = ui.input(|i| i.pointer.hover_pos()).or(Some(rect.center()));
                self.zoom_by(factor, anchor, &ctx);
                animating = true;
            }
        }

        // Double-click toggles Fit <-> 100%.
        if response.double_clicked() {
            self.toggle_fit_or_actual(&ctx);
            animating = true;
        }

        // Direct 1:1 mouse drag to pan.
        if response.dragged_by(egui::PointerButton::Primary) {
            let delta = response.drag_delta();
            if delta != Vec2::ZERO {
                self.fit_mode = FitMode::Custom;
                self.zoom_anchor_screen = None;
                self.pan += delta;
                self.mark_svg_dirty();
                animating = true;
                ctx.request_repaint();
            }
            ui.set_cursor_icon(CursorIcon::Grabbing);
        }

        let painter = ui.painter_at(rect);

        if let Some(err) = &self.error {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("无法显示图片\n{}", err),
                egui::FontId::proportional(15.0),
                Color32::from_rgb(235, 110, 110),
            );
            return (0, false, false);
        }

        let Some(img) = &self.current_image else {
            if self.loading && self.loading_since.elapsed() > Duration::from_millis(80) {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "正在加载图片...",
                    egui::FontId::proportional(14.0),
                    if dark_mode {
                        Color32::from_gray(170)
                    } else {
                        Color32::from_gray(90)
                    },
                );
            }
            return (0, self.loading, false);
        };

        let (img_w, img_h) = img.dimensions();
        let (rot_w, rot_h) = self.rotated_dimensions();
        let disp_size = Vec2::new(rot_w * self.zoom, rot_h * self.zoom);
        let center = rect.center() + self.pan;
        let img_rect = Rect::from_center_size(center, disp_size);

        // Update hovered image pixel coordinate for scientific figure inspection.
        self.hover_pixel = ui.input(|i| i.pointer.hover_pos()).and_then(|p| {
            if img_rect.contains(p) && self.rotation_quarters == 0 {
                let px = ((p.x - img_rect.min.x) / self.zoom).floor() as i64;
                let py = ((p.y - img_rect.min.y) / self.zoom).floor() as i64;
                if px >= 0 && py >= 0 && (px as f32) < img_w && (py as f32) < img_h {
                    return Some((px as u32, py as u32));
                }
            }
            None
        });

        // Optional transparency checkerboard background (useful for transparent scientific PNG/SVGs).
        if self.show_checkerboard {
            paint_checkerboard(&painter, img_rect.intersect(rect), dark_mode);
        }

        // Paint active image payload.
        match &img.payload {
            DecodedPayload::Static { .. } => {
                if self.rotation_quarters == 0 {
                    for tile in &self.tiles {
                        let tx0 = img_rect.min.x + tile.x as f32 * self.zoom;
                        let ty0 = img_rect.min.y + tile.y as f32 * self.zoom;
                        let tx1 = tx0 + tile.w as f32 * self.zoom;
                        let ty1 = ty0 + tile.h as f32 * self.zoom;
                        let tile_rect = Rect::from_min_max(Pos2::new(tx0, ty0), Pos2::new(tx1, ty1));
                        if tile_rect.intersects(rect) {
                            painter.image(
                                tile.tex.id(),
                                tile_rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        }
                    }
                } else {
                    // Rotated drawing via rotated quad mesh.
                    for tile in &self.tiles {
                        paint_rotated_tile(
                            &painter,
                            tile,
                            img_w,
                            img_h,
                            center,
                            self.zoom,
                            self.rotation_quarters,
                        );
                    }
                }
            }
            DecodedPayload::AnimatedGif { .. } => {
                let idx = self.gif_frame_idx.min(self.gif_textures.len().saturating_sub(1));
                if let Some(tex) = self.gif_textures.get(idx) {
                    if self.rotation_quarters == 0 {
                        painter.image(
                            tex.id(),
                            img_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        let fake_tile = ImageTile {
                            x: 0,
                            y: 0,
                            w: img_w as u32,
                            h: img_h as u32,
                            tex: tex.clone(),
                        };
                        paint_rotated_tile(
                            &painter,
                            &fake_tile,
                            img_w,
                            img_h,
                            center,
                            self.zoom,
                            self.rotation_quarters,
                        );
                    }
                }
            }
            DecodedPayload::Svg {
                width,
                height: _,
                tree,
                base_w,
                base_h,
                ..
            } => {
                let ppp = ctx.pixels_per_point();
                let vis = img_rect.intersect(rect);
                let has_vis = vis.width() > 2.0
                    && vis.height() > 2.0
                    && img_rect.width() > 1.0
                    && img_rect.height() > 1.0;

                let (vis_norm, req_norm, target_pw, target_ph, target_dx, target_dy) = if has_vis {
                    let vu0 = ((vis.min.x - img_rect.min.x) / img_rect.width()).clamp(0.0, 1.0);
                    let vv0 = ((vis.min.y - img_rect.min.y) / img_rect.height()).clamp(0.0, 1.0);
                    let vu1 = ((vis.max.x - img_rect.min.x) / img_rect.width()).clamp(vu0 + 1e-6, 1.0);
                    let vv1 = ((vis.max.y - img_rect.min.y) / img_rect.height()).clamp(vv0 + 1e-6, 1.0);

                    // Add 12% overscan margin around the visible crop so small pans stay instant 120 FPS.
                    let pad_u = (vu1 - vu0) * 0.12;
                    let pad_v = (vv1 - vv0) * 0.12;
                    let ru0 = (vu0 - pad_u).max(0.0);
                    let rv0 = (vv0 - pad_v).max(0.0);
                    let ru1 = (vu1 + pad_u).min(1.0);
                    let rv1 = (vv1 + pad_v).min(1.0);

                    let mut pw_f = ((ru1 - ru0) * img_rect.width() * ppp).round().max(16.0);
                    let mut ph_f = ((rv1 - rv0) * img_rect.height() * ppp).round().max(16.0);
                    let max_side = pw_f.max(ph_f);
                    if max_side > SVG_PATCH_MAX_SIDE as f32 {
                        let s = SVG_PATCH_MAX_SIDE as f32 / max_side;
                        pw_f *= s;
                        ph_f *= s;
                    }
                    let pw = (pw_f.round() as u32).clamp(16, SVG_PATCH_MAX_SIDE);
                    let ph = (ph_f.round() as u32).clamp(16, SVG_PATCH_MAX_SIDE);
                    let tdx = pw as f32 / (ru1 - ru0).max(1e-6);
                    let tdy = ph as f32 / (rv1 - rv0).max(1e-6);
                    ([vu0, vv0, vu1, vv1], [ru0, rv0, ru1, rv1], pw, ph, tdx, tdy)
                } else {
                    ([0.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1.0, 1.0], 16, 16, 16.0, 16.0)
                };

                let patch_meta = self.svg_patch.as_ref().map(|p| {
                    (p.norm_crop, p.pixel_w, p.pixel_h, p.rotation_quarters)
                });
                let (patch_covers_vis, patch_stale) = if has_vis {
                    evaluate_svg_patch_state(
                        patch_meta,
                        vis_norm,
                        self.rotation_quarters,
                        target_dx,
                        target_dy,
                    )
                } else {
                    (false, false)
                };

                // Only paint fallback `base_tile` when the crisp vector patch does NOT fully cover `vis`!
                // Skipping `base_tile` when covered completely eliminates double-alpha halo blur on
                // transparent scientific SVGs (R ggplot2 / Matplotlib / Illustrator exports).
                if !patch_covers_vis {
                    if let Some(base_tile) = self.tiles.first() {
                        if self.rotation_quarters == 0 {
                            painter.image(
                                base_tile.tex.id(),
                                snap_rect_to_pixels(img_rect, ppp),
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else {
                            paint_rotated_tile(
                                &painter,
                                base_tile,
                                *base_w as f32,
                                *base_h as f32,
                                center,
                                self.zoom * (*width / (*base_w as f32)),
                                self.rotation_quarters,
                            );
                        }
                    }
                }

                // Paint the crisp screen-aligned vector patch (supports ALL 4 rotations 0°/90°/180°/270°!).
                if let Some(patch) = &self.svg_patch {
                    if patch.rotation_quarters == self.rotation_quarters {
                        let [pu0, pv0, pu1, pv1] = patch.norm_crop;
                        let px0 = img_rect.min.x + pu0 * img_rect.width();
                        let py0 = img_rect.min.y + pv0 * img_rect.height();
                        let px1 = img_rect.min.x + pu1 * img_rect.width();
                        let py1 = img_rect.min.y + pv1 * img_rect.height();
                        let patch_rect =
                            snap_rect_to_pixels(Rect::from_min_max(Pos2::new(px0, py0), Pos2::new(px1, py1)), ppp);
                        painter.image(
                            patch.tex.id(),
                            patch_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                }

                // Always keep an exact 1:1 physical-pixel vector patch synced to the viewport
                // across ALL zoom levels (FitWindow through 50,000%) and ALL 4 rotations.
                if has_vis {
                    let base_matches_exact = self.rotation_quarters == 0 && {
                        let rx = (target_dx / (*base_w as f32).max(1.0))
                            .max((*base_w as f32) / target_dx.max(1.0));
                        let ry = (target_dy / (*base_h as f32).max(1.0))
                            .max((*base_h as f32) / target_dy.max(1.0));
                        rx <= 1.03 && ry <= 1.03
                    };
                    let want_patch = !base_matches_exact && (patch_stale || self.svg_needs_refresh);
                    if want_patch {
                        let req_meta = self.svg_requested.map(|r| {
                            (r.norm_crop, r.pixel_w, r.pixel_h, r.rotation_quarters)
                        });
                        let (_, req_stale) = evaluate_svg_patch_state(
                            req_meta,
                            vis_norm,
                            self.rotation_quarters,
                            target_dx,
                            target_dy,
                        );
                        if req_stale {
                            let settled = !self.is_zoom_animating()
                                && self.svg_last_zoom_change.elapsed() >= Duration::from_millis(35);
                            let periodic_during_gesture =
                                self.svg_last_dispatch.elapsed() >= Duration::from_millis(120);
                            if settled || periodic_during_gesture {
                                self.svg_needs_refresh = false;
                                self.svg_last_dispatch = Instant::now();
                                self.svg_patch_seq = self.svg_patch_seq.wrapping_add(1);
                                let pid = self.svg_patch_seq;
                                self.svg_pending_patch_id = pid;
                                self.active_svg_patch_id.store(pid, Ordering::Release);
                                self.svg_requested = Some(RequestedSvgPatch {
                                    norm_crop: req_norm,
                                    rotation_quarters: self.rotation_quarters,
                                    pixel_w: target_pw,
                                    pixel_h: target_ph,
                                });
                                let _ = self.job_tx.send(DecodeJob::RenderSvgPatch {
                                    gen_id: self.current_gen,
                                    patch_id: pid,
                                    tree: Arc::clone(tree),
                                    norm_crop: req_norm,
                                    rotation_quarters: self.rotation_quarters,
                                    pixel_w: target_pw,
                                    pixel_h: target_ph,
                                });
                            } else {
                                ctx.request_repaint_after(Duration::from_millis(40));
                            }
                        }
                    } else if self.svg_needs_refresh {
                        self.svg_needs_refresh = false;
                    }
                }
            }
        }

        // Subtle ImageGlass-inspired hover left/right navigation arrows (never interfere with drag).
        if self.siblings.len() > 1 && !response.dragged() {
            if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                let left_zone = Rect::from_min_max(
                    Pos2::new(rect.min.x, rect.min.y + 40.0),
                    Pos2::new(rect.min.x + 88.0, rect.max.y - 40.0),
                );
                let right_zone = Rect::from_min_max(
                    Pos2::new(rect.max.x - 88.0, rect.min.y + 40.0),
                    Pos2::new(rect.max.x, rect.max.y - 40.0),
                );
                if left_zone.contains(pos) {
                    let btn_rect = Rect::from_center_size(
                        Pos2::new(rect.min.x + 34.0, rect.center().y),
                        Vec2::splat(40.0),
                    );
                    if paint_nav_button(ui, btn_rect, "‹", dark_mode) {
                        nav_delta = -1;
                    }
                } else if right_zone.contains(pos) {
                    let btn_rect = Rect::from_center_size(
                        Pos2::new(rect.max.x - 34.0, rect.center().y),
                        Vec2::splat(40.0),
                    );
                    if paint_nav_button(ui, btn_rect, "›", dark_mode) {
                        nav_delta = 1;
                    }
                }
            }
        }

        let is_target_image = img.path == self.current_path;
        let first_paint = is_target_image && !self.has_rendered_content;
        if is_target_image {
            self.has_rendered_content = true;
        }
        (nav_delta, animating, first_paint)
    }
}

fn paint_nav_button(ui: &mut Ui, rect: Rect, glyph: &str, dark_mode: bool) -> bool {
    let resp = ui.interact(rect, ui.scope_id().with(glyph), Sense::click());
    let bg = if resp.hovered() {
        if dark_mode {
            Color32::from_rgba_unmultiplied(45, 50, 60, 220)
        } else {
            Color32::from_rgba_unmultiplied(240, 243, 248, 230)
        }
    } else if dark_mode {
        Color32::from_rgba_unmultiplied(24, 27, 34, 175)
    } else {
        Color32::from_rgba_unmultiplied(250, 250, 252, 185)
    };
    let fg = if dark_mode {
        Color32::from_gray(235)
    } else {
        Color32::from_gray(40)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(20),
        bg,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(140, 150, 165, 90)),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center() - Vec2::new(0.0, 2.0),
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(26.0),
        fg,
    );
    if resp.hovered() {
        ui.set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn paint_checkerboard(painter: &egui::Painter, rect: Rect, dark_mode: bool) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let cell = 12.0_f32;
    let c1 = if dark_mode {
        Color32::from_rgb(42, 45, 52)
    } else {
        Color32::from_rgb(232, 235, 240)
    };
    let c2 = if dark_mode {
        Color32::from_rgb(56, 60, 68)
    } else {
        Color32::from_rgb(252, 253, 255)
    };
    painter.rect_filled(rect, 0.0, c1);
    let cols = (rect.width() / cell).ceil() as i32;
    let rows = (rect.height() / cell).ceil() as i32;
    for r in 0..rows {
        let y0 = rect.min.y + r as f32 * cell;
        let y1 = (y0 + cell).min(rect.max.y);
        for c in ((r & 1)..cols).step_by(2) {
            let x0 = rect.min.x + c as f32 * cell;
            let x1 = (x0 + cell).min(rect.max.x);
            painter.rect_filled(Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1)), 0.0, c2);
        }
    }
}

fn paint_rotated_tile(
    painter: &egui::Painter,
    tile: &ImageTile,
    full_w: f32,
    full_h: f32,
    center: Pos2,
    zoom: f32,
    rotation_quarters: u8,
) {
    let half_w = full_w * 0.5;
    let half_h = full_h * 0.5;
    let corners_local = [
        Vec2::new(tile.x as f32 - half_w, tile.y as f32 - half_h),
        Vec2::new((tile.x + tile.w) as f32 - half_w, tile.y as f32 - half_h),
        Vec2::new(
            (tile.x + tile.w) as f32 - half_w,
            (tile.y + tile.h) as f32 - half_h,
        ),
        Vec2::new(tile.x as f32 - half_w, (tile.y + tile.h) as f32 - half_h),
    ];
    let uvs = [
        Pos2::new(0.0, 0.0),
        Pos2::new(1.0, 0.0),
        Pos2::new(1.0, 1.0),
        Pos2::new(0.0, 1.0),
    ];

    let rot = |v: Vec2| -> Vec2 {
        match rotation_quarters % 4 {
            1 => Vec2::new(-v.y, v.x),
            2 => Vec2::new(-v.x, -v.y),
            3 => Vec2::new(v.y, -v.x),
            _ => v,
        }
    };

    let mut mesh = egui::Mesh::with_texture(tile.tex.id());
    for i in 0..4 {
        let p = center + rot(corners_local[i]) * zoom;
        mesh.vertices.push(egui::epaint::Vertex {
            pos: p,
            uv: uvs[i],
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_patch_density_invalidates_when_zooming_in_at_same_viewport_size() {
        // Simulates viewport 1500x1000 px at 300% zoom (covering [0.2..0.6, 0.2..0.6] of SVG)
        // followed by zooming in 5x to 1500% zoom (viewport STILL 1500x1000 px, covering [0.36..0.44]).
        let old_patch = ([0.2_f32, 0.2, 0.6, 0.6], 1500u32, 1000u32, 0u8);
        let new_vis = [0.36_f32, 0.36, 0.44, 0.44];
        let target_density_x = 1500.0 / (0.44 - 0.36); // 18750 px per SVG width
        let target_density_y = 1000.0 / (0.44 - 0.36); // 12500 px per SVG height
        let (covers, needs_rerender) =
            evaluate_svg_patch_state(Some(old_patch), new_vis, 0, target_density_x, target_density_y);
        assert!(covers, "Old patch geometrically encloses smaller zoomed crop");
        assert!(
            needs_rerender,
            "Must trigger vector re-render when zooming in 5x at same viewport size!"
        );

        // Rotating must also invalidate immediately.
        let (covers_rot, needs_rot) =
            evaluate_svg_patch_state(Some(old_patch), [0.25, 0.25, 0.55, 0.55], 1, 3750.0, 2500.0);
        assert!(!covers_rot);
        assert!(needs_rot);
    }

    #[test]
    fn svg_vector_crop_stays_crisp_at_extreme_zoom_and_all_rotations() {
        let svg_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_assets/chart.svg");
        if !svg_path.exists() {
            return;
        }
        let bytes = std::fs::read(&svg_path).unwrap();
        let mut opt = resvg::usvg::Options::default();
        opt.fontdb = Arc::clone(svg_fontdb());
        let tree = resvg::usvg::Tree::from_data(&bytes, &opt).unwrap();

        // Circle at (340, 240) r=14 in 800x500 -> normalized (0.425, 0.48), bright red #ef4444.
        // Zoomed ~200x (20,000%): tiny 0.005 crop right around circle must show crisp red pixels across all 4 rotations!
        for rot in 0..4u8 {
            let (cu, cv) = match rot {
                0 => (0.425_f32, 0.48_f32),
                1 => (1.0 - 0.48_f32, 0.425_f32),
                2 => (1.0 - 0.425_f32, 1.0 - 0.48_f32),
                _ => (0.48_f32, 1.0 - 0.425_f32),
            };
            for span in [0.04_f32, 0.005_f32] {
                let crop = [
                    (cu - span * 0.5).clamp(0.0, 0.99),
                    (cv - span * 0.5).clamp(0.0, 0.99),
                    (cu + span * 0.5).clamp(0.01, 1.0),
                    (cv + span * 0.5).clamp(0.01, 1.0),
                ];
                let rgba = render_svg_norm_crop(&tree, crop, rot, 256, 256)
                    .expect("render extreme SVG crop");
                let red_pixels = rgba
                    .chunks_exact(4)
                    .filter(|px| px[0] > 200 && px[1] < 120 && px[2] < 120 && px[3] > 200)
                    .count();
                assert!(
                    red_pixels > 5000,
                    "Expected crisp red circle pixels at rot={rot} span={span}, found {red_pixels}"
                );
            }
        }
    }
}
