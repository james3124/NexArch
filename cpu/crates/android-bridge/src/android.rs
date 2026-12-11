//! Android JNI entry points for `dev.nexarch.bridge.NexBridge`.
//!
//! One process-wide session. The render thread owns the `NativeSession`, the
//! `AndroidSurface` and therefore the `ANativeWindow` reference. The UI thread
//! only flips flags and pushes into a lock-free input ring. Shutdown joins the
//! thread before returning, so `surfaceDestroyed` cannot race a locked buffer.
//!
//! Launch parameters arrive as a `key=value` string array (plan
//! Appendix A.1): `exe`, `workdir`, `sandbox`, `title`,
//! `profile.preset`, `profile.steps`, `res.scale`, `arg.N`,
//! `env.NAME`. Empty params keep the historical empty-session
//! behaviour; a non-empty bundle with an `exe` loads that game
//! in place (sandbox `C:\` = residing folder).

#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::missing_safety_doc)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gfx_android::AndroidSurface;
use gfx_android::ffi::{
    ANativeWindow_fromSurface, ANativeWindow_getHeight, ANativeWindow_getWidth,
    ANativeWindow_release,
};
use gfx_core::{InputEvent, InputRing};
use jni::JNIEnv;
use jni::objects::{JClass, JFloatArray, JObject, JObjectArray, JString};
use jni::sys::{JNIEnv as RawJniEnv, jbyteArray, jfloat, jint, jlong, jobject};
use nexarch_audio::{AudioSink, Sink};
use nexarch_core::SessionConfig;

use crate::NativeSession;

// Bridge error codes (plan Appendix A.2).
const ERR_LOAD_FAILED: i32 = 1;
const ERR_BAD_PARAMS: i32 = 2;
const ERR_SURFACE_INVALID: i32 = 3;
const ERR_GUEST_EXITED_EARLY: i32 = 4;
const ERR_INTERNAL: i32 = 5;

#[derive(Debug, Default)]
struct Control {
    frame_pending: bool,
    paused: bool,
    shutdown: bool,
}

#[derive(Debug, Default)]
struct TelemetryState {
    steps: u64,
    api_calls: u64,
    frames: u64,
    exit_code: Option<i32>,
}

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
    telemetry: Mutex<TelemetryState>,
    /// Undrained engine log text, appended by the render thread and
    /// popped by `nativeDrainLog` (plan §16.2).
    log_buffer: Mutex<String>,
    /// Entries already copied from the session logger.
    log_seen: Mutex<usize>,
    pending_resize: Mutex<Option<(u32, u32)>>,
    /// Set by `nativeCaptureFrame`; the render thread captures on
    /// its next frame and stores `[w][h]LE + RGBA` here.
    capture_requested: AtomicBool,
    capture_result: Mutex<Option<Vec<u8>>>,
    /// Text queued by `nativeTextInput`, applied as key events.
    text_queue: Mutex<std::collections::VecDeque<String>>,
    /// Latest host gamepad snapshots per slot (plan §12.2), applied
    /// to the guest input state on the render thread each frame.
    gamepad: Mutex<[nexarch_input::Gamepad; 4]>,
    started: Instant,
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

    /// Copy newly logged entries from the session into the drain buffer.
    fn sync_logs(&self, session: &NativeSession<AndroidSurface>) {
        let entries = session.session().logger.entries();
        let mut seen = lock(&self.log_seen);
        let start = if entries.len() >= *seen { *seen } else { 0 };
        if start < entries.len() {
            let mut buffer = lock(&self.log_buffer);
            for entry in &entries[start..] {
                buffer.push_str(&format!(
                    "[{:?}] {}: {}\n",
                    entry.level, entry.target, entry.message
                ));
            }
            if buffer.len() > MAX_LOG_BUFFER_BYTES {
                let drop_to = buffer.len() - MAX_LOG_BUFFER_BYTES;
                let mut at = drop_to;
                while at < buffer.len() && !buffer.is_char_boundary(at) {
                    at += 1;
                }
                buffer.drain(..at);
            }
        }
        *seen = entries.len();
    }
}

