//! Straight-alpha RGBA8 color and the byte order used by the present buffer.

/// RGBA with straight (non-premultiplied) alpha.
///
/// The in-memory byte order is `R, G, B, A`, which matches
/// `WINDOW_FORMAT_RGBA_8888` on Android. [`Rgba8::to_u32`] therefore yields
/// `r | g << 8 | b << 16 | a << 24` on little-endian targets.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);
    pub const BLACK: Self = Self::new(0, 0, 0, 255);
    pub const WHITE: Self = Self::new(255, 255, 255, 255);
    pub const RED: Self = Self::new(255, 0, 0, 255);
    pub const GREEN: Self = Self::new(0, 255, 0, 255);
    pub const BLUE: Self = Self::new(0, 0, 255, 255);

    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Build from packed little-endian `r | g << 8 | b << 16 | a << 24`.
    #[must_use]
    pub const fn from_u32(v: u32) -> Self {
        Self {
            r: (v & 0xFF) as u8,
            g: ((v >> 8) & 0xFF) as u8,
            b: ((v >> 16) & 0xFF) as u8,
            a: ((v >> 24) & 0xFF) as u8,
        }
    }

    #[must_use]
    pub const fn to_u32(self) -> u32 {
        (self.r as u32) | ((self.g as u32) << 8) | ((self.b as u32) << 16) | ((self.a as u32) << 24)
    }

    /// Convert from normalized floats.
    #[must_use]
    pub fn from_f32(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self::new(
            (r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (a.clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    }

    #[must_use]
    pub fn to_f32(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }

    /// Multiply the color's alpha by `a / 255`.
    #[must_use]
    pub const fn mul_alpha(self, a: u8) -> Self {
        Self {
            a: ((self.a as u32 * a as u32 + 127) / 255) as u8,
            ..self
        }
    }

    /// Source-over composite of `self` onto `dst` (straight alpha).
    #[must_use]
    pub fn blend_over(self, dst: Self) -> Self {
        let sa = u32::from(self.a);
        if sa == 0 {
            return dst;
        }
        if sa == 255 {
            return self;
        }
        let ia = 255 - sa;
        let r = (u32::from(self.r) * sa + u32::from(dst.r) * ia + 127) / 255;
        let g = (u32::from(self.g) * sa + u32::from(dst.g) * ia + 127) / 255;
        let b = (u32::from(self.b) * sa + u32::from(dst.b) * ia + 127) / 255;
        let a = sa + (u32::from(dst.a) * ia + 127) / 255;
        Self::new(r as u8, g as u8, b as u8, a.min(255) as u8)
    }

    /// Linear interpolation in sRGB space (cheap, good enough for UI).
    #[must_use]
    pub fn lerp(self, o: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let f = |a: u8, b: u8| -> u8 {
            (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8
        };
        Self::new(
            f(self.r, o.r),
            f(self.g, o.g),
            f(self.b, o.b),
            f(self.a, o.a),
        )
    }

    /// Rec. 601 luma, used by the grayscale/AA paths.
    #[must_use]
    pub fn luma(self) -> u8 {
        ((u32::from(self.r) * 77 + u32::from(self.g) * 150 + u32::from(self.b) * 29) >> 8) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_round_trip() {
        let c = Rgba8::new(1, 2, 3, 4);
        assert_eq!(Rgba8::from_u32(c.to_u32()), c);
        assert_eq!(c.to_u32(), 0x0403_0201);
    }

    #[test]
    fn opaque_over() {
        let src = Rgba8::RED;
        assert_eq!(src.blend_over(Rgba8::BLUE), Rgba8::RED);
    }

    #[test]
    fn half_over() {
        let src = Rgba8::new(255, 255, 255, 128);
        let out = src.blend_over(Rgba8::BLACK);
        assert!(out.r > 120 && out.r < 135);
    }

    #[test]
    fn transparent_is_dst() {
        let dst = Rgba8::new(10, 20, 30, 255);
        assert_eq!(Rgba8::TRANSPARENT.blend_over(dst), dst);
    }
}
