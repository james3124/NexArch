//! COM tail for `ole32.dll` / `oleaut32.dll` / `propsys.dll`: real VARIANT
//! conversions, per-thread error info, PROPVARIANT ownership, SAFEARRAY
//! access, `ProgIDFromCLSID` and `CoGetClassObject`.
//!
//! The VARIANT/PROPVARIANT layouts follow the guest pointer width: both
//! structures put `vt` at offset 0 and the union at offset 8, with a total
//! size of 16 bytes on x86 and 24 on x64. String ownership follows COM
//! rules: `SysAllocString*` blocks carry the 4-byte length prefix, task
//! allocations come from the process heap, and clearing a variant frees
//! exactly what it owns.

use std::collections::BTreeMap;

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;

// ----- HRESULT / error codes ---------------------------------------------

/// `S_OK`.
pub const S_OK: u64 = 0;
/// `S_FALSE`.
pub const S_FALSE: u64 = 1;
/// `E_NOTIMPL`.
pub const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_POINTER`.
pub const E_POINTER: u64 = 0x8000_4003;
/// `E_FAIL`.
pub const E_FAIL: u64 = 0x8000_4005;
/// `E_NOINTERFACE`.
pub const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_INVALIDARG`.
pub const E_INVALIDARG: u64 = 0x8007_0057;
/// `DISP_E_TYPEMISMATCH`.
pub const DISP_E_TYPEMISMATCH: u64 = 0x8002_0005;
/// `DISP_E_BADVARTYPE`.
pub const DISP_E_BADVARTYPE: u64 = 0x8002_0008;
/// `DISP_E_OVERFLOW`.
pub const DISP_E_OVERFLOW: u64 = 0x8002_000A;
/// `REGDB_E_CLASSNOTREG`.
pub const REGDB_E_CLASSNOTREG: u64 = 0x8004_0154;
/// `STRSAFE_E_INSUFFICIENT_BUFFER`.
pub const STRSAFE_E_INSUFFICIENT_BUFFER: u64 = 0x8007_007A;

// ----- VARIANT type tags --------------------------------------------------

/// `VT_EMPTY`.
pub const VT_EMPTY: u16 = 0;
/// `VT_NULL`.
pub const VT_NULL: u16 = 1;
/// `VT_I2`.
pub const VT_I2: u16 = 2;
/// `VT_I4`.
pub const VT_I4: u16 = 3;
/// `VT_R4`.
pub const VT_R4: u16 = 4;
/// `VT_R8`.
pub const VT_R8: u16 = 5;
/// `VT_BSTR`.
pub const VT_BSTR: u16 = 8;
/// `VT_ERROR`.
pub const VT_ERROR: u16 = 10;
/// `VT_BOOL`.
pub const VT_BOOL: u16 = 11;
/// `VT_I1`.
pub const VT_I1: u16 = 16;
/// `VT_UI1`.
pub const VT_UI1: u16 = 17;
/// `VT_UI2`.
pub const VT_UI2: u16 = 18;
/// `VT_UI4`.
pub const VT_UI4: u16 = 19;
/// `VT_I8`.
pub const VT_I8: u16 = 20;
/// `VT_UI8`.
pub const VT_UI8: u16 = 21;
/// `VT_INT`.
pub const VT_INT: u16 = 22;
/// `VT_UINT`.
pub const VT_UINT: u16 = 23;
/// `VT_LPSTR`.
pub const VT_LPSTR: u16 = 30;
/// `VT_LPWSTR`.
pub const VT_LPWSTR: u16 = 31;
/// `VT_FILETIME`.
pub const VT_FILETIME: u16 = 64;
/// `VT_BLOB`.
pub const VT_BLOB: u16 = 65;
/// `VT_CLSID`.
pub const VT_CLSID: u16 = 72;

/// Offset of the VARIANT/PROPVARIANT union (same on x86 and x64).
pub const VALUE_OFFSET: u64 = 8;

/// Per-process COM state kept on [`Win32`].
#[derive(Debug, Default)]
pub struct Ole {
    /// `IErrorInfo` pointers set by `SetErrorInfo`, keyed by guest thread id.
    /// `GetErrorInfo` hands the entry back once and clears it.
    pub error_info: BTreeMap<u32, u64>,
}

/// Size of a VARIANT/PROPVARIANT for the guest pointer width.
pub const fn variant_size(arch: GuestArch) -> u64 {
    match arch {
        GuestArch::X86 => 16,
        GuestArch::X64 => 24,
    }
}

// ----- decoded values ----------------------------------------------------

/// A VARIANT/PROPVARIANT payload decoded from guest memory.
#[derive(Clone, Debug, PartialEq)]
pub enum VariantValue {
    /// `VT_EMPTY`.
    Empty,
    /// `VT_NULL`.
    Null,
    /// `VT_I1`.
    I1(i8),
    /// `VT_I2`.
    I2(i16),
    /// `VT_I4` / `VT_INT`.
    I4(i32),
    /// `VT_I8`.
    I8(i64),
    /// `VT_UI1`.
    Ui1(u8),
    /// `VT_UI2`.
    Ui2(u16),
    /// `VT_UI4` / `VT_UINT`.
    Ui4(u32),
    /// `VT_UI8`.
    Ui8(u64),
    /// `VT_R4`.
    R4(f32),
    /// `VT_R8`.
    R8(f64),
    /// `VT_BOOL`.
    Bool(bool),
    /// `VT_BSTR` (UTF-16 units, no terminator).
    Bstr(Vec<u16>),
    /// `VT_LPSTR`.
    Str(Vec<u8>),
    /// `VT_LPWSTR`.
    WStr(Vec<u16>),
    /// `VT_ERROR` (SCODE).
    Error(u32),
    /// `VT_FILETIME` (100ns ticks since 1601).
    FileTime(u64),
    /// Any other type: only the raw bytes are preserved.
    Other,
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn read_ptr(mem: &dyn GuestMemory, arch: GuestArch, at: u64) -> u64 {
    match arch {
        GuestArch::X64 => mem.read_u64(at).unwrap_or(0),
        GuestArch::X86 => u64::from(mem.read_u32(at).unwrap_or(0)),
    }
}

/// Upper bound on BSTR/HSTRING lengths read from guest memory: the
/// length prefix is guest-controlled, so an uncapped read loop (or
/// preallocation) is a host hang/OOM vector.
const MAX_GUEST_STRING_UNITS: u64 = 1 << 20;

fn read_bstr(mem: &dyn GuestMemory, ptr: u64) -> Vec<u16> {
    if ptr < 4 {
        return Vec::new();
    }
    let byte_len = u64::from(mem.read_u32(ptr - 4).unwrap_or(0));
    let count = (byte_len / 2).min(MAX_GUEST_STRING_UNITS);
    let mut units = Vec::with_capacity(count as usize);
    for i in 0..count {
        match mem.read_u16(ptr + i * 2) {
            Ok(unit) => units.push(unit),
            Err(_) => break,
        }
    }
    units
}

fn read_wide_string(mem: &dyn GuestMemory, ptr: u64, cap: usize) -> Vec<u16> {
    let mut units = Vec::new();
    if ptr == 0 {
        return units;
    }
    for i in 0..cap as u64 {
        match mem.read_u16(ptr + i * 2) {
            Ok(0) | Err(_) => break,
            Ok(unit) => units.push(unit),
        }
    }
    units
}

fn read_ansi_string(mem: &dyn GuestMemory, ptr: u64, cap: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    if ptr == 0 {
        return bytes;
    }
    for i in 0..cap as u64 {
        match mem.read_u8(ptr + i) {
            Ok(0) | Err(_) => break,
            Ok(byte) => bytes.push(byte),
        }
    }
    bytes
}

/// Decode a VARIANT (or PROPVARIANT for the shared subset) from guest memory.
pub fn read_variant(
    mem: &dyn GuestMemory,
    arch: GuestArch,
    address: u64,
) -> Option<(u16, VariantValue)> {
    let vt = mem.read_u16(address).ok()?;
    let at = address + VALUE_OFFSET;
    let value = match vt {
        VT_EMPTY => VariantValue::Empty,
        VT_NULL => VariantValue::Null,
        VT_I2 => VariantValue::I2(mem.read_u16(at).ok()? as i16),
        VT_I4 | VT_INT => VariantValue::I4(mem.read_u32(at).ok()? as i32),
        VT_R4 => VariantValue::R4(f32::from_bits(mem.read_u32(at).ok()?)),
        VT_R8 => VariantValue::R8(f64::from_bits(mem.read_u64(at).ok()?)),
        VT_ERROR => VariantValue::Error(mem.read_u32(at).ok()?),
        VT_BOOL => VariantValue::Bool(mem.read_u16(at).ok()? != 0),
        VT_BSTR => VariantValue::Bstr(read_bstr(
            mem,
            read_ptr(mem, arch, at),
        )),
        VT_I1 => VariantValue::I1(mem.read_u8(at).ok()? as i8),
        VT_UI1 => VariantValue::Ui1(mem.read_u8(at).ok()?),
        VT_UI2 => VariantValue::Ui2(mem.read_u16(at).ok()?),
        VT_UI4 | VT_UINT => VariantValue::Ui4(mem.read_u32(at).ok()?),
        VT_I8 => VariantValue::I8(mem.read_u64(at).ok()? as i64),
        VT_UI8 => VariantValue::Ui8(mem.read_u64(at).ok()?),
        VT_LPSTR => VariantValue::Str(read_ansi_string(
            mem,
            read_ptr(mem, arch, at),
            1 << 16,
        )),
        VT_LPWSTR => VariantValue::WStr(read_wide_string(
            mem,
            read_ptr(mem, arch, at),
            1 << 16,
        )),
        VT_FILETIME => VariantValue::FileTime(mem.read_u64(at).ok()?),
        _ => VariantValue::Other,
    };
    Some((vt, value))
}

impl Win32 {
    fn ole_is_x64(&self) -> bool {
        self.arch() == GuestArch::X64
    }

