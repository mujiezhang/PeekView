// PeekView entry point:
// 1. Captures system-wide QPC start timestamp at process entry.
// 2. Checks single-instance Windows Named Pipe first -> hot-opens in existing window in <10 ms.
// 3. Starts parallel Windows font loader + target file preloader BEFORE OpenGL window creation
//    so decoding/rendering overlaps with GPU context init for minimal cold-start latency.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod encoding;
mod file_kind;
mod fonts;
mod ipc;
mod office_bridge;
mod pdf_ffi;
mod perf;
mod settings;
mod svg_fonts;
mod theme;
mod translator;
mod ui_kit;
mod viewer;

use app::{PeekViewApp, StartupPreload};
use file_kind::FileKind;
use perf::{BenchConfig, qpc_now};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicIsize;
use viewer::image::ImagePreload;
use viewer::pdf::PdfPreload;

struct CliArgs {
    file: Option<PathBuf>,
    new_window: bool,
    no_ipc: bool,
    bench: BenchConfig,
}

fn parse_cli() -> CliArgs {
    let mut args = std::env::args_os().skip(1);
    let mut file: Option<PathBuf> = None;
    let mut new_window = false;
    let mut no_ipc = false;
    let mut bench = BenchConfig::default();

    while let Some(arg) = args.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--new-window" => new_window = true,
            "--bench-no-ipc" => no_ipc = true,
            "--bench-auto-exit" => bench.auto_exit_after_readable = true,
            "--bench-exit-on-hot-open" => bench.exit_after_hot_open = true,
            "--bench-out" => {
                if let Some(p) = args.next() {
                    bench.out_json = Some(PathBuf::from(p));
                }
            }
            "--bench-stress" => {
                if let Some(n) = args.next() {
                    if let Ok(v) = n.to_string_lossy().parse::<u32>() {
                        bench.stress_scroll_frames = v;
                    }
                }
            }
            _ if !s.starts_with("--") && file.is_none() => {
                let p = PathBuf::from(&arg);
                file = Some(std::fs::canonicalize(&p).unwrap_or(p));
            }
            _ => {}
        }
    }

    CliArgs {
        file,
        new_window,
        no_ipc,
        bench,
    }
}

fn main() {
    // Isolated native Office/WPS/LibreOffice COM worker subprocess (`--office-convert`):
    // exits immediately without touching IPC, fonts, or creating any GUI window.
    if let Some(code) = office_bridge::maybe_run_worker_from_args() {
        std::process::exit(code);
    }

    let process_start_qpc = qpc_now();
    let cli = parse_cli();

    // Fast path: if another PeekView instance is already running, forward the path over
    // the Windows Named Pipe and exit immediately (~3-8 ms hot-open).
    if !cli.new_window && !cli.no_ipc {
        if ipc::try_forward_to_running_instance(cli.file.as_deref(), process_start_qpc) {
            std::process::exit(0);
        }
    }

    // Load persisted user preferences (<0.1 ms) so even Page 1 pre-render uses saved theme!
    let saved_settings = settings::PeekViewSettings::load();
    let initial_pdf_color = saved_settings.app_theme().pdf_color_mode();

    // Kick off Windows font reading in parallel with GPU/window creation (0 ms added cold-start!).
    let font_loader = fonts::spawn_font_loader();

    // Start preloading target file immediately in parallel with window creation!
    let preload = match cli.file {
        Some(path) if path.exists() => match FileKind::detect(&path) {
            FileKind::Image => StartupPreload::Image(ImagePreload::start(path)),
            FileKind::Pdf => StartupPreload::Pdf(PdfPreload::start(path, initial_pdf_color)),
            _ => StartupPreload::PendingPath(path),
        },
        Some(path) => StartupPreload::PendingPath(path),
        None => StartupPreload::None,
    };

    // Start single-instance Named Pipe server for future double-clicks.
    let egui_ctx_slot: Arc<parking_lot::Mutex<Option<egui::Context>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let hwnd_slot = Arc::new(AtomicIsize::new(0));
    let ipc_rx = if !cli.no_ipc {
        let (tx, rx) = crossbeam_channel::unbounded();
        ipc::start_ipc_server(tx, Arc::clone(&egui_ctx_slot), Arc::clone(&hwnd_slot));
        Some(rx)
    } else {
        None
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("PeekView")
        .with_inner_size([1280.0, 840.0])
        .with_min_inner_size([520.0, 360.0])
        .with_drag_and_drop(true);

    // Embed Icon #2 (Prism Layers) as runtime window/taskbar icon (takes <0.5 ms to decode 64x64 PNG).
    const ICON_PNG: &[u8] = include_bytes!("../assets/icons/peekview_64.png");
    if let Ok(img) = image::load_from_memory(ICON_PNG) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        viewport = viewport.with_icon(Arc::new(egui::IconData {
            rgba: rgba.into_raw(),
            width: w,
            height: h,
        }));
    }

    let mut native_options = eframe::NativeOptions {
        viewport,
        centered: true,
        renderer: eframe::Renderer::Glow,
        run_and_return: false,
        ..Default::default()
    };
    native_options.glow_options.vsync = true;

    let bench = cli.bench;
    let _ = eframe::run_native(
        "PeekView",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(PeekViewApp::new(
                cc,
                saved_settings,
                preload,
                font_loader,
                ipc_rx,
                egui_ctx_slot,
                hwnd_slot,
                process_start_qpc,
                bench,
            )))
        }),
    );

    // Exit immediately without blocking on detached prefetch/indexing threads.
    std::process::exit(0);
}
