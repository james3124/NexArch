//! `nexarch-profiles` — a small INI-like database of per-game compatibility
//! settings.
//!
//! The database answers one question for the emulator core: given the guest
//! executable being launched, which architecture and graphics API should be
//! presented, which compatibility DLLs should be injected, and which known
//! issues should be reported to the UI?
//!
//! # File format
//!
//! The format is deliberately line oriented so it can be shipped as a string
//! constant, edited by hand, or generated with [`CompatibilityDb::to_text`]:
//!
//! ```text
//! # full-line comments start with '#' or ';'
//! ; inline comments are stripped after '#' or ';'
//! [profile:half-life-2]
//! exe=hl2.exe
//! arch=x86
//! api=d3d9
//! dlls=d3d9.dll,dsound.dll
//! issues=shader-model-2-only
//! performance=good
//! resolution_scale=1.0       ; any other key becomes a free-form setting
//!
//! [profile:celeste]
//! exe=C:\Games\Celeste\Celeste.exe
//! arch=x86-64
//! api=none
//! ```
//!
//! Rules:
//!
//! * Every section must be exactly `[profile:<id>]`; `<id>` may not be empty.
//! * Keys outside a section, lines without `=`, and empty keys are errors.
//! * `arch` accepts `x86` or `x86-64` (plus the aliases `x64`/`amd64`).
//! * `api` accepts `d3d9`, `d3d10`, `d3d11`, `d3d12`, `none`, or any custom
//!   name, which is preserved verbatim.
//! * `dlls` and `issues` are comma-separated lists; empty entries are ignored.
//! * All other keys are stored in [`CompatibilityProfile::settings`].
//! * The last occurrence of a key wins.
//!
//! This crate has no dependency on `nexarch-graphics`: [`ApiName`] is a local
//! name type, so the graphics crate can be developed independently.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::doc_markdown)]

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use nexarch_common::{GuestArch, NexError, Result};

/// A graphics API name from a profile's `api=` line.
///
/// The well-known Direct3D values have dedicated variants; unknown values are
/// kept as [`ApiName::Custom`] so newer titles do not make old databases fail
/// to parse.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ApiName {
    /// Direct3D 9.
    D3d9,
    /// Direct3D 10.
    D3d10,
    /// Direct3D 11.
    D3d11,
    /// Direct3D 12.
    D3d12,
    /// No graphics API is required.
    None,
    /// An unrecognized API name, preserved verbatim.
    Custom(String),
}

impl ApiName {
    /// Parse an `api=` value, case-insensitively for the known names.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "d3d9" | "dx9" => Self::D3d9,
            "d3d10" | "dx10" => Self::D3d10,
            "d3d11" | "dx11" => Self::D3d11,
            "d3d12" | "dx12" => Self::D3d12,
            "none" | "" => Self::None,
            _ => Self::Custom(text.trim().to_owned()),
        }
    }

    /// Canonical text for this name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::D3d9 => "d3d9",
            Self::D3d10 => "d3d10",
            Self::D3d11 => "d3d11",
            Self::D3d12 => "d3d12",
            Self::None => "none",
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl fmt::Display for ApiName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One game's compatibility entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityProfile {
    /// Stable database identifier (the `[profile:<id>]` name).
    pub id: String,
    /// Guest executable name or path; matching uses the file name only.
    pub exe: String,
    /// Guest pointer width to emulate.
    pub arch: GuestArch,
    /// Compatibility DLLs to inject, in load order.
    pub dlls: Vec<String>,
    /// Requested graphics API.
    pub api: ApiName,
    /// Free-form `key=value` settings (resolution scale, renderer flags, ...).
    pub settings: BTreeMap<String, String>,
    /// Known issues attached to this title, for UI reporting.
    pub issues: Vec<String>,
    /// Free-form performance rating (`good`, `poor`, `unknown`, ...).
    pub performance: String,
}

impl CompatibilityProfile {
    /// Create an empty profile with a conservative default (`x86`, no API).
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            exe: String::new(),
            arch: GuestArch::X86,
            dlls: Vec::new(),
            api: ApiName::None,
            settings: BTreeMap::new(),
            issues: Vec::new(),
            performance: String::new(),
        }
    }
}

/// Strip a `#`/`;` comment from a line and trim surrounding whitespace.
fn strip_comment(line: &str) -> &str {
    let end = line
        .char_indices()
        .find_map(|(index, c)| (c == '#' || c == ';').then_some(index))
        .unwrap_or(line.len());
    line[..end].trim()
}

/// Parse an `arch=` value.
fn parse_arch(text: &str, line: usize) -> Result<GuestArch> {
    match text.trim().to_ascii_lowercase().as_str() {
        "x86" | "i386" | "win32" => Ok(GuestArch::X86),
        "x86-64" | "x64" | "amd64" => Ok(GuestArch::X64),
        _ => Err(NexError::Other(format!(
            "profiles: line {line}: unknown arch '{text}'"
        ))),
    }
}

