//! MSVC x64 exception metadata (`RUNTIME_FUNCTION`, `UNWIND_INFO`, `FuncInfo`).
//!
//! This module parses the binary structures emitted by MSVC for x64 C++
//! exception handling and turns `UNWIND_INFO` records into an explicit,
//! deterministic list of [`UnwindStep`]s.  All documented `UWOP_*` operations
//! are handled: stack allocation, nonvolatile GPR/XMM saves (short and far),
//! frame-pointer setup, epilogue/spare markers and machine frames.  Chained
//! unwind info is followed by the registry layer.
//!
//! `parse_unwind_info` first tries the authoritative PE/COFF layout (version
//! and flags packed into the first byte, frame register/offset in the fourth)
//! and falls back to the compact layout used by older NexArch fixtures.  New
//! code should call [`parse_unwind_info_real`] when authoritative metadata is
//! expected; malformed records then fail with a precise `NexError`.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]

use nexarch_common::{NexError, Result};

/// `UNW_FLAG_EHANDLER`: the function has an exception handler.
pub const UNW_FLAG_EHANDLER: u8 = 0x01;
/// `UNW_FLAG_UHANDLER`: the function has a termination handler.
pub const UNW_FLAG_UHANDLER: u8 = 0x02;
/// `UNW_FLAG_CHAININFO`: the record is secondary unwind info.
pub const UNW_FLAG_CHAININFO: u8 = 0x04;

/// `UWOP_PUSH_NONVOL` — push a nonvolatile integer register.
pub const UWOP_PUSH_NONVOL: u8 = 0;
/// `UWOP_ALLOC_LARGE` — large stack allocation (one or two extra slots).
pub const UWOP_ALLOC_LARGE: u8 = 1;
/// `UWOP_ALLOC_SMALL` — stack allocation of `info * 8 + 8` bytes.
pub const UWOP_ALLOC_SMALL: u8 = 2;
/// `UWOP_SET_FPREG` — establish the frame pointer from `RSP`.
pub const UWOP_SET_FPREG: u8 = 3;
/// `UWOP_SAVE_NONVOL` — save a GPR at a short offset (one extra slot).
pub const UWOP_SAVE_NONVOL: u8 = 4;
/// `UWOP_SAVE_NONVOL_FAR` — save a GPR at a long offset (two extra slots).
pub const UWOP_SAVE_NONVOL_FAR: u8 = 5;
/// `UWOP_EPILOG` — version-2 epilogue marker (one extra slot).
pub const UWOP_EPILOG: u8 = 6;
/// `UWOP_SPARE_CODE` — reserved version-2 marker (two extra slots).
pub const UWOP_SPARE_CODE: u8 = 7;
/// `UWOP_SAVE_XMM128` — save an XMM register at a short, 16-scaled offset.
pub const UWOP_SAVE_XMM128: u8 = 8;
/// `UWOP_SAVE_XMM128_FAR` — save an XMM register at an unscaled long offset.
pub const UWOP_SAVE_XMM128_FAR: u8 = 9;
/// `UWOP_PUSH_MACHFRAME` — hardware interrupt/exception machine frame.
pub const UWOP_PUSH_MACHFRAME: u8 = 10;

/// Maximum RVA span accepted in one `.pdata` registration.
pub const MAX_PDATA_RVA: u32 = 0x7fff_ffff;

/// One elementary undo operation produced from `UNWIND_INFO`.
///
/// Steps are returned in execution order: the unwind array is stored in
/// descending prologue-offset order, so iterating it front-to-back undoes the
/// prologue in the correct reverse order.  Offsets used by save operations are
/// relative to the frame base — the value of `RSP` at the moment the step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindStep {
    /// `RSP += bytes` after a fixed stack allocation was released.
    StackAdjust { bytes: u32 },
    /// `reg = [RSP]`, then `RSP += 8` (or 4 for a 32-bit guest).
    PopNonVolatile { reg: u8 },
    /// `RSP = frame_register - 16 * offset`.
    SetFramePointer { reg: u8, offset: u8 },
    /// `reg = [RSP + offset]` from an already-allocated stack slot.
    RestoreGpr { reg: u8, offset: u32 },
    /// `XMMreg = [RSP + offset]` (16 bytes).
    RestoreXmm { reg: u8, offset: u32 },
    /// Restore `RIP`/`RSP` from the hardware machine frame at `[RSP]`.
    RestoreMachineFrame { with_error_code: bool },
    /// Version-2 epilogue marker. No guest state changes.
    Epilog { offset: u16 },
    /// Reserved (`UWOP_SPARE_CODE`) marker. No guest state changes.
    SpareCode { info: u8 },
    /// Capture `CFA = reg[reg] + offset` (native x86 reg) into unwinder scratch
    /// before any register restoration.
    CaptureCfa { reg: u8, offset: i64 },
    /// `reg = read[CFA + offset]`, pointer width. Native x86 GPR.
    RestoreCfa { reg: u8, offset: i64 },
    /// `XMMreg = read[CFA + offset]`, 16 bytes.
    RestoreCfaXmm { reg: u8, offset: i64 },
    /// `RIP = read[CFA + offset]`, pointer width.
    RestoreCfaRip { offset: i64 },
    /// `RSP = CFA`.
    SetRspToCfa,
    /// `reg = CFA + offset` (no memory read).
    SetRegCfa { reg: u8, offset: i64 },
    /// `RIP = CFA + offset` (no memory read).
    SetRipCfa { offset: i64 },
    /// `dst = src` (native x86 GPRs).
    CopyRegister { dst: u8, src: u8 },
}

