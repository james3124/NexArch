//! Phase 9/10 Win32-level integration: `opengl32.dll`/`glew32.dll`
//! registration, `wglGetProcAddress` over guest memory, and fuzz-style
//! guest-string handling (never panics, never unwraps guest bytes).

use nexarch_common::{GuestMemory, Protect};
use nexarch_windows::Win32;

#[test]
fn opengl_and_glew_modules_are_registered() {
    let win32 = Win32::new();
    assert!(win32.module_base("opengl32.dll").is_some());
    assert!(win32.module_base("glew32.dll").is_some());
    // Cocos render-path symbols resolve to guest thunk addresses.
    for name in [
        "glActiveTexture",
        "glBindTexture",
        "glDrawElements",
        "glUseProgram",
    ] {
        assert!(
            win32.proc_address("opengl32.dll", name).is_some(),
            "opengl32.dll!{name} not registered"
        );
    }
    assert!(win32.proc_address("glew32.dll", "glewInit").is_some());
    // The Phase 10 capability report agrees every Cocos symbol dispatches.
    let report = win32.gl.capability_report();
    assert!(
        report.missing_cocos_required.is_empty(),
        "{:?}",
        report.missing_cocos_required
    );
}

#[test]
fn get_module_handle_and_proc_address_for_opengl() {
    let mut win32 = Win32::new();
    let scratch = win32.memory.allocate(0x1000, Protect::ReadWrite).unwrap();
    win32.memory.write(scratch, b"opengl32.dll\0").unwrap();
    let base = win32
        .dispatch("kernel32.dll", "GetModuleHandleA", &[scratch])
        .expect("GetModuleHandleA dispatch");
    assert_ne!(base, 0);
    win32.memory.write(scratch, b"glBindTexture\0").unwrap();
    let address = win32
        .dispatch("opengl32.dll", "wglGetProcAddress", &[scratch])
        .expect("wglGetProcAddress dispatch");
    assert_ne!(address, 0, "wglGetProcAddress(glBindTexture) must resolve");
    // Round-trip: the returned address names the right symbol in some layer.
    let named = win32.resolve_address(address).map(|(_, n)| n.to_owned());
    assert!(
        named.as_deref() == Some("glBindTexture") || win32.gl.wgl_resolves("glBindTexture"),
        "resolved address {address:#x} does not name glBindTexture"
    );
}

#[test]
fn wgl_get_proc_address_fuzz_guest_strings() {
    let mut win32 = Win32::new();
    let scratch = win32.memory.allocate(0x2000, Protect::ReadWrite).unwrap();
    let mut state: u64 = 0xC0FF_EE12_3456_789A;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as u32
    };
    for _ in 0..500 {
        let len = (next() % 300) as usize;
        let mut bytes: Vec<u8> = (0..len).map(|_| (next() & 0xFF) as u8).collect();
        // Keep the buffer NUL-terminated inside the allocation.
        bytes.push(0);
        win32.memory.write(scratch, &bytes).unwrap();
        // Must be total: a result (address or 0), never a panic.
        let _ = win32.dispatch("opengl32.dll", "wglGetProcAddress", &[scratch]);
        // Null / wild pointers are structured failures, not crashes.
        let _ = win32.dispatch("opengl32.dll", "wglGetProcAddress", &[0]);
        let _ = win32.dispatch("opengl32.dll", "wglGetProcAddress", &[u64::MAX - 8]);
    }
    // Untouched memory (no NUL in range) is also handled: a long run of
    // 'a' bytes with no terminator inside the cap.
    let run = vec![b'a'; 0x800];
    win32.memory.write(scratch, &run).unwrap();
    let _ = win32.dispatch("opengl32.dll", "wglGetProcAddress", &[scratch]);
}
