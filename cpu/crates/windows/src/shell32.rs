//! `shell32.dll` tail: folder paths, shell file operations, drag/drop
//! queries, icon extraction and shell-execute models.
//!
//! Everything stays inside the sandbox: `SHFileOperationW` works on the
//! guest paths resolved by the [`crate::files`] sandbox policy, and
//! `ShellExecuteExW` never launches a host process (it reports success the
//! same way `ShellExecuteA/W` already do). Dropped-file delivery is not
//! modelled - there is no `WM_DROPFILES` source - so the `HDROP` queries
//! report an empty drop list.

use std::collections::BTreeSet;

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;
use crate::error_codes::*;
use crate::files::FileError;

/// Per-process shell state kept on [`Win32`].
#[derive(Debug, Default)]
pub struct Shell {
    /// Windows that accepted dropped files via `DragAcceptFiles`.
    pub drag_accept: BTreeSet<u64>,
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// DOS-style error codes returned by `SHFileOperationW` (nonzero = error).
const DE_SOURCE: u64 = 0x71;
const DE_DEST: u64 = 0x72;
const DE_ACCESS: u64 = 0x73;
const DE_DELETE: u64 = 0x74;
const DE_COPY: u64 = 0x7C;

const FO_MOVE: u32 = 0x0001;
const FO_COPY: u32 = 0x0002;
const FO_DELETE: u32 = 0x0003;
const FO_RENAME: u32 = 0x0004;

/// `FILEOP_FLAGS` bits honored here (previously read and discarded).
const FOF_FILESONLY: u16 = 0x0080;
const FOF_NOCONFIRMATION: u16 = 0x0010;
const FOF_NORECURSION: u16 = 0x1000;

impl Win32 {
    fn shell_is_x64(&self) -> bool {
        self.arch() == GuestArch::X64
    }

    fn shell_write_ptr(&mut self, at: u64, value: u64) {
        if self.shell_is_x64() {
            let _ = self.memory.write_u64(at, value);
        } else {
            let _ = self.memory.write_u32(at, value as u32);
        }
    }

    /// Read a NUL-separated, double-NUL terminated wide string list.
    fn read_multi_wsz(&self, address: u64) -> Vec<String> {
        let mut items = Vec::new();
        if address == 0 {
            return items;
        }
        let mut cursor = address;
        let mut current = Vec::new();
        for _ in 0..(1 << 16) {
            let unit = match self.memory.read_u16(cursor) {
                Ok(unit) => unit,
                Err(_) => break,
            };
            cursor += 2;
            if unit == 0 {
                if current.is_empty() {
                    break;
                }
                items.push(String::from_utf16_lossy(&current));
                current.clear();
            } else {
                current.push(unit);
            }
        }
        items
    }

    fn write_wide_text(&mut self, at: u64, text: &str, cch: u64) {
        if at == 0 || cch == 0 {
            return;
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        let count = (units.len() as u64).min(cch - 1);
        for (i, unit) in units.iter().take(count as usize).enumerate() {
            let _ = self.memory.write_u16(at + i as u64 * 2, *unit);
        }
        let _ = self.memory.write_u16(at + count * 2, 0);
    }

    fn write_ansi_text(&mut self, at: u64, text: &str, cch: u64) {
        if at == 0 || cch == 0 {
            return;
        }
        let bytes = text.as_bytes();
        let count = (bytes.len() as u64).min(cch - 1);
        let _ = self.memory.write(at, &bytes[..count as usize]);
        let _ = self.memory.write_u8(at + count, 0);
    }

    /// `SHGetSpecialFolderPathW(hwnd, pszPath, csidl, fCreate)`.
    pub(crate) fn sh_get_special_folder_path_w(&mut self, args: &[u64]) -> u64 {
        let path = arg(args, 1);
        if path == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        self.write_wide_text(path, "C:\\", 260);
        self.last_error = 0;
        1
    }

    /// `SHGetFolderPathA(hwnd, csidl, hToken, dwFlags, pszPath)`.
    pub(crate) fn sh_get_folder_path_a(&mut self, args: &[u64]) -> u64 {
        let path = arg(args, 4);
        if path == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return u64::from(ERROR_INVALID_PARAMETER);
        }
        self.write_ansi_text(path, "C:\\", 260);
        self.last_error = 0;
        0
    }

