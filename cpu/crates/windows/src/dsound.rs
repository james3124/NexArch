//! DirectSound COM surface (`dsound.dll`).
//!
//! SDL probes DirectSound before falling back to winmm, so the Ren'Py mixer
//! reaches this module whenever `DSOUND.DLL` loads. The implementation is a
//! guest COM surface in the style of [`crate::d3d11`]: objects are guest
//! pointers to guest vtables whose slots are registered native export thunks,
//! one vtable per interface kind and guest pointer width (4 bytes on x86,
//! 8 on x64).
//!
//! Playback is mixed into the same host PCM ring as `winmm`
//! ([`nexarch_audio::RingSink`]): `IDirectSoundBuffer::Lock` hands out guest
//! memory for the guest to fill, `Unlock` records the written span, and
//! `Play`/`Unlock` decode the span through the buffer's `WAVEFORMATEX` and feed
//! it to the mixer. Formats the mixer cannot decode are rejected at
//! `CreateSoundBuffer` with `DSERR_BADFORMAT` instead of pretending to play.
//!
//! The cursor model is time-based: `Play` anchors the play cursor to the host
//! clock and `GetCurrentPosition` advances it by the buffer's byte rate, so
//! SDL's refill loop observes a moving write cursor. Actual sample delivery
//! is host-paced by the ring consumer, exactly like the `waveOut` backend.

use std::collections::BTreeMap;
use std::time::Instant;

use nexarch_common::{GuestMemory, Protect};

use crate::api::{NativeThunk, Win32};
use crate::winmm::{WaveFormat, read_wave_format};

/// DirectSound module name.
pub const DSOUND_MODULE: &str = "dsound.dll";

const DS_OK: u64 = 0;
const DSERR_CONTROLUNAVAIL: u64 = 0x8878_001E;
const DSERR_INVALIDPARAM: u64 = 0x8007_0057;
const DSERR_INVALIDCALL: u64 = 0x8878_0032;
const DSERR_OUTOFMEMORY: u64 = 0x8007_000E;
const DSERR_BADFORMAT: u64 = 0x8878_0064;
const DSERR_NODRIVER: u64 = 0x8878_0078;
const DSERR_ALREADYINITIALIZED: u64 = 0x8878_0082;
const DSERR_UNSUPPORTED: u64 = 0x8000_4001;
const DSERR_NOAGGREGATION: u64 = 0x8004_0110;

const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_INVALIDARG: u64 = 0x8007_0057;

/// `DSBCAPS_PRIMARYBUFFER`.
const DSBCAPS_PRIMARYBUFFER: u32 = 0x0000_0001;
/// `DSBCAPS_CTRLVOLUME`.
const DSBCAPS_CTRLVOLUME: u32 = 0x0000_0080;
/// `DSBCAPS_LOCSOFTWARE`.
const DSBCAPS_LOCSOFTWARE: u32 = 0x0000_0008;
/// `DSBCAPS_GETCURRENTPOSITION2`.
const DSBCAPS_GETCURRENTPOSITION2: u32 = 0x0001_0000;

/// `DSBLOCK_FROMWRITECURSOR`.
const DSBLOCK_FROMWRITECURSOR: u32 = 0x0000_0001;
/// `DSBLOCK_ENTIREBUFFER`.
const DSBLOCK_ENTIREBUFFER: u32 = 0x0000_0002;

/// `DSBPLAY_LOOPING`.
const DSBPLAY_LOOPING: u32 = 0x0000_0001;

/// `DSBSTATUS_PLAYING`.
pub const DSBSTATUS_PLAYING: u32 = 0x0000_0001;
/// `DSBSTATUS_BUFFERLOST`.
pub const DSBSTATUS_BUFFERLOST: u32 = 0x0000_0002;
/// `DSBSTATUS_LOOPING`.
pub const DSBSTATUS_LOOPING: u32 = 0x0000_0004;

/// `DSBVOLUME_MAX` (full volume, in hundredths of a decibel).
const DSBVOLUME_MAX: i32 = 0;
/// `DSBVOLUME_MIN` (silence).
const DSBVOLUME_MIN: i32 = -10_000;

/// `DSCAPS_PRIMARYMONO`.
const DSCAPS_PRIMARYMONO: u32 = 0x0000_0001;
/// `DSCAPS_PRIMARYSTEREO`.
const DSCAPS_PRIMARYSTEREO: u32 = 0x0000_0002;
/// `DSCAPS_PRIMARY16BIT`.
const DSCAPS_PRIMARY16BIT: u32 = 0x0000_0008;
/// `DSCAPS_SECONDARYMONO`.
const DSCAPS_SECONDARYMONO: u32 = 0x0000_0010;
/// `DSCAPS_SECONDARYSTEREO`.
const DSCAPS_SECONDARYSTEREO: u32 = 0x0000_0020;
/// `DSCAPS_SECONDARY16BIT`.
const DSCAPS_SECONDARY16BIT: u32 = 0x0000_0080;
/// `DSCAPS_CONTINUOUSRATE`.
const DSCAPS_CONTINUOUSRATE: u32 = 0x0000_1000;

/// Size of `DSCAPS` in bytes.
const DSCAPS_SIZE: usize = 96;
/// Size of `DSBCAPS` in bytes.
const DSBCAPS_SIZE: usize = 20;

/// Upper bound on one sound-buffer allocation.
const MAX_BUFFER_BYTES: u32 = 64 * 1024 * 1024;

/// `IID_IUnknown`.
const IID_IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
/// `IID_IDirectSound` ({47d4d946-62e8-11cf-93bc-444553540000}).
const IID_DIRECTSOUND: [u8; 16] = [
    0x46, 0xD9, 0xD4, 0x47, 0xE8, 0x62, 0xCF, 0x11, 0x93, 0xBC, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `IID_IDirectSound8` ({c50a7e93-f395-4834-9ef6-7fa51f505d08}).
const IID_DIRECTSOUND8: [u8; 16] = [
    0x93, 0x7E, 0x0A, 0xC5, 0x95, 0xF3, 0x34, 0x48, 0x9E, 0xF6, 0x7F, 0xA5, 0x1F, 0x50, 0x5D, 0x08,
];
/// `IID_IDirectSoundBuffer` ({279afa83-4981-11ce-a521-0020af0be560}).
const IID_DIRECTSOUNDBUFFER: [u8; 16] = [
    0x83, 0xFA, 0x9A, 0x27, 0x81, 0x49, 0xCE, 0x11, 0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60,
];
/// `IID_IDirectSoundBuffer8` ({6825a449-7524-4d82-920e-50b36df18f75}).
const IID_DIRECTSOUNDBUFFER8: [u8; 16] = [
    0x49, 0xA4, 0x25, 0x68, 0x24, 0x75, 0x82, 0x4D, 0x92, 0x0E, 0x50, 0xB3, 0x6D, 0xF1, 0x8F, 0x75,
];

/// Interface kind of a DirectSound COM object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DsKind {
    /// `IDirectSound` / `IDirectSound8`.
    DirectSound,
    /// `IDirectSoundBuffer` / `IDirectSoundBuffer8`.
    SoundBuffer,
}

/// One sound buffer's playback state.
struct SoundBuffer {
    /// Guest address of the sample data (0 for the primary buffer).
    data: u64,
    /// Size of the sample data in bytes.
    bytes: u32,
    /// `DSBCAPS` flags supplied at creation.
    flags: u32,
    /// Decoded stream format, when the buffer has one.
    format: Option<WaveFormat>,
    /// Raw `WAVEFORMATEX` bytes for `GetFormat`.
    format_bytes: Vec<u8>,
    /// Volume in hundredths of a decibel (`0` full, `-10000` silent).
    volume: i32,
    /// Pan in hundredths of a decibel (`-10000` left .. `10000` right).
    pan: i32,
    /// Playback frequency in Hz (`0` follows the format).
    frequency: u32,
    playing: bool,
    looping: bool,
    /// Play cursor in bytes.
    cursor: u32,
    /// Write cursor in bytes.
    write_cursor: u32,
    /// Clock anchor for cursor advancement.
    started: Option<Instant>,
    start_cursor: u32,
    /// Written spans not yet handed to the mixer: `(offset, len)`.
    dirty: Vec<(u32, u32)>,
    /// Mixer feeding the shared host ring at this buffer's rate.
    out: Option<nexarch_audio::WaveOut>,
}

