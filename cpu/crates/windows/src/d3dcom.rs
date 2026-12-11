//! Shared helpers for the guest-facing Direct3D COM surfaces
//! ([`crate::d3d9`], [`crate::d3d12`]).
//!
//! COM objects live in guest memory: the object is a guest pointer to a
//! guest vtable, and every vtable slot holds the address of a registered
//! native export thunk. Pointer-sized slots follow the guest architecture
//! ([`GuestArch::X64`] = 8-byte entries, [`GuestArch::X86`] = 4-byte
//! entries).
//!
//! # x86 `thiscall`
//!
//! On x86 COM methods are `thiscall`: the interface pointer arrives in
//! `ECX`, not on the stack. The session copies `ECX` into the owning module
//! state before dispatch ([`Win32::set_x86_com_this`] is implemented per
//! module), so a thunk recovers `this` with [`com_this`] and the declared
//! arguments with [`com_arg`] (which skips the leading `this` word the x64
//! ABI places in `RCX`). On x64 `this` is `RCX` = `args[0]`.
//!
//! [`Win32::set_x86_com_this`]: crate::d3d9::D3d9::set_x86_com_this

use nexarch_common::GuestArch;

use crate::api::Win32;

/// `S_OK`.
pub const S_OK: u64 = 0;
/// `E_NOTIMPL`.
pub const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
pub const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
pub const E_POINTER: u64 = 0x8000_4003;
/// `E_FAIL`.
pub const E_FAIL: u64 = 0x8000_4005;
/// `E_OUTOFMEMORY`.
pub const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `E_INVALIDARG`.
pub const E_INVALIDARG: u64 = 0x8007_0057;
/// `CLASS_E_CLASSNOTAVAILABLE`.
pub const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;

/// Guest pointer width in bytes for the current architecture.
#[must_use]
pub fn ptr_size(win32: &Win32) -> u64 {
    match win32.arch() {
        GuestArch::X64 => 8,
        GuestArch::X86 => 4,
    }
}

/// Write one guest pointer-sized value.
pub fn write_ptr(win32: &mut Win32, at: u64, value: u64) -> bool {
    use nexarch_common::GuestMemory;
    if win32.arch() == GuestArch::X64 {
        win32.memory.write_u64(at, value).is_ok()
    } else {
        win32.memory.write_u32(at, value as u32).is_ok()
    }
}

/// Read one guest pointer-sized value (0 on failure).
#[must_use]
pub fn read_ptr(win32: &Win32, at: u64) -> u64 {
    use nexarch_common::GuestMemory;
    if win32.arch() == GuestArch::X64 {
        win32.memory.read_u64(at).unwrap_or(0)
    } else {
        u64::from(win32.memory.read_u32(at).unwrap_or(0))
    }
}

/// Write a COM object pointer to an `out` parameter (`E_POINTER` when null).
pub fn write_out_ptr(win32: &mut Win32, out: u64, value: u64) -> u64 {
    if out == 0 {
        return E_POINTER;
    }
    let _ = write_ptr(win32, out, value);
    S_OK
}

/// The `this` pointer of a COM method call.
#[must_use]
pub fn com_this(win32: &Win32, args: &[u64], x86_this: u64) -> u64 {
    if win32.arch() == GuestArch::X64 {
        args.first().copied().unwrap_or(0)
    } else {
        x86_this
    }
}

/// Declared argument `index` of a COM method (0-based, excluding `this`).
#[must_use]
pub fn com_arg(win32: &Win32, args: &[u64], index: usize) -> u64 {
    let shift = usize::from(win32.arch() == GuestArch::X64);
    args.get(index + shift).copied().unwrap_or(0)
}

/// Declared argument `index` of a free (non-member) function.
#[must_use]
pub fn plain_arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Convert a `D3DCOLOR` (`A8R8G8B8`, `0xAARRGGBB`) to the packed RGBA word the
/// graphics translators expect (`r | g << 8 | b << 16 | a << 24`).
#[must_use]
pub const fn argb_to_rgba(color: u32) -> u32 {
    ((color >> 16) & 0xFF) | (color & 0x0000_FF00) | ((color & 0xFF) << 16) | (color & 0xFF00_0000)
}

/// Read a guest `f32` (bit pattern) at `at`.
#[must_use]
pub fn read_f32(win32: &Win32, at: u64) -> Option<f32> {
    use nexarch_common::GuestMemory;
    let bits = win32.memory.read_u32(at).ok()?;
    let value = f32::from_bits(bits);
    value.is_finite().then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    #[test]
    fn pointer_width_follows_arch() {
        let mut w = Win32::new();
        assert_eq!(ptr_size(&w), 8);
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(write_out_ptr(&mut w, out, 0x1234_5678), S_OK);
        assert_eq!(read_ptr(&w, out), 0x1234_5678);

        w.set_arch(GuestArch::X86);
        assert_eq!(ptr_size(&w), 4);
        assert_eq!(write_out_ptr(&mut w, out, 0x1234_5678), S_OK);
        assert_eq!(read_ptr(&w, out), 0x1234_5678);
        assert_eq!(write_out_ptr(&mut w, 0, 1), E_POINTER);
    }

    #[test]
    fn com_argument_offsets_skip_this() {
        let mut w = Win32::new();
        let args = [0xAA, 0xBB, 0xCC];
        assert_eq!(com_this(&w, &args, 0), 0xAA);
        assert_eq!(com_arg(&w, &args, 0), 0xBB);
        assert_eq!(com_arg(&w, &args, 1), 0xCC);

        w.set_arch(GuestArch::X86);
        // x86: `this` is in ECX, args[0] is the first declared argument.
        assert_eq!(com_this(&w, &args, 0x99), 0x99);
        assert_eq!(com_arg(&w, &args, 0), 0xAA);
        assert_eq!(com_arg(&w, &args, 1), 0xBB);
        assert_eq!(plain_arg(&args, 2), 0xCC);
    }

    #[test]
    fn d3dcolor_converts_to_rgba() {
        // ARGB red (0xFFFF0000) -> RGBA word with the red byte low.
        assert_eq!(argb_to_rgba(0xFFFF_0000), 0xFF00_00FF);
        assert_eq!(argb_to_rgba(0xFF00_FF00), 0xFF00_FF00);
        assert_eq!(argb_to_rgba(0xFF00_00FF), 0xFFFF_0000);
    }
}
