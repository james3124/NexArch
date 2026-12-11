//! WP1.5 — Windows thread + synchronization side integration tests.
//!
//! Two guest threads, suspension, termination, TLS isolation, sync timeouts,
//! explicit scheduling requests, API tracing, and callback re-entry.

#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::assert_is_empty)]
#![allow(clippy::unreadable_literal)]

use std::sync::{Arc, Mutex};

use nexarch_common::{GuestMemory, Protect};
use nexarch_windows::{
    ApiFn, CREATE_SUSPENDED, FALSE, MAXIMUM_WAIT_OBJECTS, STILL_ACTIVE, SchedulingRequest,
    TLS_OUT_OF_INDEXES, TRUE, TraceEvent, TraceHook, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT, Win32,
};

const ENTRY_A: u64 = 0x1000;
const ENTRY_B: u64 = 0x2000;
const PARAM_A: u64 = 0xcafe;
const PARAM_B: u64 = 0xbeef;

fn new_win32() -> Win32 {
    Win32::new()
}

/// Spawn a second guest thread via `CreateThread`, returning `(handle, tid)`.
fn spawn_second_thread(
    w: &mut Win32,
    entry: u64,
    parameter: u64,
    stack_size: u64,
    flags: u64,
) -> (u64, u32) {
    let handle = w.call(
        ApiFn::CreateThread,
        &[0, stack_size, entry, parameter, flags, 0],
    );
    assert_ne!(handle, 0, "CreateThread returned NULL");
    let tid = match w.handles.get(handle) {
        Some(nexarch_windows::KernelObject::Thread { id, .. }) => *id,
        other => panic!("not a thread handle: {other:?}"),
    };
    (handle, tid)
}

// ----- CreateThread ---------------------------------------------------------

#[test]
fn create_thread_passes_parameters_stack_entry_and_handle() {
    let mut w = new_win32();
    let handle = w.call(ApiFn::CreateThread, &[0, 0x8000, ENTRY_A, PARAM_A, 0, 0]);
    assert_ne!(handle, 0);
    let tid = match w.handles.get(handle).unwrap() {
        nexarch_windows::KernelObject::Thread {
            id,
            terminated,
            exit_code,
        } => {
            assert!(!terminated);
            assert_eq!(*exit_code, STILL_ACTIVE);
            *id
        }
        _ => panic!(),
    };
    let info = w.threads.get(tid).unwrap();
    assert_eq!(info.start_address, ENTRY_A, "lpStartAddress");
    assert_eq!(info.parameter, PARAM_A, "lpParameter");
    assert_eq!(info.stack_size, 0x8000, "dwStackSize");
    assert_eq!(info.handle, handle, "kernel handle attached");
    assert_eq!(info.exit_code, STILL_ACTIVE);
    assert_eq!(w.threads.len(), 2, "main + one created");
}

#[test]
fn create_thread_writes_thread_id_and_applies_default_stack() {
    let mut w = new_win32();
    // reserve scratch for lpThreadId
    w.memory.reserve(0x0030_0000, 0x1000).unwrap();
    w.memory
        .commit(0x0030_0000, 0x1000, Protect::ReadWrite)
        .unwrap();
    let id_ptr = 0x0030_0000u64;
    let handle = w.call(ApiFn::CreateThread, &[0, 0, ENTRY_A, 0, 0, id_ptr]);
    assert_ne!(handle, 0);
    let written = w.memory.read_u32(id_ptr).unwrap();
    let tid = match w.handles.get(handle).unwrap() {
        nexarch_windows::KernelObject::Thread { id, .. } => *id,
        _ => panic!(),
    };
    assert_eq!(written, tid, "lpThreadId out-param");
    // dwStackSize == 0 -> default
    assert_eq!(
        w.threads.get(tid).unwrap().stack_size,
        nexarch_windows::DEFAULT_STACK_SIZE
    );
}

#[test]
fn create_thread_create_suspended() {
    let mut w = new_win32();
    let (handle, tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, CREATE_SUSPENDED as u64);
    assert_ne!(handle, 0);
    assert!(w.threads.is_suspended(tid));
    assert_eq!(w.threads.get(tid).unwrap().suspend_count, 1);
    // not schedulable while suspended
    let mut w2 = w;
    assert!(w2.threads.schedulable_count() <= 1);
    // resume makes it schedulable
    assert_eq!(w2.call(ApiFn::ResumeThread, &[handle]), 1);
    assert!(!w2.threads.is_suspended(tid));
}

