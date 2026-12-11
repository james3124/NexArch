//! Phase 1 OpenGL/WGL integration tests (PE-style dispatch).
//!
//! Drives the guest path exactly as a PE would: `GetDC` →
//! pixel-format selection (GDI32) → `wglCreateContext` → `wglMakeCurrent` →
//! `glViewport`/`glClearColor`/`glClear` → `SwapBuffers` (ends the CPU
//! frame) → detach → `wglDeleteContext`, plus attrib contexts, sharing,
//! `wglGetProcAddress`, FBO/texture name state, and precise
//! unresolved-symbol diagnostics. Float dispatch args are IEEE-754 bits
//! in the low 32 bits of the arg slot.

#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_lossless)]

use nexarch_common::GuestMemory;
use nexarch_common::Protect;
use nexarch_windows::opengl::{
    Attachment, GL_COLOR_ATTACHMENT0, GL_COLOR_BUFFER_BIT, GL_DEPTH_TEST, GL_FRAMEBUFFER,
    GL_FRAMEBUFFER_COMPLETE, GL_INVALID_ENUM, GL_INVALID_OPERATION, GL_RENDERBUFFER, GL_TEXTURE_2D,
    GL_VERSION, GlProfile, OPENGL32_BASE, PixelFormatDesc,
};
use nexarch_windows::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_MOD_NOT_FOUND, ERROR_NOT_SUPPORTED,
    ERROR_PROC_NOT_FOUND, Win32,
};

const SCRATCH: u64 = 0x0030_0000;
const STR: u64 = SCRATCH;
const ATTRS: u64 = SCRATCH + 0x1000;
const PFD: u64 = SCRATCH + 0x2000;
const PFD_OUT: u64 = SCRATCH + 0x3000;
const IDS: u64 = SCRATCH + 0x4000;

fn setup() -> Win32 {
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x1_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
        .unwrap();
    w
}

fn d(w: &mut Win32, module: &str, name: &str, args: &[u64]) -> u64 {
    w.dispatch(module, name, args)
        .unwrap_or_else(|| panic!("dispatch {module}!{name} unresolved (err {})", w.last_error))
}

fn f32bits(value: f32) -> u64 {
    u64::from(value.to_bits())
}

fn put_str(w: &mut Win32, addr: u64, text: &str) {
    w.memory
        .write(addr, format!("{text}\0").as_bytes())
        .unwrap();
}

fn get_str(w: &Win32, addr: u64) -> String {
    w.memory.read_cstring(addr, 4096).unwrap()
}

fn make_ctx(w: &mut Win32, hwnd: u64) -> (u64, u64) {
    let dc = d(w, "user32.dll", "GetDC", &[hwnd]);
    assert_ne!(dc, 0);
    let ctx = d(w, "opengl32.dll", "wglCreateContext", &[dc]);
    assert_ne!(ctx, 0, "wglCreateContext err {}", w.last_error);
    assert_eq!(d(w, "opengl32.dll", "wglMakeCurrent", &[dc, ctx]), 1);
    (dc, ctx)
}

