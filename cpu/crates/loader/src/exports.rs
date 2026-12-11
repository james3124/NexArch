//! Export address table parsing and lookup.
//!
//! Exports are stored sorted by name so a case-sensitive `GetProcAddress`-style
//! lookup is a binary search. Ordinals retain the `Base` bias from the export
//! directory.

use nexarch_common::{NexError, Result};

use crate::imports::{self, read_string};
use crate::pe::PeImage;

/// Maximum number of EAT entries accepted from an untrusted image.
const MAX_EXPORTS: usize = 1 << 20;
/// Maximum forwarder string length.
const MAX_FORWARDER: usize = 1024;

/// One exported symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Export {
    /// Export name, or an empty string for ordinal-only exports.
    pub name: String,
    /// Ordinal including the export directory's `Base` bias.
    pub ordinal: u16,
    /// RVA of the export, or of its forwarder string.
    pub rva: u32,
    /// Forwarder string (`DLL.Function` / `DLL.#ordinal`) when present.
    pub forwarder: Option<String>,
}

/// Target of a forwarder string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwarderSymbol<'a> {
    /// Forward by name.
    Name(&'a str),
    /// Forward by ordinal (already includes the target DLL's base bias).
    Ordinal(u32),
}

/// Parse an `IMAGE_EXPORT_DIRECTORY`.
pub fn parse(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<(Vec<Export>, u32)> {
    if dir_rva == 0 {
        return Ok((Vec::new(), 0));
    }
    let header = image
        .read_rva(dir_rva, 40)
        .ok_or(NexError::InvalidImage("export directory truncated"))?;
    let base = le_u32(header, 16)?;
    let count = le_u32(header, 20)?;
    let name_count = le_u32(header, 24)?;
    let funcs_rva = le_u32(header, 28)?;
    let names_rva = le_u32(header, 32)?;
    let ordinals_rva = le_u32(header, 36)?;
    if count as usize > MAX_EXPORTS || name_count as usize > MAX_EXPORTS {
        return Err(NexError::InvalidImage("too many exports"));
    }
    if dir_size != 0 && dir_size < 40 {
        return Err(NexError::InvalidImage("export directory too small"));
    }
    if name_count > count {
        return Err(NexError::InvalidImage("more export names than functions"));
    }
    let count = count as usize;
    let name_count = name_count as usize;
    // Guest counts are never trusted: every table is range-checked (with
    // checked arithmetic, before any allocation sized by the count) inside
    // the image and, when a directory size is declared, inside the export
    // directory range that is supposed to contain them.
    let dir_end = u64::from(dir_rva) + u64::from(dir_size.max(40));
    let table_range = |rva: u32, bytes: u64| -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        if rva == 0 || !image.contains_range(rva, bytes) {
            return Err(NexError::InvalidImage("export table outside image"));
        }
        if dir_size != 0
            && (u64::from(rva) < u64::from(dir_rva) || u64::from(rva) + bytes > dir_end)
        {
            return Err(NexError::InvalidImage(
                "export table outside export directory",
            ));
        }
        Ok(())
    };
    table_range(funcs_rva, count as u64 * 4)?;
    table_range(names_rva, name_count as u64 * 4)?;
    table_range(ordinals_rva, name_count as u64 * 2)?;
    if count > 0 && u64::from(base) + count as u64 - 1 > u64::from(u16::MAX) {
        return Err(NexError::InvalidImage("export ordinal range"));
    }

    let eat = image
        .read_rva_owned(funcs_rva, count * 4)
        .ok_or(NexError::InvalidImage("export address table outside image"))?;
    let names = if name_count == 0 {
        Vec::new()
    } else {
        image
            .read_rva_owned(names_rva, name_count * 4)
            .ok_or(NexError::InvalidImage("export name table outside image"))?
    };
    let name_ordinals = if name_count == 0 {
        Vec::new()
    } else {
        image
            .read_rva_owned(ordinals_rva, name_count * 2)
            .ok_or(NexError::InvalidImage("export ordinal table outside image"))?
    };

    // Forwarder RVAs point inside the export directory range.
    let mut slots: Vec<(u32, Option<String>)> = Vec::with_capacity(count);
    for i in 0..count {
        let rva = le_u32(&eat, i * 4)?;
        if rva == 0 {
            slots.push((0, None));
            continue;
        }
        let forwarder = if u64::from(rva) >= u64::from(dir_rva) && u64::from(rva) < dir_end {
            let text = read_forwarder(image, rva)?;
            if dir_size != 0 && u64::from(rva) + text.len() as u64 + 1 > dir_end {
                return Err(NexError::InvalidImage(
                    "forwarder string outside export directory",
                ));
            }
            Some(text)
        } else {
            None
        };
        slots.push((rva, forwarder));
    }

    let mut named = vec![false; count];
    let mut exports = Vec::with_capacity(count);
    for i in 0..name_count {
        let name_rva = le_u32(&names, i * 4)?;
        let index = usize::from(le_u16(&name_ordinals, i * 2)?);
        if index >= count {
            return Err(NexError::InvalidImage("export ordinal index"));
        }
        let name = read_string(image, name_rva)?;
        if name.is_empty() {
            return Err(NexError::InvalidImage("empty export name"));
        }
        let ordinal = base
            .checked_add(index as u32)
            .ok_or(NexError::InvalidImage("export ordinal"))?;
        let ordinal =
            u16::try_from(ordinal).map_err(|_| NexError::InvalidImage("export ordinal"))?;
        let (rva, forwarder) = slots[index].clone();
        named[index] = true;
        exports.push(Export {
            name,
            ordinal,
            rva,
            forwarder,
        });
    }
    for (index, (rva, forwarder)) in slots.into_iter().enumerate() {
        if rva == 0 || named[index] {
            continue;
        }
        let ordinal = base
            .checked_add(index as u32)
            .ok_or(NexError::InvalidImage("export ordinal"))?;
        let ordinal =
            u16::try_from(ordinal).map_err(|_| NexError::InvalidImage("export ordinal"))?;
        exports.push(Export {
            name: String::new(),
            ordinal,
            rva,
            forwarder,
        });
    }
    exports.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((exports, base))
}

