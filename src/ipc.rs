// Single-instance Windows Named Pipe IPC for instant hot-open when double-clicking
// a second file, plus native Windows 10/11 DWM dark title-bar helper.

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};

const PIPE_NAME: &str = r"\\.\pipe\peekview-single-instance-v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IpcOpenRequest {
    pub path: Option<PathBuf>,
    pub send_qpc: i64,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Try sending a file open request to an already-running PeekView instance.
/// Returns `true` if the running instance accepted the request (caller should exit immediately).
pub fn try_forward_to_running_instance(path: Option<&Path>, send_qpc: i64) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FlushFileBuffers, OPEN_EXISTING, WriteFile,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

    let wide_name = to_wide_null(PIPE_NAME);
    let handle = unsafe {
        CreateFileW(
            wide_name.as_ptr(),
            GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return false;
    }

    // Permit the running PeekView window to immediately jump to the foreground.
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
    }

    let req = IpcOpenRequest {
        path: path.map(|p| p.to_path_buf()),
        send_qpc,
    };
    if let Ok(mut payload) = serde_json::to_vec(&req) {
        payload.push(b'\n');
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                handle,
                payload.as_ptr(),
                payload.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        unsafe {
            FlushFileBuffers(handle);
            CloseHandle(handle);
        }
        return ok != 0 && written == payload.len() as u32;
    }

    unsafe {
        CloseHandle(handle);
    }
    false
}

/// Start a background Windows Named Pipe server that listens for subsequent
/// double-clicks / Explorer opens and wakes the UI immediately.
pub fn start_ipc_server(
    tx: Sender<IpcOpenRequest>,
    egui_ctx_slot: Arc<Mutex<Option<egui::Context>>>,
    hwnd_slot: Arc<AtomicIsize>,
) {
    std::thread::Builder::new()
        .name("peekview-ipc".to_string())
        .spawn(move || {
            use windows_sys::Win32::Foundation::{
                CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE,
            };
            use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_INBOUND, ReadFile};
            use windows_sys::Win32::System::Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_TYPE_BYTE, PIPE_WAIT,
            };

            let wide_name = to_wide_null(PIPE_NAME);

            loop {
                let pipe = unsafe {
                    CreateNamedPipeW(
                        wide_name.as_ptr(),
                        PIPE_ACCESS_INBOUND,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                        8,
                        4096,
                        4096,
                        0,
                        std::ptr::null(),
                    )
                };
                if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }

                let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
                let ok = connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                if ok {
                    let mut buf = Vec::with_capacity(1024);
                    let mut chunk = [0u8; 1024];
                    loop {
                        let mut read_bytes: u32 = 0;
                        let r = unsafe {
                            ReadFile(
                                pipe,
                                chunk.as_mut_ptr(),
                                chunk.len() as u32,
                                &mut read_bytes,
                                std::ptr::null_mut(),
                            )
                        };
                        if r == 0 || read_bytes == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read_bytes as usize]);
                        if buf.len() > 64 * 1024 {
                            break;
                        }
                    }

                    if let Ok(text) = std::str::from_utf8(&buf) {
                        for line in text.lines() {
                            if line.trim().is_empty() {
                                continue;
                            }
                            if let Ok(req) = serde_json::from_str::<IpcOpenRequest>(line) {
                                let _ = tx.send(req);
                                // Immediately unminimize and focus the native window.
                                let hwnd = hwnd_slot.load(Ordering::Relaxed);
                                if hwnd != 0 {
                                    bring_hwnd_to_front(hwnd);
                                }
                                if let Some(ctx) = egui_ctx_slot.lock().as_ref() {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                                    ctx.request_repaint();
                                }
                            }
                        }
                    }

                    unsafe {
                        DisconnectNamedPipe(pipe);
                    }
                }
                unsafe {
                    CloseHandle(pipe);
                }
            }
        })
        .ok();
}

/// Restore (if minimized) and activate the Win32 window immediately.
pub fn bring_hwnd_to_front(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    let h = hwnd as windows_sys::Win32::Foundation::HWND;
    unsafe {
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        }
        SetForegroundWindow(h);
    }
}

/// Apply Windows 10/11 immersive dark/light titlebar chrome via DWM.
pub fn apply_dwm_dark_mode(hwnd: isize, dark: bool) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    let value: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd as windows_sys::Win32::Foundation::HWND,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}
