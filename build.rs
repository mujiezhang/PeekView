// Build script for PeekView:
// 1. Copies pdfium.dll beside the compiled binary so `cargo run` and Release builds find PDFium.
// 2. Embed the Windows application icon and Cargo version in peekview.exe so
//    Explorer shows the current release in the file properties.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=third_party/pdfium/bin/pdfium.dll");
    println!("cargo:rerun-if-changed=assets/icons/peekview.ico");
    println!("cargo:rerun-if-changed=assets/icons/peekview.rc");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // 1. Copy pdfium.dll beside target binary
    let dll_src = manifest_dir.join("third_party/pdfium/bin/pdfium.dll");
    if dll_src.exists() {
        if let Some(profile_dir) = out_dir.ancestors().nth(3) {
            let dll_dst = profile_dir.join("pdfium.dll");
            let should_copy = match (fs::metadata(&dll_src), fs::metadata(&dll_dst)) {
                (Ok(s), Ok(d)) => s.len() != d.len(),
                (Ok(_), Err(_)) => true,
                _ => false,
            };
            if should_copy {
                let _ = fs::copy(&dll_src, &dll_dst);
            }
        }
    } else {
        println!(
            "cargo:warning=pdfium.dll not found at {}",
            dll_src.display()
        );
    }

    // 2. Embed multi-resolution Windows PE icon via windres (GNU) or rc.exe / llvm-rc (MSVC)
    let rc_path = manifest_dir.join("assets/icons/peekview.rc");
    let ico_path = manifest_dir.join("assets/icons/peekview.ico");
    if cfg!(target_os = "windows") && rc_path.exists() && ico_path.exists() {
        // Both rc.exe and windres accept a generated resource file. Keep the
        // numeric fields and the strings in sync with the workspace version.
        let version = env!("CARGO_PKG_VERSION");
        let numbers = format!(
            "{},{},{},0",
            env!("CARGO_PKG_VERSION_MAJOR"),
            env!("CARGO_PKG_VERSION_MINOR"),
            env!("CARGO_PKG_VERSION_PATCH")
        );
        let template = fs::read_to_string(&rc_path).expect("read Windows resources");
        let rc_path = out_dir.join("peekview.rc");
        fs::write(
            &rc_path,
            template
                .replace("@VERSION_NUMBERS@", &numbers)
                .replace("@VERSION@", version),
        )
        .expect("write Windows resources");
        let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
        let icon_dir = manifest_dir.join("assets/icons");
        let mut embedded = false;

        if target_env == "msvc" {
            let res_file = out_dir.join("peekview_icon.res");
            for tool in ["rc.exe", "llvm-rc"] {
                if let Ok(status) = Command::new(tool)
                    .arg("/i")
                    .arg(&icon_dir)
                    .arg("/fo")
                    .arg(&res_file)
                    .arg(&rc_path)
                    .status()
                {
                    if status.success() && res_file.exists() {
                        println!("cargo:rustc-link-arg-bin=peekview={}", res_file.display());
                        embedded = true;
                        break;
                    }
                }
            }
        }

        if !embedded {
            let res_obj = out_dir.join("peekview_icon.o");
            for tool in ["windres", "x86_64-w64-mingw32-windres"] {
                if let Ok(status) = Command::new(tool)
                    .arg("-I")
                    .arg(&icon_dir)
                    .arg("-i")
                    .arg(&rc_path)
                    .arg("-o")
                    .arg(&res_obj)
                    .status()
                {
                    if status.success() && res_obj.exists() {
                        println!("cargo:rustc-link-arg-bin=peekview={}", res_obj.display());
                        break;
                    }
                }
            }
        }
    }
}
