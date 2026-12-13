//! Sandboxed file runtime: Windows paths mapped onto host roots.
//!
//! A [`SandboxPolicy`] lists explicit guest→host root mappings.  Every
//! guest path is canonicalized first (drive letters, UNC, rooted and
//! relative forms, `.`/`..` clamping — see [`crate::path`]), matched
//! against the allowed roots by longest prefix, and only then joined onto
//! the host root.  Symlinks inside a root that point outside it are
//! rejected by canonicalizing the nearest existing ancestor.  Denied or
//! missing paths therefore never touch host files outside the roots, and
//! failures carry Win32-style codes (`ERROR_ACCESS_DENIED` 5,
//! `ERROR_PATH_NOT_FOUND` 3, `ERROR_FILE_NOT_FOUND` 2, ...).
//!
//! Case-insensitivity is approximated the Windows way: the host tail under
//! a root is ASCII-lowercased, so `C:\Games\FOO.txt` and `c:\games\foo.txt`
//! address the same host file on a case-sensitive filesystem.
//!
//! Handles live in the caller's [`HandleTable`] (shared with events,
//! threads, registry keys, ...), so a guest handle value is unambiguous.
//! [`FileManager::close`] removes both the open-file entry and the table
//! entry; stale handles never alias a later object.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::error_codes::*;
use crate::handle::{HandleTable, KernelObject};
use crate::path::{self, SandboxError, WindowsPrefix};

/// Failures of the file runtime, carrying Win32 codes via [`Self::win32_code`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileError {
    /// `ERROR_ACCESS_DENIED` (5): sandbox escape, read-only media/file,
    /// writing a read handle, opening a directory as a file, ...
    AccessDenied,
    /// `ERROR_FILE_NOT_FOUND` (2): parent directory exists, file does not.
    FileNotFound,
    /// `ERROR_PATH_NOT_FOUND` (3): a parent directory does not exist.
    PathNotFound,
    /// `ERROR_INVALID_HANDLE` (6).
    InvalidHandle,
    /// `ERROR_INVALID_PARAMETER` (87).
    InvalidParameter,
    /// `ERROR_SHARING_VIOLATION` (32).
    SharingViolation,
    /// `ERROR_FILE_EXISTS` (80): `CREATE_NEW` on an existing file.
    FileExists,
    /// `ERROR_DISK_FULL` (112): host `ENOSPC` or the policy size quota.
    DiskFull,
    /// `ERROR_INVALID_NAME` (123).
    InvalidName,
    /// `ERROR_NEGATIVE_SEEK` (131).
    NegativeSeek,
    /// `ERROR_DIR_NOT_EMPTY` (145).
    DirNotEmpty,
    /// `ERROR_ALREADY_EXISTS` (183).
    AlreadyExists,
    /// `ERROR_DIRECTORY` (267): path is a file where a directory is needed.
    Directory,
}

impl FileError {
    /// Win32 error code for this failure.
    #[must_use]
    pub const fn win32_code(self) -> u32 {
        match self {
            Self::AccessDenied => ERROR_ACCESS_DENIED,
            Self::FileNotFound => ERROR_FILE_NOT_FOUND,
            Self::PathNotFound => ERROR_PATH_NOT_FOUND,
            Self::InvalidHandle => ERROR_INVALID_HANDLE,
            Self::InvalidParameter => ERROR_INVALID_PARAMETER,
            Self::SharingViolation => ERROR_SHARING_VIOLATION,
            Self::FileExists => ERROR_FILE_EXISTS,
            Self::DiskFull => ERROR_DISK_FULL,
            Self::InvalidName => ERROR_INVALID_NAME,
            Self::NegativeSeek => ERROR_NEGATIVE_SEEK,
            Self::DirNotEmpty => ERROR_DIR_NOT_EMPTY,
            Self::AlreadyExists => ERROR_ALREADY_EXISTS,
            Self::Directory => ERROR_DIRECTORY,
        }
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AccessDenied => "access denied",
            Self::FileNotFound => "file not found",
            Self::PathNotFound => "path not found",
            Self::InvalidHandle => "invalid handle",
            Self::InvalidParameter => "invalid parameter",
            Self::SharingViolation => "sharing violation",
            Self::FileExists => "file exists",
            Self::DiskFull => "disk full",
            Self::InvalidName => "invalid name",
            Self::NegativeSeek => "negative seek",
            Self::DirNotEmpty => "directory not empty",
            Self::AlreadyExists => "already exists",
            Self::Directory => "directory error",
        })
    }
}

impl From<SandboxError> for FileError {
    fn from(error: SandboxError) -> Self {
        match error {
            SandboxError::AccessDenied => Self::AccessDenied,
            SandboxError::InvalidName => Self::InvalidName,
        }
    }
}

impl std::error::Error for FileError {}

/// One guest→host root mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxRoot {
    windows_prefix: String,
    host_root: PathBuf,
    writable: bool,
}

impl SandboxRoot {
    /// Map a Windows prefix (for example `C:\` or `\\srv\share`) onto a
    /// writable host directory.  The prefix is canonicalized; a relative
    /// or drive-relative prefix resolves against `C:\`.
    pub fn new(windows_prefix: impl Into<String>, host_root: impl Into<PathBuf>) -> Self {
        Self::with_writable(windows_prefix, host_root, true)
    }

    /// Map a Windows prefix onto a read-only host directory.
    pub fn readonly(windows_prefix: impl Into<String>, host_root: impl Into<PathBuf>) -> Self {
        Self::with_writable(windows_prefix, host_root, false)
    }

    /// Map a Windows prefix onto a host directory with explicit writability.
    pub fn with_writable(
        windows_prefix: impl Into<String>,
        host_root: impl Into<PathBuf>,
        writable: bool,
    ) -> Self {
        Self {
            windows_prefix: path::resolve_absolute(&windows_prefix.into(), "C:\\"),
            host_root: host_root.into(),
            writable,
        }
    }

