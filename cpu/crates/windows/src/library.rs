//! Library/module-loading helpers — the `library` API family.
//!
//! The dispatch implementations (`LoadLibrary*`, `FreeLibrary`,
//! `GetModuleHandle*`, `GetModuleFileName*`, `GetProcAddress`) live in
//! `api.rs` next to the other families; the pure, guest-independent pieces
//! shared by them live here so they are unit-testable without a `Win32`:
//!
//! * guest-visible module paths (`C:\Windows\System32\kernel32.dll` for
//!   system DLLs, the registered name otherwise),
//! * ordinal decoding for `GetProcAddress`,
//! * the DLL search-directory state behind `SetDllDirectory`,
//!   `AddDllDirectory` and `SetDefaultDllDirectories`, and the
//!   `LOAD_LIBRARY_SEARCH_*` flags of `LoadLibraryEx`.

/// `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR`: search the directory of the DLL
/// being loaded (for its dependencies).
pub const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
/// `LOAD_LIBRARY_SEARCH_APPLICATION_DIR`: search the application directory.
pub const LOAD_LIBRARY_SEARCH_APPLICATION_DIR: u32 = 0x0000_0200;
/// `LOAD_LIBRARY_SEARCH_USER_DIRS`: search directories added with
/// `AddDllDirectory` (and the `SetDllDirectory` directory).
pub const LOAD_LIBRARY_SEARCH_USER_DIRS: u32 = 0x0000_0400;
/// `LOAD_LIBRARY_SEARCH_SYSTEM32`: search the emulated system directory.
pub const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
/// `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`: application, user and system dirs.
pub const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;
/// `LOAD_WITH_ALTERED_SEARCH_PATH`: start the search in the directory of
/// the given module path (legacy equivalent of `DLL_LOAD_DIR`).
pub const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;

/// Every `LOAD_LIBRARY_SEARCH_*` selector bit.
pub const LOAD_LIBRARY_SEARCH_MASK: u32 = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
    | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
    | LOAD_LIBRARY_SEARCH_USER_DIRS
    | LOAD_LIBRARY_SEARCH_SYSTEM32
    | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;

/// Expand [`LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`] into the three directories
/// it stands for and drop unrelated flag bits.
#[must_use]
pub fn effective_search_flags(flags: u32) -> u32 {
    let mut out = flags
        & (LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
            | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
            | LOAD_LIBRARY_SEARCH_USER_DIRS
            | LOAD_LIBRARY_SEARCH_SYSTEM32);
    if flags & LOAD_LIBRARY_SEARCH_DEFAULT_DIRS != 0 {
        out |= LOAD_LIBRARY_SEARCH_APPLICATION_DIR
            | LOAD_LIBRARY_SEARCH_USER_DIRS
            | LOAD_LIBRARY_SEARCH_SYSTEM32;
    }
    out
}

/// True when `flags` selects the restricted `LOAD_LIBRARY_SEARCH_*` mode
/// (the current directory and `PATH` are then never searched).
#[must_use]
pub fn is_restricted_search(flags: u32) -> bool {
    flags & LOAD_LIBRARY_SEARCH_MASK != 0
}

/// `DLL_DIRECTORY_COOKIE` values returned by `AddDllDirectory` are opaque
/// pointer-sized tokens; the emulator hands out small nonzero ids.
pub const DLL_DIRECTORY_COOKIE_TAG: u64 = 0xD11;

/// Process-wide DLL search configuration (`SetDllDirectory`,
/// `AddDllDirectory`, `SetDefaultDllDirectories`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DllSearchState {
    /// Directory set by `SetDllDirectoryA/W`.  `None` when never called
    /// (standard search order); `Some("")` when the current directory was
    /// removed from the search path.
    dll_directory: Option<String>,
    /// Directories added by `AddDllDirectory`, in insertion order, with
    /// the cookie that identifies each one.
    user_directories: Vec<(u64, String)>,
    /// Next `AddDllDirectory` cookie.
    next_cookie: u64,
    /// Flags passed to `SetDefaultDllDirectories` (0 = not called).
    default_directories: u32,
}

impl DllSearchState {
    /// Create an empty search configuration (standard Windows order).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `SetDllDirectory`: `None` restores the default order, `Some("")`
    /// removes the current directory, `Some(path)` replaces it.
    pub fn set_dll_directory(&mut self, directory: Option<&str>) {
        self.dll_directory = directory.map(str::to_owned);
    }

    /// Directory configured by `SetDllDirectory`, if any.
    #[must_use]
    pub fn dll_directory(&self) -> Option<&str> {
        self.dll_directory.as_deref()
    }

    /// `AddDllDirectory`: register a user directory and return its
    /// nonzero cookie (0 for an empty path).
    pub fn add_directory(&mut self, directory: &str) -> u64 {
        if directory.trim().is_empty() {
            return 0;
        }
        self.next_cookie = self.next_cookie.saturating_add(1);
        let cookie = (DLL_DIRECTORY_COOKIE_TAG << 16) | self.next_cookie;
        self.user_directories.push((cookie, directory.to_owned()));
        cookie
    }

    /// `RemoveDllDirectory`: drop the directory registered under `cookie`.
    pub fn remove_directory(&mut self, cookie: u64) -> bool {
        let before = self.user_directories.len();
        self.user_directories.retain(|(id, _)| *id != cookie);
        self.user_directories.len() != before
    }

