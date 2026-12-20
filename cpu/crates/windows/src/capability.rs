//! API capability tables and the coverage report (WP2.5).
//!
//! Every built-in export has a [`ApiCapability`] entry stating its family,
//! module and status.  File and registry APIs are implemented by the
//! WP2.3 sandboxed runtime; remaining unsupported-but-known Win32 exports
//! (condition variables, SRW locks, …) are listed as
//! [`CapabilityStatus::Unsupported`]
//! with the precise `GetLastError` value the dispatch layer reports, so a
//! guest probing for an unimplemented API gets a *precise diagnostic*
//! instead of a generic failure.
//!
//! Families follow the WP2.5 grouping: process / files / registry /
//! library / memory / threading / sync / time / string (plus `Error` for
//! `GetLastError` plumbing).
//!
//! Conventions for implemented APIs (all families):
//! * invalid handles → `ERROR_INVALID_HANDLE` (6), boolean result `FALSE`;
//! * invalid pointers / parameters → `ERROR_INVALID_PARAMETER` (87);
//! * missing modules/exports → `ERROR_MOD_NOT_FOUND` (126) /
//!   `ERROR_PROC_NOT_FOUND` (127);
//! * known-but-unsupported exports → `ERROR_NOT_SUPPORTED` (50);
//! * success clears `GetLastError` to 0, except APIs whose documented
//!   success value is itself an error-style code (`SuspendThread` returns
//!   the previous count, waits return `WAIT_*`, TLS returns index/value).
//!   `SetLastError` never gets clobbered by `GetLastError` itself.

use crate::api::{ApiFn, normalize_export, normalize_module};
use crate::error_codes::ERROR_NOT_SUPPORTED;

/// Win32 API family (WP2.5 grouping).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApiFamily {
    /// Process lifetime, environment, command line, current directory.
    Process,
    /// Files (sandboxed runtime; see capability notes).
    Files,
    /// Registry (sandboxed runtime; see capability notes).
    Registry,
    /// Module loading and lookup.
    Library,
    /// Virtual memory and heaps.
    Memory,
    /// Thread creation/lifetime.
    Threading,
    /// Events, mutexes, semaphores, waits, handle duplication.
    Sync,
    /// Clocks and timers.
    Time,
    /// ANSI/Unicode conversion.
    StringConversion,
    /// `GetLastError` / `SetLastError` plumbing.
    Error,
}

impl ApiFamily {
    /// Stable lowercase family tag used in reports.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Files => "files",
            Self::Registry => "registry",
            Self::Library => "library",
            Self::Memory => "memory",
            Self::Threading => "threading",
            Self::Sync => "sync",
            Self::Time => "time",
            Self::StringConversion => "string",
            Self::Error => "error",
        }
    }
}

/// Implementation status of one export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityStatus {
    /// Fully implemented by the built-in dispatch.
    Implemented,
    /// Recognised stub: dispatch reports the given `GetLastError` value.
    Stub(u32),
    /// Known Win32 export this build does not implement; dispatch reports
    /// the given `GetLastError` value (`ERROR_NOT_SUPPORTED`).
    Unsupported(u32),
}

impl CapabilityStatus {
    /// `GetLastError` value associated with this status (`0` if implemented).
    #[must_use]
    pub const fn last_error(&self) -> u32 {
        match self {
            Self::Implemented => 0,
            Self::Stub(code) | Self::Unsupported(code) => *code,
        }
    }

    /// Short status tag.
    #[must_use]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Stub(_) => "stub",
            Self::Unsupported(_) => "unsupported",
        }
    }
}

/// One row of the capability table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiCapability {
    /// Canonical export name (e.g. `CreateThread`).
    pub name: &'static str,
    /// Owning DLL (usually `kernel32.dll`).
    pub module: &'static str,
    /// WP2.5 family.
    pub family: ApiFamily,
    /// Implementation status.
    pub status: CapabilityStatus,
    /// Built-in implementation, when implemented.
    pub api_fn: Option<ApiFn>,
    /// Precise diagnostic / notes for unsupported entries.
    pub note: &'static str,
}

const fn implemented(name: &'static str, family: ApiFamily, api_fn: ApiFn) -> ApiCapability {
    ApiCapability {
        name,
        module: "kernel32.dll",
        family,
        status: CapabilityStatus::Implemented,
        api_fn: Some(api_fn),
        note: "",
    }
}

const fn unsupported(name: &'static str, family: ApiFamily, note: &'static str) -> ApiCapability {
    ApiCapability {
        name,
        module: "kernel32.dll",
        family,
        status: CapabilityStatus::Unsupported(ERROR_NOT_SUPPORTED),
        api_fn: None,
        note,
    }
}

