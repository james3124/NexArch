//! Framebuffer-target abstraction over an engine [`Surface`].
//!
//! [`FramebufferTarget`] is the CPU-side view of a render target: dimensions,
//! format, clip helpers and byte offsets. [`read_rgba`] uses the surface's lock
//! protocol to read back post-render pixels in RGBA8888 order, whichever
//! format the surface uses.

use gfx_core::{GfxError, Handle, Rect, Rgba8, Surface, SurfaceFormat};
use nexarch_common::{NexError, Result};

use crate::gfx_error;
use crate::resources::{ResourceManager, ResourceState, in_use_error, stale_error, state_error};
use crate::textures::{FormatDiagnostic, format_name};
use gfx_tex::Format;

/// A lightweight, borrowed description of a surface's framebuffer layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramebufferTarget {
    width: u32,
    height: u32,
    format: SurfaceFormat,
    dirty: Rect,
}

impl FramebufferTarget {
    /// Describe a surface without taking its lock.
    #[must_use]
    pub fn from_surface<S: Surface>(surface: &S) -> Self {
        let (width, height) = surface.size();
        Self {
            width,
            height,
            format: surface.format(),
            dirty: Rect::EMPTY,
        }
    }

    #[must_use]
    pub const fn width(self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn format(self) -> SurfaceFormat {
        self.format
    }

    #[must_use]
    pub const fn dirty(self) -> Rect {
        self.dirty
    }

    /// Record the damage rect reported by a post.
    pub fn set_dirty(&mut self, dirty: Rect) {
        self.dirty = dirty;
    }

    /// Full target rectangle.
    #[must_use]
    pub fn rect(self) -> Rect {
        Rect::new(0, 0, self.width as i32, self.height as i32)
    }

    /// True when `(x, y)` addresses a pixel in the target.
    #[must_use]
    pub fn contains(self, x: i32, y: i32) -> bool {
        self.rect().contains_point(x, y)
    }

    /// Clip a rectangle to the target.
    #[must_use]
    pub fn clamp(self, rect: Rect) -> Rect {
        rect.clamp_to(self.rect())
    }

    /// Byte offset of a pixel in a tightly packed surface of this format.
    pub fn pixel_offset(self, x: i32, y: i32) -> Result<usize> {
        if !self.contains(x, y) {
            return Err(NexError::InvalidConfig(
                "framebuffer pixel is outside the target",
            ));
        }
        let x = x as usize;
        let y = y as usize;
        let bpp = self.format.bytes_per_pixel();
        y.checked_mul(self.width as usize)
            .and_then(|n| n.checked_add(x))
            .and_then(|n| n.checked_mul(bpp))
            .ok_or(NexError::InvalidConfig("framebuffer offset overflow"))
    }
}

/// Read a surface back as tightly packed RGBA8888 words.
///
/// The surface is locked for the duration of the read and posted with an empty
/// damage rect on release, so calling this does not change what a later render
/// considers dirty.
pub fn read_rgba<S: Surface>(surface: &mut S) -> Result<Vec<u32>> {
    let _target = FramebufferTarget::from_surface(surface);
    let mut buffer = surface.lock().map_err(gfx_error)?;
    let width = buffer.width as usize;
    let height = buffer.height as usize;
    let stride = buffer.stride;
    let count = width
        .checked_mul(height)
        .ok_or(NexError::InvalidConfig("surface dimensions overflow"))?;
    let mut out = vec![0u32; count];

    match buffer.format {
        SurfaceFormat::Rgba8888 => {
            // SAFETY: `buffer` is locked for this call, its pointer is valid for
            // `len` bytes, and no other reference to the surface exists while
            // we read through the returned slice.
            let bytes = unsafe { buffer.as_bytes_mut() };
            for y in 0..height {
                let row = y
                    .checked_mul(stride)
                    .ok_or(NexError::InvalidConfig("row offset overflow"))?;
                for x in 0..width {
                    let at = row
                        .checked_add(
                            x.checked_mul(4)
                                .ok_or(NexError::InvalidConfig("pixel offset overflow"))?,
                        )
                        .ok_or(NexError::InvalidConfig("pixel offset overflow"))?;
                    let raw: [u8; 4] = bytes
                        .get(at..at + 4)
                        .ok_or(NexError::InvalidConfig("locked buffer is too small"))?
                        .try_into()
                        .map_err(|_| NexError::InvalidConfig("locked buffer is too small"))?;
                    out[y * width + x] = u32::from_le_bytes(raw);
                }
            }
        }
        SurfaceFormat::Rgb565 => {
            // SAFETY: as above; the surface is locked and `as_bytes_mut` covers
            // `len` bytes, which includes every 16-bit texel we index below.
            let bytes = unsafe { buffer.as_bytes_mut() };
            for y in 0..height {
                let row = y
                    .checked_mul(stride)
                    .ok_or(NexError::InvalidConfig("row offset overflow"))?;
                for x in 0..width {
                    let at = row
                        .checked_add(
                            x.checked_mul(2)
                                .ok_or(NexError::InvalidConfig("pixel offset overflow"))?,
                        )
                        .ok_or(NexError::InvalidConfig("pixel offset overflow"))?;
                    let raw: [u8; 2] = bytes
                        .get(at..at + 2)
                        .ok_or(NexError::InvalidConfig("locked buffer is too small"))?
                        .try_into()
                        .map_err(|_| NexError::InvalidConfig("locked buffer is too small"))?;
                    out[y * width + x] = gfx_tex::rgb565_to_rgba(u16::from_le_bytes(raw)).to_u32();
                }
            }
        }
    }
    drop(buffer);
    surface.unlock_and_post(Rect::EMPTY).map_err(gfx_error)?;
    Ok(out)
}

/// Convert a surface-lock failure into a NexArch error (helper for callers that
/// implement their own readback loops).
#[must_use]
pub fn lock_error(error: GfxError) -> NexError {
    gfx_error(error)
}

// ---------------------------------------------------------------------------
// WP3.2 owned render-target / depth-stencil resources
// ---------------------------------------------------------------------------

/// Maximum owned-image dimension (matches `gfx_core::Config` surface cap).
pub const MAX_IMAGE_DIMENSION: u32 = 8192;

/// Depth-stencil storage format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DepthFormat {
    /// 16-bit depth, no stencil.
    Depth16,
    /// 24-bit depth + 8-bit stencil packed into 4 bytes.
    Depth24Stencil8,
    /// 32-bit float depth.
    Depth32Float,
}

