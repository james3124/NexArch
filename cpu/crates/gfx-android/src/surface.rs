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

/// Buffer handed out by the outstanding `ANativeWindow_lock`, remembered so
/// `unlock_and_post` can snapshot it before posting (see
/// [`AndroidSurface::capture_rgba`]).
#[derive(Clone, Copy)]
struct LockedBuffer {
    bits: *mut u8,
    width: u32,
    height: u32,
    /// Row stride in pixels (may exceed `width`).
    stride: u32,
    format: SurfaceFormat,
}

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
    /// Descriptor of the buffer currently locked by `lock`, if any. Cleared
    /// by `unlock_and_post` (and by `release`) once the lock is balanced.
    locked_buffer: Option<LockedBuffer>,
    /// Set by `arm_capture_snapshot`; consumed by `capture_rgba`. While set,
    /// the next `unlock_and_post` copies the frame it is about to post.
    capture_armed: bool,
    /// Last posted frame copied at `unlock_and_post` time (RGBA8888,
    /// stride trimmed), taken by `capture_rgba`.
    snapshot: Option<(u32, u32, Vec<u8>)>,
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
            locked_buffer: None,
            capture_armed: false,
            snapshot: None,
        }
    }

    /// The raw window handle, for diagnostics. Do not retain it.
    #[must_use]
    pub const fn window(&self) -> *mut ANativeWindow {
        self.window
    }

    fn release(&mut self) {
        if !self.window.is_null() {
            // Force-unlock first (bridge-review S1): a panic/drop
            // mid-frame can reach release() with a lock outstanding;
            // releasing a locked ANativeWindow strands the compositor
            // buffer. Balance the lock before releasing the reference.
            if self.locked {
                // SAFETY: a successful `lock` is outstanding.
                unsafe { ANativeWindow_unlockAndPost(self.window) };
                self.locked = false;
                self.locked_buffer = None;
            }
            // SAFETY: we own exactly one reference and release it once.
            unsafe { ANativeWindow_release(self.window) };
            self.window = core::ptr::null_mut();
        }
        self.lost = true;
        self.locked = false;
        self.locked_buffer = None;
        self.capture_armed = false;
        self.snapshot = None;
    }
}

impl Drop for AndroidSurface {
    fn drop(&mut self) {
        self.release();
    }
}

impl AndroidSurface {
    /// Ask for the next posted frame to be copied for [`Self::capture_rgba`].
    ///
    /// The copy is made inside `unlock_and_post`, while that frame's buffer
    /// is still locked, so captures cost nothing on frames nobody asked for.
    pub fn arm_capture_snapshot(&mut self) {
        self.capture_armed = true;
    }

    /// Take the frame copied by the last armed `unlock_and_post` as
    /// RGBA8888 (top-down, stride trimmed), or `None` if no armed frame
    /// has posted yet. Taking disarms capture; a later capture must re-arm.
    ///
    /// This deliberately does *not* lock the window again. The previous
    /// implementation locked a fresh back buffer and "re-posted it
    /// unchanged", but `ANativeWindow_lock` hands out the next buffer to
    /// draw into — its contents are whatever that slot held one rotation
    /// ago (stale or undefined outside the requested bounds), not the last
    /// posted frame — and the extra post put that stale buffer back on
    /// screen until the next present. Copying at post time returns exactly
    /// the frame that was displayed, never touches `pending_dirty`, performs
    /// no extra lock/unlock pair, and cannot mark the surface lost.
    pub fn capture_rgba(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        self.capture_armed = false;
        self.snapshot.take()
    }

