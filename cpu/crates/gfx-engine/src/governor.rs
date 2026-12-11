//! The resource governor. It is the only component that reads thermal, RSS,
//! and swap signals, and the only component that moves the quality tier.

use gfx_core::{Config, Ewma, Stats, Tier};
use gfx_mem::{RssSampler, SwapDelta, SwapGuard};

/// Coarse thermal state supplied by the platform (Android `AThermal`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThermalStatus {
    #[default]
    Nominal,
    Light,
    Moderate,
    Severe,
    Critical,
}

/// Asymmetric control law from ARCHITECTURE §13: fast down, slow up.
pub struct Governor {
    pub tier: Tier,
    pub rss_bytes: usize,
    ewma: Ewma,
    down_ms: f32,
    up_ms: f32,
    rss: RssSampler,
    swap: SwapGuard,
    last_swap: SwapDelta,
    frames: u64,
    swap_timer_ms: f32,
    battery_saver: bool,
}

impl Governor {
    #[must_use]
    pub fn new(tier: Tier) -> Self {
        Self {
            tier,
            rss_bytes: 0,
            ewma: Ewma::new(0.1),
            down_ms: 0.0,
            up_ms: 0.0,
            rss: RssSampler::new(),
            swap: SwapGuard::new(),
            last_swap: SwapDelta {
                in_pages: 0,
                out_pages: 0,
            },
            frames: 0,
            swap_timer_ms: 0.0,
            battery_saver: false,
        }
    }

    pub fn set_battery_saver(&mut self, on: bool) {
        self.battery_saver = on;
    }

    /// Update the governor and write telemetry into `stats`. Returns the new
    /// tier when it changed.
    pub fn update(
        &mut self,
        stats: &mut Stats,
        config: &Config,
        thermal: ThermalStatus,
        frame_ms: f32,
    ) -> Option<Tier> {
        let budget = config.budget.cpu_ms.max(1.0);
        let err = frame_ms / budget;
        self.ewma.update(err);
        let e = self.ewma.value();
        self.frames = self.frames.wrapping_add(1);

        let mut target = self.tier;

        // Fast down after 500 ms over budget, slow up after 3 s under budget.
        if e > 1.05 {
            self.down_ms += frame_ms;
            self.up_ms = 0.0;
        } else {
            self.down_ms = (self.down_ms - frame_ms * 0.5).max(0.0);
        }
        if e < 0.60 {
            self.up_ms += frame_ms;
        } else {
            self.up_ms = (self.up_ms - frame_ms * 0.5).max(0.0);
        }
        if self.down_ms >= 500.0 {
            target = target.down();
            self.down_ms = 0.0;
            self.up_ms = 0.0;
        } else if self.up_ms >= 3000.0 {
            target = target.up();
            self.up_ms = 0.0;
            self.down_ms = 0.0;
        }

        // Thermal and battery clamps.
        match thermal {
            ThermalStatus::Moderate => target = target.min(Tier::Q2),
            ThermalStatus::Severe | ThermalStatus::Critical => target = Tier::Q0,
            ThermalStatus::Nominal | ThermalStatus::Light => {}
        }
        if self.battery_saver {
            target = target.min(Tier::Q1);
        }

        // Swap guard: any swap-in during gameplay is an emergency.
        self.swap_timer_ms += frame_ms;
        if self.swap_timer_ms >= 500.0 {
            self.swap_timer_ms = 0.0;
            self.last_swap = self.swap.sample();
            if self.last_swap.in_pages > 0 {
                target = Tier::Q0;
                self.down_ms = 0.0;
                self.up_ms = 0.0;
            }
        }
        stats.swap_in_delta = self.last_swap.in_pages;
        stats.swap_out_delta = self.last_swap.out_pages;

        // RSS sampled every 10 frames.
        if self.frames % 10 == 0 {
            self.rss_bytes = self.rss.sample();
        }
        stats.rss_bytes = self.rss_bytes;
        if self.rss_bytes > config.budget.rss_hard {
            target = target.down();
        }
        if self.rss_bytes > config.budget.rss_cap {
            target = Tier::Q0;
        }

        stats.tier = target;
        if target != self.tier {
            self.tier = target;
            Some(target)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Budget;

    fn config() -> Config {
        Config {
            budget: Budget::unlimited(),
            ..Config::default()
        }
    }

    #[test]
    fn slow_frames_degrade() {
        let mut g = Governor::new(Tier::Q3);
        let mut stats = Stats::default();
        let cfg = Config {
            budget: Budget {
                cpu_ms: 10.0,
                ..Budget::unlimited()
            },
            ..config()
        };
        let mut changed = None;
        for _ in 0..40 {
            changed = g.update(&mut stats, &cfg, ThermalStatus::Nominal, 20.0);
            if changed.is_some() {
                break;
            }
        }
        assert_eq!(changed, Some(Tier::Q2));
    }

    #[test]
    fn thermal_caps() {
        let mut g = Governor::new(Tier::Q4);
        let mut stats = Stats::default();
        let cfg = config();
        let changed = g.update(&mut stats, &cfg, ThermalStatus::Severe, 1.0);
        assert_eq!(changed, Some(Tier::Q0));
    }
}
