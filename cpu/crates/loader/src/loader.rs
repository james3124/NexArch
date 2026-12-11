//! The loader: map PE images into guest memory and resolve their imports.
//!
//! Loading is depth-first in import-descriptor order, which makes the
//! resulting module/load order deterministic for a given set of files.
//! A top-level load is transactional: if any step (mapping, relocation,
//! TLS, or any transitive import) fails, every module mapped by that
//! attempt is unmapped, every callback allocated by it is discarded, and
//! the dependency graph of the failed attempt is retained for reporting
//! through [`Loader::last_failure_graph`].
//!
//! The `&mut WindowsMemory` handed to the loader is the authoritative,
//! shared guest address space (WP2.1): image bytes, relocations, TLS
//! templates and patched IAT slots written here are immediately visible
//! to the CPU and to Win32 API calls holding other views of the same
//! memory, with no snapshot copy in between.  (Transactional rollback
//! above frees reservations through that same shared memory.)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use nexarch_common::{GuestArch, GuestMemory, NexError, Protect, Result, align_up};
use nexarch_windows::{Win32, WindowsMemory, resolve as resolve_win32};
use nexarch_windows::library;

use crate::dll;
use crate::exports::{self, Export, ForwarderSymbol, MAX_FORWARDER_HOPS};
use crate::graph::{DependencyGraph, ForwarderPath, UnresolvedSymbol};
use crate::imports::{self, ImportSymbol, ImportThunk};
use crate::memutil::Guard;
use crate::pe::{PeImage, Section};
use crate::relocations;

/// Maximum nesting depth of guest dependencies loaded from one root.
pub const MAX_DEPENDENCY_DEPTH: usize = 256;

/// A host-side callback representing one native Win32 import.
///
/// The address is a tagged id, not executable machine code. The CPU layer can
/// intercept a call to [`Self::address`] and invoke
/// [`Loader::dispatch_callback`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Callback {
    /// Synthetic guest address stored in the IAT.
    pub address: u64,
    /// Module name as spelled in the import descriptor.
    pub module: String,
    /// Imported symbol name (`#N` for ordinal imports).
    pub symbol: String,
}

/// One image mapped into guest memory.
#[derive(Clone, Debug)]
pub struct LoadedModule {
    /// Normalised module name.
    pub name: String,
    /// Host path the image was loaded from (`load_bytes` uses the given name).
    pub path: String,
    /// Actual guest base address.
    pub base: u64,
    /// Mapped size (`SizeOfImage`).
    pub size: u64,
    /// Parsed PE image.
    pub image: PeImage,
    /// `base + entry_rva`, or zero when there is no entry point.
    pub entry_point: u64,
    /// True for modules that wrap a host API rather than mapped guest code.
    pub is_native: bool,
    /// Assigned TLS index (`_tls_index` value), when the image has TLS.
    pub tls_index: Option<u32>,
    tls_callbacks: Vec<u64>,
}

impl LoadedModule {
    /// TLS callback addresses recorded by [`Loader::initialize_tls`].
    #[must_use]
    pub fn tls_callbacks(&self) -> &[u64] {
        &self.tls_callbacks
    }
}

/// State captured before a load attempt so it can be rolled back exactly.
struct Snapshot {
    modules_len: usize,
    callbacks_len: usize,
    next_callback: u64,
    relocated: HashSet<(u64, u64, u32)>,
    aliases: HashMap<String, String>,
    glew_data: HashMap<String, u64>,
    callback_index: HashMap<(String, String), u64>,
    next_tls_index: u32,
}

impl Snapshot {
    fn capture(loader: &Loader) -> Self {
        Self {
            modules_len: loader.modules.len(),
            callbacks_len: loader.callbacks.len(),
            next_callback: loader.next_callback,
            relocated: loader.relocated.clone(),
            aliases: loader.aliases.clone(),
            glew_data: loader.glew_data.clone(),
            callback_index: loader.callback_index.clone(),
            next_tls_index: loader.next_tls_index,
        }
    }
}

/// Loads PE images and resolves their dependency graph.
#[derive(Debug)]
pub struct Loader {
    /// All successfully mapped modules.
    pub modules: Vec<LoadedModule>,
    /// Directories searched for DLLs, in priority order.
    pub search_paths: Vec<PathBuf>,
    /// Explicit name → path replacements (highest precedence).
    pub overrides: HashMap<String, PathBuf>,
    callbacks: Vec<Callback>,
    callback_index: HashMap<(String, String), u64>,
    loading: Vec<String>,
    relocated: HashSet<(u64, u64, u32)>,
    /// Guest addresses allocated for GLEW data imports (`__glew*` pointer
    /// variables and `__GLEW_*` constants), keyed by symbol name.
    glew_data: HashMap<String, u64>,
    /// Normalised alternate name → normalised canonical module name.
    /// Lets a module loaded from an override file be found both by the
    /// requested import name and by its host filename, as one module.
    aliases: HashMap<String, String>,
    next_callback: u64,
    /// Next guest TLS index to assign (`_tls_index` values start at 0).
    next_tls_index: u32,
    last_failure_graph: Option<DependencyGraph>,
    /// Most recent Phase 9 Cocos load plan (game dir + diagnostics).
    pub cocos_plan: Option<crate::cocos2d::CocosLoadPlan>,
    /// Host directory of the main executable (application directory).
    /// Set by `load_file` / `prepare_cocos_game`; when absent it is
    /// derived from `Win32::executable_path` through the sandbox policy.
    application_dir: Option<PathBuf>,
    /// Emulated system directories (`System32` equivalents) as host
    /// paths. Native system DLLs resolve before any file search, so this
    /// is usually empty; it exists for `LOAD_LIBRARY_SEARCH_SYSTEM32`.
    system_dirs: Vec<PathBuf>,
    /// `LoadLibraryEx` search flags of the load in progress, propagated to
    /// dependencies (0 = standard search order).
    load_search_flags: u32,
    /// Directory of the module currently being loaded, used by
    /// `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` for its dependencies.
    dll_load_dir: Option<PathBuf>,
}