    /// Canonical Windows prefix (for example `C:\Games`).
    #[must_use]
    pub fn windows_prefix(&self) -> &str {
        &self.windows_prefix
    }

    /// Host directory this root maps to.
    #[must_use]
    pub fn host_root(&self) -> &Path {
        &self.host_root
    }

    /// Whether guest writes are allowed under this root.
    #[must_use]
    pub const fn writable(&self) -> bool {
        self.writable
    }

    /// Change writability.
    pub fn set_writable(&mut self, writable: bool) {
        self.writable = writable;
    }
}

/// A guest path resolved inside the sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPath {
    /// Canonical Windows path.
    pub windows_path: String,
    /// Host path under the matched root (tail ASCII-lowercased).
    pub host_path: PathBuf,
    /// Whether the matched root allows writes.
    pub writable: bool,
    /// Index into [`SandboxPolicy::roots`].
    pub root_index: usize,
}

/// Sandbox configuration: allowed roots plus guest current directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// Allowed guest→host mappings.  Empty (the default) denies everything.
    pub roots: Vec<SandboxRoot>,
    /// Guest current directory used for relative paths (canonicalized
    /// lazily by [`crate::path::resolve_absolute`]).
    pub current_dir: String,
    /// Whether UNC paths may match roots at all.  Even when true, a UNC
    /// path needs an explicit root mapping.
    pub allow_unc: bool,
    /// Optional per-file size quota in bytes (simulated disk-full):
    /// writes that would grow a file past the quota fail atomically.
    pub max_file_bytes: Option<u64>,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            current_dir: "C:\\".to_owned(),
            allow_unc: false,
            max_file_bytes: None,
        }
    }
}

impl SandboxPolicy {
    /// A policy with the given roots and current directory `C:\`.
    #[must_use]
    pub fn new(roots: Vec<SandboxRoot>) -> Self {
        Self {
            roots,
            ..Self::default()
        }
    }

    /// A policy with a single writable root.
    #[must_use]
    pub fn with_root(windows_prefix: impl Into<String>, host_root: impl Into<PathBuf>) -> Self {
        Self::new(vec![SandboxRoot::new(windows_prefix, host_root)])
    }

    /// Add (or replace by prefix) a root.
    pub fn add_root(&mut self, root: SandboxRoot) {
        self.roots
            .retain(|r| r.windows_prefix != root.windows_prefix);
        self.roots.push(root);
    }

    /// Resolve a guest path to a host path inside an allowed root.
    ///
    /// The guest path is canonicalized against [`Self::current_dir`],
    /// validated, matched by longest root prefix (case-insensitively),
    /// and the host result is checked so no existing component (for
    /// example a symlink) escapes the host root.
    pub fn resolve(&self, guest_path: &str) -> Result<ResolvedPath, FileError> {
        if guest_path.is_empty() {
            return Err(FileError::InvalidName);
        }
        if path::is_device_path(guest_path) {
            return Err(FileError::AccessDenied);
        }
        let canonical = path::resolve_absolute(guest_path, &self.current_dir);
        let (prefix, components) = path::split_components(&canonical);
        path::validate_components(&prefix, &components)?;
        match &prefix {
            WindowsPrefix::Relative => return Err(FileError::AccessDenied),
            WindowsPrefix::Unc(_, _) if !self.allow_unc => {
                return Err(FileError::AccessDenied);
            }
            _ => {}
        }
        // Longest matching root wins.
        let mut best: Option<(usize, usize)> = None; // (root index, root comp count)
        for (index, root) in self.roots.iter().enumerate() {
            let (root_prefix, root_components) = path::split_components(&root.windows_prefix);
            if !prefix_matches(&root_prefix, &prefix) {
                continue;
            }
            if components.len() < root_components.len() {
                continue;
            }
            let tail = &components[..root_components.len()];
            if tail
                .iter()
                .zip(&root_components)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
                && best.is_none_or(|(_, n)| root_components.len() >= n)
            {
                best = Some((index, root_components.len()));
            }
        }
        let Some((root_index, root_len)) = best else {
            return Err(FileError::AccessDenied);
        };
        let root = &self.roots[root_index];
        let mut host_path = root.host_root.clone();
        for component in &components[root_len..] {
            // Windows paths are case-insensitive, but the host store is
            // not: match each component against the real directory
            // entry (preserving its case) when one exists, so mixed-case
            // guest paths resolve on case-sensitive filesystems.
            // Missing components (creation) keep the guest spelling.
            host_path.push(match_existing_case(&host_path, component));
        }
        ensure_host_within_root(&root.host_root, &host_path)?;
        Ok(ResolvedPath {
            windows_path: canonical,
            host_path,
            writable: root.writable,
            root_index,
        })
    }
}

/// Return the existing directory-entry spelling for `component` under
/// `parent` (case-insensitive match), or the component unchanged when
/// no entry matches (creation path) or the directory cannot be read.
fn match_existing_case(parent: &Path, component: &str) -> String {
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.eq_ignore_ascii_case(component) {
                return name.into_owned();
            }
        }
    }
    component.to_owned()
}

fn prefix_matches(root: &WindowsPrefix, path: &WindowsPrefix) -> bool {
    match (root, path) {
        (WindowsPrefix::Drive(a), WindowsPrefix::Drive(b)) => a == b,
        (WindowsPrefix::Unc(s1, h1), WindowsPrefix::Unc(s2, h2)) => {
            s1.eq_ignore_ascii_case(s2) && h1.eq_ignore_ascii_case(h2)
        }
        _ => false,
    }
}

/// Reject a host target whose nearest existing ancestor (which resolves
/// any symlinks) lies outside the canonical host root.
fn ensure_host_within_root(host_root: &Path, target: &Path) -> Result<(), FileError> {
    let root_canon = fs::canonicalize(host_root).map_err(|e| map_io_error(&e, host_root))?;
    let mut current = target.to_path_buf();
    loop {
        match fs::symlink_metadata(&current) {
            Ok(_) => {
                let canon = fs::canonicalize(&current).map_err(|_| FileError::AccessDenied)?;
                return if canon.starts_with(&root_canon) {
                    Ok(())
                } else {
                    Err(FileError::AccessDenied)
                };
            }
            Err(_) => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return Err(FileError::PathNotFound);
                };
                current = parent;
            }
        }
    }
}

