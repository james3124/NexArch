//! `nexarch-audio` — software mixing and a `waveOut`-compatible playback
//! queue for the NexArch compatibility layer.
//!
//! The crate deliberately knows nothing about the host audio API. Guest code
//! submits interleaved PCM into [`WaveOut`]; a [`AudioSink`] implementation
//! supplied by the embedder drains the queue in callback-free polling style.
//! This keeps the host side (Android/OpenSL ES, a file writer, a test sink)
//! interchangeable.
//!
//! Four pieces are provided:
//!
//! * [`Mixer`] — eight fixed voices with saturating `i16` accumulation,
//!   independent gain/active flags, and a stereo-to-mono downmix helper.
//! * [`WaveOut`] — `waveOutOpen`/`Write`/`Reset`/`Pause`/`Resume`/`Close`
//!   semantics with a small FIFO buffer queue and linear-interpolation sample
//!   rate conversion for the common rates (22.05/44.1/48 kHz).
//! * [`RingSink`] — a bounded, shared PCM queue implementing both
//!   [`AudioSink`] (the emulator writes mixed samples) and [`Sink`] (the host
//!   drains them at its own pace, with underrun/overrun accounting). This is
//!   the host playback sink: Android's `AudioTrack`/OpenSL consumer, a desktop
//!   audio thread or a test all drain the same queue.
//! * [`VecSink`] — an in-memory sink used by tests and embedders that want to
//!   capture PCM.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::similar_names)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use nexarch_common::{NexError, Result};

/// Number of fixed mixing voices (`MAX_MIXER_VOICES` in the guest ABI).
pub const MAX_VOICES: usize = 8;

/// Sample rates with explicitly tested linear-interpolation conversion.
pub const COMMON_RATES: [u32; 3] = [22_050, 44_100, 48_000];

/// Convert a floating-point accumulated sample to `i16` with saturation.
///
/// Rust's float-to-int cast saturates, so values outside the `i16` range clip
/// to the endpoint instead of wrapping (the behaviour guest wave drivers
/// expect). Rounding is applied first to avoid a one-LSB bias.
fn clamp_i16(value: f64) -> i16 {
    value
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Average interleaved stereo pairs into mono, with saturating arithmetic.
///
/// An odd trailing sample is ignored because it cannot form a complete frame.
#[must_use]
pub fn downmix_to_mono(stereo: &[i16]) -> Vec<i16> {
    stereo
        .chunks_exact(2)
        .map(|frame| clamp_i16(f64::from(i32::from(frame[0]) + i32::from(frame[1])) / 2.0))
        .collect()
}

/// State of one mixing voice.
#[derive(Clone, Copy, Debug)]
struct Voice {
    gain: f32,
    active: bool,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            gain: 1.0,
            active: true,
        }
    }
}

/// Eight-voice software mixer with saturating accumulation.
///
/// Voice buffers are interleaved with [`Mixer::channels`] channels. A voice
/// contributes nothing when it is inactive or when its buffer is shorter than
/// the output; absent samples are treated as silence. Voices beyond index 7
/// are silently ignored, mirroring a fixed eight-voice mixer in hardware.
#[derive(Clone, Debug)]
pub struct Mixer {
    channels: u8,
    voices: [Voice; MAX_VOICES],
}

impl Default for Mixer {
    fn default() -> Self {
        Self::new()
    }
}

impl Mixer {
    /// Create a default stereo mixer with all eight voices active at unity gain.
    #[must_use]
    pub fn new() -> Self {
        Self {
            channels: 2,
            voices: [Voice::default(); MAX_VOICES],
        }
    }

    /// Create a mixer with `channels` channels (1 = mono, 2 = stereo).
    pub fn with_channels(channels: u8) -> Result<Self> {
        if !(1..=2).contains(&channels) {
            return Err(NexError::InvalidConfig(
                "audio channel count must be 1 or 2",
            ));
        }
        Ok(Self {
            channels,
            voices: [Voice::default(); MAX_VOICES],
        })
    }

