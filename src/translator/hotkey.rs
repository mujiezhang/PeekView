// Native Win32 `WndProc` subclass monitor installed directly on PeekView's own `HWND`.
// Why WndProc subclassing instead of global `WH_KEYBOARD_LL`:
// - Zero global system hooks, zero extra threads, zero antivirus/UIPI/hook-chain issues!
// - Directly sees every `WM_KEYDOWN` / `WM_KEYUP` / `WM_MOUSEWHEEL` / `WM_LBUTTONDOWN` sent to
//   PeekView's own window BEFORE winit consumes or coalesces modifiers!
// - Detects BOTH clean standalone `Ctrl` tap (press + release within `max_tap_ms` without any
//   other key, wheel, click, or focus loss) AND `Ctrl+Alt+T` (even on AltGr keyboard layouts!).

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{Context, Pos2};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyTrigger {
    CtrlTap,
    Combo,
}

pub struct CtrlTapMonitor {
    rx: Receiver<HotkeyTrigger>,
    max_tap_ms: Arc<AtomicU64>,
}

impl CtrlTapMonitor {
    /// Install the native Win32 WndProc hotkey monitor on PeekView's window (`hwnd_val`).
    pub fn install(hwnd_val: isize, ctx: Context, initial_max_ms: u64) -> Self {
        let (tx, rx) = unbounded();
        let max_tap_ms = Arc::new(AtomicU64::new(initial_max_ms.clamp(150, 1000)));

        #[cfg(target_os = "windows")]
        if hwnd_val != 0 {
            install_wndproc_subclass(hwnd_val, ctx, tx, Arc::clone(&max_tap_ms));
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (hwnd_val, ctx, tx);
        }

        Self { rx, max_tap_ms }
    }

    pub fn set_max_tap_ms(&self, ms: u64) {
        self.max_tap_ms.store(ms.clamp(150, 1000), Ordering::Relaxed);
    }

    /// Drain pending triggers; returns the latest trigger if any fired since last frame.
    pub fn take_trigger(&self) -> Option<HotkeyTrigger> {
        let mut last = None;
        while let Ok(t) = self.rx.try_recv() {
            last = Some(t);
        }
        last
    }
}

/// Exact Win32 cursor query in egui logical points (works even before pointer moves after focus).
#[cfg(target_os = "windows")]
pub fn cursor_pos_in_client_logical(hwnd_val: isize, pixels_per_point: f32) -> Option<Pos2> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    if hwnd_val == 0 {
        return None;
    }
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut pt) == 0 {
            return None;
        }
        if ScreenToClient(hwnd_val as *mut std::ffi::c_void, &mut pt) == 0 {
            return None;
        }
    }
    let ppp = pixels_per_point.max(0.5);
    Some(Pos2::new(pt.x as f32 / ppp, pt.y as f32 / ppp))
}

#[cfg(not(target_os = "windows"))]
pub fn cursor_pos_in_client_logical(_hwnd_val: isize, _pixels_per_point: f32) -> Option<Pos2> {
    None
}

#[cfg(target_os = "windows")]
fn install_wndproc_subclass(
    hwnd_val: isize,
    ctx: Context,
    tx: Sender<HotkeyTrigger>,
    max_tap_ms: Arc<AtomicU64>,
) {
    use parking_lot::Mutex;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GWLP_WNDPROC, SetWindowLongPtrW, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
        WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
        WM_SYSKEYDOWN, WM_SYSKEYUP, WNDPROC,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }

    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12; // Alt
    const VK_LCONTROL: i32 = 0xA2;
    const VK_RCONTROL: i32 = 0xA3;
    const VK_T: usize = 0x54;

    struct SubclassState {
        orig_proc: WNDPROC,
        ctx: Context,
        tx: Sender<HotkeyTrigger>,
        max_tap_ms: Arc<AtomicU64>,
        ctrl_down_at: Option<Instant>,
        tainted: bool,
    }

    static SUBCLASS_STATE: OnceLock<Mutex<Option<SubclassState>>> = OnceLock::new();

    #[inline]
    fn key_down(vk: i32) -> bool {
        unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
    }

    unsafe extern "system" fn peekview_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let mut orig: WNDPROC = None;
        let mut fire: Option<(HotkeyTrigger, Context, Sender<HotkeyTrigger>)> = None;

        if let Some(lock) = SUBCLASS_STATE.get() {
            if let Some(st) = lock.lock().as_mut() {
                orig = st.orig_proc;
                match msg {
                    WM_KEYDOWN | WM_SYSKEYDOWN => {
                        let vk = wparam as i32;
                        let is_ctrl = vk == VK_CONTROL || vk == VK_LCONTROL || vk == VK_RCONTROL;
                        let is_repeat = ((lparam as usize) & (1usize << 30)) != 0;

                        if is_ctrl {
                            if !is_repeat && st.ctrl_down_at.is_none() {
                                let other_mods = key_down(VK_SHIFT) || key_down(VK_MENU);
                                st.ctrl_down_at = Some(Instant::now());
                                st.tainted = other_mods;
                            }
                        } else {
                            if st.ctrl_down_at.is_some() {
                                st.tainted = true;
                            }
                            if !is_repeat
                                && wparam == VK_T
                                && (key_down(VK_CONTROL)
                                    || key_down(VK_LCONTROL)
                                    || key_down(VK_RCONTROL))
                                && key_down(VK_MENU)
                            {
                                st.tainted = true;
                                fire = Some((HotkeyTrigger::Combo, st.ctx.clone(), st.tx.clone()));
                            }
                        }
                    }
                    WM_KEYUP | WM_SYSKEYUP => {
                        let vk = wparam as i32;
                        let is_ctrl = vk == VK_CONTROL || vk == VK_LCONTROL || vk == VK_RCONTROL;
                        if is_ctrl {
                            if !st.tainted && !key_down(VK_SHIFT) && !key_down(VK_MENU) {
                                if let Some(t0) = st.ctrl_down_at {
                                    let max_ms = st.max_tap_ms.load(Ordering::Relaxed);
                                    if t0.elapsed().as_millis() as u64 <= max_ms {
                                        fire = Some((
                                            HotkeyTrigger::CtrlTap,
                                            st.ctx.clone(),
                                            st.tx.clone(),
                                        ));
                                    }
                                }
                            }
                            st.ctrl_down_at = None;
                            st.tainted = false;
                        }
                    }
                    WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_LBUTTONDOWN | WM_RBUTTONDOWN
                    | WM_MBUTTONDOWN => {
                        if st.ctrl_down_at.is_some() {
                            st.tainted = true;
                        }
                    }
                    WM_KILLFOCUS => {
                        st.ctrl_down_at = None;
                        st.tainted = false;
                    }
                    _ => {}
                }
            }
        }

        if let Some((trig, ctx, tx)) = fire {
            let _ = tx.send(trig);
            ctx.request_repaint();
            unsafe {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }

        unsafe { CallWindowProcW(orig, hwnd, msg, wparam, lparam) }
    }

    let lock = SUBCLASS_STATE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock();
    if guard.is_some() {
        return;
    }

    unsafe {
        let prev = SetWindowLongPtrW(
            hwnd_val as HWND,
            GWLP_WNDPROC,
            peekview_wndproc as *const () as isize,
        );
        if prev != 0 {
            let orig_proc: WNDPROC = std::mem::transmute::<isize, WNDPROC>(prev);
            *guard = Some(SubclassState {
                orig_proc,
                ctx,
                tx,
                max_tap_ms,
                ctrl_down_at: None,
                tainted: false,
            });
        }
    }
}