    fn ole_read_ptr(&self, at: u64) -> u64 {
        read_ptr(&self.memory, self.arch(), at)
    }

    fn ole_write_ptr(&mut self, at: u64, value: u64) {
        if self.ole_is_x64() {
            let _ = self.memory.write_u64(at, value);
        } else {
            let _ = self.memory.write_u32(at, value as u32);
        }
    }

    /// Allocate zeroed memory from the process heap (the COM task
    /// allocator).
    fn task_alloc(&mut self, size: u64) -> u64 {
        let handle = self.heap.default_handle();
        match self.heap.alloc(handle, size.max(1)) {
            Ok(address) => {
                let actual = self.heap.block_size(handle, address).unwrap_or(size);
                let _ = self.memory.write(address, &vec![0u8; actual as usize]);
                address
            }
            Err(_) => 0,
        }
    }

    fn task_free(&mut self, address: u64) {
        if address != 0 {
            let _ = self.heap.free(self.heap.default_handle(), address);
        }
    }

    /// Allocate a BSTR (4-byte character-count prefix, UTF-16, NUL).
    fn alloc_bstr(&mut self, units: &[u16]) -> u64 {
        let bytes = units.len() as u64 * 2;
        let block = self.task_alloc(bytes + 6);
        if block == 0 {
            return 0;
        }
        let _ = self.memory.write_u32(block, bytes as u32);
        for (i, unit) in units.iter().enumerate() {
            let _ = self.memory.write_u16(block + 4 + i as u64 * 2, *unit);
        }
        let _ = self.memory.write_u16(block + 4 + bytes, 0);
        block + 4
    }

    fn alloc_wide(&mut self, units: &[u16]) -> u64 {
        let block = self.task_alloc(units.len() as u64 * 2 + 2);
        if block == 0 {
            return 0;
        }
        for (i, unit) in units.iter().enumerate() {
            let _ = self.memory.write_u16(block + i as u64 * 2, *unit);
        }
        block
    }

    fn alloc_ansi(&mut self, bytes: &[u8]) -> u64 {
        let block = self.task_alloc(bytes.len() as u64 + 1);
        if block == 0 {
            return 0;
        }
        let _ = self.memory.write(block, bytes);
        block
    }

    /// Free the payload owned by a variant and zero the whole structure
    /// (the `VariantClear`/`PropVariantClear` semantics).
    pub(crate) fn variant_clear_at(&mut self, address: u64) {
        if address == 0 {
            return;
        }
        let vt = self.memory.read_u16(address).unwrap_or(VT_EMPTY);
        let at = address + VALUE_OFFSET;
        match vt {
            VT_BSTR => {
                let bstr = self.ole_read_ptr(at);
                if bstr != 0 {
                    self.task_free(bstr - 4);
                }
            }
            VT_LPSTR | VT_LPWSTR | VT_CLSID => {
                let ptr = self.ole_read_ptr(at);
                self.task_free(ptr);
            }
            VT_BLOB => {
                let ptr_at = VALUE_OFFSET + self.arch().bytes() as u64;
                let ptr = self.ole_read_ptr(address + ptr_at);
                self.task_free(ptr);
            }
            other if other & 0x1000 != 0 => {
                // VT_VECTOR | element type: cElems at the union, pElems after
                // the pointer-sized element count.
                let element_ptr_at = VALUE_OFFSET + self.arch().bytes() as u64;
                let count = u64::from(self.memory.read_u32(at).unwrap_or(0));
                let array = self.ole_read_ptr(address + element_ptr_at);
                if array != 0 {
                    let element = other & 0x0fff;
                    if matches!(element, VT_BSTR | VT_LPSTR | VT_LPWSTR | VT_CLSID) {
                        for i in 0..count.min(4096) {
                            let item = self.ole_read_ptr(array + i * self.arch().bytes() as u64);
                            if element == VT_BSTR {
                                if item != 0 {
                                    self.task_free(item - 4);
                                }
                            } else {
                                self.task_free(item);
                            }
                        }
                    }
                    self.task_free(array);
                }
            }
            _ => {}
        }
        let size = variant_size(self.arch());
        let _ = self.memory.write(address, &vec![0u8; size as usize]);
    }

