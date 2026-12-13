//! `winhttp.dll` surface: session/request handles with no transport.
//! Configuration queries report direct (no-proxy) access, matching the
//! offline sandbox model.

use nexarch_common::GuestMemory;

use crate::api::Win32;
use crate::handle::KernelObject;

pub const WINHTTP_MODULE: &str = "winhttp.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn mint(win32: &mut Win32, kind: &str) -> u64 {
    win32.handles.insert(KernelObject::File {
        name: format!("winhttp:{kind}"),
    })
}

fn is_winhttp_handle(win32: &Win32, handle: u64) -> bool {
    matches!(
        win32.handles.get(handle),
        Some(KernelObject::File { name }) if name.starts_with("winhttp:")
    )
}

/// `WinHttpOpen(pszAgentW, dwAccessType, pszProxyW, pszProxyBypassW, dwFlags)`.
fn winhttp_open(win32: &mut Win32, _args: &[u64]) -> u64 {
    mint(win32, "session")
}

/// `WinHttpConnect(hSession, pswzServerName, nServerPort, dwReserved)`.
fn winhttp_connect(win32: &mut Win32, args: &[u64]) -> u64 {
    if is_winhttp_handle(win32, arg(args, 0)) {
        mint(win32, "connect")
    } else {
        win32.last_error = 12005; // ERROR_WINHTTP_CANNOT_CONNECT-ish invalid handle
        0
    }
}

/// `WinHttpOpenRequest(hConnect, ...)`.
fn winhttp_open_request(win32: &mut Win32, args: &[u64]) -> u64 {
    if is_winhttp_handle(win32, arg(args, 0)) {
        mint(win32, "request")
    } else {
        win32.last_error = 12005;
        0
    }
}

/// `WinHttpCloseHandle(hInternet)`.
fn winhttp_close_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if is_winhttp_handle(win32, handle) {
        let _ = win32.handles.close(handle);
        1
    } else {
        win32.last_error = 6;
        0
    }
}

/// `WinHttpSetTimeouts(hSession, nResolveTimeout, nConnectTimeout, nSendTimeout, nReceiveTimeout)`.
fn winhttp_set_timeouts(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(is_winhttp_handle(win32, arg(args, 0)))
}

/// `WinHttpGetIEProxyConfigForCurrentUser(pProxyConfig)`: direct access.
fn winhttp_get_ie_proxy_config(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = 87;
        return 0;
    }
    let size = if win32.arch() == nexarch_common::GuestArch::X64 { 32 } else { 16 };
    let _ = win32.memory.write(out, &vec![0u8; size]);
    1
}

/// `WinHttpGetProxyForUrl(hSession, lpcwszUrl, dwFlags, pProxyInfo)`:
/// direct access (`WINHTTP_ACCESS_TYPE_NO_PROXY` = 3), null proxy lists.
fn winhttp_get_proxy_for_url(win32: &mut Win32, args: &[u64]) -> u64 {
    if !is_winhttp_handle(win32, arg(args, 0)) {
        win32.last_error = 12005;
        return 0;
    }
    let out = arg(args, 3);
    if out == 0 {
        win32.last_error = 87;
        return 0;
    }
    // Zero the whole WINHTTP_PROXY_INFO (24 bytes x64 / 12 bytes x86)
    // first: partial zeroing left the high half of lpszProxyBypass
    // holding stale guest bytes.
    let size = if win32.arch() == nexarch_common::GuestArch::X64 { 24 } else { 12 };
    let _ = win32.memory.write(out, &vec![0u8; size]);
    let _ = win32.memory.write_u32(out, 3);
    1
}

/// Register the winhttp exports (idempotent).
pub fn register_winhttp_modules(win32: &mut Win32) {
    if win32.proc_address(WINHTTP_MODULE, "WinHttpOpen").is_some() {
        return;
    }
    let table: &[(&str, crate::api::NativeThunk)] = &[
        ("WinHttpOpen", winhttp_open),
        ("WinHttpConnect", winhttp_connect),
        ("WinHttpOpenRequest", winhttp_open_request),
        ("WinHttpCloseHandle", winhttp_close_handle),
        ("WinHttpSetTimeouts", winhttp_set_timeouts),
        ("WinHttpGetIEProxyConfigForCurrentUser", winhttp_get_ie_proxy_config),
        ("WinHttpGetProxyForUrl", winhttp_get_proxy_for_url),
    ];
    for &(name, thunk) in table {
        let _ = win32.register_native_export(WINHTTP_MODULE, name, thunk);
    }
}
