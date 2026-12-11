//! WP2.3 — sandboxed file + registry runtime integration tests.
//!
//! Exercises the Win32 dispatch surface (`CreateFileA/W`, `ReadFile`,
//! registry `Reg*Ex` APIs) against temporary host roots: sandbox escape
//! attempts must fail without touching host files outside the roots,
//! dispositions/share/attributes/quotas must follow Win32 codes, and the
//! registry must round-trip typed values with deterministic persistence.

#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::unreadable_literal)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use nexarch_common::{GuestMemory, Protect};
use nexarch_windows::{
    ApiFn, CREATE_ALWAYS, CREATE_NEW, ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_FILE_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
    ERROR_NEGATIVE_SEEK, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_BEGIN, FILE_END, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GENERIC_READ, GENERIC_WRITE, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    INVALID_FILE_ATTRIBUTES, INVALID_HANDLE_VALUE, INVALID_SET_FILE_POINTER, KEY_ALL_ACCESS,
    KEY_READ, OPEN_ALWAYS, OPEN_EXISTING, REG_BINARY, REG_CREATED_NEW_KEY, REG_DWORD, REG_MULTI_SZ,
    REG_OPENED_EXISTING_KEY, REG_QWORD, REG_SZ, SandboxPolicy, SandboxRoot, Win32,
};

const SCRATCH: u64 = 0x0030_0000;
const NAME: u64 = SCRATCH;
const NAME2: u64 = SCRATCH + 0x1000;
const BUFFER: u64 = SCRATCH + 0x2000;
const DATA: u64 = SCRATCH + 0x4000;
const OUT32: u64 = SCRATCH + 0x6000;
const OUT32_B: u64 = SCRATCH + 0x6008;
const OUT64: u64 = SCRATCH + 0x6010;
const RESULT_HANDLE: u64 = SCRATCH + 0x6020;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TempBase(PathBuf);
impl TempBase {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "nexarch-wp23-it-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}
impl Drop for TempBase {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup_win32(root: &Path) -> Win32 {
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();
    w.set_sandbox_policy(SandboxPolicy::with_root("C:\\", root.to_path_buf()));
    w
}

fn put_str(w: &mut Win32, addr: u64, text: &str) {
    w.memory
        .write(addr, format!("{text}\0").as_bytes())
        .unwrap();
}

fn put_wstr(w: &mut Win32, addr: u64, text: &str) {
    let mut bytes = Vec::new();
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    w.memory.write(addr, &bytes).unwrap();
}

fn get_str(w: &Win32, addr: u64) -> String {
    w.memory.read_cstring(addr, 4096).unwrap()
}

fn create_file(
    w: &mut Win32,
    path: &str,
    access: u32,
    share: u32,
    disposition: u32,
    attrs: u32,
) -> u64 {
    put_str(w, NAME, path);
    w.dispatch(
        "kernel32.dll",
        "CreateFileA",
        &[
            NAME,
            access as u64,
            share as u64,
            0,
            disposition as u64,
            attrs as u64,
            0,
        ],
    )
    .unwrap()
}

fn create_rw(w: &mut Win32, path: &str) -> u64 {
    let h = create_file(
        w,
        path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        CREATE_ALWAYS,
        FILE_ATTRIBUTE_NORMAL,
    );
    assert_ne!(
        h, INVALID_HANDLE_VALUE,
        "create {path}: err {}",
        w.last_error
    );
    h
}

fn write_guest(w: &mut Win32, h: u64, bytes: &[u8]) -> u64 {
    w.memory.write(DATA, bytes).unwrap();
    w.dispatch(
        "kernel32.dll",
        "WriteFile",
        &[h, DATA, bytes.len() as u64, OUT32, 0],
    )
    .unwrap()
}

fn read_guest(w: &mut Win32, h: u64, max: u64) -> Vec<u8> {
    assert_eq!(
        w.dispatch("kernel32.dll", "ReadFile", &[h, BUFFER, max, OUT32, 0])
            .unwrap(),
        1,
        "ReadFile err {}",
        w.last_error
    );
    let n = w.memory.read_u32(OUT32).unwrap() as usize;
    let mut out = vec![0u8; n];
    if n > 0 {
        w.memory.read(BUFFER, &mut out).unwrap();
    }
    out
}

#[test]
fn file_roundtrip_create_write_seek_read_close() {
    let tmp = TempBase::new("roundtrip");
    let root = tmp.join("root");
    fs::create_dir_all(root.join("sub")).unwrap();
    let mut w = setup_win32(&root);

    let h = create_rw(&mut w, "C:\\sub\\hello.txt");
    assert_eq!(write_guest(&mut w, h, b"hello world"), 1);
    assert_eq!(w.memory.read_u32(OUT32).unwrap(), 11);
    // Seek to 6 and read the tail.
    let pos = w
        .dispatch(
            "kernel32.dll",
            "SetFilePointer",
            &[h, 6, 0, FILE_BEGIN as u64],
        )
        .unwrap();
    assert_eq!(pos, 6);
    assert_eq!(read_guest(&mut w, h, 5), b"world");
    // EOF read succeeds with zero bytes.
    assert!(read_guest(&mut w, h, 5).is_empty());
    // Size queries.
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileSize", &[h, OUT32_B])
            .unwrap(),
        11
    );
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileSizeEx", &[h, OUT64])
            .unwrap(),
        1
    );
    assert_eq!(w.memory.read_u64(OUT64).unwrap(), 11);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);
    // Host bytes landed under the root (tail lowercased).
    assert_eq!(
        fs::read(root.join("sub/hello.txt")).unwrap(),
        b"hello world"
    );
    // Reopen case-insensitively and verify through the API.
    let h2 = create_file(
        &mut w,
        "c:\\SUB\\HELLO.TXT",
        GENERIC_READ,
        FILE_SHARE_READ,
        OPEN_EXISTING,
        0,
    );
    assert_ne!(h2, INVALID_HANDLE_VALUE);
    assert_eq!(read_guest(&mut w, h2, 11), b"hello world");
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h2]).unwrap(), 1);
    // Stale handle no longer works.
    assert_eq!(
        w.dispatch("kernel32.dll", "ReadFile", &[h2, BUFFER, 1, OUT32, 0])
            .unwrap(),
        0
    );
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);
}

