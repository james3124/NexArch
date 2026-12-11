//! `nexarch-loader` — PE/COFF parsing, image mapping and import resolution for
//! the NexArch Windows compatibility layer.
//!
//! The crate is split by responsibility:
//!
//! * [`pe`] — strict, bounds-checked parsing of PE32/PE32+ images and the RVA
//!   helpers used by every other module.
//! * [`imports`] — import descriptors and thunk decoding.
//! * [`exports`] — export address table lookup (binary search by name).
//! * [`relocations`] — base relocation block decoding and application.
//! * [`tls`] — TLS directory decoding.
//! * [`dll`] — search order, module-name normalisation and forwarder parsing.
//! * [`loader`] — the [`Loader`] that ties it together and maps images into a
//!   [`nexarch_windows::WindowsMemory`] instance.
//! * [`graph`] — dependency-graph reporting (modules, unresolved symbols,
//!   forwarder paths and deterministic load order).
//!
//! No host executable is ever run. Native Win32 imports are represented by
//! *callback ids* (see [`Loader::resolve_import_address`]): the IAT receives a
//! tagged value that the CPU layer can intercept and hand to
//! [`Loader::dispatch_callback`], which in turn calls
//! [`nexarch_windows::Win32::dispatch`]. This keeps the loader free of unsafe
//! trampolines while still giving every import a stable, non-zero address.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::similar_names)]

pub mod cocos2d;
pub mod dll;
pub mod exports;
pub mod graph;
pub mod imports;
pub mod loader;
pub mod pe;
pub mod relocations;
pub mod tls;

mod memutil;

pub use cocos2d::{
    COCOS_DLL, ClassifiedImport, CocosLoadPlan, GlImportVerdict, ImportResolution,
    NATIVE_THUNK_MODULES, classify_gl_import, classify_image_imports, gl_import_error,
    plan_game_dir,
};
pub use dll::{normalize_name, split_forwarder};
pub use exports::{Export, ForwarderSymbol, find_by_name, find_by_ordinal};
pub use graph::{
    DependencyEdge, DependencyGraph, ForwarderPath, ForwarderStatus, ForwarderStep, ImportKind,
    ModuleNode, UnresolvedReason, UnresolvedSymbol, analyze_image, build_graph,
};
pub use imports::{
    BoundForwarder, BoundImport, ImportDescriptor, ImportSymbol, ImportThunk, parse_thunks,
};
pub use loader::{Callback, LoadedModule, Loader, MAX_DEPENDENCY_DEPTH};
pub use pe::{DebugEntry, ExceptionEntry, Machine, PeImage, ResourceInfo, Section};
pub use relocations::RelocEntry;
pub use tls::TlsDirectory;

#[cfg(test)]
mod tests;