    /// Write `vt` plus payload at `address` (the variant is zeroed first).
    fn write_variant(&mut self, address: u64, vt: u16, value: &VariantValue) -> u64 {
        self.variant_clear_at(address);
        let at = address + VALUE_OFFSET;
        let ok = match value {
            VariantValue::Empty | VariantValue::Null | VariantValue::Other => true,
            VariantValue::I1(v) => self.memory.write_u8(at, *v as u8).is_ok(),
            VariantValue::I2(v) => self.memory.write_u16(at, *v as u16).is_ok(),
            VariantValue::I4(v) => self.memory.write_u32(at, *v as u32).is_ok(),
            VariantValue::I8(v) => self.memory.write_u64(at, *v as u64).is_ok(),
            VariantValue::Ui1(v) => self.memory.write_u8(at, *v).is_ok(),
            VariantValue::Ui2(v) => self.memory.write_u16(at, *v).is_ok(),
            VariantValue::Ui4(v) => self.memory.write_u32(at, *v).is_ok(),
            VariantValue::Ui8(v) => self.memory.write_u64(at, *v).is_ok(),
            VariantValue::R4(v) => self.memory.write_u32(at, v.to_bits()).is_ok(),
            VariantValue::R8(v) => self.memory.write_u64(at, v.to_bits()).is_ok(),
            VariantValue::Bool(v) => self
                .memory
                .write_u16(at, if *v { 0xffff } else { 0 })
                .is_ok(),
            VariantValue::Error(v) => self.memory.write_u32(at, *v).is_ok(),
            VariantValue::FileTime(v) => self.memory.write_u64(at, *v).is_ok(),
            VariantValue::Bstr(units) => {
                let ptr = self.alloc_bstr(units);
                self.ole_write_ptr(at, ptr);
                ptr != 0
            }
            VariantValue::Str(bytes) => {
                let ptr = self.alloc_ansi(bytes);
                self.ole_write_ptr(at, ptr);
                ptr != 0
            }
            VariantValue::WStr(units) => {
                let ptr = self.alloc_wide(units);
                self.ole_write_ptr(at, ptr);
                ptr != 0
            }
        };
        if !ok {
            self.variant_clear_at(address);
            return E_OUTOFMEMORY;
        }
        let _ = self.memory.write_u16(address, vt);
        S_OK
    }
}

// ----- conversion --------------------------------------------------------

fn int_value(value: &VariantValue) -> Option<i128> {
    match value {
        VariantValue::I1(v) => Some(i128::from(*v)),
        VariantValue::I2(v) => Some(i128::from(*v)),
        VariantValue::I4(v) => Some(i128::from(*v)),
        VariantValue::I8(v) => Some(i128::from(*v)),
        VariantValue::Ui1(v) => Some(i128::from(*v)),
        VariantValue::Ui2(v) => Some(i128::from(*v)),
        VariantValue::Ui4(v) => Some(i128::from(*v)),
        VariantValue::Ui8(v) => Some(i128::from(*v)),
        VariantValue::Bool(v) => Some(if *v { -1 } else { 0 }),
        VariantValue::R4(v) => Some(f64::from(*v).round_ties_even() as i128),
        VariantValue::R8(v) => Some(v.round_ties_even() as i128),
        VariantValue::Bstr(units) => String::from_utf16_lossy(units)
            .trim()
            .parse::<i128>()
            .ok()
            .or_else(|| {
                String::from_utf16_lossy(units)
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .map(|v| v.round_ties_even() as i128)
            }),
        _ => None,
    }
}

fn float_value(value: &VariantValue) -> Option<f64> {
    match value {
        VariantValue::R4(v) => Some(f64::from(*v)),
        VariantValue::R8(v) => Some(*v),
        VariantValue::Bstr(units) => String::from_utf16_lossy(units).trim().parse().ok(),
        other => int_value(other).map(|v| v as f64),
    }
}

fn bool_value(value: &VariantValue) -> Option<bool> {
    match value {
        VariantValue::Bool(v) => Some(*v),
        VariantValue::Bstr(units) => {
            let text = String::from_utf16_lossy(units);
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("true") {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                trimmed.parse::<i64>().ok().map(|v| v != 0)
            }
        }
        other => int_value(other).map(|v| v != 0),
    }
}

fn format_value(value: &VariantValue, alpha_bool: bool) -> Option<String> {
    Some(match value {
        VariantValue::Empty | VariantValue::Null => String::new(),
        VariantValue::I1(v) => v.to_string(),
        VariantValue::I2(v) => v.to_string(),
        VariantValue::I4(v) => v.to_string(),
        VariantValue::I8(v) => v.to_string(),
        VariantValue::Ui1(v) => v.to_string(),
        VariantValue::Ui2(v) => v.to_string(),
        VariantValue::Ui4(v) => v.to_string(),
        VariantValue::Ui8(v) => v.to_string(),
        VariantValue::R4(v) => format!("{v}"),
        VariantValue::R8(v) => format!("{v}"),
        VariantValue::Bool(v) => {
            if alpha_bool {
                if *v { "True".into() } else { "False".into() }
            } else if *v {
                "-1".into()
            } else {
                "0".into()
            }
        }
        VariantValue::Bstr(units) => String::from_utf16_lossy(units),
        VariantValue::WStr(units) => String::from_utf16_lossy(units),
        VariantValue::Str(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        VariantValue::Error(code) => code.to_string(),
        VariantValue::FileTime(_) | VariantValue::Other => return None,
    })
}

/// Convert a decoded value to `target`, mirroring `VariantChangeType`'s
/// documented failure codes.
pub fn convert_value(
    value: &VariantValue,
    target: u16,
    alpha_bool: bool,
) -> Result<VariantValue, u64> {
    let int_in = |min: i128, max: i128| -> Result<i128, u64> {
        let v = int_value(value).ok_or(DISP_E_TYPEMISMATCH)?;
        if v < min || v > max {
            Err(DISP_E_OVERFLOW)
        } else {
            Ok(v)
        }
    };
    Ok(match target {
        VT_EMPTY => VariantValue::Empty,
        VT_NULL => VariantValue::Null,
        VT_I1 => VariantValue::I1(int_in(i128::from(i8::MIN), i128::from(i8::MAX))? as i8),
        VT_I2 => VariantValue::I2(int_in(i128::from(i16::MIN), i128::from(i16::MAX))? as i16),
        VT_I4 | VT_INT => VariantValue::I4(int_in(i128::from(i32::MIN), i128::from(i32::MAX))? as i32),
        VT_I8 => VariantValue::I8(int_in(i128::from(i64::MIN), i128::from(i64::MAX))? as i64),
        VT_UI1 => VariantValue::Ui1(int_in(0, i128::from(u8::MAX))? as u8),
        VT_UI2 => VariantValue::Ui2(int_in(0, i128::from(u16::MAX))? as u16),
        VT_UI4 | VT_UINT => VariantValue::Ui4(int_in(0, i128::from(u32::MAX))? as u32),
        VT_UI8 => VariantValue::Ui8(int_in(0, i128::from(u64::MAX))? as u64),
        VT_R4 => VariantValue::R4(float_value(value).ok_or(DISP_E_TYPEMISMATCH)? as f32),
        VT_R8 => VariantValue::R8(float_value(value).ok_or(DISP_E_TYPEMISMATCH)?),
        VT_BOOL => VariantValue::Bool(bool_value(value).ok_or(DISP_E_TYPEMISMATCH)?),
        VT_BSTR => {
            let text = format_value(value, alpha_bool).ok_or(DISP_E_TYPEMISMATCH)?;
            VariantValue::Bstr(text.encode_utf16().collect())
        }
        VT_LPWSTR => {
            let text = format_value(value, alpha_bool).ok_or(DISP_E_TYPEMISMATCH)?;
            VariantValue::WStr(text.encode_utf16().collect())
        }
        VT_LPSTR => {
            let text = format_value(value, alpha_bool).ok_or(DISP_E_TYPEMISMATCH)?;
            VariantValue::Str(text.into_bytes())
        }
        VT_ERROR => VariantValue::Error(int_in(0, i128::from(u32::MAX))? as u32),
        _ => return Err(DISP_E_BADVARTYPE),
    })
}

fn wide_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

impl Win32 {
    /// `VariantChangeType(pvarDest, pvarSrc, wFlags, vt)` with real
    /// conversions between the numeric, boolean, BSTR and string types.
    pub(crate) fn variant_change_type_convert(&mut self, args: &[u64]) -> u64 {
        let dest = arg(args, 0);
        let src = arg(args, 1);
        let flags = arg(args, 2) as u32;
        let target = arg(args, 3) as u16;
        if dest == 0 || src == 0 {
            return E_INVALIDARG;
        }
        let Some((source_type, source_value)) =
            read_variant(&self.memory, self.arch(), src)
        else {
            return E_INVALIDARG;
        };
        if source_value == VariantValue::Other && target != source_type {
            return DISP_E_BADVARTYPE;
        }
        if dest != src {
            self.variant_clear_at(dest);
        }
        if target == VT_EMPTY {
            self.variant_clear_at(dest);
            return S_OK;
        }
        if source_type == target {
            if source_value == VariantValue::Other {
                // Unknown payload: preserve the raw bytes rather than
                // silently dropping a pointer.
                if dest != src {
                    let size = variant_size(self.arch());
                    let mut bytes = vec![0u8; size as usize];
                    let _ = self.memory.read(src, &mut bytes);
                    let _ = self.memory.write(dest, &bytes);
                }
                return S_OK;
            }
            return self.write_variant(dest, target, &source_value);
        }
        match convert_value(&source_value, target, flags & 2 != 0) {
            Ok(value) => self.write_variant(dest, target, &value),
            Err(code) => code,
        }
    }

    /// `VariantClear(pvarg)`.
    pub(crate) fn variant_clear_value(&mut self, args: &[u64]) -> u64 {
        self.variant_clear_at(arg(args, 0));
        S_OK
    }

    /// `GetErrorInfo(dwReserved, pperrinfo)` over the per-thread error-info
    /// state. Returns `S_OK` when an object was stored, `S_FALSE` otherwise.
    pub(crate) fn get_error_info(&mut self, args: &[u64]) -> u64 {
        if arg(args, 0) != 0 {
            return E_INVALIDARG;
        }
        let out = arg(args, 1);
        let tid = self.threads.current_id();
        let stored = self.ole.error_info.remove(&tid);
        if out != 0 {
            self.ole_write_ptr(out, stored.unwrap_or(0));
        }
        match stored {
            Some(_) => S_OK,
            None => S_FALSE,
        }
    }

    /// `SetErrorInfo(dwReserved, perrinfo)`. The guest `IErrorInfo` pointer
    /// is kept per thread and handed back by `GetErrorInfo`; COM reference
    /// counting on it stays with the guest.
    pub(crate) fn set_error_info(&mut self, args: &[u64]) -> u64 {
        if arg(args, 0) != 0 {
            return E_INVALIDARG;
        }
        let info = arg(args, 1);
        let tid = self.threads.current_id();
        if info == 0 {
            self.ole.error_info.remove(&tid);
        } else {
            self.ole.error_info.insert(tid, info);
        }
        S_OK
    }

    /// `PropVariantClear(pvar)`.
    pub(crate) fn prop_variant_clear(&mut self, args: &[u64]) -> u64 {
        let address = arg(args, 0);
        if address == 0 {
            return E_INVALIDARG;
        }
        self.variant_clear_at(address);
        S_OK
    }

    /// `PropVariantCopy(pvarDest, pvarSrc)` - deep copy of the owned
    /// payloads (strings, blobs, vectors).
    pub(crate) fn prop_variant_copy(&mut self, args: &[u64]) -> u64 {
        let dest = arg(args, 0);
        let src = arg(args, 1);
        if dest == 0 || src == 0 {
            return E_INVALIDARG;
        }
        if dest == src {
            return S_OK;
        }
        let Some((vt, value)) = read_variant(&self.memory, self.arch(), src) else {
            return E_INVALIDARG;
        };
        let copied = match &value {
            VariantValue::Bstr(units) => VariantValue::Bstr(units.clone()),
            VariantValue::Str(bytes) => VariantValue::Str(bytes.clone()),
            VariantValue::WStr(units) => VariantValue::WStr(units.clone()),
            other => other.clone(),
        };
        self.variant_clear_at(dest);
        if vt == VT_CLSID {
            // A GUID pointer is copied through the task allocator.
            let source = self.ole_read_ptr(src + VALUE_OFFSET);
            if source != 0 {
                let mut bytes = [0u8; 16];
                if self.memory.read(source, &mut bytes).is_err() {
                    return E_INVALIDARG;
                }
                let copy = self.task_alloc(16);
                if copy == 0 {
                    return E_OUTOFMEMORY;
                }
                let _ = self.memory.write(copy, &bytes);
                let at = dest + VALUE_OFFSET;
                self.ole_write_ptr(at, copy);
            }
            let _ = self.memory.write_u16(dest, vt);
            return S_OK;
        }
        if vt == VT_BLOB || vt & 0x1000 != 0 {
            // Vector/blob: copy cElems + pElems.
            let count = self.memory.read_u32(src + VALUE_OFFSET).unwrap_or(0);
            let src_ptr_at = VALUE_OFFSET + self.arch().bytes() as u64;
            let data = self.ole_read_ptr(src + src_ptr_at);
            if data != 0 && count > 0 {
                let element = if vt & 0x1000 != 0 { vt & 0x0fff } else { VT_UI1 };
                let ptr_bytes = self.arch().bytes() as u64;
                // Complete element sizes (was: everything unlisted got
                // size 1 — truncated copies + shallow string vectors).
                let element_size = match element {
                    VT_UI1 | VT_I1 => 1,
                    VT_UI2 | VT_I2 | VT_BOOL => 2,
                    VT_UI4 | VT_I4 | VT_R4 | VT_ERROR | VT_INT | VT_UINT => 4,
                    VT_UI8 | VT_I8 | VT_R8 | VT_FILETIME | 6 => 8, // VT_CY = 6
                    VT_CLSID => 16,
                    VT_BSTR | VT_LPSTR | VT_LPWSTR => ptr_bytes,
                    _ => 1,
                };
                let length = u64::from(count) * element_size;
                if length > (1 << 24) {
                    return E_OUTOFMEMORY;
                }
                if element == VT_BSTR {
                    // Deep-copy each BSTR element (shallow pointer
                    // copies would double-own the strings).
                    let copy = self.task_alloc(length);
                    if copy == 0 {
                        return E_OUTOFMEMORY;
                    }
                    for i in 0..count {
                        let at = data + u64::from(i) * ptr_bytes;
                        let src_bstr = self.ole_read_ptr(at);
                        let units = read_bstr(&self.memory, src_bstr);
                        let copied_bstr = alloc_hstring(self, &units);
                        self.ole_write_ptr(copy + u64::from(i) * ptr_bytes, copied_bstr);
                    }
                    let _ = self.memory.write_u32(dest + VALUE_OFFSET, count);
                    self.ole_write_ptr(dest + src_ptr_at, copy);
                } else {
                    let mut bytes = vec![0u8; length as usize];
                    if self.memory.read(data, &mut bytes).is_err() {
                        return E_INVALIDARG;
                    }
                    let copy = self.task_alloc(bytes.len() as u64);
                    if copy == 0 {
                        return E_OUTOFMEMORY;
                    }
                    let _ = self.memory.write(copy, &bytes);
                    let _ = self.memory.write_u32(dest + VALUE_OFFSET, count);
                    self.ole_write_ptr(dest + src_ptr_at, copy);
                }
            }
            let _ = self.memory.write_u16(dest, vt);
            return S_OK;
        }
        self.write_variant(dest, vt, &copied)
    }

    /// `PropVariantToString(propvar, psz, cch)`.
    pub(crate) fn prop_variant_to_string(&mut self, args: &[u64]) -> u64 {
        let src = arg(args, 0);
        let out = arg(args, 1);
        let cch = arg(args, 2);
        if src == 0 || out == 0 || cch == 0 {
            return E_INVALIDARG;
        }
        let Some((_, value)) = read_variant(&self.memory, self.arch(), src) else {
            return E_INVALIDARG;
        };
        let Some(text) = format_value(&value, false) else {
            return DISP_E_TYPEMISMATCH;
        };
        let units = wide_units(&text);
        if units.len() as u64 + 1 > cch {
            for (i, unit) in units.iter().take(cch.saturating_sub(1) as usize).enumerate() {
                let _ = self.memory.write_u16(out + i as u64 * 2, *unit);
            }
            let _ = self.memory.write_u16(out + cch.saturating_sub(1) * 2, 0);
            return STRSAFE_E_INSUFFICIENT_BUFFER;
        }
        for (i, unit) in units.iter().enumerate() {
            let _ = self.memory.write_u16(out + i as u64 * 2, *unit);
        }
        let _ = self.memory.write_u16(out + units.len() as u64 * 2, 0);
        S_OK
    }

    /// `SafeArrayAccessData(psa, ppvData)`: hand back the element block.
    pub(crate) fn safe_array_access_data(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        let out = arg(args, 1);
        if descriptor == 0 || out == 0 {
            return E_INVALIDARG;
        }
        // SAFEARRAY layout: cbElements @4, pvData @16 (x64) / @12 (x86).
        let data_off = if self.ole_is_x64() { 16 } else { 12 };
        let data = self.ole_read_ptr(descriptor + data_off);
        self.ole_write_ptr(out, data);
        S_OK
    }

    /// `SafeArrayUnaccessData(psa)`.
    pub(crate) fn safe_array_unaccess_data(&mut self, args: &[u64]) -> u64 {
        if arg(args, 0) == 0 {
            return E_INVALIDARG;
        }
        S_OK
    }

    /// `ProgIDFromCLSID(clsid, lpprogid)`: look the class up in the
    /// sandboxed registry (`HKCR\CLSID\{...}\ProgID`), allocate the wide
    /// string with the COM task allocator, and report
    /// `REGDB_E_CLASSNOTREG` when the class is unknown.
    pub(crate) fn prog_id_from_clsid(&mut self, args: &[u64]) -> u64 {
        let clsid = arg(args, 0);
        let out = arg(args, 1);
        if clsid == 0 || out == 0 {
            return E_INVALIDARG;
        }
        self.ole_write_ptr(out, 0);
        let mut bytes = [0u8; 16];
        if self.memory.read(clsid, &mut bytes).is_err() {
            return E_INVALIDARG;
        }
        let d1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let d2 = u16::from_le_bytes([bytes[4], bytes[5]]);
        let d3 = u16::from_le_bytes([bytes[6], bytes[7]]);
        let guid = format!(
            "{{{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        );
        for hive in ["HKEY_CLASSES_ROOT", "HKEY_LOCAL_MACHINE\\Software\\Classes"] {
            let path = format!("{hive}\\CLSID\\{guid}\\ProgID");
            if let Ok(value) = self.registry.get_value(&path, "") {
                if let Some(prog_id) = value.as_sz() {
                    let units = wide_units(&prog_id);
                    let block = self.alloc_wide(&units);
                    if block == 0 {
                        return E_OUTOFMEMORY;
                    }
                    self.ole_write_ptr(out, block);
                    return S_OK;
                }
            }
        }
        REGDB_E_CLASSNOTREG
    }

    /// `CoGetApartmentType(pAptType, pAptQualifier)`: the runtime has no
    /// apartment model of its own, so it reports a single-threaded
    /// apartment with no qualifier.
    pub(crate) fn co_get_apartment_type(&mut self, args: &[u64]) -> u64 {
        if arg(args, 0) != 0 {
            let _ = self.memory.write_u32(arg(args, 0), 0); // APTTYPE_STA
        }
        if arg(args, 1) != 0 {
            let _ = self.memory.write_u32(arg(args, 1), 0); // APTTYPEQUALIFIER_NONE
        }
        S_OK
    }

    /// `CoSetProxyBlanket`: a no-op because every COM object is in-process
    /// and used directly (no proxy is ever created).
    pub(crate) fn co_set_proxy_blanket(&mut self, _args: &[u64]) -> u64 {
        S_OK
    }

    /// `CoCreateFreeThreadedMarshaler(punkOuter, ppunkMarshal)`: no generic
    /// marshaler object exists in this runtime.
    pub(crate) fn co_create_free_threaded_marshaler(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) != 0 {
            let _ = self.ole_write_ptr(arg(args, 1), 0);
        }
        E_NOTIMPL
    }

    /// `CoGetObjectContext(riid, ppv)`: no COM+ object context exists.
    pub(crate) fn co_get_object_context(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) != 0 {
            let _ = self.ole_write_ptr(arg(args, 1), 0);
        }
        E_NOINTERFACE
    }

    /// `CoRegisterInitializeSpy(pUnk, puliCookie)`: spies are not modelled.
    pub(crate) fn co_register_initialize_spy(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) != 0 {
            let _ = self.memory.write_u32(arg(args, 1), 0);
        }
        E_NOTIMPL
    }

