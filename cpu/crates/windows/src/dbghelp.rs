//! `dbghelp.dll` surface: symbol-engine lifecycle stubs (no symbol store
//! is modelled), PE data-directory lookup, and minimal minidump writing.

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;

pub const DBGHELP_MODULE: &str = "dbghelp.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn sym_initialize(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = 87;
        return 0;
    }
    win32.last_error = 0;
    1
}

fn sym_set_options(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn sym_cleanup(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        win32.last_error = 87;
        return 0;
    }
    1
}

fn sym_set_search_path_w(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `SymGetSearchPathW(hProcess, SearchPath, SearchPathLength)`: empty path.
fn sym_get_search_path_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 1);
    if buffer == 0 {
        win32.last_error = 87;
        return 0;
    }
    let _ = win32.memory.write_u16(buffer, 0);
    1
}

/// `SymFromAddr(hProcess, Address, Displacement, Symbol)`: no symbols are
/// modelled, so this fails the way an unloaded symbol store does.
fn sym_from_addr(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 3);
    if out != 0 {
        let x64 = win32.arch() == GuestArch::X64;
        let header = if x64 { 88 } else { 60 };
        let _ = win32.memory.write(out, &vec![0u8; header]);
        let _ = win32.memory.write_u32(out, header as u32); // SizeOfStruct
        let _ = win32.memory.write_u64(out + if x64 { 56 } else { 36 }, arg(args, 1));
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u64(arg(args, 2), 0);
    }
    win32.last_error = 487; // ERROR_INVALID_ADDRESS-ish (no symbol)
    0
}

/// `SymGetLineFromAddr64`: no line info is modelled.
fn sym_get_line_from_addr64(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 3);
    if out != 0 {
        let x64 = win32.arch() == GuestArch::X64;
        let size = if x64 { 40 } else { 28 };
        let _ = win32.memory.write(out, &vec![0u8; size]);
        let _ = win32.memory.write_u32(out, size as u32);
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u64(arg(args, 2), 0);
    }
    win32.last_error = 487;
    0
}

/// `SymLoadModuleEx`: the module address is echoed back as the load base.
fn sym_load_module_ex(_win32: &mut Win32, args: &[u64]) -> u64 {
    arg(args, 4)
}

