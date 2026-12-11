//! DLL naming, search order and forwarder helpers.

use std::path::{Path, PathBuf};

use crate::exports::{ForwarderSymbol, parse_forwarder};
use crate::pe::PeImage;

/// DLLs implemented by the host `Win32` shim rather than by a guest file.
///
/// [`crate::loader::Loader`] consults `Win32::resolve` as well, so a module that
/// the shim recognises is treated as native even if it is not in this list.
pub const NATIVE_DLLS: &[&str] = &["kernel32.dll", "kernelbase.dll", "ntdll.dll"];

/// Normalise a module name for case-insensitive lookup.
///
/// Directory components and a trailing `.dll` are removed; both Windows and
/// Unix separators are accepted.
#[must_use]
pub fn normalize_name(name: &str) -> String {
    // Trailing separators or dots ("mod.dll.", "dir\mod.dll\") name the
    // same module as the bare file name.
    let trimmed = name.trim().trim_end_matches(['/', '\\', '.']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".dll").unwrap_or(&lower).to_owned()
}

/// True when `name` names one of the host-implemented DLLs.
#[must_use]
pub fn is_native(name: &str) -> bool {
    let normalized = normalize_name(name);
    NATIVE_DLLS
        .iter()
        .any(|dll| normalize_name(dll) == normalized)
}

/// True when `name` contains a path separator or a Windows drive prefix.
#[must_use]
pub fn has_path(name: &str) -> bool {
    name.contains('/') || name.contains('\\') || (name.len() >= 2 && name.as_bytes()[1] == b':')
}

/// Build candidate host paths for a DLL name in search-order priority.
///
/// Relative names that carry directory components are joined onto each
/// search directory component by component; `..` never escapes a search
/// directory (the sandbox policy resolves guest-relative paths first).
#[must_use]
pub fn candidate_paths(name: &str, search_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |path: PathBuf| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    let mut names = vec![name.to_owned()];
    if !name.to_ascii_lowercase().ends_with(".dll") {
        names.push(format!("{name}.dll"));
    }
    if has_path(name) {
        for dir in search_paths {
            for candidate in &names {
                if let Some(path) = safe_join(dir, candidate) {
                    push(path);
                }
            }
        }
        // Bare relative form last, for embedders whose host working
        // directory is meaningful and for host-absolute paths. Parent
        // traversal is never accepted here.
        for candidate in &names {
            if !candidate.split(['/', '\\']).any(|part| part == "..") {
                push(PathBuf::from(candidate));
            }
        }
        return out;
    }
    for dir in search_paths {
        for candidate in &names {
            push(dir.join(candidate));
        }
    }
    for candidate in &names {
        push(PathBuf::from(candidate));
    }
    out
}

/// Join `relative` onto `dir`, normalising `.` and refusing `..` (which
/// would leave the search directory).
fn safe_join(dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for component in relative.split(['/', '\\']) {
        match component {
            "" | "." => {}
            ".." => return None,
            other => path.push(other),
        }
    }
    Some(path)
}

/// Find a DLL file on the host filesystem, including case-insensitive matches
/// inside each search directory (host filesystems are often case-sensitive).
#[must_use]
pub fn find_file(name: &str, search_paths: &[PathBuf]) -> Option<PathBuf> {
    for candidate in candidate_paths(name, search_paths) {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if has_path(name) {
        // Multi-component names were already tried per directory; the
        // basename fallback below would ignore the requested subdirectory.
        return None;
    }
    let wanted = normalize_name(name);
    for dir in search_paths {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        // Directory iteration order is unspecified; sort so a
        // case-insensitive hit is the same file on every run.
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        paths.sort_by(|a, b| {
            let key = |p: &PathBuf| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase()
            };
            key(a).cmp(&key(b)).then_with(|| a.cmp(b))
        });
        for path in paths {
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if normalize_name(file_name) == wanted {
                return Some(path);
            }
        }
    }
    None
}

/// Resolve an override key the same way as a loaded module name.
#[must_use]
pub fn override_key(name: &str) -> String {
    normalize_name(name)
}

/// Split a forwarder string `DLL.Function` / `DLL.#12`.
#[must_use]
pub fn split_forwarder(text: &str) -> Option<(&str, ForwarderSymbol<'_>)> {
    parse_forwarder(text)
}

/// Names of every DLL an image imports, in directory order and without
/// duplicates (case-insensitive).
#[must_use]
pub fn dependency_names(image: &PeImage) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bound_names = image
        .bound_imports
        .iter()
        .map(|bound| bound.module.as_str());
    for module in image
        .imports
        .iter()
        .chain(image.delay_imports())
        .map(|desc| desc.module.as_str())
        .chain(bound_names)
    {
        let norm = normalize_name(module);
        if !out.iter().any(|existing| normalize_name(existing) == norm) {
            out.push(module.to_owned());
        }
    }
    out
}

/// True when `path` is the same module as `name` (by normalised name).
#[must_use]
pub fn same_module(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|file| normalize_name(file) == normalize_name(name))
}
