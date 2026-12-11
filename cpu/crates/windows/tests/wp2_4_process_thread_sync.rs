//! WP2.4/WP2.5 — process, thread, TLS, synchronization, and API-family tests.
//!
//! Covers: multi-threaded wait/timeout/abandonment/termination, TLS
//! isolation with destruction callbacks, environment/cwd/command-line
//! inheritance and module list, a worker-thread module flow, clean
//! shutdown, wait-chain diagnostics, pseudo-handles, work items, and
//! capability/coverage reporting with precise error semantics.

#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::unreadable_literal)]

use std::sync::{Arc, Mutex};

use nexarch_common::{GuestMemory, Protect};
use nexarch_windows::{
    ApiFn, CP_ACP, CP_UTF8, CREATE_SUSPENDED, ChildProcess, ERROR_ALREADY_EXISTS, ERROR_DIRECTORY,
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_MOD_NOT_FOUND,
    ERROR_NOT_SUPPORTED, ERROR_PROC_NOT_FOUND, FALSE, GuestTlsCallbackSet, INFINITE, KernelObject,
    PSEUDO_HANDLE_CURRENT_PROCESS, PSEUDO_HANDLE_CURRENT_THREAD, Process, ProcessParams,
    STILL_ACTIVE, SchedulingRequest, TLS_REASON_THREAD_ATTACH, TLS_REASON_THREAD_DETACH, TRUE,
    ThreadManager, TraceEvent, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT, Win32,
    lookup_capability,
};

const SCRATCH: u64 = 0x0030_0000;
const ENTRY: u64 = 0x1000;

fn setup_scratch(w: &mut Win32) {
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();
}

fn guest_str(w: &mut Win32, at: u64, text: &str) {
    w.memory.write(at, format!("{text}\0").as_bytes()).unwrap();
}

fn guest_wide(w: &mut Win32, at: u64, text: &str) {
    for (i, unit) in text.encode_utf16().chain(std::iter::once(0u16)).enumerate() {
        w.memory.write_u16(at + i as u64 * 2, unit).unwrap();
    }
}

fn read_wide(w: &Win32, at: u64, units: usize) -> String {
    let mut v = Vec::new();
    for i in 0..units {
        let u = w.memory.read_u16(at + i as u64 * 2).unwrap();
        if u == 0 {
            break;
        }
        v.push(u);
    }
    String::from_utf16_lossy(&v)
}

fn spawn(w: &mut Win32, entry: u64, param: u64, flags: u64) -> (u64, u32) {
    let handle = w.call(ApiFn::CreateThread, &[0, 0, entry, param, flags, 0]);
    assert_ne!(handle, 0, "CreateThread failed");
    let tid = match w.handles.get(handle) {
        Some(KernelObject::Thread { id, .. }) => *id,
        other => panic!("not a thread handle: {other:?}"),
    };
    (handle, tid)
}

fn main_id() -> u32 {
    ThreadManager::MAIN_THREAD_ID
}

fn ping(_w: &mut Win32, _args: &[u64]) -> u64 {
    11
}

fn pong(_w: &mut Win32, _args: &[u64]) -> u64 {
    22
}

// ----- worker module flow: create → TLS → signal → wait → exit code ---------

#[test]
fn worker_module_signals_event_and_exits_with_code() {
    let mut w = Win32::new();
    let event = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]); // manual reset
    let (thread_handle, worker) = spawn(&mut w, ENTRY, 7, 0);
    let slot = w.call(ApiFn::TlsAlloc, &[]) as u32;

    // Worker runs: sets its TLS, signals the event, exits with 42.
    assert!(w.threads.set_current(worker));
    assert_eq!(w.call(ApiFn::TlsSetValue, &[slot as u64, 0x77]), TRUE);
    assert_eq!(w.call(ApiFn::SetEvent, &[event]), TRUE);
    w.call(ApiFn::ExitThread, &[42]);
    assert!(w.threads.is_terminated(worker));
    assert_eq!(w.threads.exit_code(worker), Some(42));
    // TLS of the dead worker was destroyed.
    assert_eq!(w.tls.get_value(worker, slot), 0);

    // Main (auto-current after termination) waits: event + thread.
    assert_eq!(w.threads.current_id(), main_id());
    setup_scratch(&mut w);
    let arr = SCRATCH;
    w.memory.write_u64(arr, event).unwrap();
    w.memory.write_u64(arr + 8, thread_handle).unwrap();
    assert_eq!(
        w.call(ApiFn::WaitForMultipleObjects, &[2, arr, 0, 0]),
        WAIT_OBJECT_0 as u64,
        "event (index 0) is first satisfied"
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[thread_handle, 0]),
        WAIT_OBJECT_0 as u64
    );
    // Exit code propagation.
    assert_eq!(
        w.call(ApiFn::GetExitCodeThread, &[thread_handle, SCRATCH + 0x100]),
        TRUE
    );
    assert_eq!(w.memory.read_u32(SCRATCH + 0x100).unwrap(), 42);
    assert_eq!(w.call(ApiFn::GetThreadId, &[thread_handle]), worker as u64);
}

// ----- multi-threaded waits / abandonment / termination ------------------------

