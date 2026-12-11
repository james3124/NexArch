//! Texture-format conversion and safe construction helpers.
//!
//! The engine's [`gfx_tex::Texture`] is the single texture representation; this
//! module maps D3D9/DXGI formats and sampler state onto it and provides
//! non-panicking constructors for guest-supplied pixel bytes.

use gfx_core::{Handle, Rgba8};
use gfx_tex::{Format, MipLevel, Texture, Wrap};
use nexarch_common::{NexError, Result};

use crate::resources::{
    ResourceManager, ResourceState, TextureBinding, in_use_error, stale_error, state_error,
};
use crate::{gfx_error, rasterizer};

/// Map a D3D9 texture format (`D3DFMT_*`) to the CPU renderer's format.
#[must_use]
pub const fn from_d3d9(format: u32) -> Option<Format> {
    rasterizer::texture_format_d3d9(format)
}

/// Map a DXGI format to the CPU renderer's format.
#[must_use]
pub const fn from_dxgi(format: u32) -> Option<Format> {
    rasterizer::texture_format_dxgi(format)
}

/// Map D3D9 texture address mode (`D3DTADDRESS_*`) to a CPU wrap mode.
#[must_use]
pub const fn wrap_from_d3d9(value: u32) -> Option<Wrap> {
    rasterizer::wrap_d3d9(value)
}

/// Number of mip levels down to 1x1 for a power-of-two texture.
#[must_use]
pub fn mip_levels(width: u32, height: u32) -> u32 {
    if width == 0 || height == 0 {
        return 0;
    }
    let mut levels = 1;
    let mut w = width;
    let mut h = height;
    while w > 1 || h > 1 {
        w = (w / 2).max(1);
        h = (h / 2).max(1);
        levels += 1;
    }
    levels
}

/// Build an RGBA8888 texture from raw bytes without any panicking path.
pub fn from_rgba8(width: u32, height: u32, bytes: &[u8], mips: bool) -> Result<Texture> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(NexError::InvalidConfig("texture dimensions overflow"))?;
    if width == 0 || height == 0 || bytes.len() != expected {
        return Err(NexError::InvalidConfig(
            "texture data length does not match RGBA8888 dimensions",
        ));
    }
    let data = bytes.to_vec();
    let texture = if mips {
        Texture::try_from_rgba8(width, height, data)
    } else {
        Texture::try_from_rgba8_no_mips(width, height, data)
    };
    texture.map_err(gfx_error)
}

/// Build an RGB565 texture from raw little-endian 16-bit texels.
pub fn from_rgb565(width: u32, height: u32, bytes: &[u8]) -> Result<Texture> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(2))
        .ok_or(NexError::InvalidConfig("texture dimensions overflow"))?;
    if width == 0 || height == 0 || bytes.len() != expected {
        return Err(NexError::InvalidConfig(
            "texture data length does not match RGB565 dimensions",
        ));
    }
    Ok(Texture {
        width,
        height,
        format: Format::Rgb565,
        levels: vec![MipLevel::new(width, height, bytes.to_vec())],
    })
}

/// Pack a texture handle for use in `D3DCommand::DrawTriangles` or draw ops.
#[must_use]
pub const fn raw_handle(handle: Handle<Texture>) -> u64 {
    handle.to_raw()
}

/// A texture binding with its addressing mode, as produced by a D3D sampler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureSlot {
    pub raw: u64,
    pub wrap: Wrap,
}

impl TextureSlot {
    #[must_use]
    pub const fn new(handle: Handle<Texture>, wrap: Wrap) -> Self {
        Self {
            raw: handle.to_raw(),
            wrap,
        }
    }
}

/// Convert a decoded texel to a CPU color (useful for format-conversion tests).
#[must_use]
pub fn rgb565_color(word: u16) -> Rgba8 {
    gfx_tex::rgb565_to_rgba(word)
}

// ---------------------------------------------------------------------------
// WP3.2 managed textures & samplers
// ---------------------------------------------------------------------------

/// Maximum managed texture dimension (matches `gfx_core::Config` surface cap).
pub const MAX_TEXTURE_DIMENSION: u32 = 8192;

/// How a managed texture may be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureUsage {
    /// Sampled by shaders after a transition to `ShaderResource`.
    ShaderResource,
    /// CPU upload / copy scratch; cannot be bound as a sampled texture.
    Staging,
}

impl TextureUsage {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ShaderResource => "shader-resource",
            Self::Staging => "staging",
        }
    }

    #[must_use]
    pub const fn initial_state(self) -> ResourceState {
        match self {
            Self::ShaderResource => ResourceState::ShaderResource,
            Self::Staging => ResourceState::CopyDestination,
        }
    }
}

/// Stable name for a CPU texture format.
#[must_use]
pub const fn format_name(format: Format) -> &'static str {
    match format {
        Format::Rgba8 => "rgba8",
        Format::Rgb565 => "rgb565",
        Format::R8 => "r8",
        Format::Bc1 => "bc1",
    }
}

/// Formats the CPU renderer can sample directly.
#[must_use]
pub const fn supported_texture_formats() -> [Format; 4] {
    [Format::Rgba8, Format::Rgb565, Format::R8, Format::Bc1]
}

/// Dimensions of mip `lod` in a chain starting at `width` x `height`:
/// successive halving, rounding down, never below 1.
#[must_use]
pub const fn mip_dimensions(width: u32, height: u32, lod: u32) -> (u32, u32) {
    let mut w = width;
    let mut h = height;
    let mut i = 0;
    while i < lod {
        w /= 2;
        if w == 0 {
            w = 1;
        }
        h /= 2;
        if h == 0 {
            h = 1;
        }
        i += 1;
    }
    (w, h)
}

