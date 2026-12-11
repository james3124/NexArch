//! `gfx-tex` — texture formats, mip chains, samplers, BC1 block decode and a
//! small residency cache.
//!
//! Levels are stored in the format named by [`Texture::format`]. The samplers
//! understand every [`Format`] variant, so a manually-built `Bc1` or `Rgb565`
//! texture can be sampled without a decode pass. All constructors in this crate
//! produce `Rgba8` textures with a full mip chain.
//!
//! Sampling conventions: `u`/`v` are normalized `[0, 1]` texture coordinates;
//! bilinear filtering uses texel centers (`u * width - 0.5`) and 8.8 fixed
//! point weights; `lod` is the base-2 mip level, interpolated trilinearly when
//! more than one level exists.

use gfx_core::{GfxError, Handle, HandleArena, Result, Rgba8};

/// Storage format of a texture level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// 4 bytes per texel, byte order `R, G, B, A`.
    Rgba8,
    /// 2 bytes per texel, little-endian `RRRRRGGGGGGBBBBB`.
    Rgb565,
    /// 1 byte per texel, replicated to RGB with opaque alpha.
    R8,
    /// DXT1: 8-byte blocks covering 4x4 texels.
    Bc1,
}

impl Format {
    /// Bytes occupied by one level of `width * height` texels in this format.
    /// Returns `None` for block-compressed formats whose size depends on the
    /// padded block count.
    #[must_use]
    pub const fn level_bytes(self, width: u32, height: u32) -> Option<usize> {
        let texels = width as usize * height as usize;
        match self {
            Self::Rgba8 => Some(texels * 4),
            Self::Rgb565 => Some(texels * 2),
            Self::R8 => Some(texels),
            Self::Bc1 => None,
        }
    }
}

/// Address mode applied to texture coordinates outside `[0, 1]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Wrap {
    /// Clamp to the edge texel.
    Clamp,
    /// Tile (modulo the level dimensions).
    Repeat,
}

/// One mip level: dimensions plus the encoded texel data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MipLevel {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl MipLevel {
    #[must_use]
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            data,
        }
    }
}

/// A texture with an optional mip chain. `levels[0]` is the base level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub levels: Vec<MipLevel>,
}

impl Texture {
    /// Build an `Rgba8` texture from a full base level and generate its mip
    /// chain with a box filter.
    ///
    /// # Panics
    /// Panics if `data.len() != width * height * 4`. Use
    /// [`Texture::try_from_rgba8`] for a non-panicking path.
    #[must_use]
    pub fn from_rgba8(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self::try_from_rgba8(width, height, data)
            .unwrap_or_else(|e| panic!("Texture::from_rgba8: {e}"))
    }

    /// Fallible [`Texture::from_rgba8`].
    pub fn try_from_rgba8(width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        Self::validate_rgba8(width, height, &data)?;
        let mut tex = Self {
            width,
            height,
            format: Format::Rgba8,
            levels: vec![MipLevel::new(width, height, data)],
        };
        tex.generate_mips();
        Ok(tex)
    }

    /// Build an `Rgba8` texture with exactly one level (no mip chain).
    ///
    /// # Panics
    /// Panics if `data.len() != width * height * 4`.
    #[must_use]
    pub fn from_rgba8_no_mips(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self::try_from_rgba8_no_mips(width, height, data)
            .unwrap_or_else(|e| panic!("Texture::from_rgba8_no_mips: {e}"))
    }

    /// Fallible [`Texture::from_rgba8_no_mips`].
    pub fn try_from_rgba8_no_mips(width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        Self::validate_rgba8(width, height, &data)?;
        Ok(Self {
            width,
            height,
            format: Format::Rgba8,
            levels: vec![MipLevel::new(width, height, data)],
        })
    }

    fn validate_rgba8(width: u32, height: u32, data: &[u8]) -> Result<()> {
        let expected = width as usize * height as usize * 4;
        if data.len() != expected {
            return Err(GfxError::InvalidConfig(
                "rgba8 data length must equal width * height * 4",
            ));
        }
        Ok(())
    }

