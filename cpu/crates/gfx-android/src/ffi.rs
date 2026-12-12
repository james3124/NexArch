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

// ANativeWindow_* split across two libraries (device-verified
// 2026-12-12 against /system/lib64 dynsyms on the Infinix X6525):
// ANativeWindow_fromSurface is in libandroid.so (@@LIBANDROID — it
// needs the JNIEnv/Surface JNI, which LLNDK libnativewindow cannot
// depend on); the other six are in libnativewindow.so
// (@@LIBNATIVEWINDOW). Direct linking of BOTH is required: with no
// DT_NEEDED entries, dlopen fails at loadLibrary time (RTLD_NOW,
// "cannot locate symbol ANativeWindow_fromSurface", crash tombstone
// 2026-12-12), and dlsym-ing fromSurface from libnativewindow also
// fails (device code 5). The libnativewindow NDK stub exists only
// at API 26+ while cargo-ndk defaults to API 21 sysroots, so
// build.rs adds the API-26 sysroot stub directory to the link
// search path (CI also builds with cargo-ndk -P 26). libandroid's
// stub exists since API 9. Do not remove either link.
#[link(name = "android")]
unsafe extern "C" {
    /// `ANativeWindow* ANativeWindow_fromSurface(JNIEnv*, jobject)`
    ///
    /// Acquires a reference; balance with [`ANativeWindow_release`].
    pub fn ANativeWindow_fromSurface(
        env: *mut jni::sys::JNIEnv,
        surface: jni::sys::jobject,
    ) -> *mut ANativeWindow;
}

#[link(name = "nativewindow")]
unsafe extern "C" {
    pub fn ANativeWindow_release(window: *mut ANativeWindow);

    pub fn ANativeWindow_getWidth(window: *mut ANativeWindow) -> i32;

    pub fn ANativeWindow_getHeight(window: *mut ANativeWindow) -> i32;

    pub fn ANativeWindow_setBuffersGeometry(
        window: *mut ANativeWindow,
        width: i32,
        height: i32,
        format: i32,
    ) -> i32;

    /// `in_out_dirty_bounds` may be null; otherwise it is an in/out `ARect`.
    pub fn ANativeWindow_lock(
        window: *mut ANativeWindow,
        out_buffer: *mut ANativeWindow_Buffer,
        in_out_dirty_bounds: *mut ARect,
    ) -> i32;

    pub fn ANativeWindow_unlockAndPost(window: *mut ANativeWindow) -> i32;
}
