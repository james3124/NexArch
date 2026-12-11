//! 16.8 fixed-point arithmetic used by triangle setup and edge evaluation.
//!
//! Screen coordinates are stored as `i32` with 8 fractional bits. This gives
//! 24 bits of integer range (±8.3M px) which comfortably covers the ±16k
//! guard band, and keeps edge functions exact in `i64`.

use core::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

use crate::{FIXED_FRAC_BITS, TILE_SIZE};

/// One pixel in 16.8 fixed point.
pub const ONE: i32 = 1 << FIXED_FRAC_BITS;

/// Convert an `f32` pixel coordinate to 16.8 fixed point.
#[must_use]
pub fn from_f32(v: f32) -> i32 {
    (v * ONE as f32) as i32
}

/// Convert 16.8 fixed point to `f32`.
#[must_use]
pub fn to_f32(v: i32) -> f32 {
    v as f32 / ONE as f32
}

/// Convert an integer pixel coordinate to 16.8 fixed point.
#[must_use]
pub const fn from_int(v: i32) -> i32 {
    v << FIXED_FRAC_BITS
}

/// Floor a 16.8 value to an integer pixel coordinate.
#[must_use]
pub const fn floor(v: i32) -> i32 {
    v >> FIXED_FRAC_BITS
}

/// Ceil a 16.8 value to an integer pixel coordinate.
#[must_use]
pub const fn ceil(v: i32) -> i32 {
    (v + ONE - 1) >> FIXED_FRAC_BITS
}

/// Pixel step for a 32-pixel tile, in 16.8.
pub const TILE_STEP: i32 = TILE_SIZE as i32 * ONE;

/// Multiply two 16.8 values, keeping 16.8.
#[must_use]
pub fn mul(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b)) >> FIXED_FRAC_BITS) as i32
}

/// Divide two 16.8 values, keeping 16.8.
#[must_use]
pub fn div(a: i32, b: i32) -> i32 {
    if b == 0 {
        return if a >= 0 { i32::MAX } else { i32::MIN };
    }
    ((i64::from(a) << FIXED_FRAC_BITS) / i64::from(b)) as i32
}

/// A 16.8 fixed-point scalar with operator overloads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fx(pub i32);

impl Fx {
    pub const ZERO: Self = Self(0);
    pub const ONE: Self = Self(ONE);

    #[must_use]
    pub const fn from_raw(raw: i32) -> Self {
        Self(raw)
    }

    #[must_use]
    pub fn from_f32(v: f32) -> Self {
        Self(from_f32(v))
    }

    #[must_use]
    pub const fn from_int(v: i32) -> Self {
        Self(from_int(v))
    }

    #[must_use]
    pub fn to_f32(self) -> f32 {
        to_f32(self.0)
    }

    #[must_use]
    pub const fn floor(self) -> i32 {
        floor(self.0)
    }

    #[must_use]
    pub const fn ceil(self) -> i32 {
        ceil(self.0)
    }
}

impl Add for Fx {
    type Output = Self;
    fn add(self, o: Self) -> Self {
        Self(self.0.wrapping_add(o.0))
    }
}
impl AddAssign for Fx {
    fn add_assign(&mut self, o: Self) {
        self.0 = self.0.wrapping_add(o.0);
    }
}
impl Sub for Fx {
    type Output = Self;
    fn sub(self, o: Self) -> Self {
        Self(self.0.wrapping_sub(o.0))
    }
}
impl SubAssign for Fx {
    fn sub_assign(&mut self, o: Self) {
        self.0 = self.0.wrapping_sub(o.0);
    }
}
impl Mul for Fx {
    type Output = Self;
    fn mul(self, o: Self) -> Self {
        Self(mul(self.0, o.0))
    }
}
impl Div for Fx {
    type Output = Self;
    fn div(self, o: Self) -> Self {
        Self(div(self.0, o.0))
    }
}
impl Neg for Fx {
    type Output = Self;
    fn neg(self) -> Self {
        Self(-self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for v in [-1000.0_f32, -1.5, 0.0, 0.5, 1.0, 123.25, 16_000.0] {
            let fx = Fx::from_f32(v);
            assert!((fx.to_f32() - v).abs() < 1.0 / 256.0);
        }
    }

    #[test]
    fn mul_and_div() {
        let a = Fx::from_f32(3.5);
        let b = Fx::from_f32(2.0);
        assert!((a * b).to_f32() == 7.0);
        assert!((a / b).to_f32() == 1.75);
    }

    #[test]
    fn floor_ceil() {
        let a = Fx::from_f32(3.25);
        assert_eq!(a.floor(), 3);
        assert_eq!(a.ceil(), 4);
        let b = Fx::from_f32(-3.25);
        assert_eq!(b.floor(), -4);
        assert_eq!(b.ceil(), -3);
    }
}
