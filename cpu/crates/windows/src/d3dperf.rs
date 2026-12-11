//! `D3DPERF_*` performance-marker exports of `d3d9.dll`.
//!
//! ANGLE's D3D9 backend delay-loads these four symbols from `d3d9.dll`
//! (`D3DPERF_BeginEvent`, `D3DPERF_EndEvent`, `D3DPERF_GetStatus`,
//! `D3DPERF_SetMarker`) and the rest of the family is exported by the real
//! DLL too. NexArch has no GPU profiler attached, so the markers are
//! **inert but typed**: every export has its real signature (so x86 stdcall
//! cleanup is correct), marker names are read from guest memory like the
//! real implementation would, and the query functions honestly report that
//! no profiler is running instead of pretending events were recorded.
//!
//! They live here rather than in [`crate::d3d9`] so the D3D9 COM surface and
//! the profiling exports can be owned independently; registration appends
//! them to the existing `d3d9.dll` native module.

use nexarch_common::GuestMemory;

use crate::api::{NativeThunk, Win32};

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Read a marker name from guest memory; returns `None` for a null or
/// unreadable pointer.
fn read_marker_name(win32: &Win32, address: u64) -> Option<String> {
    if address == 0 {
        return None;
    }
    let mut units = Vec::new();
    for index in 0..4096u64 {
        let unit = win32.memory.read_u16(address + index * 2).ok()?;
        if unit == 0 {
            return Some(String::from_utf16_lossy(&units));
        }
        units.push(unit);
    }
    Some(String::from_utf16_lossy(&units))
}

/// `int D3DPERF_BeginEvent(D3DCOLOR col, LPCWSTR wszName)`.
fn d3dperf_begin_event(win32: &mut Win32, args: &[u64]) -> u64 {
    // The color is a DWORD; the marker name is consumed for validity but no
    // event is recorded because no profiler is attached.
    let _ = arg(args, 0);
    let _ = read_marker_name(win32, arg(args, 1));
    0
}

/// `int D3DPERF_EndEvent()`.
fn d3dperf_end_event(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `void D3DPERF_SetMarker(D3DCOLOR col, LPCWSTR wszName)`.
fn d3dperf_set_marker(win32: &mut Win32, args: &[u64]) -> u64 {
    let _ = arg(args, 0);
    let _ = read_marker_name(win32, arg(args, 1));
    0
}

/// `DWORD D3DPERF_GetStatus()`: nonzero while a profiler is running.
fn d3dperf_get_status(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `BOOL D3DPERF_QueryRepeatFrame()`.
fn d3dperf_query_repeat_frame(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `void D3DPERF_SetOptions(DWORD dwOptions)`.
fn d3dperf_set_options(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `DWORD D3DPERF_GetNumStops()`.
fn d3dperf_get_num_stops(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// Register the profiling exports into the `d3d9.dll` native module.
pub fn register_d3dperf_modules(win32: &mut Win32) {
    const D3D9: &str = "d3d9.dll";
    let exports: &[(&str, NativeThunk)] = &[
        ("D3DPERF_BeginEvent", d3dperf_begin_event),
        ("D3DPERF_EndEvent", d3dperf_end_event),
        ("D3DPERF_SetMarker", d3dperf_set_marker),
        ("D3DPERF_GetStatus", d3dperf_get_status),
        ("D3DPERF_QueryRepeatFrame", d3dperf_query_repeat_frame),
        ("D3DPERF_SetOptions", d3dperf_set_options),
        ("D3DPERF_GetNumStops", d3dperf_get_num_stops),
    ];
    for &(name, thunk) in exports {
        let _ = win32.register_native_export(D3D9, name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup() -> Win32 {
        let mut win32 = Win32::new();
        win32.memory.reserve(SCRATCH, 0x2000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x2000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    #[test]
    fn markers_are_inert_but_resolve() {
        let mut win32 = setup();
        for (index, unit) in "frame".encode_utf16().enumerate() {
            win32
                .memory
                .write_u16(SCRATCH + index as u64 * 2, unit)
                .unwrap();
        }
        win32.memory.write_u16(SCRATCH + 10, 0).unwrap();
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_BeginEvent", &[0xFF00_00FF, SCRATCH]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_SetMarker", &[0x00FF_00FF, SCRATCH]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_EndEvent", &[]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_GetStatus", &[]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_QueryRepeatFrame", &[]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_SetOptions", &[1]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("d3d9.dll", "D3DPERF_GetNumStops", &[]),
            Some(0)
        );
    }
}
