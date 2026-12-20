//! The device: owns the surface, worker pool, caches, binner, and governor.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use gfx_2d::Renderer2D;
use gfx_core::{
    Config, GfxError, Handle, InputEvent, InputRing, Result, Surface, SurfaceFormat, TILE_SIZE,
    Tier,
};
use gfx_raster::{Binner, RasterStats, TriRec};
use gfx_sched::Pool;
use gfx_shade::{DxbcPs, Lighting};
use gfx_tex::{Texture, TextureCache};

use crate::frame::Frame;
use crate::governor::{Governor, ThermalStatus};

/// Per-frame atomic counters shared by raster workers.
#[derive(Debug, Default)]
pub struct FrameCounters {
    pub px_tested: AtomicU64,
    pub px_shaded: AtomicU64,
    pub tex_fetches: AtomicU64,
    pub tris: AtomicU64,
    pub tiles: AtomicU64,
    pub draws: AtomicU64,
}

impl FrameCounters {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&self) {
        for c in [
            &self.px_tested,
            &self.px_shaded,
            &self.tex_fetches,
            &self.tris,
            &self.tiles,
            &self.draws,
        ] {
            c.store(0, Ordering::Relaxed);
        }
    }

    pub fn add(&self, s: &RasterStats) {
        self.px_tested.fetch_add(s.px_tested, Ordering::Relaxed);
        self.px_shaded.fetch_add(s.px_shaded, Ordering::Relaxed);
        self.tex_fetches.fetch_add(s.tex_fetches, Ordering::Relaxed);
    }
}

/// A CPU-only rendering device bound to a display sink.
pub struct Device<S: Surface> {
    pub(crate) surface: S,
    pub(crate) config: Config,
    pub(crate) tier: Tier,
    pub(crate) internal: Vec<u32>,
    pub(crate) internal_w: u32,
    pub(crate) internal_h: u32,
    pub(crate) use_internal: bool,
    pub(crate) pool: Pool,
    pub(crate) textures: TextureCache,
    pub(crate) renderer2d: Renderer2D,
    pub(crate) binner: Binner,
    pub(crate) tris: Vec<TriRec>,
    pub(crate) lighting: Lighting,
    pub(crate) cb_tint: [f32; 4],
    /// DXBC pixel-shader program table: `Variant::DxbcPs` triangles select
    /// slots through material-key bits 8..15 (see `gfx_shade::dispatch`).
    pub(crate) ps_programs: Vec<Option<Arc<dyn DxbcPs>>>,
    pub(crate) governor: Governor,
    pub(crate) adaptive: bool,
    pub(crate) thermal: ThermalStatus,
    pub(crate) clock: gfx_core::Clock,
    pub(crate) stats: gfx_core::Stats,
    pub(crate) frame_index: u64,
    pub(crate) input: InputRing,
    pub(crate) input_events: Vec<InputEvent>,
    pub(crate) counters: FrameCounters,
}

impl<S: Surface> Device<S> {
    /// Create a device, configure the surface geometry, and warm all pools.
    pub fn new(surface: S, mut config: Config) -> Result<Self> {
        config.validate().map_err(GfxError::InvalidConfig)?;
        let mut surface = surface;

        let (sw, sh) = surface.size();
        if sw > 0 && sh > 0 {
            config.width = sw;
            config.height = sh;
        }
        surface.set_geometry(config.width, config.height, config.format)?;

        let (iw, ih) = config.internal_size();
        let use_internal =
            (iw, ih) != (config.width, config.height) || config.format != SurfaceFormat::Rgba8888;
        let internal = if use_internal {
            vec![0u32; (iw as usize) * (ih as usize)]
        } else {
            Vec::new()
        };

        let pool = Pool::new(config.workers());
        let tex_budget = config
            .budget
            .tex_budget
            .min(config.tier.params().tex_budget);
        let textures = TextureCache::new(tex_budget);
        let max_tris = config.tier.params().max_visible_tris as usize;
        let mut binner = Binner::new(iw, ih, TILE_SIZE);
        binner.reserve(max_tris);
        let tris = Vec::with_capacity(max_tris);
        let renderer2d = Renderer2D::new();
        let lighting = Lighting::default();
        let governor = Governor::new(config.tier);
        let mut stats = gfx_core::Stats::default();
        stats.tier = config.tier;

        Ok(Self {
            surface,
            config,
            tier: config.tier,
            internal,
            internal_w: iw,
            internal_h: ih,
            use_internal,
            pool,
            textures,
            renderer2d,
            binner,
            tris,
            lighting,
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: Vec::new(),
            governor,
            adaptive: true,
            thermal: ThermalStatus::Nominal,
            clock: gfx_core::Clock::new(),
            stats,
            frame_index: 0,
            input: InputRing::new(),
            input_events: Vec::with_capacity(64),
            counters: FrameCounters::new(),
        })
    }