    /// `CoRevokeInitializeSpy(uliCookie)`.
    pub(crate) fn co_revoke_initialize_spy(&mut self, _args: &[u64]) -> u64 {
        E_INVALIDARG
    }

    /// `RoGetAgileReference(options, riid, punk, ppAgileReference)`.
    pub(crate) fn ro_get_agile_reference(&mut self, args: &[u64]) -> u64 {
        if arg(args, 3) != 0 {
            let _ = self.ole_write_ptr(arg(args, 3), 0);
        }
        E_NOTIMPL
    }

    /// `OleCreatePropertyFrame(...)`: no OLE property UI is modelled.
    pub(crate) fn ole_create_property_frame(&mut self, _args: &[u64]) -> u64 {
        E_NOTIMPL
    }

    /// `CoGetClassObject(rclsid, dwClsContext, pvReserved, riid, ppv)`.
    /// Registered classes are instantiated directly (the runtime has no
    /// separate class-factory objects); `riid` is accepted and ignored.
    pub(crate) fn co_get_class_object(&mut self, args: &[u64]) -> u64 {
        let clsid = arg(args, 0);
        let out = arg(args, 4);
        if clsid == 0 || out == 0 {
            return E_INVALIDARG;
        }
        self.ole_write_ptr(out, 0);
        let mut com = std::mem::take(&mut self.com);
        let result = com.create_instance(self, clsid, out);
        self.com = com;
        result
    }
}