/// The full capability table: every implemented [`ApiFn`] plus the known
/// unsupported surface, grouped by family in declaration order.
pub static CAPABILITY_TABLE: &[ApiCapability] = &[
    // --- error plumbing -------------------------------------------------
    implemented("GetLastError", ApiFamily::Error, ApiFn::GetLastError),
    implemented("SetLastError", ApiFamily::Error, ApiFn::SetLastError),
    // --- process ---------------------------------------------------------
    implemented(
        "GetCurrentProcess",
        ApiFamily::Process,
        ApiFn::GetCurrentProcess,
    ),
    implemented(
        "GetCurrentProcessId",
        ApiFamily::Process,
        ApiFn::GetCurrentProcessId,
    ),
    implemented("GetProcessId", ApiFamily::Process, ApiFn::GetProcessId),
    implemented("OpenProcess", ApiFamily::Process, ApiFn::OpenProcess),
    implemented(
        "TerminateProcess",
        ApiFamily::Process,
        ApiFn::TerminateProcess,
    ),
    implemented("ExitProcess", ApiFamily::Process, ApiFn::ExitProcess),
    implemented(
        "GetExitCodeProcess",
        ApiFamily::Process,
        ApiFn::GetExitCodeProcess,
    ),
    implemented("CreateProcessA", ApiFamily::Process, ApiFn::CreateProcessA),
    implemented("CreateProcessW", ApiFamily::Process, ApiFn::CreateProcessW),
    implemented("CreateProcessAsUserW", ApiFamily::Process, ApiFn::CreateProcessAsUserW),
    implemented(
        "GetCommandLineA",
        ApiFamily::Process,
        ApiFn::GetCommandLineA,
    ),
    implemented(
        "GetCommandLineW",
        ApiFamily::Process,
        ApiFn::GetCommandLineW,
    ),
    implemented(
        "GetEnvironmentVariableA",
        ApiFamily::Process,
        ApiFn::GetEnvironmentVariableA,
    ),
    implemented(
        "GetEnvironmentVariableW",
        ApiFamily::Process,
        ApiFn::GetEnvironmentVariableW,
    ),
    implemented(
        "SetEnvironmentVariableA",
        ApiFamily::Process,
        ApiFn::SetEnvironmentVariableA,
    ),
    implemented(
        "SetEnvironmentVariableW",
        ApiFamily::Process,
        ApiFn::SetEnvironmentVariableW,
    ),
    implemented(
        "GetCurrentDirectoryA",
        ApiFamily::Process,
        ApiFn::GetCurrentDirectoryA,
    ),
    implemented(
        "GetCurrentDirectoryW",
        ApiFamily::Process,
        ApiFn::GetCurrentDirectoryW,
    ),
    implemented(
        "SetCurrentDirectoryA",
        ApiFamily::Process,
        ApiFn::SetCurrentDirectoryA,
    ),
    implemented(
        "SetCurrentDirectoryW",
        ApiFamily::Process,
        ApiFn::SetCurrentDirectoryW,
    ),
    implemented("GetSystemInfo", ApiFamily::Process, ApiFn::GetSystemInfo),
    implemented(
        "OutputDebugStringA",
        ApiFamily::Process,
        ApiFn::OutputDebugStringA,
    ),
    // --- library ---------------------------------------------------------
    implemented(
        "GetModuleHandleA",
        ApiFamily::Library,
        ApiFn::GetModuleHandleA,
    ),
    implemented(
        "GetModuleHandleW",
        ApiFamily::Library,
        ApiFn::GetModuleHandleW,
    ),
    implemented(
        "GetModuleFileNameA",
        ApiFamily::Library,
        ApiFn::GetModuleFileNameA,
    ),
    implemented(
        "GetModuleFileNameW",
        ApiFamily::Library,
        ApiFn::GetModuleFileNameW,
    ),
    implemented("GetProcAddress", ApiFamily::Library, ApiFn::GetProcAddress),
    implemented("LoadLibraryA", ApiFamily::Library, ApiFn::LoadLibraryA),
    implemented("LoadLibraryW", ApiFamily::Library, ApiFn::LoadLibraryW),
    implemented("FreeLibrary", ApiFamily::Library, ApiFn::FreeLibrary),
    implemented(
        "SetDllDirectoryA",
        ApiFamily::Library,
        ApiFn::SetDllDirectoryA,
    ),
    implemented(
        "SetDllDirectoryW",
        ApiFamily::Library,
        ApiFn::SetDllDirectoryW,
    ),
    implemented(
        "GetDllDirectoryA",
        ApiFamily::Library,
        ApiFn::GetDllDirectoryA,
    ),
    implemented(
        "GetDllDirectoryW",
        ApiFamily::Library,
        ApiFn::GetDllDirectoryW,
    ),
    implemented(
        "AddDllDirectory",
        ApiFamily::Library,
        ApiFn::AddDllDirectory,
    ),
    implemented(
        "RemoveDllDirectory",
        ApiFamily::Library,
        ApiFn::RemoveDllDirectory,
    ),
    implemented(
        "SetDefaultDllDirectories",
        ApiFamily::Library,
        ApiFn::SetDefaultDllDirectories,
    ),
    unsupported(
        "EnumProcessModules",
        ApiFamily::Library,
        "module enumeration via handle is not implemented; use the host module list (Win32::modules)",
    ),
    // --- memory ----------------------------------------------------------
    implemented("VirtualAlloc", ApiFamily::Memory, ApiFn::VirtualAlloc),
    implemented("VirtualFree", ApiFamily::Memory, ApiFn::VirtualFree),
    implemented("VirtualProtect", ApiFamily::Memory, ApiFn::VirtualProtect),
    implemented("VirtualQuery", ApiFamily::Memory, ApiFn::VirtualQuery),
    implemented("HeapCreate", ApiFamily::Memory, ApiFn::HeapCreate),
    implemented("HeapAlloc", ApiFamily::Memory, ApiFn::HeapAlloc),
    implemented("HeapFree", ApiFamily::Memory, ApiFn::HeapFree),
    implemented("HeapReAlloc", ApiFamily::Memory, ApiFn::HeapReAlloc),
    implemented("HeapSize", ApiFamily::Memory, ApiFn::HeapSize),
    implemented("HeapDestroy", ApiFamily::Memory, ApiFn::HeapDestroy),
    implemented("GetProcessHeap", ApiFamily::Memory, ApiFn::GetProcessHeap),
    implemented(
        "GlobalMemoryStatusEx",
        ApiFamily::Memory,
        ApiFn::GlobalMemoryStatusEx,
    ),
    // --- threading -------------------------------------------------------
    implemented("CreateThread", ApiFamily::Threading, ApiFn::CreateThread),
    implemented("SuspendThread", ApiFamily::Threading, ApiFn::SuspendThread),
    implemented("ResumeThread", ApiFamily::Threading, ApiFn::ResumeThread),
    implemented(
        "TerminateThread",
        ApiFamily::Threading,
        ApiFn::TerminateThread,
    ),
    implemented("ExitThread", ApiFamily::Threading, ApiFn::ExitThread),
    implemented(
        "GetExitCodeThread",
        ApiFamily::Threading,
        ApiFn::GetExitCodeThread,
    ),
    implemented(
        "GetCurrentThread",
        ApiFamily::Threading,
        ApiFn::GetCurrentThread,
    ),
    implemented(
        "GetCurrentThreadId",
        ApiFamily::Threading,
        ApiFn::GetCurrentThreadId,
    ),
    implemented("GetThreadId", ApiFamily::Threading, ApiFn::GetThreadId),
    implemented(
        "SetThreadPriority",
        ApiFamily::Threading,
        ApiFn::SetThreadPriority,
    ),
    implemented(
        "GetThreadPriority",
        ApiFamily::Threading,
        ApiFn::GetThreadPriority,
    ),
    implemented(
        "SwitchToThread",
        ApiFamily::Threading,
        ApiFn::SwitchToThread,
    ),
    implemented(
        "SetThreadDescription",
        ApiFamily::Threading,
        ApiFn::SetThreadDescription,
    ),
    implemented(
        "GetThreadDescription",
        ApiFamily::Threading,
        ApiFn::GetThreadDescription,
    ),
    implemented(
        "QueueUserWorkItem",
        ApiFamily::Threading,
        ApiFn::QueueUserWorkItem,
    ),
    implemented("TlsAlloc", ApiFamily::Threading, ApiFn::TlsAlloc),
    implemented("TlsFree", ApiFamily::Threading, ApiFn::TlsFree),
    implemented("TlsSetValue", ApiFamily::Threading, ApiFn::TlsSetValue),
    implemented("TlsGetValue", ApiFamily::Threading, ApiFn::TlsGetValue),
    // --- sync ------------------------------------------------------------
    implemented("CreateEventA", ApiFamily::Sync, ApiFn::CreateEventA),
    implemented("CreateEventW", ApiFamily::Sync, ApiFn::CreateEventW),
    implemented("SetEvent", ApiFamily::Sync, ApiFn::SetEvent),
    implemented("ResetEvent", ApiFamily::Sync, ApiFn::ResetEvent),
    implemented("PulseEvent", ApiFamily::Sync, ApiFn::PulseEvent),
    implemented("OpenEventA", ApiFamily::Sync, ApiFn::OpenEventA),
    implemented("OpenEventW", ApiFamily::Sync, ApiFn::OpenEventW),
    implemented("CreateMutexA", ApiFamily::Sync, ApiFn::CreateMutexA),
    implemented("CreateMutexW", ApiFamily::Sync, ApiFn::CreateMutexW),
    implemented("OpenMutexA", ApiFamily::Sync, ApiFn::OpenMutexA),
    implemented("OpenMutexW", ApiFamily::Sync, ApiFn::OpenMutexW),
    implemented("ReleaseMutex", ApiFamily::Sync, ApiFn::ReleaseMutex),
    implemented("CreateSemaphoreA", ApiFamily::Sync, ApiFn::CreateSemaphoreA),
    implemented("CreateSemaphoreW", ApiFamily::Sync, ApiFn::CreateSemaphoreW),
    implemented("OpenSemaphoreA", ApiFamily::Sync, ApiFn::OpenSemaphoreA),
    implemented("OpenSemaphoreW", ApiFamily::Sync, ApiFn::OpenSemaphoreW),
    implemented("ReleaseSemaphore", ApiFamily::Sync, ApiFn::ReleaseSemaphore),
    implemented(
        "InitializeCriticalSection",
        ApiFamily::Sync,
        ApiFn::InitializeCriticalSection,
    ),
    implemented(
        "InitializeCriticalSectionAndSpinCount",
        ApiFamily::Sync,
        ApiFn::InitializeCriticalSectionAndSpinCount,
    ),
    implemented(
        "EnterCriticalSection",
        ApiFamily::Sync,
        ApiFn::EnterCriticalSection,
    ),
    implemented(
        "LeaveCriticalSection",
        ApiFamily::Sync,
        ApiFn::LeaveCriticalSection,
    ),
    implemented(
        "DeleteCriticalSection",
        ApiFamily::Sync,
        ApiFn::DeleteCriticalSection,
    ),
    implemented(
        "TryEnterCriticalSection",
        ApiFamily::Sync,
        ApiFn::TryEnterCriticalSection,
    ),
    implemented(
        "AcquireSRWLockExclusive",
        ApiFamily::Sync,
        ApiFn::AcquireSRWLockExclusive,
    ),
    implemented(
        "ReleaseSRWLockExclusive",
        ApiFamily::Sync,
        ApiFn::ReleaseSRWLockExclusive,
    ),
    implemented(
        "AcquireSRWLockShared",
        ApiFamily::Sync,
        ApiFn::AcquireSRWLockShared,
    ),
    implemented(
        "ReleaseSRWLockShared",
        ApiFamily::Sync,
        ApiFn::ReleaseSRWLockShared,
    ),
    implemented(
        "TryAcquireSRWLockExclusive",
        ApiFamily::Sync,
        ApiFn::TryAcquireSRWLockExclusive,
    ),
    implemented(
        "TryAcquireSRWLockShared",
        ApiFamily::Sync,
        ApiFn::TryAcquireSRWLockShared,
    ),
    implemented(
        "InitializeSRWLock",
        ApiFamily::Sync,
        ApiFn::InitializeSRWLock,
    ),
    implemented(
        "WaitForSingleObject",
        ApiFamily::Sync,
        ApiFn::WaitForSingleObject,
    ),
    implemented(
        "WaitForMultipleObjects",
        ApiFamily::Sync,
        ApiFn::WaitForMultipleObjects,
    ),
    implemented("CloseHandle", ApiFamily::Sync, ApiFn::CloseHandle),
    implemented("DuplicateHandle", ApiFamily::Sync, ApiFn::DuplicateHandle),
    implemented(
        "InitializeConditionVariable",
        ApiFamily::Sync,
        ApiFn::InitializeConditionVariable,
    ),
    implemented(
        "SleepConditionVariableCS",
        ApiFamily::Sync,
        ApiFn::SleepConditionVariableCs,
    ),
    implemented(
        "SleepConditionVariableSRW",
        ApiFamily::Sync,
        ApiFn::SleepConditionVariableSrw,
    ),
    implemented(
        "WakeConditionVariable",
        ApiFamily::Sync,
        ApiFn::WakeConditionVariable,
    ),
    implemented(
        "WakeAllConditionVariable",
        ApiFamily::Sync,
        ApiFn::WakeAllConditionVariable,
    ),
    implemented("EncodePointer", ApiFamily::Sync, ApiFn::EncodePointer),
    implemented("DecodePointer", ApiFamily::Sync, ApiFn::DecodePointer),
    implemented("WSAStartup", ApiFamily::Sync, ApiFn::WsaStartup),
    implemented("WSACleanup", ApiFamily::Sync, ApiFn::WsaCleanup),
    implemented("WSAGetLastError", ApiFamily::Sync, ApiFn::WsaGetLastError),
    implemented("WSASetLastError", ApiFamily::Sync, ApiFn::WsaSetLastError),
    implemented("__WSAFDIsSet", ApiFamily::Sync, ApiFn::WsaFdIsSet),
    implemented("htons", ApiFamily::Sync, ApiFn::Htons),
    implemented("htonl", ApiFamily::Sync, ApiFn::Htonl),
    implemented("ntohs", ApiFamily::Sync, ApiFn::Ntohs),
    implemented("ntohl", ApiFamily::Sync, ApiFn::Ntohl),
    implemented("socket", ApiFamily::Sync, ApiFn::Socket),
    implemented("closesocket", ApiFamily::Sync, ApiFn::CloseSocket),
    implemented("ioctlsocket", ApiFamily::Sync, ApiFn::IoctlSocket),
    implemented("select", ApiFamily::Sync, ApiFn::Select),
    implemented("WSACreateEvent", ApiFamily::Sync, ApiFn::WsaCreateEvent),
    implemented("WSACloseEvent", ApiFamily::Sync, ApiFn::WsaCloseEvent),
    implemented("WSASetEvent", ApiFamily::Sync, ApiFn::WsaSetEvent),
    implemented("WSAResetEvent", ApiFamily::Sync, ApiFn::WsaResetEvent),
    implemented("WSAEventSelect", ApiFamily::Sync, ApiFn::WsaEventSelect),
    implemented("connect", ApiFamily::Sync, ApiFn::Connect),
    implemented("send", ApiFamily::Sync, ApiFn::Send),
    implemented("recv", ApiFamily::Sync, ApiFn::Recv),
    implemented("shutdown", ApiFamily::Sync, ApiFn::Shutdown),
    implemented("bind", ApiFamily::Sync, ApiFn::Bind),
    implemented("listen", ApiFamily::Sync, ApiFn::Listen),
    implemented("accept", ApiFamily::Sync, ApiFn::Accept),
    implemented("setsockopt", ApiFamily::Sync, ApiFn::SetSockOpt),
    implemented("getsockopt", ApiFamily::Sync, ApiFn::GetSockOpt),
    implemented("getpeername", ApiFamily::Sync, ApiFn::GetPeerName),
    implemented("getsockname", ApiFamily::Sync, ApiFn::GetSockName),
    implemented("WSASend", ApiFamily::Sync, ApiFn::WsaSend),
    implemented("WSARecv", ApiFamily::Sync, ApiFn::WsaRecv),
    implemented("WSASocketA", ApiFamily::Sync, ApiFn::WsaSocketA),
    implemented("WSASocketW", ApiFamily::Sync, ApiFn::WsaSocketW),
    implemented(
        "WSADuplicateSocketW",
        ApiFamily::Sync,
        ApiFn::WsaDuplicateSocketW,
    ),
    implemented("WSASendTo", ApiFamily::Sync, ApiFn::WsaSendTo),
    implemented("WSARecvFrom", ApiFamily::Sync, ApiFn::WsaRecvFrom),
    implemented(
        "WSAAddressToStringA",
        ApiFamily::Sync,
        ApiFn::WsaAddressToStringA,
    ),
    implemented(
        "WSAAddressToStringW",
        ApiFamily::Sync,
        ApiFn::WsaAddressToStringW,
    ),
    implemented(
        "WSAStringToAddressA",
        ApiFamily::Sync,
        ApiFn::WsaStringToAddressA,
    ),
    implemented(
        "WSAStringToAddressW",
        ApiFamily::Sync,
        ApiFn::WsaStringToAddressW,
    ),
    implemented("GetNameInfoW", ApiFamily::Sync, ApiFn::GetNameInfoW),
    implemented(
        "GetAddrInfoExCancel",
        ApiFamily::Sync,
        ApiFn::GetAddrInfoExCancel,
    ),
    implemented("inet_ntop", ApiFamily::Sync, ApiFn::InetNtop),
    implemented("inet_pton", ApiFamily::Sync, ApiFn::InetPton),
    implemented(
        "WSAGetOverlappedResult",
        ApiFamily::Sync,
        ApiFn::WsaGetOverlappedResult,
    ),
    implemented(
        "WSAEnumProtocolsW",
        ApiFamily::Sync,
        ApiFn::WsaEnumProtocolsW,
    ),
    implemented(
        "WSAAsyncGetHostByName",
        ApiFamily::Sync,
        ApiFn::WsaAsyncGetHostByName,
    ),
    implemented(
        "WSACancelAsyncRequest",
        ApiFamily::Sync,
        ApiFn::WsaCancelAsyncRequest,
    ),
    implemented(
        "WSASendDisconnect",
        ApiFamily::Sync,
        ApiFn::WsaSendDisconnect,
    ),
    implemented("WSAHtonl", ApiFamily::Sync, ApiFn::WsaHtonl),
    implemented("FreeAddrInfoExW", ApiFamily::Sync, ApiFn::FreeAddrInfoExW),
    implemented("sendto", ApiFamily::Sync, ApiFn::SendTo),
    implemented("recvfrom", ApiFamily::Sync, ApiFn::RecvFrom),
    implemented("CoInitialize", ApiFamily::Sync, ApiFn::CoInitialize),
    implemented("CoInitializeEx", ApiFamily::Sync, ApiFn::CoInitializeEx),
    implemented("CoUninitialize", ApiFamily::Sync, ApiFn::CoUninitialize),
    implemented("CoCreateGuid", ApiFamily::Sync, ApiFn::CoCreateGuid),
    implemented("CoTaskMemAlloc", ApiFamily::Sync, ApiFn::CoTaskMemAlloc),
    implemented("CoTaskMemFree", ApiFamily::Sync, ApiFn::CoTaskMemFree),
    implemented("CoTaskMemRealloc", ApiFamily::Sync, ApiFn::CoTaskMemRealloc),
    implemented("StringFromGUID2", ApiFamily::Sync, ApiFn::StringFromGuid2),
    implemented("SysAllocString", ApiFamily::Sync, ApiFn::SysAllocString),
    implemented("SysAllocStringLen", ApiFamily::Sync, ApiFn::SysAllocStringLen),
    implemented("SysFreeString", ApiFamily::Sync, ApiFn::SysFreeString),
    implemented("SysStringLen", ApiFamily::Sync, ApiFn::SysStringLen),
    implemented("VariantInit", ApiFamily::Sync, ApiFn::VariantInit),
    implemented("VariantClear", ApiFamily::Sync, ApiFn::VariantClear),
    implemented("IIDFromString", ApiFamily::Sync, ApiFn::IidFromString),
    implemented("CoCreateInstance", ApiFamily::Sync, ApiFn::CoCreateInstance),
    implemented("VariantChangeType", ApiFamily::Sync, ApiFn::VariantChangeType),
    implemented("GetErrorInfo", ApiFamily::Sync, ApiFn::GetErrorInfo),
    implemented("SetErrorInfo", ApiFamily::Sync, ApiFn::SetErrorInfo),
    implemented("InitializeSListHead", ApiFamily::Sync, ApiFn::InitializeSListHead),
    implemented(
        "WaitForSingleObjectEx",
        ApiFamily::Sync,
        ApiFn::WaitForSingleObjectEx,
    ),
    implemented("getaddrinfo", ApiFamily::Sync, ApiFn::GetAddrInfo),
    implemented("freeaddrinfo", ApiFamily::Sync, ApiFn::FreeAddrInfo),
    implemented(
        "WSAWaitForMultipleEvents",
        ApiFamily::Sync,
        ApiFn::WsaWaitForMultipleEvents,
    ),
    implemented(
        "WSAEnumNetworkEvents",
        ApiFamily::Sync,
        ApiFn::WsaEnumNetworkEvents,
    ),
    implemented("WSAIoctl", ApiFamily::Sync, ApiFn::WsaIoctl),
    implemented("getnameinfo", ApiFamily::Sync, ApiFn::GetNameInfo),
    implemented("gethostname", ApiFamily::Sync, ApiFn::GetHostName),
    implemented("getprotobyname", ApiFamily::Sync, ApiFn::GetProtoByName),
    implemented("getservbyname", ApiFamily::Sync, ApiFn::GetServByName),
    implemented("getservbyport", ApiFamily::Sync, ApiFn::GetServByPort),
    implemented("gethostbyname", ApiFamily::Sync, ApiFn::GetHostByName),
    implemented("gethostbyaddr", ApiFamily::Sync, ApiFn::GetHostByAddr),
    implemented("inet_addr", ApiFamily::Sync, ApiFn::InetAddr),
    implemented("inet_ntoa", ApiFamily::Sync, ApiFn::InetNtoa),
    implemented("GetAddrInfoExW", ApiFamily::Sync, ApiFn::GetAddrInfoExW),
    implemented("FreeAddrInfoEx", ApiFamily::Sync, ApiFn::FreeAddrInfoEx),
    implemented("ImmGetContext", ApiFamily::Sync, ApiFn::ImmGetContext),
    implemented("ImmReleaseContext", ApiFamily::Sync, ApiFn::ImmReleaseContext),
    implemented("ImmAssociateContext", ApiFamily::Sync, ApiFn::ImmAssociateContext),
    implemented("ImmAssociateContextEx", ApiFamily::Sync, ApiFn::ImmAssociateContextEx),
    implemented(
        "ImmGetCompositionStringW",
        ApiFamily::Sync,
        ApiFn::ImmGetCompositionStringW,
    ),
    implemented(
        "ImmSetCompositionStringW",
        ApiFamily::Sync,
        ApiFn::ImmSetCompositionStringW,
    ),
    implemented("ImmNotifyIME", ApiFamily::Sync, ApiFn::ImmNotifyIme),
    implemented("ImmSetCandidateWindow", ApiFamily::Sync, ApiFn::ImmSetCandidateWindow),
    implemented("ImmGetCandidateListW", ApiFamily::Sync, ApiFn::ImmGetCandidateListW),
    implemented(
        "ImmSetCompositionWindow",
        ApiFamily::Sync,
        ApiFn::ImmSetCompositionWindow,
    ),
    implemented("ImmGetConversionStatus", ApiFamily::Sync, ApiFn::ImmGetConversionStatus),
    implemented("ImmGetIMEFileNameA", ApiFamily::Sync, ApiFn::ImmGetImeFileNameA),
    implemented("ImmSetOpenStatus", ApiFamily::Sync, ApiFn::ImmSetOpenStatus),
    implemented("SHGetFolderPathW", ApiFamily::Sync, ApiFn::ShGetFolderPathW),
    implemented("SHGetKnownFolderPath", ApiFamily::Sync, ApiFn::ShGetKnownFolderPath),
    implemented("ShellExecuteA", ApiFamily::Sync, ApiFn::ShellExecuteA),
    implemented("ShellExecuteW", ApiFamily::Sync, ApiFn::ShellExecuteW),
    implemented("HidD_GetAttributes", ApiFamily::Sync, ApiFn::HiddGetAttributes),
    implemented("HidD_GetHidGuid", ApiFamily::Sync, ApiFn::HiddGetHidGuid),
    implemented(
        "HidD_GetManufacturerString",
        ApiFamily::Sync,
        ApiFn::HiddGetManufacturerString,
    ),
    implemented(
        "HidD_GetProductString",
        ApiFamily::Sync,
        ApiFn::HiddGetProductString,
    ),
    implemented(
        "HidD_GetSerialNumberString",
        ApiFamily::Sync,
        ApiFn::HiddGetSerialNumberString,
    ),
    implemented(
        "HidD_GetPreparsedData",
        ApiFamily::Sync,
        ApiFn::HiddGetPreparsedData,
    ),
    implemented(
        "HidD_FreePreparsedData",
        ApiFamily::Sync,
        ApiFn::HiddFreePreparsedData,
    ),
    implemented("HidP_GetCaps", ApiFamily::Sync, ApiFn::HidpGetCaps),
    implemented("HidP_GetButtonCaps", ApiFamily::Sync, ApiFn::HidpGetButtonCaps),
    implemented("HidP_GetValueCaps", ApiFamily::Sync, ApiFn::HidpGetValueCaps),
    implemented(
        "HidP_MaxDataListLength",
        ApiFamily::Sync,
        ApiFn::HidpMaxDataListLength,
    ),
    implemented("HidP_GetData", ApiFamily::Sync, ApiFn::HidpGetData),
    implemented(
        "HidP_SetUsageValue",
        ApiFamily::Sync,
        ApiFn::HidpSetUsageValue,
    ),
    implemented("HidP_SetUsages", ApiFamily::Sync, ApiFn::HidpSetUsages),
    implemented("CryptAcquireContextA", ApiFamily::Sync, ApiFn::CryptAcquireContextA),
    implemented("CryptAcquireContextW", ApiFamily::Sync, ApiFn::CryptAcquireContextW),
    implemented("CryptReleaseContext", ApiFamily::Sync, ApiFn::CryptReleaseContext),
    implemented("CryptGenRandom", ApiFamily::Sync, ApiFn::CryptGenRandom),
    implemented("CryptCreateHash", ApiFamily::Sync, ApiFn::CryptCreateHash),
    implemented("CryptHashData", ApiFamily::Sync, ApiFn::CryptHashData),
    implemented("CryptGetHashParam", ApiFamily::Sync, ApiFn::CryptGetHashParam),
    implemented("CryptDestroyHash", ApiFamily::Sync, ApiFn::CryptDestroyHash),
    implemented("SafeArrayCreate", ApiFamily::Sync, ApiFn::SafeArrayCreate),
    implemented("SafeArrayDestroy", ApiFamily::Sync, ApiFn::SafeArrayDestroy),
    implemented("SafeArrayGetDim", ApiFamily::Sync, ApiFn::SafeArrayGetDim),
    implemented("SafeArrayGetLBound", ApiFamily::Sync, ApiFn::SafeArrayGetLBound),
    implemented("SafeArrayGetUBound", ApiFamily::Sync, ApiFn::SafeArrayGetUBound),
    implemented("SafeArrayPtrOfIndex", ApiFamily::Sync, ApiFn::SafeArrayPtrOfIndex),
    implemented("SafeArrayPutElement", ApiFamily::Sync, ApiFn::SafeArrayPutElement),
    implemented(
        "GetFileVersionInfoSizeA",
        ApiFamily::Library,
        ApiFn::GetFileVersionInfoSizeA,
    ),
    implemented(
        "GetFileVersionInfoSizeW",
        ApiFamily::Library,
        ApiFn::GetFileVersionInfoSizeW,
    ),
    implemented(
        "GetFileVersionInfoA",
        ApiFamily::Library,
        ApiFn::GetFileVersionInfoA,
    ),
    implemented(
        "GetFileVersionInfoW",
        ApiFamily::Library,
        ApiFn::GetFileVersionInfoW,
    ),
    implemented(
        "GetFileVersionInfoSizeExW",
        ApiFamily::Library,
        ApiFn::GetFileVersionInfoSizeExW,
    ),
    implemented(
        "GetFileVersionInfoExW",
        ApiFamily::Library,
        ApiFn::GetFileVersionInfoExW,
    ),
    implemented("VerQueryValueA", ApiFamily::Library, ApiFn::VerQueryValueA),
    implemented("VerQueryValueW", ApiFamily::Library, ApiFn::VerQueryValueW),
    // --- time ------------------------------------------------------------
    implemented("Sleep", ApiFamily::Time, ApiFn::Sleep),
    implemented("GetTickCount", ApiFamily::Time, ApiFn::GetTickCount),
    implemented("GetTickCount64", ApiFamily::Time, ApiFn::GetTickCount64),
    implemented("timeGetTime", ApiFamily::Time, ApiFn::TimeGetTime),
    implemented(
        "QueryPerformanceCounter",
        ApiFamily::Time,
        ApiFn::QueryPerformanceCounter,
    ),
    implemented(
        "QueryPerformanceFrequency",
        ApiFamily::Time,
        ApiFn::QueryPerformanceFrequency,
    ),
    implemented(
        "GetSystemTimeAsFileTime",
        ApiFamily::Time,
        ApiFn::GetSystemTimeAsFileTime,
    ),
    implemented("GetSystemTime", ApiFamily::Time, ApiFn::GetSystemTime),
    implemented("GetLocalTime", ApiFamily::Time, ApiFn::GetLocalTime),
    // --- string ----------------------------------------------------------
    implemented(
        "MultiByteToWideChar",
        ApiFamily::StringConversion,
        ApiFn::MultiByteToWideChar,
    ),
    implemented(
        "WideCharToMultiByte",
        ApiFamily::StringConversion,
        ApiFn::WideCharToMultiByte,
    ),
    // --- files (WP2.3 sandboxed file runtime) ----------------------------
    implemented("CreateFileA", ApiFamily::Files, ApiFn::CreateFileA),
    implemented("CreateFileW", ApiFamily::Files, ApiFn::CreateFileW),
    implemented("ReadFile", ApiFamily::Files, ApiFn::ReadFile),
    implemented("WriteFile", ApiFamily::Files, ApiFn::WriteFile),
    implemented("SetFilePointer", ApiFamily::Files, ApiFn::SetFilePointer),
    implemented(
        "SetFilePointerEx",
        ApiFamily::Files,
        ApiFn::SetFilePointerEx,
    ),
    implemented("GetFileSize", ApiFamily::Files, ApiFn::GetFileSize),
    implemented("GetFileSizeEx", ApiFamily::Files, ApiFn::GetFileSizeEx),
    implemented(
        "GetFileAttributesA",
        ApiFamily::Files,
        ApiFn::GetFileAttributesA,
    ),
    implemented(
        "GetFileAttributesW",
        ApiFamily::Files,
        ApiFn::GetFileAttributesW,
    ),
    implemented(
        "SetFileAttributesA",
        ApiFamily::Files,
        ApiFn::SetFileAttributesA,
    ),
    implemented(
        "SetFileAttributesW",
        ApiFamily::Files,
        ApiFn::SetFileAttributesW,
    ),
    implemented("DeleteFileA", ApiFamily::Files, ApiFn::DeleteFileA),
    implemented("DeleteFileW", ApiFamily::Files, ApiFn::DeleteFileW),
    implemented(
        "CreateDirectoryA",
        ApiFamily::Files,
        ApiFn::CreateDirectoryA,
    ),
    implemented(
        "CreateDirectoryW",
        ApiFamily::Files,
        ApiFn::CreateDirectoryW,
    ),
    implemented(
        "RemoveDirectoryA",
        ApiFamily::Files,
        ApiFn::RemoveDirectoryA,
    ),
    implemented(
        "RemoveDirectoryW",
        ApiFamily::Files,
        ApiFn::RemoveDirectoryW,
    ),
    implemented("GetFileType", ApiFamily::Files, ApiFn::GetFileType),
    implemented(
        "FlushFileBuffers",
        ApiFamily::Files,
        ApiFn::FlushFileBuffers,
    ),
    implemented("SetEndOfFile", ApiFamily::Files, ApiFn::SetEndOfFile),
    implemented(
        "GetFullPathNameA",
        ApiFamily::Files,
        ApiFn::GetFullPathNameA,
    ),
    implemented(
        "GetFullPathNameW",
        ApiFamily::Files,
        ApiFn::GetFullPathNameW,
    ),
    // --- registry (WP2.3 sandboxed registry store) -----------------------
    implemented("RegOpenKeyExA", ApiFamily::Registry, ApiFn::RegOpenKeyExA),
    implemented("RegOpenKeyExW", ApiFamily::Registry, ApiFn::RegOpenKeyExW),
    implemented(
        "RegCreateKeyExA",
        ApiFamily::Registry,
        ApiFn::RegCreateKeyExA,
    ),
    implemented(
        "RegCreateKeyExW",
        ApiFamily::Registry,
        ApiFn::RegCreateKeyExW,
    ),
    implemented("RegCloseKey", ApiFamily::Registry, ApiFn::RegCloseKey),
    implemented("RegCreateKeyA", ApiFamily::Registry, ApiFn::RegCreateKeyA),
    implemented("RegCreateKeyW", ApiFamily::Registry, ApiFn::RegCreateKeyW),
    implemented("RegQueryValueA", ApiFamily::Registry, ApiFn::RegQueryValueA),
    implemented("RegQueryValueW", ApiFamily::Registry, ApiFn::RegQueryValueW),
    implemented("RegFlushKey", ApiFamily::Registry, ApiFn::RegFlushKey),
    implemented(
        "RegQueryInfoKeyA",
        ApiFamily::Registry,
        ApiFn::RegQueryInfoKeyA,
    ),
    implemented(
        "RegQueryInfoKeyW",
        ApiFamily::Registry,
        ApiFn::RegQueryInfoKeyW,
    ),
    implemented(
        "RegConnectRegistryA",
        ApiFamily::Registry,
        ApiFn::RegConnectRegistryA,
    ),
    implemented(
        "RegConnectRegistryW",
        ApiFamily::Registry,
        ApiFn::RegConnectRegistryW,
    ),
    implemented("RegLoadKeyA", ApiFamily::Registry, ApiFn::RegLoadKeyA),
    implemented("RegLoadKeyW", ApiFamily::Registry, ApiFn::RegLoadKeyW),
    implemented("RegSaveKeyA", ApiFamily::Registry, ApiFn::RegSaveKeyA),
    implemented("RegSaveKeyW", ApiFamily::Registry, ApiFn::RegSaveKeyW),
    implemented("GetUserNameA", ApiFamily::Registry, ApiFn::GetUserNameA),
    implemented("GetUserNameW", ApiFamily::Registry, ApiFn::GetUserNameW),
    implemented("RegGetValueA", ApiFamily::Registry, ApiFn::RegGetValueA),
    implemented("RegGetValueW", ApiFamily::Registry, ApiFn::RegGetValueW),
    implemented("RegSetValueExA", ApiFamily::Registry, ApiFn::RegSetValueExA),
    implemented("RegSetValueExW", ApiFamily::Registry, ApiFn::RegSetValueExW),
    implemented("RegSetValueA", ApiFamily::Registry, ApiFn::RegSetValueA),
    implemented("RegSetValueW", ApiFamily::Registry, ApiFn::RegSetValueW),
    implemented(
        "RegQueryValueExA",
        ApiFamily::Registry,
        ApiFn::RegQueryValueExA,
    ),
    implemented(
        "RegQueryValueExW",
        ApiFamily::Registry,
        ApiFn::RegQueryValueExW,
    ),
    implemented(
        "RegDeleteValueA",
        ApiFamily::Registry,
        ApiFn::RegDeleteValueA,
    ),
    implemented(
        "RegDeleteValueW",
        ApiFamily::Registry,
        ApiFn::RegDeleteValueW,
    ),
    implemented("RegDeleteKeyA", ApiFamily::Registry, ApiFn::RegDeleteKeyA),
    implemented("RegDeleteKeyW", ApiFamily::Registry, ApiFn::RegDeleteKeyW),
    implemented(
        "RegDeleteKeyExA",
        ApiFamily::Registry,
        ApiFn::RegDeleteKeyExA,
    ),
    implemented(
        "RegDeleteKeyExW",
        ApiFamily::Registry,
        ApiFn::RegDeleteKeyExW,
    ),
    implemented("RegEnumValueA", ApiFamily::Registry, ApiFn::RegEnumValueA),
    implemented("RegEnumValueW", ApiFamily::Registry, ApiFn::RegEnumValueW),
    implemented("RegEnumKeyExA", ApiFamily::Registry, ApiFn::RegEnumKeyExA),
    implemented("RegEnumKeyExW", ApiFamily::Registry, ApiFn::RegEnumKeyExW),
];

