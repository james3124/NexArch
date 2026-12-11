//! Android JNI entry points for `dev.nexarch.NexView`.
//!
//! One process-wide session. The render thread owns the `NativeSession`, the
//! `AndroidSurface` and therefore the `ANativeWindow` reference. The UI thread
//! only flips flags and pushes into a lock-free input ring. Shutdown joins the
//! thread before returning, so `surfaceDestroyed` cannot race a locked buffer.

#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::missing_safety_doc)]

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use gfx_android::AndroidSurface;
use gfx_android::ffi::{
    ANativeWindow_fromSurface, ANativeWindow_getHeight, ANativeWindow_getWidth,
    ANativeWindow_release,
};
use gfx_core::{InputEvent, InputRing};
use jni::JNIEnv;
use jni::objects::{JClass, JObject, JShortArray};
use jni::sys::{JNIEnv as RawJniEnv, jfloat, jint, jlong, jobject};
use nexarch_audio::Sink;
use nexarch_core::SessionConfig;

use crate::NativeSession;

#[derive(Debug, Default)]
struct Control {
    frame_pending: bool,
    paused: bool,
    shutdown: bool,
}

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn request_frame(&self) {
        let mut ctl = lock(&self.control);
        if ctl.paused || ctl.shutdown {
            return;
        }
        ctl.frame_pending = true;
        self.wake.notify_one();
    }

    fn wait_frame(&self) -> bool {
        let mut ctl = lock(&self.control);
        while !ctl.frame_pending && !ctl.shutdown {
            ctl = self
                .wake
                .wait(ctl)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if ctl.shutdown {
            return false;
        }
        ctl.frame_pending = false;
        true
    }

    fn pause(&self) {
        let mut ctl = lock(&self.control);
        ctl.paused = true;
        ctl.frame_pending = false;
    }

    fn resume(&self) {
        let mut ctl = lock(&self.control);
        ctl.paused = false;
        self.wake.notify_one();
    }

    fn shutdown(&self) {
        let mut ctl = lock(&self.control);
        ctl.shutdown = true;
        ctl.frame_pending = false;
        self.wake.notify_one();
    }
}

struct SessionSlot {
    shared: Arc<Shared>,
    input: Arc<InputRing>,
    /// Host playback ring drained by the Java audio consumer.
    audio: nexarch_audio::RingSink,
    join: JoinHandle<()>,
}

static SESSION: Mutex<Option<SessionSlot>> = Mutex::new(None);
static ALIVE: AtomicBool = AtomicBool::new(false);
/// Profile requested by the UI: 0 low, 1 medium, 2 high.
static PROFILE_CODE: AtomicI32 = AtomicI32::new(1);

fn contain<T>(fallback: T, body: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(_) => fallback,
    }
}

/// `nativeCreate(surface, width, height, refreshHz): long`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeCreate(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
    refresh_hz: jfloat,
) -> jlong {
    contain(0, || {
        create(env.get_raw(), surface.as_raw(), width, height, refresh_hz)
    })
}

fn create(
    env: *mut RawJniEnv,
    surface: jobject,
    width: jint,
    height: jint,
    refresh: jfloat,
) -> jlong {
    destroy();
    if env.is_null() || surface.is_null() {
        return 0;
    }
    // SAFETY: `env` and `surface` are live JNI references for this call.
    let window = unsafe { ANativeWindow_fromSurface(env, surface) };
    if window.is_null() {
        return 0;
    }
    let mut w = width.max(0) as u32;
    let mut h = height.max(0) as u32;
    if w == 0 || h == 0 {
        // SAFETY: `window` is a live reference acquired above.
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
        // SAFETY: balance the single reference acquired above.
        unsafe { ANativeWindow_release(window) };
        return 0;
    }

    let _ = refresh; // frames are choreographer-paced; the clock reads device time
    let native_surface = AndroidSurface::new(window, w, h);
    let mut config = SessionConfig::default();
    config.width = w;
    config.height = h;

    let session = match NativeSession::new(native_surface, config) {
        Ok(session) => session,
        Err(_) => return 0, // `AndroidSurface::drop` releases the window
    };

    let shared = Arc::new(Shared {
        control: Mutex::new(Control::default()),
        wake: Condvar::new(),
    });
    let input = Arc::new(InputRing::new());
    // The playback ring is shared: the render thread writes while the UI
    // thread drains it for AudioTrack/OpenSL.
    let audio = session.audio_sink();
    let thread_shared = Arc::clone(&shared);
    let thread_input = Arc::clone(&input);
    let spawned = thread::Builder::new()
        .name("nexarch-render".to_owned())
        .spawn(move || render_loop(session, thread_shared, thread_input));

    match spawned {
        Ok(join) => {
            *lock(&SESSION) = Some(SessionSlot {
                shared,
                input,
                audio,
                join,
            });
            ALIVE.store(true, Ordering::Release);
            1
        }
        Err(_) => 0, // session (and window) dropped with the closure
    }
}

