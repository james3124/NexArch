//! Standardized ANSI ↔ Unicode (wide) conversion — the `string` API family.
//!
//! Guest APIs come in `A` (ANSI, byte strings) and `W` (wide, UTF-16)
//! flavours.  All conversions in the Win32 layer funnel through this module
//! so every API agrees on:
//!
//! * **Code pages.** `CP_UTF8` (65001) decodes bytes as UTF-8 with U+FFFD
//!   replacement for invalid sequences (matching the previous lossy
//!   behaviour of `MultiByteToWideChar`).  `CP_ACP` (0) decodes each byte as
//!   Windows-1252-ish Latin-1: bytes `0x00..=0x7F` are ASCII, `0xA0..=0xFF`
//!   map to U+00A0..U+00FF, and `0x80..=0x9F` use the printable Windows-1252
//!   punctuation table (undefined slots fall back to the C1 control code
//!   point).  Any other code page is `ERROR_INVALID_PARAMETER`.
//! * **Length modes.** `src_len == -1` means NUL-terminated input and the
//!   NUL is included in the output; `src_len > 0` is an explicit length with
//!   no NUL added; `src_len == 0` is invalid for conversion APIs.
//! * **Wide output** is true UTF-16: astral characters become surrogate
//!   pairs, lone surrogates in wide input become U+FFFD.
//! * **Buffer sizing.** A null destination (or non-positive capacity) is a
//!   sizing query returning the required unit count.  A too-small buffer
//!   fails with `ERROR_INSUFFICIENT_BUFFER` (reported by the caller).
//!
//! Guest-memory helpers ([`read_ansi_cstring`], [`read_wide_cstring`],
//! [`write_wide_bytes`], …) validate through the memory manager, so an
//! uncommitted / unterminated guest string fails the whole API call with a
//! precise error instead of reading host memory.

use nexarch_common::{GuestMemory, NexError, Result};

use crate::error_codes::{CP_ACP, CP_UTF8};
use crate::memory::WindowsMemory;

/// Maximum guest string length accepted by the string helpers.
pub const MAX_GUEST_STRING: usize = 16 * 1024;

/// Why a conversion failed (mapped to `GetLastError` by callers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionError {
    /// Unsupported code page.
    InvalidCodePage,
    /// Zero-length source where a length was required.
    ZeroLength,
}

impl ConversionError {
    /// Win32 `GetLastError` value for this failure.
    #[must_use]
    pub const fn last_error(&self) -> u32 {
        match self {
            Self::InvalidCodePage | Self::ZeroLength => crate::error_codes::ERROR_INVALID_PARAMETER,
        }
    }
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCodePage => f.write_str("unsupported code page"),
            Self::ZeroLength => f.write_str("zero-length conversion source"),
        }
    }
}

impl std::error::Error for ConversionError {}

/// Windows-1252 printable mapping for bytes `0x80..=0x9F` (index 0 = 0x80).
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

fn acp_byte_to_char(byte: u8) -> char {
    let unit = match byte {
        0x80..=0x9F => CP1252_HIGH[(byte - 0x80) as usize],
        _ => u16::from(byte),
    };
    char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')
}

/// Decode ANSI bytes under `code_page` into a Rust string (no NUL handling;
/// callers slice explicit lengths / strip terminators beforehand).
pub fn decode_ansi(code_page: u32, bytes: &[u8]) -> std::result::Result<String, ConversionError> {
    match code_page {
        CP_UTF8 => Ok(String::from_utf8_lossy(bytes).into_owned()),
        CP_ACP => Ok(bytes.iter().map(|&b| acp_byte_to_char(b)).collect()),
        _ => Err(ConversionError::InvalidCodePage),
    }
}

/// Encode a Rust string to ANSI bytes under `code_page`.  Characters that
/// the code page cannot represent become `?` (Win32 default-char behaviour;
/// no best-fit mapping is modelled).
pub fn encode_ansi(code_page: u32, text: &str) -> std::result::Result<Vec<u8>, ConversionError> {
    match code_page {
        CP_UTF8 => Ok(text.as_bytes().to_vec()),
        CP_ACP => Ok(text
            .chars()
            .map(|c| {
                let cp = c as u32;
                if cp < 0x80 || (0xA0..0x100).contains(&cp) {
                    cp as u8
                } else if let Some((i, _)) = CP1252_HIGH
                    .iter()
                    .enumerate()
                    .find(|&(_, &u)| u16::try_from(cp).ok() == Some(u))
                {
                    0x80 + i as u8
                } else {
                    b'?'
                }
            })
            .collect()),
        _ => Err(ConversionError::InvalidCodePage),
    }
}

/// `MultiByteToWideChar` core: ANSI bytes → UTF-16 units.
///
/// `include_null` appends a terminating `0` unit (the `src_len == -1`
/// case); when false the output is exactly the decoded text.
pub fn multi_byte_to_wide(
    code_page: u32,
    bytes: &[u8],
    include_null: bool,
) -> std::result::Result<Vec<u16>, ConversionError> {
    let text = decode_ansi(code_page, bytes)?;
    let mut units: Vec<u16> = text.encode_utf16().collect();
    if include_null {
        units.push(0);
    }
    Ok(units)
}

/// `WideCharToMultiByte` core: UTF-16 units → ANSI bytes, decoding
/// surrogate pairs and replacing lone surrogates with U+FFFD.
pub fn wide_to_multi_byte(
    code_page: u32,
    units: &[u16],
    include_null: bool,
) -> std::result::Result<Vec<u8>, ConversionError> {
    // Validate the code page even for empty input.
    let _ = encode_ansi(code_page, "")?;
    // Without `include_null`, a single trailing NUL unit is the string
    // terminator and is not part of the converted output.
    let units = if include_null {
        units
    } else {
        units.strip_suffix(&[0]).unwrap_or(units)
    };
    let text: String = char::decode_utf16(units.iter().copied())
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect();
    let mut bytes = encode_ansi(code_page, &text)?;
    if include_null {
        bytes.push(0);
    }
    Ok(bytes)
}