// ----- two guest threads + scheduling --------------------------------------

#[test]
fn two_guest_threads_scheduling_requests_and_isolated_state() {
    let mut w = new_win32();
    let (handle_a, tid_a) = spawn_second_thread(&mut w, ENTRY_A, PARAM_A, 0x1000, 0);
    let (handle_b, tid_b) = spawn_second_thread(&mut w, ENTRY_B, PARAM_B, 0x2000, 0);
    assert_ne!(tid_a, tid_b);
    assert_ne!(handle_a, handle_b);

    // scheduling request emitted for each created thread
    let reqs = w.take_scheduling_requests();
    let created: Vec<_> = reqs
        .iter()
        .filter_map(|r| match r {
            SchedulingRequest::ThreadCreated {
                thread_id,
                entry,
                parameter,
                stack_size,
                suspended,
                ..
            } => Some((*thread_id, *entry, *parameter, *stack_size, *suspended)),
            _ => None,
        })
        .collect();
    assert_eq!(created.len(), 2);
    assert!(created.contains(&(tid_a, ENTRY_A, PARAM_A, 0x1000, false)));
    assert!(created.contains(&(tid_b, ENTRY_B, PARAM_B, 0x2000, false)));
    // drained
    assert!(w.take_scheduling_requests().is_empty());

    // independent scheduling: round robin across two guest threads + main
    let mut seen = Vec::new();
    for _ in 0..8 {
        if let Some(id) = w.threads.step() {
            seen.push(id);
        }
    }
    assert!(seen.contains(&tid_a));
    assert!(seen.contains(&tid_b));
    assert!(seen.contains(&nexarch_windows::ThreadManager::MAIN_THREAD_ID));
}

#[test]
fn two_guest_threads_switch_current_and_keep_tls_apart() {
    let mut w = new_win32();
    let (_ha, tid_a) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    let (_hb, tid_b) = spawn_second_thread(&mut w, ENTRY_B, 0, 0, 0);

    // TLS slot allocated once (process-wide)
    let slot = w.call(ApiFn::TlsAlloc, &[]) as u32;
    assert_ne!(slot, TLS_OUT_OF_INDEXES);

    // main thread (1) sets its own value
    w.call(ApiFn::TlsSetValue, &[slot as u64, 0x1111]);
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0x1111);

    // thread A sets its own value
    assert!(w.threads.set_current(tid_a));
    assert_eq!(
        w.call(ApiFn::TlsGetValue, &[slot as u64]),
        0,
        "fresh thread sees 0"
    );
    w.call(ApiFn::TlsSetValue, &[slot as u64, 0xaaaa]);
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0xaaaa);

    // thread B sees neither main's nor A's value
    assert!(w.threads.set_current(tid_b));
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0);
    w.call(ApiFn::TlsSetValue, &[slot as u64, 0xbbbb]);
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0xbbbb);

    // A still has its own value; main unaffected
    assert!(w.threads.set_current(tid_a));
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0xaaaa);
    assert!(
        w.threads
            .set_current(nexarch_windows::ThreadManager::MAIN_THREAD_ID)
    );
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0x1111);

    // TlsFree clears and invalidates the slot everywhere
    assert_eq!(w.call(ApiFn::TlsFree, &[slot as u64]), TRUE);
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0);
    assert_eq!(w.call(ApiFn::TlsFree, &[slot as u64]), FALSE, "double free");
    assert_eq!(
        w.call(ApiFn::TlsSetValue, &[slot as u64, 1]),
        FALSE,
        "set on free slot"
    );
    assert_eq!(w.call(ApiFn::TlsAlloc, &[]), slot as u64, "slot reused");
}

// ----- suspension -----------------------------------------------------------

