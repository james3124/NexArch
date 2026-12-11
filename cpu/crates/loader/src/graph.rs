//! Dependency-graph reporting for loaded (or statically analysed) modules.
//!
//! [`Loader::dependency_graph`](crate::Loader::dependency_graph) builds a
//! [`DependencyGraph`] from the loader's current state: one node per loaded
//! guest module, one edge per import descriptor (standard and delay-load,
//! in descriptor order), an entry for every symbol that cannot be resolved,
//! and the forwarder path of every forwarded symbol that was followed.
//!
//! Load order in the graph is deterministic: a topological order with
//! dependencies before dependents, ties (and cycles, broken at the earliest
//! registered module) resolved by registration order. The same inputs
//! always produce the same graph.
//!
//! Native Win32 symbols known to [`nexarch_windows::resolve`] count as
//! resolved; the graph builder is pure (it never loads files), so a symbol
//! from a host-registered native module that is not a built-in is reported
//! as unresolved unless a guest module of that name is loaded.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use nexarch_windows::resolve as resolve_win32;

use crate::dll;
use crate::exports::{self, Export, ForwarderSymbol, MAX_FORWARDER_HOPS};
use crate::imports::{self, BoundImport, ImportSymbol};
use crate::loader::LoadedModule;
use crate::pe::PeImage;

/// How an import descriptor reaches its symbols.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImportKind {
    /// Standard import directory.
    Standard,
    /// Delay-load import directory.
    DelayLoad,
}

/// Why a symbol has no resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnresolvedReason {
    /// The requested module is not loaded (and not a known native module).
    MissingModule,
    /// The module is loaded but exports no such name/ordinal.
    MissingSymbol,
    /// A forwarder chain revisits the same module+symbol.
    ForwarderCycle,
    /// A forwarder chain exceeds the hop limit.
    ForwarderTooDeep,
    /// A forwarder string cannot be parsed.
    MalformedForwarder,
    /// The import table itself could not be decoded.
    InvalidImportTable,
}

impl UnresolvedReason {
    /// Short stable label for reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingModule => "missing module",
            Self::MissingSymbol => "missing symbol",
            Self::ForwarderCycle => "forwarder cycle",
            Self::ForwarderTooDeep => "forwarder too deep",
            Self::MalformedForwarder => "malformed forwarder",
            Self::InvalidImportTable => "invalid import table",
        }
    }
}

/// One import descriptor's worth of edges from a module to a requested module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencyEdge {
    /// Normalised name of the importing module.
    pub from_module: String,
    /// Normalised requested module name (no directory, no `.dll`).
    pub to_module: String,
    /// Module name exactly as spelled in the import descriptor.
    pub requested_module: String,
    /// Standard or delay-load.
    pub kind: ImportKind,
    /// Imported symbol keys (`#N` for ordinals) in thunk order.
    pub symbols: Vec<String>,
    /// Whether the target module is a loaded guest module.
    pub target_loaded: bool,
    /// Whether the target is provided by the host Win32 shim.
    pub is_native: bool,
    /// Whether every symbol on this edge resolved (vacuously true when the
    /// descriptor imports nothing and the target exists/is native).
    pub resolved: bool,
}

/// One symbol that could not be resolved, with the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedSymbol {
    /// Normalised name of the importing module.
    pub module: String,
    /// Target module exactly as spelled in the import descriptor.
    pub requested_module: String,
    /// Normalised requested module name.
    pub target_module: String,
    /// Imported symbol key (`#N` for ordinals).
    pub symbol: String,
    /// Standard or delay-load import.
    pub kind: ImportKind,
    /// Why resolution failed.
    pub reason: UnresolvedReason,
}

/// Outcome of following a forwarder chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForwarderStatus {
    /// Chain ends at a real export in a guest module.
    Resolved,
    /// Chain ends at a host-provided native API.
    Native,
    /// A hop names a module that is not loaded.
    MissingModule,
    /// A hop names a symbol the module does not export.
    MissingSymbol,
    /// Chain revisits a module+symbol.
    Cycle,
    /// Chain exceeds [`MAX_FORWARDER_HOPS`] hops.
    TooDeep,
    /// A forwarder string is malformed.
    Malformed,
}

/// One hop of a forwarder chain: an export that forwards elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwarderStep {
    /// Normalised module exporting the forwarder.
    pub module: String,
    /// Symbol key (`#N` for ordinals) of the forwarding export.
    pub symbol: String,
    /// The raw forwarder string (`DLL.Function` / `DLL.#12`).
    pub forwarder: String,
}

