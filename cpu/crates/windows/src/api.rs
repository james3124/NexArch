//! The Win32 API surface exposed to the guest.
//!
//! Arguments are guest addresses: string and structure parameters are read
//! and written through [`WindowsMemory`], which implements [`GuestMemory`].
//! Unknown DLLs can be supplied by the loader with
//! [`Win32::register_native_module`] / [`Win32::register_native_export`];
//! [`Win32::dispatch`] then resolves both built-ins and registered thunks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use nexarch_common::{GuestArch, GuestMemory, NexError, Protect, Result};
use sha2::{Digest, Sha512};

use crate::capability::{CapabilityLookup, lookup_capability};
use crate::crypt32::CertContextAllocation;
use crate::error_codes::*;
use crate::exceptions::SehManager;
use crate::files::{FileError, FileManager, OpenParams, SandboxPolicy};
use crate::handle::{HandleTable, KernelObject};
use crate::heap::HeapManager;
use crate::memory::{MemoryMap, WindowsMemory};
use crate::net::HostSocket;
use crate::process::ChildProcess;
use crate::registry::{RegError, RegType, RegValue, RegistryStore};
use crate::scheduling::{SchedulingRequest, WaitRequest};
use crate::sync::{HandleSnapshot, SyncManager, WaitMultiple, WaitOutcome};
use crate::threads::{
    CREATE_SUSPENDED, CreateThreadParams, DEFAULT_STACK_SIZE, STILL_ACTIVE, ThreadManager,
};
use crate::tls::{
    GuestTlsCallbackSet, TLS_REASON_THREAD_ATTACH, TLS_REASON_THREAD_DETACH, TlsManager,
};
use crate::trace::{TraceEvent, TraceHook};

const COMMAND_LINE_BASE: u64 = 0x0020_0000;
const COMMAND_LINE_SIZE: u64 = 0x0000_4000;
const GL_STRING_BASE: u64 = 0x0022_0000;
const GL_STRING_SIZE: u64 = 0x0000_4000;
const HEAP_ARENA_BASE: u64 = 0x4000_0000;
const HEAP_ARENA_SIZE: u64 = 0x0010_0000;
const FIRST_MODULE_BASE: u64 = 0x7100_0000;
const FIRST_PROC_ADDRESS: u64 = 0x8000_0000;
const DEBUG_LOG_LIMIT: usize = 1024;
const MAX_STRING: usize = 16 * 1024;

// Wine-compatible WSAPROTOCOL_INFOW layout (include/winsock2.h). The
// same-process duplicate marker is intentionally the same as Wine's.
const WSA_PROTOCOL_INFO_W_SIZE: usize = 628;
const WSA_PROTOCOL_INFO_SERVICE_FLAGS3_OFFSET: usize = 8;
const WSA_PROTOCOL_INFO_SERVICE_FLAGS4_OFFSET: usize = 12;
const WSA_PROTOCOL_INFO_ADDRESS_FAMILY_OFFSET: usize = 76;
const WSA_PROTOCOL_INFO_SOCKET_TYPE_OFFSET: usize = 88;
const WSA_PROTOCOL_INFO_PROTOCOL_OFFSET: usize = 92;
const WSA_DUPLICATE_SOCKET_MAGIC: u32 = 0xff00_ff00;
// scheduling requests replace host sleeping; no host blocking.

/// Built-in exports of the emulated system DLLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApiFn {
    /// `GetLastError`.
    GetLastError,
    /// `SetLastError`.
    SetLastError,
    /// `VirtualAlloc`.
    VirtualAlloc,
    /// `VirtualFree`.
    VirtualFree,
    /// `VirtualProtect`.
    VirtualProtect,
    /// `HeapCreate`.
    HeapCreate,
    /// `HeapAlloc`.
    HeapAlloc,
    /// `HeapFree`.
    HeapFree,
    /// `HeapReAlloc` (extension of the documented subset).
    HeapReAlloc,
    /// `HeapSize` (extension of the documented subset).
    HeapSize,
    /// `HeapDestroy` (extension of the documented subset).
    HeapDestroy,
    /// `GetProcessHeap`.
    GetProcessHeap,
    /// `GetModuleHandleA`.
    GetModuleHandleA,
    /// `GetProcAddress`.
    GetProcAddress,
    /// `GetEnvironmentVariableA`.
    GetEnvironmentVariableA,
    /// `SetEnvironmentVariableA`.
    SetEnvironmentVariableA,
    /// `GetCommandLineA`.
    GetCommandLineA,
    /// `OutputDebugStringA`.
    OutputDebugStringA,
    /// `GetTickCount64`.
    GetTickCount64,
    /// `Sleep`.
    Sleep,
    /// `CreateEventA`.
    CreateEventA,
    /// `SetEvent`.
    SetEvent,
    /// `ResetEvent`.
    ResetEvent,
    /// `WaitForSingleObject`.
    WaitForSingleObject,
    /// `CreateMutexA`.
    CreateMutexA,
    /// `ReleaseMutex`.
    ReleaseMutex,
    /// `CreateSemaphoreA` (extension of the documented subset).
    CreateSemaphoreA,
    /// `ReleaseSemaphore` (extension of the documented subset).
    ReleaseSemaphore,
    /// `InitializeCriticalSection`.
    InitializeCriticalSection,
    /// `InitializeCriticalSectionAndSpinCount`.
    InitializeCriticalSectionAndSpinCount,
    /// `EnterCriticalSection`.
    EnterCriticalSection,
    /// `LeaveCriticalSection`.
    LeaveCriticalSection,
    /// `DeleteCriticalSection`.
    DeleteCriticalSection,
    /// `TryEnterCriticalSection`.
    TryEnterCriticalSection,
    /// `AcquireSRWLockExclusive`.
    AcquireSRWLockExclusive,
    /// `ReleaseSRWLockExclusive`.
    ReleaseSRWLockExclusive,
    /// `AcquireSRWLockShared`.
    AcquireSRWLockShared,
    /// `ReleaseSRWLockShared`.
    ReleaseSRWLockShared,
    /// `TryAcquireSRWLockExclusive`.
    TryAcquireSRWLockExclusive,
    /// `TryAcquireSRWLockShared`.
    TryAcquireSRWLockShared,
    /// `InitializeSRWLock`.
    InitializeSRWLock,
    /// `InitializeConditionVariable`.
    InitializeConditionVariable,
    /// `SleepConditionVariableCS`.
    SleepConditionVariableCs,
    /// `SleepConditionVariableSRW`.
    SleepConditionVariableSrw,
    /// `WakeConditionVariable`.
    WakeConditionVariable,
    /// `WakeAllConditionVariable`.
    WakeAllConditionVariable,
    /// `EncodePointer`.
    EncodePointer,
    /// `DecodePointer`.
    DecodePointer,
    /// `WSAStartup`.
    WsaStartup,
    /// `WSACleanup`.
    WsaCleanup,
    /// `WSAGetLastError`.
    WsaGetLastError,
    /// `WSASetLastError`.
    WsaSetLastError,
    /// `__WSAFDIsSet`.
    WsaFdIsSet,
    /// `htons`.
    Htons,
    /// `htonl`.
    Htonl,
    /// `ntohs`.
    Ntohs,
    /// `ntohl`.
    Ntohl,
    /// `socket`.
    Socket,
    /// `closesocket`.
    CloseSocket,
    /// `ioctlsocket`.
    IoctlSocket,
    /// `select`.
    Select,
    /// `WSACreateEvent`.
    WsaCreateEvent,
    /// `WSACloseEvent`.
    WsaCloseEvent,
    /// `WSASetEvent`.
    WsaSetEvent,
    /// `WSAResetEvent`.
    WsaResetEvent,
    /// `WSAEventSelect`.
    WsaEventSelect,
    /// `connect`.
    Connect,
    /// `send`.
    Send,
    /// `recv`.
    Recv,
    /// `shutdown`.
    Shutdown,
    /// `bind`.
    Bind,
    /// `listen`.
    Listen,
    /// `accept`.
    Accept,
    /// `setsockopt`.
    SetSockOpt,
    /// `getsockopt`.
    GetSockOpt,
    /// `getpeername`.
    GetPeerName,
    /// `getsockname`.
    GetSockName,
    /// `WSASend`.
    WsaSend,
    /// `WSARecv`.
    WsaRecv,
    /// `WSASocketA`.
    WsaSocketA,
    /// `WSASocketW`.
    WsaSocketW,
    /// `WSADuplicateSocketW`.
    WsaDuplicateSocketW,
    /// `WSASendTo`.
    WsaSendTo,
    /// `WSARecvFrom`.
    WsaRecvFrom,
    /// `WSAAddressToStringA`.
    WsaAddressToStringA,
    /// `WSAAddressToStringW`.
    WsaAddressToStringW,
    /// `WSAStringToAddressA`.
    WsaStringToAddressA,
    /// `WSAStringToAddressW`.
    WsaStringToAddressW,
    /// `GetNameInfoW`.
    GetNameInfoW,
    /// `GetAddrInfoExCancel`.
    GetAddrInfoExCancel,
    /// `inet_ntop`.
    InetNtop,
    /// `inet_pton`.
    InetPton,
    /// `WSAGetOverlappedResult`.
    WsaGetOverlappedResult,
    /// `WSAEnumProtocolsW`.
    WsaEnumProtocolsW,
    /// `WSAAsyncGetHostByName`.
    WsaAsyncGetHostByName,
    /// `WSACancelAsyncRequest`.
    WsaCancelAsyncRequest,
    /// `WSASendDisconnect`.
    WsaSendDisconnect,
    /// `WSAHtonl`.
    WsaHtonl,
    /// `FreeAddrInfoExW`.
    FreeAddrInfoExW,
    /// `sendto`.
    SendTo,
    /// `recvfrom`.
    RecvFrom,
    /// `CoInitialize`.
    CoInitialize,
    /// `CoInitializeEx`.
    CoInitializeEx,
    /// `CoUninitialize`.
    CoUninitialize,
    /// `CoCreateGuid`.
    CoCreateGuid,
    /// `CoTaskMemAlloc`.
    CoTaskMemAlloc,
    /// `CoTaskMemFree`.
    CoTaskMemFree,
    /// `CoTaskMemRealloc`.
    CoTaskMemRealloc,
    /// `StringFromGUID2`.
    StringFromGuid2,
    /// `SysAllocString`.
    SysAllocString,
    /// `SysAllocStringLen`.
    SysAllocStringLen,
    /// `SysFreeString`.
    SysFreeString,
    /// `SysStringLen`.
    SysStringLen,
    /// `VariantInit`.
    VariantInit,
    /// `VariantClear`.
    VariantClear,
    /// `IIDFromString`.
    IidFromString,
    /// `CoCreateInstance`.
    CoCreateInstance,
    /// `VariantChangeType`.
    VariantChangeType,
    /// `GetErrorInfo`.
    GetErrorInfo,
    /// `SetErrorInfo`.
    SetErrorInfo,
    /// `InitializeSListHead`.
    InitializeSListHead,
    /// `WaitForSingleObjectEx`.
    WaitForSingleObjectEx,
    /// `getaddrinfo`.
    GetAddrInfo,
    /// `freeaddrinfo`.
    FreeAddrInfo,
    /// `WSAWaitForMultipleEvents`.
    WsaWaitForMultipleEvents,
    /// `WSAEnumNetworkEvents`.
    WsaEnumNetworkEvents,
    /// `WSAIoctl`.
    WsaIoctl,
    /// `getnameinfo`.
    GetNameInfo,
    /// `gethostname`.
    GetHostName,
    /// `gethostbyname`.
    GetHostByName,
    /// `gethostbyaddr`.
    GetHostByAddr,
    /// `inet_addr`.
    InetAddr,
    /// `inet_ntoa`.
    InetNtoa,
    /// `GetAddrInfoExW`.
    GetAddrInfoExW,
    /// `FreeAddrInfoEx`.
    FreeAddrInfoEx,
    /// `getprotobyname`.
    GetProtoByName,
    /// `getservbyname`.
    GetServByName,
    /// `getservbyport`.
    GetServByPort,
    /// `ImmGetContext`.
    ImmGetContext,
    /// `ImmReleaseContext`.
    ImmReleaseContext,
    /// `ImmAssociateContext`.
    ImmAssociateContext,
    /// `ImmAssociateContextEx`.
    ImmAssociateContextEx,
    /// `ImmGetCompositionStringW`.
    ImmGetCompositionStringW,
    /// `ImmSetCompositionStringW`.
    ImmSetCompositionStringW,
    /// `ImmNotifyIME`.
    ImmNotifyIme,
    /// `ImmSetCandidateWindow`.
    ImmSetCandidateWindow,
    /// `ImmGetCandidateListW`.
    ImmGetCandidateListW,
    /// `ImmSetCompositionWindow`.
    ImmSetCompositionWindow,
    /// `ImmGetConversionStatus`.
    ImmGetConversionStatus,
    /// `ImmGetIMEFileNameA`.
    ImmGetImeFileNameA,
    /// `ImmSetOpenStatus`.
    ImmSetOpenStatus,
    /// `SHGetFolderPathW`.
    ShGetFolderPathW,
    /// `SHGetKnownFolderPath`.
    ShGetKnownFolderPath,
    /// `ShellExecuteA`.
    ShellExecuteA,
    /// `ShellExecuteW`.
    ShellExecuteW,
    /// `HidD_GetAttributes`.
    HiddGetAttributes,
    /// `HidD_GetHidGuid`.
    HiddGetHidGuid,
    /// `HidD_GetManufacturerString`.
    HiddGetManufacturerString,
    /// `HidD_GetProductString`.
    HiddGetProductString,
    /// `HidD_GetSerialNumberString`.
    HiddGetSerialNumberString,
    /// `HidD_GetPreparsedData`.
    HiddGetPreparsedData,
    /// `HidD_FreePreparsedData`.
    HiddFreePreparsedData,
    /// `HidP_GetCaps`.
    HidpGetCaps,
    /// `HidP_GetButtonCaps`.
    HidpGetButtonCaps,
    /// `HidP_GetValueCaps`.
    HidpGetValueCaps,
    /// `HidP_MaxDataListLength`.
    HidpMaxDataListLength,
    /// `HidP_GetData`.
    HidpGetData,
    /// `HidP_SetUsageValue`.
    HidpSetUsageValue,
    /// `HidP_SetUsages`.
    HidpSetUsages,
    /// `CryptAcquireContextA`.
    CryptAcquireContextA,
    /// `CryptAcquireContextW`.
    CryptAcquireContextW,
    /// `CryptReleaseContext`.
    CryptReleaseContext,
    /// `CryptGenRandom`.
    CryptGenRandom,
    /// `CryptCreateHash`.
    CryptCreateHash,
    /// `CryptHashData`.
    CryptHashData,
    /// `CryptGetHashParam`.
    CryptGetHashParam,
    /// `CryptDestroyHash`.
    CryptDestroyHash,
    /// `SafeArrayCreate`.
    SafeArrayCreate,
    /// `SafeArrayDestroy`.
    SafeArrayDestroy,
    /// `SafeArrayGetDim`.
    SafeArrayGetDim,
    /// `SafeArrayGetLBound`.
    SafeArrayGetLBound,
    /// `SafeArrayGetUBound`.
    SafeArrayGetUBound,
    /// `SafeArrayPtrOfIndex`.
    SafeArrayPtrOfIndex,
    /// `SafeArrayPutElement`.
    SafeArrayPutElement,
    /// `GetFileVersionInfoSizeA`.
    GetFileVersionInfoSizeA,
    /// `GetFileVersionInfoSizeW`.
    GetFileVersionInfoSizeW,
    /// `GetFileVersionInfoA`.
    GetFileVersionInfoA,
    /// `GetFileVersionInfoW`.
    GetFileVersionInfoW,
    /// `GetFileVersionInfoSizeExW`.
    GetFileVersionInfoSizeExW,
    /// `GetFileVersionInfoExW`.
    GetFileVersionInfoExW,
    /// `VerQueryValueA`.
    VerQueryValueA,
    /// `VerQueryValueW`.
    VerQueryValueW,
    /// `CreateThread`.
    CreateThread,
    /// `SuspendThread`.
    SuspendThread,
    /// `ResumeThread`.
    ResumeThread,
    /// `TerminateThread`.
    TerminateThread,
    /// `ExitThread`.
    ExitThread,
    /// `GetExitCodeThread`.
    GetExitCodeThread,
    /// `WaitForMultipleObjects`.
    WaitForMultipleObjects,
    /// `TlsAlloc`.
    TlsAlloc,
    /// `TlsFree`.
    TlsFree,
    /// `TlsSetValue`.
    TlsSetValue,
    /// `TlsGetValue`.
    TlsGetValue,
    /// `GetCurrentThreadId`.
    GetCurrentThreadId,
    /// `GetSystemInfo`.
    GetSystemInfo,
    /// `ExitProcess`.
    ExitProcess,
    /// `CloseHandle` (extension of the documented subset).
    CloseHandle,
    /// `MultiByteToWideChar`.
    MultiByteToWideChar,
    // ----- WP2.4/WP2.5 additions -------------------------------------------
    /// `GetCurrentProcess`.
    GetCurrentProcess,
    /// `GetCurrentProcessId`.
    GetCurrentProcessId,
    /// `GetProcessId`.
    GetProcessId,
    /// `OpenProcess`.
    OpenProcess,
    /// `TerminateProcess`.
    TerminateProcess,
    /// `CreateProcessA`.
    CreateProcessA,
    /// `CreateProcessW`.
    CreateProcessW,
    /// `CreateProcessAsUserW`.
    CreateProcessAsUserW,
    /// `GetExitCodeProcess`.
    GetExitCodeProcess,
    /// `GetCommandLineW`.
    GetCommandLineW,
    /// `GetEnvironmentVariableW`.
    GetEnvironmentVariableW,
    /// `SetEnvironmentVariableW`.
    SetEnvironmentVariableW,
    /// `GetCurrentDirectoryA`.
    GetCurrentDirectoryA,
    /// `GetCurrentDirectoryW`.
    GetCurrentDirectoryW,
    /// `SetCurrentDirectoryA`.
    SetCurrentDirectoryA,
    /// `SetCurrentDirectoryW`.
    SetCurrentDirectoryW,
    /// `LoadLibraryA`.
    LoadLibraryA,
    /// `LoadLibraryW`.
    LoadLibraryW,
    /// `FreeLibrary`.
    FreeLibrary,
    /// `GetModuleHandleW`.
    GetModuleHandleW,
    /// `GetModuleFileNameA`.
    GetModuleFileNameA,
    /// `GetModuleFileNameW`.
    GetModuleFileNameW,
    /// `VirtualQuery`.
    VirtualQuery,
    /// `GlobalMemoryStatusEx`.
    GlobalMemoryStatusEx,
    /// `GetCurrentThread`.
    GetCurrentThread,
    /// `GetThreadId`.
    GetThreadId,
    /// `SetThreadPriority`.
    SetThreadPriority,
    /// `GetThreadPriority`.
    GetThreadPriority,
    /// `SwitchToThread`.
    SwitchToThread,
    /// `SetThreadDescription`.
    SetThreadDescription,
    /// `GetThreadDescription`.
    GetThreadDescription,
    /// `QueueUserWorkItem`.
    QueueUserWorkItem,
    /// `CreateEventW`.
    CreateEventW,
    /// `PulseEvent`.
    PulseEvent,
    /// `OpenEventA`.
    OpenEventA,
    /// `OpenEventW`.
    OpenEventW,
    /// `CreateMutexW`.
    CreateMutexW,
    /// `OpenMutexA`.
    OpenMutexA,
    /// `OpenMutexW`.
    OpenMutexW,
    /// `CreateSemaphoreW`.
    CreateSemaphoreW,
    /// `OpenSemaphoreA`.
    OpenSemaphoreA,
    /// `OpenSemaphoreW`.
    OpenSemaphoreW,
    /// `DuplicateHandle`.
    DuplicateHandle,
    /// `GetTickCount`.
    GetTickCount,
    /// `timeGetTime`.
    TimeGetTime,
    /// `QueryPerformanceCounter`.
    QueryPerformanceCounter,
    /// `QueryPerformanceFrequency`.
    QueryPerformanceFrequency,
    /// `GetSystemTimeAsFileTime`.
    GetSystemTimeAsFileTime,
    /// `GetSystemTime`.
    GetSystemTime,
    /// `GetLocalTime`.
    GetLocalTime,
    /// `WideCharToMultiByte`.
    WideCharToMultiByte,
    // ----- WP2.3: sandboxed file + registry runtime -----------------------
    /// `CreateFileA`.
    CreateFileA,
    /// `CreateFileW`.
    CreateFileW,
    /// `ReadFile`.
    ReadFile,
    /// `WriteFile`.
    WriteFile,
    /// `SetFilePointer`.
    SetFilePointer,
    /// `SetFilePointerEx`.
    SetFilePointerEx,
    /// `GetFileSize`.
    GetFileSize,
    /// `GetFileSizeEx`.
    GetFileSizeEx,
    /// `GetFileAttributesA`.
    GetFileAttributesA,
    /// `GetFileAttributesW`.
    GetFileAttributesW,
    /// `SetFileAttributesA`.
    SetFileAttributesA,
    /// `SetFileAttributesW`.
    SetFileAttributesW,
    /// `DeleteFileA`.
    DeleteFileA,
    /// `DeleteFileW`.
    DeleteFileW,
    /// `CreateDirectoryA`.
    CreateDirectoryA,
    /// `CreateDirectoryW`.
    CreateDirectoryW,
    /// `RemoveDirectoryA`.
    RemoveDirectoryA,
    /// `RemoveDirectoryW`.
    RemoveDirectoryW,
    /// `GetFileType`.
    GetFileType,
    /// `FlushFileBuffers`.
    FlushFileBuffers,
    /// `SetEndOfFile`.
    SetEndOfFile,
    /// `GetFullPathNameA`.
    GetFullPathNameA,
    /// `GetFullPathNameW`.
    GetFullPathNameW,
    /// `RegOpenKeyExA`.
    RegOpenKeyExA,
    /// `RegOpenKeyExW`.
    RegOpenKeyExW,
    /// `RegCreateKeyExA`.
    RegCreateKeyExA,
    /// `RegCreateKeyExW`.
    RegCreateKeyExW,
    /// `RegCloseKey`.
    RegCloseKey,
    /// `RegSetValueExA`.
    RegSetValueExA,
    /// `RegSetValueExW`.
    RegSetValueExW,
    /// `RegSetValueA`.
    RegSetValueA,
    /// `RegSetValueW`.
    RegSetValueW,
    /// `RegQueryValueExA`.
    RegQueryValueExA,
    /// `RegQueryValueExW`.
    RegQueryValueExW,
    /// `RegCreateKeyA` (legacy pre-Ex form).
    RegCreateKeyA,
    /// `RegCreateKeyW` (legacy pre-Ex form).
    RegCreateKeyW,
    /// `RegQueryValueA` (legacy pre-Ex form).
    RegQueryValueA,
    /// `RegQueryValueW` (legacy pre-Ex form).
    RegQueryValueW,
    /// `RegFlushKey`.
    RegFlushKey,
    /// `RegQueryInfoKeyA`.
    RegQueryInfoKeyA,
    /// `RegQueryInfoKeyW`.
    RegQueryInfoKeyW,
    /// `RegConnectRegistryA`.
    RegConnectRegistryA,
    /// `RegConnectRegistryW`.
    RegConnectRegistryW,
    /// `RegLoadKeyA`.
    RegLoadKeyA,
    /// `RegLoadKeyW`.
    RegLoadKeyW,
    /// `RegSaveKeyA`.
    RegSaveKeyA,
    /// `RegSaveKeyW`.
    RegSaveKeyW,
    /// `GetUserNameA`.
    GetUserNameA,
    /// `GetUserNameW`.
    GetUserNameW,
    /// `RegGetValueA`.
    RegGetValueA,
    /// `RegGetValueW`.
    RegGetValueW,
    /// `RegDeleteValueA`.
    RegDeleteValueA,
    /// `RegDeleteValueW`.
    RegDeleteValueW,
    /// `RegDeleteKeyA`.
    RegDeleteKeyA,
    /// `RegDeleteKeyW`.
    RegDeleteKeyW,
    /// `RegDeleteKeyExA`.
    RegDeleteKeyExA,
    /// `RegDeleteKeyExW`.
    RegDeleteKeyExW,
    /// `RegEnumValueA`.
    RegEnumValueA,
    /// `RegEnumValueW`.
    RegEnumValueW,
    /// `RegEnumKeyExA`.
    RegEnumKeyExA,
    /// `RegEnumKeyExW`.
    RegEnumKeyExW,
    // ----- DLL search directories ----------------------------------------
    /// `SetDllDirectoryA`.
    SetDllDirectoryA,
    /// `SetDllDirectoryW`.
    SetDllDirectoryW,
    /// `GetDllDirectoryA`.
    GetDllDirectoryA,
    /// `GetDllDirectoryW`.
    GetDllDirectoryW,
    /// `AddDllDirectory`.
    AddDllDirectory,
    /// `RemoveDllDirectory`.
    RemoveDllDirectory,
    /// `SetDefaultDllDirectories`.
    SetDefaultDllDirectories,
}

impl ApiFn {
    /// Every built-in export, in declaration order.  The capability table
    /// (`crate::capability`) must cover each entry (enforced by test).
    pub const ALL: &[ApiFn] = &[
        ApiFn::GetLastError,
        ApiFn::SetLastError,
        ApiFn::VirtualAlloc,
        ApiFn::VirtualFree,
        ApiFn::VirtualProtect,
        ApiFn::HeapCreate,
        ApiFn::HeapAlloc,
        ApiFn::HeapFree,
        ApiFn::HeapReAlloc,
        ApiFn::HeapSize,
        ApiFn::HeapDestroy,
        ApiFn::GetProcessHeap,
        ApiFn::GetModuleHandleA,
        ApiFn::GetProcAddress,
        ApiFn::GetEnvironmentVariableA,
        ApiFn::SetEnvironmentVariableA,
        ApiFn::GetCommandLineA,
        ApiFn::OutputDebugStringA,
        ApiFn::GetTickCount64,
        ApiFn::Sleep,
        ApiFn::CreateEventA,
        ApiFn::SetEvent,
        ApiFn::ResetEvent,
        ApiFn::WaitForSingleObject,
        ApiFn::CreateMutexA,
        ApiFn::ReleaseMutex,
        ApiFn::CreateSemaphoreA,
        ApiFn::ReleaseSemaphore,
        ApiFn::InitializeCriticalSection,
        ApiFn::InitializeCriticalSectionAndSpinCount,
        ApiFn::EnterCriticalSection,
        ApiFn::LeaveCriticalSection,
        ApiFn::DeleteCriticalSection,
        ApiFn::TryEnterCriticalSection,
        ApiFn::AcquireSRWLockExclusive,
        ApiFn::ReleaseSRWLockExclusive,
        ApiFn::AcquireSRWLockShared,
        ApiFn::ReleaseSRWLockShared,
        ApiFn::TryAcquireSRWLockExclusive,
        ApiFn::TryAcquireSRWLockShared,
        ApiFn::InitializeSRWLock,
        ApiFn::InitializeConditionVariable,
        ApiFn::SleepConditionVariableCs,
        ApiFn::SleepConditionVariableSrw,
        ApiFn::WakeConditionVariable,
        ApiFn::WakeAllConditionVariable,
        ApiFn::EncodePointer,
        ApiFn::DecodePointer,
        ApiFn::WsaStartup,
        ApiFn::WsaCleanup,
        ApiFn::WsaGetLastError,
        ApiFn::WsaSetLastError,
        ApiFn::WsaFdIsSet,
        ApiFn::Htons,
        ApiFn::Htonl,
        ApiFn::Ntohs,
        ApiFn::Ntohl,
        ApiFn::Socket,
        ApiFn::CloseSocket,
        ApiFn::IoctlSocket,
        ApiFn::Select,
        ApiFn::WsaCreateEvent,
        ApiFn::WsaCloseEvent,
        ApiFn::WsaSetEvent,
        ApiFn::WsaResetEvent,
        ApiFn::WsaEventSelect,
        ApiFn::Connect,
        ApiFn::Send,
        ApiFn::Recv,
        ApiFn::Shutdown,
        ApiFn::Bind,
        ApiFn::Listen,
        ApiFn::Accept,
        ApiFn::SetSockOpt,
        ApiFn::GetSockOpt,
        ApiFn::GetPeerName,
        ApiFn::GetSockName,
        ApiFn::WsaSend,
        ApiFn::WsaRecv,
        ApiFn::WsaSocketA,
        ApiFn::WsaSocketW,
        ApiFn::WsaDuplicateSocketW,
        ApiFn::WsaSendTo,
        ApiFn::WsaRecvFrom,
        ApiFn::WsaAddressToStringA,
        ApiFn::WsaAddressToStringW,
        ApiFn::WsaStringToAddressA,
        ApiFn::WsaStringToAddressW,
        ApiFn::GetNameInfoW,
        ApiFn::GetAddrInfoExCancel,
        ApiFn::InetNtop,
        ApiFn::InetPton,
        ApiFn::WsaGetOverlappedResult,
        ApiFn::WsaEnumProtocolsW,
        ApiFn::WsaAsyncGetHostByName,
        ApiFn::WsaCancelAsyncRequest,
        ApiFn::WsaSendDisconnect,
        ApiFn::WsaHtonl,
        ApiFn::FreeAddrInfoExW,
        ApiFn::SendTo,
        ApiFn::RecvFrom,
        ApiFn::CoInitialize,
        ApiFn::CoInitializeEx,
        ApiFn::CoUninitialize,
        ApiFn::CoCreateGuid,
        ApiFn::CoTaskMemAlloc,
        ApiFn::CoTaskMemFree,
        ApiFn::CoTaskMemRealloc,
        ApiFn::StringFromGuid2,
        ApiFn::SysAllocString,
        ApiFn::SysAllocStringLen,
        ApiFn::SysFreeString,
        ApiFn::SysStringLen,
        ApiFn::VariantInit,
        ApiFn::VariantClear,
        ApiFn::IidFromString,
        ApiFn::CoCreateInstance,
        ApiFn::VariantChangeType,
        ApiFn::GetErrorInfo,
        ApiFn::SetErrorInfo,
        ApiFn::InitializeSListHead,
        ApiFn::WaitForSingleObjectEx,
        ApiFn::GetAddrInfo,
        ApiFn::FreeAddrInfo,
        ApiFn::WsaWaitForMultipleEvents,
        ApiFn::WsaEnumNetworkEvents,
        ApiFn::WsaIoctl,
        ApiFn::GetNameInfo,
        ApiFn::GetHostName,
        ApiFn::GetHostByName,
        ApiFn::GetHostByAddr,
        ApiFn::InetAddr,
        ApiFn::InetNtoa,
        ApiFn::GetAddrInfoExW,
        ApiFn::FreeAddrInfoEx,
        ApiFn::GetProtoByName,
        ApiFn::GetServByName,
        ApiFn::GetServByPort,
        ApiFn::ImmGetContext,
        ApiFn::ImmReleaseContext,
        ApiFn::ImmAssociateContext,
        ApiFn::ImmAssociateContextEx,
        ApiFn::ImmGetCompositionStringW,
        ApiFn::ImmSetCompositionStringW,
        ApiFn::ImmNotifyIme,
        ApiFn::ImmSetCandidateWindow,
        ApiFn::ImmGetCandidateListW,
        ApiFn::ImmSetCompositionWindow,
        ApiFn::ImmGetConversionStatus,
        ApiFn::ImmGetImeFileNameA,
        ApiFn::ImmSetOpenStatus,
        ApiFn::ShGetFolderPathW,
        ApiFn::ShGetKnownFolderPath,
        ApiFn::ShellExecuteA,
        ApiFn::ShellExecuteW,
        ApiFn::HiddGetAttributes,
        ApiFn::HiddGetHidGuid,
        ApiFn::HiddGetManufacturerString,
        ApiFn::HiddGetProductString,
        ApiFn::HiddGetSerialNumberString,
        ApiFn::HiddGetPreparsedData,
        ApiFn::HiddFreePreparsedData,
        ApiFn::HidpGetCaps,
        ApiFn::HidpGetButtonCaps,
        ApiFn::HidpGetValueCaps,
        ApiFn::HidpMaxDataListLength,
        ApiFn::HidpGetData,
        ApiFn::HidpSetUsageValue,
        ApiFn::HidpSetUsages,
        ApiFn::CryptAcquireContextA,
        ApiFn::CryptAcquireContextW,
        ApiFn::CryptReleaseContext,
        ApiFn::CryptGenRandom,
        ApiFn::CryptCreateHash,
        ApiFn::CryptHashData,
        ApiFn::CryptGetHashParam,
        ApiFn::CryptDestroyHash,
        ApiFn::SafeArrayCreate,
        ApiFn::SafeArrayDestroy,
        ApiFn::SafeArrayGetDim,
        ApiFn::SafeArrayGetLBound,
        ApiFn::SafeArrayGetUBound,
        ApiFn::SafeArrayPtrOfIndex,
        ApiFn::SafeArrayPutElement,
        ApiFn::GetFileVersionInfoSizeA,
        ApiFn::GetFileVersionInfoSizeW,
        ApiFn::GetFileVersionInfoA,
        ApiFn::GetFileVersionInfoW,
        ApiFn::GetFileVersionInfoSizeExW,
        ApiFn::GetFileVersionInfoExW,
        ApiFn::VerQueryValueA,
        ApiFn::VerQueryValueW,
        ApiFn::CreateThread,
        ApiFn::SuspendThread,
        ApiFn::ResumeThread,
        ApiFn::TerminateThread,
        ApiFn::ExitThread,
        ApiFn::GetExitCodeThread,
        ApiFn::WaitForMultipleObjects,
        ApiFn::TlsAlloc,
        ApiFn::TlsFree,
        ApiFn::TlsSetValue,
        ApiFn::TlsGetValue,
        ApiFn::GetCurrentThreadId,
        ApiFn::GetSystemInfo,
        ApiFn::ExitProcess,
        ApiFn::CloseHandle,
        ApiFn::MultiByteToWideChar,
        ApiFn::GetCurrentProcess,
        ApiFn::GetCurrentProcessId,
        ApiFn::GetProcessId,
        ApiFn::OpenProcess,
        ApiFn::TerminateProcess,
        ApiFn::CreateProcessA,
        ApiFn::CreateProcessW,
        ApiFn::CreateProcessAsUserW,
        ApiFn::GetExitCodeProcess,
        ApiFn::GetCommandLineW,
        ApiFn::GetEnvironmentVariableW,
        ApiFn::SetEnvironmentVariableW,
        ApiFn::GetCurrentDirectoryA,
        ApiFn::GetCurrentDirectoryW,
        ApiFn::SetCurrentDirectoryA,
        ApiFn::SetCurrentDirectoryW,
        ApiFn::LoadLibraryA,
        ApiFn::LoadLibraryW,
        ApiFn::FreeLibrary,
        ApiFn::GetModuleHandleW,
        ApiFn::GetModuleFileNameA,
        ApiFn::GetModuleFileNameW,
        ApiFn::VirtualQuery,
        ApiFn::GlobalMemoryStatusEx,
        ApiFn::GetCurrentThread,
        ApiFn::GetThreadId,
        ApiFn::SetThreadPriority,
        ApiFn::GetThreadPriority,
        ApiFn::SwitchToThread,
        ApiFn::SetThreadDescription,
        ApiFn::GetThreadDescription,
        ApiFn::QueueUserWorkItem,
        ApiFn::CreateEventW,
        ApiFn::PulseEvent,
        ApiFn::OpenEventA,
        ApiFn::OpenEventW,
        ApiFn::CreateMutexW,
        ApiFn::OpenMutexA,
        ApiFn::OpenMutexW,
        ApiFn::CreateSemaphoreW,
        ApiFn::OpenSemaphoreA,
        ApiFn::OpenSemaphoreW,
        ApiFn::DuplicateHandle,
        ApiFn::GetTickCount,
        ApiFn::TimeGetTime,
        ApiFn::QueryPerformanceCounter,
        ApiFn::QueryPerformanceFrequency,
        ApiFn::GetSystemTimeAsFileTime,
        ApiFn::GetSystemTime,
        ApiFn::GetLocalTime,
        ApiFn::WideCharToMultiByte,
        ApiFn::CreateFileA,
        ApiFn::CreateFileW,
        ApiFn::ReadFile,
        ApiFn::WriteFile,
        ApiFn::SetFilePointer,
        ApiFn::SetFilePointerEx,
        ApiFn::GetFileSize,
        ApiFn::GetFileSizeEx,
        ApiFn::GetFileAttributesA,
        ApiFn::GetFileAttributesW,
        ApiFn::SetFileAttributesA,
        ApiFn::SetFileAttributesW,
        ApiFn::DeleteFileA,
        ApiFn::DeleteFileW,
        ApiFn::CreateDirectoryA,
        ApiFn::CreateDirectoryW,
        ApiFn::RemoveDirectoryA,
        ApiFn::RemoveDirectoryW,
        ApiFn::GetFileType,
        ApiFn::FlushFileBuffers,
        ApiFn::SetEndOfFile,
        ApiFn::GetFullPathNameA,
        ApiFn::GetFullPathNameW,
        ApiFn::RegOpenKeyExA,
        ApiFn::RegOpenKeyExW,
        ApiFn::RegCreateKeyExA,
        ApiFn::RegCreateKeyExW,
        ApiFn::RegCloseKey,
        ApiFn::RegSetValueExA,
        ApiFn::RegSetValueExW,
        ApiFn::RegSetValueA,
        ApiFn::RegSetValueW,
        ApiFn::RegQueryValueExA,
        ApiFn::RegQueryValueExW,
        ApiFn::RegCreateKeyA,
        ApiFn::RegCreateKeyW,
        ApiFn::RegQueryValueA,
        ApiFn::RegQueryValueW,
        ApiFn::RegFlushKey,
        ApiFn::RegQueryInfoKeyA,
        ApiFn::RegQueryInfoKeyW,
        ApiFn::RegConnectRegistryA,
        ApiFn::RegConnectRegistryW,
        ApiFn::RegLoadKeyA,
        ApiFn::RegLoadKeyW,
        ApiFn::RegSaveKeyA,
        ApiFn::RegSaveKeyW,
        ApiFn::GetUserNameA,
        ApiFn::GetUserNameW,
        ApiFn::RegGetValueA,
        ApiFn::RegGetValueW,
        ApiFn::RegDeleteValueA,
        ApiFn::RegDeleteValueW,
        ApiFn::RegDeleteKeyA,
        ApiFn::RegDeleteKeyW,
        ApiFn::RegDeleteKeyExA,
        ApiFn::RegDeleteKeyExW,
        ApiFn::RegEnumValueA,
        ApiFn::RegEnumValueW,
        ApiFn::RegEnumKeyExA,
        ApiFn::RegEnumKeyExW,
        ApiFn::SetDllDirectoryA,
        ApiFn::SetDllDirectoryW,
        ApiFn::GetDllDirectoryA,
        ApiFn::GetDllDirectoryW,
        ApiFn::AddDllDirectory,
        ApiFn::RemoveDllDirectory,
        ApiFn::SetDefaultDllDirectories,
    ];

    /// Canonical export name (matches the capability table exactly).
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::GetLastError => "GetLastError",
            Self::SetLastError => "SetLastError",
            Self::VirtualAlloc => "VirtualAlloc",
            Self::VirtualFree => "VirtualFree",
            Self::VirtualProtect => "VirtualProtect",
            Self::HeapCreate => "HeapCreate",
            Self::HeapAlloc => "HeapAlloc",
            Self::HeapFree => "HeapFree",
            Self::HeapReAlloc => "HeapReAlloc",
            Self::HeapSize => "HeapSize",
            Self::HeapDestroy => "HeapDestroy",
            Self::GetProcessHeap => "GetProcessHeap",
            Self::GetModuleHandleA => "GetModuleHandleA",
            Self::GetProcAddress => "GetProcAddress",
            Self::GetEnvironmentVariableA => "GetEnvironmentVariableA",
            Self::SetEnvironmentVariableA => "SetEnvironmentVariableA",
            Self::GetCommandLineA => "GetCommandLineA",
            Self::OutputDebugStringA => "OutputDebugStringA",
            Self::GetTickCount64 => "GetTickCount64",
            Self::Sleep => "Sleep",
            Self::CreateEventA => "CreateEventA",
            Self::SetEvent => "SetEvent",
            Self::ResetEvent => "ResetEvent",
            Self::WaitForSingleObject => "WaitForSingleObject",
            Self::CreateMutexA => "CreateMutexA",
            Self::ReleaseMutex => "ReleaseMutex",
            Self::CreateSemaphoreA => "CreateSemaphoreA",
            Self::ReleaseSemaphore => "ReleaseSemaphore",
            Self::InitializeCriticalSection => "InitializeCriticalSection",
            Self::InitializeCriticalSectionAndSpinCount => "InitializeCriticalSectionAndSpinCount",
            Self::EnterCriticalSection => "EnterCriticalSection",
            Self::LeaveCriticalSection => "LeaveCriticalSection",
            Self::DeleteCriticalSection => "DeleteCriticalSection",
            Self::TryEnterCriticalSection => "TryEnterCriticalSection",
            Self::AcquireSRWLockExclusive => "AcquireSRWLockExclusive",
            Self::ReleaseSRWLockExclusive => "ReleaseSRWLockExclusive",
            Self::AcquireSRWLockShared => "AcquireSRWLockShared",
            Self::ReleaseSRWLockShared => "ReleaseSRWLockShared",
            Self::TryAcquireSRWLockExclusive => "TryAcquireSRWLockExclusive",
            Self::TryAcquireSRWLockShared => "TryAcquireSRWLockShared",
            Self::InitializeSRWLock => "InitializeSRWLock",
            Self::InitializeConditionVariable => "InitializeConditionVariable",
            Self::SleepConditionVariableCs => "SleepConditionVariableCS",
            Self::SleepConditionVariableSrw => "SleepConditionVariableSRW",
            Self::WakeConditionVariable => "WakeConditionVariable",
            Self::WakeAllConditionVariable => "WakeAllConditionVariable",
            Self::EncodePointer => "EncodePointer",
            Self::DecodePointer => "DecodePointer",
            Self::WsaStartup => "WSAStartup",
            Self::WsaCleanup => "WSACleanup",
            Self::WsaGetLastError => "WSAGetLastError",
            Self::WsaSetLastError => "WSASetLastError",
            Self::WsaFdIsSet => "__WSAFDIsSet",
            Self::Htons => "htons",
            Self::Htonl => "htonl",
            Self::Ntohs => "ntohs",
            Self::Ntohl => "ntohl",
            Self::Socket => "socket",
            Self::CloseSocket => "closesocket",
            Self::IoctlSocket => "ioctlsocket",
            Self::Select => "select",
            Self::WsaCreateEvent => "WSACreateEvent",
            Self::WsaCloseEvent => "WSACloseEvent",
            Self::WsaSetEvent => "WSASetEvent",
            Self::WsaResetEvent => "WSAResetEvent",
            Self::WsaEventSelect => "WSAEventSelect",
            Self::Connect => "connect",
            Self::Send => "send",
            Self::Recv => "recv",
            Self::Shutdown => "shutdown",
            Self::Bind => "bind",
            Self::Listen => "listen",
            Self::Accept => "accept",
            Self::SetSockOpt => "setsockopt",
            Self::GetSockOpt => "getsockopt",
            Self::GetPeerName => "getpeername",
            Self::GetSockName => "getsockname",
            Self::WsaSend => "WSASend",
            Self::WsaRecv => "WSARecv",
            Self::WsaSocketA => "WSASocketA",
            Self::WsaSocketW => "WSASocketW",
            Self::WsaDuplicateSocketW => "WSADuplicateSocketW",
            Self::WsaSendTo => "WSASendTo",
            Self::WsaRecvFrom => "WSARecvFrom",
            Self::WsaAddressToStringA => "WSAAddressToStringA",
            Self::WsaAddressToStringW => "WSAAddressToStringW",
            Self::WsaStringToAddressA => "WSAStringToAddressA",
            Self::WsaStringToAddressW => "WSAStringToAddressW",
            Self::GetNameInfoW => "GetNameInfoW",
            Self::GetAddrInfoExCancel => "GetAddrInfoExCancel",
            Self::InetNtop => "inet_ntop",
            Self::InetPton => "inet_pton",
            Self::WsaGetOverlappedResult => "WSAGetOverlappedResult",
            Self::WsaEnumProtocolsW => "WSAEnumProtocolsW",
            Self::WsaAsyncGetHostByName => "WSAAsyncGetHostByName",
            Self::WsaCancelAsyncRequest => "WSACancelAsyncRequest",
            Self::WsaSendDisconnect => "WSASendDisconnect",
            Self::WsaHtonl => "WSAHtonl",
            Self::FreeAddrInfoExW => "FreeAddrInfoExW",
            Self::SendTo => "sendto",
            Self::RecvFrom => "recvfrom",
            Self::CoInitialize => "CoInitialize",
            Self::CoInitializeEx => "CoInitializeEx",
            Self::CoUninitialize => "CoUninitialize",
            Self::CoCreateGuid => "CoCreateGuid",
            Self::CoTaskMemAlloc => "CoTaskMemAlloc",
            Self::CoTaskMemFree => "CoTaskMemFree",
            Self::CoTaskMemRealloc => "CoTaskMemRealloc",
            Self::StringFromGuid2 => "StringFromGUID2",
            Self::SysAllocString => "SysAllocString",
            Self::SysAllocStringLen => "SysAllocStringLen",
            Self::SysFreeString => "SysFreeString",
            Self::SysStringLen => "SysStringLen",
            Self::VariantInit => "VariantInit",
            Self::VariantClear => "VariantClear",
            Self::IidFromString => "IIDFromString",
            Self::CoCreateInstance => "CoCreateInstance",
            Self::VariantChangeType => "VariantChangeType",
            Self::GetErrorInfo => "GetErrorInfo",
            Self::SetErrorInfo => "SetErrorInfo",
            Self::InitializeSListHead => "InitializeSListHead",
            Self::WaitForSingleObjectEx => "WaitForSingleObjectEx",
            Self::GetAddrInfo => "getaddrinfo",
            Self::FreeAddrInfo => "freeaddrinfo",
            Self::WsaWaitForMultipleEvents => "WSAWaitForMultipleEvents",
            Self::WsaEnumNetworkEvents => "WSAEnumNetworkEvents",
            Self::WsaIoctl => "WSAIoctl",
            Self::GetNameInfo => "getnameinfo",
            Self::GetHostName => "gethostname",
            Self::GetHostByName => "gethostbyname",
            Self::GetHostByAddr => "gethostbyaddr",
            Self::InetAddr => "inet_addr",
            Self::InetNtoa => "inet_ntoa",
            Self::GetAddrInfoExW => "GetAddrInfoExW",
            Self::FreeAddrInfoEx => "FreeAddrInfoEx",
            Self::GetProtoByName => "getprotobyname",
            Self::GetServByName => "getservbyname",
            Self::GetServByPort => "getservbyport",
            Self::ImmGetContext => "ImmGetContext",
            Self::ImmReleaseContext => "ImmReleaseContext",
            Self::ImmAssociateContext => "ImmAssociateContext",
            Self::ImmAssociateContextEx => "ImmAssociateContextEx",
            Self::ImmGetCompositionStringW => "ImmGetCompositionStringW",
            Self::ImmSetCompositionStringW => "ImmSetCompositionStringW",
            Self::ImmNotifyIme => "ImmNotifyIME",
            Self::ImmSetCandidateWindow => "ImmSetCandidateWindow",
            Self::ImmGetCandidateListW => "ImmGetCandidateListW",
            Self::ImmSetCompositionWindow => "ImmSetCompositionWindow",
            Self::ImmGetConversionStatus => "ImmGetConversionStatus",
            Self::ImmGetImeFileNameA => "ImmGetIMEFileNameA",
            Self::ImmSetOpenStatus => "ImmSetOpenStatus",
            Self::ShGetFolderPathW => "SHGetFolderPathW",
            Self::ShGetKnownFolderPath => "SHGetKnownFolderPath",
            Self::ShellExecuteA => "ShellExecuteA",
            Self::ShellExecuteW => "ShellExecuteW",
            Self::HiddGetAttributes => "HidD_GetAttributes",
            Self::HiddGetHidGuid => "HidD_GetHidGuid",
            Self::HiddGetManufacturerString => "HidD_GetManufacturerString",
            Self::HiddGetProductString => "HidD_GetProductString",
            Self::HiddGetSerialNumberString => "HidD_GetSerialNumberString",
            Self::HiddGetPreparsedData => "HidD_GetPreparsedData",
            Self::HiddFreePreparsedData => "HidD_FreePreparsedData",
            Self::HidpGetCaps => "HidP_GetCaps",
            Self::HidpGetButtonCaps => "HidP_GetButtonCaps",
            Self::HidpGetValueCaps => "HidP_GetValueCaps",
            Self::HidpMaxDataListLength => "HidP_MaxDataListLength",
            Self::HidpGetData => "HidP_GetData",
            Self::HidpSetUsageValue => "HidP_SetUsageValue",
            Self::HidpSetUsages => "HidP_SetUsages",
            Self::CryptAcquireContextA => "CryptAcquireContextA",
            Self::CryptAcquireContextW => "CryptAcquireContextW",
            Self::CryptReleaseContext => "CryptReleaseContext",
            Self::CryptGenRandom => "CryptGenRandom",
            Self::CryptCreateHash => "CryptCreateHash",
            Self::CryptHashData => "CryptHashData",
            Self::CryptGetHashParam => "CryptGetHashParam",
            Self::CryptDestroyHash => "CryptDestroyHash",
            Self::SafeArrayCreate => "SafeArrayCreate",
            Self::SafeArrayDestroy => "SafeArrayDestroy",
            Self::SafeArrayGetDim => "SafeArrayGetDim",
            Self::SafeArrayGetLBound => "SafeArrayGetLBound",
            Self::SafeArrayGetUBound => "SafeArrayGetUBound",
            Self::SafeArrayPtrOfIndex => "SafeArrayPtrOfIndex",
            Self::SafeArrayPutElement => "SafeArrayPutElement",
            Self::GetFileVersionInfoSizeA => "GetFileVersionInfoSizeA",
            Self::GetFileVersionInfoSizeW => "GetFileVersionInfoSizeW",
            Self::GetFileVersionInfoA => "GetFileVersionInfoA",
            Self::GetFileVersionInfoW => "GetFileVersionInfoW",
            Self::GetFileVersionInfoSizeExW => "GetFileVersionInfoSizeExW",
            Self::GetFileVersionInfoExW => "GetFileVersionInfoExW",
            Self::VerQueryValueA => "VerQueryValueA",
            Self::VerQueryValueW => "VerQueryValueW",
            Self::CreateThread => "CreateThread",
            Self::SuspendThread => "SuspendThread",
            Self::ResumeThread => "ResumeThread",
            Self::TerminateThread => "TerminateThread",
            Self::ExitThread => "ExitThread",
            Self::GetExitCodeThread => "GetExitCodeThread",
            Self::WaitForMultipleObjects => "WaitForMultipleObjects",
            Self::TlsAlloc => "TlsAlloc",
            Self::TlsFree => "TlsFree",
            Self::TlsSetValue => "TlsSetValue",
            Self::TlsGetValue => "TlsGetValue",
            Self::GetCurrentThreadId => "GetCurrentThreadId",
            Self::GetSystemInfo => "GetSystemInfo",
            Self::ExitProcess => "ExitProcess",
            Self::CloseHandle => "CloseHandle",
            Self::MultiByteToWideChar => "MultiByteToWideChar",
            Self::GetCurrentProcess => "GetCurrentProcess",
            Self::GetCurrentProcessId => "GetCurrentProcessId",
            Self::GetProcessId => "GetProcessId",
            Self::OpenProcess => "OpenProcess",
            Self::TerminateProcess => "TerminateProcess",
            Self::CreateProcessA => "CreateProcessA",
            Self::CreateProcessW => "CreateProcessW",
            Self::CreateProcessAsUserW => "CreateProcessAsUserW",
            Self::GetExitCodeProcess => "GetExitCodeProcess",
            Self::GetCommandLineW => "GetCommandLineW",
            Self::GetEnvironmentVariableW => "GetEnvironmentVariableW",
            Self::SetEnvironmentVariableW => "SetEnvironmentVariableW",
            Self::GetCurrentDirectoryA => "GetCurrentDirectoryA",
            Self::GetCurrentDirectoryW => "GetCurrentDirectoryW",
            Self::SetCurrentDirectoryA => "SetCurrentDirectoryA",
            Self::SetCurrentDirectoryW => "SetCurrentDirectoryW",
            Self::LoadLibraryA => "LoadLibraryA",
            Self::LoadLibraryW => "LoadLibraryW",
            Self::FreeLibrary => "FreeLibrary",
            Self::GetModuleHandleW => "GetModuleHandleW",
            Self::GetModuleFileNameA => "GetModuleFileNameA",
            Self::GetModuleFileNameW => "GetModuleFileNameW",
            Self::VirtualQuery => "VirtualQuery",
            Self::GlobalMemoryStatusEx => "GlobalMemoryStatusEx",
            Self::GetCurrentThread => "GetCurrentThread",
            Self::GetThreadId => "GetThreadId",
            Self::SetThreadPriority => "SetThreadPriority",
            Self::GetThreadPriority => "GetThreadPriority",
            Self::SwitchToThread => "SwitchToThread",
            Self::SetThreadDescription => "SetThreadDescription",
            Self::GetThreadDescription => "GetThreadDescription",
            Self::QueueUserWorkItem => "QueueUserWorkItem",
            Self::CreateEventW => "CreateEventW",
            Self::PulseEvent => "PulseEvent",
            Self::OpenEventA => "OpenEventA",
            Self::OpenEventW => "OpenEventW",
            Self::CreateMutexW => "CreateMutexW",
            Self::OpenMutexA => "OpenMutexA",
            Self::OpenMutexW => "OpenMutexW",
            Self::CreateSemaphoreW => "CreateSemaphoreW",
            Self::OpenSemaphoreA => "OpenSemaphoreA",
            Self::OpenSemaphoreW => "OpenSemaphoreW",
            Self::DuplicateHandle => "DuplicateHandle",
            Self::GetTickCount => "GetTickCount",
            Self::TimeGetTime => "timeGetTime",
            Self::QueryPerformanceCounter => "QueryPerformanceCounter",
            Self::QueryPerformanceFrequency => "QueryPerformanceFrequency",
            Self::GetSystemTimeAsFileTime => "GetSystemTimeAsFileTime",
            Self::GetSystemTime => "GetSystemTime",
            Self::GetLocalTime => "GetLocalTime",
            Self::WideCharToMultiByte => "WideCharToMultiByte",
            Self::CreateFileA => "CreateFileA",
            Self::CreateFileW => "CreateFileW",
            Self::ReadFile => "ReadFile",
            Self::WriteFile => "WriteFile",
            Self::SetFilePointer => "SetFilePointer",
            Self::SetFilePointerEx => "SetFilePointerEx",
            Self::GetFileSize => "GetFileSize",
            Self::GetFileSizeEx => "GetFileSizeEx",
            Self::GetFileAttributesA => "GetFileAttributesA",
            Self::GetFileAttributesW => "GetFileAttributesW",
            Self::SetFileAttributesA => "SetFileAttributesA",
            Self::SetFileAttributesW => "SetFileAttributesW",
            Self::DeleteFileA => "DeleteFileA",
            Self::DeleteFileW => "DeleteFileW",
            Self::CreateDirectoryA => "CreateDirectoryA",
            Self::CreateDirectoryW => "CreateDirectoryW",
            Self::RemoveDirectoryA => "RemoveDirectoryA",
            Self::RemoveDirectoryW => "RemoveDirectoryW",
            Self::GetFileType => "GetFileType",
            Self::FlushFileBuffers => "FlushFileBuffers",
            Self::SetEndOfFile => "SetEndOfFile",
            Self::GetFullPathNameA => "GetFullPathNameA",
            Self::GetFullPathNameW => "GetFullPathNameW",
            Self::RegOpenKeyExA => "RegOpenKeyExA",
            Self::RegOpenKeyExW => "RegOpenKeyExW",
            Self::RegCreateKeyExA => "RegCreateKeyExA",
            Self::RegCreateKeyExW => "RegCreateKeyExW",
            Self::RegCloseKey => "RegCloseKey",
            Self::RegSetValueExA => "RegSetValueExA",
            Self::RegSetValueExW => "RegSetValueExW",
            Self::RegSetValueA => "RegSetValueA",
            Self::RegSetValueW => "RegSetValueW",
            Self::RegQueryValueExA => "RegQueryValueExA",
            Self::RegQueryValueExW => "RegQueryValueExW",
            Self::RegCreateKeyA => "RegCreateKeyA",
            Self::RegCreateKeyW => "RegCreateKeyW",
            Self::RegQueryValueA => "RegQueryValueA",
            Self::RegQueryValueW => "RegQueryValueW",
            Self::RegFlushKey => "RegFlushKey",
            Self::RegQueryInfoKeyA => "RegQueryInfoKeyA",
            Self::RegQueryInfoKeyW => "RegQueryInfoKeyW",
            Self::RegConnectRegistryA => "RegConnectRegistryA",
            Self::RegConnectRegistryW => "RegConnectRegistryW",
            Self::RegLoadKeyA => "RegLoadKeyA",
            Self::RegLoadKeyW => "RegLoadKeyW",
            Self::RegSaveKeyA => "RegSaveKeyA",
            Self::RegSaveKeyW => "RegSaveKeyW",
            Self::GetUserNameA => "GetUserNameA",
            Self::GetUserNameW => "GetUserNameW",
            Self::RegGetValueA => "RegGetValueA",
            Self::RegGetValueW => "RegGetValueW",
            Self::RegDeleteValueA => "RegDeleteValueA",
            Self::RegDeleteValueW => "RegDeleteValueW",
            Self::RegDeleteKeyA => "RegDeleteKeyA",
            Self::RegDeleteKeyW => "RegDeleteKeyW",
            Self::RegDeleteKeyExA => "RegDeleteKeyExA",
            Self::RegDeleteKeyExW => "RegDeleteKeyExW",
            Self::RegEnumValueA => "RegEnumValueA",
            Self::RegEnumValueW => "RegEnumValueW",
            Self::RegEnumKeyExA => "RegEnumKeyExA",
            Self::RegEnumKeyExW => "RegEnumKeyExW",
            Self::SetDllDirectoryA => "SetDllDirectoryA",
            Self::SetDllDirectoryW => "SetDllDirectoryW",
            Self::GetDllDirectoryA => "GetDllDirectoryA",
            Self::GetDllDirectoryW => "GetDllDirectoryW",
            Self::AddDllDirectory => "AddDllDirectory",
            Self::RemoveDllDirectory => "RemoveDllDirectory",
            Self::SetDefaultDllDirectories => "SetDefaultDllDirectories",
        }
    }
}

const BUILTIN_MODULES: [(&str, u64); 23] = [
    ("kernel32.dll", 0x7000_0000),
    ("kernelbase.dll", 0x7001_0000),
    ("ntdll.dll", 0x7002_0000),
    ("user32.dll", 0x7003_0000),
    ("advapi32.dll", 0x7004_0000),
    ("ws2_32.dll", 0x7005_0000),
    ("ole32.dll", 0x7006_0000),
    ("oleaut32.dll", 0x7007_0000),
    ("imm32.dll", 0x7008_0000),
    ("shell32.dll", 0x7009_0000),
    ("hid.dll", 0x700a_0000),
    ("version.dll", 0x700b_0000),
    ("dbghelp.dll", 0x700c_0000),
    ("winhttp.dll", 0x700d_0000),
    ("wininet.dll", 0x700e_0000),
    ("dwmapi.dll", 0x700f_0000),
    ("iphlpapi.dll", 0x7010_0000),
    ("shlwapi.dll", 0x7011_0000),
    ("rpcrt4.dll", 0x7012_0000),
    ("urlmon.dll", 0x7013_0000),
    ("normaliz.dll", 0x7014_0000),
    ("userenv.dll", 0x7015_0000),
    ("psapi.dll", 0x7016_0000),
];

/// Resolve an export name to a built-in API.  Module and export names are
/// compared case-insensitively; stdcall decoration is ignored.
#[must_use]
pub fn resolve(module: &str, name: &str) -> Option<ApiFn> {
    let mut module = normalize_module(module);
    // Api-set forwards: core/security/eventing contracts resolve through
    // their owning DLLs (kernel32 / advapi32).
    if module.starts_with("api-ms-win-core-") {
        module = "kernel32".to_owned();
    } else if module.starts_with("api-ms-win-security-")
        || module.starts_with("api-ms-win-eventing-")
    {
        module = "advapi32".to_owned();
    }
    if !BUILTIN_MODULES
        .iter()
        .any(|&(m, _)| normalize_module(m) == module)
    {
        return None;
    }
    let name = normalize_export(name);
    Some(match name.as_str() {
        "getlasterror" => ApiFn::GetLastError,
        "setlasterror" => ApiFn::SetLastError,
        "virtualalloc" => ApiFn::VirtualAlloc,
        "virtualfree" => ApiFn::VirtualFree,
        "virtualprotect" => ApiFn::VirtualProtect,
        "heapcreate" => ApiFn::HeapCreate,
        "heapalloc" => ApiFn::HeapAlloc,
        "heapfree" => ApiFn::HeapFree,
        "heaprealloc" => ApiFn::HeapReAlloc,
        "heapsize" => ApiFn::HeapSize,
        "heapdestroy" => ApiFn::HeapDestroy,
        "getprocessheap" => ApiFn::GetProcessHeap,
        "getmodulehandlea" | "getmodulehandle" => ApiFn::GetModuleHandleA,
        "getprocaddress" => ApiFn::GetProcAddress,
        "getenvironmentvariablea" | "getenvironmentvariable" => ApiFn::GetEnvironmentVariableA,
        "setenvironmentvariablea" | "setenvironmentvariable" => ApiFn::SetEnvironmentVariableA,
        "getcommandlinea" | "getcommandline" => ApiFn::GetCommandLineA,
        "outputdebugstringa" | "outputdebugstring" => ApiFn::OutputDebugStringA,
        "gettickcount64" => ApiFn::GetTickCount64,
        "sleep" => ApiFn::Sleep,
        "createeventa" | "createevent" => ApiFn::CreateEventA,
        "setevent" => ApiFn::SetEvent,
        "resetevent" => ApiFn::ResetEvent,
        "waitforsingleobject" => ApiFn::WaitForSingleObject,
        "createmutexa" | "createmutex" => ApiFn::CreateMutexA,
        "releasemutex" => ApiFn::ReleaseMutex,
        "createsemaphorea" | "createsemaphore" => ApiFn::CreateSemaphoreA,
        "releasesemaphore" => ApiFn::ReleaseSemaphore,
        "initializecriticalsection" => ApiFn::InitializeCriticalSection,
        "initializecriticalsectionandspincount" => {
            ApiFn::InitializeCriticalSectionAndSpinCount
        }
        "initializecriticalsectionex" => ApiFn::InitializeCriticalSectionAndSpinCount,
        "entercriticalsection" => ApiFn::EnterCriticalSection,
        "leavecriticalsection" => ApiFn::LeaveCriticalSection,
        "deletecriticalsection" => ApiFn::DeleteCriticalSection,
        "tryentercriticalsection" => ApiFn::TryEnterCriticalSection,
        "acquiresrwlockexclusive" => ApiFn::AcquireSRWLockExclusive,
        "releasesrwlockexclusive" => ApiFn::ReleaseSRWLockExclusive,
        "acquiresrwlockshared" => ApiFn::AcquireSRWLockShared,
        "releasesrwlockshared" => ApiFn::ReleaseSRWLockShared,
        "tryacquiresrwlockexclusive" => ApiFn::TryAcquireSRWLockExclusive,
        "tryacquiresrwlockshared" => ApiFn::TryAcquireSRWLockShared,
        "initializesrwlock" => ApiFn::InitializeSRWLock,
        "initializeconditionvariable" => ApiFn::InitializeConditionVariable,
        "sleepconditionvariablecs" => ApiFn::SleepConditionVariableCs,
        "sleepconditionvariablesrw" => ApiFn::SleepConditionVariableSrw,
        "wakeconditionvariable" => ApiFn::WakeConditionVariable,
        "wakeallconditionvariable" => ApiFn::WakeAllConditionVariable,
        "encodepointer" => ApiFn::EncodePointer,
        "decodepointer" => ApiFn::DecodePointer,
        "wsastartup" => ApiFn::WsaStartup,
        "wsacleanup" => ApiFn::WsaCleanup,
        "wsagetlasterror" => ApiFn::WsaGetLastError,
        "wsasetlasterror" => ApiFn::WsaSetLastError,
        "wsafdisset" => ApiFn::WsaFdIsSet,
        "htons" => ApiFn::Htons,
        "htonl" => ApiFn::Htonl,
        "ntohs" => ApiFn::Ntohs,
        "ntohl" => ApiFn::Ntohl,
        "socket" => ApiFn::Socket,
        "closesocket" => ApiFn::CloseSocket,
        "ioctlsocket" => ApiFn::IoctlSocket,
        "select" => ApiFn::Select,
        "wsacreateevent" => ApiFn::WsaCreateEvent,
        "wsacloseevent" => ApiFn::WsaCloseEvent,
        "wsasetevent" => ApiFn::WsaSetEvent,
        "wsaresetevent" => ApiFn::WsaResetEvent,
        "wsaeventselect" => ApiFn::WsaEventSelect,
        "connect" => ApiFn::Connect,
        "send" => ApiFn::Send,
        "recv" => ApiFn::Recv,
        "shutdown" => ApiFn::Shutdown,
        "bind" => ApiFn::Bind,
        "listen" => ApiFn::Listen,
        "accept" => ApiFn::Accept,
        "setsockopt" => ApiFn::SetSockOpt,
        "getsockopt" => ApiFn::GetSockOpt,
        "getpeername" => ApiFn::GetPeerName,
        "getsockname" => ApiFn::GetSockName,
        "wsasend" => ApiFn::WsaSend,
        "wsarecv" => ApiFn::WsaRecv,
        "wsasocketa" | "wsasocket" => ApiFn::WsaSocketA,
        "wsasocketw" => ApiFn::WsaSocketW,
        "wsaduplicatesocketw" | "wsaduplicatesocket" => ApiFn::WsaDuplicateSocketW,
        "wsasendto" => ApiFn::WsaSendTo,
        "wsarecvfrom" => ApiFn::WsaRecvFrom,
        "wsaaddresstostringa" | "wsaaddresstostring" => ApiFn::WsaAddressToStringA,
        "wsaaddresstostringw" => ApiFn::WsaAddressToStringW,
        "wsastringtoaddressa" | "wsastringtoaddress" => ApiFn::WsaStringToAddressA,
        "wsastringtoaddressw" => ApiFn::WsaStringToAddressW,
        "getnameinfow" => ApiFn::GetNameInfoW,
        "getaddrinfoexcancell" => ApiFn::GetAddrInfoExCancel,
        "inet_ntop" => ApiFn::InetNtop,
        "inet_pton" => ApiFn::InetPton,
        "wsagetoverlappedresult" => ApiFn::WsaGetOverlappedResult,
        "wsaenumprotocolsw" | "wsaenumprotocols" => ApiFn::WsaEnumProtocolsW,
        "wsaasyncgethostbyname" => ApiFn::WsaAsyncGetHostByName,
        "wsacancelasyncrequest" => ApiFn::WsaCancelAsyncRequest,
        "wsasenddisconnect" => ApiFn::WsaSendDisconnect,
        "wsahtonl" => ApiFn::WsaHtonl,
        "freeaddrinfoexw" | "freeaddrinfoex" => ApiFn::FreeAddrInfoExW,
        "sendto" => ApiFn::SendTo,
        "recvfrom" => ApiFn::RecvFrom,
        "coinitialize" => ApiFn::CoInitialize,
        "coinitializeex" => ApiFn::CoInitializeEx,
        "couninitialize" => ApiFn::CoUninitialize,
        "cocreateguid" => ApiFn::CoCreateGuid,
        "cotaskmemalloc" => ApiFn::CoTaskMemAlloc,
        "cotaskmemfree" => ApiFn::CoTaskMemFree,
        "cotaskmemrealloc" => ApiFn::CoTaskMemRealloc,
        "stringfromguid2" => ApiFn::StringFromGuid2,
        "sysallocstring" => ApiFn::SysAllocString,
        "sysallocstringlen" => ApiFn::SysAllocStringLen,
        "sysfreestring" => ApiFn::SysFreeString,
        "sysstringlen" => ApiFn::SysStringLen,
        "variantinit" => ApiFn::VariantInit,
        "variantclear" => ApiFn::VariantClear,
        "iidfromstring" => ApiFn::IidFromString,
        "cocreateinstance" => ApiFn::CoCreateInstance,
        "variantchangetype" => ApiFn::VariantChangeType,
        "geterrorinfo" => ApiFn::GetErrorInfo,
        "seterrorinfo" => ApiFn::SetErrorInfo,
        "initializeslisthead" => ApiFn::InitializeSListHead,
        "waitforsingleobjectex" => ApiFn::WaitForSingleObjectEx,
        "getaddrinfo" | "getaddrinfow" => ApiFn::GetAddrInfo,
        "freeaddrinfo" => ApiFn::FreeAddrInfo,
        "wsawaitformultipleevents" => ApiFn::WsaWaitForMultipleEvents,
        "wsaenumnetworkevents" => ApiFn::WsaEnumNetworkEvents,
        "wsaioctl" => ApiFn::WsaIoctl,
        "getnameinfo" => ApiFn::GetNameInfo,
        "gethostname" => ApiFn::GetHostName,
        "gethostbyname" => ApiFn::GetHostByName,
        "gethostbyaddr" => ApiFn::GetHostByAddr,
        "inet_addr" => ApiFn::InetAddr,
        "inet_ntoa" => ApiFn::InetNtoa,
        "getaddrinfoexw" => ApiFn::GetAddrInfoExW,
        "freeaddrinfoex" | "freeaddrinfow" => ApiFn::FreeAddrInfoEx,
        "getprotobyname" => ApiFn::GetProtoByName,
        "getservbyname" => ApiFn::GetServByName,
        "getservbyport" => ApiFn::GetServByPort,
        "immgetcontext" => ApiFn::ImmGetContext,
        "immreleasecontext" => ApiFn::ImmReleaseContext,
        "immassociatecontext" => ApiFn::ImmAssociateContext,
        "immassociatecontextex" => ApiFn::ImmAssociateContextEx,
        "immgetcompositionstringw" => ApiFn::ImmGetCompositionStringW,
        "immsetcompositionstringw" => ApiFn::ImmSetCompositionStringW,
        "immnotifyime" => ApiFn::ImmNotifyIme,
        "immsetcandidatewindow" => ApiFn::ImmSetCandidateWindow,
        "immgetcandidatelistw" => ApiFn::ImmGetCandidateListW,
        "immsetcompositionwindow" => ApiFn::ImmSetCompositionWindow,
        "immgetconversionstatus" => ApiFn::ImmGetConversionStatus,
        "immgetimefilenamea" => ApiFn::ImmGetImeFileNameA,
        "immsetopenstatus" => ApiFn::ImmSetOpenStatus,
        "shgetfolderpathw" => ApiFn::ShGetFolderPathW,
        "shgetknownfolderpath" => ApiFn::ShGetKnownFolderPath,
        "shellexecutea" => ApiFn::ShellExecuteA,
        "shellexecutew" => ApiFn::ShellExecuteW,
        "hidd_getattributes" => ApiFn::HiddGetAttributes,
        "hidd_gethidguid" => ApiFn::HiddGetHidGuid,
        "hidd_getmanufacturerstring" => ApiFn::HiddGetManufacturerString,
        "hidd_getproductstring" => ApiFn::HiddGetProductString,
        "hidd_getserialnumberstring" => ApiFn::HiddGetSerialNumberString,
        "hidd_getpreparseddata" => ApiFn::HiddGetPreparsedData,
        "hidd_freepreparseddata" => ApiFn::HiddFreePreparsedData,
        "hidp_getcaps" => ApiFn::HidpGetCaps,
        "hidp_getbuttoncaps" => ApiFn::HidpGetButtonCaps,
        "hidp_getvaluecaps" => ApiFn::HidpGetValueCaps,
        "hidp_maxdatalistlength" => ApiFn::HidpMaxDataListLength,
        "hidp_getdata" => ApiFn::HidpGetData,
        "hidp_setusagevalue" => ApiFn::HidpSetUsageValue,
        "hidp_setusages" => ApiFn::HidpSetUsages,
        "cryptacquirecontexta" => ApiFn::CryptAcquireContextA,
        "cryptacquirecontextw" => ApiFn::CryptAcquireContextW,
        "cryptreleasecontext" => ApiFn::CryptReleaseContext,
        "cryptgenrandom" => ApiFn::CryptGenRandom,
        "cryptcreatehash" => ApiFn::CryptCreateHash,
        "crypthashdata" => ApiFn::CryptHashData,
        "cryptgethashparam" => ApiFn::CryptGetHashParam,
        "cryptdestroyhash" => ApiFn::CryptDestroyHash,
        "safearraycreate" => ApiFn::SafeArrayCreate,
        "safearraydestroy" => ApiFn::SafeArrayDestroy,
        "safearraygetdim" => ApiFn::SafeArrayGetDim,
        "safearraygetlbound" => ApiFn::SafeArrayGetLBound,
        "safearraygetubound" => ApiFn::SafeArrayGetUBound,
        "safearrayptrofindex" => ApiFn::SafeArrayPtrOfIndex,
        "safearrayputelement" => ApiFn::SafeArrayPutElement,
        "getfileversioninfosizea" => ApiFn::GetFileVersionInfoSizeA,
        "getfileversioninfosizew" => ApiFn::GetFileVersionInfoSizeW,
        "getfileversioninfoa" => ApiFn::GetFileVersionInfoA,
        "getfileversioninfow" => ApiFn::GetFileVersionInfoW,
        "getfileversioninfoexw" | "getfileversioninfoex" => ApiFn::GetFileVersionInfoExW,
        "getfileversioninfosizeexw" | "getfileversioninfosizeex" => {
            ApiFn::GetFileVersionInfoSizeExW
        }
        "verqueryvaluea" => ApiFn::VerQueryValueA,
        "verqueryvaluew" => ApiFn::VerQueryValueW,
        "createthread" => ApiFn::CreateThread,
        "suspendthread" => ApiFn::SuspendThread,
        "resumethread" => ApiFn::ResumeThread,
        "terminatethread" => ApiFn::TerminateThread,
        "exitthread" => ApiFn::ExitThread,
        "getexitcodethread" => ApiFn::GetExitCodeThread,
        "waitformultipleobjects" => ApiFn::WaitForMultipleObjects,
        "tlsalloc" => ApiFn::TlsAlloc,
        "tlsfree" => ApiFn::TlsFree,
        "tlssetvalue" => ApiFn::TlsSetValue,
        "tlsgetvalue" => ApiFn::TlsGetValue,
        "getcurrentthreadid" => ApiFn::GetCurrentThreadId,
        "getsysteminfo" | "getnativesysteminfo" => ApiFn::GetSystemInfo,
        "exitprocess" => ApiFn::ExitProcess,
        "closehandle" => ApiFn::CloseHandle,
        "multibytetowidechar" => ApiFn::MultiByteToWideChar,
        // ----- WP2.4/WP2.5 -------------------------------------------------
        "getcurrentprocess" => ApiFn::GetCurrentProcess,
        "getcurrentprocessid" => ApiFn::GetCurrentProcessId,
        "getprocessid" => ApiFn::GetProcessId,
        "openprocess" => ApiFn::OpenProcess,
        "terminateprocess" => ApiFn::TerminateProcess,
        "createprocessa" | "createprocess" => ApiFn::CreateProcessA,
        "createprocessw" => ApiFn::CreateProcessW,
        "createprocessasuserw" => ApiFn::CreateProcessAsUserW,
        "getexitcodeprocess" => ApiFn::GetExitCodeProcess,
        "getcommandlinew" => ApiFn::GetCommandLineW,
        "getenvironmentvariablew" => ApiFn::GetEnvironmentVariableW,
        "setenvironmentvariablew" => ApiFn::SetEnvironmentVariableW,
        "getcurrentdirectorya" | "getcurrentdirectory" => ApiFn::GetCurrentDirectoryA,
        "getcurrentdirectoryw" => ApiFn::GetCurrentDirectoryW,
        "setcurrentdirectorya" | "setcurrentdirectory" => ApiFn::SetCurrentDirectoryA,
        "setcurrentdirectoryw" => ApiFn::SetCurrentDirectoryW,
        "loadlibrarya" | "loadlibrary" => ApiFn::LoadLibraryA,
        "loadlibraryw" => ApiFn::LoadLibraryW,
        "freelibrary" => ApiFn::FreeLibrary,
        "getmodulehandlew" => ApiFn::GetModuleHandleW,
        "getmodulefilenamea" | "getmodulefilename" => ApiFn::GetModuleFileNameA,
        "getmodulefilenamew" => ApiFn::GetModuleFileNameW,
        "virtualquery" => ApiFn::VirtualQuery,
        "globalmemorystatusex" => ApiFn::GlobalMemoryStatusEx,
        "getcurrentthread" => ApiFn::GetCurrentThread,
        "getthreadid" => ApiFn::GetThreadId,
        "setthreadpriority" => ApiFn::SetThreadPriority,
        "getthreadpriority" => ApiFn::GetThreadPriority,
        "switchtothread" => ApiFn::SwitchToThread,
        "setthreaddescription" => ApiFn::SetThreadDescription,
        "getthreaddescription" => ApiFn::GetThreadDescription,
        "queueuserworkitem" => ApiFn::QueueUserWorkItem,
        "createeventw" => ApiFn::CreateEventW,
        "pulseevent" => ApiFn::PulseEvent,
        "openeventa" | "openevent" => ApiFn::OpenEventA,
        "openeventw" => ApiFn::OpenEventW,
        "createmutexw" => ApiFn::CreateMutexW,
        "openmutexa" | "openmutex" => ApiFn::OpenMutexA,
        "openmutexw" => ApiFn::OpenMutexW,
        "createsemaphorew" => ApiFn::CreateSemaphoreW,
        "opensemaphorea" | "opensemaphore" => ApiFn::OpenSemaphoreA,
        "opensemaphorew" => ApiFn::OpenSemaphoreW,
        "duplicatehandle" => ApiFn::DuplicateHandle,
        "gettickcount" => ApiFn::GetTickCount,
        "timegettime" => ApiFn::TimeGetTime,
        "queryperformancecounter" => ApiFn::QueryPerformanceCounter,
        "queryperformancefrequency" => ApiFn::QueryPerformanceFrequency,
        "getsystemtimeasfiletime" => ApiFn::GetSystemTimeAsFileTime,
        "getsystemtime" => ApiFn::GetSystemTime,
        "getlocaltime" => ApiFn::GetLocalTime,
        "widechartomultibyte" => ApiFn::WideCharToMultiByte,
        // ----- WP2.3: sandboxed files + registry ---------------------------
        "createfilea" | "createfile" => ApiFn::CreateFileA,
        "createfilew" => ApiFn::CreateFileW,
        "readfile" => ApiFn::ReadFile,
        "writefile" => ApiFn::WriteFile,
        "setfilepointer" => ApiFn::SetFilePointer,
        "setfilepointerex" => ApiFn::SetFilePointerEx,
        "getfilesize" => ApiFn::GetFileSize,
        "getfilesizeex" => ApiFn::GetFileSizeEx,
        "getfileattributesa" | "getfileattributes" => ApiFn::GetFileAttributesA,
        "getfileattributesw" => ApiFn::GetFileAttributesW,
        "setfileattributesa" | "setfileattributes" => ApiFn::SetFileAttributesA,
        "setfileattributesw" => ApiFn::SetFileAttributesW,
        "deletefilea" | "deletefile" => ApiFn::DeleteFileA,
        "deletefilew" => ApiFn::DeleteFileW,
        "createdirectorya" | "createdirectory" => ApiFn::CreateDirectoryA,
        "createdirectoryw" => ApiFn::CreateDirectoryW,
        "removedirectorya" | "removedirectory" => ApiFn::RemoveDirectoryA,
        "removedirectoryw" => ApiFn::RemoveDirectoryW,
        "getfiletype" => ApiFn::GetFileType,
        "flushfilebuffers" => ApiFn::FlushFileBuffers,
        "setendoffile" => ApiFn::SetEndOfFile,
        "getfullpathnamea" | "getfullpathname" => ApiFn::GetFullPathNameA,
        "getfullpathnamew" => ApiFn::GetFullPathNameW,
        "regopenkeyexa" | "regopenkeyex" => ApiFn::RegOpenKeyExA,
        "regopenkeyexw" => ApiFn::RegOpenKeyExW,
        "regcreatekeyexa" | "regcreatekeyex" => ApiFn::RegCreateKeyExA,
        "regcreatekeyexw" => ApiFn::RegCreateKeyExW,
        "regclosekey" => ApiFn::RegCloseKey,
        "regsetvalueexa" | "regsetvalueex" => ApiFn::RegSetValueExA,
        "regsetvalueexw" => ApiFn::RegSetValueExW,
        "regsetvaluea" | "regsetvalue" => ApiFn::RegSetValueA,
        "regsetvaluew" => ApiFn::RegSetValueW,
        "regqueryvalueexa" | "regqueryvalueex" => ApiFn::RegQueryValueExA,
        "regqueryvalueexw" => ApiFn::RegQueryValueExW,
        "regcreatekeya" | "regcreatekey" => ApiFn::RegCreateKeyA,
        "regcreatekeyw" => ApiFn::RegCreateKeyW,
        "regqueryvaluea" | "regqueryvalue" => ApiFn::RegQueryValueA,
        "regqueryvaluew" => ApiFn::RegQueryValueW,
        "regflushkey" => ApiFn::RegFlushKey,
        "regqueryinfokeya" | "regqueryinfokey" => ApiFn::RegQueryInfoKeyA,
        "regqueryinfokeyw" => ApiFn::RegQueryInfoKeyW,
        "regconnectregistrya" | "regconnectregistry" => ApiFn::RegConnectRegistryA,
        "regconnectregistryw" => ApiFn::RegConnectRegistryW,
        "regloadkeya" | "regloadkey" => ApiFn::RegLoadKeyA,
        "regloadkeyw" => ApiFn::RegLoadKeyW,
        "regsavekeya" | "regsavekey" => ApiFn::RegSaveKeyA,
        "regsavekeyw" => ApiFn::RegSaveKeyW,
        "getusernamea" | "getusername" => ApiFn::GetUserNameA,
        "getusernamew" => ApiFn::GetUserNameW,
        "reggetvaluea" | "reggetvalue" => ApiFn::RegGetValueA,
        "reggetvaluew" => ApiFn::RegGetValueW,
        "regdeletevaluea" | "regdeletevalue" => ApiFn::RegDeleteValueA,
        "regdeletevaluew" => ApiFn::RegDeleteValueW,
        "regdeletekeya" | "regdeletekey" => ApiFn::RegDeleteKeyA,
        "regdeletekeyw" => ApiFn::RegDeleteKeyW,
        "regdeletekeyexa" => ApiFn::RegDeleteKeyExA,
        "regdeletekeyexw" => ApiFn::RegDeleteKeyExW,
        "regenumvaluea" | "regenumvalue" => ApiFn::RegEnumValueA,
        "regenumvaluew" => ApiFn::RegEnumValueW,
        "regenumkeyexa" | "regenumkeyex" => ApiFn::RegEnumKeyExA,
        "regenumkeyexw" => ApiFn::RegEnumKeyExW,
        "setdlldirectorya" | "setdlldirectory" => ApiFn::SetDllDirectoryA,
        "setdlldirectoryw" => ApiFn::SetDllDirectoryW,
        "getdlldirectorya" | "getdlldirectory" => ApiFn::GetDllDirectoryA,
        "getdlldirectoryw" => ApiFn::GetDllDirectoryW,
        "adddlldirectory" => ApiFn::AddDllDirectory,
        "removedlldirectory" => ApiFn::RemoveDllDirectory,
        "setdefaultdlldirectories" => ApiFn::SetDefaultDllDirectories,
        _ => return None,
    })
}

pub(crate) fn normalize_module(name: &str) -> String {
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
    let lower = file.to_ascii_lowercase();
    lower.strip_suffix(".dll").unwrap_or(&lower).to_owned()
}

pub(crate) fn normalize_export(name: &str) -> String {
    let mut text = name.trim().to_ascii_lowercase();
    if let Some(stripped) = text.strip_prefix('_') {
        text = stripped.to_owned();
    }
    if let Some(at) = text.find('@') {
        if text[at + 1..].chars().all(|c| c.is_ascii_digit()) {
            text.truncate(at);
        }
    }
    text
}

/// Public alias for [`normalize_export`] used by sibling modules
/// (the Phase 1 OpenGL export matrix in [`crate::opengl`]).
#[must_use]
pub fn normalize_export_pub(name: &str) -> String {
    normalize_export(name)
}

/// Guest environment block.  Keys are stored uppercase, like Win32.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    vars: BTreeMap<String, String>,
    /// Guest command line (ANSI).
    pub command_line: String,
}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}

impl Environment {
    /// Create an empty environment.
    #[must_use]
    pub fn new() -> Self {
        Self {
            vars: BTreeMap::new(),
            command_line: String::new(),
        }
    }

    /// Case-insensitive variable lookup.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars
            .get(&name.to_ascii_uppercase())
            .map(String::as_str)
    }

    /// Set a variable (case-insensitive).
    pub fn set(&mut self, name: &str, value: &str) {
        if !name.is_empty() {
            self.vars
                .insert(name.to_ascii_uppercase(), value.to_owned());
        }
    }

    /// Remove a variable, returning whether it existed.
    pub fn remove(&mut self, name: &str) -> bool {
        self.vars.remove(&name.to_ascii_uppercase()).is_some()
    }

    /// All variables in canonical (uppercase) order.
    #[must_use]
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// Serialize as a NUL-separated `KEY=VALUE` block with a final NUL.
    #[must_use]
    pub fn as_block(&self) -> Vec<u8> {
        let mut block = Vec::new();
        for (key, value) in &self.vars {
            block.extend_from_slice(key.as_bytes());
            block.push(b'=');
            block.extend_from_slice(value.as_bytes());
            block.push(0);
        }
        block.push(0);
        block
    }
}

/// A native thunk has the same calling convention as a built-in API.
pub type NativeThunk = fn(&mut Win32, &[u64]) -> u64;

/// One exported function of a registered native DLL.
#[derive(Clone, Debug)]
pub struct NativeExport {
    /// Export name (case-insensitive at lookup time).
    pub name: String,
    /// Guest address returned by `GetProcAddress`.
    pub address: u64,
    /// Called by [`Win32::dispatch`] / [`Win32::call_address`].
    pub thunk: NativeThunk,
}

/// A DLL supplied by the loader.
#[derive(Clone, Debug)]
pub struct NativeModule {
    /// DLL name, with or without `.dll`.
    pub name: String,
    /// Guest base address returned by `GetModuleHandleA`.
    pub base: u64,
    /// Thunk exports.
    pub exports: Vec<NativeExport>,
}

#[derive(Clone, Debug)]
struct ProcEntry {
    address: u64,
    module: String,
    name: String,
    api: Option<ApiFn>,
    thunk: Option<NativeThunk>,
}

/// Emulated Win32 process state.
#[derive(Debug)]
pub struct Win32 {
    /// Guest virtual memory.
    pub memory: WindowsMemory,
    /// Guest heaps.
    pub heap: HeapManager,
    /// Kernel object handles.
    pub handles: HandleTable,
    /// Environment and command line.
    pub env: Environment,
    /// Guest threads.
    pub threads: ThreadManager,
    /// Structured exception handler chain.
    pub seh: SehManager,
    /// Guest `GetLastError` value.
    pub last_error: u32,
    /// Set by `ExitProcess`.
    pub exited: bool,
    sync: SyncManager,
    /// Explicit scheduling requests for the core, in order.
    scheduling_requests: Vec<SchedulingRequest>,
    /// Thread-local storage slots + per-thread values.
    pub tls: TlsManager,
    /// Thread/wait transition trace log.
    trace_log: Vec<TraceEvent>,
    /// Optional trace hook invoked for every event.
    trace_hook: Option<TraceHook>,
    native_modules: Vec<NativeModule>,
    procedures: Vec<ProcEntry>,
    next_module_base: u64,
    next_proc_address: u64,
    named_objects: BTreeMap<String, u64>,
    debug_log: Vec<String>,
    command_line_address: u64,
    command_line_w_address: u64,
    start: Instant,
    arch: GuestArch,
    /// Guest process id reported by `GetCurrentProcessId` (synthetic,
    /// deterministic; children start at 5000+).
    pub process_id: u32,
    /// Final exit code once clean shutdown began, else `None`.
    exit_code_value: Option<u32>,
    current_directory: String,
    executable_path: String,
    /// Actual load base of the main guest executable (`GetModuleHandleW(NULL)`).
    main_module_base: u64,
    children: Vec<ChildProcess>,
    next_child_pid: u32,
    /// Cached handle for our own process object (`GetCurrentProcess`).
    current_process_handle: Option<u64>,
    /// Cached real handles handed out by `GetCurrentThread`, per thread.
    current_thread_handles: BTreeMap<u32, u64>,
    /// Parked guest waits keyed by waiting (windows) thread id.  Recorded
    /// when a wait emits a scheduling request; cleared when the wait is
    /// satisfied, expires, or the process shuts down.  Backs wait-chain
    /// diagnostics; the core mirrors these into its own scheduler.
    pending_waits: BTreeMap<u32, WaitRequest>,
    /// Guest PE TLS-directory callback sets, in registration order.
    guest_tls_callbacks: Vec<GuestTlsCallbackSet>,
    /// `LoadLibrary` reference counts by normalized module name.
    module_refcounts: BTreeMap<String, u32>,
    /// Sandboxed file runtime (WP2.3).  Denies every path until a
    /// [`SandboxPolicy`] with allowed roots is installed.
    pub files: FileManager,
    /// Sandboxed registry store (WP2.3).
    pub registry: RegistryStore,
    /// Guest OpenGL/WGL compatibility state (`opengl32.dll`/`glew32.dll`
    /// thunks; Phase 9/10, see [`crate::glcompat`]). The `opengl32.dll` and
    /// `glew32.dll` native modules are registered in [`Win32::new`], so
    /// loader imports and `wglGetProcAddress` resolve through here on the
    /// CPU renderer — no host OpenGL is ever loaded.
    pub gl: crate::glcompat::GlCompat,
    /// Phase 1 OpenGL/WGL state surface (see [`crate::opengl`]); the
    /// primary `opengl32.dll`/`gdi32.dll` context manager. Phase 9/10
    /// glue in [`crate::glcompat`] complements it (Cocos dispatch,
    /// diagnostics) and registers only symbols this surface lacks.
    pub opengl: crate::opengl::OpenGlManager,
    /// USER32 window, class and message-queue state.
    pub user32: crate::user32::User32,
    /// GDI32 device-context and object table.
    pub gdi: crate::gdi32::Gdi32,
    /// D3D11/DXGI COM objects and vtables.
    pub com: crate::d3d11::Com,
    /// D3D9 COM objects, device state and vtables.
    pub d3d9: crate::d3d9::D3d9,
    /// D3D12 COM objects and per-list command translators.
    pub d3d12: crate::d3d12::D3d12,
    /// COM tail state (per-thread `IErrorInfo` pointers).
    pub ole: crate::ole::Ole,
    /// Shell tail state (windows accepting dropped files).
    pub shell: crate::shell32::Shell,
    /// Security / SSPI / NCrypt / event-log state.
    pub security: crate::security::Security,
    /// bcrypt symmetric keys: handle -> (expanded AES key, original key bytes).
    bcrypt_keys: BTreeMap<u64, (crate::aes::AesKey, Vec<u8>)>,
    /// bcrypt key chaining mode: 0 = ECB, 1 = CBC (per key handle).
    bcrypt_key_modes: BTreeMap<u64, u32>,
    /// bcrypt algorithm chaining mode set through `BCryptSetProperty`.
    bcrypt_provider_modes: BTreeMap<u64, u32>,
    /// WinMM multimedia audio, timers and MCI state.
    pub winmm: crate::winmm::Winmm,
    /// DirectSound COM objects, sound buffers and vtables.
    pub dsound: crate::dsound::Dsound,
    /// XInput controller state (vibration, keystrokes, enable flag).
    pub xinput: crate::xinput::Xinput,
    /// DirectInput 8 COM objects and device state.
    pub dinput8: crate::dinput8::Dinput8,
    /// Host input mirrored into the guest-facing XInput model.
    pub input: nexarch_input::InputState,
    /// Kernel32 compatibility-tail state (console, mappings, file locks).
    pub k32: crate::k32extra::K32State,
    /// DLL search directories and `LOAD_LIBRARY_SEARCH_*` defaults
    /// (`SetDllDirectory`, `AddDllDirectory`, `SetDefaultDllDirectories`).
    dll_search: crate::library::DllSearchState,
    /// Phase 5–7 CPU GL context (textures/shaders/framebuffers) backing the
    /// `crate::gl567` thunks; created lazily on first Phase 5–7 call.
    pub gl567: Option<nexarch_graphics::gl::GlContext>,
    /// Guest critical-section objects keyed by guest struct address:
    /// `(owning thread id, recursion count, spin count)`.
    pub(crate) critical_sections: BTreeMap<u64, (u32, u32, u32)>,
    /// Threads parked acquiring a critical section, per CS address:
    /// `(tid, wake event handle)`. Ownership transfers to the front
    /// waiter on unlock (contended Enter no longer lies about
    /// acquisition — see `enter_critical_section`).
    cs_waiters: BTreeMap<u64, VecDeque<(u32, u64)>>,
    /// Threads parked acquiring an SRWLOCK, per lock address:
    /// `(tid, wake event handle, shared)`. Each waiter parks on its
    /// own synthetic event (a shared event would wake non-owners).
    srw_waiters: BTreeMap<u64, VecDeque<(u32, u64, bool)>>,
    /// Host-backed Winsock socket state (see [`crate::net`]).
    net: crate::net::Winsock,
    /// Open CryptoAPI provider handles: id -> algorithm id (0 = generic).
    crypto_providers: BTreeMap<u64, u32>,
    /// CryptoAPI hash objects: handle -> (algorithm id, accumulated data).
    crypto_hashes: BTreeMap<u64, (u32, Vec<u8>)>,
    /// Open certificate stores: handle -> encoded certificates.
    cert_stores: BTreeMap<u64, Vec<Vec<u8>>>,
    /// Access tokens minted by the advapi32 token APIs (handle -> state).
    pub(crate) tokens: BTreeMap<u64, crate::security::TokenState>,
    /// Next LUID counter for `AllocateLocallyUniqueId`.
    pub(crate) next_luid: u64,
    /// Currently impersonated token handle (0 = none).
    pub(crate) impersonated_token: u64,
    /// Live ETW provider registrations.
    pub(crate) etw_providers: BTreeSet<u64>,
    /// Next ETW registration handle.
    pub(crate) next_etw_handle: u64,
    /// Live guest `CERT_CONTEXT` objects and the allocations they own.
    cert_contexts: BTreeMap<u64, CertContextAllocation>,
    /// Next CryptoAPI object id.
    next_crypto: u64,
    /// Guest address registered with `SetUnhandledExceptionFilter`.
    unhandled_exception_filter: u64,
    /// `FindFirstFile` search state keyed by the returned handle.
    pub(crate) find_handles: BTreeMap<u64, VecDeque<(String, u32, u64, std::time::SystemTime)>>,
    /// Address registered with `_set_new_handler` (0 = none).
    pub(crate) new_handler: u64,
    /// Guest scratch holding the CRT `__iob_func` FILE array and CRT globals.
    pub(crate) crt_scratch: u64,
    /// CRT stdio state keyed by descriptor number (`fopen` FILEs and
    /// `_open`-style fds share this table).
    crt_files: BTreeMap<u64, CrtFileState>,
    /// Next CRT descriptor to assign (0/1/2 are stdin/stdout/stderr).
    next_crt_fd: u64,
    /// XMM argument registers captured for the current guest call (x64).
    /// Variadic and floating-point CRT arguments arrive here, not in the
    /// integer argument slots.
    pub crt_xmm: [u128; 4],
    /// Pending floating-point return value of a CRT call: the session moves
    /// it into XMM0 (x64) or the x87 stack (x86) after dispatch.
    crt_float_return: Option<FloatReturn>,
    /// CRT process state (signal handlers, locale, exit functions, ...).
    pub crt: CrtState,
}

/// Per-descriptor CRT stdio state (position is tracked by the sandbox
/// `FileManager` open-file entry; this holds the CRT-level flags).
#[derive(Clone, Debug)]
struct CrtFileState {
    /// Sandbox handle from `FileManager::open`.
    handle: u64,
    /// Set once a read reaches end-of-file.
    eof: bool,
    /// Sticky stream error indicator, cleared by `clearerr`.
    error: bool,
    /// `ungetc` pushback bytes, consumed ahead of the file proper.
    pushback: std::collections::VecDeque<u8>,
}

/// Floating-point value returned by a CRT API call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FloatReturn {
    /// 32-bit `float` result.
    F32(f32),
    /// 64-bit `double` result.
    F64(f64),
}

/// CRT process state with no Win32 equivalent (signal handlers, locale,
/// parameter handlers, registered exit functions).
#[derive(Clone, Debug, Default)]
pub struct CrtState {
    /// Handlers installed through `signal` (signal number -> handler).
    pub signal_handlers: BTreeMap<u32, u64>,
    /// `_set_invalid_parameter_handler` handler.
    pub invalid_parameter_handler: u64,
    /// `_set_abort_behavior` flags.
    pub abort_behavior: u32,
    /// `_set_new_mode` value.
    pub new_mode: u32,
    /// Current `setlocale` name.
    pub locale: String,
    /// Functions registered through `_crt_atexit`/`atexit`, in order.
    pub exit_functions: Vec<u64>,
    /// Continuation pointer of the previous `strtok` call.
    pub strtok_next: u64,
    /// Translation mode per descriptor set through `_setmode`
    /// (`O_TEXT`/`O_BINARY`); absent means the CRT default `O_TEXT`.
    pub stream_modes: BTreeMap<u64, u32>,
    /// Advisory byte-range locks taken through `_locking`: descriptor ->
    /// `(offset, length, exclusive)` triples.
    pub byte_locks: BTreeMap<u64, Vec<(u64, u64, bool)>>,
    /// Signals raised through `raise` whose guest handler the session has
    /// not delivered yet (the Win32 layer cannot call guest code itself).
    pub pending_signals: VecDeque<u32>,
    /// Guest address of the lazily built `__sys_errlist` pointer array.
    pub sys_errlist: u64,
    /// Guest address of the `__sys_nerr` count variable.
    pub sys_nerr: u64,
    /// Open `_popen` streams handed out by the CRT: guest `FILE*` ->
    /// descriptor.
    pub popen_streams: BTreeMap<u64, u64>,
    /// Counter backing the unique names returned by `tmpnam`/`_tempnam`.
    pub temp_counter: u64,
}

/// One entry of a wait-chain snapshot: a parked guest thread, the objects
/// it waits on (snapshotted, nothing consumed), and whether the wait is
/// satisfiable *right now*.
#[derive(Clone, Debug, PartialEq)]
pub struct WaitChainEntry {
    /// Waiting (windows) thread id.
    pub thread_id: u32,
    /// Handles waited on (pseudo-handles already resolved to real ones).
    pub handles: Vec<u64>,
    /// `WAIT_ALL` vs `WAIT_ANY`.
    pub wait_all: bool,
    /// Timeout in ms (`INFINITE` preserved).
    pub timeout_ms: u32,
    /// Per-handle snapshots (same order as `handles`).
    pub objects: Vec<Option<HandleSnapshot>>,
    /// Non-consuming satisfiability of the whole wait right now.
    pub satisfied_now: bool,
}

impl Default for Win32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32 {
    /// Create a fresh Win32 environment with the documented system DLLs and
    /// one default heap.
    #[must_use]
    pub fn new() -> Self {
        let mut memory = WindowsMemory::new();
        let command_line_address = setup_area(&mut memory, COMMAND_LINE_BASE, COMMAND_LINE_SIZE);
        if command_line_address != 0 {
            let _ = memory.write(command_line_address, b"\0");
            let _ = memory.write_u16(command_line_address + 0x2000, 0);
        }
        let _ = setup_area(&mut memory, HEAP_ARENA_BASE, HEAP_ARENA_SIZE);

        let mut win32 = Self {
            memory,
            heap: HeapManager::new(),
            handles: HandleTable::new(),
            env: Environment::new(),
            threads: ThreadManager::new(),
            seh: SehManager::new(),
            last_error: 0,
            exited: false,
            sync: SyncManager::new(),
            scheduling_requests: Vec::new(),
            tls: TlsManager::new(),
            trace_log: Vec::new(),
            trace_hook: None,
            native_modules: Vec::new(),
            procedures: Vec::new(),
            next_module_base: FIRST_MODULE_BASE,
            next_proc_address: FIRST_PROC_ADDRESS,
            named_objects: BTreeMap::new(),
            debug_log: Vec::new(),
            command_line_address,
            command_line_w_address: if command_line_address == 0 {
                0
            } else {
                command_line_address + 0x2000
            },
            start: Instant::now(),
            arch: GuestArch::X64,
            process_id: 1000,
            exit_code_value: None,
            current_directory: "C:\\".to_owned(),
            executable_path: "C:\\NexArch\\guest.exe".to_owned(),
            main_module_base: 0x0040_0000,
            children: Vec::new(),
            next_child_pid: 5000,
            current_process_handle: None,
            current_thread_handles: BTreeMap::new(),
            pending_waits: BTreeMap::new(),
            guest_tls_callbacks: Vec::new(),
            module_refcounts: BTreeMap::new(),
            files: FileManager::new(),
            registry: RegistryStore::new(),
            gl: crate::glcompat::GlCompat::new(),
            opengl: crate::opengl::OpenGlManager::new(),
            user32: crate::user32::User32::new(),
            gdi: crate::gdi32::Gdi32::new(),
            com: crate::d3d11::Com::new(),
            d3d9: crate::d3d9::D3d9::new(),
            d3d12: crate::d3d12::D3d12::new(),
            ole: crate::ole::Ole::default(),
            shell: crate::shell32::Shell::default(),
            security: crate::security::Security::new(),
            bcrypt_keys: BTreeMap::new(),
            bcrypt_key_modes: BTreeMap::new(),
            bcrypt_provider_modes: BTreeMap::new(),
            winmm: crate::winmm::Winmm::new(),
            dsound: crate::dsound::Dsound::new(),
            xinput: crate::xinput::Xinput::new(),
            dinput8: crate::dinput8::Dinput8::new(),
            input: nexarch_input::InputState::new(),
            k32: crate::k32extra::K32State::new(),
            dll_search: crate::library::DllSearchState::new(),
            gl567: None,
            critical_sections: BTreeMap::new(),
            cs_waiters: BTreeMap::new(),
            srw_waiters: BTreeMap::new(),
            net: crate::net::Winsock::new(),
            crypto_providers: BTreeMap::new(),
            crypto_hashes: BTreeMap::new(),
            cert_stores: BTreeMap::new(),
            tokens: BTreeMap::new(),
            next_luid: 0x1000,
            impersonated_token: 0,
            etw_providers: BTreeSet::new(),
            next_etw_handle: 1,
            cert_contexts: BTreeMap::new(),
            next_crypto: 1,
            unhandled_exception_filter: 0,
            find_handles: BTreeMap::new(),
            new_handler: 0,
            crt_scratch: 0,
            crt_files: BTreeMap::new(),
            next_crt_fd: 3,
            crt_xmm: [0; 4],
            crt_float_return: None,
            crt: CrtState::default(),
        };
        for &(name, base) in &BUILTIN_MODULES {
            win32.native_modules.push(NativeModule {
                name: name.to_owned(),
                base,
                exports: Vec::new(),
            });
        }
        // Guest string scratch for glGetString/wglGetExtensionsString* answers.
        let gl_string_address = setup_area(&mut win32.memory, GL_STRING_BASE, GL_STRING_SIZE);
        if gl_string_address != 0 {
            win32
                .gl
                .configure_string_scratch(gl_string_address, GL_STRING_SIZE);
        }
        // CRT scratch: three zeroed FILE entries (256 bytes apart) whose
        // _flag/_file fields are initialised below once `win32` exists.
        win32.crt_scratch = setup_area(&mut win32.memory, 0x0024_0000, 0x0001_0000);
        if win32.crt_scratch != 0 {
            let x64 = win32.arch == GuestArch::X64;
            for index in 0..3u64 {
                let entry = win32.crt_scratch + index * 0x100;
                let flag_at = entry + if x64 { 24 } else { 12 };
                let file_at = entry + if x64 { 28 } else { 16 };
                let flag: u32 = if index == 0 { 0x0001 } else { 0x0002 };
                let _ = win32.memory.write_u32(flag_at, flag);
                let _ = win32.memory.write_u32(file_at, index as u32);
            }
        }
        // opengl32.dll / glew32.dll thunk modules (no host GL DLL is loaded).
        // Phase 1 registers the primary surface first; the Phase 9/10 glue
        // then adds glew32.dll and any opengl32 symbol Phase 1 lacks.
        let _ = crate::opengl::register_opengl_modules(&mut win32);
        crate::glcompat::register_glcompat_modules(&mut win32);
        crate::user32::register_user32_modules(&mut win32);
        crate::gdi32::register_gdi32_modules(&mut win32);
        crate::d3d11::register_com_modules(&mut win32);
        crate::d3d9::register_d3d9_modules(&mut win32);
        crate::d3d12::register_d3d12_modules(&mut win32);
        crate::ole::register_ole_modules(&mut win32);
        crate::shell32::register_shell32_modules(&mut win32);
        crate::security::register_security_modules(&mut win32);
        crate::winmm::register_winmm_modules(&mut win32);
        crate::dsound::register_dsound_modules(&mut win32);
        crate::xinput::register_xinput_modules(&mut win32);
        crate::dinput8::register_dinput8_modules(&mut win32);
        crate::dbghelp::register_dbghelp_modules(&mut win32);
        crate::winhttp::register_winhttp_modules(&mut win32);
        crate::wininet::register_wininet_modules(&mut win32);
        crate::dwmapi::register_dwmapi_modules(&mut win32);
        crate::iphlpapi::register_iphlpapi_modules(&mut win32);
        crate::shlwapi::register_shlwapi_modules(&mut win32);
        crate::userenv::register_userenv_modules(&mut win32);
        crate::psapi::register_psapi_modules(&mut win32);
        crate::miscsvc::register_miscsvc_modules(&mut win32);
        crate::k32extra::register_k32_modules(&mut win32);
        crate::k32misc::register_misc_modules(&mut win32);
        crate::setupapi::register_setupapi_modules(&mut win32);
        crate::d3dperf::register_d3dperf_modules(&mut win32);
        win32
    }

    /// Snapshot of the authoritative guest memory map (the same regions
    /// the CPU executes against).
    #[must_use]
    pub fn memory_map(&self) -> MemoryMap {
        self.memory.memory_map()
    }

    /// Human-readable memory-map diagnostics for the guest address space.
    #[must_use]
    pub fn format_memory_map(&self) -> String {
        self.memory.format_memory_map()
    }

    /// Guest architecture reported by `GetSystemInfo`.
    #[must_use]
    pub const fn arch(&self) -> GuestArch {
        self.arch
    }

    /// Set the architecture reported by `GetSystemInfo`.
    pub fn set_arch(&mut self, arch: GuestArch) {
        self.arch = arch;
    }

    /// Guest address of the NUL-terminated command line.
    #[must_use]
    pub const fn command_line_address(&self) -> u64 {
        self.command_line_address
    }

    /// Write a new command line into guest memory.
    pub fn set_command_line(&mut self, text: &str) -> Result<u64> {
        if self.command_line_address == 0 {
            return Err(NexError::OutOfMemory);
        }
        let address = self.command_line_address;
        let length = self.write_cstring(address, text, COMMAND_LINE_SIZE as usize)?;
        self.env.command_line = text.to_owned();
        if self.command_line_w_address != 0 {
            let _ = crate::string::write_wide_cstring(
                &mut self.memory,
                self.command_line_w_address,
                text,
            );
        }
        Ok(length as u64)
    }

    /// Guest address of the wide (`GetCommandLineW`) command line.
    #[must_use]
    pub const fn command_line_w_address(&self) -> u64 {
        self.command_line_w_address
    }

    /// Final process exit code, or `None` while running.
    #[must_use]
    pub const fn exit_code(&self) -> Option<u32> {
        self.exit_code_value
    }

    /// Current directory as the guest sees it (normalized, `C:\` style).
    #[must_use]
    pub fn current_directory(&self) -> &str {
        &self.current_directory
    }

    /// Set the current directory (host-side; used by `Process::initialize`).
    /// Normalizes separators/dots; empty input keeps the current value.
    pub fn set_current_directory_str(&mut self, dir: &str) -> bool {
        if dir.trim().is_empty() {
            return false;
        }
        self.current_directory = crate::path::normalize(dir);
        true
    }

    /// Install the sandbox policy for the file runtime.  The policy's
    /// current directory becomes the guest current directory.
    pub fn set_sandbox_policy(&mut self, mut policy: SandboxPolicy) {
        let dir = crate::path::resolve_absolute(&policy.current_dir, "C:\\");
        policy.current_dir = dir.clone();
        self.current_directory = dir;
        self.files.set_policy(policy);
    }

    /// Sandbox policy currently governing the file runtime.
    #[must_use]
    pub fn sandbox_policy(&self) -> &SandboxPolicy {
        self.files.policy()
    }

    /// Add a guest→host root to the sandbox policy.
    pub fn add_sandbox_root(&mut self, root: crate::files::SandboxRoot) {
        self.sync_sandbox_current_dir();
        self.files.add_root(root);
    }

    /// Point the registry store at a backing file (loading it if present).
    pub fn set_registry_backing_file(
        &mut self,
        path: impl Into<std::path::PathBuf>,
    ) -> std::result::Result<(), RegError> {
        self.registry.set_backing_file(path)
    }

    /// Keep the sandbox policy's current directory in sync with the
    /// guest-visible one (the latter is authoritative for `Win32`, the
    /// former is what relative file resolution uses).
    fn sync_sandbox_current_dir(&mut self) {
        if self.files.policy().current_dir != self.current_directory {
            let dir = self.current_directory.clone();
            self.files.policy_mut().current_dir = dir;
        }
    }

    /// Executable path reported by `GetModuleFileName*` for the main module.
    #[must_use]
    pub fn executable_path(&self) -> &str {
        &self.executable_path
    }

    /// Set the main executable path (host-side; `Process::initialize`).
    pub fn set_executable_path(&mut self, path: &str) {
        if !path.is_empty() {
            self.executable_path = crate::path::normalize(path);
        }
    }

    /// Record the actual load base of the main guest executable.
    pub fn set_main_module_base(&mut self, base: u64) {
        if base != 0 {
            self.main_module_base = base;
        }
    }

    /// Load base of the main guest executable.
    #[must_use]
    pub const fn main_module_base(&self) -> u64 {
        self.main_module_base
    }

    /// DLL search configuration (`SetDllDirectory`, `AddDllDirectory`,
    /// `SetDefaultDllDirectories`). The loader builds its search order
    /// from this state.
    #[must_use]
    pub fn dll_search(&self) -> &crate::library::DllSearchState {
        &self.dll_search
    }

    /// Mutable DLL search configuration (host-side setup).
    pub fn dll_search_mut(&mut self) -> &mut crate::library::DllSearchState {
        &mut self.dll_search
    }

    /// Whether `name` refers to the main executable module.
    fn is_main_module_name(&self, name: &str) -> bool {
        let wanted = normalize_module(name);
        let exe_name = self
            .executable_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&self.executable_path);
        normalize_module(exe_name) == wanted
    }

    /// Child processes created via `CreateProcess*`, in creation order.
    #[must_use]
    pub fn children(&self) -> &[ChildProcess] {
        &self.children
    }

    /// Look up a child process by pid.
    #[must_use]
    pub fn child(&self, pid: u32) -> Option<&ChildProcess> {
        self.children.iter().find(|c| c.pid == pid)
    }

    /// Register guest PE TLS-directory callbacks for a module (loader/session
    /// hook; the core executes them).  Registration order is preserved.
    pub fn register_guest_tls_callbacks(&mut self, set: GuestTlsCallbackSet) {
        self.guest_tls_callbacks.push(set);
    }

    /// Registered guest TLS callback sets, in registration order.
    #[must_use]
    pub fn guest_tls_callbacks(&self) -> &[GuestTlsCallbackSet] {
        &self.guest_tls_callbacks
    }

    /// Flat guest TLS callback addresses for `reason`, module order first.
    #[must_use]
    pub fn guest_tls_callbacks_for(&self, reason: u32) -> Vec<u64> {
        self.guest_tls_callbacks
            .iter()
            .flat_map(|s| s.callbacks_for(reason).iter().copied())
            .collect()
    }

    /// Register the Phase 1 OpenGL native modules (`opengl32.dll`,
    /// `gdi32.dll`, user32 DC helpers). Idempotent: `Win32::new()` already
    /// registers them, so this is a no-op in practice and exists as the
    /// explicit host entry point. Returns the `opengl32.dll` guest base.
    pub fn register_opengl32(&mut self) -> u64 {
        crate::opengl::register_opengl32(self)
    }

    /// API coverage report (see [`crate::capability`]).
    #[must_use]
    pub fn coverage_report(&self) -> crate::capability::CoverageReport {
        crate::capability::coverage_report()
    }

    /// Strings passed to `OutputDebugStringA`, oldest first.
    #[must_use]
    pub fn debug_log(&self) -> &[String] {
        &self.debug_log
    }

    /// Clear the debug-string log.
    pub fn clear_debug_log(&mut self) {
        self.debug_log.clear();
    }

    /// Registered modules (built-ins first).
    #[must_use]
    pub fn native_modules(&self) -> &[NativeModule] {
        &self.native_modules
    }

    /// Register a native DLL, assigning a base address when it is zero.
    /// Returns the module base.
    pub fn register_native_module(&mut self, mut module: NativeModule) -> u64 {
        if module.base == 0 {
            module.base = self.next_module_base;
            self.next_module_base = self.next_module_base.saturating_add(0x0001_0000);
        }
        for export in &mut module.exports {
            if export.address == 0 {
                export.address = self.next_proc_address;
                self.next_proc_address = self.next_proc_address.saturating_add(8);
            }
            self.procedures.push(ProcEntry {
                address: export.address,
                module: module.name.clone(),
                name: export.name.clone(),
                api: None,
                thunk: Some(export.thunk),
            });
        }
        module.normalize_name();
        let base = module.base;
        self.native_modules.push(module);
        base
    }

    /// Register a single export, adding the module when needed.  Returns the
    /// guest address usable with [`Win32::call_address`].
    pub fn register_native_export(
        &mut self,
        module: &str,
        name: &str,
        thunk: NativeThunk,
    ) -> Result<u64> {
        let key = normalize_module(module);
        let index = if let Some(index) = self
            .native_modules
            .iter()
            .position(|m| normalize_module(&m.name) == key)
        {
            index
        } else {
            let base = self.next_module_base;
            self.next_module_base = self.next_module_base.saturating_add(0x0001_0000);
            self.native_modules.push(NativeModule {
                name: format!("{key}.dll"),
                base,
                exports: Vec::new(),
            });
            self.native_modules.len() - 1
        };
        let address = self.next_proc_address;
        self.next_proc_address = self.next_proc_address.saturating_add(8);
        let module_name = self
            .native_modules
            .get(index)
            .map_or(key.clone(), |m| m.name.clone());
        if let Some(entry) = self.native_modules.get_mut(index) {
            entry.exports.push(NativeExport {
                name: name.to_owned(),
                address,
                thunk,
            });
        }
        self.procedures.push(ProcEntry {
            address,
            module: module_name,
            name: name.to_owned(),
            api: None,
            thunk: Some(thunk),
        });
        Ok(address)
    }

    /// Module base by (case-insensitive) name.
    #[must_use]
    /// PE data-directory `(RVA, size)` for a loaded image base, read from
    /// the guest image headers (shared by dbghelp and resource lookup).
    pub fn pe_data_directory(&self, base: u64, index: u32) -> Option<(u32, u32)> {
        let mem = &self.memory;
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
        let magic = mem.read_u16(opt).ok()?;
        let (dirs_at, count_at) = match magic {
            0x10B => (opt.checked_add(96)?, opt.checked_add(92)?),
            0x20B => (opt.checked_add(112)?, opt.checked_add(108)?),
            _ => return None,
        };
        let count = mem.read_u32(count_at).ok()?;
        if index >= count {
            return None;
        }
        let entry = dirs_at.checked_add(u64::from(index) * 8)?;
        let rva = mem.read_u32(entry).ok()?;
        let size = mem.read_u32(entry.checked_add(4)?).ok()?;
        if rva == 0 {
            return None;
        }
        Some((rva, size))
    }

    pub fn module_base(&self, name: &str) -> Option<u64> {
        let key = normalize_module(name);
        self.native_modules
            .iter()
            .find(|m| normalize_module(&m.name) == key)
            .map(|m| m.base)
    }

    /// Guest address previously returned by `GetProcAddress`.
    #[must_use]
    pub fn proc_address(&self, module: &str, name: &str) -> Option<u64> {
        self.procedures
            .iter()
            .find(|p| {
                normalize_module(&p.module) == normalize_module(module)
                    && normalize_export(&p.name) == normalize_export(name)
            })
            .map(|p| p.address)
    }

    /// Module and export names behind a thunk address.
    #[must_use]
    pub fn resolve_address(&self, address: u64) -> Option<(&str, &str)> {
        self.procedures
            .iter()
            .find(|p| p.address == address)
            .map(|p| (p.module.as_str(), p.name.as_str()))
    }

    /// Call a thunk address returned by `GetProcAddress`.
    pub fn call_address(&mut self, address: u64, args: &[u64]) -> Option<u64> {
        let entry = self
            .procedures
            .iter()
            .find(|p| p.address == address)
            .cloned()?;
        if let Some(api) = entry.api {
            return Some(self.call(api, args));
        }
        entry.thunk.map(|thunk| thunk(self, args))
    }

    /// Resolve and call a named export, including registered native DLLs.
    pub fn dispatch(&mut self, module: &str, name: &str, args: &[u64]) -> Option<u64> {
        if let Some(api) = resolve(module, name) {
            return Some(self.call(api, args));
        }
        if let Some(result) = self.dispatch_kernel32_extra(module, name, args) {
            return Some(result);
        }
        if let Some(result) = self.dispatch_crt(module, name, args) {
            return Some(result);
        }
        let key = normalize_module(module);
        let export = normalize_export(name);
        let thunk = self
            .native_modules
            .iter()
            .find(|m| normalize_module(&m.name) == key)
            .and_then(|m| {
                m.exports
                    .iter()
                    .find(|e| normalize_export(&e.name) == export)
                    .map(|e| e.thunk)
            });
        match thunk {
            Some(thunk) => Some(thunk(self, args)),
            None => {
                // OpenGL/GLEW misses get a structured Phase 10 diagnostic
                // (symbol, nearest supported alternative) on the GL state.
                if matches!(
                    crate::glcompat::classify_module(module),
                    crate::glcompat::GlModuleClass::Opengl32
                        | crate::glcompat::GlModuleClass::Glew32
                ) {
                    let diagnostic = crate::glcompat::StructuredDiagnostic::new(name)
                        .with_module(module)
                        .with_category(
                            crate::glcompat::DiagCategory::UnsupportedSymbol,
                            crate::glcompat::GL_INVALID_OPERATION,
                        )
                        .with_message("no guest thunk is registered for this OpenGL symbol")
                        .with_alternative(
                            crate::glcompat::nearest_supported_symbol(name).unwrap_or("glGetError"),
                        );
                    self.last_error = diagnostic.win32_last_error();
                    self.gl.record_diagnostic(diagnostic);
                    return None;
                }
                // Precise diagnostic instead of a bare None (WP2.5):
                // known-but-unsupported export → its `GetLastError` value;
                // known module, unknown export → `ERROR_PROC_NOT_FOUND`;
                // unknown module → `ERROR_MOD_NOT_FOUND`.
                self.last_error = match lookup_capability(module, name) {
                    CapabilityLookup::Unsupported(cap) => cap.status.last_error(),
                    CapabilityLookup::Implemented(_) => ERROR_PROC_NOT_FOUND,
                    CapabilityLookup::Unknown => {
                        if self.module_base(module).is_some() {
                            ERROR_PROC_NOT_FOUND
                        } else {
                            ERROR_MOD_NOT_FOUND
                        }
                    }
                };
                None
            }
        }
    }

    /// Execute one built-in API with raw guest arguments.
    #[allow(clippy::too_many_lines)]
    pub fn call(&mut self, f: ApiFn, args: &[u64]) -> u64 {
        match f {
            ApiFn::GetLastError => u64::from(self.last_error),
            ApiFn::SetLastError => {
                self.last_error = arg(args, 0) as u32;
                0
            }
            ApiFn::VirtualAlloc => self.virtual_alloc(args),
            ApiFn::VirtualFree => self.virtual_free(args),
            ApiFn::VirtualProtect => self.virtual_protect(args),
            ApiFn::HeapCreate => self.heap_create(args),
            ApiFn::HeapAlloc => self.heap_alloc(args),
            ApiFn::HeapFree => self.heap_free(args),
            ApiFn::HeapReAlloc => self.heap_realloc(args),
            ApiFn::HeapSize => self.heap_size(args),
            ApiFn::HeapDestroy => self.heap_destroy(arg(args, 0)),
            ApiFn::GetProcessHeap => self.heap.default_handle(),
            ApiFn::GetModuleHandleA => self.get_module_handle(args),
            ApiFn::GetProcAddress => self.get_proc_address(args),
            ApiFn::GetEnvironmentVariableA => self.get_environment_variable(args),
            ApiFn::SetEnvironmentVariableA => self.set_environment_variable(args),
            ApiFn::GetCommandLineA => self.command_line_address,
            ApiFn::OutputDebugStringA => self.output_debug_string(args),
            ApiFn::GetTickCount64 => {
                u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
            }
            ApiFn::Sleep => self.sleep(args),
            ApiFn::CreateEventA => self.create_event(args),
            ApiFn::SetEvent => self.set_event(args),
            ApiFn::ResetEvent => u64::from(self.sync.reset_event(&mut self.handles, arg(args, 0))),
            ApiFn::WaitForSingleObject => self.wait_for_single_object(args),
            ApiFn::WaitForMultipleObjects => self.wait_for_multiple_objects(args),
            ApiFn::CreateMutexA => self.create_mutex(args),
            ApiFn::ReleaseMutex => self.release_mutex(args),
            ApiFn::CreateSemaphoreA => self.create_semaphore(args),
            ApiFn::ReleaseSemaphore => self.release_semaphore(args),
            ApiFn::InitializeCriticalSection => {
                self.init_critical_section(arg(args, 0), 0);
                0
            }
            ApiFn::InitializeCriticalSectionAndSpinCount => {
                self.init_critical_section(arg(args, 0), arg(args, 1) as u32);
                1
            }
            ApiFn::EnterCriticalSection => {
                let _ = self.enter_critical_section(arg(args, 0), false);
                0
            }
            ApiFn::LeaveCriticalSection => {
                self.leave_critical_section(arg(args, 0));
                0
            }
            ApiFn::DeleteCriticalSection => {
                let addr = arg(args, 0);
                self.critical_sections.remove(&addr);
                if addr != 0 {
                    let size = if self.arch == GuestArch::X64 { 40 } else { 24 };
                    let _ = self.memory.write(addr, &vec![0u8; size]);
                }
                0
            }
            ApiFn::TryEnterCriticalSection => {
                u64::from(self.enter_critical_section(arg(args, 0), true))
            }
            ApiFn::AcquireSRWLockExclusive => self.srw_lock(args, false, false),
            ApiFn::ReleaseSRWLockExclusive => self.srw_unlock(args, false),
            ApiFn::AcquireSRWLockShared => self.srw_lock(args, true, false),
            ApiFn::ReleaseSRWLockShared => self.srw_unlock(args, true),
            ApiFn::TryAcquireSRWLockExclusive => self.srw_lock(args, false, true),
            ApiFn::TryAcquireSRWLockShared => self.srw_lock(args, true, true),
            ApiFn::InitializeSRWLock => self.srw_init(args),
            ApiFn::InitializeConditionVariable => self.condvar_init(args),
            ApiFn::SleepConditionVariableCs => self.sleep_condition_variable_cs(args),
            ApiFn::SleepConditionVariableSrw => self.sleep_condition_variable_srw(args),
            ApiFn::WakeConditionVariable => self.condvar_wake(args),
            ApiFn::WakeAllConditionVariable => self.condvar_wake(args),
            ApiFn::EncodePointer => self.encode_pointer(args),
            ApiFn::DecodePointer => self.decode_pointer(args),
            ApiFn::WsaStartup => self.wsa_startup(args),
            ApiFn::WsaCleanup => 0,
            ApiFn::WsaGetLastError => u64::from(self.last_error),
            ApiFn::WsaSetLastError => {
                self.last_error = arg(args, 0) as u32;
                0
            }
            ApiFn::WsaFdIsSet => self.wsa_fd_is_set(args),
            ApiFn::Htons | ApiFn::Ntohs => u64::from((arg(args, 0) as u16).swap_bytes()),
            ApiFn::Htonl | ApiFn::Ntohl => u64::from((arg(args, 0) as u32).swap_bytes()),
            ApiFn::Socket => self.wsa_socket(args),
            ApiFn::CloseSocket => self.wsa_close_socket(args),
            ApiFn::IoctlSocket => self.wsa_ioctl_socket(args),
            ApiFn::Select => self.wsa_select(args),
            ApiFn::WsaCreateEvent => self.create_event(&[0, 1, 0, 0]),
            ApiFn::WsaCloseEvent => self.close_handle(args),
            ApiFn::WsaSetEvent => self.set_event(args),
            ApiFn::WsaResetEvent => {
                u64::from(self.sync.reset_event(&mut self.handles, arg(args, 0)))
            }
            ApiFn::WsaEventSelect => self.wsa_event_select(args),
            ApiFn::Connect => self.wsa_connect(args),
            ApiFn::Send => self.wsa_send(args),
            ApiFn::Recv => self.wsa_recv(args),
            ApiFn::WsaSend => self.wsa_send_buffers(args, true),
            ApiFn::WsaRecv => self.wsa_send_buffers(args, false),
            ApiFn::WsaSocketA | ApiFn::WsaSocketW => self.wsa_socket(args),
            ApiFn::WsaDuplicateSocketW => self.wsa_duplicate_socket(args),
            ApiFn::WsaSendTo => self.wsa_send_to_buffers(args),
            ApiFn::WsaRecvFrom => self.wsa_recv_from_buffers(args),
            ApiFn::WsaAddressToStringA => self.wsa_address_to_string(args, false),
            ApiFn::WsaAddressToStringW => self.wsa_address_to_string(args, true),
            ApiFn::WsaStringToAddressA => self.wsa_string_to_address(args, false),
            ApiFn::WsaStringToAddressW => self.wsa_string_to_address(args, true),
            ApiFn::GetNameInfoW => self.get_name_info_w(args),
            // Async DNS completions are synchronous in the model; there is
            // never anything to cancel.
            ApiFn::GetAddrInfoExCancel => 0,
            ApiFn::InetNtop => self.inet_ntop(args),
            ApiFn::InetPton => self.inet_pton(args),
            ApiFn::WsaGetOverlappedResult => self.wsa_get_overlapped_result(args),
            ApiFn::WsaEnumProtocolsW => self.wsa_enum_protocols_w(args),
            ApiFn::WsaAsyncGetHostByName => self.wsa_async_get_host_by_name(args),
            ApiFn::WsaCancelAsyncRequest => 0,
            ApiFn::WsaSendDisconnect => self.wsa_send_disconnect(args),
            ApiFn::WsaHtonl => u64::from((arg(args, 0) as u32).swap_bytes()),
            ApiFn::FreeAddrInfoExW => 0,
            ApiFn::SendTo => self.wsa_send_to(args),
            ApiFn::RecvFrom => self.wsa_recv_from(args),
            ApiFn::Shutdown => self.wsa_shutdown(args),
            ApiFn::SetSockOpt => self.wsa_set_sock_opt(args),
            ApiFn::Bind => self.wsa_bind(args),
            ApiFn::Listen => self.wsa_listen(args),
            ApiFn::GetSockOpt => self.wsa_get_sock_opt(args),
            ApiFn::GetPeerName => self.wsa_get_name(args, true),
            ApiFn::GetSockName => self.wsa_get_name(args, false),
            ApiFn::Accept => self.wsa_accept(args),
            ApiFn::CoInitialize | ApiFn::CoInitializeEx | ApiFn::CoUninitialize => 0,
            ApiFn::CoCreateGuid => self.co_create_guid(args),
            ApiFn::CoTaskMemAlloc => self.crt_alloc_default(arg(args, 0)),
            ApiFn::CoTaskMemFree => {
                let ptr = arg(args, 0);
                if ptr != 0 {
                    let _ = self.heap.free(self.heap.default_handle(), ptr);
                }
                0
            }
            ApiFn::CoTaskMemRealloc => {
                let ptr = arg(args, 0);
                if ptr == 0 {
                    self.crt_alloc_default(arg(args, 1))
                } else {
                    match self.realloc_preserving_contents(
                        self.heap.default_handle(),
                        ptr,
                        arg(args, 1),
                    ) {
                        Ok(new_ptr) => new_ptr,
                        Err(error) => self.map_error(error),
                    }
                }
            }
            ApiFn::StringFromGuid2 => self.string_from_guid2(args),
            ApiFn::SysAllocString => self.sys_alloc_string(args),
            ApiFn::SysAllocStringLen => self.sys_alloc_string_len(args),
            ApiFn::SysFreeString => {
                let bstr = arg(args, 0);
                if bstr != 0 {
                    let _ = self.heap.free(self.heap.default_handle(), bstr - 4);
                }
                0
            }
            ApiFn::SysStringLen => {
                let bstr = arg(args, 0);
                if bstr == 0 {
                    0
                } else {
                    u64::from(self.memory.read_u32(bstr - 4).unwrap_or(0)) / 2
                }
            }
            ApiFn::IidFromString => self.iid_from_string(args),
            ApiFn::InitializeSListHead => {
                let head = arg(args, 0);
                if head != 0 {
                    self.slist_write(head, 0);
                }
                0
            }
            // Alertable waits: the alertable flag is ignored (no APC delivery).
            ApiFn::WaitForSingleObjectEx => self.wait_for_single_object(args),
            ApiFn::VariantChangeType => self.variant_change_type(args),
            ApiFn::GetErrorInfo => self.get_error_info(args),
            ApiFn::SetErrorInfo => self.set_error_info(args),
            ApiFn::GetAddrInfo => self.get_addr_info(args),
            ApiFn::FreeAddrInfo => self.free_addr_info(args),
            ApiFn::WsaWaitForMultipleEvents => self.wsa_wait_for_multiple_events(args),
            ApiFn::WsaEnumNetworkEvents => self.wsa_enum_network_events(args),
            ApiFn::WsaIoctl => self.wsa_ioctl(args),
            ApiFn::GetNameInfo => self.get_name_info(args),
            ApiFn::GetHostName => self.get_host_name(args),
            ApiFn::GetHostByName => self.get_host_by_name(args),
            ApiFn::GetHostByAddr => self.get_host_by_addr(args),
            ApiFn::InetAddr => self.inet_addr(args),
            ApiFn::InetNtoa => self.inet_ntoa(args),
            ApiFn::GetAddrInfoExW => self.get_addr_info_ex_w(args),
            ApiFn::FreeAddrInfoEx => self.free_addr_info(args),
            ApiFn::GetProtoByName => self.get_proto_by_name(args),
            ApiFn::GetServByName => self.get_serv_by_name(args),
            ApiFn::GetServByPort => self.get_serv_by_port(args),
            // IME: an inert context handle that follows window focus.
            ApiFn::ImmGetContext => self.user32.ime_context(arg(args, 0)),
            ApiFn::ImmReleaseContext => {
                u64::from(self.user32.ime_release(arg(args, 0), arg(args, 1)))
            }
            ApiFn::ImmAssociateContext => self.user32.ime_associate(arg(args, 0), arg(args, 1)),
            ApiFn::ImmAssociateContextEx => 1,
            ApiFn::ImmGetCompositionStringW => self.imm_get_composition_string(args),
            ApiFn::ImmSetCompositionStringW => self.imm_set_composition_string(args),
            ApiFn::ImmNotifyIme => self.imm_notify_ime(args),
            ApiFn::ImmSetCandidateWindow => 1,
            ApiFn::ImmGetCandidateListW => 0,
            ApiFn::ImmSetCompositionWindow => 1,
            ApiFn::ImmGetConversionStatus => self.imm_get_conversion_status(args),
            ApiFn::ImmGetImeFileNameA => self.imm_get_ime_file_name(args),
            ApiFn::ImmSetOpenStatus => 1,
            // Shell: every known folder maps to the sandbox root, and
            // launching an external program reports success without doing it.
            ApiFn::ShGetFolderPathW => self.sh_get_folder_path(args),
            ApiFn::ShGetKnownFolderPath => self.sh_get_known_folder_path(args),
            ApiFn::ShellExecuteA | ApiFn::ShellExecuteW => 42,
            // HID: one synthetic device with an empty report descriptor.
            ApiFn::HiddGetAttributes => self.hid_get_attributes(args),
            ApiFn::HiddGetHidGuid => self.hid_get_guid(args),
            ApiFn::HiddGetManufacturerString => self.hid_get_string(args, "NexArch"),
            ApiFn::HiddGetProductString => self.hid_get_string(args, "Virtual HID"),
            ApiFn::HiddGetSerialNumberString => self.hid_get_string(args, "0000"),
            ApiFn::HiddGetPreparsedData => self.hid_get_preparsed_data(args),
            ApiFn::HiddFreePreparsedData => self.hid_free_preparsed_data(args),
            ApiFn::HidpGetCaps => self.hid_get_caps(args),
            ApiFn::HidpGetButtonCaps | ApiFn::HidpGetValueCaps | ApiFn::HidpGetData => {
                self.hid_zero_count(args)
            }
            ApiFn::HidpMaxDataListLength => 0,
            ApiFn::HidpSetUsageValue | ApiFn::HidpSetUsages => 0x0011_0000,
            ApiFn::CryptAcquireContextA | ApiFn::CryptAcquireContextW => {
                self.crypt_acquire_context(args)
            }
            ApiFn::CryptReleaseContext => {
                self.crypto_providers.remove(&arg(args, 0));
                1
            }
            ApiFn::CryptGenRandom => self.crypt_gen_random(args),
            ApiFn::CryptCreateHash => self.crypt_create_hash(args),
            ApiFn::CryptHashData => self.crypt_hash_data(args),
            ApiFn::CryptGetHashParam => self.crypt_get_hash_param(args),
            ApiFn::CryptDestroyHash => {
                self.crypto_hashes.remove(&arg(args, 0));
                1
            }
            ApiFn::SafeArrayCreate => self.safe_array_create(args),
            ApiFn::SafeArrayDestroy => self.safe_array_destroy(args),
            ApiFn::SafeArrayGetDim => self.safe_array_get_dim(args),
            ApiFn::SafeArrayGetLBound => self.safe_array_bound(args, false),
            ApiFn::SafeArrayGetUBound => self.safe_array_bound(args, true),
            ApiFn::SafeArrayPtrOfIndex => self.safe_array_ptr_of_index(args, false),
            ApiFn::SafeArrayPutElement => self.safe_array_ptr_of_index(args, true),
            ApiFn::GetFileVersionInfoSizeA | ApiFn::GetFileVersionInfoSizeW => {
                self.get_file_version_info_size(args)
            }
            ApiFn::GetFileVersionInfoA | ApiFn::GetFileVersionInfoW => {
                self.get_file_version_info(args)
            }
            ApiFn::GetFileVersionInfoSizeExW => self.get_file_version_info_size_ex(args),
            ApiFn::GetFileVersionInfoExW => self.get_file_version_info_ex(args),
            ApiFn::VerQueryValueA => self.ver_query_value(args, false),
            ApiFn::VerQueryValueW => self.ver_query_value(args, true),
            ApiFn::CoCreateInstance => {
                // Consult the registered COM class table.
                let clsid = arg(args, 0);
                let out = arg(args, 4);
                let mut com = std::mem::take(&mut self.com);
                let result = com.create_instance(self, clsid, out);
                self.com = com;
                result
            }
            ApiFn::VariantInit => {
                let variant = arg(args, 0);
                if variant != 0 {
                    let size = if self.arch == GuestArch::X64 { 24 } else { 16 };
                    let _ = self.memory.write(variant, &vec![0u8; size]);
                }
                0
            }
            ApiFn::VariantClear => self.variant_clear_value(args),
            ApiFn::CreateThread => self.create_thread(args),
            ApiFn::SuspendThread => self.suspend_thread(args),
            ApiFn::ResumeThread => self.resume_thread(args),
            ApiFn::TerminateThread => self.terminate_thread(args),
            ApiFn::ExitThread => self.exit_thread(args),
            ApiFn::GetExitCodeThread => self.get_exit_code_thread(args),
            ApiFn::TlsAlloc => u64::from(self.tls.alloc()),
            ApiFn::TlsFree => u64::from(self.tls_free(args)),
            ApiFn::TlsSetValue => u64::from(self.tls_set_value(args)),
            ApiFn::TlsGetValue => self.tls_get_value(args),
            ApiFn::GetCurrentThreadId => u64::from(self.threads.current_id()),
            ApiFn::GetSystemInfo => self.get_system_info(args),
            ApiFn::ExitProcess => self.exit_process(args),
            ApiFn::CloseHandle => self.close_handle(args),
            ApiFn::MultiByteToWideChar => self.multi_byte_to_wide_char(args),
            // ----- WP2.4/WP2.5 families ----------------------------------
            ApiFn::GetCurrentProcess => {
                let h = self.current_process_handle();
                self.last_error = 0;
                h
            }
            ApiFn::GetCurrentProcessId => {
                self.last_error = 0;
                u64::from(self.process_id)
            }
            ApiFn::GetProcessId => self.get_process_id(args),
            ApiFn::OpenProcess => self.open_process(args),
            ApiFn::TerminateProcess => self.terminate_process(args),
            ApiFn::CreateProcessA => self.create_process(args, false),
            ApiFn::CreateProcessW => self.create_process(args, true),
            ApiFn::CreateProcessAsUserW => {
                self.create_process(args.get(1..).unwrap_or(&[]), true)
            }
            ApiFn::GetExitCodeProcess => self.get_exit_code_process(args),
            ApiFn::GetCommandLineW => {
                self.last_error = 0;
                self.command_line_w_address
            }
            ApiFn::GetEnvironmentVariableW => self.get_environment_variable_w(args),
            ApiFn::SetEnvironmentVariableW => self.set_environment_variable_w(args),
            ApiFn::GetCurrentDirectoryA => self.get_current_directory(args, false),
            ApiFn::GetCurrentDirectoryW => self.get_current_directory(args, true),
            ApiFn::SetCurrentDirectoryA => self.set_current_directory(args, false),
            ApiFn::SetCurrentDirectoryW => self.set_current_directory(args, true),
            ApiFn::LoadLibraryA => self.load_library(args, false),
            ApiFn::LoadLibraryW => self.load_library(args, true),
            ApiFn::FreeLibrary => self.free_library(args),
            ApiFn::GetModuleHandleW => self.get_module_handle_w(args),
            ApiFn::GetModuleFileNameA => self.get_module_file_name(args, false),
            ApiFn::GetModuleFileNameW => self.get_module_file_name(args, true),
            ApiFn::VirtualQuery => self.virtual_query(args),
            ApiFn::GlobalMemoryStatusEx => self.global_memory_status_ex(args),
            ApiFn::GetCurrentThread => {
                let tid = self.threads.current_id();
                let h = self.current_thread_handle(tid);
                self.last_error = 0;
                h
            }
            ApiFn::GetThreadId => self.get_thread_id(args),
            ApiFn::SetThreadPriority => self.set_thread_priority(args),
            ApiFn::GetThreadPriority => self.get_thread_priority(args),
            ApiFn::SwitchToThread => self.switch_to_thread(),
            ApiFn::SetThreadDescription => self.set_thread_description(args),
            ApiFn::GetThreadDescription => self.get_thread_description(args),
            ApiFn::QueueUserWorkItem => self.queue_user_work_item(args),
            ApiFn::CreateEventW => self.create_event_w(args),
            ApiFn::PulseEvent => self.pulse_event(args),
            ApiFn::OpenEventA => self.open_named(args, 2, false, "event"),
            ApiFn::OpenEventW => self.open_named(args, 2, true, "event"),
            ApiFn::CreateMutexW => self.create_mutex_w(args),
            ApiFn::OpenMutexA => self.open_named(args, 2, false, "mutex"),
            ApiFn::OpenMutexW => self.open_named(args, 2, true, "mutex"),
            ApiFn::CreateSemaphoreW => self.create_semaphore_w(args),
            ApiFn::OpenSemaphoreA => self.open_named(args, 2, false, "semaphore"),
            ApiFn::OpenSemaphoreW => self.open_named(args, 2, true, "semaphore"),
            ApiFn::DuplicateHandle => self.duplicate_handle(args),
            ApiFn::GetTickCount | ApiFn::TimeGetTime => u64::from(self.tick_count_ms() as u32),
            ApiFn::QueryPerformanceCounter => self.query_performance_counter(args),
            ApiFn::QueryPerformanceFrequency => self.query_performance_frequency(args),
            ApiFn::GetSystemTimeAsFileTime => self.get_system_time_as_file_time(args),
            ApiFn::GetSystemTime | ApiFn::GetLocalTime => self.get_system_time(args),
            ApiFn::WideCharToMultiByte => self.wide_char_to_multi_byte(args),
            // ----- WP2.3: sandboxed files + registry ------------------------
            ApiFn::CreateFileA => self.create_file(args, false),
            ApiFn::CreateFileW => self.create_file(args, true),
            ApiFn::ReadFile => self.read_file(args),
            ApiFn::WriteFile => self.write_file(args),
            ApiFn::SetFilePointer => self.set_file_pointer(args),
            ApiFn::SetFilePointerEx => self.set_file_pointer_ex(args),
            ApiFn::GetFileSize => self.get_file_size(args),
            ApiFn::GetFileSizeEx => self.get_file_size_ex(args),
            ApiFn::GetFileAttributesA => self.get_file_attributes(args, false),
            ApiFn::GetFileAttributesW => self.get_file_attributes(args, true),
            ApiFn::SetFileAttributesA => self.set_file_attributes(args, false),
            ApiFn::SetFileAttributesW => self.set_file_attributes(args, true),
            ApiFn::DeleteFileA => self.delete_file_api(args, false),
            ApiFn::DeleteFileW => self.delete_file_api(args, true),
            ApiFn::CreateDirectoryA => self.create_directory_api(args, false),
            ApiFn::CreateDirectoryW => self.create_directory_api(args, true),
            ApiFn::RemoveDirectoryA => self.remove_directory_api(args, false),
            ApiFn::RemoveDirectoryW => self.remove_directory_api(args, true),
            ApiFn::GetFileType => self.get_file_type(args),
            ApiFn::FlushFileBuffers => self.flush_file_buffers(args),
            ApiFn::SetEndOfFile => self.set_end_of_file_api(args),
            ApiFn::GetFullPathNameA => self.get_full_path_name(args, false),
            ApiFn::GetFullPathNameW => self.get_full_path_name(args, true),
            ApiFn::RegOpenKeyExA => self.reg_open_key(args, false, false),
            ApiFn::RegOpenKeyExW => self.reg_open_key(args, true, false),
            ApiFn::RegCreateKeyExA => self.reg_open_key(args, false, true),
            ApiFn::RegCreateKeyExW => self.reg_open_key(args, true, true),
            ApiFn::RegCloseKey => self.reg_close_key(args),
            ApiFn::RegSetValueExA => self.reg_set_value_ex(args, false),
            ApiFn::RegSetValueExW => self.reg_set_value_ex(args, true),
            ApiFn::RegSetValueA => self.reg_set_value(args, false),
            ApiFn::RegSetValueW => self.reg_set_value(args, true),
            ApiFn::RegQueryValueExA => self.reg_query_value_ex(args, false),
            ApiFn::RegQueryValueExW => self.reg_query_value_ex(args, true),
            ApiFn::RegCreateKeyA => self.reg_create_key_legacy(args, false),
            ApiFn::RegCreateKeyW => self.reg_create_key_legacy(args, true),
            ApiFn::RegQueryValueA => self.reg_query_value_ex(args, false),
            ApiFn::RegQueryValueW => self.reg_query_value_ex(args, true),
            ApiFn::RegFlushKey => self.reg_flush_key(args),
            ApiFn::RegQueryInfoKeyA => self.reg_query_info_key(args, false),
            ApiFn::RegQueryInfoKeyW => self.reg_query_info_key(args, true),
            ApiFn::RegConnectRegistryA => self.reg_connect_registry(args, false),
            ApiFn::RegConnectRegistryW => self.reg_connect_registry(args, true),
            ApiFn::RegLoadKeyA => self.reg_load_key(args, false),
            ApiFn::RegLoadKeyW => self.reg_load_key(args, true),
            ApiFn::RegSaveKeyA => self.reg_save_key(args, false),
            ApiFn::RegSaveKeyW => self.reg_save_key(args, true),
            ApiFn::GetUserNameA => self.get_user_name(args, false),
            ApiFn::GetUserNameW => self.get_user_name(args, true),
            ApiFn::RegGetValueA => self.reg_get_value(args, false),
            ApiFn::RegGetValueW => self.reg_get_value(args, true),
            ApiFn::RegDeleteValueA => self.reg_delete_value(args, false),
            ApiFn::RegDeleteValueW => self.reg_delete_value(args, true),
            ApiFn::RegDeleteKeyA => self.reg_delete_key(args, false, false),
            ApiFn::RegDeleteKeyW => self.reg_delete_key(args, true, false),
            ApiFn::RegDeleteKeyExA => self.reg_delete_key(args, false, true),
            ApiFn::RegDeleteKeyExW => self.reg_delete_key(args, true, true),
            ApiFn::RegEnumValueA => self.reg_enum_value(args, false),
            ApiFn::RegEnumValueW => self.reg_enum_value(args, true),
            ApiFn::RegEnumKeyExA => self.reg_enum_key_ex(args, false),
            ApiFn::RegEnumKeyExW => self.reg_enum_key_ex(args, true),
            ApiFn::SetDllDirectoryA => self.set_dll_directory(args, false),
            ApiFn::SetDllDirectoryW => self.set_dll_directory(args, true),
            ApiFn::GetDllDirectoryA => self.get_dll_directory(args, false),
            ApiFn::GetDllDirectoryW => self.get_dll_directory(args, true),
            ApiFn::AddDllDirectory => self.add_dll_directory(args),
            ApiFn::RemoveDllDirectory => self.remove_dll_directory(args),
            ApiFn::SetDefaultDllDirectories => self.set_default_dll_directories(args),
        }
    }

    // ----- API implementations -------------------------------------------

    fn virtual_alloc(&mut self, args: &[u64]) -> u64 {
        let address = arg(args, 0);
        let size = arg(args, 1);
        let flags = arg(args, 2) as u32;
        let (protect, guard) =
            decode_protect(arg(args, 3) as u32).unwrap_or((Protect::None, false));
        let result: Result<u64> = (|| {
            if size == 0 {
                return Err(NexError::InvalidConfig("VirtualAlloc size must be nonzero"));
            }
            if address == 0 {
                if flags & MEM_RESERVE != 0 {
                    let base = self.memory.reserve(0, size)?;
                    if flags & MEM_COMMIT != 0 {
                        self.memory.commit(base, size, protect)?;
                    }
                    Ok(base)
                } else {
                    self.memory.allocate(size, protect)
                }
            } else if flags & MEM_RESERVE != 0 {
                let base = self.memory.reserve(address, size)?;
                if flags & MEM_COMMIT != 0 {
                    self.memory.commit(base, size, protect)?;
                }
                Ok(base)
            } else {
                self.memory.commit(address, size, protect)?;
                Ok(address)
            }
        })();
        match result {
            Ok(base) => {
                // `PAGE_GUARD` is a modifier on the base protection.
                if guard && self.memory.is_committed(base) {
                    if let Err(e) = self.memory.set_guard(base, size, true) {
                        return self.map_error(e);
                    }
                }
                self.last_error = 0;
                base
            }
            Err(e) => self.map_error(e),
        }
    }

    fn virtual_free(&mut self, args: &[u64]) -> u64 {
        let address = arg(args, 0);
        let size = arg(args, 1);
        let flags = arg(args, 2) as u32;
        let result = if flags & MEM_RELEASE != 0 {
            self.memory.free(address)
        } else if flags & MEM_DECOMMIT != 0 {
            self.memory.decommit(address, size)
        } else {
            Err(NexError::InvalidConfig("VirtualFree flags"))
        };
        match result {
            Ok(()) => {
                self.last_error = 0;
                1
            }
            Err(e) => self.map_error(e),
        }
    }

    fn virtual_protect(&mut self, args: &[u64]) -> u64 {
        let address = arg(args, 0);
        let size = arg(args, 1);
        let decoded = decode_protect(arg(args, 2) as u32);
        let old_ptr = arg(args, 3);
        let old = self.memory.region_info(address).map_or(0, |r| {
            let mut value = u64::from(r.protect.as_win32());
            if r.guard && !r.stack_guard {
                value |= u64::from(PAGE_GUARD);
            }
            value
        });
        let result = decoded
            .ok_or(NexError::InvalidConfig("invalid page protection"))
            .and_then(|(p, guard)| self.memory.protect_with_guard(address, size, p, guard));
        match result {
            Ok(()) => {
                if old_ptr != 0 {
                    let _ = self.memory.write_u32(old_ptr, old as u32);
                }
                self.last_error = 0;
                1
            }
            Err(e) => self.map_error(e),
        }
    }

    fn heap_create(&mut self, args: &[u64]) -> u64 {
        let flags = arg(args, 0) as u32;
        let initial = arg(args, 1);
        let maximum = arg(args, 2);
        match self.heap.create(flags, initial, maximum) {
            Ok(handle) => {
                if let Some(info) = self.heap.info(handle) {
                    let base = info.base;
                    let capacity = info.capacity;
                    if let Ok(reserved) = self.memory.reserve(base, capacity) {
                        let _ = self.memory.commit(reserved, capacity, Protect::ReadWrite);
                    }
                }
                self.last_error = 0;
                handle
            }
            Err(e) => self.map_error(e),
        }
    }

    fn heap_destroy(&mut self, handle: u64) -> u64 {
        // Free the guest arena reservation too (HIGH-3): the old code
        // dropped only the manager entry, leaking the committed
        // reservation per create/destroy cycle and leaving destroyed
        // heap memory readable/writable in guest space.
        let base = self.heap.info(handle).map(|info| info.base);
        let destroyed = self.heap.destroy(handle);
        if destroyed {
            if let Some(base) = base {
                let _ = self.memory.free(base);
            }
            self.last_error = 0;
        }
        u64::from(destroyed)
    }

    fn heap_alloc(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let size = arg(args, 2);
        match self.heap.alloc(handle, size) {
            Ok(address) => {
                let length = self.heap.block_size(handle, address).unwrap_or(size);
                self.zero_fill(address, length);
                self.last_error = 0;
                address
            }
            Err(e) => self.map_error(e),
        }
    }

    fn heap_free(&mut self, args: &[u64]) -> u64 {
        // HeapFree(hHeap, dwFlags, lpMem): the pointer is the third argument.
        let ok = self.heap.free(arg(args, 0), arg(args, 2));
        self.last_error = if ok { 0 } else { ERROR_INVALID_PARAMETER };
        u64::from(ok)
    }

    /// Reallocate a heap block, preserving the old contents in *guest*
    /// memory. `HeapManager::realloc` only copies its host-side shadow
    /// blocks, so a block that moves would otherwise leave stale/zero
    /// bytes at the new guest address (this lost `PyList` items when
    /// libpython's `PyList_Append` grew a list via CRT `realloc`).
    fn realloc_preserving_contents(&mut self, handle: u64, ptr: u64, size: u64) -> Result<u64> {
        let old_size = self.heap.block_size(handle, ptr).unwrap_or(0);
        let new_ptr = self.heap.realloc(handle, ptr, size)?;
        if new_ptr != ptr && old_size > 0 {
            // Commit the new block up front (as `malloc` does), then
            // copy the preserved prefix over it in bounded chunks so
            // arbitrarily large blocks are not truncated or buffered
            // whole on the host.
            self.zero_fill(new_ptr, size.max(1));
            let copy_len = old_size.min(size);
            let mut offset = 0u64;
            while offset < copy_len {
                let count = (copy_len - offset).min(8192);
                let Ok(bytes) = self.read_bytes(ptr + offset, count) else {
                    break;
                };
                if self.memory.write(new_ptr + offset, &bytes).is_err() {
                    break;
                }
                offset += count;
            }
        }
        Ok(new_ptr)
    }

    fn heap_realloc(&mut self, args: &[u64]) -> u64 {
        // HeapReAlloc(hHeap, dwFlags, lpMem, dwBytes).
        let handle = arg(args, 0);
        let ptr = arg(args, 2);
        let size = arg(args, 3);
        match self.realloc_preserving_contents(handle, ptr, size) {
            Ok(address) => {
                self.last_error = 0;
                address
            }
            Err(e) => self.map_error(e),
        }
    }

    fn heap_size(&mut self, args: &[u64]) -> u64 {
        // HeapSize(hHeap, dwFlags, lpMem): the pointer is the third argument.
        match self.heap.block_size(arg(args, 0), arg(args, 2)) {
            Some(size) => size,
            None => self.map_error(NexError::InvalidAddress(arg(args, 2))),
        }
    }

    fn get_module_handle(&mut self, args: &[u64]) -> u64 {
        let name_ptr = arg(args, 0);
        if name_ptr == 0 {
            return self.main_module_base; // main executable
        }
        let name = match self.read_cstring(name_ptr, MAX_STRING) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        if self.is_main_module_name(&name) {
            self.last_error = 0;
            return self.main_module_base;
        }
        if let Some(base) = self.module_base(&name) {
            self.last_error = 0;
            return base;
        }
        self.last_error = ERROR_MOD_NOT_FOUND;
        0
    }

    fn get_proc_address(&mut self, args: &[u64]) -> u64 {
        let module = arg(args, 0);
        let name_ptr = arg(args, 1);
        // Ordinal import: `MAKEINTRESOURCEA(ordinal)` — a small integer
        // where a name pointer would be (high word zero).  Ordinals index
        // the module's export table (1-based) in registration order for
        // native modules; built-in ordinal tables are not modelled.
        if let Some(ordinal) = crate::library::ordinal_from_name_ptr(name_ptr) {
            let ordinal = ordinal as usize;
            if let Some(address) = self
                .native_modules
                .iter()
                .filter(|m| m.base == module)
                .find_map(|m| m.exports.get(ordinal - 1))
                .map(|e| e.address)
            {
                self.last_error = 0;
                return address;
            }
            self.last_error = ERROR_PROC_NOT_FOUND;
            return 0;
        }
        let name = match self.read_cstring(name_ptr, MAX_STRING) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        // Several modules can share a base (fixed guest bases vs builtin
        // stubs), so search every module registered at this base rather
        // than only the first — a stub with empty exports must not shadow
        // the real module's export table.
        let candidate_names: Vec<String> = self
            .native_modules
            .iter()
            .filter(|m| m.base == module)
            .map(|m| m.name.clone())
            .collect();
        if candidate_names.is_empty() {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        }
        let export = normalize_export(&name);
        if let Some(address) = self
            .native_modules
            .iter()
            .filter(|m| m.base == module)
            .find_map(|m| {
                m.exports
                    .iter()
                    .find(|e| normalize_export(&e.name) == export)
            })
            .map(|e| e.address)
        {
            self.last_error = 0;
            return address;
        }
        for module_name in candidate_names {
            if let Some(api) = resolve(&module_name, &name) {
                let address = self.next_proc_address;
                self.next_proc_address = self.next_proc_address.saturating_add(8);
                self.procedures.push(ProcEntry {
                    address,
                    module: module_name,
                    name,
                    api: Some(api),
                    thunk: None,
                });
                self.last_error = 0;
                return address;
            }
        }
        self.last_error = ERROR_PROC_NOT_FOUND;
        0
    }

    fn get_environment_variable(&mut self, args: &[u64]) -> u64 {
        let name_ptr = arg(args, 0);
        let buffer = arg(args, 1);
        let capacity = arg(args, 2);
        let name = match self.read_cstring(name_ptr, MAX_STRING) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        let Some(value) = self.env.get(&name).map(str::to_owned) else {
            self.last_error = ERROR_ENVVAR_NOT_FOUND;
            return 0;
        };
        let required = value.len() as u64 + 1;
        if buffer == 0 || capacity == 0 {
            self.last_error = 0;
            return required;
        }
        if capacity < required {
            self.last_error = ERROR_INSUFFICIENT_BUFFER;
            return required;
        }
        match self.write_cstring(
            buffer,
            &value,
            usize::try_from(capacity).unwrap_or(usize::MAX),
        ) {
            Ok(_) => {
                self.last_error = 0;
                required - 1
            }
            Err(e) => self.map_error(e),
        }
    }

    fn set_environment_variable(&mut self, args: &[u64]) -> u64 {
        let name_ptr = arg(args, 0);
        let value_ptr = arg(args, 1);
        let name = match self.read_cstring(name_ptr, MAX_STRING) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        let value = if value_ptr == 0 {
            String::new()
        } else {
            match self.read_cstring(value_ptr, MAX_STRING) {
                Ok(value) => value,
                Err(e) => return self.map_error(e),
            }
        };
        if value.is_empty() || value_ptr == 0 {
            self.env.remove(&name);
        } else {
            self.env.set(&name, &value);
        }
        self.last_error = 0;
        1
    }

    fn output_debug_string(&mut self, args: &[u64]) -> u64 {
        match self.read_cstring(arg(args, 0), MAX_STRING) {
            Ok(text) => {
                if self.debug_log.len() >= DEBUG_LOG_LIMIT {
                    self.debug_log.remove(0);
                }
                self.debug_log.push(text);
                self.last_error = 0;
            }
            Err(e) => {
                self.last_error = ERROR_INVALID_PARAMETER;
                let _ = e;
            }
        }
        0
    }

    fn create_event(&mut self, args: &[u64]) -> u64 {
        self.create_event_inner(args, false)
    }

    fn create_event_w(&mut self, args: &[u64]) -> u64 {
        self.create_event_inner(args, true)
    }

    fn create_event_inner(&mut self, args: &[u64], wide: bool) -> u64 {
        let manual = arg(args, 1) != 0;
        let signaled = arg(args, 2) != 0;
        let name = if wide {
            self.optional_name_wide(arg(args, 3))
        } else {
            self.optional_name(arg(args, 3))
        };
        if let Some(handle) = self.reuse_named(&name) {
            self.last_error = ERROR_ALREADY_EXISTS;
            return handle;
        }
        let handle = self
            .handles
            .insert(KernelObject::Event { signaled, manual });
        self.remember_name(name, handle);
        self.last_error = 0;
        handle
    }

    /// `SetEvent`.
    fn set_event(&mut self, args: &[u64]) -> u64 {
        let h = arg(args, 0);
        let ok = self.sync.set_event(&mut self.handles, h);
        if ok {
            self.signal_object(h, "event");
        }
        u64::from(ok)
    }

    /// Signal a kernel event handle on behalf of a subsystem (WinMM callbacks,
    /// timer events) without going through the guest-facing argument path.
    pub(crate) fn set_event_handle(&mut self, handle: u64) -> bool {
        let ok = self.sync.set_event(&mut self.handles, handle);
        if ok {
            self.signal_object(handle, "event");
        }
        ok
    }

    /// `InitializeSRWLock`: the SRWLOCK counter model uses 0 for "free", so
    /// initialization is a pointer-width zero store (Windows documents the
    /// structure as zero-initialised, and a static SRWLOCK is all zeros).
    fn srw_init(&mut self, args: &[u64]) -> u64 {
        let lock = arg(args, 0);
        if lock != 0 {
            self.slist_write(lock, 0);
        }
        0
    }

    /// Park the current thread on a fresh synthetic event until the
    /// lock owner transfers ownership (see `grant_srw_waiters` /
    /// `leave_critical_section`). Returns the wake event handle.
    fn park_on_lock_event(&mut self) -> u64 {
        let event = self.handles.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        let tid = self.threads.current_id();
        self.emit_wait_request(
            tid,
            vec![event],
            false,
            crate::error_codes::INFINITE,
        );
        event
    }

    fn signal_lock_event(&mut self, event: u64) {
        if let Some(KernelObject::Event { signaled, .. }) = self.handles.get_mut(event) {
            *signaled = true;
        }
        self.push_scheduling(SchedulingRequest::Notify { handle: event });
    }

    fn lock_waiter_alive(&self, tid: u32) -> bool {
        self.threads.get(tid).is_some()
    }

    /// Grant parked SRW waiters in FIFO order while the lock state
    /// allows: shared waiters batch together, an exclusive waiter
    /// needs a fully released lock. Ownership is recorded in the
    /// guest lock word BEFORE the wake event fires, so the woken
    /// guest thread resumes genuinely holding the lock.
    fn grant_srw_waiters(&mut self, lock: u64) {
        loop {
            let Some(&(tid, event, shared)) = self
                .srw_waiters
                .get(&lock)
                .and_then(|queue| queue.front())
            else {
                break;
            };
            if !self.lock_waiter_alive(tid) {
                self.srw_waiters.get_mut(&lock).map(|q| {
                    q.pop_front();
                });
                continue;
            }
            let value = self.slist_read(lock);
            if shared {
                if value & 1 != 0 {
                    break;
                }
                self.srw_waiters.get_mut(&lock).map(|q| {
                    q.pop_front();
                });
                self.slist_write(lock, value.wrapping_add(2));
                self.signal_lock_event(event);
            } else {
                if value != 0 {
                    break;
                }
                self.srw_waiters.get_mut(&lock).map(|q| {
                    q.pop_front();
                });
                self.slist_write(lock, value | 1);
                self.signal_lock_event(event);
                break;
            }
        }
    }

    /// SRWLOCK model: bit 0 = exclusive held, bits 1.. = shared holders.
    /// Contended blocking acquires park on a synthetic event with
    /// ownership transfer on unlock — previously contention was
    /// reported as success (shared incremented even under an
    /// exclusive holder; exclusive returned 1 unacquired), letting
    /// two guest threads believe they held the same lock.
    fn srw_lock(&mut self, args: &[u64], shared: bool, try_only: bool) -> u64 {
        let lock = arg(args, 0);
        if lock == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let value = self.slist_read(lock);
        if shared {
            if value & 1 == 0 {
                self.slist_write(lock, value.wrapping_add(2));
                return 1;
            }
        } else if value == 0 {
            self.slist_write(lock, value | 1);
            return 1;
        }
        if try_only {
            return 0;
        }
        let tid = self.threads.current_id();
        let event = self.park_on_lock_event();
        self.srw_waiters
            .entry(lock)
            .or_default()
            .push_back((tid, event, shared));
        1
    }

    fn srw_unlock(&mut self, args: &[u64], shared: bool) -> u64 {
        let lock = arg(args, 0);
        if lock == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let value = self.slist_read(lock);
        if shared {
            let next = value.saturating_sub(2);
            self.slist_write(lock, next);
            if next == 0 {
                self.grant_srw_waiters(lock);
            }
        } else {
            self.slist_write(lock, value & !1);
            self.grant_srw_waiters(lock);
        }
        0
    }

    /// Deterministic pointer-encoding cookie for `EncodePointer`.
    const POINTER_COOKIE: u64 = 0x4e65_7841_7263_6821; // "NexArch!"

    fn encode_pointer(&mut self, args: &[u64]) -> u64 {
        let mask = if self.arch == GuestArch::X64 {
            u64::MAX
        } else {
            0xffff_ffff
        };
        (arg(args, 0) ^ Self::POINTER_COOKIE) & mask
    }

    fn decode_pointer(&mut self, args: &[u64]) -> u64 {
        self.encode_pointer(args)
    }

    fn wsa_startup(&mut self, args: &[u64]) -> u64 {
        // Advertise Winsock 2.2 in a zeroed WSADATA.
        let data = arg(args, 1);
        let version: u16 = 0x0202;
        if data != 0 {
            let size = if self.arch == GuestArch::X64 { 0x198 } else { 0x190 };
            let _ = self.memory.write(data, &vec![0u8; size]);
            let _ = self.memory.write_u16(data, version);
            let _ = self.memory.write_u16(data + 2, version);
            let _ = self.memory.write(data + 4, b"NexArch Winsock 2.2\0");
            let _ = self.memory.write(data + 0x105, b"Running\0");
            let _ = self.memory.write_u16(data + 0x186, 0); // iMaxSockets
            let _ = self.memory.write_u16(data + 0x188, 1472); // iMaxUdpDg
        }
        self.last_error = 0;
        0
    }

    fn wsa_fd_is_set(&mut self, args: &[u64]) -> u64 {
        let socket = arg(args, 0);
        let set = arg(args, 1);
        if set == 0 {
            return 0;
        }
        let count = self.memory.read_u32(set).unwrap_or(0).min(64);
        let (base, stride) = if self.arch == GuestArch::X64 {
            (8, 8)
        } else {
            (4, 4)
        };
        for i in 0..u64::from(count) {
            let at = set + base + i * stride;
            let value = if stride == 8 {
                self.memory.read_u64(at).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(at).unwrap_or(0))
            };
            if value == socket {
                return 1;
            }
        }
        0
    }

    fn wsa_socket(&mut self, args: &[u64]) -> u64 {
        use crate::net::{AF_INET, AF_INET6, IPPROTO_TCP, IPPROTO_UDP, SOCK_DGRAM, SOCK_STREAM};

        // Wine uses this marker to reopen a same-process duplicated socket
        // before validating the ordinary address-family arguments.
        let protocol_info = arg(args, 3);
        if protocol_info != 0
            && self
                .memory
                .read_u32(protocol_info + WSA_PROTOCOL_INFO_SERVICE_FLAGS4_OFFSET as u64)
                .ok()
                == Some(WSA_DUPLICATE_SOCKET_MAGIC)
        {
            let id = u64::from(
                self.memory
                    .read_u32(protocol_info + WSA_PROTOCOL_INFO_SERVICE_FLAGS3_OFFSET as u64)
                    .unwrap_or(0),
            );
            if self.net.contains(id) {
                self.last_error = 0;
                return id;
            }
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }

        let family = arg(args, 0) as u16;
        let kind = arg(args, 1) as u32;
        let protocol = arg(args, 2) as u32;
        // AF_INET / AF_INET6 and SOCK_STREAM / SOCK_DGRAM / SOCK_RAW.
        if family != AF_INET && family != AF_INET6 {
            return self.wsa_error(crate::net::WSAEAFNOSUPPORT);
        }
        if !matches!(kind, 0 | SOCK_STREAM | SOCK_DGRAM | 3) {
            return self.wsa_error(crate::net::WSAEPROTONOSUPPORT);
        }
        let kind = if kind == 0 { SOCK_STREAM } else { kind };
        if (kind == SOCK_STREAM && protocol == IPPROTO_UDP)
            || (kind == SOCK_DGRAM && protocol == IPPROTO_TCP)
        {
            return self.wsa_error(crate::net::WSAEPROTONOSUPPORT);
        }
        let id = self.net.create(family, kind, protocol);
        self.last_error = 0;
        id
    }

    /// `sendto`: datagrams go to the host socket when one exists, otherwise to
    /// the in-memory destination; stream sockets fall back to `send`.
    fn wsa_send_to(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let buffer = arg(args, 1);
        let len = arg(args, 2).min(1 << 20);
        let mut bytes = vec![0u8; len as usize];
        if buffer != 0 && self.memory.read(buffer, &mut bytes).is_err() {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        let datagram = self.net.get(id).is_some_and(crate::net::Socket::is_datagram);
        if !datagram {
            return match self.socket_send(id, &bytes) {
                Ok(n) => n as u64,
                Err(code) => self.wsa_error(code),
            };
        }
        let Some(target) = self.read_sockaddr_addr(arg(args, 4)) else {
            return self.wsa_error(crate::net::WSAEDESTADDRREQ);
        };
        match self.socket_send_datagram(id, &bytes, target) {
            Ok(n) => n as u64,
            Err(code) => self.wsa_error(code),
        }
    }

    /// Deliver one datagram to `target` (guest loopback socket when it has
    /// no host socket, otherwise a lazily-bound host UDP socket).
    fn socket_send_datagram(
        &mut self,
        id: u64,
        bytes: &[u8],
        target: std::net::SocketAddr,
    ) -> std::result::Result<usize, i32> {
        // Deliver directly to a guest socket that has no host socket of its
        // own (its `bind` fell back to the in-memory model).
        let guest_target = self
            .net
            .find_bound(target)
            .filter(|dest| self.net.get(*dest).is_some_and(|socket| socket.host.is_none()));
        if let Some(dest) = guest_target {
            if let Some(socket) = self.net.get_mut(dest) {
                socket.inbound.extend(bytes.iter().copied());
            }
            self.refresh_socket_events(dest);
            return Ok(bytes.len());
        }
        // Loopback-only host policy (net-review): TCP connect already
        // refuses non-loopback host targets; UDP must match — external
        // datagrams are accepted and discarded (offline transport)
        // instead of reaching LAN/internet hosts from the guest.
        if !target.ip().is_loopback() && !target.ip().is_unspecified() {
            return Ok(bytes.len());
        }
        // Ensure this datagram socket owns a host socket, then send for real.
        if self.net.get(id).is_some_and(|socket| socket.host.is_none()) {
            match std::net::UdpSocket::bind(("0.0.0.0", 0)) {
                Ok(udp) => {
                    let _ = udp.set_nonblocking(true);
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.host = Some(HostSocket::Udp(udp));
                    }
                }
                Err(e) => return Err(crate::net::wsa_error(&e)),
            }
        }
        if let Some(HostSocket::Udp(udp)) = self.net.get_mut(id).and_then(|s| s.host.as_mut()) {
            return match udp.send_to(bytes, target) {
                Ok(n) => Ok(n),
                Err(e) => Err(crate::net::wsa_error(&e)),
            };
        }
        Err(crate::net::WSAECONNRESET)
    }

    /// Receive one datagram (host UDP first, then the in-memory queue).
    fn socket_recv_datagram(
        &mut self,
        id: u64,
        len: usize,
    ) -> std::result::Result<(Vec<u8>, Option<std::net::SocketAddr>), i32> {
        let mut source = None;
        if let Some(HostSocket::Udp(udp)) = self.net.get_mut(id).and_then(|s| s.host.as_mut()) {
            let mut buf = vec![0u8; len.max(1)];
            match udp.recv_from(&mut buf) {
                Ok((n, addr)) => {
                    buf.truncate(n);
                    return Ok((buf, Some(addr)));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(crate::net::wsa_error(&e)),
            }
        }
        if let Some(socket) = self.net.get_mut(id) {
            let mut data = Vec::new();
            while data.len() < len {
                match socket.inbound.pop_front() {
                    Some(byte) => data.push(byte),
                    None => break,
                }
            }
            if !data.is_empty() {
                source = socket.peer_addr.or(socket.local);
                return Ok((data, source));
            }
        }
        Err(crate::net::WSAEWOULDBLOCK)
    }

    /// `recvfrom`: drain a host datagram (or queued bytes) and report the
    /// source address.
    fn wsa_recv_from(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let buffer = arg(args, 1);
        let len = arg(args, 2).min(1 << 20) as usize;
        let from = arg(args, 4);
        let from_len = arg(args, 5);
        let datagram = self.net.get(id).is_some_and(crate::net::Socket::is_datagram);
        let mut source = None;
        let data = if datagram {
            match self.socket_recv_datagram(id, len) {
                Ok((data, found)) => {
                    source = found;
                    data
                }
                Err(code) => return self.wsa_error(code),
            }
        } else {
            match self.socket_recv(id, len) {
                Ok(Some(data)) => {
                    source = self.net.get(id).and_then(|s| s.peer_addr.or(s.local));
                    data
                }
                Ok(None) => Vec::new(),
                Err(code) => return self.wsa_error(code),
            }
        };
        let _ = self.memory.write(buffer, &data);
        if let Some(source) = source {
            self.write_sockaddr_to_guest(from, from_len, source);
        } else if from != 0 {
            let local = self
                .net
                .get(id)
                .and_then(|s| s.local)
                .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
            self.write_sockaddr_to_guest(from, from_len, local);
        } else if from_len != 0 {
            let _ = self.memory.write_u32(from_len, 16);
        }
        data.len() as u64
    }

    /// `WSASendTo`: gather the WSABUF array and send one datagram.
    fn wsa_send_to_buffers(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let buffers = arg(args, 1);
        let count = arg(args, 2).min(64);
        let transferred = arg(args, 3);
        let x64 = self.arch == GuestArch::X64;
        let stride = if x64 { 16 } else { 8 };
        let ptr_at = if x64 { 8 } else { 4 };
        let mut bytes = Vec::new();
        for i in 0..count {
            let entry = buffers + i * stride;
            let len = u64::from(self.memory.read_u32(entry).unwrap_or(0)).min(1 << 20) as usize;
            let ptr = if x64 {
                self.memory.read_u64(entry + ptr_at).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(entry + ptr_at).unwrap_or(0))
            };
            let mut chunk = vec![0u8; len];
            if ptr != 0 {
                let _ = self.memory.read(ptr, &mut chunk);
            }
            bytes.extend_from_slice(&chunk);
        }
        let datagram = self.net.get(id).is_some_and(crate::net::Socket::is_datagram);
        let sent = if datagram {
            let Some(target) = self.read_sockaddr_addr(arg(args, 5)) else {
                return self.wsa_error(crate::net::WSAEDESTADDRREQ);
            };
            match self.socket_send_datagram(id, &bytes, target) {
                Ok(n) => n as u64,
                Err(code) => return self.wsa_error(code),
            }
        } else {
            match self.socket_send(id, &bytes) {
                Ok(n) => n as u64,
                Err(code) => return self.wsa_error(code),
            }
        };
        if transferred != 0 {
            let _ = self.memory.write_u32(transferred, sent as u32);
        }
        0
    }

    /// `WSARecvFrom`: receive one datagram into a WSABUF array and report
    /// the source address.
    fn wsa_recv_from_buffers(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let buffers = arg(args, 1);
        let count = arg(args, 2).min(64);
        let transferred = arg(args, 3);
        let flags_ptr = arg(args, 4);
        let from = arg(args, 5);
        let from_len = arg(args, 6);
        let x64 = self.arch == GuestArch::X64;
        let stride = if x64 { 16 } else { 8 };
        let ptr_at = if x64 { 8 } else { 4 };
        let mut lens = Vec::new();
        let mut total_capacity = 0u64;
        for i in 0..count {
            let entry = buffers + i * stride;
            let len = u64::from(self.memory.read_u32(entry).unwrap_or(0)).min(1 << 20);
            lens.push(len);
            total_capacity += len;
        }
        let datagram = self.net.get(id).is_some_and(crate::net::Socket::is_datagram);
        let (data, source) = if datagram {
            match self.socket_recv_datagram(id, total_capacity as usize) {
                Ok(pair) => pair,
                Err(code) => return self.wsa_error(code),
            }
        } else {
            match self.socket_recv(id, total_capacity as usize) {
                Ok(Some(data)) => {
                    let src = self.net.get(id).and_then(|s| s.peer_addr.or(s.local));
                    (data, src)
                }
                Ok(None) => (Vec::new(), None),
                Err(code) => return self.wsa_error(code),
            }
        };
        let mut offset = 0usize;
        for (index, len) in lens.iter().enumerate() {
            if offset >= data.len() {
                break;
            }
            let take = (*len as usize).min(data.len() - offset);
            let entry = buffers + index as u64 * stride;
            let ptr = if x64 {
                self.memory.read_u64(entry + ptr_at).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(entry + ptr_at).unwrap_or(0))
            };
            if ptr != 0 {
                let _ = self.memory.write(ptr, &data[offset..offset + take]);
            }
            offset += take;
        }
        if transferred != 0 {
            let _ = self.memory.write_u32(transferred, offset as u32);
        }
        if flags_ptr != 0 {
            let _ = self.memory.write_u32(flags_ptr, 0);
        }
        match source {
            Some(source) => self.write_sockaddr_to_guest(from, from_len, source),
            None if from != 0 => {
                let local = self
                    .net
                    .get(id)
                    .and_then(|s| s.local)
                    .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
                self.write_sockaddr_to_guest(from, from_len, local);
            }
            None if from_len != 0 => {
                let _ = self.memory.write_u32(from_len, 16);
            }
            _ => {}
        }
        0
    }

    /// `WSADuplicateSocketW`: same-process duplication uses Wine's
    /// protocol-info marker. Cross-process handle duplication is not
    /// modelled and fails honestly instead of returning a false success.
    fn wsa_duplicate_socket(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let process_id = arg(args, 1) as u32;
        let info = arg(args, 2);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if info == 0 {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        if process_id != self.process_id {
            return self.wsa_error(crate::net::WSAEINVAL);
        }
        let Ok(socket_id) = u32::try_from(id) else {
            return self.wsa_error(crate::net::WSAEINVAL);
        };
        let Some((family, kind, protocol)) = self
            .net
            .get(id)
            .map(|socket| (socket.family, socket.kind, socket.protocol))
        else {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        };
        let mut bytes = [0u8; WSA_PROTOCOL_INFO_W_SIZE];
        bytes[WSA_PROTOCOL_INFO_SERVICE_FLAGS3_OFFSET
            ..WSA_PROTOCOL_INFO_SERVICE_FLAGS3_OFFSET + 4]
            .copy_from_slice(&socket_id.to_le_bytes());
        bytes[WSA_PROTOCOL_INFO_SERVICE_FLAGS4_OFFSET
            ..WSA_PROTOCOL_INFO_SERVICE_FLAGS4_OFFSET + 4]
            .copy_from_slice(&WSA_DUPLICATE_SOCKET_MAGIC.to_le_bytes());
        bytes[WSA_PROTOCOL_INFO_ADDRESS_FAMILY_OFFSET
            ..WSA_PROTOCOL_INFO_ADDRESS_FAMILY_OFFSET + 4]
            .copy_from_slice(&u32::from(family).to_le_bytes());
        bytes[WSA_PROTOCOL_INFO_SOCKET_TYPE_OFFSET
            ..WSA_PROTOCOL_INFO_SOCKET_TYPE_OFFSET + 4]
            .copy_from_slice(&kind.to_le_bytes());
        bytes[WSA_PROTOCOL_INFO_PROTOCOL_OFFSET
            ..WSA_PROTOCOL_INFO_PROTOCOL_OFFSET + 4]
            .copy_from_slice(&protocol.to_le_bytes());
        if self.memory.write(info, &bytes).is_err() {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        0
    }

    /// `WSAAddressToStringA/W`: numeric `host:port` text (bracketed IPv6).
    fn wsa_address_to_string(&mut self, args: &[u64], wide: bool) -> u64 {
        let Some(addr) = self.read_sockaddr_addr(arg(args, 0)) else {
            return self.wsa_error(10014); // WSAEFAULT
        };
        let text = match addr {
            std::net::SocketAddr::V4(v4) => format!("{}:{}", v4.ip(), v4.port()),
            std::net::SocketAddr::V6(v6) => format!("[{}]:{}", v6.ip(), v6.port()),
        };
        let buffer = arg(args, 3);
        let len_ptr = arg(args, 4);
        let capacity = if len_ptr != 0 {
            u64::from(self.memory.read_u32(len_ptr).unwrap_or(0))
        } else {
            0
        };
        let needed = if wide {
            text.encode_utf16().count() as u64 + 1
        } else {
            text.len() as u64 + 1
        };
        if len_ptr != 0 {
            let _ = self.memory.write_u32(len_ptr, needed as u32);
        }
        if buffer == 0 || capacity < needed {
            return self.wsa_error(10014); // WSAEFAULT
        }
        if wide {
            let mut bytes = Vec::new();
            for unit in text.encode_utf16().chain(std::iter::once(0)) {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            let _ = self.memory.write(buffer, &bytes);
        } else {
            let _ = self.memory.write(buffer, text.as_bytes());
            let _ = self.memory.write_u8(buffer + text.len() as u64, 0);
        }
        0
    }

    /// `WSAStringToAddressA/W`: parse `host[:port]` text into a sockaddr.
    fn wsa_string_to_address(&mut self, args: &[u64], wide: bool) -> u64 {
        let text = if wide {
            self.read_guest_string(arg(args, 0), true).unwrap_or_default()
        } else {
            String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned()
        };
        let (host, port) = parse_host_port(&text);
        let Some(ip) = host.parse::<std::net::IpAddr>().ok() else {
            return self.wsa_error(11001); // WSAHOST_NOT_FOUND
        };
        let addr = std::net::SocketAddr::new(ip, port);
        let bytes = crate::net::encode_sockaddr(addr);
        let out = arg(args, 3);
        let len_ptr = arg(args, 4);
        let capacity = if len_ptr != 0 {
            u64::from(self.memory.read_u32(len_ptr).unwrap_or(0))
        } else {
            0
        };
        if out != 0 && capacity >= bytes.len() as u64 {
            let _ = self.memory.write(out, &bytes);
        }
        if len_ptr != 0 {
            let _ = self.memory.write_u32(len_ptr, bytes.len() as u32);
        }
        if out == 0 || capacity < bytes.len() as u64 {
            return self.wsa_error(10014); // WSAEFAULT
        }
        0
    }

    /// `GetNameInfoW`: wide form of `getnameinfo`.
    fn get_name_info_w(&mut self, args: &[u64]) -> u64 {
        const NI_NUMERICHOST: u32 = 1;
        const NI_NUMERICSERV: u32 = 2;
        const NI_NAMEREQD: u32 = 8;
        let sa = arg(args, 0);
        let node = arg(args, 2);
        let node_len = arg(args, 3);
        let service = arg(args, 4);
        let service_len = arg(args, 5);
        let flags = arg(args, 6) as u32;
        let Some(addr) = self.read_sockaddr_addr(sa) else {
            return 11_002; // EAI_FAMILY
        };
        if node != 0 && node_len > 0 {
            let text = if flags & NI_NUMERICHOST != 0 {
                addr.ip().to_string()
            } else if addr.ip().is_loopback() {
                "localhost".to_string()
            } else {
                addr.ip().to_string()
            };
            self.write_wide(node, &text, node_len);
        } else if flags & NI_NAMEREQD != 0 {
            return 11_001; // EAI_NONAME
        }
        if service != 0 && service_len > 0 {
            let text = if flags & NI_NUMERICSERV != 0 {
                addr.port().to_string()
            } else {
                crate::net::service_name(addr.port())
            };
            self.write_wide(service, &text, service_len);
        }
        0
    }

    /// `inet_ntop(af, src, dst, size)`.
    fn inet_ntop(&mut self, args: &[u64]) -> u64 {
        let af = arg(args, 0) as u32;
        let src = arg(args, 1);
        let dst = arg(args, 2);
        let size = arg(args, 3) as usize;
        let text: Option<String> = match af {
            2 => {
                let mut bytes = [0u8; 4];
                if self.memory.read(src, &mut bytes).is_err() {
                    None
                } else {
                    Some(std::net::Ipv4Addr::from(bytes).to_string())
                }
            }
            23 => {
                let mut bytes = [0u8; 16];
                if self.memory.read(src, &mut bytes).is_err() {
                    None
                } else {
                    Some(std::net::Ipv6Addr::from(bytes).to_string())
                }
            }
            _ => None,
        };
        let Some(text) = text else {
            self.last_error = 10047; // WSAEAFNOSUPPORT
            return 0;
        };
        if dst == 0 || size < text.len() + 1 {
            self.last_error = 10022; // WSAEINVAL (buffer too small)
            return 0;
        }
        let _ = self.memory.write(dst, text.as_bytes());
        let _ = self.memory.write_u8(dst + text.len() as u64, 0);
        dst
    }

    /// `inet_pton(af, src, dst)`: 1 ok, 0 bad format, -1 on error.
    fn inet_pton(&mut self, args: &[u64]) -> u64 {
        let af = arg(args, 0) as u32;
        let text = String::from_utf8_lossy(&self.crt_cbytes(arg(args, 1))).into_owned();
        let dst = arg(args, 2);
        match af {
            2 => match text.trim().parse::<std::net::Ipv4Addr>() {
                Ok(ip) => {
                    let _ = self.memory.write(dst, &ip.octets());
                    1
                }
                Err(_) => 0,
            },
            23 => match text.trim().parse::<std::net::Ipv6Addr>() {
                Ok(ip) => {
                    let _ = self.memory.write(dst, &ip.octets());
                    1
                }
                Err(_) => 0,
            },
            _ => {
                self.last_error = 10047; // WSAEAFNOSUPPORT
                u64::MAX
            }
        }
    }

    /// `WSAGetOverlappedResult`: completions are synchronous in the model,
    /// so the Internal/InternalHigh fields written at completion time are
    /// reported straight back.
    fn wsa_get_overlapped_result(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let overlapped = arg(args, 1);
        if overlapped == 0 {
            return self.wsa_error(10014); // WSAEFAULT
        }
        let (status, transferred) = if self.arch == GuestArch::X64 {
            (
                self.memory.read_u64(overlapped).unwrap_or(0),
                self.memory.read_u64(overlapped + 8).unwrap_or(0),
            )
        } else {
            (
                u64::from(self.memory.read_u32(overlapped).unwrap_or(0)),
                u64::from(self.memory.read_u32(overlapped + 4).unwrap_or(0)),
            )
        };
        if status == 0x103 && arg(args, 3) == 0 {
            return self.wsa_error(996); // WSA_IO_INCOMPLETE
        }
        if arg(args, 2) != 0 {
            let _ = self.memory.write_u32(arg(args, 2), transferred as u32);
        }
        if arg(args, 4) != 0 {
            let _ = self.memory.write_u32(arg(args, 4), 0);
        }
        0
    }

    /// `WSAEnumProtocolsW`: no protocols beyond the modelled INET entries.
    fn wsa_enum_protocols_w(&mut self, args: &[u64]) -> u64 {
        if arg(args, 2) != 0 {
            let _ = self.memory.write_u32(arg(args, 2), 0);
        }
        0
    }

    /// `WSAAsyncGetHostByName`: resolved synchronously into the caller's
    /// buffer (pointers inside the copied hostent still reference the
    /// shared scratch strings); returns a nonzero async task handle.
    fn wsa_async_get_host_by_name(&mut self, args: &[u64]) -> u64 {
        let hostent = self.get_host_by_name(&[arg(args, 2)]);
        if hostent == 0 {
            return 0;
        }
        let buffer = arg(args, 3);
        let capacity = arg(args, 4) as usize;
        if buffer != 0 && capacity > 0 {
            let struct_size = if self.arch == GuestArch::X64 { 48 } else { 24 };
            let take = capacity.min(struct_size);
            let mut bytes = vec![0u8; take];
            let _ = self.memory.read(hostent, &mut bytes);
            let _ = self.memory.write(buffer, &bytes);
        }
        1
    }

    /// `WSASendDisconnect`: shutdown of the send side is accepted.
    fn wsa_send_disconnect(&mut self, args: &[u64]) -> u64 {
        if self.net.contains(arg(args, 0)) {
            0
        } else {
            self.wsa_error(crate::net::WSAENOTSOCK)
        }
    }

    fn wsa_close_socket(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if let Some(peer) = self.net.close_peer(id) {
            self.refresh_socket_events(peer);
        }
        self.net.remove(id);
        0
    }

    fn wsa_ioctl_socket(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let cmd = arg(args, 1) as u32;
        let argp = arg(args, 2);
        match cmd {
            crate::net::FIONREAD => {
                let available = self
                    .net
                    .get_mut(id)
                    .map_or(0, crate::net::Socket::available_bytes);
                if argp != 0 {
                    let _ = self.memory.write_u32(argp, available);
                }
            }
            crate::net::FIONBIO => {
                if argp == 0 {
                    return self.wsa_error(crate::net::WSAEFAULT);
                }
                let value = self.memory.read_u32(argp).unwrap_or(0);
                if let Some(socket) = self.net.get_mut(id) {
                    // The host socket always stays non-blocking; this is the
                    // guest-visible mode flag.
                    socket.nonblocking = value != 0;
                }
            }
            _ => {}
        }
        0
    }

    fn wsa_select(&mut self, args: &[u64]) -> u64 {
        let read_set = arg(args, 1);
        let write_set = arg(args, 2);
        let except_set = arg(args, 3);
        let timeout = arg(args, 4);
        let read_ids = self.read_fd_set(read_set);
        let write_ids = self.read_fd_set(write_set);
        let except_ids = self.read_fd_set(except_set);
        let ready_read: Vec<u64> = read_ids
            .iter()
            .copied()
            .filter(|id| self.net.get_mut(*id).is_some_and(crate::net::Socket::readable))
            .collect();
        let ready_write: Vec<u64> = write_ids
            .iter()
            .copied()
            .filter(|id| {
                self.net
                    .get_mut(*id)
                    .is_some_and(crate::net::Socket::writable)
            })
            .collect();
        let ready_except: Vec<u64> = except_ids
            .iter()
            .copied()
            .filter(|id| {
                self.net
                    .get_mut(*id)
                    .is_some_and(crate::net::Socket::exceptional)
            })
            .collect();
        let count = ready_read.len() + ready_write.len() + ready_except.len();
        self.write_fd_set(read_set, &ready_read);
        self.write_fd_set(write_set, &ready_write);
        self.write_fd_set(except_set, &ready_except);
        if count == 0 {
            // Blocking select: park the thread on the WSA events associated
            // with the sockets in the sets (no host blocking).  A finite
            // timeout becomes a scheduler sleep request.
            let handles: Vec<u64> = read_ids
                .iter()
                .chain(write_ids.iter())
                .chain(except_ids.iter())
                .filter_map(|id| self.net.get(*id).map(|socket| socket.event))
                .filter(|handle| *handle != 0)
                .collect();
            if timeout == 0 {
                if !handles.is_empty() {
                    let tid = self.threads.current_id();
                    self.emit_wait_request(tid, handles, false, u32::MAX);
                }
            } else {
                let seconds = u64::from(self.memory.read_u32(timeout).unwrap_or(0));
                let micros = u64::from(self.memory.read_u32(timeout + 4).unwrap_or(0));
                let ms = seconds.saturating_mul(1000) + micros / 1000;
                if ms > 0 {
                    let tid = self.threads.current_id();
                    self.push_scheduling(SchedulingRequest::Sleep {
                        thread_id: tid,
                        duration_ms: ms,
                    });
                }
            }
        }
        count as u64
    }

    fn wsa_event_select(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let event = arg(args, 1);
        let mask = arg(args, 2) as u32;
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if mask != 0 {
            let valid = event != 0
                && matches!(
                    self.handles.get(event),
                    Some(KernelObject::Event { .. })
                );
            if !valid {
                return self.wsa_error(crate::net::WSAEINVAL);
            }
        }
        if let Some(socket) = self.net.get_mut(id) {
            if mask == 0 {
                socket.event = 0;
                socket.event_mask = 0;
                socket.pending_events = 0;
            } else {
                socket.event = event;
                socket.event_mask = mask & crate::net::FD_ALL_EVENTS;
                // WSAEventSelect puts the socket in non-blocking mode.
                socket.nonblocking = true;
            }
        }
        self.refresh_socket_events(id);
        0
    }

    /// Read a guest `sockaddr_in`/`sockaddr_in6` at `addr`.
    fn read_sockaddr_addr(&self, addr: u64) -> Option<std::net::SocketAddr> {
        if addr == 0 {
            return None;
        }
        let family = self.memory.read_u16(addr).ok()?;
        let len = match family {
            2 => 16,
            23 => 28,
            _ => return None,
        };
        let mut bytes = vec![0u8; len];
        self.memory.read(addr, &mut bytes).ok()?;
        crate::net::decode_sockaddr(&bytes)
    }

    /// Write `value` as a guest `sockaddr` and update the address-length
    /// cell in place.
    fn write_sockaddr_to_guest(
        &mut self,
        addr: u64,
        len_ptr: u64,
        value: std::net::SocketAddr,
    ) {
        if addr != 0 {
            let bytes = crate::net::encode_sockaddr(value);
            let requested = if len_ptr != 0 {
                self.memory.read_u32(len_ptr).unwrap_or(0)
            } else {
                0
            };
            let copy = if requested == 0 {
                bytes.len()
            } else {
                bytes.len().min(requested as usize)
            };
            if copy > 0 {
                let _ = self.memory.write(addr, &bytes[..copy]);
            }
        }
        if len_ptr != 0 {
            let _ = self.memory.write_u32(len_ptr, crate::net::sockaddr_len(&value));
        }
    }

    fn wsa_bind(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let Some(addr) = self.read_sockaddr_addr(arg(args, 1)) else {
            return self.wsa_error(crate::net::WSAEINVAL);
        };
        let datagram = self.net.get(id).is_some_and(crate::net::Socket::is_datagram);
        let mut host = None;
        let mut effective = addr;
        // Host sockets are loopback-bound only (net-review): a guest
        // bind to 0.0.0.0/LAN must not expose servers on the LAN or
        // squat host ports. The guest-visible local address stays as
        // requested for the in-memory model; only loopback/unspecified
        // binds report the host-assigned loopback address.
        let host_addr = loopback_host_addr(addr);
        if datagram {
            if let Ok(udp) = std::net::UdpSocket::bind(host_addr) {
                let _ = udp.set_nonblocking(true);
                if addr.ip().is_loopback() || addr.ip().is_unspecified() {
                    effective = udp.local_addr().unwrap_or(addr);
                }
                host = Some(HostSocket::Udp(udp));
            }
        } else if let Ok(listener) = std::net::TcpListener::bind(host_addr) {
            let _ = listener.set_nonblocking(true);
            if addr.ip().is_loopback() || addr.ip().is_unspecified() {
                effective = listener.local_addr().unwrap_or(addr);
            }
            host = Some(HostSocket::Listener(listener));
        }
        if let Some(socket) = self.net.get_mut(id) {
            socket.local = Some(effective);
            if host.is_some() {
                socket.host = host;
            }
        }
        0
    }

    fn wsa_listen(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let local = self.net.get(id).and_then(|s| s.local);
        let has_host = self.net.get(id).is_some_and(|s| s.host.is_some());
        if !has_host {
            let bind_addr = local.unwrap_or_else(|| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
            // Loopback-bound host listener (net-review), as in bind.
            let host_addr = loopback_host_addr(bind_addr);
            if let Ok(listener) = std::net::TcpListener::bind(host_addr) {
                let _ = listener.set_nonblocking(true);
                let effective = listener.local_addr().unwrap_or(bind_addr);
                if let Some(socket) = self.net.get_mut(id) {
                    socket.host = Some(HostSocket::Listener(listener));
                    socket.local = Some(effective);
                }
            }
        }
        if let Some(socket) = self.net.get_mut(id) {
            socket.listening = true;
        }
        0
    }

    fn wsa_accept(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if !self.net.get(id).is_some_and(|s| s.listening) {
            return self.wsa_error(crate::net::WSAEINVAL);
        }
        let host_stream = self
            .net
            .get_mut(id)
            .and_then(crate::net::Socket::try_host_accept);
        let (accepted, peer) = if let Some((stream, peer)) = host_stream {
            let mut socket = crate::net::Socket::new(
                self.net.get(id).map_or(crate::net::AF_INET, |s| s.family),
                crate::net::SOCK_STREAM,
                0,
            );
            socket.connected = true;
            socket.local = stream.local_addr().ok();
            socket.peer_addr = Some(peer);
            socket.host = Some(HostSocket::Tcp(stream));
            (self.net.insert(socket), Some(peer))
        } else if let Some(server) = self
            .net
            .get_mut(id)
            .and_then(|s| s.backlog.pop_front())
        {
            let peer = self.net.get(server).and_then(|s| s.local);
            (server, peer)
        } else {
            return self.wsa_error(crate::net::WSAEWOULDBLOCK);
        };
        if let Some(peer) = peer {
            self.write_sockaddr_to_guest(arg(args, 1), arg(args, 2), peer);
        }
        accepted
    }

    fn wsa_connect(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let Some(target) = self.read_sockaddr_addr(arg(args, 1)) else {
            // No address: offline transport.  Sends are accepted and
            // discarded, receives report an orderly shutdown.
            if let Some(socket) = self.net.get_mut(id) {
                socket.connected = true;
                socket.null_transport = true;
                socket.local = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
            }
            self.note_connect_event(id);
            self.last_error = 0;
            return 0;
        };
        if self.net.get(id).is_some_and(crate::net::Socket::is_datagram) {
            // Loopback-only host policy (net-review): external UDP
            // connects keep the offline transport (sends discarded by
            // socket_send_datagram) instead of opening host sockets
            // to LAN/internet peers.
            if !target.ip().is_loopback() && !target.ip().is_unspecified() {
                if let Some(socket) = self.net.get_mut(id) {
                    socket.connected = true;
                    socket.null_transport = true;
                    socket.peer_addr = Some(target);
                    if socket.local.is_none() {
                        socket.local = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
                    }
                }
                self.note_connect_event(id);
                self.last_error = 0;
                return 0;
            }
            if self.net.get(id).is_some_and(|s| s.host.is_none()) {
                let bind = self
                    .net
                    .get(id)
                    .and_then(|s| s.local)
                    .unwrap_or_else(|| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
                match std::net::UdpSocket::bind(loopback_host_addr(bind)) {
                    Ok(udp) => {
                        let _ = udp.set_nonblocking(true);
                        if let Some(socket) = self.net.get_mut(id) {
                            socket.host = Some(HostSocket::Udp(udp));
                        }
                    }
                    Err(e) => return self.wsa_error(crate::net::wsa_error(&e)),
                }
            }
            if let Some(HostSocket::Udp(udp)) =
                self.net.get_mut(id).and_then(|s| s.host.as_mut())
            {
                return match udp.connect(target) {
                    Ok(()) => {
                        if let Some(socket) = self.net.get_mut(id) {
                            socket.connected = true;
                            socket.peer_addr = Some(target);
                        }
                        0
                    }
                    Err(e) => self.wsa_error(crate::net::wsa_error(&e)),
                };
            }
            return 0;
        }
        // In-memory listener pairing for listeners without a host socket.
        let listener = self.net.find_listener(target);
        if let Some(listener) = listener {
            let host_backed = self
                .net
                .get(listener)
                .is_some_and(|s| matches!(s.host, Some(HostSocket::Listener(_))));
            if !host_backed {
                let listener_local = self.net.get(listener).and_then(|s| s.local);
                let server = self.net.create(crate::net::AF_INET, crate::net::SOCK_STREAM, 0);
                if let Some(local) = listener_local {
                    if let Some(socket) = self.net.get_mut(server) {
                        socket.local = Some(local);
                    }
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.local.get_or_insert(local);
                    }
                }
                self.net.pair(id, server);
                if let Some(socket) = self.net.get_mut(listener) {
                    socket.backlog.push_back(server);
                }
                self.note_connect_event(id);
                self.last_error = 0;
                return 0;
            }
        }
        // Host connect.  Only loopback targets are attempted: a loopback
        // connect completes (or refuses) immediately, so the host thread is
        // never blocked on the network.  Anything else keeps the offline
        // transport so games that probe remote services still terminate.
        let mut connect_target = target;
        if connect_target.ip().is_unspecified() {
            connect_target.set_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        }
        if connect_target.ip().is_loopback() || listener.is_some() {
            match std::net::TcpStream::connect(connect_target) {
                Ok(stream) => {
                    let _ = stream.set_nonblocking(true);
                    let local = stream.local_addr().ok();
                    let peer = stream.peer_addr().ok().or(Some(connect_target));
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.host = Some(HostSocket::Tcp(stream));
                        socket.connected = true;
                        socket.local = local.or(socket.local);
                        socket.peer_addr = peer;
                    }
                    self.note_connect_event(id);
                    self.last_error = 0;
                    return 0;
                }
                Err(e) => {
                    let code = crate::net::wsa_error(&e);
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.error = code;
                    }
                }
            }
        }
        if let Some(socket) = self.net.get_mut(id) {
            socket.connected = true;
            socket.null_transport = true;
            // Offline compatibility: the failed host connect is not surfaced;
            // recv reports EOF instead so offline code paths terminate.
            socket.error = 0;
            if socket.local.is_none() {
                socket.local = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
            }
            socket.peer_addr = Some(target);
        }
        self.note_connect_event(id);
        self.last_error = 0;
        0
    }

    /// Send bytes through a host socket, an in-memory peer or the offline
    /// null transport.  Never blocks.
    fn socket_send(&mut self, id: u64, bytes: &[u8]) -> std::result::Result<usize, i32> {
        let Some(socket) = self.net.get(id) else {
            return Err(crate::net::WSAENOTSOCK);
        };
        let (peer, null_transport, shutdown_write, connected) = (
            socket.peer,
            socket.null_transport,
            socket.shutdown_write,
            socket.connected,
        );
        if let Some(peer) = peer {
            if let Some(target) = self.net.get_mut(peer) {
                target.inbound.extend(bytes);
            }
            self.refresh_socket_events(peer);
            return Ok(bytes.len());
        }
        if null_transport {
            return Ok(bytes.len());
        }
        if shutdown_write {
            return Err(crate::net::WSAESHUTDOWN);
        }
        if !connected {
            return Err(crate::net::WSAENOTCONN);
        }
        let Some(host) = self.net.get_mut(id).and_then(|s| s.host.as_mut()) else {
            return Err(crate::net::WSAENOTCONN);
        };
        let result = match host {
            HostSocket::Tcp(stream) => std::io::Write::write(stream, bytes),
            HostSocket::Udp(udp) => udp.send(bytes),
            HostSocket::Listener(_) => return Err(crate::net::WSAENOTCONN),
        };
        match result {
            Ok(n) => Ok(n),
            Err(e) => {
                let code = crate::net::wsa_error(&e);
                if code != crate::net::WSAEWOULDBLOCK {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.error = code;
                    }
                }
                Err(code)
            }
        }
    }

    /// Receive up to `max` bytes.  `Ok(None)` is an orderly shutdown.
    fn socket_recv(
        &mut self,
        id: u64,
        max: usize,
    ) -> std::result::Result<Option<Vec<u8>>, i32> {
        let Some(socket) = self.net.get(id) else {
            return Err(crate::net::WSAENOTSOCK);
        };
        if !socket.inbound.is_empty() {
            let mut out = Vec::new();
            if let Some(socket) = self.net.get_mut(id) {
                while out.len() < max {
                    match socket.inbound.pop_front() {
                        Some(byte) => out.push(byte),
                        None => break,
                    }
                }
            }
            return Ok(Some(out));
        }
        let (peer_closed, null_transport, shutdown_read, peer, connected) = (
            socket.peer_closed,
            socket.null_transport,
            socket.shutdown_read,
            socket.peer,
            socket.connected,
        );
        if peer_closed || null_transport || shutdown_read {
            return Ok(None);
        }
        if peer.is_some() {
            return Err(crate::net::WSAEWOULDBLOCK);
        }
        if !connected {
            return Err(crate::net::WSAENOTCONN);
        }
        let Some(host) = self.net.get_mut(id).and_then(|s| s.host.as_mut()) else {
            return Err(crate::net::WSAEWOULDBLOCK);
        };
        let mut buffer = vec![0u8; max.max(1)];
        let result = match host {
            HostSocket::Tcp(stream) => std::io::Read::read(stream, &mut buffer),
            HostSocket::Udp(udp) => udp.recv(&mut buffer),
            HostSocket::Listener(_) => return Err(crate::net::WSAENOTCONN),
        };
        match result {
            Ok(0) => Ok(None),
            Ok(n) => {
                buffer.truncate(n);
                Ok(Some(buffer))
            }
            Err(e) => {
                let code = crate::net::wsa_error(&e);
                if code != crate::net::WSAEWOULDBLOCK {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.error = code;
                    }
                }
                Err(code)
            }
        }
    }

    fn wsa_send(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let buffer = arg(args, 1);
        let len = arg(args, 2).min(1 << 20);
        let mut bytes = vec![0u8; len as usize];
        if buffer != 0 && self.memory.read(buffer, &mut bytes).is_err() {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        match self.socket_send(id, &bytes) {
            Ok(n) => n as u64,
            Err(code) => self.wsa_error(code),
        }
    }

    fn wsa_recv(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let buffer = arg(args, 1);
        let len = arg(args, 2).min(1 << 20) as usize;
        match self.socket_recv(id, len) {
            Ok(Some(data)) => {
                let _ = self.memory.write(buffer, &data);
                data.len() as u64
            }
            Ok(None) => 0,
            Err(code) => self.wsa_error(code),
        }
    }

    /// `WSASend` (true) / `WSARecv` (false) over a `WSABUF` array.
    fn wsa_send_buffers(&mut self, args: &[u64], send: bool) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let buffers = arg(args, 1);
        let buffer_count = arg(args, 2);
        let transferred = arg(args, 3);
        let flags_ptr = arg(args, 4);
        let x64 = self.arch == GuestArch::X64;
        let stride = if x64 { 16 } else { 8 };
        let ptr_at = if x64 { 8 } else { 4 };
        let mut total = 0u64;
        for i in 0..buffer_count.min(64) {
            let entry = buffers + i * stride;
            let len = u64::from(self.memory.read_u32(entry).unwrap_or(0)).min(1 << 20);
            let ptr = if x64 {
                self.memory.read_u64(entry + ptr_at).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(entry + ptr_at).unwrap_or(0))
            };
            if send {
                let mut bytes = vec![0u8; len as usize];
                if ptr != 0 {
                    let _ = self.memory.read(ptr, &mut bytes);
                }
                match self.socket_send(id, &bytes) {
                    Ok(n) => total += n as u64,
                    Err(code) => return self.wsa_error(code),
                }
            } else {
                match self.socket_recv(id, len as usize) {
                    Ok(Some(data)) => {
                        if ptr != 0 {
                            let _ = self.memory.write(ptr, &data);
                        }
                        total += data.len() as u64;
                        if (data.len() as u64) < len {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(code) => {
                        if total == 0 {
                            return self.wsa_error(code);
                        }
                        break;
                    }
                }
            }
        }
        if transferred != 0 {
            let _ = self.memory.write_u32(transferred, total as u32);
        }
        if !send && flags_ptr != 0 {
            let _ = self.memory.write_u32(flags_ptr, 0);
        }
        0
    }

    fn wsa_get_sock_opt(&mut self, args: &[u64]) -> u64 {
        use crate::net::{
            SO_ACCEPTCONN, SO_ERROR, SO_KEEPALIVE, SO_LINGER, SO_RCVBUF, SO_REUSEADDR, SO_SNDBUF,
            SO_TYPE, SOL_SOCKET, TCP_NODELAY,
        };

        let id = arg(args, 0);
        let level = arg(args, 1);
        let optname = arg(args, 2);
        let optval = arg(args, 3);
        let optlen = arg(args, 4);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if optval == 0 || optlen == 0 {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        let provided = self.memory.read_u32(optlen).unwrap_or(4);
        let mut value = 0u32;
        if level == SOL_SOCKET {
            match optname {
                SO_ERROR => {
                    if let Some(socket) = self.net.get_mut(id) {
                        if socket.connect_pending {
                            let _ = socket.complete_connect();
                        }
                    }
                    let mut code = self.net.get(id).map_or(0, |s| s.error);
                    if let Some(HostSocket::Tcp(stream)) =
                        self.net.get_mut(id).and_then(|s| s.host.as_mut())
                    {
                        if let Ok(Some(error)) = stream.take_error() {
                            code = crate::net::wsa_error(&error);
                        }
                    }
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.error = 0;
                    }
                    value = code as u32;
                }
                SO_TYPE => value = self.net.get(id).map_or(0, |s| s.kind),
                SO_ACCEPTCONN => {
                    value = u32::from(self.net.get(id).is_some_and(|s| s.listening));
                }
                SO_LINGER => {
                    let (enabled, seconds) =
                        self.net.get(id).and_then(|s| s.linger).unwrap_or((0, 0));
                    value = u32::from(enabled) | (u32::from(seconds) << 16);
                }
                SO_RCVBUF => value = self.net.get(id).map_or(0, |s| s.rcvbuf),
                SO_SNDBUF => value = self.net.get(id).map_or(0, |s| s.sndbuf),
                SO_REUSEADDR => {
                    value = u32::from(self.net.get(id).is_some_and(|s| s.reuseaddr));
                }
                SO_KEEPALIVE => {
                    value = u32::from(self.net.get(id).is_some_and(|s| s.keepalive));
                }
                _ => {}
            }
        } else if level == u64::from(crate::net::IPPROTO_TCP) && optname == TCP_NODELAY {
            value = u32::from(self.net.get(id).is_some_and(|s| s.nodelay));
        }
        if provided >= 4 {
            let _ = self.memory.write_u32(optval, value);
        }
        let _ = self.memory.write_u32(optlen, 4);
        0
    }

    fn wsa_set_sock_opt(&mut self, args: &[u64]) -> u64 {
        use crate::net::{
            SO_KEEPALIVE, SO_LINGER, SO_RCVBUF, SO_REUSEADDR, SO_SNDBUF, SOL_SOCKET, TCP_NODELAY,
        };

        let id = arg(args, 0);
        let level = arg(args, 1);
        let optname = arg(args, 2);
        let optval = arg(args, 3);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if optval == 0 {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        let value = self.memory.read_u32(optval).unwrap_or(0);
        if level == SOL_SOCKET {
            match optname {
                SO_LINGER => {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.linger = Some(((value & 0xffff) as u16, (value >> 16) as u16));
                    }
                }
                SO_RCVBUF => {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.rcvbuf = value;
                    }
                }
                SO_SNDBUF => {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.sndbuf = value;
                    }
                }
                SO_REUSEADDR => {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.reuseaddr = value != 0;
                    }
                }
                SO_KEEPALIVE => {
                    if let Some(socket) = self.net.get_mut(id) {
                        socket.keepalive = value != 0;
                    }
                }
                _ => {}
            }
        } else if level == u64::from(crate::net::IPPROTO_TCP) && optname == TCP_NODELAY {
            if let Some(socket) = self.net.get_mut(id) {
                socket.nodelay = value != 0;
                if let Some(HostSocket::Tcp(stream)) = socket.host.as_mut() {
                    let _ = stream.set_nodelay(value != 0);
                }
            }
        }
        0
    }

    fn wsa_shutdown(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let how = arg(args, 1) as i32;
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let connected = self
            .net
            .get(id)
            .is_some_and(|s| s.connected || s.peer.is_some());
        if !connected {
            return self.wsa_error(crate::net::WSAENOTCONN);
        }
        if let Some(HostSocket::Tcp(stream)) = self.net.get_mut(id).and_then(|s| s.host.as_mut()) {
            let mode = match how {
                0 => std::net::Shutdown::Read,
                1 => std::net::Shutdown::Write,
                _ => std::net::Shutdown::Both,
            };
            if let Err(e) = stream.shutdown(mode) {
                let code = crate::net::wsa_error(&e);
                if code != crate::net::WSAENOTCONN {
                    return self.wsa_error(code);
                }
            }
        }
        let peer = self.net.get(id).and_then(|s| s.peer);
        if let Some(socket) = self.net.get_mut(id) {
            match how {
                0 => socket.shutdown_read = true,
                1 => socket.shutdown_write = true,
                _ => {
                    socket.shutdown_read = true;
                    socket.shutdown_write = true;
                }
            }
        }
        if how != 0 {
            if let Some(peer) = peer {
                if let Some(other) = self.net.get_mut(peer) {
                    other.peer_closed = true;
                }
                self.refresh_socket_events(peer);
            }
        }
        0
    }

    fn wsa_get_name(&mut self, args: &[u64], peer: bool) -> u64 {
        let id = arg(args, 0);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        let name = arg(args, 1);
        let len = arg(args, 2);
        let socket = self.net.get(id).expect("checked above");
        if peer && !socket.connected {
            return self.wsa_error(crate::net::WSAENOTCONN);
        }
        let addr = if peer {
            socket.peer_addr
        } else {
            socket.local
        }
        .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
        self.write_sockaddr_to_guest(name, len, addr);
        0
    }

    /// Record a completed connect for `WSAEventSelect` (FD_CONNECT).
    fn note_connect_event(&mut self, id: u64) {
        let Some(socket) = self.net.get_mut(id) else {
            return;
        };
        if socket.event == 0 || socket.event_mask & crate::net::FD_CONNECT == 0 {
            return;
        }
        socket.pending_events |= crate::net::FD_CONNECT;
        if socket.error != 0 {
            socket.errors[crate::net::event_index(crate::net::FD_CONNECT)] = socket.error;
        }
        let event = socket.event;
        let _ = self.set_event_handle(event);
    }

    /// Record a Winsock error and return `SOCKET_ERROR`.
    fn wsa_error(&mut self, code: i32) -> u64 {
        self.last_error = code as u32;
        u64::MAX
    }

    /// Poll a socket's host state and signal its WSA event when new
    /// network events are pending.
    fn refresh_socket_events(&mut self, id: u64) {
        let Some(socket) = self.net.get_mut(id) else {
            return;
        };
        let fresh = socket.refresh_events();
        let event = socket.event;
        if fresh != 0 && event != 0 {
            let _ = self.set_event_handle(event);
        }
    }

    /// Whether a guest handle names a signaled event object.
    fn event_signaled(&self, handle: u64) -> bool {
        matches!(
            self.handles.get(handle),
            Some(KernelObject::Event { signaled: true, .. })
        )
    }

    fn read_fd_set(&self, set: u64) -> Vec<u64> {
        if set == 0 {
            return Vec::new();
        }
        let count = self.memory.read_u32(set).unwrap_or(0).min(64);
        let (base, stride) = if self.arch == GuestArch::X64 {
            (8u64, 8u64)
        } else {
            (4, 4)
        };
        let mut ids = Vec::with_capacity(count as usize);
        for i in 0..u64::from(count) {
            let at = set + base + i * stride;
            let value = if stride == 8 {
                self.memory.read_u64(at).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(at).unwrap_or(0))
            };
            ids.push(value);
        }
        ids
    }

    fn write_fd_set(&mut self, set: u64, ids: &[u64]) {
        if set == 0 {
            return;
        }
        let _ = self.memory.write_u32(set, ids.len() as u32);
        let (base, stride) = if self.arch == GuestArch::X64 {
            (8u64, 8u64)
        } else {
            (4, 4)
        };
        for (i, id) in ids.iter().enumerate() {
            let at = set + base + i as u64 * stride;
            if stride == 8 {
                let _ = self.memory.write_u64(at, *id);
            } else {
                let _ = self.memory.write_u32(at, *id as u32);
            }
        }
    }

    /// `WSAWaitForMultipleEvents`: a non-blocking event check that parks the
    /// guest thread (via the scheduler) when nothing is signaled and the
    /// timeout is not zero.
    fn wsa_wait_for_multiple_events(&mut self, args: &[u64]) -> u64 {
        let count = arg(args, 0) as usize;
        let events = arg(args, 1);
        let wait_all = arg(args, 2) != 0;
        let timeout = arg(args, 3) as u32;
        if count == 0 || count > 64 || events == 0 {
            self.last_error = 87; // WSA_INVALID_PARAMETER
            return crate::net::WSA_WAIT_FAILED;
        }
        let width = u64::from(self.arch.bytes());
        let mut handles = Vec::with_capacity(count);
        for i in 0..count {
            let at = events + i as u64 * width;
            let handle = match self.arch {
                GuestArch::X64 => self.memory.read_u64(at),
                GuestArch::X86 => self.memory.read_u32(at).map(u64::from),
            };
            match handle {
                Ok(handle) => handles.push(self.resolve_handle_alias(handle)),
                Err(_) => {
                    self.last_error = 6; // WSA_INVALID_HANDLE
                    return crate::net::WSA_WAIT_FAILED;
                }
            }
        }
        if handles
            .iter()
            .any(|handle| !matches!(self.handles.get(*handle), Some(KernelObject::Event { .. })))
        {
            self.last_error = 6; // WSA_INVALID_HANDLE
            return crate::net::WSA_WAIT_FAILED;
        }
        // Refresh sockets associated with these events through WSAEventSelect.
        for handle in &handles {
            for id in self.net.sockets_for_event(*handle) {
                self.refresh_socket_events(id);
            }
        }
        let signaled: Vec<bool> = handles
            .iter()
            .map(|handle| self.event_signaled(*handle))
            .collect();
        let ready = if wait_all {
            signaled.iter().all(|state| *state)
        } else {
            signaled.iter().any(|state| *state)
        };
        if ready {
            self.last_error = 0;
            if wait_all {
                return crate::net::WSA_WAIT_EVENT_0;
            }
            return signaled.iter().position(|state| *state).unwrap_or(0) as u64;
        }
        if timeout != 0 {
            let tid = self.threads.current_id();
            self.emit_wait_request(tid, handles, wait_all, timeout);
        }
        self.last_error = 0;
        crate::net::WSA_WAIT_TIMEOUT
    }

    /// `WSAEnumNetworkEvents`: report (and clear) the socket's recorded
    /// network events, optionally resetting the associated event object.
    fn wsa_enum_network_events(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let event = arg(args, 1);
        let out = arg(args, 2);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        if event != 0 {
            let _ = self.sync.reset_event(&mut self.handles, event);
        }
        self.refresh_socket_events(id);
        let (mask, errors) = match self.net.get_mut(id) {
            Some(socket) => {
                let mask = socket.pending_events;
                socket.pending_events = 0;
                let errors = socket.errors;
                socket.errors = [0; 10];
                (mask, errors)
            }
            None => (0, [0; 10]),
        };
        if out != 0 {
            let _ = self.memory.write_u32(out, mask);
            for (index, code) in errors.iter().enumerate() {
                let _ = self.memory.write_u32(out + 4 + index as u64 * 4, *code as u32);
            }
        }
        0
    }

    /// `WSAIoctl` basics: `FIONBIO`, `FIONREAD`, `FIOASYNC`; other codes are
    /// accepted and report zero bytes returned.
    fn wsa_ioctl(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let cmd = arg(args, 1) as u32;
        let in_buffer = arg(args, 2);
        let in_size = arg(args, 3);
        let out_buffer = arg(args, 4);
        let bytes_returned = arg(args, 6);
        if !self.net.contains(id) {
            return self.wsa_error(crate::net::WSAENOTSOCK);
        }
        match cmd {
            crate::net::FIONBIO => {
                if in_buffer == 0 || in_size < 4 {
                    return self.wsa_error(crate::net::WSAEFAULT);
                }
                let value = self.memory.read_u32(in_buffer).unwrap_or(0);
                if let Some(socket) = self.net.get_mut(id) {
                    socket.nonblocking = value != 0;
                }
            }
            crate::net::FIONREAD => {
                let available = self
                    .net
                    .get_mut(id)
                    .map_or(0, crate::net::Socket::available_bytes);
                if out_buffer != 0 {
                    let _ = self.memory.write_u32(out_buffer, available);
                }
                if bytes_returned != 0 {
                    let _ = self.memory.write_u32(bytes_returned, 4);
                }
            }
            _ => {
                if bytes_returned != 0 {
                    let _ = self.memory.write_u32(bytes_returned, 0);
                }
            }
        }
        0
    }

    /// Write a NUL-terminated string, truncating to `max` bytes.
    fn write_cstring_truncated(&mut self, at: u64, max: usize, text: &str) {
        if max == 0 {
            return;
        }
        let bytes = text.as_bytes();
        let n = bytes.len().min(max.saturating_sub(1));
        let _ = self.memory.write(at, &bytes[..n]);
        let _ = self.memory.write(at + n as u64, &[0]);
    }

    /// `getnameinfo`: numeric host/service strings with `localhost` for
    /// loopback (the host offers no reverse DNS through `std`).
    fn get_name_info(&mut self, args: &[u64]) -> u64 {
        const NI_NUMERICHOST: u32 = 1;
        const NI_NUMERICSERV: u32 = 2;
        const NI_NAMEREQD: u32 = 8;

        let sa = arg(args, 0);
        let node = arg(args, 2);
        let node_len = arg(args, 3) as usize;
        let service = arg(args, 4);
        let service_len = arg(args, 5) as usize;
        let flags = arg(args, 6) as u32;
        let Some(addr) = self.read_sockaddr_addr(sa) else {
            return 11_002; // EAI_FAMILY
        };
        if node != 0 && node_len > 0 {
            let text = if flags & NI_NUMERICHOST != 0 {
                addr.ip().to_string()
            } else if addr.ip().is_loopback() {
                "localhost".to_string()
            } else {
                addr.ip().to_string()
            };
            self.write_cstring_truncated(node, node_len, &text);
        } else if flags & NI_NAMEREQD != 0 {
            return 11_001; // EAI_NONAME
        }
        if service != 0 && service_len > 0 {
            let text = if flags & NI_NUMERICSERV != 0 {
                addr.port().to_string()
            } else {
                crate::net::service_name(addr.port())
            };
            self.write_cstring_truncated(service, service_len, &text);
        }
        0
    }

    fn get_host_name(&mut self, args: &[u64]) -> u64 {
        let name = arg(args, 0);
        let len = arg(args, 1) as usize;
        if name == 0 || len == 0 {
            return self.wsa_error(crate::net::WSAEFAULT);
        }
        let host = crate::net::host_name();
        let bytes = host.as_bytes();
        let n = bytes.len().min(len.saturating_sub(1));
        let _ = self.memory.write(name, &bytes[..n]);
        let _ = self.memory.write(name + n as u64, &[0]);
        if n + 1 < len {
            let _ = self.memory.write(name + (n as u64 + 1), &vec![0u8; len - n - 1]);
        }
        0
    }

    /// Build a guest `hostent` for `name`/`addresses` (flat IPv4 octets) in
    /// one allocation.  The previous result is released first, matching the
    /// static per-thread buffer Windows reuses.
    fn build_hostent(&mut self, name: &str, addresses: &[u8]) -> u64 {
        let x64 = self.arch == GuestArch::X64;
        let ptr: u64 = if x64 { 8 } else { 4 };
        let count = (addresses.len() / 4) as u64;
        let header = 4 * ptr;
        let name_size = name.len() as u64 + 1;
        let aliases_at = header + name_size;
        let addr_list_at = aliases_at + ptr; // one NULL alias
        let addrs_at = addr_list_at + ptr * (count + 1);
        let total = addrs_at + count * 4;
        if self.net.hostent_buffer != 0 {
            let previous = std::mem::take(&mut self.net.hostent_buffer);
            let _ = self.heap.free(self.heap.default_handle(), previous);
        }
        let base = self.crt_alloc_default(total);
        if base == 0 {
            return 0;
        }
        self.net.hostent_buffer = base;
        let _ = self.memory.write(base, &vec![0u8; total as usize]);
        let _ = self.memory.write(base + header, name.as_bytes());
        self.write_ptr(base, base + header);
        self.write_ptr(base + ptr, base + aliases_at);
        let _ = self.memory.write_u16(base + 2 * ptr, 2); // AF_INET
        let _ = self.memory.write_u16(base + 2 * ptr + 2, 4); // h_length
        self.write_ptr(base + 3 * ptr, base + addr_list_at);
        for i in 0..count {
            self.write_ptr(base + addr_list_at + i * ptr, base + addrs_at + i * 4);
            let start = (i * 4) as usize;
            let mut octets = [0u8; 4];
            if let Some(slice) = addresses.get(start..start + 4) {
                octets.copy_from_slice(slice);
            }
            let _ = self.memory.write(base + addrs_at + i * 4, &octets);
        }
        base
    }

    fn get_host_by_name(&mut self, args: &[u64]) -> u64 {
        let name = match self.read_cstring(arg(args, 0), 256) {
            Ok(name) => name,
            Err(_) => {
                self.last_error = crate::net::WSAEFAULT as u32;
                return 0;
            }
        };
        let resolved = crate::net::resolve_ipv4(&name);
        if resolved.is_empty() {
            self.last_error = 11001; // WSAHOST_NOT_FOUND
            return 0;
        }
        let mut flat = Vec::with_capacity(resolved.len() * 4);
        for ip in &resolved {
            flat.extend_from_slice(&ip.octets());
        }
        self.build_hostent(&name, &flat)
    }

    fn get_host_by_addr(&mut self, args: &[u64]) -> u64 {
        let addr = arg(args, 0);
        let len = arg(args, 1);
        if addr == 0 || len != 4 {
            self.last_error = crate::net::WSAEFAULT as u32;
            return 0;
        }
        let mut octets = [0u8; 4];
        if self.memory.read(addr, &mut octets).is_err() {
            self.last_error = crate::net::WSAEFAULT as u32;
            return 0;
        }
        let ip = std::net::Ipv4Addr::from(octets);
        let name = if ip.is_loopback() {
            "localhost".to_string()
        } else {
            ip.to_string()
        };
        self.build_hostent(&name, &octets)
    }

    /// Build a guest `servent` (`s_name`, `s_aliases`, `s_port` in network
    /// byte order, `s_proto`) in one allocation, releasing the previous
    /// result like the static buffer Windows reuses.
    fn build_servent(&mut self, name: &str, port: u16, proto: &str) -> u64 {
        let ptr: u64 = if self.arch == GuestArch::X64 { 8 } else { 4 };
        let header = ((2 * ptr + 2) + ptr - 1) / ptr * ptr + ptr;
        let aliases_at = header + name.len() as u64 + 1;
        let proto_at = aliases_at + ptr;
        let total = proto_at + proto.len() as u64 + 1;
        if self.net.servent_buffer != 0 {
            let previous = std::mem::take(&mut self.net.servent_buffer);
            let _ = self.heap.free(self.heap.default_handle(), previous);
        }
        let base = self.crt_alloc_default(total);
        if base == 0 {
            return 0;
        }
        self.net.servent_buffer = base;
        let _ = self.memory.write(base, &vec![0u8; total as usize]);
        let _ = self.memory.write(base + header, name.as_bytes());
        self.write_ptr(base, base + header);
        self.write_ptr(base + ptr, base + aliases_at);
        let _ = self.memory.write(base + 2 * ptr, &port.to_be_bytes());
        self.write_ptr(base + header - ptr, base + proto_at);
        let _ = self.memory.write(base + proto_at, proto.as_bytes());
        base
    }

    /// Build a guest `protoent` (`p_name`, `p_aliases`, `p_proto`).
    fn build_protoent(&mut self, name: &str, number: i32) -> u64 {
        let ptr: u64 = if self.arch == GuestArch::X64 { 8 } else { 4 };
        let header = 3 * ptr;
        let aliases_at = header + name.len() as u64 + 1;
        let total = aliases_at + ptr;
        if self.net.protoent_buffer != 0 {
            let previous = std::mem::take(&mut self.net.protoent_buffer);
            let _ = self.heap.free(self.heap.default_handle(), previous);
        }
        let base = self.crt_alloc_default(total);
        if base == 0 {
            return 0;
        }
        self.net.protoent_buffer = base;
        let _ = self.memory.write(base, &vec![0u8; total as usize]);
        let _ = self.memory.write(base + header, name.as_bytes());
        self.write_ptr(base, base + header);
        self.write_ptr(base + ptr, base + aliases_at);
        let _ = self.memory.write_u32(base + 2 * ptr, number as u32);
        base
    }

    /// Resolve the protocol argument of the service lookups: NULL means the
    /// conventional protocol for the port, only `tcp`/`udp` are accepted.
    fn serv_proto_name(&self, proto_ptr: u64, port: u16) -> Option<String> {
        let conventional = if matches!(port, 53 | 69 | 123 | 137 | 138 | 161 | 162) {
            "udp"
        } else {
            "tcp"
        };
        if proto_ptr == 0 {
            return Some(conventional.to_string());
        }
        let text = self.read_cstring(proto_ptr, 32).ok()?;
        let lower = text.to_ascii_lowercase();
        match lower.as_str() {
            "" => Some(conventional.to_string()),
            "tcp" | "udp" => Some(lower),
            _ => None,
        }
    }

    fn get_proto_by_name(&mut self, args: &[u64]) -> u64 {
        let name = match self.read_cstring(arg(args, 0), 128) {
            Ok(name) => name,
            Err(_) => {
                self.last_error = crate::net::WSAEFAULT as u32;
                return 0;
            }
        };
        match crate::net::protocol_number(&name) {
            Some(number) => {
                let canonical = crate::net::protocol_name(number).unwrap_or(&name);
                self.build_protoent(canonical, number)
            }
            None => {
                self.last_error = 11004; // WSANO_DATA
                0
            }
        }
    }

    fn get_serv_by_name(&mut self, args: &[u64]) -> u64 {
        let name = match self.read_cstring(arg(args, 0), 128) {
            Ok(name) => name,
            Err(_) => {
                self.last_error = crate::net::WSAEFAULT as u32;
                return 0;
            }
        };
        let Some(port) = crate::net::service_port(&name) else {
            self.last_error = 11004; // WSANO_DATA
            return 0;
        };
        let Some(proto) = self.serv_proto_name(arg(args, 1), port) else {
            self.last_error = 11004; // WSANO_DATA
            return 0;
        };
        let canonical = crate::net::service_name(port);
        self.build_servent(&canonical, port, &proto)
    }

    fn get_serv_by_port(&mut self, args: &[u64]) -> u64 {
        // The port argument arrives in network byte order.
        let port = u16::from_be(arg(args, 0) as u16);
        if !crate::net::service_is_known(port) {
            self.last_error = 11004; // WSANO_DATA
            return 0;
        }
        let Some(proto) = self.serv_proto_name(arg(args, 1), port) else {
            self.last_error = 11004; // WSANO_DATA
            return 0;
        };
        let name = crate::net::service_name(port);
        self.build_servent(&name, port, &proto)
    }

    fn inet_addr(&mut self, args: &[u64]) -> u64 {
        let text = self.read_cstring(arg(args, 0), 64).unwrap_or_default();
        match crate::net::parse_in_addr(&text) {
            Some(value) => u64::from(value),
            None => u64::from(u32::MAX), // INADDR_NONE
        }
    }

    fn inet_ntoa(&mut self, args: &[u64]) -> u64 {
        let value = arg(args, 0) as u32;
        if self.net.ntoa_buffer == 0 {
            let buffer = self.crt_alloc_default(32);
            if buffer == 0 {
                return 0;
            }
            self.net.ntoa_buffer = buffer;
        }
        let text = crate::net::format_in_addr(value);
        let bytes = text.into_bytes();
        let buffer = self.net.ntoa_buffer;
        let _ = self.memory.write(buffer, &bytes);
        let _ = self.memory.write(buffer + bytes.len() as u64, &[0]);
        buffer
    }

    /// `GetAddrInfoExW` synchronous basics: wide names are resolved through
    /// the ANSI path; an overlapped request reports `ERROR_IO_PENDING`.
    fn get_addr_info_ex_w(&mut self, args: &[u64]) -> u64 {
        let name_ptr = arg(args, 0);
        let service_ptr = arg(args, 1);
        let hints = arg(args, 4);
        let out = arg(args, 5);
        let overlapped = arg(args, 7);
        let name_handle = arg(args, 9);
        if out == 0 {
            return 11_000; // EAI_FAIL
        }
        if overlapped != 0 {
            if name_handle != 0 {
                self.write_ptr(name_handle, 0);
            }
            return 997; // ERROR_IO_PENDING
        }
        let name = if name_ptr != 0 {
            self.read_guest_wstring(name_ptr).unwrap_or_default()
        } else {
            String::new()
        };
        let service = if service_ptr != 0 {
            self.read_guest_wstring(service_ptr).unwrap_or_default()
        } else {
            String::new()
        };
        self.resolve_addr_info(&name, &service, hints, out)
    }

    fn co_create_guid(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr != 0 {
            // Deterministic but distinct-per-call GUID bytes.
            let seed = self.next_proc_address ^ (ptr.rotate_left(17));
            let mut bytes = [0u8; 16];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = (seed >> ((i % 8) * 8)) as u8 ^ (i as u8).wrapping_mul(0x5b);
            }
            bytes[7] = (bytes[7] & 0x0f) | 0x40; // version 4
            bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant
            let _ = self.memory.write(ptr, &bytes);
        }
        0
    }

    fn string_from_guid2(&mut self, args: &[u64]) -> u64 {
        let guid = arg(args, 0);
        let out = arg(args, 1);
        let cch = arg(args, 2) as usize;
        let mut data = [0u8; 16];
        if guid != 0 {
            let _ = self.memory.read(guid, &mut data);
        }
        let d1 = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let d2 = u16::from_le_bytes([data[4], data[5]]);
        let d3 = u16::from_le_bytes([data[6], data[7]]);
        let text = format!(
            "{{{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15]
        );
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        if out != 0 && cch >= units.len() {
            for (i, unit) in units.iter().enumerate() {
                let _ = self.memory.write_u16(out + i as u64 * 2, *unit);
            }
        }
        units.len() as u64
    }

    fn sys_alloc_string_len(&mut self, args: &[u64]) -> u64 {
        let src = arg(args, 0);
        let chars = arg(args, 1);
        let bytes = chars.saturating_mul(2);
        // BSTR: 4-byte length prefix, UTF-16 data, trailing NUL.
        let block = self.crt_alloc_default(bytes + 6);
        if block == 0 {
            return 0;
        }
        let _ = self.memory.write_u32(block, bytes as u32);
        for i in 0..chars {
            let unit = if src != 0 {
                self.memory.read_u16(src + i * 2).unwrap_or(0)
            } else {
                0
            };
            let _ = self.memory.write_u16(block + 4 + i * 2, unit);
        }
        let _ = self.memory.write_u16(block + 4 + bytes, 0);
        block + 4
    }

    pub(crate) fn iid_from_string(&mut self, args: &[u64]) -> u64 {
        let text = arg(args, 0);
        let out = arg(args, 1);
        if text == 0 || out == 0 {
            return 0x8007_0057; // E_INVALIDARG
        }
        let mut s = String::new();
        for i in 0..64 {
            let unit = self.memory.read_u16(text + i * 2).unwrap_or(0);
            if unit == 0 {
                break;
            }
            s.push(char::from_u32(u32::from(unit)).unwrap_or('?'));
        }
        let hex: String = s.chars().filter(char::is_ascii_hexdigit).collect();
        if hex.len() != 32 {
            return 0x8007_0057;
        }
        let byte = |at: usize| u8::from_str_radix(&hex[at * 2..at * 2 + 2], 16).unwrap_or(0);
        let d1 = u32::from_str_radix(&hex[0..8], 16).unwrap_or(0);
        let d2 = u16::from_str_radix(&hex[8..12], 16).unwrap_or(0);
        let d3 = u16::from_str_radix(&hex[12..16], 16).unwrap_or(0);
        let mut data = [0u8; 16];
        data[..4].copy_from_slice(&d1.to_le_bytes());
        data[4..6].copy_from_slice(&d2.to_le_bytes());
        data[6..8].copy_from_slice(&d3.to_le_bytes());
        for i in 8..16 {
            data[i] = byte(i);
        }
        let _ = self.memory.write(out, &data);
        0
    }

    /// Write a UTF-16 string plus NUL into guest memory, truncating to `cch`.
    fn write_wide(&mut self, at: u64, text: &str, cch: u64) {
        if at == 0 || cch == 0 {
            return;
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        let count = (units.len() as u64).min(cch - 1);
        for (i, unit) in units.iter().take(count as usize).enumerate() {
            let _ = self.memory.write_u16(at + i as u64 * 2, *unit);
        }
        let _ = self.memory.write_u16(at + count * 2, 0);
    }

    /// Every known folder maps to the sandbox root (`C:\`), which is the
    /// only directory the guest can rely on.
    fn sh_get_folder_path(&mut self, args: &[u64]) -> u64 {
        let path = arg(args, 4);
        self.write_wide(path, "C:\\", 260);
        0
    }

    fn sh_get_known_folder_path(&mut self, args: &[u64]) -> u64 {
        let out = arg(args, 3);
        if out != 0 {
            let units: Vec<u16> = "C:\\".encode_utf16().chain(std::iter::once(0)).collect();
            let block = self.crt_alloc_default(units.len() as u64 * 2);
            if block != 0 {
                for (i, unit) in units.iter().enumerate() {
                    let _ = self.memory.write_u16(block + i as u64 * 2, *unit);
                }
                if self.arch == GuestArch::X64 {
                    let _ = self.memory.write_u64(out, block);
                } else {
                    let _ = self.memory.write_u32(out, block as u32);
                }
            }
        }
        0
    }

    fn crypt_acquire_context(&mut self, args: &[u64]) -> u64 {
        let out = arg(args, 0);
        if out == 0 {
            return 0;
        }
        let id = self.next_crypto;
        self.next_crypto += 1;
        self.crypto_providers.insert(id, 0);
        if self.arch == GuestArch::X64 {
            let _ = self.memory.write_u64(out, id);
        } else {
            let _ = self.memory.write_u32(out, id as u32);
        }
        1
    }

    fn crypt_gen_random(&mut self, args: &[u64]) -> u64 {
        let len = arg(args, 1);
        let buffer = arg(args, 2);
        if buffer == 0 {
            return 0;
        }
        // Deterministic xorshift stream: callers need distinct bytes, not
        // cryptographic entropy.
        let mut state = buffer ^ (len << 17) ^ 0x9E37_79B9_7F4A_7C15;
        for i in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let _ = self.memory.write_u8(buffer + i, state as u8);
        }
        1
    }

    fn crypt_create_hash(&mut self, args: &[u64]) -> u64 {
        let algid = arg(args, 1) as u32;
        let out = arg(args, 4);
        if out == 0 {
            return 0;
        }
        let id = self.next_crypto;
        self.next_crypto += 1;
        self.crypto_hashes.insert(id, (algid, Vec::new()));
        if self.arch == GuestArch::X64 {
            let _ = self.memory.write_u64(out, id);
        } else {
            let _ = self.memory.write_u32(out, id as u32);
        }
        1
    }

    fn crypt_hash_data(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let data = arg(args, 1);
        let len = arg(args, 2);
        if !self.crypto_hashes.contains_key(&id) {
            return 0;
        }
        let mut bytes = vec![0u8; len.min(1 << 24) as usize];
        if self.memory.read(data, &mut bytes).is_err() {
            return 0;
        }
        if let Some((_, buffer)) = self.crypto_hashes.get_mut(&id) {
            buffer.extend_from_slice(&bytes);
        }
        1
    }

    fn crypt_get_hash_param(&mut self, args: &[u64]) -> u64 {
        let id = arg(args, 0);
        let param = arg(args, 1) as u32;
        let out = arg(args, 2);
        let out_len = arg(args, 3);
        let Some((algid, data)) = self
            .crypto_hashes
            .get(&id)
            .map(|(algid, data)| (*algid, data.clone()))
        else {
            return 0;
        };
        if param == 4 {
            // HP_HASHSIZE
            let size = crypto_digest_size(algid);
            if size == 0 {
                self.last_error = 50; // ERROR_NOT_SUPPORTED
                return 0;
            }
            if out_len != 0 {
                let _ = self.memory.write_u32(out_len, size as u32);
            }
            if out != 0 {
                let _ = self.memory.write_u32(out, size as u32);
            }
            return 1;
        }
        if param != 2 {
            // Only HP_HASHVAL is modelled.
            self.last_error = 87; // ERROR_INVALID_PARAMETER
            return 0;
        }
        let Some(digest) = crypto_digest(algid, &data) else {
            self.last_error = 50; // ERROR_NOT_SUPPORTED
            return 0;
        };
        if out_len != 0 {
            let _ = self.memory.write_u32(out_len, digest.len() as u32);
        }
        if out != 0 {
            let _ = self.memory.write(out, &digest);
        }
        1
    }

    /// SAFEARRAY descriptor offsets: (cDims, cbElements, pvData, rgsabound).
    fn safe_array_offsets(&self) -> (u64, u64, u64, u64) {
        if self.arch == GuestArch::X64 {
            (0, 4, 16, 24)
        } else {
            (0, 4, 12, 16)
        }
    }

    fn safe_array_element_size(vt: u64) -> u64 {
        match vt as u16 {
            1 | 17 => 1,    // VT_UI1
            2 | 11 => 2,    // VT_I2, VT_BOOL
            3 | 4 | 19 => 4, // VT_I4, VT_R4, VT_UI4
            5 | 6 | 7 => 8,  // VT_R8, VT_CY, VT_DATE
            _ => 4,
        }
    }

    fn safe_array_create(&mut self, args: &[u64]) -> u64 {
        let vt = arg(args, 0);
        let dims = arg(args, 1).min(8);
        let bounds = arg(args, 2);
        if dims == 0 {
            return 0;
        }
        let element = Self::safe_array_element_size(vt);
        let (_, _, data_off, bound_off) = self.safe_array_offsets();
        let descriptor_size = bound_off + dims * 8;
        let descriptor = self.crt_alloc_default(descriptor_size);
        if descriptor == 0 {
            return 0;
        }
        let mut total = 1u64;
        for i in 0..dims {
            let count = u64::from(self.memory.read_u32(bounds + i * 8).unwrap_or(1).max(1));
            total = total.saturating_mul(count);
        }
        let data = self.crt_alloc_default(total.saturating_mul(element));
        let _ = self
            .memory
            .write(descriptor, &vec![0u8; descriptor_size as usize]);
        let _ = self.memory.write_u16(descriptor, dims as u16);
        let _ = self.memory.write_u32(descriptor + 4, element as u32);
        if self.arch == GuestArch::X64 {
            let _ = self.memory.write_u64(descriptor + data_off, data);
        } else {
            let _ = self.memory.write_u32(descriptor + data_off, data as u32);
        }
        for i in 0..dims {
            let count = self.memory.read_u32(bounds + i * 8).unwrap_or(1);
            let lower = self.memory.read_u32(bounds + i * 8 + 4).unwrap_or(0);
            let _ = self.memory.write_u32(descriptor + bound_off + i * 8, count);
            let _ = self
                .memory
                .write_u32(descriptor + bound_off + i * 8 + 4, lower);
        }
        descriptor
    }

    fn safe_array_destroy(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        if descriptor == 0 {
            return 0;
        }
        let (_, _, data_off, _) = self.safe_array_offsets();
        let data = if self.arch == GuestArch::X64 {
            self.memory.read_u64(descriptor + data_off).unwrap_or(0)
        } else {
            u64::from(self.memory.read_u32(descriptor + data_off).unwrap_or(0))
        };
        if data != 0 {
            let _ = self.heap.free(self.heap.default_handle(), data);
        }
        let _ = self.heap.free(self.heap.default_handle(), descriptor);
        0
    }

    fn safe_array_get_dim(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        if descriptor == 0 {
            return 0;
        }
        u64::from(self.memory.read_u16(descriptor).unwrap_or(0))
    }

    fn safe_array_bound(&mut self, args: &[u64], upper: bool) -> u64 {
        let descriptor = arg(args, 0);
        let dimension = arg(args, 1);
        let out = arg(args, 2);
        if descriptor == 0 || dimension == 0 {
            return 0x8007_0057; // E_INVALIDARG
        }
        let (_, _, _, bound_off) = self.safe_array_offsets();
        let at = descriptor + bound_off + (dimension - 1) * 8;
        let count = self.memory.read_u32(at).unwrap_or(0);
        let lower = self.memory.read_u32(at + 4).unwrap_or(0) as i32;
        let value = if upper {
            lower.wrapping_add(count as i32 - 1)
        } else {
            lower
        };
        if out != 0 {
            let _ = self.memory.write_u32(out, value as u32);
        }
        0
    }

    fn safe_array_ptr_of_index(&mut self, args: &[u64], put: bool) -> u64 {
        let descriptor = arg(args, 0);
        let indices = arg(args, 1);
        let data = arg(args, 2);
        if descriptor == 0 || indices == 0 {
            return 0x8007_0057;
        }
        let (_, _, data_off, bound_off) = self.safe_array_offsets();
        let dims = u64::from(self.memory.read_u16(descriptor).unwrap_or(0));
        let element = u64::from(self.memory.read_u32(descriptor + 4).unwrap_or(4));
        let base = if self.arch == GuestArch::X64 {
            self.memory.read_u64(descriptor + data_off).unwrap_or(0)
        } else {
            u64::from(self.memory.read_u32(descriptor + data_off).unwrap_or(0))
        };
        let mut offset = 0u64;
        let mut stride = 1u64;
        for i in (0..dims).rev() {
            let at = descriptor + bound_off + i * 8;
            let count = u64::from(self.memory.read_u32(at).unwrap_or(1));
            let lower = self.memory.read_u32(at + 4).unwrap_or(0) as i32;
            let index = self.memory.read_u32(indices + i * 4).unwrap_or(0) as i32;
            let relative = index.wrapping_sub(lower);
            if relative < 0 || relative as u64 >= count {
                return 0x8007_0057; // index out of bounds
            }
            offset = offset.wrapping_add(relative as u64 * stride);
            stride = stride.saturating_mul(count.max(1));
        }
        let address = base + offset * element;
        if put {
            let mut bytes = vec![0u8; element as usize];
            if self.memory.read(data, &mut bytes).is_ok() {
                let _ = self.memory.write(address, &bytes);
            }
        } else if data != 0 {
            if self.arch == GuestArch::X64 {
                let _ = self.memory.write_u64(data, address);
            } else {
                let _ = self.memory.write_u32(data, address as u32);
            }
        }
        0
    }

    /// Complete synthetic `VS_VERSIONINFO` block (fixed info, translation
    /// array and string table); see [`crate::version`].
    fn version_block() -> Vec<u8> {
        crate::version::build_version_info()
    }

    /// `GetFileVersionInfoSizeExW(filename, reserved, flags, &size)`.
    fn get_file_version_info_size_ex(&mut self, args: &[u64]) -> u64 {
        self.get_file_version_info_size(&[arg(args, 0), arg(args, 3)])
    }

    /// `GetFileVersionInfoExW(filename, reserved, flags, buf, size)`.
    fn get_file_version_info_ex(&mut self, args: &[u64]) -> u64 {
        self.get_file_version_info(&[arg(args, 0), 0, arg(args, 4), arg(args, 3)])
    }

    fn get_file_version_info_size(&mut self, args: &[u64]) -> u64 {
        let handle_out = arg(args, 1);
        if handle_out != 0 {
            let _ = self.memory.write_u32(handle_out, 0);
        }
        Self::version_block().len() as u64
    }

    fn get_file_version_info(&mut self, args: &[u64]) -> u64 {
        let len = arg(args, 2);
        let out = arg(args, 3);
        let block = Self::version_block();
        if out == 0 || len < block.len() as u64 {
            return 0;
        }
        let _ = self.memory.write(out, &block);
        1
    }

    fn ver_query_value(&mut self, args: &[u64], wide: bool) -> u64 {
        let block = arg(args, 0);
        let sub = arg(args, 1);
        let out = arg(args, 2);
        let len = arg(args, 3);
        if block == 0 {
            if out != 0 {
                let _ = self.write_pointer(out, 0);
            }
            if len != 0 {
                let _ = self.memory.write_u32(len, 0);
            }
            return 0;
        }
        let sub_block = if sub == 0 {
            String::new()
        } else {
            match self.read_guest_string(sub, wide) {
                Ok(text) => text,
                Err(_) => {
                    if out != 0 {
                        let _ = self.write_pointer(out, 0);
                    }
                    if len != 0 {
                        let _ = self.memory.write_u32(len, 0);
                    }
                    return 0;
                }
            }
        };
        match crate::version::query(&self.memory, block, &sub_block) {
            Some((address, length)) => {
                if out != 0 {
                    let _ = self.write_pointer(out, address);
                }
                if len != 0 {
                    let _ = self.memory.write_u32(len, length as u32);
                }
                1
            }
            None => {
                if out != 0 {
                    let _ = self.write_pointer(out, 0);
                }
                if len != 0 {
                    let _ = self.memory.write_u32(len, 0);
                }
                0
            }
        }
    }

    fn hid_get_attributes(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 1);
        if ptr != 0 {
            let _ = self.memory.write_u32(ptr, 12);
            let _ = self.memory.write_u16(ptr + 4, 0x1234);
            let _ = self.memory.write_u16(ptr + 6, 0x5678);
            let _ = self.memory.write_u16(ptr + 8, 0x0100);
        }
        1
    }

    fn hid_get_guid(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr != 0 {
            // {4D1E55B2-F16F-11CF-88CB-001111000030}
            let _ = self.memory.write(
                ptr,
                &[
                    0xb2, 0x55, 0x1e, 0x4d, 0x6f, 0xf1, 0xcf, 0x11, 0x88, 0xcb, 0x00, 0x11,
                    0x11, 0x00, 0x00, 0x30,
                ],
            );
        }
        0
    }

    fn hid_get_string(&mut self, args: &[u64], text: &str) -> u64 {
        let buffer = arg(args, 1);
        let cch = arg(args, 2) / 2;
        self.write_wide(buffer, text, cch);
        1
    }

    fn hid_get_preparsed_data(&mut self, args: &[u64]) -> u64 {
        let out = arg(args, 1);
        let block = self.crt_alloc_default(0x100);
        if out != 0 {
            if self.arch == GuestArch::X64 {
                let _ = self.memory.write_u64(out, block);
            } else {
                let _ = self.memory.write_u32(out, block as u32);
            }
        }
        1
    }

    fn hid_free_preparsed_data(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr != 0 {
            let _ = self.heap.free(self.heap.default_handle(), ptr);
        }
        1
    }

    fn hid_get_caps(&mut self, args: &[u64]) -> u64 {
        let caps = arg(args, 1);
        if caps != 0 {
            let _ = self.memory.write(caps, &vec![0u8; 64]);
            let _ = self.memory.write_u16(caps, 6); // Usage: Keyboard
            let _ = self.memory.write_u16(caps + 2, 1); // UsagePage: Generic Desktop
            let _ = self.memory.write_u16(caps + 4, 8); // InputReportByteLength
            let _ = self.memory.write_u16(caps + 6, 8); // OutputReportByteLength
        }
        0x0011_0000 // HIDP_STATUS_SUCCESS
    }

    fn hid_zero_count(&mut self, args: &[u64]) -> u64 {
        let count = arg(args, 2);
        if count != 0 {
            let _ = self.memory.write_u16(count, 0);
        }
        0x0011_0000
    }

    /// `ImmGetCompositionStringW(hIMC, dwIndex, lpBuf, dwBufLen)`: with a
    /// null buffer returns the required byte size; otherwise copies the
    /// stored composition/result string and returns the byte count.
    fn imm_get_composition_string(&mut self, args: &[u64]) -> u64 {
        let context = arg(args, 0);
        let index = arg(args, 1) as u32;
        let buffer = arg(args, 2);
        let capacity = arg(args, 3) as usize;
        let units = match index {
            0x0008 | 0x0002 => self.user32.ime_composition(context, false),
            0x0200 | 0x0400 => self.user32.ime_composition(context, true),
            _ => return 0,
        };
        let needed = units.len() * 2;
        if buffer == 0 {
            return needed as u64;
        }
        let written = (capacity / 2).min(units.len());
        for (index, unit) in units.iter().take(written).enumerate() {
            let _ = self.memory.write_u16(buffer + index as u64 * 2, *unit);
        }
        (written * 2) as u64
    }

    /// `ImmSetCompositionStringW(hIMC, dwIndex, lpComp, dwCompLen, ...)`.
    fn imm_set_composition_string(&mut self, args: &[u64]) -> u64 {
        let context = arg(args, 0);
        let index = arg(args, 1);
        let source = arg(args, 2);
        let byte_len = arg(args, 3) as usize;
        let units: Vec<u16> = if source == 0 {
            Vec::new()
        } else {
            (0..byte_len / 2)
                .map(|i| self.memory.read_u16(source + i as u64 * 2).unwrap_or(0))
                .collect()
        };
        u64::from(self.user32.ime_set_composition(context, index, &units))
    }

    /// `ImmNotifyIME(hIMC, dwAction, dwIndex, dwValue)`: NI_COMPOSITIONSTR
    /// (1) with ISC_COMMITSTR (3) commits the composition string.
    fn imm_notify_ime(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) == 1 && arg(args, 2) == 3 {
            self.user32.ime_commit(arg(args, 0));
        }
        1
    }

    fn imm_get_conversion_status(&mut self, args: &[u64]) -> u64 {
        let conversion = arg(args, 1);
        let sentence = arg(args, 2);
        if conversion != 0 {
            let _ = self.memory.write_u32(conversion, 0);
        }
        if sentence != 0 {
            let _ = self.memory.write_u32(sentence, 0);
        }
        1
    }

    /// `ImmGetIMEFileNameA(hkl, lpStr, uBufLen)`: the inert IME has no
    /// backing file, so an empty string is written and 0 is returned.
    fn imm_get_ime_file_name(&mut self, args: &[u64]) -> u64 {
        let buffer = arg(args, 1);
        let capacity = arg(args, 2);
        if buffer != 0 && capacity > 0 {
            let _ = self.memory.write_u8(buffer, 0);
        }
        0
    }

    /// `VariantChangeType(pvarDest, pvarSrc, wFlags, vt)`: real conversions
    /// between the numeric, boolean, BSTR and string types (see
    /// [`crate::ole`]); the destination is cleared first and left
    /// `VT_EMPTY` on a conversion error.
    fn variant_change_type(&mut self, args: &[u64]) -> u64 {
        self.variant_change_type_convert(args)
    }

    fn write_ptr(&mut self, at: u64, value: u64) {
        if self.arch == GuestArch::X64 {
            let _ = self.memory.write_u64(at, value);
        } else {
            let _ = self.memory.write_u32(at, value as u32);
        }
    }

    fn get_addr_info(&mut self, args: &[u64]) -> u64 {
        let node = arg(args, 0);
        let service = arg(args, 1);
        let hints = arg(args, 2);
        let out = arg(args, 3);
        let host = if node != 0 {
            self.read_cstring(node, 256).unwrap_or_default()
        } else {
            String::new()
        };
        let service = if service != 0 {
            self.read_cstring(service, 32).unwrap_or_default()
        } else {
            String::new()
        };
        self.resolve_addr_info(&host, &service, hints, out)
    }

    /// Shared `getaddrinfo`/`GetAddrInfoExW` resolution and ADDRINFO chain
    /// construction.
    fn resolve_addr_info(&mut self, host: &str, service: &str, hints: u64, out: u64) -> u64 {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

        use crate::net::{AF_INET, AF_INET6, IPPROTO_TCP, IPPROTO_UDP, SOCK_DGRAM, SOCK_STREAM};

        if out == 0 {
            return 11_000; // EAI_FAIL
        }
        let port = if service.is_empty() {
            0
        } else {
            crate::net::service_port(service).unwrap_or(0)
        };
        let hint_flags = if hints != 0 {
            self.memory.read_u32(hints).unwrap_or(0)
        } else {
            0
        };
        let hint_family = if hints != 0 {
            self.memory.read_u32(hints + 4).unwrap_or(0)
        } else {
            0
        };
        let hint_socktype = if hints != 0 {
            self.memory.read_u32(hints + 8).unwrap_or(0)
        } else {
            0
        };
        let hint_protocol = if hints != 0 {
            self.memory.read_u32(hints + 12).unwrap_or(0)
        } else {
            0
        };
        let passive = hint_flags & 1 != 0; // AI_PASSIVE
        let numeric = hint_flags & 4 != 0; // AI_NUMERICHOST
        let wants_v6 = hint_family == u32::from(AF_INET6);
        let mut addresses: Vec<SocketAddr> = Vec::new();
        if host.is_empty() {
            if passive {
                addresses.push(if wants_v6 {
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port)
                } else {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
                });
            } else {
                addresses.push(if wants_v6 {
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)
                } else {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
                });
            }
        } else if host.eq_ignore_ascii_case("localhost") {
            addresses.push(if wants_v6 {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)
            } else {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
            });
        } else if let Some(octets) = parse_ipv4(host) {
            addresses.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port));
        } else if let Ok(ip) = host.parse::<Ipv6Addr>() {
            addresses.push(SocketAddr::new(IpAddr::V6(ip), port));
        } else if !numeric {
            // Real host resolution through the host resolver (DNS and the
            // hosts file).
            for address in crate::net::resolve_all(host, port) {
                let family = match address {
                    SocketAddr::V4(_) => u32::from(AF_INET),
                    SocketAddr::V6(_) => u32::from(AF_INET6),
                };
                if hint_family == 0 || family == hint_family {
                    addresses.push(address);
                }
            }
        }
        if addresses.is_empty() {
            self.write_ptr(out, 0);
            return 11_001; // EAI_NONAME
        }
        let socktype = if hint_socktype != 0 {
            hint_socktype
        } else if hint_protocol == u32::from(IPPROTO_UDP) {
            SOCK_DGRAM
        } else {
            SOCK_STREAM
        };
        let protocol = if hint_protocol != 0 {
            hint_protocol
        } else if socktype == SOCK_DGRAM {
            IPPROTO_UDP
        } else {
            IPPROTO_TCP
        };
        let x64 = self.arch == GuestArch::X64;
        let info_size: u64 = if x64 { 48 } else { 32 };
        let mut head = 0u64;
        let mut previous = 0u64;
        for address in &addresses {
            let image = crate::net::encode_sockaddr(*address);
            let total = info_size + image.len() as u64;
            let base = self.crt_alloc_default(total);
            if base == 0 {
                break;
            }
            let addr = base + info_size;
            let _ = self.memory.write(base, &vec![0u8; total as usize]);
            let _ = self.memory.write_u32(base, hint_flags);
            let family = match address {
                SocketAddr::V4(_) => u32::from(AF_INET),
                SocketAddr::V6(_) => u32::from(AF_INET6),
            };
            let _ = self.memory.write_u32(base + 4, family);
            let _ = self.memory.write_u32(base + 8, socktype);
            let _ = self.memory.write_u32(base + 12, protocol);
            if x64 {
                let _ = self.memory.write_u64(base + 16, image.len() as u64);
                let _ = self.memory.write_u64(base + 32, addr);
            } else {
                let _ = self.memory.write_u32(base + 16, image.len() as u32);
                let _ = self.memory.write_u32(base + 24, addr as u32);
            }
            let _ = self.memory.write(addr, &image);
            if head == 0 {
                head = base;
            }
            if previous != 0 {
                if x64 {
                    let _ = self.memory.write_u64(previous + 40, base); // ai_next
                } else {
                    let _ = self.memory.write_u32(previous + 28, base as u32);
                }
            }
            previous = base;
        }
        if head == 0 {
            return 11_002; // EAI_MEMORY
        }
        self.write_ptr(out, head);
        0
    }

    fn free_addr_info(&mut self, args: &[u64]) -> u64 {
        let mut node = arg(args, 0);
        let x64 = self.arch == GuestArch::X64;
        let mut guard = 0;
        while node != 0 && guard < 64 {
            let next = if x64 {
                self.memory.read_u64(node + 40).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(node + 28).unwrap_or(0))
            };
            let _ = self.heap.free(self.heap.default_handle(), node);
            node = next;
            guard += 1;
        }
        0
    }

    fn sys_alloc_string(&mut self, args: &[u64]) -> u64 {
        let src = arg(args, 0);
        if src == 0 {
            return self.sys_alloc_string_len(&[0, 0]);
        }
        let mut len = 0u64;
        while len < 0x1_0000 {
            if self.memory.read_u16(src + len * 2).unwrap_or(0) == 0 {
                break;
            }
            len += 1;
        }
        self.sys_alloc_string_len(&[src, len])
    }

    fn condvar_init(&mut self, args: &[u64]) -> u64 {
        let cv = arg(args, 0);
        if cv != 0 {
            self.slist_write(cv, 0);
        }
        0
    }

    fn condvar_wake(&mut self, args: &[u64]) -> u64 {
        let cv = arg(args, 0);
        if cv != 0 {
            let value = self.slist_read(cv);
            self.slist_write(cv, value.wrapping_add(1));
        }
        0
    }

    /// Wait on a condition variable. Blocking is not modelled: the lock is
    /// released and immediately reacquired, and the call reports success.
    fn sleep_condition_variable_cs(&mut self, args: &[u64]) -> u64 {
        let cs = arg(args, 1);
        self.leave_critical_section(cs);
        let _ = self.enter_critical_section(cs, false);
        1
    }

    fn sleep_condition_variable_srw(&mut self, args: &[u64]) -> u64 {
        let lock = arg(args, 1);
        let shared = arg(args, 3) & 1 != 0;
        if lock != 0 {
            let value = self.slist_read(lock);
            if shared {
                self.slist_write(lock, value.saturating_sub(2));
                let value = self.slist_read(lock);
                self.slist_write(lock, value.wrapping_add(2));
            } else {
                self.slist_write(lock, value & !1);
                let value = self.slist_read(lock);
                self.slist_write(lock, value | 1);
            }
        }
        1
    }

    fn create_mutex(&mut self, args: &[u64]) -> u64 {
        self.create_mutex_inner(args, false)
    }

    fn create_mutex_w(&mut self, args: &[u64]) -> u64 {
        self.create_mutex_inner(args, true)
    }

    fn create_mutex_inner(&mut self, args: &[u64], wide: bool) -> u64 {
        let initial_owner = arg(args, 1) != 0;
        let name = if wide {
            self.optional_name_wide(arg(args, 2))
        } else {
            self.optional_name(arg(args, 2))
        };
        if let Some(handle) = self.reuse_named(&name) {
            self.last_error = ERROR_ALREADY_EXISTS;
            return handle;
        }
        let tid = self.threads.current_id();
        let handle = self.handles.insert(KernelObject::Mutex {
            owner: if initial_owner { tid } else { 0 },
            depth: u32::from(initial_owner),
        });
        self.remember_name(name, handle);
        self.last_error = 0;
        handle
    }

    /// `CreateSemaphoreA(lpAttributes, lInitialCount, lMaximumCount, lpName)`.
    fn create_semaphore(&mut self, args: &[u64]) -> u64 {
        self.create_semaphore_inner(args, false)
    }

    fn create_semaphore_w(&mut self, args: &[u64]) -> u64 {
        self.create_semaphore_inner(args, true)
    }

    fn create_semaphore_inner(&mut self, args: &[u64], wide: bool) -> u64 {
        let count = arg(args, 1) as i32; // lInitialCount
        let limit = arg(args, 2) as i32; // lMaximumCount
        let name = if wide {
            self.optional_name_wide(arg(args, 3))
        } else {
            self.optional_name(arg(args, 3))
        }; // lpName
        if let Some(handle) = self.reuse_named(&name) {
            self.last_error = ERROR_ALREADY_EXISTS;
            return handle;
        }
        if count < 0 || limit <= 0 || count > limit {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let handle = self
            .handles
            .insert(KernelObject::Semaphore { count, limit });
        self.remember_name(name, handle);
        self.last_error = 0;
        handle
    }

    /// `ReleaseMutex`.
    fn release_mutex(&mut self, args: &[u64]) -> u64 {
        let h = arg(args, 0);
        let tid = self.threads.current_id();
        let ok = self.sync.release_mutex(&mut self.handles, h, tid);
        if ok {
            self.signal_object(h, "mutex");
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
        }
        u64::from(ok)
    }

    /// `ReleaseSemaphore(hSemaphore, lReleaseCount, lpPreviousCount)`.
    fn release_semaphore(&mut self, args: &[u64]) -> u64 {
        let h = arg(args, 0);
        let release_count = arg(args, 1) as i32; // lReleaseCount
        let previous_ptr = arg(args, 2); // lpPreviousCount
        let previous = self.handles.get(h).and_then(|obj| {
            if let KernelObject::Semaphore { count, .. } = obj {
                Some(*count)
            } else {
                None
            }
        });
        // lReleaseCount must be positive.
        if release_count < 1
            || !self
                .sync
                .release_semaphore_n(&mut self.handles, h, release_count)
        {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        if previous_ptr != 0 {
            if let Some(count) = previous {
                let _ = self.memory.write_u32(previous_ptr, count as u32);
            }
        }
        self.signal_object(h, "semaphore");
        self.last_error = 0;
        1
    }

    /// `CreateThread(lpThreadAttributes, dwStackSize, lpStartAddress,
    /// lpParameter, dwCreationFlags, lpThreadId)`.
    fn create_thread(&mut self, args: &[u64]) -> u64 {
        let stack_size = arg(args, 1); // dwStackSize; 0 = default
        let start = arg(args, 2); // lpStartAddress
        let parameter = arg(args, 3); // lpParameter
        let creation_flags = arg(args, 4) as u32; // dwCreationFlags
        let id_ptr = arg(args, 5); // lpThreadId
        if start == 0 {
            // A null start address can never run; fail like Win32 instead
            // of creating a thread that faulted on its first step.
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let creator = self.threads.current_id();
        let params = CreateThreadParams {
            name: "thread".into(),
            start_address: start,
            parameter,
            stack_size,
            creation_flags,
            creator_thread_id: creator,
        };
        let id = match self.threads.create_thread(params) {
            Ok(id) => id,
            Err(e) => return self.map_error(e),
        };
        let handle = self.handles.insert(KernelObject::Thread {
            id,
            terminated: false,
            exit_code: STILL_ACTIVE,
        });
        self.threads.set_handle(id, handle);
        if id_ptr != 0 {
            let _ = self.memory.write_u32(id_ptr, id);
        }
        let suspended = creation_flags & CREATE_SUSPENDED != 0;
        let effective_stack = if stack_size == 0 {
            DEFAULT_STACK_SIZE
        } else {
            stack_size
        };
        self.push_scheduling(SchedulingRequest::ThreadCreated {
            thread_id: id,
            handle,
            creator_thread_id: creator,
            entry: start,
            parameter,
            stack_size: effective_stack,
            suspended,
        });
        self.emit_trace(TraceEvent::ThreadCreated {
            thread_id: id,
            handle,
            creator_thread_id: creator,
            entry: start,
            parameter,
            stack_size: effective_stack,
            suspended,
        });
        let tls_callbacks = self.guest_tls_callbacks_for(TLS_REASON_THREAD_ATTACH);
        if !tls_callbacks.is_empty() {
            self.emit_trace(TraceEvent::GuestTlsCallbacks {
                thread_id: id,
                reason: TLS_REASON_THREAD_ATTACH,
                callbacks: tls_callbacks,
            });
        }
        self.last_error = 0;
        handle
    }

    // ----- WP1.5: thread suspension / termination --------------------------

    /// `SuspendThread(hThread) -> previous suspend count`, or `(DWORD)-1`.
    fn suspend_thread(&mut self, args: &[u64]) -> u64 {
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return u64::from(u32::MAX); // (DWORD)-1
        };
        match self.threads.suspend(tid) {
            Some(previous) => {
                let suspend_count = previous.saturating_add(1);
                self.push_scheduling(SchedulingRequest::ThreadSuspended {
                    thread_id: tid,
                    suspend_count,
                });
                self.emit_trace(TraceEvent::ThreadSuspended {
                    thread_id: tid,
                    previous_count: previous,
                    suspend_count,
                });
                self.last_error = 0;
                u64::from(previous)
            }
            None => {
                self.last_error = ERROR_INVALID_HANDLE;
                u64::from(u32::MAX)
            }
        }
    }

    /// `ResumeThread(hThread) -> previous suspend count`, or `(DWORD)-1`.
    fn resume_thread(&mut self, args: &[u64]) -> u64 {
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return u64::from(u32::MAX);
        };
        match self.threads.resume(tid) {
            Some(previous) => {
                let suspend_count = previous.saturating_sub(1);
                self.push_scheduling(SchedulingRequest::ThreadResumed {
                    thread_id: tid,
                    suspend_count,
                });
                self.emit_trace(TraceEvent::ThreadResumed {
                    thread_id: tid,
                    previous_count: previous,
                    suspend_count,
                });
                self.last_error = 0;
                u64::from(previous)
            }
            None => {
                self.last_error = ERROR_INVALID_HANDLE;
                u64::from(u32::MAX)
            }
        }
    }

    /// `TerminateThread(hThread, dwExitCode)`.
    fn terminate_thread(&mut self, args: &[u64]) -> u64 {
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return u64::from(FALSE);
        };
        let exit_code = arg(args, 1) as u32;
        if self.terminate_thread_with_code(tid, exit_code) {
            self.emit_trace(TraceEvent::ThreadTerminated {
                thread_id: tid,
                exit_code,
            });
            self.push_scheduling(SchedulingRequest::ThreadTerminated {
                thread_id: tid,
                exit_code,
            });
            self.last_error = 0;
            u64::from(TRUE)
        } else {
            self.last_error = ERROR_INVALID_HANDLE;
            u64::from(FALSE)
        }
    }

    /// `ExitThread(dwExitCode)`.
    fn exit_thread(&mut self, args: &[u64]) -> u64 {
        let tid = self.threads.current_id();
        let exit_code = arg(args, 0) as u32;
        self.terminate_thread_with_code(tid, exit_code);
        self.emit_trace(TraceEvent::ThreadExit {
            thread_id: tid,
            exit_code,
        });
        self.push_scheduling(SchedulingRequest::ThreadExit {
            thread_id: tid,
            exit_code,
        });
        self.last_error = 0;
        0
    }

    /// `GetExitCodeThread(hThread, lpExitCode)`.
    fn get_exit_code_thread(&mut self, args: &[u64]) -> u64 {
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return u64::from(FALSE);
        };
        let out = arg(args, 1);
        let Some(code) = self.threads.exit_code(tid) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return u64::from(FALSE);
        };
        if out != 0 {
            if self.memory.write_u32(out, code).is_err() {
                self.last_error = ERROR_INVALID_PARAMETER;
                return u64::from(FALSE);
            }
        }
        self.last_error = 0;
        u64::from(TRUE)
    }

    /// Shared thread-termination path: abandon owned mutexes, drop TLS,
    /// signal the thread handle, record the exit code, emit tracing.
    fn terminate_thread_with_code(&mut self, tid: u32, exit_code: u32) -> bool {
        if self.threads.is_terminated(tid) || self.threads.get(tid).is_none() {
            return false;
        }
        // Real Windows abandons mutexes owned by the terminated thread.
        let abandoned = self.sync.abandon_thread_mutexes(&mut self.handles, tid);
        for handle in abandoned {
            self.push_scheduling(SchedulingRequest::Notify { handle });
        }
        // Guest TLS detach callbacks are about to run (core executes them),
        // then per-thread TLS values are destroyed (host callbacks fire).
        let tls_callbacks = self.guest_tls_callbacks_for(TLS_REASON_THREAD_DETACH);
        if !tls_callbacks.is_empty() {
            self.emit_trace(TraceEvent::GuestTlsCallbacks {
                thread_id: tid,
                reason: TLS_REASON_THREAD_DETACH,
                callbacks: tls_callbacks,
            });
        }
        let destroyed = self.tls.clear_thread(tid);
        for (slot, value) in destroyed {
            self.emit_trace(TraceEvent::TlsValueDestroyed {
                thread_id: tid,
                slot,
                value,
            });
        }
        // A terminated thread cannot remain parked on a wait.
        self.pending_waits.remove(&tid);
        if !self.threads.terminate_with_exit_code(tid, exit_code) {
            return false;
        }
        self.sync
            .signal_thread_id(&mut self.handles, tid, exit_code);
        // Notify waiters on this thread's handle(s).
        let thread_handles: Vec<u64> = self
            .handles
            .iter()
            .filter(|(_, obj)| matches!(obj, KernelObject::Thread { id, .. } if *id == tid))
            .map(|(h, _)| h)
            .collect();
        for handle in thread_handles {
            self.push_scheduling(SchedulingRequest::Notify { handle });
        }
        true
    }

    fn thread_id_from_handle(&self, handle: u64) -> Option<u32> {
        if handle == PSEUDO_HANDLE_CURRENT_THREAD {
            return Some(self.threads.current_id());
        }
        match self.handles.get(handle) {
            Some(KernelObject::Thread { id, .. }) => Some(*id),
            _ => None,
        }
    }

    // ----- WP1.5: thread-local storage -------------------------------------

    /// `TlsFree(dwTlsIndex)`.
    fn tls_free(&mut self, args: &[u64]) -> u32 {
        let slot = arg(args, 0) as u32;
        // Destruction callbacks fire inside `free`; trace the values first
        // (non-zero only, matching TlsManager semantics).
        let doomed: Vec<(u32, u64)> = self
            .tls
            .values_for_slot(slot)
            .into_iter()
            .filter(|&(_, v)| v != 0)
            .collect();
        if self.tls.free(slot) {
            for (tid, value) in doomed {
                self.emit_trace(TraceEvent::TlsValueDestroyed {
                    thread_id: tid,
                    slot,
                    value,
                });
            }
            self.last_error = 0;
            1
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }

    /// `TlsSetValue(dwTlsIndex, lpTlsValue)`.
    fn tls_set_value(&mut self, args: &[u64]) -> u32 {
        let slot = arg(args, 0) as u32;
        let value = arg(args, 1);
        let tid = self.threads.current_id();
        if self.tls.set_value(tid, slot, value) {
            self.last_error = 0;
            1
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }

    /// `TlsGetValue(dwTlsIndex)`.  Returns 0 for unset slots; failure sets
    /// `ERROR_INVALID_PARAMETER`.
    fn tls_get_value(&mut self, args: &[u64]) -> u64 {
        let slot = arg(args, 0) as u32;
        let tid = self.threads.current_id();
        if !self.tls.is_allocated(slot) {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        self.last_error = 0;
        self.tls.get_value(tid, slot)
    }

    fn get_system_info(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let arch = if self.arch == GuestArch::X86 {
            PROCESSOR_ARCHITECTURE_INTEL
        } else {
            PROCESSOR_ARCHITECTURE_AMD64
        };
        let writes: Result<()> = (|| {
            self.memory.write_u16(ptr, arch)?;
            self.memory.write_u16(ptr + 2, 0)?;
            self.memory
                .write_u32(ptr + 4, self.memory.page_size() as u32)?;
            self.memory
                .write_u64(ptr + 8, WindowsMemory::DEFAULT_BASE)?;
            self.memory.write_u64(ptr + 16, 0x7fff_ffff_ffff)?;
            self.memory.write_u64(ptr + 24, 1)?;
            self.memory.write_u32(ptr + 32, 1)?;
            self.memory.write_u32(ptr + 36, 0)?;
            self.memory
                .write_u32(ptr + 40, self.memory.page_size() as u32)?;
            self.memory.write_u16(ptr + 44, 0)?;
            self.memory.write_u16(ptr + 46, 0)?;
            Ok(())
        })();
        match writes {
            Ok(()) => {
                self.last_error = 0;
                48
            }
            Err(e) => self.map_error(e),
        }
    }

    fn exit_process(&mut self, args: &[u64]) -> u64 {
        let exit_code = arg(args, 0) as u32;
        // Single idempotent clean-shutdown transition (see process.rs).
        self.begin_clean_shutdown(exit_code);
        u64::from(exit_code)
    }

    fn close_handle(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        if handle == PSEUDO_HANDLE_CURRENT_PROCESS || handle == PSEUDO_HANDLE_CURRENT_THREAD {
            // Pseudo-handles must not be closed (real Win32 behaviour).
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        }
        if self.find_handles.remove(&handle).is_some() {
            let _ = self.handles.close(handle);
            self.last_error = 0;
            return 1;
        }
        // WP2.3: file and registry handles are closed through their
        // managers (which also drop the HandleTable entry).
        if self.files.is_open(handle) {
            let ok = self.files.close(handle, &mut self.handles).is_ok();
            if ok {
                self.named_objects.retain(|_, h| *h != handle);
            }
            self.last_error = if ok { 0 } else { ERROR_INVALID_HANDLE };
            return u64::from(ok);
        }
        if self.registry.is_open(handle) {
            let ok = self.registry.close_key(handle, &mut self.handles).is_ok();
            if ok {
                self.named_objects.retain(|_, h| *h != handle);
            }
            self.last_error = if ok { 0 } else { ERROR_INVALID_HANDLE };
            return u64::from(ok);
        }
        // Closing a thread handle does not terminate or signal the thread.
        let ok = self.handles.close(handle);
        if ok {
            self.named_objects.retain(|_, h| *h != handle);
            // Pipes and toolhelp snapshots keep side state next to the
            // handle table entry.
            self.k32.release_handle(handle);
            // Closed tokens must stop working (token use-after-close):
            // drop token state and any active impersonation of it.
            self.tokens.remove(&handle);
            if self.impersonated_token == handle {
                self.impersonated_token = 0;
            }
            if self.current_process_handle == Some(handle) {
                self.current_process_handle = None;
            }
            self.current_thread_handles.retain(|_, h| *h != handle);
            for child in &mut self.children {
                if child.process_handle == handle {
                    child.process_handle = 0;
                }
                if child.thread_handle == handle {
                    child.thread_handle = 0;
                }
            }
        }
        self.last_error = if ok { 0 } else { ERROR_INVALID_HANDLE };
        u64::from(ok)
    }

    fn multi_byte_to_wide_char(&mut self, args: &[u64]) -> u64 {
        let code_page = arg(args, 0) as u32;
        let source = arg(args, 2);
        let source_len = arg(args, 3) as i32;
        let destination = arg(args, 4);
        let capacity = arg(args, 5) as i32;
        if code_page != CP_ACP && code_page != CP_UTF8 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        if source_len == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let include_null = source_len == -1;
        let bytes = if source_len > 0 {
            match self.read_bytes(source, source_len as u64) {
                Ok(bytes) => bytes,
                Err(e) => return self.map_error(e),
            }
        } else {
            // Read raw bytes up to the NUL (a lossy UTF-8 string round-trip
            // would corrupt CP_ACP bytes ≥ 0x80; see `string` module).
            let mut raw: Vec<u8> = Vec::new();
            let mut terminated = false;
            for i in 0..MAX_STRING as u64 {
                match self.memory.read_u8(source + i) {
                    Ok(0) => {
                        terminated = true;
                        break;
                    }
                    Ok(b) => raw.push(b),
                    Err(e) => return self.map_error(e),
                }
            }
            if !terminated {
                return self.map_error(NexError::InvalidConfig("unterminated guest string"));
            }
            raw
        };
        let units = match crate::string::multi_byte_to_wide(code_page, &bytes, include_null) {
            Ok(units) => units,
            Err(e) => {
                self.last_error = e.last_error();
                return 0;
            }
        };
        let needed = units.len() as u64;
        if destination == 0 || capacity <= 0 {
            self.last_error = 0;
            return needed;
        }
        if (capacity as u64) < needed {
            self.last_error = ERROR_INSUFFICIENT_BUFFER;
            return 0;
        }
        let result: Result<()> = units.iter().enumerate().try_for_each(|(i, unit)| {
            self.memory
                .write_u16(destination.saturating_add(i as u64 * 2), *unit)
        });
        match result {
            Ok(()) => {
                self.last_error = 0;
                needed
            }
            Err(e) => self.map_error(e),
        }
    }

    // ----- WP2.3: sandboxed file runtime -----------------------------------

    fn fail_value(&mut self, code: u32, failure: u64) -> u64 {
        self.last_error = code;
        failure
    }

    fn bool_from_file_result<T>(&mut self, result: std::result::Result<T, FileError>) -> u64 {
        match result {
            Ok(_) => {
                self.last_error = 0;
                1
            }
            Err(e) => {
                self.last_error = e.win32_code();
                0
            }
        }
    }

    fn read_guest_name(&self, ptr: u64, wide: bool) -> Result<String> {
        if ptr == 0 {
            return Err(NexError::InvalidAddress(0));
        }
        if wide {
            self.read_guest_wstring(ptr)
        } else {
            self.read_cstring(ptr, MAX_STRING)
        }
    }

    fn read_guest_wstring(&self, ptr: u64) -> Result<String> {
        let mut units = Vec::new();
        for i in 0..MAX_STRING {
            let unit = self.memory.read_u16(ptr.saturating_add(i as u64 * 2))?;
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        Ok(String::from_utf16_lossy(&units))
    }

    /// Write `text` as UTF-16 units (with NUL) truncated to `max_units`.
    /// Returns the required units including the NUL.
    fn write_guest_wstring(&mut self, ptr: u64, text: &str, max_units: usize) -> Result<usize> {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        let required = units.len();
        for (i, unit) in units.iter().take(max_units).enumerate() {
            self.memory
                .write_u16(ptr.saturating_add(i as u64 * 2), *unit)?;
        }
        Ok(required)
    }

    fn overlapped_offset(&self, ptr: u64) -> Result<u64> {
        let (low_at, high_at) = if self.arch == GuestArch::X86 {
            (8u64, 12u64)
        } else {
            (16u64, 20u64)
        };
        let low = u64::from(self.memory.read_u32(ptr.saturating_add(low_at))?);
        let high = u64::from(self.memory.read_u32(ptr.saturating_add(high_at))?);
        Ok((high << 32) | low)
    }

    fn write_overlapped_count(&mut self, ptr: u64, count: u64) {
        if ptr == 0 {
            return;
        }
        // Synchronous completion: Internal = STATUS_SUCCESS,
        // InternalHigh = bytes transferred.
        if self.arch == GuestArch::X86 {
            let _ = self.memory.write_u32(ptr, 0);
            let _ = self.memory.write_u32(ptr.saturating_add(4), count as u32);
        } else {
            let _ = self.memory.write_u64(ptr, 0);
            let _ = self.memory.write_u64(ptr.saturating_add(8), count);
        }
    }

    /// Pipe id and access for a handle created by `CreatePipe` or a named
    /// pipe, including duplicated handles (recognized by their object
    /// name): `(pipe id, can_read, can_write)`.
    pub(crate) fn pipe_end(&self, handle: u64) -> Option<(u64, bool, bool)> {
        if let Some(end) = self.k32.pipe_end(handle) {
            return Some(end);
        }
        match self.handles.get(handle) {
            Some(KernelObject::File { name }) => {
                let rest = name.strip_prefix("pipe:")?;
                let (id, direction) = rest.split_once(':')?;
                let access = match direction {
                    "read" => (true, false),
                    "write" => (false, true),
                    "duplex" => (true, true),
                    _ => return None,
                };
                Some((id.parse().ok()?, access.0, access.1))
            }
            _ => None,
        }
    }

    fn write_u32_at(&mut self, ptr: u64, value: u32) -> Result<()> {
        if ptr == 0 {
            return Err(NexError::InvalidAddress(0));
        }
        self.memory.write_u32(ptr, value)
    }

    /// `CreateFileA/W(lpFileName, dwDesiredAccess, dwShareMode,
    /// lpSecurityAttributes, dwCreationDisposition, dwFlagsAndAttributes,
    /// hTemplateFile)`.  Failure returns `INVALID_HANDLE_VALUE`.
    fn create_file(&mut self, args: &[u64], wide: bool) -> u64 {
        let name_ptr = arg(args, 0);
        if name_ptr == 0 {
            return self.fail_value(ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE);
        }
        if arg(args, 6) != 0 {
            // hTemplateFile is not modelled.
            return self.fail_value(ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE);
        }
        let name = match self.read_guest_name(name_ptr, wide) {
            Ok(name) => name,
            Err(e) => {
                // Point CreateFile failures at INVALID_HANDLE_VALUE.
                let _ = self.map_error(e);
                return INVALID_HANDLE_VALUE;
            }
        };
        if let Some(handle) =
            crate::k32extra::open_named_pipe_client(self, &name, arg(args, 1) as u32)
        {
            self.last_error = 0;
            return handle;
        }
        let params = OpenParams::from_win32(
            name.clone(),
            arg(args, 1) as u32,
            arg(args, 2) as u32,
            arg(args, 4) as u32,
            arg(args, 5) as u32,
        );
        self.sync_sandbox_current_dir();
        match self.files.open(&params, &mut self.handles) {
            Ok(handle) => {
                self.last_error = 0;
                handle
            }
            Err(e) => self.fail_value(e.win32_code(), INVALID_HANDLE_VALUE),
        }
    }

    /// `ReadFile(h, lpBuffer, n, lpBytesRead, lpOverlapped)`.
    /// Post an overlapped file-IO completion to the file's associated IOCP.
    fn post_file_completion(&mut self, handle: u64, overlapped: u64, bytes: u64, error: u32) {
        if overlapped != 0 {
            self.k32.post_file_completion(handle, overlapped, bytes, error);
        }
    }

    fn read_file(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let buffer = arg(args, 1);
        let to_read = arg(args, 2);
        let bytes_read_ptr = arg(args, 3);
        let overlapped = arg(args, 4);
        if !self.files.is_open(handle) {
            if let Some((pipe, can_read, _)) = self.pipe_end(handle) {
                if !can_read {
                    return self.fail_value(ERROR_ACCESS_DENIED, 0);
                }
                if buffer == 0 && to_read > 0 {
                    return self.fail_value(ERROR_INVALID_PARAMETER, 0);
                }
                // The pipe buffer is bounded, so the guest buffer never
                // needs more than the byte count requested.
                let mut out = vec![0u8; to_read.min(16 * 1024 * 1024) as usize];
                return match self.k32.read_pipe(pipe, &mut out) {
                    Some(Ok(count)) => {
                        if count > 0 && self.memory.write(buffer, &out[..count]).is_err() {
                            return self.fail_value(ERROR_INVALID_PARAMETER, 0);
                        }
                        if bytes_read_ptr != 0 {
                            let _ = self.memory.write_u32(bytes_read_ptr, count as u32);
                        }
                        self.write_overlapped_count(overlapped, count as u64);
                        self.post_file_completion(handle, overlapped, count as u64, 0);
                        self.last_error = 0;
                        1
                    }
                    Some(Err(code)) => self.fail_value(code, 0),
                    None => self.fail_value(ERROR_INVALID_HANDLE, 0),
                };
            }
            return self.fail_value(ERROR_INVALID_HANDLE, 0);
        }
        if buffer == 0 && to_read > 0 {
            return self.fail_value(ERROR_INVALID_PARAMETER, 0);
        }
        if overlapped != 0 {
            let offset = match self.overlapped_offset(overlapped) {
                Ok(offset) => offset,
                Err(e) => return self.map_error(e),
            };
            let offset = match i64::try_from(offset) {
                Ok(offset) => offset,
                Err(_) => return self.fail_value(ERROR_INVALID_PARAMETER, 0),
            };
            if let Err(e) = self.files.seek(handle, offset, FILE_BEGIN) {
                let code = e.win32_code();
                self.last_error = code;
                self.post_file_completion(handle, overlapped, 0, code);
                return 0;
            }
        }
        let mut total: u64 = 0;
        let mut remaining = to_read;
        let mut chunk = vec![0u8; 65536];
        while remaining > 0 {
            let want = remaining.min(chunk.len() as u64) as usize;
            let n = match self.files.read(handle, &mut chunk[..want]) {
                Ok(n) => n,
                Err(e) => {
                    let code = e.win32_code();
                    self.last_error = code;
                    self.post_file_completion(handle, overlapped, total, code);
                    return 0;
                }
            };
            if n == 0 {
                break;
            }
            if let Err(e) = self.memory.write(buffer + total, &chunk[..n]) {
                return self.map_error(e);
            }
            total += n as u64;
            remaining -= n as u64;
            if n < want {
                break;
            }
        }
        if bytes_read_ptr != 0 {
            if let Err(e) = self.write_u32_at(bytes_read_ptr, total as u32) {
                return self.map_error(e);
            }
        }
        self.write_overlapped_count(overlapped, total);
        self.post_file_completion(handle, overlapped, total, 0);
        self.last_error = 0;
        1
    }

    /// `WriteFile(h, lpBuffer, n, lpBytesWritten, lpOverlapped)`.
    fn write_file(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let buffer = arg(args, 1);
        let to_write = arg(args, 2);
        let bytes_written_ptr = arg(args, 3);
        let overlapped = arg(args, 4);
        if !self.files.is_open(handle) {
            if let Some((pipe, _, can_write)) = self.pipe_end(handle) {
                if !can_write {
                    return self.fail_value(ERROR_ACCESS_DENIED, 0);
                }
                if buffer == 0 && to_write > 0 {
                    return self.fail_value(ERROR_INVALID_PARAMETER, 0);
                }
                let data = if to_write == 0 {
                    Vec::new()
                } else {
                    match self.read_bytes(buffer, to_write) {
                        Ok(data) => data,
                        Err(e) => return self.map_error(e),
                    }
                };
                return match self.k32.write_pipe(pipe, &data) {
                    Some(Ok(count)) => {
                        if bytes_written_ptr != 0 {
                            let _ = self.memory.write_u32(bytes_written_ptr, count as u32);
                        }
                        self.write_overlapped_count(overlapped, count as u64);
                        self.post_file_completion(handle, overlapped, count as u64, 0);
                        self.last_error = 0;
                        1
                    }
                    Some(Err(code)) => self.fail_value(code, 0),
                    None => self.fail_value(ERROR_INVALID_HANDLE, 0),
                };
            }
            return self.fail_value(ERROR_INVALID_HANDLE, 0);
        }
        if buffer == 0 && to_write > 0 {
            return self.fail_value(ERROR_INVALID_PARAMETER, 0);
        }
        const MAX_WRITE: u64 = 16 * 1024 * 1024;
        if to_write > MAX_WRITE {
            return self.fail_value(ERROR_INVALID_PARAMETER, 0);
        }
        if overlapped != 0 {
            let offset = match self.overlapped_offset(overlapped) {
                Ok(offset) => offset,
                Err(e) => return self.map_error(e),
            };
            let offset = match i64::try_from(offset) {
                Ok(offset) => offset,
                Err(_) => return self.fail_value(ERROR_INVALID_PARAMETER, 0),
            };
            if let Err(e) = self.files.seek(handle, offset, FILE_BEGIN) {
                let code = e.win32_code();
                self.last_error = code;
                self.post_file_completion(handle, overlapped, 0, code);
                return 0;
            }
        }
        let data = if to_write == 0 {
            Vec::new()
        } else {
            match self.read_bytes(buffer, to_write) {
                Ok(data) => data,
                Err(e) => return self.map_error(e),
            }
        };
        let written = match self.files.write(handle, &data) {
            Ok(n) => n,
            Err(e) => {
                let code = e.win32_code();
                self.last_error = code;
                self.post_file_completion(handle, overlapped, 0, code);
                return 0;
            }
        };
        if bytes_written_ptr != 0 {
            if let Err(e) = self.write_u32_at(bytes_written_ptr, written as u32) {
                return self.map_error(e);
            }
        }
        self.write_overlapped_count(overlapped, written as u64);
        self.post_file_completion(handle, overlapped, written as u64, 0);
        self.last_error = 0;
        1
    }

    /// `SetFilePointer(h, lDistance, lpDistanceHigh, dwMoveMethod)`.
    fn set_file_pointer(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let high_ptr = arg(args, 2);
        let low = arg(args, 1) as u32;
        let distance: i64 = if high_ptr != 0 {
            match self.memory.read_u32(high_ptr) {
                Ok(high) => (i64::from(high as i32) << 32) | i64::from(low),
                Err(e) => {
                    let _ = self.map_error(e);
                    return u64::from(INVALID_SET_FILE_POINTER);
                }
            }
        } else {
            i64::from(low as i32)
        };
        match self.files.seek(handle, distance, arg(args, 3) as u32) {
            Ok(pos) => {
                if high_ptr != 0 {
                    let _ = self.write_u32_at(high_ptr, (pos >> 32) as u32);
                }
                self.last_error = 0;
                u64::from(pos as u32)
            }
            Err(e) => self.fail_value(e.win32_code(), u64::from(INVALID_SET_FILE_POINTER)),
        }
    }

    /// `SetFilePointerEx(h, liDistance, lpNewFilePointer, dwMoveMethod)`.
    fn set_file_pointer_ex(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let distance = arg(args, 1) as i64;
        let out_ptr = arg(args, 2);
        match self.files.seek(handle, distance, arg(args, 3) as u32) {
            Ok(pos) => {
                if out_ptr != 0 {
                    if self.memory.write_u64(out_ptr, pos).is_err() {
                        self.last_error = ERROR_INVALID_PARAMETER;
                        return 0;
                    }
                }
                self.last_error = 0;
                1
            }
            Err(e) => {
                self.last_error = e.win32_code();
                0
            }
        }
    }

    /// `GetFileSize(h, lpFileSizeHigh)`.
    fn get_file_size(&mut self, args: &[u64]) -> u64 {
        let high_ptr = arg(args, 1);
        match self.files.size(arg(args, 0)) {
            Ok(size) => {
                if high_ptr != 0 {
                    let _ = self.write_u32_at(high_ptr, (size >> 32) as u32);
                }
                self.last_error = 0;
                u64::from(size as u32)
            }
            Err(e) => self.fail_value(e.win32_code(), u64::from(INVALID_FILE_SIZE)),
        }
    }

    /// `GetFileSizeEx(h, lpFileSize)`.
    fn get_file_size_ex(&mut self, args: &[u64]) -> u64 {
        let out_ptr = arg(args, 1);
        if out_ptr == 0 {
            return self.fail_value(ERROR_INVALID_PARAMETER, 0);
        }
        match self.files.size(arg(args, 0)) {
            Ok(size) => {
                if self.memory.write_u64(out_ptr, size).is_err() {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    return 0;
                }
                self.last_error = 0;
                1
            }
            Err(e) => {
                self.last_error = e.win32_code();
                0
            }
        }
    }

    fn path_arg(&mut self, ptr: u64, wide: bool) -> std::result::Result<String, u64> {
        if ptr == 0 {
            return Err(self.fail_value(ERROR_INVALID_PARAMETER, 0));
        }
        match self.read_guest_name(ptr, wide) {
            Ok(name) => Ok(name),
            Err(e) => Err(self.map_error(e)),
        }
    }

    /// `GetFileAttributesA/W(lpFileName)`.
    fn get_file_attributes(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.path_arg(arg(args, 0), wide) {
            Ok(name) => name,
            Err(ret) => return ret,
        };
        self.sync_sandbox_current_dir();
        match self.files.get_attributes(&name) {
            Ok(attrs) => {
                self.last_error = 0;
                u64::from(attrs)
            }
            Err(e) => self.fail_value(e.win32_code(), u64::from(INVALID_FILE_ATTRIBUTES)),
        }
    }

    /// `SetFileAttributesA/W(lpFileName, dwFileAttributes)`.
    fn set_file_attributes(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.path_arg(arg(args, 0), wide) {
            Ok(name) => name,
            Err(ret) => return ret,
        };
        self.sync_sandbox_current_dir();
        let result = self.files.set_attributes(&name, arg(args, 1) as u32);
        self.bool_from_file_result(result)
    }

    /// `DeleteFileA/W(lpFileName)`.
    fn delete_file_api(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.path_arg(arg(args, 0), wide) {
            Ok(name) => name,
            Err(ret) => return ret,
        };
        self.sync_sandbox_current_dir();
        let result = self.files.delete_file(&name);
        self.bool_from_file_result(result)
    }

    /// `CreateDirectoryA/W(lpPathName, lpSecurityAttributes)`.
    fn create_directory_api(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.path_arg(arg(args, 0), wide) {
            Ok(name) => name,
            Err(ret) => return ret,
        };
        self.sync_sandbox_current_dir();
        let result = self.files.create_directory(&name);
        self.bool_from_file_result(result)
    }

    /// `RemoveDirectoryA/W(lpPathName)`.
    fn remove_directory_api(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.path_arg(arg(args, 0), wide) {
            Ok(name) => name,
            Err(ret) => return ret,
        };
        self.sync_sandbox_current_dir();
        let result = self.files.remove_directory(&name);
        self.bool_from_file_result(result)
    }

    /// Whether `handle` is currently signaled (for the session's
    /// registered-wait polling): events, mutexes, semaphores, threads and
    /// processes follow their object state; anything else is `None`.
    pub fn handle_signaled(&mut self, handle: u64) -> Option<bool> {
        let handle = self.resolve_handle_alias(handle);
        match self.handles.get(handle) {
            Some(KernelObject::Event { signaled, .. }) => Some(*signaled),
            Some(KernelObject::Mutex { owner, .. }) => Some(*owner == 0),
            Some(KernelObject::Semaphore { count, .. }) => Some(*count > 0),
            Some(KernelObject::Thread { terminated, .. }) => Some(*terminated),
            Some(KernelObject::Process { exit_code, .. }) => Some(exit_code.is_some()),
            _ => None,
        }
    }

    /// Clear an auto-reset event's signaled state after a wait consumed it.
    pub fn consume_auto_reset(&mut self, handle: u64) {
        let handle = self.resolve_handle_alias(handle);
        if let Some(KernelObject::Event { signaled, manual }) = self.handles.get_mut(handle) {
            if !*manual {
                *signaled = false;
            }
        }
    }

    /// `GetFileType(hFile)`: sandboxed files are disk files, pipe ends are
    /// pipes and console handles are character devices.
    fn get_file_type(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        if self.files.is_open(handle) {
            self.last_error = 0;
            u64::from(FILE_TYPE_DISK)
        } else if self.pipe_end(handle).is_some() {
            self.last_error = 0;
            u64::from(FILE_TYPE_PIPE)
        } else if self.k32.is_console_handle(handle) {
            self.last_error = 0;
            u64::from(FILE_TYPE_CHAR)
        } else {
            self.fail_value(ERROR_INVALID_HANDLE, u64::from(FILE_TYPE_UNKNOWN))
        }
    }

    /// `FlushFileBuffers(hFile)`.
    fn flush_file_buffers(&mut self, args: &[u64]) -> u64 {
        let result = self.files.flush(arg(args, 0));
        self.bool_from_file_result(result)
    }

    /// `SetEndOfFile(hFile)`.
    fn set_end_of_file_api(&mut self, args: &[u64]) -> u64 {
        let result = self.files.set_end_of_file(arg(args, 0));
        self.bool_from_file_result(result)
    }

    /// `GetFullPathNameA/W(lpFileName, nBufferLength, lpBuffer, lpFilePart)`.
    /// Pure canonicalization against the guest current directory; no
    /// sandbox check (the path need not exist).
    fn get_full_path_name(&mut self, args: &[u64], wide: bool) -> u64 {
        let name_ptr = arg(args, 0);
        let capacity = arg(args, 1) as usize;
        let buffer = arg(args, 2);
        let file_part_ptr = arg(args, 3);
        if name_ptr == 0 {
            return self.fail_value(ERROR_INVALID_PARAMETER, 0);
        }
        let name = match self.read_guest_name(name_ptr, wide) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        let canonical = crate::path::resolve_absolute(&name, &self.current_directory);
        if buffer != 0 && capacity > 0 {
            let result = if wide {
                self.write_guest_wstring(buffer, &canonical, capacity)
            } else {
                let needed = canonical.len() + 1;
                let copy_len = canonical.len().min(capacity.saturating_sub(1));
                let mut bytes = canonical.as_bytes()[..copy_len].to_vec();
                bytes.push(0);
                match self.memory.write(buffer, &bytes) {
                    Ok(()) => Ok(needed),
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = result {
                return self.map_error(e);
            }
            // lpFilePart: point at the final component when the full
            // canonical path was copied.
            let required = if wide {
                canonical.encode_utf16().count() + 1
            } else {
                canonical.len() + 1
            };
            if file_part_ptr != 0 && capacity >= required {
                let tail_start = canonical.rfind('\\').map_or(0, |i| i + 1);
                let part = if wide {
                    buffer + tail_start as u64 * 2
                } else {
                    buffer + tail_start as u64
                };
                if self.arch == GuestArch::X86 {
                    let _ = self.memory.write_u32(file_part_ptr, part as u32);
                } else {
                    let _ = self.memory.write_u64(file_part_ptr, part);
                }
            }
        }
        self.last_error = 0;
        if wide {
            (canonical.encode_utf16().count() + 1) as u64
        } else {
            (canonical.len() + 1) as u64
        }
    }

    // ----- WP2.3: sandboxed registry runtime -------------------------------

    fn reg_fail(&mut self, error: RegError) -> u64 {
        self.last_error = error.win32_code();
        u64::from(self.last_error)
    }

    fn reg_code(&mut self, code: u32) -> u64 {
        self.last_error = code;
        u64::from(code)
    }

    fn reg_ok(&mut self) -> u64 {
        self.last_error = 0;
        0
    }

    fn reg_read_name(
        &self,
        ptr: u64,
        wide: bool,
        allow_null: bool,
    ) -> std::result::Result<String, RegError> {
        if ptr == 0 {
            return if allow_null {
                Ok(String::new())
            } else {
                Err(RegError::InvalidParameter("null name pointer".into()))
            };
        }
        self.read_guest_name(ptr, wide)
            .map_err(|_| RegError::InvalidParameter("unreadable guest name".into()))
    }

    fn reg_base_display(&self, handle: u64) -> std::result::Result<String, RegError> {
        let (norm, _) = self.registry.resolve_handle(handle)?;
        crate::registry::normalize_key_path(&norm)
    }

    fn write_handle_at(&mut self, ptr: u64, value: u64) -> std::result::Result<(), RegError> {
        if ptr == 0 {
            return Err(RegError::InvalidParameter("null handle out".into()));
        }
        let result = if self.arch == GuestArch::X86 {
            self.memory.write_u32(ptr, value as u32)
        } else {
            self.memory.write_u64(ptr, value)
        };
        result.map_err(|_| RegError::InvalidParameter("unwritable handle out".into()))
    }

    fn reg_read_bytes(&self, ptr: u64, len: usize) -> std::result::Result<Vec<u8>, RegError> {
        if len > 0 && ptr == 0 {
            return Err(RegError::InvalidParameter("null data pointer".into()));
        }
        self.read_bytes(ptr, len as u64)
            .map_err(|_| RegError::InvalidParameter("unreadable guest data".into()))
    }

    /// `RegOpenKeyExA/W` and `RegCreateKeyExA/W` (shared shape).
    fn reg_open_key(&mut self, args: &[u64], wide: bool, create: bool) -> u64 {
        let root = arg(args, 0);
        let (subkey_ptr, access, result_ptr) = if create {
            if arg(args, 2) != 0 || arg(args, 4) != 0 {
                return self.reg_code(ERROR_INVALID_PARAMETER);
            }
            (arg(args, 1), arg(args, 5) as u32, arg(args, 7))
        } else {
            if arg(args, 2) != 0 {
                return self.reg_code(ERROR_INVALID_PARAMETER);
            }
            (arg(args, 1), arg(args, 3) as u32, arg(args, 4))
        };
        if result_ptr == 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let base = match self.reg_base_display(root) {
            Ok(base) => base,
            Err(e) => return self.reg_fail(e),
        };
        let subkey = match self.reg_read_name(subkey_ptr, wide, true) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let full = match crate::registry::join_key_path(&base, &subkey) {
            Ok(path) => path,
            Err(e) => return self.reg_fail(e),
        };
        if create {
            match self
                .registry
                .create_key_ex(&full, access, &mut self.handles)
            {
                Ok((handle, disposition)) => {
                    if let Err(e) = self.write_handle_at(result_ptr, handle) {
                        return self.reg_fail(e);
                    }
                    let disp_ptr = arg(args, 8);
                    if disp_ptr != 0 {
                        let _ = self.write_u32_at(disp_ptr, disposition);
                    }
                    self.reg_ok()
                }
                Err(e) => self.reg_fail(e),
            }
        } else {
            match self.registry.open_key(&full, access, &mut self.handles) {
                Ok(handle) => match self.write_handle_at(result_ptr, handle) {
                    Ok(()) => self.reg_ok(),
                    Err(e) => self.reg_fail(e),
                },
                Err(e) => self.reg_fail(e),
            }
        }
    }

    /// `RegCloseKey(hKey)`.
    fn reg_close_key(&mut self, args: &[u64]) -> u64 {
        match self.registry.close_key(arg(args, 0), &mut self.handles) {
            Ok(()) => self.reg_ok(),
            Err(e) => self.reg_fail(e),
        }
    }

    /// `RegSetValueExA/W(hKey, lpValueName, Reserved, dwType, lpData, cbData)`.
    fn reg_set_value_ex(&mut self, args: &[u64], wide: bool) -> u64 {
        if arg(args, 2) != 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let name = match self.reg_read_name(arg(args, 1), wide, true) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let data = match self.reg_read_bytes(arg(args, 4), arg(args, 5) as usize) {
            Ok(data) => data,
            Err(e) => return self.reg_fail(e),
        };
        let value = RegValue::raw(RegType::from_u32(arg(args, 3) as u32), data);
        match self
            .registry
            .set_value_by_handle(arg(args, 0), &name, value)
        {
            Ok(()) => self.reg_ok(),
            Err(e) => self.reg_fail(e),
        }
    }

    /// `RegSetValueA/W(hKey, lpSubKey, dwType, lpData, cbData)`: sets the
    /// default value of the (possibly newly created) subkey.
    fn reg_set_value(&mut self, args: &[u64], wide: bool) -> u64 {
        let subkey = match self.reg_read_name(arg(args, 1), wide, true) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let data = match self.reg_read_bytes(arg(args, 3), arg(args, 4) as usize) {
            Ok(data) => data,
            Err(e) => return self.reg_fail(e),
        };
        let value = RegValue::raw(RegType::from_u32(arg(args, 2) as u32), data);
        if subkey.is_empty() {
            return match self.registry.set_value_by_handle(arg(args, 0), "", value) {
                Ok(()) => self.reg_ok(),
                Err(e) => self.reg_fail(e),
            };
        }
        let base = match self.reg_base_display(arg(args, 0)) {
            Ok(base) => base,
            Err(e) => return self.reg_fail(e),
        };
        let full = match crate::registry::join_key_path(&base, &subkey) {
            Ok(path) => path,
            Err(e) => return self.reg_fail(e),
        };
        if let Err(e) = self.registry.create_key_path(&full) {
            return self.reg_fail(e);
        }
        match self.registry.set_value(&full, "", value) {
            Ok(()) => self.reg_ok(),
            Err(e) => self.reg_fail(e),
        }
    }

    /// `RegQueryValueExA/W(hKey, lpValueName, lpReserved, lpType, lpData, lpcbData)`.
    /// `RegCreateKeyA/W` (legacy): create-or-open with no class/options.
    /// Delegates to the Ex create path with a synthesized argument frame.
    fn reg_create_key_legacy(&mut self, args: &[u64], wide: bool) -> u64 {
        // reg_open_key create layout: [root, subkey, reserved=0, _,
        // reserved=0, access, _, result, disposition].
        let fake = [
            arg(args, 0),
            arg(args, 1),
            0,
            0,
            0,
            0x000F_003F, // KEY_ALL_ACCESS
            0,
            arg(args, 2),
            0,
        ];
        self.reg_open_key(&fake, wide, true)
    }

    /// `RegFlushKey`: the model is write-through (mutations are already
    /// applied, and persisted when a backing file is configured), so a
    /// flush validates the handle and saves any backing snapshot.
    fn reg_flush_key(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        if !self.registry.is_open(handle) {
            return self.reg_code(6); // ERROR_INVALID_HANDLE
        }
        let _ = self.registry.save();
        self.reg_ok()
    }

    /// `RegQueryInfoKeyA/W`: subkey/value counts and maximum lengths.
    /// The key class is not modelled (reported empty).
    fn reg_query_info_key(&mut self, args: &[u64], wide: bool) -> u64 {
        if arg(args, 3) != 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let handle = arg(args, 0);
        let subkeys = match self.registry.enum_subkeys_by_handle(handle) {
            Ok(names) => names,
            Err(e) => return self.reg_fail(e),
        };
        let values = match self.registry.enum_values_by_handle(handle) {
            Ok(values) => values,
            Err(e) => return self.reg_fail(e),
        };
        let max_subkey = subkeys.iter().map(|n| n.chars().count()).max().unwrap_or(0) as u32;
        let max_value_name = values
            .iter()
            .map(|v| v.name.chars().count())
            .max()
            .unwrap_or(0) as u32;
        let max_value_len = values.iter().map(|v| v.value.data.len()).max().unwrap_or(0) as u32;
        // args: 1 class buf, 2 class size, 4 subkey count,
        // 5 max subkey len, 6 max class len, 7 value count,
        // 8 max value name len, 9 max value len (10 = security desc, unused).
        let char_bytes: u64 = if wide { 2 } else { 1 };
        if arg(args, 1) != 0 {
            let _ = self.memory.write(arg(args, 1), &vec![0u8; char_bytes as usize]);
        }
        let writes: [(u64, u32); 6] = [
            (arg(args, 2), char_bytes as u32),
            (arg(args, 4), subkeys.len() as u32),
            (arg(args, 5), max_subkey),
            (arg(args, 6), 0),
            (arg(args, 7), values.len() as u32),
            (arg(args, 8), max_value_name),
        ];
        for (ptr, value) in writes {
            if ptr != 0 {
                let _ = self.write_u32_at(ptr, value);
            }
        }
        if arg(args, 9) != 0 {
            let _ = self.write_u32_at(arg(args, 9), max_value_len);
        }
        self.reg_ok()
    }

    /// `RegConnectRegistryA/W`: a null machine name connects to the local
    /// predefined hive `hKey`; a named remote machine is not supported.
    fn reg_connect_registry(&mut self, args: &[u64], wide: bool) -> u64 {
        let machine = match self.reg_read_name(arg(args, 0), wide, true) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        if !machine.is_empty() {
            return self.reg_code(50); // ERROR_NOT_SUPPORTED
        }
        // reg_open_key open layout: [root, subkey, reserved=0, access, result].
        let fake = [arg(args, 1), 0, 0, 0x000F_003F, arg(args, 2)];
        self.reg_open_key(&fake, wide, false)
    }

    /// Read a whole guest file through the sandbox file manager.
    fn reg_read_whole_file(&mut self, path: &str) -> std::result::Result<Vec<u8>, u32> {
        let params = OpenParams {
            path: path.to_owned(),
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
        let handle = self
            .files
            .open(&params, &mut self.handles)
            .map_err(|_| 2u32)?; // ERROR_FILE_NOT_FOUND
        let mut data = Vec::new();
        let mut chunk = [0u8; 4096];
        let result = loop {
            match self.files.read(handle, &mut chunk) {
                Ok(0) => break Ok(data),
                Ok(n) => data.extend_from_slice(&chunk[..n]),
                Err(_) => break Err(2u32),
            }
        };
        let _ = self.files.close(handle, &mut self.handles);
        result
    }

    /// Write a whole guest file through the sandbox file manager.
    fn reg_write_whole_file(&mut self, path: &str, bytes: &[u8]) -> std::result::Result<(), u32> {
        let params = OpenParams {
            path: path.to_owned(),
            read: false,
            write: true,
            append: false,
            delete_access: false,
            share_read: true,
            share_write: true,
            share_delete: false,
            disposition: 2, // CREATE_ALWAYS
            attributes: 0,
            flags: 0,
        };
        let handle = self
            .files
            .open(&params, &mut self.handles)
            .map_err(|_| 5u32)?; // ERROR_ACCESS_DENIED
        let result = self
            .files
            .write(handle, bytes)
            .map(|_| ())
            .map_err(|_| 5u32);
        let _ = self.files.close(handle, &mut self.handles);
        result
    }

    /// `RegLoadKeyA/W`: graft a hive file previously written by
    /// `RegSaveKey` under `hKey\lpSubKey`. (The model's own snapshot
    /// format; real Windows hive binaries are not parsed.)
    fn reg_load_key(&mut self, args: &[u64], wide: bool) -> u64 {
        let root = match self.reg_base_display(arg(args, 0)) {
            Ok(base) => base,
            Err(e) => return self.reg_fail(e),
        };
        let subkey = match self.reg_read_name(arg(args, 1), wide, false) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let file = match self.reg_read_name(arg(args, 2), wide, false) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let full = match crate::registry::join_key_path(&root, &subkey) {
            Ok(path) => path,
            Err(e) => return self.reg_fail(e),
        };
        let bytes = match self.reg_read_whole_file(&file) {
            Ok(bytes) => bytes,
            Err(code) => return self.reg_code(code),
        };
        let mut temp = crate::registry::RegistryStore::new();
        if let Err(e) = temp.load_snapshot(&bytes) {
            return self.reg_fail(e);
        }
        match self.registry.graft_subtree(&full, &temp) {
            Ok(()) => self.reg_ok(),
            Err(e) => self.reg_fail(e),
        }
    }

    /// `RegSaveKeyA/W`: write the subtree at `hKey` to `lpFile` in the
    /// model's snapshot format (see `RegistryStore::extract_subtree`).
    fn reg_save_key(&mut self, args: &[u64], wide: bool) -> u64 {
        let base = match self.reg_base_display(arg(args, 0)) {
            Ok(base) => base,
            Err(e) => return self.reg_fail(e),
        };
        let file = match self.reg_read_name(arg(args, 1), wide, false) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let subtree = match self.registry.extract_subtree(&base) {
            Ok(store) => store,
            Err(e) => return self.reg_fail(e),
        };
        match self.reg_write_whole_file(&file, &subtree.serialize()) {
            Ok(()) => self.reg_ok(),
            Err(code) => self.reg_code(code),
        }
    }

    /// `GetUserNameA/W`: the sandbox account name is `user`.
    fn get_user_name(&mut self, args: &[u64], wide: bool) -> u64 {
        let buffer = arg(args, 0);
        let count_ptr = arg(args, 1);
        let name = "user";
        let required = if wide {
            name.encode_utf16().count() as u32 + 1
        } else {
            name.len() as u32 + 1
        };
        let capacity = if count_ptr != 0 {
            self.memory.read_u32(count_ptr).unwrap_or(0)
        } else {
            0
        };
        if buffer == 0 || capacity < required {
            if count_ptr != 0 {
                let _ = self.write_u32_at(count_ptr, required);
            }
            self.last_error = 122; // ERROR_INSUFFICIENT_BUFFER
            return 0;
        }
        let written = if wide {
            let mut bytes = Vec::with_capacity(required as usize * 2);
            for unit in name.encode_utf16().chain(std::iter::once(0)) {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            self.memory.write(buffer, &bytes)
        } else {
            self.memory.write(buffer, b"user\0")
        };
        match written {
            Ok(()) => {
                if count_ptr != 0 {
                    let _ = self.write_u32_at(count_ptr, required);
                }
                self.last_error = 0;
                1
            }
            Err(e) => self.map_error(e),
        }
    }

    /// `RegGetValueA/W(hKey, lpSubKey, lpValue, dwFlags, pdwType, pvData, pcbData)`:
    /// opens the subkey when named, then queries the value (the flags
    /// type-filter semantics are not modelled beyond the query itself).
    fn reg_get_value(&mut self, args: &[u64], wide: bool) -> u64 {
        let subkey_ptr = arg(args, 1);
        let handle = if subkey_ptr == 0 {
            arg(args, 0)
        } else {
            let tmp = match self
                .memory
                .allocate(8, nexarch_common::Protect::ReadWrite)
            {
                Ok(at) => at,
                Err(_) => return self.reg_code(8),
            };
            let fake = [arg(args, 0), subkey_ptr, 0, 0x20019, tmp];
            let rc = self.reg_open_key(&fake, wide, false);
            if rc != 0 {
                return rc;
            }
            let opened = if self.arch() == GuestArch::X64 {
                self.memory.read_u64(tmp).unwrap_or(0)
            } else {
                u64::from(self.memory.read_u32(tmp).unwrap_or(0))
            };
            if opened == 0 {
                return self.reg_code(6);
            }
            opened
        };
        let query_args = [
            handle,
            arg(args, 2),
            0,
            arg(args, 4),
            arg(args, 5),
            arg(args, 6),
        ];
        let rc = self.reg_query_value_ex(&query_args, wide);
        if subkey_ptr != 0 {
            self.reg_close_key(&[handle]);
        }
        rc
    }

    fn reg_query_value_ex(&mut self, args: &[u64], wide: bool) -> u64 {
        if arg(args, 2) != 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let name = match self.reg_read_name(arg(args, 1), wide, true) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        let value = match self.registry.query_value_by_handle(arg(args, 0), &name) {
            Ok(value) => value,
            Err(e) => return self.reg_fail(e),
        };
        let type_ptr = arg(args, 3);
        let data_ptr = arg(args, 4);
        let size_ptr = arg(args, 5);
        if type_ptr != 0 {
            let _ = self.write_u32_at(type_ptr, value.value_type.as_u32());
        }
        let required = value.data.len() as u32;
        if size_ptr == 0 {
            // No size out-param: copy everything when a buffer is given.
            if data_ptr != 0 && !value.data.is_empty() {
                let _ = self.memory.write(data_ptr, &value.data);
            }
            return self.reg_ok();
        }
        let capacity = match self.memory.read_u32(size_ptr) {
            Ok(cap) => cap,
            Err(_) => return self.reg_code(ERROR_INVALID_PARAMETER),
        };
        if data_ptr == 0 {
            let _ = self.write_u32_at(size_ptr, required);
            return self.reg_ok();
        }
        if capacity < required {
            if capacity > 0 {
                let _ = self
                    .memory
                    .write(data_ptr, &value.data[..capacity as usize]);
            }
            let _ = self.write_u32_at(size_ptr, required);
            return self.reg_code(ERROR_MORE_DATA);
        }
        if required > 0 {
            if self.memory.write(data_ptr, &value.data).is_err() {
                return self.reg_code(ERROR_INVALID_PARAMETER);
            }
        }
        let _ = self.write_u32_at(size_ptr, required);
        self.reg_ok()
    }

    /// `RegDeleteValueA/W(hKey, lpValueName)`.
    fn reg_delete_value(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.reg_read_name(arg(args, 1), wide, true) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        match self.registry.delete_value_by_handle(arg(args, 0), &name) {
            Ok(_) => self.reg_ok(),
            Err(e) => self.reg_fail(e),
        }
    }

    /// `RegDeleteKeyA/W(hKey, lpSubKey)` / `RegDeleteKeyExA/W`.
    fn reg_delete_key(&mut self, args: &[u64], wide: bool, ex: bool) -> u64 {
        if ex && arg(args, 3) != 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let subkey = match self.reg_read_name(arg(args, 1), wide, false) {
            Ok(name) => name,
            Err(e) => return self.reg_fail(e),
        };
        if subkey.is_empty() {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        match self.registry.delete_subkey_by_handle(arg(args, 0), &subkey) {
            Ok(()) => self.reg_ok(),
            Err(e) => self.reg_fail(e),
        }
    }

    /// Write an enumerated name honoring the in/out length pattern.
    /// Returns `Err(code)` when the buffer cannot hold the name + NUL.
    fn reg_write_enum_name(
        &mut self,
        buffer: u64,
        size_ptr: u64,
        text: &str,
        wide: bool,
    ) -> std::result::Result<(), u32> {
        if size_ptr == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let capacity = self
            .memory
            .read_u32(size_ptr)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        let required = if wide {
            text.encode_utf16().count()
        } else {
            text.len()
        };
        if buffer == 0 || capacity as usize <= required {
            let _ = self.write_u32_at(size_ptr, required as u32);
            return Err(ERROR_MORE_DATA);
        }
        let written = if wide {
            self.write_guest_wstring(buffer, text, capacity as usize)
                .map_err(|_| ERROR_INVALID_PARAMETER)?
        } else {
            let needed = required + 1;
            let mut bytes = text.as_bytes().to_vec();
            bytes.push(0);
            self.memory
                .write(buffer, &bytes)
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
            needed
        };
        let _ = written;
        let _ = self.write_u32_at(size_ptr, required as u32);
        Ok(())
    }

    /// `RegEnumValueA/W(hKey, dwIndex, lpValueName, lpcbValueName,
    /// lpReserved, lpType, lpData, lpcbData)`.
    fn reg_enum_value(&mut self, args: &[u64], wide: bool) -> u64 {
        if arg(args, 4) != 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let values = match self.registry.enum_values_by_handle(arg(args, 0)) {
            Ok(values) => values,
            Err(e) => return self.reg_fail(e),
        };
        let Some(entry) = values.get(arg(args, 1) as usize) else {
            return self.reg_code(ERROR_NO_MORE_ITEMS);
        };
        let entry = entry.clone();
        if let Err(code) = self.reg_write_enum_name(arg(args, 2), arg(args, 3), &entry.name, wide) {
            return self.reg_code(code);
        }
        let type_ptr = arg(args, 5);
        if type_ptr != 0 {
            let _ = self.write_u32_at(type_ptr, entry.value.value_type.as_u32());
        }
        let data_ptr = arg(args, 6);
        let size_ptr = arg(args, 7);
        let required = entry.value.data.len() as u32;
        if size_ptr == 0 {
            if data_ptr != 0 && required > 0 {
                let _ = self.memory.write(data_ptr, &entry.value.data);
            }
            return self.reg_ok();
        }
        let capacity = match self.memory.read_u32(size_ptr) {
            Ok(cap) => cap,
            Err(_) => return self.reg_code(ERROR_INVALID_PARAMETER),
        };
        if data_ptr == 0 {
            let _ = self.write_u32_at(size_ptr, required);
            return self.reg_ok();
        }
        if capacity < required {
            if capacity > 0 {
                let _ = self
                    .memory
                    .write(data_ptr, &entry.value.data[..capacity as usize]);
            }
            let _ = self.write_u32_at(size_ptr, required);
            return self.reg_code(ERROR_MORE_DATA);
        }
        if required > 0 && self.memory.write(data_ptr, &entry.value.data).is_err() {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let _ = self.write_u32_at(size_ptr, required);
        self.reg_ok()
    }

    /// `RegEnumKeyExA/W(hKey, dwIndex, lpName, lpcbName, lpReserved,
    /// lpClass, lpcbClass, lpftLastWriteTime)`.
    fn reg_enum_key_ex(&mut self, args: &[u64], wide: bool) -> u64 {
        if arg(args, 4) != 0 {
            return self.reg_code(ERROR_INVALID_PARAMETER);
        }
        let names = match self.registry.enum_subkeys_by_handle(arg(args, 0)) {
            Ok(names) => names,
            Err(e) => return self.reg_fail(e),
        };
        let Some(name) = names.get(arg(args, 1) as usize) else {
            return self.reg_code(ERROR_NO_MORE_ITEMS);
        };
        let name = name.clone();
        if let Err(code) = self.reg_write_enum_name(arg(args, 2), arg(args, 3), &name, wide) {
            return self.reg_code(code);
        }
        // No key class is modelled: report an empty class string.
        let class_ptr = arg(args, 5);
        let class_size_ptr = arg(args, 6);
        if class_size_ptr != 0 {
            let _ = self.write_u32_at(class_size_ptr, 0);
        }
        if class_ptr != 0 {
            if wide {
                let _ = self.memory.write_u16(class_ptr, 0);
            } else {
                let _ = self.memory.write_u8(class_ptr, 0);
            }
        }
        let time_ptr = arg(args, 7);
        if time_ptr != 0 {
            let _ = self.memory.write_u64(time_ptr, 0);
        }
        self.reg_ok()
    }

    // ----- WP2.4/WP2.5: process / library / threading / sync / time / string -

    /// Standardized failure return: `0` with `GetLastError` set.
    fn fail(&mut self, code: u32) -> u64 {
        self.last_error = code;
        0
    }

    /// Write a pointer-sized guest value (arch width).
    fn write_pointer(&mut self, ptr: u64, value: u64) -> Result<()> {
        match self.arch {
            GuestArch::X64 => self.memory.write_u64(ptr, value),
            GuestArch::X86 => self.memory.write_u32(ptr, value as u32),
        }
    }

    fn read_guest_string(&self, ptr: u64, wide: bool) -> Result<String> {
        if ptr == 0 {
            return Ok(String::new());
        }
        if wide {
            crate::string::read_wide_cstring(&self.memory, ptr, MAX_STRING)
        } else {
            self.read_cstring(ptr, MAX_STRING)
        }
    }

    fn optional_name_wide(&self, ptr: u64) -> Option<String> {
        if ptr == 0 {
            None
        } else {
            crate::string::read_wide_cstring(&self.memory, ptr, 260)
                .ok()
                .filter(|s| !s.is_empty())
        }
    }

    /// Cached real handle for our own process object.  `GetCurrentProcess`
    /// returns this (deviation from the `(HANDLE)-1` pseudo value; the
    /// pseudo value is also accepted everywhere via alias resolution).
    fn current_process_handle(&mut self) -> u64 {
        if let Some(h) = self.current_process_handle {
            if matches!(self.handles.get(h), Some(KernelObject::Process { .. })) {
                return h;
            }
        }
        let handle = self.handles.insert(KernelObject::Process {
            id: self.process_id,
            exit_code: self.exit_code_value,
        });
        self.current_process_handle = Some(handle);
        handle
    }

    /// Real handle for thread `tid` (existing `CreateThread` handle if any,
    /// else a freshly inserted/cached one).
    fn current_thread_handle(&mut self, tid: u32) -> u64 {
        let existing = self.threads.get(tid).map(|t| t.handle).filter(|&h| h != 0);
        if let Some(h) = existing {
            let thread_ok = match self.handles.get(h) {
                Some(KernelObject::Thread { id, .. }) => *id == tid,
                _ => false,
            };
            if thread_ok {
                return h;
            }
        }
        if let Some(&h) = self.current_thread_handles.get(&tid) {
            let thread_ok = match self.handles.get(h) {
                Some(KernelObject::Thread { id, .. }) => *id == tid,
                _ => false,
            };
            if thread_ok {
                return h;
            }
        }
        let (terminated, exit_code) = self.threads.get(tid).map_or((false, STILL_ACTIVE), |t| {
            (
                t.state == crate::threads::ThreadState::Terminated,
                t.exit_code,
            )
        });
        let handle = self.handles.insert(KernelObject::Thread {
            id: tid,
            terminated,
            exit_code,
        });
        self.current_thread_handles.insert(tid, handle);
        self.threads.set_handle(tid, handle);
        handle
    }

    /// Resolve pseudo-handles (`(HANDLE)-1` process / `(HANDLE)-2` thread)
    /// to real handles; all other values pass through unchanged.
    fn resolve_handle_alias(&mut self, handle: u64) -> u64 {
        match handle {
            PSEUDO_HANDLE_CURRENT_PROCESS => self.current_process_handle(),
            PSEUDO_HANDLE_CURRENT_THREAD => {
                let tid = self.threads.current_id();
                self.current_thread_handle(tid)
            }
            _ => handle,
        }
    }

    /// The single idempotent clean-shutdown transition (WP2.4): record the
    /// final exit code, terminate every thread (abandoning mutexes, running
    /// TLS destruction, signaling handles), expire parked waits in thread
    /// order, and emit `ProcessExiting` exactly once.  Later calls return
    /// the original exit code untouched.
    pub fn begin_clean_shutdown(&mut self, exit_code: u32) -> u32 {
        if let Some(existing) = self.exit_code_value {
            return existing;
        }
        self.exit_code_value = Some(exit_code);
        self.exited = true;
        if let Some(h) = self.current_process_handle {
            if let Some(KernelObject::Process {
                exit_code: stored, ..
            }) = self.handles.get_mut(h)
            {
                *stored = Some(exit_code);
            }
        }
        let thread_ids: Vec<u32> = self
            .threads
            .threads()
            .iter()
            .map(|thread| thread.id)
            .collect();
        for id in thread_ids {
            if self.terminate_thread_with_code(id, exit_code) {
                self.emit_trace(TraceEvent::ThreadTerminated {
                    thread_id: id,
                    exit_code,
                });
                self.push_scheduling(SchedulingRequest::ThreadTerminated {
                    thread_id: id,
                    exit_code,
                });
            }
        }
        let parked: Vec<u32> = self.pending_waits.keys().copied().collect();
        for tid in parked {
            self.expire_pending_wait(tid);
        }
        self.emit_trace(TraceEvent::ProcessExiting { exit_code });
        self.push_scheduling(SchedulingRequest::ProcessExiting { exit_code });
        exit_code
    }

    /// Host completion hook for a `CreateProcess` child: mark it exited
    /// with `exit_code`, terminate its initial thread, signal its process
    /// handle.  Returns `false` for an unknown or already-exited child.
    /// The session calls this when the child guest session finishes;
    /// `TerminateProcess` calls it for a forced exit.
    pub fn complete_child_process(&mut self, pid: u32, exit_code: u32) -> bool {
        let Some(index) = self.children.iter().position(|c| c.pid == pid) else {
            return false;
        };
        if self.children[index].exit_code.is_some() {
            return false;
        }
        let thread_id = self.children[index].thread_id;
        let process_handle = self.children[index].process_handle;
        self.children[index].exit_code = Some(exit_code);
        if process_handle != 0 {
            if let Some(KernelObject::Process {
                exit_code: stored, ..
            }) = self.handles.get_mut(process_handle)
            {
                *stored = Some(exit_code);
            }
        }
        self.terminate_thread_with_code(thread_id, exit_code);
        self.push_scheduling(SchedulingRequest::ChildProcessExited {
            process_id: pid,
            exit_code,
        });
        if process_handle != 0 {
            self.signal_object(process_handle, "process");
        }
        true
    }

    fn get_process_id(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        if handle == PSEUDO_HANDLE_CURRENT_PROCESS {
            self.last_error = 0;
            return u64::from(self.process_id);
        }
        let handle = self.resolve_handle_alias(handle);
        match self.handles.get(handle) {
            Some(KernelObject::Process { id, .. }) => {
                let id = *id;
                self.last_error = 0;
                u64::from(id)
            }
            _ => self.fail(ERROR_INVALID_HANDLE),
        }
    }

    fn open_process(&mut self, args: &[u64]) -> u64 {
        // (dwDesiredAccess, bInheritHandle, dwProcessId); access checks are
        // not modelled (single-process sandbox).
        let pid = arg(args, 2) as u32;
        if pid == self.process_id {
            let handle = self.current_process_handle();
            self.last_error = 0;
            return handle;
        }
        let child = self
            .children
            .iter()
            .find(|c| c.pid == pid)
            .map(|c| (c.process_handle, c.exit_code));
        let Some((process_handle, child_exit)) = child else {
            return self.fail(ERROR_INVALID_PARAMETER);
        };
        if process_handle != 0 {
            let process_ok = match self.handles.get(process_handle) {
                Some(KernelObject::Process { id, .. }) => *id == pid,
                _ => false,
            };
            if process_ok {
                self.last_error = 0;
                return process_handle;
            }
        }
        let handle = self.handles.insert(KernelObject::Process {
            id: pid,
            exit_code: child_exit,
        });
        if let Some(record) = self.children.iter_mut().find(|c| c.pid == pid) {
            record.process_handle = handle;
        }
        self.last_error = 0;
        handle
    }

    fn terminate_process(&mut self, args: &[u64]) -> u64 {
        let handle = self.resolve_handle_alias(arg(args, 0));
        let exit_code = arg(args, 1) as u32;
        let pid = match self.handles.get(handle) {
            Some(KernelObject::Process { id, .. }) => Some(*id),
            _ => None,
        };
        let Some(pid) = pid else {
            return self.fail(ERROR_INVALID_HANDLE);
        };
        if pid == self.process_id {
            self.begin_clean_shutdown(exit_code);
            self.last_error = 0;
            return 1;
        }
        if self.complete_child_process(pid, exit_code) {
            self.last_error = 0;
            1
        } else {
            self.fail(ERROR_INVALID_HANDLE)
        }
    }

    fn get_exit_code_process(&mut self, args: &[u64]) -> u64 {
        let out_ptr = arg(args, 1);
        if out_ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let handle = self.resolve_handle_alias(arg(args, 0));
        let pid = match self.handles.get(handle) {
            Some(KernelObject::Process { id, .. }) => Some(*id),
            _ => None,
        };
        let Some(pid) = pid else {
            return self.fail(ERROR_INVALID_HANDLE);
        };
        let code = if pid == self.process_id {
            self.exit_code_value.unwrap_or(STILL_ACTIVE)
        } else if let Some(child) = self.children.iter().find(|c| c.pid == pid) {
            child.exit_code.unwrap_or(STILL_ACTIVE)
        } else {
            match self.handles.get(handle) {
                Some(KernelObject::Process {
                    exit_code: Some(code),
                    ..
                }) => *code,
                _ => STILL_ACTIVE,
            }
        };
        if self.memory.write_u32(out_ptr, code).is_err() {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        self.last_error = 0;
        1
    }

    /// `CreateProcessA/W` (see `process.rs` module docs for the child
    /// model).  `lpStartupInfo` contents are ignored except that a NULL
    /// `lpProcessInformation` is accepted.
    #[allow(clippy::too_many_lines)]
    fn create_process(&mut self, args: &[u64], wide: bool) -> u64 {
        if self.exited {
            return self.fail(ERROR_INVALID_HANDLE);
        }
        let app_ptr = arg(args, 0);
        let cmd_ptr = arg(args, 1);
        let creation_flags = arg(args, 5) as u32;
        let env_ptr = arg(args, 6);
        let cwd_ptr = arg(args, 7);
        let info_ptr = arg(args, 9);
        let startup_ptr = arg(args, 8);
        if app_ptr == 0 && cmd_ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let app_name = match self.read_guest_string(app_ptr, wide) {
            Ok(s) => s,
            Err(e) => return self.map_error(e),
        };
        let command_line = if cmd_ptr == 0 {
            app_name.clone()
        } else {
            match self.read_guest_string(cmd_ptr, wide) {
                Ok(s) => s,
                Err(e) => return self.map_error(e),
            }
        };
        let executable = if !app_name.is_empty() {
            app_name
        } else {
            first_cmdline_token(&command_line)
        };
        if executable.is_empty() {
            return self.fail(ERROR_FILE_NOT_FOUND);
        }
        let current_directory = if cwd_ptr == 0 {
            self.current_directory.clone()
        } else {
            match self.read_guest_string(cwd_ptr, wide) {
                Ok(s) if !s.is_empty() => crate::path::normalize(&s),
                Ok(_) => self.current_directory.clone(),
                Err(e) => return self.map_error(e),
            }
        };
        let environment = if env_ptr != 0 {
            let unicode_block = wide || creation_flags & 0x04_00 != 0;
            match self.parse_environment_block(env_ptr, unicode_block) {
                Ok(env) => env,
                Err(e) => return self.map_error(e),
            }
        } else {
            // Inherit a snapshot of the parent environment.
            self.env.clone()
        };
        let pid = self.next_child_pid;
        self.next_child_pid = self.next_child_pid.saturating_add(1).max(5000);
        let creator = self.threads.current_id();
        let thread_id = match self.threads.create_thread(CreateThreadParams {
            name: "child-main".into(),
            start_address: 0,
            parameter: 0,
            stack_size: 0,
            creation_flags: 0,
            creator_thread_id: creator,
        }) {
            Ok(id) => id,
            Err(e) => return self.map_error(e),
        };
        let process_handle = self.handles.insert(KernelObject::Process {
            id: pid,
            exit_code: None,
        });
        let thread_handle = self.handles.insert(KernelObject::Thread {
            id: thread_id,
            terminated: false,
            exit_code: STILL_ACTIVE,
        });
        self.threads.set_handle(thread_id, thread_handle);
        self.current_thread_handles.insert(thread_id, thread_handle);
        // STARTUPINFO: inherit explicit standard handles when requested.
        let mut std_handles = [0u64; 3];
        if startup_ptr != 0 {
            let (flags_off, handles_off) = match self.arch {
                GuestArch::X64 => (60u64, 80u64),
                // x86 STARTUPINFO: dwFlags@44 (48 is wShowWindow),
                // hStdInput@56 (60 is hStdOutput).
                GuestArch::X86 => (44, 56),
            };
            let flags = self
                .memory
                .read_u32(startup_ptr + flags_off)
                .unwrap_or(0);
            if flags & 0x100 != 0 {
                let stride = if self.arch == GuestArch::X64 { 8 } else { 4 };
                for (index, slot) in std_handles.iter_mut().enumerate() {
                    let at = startup_ptr + handles_off + index as u64 * stride;
                    *slot = match self.arch {
                        GuestArch::X64 => self.memory.read_u64(at).unwrap_or(0),
                        GuestArch::X86 => u64::from(self.memory.read_u32(at).unwrap_or(0)),
                    };
                }
            }
        }
        self.children.push(ChildProcess {
            pid,
            executable,
            command_line,
            current_directory,
            environment,
            thread_id,
            process_handle,
            thread_handle,
            std_handles,
            exit_code: None,
        });
        if info_ptr != 0 {
            let (thread_off, pid_off, tid_off) = match self.arch {
                GuestArch::X64 => (8u64, 16u64, 20u64),
                GuestArch::X86 => (4u64, 8u64, 12u64),
            };
            let writes: Result<()> = (|| {
                self.write_pointer(info_ptr, process_handle)?;
                self.write_pointer(info_ptr + thread_off, thread_handle)?;
                self.memory.write_u32(info_ptr + pid_off, pid)?;
                self.memory.write_u32(info_ptr + tid_off, thread_id)
            })();
            if let Err(e) = writes {
                // Roll the half-created child back up.
                self.terminate_thread_with_code(thread_id, 0);
                let _ = self.handles.close(process_handle);
                let _ = self.handles.close(thread_handle);
                self.children.retain(|c| c.pid != pid);
                return self.map_error(e);
            }
        }
        self.last_error = 0;
        1
    }

    /// Parse a guest environment block (double-NUL terminated `KEY=VALUE`
    /// entries, ANSI or wide) into an [`Environment`].
    fn parse_environment_block(&self, ptr: u64, wide: bool) -> Result<Environment> {
        let mut env = Environment::new();
        if wide {
            let mut units: Vec<u16> = Vec::new();
            let mut saw_empty = false;
            for _ in 0..32_768 {
                let unit = self.memory.read_u16(ptr + units.len() as u64 * 2)?;
                units.push(unit);
                if unit == 0
                    && units
                        .get(units.len().saturating_sub(2))
                        .copied()
                        .unwrap_or(1)
                        == 0
                {
                    saw_empty = true;
                    break;
                }
            }
            if !saw_empty {
                return Err(NexError::InvalidConfig("unterminated env block"));
            }
            for entry in units.split(|&u| u == 0) {
                if entry.is_empty() {
                    continue;
                }
                let text: String = char::decode_utf16(entry.iter().copied())
                    .map(|r| r.unwrap_or('\u{FFFD}'))
                    .collect();
                if let Some((k, v)) = text.split_once('=') {
                    env.set(k, v);
                }
            }
            return Ok(env);
        }
        let mut bytes: Vec<u8> = Vec::new();
        let mut terminated = false;
        for _ in 0..32_768 {
            let byte = self.memory.read_u8(ptr + bytes.len() as u64)?;
            bytes.push(byte);
            if byte == 0
                && bytes
                    .get(bytes.len().saturating_sub(2))
                    .copied()
                    .unwrap_or(1)
                    == 0
            {
                terminated = true;
                break;
            }
        }
        if !terminated {
            return Err(NexError::InvalidConfig("unterminated env block"));
        }
        for entry in bytes.split(|&b| b == 0) {
            if entry.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(entry);
            if let Some((k, v)) = text.split_once('=') {
                env.set(k, v);
            }
        }
        Ok(env)
    }

    fn get_environment_variable_w(&mut self, args: &[u64]) -> u64 {
        let buffer = arg(args, 1);
        let capacity = arg(args, 2);
        let name = match self.read_guest_string(arg(args, 0), true) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        let Some(value) = self.env.get(&name).map(str::to_owned) else {
            self.last_error = ERROR_ENVVAR_NOT_FOUND;
            return 0;
        };
        let units: usize = value.encode_utf16().count();
        let required = units as u64 + 1;
        if buffer == 0 || capacity == 0 {
            self.last_error = 0;
            return required;
        }
        if capacity < required {
            self.last_error = ERROR_INSUFFICIENT_BUFFER;
            return required;
        }
        match crate::string::write_wide_cstring(&mut self.memory, buffer, &value) {
            Ok(_) => {
                self.last_error = 0;
                required - 1
            }
            Err(e) => self.map_error(e),
        }
    }

    fn set_environment_variable_w(&mut self, args: &[u64]) -> u64 {
        let name = match self.read_guest_string(arg(args, 0), true) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        let value_ptr = arg(args, 1);
        let value = match self.read_guest_string(value_ptr, true) {
            Ok(value) => value,
            Err(e) => return self.map_error(e),
        };
        if value.is_empty() || value_ptr == 0 {
            self.env.remove(&name);
        } else {
            self.env.set(&name, &value);
        }
        self.last_error = 0;
        1
    }

    fn get_current_directory(&mut self, args: &[u64], wide: bool) -> u64 {
        let buffer = arg(args, 0);
        let size = arg(args, 1);
        let dir = self.current_directory.clone();
        let len = if wide {
            dir.encode_utf16().count()
        } else {
            dir.len()
        } as u64;
        let required = len + 1;
        if buffer == 0 || size == 0 {
            self.last_error = 0;
            return required;
        }
        if size < required {
            self.last_error = ERROR_INSUFFICIENT_BUFFER;
            return required;
        }
        let result = if wide {
            crate::string::write_wide_cstring(&mut self.memory, buffer, &dir).map(|_| ())
        } else {
            self.write_cstring(buffer, &dir, size as usize).map(|_| ())
        };
        match result {
            Ok(()) => {
                self.last_error = 0;
                len
            }
            Err(e) => self.map_error(e),
        }
    }

    fn set_current_directory(&mut self, args: &[u64], wide: bool) -> u64 {
        let dir = match self.read_guest_string(arg(args, 0), wide) {
            Ok(dir) => dir,
            Err(e) => return self.map_error(e),
        };
        if dir.is_empty() || !self.set_current_directory_str(&dir) {
            return self.fail(ERROR_DIRECTORY);
        }
        self.last_error = 0;
        1
    }

    // ----- library family --------------------------------------------------

    fn load_library(&mut self, args: &[u64], wide: bool) -> u64 {
        let name = match self.read_guest_string(arg(args, 0), wide) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        if name.is_empty() {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let Some(base) = self.module_base(&name) else {
            return self.fail(ERROR_MOD_NOT_FOUND);
        };
        let count = self
            .module_refcounts
            .entry(normalize_module(&name))
            .or_insert(0);
        *count += 1;
        self.last_error = if *count > 1 { ERROR_ALREADY_EXISTS } else { 0 };
        base
    }

    fn free_library(&mut self, args: &[u64]) -> u64 {
        let base = arg(args, 0);
        let Some(module) = self
            .native_modules
            .iter()
            .find(|m| m.base == base)
            .map(|m| m.name.clone())
        else {
            return self.fail(ERROR_MOD_NOT_FOUND);
        };
        // Reference counts are tracked for diagnostics; built-in/native
        // registrations stay (the loader owns unloading).
        if let Some(count) = self.module_refcounts.get_mut(&normalize_module(&module)) {
            *count = count.saturating_sub(1);
        }
        self.last_error = 0;
        1
    }

    // ----- DLL search directories ------------------------------------------

    fn set_dll_directory(&mut self, args: &[u64], wide: bool) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            // NULL restores the standard search order.
            self.dll_search.set_dll_directory(None);
            self.last_error = 0;
            return 1;
        }
        let dir = match self.read_guest_string(ptr, wide) {
            Ok(dir) => dir,
            Err(e) => return self.map_error(e),
        };
        self.dll_search.set_dll_directory(Some(&dir));
        self.last_error = 0;
        1
    }

    fn get_dll_directory(&mut self, args: &[u64], wide: bool) -> u64 {
        let buffer = arg(args, 0);
        let size = arg(args, 1) as usize;
        let dir = self.dll_search.dll_directory().unwrap_or("").to_owned();
        let len = if wide {
            dir.encode_utf16().count()
        } else {
            dir.len()
        } as u64;
        let required = len + 1;
        if buffer == 0 || size == 0 {
            self.last_error = 0;
            // Query form: required size including the terminating NUL.
            return required;
        }
        if size < required as usize {
            self.last_error = ERROR_INSUFFICIENT_BUFFER;
            return required;
        }
        let result = if wide {
            crate::string::write_wide_cstring(&mut self.memory, buffer, &dir).map(|_| ())
        } else {
            self.write_cstring(buffer, &dir, size).map(|_| ())
        };
        match result {
            Ok(()) => {
                self.last_error = 0;
                len
            }
            Err(e) => self.map_error(e),
        }
    }

    fn add_dll_directory(&mut self, args: &[u64]) -> u64 {
        let dir = match self.read_guest_string(arg(args, 0), true) {
            Ok(dir) => dir,
            Err(e) => return self.map_error(e),
        };
        let cookie = self.dll_search.add_directory(&dir);
        if cookie == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        self.last_error = 0;
        cookie
    }

    fn remove_dll_directory(&mut self, args: &[u64]) -> u64 {
        if self.dll_search.remove_directory(arg(args, 0)) {
            self.last_error = 0;
            1
        } else {
            self.fail(ERROR_INVALID_PARAMETER)
        }
    }

    fn set_default_dll_directories(&mut self, args: &[u64]) -> u64 {
        if self.dll_search.set_default_directories(arg(args, 0) as u32) {
            self.last_error = 0;
            1
        } else {
            self.fail(ERROR_INVALID_PARAMETER)
        }
    }

    fn get_module_handle_w(&mut self, args: &[u64]) -> u64 {
        let name_ptr = arg(args, 0);
        if name_ptr == 0 {
            return self.main_module_base; // main executable
        }
        let name = match self.read_guest_string(name_ptr, true) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        if self.is_main_module_name(&name) {
            self.last_error = 0;
            return self.main_module_base;
        }
        if let Some(base) = self.module_base(&name) {
            self.last_error = 0;
            base
        } else {
            self.fail(ERROR_MOD_NOT_FOUND)
        }
    }

    fn get_module_file_name(&mut self, args: &[u64], wide: bool) -> u64 {
        let module = arg(args, 0);
        let buffer = arg(args, 1);
        let size = arg(args, 2) as usize;
        let path = if module == 0 {
            self.executable_path.clone()
        } else if let Some(m) = self.native_modules.iter().find(|m| m.base == module) {
            crate::library::module_guest_path(&m.name)
        } else {
            return self.fail(ERROR_INVALID_HANDLE);
        };
        if buffer == 0 || size == 0 {
            self.last_error = 0;
            return if wide {
                path.encode_utf16().count() as u64
            } else {
                path.len() as u64
            };
        }
        if wide {
            let units: Vec<u16> = path.encode_utf16().collect();
            let total = units.len() as u64;
            if size <= units.len() {
                // Truncated: size-1 units + NUL, return dwSize (Win32).
                let keep = size - 1;
                let result: Result<()> = (|| {
                    crate::string::write_wide(&mut self.memory, buffer, &units[..keep])?;
                    self.memory.write_u16(buffer + keep as u64 * 2, 0)
                })();
                return match result {
                    Ok(()) => {
                        self.last_error = ERROR_INSUFFICIENT_BUFFER;
                        size as u64
                    }
                    Err(e) => self.map_error(e),
                };
            }
            match crate::string::write_wide_cstring(&mut self.memory, buffer, &path) {
                Ok(_) => {
                    self.last_error = 0;
                    total
                }
                Err(e) => self.map_error(e),
            }
        } else if size <= path.len() {
            match self.write_cstring(buffer, &path, size) {
                Ok(_) => {
                    self.last_error = ERROR_INSUFFICIENT_BUFFER;
                    size as u64
                }
                Err(e) => self.map_error(e),
            }
        } else {
            match self.write_cstring(buffer, &path, size) {
                Ok(_) => {
                    self.last_error = 0;
                    path.len() as u64
                }
                Err(e) => self.map_error(e),
            }
        }
    }

    // ----- memory family additions -----------------------------------------

    fn virtual_query(&mut self, args: &[u64]) -> u64 {
        const MEM_FREE: u32 = 0x1_0000;
        const MEM_PRIVATE: u32 = 0x2_0000;
        let ptr = arg(args, 0);
        let buffer = arg(args, 1);
        let length = arg(args, 2) as usize;
        if buffer == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let needed = match self.arch {
            GuestArch::X86 => 28usize,
            GuestArch::X64 => 48usize,
        };
        if length != 0 && length < needed {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let page = self.memory.page_size();
        let (base, alloc_base, alloc_protect, region_size, state, protect, typ) =
            match self.memory.query(ptr) {
                Some(region) => (
                    region.base,
                    region.base,
                    if region.committed {
                        region.protect.as_win32()
                    } else {
                        0
                    },
                    region.size,
                    if region.committed {
                        MEM_COMMIT
                    } else {
                        MEM_RESERVE
                    },
                    region.protect.as_win32(),
                    MEM_PRIVATE,
                ),
                None => (
                    ptr & !(page - 1),
                    0,
                    0,
                    0x1_0000,
                    MEM_FREE,
                    PAGE_NOACCESS,
                    0,
                ),
            };
        let writes: Result<()> = (|| match self.arch {
            GuestArch::X86 => {
                self.memory.write_u32(buffer, base as u32)?;
                self.memory.write_u32(buffer + 4, alloc_base as u32)?;
                self.memory.write_u32(buffer + 8, alloc_protect)?;
                self.memory.write_u32(buffer + 12, region_size as u32)?;
                self.memory.write_u32(buffer + 16, state)?;
                self.memory.write_u32(buffer + 20, protect)?;
                self.memory.write_u32(buffer + 24, typ)
            }
            GuestArch::X64 => {
                self.memory.write_u64(buffer, base)?;
                self.memory.write_u64(buffer + 8, alloc_base)?;
                self.memory.write_u32(buffer + 16, alloc_protect)?;
                self.memory.write_u64(buffer + 24, region_size)?;
                self.memory.write_u32(buffer + 32, state)?;
                self.memory.write_u32(buffer + 36, protect)?;
                self.memory.write_u32(buffer + 40, typ)
            }
        })();
        match writes {
            Ok(()) => {
                self.last_error = 0;
                needed as u64
            }
            Err(e) => self.map_error(e),
        }
    }

    fn global_memory_status_ex(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        // MEMORYSTATUSEX is 64 bytes; honor a guest-provided dwLength.
        let declared = self.memory.read_u32(ptr).unwrap_or(0);
        if declared != 0 && declared < 64 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let total_virtual: u64 = match self.arch {
            GuestArch::X86 => 0x7FFE_FFFF,
            GuestArch::X64 => 0x0000_7FFF_FFFF_FFFF,
        };
        let writes: Result<()> = (|| {
            self.memory.write_u32(ptr, 64)?;
            self.memory.write_u32(ptr + 4, 0)?; // dwMemoryLoad %
            self.memory.write_u64(ptr + 8, 0x8000_0000)?; // total phys 2 GiB
            self.memory.write_u64(ptr + 16, 0x4000_0000)?; // avail phys 1 GiB
            self.memory.write_u64(ptr + 24, 0x8000_0000)?; // total page file
            self.memory.write_u64(ptr + 32, 0x4000_0000)?; // avail page file
            self.memory.write_u64(ptr + 40, total_virtual)?;
            self.memory.write_u64(ptr + 48, total_virtual - 0x10_0000)?;
            self.memory.write_u64(ptr + 56, 0)
        })();
        match writes {
            Ok(()) => {
                self.last_error = 0;
                1
            }
            Err(e) => self.map_error(e),
        }
    }

    // ----- threading family additions ---------------------------------------

    fn get_thread_id(&mut self, args: &[u64]) -> u64 {
        match self.thread_id_from_handle(arg(args, 0)) {
            Some(id) => {
                self.last_error = 0;
                u64::from(id)
            }
            None => self.fail(ERROR_INVALID_HANDLE),
        }
    }

    fn set_thread_priority(&mut self, args: &[u64]) -> u64 {
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            return self.fail(ERROR_INVALID_HANDLE);
        };
        let priority = arg(args, 1) as u32 as i32;
        match self.threads.set_priority(tid, priority) {
            Some(stored) => {
                self.emit_trace(TraceEvent::ThreadPriorityChanged {
                    thread_id: tid,
                    priority: stored,
                });
                self.last_error = 0;
                1
            }
            None => self.fail(ERROR_INVALID_HANDLE),
        }
    }

    fn get_thread_priority(&mut self, args: &[u64]) -> u64 {
        match self
            .thread_id_from_handle(arg(args, 0))
            .and_then(|tid| self.threads.priority(tid))
        {
            Some(priority) => {
                self.last_error = 0;
                u64::from(priority as u32)
            }
            None => {
                // Win32 returns THREAD_PRIORITY_ERROR_RETURN (INT_MAX).
                self.last_error = ERROR_INVALID_HANDLE;
                u64::from(i32::MAX as u32)
            }
        }
    }

    fn switch_to_thread(&mut self) -> u64 {
        let tid = self.threads.current_id();
        self.push_scheduling(SchedulingRequest::Yield { thread_id: tid });
        self.last_error = 0;
        1
    }

    fn set_thread_description(&mut self, args: &[u64]) -> u64 {
        // HRESULT API: S_OK (0) on success, E_INVALIDARG on failure.
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0x8007_0057;
        };
        let text = match self.read_guest_string(arg(args, 1), true) {
            Ok(text) => text,
            Err(_) => {
                self.last_error = ERROR_INVALID_PARAMETER;
                return 0x8007_0057;
            }
        };
        if self.threads.set_name(tid, &text) {
            self.last_error = 0;
            0
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
            0x8007_0057
        }
    }

    fn get_thread_description(&mut self, args: &[u64]) -> u64 {
        // HRESULT API; the string is allocated on the default heap and the
        // guest owns freeing it (leaked by design in this runtime).
        let Some(tid) = self.thread_id_from_handle(arg(args, 0)) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0x8007_0057;
        };
        let out_ptr = arg(args, 1);
        if out_ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0x8007_0057;
        }
        let name = self
            .threads
            .get(tid)
            .map_or_else(String::new, |t| t.name.clone());
        let bytes = (name.encode_utf16().count() as u64 + 1) * 2;
        let default_heap = self.heap.default_handle();
        let address = match self.heap.alloc(default_heap, bytes) {
            Ok(address) => address,
            Err(_) => {
                self.last_error = ERROR_NOT_ENOUGH_MEMORY;
                return 0x8007_000E;
            }
        };
        if crate::string::write_wide_cstring(&mut self.memory, address, &name).is_err()
            || self.write_pointer(out_ptr, address).is_err()
        {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0x8007_0057;
        }
        self.last_error = 0;
        0
    }

    fn queue_user_work_item(&mut self, args: &[u64]) -> u64 {
        let callback = arg(args, 0);
        let parameter = arg(args, 1);
        let flags = arg(args, 2);
        if callback == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        self.push_scheduling(SchedulingRequest::WorkItemQueued {
            callback,
            parameter,
            flags,
        });
        self.emit_trace(TraceEvent::WorkItemQueued {
            callback,
            parameter,
            flags,
        });
        self.last_error = 0;
        1
    }

    // ----- sync family additions ---------------------------------------------

    fn pulse_event(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        if SyncManager::pulse_event(&mut self.handles, handle) {
            self.signal_object(handle, "event");
            self.last_error = 0;
            1
        } else {
            self.fail(ERROR_INVALID_HANDLE)
        }
    }

    /// `OpenEvent/Mutex/Semaphore`: resolve a creation-time name to the
    /// existing object of the matching kind (the same handle value is
    /// returned; use `DuplicateHandle` for an independent handle).
    fn open_named(&mut self, args: &[u64], name_index: usize, wide: bool, kind: &str) -> u64 {
        let name_ptr = arg(args, name_index);
        if name_ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let name = match self.read_guest_string(name_ptr, wide) {
            Ok(name) => name,
            Err(e) => return self.map_error(e),
        };
        if name.is_empty() {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let Some(&handle) = self.named_objects.get(&name) else {
            return self.fail(ERROR_FILE_NOT_FOUND);
        };
        let matches_kind = match (kind, self.handles.get(handle)) {
            ("event", Some(KernelObject::Event { .. })) => true,
            ("mutex", Some(KernelObject::Mutex { .. })) => true,
            ("semaphore", Some(KernelObject::Semaphore { .. })) => true,
            _ => false,
        };
        if !matches_kind {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        self.last_error = 0;
        handle
    }

    fn duplicate_handle(&mut self, args: &[u64]) -> u64 {
        let src_process = arg(args, 0);
        let src_raw = arg(args, 1);
        let out_ptr = arg(args, 3);
        if out_ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        // Source-process must be us (pseudo, 0, or one of our process
        // handles); cross-process duplication is not modelled.
        let src_process_ok = src_process == 0 || src_process == PSEUDO_HANDLE_CURRENT_PROCESS;
        let src_process_resolved = self.resolve_handle_alias(src_process);
        let src_process_ok = src_process_ok
            || matches!(
                self.handles.get(src_process_resolved),
                Some(KernelObject::Process { .. })
            );
        if !src_process_ok {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let src = self.resolve_handle_alias(src_raw);
        // Alias duplication: the new handle shares the same kernel object.
        let Some(new_handle) = self.handles.duplicate(src) else {
            return self.fail(ERROR_INVALID_HANDLE);
        };
        // Files/registry keep their own handle-keyed maps: register
        // the alias there too so ReadFile/Reg* work on the duplicate
        // (previously only the canonical handle was usable).
        let canonical = self.handles.canonical(src);
        self.files.register_alias(new_handle, canonical);
        self.registry.register_alias(new_handle, canonical);
        if let Some(state) = self.tokens.get(&canonical).cloned() {
            self.tokens.insert(new_handle, state);
        }
        if self.write_pointer(out_ptr, new_handle).is_err() {
            let _ = self.handles.close(new_handle);
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        self.last_error = 0;
        1
    }

    // ----- time family --------------------------------------------------------

    pub(crate) fn tick_count_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn query_performance_counter(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        let nanos = self.start.elapsed().as_nanos();
        let freq = u128::from(crate::time::performance_frequency());
        let value = u64::try_from(nanos * freq / 1_000_000_000).unwrap_or(u64::MAX);
        match self.memory.write_u64(ptr, value) {
            Ok(()) => {
                self.last_error = 0;
                1
            }
            Err(e) => self.map_error(e),
        }
    }

    fn query_performance_frequency(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            return self.fail(ERROR_INVALID_PARAMETER);
        }
        match self
            .memory
            .write_u64(ptr, crate::time::performance_frequency())
        {
            Ok(()) => {
                self.last_error = 0;
                1
            }
            Err(e) => self.map_error(e),
        }
    }

    fn get_system_time_as_file_time(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let filetime = crate::time::unix_ms_to_filetime(crate::time::unix_time_ms_now());
        match crate::time::write_filetime(&mut self.memory, ptr, filetime) {
            Ok(()) => {
                self.last_error = 0;
                0
            }
            Err(e) => self.map_error(e),
        }
    }

    fn get_system_time(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let t = crate::time::break_down_utc(crate::time::unix_time_ms_now());
        match crate::time::write_systemtime(&mut self.memory, ptr, &t) {
            Ok(()) => {
                self.last_error = 0;
                0
            }
            Err(e) => self.map_error(e),
        }
    }

    // ----- string family additions ----------------------------------------------

    fn wide_char_to_multi_byte(&mut self, args: &[u64]) -> u64 {
        let code_page = arg(args, 0) as u32;
        if code_page != CP_ACP && code_page != CP_UTF8 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let source = arg(args, 2);
        let source_len = arg(args, 3) as i32;
        let destination = arg(args, 4);
        let capacity = arg(args, 5) as i32;
        if source_len == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let include_null = source_len == -1;
        let units: Vec<u16> = if source_len > 0 {
            let mut v = Vec::with_capacity(source_len as usize);
            for i in 0..source_len as u64 {
                match self.memory.read_u16(source.saturating_add(i * 2)) {
                    Ok(u) => v.push(u),
                    Err(e) => return self.map_error(e),
                }
            }
            v
        } else {
            match crate::string::read_wide_cstring(&self.memory, source, MAX_STRING) {
                Ok(text) => text.encode_utf16().collect(),
                Err(e) => return self.map_error(e),
            }
        };
        let bytes = match crate::string::wide_to_multi_byte(code_page, &units, include_null) {
            Ok(bytes) => bytes,
            Err(e) => {
                self.last_error = e.last_error();
                return 0;
            }
        };
        let needed = bytes.len() as u64;
        if destination == 0 || capacity <= 0 {
            self.last_error = 0;
            return needed;
        }
        if (capacity as u64) < needed {
            self.last_error = ERROR_INSUFFICIENT_BUFFER;
            return 0;
        }
        match self.memory.write(destination, &bytes) {
            Ok(()) => {
                self.last_error = 0;
                needed
            }
            Err(e) => self.map_error(e),
        }
    }

    // ----- WP1.5: no host blocking + scheduling requests -------------------

    /// `Sleep(dwMilliseconds)`.  **No host blocking**: emits a scheduling
    /// request; `Sleep(0)` requests a yield.
    fn sleep(&mut self, args: &[u64]) -> u64 {
        let ms = arg(args, 0);
        let tid = self.threads.current_id();
        if ms == 0 {
            self.push_scheduling(SchedulingRequest::Yield { thread_id: tid });
        } else {
            self.push_scheduling(SchedulingRequest::Sleep {
                thread_id: tid,
                duration_ms: ms,
            });
        }
        self.last_error = 0;
        0
    }

    /// `WaitForSingleObject`.  **No host blocking**: if the object is not
    /// satisfied immediately, a [`SchedulingRequest::Wait`] is emitted for
    /// the core and `WAIT_TIMEOUT` is returned for this call; the core
    /// re-evaluates on [`SchedulingRequest::Notify`].
    fn wait_for_single_object(&mut self, args: &[u64]) -> u64 {
        let h = self.resolve_handle_alias(arg(args, 0));
        let timeout_ms = arg(args, 1) as u32;
        let tid = self.threads.current_id();
        let handles = vec![h];
        self.emit_trace(TraceEvent::WaitStarted {
            thread_id: tid,
            handles: handles.clone(),
            wait_all: false,
            timeout_ms,
        });
        match self
            .sync
            .wait_nonblocking(&mut self.handles, h, tid, timeout_ms)
        {
            WaitOutcome::Ready(code) => {
                self.finish_wait_satisfied(tid, code, Some(0), &handles);
                u64::from(code)
            }
            WaitOutcome::Failed => {
                self.pending_waits.remove(&tid);
                self.last_error = ERROR_INVALID_HANDLE;
                self.emit_trace(TraceEvent::WaitFailed {
                    thread_id: tid,
                    handles,
                    last_error: ERROR_INVALID_HANDLE,
                });
                u64::from(WAIT_FAILED)
            }
            WaitOutcome::Timeout => {
                self.pending_waits.remove(&tid);
                self.last_error = 0;
                self.emit_trace(TraceEvent::WaitTimedOut {
                    thread_id: tid,
                    handles,
                });
                u64::from(WAIT_TIMEOUT)
            }
            WaitOutcome::Pending => {
                // No host blocking: ask the core to park this thread.
                self.last_error = 0;
                self.emit_wait_request(tid, handles, false, timeout_ms);
                u64::from(WAIT_TIMEOUT)
            }
        }
    }

    /// `WaitForMultipleObjects(nCount, lpHandles, bWaitAll, dwMilliseconds)`.
    fn wait_for_multiple_objects(&mut self, args: &[u64]) -> u64 {
        let count = arg(args, 0) as usize;
        let handles_ptr = arg(args, 1);
        let wait_all = arg(args, 2) != 0;
        let timeout_ms = arg(args, 3) as u32;
        let tid = self.threads.current_id();
        // WAIT_FAILED for bad counts, invalid handles, or unreadable arrays.
        let hs = match self.read_handle_array(handles_ptr, count) {
            Ok(hs) => hs,
            Err(()) => {
                self.last_error = ERROR_INVALID_HANDLE;
                self.emit_trace(TraceEvent::WaitFailed {
                    thread_id: tid,
                    handles: Vec::new(),
                    last_error: ERROR_INVALID_HANDLE,
                });
                return u64::from(WAIT_FAILED);
            }
        };
        self.emit_trace(TraceEvent::WaitStarted {
            thread_id: tid,
            handles: hs.clone(),
            wait_all,
            timeout_ms,
        });
        match self
            .sync
            .wait_multiple_nonblocking(&mut self.handles, &hs, tid, wait_all, timeout_ms)
        {
            WaitMultiple::Ready(code) => {
                let abandoned_index = if crate::sync::result_is_abandoned(code) {
                    Some((code - WAIT_ABANDONED) as usize)
                } else {
                    None
                };
                let satisfied_index = if (WAIT_OBJECT_0..WAIT_ABANDONED).contains(&code) {
                    Some((code - WAIT_OBJECT_0) as usize)
                } else {
                    None
                };
                let index = abandoned_index.or(satisfied_index);
                self.finish_wait_satisfied(tid, code, index, &hs);
                u64::from(code)
            }
            WaitMultiple::Failed => {
                self.pending_waits.remove(&tid);
                self.last_error = ERROR_INVALID_HANDLE;
                self.emit_trace(TraceEvent::WaitFailed {
                    thread_id: tid,
                    handles: hs,
                    last_error: ERROR_INVALID_HANDLE,
                });
                u64::from(WAIT_FAILED)
            }
            WaitMultiple::Timeout => {
                self.pending_waits.remove(&tid);
                self.last_error = 0;
                self.emit_trace(TraceEvent::WaitTimedOut {
                    thread_id: tid,
                    handles: hs,
                });
                u64::from(WAIT_TIMEOUT)
            }
            WaitMultiple::Pending => {
                self.last_error = 0;
                self.emit_wait_request(tid, hs, wait_all, timeout_ms);
                u64::from(WAIT_TIMEOUT)
            }
        }
    }

    /// USER32 `MsgWaitForMultipleObjects` helper: the object-array wait
    /// half of the call (message-queue wake bits are checked by the caller).
    pub(crate) fn user32_wait_objects(
        &mut self,
        count: usize,
        handles_ptr: u64,
        wait_all: bool,
        timeout_ms: u32,
    ) -> u64 {
        self.wait_for_multiple_objects(&[
            count as u64,
            handles_ptr,
            u64::from(wait_all),
            u64::from(timeout_ms),
        ])
    }

    fn finish_wait_satisfied(
        &mut self,
        tid: u32,
        code: u32,
        index: Option<usize>,
        handles: &[u64],
    ) {
        self.last_error = 0;
        self.pending_waits.remove(&tid);
        self.threads.unblock(tid);
        if crate::sync::result_is_abandoned(code) {
            // WAIT_ABANDONED + n reports the abandoned mutex index.
            let idx = if code == WAIT_ABANDONED {
                index
            } else {
                Some((code - WAIT_ABANDONED) as usize)
            };
            let handle = idx.and_then(|i| handles.get(i).copied()).unwrap_or(0);
            self.emit_trace(TraceEvent::WaitAbandoned {
                thread_id: tid,
                handle,
                index: idx,
            });
        }
        self.emit_trace(TraceEvent::WaitSatisfied {
            thread_id: tid,
            result: code,
            index,
        });
    }

    fn emit_wait_request(&mut self, tid: u32, handles: Vec<u64>, wait_all: bool, timeout_ms: u32) {
        let request = WaitRequest {
            thread_id: tid,
            handles,
            wait_all,
            timeout_ms,
        };
        // Record the park for wait-chain diagnostics; the core mirrors it
        // into its scheduler (host never blocks).
        self.pending_waits.insert(tid, request.clone());
        self.push_scheduling(SchedulingRequest::Wait(request.clone()));
        self.emit_trace(TraceEvent::WaitBlocked { request });
        // WAIT_TIMEOUT is returned to the guest now; the core re-evaluates.
    }

    /// Parked guest waits keyed by (windows) thread id, in thread order.
    #[must_use]
    pub fn pending_waits(&self) -> &BTreeMap<u32, WaitRequest> {
        &self.pending_waits
    }

    /// Cancel a parked wait without satisfying it (host clock expiry or
    /// core decision): removes the record, unblocks the thread in the
    /// thread table, and traces `WaitExpired`.  Returns the cancelled
    /// request, if any.
    pub fn expire_pending_wait(&mut self, tid: u32) -> Option<WaitRequest> {
        let request = self.pending_waits.remove(&tid)?;
        self.threads.unblock(tid);
        self.emit_trace(TraceEvent::WaitExpired {
            thread_id: tid,
            handles: request.handles.clone(),
        });
        Some(request)
    }

    /// Whether thread `tid`'s parked wait is satisfiable right now
    /// (non-consuming peek).  Used by the core on `Notify` to decide
    /// which parked threads to make ready again.
    #[must_use]
    pub fn pending_wait_satisfied(&self, tid: u32) -> bool {
        match self.pending_waits.get(&tid) {
            Some(req) => {
                SyncManager::peek_wait_multiple(&self.handles, &req.handles, tid, req.wait_all)
            }
            None => false,
        }
    }

    /// Wait-chain snapshot: every parked thread with per-handle object
    /// snapshots and current satisfiability (nothing is consumed).
    #[must_use]
    pub fn wait_chain(&self) -> Vec<WaitChainEntry> {
        self.pending_waits
            .iter()
            .map(|(&tid, req)| WaitChainEntry {
                thread_id: tid,
                handles: req.handles.clone(),
                wait_all: req.wait_all,
                timeout_ms: req.timeout_ms,
                objects: req
                    .handles
                    .iter()
                    .map(|&h| SyncManager::describe(&self.handles, h))
                    .collect(),
                satisfied_now: SyncManager::peek_wait_multiple(
                    &self.handles,
                    &req.handles,
                    tid,
                    req.wait_all,
                ),
            })
            .collect()
    }

    /// Detect wait cycles: each returned cycle is a thread-id loop
    /// `A → B → … → A` formed by parked threads waiting on thread handles
    /// of other parked threads.  Empty when the wait graph is acyclic.
    #[must_use]
    pub fn wait_chain_cycles(&self) -> Vec<Vec<u32>> {
        use std::collections::HashMap;
        let chain = self.wait_chain();
        let mut edges: HashMap<u32, Vec<u32>> = HashMap::new();
        for entry in &chain {
            let targets: Vec<u32> = entry
                .objects
                .iter()
                .filter_map(|o| o.as_ref().and_then(HandleSnapshot::waited_thread))
                .filter(|t| *t != entry.thread_id)
                .collect();
            edges.insert(entry.thread_id, targets);
        }
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            White,
            Gray,
            Black,
        }
        fn visit(
            node: u32,
            edges: &std::collections::HashMap<u32, Vec<u32>>,
            marks: &mut std::collections::HashMap<u32, Mark>,
            stack: &mut Vec<u32>,
            cycles: &mut Vec<Vec<u32>>,
        ) {
            marks.insert(node, Mark::Gray);
            stack.push(node);
            if let Some(targets) = edges.get(&node) {
                for &next in targets {
                    match marks.get(&next).copied().unwrap_or(Mark::White) {
                        Mark::Gray => {
                            if let Some(pos) = stack.iter().position(|&n| n == next) {
                                let mut cycle = stack[pos..].to_vec();
                                cycle.push(next);
                                if !cycles.contains(&cycle) {
                                    cycles.push(cycle);
                                }
                            }
                        }
                        Mark::White => {
                            if edges.contains_key(&next) {
                                visit(next, edges, marks, stack, cycles);
                            }
                        }
                        Mark::Black => {}
                    }
                }
            }
            stack.pop();
            marks.insert(node, Mark::Black);
        }
        let mut marks = HashMap::new();
        let mut cycles = Vec::new();
        let starts: Vec<u32> = edges.keys().copied().collect();
        for start in starts {
            if marks.get(&start).copied().unwrap_or(Mark::White) == Mark::White {
                let mut stack = Vec::new();
                visit(start, &edges, &mut marks, &mut stack, &mut cycles);
            }
        }
        cycles
    }

    /// A waitable object changed state; notify scheduling consumers.
    fn signal_object(&mut self, handle: u64, kind: &'static str) {
        self.push_scheduling(SchedulingRequest::Notify { handle });
        self.emit_trace(TraceEvent::ObjectSignaled { handle, kind });
    }

    /// Queue an explicit scheduling request for the core.
    fn push_scheduling(&mut self, request: SchedulingRequest) {
        self.scheduling_requests.push(request);
    }

    /// Record that a message was queued so the core wakes `GetMessage`
    /// waiters.
    pub(crate) fn notify_message_queued(&mut self) {
        self.push_scheduling(SchedulingRequest::MessageQueued);
    }

    /// Drain all pending scheduling requests in order.  The core calls this
    /// after every API dispatch.
    pub fn take_scheduling_requests(&mut self) -> Vec<SchedulingRequest> {
        std::mem::take(&mut self.scheduling_requests)
    }

    /// Pending scheduling requests without draining.
    #[must_use]
    pub fn scheduling_requests(&self) -> &[SchedulingRequest] {
        &self.scheduling_requests
    }

    /// Install (or clear) a trace hook invoked for every [`TraceEvent`].
    pub fn set_trace_hook(&mut self, hook: Option<TraceHook>) {
        self.trace_hook = hook;
    }

    /// Thread/wait transition trace log (oldest first).
    #[must_use]
    pub fn trace_log(&self) -> &[TraceEvent] {
        &self.trace_log
    }

    /// Clear the trace log (the hook, if any, is unaffected).
    pub fn clear_trace_log(&mut self) {
        self.trace_log.clear();
    }

    /// Emit a thread/wait transition to the log and hook.
    fn emit_trace(&mut self, event: TraceEvent) {
        self.trace_log.push(event.clone());
        if let Some(hook) = self.trace_hook.as_mut() {
            (hook.0)(&event);
        }
    }

    /// Read `count` guest handles from `ptr`.  Handle width follows the
    /// guest architecture (8 bytes on X64, 4 on X86).
    fn read_handle_array(&mut self, ptr: u64, count: usize) -> std::result::Result<Vec<u64>, ()> {
        if count == 0 || count > crate::sync::MAXIMUM_WAIT_OBJECTS as usize {
            return Err(());
        }
        if ptr == 0 {
            return Err(());
        }
        let width = u64::from(self.arch.bytes());
        let mut hs = Vec::with_capacity(count);
        for i in 0..count {
            let addr = ptr + i as u64 * width;
            let handle = match self.arch {
                GuestArch::X64 => self.memory.read_u64(addr),
                GuestArch::X86 => self.memory.read_u32(addr).map(u64::from),
            };
            match handle {
                Ok(h) => hs.push(self.resolve_handle_alias(h)),
                Err(_) => return Err(()),
            }
        }
        Ok(hs)
    }

    // ----- helpers -------------------------------------------------------

    fn optional_name(&self, ptr: u64) -> Option<String> {
        if ptr == 0 {
            None
        } else {
            self.read_cstring(ptr, 260).ok().filter(|s| !s.is_empty())
        }
    }

    fn reuse_named(&self, name: &Option<String>) -> Option<u64> {
        name.as_ref()
            .and_then(|name| self.named_objects.get(name).copied())
    }

    fn remember_name(&mut self, name: Option<String>, handle: u64) {
        if let Some(name) = name {
            self.named_objects.insert(name, handle);
        }
    }

    fn zero_fill(&mut self, address: u64, length: u64) {
        // Ensure guest backing for (possibly grown) heap ranges: commit
        // inside an existing reservation, else reserve+commit afresh.
        {
            let page = self.memory.page_size();
            let base = address - address % page;
            let end = (address + length).next_multiple_of(page);
            if self
                .memory
                .commit(base, end - base, Protect::ReadWrite)
                .is_err()
            {
                // The range may extend past the end of an existing
                // reservation (a grown heap arena): a whole-range commit
                // requires a single covering reservation, and reserving
                // the whole range fails on overlap with that reservation.
                // Commit/reserve page by page instead so the tail pages
                // beyond the reservation become committed.
                for page_addr in (base..end).step_by(page.max(1) as usize) {
                    if self
                        .memory
                        .commit(page_addr, page, Protect::ReadWrite)
                        .is_err()
                    {
                        let _ = self.memory.reserve(page_addr, page);
                        let _ = self.memory.commit(page_addr, page, Protect::ReadWrite);
                    }
                }
            }
        }
        let zeros = [0u8; 4096];
        let mut cursor = address;
        let mut remaining = length;
        while remaining > 0 {
            let count = remaining.min(zeros.len() as u64) as usize;
            if self.memory.write(cursor, &zeros[..count]).is_err() {
                break;
            }
            cursor += count as u64;
            remaining -= count as u64;
        }
    }

    fn read_bytes(&self, address: u64, length: u64) -> Result<Vec<u8>> {
        let len = usize::try_from(length).map_err(|_| NexError::InvalidAddress(address))?;
        // Chunked validated read (HIGH-1): the old code reserved the
        // full guest length BEFORE validating the range, so an invalid
        // pointer with a huge length forced a multi-GB host allocation
        // (reachable via pipe WriteFile / RegSetValueEx / BCrypt).
        // Reading 64 KiB at a time validates each page of guest memory
        // before committing host memory for it.
        const CHUNK: usize = 64 * 1024;
        let mut bytes = Vec::new();
        let mut offset = 0usize;
        while offset < len {
            let count = CHUNK.min(len - offset);
            let at = address
                .checked_add(offset as u64)
                .ok_or(NexError::InvalidAddress(address))?;
            let mut buf = vec![0u8; count];
            self.memory.read(at, &mut buf)?;
            bytes.extend_from_slice(&buf);
            offset += count;
        }
        Ok(bytes)
    }

    fn read_cstring(&self, address: u64, max: usize) -> Result<String> {
        self.memory.read_cstring(address, max)
    }

    fn write_cstring(&mut self, address: u64, text: &str, max: usize) -> Result<usize> {
        if max == 0 {
            return Err(NexError::InvalidConfig("zero-length string buffer"));
        }
        let mut bytes = Vec::with_capacity(max.min(MAX_STRING));
        bytes.extend_from_slice(text.as_bytes());
        if bytes.len() >= max {
            bytes.truncate(max - 1);
        }
        bytes.push(0);
        self.memory.write(address, &bytes)?;
        Ok(bytes.len())
    }

    fn map_error(&mut self, error: NexError) -> u64 {
        self.last_error = match error {
            NexError::AccessDenied | NexError::InvalidAddress(_) => ERROR_ACCESS_DENIED,
            NexError::OutOfMemory => ERROR_NOT_ENOUGH_MEMORY,
            _ => ERROR_INVALID_PARAMETER,
        };
        0
    }
}

impl Win32 {
    /// Additional Kernel32 surface reached for real game/MSVC imports. These
    /// names are dispatched directly (rather than through [`ApiFn`]) because
    /// they are a compatibility tail beyond the documented subset; unknown
    /// names still fall through to the precise dispatch diagnostics.
    fn dispatch_kernel32_extra(&mut self, module: &str, name: &str, args: &[u64]) -> Option<u64> {
        let module_key = normalize_module(module);
        if !(matches!(
            module_key.as_str(),
            "kernel32" | "kernelbase" | "ntdll" | "winmm" | "shell32" | "bcrypt" | "crypt32"
        ) || module_key.starts_with("api-ms-win-core-")
            || module_key.starts_with("api-ms-win-security-")
            || module_key.starts_with("api-ms-win-eventing-"))
        {
            return None;
        }
        let key = normalize_export(name);
        let result = match key.as_str() {
            // WinMM multimedia timer surface used by media/game loops.
            "timegetdevcaps" => {
                // MMRESULT timeGetDevCaps(LPTIMECAPS ptc, UINT cbtc): the
                // struct pointer is the first argument and the buffer size
                // (8 for TIMECAPS) the second.
                let ptr = arg(args, 0);
                let cb = arg(args, 1);
                if ptr != 0 {
                    if cb >= 4 {
                        let _ = self.memory.write_u32(ptr, 1); // wPeriodMin
                    }
                    if cb >= 8 {
                        let _ = self.memory.write_u32(ptr + 4, 2); // wPeriodMax
                    }
                }
                0 // MMSYSERR_NOERROR
            }
            "commandlinetoargvw" => self.command_line_to_argv_w(args),
            "getfileinformationbyhandle" => {
                // BY_HANDLE_FILE_INFORMATION (56 bytes): attrs, 3x FILETIME,
                // size hi/lo, link count, file index hi/lo.
                let handle = arg(args, 0);
                let buf = arg(args, 1);
                match self.files.handle_info(handle) {
                    Some((_, info)) => {
                        if buf == 0 {
                            self.last_error = ERROR_INVALID_PARAMETER;
                            return Some(0);
                        }
                        let _ = self.memory.write(buf, &[0u8; 56]);
                        let attrs: u32 = if info.is_dir {
                            0x10
                        } else if info.readonly {
                            0x21
                        } else {
                            0x20
                        };
                        let ft = ((info.mtime_unix.max(0) as u64) + 11_644_473_600) * 10_000_000;
                        let _ = self.memory.write_u32(buf, attrs);
                        let _ = self.memory.write_u64(buf + 8, ft);
                        let _ = self.memory.write_u64(buf + 16, ft);
                        let _ = self.memory.write_u64(buf + 24, ft);
                        let _ = self.memory.write_u32(buf + 32, (info.size >> 32) as u32);
                        let _ = self.memory.write_u32(buf + 36, info.size as u32);
                        let _ = self.memory.write_u32(buf + 40, 1);
                        self.last_error = 0;
                        1
                    }
                    None => {
                        self.last_error = 6; // ERROR_INVALID_HANDLE
                        0
                    }
                }
            }
            "createsemaphoreexw" => self.create_semaphore_w(args),
            "createsemaphoreexa" => self.create_semaphore(args),
            "bcryptgenrandom" => {
                // BCryptGenRandom(hAlgorithm, pbBuffer, cbBuffer, dwFlags):
                // fill with deterministic pseudo-random bytes (xorshift
                // seeded from the process id + tick count); STATUS_SUCCESS.
                let buf = arg(args, 1);
                let count = arg(args, 2) as usize;
                let mut state = (self.process_id as u64)
                    ^ self.start.elapsed().as_nanos() as u64
                    ^ 0x9e37_79b9_7f4a_7c15;
                if state == 0 {
                    state = 0x2545_f491_4f6c_dd1d;
                }
                let mut bytes = vec![0u8; count.min(1 << 20)];
                for b in &mut bytes {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *b = (state >> 56) as u8;
                }
                let _ = self.memory.write(buf, &bytes);
                0
            }
            "certopensystemstorea" | "certopensystemstorew" | "certopenstore" => {
                self.cert_open_store()
            }
            "certclosestore" => self.cert_close_store(arg(args, 0)),
            "certcreatecertificatecontext" => {
                self.cert_create_context(arg(args, 0), arg(args, 1), arg(args, 2))
            }
            "certenumcertificatesinstore" => {
                self.cert_enum_in_store(arg(args, 0), arg(args, 1))
            }
            "certaddencodedcertificatetostore" => self.cert_add_encoded_to_store(
                arg(args, 0),
                arg(args, 1),
                arg(args, 2),
                arg(args, 3),
                arg(args, 4),
                arg(args, 5),
            ),
            "certaddcertificatecontexttostore" => self.cert_add_context_to_store(
                arg(args, 0),
                arg(args, 1),
                arg(args, 2),
                arg(args, 3),
            ),
            "certduplicatecertificatecontext" => self.cert_duplicate_context(arg(args, 0)),
            "certaddstoretocollection" => self.cert_add_store_to_collection(args),
            "certcontrolstore" => self.cert_control_store(args),
            "certfreecertificatechain" => self.cert_free_certificate_chain(args),
            "certgetenhancedkeyusage" => self.cert_get_enhanced_key_usage(args),
            "cryptprotectmemory" => self.crypt_protect_memory(args),
            "cryptunprotectmemory" => self.crypt_protect_memory(args),
            "bcryptderivekeypbkdf2" => self.bcrypt_derive_pbkdf2(args),
            "certfreecertificatecontext" => {
                self.cert_free_context(arg(args, 0));
                1
            }
            // Chain building and policy verification remain approximations.
            "certfindcertificateinstore" | "certgetcertificatechain" => 0,
            "certverifycertificatechainpolicy" => 1,
            "bcryptopenalgorithmprovider" => {
                // BCryptOpenAlgorithmProvider(phAlgorithm, pszAlgId, ...).
                let out = arg(args, 0);
                let alg_ptr = arg(args, 1);
                let alg_name = self.read_cstring(alg_ptr, 128).unwrap_or_default();
                let algid = match alg_name.to_ascii_uppercase().as_str() {
                    "SHA1" => 0x8004,
                    "SHA256" => 0x800C,
                    "SHA512" => 0x800E,
                    "MD5" => 0x8003,
                    "AES" => 0xAE50,
                    _ => 0,
                };
                if algid == 0 {
                    if out != 0 {
                        self.write_ptr(out, 0);
                    }
                    0xC000_00BB // STATUS_NOT_SUPPORTED
                } else {
                    let id = self.next_crypto;
                    self.next_crypto += 1;
                    self.crypto_providers.insert(id, algid);
                    if algid == 0xAE50 {
                        // CNG's default chaining mode for block ciphers is CBC.
                        self.bcrypt_provider_modes.insert(id, 1);
                    }
                    if out != 0 {
                        self.write_ptr(out, id);
                    }
                    0
                }
            }
            "bcryptclosealgorithmprovider" => {
                self.crypto_providers.remove(&arg(args, 0));
                0
            }
            "bcryptcreatehash" => {
                // BCryptCreateHash(hAlgorithm, phHash, ...).
                let provider = arg(args, 0);
                let out = arg(args, 1);
                let algid = self.crypto_providers.get(&provider).copied().unwrap_or(0x8004);
                let id = self.next_crypto;
                self.next_crypto += 1;
                self.crypto_hashes.insert(id, (algid, Vec::new()));
                if out != 0 {
                    self.write_ptr(out, id);
                }
                0
            }
            "bcrypthashdata" => {
                let id = arg(args, 0);
                let data = arg(args, 1);
                let len = arg(args, 2).min(1 << 24);
                if self.crypto_hashes.contains_key(&id) {
                    let mut bytes = vec![0u8; len as usize];
                    if self.memory.read(data, &mut bytes).is_ok() {
                        if let Some((_, buffer)) = self.crypto_hashes.get_mut(&id) {
                            buffer.extend_from_slice(&bytes);
                        }
                    }
                }
                0
            }
            "bcryptfinishhash" => {
                let id = arg(args, 0);
                let out = arg(args, 1);
                let out_len = arg(args, 2) as usize;
                let Some((algid, data)) = self
                    .crypto_hashes
                    .get(&id)
                    .map(|(a, d)| (*a, d.clone()))
                else {
                    return Some(0xC000_0008); // STATUS_INVALID_HANDLE
                };
                let Some(digest) = crypto_digest(algid, &data) else {
                    return Some(0xC000_00BB); // STATUS_NOT_SUPPORTED
                };
                let count = out_len.min(digest.len());
                if out != 0 && count > 0 {
                    let _ = self.memory.write(out, &digest[..count]);
                }
                0
            }
            "bcryptdestroyhash" => {
                self.crypto_hashes.remove(&arg(args, 0));
                0
            }
            "bcryptgeneratesymmetrickey" => {
                // BCryptGenerateSymmetricKey(hAlgorithm, phKey, pbKeyObject,
                //   cbKeyObject, pbSecret, cbSecret, dwFlags).
                let provider = arg(args, 0);
                let out = arg(args, 1);
                let secret = arg(args, 4);
                let secret_len = arg(args, 5).min(1024);
                if self.crypto_providers.get(&provider).copied() != Some(0xAE50) {
                    return Some(0xC000_00BB); // STATUS_NOT_SUPPORTED
                }
                if out == 0 {
                    return Some(0xC000_000D); // STATUS_INVALID_PARAMETER
                }
                let mut bytes = vec![0u8; secret_len as usize];
                if secret_len > 0 && self.memory.read(secret, &mut bytes).is_err() {
                    return Some(0xC000_000D);
                }
                let Some(key) = crate::aes::AesKey::new(&bytes) else {
                    return Some(0xC000_000D);
                };
                let id = self.next_crypto;
                self.next_crypto += 1;
                let mode = self.bcrypt_provider_modes.get(&provider).copied().unwrap_or(1);
                self.bcrypt_keys.insert(id, (key, bytes));
                self.bcrypt_key_modes.insert(id, mode);
                self.write_ptr(out, id);
                0
            }
            "bcryptimportkey" => {
                // BCryptImportKey(hAlgorithm, hImportKey, pszBlobType, phKey,
                //   pbKeyObject, cbKeyObject, pbInput, cbInput, dwFlags).
                let provider = arg(args, 0);
                let blob_type = self.read_guest_string(arg(args, 2), true).unwrap_or_default();
                let out = arg(args, 3);
                let input = arg(args, 6);
                let input_len = arg(args, 7).min(1024);
                if self.crypto_providers.get(&provider).copied() != Some(0xAE50) {
                    return Some(0xC000_00BB);
                }
                if out == 0 || input == 0 || input_len == 0 {
                    return Some(0xC000_000D);
                }
                let mut blob = vec![0u8; input_len as usize];
                if self.memory.read(input, &mut blob).is_err() {
                    return Some(0xC000_000D);
                }
                let raw = if blob_type.eq_ignore_ascii_case("KeyDataBlob") {
                    if blob.len() < 12
                        || u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]) != 0x3142_444B
                    {
                        return Some(0xC000_000D);
                    }
                    let key_len =
                        u32::from_le_bytes([blob[8], blob[9], blob[10], blob[11]]) as usize;
                    if blob.len() < 12 + key_len {
                        return Some(0xC000_000D);
                    }
                    blob[12..12 + key_len].to_vec()
                } else if blob_type.is_empty() {
                    blob
                } else {
                    return Some(0xC000_00BB);
                };
                let Some(key) = crate::aes::AesKey::new(&raw) else {
                    return Some(0xC000_000D);
                };
                let id = self.next_crypto;
                self.next_crypto += 1;
                let mode = self.bcrypt_provider_modes.get(&provider).copied().unwrap_or(1);
                self.bcrypt_keys.insert(id, (key, raw));
                self.bcrypt_key_modes.insert(id, mode);
                self.write_ptr(out, id);
                0
            }
            "bcryptexportkey" => {
                // BCryptExportKey(hKey, hExportKey, pszBlobType, pbOutput,
                //   cbOutput, pcbResult, dwFlags).
                let key_handle = arg(args, 0);
                let blob_type = self.read_guest_string(arg(args, 2), true).unwrap_or_default();
                let output = arg(args, 3);
                let output_len = arg(args, 4);
                let result_ptr = arg(args, 5);
                let Some((_, raw)) = self.bcrypt_keys.get(&key_handle) else {
                    return Some(0xC000_0008); // STATUS_INVALID_HANDLE
                };
                if !blob_type.is_empty() && !blob_type.eq_ignore_ascii_case("KeyDataBlob") {
                    return Some(0xC000_00BB);
                }
                let needed = 12 + raw.len() as u64;
                if output == 0 || output_len < needed {
                    if result_ptr != 0 {
                        let _ = self.memory.write_u32(result_ptr, needed as u32);
                    }
                    return Some(0xC000_0023); // STATUS_BUFFER_TOO_SMALL
                }
                let mut blob = Vec::with_capacity(needed as usize);
                blob.extend_from_slice(&0x3142_444Bu32.to_le_bytes()); // "KDB1"
                blob.extend_from_slice(&1u32.to_le_bytes());
                blob.extend_from_slice(&(raw.len() as u32).to_le_bytes());
                blob.extend_from_slice(raw);
                let _ = self.memory.write(output, &blob);
                if result_ptr != 0 {
                    let _ = self.memory.write_u32(result_ptr, needed as u32);
                }
                0
            }
            "bcryptencrypt" | "bcryptdecrypt" => {
                // BCryptEncrypt/Decrypt(hKey, pbInput, cbInput, pPaddingInfo,
                //   pbIV, cbIV, pbOutput, cbOutput, pcbResult, dwFlags).
                let encrypt = key == "bcryptencrypt";
                let key_handle = arg(args, 0);
                let input = arg(args, 1);
                let input_len = arg(args, 2).min(1 << 24);
                let iv_ptr = arg(args, 4);
                let iv_len = arg(args, 5);
                let output = arg(args, 6);
                let output_len = arg(args, 7);
                let result_ptr = arg(args, 8);
                let flags = arg(args, 9) as u32;
                let Some((key, _)) = self.bcrypt_keys.get(&key_handle).cloned() else {
                    return Some(0xC000_0008);
                };
                let mode = self.bcrypt_key_modes.get(&key_handle).copied().unwrap_or(0);
                if input_len > 0 && input == 0 {
                    return Some(0xC000_000D);
                }
                let mut bytes = vec![0u8; input_len as usize];
                if input_len > 0 && self.memory.read(input, &mut bytes).is_err() {
                    return Some(0xC000_000D);
                }
                let padding = flags & 1 != 0; // BCRYPT_BLOCK_PADDING
                let mut data = if encrypt && padding {
                    crate::aes::pkcs7_pad(&bytes)
                } else {
                    if bytes.len() % 16 != 0 {
                        return Some(0xC000_0206); // STATUS_INVALID_BUFFER_SIZE
                    }
                    bytes
                };
                let mut iv = [0u8; 16];
                if mode == 1 && iv_ptr != 0 && iv_len >= 16 {
                    let _ = self.memory.read(iv_ptr, &mut iv);
                }
                if mode == 1 {
                    if encrypt {
                        key.encrypt_cbc(&mut iv, &mut data);
                    } else {
                        key.decrypt_cbc(&mut iv, &mut data);
                    }
                    if iv_ptr != 0 && iv_len >= 16 {
                        let _ = self.memory.write(iv_ptr, &iv);
                    }
                } else if encrypt {
                    key.encrypt_ecb(&mut data);
                } else {
                    key.decrypt_ecb(&mut data);
                }
                if !encrypt && padding {
                    let Some(unpadded) = crate::aes::pkcs7_unpad(&data) else {
                        return Some(0xC000_000D);
                    };
                    data = unpadded;
                }
                if output == 0 || output_len < data.len() as u64 {
                    if result_ptr != 0 {
                        let _ = self.memory.write_u32(result_ptr, data.len() as u32);
                    }
                    return Some(0xC000_0023); // STATUS_BUFFER_TOO_SMALL
                }
                if !data.is_empty() {
                    let _ = self.memory.write(output, &data);
                }
                if result_ptr != 0 {
                    let _ = self.memory.write_u32(result_ptr, data.len() as u32);
                }
                0
            }
            "bcryptdestroykey" => {
                let handle = arg(args, 0);
                self.bcrypt_keys.remove(&handle);
                self.bcrypt_key_modes.remove(&handle);
                0
            }
            "bcryptsetproperty" => {
                // BCryptSetProperty(hObject, pszProperty, pbInput, cbInput,
                //   dwFlags). Only the chaining mode of AES keys/providers
                // is modelled.
                let object = arg(args, 0);
                let property = self.read_guest_string(arg(args, 1), true).unwrap_or_default();
                if !property.eq_ignore_ascii_case("ChainingMode") {
                    return Some(0xC000_00BB);
                }
                let value = self.read_guest_string(arg(args, 2), true).unwrap_or_default();
                let mode = if value.eq_ignore_ascii_case("ChainingModeCBC") {
                    1
                } else if value.eq_ignore_ascii_case("ChainingModeECB") {
                    0
                } else {
                    return Some(0xC000_00BB); // CFB/GCM/CTS are not modelled
                };
                if self.bcrypt_keys.contains_key(&object) {
                    self.bcrypt_key_modes.insert(object, mode);
                } else if self.crypto_providers.contains_key(&object) {
                    self.bcrypt_provider_modes.insert(object, mode);
                } else {
                    return Some(0xC000_0008);
                }
                0
            }
            "bcryptgetproperty" => {
                // BCryptGetProperty(hObject, pszProperty, pbOutput, cbOutput,
                //                    pcbResult, dwFlags).
                let object = arg(args, 0);
                let property = self.read_cstring(arg(args, 1), 64).unwrap_or_default();
                let out = arg(args, 2);
                let out_len = arg(args, 3);
                let result = arg(args, 4);
                let hash_alg = self.crypto_hashes.get(&object).map(|(alg, _)| *alg);
                let key_bits = self.bcrypt_keys.get(&object).map(|(_, raw)| raw.len() as u32 * 8);
                let provider_alg = self.crypto_providers.get(&object).copied();
                let value: Option<u32> = if property.eq_ignore_ascii_case("HashDigestLength") {
                    match hash_alg.or(provider_alg) {
                        Some(0x8003) => Some(16),
                        Some(0x8004) => Some(20),
                        _ => None,
                    }
                } else if property.eq_ignore_ascii_case("BlockLength") {
                    if key_bits.is_some() || provider_alg == Some(0xAE50) {
                        Some(16)
                    } else {
                        None
                    }
                } else if property.eq_ignore_ascii_case("KeyLength") {
                    key_bits
                } else if property.eq_ignore_ascii_case("ObjectLength") {
                    if key_bits.is_some() {
                        Some(16)
                    } else {
                        None
                    }
                } else {
                    None
                };
                match value {
                    Some(value) => {
                        if out != 0 && out_len >= 4 {
                            let _ = self.memory.write_u32(out, value);
                        }
                        if result != 0 {
                            let _ = self.memory.write_u32(result, 4);
                        }
                        0
                    }
                    None => 0xC000_00BB, // STATUS_NOT_SUPPORTED
                }
            }
            // One version identity is shared by RtlGetVersion, GetVersionEx
            // and GetVersion; the implementation lives in `k32misc`.
            "getversionexa" | "getversionexw" => {
                crate::k32misc::get_version_ex(self, args, key == "getversionexa")
            }
            "formatmessagea" | "formatmessagew" => {
                // Minimal FormatMessage: system message table for common
                // codes we emit; ALLOCATE_BUFFER honored.
                let wide = key == "formatmessagew";
                let flags = arg(args, 0) as u32;
                let message_id = arg(args, 2) as u32;
                let out_ptr = arg(args, 4);
                let out_size = arg(args, 5);
                let text: String = match message_id {
                    2 => "The system cannot find the file specified.".to_owned(),
                    3 => "The system cannot find the path specified.".to_owned(),
                    5 => "Access is denied.".to_owned(),
                    6 => "The handle is invalid.".to_owned(),
                    87 => "The parameter is incorrect.".to_owned(),
                    122 => "The data area passed to a system call is too small.".to_owned(),
                    127 => "The specified procedure could not be found.".to_owned(),
                    183 => "Cannot create a file when that file already exists.".to_owned(),
                    317 => "The system cannot find message text for message number 0x%x in the message file for %hs.".to_owned(),
                    _ => {
                        self.last_error = 317; // ERROR_MR_MID_NOT_FOUND
                        return Some(0);
                    }
                };
                let text = format!("{text}\r\n");
                if flags & 0x100 != 0 {
                    // FORMAT_MESSAGE_ALLOCATE_BUFFER: lpBuffer is LPWSTR*/LPSTR*.
                    let units: Vec<u16> = text.encode_utf16().collect();
                    let byte_len = ((units.len() + 1) * if wide { 2 } else { 1 }) as u64;
                    let alloc = self.heap.alloc(self.heap.default_handle(), byte_len.max(1));
                    match alloc {
                        Ok(ptr) => {
                            if wide {
                                for (i, u) in units.iter().enumerate() {
                                    let _ = self.memory.write_u16(ptr + i as u64 * 2, *u);
                                }
                                let _ = self.memory.write_u16(ptr + units.len() as u64 * 2, 0);
                            } else {
                                let _ = self.memory.write(ptr, text.as_bytes());
                                let _ = self.memory.write_u8(ptr + text.len() as u64, 0);
                            }
                            let _ = if wide {
                                self.memory.write_u64(out_ptr, ptr)
                            } else {
                                self.memory.write_u32(out_ptr, ptr as u32)
                            };
                            units.len() as u64
                        }
                        Err(e) => self.map_error(e),
                    }
                } else if out_ptr == 0 || out_size == 0 {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    0
                } else if wide {
                    let units: Vec<u16> = text.encode_utf16().collect();
                    let keep = (units.len()).min((out_size as usize).saturating_sub(1));
                    for (i, u) in units.iter().take(keep).enumerate() {
                        let _ = self.memory.write_u16(out_ptr + i as u64 * 2, *u);
                    }
                    let _ = self.memory.write_u16(out_ptr + keep as u64 * 2, 0);
                    keep as u64
                } else {
                    let keep = text.len().min((out_size as usize).saturating_sub(1));
                    let _ = self.memory.write(out_ptr, &text.as_bytes()[..keep]);
                    let _ = self.memory.write_u8(out_ptr + keep as u64, 0);
                    keep as u64
                }
            }
            "getlogicalprocessorinformationex" => self.get_logical_processor_information_ex(args),
            "getlogicalprocessorinformation" => self.get_logical_processor_information(args),
            "outputdebugstringw" => {
                match self.read_guest_string(arg(args, 0), true) {
                    Ok(text) => {
                        if self.debug_log.len() >= DEBUG_LOG_LIMIT {
                            self.debug_log.remove(0);
                        }
                        self.debug_log.push(text);
                        self.last_error = 0;
                    }
                    Err(_) => {
                        self.last_error = ERROR_INVALID_PARAMETER;
                    }
                }
                0
            }
            "timegettime" => u64::from(self.tick_count_ms() as u32),
            "localalloc" => self.local_alloc(args),
            "localfree" => self.local_free(args),
            "localrealloc" => self.local_realloc(args),
            "localsize" => self
                .heap
                .block_size(self.heap.default_handle(), arg(args, 0))
                .unwrap_or(0),
            "globalalloc" => self.local_alloc(args),
            "globalfree" => self.local_free(args),
            "globalrealloc" => self.local_realloc(args),
            "globalsize" => self
                .heap
                .block_size(self.heap.default_handle(), arg(args, 0))
                .unwrap_or(0),
            "versetconditionmask" => {
                // Field index = bit position of the type mask; each field
                // is 3 bits holding the condition code.
                let mut mask = arg(args, 0);
                let type_mask = arg(args, 1) as u32;
                let condition = arg(args, 2) & 7;
                for shift in 0..8u32 {
                    if type_mask & (1 << shift) != 0 {
                        mask &= !(7u64 << (shift * 3));
                        mask |= condition << (shift * 3);
                    }
                }
                return Some(mask);
            }
            "verifyversioninfow" | "verifyversioninfoa" => {
                // Report Windows 10.0 (build 19045) service pack 0.
                let ptr = arg(args, 0);
                let type_mask = arg(args, 1) as u32;
                let cond_mask = arg(args, 2);
                let actual: [u64; 8] = [10, 0, 19045, 2, 0, 0, 0, 1];
                let mut ok = true;
                if ptr == 0 {
                    ok = false;
                } else {
                    // Field offsets in OSVERSIONINFOEX (W and A layouts
                    // share the numeric prefix): major +4, minor +8,
                    // build +12, platform +16, servpack major/minor are
                    // WORDs after the 128-char CSDVersion string.
                    let wide = key.as_str().ends_with('w');
                    let csd_chars = if wide { 128 } else { 128 };
                    let sp_off = 20 + csd_chars * if wide { 2 } else { 1 };
                    let read32 = |off: u64| self.memory.read_u32(ptr + off).unwrap_or(0) as u64;
                    let read16 = |off: u64| self.memory.read_u16(ptr + off).unwrap_or(0) as u64;
                    let fields: [u64; 8] = [
                        read32(4),
                        read32(8),
                        read32(12),
                        read32(16),
                        read16(sp_off),
                        read16(sp_off + 2),
                        0,
                        1,
                    ];
                    for idx in 0..8u32 {
                        if type_mask & (1 << idx) == 0 {
                            continue;
                        }
                        let cond = (cond_mask >> (idx * 3)) & 7;
                        let want = fields[idx as usize];
                        let have = actual[idx as usize];
                        let pass = match cond {
                            1 => have == want,
                            2 => have > want,
                            3 => have >= want,
                            4 => have < want,
                            5 => have <= want,
                            _ => true,
                        };
                        if !pass {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    self.last_error = 0;
                    return Some(1);
                }
                self.last_error = 73; // ERROR_OLD_WIN_VERSION-ish failure
                return Some(0);
            }
            "getuserdefaultuilanguage" => return Some(0x0409),
            "isdebuggerpresent" => return Some(0),
            "isprocessorfeaturepresent" => {
                return Some(u64::from(matches!(
                    arg(args, 0),
                    6 | 10 | 13 | 20 | 21 | 26 | 39
                )));
            }
            "getstartupinfow" => self.get_startup_info(args, true),
            "getstartupinfoa" => self.get_startup_info(args, false),
            "setunhandledexceptionfilter" => {
                let previous = self.unhandled_exception_filter;
                self.unhandled_exception_filter = arg(args, 0);
                return Some(previous);
            }
            "unhandledexceptionfilter" => {
                return Some(u64::from(self.unhandled_exception_filter != 0));
            }
            "waitforsingleobjectex" => {
                return Some(self.wait_for_single_object(&[arg(args, 0), arg(args, 1)]));
            }
            "initializecriticalsection" => {
                self.init_critical_section(arg(args, 0), 0);
                0
            }
            "initializecriticalsectionandspincount" => {
                self.init_critical_section(arg(args, 0), arg(args, 1) as u32);
                // Returns TRUE on success (unlike the void InitializeCriticalSection).
                1
            }
            "disablethreadlibrarycalls" => {
                // No per-thread detach notifications are modelled for this
                // module; reporting success is the documented outcome.
                1
            }
            "entercriticalsection" => {
                self.enter_critical_section(arg(args, 0), false);
                0
            }
            "tryentercriticalsection" => u64::from(self.enter_critical_section(arg(args, 0), true)),
            "leavecriticalsection" => {
                self.leave_critical_section(arg(args, 0));
                0
            }
            "deletecriticalsection" => {
                self.critical_sections.remove(&arg(args, 0));
                self.write_critical_section(arg(args, 0), 0, 0, 0);
                0
            }
            "flsalloc" => {
                // FLS_OUT_OF_ORDER (0xffffffff) on failure; the guest
                // destructor callback is not invoked by this layer.
                let slot = self.tls.alloc();
                if slot == u32::MAX {
                    self.last_error = ERROR_NOT_ENOUGH_MEMORY;
                } else {
                    self.last_error = 0;
                }
                u64::from(slot)
            }
            "flsgetvalue" => {
                let slot = arg(args, 0) as u32;
                let tid = self.threads.current_id();
                if !self.tls.is_allocated(slot) {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    0
                } else {
                    self.last_error = 0;
                    self.tls.get_value(tid, slot)
                }
            }
            "flssetvalue" => {
                let slot = arg(args, 0) as u32;
                let tid = self.threads.current_id();
                if self.tls.set_value(tid, slot, arg(args, 1)) {
                    self.last_error = 0;
                    1
                } else {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    0
                }
            }
            "flsfree" => {
                let slot = arg(args, 0) as u32;
                if self.tls.free(slot) {
                    self.last_error = 0;
                    1
                } else {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    0
                }
            }
            "setcriticalsectionspincount" => {
                self.set_critical_spin(arg(args, 0), arg(args, 1) as u32)
            }
            "initializeslisthead" => {
                let size = self.arch.bytes() as usize * 2;
                let _ = self.memory.write(arg(args, 0), &vec![0u8; size]);
                0
            }
            "interlockedpushentryslist" => self.slist_push(arg(args, 0), arg(args, 1)),
            "interlockedpopentryslist" => self.slist_pop(arg(args, 0)),
            "interlockedflushslist" => self.slist_flush(arg(args, 0)),
            "querydepthslist" => self.slist_depth(arg(args, 0)),
            "findfirstfilew" => self.find_first_file(args, true),
            "findfirstfilea" => self.find_first_file(args, false),
            "findnextfilew" => self.find_next_file(args, true),
            "findnextfilea" => self.find_next_file(args, false),
            "findclose" => {
                let handle = arg(args, 0);
                if self.find_handles.remove(&handle).is_some() {
                    let _ = self.handles.close(handle);
                    self.last_error = 0;
                    1
                } else {
                    self.last_error = ERROR_INVALID_HANDLE;
                    0
                }
            }
            _ => return None,
        };
        Some(result)
    }

    fn local_alloc(&mut self, args: &[u64]) -> u64 {
        let size = arg(args, 1);
        let handle = self.heap.default_handle();
        match self.heap.alloc(handle, size) {
            Ok(address) => {
                let length = self.heap.block_size(handle, address).unwrap_or(size);
                self.zero_fill(address, length);
                self.last_error = 0;
                address
            }
            Err(error) => self.map_error(error),
        }
    }

    fn local_free(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            self.last_error = 0;
            return 0;
        }
        if self.heap.free(self.heap.default_handle(), ptr) {
            self.last_error = 0;
            0
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
            ptr
        }
    }

    /// `GetLogicalProcessorInformationEx(RelationType, Buffer, Size)`:
    /// report a small fixed topology (4 processor cores in group 0).
    /// Size-query protocol: NULL/too-small buffer returns FALSE with
    /// `ERROR_INSUFFICIENT_BUFFER` and the required byte count.
    fn get_logical_processor_information_ex(&mut self, args: &[u64]) -> u64 {
        let relation = arg(args, 0) as u32;
        let buffer = arg(args, 1);
        let size_ptr = arg(args, 2);
        if size_ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        // Entries: RelationProcessorCore (40 bytes each). RelationAll
        // (0xffff) also yields a RelationGroup header entry (16 bytes)
        // first, mirroring real enumeration order.
        let mut entries: Vec<u8> = Vec::new();
        if relation == 0xffff || relation == 4 {
            entries.extend_from_slice(&4u32.to_le_bytes()); // RelationGroup
            entries.extend_from_slice(&16u32.to_le_bytes()); // Size
            entries.extend_from_slice(&0u32.to_le_bytes()); // GroupNumber
            entries.extend_from_slice(&0u32.to_le_bytes()); // reserved
        }
        if relation == 0xffff || relation == 0 {
            for _ in 0..4 {
                let mut e = Vec::with_capacity(40);
                e.extend_from_slice(&0u32.to_le_bytes()); // RelationProcessorCore
                e.extend_from_slice(&40u32.to_le_bytes()); // Size
                e.extend_from_slice(&1u32.to_le_bytes()); // Flags = LTP_PC_FULL_CORE
                e.push(0); // EfficiencyClass
                e.resize(40, 0); // Reserved tail
                entries.extend_from_slice(&e);
            }
        }
        let required = entries.len() as u64;
        let provided = u64::from(self.memory.read_u32(size_ptr).unwrap_or(0));
        if buffer == 0 || provided < required {
            let _ = self.memory.write_u32(size_ptr, required as u32);
            self.last_error = 122; // ERROR_INSUFFICIENT_BUFFER
            return 0;
        }
        if self.memory.write(buffer, &entries).is_err() {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = self.memory.write_u32(size_ptr, required as u32);
        self.last_error = 0;
        1
    }

    /// `GetLogicalProcessorInformation(Buffer, Size)` (pre-Ex form):
    /// same size protocol with 48-byte `SYSTEM_LOGICAL_PROCESSOR_INFORMATION`
    /// entries (one per core).
    fn get_logical_processor_information(&mut self, args: &[u64]) -> u64 {
        let buffer = arg(args, 0);
        let size_ptr = arg(args, 1);
        if size_ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let mut entries: Vec<u8> = Vec::new();
        for i in 0..4u64 {
            entries.extend_from_slice(&(1u64 << i).to_le_bytes()); // ProcessorMask
            entries.extend_from_slice(&0u32.to_le_bytes()); // RelationProcessorCore
            entries.extend_from_slice(&1u32.to_le_bytes()); // ProcessorCoreFlags
            entries.resize(entries.len() + 36, 0); // reserved
        }
        let required = entries.len() as u64;
        let provided = u64::from(self.memory.read_u32(size_ptr).unwrap_or(0));
        if buffer == 0 || provided < required {
            let _ = self.memory.write_u32(size_ptr, required as u32);
            self.last_error = 122;
            return 0;
        }
        if self.memory.write(buffer, &entries).is_err() {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = self.memory.write_u32(size_ptr, required as u32);
        self.last_error = 0;
        1
    }

    /// `CommandLineToArgvW(lpCmdLine, pNumArgs)` (SHELL32): parse the wide
    /// command line into a `LocalAlloc` block holding the `LPWSTR` array
    /// followed by the token strings, and store the token count in
    /// `*pNumArgs`. The caller releases the block with `LocalFree`.
    fn command_line_to_argv_w(&mut self, args: &[u64]) -> u64 {
        let cmd_ptr = arg(args, 0);
        let num_ptr = arg(args, 1);
        if cmd_ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let text = match self.read_guest_string(cmd_ptr, true) {
            Ok(text) => text,
            Err(error) => return self.map_error(error),
        };
        // MSVC-style tokenization: whitespace splits outside quotes, a
        // quote toggles quoted mode and is removed, and a run of
        // backslashes before a quote halves (with a literal quote when the
        // run is odd).
        let chars: Vec<char> = text.chars().collect();
        let mut tokens: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut has_token = false;
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let mut backslashes = 0usize;
                while i < chars.len() && chars[i] == '\\' {
                    backslashes += 1;
                    i += 1;
                }
                if i < chars.len() && chars[i] == '"' {
                    for _ in 0..backslashes / 2 {
                        current.push('\\');
                    }
                    if backslashes % 2 == 1 {
                        current.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                    has_token = true;
                    i += 1;
                } else {
                    for _ in 0..backslashes {
                        current.push('\\');
                    }
                    has_token = true;
                }
                continue;
            }
            if c == '"' {
                in_quotes = !in_quotes;
                has_token = true;
                i += 1;
                continue;
            }
            if (c == ' ' || c == '\t') && !in_quotes {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
                i += 1;
                continue;
            }
            current.push(c);
            has_token = true;
            i += 1;
        }
        if has_token {
            tokens.push(current);
        }
        if tokens.is_empty() {
            tokens.push(String::new());
        }
        let ptr_size: u64 = match self.arch {
            GuestArch::X64 => 8,
            GuestArch::X86 => 4,
        };
        let array_bytes = (tokens.len() as u64 + 1) * ptr_size;
        let data_offset = array_bytes.next_multiple_of(ptr_size);
        let mut total = data_offset;
        for token in &tokens {
            total += ((token.encode_utf16().count() as u64) + 1) * 2;
        }
        let handle = self.heap.default_handle();
        let base = match self.heap.alloc(handle, total) {
            Ok(address) => address,
            Err(error) => return self.map_error(error),
        };
        let length = self.heap.block_size(handle, base).unwrap_or(total);
        self.zero_fill(base, length);
        let mut cursor = base + data_offset;
        for (index, token) in tokens.iter().enumerate() {
            let slot = base + (index as u64) * ptr_size;
            let units: Vec<u16> = token.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
            if self.memory.write(cursor, &bytes).is_err() {
                let _ = self.heap.free(handle, base);
                self.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
            if self.arch == GuestArch::X64 {
                let _ = self.memory.write_u64(slot, cursor);
            } else {
                let _ = self.memory.write_u32(slot, cursor as u32);
            }
            cursor += bytes.len() as u64;
        }
        if num_ptr != 0 && self.write_u32_at(num_ptr, tokens.len() as u32).is_err() {
            let _ = self.heap.free(handle, base);
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        self.last_error = 0;
        base
    }

    fn local_realloc(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        let size = arg(args, 1);
        if ptr == 0 {
            return self.local_alloc(&[0, size]);
        }
        let handle = self.heap.default_handle();
        match self.realloc_preserving_contents(handle, ptr, size) {
            Ok(new_ptr) => {
                self.last_error = 0;
                new_ptr
            }
            Err(error) => self.map_error(error),
        }
    }

    fn get_startup_info(&mut self, args: &[u64], _wide: bool) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            return 0;
        }
        let size: usize = match self.arch {
            GuestArch::X64 => 104,
            GuestArch::X86 => 68,
        };
        let mut bytes = vec![0u8; size];
        bytes[0..4].copy_from_slice(&(size as u32).to_le_bytes());
        if self.memory.write(ptr, &bytes).is_err() {
            self.last_error = ERROR_INVALID_PARAMETER;
        }
        0
    }

    fn write_critical_section(&mut self, addr: u64, owner: u32, count: u32, spin: u32) {
        if addr == 0 {
            return;
        }
        let x64 = self.arch == GuestArch::X64;
        let size = if x64 { 40 } else { 24 };
        let mut bytes = vec![0u8; size];
        let put32 = |bytes: &mut [u8], at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        if x64 {
            put32(&mut bytes, 8, count as i32 as u32);
            put32(&mut bytes, 12, count);
            bytes[16..24].copy_from_slice(&(owner as u64).to_le_bytes());
            put32(&mut bytes, 32, spin);
        } else {
            put32(&mut bytes, 4, count as i32 as u32);
            put32(&mut bytes, 8, count);
            put32(&mut bytes, 12, owner);
            put32(&mut bytes, 20, spin);
        }
        let _ = self.memory.write(addr, &bytes);
    }

    fn init_critical_section(&mut self, addr: u64, spin: u32) {
        self.critical_sections.insert(addr, (0, 0, spin));
        self.write_critical_section(addr, 0, 0, spin);
    }

    fn enter_critical_section(&mut self, addr: u64, try_only: bool) -> bool {
        let tid = self.threads.current_id();
        let acquired;
        let (owner, count, spin) = {
            let entry = self.critical_sections.entry(addr).or_insert((0, 0, 0));
            if entry.0 == 0 || entry.0 == tid {
                entry.0 = tid;
                entry.1 = entry.1.saturating_add(1);
                acquired = true;
            } else {
                acquired = false;
            }
            *entry
        };
        if acquired {
            self.write_critical_section(addr, owner, count, spin);
            return true;
        }
        if try_only {
            return false;
        }
        // Contended (sync-review): park on a synthetic event; the
        // owner's Leave transfers ownership to this thread before
        // signaling. Previously this returned true without acquiring,
        // letting two threads believe they held the section.
        let event = self.park_on_lock_event();
        self.cs_waiters.entry(addr).or_default().push_back((tid, event));
        true
    }

    fn leave_critical_section(&mut self, addr: u64) {
        let tid = self.threads.current_id();
        let mut released = false;
        let (owner, count, spin) = {
            let entry = self.critical_sections.entry(addr).or_insert((0, 0, 0));
            if entry.0 == tid {
                entry.1 = entry.1.saturating_sub(1);
                if entry.1 == 0 {
                    entry.0 = 0;
                    released = true;
                }
            }
            *entry
        };
        self.write_critical_section(addr, owner, count, spin);
        if released {
            self.transfer_critical_section(addr, spin);
        }
    }

    /// Hand a just-released critical section to its front parked
    /// waiter (skipping dead threads): ownership is recorded and
    /// written to the guest struct before the wake event fires.
    fn transfer_critical_section(&mut self, addr: u64, spin: u32) {
        loop {
            let Some(&(tid, event)) = self
                .cs_waiters
                .get(&addr)
                .and_then(|queue| queue.front())
            else {
                return;
            };
            self.cs_waiters.get_mut(&addr).map(|q| {
                q.pop_front();
            });
            if !self.lock_waiter_alive(tid) {
                continue;
            }
            if let Some(entry) = self.critical_sections.get_mut(&addr) {
                entry.0 = tid;
                entry.1 = 1;
            }
            self.write_critical_section(addr, tid, 1, spin);
            self.signal_lock_event(event);
            return;
        }
    }

    fn set_critical_spin(&mut self, addr: u64, spin: u32) -> u64 {
        let entry = self.critical_sections.entry(addr).or_insert((0, 0, 0));
        let previous = entry.2;
        entry.2 = spin;
        let (owner, count, _) = *entry;
        self.write_critical_section(addr, owner, count, spin);
        u64::from(previous)
    }

    fn slist_read(&self, addr: u64) -> u64 {
        match self.arch {
            GuestArch::X64 => self.memory.read_u64(addr).unwrap_or(0),
            GuestArch::X86 => u64::from(self.memory.read_u32(addr).unwrap_or(0)),
        }
    }

    fn slist_write(&mut self, addr: u64, value: u64) {
        match self.arch {
            GuestArch::X64 => {
                let _ = self.memory.write_u64(addr, value);
            }
            GuestArch::X86 => {
                let _ = self.memory.write_u32(addr, value as u32);
            }
        }
    }

    fn slist_push(&mut self, head: u64, value: u64) -> u64 {
        if head == 0 || value == 0 {
            return 0;
        }
        let old = self.slist_read(head);
        self.slist_write(value, old);
        self.slist_write(head, value);
        old
    }

    fn slist_pop(&mut self, head: u64) -> u64 {
        if head == 0 {
            return 0;
        }
        let old = self.slist_read(head);
        if old != 0 {
            let next = self.slist_read(old);
            self.slist_write(head, next);
        }
        old
    }

    fn slist_flush(&mut self, head: u64) -> u64 {
        if head == 0 {
            return 0;
        }
        let old = self.slist_read(head);
        self.slist_write(head, 0);
        old
    }

    fn slist_depth(&self, head: u64) -> u64 {
        if head == 0 {
            return 0;
        }
        let mut count = 0u64;
        let mut current = self.slist_read(head);
        while current != 0 && count <= 1_000_000 {
            current = self.slist_read(current);
            count += 1;
        }
        count
    }

    fn write_find_data(
        &mut self,
        ptr: u64,
        entry: &(String, u32, u64, std::time::SystemTime),
        wide: bool,
    ) -> bool {
        if ptr == 0 {
            return false;
        }
        let (name, attrs, size, modified) = entry;
        let total = if wide { 592 } else { 320 };
        let mut bytes = vec![0u8; total];
        bytes[0..4].copy_from_slice(&attrs.to_le_bytes());
        let filetime = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| {
                (d.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(d.subsec_nanos()) / 100
            })
            .unwrap_or(0);
        bytes[20..28].copy_from_slice(&filetime.to_le_bytes());
        bytes[28..32].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
        bytes[32..36].copy_from_slice(&(*size as u32).to_le_bytes());
        if wide {
            for (i, unit) in name.encode_utf16().take(259).enumerate() {
                let at = 44 + i * 2;
                bytes[at..at + 2].copy_from_slice(&unit.to_le_bytes());
            }
        } else {
            let raw = name.as_bytes();
            let n = raw.len().min(259);
            bytes[44..44 + n].copy_from_slice(&raw[..n]);
        }
        self.memory.write(ptr, &bytes).is_ok()
    }

    pub(crate) fn find_first_file(&mut self, args: &[u64], wide: bool) -> u64 {
        let pattern = match self.read_guest_string(arg(args, 0), wide) {
            Ok(pattern) => pattern,
            Err(_) => {
                self.last_error = ERROR_INVALID_PARAMETER;
                return u64::MAX;
            }
        };
        let data_ptr = arg(args, 1);
        let (dir_guest, mask) = match pattern.rfind(['\\', '/']) {
            Some(index) => (
                format!("{}\\", &pattern[..index]),
                pattern[index + 1..].to_owned(),
            ),
            None => ("C:\\".to_owned(), pattern.clone()),
        };
        let resolved = match self.files.policy().resolve(&dir_guest) {
            Ok(resolved) => resolved,
            Err(error) => {
                self.last_error = error.win32_code();
                return u64::MAX;
            }
        };
        let mut entries: Vec<(String, u32, u64, std::time::SystemTime)> = Vec::new();
        if let Ok(read_dir) = std::fs::read_dir(&resolved.host_path) {
            for entry in read_dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !wildcard_match(&mask, &name) {
                    continue;
                }
                let metadata = entry.metadata().ok();
                let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
                let size = metadata.as_ref().map_or(0, |m| m.len());
                let modified = metadata
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                entries.push((name, if is_dir { 0x10 } else { 0x20 }, size, modified));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        if entries.is_empty() {
            self.last_error = ERROR_FILE_NOT_FOUND;
            return u64::MAX;
        }
        let handle = self.handles.insert(KernelObject::File {
            name: format!("find:{pattern}"),
        });
        let mut queue: VecDeque<(String, u32, u64, std::time::SystemTime)> =
            entries.into_iter().collect();
        let first = queue.pop_front().expect("entries is non-empty");
        self.find_handles.insert(handle, queue);
        if !self.write_find_data(data_ptr, &first, wide) {
            self.last_error = ERROR_INVALID_PARAMETER;
            return u64::MAX;
        }
        self.last_error = 0;
        handle
    }

    fn find_next_file(&mut self, args: &[u64], wide: bool) -> u64 {
        let handle = arg(args, 0);
        let data_ptr = arg(args, 1);
        let Some(queue) = self.find_handles.get_mut(&handle) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        let Some(entry) = queue.pop_front() else {
            self.last_error = ERROR_NO_MORE_FILES;
            return 0;
        };
        if self.write_find_data(data_ptr, &entry, wide) {
            self.last_error = 0;
            1
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }

    fn crt_alloc_default(&mut self, size: u64) -> u64 {
        let handle = self.heap.default_handle();
        match self.heap.alloc(handle, size) {
            Ok(address) => {
                let length = self.heap.block_size(handle, address).unwrap_or(size);
                self.zero_fill(address, length);
                self.last_error = 0;
                address
            }
            Err(error) => self.map_error(error),
        }
    }

    /// Parse the guest command line into the CRT `__argc`/`__argv`
    /// variables (and the wide pair when `wide`), allocating token
    /// strings inside the CRT scratch area.  Returns 0 on success.
    pub(crate) fn crt_configure_argv(&mut self, wide: bool) -> u64 {
        if self.crt_scratch == 0 {
            return 0;
        }
        let raw = self.crt_cbytes(self.command_line_address);
        let text = String::from_utf8_lossy(&raw).into_owned();
        // MSVC-style tokenization: whitespace splits outside quotes,
        // quotes toggle quoted mode and are removed.
        let mut tokens: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut has_token = false;
        for ch in text.chars() {
            match ch {
                '"' => {
                    in_quotes = !in_quotes;
                    has_token = true;
                }
                ' ' | '\t' if !in_quotes => {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    has_token = true;
                }
            }
        }
        if has_token {
            tokens.push(current);
        }
        if tokens.is_empty() {
            let exe = self
                .executable_path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_owned();
            tokens.push(exe);
        }
        let x64 = self.arch == GuestArch::X64;
        let ptr_size = if x64 { 8 } else { 4 };
        let array_base = self.crt_scratch + 0x400;
        let mut cursor = self.crt_scratch + 0x1400;
        let scratch_end = self.crt_scratch + 0x1_0000;
        let mut slots: Vec<u64> = Vec::new();
        for token in &tokens {
            if cursor >= scratch_end {
                break;
            }
            let at = cursor;
            if wide {
                let units: Vec<u16> = token.encode_utf16().chain(std::iter::once(0)).collect();
                let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
                let _ = self.memory.write(at, &bytes);
                cursor += bytes.len() as u64;
            } else {
                let mut bytes = token.as_bytes().to_vec();
                bytes.push(0);
                let _ = self.memory.write(at, &bytes);
                cursor += bytes.len() as u64;
            }
            slots.push(at);
        }
        slots.push(0);
        for (i, slot_ptr) in slots.iter().enumerate() {
            let at = array_base + (i as u64) * ptr_size;
            if x64 {
                let _ = self.memory.write_u64(at, *slot_ptr);
            } else {
                let _ = self.memory.write_u32(at, *slot_ptr as u32);
            }
        }
        let count = tokens.len() as u32;
        let _ = self.memory.write_u32(self.crt_scratch + 0x300, count);
        if wide {
            let _ = self.memory.write_u32(self.crt_scratch + 0x318, 1);
            if x64 {
                let _ = self.memory.write_u64(self.crt_scratch + 0x310, array_base);
            } else {
                let _ = self
                    .memory
                    .write_u32(self.crt_scratch + 0x310, array_base as u32);
            }
        } else if x64 {
            let _ = self.memory.write_u64(self.crt_scratch + 0x308, array_base);
        } else {
            let _ = self
                .memory
                .write_u32(self.crt_scratch + 0x308, array_base as u32);
        }
        // __p__acmdln variable points at the raw command line.
        if x64 {
            let _ = self
                .memory
                .write_u64(self.crt_scratch + 0x320, self.command_line_address);
        } else {
            let _ = self
                .memory
                .write_u32(self.crt_scratch + 0x320, self.command_line_address as u32);
        }
        0
    }

    pub(crate) fn crt_cbytes(&self, ptr: u64) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..MAX_STRING as u64 {
            match self.memory.read_u8(ptr + i) {
                Ok(0) | Err(_) => break,
                Ok(byte) => out.push(byte),
            }
        }
        out
    }

    /// Offset of the `_fd` field inside the guest CRT `FILE` struct.
    pub(crate) fn crt_fd_offset(&self) -> u64 {
        if self.arch == GuestArch::X64 { 28 } else { 16 }
    }

    /// Descriptor recorded in a guest `FILE` struct (0 for stdio slots
    /// whose fields were never initialized by a CRT we model).
    pub(crate) fn crt_stream_fd(&self, stream: u64) -> u64 {
        if stream == 0 {
            return 0;
        }
        u64::from(
            self.memory
                .read_u32(stream + self.crt_fd_offset())
                .unwrap_or(0),
        )
    }

    /// Sandbox handle behind a CRT descriptor number, when one is open.
    pub(crate) fn crt_fd_handle(&self, fd: u64) -> Option<u64> {
        self.crt_files.get(&fd).map(|state| state.handle)
    }

    /// Record a CRT `errno`/`_doserrno` pair from a Win32 error code.
    pub(crate) fn crt_set_errno(&mut self, win32_code: u32) {
        if self.crt_scratch == 0 {
            return;
        }
        let errno = match win32_code {
            2 | 3 => 2,     // ENOENT
            5 => 13,        // EACCES
            80 | 183 => 17, // EEXIST
            87 => 22,       // EINVAL
            6 => 9,         // EBADF
            _ => 2,
        };
        let _ = self.memory.write_u32(self.crt_scratch + 0x360, errno);
        let _ = self.memory.write_u32(self.crt_scratch + 0x368, win32_code);
    }

    /// Record a raw CRT `errno` value for code paths that already know the C
    /// error number (unlike [`Self::crt_set_errno`], which maps Win32 codes).
    pub(crate) fn crt_set_errno_raw(&mut self, errno: u32) {
        if self.crt_scratch == 0 {
            return;
        }
        let _ = self.memory.write_u32(self.crt_scratch + 0x360, errno);
        let _ = self.memory.write_u32(self.crt_scratch + 0x368, 0);
    }

    /// Record the XMM argument registers of the current guest call.
    pub fn set_crt_xmm(&mut self, xmm: [u128; 4]) {
        self.crt_xmm = xmm;
    }

    /// XMM argument registers captured for the current guest call.
    #[must_use]
    pub const fn crt_xmm(&self) -> [u128; 4] {
        self.crt_xmm
    }

    /// Record a floating-point return value for the session to place in
    /// XMM0 (x64) or ST0 (x86).
    pub fn set_float_return(&mut self, value: FloatReturn) {
        self.crt_float_return = Some(value);
    }

    /// Consume the pending floating-point return value.
    pub fn take_float_return(&mut self) -> Option<FloatReturn> {
        self.crt_float_return.take()
    }

    /// Peek at the pending floating-point return value (tests/diagnostics).
    #[must_use]
    pub const fn float_return(&self) -> Option<FloatReturn> {
        self.crt_float_return
    }

    /// Guest `FILE` stream for standard descriptor `index` (0/1/2).
    #[must_use]
    pub(crate) fn crt_std_stream(&self, index: u64) -> u64 {
        self.crt_scratch + index.min(2) * 0x100
    }

    /// Current CRT `errno` value.
    #[must_use]
    pub(crate) fn crt_errno(&self) -> u32 {
        if self.crt_scratch == 0 {
            return 0;
        }
        self.memory.read_u32(self.crt_scratch + 0x360).unwrap_or(0)
    }

    /// Write bytes to a guest `FILE` stream, returning the byte count or -1.
    pub(crate) fn crt_stream_write(&mut self, stream: u64, bytes: &[u8]) -> i64 {
        let fd = self.crt_stream_fd(stream);
        if let Some(state) = self.crt_files.get(&fd) {
            let handle = state.handle;
            return match self.files.write(handle, bytes) {
                Ok(written) => i64::try_from(written).unwrap_or(i64::MAX),
                Err(_) => -1,
            };
        }
        if fd == 1 || fd == 2 {
            let text = String::from_utf8_lossy(bytes).into_owned();
            if self.debug_log.len() >= DEBUG_LOG_LIMIT {
                self.debug_log.remove(0);
            }
            self.debug_log.push(text);
            return i64::try_from(bytes.len()).unwrap_or(i64::MAX);
        }
        -1
    }

    /// Read one byte from a guest `FILE` stream (pushback first).
    pub(crate) fn crt_stream_read_byte(&mut self, stream: u64) -> Option<u8> {
        let fd = self.crt_stream_fd(stream);
        let state = self.crt_files.get_mut(&fd)?;
        if let Some(byte) = state.pushback.pop_front() {
            return Some(byte);
        }
        let handle = state.handle;
        let mut buffer = [0u8; 1];
        if let Ok(1) = self.files.read(handle, &mut buffer) {
            Some(buffer[0])
        } else {
            if let Some(state) = self.crt_files.get_mut(&fd) {
                state.eof = true;
            }
            None
        }
    }

    /// Push one byte back onto a guest `FILE` stream.
    pub(crate) fn crt_stream_unread_byte(&mut self, stream: u64, byte: u8) {
        let fd = self.crt_stream_fd(stream);
        if let Some(state) = self.crt_files.get_mut(&fd) {
            state.pushback.push_front(byte);
            state.eof = false;
        }
    }

    /// Guest address of the `_iob` FILE array (old msvcrt layout: three
    /// contiguous entries with the CRT's own `sizeof(FILE)`).
    fn crt_iob_address(&mut self) -> u64 {
        if self.crt_scratch == 0 {
            return 0;
        }
        let base = self.crt_scratch + 0x800;
        let (stride, flag_off, file_off) = match self.arch {
            GuestArch::X64 => (0x30u64, 24u64, 28u64),
            GuestArch::X86 => (0x20, 12, 16),
        };
        for index in 0..3u64 {
            let entry = base + index * stride;
            let flag: u32 = if index == 0 { 0x0001 } else { 0x0002 };
            let _ = self.memory.write_u32(entry + flag_off, flag);
            let _ = self.memory.write_u32(entry + file_off, index as u32);
        }
        base
    }

    /// Lazily build the MSVC `__sys_errlist`/`__sys_nerr` data objects:
    /// an array of 156 `char*` pointers plus the entry count.
    fn crt_sys_errlist_table(&mut self) -> Option<(u64, u64)> {
        if self.crt.sys_errlist != 0 {
            return Some((self.crt.sys_errlist, self.crt.sys_nerr));
        }
        const COUNT: usize = 156;
        fn message(errno: usize) -> &'static str {
            match errno {
                0 => "No error",
                1 => "Operation not permitted",
                2 => "No such file or directory",
                3 => "No such process",
                4 => "Interrupted system call",
                5 => "Input/output error",
                6 => "No such device or address",
                7 => "Argument list too long",
                8 => "Exec format error",
                9 => "Bad file descriptor",
                10 => "No child processes",
                11 => "Resource temporarily unavailable",
                12 => "Not enough memory",
                13 => "Permission denied",
                14 => "Bad address",
                15 => "Block device required",
                16 => "Device or resource busy",
                17 => "File exists",
                18 => "Invalid cross-device link",
                19 => "No such device",
                20 => "Not a directory",
                21 => "Is a directory",
                22 => "Invalid argument",
                23 => "Too many open files in system",
                24 => "Too many open files",
                25 => "Inappropriate ioctl for device",
                26 => "Text file busy",
                27 => "File too large",
                28 => "No space left on device",
                29 => "Illegal seek",
                30 => "Read-only file system",
                31 => "Too many links",
                32 => "Broken pipe",
                33 => "Numerical argument out of domain",
                34 => "Numerical result out of range",
                35 => "Resource deadlock avoided",
                _ => "Unknown error",
            }
        }
        let ptr_size = if self.arch == GuestArch::X64 { 8 } else { 4 };
        let array = self
            .memory
            .allocate((COUNT as u64) * ptr_size, Protect::ReadWrite)
            .ok()?;
        for index in 0..COUNT {
            let mut bytes = message(index).as_bytes().to_vec();
            bytes.push(0);
            let at = self
                .memory
                .allocate(bytes.len() as u64, Protect::ReadWrite)
                .ok()?;
            self.memory.write(at, &bytes).ok()?;
            self.write_ptr(array + index as u64 * ptr_size, at);
        }
        let count_at = self.memory.allocate(4, Protect::ReadWrite).ok()?;
        self.memory.write_u32(count_at, COUNT as u32).ok()?;
        self.crt.sys_errlist = array;
        self.crt.sys_nerr = count_at;
        Some((array, count_at))
    }

    /// Address of a data-symbol import (the value the loader must place in
    /// the IAT), or `None` when `name` is a function export.
    ///
    /// Old msvcrt exposes globals such as `_iob`, `__argv`, `_acmdln` and
    /// `_fmode` as data; UCRT spells most of them as accessor functions, so
    /// only names that really are variables for this module are answered.
    pub fn data_symbol_address(&mut self, module: &str, name: &str) -> Option<u64> {
        if self.crt_scratch == 0 {
            return None;
        }
        let module_key = normalize_module(module);
        let is_msvcrt = module_key == "msvcrt";
        let is_crt = is_msvcrt
            || module_key == "ucrtbase"
            || module_key.starts_with("api-ms-win-crt")
            || module_key.starts_with("msvcr")
            || module_key.starts_with("vcruntime");
        if !is_crt {
            return None;
        }
        let key = normalize_export(name);
        let base = key.trim_start_matches('_');
        match base {
            "iob" => Some(self.crt_iob_address()),
            "mb_cur_max" => {
                let slot = self.crt_scratch + 0x378;
                let _ = self.memory.write_u32(slot, 1);
                Some(slot)
            }
            "argc" if is_msvcrt => Some(self.crt_scratch + 0x300),
            "argv" if is_msvcrt => Some(self.crt_scratch + 0x308),
            "wargv" if is_msvcrt => Some(self.crt_scratch + 0x310),
            "acmdln" if is_msvcrt => Some(self.crt_scratch + 0x320),
            "wcmdln" if is_msvcrt => {
                let slot = self.crt_scratch + 0x380;
                if self.arch == GuestArch::X64 {
                    let _ = self.memory.write_u64(slot, self.command_line_w_address);
                } else {
                    let _ = self
                        .memory
                        .write_u32(slot, self.command_line_w_address as u32);
                }
                Some(slot)
            }
            "environ" if is_msvcrt => Some(self.crt_scratch + 0x328),
            "wenviron" if is_msvcrt => Some(self.crt_scratch + 0x330),
            "fmode" if is_msvcrt => Some(self.crt_scratch + 0x358),
            "commode" if is_msvcrt => Some(self.crt_scratch + 0x370),
            "daylight" if is_msvcrt => Some(self.crt_scratch + 0x340),
            "timezone" if is_msvcrt => Some(self.crt_scratch + 0x348),
            "tzname" if is_msvcrt => Some(self.crt_scratch + 0x350),
            "sys_errlist" => self.crt_sys_errlist_table().map(|(table, _)| table),
            "sys_nerr" => self.crt_sys_errlist_table().map(|(_, count)| count),
            _ => None,
        }
    }


    fn crt_fill_stat(&mut self, buf: u64, info: &crate::files::StatInfo) -> bool {
        if buf == 0 {
            return false;
        }
        let mode: u16 = if info.is_dir {
            0x4000 | 0x0100 | 0x0080
        } else {
            0x8000 | 0x0100 | 0x0080
        };
        if self.arch == GuestArch::X64 {
            if self.memory.write(buf, &[0u8; 72]).is_err() {
                return false;
            }
            let _ = self.memory.write_u64(buf, 3); // st_dev
            let _ = self.memory.write_u64(buf + 8, 1); // st_ino
            let _ = self.memory.write_u16(buf + 16, mode);
            let _ = self.memory.write_u16(buf + 18, 1); // st_nlink
            let _ = self.memory.write_u64(buf + 64, info.size); // st_size
            true
        } else {
            if self.memory.write(buf, &[0u8; 40]).is_err() {
                return false;
            }
            let _ = self.memory.write_u32(buf, 3);
            let _ = self.memory.write_u32(buf + 4, 1);
            let _ = self.memory.write_u16(buf + 8, mode);
            let _ = self.memory.write_u16(buf + 10, 1);
            let _ = self
                .memory
                .write_u32(buf + 36, info.size.min(u64::from(u32::MAX)) as u32);
            true
        }
    }

    /// Allocate a guest `FILE` struct carrying descriptor `fd`.
    fn crt_alloc_stream(&mut self, fd: u64) -> u64 {
        let stream = self.crt_alloc_default(0x200);
        if stream != 0 {
            let off = self.crt_fd_offset();
            let _ = self.memory.write_u32(stream + off, fd as u32);
        }
        stream
    }

    /// Open-params for a CRT `fopen` mode string (binary/text ignored:
    /// sandbox files are handled as byte streams).
    fn crt_open_params(&self, path: String, mode: &[u8]) -> OpenParams {
        let mode: Vec<u8> = mode.iter().map(|b| b.to_ascii_lowercase()).collect();
        let has = |c: u8| mode.contains(&c);
        let disposition = if has(b'x') {
            1 // CREATE_NEW
        } else if has(b'w') {
            2 // CREATE_ALWAYS
        } else if has(b'a') {
            4 // OPEN_ALWAYS
        } else {
            3 // OPEN_EXISTING
        };
        OpenParams {
            path,
            read: has(b'r') || has(b'+'),
            write: has(b'w') || has(b'a') || has(b'+'),
            append: has(b'a'),
            delete_access: false,
            share_read: true,
            share_write: true,
            share_delete: true,
            disposition,
            attributes: 0x80,
            flags: 0,
        }
    }

    /// Fresh per-descriptor state for an open sandbox handle.
    fn crt_file_state(handle: u64) -> CrtFileState {
        CrtFileState {
            handle,
            eof: false,
            error: false,
            pushback: std::collections::VecDeque::new(),
        }
    }

    /// Register an open sandbox handle as the next CRT descriptor.
    fn crt_register_fd(&mut self, handle: u64) -> u64 {
        let fd = self.next_crt_fd;
        self.next_crt_fd += 1;
        self.crt_files.insert(fd, Self::crt_file_state(handle));
        fd
    }

    /// Close a CRT descriptor. The sandbox handle is released only when no
    /// other descriptor still references it (duplicated fds share it).
    fn crt_close_fd(&mut self, fd: u64) -> bool {
        let Some(state) = self.crt_files.remove(&fd) else {
            return false;
        };
        if !self
            .crt_files
            .values()
            .any(|other| other.handle == state.handle)
        {
            let _ = self.files.close(state.handle, &mut self.handles);
        }
        true
    }

    /// Open `path` for the `_open`/`_sopen` family and return a descriptor.
    ///
    /// `oflag` uses the MSVC `O_*` bits and `share` the `_SH_*` bits; both are
    /// mapped onto the sandbox [`OpenParams`] model. Text/binary mode is
    /// recorded for `_setmode` (files are byte streams, so no translation is
    /// applied).
    fn crt_open_descriptor(&mut self, path: String, oflag: u32, share: u32) -> u64 {
        let access = oflag & 0x3;
        let create = oflag & 0x0100 != 0;
        let truncate = oflag & 0x0200 != 0;
        let exclusive = oflag & 0x0400 != 0;
        let disposition = if create && exclusive {
            1 // CREATE_NEW
        } else if create && truncate {
            2 // CREATE_ALWAYS
        } else if create {
            4 // OPEN_ALWAYS
        } else if truncate {
            5 // TRUNCATE_EXISTING
        } else {
            3 // OPEN_EXISTING
        };
        let (share_read, share_write) = if share & 0x80 != 0 {
            // _SH_SECURE: only readers may share the file.
            (true, false)
        } else {
            match share & 0x70 {
                0x10 => (false, false), // _SH_DENYRW
                0x20 => (true, false),  // _SH_DENYWR
                0x30 => (false, true),  // _SH_DENYRD
                _ => (true, true),      // _SH_DENYNO (default)
            }
        };
        let params = OpenParams {
            path,
            read: access != 1,
            write: access != 0,
            append: oflag & 0x0008 != 0,
            delete_access: false,
            share_read,
            share_write,
            share_delete: false,
            disposition,
            attributes: 0x80,
            flags: if oflag & 0x0040 != 0 {
                0x0400_0000 // FILE_FLAG_DELETE_ON_CLOSE (O_TEMPORARY)
            } else {
                0
            },
        };
        self.sync_sandbox_current_dir();
        match self.files.open(&params, &mut self.handles) {
            Ok(handle) => {
                let fd = self.crt_register_fd(handle);
                let mode = oflag & 0x7c000;
                if mode != 0 {
                    self.crt.stream_modes.insert(fd, mode);
                }
                fd
            }
            Err(error) => {
                self.crt_set_errno(error.win32_code());
                u64::MAX
            }
        }
    }

    /// Guest temp directory (`TMP`, then `TEMP`, `USERPROFILE`, then
    /// `C:\Windows`), with a trailing separator.
    fn crt_temp_directory(&self) -> String {
        let mut directory = self
            .env
            .get("TMP")
            .or_else(|| self.env.get("TEMP"))
            .or_else(|| self.env.get("USERPROFILE"))
            .map_or_else(|| "C:\\Windows".to_owned(), str::to_owned);
        if !directory.ends_with('\\') {
            directory.push('\\');
        }
        directory
    }

    /// Unique guest path for the `tmpfile`/`tmpnam`/`_tempnam` family.
    fn crt_temp_name(&mut self, directory: &str, prefix: &str) -> String {
        self.crt.temp_counter = self.crt.temp_counter.wrapping_add(1);
        let mut directory = directory.to_owned();
        if !directory.is_empty() && !directory.ends_with('\\') {
            directory.push('\\');
        }
        let prefix: String = prefix.chars().take(3).collect();
        format!(
            "{directory}{prefix}{:x}{:x}",
            self.process_id, self.crt.temp_counter
        )
    }

    fn dispatch_crt(&mut self, module: &str, name: &str, args: &[u64]) -> Option<u64> {
        let module_key = normalize_module(module);
        if !(module_key.starts_with("api-ms-win-crt")
            || matches!(module_key.as_str(), "msvcrt" | "ucrtbase")
            || module_key.starts_with("msvcp")
            || module_key.starts_with("msvcr")
            || module_key.starts_with("vcruntime"))
        {
            return None;
        }
        let mut key = normalize_export(name);
        // Old-style aliases (`_o_printf`) keep their original name after the
        // first underscore strip; canonicalise them onto the modern export.
        if let Some(rest) = key.strip_prefix("o_") {
            key = normalize_export(rest);
        }
        let result: u64 = match key.as_str() {
            "acrt_iob_func" | "_acrt_iob_func" => {
                let index = arg(args, 0).min(2);
                let stream = self.crt_scratch + index * 0x100;
                // Record the standard descriptor (0/1/2) so fileno()
                // and the stdio write paths see the right fd.
                let off = self.crt_fd_offset();
                let _ = self.memory.write_u32(stream + off, index as u32);
                stream
            }
            "fileno" => {
                let stream = arg(args, 0);
                let offset = if self.arch == GuestArch::X64 { 28 } else { 16 };
                u64::from(self.memory.read_u32(stream + offset).unwrap_or(0))
            }
            // MSVCP140 `_Query_perf_counter` / `_Query_perf_frequency`:
            // u64 return values (edx:eax on x86), not the Kernel32
            // pointer forms. The caller divides counter by frequency,
            // so a zero frequency here is a divide-by-zero fault.
            "query_perf_counter" => {
                let nanos = self.start.elapsed().as_nanos();
                let freq = u128::from(crate::time::performance_frequency());
                u64::try_from(nanos * freq / 1_000_000_000).unwrap_or(u64::MAX)
            }
            "query_perf_frequency" => crate::time::performance_frequency(),
            "malloc" | "aligned_malloc" => self.crt_alloc_default(arg(args, 0)),
            "calloc" => {
                let size = arg(args, 0).checked_mul(arg(args, 1)).unwrap_or(u64::MAX);
                self.crt_alloc_default(size)
            }
            "malloc_crt" => self.crt_alloc_default(arg(args, 0)),
            "calloc_crt" => {
                let size = arg(args, 0).checked_mul(arg(args, 1)).unwrap_or(u64::MAX);
                self.crt_alloc_default(size)
            }
            // CRT lock/exit hooks: the emulator is single-host-threaded and
            // has no atexit processing, so locks are no-ops and onexit
            // registration reports success by returning its argument.
            "lock" | "unlock" => 0,
            "initialize_onexit_table" | "_initialize_onexit_table" => {
                let table = arg(args, 0);
                if table != 0 {
                    let ptr_size = if self.arch == GuestArch::X64 { 8 } else { 4 };
                    let _ = self.memory.write(table, &vec![0u8; (ptr_size * 2) as usize]);
                }
                0
            }
            "execute_onexit_table" | "_execute_onexit_table" => 0,
            "register_onexit_function" | "_register_onexit_function" => 0,
            "std_type_info_destroy_list" | "__std_type_info_destroy_list" => 0,
            "dllonexit" | "__dllonexit" => 0,
            "set_new_handler" | "_set_new_handler" => {
                let previous = self.new_handler;
                self.new_handler = arg(args, 0);
                previous
            }
            // The guest new-handler cannot be re-entered from this layer;
            // report "no handler" so allocation fails cleanly.
            "callnewh" | "_callnewh" => 0,
            "invalid_parameter_noinfo" | "_invalid_parameter_noinfo"
            | "invalid_parameter_noinfo_noreturn" | "_invalid_parameter_noinfo_noreturn" => {
                self.crt_set_errno(22); // EINVAL
                0
            }
            "seh_filter_dll" | "_seh_filter_dll" => 1,
            "cxxthrowexception" | "_cxxthrowexception" => 0,
            "cxxframehandler3" | "__cxxframehandler3" => 1,
            "purecall" | "_purecall" => 0,
            "terminate" | "_terminate" => {
                self.begin_clean_shutdown(3);
                0
            }
            "onexit" | "dllonexit" => arg(args, 0),
            // `_beginthreadex` shares CreateThread's argument layout
            // (security, stack size, start, parameter, flags, thread-id
            // out), so it delegates to the same spawn path; the guest
            // start routine runs directly and its return ends the thread.
            "beginthreadex" => self.create_thread(args),
            "endthreadex" => self.exit_thread(args),
            // Encoded null pointer used by the /GS cookie helpers.
            "encoded_null" => {
                let mask = if self.arch == GuestArch::X64 {
                    u64::MAX
                } else {
                    0xffff_ffff
                };
                Self::POINTER_COOKIE & mask
            }
            // ExceptionContinueSearch: no handler claimed the record.
            "except_handler4_common" => 1,
            "realloc" | "aligned_realloc" => {
                let ptr = arg(args, 0);
                if ptr == 0 {
                    self.crt_alloc_default(arg(args, 1))
                } else {
                    match self.realloc_preserving_contents(
                        self.heap.default_handle(),
                        ptr,
                        arg(args, 1),
                    ) {
                        Ok(new_ptr) => new_ptr,
                        Err(error) => self.map_error(error),
                    }
                }
            }
            "free" | "aligned_free" => {
                let ptr = arg(args, 0);
                if ptr != 0 {
                    let _ = self.heap.free(self.heap.default_handle(), ptr);
                }
                0
            }
            "memcpy" | "memmove" => {
                let (dst, src, n) = (arg(args, 0), arg(args, 1), arg(args, 2) as usize);
                let bytes = self.read_bytes(src, n as u64).unwrap_or_default();
                let _ = self.memory.write(dst, &bytes);
                dst
            }
            "memset" => {
                let (dst, byte, n) = (arg(args, 0), arg(args, 1) as u8, arg(args, 2) as usize);
                let _ = self.memory.write(dst, &vec![byte; n]);
                dst
            }
            "memcmp" => {
                let n = arg(args, 2) as usize;
                let a = self.read_bytes(arg(args, 0), n as u64).unwrap_or_default();
                let b = self.read_bytes(arg(args, 1), n as u64).unwrap_or_default();
                i64::from(match a.cmp(&b) {
                    std::cmp::Ordering::Less => -1i32,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                }) as u64
            }
            "memchr" => {
                let (ptr, byte, n) = (arg(args, 0), arg(args, 1) as u8, arg(args, 2));
                let bytes = self.read_bytes(ptr, n).unwrap_or_default();
                bytes
                    .iter()
                    .position(|b| *b == byte)
                    .map_or(0, |i| ptr + i as u64)
            }
            "wcschr" | "wcsrchr" => {
                // Wide-char search in a NUL-terminated UTF-16 string.
                // FileUtilsWin32::init depends on wcsrchr('\\') finding
                // the last separator in the GetModuleFileNameW result to
                // derive the exe directory; returning 0 here made it
                // keep the full exe path as the resource root.
                let ptr = arg(args, 0);
                let needle = arg(args, 1) as u16;
                let mut found = 0u64;
                for i in 0..MAX_STRING as u64 {
                    let unit = match self.memory.read_u16(ptr + i * 2) {
                        Ok(u) => u,
                        Err(_) => break,
                    };
                    if unit == needle {
                        found = ptr + i * 2;
                        if key == "wcschr" {
                            break;
                        }
                    }
                    if unit == 0 {
                        break;
                    }
                }
                found
            }
            "strlen" => self.crt_cbytes(arg(args, 0)).len() as u64,
            "strcpy" => {
                let bytes = self.crt_cbytes(arg(args, 1));
                let _ = self.memory.write(arg(args, 0), &bytes);
                let _ = self.memory.write_u8(arg(args, 0) + bytes.len() as u64, 0);
                arg(args, 0)
            }
            "strncpy" => {
                let n = arg(args, 2) as usize;
                let mut bytes = self.crt_cbytes(arg(args, 1));
                bytes.truncate(n);
                bytes.resize(n, 0);
                let _ = self.memory.write(arg(args, 0), &bytes);
                arg(args, 0)
            }
            "strcat" => {
                let dst_len = self.crt_cbytes(arg(args, 0)).len() as u64;
                let bytes = self.crt_cbytes(arg(args, 1));
                let _ = self.memory.write(arg(args, 0) + dst_len, &bytes);
                let _ = self
                    .memory
                    .write_u8(arg(args, 0) + dst_len + bytes.len() as u64, 0);
                arg(args, 0)
            }
            "strncat" => {
                let dst = arg(args, 0);
                let dst_len = self.crt_cbytes(dst).len() as u64;
                let mut bytes = self.crt_cbytes(arg(args, 1));
                bytes.truncate(arg(args, 2) as usize);
                let _ = self.memory.write(dst + dst_len, &bytes);
                let _ = self.memory.write_u8(dst + dst_len + bytes.len() as u64, 0);
                dst
            }
            "strcpy_s" | "strcat_s" | "strncpy_s" => {
                // Secure CRT string copies: 0 on success, errno on overflow.
                let dest = arg(args, 0);
                let dest_size = arg(args, 1) as usize;
                if dest == 0 || dest_size == 0 {
                    return Some(22); // EINVAL
                }
                let src = self.crt_cbytes(arg(args, 2));
                let offset = if key == "strcat_s" {
                    self.crt_cbytes(dest).len()
                } else {
                    0
                };
                let wanted = if key == "strncpy_s" {
                    src.len().min(arg(args, 3) as usize)
                } else {
                    src.len()
                };
                if offset + wanted + 1 > dest_size {
                    let _ = self.memory.write_u8(dest, 0);
                    return Some(34); // ERANGE
                }
                let _ = self.memory.write(dest + offset as u64, &src[..wanted]);
                let _ = self
                    .memory
                    .write_u8(dest + (offset + wanted) as u64, 0);
                0
            }
            "strcmp" | "strncmp" => {
                let a = self.crt_cbytes(arg(args, 0));
                let b = self.crt_cbytes(arg(args, 1));
                let limit = if key == "strncmp" {
                    usize::try_from(arg(args, 2)).unwrap_or(usize::MAX)
                } else {
                    usize::MAX
                };
                let mut cmp = std::cmp::Ordering::Equal;
                for i in 0..limit {
                    let (x, y) = (a.get(i).copied(), b.get(i).copied());
                    if x != y {
                        cmp = x.cmp(&y);
                        break;
                    }
                    if x.is_none() {
                        break;
                    }
                }
                i64::from(match cmp {
                    std::cmp::Ordering::Less => -1i32,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                }) as u64
            }
            "strchr" => {
                let ptr = arg(args, 0);
                let bytes = self.crt_cbytes(ptr);
                let needle = arg(args, 1) as u8;
                if needle == 0 {
                    ptr + bytes.len() as u64
                } else {
                    bytes
                        .iter()
                        .position(|b| *b == needle)
                        .map_or(0, |i| ptr + i as u64)
                }
            }
            "strrchr" => {
                let ptr = arg(args, 0);
                let bytes = self.crt_cbytes(ptr);
                let needle = arg(args, 1) as u8;
                if needle == 0 {
                    ptr + bytes.len() as u64
                } else {
                    bytes
                        .iter()
                        .rposition(|b| *b == needle)
                        .map_or(0, |i| ptr + i as u64)
                }
            }
            "strstr" => {
                let hay = self.crt_cbytes(arg(args, 0));
                let needle = self.crt_cbytes(arg(args, 1));
                if needle.is_empty() {
                    arg(args, 0)
                } else {
                    hay.windows(needle.len())
                        .position(|w| w == needle.as_slice())
                        .map_or(0, |i| arg(args, 0) + i as u64)
                }
            }
            "strdup" | "_strdup" => {
                let ptr = arg(args, 0);
                if ptr == 0 {
                    0
                } else {
                    let mut bytes = self.crt_cbytes(ptr);
                    bytes.push(0);
                    let copy = self.crt_alloc_default(bytes.len() as u64);
                    if copy != 0 {
                        let _ = self.memory.write(copy, &bytes);
                    }
                    copy
                }
            }
            "strndup" | "_strndup" => {
                let ptr = arg(args, 0);
                if ptr == 0 {
                    0
                } else {
                    let max = arg(args, 1) as usize;
                    let mut bytes = self.crt_cbytes(ptr);
                    bytes.truncate(max);
                    bytes.push(0);
                    let copy = self.crt_alloc_default(bytes.len() as u64);
                    if copy != 0 {
                        let _ = self.memory.write(copy, &bytes);
                    }
                    copy
                }
            }
            "fopen" | "fsopen" | "wfopen" => {
                let (path, mode) = if key == "wfopen" {
                    (
                        self.read_guest_string(arg(args, 0), true).unwrap_or_default(),
                        self.read_guest_string(arg(args, 1), true)
                            .unwrap_or_default()
                            .into_bytes(),
                    )
                } else {
                    (
                        String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned(),
                        self.crt_cbytes(arg(args, 1)),
                    )
                };
                let params = self.crt_open_params(path, &mode);
                self.sync_sandbox_current_dir();
                match self.files.open(&params, &mut self.handles) {
                    Ok(handle) => {
                        let fd = self.crt_register_fd(handle);
                        self.crt_alloc_stream(fd)
                    }
                    Err(e) => {
                        self.crt_set_errno(e.win32_code());
                        0
                    }
                }
            }
            "fopen_s" | "wfopen_s" => {
                let wide = key == "wfopen_s";
                let (path, mode) = if wide {
                    (
                        self.read_guest_string(arg(args, 0), true).unwrap_or_default(),
                        self.read_guest_string(arg(args, 1), true)
                            .unwrap_or_default()
                            .into_bytes(),
                    )
                } else {
                    (
                        String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned(),
                        self.crt_cbytes(arg(args, 1)),
                    )
                };
                let out = arg(args, 2);
                let params = self.crt_open_params(path, &mode);
                self.sync_sandbox_current_dir();
                match self.files.open(&params, &mut self.handles) {
                    Ok(handle) => {
                        let fd = self.crt_register_fd(handle);
                        let stream = self.crt_alloc_stream(fd);
                        if out != 0 {
                            let _ = if self.arch == GuestArch::X64 {
                                self.memory.write_u64(out, stream)
                            } else {
                                self.memory.write_u32(out, stream as u32)
                            };
                        }
                        0
                    }
                    Err(e) => {
                        if out != 0 {
                            let _ = if self.arch == GuestArch::X64 {
                                self.memory.write_u64(out, 0)
                            } else {
                                self.memory.write_u32(out, 0)
                            };
                        }
                        let code = e.win32_code();
                        self.crt_set_errno(code);
                        match code {
                            2 | 3 => 2,  // ENOENT
                            5 => 13,     // EACCES
                            _ => 22,     // EINVAL
                        }
                    }
                }
            }
            "wfsopen" | "_wfsopen" => {
                // Wide _fsopen: sharing flags (arg 2) are not modelled.
                let path = self
                    .read_guest_string(arg(args, 0), true)
                    .unwrap_or_default();
                let mode = self
                    .read_guest_string(arg(args, 1), true)
                    .unwrap_or_default()
                    .into_bytes();
                let params = self.crt_open_params(path, &mode);
                self.sync_sandbox_current_dir();
                match self.files.open(&params, &mut self.handles) {
                    Ok(handle) => {
                        let fd = self.crt_register_fd(handle);
                        self.crt_alloc_stream(fd)
                    }
                    Err(e) => {
                        self.crt_set_errno(e.win32_code());
                        0
                    }
                }
            }
            "fdopen" => {
                let fd = arg(args, 0);
                if self.crt_files.contains_key(&fd) {
                    self.crt_alloc_stream(fd)
                } else {
                    self.crt_set_errno(9);
                    0
                }
            }
            "fclose" => {
                let stream = arg(args, 0);
                let fd = self.crt_stream_fd(stream);
                if self.crt_files.contains_key(&fd) {
                    let _ = self.heap.free(self.heap.default_handle(), stream);
                    if self.crt_close_fd(fd) { 0 } else { u64::MAX }
                } else if fd <= 2 {
                    0
                } else {
                    u64::MAX
                }
            }
            "fread" => {
                let stream = arg(args, 3);
                let fd = self.crt_stream_fd(stream);
                let size = arg(args, 1);
                let nmemb = arg(args, 2);
                let total = size.saturating_mul(nmemb);
                if total == 0 || size == 0 {
                    0
                } else if let Some(state) = self.crt_files.get_mut(&fd) {
                    let mut buf = vec![0u8; total.min(1 << 26) as usize];
                    let mut filled = 0usize;
                    while filled < buf.len() {
                        if let Some(b) = state.pushback.pop_front() {
                            buf[filled] = b;
                            filled += 1;
                            continue;
                        }
                        match self.files.read(state.handle, &mut buf[filled..]) {
                            Ok(0) => break,
                            Ok(n) => filled += n,
                            Err(_) => break,
                        }
                    }
                    if filled < buf.len() {
                        self.crt_files.get_mut(&fd).map(|s| s.eof = true);
                    }
                    let _ = self.memory.write(arg(args, 0), &buf[..filled]);
                    (filled as u64) / size
                } else {
                    0
                }
            }
            "fwrite" => {
                let stream = arg(args, 3);
                let fd = self.crt_stream_fd(stream);
                let size = arg(args, 1);
                let nmemb = arg(args, 2);
                let total = size.saturating_mul(nmemb);
                let bytes = self.read_bytes(arg(args, 0), total).unwrap_or_default();
                if let Some(state) = self.crt_files.get(&fd) {
                    let handle = state.handle;
                    match self.files.write(handle, &bytes) {
                        Ok(n) => {
                            if size == 0 {
                                0
                            } else {
                                (n as u64) / size
                            }
                        }
                        Err(_) => 0,
                    }
                } else if fd == 1 || fd == 2 {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if self.debug_log.len() >= DEBUG_LOG_LIMIT {
                        self.debug_log.remove(0);
                    }
                    self.debug_log.push(text);
                    arg(args, 2)
                } else {
                    arg(args, 2)
                }
            }
            "fseek" | "fseeki64" => {
                // On x86 the 64-bit offset of _fseeki64 takes two stack slots.
                let (offset, origin_index) = if key == "fseeki64" && self.arch == GuestArch::X86 {
                    (((arg(args, 2) << 32) | (arg(args, 1) & 0xffff_ffff)) as i64, 3)
                } else {
                    (arg(args, 1) as i64, 2)
                };
                let fd = self.crt_stream_fd(arg(args, 0));
                match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        state.pushback.clear();
                        state.eof = false;
                        let handle = state.handle;
                        match self
                            .files
                            .seek(handle, offset, arg(args, origin_index) as u32)
                        {
                            Ok(_) => 0,
                            Err(_) => u64::MAX,
                        }
                    }
                    None => u64::MAX,
                }
            }
            "ftell" | "ftelli64" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                match self.crt_files.get(&fd) {
                    Some(state) => self.files.tell(state.handle).unwrap_or(u64::MAX),
                    None => u64::MAX,
                }
            }
            "rewind" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                if let Some(state) = self.crt_files.get_mut(&fd) {
                    state.pushback.clear();
                    state.eof = false;
                    let handle = state.handle;
                    let _ = self.files.seek(handle, 0, 0);
                }
                0
            }
            "fflush" => 0,
            "ferror" => 0,
            "feof" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                u64::from(self.crt_files.get(&fd).is_some_and(|s| s.eof))
            }
            "fgetc" | "getc" | "_fgetc_nolock" | "fgetc_nolock" | "_getc_nolock"
            | "getc_nolock" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                let result = match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        if let Some(b) = state.pushback.pop_front() {
                            u64::from(b)
                        } else {
                            let mut buf = [0u8; 1];
                            match self.files.read(state.handle, &mut buf) {
                                Ok(1) => u64::from(buf[0]),
                                _ => {
                                    if let Some(s) = self.crt_files.get_mut(&fd) {
                                        s.eof = true;
                                    }
                                    u64::MAX
                                }
                            }
                        }
                    }
                    None => u64::MAX,
                };
                result
            }
            "ungetc" => {
                let stream = arg(args, 1);
                let fd = self.crt_stream_fd(stream);
                let c = (arg(args, 0) & 0xff) as u8;
                match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        state.pushback.push_front(c);
                        state.eof = false;
                        u64::from(c)
                    }
                    None => u64::MAX,
                }
            }
            "fgetwc" | "getwc" | "_fgetwc_nolock" | "fgetwc_nolock" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                let mut bytes = [0u8; 2];
                let mut got = 0usize;
                let mut failed = false;
                match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        while got < 2 {
                            if let Some(b) = state.pushback.pop_front() {
                                bytes[got] = b;
                                got += 1;
                                continue;
                            }
                            let mut buf = [0u8; 1];
                            match self.files.read(state.handle, &mut buf) {
                                Ok(1) => {
                                    bytes[got] = buf[0];
                                    got += 1;
                                }
                                _ => {
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        if failed {
                            state.eof = true;
                        }
                    }
                    None => failed = true,
                }
                if failed {
                    u64::MAX // WEOF
                } else {
                    u64::from(u32::from(u16::from_le_bytes(bytes)))
                }
            }
            "ungetwc" => {
                let fd = self.crt_stream_fd(arg(args, 1));
                let c = arg(args, 0) as u16;
                match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        state.pushback.push_front((c >> 8) as u8);
                        state.pushback.push_front((c & 0xff) as u8);
                        state.eof = false;
                        u64::from(u32::from(c))
                    }
                    None => u64::MAX,
                }
            }
            "fputwc" | "putwc" | "_fputwc_nolock" | "fputwc_nolock" => {
                let c = arg(args, 0) as u16;
                let fd = self.crt_stream_fd(arg(args, 1));
                match self.crt_files.get(&fd) {
                    Some(state) => match self.files.write(state.handle, &c.to_le_bytes()) {
                        Ok(2) => u64::from(u32::from(c)),
                        _ => u64::MAX,
                    },
                    None => u64::from(u32::from(c)),
                }
            }
            "get_stream_buffer_pointers" | "_get_stream_buffer_pointers" => {
                // No retained stream buffer is modelled; report empty
                // ranges at the null pointer so callers see a valid stream.
                for index in 1..=3 {
                    let out = arg(args, index);
                    if out != 0 {
                        let _ = if self.arch == GuestArch::X64 {
                            self.memory.write_u64(out, 0)
                        } else {
                            self.memory.write_u32(out, 0)
                        };
                    }
                }
                0
            }
            "fgets" => {
                let stream = arg(args, 2);
                let fd = self.crt_stream_fd(stream);
                let size = arg(args, 1) as usize;
                if size == 0 {
                    0
                } else if let Some(state) = self.crt_files.get_mut(&fd) {
                    let mut out: Vec<u8> = Vec::new();
                    let handle = state.handle;
                    while out.len() < size - 1 {
                        if let Some(b) = state.pushback.pop_front() {
                            out.push(b);
                            if b == b'\n' {
                                break;
                            }
                            continue;
                        }
                        let mut chunk = vec![0u8; (size - 1 - out.len()).min(4096)];
                        match self.files.read(handle, &mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                chunk.truncate(n);
                                if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                                    let extra: Vec<u8> = chunk[pos + 1..].to_vec();
                                    chunk.truncate(pos + 1);
                                    out.extend_from_slice(&chunk);
                                    if let Some(s) = self.crt_files.get_mut(&fd) {
                                        for b in extra.iter().rev() {
                                            s.pushback.push_front(*b);
                                        }
                                    }
                                    break;
                                }
                                out.extend_from_slice(&chunk);
                            }
                            Err(_) => break,
                        }
                    }
                    if out.is_empty() {
                        if let Some(s) = self.crt_files.get_mut(&fd) {
                            s.eof = true;
                        }
                        0
                    } else {
                        let buf = arg(args, 0);
                        let _ = self.memory.write(buf, &out);
                        let _ = self.memory.write_u8(buf + out.len() as u64, 0);
                        buf
                    }
                } else {
                    0
                }
            }
            "fputc" | "putc" | "_fputc_nolock" | "fputc_nolock" | "_putc_nolock"
            | "putc_nolock" => {
                let c = (arg(args, 0) & 0xff) as u8;
                let fd = self.crt_stream_fd(arg(args, 1));
                match self.crt_files.get(&fd) {
                    Some(state) => match self.files.write(state.handle, &[c]) {
                        Ok(1) => u64::from(c),
                        _ => u64::MAX,
                    },
                    None => u64::from(c),
                }
            }
            "stat64" | "stati64" | "stat64i32" | "stat32i64" | "stat" | "stat32" | "_stat"
            | "_stat64i32" | "_stat32i64" => {
                let path = String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned();
                let buf = arg(args, 1);
                self.sync_sandbox_current_dir();
                match self.files.stat_info(&path) {
                    Ok(info) => {
                        if self.crt_fill_stat(buf, &info) {
                            0
                        } else {
                            u64::MAX
                        }
                    }
                    Err(e) => {
                        self.crt_set_errno(e.win32_code());
                        u64::MAX
                    }
                }
            }
            "fstat64" | "fstati64" | "fstat32" | "fstat" | "_fstat" | "_fstat32" => {
                let fd = arg(args, 0);
                let buf = arg(args, 1);
                if fd <= 2 {
                    let info = crate::files::StatInfo {
                        is_dir: false,
                        size: 0,
                        readonly: false,
                        mtime_unix: 0,
                    };
                    if self.crt_fill_stat(buf, &info) {
                        // Character device mode for stdio descriptors.
                        let off = if self.arch == GuestArch::X64 { 16 } else { 8 };
                        let _ = self.memory.write_u16(buf + off, 0x2000);
                        0
                    } else {
                        u64::MAX
                    }
                } else {
                    match self.crt_files.get(&fd) {
                        Some(state) => {
                            let handle = state.handle;
                            match self.files.handle_info(handle) {
                                Some((_, info)) => {
                                    if self.crt_fill_stat(buf, &info) {
                                        0
                                    } else {
                                        u64::MAX
                                    }
                                }
                                None => {
                                    self.crt_set_errno(9);
                                    u64::MAX
                                }
                            }
                        }
                        None => {
                            self.crt_set_errno(9);
                            u64::MAX
                        }
                    }
                }
            }
            "lseek" => {
                let fd = arg(args, 0);
                match self.crt_files.get(&fd) {
                    Some(state) => self
                        .files
                        .seek(state.handle, arg(args, 1) as i64, arg(args, 2) as u32)
                        .unwrap_or(u64::MAX),
                    None => u64::MAX,
                }
            }
            "read" => {
                let fd = arg(args, 0);
                let count = arg(args, 2) as usize;
                match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        let mut buf = vec![0u8; count.min(1 << 26)];
                        let mut filled = 0usize;
                        while filled < buf.len() {
                            if let Some(b) = state.pushback.pop_front() {
                                buf[filled] = b;
                                filled += 1;
                                continue;
                            }
                            match self.files.read(state.handle, &mut buf[filled..]) {
                                Ok(0) => break,
                                Ok(n) => filled += n,
                                Err(_) => break,
                            }
                        }
                        let _ = self.memory.write(arg(args, 1), &buf[..filled]);
                        filled as u64
                    }
                    None => u64::MAX,
                }
            }
            "write" => {
                let fd = arg(args, 0);
                let count = arg(args, 2) as usize;
                let bytes = self
                    .read_bytes(arg(args, 1), count as u64)
                    .unwrap_or_default();
                if fd == 1 || fd == 2 {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if self.debug_log.len() >= DEBUG_LOG_LIMIT {
                        self.debug_log.remove(0);
                    }
                    self.debug_log.push(text);
                    count as u64
                } else {
                    match self.crt_files.get(&fd) {
                        Some(state) => self
                            .files
                            .write(state.handle, &bytes)
                            .map_or(u64::MAX, |n| n as u64),
                        None => u64::MAX,
                    }
                }
            }
            "close" => {
                let fd = arg(args, 0);
                if self.crt_close_fd(fd) { 0 } else { u64::MAX }
            }
            "get_osfhandle" => {
                let fd = arg(args, 0);
                match self.crt_files.get(&fd) {
                    Some(state) => state.handle,
                    None => u64::MAX,
                }
            }
            "open_osfhandle" => {
                let handle = arg(args, 0);
                if self.files.handle_info(handle).is_some() {
                    self.crt_register_fd(handle)
                } else {
                    u64::MAX
                }
            }
            "open" => {
                let path = String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned();
                self.crt_open_descriptor(path, arg(args, 1) as u32, 0x40)
            }
            "wopen" => {
                let path = self
                    .read_guest_string(arg(args, 0), true)
                    .unwrap_or_default();
                self.crt_open_descriptor(path, arg(args, 1) as u32, 0x40)
            }
            "sopen" => {
                let path = String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned();
                self.crt_open_descriptor(path, arg(args, 1) as u32, arg(args, 2) as u32)
            }
            "wsopen" => {
                let path = self
                    .read_guest_string(arg(args, 0), true)
                    .unwrap_or_default();
                self.crt_open_descriptor(path, arg(args, 1) as u32, arg(args, 2) as u32)
            }
            "setmode" => {
                let fd = arg(args, 0);
                let requested = arg(args, 1) as u32;
                if fd > 2 && !self.crt_files.contains_key(&fd) {
                    self.crt_set_errno_raw(9);
                    u64::MAX
                } else {
                    let previous = self.crt.stream_modes.get(&fd).copied().unwrap_or(0x4000);
                    self.crt.stream_modes.insert(fd, requested & 0x7c000);
                    u64::from(previous)
                }
            }
            "dup" => {
                let fd = arg(args, 0);
                match self.crt_files.get(&fd).map(|state| state.handle) {
                    Some(handle) => self.crt_register_fd(handle),
                    None => {
                        self.crt_set_errno_raw(9);
                        u64::MAX
                    }
                }
            }
            "dup2" => {
                let old_fd = arg(args, 0);
                let new_fd = arg(args, 1);
                match self.crt_files.get(&old_fd).map(|state| state.handle) {
                    Some(handle) => {
                        if new_fd != old_fd {
                            let _ = self.crt_close_fd(new_fd);
                            self.crt_files.insert(new_fd, Self::crt_file_state(handle));
                        }
                        new_fd
                    }
                    None => {
                        self.crt_set_errno_raw(9);
                        u64::MAX
                    }
                }
            }
            "clearerr" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                if let Some(state) = self.crt_files.get_mut(&fd) {
                    state.eof = false;
                    state.error = false;
                }
                0
            }
            "fgetpos" => {
                // fpos_t is __int64 in the UCRT on both guest architectures.
                let fd = self.crt_stream_fd(arg(args, 0));
                match self.crt_files.get(&fd) {
                    Some(state) => match self.files.tell(state.handle) {
                        Ok(position) => {
                            let _ = self.memory.write_u64(arg(args, 1), position);
                            0
                        }
                        Err(_) => {
                            self.crt_set_errno_raw(9);
                            u64::MAX
                        }
                    },
                    None => {
                        self.crt_set_errno_raw(9);
                        u64::MAX
                    }
                }
            }
            "fsetpos" => {
                let fd = self.crt_stream_fd(arg(args, 0));
                let position = self.memory.read_u64(arg(args, 1)).unwrap_or(0) as i64;
                match self.crt_files.get_mut(&fd) {
                    Some(state) => {
                        state.eof = false;
                        state.error = false;
                        state.pushback.clear();
                        let handle = state.handle;
                        match self.files.seek(handle, position, 0) {
                            Ok(_) => 0,
                            Err(_) => u64::MAX,
                        }
                    }
                    None => u64::MAX,
                }
            }
            "tmpfile" => {
                let directory = self.crt_temp_directory();
                let name = self.crt_temp_name(&directory, "tmp");
                // Prefer the guest temp directory, but fall back to the
                // current directory when the sandbox does not map it.
                let candidates = [format!("{directory}{name}"), name.clone()];
                let mut result = 0;
                for path in candidates {
                    let params = OpenParams {
                        path,
                        read: true,
                        write: true,
                        append: false,
                        delete_access: false,
                        share_read: true,
                        share_write: true,
                        share_delete: true,
                        disposition: 2, // CREATE_ALWAYS
                        attributes: 0x80,
                        flags: 0x0400_0000, // FILE_FLAG_DELETE_ON_CLOSE
                    };
                    self.sync_sandbox_current_dir();
                    if let Ok(handle) = self.files.open(&params, &mut self.handles) {
                        let fd = self.crt_register_fd(handle);
                        result = self.crt_alloc_stream(fd);
                        break;
                    }
                }
                result
            }
            "tmpnam" | "tempnam" => {
                let directory = if key == "tempnam" && arg(args, 0) != 0 {
                    String::from_utf8_lossy(&self.crt_cbytes(arg(args, 0))).into_owned()
                } else {
                    self.crt_temp_directory()
                };
                let prefix = if key == "tempnam" && arg(args, 1) != 0 {
                    String::from_utf8_lossy(&self.crt_cbytes(arg(args, 1))).into_owned()
                } else {
                    "TMP".to_owned()
                };
                let name = self.crt_temp_name(&directory, &prefix);
                if key == "tempnam" {
                    // _tempnam returns a heap string owned by the caller.
                    let mut bytes = name.into_bytes();
                    bytes.push(0);
                    let pointer = self.crt_alloc_default(bytes.len() as u64);
                    if pointer != 0 {
                        let _ = self.memory.write(pointer, &bytes);
                    }
                    pointer
                } else {
                    let buffer = arg(args, 0);
                    if buffer == 0 {
                        // tmpnam(NULL) returns an internal static buffer.
                        let at = self.crt_scratch + 0xa00;
                        let _ = self.memory.write(at, name.as_bytes());
                        let _ = self.memory.write_u8(at + name.len() as u64, 0);
                        at
                    } else {
                        let _ = self.memory.write(buffer, name.as_bytes());
                        let _ = self.memory.write_u8(buffer + name.len() as u64, 0);
                        buffer
                    }
                }
            }
            "kbhit" => {
                // No interactive console queue exists; report pending bytes
                // only when stdin is an open stream with data left.
                let stream = self.crt_std_stream(0);
                let fd = self.crt_stream_fd(stream);
                match self.crt_files.get(&fd) {
                    Some(state) if !state.pushback.is_empty() => 1,
                    Some(state) => {
                        let handle = state.handle;
                        match self.files.handle_info(handle) {
                            Some((_, info)) => {
                                let position = self.files.tell(handle).unwrap_or(0);
                                u64::from(!info.is_dir && position < info.size)
                            }
                            None => 0,
                        }
                    }
                    None => 0,
                }
            }
            "locking" => {
                let fd = arg(args, 0);
                let mode = arg(args, 1) as u32;
                let count = arg(args, 2);
                let Some(handle) = self.crt_files.get(&fd).map(|state| state.handle) else {
                    self.crt_set_errno_raw(9);
                    return Some(u64::MAX);
                };
                let Ok(position) = self.files.tell(handle) else {
                    self.crt_set_errno_raw(9);
                    return Some(u64::MAX);
                };
                match mode {
                    0 => {
                        // _LK_UNLCK: drop every locked range that overlaps.
                        if let Some(locks) = self.crt.byte_locks.get_mut(&fd) {
                            locks.retain(|(start, length, _)| {
                                let end = start.saturating_add(*length);
                                position >= end
                                    || start.saturating_add(count) <= *start
                            });
                        }
                        0
                    }
                    1..=4 => {
                        let overlaps = |start: &u64, length: &u64| {
                            position < start.saturating_add(*length)
                                && *start < position.saturating_add(count)
                        };
                        // Windows byte-range locks are exclusive regardless of
                        // the _LK_RLCK/_LK_NBRLCK spelling.
                        let conflict = self
                            .crt
                            .byte_locks
                            .values()
                            .flatten()
                            .any(|(start, length, _)| overlaps(start, length));
                        if conflict {
                            self.crt_set_errno_raw(13); // EACCES
                            u64::MAX
                        } else {
                            self.crt
                                .byte_locks
                                .entry(fd)
                                .or_default()
                                .push((position, count, true));
                            0
                        }
                    }
                    _ => {
                        self.crt_set_errno_raw(22); // EINVAL
                        u64::MAX
                    }
                }
            }
            "system" => {
                // The child-process model only records processes; it never
                // executes them, so no command processor can run here.
                if arg(args, 0) == 0 {
                    0
                } else {
                    self.crt_set_errno_raw(2); // ENOENT
                    u64::MAX
                }
            }
            "popen" => {
                // The child is recorded but never executed (same model as
                // `system`), so the returned stream is an empty pipe: reads
                // hit EOF and writes are discarded into a temporary file.
                let mode = String::from_utf8_lossy(&self.crt_cbytes(arg(args, 1)))
                    .to_ascii_lowercase();
                let readable = matches!(mode.as_str(), "r" | "rb" | "rt");
                let writable = matches!(mode.as_str(), "w" | "wb" | "wt");
                if arg(args, 0) == 0 || (!readable && !writable) {
                    self.crt_set_errno_raw(22); // EINVAL
                    0
                } else {
                    let name =
                        format!("nex_popen_{:x}_{:x}.tmp", self.process_id, self.next_crt_fd);
                    let mut directory = self
                        .env
                        .get("TMP")
                        .or_else(|| self.env.get("TEMP"))
                        .or_else(|| self.env.get("USERPROFILE"))
                        .map_or_else(|| "C:\\Windows".to_owned(), str::to_owned);
                    if !directory.ends_with('\\') {
                        directory.push('\\');
                    }
                    // Prefer the guest temp directory, falling back to the
                    // current directory when the sandbox does not map it
                    // (the same candidates `tmpfile` uses).
                    let candidates = [format!("{directory}{name}"), name];
                    let mut stream = 0;
                    for path in candidates {
                        let params = OpenParams {
                            path,
                            read: true,
                            write: true,
                            append: false,
                            delete_access: false,
                            share_read: true,
                            share_write: true,
                            share_delete: true,
                            disposition: 2, // CREATE_ALWAYS
                            attributes: 0x80,
                            flags: 0x0400_0000, // FILE_FLAG_DELETE_ON_CLOSE
                        };
                        self.sync_sandbox_current_dir();
                        if let Ok(handle) = self.files.open(&params, &mut self.handles) {
                            let fd = self.crt_register_fd(handle);
                            stream = self.crt_alloc_stream(fd);
                            self.crt.popen_streams.insert(stream, fd);
                            break;
                        }
                    }
                    if stream == 0 {
                        self.crt_set_errno_raw(5); // EIO
                    }
                    stream
                }
            }
            "pclose" => {
                // No child ever ran, so there is no exit status to report:
                // close the pipe stream and fail with ECHILD.
                match self.crt.popen_streams.remove(&arg(args, 0)) {
                    Some(fd) => {
                        let _ = self.crt_close_fd(fd);
                        self.crt_set_errno_raw(10); // ECHILD
                        u64::MAX
                    }
                    None => {
                        self.crt_set_errno_raw(9); // EBADF
                        u64::MAX
                    }
                }
            }
            "spawnv" | "spawnve" | "execv" | "execve" => {
                // Same limit as `system`: a child would be recorded but never
                // run, so report an honest failure instead of a phantom pid.
                self.crt_set_errno_raw(2); // ENOENT
                u64::MAX
            }
            "cwait" => {
                let stat_ptr = arg(args, 0);
                let handle = arg(args, 1);
                match self
                    .children
                    .iter()
                    .find(|child| child.process_handle == handle)
                {
                    Some(child) => match child.exit_code {
                        Some(code) => {
                            if stat_ptr != 0 {
                                let _ = self.memory.write_u32(stat_ptr, code);
                            }
                            u64::from(child.pid)
                        }
                        None => {
                            // A running child cannot be awaited synchronously
                            // inside an API call; report it as not exited.
                            self.crt_set_errno_raw(11); // EAGAIN
                            u64::MAX
                        }
                    },
                    None => {
                        self.crt_set_errno_raw(10); // ECHILD
                        u64::MAX
                    }
                }
            }
            "isatty" => 0,
            "setvbuf" | "setbuf" => 0,
            "printf" | "vprintf" | "fprintf" | "vfprintf" | "sprintf" | "vsprintf" | "snprintf"
            | "vsnprintf" | "stdio_common_vsprintf" | "stdio_common_vsprintf_s"
            | "stdio_common_vfprintf" | "stdio_common_vswprintf"
            | "stdio_common_vswprintf_s" | "stdio_common_vfwprintf" | "wprintf" | "fwprintf"
            | "puts" | "fputs" | "putchar" | "perror" | "sscanf" | "vsscanf"
            | "stdio_common_vsscanf" | "scanf" | "fscanf" | "vscanf" | "vfscanf" => {
                self.crt_printf(key.as_str(), name, args)?
            }
            "iob" => self.crt_iob_address(),
            "mb_cur_max" => {
                let slot = self.crt_scratch + 0x378;
                let _ = self.memory.write_u32(slot, 1);
                slot
            }
            "p___argc" | "__p___argc" | "_p___argc" => self.crt_scratch + 0x300,
            "p___argv" | "__p___argv" | "_p___argv" => self.crt_scratch + 0x308,
            "p___wargv" | "__p___wargv" | "_p___wargv" => self.crt_scratch + 0x310,
            "p___wchar" | "__p___wchar" | "_p___wchar" => self.crt_scratch + 0x318,
            "p__acmdln" | "__p__acmdln" | "_p__acmdln" => {
                // Pointer to the narrow command-line string variable.
                let slot = self.crt_scratch + 0x320;
                let value = self.command_line_address;
                if self.arch == GuestArch::X64 {
                    let _ = self.memory.write_u64(slot, value);
                } else {
                    let _ = self.memory.write_u32(slot, value as u32);
                }
                slot
            }
            "configure_narrow_argv" | "_configure_narrow_argv" => self.crt_configure_argv(false),
            "configure_wide_argv" | "_configure_wide_argv" => self.crt_configure_argv(true),
            "errno" | "_errno" | "__errno_location" => self.crt_scratch + 0x360,
            "doserrno" | "_doserrno" | "__doserrno_location" => self.crt_scratch + 0x368,
            "initenv" | "__initenv" | "_initenv" => self.crt_scratch + 0x328,
            "winmajor" | "_winmajor" | "__winmajor" => {
                let slot = self.crt_scratch + 0x3a0;
                let _ = self.memory.write_u32(slot, 10);
                slot
            }
            "p___environ" | "__p___environ" | "_p___environ" | "p__environ" | "_p__environ" => {
                self.crt_scratch + 0x328
            }
            "p___wenviron" | "__p___wenviron" | "_p___wenviron" | "p__wenviron"
            | "_p__wenviron" => self.crt_scratch + 0x330,
            "daylight" | "_daylight" | "__daylight" => self.crt_scratch + 0x340,
            "timezone" | "_timezone" | "__timezone" => self.crt_scratch + 0x348,
            "tzname" | "_tzname" | "__tzname" => self.crt_scratch + 0x3e0,
            "p__fmode" | "__p__fmode" | "_p__fmode" => self.crt_scratch + 0x358,
            "p__commode" | "__p__commode" | "_p__commode" => self.crt_scratch + 0x370,
            "set_fmode" | "_set_fmode" => {
                // _set_fmode(int): store the new _fmode value, return the old.
                let slot = self.crt_scratch + 0x358;
                let old = u64::from(self.memory.read_u32(slot).unwrap_or(0));
                let _ = self.memory.write_u32(slot, arg(args, 0) as u32);
                old
            }
            "p__commode" | "__p__commode" | "_p__commode" => self.crt_scratch + 0x370,
            "setusermatherr" | "__setusermatherr" | "_setusermatherr" => {
                // Returns the address of the math-error handler slot;
                // stage the requested handler there.
                let slot = self.crt_scratch + 0x338;
                if self.arch == GuestArch::X64 {
                    let _ = self.memory.write_u64(slot, arg(args, 0));
                } else {
                    let _ = self.memory.write_u32(slot, arg(args, 0) as u32);
                }
                slot
            }
            "cexit" | "c_exit" | "_cexit" | "_c_exit" => 0,
            "exit" | "_exit" | "_Exit" => {
                let code = arg(args, 0) as u32;
                self.begin_clean_shutdown(code);
                0
            }
            "abort" => {
                self.begin_clean_shutdown(3);
                0
            }
            "cexit" | "_cexit" => {
                self.begin_clean_shutdown(arg(args, 0) as u32);
                0
            }
            "configthreadlocale" | "_configthreadlocale" => 0,
            "set_app_type" | "_set_app_type" => 0,
            "initterm" | "_initterm" | "initterm_e" | "_initterm_e" => 0,
            "c_specific_handler" | "__c_specific_handler" => 0,
            "cppxcptfilter" | "__cppxcptfilter" => 1,
            "crt_debugger_hook" | "_crt_debugger_hook" => 0,
            "time" | "_time64" => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let ptr = arg(args, 0);
                if ptr != 0 {
                    let _ = match self.arch {
                        GuestArch::X64 => self.memory.write_u64(ptr, secs),
                        GuestArch::X86 => self.memory.write_u32(ptr, secs as u32),
                    };
                }
                secs
            }
            "isalpha" | "isdigit" | "isalnum" | "isspace" | "isupper" | "islower" | "ispunct"
            | "isxdigit" | "iscntrl" | "isprint" | "isgraph" | "isblank" => {
                // C-locale single-byte ctype predicates. CPython's
                // vgetargs relies on isalpha() to recognize argument
                // format units, so returning 0 here breaks every
                // PyArg_ParseTuple count.
                let c = (arg(args, 0) & 0xff) as u8;
                let yes = match key.as_str() {
                    "isalpha" => c.is_ascii_alphabetic(),
                    "isdigit" => c.is_ascii_digit(),
                    "isalnum" => c.is_ascii_alphanumeric(),
                    "isspace" => matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'),
                    "isupper" => c.is_ascii_uppercase(),
                    "islower" => c.is_ascii_lowercase(),
                    "ispunct" => c.is_ascii_punctuation(),
                    "isxdigit" => c.is_ascii_hexdigit(),
                    "iscntrl" => c.is_ascii_control(),
                    "isprint" => (0x20..=0x7e).contains(&c),
                    "isgraph" => (0x21..=0x7e).contains(&c),
                    _ => c == b' ' || c == b'\t',
                };
                u64::from(yes)
            }
            "isascii" | "_isascii" => {
                let c = arg(args, 0) as i32;
                u64::from((0..128).contains(&c))
            }
            "iswalpha" | "iswdigit" | "iswalnum" | "iswspace" | "iswupper" | "iswlower"
            | "iswpunct" | "iswxdigit" | "iswcntrl" | "iswprint" | "iswgraph" | "iswblank" => {
                // Wide-character ctype predicates (single code unit).
                let c = arg(args, 0) as u32;
                let yes = char::from_u32(c).map_or(false, |ch| match key.as_str() {
                    "iswalpha" => ch.is_alphabetic(),
                    "iswdigit" => ch.is_ascii_digit(),
                    "iswalnum" => ch.is_alphanumeric(),
                    "iswspace" => ch.is_whitespace(),
                    "iswupper" => ch.is_uppercase(),
                    "iswlower" => ch.is_lowercase(),
                    "iswpunct" => ch.is_ascii_punctuation(),
                    "iswxdigit" => ch.is_ascii_hexdigit(),
                    "iswcntrl" => ch.is_control(),
                    "iswprint" => !ch.is_control(),
                    "iswgraph" => !ch.is_control() && !ch.is_whitespace(),
                    _ => ch == ' ' || ch == '\t',
                });
                u64::from(yes)
            }
            "towlower" | "towupper" => {
                let converted = char::from_u32(arg(args, 0) as u32).map_or(arg(args, 0), |ch| {
                    let mapped = if key == "towlower" {
                        ch.to_lowercase().next()
                    } else {
                        ch.to_uppercase().next()
                    };
                    mapped.map_or(arg(args, 0), |m| u64::from(m as u32))
                });
                converted
            }
            "tolower" => u64::from(((arg(args, 0) & 0xff) as u8).to_ascii_lowercase()),
            "toupper" => u64::from(((arg(args, 0) & 0xff) as u8).to_ascii_uppercase()),
            _ if key.contains("stdio_common_") => self.crt_printf(key.as_str(), name, args)?,
            _ => crate::crtmath::dispatch(self, key.as_str(), args)
                .or_else(|| crate::crtextra::dispatch(self, &key, args))?,
        };
        Some(result)
    }

    /// Route a stdio formatting export, distinguishing `snprintf` from the
    /// legacy `_snprintf` (same normalised name, different truncation
    /// semantics).
    fn crt_printf(&mut self, key: &str, raw_name: &str, args: &[u64]) -> Option<u64> {
        let legacy = matches!(key, "snprintf" | "vsnprintf")
            && raw_name.trim_start_matches("_o_").starts_with('_');
        let effective = if legacy {
            format!("{key}_legacy")
        } else {
            key.to_owned()
        };
        crate::crtprintf::dispatch(self, &effective, args)
    }
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let mut dp = vec![vec![false; name.len() + 1]; pattern.len() + 1];
    dp[0][0] = true;
    for i in 1..=pattern.len() {
        if pattern[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=pattern.len() {
        for j in 1..=name.len() {
            dp[i][j] = match pattern[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                other => dp[i - 1][j - 1] && other.eq_ignore_ascii_case(&name[j - 1]),
            };
        }
    }
    dp[pattern.len()][name.len()]
}

impl NativeModule {
    fn normalize_name(&mut self) {
        let key = normalize_module(&self.name);
        self.name = format!("{key}.dll");
    }
}

/// Decode a Win32 protection constant that may carry the `PAGE_GUARD`
/// modifier (and the `PAGE_TARGETS_NO_UPDATE` / `PAGE_TARGETS_INVALID`
/// bits, which are ignored).  Returns the base protection and whether the
/// guard modifier was present.
fn decode_protect(raw: u32) -> Option<(Protect, bool)> {
    const IGNORED_MODIFIERS: u32 = 0x4000_0000; // PAGE_TARGETS_NO_UPDATE
    let guard = raw & PAGE_GUARD != 0;
    let base = raw & !PAGE_GUARD & !IGNORED_MODIFIERS;
    Protect::from_win32(base).map(|p| (p, guard))
}

/// First token of a command line (quoted token or whitespace-delimited).
fn first_cmdline_token(command_line: &str) -> String {
    let text = command_line.trim_start();
    if let Some(rest) = text.strip_prefix('"') {
        return rest.split('"').next().unwrap_or_default().to_owned();
    }
    text.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn setup_area(memory: &mut WindowsMemory, base: u64, size: u64) -> u64 {
    match memory.reserve(base, size) {
        Ok(reserved) => match memory.commit(reserved, size, Protect::ReadWrite) {
            Ok(()) => reserved,
            Err(_) => 0,
        },
        Err(_) => 0,
    }
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Host-bind address for a guest bind request: loopback IPs keep
/// their port on loopback; unspecified and external addresses are
/// rewritten to loopback (same port) so host sockets are never
/// exposed beyond the device (net-review loopback policy).
fn loopback_host_addr(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    match addr {
        std::net::SocketAddr::V4(v4) => {
            let ip = if v4.ip().is_loopback() {
                *v4.ip()
            } else {
                std::net::Ipv4Addr::LOCALHOST
            };
            std::net::SocketAddr::from((ip, v4.port()))
        }
        std::net::SocketAddr::V6(v6) => {
            let ip = if v6.ip().is_loopback() {
                *v6.ip()
            } else {
                std::net::Ipv6Addr::LOCALHOST
            };
            std::net::SocketAddr::from((ip, v6.port()))
        }
    }
}

/// SHA-1 digest used by the CryptoAPI hash object.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// MD5 digest used by the CryptoAPI/BCrypt hash objects (RFC 1321).
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee, 0xf57c_0faf, 0x4787_c62a, 0xa830_4613,
        0xfd46_9501, 0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be, 0x6b90_1122, 0xfd98_7193,
        0xa679_438e, 0x49b4_0821, 0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa, 0xd62f_105d,
        0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8, 0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed,
        0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a, 0xfffa_3942, 0x8771_f681, 0x6d9d_6122,
        0xfde5_380c, 0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70, 0x289b_7ec6, 0xeaa1_27fa,
        0xd4ef_3085, 0x0488_1d05, 0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665, 0xf429_2244,
        0x432a_ff97, 0xab94_23a7, 0xfc93_a039, 0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
        0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1, 0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb,
        0xeb86_d391,
    ];
    let (mut a0, mut b0, mut c0, mut d0) = (0x6745_2301u32, 0xefcd_ab89u32, 0x98ba_dcfeu32, 0x1032_5476u32);
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in msg.chunks(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Split `host[:port]` / `[v6][:port]` address text for
/// `WSAStringToAddress`.
fn parse_host_port(text: &str) -> (String, u16) {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let port = rest[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(0);
            return (host.to_owned(), port);
        }
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host.to_owned(), port.parse().unwrap_or(0))
        }
        _ => (text.to_owned(), 0),
    }
}

/// One-shot SHA-256 (FIPS 180-4) over `data`.
fn sha256_digest(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bitlen = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// SHA-512 digest using the RustCrypto `sha2` implementation.
fn sha512_digest(data: &[u8]) -> [u8; 64] {
    let mut hasher = Sha512::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Digest size for a CryptoAPI/BCrypt algorithm identifier.
fn crypto_digest_size(algid: u32) -> usize {
    match algid {
        0x8003 => 16,
        0x8004 => 20,
        0x800C => 32,
        0x800E => 64,
        _ => 0,
    }
}

/// Compute a supported CryptoAPI/BCrypt digest, or `None` for an unsupported
/// algorithm identifier.
fn crypto_digest(algid: u32, data: &[u8]) -> Option<Vec<u8>> {
    match algid {
        0x8003 => Some(md5(data).to_vec()),
        0x8004 => Some(sha1(data).to_vec()),
        0x800C => Some(sha256_digest(data).to_vec()),
        0x800E => Some(sha512_digest(data).to_vec()),
        _ => None,
    }
}

/// HMAC-SHA256 over concatenated parts (for PBKDF2).
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256_digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + parts.iter().map(|p| p.len()).sum::<usize>());
    for byte in &block {
        inner.push(byte ^ 0x36);
    }
    for part in parts {
        inner.extend_from_slice(part);
    }
    let inner_hash = sha256_digest(&inner);
    let mut outer = Vec::with_capacity(64 + 32);
    for byte in &block {
        outer.push(byte ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    sha256_digest(&outer)
}

/// Parse a dotted-quad IPv4 address.
fn parse_ipv4(text: &str) -> Option<[u8; 4]> {
    let mut parts = text.split('.');
    let mut octets = [0u8; 4];
    for octet in &mut octets {
        *octet = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(octets)
}

/// Largest certificate buffer accepted from a guest (1 MiB).
const MAX_CERTIFICATE_BYTES: u64 = 1 << 20;
/// `CRYPT_E_NOT_FOUND` - the store holds no further certificate.
const CRYPT_E_NOT_FOUND: u32 = 0x8009_2004;
/// `CRYPT_E_EXISTS` - the certificate is already in the store.
const CRYPT_E_EXISTS: u32 = 0x8009_2005;

impl Win32 {
    /// Allocate an empty certificate store and return its handle.
    /// `CertAddStoreToCollection(hDestinationStore, hSourceStore, dwFlags)`.
    fn cert_add_store_to_collection(&mut self, args: &[u64]) -> u64 {
        let dst = arg(args, 0);
        let src = arg(args, 1);
        let Some(certs) = self.cert_stores.get(&src).cloned() else {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        };
        match self.cert_stores.get_mut(&dst) {
            Some(target) => {
                target.extend(certs);
                1
            }
            None => {
                self.last_error = ERROR_INVALID_PARAMETER;
                0
            }
        }
    }

    /// `CertControlStore(hCertStore, dwFlags, dwCtrlType, pvCtrlPara)`.
    fn cert_control_store(&mut self, args: &[u64]) -> u64 {
        if self.cert_stores.contains_key(&arg(args, 0)) {
            1
        } else {
            self.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    }

    /// `CertFreeCertificateChain(pChainContext)`: chains are scratch
    /// contexts; freeing is accepted inertly.
    fn cert_free_certificate_chain(&mut self, args: &[u64]) -> u64 {
        u64::from(arg(args, 0) != 0)
    }

    /// `CertGetEnhancedKeyUsage(pCertContext, dwFlags, pUsage, pcbData)`.
    fn cert_get_enhanced_key_usage(&mut self, args: &[u64]) -> u64 {
        let usage = arg(args, 2);
        let cb_ptr = arg(args, 3);
        if cb_ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let capacity = self.memory.read_u32(cb_ptr).unwrap_or(0);
        if usage == 0 || capacity < 4 {
            let _ = self.memory.write_u32(cb_ptr, 4);
            self.last_error = 122;
            return 0;
        }
        let _ = self.memory.write_u32(usage, 0);
        let _ = self.memory.write_u32(cb_ptr, 4);
        1
    }

    /// `CryptProtectMemory` / `CryptUnprotectMemory`: reversible XOR
    /// keystream (DPAPI semantics are not modelled beyond roundtrip).
    fn crypt_protect_memory(&mut self, args: &[u64]) -> u64 {
        let data = arg(args, 0);
        let len = arg(args, 1) as usize;
        if data == 0 && len > 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        if len == 0 {
            return 1;
        }
        let mut bytes = vec![0u8; len.min(16 << 20)];
        let take = bytes.len();
        if self.memory.read(data, &mut bytes).is_err() {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let mut state: u32 = 0x9E37_79B9;
        for b in &mut bytes {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *b ^= (state >> 24) as u8;
        }
        let _ = self.memory.write(data, &bytes[..take]);
        1
    }

    /// `BCryptDeriveKeyPBKDF2(hAlgorithm, pbSecret, cbSecret, pbSalt,
    /// cbSalt, cIterations, cbDerivedKey, pbDerivedKey, dwFlags)`:
    /// PBKDF2-HMAC-SHA256 per the BCrypt specification.
    fn bcrypt_derive_pbkdf2(&mut self, args: &[u64]) -> u64 {
        if !self.crypto_providers.contains_key(&arg(args, 0)) {
            return 0xC000_000D; // STATUS_INVALID_PARAMETER
        }
        let secret_len = (arg(args, 2) as usize).min(1 << 20);
        let salt_len = (arg(args, 4) as usize).min(1 << 20);
        let iterations = arg(args, 5) as u32;
        let key_len = arg(args, 6) as usize;
        let out = arg(args, 7);
        if iterations == 0 || key_len == 0 || key_len > (1 << 20) || out == 0 {
            return 0xC000_000D;
        }
        let mut secret = vec![0u8; secret_len];
        let mut salt = vec![0u8; salt_len];
        if (secret_len > 0 && self.memory.read(arg(args, 1), &mut secret).is_err())
            || (salt_len > 0 && self.memory.read(arg(args, 3), &mut salt).is_err())
        {
            return 0xC000_000D;
        }
        let mut derived: Vec<u8> = Vec::with_capacity(key_len);
        let mut block_index: u32 = 1;
        while derived.len() < key_len {
            let mut u = hmac_sha256(&secret, &[&salt, &block_index.to_be_bytes()]);
            let mut t = u;
            for _ in 1..iterations {
                u = hmac_sha256(&secret, &[&u]);
                for i in 0..32 {
                    t[i] ^= u[i];
                }
            }
            derived.extend_from_slice(&t);
            block_index = block_index.wrapping_add(1);
        }
        derived.truncate(key_len);
        if self.memory.write(out, &derived).is_err() {
            return 0xC000_000D;
        }
        0 // STATUS_SUCCESS
    }

    fn cert_open_store(&mut self) -> u64 {
        let id = self.next_crypto;
        self.next_crypto += 1;
        self.cert_stores.insert(id, Vec::new());
        id
    }

    fn cert_close_store(&mut self, store: u64) -> u64 {
        if self.cert_stores.remove(&store).is_some() {
            1
        } else {
            self.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }

    fn cert_create_context(&mut self, encoding: u64, encoded: u64, length: u64) -> u64 {
        if encoding & 1 == 0 || encoded == 0 || length == 0 || length > MAX_CERTIFICATE_BYTES {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let mut der = vec![0u8; length as usize];
        if self.memory.read(encoded, &mut der).is_err() {
            self.last_error = ERROR_ACCESS_DENIED;
            return 0;
        }
        match crate::crypt32::build_context(&mut self.memory, self.arch, &der, 0) {
            Some((context, allocation)) => {
                self.cert_contexts.insert(context, allocation);
                context
            }
            None => {
                self.last_error = ERROR_INVALID_PARAMETER;
                0
            }
        }
    }

    fn cert_duplicate_context(&mut self, context: u64) -> u64 {
        if context == 0 {
            return 0;
        }
        match self.cert_contexts.get_mut(&context) {
            Some(allocation) => {
                allocation.refs = allocation.refs.saturating_add(1);
                context
            }
            None => {
                self.last_error = ERROR_INVALID_HANDLE;
                0
            }
        }
    }

    fn cert_free_context(&mut self, context: u64) {
        if context == 0 {
            return;
        }
        let released = match self.cert_contexts.get_mut(&context) {
            Some(allocation) => {
                allocation.refs = allocation.refs.saturating_sub(1);
                allocation.refs == 0
            }
            None => false,
        };
        if released {
            if let Some(allocation) = self.cert_contexts.remove(&context) {
                crate::crypt32::free_context(&mut self.memory, &allocation);
            }
        }
    }

    fn cert_enum_in_store(&mut self, store: u64, previous: u64) -> u64 {
        // Windows frees pPrevCertContext as part of enumeration.
        let previous_position = if previous != 0 {
            let entry = self.cert_contexts.get(&previous);
            let index = entry.map_or(usize::MAX, |allocation| allocation.enum_index);
            let encoded = entry.map(|allocation| allocation.encoded.clone());
            self.cert_free_context(previous);
            match encoded {
                Some(encoded) => Some((index, encoded)),
                None => {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    return 0;
                }
            }
        } else {
            None
        };
        let Some(certificates) = self.cert_stores.get(&store) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        let next_index = match previous_position {
            None => 0,
            // Contexts handed out by enumeration remember their position, so
            // duplicate certificates still advance.
            Some((index, _)) if index != usize::MAX => index + 1,
            // A context added through another API: fall back to its content.
            Some((_, encoded)) => match certificates.iter().position(|c| c == &encoded) {
                Some(index) => index + 1,
                None => {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    return 0;
                }
            },
        };
        let Some(der) = certificates.get(next_index).cloned() else {
            self.last_error = CRYPT_E_NOT_FOUND;
            return 0;
        };
        match crate::crypt32::build_context(&mut self.memory, self.arch, &der, store) {
            Some((context, mut allocation)) => {
                allocation.enum_index = next_index;
                self.cert_contexts.insert(context, allocation);
                context
            }
            None => {
                self.last_error = ERROR_INVALID_PARAMETER;
                0
            }
        }
    }

    /// Insert encoded certificate bytes into a store following the
    /// `CERT_STORE_ADD_*` disposition. Returns false (setting the error) on
    /// failure.
    fn cert_store_insert(&mut self, store: u64, der: &[u8], disposition: u64) -> bool {
        if !self.cert_stores.contains_key(&store) {
            self.last_error = ERROR_INVALID_HANDLE;
            return false;
        }
        let Some(certificate) = crate::crypt32::parse_certificate(der) else {
            self.last_error = ERROR_INVALID_PARAMETER;
            return false;
        };
        let certificates = self.cert_stores.get_mut(&store).expect("checked above");
        let existing = certificates.iter().position(|candidate| candidate == der);
        match disposition {
            // CERT_STORE_ADD_NEW
            1 => {
                if existing.is_some() {
                    self.last_error = CRYPT_E_EXISTS;
                    return false;
                }
                certificates.push(der.to_vec());
            }
            // CERT_STORE_ADD_USE_EXISTING
            2 => {
                if existing.is_none() {
                    certificates.push(der.to_vec());
                }
            }
            // CERT_STORE_ADD_REPLACE_EXISTING
            3 => match existing {
                Some(index) => certificates[index] = der.to_vec(),
                None => certificates.push(der.to_vec()),
            },
            // CERT_STORE_ADD_NEWER
            5 => {
                let newer = match existing {
                    None => true,
                    Some(index) => match crate::crypt32::parse_certificate(&certificates[index]) {
                        Some(current) => certificate.not_after > current.not_after,
                        None => true,
                    },
                };
                if newer {
                    match existing {
                        Some(index) => certificates[index] = der.to_vec(),
                        None => certificates.push(der.to_vec()),
                    }
                }
            }
            // CERT_STORE_ADD_ALWAYS and unknown dispositions append.
            _ => certificates.push(der.to_vec()),
        }
        true
    }

    fn cert_add_encoded_to_store(
        &mut self,
        store: u64,
        encoding: u64,
        encoded: u64,
        length: u64,
        disposition: u64,
        out: u64,
    ) -> u64 {
        if encoding & 1 == 0 || encoded == 0 || length == 0 || length > MAX_CERTIFICATE_BYTES {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let mut der = vec![0u8; length as usize];
        if self.memory.read(encoded, &mut der).is_err() {
            self.last_error = ERROR_ACCESS_DENIED;
            return 0;
        }
        if !self.cert_store_insert(store, &der, disposition) {
            return 0;
        }
        if out != 0 {
            match crate::crypt32::build_context(&mut self.memory, self.arch, &der, store) {
                Some((context, allocation)) => {
                    self.cert_contexts.insert(context, allocation);
                    self.write_ptr(out, context);
                }
                None => {
                    self.last_error = ERROR_INVALID_PARAMETER;
                    return 0;
                }
            }
        }
        1
    }

    fn cert_add_context_to_store(
        &mut self,
        store: u64,
        context: u64,
        disposition: u64,
        out: u64,
    ) -> u64 {
        let Some(allocation) = self.cert_contexts.get(&context) else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        let der = allocation.encoded.clone();
        if !self.cert_store_insert(store, &der, disposition) {
            return 0;
        }
        if out != 0 {
            let duplicate = self.cert_duplicate_context(context);
            self.write_ptr(out, duplicate);
        }
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup_scratch(win32: &mut Win32) {
        win32.memory.reserve(SCRATCH, 0x1_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
            .unwrap();
    }

    fn guest_string(win32: &mut Win32, address: u64, text: &str) {
        win32
            .memory
            .write(address, format!("{text}\0").as_bytes())
            .unwrap();
    }

    #[test]
    fn resolve_is_case_insensitive() {
        for module in [
            "KERNEL32.DLL",
            "kernel32",
            "C:\\Windows\\KernelBase.dll",
            "ntdll.dll",
            "USER32",
            "advapi32.dll",
        ] {
            assert_eq!(resolve(module, "GetLastError"), Some(ApiFn::GetLastError));
            assert_eq!(
                resolve(module, "_SetLastError@4"),
                Some(ApiFn::SetLastError)
            );
        }
        assert_eq!(
            resolve("user32.dll", "VirtualAlloc"),
            Some(ApiFn::VirtualAlloc)
        );
        assert_eq!(resolve("unknown.dll", "GetLastError"), None);
        assert_eq!(resolve("kernel32.dll", "NtCreateFile"), None);
        assert_eq!(
            resolve("kernel32.dll", "CreateFileA"),
            Some(ApiFn::CreateFileA)
        );
        assert_eq!(
            resolve("advapi32.dll", "RegQueryValueExW"),
            Some(ApiFn::RegQueryValueExW)
        );
    }

    #[test]
    fn create_process_as_user_delegates_to_create_process_w() {
        let mut w = Win32::new();
        let app = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        for (index, unit) in "C:\\game.exe"
            .encode_utf16()
            .chain(std::iter::once(0))
            .enumerate()
        {
            w.memory.write_u16(app + index as u64 * 2, unit).unwrap();
        }
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "CreateProcessAsUserW",
                &[1, app, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ),
            Some(1)
        );
        assert_eq!(w.children.len(), 1);
    }

    #[test]
    fn winsock_extended_surface() {
        let mut w = Win32::new();
        // WSASocketW (AF_INET=2, SOCK_DGRAM=2, IPPROTO_UDP=17).
        let sock = w
            .dispatch("ws2_32.dll", "WSASocketW", &[2, 2, 17, 0, 0, 0])
            .unwrap();
        assert_ne!(sock, 0);
        let protocol_info = w
            .memory
            .allocate(WSA_PROTOCOL_INFO_W_SIZE as u64, Protect::ReadWrite)
            .unwrap();
        assert_eq!(
            w.dispatch(
                "ws2_32.dll",
                "WSADuplicateSocketW",
                &[sock, u64::from(w.process_id), protocol_info],
            ),
            Some(0)
        );
        assert_eq!(
            w.memory
                .read_u32(protocol_info + WSA_PROTOCOL_INFO_SERVICE_FLAGS4_OFFSET as u64)
                .unwrap(),
            WSA_DUPLICATE_SOCKET_MAGIC
        );
        assert_eq!(
            w.dispatch(
                "ws2_32.dll",
                "WSASocketW",
                &[
                    u64::from(u32::MAX),
                    u64::from(u32::MAX),
                    u64::from(u32::MAX),
                    protocol_info,
                    0,
                    0,
                ],
            ),
            Some(sock)
        );
        assert_eq!(
            w.dispatch(
                "ws2_32.dll",
                "WSADuplicateSocketW",
                &[sock, u64::from(w.process_id), 0],
            ),
            Some(u64::MAX)
        );
        assert_eq!(w.last_error, crate::net::WSAEFAULT as u32);
        // inet_ntop / inet_pton roundtrip.
        let ip_bytes = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(ip_bytes, &[127, 0, 0, 1]).unwrap();
        let text = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("ws2_32.dll", "inet_ntop", &[2, ip_bytes, text, 64]),
            Some(text)
        );
        let mut got = [0u8; 8];
        w.memory.read(text, &mut got).unwrap();
        assert_eq!(&got[..7], b"127.0.0");
        let back = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("ws2_32.dll", "inet_pton", &[2, text, back]),
            Some(1)
        );
        let mut back_bytes = [0u8; 4];
        w.memory.read(back, &mut back_bytes).unwrap();
        assert_eq!(back_bytes, [127, 0, 0, 1]);
        // WSAStringToAddressW -> WSAAddressToStringW roundtrip.
        let url = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        for (i, unit) in "127.0.0.1:8080"
            .encode_utf16()
            .chain(std::iter::once(0))
            .enumerate()
        {
            w.memory.write_u16(url + i as u64 * 2, unit).unwrap();
        }
        let sa = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        let salen = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(salen, 16).unwrap();
        assert_eq!(
            w.dispatch(
                "ws2_32.dll",
                "WSAStringToAddressW",
                &[url, 0, 0, sa, salen]
            ),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(salen).unwrap(), 16);
        assert_eq!(w.memory.read_u16(sa).unwrap(), 2);
        assert_eq!(w.memory.read_u16(sa + 2).unwrap(), 8080u16.swap_bytes());
        let out = w.memory.allocate(128, Protect::ReadWrite).unwrap();
        let outlen = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(outlen, 128).unwrap();
        assert_eq!(
            w.dispatch(
                "ws2_32.dll",
                "WSAAddressToStringW",
                &[sa, 16, 0, out, outlen]
            ),
            Some(0)
        );
        let mut units = Vec::new();
        for i in 0..32u64 {
            let unit = w.memory.read_u16(out + i * 2).unwrap();
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        assert_eq!(String::from_utf16_lossy(&units), "127.0.0.1:8080");
        // EnumProtocols reports zero entries.
        let count = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("ws2_32.dll", "WSAEnumProtocolsW", &[0, 0, count]),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(count).unwrap(), 0);
        // WSAGetOverlappedResult reads back a completed overlapped block.
        let ov = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        let (status_at, bytes_at) = if w.arch() == GuestArch::X64 {
            (0u64, 8u64)
        } else {
            (0u64, 4u64)
        };
        if w.arch() == GuestArch::X64 {
            w.memory.write_u64(ov + status_at, 0).unwrap();
            w.memory.write_u64(ov + bytes_at, 42).unwrap();
        } else {
            w.memory.write_u32(ov + status_at, 0).unwrap();
            w.memory.write_u32(ov + bytes_at, 42).unwrap();
        }
        let bytes = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let flags = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "ws2_32.dll",
                "WSAGetOverlappedResult",
                &[sock, ov, bytes, 0, flags]
            ),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(bytes).unwrap(), 42);
        assert_eq!(
            w.dispatch("ws2_32.dll", "WSASendDisconnect", &[sock, 0]),
            Some(0)
        );
        assert_eq!(
            w.dispatch("ws2_32.dll", "WSACancelAsyncRequest", &[1]),
            Some(0)
        );
        assert_eq!(
            w.dispatch("ws2_32.dll", "WSAHtonl", &[0x1234_5678]),
            Some(0x7856_3412)
        );
    }

    #[test]
    fn registry_legacy_apis_save_load_and_threads() {
        let mut w = Win32::new();
        // RegSaveKeyA/RegLoadKeyA go through the sandbox file manager:
        // give this instance a writable host root.
        let host_root = std::env::temp_dir()
            .join(format!("nexarch-regtest-{}", std::process::id()));
        std::fs::create_dir_all(&host_root).unwrap();
        w.set_sandbox_policy(SandboxPolicy::with_root("C:\\", &host_root));
        let hklm = 0x8000_0002u64; // HKEY_LOCAL_MACHINE
        let hkcu = 0x8000_0001u64; // HKEY_CURRENT_USER
        let subkey = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        w.memory.write(subkey, b"Software\\NexTest\0").unwrap();
        let out_key = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("advapi32.dll", "RegCreateKeyA", &[hklm, subkey, out_key]),
            Some(0)
        );
        let hkey = w.memory.read_u64(out_key).unwrap();
        assert_ne!(hkey, 0);
        let val_name = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(val_name, b"Answer\0").unwrap();
        let val_data = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u32(val_data, 42).unwrap();
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "RegSetValueExA",
                &[hkey, val_name, 0, 4, val_data, 4]
            ),
            Some(0)
        );
        // Legacy RegQueryValueA (non-Ex layout is identical).
        let type_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let data_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let size_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u32(size_out, 4).unwrap();
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "RegQueryValueA",
                &[hkey, val_name, 0, type_out, data_out, size_out]
            ),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(type_out).unwrap(), 4);
        assert_eq!(w.memory.read_u32(data_out).unwrap(), 42);
        // RegFlushKey validates the handle.
        assert_eq!(w.dispatch("advapi32.dll", "RegFlushKey", &[hkey]), Some(0));
        assert_eq!(
            w.dispatch("advapi32.dll", "RegFlushKey", &[0xdead]),
            Some(6) // ERROR_INVALID_HANDLE
        );
        // RegQueryInfoKeyA counts after adding one subkey.
        let child = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(child, b"Child\0").unwrap();
        let child_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("advapi32.dll", "RegCreateKeyA", &[hkey, child, child_out]),
            Some(0)
        );
        let n_sub = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let n_val = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "RegQueryInfoKeyA",
                &[hkey, 0, 0, 0, n_sub, 0, 0, n_val, 0, 0, 0]
            ),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(n_sub).unwrap(), 1);
        assert_eq!(w.memory.read_u32(n_val).unwrap(), 1);
        // RegSaveKeyA / RegLoadKeyA roundtrip under HKCU\Saved.
        let file = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        w.memory.write(file, b"saved_hive.dat\0").unwrap();
        assert_eq!(
            w.dispatch("advapi32.dll", "RegSaveKeyA", &[hkey, file, 0]),
            Some(0)
        );
        let saved = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        w.memory.write(saved, b"Saved\0").unwrap();
        assert_eq!(
            w.dispatch("advapi32.dll", "RegLoadKeyA", &[hkcu, saved, file]),
            Some(0)
        );
        let saved_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "RegOpenKeyExA",
                &[hkcu, saved, 0, 0x20019, saved_out]
            ),
            Some(0)
        );
        let saved_key = w.memory.read_u64(saved_out).unwrap();
        w.memory.write_u32(size_out, 4).unwrap();
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "RegQueryValueA",
                &[saved_key, val_name, 0, type_out, data_out, size_out]
            ),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(data_out).unwrap(), 42);
        // GetUserNameA writes the sandbox account name.
        let buf = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        let count = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u32(count, 64).unwrap();
        assert_eq!(
            w.dispatch("advapi32.dll", "GetUserNameA", &[buf, count]),
            Some(1)
        );
        assert_eq!(w.memory.read_u32(count).unwrap(), 5);
        // _beginthreadex delegates to the CreateThread spawn path.
        let tid_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let handle = w
            .dispatch(
                "api-ms-win-crt-runtime-l1-1-0.dll",
                "_beginthreadex",
                &[0, 0, 0x1234, 0, 0, tid_out],
            )
            .unwrap();
        assert_ne!(handle, 0);
        assert_ne!(w.memory.read_u64(tid_out).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[test]
    fn last_error_and_virtual_memory() {
        let mut w = Win32::new();
        assert_eq!(w.call(ApiFn::SetLastError, &[87]), 0);
        assert_eq!(w.call(ApiFn::GetLastError, &[]), 87);
        let base = w.call(
            ApiFn::VirtualAlloc,
            &[
                0,
                0x2000,
                (MEM_COMMIT | MEM_RESERVE) as u64,
                PAGE_READWRITE as u64,
            ],
        );
        // Earlier subsystems (native modules, vtables) may already have
        // reserved guest memory, so only check the base region contract.
        assert!(base >= WindowsMemory::DEFAULT_BASE);
        assert_eq!(base % 0x1000, 0);
        assert!(w.memory.is_committed(base));
        w.call(ApiFn::SetLastError, &[0]);
        let old_ptr = base + 0x1000;
        assert_eq!(
            w.call(
                ApiFn::VirtualProtect,
                &[base, 0x1000, PAGE_READONLY as u64, old_ptr]
            ),
            1
        );
        assert_eq!(w.memory.read_u32(old_ptr).unwrap(), PAGE_READWRITE);
        assert_eq!(
            w.call(ApiFn::VirtualFree, &[base, 0, MEM_RELEASE as u64]),
            1
        );
        assert!(w.memory.query(base).is_none());
        assert_eq!(
            w.call(ApiFn::VirtualFree, &[base, 0, MEM_RELEASE as u64]),
            0
        );
    }

    #[test]
    fn heap_apis_use_guest_memory() {
        let mut w = Win32::new();
        let info = w.heap.info(w.heap.default_handle()).unwrap();
        let ptr = w.call(ApiFn::HeapAlloc, &[w.heap.default_handle(), 0, 16]);
        assert!(ptr >= info.base);
        w.memory.write_u32(ptr, 0x1234).unwrap();
        assert_eq!(w.memory.read_u32(ptr).unwrap(), 0x1234);
        assert_eq!(
            w.call(ApiFn::HeapSize, &[w.heap.default_handle(), 0, ptr]),
            16
        );
        let resized = w.call(ApiFn::HeapReAlloc, &[w.heap.default_handle(), 0, ptr, 64]);
        assert_eq!(w.memory.read_u32(resized).unwrap(), 0x1234);
        assert_eq!(
            w.call(ApiFn::HeapFree, &[w.heap.default_handle(), 0, resized]),
            1
        );
        assert_eq!(
            w.call(ApiFn::HeapFree, &[w.heap.default_handle(), 0, resized]),
            0
        );
        let other = w.call(ApiFn::HeapCreate, &[0, 0x1000, 0x8000]);
        assert_ne!(other, 0);
        assert!(w.memory.is_committed(w.heap.info(other).unwrap().base));
        assert_eq!(w.call(ApiFn::HeapDestroy, &[other]), 1);
    }

    #[test]
    fn crt_shim_iob_and_heap_string_surface() {
        let mut w = Win32::new();
        let stdout = w
            .dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "__acrt_iob_func", &[1])
            .unwrap();
        assert_eq!(stdout, w.crt_scratch + 0x100);
        let file_at = stdout + if w.arch == GuestArch::X64 { 28 } else { 16 };
        assert_eq!(w.memory.read_u32(file_at).unwrap(), 1);
        let ptr = w
            .dispatch("api-ms-win-crt-heap-l1-1-0.dll", "malloc", &[16])
            .unwrap();
        assert_ne!(ptr, 0);
        w.memory.write(ptr, b"hello\0").unwrap();
        let copied = w
            .dispatch("api-ms-win-crt-string-l1-1-0.dll", "strlen", &[ptr])
            .unwrap();
        assert_eq!(copied, 5);
    }

    #[test]
    fn crt_data_symbols_resolve_to_guest_storage() {
        let mut w = Win32::new();
        let iob = w.data_symbol_address("msvcrt.dll", "_iob").unwrap();
        assert_ne!(iob, 0);
        let (stride, file_off) = if w.arch == GuestArch::X64 {
            (0x30u64, 28u64)
        } else {
            (0x20, 16)
        };
        assert_eq!(
            w.memory.read_u32(iob + stride + file_off).unwrap(),
            1,
            "stdout descriptor"
        );
        assert_eq!(
            w.memory.read_u32(iob + 2 * stride + file_off).unwrap(),
            2,
            "stderr descriptor"
        );
        assert_eq!(
            w.data_symbol_address("msvcrt.dll", "__argv"),
            Some(w.crt_scratch + 0x308)
        );
        assert_eq!(
            w.data_symbol_address("msvcrt.dll", "_acmdln"),
            Some(w.crt_scratch + 0x320)
        );
        // UCRT spells the time zone globals as accessor functions.
        assert!(
            w.data_symbol_address("api-ms-win-crt-time-l1-1-0.dll", "__daylight")
                .is_none()
        );
        // __sys_errlist/__sys_nerr data objects.
        let errlist = w.data_symbol_address("msvcrt.dll", "__sys_errlist").unwrap();
        let errcount = w.data_symbol_address("msvcrt.dll", "__sys_nerr").unwrap();
        assert_ne!(errlist, 0);
        assert_ne!(errcount, 0);
        assert_eq!(w.memory.read_u32(errcount).unwrap(), 156);
        let ptr_size = if w.arch == GuestArch::X64 { 8 } else { 4 };
        let read_ptr = |w: &Win32, at: u64| {
            if ptr_size == 8 {
                w.memory.read_u64(at).unwrap()
            } else {
                u64::from(w.memory.read_u32(at).unwrap())
            }
        };
        let first = read_ptr(&w, errlist);
        let mut bytes = [0u8; 9];
        w.memory.read(first, &mut bytes).unwrap();
        assert_eq!(&bytes, b"No error\0");
        let enoent = read_ptr(&w, errlist + 2 * ptr_size);
        let mut text = vec![0u8; 32];
        w.memory.read(enoent, &mut text).unwrap();
        assert!(text.starts_with(b"No such file or directory\0"));
        assert!(w.data_symbol_address("kernel32.dll", "_iob").is_none());
    }

    #[test]
    fn crt_realloc_preserves_guest_contents_on_move() {
        // `HeapManager::realloc` copies only its host shadow; the CRT
        // wrapper must copy guest bytes too, or a moved block (e.g. a
        // `PyList` item array grown by `PyList_Append`) loses its
        // existing items. Use a block larger than the old 16 KiB
        // `HeapReAlloc` copy cap to lock in full-width preservation.
        let mut w = Win32::new();
        let ptr = w
            .dispatch("api-ms-win-crt-heap-l1-1-0.dll", "malloc", &[20_000])
            .unwrap();
        assert_ne!(ptr, 0);
        let pattern: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        w.memory.write(ptr, &pattern).unwrap();
        let grown = w
            .dispatch("api-ms-win-crt-heap-l1-1-0.dll", "realloc", &[ptr, 40_000])
            .unwrap();
        assert_ne!(grown, 0);
        assert_ne!(grown, ptr);
        let mut back = vec![0u8; 20_000];
        w.memory.read(grown, &mut back).unwrap();
        assert_eq!(back, pattern);
        // Shrinking in place keeps the address and the prefix bytes.
        let shrunk = w
            .dispatch("api-ms-win-crt-heap-l1-1-0.dll", "realloc", &[grown, 32])
            .unwrap();
        assert_eq!(shrunk, grown);
        assert_eq!(w.memory.read_u8(shrunk).unwrap(), pattern[0]);
    }

    #[test]
    fn critical_section_and_srw_exports() {
        let mut w = Win32::new();
        let cs = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        w.call(ApiFn::InitializeCriticalSection, &[cs]);
        // x64 model layout: RecursionCount at +12.
        assert_eq!(w.memory.read_u32(cs + 12).unwrap(), 0);
        assert_eq!(w.call(ApiFn::TryEnterCriticalSection, &[cs]), 1);
        assert_eq!(w.memory.read_u32(cs + 12).unwrap(), 1);
        // Recursive acquisition.
        assert_eq!(w.call(ApiFn::TryEnterCriticalSection, &[cs]), 1);
        assert_eq!(w.memory.read_u32(cs + 12).unwrap(), 2);
        w.call(ApiFn::LeaveCriticalSection, &[cs]);
        assert_eq!(w.memory.read_u32(cs + 12).unwrap(), 1);
        w.call(ApiFn::LeaveCriticalSection, &[cs]);
        assert_eq!(w.memory.read_u32(cs + 12).unwrap(), 0);
        w.call(ApiFn::DeleteCriticalSection, &[cs]);

        // SRWLOCK model: bit 0 exclusive, bits 1.. shared holders.
        let srw = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(srw, 0xdead_beef).unwrap();
        w.call(ApiFn::InitializeSRWLock, &[srw]);
        assert_eq!(w.memory.read_u64(srw).unwrap(), 0, "init resets the lock");
        w.call(ApiFn::AcquireSRWLockExclusive, &[srw]);
        assert_eq!(w.memory.read_u64(srw).unwrap(), 1);
        w.call(ApiFn::ReleaseSRWLockExclusive, &[srw]);
        assert_eq!(w.memory.read_u64(srw).unwrap(), 0);
        w.call(ApiFn::AcquireSRWLockShared, &[srw]);
        w.call(ApiFn::AcquireSRWLockShared, &[srw]);
        assert_eq!(w.memory.read_u64(srw).unwrap(), 4);
        w.call(ApiFn::ReleaseSRWLockShared, &[srw]);
        assert_eq!(w.memory.read_u64(srw).unwrap(), 2);
        w.call(ApiFn::ReleaseSRWLockShared, &[srw]);
        assert_eq!(w.memory.read_u64(srw).unwrap(), 0);

        // EncodePointer/DecodePointer round-trip.
        let encoded = w.call(ApiFn::EncodePointer, &[0x1234_5678]);
        assert_ne!(encoded, 0x1234_5678);
        assert_eq!(w.call(ApiFn::DecodePointer, &[encoded]), 0x1234_5678);
        // Condition variable storage and wake generation.
        let cv = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.call(ApiFn::InitializeConditionVariable, &[cv]);
        assert_eq!(w.memory.read_u64(cv).unwrap(), 0);
        w.call(ApiFn::WakeConditionVariable, &[cv]);
        assert_eq!(w.memory.read_u64(cv).unwrap(), 1);
        // Sleep releases and reacquires the CS, reporting success.
        w.call(ApiFn::InitializeCriticalSection, &[cs]);
        assert_eq!(w.call(ApiFn::SleepConditionVariableCs, &[cv, cs, 0]), 1);
        assert_eq!(w.memory.read_u32(cs + 12).unwrap(), 1);
    }

    #[test]
    fn winsock_startup_byte_order_and_fd_set() {
        let mut w = Win32::new();
        let data = w.memory.allocate(0x200, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::WsaStartup, &[0x0202, data]), 0);
        assert_eq!(w.memory.read_u16(data).unwrap(), 0x0202);
        assert_eq!(w.memory.read_u16(data + 2).unwrap(), 0x0202);
        assert_eq!(w.call(ApiFn::Htons, &[0x1234]), 0x3412);
        assert_eq!(w.call(ApiFn::Htonl, &[0x1234_5678]), 0x7856_3412);
        assert_eq!(w.call(ApiFn::Ntohs, &[0x3412]), 0x1234);
        assert_eq!(w.call(ApiFn::Ntohl, &[0x7856_3412]), 0x1234_5678);
        assert_eq!(w.call(ApiFn::WsaSetLastError, &[10060]), 0);
        assert_eq!(w.call(ApiFn::WsaGetLastError, &[]), 10060);
        // x64 fd_set: u32 count at 0, 8-byte SOCKET entries at 8.
        let set = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        w.memory.write_u32(set, 2).unwrap();
        w.memory.write_u64(set + 8, 0x1234).unwrap();
        w.memory.write_u64(set + 16, 0x5678).unwrap();
        assert_eq!(w.call(ApiFn::WsaFdIsSet, &[0x5678, set]), 1);
        assert_eq!(w.call(ApiFn::WsaFdIsSet, &[0x9999, set]), 0);
        // Socket lifecycle and select.
        let sock = w.call(ApiFn::Socket, &[2, 1, 0]); // AF_INET, SOCK_STREAM
        assert_ne!(sock, u64::MAX);
        assert_eq!(
            w.call(ApiFn::Socket, &[99, 1, 0]),
            u64::MAX,
            "unsupported family"
        );
        let event = w.call(ApiFn::WsaCreateEvent, &[]);
        assert_ne!(event, 0);
        assert_eq!(w.call(ApiFn::WsaEventSelect, &[sock, event, 1]), 0);
        let read_set = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        w.memory.write_u32(read_set, 1).unwrap();
        assert_eq!(
            w.call(ApiFn::Select, &[1, read_set, 0, 0, 0]),
            0,
            "no socket is ready"
        );
        assert_eq!(w.memory.read_u32(read_set).unwrap(), 0);
        // Connected-socket data path: sends are accepted, receives see EOF.
        assert_eq!(w.call(ApiFn::Connect, &[sock, 0, 0]), 0);
        assert_eq!(w.call(ApiFn::Send, &[sock, 0, 16, 0]), 16);
        assert_eq!(w.call(ApiFn::Recv, &[sock, 0, 16, 0]), 0);
        let name = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        let namelen = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::GetSockName, &[sock, name, namelen]), 0);
        assert_eq!(w.memory.read_u16(name).unwrap(), 2); // AF_INET
        assert_eq!(w.memory.read_u32(namelen).unwrap(), 16);
        assert_eq!(w.call(ApiFn::Accept, &[sock, 0, 0]), u64::MAX);
        // getaddrinfo("localhost", "1234") yields one AF_INET entry.
        let host = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write(host, b"localhost\0").unwrap();
        let svc = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write(svc, b"1234\0").unwrap();
        let res = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::GetAddrInfo, &[host, svc, 0, res]), 0);
        let info = w.memory.read_u64(res).unwrap();
        assert_ne!(info, 0);
        assert_eq!(w.memory.read_u32(info + 4).unwrap(), 2); // AF_INET
        let addr = w.memory.read_u64(info + 32).unwrap();
        assert_eq!(w.memory.read_u16(addr).unwrap(), 2);
        assert_eq!(w.memory.read_u16(addr + 2).unwrap(), 1234u16.to_be());
        assert_eq!(w.memory.read_u8(addr + 4).unwrap(), 127);
        assert_eq!(w.call(ApiFn::FreeAddrInfo, &[info]), 0);
        // Unknown host: EAI_NONAME.
        w.memory.write(host, b"no.such.host.invalid\0").unwrap();
        assert_eq!(w.call(ApiFn::GetAddrInfo, &[host, 0, 0, res]), 11001);
        assert_eq!(w.call(ApiFn::CloseSocket, &[sock]), 0);
        assert_eq!(w.call(ApiFn::CloseSocket, &[sock]), u64::MAX);
        assert_eq!(w.call(ApiFn::WsaCloseEvent, &[event]), 1);

        // Loopback: a listener accepts a client and data flows between them.
        let listener = w.call(ApiFn::Socket, &[2, 1, 0]);
        let addr = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write_u16(addr, 2).unwrap(); // AF_INET
        w.memory.write_u16(addr + 2, 4321u16.to_be()).unwrap();
        w.memory.write_u32(addr + 4, 0x0100_007f).unwrap(); // 127.0.0.1 LE
        assert_eq!(w.call(ApiFn::Bind, &[listener, addr, 16]), 0);
        assert_eq!(w.call(ApiFn::Listen, &[listener, 1]), 0);
        let client = w.call(ApiFn::Socket, &[2, 1, 0]);
        assert_eq!(w.call(ApiFn::Connect, &[client, addr, 16]), 0);
        let peer_addr = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let peer_len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(peer_len, 16).unwrap();
        let server = w.call(ApiFn::Accept, &[listener, peer_addr, peer_len]);
        assert_ne!(server, u64::MAX);
        let payload = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(payload, b"hello").unwrap();
        assert_eq!(w.call(ApiFn::Send, &[client, payload, 5, 0]), 5);
        let received = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::Recv, &[server, received, 5, 0]), 5);
        let mut back = [0u8; 5];
        w.memory.read(received, &mut back).unwrap();
        assert_eq!(&back, b"hello");

        // UDP: a datagram sent to a bound socket is delivered there.
        let udp_server = w.call(ApiFn::Socket, &[2, 2, 0]);
        let udp_addr = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write_u16(udp_addr, 2).unwrap();
        w.memory.write_u16(udp_addr + 2, 5353u16.to_be()).unwrap();
        w.memory.write_u32(udp_addr + 4, 0x0100_007f).unwrap();
        assert_eq!(w.call(ApiFn::Bind, &[udp_server, udp_addr, 16]), 0);
        let udp_client = w.call(ApiFn::Socket, &[2, 2, 0]);
        let packet = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(packet, b"ping").unwrap();
        assert_eq!(
            w.call(ApiFn::SendTo, &[udp_client, packet, 4, 0, udp_addr, 16]),
            4
        );
        let datagram = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let from = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let from_len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(from_len, 16).unwrap();
        assert_eq!(
            w.call(ApiFn::RecvFrom, &[udp_server, datagram, 4, 0, from, from_len]),
            4
        );
        let mut got = [0u8; 4];
        w.memory.read(datagram, &mut got).unwrap();
        assert_eq!(&got, b"ping");
    }

    #[test]
    fn winsock_host_backed_tcp_round_trip() {
        let mut w = Win32::new();
        let listener = w.call(ApiFn::Socket, &[2, 1, 0]);
        let addr = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        w.memory.write_u16(addr, 2).unwrap();
        w.memory.write_u16(addr + 2, 0).unwrap(); // ephemeral port
        w.memory.write_u32(addr + 4, 0x0100_007f).unwrap();
        assert_eq!(w.call(ApiFn::Bind, &[listener, addr, 16]), 0);
        assert_eq!(w.call(ApiFn::Listen, &[listener, 4]), 0);
        // The host listener picked a real ephemeral port.
        let name = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        let namelen = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(namelen, 16).unwrap();
        assert_eq!(w.call(ApiFn::GetSockName, &[listener, name, namelen]), 0);
        assert_eq!(w.memory.read_u16(name).unwrap(), 2);
        let port = u16::from_be(w.memory.read_u16(name + 2).unwrap());
        assert_ne!(port, 0, "host listener has an ephemeral port");
        let client = w.call(ApiFn::Socket, &[2, 1, 0]);
        assert_eq!(w.call(ApiFn::Connect, &[client, name, 16]), 0);
        // select reports the listener readable and accept returns the server.
        let read_set = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        w.memory.write_u32(read_set, 1).unwrap();
        w.memory.write_u64(read_set + 8, listener).unwrap();
        assert_eq!(w.call(ApiFn::Select, &[1, read_set, 0, 0, 0]), 1);
        assert_eq!(w.memory.read_u32(read_set).unwrap(), 1);
        let peer = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        let peer_len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(peer_len, 16).unwrap();
        let server = w.call(ApiFn::Accept, &[listener, peer, peer_len]);
        assert_ne!(server, u64::MAX);
        assert_eq!(w.memory.read_u16(peer).unwrap(), 2);
        assert_eq!(w.memory.read_u32(peer_len).unwrap(), 16);
        // client -> server and server -> client over the real socket pair.
        let payload = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let received = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(payload, b"hello").unwrap();
        assert_eq!(w.call(ApiFn::Send, &[client, payload, 5, 0]), 5);
        assert_eq!(w.call(ApiFn::Recv, &[server, received, 5, 0]), 5);
        let mut back = [0u8; 5];
        w.memory.read(received, &mut back).unwrap();
        assert_eq!(&back, b"hello");
        w.memory.write(payload, b"world").unwrap();
        assert_eq!(w.call(ApiFn::Send, &[server, payload, 5, 0]), 5);
        assert_eq!(w.call(ApiFn::Recv, &[client, received, 5, 0]), 5);
        w.memory.read(received, &mut back).unwrap();
        assert_eq!(&back, b"world");
        // WSAIoctl FIONREAD reports the queued bytes without consuming them.
        w.memory.write(payload, b"abc").unwrap();
        assert_eq!(w.call(ApiFn::Send, &[server, payload, 3, 0]), 3);
        let in_buffer = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(in_buffer, 1).unwrap();
        let out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let returned = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call(
                ApiFn::WsaIoctl,
                &[client, u64::from(0x4004_667Fu32), 0, 0, out, 4, returned, 0, 0]
            ),
            0
        );
        assert_eq!(w.memory.read_u32(out).unwrap(), 3);
        assert_eq!(w.call(ApiFn::Recv, &[client, received, 3, 0]), 3);
        // Non-blocking recv with no data reports WSAEWOULDBLOCK.
        assert_eq!(w.call(ApiFn::Recv, &[client, received, 5, 0]), u64::MAX);
        assert_eq!(w.call(ApiFn::WsaGetLastError, &[]), 10035);
        // FIONBIO is accepted (host socket stays non-blocking).
        assert_eq!(
            w.call(
                ApiFn::WsaIoctl,
                &[client, u64::from(0x8004_667Eu32), in_buffer, 4, 0, 0, returned, 0, 0]
            ),
            0
        );
        // Non-blocking accept on an idle listener reports WSAEWOULDBLOCK.
        assert_eq!(w.call(ApiFn::Accept, &[listener, 0, 0]), u64::MAX);
        assert_eq!(w.call(ApiFn::WsaGetLastError, &[]), 10035);
        assert_eq!(w.call(ApiFn::CloseSocket, &[client]), 0);
        assert_eq!(w.call(ApiFn::CloseSocket, &[server]), 0);
        assert_eq!(w.call(ApiFn::CloseSocket, &[listener]), 0);
    }

    #[test]
    fn winsock_host_backed_udp_datagram() {
        let mut w = Win32::new();
        let server = w.call(ApiFn::Socket, &[2, 2, 0]);
        let addr = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        w.memory.write_u16(addr, 2).unwrap();
        w.memory.write_u16(addr + 2, 0).unwrap();
        w.memory.write_u32(addr + 4, 0x0100_007f).unwrap();
        assert_eq!(w.call(ApiFn::Bind, &[server, addr, 16]), 0);
        let name = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        let namelen = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(namelen, 16).unwrap();
        assert_eq!(w.call(ApiFn::GetSockName, &[server, name, namelen]), 0);
        let client = w.call(ApiFn::Socket, &[2, 2, 0]);
        let packet = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(packet, b"ping").unwrap();
        assert_eq!(w.call(ApiFn::SendTo, &[client, packet, 4, 0, name, 16]), 4);
        let datagram = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let from = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        let from_len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(from_len, 16).unwrap();
        assert_eq!(
            w.call(ApiFn::RecvFrom, &[server, datagram, 4, 0, from, from_len]),
            4
        );
        let mut got = [0u8; 4];
        w.memory.read(datagram, &mut got).unwrap();
        assert_eq!(&got, b"ping");
        assert_eq!(w.memory.read_u16(from).unwrap(), 2);
        // No pending datagram: WSAEWOULDBLOCK.
        assert_eq!(
            w.call(ApiFn::RecvFrom, &[server, datagram, 4, 0, from, from_len]),
            u64::MAX
        );
        assert_eq!(w.call(ApiFn::WsaGetLastError, &[]), 10035);
        assert_eq!(w.call(ApiFn::CloseSocket, &[client]), 0);
        assert_eq!(w.call(ApiFn::CloseSocket, &[server]), 0);
    }

    #[test]
    fn winsock_event_select_and_wait() {
        let mut w = Win32::new();
        let listener = w.call(ApiFn::Socket, &[2, 1, 0]);
        let addr = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        w.memory.write_u16(addr, 2).unwrap();
        w.memory.write_u16(addr + 2, 0).unwrap();
        w.memory.write_u32(addr + 4, 0x0100_007f).unwrap();
        assert_eq!(w.call(ApiFn::Bind, &[listener, addr, 16]), 0);
        assert_eq!(w.call(ApiFn::Listen, &[listener, 4]), 0);
        let name = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        let namelen = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(namelen, 16).unwrap();
        assert_eq!(w.call(ApiFn::GetSockName, &[listener, name, namelen]), 0);
        let event = w.call(ApiFn::WsaCreateEvent, &[]);
        assert_ne!(event, 0);
        assert_eq!(w.call(ApiFn::WsaEventSelect, &[listener, event, 8]), 0); // FD_ACCEPT
        let events = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(events, event).unwrap();
        // Nothing pending yet.
        assert_eq!(
            w.call(ApiFn::WsaWaitForMultipleEvents, &[1, events, 0, 0, 0]),
            258
        );
        let client = w.call(ApiFn::Socket, &[2, 1, 0]);
        assert_eq!(w.call(ApiFn::Connect, &[client, name, 16]), 0);
        assert_eq!(
            w.call(ApiFn::WsaWaitForMultipleEvents, &[1, events, 0, 0, 0]),
            0
        );
        let network = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call(ApiFn::WsaEnumNetworkEvents, &[listener, event, network]),
            0
        );
        assert_ne!(
            w.memory.read_u32(network).unwrap() & 8,
            0,
            "FD_ACCEPT reported"
        );
        let server = w.call(ApiFn::Accept, &[listener, 0, 0]);
        assert_ne!(server, u64::MAX);
        // Enumerating again after accept clears the stale signaled event.
        assert_eq!(
            w.call(ApiFn::WsaEnumNetworkEvents, &[listener, event, network]),
            0
        );
        assert_eq!(w.memory.read_u32(network).unwrap(), 0);
        assert_eq!(
            w.call(ApiFn::WsaWaitForMultipleEvents, &[1, events, 0, 0, 0]),
            258,
            "no connection pending after accept"
        );
        // FD_READ on the accepted socket.
        let event2 = w.call(ApiFn::WsaCreateEvent, &[]);
        assert_eq!(w.call(ApiFn::WsaEventSelect, &[server, event2, 1]), 0);
        let events2 = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(events2, event2).unwrap();
        let payload = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(payload, b"hi").unwrap();
        assert_eq!(w.call(ApiFn::Send, &[client, payload, 2, 0]), 2);
        assert_eq!(
            w.call(ApiFn::WsaWaitForMultipleEvents, &[1, events2, 0, 0, 0]),
            0
        );
        assert_eq!(
            w.call(ApiFn::WsaEnumNetworkEvents, &[server, event2, network]),
            0
        );
        assert_ne!(
            w.memory.read_u32(network).unwrap() & 1,
            0,
            "FD_READ reported"
        );
        assert_eq!(w.call(ApiFn::WsaCloseEvent, &[event]), 1);
        assert_eq!(w.call(ApiFn::WsaCloseEvent, &[event2]), 1);
    }

    #[test]
    fn winsock_name_helpers() {
        let mut w = Win32::new();
        // gethostname
        let name = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::GetHostName, &[name, 64]), 0);
        assert_ne!(w.memory.read_u8(name).unwrap(), 0);
        // inet_addr / inet_ntoa
        let text = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        w.memory.write(text, b"127.0.0.1\0").unwrap();
        assert_eq!(w.call(ApiFn::InetAddr, &[text]), u64::from(0x0100_007fu32));
        w.memory.write(text, b"not.an.address\0").unwrap();
        assert_eq!(w.call(ApiFn::InetAddr, &[text]), u64::from(u32::MAX));
        let dotted = w.call(ApiFn::InetNtoa, &[0x0100_007f]);
        assert_ne!(dotted, 0);
        let mut buf = [0u8; 16];
        w.memory.read(dotted, &mut buf).unwrap();
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        assert_eq!(&buf[..end], b"127.0.0.1");
        // gethostbyname("localhost") -> hostent with one 127.0.0.1 address.
        w.memory.write(text, b"localhost\0").unwrap();
        let hostent = w.call(ApiFn::GetHostByName, &[text]);
        assert_ne!(hostent, 0);
        assert_eq!(w.memory.read_u16(hostent + 16).unwrap(), 2); // h_addrtype
        assert_eq!(w.memory.read_u16(hostent + 18).unwrap(), 4); // h_length
        let list = w.memory.read_u64(hostent + 24).unwrap();
        let first = w.memory.read_u64(list).unwrap();
        assert_eq!(w.memory.read_u32(first).unwrap(), 0x0100_007f);
        // A numeric literal resolves without the host resolver.
        w.memory.write(text, b"10.1.2.3\0").unwrap();
        let hostent = w.call(ApiFn::GetHostByName, &[text]);
        assert_ne!(hostent, 0);
        let list = w.memory.read_u64(hostent + 24).unwrap();
        let first = w.memory.read_u64(list).unwrap();
        assert_eq!(w.memory.read_u32(first).unwrap(), 0x0302_010a);
        // getnameinfo
        let sa = w.memory.allocate(0x1c, Protect::ReadWrite).unwrap();
        w.memory.write_u16(sa, 2).unwrap();
        w.memory.write_u16(sa + 2, 80u16.to_be()).unwrap();
        w.memory.write_u32(sa + 4, 0x0100_007f).unwrap();
        let node = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        let service = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call(ApiFn::GetNameInfo, &[sa, 16, node, 64, service, 32, 0]),
            0
        );
        let mut nb = [0u8; 64];
        w.memory.read(node, &mut nb).unwrap();
        let end = nb.iter().position(|b| *b == 0).unwrap_or(nb.len());
        assert_eq!(&nb[..end], b"localhost");
        let mut sb = [0u8; 32];
        w.memory.read(service, &mut sb).unwrap();
        let end = sb.iter().position(|b| *b == 0).unwrap_or(sb.len());
        assert_eq!(&sb[..end], b"http");
    }

    #[test]
    fn winsock_service_and_protocol_lookups() {
        let mut w = Win32::new();
        let text = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        // getservbyname("http", NULL): port 80 in network order, proto tcp.
        w.memory.write(text, b"http\0").unwrap();
        let servent = w.call(ApiFn::GetServByName, &[text, 0]);
        assert_ne!(servent, 0);
        assert_eq!(w.memory.read_u16(servent + 16).unwrap(), 80u16.to_be());
        let proto_ptr = w.memory.read_u64(servent + 24).unwrap();
        let mut buf = [0u8; 4];
        w.memory.read(proto_ptr, &mut buf).unwrap();
        assert_eq!(&buf, b"tcp\0");
        // Unknown service fails with WSANO_DATA.
        w.memory.write(text, b"no-such-service\0").unwrap();
        assert_eq!(w.call(ApiFn::GetServByName, &[text, 0]), 0);
        assert_eq!(w.last_error, 11004);
        // getservbyport takes the port in network byte order.
        let servent = w.call(ApiFn::GetServByPort, &[u64::from(443u16.to_be()), 0]);
        assert_ne!(servent, 0);
        assert_eq!(w.memory.read_u16(servent + 16).unwrap(), 443u16.to_be());
        // getprotobyname("udp") -> protoent number 17.
        w.memory.write(text, b"udp\0").unwrap();
        let protoent = w.call(ApiFn::GetProtoByName, &[text]);
        assert_ne!(protoent, 0);
        assert_eq!(w.memory.read_u32(protoent + 16).unwrap(), 17);
        w.memory.write(text, b"no-such-protocol\0").unwrap();
        assert_eq!(w.call(ApiFn::GetProtoByName, &[text]), 0);
        assert_eq!(w.last_error, 11004);
    }

    #[test]
    fn winsock_getaddrinfo_services_and_family() {
        let mut w = Win32::new();
        let host = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write(host, b"127.0.0.1\0").unwrap();
        let svc = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write(svc, b"http\0").unwrap();
        let res = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::GetAddrInfo, &[host, svc, 0, res]), 0);
        let info = w.memory.read_u64(res).unwrap();
        assert_eq!(w.memory.read_u32(info + 4).unwrap(), 2);
        assert_eq!(w.memory.read_u32(info + 8).unwrap(), 1); // SOCK_STREAM
        let addr = w.memory.read_u64(info + 32).unwrap();
        assert_eq!(w.memory.read_u16(addr + 2).unwrap(), 80u16.to_be());
        assert_eq!(w.call(ApiFn::FreeAddrInfo, &[info]), 0);
        // Hints with AF_INET6 resolve localhost to ::1.
        w.memory.write(host, b"localhost\0").unwrap();
        let hints = w.memory.allocate(0x30, Protect::ReadWrite).unwrap();
        w.memory.write_u32(hints + 4, 23).unwrap(); // ai_family = AF_INET6
        assert_eq!(w.call(ApiFn::GetAddrInfo, &[host, 0, hints, res]), 0);
        let info = w.memory.read_u64(res).unwrap();
        assert_eq!(w.memory.read_u32(info + 4).unwrap(), 23);
        assert_eq!(w.memory.read_u64(info + 16).unwrap(), 28); // ai_addrlen
        let addr = w.memory.read_u64(info + 32).unwrap();
        assert_eq!(w.memory.read_u16(addr).unwrap(), 23);
        assert_eq!(w.call(ApiFn::FreeAddrInfo, &[info]), 0);
    }

    #[test]
    fn winsock_getaddrinfo_ex_w() {
        let mut w = Win32::new();
        let host = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        for (i, unit) in "localhost"
            .encode_utf16()
            .chain(std::iter::once(0))
            .enumerate()
        {
            w.memory.write_u16(host + i as u64 * 2, unit).unwrap();
        }
        let res = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call(ApiFn::GetAddrInfoExW, &[host, 0, 0, 0, 0, res, 0, 0, 0, 0]),
            0
        );
        let info = w.memory.read_u64(res).unwrap();
        assert_ne!(info, 0);
        assert_eq!(w.memory.read_u32(info + 4).unwrap(), 2);
        assert_eq!(w.call(ApiFn::FreeAddrInfoEx, &[info]), 0);
        // Overlapped requests report ERROR_IO_PENDING.
        let overlapped = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call(
                ApiFn::GetAddrInfoExW,
                &[host, 0, 0, 0, 0, res, 0, overlapped, 0, 0]
            ),
            997
        );
    }

    #[test]
    fn com_basics_guid_bstr_and_variant() {
        let mut w = Win32::new();
        assert_eq!(w.call(ApiFn::CoInitialize, &[0]), 0);
        assert_eq!(w.call(ApiFn::CoUninitialize, &[]), 0);
        let guid = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::CoCreateGuid, &[guid]), 0);
        let text = w.memory.allocate(0x80, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::StringFromGuid2, &[guid, text, 39]), 39);
        assert_eq!(w.memory.read_u16(text).unwrap(), u16::from(b'{'));
        // BSTR round-trip: length prefix, UTF-16 data, trailing NUL.
        let src = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        for (i, unit) in "Hi".encode_utf16().enumerate() {
            w.memory.write_u16(src + i as u64 * 2, unit).unwrap();
        }
        w.memory.write_u16(src + 4, 0).unwrap();
        let bstr = w.call(ApiFn::SysAllocString, &[src]);
        assert_ne!(bstr, 0);
        assert_eq!(w.call(ApiFn::SysStringLen, &[bstr]), 2);
        assert_eq!(w.memory.read_u16(bstr).unwrap(), u16::from(b'H'));
        assert_eq!(w.call(ApiFn::SysFreeString, &[bstr]), 0);
        // Task allocator and VARIANT init.
        let block = w.call(ApiFn::CoTaskMemAlloc, &[32]);
        assert_ne!(block, 0);
        assert_eq!(w.call(ApiFn::CoTaskMemFree, &[block]), 0);
        let variant = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(variant, 3).unwrap();
        assert_eq!(w.call(ApiFn::VariantInit, &[variant]), 0);
        assert_eq!(w.memory.read_u32(variant).unwrap(), 0);
        // IIDFromString parses the canonical braces form.
        let iid_text = w.memory.allocate(0x80, Protect::ReadWrite).unwrap();
        let text = "{12345678-9ABC-DEF0-1122-334455667788}";
        for (i, unit) in text.encode_utf16().chain(std::iter::once(0)).enumerate() {
            w.memory.write_u16(iid_text + i as u64 * 2, unit).unwrap();
        }
        let iid = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::IidFromString, &[iid_text, iid]), 0);
        assert_eq!(w.memory.read_u32(iid).unwrap(), 0x1234_5678);
        assert_eq!(w.memory.read_u16(iid + 4).unwrap(), 0x9abc);
        assert_eq!(w.memory.read_u8(iid + 8).unwrap(), 0x11);
        assert_eq!(w.memory.read_u8(iid + 15).unwrap(), 0x88);
        // An unregistered CLSID reports REGDB_E_CLASSNOTREG.
        let clsid = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write(clsid, &[0xffu8; 16]).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(out, 0xdead).unwrap();
        assert_eq!(
            w.call(ApiFn::CoCreateInstance, &[clsid, 0, 0, 0, out]),
            0x8004_0154
        );
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
    }

    #[test]
    fn ime_composition_round_trip_and_commit() {
        let mut w = Win32::new();
        let hwnd = w
            .user32
            .create_window("Test".to_owned(), String::new(), 100, 100, 0);
        let ctx = w.call(ApiFn::ImmGetContext, &[hwnd]);
        assert_ne!(ctx, 0);
        let source = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u16(source, 0x3042).unwrap();
        assert_eq!(
            w.call(ApiFn::ImmSetCompositionStringW, &[ctx, 0x0008, source, 2, 0, 0]),
            1
        );
        assert_eq!(
            w.call(ApiFn::ImmGetCompositionStringW, &[ctx, 0x0008, 0, 0]),
            2
        );
        let buffer = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call(ApiFn::ImmGetCompositionStringW, &[ctx, 0x0008, buffer, 8]),
            2
        );
        assert_eq!(w.memory.read_u16(buffer).unwrap(), 0x3042);
        // Commit moves composition to result and ends composition.
        assert_eq!(w.call(ApiFn::ImmNotifyIme, &[ctx, 1, 3, 0]), 1);
        assert_eq!(
            w.call(ApiFn::ImmGetCompositionStringW, &[ctx, 0x0008, 0, 0]),
            0
        );
        assert_eq!(
            w.call(ApiFn::ImmGetCompositionStringW, &[ctx, 0x0200, buffer, 8]),
            2
        );
        assert_eq!(w.memory.read_u16(buffer).unwrap(), 0x3042);
        let mut messages = Vec::new();
        while let Some(message) = w.user32.pop_message() {
            if matches!(message.message, 0x010D | 0x010E | 0x010F) {
                messages.push((message.message, message.lparam));
            }
        }
        assert_eq!(
            messages,
            vec![(0x010Du32, 0u64), (0x010F, 0x0008), (0x010F, 0x0200), (0x010E, 0)]
        );
    }

    #[test]
    fn ime_exports_are_inert() {
        let mut w = Win32::new();
        // No window and no focus: there is no IME context to hand out.
        assert_eq!(w.call(ApiFn::ImmGetContext, &[0]), 0);
        let hwnd = w
            .user32
            .create_window("Test".to_owned(), String::new(), 100, 100, 0);
        let ctx = w.call(ApiFn::ImmGetContext, &[hwnd]);
        assert_ne!(ctx, 0);
        // The same window gets the same context handle back.
        assert_eq!(w.call(ApiFn::ImmGetContext, &[hwnd]), ctx);
        assert_eq!(w.call(ApiFn::ImmReleaseContext, &[hwnd, ctx]), 1);
        let conversion = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u32(conversion, 0xffff).unwrap();
        assert_eq!(
            w.call(ApiFn::ImmGetConversionStatus, &[ctx, conversion, 0]),
            1
        );
        assert_eq!(w.memory.read_u32(conversion).unwrap(), 0);
        assert_eq!(w.call(ApiFn::ImmGetCompositionStringW, &[ctx, 8, 0, 0]), 0);
        // The inert IME has no backing file: an empty name is written.
        let name = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        w.memory.write_u8(name, b'X').unwrap();
        assert_eq!(w.call(ApiFn::ImmGetImeFileNameA, &[0, name, 0x40]), 0);
        assert_eq!(w.memory.read_u8(name).unwrap(), 0);
    }

    /// Every reference-game import in the COM/shell/security/services tail
    /// that this runtime claims to serve must actually be mapped.
    #[test]
    fn com_shell_security_reference_imports_are_mapped() {
        let mut w = Win32::new();
        let mapped: &[(&str, &[&str])] = &[
            (
                "imm32.dll",
                &[
                    "ImmAssociateContext",
                    "ImmAssociateContextEx",
                    "ImmGetCandidateListW",
                    "ImmGetCompositionStringW",
                    "ImmGetContext",
                    "ImmGetConversionStatus",
                    "ImmGetIMEFileNameA",
                    "ImmNotifyIME",
                    "ImmReleaseContext",
                    "ImmSetCandidateWindow",
                    "ImmSetCompositionStringW",
                    "ImmSetCompositionWindow",
                    "ImmSetOpenStatus",
                ],
            ),
            (
                "hid.dll",
                &[
                    "HidD_FreePreparsedData",
                    "HidD_GetAttributes",
                    "HidD_GetHidGuid",
                    "HidD_GetManufacturerString",
                    "HidD_GetPreparsedData",
                    "HidD_GetProductString",
                    "HidD_GetSerialNumberString",
                    "HidP_GetButtonCaps",
                    "HidP_GetCaps",
                    "HidP_GetData",
                    "HidP_GetValueCaps",
                    "HidP_MaxDataListLength",
                    "HidP_SetUsageValue",
                    "HidP_SetUsages",
                ],
            ),
            (
                "shell32.dll",
                &[
                    "CommandLineToArgvW",
                    "DragAcceptFiles",
                    "DragFinish",
                    "DragQueryFileW",
                    "DragQueryPoint",
                    "ExtractIconExW",
                    "ExtractIconW",
                    "SHCreateDirectoryExW",
                    "SHFileOperationW",
                    "SHGetFolderPathA",
                    "SHGetFolderPathW",
                    "SHGetKnownFolderPath",
                    "SHGetSpecialFolderPathW",
                    "ShellExecuteA",
                    "ShellExecuteExW",
                    "ShellExecuteW",
                ],
            ),
            (
                "ole32.dll",
                &[
                    "CoCreateGuid",
                    "CoCreateInstance",
                    "CoGetApartmentType",
                    "CoInitialize",
                    "CoInitializeEx",
                    "CoSetProxyBlanket",
                    "CoTaskMemAlloc",
                    "CoTaskMemFree",
                    "CoTaskMemRealloc",
                    "CoUninitialize",
                    "CoGetClassObject",
                    "IIDFromString",
                    "ProgIDFromCLSID",
                    "PropVariantClear",
                    "PropVariantCopy",
                    "StringFromGUID2",
                ],
            ),
            (
                "oleaut32.dll",
                &[
                    "GetErrorInfo",
                    "SafeArrayAccessData",
                    "SafeArrayCreate",
                    "SafeArrayDestroy",
                    "SafeArrayGetDim",
                    "SafeArrayGetLBound",
                    "SafeArrayGetUBound",
                    "SafeArrayPtrOfIndex",
                    "SafeArrayPutElement",
                    "SafeArrayUnaccessData",
                    "SysAllocString",
                    "SysAllocStringLen",
                    "SysFreeString",
                    "SysStringLen",
                    "VariantChangeType",
                    "VariantClear",
                    "VariantInit",
                ],
            ),
            (
                "version.dll",
                &[
                    "GetFileVersionInfoA",
                    "GetFileVersionInfoSizeA",
                    "GetFileVersionInfoSizeW",
                    "GetFileVersionInfoW",
                    "VerQueryValueA",
                    "VerQueryValueW",
                ],
            ),
            (
                "secur32.dll",
                &[
                    "AcquireCredentialsHandleW",
                    "DeleteSecurityContext",
                    "FreeContextBuffer",
                    "FreeCredentialsHandle",
                    "InitializeSecurityContextW",
                    "QueryContextAttributesW",
                    "QuerySecurityPackageInfoW",
                ],
            ),
            (
                "ncrypt.dll",
                &[
                    "NCryptCreatePersistedKey",
                    "NCryptExportKey",
                    "NCryptFinalizeKey",
                    "NCryptFreeObject",
                    "NCryptGetProperty",
                    "NCryptImportKey",
                    "NCryptIsAlgSupported",
                    "NCryptOpenKey",
                    "NCryptOpenStorageProvider",
                    "NCryptSignHash",
                ],
            ),
            (
                "bcrypt.dll",
                &[
                    "BCryptCloseAlgorithmProvider",
                    "BCryptGenRandom",
                    "BCryptOpenAlgorithmProvider",
                ],
            ),
            (
                "advapi32.dll",
                &[
                    "AllocateAndInitializeSid",
                    "BuildTrusteeWithSidW",
                    "ConvertStringSidToSidW",
                    "CopySid",
                    "DeregisterEventSource",
                    "FreeSid",
                    "GetLengthSid",
                    "GetSecurityDescriptorControl",
                    "GetSecurityDescriptorDacl",
                    "GetSecurityDescriptorGroup",
                    "GetSecurityDescriptorOwner",
                    "GetSecurityDescriptorSacl",
                    "GetSecurityInfo",
                    "GetSidSubAuthority",
                    "InitializeAcl",
                    "InitializeSecurityDescriptor",
                    "IsValidAcl",
                    "IsValidSecurityDescriptor",
                    "IsValidSid",
                    "RegisterEventSourceW",
                    "ReportEventW",
                    "SetEntriesInAclA",
                    "SetEntriesInAclW",
                    "SetSecurityDescriptorDacl",
                    "SetSecurityInfo",
                ],
            ),
        ];
        for (module, names) in mapped {
            for name in *names {
                let resolved =
                    resolve(module, name).is_some() || w.proc_address(module, name).is_some();
                let dispatched = resolved || w.dispatch(module, name, &[0; 12]).is_some();
                assert!(dispatched, "{module}!{name} is not mapped");
            }
        }
    }

    #[test]
    fn shell_folder_paths_point_at_the_sandbox() {
        let mut w = Win32::new();
        let path = w.memory.allocate(0x120, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::ShGetFolderPathW, &[0, 0x1c, 0, 0, path]), 0);
        assert_eq!(w.memory.read_u16(path).unwrap(), u16::from(b'C'));
        assert_eq!(w.memory.read_u16(path + 2).unwrap(), u16::from(b':'));
        assert_eq!(w.memory.read_u16(path + 4).unwrap(), u16::from(b'\\'));
        assert_eq!(w.memory.read_u16(path + 6).unwrap(), 0);
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::ShGetKnownFolderPath, &[0, 0, 0, out]), 0);
        let text = w.memory.read_u64(out).unwrap();
        assert_ne!(text, 0);
        assert_eq!(w.memory.read_u16(text).unwrap(), u16::from(b'C'));
    }

    #[test]
    fn hid_device_is_inert() {
        let mut w = Win32::new();
        let guid = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::HiddGetHidGuid, &[guid]), 0);
        assert_eq!(w.memory.read_u32(guid).unwrap(), 0x4d1e_55b2);
        let attrs = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::HiddGetAttributes, &[0, attrs]), 1);
        assert_eq!(w.memory.read_u32(attrs).unwrap(), 12);
        let prep = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::HiddGetPreparsedData, &[0, prep]), 1);
        let preparsed = w.memory.read_u64(prep).unwrap();
        assert_ne!(preparsed, 0);
        let caps = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::HidpGetCaps, &[preparsed, caps]), 0x0011_0000);
        assert_eq!(w.memory.read_u16(caps).unwrap(), 6);
        assert_eq!(w.call(ApiFn::HiddFreePreparsedData, &[preparsed]), 1);
        let count = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u16(count, 9).unwrap();
        assert_eq!(
            w.call(ApiFn::HidpGetButtonCaps, &[0, 0, count, preparsed]),
            0x0011_0000
        );
        assert_eq!(w.memory.read_u16(count).unwrap(), 0);
    }

    #[test]
    fn cryptoapi_sha1_and_random() {
        let mut w = Win32::new();
        let prov = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::CryptAcquireContextA, &[prov, 0, 0, 1, 0]), 1);
        let provider = w.memory.read_u64(prov).unwrap();
        assert_ne!(provider, 0);
        let random = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::CryptGenRandom, &[provider, 16, random]), 1);
        assert_ne!(w.memory.read_u64(random).unwrap(), 0);
        // SHA-1("abc") = a9993e364706816aba3e25717850c26c9cd0d89d
        let data = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(data, b"abc").unwrap();
        let hash = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::CryptCreateHash, &[0, 0x8004, 0, 0, hash]), 1);
        let h = w.memory.read_u64(hash).unwrap();
        assert_eq!(w.call(ApiFn::CryptHashData, &[h, data, 3, 0]), 1);
        let digest = w.memory.allocate(20, Protect::ReadWrite).unwrap();
        let len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(len, 20).unwrap();
        assert_eq!(w.call(ApiFn::CryptGetHashParam, &[h, 2, digest, len, 0]), 1);
        let expected = [
            0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
            0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
        ];
        for (i, byte) in expected.iter().enumerate() {
            assert_eq!(w.memory.read_u8(digest + i as u64).unwrap(), *byte);
        }
        assert_eq!(w.call(ApiFn::CryptDestroyHash, &[h]), 1);
        assert_eq!(w.call(ApiFn::CryptReleaseContext, &[provider, 0]), 1);
    }

    #[test]
    fn cryptoapi_sha256_and_sha512() {
        let mut w = Win32::new();
        let data = w.memory.allocate(3, Protect::ReadWrite).unwrap();
        w.memory.write(data, b"abc").unwrap();
        for (algid, expected_hex) in [
            (0x800C, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (0x800E, "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"),
        ] {
            let hash = w.memory.allocate(8, Protect::ReadWrite).unwrap();
            assert_eq!(w.call(ApiFn::CryptCreateHash, &[0, algid, 0, 0, hash]), 1);
            let h = w.memory.read_u64(hash).unwrap();
            assert_eq!(w.call(ApiFn::CryptHashData, &[h, data, 3, 0]), 1);
            let expected = hex_bytes(expected_hex);
            let digest = w.memory.allocate(expected.len() as u64, Protect::ReadWrite).unwrap();
            let len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
            w.memory.write_u32(len, expected.len() as u32).unwrap();
            assert_eq!(w.call(ApiFn::CryptGetHashParam, &[h, 2, digest, len, 0]), 1);
            let mut got = vec![0u8; expected.len()];
            w.memory.read(digest, &mut got).unwrap();
            assert_eq!(got, expected, "algorithm {algid:#x}");
            assert_eq!(w.call(ApiFn::CryptDestroyHash, &[h]), 1);
        }
    }

    #[test]
    fn safe_array_create_index_and_put() {
        let mut w = Win32::new();
        // 2x3 VT_I4 array with lower bounds at 0.
        let bounds = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write_u32(bounds, 2).unwrap();
        w.memory.write_u32(bounds + 4, 0).unwrap();
        w.memory.write_u32(bounds + 8, 3).unwrap();
        w.memory.write_u32(bounds + 12, 0).unwrap();
        let array = w.call(ApiFn::SafeArrayCreate, &[3, 2, bounds]);
        assert_ne!(array, 0);
        assert_eq!(w.call(ApiFn::SafeArrayGetDim, &[array]), 2);
        let lb = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let ub = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::SafeArrayGetLBound, &[array, 2, lb]), 0);
        assert_eq!(w.call(ApiFn::SafeArrayGetUBound, &[array, 2, ub]), 0);
        assert_eq!(w.memory.read_u32(lb).unwrap(), 0);
        assert_eq!(w.memory.read_u32(ub).unwrap(), 2);
        // Put 77 at (1,2) and read it back through PtrOfIndex.
        let idx = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u32(idx, 1).unwrap();
        w.memory.write_u32(idx + 4, 2).unwrap();
        let value = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(value, 77).unwrap();
        assert_eq!(w.call(ApiFn::SafeArrayPutElement, &[array, idx, value]), 0);
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::SafeArrayPtrOfIndex, &[array, idx, out]), 0);
        let ptr = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u32(ptr).unwrap(), 77);
        assert_eq!(w.call(ApiFn::SafeArrayDestroy, &[array]), 0);
    }

    #[test]
    fn version_resource_fixed_info() {
        let mut w = Win32::new();
        let handle = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let size = w.call(ApiFn::GetFileVersionInfoSizeA, &[0, handle]);
        assert_eq!(size, crate::version::build_version_info().len() as u64);
        assert!(size > 92);
        let block = w.memory.allocate(0x1000, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::GetFileVersionInfoA, &[0, 0, size, block]), 1);
        let sub = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        w.memory.write_u8(sub, b'\\').unwrap();
        w.memory.write_u8(sub + 1, 0).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let len = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::VerQueryValueA, &[block, sub, out, len]), 1);
        let fixed = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u32(fixed).unwrap(), 0xFEEF_04BD);
        assert_eq!(w.memory.read_u32(len).unwrap(), 52);
        // \VarFileInfo\Translation resolves to the language/codepage pair.
        guest_string(&mut w, sub, "\\VarFileInfo\\Translation");
        assert_eq!(w.call(ApiFn::VerQueryValueA, &[block, sub, out, len]), 1);
        let translation = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u16(translation).unwrap(), 0x0409);
        assert_eq!(w.memory.read_u16(translation + 2).unwrap(), 0x04B0);
        // A string-table value is reachable through the translation.
        guest_string(
            &mut w,
            sub,
            "\\StringFileInfo\\040904B0\\FileDescription",
        );
        assert_eq!(w.call(ApiFn::VerQueryValueA, &[block, sub, out, len]), 1);
        let text = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u16(len).unwrap(), 26);
        assert_eq!(w.memory.read_u16(text).unwrap(), u16::from(b'N'));
        // Unknown sub-block reports no data.
        w.memory.write_u8(sub, b'X').unwrap();
        w.memory.write_u8(sub + 1, 0).unwrap();
        assert_eq!(w.call(ApiFn::VerQueryValueA, &[block, sub, out, len]), 0);
        assert_eq!(w.memory.read_u32(len).unwrap(), 0);
        // The wide entry point parses the same block.
        let wide_sub = w.memory.allocate(0x100, Protect::ReadWrite).unwrap();
        crate::string::write_wide_cstring(
            &mut w.memory,
            wide_sub,
            "\\StringFileInfo\\040904B0\\ProductName",
        )
        .unwrap();
        assert_eq!(w.call(ApiFn::VerQueryValueW, &[block, wide_sub, out, len]), 1);
        assert_eq!(w.memory.read_u16(len).unwrap(), 8); // "NexArch" + NUL
        let product = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u16(product).unwrap(), u16::from(b'N'));
    }

    #[test]
    fn variant_change_type_and_error_info() {
        let mut w = Win32::new();
        let src = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        let dst = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u16(src, 3).unwrap(); // VT_I4
        w.memory.write_u32(src + 8, 42).unwrap();
        assert_eq!(w.call(ApiFn::VariantChangeType, &[dst, src, 0, 3]), 0);
        assert_eq!(w.memory.read_u32(dst + 8).unwrap(), 42);
        // I4 -> BSTR now converts through the real formatter.
        assert_eq!(w.call(ApiFn::VariantChangeType, &[dst, src, 0, 8]), 0);
        assert_eq!(w.memory.read_u16(dst).unwrap(), 8);
        let bstr = w.memory.read_u64(dst + 8).unwrap();
        assert_ne!(bstr, 0);
        assert_eq!(w.memory.read_u32(bstr - 4).unwrap(), 4);
        assert_eq!(w.memory.read_u16(bstr).unwrap(), u16::from(b'4'));
        assert_eq!(w.memory.read_u16(bstr + 2).unwrap(), u16::from(b'2'));
        assert_eq!(w.call(ApiFn::VariantClear, &[dst]), 0);
        assert_eq!(w.memory.read_u16(dst).unwrap(), 0);
        // An unsupported target type is still a type mismatch (VT_SAFEARRAY).
        assert_eq!(
            w.call(ApiFn::VariantChangeType, &[dst, src, 0, 0x1b]),
            0x8002_0008
        );
        assert_eq!(w.memory.read_u16(dst).unwrap(), 0);
        // GetErrorInfo reports no pending error object by default.
        let info = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call(ApiFn::GetErrorInfo, &[0, info]), 1);
        assert_eq!(w.memory.read_u64(info).unwrap(), 0);
        // SetErrorInfo stores the IErrorInfo pointer for the thread.
        assert_eq!(w.call(ApiFn::SetErrorInfo, &[0, 0x1234]), 0);
        assert_eq!(w.call(ApiFn::GetErrorInfo, &[0, info]), 0);
        assert_eq!(w.memory.read_u64(info).unwrap(), 0x1234);
    }

    #[test]
    fn initialize_slist_head_clears_the_list() {
        let mut w = Win32::new();
        let head = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(head, 0xffff).unwrap();
        assert_eq!(w.call(ApiFn::InitializeSListHead, &[head]), 0);
        assert_eq!(w.memory.read_u64(head).unwrap(), 0);
    }

    #[test]
    fn md5_known_answer() {
        // MD5("") and MD5("abc") from RFC 1321 appendix A.5.
        assert_eq!(
            md5(b""),
            [
                0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98, 0xec, 0xf8,
                0x42, 0x7e
            ]
        );
        assert_eq!(
            md5(b"abc"),
            [
                0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
                0x7f, 0x72
            ]
        );
    }

    #[test]
    fn certificate_store_basics() {
        let mut w = Win32::new();
        let store = w
            .dispatch("crypt32.dll", "CertOpenSystemStoreA", &[0, 0])
            .unwrap();
        assert_ne!(store, 0);
        assert_eq!(
            w.dispatch("crypt32.dll", "CertEnumCertificatesInStore", &[store, 0])
                .unwrap(),
            0
        );
        assert_eq!(
            w.dispatch("crypt32.dll", "CertCloseStore", &[store, 0])
                .unwrap(),
            1
        );
    }

    const CERT1: &[u8] = include_bytes!("../tests/data/cert1.der");
    const CERT2: &[u8] = include_bytes!("../tests/data/cert2.der");

    #[test]
    fn certificate_context_parses_real_asn1() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        w.memory.write(SCRATCH, CERT1).unwrap();
        let context = w
            .dispatch(
                "crypt32.dll",
                "CertCreateCertificateContext",
                &[1, SCRATCH, CERT1.len() as u64],
            )
            .unwrap();
        assert_ne!(context, 0);
        // CERT_CONTEXT (x64): encoding @0, encoded @8, length @16,
        // CERT_INFO @24, store @32.
        assert_eq!(w.memory.read_u32(context).unwrap(), 1);
        let encoded_ptr = w.memory.read_u64(context + 8).unwrap();
        assert_ne!(encoded_ptr, SCRATCH, "the context owns a copy");
        assert_eq!(
            w.memory.read_u32(context + 16).unwrap() as usize,
            CERT1.len()
        );
        let mut copy = vec![0u8; CERT1.len()];
        w.memory.read(encoded_ptr, &mut copy).unwrap();
        assert_eq!(copy, CERT1);
        let info = w.memory.read_u64(context + 24).unwrap();
        assert_ne!(info, 0);
        assert_eq!(w.memory.read_u64(context + 32).unwrap(), 0);
        // CERT_INFO: version @0, serial blob @8 (len) / @16 (ptr).
        assert_eq!(w.memory.read_u32(info).unwrap(), 2, "v3");
        assert_eq!(w.memory.read_u32(info + 8).unwrap(), 4);
        let serial = w.memory.read_u64(info + 16).unwrap();
        let mut bytes = [0u8; 4];
        w.memory.read(serial, &mut bytes).unwrap();
        assert_eq!(bytes, [0x12, 0x34, 0xab, 0xcd]);
        // Signature algorithm OID @24 is a guest C string.
        let sig_oid = w.memory.read_u64(info + 24).unwrap();
        let mut oid = Vec::new();
        for i in 0..32 {
            let byte = w.memory.read_u8(sig_oid + i).unwrap();
            if byte == 0 {
                break;
            }
            oid.push(byte);
        }
        assert_eq!(String::from_utf8(oid).unwrap(), "1.2.840.113549.1.1.11");
        // Issuer name blob @48: DER SEQUENCE of a non-trivial length.
        assert!(w.memory.read_u32(info + 48).unwrap() > 2);
        let issuer = w.memory.read_u64(info + 56).unwrap();
        assert_eq!(w.memory.read_u8(issuer).unwrap(), 0x30);
        // Extensions are populated (x64: count @192, array @200).
        assert!(w.memory.read_u32(info + 192).unwrap() >= 2);
        let extensions = w.memory.read_u64(info + 200).unwrap();
        assert_ne!(extensions, 0);
        assert_eq!(
            w.dispatch("crypt32.dll", "CertFreeCertificateContext", &[context])
                .unwrap(),
            1
        );
        assert!(w.cert_contexts.is_empty());
    }

    #[test]
    fn certificate_context_rejects_invalid_der() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        w.memory.write(SCRATCH, b"not a certificate").unwrap();
        assert_eq!(
            w.dispatch(
                "crypt32.dll",
                "CertCreateCertificateContext",
                &[1, SCRATCH, 17]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
        assert_eq!(
            w.dispatch(
                "crypt32.dll",
                "CertCreateCertificateContext",
                &[0, SCRATCH, 17]
            )
            .unwrap(),
            0,
            "encoding type must include X509_ASN_ENCODING"
        );
    }

    #[test]
    fn certificate_store_enumerates_added_certificates() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        w.memory.write(SCRATCH, CERT1).unwrap();
        w.memory.write(SCRATCH + 0x1000, CERT2).unwrap();
        let store = w
            .dispatch("crypt32.dll", "CertOpenSystemStoreA", &[0, 0])
            .unwrap();
        assert_ne!(store, 0);
        // CERT_STORE_ADD_ALWAYS = 4.
        for (address, cert) in [(SCRATCH, CERT1), (SCRATCH + 0x1000, CERT2)] {
            assert_eq!(
                w.dispatch(
                    "crypt32.dll",
                    "CertAddEncodedCertificateToStore",
                    &[store, 1, address, cert.len() as u64, 4, 0]
                )
                .unwrap(),
                1
            );
        }
        // A duplicate under ADD_NEW fails with CRYPT_E_EXISTS.
        assert_eq!(
            w.dispatch(
                "crypt32.dll",
                "CertAddEncodedCertificateToStore",
                &[store, 1, SCRATCH, CERT1.len() as u64, 1, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.last_error, CRYPT_E_EXISTS);
        let first = w
            .dispatch("crypt32.dll", "CertEnumCertificatesInStore", &[store, 0])
            .unwrap();
        assert_ne!(first, 0);
        let first_encoded = {
            let pointer = w.memory.read_u64(first + 8).unwrap();
            let length = w.memory.read_u32(first + 16).unwrap() as usize;
            let mut bytes = vec![0u8; length];
            w.memory.read(pointer, &mut bytes).unwrap();
            bytes
        };
        assert_eq!(first_encoded, CERT1);
        let second = w
            .dispatch(
                "crypt32.dll",
                "CertEnumCertificatesInStore",
                &[store, first],
            )
            .unwrap();
        assert_ne!(second, 0);
        let second_encoded = {
            let pointer = w.memory.read_u64(second + 8).unwrap();
            let length = w.memory.read_u32(second + 16).unwrap() as usize;
            let mut bytes = vec![0u8; length];
            w.memory.read(pointer, &mut bytes).unwrap();
            bytes
        };
        assert_eq!(second_encoded, CERT2);
        // Enumeration frees the previous context: only one is live at a time.
        assert_eq!(w.cert_contexts.len(), 1);
        assert_eq!(
            w.dispatch(
                "crypt32.dll",
                "CertEnumCertificatesInStore",
                &[store, second]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.last_error, CRYPT_E_NOT_FOUND);
        assert!(w.cert_contexts.is_empty(), "all contexts were freed");
        assert_eq!(
            w.dispatch("crypt32.dll", "CertCloseStore", &[store, 0])
                .unwrap(),
            1
        );
    }

    #[test]
    fn certificate_enumeration_advances_through_duplicates() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        w.memory.write(SCRATCH, CERT1).unwrap();
        let store = w
            .dispatch("crypt32.dll", "CertOpenSystemStoreA", &[0, 0])
            .unwrap();
        for _ in 0..2 {
            assert_eq!(
                w.dispatch(
                    "crypt32.dll",
                    "CertAddEncodedCertificateToStore",
                    &[store, 1, SCRATCH, CERT1.len() as u64, 4, 0]
                )
                .unwrap(),
                1
            );
        }
        let first = w
            .dispatch("crypt32.dll", "CertEnumCertificatesInStore", &[store, 0])
            .unwrap();
        assert_ne!(first, 0);
        let second = w
            .dispatch(
                "crypt32.dll",
                "CertEnumCertificatesInStore",
                &[store, first],
            )
            .unwrap();
        assert_ne!(second, 0, "the duplicate is a separate entry");
        assert_eq!(
            w.dispatch(
                "crypt32.dll",
                "CertEnumCertificatesInStore",
                &[store, second]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.last_error, CRYPT_E_NOT_FOUND);
    }

    #[test]
    fn certificate_context_layout_follows_guest_pointer_width() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        setup_scratch(&mut w);
        w.memory.write(SCRATCH, CERT1).unwrap();
        let context = w
            .dispatch(
                "crypt32.dll",
                "CertCreateCertificateContext",
                &[1, SCRATCH, CERT1.len() as u64],
            )
            .unwrap();
        assert_ne!(context, 0);
        // CERT_CONTEXT (x86): encoding @0, encoded @4, length @8,
        // CERT_INFO @12, store @16.
        assert_eq!(w.memory.read_u32(context).unwrap(), 1);
        let encoded = u64::from(w.memory.read_u32(context + 4).unwrap());
        assert_ne!(encoded, 0);
        assert_eq!(
            w.memory.read_u32(context + 8).unwrap() as usize,
            CERT1.len()
        );
        let info = u64::from(w.memory.read_u32(context + 12).unwrap());
        assert_eq!(w.memory.read_u32(info).unwrap(), 2);
        // x86 CERT_INFO: serial blob @4 (len) / @8 (ptr); issuer @24.
        assert_eq!(w.memory.read_u32(info + 4).unwrap(), 4);
        let serial = u64::from(w.memory.read_u32(info + 8).unwrap());
        assert_ne!(serial, 0);
        let issuer = u64::from(w.memory.read_u32(info + 28).unwrap());
        assert_eq!(w.memory.read_u8(issuer).unwrap(), 0x30);
        // CERT_INFO is 112 bytes; the extension count sits at @104.
        assert!(w.memory.read_u32(info + 104).unwrap() >= 2);
    }

    #[test]
    fn certificate_context_duplicate_and_free() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        w.memory.write(SCRATCH, CERT1).unwrap();
        let context = w
            .dispatch(
                "crypt32.dll",
                "CertCreateCertificateContext",
                &[1, SCRATCH, CERT1.len() as u64],
            )
            .unwrap();
        let duplicate = w
            .dispatch("crypt32.dll", "CertDuplicateCertificateContext", &[context])
            .unwrap();
        assert_eq!(duplicate, context);
        assert_eq!(
            w.dispatch("crypt32.dll", "CertFreeCertificateContext", &[context])
                .unwrap(),
            1
        );
        assert!(
            w.cert_contexts.contains_key(&context),
            "one reference remains"
        );
        assert_eq!(
            w.dispatch("crypt32.dll", "CertFreeCertificateContext", &[duplicate])
                .unwrap(),
            1
        );
        assert!(w.cert_contexts.is_empty());
    }

    #[test]
    fn bcrypt_sha1_hash() {
        let mut w = Win32::new();
        let alg = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let name = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(name, b"SHA1\0").unwrap();
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptOpenAlgorithmProvider", &[alg, name, 0, 0])
                .unwrap(),
            0
        );
        let provider = w.memory.read_u64(alg).unwrap();
        assert_ne!(provider, 0);
        let hash = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptCreateHash", &[provider, hash, 0, 0, 0, 0, 0])
                .unwrap(),
            0
        );
        let h = w.memory.read_u64(hash).unwrap();
        let data = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(data, b"abc").unwrap();
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptHashData", &[h, data, 3, 0])
                .unwrap(),
            0
        );
        let digest = w.memory.allocate(20, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptFinishHash", &[h, digest, 20, 0])
                .unwrap(),
            0
        );
        // SHA-1("abc")
        let expected = [
            0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
            0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
        ];
        for (i, byte) in expected.iter().enumerate() {
            assert_eq!(w.memory.read_u8(digest + i as u64).unwrap(), *byte);
        }
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptDestroyHash", &[h]).unwrap(),
            0
        );
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptCloseAlgorithmProvider", &[provider, 0])
                .unwrap(),
            0
        );
    }

    #[test]
    fn bcrypt_sha256_and_sha512() {
        for (name, expected_hex) in [
            ("SHA256", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            ("SHA512", "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"),
        ] {
            let mut w = Win32::new();
            let alg = w.memory.allocate(8, Protect::ReadWrite).unwrap();
            let name_ptr = w.memory.allocate(16, Protect::ReadWrite).unwrap();
            w.memory.write(name_ptr, format!("{name}\0").as_bytes()).unwrap();
            assert_eq!(
                w.dispatch("bcrypt.dll", "BCryptOpenAlgorithmProvider", &[alg, name_ptr, 0, 0]),
                Some(0)
            );
            let provider = w.memory.read_u64(alg).unwrap();
            let hash = w.memory.allocate(8, Protect::ReadWrite).unwrap();
            assert_eq!(
                w.dispatch("bcrypt.dll", "BCryptCreateHash", &[provider, hash, 0, 0, 0, 0, 0]),
                Some(0)
            );
            let h = w.memory.read_u64(hash).unwrap();
            let data = w.memory.allocate(3, Protect::ReadWrite).unwrap();
            w.memory.write(data, b"abc").unwrap();
            assert_eq!(w.dispatch("bcrypt.dll", "BCryptHashData", &[h, data, 3, 0]), Some(0));
            let expected = hex_bytes(expected_hex);
            let digest = w.memory.allocate(expected.len() as u64, Protect::ReadWrite).unwrap();
            assert_eq!(
                w.dispatch("bcrypt.dll", "BCryptFinishHash", &[h, digest, expected.len() as u64, 0]),
                Some(0)
            );
            let mut got = vec![0u8; expected.len()];
            w.memory.read(digest, &mut got).unwrap();
            assert_eq!(got, expected, "algorithm {name}");
        }
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn bcrypt_aes_ecb_encrypt_decrypt_export() {
        let mut w = Win32::new();
        let alg = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let name = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(name, b"AES\0").unwrap();
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptOpenAlgorithmProvider", &[alg, name, 0, 0])
                .unwrap(),
            0
        );
        let provider = w.memory.read_u64(alg).unwrap();
        // Switch the provider to ECB.
        let property = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        crate::string::write_wide_cstring(&mut w.memory, property, "ChainingMode").unwrap();
        let value = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        crate::string::write_wide_cstring(&mut w.memory, value, "ChainingModeECB").unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptSetProperty",
                &[provider, property, value, 32, 0]
            )
            .unwrap(),
            0
        );
        let secret = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory
            .write(secret, &hex_bytes("000102030405060708090a0b0c0d0e0f"))
            .unwrap();
        let key_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptGenerateSymmetricKey",
                &[provider, key_out, 0, 0, secret, 16, 0]
            )
            .unwrap(),
            0
        );
        let key = w.memory.read_u64(key_out).unwrap();
        assert_ne!(key, 0);
        let block_length = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let result = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let property_name = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        guest_string(&mut w, property_name, "BlockLength");
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptGetProperty",
                &[key, property_name, block_length, 4, result, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.memory.read_u32(block_length).unwrap(), 16);
        let input = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory
            .write(input, &hex_bytes("00112233445566778899aabbccddeeff"))
            .unwrap();
        let output = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptEncrypt",
                &[key, input, 16, 0, 0, 0, output, 32, result, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.memory.read_u32(result).unwrap(), 16);
        let mut cipher = [0u8; 16];
        w.memory.read(output, &mut cipher).unwrap();
        assert_eq!(cipher.to_vec(), hex_bytes("69c4e0d86a7b0430d8cdb78070b4c55a"));
        let decrypted = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptDecrypt",
                &[key, output, 16, 0, 0, 0, decrypted, 16, result, 0]
            )
            .unwrap(),
            0
        );
        let mut round_trip = [0u8; 16];
        w.memory.read(decrypted, &mut round_trip).unwrap();
        assert_eq!(round_trip.to_vec(), hex_bytes("00112233445566778899aabbccddeeff"));
        // Export the key as a KeyDataBlob and re-import it.
        let blob = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        let blob_type = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        crate::string::write_wide_cstring(&mut w.memory, blob_type, "KeyDataBlob").unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptExportKey",
                &[key, 0, blob_type, blob, 0x40, result, 0]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.memory.read_u32(result).unwrap(), 28);
        assert_eq!(w.memory.read_u32(blob).unwrap(), 0x3142_444B);
        assert_eq!(w.memory.read_u32(blob + 8).unwrap(), 16);
        let imported_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptImportKey",
                &[provider, 0, blob_type, imported_out, 0, 0, blob, 28, 0]
            )
            .unwrap(),
            0
        );
        let imported = w.memory.read_u64(imported_out).unwrap();
        assert_ne!(imported, 0);
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptDestroyKey", &[imported]).unwrap(),
            0
        );
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptDestroyKey", &[key]).unwrap(),
            0
        );
        assert!(w.bcrypt_keys.is_empty());
    }

    #[test]
    fn bcrypt_aes_cbc_padding_and_iv_update() {
        let mut w = Win32::new();
        let alg = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let name = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(name, b"AES\0").unwrap();
        assert_eq!(
            w.dispatch("bcrypt.dll", "BCryptOpenAlgorithmProvider", &[alg, name, 0, 0])
                .unwrap(),
            0
        );
        let provider = w.memory.read_u64(alg).unwrap();
        // CBC is the default chaining mode.
        let secret = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        w.memory
            .write(
                secret,
                &hex_bytes("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"),
            )
            .unwrap();
        let key_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptGenerateSymmetricKey",
                &[provider, key_out, 0, 0, secret, 32, 0]
            )
            .unwrap(),
            0
        );
        let key = w.memory.read_u64(key_out).unwrap();
        let iv = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory
            .write(iv, &hex_bytes("000102030405060708090a0b0c0d0e0f"))
            .unwrap();
        let input = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory
            .write(input, &hex_bytes("6bc1bee22e409f96e93d7e117393172a"))
            .unwrap();
        let output = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        let result = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptEncrypt",
                &[key, input, 16, 0, iv, 16, output, 32, result, 0]
            )
            .unwrap(),
            0
        );
        let mut cipher = [0u8; 16];
        w.memory.read(output, &mut cipher).unwrap();
        assert_eq!(cipher.to_vec(), hex_bytes("f58c4c04d6e5f1ba779eabfb5f7bfbd6"));
        // The IV buffer advanced to the last ciphertext block.
        let mut updated = [0u8; 16];
        w.memory.read(iv, &mut updated).unwrap();
        assert_eq!(updated, cipher);
        // Padded encrypt adds a full block for aligned input.
        w.memory
            .write(iv, &hex_bytes("000102030405060708090a0b0c0d0e0f"))
            .unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptEncrypt",
                &[key, input, 16, 0, iv, 16, output, 32, result, 1]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.memory.read_u32(result).unwrap(), 32);
        // Padded decrypt removes it again (the IV is reset first).
        w.memory
            .write(iv, &hex_bytes("000102030405060708090a0b0c0d0e0f"))
            .unwrap();
        assert_eq!(
            w.dispatch(
                "bcrypt.dll",
                "BCryptDecrypt",
                &[key, output, 32, 0, iv, 16, input, 16, result, 1]
            )
            .unwrap(),
            0
        );
        assert_eq!(w.memory.read_u32(result).unwrap(), 16);
        let mut round_trip = [0u8; 16];
        w.memory.read(input, &mut round_trip).unwrap();
        assert_eq!(round_trip.to_vec(), hex_bytes("6bc1bee22e409f96e93d7e117393172a"));
    }

    #[test]
    fn environment_strings_and_debug_log() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        let name_ptr = SCRATCH + 0x200;
        let value_ptr = name_ptr + 64;
        let buffer = name_ptr + 128;
        guest_string(&mut w, name_ptr, "NEX_TEST");
        guest_string(&mut w, value_ptr, "hello");
        assert_eq!(
            w.call(ApiFn::SetEnvironmentVariableA, &[name_ptr, value_ptr]),
            1
        );
        assert_eq!(w.env.get("nex_test"), Some("hello"));
        assert_eq!(w.call(ApiFn::GetEnvironmentVariableA, &[name_ptr, 0, 0]), 6);
        assert_eq!(
            w.call(ApiFn::GetEnvironmentVariableA, &[name_ptr, buffer, 64]),
            5
        );
        assert_eq!(w.memory.read_cstring(buffer, 64).unwrap(), "hello");
        assert_eq!(
            w.call(ApiFn::GetEnvironmentVariableA, &[name_ptr - 32, 0, 0]),
            0
        );
        guest_string(&mut w, value_ptr, "");
        assert_eq!(
            w.call(ApiFn::SetEnvironmentVariableA, &[name_ptr, value_ptr]),
            1
        );
        assert_eq!(w.env.get("NEX_TEST"), None);
        guest_string(&mut w, buffer, "a debug line");
        assert_eq!(w.call(ApiFn::OutputDebugStringA, &[buffer]), 0);
        assert_eq!(w.debug_log(), &["a debug line".to_owned()]);
    }

    #[test]
    fn modules_procs_and_command_line() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        let name_ptr = SCRATCH + 0x300;
        guest_string(&mut w, name_ptr, "KERNEL32.dll");
        let base = w.call(ApiFn::GetModuleHandleA, &[name_ptr]);
        assert_eq!(base, 0x7000_0000);
        assert_eq!(w.call(ApiFn::GetModuleHandleA, &[0]), 0x0040_0000);
        guest_string(&mut w, name_ptr, "GetTickCount64");
        let proc = w.call(ApiFn::GetProcAddress, &[base, name_ptr]);
        assert_ne!(proc, 0);
        assert_eq!(
            w.resolve_address(proc),
            Some(("kernel32.dll", "GetTickCount64"))
        );
        assert!(w.call_address(proc, &[]).is_some());
        guest_string(&mut w, name_ptr, "MissingFunction");
        assert_eq!(w.call(ApiFn::GetProcAddress, &[base, name_ptr]), 0);

        w.set_command_line("game.exe -window").unwrap();
        assert_eq!(
            w.call(ApiFn::GetCommandLineA, &[]),
            w.command_line_address()
        );
        assert_eq!(
            w.memory
                .read_cstring(w.command_line_address(), 128)
                .unwrap(),
            "game.exe -window"
        );
    }

    #[test]
    fn command_line_to_argv_w_and_time_get_dev_caps() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        setup_scratch(&mut w);
        let cmd_ptr = SCRATCH + 0x400;
        crate::string::write_wide_cstring(
            &mut w.memory,
            cmd_ptr,
            "\"C:\\Games\\Game.exe\" -windowed",
        )
        .unwrap();
        let num_ptr = SCRATCH + 0x500;
        let argv = w
            .dispatch("SHELL32.dll", "CommandLineToArgvW", &[cmd_ptr, num_ptr])
            .unwrap();
        assert_ne!(argv, 0);
        assert_eq!(w.memory.read_u32(num_ptr).unwrap(), 2);
        let p0 = w.memory.read_u32(argv).unwrap() as u64;
        let p1 = w.memory.read_u32(argv + 4).unwrap() as u64;
        assert_eq!(
            crate::string::read_wide_cstring(&w.memory, p0, 260).unwrap(),
            "C:\\Games\\Game.exe"
        );
        assert_eq!(
            crate::string::read_wide_cstring(&w.memory, p1, 260).unwrap(),
            "-windowed"
        );
        assert_eq!(w.memory.read_u32(argv + 8).unwrap(), 0);
        assert_eq!(w.dispatch("KERNEL32.dll", "LocalFree", &[argv]), Some(0));

        // TIMECAPS is (UINT wPeriodMin, UINT wPeriodMax): the pointer is
        // argument 0 and only eight bytes may be written.
        let caps = SCRATCH + 0x600;
        w.memory.write_u32(caps, 0xaaaa).unwrap();
        w.memory.write_u32(caps + 4, 0xbbbb).unwrap();
        w.memory.write_u32(caps + 8, 0xcccc).unwrap();
        assert_eq!(
            w.dispatch("WINMM.dll", "timeGetDevCaps", &[caps, 8]),
            Some(0)
        );
        assert_eq!(w.memory.read_u32(caps).unwrap(), 1);
        assert_eq!(w.memory.read_u32(caps + 4).unwrap(), 2);
        assert_eq!(w.memory.read_u32(caps + 8).unwrap(), 0xcccc);
    }

    #[test]
    fn events_mutex_and_wait_through_api() {
        let mut w = Win32::new();
        let event = w.call(ApiFn::CreateEventA, &[0, 0, 0, 0]);
        assert_ne!(event, 0);
        assert_eq!(
            w.call(ApiFn::WaitForSingleObject, &[event, 0]),
            WAIT_TIMEOUT as u64
        );
        assert_eq!(w.call(ApiFn::SetEvent, &[event]), 1);
        assert_eq!(w.call(ApiFn::WaitForSingleObject, &[event, 0]), 0);
        assert_eq!(
            w.call(ApiFn::WaitForSingleObject, &[event, 0]),
            WAIT_TIMEOUT as u64
        );
        assert_eq!(w.call(ApiFn::ResetEvent, &[event]), 1);
        assert_eq!(
            w.call(ApiFn::WaitForSingleObject, &[event, 0]),
            WAIT_TIMEOUT as u64
        );

        let mutex = w.call(ApiFn::CreateMutexA, &[0, 0, 0]);
        assert_eq!(w.call(ApiFn::WaitForSingleObject, &[mutex, 0]), 0);
        assert_eq!(w.call(ApiFn::WaitForSingleObject, &[mutex, 0]), 0);
        assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), 1);
        assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), 1);
        assert_eq!(w.call(ApiFn::ReleaseMutex, &[mutex]), 0);
        assert_eq!(
            w.call(ApiFn::WaitForSingleObject, &[0xdead, 0]),
            WAIT_FAILED as u64
        );
    }

    #[test]
    fn threads_system_info_and_exit() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        let id_ptr = SCRATCH + 0x400;
        let thread = w.call(ApiFn::CreateThread, &[0, 0, 0x1234, 0x99, 0, id_ptr]);
        assert_ne!(thread, 0);
        assert_eq!(w.memory.read_u32(id_ptr).unwrap(), 2);
        assert_eq!(w.call(ApiFn::GetCurrentThreadId, &[]), 1);
        let info_ptr = SCRATCH + 0x4000;
        let area = w.call(
            ApiFn::VirtualAlloc,
            &[
                info_ptr as u64,
                0x1000,
                MEM_COMMIT as u64,
                PAGE_READWRITE as u64,
            ],
        );
        assert_eq!(area, info_ptr as u64);
        assert_eq!(w.call(ApiFn::GetSystemInfo, &[info_ptr]), 48);
        assert_eq!(
            w.memory.read_u16(info_ptr).unwrap(),
            PROCESSOR_ARCHITECTURE_AMD64
        );
        assert_eq!(w.memory.read_u32(info_ptr + 4).unwrap(), 4096);
        assert_eq!(w.call(ApiFn::ExitProcess, &[7]), 7);
        assert!(w.exited);
        assert!(w.threads.all_terminated());
    }

    #[test]
    fn multibyte_to_wide_char_conversion() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        let source = SCRATCH + 0x600;
        let destination = SCRATCH + 0x800;
        guest_string(&mut w, source, "A€B");
        let needed = w.call(
            ApiFn::MultiByteToWideChar,
            &[CP_UTF8 as u64, 0, source, u64::MAX, 0, 0],
        );
        assert_eq!(needed, 4); // A, €, B, NUL
        assert_eq!(
            w.call(
                ApiFn::MultiByteToWideChar,
                &[CP_UTF8 as u64, 0, source, u64::MAX, destination, 2]
            ),
            0
        );
        assert_eq!(w.last_error, ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(
            w.call(
                ApiFn::MultiByteToWideChar,
                &[CP_UTF8 as u64, 0, source, u64::MAX, destination, 8]
            ),
            4
        );
        let mut units = Vec::new();
        for i in 0..4 {
            units.push(w.memory.read_u16(destination + i * 2).unwrap());
        }
        assert_eq!(units, vec![b'A' as u16, 0x20ac, b'B' as u16, 0]);
    }

    fn native_thunk(w: &mut Win32, args: &[u64]) -> u64 {
        w.call(ApiFn::SetLastError, &[arg(args, 0)])
    }

    #[test]
    fn native_modules_are_dispatchable() {
        let mut w = Win32::new();
        let address = w
            .register_native_export("MyDll.dll", "MyExport", native_thunk)
            .unwrap();
        // Module bases are allocated sequentially from FIRST_MODULE_BASE;
        // earlier built-in modules may already have consumed slots.
        let mydll_base = w.module_base("MYDLL").expect("MYDLL registered");
        assert!(mydll_base >= 0x7100_0000);
        assert_eq!(mydll_base % 0x1_0000, 0);
        assert_eq!(w.call_address(address, &[42]), Some(0));
        assert_eq!(w.call(ApiFn::GetLastError, &[]), 42);
        assert_eq!(w.dispatch("mydll.dll", "myexport", &[7]), Some(0));
        assert_eq!(w.call(ApiFn::GetLastError, &[]), 7);
        assert!(w.dispatch("mydll.dll", "nope", &[]).is_none());
        let module = NativeModule {
            name: "Extra.dll".into(),
            base: 0,
            exports: vec![NativeExport {
                name: "Ping".into(),
                address: 0,
                thunk: native_thunk,
            }],
        };
        let base = w.register_native_module(module);
        assert_ne!(base, 0);
        assert!(w.proc_address("extra", "Ping").is_some());
    }

    #[test]
    fn dll_directory_apis_round_trip() {
        let mut w = Win32::new();
        setup_scratch(&mut w);
        guest_string(&mut w, SCRATCH, "C:\\lib\\x64");
        assert_eq!(w.call(ApiFn::SetDllDirectoryA, &[SCRATCH]), 1);
        assert_eq!(w.dll_search().dll_directory(), Some("C:\\lib\\x64"));

        let buffer = SCRATCH + 0x100;
        let len = w.call(ApiFn::GetDllDirectoryA, &[buffer, 64]);
        assert_eq!(len, "C:\\lib\\x64".len() as u64);
        let mut text = vec![0u8; len as usize];
        w.memory.read(buffer, &mut text).unwrap();
        assert_eq!(text, b"C:\\lib\\x64");
        // Insufficient buffer reports the required size including the NUL.
        assert_eq!(w.call(ApiFn::GetDllDirectoryA, &[buffer, 4]), len + 1);
        assert_eq!(w.last_error, ERROR_INSUFFICIENT_BUFFER);

        // NULL restores the standard search order.
        assert_eq!(w.call(ApiFn::SetDllDirectoryA, &[0]), 1);
        assert_eq!(w.dll_search().dll_directory(), None);
        assert_eq!(w.call(ApiFn::GetDllDirectoryA, &[buffer, 64]), 0);

        // Wide flavour.
        let wide = SCRATCH + 0x200;
        for (i, unit) in "C:\\wide".encode_utf16().chain([0]).enumerate() {
            w.memory.write_u16(wide + i as u64 * 2, unit).unwrap();
        }
        assert_eq!(w.call(ApiFn::SetDllDirectoryW, &[wide]), 1);
        let wide_buffer = SCRATCH + 0x400;
        let wide_len = w.call(ApiFn::GetDllDirectoryW, &[wide_buffer, 32]);
        assert_eq!(wide_len, 7);
        let mut units = Vec::new();
        for i in 0..wide_len {
            units.push(w.memory.read_u16(wide_buffer + i * 2).unwrap());
        }
        assert_eq!(String::from_utf16(&units).unwrap(), "C:\\wide");

        // AddDllDirectory returns a nonzero cookie; RemoveDllDirectory
        // accepts it exactly once.
        let cookie = w.call(ApiFn::AddDllDirectory, &[wide]);
        assert_ne!(cookie, 0);
        assert_eq!(w.call(ApiFn::RemoveDllDirectory, &[cookie]), 1);
        assert_eq!(w.call(ApiFn::RemoveDllDirectory, &[cookie]), 0);
        assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);

        // SetDefaultDllDirectories validates its flag set.
        assert_eq!(w.call(ApiFn::SetDefaultDllDirectories, &[0]), 0);
        assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
        assert_eq!(
            w.call(
                ApiFn::SetDefaultDllDirectories,
                &[u64::from(crate::library::LOAD_LIBRARY_SEARCH_APPLICATION_DIR)]
            ),
            1
        );
        assert_eq!(
            w.dll_search().default_directories(),
            crate::library::LOAD_LIBRARY_SEARCH_APPLICATION_DIR
        );
    }
}
