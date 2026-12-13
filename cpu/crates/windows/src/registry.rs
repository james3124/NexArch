//! Sandboxed registry: keys, typed values, deterministic persistence.
//!
//! The store is a purely in-process tree keyed by canonical hive paths
//! (`HKEY_LOCAL_MACHINE\Software\...`).  There is no host registry and no
//! filesystem path translation: a registry path can never name a host
//! file.  Components that are empty, `.` or `..`, or contain control
//! characters are rejected, as is any prefix that is not one of the five
//! Win32 hives (long or short form) — so `C:\...`, `\\server\...` and
//! `HKLM\..\..\evil` cannot escape the store.
//!
//! Key and value names are case-insensitive but case-preserving (the
//! first-seen spelling is kept for display/enumeration).
//!
//! Persistence is a deterministic line-based hex dump (see
//! [`RegistryStore::serialize`]): keys and values are sorted, there are
//! no timestamps, so equal stores serialize byte-identically.  A store
//! created with [`RegistryStore::with_backing_file`] loads if the file
//! exists and re-saves after every successful mutation.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error_codes::*;
use crate::handle::{HandleTable, KernelObject};

/// Failures of the registry store, carrying Win32 codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegError {
    /// `ERROR_FILE_NOT_FOUND` (2): missing key or value.
    FileNotFound,
    /// `ERROR_ACCESS_DENIED` (5): insufficient `samDesired` access,
    /// deleting a hive root or a key that still has subkeys.
    AccessDenied,
    /// `ERROR_INVALID_HANDLE` (6): unknown/closed key handle.
    InvalidHandle,
    /// `ERROR_INVALID_PARAMETER` (87): malformed path/name, unknown hive,
    /// corrupt persistence file, no backing file configured.
    InvalidParameter(String),
    /// `ERROR_DISK_FULL` (112): host `ENOSPC` while saving.
    DiskFull,
    /// Host I/O failure while saving/loading (mapped to access denied,
    /// except `ENOSPC` which maps to [`Self::DiskFull`]).
    Io(String),
}

impl RegError {
    /// Win32 error code for this failure.
    #[must_use]
    pub const fn win32_code(&self) -> u32 {
        match self {
            Self::FileNotFound => ERROR_FILE_NOT_FOUND,
            Self::AccessDenied => ERROR_ACCESS_DENIED,
            Self::InvalidHandle => ERROR_INVALID_HANDLE,
            Self::InvalidParameter(_) => ERROR_INVALID_PARAMETER,
            Self::DiskFull => ERROR_DISK_FULL,
            Self::Io(_) => ERROR_ACCESS_DENIED,
        }
    }
}

impl fmt::Display for RegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileNotFound => f.write_str("registry key or value not found"),
            Self::AccessDenied => f.write_str("registry access denied"),
            Self::InvalidHandle => f.write_str("invalid registry handle"),
            Self::InvalidParameter(msg) => write!(f, "invalid parameter: {msg}"),
            Self::DiskFull => f.write_str("disk full"),
            Self::Io(msg) => write!(f, "registry io error: {msg}"),
        }
    }
}

impl std::error::Error for RegError {}

/// Result alias for registry operations.
pub type RegResult<T> = Result<T, RegError>;

fn invalid(message: &str) -> RegError {
    RegError::InvalidParameter(message.to_owned())
}

/// Registry value types (`REG_SZ` and friends).  Unknown type numbers are
/// preserved verbatim as [`RegType::Unknown`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegType {
    /// `REG_NONE` (0).
    None,
    /// `REG_SZ` (1).
    Sz,
    /// `REG_EXPAND_SZ` (2).
    ExpandSz,
    /// `REG_BINARY` (3).
    Binary,
    /// `REG_DWORD` (4), little-endian.
    Dword,
    /// `REG_DWORD_BIG_ENDIAN` (5).
    DwordBigEndian,
    /// `REG_MULTI_SZ` (7).
    MultiSz,
    /// `REG_QWORD` (11), little-endian.
    Qword,
    /// Any other type number, preserved as-is.
    Unknown(u32),
}

impl RegType {
    /// Map a Win32 type number to a value type (`0` becomes `None`).
    #[must_use]
    pub const fn from_u32(value: u32) -> Self {
        match value {
            REG_NONE => Self::None,
            REG_SZ => Self::Sz,
            REG_EXPAND_SZ => Self::ExpandSz,
            REG_BINARY => Self::Binary,
            REG_DWORD => Self::Dword,
            REG_DWORD_BIG_ENDIAN => Self::DwordBigEndian,
            REG_MULTI_SZ => Self::MultiSz,
            REG_QWORD => Self::Qword,
            other => Self::Unknown(other),
        }
    }

    /// Win32 type number for this value type.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::None => REG_NONE,
            Self::Sz => REG_SZ,
            Self::ExpandSz => REG_EXPAND_SZ,
            Self::Binary => REG_BINARY,
            Self::Dword => REG_DWORD,
            Self::DwordBigEndian => REG_DWORD_BIG_ENDIAN,
            Self::MultiSz => REG_MULTI_SZ,
            Self::Qword => REG_QWORD,
            Self::Unknown(n) => n,
        }
    }
}

/// One registry value: a type plus its raw data bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegValue {
    /// Value type.
    pub value_type: RegType,
    /// Raw data bytes, exactly as stored.
    pub data: Vec<u8>,
}