/// The full path taken while resolving one forwarded symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwarderPath {
    /// Normalised module where resolution started.
    pub module: String,
    /// Symbol key resolution started from.
    pub symbol: String,
    /// Forwarder hops in order (empty when the start symbol is direct).
    pub steps: Vec<ForwarderStep>,
    /// How the chain ended.
    pub status: ForwarderStatus,
    /// Normalised terminal module, when one was reached.
    pub terminal_module: Option<String>,
    /// Terminal symbol key, when one was reached.
    pub terminal_symbol: Option<String>,
}

/// One module in a [`DependencyGraph`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleNode {
    /// Normalised canonical module name.
    pub name: String,
    /// Host path the module was loaded from (or the analysed image's path).
    pub path: String,
    /// Guest base address (0 for a purely static analysis node).
    pub base: u64,
    /// Mapped size.
    pub size: u64,
    /// True for host-provided modules (none are synthesised today; native
    /// dependencies appear as edges instead).
    pub is_native: bool,
    /// Import edges in descriptor order (standard, then delay-load).
    pub dependencies: Vec<DependencyEdge>,
    /// Bound-import records declared by this module.
    pub bound_imports: Vec<BoundImport>,
    /// Number of exports (named and ordinal-only).
    pub export_count: usize,
    /// Number of exports that are forwarders.
    pub forwarder_count: usize,
}

/// A complete dependency report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DependencyGraph {
    /// Modules in deterministic load order (dependencies first).
    pub modules: Vec<ModuleNode>,
    /// Normalised module names in the same load order as [`Self::modules`].
    pub load_order: Vec<String>,
    /// Every symbol that could not be resolved, in deterministic order.
    pub unresolved: Vec<UnresolvedSymbol>,
    /// Every forwarder path followed (from imports and from exports),
    /// deduplicated by start module+symbol.
    pub forwarder_paths: Vec<ForwarderPath>,
}

impl DependencyGraph {
    /// The node for a module name (case-insensitive), if present.
    #[must_use]
    pub fn module(&self, name: &str) -> Option<&ModuleNode> {
        let wanted = dll::normalize_name(name);
        self.modules
            .iter()
            .find(|m| dll::normalize_name(&m.name) == wanted)
    }

    /// Whether any module in the graph is named (case-insensitively).
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.module(name).is_some()
    }

    /// True when no symbol is unresolved.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unresolved.is_empty()
    }
}

/// Context for target lookups while building a graph.
struct Ctx<'a> {
    modules: &'a [LoadedModule],
    aliases: &'a BTreeMap<String, String>,
}

impl<'a> Ctx<'a> {
    fn find_loaded(&self, requested: &str) -> Option<&'a LoadedModule> {
        let wanted = dll::normalize_name(requested);
        if let Some(m) = self
            .modules
            .iter()
            .find(|m| dll::normalize_name(&m.name) == wanted)
        {
            return Some(m);
        }
        // One alias hop (aliases are stored normalised -> normalised and
        // are kept acyclic by the loader).
        let canonical = self.aliases.get(&wanted)?;
        self.modules
            .iter()
            .find(|m| dll::normalize_name(&m.name) == *canonical)
    }
}

/// Build a graph from loaded modules (no alias knowledge).
#[must_use]
pub fn build_graph(modules: &[LoadedModule]) -> DependencyGraph {
    let aliases = BTreeMap::new();
    build(modules, &aliases, None)
}

/// Build a graph rooted at an extra (possibly not-yet-loaded) image.
///
/// If a loaded module already carries the image's name it is used as the
/// root instead of duplicating it.
#[must_use]
pub fn analyze_image(
    image: &PeImage,
    name: &str,
    path: &str,
    modules: &[LoadedModule],
) -> DependencyGraph {
    let aliases = BTreeMap::new();
    build(modules, &aliases, Some((image, name, path)))
}

pub(crate) fn build_with_aliases(
    modules: &[LoadedModule],
    aliases: &HashMap<String, String>,
    root: Option<(&PeImage, &str, &str)>,
) -> DependencyGraph {
    let aliases: BTreeMap<String, String> = aliases
        .iter()
        .map(|(k, v)| (dll::normalize_name(k), dll::normalize_name(v)))
        .collect();
    build(modules, &aliases, root)
}