#[test]
fn abandoned_mutex_wakes_waiter_with_wait_abandoned() {
    let mut w = Win32::new();
    let mutex = w.call(ApiFn::CreateMutexA, &[0, 0, 0]);
    let (handle_a, tid_a) = spawn(&mut w, ENTRY, 0, 0);
    let (_handle_b, tid_b) = spawn(&mut w, 0x2000, 0, 0);

    // A owns the mutex twice (recursive), B cannot acquire it.
    assert!(w.threads.set_current(tid_a));
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert!(w.threads.set_current(tid_b));
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_TIMEOUT as u64
    );

    // A dies without releasing: mutex abandoned (both levels).
    assert!(w.threads.set_current(main_id()));
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle_a, 5]), TRUE);
    assert!(w.threads.set_current(tid_b));
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_ABANDONED as u64
    );
    // B now owns it; recursion + release work; C sees no abandonment.
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), TRUE);
    assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), TRUE);
    assert!(
        w.trace_log()
            .iter()
            .any(|e| matches!(e, TraceEvent::WaitAbandoned { .. }))
    );
}

#[test]
fn wait_chain_diagnostics_and_deadlock_cycle() {
    let mut w = Win32::new();
    let (handle_a, tid_a) = spawn(&mut w, ENTRY, 0, 0);
    let (handle_b, tid_b) = spawn(&mut w, 0x2000, 0, 0);

    // A waits on B (INFINITE, non-blocking shim parks it), B waits on A.
    assert!(w.threads.set_current(tid_a));
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle_b, INFINITE as u64]),
        WAIT_TIMEOUT as u64
    );
    assert!(w.threads.set_current(tid_b));
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle_a, INFINITE as u64]),
        WAIT_TIMEOUT as u64
    );
    assert!(w.threads.set_current(main_id()));
    let _ = w.take_scheduling_requests();

    let chain = w.wait_chain();
    assert_eq!(chain.len(), 2);
    let entry_a = chain.iter().find(|e| e.thread_id == tid_a).unwrap();
    assert_eq!(entry_a.handles, vec![handle_b]);
    assert!(!entry_a.satisfied_now);
    assert!(matches!(
        entry_a.objects[0],
        Some(nexarch_windows::HandleSnapshot::Thread { id, terminated: false, .. }) if id == tid_b
    ));
    let cycles = w.wait_chain_cycles();
    assert_eq!(cycles.len(), 1, "deadlock cycle A->B->A: {cycles:?}");
    assert!(cycles[0].contains(&tid_a) && cycles[0].contains(&tid_b));

    // Terminating A satisfies B's wait (peek), breaking the cycle content.
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle_a, 1]), TRUE);
    let chain = w.wait_chain();
    let entry_b = chain.iter().find(|e| e.thread_id == tid_b).unwrap();
    assert!(
        entry_b.satisfied_now,
        "B's wait on the dead A is satisfiable"
    );
    assert!(w.pending_wait_satisfied(tid_b));
    assert!(
        !w.pending_wait_satisfied(tid_a),
        "A's wait was dropped on termination"
    );

    // Expiry path: B's parked wait can be expired by the host clock.
    let expired = w.expire_pending_wait(tid_b).expect("parked wait");
    assert_eq!(expired.handles, vec![handle_a]);
    assert!(
        w.trace_log()
            .iter()
            .any(|e| matches!(e, TraceEvent::WaitExpired { thread_id, .. } if *thread_id == tid_b))
    );
    assert!(w.pending_waits().is_empty());
}

// ----- TLS isolation + destruction callbacks -------------------------------------

