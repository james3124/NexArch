//! Unified, generational resource ownership for WP3.2 (Milestone 3).
//!
//! [`ResourceManager`] owns every CPU-side guest resource: vertex / index /
//! constant / staging buffers ([`crate::buffers`]), sampled textures and
//! samplers ([`crate::textures`]), and render-target / depth-stencil images
//! ([`crate::framebuffer`]). Each kind lives in its own
//! `gfx_core::HandleArena`, so a handle packs exactly like an engine handle
//! (`index` low 32 bits, `generation` high 32 bits) and a stale handle fails
//! lookup instead of aliasing a recycled slot.
//!
//! # Invariants enforced here and in the per-kind modules
//!
//! * Creation validates size, kind/usage combination, format and byte length
//!   *before* mutating anything; a rejected call leaves the manager untouched.
//! * A bound or mapped resource cannot be destroyed, resized or transitioned.
//! * Updates and copies are range-checked; there is no silent truncation.
//! * Budget accounting is computed from the live arenas, so it cannot drift
//!   from reality after insertions, updates, resizes or destruction.
//!
//! Buffer/texture/render-target operations that need a `&mut ResourceManager`
//! live in the module that defines the resource type (e.g. buffer operations
//! in [`crate::buffers`]); `impl ResourceManager` blocks are spread across
//! those modules deliberately so each resource family's rules sit next to its
//! type definition.

use std::collections::BTreeMap;

use gfx_core::{HandleArena, SurfaceFormat};
use gfx_tex::Format;
use nexarch_common::{NexError, Result};

use crate::buffers::{Buffer, BufferHandle, BufferKind, IndexFormat};
use crate::framebuffer::{
    DepthStencilHandle, DepthStencilResource, RenderTargetHandle, RenderTargetResource,
};
use crate::textures::{ManagedTexture, Sampler, SamplerHandle, TextureHandle};

/// Lifecycle / binding state of a resource that the renderer may touch.
///
/// Transitions are explicit: `transition_*` requires the caller to name the
/// expected current state, so a sequence that drifts from the assumed state
/// fails loudly instead of rendering from the wrong image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceState {
    /// Usable as a sampled texture / shader resource.
    ShaderResource,
    /// Usable as a render target.
    RenderTarget,
    /// Depth buffer readable and writable.
    DepthWrite,
    /// Depth buffer readable only.
    DepthRead,
    /// Source of a staging copy (CPU readable after a map-read).
    CopySource,
    /// Destination of a staging copy.
    CopyDestination,
    /// Back-buffer / presentable image.
    Present,
    /// Initial / any-purpose state (D3D12 `COMMON` analogue).
    Common,
}

impl ResourceState {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ShaderResource => "shader-resource",
            Self::RenderTarget => "render-target",
            Self::DepthWrite => "depth-write",
            Self::DepthRead => "depth-read",
            Self::CopySource => "copy-source",
            Self::CopyDestination => "copy-destination",
            Self::Present => "present",
            Self::Common => "common",
        }
    }
}

/// Coarse resource family, used in unified metadata and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    Buffer(BufferKind),
    Texture,
    Sampler,
    RenderTarget,
    DepthStencil,
}

impl ResourceKind {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Buffer(BufferKind::Vertex) => "vertex-buffer",
            Self::Buffer(BufferKind::Index) => "index-buffer",
            Self::Buffer(BufferKind::Constant) => "constant-buffer",
            Self::Buffer(BufferKind::Staging) => "staging-buffer",
            Self::Texture => "texture",
            Self::Sampler => "sampler",
            Self::RenderTarget => "render-target",
            Self::DepthStencil => "depth-stencil",
        }
    }
}

/// Format side of [`ResourceMetadata`]: enough to describe a resource without
/// borrowing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceFormat {
    VertexBuffer { stride: usize },
    IndexBuffer { format: IndexFormat },
    ConstantBuffer,
    StagingBuffer,
    Texture(Format),
    RenderTarget(SurfaceFormat),
    DepthStencil(crate::framebuffer::DepthFormat),
    Sampler,
}