fn map_io_error(error: &io::Error, host_path: &Path) -> FileError {
    match error.raw_os_error() {
        Some(28) => return FileError::DiskFull,     // ENOSPC
        Some(36) => return FileError::InvalidName,  // ENAMETOOLONG
        Some(20) => return FileError::PathNotFound, // ENOTDIR
        Some(21) => return FileError::AccessDenied, // EISDIR
        Some(39) => return FileError::DirNotEmpty,  // ENOTEMPTY
        Some(17) => return FileError::FileExists,   // EEXIST
        Some(13) => return FileError::AccessDenied, // EACCES
        Some(22) => return FileError::InvalidParameter,
        _ => {}
    }
    match error.kind() {
        io::ErrorKind::NotFound => {
            if host_path
                .parent()
                .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()))
            {
                FileError::FileNotFound
            } else {
                FileError::PathNotFound
            }
        }
        io::ErrorKind::PermissionDenied => FileError::AccessDenied,
        io::ErrorKind::AlreadyExists => FileError::FileExists,
        io::ErrorKind::InvalidInput => FileError::InvalidParameter,
        _ => FileError::InvalidParameter,
    }
}

fn host_readonly(host_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(host_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o222 == 0
    }
    #[cfg(not(unix))]
    {
        meta.permissions().readonly()
    }
}

fn set_host_readonly(host_path: &Path, readonly: bool) -> io::Result<()> {
    let meta = fs::metadata(host_path)?;
    let mut perms = meta.permissions();
    #[cfg(unix)]
    {
        let mode = perms.mode();
        let mode = if readonly {
            mode & !0o222
        } else {
            mode | 0o200
        };
        perms.set_mode(mode);
    }
    #[cfg(not(unix))]
    {
        perms.set_readonly(readonly);
    }
    fs::set_permissions(host_path, perms)
}

