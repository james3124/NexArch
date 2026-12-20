//! Session orchestration: load a guest image, translate it, and present frames.
//!
//! The session wires the independent modules together without merging their
//! responsibilities. The Windows layer owns the authoritative guest
//! virtual memory; the loader maps PE images into it; and the CPU engine
//! executes over a shared view of that same memory (`CoreMemory` holds a
//! `WindowsMemoryView` handle), so loader writes, CPU reads/writes, API
//! writes and protection changes are visible through every interface
//! immediately — there is no per-load snapshot. The graphics layer
//! flushes translated draws through the CPU renderer.

use std::collections::BTreeMap;
use std::path::Path;

use gfx_core::{Config, InputEvent, Stats, Surface};
use nexarch_audio::Mixer;
use nexarch_common::{CompatEventKind, CompatEventLog, GuestArch, GuestMemory, NexError, Result};
use nexarch_cpu::{Decoder, Executor, Gpr, GuestScheduler, GuestThreadState, StepOutcome};
use nexarch_graphics::{D3DCommand, GraphicsApi, GraphicsDevice};
use nexarch_input::InputState;
use nexarch_loader::{CocosLoadPlan, Loader};
use nexarch_logging::{Level, Logger};
use nexarch_profiles::{CompatibilityDb, DEFAULT_DB};
use nexarch_windows::{
    CREATE_SUSPENDED, CreateThreadParams, CxxUnwindTable, DispatchOutcome,
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_BREAKPOINT, EXCEPTION_GUARD_PAGE_VIOLATION,
    EXCEPTION_ILLEGAL_INSTRUCTION, EXCEPTION_INT_DIVIDE_BY_ZERO, EXCEPTION_STACK_OVERFLOW,
    ExceptionFormat, ExceptionRecord, GlCapabilityReport, GuestExceptionRecord,
    GuestTlsCallbackSet, KernelObject, MemoryMap, STILL_ACTIVE, SchedulingRequest,
    StructuredDiagnostic, TLS_REASON_THREAD_ATTACH, TLS_REASON_THREAD_DETACH, UnwindRegisters,
    UnwindRegistry, UnwindStep, WaitChainEntry, WaitRequest, Win32, WindowsMemory,
    execute_unwind_steps, walk_chain,
};

use crate::memory::CoreMemory;

/// Guest stack region used by the CPU engine.  Real Windows executables
/// reserve 1-2 MiB of stack (`SizeOfStackReserve`); 16 MiB leaves room for
/// the large frames MSVC emits (e.g. 64 KiB+ `__chkstk` allocations).
const STACK_BASE: u64 = 0x7000_0000;
const STACK_SIZE: usize = 16 * 1024 * 1024;

/// Base of synthetic API thunks registered by the host. Established
/// test-scratch space starts at `0x6000_0000` just above the practical
/// thunk region; fixed host pages (e.g. [`TLS_SENTINEL`]) live in the
/// high cluster near [`SEH_HEAD`], so the growing thunk array never
/// collides with a mapped page.
const THUNK_BASE: u64 = 0x5000_0000;
/// Stride between synthetic API thunks. Page-aligned on purpose: each
/// thunk byte is added through `CoreMemory::add`, and a second thunk on
/// the same committed page would take the unaligned fallback, which
/// rejects shared-memory overlaps (`install_api_thunk` → OutOfMemory).
const THUNK_STRIDE: u64 = 0x1000;
/// `HLT` slot used as a fake return address for TLS callbacks. Placed in
/// the free gap of the high fixed-page cluster (between the end of the
/// [`SEH_HEAD`] region and [`PEB_BASE`]) — clear of both the growing
/// thunk region and the `0x6000_xxxx` test-scratch pages.
const TLS_SENTINEL: u64 = 0x7ffe_2000;
/// Base of per-guest-thread stack regions (above the 16 MiB main stack
/// plus its guard page).
const THREAD_STACK_BASE: u64 = 0x7300_0000;
const THREAD_STACK_STRIDE: u64 = 0x1_0000;
/// Root of the guest SEH registration chain (`FS:[0]` equivalent).
const SEH_HEAD: u64 = 0x7ffe_0000;
/// Guest TEB page used as the FS (x86) / GS (x64) segment base.
const TEB_BASE: u64 = 0x7fff_0000;
/// Main-thread TLS pointer array (`TEB.ThreadLocalStoragePointer`).
const TLS_ARRAY_BASE: u64 = 0x7fff_1000;
const TLS_ARRAY_BYTES: usize = 0x2000;
/// Bump-arena base for per-thread TLS blocks.
const TLS_ARENA_BASE: u64 = 0x7fff_3000;
/// Guest PEB page (`TEB.ProcessEnvironmentBlock` target).
const PEB_BASE: u64 = 0x7ffe_8000;
/// `RTL_USER_PROCESS_PARAMETERS` region referenced from the PEB.
const PARAMS_BASE: u64 = 0x7ffe_9000;
const PARAMS_BYTES: usize = 0x2000;
/// Guest-thread TEB pages (1 page TEB + 0x2000 TLS array each).
const THREAD_TEB_BASE: u64 = 0x6100_0000;
const THREAD_TEB_STRIDE: u64 = 0x3000;
/// Upper bound on entries accepted from one `RtlAddFunctionTable` call.
const MAX_DYNAMIC_UNWIND_ENTRIES: u64 = 0x1_0000;

/// A session's static configuration.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// Guest instruction set.
    pub arch: GuestArch,
    /// Graphics API the guest was built against.
    pub api: GraphicsApi,
    /// Maximum translated instructions per frame.
    pub max_steps_per_frame: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            width: 640,
            height: 360,
            arch: GuestArch::X86,
            api: GraphicsApi::D3D9,
            max_steps_per_frame: 100_000,
        }
    }
}

/// Result of one frame's translation budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunResult {
    /// Instructions stepped (does not include API thunk calls).
    pub steps: u64,
    /// API calls dispatched through the Windows layer.
    pub api_calls: u64,
    /// True when the guest executed `HLT` or `ExitProcess`.
    pub halted: bool,
}

/// One parked `InitOnceBeginInitialize`/`InitOnceExecuteOnce` caller.
#[derive(Clone, Copy, Debug)]
struct InitOnceWaiter {
    /// Windows thread id of the parked guest thread.
    thread_id: u32,
    /// Guest `fPending` output (0 for `InitOnceExecuteOnce`, which has none).
    pending_out: u64,
    /// Guest `lpContext` output.
    context_out: u64,
}

/// Completion state of one guest `INIT_ONCE` structure.
#[derive(Clone, Debug, Default)]
struct InitOnceState {
    /// Completed context; `None` while initialization is in progress or
    /// after a failed attempt that has not been retried yet.
    context: Option<u64>,
    /// A guest thread is currently running the initialization callback.
    in_progress: bool,
    /// Callers parked until this initialization finishes.
    waiters: Vec<InitOnceWaiter>,
}

/// `InitOnceBeginInitialize`/`InitOnceComplete` flag values (`winnt.h`).
const INIT_ONCE_CHECK_ONLY: u64 = 0x1;
const INIT_ONCE_ASYNC: u64 = 0x2;
const INIT_ONCE_INIT_FAILED: u64 = 0x4;

/// One `WaitOnAddress` parkee (session-layer waiter).
struct WaitOnAddressWaiter {
    wid: u32,
    addr: u64,
    expected: [u8; 8],
    size: usize,
    deadline_ms: Option<u64>,
}

/// One `RegisterWaitForSingleObject` registration (session-polled).
struct RegisteredWait {
    /// Guest cell address handed out as the wait handle.
    cell: u64,
    handle: u64,
    callback: u64,
    param: u64,
    manual_reset: bool,
    prev_signaled: bool,
    deadline_ms: Option<u64>,
    active: bool,
}

/// A complete NexArch session bound to one surface.
pub struct NexArch<S: Surface> {
    /// Windows API, object, environment and virtual-memory state.
    pub win32: Win32,
    /// Loaded PE images and DLLs.
    pub loader: Loader,
    /// Guest CPU executor.
    pub cpu: Executor<CoreMemory>,
    /// Windows graphics translation over the CPU renderer.
    pub graphics: GraphicsDevice<S>,
    /// Converting Android input into XInput/Win32-compatible state.
    pub input: InputState,
    /// Guest-thread scheduler with isolated contexts sharing `cpu.mem`.
    pub threads: GuestScheduler,
    next_thread_stack: u64,
    /// Bump-arena cursor for TLS blocks.
    tls_arena_next: u64,
    /// Module bases whose TLS callbacks + DllMain attach already ran.
    attached_modules: std::collections::BTreeSet<u64>,
    /// Bump cursor for guest-thread TEB pages.
    next_thread_teb: u64,
    /// Bounded execution trace.
    pub logger: Logger,
    /// Software audio mixer for guest PCM streams.
    pub audio: Mixer,
    /// Compatibility database used to select per-game settings.
    pub profiles: CompatibilityDb,
    /// Total instructions stepped in this session.
    pub steps: u64,
    /// Total API thunk calls dispatched in this session.
    pub api_calls: u64,
    /// True after the guest halts or calls `ExitProcess`.
    pub halted: bool,
    /// Final guest process exit code once clean shutdown began
    /// (`ExitProcess` / `TerminateProcess` on itself), propagated from the
    /// Windows layer; `None` while the process is running.
    pub process_exit_code: Option<u32>,
    /// Windows thread id → CPU-scheduler thread id, and back.  The two
    /// schedulers allocate ids independently (the Windows main thread has
    /// no CPU-scheduler entry; the CPU executor's own context is main).
    win_cpu_threads: BTreeMap<u32, u32>,
    cpu_win_threads: BTreeMap<u32, u32>,
    /// Guest waits parked by the Windows layer, keyed by windows thread
    /// id, with the virtual guest time at which they started (for
    /// timeout expiry via [`Self::advance_guest_time_ms`]).
    pending_waits: BTreeMap<u32, WaitRequest>,
    wait_started_at: BTreeMap<u32, u64>,
    /// Guest threads parked in `GetMessage` with an empty queue, waiting
    /// for a posted message (windows thread ids).
    message_waiters: std::collections::BTreeSet<u32>,
    /// Per-thread user APC queues (`QueueUserAPC`), drained by `SleepEx`.
    apc_queues: BTreeMap<u32, std::collections::VecDeque<(u64, u64)>>,
    /// Guest threads parked in `ReadConsoleInput` on an empty queue.
    console_waiters: std::collections::BTreeSet<u32>,
    /// Guest threads parked in `GetQueuedCompletionStatus` per IOCP handle.
    iocp_waiters: BTreeMap<u64, Vec<u32>>,
    /// `WaitOnAddress` waiters (polled for value changes each drain).
    wait_on_address_waiters: Vec<WaitOnAddressWaiter>,
    /// `RegisterWaitForSingleObject` registrations (polled each drain).
    registered_waits: Vec<RegisteredWait>,
    /// Render-target view bound by the last drained OMSetRenderTargets
    /// (for render-to-texture copy-back at Present).
    d3d11_current_rtv: u64,
    /// Timed sleeps parked by `Sleep`, keyed by windows thread id →
    /// virtual wake time (ms).
    pending_sleeps: BTreeMap<u32, u64>,
    /// Virtual guest clock in milliseconds, advanced only by the host
    /// (`advance_guest_time_ms`, typically once per frame with the frame
    /// delta) so guest waits/sleeps never block the render loop.
    guest_time_ms: u64,
    /// True once a PE image has been mapped and RIP points at its entry.
    loaded: bool,
    /// Guest pointer width source, kept here so call frames need no CPU API.
    arch: GuestArch,
    api_hooks: BTreeMap<u64, (String, String)>,
    cxx_tables: BTreeMap<u64, CxxUnwindTable>,
    /// Per-session aggregated compat events (MF0 of
    /// `docs/missing_functions_plan.md`; taxonomy `docs/compat_patch_plan.md`
    /// §2): unknown API/export names, unsupported opcodes, loader
    /// rejections — the demand data that prioritises the §3.3/§3.4 long
    /// tail instead of static-scan guesses.
    compat_events: CompatEventLog,
    /// Per-module MSVC/GCC/simple exception metadata registered by the loader.
    unwind_registry: UnwindRegistry,
    /// Per-guest-address `INIT_ONCE` state (pending/completed plus parked
    /// waiters), shared by `InitOnceBeginInitialize`, `InitOnceComplete` and
    /// `InitOnceExecuteOnce`.
    init_once: BTreeMap<u64, InitOnceState>,
    /// Recursion guard for guest function-table callback lookups.
    function_table_callback_depth: u32,
    /// Type index used when selecting a GCC action record during dispatch
    /// (numeric fallback; RTTI matching is used when the thrown type is known).
    pub exception_type_index: u32,
    /// `std::type_info*` of the in-flight exception (`__cxa_exception::exceptionType`),
    /// used for Itanium RTTI `catch`/`filter` matching.
    pub exception_type_info: Option<u64>,
    /// Guest address of the in-flight exception object; when `exception_type_info`
    /// is unset the type is read from the `__cxa_exception` header before it.
    pub exception_object: Option<u64>,
    /// Guest D3D11 texture object → (uploaded content version, engine texture
    /// raw handle) for the COM-facing texture arena.
    d3d11_textures: BTreeMap<u64, (u32, u64)>,
    /// `(stage, slot)` → managed constant buffer mirroring the guest binding.
    d3d11_constant_buffers: BTreeMap<(u32, u32), nexarch_graphics::BufferHandle>,
    /// `(stage, slot)` → last forwarded constant-buffer contents version.
    d3d11_constant_versions: BTreeMap<(u32, u32), u32>,
    image_base: u64,
    next_thunk: u64,
}

/// Argument bytes (including `this`) for a COM method dispatched through a
/// registered vtable thunk on x86. COM methods use `__stdcall`, so the callee
/// pops every argument; the counts mirror the interface declarations in
/// `windows/src/d3d11.rs`. `None` for an unknown method (pop nothing).
fn com_method_arg_bytes(method: &str) -> Option<u64> {
    let args: u64 = match method {
        "queryinterface" => 3,
        "addref" | "release" => 1,
        "getdevice" => 2,
        "getprivatedata" | "setprivatedata" => 4,
        "setprivatedatainterface" => 3,
        "setname" => 2,
        "getfeaturelevel" | "getcreationflags" | "getdeviceremovedreason" | "getexceptionmode" => 1,
        "getparent" => 3,
        // ID3D11Device
        "createbuffer" | "createtexture1d" | "createtexture2d" | "createtexture3d"
        | "createshaderresourceview" | "createunorderedaccessview" | "createrendertargetview"
        | "createdepthstencilview" => 4,
        "createinputlayout" => 6,
        "createvertexshader" | "creategeometryshader" | "createpixelshader" | "createhullshader"
        | "createdomainshader" | "createcomputeshader" => 6,
        "creategeometryshaderwithstreamoutput" => 10,
        "createblendstate" | "createdepthstencilstate" | "createrasterizerstate"
        | "createsamplerstate" | "createquery" | "createpredicate" | "createcounter"
        | "createdeferredcontext" => 3,
        "checkformatsupport" => 3,
        "checkmultisamplequalitylevels" => 4,
        "checkfeaturesupport" => 4,
        "getimmediatecontext" => 2,
        "setexceptionmode" => 2,
        "getexceptionmode" => 1,
        // ID3D11DeviceContext
        "vssetconstantbuffers" | "pssetshaderresources" | "pssetshader" | "pssetsamplers"
        | "vssetshader" | "drawindexed" | "pssetconstantbuffers" | "iasetindexbuffer"
        | "omsetrendertargets" | "omsetblendstate" | "gssetconstantbuffers" | "gssetshader"
        | "vssetshaderresources" | "vssetsamplers" | "gssetshaderresources" | "gssetsamplers" => 4,
        "draw" | "begin" | "end" => 3,
        "map" => 6,
        "unmap" => 3,
        "getdata" => 5,
        "omsetrendertargetsandunorderedaccessviews" => 8,
        "iasetinputlayout" | "iasetprimitivetopology" | "omsetdepthstencilstate"
        | "rssetstate" => 2,
        "iasetvertexbuffers" => 6,
        "rssetviewports" | "rssetscissorrects" => 3,
        "copyresource" => 3,
        "updatesubresource" => 7,
        "clearrendertargetview" => 3,
        "cleardepthstencilview" => 5,
        "flush" => 1,
        "drawauto" => 1,
        "drawinstanced" => 5,
        "drawindexedinstanced" => 6,
        // DXGI
        "enumadapters" | "enumadapters1" | "makewindowassociation" | "createsoftwareadapter"
        | "enumoutputs" | "checkinterfacesupport" | "present" => 3,
        "getwindowassociation" | "getdesc" | "getadapter" | "setgputhreadpriority"
        | "getgputhreadpriority" | "resizetarget" | "getcontainingoutput"
        | "getframestatistics" | "getlastpresentcount" => 2,
        "createswapchain" | "getbuffer" => 4,
        "iscurrent" => 1,
        "createsurface" => 6,
        "queryresourceresidency" => 4,
        "resizebuffers" => 6,
        _ => return None,
    };
    Some(args * 4)
}