/// Exact encoded byte length of one level. `None` only on overflow — BC1
/// levels are sized by padded 4x4 blocks.
#[must_use]
pub fn expected_level_bytes(format: Format, width: u32, height: u32) -> Option<usize> {
    let texels = (width as usize).checked_mul(height as usize)?;
    match format {
        Format::Rgba8 => texels.checked_mul(4),
        Format::Rgb565 => texels.checked_mul(2),
        Format::R8 => Some(texels),
        Format::Bc1 => {
            let blocks_x = width.div_ceil(4) as usize;
            let blocks_y = height.div_ceil(4) as usize;
            blocks_x.checked_mul(blocks_y)?.checked_mul(8)
        }
    }
}

/// A diagnostic for a rejected format choice: what was asked for, why it is
/// unsupported here, and what to use instead where a valid fallback exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatDiagnostic {
    /// API family the code came from (`"d3d9"`, `"dxgi"`, `"cpu"`, …).
    pub api: &'static str,
    /// Raw format code, when the request came from a wire format table.
    pub code: Option<u32>,
    pub requested: String,
    pub reason: String,
    pub suggestion: String,
}

impl core::fmt::Display for FormatDiagnostic {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "unsupported {} texture format {}: {}; suggestion: {}",
            self.api, self.requested, self.reason, self.suggestion
        )
    }
}

impl FormatDiagnostic {
    #[must_use]
    pub fn to_error(&self) -> NexError {
        NexError::Graphics(format!("{self}"))
    }
}

/// Diagnostic for an unmapped D3D9 (`D3DFMT_*`) code, or `None` if supported.
#[must_use]
pub fn d3d9_format_diagnostic(code: u32) -> Option<FormatDiagnostic> {
    from_d3d9(code).map(|_| ()).map_or_else(
        || {
            Some(FormatDiagnostic {
                api: "d3d9",
                code: Some(code),
                requested: format!("D3DFMT {code} ({code:#x})"),
                reason: "no CPU-renderer equivalent exists in gfx-tex".to_string(),
                suggestion: "convert at upload to A8R8G8B8 (21, Rgba8), R5G6B5 (23, Rgb565), \
                     L8 (40, R8) or DXT1 (Bc1)"
                    .to_string(),
            })
        },
        |_| None,
    )
}

/// Diagnostic for an unmapped DXGI code, or `None` if supported. Known
/// 16-bit-per-channel formats get a specific reason instead of a generic one.
#[must_use]
pub fn dxgi_format_diagnostic(code: u32) -> Option<FormatDiagnostic> {
    if from_dxgi(code).is_some() {
        return None;
    }
    let (reason, suggestion) = if code == rasterizer::dxgi_format::R16G16B16A16_UNORM {
        (
            "16-bit-per-channel formats have no CPU sampling path".to_string(),
            "convert at upload to R8G8B8A8_UNORM (28, Rgba8)".to_string(),
        )
    } else {
        (
            "no CPU-renderer equivalent exists in gfx-tex".to_string(),
            "convert at upload to R8G8B8A8_UNORM (28), B8G8R8A8_UNORM (87) \
             or BC1_UNORM (71)"
                .to_string(),
        )
    };
    Some(FormatDiagnostic {
        api: "dxgi",
        code: Some(code),
        requested: format!("DXGI_FORMAT {code}"),
        reason,
        suggestion,
    })
}

/// Map a D3D9 format code or fail with a [`FormatDiagnostic`] error.
pub fn require_d3d9_format(code: u32) -> Result<Format> {
    match from_d3d9(code) {
        Some(format) => Ok(format),
        None => Err(d3d9_format_diagnostic(code).map_or_else(
            || NexError::Unsupported("d3d9 texture format"),
            |d| d.to_error(),
        )),
    }
}

/// Map a DXGI format code or fail with a [`FormatDiagnostic`] error.
pub fn require_dxgi_format(code: u32) -> Result<Format> {
    match from_dxgi(code) {
        Some(format) => Ok(format),
        None => Err(dxgi_format_diagnostic(code).map_or_else(
            || NexError::Unsupported("dxgi texture format"),
            |d| d.to_error(),
        )),
    }
}

/// Diagnostic when `format` cannot serve `usage`, or `None` if it can.
#[must_use]
pub fn texture_usage_diagnostic(format: Format, usage: TextureUsage) -> Option<FormatDiagnostic> {
    // Every gfx-tex format is sampleable; usage restrictions that do exist
    // (BC1/R8 as render targets) are diagnosed by the framebuffer module.
    let _ = usage;
    let _ = format;
    None
}

/// Validate a whole [`Texture`] for managed ownership: dimensions, level
/// chain shape and exact per-level byte lengths. Never silently accepted:
/// a level whose bytes do not match its format/dimensions is an error.
pub fn validate_texture(texture: &Texture) -> Result<()> {
    if texture.width == 0 || texture.height == 0 {
        return Err(NexError::InvalidConfig(
            "texture dimensions must be non-zero",
        ));
    }
    if texture.width > MAX_TEXTURE_DIMENSION || texture.height > MAX_TEXTURE_DIMENSION {
        return Err(NexError::Graphics(format!(
            "texture dimensions {}x{} exceed the {MAX_TEXTURE_DIMENSION} cap",
            texture.width, texture.height
        )));
    }
    if texture.levels.is_empty() {
        return Err(NexError::InvalidConfig("texture has no mip levels"));
    }
    let full_chain = mip_levels(texture.width, texture.height);
    if texture.levels.len() as u32 > full_chain {
        return Err(NexError::Graphics(format!(
            "texture has {} levels but {}x{} only supports {full_chain}",
            texture.levels.len(),
            texture.width,
            texture.height
        )));
    }
    for (lod, level) in texture.levels.iter().enumerate() {
        let (ew, eh) = mip_dimensions(texture.width, texture.height, lod as u32);
        if level.width != ew || level.height != eh {
            return Err(NexError::Graphics(format!(
                "mip level {lod} is {}x{} but the chain requires {ew}x{eh}",
                level.width, level.height
            )));
        }
        let Some(expected) = expected_level_bytes(texture.format, ew, eh) else {
            return Err(NexError::Graphics(
                "texture level size overflows".to_string(),
            ));
        };
        if level.data.len() != expected {
            return Err(NexError::Graphics(format!(
                "mip level {lod} ({}) has {} bytes but {ew}x{eh} requires {expected}; \
                 refusing {} data",
                format_name(texture.format),
                level.data.len(),
                format_name(texture.format)
            )));
        }
    }
    Ok(())
}

