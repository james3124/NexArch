//! `nexarch-graphics` — Windows/D3D → CPU graphics translation.
//!
//! This crate is the thin compatibility surface between a Windows guest that
//! issues D3D-style commands and the locked CPU renderer (`gfx-engine` and the
//! `gfx-*` crates). There is no Vulkan, OpenGL or GPU backend here: every
//! command is lowered to engine geometry, 2D display-list ops or frame clears,
//! and a batch of commands is submitted as one engine frame in [`GraphicsDevice::present`].
//!
//! # Command batching
//!
//! [`GraphicsDevice::execute`] only *records* work. The pending list is flushed
//! in order when [`GraphicsDevice::present`] begins a frame. Clears and
//! *effective* state changes split the batch into passes; consecutive triangle
//! draws under one effective state share one [`gfx_3d::Scene`] and consecutive
//! rectangle draws share one [`gfx_2d::DisplayList`]. A
//! [`D3DCommand::Present`] token is recorded as a batch marker and does not
//! end the batch early (the explicit `present()` call does that).
//!
//! # Stateful device model
//!
//! [`device_state::DeviceState`] tracks the full explicit device state
//! (viewport, scissor, blend, depth/stencil, rasterizer, sampler, shader,
//! vertex/index buffers, render targets) with dirty tracking and per-generation
//! capability tables. State changes arrive as [`D3DCommand::SetState`] and are
//! validated transactionally in [`GraphicsDevice::execute`]; at `present` time
//! the recorded sequence is replayed against a shadow state so every draw is
//! lowered with the state in effect at its point in the stream, preserving
//! command order across clears, state changes, resource binds and draws.
//! Redundant state binds (no field changes) neither split the batch nor emit
//! renderer work. See `device_state` for the capability/routing rules,
//! including which combinations the CPU backend rejects outright.
//!
//! # Managed resources (WP3.2)
//!
//! [`GraphicsDevice`] owns a [`ResourceManager`] holding generational,
//! budget-accounted vertex/index/constant/staging buffers, sampled textures
//! and samplers, and render-target/depth-stencil images. Buffers materialise
//! into [`gfx_3d::Mesh`]es for drawing ([`GraphicsDevice::draw_mesh_buffers`]);
//! managed textures are mirrored into the engine texture cache so queued
//! draws sample them. Stale handles are rejected at bind/draw time and never
//! alias a recycled slot.
//!
//! # Performance, trace and residency (WP3.5)
//!
//! [`GraphicsDevice::present`] returns the engine [`Stats`] as before and
//! additionally records a [`trace::FrameTrace`] (draw / state / resource /
//! shader / barrier / batch / present events in submission order, see
//! [`GraphicsDevice::last_frame_trace`]) with separated stage costs
//! (translation, texture upload, transform, bin, raster, present) aggregated
//! by [`trace::PerfAggregator`]. Consecutive compatible triangle draws
//! (same effective material and texture under one effective state) merge
//! into a single mesh run, and materialised runs reuse a bounded
//! [`batching::MeshTemplateCache`] when the exact geometry was submitted
//! before, so unchanged guest data is neither rebuilt nor re-uploaded
//! (see [`GraphicsDevice::update_texture`]). Engine textures created
//! through this device are accounted in a [`residency::TextureResidency`]
//! ledger; [`GraphicsDevice::apply_memory_pressure`] releases the
//! least-recently-used unpinned textures (never ones referenced by the
//! pending batch) and frees their texel storage.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::module_name_repetitions)]

pub mod batching;
pub mod buffers;
pub mod conformance;
pub mod coverage;
pub mod d3d10;
pub mod d3d11;
pub mod d3d12;
pub mod d3d9;
pub mod device_state;
pub mod framebuffer;
pub mod gl;
pub mod gl_fbo;
pub mod gl_shader;
pub mod gl_tex;
pub mod golden;
pub mod opengl;
pub mod ps_exec;
pub mod rasterizer;
pub mod residency;
pub mod resources;
pub mod shaders;
pub mod textures;
pub mod trace;

// Note: the crate-root `IndexFormat` name comes from
// `device_state::IndexFormat`, which re-exports `buffers::IndexFormat`, so
// both paths name the same buffer element format.
pub use buffers::{
    Buffer, BufferDrawRange, BufferHandle, BufferInfo, BufferKind, BufferMapGuard, BufferSpec,
    BufferUsage, MapAccess, MapToken,
};
pub use framebuffer::{
    DepthFormat, DepthStencilHandle, DepthStencilInfo, DepthStencilResource, RenderTargetHandle,
    RenderTargetInfo, RenderTargetResource,
};
pub use resources::{
    BindingState, ResourceBudgetSnapshot, ResourceHandle, ResourceKind, ResourceManager,
    ResourceMetadata, ResourceState,
};
pub use textures::{
    FilterMode, FormatDiagnostic, ManagedTexture, Sampler, SamplerDesc, SamplerHandle,
    TextureHandle, TextureInfo, TextureUsage,
};

mod d3d_common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use device_state::{AddressMode, ComparisonFunc, SamplerState};
use gfx_2d::DisplayList;
use gfx_3d::{Camera, Instance, Mesh, Scene, Vertex};
use gfx_core::{Config, GfxError, Handle, Mat4, Rect, Rgba8, Stats, Surface, Vec3};
use gfx_engine::Device;
use gfx_shade::{MaterialKey, Variant};
use gfx_tex::Texture;
use nexarch_common::{NexError, Result};
use ps_exec::PsBinding;

/// Re-exported state-model vocabulary (see the `device_state` module).
pub use device_state::{
    ApiCapabilities, DeviceState, DirtyFlags, IndexFormat, StateChange, StateDiff, StateSnapshot,
    StateUpdate,
};

/// The D3D generation a translated guest API is emulating.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphicsApi {
    D3D9,
    D3D10,
    D3D11,
    D3D12,
}

impl GraphicsApi {
    /// Short, stable name used in logs and compatibility profiles.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::D3D9 => "d3d9",
            Self::D3D10 => "d3d10",
            Self::D3D11 => "d3d11",
            Self::D3D12 => "d3d12",
        }
    }

    /// Parse a case-insensitive name.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("d3d9") {
            Some(Self::D3D9)
        } else if name.eq_ignore_ascii_case("d3d10") {
            Some(Self::D3D10)
        } else if name.eq_ignore_ascii_case("d3d11") {
            Some(Self::D3D11)
        } else if name.eq_ignore_ascii_case("d3d12") {
            Some(Self::D3D12)
        } else {
            None
        }
    }
}

/// A translated command. Vertices are `gfx_3d::Vertex`, texture references are
/// `gfx_core::Handle::to_raw()` values and `material` is a packed
/// [`gfx_shade::MaterialKey`].
#[derive(Clone, Debug, PartialEq)]
pub enum D3DCommand {
    Clear {
        color: Rgba8,
    },
    DrawTriangles {
        vertices: Vec<Vertex>,
        indices: Vec<u32>,
        material: u32,
        texture: Option<u64>,
    },
    DrawRect {
        rect: Rect,
        color: Rgba8,
    },
    /// Screen-space transformed draw (D3D9 `XYZRHW`): `position.x/y` are
    /// surface pixel coordinates (y down) and `position.z` carries `rhw`
    /// (finite and positive, validated in `execute`). Lowered at present
    /// time by unprojecting onto a camera-facing plane; `rhw` does not
    /// participate in depth sorting, so transformed draws are painter's
    /// order relative to the surrounding scene passes.
    DrawTransformed {
        vertices: Vec<Vertex>,
        indices: Vec<u32>,
    },
    /// An explicit device-state change (see [`device_state`]). Applied to the
    /// recorded state and validated in [`GraphicsDevice::execute`], then
    /// replayed in stream order at `present` time so later draws observe it.
    SetState(StateUpdate),
    /// Clear depth (not stencil: the CPU rasterizer has no stencil buffer).
    /// Lowers to a pass boundary — the engine's per-pass depth scratch starts
    /// cleared for the next pass, which is exactly a depth clear.
    ClearDepth {
        depth: f32,
    },
    /// Replace the contents of a live engine texture (see
    /// [`GraphicsDevice::update_texture`]). Applied in stream order at
    /// present time, so pending draws before it still sample the old texels.
    /// An unchanged payload is detected and not re-uploaded.
    UpdateTexture {
        raw: u64,
        texture: Texture,
    },
    /// Release a live engine texture (see [`GraphicsDevice::release_texture`]):
    /// its texel storage is freed and the raw handle is tombstoned so later
    /// draws in the same batch degrade to untextured instead of aliasing.
    ReleaseTexture {
        raw: u64,
    },
    /// A D3D12 resource-transition barrier (state bits are
    /// [`d3d12::ResourceState::to_bits`] values, flags are
    /// [`d3d12::barrier_flags`] bits). Applied to the device's D3D12
    /// resource-state tracker in stream order at present time; a mismatch
    /// fails the frame loudly.
    ResourceBarrier {
        resource: u64,
        before: u32,
        after: u32,
        subresource: u32,
        flags: u32,
    },
    /// Bind a raw resource into a D3D12 descriptor slot (`heap` is a
    /// [`d3d12::DescriptorHeapType`] token). Recorded in the device's
    /// descriptor registry at present time.
    SetDescriptor {
        heap: u32,
        index: u32,
        raw: u64,
    },
    /// A D3D `Present` token. It is a batch marker; the CPU frame is submitted
    /// by [`GraphicsDevice::present`].
    Present,
}

/// Outcome of [`GraphicsDevice::update_texture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureUpdateOutcome {
    /// New texels were installed (accounted bytes).
    Uploaded { bytes: usize },
    /// The payload was byte-identical to the resident texture; no upload
    /// happened (accounted bytes of the skipped payload).
    SkippedUnchanged { bytes: usize },
}

/// Internal result of an applied texture update (outcome + measured cost).
struct AppliedTextureUpdate {
    outcome: TextureUpdateOutcome,
    elapsed_ms: f32,
}

/// A pending run of consecutive compatible draws (WP3.5 batching): same
/// effective material, resolved texture and cull index-set position.
/// Materialised into one mesh/instance when the key changes or a barrier
/// flushes the scene.
struct PendingRun {
    material_bits: u32,
    texture_raw: Option<u64>,
    set_index: u32,
    material: MaterialKey,
    texture: Option<Handle<Texture>>,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
}

/// Result of lowering the pending batch (WP3.5): passes plus the batching
/// counters and the upload time applied inside the pass builder.
struct RecordOutcome {
    passes: Vec<Pass>,
    stats: batching::BatchStats,
    upload_ms: f32,
}

/// One ordered pass inside a pending batch.
enum Pass {
    Clear(Rgba8),
    /// Overwrite-fill a rect (scissored clear, or blend-disabled translucent
    /// rect): goes through `Frame::draw_rect`, which writes the packed color
    /// verbatim instead of alpha-blending.
    Rect {
        rect: Rect,
        color: Rgba8,
    },
    Scene(Scene),
    Ui(DisplayList),
}

/// Convert an engine error into the shared NexArch error type.
pub(crate) fn gfx_error(error: GfxError) -> NexError {
    NexError::Graphics(error.to_string())
}

/// The default camera used for translated draws: looking down -Z from the
/// origin side, matching D3D's usual "eye at +Z" setup.
#[must_use]
pub fn default_camera() -> Camera {
    Camera::new(
        Vec3::new(0.0, 0.0, 5.0),
        Vec3::ZERO,
        Vec3::new(0.0, 1.0, 0.0),
        60.0_f32.to_radians(),
        0.1,
        100.0,
    )
}

/// A CPU graphics device for one guest API.
pub struct GraphicsDevice<S: Surface> {
    engine: Device<S>,
    api: GraphicsApi,
    pending: Vec<D3DCommand>,
    camera: Camera,
    resources: ResourceManager,
    /// Managed-texture handle -> engine texture handle for mirrored textures.
    engine_textures: HashMap<TextureHandle, Handle<Texture>>,
    /// Recorded device state: every queued `SetState` already applied, in
    /// stream order. Validates new commands at `execute` time.
    state: DeviceState,
    /// Device state as of the last `present` replay. `record_passes` starts
    /// its shadow replay here so draws lower with the state in effect at
    /// their point in the stream.
    applied_state: DeviceState,
    // -- WP3.5 trace / batching / residency ----------------------------------
    /// Completed presents; the in-flight trace is numbered `frame_counter + 1`.
    frame_counter: u64,
    current_trace: trace::FrameTrace,
    last_trace: trace::FrameTrace,
    perf: trace::PerfAggregator,
    /// Texture-residency ledger for engine textures created through this
    /// device (budget mirrors the engine texture budget).
    residency: residency::TextureResidency,
    /// Bounded cross-frame mesh template cache (WP3.5 batching).
    mesh_cache: batching::MeshTemplateCache,
    /// Upload milliseconds accumulated outside `record_passes` (direct
    /// texture creates/updates since the last present).
    pending_upload_ms: f32,
    /// Batching counters of the most recently presented frame.
    last_batch: batching::BatchStats,
    /// Device-side D3D12 resource-state mirror for `ResourceBarrier` commands.
    d3d12_tracker: d3d12::ResourceStateTracker,
    /// Device-side D3D12 descriptor registry for `SetDescriptor` commands.
    descriptors: d3d12::DescriptorRegistry,
    /// Raw handle -> current engine texture handle. In-stream texture
    /// updates install a *new* engine handle (versioning) so draws already
    /// recorded in the batch keep sampling the texels they were submitted
    /// with; superseded handles are freed after the frame presents.
    texture_versions: HashMap<u64, Handle<Texture>>,
    /// Engine handles whose texels are freed once the in-flight frame has
    /// been presented (see `texture_versions`).
    deferred_texture_frees: Vec<Handle<Texture>>,
}

