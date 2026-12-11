//! Waitable objects: events, mutexes, semaphores and threads.
//!
//! **No host blocking.**  Waits never sleep or spin on a host thread.  A
//! wait is a single non-blocking evaluation of the object table; when it
//! cannot be satisfied immediately the caller is told so ([`WaitOutcome`])
//! and the Windows layer emits an explicit
//! [`SchedulingRequest::Wait`](crate::SchedulingRequest::Wait) for the core
//! scheduler to park the guest thread and re-check later.  Nothing here
//! requires concurrent host signaling.
//!
//! Return values are the Win32 `WAIT_*` constants.  `WAIT_OBJECT_0 + n`
//! reports the satisfied handle index for multi-object waits;
//! `WAIT_ABANDONED + n` reports an acquired abandoned mutex.
//!
//! Events/mutex/semaphore/thread interactions:
//! - **Event**: auto-reset consumes one signal; manual-reset stays signaled.
//! - **Mutex**: recursive ownership by thread id; a thread that terminated
//!   while owning it leaves it *abandoned*, and the next acquirer receives
//!   `WAIT_ABANDONED` while still acquiring it.
//! - **Semaphore**: acquisition decrements the count; release increments up
//!   to the limit.
//! - **Thread**: a wait on a thread handle is satisfied once the thread has
//!   terminated; the handle stays signaled.

pub use crate::error_codes::{INFINITE, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use crate::handle::{HandleTable, KernelObject};

/// `MAXIMUM_WAIT_OBJECTS` (64).
pub const MAXIMUM_WAIT_OBJECTS: u32 = crate::error_codes::MAXIMUM_WAIT_OBJECTS;

/// Activity counters for a synchronization manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncStats {
    /// Number of `wait` calls.
    pub waits: u64,
    /// Number of waits that ended in `WAIT_TIMEOUT`.
    pub timeouts: u64,
    /// Number of waits that were satisfied.
    pub wakeups: u64,
    /// Number of waits satisfied by an abandoned mutex.
    pub abandonments: u64,
}

/// Result of a non-blocking wait evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Satisfied; payload is the Win32 result (`WAIT_OBJECT_0 + n`,
    /// `WAIT_ABANDONED + n`, ...).
    Ready(u32),
    /// Not satisfied immediately and `timeout_ms == 0`; `WAIT_TIMEOUT`.
    Timeout,
    /// Not satisfied immediately but `timeout_ms != 0`; the caller should
    /// emit a scheduling request to block the guest thread.  No host blocking.
    Pending,
    /// Invalid / non-waitable handle; `WAIT_FAILED`.
    Failed,
}

/// Implements signal/wait semantics over a [`HandleTable`].
///
/// No host blocking: see module docs.
#[derive(Debug)]
pub struct SyncManager {
    waits: u64,
    timeouts: u64,
    wakeups: u64,
    abandonments: u64,
    max_wait_ms: u64,
}

impl Default for SyncManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncManager {
    /// Upper bound callers may impose on a single wait.  The emulator never
    /// blocks the host regardless; retained for scheduling consumers.
    pub const MAX_WAIT_MS: u64 = 250;