    /// Channel count of this mixer.
    #[must_use]
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// Set the linear gain of a voice.
    pub fn set_gain(&mut self, voice: usize, gain: f32) -> Result<()> {
        let slot = self
            .voices
            .get_mut(voice)
            .ok_or(NexError::InvalidConfig("voice index out of range"))?;
        slot.gain = gain;
        Ok(())
    }

    /// Read the linear gain of a voice.
    #[must_use]
    pub fn gain(&self, voice: usize) -> Option<f32> {
        self.voices.get(voice).map(|v| v.gain)
    }

    /// Enable or disable a voice without discarding its gain setting.
    pub fn set_active(&mut self, voice: usize, active: bool) -> Result<()> {
        let slot = self
            .voices
            .get_mut(voice)
            .ok_or(NexError::InvalidConfig("voice index out of range"))?;
        slot.active = active;
        Ok(())
    }

    /// Whether a voice contributes to the mix.
    #[must_use]
    pub fn is_active(&self, voice: usize) -> bool {
        self.voices.get(voice).is_some_and(|v| v.active)
    }

    /// Mix up to eight voice buffers into a new interleaved buffer.
    ///
    /// The output length is the longest input buffer rounded down to a whole
    /// frame; every sample is clamped to the `i16` range after accumulation.
    #[must_use]
    pub fn mix(&self, voices: &[&[i16]]) -> Vec<i16> {
        let channels = usize::from(self.channels);
        let frames = voices.iter().map(|v| v.len() / channels).max().unwrap_or(0);
        let mut out = vec![0i16; frames * channels];
        self.mix_into(voices, &mut out);
        out
    }

    /// Mix voices into `out`, returning the number of complete frames written.
    ///
    /// Any partial frame at the end of `out` is left untouched.
    pub fn mix_into(&self, voices: &[&[i16]], out: &mut [i16]) -> usize {
        let channels = usize::from(self.channels);
        let frames = out.len() / channels;
        for frame in 0..frames {
            for channel in 0..channels {
                let mut acc = 0.0f64;
                for (index, voice) in self.voices.iter().enumerate().take(MAX_VOICES) {
                    if !voice.active {
                        continue;
                    }
                    if let Some(&sample) = voices
                        .get(index)
                        .and_then(|buf| buf.get(frame * channels + channel))
                    {
                        acc += f64::from(sample) * f64::from(voice.gain);
                    }
                }
                out[frame * channels + channel] = clamp_i16(acc);
            }
        }
        frames
    }

    /// Downmix an interleaved stereo buffer to mono using this mixer's layout.
    #[must_use]
    pub fn downmix_to_mono(&self, stereo: &[i16]) -> Vec<i16> {
        downmix_to_mono(stereo)
    }
}

/// Host-side consumer of PCM samples.
///
/// Implementations must be object-safe so that [`WaveOut`] can hold a boxed
/// sink without becoming generic over the host backend.
pub trait AudioSink {
    /// Accept one interleaved block of `i16` samples.
    fn write(&mut self, pcm: &[i16]) -> Result<()>;

    /// Playback sample rate of the sink, in Hz.
    fn sample_rate(&self) -> u32;
}

/// In-memory [`AudioSink`] for tests, recordings and offline rendering.
#[derive(Clone, Debug, Default)]
pub struct VecSink {
    rate: u32,
    samples: Vec<i16>,
    writes: usize,
    underruns: u64,
}

impl VecSink {
    /// Create an empty sink playing at `rate` Hz.
    #[must_use]
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            samples: Vec::new(),
            writes: 0,
            underruns: 0,
        }
    }

    /// All samples accepted so far.
    #[must_use]
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }

    /// Take ownership of the samples accepted so far, leaving the sink empty.
    pub fn take_samples(&mut self) -> Vec<i16> {
        core::mem::take(&mut self.samples)
    }

    /// Number of `write` calls received.
    #[must_use]
    pub const fn writes(&self) -> usize {
        self.writes
    }

    /// Discard all recorded samples and reset the write and underrun counts.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.writes = 0;
        self.underruns = 0;
    }
}

