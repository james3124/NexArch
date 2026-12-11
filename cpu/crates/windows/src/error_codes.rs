//! Win32 numeric constants used by the compatibility layer.
//!
//! Values mirror the Win32 SDK.  They are kept here (rather than scattered
//! across the modules that use them) so that guest-visible results are stable.

/// `ERROR_SUCCESS` (`0`).
pub const ERROR_SUCCESS: u32 = 0;
/// `ERROR_INVALID_FUNCTION` (`1`).
pub const ERROR_INVALID_FUNCTION: u32 = 1;
/// `ERROR_FILE_NOT_FOUND` (`2`).
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
/// `ERROR_PATH_NOT_FOUND` (`3`).
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
/// `ERROR_ACCESS_DENIED` (`5`).
pub const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_INVALID_HANDLE` (`6`).
pub const ERROR_INVALID_HANDLE: u32 = 6;
/// `ERROR_NOT_ENOUGH_MEMORY` (`8`).
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
/// `ERROR_SHARING_VIOLATION` (`32`).
pub const ERROR_SHARING_VIOLATION: u32 = 32;
/// `ERROR_HANDLE_EOF` (`38`).
pub const ERROR_HANDLE_EOF: u32 = 38;
/// `ERROR_FILE_EXISTS` (`80`).
pub const ERROR_FILE_EXISTS: u32 = 80;
/// `ERROR_INVALID_PARAMETER` (`87`).
pub const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_DISK_FULL` (`112`).
pub const ERROR_DISK_FULL: u32 = 112;
/// `ERROR_INSUFFICIENT_BUFFER` (`122`).
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// `ERROR_INVALID_NAME` (`123`).
pub const ERROR_INVALID_NAME: u32 = 123;
/// `ERROR_MOD_NOT_FOUND` (`126`).
pub const ERROR_MOD_NOT_FOUND: u32 = 126;
/// `ERROR_PROC_NOT_FOUND` (`127`).
pub const ERROR_PROC_NOT_FOUND: u32 = 127;
/// `ERROR_NEGATIVE_SEEK` (`131`).
pub const ERROR_NEGATIVE_SEEK: u32 = 131;
/// `ERROR_DIR_NOT_EMPTY` (`145`).
pub const ERROR_DIR_NOT_EMPTY: u32 = 145;
/// `ERROR_ALREADY_EXISTS` (`183`).
pub const ERROR_ALREADY_EXISTS: u32 = 183;
/// `ERROR_ENVVAR_NOT_FOUND` (`203`).
pub const ERROR_ENVVAR_NOT_FOUND: u32 = 203;
/// `ERROR_MORE_DATA` (`234`).
pub const ERROR_MORE_DATA: u32 = 234;
/// `ERROR_NO_MORE_ITEMS` (`259`).
pub const ERROR_NO_MORE_ITEMS: u32 = 259;
/// `ERROR_DIRECTORY` (`267`).
pub const ERROR_DIRECTORY: u32 = 267;
/// `ERROR_TIMEOUT` (`1460`).
pub const ERROR_TIMEOUT: u32 = 1460;

/// `INVALID_HANDLE_VALUE` (`-1` as a pointer-sized handle).
pub const INVALID_HANDLE_VALUE: u64 = u64::MAX;
/// `INVALID_FILE_SIZE` (`0xFFFFFFFF`).
pub const INVALID_FILE_SIZE: u32 = u32::MAX;
/// `INVALID_FILE_ATTRIBUTES` (`0xFFFFFFFF`).
pub const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
/// `INVALID_SET_FILE_POINTER` (`0xFFFFFFFF`).
pub const INVALID_SET_FILE_POINTER: u32 = u32::MAX;

/// File attribute: read-only.
pub const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// File attribute: hidden.
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
/// File attribute: system.
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
/// File attribute: directory.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// File attribute: archive.
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
/// File attribute: normal (only when no other attribute bits are set).
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
/// File attribute: temporary.
pub const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0000_0100;