impl RegValue {
    /// A value of an arbitrary type with raw bytes.
    #[must_use]
    pub fn raw(value_type: RegType, data: Vec<u8>) -> Self {
        Self { value_type, data }
    }

    /// `REG_SZ` from a string (stored NUL-terminated, as Win32 expects).
    #[must_use]
    pub fn sz(text: &str) -> Self {
        let mut data = text.as_bytes().to_vec();
        data.push(0);
        Self {
            value_type: RegType::Sz,
            data,
        }
    }

    /// `REG_EXPAND_SZ` from a string (stored NUL-terminated).
    #[must_use]
    pub fn expand_sz(text: &str) -> Self {
        let mut data = text.as_bytes().to_vec();
        data.push(0);
        Self {
            value_type: RegType::ExpandSz,
            data,
        }
    }

    /// `REG_BINARY` from raw bytes.
    #[must_use]
    pub fn binary(data: impl Into<Vec<u8>>) -> Self {
        Self {
            value_type: RegType::Binary,
            data: data.into(),
        }
    }

    /// `REG_DWORD` from a `u32` (little-endian).
    #[must_use]
    pub fn dword(value: u32) -> Self {
        Self {
            value_type: RegType::Dword,
            data: value.to_le_bytes().to_vec(),
        }
    }

    /// `REG_QWORD` from a `u64` (little-endian).
    #[must_use]
    pub fn qword(value: u64) -> Self {
        Self {
            value_type: RegType::Qword,
            data: value.to_le_bytes().to_vec(),
        }
    }

    /// `REG_MULTI_SZ` from a list of strings (each NUL-terminated, plus a
    /// final empty string terminator).
    #[must_use]
    pub fn multi_sz(items: &[&str]) -> Self {
        let mut data = Vec::new();
        for item in items {
            data.extend_from_slice(item.as_bytes());
            data.push(0);
        }
        data.push(0);
        Self {
            value_type: RegType::MultiSz,
            data,
        }
    }

    /// The value type.
    #[must_use]
    pub const fn ty(&self) -> RegType {
        self.value_type
    }

    /// Decode as a string, stripping trailing NULs.  `None` when the data
    /// is not valid UTF-8.
    #[must_use]
    pub fn as_sz(&self) -> Option<String> {
        let end = self.data.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        String::from_utf8(self.data[..end].to_vec()).ok()
    }

    /// Decode a `REG_MULTI_SZ` into its strings.
    #[must_use]
    pub fn as_multi_sz(&self) -> Vec<String> {
        self.data
            .split(|b| *b == 0)
            .take_while(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect()
    }

    /// Decode as `REG_DWORD` (little-endian); needs at least 4 bytes.
    #[must_use]
    pub fn as_dword(&self) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(..4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }

    /// Decode as `REG_QWORD` (little-endian); needs at least 8 bytes.
    #[must_use]
    pub fn as_qword(&self) -> Option<u64> {
        let bytes: [u8; 8] = self.data.get(..8)?.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }
}

/// A named registry value as returned by enumeration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryValue {
    /// Value name (empty for the default value).
    pub name: String,
    /// Typed data.
    pub value: RegValue,
}

const HIVES: [(&str, &str, u64); 5] = [
    ("HKEY_CLASSES_ROOT", "HKCR", HKEY_CLASSES_ROOT),
    ("HKEY_CURRENT_USER", "HKCU", HKEY_CURRENT_USER),
    ("HKEY_LOCAL_MACHINE", "HKLM", HKEY_LOCAL_MACHINE),
    ("HKEY_USERS", "HKU", HKEY_USERS),
    ("HKEY_CURRENT_CONFIG", "HKCC", HKEY_CURRENT_CONFIG),
];

/// Map a predefined root handle value to its hive path.
#[must_use]
pub fn predefined_hive(handle: u64) -> Option<&'static str> {
    HIVES
        .iter()
        .find(|(_, _, value)| *value == handle)
        .map(|(long, _, _)| *long)
}

fn hive_for_component(component: &str) -> Option<&'static str> {
    HIVES
        .iter()
        .find(|(long, short, _)| {
            component.eq_ignore_ascii_case(long) || component.eq_ignore_ascii_case(short)
        })
        .map(|(long, _, _)| *long)
}

fn validate_component(component: &str) -> RegResult<()> {
    if component.is_empty() || component == "." || component == ".." {
        return Err(invalid("empty or dot registry component"));
    }
    if component.chars().any(|c| c.is_control()) {
        return Err(invalid("control character in registry name"));
    }
    Ok(())
}

/// Canonicalize a full registry path to display form
/// (`HKEY_LOCAL_MACHINE\Software\...`, hive in long uppercase form).
/// Short hive names (`HKLM`) are accepted.  Anything that is not a hive
/// path — host paths, UNC, `..` components — is rejected.
pub fn normalize_key_path(path: &str) -> RegResult<String> {
    let trimmed = path.trim_matches('\\');
    if trimmed.is_empty() {
        return Err(invalid("empty registry path"));
    }
    let mut parts = trimmed.split('\\');
    let Some(first) = parts.next() else {
        return Err(invalid("empty registry path"));
    };
    let Some(hive) = hive_for_component(first) else {
        return Err(invalid("registry path must start with a hive"));
    };
    let mut out = hive.to_owned();
    for part in parts {
        validate_component(part)?;
        out.push('\\');
        out.push_str(part);
    }
    Ok(out)
}