impl AudioSink for VecSink {
    fn write(&mut self, pcm: &[i16]) -> Result<()> {
        self.samples.extend_from_slice(pcm);
        self.writes += 1;
        Ok(())
    }

    fn sample_rate(&self) -> u32 {
        self.rate
    }
}

/// Pull-based host playback side of an [`AudioSink`].
///
/// The emulator (or a mixer) pushes interleaved samples through
/// [`AudioSink::write`]; the host consumer calls [`Sink::drain`] whenever it
/// needs the next block for its playback device. Implementations report
/// whether the producer or the consumer fell behind:
///
/// * an **underrun** is one drain call that could not fill the caller's
///   buffer completely (the consumer asked for samples the producer had not
///   delivered yet);
/// * an **overrun** is one sample dropped because the bounded queue was full
///   (the producer ran ahead of the consumer).
pub trait Sink: AudioSink {
    /// Copy up to `out.len()` queued samples into `out`, returning the number
    /// actually copied (always a prefix of `out`).
    fn drain(&mut self, out: &mut [i16]) -> usize;

    /// Samples currently queued for the consumer.
    fn available(&self) -> usize;

    /// Number of underfilled drain calls since creation.
    fn underruns(&self) -> u64;

    /// Number of samples dropped on overflow since creation.
    fn overruns(&self) -> u64;
}

/// Bounded, shared, pull-drained PCM queue - the host playback sink.
///
/// Clones share one queue: the emulator's Win32 state writes through one
/// handle while the host audio thread (or the Android bridge) drains another.
/// The queue is bounded so a long-running title cannot grow the emulator's
/// memory without limit; on overflow the oldest samples are dropped to keep
/// latency bounded and the loss is counted in [`Sink::overruns`].
#[derive(Clone, Debug)]
pub struct RingSink {
    state: Arc<Mutex<RingState>>,
}

#[derive(Debug)]
struct RingState {
    rate: u32,
    capacity: usize,
    queue: VecDeque<i16>,
    underruns: u64,
    overruns: u64,
    written: u64,
    drained: u64,
}

impl RingSink {
    /// Create an empty sink with `capacity` samples of buffering, playing at
    /// `rate` Hz.
    #[must_use]
    pub fn new(rate: u32, capacity: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(RingState {
                rate,
                capacity: capacity.max(1),
                queue: VecDeque::new(),
                underruns: 0,
                overruns: 0,
                written: 0,
                drained: 0,
            })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, RingState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Maximum number of queued samples.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.state().capacity
    }

    /// Total samples submitted through [`AudioSink::write`].
    #[must_use]
    pub fn written(&self) -> u64 {
        self.state().written
    }

    /// Total samples handed to the consumer through [`Sink::drain`] or
    /// [`RingSink::drain_all`].
    #[must_use]
    pub fn drained(&self) -> u64 {
        self.state().drained
    }

    /// Drain every queued sample, returning them in order.
    pub fn drain_all(&mut self) -> Vec<i16> {
        let mut state = self.state();
        let count = state.queue.len() as u64;
        state.drained = state.drained.saturating_add(count);
        state.queue.drain(..).collect()
    }

    /// Drop all queued samples without touching the counters.
    pub fn clear(&mut self) {
        self.state().queue.clear();
    }
}

impl AudioSink for RingSink {
    fn write(&mut self, pcm: &[i16]) -> Result<()> {
        let mut state = self.state();
        state.written = state.written.saturating_add(pcm.len() as u64);
        state.queue.extend(pcm.iter().copied());
        if state.queue.len() > state.capacity {
            // Keep the newest audio: drop from the front so the backlog (and
            // therefore the playback latency) stays bounded.
            let excess = state.queue.len() - state.capacity;
            state.queue.drain(..excess);
            state.overruns = state.overruns.saturating_add(excess as u64);
        }
        Ok(())
    }

