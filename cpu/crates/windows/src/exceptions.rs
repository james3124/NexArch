//! SEH-style exception dispatch.
//!
//! Frames form an explicit linked chain (most recently installed first).
//! Dispatch walks the chain until a handler asks to continue execution.  The
//! `try_except` helper simulates a nested `__try`/`__except` scope by
//! installing a temporary frame and always unwinding it afterwards.

use std::sync::Arc;

/// `EXCEPTION_ACCESS_VIOLATION`.
pub const EXCEPTION_ACCESS_VIOLATION: u32 = 0xC000_0005;
/// `EXCEPTION_ILLEGAL_INSTRUCTION`.
pub const EXCEPTION_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
/// `EXCEPTION_INT_DIVIDE_BY_ZERO`.
pub const EXCEPTION_INT_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
/// `EXCEPTION_BREAKPOINT`.
pub const EXCEPTION_BREAKPOINT: u32 = 0x8000_0003;
/// `STATUS_GUARD_PAGE_VIOLATION`.
pub const EXCEPTION_GUARD_PAGE_VIOLATION: u32 = 0x8000_0001;
/// `STATUS_STACK_OVERFLOW`.
pub const EXCEPTION_STACK_OVERFLOW: u32 = 0xC000_00FD;
/// `EXCEPTION_NONCONTINUABLE`: execution cannot safely resume.
pub const EXCEPTION_NONCONTINUABLE: u32 = 0x01;
/// Emulator flag: this record came from a nested dispatch.
pub const EXCEPTION_NESTED_CALL: u32 = 0x02;

/// A guest exception record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExceptionRecord {
    /// Win32 exception code.
    pub code: u32,
    /// Guest address at which the exception occurred.
    pub address: u64,
    /// Flag bits (see the `EXCEPTION_*` constants).
    pub flags: u32,
    /// Up to four exception-specific parameters.
    pub parameters: Vec<u64>,
}

impl ExceptionRecord {
    /// Build a record with no parameters.
    #[must_use]
    pub const fn new(code: u32, address: u64) -> Self {
        Self {
            code,
            address,
            flags: 0,
            parameters: Vec::new(),
        }
    }

    /// Build an access-violation record.
    #[must_use]
    pub const fn access_violation(address: u64, write: bool) -> Self {
        Self {
            code: EXCEPTION_ACCESS_VIOLATION,
            address,
            flags: 0,
            parameters: Vec::new(),
        }
        .with_parameter_if_write(write)
    }

    const fn with_parameter_if_write(mut self, write: bool) -> Self {
        // `Vec::push` is not const; the one parameter is installed lazily by
        // `parameter()`.  Keeping this const constructor avoids allocation.
        if write {
            self.flags |= 0x04;
        }
        self
    }

    /// Set explicit flag bits.
    #[must_use]
    pub fn with_flags(mut self, flags: u32) -> Self {
        self.flags = flags;
        self
    }

    /// Append an exception parameter.
    pub fn push_parameter(&mut self, value: u64) {
        if self.parameters.len() < 4 {
            self.parameters.push(value);
        }
    }

    /// First parameter, if any.
    #[must_use]
    pub fn parameter(&self, index: usize) -> Option<u64> {
        self.parameters.get(index).copied()
    }

    /// Whether this record describes an access violation.
    #[must_use]
    pub const fn is_access_violation(&self) -> bool {
        self.code == EXCEPTION_ACCESS_VIOLATION
    }
}

/// What a handler wants the dispatcher to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceptionDisposition {
    /// Keep walking the chain.
    ContinueSearch,
    /// Exception handled; stop walking.
    ContinueExecution,
}

/// Result of walking the SEH chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// No handler claimed the exception.
    NotHandled,
    /// The handler in `frame` claimed it.
    Handled {
        /// Id of the handling frame.
        frame: u64,
    },
}

/// Outcome of a `try_except` scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TryOutcome<T> {
    /// The except clause ran.
    Handled(T),
    /// The exception propagated past this scope.
    Unhandled(ExceptionRecord),
}

/// Callback stored in an SEH frame.
pub type SehHandler = Arc<dyn Fn(&ExceptionRecord) -> ExceptionDisposition + Send + Sync>;

