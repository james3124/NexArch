//! `iphlpapi.dll` surface: one modelled loopback adapter, interface
//! index/LUID conversions, and the ICMP echo handle family (echoes time
//! out — no transport is modelled).

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;
use crate::handle::KernelObject;

pub const IPHLPAPI_MODULE: &str = "iphlpapi.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// `GetAdaptersAddresses(Family, Flags, Reserved, AdapterAddresses, SizePointer)`:
/// writes one loopback adapter record (800-byte buffer model).
fn get_adapters_addresses(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 3);
    let size_ptr = arg(args, 4);
    let needed: u32 = 800;
    let capacity = if size_ptr != 0 {
        win32.memory.read_u32(size_ptr).unwrap_or(0)
    } else {
        0
    };
    if buffer == 0 || capacity < needed {
        if size_ptr != 0 {
            let _ = win32.memory.write_u32(size_ptr, needed);
        }
        return 111; // ERROR_BUFFER_OVERFLOW
    }
    let x64 = win32.arch() == GuestArch::X64;
    let _ = win32.memory.write(buffer, &vec![0u8; needed as usize]);
    let _ = win32.memory.write_u32(buffer, needed); // Length
    let name_ptr = match win32.memory.allocate(16, nexarch_common::Protect::ReadWrite) {
        Ok(at) => {
            let _ = win32.memory.write(at, b"lo\0");
            at
        }
        Err(_) => 0,
    };
    if x64 {
        let _ = win32.memory.write_u64(buffer + 16, name_ptr); // AdapterName
        let _ = win32.memory.write_u32(buffer + 8, 0); // Next (low)
        let _ = win32.memory.write_u32(buffer + 100, 24); // IfType = SOFTWARE_LOOPBACK
        let _ = win32.memory.write_u32(buffer + 96, 1); // IfIndex
    } else {
        let _ = win32.memory.write_u32(buffer + 8, name_ptr as u32); // AdapterName
        let _ = win32.memory.write_u32(buffer + 60, 24);
        let _ = win32.memory.write_u32(buffer + 68, 1);
    }
    if size_ptr != 0 {
        let _ = win32.memory.write_u32(size_ptr, needed);
    }
    0 // NO_ERROR
}

/// `ConvertInterfaceIndexToLuid(Index, Luid)`.
fn convert_interface_index_to_luid(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return 87;
    }
    let _ = win32.memory.write_u64(out, arg(args, 0));
    0
}

/// `ConvertInterfaceLuidToNameW(Luid, InterfaceName, NameLength)`.
fn convert_interface_luid_to_name_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 1);
    let capacity = arg(args, 2) as usize;
    if buffer == 0 || capacity < 3 {
        return 111; // ERROR_BUFFER_OVERFLOW
    }
    let _ = win32.memory.write_u16(buffer, u32::from('l') as u16);
    let _ = win32.memory.write_u16(buffer + 2, u32::from('o') as u16);
    let _ = win32.memory.write_u16(buffer + 4, 0);
    0
}

/// `if_indextoname(InterfaceIndex, InterfaceName)` (ANSI buffer).
fn if_indextoname(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 1);
    if buffer == 0 {
        return 0;
    }
    let _ = win32.memory.write(buffer, b"lo\0");
    buffer
}

/// `IcmpCreateFile()`.
fn icmp_create_file(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.handles.insert(KernelObject::File {
        name: "icmp".into(),
    })
}

/// `IcmpCloseHandle(Handle)`.
fn icmp_close_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    match win32.handles.get(handle) {
        Some(KernelObject::File { name }) if name == "icmp" => {
            let _ = win32.handles.close(handle);
            1
        }
        _ => 0,
    }
}

/// `IcmpSendEcho(...)`: no replies are modelled (timeout shape: 0).
fn icmp_send_echo(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// Register the iphlpapi exports (idempotent).
pub fn register_iphlpapi_modules(win32: &mut Win32) {
    if win32
        .proc_address(IPHLPAPI_MODULE, "GetAdaptersAddresses")
        .is_some()
    {
        return;
    }
    let table: &[(&str, crate::api::NativeThunk)] = &[
        ("GetAdaptersAddresses", get_adapters_addresses),
        ("ConvertInterfaceIndexToLuid", convert_interface_index_to_luid),
        ("ConvertInterfaceLuidToNameW", convert_interface_luid_to_name_w),
        ("ConvertInterfaceLuidToNameA", convert_interface_luid_to_name_w),
        ("if_indextoname", if_indextoname),
        ("IcmpCreateFile", icmp_create_file),
        ("IcmpCloseHandle", icmp_close_handle),
        ("IcmpSendEcho", icmp_send_echo),
        ("IcmpSendEcho2", icmp_send_echo),
    ];
    for &(name, thunk) in table {
        let _ = win32.register_native_export(IPHLPAPI_MODULE, name, thunk);
    }
}