    fn sample_rate(&self) -> u32 {
        self.state().rate
    }
}

impl Sink for RingSink {
    fn drain(&mut self, out: &mut [i16]) -> usize {
        let mut state = self.state();
        let count = out.len().min(state.queue.len());
        for slot in out.iter_mut().take(count) {
            *slot = state.queue.pop_front().unwrap_or(0);
        }
        if count < out.len() {
            state.underruns = state.underruns.saturating_add(1);
        }
        state.drained = state.drained.saturating_add(count as u64);
        count
    }

    fn available(&self) -> usize {
        self.state().queue.len()
    }

    fn underruns(&self) -> u64 {
        self.state().underruns
    }

    fn overruns(&self) -> u64 {
        self.state().overruns
    }
}

impl Sink for VecSink {
    fn drain(&mut self, out: &mut [i16]) -> usize {
        let count = out.len().min(self.samples.len());
        out[..count].copy_from_slice(&self.samples[..count]);
        self.samples.drain(..count);
        if count < out.len() {
            self.underruns = self.underruns.saturating_add(1);
        }
        count
    }

    fn available(&self) -> usize {
        self.samples.len()
    }

    fn underruns(&self) -> u64 {
        self.underruns
    }

    fn overruns(&self) -> u64 {
        0
    }
}

/// Stateful linear-interpolation resampler over interleaved frames.
#[derive(Clone, Debug)]
struct Resampler {
    channels: usize,
    from: u32,
    to: u32,
    ratio: f64,
    /// Source-frame position of the next output frame, relative to the current
    /// chunk. It stays close to zero because it is rewound after every chunk.
    pos: f64,
    /// Final frame of the previous chunk, used at the leading edge.
    last: Vec<i16>,
}

impl Resampler {
    fn new(channels: usize, from: u32, to: u32) -> Self {
        Self {
            channels,
            from,
            to,
            ratio: f64::from(from) / f64::from(to),
            pos: 0.0,
            last: vec![0; channels],
        }
    }

    fn reset(&mut self) {
        self.pos = 0.0;
        self.last.fill(0);
    }

    /// Fetch one channel of a source frame; out-of-range reads hold the edge.
    fn sample(
        pcm: &[i16],
        frames: usize,
        frame: f64,
        channel: usize,
        channels: usize,
        last: &[i16],
    ) -> i16 {
        if frame < 0.0 {
            return last[channel];
        }
        let index = (frame as usize).min(frames - 1);
        pcm[index * channels + channel]
    }

    fn convert(&mut self, pcm: &[i16]) -> Vec<i16> {
        let channels = self.channels;
        let frames = pcm.len() / channels;
        if frames == 0 {
            return Vec::new();
        }
        // Integer math here makes the length exact for 22050 <-> 44100 and
        // 44100 -> 48000, which is what guest wave drivers expect.
        let out_frames = (frames as u64 * u64::from(self.to) / u64::from(self.from)) as usize;
        let mut out = Vec::with_capacity(out_frames * channels);
        for _ in 0..out_frames {
            let frame = self.pos.floor();
            let frac = self.pos - frame;
            for channel in 0..channels {
                let a = Self::sample(pcm, frames, frame, channel, channels, &self.last);
                let b = Self::sample(pcm, frames, frame + 1.0, channel, channels, &self.last);
                let value = f64::from(a) + (f64::from(b) - f64::from(a)) * frac;
                out.push(clamp_i16(value));
            }
            self.pos += self.ratio;
        }
        self.pos -= frames as f64;
        if let Some(last_frame) = pcm.chunks_exact(channels).last() {
            self.last.copy_from_slice(last_frame);
        }
        out
    }
}

