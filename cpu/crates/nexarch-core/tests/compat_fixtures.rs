//! MF0 harness fixture template: one tiny PE per Win32 function.
//!
//! This is the fixture pattern every function in
//! `docs/missing_functions_plan.md` must land with (plan §2 done
//! criteria (b), §5.1): a small PE that calls *just* the function under
//! test and asserts the guest-visible result — return value in `EAX`,
//! memory the function wrote, or host-side state a guest can observe.
//! It reuses the synthetic-PE pattern of `tests/integration.rs` (which
//! in turn mirrors the test-app style of the `cpu` executor suites),
//! extended with a writable `.data` section so the harness can wire
//! API thunks into the image like a real IAT.
//!
//! # Fixture image layout (x86, ImageBase `0x0040_0000`)
//!
//! | RVA      | Contents                                        |
//! |----------|-------------------------------------------------|
//! | `0x1000` | `.text` — fixture code (execute + read)         |
//! | `0x2000` | `.data` call slots — one u32 per API thunk      |
//! | `0x2080` | `.data` rodata — string constants for fixtures  |
//! | `0x2100` | `.data` result dword — the guest stores `EAX`   |
//!
//! The harness installs each API under test as a session thunk
//! (`install_api_thunk`) and writes the thunk address into the matching
//! slot after load, exactly like a loader-patched IAT. Guest code calls
//! through the slot (`call dword [slot_va]`); the session dispatches on
//! RIP landing on the thunk and performs stdcall callee cleanup
//! (`RSP += 4 + arg bytes`, result in `EAX`, return address popped), so
//! fixture code pushes arguments and calls — no manual stack cleanup.
//!
//! # Adding a per-function fixture
//!
//! 1. Assemble the code with the [`Asm`] helpers (add new encodings
//!    there as functions need them — the table below is the x86-32
//!    starting set).
//! 2. List the API(s) under test in `run_fixture`'s `apis` argument,
//!    slot order = call order.
//! 3. Assert the guest-visible contract: [`result`] after the run, plus
//!    host state (`win32.last_error`, `api_calls`, memory) when the
//!    function's contract includes it.
//! 4. For functions with an x64 surface, add the x64 twin (register
//!    argument convention, RIP-relative `call [rip+disp]` encodings) —
//!    the plan's done criteria require x86 **and** x64 where applicable.
//!
//! Current encodings in [`Asm`]: `push imm8`, `push imm32`,
//! `call [slot]`, `mov [result], eax`, `hlt`.

use gfx_core::SurfaceFormat;
use gfx_tools::HeapSurface;
use nexarch_common::{GuestArch, GuestMemory};
use nexarch_core::{NexArch, SessionConfig};
use nexarch_graphics::GraphicsApi;

/// Fixture image base (matches [`fixture_pe`]).
const FIXTURE_BASE: u32 = 0x0040_0000;
/// RVA of the `.text` section (entry point).
const TEXT_RVA: u32 = 0x1000;
/// RVA of the first call slot in `.data`.
const SLOT_RVA: u32 = 0x2000;
/// RVA of the rodata area in `.data` (string constants).
const RODATA_RVA: u32 = 0x2080;
/// RVA of the result dword in `.data`.
const RESULT_RVA: u32 = 0x2100;
/// Bytes per call slot.
const SLOT_STRIDE: u32 = 4;

/// VA of call slot `index` (the address `call [slot]` targets).
const fn slot_va(index: usize) -> u32 {
    FIXTURE_BASE + SLOT_RVA + index as u32 * SLOT_STRIDE
}

/// VA of the result dword the guest stores `EAX` into.
const fn result_va() -> u32 {
    FIXTURE_BASE + RESULT_RVA
}

/// VA of rodata byte `offset` (string constants live here).
const fn rodata_va(offset: usize) -> u32 {
    FIXTURE_BASE + RODATA_RVA + offset as u32
}

/// Declarative x86-32 fixture code assembler (see module docs).
struct Asm(Vec<u8>);

impl Asm {
    fn new() -> Self {
        Self(Vec::new())
    }

    /// `push imm8` (`6A ib`).
    fn push_imm8(mut self, value: u8) -> Self {
        self.0.extend_from_slice(&[0x6A, value]);
        self
    }