#[test]
fn dispositions_and_missing_errors() {
    let tmp = TempBase::new("dispositions");
    let root = tmp.join("root");
    fs::create_dir_all(&root).unwrap();
    let mut w = setup_win32(&root);

    // OPEN_EXISTING missing file, existing parent -> 2.
    let h = create_file(&mut w, "C:\\nope.txt", GENERIC_READ, 0, OPEN_EXISTING, 0);
    assert_eq!(h, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_FILE_NOT_FOUND);
    // Missing parent -> 3.
    let h = create_file(
        &mut w,
        "C:\\missing\\nope.txt",
        GENERIC_READ,
        0,
        OPEN_EXISTING,
        0,
    );
    assert_eq!(h, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_PATH_NOT_FOUND);

    // CREATE_NEW then CREATE_NEW again -> ERROR_FILE_EXISTS (80).
    let h = create_file(&mut w, "C:\\a.txt", GENERIC_WRITE, 0, CREATE_NEW, 0);
    assert_ne!(h, INVALID_HANDLE_VALUE);
    assert_eq!(write_guest(&mut w, h, b"data"), 1);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);
    let h2 = create_file(&mut w, "C:\\a.txt", GENERIC_WRITE, 0, CREATE_NEW, 0);
    assert_eq!(h2, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_FILE_EXISTS);

    // CREATE_ALWAYS truncates.
    let h3 = create_rw(&mut w, "C:\\a.txt");
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileSize", &[h3, 0]).unwrap(),
        0
    );
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h3]).unwrap(), 1);

    // OPEN_ALWAYS creates when missing.
    let h4 = create_file(&mut w, "C:\\b.txt", GENERIC_WRITE, 0, OPEN_ALWAYS, 0);
    assert_ne!(h4, INVALID_HANDLE_VALUE);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h4]).unwrap(), 1);
    assert!(root.join("b.txt").exists());
}

