//! Small RPC/runtime service exports: `rpcrt4` UUID generation, `urlmon`
//! security-manager creation, `normaliz` IDN passthrough, `mscoree` CLR
//! entry stub, and the delay-loaded DXCore adapter factory probe.

use nexarch_common::GuestMemory;

use crate::api::Win32;

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// `UuidCreate(UUID *Uuid)` (rpcrt4): version-4 style GUID from the clock,
/// the LUID counter and the process id. Returns RPC_S_OK (0).
fn uuid_create(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = 87;
        return 87;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = win32.next_luid;
    win32.next_luid = counter.wrapping_add(1);
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&(nanos as u32).to_le_bytes());
    bytes[4..6].copy_from_slice(&(((nanos >> 32) & 0xffff) as u16).to_le_bytes());
    bytes[6..8].copy_from_slice(&(((nanos >> 48) & 0x0fff | 0x4000) as u16).to_le_bytes());
    bytes[8] = 0x80 | ((counter >> 8) as u8 & 0x3f);
    bytes[9] = counter as u8;
    bytes[10..14].copy_from_slice(&win32.process_id.to_le_bytes());
    bytes[14..16].copy_from_slice(&(counter as u16).to_le_bytes());
    let _ = win32.memory.write(out, &bytes);
    0
}

/// `CoInternetCreateSecurityManager(pServiceManager, dwFlags)` (urlmon):
/// no URLMON security manager is modelled.
fn co_internet_create_security_manager(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) != 0 {
        let _ = if win32.arch() == nexarch_common::GuestArch::X64 {
            win32.memory.write_u64(arg(args, 0), 0)
        } else {
            win32.memory.write_u32(arg(args, 0), 0)
        };
    }
    0x8000_4001 // E_NOTIMPL
}

/// `IdnToAscii(dwFlags, lpUnicode, cchUnicode, lpASCII, cchASCII)` (normaliz):
/// ASCII passthrough (punycode conversion is not modelled; non-ASCII code
/// points are copied as-is, which only round-trips for ASCII input).
fn idn_to_ascii(win32: &mut Win32, args: &[u64]) -> u64 {
    let src = arg(args, 1);
    let src_len = arg(args, 2) as i32;
    let dst = arg(args, 3);
    let dst_len = arg(args, 4) as u64;
    if src == 0 || dst == 0 || dst_len == 0 {
        win32.last_error = 87;
        return 0;
    }
    let limit = if src_len < 0 { 4096u64 } else { u64::from(src_len as u32) };
    let mut units = Vec::new();
    for i in 0..limit {
        match win32.memory.read_u16(src + i * 2) {
            Ok(0) | Err(_) => break,
            Ok(unit) => units.push(unit),
        }
    }
    let text = String::from_utf16_lossy(&units);
    let needed = text.len() as u64 + 1;
    if needed > dst_len {
        win32.last_error = 8; // ERROR_INVALID_DATA-ish (buffer too small)
        return 0;
    }
    let _ = win32.memory.write(dst, text.as_bytes());
    let _ = win32.memory.write_u8(dst + text.len() as u64, 0);
    1
}

/// `_CorDllMain` (mscoree): the CLR host is guest code; report success.
fn cor_dll_main(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `DXCoreCreateAdapterFactory` (delay-loaded ext-ms-win-dxcore): no DXCore
/// adapter factory is modelled; fail honestly.
fn dxcore_create_adapter_factory(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0x8000_4005 // E_FAIL
}

/// `IsApiSetImplemented(contract)` (apiquery): the api-set contracts this
/// host dispatches are implemented; report true for any non-null name.
fn is_api_set_implemented(_win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(arg(args, 0) != 0)
}

/// `QuirkIsEnabled(quirkName, pfEnabled, pdwEnabledSize)` (quirks):
/// no quirks are enabled in the model.
fn quirk_is_enabled(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 1) != 0 {
        let _ = win32.memory.write_u32(arg(args, 1), 0);
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u32(arg(args, 2), 4);
    }
    0
}

fn wer_handle(win32: &mut Win32, kind: &str) -> u64 {
    win32.handles.insert(crate::handle::KernelObject::File {
        name: format!("wer:{kind}"),
    })
}

fn is_wer_handle(win32: &Win32, handle: u64) -> bool {
    matches!(
        win32.handles.get(handle),
        Some(crate::handle::KernelObject::File { name }) if name.starts_with("wer:")
    )
}

/// `WerRegisterCustomMetadata(name, value, count)` (WER): accepted inertly.
fn wer_register_custom_metadata(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 || arg(args, 1) == 0 {
        return 0x8007_0057;
    }
    0
}

/// `WerUnregisterCustomMetadata(name)` (WER).
fn wer_unregister_custom_metadata(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        return 0x8007_0057;
    }
    0
}

