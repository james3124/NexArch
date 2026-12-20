//! Per-session aggregated compatibility events.
//!
//! This is the engine side of the feedback loop planned in
//! `docs/compat_patch_plan.md` §2 and sequenced as MF0 in
//! `docs/missing_functions_plan.md`: when the engine meets something it
//! does not implement — an unknown opcode, an unsupported API, a missing
//! export, a loader rejection, a suspected guest hang — the moment is
//! recorded as a [`CompatEvent`] and **aggregated per session** by
//! `(kind, key)`, so a game hitting an unknown opcode 40 000 times
//! produces one report line, not 40 000.
//!
//! The log is owned by the session (`NexArch::compat_events()`); the Shell
//! renders it into the compatibility report payload (§3.3 of the patch
//! plan). Both growth axes are bounded: distinct entries stop at
//! [`MAX_COMPAT_EVENT_KEYS`] (existing keys keep counting; the overflow is
//! visible via [`CompatEventLog::dropped_records`]) and keys are clamped to
//! [`MAX_COMPAT_EVENT_KEY_LEN`] characters so a hostile guest cannot grow
//! the log with unbounded symbol names.

use core::fmt;
use std::collections::BTreeMap;

/// Maximum distinct `(kind, key)` entries retained per session. Records
/// beyond this cap for *new* keys are counted in
/// [`CompatEventLog::dropped_records`] instead of growing the map; records
/// for existing keys keep counting.
pub const MAX_COMPAT_EVENT_KEYS: usize = 4096;

/// Maximum key length retained, in characters. Longer keys are truncated
/// (on a character boundary) before aggregation, so variants of the same
/// over-long name still merge.
pub const MAX_COMPAT_EVENT_KEY_LEN: usize = 192;

/// Compatibility event kinds — the taxonomy of `docs/compat_patch_plan.md`
/// §2. The declaration order is the report sort order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CompatEventKind {
    /// The CPU core reported an unimplemented opcode (keyed by the
    /// instruction bytes at the faulting RIP).
    UnknownOpcode,
    /// The Win32 layer has no handler for a called/resolved API (keyed
    /// `module!symbol`).
    UnsupportedApi,
    /// The loader resolved a DLL import the engine does not provide
    /// (keyed `module!symbol`).
    MissingExport,
    /// A PE was rejected by the loader (keyed by the module name); the
    /// engine log carries the precise reason.
    LoaderReject,
    /// Stuck-watchdog verdict with the last API/opcode evidence attached;
    /// filed by the Shell/session watchdog rather than the engine core.
    GuestHangSuspect,
}

impl CompatEventKind {
    /// Stable machine key used in report titles and labels
    /// (`docs/compat_patch_plan.md` §3.2).
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::UnknownOpcode => "UNKNOWN_OPCODE",
            Self::UnsupportedApi => "UNSUPPORTED_API",
            Self::MissingExport => "MISSING_EXPORT",
            Self::LoaderReject => "LOADER_REJECT",
            Self::GuestHangSuspect => "GUEST_HANG_SUSPECT",
        }
    }
}

impl fmt::Display for CompatEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.tag())
    }
}

/// One aggregated compatibility event: `count` occurrences of `key` under
/// `kind`, first/last seen at session steps `first_step`/`last_step`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatEvent {
    /// Event kind (§2 taxonomy).
    pub kind: CompatEventKind,
    /// Aggregation key — instruction bytes, `module!symbol`, module name,
    /// … depending on [`Self::kind`]. Clamped to
    /// [`MAX_COMPAT_EVENT_KEY_LEN`] characters.
    pub key: String,
    /// Number of recorded occurrences (saturating).
    pub count: u64,
    /// Session step of the first occurrence.
    pub first_step: u64,
    /// Session step of the last occurrence (max, defensively monotonic).
    pub last_step: u64,
}

impl fmt::Display for CompatEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} x{} (steps {}..={})",
            self.kind.tag(),
            self.key,
            self.count,
            self.first_step,
            self.last_step
        )
    }
}

/// Session-aggregated compatibility events, deduplicated by
/// `(kind, key)` and iterated in `(kind, key)` order for deterministic
/// reports. See the [module docs](self) for the bounding policy.
#[derive(Clone, Debug, Default)]
pub struct CompatEventLog {
    entries: BTreeMap<(CompatEventKind, String), CompatEvent>,
    dropped_records: u64,
}

impl CompatEventLog {
    /// An empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one occurrence of `kind`/`key` at session step `step`.
    ///
    /// Repeated `(kind, key)` pairs increment `count` and move `last_step`;
    /// `first_step` keeps the earliest observation (steps are monotonic
    /// within a session, `last_step` takes the max defensively). New keys
    /// beyond [`MAX_COMPAT_EVENT_KEYS`] are counted in
    /// [`Self::dropped_records`] instead of inserted.
    pub fn record(&mut self, kind: CompatEventKind, key: impl Into<String>, step: u64) {
        let key = clamp_key(key.into());
        if !self.entries.contains_key(&(kind, key.clone()))
            && self.entries.len() >= MAX_COMPAT_EVENT_KEYS
        {
            self.dropped_records = self.dropped_records.saturating_add(1);
            return;
        }
        match self.entries.get_mut(&(kind, key.clone())) {
            Some(event) => {
                event.count = event.count.saturating_add(1);
                event.last_step = event.last_step.max(step);
            }
            None => {
                self.entries.insert(
                    (kind, key.clone()),
                    CompatEvent {
                        kind,
                        key,
                        count: 1,
                        first_step: step,
                        last_step: step,
                    },
                );
            }
        }
    }