#[test]
fn sandbox_escape_attempts_never_touch_outside() {
    let tmp = TempBase::new("escape");
    let root = tmp.join("root");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(tmp.join("outside.txt"), b"secret").unwrap();
    // Allowed root is the C:\Games subtree, so canonical paths that
    // traverse above it match no root and are denied.
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();
    let mut policy = SandboxPolicy::with_root("C:\\Games", &root);
    policy.current_dir = "C:\\Games".to_owned();
    w.set_sandbox_policy(policy);

    for escape in [
        "C:\\Games\\..\\outside.txt",
        "C:\\Games\\sub\\..\\..\\outside.txt",
        "..\\outside.txt",
        "\\\\?\\C:\\Games\\..\\outside.txt",
        "\\\\evil\\share\\outside.txt",
        "D:\\outside.txt",
        "C:\\outside.txt",
    ] {
        let h = create_file(
            &mut w,
            escape,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            OPEN_EXISTING,
            0,
        );
        assert_eq!(h, INVALID_HANDLE_VALUE, "{escape} opened!");
        assert_eq!(w.last_error, ERROR_ACCESS_DENIED, "{escape}");
        let h = create_file(
            &mut w,
            escape,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            CREATE_ALWAYS,
            0,
        );
        assert_eq!(h, INVALID_HANDLE_VALUE, "{escape} created!");
        assert_eq!(w.last_error, ERROR_ACCESS_DENIED, "{escape}");
    }
    assert_eq!(fs::read(tmp.join("outside.txt")).unwrap(), b"secret");

    // Symlink inside the root pointing outside is denied too.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.join("outside.txt"), root.join("link.txt")).unwrap();
        let h = create_file(
            &mut w,
            "C:\\Games\\link.txt",
            GENERIC_READ,
            0,
            OPEN_EXISTING,
            0,
        );
        assert_eq!(h, INVALID_HANDLE_VALUE);
        assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
        assert_eq!(fs::read(tmp.join("outside.txt")).unwrap(), b"secret");
    }

    // GetFullPathName canonicalizes traversals without granting access.
    put_str(&mut w, NAME, "C:\\Games\\sub\\..\\..\\outside.txt");
    let needed = w
        .dispatch("kernel32.dll", "GetFullPathNameA", &[NAME, 512, BUFFER, 0])
        .unwrap();
    assert_eq!(needed, "C:\\outside.txt".len() as u64 + 1);
    assert_eq!(get_str(&w, BUFFER), "C:\\outside.txt");
}

#[test]
fn current_directory_relative_paths_and_escape() {
    let tmp = TempBase::new("curdir");
    let root = tmp.join("root");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(tmp.join("outside.txt"), b"x").unwrap();
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();
    let mut policy = SandboxPolicy::with_root("C:\\Games", &root);
    policy.current_dir = "C:\\Games".to_owned();
    w.set_sandbox_policy(policy);

    // Guest SetCurrentDirectory to an absolute in-sandbox directory.
    put_str(&mut w, NAME, "C:\\Games\\sub");
    assert_eq!(
        w.dispatch("kernel32.dll", "SetCurrentDirectoryA", &[NAME])
            .unwrap(),
        1
    );
    let h = create_rw(&mut w, "rel.txt");
    assert_eq!(write_guest(&mut w, h, b"in-sub"), 1);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);
    assert_eq!(fs::read(root.join("sub/rel.txt")).unwrap(), b"in-sub");

    // From the root, `..\outside.txt` would escape and is denied.
    put_str(&mut w, NAME, "C:\\Games");
    assert_eq!(
        w.dispatch("kernel32.dll", "SetCurrentDirectoryA", &[NAME])
            .unwrap(),
        1
    );
    let h = create_file(
        &mut w,
        "..\\outside.txt",
        GENERIC_WRITE,
        0,
        CREATE_ALWAYS,
        0,
    );
    assert_eq!(h, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    assert_eq!(fs::read(tmp.join("outside.txt")).unwrap(), b"x");
}

