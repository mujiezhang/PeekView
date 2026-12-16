//! Windows Shell thumbnail provider. Explorer supplies an IStream to its isolated
//! COM host and receives an owned, top-down 32-bit DIB. No PeekView window opens.
#![allow(non_snake_case)]

// Reuse the viewer's bindings, including its memory-backed PDF document lifetime.
#[allow(dead_code)]
#[path = "../../src/pdf_ffi.rs"]
mod pdf_ffi;
mod render;
#[path = "../../src/svg_fonts.rs"]
mod svg_fonts;

use std::ffi::c_void;
use std::ptr::{self, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, implement, interface};
use windows_sys::Win32::{
    Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CO_E_NOTINITIALIZED, E_FAIL,
        E_INVALIDARG, E_POINTER, ERROR_ALREADY_INITIALIZED, S_FALSE, S_OK,
    },
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, HBITMAP,
    },
    UI::Shell::{
        IStream_Read, IStream_Reset, IStream_Size, WTS_ALPHATYPE, WTSAT_ARGB, WTSAT_UNKNOWN,
    },
};

const CLSID: GUID = GUID::from_u128(0x4e73b6f8_58df_4f84_8032_f10811391981);
const MAX_BYTES: u64 = 128 * 1024 * 1024;

// ABI from unknwn.h, propsys.h and thumbcache.h. windows-core implements the
// shared IUnknown identity, QueryInterface and object reference counting.
#[interface("00000001-0000-0000-c000-000000000046")]
unsafe trait IClassFactory: IUnknown {
    fn CreateInstance(
        &self,
        outer: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
    fn LockServer(&self, lock: i32) -> HRESULT;
}
#[interface("b824b49d-22ac-4161-ac8a-9916e8fa3f7f")]
unsafe trait IInitializeWithStream: IUnknown {
    fn Initialize(&self, stream: *mut c_void, mode: u32) -> HRESULT;
}
#[interface("e357fccd-a995-4576-b01f-234630154e96")]
unsafe trait IThumbnailProvider: IUnknown {
    fn GetThumbnail(&self, side: u32, bitmap: *mut HBITMAP, alpha: *mut WTS_ALPHATYPE) -> HRESULT;
}

static LIVE: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);
struct Lifetime;
impl Lifetime {
    fn new() -> Self {
        LIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

#[implement(IClassFactory)]
struct Factory {
    _live: Lifetime,
}

impl IClassFactory_Impl for Factory_Impl {
    unsafe fn CreateInstance(
        &self,
        outer: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() || iid.is_null() {
            return HRESULT(E_POINTER);
        }
        unsafe { *out = null_mut() };
        if !outer.is_null() {
            return HRESULT(CLASS_E_NOAGGREGATION);
        }
        let instance: IThumbnailProvider = Provider {
            stream: OnceLock::new(),
            _live: Lifetime::new(),
        }
        .into();
        unsafe { instance.query(iid, out) }
    }
    unsafe fn LockServer(&self, lock: i32) -> HRESULT {
        if lock != 0 {
            LOCKS.fetch_add(1, Ordering::SeqCst);
        } else {
            let _ = LOCKS.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        }
        HRESULT(S_OK)
    }
}

#[implement(IInitializeWithStream, IThumbnailProvider)]
struct Provider {
    stream: OnceLock<IUnknown>,
    _live: Lifetime,
}
impl IInitializeWithStream_Impl for Provider_Impl {
    unsafe fn Initialize(&self, stream: *mut c_void, _mode: u32) -> HRESULT {
        // Hold a reference to the exact IStream pointer. Do not reopen files by name.
        let Some(borrowed) = (unsafe { IUnknown::from_raw_borrowed(&stream) }) else {
            return HRESULT(E_POINTER);
        };
        if self.stream.set(borrowed.clone()).is_err() {
            return HRESULT::from_win32(ERROR_ALREADY_INITIALIZED);
        }
        HRESULT(S_OK)
    }
}

fn read_stream(stream: &IUnknown) -> Option<Vec<u8>> {
    let mut size = 0;
    let raw = stream.as_raw();
    // Explorer's streams support seeking. Check the size before allocation, and
    // require an exact read, since the backing file may change during extraction.
    if unsafe { IStream_Size(raw, &mut size) } != S_OK
        || !(1..=MAX_BYTES).contains(&size)
        || unsafe { IStream_Reset(raw) } != S_OK
    {
        return None;
    }
    let mut bytes = vec![0u8; size as usize];
    if unsafe { IStream_Read(raw, bytes.as_mut_ptr().cast(), size as u32) } != S_OK {
        return None;
    }
    Some(bytes)
}

fn into_dib(mut image: render::Bitmap) -> Option<HBITMAP> {
    // Both renderers provide premultiplied RGBA (PDF is opaque). GDI uses BGRA.
    for px in image.rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: image.width as i32,
            biHeight: -(image.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = null_mut();
    let bitmap =
        unsafe { CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if bitmap.is_null() {
        return None;
    }
    unsafe { ptr::copy_nonoverlapping(image.rgba.as_ptr(), bits.cast(), image.rgba.len()) };
    Some(bitmap)
}

impl IThumbnailProvider_Impl for Provider_Impl {
    unsafe fn GetThumbnail(
        &self,
        side: u32,
        bitmap: *mut HBITMAP,
        alpha: *mut WTS_ALPHATYPE,
    ) -> HRESULT {
        if bitmap.is_null() || alpha.is_null() {
            return HRESULT(E_POINTER);
        }
        unsafe {
            *bitmap = null_mut();
            *alpha = WTSAT_UNKNOWN;
        }
        if side == 0 {
            return HRESULT(E_INVALIDARG);
        }
        let Some(stream) = self.stream.get() else {
            return HRESULT(CO_E_NOTINITIALIZED);
        };
        let Some(dib) = read_stream(stream)
            .and_then(|data| render::render(data, side))
            .and_then(into_dib)
        else {
            return HRESULT(E_FAIL);
        };
        unsafe {
            *bitmap = dib;
            *alpha = WTSAT_ARGB;
        }
        HRESULT(S_OK)
    }
}

/// # Safety
/// COM supplies readable CLSID and IID pointers and one writable interface slot.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if class.is_null() || iid.is_null() || out.is_null() {
        return HRESULT(E_POINTER);
    }
    unsafe { *out = null_mut() };
    if unsafe { *class } != CLSID {
        return HRESULT(CLASS_E_CLASSNOTAVAILABLE);
    }
    let factory: IClassFactory = Factory {
        _live: Lifetime::new(),
    }
    .into();
    unsafe { factory.query(iid, out) }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE.load(Ordering::SeqCst) != 0 || LOCKS.load(Ordering::SeqCst) != 0 {
        return HRESULT(S_FALSE);
    }
    render::clear_caches();
    HRESULT(S_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        Graphics::Gdi::{BITMAP, DeleteObject, GetObjectW},
        UI::Shell::SHCreateMemStream,
    };

    #[test]
    fn shell_activates_from_a_stream_and_owns_each_bitmap() {
        // Exercise the same ABI used by the surrogate, including QueryInterface,
        // repeat reads, invalid inputs, object ownership and unload accounting.
        unsafe {
            let mut slot = null_mut();
            assert_eq!(
                DllGetClassObject(&GUID::zeroed(), &IClassFactory::IID, &mut slot).0,
                CLASS_E_CLASSNOTAVAILABLE
            );
            DllGetClassObject(&CLSID, &IClassFactory::IID, &mut slot).unwrap();
            let factory = IClassFactory::from_raw(slot);
            factory.LockServer(1).unwrap();
            factory
                .CreateInstance(null_mut(), &IInitializeWithStream::IID, &mut slot)
                .unwrap();
            let init = IInitializeWithStream::from_raw(slot);
            let provider: IThumbnailProvider = init.cast().unwrap();
            let mut alpha = WTSAT_UNKNOWN;
            let mut dib = null_mut();
            assert_eq!(
                provider.GetThumbnail(128, &mut dib, &mut alpha).0,
                CO_E_NOTINITIALIZED
            );
            assert_eq!(init.Initialize(null_mut(), 0).0, E_POINTER);
            let svg = include_bytes!("../../test_assets/chart.svg");
            let stream = IUnknown::from_raw(SHCreateMemStream(svg.as_ptr(), svg.len() as u32));
            init.Initialize(stream.as_raw(), 0).unwrap();
            assert_eq!(
                init.Initialize(stream.as_raw(), 0),
                HRESULT::from_win32(ERROR_ALREADY_INITIALIZED)
            );
            drop(stream);
            drop(init);
            factory.LockServer(0).unwrap();
            drop(factory);
            assert_eq!(DllCanUnloadNow().0, S_FALSE);
            for n in [128, 256] {
                provider.GetThumbnail(n, &mut dib, &mut alpha).unwrap();
                let mut info = BITMAP::default();
                assert_ne!(
                    GetObjectW(
                        dib,
                        size_of::<BITMAP>() as i32,
                        (&mut info as *mut BITMAP).cast()
                    ),
                    0
                );
                assert_eq!(
                    (info.bmWidth, info.bmHeight, info.bmBitsPixel),
                    (n as i32, (n * 5 / 8) as i32, 32)
                );
                assert_eq!(alpha, WTSAT_ARGB);
                assert_ne!(DeleteObject(dib), 0);
            }
            drop(provider);
            assert_eq!(DllCanUnloadNow().0, S_OK);
        }
    }
}
