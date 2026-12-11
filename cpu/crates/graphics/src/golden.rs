//! Golden-image regression hooks (WP3.5).
//!
//! The harness is intentionally surface-agnostic: callers render through a
//! [`crate::GraphicsDevice`], read the framebuffer back (the tests use
//! `framebuffer::read_rgba` over a heap surface; the `gfx-tools` binaries
//! use their PPM writer), and compare with the helpers here.
//!
//! Two levels of check are provided:
//!
//! * [`GoldenImage::check_hash`] — a stored 64-bit FNV-1a hash of the packed
//!   `u32` framebuffer, for deterministic single-frame regressions;
//! * [`compare_pixels`] / [`assert_pixels_close`] — per-pixel diffs against
//!   a reference buffer, including a tolerated per-channel delta for
//!   anti-aliased edges.

use gfx_core::{Rgba8, Surface};
use nexarch_common::{NexError, Result};

use crate::{GraphicsDevice, framebuffer};

/// FNV-1a (64-bit) hash of packed RGBA8888 pixels, row-major.
#[must_use]
pub fn hash_pixels(pixels: &[u32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &pixel in pixels {
        for byte in pixel.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    // Include the extent so differently-sized sharp images cannot collide
    // by construction.
    hash ^= pixels.len() as u64;
    hash.wrapping_mul(0x0100_0000_01b3)
}

/// Per-pixel difference between two packed RGBA8888 buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameDiff {
    /// Pixels with at least one differing channel (plus any length excess).
    pub differing: usize,
    /// Largest absolute per-channel delta.
    pub max_channel_delta: u8,
    /// Index of the first differing pixel.
    pub first: Option<usize>,
}

impl FrameDiff {
    /// True when the buffers are identical.
    #[must_use]
    pub const fn is_identical(self) -> bool {
        self.differing == 0 && self.max_channel_delta == 0
    }
}

/// Compare two pixel buffers pixel-by-pixel.
#[must_use]
pub fn compare_pixels(actual: &[u32], expected: &[u32]) -> FrameDiff {
    let mut diff = FrameDiff::default();
    let common = actual.len().min(expected.len());
    for i in 0..common {
        let a = Rgba8::from_u32(actual[i]);
        let b = Rgba8::from_u32(expected[i]);
        let mut delta = 0u8;
        for channel in [
            a.r.abs_diff(b.r),
            a.g.abs_diff(b.g),
            a.b.abs_diff(b.b),
            a.a.abs_diff(b.a),
        ] {
            delta = delta.max(channel);
        }
        if delta != 0 {
            diff.differing += 1;
            diff.max_channel_delta = diff.max_channel_delta.max(delta);
            if diff.first.is_none() {
                diff.first = Some(i);
            }
        }
    }
    if actual.len() != expected.len() {
        diff.differing += actual.len().abs_diff(expected.len());
        if diff.first.is_none() {
            diff.first = Some(common);
        }
        diff.max_channel_delta = diff.max_channel_delta.max(255);
    }
    diff
}

/// Assert two buffers match within a per-channel tolerance (0 = exact).
pub fn assert_pixels_close(actual: &[u32], expected: &[u32], tolerance: u8) -> Result<()> {
    let diff = compare_pixels(actual, expected);
    if diff.max_channel_delta <= tolerance && diff.differing == 0 {
        return Ok(());
    }
    if diff.max_channel_delta <= tolerance && actual.len() == expected.len() {
        return Ok(());
    }
    Err(NexError::Graphics(format!(
        "golden mismatch: {} pixels differ, max channel delta {} (tolerance {}), first at {:?}, sizes {} vs {}",
        diff.differing,
        diff.max_channel_delta,
        tolerance,
        diff.first,
        actual.len(),
        expected.len()
    )))
}

/// Convert packed RGBA8888 pixels to RGB bytes (PPM interop).
#[must_use]
pub fn pixels_to_rgb(pixels: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() * 3);
    for &pixel in pixels {
        let c = Rgba8::from_u32(pixel);
        out.extend_from_slice(&[c.r, c.g, c.b]);
    }
    out
}

/// A captured golden reference: name, extent and framebuffer hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoldenImage {
    /// Case name (e.g. `"d3d11_minimal"`).
    pub name: String,
    /// Framebuffer width in pixels.
    pub width: u32,
    /// Framebuffer height in pixels.
    pub height: u32,
    /// [`hash_pixels`] of the reference frame.
    pub hash: u64,
}