/// `RUNTIME_FUNCTION` entry from the PE `.pdata` section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeFunction {
    /// RVA of the function start.
    pub begin_address: u32,
    /// RVA one past the function end.
    pub end_address: u32,
    /// RVA of its `UNWIND_INFO`.
    pub unwind_data: u32,
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let data = bytes
        .get(
            offset
                ..offset
                    .checked_add(4)
                    .ok_or(NexError::InvalidImage("u32 offset overflow"))?,
        )
        .ok_or(NexError::InvalidImage("truncated u32"))?;
    Ok(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
}

/// Parse a single `RUNTIME_FUNCTION` at `offset` without table-wide checks.
pub fn parse_runtime_function(bytes: &[u8], offset: usize) -> Result<RuntimeFunction> {
    let second = offset
        .checked_add(4)
        .ok_or(NexError::InvalidImage("runtime function offset"))?;
    let third = offset
        .checked_add(8)
        .ok_or(NexError::InvalidImage("runtime function offset"))?;
    Ok(RuntimeFunction {
        begin_address: read_u32(bytes, offset)?,
        end_address: read_u32(bytes, second)?,
        unwind_data: read_u32(bytes, third)?,
    })
}

/// Parse `RUNTIME_FUNCTION` entries (12 bytes each).
pub fn parse_runtime_functions(bytes: &[u8]) -> Result<Vec<RuntimeFunction>> {
    if bytes.len() % 12 != 0 {
        return Err(NexError::InvalidImage("runtime function table size"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 12);
    for chunk in bytes.chunks_exact(12) {
        let entry = parse_runtime_function(chunk, 0)?;
        if entry.end_address < entry.begin_address
            || entry.unwind_data == 0
            || entry.end_address > MAX_PDATA_RVA
        {
            return Err(NexError::InvalidImage("runtime function entry"));
        }
        out.push(entry);
    }
    Ok(out)
}

/// One `UNWIND_CODE` slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnwindCode {
    /// Offset in the prologue.
    pub code_offset: u8,
    /// Operation (`UWOP_*`).
    pub operation: u8,
    /// Operation info nibble.
    pub info: u8,
}

/// Parse the raw bytes of a slot as the little-endian `USHORT` MSVC uses when
/// a slot is reused to hold an offset rather than an operation.
fn slot_word(code: UnwindCode) -> u16 {
    u16::from(code.code_offset) | (u16::from(code.operation | (code.info << 4)) << 8)
}

/// Two chained slots form an unscaled 32-bit offset.
fn slot_dword(first: UnwindCode, second: UnwindCode) -> u32 {
    u32::from(slot_word(first)) | (u32::from(slot_word(second)) << 16)
}

fn decode_codes(bytes: &[u8], count: usize) -> Result<Vec<UnwindCode>> {
    let slots = count.div_ceil(2);
    let end = slots
        .checked_mul(4)
        .and_then(|len| len.checked_add(4))
        .ok_or(NexError::InvalidImage("unwind code overflow"))?;
    let data = bytes
        .get(4..end)
        .ok_or(NexError::InvalidImage("unwind codes"))?;
    let mut codes = Vec::with_capacity(count);
    for chunk in data.chunks_exact(4).take(count) {
        for pair in chunk.chunks_exact(2) {
            codes.push(UnwindCode {
                code_offset: pair[0],
                operation: pair[1] & 0x0f,
                info: pair[1] >> 4,
            });
        }
    }
    codes.truncate(count);
    Ok(codes)
}

/// Parsed `UNWIND_INFO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnwindInfo {
    /// Version (1 or 2).
    pub version: u8,
    /// `UNW_FLAG_*` bits.
    pub flags: u8,
    /// Prologue size in bytes.
    pub prolog_size: u8,
    /// Unwind code slots.
    pub codes: Vec<UnwindCode>,
    /// Frame register encoding (zero when no frame pointer is used).
    pub frame_register: u8,
    /// Frame register offset, scaled by 16.
    pub frame_offset: u8,
    /// Exception handler RVA when an EH/UH handler is present.
    pub exception_handler: Option<u32>,
    /// Handler-specific data RVA.
    pub handler_data: Option<u32>,
}

impl UnwindInfo {
    /// Total bytes released from the stack by `UWOP_ALLOC_*` codes.
    ///
    /// Returns zero for a malformed record; use [`Self::unwind_steps`] when a
    /// precise error is required.
    #[must_use]
    pub fn stack_allocation(&self) -> u32 {
        self.unwind_steps()
            .map(|steps| {
                steps.iter().fold(0u32, |total, step| match step {
                    UnwindStep::StackAdjust { bytes } => total.saturating_add(*bytes),
                    _ => total,
                })
            })
            .unwrap_or(0)
    }