/// `WerReportCreate(reportName, eventType, &reportHandle)` (WER).
fn wer_report_create(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out == 0 {
        return 0x8007_0057;
    }
    let handle = wer_handle(win32, "report");
    let _ = if win32.arch() == nexarch_common::GuestArch::X64 {
        win32.memory.write_u64(out, handle)
    } else {
        win32.memory.write_u32(out, handle as u32)
    };
    0
}

/// `WerReportAddDump(reportHandle, fileHandle, dumpType, &error)` (WER).
fn wer_report_add_dump(win32: &mut Win32, args: &[u64]) -> u64 {
    if !is_wer_handle(win32, arg(args, 0)) {
        return 0x8007_0057;
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), 0);
    }
    0
}

/// `WerReportSetParameter(reportHandle, index, name, value)` (WER).
fn wer_report_set_parameter(win32: &mut Win32, args: &[u64]) -> u64 {
    if is_wer_handle(win32, arg(args, 0)) {
        0
    } else {
        0x8007_0057
    }
}

/// `WerReportSubmit(reportHandle, eventType, submitFlags, &result)` (WER).
fn wer_report_submit(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), 0);
    }
    if is_wer_handle(win32, arg(args, 0)) {
        0
    } else {
        0x8007_0057
    }
}

/// `WerReportCloseHandle(reportHandle)` (WER).
fn wer_report_close_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if is_wer_handle(win32, handle) {
        let _ = win32.handles.close(handle);
        1
    } else {
        0
    }
}

/// Register the misc service modules (idempotent).
pub fn register_miscsvc_modules(win32: &mut Win32) {
    if win32.proc_address("rpcrt4.dll", "UuidCreate").is_some() {
        return;
    }
    let _ = win32.register_native_export("rpcrt4.dll", "UuidCreate", uuid_create);
    let _ = win32.register_native_export(
        "rpcrt4.dll",
        "UuidCreateSequential",
        uuid_create,
    );
    let _ = win32.register_native_export(
        "urlmon.dll",
        "CoInternetCreateSecurityManager",
        co_internet_create_security_manager,
    );
    let _ = win32.register_native_export("normaliz.dll", "IdnToAscii", idn_to_ascii);
    let _ = win32.register_native_export("mscoree.dll", "_CorDllMain", cor_dll_main);
    let _ = win32.register_native_export(
        "ext-ms-win-dxcore-l1-1-0.dll",
        "DXCoreCreateAdapterFactory",
        dxcore_create_adapter_factory,
    );
    let _ = win32.register_native_export(
        "api-ms-win-core-apiquery-l2-1-0.dll",
        "IsApiSetImplemented",
        is_api_set_implemented,
    );
    let _ = win32.register_native_export(
        "api-ms-win-core-quirks-l1-1-0.dll",
        "QuirkIsEnabled",
        quirk_is_enabled,
    );
    for module in [
        "api-ms-win-core-windowserrorreporting-l1-1-1.dll",
        "ext-ms-win-wer-reporting-l1-1-0.dll",
    ] {
        let _ = win32.register_native_export(
            module,
            "WerRegisterCustomMetadata",
            wer_register_custom_metadata,
        );
        let _ = win32.register_native_export(
            module,
            "WerUnregisterCustomMetadata",
            wer_unregister_custom_metadata,
        );
        let _ = win32.register_native_export(module, "WerReportCreate", wer_report_create);
        let _ = win32.register_native_export(module, "WerReportAddDump", wer_report_add_dump);
        let _ = win32.register_native_export(
            module,
            "WerReportSetParameter",
            wer_report_set_parameter,
        );
        let _ = win32.register_native_export(module, "WerReportSubmit", wer_report_submit);
        let _ = win32.register_native_export(
            module,
            "WerReportCloseHandle",
            wer_report_close_handle,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    #[test]
    fn uuid_create_and_idn_passthrough() {
        let mut w = Win32::new();
        let uuid = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        assert_eq!(w.dispatch("rpcrt4.dll", "UuidCreate", &[uuid]), Some(0));
        // Version nibble 4 in byte 7 (big-endian field layout: byte 7 high nibble).
        let b7 = w.memory.read_u8(uuid + 7).unwrap();
        assert_eq!(b7 >> 4, 4);
        let b8 = w.memory.read_u8(uuid + 8).unwrap();
        assert_eq!(b8 & 0xC0, 0x80);
        // IdnToAscii copies ASCII input.
        let src = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        for (i, unit) in "example.com".encode_utf16().chain(std::iter::once(0)).enumerate() {
            w.memory.write_u16(src + i as u64 * 2, unit).unwrap();
        }
        let dst = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch("normaliz.dll", "IdnToAscii", &[0, src, u64::MAX, dst, 32]),
            Some(1)
        );
        let mut got = [0u8; 11];
        w.memory.read(dst, &mut got).unwrap();
        assert_eq!(&got, b"example.com");
    }
}