/// Read a NUL-terminated ANSI guest string.
pub fn read_ansi_cstring(memory: &WindowsMemory, address: u64, max: usize) -> Result<String> {
    memory.read_cstring(address, max)
}

/// Read a NUL-terminated wide guest string (UTF-16, lone surrogates → U+FFFD).
pub fn read_wide_cstring(memory: &WindowsMemory, address: u64, max_units: usize) -> Result<String> {
    let mut units = Vec::new();
    for i in 0..max_units {
        let unit = memory.read_u16(address.saturating_add(i as u64 * 2))?;
        if unit == 0 {
            return Ok(char::decode_utf16(units.iter().copied())
                .map(|r| r.unwrap_or('\u{FFFD}'))
                .collect());
        }
        units.push(unit);
    }
    Err(NexError::InvalidConfig("unterminated guest wide string"))
}

/// Write UTF-16 `units` (NUL included by caller if wanted) to guest memory.
pub fn write_wide(memory: &mut WindowsMemory, address: u64, units: &[u16]) -> Result<()> {
    for (i, unit) in units.iter().enumerate() {
        memory.write_u16(address.saturating_add(i as u64 * 2), *unit)?;
    }
    Ok(())
}

/// Write `text` as a NUL-terminated wide string; returns units written
/// excluding the NUL terminator.
pub fn write_wide_cstring(memory: &mut WindowsMemory, address: u64, text: &str) -> Result<usize> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    let written = units.len();
    units.push(0);
    write_wide(memory, address, &units)?;
    Ok(written)
}

/// Write `bytes` as a NUL-terminated ANSI string (truncating to fit `max`
/// including the terminator); returns bytes written including the NUL —
/// the same convention the Win32 layer used before this module existed.
pub fn write_ansi_cstring(
    memory: &mut WindowsMemory,
    address: u64,
    bytes: &[u8],
    max: usize,
) -> Result<usize> {
    if max == 0 {
        return Err(NexError::InvalidConfig("zero-length string buffer"));
    }
    let mut out: Vec<u8> = bytes.iter().copied().take(max - 1).collect();
    out.push(0);
    memory.write(address, &out)?;
    Ok(out.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    fn memory_with(bytes: &[u8]) -> WindowsMemory {
        let mut m = WindowsMemory::new();
        let base = m.allocate(0x1000, Protect::ReadWrite).unwrap();
        m.write(base, bytes).unwrap();
        m
    }

    #[test]
    fn utf8_round_trip_with_surrogate_pairs() {
        let text = "A€\u{1F600}B";
        let wide = multi_byte_to_wide(CP_UTF8, text.as_bytes(), true).unwrap();
        // A, €, D83D DE00 (astral), B, NUL
        assert_eq!(
            wide,
            vec![b'A' as u16, 0x20AC, 0xD83D, 0xDE00, b'B' as u16, 0]
        );
        let back = wide_to_multi_byte(CP_UTF8, &wide, false).unwrap();
        assert_eq!(back, text.as_bytes());
    }

    #[test]
    fn acp_decodes_windows_1252_punctuation() {
        // 0x80 is € in CP1252; 0xE9 is é in Latin-1.
        let wide = multi_byte_to_wide(CP_ACP, &[0x80, 0xE9, b'x'], false).unwrap();
        assert_eq!(wide, vec![0x20AC, 0x00E9, b'x' as u16]);
        let back = encode_ansi(CP_ACP, "€é").unwrap();
        assert_eq!(back, vec![0x80, 0xE9]);
        // Unrepresentable characters become '?'.
        assert_eq!(encode_ansi(CP_ACP, "\u{4E2D}").unwrap(), vec![b'?']);
    }

    #[test]
    fn invalid_code_page_and_lone_surrogate_handling() {
        assert_eq!(
            decode_ansi(99999, b"x"),
            Err(ConversionError::InvalidCodePage)
        );
        assert_eq!(ConversionError::InvalidCodePage.last_error(), 87);
        // Lone high surrogate → U+FFFD in UTF-8 output (EF BF BD).
        let bytes = wide_to_multi_byte(CP_UTF8, &[0xD800, b'a' as u16], false).unwrap();
        assert_eq!(bytes, vec![0xEF, 0xBF, 0xBD, b'a']);
    }

    #[test]
    fn guest_memory_wide_and_ansi_access() {
        let mut m = memory_with(b"hi\0ignored");
        assert_eq!(
            read_ansi_cstring(&m, WindowsMemory::DEFAULT_BASE, 32).unwrap(),
            "hi"
        );
        let base = WindowsMemory::DEFAULT_BASE;
        assert_eq!(write_wide_cstring(&mut m, base + 0x100, "hé").unwrap(), 2);
        assert_eq!(read_wide_cstring(&m, base + 0x100, 16).unwrap(), "hé");
        assert_eq!(
            write_ansi_cstring(&mut m, base + 0x200, b"abcdef", 4).unwrap(),
            4
        );
        assert_eq!(read_ansi_cstring(&m, base + 0x200, 8).unwrap(), "abc");
        // unterminated wide string fails instead of running away
        m.write(base + 0xF00, b"aaaaaaaa").unwrap();
        assert!(read_wide_cstring(&m, base + 0xF00, 4).is_err());
    }
}