#[test]
fn pe_style_create_clear_swap_destroy() {
    let mut w = setup();
    // Auto-registered by Win32::new at the fixed Phase 1 base.
    assert_eq!(w.module_base("opengl32.dll"), Some(OPENGL32_BASE));
    assert_eq!(
        w.register_opengl32(),
        OPENGL32_BASE,
        "registration is idempotent"
    );

    // GetDC is idempotent per window.
    let dc = d(&mut w, "user32.dll", "GetDC", &[0x1111]);
    assert_ne!(dc, 0);
    assert_eq!(d(&mut w, "user32.dll", "GetDC", &[0x1111]), dc);

    // Pixel format: template in, choose/set/get/describe round-trip.
    PixelFormatDesc::rgba8_depth24_double()
        .write_to(&mut w.memory, PFD)
        .unwrap();
    assert_eq!(d(&mut w, "gdi32.dll", "ChoosePixelFormat", &[dc, PFD]), 1);
    assert_eq!(
        d(&mut w, "gdi32.dll", "GetPixelFormat", &[dc]),
        0,
        "not set yet"
    );
    assert_eq!(d(&mut w, "gdi32.dll", "SetPixelFormat", &[dc, 1, PFD]), 1);
    assert_eq!(d(&mut w, "gdi32.dll", "GetPixelFormat", &[dc]), 1);
    assert_eq!(
        d(
            &mut w,
            "gdi32.dll",
            "DescribePixelFormat",
            &[dc, 1, 36, PFD_OUT]
        ),
        1
    );
    assert_eq!(w.memory.read_u16(PFD_OUT).unwrap(), 36, "nSize");
    assert_eq!(w.memory.read_u8(PFD_OUT + 9).unwrap(), 32, "cColorBits");
    assert_eq!(w.memory.read_u8(PFD_OUT + 19).unwrap(), 24, "cDepthBits");
    assert_eq!(w.memory.read_u8(PFD_OUT + 20).unwrap(), 8, "cStencilBits");

    // Context lifecycle.
    let ctx = d(&mut w, "opengl32.dll", "wglCreateContext", &[dc]);
    assert_ne!(ctx, 0);
    assert_eq!(d(&mut w, "opengl32.dll", "wglMakeCurrent", &[dc, ctx]), 1);
    assert_eq!(d(&mut w, "opengl32.dll", "wglGetCurrentContext", &[]), ctx);
    assert_eq!(d(&mut w, "opengl32.dll", "wglGetCurrentDC", &[]), dc);
    // Cannot delete the current context.
    assert_eq!(d(&mut w, "opengl32.dll", "wglDeleteContext", &[ctx]), 0);
    assert_eq!(w.last_error, ERROR_INVALID_HANDLE);

    // Clear path.
    assert_eq!(
        d(&mut w, "opengl32.dll", "glViewport", &[0, 0, 800, 600]),
        0
    );
    assert_eq!(
        d(
            &mut w,
            "opengl32.dll",
            "glClearColor",
            &[f32bits(1.0), f32bits(0.0), f32bits(0.5), f32bits(1.0)],
        ),
        0
    );
    assert_eq!(
        d(
            &mut w,
            "opengl32.dll",
            "glClear",
            &[u64::from(GL_COLOR_BUFFER_BIT)]
        ),
        0
    );
    let state = w.opengl.context(ctx).unwrap();
    assert_eq!(state.viewport, [0, 0, 800, 600]);
    assert_eq!(state.clear_color, [1.0, 0.0, 0.5, 1.0]);
    assert_eq!(d(&mut w, "opengl32.dll", "glGetError", &[]), 0);
    // Integrated routing: glClear is served by the Phase 5-7 module
    // (`crate::gl567`), which fills the CPU default framebuffer. The
    // clear colour syncs back to the Phase 1 context (asserted above);
    // the pixel effect is observable on the gl567 context.
    let pixel = nexarch_windows::gl567::gl567_context(&mut w)
        .read_pixels(0, 0, 1, 1, 0x1908, 0x1401)
        .unwrap();
    assert_eq!(pixel[0], 255, "cleared red channel: {pixel:?}");
    assert_eq!(pixel[1], 0, "cleared green channel: {pixel:?}");
    assert!(
        (127..=128).contains(&pixel[2]),
        "cleared blue ~0.5: {pixel:?}"
    );
    assert_eq!(pixel[3], 255, "cleared alpha channel: {pixel:?}");

    // SwapBuffers ends the CPU frame (GDI canonical + opengl32 alias).
    assert_eq!(d(&mut w, "gdi32.dll", "SwapBuffers", &[dc]), 1);
    assert_eq!(w.opengl.frames_presented(), 1);
    assert_eq!(w.opengl.last_swap_dc(), dc);
    assert_eq!(w.opengl.context(ctx).unwrap().frames_presented, 1);
    assert!(!w.opengl.context(ctx).unwrap().cleared_since_swap);
    assert_eq!(d(&mut w, "opengl32.dll", "wglSwapBuffers", &[dc]), 1);
    // (cleared_since_swap is a Phase 1-local flag set by the Phase 1
    // glClear thunk; integrated glClear is served by gl567, so only its
    // pixel effect — asserted above — is part of the contract here.)
    assert_eq!(w.opengl.frames_presented(), 2);

    // Detach + destroy.
    assert_eq!(d(&mut w, "opengl32.dll", "wglMakeCurrent", &[0, 0]), 1);
    assert_eq!(d(&mut w, "opengl32.dll", "wglGetCurrentContext", &[]), 0);
    assert_eq!(d(&mut w, "opengl32.dll", "wglDeleteContext", &[ctx]), 1);
    assert!(w.opengl.context(ctx).is_none());
    assert_eq!(d(&mut w, "user32.dll", "ReleaseDC", &[0x1111, dc]), 1);
}

