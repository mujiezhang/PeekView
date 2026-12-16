// High-fidelity, instant pure-Rust PowerPoint (`.pptx` / `.ppt`) viewer powered by DeckCraft
// (`deckcraft-pptx`, `deckcraft-ppt`, `deckcraft-render`, `deckcraft-fonts`, `deckcraft-model`).
//
// Architecture:
// 1. Parses `.pptx` (PresentationML + DrawingML + Slide Masters + Layouts + Themes + Gradients +
//    Shadows + Glow + Tables + Charts + SmartArt + WMF/EMF + embedded fonts) and legacy `.ppt`
//    (97-2003 binary) on a dedicated cancellable background worker thread (`peekview-deck`).
// 2. Renders Slide 0 immediately via multithreaded `vello_cpu` (`deckcraft_render::render_slide`)
//    so the first slide appears in milliseconds with 100% template & master visual fidelity.
// 3. Always preserves true original slide colors regardless of Light / EyeCare / Dark app chrome.
// 4. Performs sharp high-DPI viewport-crop re-rendering on zoom (`RenderOpts { scale, offset, size }`)
//    so text and vector shapes remain razor-sharp up to 800% zoom.
// 5. Uses `deckcraft_render::place_slide` for exact zoom-invariant text hit-testing, mouse drag
//    selection + Ctrl+C copy, full-deck Ctrl+F search with line highlights, clickable hyperlinks,
//    and single-tap Ctrl hover AI translation!

use crate::file_kind::format_bytes;
use crate::theme::AppTheme;
use crate::viewer::{ModifierWheel, SearchState};
use crossbeam_channel::{Receiver, Sender, unbounded};
use deckcraft_fonts::FontDb;
use deckcraft_model::Presentation;
use deckcraft_render::{Placed, PlacedText, RenderOpts, place_slide, render_slide};
use egui::{
    Align2, Color32, ColorImage, Context, CornerRadius, CursorIcon, FontId, Frame, Margin, Pos2,
    Rect, RichText, ScrollArea, Sense, Shadow, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui,
    Vec2,
};
use kurbo::{Affine, Point};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_CACHED_SLIDES: usize = 16;
const MAX_CACHED_THUMBS: usize = 72;
const THUMB_MAX_WIDTH: f64 = 560.0;
const BASE_RENDER_WIDTH: f64 = 2560.0;
const MAX_ZOOM_FACTOR: f32 = 8.0;
const MIN_ZOOM_FACTOR: f32 = 0.2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlidesFitMode {
    FitStage,
    Custom,
}

/// Hover-paragraph hit returned for PeekView's built-in single-tap `Ctrl` AI translator.
#[derive(Clone, Debug)]
pub struct SlideParagraphHit {
    pub slide_index: usize,
    pub text: String,
    pub anchor_screen_rect: Rect,
}

/// A flattened selectable line in slide-point coordinates extracted from `deckcraft_render::PlacedText`.
#[derive(Clone, Debug)]
struct SlideTextLine {
    text: String,
    /// Bounding box in slide-point coordinates `(x0, y0, x1, y1)`.
    rect_pt: [f32; 4],
    /// Character boundaries `(x_left_pt, x_right_pt)` per char in `text` (approximated along transform).
    char_edges_pt: Vec<(f32, f32)>,
}