impl GoldenImage {
    /// Capture the device's current surface contents (locks the surface
    /// for the read; the frame itself is not re-presented).
    pub fn capture<S: Surface>(name: &str, device: &mut GraphicsDevice<S>) -> Result<Self> {
        let (width, height) = device.engine().surface().size();
        let pixels = framebuffer::read_rgba(device.engine_mut().surface_mut())?;
        Ok(Self {
            name: name.to_owned(),
            width,
            height,
            hash: hash_pixels(&pixels),
        })
    }

    /// Capture from an already-read pixel buffer.
    #[must_use]
    pub fn from_pixels(name: &str, width: u32, height: u32, pixels: &[u32]) -> Self {
        Self {
            name: name.to_owned(),
            width,
            height,
            hash: hash_pixels(pixels),
        }
    }

    /// Check a freshly rendered buffer against this reference (exact hash).
    pub fn check_hash(&self, pixels: &[u32]) -> Result<()> {
        let expected_len = (self.width as usize)
            .checked_mul(self.height as usize)
            .ok_or(NexError::InvalidConfig("golden dimensions overflow"))?;
        if pixels.len() != expected_len {
            return Err(NexError::Graphics(format!(
                "golden {}: expected {}x{} ({} pixels), got {} pixels",
                self.name,
                self.width,
                self.height,
                expected_len,
                pixels.len()
            )));
        }
        let actual = hash_pixels(pixels);
        if actual != self.hash {
            return Err(NexError::Graphics(format!(
                "golden {}: hash mismatch (expected {:#018x}, got {:#018x})",
                self.name, self.hash, actual
            )));
        }
        Ok(())
    }

    /// Check with a reference buffer and a tolerated channel delta.
    pub fn check_pixels(&self, actual: &[u32], expected: &[u32], tolerance: u8) -> Result<()> {
        let _ = self.check_hash(expected)?;
        assert_pixels_close(actual, expected, tolerance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::{Config, SurfaceFormat, ThreadPolicy, Tier};
    use gfx_tools::HeapSurface;

    use crate::{D3DCommand, GraphicsApi, Rect};

    fn device(w: u32, h: u32) -> GraphicsDevice<HeapSurface> {
        let surface = HeapSurface::new(w, h, SurfaceFormat::Rgba8888);
        let mut config = Config::headless(w, h);
        config.tier = Tier::Q3;
        config.threads = ThreadPolicy::Single;
        GraphicsDevice::new(surface, config, GraphicsApi::D3D11).unwrap()
    }

    #[test]
    fn hashes_are_deterministic_and_size_sensitive() {
        let a = vec![0xFF00_0000u32; 4];
        let b = vec![0xFF00_0000u32; 8];
        assert_eq!(hash_pixels(&a), hash_pixels(&a));
        assert_ne!(hash_pixels(&a), hash_pixels(&b));
    }

    #[test]
    fn diff_reports_first_and_max_delta() {
        let expected = vec![Rgba8::BLACK.to_u32(), Rgba8::WHITE.to_u32()];
        let mut actual = expected.clone();
        actual[1] = Rgba8::new(250, 255, 255, 255).to_u32();
        let diff = compare_pixels(&actual, &expected);
        assert_eq!(diff.differing, 1);
        assert_eq!(diff.max_channel_delta, 5);
        assert_eq!(diff.first, Some(1));
        assert!(assert_pixels_close(&actual, &expected, 8).is_ok());
        assert!(assert_pixels_close(&actual, &expected, 4).is_err());
    }

    #[test]
    fn golden_capture_round_trips_a_rendered_frame() {
        let mut dev = device(16, 16);
        let render = |dev: &mut GraphicsDevice<HeapSurface>| {
            dev.execute(D3DCommand::Clear {
                color: Rgba8::BLACK,
            })
            .unwrap();
            dev.execute(D3DCommand::DrawRect {
                rect: Rect::new(2, 2, 6, 6),
                color: Rgba8::RED,
            })
            .unwrap();
            dev.present().unwrap();
        };
        render(&mut dev);
        let golden = GoldenImage::capture("rect", &mut dev).unwrap();
        let pixels = framebuffer::read_rgba(dev.engine_mut().surface_mut()).unwrap();
        assert!(golden.check_hash(&pixels).is_ok());
        assert!(golden.check_pixels(&pixels, &pixels, 0).is_ok());

        // Re-render identically: still matches. Flip a pixel: hash fails.
        render(&mut dev);
        let pixels2 = framebuffer::read_rgba(dev.engine_mut().surface_mut()).unwrap();
        assert!(golden.check_hash(&pixels2).is_ok());
        let mut flipped = pixels2.clone();
        flipped[0] ^= 1;
        assert!(golden.check_hash(&flipped).is_err());
        assert_eq!(pixels_to_rgb(&pixels).len(), 16 * 16 * 3);
    }
}
