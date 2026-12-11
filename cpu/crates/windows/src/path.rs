//! Windows ↔ host path translation.
//!
//! Windows paths are normalized to backslash form with drive letters
//! uppercased and `.`/`..` resolved.  Host paths use a `/drive_x` mount scheme
//! (plus `//server/share` for UNC).  A replaceable case-folding hook controls
//! how case-insensitive lookups are approximated on a case-sensitive host.

use std::sync::{Mutex, OnceLock};

type CaseFold = fn(char) -> char;

static CASE_FOLD: OnceLock<Mutex<Option<CaseFold>>> = OnceLock::new();

fn case_fold_slot() -> &'static Mutex<Option<CaseFold>> {
    CASE_FOLD.get_or_init(|| Mutex::new(Some(|c: char| c.to_ascii_lowercase())))
}

/// Install (or remove) the case-folding hook used by [`to_host`].
///
/// `None` makes translation case-preserving.  The default folds ASCII to
/// lowercase, which matches the usual case-insensitive guest view.
pub fn set_case_fold_hook(hook: Option<CaseFold>) {
    if let Ok(mut slot) = case_fold_slot().lock() {
        *slot = hook;
    }
}

/// Apply the current case-folding hook to a string.
#[must_use]
pub fn fold_case(text: &str) -> String {
    match case_fold_slot().lock() {
        Ok(slot) => match *slot {
            Some(fold) => text.chars().map(fold).collect(),
            None => text.to_owned(),
        },
        Err(_) => text.to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WindowsPrefix {
    /// `X:\...` (or drive-relative `X:...` before [`resolve_absolute`]).
    Drive(char),
    /// `\\server\share\...`
    Unc(String, String),
    /// `\...` — rooted on the current drive/share, but no drive named.
    Rooted,
    /// Relative path such as `foo\bar` or `..\foo`.
    Relative,
}

/// Backwards-compatible alias within the crate.
type Prefix = WindowsPrefix;

fn split_windows(path: &str) -> (Prefix, Vec<String>) {
    let replaced = path.replace('/', "\\");
    // Extended-length forms: `\\?\UNC\srv\share\...` / `\\.\UNC\...` become
    // plain UNC paths.  Other `\\?\` / `\\.\` prefixes are stripped one
    // level down (plain `\\.\PhysicalDrive0` device paths are detected
    // separately by [`is_device_path`]).
    let head = replaced.get(..8).unwrap_or("");
    let unextended =
        if head.eq_ignore_ascii_case("\\\\?\\UNC\\") || head.eq_ignore_ascii_case("\\\\.\\UNC\\") {
            Some(format!("\\\\{}", &replaced[8..]))
        } else {
            None
        };
    // Keep the owned buffer alive for the remainder of the function.
    let text: &str = match &unextended {
        Some(owned) => owned.as_str(),
        None => replaced
            .strip_prefix("\\\\?\\")
            .or_else(|| replaced.strip_prefix("\\\\.\\"))
            .unwrap_or(&replaced),
    };

    let (prefix, rest): (Prefix, &str) = if let Some(unc) = text.strip_prefix("\\\\") {
        let mut parts = unc.split('\\').filter(|p| !p.is_empty());
        let server = parts.next().unwrap_or("").to_owned();
        let share = parts.next().unwrap_or("").to_owned();
        if share.is_empty() {
            (Prefix::Rooted, unc)
        } else {
            let after_share = server.len().saturating_add(share.len()).saturating_add(1);
            (
                Prefix::Unc(server, share),
                unc.get(after_share..).unwrap_or(""),
            )
        }
    } else {
        let chars: Vec<char> = text.chars().collect();
        if chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == ':' {
            (
                Prefix::Drive(chars[0].to_ascii_uppercase()),
                text.get(2..).unwrap_or(""),
            )
        } else if text.starts_with('\\') {
            (Prefix::Rooted, text.trim_start_matches('\\'))
        } else {
            (Prefix::Relative, text)
        }
    };

    let mut components: Vec<String> = Vec::new();
    for part in rest.split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if let Some(last) = components.last() {
                if last != ".." {
                    components.pop();
                    continue;
                }
            }
            if prefix == Prefix::Relative {
                components.push("..".into());
            }
            // Absolute prefixes clamp at their root: `C:\..\x` == `C:\x`.
        } else {
            components.push(part.to_owned());
        }
    }
    (prefix, components)
}

fn build(prefix: &Prefix, components: &[String]) -> String {
    let joined = components.join("\\");
    match prefix {
        Prefix::Drive(drive) => format!("{}:\\{}", drive, joined),
        Prefix::Unc(server, share) => {
            if joined.is_empty() {
                format!("\\\\{}\\{}", server, share)
            } else {
                format!("\\\\{}\\{}\\{}", server, share, joined)
            }
        }
        Prefix::Rooted => format!("\\{}", joined),
        Prefix::Relative => joined,
    }
}