impl DepthFormat {
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Depth16 => 2,
            Self::Depth24Stencil8 | Self::Depth32Float => 4,
        }
    }

    #[must_use]
    pub const fn has_stencil(self) -> bool {
        matches!(self, Self::Depth24Stencil8)
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Depth16 => "depth16",
            Self::Depth24Stencil8 => "depth24-stencil8",
            Self::Depth32Float => "depth32-float",
        }
    }
}

/// An owned CPU render-target image. Pixels are stored canonically as
/// `Rgba8` packed `u32`s; an `Rgb565` target is dithered to 565 precision on
/// write so readback reflects exactly what a 565 surface would show.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderTargetResource {
    width: u32,
    height: u32,
    format: SurfaceFormat,
    pixels: Vec<u32>,
    state: ResourceState,
    version: u64,
}

impl RenderTargetResource {
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn format(&self) -> SurfaceFormat {
        self.format
    }

    #[must_use]
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    #[must_use]
    pub const fn state(&self) -> ResourceState {
        self.state
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub fn bytes(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(self.format.bytes_per_pixel())
    }

    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<Rgba8> {
        let index = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?;
        self.pixels.get(index).map(|&p| Rgba8::from_u32(p))
    }
}

/// An owned CPU depth-stencil image.
#[derive(Clone, Debug, PartialEq)]
pub struct DepthStencilResource {
    width: u32,
    height: u32,
    format: DepthFormat,
    depth: Vec<f32>,
    stencil: Vec<u8>,
    state: ResourceState,
    version: u64,
}

impl DepthStencilResource {
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn format(&self) -> DepthFormat {
        self.format
    }

    #[must_use]
    pub fn depth(&self) -> &[f32] {
        &self.depth
    }

    #[must_use]
    pub fn stencil(&self) -> &[u8] {
        &self.stencil
    }

    #[must_use]
    pub const fn state(&self) -> ResourceState {
        self.state
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub fn bytes(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(self.format.bytes_per_pixel())
    }

    #[must_use]
    pub fn depth_at(&self, x: u32, y: u32) -> Option<f32> {
        let index = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?;
        self.depth.get(index).copied()
    }

    #[must_use]
    pub fn stencil_at(&self, x: u32, y: u32) -> Option<u8> {
        let index = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?;
        self.stencil.get(index).copied()
    }
}

/// Generational handle to a managed [`RenderTargetResource`].
pub type RenderTargetHandle = Handle<RenderTargetResource>;
/// Generational handle to a managed [`DepthStencilResource`].
pub type DepthStencilHandle = Handle<DepthStencilResource>;

/// Snapshot metadata for one render target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderTargetInfo {
    pub handle: RenderTargetHandle,
    pub width: u32,
    pub height: u32,
    pub format: SurfaceFormat,
    pub size_bytes: usize,
    pub generation: u32,
    pub version: u64,
    pub state: ResourceState,
}

/// Snapshot metadata for one depth-stencil image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DepthStencilInfo {
    pub handle: DepthStencilHandle,
    pub width: u32,
    pub height: u32,
    pub format: DepthFormat,
    pub size_bytes: usize,
    pub generation: u32,
    pub version: u64,
    pub state: ResourceState,
}