/// Join a hive/base display path with a relative subkey, canonicalizing
/// the result.  An empty subkey yields the base itself.
pub fn join_key_path(base_display: &str, subkey: &str) -> RegResult<String> {
    // Reject absolute-looking subkeys (UNC `\\srv\...`, extended
    // `\\?\...`, drive `C:\...`): they are host paths, not subkeys.
    let slashed = subkey.replace('/', "\\");
    if slashed.starts_with("\\\\") {
        return Err(invalid("absolute subkey path"));
    }
    let subkey = subkey.trim_matches('\\');
    if subkey.is_empty() {
        return normalize_key_path(base_display);
    }
    let first = subkey.split('\\').next().unwrap_or("");
    let first_bytes = first.as_bytes();
    if first_bytes.len() >= 2 && first_bytes[0].is_ascii_alphabetic() && first_bytes[1] == b':' {
        return Err(invalid("absolute subkey path"));
    }
    normalize_key_path(&format!("{base_display}\\{subkey}"))
}

fn normalized(path_display: &str) -> String {
    path_display.to_ascii_lowercase()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ValueData {
    display_name: String,
    value: RegValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyData {
    display_path: String,
    values: BTreeMap<String, ValueData>,
}

#[derive(Clone, Debug)]
struct OpenKey {
    path: String, // normalized (lowercase) full path
    access: u32,
}

/// The sandboxed registry store.
#[derive(Debug, Default)]
pub struct RegistryStore {
    keys: BTreeMap<String, KeyData>,
    handles: BTreeMap<u64, OpenKey>,
    /// Duplicated-handle aliases: alias handle → canonical handle
    /// (registered by `DuplicateHandle`; aliases resolve for all
    /// Reg*ByHandle operations).
    aliases: BTreeMap<u64, u64>,
    backing_path: Option<PathBuf>,
}

impl RegistryStore {
    /// An empty in-memory store with the five hive roots present.
    #[must_use]
    pub fn new() -> Self {
        let mut store = Self {
            keys: BTreeMap::new(),
            handles: BTreeMap::new(),
            aliases: BTreeMap::new(),
            backing_path: None,
        };
        store.insert_hives();
        store
    }

    fn insert_hives(&mut self) {
        for (long, _, _) in HIVES {
            self.keys
                .entry(normalized(long))
                .or_insert_with(|| KeyData {
                    display_path: long.to_owned(),
                    values: BTreeMap::new(),
                });
        }
    }

    /// A store backed by `path`: loads it when it exists (an absent file
    /// starts empty) and saves after every successful mutation.
    pub fn with_backing_file(path: impl Into<PathBuf>) -> RegResult<Self> {
        let path = path.into();
        let mut store = Self::new();
        store.backing_path = Some(path.clone());
        match fs::read(&path) {
            Ok(bytes) => store.load_snapshot(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(map_io(&e)),
        }
        Ok(store)
    }

    /// Load a store from a persistence file written by [`Self::save`].
    /// The resulting store is not backed (call [`Self::set_backing_file`]
    /// or [`Self::save_to`] to persist again).
    pub fn load_from(path: impl Into<PathBuf>) -> RegResult<Self> {
        let path = path.into();
        let bytes = fs::read(&path).map_err(|e| map_io(&e))?;
        let mut store = Self::new();
        store.load_snapshot(&bytes)?;
        Ok(store)
    }

    /// Point this store at a backing file, loading it if it exists.
    pub fn set_backing_file(&mut self, path: impl Into<PathBuf>) -> RegResult<()> {
        let path = path.into();
        match fs::read(&path) {
            Ok(bytes) => {
                let snapshot = self.serialize();
                if let Err(e) = self.load_snapshot(&bytes) {
                    let _ = self.load_snapshot(&snapshot);
                    return Err(e);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(map_io(&e)),
        }
        self.backing_path = Some(path);
        Ok(())
    }

    /// Backing file, if any.
    #[must_use]
    pub fn backing_path(&self) -> Option<&Path> {
        self.backing_path.as_deref()
    }

    /// Deterministic serialization (see module docs).  Equal stores
    /// produce byte-identical output.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::from(&b"NEXREG1\n"[..]);
        for (norm, key) in &self.keys {
            out.extend_from_slice(b"KEY ");
            out.extend_from_slice(hex_encode(key.display_path.as_bytes()).as_bytes());
            out.push(b'\n');
            for value in key.values.values() {
                out.extend_from_slice(b"VALUE ");
                out.extend_from_slice(hex_encode(norm.as_bytes()).as_bytes());
                out.push(b' ');
                out.extend_from_slice(hex_encode(value.display_name.as_bytes()).as_bytes());
                out.push(b' ');
                out.extend_from_slice(value.value.value_type.as_u32().to_string().as_bytes());
                out.push(b' ');
                out.extend_from_slice(hex_encode(&value.value.data).as_bytes());
                out.push(b'\n');
            }
        }
        out.extend_from_slice(b"END\n");
        out
    }

    /// Replace the store contents from [`Self::serialize`] output.
    /// On error the store is left unchanged.
    pub fn load_snapshot(&mut self, bytes: &[u8]) -> RegResult<()> {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("not a registry snapshot"))?;
        let mut lines = text.lines();
        match lines.next() {
            Some("NEXREG1") => {}
            _ => return Err(invalid("bad registry snapshot magic")),
        }
        let mut keys: BTreeMap<String, KeyData> = BTreeMap::new();
        let mut saw_end = false;
        for line in lines {
            if line == "END" {
                saw_end = true;
                break;
            }
            if let Some(hex) = line.strip_prefix("KEY ") {
                let raw = hex_decode(hex).ok_or_else(|| invalid("bad KEY hex"))?;
                let display = String::from_utf8(raw).map_err(|_| invalid("KEY not UTF-8"))?;
                let canonical = normalize_key_path(&display)?;
                keys.entry(normalized(&canonical)).or_insert(KeyData {
                    display_path: canonical,
                    values: BTreeMap::new(),
                });
            } else if let Some(rest) = line.strip_prefix("VALUE ") {
                let fields: Vec<&str> = rest.split(' ').collect();
                if fields.len() != 4 {
                    return Err(invalid("bad VALUE line"));
                }
                let key_raw = hex_decode(fields[0]).ok_or_else(|| invalid("bad VALUE key hex"))?;
                let key_norm =
                    String::from_utf8(key_raw).map_err(|_| invalid("VALUE key not UTF-8"))?;
                let name_raw =
                    hex_decode(fields[1]).ok_or_else(|| invalid("bad VALUE name hex"))?;
                let name =
                    String::from_utf8(name_raw).map_err(|_| invalid("VALUE name not UTF-8"))?;
                let ty: u32 = fields[2].parse().map_err(|_| invalid("bad VALUE type"))?;
                let data = hex_decode(fields[3]).ok_or_else(|| invalid("bad VALUE data hex"))?;
                let Some(key) = keys.get_mut(&key_norm) else {
                    return Err(invalid("VALUE for unknown key"));
                };
                key.values.insert(
                    name.to_ascii_lowercase(),
                    ValueData {
                        display_name: name,
                        value: RegValue {
                            value_type: RegType::from_u32(ty),
                            data,
                        },
                    },
                );
            } else {
                return Err(invalid("unknown snapshot line"));
            }
        }
        if !saw_end {
            return Err(invalid("truncated registry snapshot"));
        }
        // Hives always exist, even in an otherwise empty snapshot.
        for (long, _, _) in HIVES {
            keys.entry(normalized(long)).or_insert(KeyData {
                display_path: long.to_owned(),
                values: BTreeMap::new(),
            });
        }
        self.keys = keys;
        Ok(())
    }

    /// Save to the backing file (atomically via a `.tmp` sibling + rename).
    pub fn save(&self) -> RegResult<()> {
        let Some(path) = &self.backing_path else {
            return Err(invalid("registry store has no backing file"));
        };
        self.save_to(path.clone())
    }

    /// Save to an explicit path (atomically via a `.tmp` sibling + rename).
    pub fn save_to(&self, path: impl Into<PathBuf>) -> RegResult<()> {
        let path = path.into();
        let bytes = self.serialize();
        let mut tmp_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "registry".to_owned());
        tmp_name.push_str(".tmp");
        let tmp = path.with_file_name(tmp_name);
        fs::write(&tmp, &bytes).map_err(|e| map_io(&e))?;
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            map_io(&e)
        })
    }

    /// Run a mutation, persisting afterwards when backed.  On a save
    /// failure the in-memory state is rolled back from the snapshot.
    fn transact<T>(&mut self, mutation: impl FnOnce(&mut Self) -> RegResult<T>) -> RegResult<T> {
        if self.backing_path.is_none() {
            return mutation(self);
        }
        let snapshot = self.serialize();
        let result = mutation(self)?;
        if let Err(e) = self.save() {
            let _ = self.load_snapshot(&snapshot);
            return Err(e);
        }
        Ok(result)
    }

    // ----- path-based operations ----------------------------------------

    /// Whether a key exists at `path`.
    #[must_use]
    pub fn key_exists(&self, path: &str) -> bool {
        normalize_key_path(path).is_ok_and(|d| self.keys.contains_key(&normalized(&d)))
    }

    /// All key display paths, sorted by normalized path.
    #[must_use]
    pub fn key_paths(&self) -> Vec<String> {
        self.keys.values().map(|k| k.display_path.clone()).collect()
    }

    fn ensure_key(display: &str) -> RegResult<Vec<String>> {
        // Display paths of every ancestor including `display` itself.
        let mut parts = display.split('\\');
        let Some(hive) = parts.next() else {
            return Err(invalid("bad display path"));
        };
        let mut out = vec![hive.to_owned()];
        let mut current = hive.to_owned();
        for part in parts {
            current.push('\\');
            current.push_str(part);
            out.push(current.clone());
        }
        Ok(out)
    }

    fn create_key_inner(&mut self, display: &str) -> RegResult<bool> {
        // Returns true when the key was newly created.
        let ancestors = Self::ensure_key(display)?;
        let existed = self.keys.contains_key(&normalized(display));
        for ancestor in ancestors {
            self.keys
                .entry(normalized(&ancestor))
                .or_insert_with(|| KeyData {
                    display_path: ancestor,
                    values: BTreeMap::new(),
                });
        }
        Ok(!existed)
    }

    /// Create `path` and any intermediate keys.  Returns true if the
    /// final key was newly created.
    pub fn create_key_path(&mut self, path: &str) -> RegResult<bool> {
        let display = normalize_key_path(path)?;
        self.transact(|store| store.create_key_inner(&display))
    }

    fn set_value_inner(
        &mut self,
        display_path: &str,
        name: &str,
        value: RegValue,
    ) -> RegResult<()> {
        if name.contains('\\') || name.chars().any(|c| c.is_control()) {
            return Err(invalid("bad value name"));
        }
        let key = self
            .keys
            .get_mut(&normalized(display_path))
            .ok_or(RegError::FileNotFound)?;
        let entry = key
            .values
            .entry(name.to_ascii_lowercase())
            .or_insert_with(|| ValueData {
                display_name: name.to_owned(),
                value: value.clone(),
            });
        entry.value = value;
        Ok(())
    }

    /// Set a value on an existing key.
    pub fn set_value(&mut self, path: &str, name: &str, value: RegValue) -> RegResult<()> {
        let display = normalize_key_path(path)?;
        if !self.keys.contains_key(&normalized(&display)) {
            return Err(RegError::FileNotFound);
        }
        self.transact(|store| store.set_value_inner(&display, name, value))
    }

    /// Read a value from an existing key.
    pub fn get_value(&self, path: &str, name: &str) -> RegResult<RegValue> {
        let display = normalize_key_path(path)?;
        let key = self
            .keys
            .get(&normalized(&display))
            .ok_or(RegError::FileNotFound)?;
        key.values
            .get(&name.to_ascii_lowercase())
            .map(|v| v.value.clone())
            .ok_or(RegError::FileNotFound)
    }

    /// Delete a value.  Returns true when it existed.
    pub fn delete_value(&mut self, path: &str, name: &str) -> RegResult<bool> {
        let display = normalize_key_path(path)?;
        if !self.keys.contains_key(&normalized(&display)) {
            return Err(RegError::FileNotFound);
        }
        let norm = normalized(&display);
        let lower = name.to_ascii_lowercase();
        self.transact(|store| {
            let removed = store
                .keys
                .get_mut(&norm)
                .map(|k| k.values.remove(&lower).is_some())
                .unwrap_or(false);
            Ok(removed)
        })
    }

    fn delete_key_inner(&mut self, display: &str) -> RegResult<()> {
        let norm = normalized(display);
        if HIVES.iter().any(|(long, _, _)| norm == normalized(long)) {
            return Err(RegError::AccessDenied);
        }
        if !self.keys.contains_key(&norm) {
            return Err(RegError::FileNotFound);
        }
        let prefix = format!("{norm}\\");
        if self.keys.keys().any(|k| k.starts_with(&prefix)) {
            return Err(RegError::AccessDenied);
        }
        self.keys.remove(&norm);
        Ok(())
    }

    /// Delete a key (it must have no subkeys; hives cannot be deleted).
    pub fn delete_key_path(&mut self, path: &str) -> RegResult<()> {
        let display = normalize_key_path(path)?;
        self.transact(|store| store.delete_key_inner(&display))
    }

    /// All values of a key, sorted by (lowercased) name.
    pub fn enum_values(&self, path: &str) -> RegResult<Vec<RegistryValue>> {
        let display = normalize_key_path(path)?;
        let key = self
            .keys
            .get(&normalized(&display))
            .ok_or(RegError::FileNotFound)?;
        Ok(key
            .values
            .values()
            .map(|v| RegistryValue {
                name: v.display_name.clone(),
                value: v.value.clone(),
            })
            .collect())
    }

    /// Direct subkey names (final component only), sorted.
    pub fn enum_subkey_names(&self, path: &str) -> RegResult<Vec<String>> {
        let display = normalize_key_path(path)?;
        let norm = normalized(&display);
        if !self.keys.contains_key(&norm) {
            return Err(RegError::FileNotFound);
        }
        let prefix = format!("{norm}\\");
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for (candidate_norm, candidate) in &self.keys {
            if let Some(rest) = candidate_norm.strip_prefix(&prefix) {
                let first = rest.split('\\').next().unwrap_or(rest);
                // Display spelling of the direct child.
                let display_rest = candidate
                    .display_path
                    .strip_prefix(&display)
                    .and_then(|r| r.strip_prefix('\\'))
                    .unwrap_or(rest);
                let child_display = display_rest
                    .split('\\')
                    .next()
                    .unwrap_or(display_rest)
                    .to_owned();
                seen.entry(first.to_owned()).or_insert(child_display);
            }
        }
        Ok(seen.into_values().collect())
    }

    // ----- handle-based operations ----------------------------------------

    fn allocate_handle(&mut self, display: &str, access: u32, handles: &mut HandleTable) -> u64 {
        let handle = handles.insert(KernelObject::RegistryKey {
            path: display.to_owned(),
        });
        self.handles.insert(
            handle,
            OpenKey {
                path: normalized(display),
                access,
            },
        );
        handle
    }

    /// `RegCreateKeyEx` semantics: create or open, reporting the
    /// disposition (`REG_CREATED_NEW_KEY` / `REG_OPENED_EXISTING_KEY`).
    /// Extract the subtree at `base_display` into a fresh store whose keys
    /// live under a synthetic `HKEY_LOCAL_MACHINE` root (the saved-hive
    /// layout `RegSaveKey` writes and `RegLoadKey` reads back).
    pub fn extract_subtree(&self, base_display: &str) -> RegResult<RegistryStore> {
        let base = normalize_key_path(base_display)?;
        let base_segs: Vec<String> = base.split('\\').map(normalized).collect();
        let mut out = RegistryStore::new();
        for path in self.key_paths() {
            let display_segs: Vec<&str> = path.split('\\').collect();
            let norm_segs: Vec<String> = display_segs.iter().map(|s| normalized(s)).collect();
            if norm_segs.len() < base_segs.len() || norm_segs[..base_segs.len()] != base_segs[..]
            {
                continue;
            }
            let rel = &display_segs[base_segs.len()..];
            let dest = if rel.is_empty() {
                "HKEY_LOCAL_MACHINE".to_owned()
            } else {
                format!("HKEY_LOCAL_MACHINE\\{}", rel.join("\\"))
            };
            out.create_key_path(&dest)?;
            for entry in self.enum_values(&path)? {
                out.set_value(&dest, &entry.name, entry.value.clone())?;
            }
        }
        Ok(out)
    }

    /// Graft a store produced by [`Self::extract_subtree`] under
    /// `base_display` (the `RegLoadKey` counterpart): keys created or
    /// overwritten by the subtree, values copied over.
    pub fn graft_subtree(&mut self, base_display: &str, sub: &RegistryStore) -> RegResult<()> {
        let base = normalize_key_path(base_display)?;
        for path in sub.key_paths() {
            let segs: Vec<&str> = path.split('\\').collect();
            if normalized(segs[0]) != normalized("HKEY_LOCAL_MACHINE") {
                continue;
            }
            let dest = if segs.len() == 1 {
                base.clone()
            } else {
                format!("{base}\\{}", segs[1..].join("\\"))
            };
            self.create_key_path(&dest)?;
            for entry in sub.enum_values(&path)? {
                self.set_value(&dest, &entry.name, entry.value.clone())?;
            }
        }
        Ok(())
    }

    pub fn create_key_ex(
        &mut self,
        path: &str,
        access: u32,
        handles: &mut HandleTable,
    ) -> RegResult<(u64, u32)> {
        let display = normalize_key_path(path)?;
        let created = self.transact(|store| store.create_key_inner(&display))?;
        let handle = self.allocate_handle(&display, access, handles);
        Ok((
            handle,
            if created {
                REG_CREATED_NEW_KEY
            } else {
                REG_OPENED_EXISTING_KEY
            },
        ))
    }

    /// Create or open a key and return its handle.
    pub fn create_key(
        &mut self,
        path: &str,
        access: u32,
        handles: &mut HandleTable,
    ) -> RegResult<u64> {
        Ok(self.create_key_ex(path, access, handles)?.0)
    }

    /// Open an existing key.
    pub fn open_key(
        &mut self,
        path: &str,
        access: u32,
        handles: &mut HandleTable,
    ) -> RegResult<u64> {
        let display = normalize_key_path(path)?;
        if !self.keys.contains_key(&normalized(&display)) {
            return Err(RegError::FileNotFound);
        }
        Ok(self.allocate_handle(&display, access, handles))
    }

    /// Resolve a (possibly duplicated) handle to its canonical key.
    fn resolve_alias(&self, handle: u64) -> u64 {
        let mut current = handle;
        for _ in 0..32 {
            match self.aliases.get(&current) {
                Some(&next) if next != current => current = next,
                _ => break,
            }
        }
        current
    }

    /// Register `alias` (from `DuplicateHandle`) as sharing the open
    /// key behind `canonical`.
    pub fn register_alias(&mut self, alias: u64, canonical: u64) {
        let canonical = self.resolve_alias(canonical);
        if alias != canonical && self.handles.contains_key(&canonical) {
            self.aliases.insert(alias, canonical);
        }
    }

    /// Whether `handle` is a live key handle held by this store
    /// (predefined hive handles are not counted).
    #[must_use]
    pub fn is_open(&self, handle: u64) -> bool {
        self.handles.contains_key(&self.resolve_alias(handle))
    }

    /// Resolve a handle (real or predefined) to
    /// `(normalized path, access mask)`.  Predefined hives grant all access.
    pub fn resolve_handle(&self, handle: u64) -> RegResult<(String, u32)> {
        if let Some(open) = self.handles.get(&self.resolve_alias(handle)) {
            return Ok((open.path.clone(), open.access));
        }
        if let Some(hive) = predefined_hive(handle) {
            return Ok((normalized(hive), KEY_ALL_ACCESS));
        }
        Err(RegError::InvalidHandle)
    }

    /// Close a key handle, removing it from `handles` too.  Predefined
    /// hive handles cannot be closed.
    pub fn close_key(&mut self, handle: u64, handles: &mut HandleTable) -> RegResult<()> {
        if predefined_hive(handle).is_some() {
            return Err(RegError::InvalidHandle);
        }
        let canonical = self.resolve_alias(handle);
        if handle != canonical {
            self.aliases.remove(&handle);
            let _ = handles.close(handle);
            return Ok(());
        }
        // Canonical close with live aliases: promote the lowest one
        // (mirrors HandleTable) so the key stays usable via the alias.
        let promoted = self
            .aliases
            .iter()
            .filter(|(_, target)| **target == canonical)
            .map(|(alias, _)| *alias)
            .min();
        if let Some(promoted) = promoted {
            if let Some(open) = self.handles.remove(&canonical) {
                self.handles.insert(promoted, open);
            }
            self.aliases.remove(&promoted);
            for target in self.aliases.values_mut() {
                if *target == canonical {
                    *target = promoted;
                }
            }
            let _ = handles.close(handle);
            return Ok(());
        }
        if self.handles.remove(&handle).is_none() {
            return Err(RegError::InvalidHandle);
        }
        let _ = handles.close(handle);
        Ok(())
    }

    fn check_access(&self, handle: u64, needed: u32) -> RegResult<String> {
        let (path, access) = self.resolve_handle(handle)?;
        if access & needed != needed {
            return Err(RegError::AccessDenied);
        }
        Ok(path)
    }

    /// `RegSetValueEx` through a handle.
    pub fn set_value_by_handle(
        &mut self,
        handle: u64,
        name: &str,
        value: RegValue,
    ) -> RegResult<()> {
        let norm = self.check_access(handle, KEY_SET_VALUE)?;
        let display = self
            .keys
            .get(&norm)
            .map(|k| k.display_path.clone())
            .ok_or(RegError::FileNotFound)?;
        self.transact(|store| store.set_value_inner(&display, name, value))
    }

    /// `RegQueryValueEx` through a handle.
    pub fn query_value_by_handle(&self, handle: u64, name: &str) -> RegResult<RegValue> {
        let norm = self.check_access(handle, KEY_QUERY_VALUE)?;
        let key = self.keys.get(&norm).ok_or(RegError::FileNotFound)?;
        key.values
            .get(&name.to_ascii_lowercase())
            .map(|v| v.value.clone())
            .ok_or(RegError::FileNotFound)
    }

    /// `RegDeleteValue` through a handle.  Returns true when removed.
    pub fn delete_value_by_handle(&mut self, handle: u64, name: &str) -> RegResult<bool> {
        let norm = self.check_access(handle, KEY_SET_VALUE)?;
        if !self.keys.contains_key(&norm) {
            return Err(RegError::FileNotFound);
        }
        let lower = name.to_ascii_lowercase();
        self.transact(|store| {
            let removed = store
                .keys
                .get_mut(&norm)
                .map(|k| k.values.remove(&lower).is_some())
                .unwrap_or(false);
            Ok(removed)
        })
    }

    /// `RegDeleteKey`: delete `subkey` below the key behind `handle`.
    pub fn delete_subkey_by_handle(&mut self, handle: u64, subkey: &str) -> RegResult<()> {
        self.check_access(handle, KEY_DELETE)?;
        let (norm, _) = self.resolve_handle(handle)?;
        let display = self
            .keys
            .get(&norm)
            .map(|k| k.display_path.clone())
            .ok_or(RegError::FileNotFound)?;
        let target = join_key_path(&display, subkey)?;
        self.transact(|store| store.delete_key_inner(&target))
    }

    /// Values under a handle (`KEY_QUERY_VALUE` required).
    pub fn enum_values_by_handle(&self, handle: u64) -> RegResult<Vec<RegistryValue>> {
        let norm = self.check_access(handle, KEY_QUERY_VALUE)?;
        let key = self.keys.get(&norm).ok_or(RegError::FileNotFound)?;
        Ok(key
            .values
            .values()
            .map(|v| RegistryValue {
                name: v.display_name.clone(),
                value: v.value.clone(),
            })
            .collect())
    }

    /// Subkey names under a handle (`KEY_ENUMERATE_SUB_KEYS` required).
    pub fn enum_subkeys_by_handle(&self, handle: u64) -> RegResult<Vec<String>> {
        let norm = self.check_access(handle, KEY_ENUMERATE_SUB_KEYS)?;
        let display = self
            .keys
            .get(&norm)
            .map(|k| k.display_path.clone())
            .ok_or(RegError::FileNotFound)?;
        self.enum_subkey_names(&display)
    }
}