/// Split a Windows path into its prefix and dot-resolved components.
///
/// `.` components are dropped and `..` pops the previous component.
/// Excess `..` is preserved only for relative paths; absolute prefixes
/// (drive, UNC share, rooted) clamp at their root.
#[must_use]
pub fn split_components(path: &str) -> (WindowsPrefix, Vec<String>) {
    split_windows(path)
}

/// Join a prefix and components back into canonical Windows form.
#[must_use]
pub fn format_windows(prefix: &WindowsPrefix, components: &[String]) -> String {
    build(prefix, components)
}

/// Whether `path` names a DOS device via the `\\.\` namespace (for example
/// `\\.\PhysicalDrive0`), as opposed to a file/directory.  The extended
/// UNC form `\\.\UNC\server\share\...` is *not* a device path.
#[must_use]
pub fn is_device_path(path: &str) -> bool {
    let replaced = path.replace('/', "\\");
    let lower = replaced.to_ascii_lowercase();
    if lower.starts_with("\\\\.\\unc\\") || lower.starts_with("\\\\?\\unc\\") {
        return false;
    }
    if lower.starts_with("\\\\.\\") {
        return true;
    }
    if let Some(rest) = replaced.strip_prefix("\\\\?\\") {
        // `\\?\C:\...` is a plain drive path; anything else in the
        // extended namespace (volumes, devices) is not a regular file.
        let rest_bytes = rest.as_bytes();
        let is_drive =
            rest_bytes.len() >= 2 && rest_bytes[0].is_ascii_alphabetic() && rest_bytes[1] == b':';
        return !is_drive;
    }
    false
}

/// Whether `path` is absolute: drive-absolute (`C:\`), UNC, or rooted (`\`).
#[must_use]
pub fn is_absolute(path: &str) -> bool {
    let (prefix, _) = split_windows(path);
    prefix != WindowsPrefix::Relative
}

/// Drive letter of a drive path (`C:foo` and `C:\foo` both yield `C`).
#[must_use]
pub fn drive_letter(path: &str) -> Option<char> {
    match split_windows(path).0 {
        WindowsPrefix::Drive(d) => Some(d),
        _ => None,
    }
}

/// Errors a sandboxed path resolution can return, in Win32 terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxError {
    /// Outside every allowed root, a device path, or a reserved name (`5`).
    AccessDenied,
    /// A component contains characters Windows forbids in names (`123`).
    InvalidName,
}

impl SandboxError {
    /// Win32 error code for this failure.
    #[must_use]
    pub const fn win32_code(self) -> u32 {
        match self {
            Self::AccessDenied => crate::error_codes::ERROR_ACCESS_DENIED,
            Self::InvalidName => crate::error_codes::ERROR_INVALID_NAME,
        }
    }
}

const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate canonical (dot-resolved) components for use as file names.
///
/// Rejects characters Windows forbids (`< > : " | ? *` and controls),
/// trailing dots/spaces, embedded `.`/`..` remnants, and reserved device
/// names such as `NUL` or `COM1` (with or without an extension).
pub fn validate_components(
    prefix: &WindowsPrefix,
    components: &[String],
) -> Result<(), SandboxError> {
    let mut names: Vec<&str> = Vec::with_capacity(components.len() + 2);
    if let WindowsPrefix::Unc(server, share) = prefix {
        names.push(server.as_str());
        names.push(share.as_str());
    }
    names.extend(components.iter().map(String::as_str));
    for name in names {
        if name.is_empty() {
            return Err(SandboxError::InvalidName);
        }
        if name == "." || name == ".." {
            return Err(SandboxError::InvalidName);
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Err(SandboxError::InvalidName);
        }
        if name
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err(SandboxError::InvalidName);
        }
        let stem = name.split('.').next().unwrap_or(name);
        if RESERVED_NAMES.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
            return Err(SandboxError::AccessDenied);
        }
    }
    Ok(())
}