impl SoundBuffer {
    fn empty() -> Self {
        Self {
            data: 0,
            bytes: 0,
            flags: 0,
            format: None,
            format_bytes: Vec::new(),
            volume: 0,
            pan: 0,
            frequency: 0,
            playing: false,
            looping: false,
            cursor: 0,
            write_cursor: 0,
            started: None,
            start_cursor: 0,
            dirty: Vec::new(),
            out: None,
        }
    }

    /// Bytes per second this buffer plays at, from the format.
    fn byte_rate(&self) -> u64 {
        self.format
            .map_or(0, |format| u64::from(format.avg_bytes_per_sec))
            .max(1)
    }

    /// Advance the play cursor to the current host-clock position.
    fn advance(&mut self) {
        if !self.playing {
            return;
        }
        let total = u64::from(self.bytes);
        if total == 0 {
            self.playing = false;
            return;
        }
        let Some(started) = self.started else {
            return;
        };
        let played = (started.elapsed().as_micros() as u64).saturating_mul(self.byte_rate())
            / 1_000_000;
        let position = u64::from(self.start_cursor) + played;
        if self.looping {
            self.cursor = (position % total) as u32;
            self.write_cursor = ((position + total / 4) % total) as u32;
        } else if position >= total {
            self.cursor = self.bytes;
            self.write_cursor = self.bytes;
            self.playing = false;
        } else {
            self.cursor = position as u32;
            self.write_cursor = ((position + total / 4) % total) as u32;
        }
    }
}

/// Everything known about one guest COM object.
struct DsObject {
    kind: DsKind,
    refs: u32,
    buffer: Option<SoundBuffer>,
}

/// DirectSound COM object table and guest vtable addresses.
pub struct Dsound {
    objects: BTreeMap<u64, DsObject>,
    /// Guest vtable arrays by (kind, guest pointer size in bytes).
    vtables: BTreeMap<(DsKind, u8), u64>,
    cooperative_level: u32,
    speaker_config: u32,
    /// Last format set on the primary buffer.
    primary_format: Option<WaveFormat>,
}

impl std::fmt::Debug for Dsound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dsound")
            .field("objects", &self.objects.len())
            .field("cooperative_level", &self.cooperative_level)
            .field("speaker_config", &self.speaker_config)
            .finish_non_exhaustive()
    }
}

impl Default for Dsound {
    fn default() -> Self {
        Self::new()
    }
}

impl Dsound {
    /// Create empty DirectSound state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            vtables: BTreeMap::new(),
            cooperative_level: 1, // DSSCL_NORMAL
            speaker_config: 0,    // DSSPEAKER_STEREO
            primary_format: None,
        }
    }

    /// Number of live COM objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Guest vtable address of an object (read from guest memory).
    #[must_use]
    pub fn vtable_of(&self, win32: &Win32, object: u64) -> u64 {
        read_ptr(win32, object)
    }

    /// Byte size of a sound buffer, when the object is one.
    #[must_use]
    pub fn buffer_bytes(&self, object: u64) -> Option<u32> {
        self.objects
            .get(&object)
            .and_then(|o| o.buffer.as_ref())
            .map(|b| b.bytes)
    }
}

// ----- guest pointer helpers ----------------------------------------------

fn ptr_size(win32: &Win32) -> u32 {
    u32::from(win32.arch().bytes())
}

fn read_ptr(win32: &Win32, at: u64) -> u64 {
    if ptr_size(win32) == 8 {
        win32.memory.read_u64(at).unwrap_or(0)
    } else {
        u64::from(win32.memory.read_u32(at).unwrap_or(0))
    }
}

#[allow(clippy::cast_possible_truncation)]
fn write_ptr(win32: &mut Win32, at: u64, value: u64) {
    if at == 0 {
        return;
    }
    if ptr_size(win32) == 8 {
        let _ = win32.memory.write_u64(at, value);
    } else {
        let _ = win32.memory.write_u32(at, value as u32);
    }
}

fn read_u32(win32: &Win32, at: u64) -> u32 {
    win32.memory.read_u32(at).unwrap_or(0)
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn kind_of(win32: &Win32, this: u64) -> Option<DsKind> {
    win32.dsound.objects.get(&this).map(|o| o.kind)
}

// ----- object creation ----------------------------------------------------

fn create_object(win32: &mut Win32, kind: DsKind) -> u64 {
    let vtable = vtable_for(win32, kind);
    if vtable == 0 {
        return 0;
    }
    let object = win32
        .memory
        .allocate(0x20, Protect::ReadWrite)
        .unwrap_or(0);
    if object == 0 {
        return 0;
    }
    write_ptr(win32, object, vtable);
    win32.dsound.objects.insert(
        object,
        DsObject {
            kind,
            refs: 1,
            buffer: None,
        },
    );
    object
}

/// WaveOut mixer feeding the shared host ring for `format`, honouring an
/// explicit frequency override.
fn mixer_for(win32: &Win32, format: WaveFormat, frequency: u32) -> Option<nexarch_audio::WaveOut> {
    let rate = if frequency > 0 { frequency } else { format.rate };
    let channels = format.channels.clamp(1, 2) as u8;
    nexarch_audio::WaveOut::open(win32.winmm.audio_sink(), rate.max(1), channels).ok()
}

/// Read a guest `WAVEFORMATEX` plus its raw bytes (for `GetFormat`).
fn read_format(win32: &Win32, pointer: u64) -> Option<(WaveFormat, Vec<u8>)> {
    if pointer == 0 {
        return None;
    }
    let format = read_wave_format(&win32.memory, win32.arch(), pointer)?;
    let mut head = [0u8; 18];
    win32.memory.read(pointer, &mut head).ok()?;
    let extra = usize::from(u16::from_le_bytes([head[16], head[17]])).min(64);
    let mut bytes = vec![0u8; 18 + extra];
    win32.memory.read(pointer, &mut bytes).ok()?;
    Some((format, bytes))
}

/// Linear gain for a DirectSound hundredths-of-a-decibel volume value.
fn volume_gain(volume: i32) -> f32 {
    10f32.powf(volume.clamp(DSBVOLUME_MIN, DSBVOLUME_MAX) as f32 / 2000.0)
}

/// Win32 volume word (left low, right high) combining volume and pan.
fn volume_word(volume: i32, pan: i32, channels: u16) -> u32 {
    let base = volume_gain(volume);
    let pan = pan.clamp(-10_000, 10_000);
    let left = base * 10f32.powf(-(pan.max(0) as f32) / 2000.0);
    let right = base * 10f32.powf(-(-pan.min(0) as f32) / 2000.0);
    let (left, right) = if channels <= 1 {
        let mean = (left + right) / 2.0;
        (mean, mean)
    } else {
        (left, right)
    };
    let left = (left.clamp(0.0, 1.0) * 65_535.0) as u32;
    let right = (right.clamp(0.0, 1.0) * 65_535.0) as u32;
    left | (right << 16)
}

/// Decode and mix every dirty span of a buffer into its host ring.
fn mix_dirty(win32: &mut Win32, this: u64) {
    let Some((format, volume, pan, data, spans)) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
        .map(|buffer| {
            (
                buffer.format,
                buffer.volume,
                buffer.pan,
                buffer.data,
                std::mem::take(&mut buffer.dirty),
            )
        })
    else {
        return;
    };
    if spans.is_empty() {
        return;
    }
    let Some(format) = format else {
        return;
    };
    let gain = volume_word(volume, pan, format.channels);
    for (offset, len) in spans {
        if data == 0 || len == 0 {
            continue;
        }
        let mut raw = vec![0u8; len as usize];
        if win32
            .memory
            .read(data + u64::from(offset), &mut raw)
            .is_err()
        {
            continue;
        }
        let pcm = format.decode(&raw, gain);
        if let Some(out) = win32
            .dsound
            .objects
            .get_mut(&this)
            .and_then(|object| object.buffer.as_mut())
            .and_then(|buffer| buffer.out.as_mut())
        {
            let _ = out.write(&pcm);
            let _ = out.flush();
        }
    }
}

// ----- IDirectSound -------------------------------------------------------

fn direct_sound_create(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    let outer = arg(args, 2);
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    if outer != 0 {
        write_ptr(win32, out, 0);
        return DSERR_NOAGGREGATION;
    }
    let object = create_object(win32, DsKind::DirectSound);
    if object == 0 {
        write_ptr(win32, out, 0);
        return DSERR_OUTOFMEMORY;
    }
    write_ptr(win32, out, object);
    DS_OK
}

fn direct_sound_capture_create(win32: &mut Win32, args: &[u64]) -> u64 {
    // No capture hardware is modelled; report the honest no-driver error.
    let out = arg(args, 1);
    if out != 0 {
        write_ptr(win32, out, 0);
    }
    DSERR_NODRIVER
}

fn ds_create_sound_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    let outer = arg(args, 3);
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    if desc == 0 || out == 0 {
        return DSERR_INVALIDPARAM;
    }
    if outer != 0 {
        return DSERR_NOAGGREGATION;
    }
    if read_u32(win32, desc) < 16 {
        return DSERR_INVALIDPARAM;
    }
    let flags = read_u32(win32, desc + 4);
    let bytes = read_u32(win32, desc + 8);
    let format_ptr = read_ptr(win32, desc + 16);
    let primary = flags & DSBCAPS_PRIMARYBUFFER != 0;

    if primary {
        // The primary buffer has no guest-visible memory of its own; it only
        // carries the device format changed through SetFormat.
        let parsed = read_format(win32, format_ptr);
        let (format, format_bytes) = match parsed {
            Some((format, bytes)) => {
                if !format.is_supported() {
                    return DSERR_BADFORMAT;
                }
                (Some(format), bytes)
            }
            None => (None, Vec::new()),
        };
        let object = create_object(win32, DsKind::SoundBuffer);
        if object == 0 {
            return DSERR_OUTOFMEMORY;
        }
        if let Some(entry) = win32.dsound.objects.get_mut(&object) {
            entry.buffer = Some(SoundBuffer {
                flags: flags | DSBCAPS_LOCSOFTWARE | DSBCAPS_GETCURRENTPOSITION2,
                format,
                format_bytes,
                ..SoundBuffer::empty()
            });
        }
        write_ptr(win32, out, object);
        return DS_OK;
    }

    if bytes == 0 {
        return DSERR_INVALIDPARAM;
    }
    if bytes > MAX_BUFFER_BYTES {
        return DSERR_OUTOFMEMORY;
    }
    let Some((format, format_bytes)) = read_format(win32, format_ptr) else {
        return DSERR_INVALIDPARAM;
    };
    if !format.is_supported() {
        return DSERR_BADFORMAT;
    }
    let data = win32
        .memory
        .allocate(u64::from(bytes), Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return DSERR_OUTOFMEMORY;
    }
    let object = create_object(win32, DsKind::SoundBuffer);
    if object == 0 {
        let _ = win32.memory.free(data);
        return DSERR_OUTOFMEMORY;
    }
    let mixer = mixer_for(win32, format, 0);
    if let Some(entry) = win32.dsound.objects.get_mut(&object) {
        entry.buffer = Some(SoundBuffer {
            data,
            bytes,
            flags: flags | DSBCAPS_LOCSOFTWARE,
            format: Some(format),
            format_bytes,
            out: mixer,
            ..SoundBuffer::empty()
        });
    }
    write_ptr(win32, out, object);
    DS_OK
}

