//! `wininet.dll` surface: session/connect/request handles with no
//! transport (sends fail `ERROR_INTERNET_CANNOT_CONNECT`, matching the
//! offline sandbox), plus `InternetCrackUrlA` component splitting.

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;
use crate::handle::KernelObject;

pub const WININET_MODULE: &str = "wininet.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn mint(win32: &mut Win32, kind: &str) -> u64 {
    win32.handles.insert(KernelObject::File {
        name: format!("wininet:{kind}"),
    })
}

fn is_wininet_handle(win32: &Win32, handle: u64) -> bool {
    matches!(
        win32.handles.get(handle),
        Some(KernelObject::File { name }) if name.starts_with("wininet:")
    )
}

/// `InternetOpenA/W(...)`.
fn internet_open(win32: &mut Win32, _args: &[u64]) -> u64 {
    mint(win32, "session")
}

/// `InternetConnectA(hInternetSession, lpszServerName, nServerPort, ...)`.
fn internet_connect(win32: &mut Win32, args: &[u64]) -> u64 {
    if is_wininet_handle(win32, arg(args, 0)) {
        mint(win32, "connect")
    } else {
        win32.last_error = 12005; // ERROR_INTERNET_INVALID_URL-ish invalid handle
        0
    }
}

/// `HttpOpenRequestA(hConnect, lpszVerb, lpszObjectName, ...)`.
fn http_open_request(win32: &mut Win32, args: &[u64]) -> u64 {
    if is_wininet_handle(win32, arg(args, 0)) {
        mint(win32, "request")
    } else {
        win32.last_error = 12005;
        0
    }
}

/// `HttpSendRequestA`: no transport is modelled.
fn http_send_request(win32: &mut Win32, args: &[u64]) -> u64 {
    if is_wininet_handle(win32, arg(args, 0)) {
        win32.last_error = 12029; // ERROR_INTERNET_CANNOT_CONNECT
    } else {
        win32.last_error = 6;
    }
    0
}

/// `HttpQueryInfoA(hRequest, dwInfoLevel, lpvBuffer, lpdwBufferLength, lpdwIndex)`.
fn http_query_info(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), 0);
    }
    if is_wininet_handle(win32, arg(args, 0)) {
        win32.last_error = 12152; // ERROR_HTTP_HEADER_NOT_FOUND
    } else {
        win32.last_error = 6;
    }
    0
}

/// `InternetCloseHandle(hInternet)`.
fn internet_close_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if is_wininet_handle(win32, handle) {
        let _ = win32.handles.close(handle);
        1
    } else {
        win32.last_error = 6;
        0
    }
}