fn render_loop(
    mut session: NativeSession<AndroidSurface>,
    shared: Arc<Shared>,
    input: Arc<InputRing>,
) {
    let mut events = Vec::with_capacity(64);
    let mut applied_profile = -1;
    while shared.wait_frame() {
        let requested = PROFILE_CODE.load(Ordering::Acquire);
        if requested != applied_profile {
            session.set_profile(match requested {
                0 => "low",
                2 => "high",
                _ => "medium",
            });
            applied_profile = requested;
        }
        events.clear();
        input.drain(&mut events);
        for event in events.drain(..) {
            session.push_input(event);
        }
        if session.frame().is_err() {
            break;
        }
    }
    session.shutdown();
}

/// `nativeFrame(nanos: long)` — signal one frame; coalesces pending frames.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeFrame(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    _nanos: jlong,
) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            slot.shared.request_frame();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativePause(_env: JNIEnv<'_>, _class: JClass<'_>) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            slot.shared.pause();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeResume(_env: JNIEnv<'_>, _class: JClass<'_>) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            slot.shared.resume();
        }
    });
}

/// Stops the render thread, joins it, then releases the process-wide slot.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeDestroy(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    contain((), destroy);
}

fn destroy() {
    ALIVE.store(false, Ordering::Release);
    let slot = lock(&SESSION).take();
    if let Some(slot) = slot {
        slot.shared.shutdown();
        // The session (and the ANativeWindow reference it owns) is dropped
        // inside the render thread. Joining here guarantees the Java surface
        // is no longer touched when this call returns.
        let _ = slot.join.join();
    }
}

/// `nativeTouch(action, pointer, x, y)` — action 0 down, 1 up, 2 move.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeTouch(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    action: jint,
    pointer: jint,
    x: jfloat,
    y: jfloat,
) {
    contain((), || {
        let guard = lock(&SESSION);
        let slot = match guard.as_ref() {
            Some(slot) => slot,
            None => return,
        };
        let id = pointer.max(0) as u32;
        let event = match action {
            0 => InputEvent::PointerDown { pointer: id, x, y },
            1 => InputEvent::PointerUp { pointer: id },
            2 => InputEvent::PointerMove { pointer: id, x, y },
            _ => return,
        };
        slot.input.push(event);
    });
}

/// `nativeSetProfileCode(code)` — 0 low, 1 medium, 2 high. Applied by the
/// render thread at the next frame, never on the UI thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeSetProfileCode(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    code: jint,
) {
    contain((), || {
        if ALIVE.load(Ordering::Acquire) && (0..=2).contains(&code) {
            PROFILE_CODE.store(code, Ordering::Release);
        }
    });
}

/// `nativeReadAudio(samples: ShortArray): int` — drains queued mixer PCM into
/// the caller's short array (interleaved `i16`, at
/// [`nexarch_audio::AudioSink::sample_rate`]) for the Java
/// `AudioTrack`/OpenSL consumer. Returns the number of samples copied.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeReadAudio(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    samples: JShortArray<'_>,
) -> jint {
    contain(0, || {
        let guard = lock(&SESSION);
        let Some(slot) = guard.as_ref() else {
            return 0;
        };
        let length = env.get_array_length(&samples).unwrap_or(0).max(0) as usize;
        if length == 0 {
            return 0;
        }
        let mut pcm = vec![0i16; length];
        let mut sink = slot.audio.clone();
        let copied = crate::read_audio(&mut sink, &mut pcm);
        if copied > 0 {
            let _ = env.set_short_array_region(&samples, 0, &pcm[..copied]);
        }
        jint::try_from(copied).unwrap_or(jint::MAX)
    })
}

/// `nativeAudioAvailable(): int` — samples queued for the audio consumer.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_NexView_nativeAudioAvailable(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jint {
    contain(0, || {
        lock(&SESSION)
            .as_ref()
            .map_or(0, |slot| jint::try_from(slot.audio.available()).unwrap_or(jint::MAX))
    })
}