/// Resolve `path` against `current_dir` into a canonical absolute form.
///
/// Rules (mirroring Windows):
/// - drive-absolute and UNC paths stand alone (`..` clamps at the root);
/// - rooted paths (`\foo`) inherit the current drive or UNC share;
/// - drive-relative paths (`C:foo`) resolve against the current directory
///   when it is on the same drive, otherwise against that drive's root;
/// - relative paths join onto `current_dir`;
/// - `\\?\C:\...` extended prefixes are unwrapped.
#[must_use]
pub fn resolve_absolute(path: &str, current_dir: &str) -> String {
    let slashed = path.replace('/', "\\");
    if slashed.is_empty() {
        return normalize(current_dir);
    }
    // Drive-relative form: `C:foo` / bare `C:` (colon not followed by `\`).
    let bytes = slashed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = slashed.get(2..).unwrap_or("");
        if !rest.starts_with('\\') {
            let same_drive =
                drive_letter(current_dir).is_some_and(|d| d.to_ascii_uppercase() == drive);
            let base = if same_drive {
                normalize(current_dir)
            } else {
                format!("{drive}:\\")
            };
            if rest.is_empty() {
                return base;
            }
            return normalize(&format!("{base}\\{rest}"));
        }
    }
    let (prefix, components) = split_windows(&slashed);
    match prefix {
        WindowsPrefix::Drive(_) | WindowsPrefix::Unc(_, _) => build(&prefix, &components),
        WindowsPrefix::Rooted => {
            let (cur_prefix, _) = split_windows(current_dir);
            match &cur_prefix {
                WindowsPrefix::Drive(_) | WindowsPrefix::Unc(_, _) => {
                    build(&cur_prefix, &components)
                }
                _ => build(&WindowsPrefix::Rooted, &components),
            }
        }
        WindowsPrefix::Relative => {
            if components.is_empty() {
                return normalize(current_dir);
            }
            // Join textually and re-normalize so `..` pops components of
            // `current_dir` (and clamps at an absolute root).
            let joined = format!("{}\\{}", current_dir.trim_end_matches(['\\', '/']), slashed);
            normalize(&joined)
        }
    }
}

/// Resolve separators, dot components and drive-case in a Windows path.
#[must_use]
pub fn normalize(path: &str) -> String {
    let (prefix, components) = split_windows(path);
    build(&prefix, &components)
}

/// Translate a Windows path into the host mount layout.
#[must_use]
pub fn to_host(path: &str) -> String {
    let (prefix, components) = split_windows(path);
    let folded: Vec<String> = components.iter().map(|c| fold_case(c)).collect();
    let joined = folded.join("/");
    match prefix {
        Prefix::Drive(drive) => format!("/drive_{}/{}", drive.to_ascii_lowercase(), joined),
        Prefix::Unc(server, share) => {
            format!("//{}/{}/{}", fold_case(&server), fold_case(&share), joined)
        }
        Prefix::Rooted => format!("/{}", joined),
        Prefix::Relative => joined,
    }
}