#[test]
fn sharing_and_access_checks() {
    let tmp = TempBase::new("sharing");
    let root = tmp.join("root");
    fs::create_dir_all(&root).unwrap();
    let mut w = setup_win32(&root);

    // Open with share=0, then a second open must fail with 32.
    let h = create_file(
        &mut w,
        "C:\\f.txt",
        GENERIC_READ | GENERIC_WRITE,
        0,
        CREATE_ALWAYS,
        0,
    );
    assert_ne!(h, INVALID_HANDLE_VALUE);
    let h2 = create_file(
        &mut w,
        "C:\\f.txt",
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        0,
    );
    assert_eq!(h2, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_SHARING_VIOLATION);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);

    // Read-only handle cannot be written; write-only cannot be read.
    let hr = create_file(
        &mut w,
        "C:\\f.txt",
        GENERIC_READ,
        FILE_SHARE_READ,
        OPEN_EXISTING,
        0,
    );
    assert_ne!(hr, INVALID_HANDLE_VALUE);
    assert_eq!(write_guest(&mut w, hr, b"x"), 0);
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[hr]).unwrap(), 1);

    let hw = create_file(
        &mut w,
        "C:\\f.txt",
        GENERIC_WRITE,
        FILE_SHARE_WRITE,
        OPEN_EXISTING,
        0,
    );
    assert_ne!(hw, INVALID_HANDLE_VALUE);
    assert_eq!(
        w.dispatch("kernel32.dll", "ReadFile", &[hw, BUFFER, 1, OUT32, 0])
            .unwrap(),
        0
    );
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[hw]).unwrap(), 1);

    // Invalid handle + bad seek method + negative seek.
    assert_eq!(
        w.dispatch("kernel32.dll", "ReadFile", &[0xdead, BUFFER, 1, OUT32, 0])
            .unwrap(),
        0
    );
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);
    let h = create_rw(&mut w, "C:\\f.txt");
    let r = w
        .dispatch("kernel32.dll", "SetFilePointer", &[h, 0, 0, 99])
        .unwrap();
    assert_eq!(r, INVALID_SET_FILE_POINTER as u64);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    let r = w
        .dispatch(
            "kernel32.dll",
            "SetFilePointer",
            &[h, u64::from(u32::MAX), 0, FILE_BEGIN as u64],
        )
        .unwrap();
    assert_eq!(r, INVALID_SET_FILE_POINTER as u64);
    assert_eq!(w.last_error, ERROR_NEGATIVE_SEEK);
    // SetFilePointerEx / FILE_END seek works (file has 4 bytes now).
    assert_eq!(write_guest(&mut w, h, b"abcd"), 1);
    w.memory.write_u64(OUT64, 0).unwrap();
    assert_eq!(
        w.dispatch(
            "kernel32.dll",
            "SetFilePointerEx",
            &[h, u64::MAX, OUT64, FILE_END as u64]
        )
        .unwrap(),
        1
    );
    assert_eq!(w.memory.read_u64(OUT64).unwrap(), 3);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);
}

#[test]
fn attributes_directories_and_readonly() {
    let tmp = TempBase::new("attrs");
    let root = tmp.join("root");
    fs::create_dir_all(&root).unwrap();
    let mut w = setup_win32(&root);

    // Directory create + attributes.
    put_str(&mut w, NAME, "C:\\dir");
    assert_eq!(
        w.dispatch("kernel32.dll", "CreateDirectoryA", &[NAME, 0])
            .unwrap(),
        1
    );
    put_str(&mut w, NAME, "C:\\dir");
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileAttributesA", &[NAME])
            .unwrap(),
        FILE_ATTRIBUTE_DIRECTORY as u64
    );
    // Non-empty directory cannot be removed; empty one can.
    let hf = create_rw(&mut w, "C:\\dir\\inside.txt");
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[hf]).unwrap(), 1);
    put_str(&mut w, NAME, "C:\\dir");
    assert_eq!(
        w.dispatch("kernel32.dll", "RemoveDirectoryA", &[NAME])
            .unwrap(),
        0
    );
    put_str(&mut w, NAME2, "C:\\dir\\inside.txt");
    assert_eq!(
        w.dispatch("kernel32.dll", "DeleteFileA", &[NAME2]).unwrap(),
        1
    );
    put_str(&mut w, NAME, "C:\\dir");
    assert_eq!(
        w.dispatch("kernel32.dll", "RemoveDirectoryA", &[NAME])
            .unwrap(),
        1
    );

    // Missing attributes -> INVALID_FILE_ATTRIBUTES + 2/3.
    put_str(&mut w, NAME, "C:\\missing.txt");
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileAttributesA", &[NAME])
            .unwrap(),
        INVALID_FILE_ATTRIBUTES as u64
    );
    assert_eq!(w.last_error, ERROR_FILE_NOT_FOUND);
    put_str(&mut w, NAME, "C:\\nodir\\x.txt");
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileAttributesA", &[NAME])
            .unwrap(),
        INVALID_FILE_ATTRIBUTES as u64
    );
    assert_eq!(w.last_error, ERROR_PATH_NOT_FOUND);

    // Read-only file: writes and deletes are denied until cleared.
    let h = create_rw(&mut w, "C:\\ro.txt");
    assert_eq!(write_guest(&mut w, h, b"data"), 1);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);
    put_str(&mut w, NAME, "C:\\ro.txt");
    assert_eq!(
        w.dispatch(
            "kernel32.dll",
            "SetFileAttributesA",
            &[
                NAME,
                (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN) as u64
            ]
        )
        .unwrap(),
        1
    );
    let attrs = w
        .dispatch("kernel32.dll", "GetFileAttributesA", &[NAME])
        .unwrap() as u32;
    assert_eq!(attrs & FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_READONLY);
    assert_eq!(attrs & FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_HIDDEN);
    let hw = create_file(&mut w, "C:\\ro.txt", GENERIC_WRITE, 0, OPEN_EXISTING, 0);
    assert_eq!(hw, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    put_str(&mut w, NAME, "C:\\ro.txt");
    assert_eq!(
        w.dispatch("kernel32.dll", "DeleteFileA", &[NAME]).unwrap(),
        0
    );
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    put_str(&mut w, NAME, "C:\\ro.txt");
    assert_eq!(
        w.dispatch(
            "kernel32.dll",
            "SetFileAttributesA",
            &[NAME, FILE_ATTRIBUTE_NORMAL as u64]
        )
        .unwrap(),
        1
    );
    put_str(&mut w, NAME, "C:\\ro.txt");
    assert_eq!(
        w.dispatch("kernel32.dll", "DeleteFileA", &[NAME]).unwrap(),
        1
    );
    assert!(!root.join("ro.txt").exists());
}

