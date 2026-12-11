//! Benchmark summary: percentile math, a text table, and a dependency-free
//! JSON encoder.

use gfx_core::Tier;

/// Aggregate measurements for one `bench` run.
#[derive(Clone, Debug, Default)]
pub struct BenchReport {
    pub scene: String,
    pub width: u32,
    pub height: u32,
    pub tier_start: String,
    pub tier_end: String,
    pub threads: usize,
    pub seconds: f32,
    pub warmup_frames: u64,
    pub frames: u64,
    pub presents: u64,
    pub static_scene: bool,
    pub p50_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
    pub mean_ms: f32,
    pub min_ms: f32,
    pub max_ms: f32,
    pub mean_update_ms: f32,
    pub mean_bin_ms: f32,
    pub mean_raster_ms: f32,
    pub mean_present_ms: f32,
    pub mean_tiles: f32,
    pub mean_tris: f32,
    pub mean_px_tested: f32,
    pub mean_px_shaded: f32,
    pub overdraw: f32,
    pub mean_tex_fetches: f32,
    pub mean_bytes_written: f32,
    pub rss_bytes: usize,
    pub swap_in: u64,
    pub swap_out: u64,
    pub tier_changes: u32,
}

impl BenchReport {
    /// `p` in `0.0..=1.0`. Returns `0.0` for an empty sample.
    #[must_use]
    pub fn percentile(sorted: &[f32], p: f32) -> f32 {
        if sorted.is_empty() {
            return 0.0;
        }
        let p = p.clamp(0.0, 1.0);
        let last = sorted.len() - 1;
        let idx = ((p * last as f32).round() as usize).min(last);
        sorted[idx]
    }

    /// Compute the percentile fields from raw frame times (consumes and sorts
    /// the slice).
    pub fn set_frame_times(&mut self, mut times: Vec<f32>) {
        times.sort_by(f32::total_cmp);
        self.p50_ms = Self::percentile(&times, 0.50);
        self.p95_ms = Self::percentile(&times, 0.95);
        self.p99_ms = Self::percentile(&times, 0.99);
        self.min_ms = times.first().copied().unwrap_or(0.0);
        self.max_ms = times.last().copied().unwrap_or(0.0);
        self.mean_ms = if times.is_empty() {
            0.0
        } else {
            times.iter().sum::<f32>() / times.len() as f32
        };
    }

    fn json_num(v: f32) -> String {
        if v.is_finite() {
            format!("{v:.4}")
        } else {
            "0.0".to_owned()
        }
    }