fn map_io(error: &std::io::Error) -> RegError {
    if error.raw_os_error() == Some(28) {
        RegError::DiskFull
    } else {
        RegError::Io(error.to_string())
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".to_owned();
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text == "-" {
        return Some(Vec::new());
    }
    let bytes = text.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path =
                std::env::temp_dir().join(format!("nexarch-wp23-reg-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn value_types_roundtrip() {
        assert_eq!(RegValue::sz("hi").as_sz().unwrap(), "hi");
        assert_eq!(RegValue::sz("hi").data, b"hi\0");
        assert_eq!(RegValue::dword(0x1122_3344).as_dword(), Some(0x1122_3344));
        assert_eq!(RegValue::dword(1).value_type, RegType::Dword);
        assert_eq!(RegValue::qword(u64::MAX).as_qword(), Some(u64::MAX));
        let multi = RegValue::multi_sz(&["a", "b c"]);
        assert_eq!(multi.as_multi_sz(), vec!["a".to_owned(), "b c".to_owned()]);
        let bin = RegValue::binary(vec![0, 255, 1]);
        assert_eq!(bin.data, vec![0, 255, 1]);
        // Unknown types are preserved numerically.
        let unknown = RegValue::raw(RegType::Unknown(99), vec![1]);
        assert_eq!(unknown.value_type.as_u32(), 99);
        assert_eq!(RegType::from_u32(99), RegType::Unknown(99));
        assert_eq!(RegValue::dword(1).as_qword(), None);
    }

    #[test]
    fn keys_values_enumeration_and_case() {
        let mut store = RegistryStore::new();
        let mut handles = HandleTable::new();
        let (h, disposition) = store
            .create_key_ex("HKLM\\Software\\Nex\\Game", KEY_ALL_ACCESS, &mut handles)
            .unwrap();
        assert_eq!(disposition, REG_CREATED_NEW_KEY);
        let (h2, disposition2) = store
            .create_key_ex(
                "hkey_local_machine\\software\\nex\\game",
                KEY_ALL_ACCESS,
                &mut handles,
            )
            .unwrap();
        assert_eq!(disposition2, REG_OPENED_EXISTING_KEY);
        store.close_key(h2, &mut handles).unwrap();

        store
            .set_value_by_handle(h, "Title", RegValue::sz("Nex"))
            .unwrap();
        store
            .set_value_by_handle(h, "count", RegValue::dword(3))
            .unwrap();
        assert_eq!(
            store
                .query_value_by_handle(h, "TITLE")
                .unwrap()
                .as_sz()
                .unwrap(),
            "Nex"
        );
        let values = store.enum_values_by_handle(h).unwrap();
        let names: Vec<&str> = values.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["count", "Title"]); // sorted by lowercase name
        let subkeys = store.enum_subkeys_by_handle(HKEY_LOCAL_MACHINE).unwrap();
        assert!(subkeys.contains(&"Software".to_owned()));

        assert!(store.delete_value_by_handle(h, "Count").unwrap());
        assert!(!store.delete_value_by_handle(h, "Count").unwrap());
        assert_eq!(
            store.query_value_by_handle(h, "Count").unwrap_err(),
            RegError::FileNotFound
        );
        store.close_key(h, &mut handles).unwrap();
        assert_eq!(
            store.query_value_by_handle(h, "Title").unwrap_err(),
            RegError::InvalidHandle
        );
        // Deleting a key with subkeys is denied; leaf-first works.
        assert_eq!(
            store
                .delete_key_path("HKLM\\Software\\Nex")
                .unwrap_err()
                .win32_code(),
            ERROR_ACCESS_DENIED
        );
        store.delete_key_path("HKLM\\Software\\Nex\\Game").unwrap();
        store.delete_key_path("HKLM\\Software\\Nex").unwrap();
        assert!(!store.key_exists("HKLM\\Software\\Nex"));
    }

    #[test]
    fn access_masks_are_enforced() {
        let mut store = RegistryStore::new();
        let mut handles = HandleTable::new();
        store.create_key_path("HKCU\\Env").unwrap();
        let read_only = store
            .open_key("HKCU\\Env", KEY_QUERY_VALUE, &mut handles)
            .unwrap();
        store
            .set_value("HKCU\\Env", "A", RegValue::dword(1))
            .unwrap();
        assert_eq!(
            store
                .set_value_by_handle(read_only, "B", RegValue::dword(2))
                .unwrap_err()
                .win32_code(),
            ERROR_ACCESS_DENIED
        );
        assert_eq!(
            store
                .query_value_by_handle(read_only, "A")
                .unwrap()
                .as_dword(),
            Some(1)
        );
    }

    #[test]
    fn escape_attempts_are_rejected() {
        let store = RegistryStore::new();
        for bad in [
            "C:\\Windows\\System32",
            "\\\\server\\share\\x",
            "/etc/passwd",
            "HKLM\\Software\\..\\..\\evil",
            "HKEY_EVIL\\Software",
            "HKLM\\Software\\\\Bad", // empty component rejected after split? see below
            "",
            "\\Software",
        ] {
            assert!(
                normalize_key_path(bad).is_err() || bad == "HKLM\\Software\\\\Bad",
                "{bad} unexpectedly accepted: {:?}",
                normalize_key_path(bad)
            );
        }
        // `HKLM\Software\\Bad`: split yields an empty component in the
        // middle which normalize rejects.
        assert!(normalize_key_path("HKLM\\Software\\\\Bad").is_err());
        assert!(store.key_paths().iter().all(|p| !p.contains("evil")));
    }

    #[test]
    fn deterministic_persistence_roundtrip() {
        let tmp = TempDir::new();
        let file = tmp.0.join("reg.txt");
        {
            let mut store = RegistryStore::with_backing_file(&file).unwrap();
            store.create_key_path("HKLM\\Software\\Nex").unwrap();
            store
                .set_value(
                    "HKLM\\Software\\Nex",
                    "Bin",
                    RegValue::binary(vec![0, 1, 254, 255]),
                )
                .unwrap();
            store
                .set_value("HKLM\\Software\\Nex", "Num", RegValue::qword(42))
                .unwrap();
            store
                .set_value(
                    "HKLM\\Software\\Nex",
                    "Wide",
                    RegValue::raw(RegType::Sz, "héllo\0".as_bytes().to_vec()),
                )
                .unwrap();
            store.save().unwrap();
        }
        let first_bytes = fs::read(&file).unwrap();
        let reopened = RegistryStore::load_from(&file).unwrap();
        assert_eq!(
            reopened
                .get_value("HKLM\\Software\\Nex", "bin")
                .unwrap()
                .data,
            vec![0, 1, 254, 255]
        );
        assert_eq!(
            reopened
                .get_value("hklm\\software\\nex", "NUM")
                .unwrap()
                .as_qword(),
            Some(42)
        );
        assert_eq!(
            reopened
                .get_value("HKLM\\Software\\Nex", "Wide")
                .unwrap()
                .as_sz()
                .unwrap(),
            "héllo"
        );
        // Deterministic: re-saving the reopened store is byte-identical.
        let file2 = tmp.0.join("reg2.txt");
        reopened.save_to(&file2).unwrap();
        assert_eq!(fs::read(&file2).unwrap(), first_bytes);
        // Corrupt snapshots are rejected.
        assert!(
            RegistryStore::load_from({
                let bad = tmp.0.join("bad.txt");
                fs::write(&bad, b"junk").unwrap();
                bad
            })
            .is_err()
        );
    }
}