impl ResourceFormat {
    /// Stable, human-readable format name for logs and diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::VertexBuffer { .. } => "vertex",
            Self::IndexBuffer { format } => format.name(),
            Self::ConstantBuffer => "constant",
            Self::StagingBuffer => "staging",
            Self::Texture(Format::Rgba8) => "rgba8",
            Self::Texture(Format::Rgb565) => "rgb565",
            Self::Texture(Format::R8) => "r8",
            Self::Texture(Format::Bc1) => "bc1",
            Self::RenderTarget(SurfaceFormat::Rgba8888) => "rgba8888-surface",
            Self::RenderTarget(SurfaceFormat::Rgb565) => "rgb565-surface",
            Self::DepthStencil(f) => f.name(),
            Self::Sampler => "sampler",
        }
    }
}

/// Unified metadata snapshot for any managed resource. `generation` mirrors
/// the generational-handle generation, so a caller holding a stale handle can
/// be told exactly which incarnation of a slot it named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceMetadata {
    pub kind: ResourceKind,
    pub index: u32,
    pub generation: u32,
    /// Accounted bytes: buffer length, total texture level bytes, or
    /// render-target / depth-stencil image size.
    pub size_bytes: usize,
    pub width: u32,
    pub height: u32,
    pub format: ResourceFormat,
    /// Content version: starts at 1, increments on every accepted
    /// update / copy-into / upload / resize / clear.
    pub version: u64,
    pub state: ResourceState,
}

/// A type-erased handle into [`ResourceManager`], for call sites that track
/// heterogeneous resources together (telemetry, destruction lists, tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceHandle {
    Buffer(BufferHandle),
    Texture(TextureHandle),
    Sampler(SamplerHandle),
    RenderTarget(RenderTargetHandle),
    DepthStencil(DepthStencilHandle),
}

impl ResourceHandle {
    /// Coarse family name. For the exact buffer kind (vertex/index/…), use
    /// [`ResourceManager::metadata`], which reads the live resource.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Buffer(_) => "buffer",
            Self::Texture(_) => "texture",
            Self::Sampler(_) => "sampler",
            Self::RenderTarget(_) => "render-target",
            Self::DepthStencil(_) => "depth-stencil",
        }
    }

    #[must_use]
    pub const fn index(self) -> u32 {
        match self {
            Self::Buffer(h) => h.index(),
            Self::Texture(h) => h.index(),
            Self::Sampler(h) => h.index(),
            Self::RenderTarget(h) => h.index(),
            Self::DepthStencil(h) => h.index(),
        }
    }

    #[must_use]
    pub const fn generation(self) -> u32 {
        match self {
            Self::Buffer(h) => h.generation(),
            Self::Texture(h) => h.generation(),
            Self::Sampler(h) => h.generation(),
            Self::RenderTarget(h) => h.generation(),
            Self::DepthStencil(h) => h.generation(),
        }
    }

    /// Arena-local packed handle (same packing as `gfx_core::Handle`).
    /// Note the packing collides across arenas; use the typed variant (or
    /// [`ResourceHandle::kind`]) to interpret it.
    #[must_use]
    pub const fn to_raw(self) -> u64 {
        match self {
            Self::Buffer(h) => h.to_raw(),
            Self::Texture(h) => h.to_raw(),
            Self::Sampler(h) => h.to_raw(),
            Self::RenderTarget(h) => h.to_raw(),
            Self::DepthStencil(h) => h.to_raw(),
        }
    }
}

/// Vertex-buffer binding recorded by `bind_vertex_buffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBufferBinding {
    pub buffer: BufferHandle,
    pub offset: usize,
    pub stride: usize,
}

/// Index-buffer binding recorded by `bind_index_buffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexBufferBinding {
    pub buffer: BufferHandle,
    pub offset: usize,
    pub format: IndexFormat,
}

