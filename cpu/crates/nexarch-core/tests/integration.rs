//! End-to-end scenario: synthetic PE → loader → CPU → frame presentation.
//!
//! The fixture is built in memory, so this test needs no Windows installation,
//! no binary asset and no APK build.

use gfx_core::{Rgba8, SurfaceFormat};
use gfx_tools::HeapSurface;
use nexarch_common::{GuestArch, GuestMemory, NexError, Protect};
use nexarch_core::{NexArch, SessionConfig};
use nexarch_cpu::Gpr;
use nexarch_graphics::{D3DCommand, GraphicsApi};
use nexarch_windows::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};

/// Build a minimal PE32 image with one executable `.text` section.
fn pe32(code: &[u8]) -> Vec<u8> {
    const FILE_ALIGN: usize = 0x200;
    const SECTION_ALIGN: u32 = 0x1000;
    let mut image = vec![0u8; FILE_ALIGN * 2];

    image[0..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());

    let pe = 0x80usize;
    image[pe..pe + 4].copy_from_slice(b"PE\0\0");
    let coff = pe + 4;
    put_u16(&mut image, coff, 0x014c); // I386
    put_u16(&mut image, coff + 2, 1); // one section
    put_u16(&mut image, coff + 16, 0xe0); // PE32 optional header size
    put_u16(&mut image, coff + 18, 0x0102); // executable + 32-bit machine

    let opt = coff + 20;
    put_u16(&mut image, opt, 0x10b); // PE32 magic
    put_u32(&mut image, opt + 16, 0x1000); // AddressOfEntryPoint
    put_u32(&mut image, opt + 20, 0x1000); // BaseOfCode
    put_u32(&mut image, opt + 28, 0x0040_0000); // ImageBase
    put_u32(&mut image, opt + 56, 0x2000); // SizeOfImage
    put_u32(&mut image, opt + 60, 0x400); // SizeOfHeaders
    put_u32(&mut image, opt + 32, SECTION_ALIGN);
    put_u32(&mut image, opt + 36, FILE_ALIGN as u32);
    put_u16(&mut image, opt + 40, 6); // OS major
    put_u16(&mut image, opt + 48, 6); // subsystem major
    put_u16(&mut image, opt + 68, 3); // console subsystem
    put_u32(&mut image, opt + 92, 16); // NumberOfRvaAndSizes

    let section = opt + 0xe0;
    image[section..section + 5].copy_from_slice(b".text");
    put_u32(&mut image, section + 8, code.len() as u32); // VirtualSize
    put_u32(&mut image, section + 12, 0x1000); // VirtualAddress
    put_u32(&mut image, section + 16, FILE_ALIGN as u32); // SizeOfRawData
    put_u32(&mut image, section + 20, FILE_ALIGN as u32); // PointerToRawData
    put_u32(&mut image, section + 36, 0x6000_0020); // code, execute, read

    image[FILE_ALIGN..FILE_ALIGN + code.len()].copy_from_slice(code);
    image
}

