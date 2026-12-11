//! Present targets: direct-to-surface, or an internal u32 buffer that is
//! upscaled / dithered into the window buffer on present.

use gfx_core::{GfxError, Rect, Result, SurfaceBuffer, SurfaceFormat};
use gfx_simd;

/// A u32 render target. `stride` is in pixels.
#[derive(Clone, Copy, Debug)]
pub struct TargetBuffer {
    pub ptr: *mut u32,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

impl TargetBuffer {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.stride * self.height as usize
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Safety
    /// The pointer must be valid for `len()` u32s and remain so for `'a`.
    #[must_use]
    pub unsafe fn as_slice_mut<'a>(&self) -> &'a mut [u32] {
        // SAFETY: caller guarantees the buffer is valid for `len()` pixels and
        // exclusively borrowed for `'a`.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len()) }
    }

    #[must_use]
    pub const fn rect(&self) -> Rect {
        Rect::new(0, 0, self.width as i32, self.height as i32)
    }
}

/// A `Send + Sync` view of the target base pointer for worker threads.
///
/// Each worker only writes the pixels of the tile it was assigned, and the
/// tile ranges are disjoint, so sharing the base pointer is sound.
#[derive(Clone, Copy, Debug)]
pub struct SharedTarget {
    pub ptr: *mut u32,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

// SAFETY: see the type-level comment; writes are partitioned by tile.
unsafe impl Send for SharedTarget {}
// SAFETY: same as above.
unsafe impl Sync for SharedTarget {}

impl SharedTarget {
    #[must_use]
    pub const fn new(ptr: *mut u32, stride: usize, width: u32, height: u32) -> Self {
        Self {
            ptr,
            stride,
            width,
            height,
        }
    }

    #[must_use]
    pub const fn from_target(t: &TargetBuffer) -> Self {
        Self {
            ptr: t.ptr,
            stride: t.stride,
            width: t.width,
            height: t.height,
        }
    }
}

/// Copy/upscale/dither `src` into the locked surface buffer. Returns the full
/// window rect that was written.
pub fn present_scaled(
    buf: &mut SurfaceBuffer,
    src: TargetBuffer,
    dst_w: u32,
    dst_h: u32,
    format: SurfaceFormat,
) -> Result<Rect> {
    if src.width == 0 || src.height == 0 || dst_w == 0 || dst_h == 0 {
        return Err(GfxError::InvalidConfig("zero-sized present"));
    }
    match format {
        SurfaceFormat::Rgba8888 => {
            // SAFETY: the surface is locked for the duration of this call.
            let dst = unsafe { buf.as_u32_mut() };
            let dst_stride = buf.pixel_stride();
            // SAFETY: `src` is the engine-owned internal buffer, valid for
            // `src.len()` pixels.
            let src_slice = unsafe { core::slice::from_raw_parts(src.ptr, src.len()) };
            if src.width == dst_w && src.height == dst_h && dst_stride == dst_w as usize {
                gfx_simd::copy_u32(dst, &src_slice[..(dst_w as usize * dst_h as usize)]);
            } else {
                for y in 0..dst_h as usize {
                    let sy = (y as u64 * u64::from(src.height) / u64::from(dst_h)) as usize;
                    let sy = sy.min(src.height as usize - 1);
                    let src_row = &src_slice[sy * src.stride..sy * src.stride + src.width as usize];
                    let dst_row = &mut dst[y * dst_stride..y * dst_stride + dst_w as usize];
                    for (x, out) in dst_row.iter_mut().enumerate() {
                        let sx = (x as u64 * u64::from(src.width) / u64::from(dst_w)) as usize;
                        *out = src_row[sx.min(src.width as usize - 1)];
                    }
                }
            }
        }
        SurfaceFormat::Rgb565 => {
            // SAFETY: the surface is locked for the duration of this call.
            let dst = unsafe { buf.as_u16_mut() };
            let dst_stride = buf.pixel_stride();
            // SAFETY: `src` is valid for `src.len()` pixels.
            let src_slice = unsafe { core::slice::from_raw_parts(src.ptr, src.len()) };
            for y in 0..dst_h as usize {
                let sy = (y as u64 * u64::from(src.height) / u64::from(dst_h)) as usize;
                let sy = sy.min(src.height as usize - 1);
                let src_row = &src_slice[sy * src.stride..sy * src.stride + src.width as usize];
                let dst_row = &mut dst[y * dst_stride..y * dst_stride + dst_w as usize];
                for (x, out) in dst_row.iter_mut().enumerate() {
                    let sx = (x as u64 * u64::from(src.width) / u64::from(dst_w)) as usize;
                    let c = gfx_core::Rgba8::from_u32(src_row[sx.min(src.width as usize - 1)]);
                    *out = gfx_shade::dither_565(c, x as i32, y as i32);
                }
            }
        }
    }
    Ok(Rect::new(0, 0, dst_w as i32, dst_h as i32))
}
