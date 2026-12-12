//! `nexarch-logging` — a small bounded, thread-safe event log.
//!
//! Guest-facing code (the CPU core, Windows shims, loader and compatibility
//! layers) emits structured records through a shared [`Logger`]. Records are
//! kept in a fixed-capacity ring so long-running sessions cannot exhaust host
//! memory. `log` takes `&self`, so a single logger can be placed in an `Arc`
//! and written from every worker thread.
//!
//! The on-disk trace produced by [`Logger::write_trace`] is plain text: one
//! line per record, including a millisecond timestamp, level, target and
//! message. It is intended to be readable without a dedicated viewer.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::doc_markdown)]

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use nexarch_common::{NexError, Result};

/// Severity of a log record. The declaration order is also the severity
/// order: `Trace < Debug < Info < Warn < Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Very detailed tracing, normally filtered out.
    Trace,
    /// Diagnostic detail for developers.
    Debug,
    /// Normal operational messages.
    Info,
    /// Recoverable problems.
    Warn,
    /// Failures that stop an operation.
    Error,
}

impl Level {
    /// Short uppercase label used in traces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    /// Numeric severity, with `Trace` as `0` and `Error` as `4`.
    #[must_use]
    pub const fn severity(self) -> u8 {
        match self {
            Self::Trace => 0,
            Self::Debug => 1,
            Self::Info => 2,
            Self::Warn => 3,
            Self::Error => 4,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One log record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// Milliseconds since the Unix epoch when the record was created.
    pub timestamp: u64,
    /// Severity of the record.
    pub level: Level,
    /// Subsystem that emitted it (`cpu`, `loader`, `win32`, ...).
    pub target: String,
    /// Human-readable message.
    pub message: String,
    /// Monotonic per-logger sequence number (0 for records built via
    /// [`LogEntry::new`]). Lets consumers resync after ring eviction
    /// instead of tracking retained-buffer indices, which stall once
    /// the ring fills (bridge-review S5).
    pub seq: u64,
}

impl LogEntry {
    /// Create a record with an explicit timestamp (useful for tests/replay).
    #[must_use]
    pub fn new(
        timestamp: u64,
        level: Level,
        target: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            timestamp,
            level,
            target: target.into(),
            message: message.into(),
            seq: 0,
        }
    }
}

impl fmt::Display for LogEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{:013}ms {:<5} {}] {}",
            self.timestamp,
            self.level.as_str(),
            self.target,
            self.message
        )
    }
}

#[derive(Debug)]
struct Inner {
    capacity: usize,
    filter: Level,
    entries: VecDeque<LogEntry>,
    /// Next sequence number to assign (starts at 1; 0 means "manual").
    next_seq: u64,
}

/// Bounded ring buffer of log records with a minimum severity filter.
#[derive(Debug)]
pub struct Logger {
    inner: Mutex<Inner>,
}

impl Logger {
    /// Create a logger holding at most `capacity` records. A capacity of zero
    /// disables storage (filtering still happens).
    #[must_use]
    pub fn new(capacity: usize, level: Level) -> Self {
        Self {
            inner: Mutex::new(Inner {
                capacity,
                filter: level,
                entries: VecDeque::with_capacity(capacity.min(1024)),
                next_seq: 1,
            }),
        }
    }

    /// Current minimum severity.
    #[must_use]
    pub fn level(&self) -> Level {
        self.lock().filter
    }

    /// Change the minimum severity. Existing records are not removed.
    pub fn set_level(&self, level: Level) {
        self.lock().filter = level;
    }