/// `GENERIC_READ` desired-access mask.
pub const GENERIC_READ: u32 = 0x8000_0000;
/// `GENERIC_WRITE` desired-access mask.
pub const GENERIC_WRITE: u32 = 0x4000_0000;
/// `GENERIC_EXECUTE` desired-access mask.
pub const GENERIC_EXECUTE: u32 = 0x2000_0000;
/// `GENERIC_ALL` desired-access mask.
pub const GENERIC_ALL: u32 = 0x1000_0000;
/// `FILE_READ_DATA` specific access.
pub const FILE_READ_DATA: u32 = 0x0000_0001;
/// `FILE_WRITE_DATA` specific access.
pub const FILE_WRITE_DATA: u32 = 0x0000_0002;
/// `FILE_APPEND_DATA` specific access.
pub const FILE_APPEND_DATA: u32 = 0x0000_0004;
/// `FILE_READ_ATTRIBUTES` specific access.
pub const FILE_READ_ATTRIBUTES_ACCESS: u32 = 0x0000_0080;
/// `DELETE` specific access.
pub const FILE_DELETE_ACCESS: u32 = 0x0001_0000;

/// `FILE_SHARE_READ`.
pub const FILE_SHARE_READ: u32 = 0x0000_0001;
/// `FILE_SHARE_WRITE`.
pub const FILE_SHARE_WRITE: u32 = 0x0000_0002;
/// `FILE_SHARE_DELETE`.
pub const FILE_SHARE_DELETE: u32 = 0x0000_0004;

/// `CREATE_NEW` disposition.
pub const CREATE_NEW: u32 = 1;
/// `CREATE_ALWAYS` disposition.
pub const CREATE_ALWAYS: u32 = 2;
/// `OPEN_EXISTING` disposition.
pub const OPEN_EXISTING: u32 = 3;
/// `OPEN_ALWAYS` disposition.
pub const OPEN_ALWAYS: u32 = 4;
/// `TRUNCATE_EXISTING` disposition.
pub const TRUNCATE_EXISTING: u32 = 5;

/// `FILE_BEGIN` seek origin.
pub const FILE_BEGIN: u32 = 0;
/// `FILE_CURRENT` seek origin.
pub const FILE_CURRENT: u32 = 1;
/// `FILE_END` seek origin.
pub const FILE_END: u32 = 2;

/// `FILE_FLAG_BACKUP_SEMANTICS`: allow opening a directory handle.
pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
/// `FILE_FLAG_DELETE_ON_CLOSE`.
pub const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

/// `FILE_TYPE_UNKNOWN`.
pub const FILE_TYPE_UNKNOWN: u32 = 0;
/// `FILE_TYPE_DISK`.
pub const FILE_TYPE_DISK: u32 = 1;
/// `FILE_TYPE_CHAR`.
pub const FILE_TYPE_CHAR: u32 = 2;
/// `FILE_TYPE_PIPE`.
pub const FILE_TYPE_PIPE: u32 = 3;
/// `FILE_TYPE_REMOTE`.
pub const FILE_TYPE_REMOTE: u32 = 0x8000;

/// Predefined registry root: `HKEY_CLASSES_ROOT`.
pub const HKEY_CLASSES_ROOT: u64 = 0x8000_0000;
/// Predefined registry root: `HKEY_CURRENT_USER`.
pub const HKEY_CURRENT_USER: u64 = 0x8000_0001;
/// Predefined registry root: `HKEY_LOCAL_MACHINE`.
pub const HKEY_LOCAL_MACHINE: u64 = 0x8000_0002;
/// Predefined registry root: `HKEY_USERS`.
pub const HKEY_USERS: u64 = 0x8000_0003;
/// Predefined registry root: `HKEY_CURRENT_CONFIG`.
pub const HKEY_CURRENT_CONFIG: u64 = 0x8000_0005;