    /// `ExtractIconExW(szFile, nIconIndex, phiconLarge, phiconSmall, nIcons)`.
    /// No HICON model exists: the requested slots are zeroed and zero icons
    /// are reported.
    pub(crate) fn extract_icon_ex_w(&mut self, args: &[u64]) -> u64 {
        let large = arg(args, 2);
        let small = arg(args, 3);
        let count = arg(args, 4).min(64);
        // HICON array stride is the pointer size (was hardcoded 8:
        // on x86 that wrote past the guest's 4-byte-per-icon array).
        let stride = if self.shell_is_x64() { 8 } else { 4 };
        for i in 0..count {
            if large != 0 {
                self.shell_write_ptr(large + i * stride, 0);
            }
            if small != 0 {
                self.shell_write_ptr(small + i * stride, 0);
            }
        }
        0
    }

    /// `ExtractIconW(hInst, lpszExeFileName, nIconIndex)` - no icon model.
    pub(crate) fn extract_icon_w(&mut self, _args: &[u64]) -> u64 {
        0
    }

    /// `SHCreateDirectoryExW(hwnd, pszPath, psa)`: create every missing
    /// component inside the sandbox. Returns `ERROR_SUCCESS` (0) or a
    /// Win32 error code.
    pub(crate) fn sh_create_directory_ex_w(&mut self, args: &[u64]) -> u64 {
        let path_ptr = arg(args, 1);
        let path = match self.read_wide_path(path_ptr) {
            Some(path) => path,
            None => return u64::from(ERROR_INVALID_PARAMETER),
        };
        let absolute = crate::path::resolve_absolute(&path, self.current_directory());
        let mut prefix = String::new();
        for component in absolute.split('\\') {
            if component.is_empty() {
                continue;
            }
            if prefix.is_empty() {
                prefix.push_str(component);
            } else {
                prefix.push('\\');
                prefix.push_str(component);
            }
            if prefix.ends_with(':') {
                continue; // drive root already exists
            }
            match self.files.create_directory(&prefix) {
                Ok(()) | Err(FileError::AlreadyExists) => {}
                Err(error) => return u64::from(error.win32_code()),
            }
        }
        u64::from(ERROR_SUCCESS)
    }

    fn read_wide_path(&self, ptr: u64) -> Option<String> {
        if ptr == 0 {
            return None;
        }
        crate::string::read_wide_cstring(&self.memory, ptr, 260).ok()
    }

    /// `SHFileOperationW(lpFileOp)`: sandboxed copy/move/delete/rename.
    ///
    /// `FOF_ALLOWUNDO` is accepted but there is no recycle bin - deletions
    /// are permanent. Wildcards and the progress UI are not modelled.
    pub(crate) fn sh_file_operation_w(&mut self, args: &[u64]) -> u64 {
        let op = arg(args, 0);
        if op == 0 {
            return DE_SOURCE;
        }
        let x64 = self.shell_is_x64();
        let wfunc_at = if x64 { 8 } else { 4 };
        let pfrom_at = if x64 { 16 } else { 8 };
        let pto_at = if x64 { 24 } else { 12 };
        let flags_at = if x64 { 32 } else { 16 };
        // x86 BOOL fAnyOperationsAborted sits at 20 (2 pad bytes after
        // the WORD fFlags at 16); 18 overlapped fFlags.
        let aborted_at = if x64 { 36 } else { 20 };
        let wfunc = self.memory.read_u32(op + wfunc_at).unwrap_or(0);
        let pfrom = self.shell_read_ptr(op + pfrom_at);
        let pto = self.shell_read_ptr(op + pto_at);
        let flags = self.memory.read_u16(op + flags_at).unwrap_or(0);
        if self.memory.write_u32(op + aborted_at, 0).is_err() {
            return DE_SOURCE;
        }
        let sources = self.read_multi_wsz(pfrom);
        if sources.is_empty() {
            return DE_SOURCE;
        }
        let targets = self.read_multi_wsz(pto);
        let mut result = 0u64;
        for (index, source) in sources.iter().enumerate() {
            let target = if targets.len() > 1 {
                targets.get(index).cloned().unwrap_or_default()
            } else {
                targets.first().cloned().unwrap_or_default()
            };
            if let Err(code) = self.shell_file_operation_one(wfunc, source, &target, flags) {
                result = code;
                let _ = self.memory.write_u32(op + aborted_at, 1);
                break;
            }
        }
        result
    }