    /// Record a message if it passes the current filter.
    ///
    /// When the ring is full the oldest record is evicted, so this never
    /// allocates beyond the configured capacity.
    pub fn log(&self, level: Level, target: &str, message: &str) {
        let timestamp = now_millis();
        let mut inner = self.lock();
        if level < inner.filter || inner.capacity == 0 {
            return;
        }
        if inner.entries.len() == inner.capacity {
            inner.entries.pop_front();
        }
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1).max(1);
        inner.entries.push_back(LogEntry {
            timestamp,
            level,
            target: target.to_owned(),
            message: message.to_owned(),
            seq,
        });
    }

    /// Chronological snapshot of the records currently retained.
    #[must_use]
    pub fn entries(&self) -> Vec<LogEntry> {
        self.lock().entries.iter().cloned().collect()
    }

    /// Number of retained records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no records are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// Drop all retained records.
    pub fn clear(&self) {
        self.lock().entries.clear();
    }

    /// Render the retained records as a readable text trace.
    #[must_use]
    pub fn trace_text(&self) -> String {
        let inner = self.lock();
        let mut text = format!(
            "# NexArch trace: {} entries (filter >= {})\n",
            inner.entries.len(),
            inner.filter
        );
        for entry in &inner.entries {
            text.push_str(&entry.to_string());
            text.push('\n');
        }
        text
    }

    /// Write the text trace to `path`, replacing any previous content.
    pub fn write_trace(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.trace_text()).map_err(NexError::from)
    }

    /// Lock the mutex, recovering from a poisoned lock caused by a panic in
    /// another thread. Log data is never left inconsistent by a panic here.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Current wall clock in milliseconds since the Unix epoch, or `0` if the
/// system clock is unavailable.
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn ring_overwrites_oldest_and_keeps_order() {
        let logger = Logger::new(3, Level::Trace);
        for i in 0..5 {
            logger.log(Level::Info, "test", &i.to_string());
        }
        let entries = logger.entries();
        assert_eq!(entries.len(), 3);
        let messages: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, ["2", "3", "4"]);
        assert!(
            entries
                .windows(2)
                .all(|pair| pair[0].timestamp <= pair[1].timestamp)
        );
        assert_eq!(logger.len(), 3);
        logger.clear();
        assert!(logger.is_empty());
    }

    #[test]
    fn level_filtering_and_runtime_change() {
        let logger = Logger::new(16, Level::Warn);
        logger.log(Level::Trace, "t", "trace");
        logger.log(Level::Info, "t", "info");
        logger.log(Level::Warn, "t", "warn");
        logger.log(Level::Error, "t", "error");
        assert_eq!(
            logger.entries().iter().map(|e| e.level).collect::<Vec<_>>(),
            [Level::Warn, Level::Error]
        );
        assert_eq!(logger.level(), Level::Warn);

        logger.set_level(Level::Trace);
        logger.log(Level::Debug, "t", "debug");
        assert_eq!(logger.len(), 3);
        assert_eq!(logger.entries()[2].level, Level::Debug);
        assert_eq!(Level::Error.severity(), 4);
        assert_eq!(Level::Info.to_string(), "INFO");
    }

    #[test]
    fn shared_logger_accepts_writes_from_threads() {
        let logger = Arc::new(Logger::new(64, Level::Info));
        let handles: Vec<_> = (0..4)
            .map(|worker| {
                let logger = Arc::clone(&logger);
                thread::spawn(move || {
                    for i in 0..8 {
                        logger.log(Level::Info, "worker", &format!("{worker}:{i}"));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(logger.len(), 32);
        assert_eq!(logger.entries().len(), 32);
    }

    #[test]
    fn entry_display_and_trace_file() {
        let entry = LogEntry::new(1_234, Level::Info, "cpu", "step ok");
        assert_eq!(entry.to_string(), "[0000000001234ms INFO  cpu] step ok");

        let logger = Logger::new(8, Level::Debug);
        logger.log(Level::Debug, "loader", "mapped hl2.exe");
        logger.log(Level::Error, "win32", "bad handle");
        let text = logger.trace_text();
        assert!(text.starts_with("# NexArch trace: 2 entries (filter >= DEBUG)\n"));
        assert!(text.contains("loader] mapped hl2.exe"));
        assert!(text.contains("ERROR win32] bad handle"));

        let dir = std::env::temp_dir().join(format!("nexarch-logging-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("trace.txt");
        logger.write_trace(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(
            logger
                .write_trace(&dir.join("missing-dir/trace.txt"))
                .is_err()
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn zero_capacity_discards_records() {
        let logger = Logger::new(0, Level::Trace);
        logger.log(Level::Error, "x", "ignored");
        assert!(logger.is_empty());
        assert!(
            logger
                .trace_text()
                .starts_with("# NexArch trace: 0 entries")
        );
    }
}