/// Texture filtering behaviour of a [`SamplerDesc`].
///
/// `Anisotropic` is recognised so device-state validation can reject it
/// explicitly: the CPU sampler has no anisotropic path, and silently
/// downgrading it to trilinear would change the image without a diagnostic.
/// [`SamplerDesc::validate`] therefore refuses it (use `Trilinear`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilterMode {
    Nearest,
    Bilinear,
    Trilinear,
    Anisotropic,
}

impl FilterMode {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nearest => "nearest",
            Self::Bilinear => "bilinear",
            Self::Trilinear => "trilinear",
            Self::Anisotropic => "anisotropic",
        }
    }

    /// Compact token used by D3D state translation tables
    /// (`0` nearest, `1` bilinear, `2` trilinear, `3` anisotropic).
    #[must_use]
    pub const fn to_token(self) -> u32 {
        match self {
            Self::Nearest => 0,
            Self::Bilinear => 1,
            Self::Trilinear => 2,
            Self::Anisotropic => 3,
        }
    }

    /// Inverse of [`FilterMode::to_token`]; `None` for undecodable tokens.
    #[must_use]
    pub const fn from_token(token: u32) -> Option<Self> {
        match token {
            0 => Some(Self::Nearest),
            1 => Some(Self::Bilinear),
            2 => Some(Self::Trilinear),
            3 => Some(Self::Anisotropic),
            _ => None,
        }
    }
}

/// Sampler state bound alongside a texture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerDesc {
    pub filter: FilterMode,
    pub wrap: Wrap,
    /// Added to the requested LOD before clamping; must be finite.
    pub mip_lod_bias: f32,
    pub min_lod: f32,
    /// `None` means unbounded (up to the deepest level).
    pub max_lod: Option<f32>,
}

impl Default for SamplerDesc {
    fn default() -> Self {
        Self {
            filter: FilterMode::Bilinear,
            wrap: Wrap::Clamp,
            mip_lod_bias: 0.0,
            min_lod: 0.0,
            max_lod: None,
        }
    }
}

impl SamplerDesc {
    #[must_use]
    pub const fn new(filter: FilterMode, wrap: Wrap) -> Self {
        Self {
            filter,
            wrap,
            mip_lod_bias: 0.0,
            min_lod: 0.0,
            max_lod: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.filter == FilterMode::Anisotropic {
            return Err(NexError::Graphics(
                "anisotropic filtering has no CPU sampler path; use Trilinear".to_string(),
            ));
        }
        if !self.mip_lod_bias.is_finite() || !self.min_lod.is_finite() {
            return Err(NexError::Graphics(
                "sampler LOD bias/min must be finite".to_string(),
            ));
        }
        if self.min_lod < 0.0 {
            return Err(NexError::Graphics(
                "sampler min_lod must be non-negative".to_string(),
            ));
        }
        if let Some(max) = self.max_lod {
            if !max.is_finite() || max < self.min_lod {
                return Err(NexError::Graphics(format!(
                    "sampler max_lod {max} is not finite or is below min_lod {}",
                    self.min_lod
                )));
            }
        }
        Ok(())
    }

    /// Effective LOD for a sample: `lod + bias`, clamped to `[min, max]`.
    #[must_use]
    pub fn resolve_lod(&self, lod: f32) -> f32 {
        let base = if lod.is_finite() {
            lod
        } else if lod.is_nan() {
            self.min_lod
        } else {
            f32::MAX
        };
        let biased = base + self.mip_lod_bias;
        let ceiling = self.max_lod.unwrap_or(f32::MAX);
        biased.clamp(self.min_lod, ceiling)
    }
}

/// A managed sampler object.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sampler {
    desc: SamplerDesc,
    version: u64,
}

impl Sampler {
    #[must_use]
    pub const fn desc(&self) -> SamplerDesc {
        self.desc
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }
}

/// Generational handle to a managed [`ManagedTexture`].
pub type TextureHandle = Handle<ManagedTexture>;
/// Generational handle to a managed [`Sampler`].
pub type SamplerHandle = Handle<Sampler>;

/// A texture owned by [`ResourceManager`] with validated levels, usage and
/// state. The underlying [`Texture`] is exposed read-only; mutations go
/// through manager operations so budget/version accounting stays correct.
#[derive(Clone, Debug, PartialEq)]
pub struct ManagedTexture {
    texture: Texture,
    usage: TextureUsage,
    state: ResourceState,
    version: u64,
}