/// Constant-buffer binding recorded by `bind_constant_buffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstantBufferBinding {
    pub buffer: BufferHandle,
    pub offset: usize,
    pub byte_len: usize,
}

/// Texture + optional sampler binding recorded by `bind_texture`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureBinding {
    pub texture: TextureHandle,
    pub sampler: Option<SamplerHandle>,
}

/// Every slot binding currently recorded. Bound resources are protected from
/// destruction / resize / transition until unbound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindingState {
    pub vertex_buffers: BTreeMap<u32, VertexBufferBinding>,
    pub index_buffer: Option<IndexBufferBinding>,
    pub constant_buffers: BTreeMap<u32, ConstantBufferBinding>,
    pub textures: BTreeMap<u32, TextureBinding>,
    pub render_target: Option<RenderTargetHandle>,
    pub depth_stencil: Option<DepthStencilHandle>,
}

impl BindingState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            vertex_buffers: BTreeMap::new(),
            index_buffer: None,
            constant_buffers: BTreeMap::new(),
            textures: BTreeMap::new(),
            render_target: None,
            depth_stencil: None,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.vertex_buffers.is_empty()
            && self.index_buffer.is_none()
            && self.constant_buffers.is_empty()
            && self.textures.is_empty()
            && self.render_target.is_none()
            && self.depth_stencil.is_none()
    }

    pub(crate) fn buffer_is_bound(&self, handle: BufferHandle) -> bool {
        self.vertex_buffers.values().any(|b| b.buffer == handle)
            || self.index_buffer.is_some_and(|b| b.buffer == handle)
            || self.constant_buffers.values().any(|b| b.buffer == handle)
    }

    pub(crate) fn texture_is_bound(&self, handle: TextureHandle) -> bool {
        self.textures.values().any(|b| b.texture == handle)
    }

    pub(crate) fn sampler_is_bound(&self, handle: SamplerHandle) -> bool {
        self.textures.values().any(|b| b.sampler == Some(handle))
    }
}

/// Point-in-time budget usage. Usage is always derived from the live arenas,
/// so destroy/resize/update can never desynchronise it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceBudgetSnapshot {
    pub buffer_budget: usize,
    pub texture_budget: usize,
    pub buffer_bytes: usize,
    pub texture_bytes: usize,
    pub render_target_bytes: usize,
    pub depth_stencil_bytes: usize,
    /// Bytes charged against the texture budget: managed textures plus
    /// render-target and depth-stencil images.
    pub texture_budget_bytes: usize,
    pub total_bytes: usize,
    pub buffer_count: usize,
    pub texture_count: usize,
    pub sampler_count: usize,
    pub render_target_count: usize,
    pub depth_stencil_count: usize,
}

impl ResourceBudgetSnapshot {
    #[must_use]
    pub const fn buffer_free(&self) -> usize {
        self.buffer_budget.saturating_sub(self.buffer_bytes)
    }

    #[must_use]
    pub const fn texture_free(&self) -> usize {
        self.texture_budget
            .saturating_sub(self.texture_budget_bytes)
    }
}

/// Default buffer budget when a caller does not pick one.
pub const DEFAULT_BUFFER_BUDGET: usize = 64 << 20;
/// Default texture budget (mirrors the Q3 tier texture budget).
pub const DEFAULT_TEXTURE_BUDGET: usize = 32 << 20;

/// Owns all managed WP3.2 resources plus their bindings and budgets.
pub struct ResourceManager {
    pub(crate) buffers: HandleArena<Buffer>,
    pub(crate) textures: HandleArena<ManagedTexture>,
    pub(crate) samplers: HandleArena<Sampler>,
    pub(crate) render_targets: HandleArena<RenderTargetResource>,
    pub(crate) depth_stencils: HandleArena<DepthStencilResource>,
    pub(crate) buffer_budget: usize,
    pub(crate) texture_budget: usize,
    pub(crate) bindings: BindingState,
}

