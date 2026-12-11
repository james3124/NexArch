//! Base relocation block decoding and application.

use std::collections::BTreeSet;

use nexarch_common::{GuestArch, GuestMemory, NexError, Result};

use crate::pe::PeImage;

/// `IMAGE_REL_BASED_ABSOLUTE` — no fixup.
pub const IMAGE_REL_BASED_ABSOLUTE: u16 = 0;
/// `IMAGE_REL_BASED_HIGH` — add the high 16 bits of the delta.
pub const IMAGE_REL_BASED_HIGH: u16 = 1;
/// `IMAGE_REL_BASED_LOW` — add the low 16 bits of the delta.
pub const IMAGE_REL_BASED_LOW: u16 = 2;
/// `IMAGE_REL_BASED_HIGHLOW` — add the low 32 bits of the delta.
pub const IMAGE_REL_BASED_HIGHLOW: u16 = 3;
/// `IMAGE_REL_BASED_DIR64` — add the full 64-bit delta.
pub const IMAGE_REL_BASED_DIR64: u16 = 10;

/// Maximum relocation entries accepted from an untrusted image.
const MAX_RELOCATIONS: usize = 1 << 22;

/// One base relocation fixup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelocEntry {
    /// RVA of the fixup site.
    pub rva: u32,
    /// Relocation type (`IMAGE_REL_BASED_*`).
    pub kind: u16,
}

/// Decode a `IMAGE_BASE_RELOCATION` block array.
pub fn parse(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Vec<RelocEntry>> {
    if dir_rva == 0 {
        return if dir_size == 0 {
            Ok(Vec::new())
        } else {
            Err(NexError::InvalidImage(
                "relocation directory size without RVA",
            ))
        };
    }
    if dir_size < 8 {
        return Err(NexError::InvalidImage("relocation directory too small"));
    }
    let mut out = Vec::new();
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let start = u64::from(dir_rva);
    let end = start + u64::from(dir_size);
    let mut pos = start;
    while pos + 8 <= end {
        let block_rva = u32::try_from(pos).map_err(|_| NexError::InvalidImage("relocation RVA"))?;
        let header = image
            .read_rva(block_rva, 8)
            .ok_or(NexError::InvalidImage("relocation block header"))?;
        let page = le_u32(header, 0);
        let size = le_u32(header, 4) as u64;
        if size < 8 || size % 2 != 0 || pos.checked_add(size).is_none_or(|next| next > end) {
            return Err(NexError::InvalidImage("relocation block size"));
        }
        let entries = (size as usize - 8) / 2;
        if out.len().saturating_add(entries) > MAX_RELOCATIONS {
            return Err(NexError::InvalidImage("too many relocations"));
        }
        let data_rva =
            u32::try_from(pos + 8).map_err(|_| NexError::InvalidImage("relocation RVA"))?;
        let data = image
            .read_rva_owned(data_rva, entries * 2)
            .ok_or(NexError::InvalidImage("relocation block data"))?;
        for i in 0..entries {
            let raw = u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]);
            let kind = raw >> 12;
            let offset = raw & 0x0FFF;
            let rva = page
                .checked_add(u32::from(offset))
                .ok_or(NexError::InvalidImage("relocation RVA"))?;
            // Fixup sites must land inside the image with room for the
            // value they rewrite, and a site may only be fixed up once:
            // applying a delta twice would corrupt the target.
            let needed = match kind {
                IMAGE_REL_BASED_HIGH | IMAGE_REL_BASED_LOW => 2u64,
                IMAGE_REL_BASED_HIGHLOW => 4,
                IMAGE_REL_BASED_DIR64 => 8,
                _ => 0,
            };
            if needed > 0 {
                if u64::from(rva) + needed > u64::from(image.size_of_image)
                    || !image.contains_range(rva, needed)
                {
                    return Err(NexError::InvalidImage("relocation site outside image"));
                }
                if !seen.insert(rva) {
                    return Err(NexError::InvalidImage("duplicate relocation site"));
                }
            }
            out.push(RelocEntry { rva, kind });
        }
        pos += size;
    }
    if pos != end {
        return Err(NexError::InvalidImage("relocation directory truncated"));
    }
    Ok(out)
}

/// Apply relocations to a mapped image.
///
/// `delta` is `actual_base - preferred_base` as a wrapping two's-complement
/// value. Supported types are ABSOLUTE, HIGH, LOW, HIGHLOW and DIR64; unknown
/// types are counted as no-ops so a partially supported image can still load.
/// The caller must have made the image writable for the duration of the
/// call (the loader batches this per section, then restores protections;
/// per-entry protection changes would fragment guest regions badly on
/// images with many fixups).
pub fn apply(
    mem: &mut nexarch_windows::WindowsMemory,
    base: u64,
    delta: i64,
    entries: &[RelocEntry],
    _arch: GuestArch,
) -> Result<usize> {
    let mut applied = 0usize;
    for entry in entries {
        let addr = base
            .checked_add(u64::from(entry.rva))
            .ok_or(NexError::InvalidAddress(base))?;
        match entry.kind {
            IMAGE_REL_BASED_ABSOLUTE => {}
            IMAGE_REL_BASED_HIGH => {
                let value = mem.read_u16(addr)?;
                mem.write_u16(addr, value.wrapping_add((delta >> 16) as u16))?;
                applied += 1;
            }
            IMAGE_REL_BASED_LOW => {
                let value = mem.read_u16(addr)?;
                mem.write_u16(addr, value.wrapping_add(delta as u16))?;
                applied += 1;
            }
            IMAGE_REL_BASED_HIGHLOW => {
                // A 32-bit fixup on every architecture: only the low 32
                // bits of the delta are added, to the 32 bits at the site.
                // (The dword after the site is unrelated data/instructions.)
                let low = mem.read_u32(addr)?;
                mem.write_u32(addr, low.wrapping_add(delta as u32))?;
                applied += 1;
            }
            IMAGE_REL_BASED_DIR64 => {
                let value = mem.read_u64(addr)?;
                mem.write_u64(addr, value.wrapping_add(delta as u64))?;
                applied += 1;
            }
            _ => {} // unsupported relocation types are skipped, never fatal
        }
    }
    Ok(applied)
}

fn le_u32(bytes: &[u8], off: usize) -> u32 {
    let s = &bytes[off..off + 4];
    u32::from_le_bytes([s[0], s[1], s[2], s[3]])
}