    /// Produce the deterministic undo sequence for this record.
    ///
    /// Extra slots are consumed exactly as MSVC encodes them (one slot for
    /// short saves, two for far saves and 32-bit allocations).  A truncated
    /// chain, an out-of-range register or an unknown opcode is rejected with a
    /// precise `NexError` instead of panicking.
    pub fn unwind_steps(&self) -> Result<Vec<UnwindStep>> {
        let mut steps = Vec::with_capacity(self.codes.len());
        let mut i = 0usize;
        while i < self.codes.len() {
            let code = self.codes[i];
            let extra = |n: usize| {
                self.codes
                    .get(i + n)
                    .copied()
                    .ok_or(NexError::InvalidImage("truncated unwind code chain"))
            };
            let reg = || {
                if code.info > 15 {
                    Err(NexError::InvalidImage("unwind register index"))
                } else {
                    Ok(code.info)
                }
            };
            match code.operation {
                UWOP_PUSH_NONVOL => {
                    steps.push(UnwindStep::PopNonVolatile { reg: reg()? });
                    i += 1;
                }
                UWOP_ALLOC_LARGE => match code.info {
                    0 => {
                        steps.push(UnwindStep::StackAdjust {
                            bytes: u32::from(slot_word(extra(1)?)) * 8,
                        });
                        i += 2;
                    }
                    1 => {
                        steps.push(UnwindStep::StackAdjust {
                            bytes: slot_dword(extra(1)?, extra(2)?),
                        });
                        i += 3;
                    }
                    _ => return Err(NexError::InvalidImage("UWOP_ALLOC_LARGE info")),
                },
                UWOP_ALLOC_SMALL => {
                    steps.push(UnwindStep::StackAdjust {
                        bytes: u32::from(code.info) * 8 + 8,
                    });
                    i += 1;
                }
                UWOP_SET_FPREG => {
                    if self.frame_register == 0 {
                        return Err(NexError::InvalidImage(
                            "UWOP_SET_FPREG without frame register",
                        ));
                    }
                    steps.push(UnwindStep::SetFramePointer {
                        reg: self.frame_register,
                        offset: self.frame_offset,
                    });
                    i += 1;
                }
                UWOP_SAVE_NONVOL => {
                    steps.push(UnwindStep::RestoreGpr {
                        reg: reg()?,
                        offset: u32::from(slot_word(extra(1)?)) * 8,
                    });
                    i += 2;
                }
                UWOP_SAVE_NONVOL_FAR => {
                    steps.push(UnwindStep::RestoreGpr {
                        reg: reg()?,
                        offset: slot_dword(extra(1)?, extra(2)?),
                    });
                    i += 3;
                }
                UWOP_EPILOG => {
                    // Version 2: a two-slot epilogue marker. In version 1 the
                    // same slots encoded the obsolete UWOP_SAVE_XMM, which is
                    // skipped by modern unwinders. Either way no state change.
                    steps.push(UnwindStep::Epilog {
                        offset: slot_word(extra(1)?),
                    });
                    i += 2;
                }
                UWOP_SPARE_CODE => {
                    // Version 2 reserved code, three slots. Version 1 used the
                    // same slots for the obsolete UWOP_SAVE_XMM_FAR.
                    steps.push(UnwindStep::SpareCode { info: code.info });
                    i += 3;
                }
                UWOP_SAVE_XMM128 => {
                    steps.push(UnwindStep::RestoreXmm {
                        reg: reg()?,
                        offset: u32::from(slot_word(extra(1)?)) * 16,
                    });
                    i += 2;
                }
                UWOP_SAVE_XMM128_FAR => {
                    steps.push(UnwindStep::RestoreXmm {
                        reg: reg()?,
                        offset: slot_dword(extra(1)?, extra(2)?),
                    });
                    i += 3;
                }
                UWOP_PUSH_MACHFRAME => {
                    if code.info > 1 {
                        return Err(NexError::InvalidImage("UWOP_PUSH_MACHFRAME info"));
                    }
                    steps.push(UnwindStep::RestoreMachineFrame {
                        with_error_code: code.info == 1,
                    });
                    i += 1;
                }
                _ => return Err(NexError::Unsupported("UWOP operation")),
            }
        }
        Ok(steps)
    }
}

