//! The dedicated render thread and the process-global session slot.
//!
//! The UI thread never touches the `Device` or the window. It only signals a
//! condvar (`nativeFrame`), flips flags (`nativePause`/`nativeResume`), pushes
//! into the lock-free [`InputRing`] (`nativeTouch`), or asks for a shutdown
//! and joins (`nativeDestroy`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use gfx_core::{GfxError, InputEvent, InputRing, Rect, Rgba8, Surface};
use gfx_engine::Device;

use crate::surface::AndroidSurface;

/// Everything the UI thread is allowed to poke at.
#[derive(Debug, Default)]
struct Control {
    frame_pending: bool,
    paused: bool,
    shutdown: bool,
}

struct Shared {
    ctl: Mutex<Control>,
    cv: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic on the render thread must not poison the UI thread's view of the
    // world; recover the guard instead of propagating.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn request_frame(&self) -> bool {
        let mut ctl = lock(&self.ctl);
        if ctl.paused || ctl.shutdown {
            return false;
        }
        ctl.frame_pending = true;
        self.cv.notify_one();
        true
    }

    /// Blocks until a frame is requested. Returns `false` once shutdown starts.
    fn wait_for_frame(&self) -> bool {
        let mut ctl = lock(&self.ctl);
        while !ctl.frame_pending && !ctl.shutdown {
            ctl = self
                .cv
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
        let mut ctl = lock(&self.ctl);
        ctl.paused = true;
        // Frames requested before the pause are dropped: the surface may be
        // gone by the time we resume.
        ctl.frame_pending = false;
    }

    fn resume(&self) {
        let mut ctl = lock(&self.ctl);
        ctl.paused = false;
        self.cv.notify_one();
    }

    fn shutdown(&self) {
        let mut ctl = lock(&self.ctl);
        ctl.shutdown = true;
        ctl.frame_pending = false;
        self.cv.notify_one();
    }
}

struct Session {
    shared: Arc<Shared>,
    input: Arc<InputRing>,
    join: JoinHandle<()>,
}

// `Mutex::new(None)` is const, so no lazy initialization is needed.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Spawn the render thread that owns `device`. Returns `false` if the OS
/// refuses the thread; in that case `device` is dropped and the window is
/// released by `AndroidSurface::drop`.
pub fn start(device: Device<AndroidSurface>, refresh_hz: f32) -> bool {
    let shared = Arc::new(Shared {
        ctl: Mutex::new(Control::default()),
        cv: Condvar::new(),
    });
    let input = Arc::new(InputRing::new());

    let thread_shared = Arc::clone(&shared);
    let thread_input = Arc::clone(&input);
    let spawned = thread::Builder::new()
        .name("gfx-render".to_owned())
        .spawn(move || render_loop(device, thread_shared, thread_input, refresh_hz));

    match spawned {
        Ok(join) => {
            *lock(&SESSION) = Some(Session {
                shared,
                input,
                join,
            });
            true
        }
        Err(_) => false,
    }
}

/// Stop the render thread and wait for it to exit. The `Device` — and with it
/// the `ANativeWindow` reference — is dropped inside the thread before `join`
/// returns, so the caller may release the Java surface afterwards.
pub fn destroy() {
    let session = lock(&SESSION).take();
    if let Some(Session { shared, join, .. }) = session {
        shared.shutdown();
        let _ = join.join();
    }
}

/// Signal exactly one frame. Requests coalesce while one is pending.
pub fn request_frame() {
    if let Some(session) = lock(&SESSION).as_ref() {
        session.shared.request_frame();
    }
}

pub fn pause() {
    if let Some(session) = lock(&SESSION).as_ref() {
        session.shared.pause();
        // Inform the engine so it can flush telemetry / park workers.
        session.input.push(InputEvent::Pause);
    }
}

pub fn resume() {
    if let Some(session) = lock(&SESSION).as_ref() {
        session.shared.resume();
        session.input.push(InputEvent::Resume);
    }
}

/// Push one touch event. `action`: 0 = down, 1 = up, 2 = move.
pub fn touch(action: i32, pointer: i32, x: f32, y: f32) {
    let Some(session) = lock(&SESSION).as_ref().map(|s| Arc::clone(&s.input)) else {
        return;
    };
    let pointer = pointer.max(0) as u32;
    let event = match action {
        0 => InputEvent::PointerDown { pointer, x, y },
        1 => InputEvent::PointerUp { pointer },
        2 => InputEvent::PointerMove { pointer, x, y },
        _ => return,
    };
    // The ring is SPSC: only the UI thread produces. A full ring drops input
    // rather than blocking the UI thread.
    let _ = session.push(event);
}

fn render_loop(
    mut device: Device<AndroidSurface>,
    shared: Arc<Shared>,
    input: Arc<InputRing>,
    refresh_hz: f32,
) {
    let mut scratch: Vec<InputEvent> = Vec::with_capacity(64);
    let mut phase: f32 = 0.0;
    let step = (1.0 / (refresh_hz.max(1.0) * 2.0)).clamp(0.001, 0.1);

    while shared.wait_for_frame() {
        scratch.clear();
        input.drain(&mut scratch);
        for event in &scratch {
            // `Device::input` is the engine's own SPSC ring, drained at the
            // start of `begin_frame`.
            let _ = device.input().push(*event);
        }

        match draw_frame(&mut device, phase) {
            Ok(()) => {}
            Err(GfxError::SurfaceLost) => break,
            Err(_) => {
                if device.surface().is_lost() {
                    break;
                }
            }
        }

        phase = (phase + step).fract();
    }

    // `device` (and therefore the window) is dropped here, before `join`
    // returns to `nativeDestroy`.
}

/// Phase-0 baseline: clear, paint a scrolling gradient in vertical bands, and
/// sweep a highlight bar. Real draws, no GPU, no EGL.
fn draw_frame(device: &mut Device<AndroidSurface>, phase: f32) -> gfx_core::Result<()> {
    let mut frame = device.begin_frame()?;
    let (width, height) = frame.size();
    let height = height as i32;

    frame.clear(Rgba8::rgb(8, 10, 18));

    const BANDS: u32 = 24;
    let band_w = (width / BANDS).max(1) as i32;
    for i in 0..BANDS {
        let t = (i as f32 / BANDS as f32 + phase).fract();
        let color = Rgba8::from_f32(
            0.10 + 0.80 * t,
            0.04 + 0.30 * (1.0 - t),
            0.28 + 0.62 * t,
            1.0,
        );
        frame.draw_rect(Rect::new(i as i32 * band_w, 0, band_w, height), color);
    }

    // A bar that sweeps left to right once per cycle.
    let bar_w = (width / 10).max(8) as i32;
    let x = ((width as f32 + bar_w as f32) * phase) as i32 - bar_w;
    frame.draw_rect(Rect::new(x, 0, bar_w, height), Rgba8::rgb(235, 245, 255));

    frame.present()?;
    Ok(())
}