impl<S: Surface> GraphicsDevice<S> {
    /// Create a device over `surface`. The surface geometry is set from
    /// `config` by the engine.
    pub fn new(surface: S, config: Config, api: GraphicsApi) -> Result<Self> {
        // Managed-resource budgets mirror the engine's texture budget rule
        // (config budget clamped by the tier cap).
        let texture_budget = config
            .budget
            .tex_budget
            .min(config.tier.params().tex_budget);
        let resources =
            ResourceManager::with_budgets(resources::DEFAULT_BUFFER_BUDGET, texture_budget);
        // The engine overrides config geometry from the surface when present;
        // mirror that here for the default viewport.
        let (surface_w, surface_h) = surface.size();
        let (state_w, state_h) = if surface_w > 0 && surface_h > 0 {
            (surface_w, surface_h)
        } else {
            (config.width, config.height)
        };
        let engine = Device::new(surface, config).map_err(gfx_error)?;
        let state = DeviceState::new(api, state_w, state_h);
        let applied_state = state.clone();
        Ok(Self {
            engine,
            api,
            pending: Vec::new(),
            camera: default_camera(),
            resources,
            engine_textures: HashMap::new(),
            state,
            applied_state,
            frame_counter: 0,
            current_trace: trace::FrameTrace::new(1),
            last_trace: trace::FrameTrace::new(0),
            perf: trace::PerfAggregator::new(),
            residency: residency::TextureResidency::new(texture_budget),
            mesh_cache: batching::MeshTemplateCache::default(),
            pending_upload_ms: 0.0,
            last_batch: batching::BatchStats::default(),
            d3d12_tracker: d3d12::ResourceStateTracker::new(),
            descriptors: d3d12::DescriptorRegistry::new(256),
            texture_versions: HashMap::new(),
            deferred_texture_frees: Vec::new(),
        })
    }

    /// The API this device is translating.
    #[must_use]
    pub const fn api(&self) -> GraphicsApi {
        self.api
    }

    /// Insert a texture into the engine's residency arena and return its raw
    /// generational handle. The texture is registered in the WP3.5 residency
    /// ledger (and may trigger LRU eviction of older unpinned textures when
    /// over budget); the insertion time is accounted as upload cost.
    pub fn create_texture(&mut self, texture: Texture) -> u64 {
        let fingerprint = residency::texture_fingerprint(&texture);
        let bytes = texture.bytes();
        let (width, height) = (texture.width, texture.height);
        let started = Instant::now();
        let raw = self.engine.create_texture(texture).to_raw();
        self.pending_upload_ms += started.elapsed().as_secs_f32() * 1000.0;
        self.track_created_texture(raw, bytes, width, height, fingerprint);
        raw
    }

    /// Resolve a raw handle produced by [`Self::create_texture`]. Released
    /// textures resolve to `None` even though their (now empty) engine slot
    /// still exists.
    #[must_use]
    pub fn texture(&self, raw: u64) -> Option<&Texture> {
        let handle = self.current_engine_handle(raw)?;
        self.engine.texture(handle)
    }

    /// Current engine handle for a raw texture handle (versioned updates
    /// remap it; released handles resolve to `None`).
    fn current_engine_handle(&self, raw: u64) -> Option<Handle<Texture>> {
        if self.residency.is_released(raw) {
            return None;
        }
        let handle = self
            .texture_versions
            .get(&raw)
            .copied()
            .unwrap_or_else(|| Handle::<Texture>::from_raw(raw));
        self.engine.texture(handle).map(|_| handle)
    }

    /// Register a freshly inserted engine texture in the residency ledger,
    /// trace it, and evict least-recently-used unpinned older textures when
    /// the ledger is over budget (the new texture itself is retained).
    fn track_created_texture(
        &mut self,
        raw: u64,
        bytes: usize,
        width: u32,
        height: u32,
        fingerprint: u64,
    ) {
        self.texture_versions
            .insert(raw, Handle::<Texture>::from_raw(raw));
        self.residency
            .register(raw, bytes, width, height, fingerprint, self.frame_counter);
        self.current_trace.record(
            trace::TraceEventKind::Resource,
            format!("texture create raw={raw:#x} bytes={bytes} {width}x{height}"),
        );
        let evicted = self.residency.evict_to_budget(raw);
        for dead in evicted {
            if let Some(handle) = self.texture_versions.remove(&dead) {
                self.free_engine_handle(handle);
            } else {
                self.free_engine_texture(dead);
            }
            self.current_trace.record(
                trace::TraceEventKind::Resource,
                format!("texture evict raw={dead:#x} (residency over budget)"),
            );
        }
    }

    /// Free an engine texture's texel storage in place (levels dropped).
    /// The generational slot stays; the residency tombstone is what keeps
    /// the stale raw handle from ever binding again.
    fn free_engine_texture(&mut self, raw: u64) {
        self.free_engine_handle(Handle::<Texture>::from_raw(raw));
    }

    fn free_engine_handle(&mut self, handle: Handle<Texture>) {
        if let Some(slot) = self.engine.texture_mut(handle) {
            let _dropped = core::mem::take(&mut slot.levels);
        }
    }

    // -- WP3.2 managed resources --------------------------------------------

    /// The managed resource store (buffers, textures, samplers, RT/DS).
    #[must_use]
    pub const fn resources(&self) -> &ResourceManager {
        &self.resources
    }

    /// Mutably borrow the resource store. Note: textures created directly
    /// here are manager-owned only until
    /// [`Self::sync_resource_texture_to_engine`] (or a buffer draw naming
    /// them) mirrors them into the engine for sampling.
    pub fn resources_mut(&mut self) -> &mut ResourceManager {
        &mut self.resources
    }

    #[must_use]
    pub fn resource_budget(&self) -> ResourceBudgetSnapshot {
        self.resources.budget_snapshot()
    }

    /// Create a buffer in the managed store (see
    /// [`ResourceManager::create_buffer`]).
    pub fn create_buffer(&mut self, spec: BufferSpec) -> Result<BufferHandle> {
        self.resources.create_buffer(spec)
    }

    /// Encode a [`Mesh`] into managed vertex/index buffers.
    pub fn create_mesh_buffers(
        &mut self,
        mesh: &Mesh,
        usage: BufferUsage,
    ) -> Result<(BufferHandle, BufferHandle)> {
        self.resources.create_mesh_buffers(mesh, usage)
    }

    /// Create a managed texture and mirror it into the engine cache so
    /// draws can sample it by its engine handle.
    pub fn create_resource_texture(
        &mut self,
        texture: Texture,
        usage: TextureUsage,
    ) -> Result<TextureHandle> {
        let fingerprint = residency::texture_fingerprint(&texture);
        let bytes = texture.bytes();
        let (width, height) = (texture.width, texture.height);
        let handle = self.resources.create_texture(texture.clone(), usage)?;
        let started = Instant::now();
        let engine_handle = self.engine.create_texture(texture);
        self.pending_upload_ms += started.elapsed().as_secs_f32() * 1000.0;
        self.engine_textures.insert(handle, engine_handle);
        self.track_created_texture(engine_handle.to_raw(), bytes, width, height, fingerprint);
        Ok(handle)
    }

    /// [`Self::create_resource_texture`] for raw `Rgba8` base-level bytes.
    pub fn create_resource_texture_rgba8(
        &mut self,
        width: u32,
        height: u32,
        bytes: &[u8],
        requested_mip_levels: u32,
    ) -> Result<TextureHandle> {
        let handle = self.resources.create_texture_rgba8(
            width,
            height,
            bytes,
            requested_mip_levels,
            TextureUsage::ShaderResource,
        )?;
        let (tex_bytes, tex_width, tex_height, fingerprint) = {
            let tex = self.resources.texture(handle)?.texture();
            (
                tex.bytes(),
                tex.width,
                tex.height,
                residency::texture_fingerprint(tex),
            )
        };
        let started = Instant::now();
        let engine_handle = self
            .engine
            .create_texture(self.resources.texture(handle)?.texture().clone());
        self.pending_upload_ms += started.elapsed().as_secs_f32() * 1000.0;
        self.engine_textures.insert(handle, engine_handle);
        self.track_created_texture(
            engine_handle.to_raw(),
            tex_bytes,
            tex_width,
            tex_height,
            fingerprint,
        );
        Ok(handle)
    }

    /// Mirror a manager-owned texture into the engine cache (idempotent)
    /// and return its engine handle.
    pub fn sync_resource_texture_to_engine(
        &mut self,
        handle: TextureHandle,
    ) -> Result<Handle<Texture>> {
        if let Some(engine_handle) = self.engine_textures.get(&handle).copied() {
            // Re-validate liveness so a destroyed texture never syncs.
            let _ = self.resources.texture(handle)?;
            return Ok(engine_handle);
        }
        let texture = self.resources.texture(handle)?.texture().clone();
        let fingerprint = residency::texture_fingerprint(&texture);
        let bytes = texture.bytes();
        let (width, height) = (texture.width, texture.height);
        let started = Instant::now();
        let engine_handle = self.engine.create_texture(texture);
        self.pending_upload_ms += started.elapsed().as_secs_f32() * 1000.0;
        self.engine_textures.insert(handle, engine_handle);
        self.track_created_texture(engine_handle.to_raw(), bytes, width, height, fingerprint);
        Ok(engine_handle)
    }

    /// Engine handle mirroring a managed texture, if it has been synced.
    #[must_use]
    pub fn resource_texture_engine_handle(&self, handle: TextureHandle) -> Option<Handle<Texture>> {
        self.engine_textures.get(&handle).copied()
    }

    /// Destroy a managed texture and drop its engine mapping. Refused while
    /// the texture is bound in the manager or referenced by a pending
    /// (not yet presented) draw, so queued work can never sample a stale
    /// or recycled texture. The engine cache copy becomes unreachable; the
    /// manager handle is authoritative from this point on.
    pub fn destroy_resource_texture(&mut self, handle: TextureHandle) -> Result<()> {
        let _ = self.resources.texture(handle)?;
        if let Some(engine_handle) = self.engine_textures.get(&handle).copied() {
            let raw = engine_handle.to_raw();
            let pending_refs = self
                .pending
                .iter()
                .filter(|cmd| {
                    matches!(cmd, D3DCommand::DrawTriangles { texture: Some(t), .. } if *t == raw)
                })
                .count();
            if pending_refs > 0 {
                return Err(NexError::Graphics(format!(
                    "texture is referenced by {pending_refs} pending draw(s); \
                     present() them (or discard the batch) before destroying it"
                )));
            }
        }
        self.resources.destroy_texture(handle)?;
        if let Some(engine_handle) = self.engine_textures.remove(&handle) {
            // Free the mirrored texels too and tombstone the engine raw
            // handle in the residency ledger (WP3.5).
            let raw = engine_handle.to_raw();
            self.texture_versions.remove(&raw);
            self.free_engine_texture(raw);
            self.residency.release(raw);
            self.current_trace.record(
                trace::TraceEventKind::Resource,
                format!("managed texture destroyed; engine mirror raw={raw:#x} released"),
            );
        }
        Ok(())
    }

    /// Queue a draw from managed vertex/index buffers. The mesh is
    /// materialised and validated now (kind, layout, index range, mapped
    /// state); a named texture must be live and is mirrored to the engine
    /// for sampling. Stale handles fail here instead of degrading silently.
    pub fn draw_mesh_buffers(
        &mut self,
        vb: BufferHandle,
        ib: BufferHandle,
        material: u32,
        texture: Option<TextureHandle>,
    ) -> Result<()> {
        let mesh = self.resources.mesh_from_buffers(vb, ib)?;
        self.queue_mesh_draw(mesh, material, texture)
    }

    /// [`Self::draw_mesh_buffers`] over a sub-range with `base_vertex`.
    pub fn draw_mesh_buffers_range(
        &mut self,
        vb: BufferHandle,
        ib: BufferHandle,
        range: BufferDrawRange,
        material: u32,
        texture: Option<TextureHandle>,
    ) -> Result<()> {
        let mesh = self.resources.mesh_from_buffers_range(vb, ib, range)?;
        self.queue_mesh_draw(mesh, material, texture)
    }

    fn queue_mesh_draw(
        &mut self,
        mesh: Mesh,
        material: u32,
        texture: Option<TextureHandle>,
    ) -> Result<()> {
        let raw_texture = match texture {
            Some(handle) => Some(self.sync_resource_texture_to_engine(handle)?.to_raw()),
            None => None,
        };
        self.execute(D3DCommand::DrawTriangles {
            vertices: mesh.vertices,
            indices: mesh.indices,
            material,
            texture: raw_texture,
        })
    }

    // -- WP3.5 trace / residency / performance --------------------------------

    /// Record a dirty-flags state change in the frame trace (only effective
    /// changes; redundant binds are silent).
    fn trace_dirty(&mut self, flags: DirtyFlags, label: &str) {
        if flags.is_empty() {
            return;
        }
        let detail = format!("{label} dirty={}", flags.names().join(","));
        self.current_trace
            .record(trace::TraceEventKind::StateChange, detail.clone());
        if flags.contains(DirtyFlags::SHADER) {
            self.current_trace
                .record(trace::TraceEventKind::Shader, detail);
        }
    }

    /// Import translator-side trace events into the in-flight frame trace,
    /// renumbered in submission order (used by the token-stream harness).
    pub fn record_external_trace(&mut self, events: &[trace::TraceEvent]) {
        self.current_trace.import_all(events);
    }

    /// The trace of the most recently presented frame.
    #[must_use]
    pub const fn last_frame_trace(&self) -> &trace::FrameTrace {
        &self.last_trace
    }

    /// The in-flight trace being recorded for the next present.
    #[must_use]
    pub const fn current_frame_trace(&self) -> &trace::FrameTrace {
        &self.current_trace
    }

    /// Aggregated separated stage costs over all presented frames.
    #[must_use]
    pub fn perf_summary(&self) -> trace::PerfSummary {
        self.perf.summary()
    }

    /// Stage costs of the most recently presented frame.
    #[must_use]
    pub fn last_perf_costs(&self) -> Option<trace::PerfCosts> {
        self.perf.last()
    }

    /// Batching counters of the most recently presented frame.
    #[must_use]
    pub const fn last_batch_stats(&self) -> batching::BatchStats {
        self.last_batch
    }