/// Split a comma-separated list, trimming entries and dropping empty ones.
fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Last path component, accepting both Windows and POSIX separators.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// A parsed collection of compatibility profiles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompatibilityDb {
    profiles: Vec<CompatibilityProfile>,
}

impl CompatibilityDb {
    /// Parse profiles from INI-like text.
    pub fn parse(text: &str) -> Result<Self> {
        let mut profiles = Vec::new();
        let mut current: Option<CompatibilityProfile> = None;

        for (index, raw_line) in text.lines().enumerate() {
            let line_number = index + 1;
            let line = strip_comment(raw_line);
            if line.is_empty() {
                continue;
            }

            if line.starts_with('[') {
                if let Some(profile) = current.take() {
                    profiles.push(profile);
                }
                let id = line
                    .strip_prefix("[profile:")
                    .and_then(|rest| rest.strip_suffix(']'))
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        NexError::Other(format!(
                            "profiles: line {line_number}: expected [profile:<id>]"
                        ))
                    })?;
                current = Some(CompatibilityProfile::new(id));
                continue;
            }

            let (key, value) = line.split_once('=').ok_or_else(|| {
                NexError::Other(format!("profiles: line {line_number}: expected key=value"))
            })?;
            let key = key.trim();
            if key.is_empty() {
                return Err(NexError::Other(format!(
                    "profiles: line {line_number}: empty key"
                )));
            }
            let profile = current.as_mut().ok_or_else(|| {
                NexError::Other(format!(
                    "profiles: line {line_number}: key outside of a section"
                ))
            })?;
            let value = value.trim();
            match key.to_ascii_lowercase().as_str() {
                "id" => profile.id = value.to_owned(),
                "exe" => profile.exe = value.to_owned(),
                "arch" => profile.arch = parse_arch(value, line_number)?,
                "api" => profile.api = ApiName::parse(value),
                "dlls" => profile.dlls = split_list(value),
                "issues" => profile.issues = split_list(value),
                "performance" => profile.performance = value.to_owned(),
                _ => {
                    profile.settings.insert(key.to_owned(), value.to_owned());
                }
            }
        }

        if let Some(profile) = current {
            profiles.push(profile);
        }
        Ok(Self { profiles })
    }

    /// Load and parse a profile database from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(NexError::from)?;
        Self::parse(&text)
    }

    /// Write this database in the canonical format understood by [`Self::parse`].
    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.to_text()).map_err(NexError::from)
    }

    /// Find a profile by executable file name, case-insensitively.
    ///
    /// Both the query and the stored value may be full paths; only the last
    /// component is compared, so `C:\\Games\\HL2\\hl2.exe` matches `HL2.EXE`.
    #[must_use]
    pub fn lookup(&self, exe: &str) -> Option<&CompatibilityProfile> {
        let target = file_name(exe);
        if target.is_empty() {
            return None;
        }
        self.profiles
            .iter()
            .find(|profile| file_name(&profile.exe).eq_ignore_ascii_case(target))
    }

    /// Number of profiles in the database.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.profiles.len()
    }

    /// Whether the database is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    /// All parsed profiles, in file order.
    #[must_use]
    pub fn profiles(&self) -> &[CompatibilityProfile] {
        &self.profiles
    }

    /// Render the database as canonical INI-like text.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for profile in &self.profiles {
            text.push_str(&format!("[profile:{}]\n", profile.id));
            text.push_str(&format!("exe={}\n", profile.exe));
            text.push_str(&format!("arch={}\n", profile.arch.name()));
            text.push_str(&format!("api={}\n", profile.api));
            text.push_str(&format!("dlls={}\n", profile.dlls.join(",")));
            text.push_str(&format!("issues={}\n", profile.issues.join(",")));
            text.push_str(&format!("performance={}\n", profile.performance));
            for (key, value) in &profile.settings {
                text.push_str(&format!("{key}={value}\n"));
            }
            text.push('\n');
        }
        text
    }
}

impl fmt::Display for CompatibilityDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_text())
    }
}

/// A bundled starter database used when no user profile file is configured.
pub const DEFAULT_DB: &str = r#"
# NexArch starter compatibility database
; Lines starting with ';' are comments as well.

[profile:half-life-2]
exe=hl2.exe
arch=x86
api=d3d9
dlls=d3d9.dll,dsound.dll,winmm.dll
issues=shader-model-2-only ; SM3 paths crash on the software rasterizer
performance=good
resolution_scale=1.0
force_windowed=0

[profile:celeste]
exe=C:\Games\Celeste\Celeste.exe
arch=x86-64
api=none
dlls=
issues=input-latency
performance=good
vsync=1

[profile:skyrim]
exe=TESV.exe
arch=x86
api=d3d11
dlls=d3d11.dll,xaudio2_7.dll
issues=large-address-aware,audio-stutter
performance=poor
resolution_scale=0.75

[profile:old-title]
exe=win98game.exe
arch=x86
api=d3d9
dlls=ddraw.dll
issues=no-gamma
performance=unknown