#[test]
fn attribs_share_and_get_proc_address() {
    let mut w = setup();
    let (dc, _ctx0) = make_ctx(&mut w, 0x2222);

    // Attrib list: major 3, minor 3, core profile, flags 2, terminator.
    for (i, value) in [0x2091u32, 3, 0x2092, 3, 0x9126, 1, 0x2094, 2, 0, 0]
        .iter()
        .enumerate()
    {
        w.memory.write_u32(ATTRS + (i as u64) * 4, *value).unwrap();
    }
    let ctx_a = d(
        &mut w,
        "opengl32.dll",
        "wglCreateContextAttribsARB",
        &[dc, 0, ATTRS],
    );
    assert_ne!(ctx_a, 0, "attribs ctx err {}", w.last_error);
    let a = w.opengl.context(ctx_a).unwrap();
    assert_eq!((a.major_version, a.minor_version), (3, 3));
    assert_eq!(a.profile, GlProfile::Core);
    assert_eq!(a.flags, 2);

    // Sharing joins the share group.
    let ctx_b = d(&mut w, "opengl32.dll", "wglCreateContext", &[dc]);
    assert_eq!(
        d(&mut w, "opengl32.dll", "wglShareLists", &[ctx_a, ctx_b]),
        1
    );
    assert_eq!(w.opengl.context(ctx_b).unwrap().share_group, ctx_a);
    assert_eq!(w.opengl.context(ctx_b).unwrap().shared_with, Some(ctx_a));

    // wglGetProcAddress resolves through the Phase 1 thunk table and the
    // returned address is callable; kernel32 GetProcAddress agrees.
    assert_eq!(d(&mut w, "opengl32.dll", "wglMakeCurrent", &[dc, ctx_a]), 1);
    put_str(&mut w, STR, "glClear");
    let addr = d(&mut w, "opengl32.dll", "wglGetProcAddress", &[STR]);
    assert_ne!(addr, 0);
    assert_eq!(Some(addr), w.proc_address("opengl32.dll", "glClear"));
    let base = w.module_base("opengl32.dll").unwrap();
    assert_eq!(
        d(&mut w, "kernel32.dll", "GetProcAddress", &[base, STR]),
        addr
    );
    // Set a distinctive clear colour, then clear through the proc
    // address: integrated glClear (Phase 5-7 module) fills CPU pixels.
    d(
        &mut w,
        "opengl32.dll",
        "glClearColor",
        &[f32bits(1.0), f32bits(0.0), f32bits(0.0), f32bits(1.0)],
    );
    assert_eq!(
        w.call_address(addr, &[u64::from(GL_COLOR_BUFFER_BIT)]),
        Some(0)
    );
    let pixel = nexarch_windows::gl567::gl567_context(&mut w)
        .read_pixels(0, 0, 1, 1, 0x1908, 0x1401)
        .unwrap();
    assert_eq!(
        pixel,
        vec![255, 0, 0, 255],
        "glClear via wglGetProcAddress fills pixels"
    );

    // Unknown and known-unsupported names: precise null + GetLastError.
    put_str(&mut w, STR, "glTotallyBogusXYZ");
    assert_eq!(d(&mut w, "opengl32.dll", "wglGetProcAddress", &[STR]), 0);
    assert_eq!(w.last_error, ERROR_PROC_NOT_FOUND);
    put_str(&mut w, STR, "wglGetPixelFormatAttribivARB");
    assert_eq!(d(&mut w, "opengl32.dll", "wglGetProcAddress", &[STR]), 0);
    assert_eq!(w.last_error, ERROR_NOT_SUPPORTED);

    // Extension/version strings land in guest memory.
    let ext_addr = d(&mut w, "opengl32.dll", "wglGetExtensionsStringARB", &[dc]);
    assert_ne!(ext_addr, 0);
    assert!(get_str(&w, ext_addr).contains("WGL_ARB_create_context"));
    let ver_addr = d(
        &mut w,
        "opengl32.dll",
        "glGetString",
        &[u64::from(GL_VERSION)],
    );
    assert_ne!(ver_addr, 0);
    assert!(get_str(&w, ver_addr).contains("NexArch"));
    // Invalid string name: null + sticky GL_INVALID_ENUM, drained once.
    assert_eq!(d(&mut w, "opengl32.dll", "glGetString", &[0x9999]), 0);
    assert_eq!(
        d(&mut w, "opengl32.dll", "glGetError", &[]),
        u64::from(GL_INVALID_ENUM)
    );
    assert_eq!(d(&mut w, "opengl32.dll", "glGetError", &[]), 0);

    // Swap interval round-trip.
    assert_eq!(d(&mut w, "opengl32.dll", "wglSwapIntervalEXT", &[0]), 1);
    assert_eq!(w.opengl.swap_interval(), 0);
    assert_eq!(d(&mut w, "opengl32.dll", "wglGetSwapIntervalEXT", &[]), 0);
}

