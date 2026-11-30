// File type classification (extension + magic bytes), natural-sorted folder image listing,
// and human-readable byte formatting.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Pdf,
    Markdown,
    Table { delimiter: u8 },
    Spreadsheet,
    Word,
    Slides,
    Text,
}

impl FileKind {
    pub fn badge(self) -> &'static str {
        match self {
            FileKind::Image => "IMG",
            FileKind::Pdf => "PDF",
            FileKind::Markdown => "MD",
            FileKind::Table { delimiter: b'\t' } => "TSV",
            FileKind::Table { .. } => "CSV",
            FileKind::Spreadsheet => "XLS",
            FileKind::Word => "DOCX",
            FileKind::Slides => "PPTX",
            FileKind::Text => "TXT",
        }
    }

    pub fn detect(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "svg" => {
                return FileKind::Image;
            }
            "pdf" => return FileKind::Pdf,
            "md" | "markdown" | "mdown" | "mkd" => return FileKind::Markdown,
            "tsv" | "tab" => return FileKind::Table { delimiter: b'\t' },
            "csv" => return FileKind::Table { delimiter: b',' },
            "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => return FileKind::Spreadsheet,
            "docx" | "doc" => return FileKind::Word,
            "pptx" | "ppt" => return FileKind::Slides,
            "txt" | "log" | "json" | "yaml" | "yml" | "toml" | "xml" | "ini" | "cfg"
            | "rs" | "py" | "r" | "sh" | "ps1" | "c" | "cpp" | "h" | "hpp" | "js" | "ts"
            | "css" | "html" | "sql" | "bed" | "gff" | "gtf" | "vcf" | "sam" => {
                return FileKind::Text;
            }
            _ => {}
        }

        // Magic-byte fallback for extensionless or misnamed files.
        if let Ok(mut f) = File::open(path) {
            let mut head = [0u8; 32];
            if let Ok(n) = f.read(&mut head) {
                let h = &head[..n];
                if h.starts_with(b"%PDF-") {
                    return FileKind::Pdf;
                }
                if h.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
                    || h.starts_with(&[0xFF, 0xD8, 0xFF])
                    || h.starts_with(b"GIF87a")
                    || h.starts_with(b"GIF89a")
                    || h.starts_with(b"BM")
                    || h.starts_with(&[b'I', b'I', 42, 0])
                    || h.starts_with(&[b'M', b'M', 0, 42])
                    || (h.len() >= 12 && &h[0..4] == b"RIFF" && &h[8..12] == b"WEBP")
                {
                    return FileKind::Image;
                }
                if let Ok(s) = std::str::from_utf8(h) {
                    let trimmed = s.trim_start();
                    if trimmed.starts_with("<svg") || trimmed.starts_with("<?xml") {
                        if ext == "svg" {
                            return FileKind::Image;
                        }
                    }
                }
            }
        }

        FileKind::Text
    }
}

pub fn is_supported_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "svg"
    )
}

pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("svg"))
        .unwrap_or(false)
}

pub fn is_gif_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

/// Enumerate all supported images in the same folder as `current`, sorted naturally
/// by filename (`fig2.png` < `fig10.png`), returning `(sorted_paths, current_index)`.
pub fn list_sibling_images(current: &Path) -> (Vec<PathBuf>, usize) {
    let Some(parent) = current.parent() else {
        return (vec![current.to_path_buf()], 0);
    };
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(parent) {
        for entry in rd.flatten() {
            let p = entry.path();
            if is_supported_image_path(&p) {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_file() || ft.is_symlink() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        entries.push((name, p));
                    }
                }
            }
        }
    }

    entries.sort_by(|a, b| natord::compare_ignore_case(&a.0, &b.0));

    let cur_name = current
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase());
    let paths: Vec<PathBuf> = entries.into_iter().map(|(_, p)| p).collect();
    let idx = paths
        .iter()
        .position(|p| {
            p == current
                || p.file_name()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    == cur_name
        })
        .unwrap_or(0);

    if paths.is_empty() {
        (vec![current.to_path_buf()], 0)
    } else {
        (paths, idx)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sorts_sibling_images() {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_assets/fig2.png");
        if !p.exists() {
            return;
        }
        let (siblings, idx) = list_sibling_images(&p);
        let names: Vec<String> = siblings
            .iter()
            .filter_map(|s| s.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        let i1 = names.iter().position(|n| n == "fig1.png").unwrap();
        let i2 = names.iter().position(|n| n == "fig2.png").unwrap();
        let i10 = names.iter().position(|n| n == "fig10.png").unwrap();
        assert!(i1 < i2 && i2 < i10, "Expected natural order fig1 < fig2 < fig10, got {:?}", names);
        assert_eq!(idx, i2);
    }
}
