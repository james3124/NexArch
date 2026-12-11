//! Phase 9/10 integration: Cocos OpenGL dispatch through a real
//! session, `wglGetProcAddress` resolution, structured diagnostics,
//! capability report and a golden CPU-framebuffer hash.

use gfx_core::SurfaceFormat;
use gfx_tools::HeapSurface;
use nexarch_common::{GuestArch, GuestMemory, Protect};
use nexarch_core::{NexArch, SessionConfig};
use nexarch_graphics::GraphicsApi;
use nexarch_windows::glcompat::{DiagCategory, GL_TEXTURE0};

fn session() -> NexArch<HeapSurface> {
    let surface = HeapSurface::new(64, 48, SurfaceFormat::Rgba8888);
    let mut config = SessionConfig::default();
    config.arch = GuestArch::X86;
    config.api = GraphicsApi::D3D9;
    NexArch::new(surface, &config).unwrap()
}

fn f32_bits(value: f32) -> u64 {
    u64::from(value.to_bits())
}

#[test]
fn cocos_render_path_dispatches_on_the_gl_surface() {
    let mut nexarch = session();
    // Drive the Phase 9/10 glue directly (the Win32 thunk boundary uses
    // the same state through `win32.gl`).
    let gl = &mut nexarch.win32.gl;
    gl.dispatch("glActiveTexture", &[u64::from(GL_TEXTURE0 + 1)])
        .unwrap();
    assert_eq!(gl.active_texture_unit(), 1);
    gl.dispatch("glBindTexture", &[0x0DE1, 7]).unwrap();
    gl.dispatch("glEnableVertexAttribArray", &[0]).unwrap();
    gl.dispatch("glVertexAttribPointer", &[0, 2, 0x1406, 0, 0, 0])
        .unwrap();
    gl.dispatch("glBlendFunc", &[0x0302, 0x0303]).unwrap();
    gl.dispatch("glViewport", &[0, 0, 64, 48]).unwrap();
    gl.dispatch("glScissor", &[0, 0, 64, 48]).unwrap();
    let program = gl.dispatch("glCreateProgram", &[]).unwrap();
    gl.dispatch("glUseProgram", &[program]).unwrap();
    gl.dispatch("glUniform1i", &[0, 0]).unwrap();
    gl.dispatch("glUniform1f", &[1, f32_bits(0.25)]).unwrap();

    // Bad enum: precise structured diagnostic with the enum value.
    let err = gl.dispatch("glActiveTexture", &[0xDEAD]).unwrap_err();
    assert_eq!(err.category, DiagCategory::InvalidEnum);
    assert_eq!(err.enum_value, Some(0xDEAD));
    assert!(
        nexarch
            .opengl_diagnostics()
            .iter()
            .any(|d| d.enum_value == Some(0xDEAD))
    );
}

#[test]
fn wgl_get_proc_address_resolves_cocos_symbols() {
    let mut nexarch = session();
    let scratch = nexarch
        .win32
        .memory
        .allocate(0x1000, Protect::ReadWrite)
        .unwrap();
    nexarch
        .win32
        .memory
        .write(scratch, b"glBindTexture\0")
        .unwrap();
    let resolved = nexarch
        .win32
        .dispatch("opengl32.dll", "wglGetProcAddress", &[scratch]);
    assert!(
        matches!(resolved, Some(address) if address != 0),
        "glBindTexture must resolve to a guest thunk, got {resolved:?}"
    );

    // Unknown name at the top of the address space must not panic and
    // must produce the structured nearest-alternative diagnostic on
    // the standalone glue surface.
    nexarch
        .win32
        .memory
        .write(scratch, b"glBindTextures\0")
        .unwrap();
    let mut clone = nexarch.win32.memory.clone();
    let err = nexarch
        .win32
        .gl
        .dispatch_with_memory("wglGetProcAddress", &[scratch], &mut clone)
        .unwrap_err();
    assert_eq!(err.nearest_alternative.as_deref(), Some("glBindTexture"));
}