#[test]
fn quota_disk_full_and_readonly_root() {
    let tmp = TempBase::new("quota");
    let root = tmp.join("root");
    let ro_root = tmp.join("ro");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&ro_root).unwrap();
    fs::write(ro_root.join("fixed.txt"), b"fixed").unwrap();
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();
    let mut policy = SandboxPolicy::new(vec![
        SandboxRoot::new("C:\\", &root),
        SandboxRoot::readonly("D:\\", &ro_root),
    ]);
    policy.max_file_bytes = Some(4);
    w.set_sandbox_policy(policy);

    // Quota: oversized write fails atomically with ERROR_DISK_FULL.
    let h = create_rw(&mut w, "C:\\q.txt");
    assert_eq!(write_guest(&mut w, h, b"toolong"), 0);
    assert_eq!(w.last_error, ERROR_DISK_FULL);
    assert_eq!(
        w.dispatch("kernel32.dll", "GetFileSize", &[h, 0]).unwrap(),
        0
    );
    assert_eq!(write_guest(&mut w, h, b"fits"), 1);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);

    // Read-only root: reads work, writes/creates/deletes are denied.
    let hr = create_file(
        &mut w,
        "D:\\fixed.txt",
        GENERIC_READ,
        FILE_SHARE_READ,
        OPEN_EXISTING,
        0,
    );
    assert_ne!(hr, INVALID_HANDLE_VALUE);
    assert_eq!(read_guest(&mut w, hr, 5), b"fixed");
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[hr]).unwrap(), 1);
    let hw = create_file(&mut w, "D:\\fixed.txt", GENERIC_WRITE, 0, CREATE_ALWAYS, 0);
    assert_eq!(hw, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    let hc = create_file(&mut w, "D:\\new.txt", GENERIC_WRITE, 0, CREATE_ALWAYS, 0);
    assert_eq!(hc, INVALID_HANDLE_VALUE);
    assert_eq!(w.last_error, ERROR_ACCESS_DENIED);
    assert!(!ro_root.join("new.txt").exists());
}

#[test]
fn wide_createfile_and_dispatch_resolve() {
    let tmp = TempBase::new("wide");
    let root = tmp.join("root");
    fs::create_dir_all(&root).unwrap();
    let mut w = setup_win32(&root);
    // Resolution through dispatch (incl. advapi32 registry names).
    assert_eq!(
        nexarch_windows::resolve("KERNEL32.DLL", "createfilew"),
        Some(ApiFn::CreateFileW)
    );
    assert_eq!(
        nexarch_windows::resolve("advapi32.dll", "_RegOpenKeyExA@20"),
        Some(ApiFn::RegOpenKeyExA)
    );
    put_wstr(&mut w, NAME, "C:\\wide.txt");
    let h = w
        .dispatch(
            "kernel32.dll",
            "CreateFileW",
            &[
                NAME,
                GENERIC_WRITE as u64,
                FILE_SHARE_WRITE as u64,
                0,
                CREATE_ALWAYS as u64,
                0,
                0,
            ],
        )
        .unwrap();
    assert_ne!(h, INVALID_HANDLE_VALUE, "err {}", w.last_error);
    assert_eq!(write_guest(&mut w, h, b"wide"), 1);
    assert_eq!(w.dispatch("kernel32.dll", "CloseHandle", &[h]).unwrap(), 1);
    assert_eq!(fs::read(root.join("wide.txt")).unwrap(), b"wide");

    // Default Win32 (no roots configured) denies all file access.
    let mut bare = Win32::new();
    bare.memory.reserve(SCRATCH, 0x1000).unwrap();
    bare.memory
        .commit(SCRATCH, 0x1000, Protect::ReadWrite)
        .unwrap();
    put_str(&mut bare, NAME, "C:\\anything.txt");
    let h = bare
        .dispatch(
            "kernel32.dll",
            "CreateFileA",
            &[NAME, GENERIC_WRITE as u64, 0, 0, CREATE_ALWAYS as u64, 0, 0],
        )
        .unwrap();
    assert_eq!(h, INVALID_HANDLE_VALUE);
    assert_eq!(bare.last_error, ERROR_ACCESS_DENIED);
}