fn ds_get_caps(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let caps = arg(args, 1);
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    if caps == 0 {
        return DSERR_INVALIDPARAM;
    }
    let size = read_u32(win32, caps);
    if size < 4 {
        return DSERR_INVALIDPARAM;
    }
    let mut raw = [0u8; DSCAPS_SIZE];
    raw[0..4].copy_from_slice(&size.to_le_bytes());
    let flags = DSCAPS_PRIMARYMONO
        | DSCAPS_PRIMARYSTEREO
        | DSCAPS_PRIMARY16BIT
        | DSCAPS_SECONDARYMONO
        | DSCAPS_SECONDARYSTEREO
        | DSCAPS_SECONDARY16BIT
        | DSCAPS_CONTINUOUSRATE;
    raw[4..8].copy_from_slice(&flags.to_le_bytes());
    raw[8..12].copy_from_slice(&8_000u32.to_le_bytes());
    raw[12..16].copy_from_slice(&48_000u32.to_le_bytes());
    raw[16..20].copy_from_slice(&1u32.to_le_bytes());
    // Eight emulated mixing buffers (max and free for all/static/streaming)
    // and no 3D buffers.
    for field in 5..11 {
        raw[field * 4..field * 4 + 4].copy_from_slice(&8u32.to_le_bytes());
    }
    for field in 11..17 {
        raw[field * 4..field * 4 + 4].copy_from_slice(&0u32.to_le_bytes());
    }
    let written = (size as usize).min(DSCAPS_SIZE);
    let _ = win32.memory.write(caps, &raw[..written]);
    DS_OK
}

fn ds_duplicate_sound_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let original = arg(args, 1);
    let out = arg(args, 2);
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    let Some((data, bytes, flags, format, format_bytes, volume, pan, frequency)) = win32
        .dsound
        .objects
        .get(&original)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| {
            (
                buffer.data,
                buffer.bytes,
                buffer.flags,
                buffer.format,
                buffer.format_bytes.clone(),
                buffer.volume,
                buffer.pan,
                buffer.frequency,
            )
        })
    else {
        write_ptr(win32, out, 0);
        return DSERR_INVALIDPARAM;
    };
    let copy = if data != 0 && bytes != 0 {
        let copy = win32
            .memory
            .allocate(u64::from(bytes), Protect::ReadWrite)
            .unwrap_or(0);
        if copy == 0 {
            return DSERR_OUTOFMEMORY;
        }
        let mut raw = vec![0u8; bytes as usize];
        if win32.memory.read(data, &mut raw).is_ok() {
            let _ = win32.memory.write(copy, &raw);
        }
        copy
    } else {
        0
    };
    let object = create_object(win32, DsKind::SoundBuffer);
    if object == 0 {
        if copy != 0 {
            let _ = win32.memory.free(copy);
        }
        return DSERR_OUTOFMEMORY;
    }
    let mixer = format.and_then(|format| mixer_for(win32, format, frequency));
    if let Some(entry) = win32.dsound.objects.get_mut(&object) {
        entry.buffer = Some(SoundBuffer {
            data: copy,
            bytes,
            flags,
            format,
            format_bytes,
            volume,
            pan,
            frequency,
            out: mixer,
            ..SoundBuffer::empty()
        });
    }
    write_ptr(win32, out, object);
    DS_OK
}

fn ds_set_cooperative_level(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let level = arg(args, 2) as u32;
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    if !(1..=4).contains(&level) {
        return DSERR_INVALIDPARAM;
    }
    win32.dsound.cooperative_level = level;
    DS_OK
}

fn ds_compact(win32: &mut Win32, args: &[u64]) -> u64 {
    if kind_of(win32, arg(args, 0)) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    DS_OK
}

fn ds_get_speaker_config(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    let config = win32.dsound.speaker_config;
    let _ = win32.memory.write_u32(out, config);
    DS_OK
}

fn ds_set_speaker_config(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    win32.dsound.speaker_config = arg(args, 1) as u32;
    DS_OK
}

fn ds_initialize(win32: &mut Win32, args: &[u64]) -> u64 {
    match kind_of(win32, arg(args, 0)) {
        Some(_) => DSERR_ALREADYINITIALIZED,
        None => DSERR_INVALIDCALL,
    }
}