struct RawNode<'i> {
    name: String,
    path: String,
    base: u64,
    size: u64,
    image: &'i PeImage,
}

fn build(
    modules: &[LoadedModule],
    aliases: &BTreeMap<String, String>,
    root: Option<(&PeImage, &str, &str)>,
) -> DependencyGraph {
    let ctx = Ctx { modules, aliases };

    // Assemble the node set: loaded modules plus an optional static root
    // that is not among them.
    let mut raw: Vec<RawNode<'_>> = Vec::new();
    for m in modules {
        raw.push(RawNode {
            name: dll::normalize_name(&m.name),
            path: m.path.clone(),
            base: m.base,
            size: m.size,
            image: &m.image,
        });
    }
    if let Some((image, name, path)) = root {
        let norm = dll::normalize_name(name);
        if ctx.find_loaded(name).is_none() {
            raw.push(RawNode {
                name: norm,
                path: path.to_owned(),
                base: 0,
                size: u64::from(image.size_of_image),
                image,
            });
        }
    }

    let load_order = {
        let named_images: Vec<(String, &PeImage)> =
            raw.iter().map(|n| (n.name.clone(), n.image)).collect();
        compute_load_order(&named_images, &ctx)
    };
    let order_index: HashMap<String, usize> = load_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i))
        .collect();

    let mut nodes: Vec<ModuleNode> = Vec::with_capacity(raw.len());
    let mut unresolved: Vec<UnresolvedSymbol> = Vec::new();
    let mut paths: Vec<ForwarderPath> = Vec::new();
    let mut path_keys: BTreeSet<(String, String)> = BTreeSet::new();

    // Deterministic processing in load order.
    let mut ordered: Vec<&RawNode<'_>> = raw.iter().collect();
    ordered.sort_by_key(|n| order_index.get(&n.name).copied().unwrap_or(usize::MAX));

    for node in &ordered {
        let mut deps: Vec<DependencyEdge> = Vec::new();
        let descriptors: Vec<(&crate::imports::ImportDescriptor, ImportKind)> = node
            .image
            .imports
            .iter()
            .map(|d| (d, ImportKind::Standard))
            .chain(
                node.image
                    .delay_imports()
                    .iter()
                    .map(|d| (d, ImportKind::DelayLoad)),
            )
            .collect();
        for (desc, kind) in descriptors {
            let target_norm = dll::normalize_name(&desc.module);
            let loaded = ctx.find_loaded(&desc.module);
            let canonical_to =
                loaded.map_or_else(|| target_norm.clone(), |m| dll::normalize_name(&m.name));
            let (thunks, thunk_err) = match imports::parse_thunks(node.image, desc) {
                Ok(t) => (t, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            if let Some(_err) = thunk_err {
                unresolved.push(UnresolvedSymbol {
                    module: node.name.clone(),
                    requested_module: desc.module.clone(),
                    target_module: target_norm,
                    symbol: "*".to_owned(),
                    kind,
                    reason: UnresolvedReason::InvalidImportTable,
                });
                deps.push(DependencyEdge {
                    from_module: node.name.clone(),
                    to_module: canonical_to,
                    requested_module: desc.module.clone(),
                    kind,
                    symbols: Vec::new(),
                    target_loaded: loaded.is_some(),
                    is_native: false,
                    resolved: false,
                });
                continue;
            }
            let mut symbols: Vec<String> = Vec::new();
            let mut is_native_edge = false;
            let mut all_resolved = true;
            for thunk in &thunks {
                let key = thunk.symbol.as_key();
                symbols.push(key.clone());
                let outcome = resolve_import_symbol(&ctx, &desc.module, &thunk.symbol);
                match outcome {
                    Resolution::Native => {
                        is_native_edge = true;
                    }
                    Resolution::Resolved { path } => {
                        if let Some(p) = path {
                            push_path(&mut paths, &mut path_keys, p);
                        }
                    }
                    Resolution::Unresolved { reason, path } => {
                        all_resolved = false;
                        if let Some(p) = path {
                            push_path(&mut paths, &mut path_keys, p);
                        }
                        unresolved.push(UnresolvedSymbol {
                            module: node.name.clone(),
                            requested_module: desc.module.clone(),
                            target_module: target_norm.clone(),
                            symbol: key,
                            kind,
                            reason,
                        });
                    }
                }
            }
            if loaded.is_none() && !is_native_edge && !symbols.is_empty() {
                all_resolved = false;
            }
            deps.push(DependencyEdge {
                from_module: node.name.clone(),
                to_module: canonical_to,
                requested_module: desc.module.clone(),
                kind,
                symbols,
                target_loaded: loaded.is_some(),
                is_native: is_native_edge,
                resolved: all_resolved,
            });
        }

        // Forwarder paths for this module's own forwarded exports.
        for export in &node.image.exports {
            if export.forwarder.is_none() {
                continue;
            }
            let start_symbol = if export.name.is_empty() {
                ImportSymbol::Ordinal(export.ordinal)
            } else {
                ImportSymbol::Name(export.name.clone())
            };
            let path = follow_chain(&ctx, &node.name, &start_symbol);
            push_path(&mut paths, &mut path_keys, path);
        }

        nodes.push(ModuleNode {
            name: node.name.clone(),
            path: node.path.clone(),
            base: node.base,
            size: node.size,
            is_native: false,
            dependencies: deps,
            bound_imports: node.image.bound_imports.clone(),
            export_count: node.image.exports.len(),
            forwarder_count: node
                .image
                .exports
                .iter()
                .filter(|e| e.forwarder.is_some())
                .count(),
        });
    }

    DependencyGraph {
        modules: nodes,
        load_order: load_order.clone(),
        unresolved,
        forwarder_paths: paths,
    }
}

fn push_path(
    paths: &mut Vec<ForwarderPath>,
    keys: &mut BTreeSet<(String, String)>,
    path: ForwarderPath,
) {
    let key = (path.module.clone(), path.symbol.to_ascii_lowercase());
    if keys.insert(key) {
        paths.push(path);
    }
}

enum Resolution {
    Native,
    Resolved {
        path: Option<ForwarderPath>,
    },
    Unresolved {
        reason: UnresolvedReason,
        path: Option<ForwarderPath>,
    },
}

fn symbol_from_forwarder(target: ForwarderSymbol<'_>) -> Option<ImportSymbol> {
    match target {
        ForwarderSymbol::Name(name) => Some(ImportSymbol::Name(name.to_owned())),
        ForwarderSymbol::Ordinal(ordinal) => u16::try_from(ordinal).ok().map(ImportSymbol::Ordinal),
    }
}

fn is_native_symbol(module: &str, symbol: &ImportSymbol) -> bool {
    let key = symbol.as_key();
    resolve_win32(module, &key).is_some()
        || (dll::is_native(module) && matches!(symbol, ImportSymbol::Ordinal(_)))
}

fn resolve_import_symbol(
    ctx: &Ctx<'_>,
    requested_module: &str,
    symbol: &ImportSymbol,
) -> Resolution {
    if is_native_symbol(requested_module, symbol) {
        return Resolution::Native;
    }
    let Some(loaded) = ctx.find_loaded(requested_module) else {
        return Resolution::Unresolved {
            reason: UnresolvedReason::MissingModule,
            path: None,
        };
    };
    let start_module = dll::normalize_name(&loaded.name);
    let export = find_export(&loaded.image.exports, symbol);
    let Some(export) = export else {
        return Resolution::Unresolved {
            reason: UnresolvedReason::MissingSymbol,
            path: None,
        };
    };
    if export.forwarder.is_none() {
        return Resolution::Resolved { path: None };
    }
    let path = follow_chain(ctx, &start_module, symbol);
    match path.status {
        ForwarderStatus::Resolved | ForwarderStatus::Native => {
            Resolution::Resolved { path: Some(path) }
        }
        ForwarderStatus::MissingModule => Resolution::Unresolved {
            reason: UnresolvedReason::MissingModule,
            path: Some(path),
        },
        ForwarderStatus::MissingSymbol => Resolution::Unresolved {
            reason: UnresolvedReason::MissingSymbol,
            path: Some(path),
        },
        ForwarderStatus::Cycle => Resolution::Unresolved {
            reason: UnresolvedReason::ForwarderCycle,
            path: Some(path),
        },
        ForwarderStatus::TooDeep => Resolution::Unresolved {
            reason: UnresolvedReason::ForwarderTooDeep,
            path: Some(path),
        },
        ForwarderStatus::Malformed => Resolution::Unresolved {
            reason: UnresolvedReason::MalformedForwarder,
            path: Some(path),
        },
    }
}

fn find_export<'a>(exports: &'a [Export], symbol: &ImportSymbol) -> Option<&'a Export> {
    match symbol {
        ImportSymbol::Name(name) => exports::find_by_name_ci(exports, name),
        ImportSymbol::Ordinal(ordinal) => exports::find_by_ordinal(exports, *ordinal),
    }
}