fn reg_create_key(w: &mut Win32, root: u64, sub: &str) -> (u64, u32) {
    put_str(w, NAME, sub);
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegCreateKeyExA",
            &[
                root,
                NAME,
                0,
                0,
                0,
                KEY_ALL_ACCESS as u64,
                0,
                RESULT_HANDLE,
                OUT32,
            ],
        )
        .unwrap();
    assert_eq!(rc, 0, "RegCreateKeyEx {sub} rc={rc} err={}", w.last_error);
    (
        w.memory.read_u64(RESULT_HANDLE).unwrap(),
        w.memory.read_u32(OUT32).unwrap(),
    )
}

fn reg_set(w: &mut Win32, h: u64, name: &str, ty: u32, data: &[u8]) -> u64 {
    put_str(w, NAME, name);
    w.memory.write(DATA, data).unwrap();
    w.dispatch(
        "advapi32.dll",
        "RegSetValueExA",
        &[h, NAME, 0, ty as u64, DATA, data.len() as u64],
    )
    .unwrap()
}

fn reg_query(w: &mut Win32, h: u64, name: &str) -> (u32, Vec<u8>) {
    put_str(w, NAME, name);
    w.memory.write_u32(OUT32_B, 4096).unwrap();
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegQueryValueExA",
            &[h, NAME, 0, OUT32, BUFFER, OUT32_B],
        )
        .unwrap();
    assert_eq!(rc, 0, "RegQuery {name} rc={rc}");
    let ty = w.memory.read_u32(OUT32).unwrap();
    let n = w.memory.read_u32(OUT32_B).unwrap() as usize;
    let mut data = vec![0u8; n];
    if n > 0 {
        w.memory.read(BUFFER, &mut data).unwrap();
    }
    (ty, data)
}

