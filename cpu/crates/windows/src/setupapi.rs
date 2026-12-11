//! SetupAPI (`setupapi.dll`) device-enumeration surface.
//!
//! The reference games use SetupAPI only to enumerate HID devices for SDL's
//! HIDAPI/joystick backend. NexArch models no Plug-and-Play device tree, so
//! the honest answer is an **empty device set**:
//!
//! * `SetupDiGetClassDevsA/W` returns a valid device-information-set handle
//!   (never a fabricated device);
//! * every enumeration call fails on its first request with
//!   `ERROR_NO_MORE_ITEMS`, exactly like an exhausted enumeration on Windows,
//!   so callers that loop until that code (SDL/hidapi does) terminate
//!   cleanly;
//! * `SetupDiDestroyDeviceInfoList` closes the set and returns `TRUE`.
//!
//! Error codes follow the documented Win32 contract: invalid arguments get
//! `ERROR_INVALID_PARAMETER`, foreign handles `ERROR_INVALID_HANDLE`, badly
//! sized structures `ERROR_INVALID_USER_BUFFER`, and enumeration exhaustion
//! `ERROR_NO_MORE_ITEMS`.
//!
//! Pointer-sized structures are handled for both guest widths: the caller's
//! `cbSize` is validated against the x86 or x64 layout of
//! `SP_DEVINFO_DATA`/`SP_DEVICE_INTERFACE_DATA` (they differ only by the
//! trailing `ULONG_PTR Reserved`).

use std::sync::atomic::{AtomicU64, Ordering};

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::{NativeThunk, Win32};

/// `ERROR_INVALID_HANDLE`.
const ERROR_INVALID_HANDLE: u32 = 6;
/// `ERROR_NOT_ENOUGH_MEMORY`.
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
/// `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_NO_MORE_ITEMS`.
const ERROR_NO_MORE_ITEMS: u32 = 259;
/// `ERROR_INVALID_USER_BUFFER`.
const ERROR_INVALID_USER_BUFFER: u32 = 0x6F8;

/// `DIGCF_ALLCLASSES`.
const DIGCF_ALLCLASSES: u32 = 0x0000_0004;

/// Base value of the pseudo `HDEVINFO` handles.
const SET_HANDLE_BASE: u64 = 0x0000_0D00;
/// Maximum simultaneously open device-information sets.
const MAX_SETS: u32 = 32;

/// Bit `n` is set while pseudo handle `SET_HANDLE_BASE + n + 1` is open.
/// Device-information-set handles are process-wide on Windows, so a
/// process-wide registry is the faithful model.
static OPEN_SETS: AtomicU64 = AtomicU64::new(0);

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn invalid_handle(arch: GuestArch) -> u64 {
    match arch {
        GuestArch::X64 => u64::MAX,
        GuestArch::X86 => u64::from(u32::MAX),
    }
}

fn alloc_set() -> Option<u64> {
    let mut mask = OPEN_SETS.load(Ordering::Relaxed);
    loop {
        let free = (!mask).trailing_zeros();
        if free >= MAX_SETS {
            return None;
        }
        let bit = 1u64 << free;
        match OPEN_SETS.compare_exchange_weak(
            mask,
            mask | bit,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Some(SET_HANDLE_BASE + u64::from(free) + 1),
            Err(current) => mask = current,
        }
    }
}

fn is_open(handle: u64) -> bool {
    if handle <= SET_HANDLE_BASE {
        return false;
    }
    let index = handle - SET_HANDLE_BASE - 1;
    index < u64::from(MAX_SETS) && OPEN_SETS.load(Ordering::Relaxed) & (1u64 << index) != 0
}

fn close_set(handle: u64) -> bool {
    if handle <= SET_HANDLE_BASE {
        return false;
    }
    let index = handle - SET_HANDLE_BASE - 1;
    if index >= u64::from(MAX_SETS) {
        return false;
    }
    let bit = 1u64 << index;
    OPEN_SETS.fetch_and(!bit, Ordering::Relaxed) & bit != 0
}