/// Follow a forwarder chain starting at `(start_module, start_symbol)`.
///
/// At most [`MAX_FORWARDER_HOPS`] forwarder transitions are followed; a
/// repeated module+symbol is a cycle. Both conditions are reported in the
/// returned path rather than looping or recursing.
fn follow_chain(ctx: &Ctx<'_>, start_module: &str, start_symbol: &ImportSymbol) -> ForwarderPath {
    let mut path = ForwarderPath {
        module: dll::normalize_name(start_module),
        symbol: start_symbol.as_key(),
        steps: Vec::new(),
        status: ForwarderStatus::Resolved,
        terminal_module: None,
        terminal_symbol: None,
    };
    let mut current_module = path.module.clone();
    let mut current_symbol = start_symbol.clone();
    let mut visited: Vec<(String, String)> = Vec::new();
    loop {
        let visit_key = (
            current_module.clone(),
            current_symbol.as_key().to_ascii_lowercase(),
        );
        if visited.contains(&visit_key) {
            path.status = ForwarderStatus::Cycle;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        }
        visited.push(visit_key);
        let Some(loaded) = ctx.find_loaded(&current_module) else {
            path.status = ForwarderStatus::MissingModule;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        };
        let Some(export) = find_export(&loaded.image.exports, &current_symbol) else {
            path.status = ForwarderStatus::MissingSymbol;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        };
        let Some(forwarder) = &export.forwarder else {
            path.status = ForwarderStatus::Resolved;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        };
        if path.steps.len() >= MAX_FORWARDER_HOPS {
            path.status = ForwarderStatus::TooDeep;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        }
        let Some((target_module, target)) = exports::parse_forwarder(forwarder) else {
            path.status = ForwarderStatus::Malformed;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        };
        let Some(next_symbol) = symbol_from_forwarder(target) else {
            path.status = ForwarderStatus::Malformed;
            path.terminal_module = Some(current_module);
            path.terminal_symbol = Some(current_symbol.as_key());
            return path;
        };
        path.steps.push(ForwarderStep {
            module: current_module.clone(),
            symbol: current_symbol.as_key(),
            forwarder: forwarder.clone(),
        });
        if is_native_symbol(target_module, &next_symbol) {
            path.status = ForwarderStatus::Native;
            path.terminal_module = Some(dll::normalize_name(target_module));
            path.terminal_symbol = Some(next_symbol.as_key());
            return path;
        }
        current_module = dll::normalize_name(target_module);
        current_symbol = next_symbol;
    }
}

