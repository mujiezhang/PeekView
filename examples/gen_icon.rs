// Generates multi-resolution Windows .ico (16, 24, 32, 48, 64, 128, 256 px PNG-in-ICO)
// and a crisp 64x64 PNG runtime window icon from assets/icons/icon-02-prism-layers.svg.

use std::fs;
use std::io::Cursor;
use std::path::Path;

fn rasterize_svg(tree: &resvg::usvg::Tree, size: u32) -> Vec<u8> {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("pixmap");
    let sz = tree.size();
    let sx = size as f32 / sz.width();
    let sy = size as f32 / sz.height();
    resvg::render(
        tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );
    // Un-premultiply RGBA for PNG/egui
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    rgba
}

fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let img = image::RgbaImage::from_raw(size, size, rgba.to_vec()).expect("rgba image");
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .expect("encode png");
    buf.into_inner()
}

fn build_multi_res_ico(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
    // ICONDIR header (6 bytes) + N * ICONDIRENTRY (16 bytes each) + PNG payloads.
    let count = entries.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (entries.len() as u32) * 16u32;
    for (size, png) in entries {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in entries {
        out.extend_from_slice(png);
    }
    out
}

fn main() {
    let svg_path = Path::new("assets/icons/icon-02-prism-layers.svg");
    let svg_bytes = fs::read(svg_path).expect("read svg");
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(&svg_bytes, &opt).expect("parse svg");

    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut entries = Vec::new();
    for s in sizes {
        let rgba = rasterize_svg(&tree, s);
        let png = encode_png(s, &rgba);
        if s == 64 {
            fs::write("assets/icons/peekview_64.png", &png).expect("write 64px png");
        }
        entries.push((s, png));
    }

    let ico = build_multi_res_ico(&entries);
    fs::write("assets/icons/peekview.ico", &ico).expect("write ico");
    println!(
        "Generated assets/icons/peekview.ico ({} bytes, {} sizes) & peekview_64.png",
        ico.len(),
        sizes.len()
    );
}