[profile:modern-title]
exe=ModernGame-Win64-Shipping.exe
arch=x86-64
api=d3d12
dlls=d3d12.dll
issues=
performance=good
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_db_parses_with_four_realistic_profiles() {
        let db = CompatibilityDb::parse(DEFAULT_DB).unwrap();
        assert!(db.len() >= 4);
        assert!(!db.is_empty());
        let hl2 = db.lookup("HL2.EXE").unwrap();
        assert_eq!(hl2.id, "half-life-2");
        assert_eq!(hl2.arch, GuestArch::X86);
        assert_eq!(hl2.api, ApiName::D3d9);
        assert_eq!(hl2.dlls, ["d3d9.dll", "dsound.dll", "winmm.dll"]);
        assert_eq!(hl2.issues, ["shader-model-2-only"]);
        assert_eq!(hl2.performance, "good");
        assert_eq!(
            hl2.settings.get("resolution_scale").map(String::as_str),
            Some("1.0")
        );
        assert_eq!(
            hl2.settings.get("force_windowed").map(String::as_str),
            Some("0")
        );

        let skyrim = db.lookup(r"C:\Games\Skyrim\tesv.exe").unwrap();
        assert_eq!(skyrim.api, ApiName::D3d11);
        assert_eq!(skyrim.arch, GuestArch::X86);
        assert_eq!(
            db.lookup("ModernGame-Win64-Shipping.exe").unwrap().api,
            ApiName::D3d12
        );
    }

    #[test]
    fn comments_and_custom_api() {
        let text = r#"
        ; leading comment
        # another comment
        [profile:weird]
        exe=weird.exe ; inline comment
        arch=AMD64 # inline hash comment
        api=vulkan
        dlls=vulkan-1.dll, , dinput8.dll
        issues= , first ,second,
        performance=  unknown
        custom=value
        "#;
        let db = CompatibilityDb::parse(text).unwrap();
        let p = &db.profiles()[0];
        assert_eq!(p.exe, "weird.exe");
        assert_eq!(p.arch, GuestArch::X64);
        assert_eq!(p.api, ApiName::Custom("vulkan".into()));
        assert_eq!(p.api.as_str(), "vulkan");
        assert_eq!(p.dlls, ["vulkan-1.dll", "dinput8.dll"]);
        assert_eq!(p.issues, ["first", "second"]);
        assert_eq!(p.performance, "unknown");
        assert_eq!(p.settings.get("custom").map(String::as_str), Some("value"));
    }

    #[test]
    fn malformed_lines_are_rejected() {
        assert!(CompatibilityDb::parse("exe=foo.exe\n[profile:x]\n").is_err());
        assert!(CompatibilityDb::parse("[profile:x]\nno-equals-sign\n").is_err());
        assert!(CompatibilityDb::parse("[profile:x]\n=empty-key\n").is_err());
        assert!(CompatibilityDb::parse("[profile:x]\narch=mips\n").is_err());
        assert!(CompatibilityDb::parse("[bad-section]\nexe=x.exe\n").is_err());
        assert!(CompatibilityDb::parse("[profile:]\nexe=x.exe\n").is_err());
        assert!(CompatibilityDb::parse("[profile:x\nexe=x.exe\n").is_err());
        assert!(
            CompatibilityDb::parse("   \n\n# only comments\n")
                .unwrap()
                .is_empty()
        );
        assert_eq!(ApiName::parse(" DX11 "), ApiName::D3d11);
        assert_eq!(ApiName::parse(""), ApiName::None);
        assert_eq!(ApiName::D3d9.to_string(), "d3d9");
    }

    #[test]
    fn lookup_is_case_insensitive_and_path_independent() {
        let db = CompatibilityDb::parse(DEFAULT_DB).unwrap();
        assert!(db.lookup("HL2.exe").is_some());
        assert!(db.lookup(r"/home/games/HL2.EXE").is_some());
        assert!(db.lookup("does-not-exist.exe").is_none());
        assert!(db.lookup("").is_none());
    }

    #[test]
    fn generated_text_round_trips() {
        let db = CompatibilityDb::parse(DEFAULT_DB).unwrap();
        let text = db.to_text();
        assert!(text.starts_with("[profile:half-life-2]\n"));
        let reparsed = CompatibilityDb::parse(&text).unwrap();
        assert_eq!(reparsed.profiles(), db.profiles());
        assert_eq!(reparsed.to_text(), text);
        assert_eq!(db.to_string(), text);
    }

    #[test]
    fn load_from_disk() {
        let dir = std::env::temp_dir().join(format!("nexarch-profiles-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("db.ini");
        let db = CompatibilityDb::parse(DEFAULT_DB).unwrap();
        db.write(&path).unwrap();
        assert_eq!(
            CompatibilityDb::load(&path).unwrap().profiles(),
            db.profiles()
        );
        assert!(CompatibilityDb::load(&dir.join("missing.ini")).is_err());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