fn ds_verify_certification(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if kind_of(win32, this) != Some(DsKind::DirectSound) {
        return DSERR_INVALIDCALL;
    }
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    // CERTIFIED_TRUE.
    let _ = win32.memory.write_u32(out, 1);
    DS_OK
}

// ----- IDirectSoundBuffer ------------------------------------------------

fn ds_buffer_get_caps(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let caps = arg(args, 1);
    let Some((bytes, flags)) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| (buffer.bytes, buffer.flags))
    else {
        return DSERR_INVALIDCALL;
    };
    if caps == 0 {
        return DSERR_INVALIDPARAM;
    }
    let size = read_u32(win32, caps);
    if size < 4 {
        return DSERR_INVALIDPARAM;
    }
    if size >= 8 {
        let _ = win32.memory.write_u32(caps + 4, flags);
    }
    if size >= 12 {
        let _ = win32.memory.write_u32(caps + 8, bytes);
    }
    if size >= 16 {
        let _ = win32.memory.write_u32(caps + 12, 0);
    }
    if size >= 20 {
        let _ = win32.memory.write_u32(caps + 16, 0);
    }
    DS_OK
}

fn ds_buffer_get_current_position(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let play = arg(args, 1);
    let write = arg(args, 2);
    let Some((cursor, write_cursor)) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
        .map(|buffer| {
            buffer.advance();
            (buffer.cursor, buffer.write_cursor)
        })
    else {
        return DSERR_INVALIDCALL;
    };
    if play != 0 {
        let _ = win32.memory.write_u32(play, cursor);
    }
    if write != 0 {
        let _ = win32.memory.write_u32(write, write_cursor);
    }
    DS_OK
}

fn ds_buffer_get_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let format = arg(args, 1);
    let allocated = arg(args, 2) as u32;
    let written = arg(args, 3);
    let Some(bytes) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| buffer.format_bytes.clone())
    else {
        return DSERR_INVALIDCALL;
    };
    if bytes.is_empty() {
        return DSERR_INVALIDPARAM;
    }
    if format != 0 && allocated != 0 {
        let count = (allocated as usize).min(bytes.len());
        let _ = win32.memory.write(format, &bytes[..count]);
    }
    if written != 0 {
        let _ = win32.memory.write_u32(written, bytes.len() as u32);
    }
    DS_OK
}

fn ds_buffer_get_volume(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    let Some(volume) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| buffer.volume)
    else {
        return DSERR_INVALIDCALL;
    };
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    let _ = win32.memory.write_u32(out, volume as u32);
    DS_OK
}

fn ds_buffer_get_pan(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    let Some(pan) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| buffer.pan)
    else {
        return DSERR_INVALIDCALL;
    };
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    let _ = win32.memory.write_u32(out, pan as u32);
    DS_OK
}

fn ds_buffer_get_frequency(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    let Some(frequency) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| {
            if buffer.frequency > 0 {
                buffer.frequency
            } else {
                buffer.format.map_or(0, |format| format.rate)
            }
        })
    else {
        return DSERR_INVALIDCALL;
    };
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    let _ = win32.memory.write_u32(out, frequency);
    DS_OK
}

fn ds_buffer_get_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    let Some(status) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
        .map(|buffer| {
            buffer.advance();
            let mut status = 0u32;
            if buffer.playing {
                status |= DSBSTATUS_PLAYING;
            }
            if buffer.looping {
                status |= DSBSTATUS_LOOPING;
            }
            status
        })
    else {
        return DSERR_INVALIDCALL;
    };
    if out == 0 {
        return DSERR_INVALIDPARAM;
    }
    let _ = win32.memory.write_u32(out, status);
    DS_OK
}

fn ds_buffer_lock(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let offset = arg(args, 1) as u32;
    let count = arg(args, 2) as u32;
    let ptr1 = arg(args, 3);
    let bytes1 = arg(args, 4);
    let ptr2 = arg(args, 5);
    let bytes2 = arg(args, 6);
    let flags = arg(args, 7) as u32;
    let Some((data, total, write_cursor)) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| (buffer.data, buffer.bytes, buffer.write_cursor))
    else {
        return DSERR_INVALIDCALL;
    };
    if data == 0 || total == 0 {
        // The primary buffer has no guest-visible sample memory.
        return DSERR_INVALIDCALL;
    }
    if ptr1 == 0 || bytes1 == 0 {
        return DSERR_INVALIDPARAM;
    }
    if count == 0 && flags & DSBLOCK_ENTIREBUFFER == 0 {
        return DSERR_INVALIDPARAM;
    }
    let start = if flags & DSBLOCK_FROMWRITECURSOR != 0 {
        write_cursor.min(total - 1)
    } else {
        offset
    };
    if start >= total {
        return DSERR_INVALIDPARAM;
    }
    let length = if flags & DSBLOCK_ENTIREBUFFER != 0 {
        total
    } else {
        count.min(total)
    };
    let first = (total - start).min(length);
    let second = length - first;
    write_ptr(win32, ptr1, data + u64::from(start));
    let _ = win32.memory.write_u32(bytes1, first);
    if ptr2 != 0 {
        if second > 0 {
            write_ptr(win32, ptr2, data);
            let _ = win32.memory.write_u32(bytes2, second);
        } else {
            write_ptr(win32, ptr2, 0);
            let _ = win32.memory.write_u32(bytes2, 0);
        }
    }
    DS_OK
}

fn ds_buffer_play(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let flags = arg(args, 3) as u32;
    let Some((has_data, already)) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| (buffer.data != 0 && buffer.bytes != 0, buffer.playing))
    else {
        return DSERR_INVALIDCALL;
    };
    if !has_data {
        // Primary buffer playback has no samples to mix.
        return DS_OK;
    }
    if let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    {
        buffer.looping = flags & DSBPLAY_LOOPING != 0;
        if !already {
            buffer.playing = true;
            buffer.started = Some(Instant::now());
            buffer.start_cursor = buffer.cursor;
            if buffer.dirty.is_empty() && buffer.bytes > 0 {
                // Nothing new was written since the last mix: replaying
                // the buffer is what a looping sound does, so hand it
                // over again. Only on a fresh Play — re-Play on an
                // already-playing buffer used to re-mix the whole
                // buffer every call, stacking duplicate audio.
                buffer.dirty.push((0, buffer.bytes));
            }
        }
    }
    mix_dirty(win32, this);
    DS_OK
}

fn ds_buffer_set_current_position(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let position = arg(args, 1) as u32;
    let Some(bytes) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| buffer.bytes)
    else {
        return DSERR_INVALIDCALL;
    };
    if bytes != 0 && position > bytes {
        return DSERR_INVALIDPARAM;
    }
    if let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    {
        buffer.cursor = position;
        buffer.write_cursor = position;
        buffer.start_cursor = position;
        buffer.started = if buffer.playing {
            Some(Instant::now())
        } else {
            None
        };
    }
    DS_OK
}

fn ds_buffer_set_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let pointer = arg(args, 1);
    let Some((has_data, bytes)) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| (buffer.data != 0, buffer.bytes))
    else {
        return DSERR_INVALIDCALL;
    };
    if has_data && bytes != 0 {
        // Only the primary buffer supports SetFormat.
        return DSERR_INVALIDCALL;
    }
    let Some((format, format_bytes)) = read_format(win32, pointer) else {
        return DSERR_INVALIDPARAM;
    };
    if !format.is_supported() {
        return DSERR_BADFORMAT;
    }
    if let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    {
        buffer.format = Some(format);
        buffer.format_bytes = format_bytes;
    }
    win32.dsound.primary_format = Some(format);
    DS_OK
}

fn ds_buffer_set_volume(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let volume = (arg(args, 1) as u32) as i32;
    if !(DSBVOLUME_MIN..=DSBVOLUME_MAX).contains(&volume) {
        return DSERR_INVALIDPARAM;
    }
    let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    else {
        return DSERR_INVALIDCALL;
    };
    buffer.volume = volume;
    DS_OK
}

fn ds_buffer_set_pan(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let pan = (arg(args, 1) as u32) as i32;
    if !(-10_000..=10_000).contains(&pan) {
        return DSERR_INVALIDPARAM;
    }
    let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    else {
        return DSERR_INVALIDCALL;
    };
    buffer.pan = pan;
    DS_OK
}

