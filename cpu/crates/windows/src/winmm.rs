//! WinMM multimedia audio: `waveOut`/`waveIn`, multimedia timers, MCI and
//! `PlaySound`, backed by the `nexarch-audio` mixer.
//!
//! The guest-facing structs (`WAVEFORMATEX`, `WAVEHDR`, `WAVEOUTCAPS`,
//! `WAVEINCAPS`, `MMTIME`) are read and written in guest memory with the
//! layout of the session's pointer width. Playback is synchronous from the
//! emulator's point of view: [`nexarch_audio::WaveOut`] resamples each written
//! block and the host sink records it, so a `waveOutWrite` completes its
//! `WAVEHDR` immediately (the `nexarch-audio` queue is drained right away).
//! Real-time pacing happens on the host side, exactly like the existing
//! `waveOut` mixer model.
//!
//! `waveIn` is a silent capture device: buffers are accepted, prepared and
//! completed with zeroed PCM of the requested length, which is what a
//! microphone-less Windows machine would deliver.
//!
//! Multimedia timer callbacks that target an event object are signalled;
//! callbacks that target guest code are recorded in
//! [`Winmm::pending_callbacks`] because invoking guest code needs the session
//! re-entry path, which this layer does not own.

use std::collections::{BTreeMap, VecDeque};

use nexarch_audio::{RingSink, Sink, WaveOut};
use nexarch_common::{GuestArch, GuestMemory};

use crate::api::{NativeExport, NativeModule, Win32};
use crate::memory::WindowsMemory;

/// `MMSYSERR_NOERROR`.
pub const MMSYSERR_NOERROR: u32 = 0;
/// `MMSYSERR_ERROR`.
pub const MMSYSERR_ERROR: u32 = 1;
/// `MMSYSERR_BADDEVICEID`.
pub const MMSYSERR_BADDEVICEID: u32 = 2;
/// `MMSYSERR_ALLOCATED`.
pub const MMSYSERR_ALLOCATED: u32 = 4;
/// `MMSYSERR_INVALIDHANDLE`.
pub const MMSYSERR_INVALIDHANDLE: u32 = 5;
/// `MMSYSERR_NODRIVER`.
pub const MMSYSERR_NODRIVER: u32 = 6;
/// `MMSYSERR_NOMEMORY`.
pub const MMSYSERR_NOMEMORY: u32 = 7;
/// `MMSYSERR_NOTSUPPORTED`.
pub const MMSYSERR_NOTSUPPORTED: u32 = 8;
/// `MMSYSERR_INVALFLAG`.
pub const MMSYSERR_INVALFLAG: u32 = 10;
/// `MMSYSERR_INVALPARAM`.
pub const MMSYSERR_INVALPARAM: u32 = 11;

/// Hard cap for guest-supplied WAVEHDR buffer lengths and whole-WAV
/// images (PlaySound/MCI): allocation-before-validation caps so a
/// bogus guest length cannot force multi-GB host allocations.
pub const MAX_WAVE_BUFFER_BYTES: u64 = 16 << 20;
pub const MAX_WAV_IMAGE_BYTES: usize = 64 << 20;

/// `WAVERR_BADFORMAT`.
pub const WAVERR_BADFORMAT: u32 = 32;
/// `WAVERR_STILLPLAYING`.
pub const WAVERR_STILLPLAYING: u32 = 33;
/// `WAVERR_UNPREPARED`.
pub const WAVERR_UNPREPARED: u32 = 34;

/// `TIMERR_NOERROR`.
pub const TIMERR_NOERROR: u32 = 0;
/// `TIMERR_NOCANDO`.
pub const TIMERR_NOCANDO: u32 = 97;

/// `WAVE_MAPPER` device id (`-1`).
pub const WAVE_MAPPER: u32 = u32::MAX;

/// `WHDR_DONE`.
pub const WHDR_DONE: u32 = 0x01;
/// `WHDR_PREPARED`.
pub const WHDR_PREPARED: u32 = 0x02;
/// `WHDR_INQUEUE`.
pub const WHDR_INQUEUE: u32 = 0x10;

/// Callback-type mask of `fdwOpen`.
const CALLBACK_TYPEMASK: u32 = 0x0007_0000;
const CALLBACK_WINDOW: u32 = 0x0001_0000;
const CALLBACK_THREAD: u32 = 0x0002_0000;
const CALLBACK_FUNCTION: u32 = 0x0003_0000;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const CALLBACK_NULL: u32 = 0;

/// `WAVE_FORMAT_QUERY`.
const WAVE_FORMAT_QUERY: u32 = 0x0001;

/// `TIME_MS` / `TIME_SAMPLES` / `TIME_BYTES` / `TIME_TICKS` (`MMTIME.wType`).
pub const TIME_MS: u32 = 0x0001;
/// `TIME_SAMPLES`.
pub const TIME_SAMPLES: u32 = 0x0002;
/// `TIME_BYTES`.
pub const TIME_BYTES: u32 = 0x0004;
/// `TIME_TICKS`.
pub const TIME_TICKS: u32 = 0x0008;

/// `TIME_ONESHOT` / `TIME_PERIODIC` / callback flags for `timeSetEvent`.
pub const TIME_ONESHOT: u32 = 0;
/// `TIME_PERIODIC`.
pub const TIME_PERIODIC: u32 = 1;
/// `TIME_CALLBACK_FUNCTION`.
pub const TIME_CALLBACK_FUNCTION: u32 = 0;
/// `TIME_CALLBACK_EVENT_SET`.
pub const TIME_CALLBACK_EVENT_SET: u32 = 0x10;
/// `TIME_CALLBACK_EVENT_PULSE`.
pub const TIME_CALLBACK_EVENT_PULSE: u32 = 0x20;

/// One `WAVEFORMATEX`/`WAVEFORMATEXTENSIBLE` description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveFormat {
    /// `wFormatTag` (effective tag after unwrapping `WAVE_FORMAT_EXTENSIBLE`).
    pub tag: u16,
    /// Channel count.
    pub channels: u16,
    /// Sample rate in Hz.
    pub rate: u32,
    /// Average bytes per second.
    pub avg_bytes_per_sec: u32,
    /// Block alignment.
    pub block_align: u16,
    /// Bits per sample.
    pub bits: u16,
}

impl WaveFormat {
    /// Whether this layer can decode and play the format.
    #[must_use]
    pub fn is_supported(&self) -> bool {
        if !(1..=2).contains(&self.channels) || self.rate == 0 {
            return false;
        }
        match (self.tag, self.bits) {
            (1, 8 | 16 | 24 | 32) | (3, 32) => true,
            _ => false,
        }
    }

    /// Bytes per sample frame.
    #[must_use]
    pub fn frame_bytes(&self) -> usize {
        usize::from(self.channels.max(1)) * usize::from(self.bits.max(8) / 8)
    }

    /// Decode little-endian PCM/float samples into interleaved `i16`, applying
    /// a Win32 volume word (low = left, high = right, `0xFFFF` = unity).
    #[must_use]
    pub fn decode(&self, bytes: &[u8], volume: u32) -> Vec<i16> {
        let left = f32::from((volume & 0xFFFF) as u16) / 65535.0;
        let right = f32::from((volume >> 16) as u16) / 65535.0;
        let channels = usize::from(self.channels.max(1));
        let gain = |index: usize| if channels > 1 && index % 2 == 1 { right } else { left };
        let mut out = Vec::with_capacity(bytes.len() / 2);
        match (self.tag, self.bits) {
            (1, 8) => {
                for (index, &byte) in bytes.iter().enumerate() {
                    let sample = f32::from((i16::from(byte) - 128) * 256);
                    out.push((sample * gain(index)) as i16);
                }
            }
            (1, 16) => {
                for (index, chunk) in bytes.chunks_exact(2).enumerate() {
                    let sample = f32::from(i16::from_le_bytes([chunk[0], chunk[1]]));
                    out.push((sample * gain(index)) as i16);
                }
            }
            (1, 24) => {
                for (index, chunk) in bytes.chunks_exact(3).enumerate() {
                    let raw =
                        i32::from(chunk[0]) | (i32::from(chunk[1]) << 8) | (i32::from(chunk[2]) << 16);
                    // Sign-extend from 24 bits, then keep the high 16 bits.
                    let sample = ((raw << 8) >> 16) as i16;
                    out.push((f32::from(sample) * gain(index)) as i16);
                }
            }
            (1, 32) => {
                for (index, chunk) in bytes.chunks_exact(4).enumerate() {
                    let raw = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    let sample = (raw >> 16) as i16;
                    out.push((f32::from(sample) * gain(index)) as i16);
                }
            }
            (3, 32) => {
                for (index, chunk) in bytes.chunks_exact(4).enumerate() {
                    let value =
                        f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]).clamp(-1.0, 1.0);
                    out.push((value * f32::from(i16::MAX) * gain(index)) as i16);
                }
            }
            _ => {}
        }
        out
    }
}

/// Host playback ring shared by every opened `waveOut` device and by MCI /
/// DirectSound playback.
///
/// The queue is bounded so a long-running title cannot grow the emulator's
/// memory without limit; the host drains it through [`Winmm::drain_audio`] or
/// a cloned [`RingSink`] handle ([`Winmm::audio_sink`]).
type SharedPcm = RingSink;

/// Per-guest-header bookkeeping shared by `waveOut` and `waveIn`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HeaderState {
    prepared: bool,
    queued: bool,
}

/// Offsets inside a guest `WAVEHDR` for one pointer width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeaderLayout {
    size: u64,
    lp_data: u64,
    buffer_length: u64,
    bytes_recorded: u64,
    user: u64,
    flags: u64,
    loops: u64,
    /// Pointer width used to decode `lpData`.
    arch_width: GuestArch,
}

impl HeaderLayout {
    fn for_arch(arch: GuestArch) -> Self {
        match arch {
            GuestArch::X86 => Self {
                size: 32,
                lp_data: 0,
                buffer_length: 4,
                bytes_recorded: 8,
                user: 12,
                flags: 16,
                loops: 20,
                arch_width: arch,
            },
            GuestArch::X64 => Self {
                size: 48,
                lp_data: 0,
                buffer_length: 8,
                bytes_recorded: 12,
                user: 16,
                flags: 24,
                loops: 28,
                arch_width: arch,
            },
        }
    }

    fn flags(&self, memory: &WindowsMemory, header: u64) -> u32 {
        memory.read_u32(header + self.flags).unwrap_or(0)
    }

    fn set_flags(&self, memory: &mut WindowsMemory, header: u64, set: u32, clear: u32) {
        let flags = (self.flags(memory, header) | set) & !clear;
        let _ = memory.write_u32(header + self.flags, flags);
    }

    fn data(&self, memory: &WindowsMemory, header: u64) -> (u64, u32) {
        let ptr = read_ptr(memory, self.arch_width, header + self.lp_data);
        let len = memory.read_u32(header + self.buffer_length).unwrap_or(0);
        (ptr, len)
    }
}

/// One open `waveOut` device.
struct OutDevice {
    out: WaveOut,
    format: WaveFormat,
    headers: BTreeMap<u64, HeaderState>,
    paused: bool,
    callback: u64,
    instance: u64,
    flags: u32,
    position_samples: u64,
    volume: u32,
}

/// One open `waveIn` capture device.
struct InDevice {
    format: WaveFormat,
    headers: BTreeMap<u64, HeaderState>,
    queued: VecDeque<u64>,
    started: bool,
    callback: u64,
    _instance: u64,
    flags: u32,
    position_bytes: u64,
}

/// A multimedia timer created by `timeSetEvent`.
#[derive(Clone, Copy, Debug)]
struct TimerEntry {
    delay_ms: u32,
    callback: u64,
    user: u64,
    flags: u32,
    next_fire_ms: u64,
}

/// Playback state of one MCI device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MciState {
    /// Opened but not playing.
    Stopped,
    /// Playing.
    Playing,
    /// Paused.
    Paused,
}

/// One MCI device opened by `mciSendString`/`mciSendCommand`.
#[derive(Clone, Debug)]
struct MciDevice {
    alias: Option<String>,
    element: String,
    kind: String,
    state: MciState,
    wav: Option<(WaveFormat, Vec<u8>)>,
    length_ms: u32,
    position_ms: u32,
    notify_hwnd: u64,
    shareable: bool,
    /// Time format selected with `MCI_SET_TIME_FORMAT`.
    time_format: u32,
}

impl MciDevice {
    fn new(element: String, kind: String, alias: Option<String>) -> Self {
        Self {
            alias,
            element,
            kind,
            state: MciState::Stopped,
            wav: None,
            length_ms: 0,
            position_ms: 0,
            notify_hwnd: 0,
            shareable: false,
            time_format: 0,
        }
    }

    /// Attach a decoded WAV payload and derive the track length in
    /// milliseconds.
    fn set_wav(&mut self, format: WaveFormat, data: Vec<u8>) {
        let frames = data.len() / format.frame_bytes().max(1);
        self.length_ms = u32::try_from(
            u64::try_from(frames).unwrap_or(0) * 1000 / u64::from(format.rate.max(1)),
        )
        .unwrap_or(u32::MAX);
        if self.kind.is_empty() {
            self.kind = "waveaudio".to_owned();
        }
        self.wav = Some((format, data));
    }
}