impl Default for Loader {
    fn default() -> Self {
        Self::new()
    }
}

impl Loader {
    /// Tag used for callback ids on 64-bit guests.
    pub const CALLBACK_TAG_X64: u64 = 0xFEEB_0000_0000_0000;
    /// Tag used for callback ids on 32-bit guests.
    pub const CALLBACK_TAG_X86: u64 = 0xFEEB_0000;

    /// Create an empty loader with the current directory on the search path.
    #[must_use]
    pub fn new() -> Self {
        Self {
            modules: Vec::new(),
            search_paths: vec![PathBuf::from(".")],
            overrides: HashMap::new(),
            callbacks: Vec::new(),
            callback_index: HashMap::new(),
            loading: Vec::new(),
            relocated: HashSet::new(),
            glew_data: HashMap::new(),
            aliases: HashMap::new(),
            next_callback: 1,
            next_tls_index: 0,
            last_failure_graph: None,
            cocos_plan: None,
            application_dir: None,
            system_dirs: Vec::new(),
            load_search_flags: 0,
            dll_load_dir: None,
        }
    }

    /// Add a DLL search directory. The most recently added directory is
    /// searched first; the initial `.` entry is searched last.
    pub fn add_search_path(&mut self, path: PathBuf) {
        self.search_paths.insert(0, path);
    }

    /// Set the application directory (the directory the main executable
    /// was loaded from).  It is searched first, like Windows.
    pub fn set_application_dir(&mut self, path: PathBuf) {
        self.application_dir = Some(path);
    }

    /// Application directory, when configured.
    #[must_use]
    pub fn application_dir(&self) -> Option<&Path> {
        self.application_dir.as_deref()
    }

    /// Add an emulated system directory (`System32` equivalent).
    pub fn add_system_path(&mut self, path: PathBuf) {
        if !self.system_dirs.contains(&path) {
            self.system_dirs.push(path);
        }
    }

    /// Emulated system directories, in search order.
    #[must_use]
    pub fn system_paths(&self) -> &[PathBuf] {
        &self.system_dirs
    }

    /// Register an explicit path for a module name (case-insensitive).
    ///
    /// The module will be registered under this requested name when it is
    /// loaded to satisfy an import, regardless of the host filename. If a
    /// module was already loaded from that path under a different name, an
    /// alias makes the requested name resolve to the same module instead
    /// of loading a second copy.
    pub fn set_override(&mut self, name: &str, path: PathBuf) {
        let key = dll::override_key(name);
        if let Some(existing) = self
            .modules
            .iter()
            .find(|m| same_path(Path::new(&m.path), &path))
            .map(|m| dll::normalize_name(&m.name))
        {
            self.aliases.insert(key.clone(), existing);
        }
        self.overrides.insert(key, path);
    }