/// `SymRegisterFunctionEntryCallback64`: accepted inertly (the callback
/// is never invoked; runtime-function registration lives in the session).
fn sym_register_function_entry_callback64(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `ImageDirectoryEntryToDataEx(BaseAddress, MappedAddress, ImageDirectory,
/// Size, *FoundAddress)`: PE data-directory lookup in guest memory.
fn image_directory_entry_to_data_ex(win32: &mut Win32, args: &[u64]) -> u64 {
    let base = arg(args, 0);
    let directory = arg(args, 2) as u32;
    match win32.pe_data_directory(base, directory) {
        Some((rva, size)) => {
            if arg(args, 3) != 0 {
                let _ = win32.memory.write_u32(arg(args, 3), size);
            }
            base + u64::from(rva)
        }
        None => {
            if arg(args, 3) != 0 {
                let _ = win32.memory.write_u32(arg(args, 3), 0);
            }
            0
        }
    }
}

/// `MiniDumpWriteDump(hProcess, ProcessId, hFile, DumpType, ExceptionParam,
/// UserStreamParam, CallbackParam)`: writes a minimal valid MDMP header
/// (no streams) to the guest file handle.
fn mini_dump_write_dump(win32: &mut Win32, args: &[u64]) -> u64 {
    let file = arg(args, 2);
    if !win32.files.is_open(file) {
        win32.last_error = 6;
        return 0;
    }
    let mut header = Vec::with_capacity(32);
    header.extend_from_slice(b"MDMP");
    header.extend_from_slice(&42899u32.to_le_bytes()); // MINIDUMP_VERSION
    header.extend_from_slice(&0u32.to_le_bytes()); // NumberOfStreams
    header.extend_from_slice(&32u32.to_le_bytes()); // StreamDirectoryRva
    header.extend_from_slice(&0u32.to_le_bytes()); // CheckSum
    header.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    header.extend_from_slice(&0u64.to_le_bytes()); // Flags
    match win32.files.write(file, &header) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

/// `UnDecorateSymbolNameW/A`: naive undecoration (strip `?` leading and
/// `@...` suffix) into the caller's buffer.
fn undecorate_symbol_name(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let src_ptr = arg(args, 0);
    let dst = arg(args, 1);
    let max_output = arg(args, 2) as usize;
    if src_ptr == 0 || dst == 0 || max_output == 0 {
        return 0;
    }
    let text = if wide {
        let mut units = Vec::new();
        for i in 0..4096u64 {
            match win32.memory.read_u16(src_ptr + i * 2) {
                Ok(0) | Err(_) => break,
                Ok(u) => units.push(u),
            }
        }
        String::from_utf16_lossy(&units)
    } else {
        match win32.memory.read_cstring(src_ptr, 4096) {
            Ok(s) => s,
            Err(_) => String::new(),
        }
    };
    let trimmed = text.trim_start_matches('?');
    let name: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let copied = name.chars().count().min(max_output - 1);
    if wide {
        let mut bytes = Vec::new();
        for unit in name.encode_utf16().take(copied).chain(std::iter::once(0)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let _ = win32.memory.write(dst, &bytes);
    } else {
        let text = &name[..name.char_indices().nth(copied).map_or(name.len(), |(i, _)| i)];
        let _ = win32.memory.write(dst, text.as_bytes());
        let _ = win32.memory.write_u8(dst + text.len() as u64, 0);
    }
    copied as u64
}

/// Register the dbghelp exports (idempotent).
pub fn register_dbghelp_modules(win32: &mut Win32) {
    if win32.proc_address(DBGHELP_MODULE, "SymInitialize").is_some() {
        return;
    }
    let table: &[(&str, crate::api::NativeThunk)] = &[
        ("SymInitialize", sym_initialize),
        ("SymSetOptions", sym_set_options),
        ("SymCleanup", sym_cleanup),
        ("SymSetSearchPathW", sym_set_search_path_w),
        ("SymSetSearchPathA", sym_set_search_path_w),
        ("SymGetSearchPathW", sym_get_search_path_w),
        ("SymFromAddr", sym_from_addr),
        ("SymGetLineFromAddr64", sym_get_line_from_addr64),
        ("SymLoadModuleEx", sym_load_module_ex),
        ("SymRegisterFunctionEntryCallback64", sym_register_function_entry_callback64),
        ("UnDecorateSymbolNameW", |w, a| undecorate_symbol_name(w, a, true)),
        ("UnDecorateSymbolNameA", |w, a| undecorate_symbol_name(w, a, false)),
        ("ImageDirectoryEntryToDataEx", image_directory_entry_to_data_ex),
        ("MiniDumpWriteDump", mini_dump_write_dump),
    ];
    for &(name, thunk) in table {
        let _ = win32.register_native_export(DBGHELP_MODULE, name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    #[test]
    fn sym_stubs_and_minidump_header() {
        let mut w = Win32::new();
        let proc = w
            .dispatch("kernel32.dll", "GetCurrentProcess", &[])
            .unwrap_or(0xFFFF_FFFF_FFFF_FFFF);
        assert_eq!(
            w.dispatch(DBGHELP_MODULE, "SymInitialize", &[proc, 0, 1]),
            Some(1)
        );
        assert_eq!(
            w.dispatch(DBGHELP_MODULE, "SymCleanup", &[proc]),
            Some(1)
        );
        assert_eq!(
            w.dispatch(DBGHELP_MODULE, "SymFromAddr", &[proc, 0x1234, 0, 0]),
            Some(0)
        );
        // MiniDumpWriteDump to a sandbox file yields just the MDMP header.
        let host_root =
            std::env::temp_dir().join(format!("nexarch-dbgtest-{}", std::process::id()));
        std::fs::create_dir_all(&host_root).unwrap();
        w.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", &host_root));
        let path = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        w.memory.write(path, b"C:\\dump.dmp\0").unwrap();
        let file = w
            .dispatch(
                "kernel32.dll",
                "CreateFileA",
                &[path, 0x4000_0000, 0, 0, 2, 0x80, 0],
            )
            .unwrap();
        assert_ne!(file, u64::MAX);
        assert_eq!(
            w.dispatch(
                DBGHELP_MODULE,
                "MiniDumpWriteDump",
                &[proc, 1000, file, 0, 0, 0, 0]
            ),
            Some(1)
        );
        let bytes = std::fs::read(host_root.join("dump.dmp")).unwrap();
        assert_eq!(&bytes[..4], b"MDMP");
        assert_eq!(bytes.len(), 32);
        let _ = std::fs::remove_dir_all(&host_root);
    }
}