fn same_host_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Metadata fill for CRT `_stat64`/`_fstat64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatInfo {
    pub is_dir: bool,
    pub size: u64,
    pub readonly: bool,
    /// Last-write time as Unix seconds (0 when unavailable).
    pub mtime_unix: i64,
}

/// Parameters for [`FileManager::open`], mirroring `CreateFile`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenParams {
    /// Guest path.
    pub path: String,
    /// Read data (`GENERIC_READ` / `FILE_READ_DATA`).
    pub read: bool,
    /// Write/overwrite data (`GENERIC_WRITE` / `FILE_WRITE_DATA`).
    pub write: bool,
    /// Append-only writes at end of file (`FILE_APPEND_DATA`).
    pub append: bool,
    /// Delete access (`DELETE`).
    pub delete_access: bool,
    /// `FILE_SHARE_READ`.
    pub share_read: bool,
    /// `FILE_SHARE_WRITE`.
    pub share_write: bool,
    /// `FILE_SHARE_DELETE`.
    pub share_delete: bool,
    /// One of `CREATE_NEW` .. `TRUNCATE_EXISTING`.
    pub disposition: u32,
    /// Creation file attributes (`FILE_ATTRIBUTE_*`).
    pub attributes: u32,
    /// Creation flags (`FILE_FLAG_*`).
    pub flags: u32,
}

impl OpenParams {
    /// Read-only `OPEN_EXISTING` with maximum sharing (a sane default).
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            read: true,
            write: false,
            append: false,
            delete_access: false,
            share_read: true,
            share_write: true,
            share_delete: true,
            disposition: OPEN_EXISTING,
            attributes: FILE_ATTRIBUTE_NORMAL,
            flags: 0,
        }
    }

    /// Decode raw `CreateFile` arguments.
    #[must_use]
    pub fn from_win32(
        path: impl Into<String>,
        desired_access: u32,
        share_mode: u32,
        disposition: u32,
        flags_and_attributes: u32,
    ) -> Self {
        let generic_all = desired_access & GENERIC_ALL != 0;
        Self {
            path: path.into(),
            read: generic_all
                || desired_access & GENERIC_READ != 0
                || desired_access & FILE_READ_DATA != 0,
            write: generic_all
                || desired_access & GENERIC_WRITE != 0
                || desired_access & FILE_WRITE_DATA != 0,
            append: generic_all || desired_access & FILE_APPEND_DATA != 0,
            delete_access: generic_all || desired_access & FILE_DELETE_ACCESS != 0,
            share_read: share_mode & FILE_SHARE_READ != 0,
            share_write: share_mode & FILE_SHARE_WRITE != 0,
            share_delete: share_mode & FILE_SHARE_DELETE != 0,
            disposition,
            attributes: flags_and_attributes & 0x0000_ffff,
            flags: flags_and_attributes & !0x0000_ffff,
        }
    }
}

#[derive(Debug)]
struct OpenFile {
    host_path: PathBuf,
    windows_path: String,
    can_read: bool,
    can_write: bool,
    can_append: bool,
    can_delete: bool,
    share_read: bool,
    share_write: bool,
    share_delete: bool,
    delete_on_close: bool,
    is_directory: bool,
    file: Option<File>,
    position: u64,
}

/// Open guest files, keyed by handles in a caller-owned [`HandleTable`].
pub struct FileManager {
    policy: SandboxPolicy,
    open: BTreeMap<u64, OpenFile>,
    /// Duplicated-handle aliases: alias handle → canonical handle.
    /// Registered by `DuplicateHandle` so alias handles work for all
    /// file operations (previously aliases failed INVALID_HANDLE).
    aliases: BTreeMap<u64, u64>,
    /// Tracked attribute bits (read-only/hidden/system) with no reliable
    /// host analogue on every filesystem.
    extra_attrs: BTreeMap<PathBuf, u32>,
}

impl fmt::Debug for FileManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileManager")
            .field("policy", &self.policy)
            .field("open_handles", &self.open.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Default for FileManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FileManager {
    /// A manager that denies every path until a policy with roots is set.
    #[must_use]
    pub fn new() -> Self {
        Self {
            policy: SandboxPolicy::default(),
            open: BTreeMap::new(),
            aliases: BTreeMap::new(),
            extra_attrs: BTreeMap::new(),
        }
    }

    /// A manager with the given policy.
    #[must_use]
    pub fn with_policy(policy: SandboxPolicy) -> Self {
        Self {
            policy,
            ..Self::new()
        }
    }

    /// Current sandbox policy.
    #[must_use]
    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    /// Mutable sandbox policy.
    pub fn policy_mut(&mut self) -> &mut SandboxPolicy {
        &mut self.policy
    }

    /// Replace the sandbox policy.
    pub fn set_policy(&mut self, policy: SandboxPolicy) {
        self.policy = policy;
    }

    /// Add a guest→host root.
    pub fn add_root(&mut self, root: SandboxRoot) {
        self.policy.add_root(root);
    }

    /// Resolve a (possibly duplicated) handle to its canonical key.
    fn resolve(&self, handle: u64) -> u64 {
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
    /// file behind `canonical`.
    pub fn register_alias(&mut self, alias: u64, canonical: u64) {
        let canonical = self.resolve(canonical);
        if alias != canonical && self.open.contains_key(&canonical) {
            self.aliases.insert(alias, canonical);
        }
    }

    /// Whether `handle` is an open file held by this manager.
    #[must_use]
    pub fn is_open(&self, handle: u64) -> bool {
        self.open.contains_key(&self.resolve(handle))
    }

    /// Number of open files.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    /// Canonical Windows path behind a handle, if open.
    #[must_use]
    pub fn path_of(&self, handle: u64) -> Option<&str> {
        self.open
            .get(&self.resolve(handle))
            .map(|f| f.windows_path.as_str())
    }

    /// Cursor position of a handle, if open.
    #[must_use]
    pub fn position(&self, handle: u64) -> Option<u64> {
        self.open.get(&self.resolve(handle)).map(|f| f.position)
    }

    fn check_sharing(&self, host: &Path, params: &OpenParams) -> Result<(), FileError> {
        for open in self.open.values() {
            if !same_host_path(&open.host_path, host) {
                continue;
            }
            // The new opener's access must be shared by existing handles...
            if params.read && !open.share_read {
                return Err(FileError::SharingViolation);
            }
            if (params.write || params.append) && !open.share_write {
                return Err(FileError::SharingViolation);
            }
            if params.delete_access && !open.share_delete {
                return Err(FileError::SharingViolation);
            }
            // ...and existing access must be shared by the new opener.
            if open.can_read && !params.share_read {
                return Err(FileError::SharingViolation);
            }
            if (open.can_write || open.can_append) && !params.share_write {
                return Err(FileError::SharingViolation);
            }
            if open.can_delete && !params.share_delete {
                return Err(FileError::SharingViolation);
            }
        }
        Ok(())
    }

    fn missing_error(&self, host: &Path) -> FileError {
        if host
            .parent()
            .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()))
        {
            FileError::FileNotFound
        } else {
            FileError::PathNotFound
        }
    }

    /// Open (or create) a file, allocating a handle in `handles`.
    pub fn open(
        &mut self,
        params: &OpenParams,
        handles: &mut HandleTable,
    ) -> Result<u64, FileError> {
        if !(CREATE_NEW..=TRUNCATE_EXISTING).contains(&params.disposition) {
            return Err(FileError::InvalidParameter);
        }
        let resolved = self.policy.resolve(&params.path)?;
        let host = resolved.host_path.clone();
        let meta = fs::metadata(&host).ok();
        let exists = meta.is_some();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let backup_semantics = params.flags & FILE_FLAG_BACKUP_SEMANTICS != 0;
        if is_dir && !backup_semantics {
            return Err(FileError::AccessDenied);
        }
        if !is_dir {
            self.check_sharing(&host, params)?;
        }
        if exists && params.disposition == CREATE_NEW {
            return Err(FileError::FileExists);
        }
        if !exists && matches!(params.disposition, OPEN_EXISTING | TRUNCATE_EXISTING) {
            return Err(self.missing_error(&host));
        }
        let will_create =
            !exists && matches!(params.disposition, CREATE_NEW | CREATE_ALWAYS | OPEN_ALWAYS);
        let truncate = exists && matches!(params.disposition, CREATE_ALWAYS | TRUNCATE_EXISTING);
        let wants_host_write = params.write || params.append || truncate || will_create;
        if !resolved.writable && wants_host_write {
            return Err(FileError::AccessDenied);
        }
        if exists && !is_dir && wants_host_write && self.file_readonly(&host) {
            return Err(FileError::AccessDenied);
        }
        if will_create
            && !host
                .parent()
                .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()))
        {
            return Err(FileError::PathNotFound);
        }

        let delete_on_close = params.flags & FILE_FLAG_DELETE_ON_CLOSE != 0;
        if is_dir {
            let handle = handles.insert(KernelObject::File {
                name: resolved.windows_path.clone(),
            });
            self.open.insert(
                handle,
                OpenFile {
                    host_path: host,
                    windows_path: resolved.windows_path,
                    can_read: params.read,
                    can_write: params.write,
                    can_append: params.append,
                    can_delete: params.delete_access,
                    share_read: params.share_read,
                    share_write: params.share_write,
                    share_delete: params.share_delete,
                    delete_on_close,
                    is_directory: true,
                    file: None,
                    position: 0,
                },
            );
            return Ok(handle);
        }

        let mut options = OpenOptions::new();
        options.read(params.read || !params.write);
        options.write(wants_host_write);
        if params.disposition == CREATE_NEW {
            options.create_new(true);
        } else if will_create {
            options.create(true);
        }
        if truncate {
            options.truncate(true);
        }
        let file = options.open(&host).map_err(|e| map_io_error(&e, &host))?;
        let position = if params.append {
            file.metadata().map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        if will_create {
            let extra = params.attributes
                & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY);
            if extra != 0 {
                self.extra_attrs.insert(host.clone(), extra);
            }
            if params.attributes & FILE_ATTRIBUTE_READONLY != 0 {
                // The already-open handle keeps working (as on Windows);
                // later opens see a read-only file.
                let _ = set_host_readonly(&host, true);
            }
        }
        let handle = handles.insert(KernelObject::File {
            name: resolved.windows_path.clone(),
        });
        self.open.insert(
            handle,
            OpenFile {
                host_path: host,
                windows_path: resolved.windows_path,
                can_read: params.read,
                can_write: params.write,
                can_append: params.append,
                can_delete: params.delete_access,
                share_read: params.share_read,
                share_write: params.share_write,
                share_delete: params.share_delete,
                delete_on_close,
                is_directory: false,
                file: Some(file),
                position,
            },
        );
        Ok(handle)
    }

    fn get_mut(&mut self, handle: u64) -> Result<&mut OpenFile, FileError> {
        let canonical = self.resolve(handle);
        self.open
            .get_mut(&canonical)
            .ok_or(FileError::InvalidHandle)
    }

    /// Read up to `buf.len()` bytes at the handle cursor.  Zero at EOF.
    pub fn read(&mut self, handle: u64, buf: &mut [u8]) -> Result<usize, FileError> {
        let canonical = self.resolve(handle);
        let Some(open) = self.open.get_mut(&canonical) else {
            return Err(FileError::InvalidHandle);
        };
        if !open.can_read || open.is_directory {
            return Err(FileError::AccessDenied);
        }
        let Some(file) = open.file.as_mut() else {
            return Err(FileError::AccessDenied);
        };
        file.seek(SeekFrom::Start(open.position))
            .map_err(|e| map_io_error(&e, &open.host_path.clone()))?;
        let n = file
            .read(buf)
            .map_err(|e| map_io_error(&e, &open.host_path.clone()))?;
        open.position += n as u64;
        Ok(n)
    }

    /// Write all of `buf` at the cursor (or at EOF for append handles).
    /// Quota violations fail atomically: no bytes are written.
    pub fn write(&mut self, handle: u64, buf: &[u8]) -> Result<usize, FileError> {
        let (position, host) = {
            let canonical = self.resolve(handle);
            let Some(open) = self.open.get_mut(&canonical) else {
                return Err(FileError::InvalidHandle);
            };
            if !open.can_write && !open.can_append {
                return Err(FileError::AccessDenied);
            }
            if open.is_directory {
                return Err(FileError::AccessDenied);
            }
            let mut pos = open.position;
            if open.can_append && !open.can_write {
                // Append-only: every write goes to the then-current EOF.
                let file = open.file.as_mut().ok_or(FileError::AccessDenied)?;
                pos = file.metadata().map(|m| m.len()).unwrap_or(pos);
                open.position = pos;
            } else if open.can_append && open.can_write {
                // GENERIC_WRITE|APPEND is not expected; honour the cursor.
            }
            (pos, open.host_path.clone())
        };
        if let Some(max) = self.policy.max_file_bytes {
            let end = position.checked_add(buf.len() as u64);
            if end.is_none_or(|e| e > max) {
                return Err(FileError::DiskFull);
            }
        }
        let open = self.open.get_mut(&handle).unwrap();
        let file = open.file.as_mut().ok_or(FileError::AccessDenied)?;
        file.seek(SeekFrom::Start(open.position))
            .map_err(|e| map_io_error(&e, &host))?;
        file.write_all(buf).map_err(|e| map_io_error(&e, &host))?;
        open.position += buf.len() as u64;
        Ok(buf.len())
    }

    /// Move the cursor.  `method` is `FILE_BEGIN`/`FILE_CURRENT`/`FILE_END`.
    /// Seeking before the start fails with [`FileError::NegativeSeek`].
    pub fn seek(&mut self, handle: u64, offset: i64, method: u32) -> Result<u64, FileError> {
        let open = self.get_mut(handle)?;
        let base: i128 = match method {
            FILE_BEGIN => 0,
            FILE_CURRENT => i128::from(open.position),
            FILE_END => {
                if open.is_directory {
                    0
                } else {
                    let file = open.file.as_mut().ok_or(FileError::InvalidHandle)?;
                    i128::try_from(
                        file.metadata()
                            .map_err(|e| map_io_error(&e, &open.host_path.clone()))?
                            .len(),
                    )
                    .unwrap_or(i128::MAX)
                }
            }
            _ => return Err(FileError::InvalidParameter),
        };
        // Re-borrow after the metadata call above.
        let open = self.get_mut(handle)?;
        let target = base + i128::from(offset);
        if target < 0 {
            return Err(FileError::NegativeSeek);
        }
        let target = u64::try_from(target).map_err(|_| FileError::DiskFull)?;
        if !open.is_directory {
            if let Some(file) = open.file.as_mut() {
                file.seek(SeekFrom::Start(target))
                    .map_err(|e| map_io_error(&e, &open.host_path.clone()))?;
            }
        }
        open.position = target;
        Ok(target)
    }

    /// Current cursor position (`seek(..., 0, FILE_CURRENT)`).
    pub fn tell(&mut self, handle: u64) -> Result<u64, FileError> {
        self.seek(handle, 0, FILE_CURRENT)
    }

    /// Size of the file behind a handle.
    pub fn size(&mut self, handle: u64) -> Result<u64, FileError> {
        let open = self.get_mut(handle)?;
        if open.is_directory {
            return Err(FileError::AccessDenied);
        }
        let file = open.file.as_mut().ok_or(FileError::InvalidHandle)?;
        file.metadata()
            .map(|m| m.len())
            .map_err(|e| map_io_error(&e, &open.host_path.clone()))
    }

    /// Truncate or extend the file at the cursor (`SetEndOfFile`).
    pub fn set_end_of_file(&mut self, handle: u64) -> Result<(), FileError> {
        if let Some(max) = self.policy.max_file_bytes {
            if self
                .open
                .get(&self.resolve(handle))
                .is_some_and(|f| f.position > max)
            {
                return Err(FileError::DiskFull);
            }
        }
        let open = self.get_mut(handle)?;
        if !open.can_write {
            return Err(FileError::AccessDenied);
        }
        if open.is_directory {
            return Err(FileError::AccessDenied);
        }
        let len = open.position;
        let file = open.file.as_mut().ok_or(FileError::InvalidHandle)?;
        file.set_len(len)
            .map_err(|e| map_io_error(&e, &open.host_path.clone()))
    }

    /// Set access and/or modification times on an open handle (`SetFileTime`).
    ///
    /// Windows creation time has no host representation on every platform,
    /// so only the two times the host filesystem supports are applied; the
    /// caller decides what to do about the creation time.
    pub fn set_times(
        &mut self,
        handle: u64,
        accessed: Option<std::time::SystemTime>,
        modified: Option<std::time::SystemTime>,
    ) -> Result<(), FileError> {
        let open = self.get_mut(handle)?;
        if open.is_directory {
            return Err(FileError::AccessDenied);
        }
        let host = open.host_path.clone();
        let file = open.file.as_ref().ok_or(FileError::InvalidHandle)?;
        let mut times = std::fs::FileTimes::new();
        if let Some(time) = accessed {
            times = times.set_accessed(time);
        }
        if let Some(time) = modified {
            times = times.set_modified(time);
        }
        file.set_times(times).map_err(|e| map_io_error(&e, &host))
    }

    /// Flush host buffers for a handle.
    pub fn flush(&mut self, handle: u64) -> Result<(), FileError> {
        let open = self.get_mut(handle)?;
        if let Some(file) = open.file.as_mut() {
            file.flush()
                .map_err(|e| map_io_error(&e, &open.host_path.clone()))?;
        }
        Ok(())
    }

    /// Close a handle, removing it from `handles` as well.  A
    /// `FILE_FLAG_DELETE_ON_CLOSE` file is unlinked (best effort).
    pub fn close(&mut self, handle: u64, handles: &mut HandleTable) -> Result<(), FileError> {
        let canonical = self.resolve(handle);
        if handle != canonical {
            // Alias close: only this handle goes away; the shared
            // open file (and its host File) stays alive.
            self.aliases.remove(&handle);
            let _ = handles.close(handle);
            return Ok(());
        }
        // Canonical close with live aliases: promote the lowest
        // alias to canonical (mirrors HandleTable) so the object
        // survives until its last handle closes.
        let promoted = self
            .aliases
            .iter()
            .filter(|(_, target)| **target == canonical)
            .map(|(alias, _)| *alias)
            .min();
        if let Some(promoted) = promoted {
            if let Some(open) = self.open.remove(&canonical) {
                self.open.insert(promoted, open);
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
        let Some(open) = self.open.remove(&handle) else {
            return Err(FileError::InvalidHandle);
        };
        let _ = handles.close(handle);
        if open.delete_on_close {
            let _ = fs::remove_file(&open.host_path);
            self.extra_attrs.remove(&open.host_path);
        }
        Ok(())
    }

    fn resolved_meta(&self, windows_path: &str) -> Result<(ResolvedPath, fs::Metadata), FileError> {
        let resolved = self.policy.resolve(windows_path)?;
        let meta =
            fs::metadata(&resolved.host_path).map_err(|e| map_io_error(&e, &resolved.host_path))?;
        Ok((resolved, meta))
    }

    /// Read-only state from the host mode bits *or* the tracked
    /// attribute bits (some host filesystems ignore chmod, so the
    /// tracked bit is authoritative for guest-visible semantics).
    fn file_readonly(&self, host_path: &Path) -> bool {
        host_readonly(host_path)
            || self
                .extra_attrs
                .get(host_path)
                .is_some_and(|bits| bits & FILE_ATTRIBUTE_READONLY != 0)
    }

    /// `GetFileAttributes` for a guest path.
    pub fn get_attributes(&self, windows_path: &str) -> Result<u32, FileError> {
        let (resolved, meta) = self.resolved_meta(windows_path)?;
        let mut bits = self
            .extra_attrs
            .get(&resolved.host_path)
            .copied()
            .unwrap_or(0);
        if meta.is_dir() {
            bits |= FILE_ATTRIBUTE_DIRECTORY;
        } else if self.file_readonly(&resolved.host_path) {
            bits |= FILE_ATTRIBUTE_READONLY;
        }
        Ok(if bits == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            bits
        })
    }

    /// Path metadata for CRT `_stat64`-style fills.
    pub fn stat_info(&self, windows_path: &str) -> Result<StatInfo, FileError> {
        let (resolved, meta) = self.resolved_meta(windows_path)?;
        Ok(StatInfo {
            is_dir: meta.is_dir(),
            size: meta.len(),
            readonly: self.file_readonly(&resolved.host_path),
            mtime_unix: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64),
        })
    }

    /// `(windows_path, StatInfo)` for an open handle, for `_fstat64`.
    pub fn handle_info(&self, handle: u64) -> Option<(String, StatInfo)> {
        let open = self.open.get(&self.resolve(handle))?;
        let meta = fs::metadata(&open.host_path).ok();
        let info = StatInfo {
            is_dir: open.is_directory || meta.as_ref().is_some_and(|m| m.is_dir()),
            size: meta.as_ref().map_or(0, |m| m.len()),
            readonly: self.file_readonly(&open.host_path),
            mtime_unix: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64),
        };
        Some((open.windows_path.clone(), info))
    }

    /// `SetFileAttributes` for a guest path (read-only/hidden/system).
    pub fn set_attributes(&mut self, windows_path: &str, attributes: u32) -> Result<(), FileError> {
        let (resolved, meta) = self.resolved_meta(windows_path)?;
        if !resolved.writable {
            return Err(FileError::AccessDenied);
        }
        let extra =
            attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY);
        if !meta.is_dir() {
            let want_readonly = attributes & FILE_ATTRIBUTE_READONLY != 0;
            if want_readonly != self.file_readonly(&resolved.host_path) {
                // Best effort on the host mode bits; the tracked bit
                // above is what guest-visible semantics rely on.
                let _ = set_host_readonly(&resolved.host_path, want_readonly);
            }
        }
        if extra == 0 {
            self.extra_attrs.remove(&resolved.host_path);
        } else {
            self.extra_attrs.insert(resolved.host_path, extra);
        }
        Ok(())
    }

    /// `DeleteFile`: refuses directories, read-only files, read-only
    /// roots, and files open without `FILE_SHARE_DELETE`.
    pub fn delete_file(&mut self, windows_path: &str) -> Result<(), FileError> {
        let (resolved, meta) = self.resolved_meta(windows_path)?;
        if meta.is_dir() {
            return Err(FileError::AccessDenied);
        }
        if !resolved.writable || self.file_readonly(&resolved.host_path) {
            return Err(FileError::AccessDenied);
        }
        for open in self.open.values() {
            if same_host_path(&open.host_path, &resolved.host_path) && !open.share_delete {
                return Err(FileError::SharingViolation);
            }
        }
        fs::remove_file(&resolved.host_path).map_err(|e| map_io_error(&e, &resolved.host_path))?;
        self.extra_attrs.remove(&resolved.host_path);
        Ok(())
    }

    /// `CreateDirectory` (single level; the parent must exist).
    pub fn create_directory(&mut self, windows_path: &str) -> Result<(), FileError> {
        let resolved = self.policy.resolve(windows_path)?;
        if fs::symlink_metadata(&resolved.host_path).is_ok() {
            return Err(FileError::AlreadyExists);
        }
        if !resolved.writable {
            return Err(FileError::AccessDenied);
        }
        if !resolved
            .host_path
            .parent()
            .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()))
        {
            return Err(FileError::PathNotFound);
        }
        fs::create_dir(&resolved.host_path).map_err(|e| map_io_error(&e, &resolved.host_path))
    }

    /// `RemoveDirectory`: the directory must exist and be empty.
    pub fn remove_directory(&mut self, windows_path: &str) -> Result<(), FileError> {
        let (resolved, meta) = self.resolved_meta(windows_path)?;
        if !meta.is_dir() {
            return Err(FileError::Directory);
        }
        if !resolved.writable {
            return Err(FileError::AccessDenied);
        }
        fs::remove_dir(&resolved.host_path).map_err(|e| map_io_error(&e, &resolved.host_path))
    }

    /// Whether the path resolves and exists (file or directory).
    #[must_use]
    pub fn exists(&self, windows_path: &str) -> bool {
        self.policy
            .resolve(windows_path)
            .is_ok_and(|r| fs::metadata(&r.host_path).is_ok())
    }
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
                std::env::temp_dir().join(format!("nexarch-wp23-files-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn join(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn manager_with(root: &Path) -> (FileManager, HandleTable) {
        (
            FileManager::with_policy(SandboxPolicy::with_root("C:\\", root.to_path_buf())),
            HandleTable::new(),
        )
    }

    fn write_params(path: &str) -> OpenParams {
        OpenParams {
            write: true,
            read: true,
            disposition: CREATE_ALWAYS,
            ..OpenParams::new(path)
        }
    }

    #[test]
    fn policy_traversal_and_prefix_matching() {
        let tmp = TempDir::new();
        let root = tmp.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(tmp.join("outside.txt"), b"secret").unwrap();
        // The allowed root is the `C:\Games` subtree: canonicalization
        // clamps `..` at the drive root, so escapes land on `C:\outside`
        // which matches no root and is denied.  (With a whole-drive
        // `C:\` root the same canonical path is *inside* the sandbox.)
        let policy = SandboxPolicy::with_root("C:\\Games", &root);
        for escape in [
            "C:\\Games\\..\\outside.txt",
            "C:\\Games\\a\\..\\..\\outside.txt",
            "..\\outside.txt",
            "\\\\?\\C:\\Games\\..\\outside.txt",
            "\\\\evil\\share\\outside.txt",
            "D:\\outside.txt",
            "C:\\Games\\NUL",
            "C:\\outside.txt",
        ] {
            assert_eq!(
                policy.resolve(escape).map_err(|e| e.win32_code()),
                Err(ERROR_ACCESS_DENIED),
                "{escape}"
            );
        }
        let ok = policy.resolve("c:\\games\\Sub\\..\\File.TXT").unwrap();
        assert_eq!(ok.windows_path, "C:\\games\\File.TXT");
        // Existing components keep their host spelling; missing ones
        // keep the guest spelling (no forced lowercasing).
        assert_eq!(ok.host_path, root.join("File.TXT"));
        // Longest prefix wins.
        let inner = tmp.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let mut policy2 = SandboxPolicy::with_root("C:\\", &root);
        policy2.add_root(SandboxRoot::readonly("C:\\ro", &inner));
        let resolved = policy2.resolve("C:\\ro\\x").unwrap();
        assert_eq!(resolved.root_index, 1);
        assert!(!resolved.writable);
        // UNC only with an explicit root and allow_unc.
        let unc_root = tmp.join("unc");
        fs::create_dir_all(&unc_root).unwrap();
        let mut unc_policy =
            SandboxPolicy::new(vec![SandboxRoot::new("\\\\srv\\share", &unc_root)]);
        assert!(unc_policy.resolve("\\\\srv\\share\\x").is_err());
        unc_policy.allow_unc = true;
        assert_eq!(
            unc_policy
                .resolve("\\\\SRV\\share\\Dir\\X")
                .unwrap()
                .host_path,
            unc_root.join("Dir").join("X")
        );
    }

    #[test]
    fn create_write_seek_read_and_dispositions() {
        let tmp = TempDir::new();
        let root = tmp.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let (mut files, mut handles) = manager_with(&root);

        // OPEN_EXISTING on a missing file (parent exists) -> 2.
        let err = files
            .open(&OpenParams::new("C:\\nope.txt"), &mut handles)
            .unwrap_err();
        assert_eq!(err.win32_code(), ERROR_FILE_NOT_FOUND);
        // Missing parent -> 3.
        let err = files
            .open(&OpenParams::new("C:\\missing\\nope.txt"), &mut handles)
            .unwrap_err();
        assert_eq!(err.win32_code(), ERROR_PATH_NOT_FOUND);

        let h = files
            .open(&write_params("C:\\sub\\Data.TXT"), &mut handles)
            .unwrap();
        assert_eq!(files.write(h, b"hello world").unwrap(), 11);
        assert_eq!(files.seek(h, 6, FILE_BEGIN).unwrap(), 6);
        let mut buf = [0u8; 5];
        assert_eq!(files.read(h, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"world");
        // Case-insensitive reopen of the same host file.
        let h2 = files
            .open(&OpenParams::new("c:\\SUB\\data.txt"), &mut handles)
            .unwrap();
        let mut buf2 = [0u8; 11];
        assert_eq!(files.read(h2, &mut buf2).unwrap(), 11);
        assert_eq!(&buf2, b"hello world");
        files.close(h2, &mut handles).unwrap();

        // CREATE_NEW on an existing file -> ERROR_FILE_EXISTS.
        let err = files
            .open(
                &OpenParams {
                    disposition: CREATE_NEW,
                    ..write_params("C:\\sub\\data.txt")
                },
                &mut handles,
            )
            .unwrap_err();
        assert_eq!(err.win32_code(), ERROR_FILE_EXISTS);
        files.close(h, &mut handles).unwrap();
        // Host bytes landed under the root with the creation spelling.
        assert_eq!(fs::read(root.join("sub/Data.TXT")).unwrap(), b"hello world");
    }

    #[test]
    fn sharing_access_and_invalid_handles() {
        let tmp = TempDir::new();
        let root = tmp.join("root");
        fs::create_dir_all(&root).unwrap();
        let (mut files, mut handles) = manager_with(&root);
        let no_share = OpenParams {
            share_read: false,
            share_write: false,
            share_delete: false,
            ..write_params("C:\\f.txt")
        };
        let h = files.open(&no_share, &mut handles).unwrap();
        // Second open conflicts with share=0.
        let err = files
            .open(&OpenParams::new("C:\\f.txt"), &mut handles)
            .unwrap_err();
        assert_eq!(err.win32_code(), ERROR_SHARING_VIOLATION);
        files.close(h, &mut handles).unwrap();
        // Stale handle.
        let mut buf = [0u8; 1];
        assert_eq!(
            files.read(h, &mut buf).unwrap_err().win32_code(),
            ERROR_INVALID_HANDLE
        );
        assert_eq!(
            files.close(h, &mut handles).unwrap_err().win32_code(),
            ERROR_INVALID_HANDLE
        );
        // Write through a read handle is denied.
        let hr = files
            .open(&OpenParams::new("C:\\f.txt"), &mut handles)
            .unwrap();
        assert_eq!(
            files.write(hr, b"x").unwrap_err().win32_code(),
            ERROR_ACCESS_DENIED
        );
        // Negative seek.
        assert_eq!(
            files.seek(hr, -1, FILE_BEGIN).unwrap_err().win32_code(),
            ERROR_NEGATIVE_SEEK
        );
        files.close(hr, &mut handles).unwrap();
    }

    #[test]
    fn attributes_readonly_and_quota() {
        let tmp = TempDir::new();
        let root = tmp.join("root");
        fs::create_dir_all(root.join("dir")).unwrap();
        let (mut files, mut handles) = manager_with(&root);
        assert_eq!(
            files.get_attributes("C:\\dir").unwrap(),
            FILE_ATTRIBUTE_DIRECTORY
        );
        let h = files
            .open(&write_params("C:\\f.txt"), &mut handles)
            .unwrap();
        files.write(h, b"abc").unwrap();
        files.close(h, &mut handles).unwrap();
        files
            .set_attributes("C:\\f.txt", FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN)
            .unwrap();
        let attrs = files.get_attributes("C:\\f.txt").unwrap();
        assert_eq!(attrs & FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_READONLY);
        assert_eq!(attrs & FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_HIDDEN);
        // Opening a read-only file for write is denied, even as root.
        assert_eq!(
            files
                .open(&write_params("C:\\f.txt"), &mut handles)
                .unwrap_err()
                .win32_code(),
            ERROR_ACCESS_DENIED
        );
        files
            .set_attributes("C:\\f.txt", FILE_ATTRIBUTE_NORMAL)
            .unwrap();
        // Simulated disk-full quota rejects oversized writes atomically.
        files.policy_mut().max_file_bytes = Some(3);
        let h = files
            .open(&write_params("C:\\q.txt"), &mut handles)
            .unwrap();
        assert_eq!(
            files.write(h, b"toolong").unwrap_err().win32_code(),
            ERROR_DISK_FULL
        );
        assert_eq!(files.size(h).unwrap(), 0);
        assert_eq!(files.write(h, b"abc").unwrap(), 3);
        files.close(h, &mut handles).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_denied() {
        let tmp = TempDir::new();
        let root = tmp.join("root");
        let outside = tmp.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("direct.txt")).unwrap();
        let policy = SandboxPolicy::with_root("C:\\", &root);
        assert_eq!(
            policy
                .resolve("C:\\link\\secret.txt")
                .unwrap_err()
                .win32_code(),
            ERROR_ACCESS_DENIED
        );
        assert_eq!(
            policy.resolve("C:\\direct.txt").unwrap_err().win32_code(),
            ERROR_ACCESS_DENIED
        );
        let (mut files, mut handles) = manager_with(&root);
        assert_eq!(
            files
                .open(&write_params("C:\\link\\evil.txt"), &mut handles)
                .unwrap_err()
                .win32_code(),
            ERROR_ACCESS_DENIED
        );
        assert!(!outside.join("evil.txt").exists());
        assert_eq!(fs::read(outside.join("secret.txt")).unwrap(), b"secret");
    }
}