    /// Copy the currently locked buffer into `snapshot`. Caller must hold
    /// the lock; called from `unlock_and_post` just before posting.
    /// Invalid geometry (zero size, `stride < width`, overflowing byte
    /// count) leaves any previous snapshot untouched rather than reading
    /// out of bounds or panicking while the window is locked.
    fn snapshot_locked(&mut self) {
        let Some(locked) = self.locked_buffer else {
            return;
        };
        let (width, height, stride) = (locked.width, locked.height, locked.stride);
        if locked.bits.is_null() || width == 0 || height == 0 || stride < width {
            self.snapshot = None;
            return;
        }
        let Some(capacity) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            self.snapshot = None;
            return;
        };
        let stride = stride as usize;
        let bits = locked.bits;
        let mut out = Vec::with_capacity(capacity);
        match locked.format {
            SurfaceFormat::Rgba8888 => {
                for row in 0..height as usize {
                    let Some(offset) = row.checked_mul(stride).and_then(|px| px.checked_mul(4))
                    else {
                        return;
                    };
                    // SAFETY: locked buffer; `stride >= width` was checked
                    // and `row < height`, so this row is within the
                    // `stride * height` allocation.
                    let src = unsafe { bits.add(offset) };
                    let row_bytes =
                        unsafe { std::slice::from_raw_parts(src, width as usize * 4) };
                    out.extend_from_slice(row_bytes);
                }
            }
            SurfaceFormat::Rgb565 => {
                for row in 0..height as usize {
                    for x in 0..width as usize {
                        let Some(at) = row
                            .checked_mul(stride)
                            .and_then(|px| px.checked_add(x))
                            .and_then(|px| px.checked_mul(2))
                        else {
                            return;
                        };
                        // SAFETY: locked buffer, index within `stride * height`.
                        let value =
                            unsafe { std::ptr::read_unaligned(bits.add(at).cast::<u16>()) };
                        out.extend_from_slice(&expand_rgb565(value));
                    }
                }
            }
        }
        self.snapshot = Some((width, height, out));
    }
}

/// Expand one `WINDOW_FORMAT_RGB_565` pixel to RGBA8888. Bit layout matches
/// `gfx_shade::dither_565` (red `0xF800`, green `0x07E0`, blue `0x001F`);
/// 5/6-bit channels are widened by bit replication.
fn expand_rgb565(value: u16) -> [u8; 4] {
    let r = ((value >> 11) & 0x1F) as u8;
    let g = ((value >> 5) & 0x3F) as u8;
    let b = (value & 0x1F) as u8;
    [(r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2), 0xFF]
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
        if self.locked {
            return Err(GfxError::FrameInProgress);
        }
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(GfxError::Unsupported("surface geometry out of range"));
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
        // A snapshot from the old geometry no longer matches the window.
        self.snapshot = None;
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

        // Validate BEFORE marking the surface locked (bug-hunt #2):
        // previously locked/locked_buffer were set first and the
        // error paths below unlocked without clearing them, leaving
        // FrameInProgress forever. Validation failures while the
        // window is still configuring are transient — unlock and
        // let the next frame retry, without poisoning `lost`.
        let bpp = format.bytes_per_pixel();
        // Transient typing (bridge-review S7): these descriptors come
        // from a window that may still be configuring; the surface is
        // not lost, so report Transient instead of SurfaceLost.
        if buffer.width <= 0 || buffer.height <= 0 || buffer.stride < buffer.width {
            // SAFETY: the window is locked; balance before bailing.
            unsafe { ANativeWindow_unlockAndPost(self.window) };
            return Err(GfxError::Transient);
        }
        let Some(stride) = (buffer.stride as usize).checked_mul(bpp) else {
            unsafe { ANativeWindow_unlockAndPost(self.window) };
            return Err(GfxError::Transient);
        };
        let Some(len) = stride.checked_mul(buffer.height as usize) else {
            unsafe { ANativeWindow_unlockAndPost(self.window) };
            return Err(GfxError::Transient);
        };

        // The system may have widened the dirty region it needs repainted.
        self.pending_dirty = bounds;
        self.locked = true;
        self.locked_buffer = Some(LockedBuffer {
            bits: buffer.bits.cast::<u8>(),
            width: buffer.width,
            height: buffer.height,
            stride: buffer.stride,
            format,
        });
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

        // Snapshot while still locked if capture was armed before this
        // frame; `capture_rgba` must never re-lock for a readback.
        if self.capture_armed {
            self.snapshot_locked();
        }

        // SAFETY: a successful `lock` is outstanding on this window.
        let rc = unsafe { ANativeWindow_unlockAndPost(self.window) };
        self.locked = false;
        self.locked_buffer = None;
        if rc != 0 {
            self.lost = true;
            // The frame was not posted; do not serve it as displayed.
            self.capture_armed = false;
            self.snapshot = None;
            return Err(GfxError::SurfaceLost);
        }
        Ok(())
    }

    fn is_lost(&self) -> bool {
        self.lost || self.window.is_null()
    }
}
