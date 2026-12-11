//! Phase 9 `libcocos2d` integration: load the game's own
//! `libcocos2d.dll`, resolve `Game.exe`/`libcocos2d.dll` OpenGL imports
//! through the `opengl32.dll`/`glew32.dll` thunk surface, and track
//! `libvlc`/`mozjs-33`/OpenAL separately in diagnostics.
//!
//! `libcocos2d` itself is *not* reimplemented: when the game directory
//! contains the guest DLL it is mapped and executed like any other PE,
//! and only its OpenGL/GLEW calls are satisfied here (via
//! [`nexarch_windows::glcompat`]). Imports of `opengl32.dll`/`glew32.dll`
//! never fall through to a host file search: known symbols resolve to
//! loader callback ids (which `Win32::dispatch` routes to the CPU
//! thunks), while unknown/unsupported symbols fail with a structured
//! diagnostic naming the nearest supported alternative.

use std::path::{Path, PathBuf};

use nexarch_common::{NexError, Result};
use nexarch_windows::Win32;
use nexarch_windows::WindowsMemory;
use nexarch_windows::glcompat::{
    DiagCategory, GlModuleClass, GlSymbolStatus, SEPARATE_SUBSYSTEMS, SeparateSubsystem,
    StructuredDiagnostic, classify_module, is_glew_data_symbol, lookup_gl_symbol,
    nearest_supported_symbol,
};

use crate::dll;
use crate::imports::{ImportSymbol, parse_thunks};
use crate::loader::Loader;
use crate::pe::PeImage;

/// The bundled engine DLL this integration looks for in the game dir.
pub const COCOS_DLL: &str = "libcocos2d.dll";
/// Thunk modules served by the host instead of guest files.
pub const NATIVE_THUNK_MODULES: &[&str] = &["opengl32.dll", "glew32.dll"];

/// How one PE import resolves under the Phase 9 integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportResolution {
    /// Served by a host thunk (`opengl32.dll`/`glew32.dll`/Win32 native).
    NativeThunk,
    /// Loaded from a guest DLL file in the game directory
    /// (`libcocos2d.dll` itself, or another bundled PE).
    GuestDll,
    /// Tracked separately (`libvlc` media, `mozjs-33` scripting, OpenAL).
    TrackedSeparately(&'static SeparateSubsystem),
    /// Could not be resolved; carries the structured diagnostic.
    Unresolved(StructuredDiagnostic),
}

/// One classified import of a PE image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassifiedImport {
    /// Importing DLL name as spelled in the descriptor.
    pub module: String,
    /// Symbol name (`#N` for ordinal imports).
    pub symbol: String,
    /// Resolution verdict.
    pub resolution: ImportResolution,
}

/// Verdict for one `opengl32.dll`/`glew32.dll` import at load time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GlImportVerdict {
    /// Resolve to a loader callback id (host thunk).
    Thunk,
    /// Fail the load with this structured diagnostic.
    Reject(StructuredDiagnostic),
}

/// Classify one `opengl32.dll`/`glew32.dll` symbol for the loader:
/// dispatchable symbols become thunks, everything else is a precise
/// structured rejection (never a host file search).
#[must_use]
pub fn classify_gl_import(module: &str, symbol: &str) -> Option<GlImportVerdict> {
    if !matches!(
        classify_module(module),
        GlModuleClass::Opengl32 | GlModuleClass::Glew32
    ) {
        return None;
    }
    // GLEW function-pointer variables and capability constants are guest
    // data, not direct call targets. The loader allocates storage for them
    // (initialised from the corresponding GL entry point when supported),
    // so every such import is loadable even when the entry point itself is
    // outside the CPU subset (the slot then stays null).
    if matches!(classify_module(module), GlModuleClass::Glew32) && is_glew_data_symbol(symbol) {
        return Some(GlImportVerdict::Thunk);
    }
    match lookup_gl_symbol(symbol) {
        Some(info) => match info.status {
            GlSymbolStatus::Implemented | GlSymbolStatus::Shimmed(_) => {
                Some(GlImportVerdict::Thunk)
            }
            GlSymbolStatus::Unsupported { alternative } => Some(GlImportVerdict::Reject(
                StructuredDiagnostic::new(info.name)
                    .with_module(info.module)
                    .with_category(DiagCategory::KnownUnsupported, 0x0502)
                    .with_message("known GL export outside the CPU compatibility subset")
                    .with_alternative(alternative),
            )),
        },
        None => Some(GlImportVerdict::Reject(
            StructuredDiagnostic::new(symbol)
                .with_module(module)
                .with_category(DiagCategory::UnsupportedSymbol, 0x0502)
                .with_message("symbol is not part of the guest OpenGL surface")
                .with_alternative(nearest_supported_symbol(symbol).unwrap_or("glGetError")),
        )),
    }
}

fn classify_one(module: &str, symbol: &str) -> ImportResolution {
    match classify_gl_import(module, symbol) {
        Some(GlImportVerdict::Thunk) => return ImportResolution::NativeThunk,
        Some(GlImportVerdict::Reject(diagnostic)) => {
            return ImportResolution::Unresolved(diagnostic);
        }
        None => {}
    }
    match classify_module(module) {
        GlModuleClass::TrackedSeparately(subsystem) => {
            ImportResolution::TrackedSeparately(subsystem)
        }
        GlModuleClass::Cocos2d => ImportResolution::GuestDll,
        _ => {
            if dll::is_native(module) {
                ImportResolution::NativeThunk
            } else {
                ImportResolution::GuestDll
            }
        }
    }
}