const MAX_LOG_BUFFER_BYTES: usize = 1 << 20;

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
/// Custom step budget override (0 = preset default).
static STEP_BUDGET: AtomicU64 = AtomicU64::new(0);
static AUDIO_ENABLED: AtomicBool = AtomicBool::new(true);
/// Last bridge error (Appendix A.2 codes).
static LAST_ERROR: AtomicI32 = AtomicI32::new(0);

fn contain<T>(fallback: T, body: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(_) => fallback,
    }
}

/// Parsed `SessionParams` wire bundle (Appendix A.1).
#[derive(Debug, Default)]
struct ParsedParams {
    exe: Option<String>,
    workdir: Option<String>,
    sandbox: Option<String>,
    title: Option<String>,
    preset: Option<i32>,
    steps: Option<u64>,
    scale: Option<f32>,
    args: Vec<String>,
    env: Vec<(String, String)>,
    log_level: Option<String>,
}

fn parse_params(items: &[String]) -> ParsedParams {
    let mut parsed = ParsedParams::default();
    let mut indexed_args: BTreeMap<usize, String> = BTreeMap::new();
    for item in items {
        let Some((key, value)) = item.split_once('=') else {
            continue;
        };
        match key {
            "exe" => parsed.exe = Some(value.to_owned()),
            "workdir" => parsed.workdir = Some(value.to_owned()),
            "sandbox" => parsed.sandbox = Some(value.to_owned()),
            "title" => parsed.title = Some(value.to_owned()),
            "profile.preset" => parsed.preset = value.parse().ok(),
            "profile.steps" => parsed.steps = value.parse().ok(),
            "log.level" => parsed.log_level = Some(value.to_owned()),
            "res.scale" => parsed.scale = value.parse().ok(),
            _ => {
                if let Some(index) = key.strip_prefix("arg.") {
                    if let Ok(index) = index.parse::<usize>() {
                        indexed_args.insert(index, value.to_owned());
                    }
                } else if let Some(name) = key.strip_prefix("env.") {
                    parsed.env.push((name.to_owned(), value.to_owned()));
                }
            }
        }
    }
    parsed.args = indexed_args.into_values().collect();
    parsed
}

/// Apply launch params to a fresh session: sandbox = residing
/// folder, DLL search paths, image load, command line, env.
/// Returns a bridge error code on failure (Appendix A.2).
fn apply_launch(
    session: &mut NativeSession<AndroidSurface>,
    params: &ParsedParams,
) -> Result<(), i32> {
    let exe = params.exe.clone().ok_or(ERR_BAD_PARAMS)?;
    let exe_path = PathBuf::from(&exe);
    let workdir = params
        .workdir
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| exe_path.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let sandbox = params
        .sandbox
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| workdir.clone());

    let core = session.session_mut();
    core.win32.add_sandbox_root(nexarch_windows::SandboxRoot::new(
        "C:\\",
        sandbox,
    ));
    core.loader.add_search_path(workdir.clone());
    let lib_dir = workdir.join("lib");
    if lib_dir.is_dir() {
        core.loader.add_search_path(lib_dir);
    }

    let bytes = std::fs::read(&exe_path).map_err(|_| ERR_LOAD_FAILED)?;
    let name = exe_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Game.exe".to_owned());
    core.load(&name, &bytes).map_err(|_| ERR_LOAD_FAILED)?;

    if !params.args.is_empty() {
        let mut command = format!("\"C:\\{name}\"");
        for arg in &params.args {
            if arg.contains(' ') {
                command.push_str(&format!(" \"{arg}\""));
            } else {
                command.push(' ');
                command.push_str(arg);
            }
        }
        let _ = core.win32.set_command_line(&command);
    }
    for (key, value) in &params.env {
        core.win32.env.set(key, value);
    }
    if let Some(level_name) = &params.log_level {
        let level = match level_name.to_ascii_lowercase().as_str() {
            "error" => nexarch_logging::Level::Error,
            "warn" => nexarch_logging::Level::Warn,
            "debug" => nexarch_logging::Level::Debug,
            "trace" => nexarch_logging::Level::Trace,
            _ => nexarch_logging::Level::Info,
        };
        core.logger.set_level(level);
    }
    Ok(())
}