    /// Fill a texture with one color, generating mips.
    #[must_use]
    pub fn solid(width: u32, height: u32, color: Rgba8) -> Self {
        if width == 0 || height == 0 {
            return Self {
                width,
                height,
                format: Format::Rgba8,
                levels: Vec::new(),
            };
        }
        let mut data = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width as usize * height as usize {
            data.extend_from_slice(&[color.r, color.g, color.b, color.a]);
        }
        Self::from_rgba8(width, height, data)
    }

    /// Fill a checkerboard of `a`/`b` with `cell`-sized squares, generating
    /// mips. A zero `cell` is treated as 1.
    #[must_use]
    pub fn checker(width: u32, height: u32, a: Rgba8, b: Rgba8, cell: u32) -> Self {
        if width == 0 || height == 0 {
            return Self {
                width,
                height,
                format: Format::Rgba8,
                levels: Vec::new(),
            };
        }
        let cell = cell.max(1);
        let mut data = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let c = if ((x / cell) + (y / cell)) % 2 == 0 {
                    a
                } else {
                    b
                };
                data.extend_from_slice(&[c.r, c.g, c.b, c.a]);
            }
        }
        Self::from_rgba8(width, height, data)
    }

    /// Regenerate the mip chain from level 0 with a box filter, halving each
    /// dimension (rounding down, never below 1) until 1x1.
    ///
    /// For non-`Rgba8` formats the base level is decoded to RGBA8 first, so
    /// after this call `format` is [`Format::Rgba8`].
    pub fn generate_mips(&mut self) {
        if self.levels.is_empty() {
            return;
        }
        if self.format != Format::Rgba8 {
            let base = self.decode_level(0);
            self.format = Format::Rgba8;
            self.levels = vec![MipLevel::new(self.width, self.height, base)];
        }
        self.levels.truncate(1);

        loop {
            let (sw, sh) = {
                let Some(last) = self.levels.last() else {
                    return;
                };
                (last.width, last.height)
            };
            if sw <= 1 && sh <= 1 {
                break;
            }
            let dw = (sw / 2).max(1);
            let dh = (sh / 2).max(1);
            let down = {
                let Some(last) = self.levels.last() else {
                    return;
                };
                downsample_box(&last.data, sw, sh, dw, dh)
            };
            self.levels.push(MipLevel::new(dw, dh, down));
        }
    }

    /// Borrow mip level `lod`, or `None` if it does not exist.
    #[must_use]
    pub fn level(&self, lod: u32) -> Option<&MipLevel> {
        self.levels.get(lod as usize)
    }

    /// Total bytes across all levels.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.levels.iter().map(|l| l.data.len()).sum()
    }

    /// Trilinear sample: bilinear within the two nearest levels, blended by
    /// the fractional part of `lod`. Falls back to bilinear on level 0 when
    /// there is only one level.
    #[must_use]
    pub fn sample(&self, u: f32, v: f32, lod: f32, wrap: Wrap) -> Rgba8 {
        if self.levels.is_empty() {
            return Rgba8::TRANSPARENT;
        }
        if self.levels.len() == 1 || !(lod > 0.0) {
            return self.sample_level_bilinear(0, u, v, wrap);
        }
        let max_lod = (self.levels.len() - 1) as f32;
        let l = if lod.is_finite() {
            lod.min(max_lod)
        } else {
            max_lod
        };
        let lo = l.floor();
        let frac = l - lo;
        let i0 = lo as usize;
        let i1 = (i0 + 1).min(self.levels.len() - 1);
        let a = self.sample_level_bilinear(i0, u, v, wrap);
        if i0 == i1 || frac <= 0.0 {
            return a;
        }
        let b = self.sample_level_bilinear(i1, u, v, wrap);
        a.lerp(b, frac)
    }

    /// Bilinear sample of level 0 with 8.8 fixed-point weights.
    #[must_use]
    pub fn sample_bilinear(&self, u: f32, v: f32, wrap: Wrap) -> Rgba8 {
        self.sample_level_bilinear(0, u, v, wrap)
    }

    /// Nearest-neighbor sample of level 0.
    #[must_use]
    pub fn sample_nearest(&self, u: f32, v: f32, wrap: Wrap) -> Rgba8 {
        let Some(level) = self.levels.first() else {
            return Rgba8::TRANSPARENT;
        };
        if level.width == 0 || level.height == 0 {
            return Rgba8::TRANSPARENT;
        }
        let fx = u * level.width as f32;
        let fy = v * level.height as f32;
        let x = wrap_index(fx.floor() as i32, level.width, wrap);
        let y = wrap_index(fy.floor() as i32, level.height, wrap);
        self.texel(level, x, y)
    }

    fn sample_level_bilinear(&self, index: usize, u: f32, v: f32, wrap: Wrap) -> Rgba8 {
        let Some(level) = self.levels.get(index) else {
            return Rgba8::TRANSPARENT;
        };
        if level.width == 0 || level.height == 0 {
            return Rgba8::TRANSPARENT;
        }
        let fx = u * level.width as f32 - 0.5;
        let fy = v * level.height as f32 - 0.5;
        let x0f = fx.floor();
        let y0f = fy.floor();
        let x0 = x0f as i32;
        let y0 = y0f as i32;
        let tx = (((fx - x0f) * 256.0).round() as i32).clamp(0, 256);
        let ty = (((fy - y0f) * 256.0).round() as i32).clamp(0, 256);
        let ix = 256 - tx;
        let iy = 256 - ty;

        let xa = wrap_index(x0, level.width, wrap);
        let xb = wrap_index(x0 + 1, level.width, wrap);
        let ya = wrap_index(y0, level.height, wrap);
        let yb = wrap_index(y0 + 1, level.height, wrap);

        let c00 = self.texel(level, xa, ya);
        let c10 = self.texel(level, xb, ya);
        let c01 = self.texel(level, xa, yb);
        let c11 = self.texel(level, xb, yb);

        let w00 = (ix * iy) as u32;
        let w10 = (tx * iy) as u32;
        let w01 = (ix * ty) as u32;
        let w11 = (tx * ty) as u32;

        let blend = |a: u8, b: u8, c: u8, d: u8| -> u8 {
            let acc = u32::from(a) * w00
                + u32::from(b) * w10
                + u32::from(c) * w01
                + u32::from(d) * w11
                + 32_768;
            (acc >> 16) as u8
        };
        Rgba8::new(
            blend(c00.r, c10.r, c01.r, c11.r),
            blend(c00.g, c10.g, c01.g, c11.g),
            blend(c00.b, c10.b, c01.b, c11.b),
            blend(c00.a, c10.a, c01.a, c11.a),
        )
    }

    /// Fetch one texel from a level, interpreting the texture format. Returns
    /// transparent for out-of-range or truncated data.
    fn texel(&self, level: &MipLevel, x: u32, y: u32) -> Rgba8 {
        if x >= level.width || y >= level.height {
            return Rgba8::TRANSPARENT;
        }
        let i = y as usize * level.width as usize + x as usize;
        match self.format {
            Format::Rgba8 => {
                let off = i * 4;
                match level.data.get(off..off + 4) {
                    Some(p) => Rgba8::new(p[0], p[1], p[2], p[3]),
                    None => Rgba8::TRANSPARENT,
                }
            }
            Format::Rgb565 => {
                let off = i * 2;
                match level.data.get(off..off + 2) {
                    Some(p) => rgb565_to_rgba(u16::from_le_bytes([p[0], p[1]])),
                    None => Rgba8::TRANSPARENT,
                }
            }
            Format::R8 => match level.data.get(i) {
                Some(&l) => Rgba8::new(l, l, l, 255),
                None => Rgba8::TRANSPARENT,
            },
            Format::Bc1 => {
                let blocks_x = (level.width + 3) / 4;
                let bx = x / 4;
                let by = y / 4;
                let off = (by as usize * blocks_x as usize + bx as usize) * 8;
                match level.data.get(off..off + 8) {
                    Some(block) => {
                        let mut b = [0u8; 8];
                        b.copy_from_slice(block);
                        let palette = decode_bc1_block(&b);
                        palette[(y % 4) as usize * 4 + (x % 4) as usize]
                    }
                    None => Rgba8::TRANSPARENT,
                }
            }
        }
    }

    /// Decode one level to a fresh RGBA8 buffer (used by `generate_mips` for
    /// packed/compressed formats).
    fn decode_level(&self, index: usize) -> Vec<u8> {
        let Some(level) = self.levels.get(index) else {
            return Vec::new();
        };
        let mut out = vec![0u8; level.width as usize * level.height as usize * 4];
        for y in 0..level.height {
            for x in 0..level.width {
                let c = self.texel(level, x, y);
                let off = (y as usize * level.width as usize + x as usize) * 4;
                out[off..off + 4].copy_from_slice(&[c.r, c.g, c.b, c.a]);
            }
        }
        out
    }

    /// Decode a BC1 (DXT1) level into RGBA8.
    ///
    /// Handles both endpoint orderings: `c0 > c1` selects the four-color mode,
    /// `c0 <= c1` the three-color mode with a transparent fourth entry. Output
    /// is exactly `width * height * 4` bytes, row-major RGBA8.
    #[must_use]
    pub fn decode_bc1(data: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0u8; width as usize * height as usize * 4];
        if width == 0 || height == 0 {
            return out;
        }
        let blocks_x = (width + 3) / 4;
        let blocks_y = (height + 3) / 4;
        for by in 0..blocks_y {
            for bx in 0..blocks_x {
                let off = ((by * blocks_x + bx) * 8) as usize;
                let Some(block) = data.get(off..off + 8) else {
                    continue;
                };
                let mut b = [0u8; 8];
                b.copy_from_slice(block);
                let palette = decode_bc1_block(&b);
                for ty in 0..4 {
                    let py = by * 4 + ty;
                    if py >= height {
                        continue;
                    }
                    for tx in 0..4 {
                        let px = bx * 4 + tx;
                        if px >= width {
                            continue;
                        }
                        let c = palette[(ty * 4 + tx) as usize];
                        let o = ((py * width + px) * 4) as usize;
                        out[o..o + 4].copy_from_slice(&[c.r, c.g, c.b, c.a]);
                    }
                }
            }
        }
        out
    }
}

