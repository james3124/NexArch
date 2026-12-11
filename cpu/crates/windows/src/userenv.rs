//! `userenv.dll` profile/environment-block surface.

use nexarch_common::GuestMemory;

use crate::api::Win32;

pub const USERENV_MODULE: &str = "userenv.dll";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// `GetUserProfileDirectoryW(hToken, lpBuffer, lpdwSize)`.
fn get_user_profile_directory_w(win32: &mut Win32, args: &[u64]) -> u64 {
    let buffer = arg(args, 1);
    let size_ptr = arg(args, 2);
    let text = "C:\\Users\\user";
    let needed = text.encode_utf16().count() as u64 + 1;
    let capacity = if size_ptr != 0 {
        u64::from(win32.memory.read_u32(size_ptr).unwrap_or(0))
    } else {
        0
    };
    if size_ptr != 0 {
        let _ = win32.memory.write_u32(size_ptr, needed as u32);
    }
    if buffer == 0 || capacity < needed {
        win32.last_error = 122;
        return 0;
    }
    let mut bytes = Vec::new();
    for unit in text.encode_utf16().chain(std::iter::once(0)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let _ = win32.memory.write(buffer, &bytes);
    win32.last_error = 0;
    1
}

/// `CreateEnvironmentBlock(lpEnvironment, hToken, bInherit)`.
fn create_environment_block(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 0);
    if out == 0 {
        win32.last_error = 87;
        return 0;
    }
    let block = crate::crtextra::build_environment_block_pub(win32, false);
    if block == 0 {
        win32.last_error = 8;
        return 0;
    }
    let _ = if win32.arch() == nexarch_common::GuestArch::X64 {
        win32.memory.write_u64(out, block)
    } else {
        win32.memory.write_u32(out, block as u32)
    };
    1
}

/// `DestroyEnvironmentBlock(lpEnvironment)`.
fn destroy_environment_block(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// Register the userenv exports (idempotent).
pub fn register_userenv_modules(win32: &mut Win32) {
    if win32
        .proc_address(USERENV_MODULE, "GetUserProfileDirectoryW")
        .is_some()
    {
        return;
    }
    let table: &[(&str, crate::api::NativeThunk)] = &[
        ("GetUserProfileDirectoryW", get_user_profile_directory_w),
        ("GetUserProfileDirectoryA", get_user_profile_directory_w),
        ("CreateEnvironmentBlock", create_environment_block),
        ("DestroyEnvironmentBlock", destroy_environment_block),
    ];
    for &(name, thunk) in table {
        let _ = win32.register_native_export(USERENV_MODULE, name, thunk);
    }
}