/// `nativeCreate(surface, params, width, height, refreshHz): long`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeCreate(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    surface: JObject<'_>,
    params: JObjectArray<'_>,
    width: jint,
    height: jint,
    refresh_hz: jfloat,
) -> jlong {
    contain(0, || {
        let items = read_string_array(&mut env, &params);
        let parsed = parse_params(&items);
        create(env.get_raw(), surface.as_raw(), &parsed, width, height, refresh_hz)
    })
}

fn read_string_array(env: &mut JNIEnv<'_>, array: &JObjectArray<'_>) -> Vec<String> {
    let length = env.get_array_length(array).unwrap_or(0).max(0) as usize;
    let mut items = Vec::with_capacity(length);
    for index in 0..length {
        let Ok(object) = env.get_object_array_element(array, index as i32) else {
            continue;
        };
        let string: JString<'_> = object.into();
        if let Ok(java) = env.get_string(&string) {
            items.push(String::from(java));
        }
    }
    items
}

fn create(
    env: *mut RawJniEnv,
    surface: jobject,
    parsed: &ParsedParams,
    width: jint,
    height: jint,
    refresh: jfloat,
) -> jlong {
    destroy();
    LAST_ERROR.store(0, Ordering::Release);
    STEP_BUDGET.store(0, Ordering::Release);
    if env.is_null() || surface.is_null() {
        LAST_ERROR.store(ERR_SURFACE_INVALID, Ordering::Release);
        return 0;
    }
    // A non-empty params bundle without an exe is a caller bug.
    if parsed.exe.is_none()
        && (parsed.workdir.is_some() || parsed.sandbox.is_some() || !parsed.args.is_empty())
    {
        LAST_ERROR.store(ERR_BAD_PARAMS, Ordering::Release);
        return 0;
    }
    // SAFETY: `env` and `surface` are live JNI references for this call.
    let window = unsafe { ANativeWindow_fromSurface(env, surface) };
    if window.is_null() {
        LAST_ERROR.store(ERR_SURFACE_INVALID, Ordering::Release);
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
        LAST_ERROR.store(ERR_SURFACE_INVALID, Ordering::Release);
        return 0;
    }

    let _ = refresh; // frames are choreographer-paced; the clock reads device time
    let native_surface = AndroidSurface::new(window, w, h);
    let mut config = SessionConfig::default();
    config.width = w;
    config.height = h;
    // Resolution scale (plan §15.2): render the guest surface at a
    // fraction of the window size; present upscales to the window.
    if let Some(scale) = parsed.scale {
        let scale = scale.clamp(0.05, 1.0);
        if scale < 1.0 {
            config.width = ((w as f32 * scale).round().max(1.0)) as u32;
            config.height = ((h as f32 * scale).round().max(1.0)) as u32;
        }
    }

    let mut session = match NativeSession::new(native_surface, config) {
        Ok(session) => session,
        Err(_) => {
            LAST_ERROR.store(ERR_INTERNAL, Ordering::Release);
            return 0; // `AndroidSurface::drop` releases the window
        }
    };

    if let Some(code) = parsed.preset {
        if (0..=2).contains(&code) {
            PROFILE_CODE.store(code, Ordering::Release);
        }
    }
    if let Some(steps) = parsed.steps {
        session.set_step_budget(steps);
        STEP_BUDGET.store(steps, Ordering::Release);
    }
    if parsed.exe.is_some() {
        match apply_launch(&mut session, parsed) {
            Ok(()) => {}
            Err(code) => {
                LAST_ERROR.store(code, Ordering::Release);
                session.shutdown();
                return 0; // session (and window) dropped here
            }
        }
    }

    let shared = Arc::new(Shared {
        control: Mutex::new(Control::default()),
        wake: Condvar::new(),
        telemetry: Mutex::new(TelemetryState::default()),
        log_buffer: Mutex::new(String::new()),
        log_seen: Mutex::new(0),
        pending_resize: Mutex::new(None),
        capture_requested: AtomicBool::new(false),
        capture_result: Mutex::new(None),
        text_queue: Mutex::new(std::collections::VecDeque::new()),
        gamepad: Mutex::new([nexarch_input::Gamepad::default(); 4]),
        started: Instant::now(),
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
        Err(_) => {
            LAST_ERROR.store(ERR_INTERNAL, Ordering::Release);
            0 // session (and window) dropped with the closure
        }
    }
}

fn render_loop(
    mut session: NativeSession<AndroidSurface>,
    shared: Arc<Shared>,
    input: Arc<InputRing>,
) {
    let mut events = Vec::with_capacity(64);
    let mut applied_profile = -1;
    let mut applied_budget: u64 = 0;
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
        let budget = STEP_BUDGET.load(Ordering::Acquire);
        if budget != 0 && budget != applied_budget {
            session.set_step_budget(budget);
            applied_budget = budget;
        }
        if let Some((w, h)) = lock(&shared.pending_resize).take() {
            session.push_input(InputEvent::Resize {
                width: w,
                height: h,
            });
        }
        events.clear();
        input.drain(&mut events);
        for event in events.drain(..) {
            session.push_input(event);
        }
        if !AUDIO_ENABLED.load(Ordering::Acquire) {
            let mut sink = session.audio_sink();
            let mut scratch = [0i16; 4096];
            while sink.drain(&mut scratch) > 0 {}
        }
        {
            let pads = lock(&shared.gamepad);
            for (slot, pad) in pads.iter().enumerate() {
                session
                    .session_mut()
                    .win32
                    .set_host_gamepad(slot as u32, *pad);
            }
        }
        match session.frame() {
            Ok(_) => {
                let core = session.session();
                let mut telemetry = lock(&shared.telemetry);
                telemetry.steps = core.steps;
                telemetry.api_calls = core.api_calls;
                telemetry.frames += 1;
                telemetry.exit_code = core.process_exit_code.map(|c| c as i32);
            }
            Err(_) => break,
        }
        shared.sync_logs(&session);
        if shared.capture_requested.swap(false, Ordering::AcqRel) {
            if let Some((width, height, rgba)) =
                session.session_mut().surface_mut().capture_rgba()
            {
                let mut packed = Vec::with_capacity(8 + rgba.len());
                packed.extend_from_slice(&width.to_le_bytes());
                packed.extend_from_slice(&height.to_le_bytes());
                packed.extend_from_slice(&rgba);
                *lock(&shared.capture_result) = Some(packed);
            }
        }
        {
            let mut queue = lock(&shared.text_queue);
            while let Some(text) = queue.pop_front() {
                for ch in text.chars() {
                    if let Some(vk) = char_to_vk(ch) {
                        session.push_input(InputEvent::Key {
                            code: u32::from(vk),
                            pressed: true,
                        });
                        session.push_input(InputEvent::Key {
                            code: u32::from(vk),
                            pressed: false,
                        });
                    }
                }
            }
        }
    }
    session.shutdown();
}