    /// Create a manager with the default bound.
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_wait_ms(Self::MAX_WAIT_MS)
    }

    /// Create a manager with a custom bound for scheduling consumers.
    #[must_use]
    pub fn with_max_wait_ms(max_wait_ms: u64) -> Self {
        Self {
            waits: 0,
            timeouts: 0,
            wakeups: 0,
            abandonments: 0,
            max_wait_ms,
        }
    }

    /// Configured bound for a single wait (scheduling consumers use this to
    /// clamp timeouts; `INFINITE` is passed through to the core).
    #[must_use]
    pub const fn max_wait_ms(&self) -> u64 {
        self.max_wait_ms
    }

    // ----- object state changes ------------------------------------------

    /// Signal an event.  Auto-reset events stay signaled until a wait
    /// consumes the signal.
    pub fn set_event(&mut self, handles: &mut HandleTable, h: u64) -> bool {
        if let Some(KernelObject::Event { signaled, .. }) = handles.get_mut(h) {
            *signaled = true;
            return true;
        }
        false
    }

    /// Clear an event's signaled state.
    pub fn reset_event(&mut self, handles: &mut HandleTable, h: u64) -> bool {
        if let Some(KernelObject::Event { signaled, .. }) = handles.get_mut(h) {
            *signaled = false;
            return true;
        }
        false
    }

    /// Release one level of recursive mutex ownership.
    pub fn release_mutex(&mut self, handles: &mut HandleTable, h: u64, tid: u32) -> bool {
        if let Some(KernelObject::Mutex { owner, depth }) = handles.get_mut(h) {
            if *owner == tid && *depth > 0 {
                *depth -= 1;
                if *depth == 0 {
                    *owner = 0;
                }
                return true;
            }
        }
        false
    }

    /// Mark a mutex as abandoned.  The next waiter acquires it and receives
    /// `WAIT_ABANDONED`.
    pub fn abandon_mutex(&mut self, handles: &mut HandleTable, h: u64) -> bool {
        if let Some(KernelObject::Mutex { owner, depth }) = handles.get_mut(h) {
            *owner = u32::MAX;
            *depth = 0;
            return true;
        }
        false
    }

    /// Release any mutexes owned by `tid`, marking them abandoned.  Returns
    /// the handles of abandoned mutexes.  Called on thread termination.
    pub fn abandon_thread_mutexes(&mut self, handles: &mut HandleTable, tid: u32) -> Vec<u64> {
        let owned: Vec<u64> = handles
            .iter()
            .filter(|(_, obj)| matches!(obj, KernelObject::Mutex { owner, depth } if *owner == tid && *depth > 0))
            .map(|(handle, _)| handle)
            .collect();
        for handle in &owned {
            self.abandon_mutex(handles, *handle);
        }
        owned
    }

    /// Increment a semaphore count, up to its limit.  `amount` is the number
    /// of counts to add (`ReleaseSemaphore`'s `lReleaseCount`); returns
    /// `false` if any count would exceed the limit, adding nothing.
    pub fn release_semaphore(&mut self, handles: &mut HandleTable, h: u64) -> bool {
        self.release_semaphore_n(handles, h, 1)
    }

    /// Increment a semaphore count by `amount`, up to its limit atomically.
    pub fn release_semaphore_n(&mut self, handles: &mut HandleTable, h: u64, amount: i32) -> bool {
        if amount <= 0 {
            return false;
        }
        if let Some(KernelObject::Semaphore { count, limit }) = handles.get_mut(h) {
            match count.checked_add(amount) {
                Some(new) if new <= *limit => {
                    *count = new;
                    return true;
                }
                _ => return false,
            }
        }
        false
    }

    /// Mark a thread object as signaled (terminated) without touching its
    /// stored exit code.
    pub fn signal_thread(&mut self, handles: &mut HandleTable, h: u64) -> bool {
        if let Some(KernelObject::Thread { terminated, .. }) = handles.get_mut(h) {
            *terminated = true;
            return true;
        }
        false
    }

    /// Mark a thread object as signaled with its exit code.
    pub fn signal_thread_with_exit_code(
        &mut self,
        handles: &mut HandleTable,
        h: u64,
        exit_code: u32,
    ) -> bool {
        if let Some(KernelObject::Thread {
            terminated,
            exit_code: stored,
            ..
        }) = handles.get_mut(h)
        {
            *terminated = true;
            *stored = exit_code;
            return true;
        }
        false
    }

    /// Mark every handle referring to thread `tid` as terminated.
    pub fn signal_thread_id(&mut self, handles: &mut HandleTable, tid: u32, exit_code: u32) {
        let hs: Vec<u64> = handles
            .iter()
            .filter(|(_, obj)| matches!(obj, KernelObject::Thread { id, .. } if *id == tid))
            .map(|(h, _)| h)
            .collect();
        for h in hs {
            self.signal_thread_with_exit_code(handles, h, exit_code);
        }
    }

    // ----- waits -----------------------------------------------------------

    /// Wait for a single object, **non-blocking**.  `timeout_ms == INFINITE`
    /// never blocks the host; an unsatisfied object yields
    /// [`WaitOutcome::Pending`] (or [`WaitOutcome::Timeout`] when
    /// `timeout_ms == 0`).
    pub fn wait_nonblocking(
        &mut self,
        handles: &mut HandleTable,
        h: u64,
        tid: u32,
        timeout_ms: u32,
    ) -> WaitOutcome {
        self.waits += 1;
        if !handles.get(h).is_some_and(KernelObject::waitable) {
            return WaitOutcome::Failed;
        }
        match Self::try_acquire(handles, h, tid) {
            Some(result) => {
                self.note_satisfied(result);
                WaitOutcome::Ready(result)
            }
            None if timeout_ms == 0 => {
                self.timeouts += 1;
                WaitOutcome::Timeout
            }
            None => WaitOutcome::Pending,
        }
    }

    /// Wait for a single object; returns a Win32 `WAIT_*` code.
    ///
    /// **No host blocking.**  Unsatisfied objects yield `WAIT_TIMEOUT`
    /// immediately; use [`Self::wait_nonblocking`] plus a scheduling request
    /// to implement true guest-thread blocking in the core.
    pub fn wait(&mut self, handles: &mut HandleTable, h: u64, tid: u32, timeout_ms: u32) -> u32 {
        match self.wait_nonblocking(handles, h, tid, timeout_ms) {
            WaitOutcome::Ready(result) => result,
            WaitOutcome::Failed => WAIT_FAILED,
            // `wait_nonblocking` already counted `Timeout`; count `Pending`
            // here since only this path maps it to `WAIT_TIMEOUT`.
            WaitOutcome::Timeout => WAIT_TIMEOUT,
            WaitOutcome::Pending => {
                self.timeouts += 1;
                WAIT_TIMEOUT
            }
        }
    }

    /// Non-blocking wait: returns immediately with `WAIT_TIMEOUT` if the
    /// object is not signaled.
    pub fn try_wait(&mut self, handles: &mut HandleTable, h: u64, tid: u32) -> u32 {
        self.wait(handles, h, tid, 0)
    }

    /// Wait for multiple objects, **non-blocking**; returns a Win32 `WAIT_*`
    /// code.  `wait_all == false` (`WAIT_ANY`) satisfies on the first signaled
    /// object (`WAIT_OBJECT_0 + n`); `wait_all == true` requires every object
    /// to be satisfiable, acquiring them atomically (`WAIT_OBJECT_0`).
    /// Abandoned mutexes add `WAIT_ABANDONED`.  Unsatisfied waits yield
    /// `WAIT_TIMEOUT`; no host blocking occurs.
    pub fn wait_multiple(
        &mut self,
        handles: &mut HandleTable,
        hs: &[u64],
        tid: u32,
        wait_all: bool,
        timeout_ms: u32,
    ) -> u32 {
        self.waits += 1;
        match self.wait_multiple_nonblocking(handles, hs, tid, wait_all, timeout_ms) {
            WaitMultiple::Ready(code) => {
                self.wakeups += 1;
                if result_is_abandoned(code) {
                    self.abandonments += 1;
                }
                code
            }
            WaitMultiple::Pending | WaitMultiple::Timeout => {
                self.timeouts += 1;
                WAIT_TIMEOUT
            }
            WaitMultiple::Failed => WAIT_FAILED,
        }
    }

    /// Non-blocking multi-object evaluation: acquires satisfied objects but
    /// never blocks the host.  Pure: no counters are updated.  Use this to
    /// decide whether to emit a scheduling request.
    pub fn wait_multiple_nonblocking(
        &mut self,
        handles: &mut HandleTable,
        hs: &[u64],
        tid: u32,
        wait_all: bool,
        timeout_ms: u32,
    ) -> WaitMultiple {
        if hs.is_empty() || hs.len() > MAXIMUM_WAIT_OBJECTS as usize {
            return WaitMultiple::Failed;
        }
        // Reject invalid / non-waitable handles up front (WAIT_FAILED).
        for &h in hs {
            if !handles.get(h).is_some_and(KernelObject::waitable) {
                return WaitMultiple::Failed;
            }
        }
        if wait_all {
            // All objects must be satisfiable; acquire atomically: trial on a
            // cloned table, commit only if every acquisition succeeds.
            let mut trial = handles.clone();
            let mut any_abandoned = false;
            for &h in hs {
                match Self::try_acquire(&mut trial, h, tid) {
                    Some(code) => any_abandoned |= result_is_abandoned(code),
                    None => {
                        return if timeout_ms == 0 {
                            WaitMultiple::Timeout
                        } else {
                            WaitMultiple::Pending
                        };
                    }
                }
            }
            *handles = trial; // commit atomically
            if any_abandoned {
                WaitMultiple::Ready(WAIT_ABANDONED)
            } else {
                WaitMultiple::Ready(WAIT_OBJECT_0)
            }
        } else {
            // WAIT_ANY: first satisfiable object wins.
            for (index, &h) in hs.iter().enumerate() {
                if let Some(code) = Self::try_acquire(handles, h, tid) {
                    let base = if result_is_abandoned(code) {
                        WAIT_ABANDONED
                    } else {
                        WAIT_OBJECT_0
                    };
                    return WaitMultiple::Ready(base + index as u32);
                }
            }
            if timeout_ms == 0 {
                WaitMultiple::Timeout
            } else {
                WaitMultiple::Pending
            }
        }
    }

    /// Pulse an event (`PulseEvent`): signal then immediately reset.
    ///
    /// Real `PulseEvent` is documented as unreliable — a waiter that does
    /// not re-evaluate during the brief signaled window misses the pulse.
    /// In this non-blocking model the observable end state is identical:
    /// with no waiter already consuming the signal, the event ends
    /// unsignaled for both auto- and manual-reset events.  Callers pair this
    /// with a `Notify` scheduling request so parked threads re-evaluate.
    pub fn pulse_event(handles: &mut HandleTable, h: u64) -> bool {
        if let Some(KernelObject::Event { signaled, .. }) = handles.get_mut(h) {
            *signaled = false;
            return true;
        }
        false
    }

    /// Non-consuming satisfiability check for one handle as seen by `tid`
    /// (wait-chain diagnostics).  Auto-reset events and semaphores are
    /// *not* consumed, mutexes are *not* acquired.
    #[must_use]
    pub fn peek_satisfied(handles: &HandleTable, h: u64, tid: u32) -> bool {
        match handles.get(h) {
            Some(KernelObject::Event { signaled, .. }) => *signaled,
            Some(KernelObject::Mutex { owner, .. }) => {
                *owner == 0 || *owner == tid || *owner == u32::MAX
            }
            Some(KernelObject::Semaphore { count, .. }) => *count > 0,
            Some(KernelObject::Thread { terminated, .. }) => *terminated,
            Some(KernelObject::Process { exit_code, .. }) => exit_code.is_some(),
            _ => false,
        }
    }

    /// Non-consuming satisfiability check for a handle set.  Implemented
    /// as a trial acquisition on a cloned table (discarded), so duplicate
    /// handles and auto-reset consumption are modelled exactly like a real
    /// wait, without mutating the live table.
    #[must_use]
    pub fn peek_wait_multiple(handles: &HandleTable, hs: &[u64], tid: u32, wait_all: bool) -> bool {
        if hs.is_empty() || hs.len() > MAXIMUM_WAIT_OBJECTS as usize {
            return false;
        }
        if hs
            .iter()
            .any(|&h| !handles.get(h).is_some_and(KernelObject::waitable))
        {
            return false;
        }
        let mut trial = handles.clone();
        if wait_all {
            hs.iter()
                .all(|&h| Self::try_acquire(&mut trial, h, tid).is_some())
        } else {
            hs.iter()
                .any(|&h| Self::try_acquire(&mut trial, h, tid).is_some())
        }
    }

    /// Snapshot one handle's wait-relevant state (diagnostics; no mutation).
    #[must_use]
    pub fn describe(handles: &HandleTable, h: u64) -> Option<HandleSnapshot> {
        Some(match handles.get(h)? {
            KernelObject::Event { signaled, manual } => HandleSnapshot::Event {
                signaled: *signaled,
                manual: *manual,
            },
            KernelObject::Mutex { owner, depth } => HandleSnapshot::Mutex {
                owner: *owner,
                depth: *depth,
                abandoned: *owner == u32::MAX,
            },
            KernelObject::Semaphore { count, limit } => HandleSnapshot::Semaphore {
                count: *count,
                limit: *limit,
            },
            KernelObject::Thread {
                id,
                terminated,
                exit_code,
            } => HandleSnapshot::Thread {
                id: *id,
                terminated: *terminated,
                exit_code: *exit_code,
            },
            KernelObject::Process { id, exit_code } => HandleSnapshot::Process {
                id: *id,
                exit_code: *exit_code,
            },
            KernelObject::File { name } => HandleSnapshot::File { name: name.clone() },
            KernelObject::RegistryKey { path } => HandleSnapshot::File { name: path.clone() },
        })
    }

    /// Counters for telemetry and tests.
    #[must_use]
    pub fn stats(&self) -> SyncStats {
        SyncStats {
            waits: self.waits,
            timeouts: self.timeouts,
            wakeups: self.wakeups,
            abandonments: self.abandonments,
        }
    }

    fn note_satisfied(&mut self, result: u32) {
        self.wakeups += 1;
        if result_is_abandoned(result) {
            self.abandonments += 1;
        }
    }

    /// Attempt to acquire a single object; `Some(WAIT_*)` on success.
    fn try_acquire(handles: &mut HandleTable, h: u64, tid: u32) -> Option<u32> {
        let object = handles.get_mut(h)?;
        match object {
            KernelObject::Event { signaled, manual } => {
                if *signaled {
                    if !*manual {
                        *signaled = false;
                    }
                    Some(WAIT_OBJECT_0)
                } else {
                    None
                }
            }
            KernelObject::Mutex { owner, depth } => {
                if *owner == u32::MAX {
                    *owner = tid;
                    *depth = 1;
                    Some(WAIT_ABANDONED)
                } else if *owner == 0 {
                    *owner = tid;
                    *depth = 1;
                    Some(WAIT_OBJECT_0)
                } else if *owner == tid {
                    *depth = depth.saturating_add(1);
                    Some(WAIT_OBJECT_0)
                } else {
                    None
                }
            }
            KernelObject::Semaphore { count, .. } => {
                if *count > 0 {
                    *count -= 1;
                    Some(WAIT_OBJECT_0)
                } else {
                    None
                }
            }
            KernelObject::Thread { terminated, .. } => {
                if *terminated {
                    Some(WAIT_OBJECT_0)
                } else {
                    None
                }
            }
            KernelObject::Process { exit_code, .. } => {
                if exit_code.is_some() {
                    Some(WAIT_OBJECT_0)
                } else {
                    None
                }
            }
            KernelObject::File { .. } | KernelObject::RegistryKey { .. } => Some(WAIT_FAILED),
        }
    }
}

