//! Synthetic `version.dll` resource.
//!
//! `GetFileVersionInfo*` fills the guest buffer with a complete
//! `VS_VERSIONINFO` tree (fixed info, `VarFileInfo\Translation` and a
//! `StringFileInfo` string table) instead of only `VS_FIXEDFILEINFO`.
//! `VerQueryValueA/W` then parses whatever block the guest passes back, so
//! translation-driven string lookups (`\StringFileInfo\040904B0\...`) and
//! unknown sub-blocks behave like the documented API.

use nexarch_common::GuestMemory;

/// Language id of the synthetic string table (`en-US`).
pub const LANG_EN_US: u16 = 0x0409;
/// Code page of the synthetic string table (Unicode).
pub const CODEPAGE_UNICODE: u16 = 0x04B0;

/// Fixed file version (major, minor, build, revision) reported by the
/// synthetic resource and `VS_FIXEDFILEINFO`.
pub const FILE_VERSION: (u16, u16, u16, u16) = (1, 0, 0, 0);

/// String values placed in the synthetic string table, in resource order.
pub const VERSION_STRINGS: &[(&str, &str)] = &[
    ("CompanyName", "NexArch"),
    ("FileDescription", "NexArch Guest Application"),
    ("FileVersion", "1.0.0.0"),
    ("InternalName", "guest"),
    ("LegalCopyright", "Copyright (C) NexArch contributors"),
    ("OriginalFilename", "guest.exe"),
    ("ProductName", "NexArch"),
    ("ProductVersion", "1.0.0.0"),
];

fn align4(block: &mut Vec<u8>) {
    while block.len() % 4 != 0 {
        block.push(0);
    }
}

fn push_utf16(block: &mut Vec<u8>, text: &str) {
    for unit in text.encode_utf16() {
        block.extend_from_slice(&unit.to_le_bytes());
    }
    block.extend_from_slice(&0u16.to_le_bytes());
}

/// One `VS_VERSIONINFO`-shaped block: header, key, value, children.
fn block(key: &str, value: &[u8], value_length: u16, value_type: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&0u16.to_le_bytes()); // wLength, patched below
    out.extend_from_slice(&value_length.to_le_bytes());
    out.extend_from_slice(&value_type.to_le_bytes());
    push_utf16(&mut out, key);
    align4(&mut out);
    out.extend_from_slice(value);
    align4(&mut out);
    for child in children {
        out.extend_from_slice(child);
    }
    let length = out.len() as u16;
    out[..2].copy_from_slice(&length.to_le_bytes());
    out
}

/// `VS_FIXEDFILEINFO` for [`FILE_VERSION`], NT/Win32 application.
fn fixed_file_info() -> Vec<u8> {
    let (major, minor, build, revision) = FILE_VERSION;
    let values = [
        0xFEEF_04BDu32,                       // dwSignature
        0x0001_0000,                         // dwStrucVersion
        (u32::from(major) << 16) | u32::from(minor), // dwFileVersionMS
        (u32::from(build) << 16) | u32::from(revision), // dwFileVersionLS
        (u32::from(major) << 16) | u32::from(minor), // dwProductVersionMS
        (u32::from(build) << 16) | u32::from(revision), // dwProductVersionLS
        0x3F,                                // dwFileFlagsMask
        0,                                   // dwFileFlags
        0x0004_0004,                         // dwFileOS = VOS_NT_WINDOWS32
        1,                                   // dwFileType = VFT_APP
        0,                                   // dwFileSubtype
        0,                                   // dwFileDateMS
        0,                                   // dwFileDateLS
    ];
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Build the complete synthetic `VS_VERSIONINFO` resource.
pub fn build_version_info() -> Vec<u8> {
    let translation = {
        let mut value = Vec::with_capacity(4);
        value.extend_from_slice(&LANG_EN_US.to_le_bytes());
        value.extend_from_slice(&CODEPAGE_UNICODE.to_le_bytes());
        block("Translation", &value, 4, 0, &[])
    };
    let var_file_info = block("VarFileInfo", &[], 0, 1, &[translation]);

    let mut string_children = Vec::new();
    for (name, text) in VERSION_STRINGS {
        let units = text.encode_utf16().count() as u16 + 1; // including NUL
        let mut value = Vec::new();
        push_utf16(&mut value, text);
        string_children.push(block(name, &value, units, 1, &[]));
    }
    let string_table = block(
        &format!("{LANG_EN_US:04X}{CODEPAGE_UNICODE:04X}"),
        &[],
        0,
        1,
        &string_children,
    );
    let string_file_info = block("StringFileInfo", &[], 0, 1, &[string_table]);

    block(
        "VS_VERSION_INFO",
        &fixed_file_info(),
        52,
        0,
        &[var_file_info, string_file_info],
    )
}

/// A parsed block header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockInfo {
    /// Guest address of the block header.
    pub address: u64,
    /// Total block length in bytes (`wLength`).
    pub length: u64,
    /// Guest address of the value.
    pub value_address: u64,
    /// Value length in bytes (`wValueLength` scaled by `wType`).
    pub value_bytes: u64,
    /// Raw `wValueLength` (words for text values).
    pub value_length: u16,
    /// `wType` (1 = text).
    pub value_type: u16,
    /// `szKey` decoded to UTF-8.
    pub key: String,
}

fn align4_u64(value: u64) -> u64 {
    value.saturating_add(3) & !3
}