fn rt_stale(handle: RenderTargetHandle) -> NexError {
    stale_error("render-target", handle.index(), handle.generation())
}

fn ds_stale(handle: DepthStencilHandle) -> NexError {
    stale_error("depth-stencil", handle.index(), handle.generation())
}

fn check_image_dims(width: u32, height: u32) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(NexError::InvalidConfig("image dimensions must be non-zero"));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(NexError::Graphics(format!(
            "image dimensions {width}x{height} exceed the {MAX_IMAGE_DIMENSION} cap"
        )));
    }
    (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| NexError::Graphics("image size overflows".to_string()))
}

/// Diagnostic for using a texture `Format` as a render target, if invalid.
#[must_use]
pub fn render_target_format_diagnostic(format: Format) -> Option<FormatDiagnostic> {
    match format {
        Format::Rgba8 | Format::Rgb565 => None,
        Format::Bc1 | Format::R8 => Some(FormatDiagnostic {
            api: "cpu",
            code: None,
            requested: format_name(format).to_string(),
            reason: format!(
                "{} cannot be a render target: block/luminance formats have no \
                 writable surface equivalent",
                format_name(format)
            ),
            suggestion: "decode or convert to Rgba8 and use an Rgba8888 render target; \
                        for a 565 target use Rgb565"
                .to_string(),
        }),
    }
}

/// Quantise a color to what an `Rgb565` surface would actually store.
fn quantise(color: Rgba8, format: SurfaceFormat) -> Rgba8 {
    match format {
        SurfaceFormat::Rgba8888 => color,
        SurfaceFormat::Rgb565 => {
            // Round-trip through 565 (replicating bits, as in gfx-tex).
            let word = ((u32::from(color.r) >> 3) << 11)
                | ((u32::from(color.g) >> 2) << 5)
                | (u32::from(color.b) >> 3);
            gfx_tex::rgb565_to_rgba(word as u16)
        }
    }
}