    fn shell_read_ptr(&self, at: u64) -> u64 {
        if self.shell_is_x64() {
            self.memory.read_u64(at).unwrap_or(0)
        } else {
            u64::from(self.memory.read_u32(at).unwrap_or(0))
        }
    }

    fn shell_file_operation_one(
        &mut self,
        wfunc: u32,
        source: &str,
        target: &str,
        flags: u16,
    ) -> Result<(), u64> {
        let from = crate::path::resolve_absolute(source, self.current_directory());
        let to = crate::path::resolve_absolute(target, self.current_directory());
        let resolved_from = self
            .files
            .policy()
            .resolve(&from)
            .map_err(|_| DE_SOURCE)?;
        let host_from = resolved_from.host_path.clone();
        let metadata = std::fs::metadata(&host_from).map_err(|_| DE_SOURCE)?;
        // FILEOP_FLAGS honored (HIGH-5): recursion/file-only and
        // read-only confirmation semantics instead of discarding flags.
        if metadata.is_dir() && flags & (FOF_FILESONLY | FOF_NORECURSION) != 0 {
            return Err(DE_DEST);
        }
        let read_only = metadata.permissions().readonly();
        match wfunc {
            FO_DELETE => {
                if !resolved_from.writable {
                    return Err(DE_ACCESS);
                }
                if read_only && flags & FOF_NOCONFIRMATION == 0 {
                    return Err(DE_ACCESS);
                }
                if metadata.is_dir() {
                    std::fs::remove_dir_all(&host_from).map_err(|_| DE_DELETE)
                } else {
                    std::fs::remove_file(&host_from).map_err(|_| DE_DELETE)
                }
            }
            FO_COPY | FO_MOVE | FO_RENAME => {
                if to.is_empty() {
                    return Err(DE_DEST);
                }
                let mut destination = to.clone();
                let existing_dir = self
                    .files
                    .policy()
                    .resolve(&destination)
                    .ok()
                    .and_then(|r| std::fs::metadata(&r.host_path).ok())
                    .is_some_and(|m| m.is_dir());
                if existing_dir {
                    let name = from.rsplit('\\').next().unwrap_or("file");
                    destination = format!("{}\\{}", destination.trim_end_matches('\\'), name);
                }
                let resolved_to = self
                    .files
                    .policy()
                    .resolve(&destination)
                    .map_err(|_| DE_DEST)?;
                if !resolved_to.writable {
                    return Err(DE_ACCESS);
                }
                let host_to = resolved_to.host_path.clone();
                if flags & FOF_NOCONFIRMATION == 0 {
                    if let Ok(dest_meta) = std::fs::metadata(&host_to) {
                        if dest_meta.permissions().readonly() {
                            return Err(DE_ACCESS);
                        }
                    }
                }
                if metadata.is_dir() {
                    copy_directory(&host_from, &host_to).map_err(|_| DE_COPY)?;
                    if wfunc != FO_COPY {
                        std::fs::remove_dir_all(&host_from).map_err(|_| DE_DELETE)?;
                    }
                } else {
                    if let Some(parent) = host_to.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    std::fs::copy(&host_from, &host_to).map_err(|_| DE_COPY)?;
                    if wfunc != FO_COPY {
                        std::fs::remove_file(&host_from).map_err(|_| DE_DELETE)?;
                    }
                }
                Ok(())
            }
            _ => Err(DE_SOURCE),
        }
    }

    /// `DragAcceptFiles(hwnd, fAccept)`.
    pub(crate) fn drag_accept_files(&mut self, args: &[u64]) -> u64 {
        let hwnd = arg(args, 0);
        if arg(args, 1) != 0 {
            self.shell.drag_accept.insert(hwnd);
        } else {
            self.shell.drag_accept.remove(&hwnd);
        }
        0
    }

    /// `DragQueryFileW(hDrop, iFile, lpszFile, cch)`: no `WM_DROPFILES`
    /// source exists, so the drop list is always empty.
    pub(crate) fn drag_query_file_w(&mut self, args: &[u64]) -> u64 {
        let index = arg(args, 1) as u32;
        let buffer = arg(args, 2);
        let cch = arg(args, 3);
        if index == u32::MAX {
            return 0; // file count
        }
        if buffer != 0 {
            self.write_wide_text(buffer, "", cch);
        }
        0
    }

    /// `DragQueryPoint(hDrop, ppt)`.
    pub(crate) fn drag_query_point(&mut self, _args: &[u64]) -> u64 {
        0
    }