/// Whether a WAIT_* result represents an abandoned mutex.
#[must_use]
pub fn result_is_abandoned(code: u32) -> bool {
    (WAIT_ABANDONED..WAIT_TIMEOUT).contains(&code)
}

/// Immutable snapshot of one kernel object's wait-relevant state, for
/// wait-chain diagnostics.  Produced by [`SyncManager::describe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandleSnapshot {
    /// Event state.
    Event {
        /// Signaled?
        signaled: bool,
        /// Manual-reset?
        manual: bool,
    },
    /// Mutex state (`owner == u32::MAX` means abandoned).
    Mutex {
        /// Owning thread id, 0 if free.
        owner: u32,
        /// Recursive depth.
        depth: u32,
        /// Owner thread died while holding it.
        abandoned: bool,
    },
    /// Semaphore state.
    Semaphore {
        /// Available counts.
        count: i32,
        /// Maximum counts.
        limit: i32,
    },
    /// Thread state.
    Thread {
        /// Thread id being waited on.
        id: u32,
        /// Terminated?
        terminated: bool,
        /// Exit code (`STILL_ACTIVE` while running).
        exit_code: u32,
    },
    /// Process state.
    Process {
        /// Process id.
        id: u32,
        /// Exit code once exited.
        exit_code: Option<u32>,
    },
    /// Non-waitable file object.
    File {
        /// Guest-visible name.
        name: String,
    },
}