/// Expand a little-endian RGB565 value to opaque RGBA8.
#[must_use]
pub fn rgb565_to_rgba(v: u16) -> Rgba8 {
    let r = (v >> 11) & 0x1F;
    let g = (v >> 5) & 0x3F;
    let b = v & 0x1F;
    let r8 = ((r << 3) | (r >> 2)) as u8;
    let g8 = ((g << 2) | (g >> 4)) as u8;
    let b8 = ((b << 3) | (b >> 2)) as u8;
    Rgba8::new(r8, g8, b8, 255)
}

/// Decode one 8-byte BC1 block into its 4x4 palette-ordered texels.
fn decode_bc1_block(block: &[u8; 8]) -> [Rgba8; 16] {
    let c0 = u16::from_le_bytes([block[0], block[1]]);
    let c1 = u16::from_le_bytes([block[2], block[3]]);
    let bits = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);

    let e0 = rgb565_to_rgba(c0);
    let e1 = rgb565_to_rgba(c1);
    let mut palette = [e0, e1, e0, e1];
    if c0 > c1 {
        palette[2] = Rgba8::new(
            ((2 * u32::from(e0.r) + u32::from(e1.r)) / 3) as u8,
            ((2 * u32::from(e0.g) + u32::from(e1.g)) / 3) as u8,
            ((2 * u32::from(e0.b) + u32::from(e1.b)) / 3) as u8,
            255,
        );
        palette[3] = Rgba8::new(
            ((u32::from(e0.r) + 2 * u32::from(e1.r)) / 3) as u8,
            ((u32::from(e0.g) + 2 * u32::from(e1.g)) / 3) as u8,
            ((u32::from(e0.b) + 2 * u32::from(e1.b)) / 3) as u8,
            255,
        );
    } else {
        palette[2] = Rgba8::new(
            ((u32::from(e0.r) + u32::from(e1.r)) / 2) as u8,
            ((u32::from(e0.g) + u32::from(e1.g)) / 2) as u8,
            ((u32::from(e0.b) + u32::from(e1.b)) / 2) as u8,
            255,
        );
        palette[3] = Rgba8::TRANSPARENT;
    }

    let mut out = [Rgba8::TRANSPARENT; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        let idx = ((bits >> (2 * i)) & 0x3) as usize;
        *slot = palette[idx];
    }
    out
}