#[test]
fn tls_isolation_and_destruction_callbacks_via_api() {
    let mut w = Win32::new();
    let destroyed: Arc<Mutex<Vec<(u32, u32, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let slot = w.call(ApiFn::TlsAlloc, &[]) as u32;
    let sink = destroyed.clone();
    assert!(w.tls.register_destruction_callback(
        slot,
        Arc::new(move |tid, s, v| sink.lock().unwrap().push((tid, s, v)))
    ));
    let (_ha, tid_a) = spawn(&mut w, ENTRY, 0, 0);
    let (_hb, tid_b) = spawn(&mut w, 0x2000, 0, 0);

    // Each thread sees only its own value.
    w.call(ApiFn::TlsSetValue, &[slot as u64, 0x111]);
    assert!(w.threads.set_current(tid_a));
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0);
    w.call(ApiFn::TlsSetValue, &[slot as u64, 0xaaa]);
    assert!(w.threads.set_current(tid_b));
    w.call(ApiFn::TlsSetValue, &[slot as u64, 0xbbb]);
    assert!(w.threads.set_current(tid_a));
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0xaaa);
    assert!(w.threads.set_current(tid_b));
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0xbbb);

    // Terminating A destroys only A's value and traces it.
    let handle_a = w.threads.get(tid_a).unwrap().handle;
    assert!(w.threads.set_current(main_id()));
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle_a, 3]), TRUE);
    assert_eq!(*destroyed.lock().unwrap(), vec![(tid_a, slot, 0xaaa)]);
    assert!(w.trace_log().iter().any(|e| matches!(
        e,
        TraceEvent::TlsValueDestroyed { thread_id, slot: s, value: 0xaaa }
        if *thread_id == tid_a && *s == slot
    )));
    assert_eq!(w.tls.get_value(tid_b, slot), 0xbbb, "B untouched");

    // Main's value survived; freeing the slot destroys the rest (thread order).
    assert!(w.threads.set_current(main_id()));
    assert_eq!(w.tls.get_value(main_id(), slot), 0x111);
    assert_eq!(w.call(ApiFn::TlsFree, &[slot as u64]), TRUE);
    assert_eq!(
        *destroyed.lock().unwrap(),
        vec![
            (tid_a, slot, 0xaaa),
            (main_id(), slot, 0x111),
            (tid_b, slot, 0xbbb)
        ]
    );
    assert_eq!(w.call(ApiFn::TlsGetValue, &[slot as u64]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
}

#[test]
fn guest_tls_callbacks_traced_on_create_and_terminate() {
    let mut w = Win32::new();
    w.register_guest_tls_callbacks(GuestTlsCallbackSet {
        module: "fixture.exe".into(),
        callbacks: vec![0x5000, 0x6000],
    });
    assert_eq!(
        w.guest_tls_callbacks_for(TLS_REASON_THREAD_ATTACH),
        vec![0x5000, 0x6000]
    );
    let (handle, tid) = spawn(&mut w, ENTRY, 0, 0);
    assert!(w.trace_log().iter().any(|e| matches!(
        e,
        TraceEvent::GuestTlsCallbacks { thread_id, reason, callbacks }
        if *thread_id == tid && *reason == TLS_REASON_THREAD_ATTACH && callbacks == &vec![0x5000, 0x6000]
    )));
    assert_eq!(w.call(ApiFn::TerminateThread, &[handle, 0]), TRUE);
    assert!(w.trace_log().iter().any(|e| matches!(
        e,
        TraceEvent::GuestTlsCallbacks { thread_id, reason, .. }
        if *thread_id == tid && *reason == TLS_REASON_THREAD_DETACH
    )));
}

// ----- process: env / cwd / command line / modules / pseudo handles ----------------

#[test]
fn process_identity_pseudo_handles_and_exit_code() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    assert_eq!(w.call(ApiFn::GetCurrentProcessId, &[]), w.process_id as u64);
    let proc = w.call(ApiFn::GetCurrentProcess, &[]);
    assert_ne!(proc, 0);
    assert_eq!(
        w.call(ApiFn::GetCurrentProcess, &[]),
        proc,
        "cached real handle"
    );
    // Pseudo delimiters work without calling the getters.
    assert_eq!(
        w.call(
            ApiFn::WaitForSingleObject,
            &[PSEUDO_HANDLE_CURRENT_PROCESS, 0]
        ),
        WAIT_TIMEOUT as u64
    );
    assert_eq!(
        w.call(ApiFn::GetProcessId, &[PSEUDO_HANDLE_CURRENT_PROCESS]),
        w.process_id as u64
    );
    assert_eq!(w.call(ApiFn::GetProcessId, &[proc]), w.process_id as u64);
    assert_eq!(
        w.call(ApiFn::GetThreadId, &[PSEUDO_HANDLE_CURRENT_THREAD]),
        1
    );
    // Exit code while running.
    let code_ptr = SCRATCH;
    assert_eq!(
        w.call(
            ApiFn::GetExitCodeProcess,
            &[PSEUDO_HANDLE_CURRENT_PROCESS, code_ptr]
        ),
        TRUE
    );
    assert_eq!(w.memory.read_u32(code_ptr).unwrap(), STILL_ACTIVE);
    assert_eq!(w.call(ApiFn::GetExitCodeProcess, &[proc, 0]), FALSE);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    // Closing pseudo-handles fails.
    assert_eq!(
        w.call(ApiFn::CloseHandle, &[PSEUDO_HANDLE_CURRENT_PROCESS]),
        FALSE
    );
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);

    // Current-thread handle is the thread's real handle once created.
    let cur = w.call(ApiFn::GetCurrentThread, &[]);
    assert_ne!(cur, 0);
    assert_eq!(w.call(ApiFn::GetThreadId, &[cur]), 1);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[cur, 0]),
        WAIT_TIMEOUT as u64,
        "main thread is still running"
    );
}

#[test]
fn current_directory_and_command_line_wide() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    w.set_command_line("game.exe -windowed").unwrap();

    // ANSI cwd round-trip + normalization.
    guest_str(&mut w, SCRATCH, "C:\\Games\\Sub\\..\\Tiny");
    assert_eq!(w.call(ApiFn::SetCurrentDirectoryA, &[SCRATCH]), TRUE);
    assert_eq!(w.current_directory(), "C:\\Games\\Tiny");
    let buf = SCRATCH + 0x200;
    assert_eq!(w.call(ApiFn::GetCurrentDirectoryA, &[buf, 64]), 13);
    assert_eq!(w.memory.read_cstring(buf, 64).unwrap(), "C:\\Games\\Tiny");
    // Sizing / too-small buffer semantics.
    assert_eq!(w.call(ApiFn::GetCurrentDirectoryA, &[0, 0]), 14);
    assert_eq!(w.call(ApiFn::GetCurrentDirectoryA, &[buf, 4]), 14);
    assert_eq!(w.last_error, nexarch_windows::ERROR_INSUFFICIENT_BUFFER);
    // Empty path rejected with ERROR_DIRECTORY.
    guest_str(&mut w, SCRATCH, "");
    assert_eq!(w.call(ApiFn::SetCurrentDirectoryA, &[SCRATCH]), FALSE);
    assert_eq!(w.last_error, ERROR_DIRECTORY);

    // Wide cwd + wide command line.
    guest_wide(&mut w, SCRATCH + 0x400, "D:\\Mods");
    assert_eq!(
        w.call(ApiFn::SetCurrentDirectoryW, &[SCRATCH + 0x400]),
        TRUE
    );
    assert_eq!(w.current_directory(), "D:\\Mods");
    assert_eq!(w.call(ApiFn::GetCurrentDirectoryW, &[buf, 64]), 7);
    assert_eq!(read_wide(&w, buf, 16), "D:\\Mods");
    let cmd_w = w.call(ApiFn::GetCommandLineW, &[]);
    assert_eq!(cmd_w, w.command_line_w_address());
    assert_eq!(read_wide(&w, cmd_w, 32), "game.exe -windowed");
    // Wide env var.
    guest_wide(&mut w, SCRATCH + 0x400, "NEX_WIDE");
    guest_wide(&mut w, SCRATCH + 0x500, "w-value");
    assert_eq!(
        w.call(
            ApiFn::SetEnvironmentVariableW,
            &[SCRATCH + 0x400, SCRATCH + 0x500]
        ),
        TRUE
    );
    assert_eq!(w.env.get("NEX_WIDE"), Some("w-value"));
    assert_eq!(
        w.call(ApiFn::GetEnvironmentVariableW, &[SCRATCH + 0x400, buf, 64]),
        7
    );
    assert_eq!(read_wide(&w, buf, 16), "w-value");
}