fn ds_buffer_set_frequency(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let frequency = arg(args, 1) as u32;
    // DSBFREQUENCY_ORIGINAL (0) restores the format rate; otherwise the
    // documented range is DSBFREQUENCY_MIN..=DSBFREQUENCY_MAX.
    if frequency != 0 && !(100..=200_000).contains(&frequency) {
        return DSERR_INVALIDPARAM;
    }
    let Some(format) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .and_then(|buffer| buffer.format)
    else {
        return DSERR_INVALIDCALL;
    };
    let mixer = mixer_for(win32, format, frequency);
    if let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    {
        buffer.frequency = frequency;
        buffer.out = mixer;
    }
    DS_OK
}

fn ds_buffer_stop(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    else {
        return DSERR_INVALIDCALL;
    };
    buffer.playing = false;
    buffer.started = None;
    DS_OK
}

fn ds_buffer_unlock(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let ptr1 = arg(args, 1);
    let len1 = arg(args, 2) as u32;
    let ptr2 = arg(args, 3);
    let len2 = arg(args, 4) as u32;
    let Some((data, total, playing)) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| (buffer.data, buffer.bytes, buffer.playing))
    else {
        return DSERR_INVALIDCALL;
    };
    if data == 0 || total == 0 {
        return DSERR_INVALIDCALL;
    }
    if ptr1 == 0 {
        return DSERR_INVALIDPARAM;
    }
    let mut spans = Vec::new();
    for (pointer, length) in [(ptr1, len1), (ptr2, len2)] {
        if pointer == 0 || length == 0 {
            continue;
        }
        if pointer < data || pointer >= data + u64::from(total) {
            return DSERR_INVALIDPARAM;
        }
        let offset = (pointer - data) as u32;
        let length = length.min(total - offset);
        spans.push((offset, length));
    }
    if let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    {
        buffer.dirty.extend(spans);
    }
    if playing {
        mix_dirty(win32, this);
    }
    DS_OK
}

/// `IDirectSoundBuffer::Pause` — freeze the play cursor and stop
/// advancing (distinct from `Stop`, which leaves the cursor where
/// the next `Play` resumes from `start_cursor`).
fn ds_buffer_pause(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    else {
        return DSERR_INVALIDCALL;
    };
    buffer.advance();
    buffer.playing = false;
    buffer.started = None;
    DS_OK
}

/// `IDirectSoundBuffer::SetWritePosition(dwWriteCursor)`.
fn ds_buffer_set_write_position(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let position = arg(args, 1) as u32;
    let Some(bytes) = win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
        .map(|buffer| buffer.bytes)
    else {
        return DSERR_INVALIDCALL;
    };
    if bytes != 0 && position > bytes {
        return DSERR_INVALIDPARAM;
    }
    if let Some(buffer) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
    {
        buffer.write_cursor = position;
    }
    DS_OK
}

/// `IDirectSoundBuffer::GetWritePosition(pdwPlayCursor, pdwWriteCursor)`.
fn ds_buffer_get_write_position(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let play_out = arg(args, 1);
    let write_out = arg(args, 2);
    let Some((cursor, write_cursor)) = win32
        .dsound
        .objects
        .get_mut(&this)
        .and_then(|object| object.buffer.as_mut())
        .map(|buffer| {
            buffer.advance();
            (buffer.cursor, buffer.write_cursor)
        })
    else {
        return DSERR_INVALIDCALL;
    };
    if play_out != 0 {
        let _ = win32.memory.write_u32(play_out, cursor);
    }
    if write_out != 0 {
        let _ = win32.memory.write_u32(write_out, write_cursor);
    }
    DS_OK
}

fn ds_buffer_restore(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    match win32
        .dsound
        .objects
        .get(&this)
        .and_then(|object| object.buffer.as_ref())
    {
        // Guest memory is never lost in this implementation.
        Some(_) => DS_OK,
        None => DSERR_INVALIDCALL,
    }
}

fn ds_buffer_set_fx(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32
        .dsound
        .objects
        .get(&arg(args, 0))
        .and_then(|object| object.buffer.as_ref())
        .is_none()
    {
        return DSERR_INVALIDCALL;
    }
    // No effect pipeline is modelled; the buffer has no CTRLFX support.
    DSERR_CONTROLUNAVAIL
}

fn ds_buffer_acquire_resources(_win32: &mut Win32, _args: &[u64]) -> u64 {
    // These buffers never hold hardware resources, so there is nothing to
    // acquire; DirectSound reports the call as invalid in that case.
    DSERR_INVALIDCALL
}

fn ds_buffer_get_object_in_path(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 4);
    if out != 0 {
        write_ptr(win32, out, 0);
    }
    DSERR_UNSUPPORTED
}

// ----- shared COM thunks --------------------------------------------------

fn com_query_interface(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let iid = arg(args, 1);
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let Some(kind) = kind_of(win32, this) else {
        write_ptr(win32, out, 0);
        return E_INVALIDARG;
    };
    let mut id = [0u8; 16];
    if iid == 0 || win32.memory.read(iid, &mut id).is_err() {
        write_ptr(win32, out, 0);
        return E_NOINTERFACE;
    }
    let matches = id == IID_IUNKNOWN
        || (kind == DsKind::DirectSound && (id == IID_DIRECTSOUND || id == IID_DIRECTSOUND8))
        || (kind == DsKind::SoundBuffer
            && (id == IID_DIRECTSOUNDBUFFER || id == IID_DIRECTSOUNDBUFFER8));
    if !matches {
        write_ptr(win32, out, 0);
        return E_NOINTERFACE;
    }
    if let Some(object) = win32.dsound.objects.get_mut(&this) {
        object.refs = object.refs.saturating_add(1);
    }
    write_ptr(win32, out, this);
    DS_OK
}

fn com_add_ref(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    match win32.dsound.objects.get_mut(&this) {
        Some(object) => {
            object.refs = object.refs.saturating_add(1);
            u64::from(object.refs)
        }
        None => 0,
    }
}

fn com_release(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let mut remove = false;
    let refs = match win32.dsound.objects.get_mut(&this) {
        Some(object) => {
            object.refs = object.refs.saturating_sub(1);
            if object.refs == 0 {
                remove = true;
            }
            object.refs
        }
        None => 0,
    };
    if remove {
        if let Some(object) = win32.dsound.objects.remove(&this) {
            if let Some(buffer) = object.buffer {
                if buffer.data != 0 {
                    let _ = win32.memory.free(buffer.data);
                }
            }
        }
        // Free the 0x20 object shell too (HIGH-4).
        if this != 0 {
            let _ = win32.memory.free(this);
        }
    }
    u64::from(refs)
}

fn com_stub(_win32: &mut Win32, _args: &[u64]) -> u64 {
    DSERR_UNSUPPORTED
}

// ----- vtable construction ------------------------------------------------

/// One exported COM method: vtable slot, owning module, export name, thunk.
#[derive(Clone, Copy)]
struct Method {
    slot: usize,
    module: &'static str,
    name: &'static str,
    thunk: NativeThunk,
}

const fn method(slot: usize, module: &'static str, name: &'static str, thunk: NativeThunk) -> Method {
    Method {
        slot,
        module,
        name,
        thunk,
    }
}

const COMMON_UNKNOWN: &[Method] = &[
    method(0, DSOUND_MODULE, "IUnknown::QueryInterface", com_query_interface),
    method(1, DSOUND_MODULE, "IUnknown::AddRef", com_add_ref),
    method(2, DSOUND_MODULE, "IUnknown::Release", com_release),
];