fn put_u16(image: &mut [u8], at: usize, value: u16) {
    image[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(image: &mut [u8], at: usize, value: u32) {
    image[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn session() -> NexArch<HeapSurface> {
    let surface = HeapSurface::new(64, 48, SurfaceFormat::Rgba8888);
    let mut config = SessionConfig::default();
    config.arch = GuestArch::X86;
    config.api = GraphicsApi::D3D9;
    NexArch::new(surface, &config).unwrap()
}

#[test]
fn synthetic_pe_loads_and_executes() {
    // mov eax, 0x2a ; hlt
    let code = [0xb8, 0x2a, 0x00, 0x00, 0x00, 0xf4];
    let mut nexarch = session();
    let base = nexarch.load("fixture.exe", &pe32(&code)).unwrap();
    assert_eq!(base, 0x0040_0000);
    assert_eq!(nexarch.cpu.regs.rip, base + 0x1000);

    let run = nexarch.run_steps(16).unwrap();
    assert!(run.halted, "guest did not halt: {run:?}");
    assert_eq!(nexarch.cpu.regs.read(Gpr::Rax, 4), 42);
    assert_eq!(run.steps, 2);
    assert_eq!(nexarch.steps, 2);
}

#[test]
fn guest_frame_presents_windows_graphics_commands() {
    let mut nexarch = session();
    nexarch
        .draw(D3DCommand::Clear {
            color: Rgba8::rgb(7, 11, 19),
        })
        .unwrap();
    nexarch
        .draw(D3DCommand::DrawRect {
            rect: gfx_core::Rect::new(2, 2, 8, 8),
            color: Rgba8::rgb(200, 100, 50),
        })
        .unwrap();
    let stats = nexarch.present().unwrap();
    assert!(stats.presented || nexarch.surface().presents() >= 1);
    let px = nexarch.surface().pixels_u32();
    let expected = Rgba8::rgb(200, 100, 50).to_u32() & 0x00ff_ffff;
    assert_eq!(px[2 * 64 + 2] & 0x00ff_ffff, expected);
    assert_eq!(
        px[0] & 0x00ff_ffff,
        Rgba8::rgb(7, 11, 19).to_u32() & 0x00ff_ffff
    );
}

/// WP2.1: one authoritative `WindowsMemory` behind the loader, the
/// Win32 API and the CPU.  Writes and protection changes made through
/// any interface are immediately visible through the others, and freeing
/// through the API faults in the CPU.
#[test]
fn unified_memory_is_shared_between_api_loader_and_cpu() {
    // mov eax, 0x2a ; hlt
    let code = [0xb8, 0x2a, 0x00, 0x00, 0x00, 0xf4];
    let mut nexarch = session();
    let base = nexarch.load("fixture.exe", &pe32(&code)).unwrap();
    let entry = base + 0x1000;

    // The loader's bytes are visible via the API memory with no copy.
    assert_eq!(nexarch.win32.memory.read_u8(base).unwrap(), b'M');
    assert_eq!(nexarch.cpu.mem.read_u8(entry).unwrap(), 0xb8);
    assert!(nexarch.cpu.mem.shares_memory_with(&nexarch.win32.memory));

    // API write -> CPU read/execution: patch the immediate through
    // `win32.memory` (making the .text page writable first) and let the
    // CPU execute the patched instruction.
    nexarch
        .win32
        .memory
        .protect(entry, 0x1000, Protect::ReadWrite)
        .unwrap();
    nexarch.win32.memory.write_u32(entry + 1, 99).unwrap();
    assert_eq!(nexarch.cpu.mem.read_u32(entry + 1).unwrap(), 99);
    nexarch
        .win32
        .memory
        .protect(entry, 0x1000, Protect::ReadExecute)
        .unwrap();
    nexarch.run_steps(16).unwrap();
    assert_eq!(nexarch.cpu.regs.read(Gpr::Rax, 4), 99);

    // The protection change above is visible to the CPU: .text is
    // read-execute again, so a CPU write faults immediately.
    assert_eq!(
        nexarch.cpu.mem.write_u8(entry, 0x90),
        Err(NexError::AccessDenied)
    );

    // CPU write -> API read, on a fresh page allocated through the API
    // dispatch path (`VirtualAlloc`) after the CPU view already existed.
    let alloc = nexarch
        .win32
        .dispatch(
            "kernel32.dll",
            "VirtualAlloc",
            &[
                0,
                0x1000,
                u64::from(MEM_RESERVE | MEM_COMMIT),
                u64::from(PAGE_READWRITE),
            ],
        )
        .unwrap();
    assert_ne!(alloc, 0);
    nexarch.cpu.mem.write_u32(alloc + 8, 0x1234_5678).unwrap();
    assert_eq!(
        nexarch.win32.memory.read_u32(alloc + 8).unwrap(),
        0x1234_5678
    );
    nexarch
        .win32
        .memory
        .write_u32(alloc + 12, 0x8765_4321)
        .unwrap();
    assert_eq!(nexarch.cpu.mem.read_u32(alloc + 12).unwrap(), 0x8765_4321);

    // Protection via `VirtualProtect` dispatch constrains the CPU, and
    // relaxing it through the CPU-side handle re-enables API writes.
    let old_ptr = alloc + 0x100;
    let ok = nexarch
        .win32
        .dispatch(
            "kernel32.dll",
            "VirtualProtect",
            &[alloc, 0x1000, u64::from(PAGE_READWRITE), old_ptr],
        )
        .unwrap();
    assert_eq!(ok, 1);
    assert_eq!(
        u64::from(nexarch.cpu.mem.read_u32(old_ptr).unwrap()),
        u64::from(PAGE_READWRITE)
    );
    nexarch
        .win32
        .memory
        .protect(alloc, 0x1000, Protect::Read)
        .unwrap();
    assert_eq!(
        nexarch.cpu.mem.write_u8(alloc, 1),
        Err(NexError::AccessDenied)
    );
    nexarch
        .cpu
        .mem
        .windows_memory_mut()
        .protect(alloc, 0x1000, Protect::ReadWrite)
        .unwrap();
    nexarch.win32.memory.write_u8(alloc, 5).unwrap();
    assert_eq!(nexarch.cpu.mem.read_u8(alloc).unwrap(), 5);

    // Free through the API: the CPU faults at once.
    let ok = nexarch
        .win32
        .dispatch(
            "kernel32.dll",
            "VirtualFree",
            &[alloc, 0, u64::from(MEM_RELEASE)],
        )
        .unwrap();
    assert_eq!(ok, 1);
    assert!(matches!(
        nexarch.cpu.mem.read_u8(alloc),
        Err(NexError::InvalidAddress(_))
    ));
    assert!(nexarch.win32.memory.query(alloc).is_none());

    // Memory-map diagnostics describe the loaded image in both views.
    let map = nexarch.memory_map();
    assert!(map.query(entry).is_some_and(|e| e.committed));
    assert!(map.reserved_ranges.iter().any(|r| r.contains(base)));
    let text = nexarch.format_memory_map();
    assert!(text.contains("committed ranges:"), "{text}");
    assert!(text.contains(&format!("{base:#x}")), "{text}");
    assert!(
        nexarch
            .win32
            .memory
            .format_memory_map()
            .contains(&format!("{entry:#x}"))
    );
}

#[test]
fn free_then_cpu_faults_and_stack_guard_reports_overflow() {
    let code = [0xb8, 0x2a, 0x00, 0x00, 0x00, 0xf4];
    let mut nexarch = session();
    let base = nexarch.load("fixture.exe", &pe32(&code)).unwrap();

    // Stack guard page directly below the main stack: the same
    // stack-overflow error through the CPU view and the API memory.
    let guard = 0x7000_0000u64 - 0x1000;
    for err in [
        nexarch.cpu.mem.read_u8(guard).unwrap_err(),
        nexarch.win32.memory.read_u8(guard).unwrap_err(),
    ] {
        assert!(
            err.to_string().contains("stack overflow"),
            "expected stack-overflow guard error, got {err:?}"
        );
    }
    assert!(nexarch.cpu.mem.windows_memory().is_stack_guard_page(guard));

    // Freeing the image through the API makes the next CPU step fault
    // instead of executing a stale snapshot.
    nexarch.win32.memory.free(base + 0x800).unwrap();
    assert!(matches!(nexarch.step(), Err(NexError::InvalidAddress(_))));
}

#[test]
fn api_thunk_calls_win32_and_returns_to_guest() {
    let mut nexarch = session();
    let thunk = nexarch
        .install_api_thunk("kernel32.dll", "SetLastError")
        .unwrap();
    let sp = nexarch.cpu.regs.read(Gpr::Rsp, 4);
    nexarch.cpu.mem.write_u32(sp, 0x1234_5678).unwrap();
    nexarch.cpu.mem.write_u32(sp + 4, 87).unwrap();
    nexarch.cpu.regs.rip = thunk;
    nexarch.step().unwrap();
    assert_eq!(nexarch.cpu.regs.rip, 0x1234_5678);
    assert_eq!(nexarch.win32.last_error, 87);
    assert_eq!(nexarch.api_calls, 1);
}