    /// Cumulative mesh-template cache counters (WP3.5).
    #[must_use]
    pub fn mesh_cache_stats(&self) -> batching::MeshCacheStats {
        self.mesh_cache.stats()
    }

    /// Texture residency statistics for textures created through this device.
    #[must_use]
    pub fn texture_residency_stats(&self) -> residency::ResidencyStats {
        self.residency.stats()
    }

    /// Pin/unpin a resident texture against pressure eviction.
    pub fn pin_texture(&mut self, raw: u64, pinned: bool) -> bool {
        self.residency.set_pinned(raw, pinned)
    }

    /// Register a D3D12 resource's initial state with the device-side
    /// barrier tracker (barriers for unregistered resources fail loudly).
    pub fn register_d3d12_resource(&mut self, raw: u64, initial: d3d12::ResourceState) -> bool {
        self.d3d12_tracker.register(raw, initial)
    }

    /// Tracked D3D12 state of a resource (device-side mirror).
    #[must_use]
    pub fn d3d12_resource_state(&self, raw: u64, subresource: u32) -> Option<d3d12::ResourceState> {
        self.d3d12_tracker.current(raw, subresource)
    }

    /// The device-side D3D12 descriptor registry.
    #[must_use]
    pub const fn descriptors(&self) -> &d3d12::DescriptorRegistry {
        &self.descriptors
    }

    /// Replace a live engine texture's contents immediately. When the new
    /// payload is byte-identical to the resident one the upload is skipped
    /// (and counted in [`residency::ResidencyStats::uploads_avoided`]).
    ///
    /// Note on ordering: pending draws are resolved at `present` time, so
    /// call this between presents for stream-ordered semantics; submitting
    /// [`D3DCommand::UpdateTexture`] through [`Self::execute`] instead
    /// applies the update in stream order during the next present.
    pub fn update_texture(&mut self, raw: u64, texture: Texture) -> Result<TextureUpdateOutcome> {
        let applied = self.apply_texture_update_now(raw, texture, "texture update")?;
        self.pending_upload_ms += applied.elapsed_ms;
        Ok(applied.outcome)
    }

    /// Create an engine texture from raw `Rgba8` base-level texels and return
    /// its raw handle (usable as a [`D3DCommand`] texture reference). The mip
    /// chain is generated by the engine.
    pub fn create_texture_rgba8(
        &mut self,
        width: u32,
        height: u32,
        bytes: &[u8],
    ) -> Result<u64> {
        let texture = Texture::try_from_rgba8(width, height, bytes.to_vec())
            .map_err(|error| NexError::Graphics(error.to_string()))?;
        Ok(self.create_texture(texture))
    }

    /// Replace a live engine texture's contents from raw `Rgba8` base-level
    /// texels (mip chain regenerated). See [`Self::update_texture`] for the
    /// stream-ordering note.
    pub fn update_texture_rgba8(
        &mut self,
        raw: u64,
        width: u32,
        height: u32,
        bytes: &[u8],
    ) -> Result<TextureUpdateOutcome> {
        let texture = Texture::try_from_rgba8(width, height, bytes.to_vec())
            .map_err(|error| NexError::Graphics(error.to_string()))?;
        self.update_texture(raw, texture)
    }

    /// Release a live engine texture immediately: texel storage is freed
    /// and the raw handle tombstoned (see [`Self::update_texture`] for the
    /// ordering note). Returns the accounted bytes freed.
    pub fn release_texture(&mut self, raw: u64) -> Result<usize> {
        self.apply_release_now(raw, "texture release")
    }

    /// Release least-recently-used unpinned textures down to the retained
    /// fraction for `level`, skipping pinned textures and any texture
    /// referenced by the pending batch or bound in the device state.
    /// Returns the number of textures evicted.
    pub fn apply_memory_pressure(&mut self, level: residency::MemoryPressure) -> usize {
        let mut excluded: Vec<u64> = Vec::new();
        for command in &self.pending {
            if let D3DCommand::DrawTriangles {
                texture: Some(raw), ..
            } = command
            {
                if !excluded.contains(raw) {
                    excluded.push(*raw);
                }
            }
        }
        for raw in self.state.textures.iter().flatten() {
            if !excluded.contains(raw) {
                excluded.push(*raw);
            }
        }
        let evicted = self.residency.evict_for_pressure(level, &excluded);
        for raw in &evicted {
            self.free_engine_texture(*raw);
            self.current_trace.record(
                trace::TraceEventKind::Resource,
                format!("texture evict raw={raw:#x} (memory pressure {level:?})"),
            );
        }
        evicted.len()
    }

    fn apply_texture_update_now(
        &mut self,
        raw: u64,
        texture: Texture,
        context: &str,
    ) -> Result<AppliedTextureUpdate> {
        if self.residency.is_released(raw) {
            return Err(NexError::InvalidConfig(
                "texture update: handle was released (tombstoned) and cannot be updated",
            ));
        }
        let Some(handle) = self.current_engine_handle(raw) else {
            return Err(NexError::InvalidConfig(
                "texture update: unknown texture handle",
            ));
        };
        let Some(existing) = self.engine.texture(handle) else {
            return Err(NexError::InvalidConfig(
                "texture update: unknown texture handle",
            ));
        };
        if existing == &texture {
            let bytes = texture.bytes();
            self.residency.touch(raw, self.frame_counter);
            self.residency.note_upload_avoided();
            self.current_trace.record(
                trace::TraceEventKind::Resource,
                format!("{context}: skipped unchanged raw={raw:#x} bytes={bytes}"),
            );
            return Ok(AppliedTextureUpdate {
                outcome: TextureUpdateOutcome::SkippedUnchanged { bytes },
                elapsed_ms: 0.0,
            });
        }
        let bytes = texture.bytes();
        let fingerprint = residency::texture_fingerprint(&texture);
        let (width, height) = (texture.width, texture.height);
        let started = Instant::now();
        let Some(slot) = self.engine.texture_mut(handle) else {
            return Err(NexError::InvalidConfig(
                "texture update: unknown texture handle",
            ));
        };
        *slot = texture;
        self.texture_versions.insert(raw, handle);
        let elapsed_ms = started.elapsed().as_secs_f32() * 1000.0;
        self.residency
            .register(raw, bytes, width, height, fingerprint, self.frame_counter);
        self.current_trace.record(
            trace::TraceEventKind::Resource,
            format!("{context}: uploaded raw={raw:#x} bytes={bytes}"),
        );
        Ok(AppliedTextureUpdate {
            outcome: TextureUpdateOutcome::Uploaded { bytes },
            elapsed_ms,
        })
    }

    fn apply_release_now(&mut self, raw: u64, context: &str) -> Result<usize> {
        if self.residency.is_released(raw) {
            return Err(NexError::InvalidConfig(
                "texture release: handle was already released",
            ));
        }
        let identity = Handle::<Texture>::from_raw(raw);
        let current = self.texture_versions.get(&raw).copied().unwrap_or(identity);
        if self.engine.texture(current).is_none() && !self.residency.is_resident(raw) {
            return Err(NexError::InvalidConfig(
                "texture release: unknown texture handle",
            ));
        }
        self.free_engine_handle(current);
        self.texture_versions.remove(&raw);
        let bytes = self.residency.release(raw);
        self.current_trace.record(
            trace::TraceEventKind::Resource,
            format!("{context}: released raw={raw:#x} bytes={bytes}"),
        );
        Ok(bytes)
    }

    /// In-stream (present-time) texture update with versioning: installs a
    /// new engine handle so draws recorded earlier in the batch keep
    /// sampling the old texels; the superseded handle's texels are freed
    /// after the frame presents (see `deferred_texture_frees`).
    fn apply_texture_update_versioned(
        &mut self,
        raw: u64,
        texture: Texture,
        context: &str,
    ) -> Result<AppliedTextureUpdate> {
        if self.residency.is_released(raw) {
            return Err(NexError::InvalidConfig(
                "texture update: handle was released (tombstoned) and cannot be updated",
            ));
        }
        let Some(current) = self.current_engine_handle(raw) else {
            return Err(NexError::InvalidConfig(
                "texture update: unknown texture handle",
            ));
        };
        if self.engine.texture(current) == Some(&texture) {
            let bytes = texture.bytes();
            self.residency.touch(raw, self.frame_counter);
            self.residency.note_upload_avoided();
            self.current_trace.record(
                trace::TraceEventKind::Resource,
                format!("{context}: skipped unchanged raw={raw:#x} bytes={bytes}"),
            );
            return Ok(AppliedTextureUpdate {
                outcome: TextureUpdateOutcome::SkippedUnchanged { bytes },
                elapsed_ms: 0.0,
            });
        }
        let bytes = texture.bytes();
        let fingerprint = residency::texture_fingerprint(&texture);
        let (width, height) = (texture.width, texture.height);
        let started = Instant::now();
        let new_handle = self.engine.create_texture(texture);
        let elapsed_ms = started.elapsed().as_secs_f32() * 1000.0;
        self.texture_versions.insert(raw, new_handle);
        self.residency
            .register(raw, bytes, width, height, fingerprint, self.frame_counter);
        self.current_trace.record(
            trace::TraceEventKind::Resource,
            format!("{context}: uploaded raw={raw:#x} bytes={bytes} (versioned)"),
        );
        self.deferred_texture_frees.push(current);
        Ok(AppliedTextureUpdate {
            outcome: TextureUpdateOutcome::Uploaded { bytes },
            elapsed_ms,
        })
    }

    /// In-stream release: tombstones the raw handle now (later draws in
    /// the batch degrade to untextured) but defers freeing the current
    /// version's texels until after the frame presents, so earlier draws
    /// in the batch still sample them.
    fn apply_release_versioned(&mut self, raw: u64, context: &str) -> Result<usize> {
        if self.residency.is_released(raw) {
            return Err(NexError::InvalidConfig(
                "texture release: handle was already released",
            ));
        }
        let identity = Handle::<Texture>::from_raw(raw);
        let current = self.texture_versions.get(&raw).copied().unwrap_or(identity);
        if self.engine.texture(current).is_none() && !self.residency.is_resident(raw) {
            return Err(NexError::InvalidConfig(
                "texture release: unknown texture handle",
            ));
        }
        let bytes = self.residency.release(raw);
        self.texture_versions.remove(&raw);
        self.deferred_texture_frees.push(current);
        self.current_trace.record(
            trace::TraceEventKind::Resource,
            format!("{context}: released raw={raw:#x} bytes={bytes} (texels freed after present)"),
        );
        Ok(bytes)
    }

    fn drain_deferred_texture_frees(&mut self) {
        for handle in core::mem::take(&mut self.deferred_texture_frees) {
            self.free_engine_handle(handle);
        }
    }

    fn finish_trace_after_error(&mut self, label: &str, detail: &str) {
        self.drain_deferred_texture_frees();
        self.current_trace.record(
            trace::TraceEventKind::Present,
            format!("{label} failed: {detail}"),
        );
        self.last_trace = core::mem::replace(
            &mut self.current_trace,
            trace::FrameTrace::new(self.frame_counter + 2),
        );
        self.frame_counter = self.frame_counter.wrapping_add(1);
    }

    // -- WP3.1 stateful device model -----------------------------------------

    /// The recorded device state (all queued state changes applied, in
    /// stream order; see [`DeviceState`]).
    #[must_use]
    pub const fn state(&self) -> &DeviceState {
        &self.state
    }

    /// Snapshot of the recorded device state, for diagnostics/tests. Diff it
    /// against an older snapshot with [`StateSnapshot::diff`].
    #[must_use]
    pub fn state_snapshot(&self) -> StateSnapshot {
        self.state.snapshot()
    }

    /// Capability table for this device's D3D generation.
    #[must_use]
    pub const fn capabilities(&self) -> ApiCapabilities {
        self.state.capabilities()
    }

    /// Apply one state update to the recorded state and queue it for replay.
    /// Returns the categories that actually changed — redundant binds emit
    /// nothing. Equivalent to `execute(D3DCommand::SetState(update))` but
    /// surfaces the dirty flags.
    pub fn set_state(&mut self, update: StateUpdate) -> Result<DirtyFlags> {
        let flags = self.apply_state_update(&update)?;
        self.trace_dirty(flags, "set-state");
        self.pending.push(D3DCommand::SetState(update));
        Ok(flags)
    }

    /// Validate one update's resource references, then apply it to the
    /// recorded state transactionally.
    fn apply_state_update(&mut self, update: &StateUpdate) -> Result<DirtyFlags> {
        match update {
            StateUpdate::Texture {
                slot,
                texture: Some(raw),
            } => {
                if self
                    .engine
                    .texture(Handle::<Texture>::from_raw(*raw))
                    .is_none()
                {
                    return Err(NexError::Graphics(format!(
                        "{} device state: texture slot {slot} handle {raw:#x} is not a live engine texture",
                        self.api.name()
                    )));
                }
            }
            StateUpdate::Texture { .. } => {}
            StateUpdate::VertexBuffer {
                slot,
                binding: Some(binding),
            } => {
                let buffer = self.resources.buffer(binding.buffer)?;
                if buffer.kind() != BufferKind::Vertex {
                    return Err(NexError::Graphics(format!(
                        "{} device state: vertex-buffer slot {slot} binds a {} buffer",
                        self.api.name(),
                        buffer.kind().name()
                    )));
                }
            }
            StateUpdate::VertexBuffer { .. } => {}
            StateUpdate::IndexBuffer(Some(binding)) => {
                let buffer = self.resources.buffer(binding.buffer)?;
                if buffer.kind() != BufferKind::Index {
                    return Err(NexError::Graphics(format!(
                        "{} device state: index buffer binds a {} buffer",
                        self.api.name(),
                        buffer.kind().name()
                    )));
                }
                if buffer.index_format() != Some(binding.format) {
                    return Err(NexError::Graphics(format!(
                        "{} device state: index buffer format {} does not match the buffer's declared format {:?}",
                        self.api.name(),
                        binding.format.name(),
                        buffer.index_format()
                    )));
                }
            }
            StateUpdate::IndexBuffer(None) => {}
            StateUpdate::RenderTargets(targets) => {
                for handle in targets.color_targets.iter().flatten() {
                    self.resources.render_target(*handle)?;
                }
                if let Some(handle) = targets.depth_stencil_target {
                    self.resources.depth_stencil(handle)?;
                }
            }
            _ => {}
        }
        self.state.apply(update.clone())
    }