/// Classify every import (standard + delay-load) of one parsed image.
/// Malformed thunk tables degrade to a single `*` unresolved entry
/// instead of failing the analysis.
#[must_use]
pub fn classify_image_imports(image: &PeImage) -> Vec<ClassifiedImport> {
    let mut out = Vec::new();
    for desc in image.imports.iter().chain(image.delay_imports()) {
        match parse_thunks(image, desc) {
            Ok(thunks) => {
                for thunk in thunks {
                    let symbol = thunk.symbol.as_key();
                    let resolution = match &thunk.symbol {
                        ImportSymbol::Ordinal(_) => match classify_module(&desc.module) {
                            GlModuleClass::Opengl32 | GlModuleClass::Glew32 => {
                                ImportResolution::Unresolved(
                                    StructuredDiagnostic::new(symbol.clone())
                                        .with_module(&desc.module)
                                        .with_category(DiagCategory::UnsupportedSymbol, 0x0502)
                                        .with_message("ordinal OpenGL imports are not supported")
                                        .with_alternative("named gl* import via wglGetProcAddress"),
                                )
                            }
                            _ => classify_one(&desc.module, &symbol),
                        },
                        ImportSymbol::Name(_) => classify_one(&desc.module, &symbol),
                    };
                    out.push(ClassifiedImport {
                        module: desc.module.clone(),
                        symbol,
                        resolution,
                    });
                }
            }
            Err(error) => {
                out.push(ClassifiedImport {
                    module: desc.module.clone(),
                    symbol: "*".to_owned(),
                    resolution: ImportResolution::Unresolved(
                        StructuredDiagnostic::new("*")
                            .with_module(&desc.module)
                            .with_category(DiagCategory::UnsupportedSymbol, 0x0502)
                            .with_message(format!("import table could not be parsed: {error}")),
                    ),
                });
            }
        }
    }
    out
}

/// Plan for loading a game directory centred on `libcocos2d.dll`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CocosLoadPlan {
    /// Directory searched for the bundled guest DLLs.
    pub game_dir: PathBuf,
    /// `libcocos2d.dll` found in the game dir, when present.
    pub cocos_dll: Option<PathBuf>,
    /// Modules served by host thunks (never searched as files).
    pub native_thunk_modules: Vec<String>,
    /// Tracked-separately subsystem module names (`libvlc.dll`, …).
    pub separate_modules: Vec<String>,
    /// Structured diagnostics produced while planning (e.g. a missing
    /// `libcocos2d.dll` in the given directory).
    pub diagnostics: Vec<StructuredDiagnostic>,
}

/// Inspect a game directory without loading anything: locate
/// `libcocos2d.dll`, list the thunk modules, and note the separately
/// tracked subsystems bundled alongside it.
#[must_use]
pub fn plan_game_dir(game_dir: &Path) -> CocosLoadPlan {
    let cocos_dll = dll::find_file(COCOS_DLL, &[game_dir.to_path_buf()]);
    let mut diagnostics = Vec::new();
    if cocos_dll.is_none() {
        diagnostics.push(
            StructuredDiagnostic::new(COCOS_DLL)
                .with_category(DiagCategory::UnsupportedSymbol, 0)
                .with_message(format!("no libcocos2d.dll found in {}", game_dir.display()))
                .with_alternative(
                    "point the loader at the game directory containing libcocos2d.dll",
                ),
        );
    }
    CocosLoadPlan {
        game_dir: game_dir.to_path_buf(),
        cocos_dll,
        native_thunk_modules: NATIVE_THUNK_MODULES
            .iter()
            .map(|m| (*m).to_owned())
            .collect(),
        separate_modules: SEPARATE_SUBSYSTEMS
            .iter()
            .map(|s| s.module.to_owned())
            .collect(),
        diagnostics,
    }
}

impl Loader {
    /// Prepare this loader for a Cocos2d-x game in `game_dir`: record the
    /// load plan and put the directory first on the DLL search path so
    /// `libcocos2d.dll` (a guest PE) is found as a dependency of the
    /// executable, while `opengl32.dll`/`glew32.dll` resolve to thunks.
    pub fn prepare_cocos_game(&mut self, game_dir: &Path) -> CocosLoadPlan {
        let plan = plan_game_dir(game_dir);
        self.set_application_dir(game_dir.to_path_buf());
        self.add_search_path(game_dir.to_path_buf());
        self.cocos_plan = Some(plan.clone());
        plan
    }

    /// Load `Game.exe` (or any entry PE) from a Cocos game directory,
    /// wiring the search path/planning of [`Self::prepare_cocos_game`]
    /// first. Returns the image base.
    pub fn load_cocos_game(
        &mut self,
        exe_path: &Path,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        let game_dir = exe_path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        self.prepare_cocos_game(&game_dir);
        self.load_file(exe_path, mem, win32)
    }

    /// The most recent Cocos load plan, when one was prepared.
    #[must_use]
    pub fn cocos_plan(&self) -> Option<&CocosLoadPlan> {
        self.cocos_plan.as_ref()
    }
}

/// Loader-side error for a rejected GL import (structured diagnostic
/// rendered through [`StructuredDiagnostic::to_nex_error`]).
#[must_use]
pub fn gl_import_error(module: &str, symbol: &str) -> Option<NexError> {
    match classify_gl_import(module, symbol) {
        Some(GlImportVerdict::Reject(diagnostic)) => Some(diagnostic.to_nex_error()),
        _ => None,
    }
}
