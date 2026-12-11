//! Frame timing, EWMA, and the engine's telemetry surface.

use std::time::Instant;

use crate::config::Tier;

/// A monotonic frame clock.
#[derive(Debug)]
pub struct Clock {
    start: Instant,
    last: Instant,
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock {
    #[must_use]
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            last: now,
        }
    }

    /// Milliseconds since the clock was created.
    #[must_use]
    pub fn elapsed_ms(&self) -> f32 {
        self.start.elapsed().as_secs_f32() * 1000.0
    }

    /// Milliseconds since the previous tick.
    pub fn tick_ms(&mut self) -> f32 {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32() * 1000.0;
        self.last = now;
        dt
    }
}

/// Exponentially weighted moving average.
#[derive(Clone, Copy, Debug)]
pub struct Ewma {
    alpha: f32,
    value: f32,
    initialized: bool,
}

impl Ewma {
    #[must_use]
    pub fn new(alpha: f32) -> Self {
        Self {
            alpha: alpha.clamp(0.0, 1.0),
            value: 0.0,
            initialized: false,
        }
    }

    pub fn update(&mut self, sample: f32) {
        if self.initialized {
            self.value = self.alpha.mul_add(sample, (1.0 - self.alpha) * self.value);
        } else {
            self.value = sample;
            self.initialized = true;
        }
    }

    #[must_use]
    pub fn value(&self) -> f32 {
        self.value
    }

    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn reset(&mut self) {
        self.value = 0.0;
        self.initialized = false;
    }
}

/// Per-frame telemetry. This is the only observability surface the engine
/// exposes; it feeds the on-device HUD and the governor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    pub frame_index: u64,
    pub frame_ms: f32,
    pub update_ms: f32,
    pub bin_ms: f32,
    pub raster_ms: f32,
    pub present_ms: f32,
    pub tiles: u32,
    pub tris: u32,
    pub draws: u32,
    pub px_tested: u64,
    pub px_shaded: u64,
    pub tex_fetches: u64,
    pub bytes_written: u64,
    pub damage_px: u64,
    pub rss_bytes: usize,
    pub swap_in_delta: u64,
    pub swap_out_delta: u64,
    pub tier: Tier,
    pub presented: bool,
    /// Allocations performed in the frame path (must be 0 in steady state).
    pub frame_allocations: u64,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            frame_index: 0,
            frame_ms: 0.0,
            update_ms: 0.0,
            bin_ms: 0.0,
            raster_ms: 0.0,
            present_ms: 0.0,
            tiles: 0,
            tris: 0,
            draws: 0,
            px_tested: 0,
            px_shaded: 0,
            tex_fetches: 0,
            bytes_written: 0,
            damage_px: 0,
            rss_bytes: 0,
            swap_in_delta: 0,
            swap_out_delta: 0,
            tier: Tier::Q2,
            presented: false,
            frame_allocations: 0,
        }
    }
}

impl Stats {
    /// Overdraw ratio for this frame (`px_shaded / damage_px`), or 0 when idle.
    #[must_use]
    pub fn overdraw(&self) -> f32 {
        if self.damage_px == 0 {
            0.0
        } else {
            self.px_shaded as f32 / self.damage_px as f32
        }
    }

    /// Fill rate in shaded pixels per second.
    #[must_use]
    pub fn fill_rate(&self) -> f32 {
        if self.raster_ms <= 0.0 {
            0.0
        } else {
            self.px_shaded as f32 / (self.raster_ms / 1000.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewma_converges() {
        let mut e = Ewma::new(0.2);
        e.update(10.0);
        assert_eq!(e.value(), 10.0);
        for _ in 0..100 {
            e.update(20.0);
        }
        assert!((e.value() - 20.0).abs() < 0.001);
    }

    #[test]
    fn overdraw() {
        let s = Stats {
            px_shaded: 1000,
            damage_px: 500,
            ..Stats::default()
        };
        assert!((s.overdraw() - 2.0).abs() < 1e-6);
    }
}
