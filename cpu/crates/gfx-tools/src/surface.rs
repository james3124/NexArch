//! A heap-backed [`Surface`] for host runs and headless rendering.
//!
//! The storage is a `Vec<u32>` so the pixel pointer is always 4-byte aligned
//! even for RGB565 surfaces, and `lock` can hand the engine a real
//! `SurfaceBuffer` without borrowing tricks.

use gfx_core::{GfxError, Rect, Result, Surface, SurfaceBuffer, SurfaceFormat};

/// An off-screen surface whose backing store lives on the Rust heap.
pub struct HeapSurface {
    width: u32,
    height: u32,
    format: SurfaceFormat,
    storage: Vec<u32>,
    presents: u64,
    last_dirty: Rect,
    lost: bool,
}

impl HeapSurface {
    /// Allocate a zeroed surface.
    #[must_use]
    pub fn new(width: u32, height: u32, format: SurfaceFormat) -> Self {
        let mut surface = Self {
            width,
            height,
            format,
            storage: Vec::new(),
            presents: 0,
            last_dirty: Rect::EMPTY,
            lost: false,
        };
        surface.resize_storage();
        surface
    }

    fn bytes(&self) -> usize {
        self.width as usize * self.height as usize * self.format.bytes_per_pixel()
    }

    fn resize_storage(&mut self) {
        let words = self.bytes().div_ceil(4);
        self.storage.clear();
        self.storage.resize(words, 0);
    }

    /// Number of posted frames (every `unlock_and_post`, including empty
    /// ones).
    #[must_use]
    pub const fn presents(&self) -> u64 {
        self.presents
    }

    /// Dirty rect reported by the most recent post.
    #[must_use]
    pub const fn last_dirty(&self) -> Rect {
        self.last_dirty
    }

    /// Count of posts so far, for delta measurements.
    pub fn take_presents(&mut self) -> u64 {
        core::mem::take(&mut self.presents)
    }

    /// RGBA8888 pixels, row-major, `width * height` entries.
    ///
    /// # Panics
    /// Panics if the surface is not RGBA8888.
    #[must_use]
    pub fn pixels_u32(&self) -> &[u32] {
        assert_eq!(
            self.format,
            SurfaceFormat::Rgba8888,
            "pixels_u32 requires RGBA8888"
        );
        &self.storage[..self.width as usize * self.height as usize]
    }

    /// RGB565 pixels, row-major.
    ///
    /// # Panics
    /// Panics if the surface is not RGB565.
    #[must_use]
    pub fn pixels_u16(&self) -> &[u16] {
        assert_eq!(
            self.format,
            SurfaceFormat::Rgb565,
            "pixels_u16 requires RGB565"
        );
        let count = self.width as usize * self.height as usize;
        // SAFETY: `storage` is a live `Vec<u32>` and always covers `count`
        // 16-bit pixels. The pointer is 4-byte aligned, so casting to `u16` is
        // valid, and the returned slice borrows `self`.
        unsafe { core::slice::from_raw_parts(self.storage.as_ptr().cast::<u16>(), count) }
    }

    /// RGB bytes for image output, converted from whichever format the
    /// surface uses.
    #[must_use]
    pub fn to_rgb(&self) -> Vec<u8> {
        let count = self.width as usize * self.height as usize;
        let mut out = Vec::with_capacity(count * 3);
        match self.format {
            SurfaceFormat::Rgba8888 => {
                for &px in self.pixels_u32() {
                    let c = gfx_core::Rgba8::from_u32(px);
                    out.extend_from_slice(&[c.r, c.g, c.b]);
                }
            }
            SurfaceFormat::Rgb565 => {
                for &px in self.pixels_u16() {
                    let c = gfx_tex::rgb565_to_rgba(px);
                    out.extend_from_slice(&[c.r, c.g, c.b]);
                }
            }
        }
        out
    }

    /// Mark the surface as destroyed; subsequent locks fail.
    pub fn lose(&mut self) {
        self.lost = true;
    }
}

impl Surface for HeapSurface {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn format(&self) -> SurfaceFormat {
        self.format
    }

    fn set_geometry(&mut self, width: u32, height: u32, format: SurfaceFormat) -> Result<()> {
        if width == 0 || height == 0 {
            return Err(GfxError::InvalidConfig("zero-sized surface"));
        }
        if width != self.width || height != self.height || format != self.format {
            self.width = width;
            self.height = height;
            self.format = format;
            self.resize_storage();
        }
        Ok(())
    }

    fn lock(&mut self) -> Result<SurfaceBuffer> {
        if self.lost {
            return Err(GfxError::SurfaceLost);
        }
        let stride = self.width as usize * self.format.bytes_per_pixel();
        Ok(SurfaceBuffer::new(
            self.storage.as_mut_ptr().cast::<u8>(),
            stride * self.height as usize,
            self.width,
            self.height,
            stride,
            self.format,
        ))
    }

    fn unlock_and_post(&mut self, dirty: Rect) -> Result<()> {
        if self.lost {
            return Err(GfxError::SurfaceLost);
        }
        self.presents += 1;
        self.last_dirty = dirty.clamp_to(Rect::new(0, 0, self.width as i32, self.height as i32));
        Ok(())
    }

    fn is_lost(&self) -> bool {
        self.lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_reports_geometry_and_posts() {
        let mut s = HeapSurface::new(16, 8, SurfaceFormat::Rgba8888);
        let buf = s.lock().unwrap();
        assert_eq!(buf.width, 16);
        assert_eq!(buf.height, 8);
        assert_eq!(buf.stride, 64);
        assert_eq!(buf.pixel_count(), 128);
        drop(buf);
        s.unlock_and_post(Rect::new(1, 2, 3, 4)).unwrap();
        assert_eq!(s.presents(), 1);
        assert_eq!(s.last_dirty(), Rect::new(1, 2, 3, 4));
    }

    #[test]
    fn geometry_change_reallocates_and_zeroes() {
        let mut s = HeapSurface::new(4, 4, SurfaceFormat::Rgba8888);
        s.set_geometry(8, 2, SurfaceFormat::Rgb565).unwrap();
        assert_eq!(s.size(), (8, 2));
        assert!(s.pixels_u16().iter().all(|&p| p == 0));
        assert_eq!(s.to_rgb().len(), 8 * 2 * 3);
    }

    #[test]
    fn lost_surface_rejects_lock() {
        let mut s = HeapSurface::new(2, 2, SurfaceFormat::Rgba8888);
        s.lose();
        assert!(s.lock().is_err());
    }
}