impl ManagedTexture {
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.texture.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.texture.height
    }

    #[must_use]
    pub const fn format(&self) -> Format {
        self.texture.format
    }

    #[must_use]
    pub fn levels(&self) -> &[MipLevel] {
        &self.texture.levels
    }

    #[must_use]
    pub fn level_count(&self) -> usize {
        self.texture.levels.len()
    }

    #[must_use]
    pub fn level(&self, lod: u32) -> Option<&MipLevel> {
        self.texture.level(lod)
    }

    #[must_use]
    pub fn bytes(&self) -> usize {
        self.texture.bytes()
    }

    #[must_use]
    pub const fn usage(&self) -> TextureUsage {
        self.usage
    }

    #[must_use]
    pub const fn state(&self) -> ResourceState {
        self.state
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// The engine texture payload (for mirroring into `gfx-engine`).
    #[must_use]
    pub const fn texture(&self) -> &Texture {
        &self.texture
    }
}

/// Snapshot metadata for one managed texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureInfo {
    pub handle: TextureHandle,
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub level_count: usize,
    pub size_bytes: usize,
    pub usage: TextureUsage,
    pub generation: u32,
    pub version: u64,
    pub state: ResourceState,
}

/// Snapshot metadata for one sampler.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerInfo {
    pub handle: SamplerHandle,
    pub desc: SamplerDesc,
    pub generation: u32,
    pub version: u64,
}

fn texture_stale(handle: TextureHandle) -> NexError {
    stale_error("texture", handle.index(), handle.generation())
}

fn sampler_stale(handle: SamplerHandle) -> NexError {
    stale_error("sampler", handle.index(), handle.generation())
}

impl ResourceManager {
    /// Create a managed texture from a validated engine [`Texture`],
    /// charging the texture budget for its total level bytes.
    pub fn create_texture(
        &mut self,
        texture: Texture,
        usage: TextureUsage,
    ) -> Result<TextureHandle> {
        validate_texture(&texture)?;
        self.check_texture_budget(texture.bytes())?;
        let managed = ManagedTexture {
            texture,
            usage,
            state: usage.initial_state(),
            version: 1,
        };
        Ok(self.textures.insert(managed))
    }

