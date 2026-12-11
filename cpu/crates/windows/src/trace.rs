//! API tracing hooks for thread and wait transitions.
//!
//! Every thread/synchronization API emits a [`TraceEvent`].  Events are
//! appended to an in-memory log and forwarded to an optional hook installed
//! with [`Win32::set_trace_hook`](crate::Win32::set_trace_hook), so a core
//! can observe transitions without host blocking.

use crate::scheduling::WaitRequest;

/// A thread/wait transition observed by the Windows layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceEvent {
    /// `CreateThread` created a new guest thread.
    ThreadCreated {
        /// New thread id.
        thread_id: u32,
        /// Kernel handle of the new thread.
        handle: u64,
        /// Thread that called `CreateThread`.
        creator_thread_id: u32,
        /// Guest entry address.
        entry: u64,
        /// Guest parameter.
        parameter: u64,
        /// Requested stack size in bytes (0 = default).
        stack_size: u64,
        /// `CREATE_SUSPENDED` was requested.
        suspended: bool,
    },
    /// `SuspendThread` incremented a suspend count.
    ThreadSuspended {
        /// Thread id.
        thread_id: u32,
        /// Suspend count before the operation.
        previous_count: u32,
        /// Suspend count after the operation.
        suspend_count: u32,
    },
    /// `ResumeThread` decremented a suspend count.
    ThreadResumed {
        /// Thread id.
        thread_id: u32,
        /// Suspend count before the operation.
        previous_count: u32,
        /// Suspend count after the operation.
        suspend_count: u32,
    },
    /// `TerminateThread` forcibly terminated a thread.
    ThreadTerminated {
        /// Thread id.
        thread_id: u32,
        /// Exit code.
        exit_code: u32,
    },
    /// `ExitThread` / `ExitProcess`: a thread exited.
    ThreadExit {
        /// Thread id.
        thread_id: u32,
        /// Exit code.
        exit_code: u32,
    },
    /// A wait began.
    WaitStarted {
        /// Waiting thread id.
        thread_id: u32,
        /// Waitable handles.
        handles: Vec<u64>,
        /// `WAIT_ALL` vs `WAIT_ANY`.
        wait_all: bool,
        /// Timeout in milliseconds (`INFINITE` = `u32::MAX`).
        timeout_ms: u32,
    },
    /// A wait was satisfied immediately.
    WaitSatisfied {
        /// Waiting thread id.
        thread_id: u32,
        /// Win32 result (`WAIT_OBJECT_0 + n`, `WAIT_ABANDONED + n`, ...).
        result: u32,
        /// Satisfied handle index, when applicable.
        index: Option<usize>,
    },
    /// A wait could not be satisfied immediately; a scheduling request was
    /// emitted for the core.  No host blocking occurs.
    WaitBlocked {
        /// Wait request emitted for the core.
        request: WaitRequest,
    },
    /// A wait completed with `WAIT_TIMEOUT`.
    WaitTimedOut {
        /// Waiting thread id.
        thread_id: u32,
        /// Waitable handles.
        handles: Vec<u64>,
    },
    /// A wait completed with `WAIT_ABANDONED`.
    WaitAbandoned {
        /// Waiting thread id.
        thread_id: u32,
        /// Abandoned mutex handle.
        handle: u64,
        /// Handle index, when applicable.
        index: Option<usize>,
    },
    /// A wait failed (`WAIT_FAILED`, e.g. invalid handle).
    WaitFailed {
        /// Waiting thread id.
        thread_id: u32,
        /// Waitable handles.
        handles: Vec<u64>,
        /// `GetLastError`-style reason.
        last_error: u32,
    },
    /// A waitable object became signaled.
    ObjectSignaled {
        /// Handle.
        handle: u64,
        /// Object kind (`event`, `mutex`, `semaphore`, `thread`).
        kind: &'static str,
    },
    /// Guest PE TLS-directory callbacks are about to run for a thread
    /// (`DLL_THREAD_ATTACH` / `DLL_THREAD_DETACH`).
    GuestTlsCallbacks {
        /// Thread the callbacks belong to (0 = whole process).
        thread_id: u32,
        /// TLS reason (`TLS_REASON_*`).
        reason: u32,
        /// Guest callback addresses, in directory order.
        callbacks: Vec<u64>,
    },
    /// One TLS destruction callback fired for a non-zero value being
    /// destroyed (thread termination or `TlsFree`).
    TlsValueDestroyed {
        /// Thread whose value it was.
        thread_id: u32,
        /// TLS slot.
        slot: u32,
        /// Value that was destroyed.
        value: u64,
    },
    /// `SetThreadPriority` changed a thread's priority.
    ThreadPriorityChanged {
        /// Thread id.
        thread_id: u32,
        /// New priority (clamped `[-15, 15]`).
        priority: i32,
    },
    /// `QueueUserWorkItem` queued a guest callback.
    WorkItemQueued {
        /// Guest callback address.
        callback: u64,
        /// Guest parameter.
        parameter: u64,
        /// Queue flags.
        flags: u64,
    },
    /// A pending wait was expired by the host clock / core
    /// (`Win32::expire_pending_wait`): the guest thread's `WAIT_TIMEOUT`
    /// budget elapsed while parked.
    WaitExpired {
        /// Waiting thread id.
        thread_id: u32,
        /// Handles it was parked on.
        handles: Vec<u64>,
    },
    /// The guest process began clean shutdown.
    ProcessExiting {
        /// Final process exit code.
        exit_code: u32,
    },
}

/// Tracing hook invoked for every [`TraceEvent`].
pub struct TraceHook(pub Box<dyn FnMut(&TraceEvent) + Send>);

impl TraceHook {
    /// Wrap a closure as a hook.
    pub fn new<F: FnMut(&TraceEvent) + Send + 'static>(f: F) -> Self {
        Self(Box::new(f))
    }
}

impl std::fmt::Debug for TraceHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TraceHook(..)")
    }
}
