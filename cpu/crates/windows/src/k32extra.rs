//! Kernel32 compatibility tail: locale/string services, file search and
//! information, mapping objects, console handles and startup/environment
//! helpers that the reference games import beyond the documented subset.
//!
//! These exports are registered into the existing `kernel32.dll` native
//! module, so loader imports and `GetProcAddress` resolve them exactly like
//! the built-in surface. Guest structures are read/written with the session's
//! pointer width where their layout depends on it (`WIN32_FIND_DATA`,
//! `OVERLAPPED`); fixed-width structures (`CPINFO`, `WIN32_FILE_ATTRIBUTE_DATA`,
//! `TIME_ZONE_INFORMATION`, `SYSTEMTIME`, `FILETIME`) have the same layout on
//! x86 and x64.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nexarch_common::{GuestArch, GuestMemory, Protect};

use crate::api::{NativeThunk, Win32};
use crate::error_codes::PSEUDO_HANDLE_CURRENT_PROCESS;
use crate::handle::KernelObject;

/// ANSI code page reported by `GetACP`.
pub const ANSI_CODE_PAGE: u32 = 1252;
/// OEM code page reported by `GetOEMCP` and the console APIs.
pub const OEM_CODE_PAGE: u32 = 437;
/// UTF-8 code page.
pub const UTF8_CODE_PAGE: u32 = 65001;
/// The single supported locale (`en-US`).
pub const DEFAULT_LCID: u32 = 0x0409;
/// `LOCALE_USER_DEFAULT`.
pub const LOCALE_USER_DEFAULT: u32 = 0x0400;
/// `LOCALE_SYSTEM_DEFAULT`.
pub const LOCALE_SYSTEM_DEFAULT: u32 = 0x0800;
/// `LOCALE_RETURN_NUMBER`.
pub const LOCALE_RETURN_NUMBER: u32 = 0x2000_0000;

/// `STD_INPUT_HANDLE` as a u32 (negative constants arrive sign-extended).
pub const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
/// `STD_OUTPUT_HANDLE`.
pub const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
/// `STD_ERROR_HANDLE`.
pub const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;

/// Pseudo console handles returned by `GetStdHandle`.
pub const CONSOLE_STDIN: u64 = 0x0000_0C01;
/// Pseudo console handle for stdout.
pub const CONSOLE_STDOUT: u64 = 0x0000_0C02;
/// Pseudo console handle for stderr.
pub const CONSOLE_STDERR: u64 = 0x0000_0C03;

/// `INVALID_HANDLE_VALUE` for the current pointer width.
fn invalid_handle(arch: GuestArch) -> u64 {
    match arch {
        GuestArch::X64 => u64::MAX,
        GuestArch::X86 => u64::from(u32::MAX),
    }
}

// Win32 error codes used here.
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_INVALID_NAME: u32 = 123;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_LOCK_VIOLATION: u32 = 33;
const ERROR_INVALID_FLAGS: u32 = 1004;
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_DISK_FULL: u32 = 112;

/// Emulated console width in character cells (1280 px at an 8 px cell).
pub const CONSOLE_WIDTH: i16 = 160;
/// Emulated console height in character cells (720 px at a 16 px cell).
pub const CONSOLE_HEIGHT: i16 = 45;

/// First opaque fiber handle (below 4 GiB so x86 guests can hold it).
const FIBER_HANDLE_BASE: u64 = 0x0F1B_0000;
/// Spacing between fiber handles.
const FIBER_HANDLE_STRIDE: u64 = 0x1000;

/// One open mapping object.
#[derive(Clone, Debug)]
struct Mapping {
    size: u64,
    data: Vec<u8>,
    writable: bool,
    /// Open sandbox file handle backing the mapping, when file-backed.
    file: Option<u64>,
    views: BTreeSet<u64>,
}

/// One mapped view.
#[derive(Clone, Copy, Debug)]
struct View {
    mapping: u64,
    base: u64,
    size: u64,
    offset: u64,
    writable: bool,
}

/// One byte-range lock taken with `LockFileEx`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileLock {
    offset: u64,
    length: u64,
    exclusive: bool,
}

/// One end of an anonymous or named pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PipeEnd {
    pipe: u64,
    /// Direction for single-direction ends (`true` = read end).
    read: bool,
    /// Duplex ends (named-pipe server/client) may both read and write.
    duplex: bool,
}

/// One console input record (subset of `INPUT_RECORD`).
#[derive(Clone, Copy, Debug)]
pub enum ConsoleInputRecord {
    Key {
        down: bool,
        repeat: u16,
        vk: u16,
        scan: u16,
        ch: u16,
        ctrl: u32,
    },
    Mouse {
        x: i16,
        y: i16,
        buttons: u32,
        wheel: i16,
        flags: u32,
        ctrl: u32,
    },
    Resize {
        width: i16,
        height: i16,
    },
    Focus {
        gained: bool,
    },
    Menu {
        command: u32,
    },
}

/// An anonymous pipe object shared by a read and a write handle.
#[derive(Clone, Debug)]
struct Pipe {
    buffer: VecDeque<u8>,
    capacity: usize,
    read_open: bool,
    write_open: bool,
}

/// A waitable-timer schedule (the handle itself is an `Event` object).
#[derive(Clone, Debug)]
struct WaitableTimerState {
    due: Option<std::time::Instant>,
    period_ms: u64,
    completion: u64,
    completion_param: u64,
}

/// One queued IOCP completion.
#[derive(Clone, Copy, Debug)]
struct IocpCompletion {
    key: u64,
    overlapped: u64,
    bytes: u64,
    error: u32,
}

/// One threadpool work item.
#[derive(Clone, Copy, Debug)]
struct ThreadpoolWorkItem {
    callback: u64,
    param: u64,
    group: u64,
    submitted: bool,
}

/// One threadpool timer.
#[derive(Clone, Copy, Debug)]
struct ThreadpoolTimerState {
    callback: u64,
    param: u64,
    group: u64,
    due: Option<std::time::Instant>,
    period_ms: u64,
}

/// One threadpool wait (fires on the rising edge of its handle).
#[derive(Clone, Copy, Debug)]
struct ThreadpoolWaitState {
    callback: u64,
    param: u64,
    group: u64,
    handle: u64,
    prev_signaled: bool,
}

/// One legacy timer-queue timer.
#[derive(Clone, Copy, Debug)]
struct TimerQueueTimerState {
    queue: u64,
    callback: u64,
    param: u64,
    due: std::time::Instant,
    period_ms: u64,
}

/// A guest callback that became due (executed by the session).
#[derive(Clone, Debug)]
pub struct DueCallback {
    pub function: u64,
    pub args: Vec<u64>,
}

/// A fiber: an alternate stack plus its entry point.
#[derive(Clone, Debug)]
struct Fiber {
    /// Guest stack base (0 for a fiber created by `ConvertThreadToFiber`).
    stack_base: u64,
    start: u64,
    parameter: u64,
    /// Created by converting the thread instead of `CreateFiber`.
    from_thread: bool,
}

/// One process in a toolhelp snapshot.
#[derive(Clone, Debug)]
struct ProcessEntry {
    pid: u32,
    parent: u32,
    threads: u32,
    exe: String,
}

/// One thread in a toolhelp snapshot.
#[derive(Clone, Debug)]
struct ThreadEntry {
    tid: u32,
    owner: u32,
    base_priority: i32,
}

/// Toolhelp32 snapshot data plus iteration cursors.
#[derive(Clone, Debug, Default)]
struct ToolhelpSnapshot {
    processes: Option<Vec<ProcessEntry>>,
    threads: Option<Vec<ThreadEntry>>,
    process_cursor: usize,
    thread_cursor: usize,
}

/// Kernel32 state owned by [`Win32`].
#[derive(Debug)]
pub struct K32State {
    std_handles: [u64; 3],
    console_output: String,
    console_mode_in: u32,
    console_mode_out: u32,
    /// Text attributes for the emulated console (`SetConsoleTextAttribute`).
    console_attributes: u16,
    /// Console cursor cell, maintained from console writes.
    console_cursor: (i16, i16),
    mappings: BTreeMap<u64, Mapping>,
    /// Named mappings, for `OpenFileMapping`.
    mapping_names: BTreeMap<String, u64>,
    views: BTreeMap<u64, View>,
    locks: BTreeMap<u64, Vec<FileLock>>,
    env_blocks: BTreeSet<u64>,
    /// `SetErrorMode` flags.
    error_mode: u32,
    /// `SetThreadExecutionState` flags.
    execution_state: u32,
    /// Guest console control handlers (`SetConsoleCtrlHandler`).
    ctrl_handlers: BTreeSet<u64>,
    /// Ctrl+C is ignored when a NULL handler was added.
    ignore_ctrl_c: bool,
    /// Console control events queued by `GenerateConsoleCtrlEvent` for
    /// delivery to `ctrl_handlers` by the session.
    pending_ctrl_events: VecDeque<u32>,
    /// Global-memory lock counts keyed by block address.
    global_locks: BTreeMap<u64, u32>,
    /// Anonymous pipes created by `CreatePipe`.
    pipes: BTreeMap<u64, Pipe>,
    /// Guest handle -> pipe end.
    pipe_ends: BTreeMap<u64, PipeEnd>,
    /// Next pipe id.
    next_pipe: u64,
    /// Fibers keyed by their opaque guest handle.
    fibers: BTreeMap<u64, Fiber>,
    /// Current fiber per guest thread id.
    fiber_current: BTreeMap<u32, u64>,
    /// Next fiber handle.
    next_fiber: u64,
    /// Toolhelp32 snapshots keyed by their guest handle.
    toolhelp: BTreeMap<u64, ToolhelpSnapshot>,
    /// Process creation reference time for `GetProcessTimes`.
    process_start: std::time::SystemTime,
    /// Reused buffer for `strerror` results.
    pub(crate) strerror_buffer: u64,
    /// `rand()` linear-congruential state.
    pub(crate) rand_state: u32,
    /// `rand_s()` xorshift state.
    pub(crate) rand_s_state: u32,
    /// Reference instant for `clock()`.
    pub(crate) clock_start: std::time::Instant,
    /// Reused `struct tm` returned by `gmtime64`/`localtime64`.
    pub(crate) time_buffer: u64,
    /// Reused buffer for `getenv` results.
    pub(crate) getenv_buffer: u64,
    /// Console window title.
    console_title: String,
    /// Console output code page.
    console_output_cp: u32,
    /// Console cursor visibility.
    console_cursor_visible: bool,
    /// Pending console input records.
    console_input: VecDeque<ConsoleInputRecord>,
    /// Named pipes by normalized name (server instance pipe ids).
    named_pipes: BTreeMap<String, Vec<u64>>,
    /// Pipe ids with a completed connection.
    pipes_connected: BTreeSet<u64>,
    /// Counter for `GetTempFileName` unique suffixes.
    temp_counter: u32,
    /// Registered vectored exception handlers (handle -> handler address);
    /// registration only — the unwind path does not invoke them.
    vectored_handlers: BTreeMap<u64, u64>,
    /// Next vectored-handler handle.
    next_vectored: u64,
    /// Proc-thread attribute lists by guest buffer address (entry count).
    proc_thread_attrs: BTreeMap<u64, u32>,
    /// Job object handles minted by `CreateJobObjectW`.
    jobs: BTreeSet<u64>,
    /// Waitable timers by event handle.
    timers: BTreeMap<u64, WaitableTimerState>,
    /// Named waitable timers (name -> handle).
    named_timers: BTreeMap<String, u64>,
    /// IOCP completion queues by IOCP handle.
    iocps: BTreeMap<u64, VecDeque<IocpCompletion>>,
    /// File handle -> (IOCP handle, completion key) associations.
    iocp_assoc: BTreeMap<u64, (u64, u64)>,
    /// Threadpool work items by handle.
    threadpool_work: BTreeMap<u64, ThreadpoolWorkItem>,
    /// Submitted, not-yet-run threadpool work handles (FIFO).
    threadpool_pending: VecDeque<u64>,
    /// Threadpool timers by handle.
    threadpool_timers: BTreeMap<u64, ThreadpoolTimerState>,
    /// Threadpool waits by handle.
    threadpool_waits: BTreeMap<u64, ThreadpoolWaitState>,
    /// Closed threadpool cleanup groups.
    closed_cleanup_groups: BTreeSet<u64>,
    /// Timer queue handles.
    timer_queues: BTreeSet<u64>,
    /// Timer-queue timers by handle.
    timer_queue_timers: BTreeMap<u64, TimerQueueTimerState>,
    /// Resource handles (guest buffer address -> (module base, data RVA, size)).
    resource_handles: BTreeMap<u64, (u64, u32, u32)>,
}

impl Default for K32State {
    fn default() -> Self {
        Self::new()
    }
}

impl K32State {
    /// Create the console/standard-handle state with an attached console.
    #[must_use]
    pub fn new() -> Self {
        Self {
            std_handles: [CONSOLE_STDIN, CONSOLE_STDOUT, CONSOLE_STDERR],
            console_output: String::new(),
            console_mode_in: 0x0001 | 0x0002,  // ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT
            console_mode_out: 0x0001 | 0x0002, // ENABLE_PROCESSED_OUTPUT | ENABLE_WRAP_AT_EOL_OUTPUT
            console_attributes: 0x0007,       // FOREGROUND_RED|GREEN|BLUE
            console_cursor: (0, 0),
            mappings: BTreeMap::new(),
            mapping_names: BTreeMap::new(),
            views: BTreeMap::new(),
            locks: BTreeMap::new(),
            env_blocks: BTreeSet::new(),
            error_mode: 0,
            execution_state: 0,
            ctrl_handlers: BTreeSet::new(),
            ignore_ctrl_c: false,
            pending_ctrl_events: VecDeque::new(),
            global_locks: BTreeMap::new(),
            pipes: BTreeMap::new(),
            pipe_ends: BTreeMap::new(),
            next_pipe: 1,
            fibers: BTreeMap::new(),
            fiber_current: BTreeMap::new(),
            next_fiber: FIBER_HANDLE_BASE,
            toolhelp: BTreeMap::new(),
            process_start: std::time::SystemTime::now(),
            strerror_buffer: 0,
            rand_state: 1,
            rand_s_state: 0x9E37_79B9,
            clock_start: std::time::Instant::now(),
            time_buffer: 0,
            getenv_buffer: 0,
            console_title: String::new(),
            console_output_cp: 437,
            console_cursor_visible: true,
            console_input: VecDeque::new(),
            named_pipes: BTreeMap::new(),
            pipes_connected: BTreeSet::new(),
            temp_counter: 0,
            vectored_handlers: BTreeMap::new(),
            next_vectored: 1,
            proc_thread_attrs: BTreeMap::new(),
            jobs: BTreeSet::new(),
            timers: BTreeMap::new(),
            named_timers: BTreeMap::new(),
            iocps: BTreeMap::new(),
            iocp_assoc: BTreeMap::new(),
            threadpool_work: BTreeMap::new(),
            threadpool_pending: VecDeque::new(),
            threadpool_timers: BTreeMap::new(),
            threadpool_waits: BTreeMap::new(),
            closed_cleanup_groups: BTreeSet::new(),
            timer_queues: BTreeSet::new(),
            timer_queue_timers: BTreeMap::new(),
            resource_handles: BTreeMap::new(),
        }
    }

    /// Text written to the emulated console so far.
    #[must_use]
    pub fn console_output(&self) -> &str {
        &self.console_output
    }

    /// Drain the console text.
    pub fn take_console_output(&mut self) -> String {
        std::mem::take(&mut self.console_output)
    }

    /// Standard handles `(stdin, stdout, stderr)`.
    #[must_use]
    pub const fn std_handles(&self) -> [u64; 3] {
        self.std_handles
    }

    /// Live mapping objects.
    #[must_use]
    pub fn mapping_count(&self) -> usize {
        self.mappings.len()
    }

    /// Live mapped views.
    #[must_use]
    pub fn view_count(&self) -> usize {
        self.views.len()
    }

    /// Whether `handle` is one of the emulated console handles.
    #[must_use]
    pub fn is_console_handle(&self, handle: u64) -> bool {
        matches!(handle, CONSOLE_STDIN | CONSOLE_STDOUT | CONSOLE_STDERR)
            || self.std_handles.contains(&handle)
    }

    /// Append text to the emulated console and advance its cursor.
    fn append_console(&mut self, text: &str) {
        self.console_output.push_str(text);
        for ch in text.chars() {
            match ch {
                '\n' => {
                    self.console_cursor.0 = 0;
                    self.console_cursor.1 = (self.console_cursor.1 + 1).min(CONSOLE_HEIGHT - 1);
                }
                '\r' => self.console_cursor.0 = 0,
                '\t' => {
                    let x = (i32::from(self.console_cursor.0) / 8 + 1) * 8;
                    self.console_cursor.0 = x.min(i32::from(CONSOLE_WIDTH - 1)) as i16;
                }
                '\u{8}' => self.console_cursor.0 = (self.console_cursor.0 - 1).max(0),
                _ => {
                    self.console_cursor.0 += 1;
                    if self.console_cursor.0 >= CONSOLE_WIDTH {
                        self.console_cursor.0 = 0;
                        self.console_cursor.1 = (self.console_cursor.1 + 1).min(CONSOLE_HEIGHT - 1);
                    }
                }
            }
        }
    }

    /// Pipe id and direction for a handle created by `CreatePipe` or a
    /// named pipe: `(pipe id, can_read, can_write)`.
    #[must_use]
    pub fn pipe_end(&self, handle: u64) -> Option<(u64, bool, bool)> {
        self.pipe_ends
            .get(&handle)
            .map(|end| (end.pipe, end.read || end.duplex, !end.read || end.duplex))
    }

    /// Number of pending console input records.
    #[must_use]
    pub fn console_input_len(&self) -> usize {
        self.console_input.len()
    }

    /// Enqueue one console input record (host input / WriteConsoleInput).
    pub fn push_console_record(&mut self, record: ConsoleInputRecord) {
        self.console_input.push_back(record);
    }

    /// Queue length of an IOCP handle (0 when unknown).
    #[must_use]
    pub fn iocp_len(&self, iocp: u64) -> usize {
        self.iocps.get(&iocp).map_or(0, VecDeque::len)
    }

    /// Pop one completion from an IOCP queue.
    pub fn iocp_try_pop(&mut self, iocp: u64) -> Option<(u64, u64, u64, u32)> {
        self.iocps
            .get_mut(&iocp)?
            .pop_front()
            .map(|entry| (entry.key, entry.overlapped, entry.bytes, entry.error))
    }

    /// Post a file-IO completion to the handle's associated IOCP, when
    /// the handle was associated via `CreateIoCompletionPort`.
    pub fn post_file_completion(
        &mut self,
        file: u64,
        overlapped: u64,
        bytes: u64,
        error: u32,
    ) -> bool {
        let Some(&(iocp, key)) = self.iocp_assoc.get(&file) else {
            return false;
        };
        match self.iocps.get_mut(&iocp) {
            Some(queue) => {
                queue.push_back(IocpCompletion {
                    key,
                    overlapped,
                    bytes,
                    error,
                });
                true
            }
            None => false,
        }
    }

    /// Read from a pipe id.  `None` for an unknown pipe; an empty pipe
    /// returns `Ok(0)` because the emulator cannot block the host (callers
    /// see the same shape as EOF until a write makes data available).
    pub fn read_pipe(&mut self, pipe: u64, out: &mut [u8]) -> Option<std::result::Result<usize, u32>> {
        let Some(pipe) = self.pipes.get_mut(&pipe) else {
            return None;
        };
        if !pipe.read_open {
            return Some(Err(ERROR_INVALID_HANDLE));
        }
        let count = out.len().min(pipe.buffer.len());
        for slot in out.iter_mut().take(count) {
            *slot = pipe.buffer.pop_front().unwrap_or(0);
        }
        Some(Ok(count))
    }

    /// Write to a pipe id.  `None` for an unknown pipe; a closed read end is
    /// `ERROR_BROKEN_PIPE`, a full buffer accepts as many bytes as fit.
    pub fn write_pipe(&mut self, pipe: u64, data: &[u8]) -> Option<std::result::Result<usize, u32>> {
        let Some(pipe) = self.pipes.get_mut(&pipe) else {
            return None;
        };
        if !pipe.read_open {
            return Some(Err(ERROR_BROKEN_PIPE));
        }
        let free = pipe.capacity.saturating_sub(pipe.buffer.len());
        let count = data.len().min(free);
        pipe.buffer.extend(data[..count].iter().copied());
        Some(Ok(count))
    }

    /// Forget per-handle state when a handle closes (pipes, toolhelp
    /// snapshots).  Mapping entries are owned by their handle and live on
    /// in the mapping table, matching the pre-existing model.
    pub fn release_handle(&mut self, handle: u64) {
        self.toolhelp.remove(&handle);
        if let Some(end) = self.pipe_ends.remove(&handle) {
            let mut done = false;
            if let Some(pipe) = self.pipes.get_mut(&end.pipe) {
                if end.read {
                    pipe.read_open = false;
                } else {
                    pipe.write_open = false;
                }
                done = !pipe.read_open && !pipe.write_open;
            }
            if done {
                self.pipes.remove(&end.pipe);
            }
        }
    }

    /// `(start address, parameter)` recorded for a fiber handle.
    #[must_use]
    pub fn fiber_info(&self, handle: u64) -> Option<(u64, u64)> {
        self.fibers.get(&handle).map(|fiber| (fiber.start, fiber.parameter))
    }

    /// Guest stack base of a fiber (0 for a thread-converted fiber).
    #[must_use]
    pub fn fiber_stack(&self, handle: u64) -> Option<u64> {
        self.fibers.get(&handle).map(|fiber| fiber.stack_base)
    }

    /// Current fiber of a thread, if the thread was converted or switched.
    #[must_use]
    pub fn current_fiber(&self, thread_id: u32) -> Option<u64> {
        self.fiber_current.get(&thread_id).copied()
    }

    /// Whether Ctrl+C has been ignored with a NULL handler.
    #[must_use]
    pub fn ctrl_c_ignored(&self) -> bool {
        self.ignore_ctrl_c
    }

    /// Number of registered console control handlers.
    #[must_use]
    pub fn console_ctrl_handler_count(&self) -> usize {
        self.ctrl_handlers.len()
    }

    /// Take the queued console control events (session delivery).
    pub fn take_pending_ctrl_events(&mut self) -> Vec<u32> {
        self.pending_ctrl_events.drain(..).collect()
    }

    /// Snapshot of the registered console control handler addresses.
    #[must_use]
    pub fn ctrl_handlers_snapshot(&self) -> Vec<u64> {
        self.ctrl_handlers.iter().copied().collect()
    }
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

#[cfg(test)]
fn read_ptr(memory: &crate::memory::WindowsMemory, arch: GuestArch, address: u64) -> u64 {
    match arch {
        GuestArch::X64 => memory.read_u64(address).unwrap_or(0),
        GuestArch::X86 => u64::from(memory.read_u32(address).unwrap_or(0)),
    }
}

fn write_ptr(
    memory: &mut crate::memory::WindowsMemory,
    arch: GuestArch,
    address: u64,
    value: u64,
) -> bool {
    if address == 0 {
        return false;
    }
    match arch {
        GuestArch::X64 => memory.write_u64(address, value).is_ok(),
        GuestArch::X86 => memory.write_u32(address, value as u32).is_ok(),
    }
}

fn read_cstring(memory: &crate::memory::WindowsMemory, address: u64, max: usize) -> Option<String> {
    if address == 0 {
        return None;
    }
    memory.read_cstring(address, max).ok()
}

/// Read exactly `cch` UTF-16 units (or up to the first NUL when `cch < 0`).
fn read_wide_n(
    memory: &crate::memory::WindowsMemory,
    address: u64,
    cch: i32,
) -> Option<Vec<u16>> {
    if address == 0 {
        return None;
    }
    let limit = if cch < 0 { 32_768 } else { cch as usize };
    let mut units = Vec::with_capacity(limit.min(4096));
    for index in 0..limit {
        let unit = memory.read_u16(address + (index as u64) * 2).ok()?;
        if cch < 0 && unit == 0 {
            break;
        }
        units.push(unit);
    }
    Some(units)
}

fn wide_to_string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

fn write_wide(
    memory: &mut crate::memory::WindowsMemory,
    address: u64,
    units: &[u16],
) -> bool {
    for (index, unit) in units.iter().enumerate() {
        if memory.write_u16(address + (index as u64) * 2, *unit).is_err() {
            return false;
        }
    }
    true
}

/// Write a wide string honouring `cch` (0 asks for the required size only).
/// Returns the number of UTF-16 units the full string needs, including NUL.
fn write_wide_size(
    memory: &mut crate::memory::WindowsMemory,
    address: u64,
    cch: u64,
    text: &str,
) -> u64 {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    if address == 0 || cch == 0 {
        return units.len() as u64;
    }
    if cch < units.len() as u64 {
        return units.len() as u64;
    }
    if write_wide(memory, address, &units) {
        units.len() as u64
    } else {
        0
    }
}

/// ANSI form of [`write_wide_size`].
fn write_ansi_size(
    memory: &mut crate::memory::WindowsMemory,
    address: u64,
    cch: u64,
    text: &str,
) -> u64 {
    let mut bytes: Vec<u8> = text.bytes().collect();
    bytes.push(0);
    if address == 0 || cch == 0 {
        return bytes.len() as u64;
    }
    if cch < bytes.len() as u64 {
        return bytes.len() as u64;
    }
    if memory.write(address, &bytes).is_ok() {
        bytes.len() as u64
    } else {
        0
    }
}

// ----- locale data ------------------------------------------------------

/// `GetACP`.
fn get_acp(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(ANSI_CODE_PAGE)
}

/// `GetOEMCP`.
fn get_oemcp(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(OEM_CODE_PAGE)
}

/// Known code pages: the ANSI/OEM defaults, UTF-8 and the common DBCS tables.
fn known_code_page(code_page: u32) -> bool {
    matches!(
        code_page,
        437 | 850 | 932 | 936 | 949 | 950 | 1250..=1258 | 20_127 | 28_591 | 65_000 | 65_001
    )
}

/// Lead-byte ranges for the supported DBCS code pages.
fn dbcs_lead_ranges(code_page: u32) -> &'static [(u8, u8)] {
    match code_page {
        932 => &[(0x81, 0x9F), (0xE0, 0xFC)],
        936 | 949 | 950 => &[(0x81, 0xFE)],
        _ => &[],
    }
}

/// `IsDBCSLeadByteEx(CodePage, TestChar)`.
fn is_dbcs_lead_byte_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let code_page = arg(args, 0) as u32;
    let byte = arg(args, 1) as u8;
    let _ = win32;
    u64::from(
        dbcs_lead_ranges(code_page)
            .iter()
            .any(|&(lo, hi)| byte >= lo && byte <= hi),
    )
}

/// `IsDBCSLeadByte(TestChar)` uses the ANSI code page.
fn is_dbcs_lead_byte(win32: &mut Win32, args: &[u64]) -> u64 {
    is_dbcs_lead_byte_ex(win32, &[u64::from(ANSI_CODE_PAGE), arg(args, 0)])
}

/// `GetCPInfo(CodePage, lpCPInfo)`.
fn get_cp_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let code_page = arg(args, 0) as u32;
    let pointer = arg(args, 1);
    if !known_code_page(code_page) || pointer == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let max_char = if dbcs_lead_ranges(code_page).is_empty() {
        1u32
    } else {
        2
    };
    let mut info = [0u8; 18];
    info[0..4].copy_from_slice(&max_char.to_le_bytes());
    info[4] = b'?';
    info[5] = 0;
    let mut at = 6;
    for &(lo, hi) in dbcs_lead_ranges(code_page) {
        if at + 2 <= 18 {
            info[at] = lo;
            info[at + 1] = hi;
            at += 2;
        }
    }
    if win32.memory.write(pointer, &info).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `IsValidCodePage(CodePage)`.
fn is_valid_code_page(_win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(known_code_page(arg(args, 0) as u32))
}

/// `IsValidLocale(Locale, dwFlags)`.
fn is_valid_locale(_win32: &mut Win32, args: &[u64]) -> u64 {
    let lcid = arg(args, 0) as u32;
    u64::from(matches!(
        lcid,
        DEFAULT_LCID | LOCALE_USER_DEFAULT | LOCALE_SYSTEM_DEFAULT | 0x0809
    ))
}

/// `GetUserDefaultLCID`.
fn get_user_default_lcid(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(DEFAULT_LCID)
}

/// `GetSystemDefaultLCID`.
fn get_system_default_lcid(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(DEFAULT_LCID)
}

/// `GetUserDefaultUILanguage`.
fn get_user_default_ui_language(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(DEFAULT_LCID)
}

/// `GetSystemDefaultUILanguage`.
fn get_system_default_ui_language(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(DEFAULT_LCID)
}

/// Locale information table for `en-US` (`LOCALE_*` constants).
#[allow(clippy::match_same_arms)]
fn locale_info(lcid: u32, info_type: u32) -> Option<String> {
    if !matches!(
        lcid,
        DEFAULT_LCID | LOCALE_USER_DEFAULT | LOCALE_SYSTEM_DEFAULT | 0x0809
    ) {
        return None;
    }
    let info = info_type & !LOCALE_RETURN_NUMBER;
    let value = match info {
        0x0001 => "0409",
        0x0002 => "English (United States)",
        0x1001 => "English",
        0x0003 => "ENU",
        0x0004 => "English",
        0x0005 => "1",
        0x0006 => "United States",
        0x1002 => "United States",
        0x0007 => "USA",
        0x0008 => "United States",
        0x0009 => "0409",
        0x000A => "1",
        0x000B => "437",
        0x1004 => "1252",
        0x1011 => "10000",
        0x000C => ",",
        0x000D => "1",
        0x000E => ".",
        0x000F => ",",
        0x0010 => "3;0",
        0x0011 => "2",
        0x0012 => "1",
        0x0013 => "0123456789",
        0x0014 => "$",
        0x0015 => "USD",
        0x0016 => ",",
        0x0017 => ".",
        0x0018 => "$",
        0x001D => "/",
        0x001E => ":",
        0x001F => "M/d/yyyy",
        0x0020 => "dddd, MMMM d, yyyy",
        0x1003 => "h:mm:ss tt",
        0x0028 => "AM",
        0x0029 => "PM",
        0x0059 => "en",
        0x005A => "US",
        0x1014 => "1",
        _ => return None,
    };
    Some(value.to_owned())
}

/// `GetLocaleInfoW(Locale, LCType, lpLCData, cchData)`.
fn get_locale_info_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let lcid = arg(args, 0) as u32;
    let info_type = arg(args, 1) as u32;
    let pointer = arg(args, 2);
    let cch = arg(args, 3);
    let Some(value) = locale_info(lcid, info_type) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    if info_type & LOCALE_RETURN_NUMBER != 0 {
        let number: u32 = value.parse().unwrap_or(0);
        if pointer == 0 || cch == 0 {
            return 4;
        }
        if cch < 4 {
            win32.last_error = ERROR_INSUFFICIENT_BUFFER;
            return 0;
        }
        if win32.memory.write_u32(pointer, number).is_err() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        win32.last_error = 0;
        return 4;
    }
    let written = write_wide_size(&mut win32.memory, pointer, cch, &value);
    if written != 0 {
        win32.last_error = 0;
    }
    written
}

/// `GetLocaleInfoA`.
fn get_locale_info_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let lcid = arg(args, 0) as u32;
    let info_type = arg(args, 1) as u32;
    let pointer = arg(args, 2);
    let cch = arg(args, 3);
    let Some(value) = locale_info(lcid, info_type) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    if info_type & LOCALE_RETURN_NUMBER != 0 {
        return get_locale_info_w(win32, args);
    }
    let written = write_ansi_size(&mut win32.memory, pointer, cch, &value);
    if written != 0 {
        win32.last_error = 0;
    }
    written
}

/// `GetStringTypeW(dwInfoType, lpSrcStr, cchSrc, lpCharType)`.
fn get_string_type_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let info_type = arg(args, 0) as u32;
    let source = arg(args, 1);
    let cch = arg(args, 2) as i32;
    let out = arg(args, 3);
    if out == 0 || !matches!(info_type, 1..=4) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let Some(units) = read_wide_n(&win32.memory, source, cch) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    for (index, &unit) in units.iter().enumerate() {
        let value: u16 = match info_type {
            // CT_CTYPE1
            1 => {
                let ch = char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}');
                let mut bits = 0u16;
                if ch.is_uppercase() {
                    bits |= 0x0001; // C1_UPPER
                }
                if ch.is_lowercase() {
                    bits |= 0x0002; // C1_LOWER
                }
                if ch.is_numeric() {
                    bits |= 0x0004; // C1_DIGIT
                }
                if ch.is_whitespace() {
                    bits |= 0x0008; // C1_SPACE
                }
                if ch.is_ascii_punctuation() || (!ch.is_alphanumeric() && !ch.is_whitespace() && !ch.is_control()) {
                    bits |= 0x0010; // C1_PUNCT
                }
                if ch.is_control() {
                    bits |= 0x0020; // C1_CNTRL
                }
                if matches!(ch, ' ' | '\t') {
                    bits |= 0x0040; // C1_BLANK
                }
                if ch.is_ascii_hexdigit() {
                    bits |= 0x0080; // C1_XDIGIT
                }
                if ch.is_alphabetic() {
                    bits |= 0x0100; // C1_ALPHA
                }
                bits
            }
            // CT_CTYPE2 (layout): left-to-right for ASCII.
            2 => 1,
            // CT_CTYPE3 and CT_CTYPE4: no meaningful classification yet.
            _ => 0,
        };
        if win32.memory.write_u16(out + (index as u64) * 2, value).is_err() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    }
    win32.last_error = 0;
    1
}

/// `GetStringTypeA` converts the ANSI input to UTF-16 and reuses the wide
/// classifier.
fn get_string_type_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let info_type = arg(args, 0);
    let source = arg(args, 2);
    let cch = arg(args, 3) as i32;
    let out = arg(args, 4);
    let Some(text) = read_cstring(&win32.memory, source, if cch < 0 { 32_768 } else { cch as usize })
    else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    let scratch = match win32.memory.allocate(
        u64::try_from(units.len().max(1) * 2).unwrap_or(2),
        Protect::ReadWrite,
    ) {
        Ok(scratch) => scratch,
        Err(_) => {
            win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
            return 0;
        }
    };
    let _ = write_wide(&mut win32.memory, scratch, &units);
    let result = get_string_type_w(
        win32,
        &[info_type, scratch, units.len() as u64, out],
    );
    let _ = win32.memory.free(scratch);
    result
}