    /// Aggregated events sorted by `(kind, key)`.
    #[must_use]
    pub fn events(&self) -> impl Iterator<Item = &CompatEvent> {
        self.entries.values()
    }

    /// Number of distinct `(kind, key)` entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the log has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total recorded occurrences across all entries (saturating sum).
    #[must_use]
    pub fn total(&self) -> u64 {
        self.entries.values().map(|event| event.count).sum()
    }

    /// Records dropped because the distinct-key cap was reached.
    #[must_use]
    pub const fn dropped_records(&self) -> u64 {
        self.dropped_records
    }

    /// Look one entry up by kind and (unclamped-at-the-call-site) key; the
    /// key is clamped exactly as [`Self::record`] clamps it.
    #[must_use]
    pub fn get(&self, kind: CompatEventKind, key: &str) -> Option<&CompatEvent> {
        self.entries.get(&(kind, clamp_key(key.to_owned())))
    }
}

/// Clamp a key to [`MAX_COMPAT_EVENT_KEY_LEN`] characters (never splitting
/// a character), so aggregation keys stay bounded.
fn clamp_key(key: String) -> String {
    if key.chars().count() <= MAX_COMPAT_EVENT_KEY_LEN {
        key
    } else {
        key.chars().take(MAX_COMPAT_EVENT_KEY_LEN).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_repeats_by_kind_and_key() {
        let mut log = CompatEventLog::new();
        log.record(CompatEventKind::UnknownOpcode, "0fc9", 5);
        log.record(CompatEventKind::UnknownOpcode, "0fc9", 9);
        log.record(CompatEventKind::UnknownOpcode, "0fc9", 12);
        assert_eq!(log.len(), 1);
        let event = log.events().next().expect("one event");
        assert_eq!(event.count, 3);
        assert_eq!(event.first_step, 5);
        assert_eq!(event.last_step, 12);
        assert_eq!(log.total(), 3);
        assert_eq!(log.dropped_records(), 0);
    }

    #[test]
    fn same_key_different_kinds_stay_separate() {
        let mut log = CompatEventLog::new();
        log.record(CompatEventKind::UnsupportedApi, "kernel32.dll!Foo", 1);
        log.record(CompatEventKind::MissingExport, "kernel32.dll!Foo", 2);
        assert_eq!(log.len(), 2);
        assert!(log
            .get(CompatEventKind::UnsupportedApi, "kernel32.dll!Foo")
            .is_some());
        assert!(log
            .get(CompatEventKind::MissingExport, "kernel32.dll!Foo")
            .is_some());
        assert!(log.get(CompatEventKind::LoaderReject, "kernel32.dll!Foo").is_none());
    }

    #[test]
    fn long_keys_clamp_and_aggregate_under_the_clamped_form() {
        let mut log = CompatEventLog::new();
        let long = "x".repeat(MAX_COMPAT_EVENT_KEY_LEN + 50);
        log.record(CompatEventKind::UnsupportedApi, long.clone(), 1);
        log.record(CompatEventKind::UnsupportedApi, long, 2);
        assert_eq!(log.len(), 1);
        let event = log.events().next().expect("one event");
        assert_eq!(event.key.chars().count(), MAX_COMPAT_EVENT_KEY_LEN);
        assert_eq!(event.count, 2);
    }

    #[test]
    fn distinct_key_cap_drops_new_keys_but_keeps_counting_existing() {
        let mut log = CompatEventLog::new();
        for index in 0..MAX_COMPAT_EVENT_KEYS {
            log.record(
                CompatEventKind::UnsupportedApi,
                format!("sym{index}"),
                index as u64,
            );
        }
        assert_eq!(log.len(), MAX_COMPAT_EVENT_KEYS);
        assert_eq!(log.dropped_records(), 0);
        // A new distinct key past the cap is dropped ...
        log.record(CompatEventKind::UnsupportedApi, "one-too-many", 99);
        assert_eq!(log.len(), MAX_COMPAT_EVENT_KEYS);
        assert_eq!(log.dropped_records(), 1);
        // ... but an existing key still counts.
        log.record(CompatEventKind::UnsupportedApi, "sym0", 100);
        assert_eq!(log.dropped_records(), 1);
        assert_eq!(
            log.get(CompatEventKind::UnsupportedApi, "sym0")
                .expect("sym0 still counted")
                .count,
            2
        );
    }

    #[test]
    fn display_renders_the_report_line() {
        let mut log = CompatEventLog::new();
        log.record(CompatEventKind::UnknownOpcode, "0fc9", 100);
        log.record(CompatEventKind::UnknownOpcode, "0fc9", 900);
        let event = log.events().next().expect("one event");
        assert_eq!(event.to_string(), "UNKNOWN_OPCODE 0fc9 x2 (steps 100..=900)");
    }

    #[test]
    fn kind_tags_match_the_compat_plan_taxonomy() {
        assert_eq!(CompatEventKind::UnknownOpcode.tag(), "UNKNOWN_OPCODE");
        assert_eq!(CompatEventKind::UnsupportedApi.tag(), "UNSUPPORTED_API");
        assert_eq!(CompatEventKind::MissingExport.tag(), "MISSING_EXPORT");
        assert_eq!(CompatEventKind::LoaderReject.tag(), "LOADER_REJECT");
        assert_eq!(CompatEventKind::GuestHangSuspect.tag(), "GUEST_HANG_SUSPECT");
    }
}