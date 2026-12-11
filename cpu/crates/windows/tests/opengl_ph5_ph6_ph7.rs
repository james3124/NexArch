//! Phases 5–7 guest-dispatch integration tests: drive `opengl32.dll`
//! textures/samplers (Phase 5), GLSL compile/link/uniforms (Phase 6) and
//! framebuffers/renderbuffers (Phase 7) through `Win32::dispatch` exactly
//! as a PE32 guest would, with pixel/shader data in guest memory.

#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_lossless)]

use gfx_core::Rgba8;
use nexarch_common::{GuestMemory, Protect};
use nexarch_windows::{Win32, gl567_context};

const SCRATCH: u64 = 0x0030_0000;
const DATA: u64 = SCRATCH + 0x1000;
const OUT: u64 = SCRATCH + 0x4000;
const STR: u64 = SCRATCH + 0x8000;
const ARR: u64 = STR + 0x2000;
const LOG: u64 = STR + 0x3000;

const GL_TEXTURE_2D: u64 = 0x0DE1;
const GL_RGBA8: u64 = 0x8058;
const GL_RGBA: u64 = 0x1908;
const GL_RGB: u64 = 0x1907;
const GL_UNSIGNED_BYTE: u64 = 0x1401;
const GL_NEAREST: u64 = 0x2600;
const GL_LINEAR: u64 = 0x2601;
const GL_TEXTURE_MAG_FILTER: u64 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u64 = 0x2801;
const GL_TEXTURE_WRAP_S: u64 = 0x2802;
const GL_REPEAT: u64 = 0x2901;
const GL_CLAMP_TO_EDGE: u64 = 0x812F;
const GL_UNPACK_ALIGNMENT: u64 = 0x0CF5;
const GL_UNPACK_ROW_LENGTH: u64 = 0x0CF2;
const GL_VERTEX_SHADER: u64 = 0x8B31;
const GL_FRAGMENT_SHADER: u64 = 0x8B30;
const GL_COMPILE_STATUS: u64 = 0x8B81;
const GL_LINK_STATUS: u64 = 0x8B82;
const GL_FRAMEBUFFER: u64 = 0x8D40;
const GL_DRAW_FRAMEBUFFER: u64 = 0x8CA9;
const GL_READ_FRAMEBUFFER: u64 = 0x8CA8;
const GL_COLOR_ATTACHMENT0: u64 = 0x8CE0;
const GL_DEPTH_ATTACHMENT: u64 = 0x8D00;
const GL_FRAMEBUFFER_COMPLETE: u64 = 0x8CD5;
const GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT: u64 = 0x8CD7;
const GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS: u64 = 0x8CD8;
const GL_COLOR_BUFFER_BIT: u64 = 0x4000;
const GL_NEAREST_FILTER: u64 = 0x2600;
const GL_INVALID_ENUM: u64 = 0x0500;
const GL_COMPRESSED_RGBA_S3TC_DXT1_EXT: u64 = 0x83F1;
const GL_ETC1_RGB8_OES: u64 = 0x8D64;
const GL_DEPTH_COMPONENT24: u64 = 0x81A6;
const GL_DEPTH_COMPONENT: u64 = 0x1902;
const GL_FLOAT: u64 = 0x1406;
const GL_UNIFORM_BUFFER: u64 = 0x8A11;

fn setup() -> Win32 {
    let mut w = Win32::new();
    w.memory.reserve(SCRATCH, 0x4_0000).unwrap();
    w.memory
        .commit(SCRATCH, 0x4_0000, Protect::ReadWrite)
        .unwrap();
    nexarch_windows::set_gl567_default_framebuffer_size(&mut w, 8, 8);
    w
}

fn d(w: &mut Win32, name: &str, args: &[u64]) -> u64 {
    w.dispatch("opengl32.dll", name, args)
        .unwrap_or_else(|| panic!("dispatch opengl32!{name} unresolved (err {})", w.last_error))
}

fn f32bits(v: f32) -> u64 {
    u64::from(v.to_bits())
}

fn put_str(w: &mut Win32, addr: u64, text: &str) {
    w.memory
        .write(addr, format!("{text}\0").as_bytes())
        .unwrap();
}

fn get_str(w: &Win32, addr: u64) -> String {
    w.memory.read_cstring(addr, 8192).unwrap()
}