/// `LCMapStringW(Locale, dwMapFlags, lpSrcStr, cchSrc, lpDestStr, cchDest)`.
fn lcmap_string_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let lcid = arg(args, 0) as u32;
    let flags = arg(args, 1) as u32;
    let source = arg(args, 2);
    let cch_src = arg(args, 3) as i32;
    let dest = arg(args, 4);
    let cch_dest = arg(args, 5);
    if !matches!(
        lcid,
        DEFAULT_LCID | LOCALE_USER_DEFAULT | LOCALE_SYSTEM_DEFAULT | 0x0809
    ) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    const LCMAP_LOWERCASE: u32 = 0x0000_0100;
    const LCMAP_UPPERCASE: u32 = 0x0000_0200;
    const LCMAP_SORTKEY: u32 = 0x0000_0400;
    const LCMAP_BYTEREV: u32 = 0x0000_0800;
    const KNOWN: u32 = LCMAP_LOWERCASE | LCMAP_UPPERCASE | LCMAP_SORTKEY | LCMAP_BYTEREV;
    if flags & !KNOWN != 0 {
        win32.last_error = ERROR_INVALID_FLAGS;
        return 0;
    }
    let Some(units) = read_wide_n(&win32.memory, source, cch_src) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let include_nul = cch_src < 0;
    let text = wide_to_string(&units);
    if flags & LCMAP_SORTKEY != 0 {
        // A simple case-folded primary sort key: big-endian UTF-16 weights
        // followed by a zero terminator. Opaque to callers, stable across
        // comparisons with memcmp, which is all applications rely on.
        let mut key: Vec<u8> = Vec::with_capacity(units.len() * 2 + 2);
        for ch in text.chars() {
            for folded in ch.to_lowercase() {
                for unit in folded.to_string().encode_utf16() {
                    key.extend_from_slice(&unit.to_be_bytes());
                }
            }
        }
        if flags & LCMAP_BYTEREV != 0 {
            key.reverse();
        }
        key.extend_from_slice(&[0, 0]);
        if dest == 0 || cch_dest == 0 {
            return key.len() as u64;
        }
        if cch_dest < key.len() as u64 {
            win32.last_error = ERROR_INSUFFICIENT_BUFFER;
            return 0;
        }
        if win32.memory.write(dest, &key).is_err() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        return key.len() as u64;
    }
    let mapped: String = if flags & LCMAP_LOWERCASE != 0 {
        text.to_lowercase()
    } else if flags & LCMAP_UPPERCASE != 0 {
        text.to_uppercase()
    } else {
        text
    };
    let mut out: Vec<u16> = mapped.encode_utf16().collect();
    if include_nul {
        out.push(0);
    }
    if dest == 0 || cch_dest == 0 {
        return out.len() as u64;
    }
    if cch_dest < out.len() as u64 {
        win32.last_error = ERROR_INSUFFICIENT_BUFFER;
        return 0;
    }
    if write_wide(&mut win32.memory, dest, &out) {
        win32.last_error = 0;
        out.len() as u64
    } else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        0
    }
}

/// `LCMapStringA` converts to UTF-16, maps, and writes ANSI back.
fn lcmap_string_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let source = arg(args, 2);
    let cch_src = arg(args, 3) as i32;
    let Some(text) = read_cstring(
        &win32.memory,
        source,
        if cch_src < 0 { 32_768 } else { cch_src.max(0) as usize },
    ) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    let scratch = match win32
        .memory
        .allocate(u64::try_from(units.len().max(1) * 2).unwrap_or(2), Protect::ReadWrite)
    {
        Ok(scratch) => scratch,
        Err(_) => return 0,
    };
    let _ = write_wide(&mut win32.memory, scratch, &units);
    // Ask for the required size first, then map into a temporary wide buffer.
    let dest = arg(args, 4);
    let cch_dest = arg(args, 5);
    let required = lcmap_string_w(
        win32,
        &[arg(args, 0), arg(args, 1), scratch, units.len() as u64, 0, 0],
    );
    if required == 0 || dest == 0 || cch_dest == 0 {
        let _ = win32.memory.free(scratch);
        return required;
    }
    let wide = match win32
        .memory
        .allocate((required.max(1)) * 2, Protect::ReadWrite)
    {
        Ok(wide) => wide,
        Err(_) => {
            let _ = win32.memory.free(scratch);
            return 0;
        }
    };
    let written = lcmap_string_w(
        win32,
        &[
            arg(args, 0),
            arg(args, 1),
            scratch,
            units.len() as u64,
            wide,
            required,
        ],
    );
    let mut out = Vec::new();
    if written != 0 {
        for index in 0..written {
            let unit = win32.memory.read_u16(wide + index * 2).unwrap_or(0);
            if unit == 0 {
                break;
            }
            out.push(unit as u8);
        }
    }
    let _ = win32.memory.free(wide);
    let _ = win32.memory.free(scratch);
    if out.len() as u64 >= cch_dest {
        win32.last_error = ERROR_INSUFFICIENT_BUFFER;
        return 0;
    }
    out.push(0);
    let _ = win32.memory.write(dest, &out);
    out.len() as u64
}

/// `CompareStringW(Locale, dwCmpFlags, lpString1, cchCount1, lpString2, cchCount2)`.
fn compare_string_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let lcid = arg(args, 0) as u32;
    let flags = arg(args, 1) as u32;
    let s1 = arg(args, 2);
    let c1 = arg(args, 3) as i32;
    let s2 = arg(args, 4);
    let c2 = arg(args, 5) as i32;
    if !matches!(
        lcid,
        DEFAULT_LCID | LOCALE_USER_DEFAULT | LOCALE_SYSTEM_DEFAULT | 0x0809
    ) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    const NORM_IGNORECASE: u32 = 0x0000_0001;
    const NORM_IGNORENONSPACE: u32 = 0x0000_0002;
    const NORM_IGNORESYMBOLS: u32 = 0x0000_0004;
    let (Some(a), Some(b)) = (
        read_wide_n(&win32.memory, s1, c1),
        read_wide_n(&win32.memory, s2, c2),
    ) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let mut text_a = wide_to_string(&a);
    let mut text_b = wide_to_string(&b);
    if flags & NORM_IGNORECASE != 0 {
        text_a = text_a.to_lowercase();
        text_b = text_b.to_lowercase();
    }
    if flags & NORM_IGNORESYMBOLS != 0 {
        let strip = |text: &str| -> String {
            text.chars()
                .filter(|c| !matches!(c, '!'..='/' | ':'..='@' | '['..='`' | '{'..='~'))
                .collect()
        };
        text_a = strip(&text_a);
        text_b = strip(&text_b);
    }
    if flags & NORM_IGNORENONSPACE != 0 {
        let strip = |text: &str| -> String {
            text.chars()
                .filter(|c| !matches!(*c, '\u{0300}'..='\u{036F}'))
                .collect()
        };
        text_a = strip(&text_a);
        text_b = strip(&text_b);
    }
    win32.last_error = 0;
    match text_a.cmp(&text_b) {
        std::cmp::Ordering::Less => 1,    // CSTR_LESS_THAN
        std::cmp::Ordering::Equal => 2,   // CSTR_EQUAL
        std::cmp::Ordering::Greater => 3, // CSTR_GREATER_THAN
    }
}

/// `CompareStringA` converts both operands and reuses the wide comparison.
fn compare_string_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let lcid = arg(args, 0);
    let flags = arg(args, 1);
    let s1 = arg(args, 2);
    let c1 = arg(args, 3) as i32;
    let s2 = arg(args, 4);
    let c2 = arg(args, 5) as i32;
    let (Some(a), Some(b)) = (
        read_cstring(&win32.memory, s1, if c1 < 0 { 32_768 } else { c1.max(0) as usize }),
        read_cstring(&win32.memory, s2, if c2 < 0 { 32_768 } else { c2.max(0) as usize }),
    ) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let au: Vec<u16> = a.encode_utf16().collect();
    let bu: Vec<u16> = b.encode_utf16().collect();
    let size = (au.len() + bu.len() + 2) as u64 * 2;
    let Ok(scratch) = win32.memory.allocate(size, Protect::ReadWrite) else {
        return 0;
    };
    let _ = write_wide(&mut win32.memory, scratch, &au);
    let _ = write_wide(&mut win32.memory, scratch + au.len() as u64 * 2 + 2, &bu);
    let result = compare_string_w(
        win32,
        &[
            lcid,
            flags,
            scratch,
            au.len() as u64,
            scratch + au.len() as u64 * 2 + 2,
            bu.len() as u64,
        ],
    );
    let _ = win32.memory.free(scratch);
    result
}

/// `EnumSystemLocalesW(lpLocaleEnumProc, dwFlags)` needs guest callbacks,
/// which the session owns; when no session interception is present this
/// reports the missing capability instead of pretending the callback ran.
fn enum_system_locales_w(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 120; // ERROR_CALL_NOT_IMPLEMENTED
    0
}

/// Locale names enumerated by `EnumSystemLocalesA/W` (LCID hex form).
pub const ENUMERABLE_LOCALES: &[&str] = &["00000409"];

// ----- file information and search --------------------------------------

/// Read a path argument as a wide or ANSI guest string.
fn read_path_arg(win32: &Win32, args: &[u64], index: usize, wide: bool) -> Option<String> {
    if wide {
        read_wide_n(&win32.memory, arg(args, index), -1).map(|units| wide_to_string(&units))
    } else {
        read_cstring(&win32.memory, arg(args, index), 4096)
    }
}

/// `GetFileAttributesExW/A(lpFileName, fInfoLevelId, lpFileInformation)`.
fn get_file_attributes_ex(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let path = match read_path_arg(win32, args, 0, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let level = arg(args, 1) as u32;
    let out = arg(args, 2);
    if level != 0 || out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let info = match win32.files.stat_info(&path) {
        Ok(info) => info,
        Err(error) => {
            win32.last_error = error.win32_code();
            return 0;
        }
    };
    let attrs: u32 = if info.is_dir {
        0x10
    } else if info.readonly {
        0x21
    } else {
        0x20
    };
    let filetime = ((info.mtime_unix.max(0) as u64) + 11_644_473_600) * 10_000_000;
    let mut bytes = [0u8; 36];
    bytes[0..4].copy_from_slice(&attrs.to_le_bytes());
    bytes[4..12].copy_from_slice(&filetime.to_le_bytes());
    bytes[12..20].copy_from_slice(&filetime.to_le_bytes());
    bytes[20..28].copy_from_slice(&filetime.to_le_bytes());
    bytes[28..32].copy_from_slice(&((info.size >> 32) as u32).to_le_bytes());
    bytes[32..36].copy_from_slice(&(info.size as u32).to_le_bytes());
    if win32.memory.write(out, &bytes).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `GetFileAttributesExW`.
fn get_file_attributes_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    get_file_attributes_ex(win32, args, true)
}

/// `GetFileAttributesExA`.
fn get_file_attributes_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    get_file_attributes_ex(win32, args, false)
}

/// `FindFirstFileExW` forwards to the standard search using the file-name
/// argument and the `WIN32_FIND_DATA` output (the third parameter); the
/// info level and search operation are validated.
fn find_first_file_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let level = arg(args, 1) as u32;
    let search_op = arg(args, 3) as u32;
    if level != 0 || search_op != 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return u64::MAX;
    }
    win32.find_first_file(&[arg(args, 0), arg(args, 2)], true)
}

/// `FindFirstFileExA`.
fn find_first_file_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let level = arg(args, 1) as u32;
    let search_op = arg(args, 3) as u32;
    if level != 0 || search_op != 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return u64::MAX;
    }
    win32.find_first_file(&[arg(args, 0), arg(args, 2)], false)
}

/// `GetTempPathW(nBufferLength, lpBuffer)`.
fn get_temp_path_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let length = arg(args, 0);
    let buffer = arg(args, 1);
    let mut path = win32
        .env
        .get("TMP")
        .or_else(|| win32.env.get("TEMP"))
        .or_else(|| win32.env.get("USERPROFILE"))
        .map_or_else(|| "C:\\Windows".to_owned(), str::to_owned);
    if !path.ends_with('\\') {
        path.push('\\');
    }
    let required = path.encode_utf16().count() as u64 + 1;
    if buffer == 0 || length < required {
        win32.last_error = if buffer == 0 {
            ERROR_INVALID_PARAMETER
        } else {
            ERROR_INSUFFICIENT_BUFFER
        };
        return required;
    }
    write_wide_size(&mut win32.memory, buffer, length, &path);
    win32.last_error = 0;
    path.encode_utf16().count() as u64
}

/// `GetTempPathA`.
fn get_temp_path_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let length = arg(args, 0);
    let buffer = arg(args, 1);
    let mut path = win32
        .env
        .get("TMP")
        .or_else(|| win32.env.get("TEMP"))
        .or_else(|| win32.env.get("USERPROFILE"))
        .map_or_else(|| "C:\\Windows".to_owned(), str::to_owned);
    if !path.ends_with('\\') {
        path.push('\\');
    }
    let required = path.len() as u64 + 1;
    if buffer == 0 || length < required {
        win32.last_error = if buffer == 0 {
            ERROR_INVALID_PARAMETER
        } else {
            ERROR_INSUFFICIENT_BUFFER
        };
        return required;
    }
    write_ansi_size(&mut win32.memory, buffer, length, &path);
    win32.last_error = 0;
    path.len() as u64
}

/// Resolve a guest path to its host path through the sandbox policy.
fn host_path(win32: &Win32, guest: &str) -> Result<std::path::PathBuf, u32> {
    win32
        .files
        .policy()
        .resolve(guest)
        .map(|resolved| resolved.host_path)
        .map_err(crate::files::FileError::win32_code)
}

/// `MoveFileExW/A(lpExistingFileName, lpNewFileName, dwFlags)`.
fn move_file_ex(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let from = match read_path_arg(win32, args, 0, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let to = match read_path_arg(win32, args, 1, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let flags = arg(args, 2) as u32;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_COPY_ALLOWED: u32 = 0x2;
    const MOVEFILE_DELAY_UNTIL_REBOOT: u32 = 0x4;
    if flags & MOVEFILE_DELAY_UNTIL_REBOOT != 0 {
        // Registered for the next boot; nothing to do in this process.
        win32.last_error = 0;
        return 1;
    }
    let host_from = match host_path(win32, &from) {
        Ok(path) => path,
        Err(error) => {
            win32.last_error = error;
            return 0;
        }
    };
    let host_to = match host_path(win32, &to) {
        Ok(path) => path,
        Err(error) => {
            win32.last_error = error;
            return 0;
        }
    };
    if host_to.exists() && flags & MOVEFILE_REPLACE_EXISTING == 0 {
        win32.last_error = ERROR_ALREADY_EXISTS;
        return 0;
    }
    match std::fs::rename(&host_from, &host_to) {
        Ok(()) => {
            win32.last_error = 0;
            1
        }
        Err(_error) if flags & MOVEFILE_COPY_ALLOWED != 0 && host_from.is_file() => {
            match std::fs::copy(&host_from, &host_to) {
                Ok(_) => {
                    let _ = std::fs::remove_file(&host_from);
                    win32.last_error = 0;
                    1
                }
                Err(copy_error) => {
                    win32.last_error = io_error_code(&copy_error);
                    0
                }
            }
        }
        Err(error) => {
            win32.last_error = io_error_code(&error);
            0
        }
    }
}

/// `MoveFileExW`.
fn move_file_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    move_file_ex(win32, args, true)
}

/// `MoveFileExA`.
fn move_file_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    move_file_ex(win32, args, false)
}

/// Map an `std::io::Error` to the Win32 code the guest expects.
fn io_error_code(error: &std::io::Error) -> u32 {
    match error.kind() {
        std::io::ErrorKind::NotFound => ERROR_FILE_NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => ERROR_ACCESS_DENIED,
        std::io::ErrorKind::AlreadyExists => ERROR_ALREADY_EXISTS,
        std::io::ErrorKind::InvalidInput => ERROR_INVALID_NAME,
        std::io::ErrorKind::WriteZero | std::io::ErrorKind::StorageFull => ERROR_DISK_FULL,
        _ => error.raw_os_error().map_or(ERROR_INVALID_FUNCTION, |code| code as u32),
    }
}

/// `CopyFileW/A(lpExistingFileName, lpNewFileName, bFailIfExists)`.
fn copy_file(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let from = match read_path_arg(win32, args, 0, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let to = match read_path_arg(win32, args, 1, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let fail_if_exists = arg(args, 2) != 0;
    let host_from = match host_path(win32, &from) {
        Ok(path) => path,
        Err(error) => {
            win32.last_error = error;
            return 0;
        }
    };
    let host_to = match host_path(win32, &to) {
        Ok(path) => path,
        Err(error) => {
            win32.last_error = error;
            return 0;
        }
    };
    if fail_if_exists && host_to.exists() {
        win32.last_error = ERROR_ALREADY_EXISTS;
        return 0;
    }
    match std::fs::copy(&host_from, &host_to) {
        Ok(_) => {
            win32.last_error = 0;
            1
        }
        Err(error) => {
            win32.last_error = io_error_code(&error);
            0
        }
    }
}

/// `CopyFileW`.
fn copy_file_w(win32: &mut Win32, args: &[u64]) -> u64 {
    copy_file(win32, args, true)
}

/// `CopyFileA`.
fn copy_file_a(win32: &mut Win32, args: &[u64]) -> u64 {
    copy_file(win32, args, false)
}

/// Read the 64-bit offset from a guest `OVERLAPPED` (Offset/OffsetHigh union).
fn overlapped_offset(win32: &Win32, pointer: u64) -> Option<u64> {
    if pointer == 0 {
        return None;
    }
    let at = match win32.arch() {
        GuestArch::X64 => pointer + 16,
        GuestArch::X86 => pointer + 8,
    };
    let low = win32.memory.read_u32(at).ok()?;
    let high = win32.memory.read_u32(at + 4).ok()?;
    Some((u64::from(high) << 32) | u64::from(low))
}

/// Whether `candidate` conflicts with an existing lock.
fn lock_conflicts(existing: &[FileLock], candidate: FileLock) -> bool {
    existing.iter().any(|lock| {
        let overlap = candidate.offset < lock.offset.saturating_add(lock.length)
            && lock.offset < candidate.offset.saturating_add(candidate.length);
        overlap && (candidate.exclusive || lock.exclusive)
    })
}

/// `LockFileEx(hFile, dwFlags, dwReserved, nNumberOfBytesToLockLow,
/// nNumberOfBytesToLockHigh, lpOverlapped)`.
fn lock_file_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let flags = arg(args, 1) as u32;
    let length = (arg(args, 4) << 32) | (arg(args, 3) & 0xFFFF_FFFF);
    let Some(offset) = overlapped_offset(win32, arg(args, 5)) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    if !win32.files.is_open(handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let exclusive = flags & 0x2 != 0; // LOCKFILE_EXCLUSIVE_LOCK
    let fail_immediately = flags & 0x1 != 0; // LOCKFILE_FAIL_IMMEDIATELY
    let candidate = FileLock {
        offset,
        length: length.max(1),
        exclusive,
    };
    let conflicted = {
        let locks = win32.k32.locks.entry(handle).or_default();
        if lock_conflicts(locks, candidate) {
            true
        } else {
            locks.push(candidate);
            false
        }
    };
    if conflicted {
        win32.last_error = ERROR_LOCK_VIOLATION;
        return 0;
    }
    let _ = fail_immediately;
    win32.last_error = 0;
    1
}

/// `UnlockFileEx(hFile, dwReserved, nNumberOfBytesToUnlockLow,
/// nNumberOfBytesToUnlockHigh, lpOverlapped)`.
fn unlock_file_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let length = (arg(args, 3) << 32) | (arg(args, 2) & 0xFFFF_FFFF);
    let Some(offset) = overlapped_offset(win32, arg(args, 4)) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let removed = {
        let Some(locks) = win32.k32.locks.get_mut(&handle) else {
            win32.last_error = ERROR_LOCK_VIOLATION;
            return 0;
        };
        let before = locks.len();
        locks.retain(|lock| {
            !(lock.offset == offset && (length == 0 || lock.length == length.max(1)))
        });
        locks.len() != before
    };
    if !removed {
        win32.last_error = ERROR_LOCK_VIOLATION;
        return 0;
    }
    win32.last_error = 0;
    1
}

// ----- mapping objects --------------------------------------------------

const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_WRITECOPY: u32 = 0x08;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const FILE_MAP_WRITE: u32 = 0x0002;
const FILE_MAP_COPY: u32 = 0x0001;

const MAX_MAPPING_BYTES: u64 = 256 * 1024 * 1024;

fn mapping_writable(protect: u32, access: u32) -> bool {
    matches!(protect, PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE)
        || access & FILE_MAP_WRITE != 0
        || access & FILE_MAP_COPY != 0
}

/// `CreateFileMappingW(hFile, lpAttributes, flProtect, dwMaximumSizeHigh,
/// dwMaximumSizeLow, lpName)`.
fn create_file_mapping_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let file = arg(args, 0);
    let protect = arg(args, 2) as u32;
    let high = arg(args, 3);
    let low = arg(args, 4);
    let name_ptr = arg(args, 5);
    let invalid = invalid_handle(win32.arch());
    if !matches!(
        protect,
        PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE
    ) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let requested = (high << 32) | (low & 0xFFFF_FFFF);
    let anonymous = file == invalid || file == 0;
    let (file_handle, file_size) = if anonymous {
        (None, 0)
    } else {
        match win32.files.size(file) {
            Ok(size) => (Some(file), size),
            Err(_) => {
                win32.last_error = ERROR_INVALID_HANDLE;
                return 0;
            }
        }
    };
    let size = if requested != 0 {
        requested
    } else if anonymous {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    } else {
        file_size
    };
    if size > MAX_MAPPING_BYTES {
        win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return 0;
    }
    let name = if name_ptr != 0 {
        read_wide_n(&win32.memory, name_ptr, -1).map(|units| wide_to_string(&units))
    } else {
        None
    };
    if let Some(name) = &name {
        if let Some(&existing) = win32.k32.mapping_names.get(name) {
            if win32.k32.mappings.contains_key(&existing) {
                win32.last_error = ERROR_ALREADY_EXISTS;
                return existing;
            }
        }
    }
    let mut data = vec![0u8; size as usize];
    if let Some(file) = file_handle {
        let position = win32.files.tell(file).unwrap_or(0);
        let _ = win32.files.seek(file, 0, 0);
        let mut total = 0usize;
        while total < data.len() {
            match win32.files.read(file, &mut data[total..]) {
                Ok(0) | Err(_) => break,
                Ok(read) => total += read,
            }
        }
        let _ = win32.files.seek(file, i64::try_from(position).unwrap_or(i64::MAX), 0);
    }
    let writable = mapping_writable(protect, 0);
    let handle = win32.handles.insert(KernelObject::File {
        name: format!("mapping:{}", name.as_deref().unwrap_or("<anonymous>")),
    });
    win32.k32.mappings.insert(
        handle,
        Mapping {
            size,
            data,
            writable,
            file: file_handle,
            views: BTreeSet::new(),
        },
    );
    if let Some(name) = name {
        win32.k32.mapping_names.insert(name, handle);
    }
    win32.last_error = 0;
    handle
}

/// `CreateFileMappingA`.
fn create_file_mapping_a(win32: &mut Win32, args: &[u64]) -> u64 {
    create_file_mapping_w(win32, args)
}

/// `OpenFileMappingW(dwDesiredAccess, bInheritHandle, lpName)`.
fn open_file_mapping_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let name_units = match read_wide_n(&win32.memory, arg(args, 2), -1) {
        Some(units) => units,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let name = wide_to_string(&name_units);
    match win32.k32.mapping_names.get(&name).copied() {
        Some(handle) if win32.k32.mappings.contains_key(&handle) => {
            win32.last_error = 0;
            handle
        }
        _ => {
            win32.last_error = ERROR_FILE_NOT_FOUND;
            0
        }
    }
}

/// `OpenFileMappingA`.
fn open_file_mapping_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = match read_cstring(&win32.memory, arg(args, 2), 4096) {
        Some(name) => name,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    match win32.k32.mapping_names.get(&name).copied() {
        Some(handle) if win32.k32.mappings.contains_key(&handle) => {
            win32.last_error = 0;
            handle
        }
        _ => {
            win32.last_error = ERROR_FILE_NOT_FOUND;
            0
        }
    }
}

/// Map a view, optionally at a requested address (`MapViewOfFileEx`).
fn map_view(win32: &mut Win32, args: &[u64], fixed: bool) -> u64 {
    let handle = arg(args, 0);
    let access = arg(args, 1) as u32;
    let offset = (arg(args, 2) << 32) | (arg(args, 3) & 0xFFFF_FFFF);
    let count = arg(args, 4);
    let hint = if fixed { arg(args, 5) } else { 0 };
    let Some(mapping) = win32.k32.mappings.get(&handle) else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    if offset > mapping.size {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let available = mapping.size - offset;
    let size = if count == 0 {
        available
    } else {
        count.min(available)
    };
    if size == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let bytes = mapping.data
        [offset as usize..(offset + size) as usize]
        .to_vec();
    let writable = mapping_writable(0, access);
    let base = if hint != 0 {
        match win32.memory.reserve(hint, size) {
            Ok(reserved) => match win32.memory.commit(reserved, size, Protect::ReadWrite) {
                Ok(()) => reserved,
                Err(_) => {
                    win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
                    return 0;
                }
            },
            Err(_) => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    } else {
        match win32.memory.allocate(size, Protect::ReadWrite) {
            Ok(base) => base,
            Err(_) => {
                win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
                return 0;
            }
        }
    };
    if win32.memory.write(base, &bytes).is_err() {
        let _ = win32.memory.free(base);
        win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return 0;
    }
    if !writable {
        let _ = win32.memory.protect(base, size, Protect::Read);
    }
    win32.k32.views.insert(
        base,
        View {
            mapping: handle,
            base,
            size,
            offset,
            writable,
        },
    );
    if let Some(mapping) = win32.k32.mappings.get_mut(&handle) {
        mapping.views.insert(base);
    }
    win32.last_error = 0;
    base
}

/// `MapViewOfFile(hFileMappingObject, dwDesiredAccess, dwFileOffsetHigh,
/// dwFileOffsetLow, dwNumberOfBytesToMap)`.
fn map_view_of_file(win32: &mut Win32, args: &[u64]) -> u64 {
    map_view(win32, args, false)
}

/// `MapViewOfFileEx` with an optional base-address hint.
fn map_view_of_file_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    map_view(win32, args, true)
}

/// Copy a view's bytes back into its mapping (and the backing file).
fn flush_view(win32: &mut Win32, view: View, from: u64, count: u64) -> bool {
    if !view.writable {
        return true;
    }
    let start = from.saturating_sub(view.base);
    let length = count.min(view.size.saturating_sub(start)).max(1);
    let mut bytes = vec![0u8; length as usize];
    if win32.memory.read(from, &mut bytes).is_err() {
        return false;
    }
    let mut file_data = None;
    if let Some(mapping) = win32.k32.mappings.get_mut(&view.mapping) {
        let offset = view.offset.saturating_add(start) as usize;
        if offset + bytes.len() <= mapping.data.len() {
            mapping.data[offset..offset + bytes.len()].copy_from_slice(&bytes);
        }
        if mapping.writable {
            file_data = mapping.file.map(|file| (file, mapping.data.clone()));
        }
    }
    if let Some((file, data)) = file_data {
        if win32.files.is_open(file) {
            let position = win32.files.tell(file).unwrap_or(0);
            let _ = win32.files.seek(file, 0, 0);
            let _ = win32.files.write(file, &data);
            let _ = win32.files.seek(file, i64::try_from(position).unwrap_or(i64::MAX), 0);
        }
    }
    true
}

/// `UnmapViewOfFile(lpBaseAddress)`.
fn unmap_view_of_file(win32: &mut Win32, args: &[u64]) -> u64 {
    let base = arg(args, 0);
    let Some(view) = win32.k32.views.remove(&base) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let flushed = flush_view(win32, view, view.base, view.size);
    let _ = win32.memory.free(base);
    if let Some(mapping) = win32.k32.mappings.get_mut(&view.mapping) {
        mapping.views.remove(&base);
    }
    win32.last_error = if flushed { 0 } else { ERROR_INVALID_PARAMETER };
    u64::from(flushed)
}

/// `FlushViewOfFile(lpBaseAddress, dwNumberOfBytesToFlush)`.
fn flush_view_of_file(win32: &mut Win32, args: &[u64]) -> u64 {
    let address = arg(args, 0);
    let count = arg(args, 1);
    let Some(view) = win32
        .k32
        .views
        .values()
        .copied()
        .find(|view| address >= view.base && address < view.base + view.size)
    else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let count = if count == 0 {
        view.base + view.size - address
    } else {
        count
    };
    if flush_view(win32, view, address, count) {
        win32.last_error = 0;
        1
    } else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        0
    }
}

// ----- console and environment ------------------------------------------

fn std_index(nstd: u32) -> Option<usize> {
    match nstd {
        STD_INPUT_HANDLE => Some(0),
        STD_OUTPUT_HANDLE => Some(1),
        STD_ERROR_HANDLE => Some(2),
        _ => None,
    }
}

fn is_console_handle(win32: &Win32, handle: u64) -> bool {
    win32.k32.is_console_handle(handle)
}

/// `GetStdHandle(nStdHandle)`.
fn get_std_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    match std_index(arg(args, 0) as u32) {
        Some(index) => {
            win32.last_error = 0;
            win32.k32.std_handles[index]
        }
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            invalid_handle(win32.arch())
        }
    }
}

/// `SetStdHandle(nStdHandle, hHandle)`.
fn set_std_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    match std_index(arg(args, 0) as u32) {
        Some(index) => {
            win32.k32.std_handles[index] = arg(args, 1);
            win32.last_error = 0;
            1
        }
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }
}

/// `WriteConsoleW(hConsoleOutput, lpBuffer, nNumberOfCharsToWrite,
/// lpNumberOfCharsWritten, lpReserved)`.
fn write_console_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let buffer = arg(args, 1);
    let count = arg(args, 2);
    let written = arg(args, 3);
    if !is_console_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let mut units = Vec::with_capacity(count as usize);
    for index in 0..count {
        units.push(win32.memory.read_u16(buffer + index * 2).unwrap_or(0));
    }
    win32.k32.append_console(&String::from_utf16_lossy(&units));
    if written != 0 {
        let _ = win32.memory.write_u32(written, count as u32);
    }
    win32.last_error = 0;
    1
}

/// `WriteConsoleA`.
fn write_console_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let buffer = arg(args, 1);
    let count = arg(args, 2);
    let written = arg(args, 3);
    if !is_console_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let mut bytes = vec![0u8; count as usize];
    if count != 0 && win32.memory.read(buffer, &mut bytes).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.k32.append_console(&String::from_utf8_lossy(&bytes));
    if written != 0 {
        let _ = win32.memory.write_u32(written, count as u32);
    }
    win32.last_error = 0;
    1
}

/// `ReadConsoleW(hConsoleInput, lpBuffer, nNumberOfCharsToRead,
/// lpNumberOfCharsRead, pInputControl)`: an attached console with no input
/// source reports an immediate EOF (zero characters read).
fn read_console_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let read = arg(args, 3);
    if !is_console_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if read != 0 {
        let _ = win32.memory.write_u32(read, 0);
    }
    win32.last_error = 0;
    1
}

/// `ReadConsoleA`.
fn read_console_a(win32: &mut Win32, args: &[u64]) -> u64 {
    read_console_w(win32, args)
}

/// `GetConsoleMode(hConsoleHandle, lpMode)`.
fn get_console_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let out = arg(args, 1);
    if !is_console_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let mode = if win32.k32.std_handles[0] == handle {
        win32.k32.console_mode_in
    } else {
        win32.k32.console_mode_out
    };
    if out == 0 || win32.memory.write_u32(out, mode).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `SetConsoleMode(hConsoleHandle, dwMode)`.
fn set_console_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let mode = arg(args, 1) as u32;
    if !is_console_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if win32.k32.std_handles[0] == handle {
        win32.k32.console_mode_in = mode;
    } else {
        win32.k32.console_mode_out = mode;
    }
    win32.last_error = 0;
    1
}

/// `GetConsoleOutputCP`.
fn get_console_output_cp(win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(win32.k32.console_output_cp)
}

/// `GetConsoleCP`.
fn get_console_cp(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(OEM_CODE_PAGE)
}

/// Expand `%NAME%` references against the process environment.
fn expand_environment(text: &str, env: &crate::api::Environment) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '%' {
            if let Some(end) = chars[index + 1..].iter().position(|&c| c == '%') {
                let name: String = chars[index + 1..index + 1 + end].iter().collect();
                if let Some(value) = env.get(&name) {
                    out.push_str(value);
                    index += end + 2;
                    continue;
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// `ExpandEnvironmentStringsW(lpSrc, lpDst, dwSize)`.
fn expand_environment_strings_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(units) = read_wide_n(&win32.memory, arg(args, 0), -1) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let source = wide_to_string(&units);
    let expanded = expand_environment(&source, &win32.env);
    write_wide_size(&mut win32.memory, arg(args, 1), arg(args, 2), &expanded)
}

/// `ExpandEnvironmentStringsA`.
fn expand_environment_strings_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(source) = read_cstring(&win32.memory, arg(args, 0), 32_768) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let expanded = expand_environment(&source, &win32.env);
    write_ansi_size(&mut win32.memory, arg(args, 1), arg(args, 2), &expanded)
}

/// Allocate and fill a `KEY=VALUE\0...\0\0` environment block.
fn environment_block(win32: &mut Win32, wide: bool) -> u64 {
    let vars: Vec<(String, String)> = win32
        .env
        .vars()
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut size = 1usize;
    for (key, value) in &vars {
        size += key.len() + value.len() + 2;
    }
    let Ok(block) = win32.memory.allocate(size as u64 * if wide { 2 } else { 1 }, Protect::ReadWrite)
    else {
        win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return 0;
    };
    let mut at = block;
    for (key, value) in &vars {
        let entry = format!("{key}={value}");
        if wide {
            let units: Vec<u16> = entry.encode_utf16().chain([0]).collect();
            let _ = write_wide(&mut win32.memory, at, &units);
            at += units.len() as u64 * 2;
        } else {
            let mut bytes = entry.into_bytes();
            bytes.push(0);
            let _ = win32.memory.write(at, &bytes);
            at += bytes.len() as u64;
        }
    }
    if wide {
        let _ = win32.memory.write_u16(at, 0);
    } else {
        let _ = win32.memory.write_u8(at, 0);
    }
    win32.k32.env_blocks.insert(block);
    block
}

/// `GetEnvironmentStringsW`.
fn get_environment_strings_w(win32: &mut Win32, _args: &[u64]) -> u64 {
    environment_block(win32, true)
}

/// `GetEnvironmentStringsA` (also exported undecorated as `GetEnvironmentStrings`).
fn get_environment_strings_a(win32: &mut Win32, _args: &[u64]) -> u64 {
    environment_block(win32, false)
}

/// `FreeEnvironmentStringsW`.
fn free_environment_strings_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let pointer = arg(args, 0);
    if pointer == 0 {
        return 0;
    }
    win32.k32.env_blocks.remove(&pointer);
    match win32.memory.free(pointer) {
        Ok(()) => 1,
        Err(_) => 0,
    }
}