/// All WinMM state owned by [`Win32`].
pub struct Winmm {
    outs: BTreeMap<u64, OutDevice>,
    ins: BTreeMap<u64, InDevice>,
    next_handle: u64,
    pcm: SharedPcm,
    volume: u32,
    timer_periods: BTreeMap<u32, u32>,
    timers: BTreeMap<u32, TimerEntry>,
    next_timer: u32,
    mci: BTreeMap<u32, MciDevice>,
    mci_aliases: BTreeMap<String, u32>,
    next_mci: u32,
    /// Guest callbacks that could not be delivered (function callbacks).
    pending_callbacks: VecDeque<(u64, u64)>,
    /// Pending `MM_MCINOTIFY` posts: `(hwnd, wparam, lparam)`.
    pending_notifications: VecDeque<(u64, u64, u64)>,
}

impl std::fmt::Debug for Winmm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Winmm")
            .field("outs", &self.outs.len())
            .field("ins", &self.ins.len())
            .field("volume", &self.volume)
            .field("timers", &self.timers.len())
            .field("mci", &self.mci.len())
            .finish_non_exhaustive()
    }
}

impl Default for Winmm {
    fn default() -> Self {
        Self::new()
    }
}

impl Winmm {
    /// Create the WinMM state with one idle output and input device.
    #[must_use]
    pub fn new() -> Self {
        Self {
            outs: BTreeMap::new(),
            ins: BTreeMap::new(),
            next_handle: 0x0001_0001,
            pcm: RingSink::new(48_000, 1 << 20),
            volume: 0xFFFF_FFFF,
            timer_periods: BTreeMap::new(),
            timers: BTreeMap::new(),
            next_timer: 1,
            mci: BTreeMap::new(),
            mci_aliases: BTreeMap::new(),
            next_mci: 1,
            pending_callbacks: VecDeque::new(),
            pending_notifications: VecDeque::new(),
        }
    }

    /// Drain the PCM recorded from guest playback (host-rate, interleaved).
    pub fn take_audio(&mut self) -> Vec<i16> {
        self.pcm.drain_all()
    }

    /// Copy up to `out.len()` queued host-rate samples into `out`, returning
    /// the number copied. This is the pull side of the playback ring: the
    /// host audio thread (or the Android bridge) calls it at its own pace.
    pub fn drain_audio(&mut self, out: &mut [i16]) -> usize {
        self.pcm.drain(out)
    }

    /// A clone of the shared playback ring, so the host can drain the same
    /// queue without borrowing the Win32 state.
    #[must_use]
    pub fn audio_sink(&self) -> RingSink {
        self.pcm.clone()
    }

    /// Number of recorded host samples waiting to be drained.
    #[must_use]
    pub fn recorded_samples(&self) -> usize {
        self.pcm.available()
    }

    /// Number of drain requests the producer could not satisfy.
    #[must_use]
    pub fn audio_underruns(&self) -> u64 {
        self.pcm.underruns()
    }

    /// Number of samples dropped because the playback ring was full.
    #[must_use]
    pub fn audio_overruns(&self) -> u64 {
        self.pcm.overruns()
    }

    /// Open output streams.
    #[must_use]
    pub fn open_out_devices(&self) -> usize {
        self.outs.len()
    }

    /// Open capture streams.
    #[must_use]
    pub fn open_in_devices(&self) -> usize {
        self.ins.len()
    }