    /// Find a loaded module by name, case-insensitively.
    ///
    /// Directories and a trailing `.dll` are ignored, so `MYDLL`,
    /// `mydll.dll`, and `C:\app\MyDll.DLL` are the same identity. Override
    /// aliases and host-filename aliases resolve here too.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&LoadedModule> {
        let mut wanted = dll::normalize_name(name);
        for _ in 0..8 {
            if let Some(m) = self
                .modules
                .iter()
                .find(|m| dll::normalize_name(&m.name) == wanted)
            {
                return Some(m);
            }
            let next = self.aliases.get(&wanted)?.clone();
            if next == wanted {
                return None;
            }
            wanted = next;
        }
        None
    }

    /// Load a PE file from disk, recursively loading its dependencies.
    pub fn load_file(
        &mut self,
        path: &Path,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                self.application_dir = Some(parent.to_path_buf());
            }
        }
        let bytes = std::fs::read(path)?;
        let name = self.override_name_for_path(path).unwrap_or_else(|| {
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unnamed.dll")
                .to_owned()
        });
        self.load_named(&name, &path.to_string_lossy(), &bytes, mem, win32)
    }

    /// The requested module name whose override points at `path`, if any.
    /// Keys are sorted so the choice is deterministic if several override
    /// names share one host file.
    fn override_name_for_path(&self, path: &Path) -> Option<String> {
        let mut keys: Vec<&String> = self
            .overrides
            .iter()
            .filter(|(_, p)| same_path(p, path))
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        keys.first().map(|k| (*k).clone())
    }

    /// Load a PE image from memory; `name` is used for module lookup.
    pub fn load_bytes(
        &mut self,
        name: &str,
        bytes: &[u8],
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        if let Some(module) = self.find(name) {
            return Ok(module.base);
        }
        self.load_named(name, name, bytes, mem, win32)
    }

    fn load_named(
        &mut self,
        name: &str,
        path: &str,
        bytes: &[u8],
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        if let Some(module) = self.find(name) {
            return Ok(module.base);
        }
        let key = dll::normalize_name(name);
        if self.loading.iter().any(|entry| entry == &key) {
            return Err(NexError::InvalidImage("cyclic dll dependency"));
        }
        if self.loading.len() >= MAX_DEPENDENCY_DEPTH {
            return Err(NexError::InvalidImage("dependency chain too deep"));
        }
        self.loading.push(key);
        // For the duration of this load, dependencies that use
        // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR search this module's own
        // directory. `load_bytes` passes a bare module name, so only
        // real host paths participate.
        let saved_load_dir = self.dll_load_dir.clone();
        if let Some(parent) = Path::new(path)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            self.dll_load_dir = Some(parent.to_path_buf());
        }
        let result = self.load_image(name, path, bytes, mem, win32);
        self.dll_load_dir = saved_load_dir;
        self.loading.pop();
        let base = result?;
        // Record the host filename as an alias for the canonical
        // (requested) registration name, so both identities find the one
        // loaded module.
        let canonical = dll::normalize_name(name);
        if let Some(host_name) = Path::new(path).file_name().and_then(|n| n.to_str()) {
            let host_key = dll::normalize_name(host_name);
            if !host_key.is_empty() && host_key != canonical {
                self.aliases.entry(host_key).or_insert(canonical);
            }
        }
        Ok(base)
    }

    fn load_image(
        &mut self,
        name: &str,
        path: &str,
        bytes: &[u8],
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        let image = PeImage::parse(bytes)?;
        let snapshot = Snapshot::capture(self);
        let attempt = self.load_image_inner(name, path, image.clone(), bytes, mem, win32);
        match attempt {
            Ok(base) => Ok(base),
            Err(err) => {
                // Report first (the failing module and everything it
                // managed to load are still registered), then roll the
                // whole attempt back: unmap its images in reverse load
                // order and discard its callbacks and aliases.
                let graph = crate::graph::build_with_aliases(
                    &self.modules,
                    &self.aliases,
                    Some((&image, name, path)),
                );
                self.last_failure_graph = Some(graph);
                self.rollback(snapshot, mem);
                Err(err)
            }
        }
    }

    fn load_image_inner(
        &mut self,
        name: &str,
        path: &str,
        image: PeImage,
        bytes: &[u8],
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        if let Some(root) = self.modules.first() {
            if image.arch != root.image.arch {
                return Err(NexError::Unsupported(
                    "architecture mismatch: dependency DLL does not match the root image",
                ));
            }
        }
        let base = self.map_image(name, path, &image, bytes, mem)?;
        let entry_point = if image.entry_rva == 0 {
            0
        } else {
            base.saturating_add(u64::from(image.entry_rva))
        };
        let size = u64::from(image.size_of_image);
        self.modules.push(LoadedModule {
            name: dll::normalize_name(name),
            path: path.to_owned(),
            base,
            size,
            image,
            entry_point,
            is_native: false,
            tls_index: None,
            tls_callbacks: Vec::new(),
        });

        self.apply_relocations(base, mem)?;
        self.initialize_tls(base, mem)?;
        self.resolve_imports(base, mem, win32)?;

        // `index` stays valid: recursive loads only append to `modules`.
        Ok(base)
    }

    fn rollback(&mut self, snapshot: Snapshot, mem: &mut WindowsMemory) {
        let created: Vec<u64> = self
            .modules
            .iter()
            .skip(snapshot.modules_len)
            .map(|m| m.base)
            .collect();
        for base in created.iter().rev() {
            let _ = mem.free(*base);
        }
        self.modules.truncate(snapshot.modules_len);
        self.callbacks.truncate(snapshot.callbacks_len);
        self.next_callback = snapshot.next_callback;
        self.relocated = snapshot.relocated;
        self.aliases = snapshot.aliases;
        self.glew_data = snapshot.glew_data;
        self.callback_index = snapshot.callback_index;
        self.next_tls_index = snapshot.next_tls_index;
    }

    /// Map an image at its preferred base, falling back to an allocated base.
    ///
    /// Headers and sections are committed with their final protections; data
    /// is written while the pages are still writable. Section ranges are
    /// page-aligned for mapping, so sections whose alignment is smaller
    /// than the guest page size (old toolchains) map correctly.
    ///
    /// On any failure the partial reservation is freed.
    pub fn map_image(
        &mut self,
        _name: &str,
        _path: &str,
        image: &PeImage,
        bytes: &[u8],
        mem: &mut WindowsMemory,
    ) -> Result<u64> {
        let size = u64::from(image.size_of_image);
        let page = mem.page_size();
        let preferred = image.image_base;
        let base = if preferred != 0 && preferred % page == 0 {
            match mem.reserve(preferred, size) {
                Ok(base) => base,
                Err(_) => mem.reserve(0, size)?,
            }
        } else {
            mem.reserve(0, size)?
        };
        match self.map_image_at(base, image, bytes, mem) {
            Ok(()) => Ok(base),
            Err(err) => {
                let _ = mem.free(base);
                Err(err)
            }
        }
    }

    fn map_image_at(
        &mut self,
        base: u64,
        image: &PeImage,
        bytes: &[u8],
        mem: &mut WindowsMemory,
    ) -> Result<()> {
        let page = mem.page_size();
        let header_bytes = (image.size_of_headers as usize).min(bytes.len());
        let header_map = align_up(u64::from(image.size_of_headers), page);
        if header_map > 0 {
            mem.commit(base, header_map, Protect::ReadWrite)?;
            mem.write(base, &bytes[..header_bytes])?;
            mem.protect(base, header_map, Protect::Read)?;
        }

        for section in &image.sections {
            let span = u64::from(section.virtual_span());
            if span == 0 {
                continue;
            }
            let va = u64::from(section.virtual_address);
            let page_start = va - va % page;
            let page_end = align_up(va + span, page);
            let addr = base
                .checked_add(page_start)
                .ok_or(NexError::InvalidAddress(base))?;
            let map_len = page_end - page_start;
            mem.commit(addr, map_len, Protect::ReadWrite)?;
            let sec_addr = base.checked_add(va).ok_or(NexError::InvalidAddress(base))?;
            let raw_start = section.raw_offset as usize;
            let raw_len = section.raw_size as usize;
            let raw = bytes
                .get(raw_start..raw_start.saturating_add(raw_len))
                .ok_or(NexError::InvalidImage("section raw data"))?;
            mem.write(sec_addr, raw)?;
            // Zero the virtual tail (and any page gap up to the aligned
            // end) so stale bytes from a neighbouring section sharing the
            // page are never visible through this one.
            let zero_start = sec_addr + raw_len as u64;
            let zero_end = base + page_end;
            if zero_end > zero_start {
                let tail = usize::try_from(zero_end - zero_start)
                    .map_err(|_| NexError::InvalidAddress(zero_start))?;
                mem.write(zero_start, &vec![0u8; tail])?;
            }
            mem.protect(addr, map_len, protection_for(section))?;
        }
        Ok(())
    }

    /// Apply base relocations for the module mapped at `base`.
    pub fn apply_relocations(&mut self, base: u64, mem: &mut WindowsMemory) -> Result<usize> {
        let index = self.index_for_base(base)?;
        let image = self.modules[index].image.clone();
        let delta = base.wrapping_sub(image.image_base) as i64;
        let key = (base, image.image_base, image.size_of_image);
        if delta == 0 || self.relocated.contains(&key) {
            return Ok(0);
        }
        // Batch the writable window per section: per-entry protection
        // changes fragment guest regions and turn large images quadratic.
        let page = mem.page_size();
        let mut made_writable: Vec<(u64, u64, Protect)> = Vec::new();
        for section in &image.sections {
            let len = align_up(u64::from(section.virtual_span()), page);
            if len == 0 {
                continue;
            }
            let addr = base + u64::from(section.virtual_address);
            let restore = protection_for(section);
            if mem.protect(addr, len, Protect::ReadWrite).is_ok() {
                made_writable.push((addr, len, restore));
            }
        }
        let result = relocations::apply(mem, base, delta, &image.relocations, image.arch);
        for (addr, len, restore) in made_writable {
            let _ = mem.protect(addr, len, restore);
        }
        let applied = result?;
        self.relocated.insert(key);
        Ok(applied)
    }

    /// Copy the TLS template, zero the TLS index and record callback VAs.
    ///
    /// Returns `true` when the image had a TLS directory.
    pub fn initialize_tls(&mut self, base: u64, mem: &mut WindowsMemory) -> Result<bool> {
        let index = self.index_for_base(base)?;
        let image = self.modules[index].image.clone();
        let Some(tls_dir) = image.tls else {
            return Ok(false);
        };
        let len = (tls_dir.end_rva - tls_dir.start_rva) as usize;
        let template = image
            .read_rva_owned(tls_dir.start_rva, len)
            .ok_or(NexError::InvalidImage("tls template outside image"))?;
        if !template.is_empty() {
            let addr = base
                .checked_add(u64::from(tls_dir.start_rva))
                .ok_or(NexError::InvalidAddress(base))?;
            let mut guard = Guard::new(mem, addr)?;
            guard.mem().write(addr, &template)?;
        }
        // Assign the next TLS index (idempotently for this module) and
        // publish it in the image's `_tls_index` variable (always a
        // DWORD).  The session allocates the per-thread block and links
        // it into the TEB TLS array.
        let tls_index = match self.modules[index].tls_index {
            Some(existing) => existing,
            None => {
                let assigned = self.next_tls_index;
                self.next_tls_index = assigned.saturating_add(1);
                self.modules[index].tls_index = Some(assigned);
                assigned
            }
        };
        if tls_dir.index_rva != 0 {
            let index_addr = base
                .checked_add(u64::from(tls_dir.index_rva))
                .ok_or(NexError::InvalidAddress(base))?;
            let mut guard = Guard::new(mem, index_addr)?;
            guard.mem().write(index_addr, &tls_index.to_le_bytes())?;
        }
        // TLS callback VAs are recorded against the preferred base;
        // rebase them onto the actual load base.
        self.modules[index].tls_callbacks = image
            .tls_callbacks
            .iter()
            .map(|&va| base + va.wrapping_sub(image.image_base))
            .collect();
        Ok(true)
    }

    /// Patch the guest IAT for every standard and delay-loaded import.
    ///
    /// Returns the number of patched slots. Native APIs are represented by
    /// callback ids; guest DLL symbols resolve to `base + export.rva` after
    /// following forwarders.
    pub fn resolve_imports(
        &mut self,
        base: u64,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<usize> {
        let index = self.index_for_base(base)?;
        let arch = self.modules[index].image.arch;
        let mut jobs: Vec<(String, Vec<ImportThunk>)> = Vec::new();
        {
            let image = &self.modules[index].image;
            for desc in image.imports.iter().chain(image.delay_imports()) {
                let thunks = imports::parse_thunks(image, desc)?;
                jobs.push((desc.module.clone(), thunks));
            }
        }

        let mut patched = 0usize;
        for (module, thunks) in jobs {
            for thunk in thunks {
                let value = self.resolve_symbol(&module, &thunk.symbol, mem, win32)?;
                let addr = base
                    .checked_add(u64::from(thunk.iat_rva))
                    .ok_or(NexError::InvalidAddress(base))?;
                match arch {
                    GuestArch::X86 => Guard::write_u32(
                        mem,
                        addr,
                        u32::try_from(value).map_err(|_| NexError::InvalidAddress(value))?,
                    )?,
                    GuestArch::X64 => Guard::write_u64(mem, addr, value)?,
                }
                patched += 1;
            }
        }
        Ok(patched)
    }

    /// Entry point of the module at `base`, when it has one.
    #[must_use]
    pub fn entry_point(&self, base: u64) -> Option<u64> {
        self.modules
            .iter()
            .find(|m| m.base == base)
            .and_then(|m| (m.entry_point != 0).then_some(m.entry_point))
    }

    /// Return (or allocate) a stable callback id for a native import.
    ///
    /// The returned value is a tagged integer, not an executable address. A
    /// CPU implementation can detect it with [`Self::is_callback_address`],
    /// look up the module/symbol with [`Self::callback_for_address`] and call
    /// [`Self::dispatch_callback`].
    pub fn resolve_import_address(&mut self, module: &str, name: &str) -> u64 {
        let wanted_module = dll::normalize_name(module);
        let key = (wanted_module, name.to_owned());
        if let Some(address) = self.callback_index.get(&key) {
            return *address;
        }
        let tag = if self.modules.iter().any(|m| m.image.arch == GuestArch::X86) {
            Self::CALLBACK_TAG_X86
        } else {
            Self::CALLBACK_TAG_X64
        };
        let id = self.next_callback;
        self.next_callback = self.next_callback.saturating_add(1);
        let address = tag | id;
        self.callbacks.push(Callback {
            address,
            module: module.to_owned(),
            symbol: name.to_owned(),
        });
        self.callback_index.insert(key, address);
        address
    }

    /// All callback ids allocated so far, in allocation order.
    #[must_use]
    pub fn callbacks(&self) -> &[Callback] {
        &self.callbacks
    }

    /// True when `addr` is one of this loader's synthetic callback ids.
    #[must_use]
    pub fn is_callback_address(&self, addr: u64) -> bool {
        self.callbacks.iter().any(|c| c.address == addr)
    }

    /// Look up the `(module, symbol)` pair for a callback id.
    #[must_use]
    pub fn callback_for_address(&self, addr: u64) -> Option<&Callback> {
        self.callbacks.iter().find(|c| c.address == addr)
    }

    /// Invoke the host Win32 shim for a callback id.
    pub fn dispatch_callback(&self, address: u64, args: &[u64], win32: &mut Win32) -> Option<u64> {
        let callback = self.callback_for_address(address)?;
        win32.dispatch(&callback.module, &callback.symbol, args)
    }

    /// Dependency graph of everything currently loaded.
    ///
    /// Modules are reported in deterministic load order (dependencies
    /// first). See [`crate::graph`] for the report contents.
    #[must_use]
    pub fn dependency_graph(&self) -> DependencyGraph {
        crate::graph::build_with_aliases(&self.modules, &self.aliases, None)
    }

    /// Dependency graph restricted to `root` and its transitive guest
    /// dependencies.
    #[must_use]
    pub fn dependency_graph_for(&self, root: &str) -> DependencyGraph {
        let full = self.dependency_graph();
        let Some(root_module) = self.find(root) else {
            return DependencyGraph {
                modules: Vec::new(),
                load_order: Vec::new(),
                unresolved: vec![UnresolvedSymbol {
                    module: dll::normalize_name(root),
                    requested_module: root.to_owned(),
                    target_module: dll::normalize_name(root),
                    symbol: "*".to_owned(),
                    kind: crate::graph::ImportKind::Standard,
                    reason: crate::graph::UnresolvedReason::MissingModule,
                }],
                forwarder_paths: Vec::new(),
            };
        };
        let start = dll::normalize_name(&root_module.name);
        let mut reachable: BTreeSet<String> = BTreeSet::new();
        let mut work = vec![start];
        while let Some(name) = work.pop() {
            if !reachable.insert(name.clone()) {
                continue;
            }
            if let Some(node) = full.module(&name) {
                for edge in &node.dependencies {
                    if edge.target_loaded && !reachable.contains(&edge.to_module) {
                        work.push(edge.to_module.clone());
                    }
                }
            }
        }
        DependencyGraph {
            modules: full
                .modules
                .into_iter()
                .filter(|m| reachable.contains(&m.name))
                .collect(),
            load_order: full
                .load_order
                .into_iter()
                .filter(|n| reachable.contains(n))
                .collect(),
            unresolved: full
                .unresolved
                .into_iter()
                .filter(|u| reachable.contains(&u.module))
                .collect(),
            forwarder_paths: full
                .forwarder_paths
                .into_iter()
                .filter(|p| reachable.contains(&p.module))
                .collect(),
        }
    }

    /// Deterministic load order: normalised module names with every
    /// dependency before its dependents.
    #[must_use]
    pub fn load_order(&self) -> Vec<String> {
        self.dependency_graph().load_order
    }

    /// Symbols that cannot be resolved from the currently loaded modules.
    #[must_use]
    pub fn unresolved_symbols(&self) -> Vec<UnresolvedSymbol> {
        self.dependency_graph().unresolved
    }

    /// Forwarder paths followed for the currently loaded modules.
    #[must_use]
    pub fn forwarder_paths(&self) -> Vec<ForwarderPath> {
        self.dependency_graph().forwarder_paths
    }

    /// Graph captured for the most recent failed load attempt, if any.
    ///
    /// The failed attempt's modules have been rolled back (unmapped), but
    /// this report still names the importing module and the unresolved
    /// module/symbol that caused the failure.
    #[must_use]
    pub fn last_failure_graph(&self) -> Option<&DependencyGraph> {
        self.last_failure_graph.as_ref()
    }

    /// Allocate (once per symbol) guest storage for a GLEW data import and
    /// initialise it: capability constants to 1, function-pointer variables
    /// to the callback id of the corresponding GL entry point (0 when that
    /// entry point is outside the CPU subset).
    fn glew_data_slot(&mut self, symbol: &str, mem: &mut WindowsMemory) -> Result<u64> {
        if let Some(address) = self.glew_data.get(symbol) {
            return Ok(*address);
        }
        let pointer_size = if self
            .modules
            .iter()
            .any(|module| module.image.arch == GuestArch::X86)
        {
            4
        } else {
            8
        };
        let address = mem.allocate(0x1000, Protect::ReadWrite)?;
        let initial = if symbol.starts_with("__GLEW_") {
            1
        } else if let Some(target) = nexarch_windows::glcompat::glew_pointer_target(symbol) {
            match nexarch_windows::glcompat::lookup_gl_symbol(&target).map(|info| info.status) {
                Some(
                    nexarch_windows::glcompat::GlSymbolStatus::Implemented
                    | nexarch_windows::glcompat::GlSymbolStatus::Shimmed(_),
                ) => self.resolve_import_address("opengl32.dll", &target),
                _ => 0,
            }
        } else {
            0
        };
        if pointer_size == 4 {
            mem.write_u32(address, initial as u32)?;
        } else {
            mem.write_u64(address, initial)?;
        }
        self.glew_data.insert(symbol.to_owned(), address);
        Ok(address)
    }

    fn resolve_symbol(
        &mut self,
        module: &str,
        symbol: &ImportSymbol,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        let name = symbol.as_key();
        if matches!(
            nexarch_windows::glcompat::classify_module(module),
            nexarch_windows::glcompat::GlModuleClass::Glew32
        ) && nexarch_windows::glcompat::is_glew_data_symbol(&name)
        {
            return self.glew_data_slot(&name, mem);
        }
        // CRT data imports (`_iob`, `__argv`, `_acmdln`, `_fmode`, ...) are
        // variables, not callable thunks: the IAT must hold their address.
        if let Some(address) = win32.data_symbol_address(module, &name) {
            return Ok(address);
        }
        let native_name = resolve_win32(module, &name).is_some()
            || (dll::is_native(module) && matches!(symbol, ImportSymbol::Ordinal(_)))
            || win32.proc_address(module, &name).is_some();
        if native_name {
            return Ok(self.resolve_import_address(module, &name));
        }
        // Phase 9: opengl32.dll/glew32.dll imports resolve via CPU thunks
        // (or fail with a structured diagnostic) — never via a host DLL
        // file search.
        if let Some(verdict) = crate::cocos2d::classify_gl_import(module, &name) {
            return match verdict {
                crate::cocos2d::GlImportVerdict::Thunk => {
                    Ok(self.resolve_import_address(module, &name))
                }
                crate::cocos2d::GlImportVerdict::Reject(diagnostic) => {
                    Err(diagnostic.to_nex_error())
                }
            };
        }
        // System DLLs served by the host shim (including API-set forwards)
        // must never be searched for as guest files. Unknown exports still
        // get a callback id; `Win32::dispatch` records the precise
        // `GetLastError` diagnostic and returns 0 for the call.
        let normalized = dll::normalize_name(module);
        let is_api_set = normalized.starts_with("api-ms-");
        let is_system_thunk = win32.module_base(module).is_some()
            || matches!(
                normalized.as_str(),
                "kernel32"
                    | "kernelbase"
                    | "ntdll"
                    | "user32"
                    | "gdi32"
                    | "advapi32"
                    | "shell32"
                    | "version"
                    | "dbghelp"
                    | "winmm"
                    | "ws2_32"
                    | "imm32"
                    | "ole32"
                    | "oleaut32"
                    | "comctl32"
                    | "setupapi"
                    | "dwmapi"
                    | "uxtheme"
                    | "winspool"
                    | "comdlg32"
                    | "secur32"
                    | "bcrypt"
                    | "ncrypt"
                    | "crypt32"
                    | "imagehlp"
                    | "psapi"
                    | "powrprof"
                    | "propsys"
                    | "wldap32"
                    | "dnsapi"
                    | "iphlpapi"
                    | "normaliz"
                    | "netapi32"
                    | "shlwapi"
                    | "urlmon"
                    | "wininet"
                    | "winhttp"
                    | "rasapi32"
                    | "tapi32"
                    | "midimap"
                    | "msacm32"
                    | "avifil32"
                    | "vfw32"
                    | "mpr"
                    | "sfc"
                    | "wtsapi32"
                    | "schannel"
                    | "userenv"
                    | "profapi"
                    | "cryptbase"
                    | "sspicli"
                    | "sechost"
                    | "rpcrt4"
                    | "combaseapi"
                    | "umpo"
                    | "dnsapi"
                    | "iphlpapi"
                    | "sensapi"
                    | "hid"
                    | "dxgi"
                    | "d3d11"
                    | "d3d12"
                    | "d3d9"
                    | "d3d10"
            );
        if is_api_set {
            // CRT api-sets keep their own module name so Win32's CRT shim
            // can dispatch them; core api-sets forward to kernel32.
            if normalized.starts_with("api-ms-win-crt") {
                return Ok(self.resolve_import_address(module, &name));
            }
            return Ok(self.resolve_import_address("kernel32.dll", &name));
        }
        if is_system_thunk {
            return Ok(self.resolve_import_address(module, &name));
        }
        // MSVC/UCRT runtime DLLs bundled with games are frequently the wrong
        // architecture (e.g. x86-64 MSVCP140 beside an x86 Game.exe). Those
        // files can never load into the guest, so resolve their imports to
        // host thunks instead of mapping a mismatched image.
        let is_msvc_runtime = normalized.starts_with("msvcp")
            || normalized.starts_with("msvcr")
            || normalized.starts_with("vcruntime")
            || normalized == "msvcrt"
            || normalized == "ucrtbase";
        if is_msvc_runtime {
            return Ok(self.resolve_import_address(module, &name));
        }
        // Media/script/audio subsystems are tracked separately (Phase 9):
        // resolve their imports to thunks instead of mapping the bundled
        // guest DLLs and cascading through their whole dependency trees.
        if matches!(
            nexarch_windows::glcompat::classify_module(module),
            nexarch_windows::glcompat::GlModuleClass::TrackedSeparately(_)
        ) {
            return Ok(self.resolve_import_address(module, &name));
        }
        self.ensure_module(module, mem, win32)?;
        self.resolve_export_chain(module, symbol, mem, win32)
    }

    fn ensure_module(
        &mut self,
        name: &str,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        if let Some(module) = self.find(name) {
            return Ok(module.base);
        }
        let path = self
            .module_path(name, win32)
            .ok_or_else(|| NexError::UnresolvedImport(format!("module {name}")))?;
        // A module already loaded from this host file under another name
        // (for example loaded directly from the override file) satisfies
        // the import under the requested name; do not map a second copy.
        if let Some((base, canonical)) = self
            .modules
            .iter()
            .find(|m| same_path(Path::new(&m.path), &path))
            .map(|m| (m.base, dll::normalize_name(&m.name)))
        {
            self.aliases.insert(dll::normalize_name(name), canonical);
            return Ok(base);
        }
        let bytes = std::fs::read(&path)?;
        self.load_named(name, &path.to_string_lossy(), &bytes, mem, win32)
    }

    fn module_path(&self, name: &str, win32: &Win32) -> Option<PathBuf> {
        self.find_library(name, win32, self.load_search_flags)
    }

    /// Resolve `name` to a host file through the Windows DLL search order.
    ///
    /// Overrides win over everything.  Paths with a directory component are
    /// first resolved against the guest current directory through the
    /// sandbox policy (so absolute guest paths and `..` clamp at the drive
    /// root); the remaining search directories are then tried for the same
    /// relative name without ever escaping their own root.
    pub fn find_library(&self, name: &str, win32: &Win32, ex_flags: u32) -> Option<PathBuf> {
        let key = dll::override_key(name);
        if let Some(path) = self.overrides.get(&key) {
            return Some(path.clone());
        }
        if dll::has_path(name) {
            if let Ok(resolved) = win32.files.policy().resolve(name) {
                if resolved.host_path.is_file() {
                    return Some(resolved.host_path);
                }
            }
        }
        let dirs = self.search_directories(win32, ex_flags);
        dll::find_file(name, &dirs)
    }

    /// Host directories searched for `name`, in Windows order.
    ///
    /// Standard order: application directory, system directories, the
    /// `SetDllDirectory` directory, explicitly configured host search paths,
    /// the current directory (removed once `SetDllDirectory` was called),
    /// then `PATH`.
    ///
    /// Restricted order (`LOAD_LIBRARY_SEARCH_*` on the call, or a default
    /// set by `SetDefaultDllDirectories`): only the selected directories -
    /// DLL load directory, application directory, user directories
    /// (`AddDllDirectory`/`SetDllDirectory`), `System32` - and never the
    /// current directory or `PATH`.
    fn search_directories(&self, win32: &Win32, ex_flags: u32) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let call_flags = ex_flags & library::LOAD_LIBRARY_SEARCH_MASK;
        let default_flags = win32.dll_search().default_directories();
        if library::is_restricted_search(call_flags)
            || library::is_restricted_search(default_flags)
        {
            let flags = library::effective_search_flags(if call_flags != 0 {
                call_flags
            } else {
                default_flags
            });
            if flags & library::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR != 0 {
                if let Some(dir) = &self.dll_load_dir {
                    push_dir(&mut dirs, dir.clone());
                }
            }
            if flags & library::LOAD_LIBRARY_SEARCH_APPLICATION_DIR != 0 {
                if let Some(dir) = self.application_directory(win32) {
                    push_dir(&mut dirs, dir);
                }
            }
            if flags & library::LOAD_LIBRARY_SEARCH_USER_DIRS != 0 {
                // `SetDllDirectory`'s directory and every AddDllDirectory
                // entry are the process's user directories.
                if let Some(dir) = win32.dll_search().dll_directory() {
                    if let Some(path) = resolve_guest_dir(win32, dir) {
                        push_dir(&mut dirs, path);
                    }
                }
                for dir in win32.dll_search().user_directories() {
                    if let Some(path) = resolve_guest_dir(win32, dir) {
                        push_dir(&mut dirs, path);
                    }
                }
            }
            if flags & library::LOAD_LIBRARY_SEARCH_SYSTEM32 != 0 {
                for dir in &self.system_dirs {
                    push_dir(&mut dirs, dir.clone());
                }
            }
            return dirs;
        }
        if let Some(dir) = self.application_directory(win32) {
            push_dir(&mut dirs, dir);
        }
        for dir in &self.system_dirs {
            push_dir(&mut dirs, dir.clone());
        }
        if let Some(dir) = win32.dll_search().dll_directory() {
            if let Some(path) = resolve_guest_dir(win32, dir) {
                push_dir(&mut dirs, path);
            }
        }
        // Embedder-configured host directories (game dir, bundled runtime
        // dir, ...) behave like DLL directories.
        for dir in &self.search_paths {
            push_dir(&mut dirs, dir.clone());
        }
        // `SetDllDirectory` removes the current directory from the order.
        if win32.dll_search().dll_directory().is_none() {
            if let Some(path) = resolve_guest_dir(win32, win32.current_directory()) {
                push_dir(&mut dirs, path);
            }
        }
        if let Some(path_env) = win32.env.get("PATH") {
            for entry in path_env.split(';') {
                if let Some(path) = resolve_guest_dir(win32, entry.trim()) {
                    push_dir(&mut dirs, path);
                }
            }
        }
        dirs
    }

    /// Application directory as a host path: the configured one, or the
    /// parent of `Win32::executable_path` resolved through the sandbox.
    fn application_directory(&self, win32: &Win32) -> Option<PathBuf> {
        if let Some(dir) = &self.application_dir {
            return Some(dir.clone());
        }
        let (prefix, mut components) = nexarch_windows::path::split_components(win32.executable_path());
        components.pop();
        let parent = nexarch_windows::path::format_windows(&prefix, &components);
        resolve_guest_dir(win32, &parent)
    }

    /// Resolve `name` through the DLL search order and map it into guest
    /// memory, returning its base address.
    ///
    /// `ex_flags` are the `LoadLibraryEx` flags of the guest call; they are
    /// propagated to the module's dependency resolution.
    pub fn load_library(
        &mut self,
        name: &str,
        ex_flags: u32,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        if let Some(module) = self.find(name) {
            return Ok(module.base);
        }
        let path = self
            .find_library(name, win32, ex_flags)
            .ok_or_else(|| NexError::NotFound(name.to_owned()))?;
        let bytes = std::fs::read(&path)?;
        let load_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map_or_else(|| name.to_owned(), str::to_owned);
        let saved_flags = self.load_search_flags;
        let saved_load_dir = self.dll_load_dir.clone();
        self.load_search_flags = ex_flags;
        self.dll_load_dir = path.parent().map(Path::to_path_buf);
        let result = self.load_bytes(&load_name, &bytes, mem, win32);
        self.load_search_flags = saved_flags;
        self.dll_load_dir = saved_load_dir;
        result
    }

    fn resolve_export_chain(
        &mut self,
        module: &str,
        symbol: &ImportSymbol,
        mem: &mut WindowsMemory,
        win32: &mut Win32,
    ) -> Result<u64> {
        let mut current = dll::normalize_name(module);
        let mut symbol = symbol.clone();
        let mut visited: Vec<(String, String)> = Vec::new();
        let mut hops = 0usize;
        loop {
            let visit_key = (current.clone(), symbol.as_key().to_ascii_lowercase());
            if visited.contains(&visit_key) {
                return Err(NexError::InvalidImage("forwarder cycle detected"));
            }
            visited.push(visit_key);
            let index = self
                .index_for_name(&current)
                .ok_or_else(|| NexError::UnresolvedImport(format!("module {current}")))?;
            let export: Export = match &symbol {
                ImportSymbol::Name(name) => {
                    exports::find_by_name_ci(&self.modules[index].image.exports, name)
                }
                ImportSymbol::Ordinal(ordinal) => {
                    exports::find_by_ordinal(&self.modules[index].image.exports, *ordinal)
                }
            }
            .cloned()
            .ok_or_else(|| NexError::UnresolvedImport(format!("{current}!{}", symbol.as_key())))?;
            let base = self.modules[index].base;
            let Some(forwarder) = export.forwarder else {
                return Ok(base
                    .checked_add(u64::from(export.rva))
                    .ok_or(NexError::InvalidAddress(base))?);
            };
            if hops >= MAX_FORWARDER_HOPS {
                return Err(NexError::InvalidImage("forwarder chain too deep"));
            }
            let (target_module, target) = exports::parse_forwarder(&forwarder)
                .ok_or(NexError::InvalidImage("malformed forwarder string"))?;
            let next_symbol = match target {
                ForwarderSymbol::Name(name) => ImportSymbol::Name(name.to_owned()),
                ForwarderSymbol::Ordinal(ordinal) => ImportSymbol::Ordinal(
                    u16::try_from(ordinal)
                        .map_err(|_| NexError::InvalidImage("forwarder ordinal"))?,
                ),
            };
            hops += 1;
            // A forwarder may land on a host-provided native API.
            let next_key = next_symbol.as_key();
            if resolve_win32(target_module, &next_key).is_some()
                || (dll::is_native(target_module)
                    && matches!(next_symbol, ImportSymbol::Ordinal(_)))
                || win32.proc_address(target_module, &next_key).is_some()
            {
                return Ok(self.resolve_import_address(target_module, &next_key));
            }
            // Phase 9: a forwarder landing on opengl32/glew32 resolves via
            // thunks (or fails precisely), never via a host file search.
            if let Some(verdict) = crate::cocos2d::classify_gl_import(target_module, &next_key) {
                return match verdict {
                    crate::cocos2d::GlImportVerdict::Thunk => {
                        Ok(self.resolve_import_address(target_module, &next_key))
                    }
                    crate::cocos2d::GlImportVerdict::Reject(diagnostic) => {
                        Err(diagnostic.to_nex_error())
                    }
                };
            }
            current = dll::normalize_name(target_module);
            symbol = next_symbol;
            if self.index_for_name(&current).is_none() {
                self.ensure_module(target_module, mem, win32)?;
            }
        }
    }

    fn index_for_name(&self, name: &str) -> Option<usize> {
        let module = self.find(name)?;
        let base = module.base;
        self.modules.iter().position(|m| m.base == base)
    }

    fn index_for_base(&self, base: u64) -> Result<usize> {
        self.modules
            .iter()
            .position(|m| m.base == base)
            .ok_or(NexError::InvalidAddress(base))
    }
}

/// True when two paths name the same file: literal component equality, or
/// canonical equality when both exist (relative vs absolute spellings).
fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Append `dir` to a search list unless it is empty or already present.
fn push_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

/// Resolve a guest directory to an existing host directory through the
/// sandbox policy (denied or missing paths are skipped).
fn resolve_guest_dir(win32: &Win32, dir: &str) -> Option<PathBuf> {
    if dir.trim().is_empty() {
        return None;
    }
    let resolved = win32.files.policy().resolve(dir).ok()?;
    resolved.host_path.is_dir().then_some(resolved.host_path)
}

fn protection_for(section: &Section) -> Protect {
    let execute = section.characteristics & Section::MEM_EXECUTE != 0;
    let write = section.characteristics & Section::MEM_WRITE != 0;
    let read = section.characteristics & Section::MEM_READ != 0;
    match (execute, write, read) {
        (true, true, _) => Protect::ReadWriteExecute,
        (true, false, _) => Protect::ReadExecute,
        (false, true, _) => Protect::ReadWrite,
        (false, false, true) => Protect::Read,
        (false, false, false) => Protect::None,
    }
}
