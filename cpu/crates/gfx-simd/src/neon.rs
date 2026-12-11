//! AArch64 NEON kernels.
//!
//! Every public function here is safe; the `unsafe` blocks are the NEON
//! intrinsics, each annotated with a `// SAFETY:` comment. Tails that do not
//! fill a 4-lane vector are handed to [`crate::scalar`] so the two backends are
//! byte-identical.

use core::arch::aarch64::*;

use gfx_core::Rect;

use crate::scalar::{self, BAYER4};

/// Exact `x / 255` for `x <= 65535`, four lanes at a time.
#[inline]
fn div255(x: uint32x4_t) -> uint32x4_t {
    // SAFETY: pure NEON register arithmetic; no memory is touched.
    unsafe {
        let t = vaddq_u32(x, vaddq_u32(vdupq_n_u32(1), vshrq_n_u32(x, 8)));
        vshrq_n_u32(t, 8)
    }
}

/// Straight-alpha source-over for four packed pixels.
#[inline]
fn blend_vec(src: uint32x4_t, dst: uint32x4_t) -> uint32x4_t {
    // SAFETY: pure NEON register arithmetic; no memory is touched.
    unsafe {
        let mask = vdupq_n_u32(0xFF);
        let k127 = vdupq_n_u32(127);
        let sa = vshrq_n_u32(src, 24);
        let ia = vsubq_u32(vdupq_n_u32(255), sa);

        let sr = vandq_u32(src, mask);
        let sg = vandq_u32(vshrq_n_u32(src, 8), mask);
        let sb = vandq_u32(vshrq_n_u32(src, 16), mask);

        let dr = vandq_u32(dst, mask);
        let dg = vandq_u32(vshrq_n_u32(dst, 8), mask);
        let db = vandq_u32(vshrq_n_u32(dst, 16), mask);
        let da = vshrq_n_u32(dst, 24);

        let r = div255(vaddq_u32(
            vaddq_u32(vmulq_u32(sr, sa), vmulq_u32(dr, ia)),
            k127,
        ));
        let g = div255(vaddq_u32(
            vaddq_u32(vmulq_u32(sg, sa), vmulq_u32(dg, ia)),
            k127,
        ));
        let b = div255(vaddq_u32(
            vaddq_u32(vmulq_u32(sb, sa), vmulq_u32(db, ia)),
            k127,
        ));
        let a = vminq_u32(
            vaddq_u32(sa, div255(vaddq_u32(vmulq_u32(da, ia), k127))),
            vdupq_n_u32(255),
        );

        let rg = vorrq_u32(r, vshlq_n_u32(g, 8));
        let ba = vorrq_u32(vshlq_n_u32(b, 16), vshlq_n_u32(a, 24));
        vorrq_u32(rg, ba)
    }
}

/// One 8-bit channel of `(a*(256-w) + b*w + 128) >> 8` over four lanes.
#[inline]
fn lerp_channel(a: uint32x4_t, b: uint32x4_t, iw: uint32x4_t, w: uint32x4_t) -> uint32x4_t {
    // SAFETY: pure NEON register arithmetic; no memory is touched.
    unsafe {
        let t = vaddq_u32(
            vaddq_u32(vmulq_u32(a, iw), vmulq_u32(b, w)),
            vdupq_n_u32(128),
        );
        vandq_u32(vshrq_n_u32(t, 8), vdupq_n_u32(0xFF))
    }
}

pub fn fill_u32(dst: &mut [u32], color: u32) {
    let main = dst.len() & !3;
    // SAFETY: `main <= dst.len()`; every 4-lane store writes 16 bytes fully
    // inside the slice at a 4-element-aligned offset.
    unsafe {
        let v = vdupq_n_u32(color);
        let mut i = 0;
        while i < main {
            vst1q_u32(dst.as_mut_ptr().add(i), v);
            i += 4;
        }
    }
    scalar::fill_u32(&mut dst[main..], color);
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
        fill_u32(&mut dst[base + x0..base + x1], color);
    }
}

pub fn copy_u32(dst: &mut [u32], src: &[u32]) {
    let n = dst.len().min(src.len());
    let main = n & !3;
    // SAFETY: reads and writes stay within `n <= min(dst.len(), src.len())`
    // elements.
    unsafe {
        let mut i = 0;
        while i < main {
            let v = vld1q_u32(src.as_ptr().add(i));
            vst1q_u32(dst.as_mut_ptr().add(i), v);
            i += 4;
        }
    }
    dst[main..n].copy_from_slice(&src[main..n]);
}

pub fn blend_over_u32(dst: &mut [u32], src: &[u32]) {
    let n = dst.len().min(src.len());
    let main = n & !3;
    // SAFETY: both loads and the store address at most `main-1 < n` elements.
    unsafe {
        let mut i = 0;
        while i < main {
            let s = vld1q_u32(src.as_ptr().add(i));
            let d = vld1q_u32(dst.as_ptr().add(i));
            vst1q_u32(dst.as_mut_ptr().add(i), blend_vec(s, d));
            i += 4;
        }
    }
    scalar::blend_over_u32(&mut dst[main..n], &src[main..n]);
}