/// Map a character to a virtual-key code for synthetic IME input.
/// Covers letters, digits, whitespace, and common punctuation;
/// anything else is dropped (guest still receives the rest).
fn char_to_vk(ch: char) -> Option<u16> {
    match ch {
        'a'..='z' => Some(ch as u16 - 'a' as u16 + 0x41),
        'A'..='Z' => Some(ch as u16),
        '0'..='9' => Some(ch as u16),
        ' ' => Some(0x20),
        '\n' | '\r' => Some(0x0D),
        '\t' => Some(0x09),
        '.' => Some(0xBE),
        ',' => Some(0xBC),
        '-' | '_' => Some(0xBD),
        '\'' => Some(0xDE),
        '/' => Some(0xBF),
        '\\' => Some(0xDC),
        ';' => Some(0xBA),
        '=' | '+' => Some(0xBB),
        '[' => Some(0xDB),
        ']' => Some(0xDD),
        '`' => Some(0xC0),
        _ => None,
    }
}

/// `nativeFrame(nanos: long)` — signal one frame; coalesces pending frames.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeFrame(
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
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativePause(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            slot.shared.pause();
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeResume(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            slot.shared.resume();
        }
    });
}

/// Stops the render thread, joins it, then releases the process-wide slot.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeDestroy(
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