#[test]
fn module_list_loadlibrary_and_ordinals() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    // Main module file name falls back to the default executable path.
    assert!(w.call(ApiFn::GetModuleFileNameA, &[0, SCRATCH, 64]) > 0);
    let main_path = w.memory.read_cstring(SCRATCH, 64).unwrap();
    assert!(main_path.ends_with("guest.exe"), "{main_path}");
    // kernel32 by base.
    let kbase = w.module_base("kernel32.dll").unwrap();
    let len = w.call(ApiFn::GetModuleFileNameA, &[kbase, SCRATCH, 64]);
    assert!(len > 0);
    assert_eq!(
        w.memory.read_cstring(SCRATCH, 64).unwrap(),
        "C:\\Windows\\System32\\kernel32.dll"
    );
    // Wide variant agrees.
    let wlen = w.call(ApiFn::GetModuleFileNameW, &[kbase, SCRATCH, 64]);
    assert_eq!(wlen, len);
    assert_eq!(
        read_wide(&w, SCRATCH, 48),
        "C:\\Windows\\System32\\kernel32.dll"
    );
    // Truncation returns dwSize + ERROR_INSUFFICIENT_BUFFER.
    assert_eq!(w.call(ApiFn::GetModuleFileNameA, &[kbase, SCRATCH, 8]), 8);
    assert_eq!(w.last_error, nexarch_windows::ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(w.memory.read_cstring(SCRATCH, 8).unwrap(), "C:\\Wind");
    // Unknown module handle.
    assert_eq!(
        w.call(ApiFn::GetModuleFileNameA, &[0xDEAD_0000, SCRATCH, 64]),
        0
    );
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);

    // LoadLibrary refcounts: first load clean, second ALREADY_EXISTS.
    guest_str(&mut w, SCRATCH + 0x400, "kernel32.dll");
    assert_eq!(w.call(ApiFn::LoadLibraryA, &[SCRATCH + 0x400]), kbase);
    assert_eq!(w.last_error, 0);
    assert_eq!(w.call(ApiFn::LoadLibraryA, &[SCRATCH + 0x400]), kbase);
    assert_eq!(w.last_error, ERROR_ALREADY_EXISTS);
    assert_eq!(w.call(ApiFn::FreeLibrary, &[kbase]), TRUE);
    guest_str(&mut w, SCRATCH + 0x400, "NoSuchModule.dll");
    assert_eq!(w.call(ApiFn::LoadLibraryA, &[SCRATCH + 0x400]), 0);
    assert_eq!(w.last_error, ERROR_MOD_NOT_FOUND);
    // Wide module handle.
    guest_wide(&mut w, SCRATCH + 0x400, "KERNEL32.dll");
    assert_eq!(w.call(ApiFn::GetModuleHandleW, &[SCRATCH + 0x400]), kbase);

    // Ordinal GetProcAddress against a native module's exports.
    let base = w.register_native_module(nexarch_windows::NativeModule {
        name: "OrdDll.dll".into(),
        base: 0,
        exports: vec![
            nexarch_windows::NativeExport {
                name: "Ping".into(),
                address: 0,
                thunk: ping,
            },
            nexarch_windows::NativeExport {
                name: "Pong".into(),
                address: 0,
                thunk: pong,
            },
        ],
    });
    assert_eq!(
        w.call(ApiFn::GetProcAddress, &[base, 1]),
        w.proc_address("orddll", "Ping").unwrap()
    );
    assert_eq!(
        w.call(ApiFn::GetProcAddress, &[base, 2]),
        w.proc_address("orddll", "Pong").unwrap()
    );
    assert_eq!(w.call(ApiFn::GetProcAddress, &[base, 99]), 0);
    assert_eq!(w.last_error, ERROR_PROC_NOT_FOUND);
}

// ----- CreateProcess: inheritance + completion ----------------------------------------