    /// Smallest period requested with `timeBeginPeriod` (0 when none).
    #[must_use]
    pub fn timer_period(&self) -> u32 {
        self.timer_periods
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(&period, _)| period)
            .min()
            .unwrap_or(0)
    }

    /// Live multimedia timers.
    #[must_use]
    pub fn timer_count(&self) -> usize {
        self.timers.len()
    }

    /// Function callbacks that were due but not delivered to guest code.
    #[must_use]
    pub fn pending_callbacks(&self) -> Vec<(u64, u64)> {
        self.pending_callbacks.iter().copied().collect()
    }

    /// Fire due multimedia timers. Event-object callbacks are returned for
    /// the caller to signal; function callbacks are queued in
    /// `pending_callbacks`.
    pub fn poll_timers(&mut self, now_ms: u64) -> Vec<u64> {
        let mut events = Vec::new();
        let mut expired = Vec::new();
        for (&id, timer) in &self.timers {
            if timer.next_fire_ms <= now_ms {
                expired.push(id);
            }
        }
        for id in expired {
            let Some(timer) = self.timers.get_mut(&id) else {
                continue;
            };
            match timer.flags & 0xF0 {
                TIME_CALLBACK_EVENT_SET | TIME_CALLBACK_EVENT_PULSE => {
                    events.push(timer.callback);
                }
                _ => self.pending_callbacks.push_back((timer.callback, timer.user)),
            }
            if timer.flags & 0x01 == TIME_PERIODIC {
                let period = u64::from(timer.delay_ms.max(1));
                timer.next_fire_ms = now_ms.saturating_add(period);
            } else {
                self.timers.remove(&id);
            }
        }
        events
    }

    /// Take pending `MM_MCINOTIFY` posts as `(hwnd, wparam, lparam)`.
    pub fn take_notifications(&mut self) -> Vec<(u64, u64, u64)> {
        self.pending_notifications.drain(..).collect()
    }

    // ----- waveOut ------------------------------------------------------

    fn wave_out_open(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle_out = arg(args, 0);
        let device_id = arg(args, 1) as u32;
        let format_ptr = arg(args, 2);
        let callback = arg(args, 3);
        let instance = arg(args, 4);
        let flags = arg(args, 5) as u32;
        if handle_out == 0 {
            return MMSYSERR_INVALPARAM;
        }
        if device_id != WAVE_MAPPER && device_id != 0 {
            return MMSYSERR_BADDEVICEID;
        }
        let Some(format) = read_wave_format(memory, arch, format_ptr) else {
            return MMSYSERR_INVALPARAM;
        };
        if !format.is_supported() {
            return WAVERR_BADFORMAT;
        }
        if flags & WAVE_FORMAT_QUERY != 0 {
            return MMSYSERR_NOERROR;
        }
        let Ok(out) = WaveOut::open(self.pcm.clone(), format.rate, format.channels as u8) else {
            return MMSYSERR_NOMEMORY;
        };
        let handle = self.next_handle;
        self.next_handle += 1;
        self.outs.insert(
            handle,
            OutDevice {
                out,
                format,
                headers: BTreeMap::new(),
                paused: false,
                callback,
                instance,
                flags,
                position_samples: 0,
                volume: self.volume,
            },
        );
        if !write_ptr(memory, arch, handle_out, handle) {
            self.outs.remove(&handle);
            return MMSYSERR_INVALPARAM;
        }
        MMSYSERR_NOERROR
    }

    fn wave_out_close(&mut self, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let Some(mut device) = self.outs.remove(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        let _ = device.out.close();
        MMSYSERR_NOERROR
    }

    fn wave_out_prepare_header(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle = arg(args, 0);
        let header = arg(args, 1);
        let size = arg(args, 2);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.outs.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        if header == 0 || size < layout.size {
            return MMSYSERR_INVALPARAM;
        }
        let flags = layout.flags(memory, header);
        let (data, length) = layout.data(memory, header);
        if length != 0 && data == 0 {
            return MMSYSERR_INVALPARAM;
        }
        layout.set_flags(memory, header, flags | WHDR_PREPARED, WHDR_DONE | WHDR_INQUEUE);
        device.headers.insert(
            header,
            HeaderState {
                prepared: true,
                queued: false,
            },
        );
        MMSYSERR_NOERROR
    }

    fn wave_out_unprepare_header(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle = arg(args, 0);
        let header = arg(args, 1);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.outs.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        if device.headers.get(&header).is_some_and(|state| state.queued) {
            return WAVERR_STILLPLAYING;
        }
        device.headers.remove(&header);
        layout.set_flags(memory, header, 0, WHDR_PREPARED | WHDR_DONE | WHDR_INQUEUE);
        MMSYSERR_NOERROR
    }

    fn wave_out_write(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> (u32, u64) {
        let handle = arg(args, 0);
        let header = arg(args, 1);
        let size = arg(args, 2);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.outs.get_mut(&handle) else {
            return (MMSYSERR_INVALIDHANDLE, 0);
        };
        if header == 0 || size < layout.size {
            return (MMSYSERR_INVALPARAM, 0);
        }
        let Some(state) = device.headers.get(&header).copied() else {
            return (WAVERR_UNPREPARED, 0);
        };
        if !state.prepared || state.queued {
            return (WAVERR_UNPREPARED, 0);
        }
        let (data, length) = layout.data(memory, header);
        if length != 0 && data == 0 {
            return (MMSYSERR_INVALPARAM, 0);
        }
        if u64::from(length) > MAX_WAVE_BUFFER_BYTES {
            return (MMSYSERR_NOMEMORY, 0);
        }
        let mut bytes = vec![0u8; length as usize];
        if length != 0 && memory.read(data, &mut bytes).is_err() {
            return (MMSYSERR_INVALPARAM, 0);
        }
        let pcm = device.format.decode(&bytes, device.volume);
        if device.out.write(&pcm).is_err() {
            return (MMSYSERR_NOMEMORY, 0);
        }
        let frames = u64::try_from(pcm.len() / usize::from(device.format.channels.max(1)))
            .unwrap_or(0);
        device.position_samples = device.position_samples.saturating_add(frames);
        let mut event = 0;
        if device.paused {
            if let Some(state) = device.headers.get_mut(&header) {
                state.queued = true;
            }
            layout.set_flags(memory, header, WHDR_INQUEUE, WHDR_DONE);
        } else {
            let _ = device.out.flush();
            layout.set_flags(memory, header, WHDR_DONE, WHDR_INQUEUE);
            if let Some(state) = device.headers.get_mut(&header) {
                state.queued = false;
            }
            match device.flags & CALLBACK_TYPEMASK {
                CALLBACK_EVENT => event = device.callback,
                CALLBACK_FUNCTION | CALLBACK_WINDOW | CALLBACK_THREAD => {
                    // Guest-code callbacks need session re-entry; record them
                    // for the session to deliver when it supports it.
                    self.pending_callbacks.push_back((device.callback, device.instance));
                }
                CALLBACK_NULL => {}
                _ => {}
            }
        }
        (MMSYSERR_NOERROR, event)
    }

    fn wave_out_reset(&mut self, memory: &mut WindowsMemory, arch: GuestArch, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.outs.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        let _ = device.out.reset();
        let queued: Vec<u64> = device
            .headers
            .iter()
            .filter(|(_, state)| state.queued)
            .map(|(&header, _)| header)
            .collect();
        for header in queued {
            if let Some(state) = device.headers.get_mut(&header) {
                state.queued = false;
            }
            layout.set_flags(memory, header, WHDR_DONE, WHDR_INQUEUE);
        }
        MMSYSERR_NOERROR
    }

    fn wave_out_pause(&mut self, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let Some(device) = self.outs.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        device.out.pause();
        device.paused = true;
        MMSYSERR_NOERROR
    }

    fn wave_out_restart(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle = arg(args, 0);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.outs.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        device.out.resume();
        device.paused = false;
        let _ = device.out.flush();
        let queued: Vec<u64> = device
            .headers
            .iter()
            .filter(|(_, state)| state.queued)
            .map(|(&header, _)| header)
            .collect();
        for header in queued {
            if let Some(state) = device.headers.get_mut(&header) {
                state.queued = false;
            }
            layout.set_flags(memory, header, WHDR_DONE, WHDR_INQUEUE);
        }
        MMSYSERR_NOERROR
    }

    fn wave_out_get_position(
        &self,
        memory: &mut WindowsMemory,
        args: &[u64],
    ) -> u32 {
        let handle = arg(args, 0);
        let time = arg(args, 1);
        let size = arg(args, 2);
        let Some(device) = self.outs.get(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        if time == 0 || size < 8 {
            return MMSYSERR_INVALPARAM;
        }
        let requested = memory.read_u32(time).unwrap_or(TIME_BYTES);
        let samples = device.position_samples;
        let bytes = samples.saturating_mul(u64::from(device.format.block_align.max(1)));
        let ms = if device.format.rate == 0 {
            0
        } else {
            samples.saturating_mul(1000) / u64::from(device.format.rate)
        };
        let (kind, value) = match requested {
            TIME_SAMPLES => (TIME_SAMPLES, samples),
            TIME_MS => (TIME_MS, ms),
            TIME_TICKS => (TIME_TICKS, ms.saturating_mul(10)),
            _ => (TIME_BYTES, bytes),
        };
        let _ = memory.write_u32(time, kind);
        let _ = memory.write_u32(time + 4, value as u32);
        MMSYSERR_NOERROR
    }

    fn wave_out_get_volume(&self, memory: &mut WindowsMemory, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let volume = arg(args, 1);
        if handle != 0 && (handle as u32) != WAVE_MAPPER && !self.outs.contains_key(&handle) {
            return MMSYSERR_INVALIDHANDLE;
        }
        if volume == 0 {
            return MMSYSERR_INVALPARAM;
        }
        let value = self.outs.values().next().map_or(self.volume, |d| d.volume);
        let _ = memory.write_u32(volume, value);
        MMSYSERR_NOERROR
    }

    fn wave_out_set_volume(&mut self, memory: &WindowsMemory, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let volume = memory.read_u32(arg(args, 1)).unwrap_or(self.volume);
        if handle != 0 && (handle as u32) != WAVE_MAPPER {
            let Some(device) = self.outs.get_mut(&handle) else {
                return MMSYSERR_INVALIDHANDLE;
            };
            device.volume = volume;
        }
        for device in self.outs.values_mut() {
            device.volume = volume;
        }
        self.volume = volume;
        MMSYSERR_NOERROR
    }

    // ----- waveIn -------------------------------------------------------

    fn wave_in_open(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle_out = arg(args, 0);
        let device_id = arg(args, 1) as u32;
        let format_ptr = arg(args, 2);
        let callback = arg(args, 3);
        let instance = arg(args, 4);
        let flags = arg(args, 5) as u32;
        if handle_out == 0 {
            return MMSYSERR_INVALPARAM;
        }
        if device_id != WAVE_MAPPER && device_id != 0 {
            return MMSYSERR_BADDEVICEID;
        }
        let Some(format) = read_wave_format(memory, arch, format_ptr) else {
            return MMSYSERR_INVALPARAM;
        };
        if !format.is_supported() {
            return WAVERR_BADFORMAT;
        }
        if flags & WAVE_FORMAT_QUERY != 0 {
            return MMSYSERR_NOERROR;
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        self.ins.insert(
            handle,
            InDevice {
                format,
                headers: BTreeMap::new(),
                queued: VecDeque::new(),
                started: false,
                callback,
                _instance: instance,
                flags,
                position_bytes: 0,
            },
        );
        if !write_ptr(memory, arch, handle_out, handle) {
            self.ins.remove(&handle);
            return MMSYSERR_INVALPARAM;
        }
        MMSYSERR_NOERROR
    }

    fn wave_in_close(&mut self, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        if self.ins.remove(&handle).is_some() {
            MMSYSERR_NOERROR
        } else {
            MMSYSERR_INVALIDHANDLE
        }
    }

    fn wave_in_prepare_header(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle = arg(args, 0);
        let header = arg(args, 1);
        let size = arg(args, 2);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.ins.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        if header == 0 || size < layout.size {
            return MMSYSERR_INVALPARAM;
        }
        layout.set_flags(memory, header, WHDR_PREPARED, WHDR_DONE | WHDR_INQUEUE);
        let _ = memory.write_u32(header + layout.bytes_recorded, 0);
        device.headers.insert(
            header,
            HeaderState {
                prepared: true,
                queued: false,
            },
        );
        MMSYSERR_NOERROR
    }

    fn wave_in_unprepare_header(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> u32 {
        let handle = arg(args, 0);
        let header = arg(args, 1);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.ins.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        if device.headers.get(&header).is_some_and(|state| state.queued) {
            return WAVERR_STILLPLAYING;
        }
        device.headers.remove(&header);
        layout.set_flags(memory, header, 0, WHDR_PREPARED | WHDR_DONE | WHDR_INQUEUE);
        MMSYSERR_NOERROR
    }

    fn wave_in_add_buffer(
        &mut self,
        memory: &mut WindowsMemory,
        arch: GuestArch,
        args: &[u64],
    ) -> (u32, u64) {
        let handle = arg(args, 0);
        let header = arg(args, 1);
        let size = arg(args, 2);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.ins.get_mut(&handle) else {
            return (MMSYSERR_INVALIDHANDLE, 0);
        };
        if header == 0 || size < layout.size {
            return (MMSYSERR_INVALPARAM, 0);
        }
        let Some(state) = device.headers.get(&header).copied() else {
            return (WAVERR_UNPREPARED, 0);
        };
        if !state.prepared || state.queued {
            return (WAVERR_UNPREPARED, 0);
        }
        if let Some(entry) = device.headers.get_mut(&header) {
            entry.queued = true;
        }
        layout.set_flags(memory, header, WHDR_INQUEUE, WHDR_DONE);
        device.queued.push_back(header);
        if device.started {
            return (MMSYSERR_NOERROR, complete_in_buffer(device, memory, arch, header));
        }
        (MMSYSERR_NOERROR, 0)
    }

    fn wave_in_start(&mut self, memory: &mut WindowsMemory, arch: GuestArch, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let Some(device) = self.ins.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        device.started = true;
        let queued: Vec<u64> = device.queued.drain(..).collect();
        for header in queued {
            let _ = complete_in_buffer(device, memory, arch, header);
        }
        MMSYSERR_NOERROR
    }

    fn wave_in_stop(&mut self, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let Some(device) = self.ins.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        device.started = false;
        MMSYSERR_NOERROR
    }

    fn wave_in_reset(&mut self, memory: &mut WindowsMemory, arch: GuestArch, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let layout = HeaderLayout::for_arch(arch);
        let Some(device) = self.ins.get_mut(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        device.started = false;
        let queued: Vec<u64> = device.queued.drain(..).collect();
        for header in queued {
            if let Some(state) = device.headers.get_mut(&header) {
                state.queued = false;
            }
            layout.set_flags(memory, header, WHDR_DONE, WHDR_INQUEUE);
        }
        MMSYSERR_NOERROR
    }

    fn wave_in_get_position(&self, memory: &mut WindowsMemory, args: &[u64]) -> u32 {
        let handle = arg(args, 0);
        let time = arg(args, 1);
        let size = arg(args, 2);
        let Some(device) = self.ins.get(&handle) else {
            return MMSYSERR_INVALIDHANDLE;
        };
        if time == 0 || size < 8 {
            return MMSYSERR_INVALPARAM;
        }
        let requested = memory.read_u32(time).unwrap_or(TIME_BYTES);
        let bytes = device.position_bytes;
        let ms = if device.format.rate == 0 || device.format.block_align == 0 {
            0
        } else {
            bytes.saturating_mul(1000)
                / u64::from(device.format.rate) * u64::from(device.format.block_align)
        };
        let (kind, value) = match requested {
            TIME_MS => (TIME_MS, ms),
            TIME_SAMPLES => (
                TIME_SAMPLES,
                bytes / u64::from(device.format.block_align.max(1)),
            ),
            _ => (TIME_BYTES, bytes),
        };
        let _ = memory.write_u32(time, kind);
        let _ = memory.write_u32(time + 4, value as u32);
        MMSYSERR_NOERROR
    }

    // ----- timers -------------------------------------------------------

    fn time_begin_period(&mut self, args: &[u64]) -> u32 {
        let period = arg(args, 0) as u32;
        if period == 0 {
            return TIMERR_NOCANDO;
        }
        *self.timer_periods.entry(period).or_insert(0) += 1;
        TIMERR_NOERROR
    }

    fn time_end_period(&mut self, args: &[u64]) -> u32 {
        let period = arg(args, 0) as u32;
        match self.timer_periods.get_mut(&period) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                self.timer_periods.remove(&period);
            }
            None => return TIMERR_NOCANDO,
        }
        TIMERR_NOERROR
    }

    fn time_set_event(&mut self, now_ms: u64, args: &[u64]) -> u32 {
        let delay = arg(args, 0) as u32;
        let _resolution = arg(args, 1) as u32;
        let callback = arg(args, 2);
        let user = arg(args, 3);
        let flags = arg(args, 4) as u32;
        if delay == 0 {
            return 0;
        }
        let id = self.next_timer;
        self.next_timer += 1;
        self.timers.insert(
            id,
            TimerEntry {
                delay_ms: delay,
                callback,
                user,
                flags,
                next_fire_ms: now_ms.saturating_add(u64::from(delay)),
            },
        );
        id
    }

    fn time_kill_event(&mut self, args: &[u64]) -> u32 {
        let id = arg(args, 0) as u32;
        if self.timers.remove(&id).is_some() {
            TIMERR_NOERROR
        } else {
            TIMERR_NOCANDO
        }
    }

    // ----- MCI ----------------------------------------------------------

    fn mci_device_id(&self, name: &str) -> Option<u32> {
        if let Ok(id) = name.parse::<u32>() {
            if self.mci.contains_key(&id) {
                return Some(id);
            }
        }
        self.mci_aliases
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
            .map(|(_, &id)| id)
    }

    fn mci_open(
        &mut self,
        element: &str,
        kind: &str,
        alias: Option<String>,
        shareable: bool,
        wav: Option<(WaveFormat, Vec<u8>)>,
    ) -> Option<u32> {
        if let Some(alias) = &alias {
            if self.mci_aliases.contains_key(&alias.to_ascii_lowercase()) {
                return None;
            }
        }
        let id = self.next_mci;
        self.next_mci += 1;
        let mut device = MciDevice::new(element.to_owned(), kind.to_owned(), alias.clone());
        device.shareable = shareable;
        if let Some((format, data)) = wav {
            device.set_wav(format, data);
        } else if device.kind.is_empty() {
            device.kind = "mpegvideo".to_owned();
        }
        self.mci.insert(id, device);
        if let Some(alias) = alias {
            self.mci_aliases.insert(alias.to_ascii_lowercase(), id);
        }
        Some(id)
    }

    fn mci_close(&mut self, id: u32) -> u32 {
        let Some(device) = self.mci.remove(&id) else {
            return MCIERR_INVALID_DEVICE_ID;
        };
        if let Some(alias) = device.alias {
            self.mci_aliases.remove(&alias.to_ascii_lowercase());
        }
        MCIERR_NOERROR
    }

    /// Play an MCI device through the shared PCM sink, returning any event
    /// handle to signal and queueing a notification when requested.
    fn mci_play(&mut self, id: u32, from_ms: Option<u32>, to_ms: Option<u32>) -> u32 {
        let Some(device) = self.mci.get_mut(&id) else {
            return MCIERR_INVALID_DEVICE_ID;
        };
        device.state = MciState::Playing;
        let Some((format, data)) = device.wav.clone() else {
            device.position_ms = device.length_ms;
            return MCIERR_NOERROR;
        };
        let frame_bytes = format.frame_bytes().max(1);
        let start_frame = from_ms.map_or(0, |ms| {
            (u64::from(ms) * u64::from(format.rate) / 1000) as usize
        });
        let end_frame = to_ms.map_or(usize::MAX, |ms| {
            (u64::from(ms) * u64::from(format.rate) / 1000) as usize
        });
        let start = (start_frame.saturating_mul(frame_bytes)).min(data.len());
        let end = (end_frame.saturating_mul(frame_bytes)).min(data.len());
        let slice = &data[start..end.max(start)];
        let Ok(mut out) = WaveOut::open(self.pcm.clone(), format.rate, format.channels as u8) else {
            return MCIERR_OUT_OF_MEMORY;
        };
        let pcm = format.decode(slice, 0xFFFF_FFFF);
        if out.write(&pcm).is_err() {
            return MCIERR_OUT_OF_MEMORY;
        }
        let _ = out.flush();
        let _ = out.close();
        device.position_ms = to_ms.unwrap_or(device.length_ms);
        MCIERR_NOERROR
    }

    fn mci_stop(&mut self, id: u32, pause: bool) -> u32 {
        let Some(device) = self.mci.get_mut(&id) else {
            return MCIERR_INVALID_DEVICE_ID;
        };
        device.state = if pause {
            MciState::Paused
        } else {
            MciState::Stopped
        };
        MCIERR_NOERROR
    }

    fn mci_resume(&mut self, id: u32) -> u32 {
        let Some(device) = self.mci.get_mut(&id) else {
            return MCIERR_INVALID_DEVICE_ID;
        };
        if device.state == MciState::Paused {
            device.state = MciState::Playing;
        }
        MCIERR_NOERROR
    }

    fn mci_status(&mut self, id: u32, item: &str) -> (u32, String) {
        let Some(device) = self.mci.get_mut(&id) else {
            return (MCIERR_INVALID_DEVICE_ID, String::new());
        };
        match item.to_ascii_lowercase().as_str() {
            "mode" => (
                MCIERR_NOERROR,
                match device.state {
                    MciState::Stopped => "stopped",
                    MciState::Playing => "playing",
                    MciState::Paused => "paused",
                }
                .to_owned(),
            ),
            "length" | "lengthtrack" => (MCIERR_NOERROR, device.length_ms.to_string()),
            "position" => (MCIERR_NOERROR, device.position_ms.to_string()),
            "ready" => (MCIERR_NOERROR, "true".to_owned()),
            "type" => (MCIERR_NOERROR, device.kind.clone()),
            "name" => (MCIERR_NOERROR, device.element.clone()),
            "number of tracks" => (MCIERR_NOERROR, "1".to_owned()),
            other => (MCIERR_UNRECOGNIZED_KEYWORD, format!("{other}\0")),
        }
    }
}

/// Write a zeroed capture buffer, mark it done and return its event handle.
fn complete_in_buffer(
    device: &mut InDevice,
    memory: &mut WindowsMemory,
    arch: GuestArch,
    header: u64,
) -> u64 {
    let layout = HeaderLayout::for_arch(arch);
    let (data, length) = layout.data(memory, header);
    if data != 0 && length != 0 {
        // Chunked silence fill: the guest length is unvalidated, so
        // never materialize it as one host allocation.
        const ZEROS: [u8; 64 * 1024] = [0u8; 64 * 1024];
        let mut at = data;
        let mut remaining = length;
        while remaining > 0 {
            let count = remaining.min(ZEROS.len() as u32) as usize;
            if memory.write(at, &ZEROS[..count]).is_err() {
                break;
            }
            at += count as u64;
            remaining -= count as u32;
        }
    }
    let _ = memory.write_u32(header + layout.bytes_recorded, length);
    layout.set_flags(memory, header, WHDR_DONE, WHDR_INQUEUE);
    if let Some(state) = device.headers.get_mut(&header) {
        state.queued = false;
    }
    device.position_bytes = device.position_bytes.saturating_add(u64::from(length));
    match device.flags & CALLBACK_TYPEMASK {
        CALLBACK_EVENT => device.callback,
        _ => 0,
    }
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn read_ptr(memory: &WindowsMemory, arch: GuestArch, address: u64) -> u64 {
    match arch {
        GuestArch::X64 => memory.read_u64(address).unwrap_or(0),
        GuestArch::X86 => u64::from(memory.read_u32(address).unwrap_or(0)),
    }
}

fn write_ptr(memory: &mut WindowsMemory, arch: GuestArch, address: u64, value: u64) -> bool {
    if address == 0 {
        return false;
    }
    match arch {
        GuestArch::X64 => memory.write_u64(address, value).is_ok(),
        GuestArch::X86 => memory.write_u32(address, value as u32).is_ok(),
    }
}

/// Read a guest `WAVEFORMATEX`/`WAVEFORMATEXTENSIBLE`.
pub(crate) fn read_wave_format(
    memory: &WindowsMemory,
    arch: GuestArch,
    pointer: u64,
) -> Option<WaveFormat> {
    if pointer == 0 {
        return None;
    }
    let _ = arch;
    let mut raw = [0u8; 18];
    memory.read(pointer, &mut raw[..16]).ok()?;
    let tag = u16::from_le_bytes([raw[0], raw[1]]);
    let channels = u16::from_le_bytes([raw[2], raw[3]]);
    let rate = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let avg_bytes_per_sec = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let block_align = u16::from_le_bytes([raw[12], raw[13]]);
    let bits = u16::from_le_bytes([raw[14], raw[15]]);
    let mut effective = tag;
    if tag == 0xFFFE {
        // WAVEFORMATEXTENSIBLE: SubFormat GUID starts at offset 24; its first
        // two bytes carry the underlying format tag (1 = PCM, 3 = float).
        effective = memory.read_u16(pointer + 24).unwrap_or(0);
    }
    Some(WaveFormat {
        tag: effective,
        channels,
        rate,
        avg_bytes_per_sec,
        block_align,
        bits,
    })
}

/// Write a `WAVEOUTCAPS`/`WAVEINCAPS` structure. The wide variants carry a
/// 32-`WCHAR` product name (64 bytes) and are therefore 32 bytes larger than
/// the ANSI variants; `caps_size` is the full struct size for the variant.
fn write_device_caps(
    memory: &mut WindowsMemory,
    pointer: u64,
    size: u64,
    caps_size: u64,
    name: &str,
    formats: u32,
    channels: u16,
    wide: bool,
) {
    if pointer == 0 || size < caps_size {
        return;
    }
    let mut caps = vec![0u8; caps_size as usize];
    caps[0..2].copy_from_slice(&0u16.to_le_bytes()); // wMid
    caps[2..4].copy_from_slice(&1u16.to_le_bytes()); // wPid
    caps[4..8].copy_from_slice(&0x0500u32.to_le_bytes()); // vDriverVersion
    if wide {
        // szPname[32] is UTF-16; dwFormats follows at 72, wChannels at 76,
        // wReserved1 at 78 and dwSupport at 80.
        for (index, unit) in name.encode_utf16().take(31).enumerate() {
            caps[8 + index * 2..10 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
        caps[72..76].copy_from_slice(&formats.to_le_bytes());
        caps[76..78].copy_from_slice(&channels.to_le_bytes());
    } else {
        // szPname[32] is ANSI; dwFormats follows at 40, wChannels at 44,
        // wReserved1 at 46 and dwSupport at 48.
        let bytes = name.as_bytes();
        let count = bytes.len().min(31);
        caps[8..8 + count].copy_from_slice(&bytes[..count]);
        caps[40..44].copy_from_slice(&formats.to_le_bytes());
        caps[44..46].copy_from_slice(&channels.to_le_bytes());
    }
    let _ = memory.write(pointer, &caps);
}

/// Supported-format bitmask for the caps structures.
fn supported_formats() -> u32 {
    // WAVE_FORMAT_*M08/16, *S08/16 for 11.025/22.05/44.1/48 kHz.
    let mono8 = 0x0000_0001u32;
    let mono16 = 0x0000_0002;
    let stereo8 = 0x0000_0004;
    let stereo16 = 0x0000_0008;
    (mono8 | mono16 | stereo8 | stereo16) * 0x1111
}

fn error_text(code: u32) -> &'static str {
    match code {
        MMSYSERR_NOERROR => "No error",
        MMSYSERR_ERROR => "Unspecified error",
        MMSYSERR_BADDEVICEID => "The specified device identifier is out of range",
        MMSYSERR_ALLOCATED => "The specified resource is already allocated",
        MMSYSERR_INVALIDHANDLE => "The specified device handle is invalid",
        MMSYSERR_NODRIVER => "No device driver is present",
        MMSYSERR_NOMEMORY => "Unable to allocate or lock memory",
        MMSYSERR_NOTSUPPORTED => "The function is not supported",
        MMSYSERR_INVALFLAG => "An invalid flag was passed",
        MMSYSERR_INVALPARAM => "An invalid parameter was passed",
        WAVERR_BADFORMAT => "The waveform format is not supported",
        WAVERR_STILLPLAYING => "The buffer is still playing",
        WAVERR_UNPREPARED => "The buffer was not prepared",
        TIMERR_NOCANDO => "The requested timer resolution is not supported",
        _ => "Unknown multimedia error",
    }
}

fn write_error_text(
    memory: &mut WindowsMemory,
    text: &str,
    buffer: u64,
    length: u64,
) {
    if buffer == 0 || length == 0 {
        return;
    }
    let mut bytes: Vec<u8> = text.bytes().take(length as usize - 1).collect();
    bytes.push(0);
    let _ = memory.write(buffer, &bytes);
}

fn write_error_text_wide(
    memory: &mut WindowsMemory,
    text: &str,
    buffer: u64,
    length: u64,
) {
    if buffer == 0 || length == 0 {
        return;
    }
    let mut units: Vec<u16> = text.encode_utf16().take(length as usize - 1).collect();
    units.push(0);
    let _ = crate::string::write_wide(memory, buffer, &units);
}

/// Parse a RIFF/WAVE file into its format and raw sample bytes.
#[must_use]
pub fn parse_wav(bytes: &[u8]) -> Option<(WaveFormat, Vec<u8>)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12;
    let mut format = None;
    let mut data = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let body = offset + 8;
        let end = body.checked_add(size)?.min(bytes.len());
        match id {
            b"fmt " if end >= body + 16 => {
                let b = &bytes[body..end];
                let mut tag = u16::from_le_bytes([b[0], b[1]]);
                let bits = u16::from_le_bytes([b[14], b[15]]);
                if tag == 0xFFFE && b.len() >= 26 {
                    tag = u16::from_le_bytes([b[24], b[25]]);
                }
                format = Some(WaveFormat {
                    tag,
                    channels: u16::from_le_bytes([b[2], b[3]]),
                    rate: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                    avg_bytes_per_sec: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                    block_align: u16::from_le_bytes([b[12], b[13]]),
                    bits,
                });
            }
            b"data" => data = Some(bytes[body..end].to_vec()),
            _ => {}
        }
        offset = body + size + (size & 1);
    }
    Some((format?, data?))
}

/// MCI command message ids (`mmsystem.h`).
const MCI_OPEN: u32 = 0x0803;
const MCI_CLOSE: u32 = 0x0804;
const MCI_PLAY: u32 = 0x0806;
const MCI_SEEK: u32 = 0x0807;
const MCI_STOP: u32 = 0x0808;
const MCI_PAUSE: u32 = 0x0809;
const MCI_INFO: u32 = 0x080A;
const MCI_GETDEVCAPS: u32 = 0x080B;
const MCI_SET: u32 = 0x080D;
const MCI_STATUS: u32 = 0x0814;
const MCI_RESUME: u32 = 0x0855;

/// Command flags shared by `mciSendCommand` messages.
const MCI_NOTIFY: u32 = 0x0000_0001;
const MCI_FROM: u32 = 0x0000_0004;
const MCI_TO: u32 = 0x0000_0008;
const MCI_OPEN_SHAREABLE: u32 = 0x0000_0100;
const MCI_OPEN_ELEMENT: u32 = 0x0000_0200;
const MCI_OPEN_ALIAS: u32 = 0x0000_0400;
const MCI_OPEN_TYPE_ID: u32 = 0x0000_1000;
const MCI_OPEN_TYPE: u32 = 0x0000_2000;
const MCI_STATUS_ITEM: u32 = 0x0000_0100;
const MCI_SEEK_TO_START: u32 = 0x0000_0100;
const MCI_SEEK_TO_END: u32 = 0x0000_0200;
const MCI_GETDEVCAPS_ITEM: u32 = 0x0000_0100;
const MCI_SET_TIME_FORMAT: u32 = 0x0000_0400;
const MCI_SET_AUDIO: u32 = 0x0000_0800;

/// `MCI_STATUS_PARMS.dwItem` values.
const MCI_STATUS_LENGTH: u32 = 1;
const MCI_STATUS_POSITION: u32 = 2;
const MCI_STATUS_NUMBER_OF_TRACKS: u32 = 3;
const MCI_STATUS_MODE: u32 = 4;
const MCI_STATUS_MEDIA_PRESENT: u32 = 5;
const MCI_STATUS_TIME_FORMAT: u32 = 6;
const MCI_STATUS_READY: u32 = 7;
const MCI_STATUS_CURRENT_TRACK: u32 = 8;

/// `MCI_GETDEVCAPS_PARMS.dwItem` values.
const MCI_GETDEVCAPS_CAN_RECORD: u32 = 0x1;
const MCI_GETDEVCAPS_HAS_AUDIO: u32 = 0x2;
const MCI_GETDEVCAPS_HAS_VIDEO: u32 = 0x3;
const MCI_GETDEVCAPS_DEVICE_TYPE: u32 = 0x4;
const MCI_GETDEVCAPS_USES_FILES: u32 = 0x5;
const MCI_GETDEVCAPS_COMPOUND_DEVICE: u32 = 0x6;
const MCI_GETDEVCAPS_CAN_EJECT: u32 = 0x7;
const MCI_GETDEVCAPS_CAN_PLAY: u32 = 0x8;
const MCI_GETDEVCAPS_CAN_SAVE: u32 = 0x9;

/// `MCI_STATUS` mode return values.
const MCI_MODE_STOP: u32 = 525;
const MCI_MODE_PLAY: u32 = 526;
const MCI_MODE_PAUSE: u32 = 529;

/// Device type ids reported by `MCI_GETDEVCAPS_DEVICE_TYPE`.
const MCI_DEVTYPE_OTHER: u32 = 521;
const MCI_DEVTYPE_WAVEFORM_AUDIO: u32 = 522;

/// MCI error codes (`mmsystem.h`).
pub const MCIERR_NOERROR: u32 = 0;
/// `MCIERR_UNRECOGNIZED_COMMAND`.
pub const MCIERR_UNRECOGNIZED_COMMAND: u32 = 261;
/// `MCIERR_INVALID_DEVICE_ID`.
pub const MCIERR_INVALID_DEVICE_ID: u32 = 262;
/// `MCIERR_UNRECOGNIZED_KEYWORD`.
pub const MCIERR_UNRECOGNIZED_KEYWORD: u32 = 259;
/// `MCIERR_INVALID_DEVICE_NAME`.
pub const MCIERR_INVALID_DEVICE_NAME: u32 = 263;
/// `MCIERR_OUT_OF_MEMORY`.
pub const MCIERR_OUT_OF_MEMORY: u32 = 264;
/// `MCIERR_DEVICE_OPEN`.
pub const MCIERR_DEVICE_OPEN: u32 = 265;
/// `MCIERR_FILE_NOT_FOUND`.
pub const MCIERR_FILE_NOT_FOUND: u32 = 275;
/// `MCIERR_UNSUPPORTED_FUNCTION`.
pub const MCIERR_UNSUPPORTED_FUNCTION: u32 = 274;
/// `MCIERR_MISSING_PARAMETER`.
pub const MCIERR_MISSING_PARAMETER: u32 = 273;
/// `MCIERR_BAD_INTEGER`.
pub const MCIERR_BAD_INTEGER: u32 = 270;

impl Win32 {
    /// Current multimedia clock in milliseconds.
    fn winmm_now(&self) -> u64 {
        self.tick_count_ms()
    }

    /// Signal event handles returned by the WinMM layer.
    fn winmm_signal(&mut self, events: &[u64]) {
        for &event in events {
            if event != 0 {
                self.set_event_handle(event);
            }
        }
    }

    /// Poll due multimedia timers and deliver event callbacks.
    fn winmm_poll(&mut self) {
        let now = self.winmm_now();
        let events = self.winmm.poll_timers(now);
        self.winmm_signal(&events);
    }
}

// ----- thunks -----------------------------------------------------------

fn wave_out_open(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(win32.winmm.wave_out_open(&mut win32.memory, arch, args))
}

fn wave_out_close(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_out_close(args))
}

fn wave_out_prepare_header(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(
        win32
            .winmm
            .wave_out_prepare_header(&mut win32.memory, arch, args),
    )
}

fn wave_out_unprepare_header(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(
        win32
            .winmm
            .wave_out_unprepare_header(&mut win32.memory, arch, args),
    )
}

fn wave_out_write(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    let (result, event) = win32.winmm.wave_out_write(&mut win32.memory, arch, args);
    win32.winmm_signal(&[event]);
    u64::from(result)
}

fn wave_out_reset(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(win32.winmm.wave_out_reset(&mut win32.memory, arch, args))
}

fn wave_out_restart(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(
        win32
            .winmm
            .wave_out_restart(&mut win32.memory, arch, args),
    )
}

fn wave_out_pause(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_out_pause(args))
}

fn wave_out_get_position(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(
        win32
            .winmm
            .wave_out_get_position(&mut win32.memory, args),
    )
}

fn wave_out_get_volume(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_out_get_volume(&mut win32.memory, args))
}

