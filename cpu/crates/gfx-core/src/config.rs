//! Configuration, quality tiers, and the fixed resource budget.

/// Surface pixel format. `Rgba8888` is the default; `Rgb565` is the Q0
/// bandwidth-saving path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SurfaceFormat {
    #[default]
    Rgba8888,
    Rgb565,
}

impl SurfaceFormat {
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgba8888 => 4,
            Self::Rgb565 => 2,
        }
    }
}

/// Anti-aliasing mode selected by a quality tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AaMode {
    #[default]
    Off,
    /// Post-process edge AA on the damage region only.
    Edge,
    /// 2x supersampling (Q4 only).
    Ssaa2x,
}

/// Lighting mode selected by a quality tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LightingMode {
    #[default]
    Unlit,
    /// Per-vertex Gouraud with hemispheric ambient.
    Gouraud,
    /// One directional light + ambient, per-fragment Lambert.
    Lit,
    /// Lit plus per-pixel specular (Q4 only).
    LitSpec,
}

/// Discrete quality tier. The governor is the only component that moves a
/// device between tiers; the rest of the engine reads [`TierParams`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Q0,
    Q1,
    #[default]
    Q2,
    Q3,
    Q4,
}

impl Tier {
    #[must_use]
    pub const fn index(self) -> u8 {
        match self {
            Self::Q0 => 0,
            Self::Q1 => 1,
            Self::Q2 => 2,
            Self::Q3 => 3,
            Self::Q4 => 4,
        }
    }

    #[must_use]
    pub const fn from_index(i: u8) -> Self {
        match i {
            0 => Self::Q0,
            1 => Self::Q1,
            2 => Self::Q2,
            3 => Self::Q3,
            _ => Self::Q4,
        }
    }

    #[must_use]
    pub const fn down(self) -> Self {
        Self::from_index(self.index().saturating_sub(1))
    }

    #[must_use]
    pub const fn up(self) -> Self {
        let i = self.index();
        if i >= 4 {
            Self::Q4
        } else {
            Self::from_index(i + 1)
        }
    }

    #[must_use]
    pub const fn params(self) -> TierParams {
        match self {
            Self::Q0 => TierParams {
                scale: 0.50,
                max_visible_tris: 20_000,
                tex_budget: 12 << 20,
                aa: AaMode::Off,
                lighting: LightingMode::Unlit,
                target_fps: 30,
            },
            Self::Q1 => TierParams {
                scale: 0.60,
                max_visible_tris: 40_000,
                tex_budget: 18 << 20,
                aa: AaMode::Off,
                lighting: LightingMode::Gouraud,
                target_fps: 60,
            },
            Self::Q2 => TierParams {
                scale: 0.75,
                max_visible_tris: 80_000,
                tex_budget: 24 << 20,
                aa: AaMode::Edge,
                lighting: LightingMode::Gouraud,
                target_fps: 60,
            },
            Self::Q3 => TierParams {
                scale: 1.00,
                max_visible_tris: 150_000,
                tex_budget: 32 << 20,
                aa: AaMode::Edge,
                lighting: LightingMode::Lit,
                target_fps: 60,
            },
            Self::Q4 => TierParams {
                scale: 1.00,
                max_visible_tris: 250_000,
                tex_budget: 40 << 20,
                aa: AaMode::Ssaa2x,
                lighting: LightingMode::LitSpec,
                target_fps: 60,
            },
        }
    }
}

/// Concrete knobs derived from a [`Tier`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TierParams {
    /// Internal render scale relative to the window size.
    pub scale: f32,
    /// Maximum visible triangles submitted to the binner.
    pub max_visible_tris: u32,
    /// Texture residency budget in bytes.
    pub tex_budget: usize,
    pub aa: AaMode,
    pub lighting: LightingMode,
    pub target_fps: u16,
}

impl Default for TierParams {
    fn default() -> Self {
        Tier::Q2.params()
    }
}