    fn check_state_slot(&self, kind: &str, slot: u32, max: u32) -> Result<()> {
        if slot >= max {
            return Err(NexError::Graphics(format!(
                "{} device state: {kind} slot {slot} exceeds the limit of {max} slots",
                self.api.name()
            )));
        }
        Ok(())
    }

    /// Bind a managed (WP3.2) texture — and optionally a managed sampler — in
    /// `slot`, keeping the resource manager, the engine texture cache and the
    /// device state in sync. Returns the state categories that changed.
    pub fn bind_managed_texture(
        &mut self,
        slot: u32,
        texture: TextureHandle,
        sampler: Option<SamplerHandle>,
    ) -> Result<DirtyFlags> {
        self.check_state_slot("texture", slot, self.capabilities().max_texture_slots)?;
        self.resources.bind_texture(slot, texture, sampler)?;
        let engine_handle = self.sync_resource_texture_to_engine(texture)?;
        let mut flags = self.set_state(StateUpdate::Texture {
            slot,
            texture: Some(engine_handle.to_raw()),
        })?;
        if let Some(sampler) = sampler {
            let desc = self.resources.sampler(sampler)?.desc();
            flags |= self.set_state(StateUpdate::Sampler {
                slot,
                state: SamplerState::from(desc),
            })?;
        }
        Ok(flags)
    }

    /// Unbind slot `slot` in both the resource manager and the device state.
    pub fn unbind_managed_texture(&mut self, slot: u32) -> Result<DirtyFlags> {
        self.resources.unbind_texture(slot);
        self.set_state(StateUpdate::Texture {
            slot,
            texture: None,
        })
    }

    /// Bind a managed sampler's descriptor as the device state for `slot`.
    pub fn bind_managed_sampler(
        &mut self,
        slot: u32,
        sampler: SamplerHandle,
    ) -> Result<DirtyFlags> {
        self.check_state_slot("sampler", slot, self.capabilities().max_sampler_slots)?;
        let desc = self.resources.sampler(sampler)?.desc();
        self.set_state(StateUpdate::Sampler {
            slot,
            state: SamplerState::from(desc),
        })
    }

    /// Bind a managed vertex buffer in `slot` (manager-validated) and mirror
    /// the effective binding into the device state.
    pub fn bind_managed_vertex_buffer(
        &mut self,
        slot: u32,
        handle: BufferHandle,
        offset: usize,
        stride: usize,
    ) -> Result<DirtyFlags> {
        self.check_state_slot(
            "vertex-buffer",
            slot,
            self.capabilities().max_vertex_buffers,
        )?;
        self.resources
            .bind_vertex_buffer(slot, handle, offset, stride)?;
        let binding = self.resources.bound_vertex_buffer(slot);
        match self.set_state(StateUpdate::VertexBuffer { slot, binding }) {
            Ok(flags) => Ok(flags),
            Err(error) => {
                self.resources.unbind_vertex_buffer(slot);
                Err(error)
            }
        }
    }

    /// Unbind `slot` in both the manager and the device state.
    pub fn unbind_managed_vertex_buffer(&mut self, slot: u32) -> Result<DirtyFlags> {
        self.resources.unbind_vertex_buffer(slot);
        self.set_state(StateUpdate::VertexBuffer {
            slot,
            binding: None,
        })
    }

    /// Bind a managed index buffer and mirror it into the device state.
    pub fn bind_managed_index_buffer(
        &mut self,
        handle: BufferHandle,
        offset: usize,
        format: IndexFormat,
    ) -> Result<DirtyFlags> {
        self.resources.bind_index_buffer(handle, offset, format)?;
        let binding = self.resources.bound_index_buffer();
        match self.set_state(StateUpdate::IndexBuffer(binding)) {
            Ok(flags) => Ok(flags),
            Err(error) => {
                self.resources.unbind_index_buffer();
                Err(error)
            }
        }
    }

    /// Unbind the index buffer in both stores.
    pub fn unbind_managed_index_buffer(&mut self) -> Result<DirtyFlags> {
        self.resources.unbind_index_buffer();
        self.set_state(StateUpdate::IndexBuffer(None))
    }

    /// Bind a managed off-screen render-target / depth-stencil pair in both
    /// stores. Recording the binding is legal; draws and clears issued while
    /// a non-default target is bound are rejected at `execute` time (the
    /// engine frame renders only into the surface).
    pub fn bind_managed_render_targets(
        &mut self,
        render_target: Option<RenderTargetHandle>,
        depth_stencil: Option<DepthStencilHandle>,
    ) -> Result<DirtyFlags> {
        self.resources
            .bind_render_targets(render_target, depth_stencil)?;
        let mut color_targets = [None; device_state::MAX_RENDER_TARGETS];
        color_targets[0] = render_target;
        let update = StateUpdate::RenderTargets(device_state::RenderTargetState {
            color_targets,
            depth_stencil_target: depth_stencil,
        });
        match self.set_state(update) {
            Ok(flags) => Ok(flags),
            Err(error) => {
                self.resources.unbind_render_targets();
                Err(error)
            }
        }
    }

    /// Unbind render targets in both stores (back to the default surface).
    pub fn unbind_managed_render_targets(&mut self) -> Result<DirtyFlags> {
        self.resources.unbind_render_targets();
        self.set_state(StateUpdate::RenderTargets(
            device_state::RenderTargetState::default(),
        ))
    }

    /// Reject drawing/clearing while an off-screen target is bound.
    fn validate_surface_bound(&self, operation: &str) -> Result<()> {
        let targets = &self.state.render_targets;
        if targets.color_targets.iter().any(|t| t.is_some())
            || targets.depth_stencil_target.is_some()
        {
            return Err(NexError::Graphics(format!(
                "{} device state: {operation} while an off-screen render/depth-stencil target is bound is not supported by the CPU backend (it renders only into the default surface target); unbind the target first",
                self.api.name()
            )));
        }
        Ok(())
    }

    /// The camera applied to every translated triangle batch.
    #[must_use]
    pub const fn camera(&self) -> &Camera {
        &self.camera
    }

    /// Replace the camera used for subsequent triangle draws.
    pub fn set_camera(&mut self, camera: Camera) {
        self.camera = camera;
    }

    /// Record one command into the current batch.
    ///
    /// Geometry and state combinations are validated immediately so malformed
    /// guest data (or an unsupported state combination) fails at the call
    /// site instead of silently drawing nothing — or the wrong thing — later.
    /// `SetState` commands advance the recorded [`DeviceState`] now and are
    /// replayed in order at [`Self::present`].
    pub fn execute(&mut self, cmd: D3DCommand) -> Result<()> {
        match &cmd {
            D3DCommand::DrawTriangles {
                vertices,
                indices,
                material,
                texture,
            } => {
                if vertices.is_empty() {
                    return Err(NexError::InvalidConfig("D3D draw: empty vertex buffer"));
                }
                if indices.is_empty() || indices.len() % 3 != 0 {
                    return Err(NexError::InvalidConfig(
                        "D3D draw: index count must be a non-zero multiple of three",
                    ));
                }
                if indices
                    .iter()
                    .any(|&index| index as usize >= vertices.len())
                {
                    return Err(NexError::InvalidConfig(
                        "D3D draw: index outside the vertex buffer",
                    ));
                }
                self.validate_triangle_draw_state(indices)?;
                self.current_trace.record(
                    trace::TraceEventKind::Draw,
                    format!(
                        "draw triangles={} vertices={} material={material:#x} texture={texture:?}",
                        indices.len() / 3,
                        vertices.len()
                    ),
                );
            }
            D3DCommand::DrawTransformed { vertices, indices } => {
                if vertices.is_empty() {
                    return Err(NexError::InvalidConfig(
                        "D3D transformed draw: empty vertex buffer",
                    ));
                }
                if indices.is_empty() || indices.len() % 3 != 0 {
                    return Err(NexError::InvalidConfig(
                        "D3D transformed draw: index count must be a non-zero multiple of three",
                    ));
                }
                if indices
                    .iter()
                    .any(|&index| index as usize >= vertices.len())
                {
                    return Err(NexError::InvalidConfig(
                        "D3D transformed draw: index outside the vertex buffer",
                    ));
                }
                for vertex in vertices {
                    if !vertex.position.x.is_finite()
                        || !vertex.position.y.is_finite()
                        || !vertex.position.z.is_finite()
                        || vertex.position.z <= 0.0
                    {
                        return Err(NexError::InvalidConfig(
                            "D3D transformed draw: screen coordinates must be finite \
                             and rhw (z) finite and positive",
                        ));
                    }
                }
                self.validate_triangle_draw_state(indices)?;
                self.current_trace.record(
                    trace::TraceEventKind::Draw,
                    format!(
                        "draw transformed triangles={} vertices={}",
                        indices.len() / 3,
                        vertices.len()
                    ),
                );
            }
            D3DCommand::DrawRect { rect, color } => {
                if rect.is_empty() {
                    return Ok(());
                }
                self.validate_surface_bound("2D rect draw")?;
                self.current_trace.record(
                    trace::TraceEventKind::Draw,
                    format!("draw rect {rect:?} color={color:?}"),
                );
            }
            D3DCommand::Clear { color } => {
                self.validate_surface_bound("clear")?;
                self.current_trace.record(
                    trace::TraceEventKind::Clear,
                    format!("clear color={color:?}"),
                );
            }
            D3DCommand::ClearDepth { depth } => {
                if !depth.is_finite() || !(0.0..=1.0).contains(depth) {
                    return Err(NexError::InvalidConfig(
                        "D3D clear-depth: depth value must be finite and within 0..=1",
                    ));
                }
                self.validate_surface_bound("depth clear")?;
                self.current_trace
                    .record(trace::TraceEventKind::Clear, format!("clear depth={depth}"));
            }
            D3DCommand::SetState(update) => {
                let flags = self.apply_state_update(update)?;
                self.trace_dirty(flags, "set-state");
            }
            D3DCommand::UpdateTexture { raw, texture } => {
                if self.residency.is_released(*raw) {
                    return Err(NexError::InvalidConfig(
                        "texture update: handle was released (tombstoned) and cannot be updated",
                    ));
                }
                if self
                    .engine
                    .texture(Handle::<Texture>::from_raw(*raw))
                    .is_none()
                {
                    return Err(NexError::InvalidConfig(
                        "texture update: unknown texture handle",
                    ));
                }
                self.current_trace.record(
                    trace::TraceEventKind::Resource,
                    format!(
                        "texture update queued raw={raw:#x} bytes={}",
                        texture.bytes()
                    ),
                );
            }
            D3DCommand::ReleaseTexture { raw } => {
                if self.residency.is_released(*raw) {
                    return Err(NexError::InvalidConfig(
                        "texture release: handle was already released",
                    ));
                }
                if self
                    .engine
                    .texture(Handle::<Texture>::from_raw(*raw))
                    .is_none()
                    && !self.residency.is_resident(*raw)
                {
                    return Err(NexError::InvalidConfig(
                        "texture release: unknown texture handle",
                    ));
                }
                self.current_trace.record(
                    trace::TraceEventKind::Resource,
                    format!("texture release queued raw={raw:#x}"),
                );
            }
            D3DCommand::ResourceBarrier {
                resource,
                before,
                after,
                subresource,
                flags,
            } => {
                if d3d12::ResourceState::from_bits(*before).is_none()
                    || d3d12::ResourceState::from_bits(*after).is_none()
                {
                    return Err(NexError::InvalidConfig(
                        "resource barrier: unknown before/after state bits",
                    ));
                }
                if *flags & !d3d12::barrier_flags::KNOWN != 0 {
                    return Err(NexError::InvalidConfig(
                        "resource barrier: unknown flag bits set",
                    ));
                }
                self.current_trace.record(
                    trace::TraceEventKind::Barrier,
                    format!(
                        "barrier queued resource={resource:#x} before={} after={} subresource={} flags={flags}",
                        d3d12::ResourceState::from_bits(*before)
                            .map(|s| s.name())
                            .unwrap_or("?"),
                        d3d12::ResourceState::from_bits(*after)
                            .map(|s| s.name())
                            .unwrap_or("?"),
                        *subresource,
                    ),
                );
            }
            D3DCommand::SetDescriptor { heap, index, raw } => {
                let heap_type = d3d12::DescriptorHeapType::from_token(*heap).ok_or(
                    NexError::InvalidConfig("descriptor bind: unknown heap type"),
                )?;
                if *index >= self.descriptors.capacity() {
                    return Err(NexError::InvalidConfig(
                        "descriptor bind: index out of heap range",
                    ));
                }
                self.current_trace.record(
                    trace::TraceEventKind::Resource,
                    format!(
                        "descriptor bind {}[{}] raw={raw:#x}",
                        heap_type.name(),
                        *index
                    ),
                );
            }
            D3DCommand::Present => {
                self.current_trace
                    .record(trace::TraceEventKind::Present, "present token");
            }
        }
        self.pending.push(cmd);
        Ok(())
    }

    /// State combinations that make a triangle draw unroutable through the
    /// engine frame (which always projects to the full surface target):
    /// off-screen targets, a non-default viewport, an enabled scissor, or a
    /// 16-bit index buffer paired with out-of-range indices.
    fn validate_triangle_draw_state(&self, indices: &[u32]) -> Result<()> {
        self.validate_surface_bound("triangle draw")?;
        if !self.state.is_default_viewport() {
            return Err(NexError::Graphics(format!(
                "{} device state: triangle draw with non-default viewport {:?} is not supported by the CPU backend (the engine frame projects to the full {}x{} surface; viewport routing exists for 2D draws and clears only)",
                self.api.name(),
                self.state.viewports,
                self.state.surface_width,
                self.state.surface_height
            )));
        }
        if self.state.any_scissor_enabled() {
            return Err(NexError::Graphics(format!(
                "{} device state: triangle draw with scissor test enabled {:?} is not supported by the CPU backend (the CPU rasterizer has no scissor stage for 3D; scissor routing exists for 2D draws and clears only)",
                self.api.name(),
                self.state.scissor_rects
            )));
        }
        if let Some(index_buffer) = &self.state.index_buffer {
            if index_buffer.format == IndexFormat::Uint16
                && indices.iter().any(|&index| index > u32::from(u16::MAX))
            {
                return Err(NexError::Graphics(format!(
                    "{} device state: draw indices exceed the bound Uint16 index buffer range",
                    self.api.name()
                )));
            }
        }
        Ok(())
    }