    /// Directories registered by `AddDllDirectory`, in insertion order.
    pub fn user_directories(&self) -> impl Iterator<Item = &str> {
        self.user_directories.iter().map(|(_, dir)| dir.as_str())
    }

    /// `SetDefaultDllDirectories`: replace the standard order with the
    /// given `LOAD_LIBRARY_SEARCH_*` set.  Invalid flags are rejected.
    pub fn set_default_directories(&mut self, flags: u32) -> bool {
        // `DLL_LOAD_DIR` is a per-call LoadLibraryEx flag, not a valid
        // process default (SetDefaultDllDirectories documentation).
        const VALID: u32 = LOAD_LIBRARY_SEARCH_APPLICATION_DIR
            | LOAD_LIBRARY_SEARCH_USER_DIRS
            | LOAD_LIBRARY_SEARCH_SYSTEM32
            | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
        if flags == 0 || flags & !VALID != 0 {
            return false;
        }
        self.default_directories = flags;
        true
    }

    /// Flags configured by `SetDefaultDllDirectories` (0 = not called).
    #[must_use]
    pub fn default_directories(&self) -> u32 {
        self.default_directories
    }
}

/// Guest-visible path for a registered module (`GetModuleFileName*`).
#[must_use]
pub fn module_guest_path(name: &str) -> String {
    let key = name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_lowercase();
    let key = key.strip_suffix(".dll").unwrap_or(&key);
    match key {
        "kernel32" | "kernelbase" | "ntdll" | "user32" | "advapi32" => {
            format!("C:\\Windows\\System32\\{key}.dll")
        }
        _ => name.to_owned(),
    }
}

/// Decode an ordinal `GetProcAddress` name argument
/// (`MAKEINTRESOURCEA(ordinal)`): a small integer where a pointer would
/// be.  Returns `Some(ordinal)` (1-based table index) when `name_ptr` is
/// an ordinal encoding, `None` for a real name pointer (including NULL).
#[must_use]
pub const fn ordinal_from_name_ptr(name_ptr: u64) -> Option<u32> {
    if name_ptr == 0 || name_ptr > 0xFFFF {
        None
    } else {
        Some(name_ptr as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_module_paths() {
        assert_eq!(
            module_guest_path("kernel32.dll"),
            "C:\\Windows\\System32\\kernel32.dll"
        );
        assert_eq!(
            module_guest_path("KERNELBASE"),
            "C:\\Windows\\System32\\kernelbase.dll"
        );
        assert_eq!(module_guest_path("MyGame.dll"), "MyGame.dll");
        assert_eq!(module_guest_path("C:\\x\\Thing.dll"), "C:\\x\\Thing.dll");
    }

    #[test]
    fn ordinal_decoding() {
        assert_eq!(ordinal_from_name_ptr(0), None);
        assert_eq!(ordinal_from_name_ptr(1), Some(1));
        assert_eq!(ordinal_from_name_ptr(0xFFFF), Some(0xFFFF));
        assert_eq!(ordinal_from_name_ptr(0x1_0000), None);
        assert_eq!(ordinal_from_name_ptr(0x10_0000), None);
    }

    #[test]
    fn dll_search_state_tracks_directories_and_flags() {
        let mut state = DllSearchState::new();
        assert_eq!(state.dll_directory(), None);
        assert_eq!(state.default_directories(), 0);
        state.set_dll_directory(Some("C:\\lib\\x64"));
        assert_eq!(state.dll_directory(), Some("C:\\lib\\x64"));
        state.set_dll_directory(Some(""));
        assert_eq!(state.dll_directory(), Some(""));
        state.set_dll_directory(None);
        assert_eq!(state.dll_directory(), None);

        let first = state.add_directory("C:\\a");
        let second = state.add_directory("C:\\b");
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_ne!(first, second);
        assert_eq!(
            state.user_directories().collect::<Vec<_>>(),
            ["C:\\a", "C:\\b"]
        );
        assert!(state.remove_directory(first));
        assert!(!state.remove_directory(first));
        assert_eq!(state.user_directories().collect::<Vec<_>>(), ["C:\\b"]);
        assert_eq!(state.add_directory("  "), 0);

        assert!(!state.set_default_directories(0));
        assert!(!state.set_default_directories(0x8000_0000));
        assert!(state.set_default_directories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR));
        assert_eq!(
            state.default_directories(),
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR
        );
    }

    #[test]
    fn load_library_search_flags_expand() {
        assert!(!is_restricted_search(0));
        assert!(is_restricted_search(LOAD_LIBRARY_SEARCH_USER_DIRS));
        assert_eq!(effective_search_flags(0), 0);
        assert_eq!(
            effective_search_flags(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS),
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR
                | LOAD_LIBRARY_SEARCH_USER_DIRS
                | LOAD_LIBRARY_SEARCH_SYSTEM32
        );
        // DEFAULT_DIRS combines with explicit bits; unrelated bits drop.
        assert_eq!(
            effective_search_flags(
                LOAD_LIBRARY_SEARCH_DEFAULT_DIRS | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | 0x2
            ),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
                | LOAD_LIBRARY_SEARCH_USER_DIRS
                | LOAD_LIBRARY_SEARCH_SYSTEM32
        );
    }
}