fn wave_out_set_volume(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_out_set_volume(&win32.memory, args))
}

fn wave_out_get_num_devs(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

fn wave_out_get_dev_caps_w(win32: &mut Win32, args: &[u64]) -> u64 {
    write_device_caps(
        &mut win32.memory,
        arg(args, 1),
        arg(args, 2),
        84,
        "NexArch WaveOut",
        supported_formats(),
        2,
        true,
    );
    u64::from(MMSYSERR_NOERROR)
}

fn wave_out_get_dev_caps_a(win32: &mut Win32, args: &[u64]) -> u64 {
    write_device_caps(
        &mut win32.memory,
        arg(args, 1),
        arg(args, 2),
        52,
        "NexArch WaveOut",
        supported_formats(),
        2,
        false,
    );
    u64::from(MMSYSERR_NOERROR)
}

fn wave_out_get_error_text_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let code = arg(args, 0) as u32;
    let text = error_text(code).to_owned();
    write_error_text_wide(&mut win32.memory, &text, arg(args, 1), arg(args, 2));
    u64::from(MMSYSERR_NOERROR)
}

fn wave_out_get_error_text_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let code = arg(args, 0) as u32;
    let text = error_text(code).to_owned();
    write_error_text(&mut win32.memory, &text, arg(args, 1), arg(args, 2));
    u64::from(MMSYSERR_NOERROR)
}