/// Binary search by exact (case-sensitive) export name.
#[must_use]
pub fn find_by_name<'a>(exports: &'a [Export], name: &str) -> Option<&'a Export> {
    let mut lo = 0usize;
    let mut hi = exports.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match exports[mid].name.as_str().cmp(name) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => return Some(&exports[mid]),
        }
    }
    None
}

/// Case-insensitive lookup, matching module-name handling elsewhere.
#[must_use]
pub fn find_by_name_ci<'a>(exports: &'a [Export], name: &str) -> Option<&'a Export> {
    exports.iter().find(|e| e.name.eq_ignore_ascii_case(name))
}

/// Lookup by ordinal, including the export directory's ordinal base.
#[must_use]
pub fn find_by_ordinal(exports: &[Export], ordinal: u16) -> Option<&Export> {
    exports.iter().find(|e| e.ordinal == ordinal)
}

/// True when this export forwards to another module.
#[must_use]
pub fn is_forwarder(export: &Export) -> bool {
    export.forwarder.is_some()
}

/// Split a forwarder string into `(dll, symbol)`.
pub fn parse_forwarder(text: &str) -> Option<(&str, ForwarderSymbol<'_>)> {
    let (dll, target) = text.rsplit_once('.')?;
    if dll.is_empty() || target.is_empty() {
        return None;
    }
    let symbol = if let Some(rest) = target.strip_prefix('#') {
        ForwarderSymbol::Ordinal(rest.parse::<u32>().ok()?)
    } else {
        ForwarderSymbol::Name(target)
    };
    Some((dll, symbol))
}

/// Decode a forwarder string when it is needed as a standalone value.
pub fn forwarder_target(export: &Export) -> Option<(&str, ForwarderSymbol<'_>)> {
    parse_forwarder(export.forwarder.as_deref()?)
}

/// Maximum number of hops followed by [`crate::Loader`] for forwarders.
pub const MAX_FORWARDER_HOPS: usize = 16;

fn read_forwarder(image: &PeImage, rva: u32) -> Result<String> {
    let bytes = imports::read_cstring(image, rva, MAX_FORWARDER)?;
    if bytes.is_empty() {
        return Err(NexError::InvalidImage("empty forwarder"));
    }
    // The caller only invokes this for RVAs inside the declared export
    // directory, and the string (plus its NUL) must stay inside it too.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn le_u32(bytes: &[u8], off: usize) -> Result<u32> {
    let end = off
        .checked_add(4)
        .ok_or(NexError::InvalidImage("export table"))?;
    let s = bytes
        .get(off..end)
        .ok_or(NexError::InvalidImage("export table"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le_u16(bytes: &[u8], off: usize) -> Result<u16> {
    let end = off
        .checked_add(2)
        .ok_or(NexError::InvalidImage("export table"))?;
    let s = bytes
        .get(off..end)
        .ok_or(NexError::InvalidImage("export table"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}