/// Number of argument bytes an x86 stdcall callee must pop for `name`.
/// Cdecl surfaces (OpenGL, GLEW, MSVC/UCRT) clean up in the caller and pop
/// nothing here. Unknown system-DLL exports keep the historical 4-argument
/// default; unknown guest/CRT exports pop nothing.
fn x86_stdcall_arg_bytes(module: &str, name: &str) -> u64 {
    let module_key = module
        .trim()
        .trim_end_matches(['/', '\\', '.'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(module)
        .to_ascii_lowercase();
    let module_key = module_key.strip_suffix(".dll").unwrap_or(&module_key);
    let is_cdecl = matches!(module_key, "opengl32" | "glew32" | "msvcrt" | "ucrtbase")
        || module_key.starts_with("api-ms-")
        || module_key.starts_with("msvcp")
        || module_key.starts_with("vcruntime");
    let key = name
        .trim()
        .trim_start_matches('_')
        .split('@')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    // COM vtable slots are named "IInterface::Method"; the interface prefix
    // carries no calling-convention information.
    if let Some((_, method)) = key.rsplit_once("::") {
        return com_method_arg_bytes(method).unwrap_or(0);
    }
    let args: u64 = match key.as_str() {
        "gettickcount"
        | "gettickcount64"
        | "getcurrentprocessid"
        | "getcurrentthreadid"
        | "getcurrentprocess"
        | "getcurrentthread"
        | "getcommandlinea"
        | "getcommandlinew"
        | "getuserdefaultuilanguage"
        | "isdebuggerpresent"
        | "getlasterror"
        | "tlsalloc"
        | "debugbreak"
        | "timegettime"
        | "arefileapisansi"
        | "getlogicaldrives"
        | "allocconsole"
        | "freeconsole"
        | "getcurrentprocessornumber"
        | "getthreadlocale"
        | "flushprocesswritebuffers"
        | "getcaretblinktime"
        | "getclipboardviewer"
        | "getclipboardowner"
        | "getopenclipboardwindow"
        | "getinputstate"
        | "getmessagepos"
        | "getmessagetime"
        | "wsprintfw"
        | "createthreadpoolcleanupgroup"
        | "createtimerqueue"
        | "reverttoself"
        | "tracemessage"
        | "rouninitialize"
        | "rtlgetlastntstatus"
        | "icmpcreatefile"
        | "crt_debugger_hook" => 0,
        "setlasterror"
        | "sleep"
        | "exitprocess"
        | "outputdebugstringa"
        | "outputdebugstringw"
        | "closehandle"
        | "freelibrary"
        | "loadlibrarya"
        | "loadlibraryw"
        | "getmodulehandlea"
        | "getmodulehandlew"
        | "getstartupinfoa"
        | "getstartupinfow"
        | "isprocessorfeaturepresent"
        | "queryperformancecounter"
        | "queryperformancefrequency"
        | "getsystemtimeasfiletime"
        | "setevent"
        | "resetevent"
        | "pulseevent"
        | "releasemutex"
        | "entercriticalsection"
        | "leavecriticalsection"
        | "deletecriticalsection"
        | "tryentercriticalsection"
        | "initializecriticalsection"
        | "localfree"
        | "globalfree"
        | "localsize"
        | "globalsize"
        | "setunhandledexceptionfilter"
        | "unhandledexceptionfilter"
        | "findclose"
        | "interlockedpopentryslist"
        | "interlockedflushslist"
        | "querydepthslist"
        | "initializeslisthead"
        | "suspendthread"
        | "resumethread"
        | "disablethreadlibrarycalls"
        | "timebeginperiod"
        | "timeendperiod"
        | "timekillevent"
        | "flsalloc"
        | "flsfree"
        | "flsgetvalue"
        | "tlsfree"
        | "tlsgetvalue"
        | "regclosekey"
        | "regflushkey"
        | "getdrivetypea"
        | "getdrivetypew"
        | "cancelsynchronousio"
        | "setlocaltime"
        | "setthreadstackguarantee"
        | "destroycursor"
        | "addfontresourcea"
        | "addfontresourcew"
        | "removefontresourcea"
        | "removefontresourcew"
        | "attachconsole"
        | "setconsoleoutputcp"
        | "getusergeoid"
        | "disconnectnamedpipe"
        | "deleteprocthreadattributelist"
        | "removevectoredexceptionhandler"
        | "getpriorityclass"
        | "getnumahighestnode"
        | "getcurrentprocessornumberex"
        | "getsystemtimepreciseasfiletime"
        | "globalmemorystatus"
        | "getdynamictimezoneinformation"
        | "setconsoletitlea"
        | "setconsoletitlew"
        | "allowsetforegroundwindow"
        | "getcaretpos"
        | "getthreaddesktop"
        | "iszoomed"
        | "ismouseinpointerenabled"
        | "enablemouseinpointer"
        | "postquitmessage"
        | "setrectempty"
        | "unhookwindowshookex"
        | "vkkeyscanw"
        | "getkeyboardlayoutnamew"
        | "displayconfiggetdeviceinfo"
        | "exitthread"
        | "getfileattributesa"
        | "getfileattributesw"
        | "getexitcodethread"
        | "getfiletype" => 1,
        "initializecriticalsectionandspincount"
        | "flssetvalue"
        | "tlssetvalue"
        | "playsounda"
        | "playsoundw"
        | "sndplaysounda"
        | "sndplaysoundw"
        | "cancelioex"
        | "equalrect"
        | "enumsystemlocalesa"
        | "enumsystemlocalesw"
        | "getcomputernamea"
        | "getcomputernamew"
        | "getsystemdirectorya"
        | "getsystemdirectoryw"
        | "getwindowsdirectorya"
        | "getwindowsdirectoryw"
        | "getlogicaldrivestringsa"
        | "getlogicaldrivestringsw"
        | "gethandleinformation"
        | "iswow64process"
        | "getconsoletitlea"
        | "getconsoletitlew"
        | "getconsolecursorinfo"
        | "setconsolecursorinfo"
        | "setconsolecursorposition"
        | "getnumberofconsoleinputevents"
        | "connectnamedpipe"
        | "waitnamedpipea"
        | "waitnamedpipew"
        | "getnamedpipeclientprocessid"
        | "getnamedpipeserverprocessid"
        | "setthreadpriorityboost"
        | "getthreadpriorityboost"
        | "setpriorityclass"
        | "setthreadaffinitymask"
        | "setprocessaffinitymask"
        | "getprocessiocounters"
        | "querythreadcycletime"
        | "getuserdefaultlocalename"
        | "wsacancelasyncrequest"
        | "wsahtonl"
        | "freeaddrinfoexw"
        | "impersonateloggedonuser"
        | "allocatelocallyuniqueid"
        | "eventunregister"
        | "wakebyaddresssingle"
        | "wakebyaddressall"
        | "isapisetimplemented"
        | "werunregistercustommetadata"
        | "werreportclosehandle"
        | "windowsdeletestring"
        | "uuidcreate"
        | "uuidcreatesequential"
        | "rtliscriticalsectionlockedbythread"
        | "unregisterwait"
        | "certfreecertificatechain"
        | "roinitialize"
        | "filelengthi64"
        | "winhttpclosehandle"
        | "internetclosehandle"
        | "pathisnetworkpathw"
        | "destroyenvironmentblock"
        | "symsetoptions"
        | "symcleanup"
        | "icmpclosehandle"
        | "winhttpgetieproxyconfigforcurrentuser"
        | "getaddrinfoexcancell"
        | "cppxcptfilter"
        | "wgetenv"
        | "cancelwaitabletimer"
        | "deletetimerqueue"
        | "submitthreadpoolwork"
        | "closethreadpoolwork"
        | "closethreadpooltimer"
        | "closethreadpoolwait"
        | "loadresource"
        | "lockresource"
        | "sizeofresource"
        | "getsystemtimeadjustment"
        | "addvectoredexceptionhandler"
        | "assignprocesstojobobject"
        | "wsasenddisconnect"
        | "closethreadpoolcleanupgroup"
        | "freelibrarywhencallbackreturns"
        | "getthreadcontext"
        | "setthreadcontext"
        | "sleepex"
        | "unregisterwaitex"
        | "waitforthreadpooltimercallbacks"
        | "waitforthreadpoolwaitcallbacks"
        | "clsidfromstring"
        | "roactivateinstance"
        | "windowsgetstringrawbuffer"
        | "windowsduplicatestring"
        | "cointernetcreatesecuritymanager"
        | "strnlen"
        | "symsetsearchpathw"
        | "convertinterfaceindextoluid"
        | "ifindextoname"
        | "pathmatchspecw"
        | "pathcanonicalizew"
        | "shdeletekeyw"
        | "getancestor"
        | "getclasslongw"
        | "setclasslongw"
        | "getwindow"
        | "getsystemmenu"
        | "geticoninfo"
        | "loadkeyboardlayoutw"
        | "getpointerinfo"
        | "waitforinputidle"
        | "setparent"
        | "getwindowplacement"
        | "setwindowplacement"
        | "copyrect" => 2,
        "getprocaddress"
        | "waitforsingleobject"
        | "setthreadpriority"
        | "terminatethread"
        | "findfirstfilea"
        | "findfirstfilew"
        | "findnextfilea"
        | "findnextfilew"
        | "interlockedpushentryslist"
        | "setcriticalsectionspincount"
        | "getfilesize"
        | "deletefilea"
        | "deletefilew"
        | "commandlinetoargvw"
        | "regdeletevaluea"
        | "regdeletevaluew"
        | "regdeletekeya"
        | "regdeletekeyw"
        | "getusernamea"
        | "getusernamew"
        | "heapcompact"
        | "heapwalk"
        | "filetimetolocalfiletime"
        | "localfiletimetofiletime"
        | "getfileversioninfosizea"
        | "getfileversioninfosizew"
        | "rtlpctofileheader" => 2,
        "heapalloc"
        | "heapfree"
        | "heapsize"
        | "timegetdevcaps"
        | "loadlibraryexw"
        | "loadlibraryexa"
        | "getmodulehandleexw"
        | "virtualfree"
        | "setfilepointer"
        | "getmodulefilenamea"
        | "getmodulefilenamew"
        | "getenvironmentvariablea"
        | "getenvironmentvariablew"
        | "createmutexa"
        | "createmutexw"
        | "createsemaphorew"
        | "rtladdfunctiontable"
        | "regcreatekeya"
        | "regcreatekeyw"
        | "regconnectregistrya"
        | "regconnectregistryw"
        | "regloadkeya"
        | "regloadkeyw"
        | "regsavekeya"
        | "regsavekeyw"
        | "heapvalidate"
        | "checkmenuitem"
        | "getpixel"
        | "enumfontfamiliesexa"
        | "enumfontfamiliesexw"
        | "openthread"
        | "getprocessworkingsetsize"
        | "setprocessworkingsetsize"
        | "getsystemtimes"
        | "getlongpathnamea"
        | "getlongpathnamew"
        | "getshortpathnamea"
        | "getshortpathnamew"
        | "k32enumprocesses"
        | "getprocessmemoryinfo"
        | "k32queryworkingsetex"
        | "createhardlinka"
        | "createhardlinkw"
        | "createsymboliclinka"
        | "createsymboliclinkw"
        | "systemtimetotzspecificlocaltime"
        | "tzspecificlocaltimetosystemtime"
        | "getcpinfoexw"
        | "verlanguagenamew"
        | "inetntop"
        | "inetpton"
        | "wsaenumprotocolsw"
        | "wsaduplicatesocketw"
        | "createwaitabletimera"
        | "createwaitabletimerw"
        | "createthreadpoolwork"
        | "createthreadpooltimer"
        | "createthreadpoolwait"
        | "deletetimerqueuetimer"
        | "findresourcea"
        | "findresourcew"
        | "queueuserapc"
        | "quirkisenabled"
        | "werregistercustommetadata"
        | "werreportcreate"
        | "windowscreatestring"
        | "windowscomparestringordinal"
        | "rogetactivationfactory"
        | "lookupprivilegevaluea"
        | "getobjecta"
        | "getobjectw"
        | "wcsnicmp"
        | "wcscat_s"
        | "wcstoul"
        | "certaddstoretocollection"
        | "cryptprotectmemory"
        | "cryptunprotectmemory"
        | "syminitialize"
        | "symgetsearchpathw"
        | "symregisterfunctionentrycallback64"
        | "convertinterfaceluidtonamew"
        | "getuserprofiledirectoryw"
        | "createenvironmentblock"
        | "openprocesstoken"
        | "duplicatetoken"
        | "geteffectiverightsfromaclw"
        | "privilegecheck"
        | "getmenustate"
        | "inflaterect"
        | "intersectrect"
        | "unionrect"
        | "getkeynametextw"
        | "mapvirtualkeyexa"
        | "setdlgitemtexta"
        | "setdlgitemtextw"
        | "getdisplayconfigbuffersizes"
        | "initoncecomplete" => 3,
        "findwindowa"
        | "findwindoww"
        | "findwindowexa"
        | "findwindowexw"
        | "enumdisplaysettingsexw"
        | "appendmenuw"
        | "callnexthookex"
        | "heapsetinformation"
        | "getdiskfreespaceexa"
        | "getdiskfreespaceexw"
        | "getfinalpathnamebyhandlea"
        | "getfinalpathnamebyhandlew"
        | "peekconsoleinputa"
        | "peekconsoleinputw"
        | "readconsoleinputa"
        | "readconsoleinputw"
        | "writeconsoleinputw"
        | "resolvelocalename"
        | "getfiletime"
        | "getfileinformationbyhandleex"
        | "setfileinformationbyhandle"
        | "k32enumprocessmodules"
        | "k32getmoduleinformation"
        | "k32getmodulebasenamew"
        | "k32getmodulefilenameexw"
        | "getmodulefilenameexw"
        | "initializeprocthreadattributelist"
        | "setnamedpipehandlestate"
        | "createwaitabletimerexw"
        | "setthreadpooltimer"
        | "changetimerqueuetimer"
        | "createiocompletionport"
        | "postqueuedcompletionstatus"
        | "werreportadddump"
        | "werreportsetparameter"
        | "werreportsubmit"
        | "certcontrolstore"
        | "certgetenhancedkeyusage"
        | "getfileversioninfosizeexw"
        | "windowscreatestringreference"
        | "rtlcapturestackbacktrace"
        | "winhttpconnect"
        | "winhttpgetproxyforurl"
        | "internetcrackurl"
        | "dwmgetwindowattribute"
        | "dwmsetwindowattribute"
        | "symfromaddr"
        | "symgetlinefromaddr64"
        | "undecoratesymbolnamew"
        | "undecoratesymbolnamea"
        | "imagedirectoryentrytodataex"
        | "k32enumprocessmodules"
        | "k32getmoduleinformation"
        | "k32getmodulebasenamew"
        | "k32getmodulefilenameexw"
        | "getmodulefilenameexw"
        | "getmoduleinformation"
        | "wsopen_s"
        | "clean_type_info_names_internal"
        | "wcsncat_s"
        | "wcsncpy_s"
        | "readconsoleinputa"
        | "readconsoleinputw"
        | "waitonaddress"
        | "signalobjectandwait"
        | "enumresourcenamesa"
        | "enumresourcenamesw"
        | "openthreadtoken"
        | "eventregister"
        | "eventsetinformation"
        | "virtualalloc"
        | "heaprealloc"
        | "virtualprotect"
        | "createeventa"
        | "createeventw"
        | "waitformultipleobjects"
        | "setwindowshookexa"
        | "setwindowshookexw"
        | "regdeletekeyexa"
        | "regdeletekeyexw"
        | "initoncebegininitialize"
        | "initonceexecuteonce" => 4,
        "readfile" | "writefile" | "timesetevent" | "regopenkeyexa" | "regopenkeyexw"
        | "regsetvaluea" | "regsetvaluew" => 5,
        "lockfile" | "unlockfile" | "getdiskfreespacea" | "getdiskfreespacew"
        | "heapqueryinformation" | "readprocessmemory" | "gettempfilenamea"
        | "gettempfilenamew" | "getproductinfo" | "getlocaleinfoex" | "getgeoinfow"
        | "getthreadtimes" | "fillconsoleoutputattribute" | "fillconsoleoutputcharactera"
        | "fillconsoleoutputcharacterw" | "reopenfile" | "adjustwindowrectexfordpi"
        | "senddlgitemmessagea" | "senddlgitemmessagew" | "wsaaddresstostringa"
        | "wsaaddresstostringw" | "wsastringtoaddressa" | "wsastringtoaddressw"
        | "wsagetoverlappedresult" | "wsaasyncgethostbyname" | "getqueuedcompletionstatus"
        | "gettokeninformation"
        | "eventwritetransfer" | "regnotifychangekeyvalue"
        | "registerwaitforsingleobject" | "enumresourcelanguagesa"
        | "enumresourcelanguagesw" | "winhttpopen" | "winhttpsettimeouts"
        | "internetopen" | "httpsendrequest" | "httpqueryinfo"
        | "getadaptersaddresses" | "idntoascii" | "waitformultipleobjectsex" => 5,
        "multibytetowidechar"
        | "createthread"
        | "regqueryvalueexa"
        | "regqueryvalueexw"
        | "regqueryvaluea"
        | "regqueryvaluew"
        | "peeknamedpipe"
        | "comparestringex"
        | "getdateformatex"
        | "gettimeformatex"
        | "replacefilea"
        | "replacefilew"
        | "copyfileexa"
        | "copyfileexw"
        | "movewindow"
        | "querydisplayconfig"
        | "loadimagea"
        | "loadimagew"
        | "wsasocketa"
        | "wsasocketw"
        | "setwaitabletimer"
        | "getqueuedcompletionstatusex"
        | "regsetvalueexa"
        | "regsetvalueexw"
        | "rtlinstallfunctiontablecallback" => 6,
        "lookupaccountsidw" | "getnamedsecurityinfow" | "setnamedsecurityinfow"
        | "createtimerqueuetimer" | "getnameinfow" | "sendmessagetimeouta"
        | "sendmessagetimeoutw"
        | "updateprocthreadattribute"
        | "getcurrencyformatex" | "readdirectorychangesw"
        | "createfilea" | "createfilew" => 7,
        "widechartomultibyte"
        | "regenumvaluea"
        | "regenumvaluew"
        | "regenumkeyexa"
        | "createnamedpipea"
        | "createnamedpipew"
        | "getnamedpipehandlestatea"
        | "getnamedpipehandlestatew"
        | "getvolumeinformationa"
        | "getvolumeinformationw"
        | "getnumberformatex"
        | "winhttpopenrequest"
        | "internetconnect"
        | "httpopenrequest"
        | "icmpsendecho"
        | "symloadmoduleex"
        | "regenumkeyexw" => 8,
        "regcreatekeyexa" | "regcreatekeyexw" | "createcursor" | "lcmapstringex"
        | "wsasendto" | "wsarecvfrom" | "bcryptderivekeypbkdf2" => 9,
        "createprocessa" | "createprocessw" => 10,
        "regqueryinfokeya" | "regqueryinfokeyw" | "createprocessasuserw"
        | "createprocesswithlogonw" => 11,
        // Newly exported sync / Winsock surface (stdcall argument counts).
        "initializeconditionvariable"
        | "wakeconditionvariable"
        | "wakeallconditionvariable"
        | "entercriticalsection"
        | "leavecriticalsection"
        | "deletecriticalsection"
        | "tryentercriticalsection"
        | "acquiresrwlockexclusive"
        | "acquiresrwlockshared"
        | "releasesrwlockexclusive"
        | "releasesrwlockshared"
        | "tryacquiresrwlockexclusive"
        | "tryacquiresrwlockshared"
        | "initializesrwlock"
        | "rtldeletefunctiontable"
        | "encodepointer"
        | "decodepointer"
        | "wsasetlasterror"
        | "wsacloseevent"
        | "wsasetevent"
        | "wsaresetevent"
        | "closesocket"
        | "htons"
        | "htonl"
        | "ntohs"
        | "ntohl" => 1,
        "wsastartup" | "wsafdisset" => 2,
        "dispatchmessagea" | "dispatchmessagew" | "enumthreadwindows" => 1,
        "enumwindows" => 2,
        "dialogboxparama" | "dialogboxparamw" => 5,
        "enddialog" => 2,
        "sendmessagea" | "sendmessagew" => 4,
        "connect" | "bind" | "accept" | "getpeername" | "getsockname" => 3,
        "send" | "recv" => 4,
        "shutdown" | "listen" => 2,
        "setsockopt" | "getsockopt" => 5,
        "wsasend" | "wsarecv" | "sendto" | "recvfrom" => 6,
        "coinitialize" | "cocreateguid" | "cotaskmemalloc" | "cotaskmemfree" | "sysallocstring"
        | "sysfreestring" | "sysstringlen" | "variantinit" | "variantclear" => 1,
        "coinitializeex" | "cotaskmemrealloc" | "sysallocstringlen" | "iidfromstring" => 2,
        "stringfromguid2" => 3,
        "getaddrinfo" => 4,
        "freeaddrinfo" => 1,
        "cocreateinstance" => 5,
        "variantchangetype" => 4,
        "geterrorinfo" | "seterrorinfo" | "initializeslisthead" => 2,
        "waitforsingleobjectex" => 3,
        "immgetcontext" => 1,
        "immreleasecontext" | "immassociatecontext" | "immsetcandidatewindow"
        | "immsetcompositionwindow" | "immsetopenstatus" => 2,
        "immassociatecontextex" | "immnotifyime" | "immgetconversionstatus"
        | "immgetimefilenamea" => 3,
        "immgetcompositionstringw" | "immgetcandidatelistw" => 4,
        "immsetcompositionstringw" => 6,
        "shgetknownfolderpath" => 4,
        "shgetfolderpathw" => 5,
        "shellexecutea" | "shellexecutew" => 6,
        "hidd_gethidguid" | "hidd_freepreparseddata" => 1,
        "hidd_getattributes" | "hidd_getpreparseddata" | "hidp_getcaps"
        | "hidp_maxdatalistlength" => 2,
        "hidd_getmanufacturerstring" | "hidd_getproductstring"
        | "hidd_getserialnumberstring" => 3,
        "hidp_getbuttoncaps" | "hidp_getvaluecaps" | "hidp_setusagevalue" => 4,
        "hidp_getdata" | "hidp_setusages" => 5,
        "cryptreleasecontext" => 2,
        "cryptgenrandom" => 3,
        "crypthashdata" => 4,
        "cryptacquirecontexta" | "cryptacquirecontextw" | "cryptcreatehash"
        | "cryptgethashparam" => 5,
        "cryptdestroyhash" => 1,
        "setprocessdpiawareness" | "setprocessdpiawarenesscontext" => 1,
        "getprocessdpiawareness" => 2,
        "getdpiformonitor" => 3,
        "vsgetconstantbuffers" | "psgetshaderresources" | "psgetshader" | "psgetsamplers"
        | "vsgetshader" | "psgetconstantbuffers" | "iagetindexbuffer" | "gsgetconstantbuffers"
        | "gsgetshader" | "vsgetshaderresources" | "vsgetsamplers" | "gsgetshaderresources"
        | "gsgetsamplers" | "omgetrendertargets" | "omgetblendstate" | "sogettargets"
        | "sosettargets" | "hsgetshaderresources" | "hsgetsamplers" | "hsgetconstantbuffers"
        | "dsgetshaderresources" | "dsgetsamplers" | "dsgetconstantbuffers" | "csgetshaderresources"
        | "csgetsamplers" | "csgetconstantbuffers" | "hsgetshader" | "dsgetshader"
        | "csgetshader" => 4,
        "iagetinputlayout" | "iagetprimitivetopology" | "rsgetstate" => 2,
        "iagetvertexbuffers" => 6,
        "getpredication" | "omgetdepthstencilstate" | "rsgetviewports" | "rsgetscissorrects"
        | "setpredication" => 3,
        "csgetunorderedaccessviews" => 5,
        "omgetrendertargetsandunorderedaccessviews" => 8,
        "isbadstringptra" | "isbadstringptrw" | "generateconsolectrlevent" => 2,
        "getprotobyname" => 1,
        "getservbyname" | "getservbyport" => 2,
        "safearraydestroy" | "safearraygetdim" => 1,
        "safearraycreate" | "safearraygetlbound" | "safearraygetubound"
        | "safearrayptrofindex" | "safearrayputelement" => 3,
        "getfileversioninfosizea" | "getfileversioninfosizew" => 2,
        "getfileversioninfoa" | "getfileversioninfow" => 4,
        "verqueryvaluea" | "verqueryvaluew" => 5,
        "socket" | "ioctlsocket" | "wsaeventselect" | "sleepconditionvariablecs" => 3,
        "sleepconditionvariablesrw" | "raiseexception" => 4,
        "select" => 5,
        "wsacleanup" | "wsagetlasterror" | "wsacreateevent" => 0,
        // Kernel32 tail: strings, global memory, power, overlapped I/O,
        // toolhelp, consoles, pipes, fibers and file times (stdcall).
        "convertfibertothread" | "isthreadafiber" => 0,
        "lstrlena"
        | "lstrlenw"
        | "globallock"
        | "globalunlock"
        | "seterrormode"
        | "cancelio"
        | "getsystempowerstatus"
        | "setthreadexecutionstate"
        | "convertthreadtofiber"
        | "switchtofiber"
        | "deletefiber"
        | "getversionexa"
        | "getversionexw"
        | "rtlgetversion" => 1,
        "lstrcata"
        | "lstrcatw"
        | "lstrcpya"
        | "lstrcpyw"
        | "lstrcmpa"
        | "lstrcmpw"
        | "lstrcmpia"
        | "lstrcmpiw"
        | "createtoolhelp32snapshot"
        | "process32first"
        | "process32next"
        | "process32firstw"
        | "process32nextw"
        | "thread32first"
        | "thread32next"
        | "setconsoletextattribute"
        | "getconsolescreenbufferinfo"
        | "convertthreadtofiberex"
        | "movefilea"
        | "movefilew"
        | "setconsolectrlhandler" => 2,
        "muldiv" | "getprocessaffinitymask" | "createfiber" => 3,
        "getoverlappedresult" | "createpipe" | "setfiletime" => 4,
        "createfiberex" | "getprocesstimes" => 5,
        "deviceiocontrol" => 8,
        _ => {
            return if is_cdecl {
                0
            } else if matches!(
                module_key,
                "kernel32"
                    | "kernelbase"
                    | "ntdll"
                    | "user32"
                    | "gdi32"
                    | "advapi32"
                    | "shell32"
                    | "version"
                    | "dbghelp"
                    | "winmm"
                    | "ws2_32"
                    | "imm32"
                    | "ole32"
                    | "oleaut32"
                    | "comctl32"
                    | "setupapi"
                    | "dwmapi"
                    | "uxtheme"
                    | "winspool"
                    | "comdlg32"
                    | "secur32"
                    | "bcrypt"
                    | "ncrypt"
                    | "crypt32"
                    | "imagehlp"
                    | "psapi"
                    | "powrprof"
                    | "propsys"
                    | "wldap32"
                    | "dnsapi"
                    | "iphlpapi"
                    | "normaliz"
                    | "netapi32"
                    | "shlwapi"
                    | "urlmon"
                    | "wininet"
                    | "winhttp"
                    | "userenv"
                    | "profapi"
                    | "sechost"
                    | "rpcrt4"
            ) {
                16
            } else {
                0
            };
        }
    };
    args * 4
}

/// Convert guest texels in place to the engine's RGBA8 layout. Returns false
/// for formats the texture mirroring does not understand.
fn guest_texels_to_rgba(format: u32, bytes: &mut [u8]) -> bool {
    match format {
        // DXGI_FORMAT_R8G8B8A8_UNORM / _SRGB
        28 | 29 => true,
        // DXGI_FORMAT_B8G8R8A8_UNORM / _SRGB: swap the red and blue bytes.
        87 | 91 => {
            for pixel in bytes.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            true
        }
        _ => false,
    }
}

impl<S: Surface> NexArch<S> {
    /// Create a session. No guest image is loaded yet.
    pub fn new(surface: S, config: &SessionConfig) -> Result<Self> {
        let mut gfx_config = Config::new(config.width, config.height);
        gfx_config.vsync = false;
        gfx_config.tier = gfx_core::Tier::Q4;
        let graphics = GraphicsDevice::new(surface, gfx_config, config.api)
            .map_err(|e| NexError::Graphics(e.to_string()))?;

        let mut win32 = Win32::new();
        // Win32 struct layouts depend on the guest pointer width; the
        // session arch (from the loaded PE) must reach the API layer.
        win32.set_arch(config.arch);
        // The CPU executes over a shared view of the Win32 memory: one
        // authoritative address space for the loader, the API and the CPU.
        let mut memory = CoreMemory::with_shared_memory(win32.memory.shared_view());
        if !memory.add_stack(STACK_BASE, STACK_SIZE as u64)
            || !memory.add(TLS_SENTINEL, vec![0xF4])
            || !memory.add(SEH_HEAD, vec![0; 0x200])
            || !memory.add(TEB_BASE, vec![0; 0x1000])
            || !memory.add(TLS_ARRAY_BASE, vec![0; TLS_ARRAY_BYTES])
            || !memory.add(PEB_BASE, vec![0; 0x1000])
            || !memory.add(PARAMS_BASE, vec![0; PARAMS_BYTES])
        {
            return Err(NexError::InvalidConfig("guest region collision"));
        }
        let mut cpu = Executor::new(config.arch, memory);
        cpu.regs.fs_base = TEB_BASE;
        cpu.regs.gs_base = TEB_BASE;
        // TEB.ExceptionList starts at the chain terminator; TEB.Self
        // (x86 offset 0x18) points at the TEB itself.
        let _ = match config.arch.bytes() {
            4 => {
                cpu.mem.write_u32(TEB_BASE, u32::MAX)?;
                cpu.mem.write_u32(TEB_BASE + 0x18, TEB_BASE as u32)?;
                // TEB.ThreadLocalStoragePointer (x86 offset 0x2C).
                cpu.mem.write_u32(TEB_BASE + 0x2c, TLS_ARRAY_BASE as u32)
            }
            _ => {
                cpu.mem.write_u64(TEB_BASE, u64::MAX)?;
                cpu.mem.write_u64(TEB_BASE + 0x30, TEB_BASE)?;
                // TEB.ThreadLocalStoragePointer (x64 offset 0x58).
                cpu.mem.write_u64(TEB_BASE + 0x58, TLS_ARRAY_BASE)
            }
        };
        let initial_sp = STACK_BASE + STACK_SIZE as u64 - 64;
        cpu.regs.write(Gpr::Rsp, config.arch.bytes(), initial_sp);
        cpu.regs.write(Gpr::Rbp, config.arch.bytes(), initial_sp);

        let mut session = Self {
            win32,
            loader: Loader::new(),
            cpu,
            graphics,
            input: InputState::new(),
            threads: GuestScheduler::new(),
            next_thread_stack: 0,
            tls_arena_next: TLS_ARENA_BASE,
            attached_modules: std::collections::BTreeSet::new(),
            next_thread_teb: 0,
            logger: Logger::new(1024, Level::Info),
            audio: Mixer::new(),
            profiles: CompatibilityDb::parse(DEFAULT_DB)?,
            steps: 0,
            api_calls: 0,
            halted: false,
            process_exit_code: None,
            win_cpu_threads: BTreeMap::new(),
            cpu_win_threads: BTreeMap::new(),
            pending_waits: BTreeMap::new(),
            wait_started_at: BTreeMap::new(),
            message_waiters: std::collections::BTreeSet::new(),
            apc_queues: BTreeMap::new(),
            console_waiters: std::collections::BTreeSet::new(),
            iocp_waiters: BTreeMap::new(),
            wait_on_address_waiters: Vec::new(),
            registered_waits: Vec::new(),
            d3d11_current_rtv: 0,
            pending_sleeps: BTreeMap::new(),
            guest_time_ms: 0,
            loaded: false,
            arch: config.arch,
            api_hooks: BTreeMap::new(),
            cxx_tables: BTreeMap::new(),
            compat_events: CompatEventLog::new(),
            unwind_registry: UnwindRegistry::new(),
            init_once: BTreeMap::new(),
            function_table_callback_depth: 0,
            exception_type_index: 0,
            exception_type_info: None,
            exception_object: None,
            d3d11_textures: BTreeMap::new(),
            d3d11_constant_buffers: BTreeMap::new(),
            d3d11_constant_versions: BTreeMap::new(),
            image_base: 0,
            next_thunk: 0,
        };
        // Guest calls through D3D11/DXGI interface vtables land on registered
        // native thunk addresses; hook them so the step loop dispatches them.
        for (address, module, name) in nexarch_windows::d3d11::com_thunk_addresses(&session.win32) {
            session.register_api_hook(address, &module, &name);
        }
        Ok(session)
    }

    /// Load a PE image from bytes, map it into guest memory, and prepare the
    /// CPU engine to execute from its entry point.
    ///
    /// Returns the guest base address.
    pub fn load(&mut self, name: &str, bytes: &[u8]) -> Result<u64> {
        // WP2.1 unified guest memory: hand the loader a shared view of
        // `win32.memory` — the same regions the CPU executes over.  The
        // image is mapped (headers, sections, relocations, TLS template,
        // patched IAT) directly into that authoritative space, so no
        // snapshot copy is made and every later loader/API/CPU write or
        // protection change is visible through all three interfaces.
        // (The only non-shared backing left is `CoreMemory`'s small flat
        // fallback for synthetic unaligned buffers; see its module docs.)
        let mut mem_view = self.win32.memory.shared_view();
        let base = match self
            .loader
            .load_bytes(name, bytes, &mut mem_view, &mut self.win32)
        {
            Ok(base) => base,
            Err(error) => {
                // MF0: loader rejections are fileable compat events
                // (`docs/compat_patch_plan.md` §2 `LOADER_REJECT`); the
                // precise reason stays in the returned error and session log.
                self.record_compat_event(CompatEventKind::LoaderReject, name.to_owned());
                return Err(error);
            }
        };
        // MF0: unresolved static imports are `MISSING_EXPORT` demand signals
        // (`docs/compat_patch_plan.md` §2) — aggregated per session so
        // priority arguments cite device data instead of static scans alone.
        for unresolved in self.loader.unresolved_symbols() {
            self.record_compat_event(
                CompatEventKind::MissingExport,
                format!("{}!{}", unresolved.target_module, unresolved.symbol),
            );
        }

        self.image_base = base;
        self.win32.set_main_module_base(base);
        // Seed the guest-visible executable path and command line (the
        // CRT argv parsers and game launchers key off both).
        let exe_name = name.rsplit(['\\', '/']).next().unwrap_or(name);
        let guest_exe = format!("C:\\{exe_name}");
        self.win32.set_executable_path(&guest_exe);
        // Unity standalone players open boot.config (and sibling files)
        // relative to a working directory of <exe>_Data; when that
        // directory exists in the sandbox, seed it as the guest cwd.
        // No-op for launchers without such a directory.
        let exe_stem = exe_name.rsplit_once('.').map_or(exe_name, |(stem, _)| stem);
        let data_dir = format!("C:\\{exe_stem}_Data");
        if self
            .win32
            .files
            .get_attributes(&data_dir)
            .map_or(false, |attrs| attrs & 0x10 != 0)
        {
            self.win32.set_current_directory_str(&data_dir);
        }
        let _ = self.win32.set_command_line(&format!("\"{guest_exe}\""));
        self.init_peb(base);
        let module = self
            .loader
            .find(name)
            .ok_or_else(|| NexError::NotFound(name.to_owned()))?;
        let entry = module.entry_point;
        let arch = module.image.arch;
        let tls_callbacks = module.tls_callbacks().to_vec();

        self.cpu.regs.rip = entry;
        let initial_sp = STACK_BASE + STACK_SIZE as u64 - 64;
        self.cpu.regs.write(Gpr::Rsp, arch.bytes(), initial_sp);
        self.cpu.regs.write(Gpr::Rbp, arch.bytes(), initial_sp);
        self.cpu.regs.flags = 0;
        self.halted = false;
        self.loaded = true;
        // Record the module's guest TLS callbacks with the Windows layer so
        // THREAD_ATTACH / THREAD_DETACH invocations can be driven for
        // later guest threads (process-attach callbacks run just below).
        if !tls_callbacks.is_empty() {
            self.win32
                .register_guest_tls_callbacks(GuestTlsCallbackSet {
                    module: name.to_owned(),
                    callbacks: tls_callbacks.clone(),
                });
        }
        // Allocate main-thread TLS blocks before any guest TLS/DllMain code
        // runs (GS:[0x58]-relative access faults otherwise).
        self.alloc_tls_blocks(TLS_ARRAY_BASE, arch, None)?;
        // Dependencies first: Windows runs each dependency's TLS callbacks
        // and DllMain(DLL_PROCESS_ATTACH) before the main entry point.
        // Without this, guest DLL static initializers (`.CRT$XCU` tables)
        // never run and later code dereferences zero globals.
        let dependencies: Vec<(String, u64, u64, GuestArch, Vec<u64>)> = self
            .loader
            .modules
            .iter()
            .filter(|m| !m.is_native && m.base != base)
            .map(|m| {
                (
                    m.name.clone(),
                    m.base,
                    m.entry_point,
                    m.image.arch,
                    m.tls_callbacks().to_vec(),
                )
            })
            .collect();
        for (dep_name, dep_base, dep_entry, dep_arch, dep_tls) in dependencies {
            self.attach_dependency(&dep_name, dep_base, dep_entry, dep_arch, &dep_tls);
            self.attached_modules.insert(dep_base);
            self.halted = false;
            self.cpu.regs.rip = entry;
            self.cpu.regs.write(Gpr::Rsp, arch.bytes(), initial_sp);
        }
        self.attached_modules.insert(base);
        self.run_tls_callbacks(&tls_callbacks, arch)?;
        self.logger.log(
            Level::Info,
            "loader",
            &format!("loaded {name} at {base:#x}, entry {entry:#x}, {arch}"),
        );
        Ok(base)
    }

    /// Run one dependency's TLS callbacks and DllMain attach.
    fn attach_dependency(
        &mut self,
        dep_name: &str,
        dep_base: u64,
        dep_entry: u64,
        dep_arch: GuestArch,
        dep_tls: &[u64],
    ) {
        if !dep_tls.is_empty() {
            self.win32
                .register_guest_tls_callbacks(GuestTlsCallbackSet {
                    module: dep_name.to_owned(),
                    callbacks: dep_tls.to_vec(),
                });
            for &callback in dep_tls {
                let _ = self.call_guest_attach(callback, dep_base, dep_arch, 1_000_000);
            }
        }
        if dep_entry != 0 {
            self.logger.log(
                Level::Info,
                "loader",
                &format!("DllMain attach {dep_name} at {dep_entry:#x}"),
            );
            match self.call_guest_attach(dep_entry, dep_base, dep_arch, 50_000_000) {
                Ok(ret) => {
                    self.logger.log(
                        Level::Info,
                        "loader",
                        &format!("DllMain attach {dep_name} returned {ret:#x}"),
                    );
                }
                Err(error) => {
                    self.logger.log(
                        Level::Warn,
                        "loader",
                        &format!("DllMain attach {dep_name} failed: {error:?}"),
                    );
                }
            }
            self.halted = false;
        }
    }

    /// Read a NUL-terminated guest string (ANSI or wide) for runtime
    /// module loading; `None` on any read failure.
    fn read_guest_cstring(&self, ptr: u64, wide: bool) -> Option<String> {
        if ptr == 0 {
            return None;
        }
        let mut out = Vec::new();
        for i in 0..4096u64 {
            if wide {
                let v = self.cpu.mem.read_u16(ptr + i * 2).ok()?;
                if v == 0 {
                    break;
                }
                out.push(char::from_u32(u32::from(v)).unwrap_or('\u{fffd}'));
            } else {
                let v = self.cpu.mem.read_u8(ptr + i).ok()?;
                if v == 0 {
                    break;
                }
                out.push(char::from(v));
            }
            if i == 4095 {
                return None;
            }
        }
        Some(out.into_iter().collect())
    }

    /// Handle a runtime `LoadLibrary*` for a guest DLL: map it through
    /// the loader, allocate its main-thread TLS block, run its attach
    /// sequence, and return its base.  Returns `None` to fall through to
    /// the native-module dispatch.
    /// Write a pointer-sized guest value at `addr`.
    fn write_guest_ptr(&mut self, addr: u64, value: u64) {
        if self.arch.bytes() == 8 {
            let _ = self.cpu.mem.write_u64(addr, value);
        } else {
            let _ = self.cpu.mem.write_u32(addr, value as u32);
        }
    }

    /// Write a `UNICODE_STRING` at `us` with its buffer at `buf`;
    /// returns the next free address after the buffer's NUL.
    fn write_unicode_string(&mut self, us: u64, text: &str, buf: u64) -> u64 {
        let units: Vec<u16> = text.encode_utf16().collect();
        let byte_len = (units.len() * 2) as u16;
        let _ = self.cpu.mem.write_u16(us, byte_len);
        let _ = self.cpu.mem.write_u16(us + 2, byte_len + 2);
        if self.arch.bytes() == 8 {
            let _ = self.cpu.mem.write_u32(us + 4, 0);
            let _ = self.cpu.mem.write_u64(us + 8, buf);
        } else {
            let _ = self.cpu.mem.write_u32(us + 4, buf as u32);
        }
        for (i, u) in units.iter().enumerate() {
            let _ = self.cpu.mem.write_u16(buf + i as u64 * 2, *u);
        }
        let _ = self.cpu.mem.write_u16(buf + units.len() as u64 * 2, 0);
        buf + (units.len() as u64 + 1) * 2
    }

    /// Allocate and populate the guest PEB + `RTL_USER_PROCESS_PARAMETERS`
    /// and point the main TEB at it (`TEB.ProcessEnvironmentBlock`).
    /// Guest startup code dereferences the PEB freely (loader lists,
    /// process parameters, image base); leaving it zero faults at 0x20.
    fn init_peb(&mut self, image_base: u64) {
        let width = self.arch.bytes();
        let (ldr_off, params_field, heads): (u64, u64, [u64; 3]) = if width == 8 {
            (0x18, 0x20, [0x10, 0x20, 0x30])
        } else {
            (0x0c, 0x10, [0x0c, 0x14, 0x1c])
        };
        let image_field = if width == 8 { 0x10 } else { 0x08 };
        let teb_peb_field = if width == 8 { 0x60 } else { 0x30 };
        self.write_guest_ptr(TEB_BASE + teb_peb_field, PEB_BASE);
        self.write_guest_ptr(PEB_BASE + image_field, image_base);
        self.write_guest_ptr(PEB_BASE + ldr_off, PEB_BASE + 0x800);
        self.write_guest_ptr(PEB_BASE + params_field, PARAMS_BASE);
        // PEB_LDR_DATA: Length, Initialized, empty module lists.
        let ldr = PEB_BASE + 0x800;
        let _ = self
            .cpu
            .mem
            .write_u32(ldr, if width == 8 { 0x58 } else { 0x28 });
        let _ = self.cpu.mem.write_u8(ldr + 4, 1);
        for head_off in heads {
            let head = ldr + head_off;
            self.write_guest_ptr(head, head);
            self.write_guest_ptr(head + width as u64, head);
        }
        // RTL_USER_PROCESS_PARAMETERS.
        let _ = self.cpu.mem.write_u32(PARAMS_BASE, 0x440); // MaximumLength
        let _ = self.cpu.mem.write_u32(PARAMS_BASE + 4, 0x440); // Length
        let (curdir_off, dllpath_off, image_off, cmdline_off, env_off) = if width == 8 {
            (0x38u64, 0x50u64, 0x60u64, 0x70u64, 0x80u64)
        } else {
            (0x24u64, 0x34u64, 0x44u64, 0x54u64, 0x64u64)
        };
        let mut cursor = PARAMS_BASE + 0x800;
        let cwd = self.win32.current_directory().to_owned();
        cursor = self.write_unicode_string(PARAMS_BASE + curdir_off, &cwd, cursor);
        cursor = self.write_unicode_string(PARAMS_BASE + dllpath_off, &cwd, cursor);
        let exe_path = self.win32.executable_path().to_owned();
        cursor = self.write_unicode_string(PARAMS_BASE + image_off, &exe_path, cursor);
        let cmdline = if self.win32.env.command_line.is_empty() {
            format!("\"{exe_path}\"")
        } else {
            self.win32.env.command_line.clone()
        };
        cursor = self.write_unicode_string(PARAMS_BASE + cmdline_off, &cmdline, cursor);
        // Environment block: wide KEY=VALUE pairs, double-NUL terminated.
        let env_addr = cursor;
        let mut units: Vec<u16> = Vec::new();
        for (key, value) in self.win32.env.vars() {
            units.extend(format!("{key}={value}").encode_utf16());
            units.push(0);
        }
        units.push(0);
        for (i, u) in units.iter().enumerate() {
            let _ = self.cpu.mem.write_u16(env_addr + i as u64 * 2, *u);
        }
        self.write_guest_ptr(PARAMS_BASE + env_off, env_addr);
    }

    fn guest_load_library(&mut self, name_ptr: u64, wide: bool) -> Option<u64> {
        let name = self.read_guest_cstring(name_ptr, wide)?;
        if name.is_empty() {
            return None;
        }
        if let Some(m) = self.loader.find(&name) {
            return Some(m.base);
        }
        if self.win32.module_base(&name).is_some() {
            return None;
        }
        // Resolve the host path across the loader search paths, treating
        // guest separators as directory separators.
        let clean = name.replace('\\', "/");
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        // Absolute guest paths (e.g. C:/MonoBleedingEdge/...) resolve
        // through the sandbox policy mounts first.
        if let Ok(resolved) = self.win32.files.policy().resolve(&name) {
            if resolved.host_path.is_file() {
                candidates.push(resolved.host_path);
            }
        }
        for dir in self.loader.search_paths.clone() {
            candidates.push(dir.join(&clean));
            if let Some(file) = std::path::Path::new(&clean).file_name() {
                candidates.push(dir.join(file));
            }
        }
        candidates.push(std::path::PathBuf::from(&clean));
        let path = candidates.into_iter().find(|p| p.is_file())?;
        let bytes = std::fs::read(&path).ok()?;
        let load_name = path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let mut mem_view = self.win32.memory.shared_view();
        let base = self
            .loader
            .load_bytes(&load_name, &bytes, &mut mem_view, &mut self.win32)
            .ok()?;
        // Attach every not-yet-attached module this load brought in
        // (dependencies first, in loader order), allocating TLS blocks
        // for the main thread array as we go.
        let pending: Vec<(String, u64, u64, GuestArch, Vec<u64>, Option<u32>)> = self
            .loader
            .modules
            .iter()
            .filter(|m| !m.is_native && !self.attached_modules.contains(&m.base))
            .map(|m| {
                (
                    m.name.clone(),
                    m.base,
                    m.entry_point,
                    m.image.arch,
                    m.tls_callbacks().to_vec(),
                    m.tls_index,
                )
            })
            .collect();
        for (mname, mbase, mentry, march, mtls, mtls_index) in pending {
            if let Some(index) = mtls_index {
                let _ = self.alloc_tls_blocks(TLS_ARRAY_BASE, march, Some(index));
            }
            self.attach_dependency(&mname, mbase, mentry, march, &mtls);
            self.attached_modules.insert(mbase);
        }
        self.loader.find(&name).map(|m| m.base).or(Some(base))
    }

    /// `GetModuleFileNameA/W` for a loader-managed guest module base:
    /// write the module's guest path (`C:\<name>`, or the seeded
    /// executable path for the main image) with Win32 truncation
    /// semantics. Returns `None` for non-loader handles (NULL falls
    /// through to the Win32 executable-path handling).
    fn guest_get_module_file_name(
        &mut self,
        module_base: u64,
        buffer: u64,
        size: u64,
        wide: bool,
    ) -> Option<u64> {
        if module_base == 0 {
            return None;
        }
        let module = self.loader.modules.iter().find(|m| m.base == module_base)?;
        let path = if module_base == self.image_base {
            self.win32.executable_path().to_owned()
        } else {
            let file_name = module
                .path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(module.path.as_str());
            format!("C:\\{file_name}")
        };
        if buffer == 0 || size == 0 {
            self.win32.last_error = 0;
            return Some(if wide {
                path.encode_utf16().count() as u64
            } else {
                path.len() as u64
            });
        }
        if wide {
            let units: Vec<u16> = path.encode_utf16().collect();
            let total = units.len() as u64;
            let keep = if size as usize <= units.len() {
                (size as usize).saturating_sub(1)
            } else {
                units.len()
            };
            for (i, u) in units.iter().take(keep).enumerate() {
                if self.cpu.mem.write_u16(buffer + i as u64 * 2, *u).is_err() {
                    self.win32.last_error = 998; // ERROR_NOACCESS
                    return Some(0);
                }
            }
            let _ = self.cpu.mem.write_u16(buffer + keep as u64 * 2, 0);
            if size as usize <= units.len() {
                self.win32.last_error = 122; // ERROR_INSUFFICIENT_BUFFER
                return Some(size);
            }
            self.win32.last_error = 0;
            Some(total)
        } else {
            let bytes = path.as_bytes();
            let keep = if size as usize <= bytes.len() {
                (size as usize).saturating_sub(1)
            } else {
                bytes.len()
            };
            if self.cpu.mem.write(buffer, &bytes[..keep]).is_err() {
                self.win32.last_error = 998; // ERROR_NOACCESS
                return Some(0);
            }
            let _ = self.cpu.mem.write_u8(buffer + keep as u64, 0);
            if size as usize <= bytes.len() {
                self.win32.last_error = 122;
                return Some(size);
            }
            self.win32.last_error = 0;
            Some(bytes.len() as u64)
        }
    }

    /// Resolve `GetProcAddress` for a loader-managed guest module.
    /// Returns `Some(addr)` when the module handle belongs to a guest
    /// module (0 when the symbol is missing), `None` to fall through to
    /// the native-module dispatch.
    fn guest_get_proc_address(&mut self, module_base: u64, name_ptr: u64) -> Option<u64> {
        if !self.loader.modules.iter().any(|m| m.base == module_base) {
            return self.builtin_get_proc_address(module_base, name_ptr);
        }
        let module = self.loader.modules.iter().find(|m| m.base == module_base)?;
        let is_ordinal = name_ptr != 0 && name_ptr < 0x10000;
        let export = if is_ordinal {
            let ordinal = name_ptr as u16;
            module.image.exports.iter().find(|e| e.ordinal == ordinal)
        } else {
            let name = self.read_guest_cstring(name_ptr, false)?;
            module.image.exports.iter().find(|e| e.name == name)
        };
        let found: Option<u64> = export.map(|e| {
            if let Some(fwd) = &e.forwarder {
                // Guest-to-guest forwarder: "DLL.Function" / "DLL.#ordinal".
                if let Some((dll, func)) = fwd.split_once('.') {
                    if let Some(target) = self.loader.find(dll) {
                        let by_name = |n: &str| {
                            target
                                .image
                                .exports
                                .iter()
                                .find(|x| x.name == n)
                                .map(|x| target.base + u64::from(x.rva))
                        };
                        if let Some(ord) = func.strip_prefix('#') {
                            if let Ok(ord) = ord.parse::<u16>() {
                                return target
                                    .image
                                    .exports
                                    .iter()
                                    .find(|x| x.ordinal == ord)
                                    .map(|x| target.base + u64::from(x.rva))
                                    .unwrap_or(0);
                            }
                        }
                        return by_name(func).unwrap_or(0);
                    }
                }
                0
            } else {
                module_base + u64::from(e.rva)
            }
        });
        match found {
            Some(addr) => {
                self.win32.last_error = 0;
                Some(addr)
            }
            None => {
                self.win32.last_error = 127; // ERROR_PROC_NOT_FOUND
                Some(0)
            }
        }
    }

    /// `GetProcAddress` for a built-in module: resolve the name against the
    /// Win32 API surface and return a loader callback tag, which the step
    /// loop intercepts and dispatches by name.
    fn builtin_get_proc_address(&mut self, module_base: u64, name_ptr: u64) -> Option<u64> {
        let name = self.read_guest_cstring(name_ptr, false)?;
        let module = self
            .win32
            .native_modules()
            .iter()
            .find(|m| m.base == module_base)?
            .name
            .clone();
        if nexarch_windows::api::resolve(&module, &name).is_none() {
            // MF0: dynamic-demand discovery — the guest asked for an export
            // the engine does not provide (`docs/compat_patch_plan.md` §2).
            // Static import scans undercount this path (plan §12), so the
            // miss is aggregated per session instead of guessed at.
            self.record_compat_event(
                CompatEventKind::UnsupportedApi,
                format!("{module}!{name}"),
            );
            return None;
        }
        self.win32.last_error = 0;
        Some(self.loader.resolve_import_address(&module, &name))
    }

    /// `RtlLookupFunctionEntry(ControlPc, &ImageBase, _)`: find the
    /// loaded guest module covering `ControlPc`, locate the `.pdata`
    /// `RUNTIME_FUNCTION` covering it, publish the image base, and
    /// return the guest address of the entry (or 0 when none covers it).
    ///
    /// Dynamically registered tables (`RtlAddFunctionTable`) and
    /// `RtlInstallFunctionTableCallback` ranges are searched after the
    /// loaded-module `.pdata` arrays.
    fn guest_rtl_lookup_function_entry(&mut self, control_pc: u64, image_base_out: u64) -> u64 {
        let width = self.arch.bytes() as u64;
        let found = self
            .loader
            .modules
            .iter()
            .find_map(|m| {
                if m.is_native || m.size == 0 || control_pc < m.base || control_pc >= m.base + m.size
                {
                    return None;
                }
                let rva = (control_pc - m.base) as u32;
                let index = m
                    .image
                    .exceptions
                    .iter()
                    .position(|e| rva >= e.begin_rva && rva < e.end_rva)?;
                Some((
                    m.base,
                    m.base + u64::from(m.image.exception_rva) + index as u64 * 12,
                ))
            })
            .or_else(|| self.unwind_registry.function_entry_for(control_pc))
            .or_else(|| self.function_table_callback_entry(control_pc));
        match found {
            Some((base, entry)) => {
                if image_base_out != 0 {
                    let _ = if width == 8 {
                        self.cpu.mem.write_u64(image_base_out, base)
                    } else {
                        self.cpu.mem.write_u32(image_base_out, base as u32)
                    };
                }
                entry
            }
            None => 0,
        }
    }

    /// Ask a registered `RtlInstallFunctionTableCallback` callback for the
    /// `RUNTIME_FUNCTION` covering `pc`, caching the answer as a dynamic
    /// table so later lookups and `RtlVirtualUnwind` resolve it directly.
    fn function_table_callback_entry(&mut self, pc: u64) -> Option<(u64, u64)> {
        let table = self.unwind_registry.callback_for(pc).cloned()?;
        // The guest callback may itself query function entries; don't recurse.
        if self.function_table_callback_depth != 0 {
            return None;
        }
        self.function_table_callback_depth += 1;
        let result =
            self.call_guest_function(table.callback, &[table.context, pc], self.arch, 1_000_000);
        self.function_table_callback_depth -= 1;
        let entry = result.ok()?;
        if entry == 0 {
            return None;
        }
        let mut bytes = [0u8; 12];
        self.cpu.mem.read(entry, &mut bytes).ok()?;
        self.unwind_registry
            .register_callback_entry(table.base, entry, &bytes, table.identifier)
            .ok()?;
        Some((table.base, entry))
    }

    /// `RtlAddFunctionTable(FunctionTable, EntryCount, BaseAddress)`:
    /// register a guest-provided x64 `RUNTIME_FUNCTION` array (three DWORDs
    /// per entry, RVAs relative to `BaseAddress`) so `RtlLookupFunctionEntry`
    /// and `RtlVirtualUnwind` cover JIT'd or unpacked code. Returns TRUE on
    /// success (BOOLEAN in AL).
    fn guest_rtl_add_function_table(&mut self, table: u64, count: u64, base: u64) -> u64 {
        if table == 0 || count == 0 || base == 0 || count > MAX_DYNAMIC_UNWIND_ENTRIES {
            return 0;
        }
        let Some(len) = count.checked_mul(12).and_then(|n| usize::try_from(n).ok()) else {
            return 0;
        };
        let mut bytes = vec![0u8; len];
        if self.cpu.mem.read(table, &mut bytes).is_err() {
            return 0;
        }
        match self
            .unwind_registry
            .register_function_table(base, table, &bytes)
        {
            Ok(registered) => {
                self.logger.log(
                    Level::Debug,
                    "seh",
                    &format!(
                        "registered {registered} dynamic unwind functions at {base:#x} (table {table:#x})"
                    ),
                );
                1
            }
            Err(error) => {
                self.logger.log(
                    Level::Warn,
                    "seh",
                    &format!("RtlAddFunctionTable({table:#x}, {count}, {base:#x}) failed: {error}"),
                );
                0
            }
        }
    }

    /// `RtlDeleteFunctionTable(FunctionTable)`: drop a table registered by
    /// `RtlAddFunctionTable` or the identifier of a callback registration.
    fn guest_rtl_delete_function_table(&mut self, table: u64) -> u64 {
        u64::from(table != 0 && self.unwind_registry.unregister_function_table(table))
    }

    /// `RtlPcToFileHeader(PcValue, &BaseOfImage)`: resolve the loaded guest
    /// module containing a PC, write its base through the pointer-sized out
    /// parameter and return it (0 when the PC is not inside a module).
    fn guest_rtl_pc_to_file_header(&mut self, pc: u64, base_out: u64) -> u64 {
        let base = self
            .loader
            .modules
            .iter()
            .filter(|m| !m.is_native && m.size != 0)
            .find(|m| pc >= m.base && pc < m.base + m.size)
            .map_or(0, |m| m.base);
        if base_out != 0 {
            self.write_guest_ptr(base_out, base);
        }
        base
    }

    /// `RtlInstallFunctionTableCallback(TableIdentifier, BaseAddress, Length,
    /// Callback, Context, OutageName)`: record a lazy function-table provider
    /// for a code range. Returns TRUE on success.
    fn guest_rtl_install_function_table_callback(&mut self, args: &[u64]) -> u64 {
        let (identifier, base, length, callback, context) = (
            args.first().copied().unwrap_or(0),
            args.get(1).copied().unwrap_or(0),
            args.get(2).copied().unwrap_or(0),
            args.get(3).copied().unwrap_or(0),
            args.get(4).copied().unwrap_or(0),
        );
        match self.unwind_registry.register_function_table_callback(
            identifier, base, length, callback, context,
        ) {
            Ok(()) => 1,
            Err(error) => {
                self.logger.log(
                    Level::Warn,
                    "seh",
                    &format!("RtlInstallFunctionTableCallback({identifier:#x}) failed: {error}"),
                );
                0
            }
        }
    }

    /// `InitOnceBeginInitialize(lpInitOnce, dwFlags, fPending, lpContext)`:
    /// start or join one-time initialization. A caller that finds another
    /// thread initializing is parked through the CPU scheduler wait path;
    /// the initializer fills in its output parameters on completion.
    fn guest_init_once_begin_initialize(
        &mut self,
        address: u64,
        flags: u64,
        pending_out: u64,
        context_out: u64,
    ) -> u64 {
        if address == 0 || pending_out == 0 {
            self.win32.last_error = 87; // ERROR_INVALID_PARAMETER
            return 0;
        }
        let check_only = flags & INIT_ONCE_CHECK_ONLY != 0;
        if let Some(state) = self.init_once.get(&address) {
            if let Some(context) = state.context {
                self.write_guest_ptr(pending_out, 0);
                if context_out != 0 {
                    self.write_guest_ptr(context_out, context);
                }
                self.win32.last_error = 0;
                return 1;
            }
            if state.in_progress {
                if check_only || flags & INIT_ONCE_ASYNC != 0 {
                    self.win32.last_error = 87;
                    return 0;
                }
                if self.park_init_once_waiter(address, pending_out, context_out) {
                    self.win32.last_error = 0;
                    return 1;
                }
                // The main executor thread has no scheduler thread to park.
                // Report a completed wait with no context rather than
                // re-running the initialization concurrently.
                self.write_guest_ptr(pending_out, 0);
                if context_out != 0 {
                    self.write_guest_ptr(context_out, 0);
                }
                self.win32.last_error = 0;
                return 1;
            }
        }
        if check_only {
            self.win32.last_error = 87;
            return 0;
        }
        let state = self.init_once.entry(address).or_default();
        state.in_progress = true;
        self.write_guest_ptr(address, 1); // in-progress marker
        self.write_guest_ptr(pending_out, 1);
        if context_out != 0 {
            self.write_guest_ptr(context_out, 0);
        }
        self.win32.last_error = 0;
        1
    }

    /// `InitOnceComplete(lpInitOnce, dwFlags, lpContext)`: finish the
    /// initialization started by `InitOnceBeginInitialize`, waking every
    /// parked waiter (either with the context or with ownership to retry
    /// after `INIT_ONCE_INIT_FAILED`).
    fn guest_init_once_complete(&mut self, address: u64, flags: u64, context: u64) -> u64 {
        let Some(mut state) = self.init_once.remove(&address) else {
            self.win32.last_error = 87;
            return 0;
        };
        if !state.in_progress {
            self.init_once.insert(address, state);
            self.win32.last_error = 87;
            return 0;
        }
        self.win32.last_error = 0;
        if flags & INIT_ONCE_INIT_FAILED != 0 {
            self.write_guest_ptr(address, 0);
            // Reset: hand ownership to the first waiter so it retries; the
            // rest stay parked.
            if !state.waiters.is_empty() {
                let waiter = state.waiters.remove(0);
                state.in_progress = true;
                self.init_once.insert(address, state);
                if waiter.pending_out != 0 {
                    self.write_guest_ptr(waiter.pending_out, 1);
                }
                if waiter.context_out != 0 {
                    self.write_guest_ptr(waiter.context_out, 0);
                }
                self.unblock_init_once_thread(waiter.thread_id);
            }
            return 1;
        }
        state.in_progress = false;
        state.context = Some(context);
        self.write_guest_ptr(address, context);
        for waiter in state.waiters.drain(..) {
            if waiter.pending_out != 0 {
                self.write_guest_ptr(waiter.pending_out, 0);
            }
            if waiter.context_out != 0 {
                self.write_guest_ptr(waiter.context_out, context);
            }
            self.unblock_init_once_thread(waiter.thread_id);
        }
        self.init_once.insert(address, state);
        1
    }

    /// `InitOnceExecuteOnce(lpInitOnce, InitFn, Parameter, lpContext)`:
    /// run the guest callback exactly once and publish its context.
    fn guest_init_once_execute_once(
        &mut self,
        address: u64,
        callback: u64,
        parameter: u64,
        context_out: u64,
    ) -> Result<u64> {
        if address == 0 || callback == 0 {
            self.win32.last_error = 87;
            return Ok(0);
        }
        if let Some(state) = self.init_once.get(&address) {
            if let Some(context) = state.context {
                if context_out != 0 {
                    self.write_guest_ptr(context_out, context);
                }
                self.win32.last_error = 0;
                return Ok(1);
            }
            if state.in_progress {
                if self.park_init_once_waiter(address, 0, context_out) {
                    self.win32.last_error = 0;
                    return Ok(1);
                }
                self.win32.last_error = 87;
                return Ok(0);
            }
        }
        {
            let state = self.init_once.entry(address).or_default();
            state.in_progress = true;
        }
        self.write_guest_ptr(address, 1);
        let slot = self
            .win32
            .memory
            .allocate(self.arch.bytes() as u64, nexarch_common::Protect::ReadWrite)?;
        self.write_guest_ptr(slot, 0);
        let result =
            self.call_guest_function(callback, &[address, parameter, slot], self.arch, 10_000_000);
        let context = if self.arch.bytes() == 8 {
            self.cpu.mem.read_u64(slot).unwrap_or(0)
        } else {
            u64::from(self.cpu.mem.read_u32(slot).unwrap_or(0))
        };
        match result {
            Ok(ok) if ok != 0 => {
                self.guest_init_once_complete(address, 0, context);
                if context_out != 0 {
                    self.write_guest_ptr(context_out, context);
                }
                Ok(1)
            }
            _ => {
                self.guest_init_once_complete(address, INIT_ONCE_INIT_FAILED, 0);
                Ok(0)
            }
        }
    }

    /// Park the current guest thread on an `INIT_ONCE` under initialization.
    /// Returns false when the calling thread has no CPU-scheduler thread.
    fn park_init_once_waiter(&mut self, address: u64, pending_out: u64, context_out: u64) -> bool {
        let wid = self.win32.threads.current_id();
        let Some(cid) = self.win_cpu_threads.get(&wid).copied() else {
            return false;
        };
        if !self.threads.request_block(cid) {
            return false;
        }
        let state = self.init_once.entry(address).or_default();
        state.waiters.push(InitOnceWaiter {
            thread_id: wid,
            pending_out,
            context_out,
        });
        true
    }

    /// Make a parked `INIT_ONCE` waiter runnable again.
    fn unblock_init_once_thread(&mut self, wid: u32) {
        if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
            let _ = self.threads.unblock(cid);
        }
    }

    /// `RaiseException(Code, Flags, NumberOfArguments, Arguments)`: deliver a
    /// guest exception through the SEH chain. Returns `None` when a handler
    /// resumed the guest (the context is already updated), or `Some(0)` when
    /// no handler claimed it and the process terminated.
    /// `setjmp`/`__intrinsic_setjmpex`: capture the register state into a
    /// guest `jmp_buf` using the MSVC `_JUMP_BUFFER` layouts, so a later
    /// `longjmp` can resume here. Returns 0, like the initial `setjmp`.
    fn guest_setjmp(&mut self, buf: u64, frame: u64, sp: u64, return_address: u64) -> u64 {
        if buf == 0 {
            return 0;
        }
        if self.arch.bytes() == 8 {
            // x64: Frame, Rsp, Rip, Rxmm6..Rxmm15, Flags.
            let _ = self.cpu.mem.write(buf, &[0u8; 192]);
            let frame_value = if frame != 0 {
                frame
            } else {
                self.cpu.regs.read(Gpr::Rbp, 8)
            };
            let _ = self.cpu.mem.write_u64(buf, frame_value);
            let _ = self.cpu.mem.write_u64(buf + 8, sp + 8);
            let _ = self.cpu.mem.write_u64(buf + 16, return_address);
            for i in 0..10 {
                let xmm = self.cpu.regs.xmm[6 + i as usize];
                let _ = self.cpu.mem.write(buf + 24 + 16 * i, &xmm);
            }
        } else {
            // x86: Ebp, Ebx, Edi, Esi, Esp, Eip, Registration, TryLevel,
            // Cookie, UnwindFunc, UnwindData[6].
            let _ = self.cpu.mem.write(buf, &[0u8; 64]);
            let _ = self.cpu.mem.write_u32(buf, self.cpu.regs.read(Gpr::Rbp, 4) as u32);
            let _ = self.cpu.mem.write_u32(buf + 4, self.cpu.regs.read(Gpr::Rbx, 4) as u32);
            let _ = self.cpu.mem.write_u32(buf + 8, self.cpu.regs.read(Gpr::Rdi, 4) as u32);
            let _ = self.cpu.mem.write_u32(buf + 12, self.cpu.regs.read(Gpr::Rsi, 4) as u32);
            let _ = self.cpu.mem.write_u32(buf + 16, (sp + 4) as u32);
            let _ = self.cpu.mem.write_u32(buf + 20, return_address as u32);
        }
        0
    }

    /// `longjmp`: restore the state captured by `guest_setjmp` and resume
    /// there with the saved stack pointer and return address.
    fn guest_longjmp(&mut self, buf: u64, value: u64) -> Result<()> {
        if buf == 0 {
            return Ok(());
        }
        let result = if value == 0 { 1 } else { value };
        if self.arch.bytes() == 8 {
            let frame = self.cpu.mem.read_u64(buf)?;
            let rsp = self.cpu.mem.read_u64(buf + 8)?;
            let rip = self.cpu.mem.read_u64(buf + 16)?;
            for i in 0..10 {
                let mut xmm = [0u8; 16];
                self.cpu.mem.read(buf + 24 + 16 * i, &mut xmm)?;
                self.cpu.regs.xmm[6 + i as usize] = xmm;
            }
            self.cpu.regs.write(Gpr::Rsp, 8, rsp);
            self.cpu.regs.write(Gpr::Rbp, 8, frame);
            self.cpu.regs.rip = rip;
            self.cpu.regs.write(Gpr::Rax, 8, result);
        } else {
            let ebp = u64::from(self.cpu.mem.read_u32(buf)?);
            let ebx = u64::from(self.cpu.mem.read_u32(buf + 4)?);
            let edi = u64::from(self.cpu.mem.read_u32(buf + 8)?);
            let esi = u64::from(self.cpu.mem.read_u32(buf + 12)?);
            let esp = u64::from(self.cpu.mem.read_u32(buf + 16)?);
            let eip = u64::from(self.cpu.mem.read_u32(buf + 20)?);
            self.cpu.regs.write(Gpr::Rbp, 4, ebp);
            self.cpu.regs.write(Gpr::Rbx, 4, ebx);
            self.cpu.regs.write(Gpr::Rdi, 4, edi);
            self.cpu.regs.write(Gpr::Rsi, 4, esi);
            self.cpu.regs.write(Gpr::Rsp, 4, esp);
            self.cpu.regs.rip = eip;
            self.cpu.regs.write(Gpr::Rax, 4, result);
        }
        Ok(())
    }

    /// Deliver signals queued by CRT `raise` to their guest handlers.
    /// Deliver console control events queued by `GenerateConsoleCtrlEvent`
    /// to the handlers registered with `SetConsoleCtrlHandler`.
    fn drain_console_ctrl_events(&mut self) {
        let events = self.win32.k32.take_pending_ctrl_events();
        if events.is_empty() {
            return;
        }
        let handlers = self.win32.k32.ctrl_handlers_snapshot();
        for event in events {
            for handler in &handlers {
                let _ = self.call_guest_function(
                    *handler,
                    &[u64::from(event)],
                    self.arch,
                    1_000_000,
                );
            }
        }
    }

    fn drain_pending_crt_signals(&mut self) {
        while let Some(sig) = self.win32.crt.pending_signals.pop_front() {
            let handler = self
                .win32
                .crt
                .signal_handlers
                .get(&sig)
                .copied()
                .unwrap_or(0);
            if handler > 1 {
                let _ =
                    self.call_guest_function(handler, &[u64::from(sig)], self.arch, 1_000_000);
            }
        }
    }

    fn guest_raise_exception(
        &mut self,
        code: u64,
        flags: u64,
        nargs: u64,
        args_ptr: u64,
    ) -> Result<Option<u64>> {
        let width = self.arch.bytes() as u64;
        let address = self.cpu.regs.rip;
        let mut record = ExceptionRecord::new(code as u32, address);
        record.flags = flags as u32;
        for i in 0..nargs.min(15) {
            let at = args_ptr + i * width;
            let value = if width == 8 {
                self.cpu.mem.read_u64(at).unwrap_or(0)
            } else {
                u64::from(self.cpu.mem.read_u32(at).unwrap_or(0))
            };
            record.push_parameter(value);
        }
        if self.dispatch_guest_exception(&record, address)?.is_some() {
            return Ok(None);
        }
        // No handler claimed it: the process terminates with the code.
        self.process_exit_code = Some(code as u32);
        self.halted = true;
        Ok(Some(0))
    }

    /// `RtlCaptureContext(ContextRecord)`: fill the guest `CONTEXT`
    /// with the current register state as of the call site (Rip = the
    /// caller's return address, Rsp = stack pointer after that return
    /// address is consumed), mirroring the hardware capture.
    fn guest_rtl_capture_context(&mut self, ctx_ptr: u64) -> u64 {
        if ctx_ptr == 0 {
            return 0;
        }
        let width = self.arch.bytes();
        let sp = self.cpu.regs.read(Gpr::Rsp, width);
        if width == 8 {
            let ret = self.cpu.mem.read_u64(sp).unwrap_or(0);
            let mut w = |off: u64, regs: Gpr| {
                let _ = self
                    .cpu
                    .mem
                    .write_u64(ctx_ptr + off, self.cpu.regs.read(regs, 8));
            };
            w(0x78, Gpr::Rax);
            w(0x80, Gpr::Rcx);
            w(0x88, Gpr::Rdx);
            w(0x90, Gpr::Rbx);
            w(0xa0, Gpr::Rbp);
            w(0xa8, Gpr::Rsi);
            w(0xb0, Gpr::Rdi);
            w(0xb8, Gpr::R8);
            w(0xc0, Gpr::R9);
            w(0xc8, Gpr::R10);
            w(0xd0, Gpr::R11);
            w(0xd8, Gpr::R12);
            w(0xe0, Gpr::R13);
            w(0xe8, Gpr::R14);
            w(0xf0, Gpr::R15);
            drop(w);
            let _ = self.cpu.mem.write_u32(ctx_ptr + 0x30, 0x0010_001f); // ContextFlags = CONTEXT_FULL
            let _ = self.cpu.mem.write_u32(ctx_ptr + 0x34, 0x1f80); // MxCsr default
            let _ = self.cpu.mem.write_u64(ctx_ptr + 0x98, sp.wrapping_add(8)); // Rsp
            let _ = self.cpu.mem.write_u64(ctx_ptr + 0xf8, ret); // Rip
        } else {
            let ret = u64::from(self.cpu.mem.read_u32(sp).unwrap_or(0));
            let mut w = |off: u64, regs: Gpr| {
                let _ = self
                    .cpu
                    .mem
                    .write_u32(ctx_ptr + off, self.cpu.regs.read(regs, 4) as u32);
            };
            w(0x9c, Gpr::Rdi);
            w(0xa0, Gpr::Rsi);
            w(0xa4, Gpr::Rbx);
            w(0xa8, Gpr::Rdx);
            w(0xac, Gpr::Rcx);
            w(0xb0, Gpr::Rax);
            w(0xb4, Gpr::Rbp);
            drop(w);
            let _ = self.cpu.mem.write_u32(ctx_ptr, 0x0001_0007); // ContextFlags = CONTEXT_FULL (x86)
            let _ = self.cpu.mem.write_u32(ctx_ptr + 0xb8, ret as u32); // Eip
            let _ = self
                .cpu
                .mem
                .write_u32(ctx_ptr + 0xc4, (sp.wrapping_add(4)) as u32); // Esp
        }
        0
    }

    /// Invoke a CRT sort comparator on two guest element addresses.
    fn guest_compare(&mut self, compar: u64, a: u64, b: u64) -> Result<i32> {
        let ret = self.call_guest_function(compar, &[a, b], self.arch, 1_000_000)?;
        Ok(ret as u32 as i32)
    }

    /// Swap two `size`-byte elements of a guest array in place.
    fn guest_swap_elements(&mut self, base: u64, size: u64, i: i64, j: i64) -> Result<()> {
        if i == j {
            return Ok(());
        }
        // Element-size cap (reviewer H3): a guest-controlled size of
        // >= 2^63 panics on allocation capacity, ~GB sizes OOM the
        // host. Real qsort elements are far below 1 MiB.
        const MAX_QSORT_ELEM: u64 = 1 << 20;
        if size > MAX_QSORT_ELEM {
            return Err(NexError::Unsupported("qsort element size too large"));
        }
        let (a, b) = (
            base.wrapping_add((i as u64).wrapping_mul(size)),
            base.wrapping_add((j as u64).wrapping_mul(size)),
        );
        let mut tmp_a = vec![0u8; size as usize];
        let mut tmp_b = vec![0u8; size as usize];
        self.cpu.mem.read(a, &mut tmp_a)?;
        self.cpu.mem.read(b, &mut tmp_b)?;
        self.cpu.mem.write(a, &tmp_b)?;
        self.cpu.mem.write(b, &tmp_a)?;
        Ok(())
    }

    /// Quicksort range `[lo, hi]` (inclusive) of a guest array with a
    /// median-of-three pivot; insertion sort past a depth bound keeps
    /// host recursion finite on adversarial inputs.
    #[allow(clippy::too_many_arguments)]
    fn guest_qsort_range(
        &mut self,
        base: u64,
        size: u64,
        compar: u64,
        lo: i64,
        hi: i64,
        depth: u32,
    ) -> Result<()> {
        if hi <= lo {
            return Ok(());
        }
        if depth > 48 {
            for i in (lo + 1)..=hi {
                let mut j = i;
                while j > lo {
                    let a = base + j as u64 * size;
                    let b = base + (j - 1) as u64 * size;
                    if self.guest_compare(compar, a, b)? >= 0 {
                        break;
                    }
                    self.guest_swap_elements(base, size, j, j - 1)?;
                    j -= 1;
                }
            }
            return Ok(());
        }
        let mid = lo + (hi - lo) / 2;
        for (a, b) in [(lo, mid), (mid, hi), (lo, mid)] {
            let (pa, pb) = (base + a as u64 * size, base + b as u64 * size);
            if self.guest_compare(compar, pa, pb)? > 0 {
                self.guest_swap_elements(base, size, a, b)?;
            }
        }
        // Lomuto partition around the pivot element moved to `hi`.
        self.guest_swap_elements(base, size, mid, hi)?;
        let mut i = lo;
        for j in lo..hi {
            let (pj, ph) = (base + j as u64 * size, base + hi as u64 * size);
            if self.guest_compare(compar, pj, ph)? < 0 {
                self.guest_swap_elements(base, size, i, j)?;
                i += 1;
            }
        }
        self.guest_swap_elements(base, size, i, hi)?;
        self.guest_qsort_range(base, size, compar, lo, i - 1, depth + 1)?;
        self.guest_qsort_range(base, size, compar, i + 1, hi, depth + 1)
    }

    /// `qsort(base, num, size, compar)`: sort the guest array in place
    /// with the guest comparator; returns 0 (void in C).
    fn guest_qsort(&mut self, base: u64, num: u64, size: u64, compar: u64) -> Result<u64> {
        if base != 0 && num > 1 && size != 0 && compar != 0 {
            self.guest_qsort_range(base, size, compar, 0, num as i64 - 1, 0)?;
        }
        Ok(0)
    }

    /// `bsearch(key, base, num, size, compar)`: returns the address of
    /// the matching element, or 0 when absent.
    fn guest_bsearch(
        &mut self,
        key: u64,
        base: u64,
        num: u64,
        size: u64,
        compar: u64,
    ) -> Result<u64> {
        if base == 0 || size == 0 || compar == 0 {
            return Ok(0);
        }
        let (mut lo, mut hi) = (0i64, num as i64);
        while lo < hi {
            let tick = lo + (hi - lo) / 2;
            let elem = base + tick as u64 * size;
            let c = self.guest_compare(compar, key, elem)?;
            if c < 0 {
                hi = tick;
            } else if c > 0 {
                lo = tick + 1;
            } else {
                return Ok(elem);
            }
        }
        Ok(0)
    }

    /// Run a CRT `_initterm`/`_initterm_e` table: call every non-null
    /// guest entry in `[first, last)`.  Returns 0 on success; for the
    /// `_e` form, the byte offset of the first failing entry.
    fn guest_initterm(&mut self, first: u64, last: u64, arg: u64, e_form: bool) -> u64 {
        if last <= first || last - first > 0x10_0000 {
            return 0;
        }
        let width = self.arch.bytes() as u64;
        let mut addr = first;
        while addr < last {
            let entry = if width == 8 {
                self.cpu.mem.read_u64(addr).unwrap_or(0)
            } else {
                u64::from(self.cpu.mem.read_u32(addr).unwrap_or(0))
            };
            if entry != 0 {
                let base_arg = if e_form { arg } else { 0 };
                match self.call_guest_attach(entry, base_arg, self.arch, 10_000_000) {
                    Ok(ret) => {
                        // _initterm_e semantics: a nonzero entry result
                        // fails startup; report the byte offset.
                        if e_form && (ret as u32) != 0 {
                            return addr - first;
                        }
                    }
                    Err(_) => {
                        return if e_form { addr - first } else { 0 };
                    }
                }
            }
            addr += width;
            if addr < first {
                break;
            }
        }
        0
    }

    /// Call a guest attach routine (`DllMain` or a TLS callback) with
    /// `(hinst=base, reason=DLL_PROCESS_ATTACH, reserved=NULL)` and a
    /// sentinel return address, stepping through the session loop so API
    /// callbacks dispatch normally.  Register state is restored afterwards.
    fn call_guest_attach(
        &mut self,
        entry: u64,
        base: u64,
        arch: GuestArch,
        budget: u64,
    ) -> Result<u64> {
        let width = arch.bytes();
        let saved_rip = self.cpu.regs.rip;
        // A faulted attach routine may leave its SEH frame installed on
        // this stack; restore the chain head so later modules do not
        // walk into stale frames at reused stack addresses.
        let saved_seh_head = self.seh_chain_head().unwrap_or(0);
        let sp = self.cpu.regs.read(Gpr::Rsp, width);
        if width == 8 {
            // 32 bytes of shadow space + return address, 16-byte aligned.
            let frame = sp.wrapping_sub(0x28) & !0xf_u64;
            self.cpu.mem.write_u64(frame, TLS_SENTINEL)?;
            self.cpu.regs.write(Gpr::Rsp, width, frame);
            self.cpu.regs.write(Gpr::Rcx, width, base);
            self.cpu.regs.write(Gpr::Rdx, width, 1);
            self.cpu.regs.write(Gpr::R8, width, 0);
        } else {
            let frame = sp.wrapping_sub(16);
            self.cpu.mem.write_u32(frame, TLS_SENTINEL as u32)?;
            self.cpu.mem.write_u32(frame + 4, base as u32)?;
            self.cpu.mem.write_u32(frame + 8, 1)?;
            self.cpu.mem.write_u32(frame + 12, 0)?;
            self.cpu.regs.write(Gpr::Rsp, width, frame);
        }
        self.cpu.regs.rip = entry;
        let mut result: Result<u64> = Ok(0);
        for _ in 0..budget {
            if self.halted || self.cpu.regs.rip == TLS_SENTINEL {
                break;
            }
            match self.step() {
                Ok(_) => {}
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        if result.is_ok() && self.cpu.regs.rip != TLS_SENTINEL && !self.halted {
            result = Err(NexError::Other(format!(
                "guest attach call {entry:#x} did not return within budget"
            )));
        }
        let ret = self.cpu.regs.read(Gpr::Rax, width);
        let _ = self.set_seh_chain_head(saved_seh_head);
        self.cpu.regs.rip = saved_rip;
        self.cpu.regs.write(Gpr::Rsp, width, sp);
        self.halted = false;
        match result {
            Ok(_) => Ok(ret),
            Err(e) => Err(e),
        }
    }

    /// Call a guest function with integer arguments and a sentinel return
    /// address, stepping through the session loop so API callbacks dispatch
    /// normally. Register state is restored afterwards.
    fn call_guest_function(
        &mut self,
        entry: u64,
        args: &[u64],
        arch: GuestArch,
        budget: u64,
    ) -> Result<u64> {
        let width = arch.bytes();
        let saved_rip = self.cpu.regs.rip;
        let saved_seh_head = self.seh_chain_head().unwrap_or(0);
        let sp = self.cpu.regs.read(Gpr::Rsp, width);
        if width == 8 {
            let extra = args.len().saturating_sub(4) as u64;
            let frame = sp.wrapping_sub(0x28 + extra * 8) & !0xf_u64;
            self.cpu.mem.write_u64(frame, TLS_SENTINEL)?;
            for (i, value) in args.iter().enumerate() {
                if i < 4 {
                    let reg = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9][i];
                    self.cpu.regs.write(reg, width, *value);
                } else {
                    self.cpu
                        .mem
                        .write_u64(frame + 0x28 + (i as u64 - 4) * 8, *value)?;
                }
            }
            self.cpu.regs.write(Gpr::Rsp, width, frame);
        } else {
            let frame = sp.wrapping_sub(4 * (args.len() as u64 + 1));
            self.cpu.mem.write_u32(frame, TLS_SENTINEL as u32)?;
            for (i, value) in args.iter().enumerate() {
                self.cpu
                    .mem
                    .write_u32(frame + 4 + 4 * i as u64, *value as u32)?;
            }
            self.cpu.regs.write(Gpr::Rsp, width, frame);
        }
        self.cpu.regs.rip = entry;
        let mut result: Result<u64> = Ok(0);
        for _ in 0..budget {
            if self.halted || self.cpu.regs.rip == TLS_SENTINEL {
                break;
            }
            match self.step() {
                Ok(_) => {}
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        if result.is_ok() && self.cpu.regs.rip != TLS_SENTINEL && !self.halted {
            result = Err(NexError::Other(format!(
                "guest call {entry:#x} did not return within budget"
            )));
        }
        let ret = self.cpu.regs.read(Gpr::Rax, width);
        let _ = self.set_seh_chain_head(saved_seh_head);
        self.cpu.regs.rip = saved_rip;
        self.cpu.regs.write(Gpr::Rsp, width, sp);
        self.halted = false;
        result.map(|_| ret)
    }

    /// `SendMessage`: invoke the window procedure of `hwnd` with four
    /// arguments and return its result.
    fn guest_send_message(&mut self, hwnd: u64, msg: u64, wparam: u64, lparam: u64) -> Result<u64> {
        let wndproc = self.win32.user32.wndproc(hwnd);
        if wndproc == 0 {
            return Ok(0);
        }
        self.call_guest_function(
            wndproc,
            &[hwnd, msg, wparam, lparam],
            self.arch,
            10_000_000,
        )
    }

    /// `DialogBoxParam`: create a dialog, run its procedure with
    /// `WM_INITDIALOG`, then pump queued messages into the procedure until
    /// `EndDialog` records a result (bounded, since the procedure may never
    /// close it). Returns the dialog result.
    fn guest_dialog_box(&mut self, parent: u64, proc: u64, init: u64) -> Result<u64> {
        if proc == 0 {
            return Ok(0);
        }
        let hwnd = self.win32.user32.create_dialog(parent);
        let _ = self.call_guest_function(proc, &[hwnd, 0x0110, 0, init], self.arch, 10_000_000)?;
        for _ in 0..1000 {
            if let Some(result) = self.win32.user32.take_dialog_result(hwnd) {
                return Ok(result);
            }
            let Some(message) = self.win32.user32.pop_message() else {
                break;
            };
            let _ = self.call_guest_function(
                proc,
                &[hwnd, u64::from(message.message), message.wparam, message.lparam],
                self.arch,
                10_000_000,
            )?;
        }
        Ok(self.win32.user32.take_dialog_result(hwnd).unwrap_or(0))
    }

    /// Feed the queued `ID3D11DeviceContext` command tokens into the D3D11
    /// translator and execute the resulting graphics commands.
    ///
    /// The COM layer queues a full token stream per draw (input layout,
    /// buffer bindings, topology, shader/state snapshot and the inline vertex
    /// data), so one translator instance per drain sees a self-contained
    /// stream regardless of when the state was set. Tokens the CPU backend
    /// cannot route (non-triangle topologies, anisotropic samplers, ...) are
    /// logged and skipped instead of failing the whole frame.
    ///
    /// Before the stream is translated, guest textures and constant buffers
    /// are mirrored into the engine's texture arena and managed resource
    /// store. Viewport and scissor tokens are forwarded (so 2D/clear routing
    /// and state tracking see them), but every draw is preceded by a
    /// full-surface viewport and a scissor-off token: the CPU backend only
    /// projects 3D draws into the full-surface viewport, so a game viewport or
    /// scissor must not reject the draw.
    fn drain_d3d11_state(&mut self) {
        self.sync_d3d11_textures();
        self.sync_d3d11_constant_buffers();
        let tokens = self.win32.com.take_tokens();
        if tokens.is_empty() {
            return;
        }
        let (surface_width, surface_height) = self.surface().size();
        let (surface_width, surface_height) = (surface_width.max(1), surface_height.max(1));
        let mut translator = nexarch_graphics::d3d11::D3d11Translator::with_surface_size(
            surface_width,
            surface_height,
        );
        let mut commands = Vec::new();
        let default_viewport = vec![
            0,
            0,
            surface_width,
            surface_height,
            0f32.to_bits(),
            1f32.to_bits(),
        ];
        for (op, mut words) in tokens {
            if matches!(
                op,
                nexarch_graphics::d3d11::OP_DRAW_PRIMITIVE | nexarch_graphics::d3d11::OP_DRAW_INDEXED
            ) {
                for (reset_op, reset_words) in [
                    (
                        nexarch_graphics::d3d11::OP_SET_VIEWPORT,
                        default_viewport.clone(),
                    ),
                    (nexarch_graphics::d3d11::OP_SET_SCISSOR_OFF, Vec::new()),
                ] {
                    match translator.translate(reset_op, &reset_words) {
                        Ok(Some(command)) => commands.push(command),
                        Ok(None) => {}
                        Err(error) => self.logger.log(
                            Level::Debug,
                            "d3d11",
                            &format!("draw reset {reset_op:#x} skipped: {error}"),
                        ),
                    }
                }
            }
            if op == nexarch_graphics::d3d11::OP_SET_SHADER_RESOURCE && words.len() >= 3 {
                let view = u64::from(words[1]) | (u64::from(words[2]) << 32);
                if let Some(texture) = self.win32.com.texture_object_for(view) {
                    if let Some((_, engine)) = self.d3d11_textures.get(&texture) {
                        words[1] = *engine as u32;
                        words[2] = (*engine >> 32) as u32;
                    }
                }
            }
            if op == nexarch_graphics::d3d11::OP_SET_RENDER_TARGETS && words.len() >= 2 {
                self.d3d11_current_rtv =
                    u64::from(words[0]) | u64::from(words[1]) << 32;
            }
            match translator.translate(op, &words) {
                Ok(Some(command)) => commands.push(command),
                Ok(None) => {}
                Err(error) => self.logger.log(
                    Level::Debug,
                    "d3d11",
                    &format!("token {op:#x} skipped: {error}"),
                ),
            }
        }
        for command in commands {
            let command = self.resolve_d3d11_texture(command);
            if let Err(error) = self.draw(command) {
                self.logger
                    .log(Level::Warn, "d3d11", &format!("draw skipped: {error}"));
            }
        }
    }

    /// Upload new or changed guest 2D textures into the engine texture arena.
    /// Only 32-bit RGBA/BGRA base levels are mirrored; other formats keep the
    /// guest-side data and draws referencing them stay untextured.
    /// After Present, copy the presented surface into the bound
    /// render-target texture (RGBA8/BGRA8, size-matched) so guests that
    /// render to texture and read it back observe the rendered pixels.
    fn d3d11_rt_copy_back(&mut self) {
        let rtv = self.d3d11_current_rtv;
        if rtv == 0 {
            return;
        }
        let Some((resource, data, tw, th, format)) = self.win32.com.render_target_texture(rtv)
        else {
            return;
        };
        if data == 0 || (format != 28 && format != 87) {
            return;
        }
        let (sw, sh) = self.surface().size();
        if sw != tw || sh != th {
            return;
        }
        let Ok(mut buffer) = self.surface_mut().lock() else {
            return;
        };
        let surface_format = buffer.format;
        let stride = buffer.stride;
        let width = buffer.width;
        let height = buffer.height;
        // SAFETY: the buffer is locked; bytes are copied out before unlock.
        let bytes: Vec<u8> = unsafe { buffer.as_bytes_mut() }.to_vec();
        let _ = self
            .surface_mut()
            .unlock_and_post(gfx_core::Rect::EMPTY);
        let bpp = surface_format.bytes_per_pixel();
        let mut out = vec![0u8; (sw as usize) * (sh as usize) * 4];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = y * stride + x * bpp;
                if off + bpp > bytes.len() {
                    return;
                }
                let (r, g, b, a): (u8, u8, u8, u8) = match surface_format {
                    gfx_core::SurfaceFormat::Rgba8888 => {
                        (bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3])
                    }
                    gfx_core::SurfaceFormat::Rgb565 => {
                        let value = u16::from_le_bytes([bytes[off], bytes[off + 1]]);
                        (
                            (((value >> 11) & 0x1f) * 255 / 31) as u8,
                            (((value >> 5) & 0x3f) * 255 / 63) as u8,
                            ((value & 0x1f) * 255 / 31) as u8,
                            255,
                        )
                    }
                };
                let pixel = if format == 28 {
                    [r, g, b, a]
                } else {
                    [b, g, r, a]
                };
                let dofs = (y * width as usize + x) * 4;
                out[dofs..dofs + 4].copy_from_slice(&pixel);
            }
        }
        if self.win32.memory.write(data, &out).is_ok() {
            let version = self.win32.com.bump_resource_version(resource);
            if let Some(entry) = self.d3d11_textures.get_mut(&resource) {
                entry.0 = version;
            }
        }
    }

    fn sync_d3d11_textures(&mut self) {
        for upload in self.win32.com.texture_uploads() {
            if upload.version == 0 || upload.width == 0 || upload.height == 0 || upload.data == 0 {
                continue;
            }
            let known = self.d3d11_textures.get(&upload.object).copied();
            if known.is_some_and(|(version, _)| version == upload.version) {
                continue;
            }
            let size = u64::from(upload.width) * u64::from(upload.height) * 4;
            if size == 0 || size > 64 * 1024 * 1024 {
                continue;
            }
            let mut bytes = vec![0u8; size as usize];
            if self.win32.memory.read(upload.data, &mut bytes).is_err() {
                continue;
            }
            if !guest_texels_to_rgba(upload.format, &mut bytes) {
                continue;
            }
            match known {
                Some((_, raw)) => {
                    if self
                        .graphics
                        .update_texture_rgba8(raw, upload.width, upload.height, &bytes)
                        .is_ok()
                    {
                        if let Some(entry) = self.d3d11_textures.get_mut(&upload.object) {
                            entry.0 = upload.version;
                        }
                    }
                }
                None => {
                    if let Ok(raw) = self
                        .graphics
                        .create_texture_rgba8(upload.width, upload.height, &bytes)
                    {
                        self.d3d11_textures
                            .insert(upload.object, (upload.version, raw));
                    }
                }
            }
        }
    }

    /// Mirror bound VS/PS/GS constant buffers into the managed resource
    /// store's constant-buffer binding state. The CPU shader path does not
    /// evaluate DXBC constant registers yet, so this is the consumer the
    /// backend exposes: the data is uploaded with the same slot numbering the
    /// guest bound.
    fn sync_d3d11_constant_buffers(&mut self) {
        for upload in self.win32.com.constant_buffer_uploads() {
            if upload.version == 0 || upload.size == 0 || upload.data == 0 {
                continue;
            }
            let key = (upload.stage, upload.slot);
            if self.d3d11_constant_versions.get(&key) == Some(&upload.version) {
                continue;
            }
            let size = upload.size as usize;
            if size > 1 << 20 {
                continue;
            }
            let mut bytes = vec![0u8; size];
            if self.win32.memory.read(upload.data, &mut bytes).is_err() {
                continue;
            }
            // D3D11 constant buffers are 16-byte aligned rows.
            let padded = size.div_ceil(16) * 16;
            bytes.resize(padded, 0);
            // Pixel-shader constant evaluation (uniform approximation):
            // the rasterizer tint is the component-wise product of every
            // CB0 vec4 the bound pixel shader(s) read (identity when none
            // do, which also clears a stale tint on rebinding).
            if upload.stage == 1 && upload.slot == 0 {
                let mut tint = [1.0f32; 4];
                for index in self.win32.com.pixel_shader_cb0_indices() {
                    let base = index as usize * 16;
                    if base + 16 <= bytes.len() {
                        for (component, word) in tint.iter_mut().enumerate() {
                            *word *= f32::from_le_bytes(
                                bytes[base + component * 4..base + component * 4 + 4]
                                    .try_into()
                                    .unwrap(),
                            );
                        }
                    }
                }
                self.graphics.set_cb_tint(tint);
            }
            match self.d3d11_constant_buffers.get(&key).copied() {
                Some(handle) => {
                    if self
                        .graphics
                        .resources_mut()
                        .update_buffer(handle, 0, &bytes)
                        .is_err()
                    {
                        continue;
                    }
                }
                None => {
                    let Ok(handle) = self.graphics.resources_mut().create_constant_buffer(
                        &bytes,
                        nexarch_graphics::BufferUsage::Default,
                    ) else {
                        continue;
                    };
                    let _ = self
                        .graphics
                        .resources_mut()
                        .bind_constant_buffer(upload.slot, handle);
                    self.d3d11_constant_buffers.insert(key, handle);
                }
            }
            self.d3d11_constant_versions.insert(key, upload.version);
        }
    }

    /// Point a draw's texture handle at the engine texture mirroring the guest
    /// resource (unknown handles are left for the device to degrade).
    fn resolve_d3d11_texture(&self, mut command: D3DCommand) -> D3DCommand {
        if let D3DCommand::DrawTriangles { texture, .. } = &mut command {
            if let Some(handle) = texture {
                if let Some(object) = self.win32.com.texture_object_for(*handle) {
                    if let Some((_, engine)) = self.d3d11_textures.get(&object) {
                        *handle = *engine;
                    }
                }
            }
        }
        command
    }

    /// `EnumWindows`: call `callback(hwnd, lparam)` for every live window
    /// until the callback returns 0.
    fn guest_enum_windows(&mut self, callback: u64, lparam: u64) -> Result<u64> {
        if callback == 0 {
            return Ok(0);
        }
        for hwnd in self.win32.user32.handles() {
            let ret = self.call_guest_function(callback, &[hwnd, lparam], self.arch, 10_000_000)?;
            if ret == 0 {
                break;
            }
        }
        Ok(1)
    }

    /// `DispatchMessage`: read a guest `MSG` and send it to its window.
    /// `GetMessage`: blocking fetch from the user32 queue.
    ///
    /// When the queue holds no matching message, a scheduler-managed guest
    /// thread is parked until a message is posted
    /// ([`SchedulingRequest::MessageQueued`] wakes it) and receives
    /// `WM_NULL`, so its loop iterates again once the real message arrives.
    /// The main executor thread is not part of the CPU scheduler and cannot
    /// be parked; for it the idle `WM_QUIT` behaviour is kept so a
    /// single-threaded loop still terminates.
    /// Read a whole guest file through the Win32 file API (sandboxed).
    fn guest_read_whole_file(&mut self, guest_path: &str) -> Option<Vec<u8>> {
        let path_ptr = self
            .win32
            .memory
            .allocate((guest_path.len() + 1) as u64, nexarch_common::Protect::ReadWrite)
            .ok()?;
        let mut path_bytes = guest_path.as_bytes().to_vec();
        path_bytes.push(0);
        let _ = self.win32.memory.write(path_ptr, &path_bytes);
        let handle = self.win32.call(
            nexarch_windows::ApiFn::CreateFileA,
            &[path_ptr, 0x8000_0000, 3, 0, 3, 0x80, 0],
        );
        if handle == 0 || handle == u64::MAX {
            let _ = self.win32.memory.free(path_ptr);
            return None;
        }
        let size_ptr = self
            .win32
            .memory
            .allocate(8, nexarch_common::Protect::ReadWrite)
            .ok()?;
        let ok = self
            .win32
            .call(nexarch_windows::ApiFn::GetFileSizeEx, &[handle, size_ptr]);
        let size = self.win32.memory.read_u64(size_ptr).unwrap_or(0);
        let mut bytes = None;
        if ok != 0 && size > 0 && size <= 256 * 1024 * 1024 {
            if let Ok(buffer) = self
                .win32
                .memory
                .allocate(size, nexarch_common::Protect::ReadWrite)
            {
                let read_ptr = self
                    .win32
                    .memory
                    .allocate(8, nexarch_common::Protect::ReadWrite)
                    .unwrap_or(0);
                let read_ok = self.win32.call(
                    nexarch_windows::ApiFn::ReadFile,
                    &[handle, buffer, size, read_ptr, 0],
                );
                let read = self.win32.memory.read_u64(read_ptr).unwrap_or(0);
                if read_ok != 0 && read == size {
                    let mut data = vec![0u8; size as usize];
                    if self.win32.memory.read(buffer, &mut data).is_ok() {
                        bytes = Some(data);
                    }
                }
                let _ = self.win32.memory.free(buffer);
                if read_ptr != 0 {
                    let _ = self.win32.memory.free(read_ptr);
                }
            }
        }
        let _ = self.win32.call(nexarch_windows::ApiFn::CloseHandle, &[handle]);
        let _ = self.win32.memory.free(size_ptr);
        let _ = self.win32.memory.free(path_ptr);
        bytes
    }

    /// Execute a child PE in a bounded sub-session (its own architecture,
    /// so cross-arch children run too) sharing this session's sandbox.
    /// Returns the exit code when the child finished within the budget.
    fn run_child_process(
        &self,
        bytes: &[u8],
        arch: GuestArch,
        exe_path: &str,
        cmdline: Option<&str>,
    ) -> Option<u32> {
        let (width, height) = self.surface().size();
        let mut config = SessionConfig::default();
        config.arch = arch;
        config.width = width.max(64);
        config.height = height.max(64);
        let surface = gfx_tools::HeapSurface::new(
            config.width,
            config.height,
            gfx_core::SurfaceFormat::Rgba8888,
        );
        let mut sub = NexArch::new(surface, &config).ok()?;
        sub.win32
            .set_sandbox_policy(self.win32.sandbox_policy().clone());
        let _ = sub
            .win32
            .set_current_directory_str(self.win32.current_directory());
        let exe_name = exe_path.rsplit(['\\', '/']).next().unwrap_or(exe_path);
        sub.load(exe_name, bytes).ok()?;
        if let Some(cmd) = cmdline {
            let _ = sub.win32.set_command_line(cmd);
        }
        match sub.run_steps(20_000_000) {
            Ok(_) => sub.win32.exit_code(),
            Err(_) => Some(1),
        }
    }

    /// `CreateProcessA/W` interception: register the child as usual, then
    /// actually execute it in a sub-session (bounded). Children that do
    /// not finish within the budget stay registered as running.
    fn guest_create_process(
        &mut self,
        module: &str,
        name: &str,
        args: &[u64],
    ) -> Option<u64> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static CHILD_EXEC_DEPTH: AtomicU32 = AtomicU32::new(0);
        if CHILD_EXEC_DEPTH.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let wide = name.to_ascii_lowercase().ends_with('w');
        let app_name = if args.get(0).copied().unwrap_or(0) != 0 {
            self.read_guest_cstring(args.get(0).copied().unwrap_or(0), wide)
        } else {
            None
        };
        let cmdline = if args.get(1).copied().unwrap_or(0) != 0 {
            self.read_guest_cstring(args.get(1).copied().unwrap_or(0), wide)
        } else {
            None
        };
        let exe_path = app_name.or_else(|| {
            cmdline.as_deref().and_then(|cmd| {
                let trimmed = cmd.trim_start();
                if let Some(rest) = trimmed.strip_prefix('"') {
                    rest.split('"').next().map(str::to_owned)
                } else {
                    trimmed.split_whitespace().next().map(str::to_owned)
                }
            })
        })?;
        if exe_path.is_empty() {
            return None;
        }
        let bytes = self.guest_read_whole_file(&exe_path)?;
        let image = nexarch_loader::PeImage::parse(&bytes).ok()?;
        let arch = image.arch;
        let result = self.win32.dispatch(module, name, args).unwrap_or(0);
        if result == 0 {
            return Some(0);
        }
        let proc_info = args.get(9).copied().unwrap_or(0);
        let h_process = if proc_info == 0 {
            0
        } else if self.arch.bytes() == 8 {
            self.cpu.mem.read_u64(proc_info).unwrap_or(0)
        } else {
            u64::from(self.cpu.mem.read_u32(proc_info).unwrap_or(0))
        };
        CHILD_EXEC_DEPTH.fetch_add(1, Ordering::SeqCst);
        let outcome = self.run_child_process(&bytes, arch, &exe_path, cmdline.as_deref());
        CHILD_EXEC_DEPTH.fetch_sub(1, Ordering::SeqCst);
        if let (Some(code), true) = (outcome, h_process != 0) {
            let _ = self.win32.call(
                nexarch_windows::ApiFn::TerminateProcess,
                &[h_process, u64::from(code)],
            );
        }
        Some(result)
    }

    /// Execute every queued user APC for `wid`; returns true if any ran.
    fn drain_apcs_for(&mut self, wid: u32) -> bool {
        let Some(mut queue) = self.apc_queues.remove(&wid) else {
            return false;
        };
        let mut ran = false;
        while let Some((function, param)) = queue.pop_front() {
            if function != 0 {
                let _ = self.call_guest_function(function, &[param], self.arch, 1_000_000);
                ran = true;
            }
        }
        !queue.is_empty() || ran
    }

    /// Poll kernel timers/threadpool/queues and run due guest callbacks,
    /// then service the session-level waiter registries. Called after
    /// every API dispatch (next to the signal/ctrl-event drains).
    /// Drain queued D3D12 commands (recorded by command lists / flushed
    /// by `ExecuteCommandLists`) into the graphics device.
    fn drain_d3d12_commands(&mut self) {
        let commands = self.win32.d3d12.take_commands();
        for command in commands {
            let _ = self.graphics.execute(command);
        }
    }

    fn drain_kernel_callbacks(&mut self) {
        let due = nexarch_windows::k32extra::poll_kernel_callbacks(&mut self.win32);
        for callback in due {
            if callback.function != 0 {
                let _ = self.call_guest_function(
                    callback.function,
                    &callback.args,
                    self.arch,
                    1_000_000,
                );
            }
        }
        self.drain_registered_waits();
        self.drain_wait_on_address();
        self.drain_iocp_waiters();
        self.drain_console_waiters();
    }

    fn drain_registered_waits(&mut self) {
        let mut index = 0;
        while index < self.registered_waits.len() {
            let (handle, callback, param, manual, prev, deadline, active) = {
                let reg = &self.registered_waits[index];
                (
                    reg.handle,
                    reg.callback,
                    reg.param,
                    reg.manual_reset,
                    reg.prev_signaled,
                    reg.deadline_ms,
                    reg.active,
                )
            };
            if active {
                let timed_out = deadline.is_some_and(|d| self.guest_time_ms >= d);
                let signaled = self.win32.handle_signaled(handle).unwrap_or(false);
                if timed_out {
                    if index < self.registered_waits.len() {
                        self.registered_waits[index].active = false;
                    }
                    let _ = self.call_guest_function(callback, &[param, 1], self.arch, 1_000_000);
                } else if signaled && !prev {
                    // Consume BEFORE firing the callback (reviewer H2):
                    // the callback re-enters this drain via the call_api
                    // tail; the wait must already reflect the firing or
                    // nested drains re-fire it unboundedly. Bounds-check
                    // every indexed write: callbacks may unregister waits
                    // and shrink the vec under us.
                    if manual {
                        if index < self.registered_waits.len() {
                            self.registered_waits[index].prev_signaled = true;
                        }
                    } else {
                        self.win32.consume_auto_reset(handle);
                        if index < self.registered_waits.len() {
                            self.registered_waits[index].prev_signaled = false;
                        }
                    }
                    let _ = self.call_guest_function(callback, &[param, 0], self.arch, 1_000_000);
                } else if index < self.registered_waits.len() {
                    self.registered_waits[index].prev_signaled = signaled;
                }
            }
            index += 1;
        }
    }

    fn drain_wait_on_address(&mut self) {
        let mut awake: Vec<u32> = Vec::new();
        let now = self.guest_time_ms;
        self.wait_on_address_waiters.retain(|waiter| {
            let mut current = [0u8; 8];
            let changed = self.cpu.mem.read(waiter.addr, &mut current[..waiter.size]).is_ok()
                && current[..waiter.size] != waiter.expected[..waiter.size];
            let expired = waiter.deadline_ms.is_some_and(|d| now >= d);
            if changed || expired {
                awake.push(waiter.wid);
                false
            } else {
                true
            }
        });
        for wid in awake {
            if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                let _ = self.threads.unblock(cid);
            }
        }
    }

    fn drain_iocp_waiters(&mut self) {
        let iocps: Vec<u64> = self.iocp_waiters.keys().copied().collect();
        for iocp in iocps {
            let mut available = self.win32.k32.iocp_len(iocp);
            if available == 0 {
                continue;
            }
            let waiters = self
                .iocp_waiters
                .entry(iocp)
                .or_default()
                .iter()
                .rev()
                .take(available)
                .copied()
                .collect::<Vec<u32>>();
            available = 0;
            let _ = available;
            for wid in waiters {
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    let _ = self.threads.unblock(cid);
                }
                if let Some(list) = self.iocp_waiters.get_mut(&iocp) {
                    list.retain(|w| *w != wid);
                }
            }
        }
    }

    fn drain_console_waiters(&mut self) {
        if self.win32.k32.console_input_len() == 0 || self.console_waiters.is_empty() {
            return;
        }
        for wid in std::mem::take(&mut self.console_waiters) {
            if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                let _ = self.threads.unblock(cid);
            }
        }
    }

    /// Guest module list for psapi enumeration: (name, path, base, size, entry).
    fn guest_module_list(&self) -> Vec<(String, String, u64, u64, u64)> {
        self.loader
            .modules
            .iter()
            .filter(|m| !m.is_native)
            .map(|m| {
                (
                    m.name.clone(),
                    m.path.clone(),
                    m.base,
                    m.size,
                    m.entry_point,
                )
            })
            .collect()
    }

    /// Write a wide guest string truncated to `max_chars` units (incl. NUL
    /// space); returns chars copied excluding the NUL.
    fn write_wide_guest(&mut self, buffer: u64, text: &str, max_chars: usize) -> u64 {
        if buffer == 0 || max_chars == 0 {
            return 0;
        }
        let mut copied = 0u64;
        for unit in text.encode_utf16().take(max_chars - 1) {
            let _ = self.cpu.mem.write_u16(buffer + copied * 2, unit);
            copied += 1;
        }
        let _ = self.cpu.mem.write_u16(buffer + copied * 2, 0);
        copied
    }

    /// Windows thread id for a thread handle (session helper).
    fn win_thread_id_for_handle(&self, handle: u64) -> Option<u32> {
        match self.win32.handles.get(handle) {
            Some(nexarch_windows::KernelObject::Thread { id, .. }) => Some(*id),
            _ => None,
        }
    }

    /// `GetThreadContext` / `SetThreadContext` core: copy the main
    /// integer registers (+ RIP/RSP/RBP/EFlags) between the mapped CPU
    /// thread context and the guest `CONTEXT` block.
    fn guest_thread_context(&mut self, handle: u64, ctx_ptr: u64, set: bool) -> u64 {
        let Some(wid) = self.win_thread_id_for_handle(handle) else {
            self.win32.last_error = 6;
            return 0;
        };
        let Some(cid) = self.win_cpu_threads.get(&wid).copied() else {
            self.win32.last_error = 6;
            return 0;
        };
        if ctx_ptr == 0 {
            self.win32.last_error = 87;
            return 0;
        }
        let x64 = self.arch == nexarch_common::GuestArch::X64;
        let width = self.arch.bytes();
        let thread = self.threads.thread(cid);
        if thread.is_none() {
            self.win32.last_error = 6;
            return 0;
        }
        if x64 {
            // CONTEXT (x64): flags @48, Rax @120 ... Rip @248.
            let total = 1232u64;
            let fields: [(u64, Gpr); 12] = [
                (120, Gpr::Rax),
                (128, Gpr::Rcx),
                (136, Gpr::Rdx),
                (144, Gpr::Rbx),
                (152, Gpr::Rsp),
                (160, Gpr::Rbp),
                (168, Gpr::Rsi),
                (176, Gpr::Rdi),
                (184, Gpr::R8),
                (192, Gpr::R9),
                (200, Gpr::R10),
                (208, Gpr::R11),
            ];
            if !set {
                let _ = self.cpu.mem.write(ctx_ptr, &vec![0u8; total as usize]);
                let _ = self.cpu.mem.write_u32(ctx_ptr + 48, 0x0010_001F);
                let regs = &self.threads.thread(cid).expect("checked").regs;
                for (offset, reg) in fields {
                    let _ = self
                        .cpu
                        .mem
                        .write_u64(ctx_ptr + offset, regs.read(reg, width));
                }
                let _ = self.cpu.mem.write_u64(ctx_ptr + 248, regs.rip);
                let _ = self
                    .cpu
                    .mem
                    .write_u32(ctx_ptr + 68, regs.flags as u32);
            } else {
                if self.threads.thread(cid).expect("checked").state
                    != GuestThreadState::Suspended
                {
                    self.win32.last_error = 87;
                    return 0;
                }
                let thread = self.threads.thread_mut(cid).expect("checked");
                for (offset, reg) in fields {
                    let value = self.cpu.mem.read_u64(ctx_ptr + offset).unwrap_or(0);
                    thread.regs.write(reg, width, value);
                }
                thread.regs.rip = self.cpu.mem.read_u64(ctx_ptr + 248).unwrap_or(0);
                thread.regs.flags =
                    u64::from(self.cpu.mem.read_u32(ctx_ptr + 68).unwrap_or(0));
            }
        } else {
            // CONTEXT (x86): flags @0, Edi @156 ... Esp @196.
            let total = 716u64;
            let fields: [(u64, Gpr); 8] = [
                (156, Gpr::Rdi),
                (160, Gpr::Rsi),
                (164, Gpr::Rbx),
                (168, Gpr::Rdx),
                (172, Gpr::Rcx),
                (176, Gpr::Rax),
                (180, Gpr::Rbp),
                (196, Gpr::Rsp),
            ];
            if !set {
                let _ = self.cpu.mem.write(ctx_ptr, &vec![0u8; total as usize]);
                let _ = self.cpu.mem.write_u32(ctx_ptr, 0x0001_0007);
                let regs = &self.threads.thread(cid).expect("checked").regs;
                for (offset, reg) in fields {
                    let _ = self
                        .cpu
                        .mem
                        .write_u32(ctx_ptr + offset, regs.read(reg, width) as u32);
                }
                let _ = self
                    .cpu
                    .mem
                    .write_u32(ctx_ptr + 184, regs.rip as u32);
                let _ = self
                    .cpu
                    .mem
                    .write_u32(ctx_ptr + 192, regs.flags as u32);
            } else {
                if self.threads.thread(cid).expect("checked").state
                    != GuestThreadState::Suspended
                {
                    self.win32.last_error = 87;
                    return 0;
                }
                let thread = self.threads.thread_mut(cid).expect("checked");
                for (offset, reg) in fields {
                    let value = u64::from(self.cpu.mem.read_u32(ctx_ptr + offset).unwrap_or(0));
                    thread.regs.write(reg, width, value);
                }
                thread.regs.rip =
                    u64::from(self.cpu.mem.read_u32(ctx_ptr + 184).unwrap_or(0));
                thread.regs.flags =
                    u64::from(self.cpu.mem.read_u32(ctx_ptr + 192).unwrap_or(0));
            }
        }
        self.win32.last_error = 0;
        1
    }

    /// Module base for resource enumeration (0 = the loaded image that
    /// actually carries a resource directory).
    fn resource_enum_module(&self, module: u64) -> u64 {
        if module != 0 {
            return module;
        }
        for loaded in &self.loader.modules {
            if self.win32.pe_data_directory(loaded.base, 2).is_some() {
                return loaded.base;
            }
        }
        0
    }

    /// Resource type/name argument: integer id or guest string.
    fn resource_want_guest(&self, ptr: u64, wide: bool) -> (Option<u32>, Option<String>) {
        if ptr == 0 {
            (None, None)
        } else if ptr >> 16 == 0 {
            (Some(ptr as u32 & 0xffff), None)
        } else {
            (None, self.read_guest_cstring(ptr, wide))
        }
    }

    fn guest_get_message(&mut self, args: &[u64]) -> u64 {
        let msg_ptr = args.first().copied().unwrap_or(0);
        let hwnd = args.get(1).copied().unwrap_or(0);
        let filter_min = args.get(2).copied().unwrap_or(0) as u32;
        let filter_max = args.get(3).copied().unwrap_or(0) as u32;
        if let Some(message) = self
            .win32
            .user32
            .fetch_message(hwnd, filter_min, filter_max)
        {
            nexarch_windows::user32::write_message(&mut self.win32, msg_ptr, &message);
            // GetMessage returns 0 when it retrieves WM_QUIT.
            return if message.message == nexarch_windows::user32::WM_QUIT {
                0
            } else {
                1
            };
        }
        let wid = self.win32.threads.current_id();
        if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
            nexarch_windows::user32::write_message(
                &mut self.win32,
                msg_ptr,
                &nexarch_windows::user32::Message {
                    hwnd: 0,
                    message: nexarch_windows::user32::WM_NULL,
                    wparam: 0,
                    lparam: 0,
                },
            );
            self.message_waiters.insert(wid);
            let _ = self.threads.request_block(cid);
            1
        } else {
            nexarch_windows::user32::write_message(
                &mut self.win32,
                msg_ptr,
                &nexarch_windows::user32::Message {
                    hwnd: 0,
                    message: nexarch_windows::user32::WM_QUIT,
                    wparam: 0,
                    lparam: 0,
                },
            );
            0
        }
    }

    fn guest_dispatch_message(&mut self, msg_ptr: u64) -> Result<u64> {
        if msg_ptr == 0 {
            return Ok(0);
        }
        let width = self.arch.bytes() as u64;
        let (hwnd, message, wparam, lparam) = if width == 8 {
            (
                self.cpu.mem.read_u64(msg_ptr)?,
                u64::from(self.cpu.mem.read_u32(msg_ptr + 8)?),
                self.cpu.mem.read_u64(msg_ptr + 16)?,
                self.cpu.mem.read_u64(msg_ptr + 24)?,
            )
        } else {
            (
                u64::from(self.cpu.mem.read_u32(msg_ptr)?),
                u64::from(self.cpu.mem.read_u32(msg_ptr + 4)?),
                u64::from(self.cpu.mem.read_u32(msg_ptr + 8)?),
                u64::from(self.cpu.mem.read_u32(msg_ptr + 12)?),
            )
        };
        self.guest_send_message(hwnd, message, wparam, lparam)
    }

    /// Phase 9: prepare the loader for a Cocos2d-x game directory
    /// (records the load plan; puts the directory on the DLL search
    /// path so the bundled guest `libcocos2d.dll` is found, while
    /// `opengl32.dll`/`glew32.dll` resolve to CPU thunks).
    pub fn prepare_cocos_game(&mut self, game_dir: &Path) -> CocosLoadPlan {
        let plan = self.loader.prepare_cocos_game(game_dir);
        // Guest `C:\` is the game installation directory inside the sandbox.
        self.win32
            .add_sandbox_root(nexarch_windows::SandboxRoot::new(
                "C:\\",
                game_dir.to_path_buf(),
            ));
        plan
    }

    /// Phase 9: load a `Game.exe`-style entry PE from a Cocos game
    /// directory (the directory of `exe_path` is prepared first).
    pub fn load_cocos_game(&mut self, exe_path: &Path) -> Result<u64> {
        let game_dir = exe_path
            .parent()
            .map_or_else(|| Path::new(".").to_path_buf(), Path::to_path_buf);
        self.prepare_cocos_game(&game_dir);
        let bytes = std::fs::read(exe_path)?;
        let name = exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Game.exe")
            .to_owned();
        self.load(&name, &bytes)
    }

    /// Phase 10 capability report for the guest OpenGL surface
    /// (symbol statuses, versions, extensions, tracked subsystems).
    #[must_use]
    pub fn opengl_capability_report(&self) -> GlCapabilityReport {
        self.win32.gl.capability_report()
    }

    /// Phase 10 structured diagnostics recorded on the guest OpenGL
    /// state (symbol/module/enum/address/nearest alternative), oldest
    /// first.
    #[must_use]
    pub fn opengl_diagnostics(&self) -> &[StructuredDiagnostic] {
        self.win32.gl.diagnostics()
    }

    /// Record a compatibility event for this session (MF0 measurement
    /// plumbing; `docs/compat_patch_plan.md` §2). Events aggregate by
    /// `(kind, key)` with the session step count as the timestamp; the log
    /// is bounded (distinct keys and key length caps live in
    /// `nexarch_common::compat`).
    pub fn record_compat_event(&mut self, kind: CompatEventKind, key: impl Into<String>) {
        let step = self.steps;
        self.compat_events.record(kind, key, step);
    }

    /// The session's aggregated compatibility events, sorted by kind then
    /// key — the input the Shell renders into a compatibility report
    /// (`docs/compat_patch_plan.md` §3.3).
    #[must_use]
    pub fn compat_events(&self) -> &CompatEventLog {
        &self.compat_events
    }

    /// Golden hash (FNV-1a over packed RGBA8888) of the CPU framebuffer
    /// the guest OpenGL surface draws into.
    #[must_use]
    pub fn golden_framebuffer_hash(&self) -> u64 {
        self.win32.gl.framebuffer_hash()
    }

    /// Initialise a fresh guest TEB page: exception-list terminator, Self
    /// pointer, and the TLS pointer array slot.
    fn write_teb_tls_array(&mut self, teb: u64, array: u64, arch: GuestArch) -> Result<()> {
        match arch.bytes() {
            4 => {
                self.cpu.mem.write_u32(teb, u32::MAX)?;
                self.cpu.mem.write_u32(teb + 0x18, teb as u32)?;
                self.cpu.mem.write_u32(teb + 0x2c, array as u32)
            }
            _ => {
                self.cpu.mem.write_u64(teb, u64::MAX)?;
                self.cpu.mem.write_u64(teb + 0x30, teb)?;
                self.cpu.mem.write_u64(teb + 0x58, array)
            }
        }
    }

    /// Allocate one TLS block per loaded module (template copy + zero fill)
    /// from the TLS arena and link each into `array_base[index]`.
    fn alloc_tls_blocks(
        &mut self,
        array_base: u64,
        arch: GuestArch,
        only: Option<u32>,
    ) -> Result<()> {
        let ptr = u64::from(arch.bytes());
        let jobs: Vec<(u32, u64, u32, u64)> = self
            .loader
            .modules
            .iter()
            .filter_map(|m| {
                let index = m.tls_index?;
                if only.is_some_and(|want| want != index) {
                    return None;
                }
                let tls = m.image.tls?;
                let raw = u64::from(tls.end_rva.saturating_sub(tls.start_rva));
                let total = raw + tls.zero_fill;
                ((total > 0) && total <= 16 * 1024 * 1024).then_some((
                    index,
                    m.base,
                    tls.start_rva,
                    total,
                ))
            })
            .collect();
        for (index, base, start_rva, total) in jobs {
            let template_len = {
                let tls = self
                    .loader
                    .modules
                    .iter()
                    .find(|m| m.tls_index == Some(index))
                    .and_then(|m| m.image.tls)
                    .ok_or(NexError::InvalidConfig("tls module vanished"))?;
                u64::from(tls.end_rva.saturating_sub(tls.start_rva))
            };
            let mut data = vec![0u8; total as usize];
            if template_len > 0 {
                self.cpu.mem.read(
                    base + u64::from(start_rva),
                    &mut data[..template_len as usize],
                )?;
            }
            // One page per block: page-aligned bases take the shared
            // reservation path in `CoreMemory::add` reliably.
            let addr = self.tls_arena_next.next_multiple_of(0x1000);
            self.tls_arena_next = addr.saturating_add(total.next_multiple_of(0x1000).max(0x1000));
            if !self.cpu.mem.add(addr, data) {
                return Err(NexError::Other(format!(
                    "tls block arena collision at {addr:#x} size {total:#x} index {index}"
                )));
            }
            let slot = array_base + u64::from(index) * ptr;
            if ptr == 4 {
                self.cpu.mem.write_u32(slot, addr as u32)?;
            } else {
                self.cpu.mem.write_u64(slot, addr)?;
            }
        }
        Ok(())
    }

    /// Run TLS callbacks as real guest control flow. Each callback receives a
    /// fake return address pointing at an `HLT` slot; the entry state is
    /// restored afterwards, so callbacks cannot corrupt the main thread.
    fn run_tls_callbacks(&mut self, callbacks: &[u64], arch: GuestArch) -> Result<()> {
        if callbacks.is_empty() {
            return Ok(());
        }
        let width = arch.bytes();
        let entry = self.cpu.regs.rip;
        let sp = self.cpu.regs.read(Gpr::Rsp, width);
        for &callback in callbacks {
            let frame_sp = sp.wrapping_sub(2 * u64::from(width));
            self.cpu.mem.write_u64(frame_sp, TLS_SENTINEL)?;
            self.cpu.regs.write(Gpr::Rsp, width, frame_sp);
            self.cpu.regs.rip = callback;
            for _ in 0..1024 {
                if self.cpu.step()? == StepOutcome::Halted {
                    break;
                }
            }
            if self.cpu.regs.rip != TLS_SENTINEL && self.cpu.regs.rip != callback {
                self.logger.log(
                    Level::Warn,
                    "tls",
                    &format!("callback {callback:#x} did not return normally"),
                );
            }
        }
        self.cpu.regs.rip = entry;
        self.cpu.regs.write(Gpr::Rsp, width, sp);
        self.halted = false;
        Ok(())
    }

    /// Current guest SEH chain head: `TEB.ExceptionList` (via the FS base),
    /// falling back to the legacy `SEH_HEAD` slot when no TEB is installed.
    /// A `0` or all-ones head means the chain is empty.
    fn seh_chain_head(&self) -> Result<u64> {
        let base = self.cpu.regs.fs_base;
        let raw = match self.arch.bytes() {
            4 => {
                let at = if base != 0 { base } else { SEH_HEAD };
                u64::from(self.cpu.mem.read_u32(at)?)
            }
            _ => {
                let at = if base != 0 { base } else { SEH_HEAD };
                self.cpu.mem.read_u64(at)?
            }
        };
        Ok(
            if raw == 0 || raw == u64::MAX || (self.arch.bytes() == 4 && raw == u64::from(u32::MAX))
            {
                0
            } else {
                raw
            },
        )
    }

    fn set_seh_chain_head(&mut self, frame_address: u64) -> Result<()> {
        match self.arch.bytes() {
            4 => self.cpu.mem.write_u32(SEH_HEAD, frame_address as u32)?,
            _ => self.cpu.mem.write_u64(SEH_HEAD, frame_address)?,
        }
        let base = self.cpu.regs.fs_base;
        if base != 0 {
            match self.arch.bytes() {
                4 => self.cpu.mem.write_u32(base, frame_address as u32)?,
                _ => self.cpu.mem.write_u64(base, frame_address)?,
            }
        }
        Ok(())
    }

    /// Install a Win32-style SEH registration record in guest memory and make
    /// it the new chain head. Returns the address of the new record.
    pub fn install_guest_seh_frame(&mut self, frame_address: u64, handler: u64) -> Result<u64> {
        let previous = self.seh_chain_head()?;
        nexarch_windows::install_frame(
            &mut self.cpu.mem,
            frame_address,
            previous,
            handler,
            self.arch.bytes(),
        )?;
        self.set_seh_chain_head(frame_address)?;
        Ok(frame_address)
    }

    /// Register a C++ unwind table for a guest frame handler.
    pub fn register_cxx_table(&mut self, handler: u64, table: CxxUnwindTable) {
        self.cxx_tables.insert(handler, table);
    }

    /// Register a loaded PE's `.pdata` `RUNTIME_FUNCTION` table. Returns the
    /// number of functions registered. MSVC unwinding reads the referenced
    /// `UNWIND_INFO` and `FuncInfo` records from guest memory at dispatch time.
    pub fn register_msvc_exception_table(
        &mut self,
        base: u64,
        size: u64,
        pdata: &[u8],
    ) -> Result<usize> {
        let count = self.unwind_registry.register_msvc(base, size, pdata)?;
        self.logger.log(
            Level::Debug,
            "seh",
            &format!("registered {count} MSVC unwind functions at {base:#x}"),
        );
        Ok(count)
    }

    /// Register a loaded module's `.gcc_except_table` bytes.
    ///
    /// `lp_base` is the guest address used for PC-relative decoding and as the
    /// landing-pad base when the LSDA omits it.
    pub fn register_gcc_exception_table(
        &mut self,
        base: u64,
        size: u64,
        lsda: &[u8],
        lp_base: u64,
    ) -> Result<()> {
        self.unwind_registry
            .register_gcc(base, size, lsda, lp_base)?;
        self.logger.log(
            Level::Debug,
            "seh",
            &format!("registered GCC LSDA at {base:#x}"),
        );
        Ok(())
    }

    /// Register a real Itanium `.gcc_except_table` LSDA (`ttype` tables for
    /// RTTI matching) for a mapped image. `lsda_address` is the LSDA's guest
    /// address (for `pcrel` type-table decoding).
    pub fn register_gcc_itanium_exception_table(
        &mut self,
        base: u64,
        size: u64,
        lsda: &[u8],
        lp_base: u64,
        lsda_address: u64,
    ) -> Result<()> {
        self.unwind_registry.register_gcc_itanium(
            base,
            size,
            lsda,
            lp_base,
            lsda_address,
            self.arch.bytes(),
        )?;
        Ok(())
    }

    /// Register `.eh_frame` DWARF CFI for a mapped image. `eh_frame_address`
    /// is the section's guest address. Returns FDE count.
    pub fn register_eh_frame_exception_info(
        &mut self,
        base: u64,
        size: u64,
        eh_frame: &[u8],
        eh_frame_address: u64,
    ) -> Result<usize> {
        self.unwind_registry.register_eh_frame(
            base,
            size,
            eh_frame,
            eh_frame_address,
            self.arch.bytes(),
        )
    }

    /// Attach `.eh_frame` CFI to an already-registered module. Returns FDE count.
    pub fn attach_eh_frame_exception_info(
        &mut self,
        base: u64,
        eh_frame: &[u8],
        eh_frame_address: u64,
    ) -> Result<usize> {
        self.unwind_registry
            .attach_eh_frame(base, eh_frame, eh_frame_address, self.arch.bytes())
    }

    /// Explicitly register a module as using the compact NexArch table.
    pub fn register_simple_exception_table(&mut self, base: u64, size: u64) -> Result<()> {
        self.unwind_registry.register_simple(base, size)
    }

    /// Borrow the exception-metadata registry.
    #[must_use]
    pub fn unwind_registry(&self) -> &UnwindRegistry {
        &self.unwind_registry
    }

    /// Copy the CPU register file into a plain snapshot, execute the unwind
    /// steps against guest memory, and copy the result back.
    fn apply_unwind_steps(&mut self, steps: &[UnwindStep]) -> Result<()> {
        let mut snapshot = UnwindRegisters {
            gpr: self.cpu.regs.gpr,
            xmm: self.cpu.regs.xmm,
            rip: self.cpu.regs.rip,
        };
        execute_unwind_steps(&mut snapshot, &self.cpu.mem, steps, self.arch.bytes())?;
        self.cpu.regs.gpr = snapshot.gpr;
        self.cpu.regs.xmm = snapshot.xmm;
        self.cpu.regs.rip = snapshot.rip;
        Ok(())
    }

    /// GPR order of the x64 `CONTEXT` record starting at offset `0x78`.
    const CONTEXT_GPRS: [Gpr; 16] = [
        Gpr::Rax,
        Gpr::Rcx,
        Gpr::Rdx,
        Gpr::Rbx,
        Gpr::Rsp,
        Gpr::Rbp,
        Gpr::Rsi,
        Gpr::Rdi,
        Gpr::R8,
        Gpr::R9,
        Gpr::R10,
        Gpr::R11,
        Gpr::R12,
        Gpr::R13,
        Gpr::R14,
        Gpr::R15,
    ];

    /// Snapshot a guest x64 `CONTEXT` into the unwind register form.
    fn read_guest_context(&self, ctx: u64) -> UnwindRegisters {
        let mut regs = UnwindRegisters::default();
        for (i, gpr) in Self::CONTEXT_GPRS.iter().enumerate() {
            regs.gpr[gpr.index() as usize] = self.cpu.mem.read_u64(ctx + 0x78 + i as u64 * 8).unwrap_or(0);
        }
        regs.rip = self.cpu.mem.read_u64(ctx + 0xf8).unwrap_or(0);
        for (i, xmm) in regs.xmm.iter_mut().enumerate() {
            let _ = self.cpu.mem.read(ctx + 0x1a0 + i as u64 * 16, xmm);
        }
        regs
    }

    /// Store an unwind register snapshot back into a guest x64 `CONTEXT`.
    fn write_guest_context(&mut self, ctx: u64, regs: &UnwindRegisters) {
        for (i, gpr) in Self::CONTEXT_GPRS.iter().enumerate() {
            let _ = self
                .cpu
                .mem
                .write_u64(ctx + 0x78 + i as u64 * 8, regs.gpr[gpr.index() as usize]);
        }
        let _ = self.cpu.mem.write_u64(ctx + 0xf8, regs.rip);
        for (i, xmm) in regs.xmm.iter().enumerate() {
            let _ = self.cpu.mem.write(ctx + 0x1a0 + i as u64 * 16, xmm);
        }
    }

    /// `RtlVirtualUnwind(HandlerType, ImageBase, ControlPc, FunctionEntry,
    /// ContextRecord, HandlerData, EstablisherFrame, ContextPointers)`:
    /// unwind one frame of a guest `CONTEXT` using the registered
    /// `.pdata`/`UNWIND_INFO` metadata. Returns the language handler
    /// address (0 when the frame has none).
    fn guest_rtl_virtual_unwind(&mut self, args: &[u64]) -> Result<u64> {
        if self.arch != GuestArch::X64 || args.len() < 8 {
            return Ok(0);
        }
        let control_pc = args[2];
        let function_entry = args[3];
        let context = args[4];
        if context == 0 {
            return Ok(0);
        }
        // Prefer the module owning the RUNTIME_FUNCTION the caller looked up
        // (dynamic tables may be disjoint), falling back to the PC range.
        let module = self
            .unwind_registry
            .module_for_entry(function_entry)
            .or_else(|| self.unwind_registry.module_for(control_pc))
            .cloned();
        let Some(module) = module else {
            return Ok(0);
        };
        let Some(plan) = module.msvc_plan(&self.cpu.mem, control_pc)? else {
            return Ok(0);
        };
        let mut regs = self.read_guest_context(context);
        execute_unwind_steps(&mut regs, &self.cpu.mem, &plan.steps, 8)?;
        // EstablisherFrame is the frame's stack pointer after the unwind
        // codes ran; it points at the return address.
        if args[6] != 0 {
            let _ = self
                .cpu
                .mem
                .write_u64(args[6], regs.gpr[Gpr::Rsp.index() as usize]);
        }
        // RtlVirtualUnwind also pops the return address unless the unwind
        // information restored a machine frame (which sets RIP itself).
        if !plan
            .steps
            .iter()
            .any(|s| matches!(s, UnwindStep::RestoreMachineFrame { .. }))
        {
            let sp = regs.gpr[Gpr::Rsp.index() as usize];
            if let Ok(ret) = self.cpu.mem.read_u64(sp) {
                regs.rip = ret;
                regs.gpr[Gpr::Rsp.index() as usize] = sp.wrapping_add(8);
            }
        }
        self.write_guest_context(context, &regs);
        if args[5] != 0 {
            let data = plan
                .handler_data_rva
                .map_or(0, |rva| module.base.wrapping_add(u64::from(rva)));
            let _ = self.cpu.mem.write_u64(args[5], data);
        }
        Ok(plan
            .handler_rva
            .map_or(0, |rva| module.base.wrapping_add(u64::from(rva))))
    }

    /// Try to handle a guest exception using registered MSVC/GCC metadata.
    /// Returns the resumed guest address when the exception was claimed.
    ///
    /// **Multi-frame caller unwinding**: the faulting frame is checked first,
    /// then the call chain is walked; each frame's callee-saved registers and
    /// RSP are restored (MSVC `UNWIND_INFO` or GCC `.eh_frame` CFI) before
    /// checking the caller for a matching `catch` / landing pad, until a
    /// handler is found or the top of stack is reached.
    fn dispatch_registered_exception(&mut self, fault_address: u64) -> Result<Option<u64>> {
        let width = self.arch.bytes();
        let mut regs = UnwindRegisters {
            gpr: self.cpu.regs.gpr,
            xmm: self.cpu.regs.xmm,
            rip: self.cpu.regs.rip,
        };
        // `current_pc`: address inside the current frame used to find unwind
        // info + restore it; `match_pc`: PC used for call-site matching
        // (callers match the instruction after `call`, so `match_pc = rip - 1`).
        let mut current_pc = fault_address;
        let mut match_pc = fault_address;
        for _ in 0..nexarch_windows::unwind::MAX_UNWIND_FRAMES {
            let Some(module) = self.unwind_registry.module_for(current_pc).cloned() else {
                break;
            };
            // Capture before unwinding for no-progress detection.
            let prev_frame = regs.clone();
            match module.format {
                ExceptionFormat::Simple => break,
                ExceptionFormat::Msvc => {
                    let Some(plan) = module.msvc_plan(&self.cpu.mem, match_pc)? else {
                        // Can't find this frame's unwind info; stop searching.
                        break;
                    };
                    // Resume inside this frame at a matching catch.
                    if let Some(rva) = plan.resume_rva {
                        let mut restored = regs.clone();
                        execute_unwind_steps(&mut restored, &self.cpu.mem, &plan.steps, width)?;
                        let resumed = module.base.wrapping_add(u64::from(rva));
                        restored.rip = resumed;
                        self.commit_registers(&restored);
                        return Ok(Some(resumed));
                    }
                    // No handler here; unwind to the caller.
                    match nexarch_windows::unwind::unwind_to_caller(
                        &module,
                        &self.cpu.mem,
                        match_pc,
                        &regs,
                        width,
                    )? {
                        Some(next) => regs = next,
                        None => break,
                    }
                }
                ExceptionFormat::Gcc => {
                    // RTTI-matched landing pad in this frame.
                    if let Some(pad) = self.gcc_match_pad(&module, match_pc, width)? {
                        let restored = nexarch_windows::unwind::restore_current_frame(
                            &module,
                            &self.cpu.mem,
                            match_pc,
                            &regs,
                            width,
                        )?
                        .unwrap_or_else(|| regs.clone());
                        let mut restored = restored;
                        restored.rip = pad;
                        self.commit_registers(&restored);
                        return Ok(Some(pad));
                    }
                    // No handler here; unwind to the caller.
                    match nexarch_windows::unwind::unwind_to_caller(
                        &module,
                        &self.cpu.mem,
                        match_pc,
                        &regs,
                        width,
                    )? {
                        Some(next) => regs = next,
                        None => break,
                    }
                }
            }
            // Top-of-stack / no-progress checks.
            if regs.rip == 0 {
                break;
            }
            current_pc = regs.rip;
            // Caller PC: return address is one-past the `call`; match `rip - 1`.
            match_pc = regs.rip.saturating_sub(1);
            if !nexarch_windows::unwind::frame_made_progress(&prev_frame, &regs, width) {
                break;
            }
        }
        // Leave registers untouched when nothing claimed the exception.
        Ok(None)
    }

    /// Find a GCC landing pad in `module` at `match_pc`, applying Itanium
    /// RTTI matching for `catch`/`filter` against the thrown exception type.
    fn gcc_match_pad(
        &self,
        module: &nexarch_windows::RegisteredModule,
        match_pc: u64,
        width: u8,
    ) -> Result<Option<u64>> {
        let Some((lsda, base)) = module.lsda_for_pc(&self.cpu.mem, match_pc, width)? else {
            return Ok(None);
        };
        let Ok(offset) = u32::try_from(match_pc.wrapping_sub(base)) else {
            return Ok(None);
        };
        if match_pc < base {
            return Ok(None);
        }
        // Offsets for caller frames point one-past `call`; try `offset` then `offset-1`.
        let thrown_type = self.thrown_exception_type(width);
        let try_offsets = [Some(offset), offset.checked_sub(1)];
        for off in try_offsets.into_iter().flatten() {
            if let Some((site, _action)) = lsda.select_landing_pad_with_type(
                &self.cpu.mem,
                off,
                thrown_type,
                self.exception_type_index,
                width,
            )? {
                return Ok(Some(base.wrapping_add(u64::from(site.landing_pad))));
            }
        }
        Ok(None)
    }

    /// `std::type_info*` of the in-flight exception, when known.
    fn thrown_exception_type(&self, width: u8) -> Option<u64> {
        if let Some(t) = self.exception_type_info {
            return Some(t);
        }
        if let Some(obj) = self.exception_object {
            return nexarch_windows::rtti::read_exception_type(&self.cpu.mem, obj, width);
        }
        None
    }

    /// Copy a restored register snapshot back into the guest CPU.
    fn commit_registers(&mut self, regs: &UnwindRegisters) {
        self.cpu.regs.gpr = regs.gpr;
        self.cpu.regs.xmm = regs.xmm;
        self.cpu.regs.rip = regs.rip;
    }

    /// Walk the guest SEH chain and invoke handlers as guest code until one
    /// claims the exception. Returns the resumed RIP when handled.
    fn dispatch_guest_exception(
        &mut self,
        record: &ExceptionRecord,
        fault_address: u64,
    ) -> Result<Option<u64>> {
        let width = self.arch.bytes();
        let head = self.seh_chain_head()?;
        let frames = walk_chain(&self.cpu.mem, head, width, 16)?;
        let saved_rip = self.cpu.regs.rip;
        let saved_rsp = self.cpu.regs.read(Gpr::Rsp, width);
        for frame in frames {
            // Build the handler argument block below the faulting stack:
            // exception record, a zeroed CONTEXT/DISPATCHER_CONTEXT area,
            // then the handler's own argument slots. MSVC x86 handlers
            // (the `__except_handler4`/`__CxxFrameHandler3` cookie-check
            // stubs) read the establisher frame pointer from
            // `[esp+8]` and derive their security cookie from
            // `[establisher-0x14]`-style slots, so handing them the
            // exception-code word there faults inside the handler and
            // masks the original fault.
            let record_address = saved_rsp.saturating_sub(0x400);
            GuestExceptionRecord {
                code: record.code,
                address: record.address,
                flags: record.flags,
                parameter: record.parameters.first().copied().unwrap_or(0),
            }
            .write(&mut self.cpu.mem, record_address, width)?;
            let context_address = record_address + 0x100;
            let dispatcher_address = context_address + 0x2c0;
            let _ = self.cpu.mem.write(context_address, &vec![0u8; 0x300]);
            let establisher = frame.address;
            let frame_sp = match width {
                4 => {
                    let sp = record_address.saturating_sub(20);
                    self.cpu.mem.write_u32(sp, TLS_SENTINEL as u32)?;
                    self.cpu.mem.write_u32(sp + 4, record_address as u32)?;
                    self.cpu.mem.write_u32(sp + 8, establisher as u32)?;
                    self.cpu.mem.write_u32(sp + 12, context_address as u32)?;
                    self.cpu.mem.write_u32(sp + 16, dispatcher_address as u32)?;
                    sp
                }
                _ => {
                    let sp = record_address.saturating_sub(40);
                    self.cpu.mem.write_u64(sp, TLS_SENTINEL)?;
                    self.cpu.mem.write_u64(sp + 8, record_address)?;
                    self.cpu.regs.write(Gpr::Rcx, 8, record_address);
                    self.cpu.regs.write(Gpr::Rdx, 8, establisher);
                    self.cpu.regs.write(Gpr::R8, 8, context_address);
                    self.cpu.regs.write(Gpr::R9, 8, dispatcher_address);
                    sp
                }
            };
            self.cpu.regs.write(Gpr::Rsp, width, frame_sp);
            self.cpu.regs.rip = frame.handler;
            self.halted = false;
            for _ in 0..4096 {
                // Handlers may call host APIs through callback tags; route
                // those through the session dispatcher instead of raw
                // `cpu.step()` (which would fault fetching the tag).
                let hrip = self.cpu.regs.rip;
                if let Some((module, name)) = self.api_hooks.get(&hrip).cloned() {
                    self.call_api(&module, &name)?;
                    continue;
                }
                if let Some(callback) = self.loader.callback_for_address(hrip).cloned() {
                    self.call_api(&callback.module, &callback.symbol)?;
                    continue;
                }
                if self.cpu.step()? == StepOutcome::Halted {
                    break;
                }
            }
            let disposition = self.cpu.regs.read(Gpr::Rax, 4) as u32;
            if disposition == 1 {
                let mut resumed = self.cpu.regs.rip;
                if let Some(table) = self.cxx_tables.get(&frame.handler) {
                    let rva = fault_address.wrapping_sub(self.image_base) as u32;
                    if let Some(action) = table.find_catch(rva) {
                        let sp = self
                            .cpu
                            .regs
                            .read(Gpr::Rsp, width)
                            .wrapping_add(u64::from(action.stack_adjust));
                        self.cpu.regs.write(Gpr::Rsp, width, sp);
                        resumed = self.image_base.wrapping_add(u64::from(action.catch_target));
                    }
                }
                self.cpu.regs.rip = resumed;
                return Ok(Some(resumed));
            }
            self.cpu.regs.rip = saved_rip;
            self.cpu.regs.write(Gpr::Rsp, width, saved_rsp);
            self.halted = false;
        }
        Ok(None)
    }

    /// Create a guest thread with an independent register file/stack and a
    /// matching Windows thread object. Returns `(thread_id, handle)`.
    pub fn create_guest_thread(
        &mut self,
        name: &str,
        entry: u64,
        parameter: u64,
        stack_size: u64,
        tls_size: usize,
        creation_flags: u32,
    ) -> Result<(u32, u64)> {
        let suspended = creation_flags & CREATE_SUSPENDED != 0;
        let id = self.spawn_cpu_guest_thread(entry, parameter, stack_size, suspended, tls_size)?;

        let windows_id = self.win32.threads.create_thread(CreateThreadParams {
            name: name.to_owned(),
            start_address: entry,
            parameter,
            stack_size,
            creation_flags,
            creator_thread_id: self.win32.threads.current_id(),
        })?;
        let handle = self.win32.handles.insert(KernelObject::Thread {
            id: windows_id,
            terminated: false,
            exit_code: STILL_ACTIVE,
        });
        self.win32.threads.set_handle(windows_id, handle);
        self.win_cpu_threads.insert(windows_id, id);
        self.cpu_win_threads.insert(id, windows_id);
        // Guest TLS THREAD_ATTACH callbacks run on the new thread before
        // it is returned (a no-op when no module registered any).
        self.run_tls_callbacks_on_thread(id, TLS_REASON_THREAD_ATTACH)
            .inspect_err(|e| {
                self.logger.log(
                    Level::Warn,
                    "tls",
                    &format!("thread-attach TLS callbacks failed: {e}"),
                );
            })
            .ok();
        Ok((id, handle))
    }

    /// Allocate a stack and spawn a CPU-scheduler thread at `entry` with
    /// `parameter` in RCX (x64) / on the stack (x86), as in
    /// [`Self::create_guest_thread`].  Shared by host-created threads and
    /// threads created by guest `CreateThread` / `QueueUserWorkItem`
    /// scheduling requests.  Returns the CPU-scheduler thread id.
    fn spawn_cpu_guest_thread(
        &mut self,
        entry: u64,
        parameter: u64,
        stack_size: u64,
        suspended: bool,
        tls_size: usize,
    ) -> Result<u32> {
        let width = self.arch.bytes();
        // dwStackSize=0 means the default 1 MiB reserve on Windows.
        let stack_size = if stack_size == 0 {
            0x10_0000
        } else {
            stack_size.max(0x1000)
        };
        // `next_thread_stack` is a byte offset; each placement advances by
        // at least THREAD_STACK_STRIDE (and at least the requested size
        // plus its guard page) so large guest stacks cannot collide.
        let stride = THREAD_STACK_STRIDE.max((stack_size + 0x1000).next_multiple_of(0x1000));
        let stack_base = THREAD_STACK_BASE + self.next_thread_stack;
        self.next_thread_stack = self.next_thread_stack.saturating_add(stride);
        if !self.cpu.mem.add_stack(stack_base, stack_size) {
            return Err(NexError::InvalidConfig("guest thread stack collision"));
        }
        // Per-thread TEB page + TLS pointer array, with this thread's TLS
        // blocks linked in before the thread starts.
        let teb_base = THREAD_TEB_BASE + self.next_thread_teb;
        self.next_thread_teb = self.next_thread_teb.saturating_add(THREAD_TEB_STRIDE);
        if !self
            .cpu
            .mem
            .add(teb_base, vec![0; THREAD_TEB_STRIDE as usize])
        {
            return Err(NexError::InvalidConfig("guest thread TEB collision"));
        }
        let teb_array = teb_base + 0x1000;
        self.write_teb_tls_array(teb_base, teb_array, self.arch)?;
        // TEB.ProcessEnvironmentBlock -> shared PEB.
        let peb_field = if self.arch.bytes() == 8 { 0x60 } else { 0x30 };
        self.write_guest_ptr(teb_base + peb_field, PEB_BASE);
        self.alloc_tls_blocks(teb_array, self.arch, None)?;
        let id = self
            .threads
            .spawn(self.arch, entry, stack_base, stack_size, tls_size)?;
        if let Some(thread) = self.threads.thread_mut(id) {
            thread.regs.fs_base = teb_base;
            thread.regs.gs_base = teb_base;
            thread.regs.rip = entry;
            let mut sp = thread.regs.read(Gpr::Rsp, width);
            thread.regs.write(Gpr::Rcx, width, parameter);
            if self.arch == GuestArch::X86 {
                sp = sp.saturating_sub(u64::from(width));
                let _ = self.cpu.mem.write_u32(sp, parameter as u32);
                thread.regs.write(Gpr::Rsp, width, sp);
                thread.regs.write(Gpr::Rbp, width, sp);
            }
            if suspended {
                thread.state = GuestThreadState::Suspended;
            }
        }
        Ok(id)
    }

    /// Windows thread id for a CPU-scheduler thread id, if mapped.
    #[must_use]
    pub fn win_thread_id(&self, cpu_thread_id: u32) -> Option<u32> {
        self.cpu_win_threads.get(&cpu_thread_id).copied()
    }

    /// CPU-scheduler thread id for a Windows thread id, if mapped.
    #[must_use]
    pub fn cpu_thread_id_for_win(&self, windows_thread_id: u32) -> Option<u32> {
        self.win_cpu_threads.get(&windows_thread_id).copied()
    }

    /// Guest waits currently parked in this session (windows tid → request).
    #[must_use]
    pub fn pending_waits(&self) -> &BTreeMap<u32, WaitRequest> {
        &self.pending_waits
    }

    /// Virtual guest time in milliseconds (see `advance_guest_time_ms`).
    #[must_use]
    pub const fn guest_time_ms(&self) -> u64 {
        self.guest_time_ms
    }

    /// Wait-chain diagnostics from the Windows layer (parked threads,
    /// per-handle snapshots, current satisfiability, deadlock cycles via
    /// `win32.wait_chain_cycles()`).
    #[must_use]
    pub fn wait_chain(&self) -> Vec<WaitChainEntry> {
        self.win32.wait_chain()
    }

    /// Advance the virtual guest clock by `ms` (host frame delta).  Guest
    /// sleeps whose deadline passes are unblocked; parked waits whose
    /// finite timeout elapses expire (record removed in the Windows layer,
    /// thread made ready again).  `INFINITE` waits never expire here —
    /// they wake only on `Notify` (a signaled object).  The host render
    /// loop is never blocked by any of this.
    pub fn advance_guest_time_ms(&mut self, ms: u64) {
        self.guest_time_ms = self.guest_time_ms.saturating_add(ms);
        let now = self.guest_time_ms;
        let wake: Vec<u32> = self
            .pending_sleeps
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(tid, _)| *tid)
            .collect();
        for wid in wake {
            self.pending_sleeps.remove(&wid);
            if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                let _ = self.threads.unblock(cid);
            }
        }
        let expired: Vec<u32> = self
            .pending_waits
            .iter()
            .filter(|(wid, req)| {
                req.timeout_ms != u32::MAX
                    && now
                        >= self
                            .wait_started_at
                            .get(wid)
                            .copied()
                            .unwrap_or(now)
                            .saturating_add(u64::from(req.timeout_ms))
            })
            .map(|(wid, _)| *wid)
            .collect();
        for wid in expired {
            self.pending_waits.remove(&wid);
            self.wait_started_at.remove(&wid);
            self.win32.expire_pending_wait(wid);
            if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                let _ = self.threads.unblock(cid);
            }
        }
    }

    /// Apply one batch of Windows-layer scheduling requests to the CPU
    /// scheduler (called automatically after every API dispatch; public
    /// for hosts that drive `Win32` directly).  Guest waits park the
    /// mapped CPU thread (`Blocked`) instead of blocking the host;
    /// `Notify` re-evaluates parked waits with a non-consuming peek and
    /// unblocks those now satisfiable.
    pub fn apply_scheduling_requests(&mut self, requests: Vec<SchedulingRequest>) {
        for request in requests {
            match request {
                SchedulingRequest::ThreadCreated {
                    thread_id: wid,
                    entry,
                    parameter,
                    stack_size,
                    suspended,
                    ..
                } => {
                    if self.win_cpu_threads.contains_key(&wid) {
                        continue;
                    }
                    match self.spawn_cpu_guest_thread(entry, parameter, stack_size, suspended, 0) {
                        Ok(cid) => {
                            self.win_cpu_threads.insert(wid, cid);
                            self.cpu_win_threads.insert(cid, wid);
                            if let Err(e) =
                                self.run_tls_callbacks_on_thread(cid, TLS_REASON_THREAD_ATTACH)
                            {
                                self.logger.log(
                                    Level::Warn,
                                    "tls",
                                    &format!("thread-attach TLS callbacks failed: {e}"),
                                );
                            }
                        }
                        Err(e) => {
                            self.logger.log(
                                Level::Warn,
                                "thread",
                                &format!("failed to spawn CPU thread for win32 thread {wid}: {e}"),
                            );
                        }
                    }
                }
                SchedulingRequest::ThreadSuspended {
                    thread_id: wid,
                    suspend_count,
                } => {
                    if suspend_count > 0 {
                        if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                            let _ = self.threads.suspend(cid);
                        }
                    }
                }
                SchedulingRequest::ThreadResumed {
                    thread_id: wid,
                    suspend_count,
                } => {
                    if suspend_count == 0 {
                        if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                            let _ = self.threads.resume(cid);
                        }
                    }
                }
                SchedulingRequest::ThreadTerminated { thread_id: wid, .. }
                | SchedulingRequest::ThreadExit { thread_id: wid, .. } => {
                    if self.win_cpu_threads.contains_key(&wid) {
                        self.terminate_cpu_thread_for_win(wid);
                    } else if matches!(request, SchedulingRequest::ThreadExit { .. }) {
                        // The main/cpu-executor thread exited voluntarily.
                        self.halted = true;
                    }
                }
                SchedulingRequest::Wait(wait_request) => {
                    let wid = wait_request.thread_id;
                    self.wait_started_at.insert(wid, self.guest_time_ms);
                    if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                        let _ = self.threads.request_block(cid);
                    }
                    self.pending_waits.insert(wid, wait_request);
                }
                SchedulingRequest::Notify { handle } => {
                    self.wake_waiters_on(handle);
                }
                SchedulingRequest::MessageQueued => {
                    // A message was posted: resume every parked GetMessage
                    // waiter so it can re-check its window/id filter.
                    for wid in std::mem::take(&mut self.message_waiters) {
                        if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                            let _ = self.threads.unblock(cid);
                        }
                    }
                }
                SchedulingRequest::Sleep {
                    thread_id: wid,
                    duration_ms,
                } => {
                    if duration_ms == 0 {
                        let _ = self.threads.yield_now();
                    } else {
                        self.pending_sleeps
                            .insert(wid, self.guest_time_ms.saturating_add(duration_ms));
                        if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                            let _ = self.threads.request_block(cid);
                        }
                    }
                }
                SchedulingRequest::Yield { thread_id: wid } => {
                    if self.win_cpu_threads.contains_key(&wid) {
                        let _ = self.threads.yield_now();
                    }
                }
                SchedulingRequest::WorkItemQueued {
                    callback,
                    parameter,
                    ..
                } => {
                    // Anonymous worker: spawn at the callback (no windows
                    // thread object was created for queued work items).
                    match self.spawn_cpu_guest_thread(callback, parameter, 0, false, 0) {
                        Ok(cid) => {
                            self.logger.log(
                                Level::Debug,
                                "thread",
                                &format!("work item queued on cpu thread {cid} at {callback:#x}"),
                            );
                        }
                        Err(e) => {
                            self.logger.log(
                                Level::Warn,
                                "thread",
                                &format!("work item spawn failed: {e}"),
                            );
                        }
                    }
                }
                SchedulingRequest::ChildProcessExited {
                    process_id,
                    exit_code,
                } => {
                    self.logger.log(
                        Level::Info,
                        "process",
                        &format!("child process {process_id} exited with {exit_code}"),
                    );
                }
                SchedulingRequest::ProcessExiting { exit_code } => {
                    self.process_exit_code = Some(exit_code);
                    self.halted = true;
                }
            }
        }
    }

    /// Unblock parked waits on `handle` that are now satisfiable
    /// (non-consuming peek in the Windows layer).
    fn wake_waiters_on(&mut self, handle: u64) {
        let wids: Vec<u32> = self
            .pending_waits
            .iter()
            .filter(|(_, req)| req.handles.contains(&handle))
            .map(|(wid, _)| *wid)
            .collect();
        for wid in wids {
            if self.win32.pending_wait_satisfied(wid) {
                self.pending_waits.remove(&wid);
                self.wait_started_at.remove(&wid);
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    let _ = self.threads.unblock(cid);
                }
            }
        }
    }

    /// Run THREAD_DETACH guest TLS callbacks on the mapped CPU thread,
    /// then terminate it and drop the id mapping.
    fn terminate_cpu_thread_for_win(&mut self, wid: u32) {
        let Some(cid) = self.win_cpu_threads.remove(&wid) else {
            return;
        };
        self.cpu_win_threads.remove(&cid);
        if let Err(e) = self.run_tls_callbacks_on_thread(cid, TLS_REASON_THREAD_DETACH) {
            self.logger.log(
                Level::Warn,
                "tls",
                &format!("thread-detach TLS callbacks failed: {e}"),
            );
        }
        let _ = self.threads.terminate(cid);
        self.pending_waits.remove(&wid);
        self.wait_started_at.remove(&wid);
        self.pending_sleeps.remove(&wid);
    }

    /// Run registered guest TLS callbacks for `reason` on CPU thread
    /// `cid`, restoring its entry RIP/stack afterwards (other register
    /// changes by the callbacks are kept, like the process-attach path).
    /// A no-op when no callbacks are registered.
    fn run_tls_callbacks_on_thread(&mut self, cid: u32, reason: u32) -> Result<()> {
        let callbacks = self.win32.guest_tls_callbacks_for(reason);
        if callbacks.is_empty() {
            return Ok(());
        }
        let (mut regs, _arch) = match self.threads.thread(cid) {
            Some(thread) => (thread.regs.clone(), thread.arch),
            None => return Ok(()),
        };
        let width = self.arch.bytes();
        let entry_rip = regs.rip;
        let saved_main = self.cpu.regs.clone();
        let mut result: Result<()> = Ok(());
        'callbacks: for &callback in &callbacks {
            let sp0 = regs.read(Gpr::Rsp, width);
            // The callback frame lives entirely *below* sp0 so it cannot
            // clobber a stack-passed thread parameter at [sp0] (x86):
            // x64 needs return + scratch, x86 needs return + 3 args.
            let frame_sp = match width {
                4 => sp0.wrapping_sub(4 * u64::from(width)),
                _ => sp0.wrapping_sub(2 * u64::from(width)),
            };
            let write_result = match width {
                4 => self
                    .cpu
                    .mem
                    .write_u32(frame_sp, TLS_SENTINEL as u32)
                    .and_then(|()| {
                        self.cpu
                            .mem
                            .write_u32(frame_sp + 4, self.image_base as u32)?;
                        self.cpu.mem.write_u32(frame_sp + 8, reason)?;
                        self.cpu.mem.write_u32(frame_sp + 12, 0)
                    }),
                _ => {
                    self.cpu.mem.write_u64(frame_sp, TLS_SENTINEL)?;
                    Ok(())
                }
            };
            if let Err(e) = write_result {
                result = Err(e);
                break 'callbacks;
            }
            regs.write(Gpr::Rsp, width, frame_sp);
            regs.write(Gpr::Rcx, width, self.image_base);
            regs.write(Gpr::Rdx, width, u64::from(reason));
            regs.write(Gpr::R8, width, 0);
            regs.rip = callback;
            self.cpu.regs = regs.clone();
            for _ in 0..1024 {
                match self.cpu.step() {
                    Ok(StepOutcome::Halted) => break,
                    Ok(_) => {}
                    Err(e) => {
                        result = Err(e);
                        break 'callbacks;
                    }
                }
            }
            regs = self.cpu.regs.clone();
            regs.rip = entry_rip;
            regs.write(Gpr::Rsp, width, sp0);
        }
        self.cpu.regs = saved_main;
        if let Some(thread) = self.threads.thread_mut(cid) {
            thread.regs = regs;
        }
        result
    }

    /// Step one instruction for a guest thread.  The thread's Windows
    /// identity is made current first (so TLS/mutex ownership in API calls
    /// made by this thread is correct), and API thunks reached by the
    /// thread are dispatched through the same `call_api` path as the main
    /// thread (with the thread's registers swapped in and back).
    pub fn step_guest_thread(&mut self, id: u32) -> Result<StepOutcome> {
        if !self.threads.switch_to(id) {
            return Err(NexError::NotFound(format!("guest thread {id}")));
        }
        if let Some(wid) = self.cpu_win_threads.get(&id).copied() {
            let _ = self.win32.threads.set_current(wid);
        }
        let rip = self.threads.thread(id).map_or(0, |t| t.regs.rip);
        // Intercept registered hooks and loader callback tags alike (the
        // main-thread step does both); a worker reaching a tag through
        // the scheduler's raw fetch would fault on the tag address.
        let api = self.api_hooks.get(&rip).cloned().or_else(|| {
            self.loader
                .callback_for_address(rip)
                .map(|c| (c.module.clone(), c.symbol.clone()))
        });
        if let Some((module, name)) = api {
            let saved_main = self.cpu.regs.clone();
            if let Some(thread) = self.threads.thread_mut(id) {
                self.cpu.regs = thread.regs.clone();
            }
            let result = self.call_api(&module, &name);
            let new_regs = self.cpu.regs.clone();
            self.cpu.regs = saved_main;
            if let Some(thread) = self.threads.thread_mut(id) {
                thread.regs = new_regs;
            }
            result?;
            return Ok(StepOutcome::Stepped);
        }
        let result = self.threads.step(&mut self.cpu.mem);
        if let Err(error) = &result {
            let wrip = self.threads.thread(id).map_or(0, |t| t.regs.rip);
            // Dispatch through guest SEH with the worker's registers
            // swapped in (mirroring the main-thread step); the scheduler
            // restored the pre-step register file on error, so advance
            // RIP past the faulting instruction like `cpu.step` does.
            let saved_main = self.cpu.regs.clone();
            if let Some(thread) = self.threads.thread_mut(id) {
                self.cpu.regs = thread.regs.clone();
            }
            let mut buf = [0u8; 15];
            let next = if self.cpu.mem.read(wrip, &mut buf).is_ok() {
                Decoder::new(self.arch)
                    .decode(&buf, wrip)
                    .map_or(wrip + 1, |insn| insn.next())
            } else {
                wrip + 1
            };
            self.cpu.regs.rip = next;
            let dispatched = self.dispatch_exception(error, wrip);
            let new_regs = self.cpu.regs.clone();
            self.cpu.regs = saved_main;
            if let Some(thread) = self.threads.thread_mut(id) {
                thread.regs = new_regs;
            }
            return dispatched;
        }
        result
    }

    /// Run up to `max_steps` instructions across ready guest threads.
    /// Blocked/suspended threads are skipped (the host never waits for
    /// them); a thread that halts (`HLT`) is terminated in the scheduler.
    pub fn run_guest_threads(&mut self, max_steps: u64) -> Result<u64> {
        let mut executed = 0u64;
        while executed < max_steps {
            let Some(current) = self.threads.current_id() else {
                break;
            };
            let runnable = self
                .threads
                .thread(current)
                .is_some_and(|t| t.is_runnable());
            if !runnable {
                if self.threads.yield_now().is_none() {
                    break;
                }
                continue;
            }
            match self.step_guest_thread(current)? {
                StepOutcome::Halted => {
                    executed += 1;
                    let _ = self.threads.terminate(current);
                }
                _ => executed += 1,
            }
        }
        Ok(executed)
    }

    /// Suspend a guest thread.
    pub fn suspend_guest_thread(&mut self, id: u32) -> bool {
        self.threads.suspend(id)
    }

    /// Resume a guest thread.
    pub fn resume_guest_thread(&mut self, id: u32) -> bool {
        self.threads.resume(id)
    }

    /// Register a host API thunk at `address`. Calls to that address are
    /// dispatched to `Win32::dispatch` instead of being decoded as guest code.
    pub fn register_api_hook(&mut self, address: u64, module: &str, name: &str) {
        self.api_hooks
            .insert(address, (module.to_owned(), name.to_owned()));
        self.logger.log(
            Level::Debug,
            "syscall",
            &format!("hook {address:#x} -> {module}!{name}"),
        );
    }

    /// Allocate one executable-looking thunk slot and register it for
    /// `(module, name)`. The returned address is suitable for patching into a
    /// guest IAT slot.
    pub fn install_api_thunk(&mut self, module: &str, name: &str) -> Result<u64> {
        let address = THUNK_BASE + self.next_thunk * THUNK_STRIDE;
        self.next_thunk += 1;
        // `0xC3` is `ret` in both x86 and x86-64. The slot is never decoded:
        // `step()` intercepts it, but a real return instruction keeps the
        // bytes meaningful if a debugger single-steps over the slot.
        if !self.cpu.mem.add(address, vec![0xC3]) {
            return Err(NexError::OutOfMemory);
        }
        self.register_api_hook(address, module, name);
        Ok(address)
    }

    /// Select the compatibility profile for an executable, if one exists.
    /// Returns the profile id when a match was found.
    pub fn select_profile(&mut self, exe: &str) -> Option<String> {
        let profile = self.profiles.lookup(exe)?;
        let id = profile.id.clone();
        let dll_count = profile.dlls.len();
        self.logger.log(
            Level::Info,
            "profile",
            &format!(
                "{id}: {dll_count} DLL override(s), api {}",
                profile.api.as_str()
            ),
        );
        Some(id)
    }

    /// Push an Android input event into the compatibility layer.
    pub fn push_input(&mut self, event: InputEvent) {
        // Mirror host input into the console input queue as well, so
        // ReadConsoleInput observes the same keystrokes as the message
        // queue (scan codes are not modelled by the host event shape).
        match &event {
            InputEvent::Key { code, pressed } => {
                let ch = if *pressed && (0x41..=0x5A).contains(code) {
                    (*code) as u16
                } else if *pressed && (0x30..=0x39).contains(code) {
                    (*code) as u16
                } else {
                    0
                };
                self.win32.k32.push_console_record(
                    nexarch_windows::k32extra::ConsoleInputRecord::Key {
                        down: *pressed,
                        repeat: 1,
                        vk: (*code & 0xFFFF) as u16,
                        scan: 0,
                        ch,
                        ctrl: 0,
                    },
                );
            }
            InputEvent::Resize { width, height } => {
                self.win32.k32.push_console_record(
                    nexarch_windows::k32extra::ConsoleInputRecord::Resize {
                        width: (*width).min(i16::MAX as u32) as i16,
                        height: (*height).min(i16::MAX as u32) as i16,
                    },
                );
            }
            InputEvent::PointerDown { x, y, .. } => {
                self.win32.k32.push_console_record(
                    nexarch_windows::k32extra::ConsoleInputRecord::Mouse {
                        x: (*x).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
                        y: (*y).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
                        buttons: 1,
                        wheel: 0,
                        flags: 0,
                        ctrl: 0,
                    },
                );
            }
            _ => {}
        }
        self.input.apply(event);
    }

    /// Queue a translated Windows graphics command.
    pub fn draw(&mut self, command: D3DCommand) -> Result<()> {
        self.graphics
            .execute(command)
            .map_err(|e| NexError::Graphics(e.to_string()))
    }

    /// Translate and present the current frame on the CPU renderer.
    pub fn present(&mut self) -> Result<Stats> {
        self.graphics
            .present()
            .map_err(|e| NexError::Graphics(e.to_string()))
    }

    /// Execute up to the configured step budget.
    pub fn run_frame(&mut self) -> Result<RunResult> {
        let budget = 100_000; // overridden by callers through `run_steps`
        self.run_steps(budget)
    }

    /// Execute at most `budget` instructions / API calls.
    pub fn run_steps(&mut self, budget: u64) -> Result<RunResult> {
        let mut result = RunResult::default();
        while result.steps < budget && !self.halted {
            let was_loaded = self.loaded;
            match self.step()? {
                StepOutcome::Halted => {
                    // HLT is a real guest instruction and consumed one step;
                    // an unloaded session takes no guest step at all.
                    if was_loaded {
                        result.steps += 1;
                    }
                    result.halted = true;
                    break;
                }
                StepOutcome::Stepped => result.steps += 1,
                StepOutcome::BranchTaken(_) => result.steps += 1,
            }
        }
        Ok(result)
    }

    /// Step one instruction or one registered API call.
    pub fn step(&mut self) -> Result<StepOutcome> {
        if self.halted {
            return Ok(StepOutcome::Halted);
        }
        let rip = self.cpu.regs.rip;
        if let Some((module, name)) = self.api_hooks.get(&rip).cloned() {
            self.call_api(&module, &name)?;
            return Ok(StepOutcome::Stepped);
        }
        if let Some(callback) = self.loader.callback_for_address(rip).cloned() {
            self.call_api(&callback.module, &callback.symbol)?;
            return Ok(StepOutcome::Stepped);
        }
        if !self.loaded {
            return Ok(StepOutcome::Halted);
        }
        let fault_address = self.cpu.regs.rip;
        let outcome = match self.cpu.step() {
            Ok(outcome) => outcome,
            Err(error) => self.dispatch_exception(&error, fault_address)?,
        };
        self.steps += 1;
        if matches!(outcome, StepOutcome::Halted) {
            self.halted = true;
        }
        Ok(outcome)
    }

    /// Record an `UNKNOWN_OPCODE` compat event keyed by the instruction
    /// bytes at the faulting RIP (up to 8 bytes, read byte-wise so a short
    /// mapping still yields a key), falling back to the address when nothing
    /// is readable. The same encoding aggregates across call sites
    /// (`docs/compat_patch_plan.md` §2).
    fn record_unknown_opcode(&mut self, address: u64) {
        let mut bytes = [0u8; 8];
        let mut len = 0;
        while len < bytes.len() {
            let mut b = [0u8; 1];
            if self.cpu.mem.read(address + len as u64, &mut b).is_err() {
                break;
            }
            bytes[len] = b[0];
            len += 1;
        }
        let key = if len > 0 {
            bytes[..len]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        } else {
            format!("@{address:#x}")
        };
        self.record_compat_event(CompatEventKind::UnknownOpcode, key);
    }

    /// Translate a CPU fault into an SEH record. A handler that claims the
    /// exception resumes execution after the faulting instruction; otherwise
    /// the original error is returned to the caller.
    fn dispatch_exception(&mut self, error: &NexError, address: u64) -> Result<StepOutcome> {
        if matches!(error, NexError::Unsupported(_)) {
            self.record_unknown_opcode(address);
        }
        let code = match error {
            NexError::InvalidAddress(_) | NexError::AccessDenied => EXCEPTION_ACCESS_VIOLATION,
            NexError::Decode { .. } | NexError::Unsupported(_) => EXCEPTION_ILLEGAL_INSTRUCTION,
            // Stack-guard faults also mention a guard page, so test the
            // stack-overflow case first.
            NexError::Other(message) if message.contains("stack overflow") => {
                EXCEPTION_STACK_OVERFLOW
            }
            NexError::Other(message) if message.contains("guard page") => {
                EXCEPTION_GUARD_PAGE_VIOLATION
            }
            NexError::Other(message) if message.contains("divide") => EXCEPTION_INT_DIVIDE_BY_ZERO,
            NexError::Other(message) if message.contains("breakpoint") => EXCEPTION_BREAKPOINT,
            _ => EXCEPTION_ILLEGAL_INSTRUCTION,
        };
        let mut record = ExceptionRecord::new(code, address);
        record.push_parameter(code as u64);
        record.push_parameter(address);
        let handled = self.win32.seh.dispatch(&record);
        if matches!(handled, DispatchOutcome::Handled { .. }) {
            return Ok(self.resume_after_fault(address, code));
        }
        if let Some(resumed) = self.dispatch_registered_exception(address)? {
            self.logger.log(
                Level::Info,
                "seh",
                &format!(
                    "{} unwind resumed at {resumed:#x} for {code:#x}",
                    self.unwind_registry
                        .format_for(address)
                        .map_or("unknown", ExceptionFormat::name)
                ),
            );
            return Ok(StepOutcome::Stepped);
        }
        if let Some(resumed) = self.dispatch_guest_exception(&record, address)? {
            self.logger.log(
                Level::Info,
                "seh",
                &format!("guest handler resumed at {resumed:#x} for {code:#x}"),
            );
            return Ok(StepOutcome::Stepped);
        }
        // Release binaries use INT3 as a compiler trap for unreachable
        // paths (`test flag; je ok; int3; ok:`). With no handler claiming
        // it, resume after the trap — the fallthrough is the intended
        // continuation for these markers.
        if code == EXCEPTION_BREAKPOINT {
            self.logger.log(
                Level::Info,
                "seh",
                &format!("unclaimed breakpoint at {address:#x}; resuming after trap"),
            );
            return Ok(self.resume_after_fault(address, code));
        }
        self.logger.log(
            Level::Warn,
            "seh",
            &format!("unhandled exception {code:#x} at {address:#x}"),
        );
        Err(error.clone())
    }

    fn resume_after_fault(&mut self, address: u64, code: u32) -> StepOutcome {
        let mut bytes = [0u8; 15];
        let available = self
            .cpu
            .mem
            .read(address, &mut bytes)
            .map(|()| 15)
            .unwrap_or(0);
        let next = if available > 0 {
            Decoder::new(self.arch)
                .decode(&bytes[..available], address)
                .map_or(address + 1, |insn| insn.next())
        } else {
            address + 1
        };
        self.cpu.regs.rip = next;
        self.logger.log(
            Level::Info,
            "seh",
            &format!("exception {code:#x} handled at {address:#x}"),
        );
        StepOutcome::Stepped
    }

    fn call_api(&mut self, module: &str, name: &str) -> Result<()> {
        let width = self.arch.bytes() as u64;
        let sp = self.cpu.regs.read(Gpr::Rsp, width as u8);
        let return_address = if width == 8 {
            self.cpu.mem.read_u64(sp)?
        } else {
            u64::from(self.cpu.mem.read_u32(sp)?)
        };
        // Argument extraction follows the guest ABI: x64 passes the first
        // four integer arguments in RCX/RDX/R8/R9 (stack arguments follow
        // the 32-byte shadow space); x86 passes everything on the stack.
        let mut args = [0u64; 16];
        if width == 8 {
            args[0] = self.cpu.regs.read(Gpr::Rcx, 8);
            args[1] = self.cpu.regs.read(Gpr::Rdx, 8);
            args[2] = self.cpu.regs.read(Gpr::R8, 8);
            args[3] = self.cpu.regs.read(Gpr::R9, 8);
            for i in 4..args.len() {
                let at = sp + 40 + (i as u64 - 4) * 8;
                args[i] = self.cpu.mem.read_u64(at).unwrap_or(0);
            }
        } else {
            for (i, arg) in args.iter_mut().enumerate() {
                let at = sp + width * (i as u64 + 1);
                *arg = u64::from(self.cpu.mem.read_u32(at).unwrap_or(0));
            }
        }

        // Runtime guest-DLL loading and module-handle queries for loader
        // modules are handled here, where the loader is reachable.
        let lname = name.to_ascii_lowercase();
        let mut handled: Option<u64> = None;
        if handled.is_none()
            && matches!(lname.as_str(), "createprocessa" | "createprocessw")
        {
            handled = self.guest_create_process(module, name, &args);
        }
        if matches!(
            lname.as_str(),
            "loadlibrarya" | "loadlibraryw" | "loadlibraryexa" | "loadlibraryexw"
        ) {
            let wide = lname.ends_with('w');
            match self.guest_load_library(args[0], wide) {
                Some(v) => handled = Some(v),
                None => {
                    let is_native = self
                        .read_guest_cstring(args[0], wide)
                        .map(|n| self.win32.module_base(&n).is_some())
                        .unwrap_or(false);
                    if !is_native {
                        self.win32.last_error = 126; // ERROR_MOD_NOT_FOUND
                        handled = Some(0);
                    }
                }
            }
        } else if matches!(
            lname.as_str(),
            "getmodulehandlea" | "getmodulehandlew" | "getmodulehandleexa" | "getmodulehandleexw"
        ) && args[0] != 0
        {
            let wide = lname.ends_with('w');
            if let Some(gname) = self.read_guest_cstring(args[0], wide) {
                if let Some(m) = self.loader.find(&gname) {
                    let mbase = m.base;
                    if lname.contains("ex") {
                        // GetModuleHandleEx: PHANDLE is the third argument.
                        let out = args[2];
                        let _ = if width == 8 {
                            self.cpu.mem.write_u64(out, mbase)
                        } else {
                            self.cpu.mem.write_u32(out, mbase as u32)
                        };
                        handled = Some(1);
                    } else {
                        handled = Some(mbase);
                    }
                }
            }
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "_initterm" | "initterm" | "_initterm_e" | "initterm_e"
            )
        {
            let e_form = lname.ends_with("_e");
            handled = Some(self.guest_initterm(args[0], args[1], args[2], e_form));
        }
        let crt_sort_base = lname
            .trim_start_matches('_')
            .strip_prefix("o_")
            .unwrap_or_else(|| lname.trim_start_matches('_'));
        if handled.is_none() && crt_sort_base == "qsort" {
            handled = Some(self.guest_qsort(args[0], args[1], args[2], args[3])?);
        }
        if handled.is_none() && crt_sort_base == "bsearch" {
            handled = Some(self.guest_bsearch(args[0], args[1], args[2], args[3], args[4])?);
        }
        if handled.is_none() && lname == "getprocaddress" {
            handled = self.guest_get_proc_address(args[0], args[1]);
        }

        if handled.is_none()
            && matches!(lname.as_str(), "getmodulefilenamea" | "getmodulefilenamew")
        {
            let wide = lname.ends_with('w');
            handled = self.guest_get_module_file_name(args[0], args[1], args[2], wide);
        }
        if handled.is_none() && lname == "rtllookupfunctionentry" {
            handled = Some(self.guest_rtl_lookup_function_entry(args[0], args[1]));
        }
        if handled.is_none() && lname == "rtladdfunctiontable" {
            handled = Some(self.guest_rtl_add_function_table(args[0], args[1], args[2]));
        }
        if handled.is_none() && lname == "rtldeletefunctiontable" {
            handled = Some(self.guest_rtl_delete_function_table(args[0]));
        }
        if handled.is_none() && lname == "rtlpctofileheader" {
            handled = Some(self.guest_rtl_pc_to_file_header(args[0], args[1]));
        }
        if handled.is_none() && lname == "rtlinstallfunctiontablecallback" {
            handled = Some(self.guest_rtl_install_function_table_callback(&args[..]));
        }
        if handled.is_none() && lname == "initoncebegininitialize" {
            handled = Some(self.guest_init_once_begin_initialize(args[0], args[1], args[2], args[3]));
        }
        if handled.is_none() && lname == "initoncecomplete" {
            handled = Some(self.guest_init_once_complete(args[0], args[1], args[2]));
        }
        if handled.is_none() && lname == "initonceexecuteonce" {
            handled = Some(self.guest_init_once_execute_once(args[0], args[1], args[2], args[3])?);
        }
        if handled.is_none() && lname == "rtlcapturecontext" {
            handled = Some(self.guest_rtl_capture_context(args[0]));
        }
        if handled.is_none() && lname == "rtlvirtualunwind" {
            handled = Some(self.guest_rtl_virtual_unwind(&args[..])?);
        }
        if handled.is_none() && matches!(lname.as_str(), "getmessagea" | "getmessagew") {
            handled = Some(self.guest_get_message(&args));
        }
        if handled.is_none() && matches!(lname.as_str(), "dispatchmessagea" | "dispatchmessagew") {
            handled = Some(self.guest_dispatch_message(args[0])?);
        }
        if handled.is_none() && matches!(lname.as_str(), "sendmessagea" | "sendmessagew") {
            handled = Some(self.guest_send_message(args[0], args[1], args[2], args[3])?);
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "sendmessagetimeouta" | "sendmessagetimeoutw"
            )
        {
            // Run the window procedure synchronously (no timeout modelling:
            // the intercept executes to completion), store the result at
            // the out pointer (arg 6) and report success.
            if self.win32.user32.wndproc(args[0]) != 0 {
                let result = self.guest_send_message(args[0], args[1], args[2], args[3])?;
                self.write_guest_ptr(args[6], result);
                handled = Some(1);
            }
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "senddlgitemmessagea" | "senddlgitemmessagew"
            )
        {
            let child = self.win32.user32.child_by_id(args[0], args[1]);
            handled = Some(if child != 0 {
                self.guest_send_message(child, args[2], args[3], args[4])?
            } else {
                0
            });
        }
        if handled.is_none() && lname == "getthreadcontext" {
            handled = Some(self.guest_thread_context(args[0], args[1], false));
        }
        if handled.is_none() && lname == "setthreadcontext" {
            handled = Some(self.guest_thread_context(args[0], args[1], true));
        }
        if handled.is_none()
            && matches!(lname.as_str(), "readconsoleinputa" | "readconsoleinputw")
            && self.win32.k32.console_input_len() == 0
        {
            let wid = self.win32.threads.current_id();
            if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                if args[3] != 0 {
                    let _ = self.cpu.mem.write_u32(args[3], 0);
                }
                self.console_waiters.insert(wid);
                let _ = self.threads.request_block(cid);
                handled = Some(1);
            }
        }
        if handled.is_none() && lname == "getqueuedcompletionstatus" {
            let iocp = args[0];
            let timeout = args[4] as u32;
            if self.win32.k32.iocp_len(iocp) == 0 && timeout != 0 {
                let wid = self.win32.threads.current_id();
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    for ptr in [args[1], args[2], args[3]] {
                        if ptr != 0 {
                            let _ = self.cpu.mem.write_u32(ptr, 0);
                        }
                    }
                    self.iocp_waiters.entry(iocp).or_default().push(wid);
                    let _ = self.threads.request_block(cid);
                    handled = Some(1);
                }
            }
        }
        if handled.is_none() && lname == "getqueuedcompletionstatusex" {
            let iocp = args[0];
            let timeout = args[4] as u32;
            if self.win32.k32.iocp_len(iocp) == 0 && timeout != 0 {
                let wid = self.win32.threads.current_id();
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    if args[3] != 0 {
                        let _ = self.cpu.mem.write_u32(args[3], 0);
                    }
                    self.iocp_waiters.entry(iocp).or_default().push(wid);
                    let _ = self.threads.request_block(cid);
                    handled = Some(1);
                }
            }
        }
        if handled.is_none() && lname == "waitonaddress" {
            let addr = args[0];
            let size = (args[2] as usize).min(8);
            let timeout = args[3] as u32;
            let mut expected = [0u8; 8];
            let _ = self.cpu.mem.read(args[1], &mut expected[..size]);
            let mut current = [0u8; 8];
            let _ = self.cpu.mem.read(addr, &mut current[..size]);
            if current[..size] != expected[..size] {
                handled = Some(1);
            } else {
                let wid = self.win32.threads.current_id();
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    self.wait_on_address_waiters.push(WaitOnAddressWaiter {
                        wid,
                        addr,
                        expected,
                        size,
                        deadline_ms: if timeout == u32::MAX {
                            None
                        } else {
                            Some(self.guest_time_ms.saturating_add(u64::from(timeout)))
                        },
                    });
                    let _ = self.threads.request_block(cid);
                    handled = Some(1);
                }
            }
        }
        if handled.is_none() && lname == "wakebyaddresssingle" {
            let addr = args[0];
            if let Some(pos) = self
                .wait_on_address_waiters
                .iter()
                .position(|waiter| waiter.addr == addr)
            {
                let waiter = self.wait_on_address_waiters.remove(pos);
                if let Some(cid) = self.win_cpu_threads.get(&waiter.wid).copied() {
                    let _ = self.threads.unblock(cid);
                }
            }
            handled = Some(0);
        }
        if handled.is_none() && lname == "wakebyaddressall" {
            let addr = args[0];
            let mut woken: Vec<u32> = Vec::new();
            self.wait_on_address_waiters.retain(|waiter| {
                if waiter.addr == addr {
                    woken.push(waiter.wid);
                    false
                } else {
                    true
                }
            });
            for wid in woken {
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    let _ = self.threads.unblock(cid);
                }
            }
            handled = Some(0);
        }
        if handled.is_none() && lname == "sleepex" {
            let ms = args[0] as u32;
            let alertable = args[1] != 0;
            let wid = self.win32.threads.current_id();
            if alertable && self.drain_apcs_for(wid) {
                handled = Some(192); // WAIT_IO_COMPLETION
            } else if ms == 0 {
                handled = Some(0);
            } else if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                self.pending_sleeps
                    .insert(wid, self.guest_time_ms.saturating_add(u64::from(ms)));
                let _ = self.threads.request_block(cid);
                handled = Some(0);
            } else {
                handled = Some(0);
            }
        }
        if handled.is_none() && lname == "queueuserapc" {
            let function = args[0];
            let thread_handle = args[1];
            let param = args[2];
            match self.win_thread_id_for_handle(thread_handle) {
                Some(wid) if self.win32.threads.get(wid).is_some() => {
                    self.apc_queues
                        .entry(wid)
                        .or_default()
                        .push_back((function, param));
                    handled = Some(1);
                }
                _ => {
                    self.win32.last_error = 6;
                    handled = Some(0);
                }
            }
        }
        if handled.is_none() && lname == "signalobjectandwait" {
            let first = args[0];
            let second = args[1];
            let timeout = args[2] as u32;
            let _ = self.win32.call(nexarch_windows::ApiFn::SetEvent, &[first]);
            if self.win32.handle_signaled(second) == Some(true) {
                handled = Some(0); // WAIT_OBJECT_0
            } else {
                let wid = self.win32.threads.current_id();
                if let Some(cid) = self.win_cpu_threads.get(&wid).copied() {
                    self.wait_started_at.insert(wid, self.guest_time_ms);
                    self.pending_waits.insert(
                        wid,
                        nexarch_windows::WaitRequest {
                            thread_id: wid,
                            handles: vec![second],
                            wait_all: false,
                            timeout_ms: timeout,
                        },
                    );
                    let _ = self.threads.request_block(cid);
                    handled = Some(258); // WAIT_TIMEOUT placeholder; guest re-waits
                }
            }
        }
        if handled.is_none() && lname == "registerwaitforsingleobject" {
            let cell = self
                .win32
                .memory
                .allocate(8, nexarch_common::Protect::ReadWrite)
                .unwrap_or(0);
            if cell != 0 {
                let timeout = args[3] as u32;
                self.registered_waits.push(RegisteredWait {
                    cell,
                    handle: args[0],
                    callback: args[1],
                    param: args[2],
                    manual_reset: args[4] & 1 != 0,
                    prev_signaled: false,
                    deadline_ms: if timeout == u32::MAX {
                        None
                    } else {
                        Some(self.guest_time_ms.saturating_add(u64::from(timeout)))
                    },
                    active: true,
                });
                handled = Some(cell);
            }
        }
        if handled.is_none()
            && matches!(lname.as_str(), "unregisterwaitex" | "unregisterwait")
        {
            let cell = args[0];
            let was_active = self
                .registered_waits
                .iter()
                .any(|reg| reg.cell == cell && reg.active);
            self.registered_waits.retain(|reg| reg.cell != cell);
            let completion_event = if lname == "unregisterwaitex" { args[1] } else { 0 };
            if was_active && completion_event != 0 {
                let _ = self
                    .win32
                    .call(nexarch_windows::ApiFn::SetEvent, &[completion_event]);
            }
            handled = Some(u64::from(was_active));
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "waitforthreadpooltimercallbacks" | "waitforthreadpoolwaitcallbacks"
            )
        {
            let due = if lname.contains("timer") {
                nexarch_windows::k32extra::flush_threadpool_timer(&mut self.win32, args[0])
            } else {
                nexarch_windows::k32extra::flush_threadpool_wait(&mut self.win32, args[0])
            };
            for callback in due {
                if callback.function != 0 {
                    let _ = self.call_guest_function(
                        callback.function,
                        &callback.args,
                        self.arch,
                        1_000_000,
                    );
                }
            }
            handled = Some(0);
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "enumresourcenamesa" | "enumresourcenamesw"
                    | "enumresourcelanguagesa" | "enumresourcelanguagesw"
            )
        {
            let wide = lname.ends_with('w');
            let languages = lname.contains("languages");
            let module = self.resource_enum_module(args[0]);
            let (type_id, type_name) = self.resource_want_guest(args[1], wide);
            let (name_id, name_name) = if languages {
                self.resource_want_guest(args[2], wide)
            } else {
                (None, None)
            };
            let callback = if languages { args[3] } else { args[2] };
            let lparam = if languages { args[4] } else { args[3] };
            let entries = nexarch_windows::k32extra::collect_resource_entries(
                &self.win32,
                module,
                type_id,
                type_name.as_deref(),
                name_id,
                name_name.as_deref(),
                None,
            );
            let mut completed = false;
            for (name_value, lang, _size, _) in &entries {
                let cb_args = if languages {
                    vec![module, args[1], *name_value, *lang, lparam]
                } else {
                    vec![module, args[1], *name_value, lparam]
                };
                match self.call_guest_function(callback, &cb_args, self.arch, 1_000_000) {
                    Ok(0) => break,
                    Ok(_) => completed = true,
                    Err(_) => break,
                }
            }
            handled = Some(u64::from(completed || !entries.is_empty()));
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "createprocessasuserw" | "createprocesswithlogonw"
            )
        {
            let mut remapped = [0u64; 16];
            if lname.starts_with("createprocessasuser") {
                remapped[..10].copy_from_slice(&args[1..11]);
            } else {
                remapped[0] = args[4];
                remapped[1] = args[5];
                remapped[5] = args[6];
                remapped[6] = args[7];
                remapped[7] = args[8];
                remapped[8] = args[9];
                remapped[9] = args[10];
            }
            handled = self.guest_create_process(module, name, &remapped);
        }
        if handled.is_none() && lname == "waitformultipleobjectsex" {
            handled = Some(self.win32.call(
                nexarch_windows::ApiFn::WaitForMultipleObjects,
                &[args[0], args[1], args[2], args[3]],
            ));
        }
        if handled.is_none() && lname == "k32enumprocessmodules" {
            let modules = self.guest_module_list();
            if !modules.is_empty() {
                let array = args[1];
                let ptr_size = u64::from(self.arch.bytes());
                let capacity = (args[2] / ptr_size) as usize;
                for (index, (_, _, base, _, _)) in modules.iter().take(capacity).enumerate() {
                    self.write_guest_ptr(array + index as u64 * ptr_size, *base);
                }
                if args[3] != 0 {
                    let _ = self.cpu.mem.write_u32(
                        args[3],
                        (modules.len() as u64 * ptr_size) as u32,
                    );
                }
                handled = Some(1);
            }
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "k32getmoduleinformation" | "getmoduleinformation"
            )
        {
            let module = args[1];
            let out = args[2];
            let capacity = args[3];
            let modules = self.guest_module_list();
            if let Some((_, _, base, size, entry)) =
                modules.iter().find(|m| m.2 == module)
            {
                let ptr_size = u64::from(self.arch.bytes());
                if out == 0 || capacity < ptr_size + 8 {
                    self.win32.last_error = 122;
                    handled = Some(0);
                } else {
                    self.write_guest_ptr(out, *base);
                    let _ = self.cpu.mem.write_u32(out + ptr_size, *size as u32);
                    let _ = self
                        .cpu
                        .mem
                        .write_u32(out + ptr_size + 4, *entry as u32);
                    handled = Some(1);
                }
            }
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "k32getmodulebasenamew" | "k32getmodulefilenameexw" | "getmodulefilenameexw"
            )
        {
            let module = args[1];
            let modules = self.guest_module_list();
            if let Some((name, path, base, _, _)) = modules.iter().find(|m| m.2 == module) {
                let text = if lname.contains("basename") {
                    name.as_str()
                } else {
                    path.as_str()
                };
                let copied = self.write_wide_guest(args[2], text, args[3] as usize);
                handled = Some(copied);
            }
        }
        if handled.is_none() && matches!(lname.as_str(), "enumwindows" | "enumthreadwindows") {
            handled = Some(self.guest_enum_windows(args[0], args.get(1).copied().unwrap_or(0))?);
        }
        if handled.is_none() && matches!(lname.as_str(), "dialogboxparama" | "dialogboxparamw") {
            handled = Some(self.guest_dialog_box(
                args.get(1).copied().unwrap_or(0),
                args.get(3).copied().unwrap_or(0),
                args.get(4).copied().unwrap_or(0),
            )?);
        }
        if handled.is_none()
            && lname == "present"
            && (module.eq_ignore_ascii_case("dxgi.dll") || module.eq_ignore_ascii_case("dxgi"))
        {
            // IDXGISwapChain::Present: drain the recorded D3D11 context
            // state into the command stream, then flush it to the surface.
            self.drain_d3d11_state();
            let _ = self.present();
            self.d3d11_rt_copy_back();
            handled = Some(0);
        }
        if handled.is_none() && matches!(lname.as_str(), "rtlunwind" | "rtlunwindex") {
            // Reset the guest SEH chain to the target frame. Termination
            // handlers are not invoked (they need the full unwind walk).
            let target = args[0];
            if target != 0 {
                let _ = self.set_seh_chain_head(target);
            }
            handled = Some(0);
        }
        if handled.is_none() && lname == "raiseexception" {
            match self.guest_raise_exception(args[0], args[1], args[2], args[3])? {
                Some(value) => handled = Some(value),
                // A handler resumed the guest: the context is already set,
                // so skip the normal API return path below.
                None => return Ok(()),
            }
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "setjmp" | "_setjmp" | "sigsetjmp" | "_sigsetjmp" | "setjmp3" | "_setjmp3"
                | "__intrinsic_setjmpex"
            )
        {
            let frame = if lname.contains("setjmpex") || lname.contains("setjmp3") {
                args[1]
            } else {
                0
            };
            handled = Some(self.guest_setjmp(args[0], frame, sp, return_address));
        }
        if handled.is_none()
            && matches!(
                lname.as_str(),
                "longjmp" | "_longjmp" | "__longjmp_chk" | "siglongjmp" | "_siglongjmp"
            )
        {
            // Resume at the setjmp site: the register file and RIP are
            // already restored, so skip the normal API return path.
            self.guest_longjmp(args[0], args[1])?;
            self.api_calls += 1;
            return Ok(());
        }
        let result = match handled {
            Some(v) => v,
            None => self.win32.dispatch(module, name, &args).unwrap_or(0),
        };
        // Callee cleanup: x64 returns pop only the return address (the
        // caller owns shadow space); x86 stdcall also pops its arguments,
        // while cdecl (GL/CRT) leaves cleanup to the caller.
        let pop = if width == 8 {
            width
        } else {
            width + x86_stdcall_arg_bytes(module, name)
        };
        self.cpu.regs.write(Gpr::Rsp, width as u8, sp + pop);
        self.cpu.regs.write(Gpr::Rax, width as u8, result);
        // x86 MSVC returns 64-bit integers in edx:eax. APIs in this list
        // return u64 values (perf counter/frequency,
        // 64-bit time); leaving edx stale corrupts the high dword the
        // caller combines (e.g. steady_clock dividing by frequency).
        if width == 4
            && matches!(
                lname.as_str(),
                "_query_perf_counter" | "_query_perf_frequency" | "_time64" | "__time64"
            )
        {
            self.cpu.regs.write(Gpr::Rdx, 4, result >> 32);
        }
        self.cpu.regs.rip = return_address;
        self.api_calls += 1;
        if name.eq_ignore_ascii_case("ExitProcess") {
            self.halted = true;
        }
        // Honor scheduling requests produced by this call (thread
        // creation/suspension/termination, parked waits, sleeps, work
        // items) in the CPU scheduler — guest waits never block the host.
        let requests = self.win32.take_scheduling_requests();
        if !requests.is_empty() {
            self.apply_scheduling_requests(requests);
        }
        if self.win32.exited {
            self.halted = true;
            self.process_exit_code = self.win32.exit_code();
        }
        // Deliver any CRT signals raised by this call to guest handlers.
        self.drain_pending_crt_signals();
        self.drain_console_ctrl_events();
        self.drain_kernel_callbacks();
        self.drain_d3d12_commands();
        Ok(())
    }

    /// The authoritative guest memory (the same regions the CPU view
    /// executes over).
    #[must_use]
    pub fn windows_memory(&self) -> &WindowsMemory {
        &self.win32.memory
    }

    /// Unified memory-map diagnostics: reserved / committed / uncommitted
    /// ranges with protections and guard markers, from the CPU view
    /// (shared memory plus any small flat fallback regions).
    #[must_use]
    pub fn memory_map(&self) -> MemoryMap {
        self.cpu.mem.memory_map()
    }

    /// Human-readable unified memory-map diagnostics.
    #[must_use]
    pub fn format_memory_map(&self) -> String {
        self.cpu.mem.format_memory_map()
    }

    /// Borrow the surface through the graphics layer.
    #[must_use]
    pub fn surface(&self) -> &S {
        self.graphics.engine().surface()
    }

    /// Mutably borrow the surface through the graphics layer.
    pub fn surface_mut(&mut self) -> &mut S {
        self.graphics.engine_mut().surface_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    use gfx_core::SurfaceFormat;
    use gfx_tools::HeapSurface;

    fn session() -> NexArch<HeapSurface> {
        let surface = HeapSurface::new(64, 64, SurfaceFormat::Rgba8888);
        NexArch::new(surface, &SessionConfig::default()).unwrap()
    }

    #[test]
    fn session_bootstraps_and_presents() {
        let mut s = session();
        assert!(s.cpu.regs.read(Gpr::Rsp, 8) > STACK_BASE);
        s.draw(D3DCommand::Clear {
            color: gfx_core::Rgba8::rgb(10, 20, 30),
        })
        .unwrap();
        let stats = s.present().unwrap();
        assert!(stats.presented || s.surface().presents() >= 1);
        assert_eq!(s.surface().pixels_u32()[0] & 0x00ff_ffff, 0x001e_140a);
    }

    #[test]
    fn seh_handler_resumes_after_faulting_instruction() {
        let mut s = session();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        s.win32.seh.install_handler("test-handler", move |_record| {
            counter.fetch_add(1, Ordering::Relaxed);
            nexarch_windows::ExceptionDisposition::ContinueExecution
        });
        s.loaded = true;
        s.cpu.regs.rip = 0; // unmapped: MOV at address zero faults
        assert_eq!(s.step().unwrap(), StepOutcome::Stepped);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(s.cpu.regs.rip, 1);
    }

    #[test]
    fn guest_seh_chain_and_cxx_unwind_table_resume_at_catch() {
        let mut s = session();
        let handler = 0x5200_0000;
        // mov eax,1 (ContinueExecution) ; ret
        assert!(s.cpu.mem.add(handler, vec![0xb8, 1, 0, 0, 0, 0xc3]));
        s.install_guest_seh_frame(SEH_HEAD + 0x100, handler)
            .unwrap();
        s.register_cxx_table(
            handler,
            CxxUnwindTable {
                actions: vec![nexarch_windows::CxxAction {
                    try_start: 0,
                    try_end: 1,
                    catch_target: 0x1234,
                    stack_adjust: 4,
                }],
            },
        );
        s.loaded = true;
        s.cpu.regs.rip = 0; // fault
        assert_eq!(s.step().unwrap(), StepOutcome::Stepped);
        assert_eq!(s.cpu.regs.rip, 0x1234);
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 4), 1);
    }

    #[test]
    fn guest_threads_run_with_independent_contexts_and_windows_handles() {
        let mut s = session();
        let code_address = 0x1_0000;
        assert!(s.cpu.mem.add(code_address, vec![0x58, 0xf4])); // pop eax ; hlt
        let (id, handle) = s
            .create_guest_thread("worker", code_address, 42, 0x1000, 4, 0)
            .unwrap();
        assert_ne!(id, 0);
        assert!(handle >= 4);
        assert!(matches!(
            s.win32.handles.get(handle),
            Some(nexarch_windows::KernelObject::Thread {
                terminated: false,
                ..
            })
        ));
        assert_eq!(s.step_guest_thread(id).unwrap(), StepOutcome::Stepped);
        assert_eq!(s.threads.thread(id).unwrap().regs.read(Gpr::Rax, 4), 42);
        assert_eq!(s.step_guest_thread(id).unwrap(), StepOutcome::Halted);
    }

    #[test]
    fn tls_callbacks_run_and_restore_entry_state() {
        let mut s = session();
        let callback = 0x5100_0000;
        assert!(s.cpu.mem.add(callback, vec![0xb8, 7, 0, 0, 0, 0xc3]));
        s.cpu.regs.rip = 0x1234;
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        s.run_tls_callbacks(&[callback], GuestArch::X86).unwrap();
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 4), 7);
        assert_eq!(s.cpu.regs.rip, 0x1234);
        assert_eq!(s.cpu.regs.read(Gpr::Rsp, 4), sp);
    }

    #[test]
    fn msvc_metadata_unwinds_registers_and_resumes_at_catch() {
        use nexarch_windows::CXX_MAGIC_VC70;

        let surface = HeapSurface::new(64, 64, SurfaceFormat::Rgba8888);
        let mut s = NexArch::new(
            surface,
            &SessionConfig {
                arch: GuestArch::X64,
                ..SessionConfig::default()
            },
        )
        .unwrap();
        let base = 0x4000_0000u64;
        let mut image = vec![0u8; 0x4000];
        let put = |image: &mut [u8], rva: usize, bytes: &[u8]| {
            image[rva..rva + bytes.len()].copy_from_slice(bytes);
        };
        let word = |value: u32| value.to_le_bytes();

        // UNWIND_INFO: version 1 + EHANDLER, four slots, handler data at 0x3000.
        put(&mut image, 0x2000, &[0x09, 12, 4, 0x00]);
        put(&mut image, 0x2004, &[0x08, 0x68]); // SAVE_XMM128 xmm6
        put(&mut image, 0x2006, &[0x01, 0x00]); // offset slot: 1 * 16
        put(&mut image, 0x2008, &[0x04, 0x30]); // PUSH_NONVOL rbx
        put(&mut image, 0x200a, &[0x06, 0x12]); // ALLOC_SMALL 16 bytes
        put(&mut image, 0x200c, &word(0x5000)); // exception handler RVA
        put(&mut image, 0x2010, &word(0x3000)); // FuncInfo RVA

        put(&mut image, 0x3000, &word(CXX_MAGIC_VC70));
        put(&mut image, 0x3004, &word(3));
        put(&mut image, 0x3008, &word(0));
        put(&mut image, 0x300c, &word(0x3100)); // try map
        put(&mut image, 0x3010, &word(0x3200)); // IP-to-state map

        put(&mut image, 0x3100, &word(1));
        for (i, value) in [1u32, 2, 0, 0, 0x1234, 0].iter().enumerate() {
            put(&mut image, 0x3104 + i * 4, &word(*value));
        }
        for (i, (rva, state)) in [(0x40u32, 1u32), (0x60, 2), (0, 0)].iter().enumerate() {
            put(&mut image, 0x3200 + i * 8, &word(*rva));
            put(&mut image, 0x3204 + i * 8, &word(*state));
        }
        assert!(s.cpu.mem.add(base, image));

        let mut pdata = Vec::new();
        for value in [0u32, 0x1000, 0x2000] {
            pdata.extend_from_slice(&word(value));
        }
        assert_eq!(
            s.register_msvc_exception_table(base, 0x4000, &pdata)
                .unwrap(),
            1
        );
        assert_eq!(
            s.unwind_registry().format_for(base + 0x50),
            Some(ExceptionFormat::Msvc)
        );

        let sp = STACK_BASE + 0x100;
        let saved_rbx = 0x1122_3344_5566_7788u64;
        let saved_xmm = 0xdead_beef_cafe_1234u64;
        s.cpu.regs.write(Gpr::Rsp, 8, sp);
        s.cpu.regs.write(Gpr::Rbx, 8, 0);
        s.cpu.regs.set_xmm(6, 0);
        s.cpu.mem.write_u64(sp, saved_rbx).unwrap();
        s.cpu.mem.write_u64(sp + 16, saved_xmm).unwrap();

        s.loaded = true;
        s.cpu.regs.rip = base + 0x50;
        assert_eq!(s.step().unwrap(), StepOutcome::Stepped);
        assert_eq!(s.cpu.regs.rip, base + 0x1234);
        assert_eq!(s.cpu.regs.read(Gpr::Rbx, 8), saved_rbx);
        assert_eq!(s.cpu.regs.read(Gpr::Rsp, 8), sp + 24);
        assert_eq!(s.cpu.regs.xmm(6), u128::from(saved_xmm));
    }

    #[test]
    fn gcc_metadata_resumes_at_landing_pad() {
        let mut s = session();
        let base = 0x5000_0000u64;
        let word = |value: u32| value.to_le_bytes();
        let mut lsda = vec![0x03];
        lsda.extend_from_slice(&word(base as u32)); // absolute LP base
        lsda.push(0x03); // udata4 call-site encoding
        lsda.push(16);
        for value in [0u32, 0x40, 0x80, 1] {
            lsda.extend_from_slice(&word(value));
        }
        lsda.push(2);
        lsda.extend_from_slice(&[0x02, 0x00]); // catch type index 1

        s.register_gcc_exception_table(base, 0x1_0000, &lsda, base)
            .unwrap();
        s.exception_type_index = 1;
        assert_eq!(
            s.unwind_registry().format_for(base + 0x20),
            Some(ExceptionFormat::Gcc)
        );

        let sp = s.cpu.regs.read(Gpr::Rsp, 8);
        s.loaded = true;
        s.cpu.regs.rip = base + 0x20; // unmapped: faults
        assert_eq!(s.step().unwrap(), StepOutcome::Stepped);
        assert_eq!(s.cpu.regs.rip, base + 0x80);
        assert_eq!(s.cpu.regs.read(Gpr::Rsp, 8), sp);

        assert!(
            s.register_msvc_exception_table(0, 0x1000, &[1, 2, 3])
                .is_err()
        );
    }

    #[test]
    fn api_thunk_dispatches_and_returns() {
        let mut s = session();
        let thunk = s.install_api_thunk("kernel32.dll", "SetLastError").unwrap();
        // Build a tiny guest stack frame: return address, one argument.
        let sp = s.cpu.regs.read(Gpr::Rsp, s.arch.bytes());
        s.cpu.mem.write_u32(sp, 0x1234_5678).unwrap();
        s.cpu.mem.write_u32(sp + 4, 42).unwrap();
        s.cpu.regs.rip = thunk;
        s.step().unwrap();
        assert_eq!(s.cpu.regs.rip, 0x1234_5678);
        assert_eq!(s.api_calls, 1);
        assert_eq!(s.win32.last_error, 42);
    }

    // ---- Multi-frame caller unwinding (GCC `.eh_frame` CFI) ----------------

    fn uleb(v: u64, out: &mut Vec<u8>) {
        let mut v = v;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    /// Minimal x86-64 `zR` `.eh_frame` with a CIE + two FDEs.
    /// `func2`: `push rbx; sub rsp,8`, saves rbx, no other regs.
    /// `func1`: no prologue (CFA=rsp+8).
    fn multi_frame_eh_frame(base: u64, func1: u64, func2: u64, eh_base: u64) -> Vec<u8> {
        let mut ef = Vec::new();
        // CIE
        let mut cie = vec![1u8];
        cie.extend_from_slice(b"zR\0");
        cie.push(1);
        cie.push(0x78);
        cie.push(16);
        cie.push(1);
        cie.push(0x1b);
        cie.extend_from_slice(&[0x0c, 0x07, 0x08, 0x90, 0x01]);
        let cie_pos = ef.len();
        ef.extend_from_slice(&0u32.to_le_bytes());
        ef.extend_from_slice(&0u32.to_le_bytes());
        ef.extend_from_slice(&cie);
        let n = (ef.len() - cie_pos - 4) as u32;
        ef[cie_pos..cie_pos + 4].copy_from_slice(&n.to_le_bytes());

        fn add_fde(
            ef: &mut Vec<u8>,
            cie_pos: usize,
            func: u64,
            range: u64,
            eh_base: u64,
            cfi: &[u8],
            _base: u64,
        ) {
            let fde_pos = ef.len();
            ef.extend_from_slice(&0u32.to_le_bytes());
            let cie_ptr = (ef.len() - cie_pos) as u32;
            ef.extend_from_slice(&cie_ptr.to_le_bytes());
            let loc_pos = ef.len();
            let field_addr = eh_base + loc_pos as u64;
            let pcrel = func as i64 - field_addr as i64;
            ef.extend_from_slice(&(pcrel as i32).to_le_bytes());
            ef.extend_from_slice(&(range as u32).to_le_bytes());
            ef.push(0); // no FDE aug
            ef.extend_from_slice(cfi);
            let n = (ef.len() - fde_pos - 4) as u32;
            ef[fde_pos..fde_pos + 4].copy_from_slice(&n.to_le_bytes());
        }

        // func2 CFI: adv1; def_cfa_offset 16; offset rbx(3),3 -> rbx@CFA-24... use offset rbx,1 -> CFA-8.
        // We place saved rbx at CFA-16 region manually; use offset rbx,2 -> rbx@CFA-16.
        let func2_cfi = [0x02, 1, 0x0e, 16, 0x83, 2]; // adv1; def_cfa_offset16; offset rbx(3),2
        add_fde(&mut ef, cie_pos, func2, 0x100, eh_base, &func2_cfi, base);
        let func1_cfi = []; // no prologue
        add_fde(&mut ef, cie_pos, func1, 0x100, eh_base, &func1_cfi, base);
        ef
    }

    fn synthetic_func1_lsda(func1_off: u32, call_off: u32, pad_off: u32) -> Vec<u8> {
        // legacy no-ttype LSDA: LP udata4 base... use omitted LP + simple.
        // 0xff LP-omit; call-site enc udata4; one callsite; action=0 (cleanup).
        let mut b = vec![0xff, 0x03, 16];
        // callsite start=func1_off+call_off? match_pc offset from lp_base(module base).
        // module base + func1_off + call_off.
        for v in [func1_off + call_off, 1, pad_off, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.push(0); // empty action table
        b
    }

    #[test]
    fn multiframe_unwinds_to_catch_in_caller() {
        let mut s = session();
        s.cpu.regs.write(Gpr::Rsp, 8, STACK_BASE + 0x2000);
        let base = 0x4000_0000u64;
        let func1 = base + 0x1100;
        let func2 = base + 0x1000;
        let pad = func1 + 0x80;
        // guest image big enough
        assert!(s.cpu.mem.add(base, vec![0u8; 0x4000]));

        let eh_base = base + 0x3000;
        let ef = multi_frame_eh_frame(base, func1, func2, eh_base);
        s.cpu.mem.write(eh_base, &ef).unwrap();
        // register module + eh_frame + gcc lsda
        let synth = synthetic_func1_lsda(0x1100, 5, 0x1180);
        s.register_gcc_exception_table(base, 0x4000, &synth, base)
            .unwrap();
        s.attach_eh_frame_exception_info(base, &ef, eh_base)
            .unwrap();

        // Stack layout.
        // func1 rsp = S1; call func2 -> retaddr (func1+call_off+1) at S1-8; func2 push rbx; sub rsp,8 -> rsp=S1-16.
        let s1 = STACK_BASE + 0x1800;
        let s2 = s1 - 16;
        let func1_call_off = 5u64;
        let func1_after_call = func1 + func1_call_off + 1; // retaddr pushed by call (call insn len 1 here synthetic)
        // store retaddr func1 -> main at S1-8 (for func1 itself)
        s.cpu.mem.write_u64(s1 - 8, 0x9999).unwrap();
        // func2 pushed rbx: saved rbx at (func2 rsp=S1-8); saved slot at CFA-16 where CFA=S1.
        s.cpu.mem.write_u64(s1 - 16, 0x1122_3344_5566_7788).unwrap(); // saved rbx (func2 pushed at S1-16... CFA-16)
        // func2 -> func1 retaddr at func2's rsp... func1 `call func2` pushed at S1-8.
        // func1 `call func2` retaddr (func1_after_call) at S1-8? func1 rsp=S1; call pushes at S1-8. func2 rsp=S1-8; sub->S1-16; saved rbx at S1-16.
        // retaddr func1->func2 occupies S1-8. CFA_func2=S1. RA at CFA-8=S1-8 -> func1_after_call!
        s.cpu.mem.write_u64(s1 - 8, func1_after_call).unwrap();
        // func1 call-site match_pc = func1 + func1_call_off. LSDA callsite start=func1_off+call_off.
        // func1_after_call = func1 + func1_call_off + 1; match_pc = func1_after_call - 1 = func1 + func1_call_off.
        // our synthetic callsite start=0x1100+call_off=0x1105. func1_call_off=5. match_pc=func1+5. offset=0x1105.

        s.loaded = true;
        // fault in func2
        s.cpu.regs.write(Gpr::Rsp, 8, s2);
        s.cpu.regs.write(Gpr::Rbx, 8, 0); // clobbered in callee
        s.cpu.regs.rip = func2 + 8; // inside func2, after prologue
        let resumed = s.dispatch_registered_exception(func2 + 8).unwrap();
        assert_eq!(resumed, Some(pad), "unwound func2 -> caller func1 catch");
        assert_eq!(s.cpu.regs.rip, pad);
        // callee-saved rbx restored across frames to func1's value...
        // func2 saved rbx at CFA-16; restored to func2's saved value, then func1... func1 no prologue.
        assert_eq!(
            s.cpu.regs.read(Gpr::Rsp, 8),
            s1 + 8,
            "rsp restored to func1 CFA"
        );
    }

    #[test]
    fn cfi_restores_callee_saved_registers_in_caller() {
        // Reuse the multi-frame `.eh_frame`; verify rbx saved by func2 is
        // restored across the unwind to func1's landing pad.
        let surface = HeapSurface::new(64, 64, SurfaceFormat::Rgba8888);
        let mut s = NexArch::new(
            surface,
            &SessionConfig {
                arch: GuestArch::X64,
                ..SessionConfig::default()
            },
        )
        .unwrap();
        s.cpu.regs.write(Gpr::Rsp, 8, STACK_BASE + 0x2000);
        let base = 0x4000_0000u64;
        let func1 = base + 0x1100;
        let func2 = base + 0x1000;
        let pad = func1 + 0x80;
        assert!(s.cpu.mem.add(base, vec![0u8; 0x4000]));
        let eh_base = base + 0x3000;
        let ef = multi_frame_eh_frame(base, func1, func2, eh_base);
        s.cpu.mem.write(eh_base, &ef).unwrap();
        let synth = synthetic_func1_lsda(0x1100, 5, 0x1180);
        s.register_gcc_exception_table(base, 0x4000, &synth, base)
            .unwrap();
        s.attach_eh_frame_exception_info(base, &ef, eh_base)
            .unwrap();

        let s1 = STACK_BASE + 0x1800;
        let s2 = s1 - 16;
        s.cpu.mem.write_u64(s1 - 8, func1 + 6).unwrap();
        s.cpu.mem.write_u64(s1 - 16, 0x1122_3344_5566_7788).unwrap(); // func2 saved rbx @CFA-16
        let saved_rbx = 0x1122_3344_5566_7788u64;
        s.loaded = true;
        s.cpu.regs.write(Gpr::Rsp, 8, s2);
        s.cpu.regs.write(Gpr::Rbx, 8, 0xdead); // clobbered
        s.cpu.regs.rip = func2 + 8;
        let resumed = s.dispatch_registered_exception(func2 + 8).unwrap();
        assert_eq!(resumed, Some(pad));
        assert_eq!(
            s.cpu.regs.read(Gpr::Rbx, 8),
            saved_rbx,
            "callee-saved rbx restored via CFI"
        );
        assert_eq!(s.cpu.regs.read(Gpr::Rsp, 8), s1 + 8);
    }

    #[test]
    fn multiframe_unwinds_to_rtti_typed_catch_in_caller() {
        let mut s = session();
        s.cpu.regs.write(Gpr::Rsp, 8, STACK_BASE + 0x2000);
        let base = 0x4000_0000u64;
        let func1 = base + 0x1100;
        let func2 = base + 0x1000;
        let pad = func1 + 0x80;
        assert!(s.cpu.mem.add(base, vec![0u8; 0x4000]));

        // `.eh_frame`.
        let eh_base = base + 0x3000;
        let ef = multi_frame_eh_frame(base, func1, func2, eh_base);
        s.cpu.mem.write(eh_base, &ef).unwrap();

        // RTTI type_infos in guest memory: Base, Derived(SI->Base), Other.
        let base_ti = base + 0x3400;
        let derived_ti = base + 0x3500;
        let other_ti = base + 0x3600;
        let name_base = base + 0x3700;
        let name_der = base + 0x3710;
        let name_other = base + 0x3720;
        let put_ti = |s: &mut NexArch<HeapSurface>, addr: u64, name: &str, name_addr: u64| {
            s.cpu.mem.write_u64(addr, addr + 0x800).unwrap();
            s.cpu.mem.write_u64(addr + 8, name_addr).unwrap();
            s.cpu.mem.write(name_addr, name.as_bytes()).unwrap();
            s.cpu
                .mem
                .write_u8(name_addr + name.len() as u64, 0)
                .unwrap();
        };
        put_ti(&mut s, base_ti, "4Base", name_base);
        put_ti(&mut s, derived_ti, "7Derived", name_der);
        put_ti(&mut s, other_ti, "5Other", name_other);
        s.cpu.mem.write_u64(derived_ti + 16, base_ti).unwrap(); // __si_class_type_info __base_type

        // Real Itanium func1 LSDA with catch(Base), ttype absptr.
        let lsda_addr = base + 0x3800;
        let mut lsda = vec![0xff, 0x00]; // LP omit, ttype absptr
        let call_off = 5u32;
        let pad_off = 0x1180u32;
        let func1_off = 0x1100u32;
        let cs = [func1_off + call_off, 1, pad_off, 1]; // start,len,lp,action=1
        let actions = [1u8, 0]; // filter=1 (catch type table[0]), next=0
        let slot_off = 3 + 1 + 1 + cs.len() * 4 + 1 + actions.len();
        let ttype_base = lsda_addr + slot_off as u64 + 8;
        let ttype_off = ttype_base - (lsda_addr + 3);
        // re-encode call site as ULEB128
        let mut csb = Vec::new();
        for v in cs {
            uleb(v as u64, &mut csb);
        }
        // fix slot/ttype with correct header len
        let slot_off = 3 + 1 + 1 + csb.len() + 1 + actions.len();
        let ttype_base = lsda_addr + slot_off as u64 + 8;
        let ttype_off = ttype_base - (lsda_addr + 3);
        lsda.truncate(2);
        let mut ttype_off_enc = Vec::new();
        let mut v = ttype_off;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            ttype_off_enc.push(b);
            if v == 0 {
                break;
            }
        }
        lsda.extend_from_slice(&ttype_off_enc);
        lsda.push(0x01);
        lsda.push(csb.len() as u8);
        lsda.extend_from_slice(&csb);
        lsda.push(actions.len() as u8);
        lsda.extend_from_slice(&actions);
        while (lsda_addr + lsda.len() as u64) < lsda_addr + slot_off as u64 {
            lsda.push(0);
        }
        lsda.extend_from_slice(&base_ti.to_le_bytes());
        s.cpu.mem.write(lsda_addr, &lsda).unwrap();

        s.register_gcc_itanium_exception_table(base, 0x4000, &lsda, base, lsda_addr)
            .unwrap();
        s.attach_eh_frame_exception_info(base, &ef, eh_base)
            .unwrap();

        let s1 = STACK_BASE + 0x1800;
        let s2 = s1 - 16;
        s.cpu
            .mem
            .write_u64(s1 - 8, func1 + call_off as u64 + 1)
            .unwrap();
        s.cpu.mem.write_u64(s1 - 16, 0x1122_3344_5566_7788).unwrap();
        s.loaded = true;
        s.cpu.regs.write(Gpr::Rsp, 8, s2);
        s.cpu.regs.rip = func2 + 8;

        // Thrown `Derived` matches `catch (Base&)`.
        s.exception_type_info = Some(derived_ti);
        let resumed = s.dispatch_registered_exception(func2 + 8).unwrap();
        assert_eq!(resumed, Some(pad), "RTTI: Derived matches catch(Base)");

        // Unrelated `Other` does NOT match typed catch(Base), and no catch(...).
        s.exception_type_info = Some(other_ti);
        let resumed = s.dispatch_registered_exception(func2 + 8).unwrap();
        assert_ne!(resumed, Some(pad), "RTTI: unrelated type must not match");
    }

    // ----- WP2.4: scheduling requests honored by the session ----------------

    fn scratch(s: &mut NexArch<HeapSurface>, at: u64) {
        if s.win32.memory.query(at).is_none() {
            s.win32.memory.reserve(at, 0x1000).unwrap();
        }
        if !s.win32.memory.is_committed(at) {
            s.win32
                .memory
                .commit(at, 0x1000, nexarch_common::Protect::ReadWrite)
                .unwrap();
        }
    }

    #[test]
    fn guest_thread_context_get_set_roundtrip() {
        let mut s = session();
        let entry = 0x1_0000u64;
        assert!(s.cpu.mem.add(entry, vec![0x58, 0xf4])); // pop eax ; hlt
        let (cpu_id, handle) = s
            .create_guest_thread("worker", entry, 7, 0x1000, 0, CREATE_SUSPENDED)
            .unwrap();
        let ctx = s
            .win32
            .memory
            .allocate(716, nexarch_common::Protect::ReadWrite)
            .unwrap();
        assert_eq!(s.guest_thread_context(handle, ctx, false), 1);
        // x86 CONTEXT: Eip @184, Esp @196, ContextFlags @0.
        assert_eq!(s.cpu.mem.read_u32(ctx).unwrap(), 0x0001_0007);
        assert_eq!(u64::from(s.cpu.mem.read_u32(ctx + 184).unwrap()), entry);
        assert_ne!(s.cpu.mem.read_u32(ctx + 196).unwrap(), 0);
        // SetThreadContext requires the suspended state and applies Eip.
        s.cpu.mem.write_u32(ctx + 184, (entry + 1) as u32).unwrap();
        assert_eq!(s.guest_thread_context(handle, ctx, true), 1);
        assert_eq!(s.threads.thread(cpu_id).unwrap().regs.rip, entry + 1);
    }

    #[test]
    fn guest_create_thread_thunk_spawns_mapped_cpu_thread() {
        let mut s = session();
        scratch(&mut s, 0x6000_0000);
        let id_ptr = 0x6000_0000u64;
        let entry = 0x1_0000u64;
        assert!(s.cpu.mem.add(entry, vec![0x58, 0xf4])); // pop eax ; hlt
        let thunk = s.install_api_thunk("kernel32.dll", "CreateThread").unwrap();
        // Frame: return, lpThreadAttributes, dwStackSize, lpStartAddress,
        // lpParameter, dwCreationFlags (CREATE_SUSPENDED), lpThreadId.
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        for (i, value) in [
            0x1234u32,
            0,
            0,
            entry as u32,
            42,
            CREATE_SUSPENDED,
            id_ptr as u32,
        ]
        .iter()
        .enumerate()
        {
            s.cpu.mem.write_u32(sp + i as u64 * 4, *value).unwrap();
        }
        s.cpu.regs.rip = thunk;
        s.step().unwrap();
        // Windows + CPU sides both exist and are mapped; created suspended.
        assert_eq!(s.threads.len(), 1);
        let cpu_id = s.threads.current_id().unwrap();
        assert_eq!(s.cpu_win_threads.get(&cpu_id).copied(), Some(2));
        assert_eq!(s.win_thread_id(cpu_id), Some(2));
        assert_eq!(s.cpu_thread_id_for_win(2), Some(cpu_id));
        assert_eq!(
            s.threads.thread(cpu_id).unwrap().state,
            GuestThreadState::Suspended
        );
        assert_eq!(s.cpu.mem.read_u32(id_ptr).unwrap(), 2, "lpThreadId written");
        let handle = s.win32.threads.get(2).unwrap().handle;
        assert_ne!(handle, 0);

        // Resume through the Windows API, apply the request, then run it.
        assert_eq!(
            s.win32
                .call(nexarch_windows::ApiFn::ResumeThread, &[handle]),
            1
        );
        let reqs = s.win32.take_scheduling_requests();
        s.apply_scheduling_requests(reqs);
        assert_eq!(s.step_guest_thread(cpu_id).unwrap(), StepOutcome::Stepped);
        assert_eq!(s.threads.thread(cpu_id).unwrap().regs.read(Gpr::Rax, 4), 42);
        assert_eq!(s.step_guest_thread(cpu_id).unwrap(), StepOutcome::Halted);
    }

    #[test]
    fn guest_wait_parks_worker_until_timeout_or_signal() {
        let mut s = session();
        let entry = 0x1_0000u64;
        assert!(s.cpu.mem.add(entry, vec![0x58, 0xf4])); // pop eax ; hlt
        let (cpu_id, _handle) = s
            .create_guest_thread("worker", entry, 7, 0x1000, 0, 0)
            .unwrap();
        let wid = s.win_thread_id(cpu_id).unwrap();
        let event = s
            .win32
            .call(nexarch_windows::ApiFn::CreateEventA, &[0, 1, 0, 0]);

        // Finite wait: parks the CPU thread; host time advances past it.
        assert!(s.win32.threads.set_current(wid));
        assert_eq!(
            s.win32
                .call(nexarch_windows::ApiFn::WaitForSingleObject, &[event, 100]),
            nexarch_windows::WAIT_TIMEOUT as u64
        );
        let reqs = s.win32.take_scheduling_requests();
        s.apply_scheduling_requests(reqs);
        assert!(s.pending_waits().contains_key(&wid));
        assert_eq!(
            s.threads.thread(cpu_id).unwrap().state,
            GuestThreadState::Blocked
        );
        assert!(
            s.step_guest_thread(cpu_id).is_err(),
            "blocked threads do not run"
        );
        // Wait-chain diagnostics see the parked worker.
        assert!(
            s.wait_chain()
                .iter()
                .any(|e| e.thread_id == wid && !e.satisfied_now)
        );
        s.advance_guest_time_ms(50);
        assert!(s.pending_waits().contains_key(&wid), "50ms < 100ms timeout");
        s.advance_guest_time_ms(60);
        assert!(s.pending_waits().is_empty(), "timeout expired the wait");
        assert!(s.threads.thread(cpu_id).unwrap().is_runnable());

        // Infinite wait: wakes only when the event is signaled.
        assert_eq!(
            s.win32.call(
                nexarch_windows::ApiFn::WaitForSingleObject,
                &[event, u64::from(u32::MAX)]
            ),
            nexarch_windows::WAIT_TIMEOUT as u64
        );
        let reqs = s.win32.take_scheduling_requests();
        s.apply_scheduling_requests(reqs);
        s.advance_guest_time_ms(100_000);
        assert!(
            s.pending_waits().contains_key(&wid),
            "INFINITE never expires"
        );
        assert!(
            s.win32
                .threads
                .set_current(nexarch_windows::ThreadManager::MAIN_THREAD_ID)
        );
        assert_eq!(s.win32.call(nexarch_windows::ApiFn::SetEvent, &[event]), 1);
        let reqs = s.win32.take_scheduling_requests();
        s.apply_scheduling_requests(reqs);
        assert!(s.pending_waits().is_empty());
        assert!(s.threads.thread(cpu_id).unwrap().is_runnable());
        // The worker runs with its parameter intact after both parks.
        assert_eq!(s.step_guest_thread(cpu_id).unwrap(), StepOutcome::Stepped);
        assert_eq!(s.threads.thread(cpu_id).unwrap().regs.read(Gpr::Rax, 4), 7);
    }

    #[test]
    fn guest_tls_attach_and_detach_callbacks_run_on_worker() {
        let mut s = session();
        let callback = 0x5100_0000u64;
        assert!(s.cpu.mem.add(callback, vec![0xb8, 7, 0, 0, 0, 0xc3]));
        s.win32.register_guest_tls_callbacks(GuestTlsCallbackSet {
            module: "fixture.exe".into(),
            callbacks: vec![callback],
        });
        let entry = 0x1_0000u64;
        assert!(s.cpu.mem.add(entry, vec![0x58, 0xf4])); // pop eax ; hlt
        let (cpu_id, handle) = s
            .create_guest_thread("worker", entry, 42, 0x1000, 0, 0)
            .unwrap();
        // THREAD_ATTACH ran on the worker (eax=7), entry point restored.
        let thread = s.threads.thread(cpu_id).unwrap();
        assert_eq!(thread.regs.read(Gpr::Rax, 4), 7);
        assert_eq!(thread.regs.rip, entry);

        // Run the worker, then terminate it via the Windows API.
        assert_eq!(s.step_guest_thread(cpu_id).unwrap(), StepOutcome::Stepped);
        assert_eq!(s.threads.thread(cpu_id).unwrap().regs.read(Gpr::Rax, 4), 42);
        assert!(
            s.win32
                .threads
                .set_current(nexarch_windows::ThreadManager::MAIN_THREAD_ID)
        );
        assert_eq!(
            s.win32
                .call(nexarch_windows::ApiFn::TerminateThread, &[handle, 9]),
            1
        );
        let reqs = s.win32.take_scheduling_requests();
        s.apply_scheduling_requests(reqs);
        // THREAD_DETACH ran (eax=7 again) before CPU termination.
        let thread = s.threads.thread(cpu_id).unwrap();
        assert_eq!(thread.state, GuestThreadState::Terminated);
        assert_eq!(thread.regs.read(Gpr::Rax, 4), 7);
        assert_eq!(
            s.win32
                .threads
                .exit_code(s.win_thread_id(cpu_id).unwrap_or(99)),
            None
        );
        assert_eq!(s.cpu_thread_id_for_win(2), None, "mapping dropped");
    }

    #[test]
    fn worker_thread_dispatches_exit_thread_through_api_thunk() {
        let mut s = session();
        let thunk = s.install_api_thunk("kernel32.dll", "ExitThread").unwrap();
        // The worker's entry point *is* the ExitThread thunk: stepping the
        // worker must dispatch the API in its context and terminate it.
        let (cpu_id, handle) = s
            .create_guest_thread("worker", thunk, 0x55, 0x1000, 0, 0)
            .unwrap();
        let wid = s.win_thread_id(cpu_id).unwrap();
        assert_eq!(s.step_guest_thread(cpu_id).unwrap(), StepOutcome::Stepped);
        assert!(s.win32.threads.is_terminated(wid));
        assert_eq!(
            s.threads.thread(cpu_id).unwrap().state,
            GuestThreadState::Terminated
        );
        assert_eq!(s.win_thread_id(cpu_id), None);
        // GetExitCodeThread still resolves through the (closed-over) handle.
        scratch(&mut s, 0x6000_0000);
        assert_eq!(
            s.win32.call(
                nexarch_windows::ApiFn::GetExitCodeThread,
                &[handle, 0x6000_0000]
            ),
            1
        );
    }

    #[test]
    fn exit_process_thunk_propagates_exit_code() {
        let mut s = session();
        let thunk = s.install_api_thunk("kernel32.dll", "ExitProcess").unwrap();
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        s.cpu.mem.write_u32(sp, 0x1234).unwrap();
        s.cpu.mem.write_u32(sp + 4, 23).unwrap();
        s.cpu.regs.rip = thunk;
        s.step().unwrap();
        assert!(s.halted);
        assert!(s.win32.exited);
        assert_eq!(s.process_exit_code, Some(23));
        assert!(s.win32.threads.all_terminated());
    }

    #[test]
    fn setjmp_longjmp_round_trip_x86() {
        let mut s = session();
        let buf = 0x2_0000u64;
        assert!(s.cpu.mem.add(buf, vec![0u8; 0x1000]));
        s.cpu.regs.write(Gpr::Rsp, 4, 0x20400);
        s.cpu.regs.write(Gpr::Rbp, 4, 0x1111);
        s.cpu.regs.write(Gpr::Rbx, 4, 0x2222);
        s.cpu.regs.write(Gpr::Rdi, 4, 0x3333);
        s.cpu.regs.write(Gpr::Rsi, 4, 0x4444);
        assert_eq!(s.guest_setjmp(buf, 0, 0x20400, 0x5000), 0);
        assert_eq!(s.cpu.mem.read_u32(buf).unwrap(), 0x1111);
        assert_eq!(s.cpu.mem.read_u32(buf + 16).unwrap(), 0x20404);
        assert_eq!(s.cpu.mem.read_u32(buf + 20).unwrap(), 0x5000);
        // Scramble the callee-saved state, then longjmp back to the capture.
        s.cpu.regs.write(Gpr::Rsp, 4, 0x9999);
        s.cpu.regs.write(Gpr::Rbp, 4, 0x9999);
        s.cpu.regs.rip = 0x7777;
        s.guest_longjmp(buf, 42).unwrap();
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 4), 42);
        assert_eq!(s.cpu.regs.read(Gpr::Rsp, 4), 0x20404);
        assert_eq!(s.cpu.regs.read(Gpr::Rbp, 4), 0x1111);
        assert_eq!(s.cpu.regs.rip, 0x5000);
        // longjmp(buf, 0) yields 1, matching C semantics.
        s.guest_longjmp(buf, 0).unwrap();
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 4), 1);
    }

    #[test]
    fn setjmp_longjmp_round_trip_x64() {
        let mut s = session();
        s.arch = GuestArch::X64;
        let buf = 0x2_0000u64;
        assert!(s.cpu.mem.add(buf, vec![0u8; 0x1000]));
        s.cpu.regs.write(Gpr::Rsp, 8, 0x20400);
        s.cpu.regs.write(Gpr::Rbp, 8, 0x1111_2222);
        s.cpu.regs.xmm[6] = [0xa5; 16];
        assert_eq!(s.guest_setjmp(buf, 0, 0x20400, 0x5000), 0);
        assert_eq!(s.cpu.mem.read_u64(buf).unwrap(), 0x1111_2222);
        assert_eq!(s.cpu.mem.read_u64(buf + 8).unwrap(), 0x20408);
        assert_eq!(s.cpu.mem.read_u64(buf + 16).unwrap(), 0x5000);
        s.cpu.regs.xmm[6] = [0; 16];
        s.cpu.regs.rip = 0x7777;
        s.guest_longjmp(buf, 7).unwrap();
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 8), 7);
        assert_eq!(s.cpu.regs.read(Gpr::Rsp, 8), 0x20408);
        assert_eq!(s.cpu.regs.rip, 0x5000);
        assert_eq!(s.cpu.regs.xmm[6], [0xa5; 16]);
    }

    #[test]
    fn create_process_executes_cross_arch_child() {
        let mut s = session();
        let root = std::env::temp_dir().join(format!("nexarch-child-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("child.exe"), minimal_pe(true, 0x1_4000_0000)).unwrap();
        s.win32.set_sandbox_policy(
            nexarch_windows::files::SandboxPolicy::with_root("C:\\", root.clone()),
        );
        let path = s
            .win32
            .memory
            .allocate(32, nexarch_common::Protect::ReadWrite)
            .unwrap();
        s.win32.memory.write(path, b"C:\\child.exe\0").unwrap();
        let proc_info = s
            .win32
            .memory
            .allocate(32, nexarch_common::Protect::ReadWrite)
            .unwrap();
        // x86 call frame: return address followed by ten stack arguments.
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        s.cpu.mem.write_u32(sp, 0x5150).unwrap();
        s.cpu.mem.write_u32(sp + 4, path as u32).unwrap();
        for index in 1..10 {
            s.cpu.mem.write_u32(sp + 4 + 4 * index, 0).unwrap();
        }
        s.cpu.mem.write_u32(sp + 4 + 36, proc_info as u32).unwrap();
        s.call_api("kernel32.dll", "CreateProcessA").unwrap();
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 4), 1, "CreateProcess returned TRUE");
        let h_process = u64::from(s.cpu.mem.read_u32(proc_info).unwrap());
        assert_ne!(
            h_process, 0,
            "proc_info={proc_info:#x} path={path:#x} pi_words={:?} via_win32={:?}",
            [
                s.cpu.mem.read_u32(proc_info).unwrap_or(0),
                s.cpu.mem.read_u32(proc_info + 4).unwrap_or(0),
                s.cpu.mem.read_u32(proc_info + 8).unwrap_or(0),
                s.cpu.mem.read_u32(proc_info + 12).unwrap_or(0),
            ],
            [
                s.win32.memory.read_u32(proc_info).unwrap_or(0),
                s.win32.memory.read_u32(proc_info + 4).unwrap_or(0),
                s.win32.memory.read_u32(proc_info + 8).unwrap_or(0),
                s.win32.memory.read_u32(proc_info + 12).unwrap_or(0),
            ]
        );
        // The x64 child ran in its own sub-session, faulted in its entry
        // point, and was terminated with exit code 1 (_cwait observes it).
        let stat = s
            .win32
            .memory
            .allocate(4, nexarch_common::Protect::ReadWrite)
            .unwrap();
        let pid = s
            .win32
            .dispatch("msvcrt.dll", "_cwait", &[stat, h_process])
            .unwrap();
        assert_ne!(pid, 0);
        assert_eq!(s.win32.memory.read_u32(stat).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn raise_exception_without_handler_terminates() {
        let mut s = session();
        let thunk = s.install_api_thunk("kernel32.dll", "RaiseException").unwrap();
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        s.cpu.mem.write_u32(sp, 0x1234).unwrap();
        s.cpu.mem.write_u32(sp + 4, 0xE000_0001).unwrap(); // code
        s.cpu.mem.write_u32(sp + 8, 0).unwrap(); // flags
        s.cpu.mem.write_u32(sp + 12, 0).unwrap(); // nargs
        s.cpu.mem.write_u32(sp + 16, 0).unwrap(); // args
        s.cpu.regs.rip = thunk;
        s.step().unwrap();
        assert!(s.halted);
        assert_eq!(s.process_exit_code, Some(0xE000_0001));
    }

    fn session64() -> NexArch<HeapSurface> {
        let surface = HeapSurface::new(64, 64, SurfaceFormat::Rgba8888);
        let mut config = SessionConfig::default();
        config.arch = GuestArch::X64;
        NexArch::new(surface, &config).unwrap()
    }

    #[test]
    fn stdcall_arg_bytes_for_sync_and_winsock() {
        use super::x86_stdcall_arg_bytes;
        assert_eq!(
            x86_stdcall_arg_bytes("kernel32.dll", "InitializeConditionVariable"),
            4
        );
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "EnterCriticalSection"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "RaiseException"), 16);
        assert_eq!(x86_stdcall_arg_bytes("ws2_32.dll", "WSAStartup"), 8);
        assert_eq!(x86_stdcall_arg_bytes("ws2_32.dll", "select"), 20);
        assert_eq!(
            x86_stdcall_arg_bytes("kernel32.dll", "SleepConditionVariableCS"),
            12
        );
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "InitializeSRWLock"), 4);
        assert_eq!(
            x86_stdcall_arg_bytes("kernel32.dll", "InitOnceBeginInitialize"),
            16
        );
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "InitOnceComplete"), 12);
        assert_eq!(
            x86_stdcall_arg_bytes("kernel32.dll", "InitOnceExecuteOnce"),
            16
        );
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "RtlAddFunctionTable"), 12);
        assert_eq!(
            x86_stdcall_arg_bytes("kernel32.dll", "RtlDeleteFunctionTable"),
            4
        );
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "RtlPcToFileHeader"), 8);
        assert_eq!(
            x86_stdcall_arg_bytes("kernel32.dll", "RtlInstallFunctionTableCallback"),
            24
        );
    }

    #[test]
    fn stdcall_arg_bytes_for_kernel32_tail() {
        use super::x86_stdcall_arg_bytes;
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "MulDiv"), 12);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GlobalLock"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GlobalUnlock"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "lstrlenW"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "lstrcatW"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "SetErrorMode"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GetProcessAffinityMask"), 12);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "CancelIo"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GetOverlappedResult"), 16);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "CreateToolhelp32Snapshot"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "Process32First"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "Process32NextW"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "DeviceIoControl"), 32);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GetConsoleScreenBufferInfo"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "SetConsoleTextAttribute"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GetSystemPowerStatus"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "SetThreadExecutionState"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "CreateFiber"), 12);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "CreateFiberEx"), 20);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "ConvertThreadToFiber"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "ConvertThreadToFiberEx"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "ConvertFiberToThread"), 0);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "SwitchToFiber"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "DeleteFiber"), 4);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "IsThreadAFiber"), 0);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "CreatePipe"), 16);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "MoveFileA"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "MoveFileW"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "SetFileTime"), 16);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "SetConsoleCtrlHandler"), 8);
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GetProcessTimes"), 20);
        // GetFileType takes one handle argument.
        assert_eq!(x86_stdcall_arg_bytes("kernel32.dll", "GetFileType"), 4);
    }

    #[test]
    fn guest_qsort_and_bsearch_sort_guest_array() {
        let mut s = session();
        // Plain guest code only executes on a loaded session (api hooks
        // would intercept regardless, which is why thunk-only tests pass
        // without this).
        s.loaded = true;
        let base = 0x6000_1000u64;
        scratch(&mut s, base);
        // Comparator (x86 cdecl): cmp(a, b) = *(i32*)a - *(i32*)b.
        let compar = 0x1_0000u64;
        assert!(s.cpu.mem.add(
            compar,
            vec![
                0x8B, 0x44, 0x24, 0x04, // mov eax, [esp+4]
                0x8B, 0x4C, 0x24, 0x08, // mov ecx, [esp+8]
                0x8B, 0x00, // mov eax, [eax]
                0x2B, 0x01, // sub eax, [ecx]
                0xC3, // ret
            ]
        ));
        for (i, v) in [5u32, 2, 9, 1, 7].iter().enumerate() {
            s.cpu.mem.write_u32(base + i as u64 * 4, *v).unwrap();
        }
        // Probe: the comparator itself must return *(a) - *(b) = 9 - 5.
        let direct = s.call_guest_function(compar, &[base + 8, base], s.arch, 1000);
        assert_eq!(direct.unwrap() as u32 as i32, 4);
        let thunk = s
            .install_api_thunk("api-ms-win-crt-utility-l1-1-0.dll", "qsort")
            .unwrap();
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        for (i, value) in [0x1234u64, base, 5, 4, compar].iter().enumerate() {
            s.cpu
                .mem
                .write_u32(sp + i as u64 * 4, *value as u32)
                .unwrap();
        }
        s.cpu.regs.rip = thunk;
        s.step().unwrap();
        let sorted: Vec<u32> = (0..5)
            .map(|i| s.cpu.mem.read_u32(base + i * 4).unwrap())
            .collect();
        assert_eq!(sorted, vec![1, 2, 5, 7, 9]);

        for (key, expect) in [(7u32, base + 12), (4u32, 0)] {
            let key_addr = base + 0x800;
            s.cpu.mem.write_u32(key_addr, key).unwrap();
            // Direct call_api (a second thunk install would collide with
            // the first thunk's page); args start past the return slot.
            let sp = s.cpu.regs.read(Gpr::Rsp, 4);
            for (i, value) in [0x1234u64, key_addr, base, 5, 4, compar].iter().enumerate() {
                s.cpu
                    .mem
                    .write_u32(sp + i as u64 * 4, *value as u32)
                    .unwrap();
            }
            s.call_api("api-ms-win-crt-utility-l1-1-0.dll", "bsearch")
                .unwrap();
            assert_eq!(s.cpu.regs.read(Gpr::Rax, 4), expect, "key={key}");
        }
    }

    #[test]
    fn call_guest_function_returns_api_value() {
        let mut s = session();
        let expected = s
            .win32
            .dispatch("kernel32.dll", "GetCurrentProcessId", &[])
            .unwrap();
        let thunk = s
            .install_api_thunk("kernel32.dll", "GetCurrentProcessId")
            .unwrap();
        let value = s.call_guest_function(thunk, &[], s.arch, 1000).unwrap();
        assert_eq!(value, expected);
    }

    #[test]
    fn swapchain_present_reaches_the_surface() {
        let mut s = session();
        s.draw(nexarch_graphics::D3DCommand::Clear {
            color: gfx_core::Rgba8::rgb(1, 2, 3),
        })
        .unwrap();
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        for (i, value) in [0x1234u64, 0, 0, 0].iter().enumerate() {
            s.cpu
                .mem
                .write_u32(sp + 4 * i as u64, *value as u32)
                .unwrap();
        }
        let before = s.surface().presents();
        s.call_api("dxgi.dll", "Present").unwrap();
        assert!(s.surface().presents() > before);
    }

    #[test]
    fn d3d11_render_to_texture_copies_back_on_present() {
        let mut s = session64();
        let alloc = |s: &mut NexArch<HeapSurface>, size: u64| {
            s.win32
                .memory
                .allocate(size, nexarch_common::Protect::ReadWrite)
                .unwrap()
        };
        let device_out = alloc(&mut s, 8);
        let context_out = alloc(&mut s, 8);
        assert_eq!(
            s.win32.dispatch(
                "d3d11.dll",
                "D3D11CreateDevice",
                &[0, 0, 0, 0, 0, 0, 7, device_out, 0, context_out],
            ),
            Some(0)
        );
        let device = s.win32.memory.read_u64(device_out).unwrap();
        let context = s.win32.memory.read_u64(context_out).unwrap();
        // 64x64 RGBA8 texture (matches the session surface size).
        let desc = alloc(&mut s, 48);
        for (offset, value) in [(0u64, 64u32), (4, 64), (8, 1), (12, 1), (16, 28)] {
            s.win32.memory.write_u32(desc + offset, value).unwrap();
        }
        let tex_out = alloc(&mut s, 8);
        assert_eq!(
            s.win32
                .dispatch("d3d11.dll", "ID3D11Device::CreateTexture2D", &[device, desc, 0, tex_out]),
            Some(0)
        );
        let tex = s.win32.memory.read_u64(tex_out).unwrap();
        assert_ne!(tex, 0);
        let rtv_out = alloc(&mut s, 8);
        assert_eq!(
            s.win32.dispatch(
                "d3d11.dll",
                "ID3D11Device::CreateRenderTargetView",
                &[device, tex, 0, rtv_out],
            ),
            Some(0)
        );
        let rtv = s.win32.memory.read_u64(rtv_out).unwrap();
        let rtv_arr = alloc(&mut s, 8);
        s.win32.memory.write_u64(rtv_arr, rtv).unwrap();
        assert_eq!(
            s.win32.dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::OMSetRenderTargets",
                &[context, 1, rtv_arr, 0],
            ),
            Some(0)
        );
        let color = alloc(&mut s, 16);
        for (i, value) in [1.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
            s.win32
                .memory
                .write_u32(color + i as u64 * 4, value.to_bits())
                .unwrap();
        }
        assert_eq!(
            s.win32.dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::ClearRenderTargetView",
                &[context, rtv, color],
            ),
            Some(0)
        );
        s.call_api("dxgi.dll", "Present").unwrap();
        // Map the texture back and check the first pixel is opaque red.
        let mapped_out = alloc(&mut s, 16);
        assert_eq!(
            s.win32.dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::Map",
                &[context, tex, 0, 1, 0, mapped_out],
            ),
            Some(0)
        );
        let pdata = s.win32.memory.read_u64(mapped_out).unwrap();
        assert_ne!(pdata, 0);
        assert_eq!(s.win32.memory.read_u32(pdata).unwrap(), 0xff00_00ff);
        assert_eq!(
            s.win32
                .dispatch("d3d11.dll", "ID3D11DeviceContext::Unmap", &[context, tex, 0]),
            Some(0)
        );
    }

    #[test]
    fn d3d11_clear_token_presents_to_the_surface() {
        let mut s = session64();
        let device_out = s
            .win32
            .memory
            .allocate(8, nexarch_common::Protect::ReadWrite)
            .unwrap();
        let context_out = s
            .win32
            .memory
            .allocate(8, nexarch_common::Protect::ReadWrite)
            .unwrap();
        assert_eq!(
            s.win32
                .dispatch(
                    "d3d11.dll",
                    "D3D11CreateDevice",
                    &[0, 0, 0, 0, 0, 0, 7, device_out, 0, context_out],
                )
                .unwrap(),
            0
        );
        let context = s.win32.memory.read_u64(context_out).unwrap();
        let color = s
            .win32
            .memory
            .allocate(16, nexarch_common::Protect::ReadWrite)
            .unwrap();
        for (i, value) in [1.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
            s.win32
                .memory
                .write_u32(color + i as u64 * 4, value.to_bits())
                .unwrap();
        }
        assert_eq!(
            s.win32
                .dispatch(
                    "d3d11.dll",
                    "ID3D11DeviceContext::ClearRenderTargetView",
                    &[context, 0x1000, color],
                )
                .unwrap(),
            0
        );
        let before = s.surface().presents();
        s.call_api("dxgi.dll", "Present").unwrap();
        assert!(s.surface().presents() > before);
        // The clear token reached the graphics device: the surface is red.
        let pixel = gfx_core::Rgba8::from_u32(s.surface().pixels_u32()[0]);
        assert_eq!((pixel.r, pixel.g, pixel.b), (255, 0, 0));
    }

    /// MF1 item 1 guest-visible proof: the full D3D12 COM chain —
    /// device → allocator → list → OMSetRenderTargets →
    /// ClearRenderTargetView → Close → ExecuteCommandLists — drains
    /// through `call_api` into the graphics device and presents to the
    /// surface (the D3D11 clear-token test is the same shape for D3D11;
    /// the windows-crate d3d12 unit tests cover COM → translator).
    #[test]
    fn d3d12_command_list_executes_to_the_surface() {
        let mut s = session64();
        let protect = nexarch_common::Protect::ReadWrite;
        let alloc = |s: &mut NexArch<HeapSurface>, size: u64| {
            s.win32.memory.allocate(size, protect).unwrap()
        };
        // x64 vtable slot address for a COM object.
        fn slot_addr(w: &Win32, object: u64, index: usize) -> u64 {
            let vtable = nexarch_windows::d3dcom::read_ptr(w, object);
            nexarch_windows::d3dcom::read_ptr(w, vtable + index as u64 * 8)
        }

        // D3D12CreateDevice: feature level 11_0; IID pointer 0 skips the
        // interface check (the thunk validates only non-null IIDs).
        let device_out = alloc(&mut s, 8);
        assert_eq!(
            s.win32
                .dispatch("d3d12.dll", "D3D12CreateDevice", &[0, 0xb000, 0, device_out])
                .unwrap(),
            0
        );
        let device = s.win32.memory.read_u64(device_out).unwrap();
        assert_ne!(device, 0);

        // Command allocator + command list.
        let alloc_out = alloc(&mut s, 8);
        let create_alloc = slot_addr(&s.win32, device, 9);
        assert_eq!(
            s.win32.call_address(create_alloc, &[device, 0, 0, alloc_out]),
            Some(0)
        );
        let allocator = s.win32.memory.read_u64(alloc_out).unwrap();
        let list_out = alloc(&mut s, 8);
        let create_list = slot_addr(&s.win32, device, 12);
        assert_eq!(
            s.win32.call_address(create_list, &[device, 0, 0, allocator, 0, 0, list_out]),
            Some(0)
        );
        let list = s.win32.memory.read_u64(list_out).unwrap();
        assert_ne!(list, 0);

        // Bind a render target (zeroed RTV array — the emulated clear
        // targets the bound device surface) and clear to opaque red.
        let rtv_array = alloc(&mut s, 8);
        let om_set = slot_addr(&s.win32, list, 46);
        assert_eq!(
            s.win32.call_address(om_set, &[list, 1, rtv_array, 0, 0]),
            Some(0),
            "diagnostics: {:?}",
            s.win32.d3d12.diagnostics()
        );
        let color = alloc(&mut s, 16);
        for (i, value) in [1.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
            s.win32
                .memory
                .write_u32(color + i as u64 * 4, value.to_bits())
                .unwrap();
        }
        let clear_rtv = slot_addr(&s.win32, list, 48);
        assert_eq!(
            s.win32.call_address(clear_rtv, &[list, 0, color, 0, 0]),
            Some(0),
            "diagnostics: {:?}",
            s.win32.d3d12.diagnostics()
        );

        // Close the list, create the queue, execute: the translated
        // commands now sit in the D3D12 state queue.
        let close = slot_addr(&s.win32, list, 9);
        assert_eq!(s.win32.call_address(close, &[list]), Some(0));
        let queue_out = alloc(&mut s, 8);
        let create_queue = slot_addr(&s.win32, device, 8);
        assert_eq!(
            s.win32.call_address(create_queue, &[device, 0, 0, queue_out]),
            Some(0)
        );
        let queue = s.win32.memory.read_u64(queue_out).unwrap();
        let lists = alloc(&mut s, 8);
        s.win32.memory.write_u64(lists, list).unwrap();
        let execute = slot_addr(&s.win32, queue, 10);
        assert_eq!(
            s.win32.call_address(execute, &[queue, 1, lists]),
            Some(0),
            "diagnostics: {:?}",
            s.win32.d3d12.diagnostics()
        );

        // The next API call drains the queue into the graphics device
        // (call_api tail → drain_d3d12_commands); Present shows it.
        s.call_api("kernel32.dll", "GetTickCount").unwrap();
        let before = s.surface().presents();
        s.call_api("dxgi.dll", "Present").unwrap();
        assert!(s.surface().presents() > before);
        let pixel = gfx_core::Rgba8::from_u32(s.surface().pixels_u32()[0]);
        assert_eq!(
            (pixel.r, pixel.g, pixel.b),
            (255, 0, 0),
            "the executed D3D12 clear must reach the surface"
        );
    }

    #[test]
    fn d3d11_viewport_and_scissor_do_not_reject_draws() {
        let mut s = session64();
        let protect = nexarch_common::Protect::ReadWrite;
        let device_out = s.win32.memory.allocate(8, protect).unwrap();
        let context_out = s.win32.memory.allocate(8, protect).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "D3D11CreateDevice",
                &[0, 0, 0, 0, 0, 0, 7, device_out, 0, context_out],
            )
            .unwrap();
        let device = s.win32.memory.read_u64(device_out).unwrap();
        let context = s.win32.memory.read_u64(context_out).unwrap();

        // Vertex shader (invalid DXBC keeps the default material key).
        let bytecode = s.win32.memory.allocate(8, protect).unwrap();
        s.win32.memory.write(bytecode, b"DXBC\0\0\0\0").unwrap();
        let shader_out = s.win32.memory.allocate(8, protect).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11Device::CreateVertexShader",
                &[device, bytecode, 8, 0, shader_out],
            )
            .unwrap();
        let shader = s.win32.memory.read_u64(shader_out).unwrap();

        // Input layout: POSITION float3 @0.
        let name = s.win32.memory.allocate(16, protect).unwrap();
        s.win32.memory.write(name, b"POSITION\0").unwrap();
        let elements = s.win32.memory.allocate(32, protect).unwrap();
        s.win32.memory.write_u64(elements, name).unwrap();
        s.win32.memory.write_u32(elements + 12, 6).unwrap(); // R32G32B32_FLOAT
        let layout_out = s.win32.memory.allocate(8, protect).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11Device::CreateInputLayout",
                &[device, elements, 1, bytecode, 8, layout_out],
            )
            .unwrap();
        let layout = s.win32.memory.read_u64(layout_out).unwrap();

        // Vertex buffer with three vertices.
        let desc = s.win32.memory.allocate(0x20, protect).unwrap();
        s.win32.memory.write_u32(desc, 36).unwrap();
        let buffer_out = s.win32.memory.allocate(8, protect).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11Device::CreateBuffer",
                &[device, desc, 0, buffer_out],
            )
            .unwrap();
        let buffer = s.win32.memory.read_u64(buffer_out).unwrap();
        let mapped = s.win32.memory.allocate(16, protect).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::Map",
                &[context, buffer, 0, 1, 0, mapped],
            )
            .unwrap();
        let data = s.win32.memory.read_u64(mapped).unwrap();
        let mut vertices = Vec::new();
        for vertex in [
            [0.0f32, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
        ] {
            for word in vertex {
                vertices.extend_from_slice(&word.to_bits().to_le_bytes());
            }
        }
        s.win32.memory.write(data, &vertices).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::Unmap",
                &[context, buffer, 0],
            )
            .unwrap();

        // Bind a non-default viewport and a scissor rect, then draw.
        let buffers = s.win32.memory.allocate(8, protect).unwrap();
        s.win32.memory.write_u64(buffers, buffer).unwrap();
        let strides = s.win32.memory.allocate(4, protect).unwrap();
        s.win32.memory.write_u32(strides, 12).unwrap();
        let offsets = s.win32.memory.allocate(4, protect).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::IASetVertexBuffers",
                &[context, 0, 1, buffers, strides, offsets],
            )
            .unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::IASetInputLayout",
                &[context, layout],
            )
            .unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::IASetPrimitiveTopology",
                &[context, 4],
            )
            .unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::VSSetShader",
                &[context, shader, 0, 0],
            )
            .unwrap();
        let viewport = s.win32.memory.allocate(24, protect).unwrap();
        for (i, value) in [4.0f32, 4.0, 16.0, 16.0, 0.0, 1.0].iter().enumerate() {
            s.win32
                .memory
                .write_u32(viewport + i as u64 * 4, value.to_bits())
                .unwrap();
        }
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::RSSetViewports",
                &[context, 1, viewport],
            )
            .unwrap();
        let rect = s.win32.memory.allocate(16, protect).unwrap();
        s.win32.memory.write_u32(rect, 0).unwrap();
        s.win32.memory.write_u32(rect + 8, 32).unwrap();
        s.win32.memory.write_u32(rect + 12, 32).unwrap();
        s.win32
            .dispatch(
                "d3d11.dll",
                "ID3D11DeviceContext::RSSetScissorRects",
                &[context, 1, rect],
            )
            .unwrap();
        s.win32
            .dispatch("d3d11.dll", "ID3D11DeviceContext::Draw", &[context, 3, 0])
            .unwrap();

        // The drain forwards viewport/scissor state but resets both before the
        // draw, so the triangle is accepted by the CPU backend.
        s.drain_d3d11_state();
        assert!(s.graphics.pending_len() > 0);
    }

    #[test]
    fn dialog_box_invokes_the_proc() {
        let mut s = session();
        let proc = s.install_api_thunk("kernel32.dll", "GetTickCount").unwrap();
        assert_eq!(s.guest_dialog_box(0, proc, 0).unwrap(), 0);
        // EndDialog records the result.
        let hwnd = s.win32.user32.create_dialog(0);
        assert_eq!(
            s.win32
                .dispatch("user32.dll", "EndDialog", &[hwnd, 7])
                .unwrap(),
            1
        );
        assert_eq!(s.win32.user32.take_dialog_result(hwnd), Some(7));
    }

    #[test]
    fn enum_windows_calls_the_callback() {
        let mut s = session();
        s.win32.user32.register_class("Test".to_owned(), 0);
        let hwnd = s
            .win32
            .user32
            .create_window("Test".to_owned(), "title".to_owned(), 10, 10, 0);
        assert_ne!(hwnd, 0);
        let callback = s.install_api_thunk("kernel32.dll", "GetTickCount").unwrap();
        assert_eq!(s.guest_enum_windows(callback, 0).unwrap(), 1);
    }

    #[test]
    fn get_proc_address_resolves_builtin_exports() {
        let mut s = session();
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        let name = b"InitializeConditionVariable\0";
        s.cpu.mem.write(sp - 0x100, name).unwrap();
        let address = s.guest_get_proc_address(0x7000_0000, sp - 0x100);
        assert!(address.is_some());
        assert_ne!(address.unwrap(), 0);
        let bad = b"NoSuchExport\0";
        s.cpu.mem.write(sp - 0x80, bad).unwrap();
        assert!(s.guest_get_proc_address(0x7000_0000, sp - 0x80).is_none());
    }

    #[test]
    fn compat_events_aggregate_get_proc_address_misses() {
        let mut s = session();
        let sp = s.cpu.regs.read(Gpr::Rsp, 4);
        let name = b"NoSuchCompatExport\0";
        s.cpu.mem.write(sp - 0x100, name).unwrap();
        // Two misses of the same name aggregate into one event (MF0).
        assert!(s.guest_get_proc_address(0x7000_0000, sp - 0x100).is_none());
        assert!(s.guest_get_proc_address(0x7000_0000, sp - 0x100).is_none());
        let events = s.compat_events();
        assert_eq!(events.len(), 1);
        let event = events.events().next().expect("one event");
        assert_eq!(event.kind, CompatEventKind::UnsupportedApi);
        assert_eq!(event.count, 2);
        assert!(event.key.ends_with("!NoSuchCompatExport"));
    }

    #[test]
    fn compat_events_record_unknown_opcode() {
        let mut s = session();
        // Bare 0F E6 is invalid in x86 (it is a CVT* form only with a
        // 66/F2/F3 prefix) — the decoder reports Opcode::Unknown and the
        // executor maps it to NexError::Unsupported (same fixture as the
        // decoder's own SSE test). Note: 8F/C9 would NOT work — the XOP
        // escape at decoder.rs intercepts 8F with modrm&0x1f >= 8.
        let addr = 0x1_0000;
        assert!(s.cpu.mem.add(addr, vec![0x0f, 0xe6, 0xc0]));
        s.loaded = true;
        s.cpu.regs.rip = addr;
        let _ = s.step();
        let events = s.compat_events();
        assert_eq!(events.len(), 1);
        let event = events.events().next().expect("one event");
        assert_eq!(event.kind, CompatEventKind::UnknownOpcode);
        assert!(
            event.key.starts_with("0fe6c0"),
            "key should lead with the faulting bytes: {}",
            event.key
        );
        assert_eq!(event.count, 1);
    }

    #[test]
    fn compat_events_record_loader_reject() {
        let mut s = session();
        // A truncated MZ header is not a loadable PE.
        assert!(s
            .load("broken.exe", &[0x4d, 0x5a, 0x90, 0x00])
            .is_err());
        let events = s.compat_events();
        assert_eq!(events.len(), 1);
        let event = events.events().next().expect("one event");
        assert_eq!(event.kind, CompatEventKind::LoaderReject);
        assert_eq!(event.key, "broken.exe");
    }

    #[test]
    fn guest_context_round_trip() {
        let mut s = session64();
        let sp = s.cpu.regs.read(Gpr::Rsp, 8);
        let ctx = sp - 0x400;
        s.cpu.mem.write_u64(ctx + 0x78, 1).unwrap(); // Rax
        s.cpu.mem.write_u64(ctx + 0x98, 0x2000).unwrap(); // Rsp
        s.cpu.mem.write_u64(ctx + 0xf8, 0x3000).unwrap(); // Rip
        s.cpu.mem.write(ctx + 0x1a0, &[0x55u8; 16]).unwrap(); // Xmm0
        let mut regs = s.read_guest_context(ctx);
        assert_eq!(regs.gpr[Gpr::Rax.index() as usize], 1);
        assert_eq!(regs.gpr[Gpr::Rsp.index() as usize], 0x2000);
        assert_eq!(regs.rip, 0x3000);
        assert_eq!(regs.xmm[0], [0x55u8; 16]);
        regs.gpr[Gpr::Rbp.index() as usize] = 0x4141;
        regs.rip = 0x9999;
        s.write_guest_context(ctx, &regs);
        assert_eq!(s.cpu.mem.read_u64(ctx + 0xa0).unwrap(), 0x4141); // Rbp
        assert_eq!(s.cpu.mem.read_u64(ctx + 0xf8).unwrap(), 0x9999);
    }

    #[test]
    fn rtl_virtual_unwind_dispatches_without_metadata() {
        let mut s = session64();
        let thunk = s.install_api_thunk("ntdll.dll", "RtlVirtualUnwind").unwrap();
        let sp = s.cpu.regs.read(Gpr::Rsp, 8);
        s.cpu.mem.write_u64(sp, 0x1234).unwrap();
        s.cpu.regs.write(Gpr::Rcx, 8, 0); // HandlerType
        s.cpu.regs.write(Gpr::Rdx, 8, 0); // ImageBase
        s.cpu.regs.write(Gpr::R8, 8, 0x1000); // ControlPc (no module)
        s.cpu.regs.write(Gpr::R9, 8, 0); // FunctionEntry
        s.cpu.mem.write_u64(sp + 0x28, sp).unwrap(); // ContextRecord
        s.cpu.regs.rip = thunk;
        s.step().unwrap();
        assert_eq!(s.cpu.regs.read(Gpr::Rax, 8), 0);
    }

    // ---- Dynamic function tables, RtlPcToFileHeader and INIT_ONCE -------

    /// Minimal valid PE image with no sections, enough for the loader to
    /// register a module the PC-to-module lookup can resolve.
    fn minimal_pe(is64: bool, image_base: u64) -> Vec<u8> {
        const FILE_ALIGN: u32 = 0x200;
        const SECTION_ALIGN: u32 = 0x1000;
        let headers = 0x200usize;
        let mut bytes = vec![0u8; headers];
        bytes[0..2].copy_from_slice(&0x5a4d_u16.to_le_bytes()); // MZ
        bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(&0x0000_4550_u32.to_le_bytes()); // PE\0\0
        let coff = 0x84usize;
        let machine: u16 = if is64 { 0x8664 } else { 0x014c };
        bytes[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
        let opt_size: u16 = if is64 { 0xf0 } else { 0xe0 };
        bytes[coff + 16..coff + 18].copy_from_slice(&opt_size.to_le_bytes());
        bytes[coff + 18..coff + 20].copy_from_slice(&0x0102_u16.to_le_bytes());
        let opt = coff + 20;
        let magic: u16 = if is64 { 0x20b } else { 0x10b };
        bytes[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
        if is64 {
            bytes[opt + 24..opt + 32].copy_from_slice(&image_base.to_le_bytes());
        } else {
            bytes[opt + 28..opt + 32].copy_from_slice(&(image_base as u32).to_le_bytes());
        }
        bytes[opt + 32..opt + 36].copy_from_slice(&SECTION_ALIGN.to_le_bytes());
        bytes[opt + 36..opt + 40].copy_from_slice(&FILE_ALIGN.to_le_bytes());
        bytes[opt + 56..opt + 60].copy_from_slice(&SECTION_ALIGN.to_le_bytes()); // SizeOfImage
        bytes[opt + 60..opt + 64].copy_from_slice(&(headers as u32).to_le_bytes());
        if is64 {
            bytes[opt + 68..opt + 70].copy_from_slice(&2u16.to_le_bytes()); // GUI
        } else {
            bytes[opt + 72..opt + 74].copy_from_slice(&2u16.to_le_bytes());
        }
        let dir_off = if is64 { 112usize } else { 96 };
        bytes[opt + dir_off - 4..opt + dir_off].copy_from_slice(&0u32.to_le_bytes());
        bytes
    }

    #[test]
    fn rtl_pc_to_file_header_resolves_modules_at_both_widths() {
        let mut s = session(); // x86
        let pe = minimal_pe(false, 0x1000_0000);
        let mut mem_view = s.win32.memory.shared_view();
        let base = s
            .loader
            .load_bytes("fixture.exe", &pe, &mut mem_view, &mut s.win32)
            .unwrap();
        assert_eq!(base & 0xfff, 0, "module base is page aligned");
        let out = s
            .win32
            .memory
            .allocate(4, nexarch_common::Protect::ReadWrite)
            .unwrap();
        assert_eq!(s.guest_rtl_pc_to_file_header(base + 0x20, out), base);
        assert_eq!(u64::from(s.cpu.mem.read_u32(out).unwrap()), base);
        // Unmapped PC: returns 0 and clears the out parameter.
        assert_eq!(s.guest_rtl_pc_to_file_header(0xdead_0000, out), 0);
        assert_eq!(s.cpu.mem.read_u32(out).unwrap(), 0);

        let mut s = session64();
        let pe = minimal_pe(true, 0x1_4000_0000);
        let mut mem_view = s.win32.memory.shared_view();
        let base = s
            .loader
            .load_bytes("fixture64.exe", &pe, &mut mem_view, &mut s.win32)
            .unwrap();
        assert_eq!(base & 0xfff, 0, "module base is page aligned");
        let out = s
            .win32
            .memory
            .allocate(8, nexarch_common::Protect::ReadWrite)
            .unwrap();
        assert_eq!(s.guest_rtl_pc_to_file_header(base + 0x30, out), base);
        assert_eq!(s.cpu.mem.read_u64(out).unwrap(), base);
        assert_eq!(s.guest_rtl_pc_to_file_header(0xdead_0000_0000, out), 0);
        assert_eq!(s.cpu.mem.read_u64(out).unwrap(), 0);
    }

    #[test]
    fn rtl_add_function_table_registers_lookup_and_virtual_unwind() {
        let mut s = session64();
        let base = 0x4000_0000u64;
        let mut image = vec![0u8; 0x4000];
        // UNWIND_INFO at +0x2000: version 1, one slot, PUSH_NONVOL rbx.
        image[0x2000..0x2006].copy_from_slice(&[0x01, 4, 1, 0x00, 0x01, 0x30]);
        for (i, value) in [0x1000u32, 0x1100, 0x2000].iter().enumerate() {
            image[0x3000 + i * 4..0x3004 + i * 4].copy_from_slice(&value.to_le_bytes());
        }
        assert!(s.cpu.mem.add(base, image));
        let table = base + 0x3000;

        assert_eq!(
            s.guest_rtl_add_function_table(table, 1, base),
            1,
            "BOOLEAN TRUE"
        );
        // Duplicate registration replaces the earlier copy.
        assert_eq!(s.guest_rtl_add_function_table(table, 1, base), 1);

        let image_base_out = base + 0x3800;
        assert_eq!(
            s.guest_rtl_lookup_function_entry(base + 0x1050, image_base_out),
            table
        );
        assert_eq!(s.cpu.mem.read_u64(image_base_out).unwrap(), base);
        assert_eq!(
            s.guest_rtl_lookup_function_entry(base + 0x2000, image_base_out),
            0
        );

        // RtlVirtualUnwind walks the dynamically registered entry.
        let context = base + 0x3400;
        let stack = base + 0x3600;
        s.cpu.mem.write_u64(context + 0x90, 0).unwrap(); // Rbx
        s.cpu.mem.write_u64(context + 0x98, stack).unwrap(); // Rsp
        s.cpu.mem.write_u64(stack, 0x1122_3344_5566_7788).unwrap();
        s.cpu.mem.write_u64(stack + 8, 0x1234_5678).unwrap();
        let establisher = base + 0x3900;
        let handler_data = base + 0x3908;
        let args = [
            0u64,
            base,
            base + 0x1050,
            table,
            context,
            handler_data,
            establisher,
            0,
        ];
        assert_eq!(s.guest_rtl_virtual_unwind(&args).unwrap(), 0);
        assert_eq!(
            s.cpu.mem.read_u64(context + 0x90).unwrap(),
            0x1122_3344_5566_7788,
            "rbx restored from the dynamic unwind info"
        );
        assert_eq!(s.cpu.mem.read_u64(context + 0xf8).unwrap(), 0x1234_5678);
        assert_eq!(s.cpu.mem.read_u64(context + 0x98).unwrap(), stack + 16);
        assert_eq!(s.cpu.mem.read_u64(establisher).unwrap(), stack + 8);

        // Multiple tables coexist; deletion removes only the named one.
        let base2 = 0x3000_0000u64;
        let mut image2 = vec![0u8; 0x4000];
        image2[0x2000..0x2006].copy_from_slice(&[0x01, 4, 1, 0x00, 0x01, 0x30]);
        for (i, value) in [0x2000u32, 0x2100, 0x3000].iter().enumerate() {
            image2[0x3000 + i * 4..0x3004 + i * 4].copy_from_slice(&value.to_le_bytes());
        }
        assert!(s.cpu.mem.add(base2, image2));
        let table2 = base2 + 0x3000;
        assert_eq!(s.guest_rtl_add_function_table(table2, 1, base2), 1);
        assert_eq!(
            s.guest_rtl_lookup_function_entry(base2 + 0x2050, 0),
            table2
        );
        assert_eq!(s.guest_rtl_delete_function_table(table), 1);
        assert_eq!(s.guest_rtl_lookup_function_entry(base + 0x1050, 0), 0);
        assert_eq!(
            s.guest_rtl_lookup_function_entry(base2 + 0x2050, 0),
            table2
        );
        assert_eq!(s.guest_rtl_delete_function_table(table), 0, "already gone");
        assert_eq!(s.guest_rtl_delete_function_table(table2), 1);

        // RtlInstallFunctionTableCallback: a lazy provider serves entries for
        // a code range without a materialised table.
        s.loaded = true;
        let code_base = 0x2000_0000u64;
        let entry_address = 0x3_0000u64;
        let mut entry = Vec::new();
        for value in [0x1000u32, 0x1100, 0x2000] {
            entry.extend_from_slice(&value.to_le_bytes());
        }
        assert!(s.cpu.mem.add(entry_address, entry));
        let provider = 0x4_0000u64;
        let mut code = vec![0x48, 0xb8]; // mov rax, imm64
        code.extend_from_slice(&entry_address.to_le_bytes());
        code.push(0xc3); // ret
        assert!(s.cpu.mem.add(provider, code));
        let identifier = 0x1_0003u64;
        assert_eq!(
            s.guest_rtl_install_function_table_callback(&[
                identifier,
                code_base,
                0x2000,
                provider,
                0,
                0
            ]),
            1
        );
        let out = base + 0x3c00;
        assert_eq!(
            s.guest_rtl_lookup_function_entry(code_base + 0x1050, out),
            entry_address
        );
        assert_eq!(s.cpu.mem.read_u64(out).unwrap(), code_base);
        assert_eq!(
            s.guest_rtl_lookup_function_entry(0x9000_0000, out),
            0,
            "outside every registered range"
        );
        assert_eq!(s.guest_rtl_delete_function_table(identifier), 1);
        assert_eq!(
            s.guest_rtl_lookup_function_entry(code_base + 0x1050, out),
            0,
            "callback table removed"
        );
    }

    #[test]
    fn rtl_lookup_writes_a_32bit_image_base_on_x86() {
        let mut s = session();
        let base = 0x2000_0000u64;
        let mut image = vec![0u8; 0x3000];
        for (i, value) in [0x1000u32, 0x1100, 0x2000].iter().enumerate() {
            image[0x2000 + i * 4..0x2004 + i * 4].copy_from_slice(&value.to_le_bytes());
        }
        assert!(s.cpu.mem.add(base, image));
        let table = base + 0x2000;
        assert_eq!(s.guest_rtl_add_function_table(table, 1, base), 1);
        let out = base + 0x2800;
        assert_eq!(s.guest_rtl_lookup_function_entry(base + 0x1050, out), table);
        assert_eq!(s.cpu.mem.read_u32(out).unwrap(), base as u32);
    }

    fn alloc(s: &mut NexArch<HeapSurface>, size: u64) -> u64 {
        s.win32
            .memory
            .allocate(size, nexarch_common::Protect::ReadWrite)
            .unwrap()
    }

    #[test]
    fn init_once_parks_waiters_and_runs_the_callback_once() {
        let mut s = session();
        let entry = 0x1_0000u64;
        assert!(s.cpu.mem.add(entry, vec![0x58, 0xf4])); // pop eax ; hlt
        let (t1, _) = s
            .create_guest_thread("one", entry, 0, 0x1000, 0, 0)
            .unwrap();
        let (t2, _) = s
            .create_guest_thread("two", entry, 0, 0x1000, 0, 0)
            .unwrap();
        let w1 = s.win_thread_id(t1).unwrap();
        let w2 = s.win_thread_id(t2).unwrap();
        let once = alloc(&mut s, 8);
        let pending1 = alloc(&mut s, 4);
        let pending2 = alloc(&mut s, 4);
        let ctx1 = alloc(&mut s, 8);
        let ctx2 = alloc(&mut s, 8);

        assert!(s.win32.threads.set_current(w1));
        assert_eq!(s.guest_init_once_begin_initialize(once, 0, pending1, ctx1), 1);
        assert_eq!(s.cpu.mem.read_u32(pending1).unwrap(), 1);

        // The second thread parks on the in-progress initialization.
        assert!(s.win32.threads.set_current(w2));
        assert_eq!(s.guest_init_once_begin_initialize(once, 0, pending2, ctx2), 1);
        assert_eq!(
            s.threads.thread(t2).unwrap().state,
            GuestThreadState::Blocked
        );
        assert_eq!(s.cpu.mem.read_u32(pending2).unwrap(), 0);
        // Check-only on a pending structure reports failure.
        assert_eq!(
            s.guest_init_once_begin_initialize(once, INIT_ONCE_CHECK_ONLY, pending2, ctx2),
            0
        );
        assert_eq!(s.win32.last_error, 87);

        // The initializer completes: the parked waiter gets the context.
        assert!(s.win32.threads.set_current(w1));
        assert_eq!(s.guest_init_once_complete(once, 0, 0xabcd), 1);
        assert!(s.threads.thread(t2).unwrap().is_runnable());
        assert_eq!(s.cpu.mem.read_u32(pending2).unwrap(), 0);
        assert_eq!(s.cpu.mem.read_u32(ctx2).unwrap(), 0xabcd);

        // A later caller sees the completed state.
        assert_eq!(s.guest_init_once_begin_initialize(once, 0, pending1, ctx1), 1);
        assert_eq!(s.cpu.mem.read_u32(pending1).unwrap(), 0);
        assert_eq!(s.cpu.mem.read_u32(ctx1).unwrap(), 0xabcd);

        // ---- InitOnceExecuteOnce runs the guest callback exactly once ----
        s.loaded = true;
        let callback = 0x2_0000u64;
        let counter = 0x6000_0000u64;
        scratch(&mut s, counter);
        let code = [
            0x8b, 0x44, 0x24, 0x0c, // mov eax, [esp+12] (lpContext)
            0xc7, 0x00, 0x78, 0x56, 0x34, 0x12, // mov dword [eax], 0x12345678
            0xff, 0x05, 0x00, 0x00, 0x00, 0x60, // inc dword [0x60000000]
            0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0xc2, 0x0c, 0x00, // ret 12
        ];
        assert!(s.cpu.mem.add(callback, code.to_vec()));
        let once2 = alloc(&mut s, 8);
        let ctx_out = alloc(&mut s, 8);
        assert!(s.win32.threads.set_current(w1));
        assert_eq!(
            s.guest_init_once_execute_once(once2, callback, 0, ctx_out)
                .unwrap(),
            1
        );
        assert_eq!(s.cpu.mem.read_u32(counter).unwrap(), 1);
        assert_eq!(s.cpu.mem.read_u32(ctx_out).unwrap(), 0x1234_5678);
        // Second thread observes completion: callback not entered again.
        assert!(s.win32.threads.set_current(w2));
        assert_eq!(
            s.guest_init_once_execute_once(once2, callback, 0, ctx_out)
                .unwrap(),
            1
        );
        assert_eq!(s.cpu.mem.read_u32(counter).unwrap(), 1);

        // ExecuteOnce parks too when another thread is initializing.
        let once3 = alloc(&mut s, 8);
        let ctx3 = alloc(&mut s, 8);
        assert!(s.win32.threads.set_current(w1));
        assert_eq!(s.guest_init_once_begin_initialize(once3, 0, pending1, ctx1), 1);
        assert!(s.win32.threads.set_current(w2));
        assert_eq!(
            s.guest_init_once_execute_once(once3, callback, 0, ctx3)
                .unwrap(),
            1
        );
        assert_eq!(
            s.threads.thread(t2).unwrap().state,
            GuestThreadState::Blocked
        );
        assert!(s.win32.threads.set_current(w1));
        assert_eq!(s.guest_init_once_complete(once3, 0, 0x55), 1);
        assert!(s.threads.thread(t2).unwrap().is_runnable());
        assert_eq!(s.cpu.mem.read_u32(ctx3).unwrap(), 0x55);
    }

    #[test]
    fn init_once_state_is_pointer_width_aware_on_x64() {
        let mut s = session64();
        let once = alloc(&mut s, 8);
        let pending = alloc(&mut s, 4);
        let context = alloc(&mut s, 8);
        assert!(s
            .win32
            .threads
            .set_current(nexarch_windows::ThreadManager::MAIN_THREAD_ID));
        assert_eq!(s.guest_init_once_begin_initialize(once, 0, pending, context), 1);
        assert_eq!(s.cpu.mem.read_u32(pending).unwrap(), 1);
        assert_eq!(s.cpu.mem.read_u64(once).unwrap(), 1);
        assert_eq!(s.guest_init_once_complete(once, 0, 0x1_2345_6789), 1);
        assert_eq!(s.cpu.mem.read_u64(once).unwrap(), 0x1_2345_6789);
        assert_eq!(s.guest_init_once_begin_initialize(once, 0, pending, context), 1);
        assert_eq!(s.cpu.mem.read_u32(pending).unwrap(), 0);
        assert_eq!(s.cpu.mem.read_u64(context).unwrap(), 0x1_2345_6789);
    }

    #[test]
    fn raise_delivers_to_the_guest_handler_x64() {
        let mut s = session64();
        s.loaded = true;
        // Handler at 0x200000: mov dword ptr [0x200800], ecx; ret
        assert!(s.cpu.mem.add(0x20_0000, vec![0u8; 0x1000]));
        s.cpu
            .mem
            .write(0x20_0000, &[0x89, 0x0c, 0x25, 0x00, 0x08, 0x20, 0x00, 0xc3])
            .unwrap();
        s.win32.crt.signal_handlers.insert(2, 0x20_0000);
        s.cpu.regs.write(Gpr::Rcx, 8, 2);
        s.call_api("msvcrt.dll", "raise").unwrap();
        // The pending-signal drain at the end of the call ran the handler
        // with the signal number as its argument.
        assert_eq!(s.cpu.mem.read_u32(0x20_0800).unwrap(), 2);
    }
}