fn wave_out_get_id(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let out = arg(args, 1);
    if !win32.winmm.outs.contains_key(&handle) || out == 0 {
        return u64::from(MMSYSERR_INVALPARAM);
    }
    let _ = win32.memory.write_u32(out, 0);
    u64::from(MMSYSERR_NOERROR)
}

fn wave_out_message(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(MMSYSERR_NOTSUPPORTED)
}

fn wave_out_set_playback_rate(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(MMSYSERR_NOTSUPPORTED)
}

fn wave_out_get_playback_rate(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let out = arg(args, 1);
    if !win32.winmm.outs.contains_key(&handle) || out == 0 {
        return u64::from(MMSYSERR_INVALPARAM);
    }
    let _ = win32.memory.write_u32(out, 0x0001_0000);
    u64::from(MMSYSERR_NOERROR)
}

fn wave_out_set_pitch(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(MMSYSERR_NOTSUPPORTED)
}

fn wave_out_get_pitch(win32: &mut Win32, args: &[u64]) -> u64 {
    wave_out_get_playback_rate(win32, args)
}

fn wave_in_open(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(win32.winmm.wave_in_open(&mut win32.memory, arch, args))
}

fn wave_in_close(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_in_close(args))
}

fn wave_in_prepare_header(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(
        win32
            .winmm
            .wave_in_prepare_header(&mut win32.memory, arch, args),
    )
}

fn wave_in_unprepare_header(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(
        win32
            .winmm
            .wave_in_unprepare_header(&mut win32.memory, arch, args),
    )
}

fn wave_in_add_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    let (result, event) = win32.winmm.wave_in_add_buffer(&mut win32.memory, arch, args);
    win32.winmm_signal(&[event]);
    u64::from(result)
}

fn wave_in_start(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    let result = win32.winmm.wave_in_start(&mut win32.memory, arch, args);
    u64::from(result)
}

fn wave_in_stop(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_in_stop(args))
}

fn wave_in_reset(win32: &mut Win32, args: &[u64]) -> u64 {
    let arch = win32.arch();
    u64::from(win32.winmm.wave_in_reset(&mut win32.memory, arch, args))
}

fn wave_in_get_position(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.wave_in_get_position(&mut win32.memory, args))
}

fn wave_in_get_num_devs(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

fn wave_in_get_dev_caps_w(win32: &mut Win32, args: &[u64]) -> u64 {
    write_device_caps(
        &mut win32.memory,
        arg(args, 1),
        arg(args, 2),
        80,
        "NexArch WaveIn",
        supported_formats(),
        2,
        true,
    );
    u64::from(MMSYSERR_NOERROR)
}

fn wave_in_get_dev_caps_a(win32: &mut Win32, args: &[u64]) -> u64 {
    write_device_caps(
        &mut win32.memory,
        arg(args, 1),
        arg(args, 2),
        48,
        "NexArch WaveIn",
        supported_formats(),
        2,
        false,
    );
    u64::from(MMSYSERR_NOERROR)
}

fn wave_in_get_error_text_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let code = arg(args, 0) as u32;
    let text = error_text(code).to_owned();
    write_error_text_wide(&mut win32.memory, &text, arg(args, 1), arg(args, 2));
    u64::from(MMSYSERR_NOERROR)
}

fn wave_in_get_error_text_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let code = arg(args, 0) as u32;
    let text = error_text(code).to_owned();
    write_error_text(&mut win32.memory, &text, arg(args, 1), arg(args, 2));
    u64::from(MMSYSERR_NOERROR)
}

fn wave_in_message(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(MMSYSERR_NOTSUPPORTED)
}

fn time_begin_period(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.time_begin_period(args))
}

fn time_end_period(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.time_end_period(args))
}

fn time_set_event(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.winmm_poll();
    let now = win32.winmm_now();
    u64::from(win32.winmm.time_set_event(now, args))
}

fn time_kill_event(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.winmm.time_kill_event(args))
}

// ----- MCI / PlaySound --------------------------------------------------

fn read_guest_string(win32: &Win32, pointer: u64) -> Option<String> {
    if pointer == 0 {
        return None;
    }
    win32.memory.read_cstring(pointer, 4096).ok()
}

fn read_guest_wide(win32: &Win32, pointer: u64) -> Option<String> {
    if pointer == 0 {
        return None;
    }
    crate::string::read_wide_cstring(&win32.memory, pointer, 4096).ok()
}

fn write_guest_wide(win32: &mut Win32, pointer: u64, length: u64, text: &str) {
    if pointer == 0 || length == 0 {
        return;
    }
    let mut units: Vec<u16> = text.encode_utf16().take(length as usize - 1).collect();
    units.push(0);
    let _ = crate::string::write_wide(&mut win32.memory, pointer, &units);
}

fn write_guest_ansi(win32: &mut Win32, pointer: u64, length: u64, text: &str) {
    if pointer == 0 || length == 0 {
        return;
    }
    write_error_text(&mut win32.memory, text, pointer, length);
}