/// Standard registry access: query values.
pub const KEY_QUERY_VALUE: u32 = 0x0000_0001;
/// Standard registry access: set values.
pub const KEY_SET_VALUE: u32 = 0x0000_0002;
/// Standard registry access: create subkeys.
pub const KEY_CREATE_SUB_KEY: u32 = 0x0000_0004;
/// Standard registry access: enumerate subkeys.
pub const KEY_ENUMERATE_SUB_KEYS: u32 = 0x0000_0008;
/// Standard registry access: notify changes.
pub const KEY_NOTIFY: u32 = 0x0000_0010;
/// Standard registry access: create link.
pub const KEY_CREATE_LINK: u32 = 0x0000_0020;
/// Standard registry access: delete a key.
pub const KEY_DELETE: u32 = 0x0001_0000;
/// Combined read access (`KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS | KEY_NOTIFY`).
pub const KEY_READ: u32 = 0x0002_0019;
/// Combined write access (`KEY_SET_VALUE | KEY_CREATE_SUB_KEY`).
pub const KEY_WRITE: u32 = 0x0002_0006;
/// Combined execute/read access.
pub const KEY_EXECUTE: u32 = 0x0002_0019;
/// All standard registry access bits modelled by this layer.
pub const KEY_ALL_ACCESS: u32 = 0x000f_003f;

/// `REG_CREATED_NEW_KEY` disposition for `RegCreateKeyEx`.
pub const REG_CREATED_NEW_KEY: u32 = 1;
/// `REG_OPENED_EXISTING_KEY` disposition for `RegCreateKeyEx`.
pub const REG_OPENED_EXISTING_KEY: u32 = 2;

/// `REG_NONE` value type.
pub const REG_NONE: u32 = 0;
/// `REG_SZ` value type.
pub const REG_SZ: u32 = 1;
/// `REG_EXPAND_SZ` value type.
pub const REG_EXPAND_SZ: u32 = 2;
/// `REG_BINARY` value type.
pub const REG_BINARY: u32 = 3;
/// `REG_DWORD` value type.
pub const REG_DWORD: u32 = 4;
/// `REG_DWORD_BIG_ENDIAN` value type.
pub const REG_DWORD_BIG_ENDIAN: u32 = 5;
/// `REG_MULTI_SZ` value type.
pub const REG_MULTI_SZ: u32 = 7;
/// `REG_QWORD` value type.
pub const REG_QWORD: u32 = 11;
/// `ERROR_NOT_SUPPORTED` (`50`): known API, unsupported by this runtime.
pub const ERROR_NOT_SUPPORTED: u32 = 50;
/// `ERROR_BAD_PATHNAME` is folded into [`ERROR_DIRECTORY`] for cwd APIs;
/// `ERROR_FILE_NOT_FOUND` covers missing executables.
pub const ERROR_BAD_PATHNAME: u32 = 161;
/// `ERROR_NO_MORE_FILES` (`18`).
pub const ERROR_NO_MORE_FILES: u32 = 18;
/// `ERROR_BUSY` (`170`): process still active where a final code was required.
pub const ERROR_BUSY: u32 = 170;

/// Pseudo-handle returned by `GetCurrentProcess` (documented Win32 value).
pub const PSEUDO_HANDLE_CURRENT_PROCESS: u64 = u64::MAX;
/// Pseudo-handle returned by `GetCurrentThread` (documented Win32 value).
pub const PSEUDO_HANDLE_CURRENT_THREAD: u64 = u64::MAX - 1;

/// Thread priority constants (`SetThreadPriority`).
pub const THREAD_PRIORITY_IDLE: i32 = -15;
/// `THREAD_PRIORITY_LOWEST`.
pub const THREAD_PRIORITY_LOWEST: i32 = -2;
/// `THREAD_PRIORITY_BELOW_NORMAL`.
pub const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
/// `THREAD_PRIORITY_NORMAL`.
pub const THREAD_PRIORITY_NORMAL: i32 = 0;
/// `THREAD_PRIORITY_ABOVE_NORMAL`.
pub const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
/// `THREAD_PRIORITY_HIGHEST`.
pub const THREAD_PRIORITY_HIGHEST: i32 = 2;
/// `THREAD_PRIORITY_TIME_CRITICAL`.
pub const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;

/// `FILETIME` epoch delta: 100-ns intervals between 1601-01-01 and 1970-01-01.
pub const TICKS_BETWEEN_EPOCHS: u64 = 116_444_736_000_000_000;
/// Ticks per second for `QueryPerformanceFrequency` in this runtime.
pub const PERFORMANCE_FREQUENCY: u64 = 10_000_000;

