//! Import descriptor and thunk parsing.
//!
//! The helpers here work on an already parsed [`PeImage`], so they can be
//! used independently of [`crate::Loader`] (for example by a static analyser).
//!
//! Standard, delay-load and bound imports are all parsed here. Every count
//! taken from the guest image (descriptor counts, bound-forwarder counts and
//! thunk counts) is treated as untrusted: walks are bounded by the data
//! directory size when one is present, by the mapped image itself, and by
//! hard caps, and each table pointer is checked to lie inside the image
//! before it is followed.

use nexarch_common::{NexError, Result};

use crate::pe::PeImage;

/// Maximum number of descriptors walked before declaring an image malformed.
const MAX_DESCRIPTORS: usize = 4096;
/// Maximum number of bound-import descriptors accepted from an image.
const MAX_BOUND_IMPORTS: usize = 4096;
/// Maximum number of entries in one import lookup table.
const MAX_THUNKS: usize = 1 << 20;
/// Maximum length of an imported symbol or DLL name.
const MAX_NAME: usize = 4096;

/// One `IMAGE_IMPORT_DESCRIPTOR` (or its delay-load equivalent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDescriptor {
    /// DLL name read from the image.
    pub module: String,
    /// RVA of the import lookup table (`OriginalFirstThunk`).
    pub lookup_rva: u32,
    /// RVA of the import address table (`FirstThunk`).
    pub address_rva: u32,
}

/// One `IMAGE_BOUND_FORWARDER_REF`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundForwarder {
    /// Module named by this forwarder reference.
    pub module: String,
    /// `TimeDateStamp` recorded for the forwarded module.
    pub timestamp: u32,
}

/// One `IMAGE_BOUND_IMPORT_DESCRIPTOR` and its forwarder references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundImport {
    /// Module named by this bound descriptor.
    pub module: String,
    /// `TimeDateStamp` recorded for the module at bind time.
    pub timestamp: u32,
    /// Forwarder references that immediately follow the descriptor.
    pub forwarders: Vec<BoundForwarder>,
}

/// The payload of one import lookup-table entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportSymbol {
    /// Import by ordinal (`IMAGE_ORDINAL_FLAG` set).
    Ordinal(u16),
    /// Import by name (hint/name entry).
    Name(String),
}

impl ImportSymbol {
    /// Textual key used for native API dispatch (`#N` for ordinals).
    #[must_use]
    pub fn as_key(&self) -> String {
        match self {
            Self::Ordinal(ordinal) => format!("#{ordinal}"),
            Self::Name(name) => name.clone(),
        }
    }
}

/// A decoded import slot: what to resolve and where to write the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportThunk {
    /// Symbol requested by this slot.
    pub symbol: ImportSymbol,
    /// RVA of the corresponding IAT slot.
    pub iat_rva: u32,
}