/// `FreeEnvironmentStringsA`.
fn free_environment_strings_a(win32: &mut Win32, args: &[u64]) -> u64 {
    free_environment_strings_w(win32, args)
}

// ----- module handles ---------------------------------------------------

/// `LoadLibraryExW(lpLibFileName, hFile, dwFlags)`.
///
/// Guest DLL loading is performed by the session; this handles the native
/// module names (winmm, xinput, d3d11, ...) and ignores the flags that only
/// affect data-file mapping.
fn load_library_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(name) = read_wide_n(&win32.memory, arg(args, 0), -1) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let name = wide_to_string(&name);
    match win32.module_base(&name) {
        Some(base) => {
            win32.last_error = 0;
            base
        }
        None => {
            win32.last_error = ERROR_MOD_NOT_FOUND;
            0
        }
    }
}

/// `LoadLibraryExA`.
fn load_library_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(name) = read_cstring(&win32.memory, arg(args, 0), 4096) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    match win32.module_base(&name) {
        Some(base) => {
            win32.last_error = 0;
            base
        }
        None => {
            win32.last_error = ERROR_MOD_NOT_FOUND;
            0
        }
    }
}

/// `GetModuleHandleExW(dwFlags, lpModuleName, phModule)`.
fn get_module_handle_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let flags = arg(args, 0) as u32;
    let source = arg(args, 1);
    let out = arg(args, 2);
    const FROM_ADDRESS: u32 = 0x4;
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let base = if flags & FROM_ADDRESS != 0 {
        // Address lookup: native modules occupy 64 KiB slots; the main
        // executable is the fallback for addresses above its base.
        let address = source;
        let native = win32
            .native_modules()
            .iter()
            .filter(|module| address >= module.base)
            .max_by_key(|module| module.base)
            .filter(|module| address < module.base + 0x1_0000)
            .map(|module| module.base);
        match native {
            Some(base) => Some(base),
            None if address >= win32.main_module_base() => Some(win32.main_module_base()),
            None => None,
        }
    } else if source == 0 {
        Some(win32.main_module_base())
    } else {
        match read_wide_n(&win32.memory, source, -1) {
            Some(units) => win32.module_base(&wide_to_string(&units)),
            None => None,
        }
    };
    match base {
        Some(base) => {
            let arch = win32.arch();
            let _ = write_ptr(&mut win32.memory, arch, out, base);
            win32.last_error = 0;
            1
        }
        None => {
            win32.last_error = ERROR_MOD_NOT_FOUND;
            0
        }
    }
}

/// `GetModuleHandleExA`.
fn get_module_handle_ex_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let flags = arg(args, 0) as u32;
    let source = arg(args, 1);
    let out = arg(args, 2);
    const FROM_ADDRESS: u32 = 0x4;
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let base = if flags & FROM_ADDRESS != 0 {
        let native = win32
            .native_modules()
            .iter()
            .filter(|module| source >= module.base)
            .max_by_key(|module| module.base)
            .filter(|module| source < module.base + 0x1_0000)
            .map(|module| module.base);
        match native {
            Some(base) => Some(base),
            None if source >= win32.main_module_base() => Some(win32.main_module_base()),
            None => None,
        }
    } else if source == 0 {
        Some(win32.main_module_base())
    } else {
        match read_cstring(&win32.memory, source, 4096) {
            Some(name) => win32.module_base(&name),
            None => None,
        }
    };
    match base {
        Some(base) => {
            let arch = win32.arch();
            let _ = write_ptr(&mut win32.memory, arch, out, base);
            win32.last_error = 0;
            1
        }
        None => {
            win32.last_error = ERROR_MOD_NOT_FOUND;
            0
        }
    }
}

// ----- time -------------------------------------------------------------

/// `days_from_civil` (Howard Hinnant): days since 1970-01-01.
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`]: `(year, month, day)` from days since 1970.
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// `SystemTimeToFileTime(lpSystemTime, lpFileTime)`.
fn system_time_to_file_time(win32: &mut Win32, args: &[u64]) -> u64 {
    let system = arg(args, 0);
    let file = arg(args, 1);
    if system == 0 || file == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut fields = [0i64; 8];
    for (index, field) in fields.iter_mut().enumerate() {
        *field = i64::from(win32.memory.read_u16(system + index as u64 * 2).unwrap_or(0));
    }
    let [year, month, _dow, day, hour, minute, second, millis] = fields;
    if !(1601..=30_827).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
        || millis > 999
    {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let days = days_from_civil(year, month, day) + 134_774; // 1601 -> 1970
    let ticks = ((days * 86_400 + hour * 3600 + minute * 60 + second) * 10_000_000
        + millis * 10_000) as u64;
    let _ = win32.memory.write_u32(file, ticks as u32);
    let _ = win32.memory.write_u32(file + 4, (ticks >> 32) as u32);
    win32.last_error = 0;
    1
}

/// `FileTimeToSystemTime(lpFileTime, lpSystemTime)`.
fn file_time_to_system_time(win32: &mut Win32, args: &[u64]) -> u64 {
    let file = arg(args, 0);
    let system = arg(args, 1);
    if file == 0 || system == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let ticks = u64::from(win32.memory.read_u32(file).unwrap_or(0))
        | (u64::from(win32.memory.read_u32(file + 4).unwrap_or(0)) << 32);
    let seconds = (ticks / 10_000_000) as i64;
    let millis = ((ticks % 10_000_000) / 10_000) as i64;
    let days = seconds / 86_400;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days - 134_774);
    if !(1601..=30_827).contains(&year) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let fields = [
        year as u16,
        month as u16,
        0,
        day as u16,
        (remainder / 3600) as u16,
        ((remainder % 3600) / 60) as u16,
        (remainder % 60) as u16,
        millis as u16,
    ];
    for (index, value) in fields.iter().enumerate() {
        let _ = win32.memory.write_u16(system + index as u64 * 2, *value);
    }
    win32.last_error = 0;
    1
}

/// `GetTimeZoneInformation(lpTimeZoneInformation)`: the emulated clock runs
/// in UTC, so the bias is zero and no daylight rule is active.
fn get_time_zone_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return u64::from(u32::MAX);
    }
    let mut block = [0u8; 172];
    // Bias = 0, StandardName = "UTC", DaylightName = "UTC".
    for (index, unit) in "UTC".encode_utf16().enumerate() {
        block[4 + index * 2..6 + index * 2].copy_from_slice(&unit.to_le_bytes());
        block[88 + index * 2..90 + index * 2].copy_from_slice(&unit.to_le_bytes());
    }
    if win32.memory.write(out, &block).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return u64::from(u32::MAX);
    }
    win32.last_error = 0;
    0 // TIME_ZONE_ID_UNKNOWN
}

// ----- strings, arithmetic, global memory and power --------------------

/// `MulDiv(nNumber, nNumerator, nDenominator)`: `number * numerator /
/// denominator`, rounded half away from zero.  A zero denominator or a
/// result that does not fit in 32 bits is the documented failure (-1).
fn mul_div(win32: &mut Win32, args: &[u64]) -> u64 {
    let number = arg(args, 0) as u32 as i32;
    let numerator = arg(args, 1) as u32 as i32;
    let denominator = arg(args, 2) as u32 as i32;
    if denominator == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return u64::from(u32::MAX);
    }
    let product = i128::from(number) * i128::from(numerator);
    let divisor = i128::from(denominator);
    let half = divisor.abs() / 2;
    let adjusted = if product >= 0 {
        product + half
    } else {
        product - half
    };
    let quotient = adjusted / divisor;
    if quotient > i128::from(i32::MAX) || quotient < i128::from(i32::MIN) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return u64::from(u32::MAX);
    }
    win32.last_error = 0;
    u64::from((quotient as i32) as u32)
}

/// `lstrlenA(lpString)`; unreadable memory stops the scan like a terminator.
fn lstrlen_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let pointer = arg(args, 0);
    if pointer == 0 {
        return 0;
    }
    let mut length = 0u64;
    loop {
        match win32.memory.read_u8(pointer + length) {
            Ok(0) | Err(_) => return length,
            Ok(_) => length += 1,
        }
    }
}

/// `lstrlenW(lpString)`.
fn lstrlen_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let pointer = arg(args, 0);
    if pointer == 0 {
        return 0;
    }
    let mut length = 0u64;
    loop {
        match win32.memory.read_u16(pointer + length * 2) {
            Ok(0) | Err(_) => return length,
            Ok(_) => length += 1,
        }
    }
}

/// `lstrcpyA(lpString1, lpString2)`.
fn lstrcpy_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let dest = arg(args, 0);
    let src = arg(args, 1);
    if dest == 0 || src == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut at = 0u64;
    loop {
        let byte = match win32.memory.read_u8(src + at) {
            Ok(byte) => byte,
            Err(_) => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        };
        if win32.memory.write_u8(dest + at, byte).is_err() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        if byte == 0 {
            break;
        }
        at += 1;
    }
    win32.last_error = 0;
    dest
}

/// `lstrcpyW(lpString1, lpString2)`.
fn lstrcpy_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let dest = arg(args, 0);
    let src = arg(args, 1);
    if dest == 0 || src == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut at = 0u64;
    loop {
        let unit = match win32.memory.read_u16(src + at * 2) {
            Ok(unit) => unit,
            Err(_) => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        };
        if win32.memory.write_u16(dest + at * 2, unit).is_err() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        if unit == 0 {
            break;
        }
        at += 1;
    }
    win32.last_error = 0;
    dest
}

/// Shared body of `lstrcatA/W`.
fn lstrcat(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let dest = arg(args, 0);
    let src = arg(args, 1);
    if dest == 0 || src == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut end = 0u64;
    loop {
        let terminated = if wide {
            win32.memory.read_u16(dest + end * 2).map(|u| u == 0)
        } else {
            win32.memory.read_u8(dest + end).map(|b| b == 0)
        };
        match terminated {
            Ok(true) => break,
            Ok(false) => end += 1,
            Err(_) => {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
    }
    let mut at = 0u64;
    loop {
        let copied = if wide {
            let unit = win32.memory.read_u16(src + at * 2).unwrap_or(0);
            win32.memory.write_u16(dest + (end + at) * 2, unit).is_ok()
        } else {
            let byte = win32.memory.read_u8(src + at).unwrap_or(0);
            win32.memory.write_u8(dest + end + at, byte).is_ok()
        };
        if !copied {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let terminated = if wide {
            win32.memory.read_u16(src + at * 2).unwrap_or(0) == 0
        } else {
            win32.memory.read_u8(src + at).unwrap_or(0) == 0
        };
        if terminated {
            break;
        }
        at += 1;
    }
    win32.last_error = 0;
    dest
}

/// `lstrcatA(lpString1, lpString2)`.
fn lstrcat_a(win32: &mut Win32, args: &[u64]) -> u64 {
    lstrcat(win32, args, false)
}

/// `lstrcatW(lpString1, lpString2)`.
fn lstrcat_w(win32: &mut Win32, args: &[u64]) -> u64 {
    lstrcat(win32, args, true)
}

/// ASCII case folding for `lstrcmpi` (full locale collation is not modelled).
fn fold_unit(unit: u16) -> u16 {
    if unit < 0x80 {
        u16::from((unit as u8).to_ascii_lowercase())
    } else {
        unit
    }
}

/// Shared body of the `lstrcmp`/`lstrcmpi` family.
fn lstrcmp(win32: &mut Win32, args: &[u64], wide: bool, ignore_case: bool) -> u64 {
    let left = arg(args, 0);
    let right = arg(args, 1);
    if left == 0 || right == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut at = 0u64;
    loop {
        let (a, b) = if wide {
            (
                win32.memory.read_u16(left + at * 2).unwrap_or(0),
                win32.memory.read_u16(right + at * 2).unwrap_or(0),
            )
        } else {
            (
                u16::from(win32.memory.read_u8(left + at).unwrap_or(0)),
                u16::from(win32.memory.read_u8(right + at).unwrap_or(0)),
            )
        };
        let (a, b) = if ignore_case {
            (fold_unit(a), fold_unit(b))
        } else {
            (a, b)
        };
        if a != b {
            win32.last_error = 0;
            return u64::from((i32::from(a) - i32::from(b)) as u32);
        }
        if a == 0 {
            win32.last_error = 0;
            return 0;
        }
        at += 1;
    }
}

/// `lstrcmpA`.
fn lstrcmp_a(win32: &mut Win32, args: &[u64]) -> u64 {
    lstrcmp(win32, args, false, false)
}

/// `lstrcmpW`.
fn lstrcmp_w(win32: &mut Win32, args: &[u64]) -> u64 {
    lstrcmp(win32, args, true, false)
}

/// `lstrcmpiA`.
fn lstrcmpi_a(win32: &mut Win32, args: &[u64]) -> u64 {
    lstrcmp(win32, args, false, true)
}

/// `lstrcmpiW`.
fn lstrcmpi_w(win32: &mut Win32, args: &[u64]) -> u64 {
    lstrcmp(win32, args, true, true)
}

/// `GlobalLock(hMem)`: global memory is fixed in this runtime, so the handle
/// is the pointer; a lock count is maintained for `GlobalUnlock`.
fn global_lock(win32: &mut Win32, args: &[u64]) -> u64 {
    let pointer = arg(args, 0);
    if pointer == 0 {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let heap = win32.heap.default_handle();
    if win32.heap.block_size(heap, pointer).is_none() {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let count = win32.k32.global_locks.entry(pointer).or_insert(0);
    *count = count.saturating_add(1);
    win32.last_error = 0;
    pointer
}

/// `GlobalUnlock(hMem)`: returns non-zero while the block stays locked,
/// zero (with `NO_ERROR`) once the last lock is released.
fn global_unlock(win32: &mut Win32, args: &[u64]) -> u64 {
    let pointer = arg(args, 0);
    match win32.k32.global_locks.get(&pointer).copied() {
        Some(count) if count > 1 => {
            win32.k32.global_locks.insert(pointer, count - 1);
            win32.last_error = 0;
            1
        }
        Some(_) => {
            win32.k32.global_locks.remove(&pointer);
            win32.last_error = 0;
            0
        }
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

/// `SetErrorMode(uMode)`: records the mode and returns the previous one.
/// The emulated runtime never raises system error dialogs, so the flags
/// only need to round-trip.
fn set_error_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let previous = win32.k32.error_mode;
    win32.k32.error_mode = arg(args, 0) as u32;
    win32.last_error = 0;
    u64::from(previous)
}

/// Current time as a Windows FILETIME (100ns since 1601).
fn filetime_now() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(now.subsec_nanos()) / 100
}

/// FILETIME for a Unix-seconds instant.
fn filetime_from_unix(secs: i64) -> u64 {
    ((secs + 11_644_473_600) as u64).saturating_mul(10_000_000)
}

fn write_filetime(win32: &mut Win32, ptr: u64, value: u64) {
    if ptr != 0 {
        let _ = win32.memory.write_u64(ptr, value);
    }
}

/// `GetComputerName`-style sized-string out param: writes `text` when it
/// fits (`size_ptr` holds the capacity in TCHARs incl. NUL on entry) and
/// always stores the required size. Returns BOOL.
fn write_sized_name(
    win32: &mut Win32,
    buffer: u64,
    size_ptr: u64,
    text: &str,
    wide: bool,
) -> u64 {
    let capacity = if size_ptr != 0 {
        u64::from(win32.memory.read_u32(size_ptr).unwrap_or(0))
    } else {
        0
    };
    let needed = if wide {
        write_wide_size(&mut win32.memory, 0, 0, text)
    } else {
        write_ansi_size(&mut win32.memory, 0, 0, text)
    };
    if size_ptr != 0 {
        let _ = win32.memory.write_u32(size_ptr, needed as u32);
    }
    if buffer == 0 || capacity < needed {
        win32.last_error = 122; // ERROR_INSUFFICIENT_BUFFER
        return 0;
    }
    if wide {
        write_wide_size(&mut win32.memory, buffer, capacity, text);
    } else {
        write_ansi_size(&mut win32.memory, buffer, capacity, text);
    }
    win32.last_error = 0;
    1
}

/// Directory-style out string (`GetSystemDirectory` et al.): returns the
/// required length incl. NUL when the buffer is null/too small, else the
/// copied length excluding NUL.
fn write_dir_string(win32: &mut Win32, buffer: u64, capacity: u64, text: &str, wide: bool) -> u64 {
    let needed = if wide {
        write_wide_size(&mut win32.memory, 0, 0, text)
    } else {
        write_ansi_size(&mut win32.memory, 0, 0, text)
    };
    if buffer == 0 || capacity < needed {
        if buffer != 0 && capacity > 0 {
            if wide {
                write_wide_size(&mut win32.memory, buffer, capacity, text);
            } else {
                write_ansi_size(&mut win32.memory, buffer, capacity, text);
            }
        }
        return needed;
    }
    if wide {
        write_wide_size(&mut win32.memory, buffer, capacity, text);
    } else {
        write_ansi_size(&mut win32.memory, buffer, capacity, text);
    }
    needed - 1
}

/// `GetErrorMode()`: current `SetErrorMode` flags.
fn get_error_mode(win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(win32.k32.error_mode)
}

/// `GlobalMemoryStatus(lpBuffer)`: fixed sandbox memory picture.
fn global_memory_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let fields: [u32; 8] = [
        32,
        40,
        0x7FFF_FFFF,
        0x4000_0000,
        0x7FFF_FFFF,
        0x4000_0000,
        0x7FFF_0000,
        0x7FF0_0000,
    ];
    for (index, value) in fields.iter().enumerate() {
        let _ = win32.memory.write_u32(out + index as u64 * 4, *value);
    }
    0
}

/// `GetSystemDirectoryA/W(lpBuffer, nBufferLength)`.
fn get_system_directory(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    write_dir_string(
        win32,
        arg(args, 0),
        arg(args, 1),
        "C:\\Windows\\System32",
        wide,
    )
}

/// `GetWindowsDirectoryA/W(lpBuffer, nBufferLength)`.
fn get_windows_directory(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    write_dir_string(win32, arg(args, 0), arg(args, 1), "C:\\Windows", wide)
}

/// `GetLogicalDriveStringsW/A(nBufferLength, lpBuffer)`: drives C: and D:.
fn get_logical_drive_strings(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let capacity = arg(args, 0);
    let buffer = arg(args, 1);
    let needed: u64 = 9; // "C:\0D:\0\0" = 8 chars + final NUL counted by spec
    if buffer != 0 && capacity > 0 {
        if wide {
            let units: Vec<u16> = "C:\\\0D:\\\0\0"
                .encode_utf16()
                .take(capacity as usize)
                .collect();
            let _ = write_wide(&mut win32.memory, buffer, &units);
        } else {
            let bytes: Vec<u8> = b"C:\\\0D:\\\0\0".iter().copied().take(capacity as usize).collect();
            let _ = win32.memory.write(buffer, &bytes);
        }
    }
    needed
}

/// `GetVolumeInformationA/W`: fixed sandbox volume.
fn get_volume_information(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name_buf = arg(args, 1);
    let name_size = arg(args, 2);
    if name_buf != 0 && name_size > 0 {
        if wide {
            write_wide_size(&mut win32.memory, name_buf, name_size, "NexArch");
        } else {
            write_ansi_size(&mut win32.memory, name_buf, name_size, "NexArch");
        }
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), 0x4E45_5841); // "NEXA"
    }
    if arg(args, 4) != 0 {
        let _ = win32.memory.write_u32(arg(args, 4), 255);
    }
    if arg(args, 5) != 0 {
        let _ = win32.memory.write_u32(arg(args, 5), 0x0000_0003);
    }
    let fs_buf = arg(args, 6);
    let fs_size = arg(args, 7);
    if fs_buf != 0 && fs_size > 0 {
        if wide {
            write_wide_size(&mut win32.memory, fs_buf, fs_size, "NTFS");
        } else {
            write_ansi_size(&mut win32.memory, fs_buf, fs_size, "NTFS");
        }
    }
    1
}

/// `GetDiskFreeSpaceExA/W`: 4 TB volume, 2 TB free.
fn get_disk_free_space_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let total: u64 = 4 * 1024 * 1024 * 1024 * 1024;
    let free: u64 = 2 * 1024 * 1024 * 1024 * 1024;
    for (index, value) in [(1usize, free), (2, total), (3, free)] {
        let ptr = arg(args, index);
        if ptr != 0 {
            let _ = win32.memory.write_u64(ptr, value);
        }
    }
    1
}

/// `GetComputerNameA/W(lpBuffer, lpnSize)`.
fn get_computer_name(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    write_sized_name(win32, arg(args, 0), arg(args, 1), "NEXARCH", wide)
}

/// `GetTempFileNameA/W`: create a unique empty file, return its suffix.
fn get_temp_file_name(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let dir = if arg(args, 0) == 0 {
        "C:\\Windows\\Temp".to_owned()
    } else if wide {
        read_wide_n(&win32.memory, arg(args, 0), -1)
            .map(|units| wide_to_string(&units))
            .unwrap_or_default()
    } else {
        read_cstring(&win32.memory, arg(args, 0), 4096).unwrap_or_default()
    };
    let prefix_raw = if arg(args, 1) == 0 {
        "tmp".to_owned()
    } else if wide {
        read_wide_n(&win32.memory, arg(args, 1), -1)
            .map(|units| wide_to_string(&units))
            .unwrap_or_default()
    } else {
        read_cstring(&win32.memory, arg(args, 1), 4096).unwrap_or_default()
    };
    let prefix: String = prefix_raw.chars().take(3).collect();
    let buffer = arg(args, 3);
    let capacity = arg(args, 4);
    for _ in 0..1024 {
        win32.k32.temp_counter = win32.k32.temp_counter.wrapping_add(1);
        let suffix = 0x1000_0000u32.wrapping_add(win32.k32.temp_counter);
        let file_name = format!("{prefix}{suffix:08X}.tmp");
        let full = if dir.ends_with('\\') || dir.ends_with('/') {
            format!("{dir}{file_name}")
        } else {
            format!("{dir}\\{file_name}")
        };
        let params = crate::files::OpenParams {
            path: full.clone(),
            read: false,
            write: true,
            append: false,
            delete_access: false,
            share_read: true,
            share_write: true,
            share_delete: false,
            disposition: 1, // CREATE_NEW
            attributes: 0x80,
            flags: 0,
        };
        if let Ok(handle) = win32.files.open(&params, &mut win32.handles) {
            let _ = win32.files.close(handle, &mut win32.handles);
            if buffer != 0 {
                if wide {
                    write_wide_size(&mut win32.memory, buffer, capacity, &full);
                } else {
                    write_ansi_size(&mut win32.memory, buffer, capacity, &full);
                }
            }
            return u64::from(suffix);
        }
    }
    win32.last_error = 80; // ERROR_FILE_EXISTS
    0
}

/// `GetLongPathNameA/W` / `GetShortPathNameA/W`: sandbox paths have no
/// 8.3 aliases, so the input path is copied through unchanged.
fn get_long_or_short_path_name(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let input = match read_path_arg(win32, args, 0, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    write_dir_string(win32, arg(args, 1), arg(args, 2), &input, wide)
}

/// `GetFinalPathNameByHandleA/W`: `\\?\` + the handle's guest path.
fn get_final_path_name_by_handle(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let handle = arg(args, 0);
    let text = if let Some((pipe, _, _)) = win32.pipe_end(handle) {
        format!("\\\\?\\pipe\\{pipe}")
    } else if let Some((path, _)) = win32.files.handle_info(handle) {
        format!("\\\\?\\{path}")
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    write_dir_string(win32, arg(args, 1), arg(args, 2), &text, wide)
}

/// `GetHandleInformation(hObject, lpdwFlags)`.
fn get_handle_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if win32.files.is_open(handle)
        || win32.pipe_end(handle).is_some()
        || win32.handles.get(handle).is_some()
    {
        if arg(args, 1) != 0 {
            let _ = win32.memory.write_u32(arg(args, 1), 0);
        }
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `SetHandleInformation`: inheritable flag changes are accepted inertly.
fn set_handle_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if win32.files.is_open(handle)
        || win32.pipe_end(handle).is_some()
        || win32.handles.get(handle).is_some()
    {
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `SetHandleCount(dwCount)` (legacy): returns the count unchanged.
fn set_handle_count(_win32: &mut Win32, args: &[u64]) -> u64 {
    arg(args, 0)
}

/// `IsWow64Process(hProcess, lpWow64Process)`: an x86 guest counts as WOW64.
fn is_wow64_process(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let wow64 = u32::from(win32.arch() == GuestArch::X86);
    let _ = win32.memory.write_u32(out, wow64);
    1
}

/// `GetProductInfo(lpOsMajorVersion, ...)`: Windows 10 desktop.
fn get_product_info(win32: &mut Win32, args: &[u64]) -> u64 {
    for (index, value) in [(0usize, 10u32), (1, 0), (2, 19045), (3, 0), (4, 0)] {
        let ptr = arg(args, index);
        if ptr == 0 {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = win32.memory.write_u32(ptr, value);
    }
    1
}

/// `GetNumaHighestNodeNumber(lpHighestNodeNumber)`: single node 0.
fn get_numa_highest_node_number(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let _ = win32.memory.write_u32(out, 0);
    1
}

/// `GetCurrentProcessorNumber()`: group 0, processor 0.
fn get_current_processor_number(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `GetCurrentProcessorNumberEx(lpProcNumber)`: GROUP_AFFINITY zeroes.
fn get_current_processor_number_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let _ = win32.memory.write(out, &[0u8; 4]);
    1
}

/// `GetSystemTimePreciseAsFileTime(lpSystemTimeAsFileTime)`.
fn get_system_time_precise_as_file_time(win32: &mut Win32, args: &[u64]) -> u64 {
    write_filetime(win32, arg(args, 0), filetime_now());
    0
}

/// `GetSystemTimeAdjustment(lpPeriod, lpTimeAdjustmentDisabled)`.
fn get_system_time_adjustment(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) != 0 {
        let _ = win32.memory.write_u64(arg(args, 0), 156_250);
    }
    if arg(args, 1) != 0 {
        let _ = win32.memory.write_u8(arg(args, 1), 0);
    }
    1
}

/// `GetSystemTimes(lpIdleTime, lpKernelTime, lpUserTime)`.
fn get_system_times(win32: &mut Win32, args: &[u64]) -> u64 {
    let elapsed = filetime_now().saturating_sub(filetime_from_unix(
        win32
            .k32
            .process_start
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    ));
    write_filetime(win32, arg(args, 0), 0);
    write_filetime(win32, arg(args, 1), elapsed / 2);
    write_filetime(win32, arg(args, 2), elapsed / 2);
    1
}

/// `GetThreadTimes(hThread, ...)`: creation at process start, zero deltas.
fn get_thread_times(win32: &mut Win32, args: &[u64]) -> u64 {
    let created = filetime_from_unix(
        win32
            .k32
            .process_start
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    );
    write_filetime(win32, arg(args, 1), created);
    for index in [2usize, 3, 4] {
        write_filetime(win32, arg(args, index), 0);
    }
    1
}

/// `GetProcessIoCounters(hProcess, lpIoCounters)`: all counters zero
/// (40-byte `IO_COUNTERS`).
fn get_process_io_counters(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        let _ = win32.memory.write(out, &[0u8; 40]);
    }
    1
}

/// `QueryThreadCycleTime(hThread, lpCycleTime)`.
fn query_thread_cycle_time(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 1) != 0 {
        let _ = win32.memory.write_u64(arg(args, 1), 0);
    }
    1
}

/// `GetPriorityClass(hProcess)`: NORMAL_PRIORITY_CLASS.
fn get_priority_class(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0x20
}

/// `SetPriorityClass(hProcess, dwPriorityClass)`.
fn set_priority_class(win32: &mut Win32, args: &[u64]) -> u64 {
    match arg(args, 1) {
        0x20 | 0x40 | 0x80 | 0x100 | 0x4000 | 0x8000 => 1,
        _ => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }
}

/// `GetThreadPriorityBoost(hThread, pDisablePriorityBoost)`.
fn get_thread_priority_boost(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 1) != 0 {
        let _ = win32.memory.write_u32(arg(args, 1), 0);
    }
    1
}

/// `SetThreadPriorityBoost(hThread, disablePriorityBoost)`.
fn set_thread_priority_boost(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `SetThreadAffinityMask(hThread, dwThreadAffinityMask)`: previous mask
/// is all processors.
fn set_thread_affinity_mask(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::MAX
}

/// `SetProcessAffinityMask(hProcess, dwProcessAffinityMask)`.
fn set_process_affinity_mask(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `GetProcessWorkingSetSize(hProcess, lpMinimumWorkingSetSize, lpMaximumWorkingSetSize)`.
fn get_process_working_set_size(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 1) != 0 {
        let _ = win32.memory.write_u64(arg(args, 1), 1024);
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u64(arg(args, 2), 16_384);
    }
    1
}

/// `SetProcessWorkingSetSize`: accepted inertly.
fn set_process_working_set_size(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `GetThreadLocale()`: en-US LCID.
fn get_thread_locale(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0x0409
}

/// `GetUserDefaultLocaleName(lpLocaleName, cchSize)`.
fn get_user_default_locale_name(win32: &mut Win32, args: &[u64]) -> u64 {
    write_dir_string(win32, arg(args, 0), arg(args, 1), "en-US", true)
}

/// `ResolveLocaleName(lpLocaleName, lpLocaleOut, cchLocaleOut, dwFlags)`:
/// identity for canonical names.
fn resolve_locale_name(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = read_wide_n(&win32.memory, arg(args, 0), -1)
        .map(|units| wide_to_string(&units))
        .unwrap_or_default();
    if name.is_empty() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    write_dir_string(win32, arg(args, 1), arg(args, 2), &name, true)
}

/// `VerLanguageNameW(wLang, szLang, cchLang)`.
fn ver_language_name(win32: &mut Win32, args: &[u64]) -> u64 {
    let langid = arg(args, 0) as u32;
    let name = match langid {
        0x0409 => "English (United States)",
        0x0809 => "English (United Kingdom)",
        _ => match langid & 0x03ff {
            0x04 => "English",
            0x07 => "German",
            0x0c => "French",
            0x11 => "Japanese",
            0x19 => "Russian",
            0x08 => "Chinese (Simplified)",
            _ => "English",
        },
    };
    write_dir_string(win32, arg(args, 1), arg(args, 2), name, true)
}

/// `GetUserGeoID(geoClass)`: United States.
fn get_user_geo_id(_win32: &mut Win32, _args: &[u64]) -> u64 {
    244
}

/// `GetGeoInfoW(location, geoType, lpGeoData, cchCount, langid)`.
fn get_geo_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = match arg(args, 1) {
        3 => "US",
        4 => "USA",
        _ => "United States",
    };
    write_dir_string(win32, arg(args, 2), arg(args, 3), name, true)
}

/// Insert thousands separators into an amount string (en-US shape).
fn group_thousands(amount: &str, separator: char) -> String {
    let (sign, rest) = match amount.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", amount),
    };
    let (int_part, frac) = match rest.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (rest, None),
    };
    let digits: Vec<char> = int_part.chars().filter(|c| c.is_ascii_digit()).collect();
    let mut grouped = String::new();
    for (index, digit) in digits.iter().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(separator);
        }
        grouped.push(*digit);
    }
    if grouped.is_empty() {
        grouped.push('0');
    }
    let mut out = format!("{sign}{grouped}");
    if let Some(frac) = frac {
        out.push('.');
        out.push_str(frac);
    }
    out
}

/// `GetCurrencyFormatEx` (wide): en-US `$` grouping over the guest
/// amount string.
fn get_currency_format_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    // Amount is argument 2 regardless of grouping/decimal overrides.
    let amount = read_wide_n(&win32.memory, arg(args, 2), -1)
        .map(|units| wide_to_string(&units))
        .unwrap_or_default();
    let sep = read_wide_n(&win32.memory, arg(args, 3), 64)
        .map(|units| wide_to_string(&units))
        .and_then(|s| s.chars().next())
        .unwrap_or(',');
    let text = format!("${}", group_thousands(&amount, sep));
    write_dir_string(win32, arg(args, 5), arg(args, 6), &text, true)
}

/// `GetNumberFormatEx(lpLocaleName, dwFlags, lpValue, dwNumberFormat, lpGrouping, lpDecimal, lpOut, cchOut)`.
fn get_number_format_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let amount = read_wide_n(&win32.memory, arg(args, 2), -1)
        .map(|units| wide_to_string(&units))
        .unwrap_or_default();
    let _ = arg(args, 3);
    let sep = read_wide_n(&win32.memory, arg(args, 4), 64)
        .map(|units| wide_to_string(&units))
        .and_then(|s| s.chars().next())
        .unwrap_or(',');
    let decimal = read_wide_n(&win32.memory, arg(args, 5), 64)
        .map(|units| wide_to_string(&units))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_owned());
    let mut text = group_thousands(&amount, sep);
    if let Some((int, frac)) = text.split_once('.') {
        text = format!("{int}{decimal}{frac}");
    }
    write_dir_string(win32, arg(args, 6), arg(args, 7), &text, true)
}

/// `GetDynamicTimeZoneInformation(lpTimeZoneInformation)`: UTC, no bias.
fn get_dynamic_time_zone_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let _ = win32.memory.write(out, &vec![0u8; 236]);
    let utc: Vec<u16> = "UTC".encode_utf16().collect();
    let _ = write_wide(&mut win32.memory, out + 4, &utc);
    let _ = write_wide(&mut win32.memory, out + 88, &utc);
    1 // TIME_ZONE_ID_STANDARD
}

/// `SystemTimeToTzSpecificLocalTime` / `TzSpecificLocalTimeToSystemTime`:
/// single-clock sandbox, so the SYSTEMTIME is copied through.
fn tz_time_convert(win32: &mut Win32, args: &[u64]) -> u64 {
    let (src, dst) = (arg(args, 1), arg(args, 2));
    if src == 0 || dst == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut bytes = [0u8; 16];
    if win32.memory.read(src, &mut bytes).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let _ = win32.memory.write(dst, &bytes);
    1
}

/// `SetSystemTime(lpSystemTime)`: the sandbox clock is not settable;
/// well-formed calls are accepted.
fn set_system_time(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        0
    } else {
        1
    }
}

