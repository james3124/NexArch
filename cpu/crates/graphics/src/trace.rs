//! Graphics frame trace and separated performance costs (WP3.5).
//!
//! Every command submitted through [`crate::GraphicsDevice::execute`] and
//! every state/resource/barrier event produced by the stateful D3D
//! translators is appended, in submission order, to a [`FrameTrace`].
//! [`crate::GraphicsDevice::present`] finalises the trace with a batch
//! summary and a present event, stores it as
//! [`crate::GraphicsDevice::last_frame_trace`], and records a [`PerfCosts`]
//! sample in the device's [`PerfAggregator`].
//!
//! Costs are deliberately split by stage so a regression in guest-command
//! translation is not hidden inside raster time:
//!
//! * `translation_ms` — token decoding + batch planning + mesh building
//!   (inside `present`, before the engine frame starts; bounded below by 0
//!   after subtracting in-pass upload application),
//! * `upload_ms` — texture insertion/replacement into engine residency,
//! * `transform_ms` / `bin_ms` / `raster_ms` / `present_ms` — reported by
//!   the underlying `gfx-engine` frame,
//! * `total_ms` — the engine frame time.

use gfx_core::Stats;

/// Category of a [`TraceEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TraceEventKind {
    /// A draw call (indexed, non-indexed, transformed, rect).
    Draw,
    /// A clear.
    Clear,
    /// A state change (render state, viewport, topology, ...).
    StateChange,
    /// A resource operation (create / update / release / touch).
    Resource,
    /// A shader or material binding.
    Shader,
    /// A D3D12 resource barrier.
    Barrier,
    /// The batch plan produced by `present` (WP3.5 batching summary).
    Batch,
    /// Frame presentation.
    Present,
}

/// One ordered event in a [`FrameTrace`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceEvent {
    /// Monotonic sequence number inside the frame (assigned by the trace).
    pub seq: u64,
    /// Frame index this event belongs to.
    pub frame: u64,
    /// Event category.
    pub kind: TraceEventKind,
    /// Human-readable detail (material, counts, handle, state name, ...).
    pub detail: String,
}

impl TraceEvent {
    /// Build an event; `seq`/`frame` are (re)assigned when the event is
    /// recorded into a trace.
    #[must_use]
    pub fn new(kind: TraceEventKind, detail: impl Into<String>) -> Self {
        Self {
            seq: 0,
            frame: 0,
            kind,
            detail: detail.into(),
        }
    }
}

/// The ordered events of one frame plus its separated stage costs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameTrace {
    frame: u64,
    events: Vec<TraceEvent>,
    costs: PerfCosts,
    presented: bool,
    triangles: u32,
    draws: u32,
}

impl FrameTrace {
    /// Start an empty trace for `frame`.
    #[must_use]
    pub fn new(frame: u64) -> Self {
        Self {
            frame,
            ..Self::default()
        }
    }

    /// Frame index.
    #[must_use]
    pub const fn frame(&self) -> u64 {
        self.frame
    }

    /// All events in submission order.
    #[must_use]
    pub fn events(&self) -> &[TraceEvent] {
        &self.events
    }

    /// Number of events of a kind.
    #[must_use]
    pub fn count(&self, kind: TraceEventKind) -> usize {
        self.events.iter().filter(|e| e.kind == kind).count()
    }

    /// Stage costs recorded at finalisation.
    #[must_use]
    pub const fn costs(&self) -> PerfCosts {
        self.costs
    }

    /// Whether the frame was posted to the surface.
    #[must_use]
    pub const fn presented(&self) -> bool {
        self.presented
    }

    /// Triangles rasterized (engine-reported, 0 before finalisation).
    #[must_use]
    pub const fn triangles(&self) -> u32 {
        self.triangles
    }

    /// Engine draw calls (scene/UI passes) for the frame.
    #[must_use]
    pub const fn draws(&self) -> u32 {
        self.draws
    }

    /// Separated per-stage costs for this frame.
    #[must_use]
    pub const fn total_ms(&self) -> f32 {
        self.costs.total_ms
    }

    fn next_seq(&self) -> u64 {
        self.events.len() as u64
    }

    /// Append an event with the next sequence number for this frame.
    pub fn record(&mut self, kind: TraceEventKind, detail: impl Into<String>) {
        let seq = self.next_seq();
        self.events.push(TraceEvent {
            seq,
            frame: self.frame,
            kind,
            detail: detail.into(),
        });
    }

    /// Import an event produced elsewhere (a stateful translator) into this
    /// trace, renumbering it so the merged order stays submission order.
    pub fn import(&mut self, event: &TraceEvent) {
        let seq = self.next_seq();
        self.events.push(TraceEvent {
            seq,
            frame: self.frame,
            kind: event.kind,
            detail: event.detail.clone(),
        });
    }