/// Result of probing the capability table for `(module, name)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityLookup {
    /// Implemented built-in; payload is its table row.
    Implemented(&'static ApiCapability),
    /// Known export that this build does not implement (precise `GetLastError`).
    Unsupported(&'static ApiCapability),
    /// Not a known export of a known system module.
    Unknown,
}

impl CapabilityLookup {
    /// `GetLastError` value to report for this lookup.
    #[must_use]
    pub const fn last_error(&self) -> u32 {
        match self {
            Self::Implemented(_) => 0,
            Self::Unsupported(cap) => cap.status.last_error(),
            // Unknown export of a known module → proc-not-found; the caller
            // refines module-vs-proc using its own module table.
            Self::Unknown => crate::error_codes::ERROR_PROC_NOT_FOUND,
        }
    }
}

/// Look up `(module, name)` in the capability table (case-insensitive,
/// stdcall decoration ignored, like [`crate::resolve`]).
#[must_use]
pub fn lookup_capability(module: &str, name: &str) -> CapabilityLookup {
    let module_key = normalize_module(module);
    let export_key = normalize_export(name);
    for cap in CAPABILITY_TABLE {
        if normalize_module(cap.module) == module_key && normalize_export(cap.name) == export_key {
            return match cap.status {
                CapabilityStatus::Implemented => CapabilityLookup::Implemented(cap),
                other => {
                    let _ = other;
                    CapabilityLookup::Unsupported(cap)
                }
            };
        }
    }
    CapabilityLookup::Unknown
}

/// Per-family coverage counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FamilyCoverage {
    /// Family.
    pub family: ApiFamily,
    /// Implemented exports in this family.
    pub implemented: usize,
    /// Known-unsupported exports in this family.
    pub unsupported: usize,
}