#[test]
fn suspend_resume_counts_across_two_threads() {
    let mut w = new_win32();
    let (handle, tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    let _ = w.take_scheduling_requests();

    // first suspend returns previous count 0
    assert_eq!(w.call(ApiFn::SuspendThread, &[handle]), 0);
    assert!(w.threads.is_suspended(tid));
    // second suspend returns previous count 1
    assert_eq!(w.call(ApiFn::SuspendThread, &[handle]), 1);
    assert_eq!(w.threads.get(tid).unwrap().suspend_count, 2);

    // scheduling requests emitted
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::ThreadSuspended { thread_id, suspend_count } if *thread_id == tid && *suspend_count == 1)));
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::ThreadSuspended { thread_id, suspend_count } if *thread_id == tid && *suspend_count == 2)));

    // suspended thread is not scheduled
    let mut tm_saw = Vec::new();
    for _ in 0..6 {
        if let Some(id) = w.threads.step() {
            tm_saw.push(id);
        }
    }
    assert!(!tm_saw.contains(&tid));

    // resume returns previous counts
    assert_eq!(w.call(ApiFn::ResumeThread, &[handle]), 2);
    assert!(w.threads.is_suspended(tid));
    assert_eq!(w.call(ApiFn::ResumeThread, &[handle]), 1);
    assert!(!w.threads.is_suspended(tid));
    // resume on non-suspended returns 0 and clamps
    assert_eq!(w.call(ApiFn::ResumeThread, &[handle]), 0);
    assert_eq!(w.threads.get(tid).unwrap().suspend_count, 0);
    // scheduling request emitted
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::ThreadResumed { thread_id, suspend_count } if *thread_id == tid && *suspend_count == 0)));

    // invalid handle -> (DWORD)-1
    assert_eq!(w.call(ApiFn::SuspendThread, &[0xdead]), u64::from(u32::MAX));
    assert_eq!(w.call(ApiFn::ResumeThread, &[0xdead]), u64::from(u32::MAX));
}

// ----- termination + exit code ---------------------------------------------

#[test]
fn terminate_thread_sets_exit_code_and_signals_handle() {
    let mut w = new_win32();
    let (handle, tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    let _ = w.take_scheduling_requests();

    // not terminated: GetExitCodeThread -> STILL_ACTIVE
    w.memory.reserve(0x0030_0000, 0x1000).unwrap();
    w.memory
        .commit(0x0030_0000, 0x1000, Protect::ReadWrite)
        .unwrap();
    let code_ptr = 0x0030_0000u64;
    assert_eq!(w.call(ApiFn::GetExitCodeThread, &[handle, code_ptr]), TRUE);
    assert_eq!(w.memory.read_u32(code_ptr).unwrap(), STILL_ACTIVE);

    // waiting on a live thread times out (non-blocking)
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle, 0]),
        WAIT_TIMEOUT as u64
    );

    // terminate with exit code 42
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle, 42]), TRUE);
    assert!(w.threads.is_terminated(tid));
    assert_eq!(w.threads.exit_code(tid), Some(42));
    // GetExitCodeThread now returns the code
    assert_eq!(w.call(ApiFn::GetExitCodeThread, &[handle, code_ptr]), TRUE);
    assert_eq!(w.memory.read_u32(code_ptr).unwrap(), 42);
    // waiting on terminated thread -> WAIT_OBJECT_0, stays signaled
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle, 1000]),
        WAIT_OBJECT_0 as u64
    );
    // not schedulable anymore
    assert!(!w.threads.set_current(tid));
    // scheduling request emitted
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::ThreadTerminated { thread_id, exit_code } if *thread_id == tid && *exit_code == 42)));
    assert!(
        reqs.iter()
            .any(|r| matches!(r, SchedulingRequest::Notify { handle: h } if *h == handle))
    );
    // double terminate fails
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle, 1]), FALSE);
    assert_eq!(w.threads.exit_code(tid), Some(42));
}

#[test]
fn exit_thread_sets_current_exit_code_and_schedules() {
    let mut w = new_win32();
    let (handle, tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    assert!(w.threads.set_current(tid));
    let _ = w.take_scheduling_requests();

    w.call(ApiFn::ExitThread, &[7]);
    assert!(w.threads.is_terminated(tid));
    assert_eq!(w.threads.exit_code(tid), Some(7));
    // waiting on the thread handle is satisfied
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle, 0]),
        WAIT_OBJECT_0 as u64
    );
    // current moved off terminated thread
    assert_ne!(w.threads.current_id(), tid);
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::ThreadExit { thread_id, exit_code } if *thread_id == tid && *exit_code == 7)));
}