/// Parse an `UNWIND_INFO` using the authoritative PE/COFF layout.
///
/// The four-byte header packs `Version:3`/`Flags:5`, prologue size, code count
/// and `FrameRegister:4`/`FrameOffset:4`.  Unwind codes start at byte four and
/// are padded to an even slot count.  When `UNW_FLAG_CHAININFO` is set, the
/// returned cursor points at the chained `RUNTIME_FUNCTION`; otherwise, when a
/// handler flag is set, the cursor points just past the handler RVA and its
/// language-specific data pointer.
pub fn parse_unwind_info_real(bytes: &[u8], offset: usize) -> Result<(UnwindInfo, usize)> {
    let header = bytes
        .get(
            offset
                ..offset
                    .checked_add(4)
                    .ok_or(NexError::InvalidImage("unwind info offset"))?,
        )
        .ok_or(NexError::InvalidImage("unwind info header"))?;
    let version = header[0] & 0x07;
    let flags = header[0] >> 3;
    if version == 0 || version > 2 {
        return Err(NexError::Unsupported("unwind info version"));
    }
    if flags & !0x07 != 0 {
        return Err(NexError::InvalidImage("unwind info flags"));
    }
    if flags & UNW_FLAG_CHAININFO != 0 && flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
        return Err(NexError::InvalidImage("chained unwind handler flags"));
    }
    let prolog_size = header[1];
    let count = header[2] as usize;
    let frame_register = header[3] >> 4;
    let frame_offset = header[3] & 0x0f;
    // `decode_codes` indexes from byte zero of the record slice.
    let record = bytes
        .get(offset..)
        .ok_or(NexError::InvalidAddress(offset as u64))?;
    let codes = decode_codes(record, count)?;
    let mut cursor = offset
        .checked_add(4)
        .and_then(|v| v.checked_add(count.div_ceil(2) * 4))
        .ok_or(NexError::InvalidImage("unwind info cursor overflow"))?;
    let mut exception_handler = None;
    let mut handler_data = None;
    if flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
        exception_handler = Some(read_u32(bytes, cursor)?);
        cursor += 4;
        // MSVC language-specific data is one RVA for the supported
        // `__CxxFrameHandler3` / `__C_specific_handler` subset. A UHANDLER-only
        // record may legitimately omit it.
        if let Ok(data) = read_u32(bytes, cursor) {
            handler_data = Some(data);
            cursor += 4;
        }
    }
    Ok((
        UnwindInfo {
            version,
            flags,
            prolog_size,
            codes,
            frame_register,
            frame_offset,
            exception_handler,
            handler_data,
        },
        cursor,
    ))
}

/// Parse the compact `UNWIND_INFO` layout used by older NexArch fixtures.
///
/// Bytes 0..4 are version, flags, prologue size and code count; frame
/// register/offset bytes follow the unwind codes.  This layout is retained so
/// synthetic tables keep working; real PE metadata uses
/// [`parse_unwind_info_real`].
pub fn parse_unwind_info_legacy(bytes: &[u8], offset: usize) -> Result<(UnwindInfo, usize)> {
    if bytes.len() < offset + 4 {
        return Err(NexError::InvalidImage("unwind info header"));
    }
    let version = bytes[offset] & 0x07;
    let flags = bytes[offset + 1];
    let prolog_size = bytes[offset + 2];
    let count = bytes[offset + 3] as usize;
    if version == 0 || version > 2 {
        return Err(NexError::Unsupported("unwind info version"));
    }
    let slots = count.div_ceil(2);
    let mut cursor = offset + 4;
    let end = cursor
        .checked_add(slots * 4)
        .ok_or(NexError::InvalidImage("unwind info overflow"))?;
    let coded = bytes
        .get(cursor..end)
        .ok_or(NexError::InvalidImage("unwind codes"))?;
    let mut codes = Vec::with_capacity(count);
    for chunk in coded.chunks_exact(4).take(count) {
        for pair in chunk.chunks_exact(2) {
            codes.push(UnwindCode {
                code_offset: pair[0],
                operation: pair[1] & 0x0f,
                info: pair[1] >> 4,
            });
        }
    }
    codes.truncate(count);
    cursor = end;
    let frame_register = if flags & 0x30 != 0 {
        let byte = *bytes
            .get(cursor)
            .ok_or(NexError::InvalidImage("frame register"))?;
        cursor += 1;
        byte
    } else {
        0
    };
    let frame_offset = if flags & 0x30 != 0 {
        let byte = *bytes
            .get(cursor)
            .ok_or(NexError::InvalidImage("frame offset"))?;
        cursor += 1;
        byte
    } else {
        0
    };
    let mut exception_handler = None;
    let mut handler_data = None;
    if flags & 0x0c != 0 {
        exception_handler = Some(read_u32(bytes, cursor)?);
        cursor += 4;
    }
    if count % 2 == 1 && flags & 0x0c != 0 {
        return Err(NexError::InvalidImage("misaligned unwind handler"));
    }
    if flags & 0x0c != 0 {
        handler_data = Some(read_u32(bytes, cursor)?);
        cursor += 4;
    }
    Ok((
        UnwindInfo {
            version,
            flags,
            prolog_size,
            codes,
            frame_register,
            frame_offset,
            exception_handler,
            handler_data,
        },
        cursor,
    ))
}

/// Parse one `UNWIND_INFO`, accepting both the authoritative and the legacy
/// compact layout.  Authoritative metadata wins whenever it parses cleanly.
pub fn parse_unwind_info(bytes: &[u8], offset: usize) -> Result<(UnwindInfo, usize)> {
    match parse_unwind_info_real(bytes, offset) {
        Ok(parsed) => Ok(parsed),
        Err(real_error) => parse_unwind_info_legacy(bytes, offset).map_err(|_| real_error),
    }
}

/// MSVC `__CxxFrameHandler3` function-info magic.
pub const CXX_MAGIC_VC70: u32 = 0x1993_0520;
/// MSVC function-info magic with RTTI/ESTypeList extensions.
pub const CXX_MAGIC_VC20: u32 = 0x1993_0522;