const DIRECTSOUND_METHODS: &[Method] = &[
    method(3, DSOUND_MODULE, "IDirectSound::CreateSoundBuffer", ds_create_sound_buffer),
    method(4, DSOUND_MODULE, "IDirectSound::GetCaps", ds_get_caps),
    method(5, DSOUND_MODULE, "IDirectSound::DuplicateSoundBuffer", ds_duplicate_sound_buffer),
    method(6, DSOUND_MODULE, "IDirectSound::SetCooperativeLevel", ds_set_cooperative_level),
    method(7, DSOUND_MODULE, "IDirectSound::Compact", ds_compact),
    method(8, DSOUND_MODULE, "IDirectSound::GetSpeakerConfig", ds_get_speaker_config),
    method(9, DSOUND_MODULE, "IDirectSound::SetSpeakerConfig", ds_set_speaker_config),
    method(10, DSOUND_MODULE, "IDirectSound::Initialize", ds_initialize),
    method(11, DSOUND_MODULE, "IDirectSound8::VerifyCertification", ds_verify_certification),
];

// Header order (dsound.h), NOT alphabetical — the previous table was
// alphabetized, so nearly every real guest call (Lock at slot 5, Play
// at 8, CreateSoundBuffer-side buffer setup, ...) dispatched to the
// wrong thunk (windows-review HIGH-6). IDirectSoundBuffer slots:
//   3 GetCaps, 4 Initialize, 5 Lock, 6 Unlock, 7 Restore, 8 Play,
//   9 Stop, 10 Pause, 11 GetCurrentPosition, 12 GetStatus,
//   13 SetWritePosition, 14 GetWritePosition, 15 SetCurrentPosition,
//   16 GetFormat, 17 SetFormat, 18 GetVolume, 19 SetVolume,
//   20 GetPan, 21 SetPan, 22 GetFrequency, 23 SetFrequency,
// then IDirectSoundBuffer8 additions 24 SetFX, 25 AcquireResources,
// 26 GetObjectInPath.
const BUFFER_METHODS: &[Method] = &[
    method(3, DSOUND_MODULE, "IDirectSoundBuffer::GetCaps", ds_buffer_get_caps),
    method(4, DSOUND_MODULE, "IDirectSoundBuffer::Initialize", ds_initialize),
    method(5, DSOUND_MODULE, "IDirectSoundBuffer::Lock", ds_buffer_lock),
    method(6, DSOUND_MODULE, "IDirectSoundBuffer::Unlock", ds_buffer_unlock),
    method(7, DSOUND_MODULE, "IDirectSoundBuffer::Restore", ds_buffer_restore),
    method(8, DSOUND_MODULE, "IDirectSoundBuffer::Play", ds_buffer_play),
    method(9, DSOUND_MODULE, "IDirectSoundBuffer::Stop", ds_buffer_stop),
    method(10, DSOUND_MODULE, "IDirectSoundBuffer::Pause", ds_buffer_pause),
    method(11, DSOUND_MODULE, "IDirectSoundBuffer::GetCurrentPosition", ds_buffer_get_current_position),
    method(12, DSOUND_MODULE, "IDirectSoundBuffer::GetStatus", ds_buffer_get_status),
    method(13, DSOUND_MODULE, "IDirectSoundBuffer::SetWritePosition", ds_buffer_set_write_position),
    method(14, DSOUND_MODULE, "IDirectSoundBuffer::GetWritePosition", ds_buffer_get_write_position),
    method(15, DSOUND_MODULE, "IDirectSoundBuffer::SetCurrentPosition", ds_buffer_set_current_position),
    method(16, DSOUND_MODULE, "IDirectSoundBuffer::GetFormat", ds_buffer_get_format),
    method(17, DSOUND_MODULE, "IDirectSoundBuffer::SetFormat", ds_buffer_set_format),
    method(18, DSOUND_MODULE, "IDirectSoundBuffer::GetVolume", ds_buffer_get_volume),
    method(19, DSOUND_MODULE, "IDirectSoundBuffer::SetVolume", ds_buffer_set_volume),
    method(20, DSOUND_MODULE, "IDirectSoundBuffer::GetPan", ds_buffer_get_pan),
    method(21, DSOUND_MODULE, "IDirectSoundBuffer::SetPan", ds_buffer_set_pan),
    method(22, DSOUND_MODULE, "IDirectSoundBuffer::GetFrequency", ds_buffer_get_frequency),
    method(23, DSOUND_MODULE, "IDirectSoundBuffer::SetFrequency", ds_buffer_set_frequency),
    method(24, DSOUND_MODULE, "IDirectSoundBuffer8::SetFX", ds_buffer_set_fx),
    method(25, DSOUND_MODULE, "IDirectSoundBuffer8::AcquireResources", ds_buffer_acquire_resources),
    method(26, DSOUND_MODULE, "IDirectSoundBuffer8::GetObjectInPath", ds_buffer_get_object_in_path),
];

fn specific_methods(kind: DsKind) -> &'static [Method] {
    match kind {
        DsKind::DirectSound => DIRECTSOUND_METHODS,
        DsKind::SoundBuffer => BUFFER_METHODS,
    }
}

fn slot_count(kind: DsKind) -> usize {
    match kind {
        // IDirectSound8
        DsKind::DirectSound => 12,
        // IDirectSoundBuffer8: IUnknown(3) + 13 core + 8 format/volume
        // + 3 Buffer8 methods = 27 slots (0..=26).
        DsKind::SoundBuffer => 27,
    }
}

/// All methods of every interface, for one-time export registration.
fn all_methods() -> Vec<Method> {
    let mut methods = Vec::new();
    methods.extend_from_slice(COMMON_UNKNOWN);
    for kind in [DsKind::DirectSound, DsKind::SoundBuffer] {
        methods.extend_from_slice(specific_methods(kind));
    }
    methods
}

/// Every registered COM vtable thunk as `(address, module, name)`, so a
/// session can route guest calls through interface vtables.
#[must_use]
pub fn com_thunk_addresses(win32: &Win32) -> Vec<(u64, String, String)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for entry in all_methods() {
        if !seen.insert((entry.module, entry.name)) {
            continue;
        }
        if let Some(address) = win32.proc_address(entry.module, entry.name) {
            out.push((
                address,
                entry.module.to_owned(),
                entry.name.to_owned(),
            ));
        }
    }
    out
}

/// Build (or reuse) the guest vtable for an interface kind at the current
/// guest pointer width.
fn vtable_for(win32: &mut Win32, kind: DsKind) -> u64 {
    let stride = u64::from(win32.arch().bytes());
    let key = (kind, win32.arch().bytes());
    if let Some(&vtable) = win32.dsound.vtables.get(&key) {
        return vtable;
    }
    let slots = slot_count(kind);
    let memory = win32
        .memory
        .allocate(slots as u64 * stride, Protect::ReadWrite)
        .unwrap_or(0);
    if memory == 0 {
        return 0;
    }
    let stub = win32.proc_address(DSOUND_MODULE, "ComStub").unwrap_or(0);
    for slot in 0..slots {
        write_ptr(win32, memory + slot as u64 * stride, stub);
    }
    for entry in COMMON_UNKNOWN
        .iter()
        .chain(specific_methods(kind).iter())
    {
        if let Some(address) = win32.proc_address(entry.module, entry.name) {
            write_ptr(win32, memory + entry.slot as u64 * stride, address);
        }
    }
    win32.dsound.vtables.insert(key, memory);
    memory
}

/// x86 stdcall argument bytes (including `this`) for DirectSound exports and
/// COM methods. `name` is the normalized export name, possibly with an
/// `IInterface::` prefix.
#[must_use]
pub fn x86_stdcall_arg_bytes(name: &str) -> Option<u64> {
    let key = name
        .trim()
        .trim_start_matches('_')
        .split('@')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    let method = key.rsplit_once("::").map_or(key.as_str(), |(_, method)| method);
    let args: u64 = match method {
        "directsoundcreate" | "directsoundcreate8" | "directsoundcapturecreate"
        | "directsoundcapturecreate8" => 3,
        // IUnknown
        "queryinterface" => 3,
        "addref" | "release" => 1,
        // IDirectSound / IDirectSound8
        "createsoundbuffer" => 4,
        "getcaps" => 2,
        "duplicatesoundbuffer" => 3,
        "setcooperativelevel" => 3,
        "compact" => 1,
        "getspeakerconfig" | "setspeakerconfig" | "initialize" | "verifycertification" => 2,
        // IDirectSoundBuffer / IDirectSoundBuffer8
        "getcurrentposition" => 3,
        "getformat" => 4,
        "getvolume" | "getpan" | "getfrequency" | "getstatus" | "setcurrentposition"
        | "setformat" | "setvolume" | "setpan" | "setfrequency" => 2,
        "lock" => 8,
        "play" => 4,
        "stop" | "restore" => 1,
        "unlock" => 5,
        "setfx" | "acquireresources" => 4,
        "getobjectinpath" => 5,
        _ => return None,
    };
    Some(args * 4)
}

