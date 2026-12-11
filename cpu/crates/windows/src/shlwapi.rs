//! `shlwapi.dll` path helpers used by the reference games.

use nexarch_common::GuestMemory;

use crate::api::Win32;

pub const SHLWAPI_MODULE: &str = "shlwapi.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn read_wide(win32: &Win32, ptr: u64) -> String {
    if ptr == 0 {
        return String::new();
    }
    let mut units = Vec::new();
    for i in 0..4096u64 {
        match win32.memory.read_u16(ptr + i * 2) {
            Ok(0) | Err(_) => break,
            Ok(u) => units.push(u),
        }
    }
    String::from_utf16_lossy(&units)
}

fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni, mut star, mut retry) = (0usize, 0usize, usize::MAX, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            retry = ni;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            retry += 1;
            ni = retry;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// `PathMatchSpecW(pszFile, pszSpec)`.
fn path_match_spec_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let file = read_wide(win32, arg(args, 0));
    let spec = read_wide(win32, arg(args, 1));
    u64::from(glob_match(&spec, &file))
}

/// Canonicalize a wide path (`.`/`..` collapse, absolute against the
/// sandbox current directory when relative).
fn canonicalize_wide(win32: &Win32, src: &str) -> String {
    let combined = if src.starts_with("\\\\") || src.get(1..3) == Some(":\\") {
        src.to_owned()
    } else {
        let cwd = win32.current_directory();
        let joined = if cwd.ends_with('\\') {
            format!("{cwd}{src}")
        } else {
            format!("{cwd}\\{src}")
        };
        joined
    };
    let unc = combined.starts_with("\\\\");
    let mut parts: Vec<&str> = Vec::new();
    for part in combined.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                // Never pop the drive/prefix root segment.
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            _ => parts.push(part),
        }
    }
    let joined = parts.join("\\");
    if unc && !joined.starts_with("\\\\") {
        format!("\\\\{joined}")
    } else {
        joined
    }
}

/// `PathCanonicalizeW(pszDst, pszSrc)`.
fn path_canonicalize_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let dst = arg(args, 0);
    if dst == 0 {
        return 0;
    }
    let src = read_wide(win32, arg(args, 1));
    let text = canonicalize_wide(win32, &src);
    let mut bytes = Vec::new();
    for unit in text.encode_utf16().chain(std::iter::once(0)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let _ = win32.memory.write(dst, &bytes);
    1
}

/// `PathIsNetworkPathW(pszPath)`: UNC prefix check.
fn path_is_network_path_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let text = read_wide(win32, arg(args, 0));
    u64::from(text.starts_with("\\\\"))
}

/// `SHDeleteKeyW(hKey, pszSubKey)`: delete through the registry store.
fn sh_delete_key_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(base) = crate::registry::predefined_hive(arg(args, 0)).map(str::to_owned) else {
        return 6;
    };
    let subkey = read_wide(win32, arg(args, 1));
    let full = match crate::registry::join_key_path(&base, &subkey) {
        Ok(path) => path,
        Err(_) => return 87,
    };
    match win32.registry.delete_key_path(&full) {
        Ok(()) => 0,
        Err(crate::registry::RegError::FileNotFound) => 2,
        Err(crate::registry::RegError::InvalidParameter(_)) => 87,
        Err(crate::registry::RegError::AccessDenied) => 5,
        Err(_) => 50,
    }
}

/// Register the shlwapi exports (idempotent).
pub fn register_shlwapi_modules(win32: &mut Win32) {
    if win32
        .proc_address(SHLWAPI_MODULE, "PathMatchSpecW")
        .is_some()
    {
        return;
    }
    let table: &[(&str, crate::api::NativeThunk)] = &[
        ("PathMatchSpecW", path_match_spec_w),
        ("PathMatchSpecA", path_match_spec_w),
        ("PathCanonicalizeW", path_canonicalize_w),
        ("PathCanonicalizeA", path_canonicalize_w),
        ("PathIsNetworkPathW", path_is_network_path_w),
        ("PathIsNetworkPathA", path_is_network_path_w),
        ("SHDeleteKeyW", sh_delete_key_w),
        ("SHDeleteKeyA", sh_delete_key_w),
    ];
    for &(name, thunk) in table {
        let _ = win32.register_native_export(SHLWAPI_MODULE, name, thunk);
    }
}