fn read_i32(w: &Win32, addr: u64) -> i32 {
    w.memory.read_u32(addr).unwrap() as i32
}

const VS_TEX_COLOR: &str = r"
attribute vec4 a_position;
attribute vec2 a_texCoord;
attribute vec4 a_color;
uniform mat4 CC_MVPMatrix;
varying vec4 v_fragmentColor;
varying vec2 v_texCoord;
void main()
{
    gl_Position = CC_MVPMatrix * vec4(a_position.xyz, 1.0);
    v_fragmentColor = a_color;
    v_texCoord = a_texCoord;
}
";

const FS_TEX_COLOR: &str = r"
varying vec4 v_fragmentColor;
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
void main()
{
    gl_FragColor = texture2D(CC_Texture0, v_texCoord) * v_fragmentColor;
}
";

fn shader_source(w: &mut Win32, shader: u64, src: &str, slot: u64) {
    // Source string at STR+slot, pointer array (8-byte pointers, X64 guest)
    // at ARR+slot, lengths = null (strlen path).
    let saddr = STR + slot;
    let aaddr = ARR + slot;
    put_str(w, saddr, src);
    w.memory.write_u64(aaddr, saddr).unwrap();
    d(w, "glShaderSource", &[shader, 1, aaddr, 0]);
}

fn compile_one(w: &mut Win32, ty: u64, src: &str, slot: u64) -> u64 {
    let shader = d(w, "glCreateShader", &[ty]);
    assert_ne!(shader, 0, "glCreateShader failed");
    shader_source(w, shader, src, slot);
    d(w, "glCompileShader", &[shader]);
    d(w, "glGetShaderiv", &[shader, GL_COMPILE_STATUS, OUT]);
    assert_eq!(read_i32(w, OUT), 1, "shader compile failed: {}", {
        d(w, "glGetShaderInfoLog", &[shader, 4096, OUT + 64, LOG]);
        get_str(w, LOG)
    });
    shader
}