impl HandleSnapshot {
    /// Short kind tag (`event`, `mutex`, `semaphore`, `thread`, `process`, `file`).
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Event { .. } => "event",
            Self::Mutex { .. } => "mutex",
            Self::Semaphore { .. } => "semaphore",
            Self::Thread { .. } => "thread",
            Self::Process { .. } => "process",
            Self::File { .. } => "file",
        }
    }

    /// Thread this object is waiting on, if it is a thread handle.
    #[must_use]
    pub const fn waited_thread(&self) -> Option<u32> {
        match self {
            Self::Thread { id, .. } => Some(*id),
            _ => None,
        }
    }
}

/// Result of a non-blocking multi-object evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitMultiple {
    /// Satisfied; payload is a Win32 `WAIT_*` code.
    Ready(u32),
    /// Not satisfied immediately; caller should block (no host blocking).
    Pending,
    /// `timeout_ms == 0` unsatisfied.
    Timeout,
    /// Invalid handle set / `WAIT_FAILED`.
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_event_stays_signaled() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
        assert!(sync.set_event(&mut handles, h));
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert!(sync.reset_event(&mut handles, h));
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
    }

    #[test]
    fn auto_event_consumes_signal() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Event {
            signaled: false,
            manual: false,
        });
        sync.set_event(&mut handles, h);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
        sync.set_event(&mut handles, h);
        assert_eq!(sync.try_wait(&mut handles, h, 2), WAIT_OBJECT_0);
    }

    #[test]
    fn recursive_mutex_and_abandonment() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Mutex { owner: 0, depth: 0 });
        assert_eq!(sync.wait(&mut handles, h, 1, 0), WAIT_OBJECT_0);
        assert_eq!(sync.wait(&mut handles, h, 1, 0), WAIT_OBJECT_0); // recursion
        assert_eq!(sync.wait(&mut handles, h, 2, 1), WAIT_TIMEOUT); // other thread
        assert!(sync.release_mutex(&mut handles, h, 1));
        assert_eq!(sync.wait(&mut handles, h, 2, 1), WAIT_TIMEOUT); // still owned
        assert!(sync.release_mutex(&mut handles, h, 1));
        assert_eq!(sync.wait(&mut handles, h, 2, 0), WAIT_OBJECT_0);
        assert!(sync.release_mutex(&mut handles, h, 2));
        assert!(sync.abandon_mutex(&mut handles, h));
        assert_eq!(sync.wait(&mut handles, h, 3, 0), WAIT_ABANDONED);
        assert_eq!(sync.stats().abandonments, 1);
        assert!(sync.release_mutex(&mut handles, h, 3));
    }

    #[test]
    fn semaphore_counts_and_limit() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Semaphore { count: 1, limit: 2 });
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
        assert!(sync.release_semaphore(&mut handles, h));
        assert!(sync.release_semaphore(&mut handles, h));
        assert!(!sync.release_semaphore(&mut handles, h));
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
    }

    #[test]
    fn timeouts_are_immediate_and_invalid_handles_fail() {
        // No host blocking: unsatisfied waits return immediately.
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::with_max_wait_ms(5);
        let h = handles.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        let file = handles.insert(KernelObject::File { name: "x".into() });
        assert_eq!(sync.wait(&mut handles, h, 1, INFINITE), WAIT_TIMEOUT);
        assert_eq!(sync.wait(&mut handles, h, 1, 20), WAIT_TIMEOUT);
        assert_eq!(sync.wait(&mut handles, 999, 1, 0), WAIT_FAILED);
        assert_eq!(sync.wait(&mut handles, file, 1, 0), WAIT_FAILED);
        assert_eq!(sync.stats().timeouts, 2);
        // wait_nonblocking distinguishes pending vs timeout
        assert_eq!(
            sync.wait_nonblocking(&mut handles, h, 1, INFINITE),
            WaitOutcome::Pending
        );
        assert_eq!(
            sync.wait_nonblocking(&mut handles, h, 1, 0),
            WaitOutcome::Timeout
        );
        assert_eq!(
            sync.wait_nonblocking(&mut handles, h, 1, 5),
            WaitOutcome::Pending
        );
    }

    #[test]
    fn thread_object_signals_on_termination() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Thread {
            id: 7,
            terminated: false,
            exit_code: crate::error_codes::STILL_ACTIVE,
        });
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
        assert!(sync.signal_thread(&mut handles, h));
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(
            sync.try_wait(&mut handles, h, 1),
            WAIT_OBJECT_0,
            "terminated thread stays signaled"
        );
    }

    // ----- WP1.5: multiple handles -----------------------------------------

    #[test]
    fn wait_any_returns_satisfied_index() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let a = handles.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        let b = handles.insert(KernelObject::Event {
            signaled: true,
            manual: true,
        });
        let c = handles.insert(KernelObject::Event {
            signaled: true,
            manual: true,
        });
        // first satisfied wins
        let r = sync.wait_multiple(&mut handles, &[a, b, c], 1, false, 0);
        assert_eq!(r, WAIT_OBJECT_0 + 1);
        // now b auto... b manual stays; removing b -> c at index 1
        let r = sync.wait_multiple(&mut handles, &[a, c], 1, false, 0);
        assert_eq!(r, WAIT_OBJECT_0 + 1);
        // none signaled
        let r = sync.wait_multiple(&mut handles, &[a], 1, false, 0);
        assert_eq!(r, WAIT_TIMEOUT);
    }

    #[test]
    fn wait_all_requires_every_object_and_acquires_atomically() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let a = handles.insert(KernelObject::Event {
            signaled: true,
            manual: true,
        });
        let b = handles.insert(KernelObject::Semaphore { count: 1, limit: 4 });
        // b has count -> all satisfiable
        let r = sync.wait_multiple(&mut handles, &[a, b], 1, true, 0);
        assert_eq!(r, WAIT_OBJECT_0);
        // semaphore consumed atomically
        if let Some(KernelObject::Semaphore { count, .. }) = handles.get(b) {
            assert_eq!(*count, 0);
        } else {
            panic!("semaphore missing");
        }
        // now b unsatisfied -> whole wait pending; `a` NOT consumed (atomicity)
        let r = sync.wait_multiple(&mut handles, &[a, b], 1, true, 0);
        assert_eq!(r, WAIT_TIMEOUT);
        // `a` is manual event still signaled; semaphore still 0
        if let Some(KernelObject::Event { signaled, .. }) = handles.get(a) {
            assert!(*signaled);
        }
    }

    #[test]
    fn wait_multiple_invalid_handles_fail() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let a = handles.insert(KernelObject::Event {
            signaled: true,
            manual: true,
        });
        assert_eq!(
            sync.wait_multiple(&mut handles, &[], 1, false, 0),
            WAIT_FAILED
        );
        assert_eq!(
            sync.wait_multiple(&mut handles, &[a, 999], 1, false, 0),
            WAIT_FAILED
        );
        let too_many: Vec<u64> = (0..=MAXIMUM_WAIT_OBJECTS).map(|_| a).collect();
        assert_eq!(
            sync.wait_multiple(&mut handles, &too_many, 1, false, 0),
            WAIT_FAILED
        );
    }

    #[test]
    fn wait_multiple_abandoned_mutex_reports_wait_abandoned() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let m = handles.insert(KernelObject::Mutex {
            owner: u32::MAX,
            depth: 0,
        });
        let e = handles.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        // WAIT_ANY with abandoned mutex at index 1
        let r = sync.wait_multiple(&mut handles, &[e, m], 7, false, 0);
        assert_eq!(r, WAIT_ABANDONED + 1);
        assert!(result_is_abandoned(r));
        // acquired despite abandonment
        if let Some(KernelObject::Mutex { owner, depth }) = handles.get(m) {
            assert_eq!(*owner, 7);
            assert_eq!(*depth, 1);
        }
        // abandoned-thread mutexes
        let m2 = handles.insert(KernelObject::Mutex { owner: 3, depth: 1 });
        let abandoned = sync.abandon_thread_mutexes(&mut handles, 3);
        assert_eq!(abandoned, vec![m2]);
        assert_eq!(sync.wait(&mut handles, m2, 9, 0), WAIT_ABANDONED);
    }

    // ----- WP1.5: events/mutex/semaphore interactions ----------------------

    #[test]
    fn semaphore_release_n_atomic_limit() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Semaphore { count: 1, limit: 3 });
        assert!(sync.release_semaphore_n(&mut handles, h, 2)); // 1 -> 3
        assert!(!sync.release_semaphore_n(&mut handles, h, 1)); // would exceed
        assert!(!sync.release_semaphore_n(&mut handles, h, 0));
        if let Some(KernelObject::Semaphore { count, .. }) = handles.get(h) {
            assert_eq!(*count, 3);
        }
        // drain
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
    }

    #[test]
    fn terminated_thread_signals_all_handles_to_it() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h1 = handles.insert(KernelObject::Thread {
            id: 5,
            terminated: false,
            exit_code: crate::error_codes::STILL_ACTIVE,
        });
        let h2 = handles.insert(KernelObject::Thread {
            id: 5,
            terminated: false,
            exit_code: crate::error_codes::STILL_ACTIVE,
        });
        sync.signal_thread_id(&mut handles, 5, 3);
        assert_eq!(sync.try_wait(&mut handles, h1, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, h2, 1), WAIT_OBJECT_0);
        if let Some(KernelObject::Thread { exit_code, .. }) = handles.get(h1) {
            assert_eq!(*exit_code, 3);
        }
    }

    // ----- WP1.5: sync timeouts --------------------------------------------

    #[test]
    fn sync_timeouts_are_nonblocking() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let event = handles.insert(KernelObject::Event {
            signaled: false,
            manual: false,
        });
        let mutex = handles.insert(KernelObject::Mutex { owner: 1, depth: 1 }); // owned by thread 1
        let sem = handles.insert(KernelObject::Semaphore { count: 0, limit: 1 });
        // thread 2 cannot acquire mutex owned by 1
        assert_eq!(sync.wait(&mut handles, mutex, 2, 10_000), WAIT_TIMEOUT);
        assert_eq!(sync.wait(&mut handles, sem, 2, 10_000), WAIT_TIMEOUT);
        assert_eq!(sync.wait(&mut handles, event, 2, 10_000), WAIT_TIMEOUT);
        // pending vs immediate-timeout
        assert_eq!(
            sync.wait_nonblocking(&mut handles, event, 2, 10_000),
            WaitOutcome::Pending
        );
        assert_eq!(
            sync.wait_nonblocking(&mut handles, event, 2, 0),
            WaitOutcome::Timeout
        );
        assert!(sync.stats().timeouts >= 3);
    }

    #[test]
    fn peek_is_non_consuming_and_describe_snapshots() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let auto = handles.insert(KernelObject::Event {
            signaled: true,
            manual: false,
        });
        let sem = handles.insert(KernelObject::Semaphore { count: 1, limit: 1 });
        let thread = handles.insert(KernelObject::Thread {
            id: 9,
            terminated: false,
            exit_code: crate::error_codes::STILL_ACTIVE,
        });
        assert!(SyncManager::peek_satisfied(&handles, auto, 1));
        assert!(SyncManager::peek_wait_multiple(
            &handles,
            &[auto, sem],
            1,
            true
        ));
        assert!(!SyncManager::peek_wait_multiple(
            &handles,
            &[auto, thread],
            1,
            true
        ));
        assert!(SyncManager::peek_wait_multiple(
            &handles,
            &[thread, sem],
            1,
            false
        ));
        // peeking consumed nothing
        assert_eq!(sync.try_wait(&mut handles, auto, 1), WAIT_OBJECT_0);
        assert_eq!(sync.try_wait(&mut handles, sem, 1), WAIT_OBJECT_0);
        // duplicate auto-event handles: peek_wait_multiple trial is exact
        let auto2 = handles.insert(KernelObject::Event {
            signaled: true,
            manual: false,
        });
        assert!(
            !SyncManager::peek_wait_multiple(&handles, &[auto2, auto2], 1, true),
            "one signal cannot satisfy a WAIT_ALL twice"
        );
        assert_eq!(
            SyncManager::describe(&handles, thread),
            Some(HandleSnapshot::Thread {
                id: 9,
                terminated: false,
                exit_code: crate::error_codes::STILL_ACTIVE,
            })
        );
        assert_eq!(SyncManager::describe(&handles, 999), None);
    }

    #[test]
    fn pulse_event_leaves_event_unsignaled() {
        let mut handles = HandleTable::new();
        let h = handles.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        assert!(SyncManager::pulse_event(&mut handles, h));
        let mut sync = SyncManager::new();
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
        let m = handles.insert(KernelObject::Mutex { owner: 0, depth: 0 });
        assert!(!SyncManager::pulse_event(&mut handles, m));
    }

    #[test]
    fn process_object_signals_on_exit() {
        let mut handles = HandleTable::new();
        let mut sync = SyncManager::new();
        let h = handles.insert(KernelObject::Process {
            id: 55,
            exit_code: None,
        });
        assert!(
            KernelObject::Process {
                id: 55,
                exit_code: None,
            }
            .waitable()
        );
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_TIMEOUT);
        if let Some(KernelObject::Process { exit_code, .. }) = handles.get_mut(h) {
            *exit_code = Some(17);
        }
        assert_eq!(sync.try_wait(&mut handles, h, 1), WAIT_OBJECT_0);
    }
}