/// `sizeof(SP_DEVINFO_DATA)`: `cbSize`(4) + `GUID`(16) + `DevInst`(4) +
/// `Reserved`(pointer).
fn devinfo_data_size(arch: GuestArch) -> u32 {
    match arch {
        GuestArch::X64 => 32,
        GuestArch::X86 => 28,
    }
}

/// `sizeof(SP_DEVICE_INTERFACE_DATA)`: `cbSize`(4) + `GUID`(16) +
/// `Flags`(4) + `Reserved`(pointer).
fn interface_data_size(arch: GuestArch) -> u32 {
    match arch {
        GuestArch::X64 => 32,
        GuestArch::X86 => 28,
    }
}

fn read_guid(win32: &Win32, ptr: u64) -> bool {
    if ptr == 0 {
        return false;
    }
    let mut guid = [0u8; 16];
    win32.memory.read(ptr, &mut guid).is_ok()
}

fn setup_di_get_class_devs(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let class_guid = arg(args, 0);
    let enumerator = arg(args, 1);
    let flags = arg(args, 3) as u32;
    const KNOWN_FLAGS: u32 = 0x1F; // DIGCF_DEFAULT/PRESENT/ALLCLASSES/PROFILE/DEVICEINTERFACE
    if flags & !KNOWN_FLAGS != 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return invalid_handle(win32.arch());
    }
    if class_guid == 0 && flags & DIGCF_ALLCLASSES == 0 {
        // Windows requires a class GUID unless all classes are requested.
        win32.last_error = ERROR_INVALID_PARAMETER;
        return invalid_handle(win32.arch());
    }
    if class_guid != 0 && !read_guid(win32, class_guid) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return invalid_handle(win32.arch());
    }
    if enumerator != 0 {
        // An enumerator name is accepted (it would simply match no device
        // in an empty tree), but a bad pointer is still an argument error.
        let name = if wide {
            read_wide_string(win32, enumerator)
        } else {
            read_ansi_string(win32, enumerator)
        };
        if name.is_none() {
            win32.last_error = ERROR_INVALID_PARAMETER;
            return invalid_handle(win32.arch());
        }
    }
    let Some(handle) = alloc_set() else {
        win32.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return invalid_handle(win32.arch());
    };
    win32.last_error = 0;
    handle
}

fn setup_di_get_class_devs_w(win32: &mut Win32, args: &[u64]) -> u64 {
    setup_di_get_class_devs(win32, args, true)
}

fn setup_di_get_class_devs_a(win32: &mut Win32, args: &[u64]) -> u64 {
    setup_di_get_class_devs(win32, args, false)
}

fn setup_di_enum_device_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let set = arg(args, 0);
    let data = arg(args, 2);
    if !is_open(set) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if data == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let declared = win32.memory.read_u32(data).unwrap_or(0);
    if declared != devinfo_data_size(win32.arch()) {
        win32.last_error = ERROR_INVALID_USER_BUFFER;
        return 0;
    }
    // The device set is empty: the first (and every) index is exhausted.
    win32.last_error = ERROR_NO_MORE_ITEMS;
    0
}