fn tokenize(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in command.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                if !quoted && !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn parse_mci_number(token: &str) -> Option<u32> {
    token.parse::<u32>().ok()
}

impl Win32 {
    fn mci_send_string_w(&mut self, args: &[u64]) -> u64 {
        let command_ptr = arg(args, 0);
        let return_ptr = arg(args, 1);
        let return_len = arg(args, 2);
        let notify_hwnd = arg(args, 3);
        let Some(command) = read_guest_wide(self, command_ptr) else {
            return u64::from(MCIERR_MISSING_PARAMETER);
        };
        let (result, output) = self.mci_command(&command, notify_hwnd);
        if !output.is_empty() {
            write_guest_wide(self, return_ptr, return_len, &output);
        }
        u64::from(result)
    }

    fn mci_send_string_a(&mut self, args: &[u64]) -> u64 {
        let command_ptr = arg(args, 0);
        let return_ptr = arg(args, 1);
        let return_len = arg(args, 2);
        let notify_hwnd = arg(args, 3);
        let Some(command) = read_guest_string(self, command_ptr) else {
            return u64::from(MCIERR_MISSING_PARAMETER);
        };
        let (result, output) = self.mci_command(&command, notify_hwnd);
        if !output.is_empty() {
            write_guest_ansi(self, return_ptr, return_len, &output);
        }
        u64::from(result)
    }

    /// Execute one MCI command string, returning `(error, output)`.
    fn mci_command(&mut self, command: &str, notify_hwnd: u64) -> (u32, String) {
        let tokens = tokenize(command);
        let Some(verb) = tokens.first() else {
            return (MCIERR_UNRECOGNIZED_COMMAND, String::new());
        };
        match verb.to_ascii_lowercase().as_str() {
            "open" => {
                let element = tokens.get(1).cloned().unwrap_or_default();
                let mut kind = String::new();
                let mut alias = None;
                let mut shareable = false;
                let mut index = 2;
                while index < tokens.len() {
                    match tokens[index].to_ascii_lowercase().as_str() {
                        "type" => {
                            kind = tokens.get(index + 1).cloned().unwrap_or_default();
                            index += 2;
                        }
                        "alias" => {
                            alias = tokens.get(index + 1).cloned();
                            index += 2;
                        }
                        "shareable" => {
                            shareable = true;
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
                let wav = self.read_wav_path(&element);
                match self.winmm.mci_open(&element, &kind, alias, shareable, wav) {
                    Some(_) => (MCIERR_NOERROR, String::new()),
                    None => (MCIERR_DEVICE_OPEN, String::new()),
                }
            }
            "play" | "stop" | "pause" | "resume" | "close" | "status" | "seek" => {
                let Some(name) = tokens.get(1) else {
                    return (MCIERR_MISSING_PARAMETER, String::new());
                };
                let Some(id) = self.winmm.mci_device_id(name) else {
                    return (MCIERR_INVALID_DEVICE_NAME, String::new());
                };
                let mut from = None;
                let mut to = None;
                let mut notify = false;
                let mut index = 2;
                while index < tokens.len() {
                    match tokens[index].to_ascii_lowercase().as_str() {
                        "from" => {
                            from = tokens.get(index + 1).and_then(|t| parse_mci_number(t));
                            index += 2;
                        }
                        "to" => {
                            to = tokens.get(index + 1).and_then(|t| parse_mci_number(t));
                            index += 2;
                        }
                        "notify" => {
                            notify = true;
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
                let verb = verb.to_ascii_lowercase();
                let result = match verb.as_str() {
                    "play" => {
                        let result = self.winmm.mci_play(id, from, to);
                        if notify && result == MCIERR_NOERROR {
                            if let Some(device) = self.winmm.mci.get_mut(&id) {
                                device.notify_hwnd = notify_hwnd;
                            }
                            self.winmm
                                .pending_notifications
                                .push_back((notify_hwnd, 1, u64::from(id)));
                        }
                        result
                    }
                    "stop" => self.winmm.mci_stop(id, false),
                    "pause" => self.winmm.mci_stop(id, true),
                    "resume" => self.winmm.mci_resume(id),
                    "close" => self.winmm.mci_close(id),
                    "seek" => {
                        if let Some(device) = self.winmm.mci.get_mut(&id) {
                            device.position_ms = from.unwrap_or(0);
                        }
                        MCIERR_NOERROR
                    }
                    "status" => {
                        let item = tokens.get(2).cloned().unwrap_or_default();
                        let (result, output) = self.winmm.mci_status(id, &item);
                        self.deliver_mci_notifications();
                        return (result, output);
                    }
                    _ => MCIERR_UNSUPPORTED_FUNCTION,
                };
                self.deliver_mci_notifications();
                (result, String::new())
            }
            _ => (MCIERR_UNRECOGNIZED_COMMAND, String::new()),
        }
    }

    fn deliver_mci_notifications(&mut self) {
        let pending = self.winmm.take_notifications();
        for (hwnd, wparam, lparam) in pending {
            if hwnd != 0 {
                self.user32.post(crate::user32::Message {
                    hwnd,
                    message: 0x03B9, // MM_MCINOTIFY
                    wparam,
                    lparam,
                });
            }
        }
    }

    fn mci_get_error_string_w(&mut self, args: &[u64]) -> u64 {
        let code = arg(args, 0) as u32;
        let text = mci_error_text(code);
        write_guest_wide(self, arg(args, 1), arg(args, 2), text);
        1
    }

    fn mci_get_error_string_a(&mut self, args: &[u64]) -> u64 {
        let code = arg(args, 0) as u32;
        let text = mci_error_text(code);
        write_guest_ansi(self, arg(args, 1), arg(args, 2), text);
        1
    }

    fn mci_read_string(&self, pointer: u64, wide: bool) -> Option<String> {
        if wide {
            read_guest_wide(self, pointer)
        } else {
            read_guest_string(self, pointer)
        }
    }

    fn mci_send_command_w(&mut self, args: &[u64]) -> u64 {
        self.mci_send_command(args, true)
    }

    fn mci_send_command_a(&mut self, args: &[u64]) -> u64 {
        self.mci_send_command(args, false)
    }

    /// `mciSendCommandW/A`: the message-based MCI surface. It drives the same
    /// device model as `mciSendString`; messages outside the implemented set
    /// report `MCIERR_UNSUPPORTED_FUNCTION`/`MCIERR_UNRECOGNIZED_COMMAND`
    /// rather than pretending to succeed.
    fn mci_send_command(&mut self, args: &[u64], wide: bool) -> u64 {
        let device = arg(args, 0) as u32;
        let message = arg(args, 1) as u32;
        let flags = arg(args, 2) as u32;
        let parms = arg(args, 3);
        let arch = self.arch();
        if message == MCI_OPEN {
            return u64::from(self.mci_open_command(arch, flags, parms, wide));
        }
        if device == 0 || !self.winmm.mci.contains_key(&device) {
            return u64::from(MCIERR_INVALID_DEVICE_ID);
        }
        let result = match message {
            MCI_CLOSE => self.winmm.mci_close(device),
            MCI_PLAY => self.mci_play_command(arch, device, flags, parms),
            MCI_STOP => self.winmm.mci_stop(device, false),
            MCI_PAUSE => self.winmm.mci_stop(device, true),
            MCI_RESUME => self.winmm.mci_resume(device),
            MCI_STATUS => self.mci_status_command(arch, device, flags, parms),
            MCI_GETDEVCAPS => self.mci_getdevcaps_command(arch, device, flags, parms),
            MCI_SET => self.mci_set_command(arch, device, flags, parms),
            MCI_SEEK => self.mci_seek_command(arch, device, flags, parms),
            MCI_INFO => MCIERR_UNSUPPORTED_FUNCTION,
            _ => MCIERR_UNRECOGNIZED_COMMAND,
        };
        self.deliver_mci_notifications();
        u64::from(result)
    }

    fn mci_play_command(&mut self, arch: GuestArch, device: u32, flags: u32, parms: u64) -> u32 {
        if parms == 0 {
            return MCIERR_MISSING_PARAMETER;
        }
        let (from_off, to_off) = match arch {
            GuestArch::X86 => (4, 8),
            GuestArch::X64 => (8, 12),
        };
        let from = if flags & MCI_FROM != 0 {
            self.memory.read_u32(parms + from_off).ok()
        } else {
            None
        };
        let to = if flags & MCI_TO != 0 {
            self.memory.read_u32(parms + to_off).ok()
        } else {
            None
        };
        let result = self.winmm.mci_play(device, from, to);
        if flags & MCI_NOTIFY != 0 && result == MCIERR_NOERROR {
            let callback = read_ptr(&self.memory, arch, parms);
            self.winmm
                .pending_notifications
                .push_back((callback, 1, u64::from(device)));
        }
        result
    }

    fn mci_status_command(&mut self, arch: GuestArch, device: u32, flags: u32, parms: u64) -> u32 {
        if parms == 0 {
            return MCIERR_MISSING_PARAMETER;
        }
        let (return_off, item_off) = match arch {
            GuestArch::X86 => (4, 8),
            GuestArch::X64 => (8, 16),
        };
        let item = if flags & MCI_STATUS_ITEM != 0 {
            self.memory.read_u32(parms + item_off).unwrap_or(0)
        } else {
            0
        };
        match self.mci_status_value(device, item) {
            Some(value) => {
                let _ = write_ptr(&mut self.memory, arch, parms + return_off, value);
                MCIERR_NOERROR
            }
            None => MCIERR_UNRECOGNIZED_KEYWORD,
        }
    }

    fn mci_getdevcaps_command(
        &mut self,
        arch: GuestArch,
        device: u32,
        flags: u32,
        parms: u64,
    ) -> u32 {
        if parms == 0 {
            return MCIERR_MISSING_PARAMETER;
        }
        let (return_off, item_off) = match arch {
            GuestArch::X86 => (4, 8),
            GuestArch::X64 => (8, 12),
        };
        let item = if flags & MCI_GETDEVCAPS_ITEM != 0 {
            self.memory.read_u32(parms + item_off).unwrap_or(0)
        } else {
            0
        };
        let value = self.mci_device_capability(device, item);
        let _ = self.memory.write_u32(parms + return_off, value);
        MCIERR_NOERROR
    }

    fn mci_set_command(&mut self, arch: GuestArch, device: u32, flags: u32, parms: u64) -> u32 {
        if parms == 0 {
            return MCIERR_MISSING_PARAMETER;
        }
        if flags & MCI_SET_TIME_FORMAT != 0 {
            let offset = match arch {
                GuestArch::X86 => 4,
                GuestArch::X64 => 8,
            };
            let format = self.memory.read_u32(parms + offset).unwrap_or(0);
            if let Some(dev) = self.winmm.mci.get_mut(&device) {
                dev.time_format = format;
            }
            MCIERR_NOERROR
        } else if flags & MCI_SET_AUDIO != 0 {
            // Volume/mute requests are accepted; the mixer has no per-device
            // gain beyond `waveOutSetVolume`.
            MCIERR_NOERROR
        } else {
            MCIERR_UNSUPPORTED_FUNCTION
        }
    }

    fn mci_seek_command(&mut self, arch: GuestArch, device: u32, flags: u32, parms: u64) -> u32 {
        let offset = match arch {
            GuestArch::X86 => 4,
            GuestArch::X64 => 8,
        };
        let position = self.memory.read_u32(parms + offset).unwrap_or(0);
        let Some(dev) = self.winmm.mci.get_mut(&device) else {
            return MCIERR_INVALID_DEVICE_ID;
        };
        if flags & MCI_SEEK_TO_START != 0 {
            dev.position_ms = 0;
            MCIERR_NOERROR
        } else if flags & MCI_SEEK_TO_END != 0 {
            dev.position_ms = dev.length_ms;
            MCIERR_NOERROR
        } else if flags & MCI_TO != 0 {
            dev.position_ms = position;
            MCIERR_NOERROR
        } else {
            MCIERR_MISSING_PARAMETER
        }
    }

    /// Open a device from an `MCI_OPEN_PARMS` block, writing back the id.
    fn mci_open_command(&mut self, arch: GuestArch, flags: u32, parms: u64, wide: bool) -> u32 {
        if parms == 0 {
            return MCIERR_MISSING_PARAMETER;
        }
        let (type_off, element_off, alias_off) = match arch {
            GuestArch::X86 => (4, 8, 12),
            GuestArch::X64 => (8, 16, 24),
        };
        let kind = if flags & MCI_OPEN_TYPE != 0 {
            let pointer = read_ptr(&self.memory, arch, parms + type_off);
            if flags & MCI_OPEN_TYPE_ID != 0 {
                match (pointer as u32) & 0xFFFF {
                    MCI_DEVTYPE_WAVEFORM_AUDIO => "waveaudio".to_owned(),
                    519 => "animation".to_owned(),
                    520 => "digitalvideo".to_owned(),
                    523 => "sequencer".to_owned(),
                    516 => "cdaudio".to_owned(),
                    _ => String::new(),
                }
            } else {
                self.mci_read_string(pointer, wide).unwrap_or_default()
            }
        } else {
            String::new()
        };
        let element = if flags & MCI_OPEN_ELEMENT != 0 {
            let pointer = read_ptr(&self.memory, arch, parms + element_off);
            self.mci_read_string(pointer, wide).unwrap_or_default()
        } else {
            String::new()
        };
        let alias = if flags & MCI_OPEN_ALIAS != 0 {
            let pointer = read_ptr(&self.memory, arch, parms + alias_off);
            self.mci_read_string(pointer, wide)
        } else {
            None
        };
        let shareable = flags & MCI_OPEN_SHAREABLE != 0;
        let wav = if element.is_empty() {
            None
        } else {
            self.read_wav_path(&element)
        };
        match self.winmm.mci_open(&element, &kind, alias, shareable, wav) {
            Some(id) => {
                let _ = self.memory.write_u32(parms, id);
                MCIERR_NOERROR
            }
            None => MCIERR_DEVICE_OPEN,
        }
    }

    fn mci_status_value(&self, device: u32, item: u32) -> Option<u64> {
        let dev = self.winmm.mci.get(&device)?;
        Some(match item {
            MCI_STATUS_LENGTH => u64::from(dev.length_ms),
            MCI_STATUS_POSITION => u64::from(dev.position_ms),
            MCI_STATUS_NUMBER_OF_TRACKS | MCI_STATUS_READY | MCI_STATUS_CURRENT_TRACK => 1,
            MCI_STATUS_MODE => u64::from(match dev.state {
                MciState::Stopped => MCI_MODE_STOP,
                MciState::Playing => MCI_MODE_PLAY,
                MciState::Paused => MCI_MODE_PAUSE,
            }),
            MCI_STATUS_MEDIA_PRESENT => u64::from(dev.wav.is_some() || !dev.element.is_empty()),
            MCI_STATUS_TIME_FORMAT => u64::from(dev.time_format),
            _ => return None,
        })
    }

    fn mci_device_capability(&self, device: u32, item: u32) -> u32 {
        let Some(dev) = self.winmm.mci.get(&device) else {
            return 0;
        };
        match item {
            MCI_GETDEVCAPS_CAN_RECORD
            | MCI_GETDEVCAPS_HAS_VIDEO
            | MCI_GETDEVCAPS_CAN_EJECT
            | MCI_GETDEVCAPS_CAN_SAVE => 0,
            MCI_GETDEVCAPS_HAS_AUDIO
            | MCI_GETDEVCAPS_USES_FILES
            | MCI_GETDEVCAPS_CAN_PLAY => 1,
            MCI_GETDEVCAPS_DEVICE_TYPE => {
                if dev.kind.eq_ignore_ascii_case("waveaudio") {
                    MCI_DEVTYPE_WAVEFORM_AUDIO
                } else {
                    MCI_DEVTYPE_OTHER
                }
            }
            MCI_GETDEVCAPS_COMPOUND_DEVICE => u32::from(!dev.element.is_empty()),
            _ => 0,
        }
    }

    fn play_sound(&mut self, args: &[u64], wide: bool) -> u64 {
        let name_ptr = arg(args, 0);
        let module = arg(args, 1);
        let flags = arg(args, 2) as u32;
        let _ = module;
        if name_ptr == 0 && flags & 0x0040 == 0 {
            // Stop all sounds (SND_PURGE without a name).
            for device in self.winmm.outs.values_mut() {
                let _ = device.out.reset();
            }
            return 1;
        }
        let (format, data) = if flags & 0x0004 != 0 {
            // SND_MEMORY: `name_ptr` points at a complete WAV image.
            let size = read_wav_memory_size(&self.memory, name_ptr).unwrap_or(0);
            if size > MAX_WAV_IMAGE_BYTES {
                return 0;
            }
            let mut bytes = vec![0u8; size];
            if size == 0 || self.memory.read(name_ptr, &mut bytes).is_err() {
                return 0;
            }
            match parse_wav(&bytes) {
                Some(wav) => wav,
                None => return 0,
            }
        } else {
            let path = if wide {
                read_guest_wide(self, name_ptr)
            } else {
                read_guest_string(self, name_ptr)
            };
            let Some(path) = path else {
                return 0;
            };
            let Some(wav) = self.read_wav_path(&path) else {
                return 0;
            };
            wav
        };
        let Ok(mut out) =
            WaveOut::open(self.winmm.pcm.clone(), format.rate, format.channels as u8)
        else {
            return 0;
        };
        let pcm = format.decode(&data, self.winmm.volume);
        if out.write(&pcm).is_err() {
            return 0;
        }
        let _ = out.flush();
        let _ = out.close();
        1
    }

    /// Read and parse a WAV file through the sandbox file manager.
    fn read_wav_path(&mut self, path: &str) -> Option<(WaveFormat, Vec<u8>)> {
        let params = crate::files::OpenParams::new(path.to_owned());
        let handle = self.files.open(&params, &mut self.handles).ok()?;
        let size = self.files.size(handle).ok()? as usize;
        // A sparse multi-GB guest file must not force a host allocation
        // of its full logical size.
        if size > MAX_WAV_IMAGE_BYTES {
            let _ = self.files.close(handle, &mut self.handles);
            return None;
        }
        let mut bytes = vec![0u8; size];
        let read = self.files.read(handle, &mut bytes).unwrap_or(0);
        let _ = self.files.close(handle, &mut self.handles);
        bytes.truncate(read);
        parse_wav(&bytes)
    }
}

fn mci_error_text(code: u32) -> &'static str {
    match code {
        MCIERR_NOERROR => "The operation completed successfully",
        MCIERR_UNRECOGNIZED_COMMAND => "Unrecognized command",
        MCIERR_INVALID_DEVICE_ID => "Invalid MCI device ID",
        MCIERR_UNRECOGNIZED_KEYWORD => "Unrecognized keyword",
        MCIERR_INVALID_DEVICE_NAME => "Invalid MCI device name",
        MCIERR_OUT_OF_MEMORY => "Out of memory",
        MCIERR_DEVICE_OPEN => "Device already open",
        MCIERR_FILE_NOT_FOUND => "File not found",
        MCIERR_UNSUPPORTED_FUNCTION => "Unsupported MCI function",
        MCIERR_MISSING_PARAMETER => "Missing command parameter",
        MCIERR_BAD_INTEGER => "Invalid integer",
        _ => "Unknown MCI error",
    }
}

/// Size of the WAV image at `address` from its RIFF header.
fn read_wav_memory_size(memory: &WindowsMemory, address: u64) -> Option<usize> {
    let mut header = [0u8; 12];
    memory.read(address, &mut header).ok()?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return None;
    }
    let riff = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    Some(riff.saturating_add(8))
}

// ----- registration -----------------------------------------------------

const WINMM_MODULE: &str = "winmm.dll";

/// Register the `winmm.dll` native module exports.
pub fn register_winmm_modules(win32: &mut Win32) {
    let exports: &[(&str, crate::api::NativeThunk)] = &[
        ("waveOutOpen", wave_out_open),
        ("waveOutClose", wave_out_close),
        ("waveOutPrepareHeader", wave_out_prepare_header),
        ("waveOutUnprepareHeader", wave_out_unprepare_header),
        ("waveOutWrite", wave_out_write),
        ("waveOutReset", wave_out_reset),
        ("waveOutRestart", wave_out_restart),
        ("waveOutPause", wave_out_pause),
        ("waveOutGetPosition", wave_out_get_position),
        ("waveOutGetVolume", wave_out_get_volume),
        ("waveOutSetVolume", wave_out_set_volume),
        ("waveOutGetNumDevs", wave_out_get_num_devs),
        ("waveOutGetDevCapsW", wave_out_get_dev_caps_w),
        ("waveOutGetDevCapsA", wave_out_get_dev_caps_a),
        ("waveOutGetErrorTextW", wave_out_get_error_text_w),
        ("waveOutGetErrorTextA", wave_out_get_error_text_a),
        ("waveOutGetID", wave_out_get_id),
        ("waveOutMessage", wave_out_message),
        ("waveOutSetPlaybackRate", wave_out_set_playback_rate),
        ("waveOutGetPlaybackRate", wave_out_get_playback_rate),
        ("waveOutSetPitch", wave_out_set_pitch),
        ("waveOutGetPitch", wave_out_get_pitch),
        ("waveInOpen", wave_in_open),
        ("waveInClose", wave_in_close),
        ("waveInPrepareHeader", wave_in_prepare_header),
        ("waveInUnprepareHeader", wave_in_unprepare_header),
        ("waveInAddBuffer", wave_in_add_buffer),
        ("waveInStart", wave_in_start),
        ("waveInStop", wave_in_stop),
        ("waveInReset", wave_in_reset),
        ("waveInGetPosition", wave_in_get_position),
        ("waveInGetNumDevs", wave_in_get_num_devs),
        ("waveInGetDevCapsW", wave_in_get_dev_caps_w),
        ("waveInGetDevCapsA", wave_in_get_dev_caps_a),
        ("waveInGetErrorTextW", wave_in_get_error_text_w),
        ("waveInGetErrorTextA", wave_in_get_error_text_a),
        ("waveInMessage", wave_in_message),
        ("timeBeginPeriod", time_begin_period),
        ("timeEndPeriod", time_end_period),
        ("timeSetEvent", time_set_event),
        ("timeKillEvent", time_kill_event),
        ("mciSendStringW", |w: &mut Win32, a: &[u64]| w.mci_send_string_w(a)),
        ("mciSendStringA", |w: &mut Win32, a: &[u64]| w.mci_send_string_a(a)),
        ("mciSendCommandW", |w: &mut Win32, a: &[u64]| w.mci_send_command_w(a)),
        ("mciSendCommandA", |w: &mut Win32, a: &[u64]| w.mci_send_command_a(a)),
        ("mciGetErrorStringW", |w: &mut Win32, a: &[u64]| w.mci_get_error_string_w(a)),
        ("mciGetErrorStringA", |w: &mut Win32, a: &[u64]| w.mci_get_error_string_a(a)),
        ("PlaySoundW", |w: &mut Win32, a: &[u64]| w.play_sound(a, true)),
        ("PlaySoundA", |w: &mut Win32, a: &[u64]| w.play_sound(a, false)),
        ("sndPlaySoundW", |w: &mut Win32, a: &[u64]| w.play_sound(a, true)),
        ("sndPlaySoundA", |w: &mut Win32, a: &[u64]| w.play_sound(a, false)),
    ];
    let module = NativeModule {
        name: WINMM_MODULE.to_owned(),
        base: 0,
        exports: exports
            .iter()
            .map(|&(name, thunk)| NativeExport {
                name: name.to_owned(),
                address: 0,
                thunk,
            })
            .collect(),
    };
    win32.register_native_module(module);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32.memory.reserve(SCRATCH, 0x2_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x2_0000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    fn write_format(win32: &mut Win32, address: u64, tag: u16, channels: u16, rate: u32, bits: u16) {
        let block = channels * (bits / 8);
        let mut raw = [0u8; 18];
        raw[0..2].copy_from_slice(&tag.to_le_bytes());
        raw[2..4].copy_from_slice(&channels.to_le_bytes());
        raw[4..8].copy_from_slice(&rate.to_le_bytes());
        raw[8..12].copy_from_slice(&(rate * u32::from(block)).to_le_bytes());
        raw[12..14].copy_from_slice(&block.to_le_bytes());
        raw[14..16].copy_from_slice(&bits.to_le_bytes());
        win32.memory.write(address, &raw).unwrap();
    }

    fn write_header(win32: &mut Win32, address: u64, data: u64, length: u32) {
        let layout = HeaderLayout::for_arch(win32.arch());
        let _ = win32.memory.write(address, &vec![0u8; layout.size as usize]);
        match win32.arch() {
            GuestArch::X64 => {
                win32.memory.write_u64(address + layout.lp_data, data).unwrap();
            }
            GuestArch::X86 => {
                win32.memory.write_u32(address + layout.lp_data, data as u32).unwrap();
            }
        }
        win32
            .memory
            .write_u32(address + layout.buffer_length, length)
            .unwrap();
    }

    fn read_ptr_out(win32: &Win32, address: u64) -> u64 {
        read_ptr(&win32.memory, win32.arch(), address)
    }

    #[test]
    fn wave_out_open_prepare_write_position_close() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let fmt = SCRATCH;
            write_format(&mut win32, fmt, 1, 2, 44_100, 16);
            let hwo_slot = SCRATCH + 0x20;
            assert_eq!(
                win32.dispatch(
                    "WINMM.dll",
                    "waveOutOpen",
                    &[hwo_slot, u64::from(WAVE_MAPPER), fmt, 0, 0, 0],
                ),
                Some(0)
            );
            let hwo = read_ptr_out(&win32, hwo_slot);
            assert_ne!(hwo, 0);
            assert_eq!(win32.winmm.open_out_devices(), 1);

            let header = SCRATCH + 0x100;
            let pcm = SCRATCH + 0x1000;
            let samples: Vec<i16> = vec![1000, -1000, 2000, -2000, 3000, -3000, 4000, -4000];
            let mut bytes = Vec::new();
            for sample in &samples {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            win32.memory.write(pcm, &bytes).unwrap();
            write_header(&mut win32, header, pcm, bytes.len() as u32);

            let header_size = HeaderLayout::for_arch(arch).size;
            assert_eq!(
                win32.dispatch("WINMM.dll", "waveOutPrepareHeader", &[hwo, header, header_size]),
                Some(0)
            );
            let layout = HeaderLayout::for_arch(arch);
            assert_ne!(layout.flags(&win32.memory, header) & WHDR_PREPARED, 0);

            assert_eq!(
                win32.dispatch("WINMM.dll", "waveOutWrite", &[hwo, header, header_size]),
                Some(0)
            );
            assert_ne!(layout.flags(&win32.memory, header) & WHDR_DONE, 0);
            assert!(win32.winmm.recorded_samples() > 0);
            let recorded = win32.winmm.take_audio();
            assert!(!recorded.is_empty());
            assert!(recorded.iter().any(|&s| s != 0));

            let time = SCRATCH + 0x200;
            win32.memory.write_u32(time, TIME_SAMPLES).unwrap();
            assert_eq!(
                win32.dispatch("WINMM.dll", "waveOutGetPosition", &[hwo, time, 12]),
                Some(0)
            );
            assert_eq!(win32.memory.read_u32(time + 4).unwrap(), 4);

            assert_eq!(
                win32.dispatch("WINMM.dll", "waveOutClose", &[hwo]),
                Some(0)
            );
            assert_eq!(win32.winmm.open_out_devices(), 0);
        }
    }

    #[test]
    fn wave_out_pcm_drains_through_the_host_ring() {
        let mut win32 = setup(GuestArch::X64);
        let fmt = SCRATCH;
        write_format(&mut win32, fmt, 1, 1, 48_000, 16);
        let hwo_slot = SCRATCH + 0x20;
        win32
            .dispatch("WINMM.dll", "waveOutOpen", &[hwo_slot, 0, fmt, 0, 0, 0])
            .unwrap();
        let hwo = read_ptr_out(&win32, hwo_slot);
        let header = SCRATCH + 0x100;
        let pcm = SCRATCH + 0x1000;
        let samples: Vec<i16> = (1..=16).collect();
        let mut bytes = Vec::new();
        for sample in &samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        win32.memory.write(pcm, &bytes).unwrap();
        write_header(&mut win32, header, pcm, bytes.len() as u32);
        win32
            .dispatch("WINMM.dll", "waveOutPrepareHeader", &[hwo, header, 48])
            .unwrap();
        win32
            .dispatch("WINMM.dll", "waveOutWrite", &[hwo, header, 48])
            .unwrap();

        // The host handle shares the playback ring with the Win32 state.
        let sink = win32.winmm.audio_sink();
        assert_eq!(nexarch_audio::AudioSink::sample_rate(&sink), 48_000);
        let available = win32.winmm.recorded_samples();
        assert_eq!(available, samples.len());

        let mut first = [0i16; 4];
        assert_eq!(win32.winmm.drain_audio(&mut first), 4);
        assert_eq!(&first[..], &samples[..4]);
        assert_eq!(win32.winmm.audio_underruns(), 0);

        // A drain larger than what is queued counts one underrun.
        let mut rest = vec![0i16; available];
        assert_eq!(win32.winmm.drain_audio(&mut rest), available - 4);
        assert_eq!(&rest[..available - 4], &samples[4..]);
        assert_eq!(win32.winmm.recorded_samples(), 0);
        assert_eq!(win32.winmm.audio_underruns(), 1);
        assert_eq!(win32.winmm.audio_overruns(), 0);

        let mut empty = [0i16; 1];
        assert_eq!(win32.winmm.drain_audio(&mut empty), 0);
        assert_eq!(win32.winmm.audio_underruns(), 2);
    }

    #[test]
    fn wave_out_rejects_unprepared_and_bad_formats() {
        let mut win32 = setup(GuestArch::X64);
        let fmt = SCRATCH;
        write_format(&mut win32, fmt, 1, 2, 44_100, 16);
        let hwo_slot = SCRATCH + 0x20;
        win32
            .dispatch("WINMM.dll", "waveOutOpen", &[hwo_slot, 0, fmt, 0, 0, 0])
            .unwrap();
        let hwo = read_ptr_out(&win32, hwo_slot);
        let header = SCRATCH + 0x100;
        write_header(&mut win32, header, SCRATCH + 0x1000, 4);
        // Not prepared first.
        assert_eq!(
            win32.dispatch("WINMM.dll", "waveOutWrite", &[hwo, header, 48]),
            Some(u64::from(WAVERR_UNPREPARED))
        );
        // Unsupported format: 4 channels.
        let bad = SCRATCH + 0x40;
        write_format(&mut win32, bad, 1, 4, 44_100, 16);
        let slot = SCRATCH + 0x28;
        assert_eq!(
            win32.dispatch("WINMM.dll", "waveOutOpen", &[slot, 0, bad, 0, 0, 0]),
            Some(u64::from(WAVERR_BADFORMAT))
        );
        // Invalid handle.
        assert_eq!(
            win32.dispatch("WINMM.dll", "waveOutClose", &[0xdead]),
            Some(u64::from(MMSYSERR_INVALIDHANDLE))
        );
    }

    #[test]
    fn wave_out_pause_defers_header_completion() {
        let mut win32 = setup(GuestArch::X64);
        let fmt = SCRATCH;
        write_format(&mut win32, fmt, 1, 1, 48_000, 16);
        let hwo_slot = SCRATCH + 0x20;
        win32
            .dispatch("WINMM.dll", "waveOutOpen", &[hwo_slot, 0, fmt, 0, 0, 0])
            .unwrap();
        let hwo = read_ptr_out(&win32, hwo_slot);
        let header = SCRATCH + 0x100;
        let pcm = SCRATCH + 0x1000;
        win32.memory.write(pcm, &[1u8; 16]).unwrap();
        write_header(&mut win32, header, pcm, 16);
        let layout = HeaderLayout::for_arch(GuestArch::X64);
        win32
            .dispatch("WINMM.dll", "waveOutPrepareHeader", &[hwo, header, 48])
            .unwrap();
        win32.dispatch("WINMM.dll", "waveOutPause", &[hwo]).unwrap();
        win32
            .dispatch("WINMM.dll", "waveOutWrite", &[hwo, header, 48])
            .unwrap();
        assert_eq!(layout.flags(&win32.memory, header) & WHDR_DONE, 0);
        assert_ne!(layout.flags(&win32.memory, header) & WHDR_INQUEUE, 0);
        win32
            .dispatch("WINMM.dll", "waveOutRestart", &[hwo])
            .unwrap();
        assert_ne!(layout.flags(&win32.memory, header) & WHDR_DONE, 0);
        assert!(win32.winmm.recorded_samples() > 0);
    }

    #[test]
    fn wave_in_completes_buffers_with_silence() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let fmt = SCRATCH;
            write_format(&mut win32, fmt, 1, 1, 8_000, 16);
            let hwi_slot = SCRATCH + 0x20;
            assert_eq!(
                win32.dispatch("WINMM.dll", "waveInOpen", &[hwi_slot, 0, fmt, 0, 0, 0]),
                Some(0)
            );
            let hwi = read_ptr_out(&win32, hwi_slot);
            let header = SCRATCH + 0x100;
            let buffer = SCRATCH + 0x1000;
            win32.memory.write(buffer, &[0xAAu8; 32]).unwrap();
            write_header(&mut win32, header, buffer, 32);
            let header_size = HeaderLayout::for_arch(arch).size;
            win32
                .dispatch("WINMM.dll", "waveInPrepareHeader", &[hwi, header, header_size])
                .unwrap();
            win32
                .dispatch("WINMM.dll", "waveInAddBuffer", &[hwi, header, header_size])
                .unwrap();
            win32.dispatch("WINMM.dll", "waveInStart", &[hwi]).unwrap();
            let layout = HeaderLayout::for_arch(arch);
            assert_ne!(layout.flags(&win32.memory, header) & WHDR_DONE, 0);
            assert_eq!(win32.memory.read_u32(header + layout.bytes_recorded).unwrap(), 32);
            let mut buffer_bytes = [1u8; 4];
            win32.memory.read(buffer, &mut buffer_bytes).unwrap();
            assert_eq!(buffer_bytes, [0u8; 4], "capture delivers silence");
            let time = SCRATCH + 0x200;
            win32.memory.write_u32(time, TIME_BYTES).unwrap();
            win32
                .dispatch("WINMM.dll", "waveInGetPosition", &[hwi, time, 12])
                .unwrap();
            assert_eq!(win32.memory.read_u32(time + 4).unwrap(), 32);
            win32.dispatch("WINMM.dll", "waveInClose", &[hwi]).unwrap();
        }
    }

    #[test]
    fn timer_periods_and_event_callbacks() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(win32.dispatch("WINMM.dll", "timeBeginPeriod", &[1]), Some(0));
        assert_eq!(win32.winmm.timer_period(), 1);
        assert_eq!(win32.dispatch("WINMM.dll", "timeEndPeriod", &[1]), Some(0));
        assert_eq!(win32.winmm.timer_period(), 0);
        assert_eq!(
            win32.dispatch("WINMM.dll", "timeEndPeriod", &[1]),
            Some(u64::from(TIMERR_NOCANDO))
        );

        let event = win32
            .dispatch("kernel32.dll", "CreateEventA", &[0, 0, 0, 0])
            .unwrap();
        let id = win32
            .dispatch(
                "WINMM.dll",
                "timeSetEvent",
                &[10, 1, event, 0, u64::from(TIME_CALLBACK_EVENT_SET)],
            )
            .unwrap();
        assert_ne!(id, 0);
        assert_eq!(win32.winmm.timer_count(), 1);
        // Force the due time so the test does not depend on wall clock.
        win32.winmm.timers.get_mut(&(id as u32)).unwrap().next_fire_ms = 0;
        let events = win32.winmm.poll_timers(0);
        assert_eq!(events, vec![event]);
        assert_eq!(win32.winmm.timer_count(), 0);
        assert_eq!(win32.dispatch("WINMM.dll", "timeKillEvent", &[id]), Some(97));
    }

    #[test]
    fn mci_open_status_play_close() {
        let mut win32 = setup(GuestArch::X64);
        let command = SCRATCH + 0x1000;
        let output = SCRATCH + 0x2000;
        let write_cmd = |win32: &mut Win32, text: &str| {
            let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
            crate::string::write_wide(&mut win32.memory, command, &units).unwrap();
        };
        write_cmd(&mut win32, "open nothere.avi alias clip");
        assert_eq!(
            win32.dispatch("WINMM.dll", "mciSendStringW", &[command, output, 256, 0]),
            Some(0)
        );
        write_cmd(&mut win32, "status clip mode");
        assert_eq!(
            win32.dispatch("WINMM.dll", "mciSendStringW", &[command, output, 256, 0]),
            Some(0)
        );
        assert_eq!(read_guest_wide(&win32, output).unwrap(), "stopped");

        // Attach a real WAV payload to the opened device and play it.
        let id = win32.winmm.mci_device_id("clip").unwrap();
        let pcm: Vec<u8> = (0..64u8).collect();
        win32
            .winmm
            .mci
            .get_mut(&id)
            .unwrap()
            .set_wav(
                WaveFormat {
                    tag: 1,
                    channels: 1,
                    rate: 8_000,
                    avg_bytes_per_sec: 16_000,
                    block_align: 2,
                    bits: 16,
                },
                pcm,
            );
        write_cmd(&mut win32, "play clip");
        assert_eq!(
            win32.dispatch("WINMM.dll", "mciSendStringW", &[command, output, 256, 0]),
            Some(0)
        );
        assert!(win32.winmm.recorded_samples() > 0);

        write_cmd(&mut win32, "close clip");
        assert_eq!(
            win32.dispatch("WINMM.dll", "mciSendStringW", &[command, output, 256, 0]),
            Some(0)
        );
        write_cmd(&mut win32, "status clip mode");
        assert_eq!(
            win32.dispatch("WINMM.dll", "mciSendStringW", &[command, output, 256, 0]),
            Some(u64::from(MCIERR_INVALID_DEVICE_NAME))
        );
    }

    fn write_mci_string(win32: &mut Win32, address: u64, text: &str, wide: bool) {
        if wide {
            let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
            crate::string::write_wide(&mut win32.memory, address, &units).unwrap();
        } else {
            let bytes: Vec<u8> = text.bytes().chain([0]).collect();
            win32.memory.write(address, &bytes).unwrap();
        }
    }

    /// Open `nothere.wav` as `cmdclip` through `mciSendCommand` and return
    /// `(device id, parms address)`.
    fn mci_command_open(win32: &mut Win32, wide: bool) -> (u32, u64) {
        let arch = win32.arch();
        let parms = SCRATCH + 0x200;
        let element = SCRATCH + 0x400;
        let alias = SCRATCH + 0x500;
        let (element_off, alias_off) = match arch {
            GuestArch::X64 => (16, 24),
            GuestArch::X86 => (8, 12),
        };
        write_mci_string(win32, element, "nothere.wav", wide);
        write_mci_string(win32, alias, "cmdclip", wide);
        match arch {
            GuestArch::X64 => {
                win32.memory.write_u64(parms + element_off, element).unwrap();
                win32.memory.write_u64(parms + alias_off, alias).unwrap();
            }
            GuestArch::X86 => {
                win32
                    .memory
                    .write_u32(parms + element_off, element as u32)
                    .unwrap();
                win32
                    .memory
                    .write_u32(parms + alias_off, alias as u32)
                    .unwrap();
            }
        }
        let name = if wide { "mciSendCommandW" } else { "mciSendCommandA" };
        assert_eq!(
            win32.dispatch(
                "WINMM.dll",
                name,
                &[
                    0,
                    u64::from(MCI_OPEN),
                    u64::from(MCI_OPEN_ELEMENT | MCI_OPEN_ALIAS),
                    parms,
                ],
            ),
            Some(0)
        );
        (win32.memory.read_u32(parms).unwrap(), parms)
    }

    /// Query `MCI_STATUS_MODE` through `mciSendCommand` and decode the return.
    fn mci_command_status_mode(win32: &mut Win32, name: &str, id: u32, parms: u64) -> u32 {
        let (return_off, item_off) = match win32.arch() {
            GuestArch::X64 => (8, 16),
            GuestArch::X86 => (4, 8),
        };
        win32
            .memory
            .write_u32(parms + item_off, MCI_STATUS_MODE)
            .unwrap();
        assert_eq!(
            win32.dispatch(
                "WINMM.dll",
                name,
                &[
                    u64::from(id),
                    u64::from(MCI_STATUS),
                    u64::from(MCI_STATUS_ITEM),
                    parms,
                ],
            ),
            Some(0)
        );
        match win32.arch() {
            GuestArch::X64 => win32.memory.read_u64(parms + return_off).unwrap() as u32,
            GuestArch::X86 => win32.memory.read_u32(parms + return_off).unwrap(),
        }
    }

    #[test]
    fn mci_send_command_open_status_play_close() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            for wide in [true, false] {
                let mut win32 = setup(arch);
                let name = if wide { "mciSendCommandW" } else { "mciSendCommandA" };
                let (id, parms) = mci_command_open(&mut win32, wide);
                assert_ne!(id, 0);
                assert_eq!(
                    mci_command_status_mode(&mut win32, name, id, parms),
                    MCI_MODE_STOP
                );

                // PLAY moves the device to the playing state.
                assert_eq!(
                    win32.dispatch(
                        "WINMM.dll",
                        name,
                        &[u64::from(id), u64::from(MCI_PLAY), 0, parms]
                    ),
                    Some(0)
                );
                assert_eq!(
                    mci_command_status_mode(&mut win32, name, id, parms),
                    MCI_MODE_PLAY
                );

                // A recognised but unimplemented message reports an error.
                assert_eq!(
                    win32.dispatch(
                        "WINMM.dll",
                        name,
                        &[u64::from(id), u64::from(MCI_INFO), 0, 0]
                    ),
                    Some(u64::from(MCIERR_UNSUPPORTED_FUNCTION))
                );
                // An unknown message is rejected.
                assert_eq!(
                    win32.dispatch("WINMM.dll", name, &[u64::from(id), 0x0FFF, 0, 0]),
                    Some(u64::from(MCIERR_UNRECOGNIZED_COMMAND))
                );

                assert_eq!(
                    win32.dispatch(
                        "WINMM.dll",
                        name,
                        &[u64::from(id), u64::from(MCI_CLOSE), 0, 0]
                    ),
                    Some(0)
                );
                // The id is gone after close.
                assert_eq!(
                    win32.dispatch(
                        "WINMM.dll",
                        name,
                        &[u64::from(id), u64::from(MCI_STATUS), 0, 0]
                    ),
                    Some(u64::from(MCIERR_INVALID_DEVICE_ID))
                );
            }
        }
    }

    #[test]
    fn device_caps_and_error_text_honour_ansi_and_wide_layouts() {
        let mut win32 = setup(GuestArch::X64);
        let caps = SCRATCH + 0x600;
        win32.memory.write(caps, &[0xAAu8; 96]).unwrap();
        assert_eq!(
            win32.dispatch("WINMM.dll", "waveOutGetDevCapsW", &[0, caps, 84]),
            Some(0)
        );
        // UTF-16 product name at offset 8, then formats/channels at 72/76.
        assert_eq!(
            crate::string::read_wide_cstring(&win32.memory, caps + 8, 32).unwrap(),
            "NexArch WaveOut"
        );
        assert_ne!(win32.memory.read_u32(caps + 72).unwrap(), 0);
        assert_eq!(win32.memory.read_u16(caps + 76).unwrap(), 2);

        // The ANSI variant keeps the 52-byte layout.
        let ansi = SCRATCH + 0x700;
        win32.memory.write(ansi, &[0xAAu8; 64]).unwrap();
        assert_eq!(
            win32.dispatch("WINMM.dll", "waveOutGetDevCapsA", &[0, ansi, 52]),
            Some(0)
        );
        assert_eq!(
            win32.memory.read_cstring(ansi + 8, 32).unwrap(),
            "NexArch WaveOut"
        );
        assert_ne!(win32.memory.read_u32(ansi + 40).unwrap(), 0);

        // Wide error text is UTF-16; ANSI error text is bytes.
        let wide = SCRATCH + 0x800;
        assert_eq!(
            win32.dispatch(
                "WINMM.dll",
                "waveOutGetErrorTextW",
                &[u64::from(MMSYSERR_INVALPARAM), wide, 64],
            ),
            Some(0)
        );
        assert_eq!(
            crate::string::read_wide_cstring(&win32.memory, wide, 64).unwrap(),
            error_text(MMSYSERR_INVALPARAM)
        );
        let ansi = SCRATCH + 0x900;
        assert_eq!(
            win32.dispatch(
                "WINMM.dll",
                "waveOutGetErrorTextA",
                &[u64::from(MMSYSERR_INVALPARAM), ansi, 64],
            ),
            Some(0)
        );
        assert_eq!(
            win32.memory.read_cstring(ansi, 64).unwrap(),
            error_text(MMSYSERR_INVALPARAM)
        );
    }

    #[test]
    fn parse_wav_and_play_sound_memory() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&44u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&8_000u32.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8u32.to_le_bytes());
        wav.extend_from_slice(&[0x10, 0x00, 0x20, 0x00, 0x30, 0x00, 0x40, 0x00]);
        let (format, data) = parse_wav(&wav).unwrap();
        assert_eq!(format.rate, 8_000);
        assert_eq!(data.len(), 8);

        let mut win32 = setup(GuestArch::X64);
        let image = SCRATCH + 0x1000;
        win32.memory.write(image, &wav).unwrap();
        // SND_MEMORY (4) | SND_NODEFAULT (2) | SND_SYNC (0)
        assert_eq!(
            win32.dispatch("WINMM.dll", "PlaySoundA", &[image, 0, 6]),
            Some(1)
        );
        assert!(win32.winmm.recorded_samples() > 0);
    }
}