#[test]
fn capability_report_covers_cocos_and_tracked_subsystems() {
    let nexarch = session();
    let report = nexarch.opengl_capability_report();
    assert!(
        report.missing_cocos_required.is_empty(),
        "{:?}",
        report.missing_cocos_required
    );
    assert!(
        report.dispatchable > 100,
        "dispatchable={}",
        report.dispatchable
    );
    let text = report.render();
    assert!(text.contains("cocos2d render path"), "{text}");
    for module in ["libvlc.dll", "mozjs-33.dll", "OpenAL32.dll"] {
        assert!(
            text.contains(module),
            "missing tracked subsystem {module}:\n{text}"
        );
    }
    for symbol in [
        "glActiveTexture",
        "glDrawElements",
        "glUseProgram",
        "glewInit",
    ] {
        assert!(
            report.symbols.iter().any(|s| s.name == symbol),
            "{symbol} missing from the capability report"
        );
    }
}

#[test]
fn golden_framebuffer_hash_is_stable_across_sessions() {
    fn render(nexarch: &mut NexArch<HeapSurface>) {
        let gl = &mut nexarch.win32.gl;
        gl.resize_framebuffer(16, 16).unwrap();
        gl.dispatch("glViewport", &[0, 0, 16, 16]).unwrap();
        gl.dispatch(
            "glClearColor",
            &[f32_bits(0.0), f32_bits(0.0), f32_bits(1.0), f32_bits(1.0)],
        )
        .unwrap();
        gl.dispatch("glClear", &[0x4000]).unwrap();
        let buffer = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindBuffer", &[0x8892, buffer]).unwrap();
        let mut verts = Vec::new();
        for (x, y) in [(-0.5f32, -0.5f32), (0.5, -0.5), (0.0, 0.5)] {
            verts.extend_from_slice(&x.to_le_bytes());
            verts.extend_from_slice(&y.to_le_bytes());
        }
        let scratch = nexarch
            .win32
            .memory
            .allocate(0x1000, Protect::ReadWrite)
            .unwrap();
        nexarch.win32.memory.write(scratch, &verts).unwrap();
        let mut memory = nexarch.win32.memory.clone();
        nexarch
            .win32
            .gl
            .dispatch_with_memory(
                "glBufferData",
                &[0x8892, verts.len() as u64, scratch, 0x88E0],
                &mut memory,
            )
            .unwrap();
        nexarch
            .win32
            .gl
            .dispatch("glVertexAttribPointer", &[0, 2, 0x1406, 0, 0, 0])
            .unwrap();
        nexarch
            .win32
            .gl
            .dispatch("glEnableVertexAttribArray", &[0])
            .unwrap();
        let mut indices = Vec::new();
        for index in [0u16, 1, 2] {
            indices.extend_from_slice(&index.to_le_bytes());
        }
        nexarch
            .win32
            .memory
            .write(scratch + 0x100, &indices)
            .unwrap();
        let elements = nexarch.win32.gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        nexarch
            .win32
            .gl
            .dispatch("glBindBuffer", &[0x8893, elements])
            .unwrap();
        nexarch
            .win32
            .gl
            .dispatch_with_memory(
                "glBufferData",
                &[0x8893, 6, scratch + 0x100, 0x88E0],
                &mut memory,
            )
            .unwrap();
        nexarch
            .win32
            .gl
            .dispatch_with_memory("glDrawElements", &[0x0004, 3, 0x1403, 0], &mut memory)
            .unwrap();
    }

    let mut first = session();
    render(&mut first);
    let hash = first.golden_framebuffer_hash();
    let mut second = session();
    render(&mut second);
    assert_eq!(second.golden_framebuffer_hash(), hash);
    let record = first.win32.gl.last_draw.expect("draw recorded");
    assert_eq!(record.mode, 0x0004); // GL_TRIANGLES
    assert_eq!(record.count, 3);
}
