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
use gfx_core::{InputEvent, InputRing, Surface};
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
/// Consecutive frame errors tolerated before the render loop gives
/// up (bug-hunt #2: transient surface errors must not zombie the
/// session, sustained ones must not spin forever).
const MAX_CONSECUTIVE_FRAME_ERRORS: u32 = 120;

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
    /// Bridge-side audio counters for `nativeAudioStats` (§11.2):
    /// cumulative frames read by the Kotlin consumer and underruns
    /// observed at drain time (read returned 0 while samples queued).
    audio_frames_read: AtomicU64,
    audio_underruns: AtomicU64,
    /// Undrained engine log text, appended by the render thread and
    /// popped by `nativeDrainLog` (plan §16.2).
    log_buffer: Mutex<String>,
    /// Sequence number of the last logger entry already copied into
    /// the drain buffer (seq-based resync, bridge-review S5: the old
    /// retained-index scheme stalled forever once the logger ring
    /// filled and started evicting from the front).
    log_seen: Mutex<u64>,
    pending_resize: Mutex<Option<(u32, u32)>>,
    /// `res.scale` factor for this session (1.0 = window size), applied
    /// to buffer geometry at create and on every resize.
    resolution_scale: f32,
    /// Generation awaiting capture by the render thread (0 = none).
    /// `nativeCaptureFrame` allocates a fresh generation per call, the
    /// render thread takes it before the frame it captures, and results
    /// are tagged with it — so a late serve for a timed-out caller can
    /// never be delivered to the next caller as if it were fresh.
    capture_requested: Mutex<u64>,
    /// Served capture `(generation, [w][h]LE + RGBA)`, woken on
    /// `capture_cv`. Single slot, guarded by `capture_serial` callers.
    capture_result: Mutex<Option<(u64, Vec<u8>)>>,
    capture_cv: Condvar,
    /// Serializes `nativeCaptureFrame` callers so two captures cannot
    /// steal each other's single-slot result. Held only by JNI callers
    /// (the render thread never takes it), for at most one wait deadline.
    capture_serial: Mutex<()>,
    capture_seq: AtomicU64,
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
        // Typed-ahead IME text must not burst-deliver after resume.
        lock(&self.text_queue).clear();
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

    /// Take the pending capture generation (0 if none). Render thread only.
    fn take_capture_request(&self) -> u64 {
        let mut requested = lock(&self.capture_requested);
        let generation = *requested;
        *requested = 0;
        generation
    }

    /// Publish a served capture and wake its waiter. Render thread only.
    fn store_capture_result(&self, generation: u64, packed: Vec<u8>) {
        {
            let mut result = lock(&self.capture_result);
            *result = Some((generation, packed));
        }
        self.capture_cv.notify_all();
    }

    /// Copy newly logged entries from the session into the drain buffer.
    fn sync_logs(&self, session: &NativeSession<AndroidSurface>) {
        let entries = session.session().logger.entries();
        let mut seen = lock(&self.log_seen);
        // Seq-based resync (S5): entries with seq <= last-copied seq
        // are skipped wherever they now sit in the ring; evicted
        // entries are simply gone (bounded loss, no stall, no replay).
        let start = entries
            .iter()
            .position(|entry| entry.seq > *seen)
            .unwrap_or(entries.len());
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
            *seen = entries.last().map_or(*seen, |entry| entry.seq.max(*seen));
        }
    }
}

const MAX_LOG_BUFFER_BYTES: usize = 1 << 20;