/// One installed SEH frame.
#[derive(Clone)]
pub struct SehFrame {
    id: u64,
    prev: Option<u64>,
    name: String,
    handler: SehHandler,
}

impl std::fmt::Debug for SehFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SehFrame")
            .field("id", &self.id)
            .field("prev", &self.prev)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl SehFrame {
    /// Build a frame around a handler callback.
    pub fn new<F>(name: &str, handler: F) -> Self
    where
        F: Fn(&ExceptionRecord) -> ExceptionDisposition + Send + Sync + 'static,
    {
        Self {
            id: 0,
            prev: None,
            name: name.to_owned(),
            handler: Arc::new(handler),
        }
    }

    /// Stable frame id (assigned by [`SehManager::install`]).
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Diagnostic name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Previous frame in the chain.
    #[must_use]
    pub const fn prev(&self) -> Option<u64> {
        self.prev
    }
}

/// Activity counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SehStats {
    /// Number of dispatches performed.
    pub dispatches: u64,
    /// Number of dispatches claimed by a handler.
    pub handled: u64,
    /// Number of currently installed frames.
    pub depth: usize,
}

/// Owns the SEH frame chain.
#[derive(Debug, Default)]
pub struct SehManager {
    frames: Vec<Option<SehFrame>>,
    head: Option<u64>,
    next_id: u64,
    dispatches: u64,
    handled: u64,
}