#[test]
fn registry_crud_types_enum_and_errors() {
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();

    let (h, disp) = reg_create_key(&mut w, HKEY_LOCAL_MACHINE, "Software\\Nex\\Game");
    assert_eq!(disp, REG_CREATED_NEW_KEY);
    let (h_again, disp2) = reg_create_key(&mut w, HKEY_LOCAL_MACHINE, "software\\nex\\game");
    assert_eq!(disp2, REG_OPENED_EXISTING_KEY);
    assert_eq!(
        w.dispatch("advapi32.dll", "RegCloseKey", &[h_again])
            .unwrap(),
        0
    );

    // Typed values round-trip byte-exactly.
    assert_eq!(reg_set(&mut w, h, "Title", REG_SZ, b"hello\0"), 0);
    assert_eq!(
        reg_set(&mut w, h, "Count", REG_DWORD, &7u32.to_le_bytes()),
        0
    );
    assert_eq!(
        reg_set(
            &mut w,
            h,
            "Big",
            REG_QWORD,
            &0x1122_3344_5566_7788u64.to_le_bytes()
        ),
        0
    );
    assert_eq!(reg_set(&mut w, h, "Blob", REG_BINARY, &[0, 1, 254, 255]), 0);
    assert_eq!(reg_set(&mut w, h, "List", REG_MULTI_SZ, b"one\0two\0\0"), 0);
    assert_eq!(reg_set(&mut w, h, "Odd", 99, &[9, 9]), 0);

    let (ty, data) = reg_query(&mut w, h, "title");
    assert_eq!(ty, REG_SZ);
    assert_eq!(data.as_slice(), b"hello\0");
    let (ty, data) = reg_query(&mut w, h, "Count");
    assert_eq!(ty, REG_DWORD);
    assert_eq!(u32::from_le_bytes(data.clone().try_into().unwrap()), 7);
    let (ty, data) = reg_query(&mut w, h, "Big");
    assert_eq!(ty, REG_QWORD);
    assert_eq!(
        u64::from_le_bytes(data.clone().try_into().unwrap()),
        0x1122_3344_5566_7788
    );
    let (ty, data) = reg_query(&mut w, h, "Odd");
    assert_eq!((ty, data), (99, vec![9, 9])); // unknown type preserved

    // Missing value -> ERROR_FILE_NOT_FOUND.
    put_str(&mut w, NAME, "Nope");
    w.memory.write_u32(OUT32_B, 64).unwrap();
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegQueryValueExA",
            &[h, NAME, 0, OUT32, BUFFER, OUT32_B],
        )
        .unwrap();
    assert_eq!(rc, ERROR_FILE_NOT_FOUND as u64);

    // Small buffer -> ERROR_MORE_DATA with required size reported.
    put_str(&mut w, NAME, "Title");
    w.memory.write_u32(OUT32_B, 2).unwrap();
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegQueryValueExA",
            &[h, NAME, 0, OUT32, BUFFER, OUT32_B],
        )
        .unwrap();
    assert_eq!(rc, ERROR_MORE_DATA as u64);
    assert_eq!(w.memory.read_u32(OUT32_B).unwrap(), 6);

    // Enumeration is deterministic (sorted by lowercase value name).
    let mut names = Vec::new();
    for index in 0..10u64 {
        w.memory.write_u32(OUT32_B, 256).unwrap(); // name length in/out
        w.memory.write_u32(OUT32, 256).unwrap(); // reuse OUT32 after name call? see below
        let name_len_ptr = OUT32;
        let data_len_ptr = OUT32_B;
        // RegEnumValueA: type out goes to a scratch dword (use NAME2 area).
        let rc = w
            .dispatch(
                "advapi32.dll",
                "RegEnumValueA",
                &[h, index, BUFFER, name_len_ptr, 0, NAME2, DATA, data_len_ptr],
            )
            .unwrap();
        if rc == ERROR_NO_MORE_ITEMS as u64 {
            break;
        }
        assert_eq!(rc, 0, "enum {index} rc={rc}");
        names.push(get_str(&w, BUFFER));
    }
    // OUT32 was reused as the name-length cell; the enumeration wrote types
    // to NAME2. Names must be the sorted lowercase order.
    let mut sorted = names.clone();
    sorted.sort_by_key(|s| s.to_ascii_lowercase());
    assert_eq!(names, sorted);
    assert!(names.contains(&"Title".to_owned()));
    assert_eq!(names.len(), 6);

    // EnumKeyEx over the parent sees the subkey; out-of-range -> 259.
    let (parent, _) = reg_create_key(&mut w, HKEY_LOCAL_MACHINE, "Software\\Nex");
    w.memory.write_u32(OUT32, 256).unwrap();
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegEnumKeyExA",
            &[parent, 0, BUFFER, OUT32, 0, 0, 0, OUT64],
        )
        .unwrap();
    assert_eq!(rc, 0);
    assert_eq!(get_str(&w, BUFFER), "Game");
    w.memory.write_u32(OUT32, 256).unwrap();
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegEnumKeyExA",
            &[parent, 5, BUFFER, OUT32, 0, 0, 0, OUT64],
        )
        .unwrap();
    assert_eq!(rc, ERROR_NO_MORE_ITEMS as u64);

    // Delete value, then key leaf-first; deleting a non-leaf fails.
    put_str(&mut w, NAME, "Title");
    assert_eq!(
        w.dispatch("advapi32.dll", "RegDeleteValueA", &[h, NAME])
            .unwrap(),
        0
    );
    put_str(&mut w, NAME, "software\\nex");
    let rc = w
        .dispatch("advapi32.dll", "RegDeleteKeyA", &[HKEY_LOCAL_MACHINE, NAME])
        .unwrap();
    assert_eq!(rc, ERROR_ACCESS_DENIED as u64, "non-empty key delete");
    assert_eq!(w.dispatch("advapi32.dll", "RegCloseKey", &[h]).unwrap(), 0);
    assert_eq!(
        w.dispatch("advapi32.dll", "RegCloseKey", &[parent])
            .unwrap(),
        0
    );
    put_str(&mut w, NAME, "Software\\Nex\\Game");
    assert_eq!(
        w.dispatch("advapi32.dll", "RegDeleteKeyA", &[HKEY_LOCAL_MACHINE, NAME])
            .unwrap(),
        0
    );

    // Invalid handles and bogus hive handles.
    assert_eq!(
        w.dispatch("advapi32.dll", "RegCloseKey", &[h]).unwrap(),
        ERROR_INVALID_HANDLE as u64
    );
    put_str(&mut w, NAME, "Software");
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegOpenKeyExA",
            &[
                0x8000_0099u64,
                NAME,
                0,
                KEY_ALL_ACCESS as u64,
                RESULT_HANDLE,
            ],
        )
        .unwrap();
    assert_eq!(rc, ERROR_INVALID_HANDLE as u64);
}

