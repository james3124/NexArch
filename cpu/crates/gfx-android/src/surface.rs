//! [`Surface`] implementation over a raw `ANativeWindow` pointer.
//!
//! The window is acquired with `ANativeWindow_fromSurface` in `nativeCreate`
//! and released exactly once, either when the render thread drops the
//! [`Device`](gfx_engine::Device) (normal shutdown) or when device creation
//! fails. After `nativeDestroy` returns, the pointer is never touched again.

use gfx_core::{GfxError, Rect, Result, Surface, SurfaceBuffer, SurfaceFormat};

use crate::ffi::{
    ANativeWindow, ANativeWindow_Buffer, ANativeWindow_lock, ANativeWindow_release,
    ANativeWindow_setBuffersGeometry, ANativeWindow_unlockAndPost, ARect, WINDOW_FORMAT_RGB_565,
    WINDOW_FORMAT_RGBA_8888,
};

/// A `Surface` backed by the app's `SurfaceView` window.
pub struct AndroidSurface {
    window: *mut ANativeWindow,
    width: u32,
    height: u32,
    format: SurfaceFormat,
    lost: bool,
    locked: bool,
    /// Intent handed to the next `ANativeWindow_lock` as `inOutDirtyBounds`:
    /// the region the following frame will repaint. The window system may
    /// expand it and reports back what still needs redrawing.
    pending_dirty: ARect,
}

// SAFETY: the pointer is an opaque, thread-safe NDK window handle. All access
// is serialized on the render thread; the UI thread only signals it.
unsafe impl Send for AndroidSurface {}

impl AndroidSurface {
    /// Take ownership of `window` (a reference obtained from
    /// `ANativeWindow_fromSurface`). The window is released on drop.
    #[must_use]
    pub fn new(window: *mut ANativeWindow, width: u32, height: u32) -> Self {
        Self {
            window,
            width,
            height,
            format: SurfaceFormat::Rgba8888,
            lost: window.is_null(),
            locked: false,
            pending_dirty: ARect::full(width, height),
        }
    }

    /// The raw window handle, for diagnostics. Do not retain it.
    #[must_use]
    pub const fn window(&self) -> *mut ANativeWindow {
        self.window
    }

    fn release(&mut self) {
        if !self.window.is_null() {
            // SAFETY: we own exactly one reference and release it once.
            unsafe { ANativeWindow_release(self.window) };
            self.window = core::ptr::null_mut();
        }
        self.lost = true;
        self.locked = false;
    }
}

impl Drop for AndroidSurface {
    fn drop(&mut self) {
        self.release();
    }
}

impl AndroidSurface {
    /// Copy the last posted frame's pixels out as RGBA8888
    /// (top-down, stride trimmed). Locks and re-posts the window
    /// unchanged; returns None when lost, already locked, or the
    /// buffer format is unsupported.
    pub fn capture_rgba(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        if self.window.is_null() || self.lost || self.locked {
            return None;
        }
        let mut buffer = ANativeWindow_Buffer::zeroed();
        let mut bounds = ARect::full(self.width, self.height);
        // SAFETY: `buffer` and `bounds` are valid out-parameters.
        let rc = unsafe { ANativeWindow_lock(self.window, &mut buffer, &mut bounds) };
        if rc != 0 || buffer.bits.is_null() {
            if rc == 0 {
                // SAFETY: lock succeeded; balance it before bailing.
                unsafe { ANativeWindow_unlockAndPost(self.window) };
            }
            self.lost = true;
            return None;
        }
        let width = buffer.width.max(0) as u32;
        let height = buffer.height.max(0) as u32;
        let stride = buffer.stride.max(0) as usize;
        let bits = buffer.bits.cast::<u8>();
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        match buffer.format {
            WINDOW_FORMAT_RGBA_8888 => {
                for row in 0..height as usize {
                    // SAFETY: locked buffer, row within stride*height.
                    let src = unsafe { bits.add(row * stride * 4) };
                    let row_bytes =
                        unsafe { std::slice::from_raw_parts(src, (width * 4) as usize) };
                    out.extend_from_slice(row_bytes);
                }
            }
            WINDOW_FORMAT_RGB_565 => {
                for row in 0..height as usize {
                    for x in 0..width as usize {
                        let at = row * stride * 2 + x * 2;
                        // SAFETY: locked buffer, index within bounds.
                        let value =
                            unsafe { std::ptr::read_unaligned(bits.add(at).cast::<u16>()) };
                        let r = ((value >> 11) & 0x1F) as u8;
                        let g = ((value >> 5) & 0x3F) as u8;
                        let b = (value & 0x1F) as u8;
                        out.push((r << 3) | (r >> 2));
                        out.push((g << 2) | (g >> 4));
                        out.push((b << 3) | (b >> 2));
                        out.push(0xFF);
                    }
                }
            }
            _ => {
                // SAFETY: lock outstanding; balance before bailing.
                unsafe { ANativeWindow_unlockAndPost(self.window) };
                return None;
            }
        }
        // SAFETY: lock outstanding; re-post the unchanged buffer.
        unsafe { ANativeWindow_unlockAndPost(self.window) };
        Some((width, height, out))
    }
}

