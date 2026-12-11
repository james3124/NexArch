//! `dwmapi.dll` window-attribute surface: attributes read back as zero
//! (no DWM composition is modelled) and writes are accepted.

use nexarch_common::GuestMemory;

use crate::api::Win32;

pub const DWMAPI_MODULE: &str = "dwmapi.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// `DwmGetWindowAttribute(hwnd, dwAttribute, pvAttribute, cbAttribute)`.
fn dwm_get_window_attribute(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    let size = arg(args, 3) as usize;
    if out == 0 || size < 4 {
        return 0x8007_0057; // E_INVALIDARG
    }
    let _ = win32.memory.write(out, &vec![0u8; size.min(64)]);
    0 // S_OK
}

/// `DwmSetWindowAttribute(hwnd, dwAttribute, pvAttribute, cbAttribute)`.
fn dwm_set_window_attribute(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 2) == 0 || arg(args, 3) == 0 {
        return 0x8007_0057;
    }
    0
}

/// Register the dwmapi exports (idempotent).
pub fn register_dwmapi_modules(win32: &mut Win32) {
    if win32
        .proc_address(DWMAPI_MODULE, "DwmGetWindowAttribute")
        .is_some()
    {
        return;
    }
    let _ = win32.register_native_export(
        DWMAPI_MODULE,
        "DwmGetWindowAttribute",
        dwm_get_window_attribute,
    );
    let _ = win32.register_native_export(
        DWMAPI_MODULE,
        "DwmSetWindowAttribute",
        dwm_set_window_attribute,
    );
}