/// `E_OUTOFMEMORY`.
const E_OUTOFMEMORY: u64 = 0x8007_000E;

fn prog_id_from_clsid(w: &mut Win32, args: &[u64]) -> u64 {
    w.prog_id_from_clsid(args)
}

fn prop_variant_clear(w: &mut Win32, args: &[u64]) -> u64 {
    w.prop_variant_clear(args)
}

fn prop_variant_copy(w: &mut Win32, args: &[u64]) -> u64 {
    w.prop_variant_copy(args)
}

fn prop_variant_to_string(w: &mut Win32, args: &[u64]) -> u64 {
    w.prop_variant_to_string(args)
}

fn safe_array_access_data(w: &mut Win32, args: &[u64]) -> u64 {
    w.safe_array_access_data(args)
}

fn safe_array_unaccess_data(w: &mut Win32, args: &[u64]) -> u64 {
    w.safe_array_unaccess_data(args)
}

fn co_get_class_object(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_get_class_object(args)
}

fn co_get_apartment_type(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_get_apartment_type(args)
}

fn co_set_proxy_blanket(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_set_proxy_blanket(args)
}

fn co_create_free_threaded_marshaler(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_create_free_threaded_marshaler(args)
}

fn co_get_object_context(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_get_object_context(args)
}

fn co_register_initialize_spy(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_register_initialize_spy(args)
}

fn co_revoke_initialize_spy(w: &mut Win32, args: &[u64]) -> u64 {
    w.co_revoke_initialize_spy(args)
}

fn ro_get_agile_reference(w: &mut Win32, args: &[u64]) -> u64 {
    w.ro_get_agile_reference(args)
}

fn ole_create_property_frame(w: &mut Win32, args: &[u64]) -> u64 {
    w.ole_create_property_frame(args)
}

fn clsid_from_string(w: &mut Win32, args: &[u64]) -> u64 {
    w.iid_from_string(args)
}

/// `RoInitialize(dwInitType)`: always succeeds in the model.
fn ro_initialize(_w: &mut Win32, _args: &[u64]) -> u64 {
    0 // S_OK
}