/// `waveOut`-compatible playback object with a callback-free polling API.
///
/// # Lifecycle
///
/// 1. [`WaveOut::open`] (or [`WaveOut::new`] for stereo) validates rates and
///    takes ownership of the sink.
/// 2. [`WaveOut::write`] converts PCM from the guest rate to the sink rate and
///    appends one buffer to the FIFO queue.
/// 3. [`WaveOut::poll`] hands the oldest queued buffer to the sink. Call it
///    from the audio thread; no callbacks are installed.
/// 4. [`WaveOut::pause`], [`WaveOut::resume`], [`WaveOut::reset`] (drop all
///    queued buffers) and [`WaveOut::close`] mirror the Win32 calls.
pub struct WaveOut {
    sink: Box<dyn AudioSink + Send>,
    source_rate: u32,
    channels: usize,
    resampler: Resampler,
    queue: VecDeque<Vec<i16>>,
    paused: bool,
    open: bool,
    accepted_samples: usize,
    played_samples: usize,
}

impl WaveOut {
    /// Open a stereo stream at `source_rate` Hz.
    pub fn new(sink: impl AudioSink + Send + 'static, source_rate: u32) -> Result<Self> {
        Self::open(sink, source_rate, 2)
    }

    /// Open a stream with an explicit channel count (1 = mono, 2 = stereo).
    pub fn open(sink: impl AudioSink + Send + 'static, source_rate: u32, channels: u8) -> Result<Self> {
        Self::with_boxed(Box::new(sink), source_rate, channels)
    }

    /// Open a stream over an already-boxed sink.
    pub fn with_boxed(sink: Box<dyn AudioSink + Send>, source_rate: u32, channels: u8) -> Result<Self> {
        if source_rate == 0 || sink.sample_rate() == 0 {
            return Err(NexError::InvalidConfig("sample rate must be nonzero"));
        }
        if !(1..=2).contains(&channels) {
            return Err(NexError::InvalidConfig(
                "audio channel count must be 1 or 2",
            ));
        }
        let sink_rate = sink.sample_rate();
        let channels = usize::from(channels);
        Ok(Self {
            sink,
            source_rate,
            channels,
            resampler: Resampler::new(channels, source_rate, sink_rate),
            queue: VecDeque::new(),
            paused: false,
            open: true,
            accepted_samples: 0,
            played_samples: 0,
        })
    }

    /// Guest-side source sample rate in Hz.
    #[must_use]
    pub const fn source_rate(&self) -> u32 {
        self.source_rate
    }

    /// Host sink sample rate in Hz.
    #[must_use]
    pub fn sink_rate(&self) -> u32 {
        self.sink.sample_rate()
    }

    /// Number of channels in the stream.
    #[must_use]
    pub const fn channels(&self) -> usize {
        self.channels
    }

    /// Whether the stream is still open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Whether playback is paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Number of buffers waiting to be played.
    #[must_use]
    pub fn queued_buffers(&self) -> usize {
        self.queue.len()
    }

    /// Number of host-rate samples waiting to be played.
    #[must_use]
    pub fn queued_samples(&self) -> usize {
        self.queue.iter().map(Vec::len).sum()
    }

    /// Total samples accepted from the guest, in guest-rate frames.
    #[must_use]
    pub const fn accepted_samples(&self) -> usize {
        self.accepted_samples
    }

    /// Total samples handed to the sink, in host-rate frames.
    #[must_use]
    pub const fn played_samples(&self) -> usize {
        self.played_samples
    }

    /// Borrow the sink.
    #[must_use]
    pub fn sink(&self) -> &dyn AudioSink {
        self.sink.as_ref()
    }

    /// Borrow the sink mutably.
    pub fn sink_mut(&mut self) -> &mut dyn AudioSink {
        self.sink.as_mut()
    }

