//! JNI entry points for `dev.cpugfx.GfxView`.
//!
//! Every symbol is exported with the short JNI name (no overloads). Panics are
//! contained so an unwinding Rust frame never crosses the JNI boundary; the
//! release profile uses `panic = "abort"` anyway.

#![allow(clippy::needless_pass_by_value)]

use jni::JNIEnv;
use jni::objects::{JClass, JObject};
use jni::sys::{JNIEnv as RawJniEnv, jfloat, jint, jlong, jobject};

use gfx_core::{Budget, Config, SurfaceFormat, ThreadPolicy, Tier};
use gfx_engine::Device;

use crate::ffi::{
    ANativeWindow_fromSurface, ANativeWindow_getHeight, ANativeWindow_getWidth,
    ANativeWindow_release,
};
use crate::session;
use crate::surface::AndroidSurface;

fn contain<T>(fallback: T, body: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(_) => fallback,
    }
}

/// `nativeCreate(surface: android.view.Surface, width: i32, height: i32,
/// refreshHz: f32): Long`
///
/// Returns a non-zero token on success, `0` on failure. The token is opaque;
/// the Kotlin side only checks it for zero.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_cpugfx_GfxView_nativeCreate(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
    refresh: jfloat,
) -> jlong {
    contain(0, || {
        create(env.get_raw(), surface.as_raw(), width, height, refresh)
    })
}

fn create(
    env: *mut RawJniEnv,
    surface: jobject,
    width: jint,
    height: jint,
    refresh: jfloat,
) -> jlong {
    // A previous surface must be fully torn down before a new one is acquired.
    session::destroy();

    if env.is_null() || surface.is_null() {
        return 0;
    }

    // SAFETY: `env` and `surface` are the live JNI references of this call.
    let window = unsafe { ANativeWindow_fromSurface(env, surface) };
    if window.is_null() {
        return 0;
    }

    let mut w = if width > 0 { width as u32 } else { 0 };
    let mut h = if height > 0 { height as u32 } else { 0 };
    if w == 0 || h == 0 {
        // SAFETY: `window` is a valid reference just acquired above.
        let qw = unsafe { ANativeWindow_getWidth(window) };
        // SAFETY: same window.
        let qh = unsafe { ANativeWindow_getHeight(window) };
        if w == 0 && qw > 0 {
            w = qw as u32;
        }
        if h == 0 && qh > 0 {
            h = qh as u32;
        }
    }
    if w == 0 || h == 0 {
        // SAFETY: balance the reference taken above.
        unsafe { ANativeWindow_release(window) };
        return 0;
    }

    let refresh_hz = if refresh.is_finite() && refresh > 0.0 {
        refresh
    } else {
        60.0
    };

    // Ownership of `window` moves into the surface, which releases it on drop.
    let surface = AndroidSurface::new(window, w, h);

    let mut config = Config::new(w, h);
    config.format = SurfaceFormat::Rgba8888;
    config.tier = Tier::Q2;
    config.threads = ThreadPolicy::Auto;
    config.budget = Budget::balanced();
    config.vsync = true;
    config.refresh_hz = refresh_hz;

    match Device::new(surface, config) {
        Ok(device) => {
            if session::start(device, refresh_hz) {
                1
            } else {
                0
            }
        }
        // `surface` is dropped inside `Device::new` on failure, releasing the
        // window before we return.
        Err(_) => 0,
    }
}

/// `nativeFrame(nanos: Long)` — signal one frame; coalesces if one is pending.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_cpugfx_GfxView_nativeFrame(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    _nanos: jlong,
) {
    contain((), session::request_frame);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_cpugfx_GfxView_nativePause(_env: JNIEnv<'_>, _class: JClass<'_>) {
    contain((), session::pause);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_cpugfx_GfxView_nativeResume(_env: JNIEnv<'_>, _class: JClass<'_>) {
    contain((), session::resume);
}

/// `nativeDestroy()` — stop and join the render thread, then return. The
/// window has been released by the time this function exits.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_cpugfx_GfxView_nativeDestroy(_env: JNIEnv<'_>, _class: JClass<'_>) {
    contain((), session::destroy);
}

/// `nativeTouch(action: i32, pointer: i32, x: f32, y: f32)`
/// action: 0 = down, 1 = up, 2 = move.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_cpugfx_GfxView_nativeTouch(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    action: jint,
    pointer: jint,
    x: jfloat,
    y: jfloat,
) {
    contain((), || session::touch(action, pointer, x, y));
}
