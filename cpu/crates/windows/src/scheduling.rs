//! Explicit scheduling requests produced for the CPU core to consume.
//!
//! The Windows compatibility layer never blocks the host.  Thread and
//! synchronization APIs record [`SchedulingRequest`]s that the core drains
//! with [`Win32::take_scheduling_requests`](crate::Win32::take_scheduling_requests)
//! and applies to its own scheduler (e.g. `nexarch-cpu`'s `GuestScheduler`).
//!
//! Nothing in this module runs guest code, sleeps a host thread, or waits on
//! a host primitive: it is a pure, ordered event stream.

use crate::error_codes::INFINITE;

/// A guest wait request emitted when a thread cannot be satisfied immediately.
///
/// The core should park `thread_id` until one of `handles` becomes signaled
/// (all of them, when `wait_all`), or `timeout_ms` elapses, then re-evaluate
/// the wait and resume the thread.  `timeout_ms == `[`INFINITE`] means no
/// timeout.  [`SchedulingRequest::Notify`] tells the core which handles
/// changed state so it can re-check pending waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitRequest {
    /// Thread that is parking.
    pub thread_id: u32,
    /// Waitable handles being waited on.
    pub handles: Vec<u64>,
    /// `true` for `WAIT_ALL`, `false` for `WAIT_ANY`.
    pub wait_all: bool,
    /// Timeout in milliseconds, or [`INFINITE`].
    pub timeout_ms: u32,
}

/// One explicit instruction for the core scheduler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchedulingRequest {
    /// A new guest thread was created.  The core should allocate its context
    /// (register file, stack, TLS view) and schedule it unless `suspended`.
    ThreadCreated {
        /// New thread id.
        thread_id: u32,
        /// Kernel handle of the new thread.
        handle: u64,
        /// Thread that called `CreateThread`.
        creator_thread_id: u32,
        /// Guest entry address (`lpStartAddress`).
        entry: u64,
        /// Guest parameter (`lpParameter`).
        parameter: u64,
        /// Requested stack size in bytes (`dwStackSize`; 0 means default).
        stack_size: u64,
        /// `CREATE_SUSPENDED` was requested; thread starts suspended.
        suspended: bool,
    },
    /// A thread's suspend count rose (`SuspendThread`); stop scheduling it
    /// while the count is nonzero.
    ThreadSuspended {
        /// Thread id.
        thread_id: u32,
        /// Suspend count after the operation.
        suspend_count: u32,
    },
    /// A thread's suspend count fell (`ResumeThread`); reschedule it when the
    /// count reaches zero.
    ThreadResumed {
        /// Thread id.
        thread_id: u32,
        /// Suspend count after the operation.
        suspend_count: u32,
    },
    /// A thread was forcibly terminated (`TerminateThread`); reclaim it.
    ThreadTerminated {
        /// Thread id.
        thread_id: u32,
        /// Exit code.
        exit_code: u32,
    },
    /// The current thread exited voluntarily (`ExitThread`); reclaim it and
    /// schedule another ready thread.
    ThreadExit {
        /// Thread id.
        thread_id: u32,
        /// Exit code.
        exit_code: u32,
    },
    /// A thread parks on a waitable-object set (`WaitForSingleObject` /
    /// `WaitForMultipleObjects`) that is not satisfied yet.  No host blocking
    /// occurs; the core decides when to re-evaluate and resume.
    Wait(WaitRequest),
    /// A waitable object changed state; re-evaluate pending waits on `handle`.
    Notify {
        /// Handle whose state changed.
        handle: u64,
    },
    /// A message was queued (`PostMessage`, `PostQuitMessage`, window
    /// destruction): wake threads parked in `GetMessage`.  The core resumes
    /// every parked waiter so it can re-check its filter.
    MessageQueued,
    /// The current thread asked to sleep (`Sleep`); reschedule after
    /// `duration_ms`.  `duration_ms == 0` is a yield in Win32; see
    /// [`SchedulingRequest::Yield`].
    Sleep {
        /// Thread id.
        thread_id: u32,
        /// Sleep duration in milliseconds.
        duration_ms: u64,
    },
    /// The current thread asked to yield (`Sleep(0)`); run other ready
    /// threads first.
    Yield {
        /// Thread id.
        thread_id: u32,
    },
    /// `QueueUserWorkItem` queued a guest callback for execution on a
    /// worker thread.  The core should run `callback` with `parameter`
    /// (as a fresh guest thread, or on its threadpool) without blocking
    /// the thread that queued it.
    WorkItemQueued {
        /// Guest callback address (`LPTHREAD_START_ROUTINE`).
        callback: u64,
        /// Guest parameter handed to the callback.
        parameter: u64,
        /// `QueueUserWorkItem` flags (`WT_*`); recorded, not acted on.
        flags: u64,
    },
    /// A child process created via `CreateProcess` reached an exit state
    /// (`TerminateProcess`, or the host completed it).  `process_id` is the
    /// child Win32 process id from `PROCESS_INFORMATION`.
    ChildProcessExited {
        /// Child process id.
        process_id: u32,
        /// Child exit code.
        exit_code: u32,
    },
    /// The guest process began clean shutdown (`ExitProcess` /
    /// `TerminateProcess` on itself): every thread is terminating and the
    /// exit code is final.  The core should stop stepping guest code.
    ProcessExiting {
        /// Process exit code.
        exit_code: u32,
    },
}

/// `INFINITE` re-exported for scheduling consumers.
pub const SCHEDULING_INFINITE: u32 = INFINITE;