fn wrap_index(i: i32, size: u32, wrap: Wrap) -> u32 {
    let n = size as i32;
    if n <= 0 {
        return 0;
    }
    match wrap {
        Wrap::Clamp => i.clamp(0, n - 1) as u32,
        Wrap::Repeat => i.rem_euclid(n) as u32,
    }
}

/// Box-filter downsample of an RGBA8 level. Dimensions of 1 are replicated.
fn downsample_box(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    let swi = sw as usize;
    for dy in 0..dh {
        for dx in 0..dw {
            let mut acc = [0u32; 4];
            for oy in 0..2u32 {
                for ox in 0..2u32 {
                    let sx = (dx * 2 + ox).min(sw - 1) as usize;
                    let sy = (dy * 2 + oy).min(sh - 1) as usize;
                    let si = (sy * swi + sx) * 4;
                    if let Some(p) = src.get(si..si + 4) {
                        for c in 0..4 {
                            acc[c] += u32::from(p[c]);
                        }
                    }
                }
            }
            let di = (dy as usize * dw as usize + dx as usize) * 4;
            if let Some(dst) = out.get_mut(di..di + 4) {
                for c in 0..4 {
                    dst[c] = ((acc[c] + 2) / 4) as u8;
                }
            }
        }
    }
    // `swi` is only used to index the source row-major buffer.
    out
}