/// Aggregated API coverage report, grouped by module-family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageReport {
    /// Total implemented built-ins.
    pub implemented: usize,
    /// Total known-unsupported exports.
    pub unsupported: usize,
    /// Per-family breakdown (all families present, name order).
    pub families: Vec<FamilyCoverage>,
}

impl CoverageReport {
    /// Total rows in the report.
    #[must_use]
    pub fn total(&self) -> usize {
        self.implemented + self.unsupported
    }

    /// Implemented fraction in `[0.0, 1.0]` (1.0 when empty).
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // counts are tiny (< 1000)
    pub fn coverage_fraction(&self) -> f64 {
        if self.total() == 0 {
            1.0
        } else {
            self.implemented as f64 / self.total() as f64
        }
    }

    /// Human-readable report grouped by family, e.g.
    /// `threading: 20 implemented, 0 unsupported`.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!(
            "API coverage: {} implemented, {} unsupported ({:.1}% implemented)\n",
            self.implemented,
            self.unsupported,
            self.coverage_fraction() * 100.0
        );
        for fam in &self.families {
            use std::fmt::Write as _;
            let _ = writeln!(
                out,
                "  {}: {} implemented, {} unsupported",
                fam.family.name(),
                fam.implemented,
                fam.unsupported
            );
        }
        out
    }
}