impl Surface for AndroidSurface {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn format(&self) -> SurfaceFormat {
        self.format
    }

    fn set_geometry(&mut self, width: u32, height: u32, format: SurfaceFormat) -> Result<()> {
        if self.window.is_null() || self.lost {
            return Err(GfxError::SurfaceLost);
        }
        let native_format = match format {
            SurfaceFormat::Rgba8888 => WINDOW_FORMAT_RGBA_8888,
            SurfaceFormat::Rgb565 => WINDOW_FORMAT_RGB_565,
        };
        // SAFETY: the window is live and owned by this surface.
        let rc = unsafe {
            ANativeWindow_setBuffersGeometry(
                self.window,
                width as i32,
                height as i32,
                native_format,
            )
        };
        if rc != 0 {
            return Err(GfxError::Unsupported(
                "ANativeWindow_setBuffersGeometry rejected the geometry",
            ));
        }
        self.width = width;
        self.height = height;
        self.format = format;
        self.pending_dirty = ARect::full(width, height);
        Ok(())
    }

    fn lock(&mut self) -> Result<SurfaceBuffer> {
        if self.window.is_null() || self.lost {
            return Err(GfxError::SurfaceLost);
        }
        if self.locked {
            return Err(GfxError::FrameInProgress);
        }

        let mut buffer = ANativeWindow_Buffer::zeroed();
        let mut bounds = self.pending_dirty;
        // SAFETY: `buffer` and `bounds` are valid out-parameters for the call.
        let rc = unsafe { ANativeWindow_lock(self.window, &mut buffer, &mut bounds) };
        if rc != 0 {
            self.lost = true;
            return Err(GfxError::SurfaceLost);
        }
        if buffer.bits.is_null() {
            // SAFETY: the window is locked; balance it before bailing out.
            unsafe { ANativeWindow_unlockAndPost(self.window) };
            self.lost = true;
            return Err(GfxError::SurfaceLost);
        }

        let format = match buffer.format {
            WINDOW_FORMAT_RGBA_8888 => SurfaceFormat::Rgba8888,
            WINDOW_FORMAT_RGB_565 => SurfaceFormat::Rgb565,
            _ => {
                // SAFETY: see above; the lock must be balanced.
                unsafe { ANativeWindow_unlockAndPost(self.window) };
                return Err(GfxError::Unsupported(
                    "ANativeWindow returned an unsupported pixel format",
                ));
            }
        };

        // The system may have widened the dirty region it needs repainted.
        self.pending_dirty = bounds;
        self.locked = true;

        let bpp = format.bytes_per_pixel();
        let stride = buffer.stride as usize * bpp;
        let len = stride * buffer.height as usize;
        Ok(SurfaceBuffer::new(
            buffer.bits.cast::<u8>(),
            len,
            buffer.width,
            buffer.height,
            stride,
            format,
        ))
    }

    fn unlock_and_post(&mut self, dirty: Rect) -> Result<()> {
        if self.window.is_null() || self.lost {
            return Err(GfxError::SurfaceLost);
        }
        if !self.locked {
            return Ok(());
        }

        // Record what this frame repainted. The legacy ANativeWindow path
        // queues whole buffers; the rect is the intent hint for the next lock.
        self.pending_dirty = if dirty.is_empty() {
            ARect::default()
        } else {
            let x0 = dirty.x.max(0);
            let y0 = dirty.y.max(0);
            let x1 = (dirty.x + dirty.w).min(self.width as i32);
            let y1 = (dirty.y + dirty.h).min(self.height as i32);
            ARect {
                left: x0,
                top: y0,
                right: x1.max(x0),
                bottom: y1.max(y0),
            }
        };

        // SAFETY: a successful `lock` is outstanding on this window.
        let rc = unsafe { ANativeWindow_unlockAndPost(self.window) };
        self.locked = false;
        if rc != 0 {
            self.lost = true;
            return Err(GfxError::SurfaceLost);
        }
        Ok(())
    }

    fn is_lost(&self) -> bool {
        self.lost || self.window.is_null()
    }
}