/// `WAIT_OBJECT_0`: the wait was satisfied.
pub const WAIT_OBJECT_0: u32 = 0;
/// `WAIT_ABANDONED`: a mutex was abandoned by its owner.
pub const WAIT_ABANDONED: u32 = 80;
/// `WAIT_TIMEOUT`: the wait was not satisfied in time.
pub const WAIT_TIMEOUT: u32 = 258;
/// `WAIT_FAILED`: invalid handle or internal error.
pub const WAIT_FAILED: u32 = u32::MAX;
/// `INFINITE`: wait forever.  The Windows layer never blocks the host; a
/// blocking wait is reported as a scheduling request (see `scheduling`).
pub const INFINITE: u32 = u32::MAX;

/// `STILL_ACTIVE` (`259`): thread has not terminated.
pub const STILL_ACTIVE: u32 = 259;
/// `CREATE_SUSPENDED` (`0x4`): create a thread with suspend count 1.
pub const CREATE_SUSPENDED: u32 = 0x4;
/// `MAXIMUM_WAIT_OBJECTS` (`64`): max handles for `WaitForMultipleObjects`.
pub const MAXIMUM_WAIT_OBJECTS: u32 = 64;
/// `TLS_OUT_OF_INDEXES` (`0xFFFFFFFF`): `TlsAlloc` failed.
pub const TLS_OUT_OF_INDEXES: u32 = u32::MAX;

/// `MEM_COMMIT`.
pub const MEM_COMMIT: u32 = 0x1000;
/// `MEM_RESERVE`.
pub const MEM_RESERVE: u32 = 0x2000;
/// `MEM_DECOMMIT`.
pub const MEM_DECOMMIT: u32 = 0x4000;
/// `MEM_RELEASE`.
pub const MEM_RELEASE: u32 = 0x8000;
/// `MEM_TOP_DOWN` (accepted, ignored by the deterministic allocator).
pub const MEM_TOP_DOWN: u32 = 0x10_0000;

/// `PAGE_NOACCESS`.
pub const PAGE_NOACCESS: u32 = 0x01;
/// `PAGE_READONLY`.
pub const PAGE_READONLY: u32 = 0x02;
/// `PAGE_READWRITE`.
pub const PAGE_READWRITE: u32 = 0x04;
/// `PAGE_EXECUTE_READ`.
pub const PAGE_EXECUTE_READ: u32 = 0x10;
/// `PAGE_EXECUTE_READWRITE`.
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;
/// `PAGE_GUARD` modifier: or-ed with a base protection on
/// `VirtualAlloc`/`VirtualProtect`.  The first access to a guard page
/// faults and clears the modifier (stack guard pages fault persistently
/// with a stack-overflow error).
pub const PAGE_GUARD: u32 = 0x100;

/// `TRUE` as returned by Win32 boolean functions.
pub const TRUE: u64 = 1;
/// `FALSE` as returned by Win32 boolean functions.
pub const FALSE: u64 = 0;

/// `CP_ACP` — the guest ANSI code page; the emulator treats it as UTF-8.
pub const CP_ACP: u32 = 0;
/// `CP_UTF8`.
pub const CP_UTF8: u32 = 65_001;

/// `IMAGE_FILE_MACHINE_I386`.
pub const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
/// `IMAGE_FILE_MACHINE_AMD64`.
pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
/// `PROCESSOR_ARCHITECTURE_INTEL`.
pub const PROCESSOR_ARCHITECTURE_INTEL: u16 = 0;
/// `PROCESSOR_ARCHITECTURE_AMD64`.
pub const PROCESSOR_ARCHITECTURE_AMD64: u16 = 9;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_constants() {
        assert_eq!(ERROR_INVALID_PARAMETER, 87);
        assert_eq!(WAIT_OBJECT_0, 0);
        assert_eq!(WAIT_ABANDONED, 80);
        assert_eq!(WAIT_TIMEOUT, 258);
        assert_eq!(WAIT_FAILED, u32::MAX);
        assert_eq!(MEM_COMMIT | MEM_RESERVE, 0x3000);
    }
}