#[test]
fn create_process_inherits_environment_and_completes() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    w.env.set("PARENT_FLAG", "from-parent");
    assert!(w.set_current_directory_str("C:\\Work"));

    let app = SCRATCH;
    let cmd = SCRATCH + 0x100;
    let info = SCRATCH + 0x1000;
    guest_str(&mut w, app, "worker.exe");
    guest_str(&mut w, cmd, "worker.exe -job 7");
    assert_eq!(
        w.call(
            ApiFn::CreateProcessA,
            &[app, cmd, 0, 0, 0, 0, 0, 0, 0, info]
        ),
        TRUE
    );
    let h_process = w.memory.read_u64(info).unwrap();
    let h_thread = w.memory.read_u64(info + 8).unwrap();
    let pid = w.memory.read_u32(info + 16).unwrap();
    assert!(h_process != 0 && h_thread != 0 && pid != 0 && pid != w.process_id);
    let child: &ChildProcess = w.child(pid).unwrap();
    assert_eq!(child.command_line, "worker.exe -job 7");
    assert_eq!(child.current_directory, "C:\\Work");
    assert_eq!(child.environment.get("PARENT_FLAG"), Some("from-parent"));
    assert!(child.is_running());

    // Snapshot isolation: later parent mutations do not leak into the child.
    w.env.set("PARENT_FLAG", "mutated");
    w.env.set("LATE", "x");
    let child = w.child(pid).unwrap();
    assert_eq!(child.environment.get("PARENT_FLAG"), Some("from-parent"));
    assert_eq!(child.environment.get("LATE"), None);

    // Process handle is waitable and pending until completion.
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[h_process, 0]),
        WAIT_TIMEOUT as u64
    );
    assert_eq!(
        w.call(ApiFn::GetExitCodeProcess, &[h_process, SCRATCH + 0x2000]),
        TRUE
    );
    assert_eq!(w.memory.read_u32(SCRATCH + 0x2000).unwrap(), STILL_ACTIVE);

    // Host completes the child (as a session would when the child exits).
    assert!(w.complete_child_process(pid, 17));
    assert!(
        !w.complete_child_process(pid, 0),
        "double completion rejected"
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[h_process, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert_eq!(
        w.call(ApiFn::GetExitCodeProcess, &[h_process, SCRATCH + 0x2000]),
        TRUE
    );
    assert_eq!(w.memory.read_u32(SCRATCH + 0x2000).unwrap(), 17);
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::ChildProcessExited { process_id, exit_code } if *process_id == pid && *exit_code == 17)));
    // Initial thread of the child ended with the same code.
    assert_eq!(
        w.call(ApiFn::GetExitCodeThread, &[h_thread, SCRATCH + 0x2000]),
        TRUE
    );
    assert_eq!(w.memory.read_u32(SCRATCH + 0x2000).unwrap(), 17);
}

#[test]
fn create_process_explicit_env_block_and_terminate_child() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    w.env.set("PARENT_ONLY", "p");
    let cmd = SCRATCH + 0x100;
    let env_block = SCRATCH + 0x400;
    let info = SCRATCH + 0x1000;
    guest_str(&mut w, cmd, "child.exe");
    w.memory.write(env_block, b"A=1\0B=two\0\0").unwrap();
    assert_eq!(
        w.call(
            ApiFn::CreateProcessA,
            &[0, cmd, 0, 0, 0, 0, env_block, 0, 0, info]
        ),
        TRUE
    );
    let pid = w.memory.read_u32(info + 16).unwrap();
    let child = w.child(pid).unwrap();
    assert_eq!(child.executable, "child.exe");
    assert_eq!(child.environment.get("A"), Some("1"));
    assert_eq!(child.environment.get("B"), Some("two"));
    assert_eq!(
        child.environment.get("PARENT_ONLY"),
        None,
        "explicit block replaces inheritance"
    );

    // TerminateProcess on the child handle completes it.
    let h_process = w.memory.read_u64(info).unwrap();
    assert_eq!(w.call(ApiFn::TerminateProcess, &[h_process, 31]), TRUE);
    assert_eq!(w.child(pid).unwrap().exit_code, Some(31));
    assert_eq!(
        w.call(ApiFn::GetExitCodeProcess, &[h_process, SCRATCH + 0x2000]),
        TRUE
    );
    assert_eq!(w.memory.read_u32(SCRATCH + 0x2000).unwrap(), 31);

    // Both names NULL is a parameter error; invalid handles fail cleanly.
    assert_eq!(
        w.call(ApiFn::CreateProcessA, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        FALSE
    );
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    assert_eq!(w.call(ApiFn::OpenProcess, &[0, 0, 999_999]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    assert_eq!(
        w.call(ApiFn::OpenProcess, &[0, 0, u64::from(w.process_id)]),
        w.call(ApiFn::GetCurrentProcess, &[])
    );
}

#[test]
fn process_params_child_of_inherits_snapshot() {
    let parent = Process::initialize(ProcessParams {
        executable: "parent.exe".into(),
        command_line: "parent.exe".into(),
        environment: vec![("K".into(), "v1".into())],
        current_directory: "C:\\Apps\\Parent".into(),
        ..ProcessParams::default()
    })
    .unwrap();
    let child = Process::initialize(ProcessParams::child_of(
        &parent,
        "worker.exe",
        "worker.exe -x",
    ))
    .unwrap();
    assert_eq!(child.win32.env.get("K"), Some("v1"));
    assert_eq!(child.win32.current_directory(), "C:\\Apps\\Parent");
    assert_eq!(child.win32.executable_path(), "worker.exe");
}

// ----- clean shutdown ------------------------------------------------------------------

#[test]
fn clean_shutdown_terminates_threads_and_is_idempotent() {
    let mut w = Win32::new();
    let (handle, tid) = spawn(&mut w, ENTRY, 0, CREATE_SUSPENDED as u64);
    let mutex = w.call(ApiFn::CreateMutexA, &[0, 0, 0]);
    assert!(w.threads.set_current(tid));
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_OBJECT_0 as u64
    );
    assert!(w.threads.set_current(main_id()));
    let _ = w.take_scheduling_requests();

    assert_eq!(w.call(ApiFn::ExitProcess, &[23]), 23);
    assert!(w.exited);
    assert_eq!(w.exit_code(), Some(23));
    assert!(w.threads.all_terminated());
    assert_eq!(w.threads.exit_code(tid), Some(23));
    // Owned mutex abandoned by shutdown; thread handle signaled.
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[mutex, 0]),
        WAIT_ABANDONED as u64
    );
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[handle, 0]),
        WAIT_OBJECT_0 as u64
    );
    let reqs = w.take_scheduling_requests();
    assert!(
        reqs.iter().any(
            |r| matches!(r, SchedulingRequest::ProcessExiting { exit_code } if *exit_code == 23)
        )
    );
    assert!(
        w.trace_log()
            .iter()
            .any(|e| matches!(e, TraceEvent::ProcessExiting { exit_code } if *exit_code == 23))
    );
    // Second ExitProcess does not change the recorded code (idempotent shutdown).
    w.call(ApiFn::ExitProcess, &[99]);
    assert_eq!(w.exit_code(), Some(23));
    assert_eq!(w.begin_clean_shutdown(7), 23);
}