/// Deterministic topological order: dependencies before dependents, ties
/// broken by the order `names` were registered in. Cycles are broken by
/// emitting the earliest-registered remaining module.
fn compute_load_order(named_images: &[(String, &PeImage)], ctx: &Ctx<'_>) -> Vec<String> {
    let names: Vec<String> = named_images.iter().map(|(n, _)| n.clone()).collect();
    // Dependency sets among the known modules only, taken from each
    // node's own image (so a static root's imports count too).
    let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, image) in named_images {
        let mut list: Vec<String> = Vec::new();
        for desc in image.imports.iter().chain(image.delay_imports()) {
            if let Some(target) = ctx.find_loaded(&desc.module) {
                let canon = dll::normalize_name(&target.name);
                if canon != *name && names.contains(&canon) && !list.contains(&canon) {
                    list.push(canon);
                }
            } else if names
                .iter()
                .any(|n| n == &dll::normalize_name(&desc.module))
            {
                // Target is the static root itself.
                let canon = dll::normalize_name(&desc.module);
                if canon != *name && !list.contains(&canon) {
                    list.push(canon);
                }
            }
        }
        deps.insert(name.clone(), list);
    }
    let mut remaining: Vec<String> = names.clone();
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    let mut order: Vec<String> = Vec::with_capacity(names.len());
    while !remaining.is_empty() {
        let next = remaining
            .iter()
            .position(|name| {
                deps.get(name)
                    .is_some_and(|ds| ds.iter().all(|d| emitted.contains(d)))
            })
            .unwrap_or(0);
        let name = remaining.remove(next);
        emitted.insert(name.clone());
        order.push(name);
    }
    order
}