/// Bounds for IME text waiting for the render thread. Commits are short
/// (usually one character); without a cap, text typed while paused or
/// after the render loop exits would grow the queue without limit.
const MAX_TEXT_QUEUE_MESSAGES: usize = 64;
const MAX_TEXT_QUEUE_BYTES: usize = 4096;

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
/// Last measured `destroy()` join duration in ms (§11.5 telemetry).
static DESTROY_MS: AtomicU64 = AtomicU64::new(0);
/// Env overrides queued by `nativeSetEnv` before create; drained
/// (merged over params env) by the next `apply_launch`.
static PENDING_ENV: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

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
    // Defense in depth behind the create-time A.1 check: no silent
    // fallbacks to "." or the exe parent.
    let workdir = params
        .workdir
        .as_ref()
        .map(PathBuf::from)
        .ok_or(ERR_BAD_PARAMS)?;
    let sandbox = params
        .sandbox
        .as_ref()
        .map(PathBuf::from)
        .ok_or(ERR_BAD_PARAMS)?;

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
    for (key, value) in lock(&PENDING_ENV).drain(..) {
        core.win32.env.set(&key, &value);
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
    if let Some(title) = &params.title {
        core.logger.log(
            nexarch_logging::Level::Info,
            "session",
            &format!("launch title={title}"),
        );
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
    // Validate BEFORE destroy (bridge-review S10): the old session
    // must survive a create attempt whose params/surface are invalid.
    // destroy() runs below, after every early validation has passed.
    LAST_ERROR.store(0, Ordering::Release);
    if env.is_null() || surface.is_null() {
        LAST_ERROR.store(ERR_SURFACE_INVALID, Ordering::Release);
        return 0;
    }
    // Appendix A.1 (frozen): exe, workdir and sandbox are all
    // required; any missing key is BAD_PARAMS (2), including a
    // wholly empty bundle. Callers must never silently root the
    // guest sandbox at "." or the exe's parent.
    if parsed.exe.is_none() || parsed.workdir.is_none() || parsed.sandbox.is_none() {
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

    // All validations passed: now it is safe to retire the previous
    // session (S10) and reset per-session profile state. A fresh
    // create starts from the Medium preset default; an omitted
    // profile.preset must not inherit the last session's.
    destroy();
    STEP_BUDGET.store(0, Ordering::Release);
    PROFILE_CODE.store(1, Ordering::Release);

    let _ = refresh; // frames are choreographer-paced; the clock reads device time
    // Resolution scale (plan §15.2): render at a fraction of the window
    // size. The scaled size must go on the *surface*, not only on
    // `SessionConfig`: `Device::new` (gfx-engine) overrides config
    // width/height from `surface.size()` and calls
    // `setBuffersGeometry` with it, and the graphics viewport is taken
    // from the surface too — a scaled config over a full-size surface
    // was silently discarded and rendered at window size. With the
    // surface itself scaled, the engine renders into the smaller buffer
    // (Q4 tier = direct path, no `present_scaled` upscale) and the
    // window system scales that buffer up to the `SurfaceView` frame.
    // Non-finite scales are ignored rather than collapsing to 1x1.
    let scale_factor = parsed
        .scale
        .filter(|s| s.is_finite())
        .map(|s| s.clamp(0.05, 1.0))
        .unwrap_or(1.0);
    let (surface_w, surface_h) = if scale_factor < 1.0 {
        (
            ((w as f32 * scale_factor).round().max(1.0)) as u32,
            ((h as f32 * scale_factor).round().max(1.0)) as u32,
        )
    } else {
        (w, h)
    };
    let native_surface = AndroidSurface::new(window, surface_w, surface_h);
    let mut config = SessionConfig::default();
    config.width = surface_w;
    config.height = surface_h;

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
        audio_frames_read: AtomicU64::new(0),
        audio_underruns: AtomicU64::new(0),
        log_buffer: Mutex::new(String::new()),
        log_seen: Mutex::new(0),
        pending_resize: Mutex::new(None),
        resolution_scale: scale_factor,
        capture_requested: Mutex::new(0),
        capture_result: Mutex::new(None),
        capture_cv: Condvar::new(),
        capture_serial: Mutex::new(()),
        capture_seq: AtomicU64::new(0),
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
            // Clear-on-success (S8): no stale error may outlive a
            // working session into Kotlin's verdict polls.
            LAST_ERROR.store(0, Ordering::Release);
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
    let mut consecutive_frame_errors: u32 = 0;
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
            // Geometry first (scaled like create), guest Resize
            // event only on success so input size never diverges
            // from the buffer geometry.
            let scale = shared.resolution_scale;
            let scaled = |value: u32| ((value as f32 * scale).round().max(1.0)) as u32;
            let format = session.session().surface().format();
            let applied = session
                .session_mut()
                .surface_mut()
                .set_geometry(scaled(w), scaled(h), format)
                .is_ok();
            if applied {
                // Scaled dims (S4): the guest window/framebuffer ARE
                // the scaled size (create configures them scaled);
                // sending raw window dims made guest input mapping
                // diverge from the presented buffer at scale != 1.
                session.push_input(InputEvent::Resize {
                    width: scaled(w),
                    height: scaled(h),
                });
            }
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
        // Arm capture before the frame runs: the surface copies the
        // frame it is about to post, and `capture_rgba` below takes
        // that copy without re-locking the window.
        let capture_generation = shared.take_capture_request();
        if capture_generation != 0 {
            session
                .session_mut()
                .surface_mut()
                .arm_capture_snapshot();
        }
        // Frame errors must not silently kill the render thread
        // (zombie session: Kotlin holds a token, telemetry frozen at
        // zero, no error anywhere). Count consecutive failures, log
        // into the drained ring, back off, and only give up after a
        // sustained run — transient lock/geometry rejections while
        // the window configures recover on later frames. Panics are
        // caught the same way (requires panic=unwind, see Cargo.toml).
        let frame_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.frame()
        }));
        match frame_outcome {
            Ok(Ok(_)) => {
                consecutive_frame_errors = 0;
                // Clear-on-success (S8): a recovered frame clears the
                // error a transient reported, so Kotlin verdicts
                // never fire on stale codes while frames flow.
                LAST_ERROR.store(0, Ordering::Release);
                let core = session.session();
                let mut telemetry = lock(&shared.telemetry);
                telemetry.steps = core.steps;
                telemetry.api_calls = core.api_calls;
                telemetry.frames += 1;
                telemetry.exit_code = core.process_exit_code.map(|c| c as i32);
            }
            Ok(Err(e)) => {
                consecutive_frame_errors += 1;
                LAST_ERROR.store(ERR_INTERNAL, Ordering::Release);
                lock(&shared.log_buffer).push_str(&format!(
                    "[nexarch] frame error #{consecutive_frame_errors}: {e:?}\n"
                ));
                if consecutive_frame_errors >= MAX_CONSECUTIVE_FRAME_ERRORS {
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            Err(payload) => {
                consecutive_frame_errors += 1;
                LAST_ERROR.store(ERR_INTERNAL, Ordering::Release);
                let detail = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".to_owned());
                lock(&shared.log_buffer).push_str(&format!(
                    "[nexarch] frame panic #{consecutive_frame_errors}: {detail}\n"
                ));
                if consecutive_frame_errors >= MAX_CONSECUTIVE_FRAME_ERRORS {
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }
        }
        shared.sync_logs(&session);
        if capture_generation != 0 {
            if let Some((width, height, rgba)) =
                session.session_mut().surface_mut().capture_rgba()
            {
                let mut packed = Vec::with_capacity(8 + rgba.len());
                packed.extend_from_slice(&width.to_le_bytes());
                packed.extend_from_slice(&height.to_le_bytes());
                packed.extend_from_slice(&rgba);
                shared.store_capture_result(capture_generation, packed);
            }
            // No snapshot (frame drew nothing and nothing was ever
            // posted): the waiter times out and returns an empty array.
        }
        // Take the queue under a short lock, then apply it unlocked:
        // `push_input` must not run under `text_queue`, or the UI
        // thread's `nativeTextInput` blocks behind guest input work
        // (and any future lock inside `push_input` could invert order).
        // Input arriving during the loop waits for the next frame.
        let pending_text = {
            let mut queue = lock(&shared.text_queue);
            std::mem::take(&mut *queue)
        };
        for text in pending_text {
            for ch in text.chars() {
                // Lowercase letters arrive as Shift+VK so guest
                // TranslateMessage produces lowercase WM_CHAR.
                if ('a'..='z').contains(&ch) {
                    let vk = ch as u16 - 'a' as u16 + 0x41;
                    for (code, pressed) in [
                        (0xA0u16, true),
                        (vk, true),
                        (vk, false),
                        (0xA0u16, false),
                    ] {
                        session.push_input(InputEvent::Key {
                            code: u32::from(code),
                            pressed,
                        });
                    }
                } else if let Some(vk) = char_to_vk(ch) {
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
    session.shutdown();
    // Zombie-slot clearing (S2): the thread is exiting (error budget
    // exhausted or shutdown). If the SESSION slot still points at
    // THIS session, clear it and drop ALIVE so telemetry stops
    // presenting frozen counters as a live session and profile
    // writes stop being accepted into the void. destroy() racing us
    // either took the slot first (we see None / a newer session and
    // leave it alone) or takes it after us (sees None, returns) —
    // the JoinHandle is dropped (detach) only on self-exit, never
    // while destroy() owns the join.
    {
        let mut guard = lock(&SESSION);
        let ours = guard
            .as_ref()
            .is_some_and(|slot| Arc::ptr_eq(&slot.shared, &shared));
        if ours {
            let _ = guard.take();
            ALIVE.store(false, Ordering::Release);
        }
    }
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
    let started = Instant::now();
    ALIVE.store(false, Ordering::Release);
    let slot = lock(&SESSION).take();
    if let Some(slot) = slot {
        slot.shared.shutdown();
        // The session (and the ANativeWindow reference it owns) is dropped
        // inside the render thread. Joining here guarantees the Java surface
        // is no longer touched when this call returns.
        let _ = slot.join.join();
    }
    DESTROY_MS.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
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
///
/// Concurrency: callers are serialized on `capture_serial` and each
/// request carries a fresh generation, so two captures cannot
/// interleave on the single result slot and a result served late for a
/// timed-out caller is discarded instead of being handed to the next
/// caller as fresh. The wait is a condvar with a 500 ms deadline (the
/// one Kotlin call site is a cover action on `Dispatchers.IO`), not a
/// sleep-poll. `SESSION` is not held while waiting, so `nativeDestroy`
/// can shut the render thread down meanwhile; the waiter then simply
/// times out with an empty array.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeCaptureFrame(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    _max_width: jint,
    _max_height: jint,
) -> jbyteArray {
    contain(None, || {
        let shared = lock(&SESSION).as_ref().map(|slot| Arc::clone(&slot.shared))?;
        let _serial = lock(&shared.capture_serial);
        let mut generation = shared
            .capture_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        while generation == 0 {
            generation = shared
                .capture_seq
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
        }
        {
            // Discard any late serve from a predecessor before our
            // generation becomes visible, so it cannot be mistaken
            // for ours.
            *lock(&shared.capture_result) = None;
            *lock(&shared.capture_requested) = generation;
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        let bytes = {
            let mut result = lock(&shared.capture_result);
            loop {
                match result.take() {
                    Some((served, packed)) if served == generation => break packed,
                    Some(_) => {} // late serve for a dead generation: discard
                    None => {}
                }
                let now = Instant::now();
                if now >= deadline {
                    break Vec::new();
                }
                let (guard, _) = shared
                    .capture_cv
                    .wait_timeout(result, deadline - now)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                result = guard;
            }
        };
        {
            // Retire our request if the render thread never took it, so
            // it does not serve an orphan capture after we have gone.
            let mut requested = lock(&shared.capture_requested);
            if *requested == generation {
                *requested = 0;
            }
        }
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
            let mut queue = lock(&slot.shared.text_queue);
            // Bound the queue (see `MAX_TEXT_QUEUE_*`): drop/truncate
            // the newest input instead of growing without limit while
            // the render loop is paused or gone.
            let queued_bytes: usize = queue.iter().map(|s| s.len()).sum();
            if queue.len() >= MAX_TEXT_QUEUE_MESSAGES
                || queued_bytes >= MAX_TEXT_QUEUE_BYTES
            {
                return;
            }
            let room = MAX_TEXT_QUEUE_BYTES - queued_bytes;
            let mut text = java_text;
            if text.len() > room {
                let mut cut = room;
                while cut > 0 && !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            if !text.is_empty() {
                queue.push_back(text);
            }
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

/// `nativeSetEnv(key, value)` — queue an env override for the
/// next session create (merged over params env).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeSetEnv(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    key: JString<'_>,
    value: JString<'_>,
) {
    contain((), || {
        let name: String = env.get_string(&key).map(String::from).unwrap_or_default();
        let val: String = env.get_string(&value).map(String::from).unwrap_or_default();
        if name.is_empty() {
            return;
        }
        let mut pending = lock(&PENDING_ENV);
        if let Some(existing) = pending.iter_mut().find(|(k, _)| *k == name) {
            existing.1 = val;
        } else {
            pending.push((name, val));
        }
    });
}

/// `nativeClearEnv()` — drop all queued env overrides.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeClearEnv(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    contain((), || {
        lock(&PENDING_ENV).clear();
    });
}

/// Bridge/engine version string for diagnostics device.txt.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeEngineVersion(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jstring {
    contain(std::ptr::null_mut(), || {
        env.new_string(format!(
            "nexarch-bridge {}",
            env!("CARGO_PKG_VERSION")
        ))
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
    })
}

/// `[steps, apiCalls, framesPresented, presented(0/1), sessionMs, destroyMs]`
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
                    DESTROY_MS.load(Ordering::Relaxed).min(i64::from(i32::MAX) as u64) as i32,
                ]
            })
            // No live session: counters read as zero, but the last
            // destroy measurement (§11.5) must stay observable —
            // returning all-zeros here made destroyMs permanently 0
            // because teardown runs before the final poll.
            .unwrap_or([0, 0, 0, 0, 0, DESTROY_MS.load(Ordering::Relaxed).min(i64::from(i32::MAX) as u64) as i32]);
        let array = env.new_int_array(6).ok()?;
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

/// `[underruns, framesRead, framesDropped]` bridge counters (§11.2).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeAudioStats(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jintArray {
    contain(None, || {
        let (underruns, frames_read, dropped) = lock(&SESSION)
            .as_ref()
            .map_or((0i64, 0i64, 0i64), |slot| {
                (
                    slot.shared.audio_underruns.load(Ordering::Relaxed) as i64,
                    slot.shared.audio_frames_read.load(Ordering::Relaxed) as i64,
                    slot.audio.overruns() as i64,
                )
            });
        let clamp = |value: i64| value.min(i64::from(i32::MAX)) as i32;
        let array = env.new_int_array(3).ok()?;
        let _ = env.set_int_array_region(
            &array,
            0,
            &[clamp(underruns), clamp(frames_read), clamp(dropped)],
        );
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
        let queued = sink.available();
        let copied = crate::read_audio(&mut sink, &mut pcm);
        // Starvation-only counting (S6): the old `copied < queued`
        // test fired on every normal partial drain whenever the
        // backlog exceeded one consumer chunk (copied == chunk <
        // queued is healthy pacing, not an underrun). A true
        // underrun here is: samples were queued, yet the read
        // returned none — the consumer genuinely starved.
        if copied == 0 && queued > 0 {
            slot.shared.audio_underruns.fetch_add(1, Ordering::Relaxed);
        }
        if copied > 0 && env.set_short_array_region(&samples, 0, &pcm[..copied]).is_ok() {
            slot.shared
                .audio_frames_read
                .fetch_add((copied / 2) as u64, Ordering::Relaxed);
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