/// Parse the standard import directory.
pub fn parse(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Vec<ImportDescriptor>> {
    parse_table(image, dir_rva, dir_size, 20)
}

/// Parse the delay-load import directory (`IMAGE_DELAYLOAD_DESCRIPTOR`).
pub fn parse_delay(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Vec<ImportDescriptor>> {
    parse_table(image, dir_rva, dir_size, 32)
}

/// Parse the bound-import directory.
///
/// The directory contains bound descriptors interleaved with their
/// forwarder references, followed by the module-name strings that the
/// descriptors reference by directory-relative offset. There is no total
/// descriptor count in the format, so the walk is bounded three ways and
/// never trusts a guest count:
///
/// * the first descriptor's name offset marks the end of the
///   descriptor/forwarder-ref array (linkers emit the strings after the
///   array, in descriptor order);
/// * an all-zero descriptor terminates the walk;
/// * the directory size and [`MAX_BOUND_IMPORTS`] bound the total work,
///   and each `NumberOfModuleRef` is checked against the space that
///   actually remains before any entry is read.
pub fn parse_bound(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Vec<BoundImport>> {
    if dir_rva == 0 {
        return if dir_size == 0 {
            Ok(Vec::new())
        } else {
            Err(NexError::InvalidImage(
                "bound import directory size without RVA",
            ))
        };
    }
    if dir_size < 8 {
        return Err(NexError::InvalidImage("bound import directory too small"));
    }
    let dir_end = u64::from(dir_rva) + u64::from(dir_size);
    let first = image
        .read_rva(dir_rva, 8)
        .ok_or(NexError::InvalidImage("bound import descriptor truncated"))?;
    let first_name_off = u64::from(le_u16(first, 4));
    if first_name_off < 8 || first_name_off >= u64::from(dir_size) {
        return Err(NexError::InvalidImage("bound import name offset"));
    }
    let struct_end = u64::from(dir_rva) + first_name_off;

    let mut out: Vec<BoundImport> = Vec::new();
    let mut pos = u64::from(dir_rva);
    while pos < struct_end {
        if pos + 8 > struct_end || pos + 8 > dir_end {
            return Err(NexError::InvalidImage("bound import descriptor truncated"));
        }
        let desc_rva =
            u32::try_from(pos).map_err(|_| NexError::InvalidImage("bound import RVA"))?;
        let bytes = image
            .read_rva(desc_rva, 8)
            .ok_or(NexError::InvalidImage("bound import descriptor truncated"))?;
        if bytes.iter().all(|&b| b == 0) {
            break; // zero terminator descriptor
        }
        if out.len() >= MAX_BOUND_IMPORTS {
            return Err(NexError::InvalidImage("too many bound imports"));
        }
        let timestamp = le_u32(bytes, 0);
        let name_off = u64::from(le_u16(bytes, 4));
        let ref_count = u64::from(le_u16(bytes, 6));
        if name_off == 0 || name_off >= u64::from(dir_size) {
            return Err(NexError::InvalidImage("bound import name offset"));
        }
        let next = pos + 8 + ref_count * 8;
        if next > struct_end {
            return Err(NexError::InvalidImage(
                "bound forwarder count exceeds directory",
            ));
        }
        let module = read_bound_name(image, dir_rva, dir_size, name_off)?;
        if module.is_empty() {
            return Err(NexError::InvalidImage("empty bound import module name"));
        }
        let mut forwarders = Vec::new();
        for i in 0..ref_count {
            let ref_rva = u32::try_from(pos + 8 + i * 8)
                .map_err(|_| NexError::InvalidImage("bound forwarder RVA"))?;
            let raw = image
                .read_rva(ref_rva, 8)
                .ok_or(NexError::InvalidImage("bound forwarder truncated"))?;
            let ref_name_off = u64::from(le_u16(raw, 4));
            if ref_name_off == 0 || ref_name_off >= u64::from(dir_size) {
                return Err(NexError::InvalidImage("bound forwarder name offset"));
            }
            let ref_module = read_bound_name(image, dir_rva, dir_size, ref_name_off)?;
            if ref_module.is_empty() {
                return Err(NexError::InvalidImage("empty bound forwarder name"));
            }
            forwarders.push(BoundForwarder {
                module: ref_module,
                timestamp: le_u32(raw, 0),
            });
        }
        out.push(BoundImport {
            module,
            timestamp,
            forwarders,
        });
        pos = next;
    }
    Ok(out)
}

fn read_bound_name(image: &PeImage, dir_rva: u32, dir_size: u32, offset: u64) -> Result<String> {
    let rva = u64::from(dir_rva) + offset;
    if rva >= image.size_of_image as u64 {
        return Err(NexError::InvalidImage("bound import name outside image"));
    }
    let rva = u32::try_from(rva).map_err(|_| NexError::InvalidImage("bound import name RVA"))?;
    // The string must terminate inside the bound-import directory itself.
    let remaining = (dir_size as u64).saturating_sub(offset) as usize;
    let len = remaining.min(MAX_NAME);
    let bytes = image
        .read_rva_owned(rva, len)
        .ok_or(NexError::InvalidImage("bound import name outside image"))?;
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .ok_or(NexError::InvalidImage("bound import name unterminated"))?;
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

fn parse_table(
    image: &PeImage,
    dir_rva: u32,
    dir_size: u32,
    stride: usize,
) -> Result<Vec<ImportDescriptor>> {
    if dir_rva == 0 {
        return if dir_size == 0 {
            Ok(Vec::new())
        } else {
            Err(NexError::InvalidImage("import directory size without RVA"))
        };
    }
    if dir_size != 0 && (dir_size as usize) < stride {
        return Err(NexError::InvalidImage("import directory too small"));
    }
    let dir_end = (dir_size != 0).then(|| u64::from(dir_rva) + u64::from(dir_size));
    let mut out = Vec::new();
    for index in 0..MAX_DESCRIPTORS {
        let off = usize::try_from(dir_rva)
            .ok()
            .and_then(|base| base.checked_add(index.saturating_mul(stride)))
            .ok_or(NexError::InvalidImage("import descriptor RVA"))?;
        let table_rva =
            u32::try_from(off).map_err(|_| NexError::InvalidImage("import descriptor RVA"))?;
        if let Some(end) = dir_end {
            if u64::from(table_rva) + stride as u64 > end {
                return Err(NexError::InvalidImage(
                    "import descriptor outside directory size",
                ));
            }
        }
        let bytes = image
            .read_rva(table_rva, stride)
            .ok_or(NexError::InvalidImage("import descriptor truncated"))?;
        if bytes.iter().all(|&b| b == 0) {
            return Ok(out);
        }
        let (lookup, name_rva, address) = if stride == 20 {
            let lookup = le_u32(bytes, 0);
            (lookup, le_u32(bytes, 12), le_u32(bytes, 16))
        } else {
            // IMAGE_DELAYLOAD_DESCRIPTOR: Attributes, DllNameRVA, ...
            // ImportAddressTableRVA at 12, ImportLookupTableRVA at 16.
            // Bit 0 of Attributes selects RVA fields; older linkers store
            // VAs. Both forms are accepted (see `delay_field_to_rva`).
            let iat = delay_field_to_rva(image, le_u32(bytes, 12))?;
            let lookup = delay_field_to_rva(image, le_u32(bytes, 16))?;
            let name = delay_field_to_rva(image, le_u32(bytes, 4))?;
            (lookup, name, iat)
        };
        if name_rva == 0 {
            return Err(NexError::InvalidImage("import module name RVA"));
        }
        if address == 0 {
            return Err(NexError::InvalidImage("import address table RVA"));
        }
        if !image.contains_range(address, image.arch.bytes() as u64) {
            return Err(NexError::InvalidImage("import address table outside image"));
        }
        let lookup_rva = if lookup != 0 { lookup } else { address };
        if !image.contains_range(lookup_rva, image.arch.bytes() as u64) {
            return Err(NexError::InvalidImage("import lookup table outside image"));
        }
        let module = read_string(image, name_rva)?;
        if module.is_empty() {
            return Err(NexError::InvalidImage("empty import module name"));
        }
        out.push(ImportDescriptor {
            module,
            lookup_rva,
            address_rva: address,
        });
    }
    Err(NexError::InvalidImage("too many import descriptors"))
}

/// Convert a delay-load descriptor field to an RVA.
///
/// RVA-based descriptors (`Attributes & 1`) store RVAs directly; VA-based
/// ones store `image_base + RVA`. A field that can only be read sensibly
/// one way is interpreted that way, which also keeps images from linkers
/// that left `Attributes` zero while storing RVAs working.
fn delay_field_to_rva(image: &PeImage, value: u32) -> Result<u32> {
    if value == 0 {
        return Ok(0);
    }
    let value64 = u64::from(value);
    if value64 >= image.image_base && image.image_base != 0 {
        let rva = value64 - image.image_base;
        if rva < u64::from(image.size_of_image) {
            return u32::try_from(rva).map_err(|_| NexError::InvalidImage("delay import RVA"));
        }
    }
    if value < image.size_of_image {
        return Ok(value);
    }
    Err(NexError::InvalidImage("delay import field outside image"))
}

/// Decode one import lookup table into owned `(symbol, IAT RVA)` pairs.
pub fn parse_thunks(image: &PeImage, desc: &ImportDescriptor) -> Result<Vec<ImportThunk>> {
    if desc.lookup_rva == 0 || desc.address_rva == 0 {
        return Err(NexError::InvalidImage("import table RVA"));
    }
    let ptr = image.arch.bytes() as usize;
    let ordinal_flag = 1u64 << (image.arch.bits() - 1);
    let mut out = Vec::new();
    for index in 0..MAX_THUNKS {
        let delta = index
            .checked_mul(ptr)
            .ok_or(NexError::InvalidImage("thunk overflow"))?;
        let lookup_rva = u32::try_from(u64::from(desc.lookup_rva) + delta as u64)
            .map_err(|_| NexError::InvalidImage("thunk RVA overflow"))?;
        let raw = image
            .read_rva(lookup_rva, ptr)
            .ok_or(NexError::InvalidImage("import thunk truncated"))?;
        let value = match ptr {
            4 => u64::from(le_u32(raw, 0)),
            8 => le_u64(raw, 0),
            _ => return Err(NexError::Unsupported("pointer size")),
        };
        if value == 0 {
            return Ok(out);
        }
        let iat_rva = u32::try_from(u64::from(desc.address_rva) + delta as u64)
            .map_err(|_| NexError::InvalidImage("IAT RVA overflow"))?;
        if !image.contains_range(iat_rva, ptr as u64) {
            return Err(NexError::InvalidImage("IAT slot outside image"));
        }
        let symbol = if value & ordinal_flag != 0 {
            // Reserved bits between the ordinal and the flag must be zero.
            if value & !(ordinal_flag | 0xFFFF) != 0 {
                return Err(NexError::InvalidImage("ordinal import reserved bits"));
            }
            ImportSymbol::Ordinal((value & 0xFFFF) as u16)
        } else {
            let name_rva =
                u32::try_from(value).map_err(|_| NexError::InvalidImage("import name RVA"))?;
            let name = read_hint_name(image, name_rva)?;
            if name.is_empty() {
                return Err(NexError::InvalidImage("empty import name"));
            }
            ImportSymbol::Name(name)
        };
        out.push(ImportThunk { symbol, iat_rva });
    }
    Err(NexError::InvalidImage("import thunk table unterminated"))
}

/// Read a NUL-terminated ASCII string at `rva`.
pub fn read_string(image: &PeImage, rva: u32) -> Result<String> {
    Ok(String::from_utf8_lossy(&read_cstring(image, rva, MAX_NAME)?).into_owned())
}

pub(crate) fn read_cstring(image: &PeImage, rva: u32, max_len: usize) -> Result<Vec<u8>> {
    if rva == 0 {
        return Err(NexError::InvalidImage("null string RVA"));
    }
    let available = if rva < image.size_of_headers {
        let header_len = image.size_of_headers - rva;
        header_len.min(image.raw_bytes().len().saturating_sub(rva as usize) as u32)
    } else {
        let section = image
            .section_for_rva(rva)
            .ok_or(NexError::InvalidImage("string outside image"))?;
        section.virtual_span() - (rva - section.virtual_address)
    };
    let len = (max_len as u32).min(available) as usize;
    let bytes = image
        .read_rva_owned(rva, len)
        .ok_or(NexError::InvalidImage("string outside image"))?;
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .ok_or(NexError::InvalidImage("unterminated string"))?;
    Ok(bytes[..end].to_vec())
}

/// Read an `IMAGE_IMPORT_BY_NAME` (u16 hint + NUL-terminated name).
pub fn read_hint_name(image: &PeImage, rva: u32) -> Result<String> {
    let name_rva = rva
        .checked_add(2)
        .ok_or(NexError::InvalidImage("import name RVA overflow"))?;
    Ok(String::from_utf8_lossy(&read_cstring(image, name_rva, MAX_NAME)?).into_owned())
}

fn le_u16(bytes: &[u8], off: usize) -> u32 {
    u32::from(u16::from_le_bytes([bytes[off], bytes[off + 1]]))
}

fn le_u32(bytes: &[u8], off: usize) -> u32 {
    let s = &bytes[off..off + 4];
    u32::from_le_bytes([s[0], s[1], s[2], s[3]])
}

fn le_u64(bytes: &[u8], off: usize) -> u64 {
    let s = &bytes[off..off + 8];
    u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
}
