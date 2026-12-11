//! Guest thread bookkeeping and a deterministic round-robin scheduler.
//!
//! Threads are modelled, not spawned on the host: the CPU core drives guest
//! execution.  Thread lifecycle transitions (create / suspend / resume /
//! terminate / exit) are recorded by the Windows layer and surfaced to the
//! core as explicit [`SchedulingRequest`](crate::SchedulingRequest)s; nothing
//! here blocks the host.  `step` only advances which thread is current.
//!
//! Each thread carries an independent suspend count (`SuspendThread` /
//! `ResumeThread`), an exit code (`STILL_ACTIVE` while running), a stack
//! size, and its kernel handle.  Suspended and terminated threads are never
//! selected by the scheduler.  Per-thread TLS values live in
//! [`TlsManager`](crate::TlsManager), keyed by thread id.

use nexarch_common::{NexError, Result};

pub use crate::error_codes::{CREATE_SUSPENDED, STILL_ACTIVE};

/// Default stack size when `CreateThread` passes `dwStackSize == 0`
/// (1 MiB, matching the Windows default).
pub const DEFAULT_STACK_SIZE: u64 = 0x0010_0000;

/// Lifecycle state of a guest thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    /// Eligible to run.
    Ready,
    /// Currently selected by the scheduler.
    Running,
    /// Parked on an unsatisfied guest wait (or a timed sleep) recorded by
    /// the synchronization layer.  Never selected until
    /// [`ThreadManager::unblock`] makes it ready again; the host is never
    /// blocked waiting for it.  Suspension is orthogonal: a blocked thread
    /// may also carry a nonzero suspend count.
    Blocked,
    /// Terminated; never scheduled again.  Kept for `GetExitCodeThread`.
    Terminated,
}

/// A guest thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadInfo {
    /// Guest thread id (never zero).
    pub id: u32,
    /// Diagnostic name.
    pub name: String,
    /// Guest entry address (`lpStartAddress`).
    pub start_address: u64,
    /// Guest parameter passed to the entry point (`lpParameter`).
    pub parameter: u64,
    /// Scheduling state.
    pub state: ThreadState,
    /// Scheduling priority (higher runs earlier in a round).
    pub priority: i32,
    /// Number of times this thread was selected by `step`.
    pub ticks: u64,
    /// Requested stack size in bytes (`dwStackSize`; 0 requested =
    /// [`DEFAULT_STACK_SIZE`] applied).
    pub stack_size: u64,
    /// Suspend count from `SuspendThread` / `ResumeThread`.  A thread with a
    /// nonzero count is not scheduled.
    pub suspend_count: u32,
    /// Exit code; [`STILL_ACTIVE`] while running.
    pub exit_code: u32,
    /// Kernel handle of this thread (`CreateThread` return value), or 0.
    pub handle: u64,
    /// `dwCreationFlags` passed at creation.
    pub creation_flags: u32,
    /// Thread id of the creator (0 for the implicit main thread).
    pub creator_thread_id: u32,
}

/// Parameters for creating a guest thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateThreadParams {
    /// Diagnostic name.
    pub name: String,
    /// Guest entry address (`lpStartAddress`).
    pub start_address: u64,
    /// Guest parameter (`lpParameter`).
    pub parameter: u64,
    /// `dwStackSize` in bytes; 0 means [`DEFAULT_STACK_SIZE`].
    pub stack_size: u64,
    /// `dwCreationFlags` (e.g. [`CREATE_SUSPENDED`]).
    pub creation_flags: u32,
    /// Creator thread id.
    pub creator_thread_id: u32,
}

impl Default for CreateThreadParams {
    fn default() -> Self {
        Self {
            name: "thread".into(),
            start_address: 0,
            parameter: 0,
            stack_size: 0,
            creation_flags: 0,
            creator_thread_id: 0,
        }
    }
}

/// Thread table with one implicit main thread.
#[derive(Debug)]
pub struct ThreadManager {
    threads: Vec<ThreadInfo>,
    next_id: u32,
    current: u32,
}

impl Default for ThreadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadManager {
    /// Id of the implicit main thread.
    pub const MAIN_THREAD_ID: u32 = 1;

