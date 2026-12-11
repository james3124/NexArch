//! Windows format/state conversion tables and CPU raster statistics.
//!
//! This module does not implement another rasterizer: the authoritative pixel
//! pipeline lives in `gfx-raster`/`gfx-shade`/`gfx-engine`. It translates D3D9
//! and DXGI pixel-format/state values into the CPU renderer's vocabulary and
//! surfaces a compact snapshot of the engine's real raster counters.

use gfx_core::{Stats, SurfaceFormat};
use gfx_tex::Format;

/// D3D9 format constants used by the conversion table.
pub mod d3d9_format {
    pub const A8R8G8B8: u32 = 21;
    pub const X8R8G8B8: u32 = 22;
    pub const R5G6B5: u32 = 23;
    pub const X1R5G5B5: u32 = 24;
    pub const A1R5G5B5: u32 = 25;
    pub const A4R4G4B4: u32 = 26;
    pub const L8: u32 = 40;
    pub const DXT1: u32 = 0x31545844; // FOURCC 'DXT1'
}

/// DXGI format constants used by the conversion table.
pub mod dxgi_format {
    pub const UNKNOWN: u32 = 0;
    pub const R8G8B8A8_UNORM: u32 = 28;
    pub const R8G8B8A8_UNORM_SRGB: u32 = 29;
    pub const B8G8R8A8_UNORM: u32 = 87;
    pub const B8G8R8A8_UNORM_SRGB: u32 = 91;
    pub const R16G16B16A16_UNORM: u32 = 10;
    pub const BC1_UNORM: u32 = 71;
    pub const BC1_UNORM_SRGB: u32 = 72;
}

/// Cull mode shared by D3D9 (`D3DCULL_*`) and D3D11 (`D3D11_CULL_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CullMode {
    None,
    Front,
    Back,
}

/// Map a D3D9 or D3D11 cull value. `0` means "none" in both APIs.
#[must_use]
pub const fn cull_mode(value: u32) -> Option<CullMode> {
    match value {
        0 => Some(CullMode::None),
        1 => Some(CullMode::Front),
        2 => Some(CullMode::Back),
        _ => None,
    }
}

/// Map a D3D9 texture format to the CPU texture format.
#[must_use]
pub const fn texture_format_d3d9(format: u32) -> Option<Format> {
    match format {
        d3d9_format::A8R8G8B8 | d3d9_format::X8R8G8B8 => Some(Format::Rgba8),
        d3d9_format::R5G6B5
        | d3d9_format::X1R5G5B5
        | d3d9_format::A1R5G5B5
        | d3d9_format::A4R4G4B4 => Some(Format::Rgb565),
        d3d9_format::L8 => Some(Format::R8),
        d3d9_format::DXT1 => Some(Format::Bc1),
        _ => None,
    }
}

/// Map a DXGI format to the CPU texture format.
#[must_use]
pub const fn texture_format_dxgi(format: u32) -> Option<Format> {
    match format {
        dxgi_format::R8G8B8A8_UNORM
        | dxgi_format::R8G8B8A8_UNORM_SRGB
        | dxgi_format::B8G8R8A8_UNORM
        | dxgi_format::B8G8R8A8_UNORM_SRGB => Some(Format::Rgba8),
        dxgi_format::BC1_UNORM | dxgi_format::BC1_UNORM_SRGB => Some(Format::Bc1),
        _ => None,
    }
}

/// Map a texture format to the surface format used for a render target.
#[must_use]
pub const fn surface_format(format: Format) -> SurfaceFormat {
    match format {
        Format::Rgba8 | Format::R8 | Format::Bc1 => SurfaceFormat::Rgba8888,
        Format::Rgb565 => SurfaceFormat::Rgb565,
    }
}

/// D3D9 sampler address mode (`D3DTEXTRACT_*`) → CPU wrap mode.
#[must_use]
pub const fn wrap_d3d9(value: u32) -> Option<gfx_tex::Wrap> {
    match value {
        1 => Some(gfx_tex::Wrap::Clamp),
        3 => Some(gfx_tex::Wrap::Repeat),
        _ => None,
    }
}

/// A snapshot of the engine's raster counters for a finished frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RasterSnapshot {
    pub triangles: u32,
    pub tiles: u32,
    pub draws: u32,
    pub pixels_tested: u64,
    pub pixels_shaded: u64,
    pub texture_fetches: u64,
    pub overdraw: f32,
    pub fill_rate: f32,
    pub raster_ms: f32,
}

impl RasterSnapshot {
    /// Read the counters from a presented frame's stats.
    #[must_use]
    pub fn from_stats(stats: &Stats) -> Self {
        Self {
            triangles: stats.tris,
            tiles: stats.tiles,
            draws: stats.draws,
            pixels_tested: stats.px_tested,
            pixels_shaded: stats.px_shaded,
            texture_fetches: stats.tex_fetches,
            overdraw: stats.overdraw(),
            fill_rate: stats.fill_rate(),
            raster_ms: stats.raster_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tables_are_exact() {
        assert_eq!(
            texture_format_d3d9(d3d9_format::A8R8G8B8),
            Some(Format::Rgba8)
        );
        assert_eq!(texture_format_d3d9(d3d9_format::DXT1), Some(Format::Bc1));
        assert_eq!(texture_format_d3d9(0), None);
        assert_eq!(
            texture_format_dxgi(dxgi_format::BC1_UNORM),
            Some(Format::Bc1)
        );
        assert_eq!(texture_format_dxgi(dxgi_format::R16G16B16A16_UNORM), None);
        assert_eq!(surface_format(Format::Rgb565), SurfaceFormat::Rgb565);
    }

    #[test]
    fn state_and_stats_helpers() {
        assert_eq!(cull_mode(0), Some(CullMode::None));
        assert_eq!(cull_mode(2), Some(CullMode::Back));
        assert_eq!(cull_mode(9), None);
        assert_eq!(wrap_d3d9(3), Some(gfx_tex::Wrap::Repeat));
        let mut stats = Stats::default();
        stats.tris = 12;
        stats.px_shaded = 100;
        stats.damage_px = 50;
        let snapshot = RasterSnapshot::from_stats(&stats);
        assert_eq!(snapshot.triangles, 12);
        assert!((snapshot.overdraw - 2.0).abs() < 1e-6);
    }
}