/// `nativeResize(width, height, refreshHz)` — applied on the render
/// thread as a guest resize event at the next frame.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeResize(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    width: jint,
    height: jint,
    _refresh_hz: jfloat,
) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            *lock(&slot.shared.pending_resize) =
                Some((width.max(1) as u32, height.max(1) as u32));
        }
    });
}

/// `nativeCaptureFrame(maxW, maxH): byte[]` — requests a capture
/// on the render thread (which owns the window lock) and waits
/// briefly for `[width][height]LE + RGBA8888` pixels. Returns an
/// empty array when no frame arrives in time. Downscaling to the
/// requested bounds is the caller's job (CoverStore).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeCaptureFrame(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    _max_width: jint,
    _max_height: jint,
) -> jbyteArray {
    contain(None, || {
        let shared = lock(&SESSION).as_ref().map(|slot| Arc::clone(&slot.shared))?;
        shared.capture_requested.store(true, Ordering::Release);
        let mut packed: Option<Vec<u8>> = None;
        for _ in 0..50 {
            if let Some(bytes) = lock(&shared.capture_result).take() {
                packed = Some(bytes);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let bytes = packed.unwrap_or_default();
        let array = env.new_byte_array(bytes.len() as i32).ok()?;
        if !bytes.is_empty() {
            // SAFETY: jbyte is i8; the byte buffer is `len` bytes of
            // pixel data whose bit patterns are copied verbatim.
            let signed: &[i8] = unsafe {
                std::slice::from_raw_parts(bytes.as_ptr().cast::<i8>(), bytes.len())
            };
            env.set_byte_array_region(&array, 0, signed).ok()?;
        }
        Some(array.into_raw())
    })
    .unwrap_or(std::ptr::null_mut())
}

/// `nativeTextInput(text)` — IME-committed text from the soft
/// keyboard, applied as key events on the render thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeTextInput(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) {
    contain((), || {
        let java_text: String = env.get_string(&text).map(String::from).unwrap_or_default();
        if java_text.is_empty() {
            return;
        }
        if let Some(slot) = lock(&SESSION).as_ref() {
            lock(&slot.shared.text_queue).push_back(java_text);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeLastError(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jint {
    LAST_ERROR.load(Ordering::Acquire)
}

/// Guest process exit code, or -1 while running/unknown.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeGuestExitCode(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jint {
    contain(-1, || {
        lock(&SESSION)
            .as_ref()
            .map_or(-1, |slot| {
                lock(&slot.shared.telemetry)
                    .exit_code
                    .unwrap_or(-1)
            })
    })
}

/// `nativeTouch(action, pointer, x, y)` — action 0 down, 1 up, 2 move.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeTouch(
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

/// `nativeKey(scanCode, down)` — PC scan code to guest key event.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeKey(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    scan_code: jint,
    down: jni::sys::jboolean,
) {
    contain((), || {
        if let Some(slot) = lock(&SESSION).as_ref() {
            slot.input.push(InputEvent::Key {
                code: scan_code.max(0) as u32,
                pressed: down != 0,
            });
        }
    });
}

/// `nativeGamepad(packed)` — physical controller snapshot:
/// `[slot, lx, ly, rx, ry, lt, rt, buttons]` with Android axis
/// conventions (Y down-positive; inverted here for XInput's
/// up-positive sticks). Stored per slot, applied by the render
/// thread via `Win32::set_host_gamepad` (plan §12.2).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeGamepad(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    packed: JFloatArray<'_>,
) {
    contain((), || {
        let length = env.get_array_length(&packed).unwrap_or(0).max(0) as usize;
        if length < 8 {
            return;
        }
        let mut values = vec![0f32; length];
        if env.get_float_array_region(&packed, 0, &mut values).is_err() {
            return;
        }
        let stick = |value: f32| -> i16 {
            (value.clamp(-1.0, 1.0) * 32767.0).round() as i16
        };
        let trigger = |value: f32| -> u8 {
            (value.clamp(0.0, 1.0) * 255.0).round() as u8
        };
        let slot = (values[0] as i32).clamp(0, 3) as usize;
        let pad = nexarch_input::Gamepad {
            buttons: values[7] as u16,
            left_stick: (stick(values[1]), stick(-values[2])),
            right_stick: (stick(values[3]), stick(-values[4])),
            left_trigger: trigger(values[5]),
            right_trigger: trigger(values[6]),
            packet: 0,
        };
        if let Some(slot_ref) = lock(&SESSION).as_ref() {
            lock(&slot_ref.shared.gamepad)[slot] = pad;
        }
    });
}

/// `nativeSetProfileCode(code)` — 0 low, 1 medium, 2 high. Applied by the
/// render thread at the next frame, never on the UI thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeSetProfileCode(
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

/// `nativeSetStepBudget(steps)` — custom per-frame budget override.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeSetStepBudget(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    steps: jint,
) {
    contain((), || {
        if steps > 0 {
            STEP_BUDGET.store(steps as u64, Ordering::Release);
        }
    });
}

/// `[steps, apiCalls, framesPresented, presented(0/1), sessionMs]`
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeTelemetry(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jintArray {
    contain(None, || {
        let values = lock(&SESSION)
            .as_ref()
            .map(|slot| {
                let telemetry = lock(&slot.shared.telemetry);
                [
                    telemetry.steps.min(i64::from(i32::MAX) as u64) as i32,
                    telemetry.api_calls.min(i64::from(i32::MAX) as u64) as i32,
                    telemetry.frames.min(i64::from(i32::MAX) as u64) as i32,
                    i32::from(telemetry.frames > 0),
                    slot.shared.started.elapsed().as_millis().min(i64::from(i32::MAX) as u128) as i32,
                ]
            })
            .unwrap_or_default();
        let array = env.new_int_array(5).ok()?;
        let _ = env.set_int_array_region(&array, 0, &values);
        Some(array.into_raw())
    })
    .unwrap_or(std::ptr::null_mut())
}

/// `nativeSetAudioEnabled(enabled)` — gates mixer output on the render thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeSetAudioEnabled(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    enabled: jni::sys::jboolean,
) {
    AUDIO_ENABLED.store(enabled != 0, Ordering::Release);
}

/// `[bridgeUnderruns(0), sampleRate, channels]` for the audio consumer.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeAudioStats(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jintArray {
    contain(None, || {
        let (rate, channels) = lock(&SESSION)
            .as_ref()
            .map_or((0, 0), |slot| {
                // The host mixer is stereo by construction
                // (`WaveOut::new` opens 2 channels); RingSink does not
                // expose the count, so report the mixer default.
                (slot.audio.sample_rate() as i32, 2)
            });
        let array = env.new_int_array(3).ok()?;
        let _ = env.set_int_array_region(&array, 0, &[0, rate, channels]);
        Some(array.into_raw())
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Pops up to `maxBytes` of buffered engine log text (plan §16.2).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeDrainLog(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    max_bytes: jint,
) -> jni::sys::jstring {
    contain(None, || {
        let drained = lock(&SESSION)
            .as_ref()
            .map(|slot| {
                let mut buffer = lock(&slot.shared.log_buffer);
                let budget = (max_bytes.max(0) as usize).min(buffer.len());
                let mut end = budget;
                while end > 0 && !buffer.is_char_boundary(end) {
                    end -= 1;
                }
                buffer.drain(..end).collect::<String>()
            })
            .unwrap_or_default();
        env.new_string(drained).ok().map(|s| s.into_raw())
    })
    .unwrap_or(std::ptr::null_mut())
}

/// `nativeReadAudio(samples: ShortArray): int` — drains queued mixer PCM into
/// the caller's short array (interleaved `i16`, at
/// [`nexarch_audio::AudioSink::sample_rate`]) for the Java
/// `AudioTrack`/OpenSL consumer. Returns the number of samples copied.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeReadAudio(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    samples: jni::objects::JShortArray<'_>,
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
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeAudioAvailable(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jint {
    contain(0, || {
        lock(&SESSION)
            .as_ref()
            .map_or(0, |slot| jint::try_from(slot.audio.available()).unwrap_or(jint::MAX))
    })
}