    /// Number of commands waiting to be submitted.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Begin one engine frame, replay the pending batch in order and present it.
    ///
    /// Multiple `execute` calls therefore become a single frame. A batch with
    /// no drawing commands still advances the engine frame index, but (by
    /// engine policy) does not lock or post the surface.
    ///
    /// WP3.5: the translation/batch-planning time spent in `record_passes`
    /// (minus in-pass texture-update application, counted as upload) and
    /// the accumulated upload time since the last present are reported
    /// separately from the engine's transform/bin/raster/present costs in
    /// the finalized [`trace::FrameTrace`] (see [`Self::last_frame_trace`]).
    pub fn present(&mut self) -> Result<Stats> {
        let commands = core::mem::take(&mut self.pending);
        let translate_started = Instant::now();
        let outcome = match self.record_passes(commands) {
            Ok(outcome) => outcome,
            Err(error) => {
                let detail = error.to_string();
                self.finish_trace_after_error("present", &detail);
                return Err(error);
            }
        };
        let deferred_upload_ms = outcome.upload_ms;
        let direct_upload_ms = core::mem::take(&mut self.pending_upload_ms);
        let upload_ms = deferred_upload_ms + direct_upload_ms;
        let translation_ms =
            (translate_started.elapsed().as_secs_f32() * 1000.0 - deferred_upload_ms).max(0.0);
        self.last_batch = outcome.stats;
        self.current_trace.record(
            trace::TraceEventKind::Batch,
            format!(
                "batch {} mesh_cache={:?}",
                outcome.stats.describe(),
                self.mesh_cache.stats()
            ),
        );
        self.state.clear_dirty();
        let camera = self.camera;
        let mut frame = match self.engine.begin_frame() {
            Ok(frame) => frame,
            Err(error) => {
                let error = gfx_error(error);
                let detail = error.to_string();
                self.finish_trace_after_error("present", &detail);
                return Err(error);
            }
        };
        for pass in outcome.passes {
            match pass {
                Pass::Clear(color) => frame.clear(color),
                Pass::Rect { rect, color } => frame.draw_rect(rect, color),
                Pass::Scene(scene) => {
                    frame.set_camera(&camera);
                    frame.draw_scene(&scene);
                }
                Pass::Ui(list) => frame.draw_ui(&list),
            }
        }
        let stats = match frame.present() {
            Ok(stats) => stats,
            Err(error) => {
                let error = gfx_error(error);
                let detail = error.to_string();
                self.finish_trace_after_error("present", &detail);
                return Err(error);
            }
        };
        self.drain_deferred_texture_frees();
        let costs = trace::PerfCosts {
            translation_ms,
            upload_ms,
            transform_ms: stats.update_ms,
            bin_ms: stats.bin_ms,
            raster_ms: stats.raster_ms,
            present_ms: stats.present_ms,
            total_ms: stats.frame_ms,
        };
        self.perf.record(costs);
        self.current_trace.record(
            trace::TraceEventKind::Present,
            format!(
                "presented={} tris={} draws={} damage_px={}",
                stats.presented, stats.tris, stats.draws, stats.damage_px
            ),
        );
        self.current_trace.finish(&stats, costs);
        self.last_trace = core::mem::replace(
            &mut self.current_trace,
            trace::FrameTrace::new(self.frame_counter + 2),
        );
        self.frame_counter = self.frame_counter.wrapping_add(1);
        Ok(stats)
    }

    /// Lower the recorded commands into ordered frame passes.
    ///
    /// A shadow device state replays the queued `SetState`s in stream order
    /// (starting from the state as of the last present), so every draw is
    /// lowered with the state in effect at its point in the stream. Only
    /// *effective* state changes (non-empty dirty flags) split a batch;
    /// redundant binds keep consecutive draws in one pass. Switching between
    /// 3D scenes and 2D lists flushes the other kind first, so interleaved
    /// rect/triangle order is preserved exactly. The shadow becomes the new
    /// `applied_state`.
    fn record_passes(&mut self, commands: Vec<D3DCommand>) -> Result<RecordOutcome> {
        let mut shadow = self.applied_state.clone();
        let mut passes = Vec::new();
        let mut scene = Scene::new();
        let mut ui = DisplayList::new();
        let mut has_scene = false;
        let mut has_ui = false;
        // WP3.5 batching state.
        let mut run: Option<PendingRun> = None;
        let mut stats = batching::BatchStats::default();
        let mut upload_ms = 0.0f32;

        for command in commands {
            match command {
                D3DCommand::SetState(update) => {
                    // Validated against the recorded state at execute() time;
                    // the shadow applies the same sequence from the last
                    // presented state, so this cannot fail in practice.
                    if let Ok(flags) = shadow.apply(update) {
                        if !flags.is_empty() {
                            stats.barriers += 1;
                            flush_scene(
                                &mut passes,
                                &mut scene,
                                &mut has_scene,
                                &mut run,
                                &mut self.mesh_cache,
                                &mut stats,
                            );
                            flush_ui(&mut passes, &mut ui, &mut has_ui);
                        }
                    }
                }
                D3DCommand::Clear { color } => {
                    stats.barriers += 1;
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                    if shadow.any_scissor_enabled() {
                        // Scissored clear: overwrite-fill only the scissor rect.
                        let rect = scissor_clip_rect(&shadow);
                        if !rect.is_empty() {
                            passes.push(Pass::Rect { rect, color });
                        }
                    } else {
                        passes.push(Pass::Clear(color));
                    }
                }
                D3DCommand::ClearDepth { .. } => {
                    stats.barriers += 1;
                    // Depth boundary: the next scene pass starts from the
                    // rasterizer's cleared per-pass depth scratch.
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                }
                D3DCommand::DrawTransformed { vertices, indices } => {
                    // Screen-space barrier (see batching): flush surrounding
                    // work, submit the unprojected triangles as their own
                    // unlit pass, then continue in stream order.
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                    stats.barriers += 1;
                    stats.screen_triangles += (indices.len() / 3) as u32;
                    let depth = &shadow.depth_stencil.depth;
                    if !(depth.test_enabled && depth.func == ComparisonFunc::Never) {
                        let (sw, sh) = self.screen_size(&shadow);
                        let world: Vec<Vertex> = vertices
                            .iter()
                            .map(|v| {
                                let mut out = *v;
                                out.position = unproject_screen_point(
                                    &self.camera,
                                    v.position.x,
                                    v.position.y,
                                    sw,
                                    sh,
                                );
                                out.normal =
                                    (self.camera.position - self.camera.target).normalize();
                                out
                            })
                            .collect();
                        // Screen-space triangles wind clockwise in y-down
                        // pixels; mesh convention is CCW seen from outside,
                        // so reverse each triangle.
                        let reversed = reversed_triangles(&indices);
                        let (mesh, hit) = self.mesh_cache.mesh_for(world, reversed);
                        if hit {
                            stats.mesh_cache_hits += 1;
                        } else {
                            stats.mesh_cache_misses += 1;
                        }
                        let handle = scene.add_mesh(mesh);
                        let material = MaterialKey::new(Variant::Unlit, 0);
                        scene.add_instance(
                            Instance::new(handle, Mat4::IDENTITY).with_material(material),
                        );
                        has_scene = true;
                        flush_scene(
                            &mut passes,
                            &mut scene,
                            &mut has_scene,
                            &mut run,
                            &mut self.mesh_cache,
                            &mut stats,
                        );
                    }
                }
                D3DCommand::DrawTriangles {
                    vertices,
                    indices,
                    material,
                    texture,
                } => {
                    stats.submitted_draws += 1;
                    stats.triangles += (indices.len() / 3) as u32;
                    let depth = &shadow.depth_stencil.depth;
                    if depth.test_enabled && depth.func == ComparisonFunc::Never {
                        continue;
                    }
                    if has_ui {
                        flush_ui(&mut passes, &mut ui, &mut has_ui);
                    }
                    self.lower_triangle_draw(
                        &shadow, &mut scene, &mut run, &mut stats, vertices, &indices, material,
                        texture,
                    );
                    has_scene = true;
                    // Painter's-order depth modes (test disabled / Always)
                    // cannot be honoured inside one depth-sorted scene pass;
                    // give each such draw its own pass so submission order
                    // decides, exactly like classic painter's algorithm.
                    let painter = !depth.test_enabled || depth.func == ComparisonFunc::Always;
                    if painter {
                        flush_scene(
                            &mut passes,
                            &mut scene,
                            &mut has_scene,
                            &mut run,
                            &mut self.mesh_cache,
                            &mut stats,
                        );
                    }
                }
                D3DCommand::DrawRect { rect, color } => {
                    let clipped = state_clip_rect(&shadow, rect);
                    if clipped.is_empty() {
                        continue;
                    }
                    stats.rects += 1;
                    if has_scene {
                        flush_scene(
                            &mut passes,
                            &mut scene,
                            &mut has_scene,
                            &mut run,
                            &mut self.mesh_cache,
                            &mut stats,
                        );
                    }
                    // Blend-disabled translucent rects must overwrite
                    // (including alpha); the display-list path would blend.
                    if !shadow.blend.targets[0].enabled && color.a < 255 {
                        flush_ui(&mut passes, &mut ui, &mut has_ui);
                        passes.push(Pass::Rect {
                            rect: clipped,
                            color,
                        });
                    } else {
                        ui.rect(clipped, color);
                        has_ui = true;
                    }
                }
                D3DCommand::UpdateTexture { raw, texture } => {
                    stats.barriers += 1;
                    // Resource update: ordering barrier, applied in stream
                    // order so earlier pending draws sampled the old texels.
                    // (Validated at execute() time; a direct release/update
                    // racing this batch can make the replay a no-op.)
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                    if let Ok(applied) = self.apply_texture_update_versioned(
                        raw,
                        texture,
                        "applied update at present",
                    ) {
                        upload_ms += applied.elapsed_ms;
                    }
                }
                D3DCommand::ReleaseTexture { raw } => {
                    stats.barriers += 1;
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                    let _ = self.apply_release_versioned(raw, "applied release at present");
                }
                D3DCommand::ResourceBarrier {
                    resource,
                    before,
                    after,
                    subresource,
                    flags,
                } => {
                    stats.barriers += 1;
                    // Ordering barrier: earlier work is submitted before the
                    // transition is recorded (state bits pre-validated at
                    // execute() time; a first-sight resource records its
                    // guest-asserted initial state).
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                    if let (Some(before_state), Some(after_state)) = (
                        d3d12::ResourceState::from_bits(before),
                        d3d12::ResourceState::from_bits(after),
                    ) {
                        if self.d3d12_tracker.current(resource, subresource).is_none()
                            && self
                                .d3d12_tracker
                                .current(resource, d3d12::ALL_SUBRESOURCES)
                                .is_none()
                        {
                            self.d3d12_tracker.register(resource, before_state);
                        }
                        let _ = self.d3d12_tracker.transition(d3d12::Barrier {
                            resource,
                            before: before_state,
                            after: after_state,
                            subresource,
                            flags,
                        });
                    }
                }
                D3DCommand::SetDescriptor { heap, index, raw } => {
                    stats.barriers += 1;
                    flush_scene(
                        &mut passes,
                        &mut scene,
                        &mut has_scene,
                        &mut run,
                        &mut self.mesh_cache,
                        &mut stats,
                    );
                    flush_ui(&mut passes, &mut ui, &mut has_ui);
                    if let Some(heap_type) = d3d12::DescriptorHeapType::from_token(heap) {
                        let _ = self.descriptors.write_slot(heap_type, index, raw);
                    }
                }
                D3DCommand::Present => {
                    // Batch marker: the explicit present() call ends the frame.
                }
            }
        }
        flush_scene(
            &mut passes,
            &mut scene,
            &mut has_scene,
            &mut run,
            &mut self.mesh_cache,
            &mut stats,
        );
        flush_ui(&mut passes, &mut ui, &mut has_ui);
        self.applied_state = shadow;
        Ok(RecordOutcome {
            passes,
            stats,
            upload_ms,
        })
    }

