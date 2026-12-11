//! `gfx-raster` — tile binning and the 16.8 fixed-point edge-function
//! rasterizer.
//!
//! The public surface is fixed by `docs/CONTRACTS.md`. Screen coordinates in
//! [`Vtx`] are `i32` with 8 fractional bits (16.8); a pixel centre is at
//! `(x + 0.5, y + 0.5)`. Depth is `1/w` (larger is nearer) and is tested with
//! `z >= depth`, starting from a depth buffer cleared to `0.0`.
//!
//! See [`bin`] for the two-pass tile binner and [`raster`] for the tile
//! rasterizer.

// The raw framebuffer pointer in `TileTarget` is the one place this crate
// needs `unsafe`; every block carries a `// SAFETY:` note.
#![allow(unsafe_code)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::similar_names)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::too_many_arguments)]

pub mod bin;
pub mod raster;

pub use bin::{BinStats, Binner, TileBin};
pub use raster::{
    Fragment, RasterStats, Shade, TileTarget, rasterize_tile_bin, rasterize_tri, tile_index,
    triangle_screen_bounds,
};

use bytemuck::{Pod, Zeroable};

/// Tile edge length in pixels.
pub const TILE: u32 = 32;

/// Number of pixels in one tile (`TILE * TILE`).
pub const TILE_AREA: usize = (TILE * TILE) as usize;

/// Sentinel for "this triangle has no texture".
pub const NO_TEXTURE: u64 = u64::MAX;

/// A shaded vertex, already in screen space.
///
/// `x`/`y` are 16.8 fixed point; `z` is `1/w`; `u`/`v` are already `u/w` and
/// `v/w` (the rasterizer divides by the interpolated `1/w` to recover the
/// texture coordinates); `color` is a packed [`gfx_core::Rgba8`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct Vtx {
    pub x: i32,
    pub y: i32,
    pub z: f32,
    pub u: f32,
    pub v: f32,
    pub color: u32,
}

/// A compact triangle record written into the frame arena.
///
/// The field order and layout are part of the cross-crate contract: 104 bytes,
/// 8-byte aligned, no padding.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct TriRec {
    /// Three shaded vertices (72 B).
    pub v: [Vtx; 3],
    /// `Handle<Texture>::to_raw()`, or [`NO_TEXTURE`].
    pub tex: u64,
    /// Material key (`gfx_shade::MaterialKey`).
    pub mat: u32,
    /// Packed [`gfx_core::Rgba8`].
    pub color: u32,
    /// World-space face normal, for the lighting variants.
    pub normal: [f32; 3],
    /// Front-to-back bucket, `0` = nearest.
    pub depth_key: u8,
    /// Reserved, keeps the record 8-byte aligned without padding.
    pub pad: [u8; 3],
}

/// Byte size of a [`Vtx`], as required by the contract.
pub const VTX_SIZE: usize = core::mem::size_of::<Vtx>();
/// Byte size of a [`TriRec`], as required by the contract.
pub const TRI_REC_SIZE: usize = core::mem::size_of::<TriRec>();

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn vtx_is_24_bytes() {
        assert_eq!(VTX_SIZE, 24);
        assert_eq!(core::mem::align_of::<Vtx>(), 4);
    }

    #[test]
    fn tri_rec_is_104_bytes_no_padding() {
        assert_eq!(TRI_REC_SIZE, 104);
        assert_eq!(core::mem::align_of::<TriRec>(), 8);
        // Every byte must be covered by a field for `Pod` to be sound.
        assert_eq!(core::mem::offset_of!(TriRec, v), 0);
        assert_eq!(core::mem::offset_of!(TriRec, tex), 72);
        assert_eq!(core::mem::offset_of!(TriRec, mat), 80);
        assert_eq!(core::mem::offset_of!(TriRec, color), 84);
        assert_eq!(core::mem::offset_of!(TriRec, normal), 88);
        assert_eq!(core::mem::offset_of!(TriRec, depth_key), 100);
        assert_eq!(core::mem::offset_of!(TriRec, pad), 101);
    }

    #[test]
    fn pod_round_trip() {
        let rec = TriRec {
            v: [Vtx::default(); 3],
            tex: NO_TEXTURE,
            mat: 7,
            color: 0x1122_3344,
            normal: [0.0, 1.0, 0.0],
            depth_key: 3,
            pad: [0; 3],
        };
        let bytes = bytemuck::bytes_of(&rec);
        assert_eq!(bytes.len(), 104);
        let back: &TriRec = bytemuck::from_bytes(bytes);
        assert_eq!(back.mat, 7);
        assert_eq!(back.tex, NO_TEXTURE);
    }
}