/// `RoUninitialize()`.
fn ro_uninitialize(_w: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn ro_fail_no_class(w: &mut Win32, out: u64) -> u64 {
    if out != 0 {
        let _ = if w.arch() == nexarch_common::GuestArch::X64 {
            w.memory.write_u64(out, 0)
        } else {
            w.memory.write_u32(out, 0)
        };
    }
    0x8004_0154 // REGDB_E_CLASSNOTREG
}

/// `RoActivateInstance(classId, &instance)`: no activatable classes exist.
fn ro_activate_instance(w: &mut Win32, args: &[u64]) -> u64 {
    ro_fail_no_class(w, arg(args, 1))
}

/// `RoGetActivationFactory(classId, iid, &factory)`.
fn ro_get_activation_factory(w: &mut Win32, args: &[u64]) -> u64 {
    ro_fail_no_class(w, arg(args, 2))
}

fn hstring_parts(w: &Win32, handle: u64) -> (u64, u32) {
    if handle == 0 {
        return (0, 0);
    }
    let len = w.memory.read_u32(handle).unwrap_or(0);
    let data = if w.arch() == nexarch_common::GuestArch::X64 {
        w.memory.read_u64(handle + 8).unwrap_or(0)
    } else {
        u64::from(w.memory.read_u32(handle + 4).unwrap_or(0))
    };
    (data, len)
}

fn hstring_units(w: &Win32, handle: u64) -> Vec<u16> {
    let (data, len) = hstring_parts(w, handle);
    if data == 0 {
        return Vec::new();
    }
    (0..len)
        .map(|i| w.memory.read_u16(data + u64::from(i) * 2).unwrap_or(0))
        .collect()
}

fn alloc_hstring(w: &mut Win32, units: &[u16]) -> u64 {
    use nexarch_common::Protect;
    let data = match w.memory.allocate(units.len() as u64 * 2 + 2, Protect::ReadWrite) {
        Ok(at) => at,
        Err(_) => return 0,
    };
    for (i, unit) in units.iter().enumerate() {
        let _ = w.memory.write_u16(data + i as u64 * 2, *unit);
    }
    let _ = w.memory.write_u16(data + units.len() as u64 * 2, 0);
    let header = match w.memory.allocate(16, Protect::ReadWrite) {
        Ok(at) => at,
        Err(_) => return 0,
    };
    let _ = w.memory.write_u32(header, units.len() as u32);
    let _ = if w.arch() == nexarch_common::GuestArch::X64 {
        w.memory.write_u64(header + 8, data)
    } else {
        w.memory.write_u32(header + 4, data as u32)
    };
    header
}

fn write_out_ptr(w: &mut Win32, at: u64, value: u64) -> bool {
    if at == 0 {
        return false;
    }
    let _ = if w.arch() == nexarch_common::GuestArch::X64 {
        w.memory.write_u64(at, value)
    } else {
        w.memory.write_u32(at, value as u32)
    };
    true
}

/// `WindowsCreateString(src, length, &out)`.
fn windows_create_string(w: &mut Win32, args: &[u64]) -> u64 {
    let src = arg(args, 0);
    let len = arg(args, 1) as usize;
    let out = arg(args, 2);
    if out == 0 || (src == 0 && len > 0) || len as u64 > MAX_GUEST_STRING_UNITS {
        return 0x8007_0057;
    }
    let units: Vec<u16> = (0..len)
        .map(|i| w.memory.read_u16(src + i as u64 * 2).unwrap_or(0))
        .collect();
    let handle = alloc_hstring(w, &units);
    if handle == 0 {
        return 0x8007_0057;
    }
    write_out_ptr(w, out, handle);
    0
}

/// `WindowsGetStringRawBuffer(string, &length)`.
fn windows_get_string_raw_buffer(w: &mut Win32, args: &[u64]) -> u64 {
    let (data, len) = hstring_parts(w, arg(args, 0));
    if arg(args, 1) != 0 {
        let _ = w.memory.write_u32(arg(args, 1), len);
    }
    data
}

/// `WindowsDeleteString(string)`.
fn windows_delete_string(w: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if handle != 0 {
        let (data, _) = hstring_parts(w, handle);
        if data != 0 {
            let _ = w.memory.free(data);
        }
        let _ = w.memory.free(handle);
    }
    0
}

/// `WindowsDuplicateString(string, &out)`.
fn windows_duplicate_string(w: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return 0x8007_0057;
    }
    let units = hstring_units(w, arg(args, 0));
    let handle = alloc_hstring(w, &units);
    if handle == 0 {
        return 0x8007_0057;
    }
    write_out_ptr(w, out, handle);
    0
}

/// `WindowsCreateStringReference(src, length, header, &string)`.
fn windows_create_string_reference(w: &mut Win32, args: &[u64]) -> u64 {
    let header = arg(args, 2);
    let out = arg(args, 3);
    if header == 0 || out == 0 {
        return 0x8007_0057;
    }
    let _ = if w.arch() == nexarch_common::GuestArch::X64 {
        w.memory.write_u64(header, arg(args, 0))
    } else {
        w.memory.write_u32(header, arg(args, 0) as u32)
    };
    let len_at = header
        + if w.arch() == nexarch_common::GuestArch::X64 {
            8
        } else {
            4
        };
    let _ = w.memory.write_u32(len_at, arg(args, 1) as u32);
    write_out_ptr(w, out, header);
    0
}

/// `WindowsCompareStringOrdinal(string1, string2, &result)`.
fn windows_compare_string_ordinal(w: &mut Win32, args: &[u64]) -> u64 {
    let a = hstring_units(w, arg(args, 0));
    let b = hstring_units(w, arg(args, 1));
    let result: i32 = match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    if arg(args, 2) != 0 {
        let _ = w.memory.write_u32(arg(args, 2), result as u32);
    }
    0
}