    /// Lower one inline triangle draw into `scene` under the shadow state:
    /// shader/texture resolution, sampler UV clamp, rasterizer cull routing,
    /// and WP3.5 run merging (consecutive draws with the same effective
    /// material/texture/cull-set coalesce into one mesh; materialisation
    /// reuses cached mesh templates for unchanged geometry).
    fn lower_triangle_draw(
        &mut self,
        shadow: &DeviceState,
        scene: &mut Scene,
        run: &mut Option<PendingRun>,
        stats: &mut batching::BatchStats,
        mut vertices: Vec<Vertex>,
        indices: &[u32],
        material: u32,
        texture: Option<u64>,
    ) {
        // Sampler routing: the engine sampler repeats, so a Clamp axis is
        // honoured (approximately, per-vertex) by clamping UVs here.
        if let Some(sampler) = shadow.samplers.first() {
            let clamp_u = sampler.address_u == AddressMode::Clamp;
            let clamp_v = sampler.address_v == AddressMode::Clamp;
            if clamp_u || clamp_v {
                for vertex in &mut vertices {
                    if clamp_u {
                        vertex.uv.x = vertex.uv.x.clamp(0.0, 1.0);
                    }
                    if clamp_v {
                        vertex.uv.y = vertex.uv.y.clamp(0.0, 1.0);
                    }
                }
            }
        }
        let material_bits = shadow.shaders.effective_material(material);
        let key = MaterialKey::new(Variant::from_u32(material_bits & 0xFF), material_bits >> 8);
        // Explicit draw texture wins (translator compatibility); otherwise
        // the texture bound at slot 0 is sampled. A stale/unknown raw handle
        // degrades to no texture instead of aliasing a recycled arena slot.
        let raw_texture = texture.or_else(|| shadow.textures.first().copied().flatten());
        // Residency/version-aware lookup: released textures degrade to
        // untextured; in-stream updates resolve to the version in effect
        // at this point of the stream (see `texture_versions`).
        let bound = raw_texture.and_then(|raw| self.current_engine_handle(raw));
        if bound.is_some() {
            if let Some(raw) = raw_texture {
                self.residency.touch(raw, self.frame_counter);
            }
        }
        // Cull routing: gfx-3d keeps only positive-area (front) faces, so
        // Front/None are expressed by also submitting winding-reversed
        // copies (None keeps both).
        let reversed = reversed_triangles(indices);
        let index_sets: Vec<Vec<u32>> = match shadow.rasterizer.effective_cull() {
            rasterizer::CullMode::Back => vec![indices.to_vec()],
            rasterizer::CullMode::Front => vec![reversed],
            rasterizer::CullMode::None => vec![indices.to_vec(), reversed],
        };
        let set_count = index_sets.len();
        let mut vertices_opt = Some(vertices);
        for (set_index, set) in index_sets.into_iter().enumerate() {
            let set_vertices = match &vertices_opt {
                Some(v) if set_count == 1 => vertices_opt.take().unwrap_or_default(),
                Some(v) => v.clone(),
                None => Vec::new(),
            };
            #[allow(clippy::cast_possible_truncation)]
            let set_index_u32 = set_index as u32;
            append_to_run(
                scene,
                run,
                &mut self.mesh_cache,
                stats,
                material_bits,
                bound.map(|handle| handle.to_raw()),
                set_index_u32,
                key,
                bound,
                set_vertices,
                set,
            );
        }
    }

    /// Borrow the underlying engine device.
    #[must_use]
    pub const fn engine(&self) -> &Device<S> {
        &self.engine
    }

    /// Mutably borrow the underlying engine device (lighting, tier, input, …).
    pub fn engine_mut(&mut self) -> &mut Device<S> {
        &mut self.engine
    }

    /// Set the pixel-shader constant-buffer tint applied by the rasterizer.
    pub fn set_cb_tint(&mut self, tint: [f32; 4]) {
        self.engine.set_cb_tint(tint);
    }

    /// Register a DXBC pixel-shader binding (compiled program + CB0 rows)
    /// in the engine's program table. Returns the stable slot that
    /// `MaterialKey::new(Variant::DxbcPs, slot)` material keys reference on
    /// draw commands, or `None` when the 256-slot table is full. The
    /// caller owns slot lifecycle: re-register when CB0 or bindings
    /// change; the table lives with the engine.
    pub fn register_ps_program(&mut self, binding: PsBinding) -> Option<u32> {
        let slot = self.engine.register_ps_program(Arc::new(binding))?;
        self.current_trace.record(
            trace::TraceEventKind::Resource,
            format!("dxbc pixel-shader program registered (slot {slot})"),
        );
        Some(slot)
    }

    /// Consume the wrapper and return the engine device.
    pub fn into_engine(self) -> Device<S> {
        self.engine
    }

    /// Surface pixel dimensions for screen-space unprojection: the shadow
    /// state's recorded surface size, falling back to the engine config.
    fn screen_size(&self, shadow: &DeviceState) -> (f32, f32) {
        let (w, h) = if shadow.surface_width > 0 && shadow.surface_height > 0 {
            (shadow.surface_width, shadow.surface_height)
        } else {
            (self.engine.config().width, self.engine.config().height)
        };
        (w.max(1) as f32, h.max(1) as f32)
    }
}

/// Unproject a surface pixel `(sx, sy)` (y down) onto a plane facing
/// `camera`, at a quarter of the way from the near plane to the far plane.
/// The result projects back to the same pixel under this camera and the
/// surface aspect ratio.
fn unproject_screen_point(camera: &Camera, sx: f32, sy: f32, width: f32, height: f32) -> Vec3 {
    let ndc_x = (2.0 * sx / width) - 1.0;
    let ndc_y = 1.0 - (2.0 * sy / height);
    let forward = (camera.target - camera.position).normalize();
    let right = forward.cross(camera.up).normalize();
    let up = right.cross(forward).normalize();
    let near = camera.near_plane();
    let far = if camera.far > near {
        camera.far
    } else {
        near * 1000.0
    };
    let dist = near + (far - near) * 0.25;
    let fov = if camera.fov_y.is_finite()
        && camera.fov_y > 1e-4
        && camera.fov_y < std::f32::consts::PI - 1e-4
    {
        camera.fov_y
    } else {
        60.0_f32.to_radians()
    };
    let tan_half = (fov * 0.5).tan();
    let aspect = width / height;
    camera.position
        + forward * dist
        + right * (ndc_x * tan_half * aspect * dist)
        + up * (ndc_y * tan_half * dist)
}

/// Materialise a pending compatible-draw run into `scene` (one mesh +
/// one instance, served from the mesh template cache when the exact
/// geometry was seen before).
fn materialize_run(
    scene: &mut Scene,
    run: &mut Option<PendingRun>,
    cache: &mut batching::MeshTemplateCache,
    stats: &mut batching::BatchStats,
) {
    let Some(run) = run.take() else {
        return;
    };
    stats.batches += 1;
    let (mesh, hit) = cache.mesh_for(run.vertices, run.indices);
    if hit {
        stats.mesh_cache_hits += 1;
    } else {
        stats.mesh_cache_misses += 1;
    }
    let handle = scene.add_mesh(mesh);
    scene.add_instance(
        Instance::new(handle, Mat4::IDENTITY)
            .with_material(run.material)
            .with_texture(run.texture),
    );
}

/// Append one draw to the pending run, starting a new run when the
/// compatibility key changes or the merged vertex count would overflow.
#[allow(clippy::too_many_arguments)]
fn append_to_run(
    scene: &mut Scene,
    run: &mut Option<PendingRun>,
    cache: &mut batching::MeshTemplateCache,
    stats: &mut batching::BatchStats,
    material_bits: u32,
    texture_raw: Option<u64>,
    set_index: u32,
    material: MaterialKey,
    texture: Option<Handle<Texture>>,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
) {
    let matches = run.as_ref().is_some_and(|current| {
        current.material_bits == material_bits
            && current.texture_raw == texture_raw
            && current.set_index == set_index
    });
    if !matches {
        materialize_run(scene, run, cache, stats);
        *run = Some(PendingRun {
            material_bits,
            texture_raw,
            set_index,
            material,
            texture,
            vertices: Vec::new(),
            indices: Vec::new(),
        });
    }
    // Vertex-count overflow guard: a run whose merged vertex count would
    // pass u32::MAX is split first (indices are re-based per run).
    let current_len = run
        .as_ref()
        .map(|current| current.vertices.len())
        .unwrap_or(0);
    if current_len as u64 + vertices.len() as u64 > u64::from(u32::MAX) {
        materialize_run(scene, run, cache, stats);
        *run = Some(PendingRun {
            material_bits,
            texture_raw,
            set_index,
            material,
            texture,
            vertices: Vec::new(),
            indices: Vec::new(),
        });
    }
    let Some(current) = run.as_mut() else {
        return;
    };
    #[allow(clippy::cast_possible_truncation)]
    let base = current.vertices.len() as u32;
    // `base + index` cannot overflow: indices are < vertices.len() and the
    // guard above bounded base + vertices.len() <= u32::MAX.
    current
        .indices
        .extend(indices.iter().map(|index| base + index));
    current.vertices.extend(vertices);
}

fn flush_scene(
    passes: &mut Vec<Pass>,
    scene: &mut Scene,
    has_scene: &mut bool,
    run: &mut Option<PendingRun>,
    cache: &mut batching::MeshTemplateCache,
    stats: &mut batching::BatchStats,
) {
    materialize_run(scene, run, cache, stats);
    if *has_scene {
        passes.push(Pass::Scene(core::mem::take(scene)));
        *has_scene = false;
    }
}

fn flush_ui(passes: &mut Vec<Pass>, ui: &mut DisplayList, has_ui: &mut bool) {
    if *has_ui {
        passes.push(Pass::Ui(core::mem::take(ui)));
        *has_ui = false;
    }
}

/// Reverse every triangle's winding (`[a, b, c]` → `[a, c, b]`).
fn reversed_triangles(indices: &[u32]) -> Vec<u32> {
    indices
        .chunks_exact(3)
        .flat_map(|tri| [tri[0], tri[2], tri[1]])
        .collect()
}

/// Clip a 2D rect by the active viewport, then scissor, then the surface.
fn state_clip_rect(state: &DeviceState, rect: Rect) -> Rect {
    let mut clipped = rect.intersection(state.surface_rect());
    if let Some(viewport) = state.viewports.first() {
        clipped = clipped.intersection(viewport.rect);
    }
    if let Some(scissor) = state.scissor_rects.iter().find(|s| s.enabled) {
        clipped = clipped.intersection(scissor.rect);
    }
    clipped
}