fn setup_di_enum_device_interfaces(win32: &mut Win32, args: &[u64]) -> u64 {
    let set = arg(args, 0);
    let interface_guid = arg(args, 2);
    let data = arg(args, 4);
    if !is_open(set) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if data == 0 || interface_guid == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    if !read_guid(win32, interface_guid) {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    let declared = win32.memory.read_u32(data).unwrap_or(0);
    if declared != interface_data_size(win32.arch()) {
        win32.last_error = ERROR_INVALID_USER_BUFFER;
        return 0;
    }
    // Argument 1 (`DeviceInfoData`) may be NULL to enumerate every interface;
    // either way an empty set has none.
    win32.last_error = ERROR_NO_MORE_ITEMS;
    0
}

fn setup_di_get_device_registry_property(win32: &mut Win32, args: &[u64]) -> u64 {
    let set = arg(args, 0);
    let device_info = arg(args, 1);
    let property_type = arg(args, 3);
    let required = arg(args, 6);
    if !is_open(set) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if device_info == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    // No element of this set can ever exist, so the element handle is not
    // one this set issued.
    if property_type != 0 {
        let _ = win32.memory.write_u32(property_type, 0);
    }
    if required != 0 {
        let _ = win32.memory.write_u32(required, 0);
    }
    win32.last_error = ERROR_INVALID_HANDLE;
    0
}

fn setup_di_get_device_interface_detail(win32: &mut Win32, args: &[u64]) -> u64 {
    let set = arg(args, 0);
    let interface_data = arg(args, 1);
    let required = arg(args, 4);
    if !is_open(set) {
        win32.last_error = ERROR_INVALID_HANDLE;
        return 0;
    }
    if interface_data == 0 {
        win32.last_error = ERROR_INVALID_PARAMETER;
        return 0;
    }
    if required != 0 {
        let _ = win32.memory.write_u32(required, 0);
    }
    win32.last_error = ERROR_NO_MORE_ITEMS;
    0
}

fn setup_di_destroy_device_info_list(win32: &mut Win32, args: &[u64]) -> u64 {
    if close_set(arg(args, 0)) {
        win32.last_error = 0;
        1
    } else {
        win32.last_error = ERROR_INVALID_HANDLE;
        0
    }
}

fn read_wide_string(win32: &Win32, address: u64) -> Option<String> {
    let mut units = Vec::new();
    for index in 0..32_768u64 {
        let unit = win32.memory.read_u16(address + index * 2).ok()?;
        if unit == 0 {
            return Some(String::from_utf16_lossy(&units));
        }
        units.push(unit);
    }
    Some(String::from_utf16_lossy(&units))
}

fn read_ansi_string(win32: &Win32, address: u64) -> Option<String> {
    let mut bytes = Vec::new();
    for index in 0..32_768u64 {
        let byte = win32.memory.read_u8(address + index).ok()?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    Some(bytes.iter().map(|b| char::from(*b)).collect())
}

/// Register the `setupapi.dll` exports used by the reference games (both the
/// `A` and `W` spellings of every entry point).
pub fn register_setupapi_modules(win32: &mut Win32) {
    const SETUPAPI: &str = "setupapi.dll";
    let exports: &[(&str, NativeThunk)] = &[
        ("SetupDiGetClassDevsW", setup_di_get_class_devs_w),
        ("SetupDiGetClassDevsA", setup_di_get_class_devs_a),
        ("SetupDiEnumDeviceInfo", setup_di_enum_device_info),
        (
            "SetupDiEnumDeviceInterfaces",
            setup_di_enum_device_interfaces,
        ),
        (
            "SetupDiGetDeviceRegistryPropertyW",
            setup_di_get_device_registry_property,
        ),
        (
            "SetupDiGetDeviceRegistryPropertyA",
            setup_di_get_device_registry_property,
        ),
        (
            "SetupDiGetDeviceInterfaceDetailW",
            setup_di_get_device_interface_detail,
        ),
        (
            "SetupDiGetDeviceInterfaceDetailA",
            setup_di_get_device_interface_detail,
        ),
        (
            "SetupDiDestroyDeviceInfoList",
            setup_di_destroy_device_info_list,
        ),
    ];
    for &(name, thunk) in exports {
        let _ = win32.register_native_export(SETUPAPI, name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32.memory.reserve(SCRATCH, 0x4000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x4000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    #[test]
    fn class_devs_requires_a_guid_or_all_classes() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(
            win32.dispatch("setupapi.dll", "SetupDiGetClassDevsA", &[0, 0, 0, 0]),
            Some(u64::MAX)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn empty_device_set_terminates_enumeration() {
        let mut win32 = setup(GuestArch::X64);
        let handle = win32
            .dispatch(
                "setupapi.dll",
                "SetupDiGetClassDevsW",
                &[0, 0, 0, u64::from(DIGCF_ALLCLASSES)],
            )
            .unwrap();
        assert_ne!(handle, u64::MAX);
        assert_ne!(handle, 0);
        // SP_DEVINFO_DATA, x64 layout.
        win32.memory.write_u32(SCRATCH, 32).unwrap();
        assert_eq!(
            win32.dispatch(
                "setupapi.dll",
                "SetupDiEnumDeviceInfo",
                &[handle, 0, SCRATCH]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_NO_MORE_ITEMS);
        // SP_DEVICE_INTERFACE_DATA, x64 layout.
        win32.memory.write_u32(SCRATCH + 0x100, 32).unwrap();
        assert_eq!(
            win32.dispatch(
                "setupapi.dll",
                "SetupDiEnumDeviceInterfaces",
                &[handle, 0, SCRATCH + 0x200, 0, SCRATCH + 0x100]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_NO_MORE_ITEMS);
        // Detail query for an interface that can never be enumerated.
        assert_eq!(
            win32.dispatch(
                "setupapi.dll",
                "SetupDiGetDeviceInterfaceDetailA",
                &[handle, SCRATCH + 0x100, 0, 0, SCRATCH + 0x300, 0]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_NO_MORE_ITEMS);
        assert_eq!(win32.memory.read_u32(SCRATCH + 0x300).unwrap(), 0);
        // Destroy succeeds once, then the handle is gone.
        assert_eq!(
            win32.dispatch("setupapi.dll", "SetupDiDestroyDeviceInfoList", &[handle]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("setupapi.dll", "SetupDiDestroyDeviceInfoList", &[handle]),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn set_handles_are_distinct_and_fit_the_guest_width() {
        let mut win32 = setup(GuestArch::X86);
        let first = win32
            .dispatch(
                "setupapi.dll",
                "SetupDiGetClassDevsA",
                &[0, 0, 0, u64::from(DIGCF_ALLCLASSES)],
            )
            .unwrap();
        let second = win32
            .dispatch(
                "setupapi.dll",
                "SetupDiGetClassDevsA",
                &[0, 0, 0, u64::from(DIGCF_ALLCLASSES)],
            )
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(first >> 32, 0);
        assert_eq!(second >> 32, 0);
        assert_eq!(
            win32.dispatch("setupapi.dll", "SetupDiDestroyDeviceInfoList", &[first]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("setupapi.dll", "SetupDiDestroyDeviceInfoList", &[second]),
            Some(1)
        );
        // x86 INVALID_HANDLE_VALUE is 0xFFFF_FFFF.
        assert_eq!(
            win32.dispatch("setupapi.dll", "SetupDiGetClassDevsA", &[0, 0, 0, 0]),
            Some(u64::from(u32::MAX))
        );
    }

    #[test]
    fn registry_property_reports_invalid_element() {
        let mut win32 = setup(GuestArch::X64);
        let handle = win32
            .dispatch(
                "setupapi.dll",
                "SetupDiGetClassDevsW",
                &[0, 0, 0, u64::from(DIGCF_ALLCLASSES)],
            )
            .unwrap();
        win32.memory.write_u32(SCRATCH, 32).unwrap();
        assert_eq!(
            win32.dispatch(
                "setupapi.dll",
                "SetupDiGetDeviceRegistryPropertyW",
                &[handle, SCRATCH, 0, SCRATCH + 0x40, SCRATCH + 0x80, 256, SCRATCH + 0x140]
            ),
            Some(0)
        );
        assert_eq!(win32.last_error, ERROR_INVALID_HANDLE);
        assert_eq!(win32.memory.read_u32(SCRATCH + 0x40).unwrap(), 0);
        assert_eq!(win32.memory.read_u32(SCRATCH + 0x140).unwrap(), 0);
        let _ = win32.dispatch("setupapi.dll", "SetupDiDestroyDeviceInfoList", &[handle]);
    }
}