#[test]
fn terminate_thread_abandons_owned_mutex_and_clears_tls() {
    let mut w = new_win32();
    let (handle, tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    assert!(w.threads.set_current(tid));
    // thread acquires a mutex
    let mutex = w.call(ApiFn::CreateMutexA, &[0, 0, 0]);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    // thread sets TLS
    let slot = w.call(ApiFn::TlsAlloc, &[]);
    w.call(ApiFn::TlsSetValue, &[slot, 99]);
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot]), 99);
    // back to main; terminate A
    assert!(
        w.threads
            .set_current(nexarch_windows::ThreadManager::MAIN_THREAD_ID)
    );
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle, 5]), TRUE);
    // mutex abandoned; next acquirer gets WAIT_ABANDONED
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_ABANDONED as u64
    );
    // TLS of terminated thread dropped; slot still allocated; main unaffected
    assert_eq!(
        w.tls.get_value(tid, slot as u32),
        0,
        "terminated thread TLS cleared"
    );
    assert!(w.tls.is_allocated(slot as u32), "slot still allocated");
    assert!(
        w.threads
            .set_current(nexarch_windows::ThreadManager::MAIN_THREAD_ID)
    );
    assert_eq!(
        w.call(ApiFn::TlsGetValue, &[slot]),
        0,
        "main thread unaffected"
    );
}

// ----- sync timeouts + multiple handles + events/mutex/semaphore -----------

#[test]
fn sync_timeouts_wait_results() {
    let mut w = new_win32();
    let event = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]); // manual reset, unsignaled
    // timeout 0 -> WAIT_TIMEOUT
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[event, 0]),
        WAIT_TIMEOUT as u64
    );
    // finite timeout, no host blocking -> WAIT_TIMEOUT immediately + scheduling request
    let _ = w.take_scheduling_requests();
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[event, 5]),
        WAIT_TIMEOUT as u64
    );
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::Wait(req) if req.handles == vec![event] && req.timeout_ms == 5 && !req.wait_all)));
    // invalid handle -> WAIT_FAILED
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[0xdead, 100]),
        WAIT_FAILED as u64
    );
    // signaled -> WAIT_OBJECT_0
    assert_eq!(w.call(ApiFn::SetEvent, &[event]), TRUE);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[event, 0xffff_ffff]),
        WAIT_OBJECT_0 as u64
    );
    // auto-reset event consumes signal
    let auto = w.call(ApiFn::CreateEventA, &[0, 0, 1, 0]);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[auto, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[auto, 0]),
        WAIT_TIMEOUT as u64
    );
}

#[test]
fn wait_for_multiple_objects() {
    let mut w = new_win32();
    w.memory.reserve(0x0030_0000, 0x1000).unwrap();
    w.memory
        .commit(0x0030_0000, 0x1000, Protect::ReadWrite)
        .unwrap();
    let arr = 0x0030_0000u64;

    let e1 = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]);
    let e2 = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]);
    let sem = w.call(ApiFn::CreateSemaphoreA, &[0, 1, 1, 0]); // count 1, limit 1
    let hs = [e1, e2, sem];
    for (i, h) in hs.iter().enumerate() {
        w.memory.write_u64(arr + i as u64 * 8, *h).unwrap();
    }
    let n = hs.len() as u64;

    // none signaled except semaphore count=1. WAIT_ANY -> index 2
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[n, arr, 0, 0]),
        WAIT_OBJECT_0 as u64 + 2
    );
    // semaphore drained; re-release it
    assert_eq!(w.call(ApiFn::ReleaseSemaphore, &[sem, 1, 0]), TRUE);

    // WAIT_ALL: e1 not signaled -> WAIT_TIMEOUT, and (atomicity) nothing consumed
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[n, arr, 1, 0]),
        WAIT_TIMEOUT as u64
    );
    // semaphore untouched by failed atomic wait; signal e1 & e2, WAIT_ALL -> WAIT_OBJECT_0
    w.call(ApiFn::SetEvent, &[e1]);
    w.call(ApiFn::SetEvent, &[e2]);
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[n, arr, 1, 0]),
        WAIT_OBJECT_0 as u64
    );

    // scheduling request for blocked multi-wait
    let _ = w.take_scheduling_requests();
    w.call(ApiFn::ResetEvent, &[e1]);
    w.memory.write_u64(arr, e1).unwrap();
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[1, arr, 1, 100]),
        WAIT_TIMEOUT as u64
    );
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::Wait(req) if req.handles == vec![e1] && req.wait_all && req.timeout_ms == 100)));

    // WAIT_FAILED: invalid count / handle
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[0, arr, 0, 0]),
        WAIT_FAILED as u64
    );
    assert_eq!(
        w.call(
            ApiFn::WaitForMultipleObjects,
            &[MAXIMUM_WAIT_OBJECTS as u64 + 1, arr, 0, 0]
        ),
        WAIT_FAILED as u64
    );
    w.memory.write_u64(arr, 0xdead).unwrap();
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[1, arr, 0, 0]),
        WAIT_FAILED as u64
    );
}