/// Parse one block at `address`, bounded by `limit` (exclusive end address).
pub fn parse_block(mem: &dyn GuestMemory, address: u64, limit: u64) -> Option<BlockInfo> {
    if address < limit.saturating_sub(6) {
        let length = u64::from(mem.read_u16(address).ok()?);
        let value_length = mem.read_u16(address + 2).ok()?;
        let value_type = mem.read_u16(address + 4).ok()?;
        let block_end = address.checked_add(length)?;
        if length < 6 || block_end > limit {
            return None;
        }
        let mut key_units = Vec::new();
        let mut cursor = address + 6;
        while cursor + 2 <= block_end && key_units.len() < 128 {
            let unit = mem.read_u16(cursor).ok()?;
            cursor += 2;
            if unit == 0 {
                break;
            }
            key_units.push(unit);
        }
        let value_address = align4_u64(cursor);
        let value_bytes = if value_type == 1 {
            u64::from(value_length) * 2
        } else {
            u64::from(value_length)
        };
        if value_address.saturating_add(value_bytes) > block_end {
            return None;
        }
        Some(BlockInfo {
            address,
            length,
            value_address,
            value_bytes,
            value_length,
            value_type,
            key: String::from_utf16_lossy(&key_units),
        })
    } else {
        None
    }
}

impl BlockInfo {
    /// Guest address just past this block (start of the next sibling).
    fn end(&self) -> u64 {
        self.address.saturating_add(self.length)
    }

    /// Guest address of the first child block (after value padding).
    fn children_start(&self) -> u64 {
        align4_u64(self.value_address + self.value_bytes)
    }
}

/// Find the child of `parent` whose key matches `key` (case-insensitive).
pub fn find_child(mem: &dyn GuestMemory, parent: &BlockInfo, key: &str) -> Option<BlockInfo> {
    let mut cursor = parent.children_start();
    let end = parent.end();
    while cursor + 6 <= end {
        let child = parse_block(mem, cursor, end)?;
        if child.key.eq_ignore_ascii_case(key) {
            return Some(child);
        }
        cursor = align4_u64(child.end());
    }
    None
}

/// Resolve a `VerQueryValue` sub-block path.
///
/// Returns `(guest address, reported length)` where the length follows the
/// documented convention: bytes for the root block and translation array,
/// characters (including the terminating NUL) for string values. The empty
/// string and `\` both address the root block.
pub fn query(mem: &dyn GuestMemory, root: u64, sub_block: &str) -> Option<(u64, u64)> {
    let root_block = parse_block(mem, root, u64::MAX)?;
    let trimmed = sub_block.trim_start_matches('\\');
    if trimmed.is_empty() {
        return Some((root_block.value_address, root_block.value_bytes));
    }
    let mut current = root_block;
    for component in trimmed.split('\\') {
        current = find_child(mem, &current, component)?;
    }
    let reported = if current.value_type == 1 {
        u64::from(current.value_length)
    } else {
        current.value_bytes
    };
    Some((current.value_address, reported))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::FlatMemory;

    fn flat(block: &[u8]) -> FlatMemory {
        FlatMemory::from_bytes(0x1000, block.to_vec())
    }

    #[test]
    fn block_is_a_complete_version_info_tree() {
        let bytes = build_version_info();
        let mem = flat(&bytes);
        let root = parse_block(&mem, 0x1000, 0x1000 + bytes.len() as u64).unwrap();
        assert_eq!(root.key, "VS_VERSION_INFO");
        assert_eq!(root.value_bytes, 52);
        // Root value is the fixed info with our signature and version.
        assert_eq!(mem.read_u32(root.value_address).unwrap(), 0xFEEF_04BD);
        assert_eq!(
            mem.read_u32(root.value_address + 8).unwrap(),
            0x0001_0000
        );
        // VarFileInfo\Translation carries (0x0409, 0x04B0).
        let (translation, len) = query(&mem, 0x1000, "\\VarFileInfo\\Translation").unwrap();
        assert_eq!(len, 4);
        assert_eq!(mem.read_u16(translation).unwrap(), LANG_EN_US);
        assert_eq!(mem.read_u16(translation + 2).unwrap(), CODEPAGE_UNICODE);
        // String values report a character count including the NUL.
        let (text, len) =
            query(&mem, 0x1000, "\\StringFileInfo\\040904B0\\FileDescription").unwrap();
        assert_eq!(len, "NexArch Guest Application".len() as u64 + 1);
        let mut units = Vec::new();
        for i in 0..len {
            units.push(mem.read_u16(text + i * 2).unwrap());
        }
        assert_eq!(
            String::from_utf16(&units[..units.len() - 1]).unwrap(),
            "NexArch Guest Application"
        );
    }

    #[test]
    fn queries_are_case_insensitive_and_reject_unknown_paths() {
        let bytes = build_version_info();
        let mem = flat(&bytes);
        assert!(query(&mem, 0x1000, "\\stringfileinfo\\040904b0\\productname").is_some());
        assert!(query(&mem, 0x1000, "\\StringFileInfo\\040904B0\\NoSuchValue").is_none());
        assert!(query(&mem, 0x1000, "\\StringFileInfo\\000004E4\\ProductName").is_none());
        assert!(query(&mem, 0x1000, "\\VarFileInfo\\Nope").is_none());
    }

    #[test]
    fn empty_and_root_paths_address_the_fixed_info() {
        let bytes = build_version_info();
        let mem = flat(&bytes);
        let root = query(&mem, 0x1000, "\\").unwrap();
        let empty = query(&mem, 0x1000, "").unwrap();
        assert_eq!(root, empty);
        assert_eq!(root.1, 52);
    }
}