impl ResourceManager {
    /// Create a zeroed (transparent-black) render target, charging the
    /// texture budget for `width * height * bytes_per_pixel`.
    pub fn create_render_target(
        &mut self,
        width: u32,
        height: u32,
        format: SurfaceFormat,
    ) -> Result<RenderTargetHandle> {
        let pixels = check_image_dims(width, height)?;
        let budgeted = pixels
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| NexError::Graphics("render target size overflows".to_string()))?;
        self.check_texture_budget(budgeted)?;
        Ok(self.render_targets.insert(RenderTargetResource {
            width,
            height,
            format,
            pixels: vec![0; pixels],
            state: ResourceState::RenderTarget,
            version: 1,
        }))
    }

    /// Create a render target from a texture [`Format`], with a diagnostic
    /// (and fallback suggestion) for formats that cannot be written.
    pub fn create_render_target_from_format(
        &mut self,
        width: u32,
        height: u32,
        format: Format,
    ) -> Result<RenderTargetHandle> {
        if let Some(diagnostic) = render_target_format_diagnostic(format) {
            return Err(diagnostic.to_error());
        }
        let surface = crate::rasterizer::surface_format(format);
        self.create_render_target(width, height, surface)
    }

    pub fn render_target(&self, handle: RenderTargetHandle) -> Result<&RenderTargetResource> {
        self.render_targets
            .get(handle)
            .ok_or_else(|| rt_stale(handle))
    }

    pub fn render_target_info(&self, handle: RenderTargetHandle) -> Result<RenderTargetInfo> {
        let target = self.render_target(handle)?;
        Ok(RenderTargetInfo {
            handle,
            width: target.width,
            height: target.height,
            format: target.format,
            size_bytes: target.bytes(),
            generation: handle.generation(),
            version: target.version,
            state: target.state,
        })
    }

    /// Fill the whole target with `color` (state must be `RenderTarget`).
    pub fn clear_render_target(&mut self, handle: RenderTargetHandle, color: Rgba8) -> Result<()> {
        let target = self
            .render_targets
            .get_mut(handle)
            .ok_or_else(|| rt_stale(handle))?;
        if target.state != ResourceState::RenderTarget {
            return Err(state_error(
                "render target",
                target.state,
                ResourceState::RenderTarget,
            ));
        }
        let packed = quantise(color, target.format).to_u32();
        target.pixels.fill(packed);
        target.version = target.version.wrapping_add(1);
        Ok(())
    }

    /// Write one pixel (state must be `RenderTarget`, coordinates in range).
    pub fn write_render_target_pixel(
        &mut self,
        handle: RenderTargetHandle,
        x: u32,
        y: u32,
        color: Rgba8,
    ) -> Result<()> {
        let target = self
            .render_targets
            .get_mut(handle)
            .ok_or_else(|| rt_stale(handle))?;
        if target.state != ResourceState::RenderTarget {
            return Err(state_error(
                "render target",
                target.state,
                ResourceState::RenderTarget,
            ));
        }
        if x >= target.width || y >= target.height {
            return Err(NexError::Graphics(format!(
                "pixel ({x}, {y}) is outside the {}x{} render target",
                target.width, target.height
            )));
        }
        let index = y as usize * target.width as usize + x as usize;
        target.pixels[index] = quantise(color, target.format).to_u32();
        target.version = target.version.wrapping_add(1);
        Ok(())
    }

    /// Read one pixel; allowed in `RenderTarget` or `ShaderResource` state.
    pub fn read_render_target_pixel(
        &self,
        handle: RenderTargetHandle,
        x: u32,
        y: u32,
    ) -> Result<Rgba8> {
        let target = self.render_target(handle)?;
        if !matches!(
            target.state,
            ResourceState::RenderTarget | ResourceState::ShaderResource
        ) {
            return Err(NexError::Graphics(format!(
                "render target is in {} state; readback requires render-target or shader-resource",
                target.state.name()
            )));
        }
        target.pixel(x, y).ok_or_else(|| {
            NexError::Graphics(format!(
                "pixel ({x}, {y}) is outside the {}x{} render target",
                target.width, target.height
            ))
        })
    }

    /// Resize a render target in place: same handle and format, contents
    /// cleared, budget re-charged for the new size. Rejected while bound,
    /// and rejected (leaving the old image intact) if the new size would
    /// breach the texture budget.
    pub fn resize_render_target(
        &mut self,
        handle: RenderTargetHandle,
        width: u32,
        height: u32,
    ) -> Result<()> {
        if self.bindings.render_target == Some(handle) {
            return Err(in_use_error("render target"));
        }
        let pixels = check_image_dims(width, height)?;
        let (old_bytes, format) = {
            let target = self.render_target(handle)?;
            (target.bytes(), target.format)
        };
        let new_bytes = pixels
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| NexError::Graphics("render target size overflows".to_string()))?;
        self.check_texture_budget_delta(old_bytes, new_bytes)?;
        let target = self
            .render_targets
            .get_mut(handle)
            .ok_or_else(|| rt_stale(handle))?;
        target.width = width;
        target.height = height;
        target.pixels = vec![0; pixels];
        target.version = target.version.wrapping_add(1);
        Ok(())
    }

    /// Explicitly transition a render target. Bound targets must be
    /// unbound first; the expected state must match exactly.
    pub fn transition_render_target(
        &mut self,
        handle: RenderTargetHandle,
        expected: ResourceState,
        new_state: ResourceState,
    ) -> Result<()> {
        if self.bindings.render_target == Some(handle) {
            return Err(in_use_error("render target"));
        }
        let target = self
            .render_targets
            .get_mut(handle)
            .ok_or_else(|| rt_stale(handle))?;
        if target.state != expected {
            return Err(state_error("render target", target.state, expected));
        }
        target.state = new_state;
        Ok(())
    }

    /// Destroy a render target, reclaiming its budget. Rejected while bound.
    pub fn destroy_render_target(
        &mut self,
        handle: RenderTargetHandle,
    ) -> Result<RenderTargetResource> {
        let _ = self.render_target(handle)?;
        if self.bindings.render_target == Some(handle) {
            return Err(in_use_error("render target"));
        }
        self.render_targets
            .remove(handle)
            .ok_or_else(|| rt_stale(handle))
    }

    /// Create a depth-stencil image cleared to depth 1.0 / stencil 0.
    pub fn create_depth_stencil(
        &mut self,
        width: u32,
        height: u32,
        format: DepthFormat,
    ) -> Result<DepthStencilHandle> {
        let pixels = check_image_dims(width, height)?;
        let budgeted = pixels
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| NexError::Graphics("depth-stencil size overflows".to_string()))?;
        self.check_texture_budget(budgeted)?;
        Ok(self.depth_stencils.insert(DepthStencilResource {
            width,
            height,
            format,
            depth: vec![1.0; pixels],
            stencil: if format.has_stencil() {
                vec![0; pixels]
            } else {
                Vec::new()
            },
            state: ResourceState::DepthWrite,
            version: 1,
        }))
    }

    pub fn depth_stencil(&self, handle: DepthStencilHandle) -> Result<&DepthStencilResource> {
        self.depth_stencils
            .get(handle)
            .ok_or_else(|| ds_stale(handle))
    }

    pub fn depth_stencil_info(&self, handle: DepthStencilHandle) -> Result<DepthStencilInfo> {
        let ds = self.depth_stencil(handle)?;
        Ok(DepthStencilInfo {
            handle,
            width: ds.width,
            height: ds.height,
            format: ds.format,
            size_bytes: ds.bytes(),
            generation: handle.generation(),
            version: ds.version,
            state: ds.state,
        })
    }

    /// Clear depth (and stencil when the format has one). Requires
    /// `DepthWrite` state and a finite depth in `0.0..=1.0`.
    pub fn clear_depth_stencil(
        &mut self,
        handle: DepthStencilHandle,
        depth: f32,
        stencil: u8,
    ) -> Result<()> {
        if !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
            return Err(NexError::Graphics(format!(
                "clear depth {depth} is not a finite value in 0.0..=1.0"
            )));
        }
        let ds = self
            .depth_stencils
            .get_mut(handle)
            .ok_or_else(|| ds_stale(handle))?;
        if ds.state != ResourceState::DepthWrite {
            return Err(state_error(
                "depth-stencil",
                ds.state,
                ResourceState::DepthWrite,
            ));
        }
        ds.depth.fill(depth);
        if ds.format.has_stencil() {
            ds.stencil.fill(stencil);
        }
        ds.version = ds.version.wrapping_add(1);
        Ok(())
    }

    /// Write one depth (and stencil) texel; requires `DepthWrite` state.
    pub fn write_depth_pixel(
        &mut self,
        handle: DepthStencilHandle,
        x: u32,
        y: u32,
        depth: f32,
        stencil: u8,
    ) -> Result<()> {
        if !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
            return Err(NexError::Graphics(format!(
                "depth {depth} is not a finite value in 0.0..=1.0"
            )));
        }
        let ds = self
            .depth_stencils
            .get_mut(handle)
            .ok_or_else(|| ds_stale(handle))?;
        if ds.state != ResourceState::DepthWrite {
            return Err(state_error(
                "depth-stencil",
                ds.state,
                ResourceState::DepthWrite,
            ));
        }
        if x >= ds.width || y >= ds.height {
            return Err(NexError::Graphics(format!(
                "pixel ({x}, {y}) is outside the {}x{} depth-stencil image",
                ds.width, ds.height
            )));
        }
        let index = y as usize * ds.width as usize + x as usize;
        ds.depth[index] = depth;
        if ds.format.has_stencil() {
            ds.stencil[index] = stencil;
        }
        ds.version = ds.version.wrapping_add(1);
        Ok(())
    }

    #[must_use]
    pub fn read_depth_pixel(&self, handle: DepthStencilHandle, x: u32, y: u32) -> Result<f32> {
        let ds = self.depth_stencil(handle)?;
        ds.depth_at(x, y).ok_or_else(|| {
            NexError::Graphics(format!(
                "pixel ({x}, {y}) is outside the {}x{} depth-stencil image",
                ds.width, ds.height
            ))
        })
    }

    /// Resize a depth-stencil image in place (bound images rejected,
    /// budget re-checked before anything changes).
    pub fn resize_depth_stencil(
        &mut self,
        handle: DepthStencilHandle,
        width: u32,
        height: u32,
    ) -> Result<()> {
        if self.bindings.depth_stencil == Some(handle) {
            return Err(in_use_error("depth-stencil image"));
        }
        let pixels = check_image_dims(width, height)?;
        let (old_bytes, format) = {
            let ds = self.depth_stencil(handle)?;
            (ds.bytes(), ds.format)
        };
        let new_bytes = pixels
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| NexError::Graphics("depth-stencil size overflows".to_string()))?;
        self.check_texture_budget_delta(old_bytes, new_bytes)?;
        let ds = self
            .depth_stencils
            .get_mut(handle)
            .ok_or_else(|| ds_stale(handle))?;
        ds.width = width;
        ds.height = height;
        ds.depth = vec![1.0; pixels];
        ds.stencil = if format.has_stencil() {
            vec![0; pixels]
        } else {
            Vec::new()
        };
        ds.version = ds.version.wrapping_add(1);
        Ok(())
    }

    /// Explicitly transition a depth-stencil image (bound images first).
    pub fn transition_depth_stencil(
        &mut self,
        handle: DepthStencilHandle,
        expected: ResourceState,
        new_state: ResourceState,
    ) -> Result<()> {
        if self.bindings.depth_stencil == Some(handle) {
            return Err(in_use_error("depth-stencil image"));
        }
        let ds = self
            .depth_stencils
            .get_mut(handle)
            .ok_or_else(|| ds_stale(handle))?;
        if ds.state != expected {
            return Err(state_error("depth-stencil", ds.state, expected));
        }
        ds.state = new_state;
        Ok(())
    }

    pub fn destroy_depth_stencil(
        &mut self,
        handle: DepthStencilHandle,
    ) -> Result<DepthStencilResource> {
        let _ = self.depth_stencil(handle)?;
        if self.bindings.depth_stencil == Some(handle) {
            return Err(in_use_error("depth-stencil image"));
        }
        self.depth_stencils
            .remove(handle)
            .ok_or_else(|| ds_stale(handle))
    }

    /// Bind a render-target / depth-stencil pair (`None` unbinds that slot).
    /// When both are present their dimensions must match exactly.
    pub fn bind_render_targets(
        &mut self,
        render_target: Option<RenderTargetHandle>,
        depth_stencil: Option<DepthStencilHandle>,
    ) -> Result<()> {
        if let Some(rt) = render_target {
            let target = self.render_target(rt)?;
            if target.state != ResourceState::RenderTarget {
                return Err(state_error(
                    "render target",
                    target.state,
                    ResourceState::RenderTarget,
                ));
            }
        }
        if let Some(ds) = depth_stencil {
            let image = self.depth_stencil(ds)?;
            if !matches!(
                image.state,
                ResourceState::DepthWrite | ResourceState::DepthRead
            ) {
                return Err(NexError::Graphics(format!(
                    "depth-stencil image is in {} state; binding requires depth-write or depth-read",
                    image.state.name()
                )));
            }
        }
        if let (Some(rt), Some(ds)) = (render_target, depth_stencil) {
            let target = self.render_target(rt)?;
            let image = self.depth_stencil(ds)?;
            if target.width != image.width || target.height != image.height {
                return Err(NexError::Graphics(format!(
                    "render target {}x{} and depth-stencil {}x{} sizes differ; \
                     resize one to match before binding the pair",
                    target.width, target.height, image.width, image.height
                )));
            }
        }
        self.bindings.render_target = render_target;
        self.bindings.depth_stencil = depth_stencil;
        Ok(())
    }

    /// Bind a render target without touching the depth binding.
    pub fn bind_render_target(&mut self, handle: RenderTargetHandle) -> Result<()> {
        let current_ds = self.bindings.depth_stencil;
        self.bind_render_targets(Some(handle), current_ds)
    }

    /// Bind a depth-stencil image without touching the RT binding.
    pub fn bind_depth_stencil(&mut self, handle: DepthStencilHandle) -> Result<()> {
        let current_rt = self.bindings.render_target;
        self.bind_render_targets(current_rt, Some(handle))
    }

    pub fn unbind_render_targets(&mut self) {
        self.bindings.render_target = None;
        self.bindings.depth_stencil = None;
    }

    #[must_use]
    pub const fn bound_render_target(&self) -> Option<RenderTargetHandle> {
        self.bindings.render_target
    }

    #[must_use]
    pub const fn bound_depth_stencil(&self) -> Option<DepthStencilHandle> {
        self.bindings.depth_stencil
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Rgba8;
    use gfx_tools::HeapSurface;

    #[test]
    fn target_geometry_helpers() {
        let surface = HeapSurface::new(8, 4, SurfaceFormat::Rgba8888);
        let target = FramebufferTarget::from_surface(&surface);
        assert_eq!(target.width(), 8);
        assert_eq!(target.height(), 4);
        assert_eq!(target.format(), SurfaceFormat::Rgba8888);
        assert!(target.contains(7, 3));
        assert!(!target.contains(8, 3));
        assert_eq!(target.pixel_offset(1, 2), Ok((2 * 8 + 1) * 4));
        assert!(target.pixel_offset(-1, 0).is_err());
        assert_eq!(target.clamp(Rect::new(-1, -1, 4, 4)), Rect::new(0, 0, 3, 3));
    }

    #[test]
    fn reads_back_rgba8888_and_rgb565() {
        let mut rgba = HeapSurface::new(2, 2, SurfaceFormat::Rgba8888);
        {
            let mut buffer = rgba.lock().unwrap();
            // SAFETY: the surface is locked, RGBA8888 and exactly 2x2 pixels.
            let pixels = unsafe { buffer.as_u32_mut() };
            pixels[0] = Rgba8::RED.to_u32();
            pixels[1] = Rgba8::GREEN.to_u32();
            pixels[2] = Rgba8::BLUE.to_u32();
            pixels[3] = Rgba8::WHITE.to_u32();
        }
        rgba.unlock_and_post(Rect::EMPTY).unwrap();
        let read = read_rgba(&mut rgba).unwrap();
        assert_eq!(
            read,
            vec![
                Rgba8::RED.to_u32(),
                Rgba8::GREEN.to_u32(),
                Rgba8::BLUE.to_u32(),
                Rgba8::WHITE.to_u32(),
            ]
        );

        let mut rgb565 = HeapSurface::new(2, 1, SurfaceFormat::Rgb565);
        {
            let mut buffer = rgb565.lock().unwrap();
            // SAFETY: the surface is locked, RGB565 and exactly 2x1 texels.
            let pixels = unsafe { buffer.as_u16_mut() };
            pixels[0] = 0xF800;
            pixels[1] = 0x001F;
        }
        rgb565.unlock_and_post(Rect::EMPTY).unwrap();
        let read = read_rgba(&mut rgb565).unwrap();
        assert_eq!(Rgba8::from_u32(read[0]), Rgba8::RED);
        assert_eq!(Rgba8::from_u32(read[1]), Rgba8::BLUE);
    }

    #[test]
    fn render_target_lifecycle_resize_and_transitions() {
        let mut m = ResourceManager::with_budgets(4096, 4096);
        let rt = m
            .create_render_target(4, 4, SurfaceFormat::Rgba8888)
            .unwrap();
        assert_eq!(m.render_target_info(rt).unwrap().size_bytes, 64);
        assert_eq!(m.budget_snapshot().render_target_bytes, 64);

        m.clear_render_target(rt, Rgba8::RED).unwrap();
        m.write_render_target_pixel(rt, 1, 2, Rgba8::BLUE).unwrap();
        assert_eq!(m.read_render_target_pixel(rt, 1, 2).unwrap(), Rgba8::BLUE);
        assert_eq!(m.read_render_target_pixel(rt, 0, 0).unwrap(), Rgba8::RED);
        assert!(m.write_render_target_pixel(rt, 4, 0, Rgba8::BLUE).is_err());
        assert!(m.read_render_target_pixel(rt, 9, 9).is_err());

        // Bind, then resize/destroy/transition must be refused while bound.
        let ds = m
            .create_depth_stencil(4, 4, DepthFormat::Depth24Stencil8)
            .unwrap();
        m.bind_render_targets(Some(rt), Some(ds)).unwrap();
        assert_eq!(m.bound_render_target(), Some(rt));
        assert!(m.resize_render_target(rt, 8, 8).is_err());
        assert!(m.destroy_render_target(rt).is_err());
        assert!(
            m.transition_render_target(
                rt,
                ResourceState::RenderTarget,
                ResourceState::ShaderResource
            )
            .is_err()
        );

        // Unbind, resize clears contents and re-charges the budget.
        m.unbind_render_targets();
        let version_before = m.render_target_info(rt).unwrap().version;
        m.resize_render_target(rt, 2, 3).unwrap();
        let info = m.render_target_info(rt).unwrap();
        assert_eq!((info.width, info.height), (2, 3));
        assert_eq!(info.size_bytes, 24);
        assert!(info.version > version_before);
        assert_eq!(
            m.read_render_target_pixel(rt, 0, 0).unwrap(),
            Rgba8::TRANSPARENT
        );
        assert_eq!(m.budget_snapshot().render_target_bytes, 24);

        // Mismatched pair dimensions cannot be bound together.
        assert!(m.bind_render_targets(Some(rt), Some(ds)).is_err());
        m.resize_depth_stencil(ds, 2, 3).unwrap();
        m.bind_render_targets(Some(rt), Some(ds)).unwrap();
        m.unbind_render_targets();

        // Transitions: wrong expected state fails; after transitioning the
        // target is read-only as a sampled image but no longer writable.
        assert!(
            m.transition_render_target(
                rt,
                ResourceState::ShaderResource,
                ResourceState::RenderTarget
            )
            .is_err()
        );
        m.transition_render_target(
            rt,
            ResourceState::RenderTarget,
            ResourceState::ShaderResource,
        )
        .unwrap();
        assert!(m.clear_render_target(rt, Rgba8::RED).is_err());
        assert_eq!(
            m.read_render_target_pixel(rt, 0, 0).unwrap(),
            Rgba8::TRANSPARENT
        );
        assert!(
            m.bind_render_target(rt).is_err(),
            "shader-state RT cannot be bound"
        );

        // Destroy + slot reuse: stale handle is rejected everywhere.
        let stale = rt;
        m.destroy_render_target(rt).unwrap();
        assert!(m.render_target(stale).is_err());
        let rt2 = m
            .create_render_target(2, 3, SurfaceFormat::Rgba8888)
            .unwrap();
        assert_eq!(rt2.index(), stale.index());
        assert_ne!(rt2, stale);
        assert!(m.clear_render_target(stale, Rgba8::RED).is_err());
        m.destroy_depth_stencil(ds).unwrap();
    }

    #[test]
    fn depth_stencil_lifecycle_and_format_rules() {
        let mut m = ResourceManager::new();
        let ds = m
            .create_depth_stencil(4, 4, DepthFormat::Depth24Stencil8)
            .unwrap();
        assert_eq!(m.depth_stencil_info(ds).unwrap().size_bytes, 64);
        assert_eq!(m.read_depth_pixel(ds, 0, 0).unwrap(), 1.0);
        m.clear_depth_stencil(ds, 0.5, 7).unwrap();
        assert_eq!(m.read_depth_pixel(ds, 3, 3).unwrap(), 0.5);
        assert_eq!(m.depth_stencil(ds).unwrap().stencil_at(1, 1), Some(7));
        // NaN / out-of-range depth clears are refused.
        assert!(m.clear_depth_stencil(ds, f32::NAN, 0).is_err());
        assert!(m.clear_depth_stencil(ds, 1.5, 0).is_err());
        assert!(m.write_depth_pixel(ds, 4, 0, 0.25, 1).is_err());
        m.write_depth_pixel(ds, 1, 1, 0.25, 3).unwrap();
        assert_eq!(m.read_depth_pixel(ds, 1, 1).unwrap(), 0.25);

        // DepthRead state blocks writes but keeps reads; transitions are exact.
        m.transition_depth_stencil(ds, ResourceState::DepthWrite, ResourceState::DepthRead)
            .unwrap();
        assert!(m.write_depth_pixel(ds, 0, 0, 0.0, 0).is_err());
        assert_eq!(m.read_depth_pixel(ds, 1, 1).unwrap(), 0.25);
        m.transition_depth_stencil(ds, ResourceState::DepthRead, ResourceState::DepthWrite)
            .unwrap();

        // Depth16 has no stencil planes; Depth32Float charges 4 bytes/px.
        let d16 = m.create_depth_stencil(2, 2, DepthFormat::Depth16).unwrap();
        assert_eq!(m.depth_stencil_info(d16).unwrap().size_bytes, 8);
        assert!(m.depth_stencil(d16).unwrap().stencil().is_empty());
        let d32 = m
            .create_depth_stencil(2, 2, DepthFormat::Depth32Float)
            .unwrap();
        assert_eq!(m.depth_stencil_info(d32).unwrap().size_bytes, 16);

        // RT format diagnostics: BC1/R8 cannot be render targets, with a
        // concrete fallback suggestion; Rgba8/Rgb565 map cleanly.
        for format in [Format::Bc1, Format::R8] {
            let diagnostic = render_target_format_diagnostic(format).unwrap();
            assert!(diagnostic.suggestion.contains("Rgba8"), "{diagnostic}");
            assert!(m.create_render_target_from_format(2, 2, format).is_err());
        }
        let rt565 = m
            .create_render_target_from_format(2, 2, Format::Rgb565)
            .unwrap();
        assert_eq!(
            m.render_target_info(rt565).unwrap().format,
            SurfaceFormat::Rgb565
        );
        assert_eq!(m.render_target_info(rt565).unwrap().size_bytes, 8);
        // 565 targets quantise writes to 565 precision.
        m.clear_render_target(rt565, Rgba8::new(200, 100, 50, 255))
            .unwrap();
        let readback = m.read_render_target_pixel(rt565, 0, 0).unwrap();
        assert_ne!(readback, Rgba8::new(200, 100, 50, 255));
    }

    #[test]
    fn render_target_budget_and_resize_atomicity() {
        let mut m = ResourceManager::with_budgets(4096, 64);
        let rt = m
            .create_render_target(4, 4, SurfaceFormat::Rgba8888)
            .unwrap();
        // Growing past the budget fails and leaves the old target intact.
        m.clear_render_target(rt, Rgba8::GREEN).unwrap();
        assert!(m.resize_render_target(rt, 8, 8).is_err());
        let info = m.render_target_info(rt).unwrap();
        assert_eq!((info.width, info.height), (4, 4));
        assert_eq!(m.read_render_target_pixel(rt, 0, 0).unwrap(), Rgba8::GREEN);
        // A second target that would exceed the budget is refused.
        assert!(
            m.create_render_target(4, 4, SurfaceFormat::Rgba8888)
                .is_err()
        );
        // Zero / oversized dimensions are diagnostics, not allocations.
        assert!(
            m.create_render_target(0, 4, SurfaceFormat::Rgba8888)
                .is_err()
        );
        assert!(
            m.create_render_target(MAX_IMAGE_DIMENSION + 1, 4, SurfaceFormat::Rgba8888)
                .is_err()
        );
        assert_eq!(m.budget_snapshot().render_target_count, 1);
    }
}
