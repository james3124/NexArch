//! TLS directory decoding.

use nexarch_common::{NexError, Result};

use crate::pe::PeImage;

/// Maximum number of TLS callbacks accepted from an untrusted image.
const MAX_CALLBACKS: usize = 4096;

/// Parsed TLS directory. All fields are RVAs (the on-disk fields are VAs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlsDirectory {
    /// RVA of the TLS template start.
    pub start_rva: u32,
    /// RVA of the TLS template end.
    pub end_rva: u32,
    /// RVA of the TLS index variable.
    pub index_rva: u32,
    /// RVA of the null-terminated callback array.
    pub callbacks_rva: u32,
    /// Zero-fill bytes after the template (`SizeOfZeroFill`).
    pub zero_fill: u64,
}

/// Parse `IMAGE_TLS_DIRECTORY32/64` and its callback array.
pub fn parse(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<(TlsDirectory, Vec<u64>)> {
    let header_len = if image.arch == nexarch_common::GuestArch::X64 {
        40
    } else {
        24
    };
    if dir_size != 0 && (dir_size as usize) < header_len {
        return Err(NexError::InvalidImage("tls directory too small"));
    }
    let header = image
        .read_rva(dir_rva, header_len)
        .ok_or(NexError::InvalidImage("tls directory truncated"))?;
    let (start_va, end_va, index_va, callbacks_va, zero_fill) = if header_len == 40 {
        (
            le_u64(header, 0),
            le_u64(header, 8),
            le_u64(header, 16),
            le_u64(header, 24),
            u64::from(le_u32(header, 32)),
        )
    } else {
        (
            u64::from(le_u32(header, 0)),
            u64::from(le_u32(header, 4)),
            u64::from(le_u32(header, 8)),
            u64::from(le_u32(header, 12)),
            u64::from(le_u32(header, 16)),
        )
    };
    let start_rva = va_to_rva(image, start_va)?;
    let end_rva = va_to_rva(image, end_va)?;
    let index_rva = va_to_rva(image, index_va)?;
    let callbacks_rva = if callbacks_va == 0 {
        0
    } else {
        va_to_rva(image, callbacks_va)?
    };
    if end_rva < start_rva || u64::from(end_rva) > u64::from(image.size_of_image) {
        return Err(NexError::InvalidImage("tls template range"));
    }
    let ptr = image.arch.bytes() as u64;
    if end_rva > start_rva && !image.contains_range(start_rva, u64::from(end_rva - start_rva)) {
        return Err(NexError::InvalidImage("tls template outside image"));
    }
    if index_rva != 0 && !image.contains_range(index_rva, ptr) {
        return Err(NexError::InvalidImage("tls index outside image"));
    }
    if callbacks_rva != 0 && !image.contains_range(callbacks_rva, ptr) {
        return Err(NexError::InvalidImage("tls callbacks outside image"));
    }
    let callbacks = read_callbacks(image, callbacks_rva)?;
    Ok((
        TlsDirectory {
            start_rva,
            end_rva,
            index_rva,
            callbacks_rva,
            zero_fill,
        },
        callbacks,
    ))
}

/// Read the null-terminated array of TLS callback VAs.
pub fn read_callbacks(image: &PeImage, rva: u32) -> Result<Vec<u64>> {
    if rva == 0 {
        return Ok(Vec::new());
    }
    let ptr = image.arch.bytes() as usize;
    let mut out = Vec::new();
    for index in 0..MAX_CALLBACKS {
        let delta = index
            .checked_mul(ptr)
            .ok_or(NexError::InvalidImage("tls callback overflow"))?;
        let entry_rva = u32::try_from(u64::from(rva) + delta as u64)
            .map_err(|_| NexError::InvalidImage("tls callback RVA"))?;
        let bytes = image
            .read_rva(entry_rva, ptr)
            .ok_or(NexError::InvalidImage("tls callback array"))?;
        let value = if ptr == 8 {
            le_u64(bytes, 0)
        } else {
            u64::from(le_u32(bytes, 0))
        };
        if value == 0 {
            return Ok(out);
        }
        // Callback VAs are recorded against the preferred base; one that
        // lands outside the image can never be a callback in this module.
        let rel = value
            .checked_sub(image.image_base)
            .ok_or(NexError::InvalidImage("tls callback address"))?;
        if rel >= u64::from(image.size_of_image) {
            return Err(NexError::InvalidImage("tls callback outside image"));
        }
        out.push(value);
    }
    Err(NexError::InvalidImage("too many tls callbacks"))
}

fn va_to_rva(image: &PeImage, va: u64) -> Result<u32> {
    if va == 0 {
        return Ok(0);
    }
    let rva = va
        .checked_sub(image.image_base)
        .ok_or(NexError::InvalidImage("tls address"))?;
    u32::try_from(rva).map_err(|_| NexError::InvalidImage("tls address"))
}

fn le_u32(bytes: &[u8], off: usize) -> u32 {
    let s = &bytes[off..off + 4];
    u32::from_le_bytes([s[0], s[1], s[2], s[3]])
}

fn le_u64(bytes: &[u8], off: usize) -> u64 {
    let s = &bytes[off..off + 8];
    u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
}