impl Default for ResourceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_budgets(DEFAULT_BUFFER_BUDGET, DEFAULT_TEXTURE_BUDGET)
    }

    /// Budgets are in bytes. A zero budget rejects every allocation that
    /// charges against it; render targets / depth-stencil images charge
    /// against the texture budget.
    #[must_use]
    pub fn with_budgets(buffer_budget: usize, texture_budget: usize) -> Self {
        Self {
            buffers: HandleArena::new(),
            textures: HandleArena::new(),
            samplers: HandleArena::new(),
            render_targets: HandleArena::new(),
            depth_stencils: HandleArena::new(),
            buffer_budget,
            texture_budget,
            bindings: BindingState::new(),
        }
    }

    #[must_use]
    pub const fn buffer_budget(&self) -> usize {
        self.buffer_budget
    }

    #[must_use]
    pub const fn texture_budget(&self) -> usize {
        self.texture_budget
    }

    /// Lower/raise the buffer budget. Refused (leaving the old budget in
    /// place) when live usage already exceeds the new budget.
    pub fn set_buffer_budget(&mut self, budget: usize) -> Result<()> {
        let used = self.used_buffer_bytes();
        if used > budget {
            return Err(budget_error("buffer", used, budget));
        }
        self.buffer_budget = budget;
        Ok(())
    }

    /// Lower/raise the texture budget (managed textures + RT + DS images).
    pub fn set_texture_budget(&mut self, budget: usize) -> Result<()> {
        let used = self.texture_budget_bytes();
        if used > budget {
            return Err(budget_error("texture", used, budget));
        }
        self.texture_budget = budget;
        Ok(())
    }

    /// Live buffer bytes, computed from the arena (cannot drift).
    #[must_use]
    pub fn used_buffer_bytes(&self) -> usize {
        self.buffers.iter().map(|(_, b)| b.size_bytes()).sum()
    }

    /// Live managed-texture bytes (render targets are reported separately).
    #[must_use]
    pub fn used_texture_bytes(&self) -> usize {
        self.textures.iter().map(|(_, t)| t.bytes()).sum()
    }

    #[must_use]
    pub fn used_render_target_bytes(&self) -> usize {
        self.render_targets.iter().map(|(_, r)| r.bytes()).sum()
    }

    #[must_use]
    pub fn used_depth_stencil_bytes(&self) -> usize {
        self.depth_stencils.iter().map(|(_, d)| d.bytes()).sum()
    }

    /// Bytes charged against the texture budget.
    #[must_use]
    pub fn texture_budget_bytes(&self) -> usize {
        self.used_texture_bytes()
            + self.used_render_target_bytes()
            + self.used_depth_stencil_bytes()
    }

    #[must_use]
    pub fn budget_snapshot(&self) -> ResourceBudgetSnapshot {
        let buffer_bytes = self.used_buffer_bytes();
        let texture_bytes = self.used_texture_bytes();
        let render_target_bytes = self.used_render_target_bytes();
        let depth_stencil_bytes = self.used_depth_stencil_bytes();
        let texture_budget_bytes = texture_bytes + render_target_bytes + depth_stencil_bytes;
        ResourceBudgetSnapshot {
            buffer_budget: self.buffer_budget,
            texture_budget: self.texture_budget,
            buffer_bytes,
            texture_bytes,
            render_target_bytes,
            depth_stencil_bytes,
            texture_budget_bytes,
            total_bytes: buffer_bytes + texture_budget_bytes,
            buffer_count: self.buffers.len(),
            texture_count: self.textures.len(),
            sampler_count: self.samplers.len(),
            render_target_count: self.render_targets.len(),
            depth_stencil_count: self.depth_stencils.len(),
        }
    }

    /// Unified metadata for any live resource; `None` for a stale handle.
    #[must_use]
    pub fn metadata(&self, handle: ResourceHandle) -> Option<ResourceMetadata> {
        match handle {
            ResourceHandle::Buffer(h) => self.buffers.get(h).map(|b| metadata_for_buffer(h, b)),
            ResourceHandle::Texture(h) => self.textures.get(h).map(|t| ResourceMetadata {
                kind: ResourceKind::Texture,
                index: h.index(),
                generation: h.generation(),
                size_bytes: t.bytes(),
                width: t.width(),
                height: t.height(),
                format: ResourceFormat::Texture(t.format()),
                version: t.version(),
                state: t.state(),
            }),
            ResourceHandle::Sampler(h) => self.samplers.get(h).map(|_| ResourceMetadata {
                kind: ResourceKind::Sampler,
                index: h.index(),
                generation: h.generation(),
                size_bytes: 0,
                width: 0,
                height: 0,
                format: ResourceFormat::Sampler,
                version: 1,
                state: ResourceState::Common,
            }),
            ResourceHandle::RenderTarget(h) => {
                self.render_targets.get(h).map(|r| ResourceMetadata {
                    kind: ResourceKind::RenderTarget,
                    index: h.index(),
                    generation: h.generation(),
                    size_bytes: r.bytes(),
                    width: r.width(),
                    height: r.height(),
                    format: ResourceFormat::RenderTarget(r.format()),
                    version: r.version(),
                    state: r.state(),
                })
            }
            ResourceHandle::DepthStencil(h) => {
                self.depth_stencils.get(h).map(|d| ResourceMetadata {
                    kind: ResourceKind::DepthStencil,
                    index: h.index(),
                    generation: h.generation(),
                    size_bytes: d.bytes(),
                    width: d.width(),
                    height: d.height(),
                    format: ResourceFormat::DepthStencil(d.format()),
                    version: d.version(),
                    state: d.state(),
                })
            }
        }
    }

    /// Typed-kind metadata lookup that also rejects cross-kind handles baked
    /// into a raw value: the caller names the expected family here.
    #[must_use]
    pub fn buffer_metadata(&self, handle: BufferHandle) -> Option<ResourceMetadata> {
        self.metadata(ResourceHandle::Buffer(handle))
    }

    #[must_use]
    pub fn bindings(&self) -> &BindingState {
        &self.bindings
    }

    /// Drop every binding without destroying resources (e.g. before a
    /// destroy-all teardown).
    pub fn clear_bindings(&mut self) {
        self.bindings = BindingState::new();
    }

    /// Alias matching the unbind-everything reading of the lifecycle.
    pub fn unbind_all(&mut self) {
        self.clear_bindings();
    }

    // -- shared checks (used by the per-kind impl blocks) --------------------

    pub(crate) fn check_buffer_budget(&self, additional: usize) -> Result<()> {
        let used = self.used_buffer_bytes();
        if used
            .checked_add(additional)
            .is_none_or(|total| total > self.buffer_budget)
        {
            return Err(budget_error(
                "buffer",
                used + additional,
                self.buffer_budget,
            ));
        }
        Ok(())
    }

    pub(crate) fn check_texture_budget(&self, additional: usize) -> Result<()> {
        let used = self.texture_budget_bytes();
        if used
            .checked_add(additional)
            .is_none_or(|total| total > self.texture_budget)
        {
            return Err(budget_error(
                "texture",
                used + additional,
                self.texture_budget,
            ));
        }
        Ok(())
    }

    /// Check a *delta* (upload_mips / resize) against the texture budget,
    /// where positive deltas may shrink.
    pub(crate) fn check_texture_budget_delta(&self, old: usize, new: usize) -> Result<()> {
        let used = self.texture_budget_bytes();
        let projected = used.saturating_sub(old) + new;
        if projected > self.texture_budget {
            return Err(budget_error("texture", projected, self.texture_budget));
        }
        Ok(())
    }

    pub(crate) fn buffer_is_bound(&self, handle: BufferHandle) -> bool {
        self.bindings.buffer_is_bound(handle)
    }

    pub(crate) fn texture_is_bound(&self, handle: TextureHandle) -> bool {
        self.bindings.texture_is_bound(handle)
    }

    pub(crate) fn sampler_is_bound(&self, handle: SamplerHandle) -> bool {
        self.bindings.sampler_is_bound(handle)
    }
}