    /// `DragFinish(hDrop)`.
    pub(crate) fn drag_finish(&mut self, _args: &[u64]) -> u64 {
        0
    }

    /// `ShellExecuteExW(lpExecInfo)`: validate the structure, report the
    /// same synthetic success as `ShellExecute*`, never launch anything.
    pub(crate) fn shell_execute_ex_w(&mut self, args: &[u64]) -> u64 {
        let info = arg(args, 0);
        if info == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let x64 = self.shell_is_x64();
        let expected = if x64 { 112 } else { 60 };
        let size = u64::from(self.memory.read_u32(info).unwrap_or(0));
        if size != expected {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let file_at = if x64 { 24 } else { 16 };
        let inst_app_at = if x64 { 56 } else { 32 };
        let process_at = if x64 { 104 } else { 56 };
        let file = self.shell_read_ptr(info + file_at);
        if file != 0 && self.read_wide_path(file).is_none_or(|path| path.is_empty()) {
            self.last_error = ERROR_FILE_NOT_FOUND;
            return 0;
        }
        self.shell_write_ptr(info + inst_app_at, 42); // > 32 = success
        self.shell_write_ptr(info + process_at, 0); // nothing was launched
        self.last_error = 0;
        1
    }

    /// `SHGetFileInfoW(pszPath, dwFileAttributes, psfi, cbFileInfo, uFlags)`:
    /// attributes/display name/type name from the sandboxed file runtime.
    /// Icons are not modelled (`hIcon` is 0 and `iIcon` is -1).
    pub(crate) fn sh_get_file_info_w(&mut self, args: &[u64]) -> u64 {
        let path_ptr = arg(args, 0);
        let attributes_in = arg(args, 1) as u32;
        let info = arg(args, 2);
        let size = arg(args, 3);
        let flags = arg(args, 4) as u32;
        let x64 = self.shell_is_x64();
        let required = if x64 { 696 } else { 692 };
        if path_ptr == 0 || info == 0 || size < required {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let path = match self.read_wide_path(path_ptr) {
            Some(path) => path,
            None => {
                self.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        };
        let use_attributes = flags & 0x10 != 0; // SHGFI_USEFILEATTRIBUTES
        let absolute = crate::path::resolve_absolute(&path, self.current_directory());
        let attributes = if use_attributes {
            attributes_in
        } else {
            match self.files.get_attributes(&absolute) {
                Ok(attributes) => attributes,
                Err(error) => {
                    self.last_error = error.win32_code();
                    return 0;
                }
            }
        };
        let is_dir = attributes & 0x10 != 0;
        let display = path
            .rsplit(['\\', '/'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(&path)
            .to_owned();
        let type_name = if is_dir { "File folder" } else { "File" };
        // Icon fields: no icon model.
        self.shell_write_ptr(info, 0);
        let _ = self.memory.write_u32(info + if x64 { 8 } else { 4 }, u32::MAX); // iIcon
        let attributes_at = if x64 { 12 } else { 8 };
        let display_at = if x64 { 16 } else { 12 };
        let type_at = display_at + 520;
        let _ = self.memory.write_u32(info + attributes_at, attributes);
        self.write_wide_text(info + display_at, &display, 260);
        self.write_wide_text(info + type_at, type_name, 80);
        let mut result = 0u32;
        if flags & 0x200 != 0 {
            result |= 0x200; // SHGFI_DISPLAYNAME
        }
        if flags & 0x400 != 0 {
            result |= 0x400; // SHGFI_TYPENAME
        }
        if flags & 0x800 != 0 {
            result |= 0x800; // SHGFI_ATTRIBUTES
        }
        if flags & 0x100 != 0 {
            result |= 0x100; // SHGFI_ICON (null icon)
        }
        if flags & 0x4000 != 0 {
            result |= 0x4000; // SHGFI_SYSICONINDEX
        }
        if flags & 0x2000 != 0 {
            // SHGFI_EXETYPE: PE executable marker for .exe files.
            let is_exe = path.to_ascii_lowercase().ends_with(".exe");
            result = if is_exe { 0x0001_0000 } else { 0 };
        }
        self.last_error = 0;
        u64::from(result)
    }
}

/// Canonical form of `path` resolving the longest existing prefix
/// (for destinations that do not exist yet).
fn canonical_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let mut existing = path;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(existing) {
            let mut out = canon;
            for part in tail.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return out;
        }
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match existing.parent() {
                    Some(parent) => existing = parent,
                    None => return path.to_path_buf(),
                }
            }
            None => return path.to_path_buf(),
        }
    }
}

fn copy_directory(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    // Self-copy guard (HIGH-5): copying a directory into its own
    // subtree recursed forever (each level created the next `copy`
    // dir, which the live read_dir then visited).
    let from_canon = std::fs::canonicalize(from)?;
    let to_canon = canonical_prefix(to);
    if to_canon == from_canon || to_canon.starts_with(&from_canon) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot copy a directory into itself",
        ));
    }
    // Iterative two-phase copy: first collect the whole tree,
    // rejecting any symlink nested inside it (the policy resolve()
    // only checks the top source path, so a nested link could smuggle
    // host files outside the sandbox into the guest-readable copy),
    // then perform the copies.
    let mut plan: Vec<(std::path::PathBuf, std::path::PathBuf, bool)> = Vec::new();
    let mut stack: Vec<(std::path::PathBuf, std::path::PathBuf)> =
        vec![(from.to_path_buf(), to.to_path_buf())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
        for entry in std::fs::read_dir(&src_dir)? {
            let entry = entry?;
            let meta = std::fs::symlink_metadata(entry.path())?;
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symlinks are not copied into the sandbox",
                ));
            }
            let target = dst_dir.join(entry.file_name());
            if meta.is_dir() {
                stack.push((entry.path(), target.clone()));
                plan.push((entry.path(), target, true));
            } else {
                plan.push((entry.path(), target, false));
            }
            if plan.len() > 100_000 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "directory tree too large to copy",
                ));
            }
        }
    }
    std::fs::create_dir_all(to)?;
    for (src, dst, is_dir) in plan {
        if is_dir {
            std::fs::create_dir_all(&dst)?;
        } else {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

// ----- thunks ------------------------------------------------------------

fn sh_get_special_folder_path_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.sh_get_special_folder_path_w(args)
}

fn sh_get_folder_path_a(w: &mut Win32, args: &[u64]) -> u64 {
    w.sh_get_folder_path_a(args)
}

fn extract_icon_ex_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.extract_icon_ex_w(args)
}