// ----- threading additions ---------------------------------------------------------------

#[test]
fn thread_priority_description_switch_and_work_item() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    let (handle, tid) = spawn(&mut w, ENTRY, 0, 0);
    assert_eq!(w.call(ApiFn::GetThreadPriority, &[handle]), 0); // NORMAL
    assert_eq!(w.call(ApiFn::SetThreadPriority, &[handle, 999]), TRUE);
    assert_eq!(
        w.call(ApiFn::GetThreadPriority, &[handle]),
        15,
        "clamped to TIME_CRITICAL"
    );
    assert_eq!(w.threads.priority(tid), Some(15));
    assert!(w.trace_log().iter().any(|e| matches!(e, TraceEvent::ThreadPriorityChanged { thread_id, priority } if *thread_id == tid && *priority == 15)));
    assert_eq!(w.call(ApiFn::SetThreadPriority, &[0xDEAD, 0]), FALSE);
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);
    assert_eq!(
        w.call(ApiFn::GetThreadPriority, &[0xDEAD]),
        u64::from(i32::MAX as u32)
    );

    // Description round-trip (wide, allocated output pointer).
    guest_wide(&mut w, SCRATCH, "worker-one");
    assert_eq!(
        w.call(ApiFn::SetThreadDescription, &[handle, SCRATCH]),
        0,
        "S_OK"
    );
    assert_eq!(w.threads.get(tid).unwrap().name, "worker-one");
    let out_ptr = SCRATCH + 0x200;
    assert_eq!(w.call(ApiFn::GetThreadDescription, &[handle, out_ptr]), 0);
    let desc_addr = w.memory.read_u64(out_ptr).unwrap();
    assert_ne!(desc_addr, 0);
    assert_eq!(read_wide(&w, desc_addr, 16), "worker-one");
    assert_ne!(w.call(ApiFn::SetThreadDescription, &[0xDEAD, SCRATCH]), 0);

    // SwitchToThread yields.
    let _ = w.take_scheduling_requests();
    assert_eq!(w.call(ApiFn::SwitchToThread, &[]), TRUE);
    let reqs = w.take_scheduling_requests();
    assert!(
        reqs.iter()
            .any(|r| matches!(r, SchedulingRequest::Yield { .. }))
    );

    // QueueUserWorkItem validation + scheduling request + trace.
    assert_eq!(w.call(ApiFn::QueueUserWorkItem, &[0, 1, 0]), FALSE);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    assert_eq!(w.call(ApiFn::QueueUserWorkItem, &[0x9000, 0xAB, 0]), TRUE);
    let reqs = w.take_scheduling_requests();
    assert!(reqs.iter().any(|r| matches!(r, SchedulingRequest::WorkItemQueued { callback, parameter, .. } if *callback == 0x9000 && *parameter == 0xAB)));
    assert!(
        w.trace_log().iter().any(
            |e| matches!(e, TraceEvent::WorkItemQueued { callback, .. } if *callback == 0x9000)
        )
    );

    // Null start address is rejected at the API layer.
    assert_eq!(w.call(ApiFn::CreateThread, &[0, 0, 0, 0, 0, 0]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
}

// ----- sync additions: open-by-name, pulse, duplicate --------------------------------------

#[test]
fn open_named_objects_pulse_and_duplicate_handle() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    let event = w.call(ApiFn::CreateEventA, &[0, 1, 0, 0]);
    // Named event created with a name at arg3 — recreate named.
    guest_str(&mut w, SCRATCH, "NexEvent");
    let named_event = w.call(ApiFn::CreateEventA, &[0, 1, 0, SCRATCH]);
    assert_ne!(named_event, 0);
    assert_eq!(
        w.call(ApiFn::CreateEventA, &[0, 1, 0, SCRATCH]),
        named_event,
        "named reuse"
    );
    assert_eq!(w.last_error, ERROR_ALREADY_EXISTS);
    assert_eq!(w.call(ApiFn::OpenEventA, &[0, 0, SCRATCH]), named_event);
    // Wrong kind / missing name.
    assert_eq!(w.call(ApiFn::OpenMutexA, &[0, 0, SCRATCH]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    guest_str(&mut w, SCRATCH + 0x100, "NoSuchObject");
    assert_eq!(w.call(ApiFn::OpenEventA, &[0, 0, SCRATCH + 0x100]), 0);
    assert_eq!(w.last_error, ERROR_FILE_NOT_FOUND);
    guest_wide(&mut w, SCRATCH + 0x200, "NexEvent");
    assert_eq!(
        w.call(ApiFn::OpenEventW, &[0, 0, SCRATCH + 0x200]),
        named_event
    );
    let _ = event;

    // Pulse: manual event, no lasting signal; invalid handle fails.
    let pulse_ev = w.call(ApiFn::CreateEventA, &[0, 1, 1, 0]);
    assert_eq!(w.call(ApiFn::PulseEvent, &[pulse_ev]), TRUE);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[pulse_ev, 0]),
        WAIT_TIMEOUT as u64
    );
    assert_eq!(w.call(ApiFn::PulseEvent, &[0xDEAD]), FALSE);
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);

    // DuplicateHandle: duplicated event shares state.
    guest_str(&mut w, SCRATCH + 0x300, "DupEvent");
    let src = w.call(ApiFn::CreateEventA, &[0, 0, 0, SCRATCH + 0x300]);
    let out = SCRATCH + 0x400;
    assert_eq!(
        w.call(
            ApiFn::DuplicateHandle,
            &[
                PSEUDO_HANDLE_CURRENT_PROCESS,
                src,
                PSEUDO_HANDLE_CURRENT_PROCESS,
                out,
                0,
                0,
                0
            ]
        ),
        TRUE
    );
    let dup = w.memory.read_u64(out).unwrap();
    assert_ne!(dup, 0);
    assert_ne!(dup, src);
    assert_eq!(w.call(ApiFn::SetEvent, &[dup]), TRUE);
    assert_eq!(
        w.call(ApiFn::WaitForSingleObject, &[src, 0]),
        WAIT_OBJECT_0 as u64,
        "auto-reset consumed via original"
    );
    assert_eq!(
        w.call(
            ApiFn::DuplicateHandle,
            &[PSEUDO_HANDLE_CURRENT_PROCESS, 0xDEAD, 0, out, 0, 0, 0]
        ),
        FALSE
    );
}