    /// Serialize to a single-line JSON object.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(768);
        s.push('{');
        let mut field = |name: &str, value: &str| {
            if s.len() > 1 {
                s.push(',');
            }
            s.push('"');
            s.push_str(name);
            s.push_str("\":");
            s.push_str(value);
        };
        field("scene", &format!("\"{}\"", self.scene));
        field("width", &self.width.to_string());
        field("height", &self.height.to_string());
        field("tier_start", &format!("\"{}\"", self.tier_start));
        field("tier_end", &format!("\"{}\"", self.tier_end));
        field("threads", &self.threads.to_string());
        field("seconds", &Self::json_num(self.seconds));
        field("warmup_frames", &self.warmup_frames.to_string());
        field("frames", &self.frames.to_string());
        field("presents", &self.presents.to_string());
        field(
            "static_scene",
            if self.static_scene { "true" } else { "false" },
        );
        field("p50_ms", &Self::json_num(self.p50_ms));
        field("p95_ms", &Self::json_num(self.p95_ms));
        field("p99_ms", &Self::json_num(self.p99_ms));
        field("mean_ms", &Self::json_num(self.mean_ms));
        field("min_ms", &Self::json_num(self.min_ms));
        field("max_ms", &Self::json_num(self.max_ms));
        field("mean_update_ms", &Self::json_num(self.mean_update_ms));
        field("mean_bin_ms", &Self::json_num(self.mean_bin_ms));
        field("mean_raster_ms", &Self::json_num(self.mean_raster_ms));
        field("mean_present_ms", &Self::json_num(self.mean_present_ms));
        field("mean_tiles", &Self::json_num(self.mean_tiles));
        field("mean_tris", &Self::json_num(self.mean_tris));
        field("mean_px_tested", &Self::json_num(self.mean_px_tested));
        field("mean_px_shaded", &Self::json_num(self.mean_px_shaded));
        field("overdraw", &Self::json_num(self.overdraw));
        field("mean_tex_fetches", &Self::json_num(self.mean_tex_fetches));
        field(
            "mean_bytes_written",
            &Self::json_num(self.mean_bytes_written),
        );
        field("rss_bytes", &self.rss_bytes.to_string());
        field("swap_in", &self.swap_in.to_string());
        field("swap_out", &self.swap_out.to_string());
        field("tier_changes", &self.tier_changes.to_string());
        s.push('}');
        s
    }

    /// Human-readable multi-line summary.
    #[must_use]
    pub fn to_text(&self) -> String {
        let idle = if self.static_scene {
            format!("  (idle presents: {})", self.presents)
        } else {
            String::new()
        };
        format!(
            "scene      {}  {}x{}  tier {} -> {}  threads {}{idle}\n\
             frames     {} measured, {} warmup, {:.1}s\n\
             frame ms   p50 {:.3}  p95 {:.3}  p99 {:.3}  mean {:.3}  min {:.3}  max {:.3}\n\
             stages ms  update {:.3}  bin {:.3}  raster {:.3}  present {:.3}\n\
             work       tris {:.0}  tiles {:.0}  px_tested {:.0}  px_shaded {:.0}  overdraw {:.2}  tex {:.0}\n\
             memory     rss {:.1} MiB  swap pages +{}/-{}  tier changes {}\n",
            self.scene,
            self.width,
            self.height,
            self.tier_start,
            self.tier_end,
            self.threads,
            self.frames,
            self.warmup_frames,
            self.seconds,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.mean_ms,
            self.min_ms,
            self.max_ms,
            self.mean_update_ms,
            self.mean_bin_ms,
            self.mean_raster_ms,
            self.mean_present_ms,
            self.mean_tris,
            self.mean_tiles,
            self.mean_px_tested,
            self.mean_px_shaded,
            self.overdraw,
            self.mean_tex_fetches,
            self.rss_bytes as f64 / (1024.0 * 1024.0),
            self.swap_in,
            self.swap_out,
            self.tier_changes,
        )
    }
}

/// Tier name for reports.
#[must_use]
pub const fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Q0 => "Q0",
        Tier::Q1 => "Q1",
        Tier::Q2 => "Q2",
        Tier::Q3 => "Q3",
        Tier::Q4 => "Q4",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_nearest_rank() {
        let v: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        assert_eq!(BenchReport::percentile(&v, 0.50), 51.0);
        assert_eq!(BenchReport::percentile(&v, 0.95), 95.0);
        assert_eq!(BenchReport::percentile(&v, 1.0), 100.0);
        assert_eq!(BenchReport::percentile(&[], 0.5), 0.0);
    }

    #[test]
    fn json_contains_every_gate_metric() {
        let mut r = BenchReport {
            scene: "3d_corridor".into(),
            width: 1280,
            height: 720,
            tier_start: "Q2".into(),
            tier_end: "Q2".into(),
            threads: 4,
            seconds: 10.0,
            warmup_frames: 30,
            frames: 600,
            presents: 600,
            static_scene: false,
            ..BenchReport::default()
        };
        r.set_frame_times(vec![1.0, 2.0, 3.0, 4.0, 5.0]);
        let json = r.to_json();
        for key in [
            "\"scene\":\"3d_corridor\"",
            "\"p95_ms\":",
            "\"overdraw\":",
            "\"rss_bytes\":",
            "\"tier_changes\":",
            "\"static_scene\":false",
        ] {
            assert!(json.contains(key), "missing {key} in {json}");
        }
        assert_eq!(json.matches('{').count(), 1);
        assert_eq!(json.matches('}').count(), 1);
    }

    #[test]
    fn text_report_mentions_gates() {
        let r = BenchReport {
            scene: "menu_static".into(),
            static_scene: true,
            presents: 0,
            ..BenchReport::default()
        };
        let text = r.to_text();
        assert!(text.contains("menu_static"));
        assert!(text.contains("idle presents: 0"));
        assert!(text.contains("p95"));
    }
}