/// Parsed MSVC `FuncInfo` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsvcFuncInfo {
    /// Magic value identifying the format version.
    pub magic: u32,
    /// Maximum state-machine state.
    pub max_state: u32,
    /// RVA of the unwind map.
    pub unwind_map_rva: u32,
    /// RVA of the try block map.
    pub try_map_rva: u32,
    /// RVA of the IP-to-state map.
    pub ip_map_rva: u32,
}

/// Parse the `FuncInfo` header pointed to by `UNWIND_INFO::handler_data`.
pub fn parse_func_info(bytes: &[u8], offset: usize) -> Result<MsvcFuncInfo> {
    if bytes.len() < offset + 20 {
        return Err(NexError::InvalidImage("C++ func info header"));
    }
    let info = MsvcFuncInfo {
        magic: read_u32(bytes, offset)?,
        max_state: read_u32(bytes, offset + 4)?,
        unwind_map_rva: read_u32(bytes, offset + 8)?,
        try_map_rva: read_u32(bytes, offset + 12)?,
        ip_map_rva: read_u32(bytes, offset + 16)?,
    };
    match info.magic {
        CXX_MAGIC_VC70 | CXX_MAGIC_VC20 => Ok(info),
        _ => Err(NexError::Unsupported("C++ func info magic")),
    }
}

/// One `TryBlockMapEntry`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TryBlockMapEntry {
    /// First state (or RVA in the compact fixture layout) covered by `try`.
    pub try_start: u32,
    /// First state/RVA after the `try` block.
    pub try_end: u32,
    /// RVA of the catch handler.
    pub catch_rva: u32,
}

/// Parse a compact try map: a count followed by 12-byte entries.
pub fn parse_try_map(bytes: &[u8], offset: usize) -> Result<Vec<TryBlockMapEntry>> {
    let count = usize::try_from(read_u32(bytes, offset)?)
        .map_err(|_| NexError::InvalidImage("try map count"))?;
    if count > 4096 {
        return Err(NexError::InvalidImage("try map count too large"));
    }
    let end = offset
        .checked_add(4)
        .and_then(|v| v.checked_add(count.checked_mul(12)?))
        .ok_or(NexError::InvalidImage("try map overflow"))?;
    let data = bytes
        .get(offset + 4..end)
        .ok_or(NexError::InvalidImage("try map entries"))?;
    let mut out = Vec::with_capacity(count);
    for chunk in data.chunks_exact(12) {
        let entry = TryBlockMapEntry {
            try_start: read_u32(chunk, 0)?,
            try_end: read_u32(chunk, 4)?,
            catch_rva: read_u32(chunk, 8)?,
        };
        if entry.try_end < entry.try_start {
            return Err(NexError::InvalidImage("try block range"));
        }
        out.push(entry);
    }
    Ok(out)
}

/// Parse the authoritative MSVC try map (a count followed by 24-byte entries).
///
/// `try_start`/`try_end` hold the state numbers from `tryLow`/`tryHigh`; the
/// catch RVA comes from the first `CatchBlockMapEntry::addressOfHandler`.
pub fn parse_try_map_real(bytes: &[u8], offset: usize) -> Result<Vec<TryBlockMapEntry>> {
    let count = usize::try_from(read_u32(bytes, offset)?)
        .map_err(|_| NexError::InvalidImage("try map count"))?;
    if count > 4096 {
        return Err(NexError::InvalidImage("try map count too large"));
    }
    let end = offset
        .checked_add(4)
        .and_then(|v| v.checked_add(count.checked_mul(24)?))
        .ok_or(NexError::InvalidImage("try map overflow"))?;
    let data = bytes
        .get(offset + 4..end)
        .ok_or(NexError::InvalidImage("try map entries"))?;
    let mut out = Vec::with_capacity(count);
    for chunk in data.chunks_exact(24) {
        let try_start = read_u32(chunk, 0)?;
        let try_end = read_u32(chunk, 4)?;
        let catch_rva = read_u32(chunk, 16)?;
        if try_end < try_start || catch_rva == 0 {
            return Err(NexError::InvalidImage("try block range"));
        }
        out.push(TryBlockMapEntry {
            try_start,
            try_end,
            catch_rva,
        });
    }
    Ok(out)
}

/// One `IpMapEntry` from the MSVC IP-to-state map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpMapEntry {
    /// RVA of the instruction.
    pub rva: u32,
    /// State number at that RVA.
    pub state: u32,
}

/// Parse the IP-to-state map, stopping at the terminating zero entry.
pub fn parse_ip_map(bytes: &[u8], offset: usize) -> Result<Vec<IpMapEntry>> {
    let mut entries = Vec::new();
    let mut cursor = offset;
    while entries.len() < 4096 {
        let rva = read_u32(bytes, cursor)?;
        let state = read_u32(bytes, cursor + 4)?;
        cursor += 8;
        if rva == 0 {
            break;
        }
        entries.push(IpMapEntry { rva, state });
    }
    if entries.len() == 4096 {
        return Err(NexError::InvalidImage("IP map too large"));
    }
    Ok(entries)
}