#[test]
fn mutex_recursion_and_abandonment_via_api() {
    let mut w = new_win32();
    let mutex = w.call(ApiFn::CreateMutexA, &[0, 0, 0]);
    // recursive acquire by same thread
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    // notify on release
    let _ = w.take_scheduling_requests();
    assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), TRUE);
    assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), TRUE);
    assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), FALSE); // not owned
    let reqs = w.take_scheduling_requests();
    assert!(
        reqs.iter()
            .any(|r| matches!(r, SchedulingRequest::Notify { handle } if *handle == mutex))
    );
    // initial owner = current thread
    let owned = w.call(ApiFn::CreateMutexA, &[0, 1, 0]);
    assert_eq!(w.call(ApiFn::ReleaseMutex, &[owned]), TRUE);
}

#[test]
fn semaphore_counts_limits_and_release_count_via_api() {
    let mut w = new_win32();
    w.memory.reserve(0x0030_0000, 0x1000).unwrap();
    w.memory
        .commit(0x0030_0000, 0x1000, Protect::ReadWrite)
        .unwrap();
    let prev_ptr = 0x0030_0000u64;
    let sem = w.call(ApiFn::CreateSemaphoreA, &[0, 1, 3, 0]); // count 1, limit 3
    assert_ne!(sem, 0);
    // ReleaseSemaphore(h, lReleaseCount=2, lpPreviousCount)
    assert_eq!(w.call(ApiFn::ReleaseSemaphore, &[sem, 2, prev_ptr]), TRUE);
    assert_eq!(w.memory.read_u32(prev_ptr).unwrap(), 1, "previous count");
    // would exceed limit -> failure
    assert_eq!(w.call(ApiFn::ReleaseSemaphore, &[sem, 1, 0]), FALSE);
    // drain
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[sem, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[sem, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[sem, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[sem, 0]),
        WAIT_TIMEOUT as u64
    );
}

// ----- scheduling requests + tracing ---------------------------------------

#[test]
fn sleep_produces_scheduling_request_no_host_block() {
    let mut w = new_win32();
    let _ = w.take_scheduling_requests();
    let tid = w.threads.current_id();
    w.call(ApiFn::Sleep, &[0]);
    w.call(ApiFn::Sleep, &[50]);
    let reqs = w.take_scheduling_requests();
    assert!(reqs.contains(&SchedulingRequest::Yield { thread_id: tid }));
    assert!(reqs.contains(&SchedulingRequest::Sleep {
        thread_id: tid,
        duration_ms: 50
    }));
}

#[test]
fn api_tracing_hook_observes_thread_and_wait_transitions() {
    let mut w = new_win32();
    let log: Arc<Mutex<Vec<TraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    w.set_trace_hook(Some(TraceHook::new(move |ev| {
        sink.lock().unwrap().push(ev.clone());
    })));

    let (handle, tid) = spawn_second_thread(&mut w, ENTRY_A, PARAM_A, 0x1000, 0);
    w.call(ApiFn::SuspendThread, &[handle]);
    w.call(ApiFn::ResumeThread, &[handle]);
    let event = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]);
    w.call(ApiFn::WaitForSingleObject, &[event, 0]); // timeout
    w.call(ApiFn::SetEvent, &[event]);
    w.call(ApiFn::WaitForSingleObject, &[event, 0]); // satisfied
    w.call(ApiFn::TerminateThread, &[handle, 3]);

    let events = log.lock().unwrap();
    // thread transitions
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TraceEvent::ThreadCreated { thread_id, .. } if *thread_id == tid))
    );
    assert!(
        events.iter().any(
            |e| matches!(e, TraceEvent::ThreadSuspended { thread_id, .. } if *thread_id == tid)
        )
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TraceEvent::ThreadResumed { thread_id, .. } if *thread_id == tid))
    );
    assert!(events.iter().any(|e| matches!(e, TraceEvent::ThreadTerminated { thread_id, exit_code } if *thread_id == tid && *exit_code == 3)));
    // wait transitions
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TraceEvent::WaitStarted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TraceEvent::WaitTimedOut { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TraceEvent::WaitSatisfied { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TraceEvent::ObjectSignaled { .. }))
    );
    // also retained in log
    assert!(
        w.trace_log()
            .iter()
            .any(|e| matches!(e, TraceEvent::ThreadCreated { .. }))
    );
    w.clear_trace_log();
    assert!(w.trace_log().is_empty());
}