pub fn blend_solid_u32(dst: &mut [u32], color: u32, count: usize) {
    let n = count.min(dst.len());
    let main = n & !3;
    // SAFETY: the store stays within `main <= n <= dst.len()` elements.
    unsafe {
        let s = vdupq_n_u32(color);
        let mut i = 0;
        while i < main {
            let d = vld1q_u32(dst.as_ptr().add(i));
            vst1q_u32(dst.as_mut_ptr().add(i), blend_vec(s, d));
            i += 4;
        }
    }
    scalar::blend_solid_u32(&mut dst[main..n], color, n - main);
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
    let main = n & !3;
    // SAFETY: `main <= dst.len()`; all vector stores stay inside the slice.
    unsafe {
        let ar = vdupq_n_u32(c0 & 0xFF);
        let ag = vdupq_n_u32((c0 >> 8) & 0xFF);
        let ab = vdupq_n_u32((c0 >> 16) & 0xFF);
        let aa = vdupq_n_u32(c0 >> 24);
        let br = vdupq_n_u32(c1 & 0xFF);
        let bg = vdupq_n_u32((c1 >> 8) & 0xFF);
        let bb = vdupq_n_u32((c1 >> 16) & 0xFF);
        let ba = vdupq_n_u32(c1 >> 24);
        let k256 = vdupq_n_u32(256);

        let mut i = 0;
        while i < main {
            let weights = [
                scalar::gradient_weight(i, den),
                scalar::gradient_weight(i + 1, den),
                scalar::gradient_weight(i + 2, den),
                scalar::gradient_weight(i + 3, den),
            ];
            let w = vld1q_u32(weights.as_ptr());
            let iw = vsubq_u32(k256, w);
            let r = lerp_channel(ar, br, iw, w);
            let g = lerp_channel(ag, bg, iw, w);
            let b = lerp_channel(ab, bb, iw, w);
            let a = lerp_channel(aa, ba, iw, w);
            let out = vorrq_u32(
                vorrq_u32(r, vshlq_n_u32(g, 8)),
                vorrq_u32(vshlq_n_u32(b, 16), vshlq_n_u32(a, 24)),
            );
            vst1q_u32(dst.as_mut_ptr().add(i), out);
            i += 4;
        }
    }
    for i in main..n {
        dst[i] = scalar::lerp_px(c0, c1, scalar::gradient_weight(i, den));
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
    let main = dw & !3;
    for y in 0..rows {
        let sy = y * sh / dh;
        let src_row = &src[sy * sw..sy * sw + sw];
        let dst_row = &mut dst[y * dw..y * dw + dw];
        if sw == dw {
            // SAFETY: `main <= dw == sw`, so 4-lane loads/stores stay in range.
            unsafe {
                let mut x = 0;
                while x < main {
                    let v = vld1q_u32(src_row.as_ptr().add(x));
                    vst1q_u32(dst_row.as_mut_ptr().add(x), v);
                    x += 4;
                }
            }
            dst_row[main..].copy_from_slice(&src_row[main..]);
        } else {
            // Gather four nearest samples into a stack vector, then store it
            // with one NEON write. The gather itself is inherently scalar.
            // SAFETY: `main <= dw`, so the store covers only `dst_row`; each
            // `(x + lane) < dw` and `sw` is the source row length.
            unsafe {
                let mut x = 0;
                while x < main {
                    let mut tmp = [0u32; 4];
                    for (lane, slot) in tmp.iter_mut().enumerate() {
                        *slot = src_row[(x + lane) * sw / dw];
                    }
                    let v = vld1q_u32(tmp.as_ptr());
                    vst1q_u32(dst_row.as_mut_ptr().add(x), v);
                    x += 4;
                }
            }
            for x in main..dw {
                dst_row[x] = src_row[x * sw / dw];
            }
        }
    }
}

pub fn rgba8888_to_565_dither(dst: &mut [u16], src: &[u32], w: usize, h: usize) {
    if w == 0 {
        return;
    }
    let rows = h.min(dst.len() / w).min(src.len() / w);
    let main = w & !3;
    for y in 0..rows {
        let bayer = &BAYER4[y & 3];
        let src_row = &src[y * w..y * w + w];
        let dst_row = &mut dst[y * w..y * w + w];
        // SAFETY: `main <= w`; loads and 4-lane `u16` stores stay inside the
        // rows. The threshold vectors are built from the 4x4 Bayer row.
        unsafe {
            let tr_arr = [bayer[0] >> 1, bayer[1] >> 1, bayer[2] >> 1, bayer[3] >> 1];
            let tg_arr = [bayer[0] >> 2, bayer[1] >> 2, bayer[2] >> 2, bayer[3] >> 2];
            let tr = vld1q_u32(tr_arr.as_ptr());
            let tg = vld1q_u32(tg_arr.as_ptr());
            let mask = vdupq_n_u32(0xFF);
            let k31 = vdupq_n_u32(31);
            let k63 = vdupq_n_u32(63);

            let mut x = 0;
            while x < main {
                let c = vld1q_u32(src_row.as_ptr().add(x));
                let r = vandq_u32(c, mask);
                let g = vandq_u32(vshrq_n_u32(c, 8), mask);
                let b = vandq_u32(vshrq_n_u32(c, 16), mask);
                let r5 = vminq_u32(vshrq_n_u32(vaddq_u32(r, tr), 3), k31);
                let g6 = vminq_u32(vshrq_n_u32(vaddq_u32(g, tg), 2), k63);
                let b5 = vminq_u32(vshrq_n_u32(vaddq_u32(b, tr), 3), k31);
                let out = vorrq_u32(vshlq_n_u32(r5, 11), vorrq_u32(vshlq_n_u32(g6, 5), b5));
                vst1_u16(dst_row.as_mut_ptr().add(x), vmovn_u32(out));
                x += 4;
            }
        }
        for x in main..w {
            dst_row[x] = scalar::to_565_dither_px(src_row[x], bayer[x & 3]);
        }
    }
}