#[test]
fn fbo_texture_and_enable_state() {
    let mut w = setup();
    let (_dc, ctx) = make_ctx(&mut w, 0x3333);

    d(&mut w, "opengl32.dll", "glGenFramebuffers", &[1, IDS]);
    let fbo = w.memory.read_u32(IDS).unwrap();
    assert_eq!(fbo, 1);
    assert_eq!(
        d(&mut w, "opengl32.dll", "glIsFramebuffer", &[u64::from(fbo)]),
        1
    );
    d(
        &mut w,
        "opengl32.dll",
        "glBindFramebuffer",
        &[u64::from(GL_FRAMEBUFFER), u64::from(fbo)],
    );
    assert_eq!(
        d(
            &mut w,
            "opengl32.dll",
            "glCheckFramebufferStatus",
            &[u64::from(GL_FRAMEBUFFER)]
        ),
        // Integrated (graphics/gl_fbo) status for an attachment-less FBO
        // is INCOMPLETE_MISSING_ATTACHMENT (0x8CD7 in this codebase's
        // constant scheme); crucially it is not COMPLETE.
        0x8CD7,
        "empty FBO is incomplete"
    );
    d(&mut w, "opengl32.dll", "glGenRenderbuffers", &[1, IDS + 4]);
    let rb = w.memory.read_u32(IDS + 4).unwrap();
    assert_eq!(rb, 1);
    d(
        &mut w,
        "opengl32.dll",
        "glBindRenderbuffer",
        &[u64::from(GL_RENDERBUFFER), u64::from(rb)],
    );
    d(
        &mut w,
        "opengl32.dll",
        "glRenderbufferStorage",
        &[u64::from(GL_RENDERBUFFER), 0x1908, 64, 64],
    );
    d(
        &mut w,
        "opengl32.dll",
        "glFramebufferRenderbuffer",
        &[
            u64::from(GL_FRAMEBUFFER),
            u64::from(GL_COLOR_ATTACHMENT0),
            u64::from(GL_RENDERBUFFER),
            u64::from(rb),
        ],
    );
    assert_eq!(
        d(
            &mut w,
            "opengl32.dll",
            "glCheckFramebufferStatus",
            &[u64::from(GL_FRAMEBUFFER)]
        ),
        u64::from(GL_FRAMEBUFFER_COMPLETE)
    );
    let state = w.opengl.context(ctx).unwrap();
    assert_eq!(
        state
            .framebuffer(fbo)
            .unwrap()
            .attachments
            .get(&GL_COLOR_ATTACHMENT0),
        Some(&Attachment::Renderbuffer(rb))
    );
    assert_eq!(state.renderbuffers.get(&rb).unwrap().width, 64);

    // Texture names bind and report.
    d(&mut w, "opengl32.dll", "glGenTextures", &[1, IDS + 8]);
    let tex = w.memory.read_u32(IDS + 8).unwrap();
    assert_eq!(
        d(&mut w, "opengl32.dll", "glIsTexture", &[u64::from(tex)]),
        1
    );
    d(
        &mut w,
        "opengl32.dll",
        "glBindTexture",
        &[u64::from(GL_TEXTURE_2D), u64::from(tex)],
    );
    assert_eq!(w.opengl.context(ctx).unwrap().bound_texture_2d, tex);

    // Enable state + queries.
    d(
        &mut w,
        "opengl32.dll",
        "glEnable",
        &[u64::from(GL_DEPTH_TEST)],
    );
    assert_eq!(
        d(
            &mut w,
            "opengl32.dll",
            "glIsEnabled",
            &[u64::from(GL_DEPTH_TEST)]
        ),
        1
    );
    d(&mut w, "opengl32.dll", "glViewport", &[0, 0, 320, 240]);
    assert_eq!(
        d(&mut w, "opengl32.dll", "glGetIntegerv", &[0x0BA2, IDS + 16]),
        0
    );
    assert_eq!(w.memory.read_u32(IDS + 16).unwrap(), 0);
    assert_eq!(w.memory.read_u32(IDS + 24).unwrap(), 320);

    // Delete FBO resets the binding to the default framebuffer.
    d(&mut w, "opengl32.dll", "glDeleteFramebuffers", &[1, IDS]);
    assert_eq!(
        d(&mut w, "opengl32.dll", "glIsFramebuffer", &[u64::from(fbo)]),
        0
    );
    assert_eq!(w.opengl.context(ctx).unwrap().draw_framebuffer, 0);
}