/// How the engine sizes its worker pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThreadPolicy {
    /// `clamp(cores - 1, 1, 6)`.
    #[default]
    Auto,
    /// Exactly this many workers (at least one).
    Fixed(u8),
    /// Single-threaded, for deterministic tests.
    Single,
}

impl ThreadPolicy {
    /// Resolve to a worker count. The render thread itself is not counted.
    #[must_use]
    pub fn resolve(self) -> usize {
        match self {
            Self::Auto => {
                let cores =
                    std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
                cores.saturating_sub(1).clamp(1, 6)
            }
            Self::Fixed(n) => usize::from(n.max(1)),
            Self::Single => 1,
        }
    }
}

/// Hard resource budget. The governor degrades quality before these are
/// breached; the memory subsystem refuses allocations past `rss_cap`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    /// Target frame CPU budget in milliseconds.
    pub cpu_ms: f32,
    /// Vsync interval in milliseconds (16.67 at 60 Hz).
    pub frame_interval_ms: f32,
    /// Soft RSS ceiling: evict LRU residency pages above this.
    pub rss_soft: usize,
    /// Hard RSS ceiling: drop quality and free optional buffers.
    pub rss_hard: usize,
    /// Absolute cap: refuse allocations, degrade to Q0.
    pub rss_cap: usize,
    /// Maximum bytes of texture residency.
    pub tex_budget: usize,
}

impl Budget {
    #[must_use]
    pub const fn balanced() -> Self {
        Self {
            cpu_ms: 12.4,
            frame_interval_ms: 16.666_667,
            rss_soft: 72 << 20,
            rss_hard: 84 << 20,
            rss_cap: 96 << 20,
            tex_budget: 24 << 20,
        }
    }

    #[must_use]
    pub const fn low_memory() -> Self {
        Self {
            cpu_ms: 12.4,
            frame_interval_ms: 16.666_667,
            rss_soft: 48 << 20,
            rss_hard: 60 << 20,
            rss_cap: 72 << 20,
            tex_budget: 12 << 20,
        }
    }

    /// Effectively unbounded, for host tests and benchmarks.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            cpu_ms: 1000.0,
            frame_interval_ms: 16.666_667,
            rss_soft: usize::MAX,
            rss_hard: usize::MAX,
            rss_cap: usize::MAX,
            tex_budget: 256 << 20,
        }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self::balanced()
    }
}

/// Device configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub format: SurfaceFormat,
    pub tier: Tier,
    pub threads: ThreadPolicy,
    pub budget: Budget,
    /// Post frames on the vsync callback; false for headless/offline rendering.
    pub vsync: bool,
    /// Start at the device's current refresh rate if known.
    pub refresh_hz: f32,
}

impl Config {
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            format: SurfaceFormat::Rgba8888,
            tier: Tier::Q2,
            threads: ThreadPolicy::Auto,
            budget: Budget::balanced(),
            vsync: true,
            refresh_hz: 60.0,
        }
    }

    #[must_use]
    pub fn headless(width: u32, height: u32) -> Self {
        Self {
            budget: Budget::unlimited(),
            vsync: false,
            ..Self::new(width, height)
        }
    }

    /// Validate the configuration, returning a human-readable reason on error.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.width == 0 || self.height == 0 {
            return Err("width and height must be non-zero");
        }
        if self.width > 8192 || self.height > 8192 {
            return Err("surface dimensions exceed 8192");
        }
        if !(self.refresh_hz.is_finite() && self.refresh_hz > 0.0) {
            return Err("refresh_hz must be finite and positive");
        }
        Ok(())
    }

    /// Worker count implied by the thread policy.
    #[must_use]
    pub fn workers(&self) -> usize {
        self.threads.resolve()
    }

    /// Internal render dimensions at the configured tier scale.
    #[must_use]
    pub fn internal_size(&self) -> (u32, u32) {
        let s = self.tier.params().scale;
        let w = ((self.width as f32) * s).round().max(1.0) as u32;
        let h = ((self.height as f32) * s).round().max(1.0) as u32;
        (w, h)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new(1280, 720)
    }
}
