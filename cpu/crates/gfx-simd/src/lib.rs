//! `gfx-simd` — pixel kernels with an AArch64 NEON backend and a scalar
//! fallback.
//!
//! Every public function is a safe wrapper. On `aarch64` it dispatches to
//! [`neon`] (NEON is baseline in AArch64); elsewhere it uses [`scalar`]. The
//! two backends are required to be byte-identical, which the tests check on
//! random buffers, empty slices, non-multiple-of-four lengths and clipped
//! rectangles.

pub mod scalar;

#[cfg(target_arch = "aarch64")]
pub mod neon;

#[cfg(target_arch = "aarch64")]
use neon as imp;
#[cfg(not(target_arch = "aarch64"))]
use scalar as imp;

use gfx_core::Rect;

/// Fill the whole slice with `color`.
pub fn fill_u32(dst: &mut [u32], color: u32) {
    imp::fill_u32(dst, color);
}

/// Fill `rect`, clipped to the `stride`-wide, `dst.len() / stride`-tall buffer.
pub fn fill_rect_u32(dst: &mut [u32], stride: usize, rect: Rect, color: u32) {
    imp::fill_rect_u32(dst, stride, rect, color);
}

/// Copy `min(dst.len(), src.len())` pixels.
pub fn copy_u32(dst: &mut [u32], src: &[u32]) {
    imp::copy_u32(dst, src);
}

/// Straight-alpha source-over composite of `src` onto `dst`.
pub fn blend_over_u32(dst: &mut [u32], src: &[u32]) {
    imp::blend_over_u32(dst, src);
}

/// Composite one color over the first `count` pixels of `dst`.
pub fn blend_solid_u32(dst: &mut [u32], color: u32, count: usize) {
    imp::blend_solid_u32(dst, color, count);
}

/// Horizontal gradient from `c0` (left) to `c1` (right).
pub fn gradient_u32(dst: &mut [u32], c0: u32, c1: u32) {
    imp::gradient_u32(dst, c0, c1);
}

/// Nearest-neighbour upscale from `sw`x`sh` into `dw`x`dh`.
pub fn upscale_nearest_u32(
    dst: &mut [u32],
    dw: usize,
    dh: usize,
    src: &[u32],
    sw: usize,
    sh: usize,
) {
    imp::upscale_nearest_u32(dst, dw, dh, src, sw, sh);
}

/// Convert RGBA8888 to RGB565 with 4x4 Bayer ordered dithering.
pub fn rgba8888_to_565_dither(dst: &mut [u16], src: &[u32], w: usize, h: usize) {
    imp::rgba8888_to_565_dither(dst, src, w, h);
}

/// Name of the active backend: `"neon"` or `"scalar"`.
pub fn dispatch_name() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "neon"
    } else {
        "scalar"
    }
}

#[cfg(test)]
mod basic_tests {
    use super::*;

    #[test]
    fn dispatch_name_is_consistent() {
        let name = dispatch_name();
        assert!(name == "neon" || name == "scalar");
        if cfg!(target_arch = "aarch64") {
            assert_eq!(name, "neon");
        } else {
            assert_eq!(name, "scalar");
        }
    }