fn metadata_for_buffer(handle: BufferHandle, buffer: &Buffer) -> ResourceMetadata {
    let format = match buffer.kind() {
        BufferKind::Vertex => ResourceFormat::VertexBuffer {
            stride: buffer.stride(),
        },
        BufferKind::Index => ResourceFormat::IndexBuffer {
            format: buffer.index_format().unwrap_or(IndexFormat::Uint32),
        },
        BufferKind::Constant => ResourceFormat::ConstantBuffer,
        BufferKind::Staging => ResourceFormat::StagingBuffer,
    };
    ResourceMetadata {
        kind: ResourceKind::Buffer(buffer.kind()),
        index: handle.index(),
        generation: handle.generation(),
        size_bytes: buffer.size_bytes(),
        width: 0,
        height: 0,
        format,
        version: buffer.version(),
        state: if buffer.kind() == BufferKind::Staging {
            ResourceState::CopyDestination
        } else {
            ResourceState::Common
        },
    }
}

/// Stale-handle error with the named generation, so diagnostics never
/// silently alias a recycled slot.
pub(crate) fn stale_error(kind: &str, index: u32, generation: u32) -> NexError {
    NexError::Graphics(format!(
        "stale {kind} handle (index {index}, generation {generation}); \
         the resource was destroyed or never existed in this slot"
    ))
}