// ---------------------------------------------------------------------------
// Residency cache
// ---------------------------------------------------------------------------

struct Entry {
    handle: Handle<Texture>,
    bytes: usize,
    last_use: u64,
}

/// A budgeted texture arena with LRU eviction keyed by last-use frame.
pub struct TextureCache {
    arena: HandleArena<Texture>,
    entries: Vec<Entry>,
    budget: usize,
    used: usize,
}

impl TextureCache {
    #[must_use]
    pub fn new(budget: usize) -> Self {
        Self {
            arena: HandleArena::new(),
            entries: Vec::new(),
            budget,
            used: 0,
        }
    }

    /// Insert a texture. Accounting is updated immediately; eviction is left
    /// to [`TextureCache::evict_lru`].
    pub fn insert(&mut self, tex: Texture) -> Handle<Texture> {
        let bytes = tex.bytes();
        let handle = self.arena.insert(tex);
        self.entries.push(Entry {
            handle,
            bytes,
            last_use: 0,
        });
        self.used += bytes;
        handle
    }

    #[must_use]
    pub fn get(&self, h: Handle<Texture>) -> Option<&Texture> {
        self.arena.get(h)
    }

    pub fn get_mut(&mut self, h: Handle<Texture>) -> Option<&mut Texture> {
        self.arena.get_mut(h)
    }

    /// Remove a texture, returning it and reclaiming its accounted bytes.
    pub fn remove(&mut self, h: Handle<Texture>) -> Option<Texture> {
        if let Some(pos) = self.entries.iter().position(|e| e.handle == h) {
            let entry = self.entries.remove(pos);
            self.used = self.used.saturating_sub(entry.bytes);
        }
        self.arena.remove(h)
    }