/// `FlushProcessWriteBuffers()`.
fn flush_process_write_buffers(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `GetProcessMitigationPolicy(hProcess, mitigationPolicy, lpBuffer, dwLength)`.
fn get_process_mitigation_policy(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 2);
    let size = arg(args, 3) as usize;
    if buffer != 0 && size > 0 {
        let _ = win32.memory.write(buffer, &vec![0u8; size.min(64)]);
    }
    1
}

/// `PrefetchVirtualMemory(hProcess, uNumberOfPages, ppfPages, dwFlags)`.
fn prefetch_virtual_memory(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

fn bad_ptr(win32: &Win32, ptr: u64, size: u64, executable: bool) -> bool {
    if ptr == 0 {
        return true;
    }
    if size == 0 {
        return false;
    }
    let end = ptr.saturating_add(size - 1);
    let ok = |addr: u64| {
        win32
            .memory
            .query(addr)
            .is_some_and(|region| region.committed && (!executable || region.protect.executable()))
    };
    !(ok(ptr) && ok(end))
}

/// `IsBadReadPtr(lp, ucb)`.
fn is_bad_read_ptr(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(bad_ptr(win32, arg(args, 0), arg(args, 1), false))
}

/// `IsBadWritePtr(lp, ucb)`.
fn is_bad_write_ptr(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(bad_ptr(win32, arg(args, 0), arg(args, 1), false))
}

/// `IsBadCodePtr(lpfn)`.
fn is_bad_code_ptr(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(bad_ptr(win32, arg(args, 0), 1, true))
}

/// `InterlockedIncrement(volatile LONG *Addend)`: returns the new value.
fn interlocked_increment(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    let next = win32.memory.read_u32(ptr).unwrap_or(0).wrapping_add(1);
    let _ = win32.memory.write_u32(ptr, next);
    u64::from(next)
}

/// `InterlockedDecrement(volatile LONG *Addend)`: returns the new value.
fn interlocked_decrement(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    let next = win32.memory.read_u32(ptr).unwrap_or(0).wrapping_sub(1);
    let _ = win32.memory.write_u32(ptr, next);
    u64::from(next)
}

/// `InterlockedExchange(volatile LONG *Target, LONG Value)`: returns prior.
fn interlocked_exchange(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    let old = win32.memory.read_u32(ptr).unwrap_or(0);
    let _ = win32.memory.write_u32(ptr, arg(args, 1) as u32);
    u64::from(old)
}

/// `InterlockedExchangeAdd(volatile LONG *Addend, LONG Value)`: returns prior.
fn interlocked_exchange_add(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    let old = win32.memory.read_u32(ptr).unwrap_or(0);
    let _ = win32.memory.write_u32(ptr, old.wrapping_add(arg(args, 1) as u32));
    u64::from(old)
}

/// `InterlockedCompareExchange(volatile LONG *Destination, LONG Exchange, LONG Comperand)`.
fn interlocked_compare_exchange(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    let current = win32.memory.read_u32(ptr).unwrap_or(0);
    if current == arg(args, 2) as u32 {
        let _ = win32.memory.write_u32(ptr, arg(args, 1) as u32);
    }
    u64::from(current)
}

/// `AllocConsole()`: a console is always attached in the model.
fn alloc_console(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `FreeConsole()`: detach is accepted inertly (handles stay valid).
fn free_console(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.k32.console_input.clear();
    1
}

/// `AttachConsole(dwProcessId)`: attaching is accepted inertly.
fn attach_console(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `GetConsoleTitleA/W(lpConsoleTitle, nSize)`.
fn get_console_title(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let title = win32.k32.console_title.clone();
    write_dir_string(win32, arg(args, 0), arg(args, 1), &title, wide)
}

/// `SetConsoleTitleA/W(lpConsoleTitle)`.
fn set_console_title(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let ptr = arg(args, 0);
    if ptr == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let title = if wide {
        read_wide_n(&win32.memory, ptr, -1)
            .map(|units| wide_to_string(&units))
            .unwrap_or_default()
    } else {
        read_cstring(&win32.memory, ptr, 4096).unwrap_or_default()
    };
    win32.k32.console_title = title;
    1
}

/// `GetConsoleCursorInfo(hConsoleOutput, lpConsoleCursorInfo)`:
/// `CONSOLE_CURSOR_INFO { DWORD dwSize; BOOL bVisible; }`.
fn get_console_cursor_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let _ = win32.memory.write_u32(out, 8);
    let _ = win32
        .memory
        .write_u32(out + 4, u32::from(win32.k32.console_cursor_visible));
    1
}

/// `SetConsoleCursorInfo(hConsoleOutput, lpConsoleCursorInfo)`.
fn set_console_cursor_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 1);
    if ptr == 0 || win32.memory.read_u32(ptr).unwrap_or(0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.k32.console_cursor_visible = win32.memory.read_u32(ptr + 4).unwrap_or(0) != 0;
    1
}

/// `SetConsoleCursorPosition(hConsoleOutput, dwCursorPosition)`.
fn set_console_cursor_position(win32: &mut Win32, args: &[u64]) -> u64 {
    let coord = arg(args, 1);
    let x = (coord & 0xffff) as u16 as i16;
    let y = ((coord >> 16) & 0xffff) as u16 as i16;
    win32.k32.console_cursor = (x, y);
    1
}

/// `SetConsoleOutputCP(wCodePageID)`.
fn set_console_output_cp(win32: &mut Win32, args: &[u64]) -> u64 {
    let cp = arg(args, 0) as u32;
    if cp == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.k32.console_output_cp = cp;
    1
}

/// `FillConsoleOutputAttribute(hConsoleOutput, wAttribute, nLength, dwWriteCoord, lpNumberOfAttrsWritten)`.
fn fill_console_output_attribute(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 4) != 0 {
        let _ = win32.memory.write_u32(arg(args, 4), arg(args, 2) as u32);
    }
    1
}

/// `FillConsoleOutputCharacterA/W`: the cell buffer is not retained;
/// the written count is reported as fully filled.
fn fill_console_output_character(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 4) != 0 {
        let _ = win32.memory.write_u32(arg(args, 4), arg(args, 2) as u32);
    }
    1
}

/// Serialized `INPUT_RECORD` size for the guest architecture.
fn console_record_size(win32: &Win32) -> u64 {
    if win32.arch() == GuestArch::X64 { 32 } else { 20 }
}

fn write_console_record(
    win32: &mut Win32,
    ptr: u64,
    record: &ConsoleInputRecord,
    wide: bool,
) -> bool {
    let x64 = win32.arch() == GuestArch::X64;
    let ev = if x64 { 8usize } else { 4usize };
    let mut bytes = vec![0u8; if x64 { 32 } else { 20 }];
    let ty: u16 = match record {
        ConsoleInputRecord::Key { .. } => 0x0001,
        ConsoleInputRecord::Mouse { .. } => 0x0002,
        ConsoleInputRecord::Resize { .. } => 0x0004,
        ConsoleInputRecord::Menu { .. } => 0x0008,
        ConsoleInputRecord::Focus { .. } => 0x0010,
    };
    bytes[0..2].copy_from_slice(&ty.to_le_bytes());
    match record {
        ConsoleInputRecord::Key { down, repeat, vk, scan, ch, ctrl } => {
            bytes[ev..ev + 4].copy_from_slice(&i32::from(*down).to_le_bytes());
            bytes[ev + 4..ev + 6].copy_from_slice(&repeat.to_le_bytes());
            bytes[ev + 6..ev + 8].copy_from_slice(&vk.to_le_bytes());
            bytes[ev + 8..ev + 10].copy_from_slice(&scan.to_le_bytes());
            if wide {
                bytes[ev + 10..ev + 12].copy_from_slice(&ch.to_le_bytes());
            } else {
                bytes[ev + 10] = *ch as u8;
            }
            bytes[ev + 12..ev + 16].copy_from_slice(&ctrl.to_le_bytes());
        }
        ConsoleInputRecord::Mouse { x, y, buttons, wheel, flags, ctrl } => {
            bytes[ev..ev + 2].copy_from_slice(&x.to_le_bytes());
            bytes[ev + 2..ev + 4].copy_from_slice(&y.to_le_bytes());
            let combined = (*buttons & 0xffff) | ((u32::from(*wheel as u16)) << 16);
            bytes[ev + 4..ev + 8].copy_from_slice(&combined.to_le_bytes());
            bytes[ev + 8..ev + 12].copy_from_slice(&ctrl.to_le_bytes());
            bytes[ev + 12..ev + 16].copy_from_slice(&flags.to_le_bytes());
        }
        ConsoleInputRecord::Resize { width, height } => {
            bytes[ev..ev + 2].copy_from_slice(&width.to_le_bytes());
            bytes[ev + 2..ev + 4].copy_from_slice(&height.to_le_bytes());
        }
        ConsoleInputRecord::Focus { gained } => {
            bytes[ev..ev + 4].copy_from_slice(&i32::from(*gained).to_le_bytes());
        }
        ConsoleInputRecord::Menu { command } => {
            bytes[ev..ev + 4].copy_from_slice(&command.to_le_bytes());
        }
    }
    win32.memory.write(ptr, &bytes).is_ok()
}

fn read_console_record(
    win32: &Win32,
    ptr: u64,
    wide: bool,
) -> Option<ConsoleInputRecord> {
    let x64 = win32.arch() == GuestArch::X64;
    let ev = if x64 { 8usize } else { 4usize };
    let mut bytes = vec![0u8; if x64 { 32 } else { 20 }];
    win32.memory.read(ptr, &mut bytes).ok()?;
    let ty = u16::from_le_bytes(bytes[0..2].try_into().ok()?);
    let u16_at = |off: usize| u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());
    let u32_at = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
    match ty {
        0x0001 => {
            let ch = if wide {
                u16_at(ev + 10)
            } else {
                u32::from(bytes[ev + 10]) as u16
            };
            Some(ConsoleInputRecord::Key {
                down: u32_at(ev) != 0,
                repeat: u16_at(ev + 4),
                vk: u16_at(ev + 6),
                scan: u16_at(ev + 8),
                ch,
                ctrl: u32_at(ev + 12),
            })
        }
        0x0002 => {
            let combined = u32_at(ev + 4);
            Some(ConsoleInputRecord::Mouse {
                x: u16_at(ev) as i16,
                y: u16_at(ev + 2) as i16,
                buttons: combined & 0xffff,
                wheel: (combined >> 16) as u16 as i16,
                flags: u32_at(ev + 12),
                ctrl: u32_at(ev + 8),
            })
        }
        0x0004 => Some(ConsoleInputRecord::Resize {
            width: u16_at(ev) as i16,
            height: u16_at(ev + 2) as i16,
        }),
        0x0010 => Some(ConsoleInputRecord::Focus {
            gained: u32_at(ev) != 0,
        }),
        0x0008 => Some(ConsoleInputRecord::Menu {
            command: u32_at(ev),
        }),
        _ => None,
    }
}

/// `GetNumberOfConsoleInputEvents(hConsoleInput, lpNumberOfEvents)`.
fn get_number_of_console_input_events(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 1) != 0 {
        let _ = win32
            .memory
            .write_u32(arg(args, 1), win32.k32.console_input.len() as u32);
    }
    1
}

/// `PeekConsoleInputA/W`: copy pending records without consuming them.
fn peek_console_input(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let buffer = arg(args, 1);
    let count = arg(args, 2) as usize;
    let size = console_record_size(win32);
    let mut peeked = 0u64;
    let records: Vec<ConsoleInputRecord> =
        win32.k32.console_input.iter().take(count).cloned().collect();
    for (index, record) in records.iter().enumerate() {
        if buffer == 0 || !write_console_record(win32, buffer + index as u64 * size, record, wide) {
            break;
        }
        peeked += 1;
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), peeked as u32);
    }
    1
}

/// `ReadConsoleInputA/W` (non-blocking core): pops pending records.
/// The session intercepts this call and parks the thread while the queue
/// is empty, so guests still observe blocking semantics.
fn read_console_input(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let buffer = arg(args, 1);
    let count = arg(args, 2) as usize;
    let size = console_record_size(win32);
    let mut read = 0u64;
    for index in 0..count {
        let Some(record) = win32.k32.console_input.pop_front() else {
            break;
        };
        if buffer == 0 || !write_console_record(win32, buffer + index as u64 * size, &record, wide) {
            win32.k32.console_input.push_front(record);
            break;
        }
        read += 1;
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), read as u32);
    }
    if read == 0 {
        win32.last_error = 259; // ERROR_NO_MORE_ITEMS (session parks instead)
        0
    } else {
        1
    }
}

/// `WriteConsoleInputW`: inject records into the console input queue.
fn write_console_input(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 1);
    let count = arg(args, 2) as usize;
    let size = console_record_size(win32);
    let mut written = 0u64;
    for index in 0..count {
        match read_console_record(win32, buffer + index as u64 * size, true) {
            Some(record) => {
                win32.k32.console_input.push_back(record);
                written += 1;
            }
            None => break,
        }
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), written as u32);
    }
    1
}

/// PE optional-header facts for a loaded image base.
fn pe_image_info(win32: &Win32, base: u64) -> Option<(u32, u32)> {
    let mem = &win32.memory;
    if mem.read_u16(base).ok()? != 0x5A4D {
        return None;
    }
    let lfanew = mem.read_u32(base.checked_add(0x3c)?).ok()?;
    if lfanew > 0x1000 {
        return None;
    }
    let nt = base.checked_add(u64::from(lfanew))?;
    if mem.read_u32(nt).ok()? != 0x0000_4550 {
        return None;
    }
    let opt = nt.checked_add(24)?;
    let entry_rva = mem.read_u32(opt.checked_add(16)?).ok()?;
    let size_of_image = mem.read_u32(opt.checked_add(56)?).ok()?;
    Some((size_of_image, entry_rva))
}

/// `K32EnumProcesses(aModule, cb, lpcbNeeded)`: modelled process ids.
fn k32_enum_processes(win32: &mut Win32, args: &[u64]) -> u64 {
    let mut pids = vec![win32.process_id];
    for snapshot in win32.k32.toolhelp.values() {
        if let Some(processes) = &snapshot.processes {
            for entry in processes {
                if !pids.contains(&entry.pid) {
                    pids.push(entry.pid);
                }
            }
        }
    }
    let array = arg(args, 0);
    let capacity = (arg(args, 1) / 4) as usize;
    for (index, pid) in pids.iter().take(capacity).enumerate() {
        if array != 0 {
            let _ = win32.memory.write_u32(array + index as u64 * 4, *pid);
        }
    }
    if arg(args, 2) != 0 {
        let _ = win32
            .memory
            .write_u32(arg(args, 2), (pids.len() * 4) as u32);
    }
    1
}

/// `K32EnumProcessModules(hProcess, lphModule, cb, lpcbNeeded)`: bases of
/// the registered native modules (guest PE modules are enumerated by the
/// session-side equivalent in newer profiles; the model lists natives).
fn k32_enum_process_modules(win32: &mut Win32, args: &[u64]) -> u64 {
    let bases: Vec<u64> = win32.native_modules().iter().map(|m| m.base).collect();
    let array = arg(args, 1);
    let ptr_size = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
    let capacity = (arg(args, 2) / ptr_size) as usize;
    let arch = win32.arch();
    for (index, base) in bases.iter().take(capacity).enumerate() {
        if array != 0 {
            let _ = write_ptr(
                &mut win32.memory,
                arch,
                array + index as u64 * ptr_size,
                *base,
            );
        }
    }
    if arg(args, 3) != 0 {
        let _ = win32
            .memory
            .write_u32(arg(args, 3), (bases.len() as u64 * ptr_size) as u32);
    }
    1
}

/// `K32GetModuleInformation(hProcess, hModule, lpmodinfo, cb)`.
fn k32_get_module_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let module = arg(args, 1);
    let out = arg(args, 2);
    let capacity = arg(args, 3);
    let ptr_size = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
    if out == 0 || capacity < ptr_size + 8 {
        win32.last_error = 122;
        return 0;
    }
    let Some((size_of_image, entry_rva)) = pe_image_info(win32, module) else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    let arch = win32.arch();
    write_ptr(&mut win32.memory, arch, out, module);
    let _ = win32
        .memory
        .write_u32(out + ptr_size, size_of_image);
    let _ = win32
        .memory
        .write_u32(out + ptr_size + 4, module.wrapping_add(u64::from(entry_rva)) as u32);
    1
}

/// Module name for a native-module base (psapi helpers).
fn native_module_name(win32: &Win32, module: u64) -> Option<String> {
    win32
        .native_modules()
        .iter()
        .find(|m| m.base == module)
        .map(|m| m.name.clone())
}

/// `K32GetModuleBaseNameW(hProcess, hModule, lpBaseName, nSize)`.
fn k32_get_module_base_name_w(win32: &mut Win32, args: &[u64]) -> u64 {
    match native_module_name(win32, arg(args, 1)) {
        Some(name) => write_dir_string(win32, arg(args, 2), arg(args, 3), &name, true),
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

/// `K32GetModuleFileNameExW` / `GetModuleFileNameExW` (psapi).
fn k32_get_module_file_name_ex_w(win32: &mut Win32, args: &[u64]) -> u64 {
    match native_module_name(win32, arg(args, 1)) {
        Some(name) => {
            let full = format!("C:\\{name}");
            write_dir_string(win32, arg(args, 2), arg(args, 3), &full, true)
        }
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

/// `K32GetProcessMemoryInfo` / `GetProcessMemoryInfo` (psapi): fixed
/// 64 MiB working-set picture.
fn get_process_memory_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    let capacity = arg(args, 2);
    let x64 = win32.arch() == GuestArch::X64;
    let needed: u64 = if x64 { 72 } else { 40 };
    if out == 0 || capacity < needed {
        if out != 0 {
            let _ = win32.memory.write_u32(out, needed as u32);
        }
        win32.last_error = 122;
        return 0;
    }
    let _ = win32.memory.write(out, &vec![0u8; needed as usize]);
    let _ = win32.memory.write_u32(out, needed as u32);
    let ws: u64 = 64 * 1024 * 1024;
    let (peak_at, ws_at) = if x64 { (8u64, 16u64) } else { (8u64, 12u64) };
    let _ = win32.memory.write_u64(out + peak_at, ws);
    let _ = win32.memory.write_u64(out + ws_at, ws);
    1
}

/// `K32QueryWorkingSetEx(hProcess, lpBuffer, nLength)`: one zeroed entry.
fn k32_query_working_set_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 1);
    let size = arg(args, 2) as usize;
    if buffer == 0 || size < 16 {
        win32.last_error = 122;
        return 0;
    }
    let _ = win32.memory.write(buffer, &vec![0u8; size.min(64)]);
    let _ = win32.memory.write_u32(buffer, 1);
    1
}

/// `OpenThread(dwDesiredAccess, bInheritHandle, dwThreadId)`.
fn open_thread(win32: &mut Win32, args: &[u64]) -> u64 {
    let tid = arg(args, 2) as u32;
    match win32.threads.get(tid) {
        Some(info) if info.handle != 0 => info.handle,
        _ => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }
}

/// `ReadProcessMemory(hProcess, lpBaseAddress, lpBuffer, nSize, lpNumberOfBytesRead)`:
/// same-address-space copy (single-process model).
fn read_process_memory(win32: &mut Win32, args: &[u64]) -> u64 {
    let base = arg(args, 1);
    let buffer = arg(args, 2);
    let size = arg(args, 3) as usize;
    let mut copied = 0usize;
    while copied < size {
        let want = (size - copied).min(8192);
        let mut chunk = vec![0u8; want];
        if win32.memory.read(base + copied as u64, &mut chunk).is_err() {
            break;
        }
        if win32.memory.write(buffer + copied as u64, &chunk).is_err() {
            break;
        }
        copied += want;
    }
    if arg(args, 4) != 0 {
        let _ = win32.memory.write_u32(arg(args, 4), copied as u32);
    }
    if copied == size {
        win32.last_error = 0;
        1
    } else {
        win32.last_error = 299; // ERROR_PARTIAL_COPY
        0
    }
}

/// `GetFileTime(hFile, lpCreationTime, lpLastAccessTime, lpLastWriteTime)`.
fn get_file_time(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let ft = match win32.files.handle_info(handle) {
        Some((_, info)) => filetime_from_unix(info.mtime_unix),
        None if win32.pipe_end(handle).is_some() => 0,
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            return 0;
        }
    };
    for index in [1usize, 2, 3] {
        write_filetime(win32, arg(args, index), ft);
    }
    1
}

/// `GetFileInformationByHandleEx(hFile, FileInformationClass, lpBuffer, dwBufferSize)`.
fn get_file_information_by_handle_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let class = arg(args, 1) as u32;
    let buffer = arg(args, 2);
    let size = arg(args, 3) as usize;
    let Some((path, info)) = win32.files.handle_info(handle) else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    let ft = filetime_from_unix(info.mtime_unix);
    match class {
        0 => {
            // FILE_BASIC_INFO: four FILETIMEs + attributes.
            let needed = 36usize;
            if size < needed || buffer == 0 {
                win32.last_error = 122;
                return 0;
            }
            for off in [0u64, 8, 16, 24] {
                let _ = win32.memory.write_u64(buffer + off, ft);
            }
            let attrs: u32 = if info.is_dir {
                0x10
            } else if info.readonly {
                0x21
            } else {
                0x20
            };
            let _ = win32.memory.write_u32(buffer + 32, attrs);
            1
        }
        1 => {
            // FILE_STANDARD_INFO: allocation/end sizes, links, flags.
            let needed = 24usize;
            if size < needed || buffer == 0 {
                win32.last_error = 122;
                return 0;
            }
            let alloc = if info.is_dir {
                0
            } else {
                info.size.div_ceil(512) * 512
            };
            let _ = win32.memory.write_u64(buffer, alloc);
            let _ = win32.memory.write_u64(buffer + 8, if info.is_dir { 0 } else { info.size });
            let _ = win32.memory.write_u32(buffer + 16, 1);
            let _ = win32.memory.write_u8(buffer + 20, 0);
            let _ = win32.memory.write_u8(buffer + 21, u8::from(info.is_dir));
            1
        }
        2 => {
            // FILE_NAME_INFO: UTF-16 length + name (no NUL).
            let units: Vec<u16> = path.encode_utf16().collect();
            let needed = 4 + units.len() * 2;
            if size < needed || buffer == 0 {
                win32.last_error = 122;
                return 0;
            }
            let _ = win32
                .memory
                .write_u32(buffer, (units.len() * 2) as u32);
            let _ = write_wide(&mut win32.memory, buffer + 4, &units);
            1
        }
        _ => {
            win32.last_error = 50; // ERROR_NOT_SUPPORTED
            0
        }
    }
}

/// `SetFileInformationByHandle`: FILE_BASIC_INFO (readonly bit) and
/// FILE_DISPOSITION_INFO are accepted; other classes are unsupported.
fn set_file_information_by_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let class = arg(args, 1) as u32;
    let buffer = arg(args, 2);
    match class {
        0 if buffer != 0 => {
            if let Some((path, _)) = win32.files.handle_info(handle) {
                let attrs = win32.memory.read_u32(buffer + 32).unwrap_or(0);
                let _ = win32.files.set_attributes(&path, attrs & 0x01);
            }
            1
        }
        4 => 1, // FileDispositionInfo: delete-on-close is not modelled.
        _ => {
            win32.last_error = 50;
            0
        }
    }
}

/// `ReplaceFileW/A`: backup copy (when requested) + rename over.
fn replace_file(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let read = |index: usize| -> Option<String> {
        if wide {
            read_wide_n(&win32.memory, arg(args, index), 4096)
                .map(|units| wide_to_string(&units))
        } else {
            read_cstring(&win32.memory, arg(args, index), 4096)
        }
    };
    let (Some(replaced), Some(replacement)) = (read(0), read(1)) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let host_replaced = win32.files.policy().resolve(&replaced).map(|r| r.host_path);
    let host_replacement = win32.files.policy().resolve(&replacement).map(|r| r.host_path);
    let (Ok(host_replaced), Ok(host_replacement)) = (host_replaced, host_replacement) else {
        win32.last_error = ERROR_FILE_NOT_FOUND;
        return 0;
    };
    if arg(args, 2) != 0 {
        let backup = if wide {
            read_wide_n(&win32.memory, arg(args, 2), -1)
                .map(|units| wide_to_string(&units))
        } else {
            read_cstring(&win32.memory, arg(args, 2), 4096)
        };
        if let Some(backup) = backup {
            if let Ok(host_backup) = win32.files.policy().resolve(&backup) {
                let _ = std::fs::copy(&host_replaced, &host_backup.host_path);
            }
        }
    }
    if std::fs::rename(&host_replacement, &host_replaced).is_ok() {
        1
    } else {
        win32.last_error = ERROR_FILE_NOT_FOUND;
        0
    }
}

/// `ReOpenFile(hObject, dwDesiredAccess, dwShareMode, dwFlagsAndAttributes)`.
fn reopen_file(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if win32.files.is_open(handle) || win32.pipe_end(handle).is_some() {
        handle
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        u64::MAX
    }
}

/// `CreateHardLinkW/A(lpFileName, lpExistingFileName, lpSecurityAttributes)`.
fn create_hard_link(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let read = |index: usize| -> Option<String> {
        if wide {
            read_wide_n(&win32.memory, arg(args, index), 4096)
                .map(|units| wide_to_string(&units))
        } else {
            read_cstring(&win32.memory, arg(args, index), 4096)
        }
    };
    let (Some(link), Some(target)) = (read(0), read(1)) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let host_link = win32.files.policy().resolve(&link).map(|r| r.host_path);
    let host_target = win32.files.policy().resolve(&target).map(|r| r.host_path);
    match (host_link, host_target) {
        (Ok(host_link), Ok(host_target)) if std::fs::hard_link(&host_target, &host_link).is_ok() => 1,
        _ => {
            win32.last_error = 2;
            0
        }
    }
}

/// `CreateSymbolicLinkW/A(lpSymlinkFileName, lpTargetFileName, dwFlags)`.
fn create_symbolic_link(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let read = |index: usize| -> Option<String> {
        if wide {
            read_wide_n(&win32.memory, arg(args, index), 4096)
                .map(|units| wide_to_string(&units))
        } else {
            read_cstring(&win32.memory, arg(args, index), 4096)
        }
    };
    let (Some(link), Some(target)) = (read(0), read(1)) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    let host_link = win32.files.policy().resolve(&link).map(|r| r.host_path);
    let created: std::result::Result<(), ()> = {
        #[cfg(unix)]
        {
            host_link
                .map_err(|_| ())
                .and_then(|host| std::os::unix::fs::symlink(&target, &host).map_err(|_| ()))
        }
        #[cfg(not(unix))]
        {
            Err(())
        }
    };
    match created {
        Ok(()) => 1,
        Err(()) => {
            win32.last_error = 2;
            0
        }
    }
}

/// `CopyFileExA/W`: delegates to `CopyFile` (progress/cancel ignored).
fn copy_file_ex(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = if wide { "CopyFileW" } else { "CopyFileA" };
    win32.dispatch("kernel32.dll", name, &[arg(args, 0), arg(args, 1), arg(args, 2)])
        .unwrap_or(0)
}

/// `ReadDirectoryChangesW`: no watch model — reports zero changes.
fn read_directory_changes(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 5) != 0 {
        let _ = win32.memory.write_u32(arg(args, 5), 0);
    }
    1
}

/// `AddVectoredExceptionHandler(First, Handler)`: registration only
/// (handlers are not invoked by the unwind path), returns a handle.
fn add_vectored_exception_handler(win32: &mut Win32, args: &[u64]) -> u64 {
    let handler = arg(args, 1);
    if handler == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let id = win32.k32.next_vectored;
    win32.k32.next_vectored = id.saturating_add(1);
    win32.k32.vectored_handlers.insert(id, handler);
    id
}

/// `RemoveVectoredExceptionHandler(hVectoredExceptionHandler)`.
fn remove_vectored_exception_handler(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(win32.k32.vectored_handlers.remove(&arg(args, 0)).is_some())
}

/// `InitializeProcThreadAttributeList(lpAttributeList, dwCount, dwFlags, lpSize)`.
fn initialize_proc_thread_attribute_list(win32: &mut Win32, args: &[u64]) -> u64 {
    let attr_list = arg(args, 0);
    let count = arg(args, 1) as u32;
    let size_ptr = arg(args, 3);
    let required = 16u64 + u64::from(count) * 24;
    if size_ptr != 0 {
        let capacity = u64::from(win32.memory.read_u32(size_ptr).unwrap_or(0));
        if attr_list == 0 || capacity < required {
            let _ = win32.memory.write_u64(size_ptr, required);
            win32.last_error = 122;
            return 0;
        }
    } else if attr_list == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.k32.proc_thread_attrs.insert(attr_list, count);
    let _ = win32.memory.write(attr_list, &vec![0u8; required as usize]);
    1
}