/// `InternetCrackUrlA(lpszUrl, dwURLLength, dwFlags, lpUC)` (and wide):
/// fills the `URL_COMPONENTS` offsets/lengths into the caller string.
fn internet_crack_url(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let url_ptr = arg(args, 0);
    let url_len_arg = arg(args, 1);
    let components = arg(args, 3);
    if url_ptr == 0 || components == 0 {
        win32.last_error = 87;
        return 0;
    }
    let url = if wide {
        let mut units = Vec::new();
        let limit = if url_len_arg == 0 { 4096 } else { url_len_arg as usize };
        for i in 0..limit {
            match win32.memory.read_u16(url_ptr + i as u64 * 2) {
                Ok(0) | Err(_) => break,
                Ok(u) => units.push(u),
            }
        }
        String::from_utf16_lossy(&units)
    } else {
        match win32.memory.read_cstring(url_ptr, 4096) {
            Ok(s) => {
                if url_len_arg != 0 {
                    s.chars().take(url_len_arg as usize).collect()
                } else {
                    s
                }
            }
            Err(_) => String::new(),
        }
    };
    let (scheme, scheme_at) = match url.find(':') {
        Some(at) if url[at + 1..].starts_with("//") => (url[..at].to_owned(), 0usize),
        Some(at) => (url[..at].to_owned(), 0usize),
        None => (String::new(), 0usize),
    };
    let after_scheme = scheme_at + scheme.len() + if scheme.is_empty() { 0 } else { 1 };
    let has_authority = url[after_scheme..].starts_with("//");
    let auth_start = after_scheme + if has_authority { 2 } else { 0 };
    let auth_end = url[auth_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| auth_start + i);
    let authority = &url[auth_start..auth_end];
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    let (host, port_len) = match hostport.rfind(':') {
        Some(at)
            if !hostport[at + 1..].is_empty()
                && hostport[at + 1..].chars().all(|c| c.is_ascii_digit()) =>
        {
            (&hostport[..at], hostport.len() - at)
        }
        _ => (hostport, 0usize),
    };
    let _ = port_len;
    let host_at = auth_start + (authority.len() - hostport.len()) + (hostport.len() - host.len());
    let (user_at, user_len, pass_at, pass_len) = match userinfo {
        Some(info) => match info.find(':') {
            Some(at) => (auth_start, at, auth_start + at + 1, info.len() - at - 1),
            None => (auth_start, info.len(), auth_start + info.len(), 0),
        },
        None => (0, 0, 0, 0),
    };
    let path_at = auth_end;
    let extra_at = url[path_at..]
        .find(['?', '#'])
        .map_or(url.len(), |i| path_at + i);
    let path_len = extra_at - path_at;
    let extra_len = url.len() - extra_at;
    let port: u16 = hostport
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    let x64 = win32.arch() == GuestArch::X64;
    let put = |win32: &mut Win32, at: u64, value: u64| {
        let _ = if x64 {
            win32.memory.write_u64(at, value)
        } else {
            win32.memory.write_u32(at, value as u32)
        };
    };
    let put32 = |win32: &mut Win32, at: u64, value: u32| {
        let _ = win32.memory.write_u32(at, value);
    };
    let (scheme_off, scheme_len_at, host_off, host_len_at, port_at, user_off, user_len_at, pass_off, pass_len_at, path_off, path_len_at, extra_off, extra_len_at) =
        if x64 {
            (
                8u64, 16u64, 24u64, 32u64, 36u64, 40u64, 48u64, 56u64, 64u64, 72u64, 80u64, 88u64,
                96u64,
            )
        } else {
            (
                4u64, 8u64, 12u64, 16u64, 20u64, 24u64, 28u64, 32u64, 36u64, 40u64, 44u64, 48u64,
                52u64,
            )
        };
    put32(win32, components + 4, scheme.len() as u32);
    put(win32, components + scheme_off, url_ptr + scheme_at as u64);
    put(win32, components + host_off, url_ptr + host_at as u64);
    put32(win32, components + host_len_at, host.len() as u32);
    let _ = win32.memory.write_u16(components + port_at, port);
    put(win32, components + user_off, url_ptr + user_at as u64);
    put32(win32, components + user_len_at, user_len as u32);
    put(win32, components + pass_off, url_ptr + pass_at as u64);
    put32(win32, components + pass_len_at, pass_len as u32);
    put(win32, components + path_off, url_ptr + path_at as u64);
    put32(win32, components + path_len_at, path_len as u32);
    put(win32, components + extra_off, url_ptr + extra_at as u64);
    put32(win32, components + extra_len_at, extra_len as u32);
    1
}

/// Register the wininet exports (idempotent).
pub fn register_wininet_modules(win32: &mut Win32) {
    if win32.proc_address(WININET_MODULE, "InternetOpenA").is_some() {
        return;
    }
    let table: &[(&str, crate::api::NativeThunk)] = &[
        ("InternetOpenA", internet_open),
        ("InternetOpenW", internet_open),
        ("InternetConnectA", internet_connect),
        ("InternetConnectW", internet_connect),
        ("HttpOpenRequestA", http_open_request),
        ("HttpOpenRequestW", http_open_request),
        ("HttpSendRequestA", http_send_request),
        ("HttpSendRequestW", http_send_request),
        ("HttpQueryInfoA", http_query_info),
        ("HttpQueryInfoW", http_query_info),
        ("InternetCloseHandle", internet_close_handle),
        ("InternetCrackUrlA", |w, a| internet_crack_url(w, a, false)),
        ("InternetCrackUrlW", |w, a| internet_crack_url(w, a, true)),
    ];
    for &(name, thunk) in table {
        let _ = win32.register_native_export(WININET_MODULE, name, thunk);
    }
}