    /// Import a slice of foreign events (see [`Self::import`]).
    pub fn import_all(&mut self, events: &[TraceEvent]) {
        for event in events {
            self.import(event);
        }
    }

    /// Finalise with engine stats and separated costs.
    pub fn finish(&mut self, stats: &Stats, costs: PerfCosts) {
        self.costs = costs;
        self.presented = stats.presented;
        self.triangles = stats.tris;
        self.draws = stats.draws;
    }

    /// Human-readable multi-line rendering for logs and CI failures.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::from(&format!(
            "frame {} costs translation={:.3}ms upload={:.3}ms transform={:.3}ms bin={:.3}ms raster={:.3}ms present={:.3}ms total={:.3}ms tris={} draws={} presented={}\n",
            self.frame,
            self.costs.translation_ms,
            self.costs.upload_ms,
            self.costs.transform_ms,
            self.costs.bin_ms,
            self.costs.raster_ms,
            self.costs.present_ms,
            self.costs.total_ms,
            self.triangles,
            self.draws,
            self.presented,
        ));
        for event in &self.events {
            out.push_str(&format!(
                "  #{:<3} {:?} {}\n",
                event.seq, event.kind, event.detail
            ));
        }
        out
    }

    /// One JSON object (events carry `seq`, `kind`, `detail`).
    #[must_use]
    pub fn to_json(&self) -> String {
        fn esc(s: &str) -> String {
            let mut out = String::with_capacity(s.len() + 8);
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out
        }
        fn num(v: f32) -> String {
            if v.is_finite() {
                format!("{v:.4}")
            } else {
                "0.0".to_owned()
            }
        }
        let mut out = format!(
            "{{\"frame\":{},\"presented\":{},\"triangles\":{},\"draws\":{},\"costs\":{{\"translation_ms\":{},\"upload_ms\":{},\"transform_ms\":{},\"bin_ms\":{},\"raster_ms\":{},\"present_ms\":{},\"total_ms\":{}}},\"events\":[",
            self.frame,
            self.presented,
            self.triangles,
            self.draws,
            num(self.costs.translation_ms),
            num(self.costs.upload_ms),
            num(self.costs.transform_ms),
            num(self.costs.bin_ms),
            num(self.costs.raster_ms),
            num(self.costs.present_ms),
            num(self.costs.total_ms),
        );
        for (i, event) in self.events.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"seq\":{},\"kind\":\"{}\",\"detail\":\"{}\"}}",
                event.seq,
                kind_name(event.kind),
                esc(&event.detail)
            ));
        }
        out.push_str("]}");
        out
    }
}

/// Stable name of an event kind (used in JSON/text traces).
#[must_use]
pub const fn kind_name(kind: TraceEventKind) -> &'static str {
    match kind {
        TraceEventKind::Draw => "draw",
        TraceEventKind::Clear => "clear",
        TraceEventKind::StateChange => "state",
        TraceEventKind::Resource => "resource",
        TraceEventKind::Shader => "shader",
        TraceEventKind::Barrier => "barrier",
        TraceEventKind::Batch => "batch",
        TraceEventKind::Present => "present",
    }
}

/// Separated per-stage costs of one presented frame (milliseconds).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerfCosts {
    /// Guest-token translation + batch planning + mesh building.
    pub translation_ms: f32,
    /// Texture insertion / replacement into engine residency.
    pub upload_ms: f32,
    /// Vertex transform / cull (engine `update_ms`).
    pub transform_ms: f32,
    /// Tile binning (engine `bin_ms`).
    pub bin_ms: f32,
    /// Rasterization + shading (engine `raster_ms`).
    pub raster_ms: f32,
    /// Surface lock/post portion (engine `present_ms`).
    pub present_ms: f32,
    /// Whole engine frame time (engine `frame_ms`).
    pub total_ms: f32,
}

impl PerfCosts {
    /// Sum of the separately attributed stages (excludes `total_ms`, which
    /// is the engine wall time and overlaps some stages on multithreaded
    /// paths).
    #[must_use]
    pub fn accounted_ms(self) -> f32 {
        self.translation_ms
            + self.upload_ms
            + self.transform_ms
            + self.bin_ms
            + self.raster_ms
            + self.present_ms
    }
}

/// Aggregated statistics over recorded [`PerfCosts`] samples.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerfSummary {
    /// Number of frames sampled.
    pub frames: u64,
    /// Mean translation cost.
    pub mean_translation_ms: f32,
    /// Mean upload cost.
    pub mean_upload_ms: f32,
    /// Mean transform cost.
    pub mean_transform_ms: f32,
    /// Mean bin cost.
    pub mean_bin_ms: f32,
    /// Mean raster cost.
    pub mean_raster_ms: f32,
    /// Mean present cost.
    pub mean_present_ms: f32,
    /// Mean engine frame time.
    pub mean_total_ms: f32,
    /// 95th-percentile engine frame time (nearest-rank over sorted samples).
    pub p95_total_ms: f32,
    /// Maximum engine frame time.
    pub max_total_ms: f32,
}