/// `UpdateProcThreadAttribute`: validated against the initialized list.
fn update_proc_thread_attribute(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.k32.proc_thread_attrs.contains_key(&arg(args, 0)) {
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `DeleteProcThreadAttributeList(lpAttributeList)`.
fn delete_proc_thread_attribute_list(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.k32.proc_thread_attrs.remove(&arg(args, 0));
    0
}

/// `CreateJobObjectA/W(lpJobAttributes, lpName)`.
fn create_job_object(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = if arg(args, 1) == 0 {
        String::new()
    } else if wide {
        read_wide_n(&win32.memory, arg(args, 1), -1)
            .map(|units| wide_to_string(&units))
            .unwrap_or_default()
    } else {
        read_cstring(&win32.memory, arg(args, 1), 4096).unwrap_or_default()
    };
    let handle = win32.handles.insert(KernelObject::File {
        name: format!("job:{name}"),
    });
    win32.k32.jobs.insert(handle);
    handle
}

/// `AssignProcessToJobObject(hJob, hProcess)`.
fn assign_process_to_job_object(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.k32.jobs.contains(&arg(args, 0)) {
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `SetInformationJobObject(hJob, JobObjectInformationClass, ...)`.
fn set_information_job_object(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.k32.jobs.contains(&arg(args, 0)) {
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `Beep(dwFreq, dwDuration)`: no speaker is modelled; report success.
fn beep(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `AreFileApisANSI()`: path arguments are read in the caller's encoding,
/// so ANSI-only mode is not in effect.
fn are_file_apis_ansi(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `GetLogicalDrives()`: logical drives C: and D: (sandbox roots).
fn get_logical_drives(_win32: &mut Win32, _args: &[u64]) -> u64 {
    (1 << 2) | (1 << 3)
}

/// `GetDriveTypeA/W(lpRootPathName)`: DRIVE_FIXED (3) for every root.
fn get_drive_type(_win32: &mut Win32, _args: &[u64]) -> u64 {
    3
}

/// `GetDiskFreeSpaceA/W`: fixed sandbox-volume geometry.
fn get_disk_free_space(win32: &mut Win32, args: &[u64]) -> u64 {
    for (index, value) in [(1usize, 8u32), (2, 512), (3, 524_288), (4, 1_048_576)] {
        let ptr = arg(args, index);
        if ptr != 0 {
            let _ = win32.memory.write_u32(ptr, value);
        }
    }
    1
}

/// `CancelIoEx` / `CancelSynchronousIo`: no overlapped or synchronous I/O
/// is ever left pending by the model, so cancellation trivially succeeds.
fn cancel_io_ex(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `LockFile` / `UnlockFile`: byte-range locks are not enforced at the
/// Win32 layer (the CRT `_locking` table is separate); accept both calls.
fn lock_file(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `FileTimeToLocalFileTime` / `LocalFileTimeToFileTime`: the sandbox runs
/// on a single clock, so local and file time coincide (copy through).
fn file_time_to_local_file_time(win32: &mut Win32, args: &[u64]) -> u64 {
    let (src, dst) = (arg(args, 0), arg(args, 1));
    if src == 0 || dst == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let value = win32.memory.read_u64(src).unwrap_or(0);
    let _ = win32.memory.write_u64(dst, value);
    1
}

/// `HeapValidate`: heaps are guest allocations the model does not corrupt.
fn heap_validate(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `HeapCompact`: no heap bookkeeping to reclaim.
fn heap_compact(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `HeapWalk`: enumeration ends immediately.
fn heap_walk(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.last_error = 259; // ERROR_NO_MORE_ITEMS
    0
}

/// `HeapQueryInformation` / `HeapSetInformation`: no heap metadata model;
/// honest unsupported-function failure.
fn heap_query_or_set_information(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.last_error = 50; // ERROR_NOT_SUPPORTED
    0
}

/// `SetLocalTime(lpSystemTime)`: the sandbox clock is not settable;
/// accept well-formed calls without moving it.
fn set_local_time(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    1
}

/// `EnumSystemLocalesA`: mirrors the W form (callback enumeration is not
/// implemented at this layer; the locale list is `ENUMERABLE_LOCALES`).
fn enum_system_locales_a(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 120; // ERROR_CALL_NOT_IMPLEMENTED
    0
}

/// `SetThreadStackGuarantee(lpStackSize)`: report the default guarantee.
fn set_thread_stack_guarantee(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 0);
    if ptr != 0 {
        let _ = win32.memory.write_u32(ptr, 0x0001_0000);
    }
    1
}

/// `GetSystemPowerStatus(lpSystemPowerStatus)`: AC line, no battery.
fn get_system_power_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    // SYSTEM_POWER_STATUS: ACLineStatus (1 = AC), BatteryFlag (128 = no
    // system battery), BatteryLifePercent (255 = unknown), reserved, then
    // two unknown u32 lifetimes.
    let block = [
        1u8, 128, 255, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    if win32.memory.write(out, &block).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `SetThreadExecutionState(esFlags)`: records the request and returns the
/// previous state.  There is no host sleep or screensaver to control, so
/// the flags have no host effect (documented approximation).
fn set_thread_execution_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let flags = arg(args, 0) as u32;
    if flags == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let previous = win32.k32.execution_state;
    win32.k32.execution_state = flags;
    win32.last_error = 0;
    u64::from(previous)
}

/// Whether `handle` names a process object (the pseudo-handle included).
fn is_process_handle(win32: &Win32, handle: u64) -> bool {
    handle == PSEUDO_HANDLE_CURRENT_PROCESS
        || matches!(
            win32.handles.get(handle),
            Some(KernelObject::Process { .. })
        )
}

/// `GetProcessAffinityMask(hProcess, lpProcessAffinityMask,
/// lpSystemAffinityMask)`: the emulated machine reports one processor, in
/// step with `GetSystemInfo`.
fn get_process_affinity_mask(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let process_out = arg(args, 1);
    let system_out = arg(args, 2);
    if !is_process_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if process_out == 0 || system_out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let arch = win32.arch();
    if !write_ptr(&mut win32.memory, arch, process_out, 1)
        || !write_ptr(&mut win32.memory, arch, system_out, 1)
    {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `FILETIME` for a `SystemTime` (100 ns ticks since 1601).
fn system_time_to_filetime(time: std::time::SystemTime) -> u64 {
    let unix_ms = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    crate::time::unix_ms_to_filetime(unix_ms)
}

/// `GetProcessTimes(hProcess, lpCreationTime, lpExitTime, lpKernelTime,
/// lpUserTime)`.  Creation time is the session start and user time the wall
/// clock elapsed since then - the interpreter cannot attribute guest CPU
/// time, so kernel time is zero and this is documented as an approximation.
fn get_process_times(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let creation = arg(args, 1);
    let exit = arg(args, 2);
    let kernel = arg(args, 3);
    let user = arg(args, 4);
    if !is_process_handle(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if creation == 0 || exit == 0 || kernel == 0 || user == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let start = win32.k32.process_start;
    let creation_time = system_time_to_filetime(start);
    let elapsed_ms = std::time::SystemTime::now()
        .duration_since(start)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let exit_time = if win32.exit_code().is_some() {
        system_time_to_filetime(std::time::SystemTime::now())
    } else {
        0
    };
    let ok = win32.memory.write_u64(creation, creation_time).is_ok()
        && win32.memory.write_u64(exit, exit_time).is_ok()
        && win32.memory.write_u64(kernel, 0).is_ok()
        && win32
            .memory
            .write_u64(user, elapsed_ms.saturating_mul(10_000))
            .is_ok();
    if !ok {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

// ----- overlapped I/O, device control and console screen buffer --------

/// `ERROR_IO_INCOMPLETE`.
const ERROR_IO_INCOMPLETE: u32 = 996;
/// `STATUS_PENDING` as stored in `OVERLAPPED.Internal`.
const STATUS_PENDING: u64 = 0x103;

/// Read `(Internal, InternalHigh)` from a guest `OVERLAPPED` (pointer-width
/// dependent layout).
fn overlapped_status(win32: &Win32, pointer: u64) -> (u64, u64) {
    match win32.arch() {
        GuestArch::X64 => (
            win32.memory.read_u64(pointer).unwrap_or(0),
            win32.memory.read_u64(pointer + 8).unwrap_or(0),
        ),
        GuestArch::X86 => (
            u64::from(win32.memory.read_u32(pointer).unwrap_or(0)),
            u64::from(win32.memory.read_u32(pointer + 4).unwrap_or(0)),
        ),
    }
}

/// Store `(Internal, InternalHigh)` into a guest `OVERLAPPED`.
fn write_overlapped_status(win32: &mut Win32, pointer: u64, status: u64, count: u64) {
    if pointer == 0 {
        return;
    }
    match win32.arch() {
        GuestArch::X64 => {
            let _ = win32.memory.write_u64(pointer, status);
            let _ = win32.memory.write_u64(pointer + 8, count);
        }
        GuestArch::X86 => {
            let _ = win32.memory.write_u32(pointer, status as u32);
            let _ = win32.memory.write_u32(pointer + 4, count as u32);
        }
    }
}

/// Translate an NTSTATUS stored in `OVERLAPPED.Internal` to a Win32 error.
fn ntstatus_to_win32(status: u32) -> u32 {
    match status {
        0xC000_0001 => 31,  // STATUS_UNSUCCESSFUL -> ERROR_GEN_FAILURE
        0xC000_0002 => 50,  // STATUS_NOT_IMPLEMENTED -> ERROR_NOT_SUPPORTED
        0xC000_0008 => 6,   // STATUS_INVALID_HANDLE
        0xC000_000D => 87,  // STATUS_INVALID_PARAMETER
        0xC000_0022 => 5,   // STATUS_ACCESS_DENIED
        0xC000_0034 => 2,   // STATUS_OBJECT_NAME_NOT_FOUND
        0xC000_0043 => 32,  // STATUS_SHARING_VIOLATION
        0xC000_007F => 112, // STATUS_DISK_FULL
        0xC000_0120 => 995, // STATUS_OPERATION_ABORTED
        _ => 31,
    }
}

/// `GetOverlappedResult(hFile, lpOverlapped, lpNumberOfBytesTransferred,
/// bWait)`.
///
/// All I/O in this runtime completes synchronously, so a completed
/// `OVERLAPPED` (written by `ReadFile`/`WriteFile`) is reported directly.  A
/// marker still holding `STATUS_PENDING` can never complete here, so even
/// with `bWait` it fails with `ERROR_IO_INCOMPLETE` instead of blocking the
/// host forever.
fn get_overlapped_result(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let overlapped = arg(args, 1);
    let out = arg(args, 2);
    let valid = win32.files.is_open(handle)
        || win32.pipe_end(handle).is_some()
        || win32.k32.is_console_handle(handle);
    if !valid {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if overlapped == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let (status, count) = overlapped_status(win32, overlapped);
    if status == STATUS_PENDING {
        win32.last_error = ERROR_IO_INCOMPLETE;
        return 0;
    }
    if out != 0 {
        let _ = win32.memory.write_u32(out, count as u32);
    }
    if status == 0 {
        win32.last_error = 0;
        1
    } else {
        win32.last_error = ntstatus_to_win32(status as u32);
        0
    }
}

/// `CancelIo(hFile)`: every operation completes synchronously, so a valid
/// handle has nothing pending and succeeds as a no-op.
fn cancel_io(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if win32.files.is_open(handle)
        || win32.pipe_end(handle).is_some()
        || win32.k32.is_console_handle(handle)
    {
        win32.last_error = 0;
        return 1;
    }
    win32.last_error = ERROR_INVALID_HANDLE;
    0
}

/// `DeviceIoControl(hDevice, dwIoControlCode, lpInBuffer, nInBufferSize,
/// lpOutBuffer, nOutBufferSize, lpBytesReturned, lpOverlapped)`.
///
/// Only control codes whose answer the sandboxed file model can derive
/// honestly are supported; everything else fails with
/// `ERROR_INVALID_FUNCTION` instead of pretending.
fn device_io_control(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let code = arg(args, 1) as u32;
    let in_buffer = arg(args, 2);
    let in_size = arg(args, 3);
    let out_buffer = arg(args, 4);
    let out_size = arg(args, 5);
    let returned_ptr = arg(args, 6);
    let overlapped = arg(args, 7);
    if !win32.files.is_open(handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if code == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
    const FSCTL_UNLOCK_VOLUME: u32 = 0x0009_001C;
    const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
    const FSCTL_GET_COMPRESSION: u32 = 0x0009_003C;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    const FSCTL_SET_COMPRESSION: u32 = 0x0009_C040;
    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
    const IOCTL_DISK_GET_DRIVE_GEOMETRY: u32 = 0x0007_0000;
    let mut output: Option<Vec<u8>> = None;
    match code {
        FSCTL_SET_SPARSE | FSCTL_LOCK_VOLUME | FSCTL_UNLOCK_VOLUME | FSCTL_DISMOUNT_VOLUME => {}
        FSCTL_SET_COMPRESSION => {
            if in_size < 2 || in_buffer == 0 {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
            let format = win32.memory.read_u16(in_buffer).unwrap_or(0);
            if format > 2 {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        }
        FSCTL_GET_COMPRESSION => output = Some(0u16.to_le_bytes().to_vec()), // COMPRESSION_FORMAT_NONE
        IOCTL_STORAGE_GET_DEVICE_NUMBER => {
            // STORAGE_DEVICE_NUMBER: FILE_DEVICE_DISK, device 0, partition 0.
            let mut bytes = Vec::with_capacity(12);
            bytes.extend_from_slice(&7u32.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            output = Some(bytes);
        }
        IOCTL_DISK_GET_DRIVE_GEOMETRY => {
            // DISK_GEOMETRY derived from the file size: 512-byte sectors,
            // 63 sectors per track, 255 tracks per cylinder.
            let size = win32.files.size(handle).unwrap_or(0);
            let bytes_per_sector: u32 = 512;
            let sectors_per_track: u32 = 63;
            let tracks_per_cylinder: u32 = 255;
            let per_cylinder = u64::from(bytes_per_sector)
                * u64::from(sectors_per_track)
                * u64::from(tracks_per_cylinder);
            let cylinders = (size / per_cylinder).max(1) as i64;
            let mut bytes = Vec::with_capacity(24);
            bytes.extend_from_slice(&cylinders.to_le_bytes());
            bytes.extend_from_slice(&12u32.to_le_bytes()); // FixedMedia
            bytes.extend_from_slice(&tracks_per_cylinder.to_le_bytes());
            bytes.extend_from_slice(&sectors_per_track.to_le_bytes());
            bytes.extend_from_slice(&bytes_per_sector.to_le_bytes());
            output = Some(bytes);
        }
        _ => {
            if returned_ptr != 0 {
                let _ = win32.memory.write_u32(returned_ptr, 0);
            }
            win32.last_error = ERROR_INVALID_FUNCTION;
            return 0;
        }
    }
    let count = match &output {
        Some(bytes) => {
            if out_buffer == 0 || out_size < bytes.len() as u64 {
                win32.last_error = ERROR_INSUFFICIENT_BUFFER;
                return 0;
            }
            if win32.memory.write(out_buffer, bytes).is_err() {
                win32.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
            bytes.len() as u32
        }
        None => 0,
    };
    if returned_ptr != 0 {
        let _ = win32.memory.write_u32(returned_ptr, count);
    }
    if overlapped != 0 {
        write_overlapped_status(win32, overlapped, 0, u64::from(count));
    }
    win32.last_error = 0;
    1
}

/// Whether `handle` is a console output handle.
fn is_console_output(win32: &Win32, handle: u64) -> bool {
    win32.k32.std_handles[1] == handle || win32.k32.std_handles[2] == handle
}

/// `GetConsoleScreenBufferInfo(hConsoleOutput, lpConsoleScreenBufferInfo)`.
/// The emulated console is a 1280x720 surface: 160x45 cells at 8x16.
fn get_console_screen_buffer_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let out = arg(args, 1);
    if !is_console_output(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let mut block = [0u8; 22];
    let put16 = |block: &mut [u8; 22], at: usize, value: i16| {
        block[at..at + 2].copy_from_slice(&value.to_le_bytes());
    };
    put16(&mut block, 0, CONSOLE_WIDTH); // dwSize.X
    put16(&mut block, 2, CONSOLE_HEIGHT); // dwSize.Y
    put16(&mut block, 4, win32.k32.console_cursor.0); // dwCursorPosition.X
    put16(&mut block, 6, win32.k32.console_cursor.1); // dwCursorPosition.Y
    block[8..10].copy_from_slice(&win32.k32.console_attributes.to_le_bytes());
    put16(&mut block, 10, 0); // srWindow.Left
    put16(&mut block, 12, 0); // srWindow.Top
    put16(&mut block, 14, CONSOLE_WIDTH - 1); // srWindow.Right
    put16(&mut block, 16, CONSOLE_HEIGHT - 1); // srWindow.Bottom
    put16(&mut block, 18, CONSOLE_WIDTH); // dwMaximumWindowSize.X
    put16(&mut block, 20, CONSOLE_HEIGHT); // dwMaximumWindowSize.Y
    if win32.memory.write(out, &block).is_err() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `SetConsoleTextAttribute(hConsoleOutput, wAttributes)`.
fn set_console_text_attribute(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if !is_console_output(win32, handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    win32.k32.console_attributes = arg(args, 1) as u16;
    win32.last_error = 0;
    1
}

// ----- toolhelp process/thread snapshots --------------------------------

const TH32CS_SNAPHEAPLIST: u32 = 0x1;
const TH32CS_SNAPPROCESS: u32 = 0x2;
const TH32CS_SNAPTHREAD: u32 = 0x4;
const TH32CS_SNAPMODULE: u32 = 0x8;
const TH32CS_SNAPMODULE32: u32 = 0x10;
const TH32CS_SNAPALL: u32 =
    TH32CS_SNAPHEAPLIST | TH32CS_SNAPPROCESS | TH32CS_SNAPTHREAD | TH32CS_SNAPMODULE;
const TH32CS_INHERIT: u32 = 0x8000_0000;
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;

/// File-name part of a guest path.
fn base_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_owned()
}

/// `CreateToolhelp32Snapshot(dwFlags, th32ProcessID)` over the emulated
/// process/thread tables.  Module and heap snapshots are not modelled.
fn create_toolhelp32_snapshot(win32: &mut Win32, args: &[u64]) -> u64 {
    let flags = arg(args, 0) as u32;
    if flags & !(TH32CS_SNAPALL | TH32CS_INHERIT) != 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return invalid_handle(win32.arch());
    }
    let want_process = flags & TH32CS_SNAPPROCESS != 0;
    let want_thread = flags & TH32CS_SNAPTHREAD != 0;
    let want_module = flags & (TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32) != 0;
    if want_module && !want_process && !want_thread && flags & TH32CS_SNAPHEAPLIST == 0 {
        // Module enumeration has no model; hand out nothing rather than a
        // snapshot that can never be walked.
        win32.last_error = ERROR_CALL_NOT_IMPLEMENTED;
        return invalid_handle(win32.arch());
    }
    let mut snapshot = ToolhelpSnapshot::default();
    if want_process {
        let mut processes = vec![ProcessEntry {
            pid: win32.process_id,
            parent: 0,
            threads: win32.threads.alive_count() as u32,
            exe: base_name(win32.executable_path()),
        }];
        for child in win32.children() {
            processes.push(ProcessEntry {
                pid: child.pid,
                parent: win32.process_id,
                threads: u32::from(child.is_running()),
                exe: base_name(&child.executable),
            });
        }
        snapshot.processes = Some(processes);
    }
    if want_thread {
        let mut threads = Vec::new();
        for thread in win32.threads.threads() {
            threads.push(ThreadEntry {
                tid: thread.id,
                owner: win32.process_id,
                base_priority: (8 + thread.priority).clamp(0, 31),
            });
        }
        for child in win32.children() {
            threads.push(ThreadEntry {
                tid: child.thread_id,
                owner: child.pid,
                base_priority: 8,
            });
        }
        snapshot.threads = Some(threads);
    }
    let handle = win32.handles.insert(KernelObject::File {
        name: "toolhelp32snapshot".into(),
    });
    win32.k32.toolhelp.insert(handle, snapshot);
    win32.last_error = 0;
    handle
}

/// Expected `PROCESSENTRY32(A/W)` size for the guest pointer width.
fn process_entry_size(arch: GuestArch, wide: bool) -> u64 {
    match (arch, wide) {
        (GuestArch::X64, false) => 304,
        (GuestArch::X64, true) => 568,
        (GuestArch::X86, false) => 296,
        (GuestArch::X86, true) => 556,
    }
}

/// Fill one `PROCESSENTRY32(A/W)` from a snapshot entry.
fn write_process_entry(
    win32: &mut Win32,
    out: u64,
    entry: &ProcessEntry,
    size: u64,
    wide: bool,
) -> bool {
    let x64 = win32.arch() == GuestArch::X64;
    let mut bytes = vec![0u8; size as usize];
    let default_heap = win32.heap.default_handle();
    let (module_at, threads_at, parent_at, pri_at, flags_at, exe_at) = if x64 {
        bytes[0..4].copy_from_slice(&(size as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes()); // cntUsage
        bytes[8..12].copy_from_slice(&entry.pid.to_le_bytes());
        bytes[16..24].copy_from_slice(&default_heap.to_le_bytes());
        (24usize, 28usize, 32usize, 36usize, 40usize, 44usize)
    } else {
        bytes[0..4].copy_from_slice(&(size as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&entry.pid.to_le_bytes());
        bytes[12..16].copy_from_slice(&(default_heap as u32).to_le_bytes());
        (16usize, 20usize, 24usize, 28usize, 32usize, 36usize)
    };
    bytes[module_at..module_at + 4].copy_from_slice(&1u32.to_le_bytes()); // th32ModuleID
    bytes[threads_at..threads_at + 4].copy_from_slice(&entry.threads.to_le_bytes());
    bytes[parent_at..parent_at + 4].copy_from_slice(&entry.parent.to_le_bytes());
    bytes[pri_at..pri_at + 4].copy_from_slice(&8i32.to_le_bytes()); // pcPriClassBase
    bytes[flags_at..flags_at + 4].copy_from_slice(&0u32.to_le_bytes()); // dwFlags
    if wide {
        for (index, unit) in entry.exe.encode_utf16().take(259).enumerate() {
            let at = exe_at + index * 2;
            bytes[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
    } else {
        let name = entry.exe.as_bytes();
        let count = name.len().min(259);
        bytes[exe_at..exe_at + count].copy_from_slice(&name[..count]);
    }
    win32.memory.write(out, &bytes).is_ok()
}

/// Shared body of `Process32First/Next(A/W)`.
fn process32_step(win32: &mut Win32, args: &[u64], wide: bool, first: bool) -> u64 {
    let handle = arg(args, 0);
    let out = arg(args, 1);
    let expected = process_entry_size(win32.arch(), wide);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let declared = u64::from(win32.memory.read_u32(out).unwrap_or(0));
    if declared != expected {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let entry = {
        let Some(snapshot) = win32.k32.toolhelp.get_mut(&handle) else {
            win32.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        if snapshot.processes.is_none() {
            win32.last_error = ERROR_INVALID_HANDLE;
            return 0;
        }
        if first {
            snapshot.process_cursor = 0;
        }
        let index = snapshot.process_cursor;
        let entry = snapshot
            .processes
            .as_ref()
            .and_then(|list| list.get(index))
            .cloned();
        if entry.is_some() {
            snapshot.process_cursor = index + 1;
        }
        entry
    };
    let Some(entry) = entry else {
        win32.last_error = ERROR_NO_MORE_FILES;
        return 0;
    };
    if !write_process_entry(win32, out, &entry, expected, wide) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `Process32First` (`PROCESSENTRY32`, ANSI).
fn process32_first(win32: &mut Win32, args: &[u64]) -> u64 {
    process32_step(win32, args, false, true)
}

/// `Process32Next` (`PROCESSENTRY32`, ANSI).
fn process32_next(win32: &mut Win32, args: &[u64]) -> u64 {
    process32_step(win32, args, false, false)
}

/// `Process32FirstW` (`PROCESSENTRY32W`).
fn process32_first_w(win32: &mut Win32, args: &[u64]) -> u64 {
    process32_step(win32, args, true, true)
}

/// `Process32NextW` (`PROCESSENTRY32W`).
fn process32_next_w(win32: &mut Win32, args: &[u64]) -> u64 {
    process32_step(win32, args, true, false)
}

/// Fill one `THREADENTRY32` (28 bytes on both pointer widths).
fn write_thread_entry(win32: &mut Win32, out: u64, entry: &ThreadEntry) -> bool {
    let mut bytes = [0u8; 28];
    bytes[0..4].copy_from_slice(&28u32.to_le_bytes()); // dwSize
    bytes[4..8].copy_from_slice(&0u32.to_le_bytes()); // cntUsage
    bytes[8..12].copy_from_slice(&entry.tid.to_le_bytes());
    bytes[12..16].copy_from_slice(&entry.owner.to_le_bytes());
    bytes[16..20].copy_from_slice(&entry.base_priority.to_le_bytes());
    bytes[20..24].copy_from_slice(&0i32.to_le_bytes()); // tpDeltaPri
    bytes[24..28].copy_from_slice(&0u32.to_le_bytes()); // dwFlags
    win32.memory.write(out, &bytes).is_ok()
}

/// Shared body of `Thread32First/Next`.
fn thread32_step(win32: &mut Win32, args: &[u64], first: bool) -> u64 {
    let handle = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    if win32.memory.read_u32(out).unwrap_or(0) != 28 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let entry = {
        let Some(snapshot) = win32.k32.toolhelp.get_mut(&handle) else {
            win32.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        if snapshot.threads.is_none() {
            win32.last_error = ERROR_INVALID_HANDLE;
            return 0;
        }
        if first {
            snapshot.thread_cursor = 0;
        }
        let index = snapshot.thread_cursor;
        let entry = snapshot
            .threads
            .as_ref()
            .and_then(|list| list.get(index))
            .cloned();
        if entry.is_some() {
            snapshot.thread_cursor = index + 1;
        }
        entry
    };
    let Some(entry) = entry else {
        win32.last_error = ERROR_NO_MORE_FILES;
        return 0;
    };
    if !write_thread_entry(win32, out, &entry) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

/// `Thread32First`.
fn thread32_first(win32: &mut Win32, args: &[u64]) -> u64 {
    thread32_step(win32, args, true)
}

/// `Thread32Next`.
fn thread32_next(win32: &mut Win32, args: &[u64]) -> u64 {
    thread32_step(win32, args, false)
}

// ----- anonymous pipes -------------------------------------------------

/// Maximum pipe buffer the emulator will allocate.
const MAX_PIPE_BYTES: usize = 1 << 20;

/// `CreatePipe(hReadPipe, hWritePipe, lpPipeAttributes, nSize)`.
///
/// The pipe is an in-memory byte stream inside [`K32State`]; inheritance
/// through `SECURITY_ATTRIBUTES` is not modelled because guest child
/// processes never run.
/// FILETIME pointer -> deadline instant (relative when the high bit is
/// set, absolute otherwise; 0 is already due).
fn filetime_to_deadline(win32: &Win32, ptr: u64) -> std::time::Instant {
    let now = std::time::Instant::now();
    if ptr == 0 {
        return now;
    }
    let value = win32.memory.read_u64(ptr).unwrap_or(0);
    if value == 0 {
        return now;
    }
    if value >> 63 != 0 {
        let ticks = (-(value as i64)) as u64;
        return now + std::time::Duration::from_nanos(ticks.saturating_mul(100));
    }
    let current = filetime_now();
    if value <= current {
        now
    } else {
        now + std::time::Duration::from_nanos((value - current).saturating_mul(100))
    }
}

fn mint_named_handle(win32: &mut Win32, prefix: &str) -> u64 {
    let id = win32.k32.next_pipe;
    win32.k32.next_pipe = id.saturating_add(1);
    win32.handles.insert(KernelObject::File {
        name: format!("{prefix}:{id}"),
    })
}

fn waitable_timer_common(win32: &mut Win32, name: Option<String>, manual_reset: bool) -> u64 {
    if let Some(name) = &name {
        if let Some(existing) = win32.k32.named_timers.get(name) {
            return *existing;
        }
    }
    let handle = win32.handles.insert(KernelObject::Event {
        signaled: false,
        manual: manual_reset,
    });
    win32.k32.timers.insert(
        handle,
        WaitableTimerState {
            due: None,
            period_ms: 0,
            completion: 0,
            completion_param: 0,
        },
    );
    if let Some(name) = name {
        win32.k32.named_timers.insert(name, handle);
    }
    handle
}

/// `CreateWaitableTimerExW(lpTimerAttributes, lpTimerName, dwFlags, dwDesiredAccess)`.
fn create_waitable_timer_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let manual = arg(args, 2) & 0x1 != 0;
    let name = if arg(args, 1) == 0 {
        None
    } else {
        read_wide_n(&win32.memory, arg(args, 1), -1)
            .map(|units| wide_to_string(&units))
            .filter(|s| !s.is_empty())
    };
    waitable_timer_common(win32, name, manual)
}

/// `CreateWaitableTimerA/W(lpTimerName, bManualReset, lpTimerAttributes)`.
fn create_waitable_timer(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = if arg(args, 0) == 0 {
        None
    } else if wide {
        read_wide_n(&win32.memory, arg(args, 0), -1)
            .map(|units| wide_to_string(&units))
            .filter(|s| !s.is_empty())
    } else {
        read_cstring(&win32.memory, arg(args, 0), 4096).filter(|s| !s.is_empty())
    };
    waitable_timer_common(win32, name, arg(args, 1) != 0)
}

/// `SetWaitableTimer(hTimer, lpDueTime, lPeriod, pfnCompletionRoutine, lpArgToCompletionRoutine, fResume)`.
fn set_waitable_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if !win32.k32.timers.contains_key(&handle) || arg(args, 1) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let due = filetime_to_deadline(win32, arg(args, 1));
    let state = win32.k32.timers.get_mut(&handle).expect("checked above");
    state.due = Some(due);
    state.period_ms = arg(args, 2);
    state.completion = arg(args, 3);
    state.completion_param = arg(args, 4);
    1
}

/// `CancelWaitableTimer(hTimer)`.
fn cancel_waitable_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    match win32.k32.timers.get_mut(&arg(args, 0)) {
        Some(state) => {
            state.due = None;
            1
        }
        None => 0,
    }
}

/// `CreateTimerQueue()`.
fn create_timer_queue(win32: &mut Win32, _args: &[u64]) -> u64 {
    let handle = mint_named_handle(win32, "timerqueue");
    win32.k32.timer_queues.insert(handle);
    handle
}

/// `CreateTimerQueueTimer(phNewTimer, hTimerQueue, Callback, Parameter, DueTime, Period, Flags)`.
fn create_timer_queue_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let queue = arg(args, 1);
    if !win32.k32.timer_queues.contains(&queue) || arg(args, 2) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let handle = mint_named_handle(win32, "timerqueuetimer");
    let due = std::time::Instant::now() + std::time::Duration::from_millis(arg(args, 4));
    win32.k32.timer_queue_timers.insert(
        handle,
        TimerQueueTimerState {
            queue,
            callback: arg(args, 2),
            param: arg(args, 3),
            due,
            period_ms: arg(args, 5),
        },
    );
    let arch = win32.arch();
    write_ptr(&mut win32.memory, arch, arg(args, 0), handle);
    1
}

/// `ChangeTimerQueueTimer(hTimerQueue, hTimer, DueTime, Period)`.
fn change_timer_queue_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let timer = arg(args, 1);
    match win32.k32.timer_queue_timers.get_mut(&timer) {
        Some(state) => {
            state.due = std::time::Instant::now() + std::time::Duration::from_millis(arg(args, 2));
            state.period_ms = arg(args, 3);
            1
        }
        None => 0,
    }
}

/// `DeleteTimerQueueTimer(hTimerQueue, hTimer, CompletionEvent)`.
fn delete_timer_queue_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let timer = arg(args, 1);
    if win32.k32.timer_queue_timers.remove(&timer).is_none() {
        return 0;
    }
    let event = arg(args, 2);
    if event != 0 {
        if let Some(KernelObject::Event { signaled, .. }) = win32.handles.get_mut(event) {
            *signaled = true;
        }
    }
    1
}

/// `DeleteTimerQueue(hTimerQueue)`.
fn delete_timer_queue(win32: &mut Win32, args: &[u64]) -> u64 {
    let queue = arg(args, 0);
    if !win32.k32.timer_queues.remove(&queue) {
        return 0;
    }
    win32
        .k32
        .timer_queue_timers
        .retain(|_, state| state.queue != queue);
    1
}

/// `CreateThreadpoolWork(pfnwk, pv, pcg)` (cleanup group may be null).
fn create_threadpool_work(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let handle = mint_named_handle(win32, "tpwork");
    win32.k32.threadpool_work.insert(
        handle,
        ThreadpoolWorkItem {
            callback: arg(args, 0),
            param: arg(args, 1),
            group: arg(args, 2),
            submitted: false,
        },
    );
    handle
}

/// `SubmitThreadpoolWork(pwk)`.
fn submit_threadpool_work(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    match win32.k32.threadpool_work.get_mut(&handle) {
        Some(item) if !item.submitted => {
            item.submitted = true;
            win32.k32.threadpool_pending.push_back(handle);
            0
        }
        _ => 0,
    }
}

/// `CloseThreadpoolWork(pwk)`.
fn close_threadpool_work(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    win32.k32.threadpool_work.remove(&handle);
    win32.k32.threadpool_pending.retain(|h| *h != handle);
    0
}

/// `CreateThreadpoolCleanupGroup()`.
fn create_threadpool_cleanup_group(win32: &mut Win32, _args: &[u64]) -> u64 {
    mint_named_handle(win32, "tpgroup")
}

/// `CloseThreadpoolCleanupGroup(pcg, fFlag)`: with flag bit 0 set, pending
/// work in the group is cancelled (dropped); otherwise it runs to drain.
fn close_threadpool_cleanup_group(win32: &mut Win32, args: &[u64]) -> u64 {
    let group = arg(args, 0);
    win32.k32.closed_cleanup_groups.insert(group);
    if arg(args, 1) & 1 != 0 {
        let doomed: Vec<u64> = win32
            .k32
            .threadpool_work
            .iter()
            .filter(|(_, item)| item.group == group)
            .map(|(handle, _)| *handle)
            .collect();
        for handle in &doomed {
            win32.k32.threadpool_work.remove(handle);
        }
        win32
            .k32
            .threadpool_pending
            .retain(|h| !doomed.contains(h));
    }
    1
}

/// `CreateThreadpoolTimer(pfnti, pv, pcg)`.
fn create_threadpool_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let handle = mint_named_handle(win32, "tptimer");
    win32.k32.threadpool_timers.insert(
        handle,
        ThreadpoolTimerState {
            callback: arg(args, 0),
            param: arg(args, 1),
            group: arg(args, 2),
            due: None,
            period_ms: 0,
        },
    );
    handle
}

/// `SetThreadpoolTimer(pti, pftDueTime, msPeriod, msWindowLength)`.
fn set_threadpool_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let due = if arg(args, 1) == 0 {
        None
    } else {
        Some(filetime_to_deadline(win32, arg(args, 1)))
    };
    let Some(state) = win32.k32.threadpool_timers.get_mut(&handle) else {
        return 0;
    };
    state.due = due;
    state.period_ms = arg(args, 2);
    0
}

/// `CloseThreadpoolTimer(pti)`.
fn close_threadpool_timer(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.k32.threadpool_timers.remove(&arg(args, 0));
    0
}

/// `CreateThreadpoolWait(pfnwa, pv, pcg)`.
fn create_threadpool_wait(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let handle = mint_named_handle(win32, "tpwait");
    win32.k32.threadpool_waits.insert(
        handle,
        ThreadpoolWaitState {
            callback: arg(args, 0),
            param: arg(args, 1),
            group: arg(args, 2),
            handle: 0,
            prev_signaled: false,
        },
    );
    handle
}

/// `SetThreadpoolWait(pwa, h, pftTimeout)`: the timeout is not modelled
/// (waits fire on signal only).
fn set_threadpool_wait(win32: &mut Win32, args: &[u64]) -> u64 {
    let wait = arg(args, 0);
    match win32.k32.threadpool_waits.get_mut(&wait) {
        Some(state) => {
            state.handle = arg(args, 1);
            state.prev_signaled = false;
            0
        }
        None => 0,
    }
}

/// `CloseThreadpoolWait(pwa)`.
fn close_threadpool_wait(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.k32.threadpool_waits.remove(&arg(args, 0));
    0
}

/// `FreeLibraryWhenCallbackReturns(hLibModule, pfn)`: the module stays
/// loaded in the model, so this is accepted inertly.
fn free_library_when_callback_returns(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `CreateIoCompletionPort(FileHandle, ExistingCompletionPort, CompletionKey, NumberOfConcurrentThreads)`.
fn create_io_completion_port(win32: &mut Win32, args: &[u64]) -> u64 {
    let existing = arg(args, 0);
    let file = arg(args, 1);
    if existing == 0 {
        let handle = mint_named_handle(win32, "iocp");
        win32.k32.iocps.insert(handle, VecDeque::new());
        if file != 0 {
            win32.k32.iocp_assoc.insert(file, (handle, arg(args, 2)));
        }
        handle
    } else if win32.k32.iocps.contains_key(&existing) {
        if file != 0 {
            win32.k32.iocp_assoc.insert(file, (existing, arg(args, 2)));
        }
        existing
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `PostQueuedCompletionStatus(CompletionPort, dwNumberOfBytesTransferred, ulCompletionKey, lpOverlapped)`.
fn post_queued_completion_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let iocp = arg(args, 0);
    match win32.k32.iocps.get_mut(&iocp) {
        Some(queue) => {
            queue.push_back(IocpCompletion {
                key: arg(args, 2),
                overlapped: arg(args, 3),
                bytes: arg(args, 1),
                error: 0,
            });
            1
        }
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

fn write_iocp_outputs(
    win32: &mut Win32,
    bytes_ptr: u64,
    key_ptr: u64,
    overlapped_ptr: u64,
    completion: &IocpCompletion,
) {
    let arch = win32.arch();
    if bytes_ptr != 0 {
        let _ = win32.memory.write_u32(bytes_ptr, completion.bytes as u32);
    }
    if key_ptr != 0 {
        let _ = write_ptr(&mut win32.memory, arch, key_ptr, completion.key);
    }
    if overlapped_ptr != 0 {
        let _ = write_ptr(&mut win32.memory, arch, overlapped_ptr, completion.overlapped);
    }
}

/// `GetQueuedCompletionStatus` (non-blocking core; the session parks the
/// caller while the queue is empty and a timeout applies).
fn get_queued_completion_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let iocp = arg(args, 0);
    match win32.k32.iocp_try_pop(iocp) {
        Some((key, overlapped, bytes, error)) => {
            let completion = IocpCompletion {
                key,
                overlapped,
                bytes,
                error,
            };
            write_iocp_outputs(win32, arg(args, 1), arg(args, 2), arg(args, 3), &completion);
            if error != 0 {
                win32.last_error = error;
                0
            } else {
                1
            }
        }
        None => {
            win32.last_error = 258; // WAIT_TIMEOUT
            0
        }
    }
}

/// `GetQueuedCompletionStatusEx` (non-blocking core; session parks).
fn get_queued_completion_status_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let iocp = arg(args, 0);
    let entries = arg(args, 1);
    let count = arg(args, 2) as usize;
    let num_ptr = arg(args, 3);
    let x64 = win32.arch() == GuestArch::X64;
    let stride: u64 = if x64 { 32 } else { 16 };
    let ptr = if x64 { 8u64 } else { 4 };
    let arch = win32.arch();
    let mut written = 0u64;
    while (written as usize) < count {
        let Some((key, overlapped, bytes, _error)) = win32.k32.iocp_try_pop(iocp) else {
            break;
        };
        let at = entries + written * stride;
        let _ = write_ptr(&mut win32.memory, arch, at, 0);
        let _ = write_ptr(&mut win32.memory, arch, at + ptr, bytes);
        let _ = write_ptr(&mut win32.memory, arch, at + ptr * 2, key);
        let _ = write_ptr(&mut win32.memory, arch, at + ptr * 3, overlapped);
        written += 1;
    }
    if num_ptr != 0 {
        let _ = win32.memory.write_u32(num_ptr, written as u32);
    }
    if written == 0 {
        win32.last_error = 258;
        0
    } else {
        1
    }
}

/// Advance waitable timers and collect every guest callback that became
/// due (threadpool work/timers/waits, timer-queue timers, waitable-timer
/// completion routines). Executed by the session after each API call.
pub fn poll_kernel_callbacks(win32: &mut Win32) -> Vec<DueCallback> {
    let now = std::time::Instant::now();
    let mut due: Vec<DueCallback> = Vec::new();
    // Waitable timers.
    let timer_handles: Vec<u64> = win32.k32.timers.keys().copied().collect();
    for handle in timer_handles {
        let (is_due, completion, param, period) = {
            let state = &win32.k32.timers[&handle];
            (
                state.due.is_some_and(|d| d <= now),
                state.completion,
                state.completion_param,
                state.period_ms,
            )
        };
        if !is_due {
            continue;
        }
        if let Some(KernelObject::Event { signaled, .. }) = win32.handles.get_mut(handle) {
            *signaled = true;
        }
        if completion != 0 {
            due.push(DueCallback {
                function: completion,
                args: vec![0, 0, param],
            });
        }
        if let Some(state) = win32.k32.timers.get_mut(&handle) {
            state.due = if period > 0 {
                Some(now + std::time::Duration::from_millis(period))
            } else {
                None
            };
        }
    }
    // Threadpool work (FIFO).
    while let Some(handle) = win32.k32.threadpool_pending.pop_front() {
        if let Some(item) = win32.k32.threadpool_work.get(&handle) {
            due.push(DueCallback {
                function: item.callback,
                args: vec![0, item.param, handle],
            });
        }
    }
    // Threadpool timers.
    let tp_handles: Vec<u64> = win32.k32.threadpool_timers.keys().copied().collect();
    for handle in tp_handles {
        let (is_due, callback, param, period) = {
            let state = &win32.k32.threadpool_timers[&handle];
            (
                state.due.is_some_and(|d| d <= now),
                state.callback,
                state.param,
                state.period_ms,
            )
        };
        if !is_due {
            continue;
        }
        due.push(DueCallback {
            function: callback,
            args: vec![0, param, handle],
        });
        if let Some(state) = win32.k32.threadpool_timers.get_mut(&handle) {
            state.due = if period > 0 {
                Some(now + std::time::Duration::from_millis(period))
            } else {
                None
            };
        }
    }
    // Threadpool waits (rising edge of the watched handle).
    let wait_handles: Vec<u64> = win32.k32.threadpool_waits.keys().copied().collect();
    for handle in wait_handles {
        let (watched, callback, param, prev) = {
            let state = &win32.k32.threadpool_waits[&handle];
            (state.handle, state.callback, state.param, state.prev_signaled)
        };
        let signaled = watched != 0 && win32.handle_signaled(watched).unwrap_or(false);
        if signaled && !prev {
            due.push(DueCallback {
                function: callback,
                args: vec![0, param, handle, 0],
            });
        }
        if let Some(state) = win32.k32.threadpool_waits.get_mut(&handle) {
            state.prev_signaled = signaled;
        }
    }
    // Legacy timer-queue timers.
    let tq_handles: Vec<u64> = win32.k32.timer_queue_timers.keys().copied().collect();
    for handle in tq_handles {
        let (is_due, callback, param, period) = {
            let state = &win32.k32.timer_queue_timers[&handle];
            (state.due <= now, state.callback, state.param, state.period_ms)
        };
        if !is_due {
            continue;
        }
        due.push(DueCallback {
            function: callback,
            args: vec![param, 0],
        });
        if period > 0 {
            if let Some(state) = win32.k32.timer_queue_timers.get_mut(&handle) {
                state.due = now + std::time::Duration::from_millis(period);
            }
        } else {
            win32.k32.timer_queue_timers.remove(&handle);
        }
    }
    due
}

/// Fire one threadpool timer immediately (for
/// `WaitForThreadpoolTimerCallbacks`): reschedules per its period.
pub fn flush_threadpool_timer(win32: &mut Win32, handle: u64) -> Vec<DueCallback> {
    let Some(state) = win32.k32.threadpool_timers.get(&handle) else {
        return Vec::new();
    };
    let (callback, param, period) = (state.callback, state.param, state.period_ms);
    let now = std::time::Instant::now();
    if let Some(state) = win32.k32.threadpool_timers.get_mut(&handle) {
        state.due = if period > 0 {
            Some(now + std::time::Duration::from_millis(period))
        } else {
            None
        };
    }
    vec![DueCallback {
        function: callback,
        args: vec![0, param, handle],
    }]
}

/// Fire one threadpool wait now if its handle is signaled (for
/// `WaitForThreadpoolWaitCallbacks`).
pub fn flush_threadpool_wait(win32: &mut Win32, handle: u64) -> Vec<DueCallback> {
    let Some(state) = win32.k32.threadpool_waits.get(&handle).copied() else {
        return Vec::new();
    };
    if state.handle == 0 || !win32.handle_signaled(state.handle).unwrap_or(false) {
        return Vec::new();
    }
    vec![DueCallback {
        function: state.callback,
        args: vec![0, state.param, handle, 0],
    }]
}

/// One resource directory entry match result:
/// (name-or-id guest value, language id, size, data-entry address).
pub(crate) type ResourceMatch = (u64, u64, u32, u64);

fn resource_name_value(win32: &Win32, res_base: u64, field: u32) -> u64 {
    if field & 0x8000_0000 != 0 {
        res_base + u64::from(field & 0x7fff_ffff)
    } else {
        u64::from(field & 0xffff)
    }
}

fn resource_field_matches(
    win32: &Win32,
    res_base: u64,
    field: u32,
    want_id: Option<u32>,
    want_name: Option<&str>,
) -> bool {
    if field & 0x8000_0000 != 0 {
        let Some(want) = want_name else {
            return false;
        };
        let name_at = res_base + u64::from(field & 0x7fff_ffff);
        let len = win32.memory.read_u16(name_at).unwrap_or(0) as usize;
        let mut units = Vec::with_capacity(len);
        for i in 0..len {
            units.push(win32.memory.read_u16(name_at + 2 + i as u64 * 2).unwrap_or(0));
        }
        String::from_utf16_lossy(&units).eq_ignore_ascii_case(want)
    } else {
        want_id.is_some_and(|id| id == field & 0xffff)
    }
}

fn resource_dir_entries(win32: &Win32, dir_at: u64) -> Vec<(u32, u32)> {
    let named = win32.memory.read_u16(dir_at + 12).unwrap_or(0) as usize;
    let ids = win32.memory.read_u16(dir_at + 14).unwrap_or(0) as usize;
    let mut out = Vec::with_capacity(named + ids);
    for i in 0..(named + ids) {
        let at = dir_at + 16 + i as u64 * 8;
        let name_field = win32.memory.read_u32(at).unwrap_or(0);
        let offset_field = win32.memory.read_u32(at + 4).unwrap_or(0);
        out.push((name_field, offset_field));
    }
    out
}

/// Walk the PE resource directory of a loaded image (used by
/// `FindResource*` here and the session's enumeration callbacks).
#[allow(clippy::too_many_arguments)]
pub fn collect_resource_entries(
    win32: &Win32,
    base: u64,
    type_id: Option<u32>,
    type_name: Option<&str>,
    name_id: Option<u32>,
    name_name: Option<&str>,
    lang_id: Option<u32>,
) -> Vec<ResourceMatch> {
    let Some((res_rva, _)) = win32.pe_data_directory(base, 2) else {
        return Vec::new();
    };
    let res_base = base + u64::from(res_rva);
    let mut out = Vec::new();
    for (type_field, type_off) in resource_dir_entries(win32, res_base) {
        if type_off & 0x8000_0000 == 0 {
            continue;
        }
        if (type_id.is_some() || type_name.is_some())
            && !resource_field_matches(win32, res_base, type_field, type_id, type_name)
        {
            continue;
        }
        let name_dir = res_base + u64::from(type_off & 0x7fff_ffff);
        for (name_field, name_off) in resource_dir_entries(win32, name_dir) {
            if name_off & 0x8000_0000 == 0 {
                continue;
            }
            if (name_id.is_some() || name_name.is_some())
                && !resource_field_matches(win32, res_base, name_field, name_id, name_name)
            {
                continue;
            }
            let lang_dir = res_base + u64::from(name_off & 0x7fff_ffff);
            for (lang_field, lang_off) in resource_dir_entries(win32, lang_dir) {
                if lang_off & 0x8000_0000 != 0 {
                    continue;
                }
                let lang = u64::from(lang_field & 0xffff);
                if lang_id.is_some_and(|want| u64::from(want) != lang) {
                    continue;
                }
                let data_entry_at = res_base + u64::from(lang_off & 0x7fff_ffff);
                let size = win32.memory.read_u32(data_entry_at + 4).unwrap_or(0);
                out.push((
                    resource_name_value(win32, res_base, name_field),
                    lang,
                    size,
                    data_entry_at,
                ));
            }
        }
    }
    out
}

fn resource_want(
    win32: &Win32,
    ptr: u64,
    wide: bool,
) -> (Option<u32>, Option<String>) {
    if ptr == 0 {
        return (None, None);
    }
    if ptr >> 16 == 0 {
        (Some(ptr as u32 & 0xffff), None)
    } else if wide {
        (
            None,
            Some(
                read_wide_n(&win32.memory, ptr, -1)
                    .map(|units| wide_to_string(&units))
                    .unwrap_or_default(),
            ),
        )
    } else {
        (None, read_cstring(&win32.memory, ptr, 4096))
    }
}

/// `FindResourceA/W(hModule, lpName, lpType)`: returns a guest handle
/// block carrying (module base, data RVA, size) for Load/Lock/Sizeof.
fn find_resource(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let module = arg(args, 0);
    let (name_id, name_str) = resource_want(win32, arg(args, 1), wide);
    let (type_id, type_str) = resource_want(win32, arg(args, 2), wide);
    let matches = collect_resource_entries(
        win32,
        module,
        type_id,
        type_str.as_deref(),
        name_id,
        name_str.as_deref(),
        None,
    );
    let Some((_, _, size, data_entry_at)) = matches.first() else {
        win32.last_error = 1811; // ERROR_RESOURCE_NAME_NOT_FOUND
        return 0;
    };
    let data_rva = win32.memory.read_u32(*data_entry_at).unwrap_or(0);
    let handle = match win32.memory.allocate(24, Protect::ReadWrite) {
        Ok(at) => at,
        Err(_) => {
            win32.last_error = 8;
            return 0;
        }
    };
    win32.k32
        .resource_handles
        .insert(handle, (module, data_rva, *size));
    let _ = win32.memory.write_u64(handle, module);
    let _ = win32.memory.write_u32(handle + 8, data_rva);
    let _ = win32.memory.write_u32(handle + 12, *size);
    handle
}

/// `LoadResource(hResInfo)`: data pointer in the loaded image.
fn load_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    match win32.k32.resource_handles.get(&arg(args, 0)) {
        Some((base, data_rva, _)) => base + u64::from(*data_rva),
        None => {
            win32.last_error = 1811;
            0
        }
    }
}

/// `LockResource(hResData)`: same pointer (already mapped in the model).
fn lock_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    load_resource(win32, args)
}

/// `SizeofResource(hModule, hResInfo)`.
fn sizeof_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    match win32.k32.resource_handles.get(&arg(args, 1)) {
        Some((_, _, size)) => u64::from(*size),
        None => {
            win32.last_error = 1811;
            0
        }
    }
}

/// `GetWriteWatch(dwFlags, lpBaseAddress, dwNumberOfBytesToWatch, lpAddresses, lpdwCount, lpdwGranularity)`.
fn get_write_watch(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 4) != 0 {
        let _ = win32.memory.write_u32(arg(args, 4), 0);
    }
    if arg(args, 5) != 0 {
        let _ = win32.memory.write_u32(arg(args, 5), 4096);
    }
    1
}

/// `CreateEventExW(lpEventAttributes, lpName, dwFlags, dwDesiredAccess)`.
fn create_event_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let flags = arg(args, 2);
    win32.handles.insert(KernelObject::Event {
        signaled: flags & 0x2 != 0,
        manual: flags & 0x1 != 0,
    })
}

/// `CreateMutexExW(lpMutexAttributes, lpName, dwFlags, dwDesiredAccess)`.
fn create_mutex_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let initial_owner = arg(args, 2) & 0x1 != 0;
    win32.handles.insert(KernelObject::Mutex {
        owner: if initial_owner {
            win32.threads.current_id()
        } else {
            0
        },
        depth: u32::from(initial_owner),
    })
}

const VOLUME_NAMES: [&str; 2] = ["\\\\.\\C:\\", "\\\\.\\D:\\"];

fn write_volume_name(win32: &mut Win32, buffer: u64, size_chars: u64, name: &str) {
    if buffer == 0 || size_chars == 0 {
        return;
    }
    let units: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let take = units.len().min(size_chars as usize);
    let _ = write_wide(&mut win32.memory, buffer, &units[..take]);
}

fn volume_index_of(win32: &Win32, handle: u64) -> Option<usize> {
    match win32.handles.get(handle) {
        Some(KernelObject::File { name }) => name
            .strip_prefix("volume:")
            .and_then(|rest| rest.parse().ok()),
        _ => None,
    }
}

/// `FindFirstVolumeW(lpVolumeName, cchBufferLength)`.
fn find_first_volume_w(win32: &mut Win32, args: &[u64]) -> u64 {
    write_volume_name(win32, arg(args, 0), arg(args, 1), VOLUME_NAMES[0]);
    win32.handles.insert(KernelObject::File {
        name: "volume:0".into(),
    })
}

/// `FindNextVolumeW(hFindVolume, lpVolumeName, cchBufferLength)`.
fn find_next_volume_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let Some(index) = volume_index_of(win32, handle) else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    let next = index + 1;
    if next >= VOLUME_NAMES.len() {
        win32.last_error = 18; // ERROR_NO_MORE_FILES
        return 0;
    }
    if let Some(KernelObject::File { name }) = win32.handles.get_mut(handle) {
        *name = format!("volume:{next}");
    }
    write_volume_name(win32, arg(args, 1), arg(args, 2), VOLUME_NAMES[next]);
    handle
}

/// `FindVolumeClose(hFindVolume)`.
fn find_volume_close(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if volume_index_of(win32, handle).is_some() {
        let _ = win32.handles.close(handle);
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

fn read_profile_value(win32: &mut Win32, file: &str, section: &str, key: &str) -> Option<String> {
    let params = crate::files::OpenParams {
        path: file.to_owned(),
        read: true,
        write: false,
        append: false,
        delete_access: false,
        share_read: true,
        share_write: true,
        share_delete: false,
        disposition: 3, // OPEN_EXISTING
        attributes: 0,
        flags: 0,
    };
    let handle = win32.files.open(&params, &mut win32.handles).ok()?;
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match win32.files.read(handle, &mut chunk) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let _ = win32.files.close(handle, &mut win32.handles);
    let text = String::from_utf8_lossy(&data);
    let mut in_section = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
            in_section = line[1..line.len() - 1].trim().eq_ignore_ascii_case(section);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                return Some(v.trim().trim_matches('"').to_owned());
            }
        }
    }
    None
}

/// `GetPrivateProfileStringA/W(section, key, default, out, size, file)`.
fn get_private_profile_string(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let read = |index: usize| -> String {
        if arg(args, index) == 0 {
            String::new()
        } else if wide {
            read_wide_n(&win32.memory, arg(args, index), -1)
                .map(|units| wide_to_string(&units))
                .unwrap_or_default()
        } else {
            read_cstring(&win32.memory, arg(args, index), 4096).unwrap_or_default()
        }
    };
    let file = read(5);
    let section = read(0);
    let key = read(1);
    let fallback = read(2);
    let value = if file.is_empty() {
        None
    } else {
        read_profile_value(win32, &file, &section, &key)
    }
    .unwrap_or(fallback);
    let out = arg(args, 3);
    let size = arg(args, 4) as usize;
    if out == 0 || size == 0 {
        return 0;
    }
    if wide {
        let units: Vec<u16> = value.encode_utf16().collect();
        let take = units.len().min(size - 1);
        let mut with_null: Vec<u16> = units[..take].to_vec();
        with_null.push(0);
        let _ = write_wide(&mut win32.memory, out, &with_null);
        take as u64
    } else {
        let bytes = value.as_bytes();
        let take = bytes.len().min(size - 1);
        let _ = win32.memory.write(out, &bytes[..take]);
        let _ = win32.memory.write_u8(out + take as u64, 0);
        take as u64
    }
}

/// `SetFileCompletionNotificationModes(hFile, Flags)`.
fn set_file_completion_notification_modes(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if win32.files.is_open(handle) || win32.pipe_end(handle).is_some() {
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// `SetThreadInformation(hThread, ThreadInformationClass, ThreadInformation, ThreadInformationSize)`.
fn set_thread_information(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let valid = matches!(
        win32.handles.get(handle),
        Some(KernelObject::Thread { .. })
    );
    if valid {
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

/// Normalize a named-pipe path (`\\.\pipe\Name`, `\\server\pipe\Name` or a
/// bare name) to its lookup key.
fn normalize_pipe_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for prefix in ["\\\\.\\pipe\\", "\\\\server\\pipe\\", "\\pipe\\"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest.to_owned();
        }
    }
    lower.trim_start_matches('\\').to_owned()
}

/// `CreateNamedPipeA/W`: create a named-pipe server instance.
fn create_named_pipe(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = if wide {
        read_wide_n(&win32.memory, arg(args, 0), -1)
            .map(|units| wide_to_string(&units))
            .unwrap_or_default()
    } else {
        read_cstring(&win32.memory, arg(args, 0), 4096).unwrap_or_default()
    };
    let key = normalize_pipe_name(&name);
    if key.is_empty() {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let requested = arg(args, 4).max(arg(args, 5));
    let capacity = if requested == 0 {
        4096
    } else {
        usize::try_from(requested.min(MAX_PIPE_BYTES as u64))
            .unwrap_or(4096)
            .max(1)
    };
    let id = win32.k32.next_pipe;
    win32.k32.next_pipe = id.saturating_add(1);
    win32.k32.pipes.insert(
        id,
        Pipe {
            buffer: VecDeque::new(),
            capacity,
            read_open: true,
            write_open: true,
        },
    );
    win32.k32.named_pipes.entry(key).or_default().push(id);
    // Access mapping: PIPE_ACCESS_DUPLEX (3) or GENERIC_READ|GENERIC_WRITE
    // opens a duplex server end; a single GENERIC_* bit opens one way.
    let access = arg(args, 1);
    let (read, duplex) = if access == 3 || access & 0xC000_0000 == 0xC000_0000 {
        (true, true)
    } else if access & 0x8000_0000 != 0 {
        (true, false)
    } else {
        (false, false)
    };
    let handle = win32.handles.insert(KernelObject::File {
        name: format!("pipe:{id}:server"),
    });
    win32
        .k32
        .pipe_ends
        .insert(handle, PipeEnd { pipe: id, read, duplex });
    win32.last_error = 0;
    handle
}

/// Open the client end of a named pipe by guest path, if `name` names one.
/// Called from `CreateFile`: returns the new client handle.
pub(crate) fn open_named_pipe_client(
    win32: &mut Win32,
    name: &str,
    access: u32,
) -> Option<u64> {
    let key = normalize_pipe_name(name);
    let ids = win32.k32.named_pipes.get(&key)?;
    let id = ids
        .iter()
        .copied()
        .find(|id| !win32.k32.pipes_connected.contains(id))
        .or_else(|| ids.first().copied())?;
    let (read, duplex) = if access & 0xC000_0000 == 0xC000_0000 || access == 0 {
        (true, true)
    } else if access & 0x8000_0000 != 0 {
        (true, false)
    } else {
        (false, false)
    };
    let handle = win32.handles.insert(KernelObject::File {
        name: format!("pipe:{id}:client"),
    });
    win32
        .k32
        .pipe_ends
        .insert(handle, PipeEnd { pipe: id, read, duplex });
    win32.k32.pipes_connected.insert(id);
    Some(handle)
}

/// `ConnectNamedPipe`: mark the instance connected (synchronous completion;
/// overlapped connects are also completed synchronously).
fn connect_named_pipe(win32: &mut Win32, args: &[u64]) -> u64 {
    match win32.pipe_end(arg(args, 0)) {
        Some((id, _, _)) => {
            if !win32.k32.pipes_connected.insert(id) {
                win32.last_error = 535; // ERROR_PIPE_CONNECTED
                0
            } else {
                win32.last_error = 0;
                1
            }
        }
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

/// `DisconnectNamedPipe`: drop the connection and discard buffered bytes.
fn disconnect_named_pipe(win32: &mut Win32, args: &[u64]) -> u64 {
    match win32.pipe_end(arg(args, 0)) {
        Some((id, _, _)) => {
            win32.k32.pipes_connected.remove(&id);
            if let Some(pipe) = win32.k32.pipes.get_mut(&id) {
                pipe.buffer.clear();
            }
            1
        }
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

/// `WaitNamedPipeW/A`: instances exist (the timeout is not waited out —
/// the emulator never blocks the host thread).
fn wait_named_pipe(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let name = if wide {
        read_wide_n(&win32.memory, arg(args, 0), -1)
            .map(|units| wide_to_string(&units))
            .unwrap_or_default()
    } else {
        read_cstring(&win32.memory, arg(args, 0), 4096).unwrap_or_default()
    };
    let key = normalize_pipe_name(&name);
    match win32.k32.named_pipes.get(&key) {
        Some(ids) if ids.iter().any(|id| !win32.k32.pipes_connected.contains(id)) => 1,
        Some(_) => {
            win32.last_error = 231; // ERROR_PIPE_BUSY
            0
        }
        None => {
            win32.last_error = ERROR_FILE_NOT_FOUND;
            0
        }
    }
}

/// `PeekNamedPipe`: copy the buffered prefix without consuming it.
fn peek_named_pipe(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let buffer = arg(args, 1);
    let size = arg(args, 2) as usize;
    let Some((id, _, _)) = win32.pipe_end(handle) else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    let Some(pipe) = win32.k32.pipes.get(&id) else {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    let available = pipe.buffer.len();
    if buffer != 0 && size > 0 {
        let count = size.min(available).min(16 * 1024 * 1024);
        let bytes: Vec<u8> = pipe.buffer.iter().take(count).copied().collect();
        let _ = win32.memory.write(buffer, &bytes);
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), size.min(available) as u32);
    }
    if arg(args, 4) != 0 {
        let _ = win32.memory.write_u32(arg(args, 4), available as u32);
    }
    if arg(args, 5) != 0 {
        let _ = win32
            .memory
            .write_u32(arg(args, 5), available.saturating_sub(size) as u32);
    }
    1
}

/// `SetNamedPipeHandleState`: mode changes are accepted inertly.
fn set_named_pipe_handle_state(win32: &mut Win32, args: &[u64]) -> u64 {
    match win32.pipe_end(arg(args, 0)) {
        Some(_) => 1,
        None => {
            win32.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }
}

/// `GetNamedPipeHandleStateA/W`: byte mode, one instance bound.
fn get_named_pipe_handle_state(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.pipe_end(arg(args, 0)).is_none() {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    for index in [1usize, 3, 4] {
        let ptr = arg(args, index);
        if ptr != 0 {
            let _ = win32.memory.write_u32(ptr, if index == 1 { 0 } else { 1 });
        }
    }
    1
}

/// `GetNamedPipeClientProcessId` / `GetNamedPipeServerProcessId`: the
/// modelled peer is this process.
fn get_named_pipe_peer_process_id(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.pipe_end(arg(args, 0)).is_none() {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let out = arg(args, 1);
    if out != 0 {
        let _ = win32.memory.write_u32(out, win32.process_id);
    }
    1
}

fn create_pipe(win32: &mut Win32, args: &[u64]) -> u64 {
    let read_out = arg(args, 0);
    let write_out = arg(args, 1);
    let size = arg(args, 3);
    if read_out == 0 || write_out == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let capacity = if size == 0 {
        4096
    } else {
        usize::try_from(size.min(MAX_PIPE_BYTES as u64))
            .unwrap_or(4096)
            .max(1)
    };
    let id = win32.k32.next_pipe;
    win32.k32.next_pipe = id.saturating_add(1);
    let read_handle = win32.handles.insert(KernelObject::File {
        name: format!("pipe:{id}:read"),
    });
    let write_handle = win32.handles.insert(KernelObject::File {
        name: format!("pipe:{id}:write"),
    });
    win32.k32.pipes.insert(
        id,
        Pipe {
            buffer: VecDeque::new(),
            capacity,
            read_open: true,
            write_open: true,
        },
    );
    win32
        .k32
        .pipe_ends
        .insert(read_handle, PipeEnd { pipe: id, read: true, duplex: false });
    win32
        .k32
        .pipe_ends
        .insert(write_handle, PipeEnd { pipe: id, read: false, duplex: false });
    let arch = win32.arch();
    if !write_ptr(&mut win32.memory, arch, read_out, read_handle)
        || !write_ptr(&mut win32.memory, arch, write_out, write_handle)
    {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.last_error = 0;
    1
}

// ----- fibers ----------------------------------------------------------

/// Default fiber stack reserve.
const DEFAULT_FIBER_STACK: u64 = 0x0010_0000;
/// Upper bound on a fiber stack reserve.
const MAX_FIBER_STACK: u64 = 0x0100_0000;
/// `ERROR_ALREADY_FIBER`.
const ERROR_ALREADY_FIBER: u32 = 1280;

/// Allocate a fiber record, optionally with a dedicated guest stack.
fn create_fiber_common(
    win32: &mut Win32,
    reserve: u64,
    commit: u64,
    start: u64,
    parameter: u64,
    from_thread: bool,
) -> u64 {
    let handle = win32.k32.next_fiber;
    win32.k32.next_fiber = handle.saturating_add(FIBER_HANDLE_STRIDE);
    let stack_base = if from_thread {
        0
    } else {
        let reserve = if reserve == 0 {
            DEFAULT_FIBER_STACK
        } else {
            reserve.min(MAX_FIBER_STACK)
        }
        .max(0x1000);
        // Growth is not modelled, so commit the whole reserve by default;
        // an explicit commit size is honoured up to the reserve.
        let commit = if commit == 0 {
            reserve
        } else {
            commit.min(reserve).max(0x1000)
        };
        let base = match win32.memory.reserve(0, reserve) {
            Ok(base) => base,
            Err(_) => {
                win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
                return 0;
            }
        };
        if win32.memory.commit(base, commit, Protect::ReadWrite).is_err() {
            let _ = win32.memory.free(base);
            win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
            return 0;
        }
        base
    };
    win32.k32.fibers.insert(
        handle,
        Fiber {
            stack_base,
            start,
            parameter,
            from_thread,
        },
    );
    win32.last_error = 0;
    handle
}

/// `CreateFiber(dwStackSize, lpStartAddress, lpParameter)`.
fn create_fiber(win32: &mut Win32, args: &[u64]) -> u64 {
    let start = arg(args, 1);
    if start == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    create_fiber_common(win32, arg(args, 0), 0, start, arg(args, 2), false)
}

/// `CreateFiberEx(dwStackCommitSize, dwStackReserveSize, dwFlags,
/// lpStartAddress, lpParameter)`.
fn create_fiber_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let start = arg(args, 3);
    if start == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    create_fiber_common(win32, arg(args, 1), arg(args, 0), start, arg(args, 4), false)
}

/// `ConvertThreadToFiber(lpParameter)` and `ConvertThreadToFiberEx`.
fn convert_thread_to_fiber(win32: &mut Win32, args: &[u64]) -> u64 {
    let tid = win32.threads.current_id();
    if win32.k32.fiber_current.contains_key(&tid) {
        win32.last_error = ERROR_ALREADY_FIBER;
        return 0;
    }
    let handle = create_fiber_common(win32, 0, 0, 0, arg(args, 0), true);
    if handle != 0 {
        win32.k32.fiber_current.insert(tid, handle);
    }
    handle
}

/// `ConvertFiberToThread()`: only a fiber created by
/// `ConvertThreadToFiber` can be converted back.
fn convert_fiber_to_thread(win32: &mut Win32, _args: &[u64]) -> u64 {
    let tid = win32.threads.current_id();
    let Some(current) = win32.k32.fiber_current.get(&tid).copied() else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    if !win32
        .k32
        .fibers
        .get(&current)
        .is_some_and(|fiber| fiber.from_thread)
    {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.k32.fibers.remove(&current);
    win32.k32.fiber_current.remove(&tid);
    win32.last_error = 0;
    1
}

/// `IsThreadAFiber()`.
fn is_thread_a_fiber(win32: &mut Win32, _args: &[u64]) -> u64 {
    let tid = win32.threads.current_id();
    u64::from(win32.k32.fiber_current.contains_key(&tid))
}

/// `SwitchToFiber(lpFiber)`.
///
/// The Win32 layer cannot redirect guest execution to another stack (the
/// CPU core owns the register file), so the switch is recorded as an honest
/// state transition: the target becomes the thread's current fiber and the
/// call returns without corrupting the caller.  The target's start routine
/// is not executed by the host.
fn switch_to_fiber(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0);
    let tid = win32.threads.current_id();
    let Some(current) = win32.k32.fiber_current.get(&tid).copied() else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    if target == current {
        win32.last_error = 0;
        return 0;
    }
    if !win32.k32.fibers.contains_key(&target) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    win32.k32.fiber_current.insert(tid, target);
    win32.last_error = 0;
    0
}

/// `DeleteFiber(lpFiber)`: deleting the running fiber terminates its
/// thread, as on Windows; other fibers are freed (stack included).
fn delete_fiber(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0);
    let tid = win32.threads.current_id();
    let current = win32.k32.fiber_current.get(&tid).copied();
    if current == Some(target) {
        win32.k32.fiber_current.remove(&tid);
        if let Some(fiber) = win32.k32.fibers.remove(&target) {
            if fiber.stack_base != 0 {
                let _ = win32.memory.free(fiber.stack_base);
            }
        }
        win32.threads.terminate_current();
        return 0;
    }
    let Some(fiber) = win32.k32.fibers.remove(&target) else {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    };
    if fiber.stack_base != 0 {
        let _ = win32.memory.free(fiber.stack_base);
    }
    win32.k32.fiber_current.retain(|_, fiber| *fiber != target);
    win32.last_error = 0;
    0
}

// ----- file and console tail -------------------------------------------

/// `MoveFileA/W(lpExistingFileName, lpNewFileName)`: rename inside the
/// sandbox.  Unlike `MoveFileEx`, no replace/copy flags are implied.
fn move_file(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let from = match read_path_arg(win32, args, 0, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let to = match read_path_arg(win32, args, 1, wide) {
        Some(path) => path,
        None => {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
    };
    let host_from = match host_path(win32, &from) {
        Ok(path) => path,
        Err(error) => {
            win32.last_error = error;
            return 0;
        }
    };
    let host_to = match host_path(win32, &to) {
        Ok(path) => path,
        Err(error) => {
            win32.last_error = error;
            return 0;
        }
    };
    if host_to.exists() {
        win32.last_error = ERROR_ALREADY_EXISTS;
        return 0;
    }
    match std::fs::rename(&host_from, &host_to) {
        Ok(()) => {
            win32.last_error = 0;
            1
        }
        Err(error) if error.raw_os_error() == Some(18) => {
            // EXDEV: plain MoveFile does not copy across volumes.
            win32.last_error = 17; // ERROR_NOT_SAME_DEVICE
            0
        }
        Err(error) => {
            win32.last_error = io_error_code(&error);
            0
        }
    }
}

/// `MoveFileA`.
fn move_file_a(win32: &mut Win32, args: &[u64]) -> u64 {
    move_file(win32, args, false)
}

/// `MoveFileW`.
fn move_file_w(win32: &mut Win32, args: &[u64]) -> u64 {
    move_file(win32, args, true)
}

/// Read an optional guest `FILETIME` pointer as a host time.
fn filetime_arg(win32: &Win32, pointer: u64) -> Option<std::time::SystemTime> {
    if pointer == 0 {
        return None;
    }
    let filetime = win32.memory.read_u64(pointer).ok()?;
    let ms = crate::time::filetime_to_unix_ms(filetime);
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms))
}

/// `SetFileTime(hFile, lpCreationTime, lpLastAccessTime, lpLastWriteTime)`.
/// Creation time has no host representation and is accepted but not stored.
fn set_file_time(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if !win32.files.is_open(handle) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    let accessed = filetime_arg(win32, arg(args, 2));
    let modified = filetime_arg(win32, arg(args, 3));
    match win32.files.set_times(handle, accessed, modified) {
        Ok(()) => {
            win32.last_error = 0;
            1
        }
        Err(error) => {
            win32.last_error = error.win32_code();
            0
        }
    }
}

/// `SetConsoleCtrlHandler(HandlerRoutine, Add)`: records the handler list;
/// a NULL handler with `Add` ignores Ctrl+C, as documented.
fn set_console_ctrl_handler(win32: &mut Win32, args: &[u64]) -> u64 {
    let handler = arg(args, 0);
    let add = arg(args, 1) != 0;
    if handler == 0 {
        win32.k32.ignore_ctrl_c = add;
    } else if add {
        win32.k32.ctrl_handlers.insert(handler);
    } else {
        win32.k32.ctrl_handlers.remove(&handler);
    }
    win32.last_error = 0;
    1
}

/// Shared `IsBadStringPtrA/W` probe: the string is bad when the pointer is
/// null, any unit up to `upcchMax` is unreadable, or no NUL terminator is
/// found within the bound.
fn bad_string_ptr(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let pointer = arg(args, 0);
    let max = arg(args, 1) as usize;
    if pointer == 0 || max == 0 {
        return 1;
    }
    if wide {
        for index in 0..max {
            match win32.memory.read_u16(pointer + index as u64 * 2) {
                Ok(0) => return 0,
                Ok(_) => {}
                Err(_) => return 1,
            }
        }
    } else {
        for index in 0..max {
            match win32.memory.read_u8(pointer + index as u64) {
                Ok(0) => return 0,
                Ok(_) => {}
                Err(_) => return 1,
            }
        }
    }
    1
}

/// `IsBadStringPtrA(lp, upcchMax)`.
fn is_bad_string_ptr_a(win32: &mut Win32, args: &[u64]) -> u64 {
    bad_string_ptr(win32, args, false)
}

/// `IsBadStringPtrW(lp, upcchMax)`.
fn is_bad_string_ptr_w(win32: &mut Win32, args: &[u64]) -> u64 {
    bad_string_ptr(win32, args, true)
}

/// `GenerateConsoleCtrlEvent(dwCtrlEvent, dwProcessGroupId)`: queues the
/// event (CTRL_C_EVENT=0 / CTRL_BREAK_EVENT=1) for delivery to the
/// registered control handlers by the session; a NULL handler that ignores
/// Ctrl+C swallows CTRL_C_EVENT.
fn generate_console_ctrl_event(win32: &mut Win32, args: &[u64]) -> u64 {
    let event = arg(args, 0) as u32;
    if event > 1 {
        win32.last_error = 87; // ERROR_INVALID_PARAMETER
        return 0;
    }
    if event == 0 && win32.k32.ignore_ctrl_c {
        win32.last_error = 0;
        return 1;
    }
    win32.k32.pending_ctrl_events.push_back(event);
    win32.last_error = 0;
    1
}

// ----- registration -----------------------------------------------------

const KERNEL32: &str = "kernel32.dll";

/// Register the Kernel32 compatibility tail into the existing
/// `kernel32.dll` native module.
pub fn register_k32_modules(win32: &mut Win32) {
    let exports: &[(&str, NativeThunk)] = &[
        // Locale and string services.
        ("GetACP", get_acp),
        ("GetOEMCP", get_oemcp),
        ("GetCPInfo", get_cp_info),
        ("IsDBCSLeadByteEx", is_dbcs_lead_byte_ex),
        ("IsDBCSLeadByte", is_dbcs_lead_byte),
        ("IsValidCodePage", is_valid_code_page),
        ("IsValidLocale", is_valid_locale),
        ("GetUserDefaultLCID", get_user_default_lcid),
        ("GetSystemDefaultLCID", get_system_default_lcid),
        ("GetUserDefaultUILanguage", get_user_default_ui_language),
        ("GetSystemDefaultUILanguage", get_system_default_ui_language),
        ("GetLocaleInfoW", get_locale_info_w),
        ("GetLocaleInfoA", get_locale_info_a),
        ("GetStringTypeW", get_string_type_w),
        ("GetStringTypeA", get_string_type_a),
        ("LCMapStringW", lcmap_string_w),
        ("LCMapStringA", lcmap_string_a),
        ("CompareStringW", compare_string_w),
        ("CompareStringA", compare_string_a),
        ("EnumSystemLocalesW", enum_system_locales_w),
        // File information and search.
        ("GetFileAttributesExW", get_file_attributes_ex_w),
        ("GetFileAttributesExA", get_file_attributes_ex_a),
        ("FindFirstFileExW", find_first_file_ex_w),
        ("FindFirstFileExA", find_first_file_ex_a),
        ("GetTempPathW", get_temp_path_w),
        ("GetTempPathA", get_temp_path_a),
        ("MoveFileExW", move_file_ex_w),
        ("MoveFileExA", move_file_ex_a),
        ("CopyFileW", copy_file_w),
        ("CopyFileA", copy_file_a),
        ("LockFileEx", lock_file_ex),
        ("UnlockFileEx", unlock_file_ex),
        // Mapping objects.
        ("CreateFileMappingW", create_file_mapping_w),
        ("CreateFileMappingA", create_file_mapping_a),
        ("OpenFileMappingW", open_file_mapping_w),
        ("OpenFileMappingA", open_file_mapping_a),
        ("MapViewOfFile", map_view_of_file),
        ("MapViewOfFileEx", map_view_of_file_ex),
        ("UnmapViewOfFile", unmap_view_of_file),
        ("FlushViewOfFile", flush_view_of_file),
        // Console, environment and module handles.
        ("GetStdHandle", get_std_handle),
        ("SetStdHandle", set_std_handle),
        ("WriteConsoleW", write_console_w),
        ("WriteConsoleA", write_console_a),
        ("ReadConsoleW", read_console_w),
        ("ReadConsoleA", read_console_a),
        ("GetConsoleMode", get_console_mode),
        ("SetConsoleMode", set_console_mode),
        ("GetConsoleOutputCP", get_console_output_cp),
        ("GetConsoleCP", get_console_cp),
        ("ExpandEnvironmentStringsW", expand_environment_strings_w),
        ("ExpandEnvironmentStringsA", expand_environment_strings_a),
        ("GetEnvironmentStringsW", get_environment_strings_w),
        ("GetEnvironmentStringsA", get_environment_strings_a),
        ("GetEnvironmentStrings", get_environment_strings_a),
        ("FreeEnvironmentStringsW", free_environment_strings_w),
        ("FreeEnvironmentStringsA", free_environment_strings_a),
        ("LoadLibraryExW", load_library_ex_w),
        ("LoadLibraryExA", load_library_ex_a),
        ("GetModuleHandleExW", get_module_handle_ex_w),
        ("GetModuleHandleExA", get_module_handle_ex_a),
        // Time conversion.
        ("SystemTimeToFileTime", system_time_to_file_time),
        ("FileTimeToSystemTime", file_time_to_system_time),
        ("GetTimeZoneInformation", get_time_zone_information),
        // Strings, arithmetic, global memory and power.
        ("MulDiv", mul_div),
        ("lstrlenA", lstrlen_a),
        ("lstrlenW", lstrlen_w),
        ("lstrcpyA", lstrcpy_a),
        ("lstrcpyW", lstrcpy_w),
        ("lstrcatA", lstrcat_a),
        ("lstrcatW", lstrcat_w),
        ("lstrcmpA", lstrcmp_a),
        ("lstrcmpW", lstrcmp_w),
        ("lstrcmpiA", lstrcmpi_a),
        ("lstrcmpiW", lstrcmpi_w),
        ("GlobalLock", global_lock),
        ("GlobalUnlock", global_unlock),
        ("SetErrorMode", set_error_mode),
        ("GetSystemPowerStatus", get_system_power_status),
        ("SetThreadExecutionState", set_thread_execution_state),
        ("Beep", beep),
        ("AreFileApisANSI", are_file_apis_ansi),
        ("GetLogicalDrives", get_logical_drives),
        ("GetDriveTypeA", get_drive_type),
        ("GetDriveTypeW", get_drive_type),
        ("GetDiskFreeSpaceA", get_disk_free_space),
        ("GetDiskFreeSpaceW", get_disk_free_space),
        ("CancelIoEx", cancel_io_ex),
        ("CancelSynchronousIo", cancel_io_ex),
        ("LockFile", lock_file),
        ("UnlockFile", lock_file),
        ("FileTimeToLocalFileTime", file_time_to_local_file_time),
        ("LocalFileTimeToFileTime", file_time_to_local_file_time),
        ("HeapValidate", heap_validate),
        ("HeapCompact", heap_compact),
        ("HeapWalk", heap_walk),
        ("HeapQueryInformation", heap_query_or_set_information),
        ("HeapSetInformation", heap_query_or_set_information),
        ("SetLocalTime", set_local_time),
        ("EnumSystemLocalesA", enum_system_locales_a),
        ("SetThreadStackGuarantee", set_thread_stack_guarantee),
        ("CreateNamedPipeA", |w, a| create_named_pipe(w, a, false)),
        ("CreateNamedPipeW", |w, a| create_named_pipe(w, a, true)),
        ("ConnectNamedPipe", connect_named_pipe),
        ("DisconnectNamedPipe", disconnect_named_pipe),
        ("WaitNamedPipeA", |w, a| wait_named_pipe(w, a, false)),
        ("WaitNamedPipeW", |w, a| wait_named_pipe(w, a, true)),
        ("PeekNamedPipe", peek_named_pipe),
        ("SetNamedPipeHandleState", set_named_pipe_handle_state),
        ("GetNamedPipeHandleStateA", get_named_pipe_handle_state),
        ("GetNamedPipeHandleStateW", get_named_pipe_handle_state),
        ("GetNamedPipeClientProcessId", get_named_pipe_peer_process_id),
        ("GetNamedPipeServerProcessId", get_named_pipe_peer_process_id),
        ("GetErrorMode", get_error_mode),
        ("GlobalMemoryStatus", global_memory_status),
        ("GetSystemDirectoryA", |w, a| get_system_directory(w, a, false)),
        ("GetSystemDirectoryW", |w, a| get_system_directory(w, a, true)),
        ("GetWindowsDirectoryA", |w, a| get_windows_directory(w, a, false)),
        ("GetWindowsDirectoryW", |w, a| get_windows_directory(w, a, true)),
        ("GetLogicalDriveStringsA", |w, a| get_logical_drive_strings(w, a, false)),
        ("GetLogicalDriveStringsW", |w, a| get_logical_drive_strings(w, a, true)),
        ("GetVolumeInformationA", |w, a| get_volume_information(w, a, false)),
        ("GetVolumeInformationW", |w, a| get_volume_information(w, a, true)),
        ("GetDiskFreeSpaceExA", get_disk_free_space_ex),
        ("GetDiskFreeSpaceExW", get_disk_free_space_ex),
        ("GetComputerNameA", |w, a| get_computer_name(w, a, false)),
        ("GetComputerNameW", |w, a| get_computer_name(w, a, true)),
        ("GetTempFileNameA", |w, a| get_temp_file_name(w, a, false)),
        ("GetTempFileNameW", |w, a| get_temp_file_name(w, a, true)),
        ("GetLongPathNameA", |w, a| get_long_or_short_path_name(w, a, false)),
        ("GetLongPathNameW", |w, a| get_long_or_short_path_name(w, a, true)),
        ("GetShortPathNameA", |w, a| get_long_or_short_path_name(w, a, false)),
        ("GetShortPathNameW", |w, a| get_long_or_short_path_name(w, a, true)),
        ("GetFinalPathNameByHandleA", |w, a| get_final_path_name_by_handle(w, a, false)),
        ("GetFinalPathNameByHandleW", |w, a| get_final_path_name_by_handle(w, a, true)),
        ("GetHandleInformation", get_handle_information),
        ("SetHandleInformation", set_handle_information),
        ("SetHandleCount", set_handle_count),
        ("IsWow64Process", is_wow64_process),
        ("GetProductInfo", get_product_info),
        ("GetNumaHighestNodeNumber", get_numa_highest_node_number),
        ("GetCurrentProcessorNumber", get_current_processor_number),
        ("GetCurrentProcessorNumberEx", get_current_processor_number_ex),
        ("GetSystemTimePreciseAsFileTime", get_system_time_precise_as_file_time),
        ("GetSystemTimeAdjustment", get_system_time_adjustment),
        ("GetSystemTimes", get_system_times),
        ("GetThreadTimes", get_thread_times),
        ("GetProcessIoCounters", get_process_io_counters),
        ("QueryThreadCycleTime", query_thread_cycle_time),
        ("GetPriorityClass", get_priority_class),
        ("SetPriorityClass", set_priority_class),
        ("GetThreadPriorityBoost", get_thread_priority_boost),
        ("SetThreadPriorityBoost", set_thread_priority_boost),
        ("SetThreadAffinityMask", set_thread_affinity_mask),
        ("SetProcessAffinityMask", set_process_affinity_mask),
        ("GetProcessWorkingSetSize", get_process_working_set_size),
        ("SetProcessWorkingSetSize", set_process_working_set_size),
        ("GetThreadLocale", get_thread_locale),
        ("GetUserDefaultLocaleName", get_user_default_locale_name),
        ("ResolveLocaleName", resolve_locale_name),
        ("VerLanguageNameW", ver_language_name),
        ("GetUserGeoID", get_user_geo_id),
        ("GetGeoInfoW", get_geo_info),
        ("GetCurrencyFormatEx", get_currency_format_ex),
        ("GetNumberFormatEx", get_number_format_ex),
        ("GetDynamicTimeZoneInformation", get_dynamic_time_zone_information),
        ("SystemTimeToTzSpecificLocalTime", tz_time_convert),
        ("TzSpecificLocalTimeToSystemTime", tz_time_convert),
        ("SetSystemTime", set_system_time),
        ("FlushProcessWriteBuffers", flush_process_write_buffers),
        ("GetProcessMitigationPolicy", get_process_mitigation_policy),
        ("PrefetchVirtualMemory", prefetch_virtual_memory),
        ("IsBadReadPtr", is_bad_read_ptr),
        ("IsBadWritePtr", is_bad_write_ptr),
        ("IsBadCodePtr", is_bad_code_ptr),
        ("InterlockedIncrement", interlocked_increment),
        ("InterlockedDecrement", interlocked_decrement),
        ("InterlockedExchange", interlocked_exchange),
        ("InterlockedExchangeAdd", interlocked_exchange_add),
        ("InterlockedCompareExchange", interlocked_compare_exchange),
        ("AllocConsole", alloc_console),
        ("FreeConsole", free_console),
        ("AttachConsole", attach_console),
        ("GetConsoleTitleA", |w, a| get_console_title(w, a, false)),
        ("GetConsoleTitleW", |w, a| get_console_title(w, a, true)),
        ("SetConsoleTitleA", |w, a| set_console_title(w, a, false)),
        ("SetConsoleTitleW", |w, a| set_console_title(w, a, true)),
        ("GetConsoleCursorInfo", get_console_cursor_info),
        ("SetConsoleCursorInfo", set_console_cursor_info),
        ("SetConsoleCursorPosition", set_console_cursor_position),
        ("SetConsoleOutputCP", set_console_output_cp),
        ("FillConsoleOutputAttribute", fill_console_output_attribute),
        ("FillConsoleOutputCharacterA", fill_console_output_character),
        ("FillConsoleOutputCharacterW", fill_console_output_character),
        ("GetNumberOfConsoleInputEvents", get_number_of_console_input_events),
        ("PeekConsoleInputA", |w, a| peek_console_input(w, a, false)),
        ("PeekConsoleInputW", |w, a| peek_console_input(w, a, true)),
        ("ReadConsoleInputA", |w, a| read_console_input(w, a, false)),
        ("ReadConsoleInputW", |w, a| read_console_input(w, a, true)),
        ("WriteConsoleInputW", write_console_input),
        ("K32EnumProcesses", k32_enum_processes),
        ("K32EnumProcessModules", k32_enum_process_modules),
        ("K32GetModuleInformation", k32_get_module_information),
        ("K32GetModuleBaseNameW", k32_get_module_base_name_w),
        ("K32GetModuleFileNameExW", k32_get_module_file_name_ex_w),
        ("GetModuleFileNameExW", k32_get_module_file_name_ex_w),
        ("K32GetProcessMemoryInfo", get_process_memory_info),
        ("GetProcessMemoryInfo", get_process_memory_info),
        ("K32QueryWorkingSetEx", k32_query_working_set_ex),
        ("OpenThread", open_thread),
        ("ReadProcessMemory", read_process_memory),
        ("GetFileTime", get_file_time),
        ("GetFileInformationByHandleEx", get_file_information_by_handle_ex),
        ("SetFileInformationByHandle", set_file_information_by_handle),
        ("ReplaceFileA", |w, a| replace_file(w, a, false)),
        ("ReplaceFileW", |w, a| replace_file(w, a, true)),
        ("ReOpenFile", reopen_file),
        ("CreateHardLinkA", |w, a| create_hard_link(w, a, false)),
        ("CreateHardLinkW", |w, a| create_hard_link(w, a, true)),
        ("CreateSymbolicLinkA", |w, a| create_symbolic_link(w, a, false)),
        ("CreateSymbolicLinkW", |w, a| create_symbolic_link(w, a, true)),
        ("CopyFileExA", |w, a| copy_file_ex(w, a, false)),
        ("CopyFileExW", |w, a| copy_file_ex(w, a, true)),
        ("ReadDirectoryChangesW", read_directory_changes),
        ("AddVectoredExceptionHandler", add_vectored_exception_handler),
        ("RemoveVectoredExceptionHandler", remove_vectored_exception_handler),
        ("InitializeProcThreadAttributeList", initialize_proc_thread_attribute_list),
        ("UpdateProcThreadAttribute", update_proc_thread_attribute),
        ("DeleteProcThreadAttributeList", delete_proc_thread_attribute_list),
        ("CreateJobObjectA", |w, a| create_job_object(w, a, false)),
        ("CreateJobObjectW", |w, a| create_job_object(w, a, true)),
        ("AssignProcessToJobObject", assign_process_to_job_object),
        ("SetInformationJobObject", set_information_job_object),
        ("CreateWaitableTimerA", |w, a| create_waitable_timer(w, a, false)),
        ("CreateWaitableTimerW", |w, a| create_waitable_timer(w, a, true)),
        ("CreateWaitableTimerExW", create_waitable_timer_ex),
        ("SetWaitableTimer", set_waitable_timer),
        ("CancelWaitableTimer", cancel_waitable_timer),
        ("CreateTimerQueue", create_timer_queue),
        ("CreateTimerQueueTimer", create_timer_queue_timer),
        ("ChangeTimerQueueTimer", change_timer_queue_timer),
        ("DeleteTimerQueueTimer", delete_timer_queue_timer),
        ("DeleteTimerQueue", delete_timer_queue),
        ("CreateThreadpoolWork", create_threadpool_work),
        ("SubmitThreadpoolWork", submit_threadpool_work),
        ("CloseThreadpoolWork", close_threadpool_work),
        ("CreateThreadpoolCleanupGroup", create_threadpool_cleanup_group),
        ("CloseThreadpoolCleanupGroup", close_threadpool_cleanup_group),
        ("CreateThreadpoolTimer", create_threadpool_timer),
        ("SetThreadpoolTimer", set_threadpool_timer),
        ("CloseThreadpoolTimer", close_threadpool_timer),
        ("CreateThreadpoolWait", create_threadpool_wait),
        ("SetThreadpoolWait", set_threadpool_wait),
        ("CloseThreadpoolWait", close_threadpool_wait),
        ("FreeLibraryWhenCallbackReturns", free_library_when_callback_returns),
        ("CreateIoCompletionPort", create_io_completion_port),
        ("PostQueuedCompletionStatus", post_queued_completion_status),
        ("GetQueuedCompletionStatus", get_queued_completion_status),
        ("GetQueuedCompletionStatusEx", get_queued_completion_status_ex),
        ("FindResourceA", |w, a| find_resource(w, a, false)),
        ("FindResourceW", |w, a| find_resource(w, a, true)),
        ("LoadResource", load_resource),
        ("LockResource", lock_resource),
        ("SizeofResource", sizeof_resource),
        ("GetWriteWatch", get_write_watch),
        ("CreateEventExW", create_event_ex),
        ("CreateMutexExW", create_mutex_ex),
        ("FindFirstVolumeW", find_first_volume_w),
        ("FindNextVolumeW", find_next_volume_w),
        ("FindVolumeClose", find_volume_close),
        ("GetPrivateProfileStringA", |w, a| get_private_profile_string(w, a, false)),
        ("GetPrivateProfileStringW", |w, a| get_private_profile_string(w, a, true)),
        ("SetFileCompletionNotificationModes", set_file_completion_notification_modes),
        ("SetThreadInformation", set_thread_information),
        ("GetProcessAffinityMask", get_process_affinity_mask),
        ("GetProcessTimes", get_process_times),
        // Overlapped I/O and device control.
        ("CancelIo", cancel_io),
        ("GetOverlappedResult", get_overlapped_result),
        ("DeviceIoControl", device_io_control),
        // Console screen buffer and control handlers.
        ("GetConsoleScreenBufferInfo", get_console_screen_buffer_info),
        ("SetConsoleTextAttribute", set_console_text_attribute),
        ("SetConsoleCtrlHandler", set_console_ctrl_handler),
        ("GenerateConsoleCtrlEvent", generate_console_ctrl_event),
        ("IsBadStringPtrA", is_bad_string_ptr_a),
        ("IsBadStringPtrW", is_bad_string_ptr_w),
        // Toolhelp process/thread snapshots.
        ("CreateToolhelp32Snapshot", create_toolhelp32_snapshot),
        ("Process32First", process32_first),
        ("Process32Next", process32_next),
        ("Process32FirstW", process32_first_w),
        ("Process32NextW", process32_next_w),
        ("Thread32First", thread32_first),
        ("Thread32Next", thread32_next),
        // Anonymous pipes.
        ("CreatePipe", create_pipe),
        // Fibers.
        ("CreateFiber", create_fiber),
        ("CreateFiberEx", create_fiber_ex),
        ("ConvertThreadToFiber", convert_thread_to_fiber),
        ("ConvertThreadToFiberEx", convert_thread_to_fiber),
        ("ConvertFiberToThread", convert_fiber_to_thread),
        ("SwitchToFiber", switch_to_fiber),
        ("DeleteFiber", delete_fiber),
        ("IsThreadAFiber", is_thread_a_fiber),
        // File tail.
        ("MoveFileA", move_file_a),
        ("MoveFileW", move_file_w),
        ("SetFileTime", set_file_time),
    ];
    for &(name, thunk) in exports {
        let _ = win32.register_native_export(KERNEL32, name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32.memory.reserve(SCRATCH, 0x2_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x2_0000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    fn write_wide_text(win32: &mut Win32, address: u64, text: &str) {
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        write_wide(&mut win32.memory, address, &units);
    }

    fn read_wide_text(win32: &Win32, address: u64) -> String {
        let mut units = Vec::new();
        for index in 0..4096 {
            let unit = win32.memory.read_u16(address + index * 2).unwrap_or(0);
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        wide_to_string(&units)
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "nexarch-k32-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn code_page_and_locale_queries() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(win32.dispatch("kernel32.dll", "GetACP", &[]), Some(1252));
        assert_eq!(win32.dispatch("kernel32.dll", "GetOEMCP", &[]), Some(437));
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetUserDefaultLCID", &[]),
            Some(u64::from(DEFAULT_LCID))
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsValidCodePage", &[932]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsValidCodePage", &[12345]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsValidLocale", &[u64::from(DEFAULT_LCID), 1]),
            Some(1)
        );

        let info = SCRATCH;
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetCPInfo", &[932, info]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(info).unwrap(), 2);
        assert_eq!(win32.memory.read_u8(info + 6).unwrap(), 0x81);
        assert_eq!(win32.memory.read_u8(info + 7).unwrap(), 0x9F);
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetCPInfo", &[1252, info]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(info).unwrap(), 1);
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetCPInfo", &[12345, info]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsDBCSLeadByteEx", &[932, 0x81]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsDBCSLeadByteEx", &[1252, 0x81]),
            Some(0)
        );
    }

    #[test]
    fn locale_info_ansi_and_wide() {
        let mut win32 = setup(GuestArch::X64);
        let buffer = SCRATCH + 0x100;
        // LOCALE_SDECIMAL (0xE) with a zero-size query returns the required
        // count including the terminator.
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetLocaleInfoW", &[u64::from(DEFAULT_LCID), 0xE, 0, 0]),
            Some(2)
        );
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetLocaleInfoW",
                &[u64::from(DEFAULT_LCID), 0xE, buffer, 16]
            ),
            Some(2)
        );
        assert_eq!(read_wide_text(&win32, buffer), ".");
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetLocaleInfoA",
                &[u64::from(DEFAULT_LCID), 0x1004, buffer, 16]
            ),
            Some(5)
        );
        assert_eq!(win32.memory.read_cstring(buffer, 16).unwrap(), "1252");
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetLocaleInfoW", &[0x999, 0xE, buffer, 16]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn string_mapping_and_comparison() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let source = SCRATCH;
            let dest = SCRATCH + 0x200;
            write_wide_text(&mut win32, source, "Abc def");
            // LCMAP_UPPERCASE; cchSrc = -1 maps the terminator too, so the
            // returned count includes it.
            assert_eq!(
                win32.dispatch("kernel32.dll", "LCMapStringW", &[u64::from(DEFAULT_LCID), 0x200, source, u64::from(u32::MAX), dest, 32]),
                Some(8)
            );
            assert_eq!(read_wide_text(&win32, dest), "ABC DEF");
            // Case-insensitive compare: equal returns CSTR_EQUAL (2).
            let other = SCRATCH + 0x400;
            write_wide_text(&mut win32, other, "abc DEF");
            assert_eq!(
                win32.dispatch(
                    "kernel32.dll",
                    "CompareStringW",
                    &[u64::from(DEFAULT_LCID), 1, source, u64::from(u32::MAX), other, u64::from(u32::MAX)]
                ),
                Some(2)
            );
            // Case-sensitive compare: "Abc def" < "abc DEF" because uppercase
            // letters sort before lowercase ones; returns CSTR_LESS_THAN (1).
            assert_eq!(
                win32.dispatch(
                    "kernel32.dll",
                    "CompareStringW",
                    &[u64::from(DEFAULT_LCID), 0, source, u64::from(u32::MAX), other, u64::from(u32::MAX)]
                ),
                Some(1)
            );
            // Sort keys compare consistently.
            let key1 = win32
                .dispatch("kernel32.dll", "LCMapStringW", &[u64::from(DEFAULT_LCID), 0x400, source, u64::from(u32::MAX), dest, 64])
                .unwrap();
            assert!(key1 > 0);

            let out = SCRATCH + 0x600;
            write_wide_text(&mut win32, source, "1a ");
            assert_eq!(
                win32.dispatch("kernel32.dll", "GetStringTypeW", &[1, source, 3, out]),
                Some(1)
            );
            assert_eq!(win32.memory.read_u16(out).unwrap() & 0x0004, 0x0004); // digit
            assert_eq!(win32.memory.read_u16(out + 2).unwrap() & 0x0100, 0x0100); // alpha
            assert_eq!(win32.memory.read_u16(out + 4).unwrap() & 0x0008, 0x0008); // space
        }
    }

    #[test]
    fn file_search_and_attributes() {
        let root = temp_root("files");
        std::fs::write(root.join("alpha.txt"), b"hello").unwrap();
        std::fs::write(root.join("beta.bin"), b"world!").unwrap();
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root(
            "C:\\",
            root.clone(),
        ));
        let pattern = SCRATCH;
        let data = SCRATCH + 0x1000;
        write_wide_text(&mut win32, pattern, "C:\\*.txt");
        let handle = win32
            .dispatch(
                "kernel32.dll",
                "FindFirstFileExW",
                &[pattern, 0, data, 0, 0, 0],
            )
            .unwrap();
        assert_ne!(handle, u64::MAX);
        assert_eq!(win32.memory.read_u32(data).unwrap(), 0x20);
        let name_at = data + 44;
        assert_eq!(read_wide_text(&win32, name_at), "alpha.txt");
        assert_eq!(
            win32.dispatch("kernel32.dll", "FindNextFileW", &[handle, data]),
            Some(0)
        );
        assert_eq!(win32.last_error, 18); // ERROR_NO_MORE_FILES
        assert_eq!(
            win32.dispatch("kernel32.dll", "FindClose", &[handle]),
            Some(1)
        );

        let path = SCRATCH + 0x2000;
        write_wide_text(&mut win32, path, "C:\\alpha.txt");
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetFileAttributesExW", &[path, 0, data]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(data).unwrap(), 0x20);
        assert_eq!(win32.memory.read_u32(data + 32).unwrap(), 5);
        write_wide_text(&mut win32, path, "C:\\missing.txt");
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetFileAttributesExW", &[path, 0, data]),
            Some(0)
        );
    }

    #[test]
    fn temp_path_copy_and_move() {
        let root = temp_root("temp");
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root(
            "C:\\",
            root.clone(),
        ));
        win32.env.set("TMP", "C:\\scratch");
        let buffer = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetTempPathW", &[64, buffer]),
            Some(11)
        );
        assert_eq!(read_wide_text(&win32, buffer), "C:\\scratch\\");
        // Too small: returns the required size including the terminator.
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetTempPathW", &[4, buffer]),
            Some(12)
        );

        std::fs::write(root.join("source.txt"), b"data").unwrap();
        let from = SCRATCH + 0x200;
        let to = SCRATCH + 0x300;
        write_wide_text(&mut win32, from, "C:\\source.txt");
        write_wide_text(&mut win32, to, "C:\\copy.txt");
        assert_eq!(
            win32.dispatch("kernel32.dll", "CopyFileW", &[from, to, 1]),
            Some(1)
        );
        assert_eq!(std::fs::read(root.join("copy.txt")).unwrap(), b"data");
        assert_eq!(
            win32.dispatch("kernel32.dll", "CopyFileW", &[from, to, 1]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_ALREADY_EXISTS);

        write_wide_text(&mut win32, to, "C:\\moved.txt");
        assert_eq!(
            win32.dispatch("kernel32.dll", "MoveFileExW", &[from, to, 1]),
            Some(1)
        );
        assert!(!root.join("source.txt").exists());
        assert_eq!(std::fs::read(root.join("moved.txt")).unwrap(), b"data");
    }

    #[test]
    fn lock_file_ex_is_arch_aware() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let root = temp_root("locks");
            std::fs::write(root.join("lock.bin"), b"0123456789").unwrap();
            let mut win32 = setup(arch);
            win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root(
                "C:\\",
                root.clone(),
            ));
            let name = SCRATCH + 0x100;
            write_wide_text(&mut win32, name, "C:\\lock.bin");
            let handle = win32
                .dispatch("kernel32.dll", "CreateFileW", &[name, 0x8000_0000, 3, 0, 3, 0x80, 0])
                .unwrap();
            assert_ne!(handle, u64::MAX);
            let overlapped = SCRATCH + 0x400;
            let _ = win32.memory.write(overlapped, &[0u8; 32]);
            // Offset 0, length 4.
            assert_eq!(
                win32.dispatch("kernel32.dll", "LockFileEx", &[handle, 2, 0, 4, 0, overlapped]),
                Some(1)
            );
            // A second exclusive lock overlapping the first must fail.
            assert_eq!(
                win32.dispatch("kernel32.dll", "LockFileEx", &[handle, 2, 0, 4, 0, overlapped]),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_LOCK_VIOLATION);
            assert_eq!(
                win32.dispatch("kernel32.dll", "UnlockFileEx", &[handle, 0, 4, 0, overlapped]),
                Some(1)
            );
            assert_eq!(
                win32.dispatch("kernel32.dll", "LockFileEx", &[handle, 2, 0, 4, 0, overlapped]),
                Some(1)
            );
        }
    }

    #[test]
    fn mapping_views_share_backing_store() {
        let mut win32 = setup(GuestArch::X64);
        let mapping = win32
            .dispatch(
                "kernel32.dll",
                "CreateFileMappingW",
                &[invalid_handle(GuestArch::X64), 0, u64::from(PAGE_READWRITE), 0, 0x1000, 0],
            )
            .unwrap();
        assert_ne!(mapping, 0);
        assert_eq!(win32.k32.mapping_count(), 1);
        let view = win32
            .dispatch("kernel32.dll", "MapViewOfFile", &[mapping, 2, 0, 0, 0x1000])
            .unwrap();
        assert_ne!(view, 0);
        win32.memory.write(view, b"hello").unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "UnmapViewOfFile", &[view]),
            Some(1)
        );
        assert_eq!(win32.k32.view_count(), 0);
        let second = win32
            .dispatch("kernel32.dll", "MapViewOfFile", &[mapping, 4, 0, 0, 0x1000])
            .unwrap();
        let mut bytes = [0u8; 5];
        win32.memory.read(second, &mut bytes).unwrap();
        assert_eq!(&bytes, b"hello");
        assert_eq!(
            win32.dispatch("kernel32.dll", "UnmapViewOfFile", &[second]),
            Some(1)
        );
        // Invalid mapping handle.
        assert_eq!(
            win32.dispatch("kernel32.dll", "MapViewOfFile", &[0xdead, 4, 0, 0, 0]),
            Some(0)
        );
    }

    #[test]
    fn console_handles_and_environment_blocks() {
        let mut win32 = setup(GuestArch::X64);
        let stdout = win32
            .dispatch("kernel32.dll", "GetStdHandle", &[u64::from(STD_OUTPUT_HANDLE)])
            .unwrap();
        assert_eq!(stdout, CONSOLE_STDOUT);
        let text = SCRATCH;
        write_wide_text(&mut win32, text, "hello console");
        let written = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("kernel32.dll", "WriteConsoleW", &[stdout, text, 13, written, 0]),
            Some(1)
        );
        assert_eq!(win32.k32.console_output(), "hello console");
        assert_eq!(win32.memory.read_u32(written).unwrap(), 13);
        assert_eq!(
            win32.dispatch("kernel32.dll", "WriteConsoleW", &[0xdead, text, 1, written, 0]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetConsoleOutputCP", &[]),
            Some(437)
        );

        win32.env.set("FOO", "bar");
        let source = SCRATCH + 0x200;
        let dest = SCRATCH + 0x300;
        write_wide_text(&mut win32, source, "%FOO%\\baz");
        assert_eq!(
            win32.dispatch("kernel32.dll", "ExpandEnvironmentStringsW", &[source, dest, 32]),
            Some(8)
        );
        assert_eq!(read_wide_text(&win32, dest), "bar\\baz");

        let block = win32
            .dispatch("kernel32.dll", "GetEnvironmentStringsW", &[])
            .unwrap();
        assert_ne!(block, 0);
        assert_eq!(read_wide_text(&win32, block), "FOO=bar");
        assert_eq!(
            win32.dispatch("kernel32.dll", "FreeEnvironmentStringsW", &[block]),
            Some(1)
        );
    }

    #[test]
    fn system_time_file_time_roundtrip() {
        let mut win32 = setup(GuestArch::X64);
        let system = SCRATCH;
        let file = SCRATCH + 0x100;
        // 1970-01-01 00:00:00
        for (index, value) in [1970u16, 1, 4, 1, 0, 0, 0, 0].iter().enumerate() {
            win32.memory.write_u16(system + index as u64 * 2, *value).unwrap();
        }
        assert_eq!(
            win32.dispatch("kernel32.dll", "SystemTimeToFileTime", &[system, file]),
            Some(1)
        );
        assert_eq!(
            win32.memory.read_u64(file).unwrap(),
            116_444_736_000_000_000
        );
        let back = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch("kernel32.dll", "FileTimeToSystemTime", &[file, back]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u16(back).unwrap(), 1970);
        assert_eq!(win32.memory.read_u16(back + 6).unwrap(), 1);
        // Invalid month.
        win32.memory.write_u16(system + 2, 13).unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "SystemTimeToFileTime", &[system, file]),
            Some(0)
        );

        let tz = SCRATCH + 0x400;
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetTimeZoneInformation", &[tz]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u32(tz).unwrap(), 0);
    }

    #[test]
    fn load_library_ex_and_module_handle_ex() {
        let mut win32 = setup(GuestArch::X64);
        let name = SCRATCH;
        write_wide_text(&mut win32, name, "kernel32.dll");
        let base = win32
            .dispatch("kernel32.dll", "LoadLibraryExW", &[name, 0, 0])
            .unwrap();
        assert_eq!(base, win32.module_base("kernel32.dll").unwrap());
        let out = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetModuleHandleExW", &[0, name, out]),
            Some(1)
        );
        assert_eq!(read_ptr(&win32.memory, GuestArch::X64, out), base);
        write_wide_text(&mut win32, name, "not-a-module.dll");
        assert_eq!(
            win32.dispatch("kernel32.dll", "LoadLibraryExW", &[name, 0, 0]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_MOD_NOT_FOUND);
    }

    // ----- kernel32 tail ---------------------------------------------------

    #[test]
    fn mul_div_rounds_and_reports_overflow() {
        let mut win32 = setup(GuestArch::X64);
        // 7*3/2 = 10.5 -> 11 (half away from zero).
        assert_eq!(win32.dispatch("kernel32.dll", "MulDiv", &[7, 3, 2]), Some(11));
        // 10*3/4 = 7.5 -> 8.
        assert_eq!(win32.dispatch("kernel32.dll", "MulDiv", &[10, 3, 4]), Some(8));
        // -7/2 = -3.5 -> -4.
        assert_eq!(
            win32.dispatch("kernel32.dll", "MulDiv", &[7u64.wrapping_neg(), 1, 2]),
            Some(u64::from((-4i32) as u32))
        );
        // Zero denominator fails with -1.
        assert_eq!(
            win32.dispatch("kernel32.dll", "MulDiv", &[1, 1, 0]),
            Some(u64::from(u32::MAX))
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
        // 2^31 * 2 does not fit in the 32-bit result.
        assert_eq!(
            win32.dispatch("kernel32.dll", "MulDiv", &[0x8000_0000, 2, 1]),
            Some(u64::from(u32::MAX))
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn lstr_functions_copy_concatenate_and_compare() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let src = SCRATCH;
            let dst = SCRATCH + 0x200;
            write_wide_text(&mut win32, src, "hello");
            assert_eq!(win32.dispatch("kernel32.dll", "lstrlenW", &[src]), Some(5));
            assert_eq!(win32.dispatch("kernel32.dll", "lstrcpyW", &[dst, src]), Some(dst));
            assert_eq!(read_wide_text(&win32, dst), "hello");
            let tail = SCRATCH + 0x400;
            write_wide_text(&mut win32, tail, " world");
            assert_eq!(win32.dispatch("kernel32.dll", "lstrcatW", &[dst, tail]), Some(dst));
            assert_eq!(read_wide_text(&win32, dst), "hello world");
            let other = SCRATCH + 0x600;
            write_wide_text(&mut win32, other, "HELLO WORLD");
            let cmp = win32.dispatch("kernel32.dll", "lstrcmpW", &[dst, other]).unwrap();
            assert_ne!(cmp, 0);
            assert_eq!(win32.dispatch("kernel32.dll", "lstrcmpiW", &[dst, other]), Some(0));
            // ANSI forms share the code paths.
            let a_src = SCRATCH + 0x800;
            let a_dst = SCRATCH + 0x900;
            win32.memory.write(a_src, b"abc\0").unwrap();
            assert_eq!(win32.dispatch("kernel32.dll", "lstrlenA", &[a_src]), Some(3));
            assert_eq!(win32.dispatch("kernel32.dll", "lstrcpyA", &[a_dst, a_src]), Some(a_dst));
            assert_eq!(win32.memory.read_cstring(a_dst, 8).unwrap(), "abc");
            win32.memory.write(a_src, b"def\0").unwrap();
            assert_eq!(win32.dispatch("kernel32.dll", "lstrcatA", &[a_dst, a_src]), Some(a_dst));
            assert_eq!(win32.memory.read_cstring(a_dst, 8).unwrap(), "abcdef");
        }
    }

    #[test]
    fn overlapped_file_completion_posts_to_iocp() {
        let mut win32 = setup(GuestArch::X64);
        let host_root =
            std::env::temp_dir().join(format!("nexarch-ocio-{}", std::process::id()));
        std::fs::create_dir_all(&host_root).unwrap();
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", &host_root));
        let path = win32.memory.allocate(32, Protect::ReadWrite).unwrap();
        win32.memory.write(path, b"C:\\data.bin\0").unwrap();
        let file = win32
            .dispatch(
                "kernel32.dll",
                "CreateFileA",
                &[path, 0xC000_0000, 0, 0, 2, 0x80, 0],
            )
            .unwrap();
        assert_ne!(file, u64::MAX);
        let iocp = win32
            .dispatch(
                "kernel32.dll",
                "CreateIoCompletionPort",
                &[0, file, 0x777, 0],
            )
            .unwrap();
        assert_ne!(iocp, 0);
        let buf = win32.memory.allocate(16, Protect::ReadWrite).unwrap();
        win32.memory.write(buf, b"hello").unwrap();
        let overlapped = win32.memory.allocate(48, Protect::ReadWrite).unwrap();
        let written = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "WriteFile",
                &[file, buf, 5, written, overlapped]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(written).unwrap(), 5);
        let bytes_out = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let key_out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let ov_out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetQueuedCompletionStatus",
                &[iocp, bytes_out, key_out, ov_out, 0]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(bytes_out).unwrap(), 5);
        assert_eq!(win32.memory.read_u64(key_out).unwrap(), 0x777);
        assert_eq!(win32.memory.read_u64(ov_out).unwrap(), overlapped);
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[test]
    fn timer_threadpool_and_iocp_poll() {
        let mut win32 = setup(GuestArch::X64);
        // Timer queue one-shot fires exactly once.
        let queue = win32
            .dispatch("kernel32.dll", "CreateTimerQueue", &[])
            .unwrap();
        assert_ne!(queue, 0);
        let timer_out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "CreateTimerQueueTimer",
                &[timer_out, queue, 0x4141, 0x1234, 1, 0, 0]
            ),
            Some(1)
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        let due = poll_kernel_callbacks(&mut win32);
        assert!(due.iter().any(|d| d.function == 0x4141 && d.args == vec![0x1234, 0]));
        assert!(poll_kernel_callbacks(&mut win32).is_empty());
        // Threadpool work fires once after submit.
        let work = win32
            .dispatch("kernel32.dll", "CreateThreadpoolWork", &[0x4242, 0x99, 0])
            .unwrap();
        assert_ne!(work, 0);
        win32.dispatch("kernel32.dll", "SubmitThreadpoolWork", &[work]);
        let due = poll_kernel_callbacks(&mut win32);
        assert!(due.iter().any(|d| d.function == 0x4242 && d.args == vec![0, 0x99, work]));
        assert!(poll_kernel_callbacks(&mut win32).is_empty());
        // IOCP post/pop.
        let iocp = win32
            .dispatch(
                "kernel32.dll",
                "CreateIoCompletionPort",
                &[0, 0, 7, 0],
            )
            .unwrap();
        assert_ne!(iocp, 0);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "PostQueuedCompletionStatus",
                &[iocp, 5, 9, 0x777]
            ),
            Some(1)
        );
        let bytes = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let key = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let ov = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetQueuedCompletionStatus",
                &[iocp, bytes, key, ov, 0]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(bytes).unwrap(), 5);
        assert_eq!(win32.memory.read_u64(key).unwrap(), 9);
        assert_eq!(win32.memory.read_u64(ov).unwrap(), 0x777);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetQueuedCompletionStatus",
                &[iocp, bytes, key, ov, 0]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, 258);
        // Waitable timer signals after poll.
        let timer = win32
            .dispatch(
                "kernel32.dll",
                "CreateWaitableTimerW",
                &[0, 1, 0],
            )
            .unwrap();
        assert_ne!(timer, 0);
        let due_ft = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "SetWaitableTimer",
                &[timer, due_ft, 0, 0, 0, 0]
            ),
            Some(1)
        );
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "WaitForSingleObject",
                &[timer, 0]
            ),
            Some(258),
            "not signaled before poll"
        );
        let _due = poll_kernel_callbacks(&mut win32);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "WaitForSingleObject",
                &[timer, 0]
            ),
            Some(0),
            "signaled after poll"
        );
    }

    #[test]
    fn named_pipe_and_console_input_roundtrip() {
        let mut win32 = setup(GuestArch::X64);
        // --- named pipe server/client ---
        let name = win32.memory.allocate(64, Protect::ReadWrite).unwrap();
        win32
            .memory
            .write(name, b"\\\\.\\pipe\\TestPipe\0")
            .unwrap();
        let server = win32
            .dispatch(
                "kernel32.dll",
                "CreateNamedPipeA",
                &[name, 3, 0, 1, 0, 0, 0, 0],
            )
            .unwrap();
        assert_ne!(server, 0);
        assert_eq!(
            win32.dispatch("kernel32.dll", "ConnectNamedPipe", &[server, 0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "ConnectNamedPipe", &[server, 0]),
            Some(0),
            "second connect reports ERROR_PIPE_CONNECTED"
        );
        assert_eq!(win32.last_error, 535);
        let client = win32
            .dispatch(
                "kernel32.dll",
                "CreateFileA",
                &[name, 0xC000_0000, 0, 0, 3, 0, 0],
            )
            .unwrap();
        assert_ne!(client, 0);
        assert_ne!(client, server);
        let msg = win32.memory.allocate(16, Protect::ReadWrite).unwrap();
        win32.memory.write(msg, b"hello").unwrap();
        let written = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "WriteFile",
                &[client, msg, 5, written, 0]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(written).unwrap(), 5);
        let buf = win32.memory.allocate(16, Protect::ReadWrite).unwrap();
        let avail = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        let nread = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "PeekNamedPipe",
                &[server, buf, 16, nread, avail, 0]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(avail).unwrap(), 5);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "ReadFile",
                &[server, buf, 5, nread, 0]
            ),
            Some(1)
        );
        let mut got = [0u8; 5];
        win32.memory.read(buf, &mut got).unwrap();
        assert_eq!(&got, b"hello");

        // --- console input queue ---
        let rec = win32.memory.allocate(32, Protect::ReadWrite).unwrap();
        win32.memory.write_u16(rec, 0x0001).unwrap(); // KEY_EVENT
        win32.memory.write_u32(rec + 8, 1).unwrap(); // bKeyDown
        win32.memory.write_u16(rec + 12, 1).unwrap(); // wRepeatCount
        win32.memory.write_u16(rec + 14, 0x41).unwrap(); // wVirtualKeyCode 'A'
        win32.memory.write_u16(rec + 16, 0x1E).unwrap(); // wVirtualScanCode
        win32.memory.write_u16(rec + 18, 'A' as u16).unwrap(); // uChar
        let count_ptr = win32.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "WriteConsoleInputW",
                &[0, rec, 1, count_ptr]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(count_ptr).unwrap(), 1);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetNumberOfConsoleInputEvents",
                &[0, count_ptr]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(count_ptr).unwrap(), 1);
        let out = win32.memory.allocate(32, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "PeekConsoleInputW",
                &[0, out, 1, count_ptr]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(count_ptr).unwrap(), 1);
        assert_eq!(win32.memory.read_u16(out).unwrap(), 0x0001);
        assert_eq!(win32.memory.read_u16(out + 14).unwrap(), 0x41);
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "ReadConsoleInputW",
                &[0, out, 1, count_ptr]
            ),
            Some(1)
        );
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetNumberOfConsoleInputEvents",
                &[0, count_ptr]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(count_ptr).unwrap(), 0);
        // Title roundtrip.
        let title = win32.memory.allocate(32, Protect::ReadWrite).unwrap();
        for (index, unit) in "Hello".encode_utf16().chain(std::iter::once(0)).enumerate() {
            win32
                .memory
                .write_u16(title + index as u64 * 2, unit)
                .unwrap();
        }
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleTitleW", &[title]),
            Some(1)
        );
        let tbuf = win32.memory.allocate(64, Protect::ReadWrite).unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetConsoleTitleW", &[tbuf, 32]),
            Some(5)
        );
    }

    #[test]
    fn kernel32_simple_tail_exports() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(win32.dispatch("kernel32.dll", "Beep", &[440, 100]), Some(1));
        assert_eq!(
            win32.dispatch("kernel32.dll", "AreFileApisANSI", &[]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetLogicalDrives", &[]),
            Some(0b1100)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetDriveTypeW", &[0]),
            Some(3)
        );
        let spc = win32
            .memory
            .allocate(4, Protect::ReadWrite)
            .unwrap();
        let bps = win32
            .memory
            .allocate(4, Protect::ReadWrite)
            .unwrap();
        let tot = win32
            .memory
            .allocate(4, Protect::ReadWrite)
            .unwrap();
        let free = win32
            .memory
            .allocate(4, Protect::ReadWrite)
            .unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetDiskFreeSpaceW",
                &[0, spc, bps, tot, free]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(spc).unwrap(), 8);
        assert_eq!(win32.memory.read_u32(bps).unwrap(), 512);
        assert_eq!(
            win32.dispatch("kernel32.dll", "CancelIoEx", &[0, 0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "CancelSynchronousIo", &[0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "LockFile", &[0, 0, 0, 1, 0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "UnlockFile", &[0, 0, 0, 1, 0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "HeapValidate", &[0, 0, 0]),
            Some(1)
        );
        assert_eq!(win32.dispatch("kernel32.dll", "HeapCompact", &[0, 0]), Some(0));
        assert_eq!(win32.dispatch("kernel32.dll", "HeapWalk", &[0, 0]), Some(0));
        assert_eq!(
            win32.dispatch("kernel32.dll", "HeapQueryInformation", &[0, 0, 0, 0, 0]),
            Some(0)
        );
        let guarantee = win32
            .memory
            .allocate(4, Protect::ReadWrite)
            .unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetThreadStackGuarantee", &[guarantee]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(guarantee).unwrap(), 0x1_0000);
        let ft_in = win32
            .memory
            .allocate(8, Protect::ReadWrite)
            .unwrap();
        let ft_out = win32
            .memory
            .allocate(8, Protect::ReadWrite)
            .unwrap();
        win32.memory.write_u64(ft_in, 0x01da_0000_0000_0000).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "FileTimeToLocalFileTime",
                &[ft_in, ft_out]
            ),
            Some(1)
        );
        assert_eq!(
            win32.memory.read_u64(ft_out).unwrap(),
            0x01da_0000_0000_0000
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetLocalTime", &[ft_in]),
            Some(1)
        );
    }

    #[test]
    fn global_lock_counts_and_unlocks() {
        let mut win32 = setup(GuestArch::X64);
        let block = win32
            .dispatch("kernel32.dll", "GlobalAlloc", &[0x40, 0x100])
            .unwrap();
        assert_ne!(block, 0);
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalLock", &[block]), Some(block));
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalLock", &[block]), Some(block));
        // Still locked after the first unlock.
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalUnlock", &[block]), Some(1));
        // Last unlock returns zero with NO_ERROR.
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalUnlock", &[block]), Some(0));
        assert_eq!(win32.last_error, 0);
        // Unlocking an unknown block fails.
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalUnlock", &[block]), Some(0));
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalLock", &[0xdead]), Some(0));
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
        assert_eq!(win32.dispatch("kernel32.dll", "GlobalFree", &[block]), Some(0));
    }

    #[test]
    fn console_screen_buffer_and_attributes() {
        let mut win32 = setup(GuestArch::X64);
        let stdout = win32
            .dispatch("kernel32.dll", "GetStdHandle", &[u64::from(STD_OUTPUT_HANDLE)])
            .unwrap();
        let info = SCRATCH;
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetConsoleScreenBufferInfo", &[stdout, info]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u16(info).unwrap(), CONSOLE_WIDTH as u16);
        assert_eq!(win32.memory.read_u16(info + 2).unwrap(), CONSOLE_HEIGHT as u16);
        assert_eq!(win32.memory.read_u16(info + 8).unwrap(), 7);
        assert_eq!(win32.memory.read_u16(info + 14).unwrap(), (CONSOLE_WIDTH - 1) as u16);
        // Console writes advance the cursor: "hi\nthere" ends at (5, 1).
        let text = SCRATCH + 0x100;
        write_wide_text(&mut win32, text, "hi\nthere");
        assert_eq!(
            win32.dispatch("kernel32.dll", "WriteConsoleW", &[stdout, text, 8, 0, 0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetConsoleScreenBufferInfo", &[stdout, info]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u16(info + 4).unwrap(), 5);
        assert_eq!(win32.memory.read_u16(info + 6).unwrap(), 1);
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleTextAttribute", &[stdout, 0x1e]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetConsoleScreenBufferInfo", &[stdout, info]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u16(info + 8).unwrap(), 0x1e);
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetConsoleScreenBufferInfo", &[0xdead, info]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn power_execution_state_and_error_mode() {
        let mut win32 = setup(GuestArch::X64);
        let status = SCRATCH;
        assert_eq!(
            win32.dispatch("kernel32.dll", "GetSystemPowerStatus", &[status]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u8(status).unwrap(), 1); // AC line
        assert_eq!(win32.memory.read_u8(status + 1).unwrap(), 128); // no battery
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetThreadExecutionState", &[0x8000_0001]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetThreadExecutionState", &[0x8000_0002]),
            Some(0x8000_0001)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetThreadExecutionState", &[0]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
        assert_eq!(win32.dispatch("kernel32.dll", "SetErrorMode", &[3]), Some(0));
        assert_eq!(win32.dispatch("kernel32.dll", "SetErrorMode", &[0]), Some(3));
    }

    #[test]
    fn affinity_and_process_times() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let process = win32
                .dispatch("kernel32.dll", "GetCurrentProcess", &[])
                .unwrap();
            let process_mask = SCRATCH;
            let system_mask = SCRATCH + 0x10;
            assert_eq!(
                win32.dispatch(
                    "kernel32.dll",
                    "GetProcessAffinityMask",
                    &[process, process_mask, system_mask]
                ),
                Some(1)
            );
            assert_eq!(read_ptr(&win32.memory, arch, process_mask), 1);
            assert_eq!(read_ptr(&win32.memory, arch, system_mask), 1);
            assert_eq!(
                win32.dispatch(
                    "kernel32.dll",
                    "GetProcessAffinityMask",
                    &[0xdead, process_mask, system_mask]
                ),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
            let times = SCRATCH + 0x100;
            assert_eq!(
                win32.dispatch(
                    "kernel32.dll",
                    "GetProcessTimes",
                    &[process, times, times + 8, times + 16, times + 24]
                ),
                Some(1)
            );
            assert!(win32.memory.read_u64(times).unwrap() > 0); // creation
            assert_eq!(win32.memory.read_u64(times + 8).unwrap(), 0); // not exited
            assert_eq!(win32.memory.read_u64(times + 16).unwrap(), 0); // kernel
        }
    }

    #[test]
    fn toolhelp_process_and_thread_enumeration() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let _thread = win32
                .dispatch("kernel32.dll", "CreateThread", &[0, 0, 0x1234, 0, 0, 0])
                .unwrap();
            let snapshot = win32
                .dispatch("kernel32.dll", "CreateToolhelp32Snapshot", &[0x2, 0])
                .unwrap();
            assert_ne!(snapshot, invalid_handle(arch));
            let entry = SCRATCH;
            let size = process_entry_size(arch, true) as u32;
            win32.memory.write_u32(entry, size).unwrap();
            assert_eq!(
                win32.dispatch("kernel32.dll", "Process32FirstW", &[snapshot, entry]),
                Some(1)
            );
            assert_eq!(win32.memory.read_u32(entry + 8).unwrap(), win32.process_id);
            let heap_at = if arch == GuestArch::X64 { 16 } else { 12 };
            assert_eq!(
                read_ptr(&win32.memory, arch, entry + heap_at),
                win32.heap.default_handle()
            );
            assert_eq!(
                win32.dispatch("kernel32.dll", "Process32NextW", &[snapshot, entry]),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_NO_MORE_FILES);
            // The ANSI variant uses the narrower struct.
            let ansi_size = process_entry_size(arch, false) as u32;
            win32.memory.write_u32(entry, ansi_size).unwrap();
            assert_eq!(
                win32.dispatch("kernel32.dll", "Process32First", &[snapshot, entry]),
                Some(1)
            );
            // A wrong dwSize is rejected.
            win32.memory.write_u32(entry, 4).unwrap();
            assert_eq!(
                win32.dispatch("kernel32.dll", "Process32First", &[snapshot, entry]),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
            assert_eq!(
                win32.dispatch("kernel32.dll", "CloseHandle", &[snapshot]),
                Some(1)
            );
            // The snapshot handle is dead afterwards.
            win32.memory.write_u32(entry, ansi_size).unwrap();
            assert_eq!(
                win32.dispatch("kernel32.dll", "Process32First", &[snapshot, entry]),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);

            // Thread snapshot lists the main thread and the created one.
            let tsnap = win32
                .dispatch("kernel32.dll", "CreateToolhelp32Snapshot", &[0x4, 0])
                .unwrap();
            let tentry = SCRATCH + 0x400;
            win32.memory.write_u32(tentry, 28).unwrap();
            assert_eq!(
                win32.dispatch("kernel32.dll", "Thread32First", &[tsnap, tentry]),
                Some(1)
            );
            assert_eq!(win32.memory.read_u32(tentry + 8).unwrap(), 1);
            assert_eq!(win32.memory.read_u32(tentry + 12).unwrap(), win32.process_id);
            let mut count = 1;
            while win32.dispatch("kernel32.dll", "Thread32Next", &[tsnap, tentry]) == Some(1) {
                count += 1;
                assert!(count <= 16, "thread enumeration does not terminate");
            }
            assert!(count >= 2);
        }
    }

    #[test]
    fn overlapped_io_and_device_control() {
        let root = temp_root("overlapped");
        std::fs::write(root.join("data.bin"), b"0123456789").unwrap();
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root.clone()));
        let name = SCRATCH;
        write_wide_text(&mut win32, name, "C:\\data.bin");
        let handle = win32
            .dispatch("kernel32.dll", "CreateFileW", &[name, 0x8000_0000, 3, 0, 3, 0, 0])
            .unwrap();
        assert_ne!(handle, u64::MAX);
        let buffer = SCRATCH + 0x200;
        let read_ptr = SCRATCH + 0x300;
        let overlapped = SCRATCH + 0x400;
        let _ = win32.memory.write(overlapped, &[0u8; 32]);
        win32.memory.write_u32(overlapped + 16, 4).unwrap(); // Offset = 4
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "ReadFile",
                &[handle, buffer, 3, read_ptr, overlapped]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(read_ptr).unwrap(), 3);
        // Synchronous completion writes STATUS_SUCCESS + byte count.
        assert_eq!(win32.memory.read_u64(overlapped).unwrap(), 0);
        assert_eq!(win32.memory.read_u64(overlapped + 8).unwrap(), 3);
        let transferred = SCRATCH + 0x500;
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetOverlappedResult",
                &[handle, overlapped, transferred, 1]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(transferred).unwrap(), 3);
        // A pending marker can never complete in this runtime.
        win32.memory.write_u32(overlapped, 0x103).unwrap();
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetOverlappedResult",
                &[handle, overlapped, transferred, 1]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_IO_INCOMPLETE);
        // CancelIo has nothing to cancel on a synchronous handle.
        assert_eq!(win32.dispatch("kernel32.dll", "CancelIo", &[handle]), Some(1));
        assert_eq!(win32.dispatch("kernel32.dll", "CancelIo", &[0xdead]), Some(0));
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
        // Drive geometry derived from the file, and an unknown code.
        let out = SCRATCH + 0x600;
        let returned = SCRATCH + 0x700;
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "DeviceIoControl",
                &[handle, 0x0007_0000, 0, 0, out, 24, returned, 0]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(returned).unwrap(), 24);
        assert_eq!(win32.memory.read_u32(out + 8).unwrap(), 12); // FixedMedia
        assert_eq!(win32.memory.read_u32(out + 20).unwrap(), 512); // bytes/sector
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "DeviceIoControl",
                &[handle, 0x1234, 0, 0, out, 24, returned, 0]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_FUNCTION);
        assert_eq!(win32.memory.read_u32(returned).unwrap(), 0);
    }

    #[test]
    fn overlapped_layout_is_arch_aware() {
        let root = temp_root("overlapped-x86");
        std::fs::write(root.join("data.bin"), b"abcdef").unwrap();
        let mut win32 = setup(GuestArch::X86);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root.clone()));
        let name = SCRATCH;
        write_wide_text(&mut win32, name, "C:\\data.bin");
        let handle = win32
            .dispatch("kernel32.dll", "CreateFileW", &[name, 0x8000_0000, 3, 0, 3, 0, 0])
            .unwrap();
        let buffer = SCRATCH + 0x200;
        let overlapped = SCRATCH + 0x400;
        let _ = win32.memory.write(overlapped, &[0u8; 20]);
        win32.memory.write_u32(overlapped + 8, 2).unwrap(); // x86 offset
        assert_eq!(
            win32.dispatch("kernel32.dll", "ReadFile", &[handle, buffer, 2, 0, overlapped]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(overlapped).unwrap(), 0);
        assert_eq!(win32.memory.read_u32(overlapped + 4).unwrap(), 2);
        let transferred = SCRATCH + 0x500;
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "GetOverlappedResult",
                &[handle, overlapped, transferred, 0]
            ),
            Some(1)
        );
        assert_eq!(win32.memory.read_u32(transferred).unwrap(), 2);
    }

    #[test]
    fn pipes_stream_between_ends() {
        for arch in [GuestArch::X64, GuestArch::X86] {
            let mut win32 = setup(arch);
            let read_out = SCRATCH;
            let write_out = SCRATCH + 0x10;
            assert_eq!(
                win32.dispatch("kernel32.dll", "CreatePipe", &[read_out, write_out, 0, 0]),
                Some(1)
            );
            let read_handle = read_ptr(&win32.memory, arch, read_out);
            let write_handle = read_ptr(&win32.memory, arch, write_out);
            assert_ne!(read_handle, 0);
            assert_ne!(write_handle, 0);
            assert_eq!(
                win32.dispatch("kernel32.dll", "GetFileType", &[read_handle]),
                Some(u64::from(crate::error_codes::FILE_TYPE_PIPE))
            );
            let data = SCRATCH + 0x100;
            win32.memory.write(data, b"ping").unwrap();
            let written = SCRATCH + 0x200;
            assert_eq!(
                win32.dispatch("kernel32.dll", "WriteFile", &[write_handle, data, 4, written, 0]),
                Some(1)
            );
            assert_eq!(win32.memory.read_u32(written).unwrap(), 4);
            let buffer = SCRATCH + 0x300;
            let read_count = SCRATCH + 0x400;
            assert_eq!(
                win32.dispatch("kernel32.dll", "ReadFile", &[read_handle, buffer, 16, read_count, 0]),
                Some(1)
            );
            assert_eq!(win32.memory.read_u32(read_count).unwrap(), 4);
            let mut bytes = [0u8; 4];
            win32.memory.read(buffer, &mut bytes).unwrap();
            assert_eq!(&bytes, b"ping");
            // The read end cannot be written.
            assert_eq!(
                win32.dispatch("kernel32.dll", "WriteFile", &[read_handle, data, 4, written, 0]),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_ACCESS_DENIED);
            // Closing the write end turns an empty read into EOF.
            assert_eq!(
                win32.dispatch("kernel32.dll", "CloseHandle", &[write_handle]),
                Some(1)
            );
            assert_eq!(
                win32.dispatch("kernel32.dll", "ReadFile", &[read_handle, buffer, 16, read_count, 0]),
                Some(1)
            );
            assert_eq!(win32.memory.read_u32(read_count).unwrap(), 0);
            // Writing after the read end closed is a broken pipe.
            let other_read = SCRATCH + 0x500;
            let other_write = SCRATCH + 0x510;
            assert_eq!(
                win32.dispatch("kernel32.dll", "CreatePipe", &[other_read, other_write, 0, 0]),
                Some(1)
            );
            let second_read = read_ptr(&win32.memory, arch, other_read);
            let second_write = read_ptr(&win32.memory, arch, other_write);
            assert_eq!(
                win32.dispatch("kernel32.dll", "CloseHandle", &[second_read]),
                Some(1)
            );
            assert_eq!(
                win32.dispatch("kernel32.dll", "WriteFile", &[second_write, data, 4, written, 0]),
                Some(0)
            );
            assert_eq!(win32.last_error, ERROR_BROKEN_PIPE);
        }
    }

    #[test]
    fn fibers_record_state_without_corrupting_the_thread() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(win32.dispatch("kernel32.dll", "IsThreadAFiber", &[]), Some(0));
        let thread_fiber = win32
            .dispatch("kernel32.dll", "ConvertThreadToFiber", &[0x1111])
            .unwrap();
        assert_ne!(thread_fiber, 0);
        assert_eq!(win32.dispatch("kernel32.dll", "IsThreadAFiber", &[]), Some(1));
        // Converting twice fails with ERROR_ALREADY_FIBER.
        assert_eq!(
            win32.dispatch("kernel32.dll", "ConvertThreadToFiber", &[0]),
            Some(0)
        );
        assert_eq!(win32.last_error, 1280);
        let fiber = win32
            .dispatch("kernel32.dll", "CreateFiber", &[0x10000, 0xdead, 0xbeef])
            .unwrap();
        assert_ne!(fiber, 0);
        assert_eq!(win32.k32.fiber_info(fiber), Some((0xdead, 0xbeef)));
        assert_ne!(win32.k32.fiber_stack(fiber), Some(0));
        let tid = win32.threads.current_id();
        assert_eq!(win32.dispatch("kernel32.dll", "SwitchToFiber", &[fiber]), Some(0));
        assert_eq!(win32.k32.current_fiber(tid), Some(fiber));
        // Unknown fibers are rejected.
        assert_eq!(
            win32.dispatch("kernel32.dll", "SwitchToFiber", &[0xdead_beef]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
        // The created fiber cannot be converted back to a thread.
        assert_eq!(
            win32.dispatch("kernel32.dll", "ConvertFiberToThread", &[]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
        // Switch back and convert the thread fiber.
        assert_eq!(
            win32.dispatch("kernel32.dll", "SwitchToFiber", &[thread_fiber]),
            Some(0)
        );
        assert_eq!(win32.dispatch("kernel32.dll", "ConvertFiberToThread", &[]), Some(1));
        assert_eq!(win32.dispatch("kernel32.dll", "IsThreadAFiber", &[]), Some(0));
        // Deleting a non-current fiber frees it.
        assert_eq!(win32.dispatch("kernel32.dll", "DeleteFiber", &[fiber]), Some(0));
        assert_eq!(win32.k32.fiber_info(fiber), None);
        assert_eq!(win32.dispatch("kernel32.dll", "DeleteFiber", &[fiber]), Some(0));
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);

        // Deleting the running fiber terminates its thread, as on Windows.
        let mut second = setup(GuestArch::X64);
        let current = second
            .dispatch("kernel32.dll", "ConvertThreadToFiber", &[0])
            .unwrap();
        assert_eq!(second.dispatch("kernel32.dll", "DeleteFiber", &[current]), Some(0));
        assert!(second.threads.is_terminated(second.threads.current_id()));
    }

    #[test]
    fn move_file_and_set_file_time() {
        let root = temp_root("filetail");
        std::fs::write(root.join("from.txt"), b"data").unwrap();
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root.clone()));
        let from = SCRATCH;
        let to = SCRATCH + 0x100;
        write_wide_text(&mut win32, from, "C:\\from.txt");
        write_wide_text(&mut win32, to, "C:\\to.txt");
        assert_eq!(win32.dispatch("kernel32.dll", "MoveFileW", &[from, to]), Some(1));
        assert!(!root.join("from.txt").exists());
        assert_eq!(std::fs::read(root.join("to.txt")).unwrap(), b"data");
        // MoveFile does not replace an existing destination.
        std::fs::write(root.join("from.txt"), b"again").unwrap();
        assert_eq!(win32.dispatch("kernel32.dll", "MoveFileW", &[from, to]), Some(0));
        assert_eq!(win32.last_error, ERROR_ALREADY_EXISTS);
        // ANSI variant.
        let a_from = SCRATCH + 0x200;
        let a_to = SCRATCH + 0x300;
        win32.memory.write(a_from, b"C:\\to.txt\0").unwrap();
        win32.memory.write(a_to, b"C:\\renamed.txt\0").unwrap();
        assert_eq!(win32.dispatch("kernel32.dll", "MoveFileA", &[a_from, a_to]), Some(1));
        assert!(root.join("renamed.txt").exists());

        // SetFileTime reaches the host filesystem.
        let name = SCRATCH + 0x400;
        write_wide_text(&mut win32, name, "C:\\renamed.txt");
        let handle = win32
            .dispatch("kernel32.dll", "CreateFileW", &[name, 0x4000_0000, 3, 0, 3, 0, 0])
            .unwrap();
        assert_ne!(handle, u64::MAX);
        let when = SCRATCH + 0x500;
        win32
            .memory
            .write_u64(when, crate::time::unix_ms_to_filetime(1_000_000_000_000))
            .unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetFileTime", &[handle, 0, when, when]),
            Some(1)
        );
        let modified = std::fs::metadata(root.join("renamed.txt"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            modified
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_000_000_000
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetFileTime", &[0xdead, 0, when, when]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn console_ctrl_handler_records() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleCtrlHandler", &[0x1234, 1]),
            Some(1)
        );
        assert_eq!(win32.k32.console_ctrl_handler_count(), 1);
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleCtrlHandler", &[0x1234, 0]),
            Some(1)
        );
        assert_eq!(win32.k32.console_ctrl_handler_count(), 0);
        assert!(!win32.k32.ctrl_c_ignored());
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleCtrlHandler", &[0, 1]),
            Some(1)
        );
        assert!(win32.k32.ctrl_c_ignored());
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleCtrlHandler", &[0, 0]),
            Some(1)
        );
        assert!(!win32.k32.ctrl_c_ignored());
    }

    #[test]
    fn bad_string_ptr_and_console_ctrl_events() {
        let mut win32 = setup(GuestArch::X64);
        win32.memory.write(SCRATCH, b"hello\0").unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsBadStringPtrA", &[SCRATCH, 64]),
            Some(0)
        );
        // Unterminated within the bound is bad.
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsBadStringPtrA", &[SCRATCH, 3]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsBadStringPtrA", &[0, 64]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsBadStringPtrW", &[0x7fff_0000, 64]),
            Some(1)
        );
        win32
            .memory
            .write(SCRATCH + 0x100, &[0x68, 0, 0x69, 0, 0, 0])
            .unwrap();
        assert_eq!(
            win32.dispatch("kernel32.dll", "IsBadStringPtrW", &[SCRATCH + 0x100, 64]),
            Some(0)
        );
        // GenerateConsoleCtrlEvent queues for the session to deliver.
        assert_eq!(
            win32.dispatch("kernel32.dll", "SetConsoleCtrlHandler", &[0x1234, 1]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("kernel32.dll", "GenerateConsoleCtrlEvent", &[1, 0]),
            Some(1)
        );
        assert_eq!(win32.k32.take_pending_ctrl_events(), vec![1]);
        assert_eq!(
            win32.dispatch("kernel32.dll", "GenerateConsoleCtrlEvent", &[7, 0]),
            Some(0)
        );
        assert_eq!(win32.last_error, 87);
    }
}