pub(crate) fn budget_error(kind: &str, requested_total: usize, cap: usize) -> NexError {
    NexError::Graphics(format!(
        "resource budget exceeded: {kind} usage would be {requested_total} bytes, cap {cap} bytes"
    ))
}

pub(crate) fn in_use_error(what: &str) -> NexError {
    NexError::Graphics(format!(
        "{what} is still bound; unbind it before destroying, resizing or transitioning it"
    ))
}

pub(crate) fn state_error(kind: &str, actual: ResourceState, expected: ResourceState) -> NexError {
    NexError::Graphics(format!(
        "{kind} state is {} but the operation expected {}; transition it explicitly first",
        actual.name(),
        expected.name()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffers::BufferUsage;

    #[test]
    fn budget_snapshot_tracks_insert_and_destroy() {
        let mut m = ResourceManager::with_budgets(64, 128);
        let snap = m.budget_snapshot();
        assert_eq!(snap.buffer_bytes, 0);
        assert_eq!(snap.buffer_free(), 64);

        let h = m
            .create_vertex_buffer(&[0u8; 36], 36, BufferUsage::Default)
            .unwrap();
        let snap = m.budget_snapshot();
        assert_eq!(snap.buffer_bytes, 36);
        assert_eq!(snap.buffer_count, 1);
        let meta = m.metadata(ResourceHandle::Buffer(h)).unwrap();
        assert_eq!(meta.kind, ResourceKind::Buffer(BufferKind::Vertex));
        assert_eq!(meta.size_bytes, 36);
        assert_eq!(meta.generation, h.generation());
        assert_eq!(meta.index, h.index());
        assert_eq!(meta.format, ResourceFormat::VertexBuffer { stride: 36 });

        m.destroy_buffer(h).unwrap();
        assert_eq!(m.budget_snapshot().buffer_bytes, 0);
        assert!(m.metadata(ResourceHandle::Buffer(h)).is_none());

        // Lowering a budget below live usage is refused without changes.
        let h2 = m
            .create_vertex_buffer(&[0u8; 36], 36, BufferUsage::Default)
            .unwrap();
        assert!(m.set_buffer_budget(10).is_err());
        assert_eq!(m.buffer_budget(), 64);
        m.destroy_buffer(h2).unwrap();
        m.set_buffer_budget(10).unwrap();
        assert_eq!(m.buffer_budget(), 10);
    }
}