fn extract_icon_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.extract_icon_w(args)
}

fn sh_create_directory_ex_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.sh_create_directory_ex_w(args)
}

fn sh_file_operation_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.sh_file_operation_w(args)
}

fn drag_accept_files(w: &mut Win32, args: &[u64]) -> u64 {
    w.drag_accept_files(args)
}

fn drag_query_file_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.drag_query_file_w(args)
}

fn drag_query_point(w: &mut Win32, args: &[u64]) -> u64 {
    w.drag_query_point(args)
}

fn drag_finish(w: &mut Win32, args: &[u64]) -> u64 {
    w.drag_finish(args)
}

fn shell_execute_ex_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.shell_execute_ex_w(args)
}

fn sh_get_file_info_w(w: &mut Win32, args: &[u64]) -> u64 {
    w.sh_get_file_info_w(args)
}

/// Register the shell32 tail exports (idempotent).
pub fn register_shell32_modules(win32: &mut Win32) {
    if win32.proc_address("shell32.dll", "SHGetSpecialFolderPathW").is_some() {
        return;
    }
    let exports: &[(&str, crate::api::NativeThunk)] = &[
        ("SHGetSpecialFolderPathW", sh_get_special_folder_path_w),
        ("SHGetFolderPathA", sh_get_folder_path_a),
        ("ExtractIconExW", extract_icon_ex_w),
        ("ExtractIconW", extract_icon_w),
        ("SHCreateDirectoryExW", sh_create_directory_ex_w),
        ("SHFileOperationW", sh_file_operation_w),
        ("DragAcceptFiles", drag_accept_files),
        ("DragQueryFileW", drag_query_file_w),
        ("DragQueryPoint", drag_query_point),
        ("DragFinish", drag_finish),
        ("ShellExecuteExW", shell_execute_ex_w),
        ("SHGetFileInfoW", sh_get_file_info_w),
    ];
    for &(name, thunk) in exports {
        let _ = win32.register_native_export("shell32.dll", name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{SandboxPolicy, SandboxRoot};
    use nexarch_common::Protect;

    fn sandboxed(w: &mut Win32, root: &std::path::Path) {
        w.add_sandbox_root(SandboxRoot::new("C:\\", root.to_path_buf()));
        let mut policy = SandboxPolicy::new(vec![SandboxRoot::new("C:\\", root.to_path_buf())]);
        policy.current_dir = "C:\\".into();
        w.set_sandbox_policy(policy);
    }

    fn write_wide(w: &mut Win32, at: u64, text: &str) {
        crate::string::write_wide_cstring(&mut w.memory, at, text).unwrap();
    }

    /// Write a double-NUL terminated wide multi-string list.
    fn write_multi(w: &mut Win32, at: u64, items: &[&str]) {
        let mut cursor = at;
        for item in items {
            for unit in item.encode_utf16().chain(std::iter::once(0)) {
                w.memory.write_u16(cursor, unit).unwrap();
                cursor += 2;
            }
        }
        w.memory.write_u16(cursor, 0).unwrap();
    }

    #[test]
    fn special_folder_paths() {
        let mut w = Win32::new();
        let path = w.memory.allocate(0x220, Protect::ReadWrite).unwrap();
        assert_eq!(w.sh_get_special_folder_path_w(&[0, path, 5, 0]), 1);
        assert_eq!(w.memory.read_u16(path).unwrap(), u16::from(b'C'));
        let ansi = w.memory.allocate(0x110, Protect::ReadWrite).unwrap();
        assert_eq!(w.sh_get_folder_path_a(&[0, 5, 0, 0, ansi]), 0);
        assert_eq!(w.memory.read_u8(ansi).unwrap(), b'C');
    }

    #[test]
    fn create_directory_ex_is_recursive() {
        let temp = std::env::temp_dir().join(format!(
            "nexarch-shell-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp).unwrap();
        let mut w = Win32::new();
        sandboxed(&mut w, &temp);
        let path = w.memory.allocate(0x220, Protect::ReadWrite).unwrap();
        write_wide(&mut w, path, "C:\\a\\b\\c");
        assert_eq!(w.sh_create_directory_ex_w(&[0, path, 0]), 0);
        assert!(temp.join("a/b/c").is_dir());
        // Idempotent.
        assert_eq!(w.sh_create_directory_ex_w(&[0, path, 0]), 0);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn file_operation_copies_moves_and_deletes() {
        let temp = std::env::temp_dir().join(format!(
            "nexarch-shfileop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(temp.join("in")).unwrap();
        std::fs::write(temp.join("in/data.txt"), b"hello shell").unwrap();
        let mut w = Win32::new();
        sandboxed(&mut w, &temp);
        // SHFILEOPSTRUCTW (x64): hwnd@0, wFunc@8, pFrom@16, pTo@24, fFlags@32,
        // fAnyOperationsAborted@36.
        let op = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        let from = w.memory.allocate(0x120, Protect::ReadWrite).unwrap();
        let to = w.memory.allocate(0x120, Protect::ReadWrite).unwrap();
        write_multi(&mut w, from, &["C:\\in\\data.txt"]);
        write_multi(&mut w, to, &["C:\\in\\copy.txt"]);
        w.memory.write_u32(op + 8, FO_COPY).unwrap();
        w.memory.write_u64(op + 16, from).unwrap();
        w.memory.write_u64(op + 24, to).unwrap();
        assert_eq!(w.sh_file_operation_w(&[op]), 0);
        assert_eq!(std::fs::read(temp.join("in/copy.txt")).unwrap(), b"hello shell");
        // Move the copy over a new name, then delete it.
        let to2 = w.memory.allocate(0x120, Protect::ReadWrite).unwrap();
        write_multi(&mut w, to2, &["C:\\in\\moved.txt"]);
        w.memory.write_u64(op + 16, to).unwrap();
        w.memory.write_u64(op + 24, to2).unwrap();
        w.memory.write_u32(op + 8, FO_MOVE).unwrap();
        assert_eq!(w.sh_file_operation_w(&[op]), 0);
        assert!(!temp.join("in/copy.txt").exists());
        assert_eq!(std::fs::read(temp.join("in/moved.txt")).unwrap(), b"hello shell");
        w.memory.write_u64(op + 16, to2).unwrap();
        w.memory.write_u32(op + 8, FO_DELETE).unwrap();
        assert_eq!(w.sh_file_operation_w(&[op]), 0);
        assert!(!temp.join("in/moved.txt").exists());
        // A missing source is a nonzero error and marks the operation aborted.
        w.memory.write_u32(op + 36, 0).unwrap();
        let missing = w.memory.allocate(0x120, Protect::ReadWrite).unwrap();
        write_multi(&mut w, missing, &["C:\\in\\nope.txt"]);
        w.memory.write_u64(op + 16, missing).unwrap();
        assert_ne!(w.sh_file_operation_w(&[op]), 0);
        assert_eq!(w.memory.read_u32(op + 36).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn drag_queries_report_an_empty_drop_list() {
        let mut w = Win32::new();
        let buffer = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        w.memory.write_u16(buffer, 0xaaaa).unwrap();
        assert_eq!(w.drag_accept_files(&[0x100, 1]), 0);
        assert!(w.shell.drag_accept.contains(&0x100));
        assert_eq!(w.drag_query_file_w(&[1, u64::from(u32::MAX), 0, 0]), 0);
        assert_eq!(w.drag_query_file_w(&[1, 0, buffer, 16]), 0);
        assert_eq!(w.memory.read_u16(buffer).unwrap(), 0);
        assert_eq!(w.drag_query_point(&[1, 0]), 0);
        assert_eq!(w.drag_finish(&[1]), 0);
        assert_eq!(w.drag_accept_files(&[0x100, 0]), 0);
        assert!(!w.shell.drag_accept.contains(&0x100));
    }

    #[test]
    fn shell_execute_ex_validates_size_and_reports_success() {
        let mut w = Win32::new();
        let info = w.memory.allocate(0x80, Protect::ReadWrite).unwrap();
        w.memory.write_u32(info, 60).unwrap(); // wrong for x64
        assert_eq!(w.shell_execute_ex_w(&[info]), 0);
        assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
        w.memory.write_u32(info, 112).unwrap();
        assert_eq!(w.shell_execute_ex_w(&[info]), 1);
        assert_eq!(w.memory.read_u32(info + 56).unwrap(), 42);
        assert_eq!(w.memory.read_u64(info + 104).unwrap(), 0);
    }

    #[test]
    fn shell_execute_ex_layout_follows_guest_width() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let info = w.memory.allocate(0x60, Protect::ReadWrite).unwrap();
        w.memory.write_u32(info, 60).unwrap();
        assert_eq!(w.shell_execute_ex_w(&[info]), 1);
        assert_eq!(w.memory.read_u32(info + 32).unwrap(), 42);
    }

    #[test]
    fn get_file_info_fills_names_and_attributes() {
        let mut w = Win32::new();
        let path = w.memory.allocate(0x220, Protect::ReadWrite).unwrap();
        write_wide(&mut w, path, "C:\\game\\readme.txt");
        let info = w.memory.allocate(0x300, Protect::ReadWrite).unwrap();
        let result =
            w.sh_get_file_info_w(&[path, 0x20, info, 0x300, 0x10 | 0x200 | 0x400 | 0x800]);
        assert_eq!(result, 0x200 | 0x400 | 0x800);
        assert_eq!(w.memory.read_u32(info + 12).unwrap(), 0x20);
        let mut name = Vec::new();
        for i in 0..10 {
            name.push(w.memory.read_u16(info + 16 + i * 2).unwrap());
        }
        assert_eq!(String::from_utf16(&name).unwrap(), "readme.txt");
        assert_eq!(w.memory.read_u16(info + 16 + 20).unwrap(), 0);
    }

    #[test]
    fn extract_icon_reports_no_icons() {
        let mut w = Win32::new();
        let large = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let small = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write_u64(large, 0xdead).unwrap();
        assert_eq!(w.extract_icon_ex_w(&[0, 0, large, small, 2]), 0);
        assert_eq!(w.memory.read_u64(large).unwrap(), 0);
        assert_eq!(w.extract_icon_w(&[0, 0, 0]), 0);
    }

    #[test]
    fn shell_tail_exports_dispatch_by_name() {
        let mut w = Win32::new();
        assert_eq!(
            w.dispatch("shell32.dll", "DragQueryFileW", &[0, u64::from(u32::MAX), 0, 0]),
            Some(0)
        );
        assert_eq!(
            w.dispatch("shell32.dll", "ExtractIconW", &[0, 0, 0]),
            Some(0)
        );
        assert_eq!(w.dispatch("shell32.dll", "DragFinish", &[0]), Some(0));
    }
}
