//! `nexarch-windows` — Win32/NT compatibility for NexArch.
//!
//! The crate models the parts of a Windows process that translated programs
//! observe: page-granular virtual memory, heaps, kernel handles, threads and
//! synchronization objects, environment/command line, paths, structured
//! exception handling and a dispatchable Win32 export surface.
//!
//! Everything is implemented on the host in Rust. No Windows binary is run
//! and no native DLL is loaded; the PE loader registers guest-visible module
//! bases and thunks through [`Win32::register_native_module`].

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::too_many_arguments)]

pub mod aes;
pub mod api;
pub mod capability;
pub mod crypt32;
pub mod d3d12;
pub mod d3dcom;
pub mod d3d9;
pub mod dsound;
pub mod dinput8;
pub mod eh_frame;
pub mod error_codes;
pub mod exceptions;
pub mod files;
pub mod gcc_lsda;
pub mod gl567;
pub mod glcompat;
pub mod handle;
pub mod heap;
pub mod library;
pub mod memory;
pub mod msvc_eh;
pub mod net;
pub mod opengl;
pub mod path;
pub mod ole;
pub mod process;
pub mod registry;
pub mod rtti;
pub mod scheduling;
pub mod security;
pub mod seh_guest;
pub mod shell32;
pub mod string;
pub mod sync;
pub mod threads;
pub mod time;
pub mod tls;
pub mod trace;
pub mod k32extra;
pub mod crtextra;
pub mod crtmath;
pub mod crtprintf;
pub mod winmm;
pub mod xinput;
pub mod d3d11;
pub mod gdi32;
pub mod unwind;
pub mod user32;
pub mod version;
pub mod d3dperf;
pub mod k32misc;
pub mod setupapi;
pub mod dbghelp;
pub mod winhttp;
pub mod wininet;
pub mod dwmapi;
pub mod iphlpapi;
pub mod shlwapi;
pub mod userenv;
pub mod psapi;
pub mod miscsvc;

pub use api::{
    ApiFn, Environment, FloatReturn, NativeExport, NativeModule, NativeThunk, WaitChainEntry, Win32,
    resolve,
};
pub use capability::{
    ApiCapability, ApiFamily, CAPABILITY_TABLE, CapabilityLookup, CapabilityStatus, CoverageReport,
    FamilyCoverage, coverage_report, lookup_capability,
};
pub use error_codes::*;
pub use exceptions::{
    DispatchOutcome, EXCEPTION_ACCESS_VIOLATION, EXCEPTION_BREAKPOINT,
    EXCEPTION_GUARD_PAGE_VIOLATION, EXCEPTION_ILLEGAL_INSTRUCTION, EXCEPTION_INT_DIVIDE_BY_ZERO,
    EXCEPTION_STACK_OVERFLOW, ExceptionDisposition, ExceptionRecord, SehFrame, SehManager,
    TryOutcome,
};
pub use files::{FileError, FileManager, OpenParams, ResolvedPath, SandboxPolicy, SandboxRoot};
pub use gcc_lsda::{ActionKind, ActionRecord, CallSiteEntry, EhPeEncoding, GccLsda};
pub use gl567::{gl567_context, set_gl567_default_framebuffer_size};
pub use glcompat::{
    COCOS_REQUIRED_SYMBOLS, COCOS_SHADER_NAMES, CpuFramebuffer, DiagCategory, GL_EXTENSIONS_LIST,
    GL_SYMBOLS, GL_THUNK_TABLE, GlCapabilityReport, GlCompat, GlDrawRecord, GlModuleClass,
    GlSymbol, GlSymbolReport, GlSymbolStatus, GlTraceEntry, GlUniformValue, GlslAnalysis, GlslDecl,
    GlslUnsupported, SEPARATE_SUBSYSTEMS, SeparateSubsystem, StructuredDiagnostic,
    analyze_glsl_bytes, analyze_glsl_text, classify_module, dispatch_thunk, glew32_module,
    lookup_gl_symbol, nearest_supported_symbol, normalize_gl_name, opengl_capability_report,
    read_guest_bytes, read_guest_cstring, read_guest_pointers, record_win32_diagnostic,
    register_glcompat_modules, validate_shader_bytes,
};
pub use handle::{HandleTable, KernelObject};
pub use heap::{HeapInfo, HeapManager, HeapStats};
pub use memory::{
    MemoryMap, MemoryMapEntry, MemoryRange, Region, WindowsMemory, WindowsMemoryView,
    guard_page_error, stack_overflow_error,
};
pub use msvc_eh::{
    CXX_MAGIC_VC20, CXX_MAGIC_VC70, IpMapEntry, MsvcFuncInfo, RuntimeFunction, TryBlockMapEntry,
    UnwindCode, UnwindInfo, UnwindStep, find_try_block, parse_func_info, parse_ip_map,
    parse_runtime_function, parse_runtime_functions, parse_try_map, parse_try_map_real,
    parse_unwind_info, parse_unwind_info_real, state_for_rva,
};
pub use opengl::{GlTranslator, arg_bool, arg_f32, arg_f64, arg_i32, arg_u32};
pub use process::{ChildProcess, Process, ProcessParams};
pub use registry::{
    RegError, RegResult, RegType, RegValue, RegistryStore, RegistryValue, join_key_path,
    normalize_key_path, predefined_hive,
};
pub use scheduling::{SCHEDULING_INFINITE, SchedulingRequest, WaitRequest};
pub use seh_guest::{
    CxxAction, CxxUnwindTable, GuestExceptionRecord, GuestSehFrame, SEH_CHAIN_END, install_frame,
    walk_chain,
};
pub use sync::{
    HandleSnapshot, MAXIMUM_WAIT_OBJECTS, SyncManager, SyncStats, WaitMultiple, WaitOutcome,
    result_is_abandoned,
};
pub use threads::{
    CREATE_SUSPENDED, CreateThreadParams, DEFAULT_STACK_SIZE, STILL_ACTIVE, ThreadInfo,
    ThreadManager, ThreadState,
};
pub use tls::{
    GuestTlsCallbackSet, TLS_MINIMUM_AVAILABLE, TLS_OUT_OF_INDEXES, TLS_REASON_PROCESS_ATTACH,
    TLS_REASON_PROCESS_DETACH, TLS_REASON_THREAD_ATTACH, TLS_REASON_THREAD_DETACH, TLS_SLOTS,
    TlsDestructionCallback, TlsManager,
};
pub use trace::{TraceEvent, TraceHook};
pub use unwind::{
    ExceptionFormat, RegisteredModule, UnwindPlan, UnwindRegisters, UnwindRegistry,
    execute_unwind_steps,
};
