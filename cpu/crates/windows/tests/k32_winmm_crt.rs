//! Integration coverage for the WinMM/XInput/Kernel32/CRT compatibility
//! tail. Kept as an integration test so it exercises only the public `Win32`
//! surface (`dispatch`, guest memory, sandbox setup).

use nexarch_common::{GuestArch, GuestMemory, Protect};
use nexarch_windows::api::Win32;

const SCRATCH: u64 = 0x0030_0000;

fn setup(arch: GuestArch) -> Win32 {
    let mut win32 = Win32::new();
    win32.set_arch(arch);
    win32.memory.reserve(SCRATCH, 0x4_0000).unwrap();
    win32
        .memory
        .commit(SCRATCH, 0x4_0000, Protect::ReadWrite)
        .unwrap();
    win32
}

fn put(win32: &mut Win32, address: u64, text: &str) {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    win32.memory.write(address, &bytes).unwrap();
}

fn put_wide(win32: &mut Win32, address: u64, text: &str) {
    for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
        win32
            .memory
            .write_u16(address + index as u64 * 2, unit)
            .unwrap();
    }
}

fn get_wide(win32: &Win32, address: u64) -> String {
    let mut units = Vec::new();
    for index in 0..4096 {
        let unit = win32.memory.read_u16(address + index * 2).unwrap_or(0);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

fn get_ansi(win32: &Win32, address: u64) -> String {
    win32.memory.read_cstring(address, 4096).unwrap()
}

#[test]
fn winmm_wave_out_path_reaches_the_pcm_sink() {
    let mut win32 = setup(GuestArch::X64);
    let format = SCRATCH;
    let mut raw = [0u8; 18];
    raw[0..2].copy_from_slice(&1u16.to_le_bytes()); // PCM
    raw[2..4].copy_from_slice(&2u16.to_le_bytes()); // stereo
    raw[4..8].copy_from_slice(&44_100u32.to_le_bytes());
    raw[8..12].copy_from_slice(&176_400u32.to_le_bytes());
    raw[12..14].copy_from_slice(&4u16.to_le_bytes());
    raw[14..16].copy_from_slice(&16u16.to_le_bytes());
    win32.memory.write(format, &raw).unwrap();

    let handle_slot = SCRATCH + 0x20;
    assert_eq!(
        win32.dispatch(
            "WINMM.dll",
            "waveOutOpen",
            &[handle_slot, u64::from(u32::MAX), format, 0, 0, 0]
        ),
        Some(0)
    );
    let handle = win32.memory.read_u64(handle_slot).unwrap();
    assert_ne!(handle, 0);

    let header = SCRATCH + 0x100;
    let pcm = SCRATCH + 0x1000;
    let samples: [i16; 8] = [100, -100, 200, -200, 300, -300, 400, -400];
    let mut bytes = Vec::new();
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    win32.memory.write(pcm, &bytes).unwrap();
    let mut header_bytes = [0u8; 48];
    header_bytes[0..8].copy_from_slice(&pcm.to_le_bytes());
    header_bytes[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    win32.memory.write(header, &header_bytes).unwrap();

    assert_eq!(
        win32.dispatch("WINMM.dll", "waveOutPrepareHeader", &[handle, header, 48]),
        Some(0)
    );
    assert_eq!(
        win32.dispatch("WINMM.dll", "waveOutWrite", &[handle, header, 48]),
        Some(0)
    );
    assert_ne!(win32.memory.read_u32(header + 24).unwrap() & 1, 0); // WHDR_DONE
    let played = win32.winmm.take_audio();
    assert!(!played.is_empty());
    assert!(played.iter().any(|&sample| sample != 0));
    assert_eq!(
        win32.dispatch("WINMM.dll", "waveOutClose", &[handle]),
        Some(0)
    );
}

#[test]
fn xinput_state_capabilities_and_keystrokes() {
    let mut win32 = setup(GuestArch::X64);
    let state = SCRATCH + 0x100;
    win32.input.apply(gfx_core::InputEvent::Key {
        code: 0x20,
        pressed: true,
    });
    assert_eq!(
        win32.dispatch("xinput1_3.dll", "XInputGetState", &[0, state]),
        Some(0)
    );
    assert_eq!(win32.memory.read_u16(state + 4).unwrap(), 0x1000); // A
    assert_eq!(
        win32.dispatch("xinput9_1_0.dll", "XInputGetState", &[1, state]),
        Some(1167)
    );

    let caps = SCRATCH + 0x200;
    assert_eq!(
        win32.dispatch("xinput1_4.dll", "XInputGetCapabilities", &[0, 0, caps]),
        Some(0)
    );
    assert_eq!(win32.memory.read_u8(caps).unwrap(), 1); // gamepad

    let keystroke = SCRATCH + 0x300;
    assert_eq!(
        win32.dispatch("xinput1_3.dll", "XInputGetKeystroke", &[0, 0, keystroke]),
        Some(0)
    );
    assert_eq!(win32.memory.read_u16(keystroke).unwrap(), 0x20);
    assert_eq!(
        win32.dispatch("xinput1_3.dll", "XInputGetKeystroke", &[0, 0, keystroke]),
        Some(4306)
    );
}

#[test]
fn kernel32_locale_string_and_info() {
    let mut win32 = setup(GuestArch::X64);
    assert_eq!(win32.dispatch("kernel32.dll", "GetACP", &[]), Some(1252));
    assert_eq!(win32.dispatch("kernel32.dll", "GetOEMCP", &[]), Some(437));

    let info = SCRATCH;
    assert_eq!(
        win32.dispatch("kernel32.dll", "GetCPInfo", &[932, info]),
        Some(1)
    );
    assert_eq!(win32.memory.read_u32(info).unwrap(), 2);
    assert_eq!(
        win32.dispatch("kernel32.dll", "IsDBCSLeadByteEx", &[932, 0xE0]),
        Some(1)
    );

    let buffer = SCRATCH + 0x100;
    assert_eq!(
        win32.dispatch(
            "kernel32.dll",
            "GetLocaleInfoW",
            &[0x409, 0xE, buffer, 16]
        ),
        Some(2)
    );
    assert_eq!(get_wide(&win32, buffer), ".");

    let source = SCRATCH + 0x200;
    let dest = SCRATCH + 0x300;
    put_wide(&mut win32, source, "Abc");
    assert_eq!(
        win32.dispatch(
            "kernel32.dll",
            "LCMapStringW",
            &[0x409, 0x200, source, u64::from(u32::MAX), dest, 16]
        ),
        Some(4)
    );
    assert_eq!(get_wide(&win32, dest), "ABC");
    assert_eq!(
        win32.dispatch(
            "kernel32.dll",
            "CompareStringW",
            &[0x409, 1, source, u64::from(u32::MAX), dest, u64::from(u32::MAX)]
        ),
        Some(2)
    );
}

#[test]
fn kernel32_file_info_search_and_copy() {
    let root = std::env::temp_dir().join(format!("nexarch-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"hello").unwrap();

    let mut win32 = setup(GuestArch::X64);
    win32.set_sandbox_policy(nexarch_windows::SandboxPolicy::with_root(
        "C:\\",
        root.clone(),
    ));
    let pattern = SCRATCH;
    let data = SCRATCH + 0x1000;
    put_wide(&mut win32, pattern, "C:\\*.txt");
    let handle = win32
        .dispatch(
            "kernel32.dll",
            "FindFirstFileExW",
            &[pattern, 0, data, 0, 0, 0],
        )
        .unwrap();
    assert_ne!(handle, u64::MAX);
    assert_eq!(get_wide(&win32, data + 44), "one.txt");
    assert_eq!(
        win32.dispatch("kernel32.dll", "FindNextFileW", &[handle, data]),
        Some(0)
    );
    win32.dispatch("kernel32.dll", "FindClose", &[handle]);

    let path = SCRATCH + 0x2000;
    put_wide(&mut win32, path, "C:\\one.txt");
    assert_eq!(
        win32.dispatch("kernel32.dll", "GetFileAttributesExW", &[path, 0, data]),
        Some(1)
    );
    assert_eq!(win32.memory.read_u32(data + 32).unwrap(), 5);

    let copy = SCRATCH + 0x2100;
    put_wide(&mut win32, copy, "C:\\two.txt");
    assert_eq!(
        win32.dispatch("kernel32.dll", "CopyFileW", &[path, copy, 1]),
        Some(1)
    );
    assert_eq!(std::fs::read(root.join("two.txt")).unwrap(), b"hello");

    let moved = SCRATCH + 0x2200;
    put_wide(&mut win32, moved, "C:\\three.txt");
    assert_eq!(
        win32.dispatch("kernel32.dll", "MoveFileExW", &[copy, moved, 1]),
        Some(1)
    );
    assert!(!root.join("two.txt").exists());
    assert!(root.join("three.txt").exists());
}

#[test]
fn kernel32_mapping_console_and_environment() {
    let mut win32 = setup(GuestArch::X64);
    let mapping = win32
        .dispatch(
            "kernel32.dll",
            "CreateFileMappingW",
            &[u64::MAX, 0, 4, 0, 0x1000, 0],
        )
        .unwrap();
    assert_ne!(mapping, 0);
    let view = win32
        .dispatch("kernel32.dll", "MapViewOfFile", &[mapping, 2, 0, 0, 0x1000])
        .unwrap();
    win32.memory.write(view, b"persist").unwrap();
    assert_eq!(
        win32.dispatch("kernel32.dll", "UnmapViewOfFile", &[view]),
        Some(1)
    );
    let view = win32
        .dispatch("kernel32.dll", "MapViewOfFile", &[mapping, 4, 0, 0, 0x1000])
        .unwrap();
    let mut bytes = [0u8; 7];
    win32.memory.read(view, &mut bytes).unwrap();
    assert_eq!(&bytes, b"persist");
    win32.dispatch("kernel32.dll", "UnmapViewOfFile", &[view]);

    let stdout = win32
        .dispatch(
            "kernel32.dll",
            "GetStdHandle",
            &[u64::from(0xFFFF_FFF5u32)],
        )
        .unwrap();
    let text = SCRATCH;
    put_wide(&mut win32, text, "console");
    let written = SCRATCH + 0x100;
    assert_eq!(
        win32.dispatch(
            "kernel32.dll",
            "WriteConsoleW",
            &[stdout, text, 7, written, 0]
        ),
        Some(1)
    );
    assert_eq!(win32.k32.console_output(), "console");

    win32.env.set("FOO", "bar");
    let source = SCRATCH + 0x200;
    let dest = SCRATCH + 0x300;
    put_wide(&mut win32, source, "%FOO%!");
    assert_eq!(
        win32.dispatch(
            "kernel32.dll",
            "ExpandEnvironmentStringsW",
            &[source, dest, 32]
        ),
        Some(5)
    );
    assert_eq!(get_wide(&win32, dest), "bar!");

    let block = win32
        .dispatch("kernel32.dll", "GetEnvironmentStringsW", &[])
        .unwrap();
    assert_eq!(get_wide(&win32, block), "FOO=bar");
    assert_eq!(
        win32.dispatch("kernel32.dll", "FreeEnvironmentStringsW", &[block]),
        Some(1)
    );
}

#[test]
fn kernel32_time_conversion() {
    let mut win32 = setup(GuestArch::X64);
    let system = SCRATCH;
    let file = SCRATCH + 0x100;
    for (index, value) in [1970u16, 1, 4, 1, 0, 0, 0, 0].iter().enumerate() {
        win32
            .memory
            .write_u16(system + index as u64 * 2, *value)
            .unwrap();
    }
    assert_eq!(
        win32.dispatch("kernel32.dll", "SystemTimeToFileTime", &[system, file]),
        Some(1)
    );
    assert_eq!(
        win32.memory.read_u64(file).unwrap(),
        116_444_736_000_000_000
    );
}

#[test]
fn crt_extras_via_dispatch() {
    let mut win32 = setup(GuestArch::X64);
    win32.env.set("NEX", "value");
    let name = SCRATCH;
    put(&mut win32, name, "nex");
    let value = win32.dispatch("msvcrt.dll", "getenv", &[name]).unwrap();
    assert_eq!(get_ansi(&win32, value), "value");

    let text = SCRATCH + 0x100;
    put(&mut win32, text, " -42rest");
    assert_eq!(
        win32.dispatch("msvcrt.dll", "atoi", &[text]),
        Some(u64::from((-42i32) as u32))
    );
    let end = SCRATCH + 0x200;
    assert_eq!(
        win32.dispatch("msvcrt.dll", "strtol", &[text, end, 10]),
        Some(u64::from((-42i32) as u32))
    );
    assert_eq!(win32.memory.read_u64(end).unwrap(), text + 4);

    let wide = SCRATCH + 0x300;
    put_wide(&mut win32, wide, "hello");
    assert_eq!(win32.dispatch("msvcrt.dll", "wcslen", &[wide]), Some(5));

    win32.dispatch("msvcrt.dll", "srand", &[7]);
    let first = win32.dispatch("msvcrt.dll", "rand", &[]).unwrap();
    win32.dispatch("msvcrt.dll", "srand", &[7]);
    assert_eq!(win32.dispatch("msvcrt.dll", "rand", &[]), Some(first));

    let stored = SCRATCH + 0x400;
    win32
        .memory
        .write_u64(stored, 1_704_164_645)
        .unwrap();
    let tm = win32
        .dispatch("msvcrt.dll", "gmtime64", &[stored])
        .unwrap();
    assert_eq!(win32.memory.read_u32(tm + 12).unwrap(), 2); // Jan 2
    assert_eq!(
        win32.dispatch("msvcrt.dll", "mktime64", &[tm]),
        Some(1_704_164_645)
    );
}