/// Translate a host path into Windows form.
#[must_use]
pub fn to_windows(path: &str) -> String {
    let slashed = path.replace('\\', "/");
    if let Some(rest) = slashed.strip_prefix("/drive_") {
        let (drive, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if drive.chars().count() == 1
            && drive
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            let upper = drive.to_ascii_uppercase();
            return normalize(&format!("{}:\\{}", upper, tail));
        }
    }
    if let Some(rest) = slashed.strip_prefix("/mnt/") {
        let (drive, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if drive.chars().count() == 1
            && drive
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            let upper = drive.to_ascii_uppercase();
            return normalize(&format!("{}:\\{}", upper, tail));
        }
    }
    if slashed.starts_with("//") {
        return normalize(&slashed.replace('/', "\\"));
    }
    if slashed.starts_with('/') {
        // Generic host root maps to Z:, documented as the fallback mount.
        return normalize(&format!("Z:{}", slashed.replace('/', "\\")));
    }
    normalize(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_absolute_handles_drive_unc_rooted_and_relative() {
        let cur = "C:\\games\\sub";
        assert_eq!(
            resolve_absolute("..\\other\\x.txt", cur),
            "C:\\games\\other\\x.txt"
        );
        assert_eq!(resolve_absolute(".\\x", cur), "C:\\games\\sub\\x");
        assert_eq!(resolve_absolute("", cur), cur);
        assert_eq!(resolve_absolute("\\rooted\\y", cur), "C:\\rooted\\y");
        assert_eq!(resolve_absolute("D:\\abs", cur), "D:\\abs");
        // `..` clamps at the drive root rather than escaping it.
        assert_eq!(resolve_absolute("C:\\a\\..\\..\\..\\x", cur), "C:\\x");
        assert_eq!(resolve_absolute("..\\..\\..\\x", "C:\\a"), "C:\\x");
        // Drive-relative forms.
        assert_eq!(resolve_absolute("C:rel\\f", cur), "C:\\games\\sub\\rel\\f");
        assert_eq!(resolve_absolute("D:rel\\f", cur), "D:\\rel\\f");
        assert_eq!(resolve_absolute("c:", cur), cur);
        assert_eq!(resolve_absolute("d:", cur), "D:\\");
        // UNC: `..` clamps at the share root.
        assert_eq!(
            resolve_absolute("\\\\srv\\share\\a\\..\\..\\x", cur),
            "\\\\srv\\share\\x"
        );
        assert_eq!(
            resolve_absolute("\\\\?\\UNC\\srv\\share\\x", cur),
            "\\\\srv\\share\\x"
        );
        assert_eq!(
            resolve_absolute("\\\\.\\UNC\\srv\\share\\x", cur),
            "\\\\srv\\share\\x"
        );
        // Rooted inherits a UNC current directory.
        assert_eq!(
            resolve_absolute("\\x", "\\\\srv\\share\\dir"),
            "\\\\srv\\share\\x"
        );
        // Extended-length drive prefix.
        assert_eq!(resolve_absolute("\\\\?\\C:\\a\\..\\b", cur), "C:\\b");
    }

    #[test]
    fn device_and_validation_rules() {
        assert!(is_device_path("\\\\.\\PhysicalDrive0"));
        assert!(is_device_path("\\\\?\\1109\\PhysicalDrive0"));
        assert!(!is_device_path("\\\\.\\UNC\\srv\\share\\x"));
        assert!(!is_device_path("C:\\dir\\file"));
        assert!(
            validate_components(&WindowsPrefix::Drive('C'), &["ok".into(), "a b.txt".into()])
                .is_ok()
        );
        // Reserved device names are denied even with an extension.
        assert_eq!(
            validate_components(&WindowsPrefix::Drive('C'), &["NUL.txt".into()]),
            Err(SandboxError::AccessDenied)
        );
        assert_eq!(
            validate_components(&WindowsPrefix::Drive('C'), &["con".into()]),
            Err(SandboxError::AccessDenied)
        );
        for bad in ["a:b", "a*b", "a?b", "a\"b", "trailing ", "trailing."] {
            assert_eq!(
                validate_components(&WindowsPrefix::Drive('C'), &[bad.into()]),
                Err(SandboxError::InvalidName),
                "{bad}"
            );
        }
        assert!(is_absolute("C:\\x"));
        assert!(is_absolute("\\\\srv\\share\\x"));
        assert!(!is_absolute("rel\\x"));
        assert_eq!(drive_letter("c:rel"), Some('C'));
    }

    #[test]
    fn normalization_resolves_dots_and_separators() {
        assert_eq!(normalize("C:/foo/./bar/../baz\\qux"), "C:\\foo\\baz\\qux");
        assert_eq!(normalize("c:\\Foo\\Bar"), "C:\\Foo\\Bar");
        assert_eq!(normalize("\\\\?\\C:\\dir\\file.txt"), "C:\\dir\\file.txt");
        assert_eq!(normalize("\\\\.\\PhysicalDrive0"), "PhysicalDrive0");
        assert_eq!(normalize("a\\..\\b"), "b");
        assert_eq!(normalize("..\\a"), "..\\a");
    }

    #[test]
    fn unc_paths_are_preserved() {
        assert_eq!(
            normalize("\\\\Server\\Share\\dir\\..\\file"),
            "\\\\Server\\Share\\file"
        );
        assert_eq!(normalize("//server/share/./x"), "\\\\server\\share\\x");
    }

    #[test]
    fn host_conversion_and_case_hook() {
        set_case_fold_hook(Some(|c: char| c.to_ascii_lowercase()));
        assert_eq!(to_host("C:\\Games\\Foo.EXE"), "/drive_c/games/foo.exe");
        assert_eq!(to_host("d:/dir/../x"), "/drive_d/x");
        assert_eq!(to_host("\\\\Server\\Share\\File"), "//server/share/file");
        assert_eq!(to_host("\\Windows\\System32"), "/windows/system32");
        set_case_fold_hook(None);
        assert_eq!(to_host("C:\\Games\\Foo.EXE"), "/drive_c/Games/Foo.EXE");
        set_case_fold_hook(None);
    }

    #[test]
    fn windows_conversion_and_round_trip() {
        // This test is case-preserving; another test may have changed the
        // process-wide hook because Rust runs tests in parallel.
        set_case_fold_hook(None);
        assert_eq!(to_windows("/drive_c/games/foo.exe"), "C:\\games\\foo.exe");
        assert_eq!(to_windows("/mnt/d/x/../y"), "D:\\y");
        assert_eq!(to_windows("//server/share/x"), "\\\\server\\share\\x");
        assert_eq!(to_windows("/tmp/x"), "Z:\\tmp\\x");
        assert_eq!(to_windows("foo\\bar"), "foo\\bar");
        let original = "C:\\Program Files\\Game\\game.exe";
        assert_eq!(to_windows(&to_host(original)), original);
        set_case_fold_hook(Some(|c: char| c.to_ascii_lowercase()));
    }
}