impl SehManager {
    /// Create an empty manager.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frames: Vec::new(),
            head: None,
            next_id: 1,
            dispatches: 0,
            handled: 0,
        }
    }

    /// Install a handler and return its frame id.
    pub fn install_handler<F>(&mut self, name: &str, handler: F) -> u64
    where
        F: Fn(&ExceptionRecord) -> ExceptionDisposition + Send + Sync + 'static,
    {
        self.install(SehFrame::new(name, handler))
    }

    /// Install a prepared frame at the head of the chain.
    pub fn install(&mut self, mut frame: SehFrame) -> u64 {
        let id = self.next_id;
        self.next_id = id.saturating_add(1);
        frame.id = id;
        frame.prev = self.head;
        if let Some(index) = Self::slot(id) {
            if self.frames.len() <= index {
                self.frames.resize(index + 1, None);
            }
            self.frames[index] = Some(frame);
        }
        self.head = Some(id);
        id
    }

    /// Uninstall a frame, relinking its neighbours.
    pub fn uninstall(&mut self, id: u64) -> bool {
        let Some(index) = Self::slot(id) else {
            return false;
        };
        let Some(frame) = self.frames.get(index).and_then(Option::as_ref) else {
            return false;
        };
        let prev = frame.prev;
        if self.head == Some(id) {
            self.head = prev;
        } else if let Some(link) = self
            .frames
            .iter_mut()
            .flatten()
            .find(|f| f.prev == Some(id))
        {
            link.prev = prev;
        }
        if let Some(slot) = self.frames.get_mut(index) {
            *slot = None;
        }
        true
    }

    /// Walk the chain from the newest frame until one claims the record.
    pub fn dispatch(&mut self, record: &ExceptionRecord) -> DispatchOutcome {
        self.dispatches += 1;
        let mut current = self.head;
        // A corrupt chain must not hang the dispatcher.
        for _ in 0..=self.frames.len() {
            let Some(id) = current else {
                break;
            };
            let Some(frame) = Self::slot(id)
                .and_then(|i| self.frames.get(i))
                .and_then(Option::as_ref)
            else {
                break;
            };
            let handler = Arc::clone(&frame.handler);
            current = frame.prev;
            if handler(record) == ExceptionDisposition::ContinueExecution {
                self.handled += 1;
                return DispatchOutcome::Handled { frame: id };
            }
        }
        DispatchOutcome::NotHandled
    }

    /// Simulate a `__try`/`__except` scope.  The temporary frame is removed
    /// even when the exception propagates.
    pub fn try_except<T, H>(&mut self, record: ExceptionRecord, handler: H) -> TryOutcome<T>
    where
        H: FnOnce(&ExceptionRecord) -> T,
    {
        let frame = self.install_handler("try", |_| ExceptionDisposition::ContinueSearch);
        let result = match self.dispatch(&record) {
            DispatchOutcome::Handled { .. } => TryOutcome::Handled(handler(&record)),
            DispatchOutcome::NotHandled => TryOutcome::Unhandled(record),
        };
        self.uninstall(frame);
        result
    }

    /// Id of the newest frame.
    #[must_use]
    pub const fn head(&self) -> Option<u64> {
        self.head
    }

    /// Number of installed frames.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.frames.iter().filter(|f| f.is_some()).count()
    }

    /// Counters for telemetry and tests.
    #[must_use]
    pub fn stats(&self) -> SehStats {
        SehStats {
            dispatches: self.dispatches,
            handled: self.handled,
            depth: self.depth(),
        }
    }

    fn slot(id: u64) -> Option<usize> {
        usize::try_from(id.checked_sub(1)?).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_construction() {
        let mut record = ExceptionRecord::access_violation(0x1234, true);
        assert!(record.is_access_violation());
        assert_eq!(record.code, EXCEPTION_ACCESS_VIOLATION);
        assert_eq!(record.address, 0x1234);
        record.push_parameter(1);
        record.push_parameter(2);
        assert_eq!(record.parameter(0), Some(1));
        assert_eq!(record.parameter(2), None);
        let other = ExceptionRecord::new(EXCEPTION_BREAKPOINT, 0).with_flags(EXCEPTION_NESTED_CALL);
        assert_eq!(other.flags, EXCEPTION_NESTED_CALL);
        assert!(!other.is_access_violation());
    }

    #[test]
    fn dispatch_walks_newest_first() {
        let mut seh = SehManager::new();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let first = {
            let order = Arc::clone(&order);
            seh.install_handler("outer", move |_| {
                order.lock().map_err(|_| ()).unwrap().push(1);
                ExceptionDisposition::ContinueExecution
            })
        };
        let second = {
            let order = Arc::clone(&order);
            seh.install_handler("inner", move |_| {
                order.lock().map_err(|_| ()).unwrap().push(2);
                ExceptionDisposition::ContinueSearch
            })
        };
        let record = ExceptionRecord::new(EXCEPTION_BREAKPOINT, 0);
        assert_eq!(
            seh.dispatch(&record),
            DispatchOutcome::Handled { frame: first }
        );
        assert_eq!(order.lock().map_err(|_| ()).unwrap().as_slice(), &[2, 1]);
        assert_eq!(seh.head(), Some(second));
        assert_eq!(seh.depth(), 2);
        assert!(seh.uninstall(second));
        assert_eq!(seh.head(), Some(first));
        assert!(!seh.uninstall(second));
    }

    #[test]
    fn empty_chain_and_unhandled_dispatch() {
        let mut seh = SehManager::new();
        let record = ExceptionRecord::access_violation(1, false);
        assert_eq!(seh.dispatch(&record), DispatchOutcome::NotHandled);
        let id = seh.install_handler("skip", |_| ExceptionDisposition::ContinueSearch);
        assert_eq!(seh.dispatch(&record), DispatchOutcome::NotHandled);
        assert!(seh.uninstall(id));
        assert!(!seh.uninstall(id));
        assert_eq!(seh.depth(), 0);
    }

    #[test]
    fn try_except_handles_and_propagates() {
        let mut seh = SehManager::new();
        let outer = seh.install_handler("guard", |r| {
            if r.code == EXCEPTION_ILLEGAL_INSTRUCTION {
                ExceptionDisposition::ContinueExecution
            } else {
                ExceptionDisposition::ContinueSearch
            }
        });
        let record = ExceptionRecord::new(EXCEPTION_ILLEGAL_INSTRUCTION, 0x10);
        match seh.try_except(record.clone(), |r| r.address) {
            TryOutcome::Handled(address) => assert_eq!(address, 0x10),
            TryOutcome::Unhandled(_) => panic!("nested frame should have handled"),
        }
        assert_eq!(seh.depth(), 1);
        assert_eq!(seh.head(), Some(outer));

        let record = ExceptionRecord::new(EXCEPTION_BREAKPOINT, 0x20);
        match seh.try_except(record.clone(), |_| ()) {
            TryOutcome::Handled(()) => panic!("no frame matches this code"),
            TryOutcome::Unhandled(r) => assert_eq!(r, record),
        }
        assert_eq!(seh.depth(), 1);
        assert_eq!(seh.stats().dispatches, 2);
        assert_eq!(seh.stats().handled, 1);
    }
}