    /// Start a frame. Input is drained once here; the frame lazily locks the
    /// surface on its first draw so a static frame touches nothing.
    pub fn begin_frame(&mut self) -> Result<Frame<'_, S>> {
        let start = Instant::now();
        let _dt = self.clock.tick_ms();
        self.frame_index = self.frame_index.wrapping_add(1);
        self.counters.reset();
        self.input_events.clear();
        self.input.drain(&mut self.input_events);
        Ok(Frame::new(self, start))
    }

    #[must_use]
    pub fn stats(&self) -> &gfx_core::Stats {
        &self.stats
    }

    #[must_use]
    pub const fn tier(&self) -> Tier {
        self.tier
    }

    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.config
    }

    #[must_use]
    pub const fn internal_size(&self) -> (u32, u32) {
        (self.internal_w, self.internal_h)
    }

    #[must_use]
    pub fn surface(&self) -> &S {
        &self.surface
    }

    pub fn surface_mut(&mut self) -> &mut S {
        &mut self.surface
    }

    /// Consume the device and return the surface it owns.
    ///
    /// The worker pool, caches and governor are dropped; the surface (and any
    /// backing store, for [`gfx_core::Surface`] implementations that own one)
    /// survives. Tools use this to read back a finished frame.
    pub fn into_surface(self) -> S {
        self.surface
    }

    /// Insert a texture into the residency cache.
    pub fn create_texture(&mut self, texture: Texture) -> Handle<Texture> {
        self.textures.insert(texture)
    }

    #[must_use]
    pub fn texture(&self, handle: Handle<Texture>) -> Option<&Texture> {
        self.textures.get(handle)
    }

    pub fn texture_mut(&mut self, handle: Handle<Texture>) -> Option<&mut Texture> {
        self.textures.get_mut(handle)
    }

    /// Pixel-shader constant-buffer tint applied by the rasterizer.
    pub fn set_cb_tint(&mut self, tint: [f32; 4]) {
        self.cb_tint = tint;
    }

    /// Register a DXBC pixel-shader program; returns its stable table slot
    /// (`None` when the 256-slot table is full). The graphics layer owns
    /// slot reuse and clearing.
    pub fn register_ps_program(&mut self, program: Arc<dyn DxbcPs>) -> Option<u32> {
        if self.ps_programs.len() >= 256 {
            return None;
        }
        self.ps_programs.push(Some(program));
        u32::try_from(self.ps_programs.len() - 1).ok()
    }

    /// Clear one slot: triangles referencing it are skipped by dispatch.
    pub fn clear_ps_program(&mut self, slot: u32) {
        let Ok(index) = usize::try_from(slot) else {
            return;
        };
        if let Some(entry) = self.ps_programs.get_mut(index) {
            *entry = None;
        }
    }

    /// Drop every registered program (the graphics layer rebuilds the
    /// table when its program cache is reset).
    pub fn clear_ps_programs(&mut self) {
        self.ps_programs.clear();
    }

    pub fn set_lighting(&mut self, lighting: Lighting) {
        self.lighting = lighting;
    }

    #[must_use]
    pub const fn lighting(&self) -> Lighting {
        self.lighting
    }

    #[must_use]
    pub fn input(&self) -> &InputRing {
        &self.input
    }

    pub fn set_thermal(&mut self, status: ThermalStatus) {
        self.thermal = status;
    }

    pub fn set_battery_saver(&mut self, on: bool) {
        self.governor.set_battery_saver(on);
    }

    /// Enable or disable the governor's automatic tier changes.
    ///
    /// Benchmarks and golden renders pin a tier so measurements are stable and
    /// layouts built once do not go stale when the internal scale changes. The
    /// governor still records telemetry; it just does not move the tier.
    pub fn set_adaptive(&mut self, enabled: bool) {
        self.adaptive = enabled;
    }

    #[must_use]
    pub const fn is_adaptive(&self) -> bool {
        self.adaptive
    }

    /// Change quality tier. Reallocates the internal buffer and binner only at
    /// the transition, which is allowed by the allocation policy.
    pub fn set_tier(&mut self, tier: Tier) {
        if tier == self.tier {
            return;
        }
        self.tier = tier;
        self.config.tier = tier;
        self.governor.tier = tier;

        let (iw, ih) = self.config.internal_size();
        if iw != self.internal_w || ih != self.internal_h {
            self.internal_w = iw;
            self.internal_h = ih;
            self.internal = vec![0u32; (iw as usize) * (ih as usize)];
            self.binner = Binner::new(iw, ih, TILE_SIZE);
            self.binner.reserve(tier.params().max_visible_tris as usize);
        }
        self.use_internal = (iw, ih) != (self.config.width, self.config.height)
            || self.config.format != SurfaceFormat::Rgba8888;

        let budget = self.config.budget.tex_budget.min(tier.params().tex_budget);
        self.textures.evict_lru(budget);
    }
}