/// Register the `dsound.dll` native module exports and COM classes.
pub fn register_dsound_modules(win32: &mut Win32) {
    if win32.proc_address(DSOUND_MODULE, "DirectSoundCreate").is_some() {
        return;
    }
    let _ = win32.register_native_export(DSOUND_MODULE, "ComStub", com_stub);
    let mut seen = std::collections::BTreeSet::new();
    for entry in all_methods() {
        if seen.insert((entry.module, entry.name)) {
            let _ = win32.register_native_export(entry.module, entry.name, entry.thunk);
        }
    }
    let _ = win32.register_native_export(DSOUND_MODULE, "DirectSoundCreate", direct_sound_create);
    let _ =
        win32.register_native_export(DSOUND_MODULE, "DirectSoundCreate8", direct_sound_create);
    let _ = win32.register_native_export(
        DSOUND_MODULE,
        "DirectSoundCaptureCreate",
        direct_sound_capture_create,
    );
    let _ = win32.register_native_export(
        DSOUND_MODULE,
        "DirectSoundCaptureCreate8",
        direct_sound_capture_create,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::{GuestArch, Protect};

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32
    }

    fn create_device(win32: &mut Win32) -> u64 {
        let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(DSOUND_MODULE, "DirectSoundCreate", &[0, out, 0]),
            Some(DS_OK)
        );
        read_ptr(win32, out)
    }

    fn slot(win32: &Win32, object: u64, index: usize) -> u64 {
        let vtable = win32.dsound.vtable_of(win32, object);
        match win32.arch() {
            GuestArch::X64 => win32.memory.read_u64(vtable + index as u64 * 8).unwrap(),
            GuestArch::X86 => u64::from(win32.memory.read_u32(vtable + index as u64 * 4).unwrap()),
        }
    }

    fn write_format(win32: &mut Win32, address: u64, channels: u16, rate: u32, bits: u16) {
        let block = channels * (bits / 8);
        let mut raw = [0u8; 18];
        raw[0..2].copy_from_slice(&1u16.to_le_bytes());
        raw[2..4].copy_from_slice(&channels.to_le_bytes());
        raw[4..8].copy_from_slice(&rate.to_le_bytes());
        raw[8..12].copy_from_slice(&(rate * u32::from(block)).to_le_bytes());
        raw[12..14].copy_from_slice(&block.to_le_bytes());
        raw[14..16].copy_from_slice(&bits.to_le_bytes());
        win32.memory.write(address, &raw).unwrap();
    }

    fn write_buffer_desc(win32: &mut Win32, at: u64, flags: u32, bytes: u32, format: u64) {
        win32.memory.write_u32(at, 20).unwrap();
        win32.memory.write_u32(at + 4, flags).unwrap();
        win32.memory.write_u32(at + 8, bytes).unwrap();
        win32.memory.write_u32(at + 12, 0).unwrap();
        match win32.arch() {
            GuestArch::X64 => win32.memory.write_u64(at + 16, format).unwrap(),
            GuestArch::X86 => win32.memory.write_u32(at + 16, format as u32).unwrap(),
        }
    }

    fn create_buffer(win32: &mut Win32, device: u64, flags: u32, bytes: u32, format: u64) -> u64 {
        let desc = win32.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        write_buffer_desc(win32, desc, flags, bytes, format);
        let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot(win32, device, 3);
        assert_eq!(
            win32.call_address(create, &[device, desc, out, 0]),
            Some(DS_OK)
        );
        read_ptr(win32, out)
    }

    #[test]
    fn direct_sound_create_caps_and_query_interface() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let device = create_device(&mut win32);
            assert_ne!(device, 0);
            assert_eq!(win32.dsound.object_count(), 1);

            // QueryInterface for IDirectSound8 returns the same object.
            let qi = slot(&win32, device, 0);
            let iid = win32.memory.allocate(16, Protect::ReadWrite).unwrap();
            win32.memory.write(iid, &IID_DIRECTSOUND8).unwrap();
            let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
            assert_eq!(win32.call_address(qi, &[device, iid, out]), Some(DS_OK));
            assert_eq!(read_ptr(&win32, out), device);

            let scl = slot(&win32, device, 6);
            assert_eq!(win32.call_address(scl, &[device, 0, 2]), Some(DS_OK));
            assert_eq!(win32.dsound.cooperative_level, 2);
            assert_eq!(
                win32.call_address(scl, &[device, 0, 9]),
                Some(DSERR_INVALIDPARAM)
            );

            let caps = win32.memory.allocate(DSCAPS_SIZE as u64, Protect::ReadWrite).unwrap();
            win32.memory.write_u32(caps, DSCAPS_SIZE as u32).unwrap();
            let get_caps = slot(&win32, device, 4);
            assert_eq!(win32.call_address(get_caps, &[device, caps]), Some(DS_OK));
            assert_ne!(win32.memory.read_u32(caps + 4).unwrap(), 0);
            assert_eq!(win32.memory.read_u32(caps + 12).unwrap(), 48_000);
        }
    }

    #[test]
    fn buffer_lock_write_play_mixes_into_the_host_ring() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let device = create_device(&mut win32);
            let format = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
            write_format(&mut win32, format, 2, 44_100, 16);
            let buffer = create_buffer(&mut win32, device, DSBCAPS_CTRLVOLUME, 4096, format);
            assert_ne!(buffer, 0);
            assert_eq!(win32.dsound.buffer_bytes(buffer), Some(4096));

            // Prepare the output slots for Lock.
            let ptr1 = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
            let bytes1 = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
            let ptr2 = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
            let bytes2 = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
            let lock = slot(&win32, buffer, 5);
            assert_eq!(
                win32.call_address(
                    lock,
                    &[buffer, 0, 64, ptr1, bytes1, ptr2, bytes2, u64::from(DSBLOCK_ENTIREBUFFER)],
                ),
                Some(DS_OK)
            );
            let data = read_ptr(&win32, ptr1);
            assert_ne!(data, 0);
            assert_eq!(win32.memory.read_u32(bytes1).unwrap(), 4096);
            assert_eq!(win32.memory.read_u32(bytes2).unwrap(), 0);

            let mut raw = Vec::new();
            for index in 0..32i16 {
                let sample: i16 = if index % 2 == 0 { 8000 } else { -8000 };
                raw.extend_from_slice(&sample.to_le_bytes());
            }
            win32.memory.write(data, &raw).unwrap();
            let unlock = slot(&win32, buffer, 6);
            assert_eq!(
                win32.call_address(unlock, &[buffer, data, 64, 0, 0]),
                Some(DS_OK)
            );

            let play = slot(&win32, buffer, 8);
            assert_eq!(win32.call_address(play, &[buffer, 0, 0, 0]), Some(DS_OK));
            assert!(win32.winmm.recorded_samples() > 0);

            let status = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
            let get_status = slot(&win32, buffer, 12);
            assert_eq!(
                win32.call_address(get_status, &[buffer, status]),
                Some(DS_OK)
            );
            assert_ne!(win32.memory.read_u32(status).unwrap() & DSBSTATUS_PLAYING, 0);

            let stop = slot(&win32, buffer, 9);
            assert_eq!(win32.call_address(stop, &[buffer]), Some(DS_OK));
            assert_eq!(
                win32.call_address(get_status, &[buffer, status]),
                Some(DS_OK)
            );
            assert_eq!(win32.memory.read_u32(status).unwrap() & DSBSTATUS_PLAYING, 0);

            // Playing the same buffer again replays it into the ring.
            let before = win32.winmm.recorded_samples();
            assert_eq!(win32.call_address(play, &[buffer, 0, 0, 0]), Some(DS_OK));
            assert!(win32.winmm.recorded_samples() > before);
        }
    }

    #[test]
    fn buffer_lock_wraps_and_rejects_bad_offsets() {
        let mut win32 = setup(GuestArch::X64);
        let device = create_device(&mut win32);
        let format = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
        write_format(&mut win32, format, 1, 22_050, 8);
        let buffer = create_buffer(&mut win32, device, 0, 16, format);

        let ptr1 = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let bytes1 = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let ptr2 = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let bytes2 = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let lock = slot(&win32, buffer, 5);
        // 10 bytes from offset 12 wrap: 4 bytes at the end, 6 at the start.
        assert_eq!(
            win32.call_address(lock, &[buffer, 12, 10, ptr1, bytes1, ptr2, bytes2, 0]),
            Some(DS_OK)
        );
        assert_eq!(win32.memory.read_u32(bytes1).unwrap(), 4);
        assert_eq!(win32.memory.read_u32(bytes2).unwrap(), 6);
        let first = read_ptr(&win32, ptr1);
        let second = read_ptr(&win32, ptr2);
        assert_eq!(second, first - 12);
        // Offset beyond the buffer is rejected.
        assert_eq!(
            win32.call_address(lock, &[buffer, 16, 4, ptr1, bytes1, 0, 0, 0]),
            Some(DSERR_INVALIDPARAM)
        );
        // A zero-length lock without DSBLOCK_ENTIREBUFFER is invalid.
        assert_eq!(
            win32.call_address(lock, &[buffer, 0, 0, ptr1, bytes1, 0, 0, 0]),
            Some(DSERR_INVALIDPARAM)
        );

        // Volume, pan and frequency ranges are validated, not clamped.
        let set_volume = slot(&win32, buffer, 19);
        assert_eq!(
            win32.call_address(set_volume, &[buffer, 1]),
            Some(DSERR_INVALIDPARAM)
        );
        assert_eq!(
            win32.call_address(set_volume, &[buffer, (-10_001i64) as u64]),
            Some(DSERR_INVALIDPARAM)
        );
        assert_eq!(win32.call_address(set_volume, &[buffer, (-10_000i64) as u64]), Some(DS_OK));
        let set_pan = slot(&win32, buffer, 21);
        assert_eq!(
            win32.call_address(set_pan, &[buffer, 10_001]),
            Some(DSERR_INVALIDPARAM)
        );
        assert_eq!(win32.call_address(set_pan, &[buffer, 10_000]), Some(DS_OK));
        let set_frequency = slot(&win32, buffer, 23);
        assert_eq!(
            win32.call_address(set_frequency, &[buffer, 99]),
            Some(DSERR_INVALIDPARAM)
        );
        assert_eq!(
            win32.call_address(set_frequency, &[buffer, 0]),
            Some(DS_OK)
        );
        assert_eq!(
            win32.call_address(set_frequency, &[buffer, 48_000]),
            Some(DS_OK)
        );
    }

    #[test]
    fn create_buffer_reports_honest_errors() {
        let mut win32 = setup(GuestArch::X64);
        let device = create_device(&mut win32);
        let format = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
        write_format(&mut win32, format, 4, 44_100, 16);

        // Four channels is beyond the mixer.
        let desc = win32.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        write_buffer_desc(&mut win32, desc, 0, 1024, format);
        let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot(&win32, device, 3);
        assert_eq!(
            win32.call_address(create, &[device, desc, out, 0]),
            Some(DSERR_BADFORMAT)
        );

        // A missing format pointer is an invalid parameter.
        write_buffer_desc(&mut win32, desc, 0, 1024, 0);
        assert_eq!(
            win32.call_address(create, &[device, desc, out, 0]),
            Some(DSERR_INVALIDPARAM)
        );

        // Zero bytes for a secondary buffer is invalid too.
        write_buffer_desc(&mut win32, desc, 0, 0, format);
        write_format(&mut win32, format, 2, 44_100, 16);
        assert_eq!(
            win32.call_address(create, &[device, desc, out, 0]),
            Some(DSERR_INVALIDPARAM)
        );

        // Aggregation is not supported.
        assert_eq!(
            win32.call_address(create, &[device, desc, out, 0x1234]),
            Some(DSERR_NOAGGREGATION)
        );

        // Capture has no device.
        assert_eq!(
            win32.dispatch(DSOUND_MODULE, "DirectSoundCaptureCreate", &[0, out, 0]),
            Some(DSERR_NODRIVER)
        );
    }

    #[test]
    fn primary_buffer_set_format_and_get_format() {
        let mut win32 = setup(GuestArch::X64);
        let device = create_device(&mut win32);
        let primary = create_buffer(&mut win32, device, DSBCAPS_PRIMARYBUFFER, 0, 0);
        assert_ne!(primary, 0);

        let format = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
        write_format(&mut win32, format, 1, 22_050, 8);
        let set_format = slot(&win32, primary, 17);
        assert_eq!(
            win32.call_address(set_format, &[primary, format]),
            Some(DS_OK)
        );
        assert_eq!(win32.dsound.primary_format.map(|f| f.rate), Some(22_050));

        let out = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
        let written = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let get_format = slot(&win32, primary, 16);
        assert_eq!(
            win32.call_address(get_format, &[primary, out, 18, written]),
            Some(DS_OK)
        );
        assert_eq!(win32.memory.read_u32(written).unwrap(), 18);
        assert_eq!(win32.memory.read_u16(out + 2).unwrap(), 1);

        // An unsupported format is rejected instead of stored.
        write_format(&mut win32, format, 3, 22_050, 16);
        assert_eq!(
            win32.call_address(set_format, &[primary, format]),
            Some(DSERR_BADFORMAT)
        );

        // Secondary buffers cannot change format.
        let secondary_format = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
        write_format(&mut win32, secondary_format, 2, 44_100, 16);
        let secondary = create_buffer(&mut win32, device, 0, 256, secondary_format);
        assert_eq!(
            win32.call_address(set_format, &[secondary, secondary_format]),
            Some(DSERR_INVALIDCALL)
        );
    }

    #[test]
    fn duplicate_buffer_shares_contents() {
        let mut win32 = setup(GuestArch::X64);
        let device = create_device(&mut win32);
        let format = win32.memory.allocate(18, Protect::ReadWrite).unwrap();
        write_format(&mut win32, format, 2, 44_100, 16);
        let buffer = create_buffer(&mut win32, device, 0, 64, format);

        let ptr1 = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let bytes1 = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let lock = slot(&win32, buffer, 5);
        assert_eq!(
            win32.call_address(lock, &[buffer, 0, 64, ptr1, bytes1, 0, 0, 0]),
            Some(DS_OK)
        );
        let data = read_ptr(&win32, ptr1);
        win32.memory.write(data, &[7u8; 64]).unwrap();

        let duplicate_out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let duplicate = slot(&win32, device, 5);
        assert_eq!(
            win32.call_address(duplicate, &[device, buffer, duplicate_out]),
            Some(DS_OK)
        );
        let copy = read_ptr(&win32, duplicate_out);
        assert_ne!(copy, 0);
        assert_ne!(copy, buffer);

        // The duplicate has its own copy of the sample data.
        let lock2 = slot(&win32, copy, 5);
        assert_eq!(
            win32.call_address(lock2, &[copy, 0, 64, ptr1, bytes1, 0, 0, 0]),
            Some(DS_OK)
        );
        let mut raw = [0u8; 64];
        win32.memory.read(read_ptr(&win32, ptr1), &mut raw).unwrap();
        assert_eq!(raw, [7u8; 64]);

        // Release drops the object (and the duplicate's data); the device and
        // the original buffer remain.
        let release = slot(&win32, copy, 2);
        assert_eq!(win32.call_address(release, &[copy]), Some(0));
        assert_eq!(win32.dsound.object_count(), 2);
    }
}