#[test]
fn registry_escape_paths_are_rejected() {
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x10000).unwrap();
    w.memory
        .commit(SCRATCH, 0x10000, Protect::ReadWrite)
        .unwrap();
    for bad in [
        "..\\Software\\Evil",
        "Software\\..\\..\\Evil",
        "C:\\Software\\Evil",
        "\\\\server\\share\\Evil",
    ] {
        put_str(&mut w, NAME, bad);
        let rc = w
            .dispatch(
                "advapi32.dll",
                "RegCreateKeyExA",
                &[
                    HKEY_LOCAL_MACHINE,
                    NAME,
                    0,
                    0,
                    0,
                    KEY_ALL_ACCESS as u64,
                    0,
                    RESULT_HANDLE,
                    OUT32,
                ],
            )
            .unwrap();
        assert_eq!(rc, ERROR_INVALID_PARAMETER as u64, "{bad}");
    }
    // Nothing was created outside the intended hive tree.
    assert!(!w.registry.key_exists("HKLM\\Evil"));
    assert!(w.registry.key_paths().iter().all(|p| !p.contains("Evil")));
}

#[test]
fn registry_open_access_masks_and_persistence_file() {
    let tmp = TempBase::new("regpersist");
    let file = tmp.join("store.reg");
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x10000).unwrap();
    w.memory
        .commit(SCRATCH, 0x10000, Protect::ReadWrite)
        .unwrap();
    w.set_registry_backing_file(&file).unwrap();

    let (h, _) = reg_create_key(&mut w, HKEY_CURRENT_USER, "Environment\\Nex");
    assert_eq!(reg_set(&mut w, h, "Path", REG_SZ, b"C:\\games\0"), 0);
    assert_eq!(
        reg_set(&mut w, h, "Level", REG_DWORD, &3u32.to_le_bytes()),
        0
    );
    assert_eq!(w.dispatch("advapi32.dll", "RegCloseKey", &[h]).unwrap(), 0);
    // Auto-saved on mutation.
    assert!(file.exists());

    // A read-only open cannot set values.
    put_str(&mut w, NAME, "Environment\\Nex");
    let rc = w
        .dispatch(
            "advapi32.dll",
            "RegOpenKeyExA",
            &[HKEY_CURRENT_USER, NAME, 0, KEY_READ as u64, RESULT_HANDLE],
        )
        .unwrap();
    assert_eq!(rc, 0);
    let hro = w.memory.read_u64(RESULT_HANDLE).unwrap();
    assert_eq!(
        reg_set(&mut w, hro, "Path", REG_SZ, b"evil\0"),
        ERROR_ACCESS_DENIED as u64
    );
    let (ty, data) = reg_query(&mut w, hro, "Path");
    assert_eq!(ty, REG_SZ);
    assert_eq!(data.as_slice(), b"C:\\games\0");

    // Deterministic persistence: a fresh store over the same file sees
    // the same values, and re-serializes byte-identically.
    let mut w2 = Win32::new();
    w2.memory.reserve(SCRATCH, 0x10000).unwrap();
    w2.memory
        .commit(SCRATCH, 0x10000, Protect::ReadWrite)
        .unwrap();
    let mut store = nexarch_windows::RegistryStore::load_from(&file).unwrap();
    assert_eq!(
        store
            .get_value("HKCU\\Environment\\Nex", "path")
            .unwrap()
            .as_sz()
            .unwrap(),
        "C:\\games"
    );
    assert_eq!(
        store
            .get_value("HKCU\\Environment\\Nex", "Level")
            .unwrap()
            .as_dword(),
        Some(3)
    );
    let file2 = tmp.join("store2.reg");
    store.save_to(&file2).unwrap();
    assert_eq!(fs::read(&file).unwrap(), fs::read(&file2).unwrap());
}
