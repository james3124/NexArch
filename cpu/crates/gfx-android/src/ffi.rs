//! Raw FFI declarations for the NDK `ANativeWindow` API.
//!
//! The declarations mirror `<android/native_window.h>` and
//! `<android/native_window_jni.h>` exactly. They are hand-written (instead of
//! depending on `ndk-sys`) so the crate has no extra build-time dependency.

use core::ffi::c_void;

/// Opaque `ANativeWindow`. Only ever used behind a raw pointer.
#[repr(C)]
pub struct ANativeWindow {
    _private: [u8; 0],
}

/// Mirrors `ANativeWindow_Buffer`.
#[repr(C)]
pub struct ANativeWindow_Buffer {
    pub width: u32,
    pub height: u32,
    /// Row stride in pixels (may exceed `width`).
    pub stride: u32,
    /// `WINDOW_FORMAT_*` value.
    pub format: i32,
    pub bits: *mut c_void,
    pub reserved: [u32; 6],
}

impl ANativeWindow_Buffer {
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            width: 0,
            height: 0,
            stride: 0,
            format: 0,
            bits: core::ptr::null_mut(),
            reserved: [0; 6],
        }
    }
}

/// Mirrors `ARect` from `<android/rect.h>`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ARect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ARect {
    #[must_use]
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        }
    }
}

// `ANativeWindow_format` values from `<android/native_window.h>`.
pub const WINDOW_FORMAT_RGBA_8888: i32 = 1;
pub const WINDOW_FORMAT_RGB_565: i32 = 4;

// ANativeWindow_* live in libnativewindow.so, whose NDK stub only
// exists at API 26+. cargo-ndk defaults to API 21, so a link-time
// dependency (`-lnativewindow`) fails to link there, while no
// dependency at all fails at dlopen time (RTLD_NOW) with
// "cannot locate symbol ANativeWindow_fromSurface" (crash tombstone
// 2026-12-12, Android 13 Infinix X6525). Resolve the symbols lazily
// with dlopen/dlsym instead: no DT_NEEDED entry is required, it
// works at every API level >= 26 (the app's minSdk), and a missing
// library/symbol degrades to the null/error returns callers already
// handle.
type FnFromSurface =
    unsafe extern "C" fn(*mut jni::sys::JNIEnv, jni::sys::jobject) -> *mut ANativeWindow;
type FnRelease = unsafe extern "C" fn(*mut ANativeWindow);
type FnGetSize = unsafe extern "C" fn(*mut ANativeWindow) -> i32;
type FnSetGeometry = unsafe extern "C" fn(*mut ANativeWindow, i32, i32, i32) -> i32;
type FnLock =
    unsafe extern "C" fn(*mut ANativeWindow, *mut ANativeWindow_Buffer, *mut ARect) -> i32;
type FnUnlock = unsafe extern "C" fn(*mut ANativeWindow) -> i32;

struct NativeWindowFns {
    from_surface: FnFromSurface,
    release: FnRelease,
    get_width: FnGetSize,
    get_height: FnGetSize,
    set_buffers_geometry: FnSetGeometry,
    lock: FnLock,
    unlock_and_post: FnUnlock,
}

static FNS: std::sync::OnceLock<Option<NativeWindowFns>> = std::sync::OnceLock::new();

fn load_fns() -> Option<NativeWindowFns> {
    unsafe {
        let handle = libc::dlopen(
            b"libnativewindow.so\0".as_ptr().cast::<libc::c_char>(),
            libc::RTLD_NOW,
        );
        if handle.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:expr, $t:ty) => {{
                let p = libc::dlsym(handle, $name.as_ptr().cast::<libc::c_char>());
                if p.is_null() {
                    return None;
                }
                core::mem::transmute::<*mut libc::c_void, $t>(p)
            }};
        }
        Some(NativeWindowFns {
            from_surface: sym!(b"ANativeWindow_fromSurface\0", FnFromSurface),
            release: sym!(b"ANativeWindow_release\0", FnRelease),
            get_width: sym!(b"ANativeWindow_getWidth\0", FnGetSize),
            get_height: sym!(b"ANativeWindow_getHeight\0", FnGetSize),
            set_buffers_geometry: sym!(b"ANativeWindow_setBuffersGeometry\0", FnSetGeometry),
            lock: sym!(b"ANativeWindow_lock\0", FnLock),
            unlock_and_post: sym!(b"ANativeWindow_unlockAndPost\0", FnUnlock),
        })
    }
}

fn fns() -> Option<&'static NativeWindowFns> {
    FNS.get_or_init(load_fns).as_ref()
}

/// True when libnativewindow loaded and every symbol resolved.
/// Diagnostics surface (create-failure classification, 2026-12-12).
pub fn nativewindow_loaded() -> bool {
    fns().is_some()
}

/// `ANativeWindow* ANativeWindow_fromSurface(JNIEnv*, jobject)`
///
/// Acquires a reference; balance with `ANativeWindow_release`.
/// Returns null when libnativewindow is unavailable.
pub unsafe fn ANativeWindow_fromSurface(
    env: *mut jni::sys::JNIEnv,
    surface: jni::sys::jobject,
) -> *mut ANativeWindow {
    fns().map_or(core::ptr::null_mut(), |f| unsafe { (f.from_surface)(env, surface) })
}

pub unsafe fn ANativeWindow_release(window: *mut ANativeWindow) {
    if let Some(f) = fns() {
        unsafe { (f.release)(window) }
    }
}

pub unsafe fn ANativeWindow_getWidth(window: *mut ANativeWindow) -> i32 {
    fns().map_or(0, |f| unsafe { (f.get_width)(window) })
}

pub unsafe fn ANativeWindow_getHeight(window: *mut ANativeWindow) -> i32 {
    fns().map_or(0, |f| unsafe { (f.get_height)(window) })
}

pub unsafe fn ANativeWindow_setBuffersGeometry(
    window: *mut ANativeWindow,
    width: i32,
    height: i32,
    format: i32,
) -> i32 {
    fns().map_or(-1, |f| unsafe { (f.set_buffers_geometry)(window, width, height, format) })
}

/// `in_out_dirty_bounds` may be null; otherwise it is an in/out `ARect`.
pub unsafe fn ANativeWindow_lock(
    window: *mut ANativeWindow,
    out_buffer: *mut ANativeWindow_Buffer,
    in_out_dirty_bounds: *mut ARect,
) -> i32 {
    fns().map_or(-1, |f| unsafe { (f.lock)(window, out_buffer, in_out_dirty_bounds) })
}

pub unsafe fn ANativeWindow_unlockAndPost(window: *mut ANativeWindow) -> i32 {
    fns().map_or(-1, |f| unsafe { (f.unlock_and_post)(window) })
}