    /// `push imm32` (`68 id`) — used for pointer arguments.
    fn push_imm32(mut self, value: u32) -> Self {
        self.0.push(0x68);
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// `call dword [slot_va]` (`FF 15 id`) — dispatches through the
    /// harness-patched slot, like a real IAT call.
    fn call_slot(mut self, index: usize) -> Self {
        self.0.extend_from_slice(&[0xFF, 0x15]);
        self.0.extend_from_slice(&slot_va(index).to_le_bytes());
        self
    }

    /// `mov [result_va], eax` (`A3 id`) — publishes the last API result
    /// (or any `EAX` value) where the harness can read it.
    fn store_result(mut self) -> Self {
        self.0.push(0xA3);
        self.0.extend_from_slice(&result_va().to_le_bytes());
        self
    }

    /// `hlt` (`F4`) — ends the fixture; `run_fixture` asserts the halt.
    fn hlt(mut self) -> Self {
        self.0.push(0xF4);
        self
    }

    fn bytes(self) -> Vec<u8> {
        self.0
    }
}

/// Build the fixture PE: `.text` (code, RX) at `0x1000` plus `.data`
/// (slots/rodata/result, RW) at `0x2000`. `rodata` is placed at
/// [`RODATA_RVA`]; everything else in `.data` starts zeroed.
fn fixture_pe(code: &[u8], rodata: &[u8]) -> Vec<u8> {
    const FILE_ALIGN: usize = 0x200;
    const SECTION_ALIGN: u32 = 0x1000;
    // Headers (0x400) + .text raw (0x200) + .data raw (0x200).
    let mut image = vec![0u8; FILE_ALIGN * 3];

    image[0..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());

    let pe = 0x80usize;
    image[pe..pe + 4].copy_from_slice(b"PE\0\0");
    let coff = pe + 4;
    put_u16(&mut image, coff, 0x014c); // I386
    put_u16(&mut image, coff + 2, 2); // two sections
    put_u16(&mut image, coff + 16, 0xe0); // PE32 optional header size
    put_u16(&mut image, coff + 18, 0x0102); // executable + 32-bit machine

    let opt = coff + 20;
    put_u16(&mut image, opt, 0x10b); // PE32 magic
    put_u32(&mut image, opt + 16, TEXT_RVA); // AddressOfEntryPoint
    put_u32(&mut image, opt + 20, TEXT_RVA); // BaseOfCode
    put_u32(&mut image, opt + 28, FIXTURE_BASE); // ImageBase
    put_u32(&mut image, opt + 56, 0x3000); // SizeOfImage
    put_u32(&mut image, opt + 60, 0x400); // SizeOfHeaders
    put_u32(&mut image, opt + 32, SECTION_ALIGN);
    put_u32(&mut image, opt + 36, FILE_ALIGN as u32);
    put_u16(&mut image, opt + 40, 6); // OS major
    put_u16(&mut image, opt + 48, 6); // subsystem major
    put_u16(&mut image, opt + 68, 3); // console subsystem
    put_u32(&mut image, opt + 92, 16); // NumberOfRvaAndSizes

    // .text: code, execute + read.
    let text = opt + 0xe0;
    image[text..text + 5].copy_from_slice(b".text");
    put_u32(&mut image, text + 8, code.len() as u32); // VirtualSize
    put_u32(&mut image, text + 12, TEXT_RVA); // VirtualAddress
    put_u32(&mut image, text + 16, FILE_ALIGN as u32); // SizeOfRawData
    put_u32(&mut image, text + 20, FILE_ALIGN as u32); // PointerToRawData
    put_u32(&mut image, text + 36, 0x6000_0020); // code, execute, read

    // .data: slots/rodata/result, initialized + read + write.
    let data = text + 40;
    image[data..data + 5].copy_from_slice(b".data");
    put_u32(&mut image, data + 8, SECTION_ALIGN); // VirtualSize (one page)
    put_u32(&mut image, data + 12, 0x2000); // VirtualAddress
    put_u32(&mut image, data + 16, FILE_ALIGN as u32); // SizeOfRawData
    put_u32(&mut image, data + 20, (FILE_ALIGN * 2) as u32); // PointerToRawData
    put_u32(&mut image, data + 36, 0xc000_0040); // initialized data, R+W

    image[FILE_ALIGN..FILE_ALIGN + code.len()].copy_from_slice(code);
    // Rodata lives at its declared RVA inside `.data`, not at the raw
    // section start (the call slots own 0x2000).
    let rodata_at = FILE_ALIGN * 2 + (RODATA_RVA - 0x2000) as usize;
    image[rodata_at..rodata_at + rodata.len()].copy_from_slice(rodata);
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

/// Run one fixture: build the PE, load it, wire each API in `apis` into
/// the matching call slot (slot order = list order), and execute until
/// the guest halts. Returns the session for assertions.
fn run_fixture(apis: &[(&str, &str)], code: &[u8], rodata: &[u8]) -> NexArch<HeapSurface> {
    let mut nexarch = session();
    let base = nexarch
        .load("fixture.exe", &fixture_pe(code, rodata))
        .expect("fixture PE loads");
    assert_eq!(base, u64::from(FIXTURE_BASE));
    assert_eq!(nexarch.cpu.regs.rip, base + u64::from(TEXT_RVA));
    for (index, (module, name)) in apis.iter().enumerate() {
        let thunk = nexarch
            .install_api_thunk(module, name)
            .unwrap_or_else(|e| panic!("thunk {module}!{name}: {e}"));
        let slot = u32::try_from(thunk).expect("thunk address fits u32");
        nexarch
            .win32
            .memory
            .write_u32(
                base + u64::from(SLOT_RVA) + index as u64 * u64::from(SLOT_STRIDE),
                slot,
            )
            .expect("slot write");
    }
    let run = nexarch.run_steps(64).expect("fixture steps");
    assert!(run.halted, "fixture did not halt: {run:?}");
    nexarch
}

/// The result dword the fixture stored into `.data`.
fn result(nexarch: &NexArch<HeapSurface>) -> u32 {
    nexarch
        .win32
        .memory
        .read_u32(u64::from(FIXTURE_BASE) + u64::from(RESULT_RVA))
        .expect("result slot readable")
}

/// Template proof 1 — immediate argument, two calls, host-side state:
/// `SetLastError(87)` then `GetLastError()` must hand 87 back to the
/// guest *and* leave it visible in the Win32 layer.
#[test]
fn fixture_set_last_error_round_trip() {
    let code = Asm::new()
        .push_imm8(87)
        .call_slot(0) // SetLastError(87)
        .call_slot(1) // GetLastError()
        .store_result()
        .hlt()
        .bytes();
    let nexarch = run_fixture(&[("kernel32.dll", "SetLastError"), ("kernel32.dll", "GetLastError")], &code, &[]);
    assert_eq!(result(&nexarch), 87, "guest-visible GetLastError result");
    assert_eq!(nexarch.win32.last_error, 87, "host-side error state");
    assert_eq!(nexarch.api_calls, 2, "exactly the two fixture calls");
}

/// Template proof 2 — pointer argument from guest `.data`:
/// `GetModuleHandleA("kernel32.dll")` must resolve the native module
/// base and return it non-zero to the guest.
#[test]
fn fixture_get_module_handle_pointer_argument() {
    let name = b"kernel32.dll\0";
    let code = Asm::new()
        .push_imm32(rodata_va(0))
        .call_slot(0) // GetModuleHandleA("kernel32.dll")
        .store_result()
        .hlt()
        .bytes();
    let nexarch = run_fixture(&[("kernel32.dll", "GetModuleHandleA")], &code, name);
    assert_ne!(result(&nexarch), 0, "guest sees a non-null HMODULE");
}

/// Template proof 3 — zero-argument call: `GetCurrentProcessId()`
/// returns a non-zero synthetic pid the guest can store.
#[test]
fn fixture_get_current_process_id() {
    let code = Asm::new()
        .call_slot(0) // GetCurrentProcessId()
        .store_result()
        .hlt()
        .bytes();
    let nexarch = run_fixture(&[("kernel32.dll", "GetCurrentProcessId")], &code, &[]);
    assert_ne!(result(&nexarch), 0, "guest sees a non-zero pid");
}