// ----- time / memory / string families -------------------------------------------------------

#[test]
#[allow(clippy::too_many_lines)]
fn time_memory_and_string_families() {
    let mut w = Win32::new();
    setup_scratch(&mut w);
    // Ticks are monotonic-ish (>= 0) and 64-bit consistent with 32-bit.
    let t64 = w.call(ApiFn::GetTickCount64, &[]);
    let t32 = w.call(ApiFn::GetTickCount, &[]);
    assert_eq!(t32, t64 & 0xffff_ffff);
    assert_eq!(w.call(ApiFn::TimeGetTime, &[]), t32);
    // Performance counter/frequency.
    assert_eq!(w.call(ApiFn::QueryPerformanceFrequency, &[SCRATCH]), TRUE);
    assert_eq!(w.memory.read_u64(SCRATCH).unwrap(), 10_000_000);
    assert_eq!(w.call(ApiFn::QueryPerformanceCounter, &[SCRATCH]), TRUE);
    assert!(w.memory.read_u64(SCRATCH).unwrap() < 10_000_000_000);
    assert_eq!(w.call(ApiFn::QueryPerformanceCounter, &[0]), FALSE);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    // SYSTEMTIME / FILETIME.
    assert_eq!(w.call(ApiFn::GetSystemTime, &[SCRATCH]), 0);
    let year = w.memory.read_u16(SCRATCH).unwrap();
    assert!((2024..2100).contains(&year), "year {year}");
    assert_eq!(w.call(ApiFn::GetLocalTime, &[SCRATCH + 0x100]), 0);
    assert_eq!(
        w.call(ApiFn::GetSystemTimeAsFileTime, &[SCRATCH + 0x200]),
        0
    );
    let ft = w.memory.read_u64(SCRATCH + 0x200).unwrap();
    assert!(
        ft > 116_444_736_000_000_000,
        "FILETIME after Unix epoch: {ft}"
    );
    assert_eq!(w.call(ApiFn::GetSystemTime, &[0]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);

    // VirtualQuery: committed region + free space.
    let alloc = w.call(ApiFn::VirtualAlloc, &[0, 0x2000, 0x3000, 4]);
    assert_ne!(alloc, 0);
    let buf = SCRATCH + 0x1000;
    // Win32 default arch is X64 → 48-byte MEMORY_BASIC_INFORMATION64.
    assert_eq!(w.call(ApiFn::VirtualQuery, &[alloc, buf, 48]), 48);
    assert_eq!(w.memory.read_u64(buf).unwrap(), alloc);
    assert!(w.memory.read_u64(buf + 24).unwrap() >= 0x2000);
    assert_eq!(w.memory.read_u32(buf + 32).unwrap(), 0x1000, "MEM_COMMIT");
    assert_eq!(w.memory.read_u32(buf + 36).unwrap(), 4, "PAGE_READWRITE");
    assert_eq!(w.call(ApiFn::VirtualQuery, &[0x6000_0000, buf, 48]), 48);
    assert_eq!(w.memory.read_u32(buf + 32).unwrap(), 0x1_0000, "MEM_FREE");
    assert_eq!(w.call(ApiFn::VirtualQuery, &[alloc, buf, 8]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);

    // GlobalMemoryStatusEx.
    w.memory.write_u32(SCRATCH + 0x2000, 64).unwrap();
    assert_eq!(
        w.call(ApiFn::GlobalMemoryStatusEx, &[SCRATCH + 0x2000]),
        TRUE
    );
    assert_eq!(w.memory.read_u32(SCRATCH + 0x2000).unwrap(), 64);
    assert_eq!(
        w.memory.read_u64(SCRATCH + 0x2000 + 8).unwrap(),
        0x8000_0000
    );
    assert_eq!(w.call(ApiFn::GlobalMemoryStatusEx, &[0]), FALSE);

    // WideCharToMultiByte: astral + sizing + ACP.
    guest_wide(&mut w, SCRATCH + 0x3000, "A€\u{1F600}");
    let needed = w.call(
        ApiFn::WideCharToMultiByte,
        &[CP_UTF8 as u64, 0, SCRATCH + 0x3000, u64::MAX, 0, 0],
    );
    assert_eq!(needed, "A€\u{1F600}".len() as u64 + 1, "bytes + NUL");
    let dst = SCRATCH + 0x3200;
    assert_eq!(
        w.call(
            ApiFn::WideCharToMultiByte,
            &[CP_UTF8 as u64, 0, SCRATCH + 0x3000, u64::MAX, dst, 2]
        ),
        0
    );
    assert_eq!(w.last_error, nexarch_windows::ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(
        w.call(
            ApiFn::WideCharToMultiByte,
            &[CP_UTF8 as u64, 0, SCRATCH + 0x3000, u64::MAX, dst, 64]
        ),
        needed
    );
    let bytes: Vec<u8> = (0..needed)
        .map(|i| w.memory.read_u8(dst + i).unwrap())
        .collect();
    let mut expect = "A€\u{1F600}".as_bytes().to_vec();
    expect.push(0);
    assert_eq!(bytes, expect);
    assert_eq!(
        w.call(
            ApiFn::WideCharToMultiByte,
            &[9999, 0, SCRATCH + 0x3000, 1, dst, 64]
        ),
        0
    );
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    // ACP decode via MultiByteToWideChar (0x80 = € in CP1252).
    w.memory.write(SCRATCH + 0x3400, b"\x80\xe9\0").unwrap();
    let n = w.call(
        ApiFn::MultiByteToWideChar,
        &[
            CP_ACP as u64,
            0,
            SCRATCH + 0x3400,
            u64::MAX,
            SCRATCH + 0x3500,
            8,
        ],
    );
    assert_eq!(n, 3);
    assert_eq!(w.memory.read_u16(SCRATCH + 0x3500).unwrap(), 0x20AC);
    assert_eq!(w.memory.read_u16(SCRATCH + 0x3500 + 2).unwrap(), 0x00E9);
}

// ----- capability tables + precise dispatch errors ----------------------------------------------

#[test]
fn capability_tables_and_precise_dispatch_errors() {
    // Implemented surface dominates; known-unsupported are precise.
    let report = Win32::new().coverage_report();
    assert_eq!(report.implemented, ApiFn::ALL.len());
    assert!(report.unsupported >= 1);
    let rendered = report.render();
    for fam in [
        "process:",
        "threading:",
        "sync:",
        "time:",
        "string:",
        "files:",
        "registry:",
    ] {
        assert!(rendered.contains(fam), "missing {fam} in:\n{rendered}");
    }
    match lookup_capability("kernel32.dll", "CreateThread") {
        nexarch_windows::CapabilityLookup::Implemented(cap) => {
            assert_eq!(cap.family, nexarch_windows::ApiFamily::Threading)
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        lookup_capability("kernel32.dll", "EnumProcessModules").last_error(),
        ERROR_NOT_SUPPORTED
    );

    // dispatch(): unknown exports return None with a precise GetLastError.
    let mut w = Win32::new();
    assert_eq!(w.dispatch("kernel32.dll", "EnumProcessModules", &[0]), None);
    assert_eq!(w.last_error, ERROR_NOT_SUPPORTED);
    assert_eq!(w.dispatch("kernel32.dll", "NoSuchExport", &[]), None);
    assert_eq!(w.last_error, ERROR_PROC_NOT_FOUND);
    assert_eq!(w.dispatch("nosuchdll.dll", "Whatever", &[]), None);
    assert_eq!(w.last_error, ERROR_MOD_NOT_FOUND);
    // Sanity: a real dispatch still works and clears the error.
    assert_eq!(
        w.dispatch("kernel32.dll", "GetCurrentProcessId", &[]),
        Some(u64::from(w.process_id))
    );
    assert_eq!(w.last_error, 0);
}