    /// Queue one interleaved guest PCM block (`waveOutWrite`).
    ///
    /// The block is resampled to the sink rate first. Resampler state carried
    /// over from earlier writes makes consecutive blocks continuous.
    pub fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if !self.open {
            return Err(NexError::Other("waveOut is closed".into()));
        }
        if pcm.is_empty() {
            return Ok(());
        }
        self.accepted_samples += pcm.len() / self.channels;
        let converted = self.resampler.convert(pcm);
        if !converted.is_empty() {
            self.queue.push_back(converted);
        }
        Ok(())
    }

    /// Play at most one queued buffer (`waveOut` completion polling).
    ///
    /// Returns the number of host-rate samples written, or `0` when paused or
    /// when the queue is empty. Pausing never discards queued buffers.
    pub fn poll(&mut self) -> Result<usize> {
        if !self.open || self.paused {
            return Ok(0);
        }
        let Some(buffer) = self.queue.pop_front() else {
            return Ok(0);
        };
        let count = buffer.len();
        self.sink.write(&buffer)?;
        self.played_samples += count / self.channels;
        Ok(count)
    }

    /// Poll until the queue is drained, returning the total samples written.
    pub fn flush(&mut self) -> Result<usize> {
        let mut total = 0;
        loop {
            let written = self.poll()?;
            if written == 0 {
                return Ok(total);
            }
            total += written;
        }
    }

    /// Drop queued buffers and reset the resampler (`waveOutReset`).
    pub fn reset(&mut self) -> Result<()> {
        if !self.open {
            return Err(NexError::Other("waveOut is closed".into()));
        }
        self.queue.clear();
        self.resampler.reset();
        Ok(())
    }

    /// Stop playback without dropping queued buffers (`waveOutPause`).
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Resume playback (`waveOutRestart`).
    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// Close the stream and drop all pending buffers (`waveOutClose`).
    pub fn close(&mut self) -> Result<()> {
        if !self.open {
            return Err(NexError::Other("waveOut is closed".into()));
        }
        self.queue.clear();
        self.open = false;
        self.paused = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A sink whose recordings remain observable after it is moved into a
    /// `WaveOut`, avoiding any need to downcast the boxed trait object.
    #[derive(Clone)]
    struct SharedSink {
        rate: u32,
        samples: Arc<Mutex<Vec<i16>>>,
        writes: Arc<AtomicUsize>,
    }

    impl SharedSink {
        fn new(rate: u32) -> Self {
            Self {
                rate,
                samples: Arc::new(Mutex::new(Vec::new())),
                writes: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn samples(&self) -> Vec<i16> {
            self.samples.lock().unwrap().clone()
        }
    }

    impl AudioSink for SharedSink {
        fn write(&mut self, pcm: &[i16]) -> Result<()> {
            self.samples.lock().unwrap().extend_from_slice(pcm);
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn sample_rate(&self) -> u32 {
            self.rate
        }
    }

    #[test]
    fn mixer_saturates_and_respects_gain_and_active_flags() {
        let mut mixer = Mixer::new();
        let loud = [i16::MAX; 8];
        let mixed = mixer.mix(&[&loud, &loud]);
        assert_eq!(mixed.len(), 8); // 4 stereo frames
        assert!(
            mixed.iter().all(|&s| s == i16::MAX),
            "two full-scale voices must clip"
        );

        mixer.set_gain(1, 0.5).unwrap();
        let mixed = mixer.mix(&[&loud, &loud]);
        assert_eq!(mixed[0], i16::MAX); // 32767 + 16384 clips

        let quiet = [1000i16; 8];
        mixer.set_gain(0, 0.0).unwrap();
        let mixed = mixer.mix(&[&quiet, &quiet]);
        assert_eq!(mixed[0], 500); // only voice 1 at half gain

        mixer.set_gain(0, 1.0).unwrap();
        mixer.set_active(1, false).unwrap();
        assert!(!mixer.is_active(1));
        assert_eq!(mixer.mix(&[&quiet, &quiet])[0], 1000);
        assert_eq!(mixer.gain(1), Some(0.5));
        assert_eq!(mixer.gain(MAX_VOICES), None);
        assert!(mixer.set_gain(MAX_VOICES, 1.0).is_err());
        assert!(Mixer::with_channels(0).is_err());
        assert!(Mixer::with_channels(3).is_err());
    }

    #[test]
    fn stereo_downmix_averages_channels() {
        let stereo = [10_000i16, -10_000, 20_000, 0, i16::MAX, i16::MAX];
        assert_eq!(downmix_to_mono(&stereo), vec![0, 10_000, i16::MAX]);
        let mixer = Mixer::new();
        assert_eq!(mixer.downmix_to_mono(&stereo), vec![0, 10_000, i16::MAX]);
        assert_eq!(Mixer::with_channels(1).unwrap().channels(), 1);
    }

    #[test]
    fn resampling_lengths_are_exact_for_common_rates() {
        for from in COMMON_RATES {
            for to in COMMON_RATES {
                if from == to {
                    continue;
                }
                let input = vec![1000i16; from as usize * 2];
                let sink = SharedSink::new(to);
                let mut out = WaveOut::open(sink.clone(), from, 2).unwrap();
                out.write(&input).unwrap();
                assert_eq!(out.queued_samples(), to as usize * 2, "{from} -> {to}");
                assert_eq!(out.flush().unwrap(), to as usize * 2);
                assert_eq!(sink.samples().len(), to as usize * 2);
            }
        }
        let sink = SharedSink::new(44_100);
        let mut same = WaveOut::new(sink.clone(), 44_100).unwrap();
        same.write(&[1, 2, 3, 4]).unwrap();
        same.flush().unwrap();
        assert_eq!(sink.samples(), [1, 2, 3, 4]);
    }

    #[test]
    fn resampling_interpolates_between_samples() {
        // Upsampling 2x: even output frames are the source samples, odd ones
        // are their arithmetic mean.
        let sink = SharedSink::new(44_100);
        let mut out = WaveOut::open(sink.clone(), 22_050, 1).unwrap();
        out.write(&[0, 1000, 2000]).unwrap();
        out.flush().unwrap();
        assert_eq!(sink.samples(), [0, 500, 1000, 1500, 2000, 2000]);
    }

    #[test]
    fn queue_order_pause_and_reset() {
        let sink = SharedSink::new(44_100);
        let mut out = WaveOut::new(sink.clone(), 44_100).unwrap();
        assert!(out.is_open());
        out.write(&[1, 2]).unwrap();
        out.write(&[3, 4]).unwrap();
        assert_eq!(out.queued_buffers(), 2);

        out.pause();
        assert!(out.is_paused());
        assert_eq!(out.poll().unwrap(), 0);
        assert_eq!(sink.samples(), Vec::<i16>::new());

        out.resume();
        assert_eq!(out.poll().unwrap(), 2);
        assert_eq!(out.poll().unwrap(), 2);
        assert_eq!(out.poll().unwrap(), 0);
        assert_eq!(sink.samples(), [1, 2, 3, 4]);
        assert_eq!(sink.writes.load(Ordering::Relaxed), 2);
        assert_eq!(out.played_samples(), 2);

        out.write(&[5, 6]).unwrap();
        out.reset().unwrap();
        assert_eq!(out.queued_buffers(), 0);
        assert_eq!(out.poll().unwrap(), 0);
        assert_eq!(sink.samples(), [1, 2, 3, 4]);

        out.write(&[7, 8]).unwrap();
        out.close().unwrap();
        assert!(!out.is_open());
        assert!(out.write(&[9]).is_err());
        assert_eq!(out.poll().unwrap(), 0);
        assert!(out.reset().is_err());
        assert!(out.close().is_err());
    }

    #[test]
    fn vec_sink_records_in_order() {
        let mut sink = VecSink::new(48_000);
        assert_eq!(sink.sample_rate(), 48_000);
        sink.write(&[1, 2]).unwrap();
        sink.write(&[3]).unwrap();
        assert_eq!(sink.samples(), &[1, 2, 3]);
        assert_eq!(sink.writes(), 2);
        assert_eq!(sink.take_samples(), vec![1, 2, 3]);
        assert_eq!(sink.samples(), Vec::<i16>::new());
        sink.clear();
        assert_eq!(sink.writes(), 0);
    }

    #[test]
    fn ring_sink_accounts_for_overruns_and_underruns() {
        let mut sink = RingSink::new(48_000, 4);
        assert_eq!(sink.capacity(), 4);
        assert_eq!(sink.sample_rate(), 48_000);
        assert_eq!(sink.available(), 0);

        // Overflow: six samples into a four-sample ring drops the two oldest.
        sink.write(&[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(sink.available(), 4);
        assert_eq!(sink.overruns(), 2);
        assert_eq!(sink.written(), 6);

        // Exact drain: no underrun.
        let mut out = [0i16; 2];
        assert_eq!(sink.drain(&mut out), 2);
        assert_eq!(out, [3, 4]);
        assert_eq!(sink.underruns(), 0);
        assert_eq!(sink.available(), 2);

        // Short drain: one underrun for the unfilled request.
        let mut out = [0i16; 4];
        assert_eq!(sink.drain(&mut out), 2);
        assert_eq!(out[..2], [5, 6]);
        assert_eq!(sink.underruns(), 1);

        // Empty drain on an empty ring is an underrun too.
        assert_eq!(sink.drain(&mut out), 0);
        assert_eq!(sink.underruns(), 2);

        // Zero-length requests never count.
        assert_eq!(sink.drain(&mut []), 0);
        assert_eq!(sink.underruns(), 2);
        assert_eq!(sink.drained(), 4);

        // drain_all takes whatever is queued.
        sink.write(&[7, 8, 9]).unwrap();
        assert_eq!(sink.drain_all(), vec![7, 8, 9]);
        assert_eq!(sink.available(), 0);
        assert_eq!(sink.drained(), 7);
    }

    #[test]
    fn ring_sink_is_shared_between_clones() {
        let mut producer = RingSink::new(44_100, 8);
        let mut consumer = producer.clone();
        producer.write(&[10, 20, 30]).unwrap();
        let mut out = [0i16; 3];
        assert_eq!(consumer.drain(&mut out), 3);
        assert_eq!(out, [10, 20, 30]);
        assert_eq!(producer.available(), 0);
        assert_eq!(producer.drained(), 3);
    }

    #[test]
    fn mixer_feeds_the_ring_sink_through_wave_out() {
        let mut mixer = Mixer::new();
        mixer.set_gain(1, 0.5).unwrap();
        let mixed = mixer.mix(&[&[1000, -1000, 2000, -2000], &[400, 400, 400, 400]]);
        assert_eq!(mixed, [1200, -800, 2200, -1800]);

        let mut ring = RingSink::new(44_100, 1024);
        let mut out = WaveOut::open(ring.clone(), 44_100, 2).unwrap();
        out.write(&mixed).unwrap();
        assert_eq!(out.flush().unwrap(), 4);
        out.close().unwrap();

        let mut played = [0i16; 4];
        assert_eq!(ring.drain(&mut played), 4);
        assert_eq!(played.as_slice(), mixed.as_slice());
        assert_eq!(ring.underruns(), 0);
    }

    #[test]
    fn vec_sink_drains_for_host_tests() {
        let mut sink = VecSink::new(48_000);
        sink.write(&[1, 2, 3, 4]).unwrap();
        let mut out = [0i16; 3];
        assert_eq!(sink.drain(&mut out), 3);
        assert_eq!(out, [1, 2, 3]);
        assert_eq!(sink.available(), 1);
        assert_eq!(sink.drain(&mut out), 1);
        assert_eq!(sink.underruns(), 1);
        assert_eq!(sink.overruns(), 0);
    }
}