    #[test]
    fn public_wrappers_run() {
        let mut buf = [0u32; 7];
        fill_u32(&mut buf, 0x1122_3344);
        assert!(buf.iter().all(|&p| p == 0x1122_3344));

        let src = [1u32, 2, 3];
        copy_u32(&mut buf, &src);
        assert_eq!(&buf[..3], &src);

        blend_solid_u32(&mut buf, 0x0000_00FF, 2);
        blend_over_u32(&mut buf, &[0x8000_00FF; 2]);

        let mut grad = [0u32; 4];
        gradient_u32(&mut grad, 0, 0xFFFF_FFFF);
        assert_eq!(grad[0], 0);

        let mut small = [0u32; 2];
        upscale_nearest_u32(&mut small, 2, 1, &[7, 8], 2, 1);
        assert_eq!(small, [7, 8]);

        let mut packed = [0u16; 4];
        rgba8888_to_565_dither(&mut packed, &[0xFFFF_FFFF; 4], 2, 2);

        let mut rect_buf = [0u32; 6];
        fill_rect_u32(&mut rect_buf, 3, Rect::new(1, 1, 1, 1), 5);
        assert_eq!(rect_buf, [0, 0, 0, 0, 5, 0]);
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod backend_parity {
    use super::*;
    use gfx_core::Rgba8;

    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        fn next_u64(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn u32(&mut self) -> u32 {
            self.next_u64() as u32
        }

        fn range(&mut self, lo: usize, hi: usize) -> usize {
            debug_assert!(hi >= lo);
            lo + (self.next_u64() as usize) % (hi - lo + 1)
        }

        fn vec(&mut self, len: usize) -> Vec<u32> {
            (0..len).map(|_| self.u32()).collect()
        }

        fn rect(&mut self) -> Rect {
            Rect::new(
                self.range(0, 60) as i32 - 30,
                self.range(0, 40) as i32 - 20,
                self.range(0, 60) as i32 - 20,
                self.range(0, 40) as i32 - 15,
            )
        }
    }

    fn assert_eq_vec<T: PartialEq + core::fmt::Debug>(a: &[T], b: &[T], what: &str) {
        assert_eq!(a.len(), b.len(), "{what}: length mismatch");
        assert!(a == b, "{what}: scalar and NEON differ");
    }

    #[test]
    fn fill_parity() {
        let mut rng = Rng::new(2);
        for &len in &[0usize, 1, 2, 3, 4, 5, 7, 8, 15, 16, 17, 63, 64, 65, 100] {
            let color = rng.u32();
            let mut a = vec![0u32; len];
            let mut b = vec![0u32; len];
            scalar::fill_u32(&mut a, color);
            neon::fill_u32(&mut b, color);
            assert_eq_vec(&a, &b, "fill_u32");
        }
    }

    #[test]
    fn copy_parity() {
        let mut rng = Rng::new(3);
        for &(dl, sl) in &[
            (0usize, 0usize),
            (0, 5),
            (5, 0),
            (1, 1),
            (3, 5),
            (5, 3),
            (7, 9),
            (16, 16),
            (17, 13),
        ] {
            let src = rng.vec(sl);
            let mut a = rng.vec(dl);
            let mut b = a.clone();
            scalar::copy_u32(&mut a, &src);
            neon::copy_u32(&mut b, &src);
            assert_eq_vec(&a, &b, "copy_u32");
        }
    }

    #[test]
    fn blend_parity_and_reference() {
        let mut rng = Rng::new(4);
        for &len in &[0usize, 1, 2, 3, 5, 8, 13, 31, 32, 33] {
            let src = rng.vec(len);
            let dst = rng.vec(len);
            let mut a = dst.clone();
            let mut b = dst.clone();
            scalar::blend_over_u32(&mut a, &src);
            neon::blend_over_u32(&mut b, &src);
            assert_eq_vec(&a, &b, "blend_over_u32");

            // Cross-check NEON against the gfx-core reference implementation.
            for i in 0..len {
                let expected = Rgba8::from_u32(src[i])
                    .blend_over(Rgba8::from_u32(dst[i]))
                    .to_u32();
                assert_eq!(b[i], expected, "blend pixel {i}");
            }
        }

        // Alpha endpoints explicitly.
        let src = [0x0000_00FFu32, 0xFF00_00FF, 0x80FF_0000, 0x0012_3456];
        let dst = [0xFFFF_FFFFu32, 0x1122_3344, 0x0000_0000, 0x89AB_CDEF];
        let mut a = dst;
        let mut b = dst;
        scalar::blend_over_u32(&mut a, &src);
        neon::blend_over_u32(&mut b, &src);
        assert_eq_vec(&a, &b, "blend endpoints");
    }

    #[test]
    fn blend_solid_parity() {
        let mut rng = Rng::new(5);
        for &(len, count) in &[
            (0usize, 0usize),
            (0, 5),
            (5, 0),
            (1, 1),
            (3, 10),
            (7, 4),
            (16, 16),
        ] {
            let color = rng.u32();
            let mut a = rng.vec(len);
            let mut b = a.clone();
            scalar::blend_solid_u32(&mut a, color, count);
            neon::blend_solid_u32(&mut b, color, count);
            assert_eq_vec(&a, &b, "blend_solid_u32");
        }
    }

    #[test]
    fn gradient_parity() {
        let mut rng = Rng::new(6);
        for &len in &[0usize, 1, 2, 3, 4, 5, 8, 9, 16, 17, 64, 100] {
            let c0 = rng.u32();
            let c1 = rng.u32();
            let mut a = vec![0u32; len];
            let mut b = vec![0u32; len];
            scalar::gradient_u32(&mut a, c0, c1);
            neon::gradient_u32(&mut b, c0, c1);
            assert_eq_vec(&a, &b, "gradient_u32");
            if len > 1 {
                assert_eq!(a[0], c0);
                assert_eq!(a[len - 1], c1);
            }
        }
    }

    #[test]
    fn fill_rect_parity_and_clipping() {
        let mut rng = Rng::new(7);
        for _ in 0..300 {
            let stride = rng.range(1, 40);
            let height = rng.range(0, 20);
            let len = stride * height;
            let rect = rng.rect();
            let color = rng.u32();
            let mut a = rng.vec(len);
            let mut b = a.clone();
            scalar::fill_rect_u32(&mut a, stride, rect, color);
            neon::fill_rect_u32(&mut b, stride, rect, color);
            assert_eq_vec(&a, &b, "fill_rect_u32");
        }

        // Explicit clipping edge cases on a 4x3 buffer.
        let cases = [
            Rect::new(-10, -10, 5, 5),
            Rect::new(3, 2, 100, 100),
            Rect::new(0, 0, 0, 0),
            Rect::new(10, 10, 5, 5),
            Rect::new(-5, 1, 100, 1),
            Rect::new(1, -100, 2, 1000),
        ];
        for rect in cases {
            let mut a = vec![1u32; 12];
            let mut b = a.clone();
            scalar::fill_rect_u32(&mut a, 4, rect, 7);
            neon::fill_rect_u32(&mut b, 4, rect, 7);
            assert_eq_vec(&a, &b, "fill_rect clipping");
        }
    }

    #[test]
    fn upscale_parity() {
        let mut rng = Rng::new(8);
        for _ in 0..200 {
            let sw = rng.range(1, 10);
            let sh = rng.range(1, 8);
            let dw = rng.range(1, 25);
            let dh = rng.range(1, 20);
            let src = rng.vec(sw * sh);
            let mut a = vec![0u32; dw * dh];
            let mut b = vec![0u32; dw * dh];
            scalar::upscale_nearest_u32(&mut a, dw, dh, &src, sw, sh);
            neon::upscale_nearest_u32(&mut b, dw, dh, &src, sw, sh);
            assert_eq_vec(&a, &b, "upscale_nearest_u32");
        }

        // Identity scale must copy exactly.
        let src = rng.vec(12);
        let mut a = vec![0u32; 12];
        let mut b = vec![0u32; 12];
        scalar::upscale_nearest_u32(&mut a, 4, 3, &src, 4, 3);
        neon::upscale_nearest_u32(&mut b, 4, 3, &src, 4, 3);
        assert_eq_vec(&a, &src, "upscale identity");
        assert_eq_vec(&b, &src, "upscale identity neon");
    }

    #[test]
    fn dither_565_parity() {
        let mut rng = Rng::new(9);
        for _ in 0..200 {
            let w = rng.range(1, 25);
            let h = rng.range(1, 10);
            let src = rng.vec(w * h);
            let mut a = vec![0u16; w * h];
            let mut b = vec![0u16; w * h];
            scalar::rgba8888_to_565_dither(&mut a, &src, w, h);
            neon::rgba8888_to_565_dither(&mut b, &src, w, h);
            assert_eq_vec(&a, &b, "rgba8888_to_565_dither");
        }

        // Widths that are not multiples of four, including 1 and 3.
        for w in 1..=7usize {
            let h = 3;
            let src = rng.vec(w * h);
            let mut a = vec![0u16; w * h];
            let mut b = vec![0u16; w * h];
            scalar::rgba8888_to_565_dither(&mut a, &src, w, h);
            neon::rgba8888_to_565_dither(&mut b, &src, w, h);
            assert_eq_vec(&a, &b, "dither odd width");
        }
    }

    #[test]
    fn zero_sized_calls_are_noops() {
        let mut empty: [u32; 0] = [];
        scalar::fill_u32(&mut empty, 1);
        neon::fill_u32(&mut empty, 1);
        scalar::copy_u32(&mut empty, &[]);
        neon::copy_u32(&mut empty, &[]);
        scalar::blend_over_u32(&mut empty, &[]);
        neon::blend_over_u32(&mut empty, &[]);
        scalar::gradient_u32(&mut empty, 1, 2);
        neon::gradient_u32(&mut empty, 1, 2);
        let mut empty16: [u16; 0] = [];
        scalar::rgba8888_to_565_dither(&mut empty16, &[], 0, 0);
        neon::rgba8888_to_565_dither(&mut empty16, &[], 0, 0);
    }
}
