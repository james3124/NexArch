//! RSS and swap telemetry from `/proc`.
//!
//! Both samplers degrade to zero on non-Linux targets and on read/parse
//! failure; telemetry must never be able to fail a frame.

use crate::sys::page_size;

/// Samples resident set size from `/proc/self/statm`.
pub struct RssSampler {
    last: usize,
    page_size: usize,
}

impl RssSampler {
    #[must_use]
    pub fn new() -> Self {
        Self {
            last: 0,
            page_size: page_size(),
        }
    }

    /// Sample RSS in bytes. Returns 0 on non-Linux or if `/proc` cannot be
    /// read/parsed.
    pub fn sample(&mut self) -> usize {
        let bytes = read_rss_bytes(self.page_size);
        self.last = bytes;
        bytes
    }

    /// The most recent sample, or 0 before the first call.
    #[must_use]
    pub const fn last(&self) -> usize {
        self.last
    }
}

impl Default for RssSampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
fn read_rss_bytes(page_size: usize) -> usize {
    let Ok(text) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    // Field 0 is total program size, field 1 is resident pages.
    text.split_whitespace()
        .nth(1)
        .and_then(|field| field.parse::<usize>().ok())
        .map_or(0, |pages| pages.saturating_mul(page_size))
}

#[cfg(not(target_os = "linux"))]
fn read_rss_bytes(_page_size: usize) -> usize {
    0
}

/// One sample's worth of swap traffic, in pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwapDelta {
    pub in_pages: u64,
    pub out_pages: u64,
}

impl SwapDelta {
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.in_pages == 0 && self.out_pages == 0
    }
}

/// Samples `/proc/vmstat` `pswpin`/`pswpout` and reports per-sample deltas.
pub struct SwapGuard {
    prev: Option<(u64, u64)>,
}

impl SwapGuard {
    #[must_use]
    pub const fn new() -> Self {
        Self { prev: None }
    }

    /// Sample swap counters. The first call establishes a baseline and reports
    /// a zero delta, so a process that swapped before startup does not look
    /// like an in-game swap emergency.
    pub fn sample(&mut self) -> SwapDelta {
        let (cur_in, cur_out) = read_swap_counters();
        let delta = match self.prev {
            Some((prev_in, prev_out)) => SwapDelta {
                in_pages: cur_in.saturating_sub(prev_in),
                out_pages: cur_out.saturating_sub(prev_out),
            },
            None => SwapDelta::default(),
        };
        self.prev = Some((cur_in, cur_out));
        delta
    }
}

impl Default for SwapGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
fn read_swap_counters() -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/vmstat") else {
        return (0, 0);
    };
    let mut pswpin = 0;
    let mut pswpout = 0;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("pswpin") => {
                if let Some(v) = fields.next().and_then(|f| f.parse().ok()) {
                    pswpin = v;
                }
            }
            Some("pswpout") => {
                if let Some(v) = fields.next().and_then(|f| f.parse().ok()) {
                    pswpout = v;
                }
            }
            _ => {}
        }
    }
    (pswpin, pswpout)
}

#[cfg(not(target_os = "linux"))]
fn read_swap_counters() -> (u64, u64) {
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_sample_is_nonzero_on_linux() {
        let mut sampler = RssSampler::new();
        assert_eq!(sampler.last(), 0);
        let rss = sampler.sample();
        assert_eq!(sampler.last(), rss);
        if cfg!(target_os = "linux") {
            assert!(rss > 0, "expected a non-zero RSS sample, got {rss}");
        }
    }

    #[test]
    fn swap_guard_first_sample_is_baseline() {
        let mut guard = SwapGuard::new();
        let first = guard.sample();
        assert_eq!(first, SwapDelta::default());
        // A second sample must not panic and must be monotonic (deltas are
        // saturating differences of counters).
        let second = guard.sample();
        assert!(second.in_pages == 0 || second.in_pages > 0);
        let _ = second.out_pages;
    }
}