#[test]
fn unresolved_symbols_are_precise() {
    let mut w = setup();

    // opengl32 miss: routed through the glcompat structured-diagnostic
    // hook (None + ERROR_INVALID_PARAMETER + diagnostic on win32.gl).
    assert_eq!(w.dispatch("opengl32.dll", "glBogusXYZ", &[]), None);
    assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    let diag =
        w.gl.diagnostics()
            .iter()
            .rev()
            .find(|diag| diag.symbol == "glBogusXYZ")
            .expect("structured diagnostic recorded");
    assert_eq!(diag.module, "opengl32.dll");

    // Known module (gdi32), bogus export: proc-not-found.
    assert_eq!(w.dispatch("gdi32.dll", "NoSuchExport", &[]), None);
    assert_eq!(w.last_error, ERROR_PROC_NOT_FOUND);

    // Unknown module: mod-not-found.
    assert_eq!(w.dispatch("nosuchdll.dll", "glClear", &[]), None);
    assert_eq!(w.last_error, ERROR_MOD_NOT_FOUND);

    // GL call with no current context (glScissor is still served by the
    // Phase 1 thunk): sticky orphan GL_INVALID_OPERATION, drained by the
    // first glGetError.
    d(&mut w, "opengl32.dll", "glScissor", &[0, 0, 10, 10]);
    assert_eq!(
        d(&mut w, "opengl32.dll", "glGetError", &[]),
        u64::from(GL_INVALID_OPERATION)
    );
    assert_eq!(d(&mut w, "opengl32.dll", "glGetError", &[]), 0);
}