    /// Create an `Rgba8` texture from raw base-level bytes.
    /// `requested_mip_levels`: 0 = full chain to 1x1, otherwise exactly that
    /// many levels (1 = base only); more than the full chain is an error.
    pub fn create_texture_rgba8(
        &mut self,
        width: u32,
        height: u32,
        bytes: &[u8],
        requested_mip_levels: u32,
        usage: TextureUsage,
    ) -> Result<TextureHandle> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| NexError::Graphics("texture dimensions overflow".to_string()))?;
        if width == 0 || height == 0 || bytes.len() != expected {
            return Err(NexError::Graphics(format!(
                "RGBA8 upload is {} bytes but {width}x{height} requires {expected}",
                bytes.len()
            )));
        }
        let full = mip_levels(width, height);
        if requested_mip_levels > full {
            return Err(NexError::Graphics(format!(
                "requested {requested_mip_levels} mip levels but {width}x{height} supports {full}"
            )));
        }
        // 0 means the full chain; 1 means base level only.
        let mut texture = if requested_mip_levels == 1 {
            Texture::try_from_rgba8_no_mips(width, height, bytes.to_vec()).map_err(gfx_error)?
        } else {
            Texture::try_from_rgba8(width, height, bytes.to_vec()).map_err(gfx_error)?
        };
        if requested_mip_levels > 1 {
            texture.levels.truncate(requested_mip_levels as usize);
        }
        self.create_texture(texture, usage)
    }

    /// Create a texture in an arbitrary supported format from explicit
    /// per-level data; every level is validated against the format.
    pub fn create_texture_with_levels(
        &mut self,
        width: u32,
        height: u32,
        format: Format,
        levels: Vec<MipLevel>,
        usage: TextureUsage,
    ) -> Result<TextureHandle> {
        let texture = Texture {
            width,
            height,
            format,
            levels,
        };
        self.create_texture(texture, usage)
    }

    /// Convenience solid-color `Rgba8` texture with a full mip chain.
    pub fn create_solid_texture(
        &mut self,
        width: u32,
        height: u32,
        color: Rgba8,
        usage: TextureUsage,
    ) -> Result<TextureHandle> {
        if width == 0 || height == 0 {
            return Err(NexError::InvalidConfig(
                "texture dimensions must be non-zero",
            ));
        }
        self.create_texture(Texture::solid(width, height, color), usage)
    }

    /// Resolve a live managed texture or report it stale.
    pub fn texture(&self, handle: TextureHandle) -> Result<&ManagedTexture> {
        self.textures
            .get(handle)
            .ok_or_else(|| texture_stale(handle))
    }

    pub fn texture_info(&self, handle: TextureHandle) -> Result<TextureInfo> {
        let texture = self.texture(handle)?;
        Ok(TextureInfo {
            handle,
            width: texture.width(),
            height: texture.height(),
            format: texture.format(),
            level_count: texture.level_count(),
            size_bytes: texture.bytes(),
            usage: texture.usage(),
            generation: handle.generation(),
            version: texture.version(),
            state: texture.state(),
        })
    }

    /// Replace one mip level's bytes. The byte count must match the level's
    /// format/dimensions exactly; the texture must be in a CPU-writable
    /// state (`ShaderResource` or `CopyDestination`).
    pub fn upload_texture_level(
        &mut self,
        handle: TextureHandle,
        lod: u32,
        bytes: &[u8],
    ) -> Result<()> {
        let texture = self
            .textures
            .get_mut(handle)
            .ok_or_else(|| texture_stale(handle))?;
        if !matches!(
            texture.state,
            ResourceState::ShaderResource | ResourceState::CopyDestination
        ) {
            return Err(state_error(
                "texture",
                texture.state,
                ResourceState::ShaderResource,
            ));
        }
        let (lw, lh) = mip_dimensions(texture.texture.width, texture.texture.height, lod);
        let Some(level) = texture.texture.levels.get_mut(lod as usize) else {
            return Err(NexError::Graphics(format!(
                "texture has {} mip levels; level {lod} does not exist",
                texture.texture.levels.len()
            )));
        };
        if level.width != lw || level.height != lh {
            return Err(NexError::Graphics(format!(
                "stored level {lod} is {}x{} but the chain requires {lw}x{lh}",
                level.width, level.height
            )));
        }
        let expected = expected_level_bytes(texture.texture.format, lw, lh)
            .ok_or_else(|| NexError::Graphics("texture level size overflows".to_string()))?;
        if bytes.len() != expected {
            return Err(NexError::Graphics(format!(
                "level {lod} upload is {} bytes but {} {lw}x{lh} requires {expected}",
                bytes.len(),
                format_name(texture.texture.format)
            )));
        }
        level.data.copy_from_slice(bytes);
        texture.version = texture.version.wrapping_add(1);
        Ok(())
    }

    /// Upload the base level from `Rgba8` bytes. Only defined for `Rgba8`
    /// textures — other formats are rejected rather than silently converted.
    pub fn upload_texture_rgba8(
        &mut self,
        handle: TextureHandle,
        lod: u32,
        rgba_bytes: &[u8],
    ) -> Result<()> {
        let format = self.texture(handle)?.format();
        if format != Format::Rgba8 {
            return Err(NexError::Graphics(format!(
                "texture format is {}; upload {}-encoded bytes with \
                 upload_texture_level or recreate it as Rgba8",
                format_name(format),
                format_name(format)
            )));
        }
        self.upload_texture_level(handle, lod, rgba_bytes)
    }

    /// Regenerate the full mip chain from level 0 (`Rgba8` textures only).
    /// The budget delta is checked before anything changes; the format is
    /// never silently converted (BC1/Rgb565/R8 need explicit levels or a
    /// new Rgba8 texture).
    pub fn generate_texture_mips(&mut self, handle: TextureHandle) -> Result<usize> {
        let old_bytes = self.texture(handle)?.bytes();
        let mut regenerated = {
            let texture = self.texture(handle)?;
            if texture.format() != Format::Rgba8 {
                return Err(NexError::Graphics(format!(
                    "mip generation for {} textures would require a format conversion; \
                     supply explicit levels or recreate as Rgba8",
                    format_name(texture.format())
                )));
            }
            if texture.state() == ResourceState::RenderTarget {
                return Err(state_error(
                    "texture",
                    texture.state(),
                    ResourceState::ShaderResource,
                ));
            }
            let mut clone = texture.texture().clone();
            clone.generate_mips();
            clone
        };
        let new_bytes = regenerated.bytes();
        self.check_texture_budget_delta(old_bytes, new_bytes)?;
        let levels = regenerated.levels.len();
        // generate_mips keeps the format for Rgba8 input.
        regenerated.format = Format::Rgba8;
        let texture = self
            .textures
            .get_mut(handle)
            .ok_or_else(|| texture_stale(handle))?;
        texture.texture = regenerated;
        texture.version = texture.version.wrapping_add(1);
        Ok(levels)
    }

    /// Explicitly transition a texture's state. The expected current state
    /// must match, and bound textures must be unbound first.
    pub fn transition_texture(
        &mut self,
        handle: TextureHandle,
        expected: ResourceState,
        new_state: ResourceState,
    ) -> Result<()> {
        if self.texture_is_bound(handle) {
            return Err(in_use_error("texture"));
        }
        let texture = self
            .textures
            .get_mut(handle)
            .ok_or_else(|| texture_stale(handle))?;
        if texture.state != expected {
            return Err(state_error("texture", texture.state, expected));
        }
        if new_state == ResourceState::ShaderResource
            && texture.usage != TextureUsage::ShaderResource
        {
            return Err(NexError::Graphics(
                "a staging texture cannot transition to shader-resource; \
                 recreate it with TextureUsage::ShaderResource"
                    .to_string(),
            ));
        }
        texture.state = new_state;
        Ok(())
    }

    /// Destroy a managed texture, reclaiming its budget. Rejected while
    /// bound in any slot.
    pub fn destroy_texture(&mut self, handle: TextureHandle) -> Result<ManagedTexture> {
        let texture = self.texture(handle)?;
        let _ = texture;
        if self.texture_is_bound(handle) {
            return Err(in_use_error("texture"));
        }
        self.textures
            .remove(handle)
            .ok_or_else(|| texture_stale(handle))
    }

    // -- samplers --------------------------------------------------------------

    pub fn create_sampler(&mut self, desc: SamplerDesc) -> Result<SamplerHandle> {
        desc.validate()?;
        Ok(self.samplers.insert(Sampler { desc, version: 1 }))
    }

    pub fn sampler(&self, handle: SamplerHandle) -> Result<&Sampler> {
        self.samplers
            .get(handle)
            .ok_or_else(|| sampler_stale(handle))
    }

    pub fn sampler_info(&self, handle: SamplerHandle) -> Result<SamplerInfo> {
        let sampler = self.sampler(handle)?;
        Ok(SamplerInfo {
            handle,
            desc: sampler.desc,
            generation: handle.generation(),
            version: sampler.version,
        })
    }

    pub fn destroy_sampler(&mut self, handle: SamplerHandle) -> Result<Sampler> {
        let _ = self.sampler(handle)?;
        if self.sampler_is_bound(handle) {
            return Err(in_use_error("sampler"));
        }
        self.samplers
            .remove(handle)
            .ok_or_else(|| sampler_stale(handle))
    }

    // -- bindings --------------------------------------------------------------

    /// Bind a texture (and optional sampler) in `slot`. The texture must be
    /// live, `ShaderResource`-usage, and currently in `ShaderResource` state;
    /// a stale sampler handle is rejected here instead of at draw time.
    pub fn bind_texture(
        &mut self,
        slot: u32,
        texture: TextureHandle,
        sampler: Option<SamplerHandle>,
    ) -> Result<()> {
        let managed = self.texture(texture)?;
        if managed.usage() != TextureUsage::ShaderResource {
            return Err(NexError::Graphics(format!(
                "texture usage is {}; only shader-resource textures can be sampled",
                managed.usage().name()
            )));
        }
        if managed.state() != ResourceState::ShaderResource {
            return Err(state_error(
                "texture",
                managed.state(),
                ResourceState::ShaderResource,
            ));
        }
        if let Some(sampler_handle) = sampler {
            let _ = self.sampler(sampler_handle)?;
        }
        self.bindings
            .textures
            .insert(slot, TextureBinding { texture, sampler });
        Ok(())
    }

    pub fn unbind_texture(&mut self, slot: u32) -> bool {
        self.bindings.textures.remove(&slot).is_some()
    }

    #[must_use]
    pub fn bound_texture(&self, slot: u32) -> Option<TextureBinding> {
        self.bindings.textures.get(&slot).copied()
    }

    /// Sample a managed texture through a sampler: filter picks
    /// nearest/bilinear/trilinear sampling, the sampler's wrap addresses
    /// out-of-range coordinates, and its LOD bias/clamp resolve `lod`.
    pub fn sample_texture(
        &self,
        texture: TextureHandle,
        sampler: SamplerHandle,
        u: f32,
        v: f32,
        lod: f32,
    ) -> Result<Rgba8> {
        let managed = self.texture(texture)?;
        let desc = self.sampler(sampler)?.desc();
        // Unreachable through create_sampler (validate rejects it), but a
        // desc obtained any other way must fail loudly, not downgrade.
        if desc.filter == FilterMode::Anisotropic {
            return Err(NexError::Graphics(
                "anisotropic filtering has no CPU sampler path; use Trilinear".to_string(),
            ));
        }
        let resolved = desc.resolve_lod(lod);
        let engine = managed.texture();
        Ok(match desc.filter {
            FilterMode::Nearest => engine.sample_nearest(u, v, desc.wrap),
            FilterMode::Bilinear => engine.sample_bilinear(u, v, desc.wrap),
            FilterMode::Trilinear | FilterMode::Anisotropic => {
                engine.sample(u, v, resolved, desc.wrap)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::HandleArena;

    #[test]
    fn format_and_wrap_tables() {
        assert_eq!(
            from_d3d9(rasterizer::d3d9_format::A8R8G8B8),
            Some(Format::Rgba8)
        );
        assert_eq!(from_d3d9(rasterizer::d3d9_format::DXT1), Some(Format::Bc1));
        assert_eq!(
            from_dxgi(rasterizer::dxgi_format::B8G8R8A8_UNORM),
            Some(Format::Rgba8)
        );
        assert_eq!(from_dxgi(999), None);
        assert_eq!(wrap_from_d3d9(1), Some(Wrap::Clamp));
        assert_eq!(wrap_from_d3d9(3), Some(Wrap::Repeat));
        assert_eq!(wrap_from_d3d9(7), None);
    }

    #[test]
    fn mip_counts() {
        assert_eq!(mip_levels(0, 4), 0);
        assert_eq!(mip_levels(1, 1), 1);
        assert_eq!(mip_levels(4, 2), 3);
        assert_eq!(mip_levels(8, 8), 4);
    }

    #[test]
    fn constructors_validate_lengths_and_produce_reality() {
        let pixels = vec![0xFFu8; 4 * 4 * 4];
        let tex = from_rgba8(4, 4, &pixels, true).unwrap();
        assert_eq!(tex.levels.len(), mip_levels(4, 4) as usize);
        assert_eq!(tex.sample(0.5, 0.5, 0.0, Wrap::Clamp), Rgba8::WHITE);
        assert!(from_rgba8(4, 4, &pixels[..3], false).is_err());
        let short = vec![0u8; 4];
        assert!(from_rgb565(4, 4, &short).is_err());
        let tex565 = from_rgb565(2, 1, &[0, 0xF8, 0, 0]).unwrap();
        assert_eq!(tex565.format, Format::Rgb565);
        assert_eq!(rgb565_color(0xF800), Rgba8::RED);
    }

    #[test]
    fn slots_carry_raw_handles() {
        let mut arena: HandleArena<Texture> = HandleArena::new();
        let handle = arena.insert(Texture::solid(1, 1, Rgba8::RED));
        let slot = TextureSlot::new(handle, Wrap::Repeat);
        assert_eq!(slot.raw, raw_handle(handle));
        assert_eq!(arena.get(Handle::from_raw(slot.raw)).is_some(), true);
    }

    fn two_tone_rgba() -> Vec<u8> {
        // 2x1: red, blue.
        vec![255, 0, 0, 255, 0, 0, 255, 255]
    }

    #[test]
    fn managed_texture_create_upload_bind_destroy_reuse() {
        let mut m = ResourceManager::with_budgets(4096, 4096);
        let tex = m
            .create_texture_rgba8(2, 1, &two_tone_rgba(), 1, TextureUsage::ShaderResource)
            .unwrap();
        let info = m.texture_info(tex).unwrap();
        assert_eq!(info.format, Format::Rgba8);
        assert_eq!(info.level_count, 1);
        assert_eq!(info.size_bytes, 8);
        assert_eq!(m.budget_snapshot().texture_bytes, 8);

        let sampler = m
            .create_sampler(SamplerDesc::new(FilterMode::Nearest, Wrap::Repeat))
            .unwrap();
        m.bind_texture(0, tex, Some(sampler)).unwrap();
        assert_eq!(m.bound_texture(0).unwrap().texture, tex);
        // Bound texture + sampler cannot be destroyed.
        assert!(m.destroy_texture(tex).is_err());
        assert!(m.destroy_sampler(sampler).is_err());

        // Upload wrong lengths / missing levels are rejected untouched.
        assert!(m.upload_texture_rgba8(tex, 0, &[1, 2, 3]).is_err());
        assert!(m.upload_texture_rgba8(tex, 1, &two_tone_rgba()).is_err());
        m.upload_texture_rgba8(tex, 0, &vec![0, 255, 0, 255, 255, 255, 0, 255])
            .unwrap();
        assert_eq!(m.texture(tex).unwrap().version(), 2);
        assert!(m.unbind_texture(0));
        assert!(m.bound_texture(0).is_none());

        // Destroy + reuse: stale handle must not alias the recycled slot.
        let stale = tex;
        m.destroy_texture(tex).unwrap();
        m.destroy_sampler(sampler).unwrap();
        assert_eq!(m.budget_snapshot().texture_bytes, 0);
        let tex2 = m
            .create_texture_rgba8(2, 1, &two_tone_rgba(), 1, TextureUsage::ShaderResource)
            .unwrap();
        assert_eq!(tex2.index(), stale.index());
        assert_ne!(tex2, stale);
        assert!(m.texture(stale).is_err());
        assert!(m.bind_texture(1, stale, None).is_err());
        // Forged generation also rejected.
        let forged = Handle::<ManagedTexture>::from_raw(tex2.to_raw().wrapping_add(1 << 32));
        assert!(m.texture(forged).is_err());
    }

    #[test]
    fn mip_creation_generation_and_budget() {
        let mut m = ResourceManager::with_budgets(4096, 4096);
        // Full chain for 4x4 = 3 levels, charged 64+16+4 bytes.
        let tex = m
            .create_texture_rgba8(4, 4, &vec![255u8; 64], 0, TextureUsage::ShaderResource)
            .unwrap();
        assert_eq!(m.texture_info(tex).unwrap().level_count, 3);
        assert_eq!(m.texture_info(tex).unwrap().size_bytes, 84);
        // Requesting more levels than the chain is an error.
        assert!(
            m.create_texture_rgba8(4, 4, &vec![255u8; 64], 9, TextureUsage::ShaderResource)
                .is_err()
        );

        // Single level, then generate mips within budget.
        let single = m
            .create_texture_rgba8(4, 4, &vec![255u8; 64], 1, TextureUsage::ShaderResource)
            .unwrap();
        assert_eq!(m.generate_texture_mips(single).unwrap(), 3);
        assert_eq!(m.texture(single).unwrap().level_count(), 3);

        // BC1: mip generation must not silently convert the format.
        let bc1_block = [0u8; 8];
        let bc1 = m
            .create_texture_with_levels(
                4,
                4,
                Format::Bc1,
                vec![MipLevel::new(4, 4, bc1_block.to_vec())],
                TextureUsage::ShaderResource,
            )
            .unwrap();
        assert!(m.generate_texture_mips(bc1).is_err());
        assert_eq!(m.texture(bc1).unwrap().format(), Format::Bc1);
        // Wrong BC1 level size is rejected at creation.
        assert!(
            m.create_texture_with_levels(
                4,
                4,
                Format::Bc1,
                vec![MipLevel::new(4, 4, vec![0; 7])],
                TextureUsage::ShaderResource,
            )
            .is_err()
        );

        // Budget: generation that would exceed the cap leaves texture intact.
        let mut tight = ResourceManager::with_budgets(4096, 64);
        let t = tight
            .create_texture_rgba8(4, 4, &vec![255u8; 64], 1, TextureUsage::ShaderResource)
            .unwrap();
        assert!(tight.generate_texture_mips(t).is_err());
        assert_eq!(tight.texture(t).unwrap().level_count(), 1);
    }

    #[test]
    fn sampler_filters_wrap_and_lod() {
        let mut m = ResourceManager::new();
        // 2x2 checker-ish RGBA, single level via nearest expectations.
        let data = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            255, 255, 255, 255, // white
        ];
        let tex = m
            .create_texture_rgba8(2, 2, &data, 1, TextureUsage::ShaderResource)
            .unwrap();
        let nearest_repeat = m
            .create_sampler(SamplerDesc::new(FilterMode::Nearest, Wrap::Repeat))
            .unwrap();
        let nearest_clamp = m
            .create_sampler(SamplerDesc::new(FilterMode::Nearest, Wrap::Clamp))
            .unwrap();
        // u=1.25 wraps to texel x=0 (red) under Repeat, clamps to x=1 (green).
        assert_eq!(
            m.sample_texture(tex, nearest_repeat, 1.25, 0.0, 0.0)
                .unwrap(),
            Rgba8::RED
        );
        assert_eq!(
            m.sample_texture(tex, nearest_clamp, 1.25, 0.0, 0.0)
                .unwrap(),
            Rgba8::GREEN
        );
        let bilinear = m
            .create_sampler(SamplerDesc::new(FilterMode::Bilinear, Wrap::Clamp))
            .unwrap();
        let centre = m.sample_texture(tex, bilinear, 0.25, 0.25, 0.0).unwrap();
        assert_eq!(centre, Rgba8::RED, "bilinear at a texel centre is exact");

        // LOD resolution: bias + clamp.
        let mut desc = SamplerDesc::new(FilterMode::Trilinear, Wrap::Clamp);
        desc.mip_lod_bias = 1.5;
        desc.max_lod = Some(2.0);
        assert_eq!(desc.resolve_lod(0.0), 1.5);
        assert_eq!(desc.resolve_lod(10.0), 2.0);
        assert!(
            SamplerDesc {
                mip_lod_bias: f32::NAN,
                ..SamplerDesc::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            m.create_sampler(SamplerDesc {
                min_lod: 3.0,
                max_lod: Some(1.0),
                ..SamplerDesc::default()
            })
            .is_err()
        );
        // Anisotropic is recognised for device-state validation but has no
        // CPU sampler path, so creating such a sampler is an error.
        assert!(
            SamplerDesc::new(FilterMode::Anisotropic, Wrap::Clamp)
                .validate()
                .is_err()
        );
        assert!(
            m.create_sampler(SamplerDesc::new(FilterMode::Anisotropic, Wrap::Clamp))
                .is_err()
        );

        // Stale sampler cannot be bound or sampled through.
        let stale_sampler = nearest_repeat;
        m.bind_texture(0, tex, Some(nearest_clamp)).unwrap();
        assert!(
            m.bind_texture(1, tex, Some(stale_sampler.wrapping_add_for_test()))
                .is_err()
        );
        m.destroy_sampler(nearest_repeat).unwrap();
        assert!(
            m.sample_texture(tex, nearest_repeat, 0.0, 0.0, 0.0)
                .is_err()
        );
        assert!(
            m.destroy_sampler(nearest_clamp).is_err(),
            "still bound in slot 0"
        );
    }

    #[test]
    fn texture_transitions_and_staging_usage() {
        let mut m = ResourceManager::new();
        let tex = m
            .create_solid_texture(2, 2, Rgba8::RED, TextureUsage::ShaderResource)
            .unwrap();
        // Wrong expected state fails and changes nothing.
        assert!(
            m.transition_texture(tex, ResourceState::CopyDestination, ResourceState::Common)
                .is_err()
        );
        assert_eq!(
            m.texture(tex).unwrap().state(),
            ResourceState::ShaderResource
        );
        // Bound textures cannot transition.
        m.bind_texture(0, tex, None).unwrap();
        assert!(
            m.transition_texture(tex, ResourceState::ShaderResource, ResourceState::Common)
                .is_err()
        );
        assert!(m.unbind_texture(0));
        m.transition_texture(
            tex,
            ResourceState::ShaderResource,
            ResourceState::CopySource,
        )
        .unwrap();
        assert!(
            m.upload_texture_rgba8(tex, 0, &vec![0; 16]).is_err(),
            "copy-source upload"
        );
        m.transition_texture(
            tex,
            ResourceState::CopySource,
            ResourceState::ShaderResource,
        )
        .unwrap();

        // Staging textures upload but cannot be sampled/bound.
        let staging = m
            .create_texture_rgba8(2, 2, &vec![0; 16], 1, TextureUsage::Staging)
            .unwrap();
        m.upload_texture_rgba8(staging, 0, &vec![9; 16]).unwrap();
        assert!(m.bind_texture(3, staging, None).is_err());
        assert!(
            m.transition_texture(
                staging,
                ResourceState::CopyDestination,
                ResourceState::ShaderResource
            )
            .is_err()
        );
    }

    #[test]
    fn unsupported_format_diagnostics_carry_suggestions() {
        let d3d = d3d9_format_diagnostic(9999).unwrap();
        assert_eq!(d3d.api, "d3d9");
        assert_eq!(d3d.code, Some(9999));
        assert!(d3d.suggestion.contains("A8R8G8B8"));
        assert!(d3d9_format_diagnostic(rasterizer::d3d9_format::A8R8G8B8).is_none());
        let err = require_d3d9_format(9999).unwrap_err();
        assert!(err.to_string().contains("suggestion:"));

        let dxgi16 = dxgi_format_diagnostic(rasterizer::dxgi_format::R16G16B16A16_UNORM).unwrap();
        assert!(dxgi16.reason.contains("16-bit"));
        assert!(dxgi16.suggestion.contains("R8G8B8A8_UNORM"));
        assert!(dxgi_format_diagnostic(rasterizer::dxgi_format::R8G8B8A8_UNORM).is_none());
        assert!(require_dxgi_format(999).is_err());

        // Malformed managed textures are rejected with the expected size in
        // the message, never silently truncated.
        let mut m = ResourceManager::new();
        let err = m
            .create_texture_rgba8(4, 4, &[0; 12], 1, TextureUsage::ShaderResource)
            .unwrap_err();
        assert!(err.to_string().contains("64"), "{err}");
        // Non-chain level dimensions are rejected.
        assert!(
            m.create_texture_with_levels(
                4,
                4,
                Format::Rgba8,
                vec![MipLevel::new(3, 4, vec![0; 48])],
                TextureUsage::ShaderResource,
            )
            .is_err()
        );
        assert_eq!(m.budget_snapshot().texture_count, 0);
    }

    // Small helper used only by the sampler test above to forge a handle.
    trait ForgeSamplerHandle {
        fn wrapping_add_for_test(self) -> SamplerHandle;
    }
    impl ForgeSamplerHandle for SamplerHandle {
        fn wrapping_add_for_test(self) -> SamplerHandle {
            Handle::<Sampler>::from_raw(self.to_raw().wrapping_add(1 << 32))
        }
    }
}
