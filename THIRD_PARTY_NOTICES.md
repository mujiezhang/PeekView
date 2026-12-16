# Third-Party Notices

PeekView is licensed under the MIT License (see `LICENSE`). It bundles or links against the following open-source components:

## PDFium (Prebuilt Windows x64 Binary)
- **Project**: [PDFium](https://pdfium.googlesource.com/pdfium/) via [bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries)
- **Bundled Version**: `160.0.8179.0` (see `third_party/pdfium/VERSION`)
- **License**: BSD-3-Clause / Apache-2.0 (see `third_party/pdfium/LICENSE` and `third_party/pdfium/licenses/`)

## Pure-Rust Office Engines (Storytold / ArtCraft)
- **[DeckCraft](https://github.com/storytold/deckcraft)** (`deckcraft-geom`, `deckcraft-model`, `deckcraft-fonts`, `deckcraft-text`, `deckcraft-pptx`, `deckcraft-ppt`, `deckcraft-render`) — MIT OR Apache-2.0
- **[WordCraft](https://github.com/storytold/wordcraft)** (`wordcraft-geom`, `wordcraft-doc`, `wordcraft-fonts`, `wordcraft-docx`, `wordcraft-docbin`, `wordcraft-layout`, `wordcraft-render`) — MIT OR Apache-2.0
- **[GridCraft](https://github.com/storytold/gridcraft)** (`gridcraft-core`, `gridcraft-model`, `gridcraft-numfmt`, `gridcraft-xlsx`) — MIT OR Apache-2.0
- **[craft-libs](https://github.com/storytold/craft-libs)** (shared OOXML / binary Office / DrawingML / metafile / math crates) — MIT OR Apache-2.0

## Key Rust Crates
- `egui` / `eframe` — MIT OR Apache-2.0
- `winit` — Apache-2.0
- `vello_cpu` / `kurbo` / `skrifa` / `harfrust` — MIT OR Apache-2.0
- `resvg` / `usvg` — MIT OR Apache-2.0
- `image` / `gif` / `zune-jpeg` — MIT OR Apache-2.0
- `pulldown-cmark` — MIT
- `memmap2` / `memchr` / `crossbeam-channel` / `parking_lot` — MIT OR Apache-2.0
- `encoding_rs` / `chardetng` — Apache-2.0 OR MIT / MPL-2.0
- `rfd` / `arboard` / `serde` / `serde_json` / `windows-sys` / `windows-core` — MIT OR Apache-2.0