    /// Mark a texture as used on `frame`.
    pub fn touch(&mut self, h: Handle<Texture>, frame: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.handle == h) {
            entry.last_use = frame;
        }
    }

    /// Evict least-recently-used textures until `used_bytes <= target_bytes`.
    /// Returns the number of textures evicted.
    pub fn evict_lru(&mut self, target_bytes: usize) -> usize {
        let mut evicted = 0;
        while self.used > target_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(i, e)| (e.last_use, *i))
                .map(|(i, _)| i)
            else {
                break;
            };
            let entry = self.entries.remove(victim);
            self.arena.remove(entry.handle);
            self.used = self.used.saturating_sub(entry.bytes);
            evicted += 1;
        }
        evicted
    }

    #[must_use]
    pub fn used_bytes(&self) -> usize {
        self.used
    }

    #[must_use]
    pub fn budget(&self) -> usize {
        self.budget
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.arena.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.arena.is_empty()
    }

    /// The underlying arena, for the shading layer's texture lookups.
    #[must_use]
    pub fn arena(&self) -> &HandleArena<Texture> {
        &self.arena
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba_level(tex: &Texture, lod: usize) -> (u32, u32) {
        let l = &tex.levels[lod];
        (l.width, l.height)
    }

    #[test]
    fn mip_level_dimensions() {
        let data = vec![0u8; 8 * 4 * 4];
        let tex = Texture::from_rgba8(8, 4, data);
        let dims: Vec<_> = tex.levels.iter().map(|l| (l.width, l.height)).collect();
        assert_eq!(dims, vec![(8, 4), (4, 2), (2, 1), (1, 1)]);
        assert_eq!(rgba_level(&tex, 3), (1, 1));
    }

    #[test]
    fn non_power_of_two_mips_stop_at_1x1() {
        let tex = Texture::solid(5, 3, Rgba8::WHITE);
        let dims: Vec<_> = tex.levels.iter().map(|l| (l.width, l.height)).collect();
        assert_eq!(dims, vec![(5, 3), (2, 1), (1, 1)]);
    }

    #[test]
    fn solid_color_propagates_through_mips() {
        let tex = Texture::solid(8, 8, Rgba8::RED);
        assert!(tex.levels.len() >= 4);
        for l in &tex.levels {
            assert_eq!(l.data.len(), l.width as usize * l.height as usize * 4);
            assert!(l.data.chunks_exact(4).all(|p| p == [255, 0, 0, 255]));
        }
        for lod in [0.0, 0.5, 1.0, 2.0, 10.0] {
            assert_eq!(tex.sample(0.3, 0.7, lod, Wrap::Repeat), Rgba8::RED);
            assert_eq!(tex.sample(1.3, -0.2, lod, Wrap::Clamp), Rgba8::RED);
        }
    }

    #[test]
    fn data_length_is_validated() {
        assert!(Texture::try_from_rgba8(2, 2, vec![0; 15]).is_err());
        assert!(Texture::try_from_rgba8(2, 2, vec![0; 16]).is_ok());
    }

    #[test]
    fn bilinear_averages_four_texels() {
        let data = vec![
            255, 0, 0, 255, // (0,0) red
            0, 255, 0, 255, // (1,0) green
            0, 0, 255, 255, // (0,1) blue
            255, 255, 255, 255, // (1,1) white
        ];
        let tex = Texture::from_rgba8_no_mips(2, 2, data);
        let c = tex.sample_bilinear(0.5, 0.5, Wrap::Clamp);
        assert!((127..=128).contains(&c.r), "r={}", c.r);
        assert!((127..=128).contains(&c.g), "g={}", c.g);
        assert!((127..=128).contains(&c.b), "b={}", c.b);
        assert_eq!(c.a, 255);
    }

    #[test]
    fn bilinear_at_texel_centers_is_exact() {
        let data = vec![
            10, 20, 30, 255, //
            40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let tex = Texture::from_rgba8_no_mips(2, 2, data);
        assert_eq!(
            tex.sample_bilinear(0.25, 0.25, Wrap::Clamp),
            Rgba8::new(10, 20, 30, 255)
        );
        assert_eq!(
            tex.sample_bilinear(0.75, 0.25, Wrap::Clamp),
            Rgba8::new(40, 50, 60, 255)
        );
        assert_eq!(
            tex.sample_bilinear(0.25, 0.75, Wrap::Clamp),
            Rgba8::new(70, 80, 90, 255)
        );
        assert_eq!(
            tex.sample_bilinear(0.75, 0.75, Wrap::Clamp),
            Rgba8::new(100, 110, 120, 255)
        );
    }

    #[test]
    fn nearest_repeat_vs_clamp() {
        let data = vec![
            255, 0, 0, 255, // red
            0, 0, 255, 255, // blue
        ];
        let tex = Texture::from_rgba8_no_mips(2, 1, data);
        // u = 1.25 -> texel index 2.
        assert_eq!(tex.sample_nearest(1.25, 0.0, Wrap::Repeat), Rgba8::RED);
        assert_eq!(tex.sample_nearest(1.25, 0.0, Wrap::Clamp), Rgba8::BLUE);
        assert_eq!(tex.sample_nearest(-0.25, 0.0, Wrap::Repeat), Rgba8::BLUE);
        assert_eq!(tex.sample_nearest(-0.25, 0.0, Wrap::Clamp), Rgba8::RED);
    }

    #[test]
    fn bilinear_repeat_wraps() {
        let data = vec![
            255, 0, 0, 255, //
            0, 0, 255, 255,
        ];
        let tex = Texture::from_rgba8_no_mips(2, 1, data);
        // u=1.0 wraps to the same as u=0.0 for Repeat.
        assert_eq!(
            tex.sample_bilinear(1.0, 0.0, Wrap::Repeat),
            tex.sample_bilinear(0.0, 0.0, Wrap::Repeat)
        );
        // Clamp at u=1 lands on the last texel.
        assert_eq!(tex.sample_bilinear(1.0, 0.0, Wrap::Clamp), Rgba8::BLUE);
    }

    #[test]
    fn bc1_solid_block() {
        // c0 == c1 == red, all indices 0.
        let mut block = [0u8; 8];
        block[0..2].copy_from_slice(&0xF800u16.to_le_bytes());
        block[2..4].copy_from_slice(&0xF800u16.to_le_bytes());
        let out = Texture::decode_bc1(&block, 4, 4);
        assert_eq!(out.len(), 4 * 4 * 4);
        for px in out.chunks_exact(4) {
            assert_eq!(px, [255, 0, 0, 255]);
        }
    }

    #[test]
    fn bc1_two_color_block() {
        // c0 red > c1 blue -> 4-color mode.
        let mut block = [0u8; 8];
        block[0..2].copy_from_slice(&0xF800u16.to_le_bytes()); // red
        block[2..4].copy_from_slice(&0x001Fu16.to_le_bytes()); // blue
        // indices for pixels 0..3 = 0,1,2,3, rest 0.
        let bits: u32 = 0 | (1 << 2) | (2 << 4) | (3 << 6);
        block[4..8].copy_from_slice(&bits.to_le_bytes());
        let out = Texture::decode_bc1(&block, 4, 4);
        assert_eq!(&out[0..4], &[255, 0, 0, 255]); // c0
        assert_eq!(&out[4..8], &[0, 0, 255, 255]); // c1
        // (2*c0 + c1) / 3 -> (170, 0, 85)
        assert_eq!(out[8], 170);
        assert_eq!(out[9], 0);
        assert_eq!(out[10], 85);
        assert_eq!(out[11], 255);
        // (c0 + 2*c1) / 3 -> (85, 0, 170)
        assert_eq!(out[12], 85);
        assert_eq!(out[13], 0);
        assert_eq!(out[14], 170);
        assert_eq!(out[15], 255);
    }

    #[test]
    fn bc1_transparent_mode() {
        // c0 <= c1 -> 3-color + transparent.
        let mut block = [0u8; 8];
        block[0..2].copy_from_slice(&0x001Fu16.to_le_bytes()); // blue (smaller)
        block[2..4].copy_from_slice(&0xF800u16.to_le_bytes()); // red
        let bits: u32 = 3; // pixel 0 uses index 3 = transparent
        block[4..8].copy_from_slice(&bits.to_le_bytes());
        let out = Texture::decode_bc1(&block, 4, 4);
        assert_eq!(&out[0..4], &[0, 0, 0, 0]);
        // index 2 is the midpoint of c0 and c1.
        let bits2: u32 = 2;
        block[4..8].copy_from_slice(&bits2.to_le_bytes());
        let out2 = Texture::decode_bc1(&block, 4, 4);
        assert_eq!(out2[0], 127);
        assert_eq!(out2[1], 0);
        assert_eq!(out2[2], 127);
        assert_eq!(out2[3], 255);
    }

    #[test]
    fn bc1_handles_partial_blocks() {
        let block = [0u8; 8];
        let out = Texture::decode_bc1(&block, 3, 2);
        assert_eq!(out.len(), 3 * 2 * 4);
    }

    #[test]
    fn bytes_counts_all_levels() {
        let tex = Texture::solid(4, 4, Rgba8::GREEN);
        let expected: usize = tex.levels.iter().map(|l| l.data.len()).sum();
        assert_eq!(tex.bytes(), expected);
        assert_eq!(tex.bytes(), 4 * 4 * 4 + 2 * 2 * 4 + 1 * 1 * 4);
    }

    #[test]
    fn cache_lru_eviction() {
        let mut cache = TextureCache::new(1 << 20);
        let t0 = Texture::solid(4, 4, Rgba8::RED);
        let per = t0.bytes();
        let h0 = cache.insert(t0);
        let h1 = cache.insert(Texture::solid(4, 4, Rgba8::GREEN));
        let h2 = cache.insert(Texture::solid(4, 4, Rgba8::BLUE));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.used_bytes(), per * 3);

        cache.touch(h0, 5);
        cache.touch(h1, 3);
        cache.touch(h2, 4);

        // Evict one: the lowest last_use (h1) goes first.
        let evicted = cache.evict_lru(per * 2);
        assert_eq!(evicted, 1);
        assert_eq!(cache.len(), 2);
        assert!(cache.get(h1).is_none());
        assert!(cache.get(h0).is_some());
        assert!(cache.get(h2).is_some());
        assert_eq!(cache.used_bytes(), per * 2);

        // Evict the rest.
        let evicted = cache.evict_lru(0);
        assert_eq!(evicted, 2);
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn cache_remove_reclaims_bytes() {
        let mut cache = TextureCache::new(1024);
        let h = cache.insert(Texture::solid(2, 2, Rgba8::WHITE));
        let bytes = cache.used_bytes();
        assert!(bytes > 0);
        let tex = cache.remove(h).expect("texture present");
        assert_eq!(tex.width, 2);
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.get(h).is_none());
        assert_eq!(cache.budget(), 1024);
    }

    #[test]
    fn cache_arena_exposes_textures() {
        let mut cache = TextureCache::new(1024);
        let h = cache.insert(Texture::solid(2, 2, Rgba8::WHITE));
        assert!(cache.arena().get(h).is_some());
        assert_eq!(cache.arena().len(), 1);
    }

    #[test]
    fn checker_alternates() {
        let tex = Texture::checker(4, 4, Rgba8::WHITE, Rgba8::BLACK, 2);
        let l0 = &tex.levels[0];
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 4 + x) * 4;
            [l0.data[o], l0.data[o + 1], l0.data[o + 2], l0.data[o + 3]]
        };
        assert_eq!(px(0, 0), [255, 255, 255, 255]);
        assert_eq!(px(2, 0), [0, 0, 0, 255]);
        assert_eq!(px(0, 2), [0, 0, 0, 255]);
        assert_eq!(px(2, 2), [255, 255, 255, 255]);
    }
}