/// Register the COM tail exports (idempotent).
pub fn register_ole_modules(win32: &mut Win32) {
    if win32.proc_address("ole32.dll", "ProgIDFromCLSID").is_some() {
        return;
    }
    let exports: &[(&str, &str, crate::api::NativeThunk)] = &[
        ("ole32.dll", "ProgIDFromCLSID", prog_id_from_clsid),
        ("ole32.dll", "CoGetClassObject", co_get_class_object),
        ("ole32.dll", "CoGetApartmentType", co_get_apartment_type),
        ("ole32.dll", "CoSetProxyBlanket", co_set_proxy_blanket),
        ("ole32.dll", "CoCreateFreeThreadedMarshaler", co_create_free_threaded_marshaler),
        ("ole32.dll", "CoGetObjectContext", co_get_object_context),
        ("ole32.dll", "CoRegisterInitializeSpy", co_register_initialize_spy),
        ("ole32.dll", "CoRevokeInitializeSpy", co_revoke_initialize_spy),
        ("ole32.dll", "RoGetAgileReference", ro_get_agile_reference),
        ("oleaut32.dll", "OleCreatePropertyFrame", ole_create_property_frame),
        ("ole32.dll", "CLSIDFromString", clsid_from_string),
        ("api-ms-win-core-com-l1-1-0.dll", "CLSIDFromString", clsid_from_string),
        ("combase.dll", "RoInitialize", ro_initialize),
        ("combase.dll", "RoUninitialize", ro_uninitialize),
        ("combase.dll", "RoActivateInstance", ro_activate_instance),
        ("combase.dll", "RoGetActivationFactory", ro_get_activation_factory),
        ("api-ms-win-core-winrt-l1-1-0.dll", "RoInitialize", ro_initialize),
        ("api-ms-win-core-winrt-l1-1-0.dll", "RoUninitialize", ro_uninitialize),
        ("api-ms-win-core-winrt-l1-1-0.dll", "RoActivateInstance", ro_activate_instance),
        (
            "api-ms-win-core-winrt-l1-1-0.dll",
            "RoGetActivationFactory",
            ro_get_activation_factory,
        ),
        ("combase.dll", "WindowsCreateString", windows_create_string),
        ("combase.dll", "WindowsGetStringRawBuffer", windows_get_string_raw_buffer),
        ("combase.dll", "WindowsDeleteString", windows_delete_string),
        ("combase.dll", "WindowsDuplicateString", windows_duplicate_string),
        (
            "combase.dll",
            "WindowsCreateStringReference",
            windows_create_string_reference,
        ),
        (
            "combase.dll",
            "WindowsCompareStringOrdinal",
            windows_compare_string_ordinal,
        ),
        (
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "WindowsCreateString",
            windows_create_string,
        ),
        (
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "WindowsGetStringRawBuffer",
            windows_get_string_raw_buffer,
        ),
        (
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "WindowsDeleteString",
            windows_delete_string,
        ),
        (
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "WindowsDuplicateString",
            windows_duplicate_string,
        ),
        (
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "WindowsCreateStringReference",
            windows_create_string_reference,
        ),
        (
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "WindowsCompareStringOrdinal",
            windows_compare_string_ordinal,
        ),
        ("ole32.dll", "PropVariantClear", prop_variant_clear),
        ("ole32.dll", "PropVariantCopy", prop_variant_copy),
        ("propsys.dll", "PropVariantClear", prop_variant_clear),
        ("propsys.dll", "PropVariantCopy", prop_variant_copy),
        ("propsys.dll", "PropVariantToString", prop_variant_to_string),
        ("oleaut32.dll", "SafeArrayAccessData", safe_array_access_data),
        ("oleaut32.dll", "SafeArrayUnaccessData", safe_array_unaccess_data),
    ];
    for &(module, name, thunk) in exports {
        let _ = win32.register_native_export(module, name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    fn allocate(w: &mut Win32, size: u64) -> u64 {
        w.memory.allocate(size, Protect::ReadWrite).unwrap()
    }

    #[test]
    fn variant_i4_to_r8_and_bstr() {
        let mut w = Win32::new();
        let src = allocate(&mut w, 0x20);
        let dst = allocate(&mut w, 0x20);
        w.memory.write_u16(src, VT_I4).unwrap();
        w.memory.write_u32(src + 8, 42).unwrap();
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_R8)]), S_OK);
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_R8);
        assert_eq!(f64::from_bits(w.memory.read_u64(dst + 8).unwrap()), 42.0);
        // I4 -> BSTR produces the decimal text.
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_BSTR)]), S_OK);
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_BSTR);
        let bstr = w.memory.read_u64(dst + 8).unwrap();
        assert_eq!(read_bstr(&w.memory, bstr), wide_units("42"));
        // Clearing frees the BSTR.
        assert_eq!(w.variant_clear_value(&[dst]), S_OK);
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_EMPTY);
        assert_eq!(w.memory.read_u64(dst + 8).unwrap(), 0);
    }

    #[test]
    fn variant_bstr_parses_and_round_trips() {
        let mut w = Win32::new();
        let src = allocate(&mut w, 0x20);
        let dst = allocate(&mut w, 0x20);
        let bstr = w.alloc_bstr(&wide_units("123"));
        w.memory.write_u16(src, VT_BSTR).unwrap();
        w.memory.write_u64(src + 8, bstr).unwrap();
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_I4)]), S_OK);
        assert_eq!(w.memory.read_u32(dst + 8).unwrap(), 123);
        // A non-numeric string is a type mismatch.
        let bad = w.alloc_bstr(&wide_units("nope"));
        w.memory.write_u64(src + 8, bad).unwrap();
        assert_eq!(
            w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_I4)]),
            DISP_E_TYPEMISMATCH
        );
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_EMPTY);
        // BOOL -> BSTR uses the "-1"/"0" form unless VARIANT_ALPHABOOL.
        w.memory.write_u16(src, VT_BOOL).unwrap();
        w.memory.write_u16(src + 8, 0xffff).unwrap();
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_BSTR)]), S_OK);
        let text = w.memory.read_u64(dst + 8).unwrap();
        assert_eq!(read_bstr(&w.memory, text), wide_units("-1"));
        assert_eq!(
            w.variant_change_type_convert(&[dst, src, 2, u64::from(VT_BSTR)]),
            S_OK
        );
        let text = w.memory.read_u64(dst + 8).unwrap();
        assert_eq!(read_bstr(&w.memory, text), wide_units("True"));
    }

    #[test]
    fn variant_overflow_and_widths() {
        let mut w = Win32::new();
        let src = allocate(&mut w, 0x20);
        let dst = allocate(&mut w, 0x20);
        w.memory.write_u16(src, VT_I4).unwrap();
        w.memory.write_u32(src + 8, 70_000).unwrap();
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_I2)]), DISP_E_OVERFLOW);
        // In place (dest == src) conversion keeps working.
        assert_eq!(w.variant_change_type_convert(&[src, src, 0, u64::from(VT_UI4)]), S_OK);
        assert_eq!(w.memory.read_u16(src).unwrap(), VT_UI4);
        assert_eq!(w.memory.read_u32(src + 8).unwrap(), 70_000);
    }

    #[test]
    fn variant_layout_follows_guest_width() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let src = allocate(&mut w, 0x10);
        let dst = allocate(&mut w, 0x10);
        w.memory.write_u16(src, VT_I2).unwrap();
        w.memory.write_u16(src + 8, 7).unwrap();
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_I4)]), S_OK);
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_I4);
        assert_eq!(w.memory.read_u32(dst + 8).unwrap(), 7);
        // The x86 VARIANT is 16 bytes: clearing only touches [0, 16).
        w.memory.write_u32(dst + 16, 0xdead_beef).unwrap();
        assert_eq!(w.variant_clear_value(&[dst]), S_OK);
        assert_eq!(w.memory.read_u32(dst + 16).unwrap(), 0xdead_beef);
        // BSTR payloads are 32-bit pointers on x86.
        w.memory.write_u16(src, VT_I4).unwrap();
        w.memory.write_u32(src + 8, 5).unwrap();
        assert_eq!(w.variant_change_type_convert(&[dst, src, 0, u64::from(VT_BSTR)]), S_OK);
        let bstr = u64::from(w.memory.read_u32(dst + 8).unwrap());
        assert_ne!(bstr, 0);
        assert_eq!(read_bstr(&w.memory, bstr), wide_units("5"));
        assert_eq!(w.variant_clear_value(&[dst]), S_OK);
    }

    #[test]
    fn error_info_pointer_width_x86() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let out = allocate(&mut w, 4);
        assert_eq!(w.set_error_info(&[0, 0x1234_5678]), S_OK);
        assert_eq!(w.get_error_info(&[0, out]), S_OK);
        assert_eq!(w.memory.read_u32(out).unwrap(), 0x1234_5678);
    }

    #[test]
    fn error_info_is_per_thread_and_consumed() {
        let mut w = Win32::new();
        let out = allocate(&mut w, 8);
        w.memory.write_u64(out, 0xdead).unwrap();
        assert_eq!(w.get_error_info(&[0, out]), S_FALSE);
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
        assert_eq!(w.set_error_info(&[0, 0x1234_5678]), S_OK);
        assert_eq!(w.get_error_info(&[0, out]), S_OK);
        assert_eq!(w.memory.read_u64(out).unwrap(), 0x1234_5678);
        // Consumed: a second call reports no info.
        assert_eq!(w.get_error_info(&[0, out]), S_FALSE);
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
        // Clearing.
        assert_eq!(w.set_error_info(&[0, 0x99]), S_OK);
        assert_eq!(w.set_error_info(&[0, 0]), S_OK);
        assert_eq!(w.get_error_info(&[0, out]), S_FALSE);
        // Reserved argument must be zero.
        assert_eq!(w.get_error_info(&[1, out]), E_INVALIDARG);
    }

    #[test]
    fn prop_variant_copy_is_deep() {
        let mut w = Win32::new();
        let src = allocate(&mut w, 0x18);
        let dst = allocate(&mut w, 0x18);
        let text = w.alloc_wide(&wide_units("hello"));
        w.memory.write_u16(src, VT_LPWSTR).unwrap();
        w.memory.write_u64(src + 8, text).unwrap();
        assert_eq!(w.prop_variant_copy(&[dst, src]), S_OK);
        let copied = w.memory.read_u64(dst + 8).unwrap();
        assert_ne!(copied, text);
        assert_eq!(read_wide_string(&w.memory, copied, 32), wide_units("hello"));
        // Clearing the copy leaves the source untouched.
        assert_eq!(w.prop_variant_clear(&[dst]), S_OK);
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_EMPTY);
        assert_eq!(read_wide_string(&w.memory, text, 32), wide_units("hello"));
        assert_eq!(w.prop_variant_clear(&[src]), S_OK);
    }

    #[test]
    fn prop_variant_to_string_formats_scalars() {
        let mut w = Win32::new();
        let src = allocate(&mut w, 0x18);
        let out = allocate(&mut w, 0x40);
        w.memory.write_u16(src, VT_I4).unwrap();
        w.memory.write_u32(src + 8, 41).unwrap();
        assert_eq!(w.prop_variant_to_string(&[src, out, 32]), S_OK);
        assert_eq!(read_wide_string(&w.memory, out, 32), wide_units("41"));
        // Buffer too small: truncates, NUL-terminates, reports the error.
        assert_eq!(
            w.prop_variant_to_string(&[src, out, 2]),
            STRSAFE_E_INSUFFICIENT_BUFFER
        );
        assert_eq!(w.memory.read_u16(out).unwrap(), u16::from(b'4'));
        assert_eq!(w.memory.read_u16(out + 2).unwrap(), 0);
    }

    #[test]
    fn safe_array_access_data_returns_element_block() {
        let mut w = Win32::new();
        let bounds = allocate(&mut w, 0x10);
        w.memory.write_u32(bounds, 4).unwrap();
        let array = w.call(crate::api::ApiFn::SafeArrayCreate, &[u64::from(VT_UI1), 1, bounds]);
        assert_ne!(array, 0);
        let out = allocate(&mut w, 8);
        assert_eq!(w.safe_array_access_data(&[array, out]), S_OK);
        let data = w.memory.read_u64(out).unwrap();
        assert_ne!(data, 0);
        assert_eq!(w.safe_array_unaccess_data(&[array]), S_OK);
        assert_eq!(w.safe_array_unaccess_data(&[0]), E_INVALIDARG);
        assert_eq!(w.call(crate::api::ApiFn::SafeArrayDestroy, &[array]), 0);
    }

    #[test]
    fn prog_id_from_clsid_consults_the_registry() {
        let mut w = Win32::new();
        let clsid = allocate(&mut w, 16);
        // {12345678-9ABC-DEF0-1122-334455667788}
        w.memory
            .write(
                clsid,
                &[
                    0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x11, 0x22, 0x33, 0x44, 0x55,
                    0x66, 0x77, 0x88,
                ],
            )
            .unwrap();
        let out = allocate(&mut w, 8);
        assert_eq!(w.prog_id_from_clsid(&[clsid, out]), REGDB_E_CLASSNOTREG);
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
        // Register the ProgID like an installer would.
        let path = "HKEY_CLASSES_ROOT\\CLSID\\{12345678-9ABC-DEF0-1122-334455667788}\\ProgID";
        w.registry.create_key_path(path).unwrap();
        w.registry
            .set_value(path, "", crate::registry::RegValue::sz("Test.Class.1"))
            .unwrap();
        assert_eq!(w.prog_id_from_clsid(&[clsid, out]), S_OK);
        let text = w.memory.read_u64(out).unwrap();
        assert_eq!(read_wide_string(&w.memory, text, 64), wide_units("Test.Class.1"));
    }

    #[test]
    fn ole_exports_dispatch_by_name() {
        let mut w = Win32::new();
        assert_eq!(
            w.dispatch("ole32.dll", "PropVariantClear", &[0]),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            w.dispatch("oleaut32.dll", "SafeArrayUnaccessData", &[0]),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            w.dispatch("propsys.dll", "PropVariantToString", &[0, 0, 0]),
            Some(E_INVALIDARG)
        );
    }

    #[test]
    fn apartment_type_and_class_object() {
        let mut w = Win32::new();
        let apt = allocate(&mut w, 4);
        let qualifier = allocate(&mut w, 4);
        w.memory.write_u32(apt, 0xdead).unwrap();
        assert_eq!(
            w.dispatch("ole32.dll", "CoGetApartmentType", &[apt, qualifier]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u32(apt).unwrap(), 0); // APTTYPE_STA
        assert_eq!(w.memory.read_u32(qualifier).unwrap(), 0);
        // A registered D3D11 class is instantiated by CoGetClassObject.
        let clsid = allocate(&mut w, 16);
        w.memory.write(clsid, b"NEX-D3D11-DEV\0\0\0").unwrap();
        let iid = allocate(&mut w, 16);
        let out = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch("ole32.dll", "CoGetClassObject", &[clsid, 7, 0, iid, out]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u64(out).unwrap(), 0);
        // An unknown class reports REGDB_E_CLASSNOTREG.
        w.memory.write(clsid, &[0xff; 16]).unwrap();
        assert_eq!(
            w.dispatch("ole32.dll", "CoGetClassObject", &[clsid, 7, 0, iid, out]),
            Some(REGDB_E_CLASSNOTREG)
        );
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
    }

    #[test]
    fn prop_variant_x86_layout_uses_32_bit_pointers_and_16_bytes() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let src = allocate(&mut w, 0x10);
        let dst = allocate(&mut w, 0x10);
        let text = w.alloc_wide(&wide_units("hi"));
        w.memory.write_u16(src, VT_LPWSTR).unwrap();
        w.memory.write_u32(src + 8, text as u32).unwrap();
        assert_eq!(w.prop_variant_copy(&[dst, src]), S_OK);
        // The copy owns a fresh 32-bit string pointer.
        let copied = u64::from(w.memory.read_u32(dst + 8).unwrap());
        assert_ne!(copied, text);
        assert_eq!(read_wide_string(&w.memory, copied, 8), wide_units("hi"));
        // The x86 PROPVARIANT is 16 bytes: clearing stops at the boundary.
        w.memory.write_u32(dst + 16, 0xdead_beef).unwrap();
        assert_eq!(w.prop_variant_clear(&[dst]), S_OK);
        assert_eq!(w.memory.read_u16(dst).unwrap(), VT_EMPTY);
        assert_eq!(w.memory.read_u32(dst + 16).unwrap(), 0xdead_beef);
        assert_eq!(w.prop_variant_clear(&[src]), S_OK);
    }

    #[test]
    fn safe_array_access_data_uses_x86_descriptor_layout() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let bounds = allocate(&mut w, 0x10);
        w.memory.write_u32(bounds, 4).unwrap();
        let array = w.call(crate::api::ApiFn::SafeArrayCreate, &[u64::from(VT_UI1), 1, bounds]);
        assert_ne!(array, 0);
        let out = allocate(&mut w, 4);
        assert_eq!(w.safe_array_access_data(&[array, out]), S_OK);
        let data = u64::from(w.memory.read_u32(out).unwrap());
        assert_ne!(data, 0);
        // The reported block is the descriptor's pvData at offset 12.
        assert_eq!(data, u64::from(w.memory.read_u32(array + 12).unwrap()));
        assert_eq!(w.safe_array_unaccess_data(&[array]), S_OK);
        assert_eq!(w.call(crate::api::ApiFn::SafeArrayDestroy, &[array]), 0);
    }
}