#[test]
fn guest_texture_shader_program_and_uniforms() {
    let mut w = setup();

    // --- Phase 5: upload a 2x2 RGBA texture -------------------------------
    d(&mut w, "glGenTextures", &[1, OUT]);
    let tex = u64::from(w.memory.read_u32(OUT).unwrap());
    assert_ne!(tex, 0);
    assert_eq!(d(&mut w, "glIsTexture", &[tex]), 1);
    d(&mut w, "glBindTexture", &[GL_TEXTURE_2D, tex]);
    let pixels: [u8; 16] = [
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
    ];
    w.memory.write(DATA, &pixels).unwrap();
    d(
        &mut w,
        "glTexImage2D",
        &[
            GL_TEXTURE_2D,
            0,
            GL_RGBA8,
            2,
            2,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            DATA,
        ],
    );
    d(
        &mut w,
        "glTexParameteri",
        &[GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST],
    );
    d(
        &mut w,
        "glTexParameteri",
        &[GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST],
    );
    d(&mut w, "glGenerateMipmap", &[GL_TEXTURE_2D]);
    // Host sampling through the graphics context agrees (bottom-left red).
    let ctx = gl567_context(&mut w);
    let tex_u32 = tex as u32;
    assert_eq!(
        ctx.sample_texture_id(tex_u32, 0.25, 0.25, 0.0).unwrap(),
        Rgba8::new(255, 0, 0, 255)
    );
    assert_eq!(
        ctx.textures.get(&tex_u32).unwrap().images.len(),
        2,
        "mip generated"
    );

    // --- Phase 6: compile/link the Cocos texture-colour program -----------
    let vs = compile_one(&mut w, GL_VERTEX_SHADER, VS_TEX_COLOR, 0);
    let fs = compile_one(&mut w, GL_FRAGMENT_SHADER, FS_TEX_COLOR, 0x400);
    let prog = d(&mut w, "glCreateProgram", &[]);
    assert_ne!(prog, 0);
    d(&mut w, "glAttachShader", &[prog, vs]);
    d(&mut w, "glAttachShader", &[prog, fs]);
    d(&mut w, "glLinkProgram", &[prog]);
    d(&mut w, "glGetProgramiv", &[prog, GL_LINK_STATUS, OUT]);
    assert_eq!(read_i32(&w, OUT), 1, "link failed: {}", {
        d(&mut w, "glGetProgramInfoLog", &[prog, 4096, OUT + 64, LOG]);
        get_str(&w, LOG)
    });
    // Attribute locations follow the Cocos convention.
    put_str(&mut w, STR + 0x3000, "a_position");
    assert_eq!(d(&mut w, "glGetAttribLocation", &[prog, STR + 0x3000]), 0);
    put_str(&mut w, STR + 0x3000, "a_color");
    assert_eq!(d(&mut w, "glGetAttribLocation", &[prog, STR + 0x3000]), 1);
    put_str(&mut w, STR + 0x3000, "a_texCoord");
    assert_eq!(d(&mut w, "glGetAttribLocation", &[prog, STR + 0x3000]), 2);
    // Uniform locations + u_texture alias.
    put_str(&mut w, STR + 0x3100, "CC_MVPMatrix");
    let mvp_loc = d(&mut w, "glGetUniformLocation", &[prog, STR + 0x3100]) as u32 as i32;
    assert!(mvp_loc >= 0);
    put_str(&mut w, STR + 0x3100, "CC_Texture0");
    let tex_loc = d(&mut w, "glGetUniformLocation", &[prog, STR + 0x3100]) as u32 as i32;
    put_str(&mut w, STR + 0x3100, "u_texture");
    assert_eq!(
        d(&mut w, "glGetUniformLocation", &[prog, STR + 0x3100]) as u32 as i32,
        tex_loc
    );
    // Use + set matrix/sampler, read matrix back.
    d(&mut w, "glUseProgram", &[prog]);
    let identity: Vec<f32> = vec![
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let mbytes: Vec<u8> = identity.iter().flat_map(|f| f.to_le_bytes()).collect();
    w.memory.write(DATA + 0x100, &mbytes).unwrap();
    d(
        &mut w,
        "glUniformMatrix4fv",
        &[(mvp_loc as u32) as u64, 1, 0, DATA + 0x100],
    );
    d(&mut w, "glUniform1i", &[(tex_loc as u32) as u64, 0]);
    d(
        &mut w,
        "glGetUniformfv",
        &[prog, (mvp_loc as u32) as u64, OUT],
    );
    assert_eq!(w.memory.read_u32(OUT).unwrap(), 1.0f32.to_bits());
    assert_eq!(w.memory.read_u32(OUT + 20).unwrap(), 1.0f32.to_bits());
    // Active uniform reflection round-trips a name.
    d(
        &mut w,
        "glGetActiveUniform",
        &[prog, 0, 256, OUT + 128, OUT + 256, OUT + 260, LOG],
    );
    let active0 = get_str(&w, LOG);
    assert!(
        active0 == "CC_MVPMatrix" || active0 == "CC_Texture0",
        "{active0}"
    );

    // Precise compile rejection: sin() is outside the lowering subset.
    let bad = d(&mut w, "glCreateShader", &[GL_FRAGMENT_SHADER]);
    shader_source(
        &mut w,
        bad,
        "void main() { float x = sin(1.0); gl_FragColor = vec4(x); }",
        0x800,
    );
    d(&mut w, "glCompileShader", &[bad]);
    d(&mut w, "glGetShaderiv", &[bad, GL_COMPILE_STATUS, OUT]);
    assert_eq!(read_i32(&w, OUT), 0);
    d(
        &mut w,
        "glGetShaderInfoLog",
        &[bad, 4096, OUT + 64, LOG + 0x1000],
    );
    assert!(get_str(&w, LOG + 0x1000).contains("sin"));

    // ETC compressed upload is a precise GL error, BC1 succeeds.
    d(&mut w, "glBindTexture", &[GL_TEXTURE_2D, tex]);
    let mut bc1 = [0u8; 8];
    bc1[0..2].copy_from_slice(&0xF800u16.to_le_bytes());
    bc1[2..4].copy_from_slice(&0xF800u16.to_le_bytes());
    w.memory.write(DATA + 0x200, &bc1).unwrap();
    d(
        &mut w,
        "glCompressedTexImage2D",
        &[GL_TEXTURE_2D, 1, GL_ETC1_RGB8_OES, 4, 4, 0, 8, DATA + 0x200],
    );
    assert_eq!(d(&mut w, "glGetError", &[]), GL_INVALID_ENUM);
    assert_eq!(d(&mut w, "glGetError", &[]), 0);
    d(
        &mut w,
        "glCompressedTexImage2D",
        &[
            GL_TEXTURE_2D,
            1,
            GL_COMPRESSED_RGBA_S3TC_DXT1_EXT,
            4,
            4,
            0,
            8,
            DATA + 0x200,
        ],
    );
    assert_eq!(d(&mut w, "glGetError", &[]), 0);
}

#[test]
fn guest_fbo_completeness_blit_and_readpixels() {
    let mut w = setup();
    // Empty FBO: missing attachment.
    d(&mut w, "glGenFramebuffers", &[1, OUT]);
    let fb = u64::from(w.memory.read_u32(OUT).unwrap());
    d(&mut w, "glBindFramebuffer", &[GL_FRAMEBUFFER, fb]);
    assert_eq!(
        d(&mut w, "glCheckFramebufferStatus", &[GL_FRAMEBUFFER]),
        GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT
    );
    // Colour texture 4x4 red -> complete.
    d(&mut w, "glGenTextures", &[1, OUT]);
    let tex = u64::from(w.memory.read_u32(OUT).unwrap());
    d(&mut w, "glBindTexture", &[GL_TEXTURE_2D, tex]);
    let mut red = Vec::new();
    for _ in 0..16 {
        red.extend_from_slice(&[255, 0, 0, 255]);
    }
    w.memory.write(DATA, &red).unwrap();
    d(
        &mut w,
        "glTexImage2D",
        &[
            GL_TEXTURE_2D,
            0,
            GL_RGBA8,
            4,
            4,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            DATA,
        ],
    );
    d(
        &mut w,
        "glFramebufferTexture2D",
        &[GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0],
    );
    assert_eq!(
        d(&mut w, "glCheckFramebufferStatus", &[GL_FRAMEBUFFER]),
        GL_FRAMEBUFFER_COMPLETE
    );
    // Mismatched depth texture -> incomplete dimensions.
    d(&mut w, "glGenTextures", &[1, OUT]);
    let dtex = u64::from(w.memory.read_u32(OUT).unwrap());
    d(&mut w, "glBindTexture", &[GL_TEXTURE_2D, dtex]);
    w.memory.write(DATA, &[0u8; 16]).unwrap();
    d(
        &mut w,
        "glTexImage2D",
        &[
            GL_TEXTURE_2D,
            0,
            GL_DEPTH_COMPONENT24,
            2,
            2,
            0,
            GL_DEPTH_COMPONENT,
            GL_FLOAT,
            DATA,
        ],
    );
    d(
        &mut w,
        "glFramebufferTexture2D",
        &[GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_TEXTURE_2D, dtex, 0],
    );
    assert_eq!(
        d(&mut w, "glCheckFramebufferStatus", &[GL_FRAMEBUFFER]),
        GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS
    );
    // Detach depth (texture 0) -> complete again.
    d(
        &mut w,
        "glFramebufferTexture2D",
        &[GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_TEXTURE_2D, 0, 0],
    );
    assert_eq!(
        d(&mut w, "glCheckFramebufferStatus", &[GL_FRAMEBUFFER]),
        GL_FRAMEBUFFER_COMPLETE
    );
    // Blit FBO -> default framebuffer, then ReadPixels at the guest.
    d(&mut w, "glBindFramebuffer", &[GL_READ_FRAMEBUFFER, fb]);
    d(&mut w, "glBindFramebuffer", &[GL_DRAW_FRAMEBUFFER, 0]);
    d(
        &mut w,
        "glBlitFramebuffer",
        &[
            0,
            0,
            4,
            4,
            0,
            0,
            4,
            4,
            GL_COLOR_BUFFER_BIT,
            GL_NEAREST_FILTER,
        ],
    );
    d(
        &mut w,
        "glReadPixels",
        &[0, 0, 2, 2, GL_RGBA, GL_UNSIGNED_BYTE, DATA + 0x400],
    );
    let mut buf = vec![0u8; 16];
    w.memory.read(DATA + 0x400, &mut buf).unwrap();
    assert_eq!(&buf[0..4], &[255, 0, 0, 255]);
    assert_eq!(&buf[12..16], &[255, 0, 0, 255]);
    let _ = (GL_LINEAR, f32bits(1.0));
}

#[test]
fn guest_pixelstore_sampler_and_uniform_blocks() {
    let mut w = setup();
    // PixelStore: 2x1 RGB rows padded to 4 texels.
    d(&mut w, "glPixelStorei", &[GL_UNPACK_ALIGNMENT, 4]);
    d(&mut w, "glPixelStorei", &[GL_UNPACK_ROW_LENGTH, 4]);
    d(&mut w, "glGenTextures", &[1, OUT]);
    let tex = u64::from(w.memory.read_u32(OUT).unwrap());
    d(&mut w, "glBindTexture", &[GL_TEXTURE_2D, tex]);
    let mut row = vec![255, 0, 0, 0, 255, 0];
    row.resize(12, 0xEE);
    w.memory.write(DATA, &row).unwrap();
    d(
        &mut w,
        "glTexImage2D",
        &[
            GL_TEXTURE_2D,
            0,
            0x8051,
            2,
            1,
            0,
            GL_RGB,
            GL_UNSIGNED_BYTE,
            DATA,
        ],
    );
    d(
        &mut w,
        "glTexParameteri",
        &[GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST],
    );
    d(
        &mut w,
        "glTexParameteri",
        &[GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST],
    );
    d(
        &mut w,
        "glTexParameteri",
        &[GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE],
    );
    // Sampler object with REPEAT overrides the texture wrap at sample time.
    d(&mut w, "glGenSamplers", &[1, OUT]);
    let sampler = u64::from(w.memory.read_u32(OUT).unwrap());
    d(
        &mut w,
        "glSamplerParameteri",
        &[sampler, GL_TEXTURE_WRAP_S, GL_REPEAT],
    );
    d(
        &mut w,
        "glSamplerParameteri",
        &[sampler, GL_TEXTURE_MAG_FILTER, GL_NEAREST],
    );
    d(&mut w, "glBindSampler", &[0, sampler]);
    let ctx = gl567_context(&mut w);
    assert_eq!(
        ctx.sample_bound_at(0, 1.25, 0.5, 0.0).unwrap(),
        Rgba8::new(255, 0, 0, 255),
        "sampler REPEAT wins: u=1.25 wraps to the red texel"
    );
    d(&mut w, "glBindSampler", &[0, 0]);

    // Uniform block over the UBO subset.
    let vs = compile_one(
        &mut w,
        GL_VERTEX_SHADER,
        r"
attribute vec4 a_position;
uniform mat4 CC_MVPMatrix;
uniform Lights { vec4 u_ambientColor; vec4 u_diffuseColor; } lights;
varying vec4 v_fragmentColor;
void main() {
    gl_Position = CC_MVPMatrix * vec4(a_position.xyz, 1.0);
    v_fragmentColor = vec4(1.0);
}
",
        0xC00,
    );
    let fs = compile_one(
        &mut w,
        GL_FRAGMENT_SHADER,
        "varying vec4 v_fragmentColor;\nvoid main() { gl_FragColor = v_fragmentColor; }",
        0x1000,
    );
    let prog = d(&mut w, "glCreateProgram", &[]);
    d(&mut w, "glAttachShader", &[prog, vs]);
    d(&mut w, "glAttachShader", &[prog, fs]);
    d(&mut w, "glLinkProgram", &[prog]);
    put_str(&mut w, STR + 0x3200, "Lights");
    let block_index = d(&mut w, "glGetUniformBlockIndex", &[prog, STR + 0x3200]);
    assert_eq!(block_index, 0);
    d(&mut w, "glUniformBlockBinding", &[prog, block_index, 0]);
    d(&mut w, "glGenBuffers", &[1, OUT]);
    let buffer = u64::from(w.memory.read_u32(OUT).unwrap());
    assert_ne!(buffer, 0);
    d(&mut w, "glBindBuffer", &[GL_UNIFORM_BUFFER, buffer]);
    let mut block_data = vec![0f32; 8];
    block_data[0] = 0.25;
    let bytes: Vec<u8> = block_data.iter().flat_map(|f| f.to_le_bytes()).collect();
    w.memory.write(DATA + 0x800, &bytes).unwrap();
    d(
        &mut w,
        "glBufferData",
        &[GL_UNIFORM_BUFFER, bytes.len() as u64, DATA + 0x800, 0],
    );
    d(&mut w, "glBindBufferBase", &[GL_UNIFORM_BUFFER, 0, buffer]);
    let ctx = gl567_context(&mut w);
    assert_eq!(
        ctx.uniform_block_field_f32(prog as u32, block_index as u32, "u_ambientColor")
            .unwrap(),
        0.25
    );
    let _ = f32bits(0.0);
}