/// Surface rect clipped by the first enabled scissor rect (clear routing:
/// clears honour scissor but not viewport).
fn scissor_clip_rect(state: &DeviceState) -> Rect {
    let mut clipped = state.surface_rect();
    if let Some(scissor) = state.scissor_rects.iter().find(|s| s.enabled) {
        clipped = clipped.intersection(scissor.rect);
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::{SurfaceFormat, ThreadPolicy, Tier};
    use gfx_tools::HeapSurface;

    fn device(w: u32, h: u32) -> GraphicsDevice<HeapSurface> {
        let surface = HeapSurface::new(w, h, SurfaceFormat::Rgba8888);
        let mut config = Config::headless(w, h);
        // Scale 1.0 exercises the direct-to-surface path used by the pixel
        // assertions; single worker keeps the test deterministic.
        config.tier = Tier::Q3;
        config.threads = ThreadPolicy::Single;
        GraphicsDevice::new(surface, config, GraphicsApi::D3D11).unwrap()
    }

    fn quad() -> (Vec<Vertex>, Vec<u32>) {
        use gfx_core::Vec2;
        let v = |x: f32, y: f32| {
            Vertex::new(
                Vec3::new(x, y, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::new(0.0, 0.0),
                Rgba8::WHITE,
            )
        };
        (
            vec![v(-0.5, -0.5), v(0.5, -0.5), v(0.5, 0.5), v(-0.5, 0.5)],
            vec![0, 1, 2, 0, 2, 3],
        )
    }

    #[test]
    fn clear_draw_rect_and_triangles_reach_the_surface() {
        let mut dev = device(32, 32);
        let before = dev.engine().surface().presents();

        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(2, 2, 8, 8),
            color: Rgba8::RED,
        })
        .unwrap();
        let (vertices, indices) = quad();
        dev.execute(D3DCommand::DrawTriangles {
            vertices,
            indices,
            material: 0,
            texture: None,
        })
        .unwrap();
        assert_eq!(
            dev.pending_len(),
            3,
            "commands must batch, not draw eagerly"
        );
        let stats = dev.present().unwrap();

        let surface = dev.engine().surface();
        assert!(stats.presented);
        assert_eq!(surface.presents(), before + 1);
        let pixels = surface.pixels_u32();
        assert_eq!(Rgba8::from_u32(pixels[0]), Rgba8::BLACK);
        // The 2D rect is opaque and must land exactly where requested.
        assert_eq!(Rgba8::from_u32(pixels[3 * 32 + 3]), Rgba8::RED);
        // The projected quad covers the centre of the screen.
        assert_eq!(Rgba8::from_u32(pixels[16 * 32 + 16]), Rgba8::WHITE);
        assert!(stats.tris > 0, "triangle pass produced no triangles");
        assert_eq!(stats.draws, 2, "scene and UI passes must each draw once");
    }

    #[test]
    fn multiple_executes_batch_into_one_frame() {
        let mut dev = device(16, 16);
        let before = dev.engine().stats().frame_index;
        for _ in 0..4 {
            dev.execute(D3DCommand::DrawRect {
                rect: Rect::new(0, 0, 4, 4),
                color: Rgba8::GREEN,
            })
            .unwrap();
            dev.execute(D3DCommand::Present).unwrap();
        }
        assert_eq!(dev.pending_len(), 8);
        dev.present().unwrap();
        assert_eq!(dev.engine().stats().frame_index, before + 1);
        assert_eq!(
            Rgba8::from_u32(dev.engine().surface().pixels_u32()[0]),
            Rgba8::GREEN
        );
    }

    #[test]
    fn texture_handles_round_trip_and_invalid_draws_are_rejected() {
        let mut dev = device(8, 8);
        let raw = dev.create_texture(Texture::solid(2, 2, Rgba8::RED));
        assert!(dev.texture(raw).is_some());
        assert!(dev.texture(raw.wrapping_add(1 << 32)).is_none());

        let (vertices, indices) = quad();
        assert!(
            dev.execute(D3DCommand::DrawTriangles {
                vertices: vertices.clone(),
                indices: vec![0, 1, 99],
                material: 0,
                texture: Some(raw),
            })
            .is_err()
        );
        assert_eq!(dev.pending_len(), 0);
        dev.execute(D3DCommand::DrawTriangles {
            vertices,
            indices,
            material: gfx_shade::MaterialKey::new(Variant::UnlitTex, 3).0,
            texture: Some(raw),
        })
        .unwrap();
        dev.present().unwrap();
    }

    #[test]
    fn api_names_round_trip() {
        for api in [
            GraphicsApi::D3D9,
            GraphicsApi::D3D10,
            GraphicsApi::D3D11,
            GraphicsApi::D3D12,
        ] {
            assert_eq!(GraphicsApi::from_name(api.name()), Some(api));
            assert_eq!(
                GraphicsApi::from_name(&api.name().to_uppercase()),
                Some(api)
            );
        }
        assert_eq!(GraphicsApi::from_name("vulkan"), None);
    }

    #[test]
    fn managed_buffers_draw_through_the_engine() {
        let mut dev = device(32, 32);
        let (vertices, indices) = quad();
        let mesh = Mesh::new(vertices, indices);
        let (vb, ib) = dev
            .create_mesh_buffers(&mesh, BufferUsage::Default)
            .unwrap();
        assert!(dev.resource_budget().buffer_bytes > 0);

        // Stale buffer handles are rejected at queue time, not at present.
        let forged_vb = Handle::<Buffer>::from_raw(vb.to_raw().wrapping_add(1 << 32));
        assert!(dev.draw_mesh_buffers(forged_vb, ib, 0, None).is_err());
        assert_eq!(dev.pending_len(), 0);

        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.draw_mesh_buffers(vb, ib, 0, None).unwrap();
        let stats = dev.present().unwrap();
        assert!(stats.tris > 0);
        let pixels = dev.engine().surface().pixels_u32();
        assert_eq!(Rgba8::from_u32(pixels[16 * 32 + 16]), Rgba8::WHITE);

        // Destroying the buffers frees the device budget.
        dev.resources_mut().destroy_buffer(vb).unwrap();
        dev.resources_mut().destroy_buffer(ib).unwrap();
        assert_eq!(dev.resource_budget().buffer_bytes, 0);
        assert!(
            dev.draw_mesh_buffers(vb, ib, 0, None).is_err(),
            "stale reuse"
        );
    }

    #[test]
    fn managed_texture_draw_and_pending_destroy_guard() {
        let mut dev = device(32, 32);
        let (vertices, indices) = quad();
        let (vb, ib) = dev
            .create_mesh_buffers(&Mesh::new(vertices, indices), BufferUsage::Default)
            .unwrap();
        let tex = dev
            .create_resource_texture_rgba8(1, 1, &[255, 0, 0, 255], 1)
            .unwrap();
        assert!(dev.resource_texture_engine_handle(tex).is_some());

        let material = MaterialKey::new(Variant::UnlitTex, 0).0;
        dev.draw_mesh_buffers(vb, ib, material, Some(tex)).unwrap();
        // A texture referenced by a pending draw cannot be destroyed.
        assert!(dev.destroy_resource_texture(tex).is_err());
        dev.present().unwrap();
        let pixels = dev.engine().surface().pixels_u32();
        assert_eq!(Rgba8::from_u32(pixels[16 * 32 + 16]), Rgba8::RED);

        // After presenting, destruction succeeds and the handle goes stale.
        dev.destroy_resource_texture(tex).unwrap();
        assert!(dev.resource_texture_engine_handle(tex).is_none());
        assert!(dev.draw_mesh_buffers(vb, ib, material, Some(tex)).is_err());
    }

    #[test]
    fn transformed_draw_lands_at_screen_coordinates() {
        let mut dev = device(32, 32);
        let v = |x: f32, y: f32| {
            Vertex::new(
                Vec3::new(x, y, 1.0), // z carries rhw
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::GREEN,
            )
        };
        // Bad rhw is rejected at execute time.
        let bad = vec![v(0.0, 0.0), v(32.0, 0.0), v(0.0, 32.0)];
        let mut bad_rhw = bad.clone();
        bad_rhw[0].position.z = 0.0;
        assert!(
            dev.execute(D3DCommand::DrawTransformed {
                vertices: bad_rhw,
                indices: vec![0, 1, 2],
            })
            .is_err()
        );

        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawTransformed {
            vertices: bad,
            indices: vec![0, 1, 2],
        })
        .unwrap();
        let stats = dev.present().unwrap();
        assert!(stats.tris > 0, "transformed triangle was culled");
        let pixels = dev.engine().surface().pixels_u32();
        // Triangle covers the top-left half, including (4,4) but not (28,28).
        assert_eq!(Rgba8::from_u32(pixels[4 * 32 + 4]), Rgba8::GREEN);
        assert_eq!(Rgba8::from_u32(pixels[28 * 32 + 28]), Rgba8::BLACK);
    }

    // -- WP3.1 stateful device model ------------------------------------------

    use crate::device_state::{
        BlendState, BlendTargetState, ComparisonFunc, DepthState, DepthStencilState,
        RasterizerState, SamplerState, Scissor, ShaderState, Viewport,
    };
    use crate::rasterizer::CullMode as StateCullMode;
    use gfx_core::Vec2;

    fn draw_quad(dev: &mut GraphicsDevice<HeapSurface>, material: u32) {
        let (vertices, indices) = quad();
        dev.execute(D3DCommand::DrawTriangles {
            vertices,
            indices,
            material,
            texture: None,
        })
        .unwrap();
    }

    fn px(dev: &GraphicsDevice<HeapSurface>, x: usize, y: usize) -> Rgba8 {
        Rgba8::from_u32(dev.engine().surface().pixels_u32()[y * 32 + x])
    }

    #[test]
    fn command_order_is_preserved_across_rect_tri_rect() {
        let mut dev = device(32, 32);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(0, 0, 16, 16),
            color: Rgba8::RED,
        })
        .unwrap();
        draw_quad(&mut dev, 0);
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(14, 14, 4, 4),
            color: Rgba8::GREEN,
        })
        .unwrap();
        let stats = dev.present().unwrap();
        assert_eq!(px(&dev, 3, 3), Rgba8::RED);
        // The last rect must paint over the quad centre (stream order), not
        // be flushed underneath the scene pass.
        assert_eq!(px(&dev, 16, 16), Rgba8::GREEN);
        assert_eq!(stats.draws, 3, "ui, scene and ui passes in stream order");
    }

    #[test]
    fn redundant_bind_does_not_split_batch_but_effective_bind_does() {
        let mut dev = device(32, 32);
        let key_a = MaterialKey::new(Variant::Unlit, 1).0 as u64;
        let flags = dev
            .set_state(StateUpdate::Shaders(ShaderState {
                vertex_shader: None,
                pixel_shader: Some(key_a),
            }))
            .unwrap();
        assert_eq!(flags, DirtyFlags::SHADER);
        draw_quad(&mut dev, 0);
        // Rebinding the same shader is a no-op: no dirty flags, no new pass.
        let flags = dev
            .set_state(StateUpdate::Shaders(ShaderState {
                vertex_shader: None,
                pixel_shader: Some(key_a),
            }))
            .unwrap();
        assert!(flags.is_empty());
        draw_quad(&mut dev, 0);
        let stats = dev.present().unwrap();
        assert_eq!(stats.draws, 1, "redundant bind must not split the batch");
        assert_eq!(stats.tris, 4);

        // An effective change between draws splits them into two passes.
        let key_b = MaterialKey::new(Variant::Lit1, 2).0 as u64;
        draw_quad(&mut dev, 0);
        dev.set_state(StateUpdate::Shaders(ShaderState {
            vertex_shader: None,
            pixel_shader: Some(key_b),
        }))
        .unwrap();
        draw_quad(&mut dev, 0);
        let stats = dev.present().unwrap();
        assert_eq!(stats.draws, 2, "effective bind must split the batch");
    }

    #[test]
    fn viewport_clips_2d_rects_but_not_clears() {
        let mut dev = device(32, 32);
        dev.set_state(StateUpdate::Viewports(vec![Viewport::new(
            Rect::new(0, 0, 16, 16),
            0.0,
            1.0,
        )]))
        .unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(0, 0, 32, 32),
            color: Rgba8::RED,
        })
        .unwrap();
        dev.present().unwrap();
        assert_eq!(px(&dev, 8, 8), Rgba8::RED);
        assert_eq!(px(&dev, 24, 24), Rgba8::BLACK);
    }

    #[test]
    fn scissor_clips_clears_and_rects() {
        let mut dev = device(32, 32);
        dev.set_state(StateUpdate::Scissors(vec![Scissor::new(
            true,
            Rect::new(0, 0, 8, 8),
        )]))
        .unwrap();
        assert!(dev.state().rasterizer.scissor_enabled);
        dev.execute(D3DCommand::Clear { color: Rgba8::RED })
            .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(0, 0, 32, 32),
            color: Rgba8::BLUE,
        })
        .unwrap();
        dev.present().unwrap();
        assert_eq!(
            px(&dev, 4, 4),
            Rgba8::BLUE,
            "inside scissor: rect over clear"
        );
        assert_ne!(px(&dev, 16, 16), Rgba8::BLUE, "outside scissor: untouched");
        assert_ne!(
            px(&dev, 16, 16),
            Rgba8::RED,
            "outside scissor: clear clipped"
        );
    }

    #[test]
    fn cull_modes_route_through_winding() {
        let mut dev = device(32, 32);
        let set_cull = |dev: &mut GraphicsDevice<HeapSurface>, cull: StateCullMode| {
            dev.set_state(StateUpdate::Rasterizer(RasterizerState {
                cull_mode: cull,
                ..RasterizerState::default()
            }))
            .unwrap();
        };
        let frame = |dev: &mut GraphicsDevice<HeapSurface>, indices: Vec<u32>| {
            dev.execute(D3DCommand::Clear {
                color: Rgba8::BLACK,
            })
            .unwrap();
            let (vertices, _) = quad();
            dev.execute(D3DCommand::DrawTriangles {
                vertices,
                indices,
                material: 0,
                texture: None,
            })
            .unwrap();
            dev.present().unwrap();
        };

        frame(&mut dev, vec![0, 1, 2, 0, 2, 3]);
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::WHITE,
            "default cull-back keeps front quad"
        );

        set_cull(&mut dev, StateCullMode::Front);
        frame(&mut dev, vec![0, 1, 2, 0, 2, 3]);
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::BLACK,
            "cull-front hides the front quad"
        );

        set_cull(&mut dev, StateCullMode::None);
        frame(&mut dev, vec![0, 1, 2, 0, 2, 3]);
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::WHITE,
            "cull-none keeps both windings"
        );

        // Reversed winding is a back face: visible only under Front/None.
        frame(&mut dev, vec![0, 2, 1, 0, 3, 2]);
        assert_eq!(px(&dev, 16, 16), Rgba8::WHITE);
        set_cull(&mut dev, StateCullMode::Back);
        frame(&mut dev, vec![0, 2, 1, 0, 3, 2]);
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::BLACK,
            "cull-back hides the back quad"
        );
        set_cull(&mut dev, StateCullMode::Front);
        frame(&mut dev, vec![0, 2, 1, 0, 3, 2]);
        assert_eq!(px(&dev, 16, 16), Rgba8::WHITE);
    }

    #[test]
    fn blend_disabled_overwrites_and_enabled_blends_rects() {
        let mut dev = device(32, 32);
        let translucent = Rgba8::new(255, 0, 0, 128);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(2, 2, 8, 8),
            color: translucent,
        })
        .unwrap();
        dev.present().unwrap();
        assert_eq!(
            px(&dev, 5, 5),
            translucent,
            "blend off must overwrite incl. alpha"
        );

        let mut target = BlendTargetState::default();
        target.enabled = true;
        dev.set_state(StateUpdate::Blend(BlendState::uniform(target)))
            .unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(2, 2, 8, 8),
            color: translucent,
        })
        .unwrap();
        dev.present().unwrap();
        let blended = px(&dev, 5, 5);
        assert!(
            (110..=145).contains(&blended.r),
            "alpha blend over black: {blended:?}"
        );
        assert_eq!(blended.g, 0);
        assert_eq!(blended.a, 255);
    }

    #[test]
    fn depth_never_skips_draws_and_clear_depth_splits_passes() {
        let mut dev = device(32, 32);
        let mut ds = DepthStencilState::default();
        ds.depth.func = ComparisonFunc::Never;
        dev.set_state(StateUpdate::DepthStencil(ds)).unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        draw_quad(&mut dev, 0);
        let stats = dev.present().unwrap();
        assert_eq!(px(&dev, 16, 16), Rgba8::BLACK);
        assert_eq!(stats.tris, 0);

        let mut ds = DepthStencilState::default();
        ds.depth = DepthState::default();
        dev.set_state(StateUpdate::DepthStencil(ds)).unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        draw_quad(&mut dev, 0);
        dev.execute(D3DCommand::ClearDepth { depth: 1.0 }).unwrap();
        draw_quad(&mut dev, 0);
        let stats = dev.present().unwrap();
        assert_eq!(stats.draws, 2, "clear-depth is a pass boundary");
        assert_eq!(px(&dev, 16, 16), Rgba8::WHITE);

        assert!(dev.execute(D3DCommand::ClearDepth { depth: 2.0 }).is_err());
    }

    #[test]
    fn shader_and_texture_state_route_draws() {
        let mut dev = device(32, 32);
        let raw = dev.create_texture(Texture::solid(2, 2, Rgba8::RED));
        dev.set_state(StateUpdate::Texture {
            slot: 0,
            texture: Some(raw),
        })
        .unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        draw_quad(&mut dev, 0);
        dev.present().unwrap();
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::WHITE,
            "unlit material ignores the bound texture"
        );

        let key = MaterialKey::new(Variant::UnlitTex, 0).0 as u64;
        dev.set_state(StateUpdate::Shaders(ShaderState {
            vertex_shader: None,
            pixel_shader: Some(key),
        }))
        .unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        draw_quad(&mut dev, 0);
        dev.present().unwrap();
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::RED,
            "bound pixel shader + texture slot 0"
        );
    }

    #[test]
    fn unsupported_state_combinations_fail_at_execute() {
        let mut dev = device(32, 32);
        // Non-default viewport + triangle draw: precise rejection.
        dev.set_state(StateUpdate::Viewports(vec![Viewport::new(
            Rect::new(0, 0, 16, 16),
            0.0,
            1.0,
        )]))
        .unwrap();
        let (vertices, indices) = quad();
        let pending_before = dev.pending_len();
        let err = dev
            .execute(D3DCommand::DrawTriangles {
                vertices: vertices.clone(),
                indices: indices.clone(),
                material: 0,
                texture: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("viewport"), "{err}");
        assert_eq!(
            dev.pending_len(),
            pending_before,
            "rejected draw must not queue"
        );

        dev.set_state(StateUpdate::Viewports(vec![Viewport::full(32, 32)]))
            .unwrap();
        dev.set_state(StateUpdate::Scissors(vec![Scissor::new(
            true,
            Rect::new(0, 0, 8, 8),
        )]))
        .unwrap();
        let err = dev
            .execute(D3DCommand::DrawTriangles {
                vertices,
                indices,
                material: 0,
                texture: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("scissor"), "{err}");
        dev.set_state(StateUpdate::Scissors(vec![Scissor::disabled(Rect::new(
            0, 0, 32, 32,
        ))]))
        .unwrap();

        // Invalid state values are rejected by set_state and leave state intact.
        let mut ds = DepthStencilState::default();
        ds.depth.func = ComparisonFunc::Greater;
        let err = dev.set_state(StateUpdate::DepthStencil(ds)).unwrap_err();
        assert!(err.to_string().contains("Greater"), "{err}");
        assert_eq!(dev.state().depth_stencil.depth.func, ComparisonFunc::Less);

        let err = dev
            .set_state(StateUpdate::Rasterizer(RasterizerState {
                depth_bias: 3,
                ..RasterizerState::default()
            }))
            .unwrap_err();
        assert!(err.to_string().contains("depth bias"), "{err}");

        // Stale texture handles are rejected at bind time.
        let err = dev
            .set_state(StateUpdate::Texture {
                slot: 0,
                texture: Some(0xDEAD_0000_0000_0001),
            })
            .unwrap_err();
        assert!(err.to_string().contains("not a live"), "{err}");
    }

    #[test]
    fn offscreen_render_target_binding_blocks_draws_until_unbound() {
        let mut dev = device(32, 32);
        let rt = dev
            .resources_mut()
            .create_render_target(32, 32, gfx_core::SurfaceFormat::Rgba8888)
            .unwrap();
        dev.bind_managed_render_targets(Some(rt), None).unwrap();
        assert_eq!(dev.state().render_targets.bound_count(), 1);
        let err = dev
            .execute(D3DCommand::Clear {
                color: Rgba8::BLACK,
            })
            .unwrap_err();
        assert!(err.to_string().contains("off-screen"), "{err}");
        dev.unbind_managed_render_targets().unwrap();
        assert_eq!(dev.state().render_targets.bound_count(), 0);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.present().unwrap();
    }

    #[test]
    fn snapshot_and_diff_track_device_state_across_presents() {
        let mut dev = device(32, 32);
        let baseline = dev.state_snapshot();
        assert!(dev.state().diff_since(&baseline).is_empty());

        dev.set_state(StateUpdate::Viewports(vec![Viewport::new(
            Rect::new(0, 0, 16, 16),
            0.0,
            1.0,
        )]))
        .unwrap();
        let diff = dev.state().diff_since(&baseline);
        assert_eq!(diff.len(), 1);
        assert!(matches!(
            diff.changes[0],
            crate::StateChange::Viewports { .. }
        ));
        assert_eq!(diff.dirty_flags(), DirtyFlags::VIEWPORT);
        assert!(dev.state().is_dirty());

        dev.present().unwrap();
        assert!(!dev.state().is_dirty(), "present consumes dirty flags");
        // ...but the state itself (and its diff vs the baseline) persists.
        assert_eq!(dev.state().diff_since(&baseline).len(), 1);
        assert_eq!(
            dev.state_snapshot().viewports[0].rect,
            Rect::new(0, 0, 16, 16)
        );
        assert_eq!(dev.capabilities().api, GraphicsApi::D3D11);
    }

    #[test]
    fn token_state_flows_into_the_device() {
        let mut dev = device(32, 32);
        let command = crate::d3d11::translate(
            crate::d3d11::OP_SET_VIEWPORT,
            &[0, 0, 16, 16, 0.0f32.to_bits(), 1.0f32.to_bits()],
        )
        .unwrap()
        .unwrap();
        dev.execute(command).unwrap();
        assert_eq!(dev.state().viewports[0].rect, Rect::new(0, 0, 16, 16));
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(0, 0, 32, 32),
            color: Rgba8::RED,
        })
        .unwrap();
        dev.present().unwrap();
        assert_eq!(px(&dev, 8, 8), Rgba8::RED);
        assert_eq!(px(&dev, 24, 24), Rgba8::BLACK);
    }

    #[test]
    fn managed_texture_and_sampler_binds_sync_into_state() {
        let mut dev = device(32, 32);
        let red: Vec<u8> = [255, 0, 0, 255].repeat(4);
        let tex = dev.create_resource_texture_rgba8(2, 2, &red, 1).unwrap();
        let flags = dev.bind_managed_texture(0, tex, None).unwrap();
        assert!(flags.contains(DirtyFlags::TEXTURE));
        assert_eq!(
            dev.state().textures[0],
            dev.resource_texture_engine_handle(tex).map(|h| h.to_raw())
        );

        let sampler = dev
            .resources_mut()
            .create_sampler(SamplerDesc {
                filter: FilterMode::Nearest,
                wrap: gfx_tex::Wrap::Clamp,
                mip_lod_bias: 0.0,
                min_lod: 0.0,
                max_lod: None,
            })
            .unwrap();
        let flags = dev.bind_managed_sampler(0, sampler).unwrap();
        assert!(flags.contains(DirtyFlags::SAMPLER));
        assert_eq!(dev.state().samplers[0].filter, FilterMode::Nearest);
        assert_eq!(
            dev.state().samplers[0].address_u,
            crate::device_state::AddressMode::Clamp
        );

        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        let material = MaterialKey::new(Variant::UnlitTex, 0).0;
        draw_quad(&mut dev, material);
        dev.present().unwrap();
        assert_eq!(px(&dev, 16, 16), Rgba8::RED);
    }

    #[test]
    fn sampler_clamp_routes_uvs_at_draw_time() {
        fn uv_quad() -> (Vec<Vertex>, Vec<u32>) {
            let v = |x: f32, y: f32, u: f32| {
                Vertex::new(
                    Vec3::new(x, y, 0.0),
                    Vec3::new(0.0, 0.0, 1.0),
                    Vec2::new(u, 0.5),
                    Rgba8::WHITE,
                )
            };
            (
                vec![
                    v(-0.5, -0.5, -0.5),
                    v(0.5, -0.5, 1.5),
                    v(0.5, 0.5, 1.5),
                    v(-0.5, 0.5, -0.5),
                ],
                vec![0, 1, 2, 0, 2, 3],
            )
        }
        let mut dev = device(32, 32);
        let raw = dev.create_texture(
            Texture::try_from_rgba8_no_mips(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]).unwrap(),
        );
        let material = MaterialKey::new(Variant::UnlitTex, 0).0;
        let draw = |dev: &mut GraphicsDevice<HeapSurface>| {
            let (vertices, indices) = uv_quad();
            dev.execute(D3DCommand::DrawTriangles {
                vertices,
                indices,
                material,
                texture: Some(raw),
            })
            .unwrap();
            dev.present().unwrap();
        };
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        draw(&mut dev);
        let wrapped = px(&dev, 14, 16);
        assert!(
            wrapped.b > wrapped.r,
            "repeat wraps negative-era u: {wrapped:?}"
        );

        dev.set_state(StateUpdate::Sampler {
            slot: 0,
            state: SamplerState {
                address_u: crate::device_state::AddressMode::Clamp,
                ..SamplerState::default()
            },
        })
        .unwrap();
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        draw(&mut dev);
        let clamped = px(&dev, 14, 16);
        assert!(
            clamped.r > clamped.b,
            "clamp pins u to the red texel: {clamped:?}"
        );
    }

    // -- WP3.5 trace / batching / residency / performance ----------------------

    #[test]
    fn trace_and_perf_are_recorded_per_present() {
        let mut dev = device(32, 32);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        dev.execute(D3DCommand::DrawRect {
            rect: Rect::new(1, 1, 4, 4),
            color: Rgba8::RED,
        })
        .unwrap();
        draw_quad(&mut dev, 0);
        dev.present().unwrap();

        let trace = dev.last_frame_trace();
        assert_eq!(trace.frame(), 1);
        assert!(trace.presented());
        assert_eq!(trace.count(trace::TraceEventKind::Clear), 1);
        assert!(trace.count(trace::TraceEventKind::Draw) >= 2);
        assert_eq!(trace.count(trace::TraceEventKind::Batch), 1);
        assert!(trace.to_text().contains("draw triangles="));
        assert!(trace.to_json().contains("\"kind\":\"batch\""));
        let costs = trace.costs();
        assert!(costs.total_ms.is_finite());
        assert!(costs.raster_ms.is_finite());
        assert_eq!(dev.perf_summary().frames, 1);

        dev.execute(D3DCommand::Clear { color: Rgba8::BLUE })
            .unwrap();
        dev.present().unwrap();
        assert_eq!(dev.last_frame_trace().frame(), 2);
        assert_eq!(dev.perf_summary().frames, 2);
    }

    #[test]
    fn compatible_draws_merge_and_mesh_cache_hits_across_frames() {
        let mut dev = device(32, 32);
        draw_quad(&mut dev, 0);
        draw_quad(&mut dev, 0);
        dev.present().unwrap();
        let batch = dev.last_batch_stats();
        assert_eq!(batch.submitted_draws, 2);
        assert_eq!(batch.batches, 1, "compatible draws merge into one run");
        assert_eq!(batch.triangles, 4);
        assert_eq!(dev.mesh_cache_stats().misses, 1);
        assert_eq!(dev.mesh_cache_stats().hits, 0);

        // Identical submission next frame: template hit, no rebuild.
        draw_quad(&mut dev, 0);
        draw_quad(&mut dev, 0);
        dev.present().unwrap();
        assert_eq!(dev.mesh_cache_stats().hits, 1);
        assert_eq!(dev.last_batch_stats().mesh_cache_hits, 1);

        // A different material breaks the run (two batches, one pass).
        draw_quad(&mut dev, 0);
        draw_quad(&mut dev, MaterialKey::new(Variant::Lit1, 0).0);
        dev.present().unwrap();
        assert_eq!(dev.last_batch_stats().batches, 2);
    }

    #[test]
    fn texture_update_skips_unchanged_payloads() {
        let mut dev = device(32, 32);
        let raw = dev.create_texture(Texture::solid(2, 2, Rgba8::RED));
        let outcome = dev
            .update_texture(raw, Texture::solid(2, 2, Rgba8::RED))
            .unwrap();
        assert!(matches!(
            outcome,
            TextureUpdateOutcome::SkippedUnchanged { .. }
        ));
        assert_eq!(dev.texture_residency_stats().uploads_avoided, 1);

        let outcome = dev
            .update_texture(raw, Texture::solid(2, 2, Rgba8::BLUE))
            .unwrap();
        assert!(matches!(outcome, TextureUpdateOutcome::Uploaded { .. }));
        assert_eq!(dev.texture_residency_stats().uploads_avoided, 1);

        assert!(
            dev.update_texture(
                raw.wrapping_add(1 << 32),
                Texture::solid(1, 1, Rgba8::WHITE)
            )
            .is_err()
        );
    }

    #[test]
    fn update_and_release_commands_apply_in_stream_order() {
        let mut dev = device(32, 32);
        let raw = dev.create_texture(Texture::solid(2, 2, Rgba8::RED));
        let material = MaterialKey::new(Variant::UnlitTex, 0).0;
        let textured_quad = |dev: &mut GraphicsDevice<HeapSurface>| {
            let (vertices, indices) = quad();
            dev.execute(D3DCommand::DrawTriangles {
                vertices,
                indices,
                material,
                texture: Some(raw),
            })
            .unwrap();
        };
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        textured_quad(&mut dev);
        dev.execute(D3DCommand::UpdateTexture {
            raw,
            texture: Texture::solid(2, 2, Rgba8::BLUE),
        })
        .unwrap();
        textured_quad(&mut dev);
        dev.present().unwrap();
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::BLUE,
            "second draw surfaces after the in-stream update"
        );

        // Releasing makes later textured draws degrade to untextured.
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        textured_quad(&mut dev);
        dev.execute(D3DCommand::ReleaseTexture { raw }).unwrap();
        dev.present().unwrap();
        assert_eq!(
            px(&dev, 16, 16),
            Rgba8::BLUE,
            "draw before release still samples the (updated) texels"
        );
        assert!(dev.texture(raw).is_none(), "released handle is tombstoned");
        assert!(
            dev.update_texture(raw, Texture::solid(1, 1, Rgba8::WHITE))
                .is_err()
        );
    }

    #[test]
    fn residency_budget_evicts_lru_and_pressure_respects_pins() {
        let surface = HeapSurface::new(32, 32, SurfaceFormat::Rgba8888);
        let mut config = Config::headless(32, 32);
        config.tier = Tier::Q3;
        config.threads = ThreadPolicy::Single;
        config.budget.tex_budget = 200;
        let mut dev = GraphicsDevice::new(surface, config, GraphicsApi::D3D11).unwrap();
        // 4x4 solid RGBA with mips accounts 84 bytes each.
        let t1 = dev.create_texture(Texture::solid(4, 4, Rgba8::RED));
        let t2 = dev.create_texture(Texture::solid(4, 4, Rgba8::GREEN));
        let t3 = dev.create_texture(Texture::solid(4, 4, Rgba8::BLUE));
        // Over-budget creation evicted the oldest (t1), retaining the newest.
        assert!(dev.texture(t1).is_none());
        assert!(dev.texture(t2).is_some());
        assert!(dev.texture(t3).is_some());
        assert_eq!(dev.texture_residency_stats().used_bytes, 168);

        assert!(dev.pin_texture(t3, true));
        let evicted = dev.apply_memory_pressure(residency::MemoryPressure::Critical);
        assert_eq!(evicted, 1, "only the unpinned t2 is evictable");
        assert!(dev.texture(t2).is_none());
        assert!(
            dev.texture(t3).is_some(),
            "pinned texture survives pressure"
        );
        assert!(dev.texture_residency_stats().evictions >= 2);
    }
}
