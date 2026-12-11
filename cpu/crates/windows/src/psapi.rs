//! `psapi.dll` aliases: the K32 implementations in `k32extra` serve the
//! psapi names by delegation.

use crate::api::Win32;

pub const PSAPI_MODULE: &str = "psapi.dll";

fn delegate(name: &'static str) -> crate::api::NativeThunk {
    let thunk: crate::api::NativeThunk = match name {
        "GetModuleFileNameExW" => |win32: &mut Win32, args: &[u64]| {
            win32
                .dispatch("kernel32.dll", "K32GetModuleFileNameExW", args)
                .unwrap_or(0)
        },
        _ => |win32: &mut Win32, args: &[u64]| {
            win32
                .dispatch("kernel32.dll", "K32GetProcessMemoryInfo", args)
                .unwrap_or(0)
        },
    };
    thunk
}

/// Register the psapi aliases (idempotent).
pub fn register_psapi_modules(win32: &mut Win32) {
    if win32
        .proc_address(PSAPI_MODULE, "GetModuleFileNameExW")
        .is_some()
    {
        return;
    }
    let _ = win32.register_native_export(
        PSAPI_MODULE,
        "GetModuleFileNameExW",
        delegate("GetModuleFileNameExW"),
    );
    let _ = win32.register_native_export(
        PSAPI_MODULE,
        "GetModuleFileNameExA",
        delegate("GetModuleFileNameExW"),
    );
    let _ = win32.register_native_export(
        PSAPI_MODULE,
        "GetProcessMemoryInfo",
        delegate("GetProcessMemoryInfo"),
    );
}