/// Accumulates [`PerfCosts`] samples and derives means/percentiles.
#[derive(Clone, Debug, Default)]
pub struct PerfAggregator {
    samples: Vec<PerfCosts>,
}

impl PerfAggregator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one frame.
    pub fn record(&mut self, costs: PerfCosts) {
        self.samples.push(costs.max_finite());
    }

    /// Number of recorded frames.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.len()
    }

    /// Most recent sample.
    #[must_use]
    pub fn last(&self) -> Option<PerfCosts> {
        self.samples.last().copied()
    }

    /// Aggregate summary (all zeros when empty).
    #[must_use]
    pub fn summary(&self) -> PerfSummary {
        if self.samples.is_empty() {
            return PerfSummary::default();
        }
        let n = self.samples.len() as f64;
        let mean = |pick: fn(&PerfCosts) -> f32| -> f32 {
            (self.samples.iter().map(|c| f64::from(pick(c))).sum::<f64>() / n) as f32
        };
        let mut totals: Vec<f32> = self.samples.iter().map(|c| c.total_ms).collect();
        totals.sort_by(f32::total_cmp);
        let p95 =
            totals[((0.95 * (totals.len() - 1) as f32).round() as usize).min(totals.len() - 1)];
        PerfSummary {
            frames: self.samples.len() as u64,
            mean_translation_ms: mean(|c| c.translation_ms),
            mean_upload_ms: mean(|c| c.upload_ms),
            mean_transform_ms: mean(|c| c.transform_ms),
            mean_bin_ms: mean(|c| c.bin_ms),
            mean_raster_ms: mean(|c| c.raster_ms),
            mean_present_ms: mean(|c| c.present_ms),
            mean_total_ms: mean(|c| c.total_ms),
            p95_total_ms: p95,
            max_total_ms: totals.last().copied().unwrap_or(0.0),
        }
    }

    /// Drop all samples.
    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

impl PerfCosts {
    fn max_finite(mut self) -> Self {
        for field in [
            &mut self.translation_ms,
            &mut self.upload_ms,
            &mut self.transform_ms,
            &mut self.bin_ms,
            &mut self.raster_ms,
            &mut self.present_ms,
            &mut self.total_ms,
        ] {
            if !field.is_finite() || *field < 0.0 {
                *field = 0.0;
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn costs(total: f32) -> PerfCosts {
        PerfCosts {
            total_ms: total,
            raster_ms: total / 2.0,
            ..PerfCosts::default()
        }
    }

    #[test]
    fn trace_records_in_order_and_renumbers_imports() {
        let mut trace = FrameTrace::new(7);
        trace.record(TraceEventKind::Clear, "clear black");
        let mut foreign = TraceEvent::new(TraceEventKind::StateChange, "topology=list");
        foreign.seq = 99;
        foreign.frame = 0;
        trace.import(&foreign);
        trace.record(TraceEventKind::Draw, "draw tris=2");
        assert_eq!(trace.frame(), 7);
        assert_eq!(trace.count(TraceEventKind::Draw), 1);
        assert_eq!(trace.events()[1].seq, 1);
        assert_eq!(trace.events()[1].frame, 7);
        assert_eq!(trace.events()[1].detail, "topology=list");
    }

    #[test]
    fn trace_text_and_json_carry_events_and_costs() {
        let mut trace = FrameTrace::new(1);
        trace.record(TraceEventKind::Draw, "draw \"quoted\"");
        let mut stats = Stats::default();
        stats.presented = true;
        stats.tris = 12;
        trace.finish(&stats, costs(2.0));
        let text = trace.to_text();
        assert!(text.contains("frame 1"));
        assert!(text.contains("tris=12"));
        let json = trace.to_json();
        assert!(json.contains("\"kind\":\"draw\""));
        assert!(json.contains("\\\"quoted\\\""));
        assert!(json.contains("\"total_ms\":2.0000"));
    }

    #[test]
    fn aggregator_means_and_p95() {
        let mut agg = PerfAggregator::new();
        for total in [1.0f32, 2.0, 3.0, 4.0, 100.0] {
            agg.record(costs(total));
        }
        let summary = agg.summary();
        assert_eq!(summary.frames, 5);
        assert!((summary.mean_total_ms - 22.0).abs() < 1e-5);
        assert!((summary.p95_total_ms - 100.0).abs() < 1e-5);
        assert!((summary.mean_raster_ms - 11.0).abs() < 1e-5);
        agg.record(PerfCosts {
            total_ms: f32::NAN,
            ..PerfCosts::default()
        });
        assert_eq!(agg.last().unwrap().total_ms, 0.0);
    }
}