/// Build the coverage report from [`CAPABILITY_TABLE`].
#[must_use]
pub fn coverage_report() -> CoverageReport {
    let mut families = [
        ApiFamily::Process,
        ApiFamily::Files,
        ApiFamily::Registry,
        ApiFamily::Library,
        ApiFamily::Memory,
        ApiFamily::Threading,
        ApiFamily::Sync,
        ApiFamily::Time,
        ApiFamily::StringConversion,
        ApiFamily::Error,
    ]
    .into_iter()
    .map(|family| FamilyCoverage {
        family,
        implemented: 0,
        unsupported: 0,
    })
    .collect::<Vec<_>>();
    let mut implemented = 0usize;
    let mut unsupported = 0usize;
    for cap in CAPABILITY_TABLE {
        let fam = families
            .iter_mut()
            .find(|f| f.family == cap.family)
            .expect("all families seeded");
        if cap.status == CapabilityStatus::Implemented {
            fam.implemented += 1;
            implemented += 1;
        } else {
            fam.unsupported += 1;
            unsupported += 1;
        }
    }
    CoverageReport {
        implemented,
        unsupported,
        families,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_has_an_implemented_capability_row() {
        for api_fn in ApiFn::ALL {
            let row = CAPABILITY_TABLE
                .iter()
                .find(|c| c.api_fn == Some(*api_fn))
                .unwrap_or_else(|| panic!("{api_fn:?} missing from capability table"));
            assert_eq!(row.status, CapabilityStatus::Implemented);
            assert_eq!(row.name, api_fn.name(), "name drift for {api_fn:?}");
        }
        // and no implemented row lacks a dispatchable ApiFn
        for cap in CAPABILITY_TABLE {
            if cap.status == CapabilityStatus::Implemented {
                assert!(
                    cap.api_fn.is_some(),
                    "{} claims implemented without ApiFn",
                    cap.name
                );
            }
        }
    }

    #[test]
    fn lookup_is_case_and_decoration_insensitive() {
        assert!(matches!(
            lookup_capability("KERNEL32.DLL", "createthread"),
            CapabilityLookup::Implemented(_)
        ));
        assert!(matches!(
            lookup_capability("kernel32", "_CreateThread@24"),
            CapabilityLookup::Implemented(_)
        ));
        match lookup_capability("kernel32.dll", "CreateFileA") {
            CapabilityLookup::Implemented(cap) => {
                assert_eq!(cap.family, ApiFamily::Files);
            }
            other => panic!("expected implemented (WP2.3), got {other:?}"),
        }
        assert_eq!(
            lookup_capability("kernel32.dll", "DoesNotExist"),
            CapabilityLookup::Unknown
        );
        assert!(matches!(
            lookup_capability("kernel32.dll", "AcquireSRWLockExclusive"),
            CapabilityLookup::Implemented(_)
        ));
        assert_eq!(
            lookup_capability("kernel32.dll", "EnumProcessModules").last_error(),
            ERROR_NOT_SUPPORTED
        );
    }

    #[test]
    fn coverage_report_groups_by_family() {
        let report = coverage_report();
        assert_eq!(report.implemented, ApiFn::ALL.len());
        assert!(report.unsupported >= 1, "enum rows: {report:?}");
        assert_eq!(report.families.len(), 10);
        let threading = report
            .families
            .iter()
            .find(|f| f.family == ApiFamily::Threading)
            .unwrap();
        assert!(threading.implemented >= 18, "threading: {threading:?}");
        assert_eq!(threading.unsupported, 0);
        let files = report
            .families
            .iter()
            .find(|f| f.family == ApiFamily::Files)
            .unwrap();
        assert!(files.implemented >= 20, "files: {files:?}"); // WP2.3 runtime
        assert_eq!(files.unsupported, 0);
        let text = report.render();
        assert!(text.contains("threading:"), "{text}");
        assert!(text.contains("implemented"));
        assert!((0.0..=1.0).contains(&report.coverage_fraction()));
    }

    #[test]
    fn table_has_no_duplicate_implemented_names() {
        let mut seen: Vec<String> = Vec::new();
        for cap in CAPABILITY_TABLE {
            let key = format!(
                "{}!{}",
                normalize_module(cap.module),
                normalize_export(cap.name)
            );
            assert!(!seen.contains(&key), "duplicate capability row {key}");
            seen.push(key);
        }
    }
}