/// State covering `rva`, or zero when the map has no entry before it.
#[must_use]
pub fn state_for_rva(entries: &[IpMapEntry], rva: u32) -> u32 {
    entries
        .iter()
        .take_while(|entry| entry.rva <= rva)
        .last()
        .map_or(0, |entry| entry.state)
}

/// Find the catch entry covering an RVA (or state).
#[must_use]
pub fn find_try_block<'a>(
    entries: &'a [TryBlockMapEntry],
    rva: u32,
) -> Option<&'a TryBlockMapEntry> {
    entries
        .iter()
        .find(|e| rva >= e.try_start && rva < e.try_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(word: u16) -> [u8; 2] {
        word.to_le_bytes()
    }

    fn code(offset: u8, op: u8, info: u8) -> [u8; 2] {
        [offset, (info << 4) | op]
    }

    #[test]
    fn parses_runtime_functions() {
        let mut bytes = Vec::new();
        for (a, b, c) in [(0x1000u32, 0x1100u32, 0x2000u32), (0x1100, 0x1200, 0x2010)] {
            bytes.extend_from_slice(&a.to_le_bytes());
            bytes.extend_from_slice(&b.to_le_bytes());
            bytes.extend_from_slice(&c.to_le_bytes());
        }
        let parsed = parse_runtime_functions(&bytes).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].begin_address, 0x1100);
        assert!(parse_runtime_functions(&[0, 1, 2]).is_err());
        assert!(parse_runtime_functions(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn parses_unwind_info_and_stack_allocation() {
        let mut bytes = vec![
            1, 0x0c, 16, 2, // version, EHANDLER|UHANDLER, prolog, 2 codes
            0x04, 0x22, // UWOP_ALLOC_SMALL info=2 -> 24 bytes
            0x08, 0x30, // UWOP_SAVE_NONVOL, unused second slot
        ];
        // The legacy flag byte is 0x0c, so the second slot is decoded as
        // operation 0/info 3; that unused slot has no effect on the steps.
        bytes.extend_from_slice(&0x3000u32.to_le_bytes()); // handler
        bytes.extend_from_slice(&0x4000u32.to_le_bytes()); // handler data
        let (info, consumed) = parse_unwind_info(&bytes, 0).unwrap();
        assert_eq!(info.stack_allocation(), 24);
        assert_eq!(info.exception_handler, Some(0x3000));
        assert_eq!(info.handler_data, Some(0x4000));
        assert_eq!(consumed, bytes.len());
    }

    #[test]
    fn push_nonvol_and_alloc_small_steps() {
        let info = UnwindInfo {
            version: 1,
            flags: 0,
            prolog_size: 12,
            codes: vec![
                UnwindCode {
                    code_offset: 4,
                    operation: UWOP_ALLOC_SMALL,
                    info: 3,
                },
                UnwindCode {
                    code_offset: 1,
                    operation: UWOP_PUSH_NONVOL,
                    info: 3,
                },
                UnwindCode {
                    code_offset: 2,
                    operation: UWOP_PUSH_NONVOL,
                    info: 5,
                },
            ],
            frame_register: 0,
            frame_offset: 0,
            exception_handler: None,
            handler_data: None,
        };
        assert_eq!(
            info.unwind_steps().unwrap(),
            vec![
                UnwindStep::StackAdjust { bytes: 32 },
                UnwindStep::PopNonVolatile { reg: 3 },
                UnwindStep::PopNonVolatile { reg: 5 },
            ]
        );
        assert_eq!(info.stack_allocation(), 32);
    }

    #[test]
    fn alloc_large_short_and_far_steps() {
        let info = UnwindInfo {
            version: 1,
            flags: 0,
            prolog_size: 0,
            codes: vec![
                UnwindCode {
                    code_offset: 4,
                    operation: UWOP_ALLOC_LARGE,
                    info: 0,
                },
                UnwindCode {
                    code_offset: 0,
                    operation: 0,
                    info: 1,
                }, // raw 0x00,0x10 -> 0x1000*8
                UnwindCode {
                    code_offset: 8,
                    operation: UWOP_ALLOC_LARGE,
                    info: 1,
                },
                UnwindCode {
                    code_offset: 0x40,
                    operation: 0,
                    info: 0,
                }, // raw 0x40, 0x00
                UnwindCode {
                    code_offset: 0x34,
                    operation: 2,
                    info: 1,
                }, // raw 0x34, 0x12
            ],
            frame_register: 0,
            frame_offset: 0,
            exception_handler: None,
            handler_data: None,
        };
        let steps = info.unwind_steps().unwrap();
        assert_eq!(steps[0], UnwindStep::StackAdjust { bytes: 0x8000 });
        assert_eq!(steps[1], UnwindStep::StackAdjust { bytes: 0x1234_0040 });
        assert_eq!(info.stack_allocation(), 0x1234_8040);
    }

    #[test]
    fn frame_pointer_and_save_steps() {
        let info = UnwindInfo {
            version: 1,
            flags: 0,
            prolog_size: 0,
            codes: vec![
                UnwindCode {
                    code_offset: 12,
                    operation: UWOP_SAVE_XMM128,
                    info: 7,
                },
                UnwindCode {
                    code_offset: 0x00,
                    operation: 2,
                    info: 0,
                }, // raw 0x00,0x02 -> 0x200*16
                UnwindCode {
                    code_offset: 10,
                    operation: UWOP_SAVE_NONVOL,
                    info: 6,
                },
                UnwindCode {
                    code_offset: 0x20,
                    operation: 1,
                    info: 0,
                }, // raw 0x20,0x01 -> 0x120*8
                UnwindCode {
                    code_offset: 6,
                    operation: UWOP_SET_FPREG,
                    info: 0,
                },
                UnwindCode {
                    code_offset: 1,
                    operation: UWOP_PUSH_NONVOL,
                    info: 5,
                },
            ],
            frame_register: 5,
            frame_offset: 2,
            exception_handler: None,
            handler_data: None,
        };
        assert_eq!(
            info.unwind_steps().unwrap(),
            vec![
                UnwindStep::RestoreXmm {
                    reg: 7,
                    offset: 0x2000
                },
                UnwindStep::RestoreGpr {
                    reg: 6,
                    offset: 0x900
                },
                UnwindStep::SetFramePointer { reg: 5, offset: 2 },
                UnwindStep::PopNonVolatile { reg: 5 },
            ]
        );
    }

    #[test]
    fn far_saves_epilog_spare_and_machine_frame() {
        let info = UnwindInfo {
            version: 2,
            flags: 0,
            prolog_size: 0,
            codes: vec![
                UnwindCode {
                    code_offset: 30,
                    operation: UWOP_SAVE_NONVOL_FAR,
                    info: 12,
                },
                UnwindCode {
                    code_offset: 0x00,
                    operation: 1,
                    info: 0,
                }, // raw 0x00,0x01
                UnwindCode {
                    code_offset: 0x04,
                    operation: 5,
                    info: 0,
                }, // raw 0x04,0x05
                UnwindCode {
                    code_offset: 25,
                    operation: UWOP_SAVE_XMM128_FAR,
                    info: 9,
                },
                UnwindCode {
                    code_offset: 0x10,
                    operation: 0,
                    info: 0,
                }, // raw 0x10,0x00
                UnwindCode {
                    code_offset: 0x01,
                    operation: 0,
                    info: 0,
                }, // raw 0x01,0x00
                UnwindCode {
                    code_offset: 18,
                    operation: UWOP_EPILOG,
                    info: 0,
                },
                UnwindCode {
                    code_offset: 0x40,
                    operation: 0x00,
                    info: 0x00,
                },
                UnwindCode {
                    code_offset: 14,
                    operation: UWOP_SPARE_CODE,
                    info: 1,
                },
                UnwindCode {
                    code_offset: 0,
                    operation: 0,
                    info: 0,
                },
                UnwindCode {
                    code_offset: 0,
                    operation: 0,
                    info: 0,
                },
                UnwindCode {
                    code_offset: 4,
                    operation: UWOP_PUSH_MACHFRAME,
                    info: 1,
                },
            ],
            frame_register: 0,
            frame_offset: 0,
            exception_handler: None,
            handler_data: None,
        };
        assert_eq!(
            info.unwind_steps().unwrap(),
            vec![
                UnwindStep::RestoreGpr {
                    reg: 12,
                    offset: 0x0504_0100
                },
                UnwindStep::RestoreXmm {
                    reg: 9,
                    offset: 0x0001_0010
                },
                UnwindStep::Epilog { offset: 0x0040 },
                UnwindStep::SpareCode { info: 1 },
                UnwindStep::RestoreMachineFrame {
                    with_error_code: true
                },
            ]
        );
    }

    #[test]
    fn malformed_unwind_steps_fail_precisely() {
        let base = UnwindInfo {
            version: 1,
            flags: 0,
            prolog_size: 0,
            codes: Vec::new(),
            frame_register: 0,
            frame_offset: 0,
            exception_handler: None,
            handler_data: None,
        };
        let mut truncated = base.clone();
        truncated.codes = vec![UnwindCode {
            code_offset: 0,
            operation: UWOP_SAVE_NONVOL,
            info: 3,
        }];
        assert_eq!(
            truncated.unwind_steps(),
            Err(NexError::InvalidImage("truncated unwind code chain"))
        );
        let mut bad_reg = base.clone();
        bad_reg.codes = vec![UnwindCode {
            code_offset: 0,
            operation: UWOP_PUSH_NONVOL,
            info: 16,
        }];
        assert_eq!(
            bad_reg.unwind_steps(),
            Err(NexError::InvalidImage("unwind register index"))
        );
        let mut no_fp = base.clone();
        no_fp.codes = vec![UnwindCode {
            code_offset: 0,
            operation: UWOP_SET_FPREG,
            info: 0,
        }];
        assert_eq!(
            no_fp.unwind_steps(),
            Err(NexError::InvalidImage(
                "UWOP_SET_FPREG without frame register"
            ))
        );
        let mut unknown = base;
        unknown.codes = vec![UnwindCode {
            code_offset: 0,
            operation: 11,
            info: 0,
        }];
        assert_eq!(
            unknown.unwind_steps(),
            Err(NexError::Unsupported("UWOP operation"))
        );
    }

    #[test]
    fn parses_authoritative_unwind_info_and_chain_rva() {
        // version 1 | UNW_FLAG_EHANDLER<<3, prolog 16, 2 code slots, FP rbp+0x20.
        let mut bytes = vec![0x09, 16, 2, 0x52, 0x04, 0x32, 0x02, 0x03];
        bytes.extend_from_slice(&0x3000u32.to_le_bytes()); // handler
        bytes.extend_from_slice(&0x4000u32.to_le_bytes()); // handler data
        let (info, consumed) = parse_unwind_info_real(&bytes, 0).unwrap();
        assert_eq!(info.flags, UNW_FLAG_EHANDLER);
        assert_eq!(info.prolog_size, 16);
        assert_eq!(info.frame_register, 5);
        assert_eq!(info.frame_offset, 2);
        assert_eq!(info.exception_handler, Some(0x3000));
        assert_eq!(info.handler_data, Some(0x4000));
        assert_eq!(consumed, bytes.len());
        assert_eq!(
            info.unwind_steps().unwrap(),
            vec![
                UnwindStep::StackAdjust { bytes: 32 },
                UnwindStep::SetFramePointer { reg: 5, offset: 2 }
            ]
        );

        // Auto-detection accepts both layouts.
        assert_eq!(parse_unwind_info(&bytes, 0).unwrap().0, info);
        let mut legacy = vec![1, 0x0c, 16, 0, 0x00, 0x00];
        legacy.extend_from_slice(&[0; 8]); // handler RVA + language-specific data RVA
        assert_eq!(parse_unwind_info(&legacy, 0).unwrap().0.flags, 0x0c);
    }

    #[test]
    fn parses_chained_unwind_info() {
        let mut bytes = vec![0x21, 8, 0, 0]; // version 1, CHAININFO
        bytes.extend_from_slice(&0x1000u32.to_le_bytes());
        bytes.extend_from_slice(&0x1100u32.to_le_bytes());
        bytes.extend_from_slice(&0x2000u32.to_le_bytes());
        let (info, consumed) = parse_unwind_info_real(&bytes, 0).unwrap();
        assert_eq!(info.flags, UNW_FLAG_CHAININFO);
        assert_eq!(consumed, 4);
        assert_eq!(
            parse_runtime_function(&bytes, consumed)
                .unwrap()
                .unwind_data,
            0x2000
        );
        assert!(parse_unwind_info_real(&[0x09, 0, 0, 0], 0).is_err()); // missing handler RVA
        assert!(parse_unwind_info_real(&[0x29, 0, 0, 0], 0).is_err()); // chained + handler flags
    }

    #[test]
    fn parses_func_info_try_map_and_ip_map() {
        let mut header = Vec::new();
        header.extend_from_slice(&CXX_MAGIC_VC70.to_le_bytes());
        for value in [3u32, 0x5000, 0x6000, 0x7000] {
            header.extend_from_slice(&value.to_le_bytes());
        }
        let info = parse_func_info(&header, 0).unwrap();
        assert_eq!(info.max_state, 3);
        assert_eq!(info.try_map_rva, 0x6000);

        let mut try_map = 1u32.to_le_bytes().to_vec();
        for value in [0x1000u32, 0x1100, 0x5000] {
            try_map.extend_from_slice(&value.to_le_bytes());
        }
        let entries = parse_try_map(&try_map, 0).unwrap();
        assert_eq!(find_try_block(&entries, 0x1050).unwrap().catch_rva, 0x5000);
        assert!(find_try_block(&entries, 0x1200).is_none());

        let mut real_map = 1u32.to_le_bytes().to_vec();
        for value in [1u32, 2, 0, 0, 0x6000, 0] {
            real_map.extend_from_slice(&value.to_le_bytes());
        }
        let real = parse_try_map_real(&real_map, 0).unwrap();
        assert_eq!(find_try_block(&real, 1).unwrap().catch_rva, 0x6000);
        assert!(find_try_block(&real, 3).is_none());

        let mut ip_map = Vec::new();
        for (rva, state) in [(0x1000u32, 1u32), (0x1080, 2), (0, 0)] {
            ip_map.extend_from_slice(&rva.to_le_bytes());
            ip_map.extend_from_slice(&state.to_le_bytes());
        }
        let states = parse_ip_map(&ip_map, 0).unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(state_for_rva(&states, 0x1040), 1);
        assert_eq!(state_for_rva(&states, 0x1090), 2);
        assert_eq!(state_for_rva(&states, 0x0fff), 0);
        assert!(parse_try_map_real(&real_map[..10], 0).is_err());
    }

    #[test]
    fn slot_helpers_roundtrip_raw_words() {
        assert_eq!(
            slot_word(UnwindCode {
                code_offset: 0x34,
                operation: 0x2,
                info: 0x1
            }),
            0x1234
        );
        let a = UnwindCode {
            code_offset: 0x40,
            operation: 0,
            info: 0,
        };
        let b = UnwindCode {
            code_offset: 0x03,
            operation: 4,
            info: 0,
        };
        assert_eq!(slot_dword(a, b), 0x0403_0040);
        assert_eq!(slot(0x1234), [0x34, 0x12]);
        assert_eq!(code(4, 2, 3), [4, 0x32]);
    }
}
