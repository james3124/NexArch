//! The platform surface contract. The Android crate implements this over
//! `ANativeWindow`; the host harness implements it over a heap buffer.

use core::fmt;

use crate::config::SurfaceFormat;
use crate::error::Result;
use crate::math::Rect;

/// A locked surface buffer. The pointer is owned by the window system and is
/// valid only until [`Surface::unlock_and_post`] is called.
#[derive(Clone, Copy)]
pub struct SurfaceBuffer {
    /// Base pointer of the locked region.
    pub ptr: *mut u8,
    /// Total accessible bytes (`stride * height`).
    pub len: usize,
    pub width: u32,
    pub height: u32,
    /// Bytes per row, which may exceed `width * bpp`.
    pub stride: usize,
    pub format: SurfaceFormat,
}

impl fmt::Debug for SurfaceBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SurfaceBuffer")
            .field("ptr", &self.ptr)
            .field("len", &self.len)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("format", &self.format)
            .finish()
    }
}

impl SurfaceBuffer {
    #[must_use]
    pub const fn new(
        ptr: *mut u8,
        len: usize,
        width: u32,
        height: u32,
        stride: usize,
        format: SurfaceFormat,
    ) -> Self {
        Self {
            ptr,
            len,
            width,
            height,
            stride,
            format,
        }
    }

    /// Number of whole pixels in the buffer.
    #[must_use]
    pub const fn pixel_count(&self) -> usize {
        self.len / self.format.bytes_per_pixel()
    }

    /// Pixels per row (stride measured in pixels).
    #[must_use]
    pub const fn pixel_stride(&self) -> usize {
        self.stride / self.format.bytes_per_pixel()
    }

    /// View the locked buffer as 32-bit pixels. Only valid for `Rgba8888`.
    ///
    /// # Safety
    /// The buffer must remain locked for the returned lifetime, the format
    /// must be `Rgba8888`, and no other reference to the buffer may exist.
    #[must_use]
    pub unsafe fn as_u32_mut<'a>(&mut self) -> &'a mut [u32] {
        debug_assert_eq!(self.format, SurfaceFormat::Rgba8888);
        let count = self.len / 4;
        // SAFETY: caller guarantees the pointer is valid for `len` bytes and
        // the buffer stays locked for `'a`; alignment of ANativeWindow buffers
        // is at least 4 bytes.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.cast::<u32>(), count) }
    }

    /// View the locked buffer as 16-bit pixels. Only valid for `Rgb565`.
    ///
    /// # Safety
    /// Same requirements as [`SurfaceBuffer::as_u32_mut`], with `Rgb565`.
    #[must_use]
    pub unsafe fn as_u16_mut<'a>(&mut self) -> &'a mut [u16] {
        debug_assert_eq!(self.format, SurfaceFormat::Rgb565);
        let count = self.len / 2;
        // SAFETY: see `as_u32_mut`.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.cast::<u16>(), count) }
    }

    /// View the locked buffer as bytes.
    ///
    /// # Safety
    /// Same requirements as [`SurfaceBuffer::as_u32_mut`].
    #[must_use]
    pub unsafe fn as_bytes_mut<'a>(&mut self) -> &'a mut [u8] {
        // SAFETY: caller guarantees validity for `len` bytes.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

/// A display sink. The engine renders into the buffer returned by
/// [`Surface::lock`] and posts the union of damage on unlock.
pub trait Surface {
    /// Current surface dimensions in pixels.
    fn size(&self) -> (u32, u32);

    /// Pixel format of the locked buffer.
    fn format(&self) -> SurfaceFormat;

    /// Request new buffer geometry. May stall for 5–15 ms; call only at tier
    /// transitions or resize.
    fn set_geometry(&mut self, width: u32, height: u32, format: SurfaceFormat) -> Result<()>;

    /// Lock the next buffer for CPU writes.
    fn lock(&mut self) -> Result<SurfaceBuffer>;

    /// Post the locked buffer, updating only `dirty`.
    fn unlock_and_post(&mut self, dirty: Rect) -> Result<()>;

    /// True once the underlying surface has been destroyed.
    fn is_lost(&self) -> bool {
        false
    }
}