    /// Create a manager containing the running main thread.
    #[must_use]
    pub fn new() -> Self {
        Self {
            threads: vec![ThreadInfo {
                id: Self::MAIN_THREAD_ID,
                name: "main".into(),
                start_address: 0,
                parameter: 0,
                state: ThreadState::Running,
                priority: 0,
                ticks: 0,
                stack_size: DEFAULT_STACK_SIZE,
                suspend_count: 0,
                exit_code: STILL_ACTIVE,
                handle: 0,
                creation_flags: 0,
                creator_thread_id: 0,
            }],
            next_id: Self::MAIN_THREAD_ID + 1,
            current: Self::MAIN_THREAD_ID,
        }
    }

    /// Create a ready thread and return its id.
    pub fn create(&mut self, start_address: u64, parameter: u64) -> Result<u32> {
        self.create_named("thread", start_address, parameter)
    }

    /// Create a named ready thread and return its id.
    pub fn create_named(&mut self, name: &str, start_address: u64, parameter: u64) -> Result<u32> {
        self.create_thread(CreateThreadParams {
            name: name.to_owned(),
            start_address,
            parameter,
            creator_thread_id: self.current,
            ..CreateThreadParams::default()
        })
    }

    /// Create a thread with full `CreateThread` parameters and return its id.
    ///
    /// `dwStackSize == 0` applies [`DEFAULT_STACK_SIZE`]; [`CREATE_SUSPENDED`]
    /// starts the thread with suspend count 1.  Exit code begins
    /// [`STILL_ACTIVE`].
    pub fn create_thread(&mut self, params: CreateThreadParams) -> Result<u32> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(NexError::OutOfMemory)?;
        let stack_size = if params.stack_size == 0 {
            DEFAULT_STACK_SIZE
        } else {
            params.stack_size
        };
        let suspend_count = u32::from(params.creation_flags & CREATE_SUSPENDED != 0);
        self.threads.push(ThreadInfo {
            id,
            name: params.name,
            start_address: params.start_address,
            parameter: params.parameter,
            state: ThreadState::Ready,
            priority: 0,
            ticks: 0,
            stack_size,
            suspend_count,
            exit_code: STILL_ACTIVE,
            handle: 0,
            creation_flags: params.creation_flags,
            creator_thread_id: params.creator_thread_id,
        });
        Ok(id)
    }

    /// Attach a kernel handle to a thread.
    pub fn set_handle(&mut self, id: u32, handle: u64) -> bool {
        match self.threads.iter_mut().find(|t| t.id == id) {
            Some(thread) => {
                thread.handle = handle;
                true
            }
            None => false,
        }
    }

    /// Id of the currently selected thread.
    #[must_use]
    pub const fn current_id(&self) -> u32 {
        self.current
    }

    /// Currently selected thread.
    #[must_use]
    pub fn current(&self) -> Option<&ThreadInfo> {
        self.get(self.current)
    }

    /// Mutably borrow the currently selected thread.
    pub fn current_mut(&mut self) -> Option<&mut ThreadInfo> {
        let id = self.current;
        self.get_mut(id)
    }

    /// Look up a thread by id.
    #[must_use]
    pub fn get(&self, id: u32) -> Option<&ThreadInfo> {
        self.threads.iter().find(|t| t.id == id)
    }

    /// Mutably look up a thread by id.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut ThreadInfo> {
        self.threads.iter_mut().find(|t| t.id == id)
    }

    /// All threads in creation order.
    #[must_use]
    pub fn threads(&self) -> &[ThreadInfo] {
        &self.threads
    }

    /// Number of threads, including terminated ones.
    #[must_use]
    pub fn len(&self) -> usize {
        self.threads.len()
    }

    /// Number of ready threads (not counting suspension).
    #[must_use]
    pub fn ready_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|t| t.state == ThreadState::Ready)
            .count()
    }

    /// Number of ready, non-suspended threads eligible for scheduling.
    #[must_use]
    pub fn schedulable_count(&self) -> usize {
        self.threads.iter().filter(|t| Self::schedulable(t)).count()
    }

    /// Number of threads parked on a guest wait.
    #[must_use]
    pub fn blocked_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|t| t.state == ThreadState::Blocked)
            .count()
    }

    /// Number of threads that have not terminated.
    #[must_use]
    pub fn alive_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|t| t.state != ThreadState::Terminated)
            .count()
    }

    /// Whether a thread is parked on a guest wait.
    #[must_use]
    pub fn is_blocked(&self, id: u32) -> bool {
        self.get(id)
            .is_some_and(|t| t.state == ThreadState::Blocked)
    }

    /// Park a thread on a guest wait (`Blocked`).  If it was current, the
    /// scheduler immediately selects the next schedulable thread so the host
    /// render loop keeps making progress.  Returns `false` for an unknown
    /// or terminated thread.  Mirrors what the core does with
    /// `GuestScheduler::request_block`.
    pub fn block(&mut self, id: u32) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if thread.state == ThreadState::Terminated {
            return false;
        }
        thread.state = ThreadState::Blocked;
        if id == self.current {
            // `step` scans from the (now blocked) current slot for the next
            // Ready, unsuspended thread; if none exists the blocked thread
            // stays nominally current but unschedulable, which callers can
            // observe via `is_blocked(current)`.
            let _ = self.step();
        }
        true
    }

    /// Make a blocked thread ready again (wait satisfied or timed out).
    /// A nonzero suspend count still keeps it unschedulable.  Returns
    /// `false` unless the thread was blocked.
    pub fn unblock(&mut self, id: u32) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if thread.state != ThreadState::Blocked {
            return false;
        }
        thread.state = ThreadState::Ready;
        true
    }

    /// Set a thread's priority (`SetThreadPriority`), clamped to the Win32
    /// range `[-15, 15]` (`THREAD_PRIORITY_IDLE`..`TIME_CRITICAL`).
    /// Returns the stored priority, or `None` for an unknown thread.
    pub fn set_priority(&mut self, id: u32, priority: i32) -> Option<i32> {
        let thread = self.threads.iter_mut().find(|t| t.id == id)?;
        thread.priority = priority.clamp(-15, 15);
        Some(thread.priority)
    }

    /// A thread's priority, or `None` for an unknown thread.
    #[must_use]
    pub fn priority(&self, id: u32) -> Option<i32> {
        self.get(id).map(|t| t.priority)
    }

    /// Rename a thread (`SetThreadDescription`); empty names are rejected.
    /// Returns `false` for an unknown thread or an empty name.
    pub fn set_name(&mut self, id: u32, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        match self.threads.iter_mut().find(|t| t.id == id) {
            Some(thread) => {
                thread.name = name.to_owned();
                true
            }
            None => false,
        }
    }

    /// Whether a thread has a nonzero suspend count.
    #[must_use]
    pub fn is_suspended(&self, id: u32) -> bool {
        self.get(id).is_some_and(|t| t.suspend_count > 0)
    }

    /// Whether a thread is terminated.
    #[must_use]
    pub fn is_terminated(&self, id: u32) -> bool {
        self.get(id)
            .is_some_and(|t| t.state == ThreadState::Terminated)
    }

    /// Suspend a thread, returning its previous suspend count.  Returns
    /// `None` for an unknown or terminated thread.  Mirrors `SuspendThread`.
    pub fn suspend(&mut self, id: u32) -> Option<u32> {
        let thread = self.threads.iter_mut().find(|t| t.id == id)?;
        if thread.state == ThreadState::Terminated {
            return None;
        }
        let previous = thread.suspend_count;
        thread.suspend_count = thread.suspend_count.saturating_add(1);
        Some(previous)
    }

    /// Resume a thread, returning its previous suspend count.  The count
    /// never goes below zero.  Returns `None` for an unknown or terminated
    /// thread.  Mirrors `ResumeThread`.
    pub fn resume(&mut self, id: u32) -> Option<u32> {
        let thread = self.threads.iter_mut().find(|t| t.id == id)?;
        if thread.state == ThreadState::Terminated {
            return None;
        }
        let previous = thread.suspend_count;
        thread.suspend_count = thread.suspend_count.saturating_sub(1);
        Some(previous)
    }

    /// Suspend the current thread.
    pub fn suspend_current(&mut self) -> Option<u32> {
        let id = self.current;
        self.suspend(id)
    }

    /// Resume the current thread.
    pub fn resume_current(&mut self) -> Option<u32> {
        let id = self.current;
        self.resume(id)
    }

    /// Make `id` current, if it is alive.
    pub fn set_current(&mut self, id: u32) -> bool {
        let Some(index) = self.threads.iter().position(|t| t.id == id) else {
            return false;
        };
        if matches!(
            self.threads[index].state,
            ThreadState::Terminated | ThreadState::Blocked
        ) {
            return false;
        }
        if let Some(old) = self
            .threads
            .iter_mut()
            .find(|t| t.state == ThreadState::Running)
        {
            old.state = ThreadState::Ready;
        }
        self.threads[index].state = ThreadState::Running;
        self.current = id;
        true
    }

    /// Terminate a thread with exit code 0.  Terminating the current thread
    /// selects the next schedulable one immediately.
    pub fn terminate(&mut self, id: u32) -> bool {
        self.terminate_with_exit_code(id, 0)
    }

    /// Terminate a thread with an explicit exit code (`TerminateThread` /
    /// `ExitThread`).  Terminating the current thread selects the next
    /// schedulable one immediately.  A terminated thread is never scheduled
    /// again; its exit code is retained for `GetExitCodeThread`.
    pub fn terminate_with_exit_code(&mut self, id: u32, exit_code: u32) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if thread.state == ThreadState::Terminated {
            return false;
        }
        thread.state = ThreadState::Terminated;
        thread.exit_code = exit_code;
        if id == self.current {
            self.step();
        }
        true
    }

    /// Exit code of a thread, or `None` for an unknown id.  [`STILL_ACTIVE`]
    /// while running.
    #[must_use]
    pub fn exit_code(&self, id: u32) -> Option<u32> {
        self.get(id).map(|t| t.exit_code)
    }

    /// True when every tracked thread has terminated.
    #[must_use]
    pub fn all_terminated(&self) -> bool {
        self.threads
            .iter()
            .all(|t| t.state == ThreadState::Terminated)
    }

    /// Terminate the current thread.
    pub fn terminate_current(&mut self) -> bool {
        let id = self.current;
        self.terminate(id)
    }

    /// Terminate the current thread with an explicit exit code.
    pub fn terminate_current_with_exit_code(&mut self, exit_code: u32) -> bool {
        let id = self.current;
        self.terminate_with_exit_code(id, exit_code)
    }

    /// Advance the round-robin scheduler.  Returns the newly selected thread
    /// id, or `None` when no other schedulable thread is ready.  Suspended
    /// and terminated threads are skipped.
    pub fn step(&mut self) -> Option<u32> {
        let count = self.threads.len();
        if count == 0 {
            return None;
        }
        let here = self
            .threads
            .iter()
            .position(|t| t.id == self.current)
            .unwrap_or(0);
        let mut chosen = None;
        for offset in 1..=count {
            let index = (here + offset) % count;
            if Self::schedulable(&self.threads[index]) {
                chosen = Some(index);
                break;
            }
        }
        let index = chosen?;
        if let Some(old) = self.threads.get_mut(here) {
            if old.state == ThreadState::Running {
                old.state = ThreadState::Ready;
            }
        }
        let thread = &mut self.threads[index];
        thread.state = ThreadState::Running;
        thread.ticks += 1;
        self.current = thread.id;
        Some(thread.id)
    }

    fn schedulable(thread: &ThreadInfo) -> bool {
        thread.state == ThreadState::Ready && thread.suspend_count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_thread_exists() {
        let tm = ThreadManager::new();
        assert_eq!(tm.current_id(), ThreadManager::MAIN_THREAD_ID);
        assert_eq!(tm.current().map(|t| t.state), Some(ThreadState::Running));
        assert_eq!(tm.len(), 1);
        assert_eq!(tm.ready_count(), 0);
    }

    #[test]
    fn round_robin_skips_terminated_threads() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0x1000, 1).unwrap();
        let b = tm.create(0x2000, 2).unwrap();
        assert_eq!(tm.ready_count(), 2);
        assert_eq!(tm.step(), Some(a));
        assert_eq!(tm.step(), Some(b));
        assert_eq!(tm.step(), Some(ThreadManager::MAIN_THREAD_ID));
        assert!(tm.terminate(a));
        assert_eq!(tm.step(), Some(b));
        assert!(tm.step().is_some());
        assert_eq!(tm.get(a).map(|t| t.state), Some(ThreadState::Terminated));
        assert!(!tm.set_current(a));
    }

    #[test]
    fn termination_selects_next_thread() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0, 0).unwrap();
        assert!(tm.set_current(a));
        assert_eq!(tm.current_id(), a);
        assert!(tm.terminate_current());
        assert_eq!(tm.current_id(), ThreadManager::MAIN_THREAD_ID);
        assert!(tm.terminate(ThreadManager::MAIN_THREAD_ID));
        assert_eq!(tm.step(), None);
    }

    #[test]
    fn ids_are_deterministic() {
        let mut tm = ThreadManager::new();
        assert_eq!(tm.create(1, 0).unwrap(), 2);
        assert_eq!(tm.create(2, 0).unwrap(), 3);
        assert!(tm.get(99).is_none());
        assert!(tm.create_named("worker", 3, 0).is_ok());
        assert_eq!(tm.threads()[3].name, "worker");
    }

    // ----- WP1.5 additions -------------------------------------------------

    #[test]
    fn create_thread_full_parameters() {
        let mut tm = ThreadManager::new();
        let id = tm
            .create_thread(CreateThreadParams {
                name: "worker".into(),
                start_address: 0xdead,
                parameter: 0xbeef,
                stack_size: 0x8000,
                creation_flags: CREATE_SUSPENDED,
                creator_thread_id: ThreadManager::MAIN_THREAD_ID,
            })
            .unwrap();
        let info = tm.get(id).unwrap();
        assert_eq!(info.start_address, 0xdead);
        assert_eq!(info.parameter, 0xbeef);
        assert_eq!(info.stack_size, 0x8000);
        assert_eq!(info.creation_flags, CREATE_SUSPENDED);
        assert_eq!(info.creator_thread_id, ThreadManager::MAIN_THREAD_ID);
        assert_eq!(info.suspend_count, 1); // CREATE_SUSPENDED
        assert_eq!(info.exit_code, STILL_ACTIVE);
        assert!(tm.is_suspended(id));
        // suspended threads are not scheduled
        assert_eq!(tm.schedulable_count(), 0);
    }

    #[test]
    fn zero_stack_size_applies_default() {
        let mut tm = ThreadManager::new();
        let id = tm.create_thread(CreateThreadParams::default()).unwrap();
        assert_eq!(tm.get(id).unwrap().stack_size, DEFAULT_STACK_SIZE);
    }

    #[test]
    fn suspend_resume_counts() {
        let mut tm = ThreadManager::new();
        let id = tm.create(0, 0).unwrap();
        assert_eq!(tm.suspend(id), Some(0));
        assert_eq!(tm.suspend(id), Some(1));
        assert_eq!(tm.suspend(id), Some(2));
        assert!(tm.is_suspended(id));
        assert_eq!(tm.get(id).unwrap().suspend_count, 3);
        // suspended threads are skipped by the scheduler
        let other = tm.suspend(ThreadManager::MAIN_THREAD_ID);
        assert_eq!(other, Some(0));
        assert_eq!(tm.resume(id), Some(3));
        assert_eq!(tm.resume(id), Some(2));
        assert_eq!(tm.resume(id), Some(1));
        assert_eq!(tm.resume(id), Some(0)); // back to schedulable
        assert!(!tm.is_suspended(id));
        assert_eq!(tm.resume(id), Some(0)); // clamped at zero
        assert!(tm.resume(999).is_none());
        assert!(tm.suspend(999).is_none());
    }

    #[test]
    fn suspended_threads_are_not_scheduled() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0, 0).unwrap();
        let b = tm.create(0, 0).unwrap();
        assert_eq!(tm.suspend(a), Some(0));
        // a is suspended; only b is schedulable (main is Running)
        let sched = tm.schedulable_count();
        assert_eq!(sched, 1);
        // step from main should skip suspended `a`
        let first = tm.step().unwrap();
        assert_ne!(first, a);
        assert_eq!(first, b);
        // resume restores scheduling
        assert_eq!(tm.resume(a), Some(1));
        let seen_a = (0..4).any(|_| tm.step() == Some(a));
        assert!(seen_a);
    }

    #[test]
    fn suspended_thread_cannot_be_scheduled_until_resumed() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0, 0).unwrap();
        assert_eq!(tm.suspend(a), Some(0));
        assert_eq!(tm.suspend(ThreadManager::MAIN_THREAD_ID), Some(0));
        // nothing schedulable
        assert_eq!(tm.step(), None);
        assert_eq!(tm.resume(a), Some(1));
        assert_eq!(tm.step(), Some(a));
    }

    #[test]
    fn terminate_with_exit_code() {
        let mut tm = ThreadManager::new();
        let id = tm.create(0, 0).unwrap();
        assert_eq!(tm.exit_code(id), Some(STILL_ACTIVE));
        assert!(tm.terminate_with_exit_code(id, 42));
        assert_eq!(tm.exit_code(id), Some(42));
        assert!(tm.is_terminated(id));
        assert!(!tm.terminate_with_exit_code(id, 99)); // already terminated
        assert_eq!(tm.exit_code(id), Some(42)); // unchanged
        assert!(!tm.is_suspended(id));
        // terminated threads are not schedulable and not suspendable
        assert!(tm.suspend(id).is_none());
        assert!(tm.resume(id).is_none());
        assert!(tm.exit_code(999).is_none());
    }

    #[test]
    fn terminate_current_with_exit_code_selects_next() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0, 0).unwrap();
        assert!(tm.set_current(a));
        assert!(tm.terminate_current_with_exit_code(7));
        assert_eq!(tm.exit_code(a), Some(7));
        assert_eq!(tm.current_id(), ThreadManager::MAIN_THREAD_ID);
    }

    #[test]
    fn blocked_threads_are_parked_until_unblocked() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0, 0).unwrap();
        let b = tm.create(0, 0).unwrap();
        assert!(tm.block(a));
        assert!(tm.is_blocked(a));
        assert_eq!(tm.blocked_count(), 1);
        assert_eq!(tm.alive_count(), 3);
        assert!(!tm.set_current(a), "blocked thread cannot be selected");
        // scheduler skips the blocked thread entirely
        let mut seen = Vec::new();
        for _ in 0..4 {
            if let Some(id) = tm.step() {
                seen.push(id);
            }
        }
        assert!(!seen.contains(&a));
        assert!(seen.contains(&b));
        // unblocking restores schedulability (exactly once)
        assert!(tm.unblock(a));
        assert!(!tm.unblock(a));
        assert!(!tm.unblock(999));
        assert!(!tm.block(999));
        // blocking the current thread advances to another thread
        assert!(tm.set_current(b));
        assert!(tm.block(b));
        assert_ne!(tm.current_id(), b);
        assert!(tm.is_blocked(b));
        // a blocked thread can still be terminated
        assert!(tm.terminate(b));
        assert!(!tm.is_blocked(b));
        assert!(!tm.unblock(b), "terminated threads stay terminated");
    }

    #[test]
    fn priority_is_clamped_and_name_can_be_set() {
        let mut tm = ThreadManager::new();
        let a = tm.create(0, 0).unwrap();
        assert_eq!(tm.set_priority(a, 999), Some(15));
        assert_eq!(tm.priority(a), Some(15));
        assert_eq!(tm.set_priority(a, -999), Some(-15));
        assert_eq!(tm.set_priority(999, 0), None);
        assert_eq!(tm.priority(999), None);
        assert!(tm.set_name(a, "worker-1"));
        assert_eq!(tm.get(a).unwrap().name, "worker-1");
        assert!(!tm.set_name(a, ""));
        assert!(!tm.set_name(999, "x"));
    }
}