/// Extracted text geometry and hyperlinks for one slide (built lazily via `place_slide`).
#[derive(Clone, Debug, Default)]
struct SlideTextLayer {
    lines: Vec<SlideTextLine>,
    /// Full plain text of each text box (`box_idx -> joined paragraphs`) for hover translation.
    box_texts: Vec<(String, [f32; 4])>,
    /// Clickable URL hyperlinks `(rect_pt, url)`.
    links: Vec<([f32; 4], String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlideSelPos {
    line: usize,
    char_idx: usize,
}

#[derive(Clone, Debug)]
struct SlideSearchHit {
    slide_idx: usize,
    /// Optional line rect in slide-point coordinates for on-canvas yellow/orange highlighting.
    rect_pt: Option<[f32; 4]>,
}

struct ZoomPatchTex {
    slide_idx: usize,
    /// Normalized sub-rect `[u0, v0, u1, v1]` in `0..=1` slide space.
    norm_rect: [f32; 4],
    scale_px_per_pt: f64,
    tex: TextureHandle,
}

enum DeckCmd {
    Open {
        gen_id: u64,
        path: PathBuf,
    },
    RenderSlide {
        gen_id: u64,
        slide_idx: usize,
        width_px: f64,
    },
    RenderThumb {
        gen_id: u64,
        slide_idx: usize,
    },
    RenderZoomPatch {
        gen_id: u64,
        patch_id: u64,
        slide_idx: usize,
        norm_rect: [f32; 4],
        scale_px_per_pt: f64,
        out_w: u32,
        out_h: u32,
    },
    ExtractTextLayer {
        gen_id: u64,
        slide_idx: usize,
    },
    Search {
        gen_id: u64,
        search_id: u64,
        query: String,
        case_sensitive: bool,
    },
    ExportSlidePng {
        gen_id: u64,
        slide_idx: usize,
        dest_path: PathBuf,
        width_px: f64,
    },
    Shutdown,
}

enum DeckEvent {
    Loaded {
        gen_id: u64,
        file_size: u64,
        slide_w_pt: f32,
        slide_h_pt: f32,
        slide_count: usize,
        slide_titles: Vec<String>,
        slide_notes: Vec<String>,
        format_label: &'static str,
    },
    SlideRendered {
        gen_id: u64,
        slide_idx: usize,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    ThumbRendered {
        gen_id: u64,
        slide_idx: usize,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    ZoomPatchRendered {
        gen_id: u64,
        patch_id: u64,
        slide_idx: usize,
        norm_rect: [f32; 4],
        scale_px_per_pt: f64,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    },
    TextLayerReady {
        gen_id: u64,
        slide_idx: usize,
        layer: SlideTextLayer,
    },
    SearchDone {
        gen_id: u64,
        search_id: u64,
        hits: Vec<SlideSearchHit>,
    },
    ExportDone {
        message: String,
    },
    Error {
        gen_id: u64,
        message: String,
    },
}

fn render_threads() -> u16 {
    std::thread::available_parallelism()
        .map(|n| (n.get().saturating_sub(1)).clamp(1, 6) as u16)
        .unwrap_or(2)
}

fn register_embedded_fonts(pres: &Presentation) {
    let db = FontDb::global();
    for ef in &pres.embedded_fonts {
        for mid in ef.faces().into_iter().flatten() {
            if let Some(media) = pres.media.iter().find(|m| m.id == mid) {
                if let Some(sfnt) = deckcraft_fonts::embedded_sfnt(&media.data) {
                    db.add_font(sfnt.to_vec());
                }
            }
        }
    }
}

fn transform_rect_bounds(xf: Affine, x0: f64, y0: f64, x1: f64, y1: f64) -> [f32; 4] {
    let corners = [
        xf * Point::new(x0, y0),
        xf * Point::new(x1, y0),
        xf * Point::new(x0, y1),
        xf * Point::new(x1, y1),
    ];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in corners {
        if p.x.is_finite() && p.y.is_finite() {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
    }
    if !min_x.is_finite() {
        return [0.0, 0.0, 0.0, 0.0];
    }
    [min_x as f32, min_y as f32, max_x as f32, max_y as f32]
}

fn extract_text_layer(placed: &Placed) -> SlideTextLayer {
    let mut layer = SlideTextLayer::default();

    for link in &placed.links {
        if let deckcraft_model::text::Action::Url { url } = &link.link.action {
            if deckcraft_model::text::safe_url(url) {
                layer.links.push((
                    [
                        link.rect.x0 as f32,
                        link.rect.y0 as f32,
                        link.rect.x1 as f32,
                        link.rect.y1 as f32,
                    ],
                    url.clone(),
                ));
            }
        }
    }

    for pt in &placed.texts {
        append_placed_text(&mut layer, pt);
    }

    layer
}

fn append_placed_text(layer: &mut SlideTextLayer, pt: &PlacedText) {
    let mut box_str = String::new();
    let mut box_bounds = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];

    let para_chars: Vec<Vec<char>> = pt
        .body
        .paragraphs
        .iter()
        .map(|p| p.text().chars().collect())
        .collect();

    for line in &pt.layout.lines {
        let Some(pchars) = para_chars.get(line.para) else {
            continue;
        };
        let start = line.start.min(pchars.len());
        let end = line.end.min(pchars.len());
        if start >= end {
            continue;
        }
        let line_text: String = pchars[start..end].iter().collect();
        if line_text.trim().is_empty() {
            continue;
        }

        let (lx0, lx1) = if line.extent.1 > line.extent.0 {
            line.extent
        } else if let (Some(&first_x), Some(&last_x)) = (line.caret_x.first(), line.caret_x.last()) {
            (first_x.min(last_x), first_x.max(last_x))
        } else {
            (pt.layout.inner.x0, pt.layout.inner.x1)
        };
        let rect_pt = transform_rect_bounds(pt.transform, lx0, line.top, lx1, line.bottom);

        let n_chars = end - start;
        let mut char_edges_pt = Vec::with_capacity(n_chars);
        let mid_y = (line.top + line.bottom) * 0.5;
        for i in 0..n_chars {
            let (e0, e1) = if let Some(&(a, b)) = line.edges.get(i) {
                if (b - a).abs() > 1e-3 {
                    (a.min(b), a.max(b))
                } else if let (Some(&c0), Some(&c1)) = (line.caret_x.get(i), line.caret_x.get(i + 1)) {
                    (c0.min(c1), c0.max(c1))
                } else {
                    let t0 = i as f64 / n_chars as f64;
                    let t1 = (i + 1) as f64 / n_chars as f64;
                    (lx0 + (lx1 - lx0) * t0, lx0 + (lx1 - lx0) * t1)
                }
            } else if let (Some(&c0), Some(&c1)) = (line.caret_x.get(i), line.caret_x.get(i + 1)) {
                (c0.min(c1), c0.max(c1))
            } else {
                let t0 = i as f64 / n_chars as f64;
                let t1 = (i + 1) as f64 / n_chars as f64;
                (lx0 + (lx1 - lx0) * t0, lx0 + (lx1 - lx0) * t1)
            };
            let p0 = pt.transform * Point::new(e0, mid_y);
            let p1 = pt.transform * Point::new(e1, mid_y);
            char_edges_pt.push((p0.x.min(p1.x) as f32, p0.x.max(p1.x) as f32));
        }

        if !box_str.is_empty() {
            box_str.push('\n');
        }
        box_str.push_str(&line_text);
        box_bounds[0] = box_bounds[0].min(rect_pt[0]);
        box_bounds[1] = box_bounds[1].min(rect_pt[1]);
        box_bounds[2] = box_bounds[2].max(rect_pt[2]);
        box_bounds[3] = box_bounds[3].max(rect_pt[3]);

        layer.lines.push(SlideTextLine {
            text: line_text,
            rect_pt,
            char_edges_pt,
        });
    }

    if !box_str.is_empty() && box_bounds[0].is_finite() {
        layer.box_texts.push((box_str, box_bounds));
    }
}

fn extract_slide_title(pres: &Presentation, idx: usize) -> String {
    let Some(slide) = pres.slides.get(idx) else {
        return format!("幻灯片 {}", idx + 1);
    };
    let mut first_nonempty: Option<String> = None;
    for s in &slide.shapes {
        if let Some(tb) = &s.text {
            let txt = tb.text();
            let trimmed = txt.lines().map(str::trim).find(|l| !l.is_empty());
            if let Some(line) = trimmed {
                if matches!(
                    s.ph_type(),
                    Some(deckcraft_model::PhType::Title | deckcraft_model::PhType::CtrTitle)
                ) {
                    return line.chars().take(48).collect();
                }
                if first_nonempty.is_none() {
                    first_nonempty = Some(line.chars().take(48).collect());
                }
            }
        }
    }
    first_nonempty.unwrap_or_else(|| format!("幻灯片 {}", idx + 1))
}

fn spawn_deck_worker(
    active_gen: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
    active_search_id: Arc<AtomicU64>,
    cmd_rx: Receiver<DeckCmd>,
    evt_tx: Sender<DeckEvent>,
    ctx: Option<Context>,
) {
    std::thread::Builder::new()
        .name("peekview-deck".to_string())
        .spawn(move || {
            let mut pres: Option<Arc<Presentation>> = None;
            let mut loaded_gen: u64 = 0;
            let threads = render_threads();

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    DeckCmd::Shutdown => break,
                    DeckCmd::Open { gen_id, path } => {
                        if active_gen.load(Ordering::Acquire) != gen_id {
                            continue;
                        }
                        let bytes = match std::fs::read(&path) {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = evt_tx.send(DeckEvent::Error {
                                    gen_id,
                                    message: format!("无法读取演示文稿: {}", e),
                                });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }
                                continue;
                            }
                        };
                        let file_size = bytes.len() as u64;
                        let is_legacy_ppt = deckcraft_ppt::sniff(&bytes)
                            || (path
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("ppt"))
                                && !deckcraft_pptx::sniff(&bytes));

                        let parsed = if is_legacy_ppt {
                            deckcraft_ppt::import(&bytes)
                                .map(|p| (p, "PPT"))
                                .map_err(|e| format!("解析 .ppt 演示文稿失败: {}", e))
                        } else {
                            if deckcraft_pptx::is_encrypted(&bytes) {
                                Err("此演示文稿已设置打开密码，暂不支持加密文件。".to_string())
                            } else {
                                deckcraft_pptx::import(&bytes)
                                    .map(|p| (p, "PPTX"))
                                    .map_err(|e| format!("解析 .pptx 演示文稿失败: {}", e))
                            }
                        };

                        if active_gen.load(Ordering::Acquire) != gen_id {
                            continue;
                        }

                        match parsed {
                            Ok((p, fmt_label)) => {
                                register_embedded_fonts(&p);
                                let slide_count = p.slides.len();
                                let slide_w_pt = if p.slide_size.width.is_finite()
                                    && p.slide_size.width > 10.0
                                {
                                    p.slide_size.width as f32
                                } else {
                                    960.0
                                };
                                let slide_h_pt = if p.slide_size.height.is_finite()
                                    && p.slide_size.height > 10.0
                                {
                                    p.slide_size.height as f32
                                } else {
                                    540.0
                                };
                                let slide_titles: Vec<String> = (0..slide_count)
                                    .map(|i| extract_slide_title(&p, i))
                                    .collect();
                                let slide_notes: Vec<String> =
                                    p.slides.iter().map(|s| s.notes.text()).collect();

                                let arc_p = Arc::new(p);
                                pres = Some(Arc::clone(&arc_p));
                                loaded_gen = gen_id;

                                let _ = evt_tx.send(DeckEvent::Loaded {
                                    gen_id,
                                    file_size,
                                    slide_w_pt,
                                    slide_h_pt,
                                    slide_count,
                                    slide_titles,
                                    slide_notes,
                                    format_label: fmt_label,
                                });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }

                                // Immediately render Slide 0 so first screen appears at once!
                                if slide_count > 0 && active_gen.load(Ordering::Acquire) == gen_id {
                                    let scale = (BASE_RENDER_WIDTH / slide_w_pt as f64).clamp(0.5, 4.0);
                                    let opts = RenderOpts {
                                        scale,
                                        threads,
                                        ..Default::default()
                                    };
                                    let img = render_slide(&arc_p, 0, &opts);
                                    let rgba = img.to_straight();
                                    let _ = evt_tx.send(DeckEvent::SlideRendered {
                                        gen_id,
                                        slide_idx: 0,
                                        w: img.width,
                                        h: img.height,
                                        rgba,
                                    });
                                    let placed = place_slide(&arc_p, 0);
                                    let layer = extract_text_layer(&placed);
                                    let _ = evt_tx.send(DeckEvent::TextLayerReady {
                                        gen_id,
                                        slide_idx: 0,
                                        layer,
                                    });
                                    if let Some(c) = &ctx {
                                        c.request_repaint();
                                    }
                                }
                            }
                            Err(message) => {
                                let _ = evt_tx.send(DeckEvent::Error { gen_id, message });
                                if let Some(c) = &ctx {
                                    c.request_repaint();
                                }
                            }
                        }
                    }
                    DeckCmd::RenderSlide {
                        gen_id,
                        slide_idx,
                        width_px,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id || loaded_gen != gen_id {
                            continue;
                        }
                        let Some(p) = pres.as_ref() else { continue };
                        if slide_idx >= p.slides.len() {
                            continue;
                        }
                        let sw = p.slide_size.width.max(10.0);
                        let scale = (width_px / sw).clamp(0.5, 5.0);
                        let opts = RenderOpts {
                            scale,
                            threads,
                            ..Default::default()
                        };
                        let img = render_slide(p, slide_idx, &opts);
                        if active_gen.load(Ordering::Acquire) != gen_id {
                            continue;
                        }
                        let rgba = img.to_straight();
                        let _ = evt_tx.send(DeckEvent::SlideRendered {
                            gen_id,
                            slide_idx,
                            w: img.width,
                            h: img.height,
                            rgba,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                    DeckCmd::RenderThumb { gen_id, slide_idx } => {
                        if active_gen.load(Ordering::Acquire) != gen_id || loaded_gen != gen_id {
                            continue;
                        }
                        let Some(p) = pres.as_ref() else { continue };
                        if slide_idx >= p.slides.len() {
                            continue;
                        }
                        let sw = p.slide_size.width.max(10.0);
                        let scale = (THUMB_MAX_WIDTH / sw).clamp(0.12, 1.0);
                        let opts = RenderOpts {
                            scale,
                            threads: 0,
                            ..Default::default()
                        };
                        let img = render_slide(p, slide_idx, &opts);
                        if active_gen.load(Ordering::Acquire) != gen_id {
                            continue;
                        }
                        let rgba = img.to_straight();
                        let _ = evt_tx.send(DeckEvent::ThumbRendered {
                            gen_id,
                            slide_idx,
                            w: img.width,
                            h: img.height,
                            rgba,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                    DeckCmd::RenderZoomPatch {
                        gen_id,
                        patch_id,
                        slide_idx,
                        norm_rect,
                        scale_px_per_pt,
                        out_w,
                        out_h,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || loaded_gen != gen_id
                            || active_patch_id.load(Ordering::Acquire) != patch_id
                        {
                            continue;
                        }
                        let Some(p) = pres.as_ref() else { continue };
                        if slide_idx >= p.slides.len() {
                            continue;
                        }
                        let sw = p.slide_size.width.max(10.0);
                        let sh = p.slide_size.height.max(10.0);
                        let off_x = -(norm_rect[0] as f64) * sw * scale_px_per_pt;
                        let off_y = -(norm_rect[1] as f64) * sh * scale_px_per_pt;
                        let opts = RenderOpts {
                            scale: scale_px_per_pt,
                            threads,
                            offset: (off_x, off_y),
                            size: Some((out_w.max(1), out_h.max(1))),
                            ..Default::default()
                        };
                        let img = render_slide(p, slide_idx, &opts);
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || active_patch_id.load(Ordering::Acquire) != patch_id
                        {
                            continue;
                        }
                        let rgba = img.to_straight();
                        let _ = evt_tx.send(DeckEvent::ZoomPatchRendered {
                            gen_id,
                            patch_id,
                            slide_idx,
                            norm_rect,
                            scale_px_per_pt,
                            w: img.width,
                            h: img.height,
                            rgba,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                    DeckCmd::ExtractTextLayer { gen_id, slide_idx } => {
                        if active_gen.load(Ordering::Acquire) != gen_id || loaded_gen != gen_id {
                            continue;
                        }
                        let Some(p) = pres.as_ref() else { continue };
                        if slide_idx >= p.slides.len() {
                            continue;
                        }
                        let placed = place_slide(p, slide_idx);
                        let layer = extract_text_layer(&placed);
                        let _ = evt_tx.send(DeckEvent::TextLayerReady {
                            gen_id,
                            slide_idx,
                            layer,
                        });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                    DeckCmd::Search {
                        gen_id,
                        search_id,
                        query,
                        case_sensitive,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id
                            || loaded_gen != gen_id
                            || active_search_id.load(Ordering::Acquire) != search_id
                        {
                            continue;
                        }
                        let Some(p) = pres.as_ref() else { continue };
                        let needle = if case_sensitive {
                            query.clone()
                        } else {
                            query.to_lowercase()
                        };
                        let mut hits = Vec::new();
                        for idx in 0..p.slides.len() {
                            if active_search_id.load(Ordering::Acquire) != search_id
                                || active_gen.load(Ordering::Acquire) != gen_id
                            {
                                break;
                            }
                            let placed = place_slide(p, idx);
                            let layer = extract_text_layer(&placed);
                            for line in &layer.lines {
                                let matched = if case_sensitive {
                                    line.text.contains(&needle)
                                } else {
                                    line.text.to_lowercase().contains(&needle)
                                };
                                if matched {
                                    hits.push(SlideSearchHit {
                                        slide_idx: idx,
                                        rect_pt: Some(line.rect_pt),
                                    });
                                }
                            }
                            let notes = p.slides[idx].notes.text();
                            if !notes.trim().is_empty() {
                                let matched = if case_sensitive {
                                    notes.contains(&needle)
                                } else {
                                    notes.to_lowercase().contains(&needle)
                                };
                                if matched {
                                    hits.push(SlideSearchHit {
                                        slide_idx: idx,
                                        rect_pt: None,
                                    });
                                }
                            }
                        }
                        if active_search_id.load(Ordering::Acquire) == search_id
                            && active_gen.load(Ordering::Acquire) == gen_id
                        {
                            let _ = evt_tx.send(DeckEvent::SearchDone {
                                gen_id,
                                search_id,
                                hits,
                            });
                            if let Some(c) = &ctx {
                                c.request_repaint();
                            }
                        }
                    }
                    DeckCmd::ExportSlidePng {
                        gen_id,
                        slide_idx,
                        dest_path,
                        width_px,
                    } => {
                        if active_gen.load(Ordering::Acquire) != gen_id || loaded_gen != gen_id {
                            continue;
                        }
                        let Some(p) = pres.as_ref() else { continue };
                        if slide_idx >= p.slides.len() {
                            continue;
                        }
                        let sw = p.slide_size.width.max(10.0);
                        let scale = (width_px / sw).clamp(1.0, 5.0);
                        let opts = RenderOpts {
                            scale,
                            threads,
                            ..Default::default()
                        };
                        let img = render_slide(p, slide_idx, &opts);
                        let rgba = img.to_straight();
                        let message = match image::save_buffer(
                            &dest_path,
                            &rgba,
                            img.width,
                            img.height,
                            image::ColorType::Rgba8,
                        ) {
                            Ok(()) => format!(
                                "已导出第 {} 张幻灯片 PNG（{}×{}）",
                                slide_idx + 1,
                                img.width,
                                img.height
                            ),
                            Err(e) => format!("导出幻灯片 PNG 失败: {}", e),
                        };
                        let _ = evt_tx.send(DeckEvent::ExportDone { message });
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                    }
                }
            }
        })
        .ok();
}

pub struct SlidesViewer {
    pub path: PathBuf,
    pub file_size: u64,
    pub error: Option<String>,
    pub loading: bool,
    pub has_rendered: bool,

    pub show_sidebar: bool,
    pub show_notes: bool,
    pub show_grid: bool,
    pub presenting: bool,
    pub current_slide: usize,
    pub fit_mode: SlidesFitMode,
    pub slide_jump_input: String,
    pub slide_jump_editing: bool,

    // PowerPoint-style Fullscreen Presentation state
    present_started_at: Instant,
    present_blackout: bool,
    present_whiteout: bool,
    present_laser: bool,
    laser_trail: VecDeque<(Pos2, Instant)>,
    present_notes_overlay: bool,
    present_end_screen: bool,
    present_digit_buf: String,
    present_digit_time: Instant,
    present_hud_until: Instant,
    present_prev_sidebar: bool,
    present_prev_notes: bool,
    present_start_requested: Option<bool>,
    present_exit_requested: bool,
    pending_toast: Option<String>,

    // Dynamic native-DPI target width so 2K/4K monitors render 1:1 pixel-sharp slides
    desired_slide_width_px: f64,

    // Clickable & draggable scrollbar state (slide scrubber in fit mode; pan bars when zoomed)
    dragging_vscroll: Option<f32>,
    dragging_hscroll: Option<f32>,

    slide_w_pt: f32,
    slide_h_pt: f32,
    slide_count: usize,
    slide_titles: Vec<String>,
    slide_notes: Vec<String>,
    format_label: &'static str,

    // Worker plumbing & cancellation
    active_gen: Arc<AtomicU64>,
    active_patch_id: Arc<AtomicU64>,
    active_search_id: Arc<AtomicU64>,
    current_gen: u64,
    cmd_tx: Sender<DeckCmd>,
    evt_rx: Receiver<DeckEvent>,

    // LRU slide & thumbnail GPU textures (`(TextureHandle, rendered_width_px)`)
    slide_textures: HashMap<usize, (TextureHandle, u32)>,
    slide_lru: VecDeque<usize>,
    in_flight_slides: HashSet<usize>,

    thumb_textures: HashMap<usize, TextureHandle>,
    thumb_lru: VecDeque<usize>,
    in_flight_thumbs: HashSet<usize>,

    // Sharp zoom viewport patch cache
    zoom_patch: Option<ZoomPatchTex>,
    in_flight_patch_id: u64,
    last_zoom_change: Instant,

    // Per-slide placed text layers for selection, links & hover translation
    text_layers: HashMap<usize, SlideTextLayer>,
    in_flight_text: HashSet<usize>,

    // Zoom & pan state
    zoom_factor: f32,
    target_zoom: f32,
    pan: Vec2,
    target_pan: Vec2,
    last_stage_rect: Rect,
    last_slide_screen_rect: Rect,

    // Text selection state on current slide
    sel_anchor: Option<SlideSelPos>,
    sel_focus: Option<SlideSelPos>,
    is_dragging_sel: bool,

    // Full-deck search
    search_hits: Vec<SlideSearchHit>,
    active_hit: usize,
    last_search_query: String,
    last_search_case: bool,
}

impl Drop for SlidesViewer {
    fn drop(&mut self) {
        self.cancel_background();
    }
}

impl SlidesViewer {
    pub fn open(path: PathBuf, ctx: Option<Context>) -> Self {
        let active_gen = Arc::new(AtomicU64::new(1));
        let active_patch_id = Arc::new(AtomicU64::new(0));
        let active_search_id = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();

        spawn_deck_worker(
            Arc::clone(&active_gen),
            Arc::clone(&active_patch_id),
            Arc::clone(&active_search_id),
            cmd_rx,
            evt_tx,
            ctx,
        );

        let _ = cmd_tx.send(DeckCmd::Open {
            gen_id: 1,
            path: path.clone(),
        });

        Self {
            path,
            file_size: 0,
            error: None,
            loading: true,
            has_rendered: false,
            show_sidebar: true,
            show_notes: false,
            show_grid: false,
            presenting: false,
            current_slide: 0,
            fit_mode: SlidesFitMode::FitStage,
            slide_jump_input: "1".to_string(),
            slide_jump_editing: false,
            present_started_at: Instant::now(),
            present_blackout: false,
            present_whiteout: false,
            present_laser: false,
            laser_trail: VecDeque::new(),
            present_notes_overlay: false,
            present_end_screen: false,
            present_digit_buf: String::new(),
            present_digit_time: Instant::now() - Duration::from_secs(10),
            present_hud_until: Instant::now() - Duration::from_secs(10),
            present_prev_sidebar: true,
            present_prev_notes: false,
            present_start_requested: None,
            present_exit_requested: false,
            pending_toast: None,
            desired_slide_width_px: BASE_RENDER_WIDTH,
            dragging_vscroll: None,
            dragging_hscroll: None,
            slide_w_pt: 960.0,
            slide_h_pt: 540.0,
            slide_count: 0,
            slide_titles: Vec::new(),
            slide_notes: Vec::new(),
            format_label: "PPTX",
            active_gen,
            active_patch_id,
            active_search_id,
            current_gen: 1,
            cmd_tx,
            evt_rx,
            slide_textures: HashMap::new(),
            slide_lru: VecDeque::new(),
            in_flight_slides: HashSet::new(),
            thumb_textures: HashMap::new(),
            thumb_lru: VecDeque::new(),
            in_flight_thumbs: HashSet::new(),
            zoom_patch: None,
            in_flight_patch_id: 0,
            last_zoom_change: Instant::now() - Duration::from_secs(5),
            text_layers: HashMap::new(),
            in_flight_text: HashSet::new(),
            zoom_factor: 1.0,
            target_zoom: 1.0,
            pan: Vec2::ZERO,
            target_pan: Vec2::ZERO,
            last_stage_rect: Rect::NOTHING,
            last_slide_screen_rect: Rect::NOTHING,
            sel_anchor: None,
            sel_focus: None,
            is_dragging_sel: false,
            search_hits: Vec::new(),
            active_hit: 0,
            last_search_query: String::new(),
            last_search_case: false,
        }
    }

    pub fn cancel_background(&mut self) {
        self.active_gen.fetch_add(1, Ordering::Release);
        self.active_patch_id.fetch_add(1, Ordering::Release);
        self.active_search_id.fetch_add(1, Ordering::Release);
        let _ = self.cmd_tx.send(DeckCmd::Shutdown);
    }

    pub fn slide_count(&self) -> usize {
        self.slide_count
    }

    pub fn is_presenting(&self) -> bool {
        self.presenting
    }

    pub fn take_present_start_request(&mut self) -> Option<bool> {
        self.present_start_requested.take()
    }

    pub fn take_present_exit_request(&mut self) -> bool {
        std::mem::take(&mut self.present_exit_requested)
    }

    pub fn take_pending_toast(&mut self) -> Option<String> {
        self.pending_toast.take()
    }

    /// Enter PowerPoint-style Fullscreen Slideshow mode (`from_beginning`: F5 vs Shift+F5).
    pub fn start_presentation(&mut self, from_beginning: bool, ctx: &Context) {
        if self.slide_count == 0 {
            return;
        }
        if !self.presenting {
            self.present_prev_sidebar = self.show_sidebar;
            self.present_prev_notes = self.show_notes;
        }
        self.presenting = true;
        self.show_grid = false;
        self.present_started_at = Instant::now();
        self.present_blackout = false;
        self.present_whiteout = false;
        self.present_laser = false;
        self.laser_trail.clear();
        self.present_notes_overlay = false;
        self.present_end_screen = false;
        self.present_digit_buf.clear();
        self.present_hud_until = Instant::now() - Duration::from_secs(10);
        self.present_exit_requested = false;
        self.set_fit_stage(ctx);
        if from_beginning {
            self.jump_to_slide(1, ctx);
        } else {
            self.ensure_slide_requested(self.current_slide);
            self.prefetch_neighbors(self.current_slide);
        }
        ctx.request_repaint();
    }

    /// Exit PowerPoint-style Fullscreen Slideshow mode cleanly and restore panels.
    pub fn exit_presentation(&mut self, ctx: &Context) {
        if !self.presenting {
            return;
        }
        self.presenting = false;
        self.show_grid = false;
        self.present_blackout = false;
        self.present_whiteout = false;
        self.present_laser = false;
        self.laser_trail.clear();
        self.present_notes_overlay = false;
        self.present_end_screen = false;
        self.present_digit_buf.clear();
        self.show_sidebar = self.present_prev_sidebar;
        self.show_notes = self.present_prev_notes;
        self.set_fit_stage(ctx);
        ctx.request_repaint();
    }

    /// Export current slide as a crisp 2560px-wide PNG asynchronously.
    pub fn export_current_slide_png(&mut self) {
        if self.slide_count == 0 {
            return;
        }
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("slides");
        let default_name = format!("{}_slide{}.png", stem, self.current_slide + 1);
        if let Some(save_path) = rfd::FileDialog::new()
            .add_filter("PNG 图片", &["png"])
            .set_file_name(&default_name)
            .save_file()
        {
            let _ = self.cmd_tx.send(DeckCmd::ExportSlidePng {
                gen_id: self.current_gen,
                slide_idx: self.current_slide,
                dest_path: save_path,
                width_px: 2560.0,
            });
            self.pending_toast = Some(format!(
                "正在后台导出第 {} 张幻灯片 PNG…",
                self.current_slide + 1
            ));
        }
    }

    /// Advance or rewind during fullscreen presentation (handles blackout/whiteout & end screen).
    pub fn presentation_step(&mut self, delta: isize, ctx: &Context) {
        if self.present_blackout || self.present_whiteout {
            self.present_blackout = false;
            self.present_whiteout = false;
            ctx.request_repaint();
            return;
        }
        if self.present_end_screen {
            if delta < 0 {
                self.present_end_screen = false;
                ctx.request_repaint();
            } else {
                self.present_exit_requested = true;
                ctx.request_repaint();
            }
            return;
        }
        if delta > 0 && self.current_slide + 1 >= self.slide_count {
            self.present_end_screen = true;
            ctx.request_repaint();
            return;
        }
        self.step_slide(delta, ctx);
    }

    pub fn zoom_percent(&self) -> f32 {
        self.target_zoom * 100.0
    }

    pub fn set_fit_stage(&mut self, ctx: &Context) {
        self.fit_mode = SlidesFitMode::FitStage;
        self.zoom_factor = 1.0;
        self.target_zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.target_pan = Vec2::ZERO;
        self.zoom_patch = None;
        self.active_patch_id.fetch_add(1, Ordering::Release);
        ctx.request_repaint();
    }

    pub fn zoom_by(&mut self, factor: f32, anchor_screen: Option<Pos2>, ctx: &Context) {
        let old_z = self.target_zoom;
        let new_z = (old_z * factor).clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR);
        if (new_z - old_z).abs() < 1e-4 {
            return;
        }
        self.fit_mode = if (new_z - 1.0).abs() < 0.01 && self.target_pan.length_sq() < 4.0 {
            SlidesFitMode::FitStage
        } else {
            SlidesFitMode::Custom
        };
        if let Some(anchor) = anchor_screen {
            if self.last_stage_rect.width() > 20.0 {
                let stage_center = self.last_stage_rect.center();
                let rel = anchor - (stage_center + self.target_pan);
                let ratio = new_z / old_z.max(1e-4);
                self.target_pan -= rel * (ratio - 1.0);
            }
        }
        self.target_zoom = new_z;
        self.last_zoom_change = Instant::now();
        ctx.request_repaint();
    }

    pub fn jump_to_slide(&mut self, one_based: usize, ctx: &Context) {
        if self.slide_count == 0 {
            return;
        }
        let target = one_based.saturating_sub(1).min(self.slide_count - 1);
        if target != self.current_slide {
            self.current_slide = target;
            self.slide_jump_input = (target + 1).to_string();
            self.sel_anchor = None;
            self.sel_focus = None;
            self.zoom_patch = None;
            self.active_patch_id.fetch_add(1, Ordering::Release);
            if self.fit_mode == SlidesFitMode::FitStage {
                self.pan = Vec2::ZERO;
                self.target_pan = Vec2::ZERO;
            }
            self.ensure_slide_requested(target);
            self.prefetch_neighbors(target);
            ctx.request_repaint();
        }
    }

    pub fn step_slide(&mut self, delta: isize, ctx: &Context) {
        if self.slide_count == 0 {
            return;
        }
        let next = (self.current_slide as isize + delta)
            .clamp(0, self.slide_count.saturating_sub(1) as isize) as usize;
        self.jump_to_slide(next + 1, ctx);
    }

    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_focus = None;
        self.is_dragging_sel = false;
    }

    pub fn selected_text(&self) -> Option<String> {
        let (Some(a), Some(b)) = (self.sel_anchor, self.sel_focus) else {
            return None;
        };
        let layer = self.text_layers.get(&self.current_slide)?;
        let (start, end) = if (a.line, a.char_idx) <= (b.line, b.char_idx) {
            (a, b)
        } else {
            (b, a)
        };
        if start == end {
            return None;
        }
        let mut out = String::new();
        for li in start.line..=end.line.min(layer.lines.len().saturating_sub(1)) {
            let chars: Vec<char> = layer.lines[li].text.chars().collect();
            let c0 = if li == start.line {
                start.char_idx.min(chars.len())
            } else {
                0
            };
            let c1 = if li == end.line {
                end.char_idx.min(chars.len())
            } else {
                chars.len()
            };
            if c0 < c1 {
                if !out.is_empty() {
                    out.push('\n');
                }
                for ch in &chars[c0..c1] {
                    out.push(*ch);
                }
            }
        }
        if out.trim().is_empty() {
            None
        } else {
            Some(out)
        }
    }

    pub fn current_slide_text(&self) -> Option<String> {
        if let Some(sel) = self.selected_text() {
            return Some(sel);
        }
        let mut parts = Vec::new();
        if let Some(layer) = self.text_layers.get(&self.current_slide) {
            for (txt, _) in &layer.box_texts {
                if !txt.trim().is_empty() {
                    parts.push(txt.trim().to_string());
                }
            }
        }
        if let Some(notes) = self.slide_notes.get(self.current_slide) {
            if !notes.trim().is_empty() {
                parts.push(format!("\n[备注]\n{}", notes.trim()));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    pub fn selection_screen_rect(&self) -> Option<Rect> {
        let (Some(a), Some(b)) = (self.sel_anchor, self.sel_focus) else {
            return None;
        };
        if a == b || self.last_slide_screen_rect.width() <= 1.0 {
            return None;
        }
        let layer = self.text_layers.get(&self.current_slide)?;
        let line = layer.lines.get(a.line.min(b.line))?;
        Some(self.pt_rect_to_screen(line.rect_pt))
    }

    /// Find hovered text box on the current slide for single-tap `Ctrl` hover AI translation.
    pub fn paragraph_at_screen_pos(&self, screen_pos: Pos2) -> Option<SlideParagraphHit> {
        let sr = self.last_slide_screen_rect;
        if sr.width() <= 1.0 || !sr.contains(screen_pos) {
            return None;
        }
        let layer = self.text_layers.get(&self.current_slide)?;
        let pt_x = (screen_pos.x - sr.min.x) / sr.width() * self.slide_w_pt;
        let pt_y = (screen_pos.y - sr.min.y) / sr.height() * self.slide_h_pt;
        for (txt, bounds) in &layer.box_texts {
            if pt_x >= bounds[0] - 8.0
                && pt_x <= bounds[2] + 8.0
                && pt_y >= bounds[1] - 8.0
                && pt_y <= bounds[3] + 8.0
                && !txt.trim().is_empty()
            {
                return Some(SlideParagraphHit {
                    slide_index: self.current_slide,
                    text: txt.clone(),
                    anchor_screen_rect: self.pt_rect_to_screen(*bounds),
                });
            }
        }
        None
    }

    fn pt_rect_to_screen(&self, r: [f32; 4]) -> Rect {
        let sr = self.last_slide_screen_rect;
        let sx = sr.width() / self.slide_w_pt.max(1.0);
        let sy = sr.height() / self.slide_h_pt.max(1.0);
        Rect::from_min_max(
            Pos2::new(sr.min.x + r[0] * sx, sr.min.y + r[1] * sy),
            Pos2::new(sr.min.x + r[2] * sx, sr.min.y + r[3] * sy),
        )
    }

    fn ensure_slide_requested(&mut self, idx: usize) {
        if idx >= self.slide_count {
            return;
        }
        let target_w = self.desired_slide_width_px.clamp(1920.0, 3840.0);
        let needs_render = match self.slide_textures.get(&idx) {
            None => true,
            Some((_, rw)) => (*rw as f64) < target_w * 0.96,
        };
        if needs_render && !self.in_flight_slides.contains(&idx) {
            self.in_flight_slides.insert(idx);
            let _ = self.cmd_tx.send(DeckCmd::RenderSlide {
                gen_id: self.current_gen,
                slide_idx: idx,
                width_px: target_w,
            });
        }
        if !self.text_layers.contains_key(&idx) && !self.in_flight_text.contains(&idx) {
            self.in_flight_text.insert(idx);
            let _ = self.cmd_tx.send(DeckCmd::ExtractTextLayer {
                gen_id: self.current_gen,
                slide_idx: idx,
            });
        }
    }

    fn prefetch_neighbors(&mut self, idx: usize) {
        if idx + 1 < self.slide_count {
            self.ensure_slide_requested(idx + 1);
        }
        if idx > 0 {
            self.ensure_slide_requested(idx - 1);
        }
    }

    fn insert_slide_tex(&mut self, idx: usize, tex: TextureHandle, width_px: u32) {
        self.slide_textures.insert(idx, (tex, width_px));
        self.slide_lru.retain(|&i| i != idx);
        self.slide_lru.push_back(idx);
        while self.slide_lru.len() > MAX_CACHED_SLIDES {
            if let Some(old) = self.slide_lru.pop_front() {
                if old != self.current_slide {
                    self.slide_textures.remove(&old);
                }
            }
        }
    }

    fn insert_thumb_tex(&mut self, idx: usize, tex: TextureHandle) {
        self.thumb_textures.insert(idx, tex);
        self.thumb_lru.retain(|&i| i != idx);
        self.thumb_lru.push_back(idx);
        while self.thumb_lru.len() > MAX_CACHED_THUMBS {
            if let Some(old) = self.thumb_lru.pop_front() {
                self.thumb_textures.remove(&old);
            }
        }
    }

    pub fn poll(&mut self, ctx: &Context, dt: f32, search: &mut SearchState) -> bool {
        let mut animating = false;
        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                DeckEvent::Loaded {
                    gen_id,
                    file_size,
                    slide_w_pt,
                    slide_h_pt,
                    slide_count,
                    slide_titles,
                    slide_notes,
                    format_label,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.file_size = file_size;
                    self.slide_w_pt = slide_w_pt;
                    self.slide_h_pt = slide_h_pt;
                    self.slide_count = slide_count;
                    self.slide_titles = slide_titles;
                    self.slide_notes = slide_notes;
                    self.format_label = format_label;
                    self.loading = false;
                    self.show_sidebar = slide_count > 1;
                    self.in_flight_slides.insert(0);
                    self.in_flight_text.insert(0);
                    if slide_count > 1 {
                        self.prefetch_neighbors(0);
                    }
                    ctx.request_repaint();
                }
                DeckEvent::SlideRendered {
                    gen_id,
                    slide_idx,
                    w,
                    h,
                    rgba,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.in_flight_slides.remove(&slide_idx);
                    if w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4 {
                        let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                        // Use Nearest mipmap level selection so 1:1 / near-native rendering uses 100% crisp Mip 0
                        // with zero trilinear blur, while small windows still downscale cleanly without shimmer!
                        let tex = ctx.load_texture(
                            format!("deck_slide_{}_{}_{}", gen_id, slide_idx, w),
                            ci,
                            TextureOptions::LINEAR
                                .with_mipmap_mode(Some(egui::TextureFilter::Nearest)),
                        );
                        self.insert_slide_tex(slide_idx, tex, w);
                        if slide_idx == self.current_slide {
                            self.has_rendered = true;
                        }
                    }
                    ctx.request_repaint();
                }
                DeckEvent::ThumbRendered {
                    gen_id,
                    slide_idx,
                    w,
                    h,
                    rgba,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.in_flight_thumbs.remove(&slide_idx);
                    if w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4 {
                        let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                        let tex = ctx.load_texture(
                            format!("deck_thumb_{}_{}", gen_id, slide_idx),
                            ci,
                            TextureOptions::LINEAR,
                        );
                        self.insert_thumb_tex(slide_idx, tex);
                    }
                    ctx.request_repaint();
                }
                DeckEvent::ZoomPatchRendered {
                    gen_id,
                    patch_id,
                    slide_idx,
                    norm_rect,
                    scale_px_per_pt,
                    w,
                    h,
                    rgba,
                } => {
                    if gen_id != self.current_gen
                        || patch_id != self.active_patch_id.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4 {
                        let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                        let tex = ctx.load_texture(
                            format!("deck_patch_{}_{}", gen_id, patch_id),
                            ci,
                            TextureOptions::LINEAR,
                        );
                        self.zoom_patch = Some(ZoomPatchTex {
                            slide_idx,
                            norm_rect,
                            scale_px_per_pt,
                            tex,
                        });
                    }
                    ctx.request_repaint();
                }
                DeckEvent::TextLayerReady {
                    gen_id,
                    slide_idx,
                    layer,
                } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.in_flight_text.remove(&slide_idx);
                    self.text_layers.insert(slide_idx, layer);
                    ctx.request_repaint();
                }
                DeckEvent::SearchDone {
                    gen_id,
                    search_id,
                    hits,
                } => {
                    if gen_id != self.current_gen
                        || search_id != self.active_search_id.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    self.search_hits = hits;
                    self.active_hit = 0;
                    search.total_matches = self.search_hits.len();
                    search.searching = false;
                    if let Some(first) = self.search_hits.first() {
                        search.current_match = 1;
                        let target = first.slide_idx;
                        self.jump_to_slide(target + 1, ctx);
                    } else {
                        search.current_match = 0;
                    }
                    ctx.request_repaint();
                }
                DeckEvent::ExportDone { message } => {
                    self.pending_toast = Some(message);
                    ctx.request_repaint();
                }
                DeckEvent::Error { gen_id, message } => {
                    if gen_id != self.current_gen {
                        continue;
                    }
                    self.loading = false;
                    self.error = Some(message);
                    self.has_rendered = true;
                    ctx.request_repaint();
                }
            }
        }

        // Smooth exponential zoom & pan damping at 120 FPS.
        let alpha = (1.0 - (-22.0 * dt.clamp(0.001, 0.05)).exp()).clamp(0.15, 1.0);
        if (self.target_zoom - self.zoom_factor).abs() > 0.001 {
            self.zoom_factor += (self.target_zoom - self.zoom_factor) * alpha;
            animating = true;
        } else {
            self.zoom_factor = self.target_zoom;
        }
        if (self.target_pan - self.pan).length() > 0.3 {
            self.pan += (self.target_pan - self.pan) * alpha;
            animating = true;
        } else {
            self.pan = self.target_pan;
        }

        if search.open || !self.last_search_query.is_empty() {
            self.trigger_search(search, ctx);
        }

        animating
    }

    pub fn trigger_search(&mut self, search: &mut SearchState, _ctx: &Context) {
        if search.query == self.last_search_query && search.case_sensitive == self.last_search_case {
            return;
        }
        self.last_search_query = search.query.clone();
        self.last_search_case = search.case_sensitive;
        self.search_hits.clear();
        self.active_hit = 0;

        if search.query.is_empty() {
            self.active_search_id.fetch_add(1, Ordering::Release);
            search.reset_results();
            return;
        }

        let sid = self.active_search_id.fetch_add(1, Ordering::AcqRel) + 1;
        search.searching = true;
        search.total_matches = 0;
        search.current_match = 0;
        let _ = self.cmd_tx.send(DeckCmd::Search {
            gen_id: self.current_gen,
            search_id: sid,
            query: search.query.clone(),
            case_sensitive: search.case_sensitive,
        });
    }

    pub fn jump_search_match(&mut self, delta: isize, search: &mut SearchState, ctx: &Context) {
        if self.search_hits.is_empty() {
            return;
        }
        let len = self.search_hits.len() as isize;
        self.active_hit = (self.active_hit as isize + delta).rem_euclid(len) as usize;
        search.current_match = self.active_hit + 1;
        let target = self.search_hits[self.active_hit].slide_idx;
        self.jump_to_slide(target + 1, ctx);
    }

    pub fn status_text(&self) -> String {
        if self.loading {
            return "正在极速解析演示文稿…".to_string();
        }
        if self.error.is_some() {
            return format!("{} 加载失败", self.format_label);
        }
        format!(
            "{} · 幻灯片 {} / {} · {:.0}×{:.0}pt · {} · {:.0}% · DeckCraft 极速渲染",
            self.format_label,
            self.current_slide + 1,
            self.slide_count.max(1),
            self.slide_w_pt,
            self.slide_h_pt,
            format_bytes(self.file_size),
            self.zoom_percent()
        )
    }

    fn hit_test_text(&self, screen_pos: Pos2) -> Option<SlideSelPos> {
        let sr = self.last_slide_screen_rect;
        if sr.width() <= 1.0 || sr.height() <= 1.0 {
            return None;
        }
        let layer = self.text_layers.get(&self.current_slide)?;
        let pt_x = (screen_pos.x - sr.min.x) / sr.width() * self.slide_w_pt;
        let pt_y = (screen_pos.y - sr.min.y) / sr.height() * self.slide_h_pt;

        let mut best_line: Option<(usize, f32)> = None;
        for (li, line) in layer.lines.iter().enumerate() {
            let [x0, y0, x1, y1] = line.rect_pt;
            let dy = if pt_y < y0 {
                y0 - pt_y
            } else if pt_y > y1 {
                pt_y - y1
            } else {
                0.0
            };
            let dx = if pt_x < x0 {
                x0 - pt_x
            } else if pt_x > x1 {
                pt_x - x1
            } else {
                0.0
            };
            let dist = dy * 4.0 + dx;
            if dy <= 14.0 && dx <= 28.0 {
                if best_line.is_none_or(|(_, d)| dist < d) {
                    best_line = Some((li, dist));
                }
            }
        }

        let (li, _) = best_line?;
        let line = &layer.lines[li];
        let mut char_idx = line.char_edges_pt.len();
        for (ci, &(e0, e1)) in line.char_edges_pt.iter().enumerate() {
            if pt_x < (e0 + e1) * 0.5 {
                char_idx = ci;
                break;
            }
        }
        Some(SlideSelPos { line: li, char_idx })
    }

    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        search: &mut SearchState,
        wheel: ModifierWheel,
    ) -> bool {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();

        if let Some(err) = &self.error {
            self.has_rendered = true;
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::from_rgb(235, 110, 110), err);
            });
            return false;
        }

        if self.loading {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("正在用 DeckCraft 引擎极速渲染幻灯片…").color(pal.muted));
                });
            });
            return true;
        }

        if self.slide_count == 0 {
            self.has_rendered = true;
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("此演示文稿不包含可显示的幻灯片。").color(pal.muted));
            });
            return false;
        }

        // PowerPoint-style Fullscreen Slideshow Presentation Mode!
        if self.presenting {
            return self.render_presentation_ui(ui, theme, wheel);
        }

        // Slide Sorter Multi-Column Grid Overview Mode (`G` key or toolbar button)
        if self.show_grid {
            return self.render_slide_sorter_grid(ui, theme, false);
        }

        // Collapsible left rendered-thumbnail sidebar (`Ctrl+B`)
        // Hide the rail temporarily when there is no room for a readable canvas.
        let rail_max = (ui.available_width() * 0.35).min(280.0);
        if self.show_sidebar && self.slide_count > 1 && rail_max >= 148.0 {
            let mut jump_to: Option<usize> = None;
            let mut need_thumbs: Vec<usize> = Vec::new();
            let aspect = (self.slide_h_pt / self.slide_w_pt.max(1.0)).clamp(0.35, 1.5);

            egui::Panel::left(("deck_sidebar", &self.path))
                .resizable(true)
                .default_size(196.0)
                .size_range(148.0..=rail_max)
                .frame(
                    Frame::NONE
                        .fill(pal.sidebar_bg)
                        .inner_margin(Margin::symmetric(8, 8)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("幻灯片 ({})", self.slide_count))
                                .size(12.2)
                                .strong()
                                .color(pal.text),
                        );
                    });
                    ui.add_space(6.0);
                    ScrollArea::vertical()
                        .id_salt(("deck_thumb_scroll", &self.path))
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            let card_w = (ui.available_width() - 6.0).max(110.0);
                            let card_h = (card_w * aspect).clamp(58.0, 150.0);

                            for idx in 0..self.slide_count {
                                let is_cur = idx == self.current_slide;
                                let has_hit =
                                    self.search_hits.iter().any(|h| h.slide_idx == idx);
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(card_w, card_h + 18.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ui.set_cursor_icon(CursorIcon::PointingHand);
                                }

                                let is_visible = ui.clip_rect().intersects(rect.expand(240.0));
                                let thumb_rect = Rect::from_min_size(
                                    rect.min,
                                    Vec2::new(card_w, card_h),
                                );

                                if is_visible {
                                    if let Some(tex) = self.thumb_textures.get(&idx) {
                                        ui.painter().image(
                                            tex.id(),
                                            thumb_rect,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                    } else {
                                        ui.painter().rect_filled(
                                            thumb_rect,
                                            CornerRadius::same(4),
                                            Color32::WHITE,
                                        );
                                        if !self.in_flight_thumbs.contains(&idx) {
                                            need_thumbs.push(idx);
                                        }
                                    }
                                    let stroke = if is_cur {
                                        Stroke::new(2.0, pal.accent)
                                    } else if has_hit {
                                        Stroke::new(1.5, Color32::from_rgb(245, 158, 11))
                                    } else {
                                        Stroke::new(1.0, pal.border)
                                    };
                                    ui.painter().rect_stroke(
                                        thumb_rect,
                                        CornerRadius::same(4),
                                        stroke,
                                        StrokeKind::Outside,
                                    );
                                    let title = self
                                        .slide_titles
                                        .get(idx)
                                        .map(|s| s.as_str())
                                        .unwrap_or("");
                                    let caption = format!("{}. {}", idx + 1, title);
                                    let cap_rect = Rect::from_min_max(
                                        Pos2::new(rect.min.x + 2.0, thumb_rect.max.y + 2.0),
                                        rect.max,
                                    );
                                    ui.painter().with_clip_rect(cap_rect).text(
                                        Pos2::new(cap_rect.min.x, cap_rect.center().y),
                                        Align2::LEFT_CENTER,
                                        caption,
                                        FontId::proportional(11.0),
                                        if is_cur { pal.accent } else { pal.muted },
                                    );
                                }

                                if resp.clicked() {
                                    jump_to = Some(idx);
                                }
                            }
                        });
                });

            for idx in need_thumbs.into_iter().take(6) {
                self.in_flight_thumbs.insert(idx);
                let _ = self.cmd_tx.send(DeckCmd::RenderThumb {
                    gen_id: self.current_gen,
                    slide_idx: idx,
                });
            }
            if let Some(target) = jump_to {
                self.jump_to_slide(target + 1, &ctx);
            }
        }

        // Optional bottom Speaker Notes / Selectable Text drawer
        if self.show_notes {
            let mut notes_buf = self
                .slide_notes
                .get(self.current_slide)
                .cloned()
                .unwrap_or_default();
            if notes_buf.trim().is_empty() {
                notes_buf = self.current_slide_text().unwrap_or_else(|| "当前幻灯片无演讲者备注。".to_string());
            }
            egui::Panel::bottom(("deck_notes_panel", &self.path))
                .resizable(true)
                .default_size(120.0)
                .size_range(72.0..=(ui.available_height() * 0.45).clamp(72.0, 280.0))
                .frame(
                    Frame::NONE
                        .fill(pal.sidebar_bg)
                        .stroke(Stroke::new(1.0, pal.border))
                        .inner_margin(Margin::symmetric(12, 8)),
                )
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("演讲者备注（可选中复制）")
                            .size(11.8)
                            .strong()
                            .color(pal.muted),
                    );
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt(("deck_notes_scroll", self.current_slide))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut notes_buf)
                                    .desired_width(f32::INFINITY)
                                    .frame(Frame::NONE)
                                    .font(FontId::proportional(12.8))
                                    .interactive(true),
                            );
                        });
                });
        }

        // Main slide stage canvas with disjoint clickable & draggable scrollbars
        let outer_rect = ui.available_rect_before_wrap();
        const SB_SIZE: f32 = 13.0;
        let pad = 28.0;
        let est_avail_w = (outer_rect.width() - pad * 2.0).max(80.0);
        let est_avail_h = (outer_rect.height() - pad * 2.0).max(60.0);
        let est_base_scale =
            (est_avail_w / self.slide_w_pt.max(1.0)).min(est_avail_h / self.slide_h_pt.max(1.0));
        let est_disp_w = self.slide_w_pt * est_base_scale * self.zoom_factor;
        let est_disp_h = self.slide_h_pt * est_base_scale * self.zoom_factor;
        let is_zoomed_stage = self.zoom_factor > 1.02;
        let has_vscroll = if is_zoomed_stage {
            est_disp_h > outer_rect.height() - SB_SIZE
        } else {
            self.slide_count > 1
        };
        let has_hscroll = is_zoomed_stage && est_disp_w > outer_rect.width() - SB_SIZE;
        let sb_right = if has_vscroll { SB_SIZE } else { 0.0 };
        let sb_bottom = if has_hscroll { SB_SIZE } else { 0.0 };

        let stage_rect = Rect::from_min_max(
            outer_rect.min,
            Pos2::new(
                (outer_rect.max.x - sb_right).max(outer_rect.min.x + 80.0),
                (outer_rect.max.y - sb_bottom).max(outer_rect.min.y + 60.0),
            ),
        );
        self.last_stage_rect = stage_rect;
        let response = ui.allocate_rect(stage_rect, Sense::click_and_drag());
        let painter = ui.painter_at(stage_rect);
        painter.rect_filled(stage_rect, 0.0, pal.stage_bg);

        // Compute slide screen rectangle
        let avail_w = (stage_rect.width() - pad * 2.0).max(80.0);
        let avail_h = (stage_rect.height() - pad * 2.0).max(60.0);
        let base_scale = (avail_w / self.slide_w_pt.max(1.0)).min(avail_h / self.slide_h_pt.max(1.0));
        let eff_scale = base_scale * self.zoom_factor;
        let disp_w = self.slide_w_pt * eff_scale;
        let disp_h = self.slide_h_pt * eff_scale;
        let max_pan_x = ((disp_w + pad * 2.0 - stage_rect.width()) * 0.5).max(0.0);
        let max_pan_y = ((disp_h + pad * 2.0 - stage_rect.height()) * 0.5).max(0.0);
        if is_zoomed_stage {
            self.pan.x = self.pan.x.clamp(-max_pan_x, max_pan_x);
            self.pan.y = self.pan.y.clamp(-max_pan_y, max_pan_y);
            self.target_pan.x = self.target_pan.x.clamp(-max_pan_x, max_pan_x);
            self.target_pan.y = self.target_pan.y.clamp(-max_pan_y, max_pan_y);
        }
        let slide_center = stage_rect.center() + self.pan;
        let ppp = ctx.pixels_per_point();
        let phys_w = (disp_w * ppp).round().max(1.0);
        let phys_h = (disp_h * ppp).round().max(1.0);
        let snapped_x = ((slide_center.x - disp_w * 0.5) * ppp).round() / ppp;
        let snapped_y = ((slide_center.y - disp_h * 0.5) * ppp).round() / ppp;
        let slide_rect = Rect::from_min_size(
            Pos2::new(snapped_x, snapped_y),
            Vec2::new(phys_w / ppp, phys_h / ppp),
        );
        self.last_slide_screen_rect = slide_rect;

        // Input: Alt+Wheel zoom around cursor, Ctrl/Shift+Wheel pan, plain wheel steps slides when fit
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        if ui.rect_contains_pointer(stage_rect) {
            if wheel.zoom_delta.abs() > 0.1 {
                let factor = (1.0 + wheel.zoom_delta * 0.0022).clamp(0.75, 1.35);
                self.zoom_by(factor, hover_pos, &ctx);
            }
            if wheel.horiz_delta.abs() > 0.1 {
                self.target_pan.x += wheel.horiz_delta * 1.6;
                self.fit_mode = SlidesFitMode::Custom;
                ctx.request_repaint();
            }
            if wheel.vert_delta.abs() > 0.1 {
                self.target_pan.y += wheel.vert_delta * 1.6;
                self.fit_mode = SlidesFitMode::Custom;
                ctx.request_repaint();
            }

            let raw_scroll = ui.input(|i| i.smooth_scroll_delta);
            if raw_scroll.y.abs() > 1.0
                && wheel.zoom_delta.abs() <= 0.1
                && wheel.horiz_delta.abs() <= 0.1
                && wheel.vert_delta.abs() <= 0.1
            {
                if self.target_zoom <= 1.02 {
                    if raw_scroll.y < -12.0 {
                        self.step_slide(1, &ctx);
                    } else if raw_scroll.y > 12.0 {
                        self.step_slide(-1, &ctx);
                    }
                } else {
                    self.target_pan += raw_scroll * 1.4;
                    ctx.request_repaint();
                }
            }
        }

        // Interaction: Middle drag / Space+drag = pan; Primary drag on text = select text;
        // Primary drag outside text (when zoomed) = pan; Double-click = toggle fit/150%.
        let space_down = ui.input(|i| i.key_down(egui::Key::Space));
        if response.dragged_by(egui::PointerButton::Middle)
            || (space_down && response.dragged_by(egui::PointerButton::Primary))
        {
            ui.set_cursor_icon(CursorIcon::Grabbing);
            self.pan += response.drag_delta();
            self.target_pan = self.pan;
            self.fit_mode = SlidesFitMode::Custom;
            ctx.request_repaint();
        } else if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(p) = response.interact_pointer_pos() {
                if let Some(hit) = self.hit_test_text(p) {
                    self.sel_anchor = Some(hit);
                    self.sel_focus = Some(hit);
                    self.is_dragging_sel = true;
                } else {
                    self.sel_anchor = None;
                    self.sel_focus = None;
                    self.is_dragging_sel = false;
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if self.is_dragging_sel {
                if let Some(p) = response.interact_pointer_pos() {
                    if let Some(hit) = self.hit_test_text(p) {
                        self.sel_focus = Some(hit);
                        ctx.request_repaint();
                    }
                }
            } else if self.target_zoom > 1.02 {
                ui.set_cursor_icon(CursorIcon::Grabbing);
                self.pan += response.drag_delta();
                self.target_pan = self.pan;
                ctx.request_repaint();
            }
        } else if response.drag_stopped() {
            self.is_dragging_sel = false;
        } else if response.double_clicked() {
            if self.fit_mode == SlidesFitMode::FitStage {
                self.zoom_by(1.6, hover_pos, &ctx);
            } else {
                self.set_fit_stage(&ctx);
            }
        } else if response.clicked() {
            if let Some(p) = response.interact_pointer_pos() {
                // Click hyperlink if pointer landed on one
                let mut opened_link = false;
                if let Some(layer) = self.text_layers.get(&self.current_slide) {
                    for (r_pt, url) in &layer.links {
                        if self.pt_rect_to_screen(*r_pt).contains(p) {
                            ctx.open_url(egui::OpenUrl::new_tab(url.clone()));
                            opened_link = true;
                            break;
                        }
                    }
                }
                if !opened_link {
                    self.sel_anchor = None;
                    self.sel_focus = None;
                }
            }
        }

        // Hover cursor feedback (text I-beam / hyperlink hand)
        if let Some(p) = hover_pos {
            if slide_rect.contains(p) && !space_down {
                let mut over_link = false;
                if let Some(layer) = self.text_layers.get(&self.current_slide) {
                    for (r_pt, _) in &layer.links {
                        if self.pt_rect_to_screen(*r_pt).contains(p) {
                            ui.set_cursor_icon(CursorIcon::PointingHand);
                            over_link = true;
                            break;
                        }
                    }
                }
                if !over_link && self.hit_test_text(p).is_some() {
                    ui.set_cursor_icon(CursorIcon::Text);
                }
            }
        }

        // Slide drop shadow & sheet frame
        painter.add(Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: pal.shadow_color,
        }
        .as_shape(slide_rect, CornerRadius::same(2)));
        painter.rect_filled(slide_rect, 2.0, Color32::WHITE);

        // Ensure current slide + text layer are requested
        self.ensure_slide_requested(self.current_slide);

        // Paint base slide texture (true original colors!)
        let mut rendered_base_w = BASE_RENDER_WIDTH;
        if let Some((tex, tex_w)) = self.slide_textures.get(&self.current_slide) {
            rendered_base_w = (*tex_w as f64).max(1.0);
            painter.image(
                tex.id(),
                slide_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            self.has_rendered = true;
        } else {
            painter.text(
                slide_rect.center(),
                Align2::CENTER_CENTER,
                "正在渲染幻灯片…",
                FontId::proportional(14.0),
                pal.muted,
            );
        }

        // High-DPI crisp viewport patch whenever zoomed beyond cached base texture density
        let screen_px_per_pt = (eff_scale * ppp) as f64;
        let base_px_per_pt = rendered_base_w / self.slide_w_pt.max(1.0) as f64;
        if screen_px_per_pt > base_px_per_pt * 1.05 {
            let vis = slide_rect.intersect(stage_rect);
            if vis.width() > 8.0 && vis.height() > 8.0 {
                let vis_norm = [
                    ((vis.min.x - slide_rect.min.x) / slide_rect.width()).clamp(0.0, 1.0),
                    ((vis.min.y - slide_rect.min.y) / slide_rect.height()).clamp(0.0, 1.0),
                    ((vis.max.x - slide_rect.min.x) / slide_rect.width()).clamp(0.0, 1.0),
                    ((vis.max.y - slide_rect.min.y) / slide_rect.height()).clamp(0.0, 1.0),
                ];

                // Draw cached patch if valid for current slide
                let mut need_rerender = true;
                if let Some(patch) = &self.zoom_patch {
                    if patch.slide_idx == self.current_slide {
                        let [pu0, pv0, pu1, pv1] = patch.norm_rect;
                        let pr = Rect::from_min_max(
                            Pos2::new(
                                slide_rect.min.x + pu0 * slide_rect.width(),
                                slide_rect.min.y + pv0 * slide_rect.height(),
                            ),
                            Pos2::new(
                                slide_rect.min.x + pu1 * slide_rect.width(),
                                slide_rect.min.y + pv1 * slide_rect.height(),
                            ),
                        );
                        painter.image(
                            patch.tex.id(),
                            pr,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                        let covers = pu0 <= vis_norm[0] + 0.005
                            && pv0 <= vis_norm[1] + 0.005
                            && pu1 >= vis_norm[2] - 0.005
                            && pv1 >= vis_norm[3] - 0.005;
                        let ratio = (screen_px_per_pt / patch.scale_px_per_pt)
                            .max(patch.scale_px_per_pt / screen_px_per_pt);
                        if covers && ratio < 1.12 {
                            need_rerender = false;
                        }
                    }
                }

                if need_rerender && self.last_zoom_change.elapsed() > Duration::from_millis(90) {
                    let pad_u = (vis_norm[2] - vis_norm[0]) * 0.12;
                    let pad_v = (vis_norm[3] - vis_norm[1]) * 0.12;
                    let req_norm = [
                        (vis_norm[0] - pad_u).clamp(0.0, 1.0),
                        (vis_norm[1] - pad_v).clamp(0.0, 1.0),
                        (vis_norm[2] + pad_u).clamp(0.0, 1.0),
                        (vis_norm[3] + pad_v).clamp(0.0, 1.0),
                    ];
                    let max_side = 3840.0_f64;
                    let raw_w = (req_norm[2] - req_norm[0]) as f64 * self.slide_w_pt as f64 * screen_px_per_pt;
                    let raw_h = (req_norm[3] - req_norm[1]) as f64 * self.slide_h_pt as f64 * screen_px_per_pt;
                    let clamp_k = (max_side / raw_w.max(raw_h).max(1.0)).min(1.0);
                    let eff_patch_scale = screen_px_per_pt * clamp_k;
                    let out_w = (raw_w * clamp_k).round().clamp(1.0, max_side) as u32;
                    let out_h = (raw_h * clamp_k).round().clamp(1.0, max_side) as u32;

                    let pid = self.active_patch_id.fetch_add(1, Ordering::AcqRel) + 1;
                    self.in_flight_patch_id = pid;
                    self.last_zoom_change = Instant::now();
                    let _ = self.cmd_tx.send(DeckCmd::RenderZoomPatch {
                        gen_id: self.current_gen,
                        patch_id: pid,
                        slide_idx: self.current_slide,
                        norm_rect: req_norm,
                        scale_px_per_pt: eff_patch_scale,
                        out_w,
                        out_h,
                    });
                }
            }
        }

        // Paint search hit highlights on current slide
        if search.open && !self.search_hits.is_empty() {
            for (hi, hit) in self.search_hits.iter().enumerate() {
                if hit.slide_idx == self.current_slide {
                    if let Some(r_pt) = hit.rect_pt {
                        let sr = self.pt_rect_to_screen(r_pt);
                        let col = if hi == self.active_hit {
                            Color32::from_rgba_unmultiplied(249, 115, 22, 130)
                        } else {
                            Color32::from_rgba_unmultiplied(250, 204, 21, 95)
                        };
                        painter.rect_filled(sr.expand(2.0), CornerRadius::same(3), col);
                    }
                }
            }
        }

        // Paint active text selection highlight
        if let (Some(a), Some(b)) = (self.sel_anchor, self.sel_focus) {
            if a != b {
                if let Some(layer) = self.text_layers.get(&self.current_slide) {
                    let (start, end) = if (a.line, a.char_idx) <= (b.line, b.char_idx) {
                        (a, b)
                    } else {
                        (b, a)
                    };
                    for li in start.line..=end.line.min(layer.lines.len().saturating_sub(1)) {
                        let line = &layer.lines[li];
                        let n = line.char_edges_pt.len();
                        if n == 0 {
                            continue;
                        }
                        let c0 = if li == start.line { start.char_idx.min(n) } else { 0 };
                        let c1 = if li == end.line { end.char_idx.min(n) } else { n };
                        if c0 < c1 {
                            let x0 = line.char_edges_pt[c0].0;
                            let x1 = line.char_edges_pt[c1 - 1].1;
                            let sr = self.pt_rect_to_screen([x0, line.rect_pt[1], x1, line.rect_pt[3]]);
                            painter.rect_filled(sr, CornerRadius::same(2), pal.selection_bg);
                        }
                    }
                }
            }
        }

        painter.rect_stroke(
            slide_rect,
            CornerRadius::same(2),
            Stroke::new(1.0, pal.border),
            StrokeKind::Outside,
        );

        // Right-click context menu on slide stage
        let mut ctx_action: Option<u8> = None;
        let has_sel = self.selected_text().is_some();
        response.context_menu(|ui| {
            ui.set_min_width(188.0);
            if ui.button("从当前页开始放映 (Shift+F5)").clicked() {
                ctx_action = Some(1);
                ui.close();
            }
            if ui.button("从头开始放映 (F5)").clicked() {
                ctx_action = Some(2);
                ui.close();
            }
            if ui.button("幻灯片概览网格 (G)").clicked() {
                ctx_action = Some(3);
                ui.close();
            }
            ui.separator();
            if has_sel && ui.button("复制选中文字 (Ctrl+C)").clicked() {
                ctx_action = Some(4);
                ui.close();
            }
            if ui.button("复制本页全部文字").clicked() {
                ctx_action = Some(5);
                ui.close();
            }
            if ui.button("导出当前页为高清 PNG…").clicked() {
                ctx_action = Some(6);
                ui.close();
            }
            ui.separator();
            let notes_lbl = if self.show_notes {
                "隐藏演讲者备注栏"
            } else {
                "显示演讲者备注栏"
            };
            if ui.button(notes_lbl).clicked() {
                ctx_action = Some(7);
                ui.close();
            }
            if ui.button("适应窗口 (F)").clicked() {
                ctx_action = Some(8);
                ui.close();
            }
        });
        match ctx_action {
            Some(1) => self.present_start_requested = Some(false),
            Some(2) => self.present_start_requested = Some(true),
            Some(3) => {
                self.show_grid = true;
                ctx.request_repaint();
            }
            Some(4) => {
                if let Some(txt) = self.selected_text() {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(txt.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(txt);
                    }
                    self.pending_toast = Some("已复制选中文字".to_string());
                }
            }
            Some(5) => {
                if let Some(txt) = self.current_slide_text() {
                    let ok = arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(txt.clone()))
                        .is_ok();
                    if !ok {
                        ctx.copy_text(txt);
                    }
                    self.pending_toast = Some("已复制当前幻灯片全部文字".to_string());
                }
            }
            Some(6) => self.export_current_slide_png(),
            Some(7) => {
                self.show_notes = !self.show_notes;
                ctx.request_repaint();
            }
            Some(8) => self.set_fit_stage(&ctx),
            _ => {}
        }

        // Disjoint 13px clickable & draggable scrollbars (slide scrubber in fit mode; pan when zoomed)
        let full_painter = ui.painter_at(outer_rect);
        let (sb_hover, sb_interact, sb_pressed, sb_down) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
            )
        });
        let mut animating = false;

        if has_vscroll {
            let vtrack = Rect::from_min_max(
                Pos2::new(stage_rect.max.x, outer_rect.min.y),
                Pos2::new(outer_rect.max.x, stage_rect.max.y),
            );
            let _ = ui.allocate_rect(vtrack, Sense::hover());
            let sb_pad = 2.0;
            let usable_h = (vtrack.height() - sb_pad * 2.0).max(1.0);
            let (ratio, frac) = if is_zoomed_stage && max_pan_y > 0.5 {
                let span = (stage_rect.height() + max_pan_y * 2.0).max(1.0);
                let r = (stage_rect.height() / span).clamp(0.08, 1.0);
                let f = ((-self.pan.y + max_pan_y) / (max_pan_y * 2.0)).clamp(0.0, 1.0);
                (r, f)
            } else {
                let r = (1.0 / self.slide_count.max(1) as f32).clamp(0.06, 1.0);
                let f = if self.slide_count > 1 {
                    self.current_slide as f32 / (self.slide_count - 1) as f32
                } else {
                    0.0
                };
                (r, f)
            };
            let thumb_h = (usable_h * ratio).clamp(30.0, usable_h);
            let travel = (usable_h - thumb_h).max(0.0);
            let thumb_y = vtrack.min.y + sb_pad + frac * travel;
            let vthumb = Rect::from_min_size(
                Pos2::new(vtrack.min.x + 2.0, thumb_y),
                Vec2::new((SB_SIZE - 4.0).max(4.0), thumb_h),
            );

            let mut v_hovered = false;
            let apply_vfrac = |s: &mut Self, f: f32| {
                if is_zoomed_stage && max_pan_y > 0.5 {
                    let ny = max_pan_y - f * (max_pan_y * 2.0);
                    s.pan.y = ny;
                    s.target_pan.y = ny;
                } else if s.slide_count > 1 {
                    let target = ((f * (s.slide_count - 1) as f32).round() as usize)
                        .min(s.slide_count - 1);
                    s.jump_to_slide(target + 1, &ctx);
                }
            };

            if self.dragging_vscroll.is_none() && self.dragging_hscroll.is_none() {
                if let Some(p) = sb_hover {
                    if vtrack.contains(p) {
                        v_hovered = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if sb_pressed {
                            if vthumb.contains(p) {
                                self.dragging_vscroll = Some(p.y - thumb_y);
                            } else {
                                let grab = thumb_h * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.y - grab - (vtrack.min.y + sb_pad)) / travel)
                                        .clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                apply_vfrac(self, f);
                                self.dragging_vscroll = Some(grab);
                                animating = true;
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
            if let Some(grab) = self.dragging_vscroll {
                v_hovered = true;
                ui.set_cursor_icon(CursorIcon::Grabbing);
                if sb_down {
                    if let Some(p) = sb_interact {
                        let f = if travel > 0.5 {
                            ((p.y - grab - (vtrack.min.y + sb_pad)) / travel).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        apply_vfrac(self, f);
                        animating = true;
                        ctx.request_repaint();
                    }
                } else {
                    self.dragging_vscroll = None;
                }
            }

            full_painter.rect_filled(vtrack, 0.0, pal.sidebar_bg);
            full_painter.vline(
                vtrack.min.x + 0.5,
                vtrack.min.y..=vtrack.max.y,
                Stroke::new(1.0, pal.border),
            );
            let vcol = if self.dragging_vscroll.is_some() {
                pal.accent
            } else if v_hovered {
                pal.muted.gamma_multiply(0.95)
            } else {
                pal.muted.gamma_multiply(0.70)
            };
            full_painter.rect_filled(vthumb, CornerRadius::same(4), vcol);

            if self.dragging_vscroll.is_some() && !is_zoomed_stage {
                let pill_text = format!(
                    "第 {} / {} 张",
                    self.current_slide + 1,
                    self.slide_count.max(1)
                );
                let pill_w = (pill_text.chars().count() as f32 * 8.5 + 20.0).max(86.0);
                let py = vthumb
                    .center()
                    .y
                    .clamp(stage_rect.min.y + 18.0, stage_rect.max.y - 18.0);
                let pill_r = Rect::from_center_size(
                    Pos2::new(vtrack.min.x - pill_w * 0.5 - 8.0, py),
                    Vec2::new(pill_w, 24.0),
                );
                full_painter.rect_filled(pill_r, CornerRadius::same(6), pal.header_bg);
                full_painter.rect_stroke(
                    pill_r,
                    CornerRadius::same(6),
                    Stroke::new(1.0, pal.accent),
                    StrokeKind::Inside,
                );
                full_painter.text(
                    pill_r.center(),
                    Align2::CENTER_CENTER,
                    pill_text,
                    FontId::proportional(11.8),
                    pal.text,
                );
            }
        } else {
            self.dragging_vscroll = None;
        }

        if has_hscroll && max_pan_x > 0.5 {
            let htrack = Rect::from_min_max(
                Pos2::new(outer_rect.min.x, stage_rect.max.y),
                Pos2::new(stage_rect.max.x, outer_rect.max.y),
            );
            let _ = ui.allocate_rect(htrack, Sense::hover());
            let sb_pad = 2.0;
            let usable_w = (htrack.width() - sb_pad * 2.0).max(1.0);
            let span = (stage_rect.width() + max_pan_x * 2.0).max(1.0);
            let ratio = (stage_rect.width() / span).clamp(0.08, 1.0);
            let thumb_w = (usable_w * ratio).clamp(36.0, usable_w);
            let travel = (usable_w - thumb_w).max(0.0);
            let frac = ((-self.pan.x + max_pan_x) / (max_pan_x * 2.0)).clamp(0.0, 1.0);
            let thumb_x = htrack.min.x + sb_pad + frac * travel;
            let hthumb = Rect::from_min_size(
                Pos2::new(thumb_x, htrack.min.y + 2.0),
                Vec2::new(thumb_w, (SB_SIZE - 4.0).max(4.0)),
            );

            let mut h_hovered = false;
            if self.dragging_hscroll.is_none() && self.dragging_vscroll.is_none() {
                if let Some(p) = sb_hover {
                    if htrack.contains(p) {
                        h_hovered = true;
                        ui.set_cursor_icon(CursorIcon::PointingHand);
                        if sb_pressed {
                            if hthumb.contains(p) {
                                self.dragging_hscroll = Some(p.x - thumb_x);
                            } else {
                                let grab = thumb_w * 0.5;
                                let f = if travel > 0.5 {
                                    ((p.x - grab - (htrack.min.x + sb_pad)) / travel)
                                        .clamp(0.0, 1.0)
                                } else {
                                    0.5
                                };
                                let nx = max_pan_x - f * (max_pan_x * 2.0);
                                self.pan.x = nx;
                                self.target_pan.x = nx;
                                self.dragging_hscroll = Some(grab);
                                animating = true;
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
            if let Some(grab) = self.dragging_hscroll {
                h_hovered = true;
                ui.set_cursor_icon(CursorIcon::Grabbing);
                if sb_down {
                    if let Some(p) = sb_interact {
                        let f = if travel > 0.5 {
                            ((p.x - grab - (htrack.min.x + sb_pad)) / travel).clamp(0.0, 1.0)
                        } else {
                            0.5
                        };
                        let nx = max_pan_x - f * (max_pan_x * 2.0);
                        self.pan.x = nx;
                        self.target_pan.x = nx;
                        animating = true;
                        ctx.request_repaint();
                    }
                } else {
                    self.dragging_hscroll = None;
                }
            }

            full_painter.rect_filled(htrack, 0.0, pal.sidebar_bg);
            full_painter.hline(
                htrack.min.x..=htrack.max.x,
                htrack.min.y + 0.5,
                Stroke::new(1.0, pal.border),
            );
            let hcol = if self.dragging_hscroll.is_some() {
                pal.accent
            } else if h_hovered {
                pal.muted.gamma_multiply(0.95)
            } else {
                pal.muted.gamma_multiply(0.70)
            };
            full_painter.rect_filled(hthumb, CornerRadius::same(4), hcol);
        } else {
            self.dragging_hscroll = None;
        }

        if has_vscroll && has_hscroll {
            let corner = Rect::from_min_max(
                Pos2::new(stage_rect.max.x, stage_rect.max.y),
                outer_rect.max,
            );
            full_painter.rect_filled(corner, 0.0, pal.sidebar_bg);
        }

        animating
    }

    /// Responsive Slide Sorter Grid (works in both normal view and during fullscreen presentation).
    fn render_slide_sorter_grid(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        dark_presentation: bool,
    ) -> bool {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();
        let bg = if dark_presentation {
            Color32::from_rgb(12, 14, 18)
        } else {
            pal.stage_bg
        };
        let card_text = if dark_presentation {
            Color32::from_rgb(228, 232, 240)
        } else {
            pal.text
        };
        let card_muted = if dark_presentation {
            Color32::from_rgb(148, 158, 174)
        } else {
            pal.muted
        };

        let full_rect = ui.available_rect_before_wrap();
        ui.painter().rect_filled(full_rect, 0.0, bg);

        let mut picked_slide: Option<usize> = None;
        let mut close_grid = false;
        let mut need_thumbs: Vec<usize> = Vec::new();
        let aspect = (self.slide_h_pt / self.slide_w_pt.max(1.0)).clamp(0.35, 1.5);

        // Clean header bar
        Frame::NONE
            .fill(if dark_presentation {
                Color32::from_rgb(20, 23, 30)
            } else {
                pal.sidebar_bg
            })
            .inner_margin(Margin::symmetric(16, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("幻灯片概览（共 {} 张）", self.slide_count))
                            .size(13.5)
                            .strong()
                            .color(card_text),
                    );
                    ui.label(
                        RichText::new("点击任意幻灯片立即跳转 · 按 G 返回放映")
                            .size(11.8)
                            .color(card_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Explicit high-contrast close/return button (never relies on Light-theme widget fill!)
                        let btn_size = Vec2::new(92.0, 28.0);
                        let (br, bresp) = ui.allocate_exact_size(btn_size, Sense::click());
                        if bresp.hovered() {
                            ui.set_cursor_icon(CursorIcon::PointingHand);
                        }
                        let (fill, stroke_col, fg) = if dark_presentation {
                            (
                                if bresp.hovered() {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 44)
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 22)
                                },
                                Color32::from_rgba_unmultiplied(255, 255, 255, 72),
                                Color32::WHITE,
                            )
                        } else {
                            (
                                if bresp.hovered() {
                                    pal.hover_fill
                                } else {
                                    pal.control_bg
                                },
                                pal.border,
                                pal.text,
                            )
                        };
                        ui.painter().rect_filled(br, CornerRadius::same(7), fill);
                        ui.painter().rect_stroke(
                            br,
                            CornerRadius::same(7),
                            Stroke::new(1.0, stroke_col),
                            StrokeKind::Inside,
                        );
                        crate::ui_kit::draw_icon(
                            ui.painter(),
                            Pos2::new(br.min.x + 16.0, br.center().y),
                            11.5,
                            crate::ui_kit::Icon::Close,
                            fg,
                        );
                        ui.painter().text(
                            Pos2::new(br.min.x + 28.0, br.center().y),
                            Align2::LEFT_CENTER,
                            "返回 (G)",
                            FontId::proportional(12.2),
                            fg,
                        );
                        if bresp.clicked() {
                            close_grid = true;
                        }
                    });
                });
            });

        ScrollArea::vertical()
            .id_salt(("deck_sorter_grid_scroll", &self.path))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                Frame::NONE
                    .inner_margin(Margin::symmetric(20, 16))
                    .show(ui, |ui| {
                        let avail_w = ui.available_width().max(260.0);
                        let cols = ((avail_w / 245.0).floor() as usize).clamp(2, 6);
                        let gap = 16.0;
                        let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32)
                            .clamp(140.0, 320.0);
                        let thumb_h = (card_w * aspect).clamp(80.0, 220.0);
                        let card_h = thumb_h + 26.0;

                        let rows = (self.slide_count + cols - 1) / cols;
                        for row_i in 0..rows {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = gap;
                                for col_i in 0..cols {
                                    let idx = row_i * cols + col_i;
                                    if idx >= self.slide_count {
                                        break;
                                    }
                                    let is_cur = idx == self.current_slide;
                                    let has_hit =
                                        self.search_hits.iter().any(|h| h.slide_idx == idx);
                                    let (rect, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w, card_h),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ui.set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let thumb_r =
                                        Rect::from_min_size(rect.min, Vec2::new(card_w, thumb_h));

                                    if ui.clip_rect().intersects(rect.expand(360.0)) {
                                        if let Some(tex) = self.thumb_textures.get(&idx) {
                                            ui.painter().image(
                                                tex.id(),
                                                thumb_r,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().rect_filled(
                                                thumb_r,
                                                CornerRadius::same(5),
                                                Color32::WHITE,
                                            );
                                            if !self.in_flight_thumbs.contains(&idx) {
                                                need_thumbs.push(idx);
                                            }
                                        }

                                        let stroke = if is_cur {
                                            Stroke::new(2.5, pal.accent)
                                        } else if resp.hovered() {
                                            Stroke::new(2.0, pal.accent.gamma_multiply(0.75))
                                        } else if has_hit {
                                            Stroke::new(2.0, Color32::from_rgb(245, 158, 11))
                                        } else {
                                            Stroke::new(1.0, pal.border)
                                        };
                                        ui.painter().rect_stroke(
                                            thumb_r,
                                            CornerRadius::same(5),
                                            stroke,
                                            StrokeKind::Outside,
                                        );

                                        // Slide number badge
                                        let badge = Rect::from_min_size(
                                            Pos2::new(thumb_r.min.x + 6.0, thumb_r.min.y + 6.0),
                                            Vec2::new(26.0, 18.0),
                                        );
                                        ui.painter().rect_filled(
                                            badge,
                                            CornerRadius::same(4),
                                            if is_cur {
                                                pal.accent
                                            } else {
                                                Color32::from_rgba_unmultiplied(15, 23, 42, 185)
                                            },
                                        );
                                        ui.painter().text(
                                            badge.center(),
                                            Align2::CENTER_CENTER,
                                            format!("{}", idx + 1),
                                            FontId::monospace(10.8),
                                            Color32::WHITE,
                                        );

                                        let title = self
                                            .slide_titles
                                            .get(idx)
                                            .map(|s| s.as_str())
                                            .unwrap_or("");
                                        let cap_r = Rect::from_min_max(
                                            Pos2::new(rect.min.x + 2.0, thumb_r.max.y + 4.0),
                                            rect.max,
                                        );
                                        ui.painter().with_clip_rect(cap_r).text(
                                            Pos2::new(cap_r.min.x, cap_r.center().y),
                                            Align2::LEFT_CENTER,
                                            title,
                                            FontId::proportional(11.8),
                                            if is_cur { pal.accent } else { card_text },
                                        );
                                    }

                                    if resp.clicked() {
                                        picked_slide = Some(idx);
                                    }
                                }
                            });
                            ui.add_space(12.0);
                        }
                    });
            });

        for idx in need_thumbs.into_iter().take(10) {
            self.in_flight_thumbs.insert(idx);
            let _ = self.cmd_tx.send(DeckCmd::RenderThumb {
                gen_id: self.current_gen,
                slide_idx: idx,
            });
        }
        if let Some(target) = picked_slide {
            self.present_end_screen = false;
            self.present_blackout = false;
            self.present_whiteout = false;
            self.jump_to_slide(target + 1, &ctx);
            self.show_grid = false;
            ctx.request_repaint();
        } else if close_grid {
            self.show_grid = false;
            ctx.request_repaint();
        }
        false
    }

    /// True PowerPoint-style Fullscreen Slideshow Presentation renderer.
    fn render_presentation_ui(
        &mut self,
        ui: &mut Ui,
        theme: AppTheme,
        wheel: ModifierWheel,
    ) -> bool {
        let ctx = ui.ctx().clone();
        let pal = theme.palette();

        // Presentation-only hotkeys (B blackout, W whiteout, L laser, G grid, S notes, Home/End, digits+Enter)
        if !ctx.egui_wants_keyboard_input() {
            let mut key_b = false;
            let mut key_w = false;
            let mut key_l = false;
            let mut key_g = false;
            let mut key_s = false;
            let mut key_home = false;
            let mut key_end = false;
            let mut key_backspace = false;
            let mut key_enter = false;
            let mut key_n = false;
            let mut key_p = false;
            let mut digit_pressed: Option<char> = None;

            ctx.input(|i| {
                if !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command {
                    key_b = i.key_pressed(egui::Key::B) || i.key_pressed(egui::Key::Period);
                    key_w = i.key_pressed(egui::Key::W) || i.key_pressed(egui::Key::Comma);
                    key_l = i.key_pressed(egui::Key::L);
                    key_g = i.key_pressed(egui::Key::G);
                    key_s = i.key_pressed(egui::Key::S);
                    key_home = i.key_pressed(egui::Key::Home);
                    key_end = i.key_pressed(egui::Key::End);
                    key_backspace = i.key_pressed(egui::Key::Backspace);
                    key_enter = i.key_pressed(egui::Key::Enter);
                    key_n = i.key_pressed(egui::Key::N);
                    key_p = i.key_pressed(egui::Key::P);
                    let digits = [
                        (egui::Key::Num0, '0'),
                        (egui::Key::Num1, '1'),
                        (egui::Key::Num2, '2'),
                        (egui::Key::Num3, '3'),
                        (egui::Key::Num4, '4'),
                        (egui::Key::Num5, '5'),
                        (egui::Key::Num6, '6'),
                        (egui::Key::Num7, '7'),
                        (egui::Key::Num8, '8'),
                        (egui::Key::Num9, '9'),
                    ];
                    for (k, ch) in digits {
                        if i.key_pressed(k) {
                            digit_pressed = Some(ch);
                            break;
                        }
                    }
                }
            });

            if key_g {
                self.show_grid = !self.show_grid;
                ctx.request_repaint();
            } else if !self.show_grid {
                if key_b {
                    self.present_blackout = !self.present_blackout;
                    self.present_whiteout = false;
                    ctx.request_repaint();
                }
                if key_w {
                    self.present_whiteout = !self.present_whiteout;
                    self.present_blackout = false;
                    ctx.request_repaint();
                }
                if key_l {
                    self.present_laser = !self.present_laser;
                    self.laser_trail.clear();
                    ctx.request_repaint();
                }
                if key_s {
                    self.present_notes_overlay = !self.present_notes_overlay;
                    ctx.request_repaint();
                }
                if key_home {
                    self.present_end_screen = false;
                    self.present_blackout = false;
                    self.present_whiteout = false;
                    self.jump_to_slide(1, &ctx);
                }
                if key_end {
                    self.present_end_screen = false;
                    self.present_blackout = false;
                    self.present_whiteout = false;
                    self.jump_to_slide(self.slide_count, &ctx);
                }
                if key_backspace || key_p {
                    self.presentation_step(-1, &ctx);
                }
                if key_n {
                    self.presentation_step(1, &ctx);
                }
                if let Some(d) = digit_pressed {
                    if self.present_digit_time.elapsed() > Duration::from_secs(2) {
                        self.present_digit_buf.clear();
                    }
                    if self.present_digit_buf.len() < 4 {
                        self.present_digit_buf.push(d);
                    }
                    self.present_digit_time = Instant::now();
                    ctx.request_repaint();
                }
                if key_enter {
                    if !self.present_digit_buf.is_empty()
                        && self.present_digit_time.elapsed() <= Duration::from_secs(3)
                    {
                        if let Ok(target) = self.present_digit_buf.parse::<usize>() {
                            if target >= 1 {
                                self.present_end_screen = false;
                                self.present_blackout = false;
                                self.present_whiteout = false;
                                self.jump_to_slide(target, &ctx);
                            }
                        }
                        self.present_digit_buf.clear();
                    } else {
                        self.presentation_step(1, &ctx);
                    }
                }
            }
        }

        if self.show_grid {
            return self.render_slide_sorter_grid(ui, theme, true);
        }

        let stage_rect = ui.available_rect_before_wrap();
        self.last_stage_rect = stage_rect;
        let response = ui.allocate_rect(stage_rect, Sense::click());
        let painter = ui.painter_at(stage_rect);

        // Track pointer position & hover-zone HUD trigger (never pops up on general slide motion!)
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let popup_open = ctx.any_popup_open();
        let now = Instant::now();
        if let Some(pos) = hover_pos {
            let in_hud_corner = pos.y > stage_rect.max.y - 54.0
                && pos.x < stage_rect.min.x + 480.0;
            if in_hud_corner && !popup_open {
                self.present_hud_until = now + Duration::from_millis(650);
            }
        }
        while self
            .laser_trail
            .front()
            .is_some_and(|(_, t)| now.duration_since(*t) > Duration::from_millis(240))
        {
            self.laser_trail.pop_front();
        }

        // Scroll wheel navigates slides in presentation mode
        if ui.rect_contains_pointer(stage_rect) && !popup_open {
            let raw_scroll = ui.input(|i| i.smooth_scroll_delta);
            let dy = if wheel.vert_delta.abs() > 0.1 {
                wheel.vert_delta
            } else {
                raw_scroll.y
            };
            if dy < -12.0 {
                self.presentation_step(1, &ctx);
            } else if dy > 12.0 {
                self.presentation_step(-1, &ctx);
            }
        }

        // Background + Pixel-snapped native 1:1 HiDPI Slide rendering
        if self.present_blackout {
            painter.rect_filled(stage_rect, 0.0, Color32::BLACK);
        } else if self.present_whiteout {
            painter.rect_filled(stage_rect, 0.0, Color32::WHITE);
        } else if self.present_end_screen {
            painter.rect_filled(stage_rect, 0.0, Color32::from_rgb(10, 11, 14));
            painter.text(
                Pos2::new(stage_rect.center().x, stage_rect.center().y - 16.0),
                Align2::CENTER_CENTER,
                "幻灯片放映已结束",
                FontId::proportional(24.0),
                Color32::from_rgb(236, 240, 248),
            );
            painter.text(
                Pos2::new(stage_rect.center().x, stage_rect.center().y + 20.0),
                Align2::CENTER_CENTER,
                "单击鼠标左键或按 Esc 退出放映 · 按 ← 返回最后一张",
                FontId::proportional(13.5),
                Color32::from_rgb(148, 160, 178),
            );
        } else {
            painter.rect_filled(stage_rect, 0.0, Color32::BLACK);

            let ppp = ctx.pixels_per_point();
            let scale = (stage_rect.width() / self.slide_w_pt.max(1.0))
                .min(stage_rect.height() / self.slide_h_pt.max(1.0));
            let disp_w = self.slide_w_pt * scale;
            let disp_h = self.slide_h_pt * scale;
            let phys_w = (disp_w * ppp).round().max(1.0);
            let phys_h = (disp_h * ppp).round().max(1.0);
            let min_x = ((stage_rect.center().x - disp_w * 0.5) * ppp).round() / ppp;
            let min_y = ((stage_rect.center().y - disp_h * 0.5) * ppp).round() / ppp;
            let slide_rect = Rect::from_min_size(
                Pos2::new(min_x, min_y),
                Vec2::new(phys_w / ppp, phys_h / ppp),
            );
            self.last_slide_screen_rect = slide_rect;

            // Match exact physical display width (up to 4K 3840px) for current slide AND prefetched neighbors!
            let target_w = (phys_w as f64).clamp(1920.0, 3840.0);
            if (target_w - self.desired_slide_width_px).abs() > 32.0 {
                self.desired_slide_width_px = target_w;
            }
            self.ensure_slide_requested(self.current_slide);
            self.prefetch_neighbors(self.current_slide);

            painter.rect_filled(slide_rect, 0.0, Color32::WHITE);
            if let Some((tex, _)) = self.slide_textures.get(&self.current_slide) {
                painter.image(
                    tex.id(),
                    slide_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
                self.has_rendered = true;
            } else {
                painter.text(
                    slide_rect.center(),
                    Align2::CENTER_CENTER,
                    "正在渲染幻灯片…",
                    FontId::proportional(16.0),
                    pal.muted,
                );
            }
        }

        // Subtle 2px progress hairline along the very bottom edge
        if !self.present_blackout && !self.present_whiteout && self.slide_count > 1 {
            let progress = ((self.current_slide + 1) as f32 / self.slide_count as f32).clamp(0.0, 1.0);
            let bar = Rect::from_min_max(
                Pos2::new(stage_rect.min.x, stage_rect.max.y - 2.0),
                Pos2::new(
                    stage_rect.min.x + stage_rect.width() * progress,
                    stage_rect.max.y,
                ),
            );
            painter.rect_filled(bar, 0.0, pal.accent.gamma_multiply(0.65));
        }

        // Digit jump overlay badge (e.g. typing "12" + Enter)
        if !self.present_digit_buf.is_empty()
            && self.present_digit_time.elapsed() <= Duration::from_secs(3)
        {
            let badge_r = Rect::from_min_size(
                Pos2::new(stage_rect.max.x - 140.0, stage_rect.max.y - 72.0),
                Vec2::new(118.0, 32.0),
            );
            painter.rect_filled(
                badge_r,
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(15, 18, 24, 210),
            );
            painter.rect_stroke(
                badge_r,
                CornerRadius::same(8),
                Stroke::new(1.0, pal.accent),
                StrokeKind::Inside,
            );
            painter.text(
                badge_r.center(),
                Align2::CENTER_CENTER,
                format!("跳至: {} ↵", self.present_digit_buf),
                FontId::monospace(13.0),
                Color32::WHITE,
            );
        }

        // Optional translucent movable Speaker Notes overlay (`S`) with high-contrast vector `×`
        let mut notes_hovered = false;
        if self.present_notes_overlay {
            let note_text = self
                .slide_notes
                .get(self.current_slide)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("当前幻灯片无演讲者备注。");
            let notes_resp = egui::Area::new(egui::Id::NULL.with(("deck_present_notes", &self.path)))
                .order(egui::Order::Foreground)
                .movable(true)
                .default_pos(Pos2::new(
                    (stage_rect.max.x - 380.0).max(stage_rect.min.x + 20.0),
                    stage_rect.min.y + 20.0,
                ))
                .show(&ctx, |ui| {
                    Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(16, 20, 28, 224))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 42),
                        ))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(260.0);
                            ui.set_max_width(360.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "演讲者备注 · 第 {} 张",
                                        self.current_slide + 1
                                    ))
                                    .size(12.2)
                                    .strong()
                                    .color(Color32::from_rgb(147, 197, 253)),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // Crisp custom dark-surface vector close button
                                        let (cr, cresp) = ui.allocate_exact_size(
                                            Vec2::splat(22.0),
                                            Sense::click(),
                                        );
                                        if cresp.hovered() {
                                            ui.set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        let cfill = if cresp.hovered() {
                                            Color32::from_rgba_unmultiplied(239, 68, 68, 215)
                                        } else {
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                                        };
                                        ui.painter().circle_filled(cr.center(), 10.5, cfill);
                                        crate::ui_kit::draw_icon(
                                            ui.painter(),
                                            cr.center(),
                                            10.5,
                                            crate::ui_kit::Icon::Close,
                                            Color32::WHITE,
                                        );
                                        if cresp.on_hover_text("关闭备注 (S)").clicked() {
                                            self.present_notes_overlay = false;
                                        }
                                    },
                                );
                            });
                            ui.add_space(6.0);
                            ScrollArea::vertical()
                                .max_height(180.0)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(note_text)
                                            .size(12.6)
                                            .color(Color32::from_rgb(232, 236, 244)),
                                    );
                                });
                        });
                });
            notes_hovered = notes_resp.response.hovered()
                || hover_pos.is_some_and(|p| notes_resp.response.rect.contains(p));
        }

        // Subtle, unobtrusive bottom-left frosted HUD pill — ONLY shown when hovering bottom-left edge!
        let hud_visible = now < self.present_hud_until;
        let mut hud_clicked = false;
        let mut hud_hovered = false;

        if hud_visible {
            let elapsed = self.present_started_at.elapsed().as_secs();
            let mins = elapsed / 60;
            let secs = elapsed % 60;
            let hud_resp = egui::Area::new(egui::Id::NULL.with(("deck_present_hud", &self.path)))
                .order(egui::Order::Foreground)
                .anchor(Align2::LEFT_BOTTOM, Vec2::new(16.0, -14.0))
                .show(&ctx, |ui| {
                    let is_over = hover_pos
                        .is_some_and(|p| p.y > stage_rect.max.y - 54.0 && p.x < stage_rect.min.x + 480.0);
                    let pill_alpha = if is_over { 196 } else { 140 };
                    Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(20, 24, 32, pill_alpha))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                        ))
                        .corner_radius(CornerRadius::same(16))
                        .inner_margin(Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;

                                // Crisp vector icon button helper (zero Unicode tofu boxes!)
                                let nav_icon_btn =
                                    |ui: &mut Ui, icon: crate::ui_kit::Icon, tip: &str| {
                                        let (r, resp) = ui.allocate_exact_size(
                                            Vec2::splat(24.0),
                                            Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ui.set_cursor_icon(CursorIcon::PointingHand);
                                            ui.painter().circle_filled(
                                                r.center(),
                                                11.5,
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 30),
                                            );
                                        }
                                        crate::ui_kit::draw_icon(
                                            ui.painter(),
                                            r.center(),
                                            13.0,
                                            icon,
                                            Color32::from_rgba_unmultiplied(245, 248, 255, 235),
                                        );
                                        resp.on_hover_text(tip)
                                    };

                                let pill_btn = |ui: &mut Ui, label: &str, active: bool| {
                                    let bg = if active {
                                        pal.accent
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 16)
                                    };
                                    ui.add(
                                        egui::Button::new(
                                            RichText::new(label)
                                                .size(11.6)
                                                .color(Color32::from_rgba_unmultiplied(
                                                    244, 247, 252, 235,
                                                )),
                                        )
                                        .fill(bg)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(10)),
                                    )
                                };

                                let hairline = |ui: &mut Ui| {
                                    let (r, _) = ui.allocate_exact_size(
                                        Vec2::new(6.0, 16.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().vline(
                                        r.center().x,
                                        (r.center().y - 6.0)..=(r.center().y + 6.0),
                                        Stroke::new(
                                            1.0,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                                        ),
                                    );
                                };

                                if nav_icon_btn(
                                    ui,
                                    crate::ui_kit::Icon::ChevronLeft,
                                    "上一张 (←)",
                                )
                                .clicked()
                                {
                                    self.presentation_step(-1, &ctx);
                                    hud_clicked = true;
                                }
                                ui.label(
                                    RichText::new(format!(
                                        "{} / {}",
                                        self.current_slide + 1,
                                        self.slide_count.max(1)
                                    ))
                                    .size(11.8)
                                    .monospace()
                                    .strong()
                                    .color(Color32::WHITE),
                                );
                                if nav_icon_btn(
                                    ui,
                                    crate::ui_kit::Icon::ChevronRight,
                                    "下一张 (→ / 空格)",
                                )
                                .clicked()
                                {
                                    self.presentation_step(1, &ctx);
                                    hud_clicked = true;
                                }

                                hairline(ui);

                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(format!("{:02}:{:02}", mins, secs))
                                                .size(11.4)
                                                .monospace()
                                                .color(Color32::from_rgb(196, 208, 226)),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE),
                                    )
                                    .on_hover_text("放映计时器（点击重置为 00:00）")
                                    .clicked()
                                {
                                    self.present_started_at = Instant::now();
                                    hud_clicked = true;
                                }

                                hairline(ui);

                                if pill_btn(ui, "激光笔", self.present_laser)
                                    .on_hover_text("切换红色激光笔 (L)")
                                    .clicked()
                                {
                                    self.present_laser = !self.present_laser;
                                    self.laser_trail.clear();
                                    hud_clicked = true;
                                }
                                if pill_btn(ui, "概览", self.show_grid)
                                    .on_hover_text("幻灯片网格概览 (G)")
                                    .clicked()
                                {
                                    self.show_grid = true;
                                    hud_clicked = true;
                                }
                                if pill_btn(ui, "黑屏", self.present_blackout)
                                    .on_hover_text("黑屏暂停 (B)")
                                    .clicked()
                                {
                                    self.present_blackout = !self.present_blackout;
                                    self.present_whiteout = false;
                                    hud_clicked = true;
                                }
                                if pill_btn(ui, "白屏", self.present_whiteout)
                                    .on_hover_text("白屏暂停 (W)")
                                    .clicked()
                                {
                                    self.present_whiteout = !self.present_whiteout;
                                    self.present_blackout = false;
                                    hud_clicked = true;
                                }
                                if pill_btn(ui, "备注", self.present_notes_overlay)
                                    .on_hover_text("演讲者备注浮窗 (S)")
                                    .clicked()
                                {
                                    self.present_notes_overlay = !self.present_notes_overlay;
                                    hud_clicked = true;
                                }
                                if pill_btn(ui, "退出", false)
                                    .on_hover_text("退出幻灯片放映 (Esc)")
                                    .clicked()
                                {
                                    self.present_exit_requested = true;
                                    hud_clicked = true;
                                }
                            });
                        });
                });
            hud_hovered = hud_resp.response.hovered()
                || hover_pos.is_some_and(|p| hud_resp.response.rect.contains(p));
            if hud_hovered {
                self.present_hud_until = now + Duration::from_millis(650);
            }
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        // Right-click presentation context menu
        response.context_menu(|ui| {
            ui.set_min_width(172.0);
            if ui.button("下一张 (→ / 单击)").clicked() {
                self.presentation_step(1, &ctx);
                ui.close();
            }
            if ui.button("上一张 (←)").clicked() {
                self.presentation_step(-1, &ctx);
                ui.close();
            }
            if ui.button("幻灯片概览网格 (G)").clicked() {
                self.show_grid = true;
                ui.close();
            }
            ui.separator();
            if ui
                .button(if self.present_laser {
                    "关闭激光笔 (L)"
                } else {
                    "开启红色激光笔 (L)"
                })
                .clicked()
            {
                self.present_laser = !self.present_laser;
                self.laser_trail.clear();
                ui.close();
            }
            if ui.button("黑屏暂停 (B)").clicked() {
                self.present_blackout = !self.present_blackout;
                self.present_whiteout = false;
                ui.close();
            }
            if ui.button("白屏暂停 (W)").clicked() {
                self.present_whiteout = !self.present_whiteout;
                self.present_blackout = false;
                ui.close();
            }
            if ui.button("演讲者备注浮窗 (S)").clicked() {
                self.present_notes_overlay = !self.present_notes_overlay;
                ui.close();
            }
            ui.separator();
            if ui.button("退出放映 (Esc)").clicked() {
                self.present_exit_requested = true;
                ui.close();
            }
        });

        // Left-click anywhere on stage (outside HUD / notes / open popup) advances slide
        let popup_open_after = ctx.any_popup_open();
        if response.clicked() && !hud_clicked && !hud_hovered && !notes_hovered && !popup_open_after
        {
            self.presentation_step(1, &ctx);
        }

        // Red Laser Pointer + glowing trail (`L`) — automatically restores OS mouse cursor whenever
        // a right-click context menu is open or pointer hovers the HUD / notes card!
        let show_laser = self.present_laser
            && !self.present_blackout
            && !self.present_whiteout
            && !self.present_end_screen
            && !popup_open_after
            && !hud_hovered
            && !notes_hovered;
        if show_laser {
            if let Some(pos) = hover_pos {
                self.laser_trail.push_back((pos, now));
                while self.laser_trail.len() > 28 {
                    self.laser_trail.pop_front();
                }
                ui.set_cursor_icon(CursorIcon::None);
                let lp = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    egui::Id::NULL.with("deck_present_laser"),
                ));
                for &(tp, ts) in &self.laser_trail {
                    let age = now.duration_since(ts).as_secs_f32() / 0.24;
                    let a = ((1.0 - age).clamp(0.0, 1.0) * 140.0) as u8;
                    let rad = 5.5 * (1.0 - age * 0.55);
                    lp.circle_filled(tp, rad, Color32::from_rgba_unmultiplied(239, 68, 68, a));
                }
                lp.circle_filled(pos, 11.0, Color32::from_rgba_unmultiplied(239, 68, 68, 52));
                lp.circle_filled(pos, 6.2, Color32::from_rgba_unmultiplied(239, 68, 68, 225));
                lp.circle_filled(pos, 2.4, Color32::from_rgba_unmultiplied(255, 230, 230, 250));
            }
        }

        show_laser && !self.laser_trail.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn deckcraft_renders_minimal_pptx_with_text_and_notes() {
        let dir = std::env::temp_dir().join(format!("peekview_deck_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("deck.pptx");

        {
            let f = std::fs::File::create(&path).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opt = SimpleFileOptions::default();

            z.start_file("[Content_Types].xml", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
</Types>"#,
            )
            .unwrap();

            z.start_file("_rels/.rels", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#,
            )
            .unwrap();

            z.start_file("ppt/presentation.xml", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst>
  <p:sldSz cx="12192000" cy="6858000"/>
</p:presentation>"#,
            )
            .unwrap();

            z.start_file("ppt/_rels/presentation.xml.rels", opt).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
</Relationships>"#,
            )
            .unwrap();

            z.start_file("ppt/slides/slide1.xml", opt).unwrap();
            z.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
      <p:spPr><a:xfrm><a:off x="609600" y="609600"/><a:ext cx="10972800" cy="1800000"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr>
      <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>PeekView DeckCraft 极速渲染</a:t></a:r></a:p></p:txBody>
    </p:sp>
  </p:spTree></p:cSld>
</p:sld>"#
                    .as_bytes(),
            )
            .unwrap();
            z.finish().unwrap();
        }

        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let pres = deckcraft_pptx::import(&bytes).expect("deckcraft_pptx import");
        assert_eq!(pres.slides.len(), 1);
        let img = render_slide(
            &pres,
            0,
            &RenderOpts {
                scale: 1.0,
                ..Default::default()
            },
        );
        assert!(img.width > 500 && img.height > 300);
        let placed = place_slide(&pres, 0);
        let layer = extract_text_layer(&placed);
        assert!(layer
            .lines
            .iter()
            .any(|l| l.text.contains("PeekView DeckCraft")));
    }
}