#[test]
fn blocked_wait_emits_wait_blocked_trace_and_scheduling_request() {
    let mut w = new_win32();
    let event = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]);
    let _ = w.take_scheduling_requests();
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[event, 1234]),
        WAIT_TIMEOUT as u64
    );
    assert!(
        w.trace_log().iter().any(
            |e| matches!(e, TraceEvent::WaitBlocked { request } if request.timeout_ms == 1234)
        )
    );
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::Wait(_))));
}

#[test]
fn wait_abandoned_trace_and_result() {
    let mut w = new_win32();
    let (handle, _tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    assert!(w.threads.set_current(match w.handles.get(handle).unwrap() {
        nexarch_windows::KernelObject::Thread { id, .. } => *id,
        _ => 1,
    }));
    let mutex = w.call(ApiFn::CreateMutexA, &[0, 0, 0]);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    // terminate owner -> abandoned
    let main = nexarch_windows::ThreadManager::MAIN_THREAD_ID;
    assert!(w.threads.set_current(main));
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle, 0]), TRUE);
    // NOTE: TerminateThread abandons the mutex automatically. Re-acquire check:
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_ABANDONED as u64
    );
    assert!(
        w.trace_log()
            .iter()
            .any(|e| matches!(e, TraceEvent::WaitAbandoned { .. }))
    );
}

// ----- callback re-entry ----------------------------------------------------

fn reentrant_thunk(w: &mut Win32, args: &[u64]) -> u64 {
    // Re-enter the Win32 API from inside a callback while a thread is current.
    let slot = w.call(ApiFn::TlsAlloc, &[]);
    let value = args.first().copied().unwrap_or(0);
    w.call(ApiFn::TlsSetValue, &[slot, value]);
    let got = w.call(ApiFn::TlsGetValue, &[slot]);
    w.call(ApiFn::TlsFree, &[slot]);
    got
}

#[test]
fn callback_reentry_is_safe_with_two_threads() {
    let mut w = new_win32();
    let addr = w
        .register_native_export("Test.dll", "Reentrant", reentrant_thunk)
        .unwrap();
    assert_eq!(w.call_address(addr, &[0x77]), Some(0x77));

    // and per-thread isolation still holds when re-entered on thread 2
    let (_h, tid) = spawn_second_thread(&mut w, ENTRY_A, 0, 0, 0);
    assert!(w.threads.set_current(tid));
    assert_eq!(w.call_address(addr, &[0x99]), Some(0x99));
}

// ----- no host blocking -----------------------------------------------------

#[test]
fn no_host_blocking_on_unsatisfied_waits() {
    let mut w = new_win32();
    let event = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]);
    let start = std::time::Instant::now();
    // INFINITE on an unsignaled object must NOT block the host
    let r = w.call(ApiFn::WaitForSingleObject, &[event, 0xffff_ffff]);
    let elapsed = start.elapsed();
    assert_eq!(r, WAIT_TIMEOUT as u64);
    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "host blocked! {elapsed:?}"
    );
    // Sleep must not block the host
    let start = std::time::Instant::now();
    w.call(ApiFn::Sleep, &[10_000]);
    assert!(
        start.elapsed() < std::time::Duration::from_millis(100),
        "Sleep blocked host!"
    );
}
