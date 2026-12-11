//! Scalar reference kernels.
//!
//! These define the exact semantics every other backend must reproduce; the
//! NEON tests compare against them byte-for-byte.

use gfx_core::Rect;

/// 4x4 ordered-dither matrix (values 0..=15).
pub(crate) const BAYER4: [[u32; 4]; 4] =
    [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

#[inline]
pub(crate) fn div255(x: u32) -> u32 {
    // Exact truncating `x / 255` for `x <= 65535`.
    (x + 1 + (x >> 8)) >> 8
}

/// Straight-alpha source-over of one packed pixel, matching
/// `gfx_core::Rgba8::blend_over` byte-for-byte.
#[inline]
pub(crate) fn blend_px(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let ia = 255 - sa;
    let r = div255((src & 0xFF) * sa + (dst & 0xFF) * ia + 127);
    let g = div255(((src >> 8) & 0xFF) * sa + ((dst >> 8) & 0xFF) * ia + 127);
    let b = div255(((src >> 16) & 0xFF) * sa + ((dst >> 16) & 0xFF) * ia + 127);
    let a = (sa + div255((dst >> 24) * ia + 127)).min(255);
    r | (g << 8) | (b << 16) | (a << 24)
}

#[inline]
pub(crate) fn gradient_weight(i: usize, den: u64) -> u32 {
    ((i as u64) * 256 / den) as u32
}

#[inline]
pub(crate) fn lerp_px(c0: u32, c1: u32, w: u32) -> u32 {
    let iw = 256 - w;
    let ch = |shift: u32| {
        let a = (c0 >> shift) & 0xFF;
        let b = (c1 >> shift) & 0xFF;
        ((a * iw + b * w + 128) >> 8) & 0xFF
    };
    ch(0) | (ch(8) << 8) | (ch(16) << 16) | (ch(24) << 24)
}

#[inline]
pub(crate) fn to_565_dither_px(color: u32, threshold: u32) -> u16 {
    let r = ((color & 0xFF) + (threshold >> 1)) >> 3;
    let g = (((color >> 8) & 0xFF) + (threshold >> 2)) >> 2;
    let b = (((color >> 16) & 0xFF) + (threshold >> 1)) >> 3;
    let r5 = r.min(31);
    let g6 = g.min(63);
    let b5 = b.min(31);
    ((r5 << 11) | (g6 << 5) | b5) as u16
}

pub fn fill_u32(dst: &mut [u32], color: u32) {
    dst.fill(color);
}

pub fn fill_rect_u32(dst: &mut [u32], stride: usize, rect: Rect, color: u32) {
    if stride == 0 || dst.is_empty() {
        return;
    }
    let height = dst.len() / stride;
    let x0 = rect.x.max(0) as usize;
    let x1 = (i64::from(rect.x) + i64::from(rect.w)).clamp(0, stride as i64) as usize;
    let y0 = rect.y.max(0) as usize;
    let y1 = (i64::from(rect.y) + i64::from(rect.h)).clamp(0, height as i64) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for y in y0..y1 {
        let base = y * stride;
        dst[base + x0..base + x1].fill(color);
    }
}

pub fn copy_u32(dst: &mut [u32], src: &[u32]) {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
}

pub fn blend_over_u32(dst: &mut [u32], src: &[u32]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = blend_px(s, *d);
    }
}

pub fn blend_solid_u32(dst: &mut [u32], color: u32, count: usize) {
    let n = count.min(dst.len());
    for d in &mut dst[..n] {
        *d = blend_px(color, *d);
    }
}

pub fn gradient_u32(dst: &mut [u32], c0: u32, c1: u32) {
    let n = dst.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        dst[0] = c0;
        return;
    }
    let den = (n - 1) as u64;
    for (i, px) in dst.iter_mut().enumerate() {
        *px = lerp_px(c0, c1, gradient_weight(i, den));
    }
}

pub fn upscale_nearest_u32(
    dst: &mut [u32],
    dw: usize,
    dh: usize,
    src: &[u32],
    sw: usize,
    sh: usize,
) {
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 {
        return;
    }
    if src.len() < sw.saturating_mul(sh) {
        return;
    }
    let rows = dh.min(dst.len() / dw);
    for y in 0..rows {
        let sy = y * sh / dh;
        let src_row = &src[sy * sw..sy * sw + sw];
        let dst_row = &mut dst[y * dw..y * dw + dw];
        for (x, out) in dst_row.iter_mut().enumerate() {
            *out = src_row[x * sw / dw];
        }
    }
}

pub fn rgba8888_to_565_dither(dst: &mut [u16], src: &[u32], w: usize, h: usize) {
    if w == 0 {
        return;
    }
    let rows = h.min(dst.len() / w).min(src.len() / w);
    for y in 0..rows {
        let bayer = &BAYER4[y & 3];
        let src_row = &src[y * w..y * w + w];
        let dst_row = &mut dst[y * w..y * w + w];
        for (x, out) in dst_row.iter_mut().enumerate() {
            *out = to_565_dither_px(src_row[x], bayer[x & 3]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Rgba8;

    #[test]
    fn blend_matches_core_reference() {
        // Deterministic pseudo-random pairs, including both alpha endpoints.
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..2000 {
            let s = (next() as u32) & 0x00FF_FFFF | (u32::from(i % 2 == 0) * 0xFF) << 24;
            let d = next() as u32;
            let s = if i % 7 == 0 { s | 0xFF00_0000 } else { s };
            let expected = Rgba8::from_u32(s).blend_over(Rgba8::from_u32(d)).to_u32();
            assert_eq!(blend_px(s, d), expected, "src={s:#x} dst={d:#x}");
        }
    }

    #[test]
    fn opaque_and_transparent_blend() {
        assert_eq!(blend_px(0xFF00_00FF, 0xFF12_3456), 0xFF00_00FF);
        assert_eq!(blend_px(0x0012_3456, 0x89AB_CDEF), 0x89AB_CDEF);
    }

    #[test]
    fn fill_rect_clips() {
        let mut buf = vec![0u32; 4 * 3];
        fill_rect_u32(&mut buf, 4, Rect::new(-2, -1, 4, 3), 9);
        // Only x in 0..2, y in 0..2 of the 4x3 buffer is covered.
        assert_eq!(buf, vec![9, 9, 0, 0, 9, 9, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn gradient_endpoints() {
        let mut buf = vec![0u32; 5];
        gradient_u32(&mut buf, 0x0011_2233, 0xFF44_5566);
        assert_eq!(buf[0], 0x0011_2233);
        assert_eq!(buf[4], 0xFF44_5566);
    }

    #[test]
    fn upscale_doubles() {
        let src = [1u32, 2, 3, 4];
        let mut dst = vec![0u32; 16];
        upscale_nearest_u32(&mut dst, 4, 4, &src, 2, 2);
        assert_eq!(dst, vec![1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]);
    }

    #[test]
    fn dither_565_round_trips_primaries() {
        let mut dst = [0u16; 1];
        rgba8888_to_565_dither(&mut dst, &[0x0000_00FF], 1, 1);
        // Pure red with threshold 0.
        assert_eq!(dst[0], 31 << 11);
    }
}
