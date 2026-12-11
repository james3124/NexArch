//! `nexarch-android-bridge` — native session lifecycle for the Android shell.
//!
//! On the host this crate is a plain library used by integration tests: a
//! [`NativeSession`] owns a [`NexArch`] session bound to any [`Surface`], feeds
//! it input, runs a bounded translation budget and presents one CPU frame.
//!
//! On Android the same session is owned by a dedicated render thread behind
//! JNI entry points for `dev.nexarch.bridge.NexBridge` (the Kotlin facade;
//! the retired `dev.nexarch.NexView` exports are gone). The UI thread only signals the
//! thread and pushes input; `nativeDestroy` joins before returning so surface
//! teardown cannot race a locked buffer.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]

use gfx_core::{InputEvent, Stats, Surface};
use nexarch_audio::Sink;
use nexarch_common::{NexError, Result};
use nexarch_core::{NexArch, RunResult, SessionConfig};
use nexarch_logging::Level;

/// Copy queued PCM from `sink` into `out`, returning the number of samples
/// copied.
///
/// This is the native half of the Android audio bridge: the Java
/// `AudioTrack`/OpenSL consumer hands a short array to `nativeReadAudio`,
/// which drains the emulator's playback ring here. Kept generic so the host
/// tests can exercise it with a [`nexarch_audio::VecSink`].
pub fn read_audio<S: Sink + ?Sized>(sink: &mut S, out: &mut [i16]) -> usize {
    sink.drain(out)
}

/// A profile's effective per-frame translation budget.
#[derive(Clone, Debug)]
struct ProfileSettings {
    name: String,
    max_steps: u64,
}

/// One native session, usable from the host or the Android render thread.
pub struct NativeSession<S: Surface> {
    session: NexArch<S>,
    paused: bool,
    lost: bool,
    profile: ProfileSettings,
}

impl<S: Surface> NativeSession<S> {
    /// Create a session bound to `surface`.
    pub fn new(surface: S, config: SessionConfig) -> Result<Self> {
        let max_steps = config.max_steps_per_frame;
        let session = NexArch::new(surface, &config)?;
        Ok(Self {
            session,
            paused: false,
            lost: false,
            profile: ProfileSettings {
                name: "default".to_owned(),
                max_steps,
            },
        })
    }

    /// Select a compatibility profile by id. The translation budget from the
    /// profile's performance hint is applied to subsequent frames.
    pub fn set_profile(&mut self, profile: &str) {
        let (name, budget) = match profile {
            "low" | "Q0" => ("low", 20_000),
            "medium" | "Q1" => ("medium", 60_000),
            "high" | "Q2" => ("high", 120_000),
            other => (other, self.profile.max_steps),
        };
        self.profile = ProfileSettings {
            name: name.to_owned(),
            max_steps: budget,
        };
        self.session.logger.log(
            Level::Info,
            "profile",
            &format!("selected {name}: {budget} steps/frame"),
        );
    }

    /// Override the per-frame translation budget directly (custom
    /// profiles from the Kotlin profile editor, plan §11.2).
    pub fn set_step_budget(&mut self, steps: u64) {
        self.profile.max_steps = steps.max(1);
    }

    /// Current profile id.
    #[must_use]
    pub fn profile(&self) -> &str {
        &self.profile.name
    }

    /// Queue an input event for the next frame.
    pub fn push_input(&mut self, event: InputEvent) {
        self.session.push_input(event);
    }

    /// Pause the frame loop. Queued input is retained.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Resume the frame loop.
    pub fn resume(&mut self) {
        if !self.lost {
            self.paused = false;
        }
    }

    /// Whether the session is paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Run one bounded translation step and present the resulting frame.
    pub fn frame(&mut self) -> Result<(RunResult, Stats)> {
        if self.lost {
            return Err(NexError::Unsupported("session was shut down"));
        }
        if self.session.surface().is_lost() {
            self.lost = true;
            return Err(NexError::Unsupported("surface lost"));
        }
        let run = if self.paused {
            RunResult::default()
        } else {
            self.session.run_steps(self.profile.max_steps)?
        };
        let stats = self.session.present()?;
        Ok((run, stats))
    }

    /// Stop the session. Subsequent frames fail; the surface is released when
    /// the session is dropped.
    pub fn shutdown(&mut self) {
        self.paused = true;
        self.lost = true;
        self.session
            .logger
            .log(Level::Info, "session", "shutdown complete");
    }

    /// Access the wrapped session (for diagnostics and integration tests).
    #[must_use]
    pub const fn session(&self) -> &NexArch<S> {
        &self.session
    }

    /// Mutably access the wrapped session.
    pub fn session_mut(&mut self) -> &mut NexArch<S> {
        &mut self.session
    }

    /// Shared host playback ring of the guest audio mixer.
    ///
    /// The Android audio consumer drains this handle while the render thread
    /// keeps translating; host tests can inspect it directly.
    #[must_use]
    pub fn audio_sink(&self) -> nexarch_audio::RingSink {
        self.session.win32.winmm.audio_sink()
    }
}

#[cfg(target_os = "android")]
mod android;

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::{Config, InputEvent, SurfaceFormat};
    use gfx_tools::HeapSurface;

    #[test]
    fn lifecycle_and_frames() {
        let surface = HeapSurface::new(48, 32, SurfaceFormat::Rgba8888);
        let mut session = NativeSession::new(surface, SessionConfig::default()).unwrap();
        session.push_input(InputEvent::PointerDown {
            pointer: 0,
            x: 4.0,
            y: 5.0,
        });
        session.set_profile("low");
        assert_eq!(session.profile(), "low");
        let (run, stats) = session.frame().unwrap();
        assert_eq!(run.steps, 0); // no image loaded
        let _ = stats;
        session.pause();
        assert!(session.is_paused());
        let (run, _) = session.frame().unwrap();
        assert_eq!(run.steps, 0);
        session.resume();
        session.shutdown();
        assert!(session.frame().is_err());
    }

    #[test]
    fn config_override() {
        let mut cfg = SessionConfig::default();
        cfg.width = 32;
        cfg.height = 16;
        let surface = HeapSurface::new(cfg.width, cfg.height, SurfaceFormat::Rgba8888);
        let session = NativeSession::new(surface, cfg).unwrap();
        assert_eq!(session.session().surface().size(), (32, 16));
        let _ = Config::new(1, 1); // keep the renderer contract exported in tests
    }

    #[test]
    fn audio_read_copies_pcm_from_a_vec_sink() {
        use nexarch_audio::{AudioSink, VecSink};

        let mut sink = VecSink::new(48_000);
        sink.write(&[10, 20, 30, 40]).unwrap();
        let mut out = [0i16; 3];
        assert_eq!(read_audio(&mut sink, &mut out), 3);
        assert_eq!(out, [10, 20, 30]);
        assert_eq!(sink.available(), 1);
        assert_eq!(sink.underruns(), 0);
        // A request larger than the queue counts one underrun.
        assert_eq!(read_audio(&mut sink, &mut out), 1);
        assert_eq!(out[0], 40);
        assert_eq!(sink.underruns(), 1);
    }

    #[test]
    fn session_exposes_the_host_audio_ring() {
        use nexarch_audio::AudioSink;

        let surface = HeapSurface::new(48, 32, SurfaceFormat::Rgba8888);
        let session = NativeSession::new(surface, SessionConfig::default()).unwrap();
        let sink = session.audio_sink();
        assert_eq!(sink.sample_rate(), 48_000);
        assert!(sink.capacity() >= 1 << 20);
    }
}
