//! Phases 5–7 guest dispatch: `opengl32.dll` texture/sampler (Phase 5),
//! shader/GLSL (Phase 6) and framebuffer/renderbuffer (Phase 7) entry
//! points, decoded from guest memory and lowered to the CPU
//! [`nexarch_graphics::gl::GlContext`] in `nexarch-graphics`.
//!
//! Registration: the Phase-1 export matrix in [`crate::opengl`] points the
//! overlapping names at the thunks here (they are registered first, so
//! `Win32::dispatch` resolves them before the Phase-9/10 supplement in
//! [`crate::glcompat`]); every other Phase 5–7 name has a matrix row here.
//! The context is created lazily on first use (256×256 default
//! framebuffer; resize with [`set_gl567_default_framebuffer_size`]) and
//! lives on `win32.gl567`. Object bindings are mirrored into the Phase-1
//! manager state (`win32.opengl`) when a WGL context is current, so
//! Phase-1 queries (`glGetIntegerv(GL_FRAMEBUFFER_BINDING)`, …) stay
//! consistent. GL errors are recorded both in the graphics context queue
//! (via its `finish`) and in the Phase-1 sticky error word that
//! `glGetError` drains.
//!
//! Argument convention (the crate's `[u64]` dispatch model): integer/enum
//! args in the low 32 bits, `f32` args as IEEE bits in the low 32 bits,
//! `f64` (`glClearDepth`) in the full slot, pointers as guest addresses.
//! Pointer *arrays* (`GLuint*`, `GLint*`, …) use fixed 4-byte elements;
//! `char**` (shader sources) uses the guest pointer size.

use nexarch_common::GuestMemory;
use nexarch_graphics::gl::{GL_TEXTURE_2D, GlContext, GlError, GlResult};

use crate::api::Win32;

// ---------------------------------------------------------------------------
// Context access + guest-memory helpers
// ---------------------------------------------------------------------------

/// The Phase 5–7 CPU GL context for this process (created lazily).
pub fn gl567_context(win32: &mut Win32) -> &mut GlContext {
    ctx_of(&mut win32.gl567)
}

/// Field-split context access (lets call sites borrow `win32.gl567` and
/// `win32.opengl` disjointly in one expression).
fn ctx_of(slot: &mut Option<GlContext>) -> &mut GlContext {
    slot.get_or_insert_with(|| GlContext::new(256, 256))
}

/// Resize the CPU default framebuffer backing `glReadPixels`/copies when
/// no FBO is bound. Host/test setup; guests size their own FBOs.
pub fn set_gl567_default_framebuffer_size(win32: &mut Win32, width: u32, height: u32) {
    gl567_context(win32).resize_default_framebuffer(width, height);
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn u32arg(args: &[u64], index: usize) -> u32 {
    arg(args, index) as u32
}

fn i32arg(args: &[u64], index: usize) -> i32 {
    arg(args, index) as u32 as i32
}

fn f32arg(args: &[u64], index: usize) -> f32 {
    f32::from_bits(arg(args, index) as u32)
}

fn boolarg(args: &[u64], index: usize) -> bool {
    arg(args, index) != 0
}

/// Record a dispatch-layer error (unreadable guest pointer etc.) in the
/// Phase-1 sticky GL error word and return 0.
fn fail(win32: &mut Win32, error: GlError) -> u64 {
    win32.opengl.record_error(error.code);
    0
}

/// Run a context operation: on failure also mirror the GL error code into
/// the Phase-1 sticky word (`glGetError` reads that one).
fn done<T>(manager: &mut crate::opengl::OpenGlManager, result: GlResult<T>) -> Option<T> {
    match result {
        Ok(v) => Some(v),
        Err(e) => {
            manager.record_error(e.code);
            None
        }
    }
}

fn ret0(manager: &mut crate::opengl::OpenGlManager, result: GlResult<()>) -> u64 {
    match done(manager, result) {
        Some(()) => 0,
        None => 0,
    }
}

fn ptr_size(win32: &Win32) -> usize {
    win32.arch().bytes() as usize
}

const MAX_GUEST_READ: usize = 512 * 1024 * 1024;
const MAX_SHADER_COUNT: usize = 1024;

fn read_bytes(win32: &Win32, ptr: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if ptr == 0 || len > MAX_GUEST_READ {
        return None;
    }
    let mut buf = vec![0u8; len];
    win32.memory.read(ptr, &mut buf).ok()?;
    Some(buf)
}

fn write_bytes(win32: &mut Win32, ptr: u64, bytes: &[u8]) -> bool {
    if ptr == 0 {
        return false;
    }
    win32.memory.write(ptr, bytes).is_ok()
}

fn read_u32s(win32: &Win32, ptr: u64, count: usize) -> Option<Vec<u32>> {
    let bytes = read_bytes(win32, ptr, count.checked_mul(4)?)?;
    Some(
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    )
}

fn read_i32s(win32: &Win32, ptr: u64, count: usize) -> Option<Vec<i32>> {
    read_u32s(win32, ptr, count).map(|v| v.into_iter().map(|x| x as i32).collect())
}

fn read_f32s(win32: &Win32, ptr: u64, count: usize) -> Option<Vec<f32>> {
    read_u32s(win32, ptr, count).map(|v| v.into_iter().map(f32::from_bits).collect::<Vec<f32>>())
}

fn write_u32s(win32: &mut Win32, ptr: u64, values: &[u32]) -> bool {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    write_bytes(win32, ptr, &bytes)
}

fn write_i32s(win32: &mut Win32, ptr: u64, values: &[i32]) -> bool {
    let values: Vec<u32> = values.iter().map(|v| *v as u32).collect();
    write_u32s(win32, ptr, &values)
}

fn write_f32s(win32: &mut Win32, ptr: u64, values: &[f32]) -> bool {
    let values: Vec<u32> = values.iter().map(|v| v.to_bits()).collect();
    write_u32s(win32, ptr, &values)
}

fn read_cstring(win32: &Win32, ptr: u64, max: usize) -> Option<String> {
    if ptr == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..max as u64 {
        match win32.memory.read_u8(ptr + i) {
            Ok(0) => return Some(String::from_utf8_lossy(&out).into_owned()),
            Ok(b) => out.push(b),
            Err(_) => return None,
        }
    }
    None
}

fn read_ptr_array(win32: &Win32, ptr: u64, count: usize) -> Option<Vec<u64>> {
    let stride = ptr_size(win32);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let at = ptr.checked_add((i * stride) as u64)?;
        let v = if stride == 4 {
            u64::from(win32.memory.read_u32(at).ok()?)
        } else {
            win32.memory.read_u64(at).ok()?
        };
        out.push(v);
    }
    Some(out)
}

fn write_info_log(win32: &mut Win32, bufsize: usize, length_ptr: u64, buf_ptr: u64, log: &str) {
    if bufsize == 0 || buf_ptr == 0 {
        if length_ptr != 0 {
            let _ = write_i32s(win32, length_ptr, &[0]);
        }
        return;
    }
    let bytes = log.as_bytes();
    let written = bytes.len().min(bufsize - 1);
    let _ = write_bytes(win32, buf_ptr, &bytes[..written]);
    let _ = write_bytes(win32, buf_ptr + written as u64, &[0]);
    if length_ptr != 0 {
        let _ = write_i32s(win32, length_ptr, &[written as i32]);
    }
}

/// Mirror graphics-context bindings into the Phase-1 manager context (when
/// one is current) so Phase-1 queries observe Phase 5–7 objects.
fn sync_phase1(win32: &mut Win32) {
    let Some(ctx) = win32.gl567.as_ref() else {
        return;
    };
    let textures: std::collections::BTreeSet<u32> = ctx.textures.keys().copied().collect();
    let bound_tex2d = ctx.bound_texture(GL_TEXTURE_2D);
    let draw_fb = ctx.bound_draw_framebuffer;
    let read_fb = ctx.bound_read_framebuffer;
    let bound_rb = ctx.bound_renderbuffer;
    let mut fbs: std::collections::BTreeMap<u32, crate::opengl::FramebufferObject> =
        std::collections::BTreeMap::new();
    for (id, fb) in &ctx.framebuffers {
        let mut object = crate::opengl::FramebufferObject::new(*id);
        for (token, att) in &fb.color {
            let converted = match att {
                nexarch_graphics::gl_fbo::GlAttachment::Texture { texture, .. } => {
                    Some(crate::opengl::Attachment::Texture(*texture))
                }
                nexarch_graphics::gl_fbo::GlAttachment::Renderbuffer(rb) => {
                    Some(crate::opengl::Attachment::Renderbuffer(*rb))
                }
                nexarch_graphics::gl_fbo::GlAttachment::None => None,
            };
            if let Some(c) = converted {
                object.attachments.insert(*token, c);
            }
        }
        let insert = |object: &mut crate::opengl::FramebufferObject,
                      token: u32,
                      att: nexarch_graphics::gl_fbo::GlAttachment| {
            let converted = match att {
                nexarch_graphics::gl_fbo::GlAttachment::Texture { texture, .. } => {
                    Some(crate::opengl::Attachment::Texture(texture))
                }
                nexarch_graphics::gl_fbo::GlAttachment::Renderbuffer(rb) => {
                    Some(crate::opengl::Attachment::Renderbuffer(rb))
                }
                nexarch_graphics::gl_fbo::GlAttachment::None => None,
            };
            if let Some(c) = converted {
                object.attachments.insert(token, c);
            }
        };
        insert(&mut object, crate::opengl::GL_DEPTH_ATTACHMENT, fb.depth);
        insert(
            &mut object,
            crate::opengl::GL_STENCIL_ATTACHMENT,
            fb.stencil,
        );
        insert(
            &mut object,
            crate::opengl::GL_DEPTH_STENCIL_ATTACHMENT,
            fb.depth_stencil,
        );
        fbs.insert(*id, object);
    }
    let mut rbs: std::collections::BTreeMap<u32, crate::opengl::RenderbufferObject> =
        std::collections::BTreeMap::new();
    for (id, rb) in &ctx.renderbuffers {
        let mut object = crate::opengl::RenderbufferObject::new(*id);
        object.internal_format = rb.internal_format;
        object.width = rb.width as i32;
        object.height = rb.height as i32;
        rbs.insert(*id, object);
    }
    let pixel_store: Vec<(u32, i32)> = [
        nexarch_graphics::gl::GL_UNPACK_SWAP_BYTES,
        nexarch_graphics::gl::GL_UNPACK_LSB_FIRST,
        nexarch_graphics::gl::GL_UNPACK_ROW_LENGTH,
        nexarch_graphics::gl::GL_UNPACK_SKIP_ROWS,
        nexarch_graphics::gl::GL_UNPACK_SKIP_PIXELS,
        nexarch_graphics::gl::GL_UNPACK_ALIGNMENT,
        nexarch_graphics::gl::GL_PACK_SWAP_BYTES,
        nexarch_graphics::gl::GL_PACK_LSB_FIRST,
        nexarch_graphics::gl::GL_PACK_ROW_LENGTH,
        nexarch_graphics::gl::GL_PACK_SKIP_ROWS,
        nexarch_graphics::gl::GL_PACK_SKIP_PIXELS,
        nexarch_graphics::gl::GL_PACK_ALIGNMENT,
    ]
    .iter()
    .filter_map(|&p| ctx.get_pixel_storei(p).ok().map(|v| (p, v)))
    .collect();

    if let Some(handle) = win32.opengl.current_context() {
        if let Some(gctx) = win32.opengl.context_mut(handle) {
            gctx.textures = textures;
            gctx.bound_texture_2d = bound_tex2d;
            gctx.draw_framebuffer = draw_fb;
            gctx.read_framebuffer = read_fb;
            gctx.bound_renderbuffer = bound_rb;
            gctx.framebuffers = fbs;
            gctx.renderbuffers = rbs;
            for (pname, value) in pixel_store {
                gctx.pixel_store.insert(pname, value);
            }
        }
    }
}

fn component_bytes(ty: u32) -> Option<usize> {
    use nexarch_graphics::gl::*;
    Some(match ty {
        GL_BYTE | GL_UNSIGNED_BYTE => 1,
        GL_SHORT | GL_UNSIGNED_SHORT | GL_HALF_FLOAT | GL_UNSIGNED_SHORT_5_6_5 => 2,
        GL_INT | GL_UNSIGNED_INT | GL_FLOAT | GL_UNSIGNED_INT_24_8 => 4,
        _ => return None,
    })
}

/// Bytes a guest must supply for an uncompressed upload under the current
/// unpack state (mirrors the graphics decoder's layout).
fn client_need(
    ctx: &GlContext,
    width: u32,
    height: u32,
    depth: u32,
    format: u32,
    ty: u32,
) -> Option<usize> {
    use nexarch_graphics::gl::*;
    let comps = client_components(format).ok()?;
    if ty == GL_UNSIGNED_SHORT_5_6_5 {
        let bpp = 2usize;
        let row_texels = if ctx.pixel_store.unpack_row_length > 0 {
            ctx.pixel_store.unpack_row_length as usize
        } else {
            width as usize
        };
        let row_bytes = align_up(
            row_texels * bpp,
            ctx.pixel_store.unpack_alignment.max(1) as usize,
        );
        let need = ctx.pixel_store.unpack_skip_rows.max(0) as usize * row_bytes
            + height.max(1).saturating_sub(1) as usize * row_bytes
            + ctx.pixel_store.unpack_skip_pixels.max(0) as usize * bpp
            + width as usize * bpp
            + depth.max(1).saturating_sub(1) as usize * height.max(1) as usize * row_bytes;
        return Some(need);
    }
    let bpp = comps * component_bytes(ty)?;
    let row_texels = if ctx.pixel_store.unpack_row_length > 0 {
        ctx.pixel_store.unpack_row_length as usize
    } else {
        width as usize
    };
    let row_bytes = align_up(
        row_texels * bpp,
        ctx.pixel_store.unpack_alignment.max(1) as usize,
    );
    let need = ctx.pixel_store.unpack_skip_rows.max(0) as usize * row_bytes
        + height.max(1).saturating_sub(1) as usize * row_bytes
        + ctx.pixel_store.unpack_skip_pixels.max(0) as usize * bpp
        + width as usize * bpp
        + depth.max(1).saturating_sub(1) as usize * height.max(1) as usize * row_bytes;
    Some(need)
}

fn align_up(value: usize, alignment: usize) -> usize {
    if alignment <= 1 {
        value
    } else {
        value.div_ceil(alignment) * alignment
    }
}

fn read_client_data(
    win32: &mut Win32,
    ptr: u64,
    width: i32,
    height: i32,
    depth: i32,
    format: u32,
    ty: u32,
    internal: u32,
) -> Option<Vec<u8>> {
    if ptr == 0 {
        return Some(Vec::new());
    }
    let (w, h, d) = (
        width.max(0) as u32,
        height.max(1) as u32,
        depth.max(1) as u32,
    );
    let need = match nexarch_graphics::gl::gl_internal_format_info(internal) {
        Some(info) if info.base.is_compressed() => {
            nexarch_graphics::gl::bc_level_bytes(info.base, w, h, d)?
        }
        _ => {
            let ctx = gl567_context(win32);
            client_need(ctx, w, h, d, format, ty)?
        }
    };
    read_bytes(win32, ptr, need)
}

// ---------------------------------------------------------------------------
// Phase 5: textures and samplers
// ---------------------------------------------------------------------------

pub fn gl_gen_textures(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glGenTextures count must be non-negative"),
        );
    }
    let ids = match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).gen_textures(count as u32),
    ) {
        Some(v) => v,
        None => return 0,
    };
    let _ = write_u32s(win32, ptr, &ids);
    sync_phase1(win32);
    0
}

pub fn gl_delete_textures(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glDeleteTextures count must be non-negative"),
        );
    }
    let ids = read_u32s(win32, ptr, count as usize).unwrap_or_default();
    let _ = done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).delete_textures(&ids),
    );
    sync_phase1(win32);
    0
}

pub fn gl_bind_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).bind_texture(u32arg(args, 0), u32arg(args, 1));
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_is_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_texture(u32arg(args, 0)))
}

pub fn gl_active_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).active_texture(u32arg(args, 0)),
    )
}

pub fn gl_tex_image_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    tex_image_common(win32, args, 1)
}

pub fn gl_tex_image_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    tex_image_common(win32, args, 2)
}

pub fn gl_tex_image_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    tex_image_common(win32, args, 3)
}

fn tex_image_common(win32: &mut Win32, args: &[u64], dims: u32) -> u64 {
    let target = u32arg(args, 0);
    let level = i32arg(args, 1);
    let internal = u32arg(args, 2);
    let (w, h, d, border_i, format_i, ty_i, pixels_i) = match dims {
        1 => (i32arg(args, 3), 1, 1, 4, 5, 6, 7),
        2 => (i32arg(args, 3), i32arg(args, 4), 1, 5, 6, 7, 8),
        _ => (
            i32arg(args, 3),
            i32arg(args, 4),
            i32arg(args, 5),
            6,
            7,
            8,
            9,
        ),
    };
    let border = i32arg(args, border_i);
    let format = u32arg(args, format_i);
    let ty = u32arg(args, ty_i);
    let ptr = arg(args, pixels_i);
    let data = if ptr == 0 {
        None
    } else {
        match read_client_data(win32, ptr, w, h, d, format, ty, internal) {
            Some(bytes) => Some(bytes),
            None => {
                return fail(
                    win32,
                    GlError::invalid_value(format!(
                        "guest pixel pointer {ptr:#x} for TexImage is unreadable or the image is too large"
                    )),
                );
            }
        }
    };
    let ctx = gl567_context(win32);
    let r = match dims {
        1 => ctx.tex_image_1d(
            target,
            level,
            internal,
            w,
            border,
            format,
            ty,
            data.as_deref(),
        ),
        2 => ctx.tex_image_2d(
            target,
            level,
            internal,
            w,
            h,
            border,
            format,
            ty,
            data.as_deref(),
        ),
        _ => ctx.tex_image_3d(
            target,
            level,
            internal,
            w,
            h,
            d,
            border,
            format,
            ty,
            data.as_deref(),
        ),
    };
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_sub_image_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    tex_sub_common(win32, args, 1)
}

pub fn gl_tex_sub_image_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    tex_sub_common(win32, args, 2)
}

pub fn gl_tex_sub_image_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    tex_sub_common(win32, args, 3)
}

fn tex_sub_common(win32: &mut Win32, args: &[u64], dims: u32) -> u64 {
    let target = u32arg(args, 0);
    let level = i32arg(args, 1);
    let (xoff, yoff, zoff, w, h, d, format_i, ty_i, pixels_i) = match dims {
        1 => (i32arg(args, 2), 0, 0, i32arg(args, 3), 1, 1, 4, 5, 6),
        2 => (
            i32arg(args, 2),
            i32arg(args, 3),
            0,
            i32arg(args, 4),
            i32arg(args, 5),
            1,
            6,
            7,
            8,
        ),
        _ => (
            i32arg(args, 2),
            i32arg(args, 3),
            i32arg(args, 4),
            i32arg(args, 5),
            i32arg(args, 6),
            i32arg(args, 7),
            8,
            9,
            10,
        ),
    };
    let format = u32arg(args, format_i);
    let ty = u32arg(args, ty_i);
    let ptr = arg(args, pixels_i);
    let bound_internal = {
        let ctx = gl567_context(win32);
        let bound = ctx.bound_texture(target);
        ctx.textures
            .get(&bound)
            .and_then(|t| t.internal_format)
            .unwrap_or(nexarch_graphics::gl::GL_RGBA8)
    };
    let data = match read_client_data(win32, ptr, w, h, d, format, ty, bound_internal) {
        Some(b) if ptr != 0 => b,
        _ => {
            if ptr == 0 {
                Vec::new()
            } else {
                return fail(
                    win32,
                    GlError::invalid_value(format!(
                        "guest pixel pointer {ptr:#x} for TexSubImage is unreadable"
                    )),
                );
            }
        }
    };
    let ctx = gl567_context(win32);
    let r = match dims {
        1 => ctx.tex_sub_image_1d(target, level, xoff, w, format, ty, &data),
        2 => ctx.tex_sub_image_2d(target, level, xoff, yoff, w, h, format, ty, &data),
        _ => ctx.tex_sub_image_3d(target, level, xoff, yoff, zoff, w, h, d, format, ty, &data),
    };
    ret0(&mut win32.opengl, r)
}

pub fn gl_copy_tex_image_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, level, internalformat, width, border, x, y
    let r = gl567_context(win32).copy_tex_image_1d(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
        i32arg(args, 6),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_copy_tex_image_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, level, internalformat, x, y, width, height, border
    let r = gl567_context(win32).copy_tex_image_2d(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 5),
        i32arg(args, 6),
        i32arg(args, 7),
        i32arg(args, 3),
        i32arg(args, 4),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_copy_tex_sub_image_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, level, xoffset, x, y, width
    let r = gl567_context(win32).copy_tex_sub_image_1d(
        u32arg(args, 0),
        i32arg(args, 1),
        i32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_copy_tex_sub_image_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, level, xoffset, yoffset, x, y, width, height
    let r = gl567_context(win32).copy_tex_sub_image_2d(
        u32arg(args, 0),
        i32arg(args, 1),
        i32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
        i32arg(args, 6),
        i32arg(args, 7),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_copy_tex_sub_image_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, level, xoffset, yoffset, zoffset, x, y, width, height
    let r = gl567_context(win32).copy_tex_sub_image_3d(
        u32arg(args, 0),
        i32arg(args, 1),
        i32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
        i32arg(args, 6),
        i32arg(args, 7),
        i32arg(args, 8),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_compressed_tex_image_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    compressed_image_common(win32, args, 1)
}

pub fn gl_compressed_tex_image_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    compressed_image_common(win32, args, 2)
}

pub fn gl_compressed_tex_image_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    compressed_image_common(win32, args, 3)
}

fn compressed_image_common(win32: &mut Win32, args: &[u64], dims: u32) -> u64 {
    let target = u32arg(args, 0);
    let level = i32arg(args, 1);
    let internal = u32arg(args, 2);
    let (w, h, d, border_i, size_i, data_i) = match dims {
        1 => (i32arg(args, 3), 1, 1, 4, 5, 6),
        2 => (i32arg(args, 3), i32arg(args, 4), 1, 5, 6, 7),
        _ => (i32arg(args, 3), i32arg(args, 4), i32arg(args, 5), 6, 7, 8),
    };
    let border = i32arg(args, border_i);
    let size = i32arg(args, size_i);
    let ptr = arg(args, data_i);
    if size < 0 {
        return fail(
            win32,
            GlError::invalid_value("compressed imageSize must be non-negative"),
        );
    }
    let data = match read_bytes(win32, ptr, size as usize) {
        Some(b) => b,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "guest compressed-data pointer {ptr:#x} is unreadable"
                )),
            );
        }
    };
    let ctx = gl567_context(win32);
    let r = match dims {
        1 => ctx.compressed_tex_image_1d(target, level, internal, w, border, &data),
        2 => ctx.compressed_tex_image_2d(target, level, internal, w, h, border, &data),
        _ => ctx.compressed_tex_image_3d(target, level, internal, w, h, d, border, &data),
    };
    ret0(&mut win32.opengl, r)
}

pub fn gl_compressed_tex_sub_image_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    compressed_sub_common(win32, args, 1)
}

pub fn gl_compressed_tex_sub_image_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    compressed_sub_common(win32, args, 2)
}

pub fn gl_compressed_tex_sub_image_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    compressed_sub_common(win32, args, 3)
}

fn compressed_sub_common(win32: &mut Win32, args: &[u64], dims: u32) -> u64 {
    let target = u32arg(args, 0);
    let level = i32arg(args, 1);
    let (xoff, yoff, zoff, w, h, d, format_i, size_i, data_i) = match dims {
        1 => (i32arg(args, 2), 0, 0, i32arg(args, 3), 1, 1, 4, 5, 6),
        2 => (
            i32arg(args, 2),
            i32arg(args, 3),
            0,
            i32arg(args, 4),
            i32arg(args, 5),
            1,
            6,
            7,
            8,
        ),
        _ => (
            i32arg(args, 2),
            i32arg(args, 3),
            i32arg(args, 4),
            i32arg(args, 5),
            i32arg(args, 6),
            i32arg(args, 7),
            8,
            9,
            10,
        ),
    };
    let format = u32arg(args, format_i);
    let size = i32arg(args, size_i);
    let ptr = arg(args, data_i);
    if size < 0 {
        return fail(
            win32,
            GlError::invalid_value("compressed imageSize must be non-negative"),
        );
    }
    let data = match read_bytes(win32, ptr, size as usize) {
        Some(b) => b,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "guest compressed-data pointer {ptr:#x} is unreadable"
                )),
            );
        }
    };
    let ctx = gl567_context(win32);
    let r = match dims {
        1 => ctx.compressed_tex_sub_image_1d(target, level, xoff, w, format, &data),
        2 => ctx.compressed_tex_sub_image_2d(target, level, xoff, yoff, w, h, format, &data),
        _ => {
            ctx.compressed_tex_sub_image_3d(target, level, xoff, yoff, zoff, w, h, d, format, &data)
        }
    };
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_storage_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_storage_1d(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_storage_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_storage_2d(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_storage_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_storage_3d(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_image_2d_multisample(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_image_2d_multisample(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        boolarg(args, 5),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_image_1d_multisample(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_image_1d_multisample(
        u32arg(args, 0),
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
        boolarg(args, 4),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_storage_2d_multisample(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_storage_2d_multisample(
        u32arg(args, 0),
        i32arg(args, 1),
        i32arg(args, 2),
        u32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_generate_mipmap(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).generate_mipmap(u32arg(args, 0)),
    )
}

fn is_vec4_pname(pname: u32) -> bool {
    use nexarch_graphics::gl::*;
    matches!(pname, GL_TEXTURE_BORDER_COLOR | GL_TEXTURE_SWIZZLE_RGBA)
}

pub fn gl_tex_parameteri(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_parameteri(u32arg(args, 0), u32arg(args, 1), i32arg(args, 2));
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_parameterf(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).tex_parameterf(u32arg(args, 0), u32arg(args, 1), f32arg(args, 2));
    ret0(&mut win32.opengl, r)
}

pub fn gl_tex_parameteriv(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = u32arg(args, 0);
    let pname = u32arg(args, 1);
    let ptr = arg(args, 2);
    let count = if is_vec4_pname(pname) { 4 } else { 1 };
    let values = match read_i32s(win32, ptr, count) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!("guest parameter pointer {ptr:#x} is unreadable")),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).tex_parameteriv(target, pname, &values),
    )
}

pub fn gl_tex_parameterfv(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = u32arg(args, 0);
    let pname = u32arg(args, 1);
    let ptr = arg(args, 2);
    let count = if is_vec4_pname(pname) { 4 } else { 1 };
    let values = match read_f32s(win32, ptr, count) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!("guest parameter pointer {ptr:#x} is unreadable")),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).tex_parameterfv(target, pname, &values),
    )
}

pub fn gl_get_tex_parameteriv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_tex_parameteriv(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(values) => {
            let _ = write_i32s(win32, arg(args, 2), &values);
            0
        }
        None => 0,
    }
}

pub fn gl_get_tex_parameterfv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_tex_parameterfv(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(values) => {
            let _ = write_f32s(win32, arg(args, 2), &values);
            0
        }
        None => 0,
    }
}

pub fn gl_get_tex_parameteruiv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_tex_parameteriv(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(values) => {
            let values: Vec<u32> = values.into_iter().map(|v| v as u32).collect();
            let _ = write_u32s(win32, arg(args, 2), &values);
            0
        }
        None => 0,
    }
}

pub fn gl_pixel_storei(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).pixel_storei(u32arg(args, 0), i32arg(args, 1));
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_pixel_storef(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).pixel_storef(u32arg(args, 0), f32arg(args, 1)),
    )
}

pub fn gl_get_tex_image(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 4);
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_tex_image(
            u32arg(args, 0),
            i32arg(args, 1),
            u32arg(args, 2),
            u32arg(args, 3),
        ),
    ) {
        Some(bytes) => {
            let _ = write_bytes(win32, ptr, &bytes);
            0
        }
        None => 0,
    }
}

pub fn gl_bind_image_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).bind_image_texture(
        u32arg(args, 0),
        u32arg(args, 1),
        i32arg(args, 2),
        boolarg(args, 3),
        i32arg(args, 4),
        u32arg(args, 5),
        u32arg(args, 6),
    );
    ret0(&mut win32.opengl, r)
}

// Samplers.

pub fn gl_gen_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glGenSamplers count must be non-negative"),
        );
    }
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).gen_samplers(count as u32),
    ) {
        Some(ids) => {
            let _ = write_u32s(win32, arg(args, 1), &ids);
            0
        }
        None => 0,
    }
}

pub fn gl_delete_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glDeleteSamplers count must be non-negative"),
        );
    }
    let ids = read_u32s(win32, arg(args, 1), count as usize).unwrap_or_default();
    gl567_context(win32).delete_samplers(&ids);
    0
}

pub fn gl_bind_sampler(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).bind_sampler(u32arg(args, 0), u32arg(args, 1)),
    )
}

pub fn gl_is_sampler(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_sampler(u32arg(args, 0)))
}

pub fn gl_sampler_parameteri(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).sampler_parameteri(
            u32arg(args, 0),
            u32arg(args, 1),
            i32arg(args, 2),
        ),
    )
}

pub fn gl_sampler_parameterf(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).sampler_parameterf(
            u32arg(args, 0),
            u32arg(args, 1),
            f32arg(args, 2),
        ),
    )
}

pub fn gl_sampler_parameteriv(win32: &mut Win32, args: &[u64]) -> u64 {
    let pname = u32arg(args, 1);
    let count = if is_vec4_pname(pname) { 4 } else { 1 };
    let values = match read_i32s(win32, arg(args, 2), count) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value("guest sampler parameter pointer is unreadable"),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).sampler_parameteriv(u32arg(args, 0), pname, &values),
    )
}

pub fn gl_sampler_parameterfv(win32: &mut Win32, args: &[u64]) -> u64 {
    let pname = u32arg(args, 1);
    let count = if is_vec4_pname(pname) { 4 } else { 1 };
    let values = match read_f32s(win32, arg(args, 2), count) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value("guest sampler parameter pointer is unreadable"),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).sampler_parameterfv(u32arg(args, 0), pname, &values),
    )
}

pub fn gl_get_sampler_parameteriv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_sampler_parameteri(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(v) => {
            let _ = write_i32s(win32, arg(args, 2), &[v]);
            0
        }
        None => 0,
    }
}

pub fn gl_get_sampler_parameterfv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_sampler_parameterf(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(v) => {
            let _ = write_f32s(win32, arg(args, 2), &[v]);
            0
        }
        None => 0,
    }
}

// ---------------------------------------------------------------------------
// Phase 6: shaders and programs
// ---------------------------------------------------------------------------

pub fn gl_create_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).create_shader(u32arg(args, 0)),
    ) {
        Some(id) => u64::from(id),
        None => 0,
    }
}

pub fn gl_shader_source(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = u32arg(args, 0);
    let count = i32arg(args, 1);
    let strings_ptr = arg(args, 2);
    let lengths_ptr = arg(args, 3);
    if count < 0 || count as usize > MAX_SHADER_COUNT {
        return fail(
            win32,
            GlError::invalid_value(format!(
                "glShaderSource count {count} exceeds the {MAX_SHADER_COUNT} cap"
            )),
        );
    }
    let ptrs = match read_ptr_array(win32, strings_ptr, count as usize) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "guest shader string pointer array {strings_ptr:#x} is unreadable"
                )),
            );
        }
    };
    let lengths: Vec<i32> = if lengths_ptr == 0 {
        vec![-1; ptrs.len()]
    } else {
        match read_i32s(win32, lengths_ptr, ptrs.len()) {
            Some(v) => v,
            None => {
                return fail(
                    win32,
                    GlError::invalid_value(format!(
                        "guest shader length array {lengths_ptr:#x} is unreadable"
                    )),
                );
            }
        }
    };
    let mut source = String::new();
    for (ptr, len) in ptrs.iter().zip(&lengths) {
        if *ptr == 0 {
            continue;
        }
        if *len >= 0 {
            let bytes = match read_bytes(win32, *ptr, *len as usize) {
                Some(b) => b,
                None => {
                    return fail(
                        win32,
                        GlError::invalid_value(format!(
                            "guest shader source at {ptr:#x} is unreadable"
                        )),
                    );
                }
            };
            source.push_str(&String::from_utf8_lossy(&bytes));
        } else {
            match read_cstring(
                win32,
                *ptr,
                nexarch_graphics::gl_shader::MAX_SHADER_SOURCE_BYTES,
            ) {
                Some(s) => source.push_str(&s),
                None => {
                    return fail(
                        win32,
                        GlError::invalid_value(format!(
                            "guest shader source at {ptr:#x} is not a readable NUL-terminated string"
                        )),
                    );
                }
            }
        }
        if source.len() > nexarch_graphics::gl_shader::MAX_SHADER_SOURCE_BYTES {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "concatenated shader source exceeds the {}-byte cap",
                    nexarch_graphics::gl_shader::MAX_SHADER_SOURCE_BYTES
                )),
            );
        }
    }
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).shader_source(shader, source),
    )
}

pub fn gl_compile_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).compile_shader(u32arg(args, 0)),
    )
}

pub fn gl_get_shaderiv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_shaderiv(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(v) => {
            let _ = write_i32s(win32, arg(args, 2), &[v]);
            0
        }
        None => 0,
    }
}

pub fn gl_get_shader_info_log(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_shader_info_log(u32arg(args, 0)),
    ) {
        Some(log) => {
            write_info_log(
                win32,
                i32arg(args, 1).max(0) as usize,
                arg(args, 2),
                arg(args, 3),
                &log,
            );
            0
        }
        None => 0,
    }
}

pub fn gl_get_shader_source(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_shader_source(u32arg(args, 0)),
    ) {
        Some(source) => {
            write_info_log(
                win32,
                i32arg(args, 1).max(0) as usize,
                arg(args, 2),
                arg(args, 3),
                &source,
            );
            0
        }
        None => 0,
    }
}

pub fn gl_delete_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    gl567_context(win32).delete_shader(u32arg(args, 0));
    0
}

pub fn gl_is_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_shader(u32arg(args, 0)))
}

pub fn gl_create_program(win32: &mut Win32, _args: &[u64]) -> u64 {
    match done(&mut win32.opengl, ctx_of(&mut win32.gl567).create_program()) {
        Some(id) => u64::from(id),
        None => 0,
    }
}

pub fn gl_attach_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).attach_shader(u32arg(args, 0), u32arg(args, 1)),
    )
}

pub fn gl_detach_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).detach_shader(u32arg(args, 0), u32arg(args, 1)),
    )
}

pub fn gl_link_program(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).link_program(u32arg(args, 0)),
    )
}

pub fn gl_validate_program(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).validate_program(u32arg(args, 0)),
    )
}

pub fn gl_use_program(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).use_program(u32arg(args, 0)),
    )
}

pub fn gl_get_programiv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_programiv(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(v) => {
            let _ = write_i32s(win32, arg(args, 2), &[v]);
            0
        }
        None => 0,
    }
}

pub fn gl_get_program_info_log(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_program_info_log(u32arg(args, 0)),
    ) {
        Some(log) => {
            write_info_log(
                win32,
                i32arg(args, 1).max(0) as usize,
                arg(args, 2),
                arg(args, 3),
                &log,
            );
            0
        }
        None => 0,
    }
}

pub fn gl_delete_program(win32: &mut Win32, args: &[u64]) -> u64 {
    gl567_context(win32).delete_program(u32arg(args, 0));
    0
}

pub fn gl_is_program(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_program(u32arg(args, 0)))
}

fn write_active_name(win32: &mut Win32, bufsize: i32, length_ptr: u64, name_ptr: u64, name: &str) {
    let bufsize = bufsize.max(0) as usize;
    if bufsize == 0 || name_ptr == 0 {
        if length_ptr != 0 {
            let _ = write_i32s(win32, length_ptr, &[0]);
        }
        return;
    }
    let bytes = name.as_bytes();
    let written = bytes.len().min(bufsize - 1);
    let _ = write_bytes(win32, name_ptr, &bytes[..written]);
    let _ = write_bytes(win32, name_ptr + written as u64, &[0]);
    if length_ptr != 0 {
        let _ = write_i32s(win32, length_ptr, &[written as i32]);
    }
}

pub fn gl_get_active_uniform(win32: &mut Win32, args: &[u64]) -> u64 {
    // program, index, bufsize, length, size, type, name
    let info = match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_active_uniform(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(i) => i,
        None => return 0,
    };
    write_active_name(
        win32,
        i32arg(args, 2),
        arg(args, 3),
        arg(args, 6),
        &info.name,
    );
    let _ = write_i32s(win32, arg(args, 4), &[info.size]);
    let _ = write_u32s(win32, arg(args, 5), &[info.gl_type]);
    0
}

pub fn gl_get_active_attrib(win32: &mut Win32, args: &[u64]) -> u64 {
    let info = match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_active_attrib(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(i) => i,
        None => return 0,
    };
    write_active_name(
        win32,
        i32arg(args, 2),
        arg(args, 3),
        arg(args, 6),
        &info.name,
    );
    let _ = write_i32s(win32, arg(args, 4), &[info.size]);
    let _ = write_u32s(win32, arg(args, 5), &[info.gl_type]);
    0
}

fn read_name_arg(win32: &Win32, ptr: u64) -> Option<String> {
    read_cstring(win32, ptr, 4096)
}

pub fn gl_get_uniform_location(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = match read_name_arg(win32, arg(args, 1)) {
        Some(n) => n,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "glGetUniformLocation name pointer {:#x} is unreadable",
                    arg(args, 1)
                )),
            );
        }
    };
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_uniform_location(u32arg(args, 0), &name),
    ) {
        Some(loc) => u64::from(loc as u32),
        None => u64::from(u32::MAX),
    }
}

pub fn gl_get_attrib_location(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = match read_name_arg(win32, arg(args, 1)) {
        Some(n) => n,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "glGetAttribLocation name pointer {:#x} is unreadable",
                    arg(args, 1)
                )),
            );
        }
    };
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_attrib_location(u32arg(args, 0), &name),
    ) {
        Some(loc) => u64::from(loc as u32),
        None => u64::from(u32::MAX),
    }
}

pub fn gl_bind_attrib_location(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = match read_name_arg(win32, arg(args, 2)) {
        Some(n) => n,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "glBindAttribLocation name pointer {:#x} is unreadable",
                    arg(args, 2)
                )),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).bind_attrib_location(u32arg(args, 0), u32arg(args, 1), &name),
    )
}

pub fn gl_uniform1f(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform1f(i32arg(args, 0), f32arg(args, 1)),
    )
}
pub fn gl_uniform2f(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform2f(i32arg(args, 0), f32arg(args, 1), f32arg(args, 2)),
    )
}
pub fn gl_uniform3f(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform3f(
            i32arg(args, 0),
            f32arg(args, 1),
            f32arg(args, 2),
            f32arg(args, 3),
        ),
    )
}
pub fn gl_uniform4f(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform4f(
            i32arg(args, 0),
            f32arg(args, 1),
            f32arg(args, 2),
            f32arg(args, 3),
            f32arg(args, 4),
        ),
    )
}
pub fn gl_uniform1i(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform1i(i32arg(args, 0), i32arg(args, 1)),
    )
}
pub fn gl_uniform2i(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform2i(i32arg(args, 0), i32arg(args, 1), i32arg(args, 2)),
    )
}
pub fn gl_uniform3i(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform3i(
            i32arg(args, 0),
            i32arg(args, 1),
            i32arg(args, 2),
            i32arg(args, 3),
        ),
    )
}
pub fn gl_uniform4i(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform4i(
            i32arg(args, 0),
            i32arg(args, 1),
            i32arg(args, 2),
            i32arg(args, 3),
            i32arg(args, 4),
        ),
    )
}

fn uniform_fv(win32: &mut Win32, args: &[u64], comps: usize) -> u64 {
    let loc = i32arg(args, 0);
    let count = i32arg(args, 1);
    let ptr = arg(args, 2);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glUniform*fv count must be non-negative"),
        );
    }
    let total = (count as usize).saturating_mul(comps);
    let values = match read_f32s(win32, ptr, total) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "guest uniform array pointer {ptr:#x} is unreadable"
                )),
            );
        }
    };
    let ctx = gl567_context(win32);
    let mut result: GlResult<()> = Ok(());
    for (i, chunk) in values.chunks(comps).enumerate() {
        let element_loc = loc.saturating_add(i as i32);
        result = match comps {
            1 => ctx.uniform1f(element_loc, chunk[0]),
            2 => ctx.uniform2f(element_loc, chunk[0], chunk[1]),
            3 => ctx.uniform3f(element_loc, chunk[0], chunk[1], chunk[2]),
            _ => ctx.uniform4f(element_loc, chunk[0], chunk[1], chunk[2], chunk[3]),
        };
        if result.is_err() {
            break;
        }
    }
    ret0(&mut win32.opengl, result)
}

fn uniform_iv(win32: &mut Win32, args: &[u64], comps: usize) -> u64 {
    let loc = i32arg(args, 0);
    let count = i32arg(args, 1);
    let ptr = arg(args, 2);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glUniform*iv count must be non-negative"),
        );
    }
    let total = (count as usize).saturating_mul(comps);
    let values = match read_i32s(win32, ptr, total) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!(
                    "guest uniform array pointer {ptr:#x} is unreadable"
                )),
            );
        }
    };
    let ctx = gl567_context(win32);
    let mut result: GlResult<()> = Ok(());
    for (i, chunk) in values.chunks(comps).enumerate() {
        let element_loc = loc.saturating_add(i as i32);
        result = match comps {
            1 => ctx.uniform1i(element_loc, chunk[0]),
            2 => ctx.uniform2i(element_loc, chunk[0], chunk[1]),
            3 => ctx.uniform3i(element_loc, chunk[0], chunk[1], chunk[2]),
            _ => ctx.uniform4i(element_loc, chunk[0], chunk[1], chunk[2], chunk[3]),
        };
        if result.is_err() {
            break;
        }
    }
    ret0(&mut win32.opengl, result)
}

pub fn gl_uniform1fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_fv(w, a, 1)
}
pub fn gl_uniform2fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_fv(w, a, 2)
}
pub fn gl_uniform3fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_fv(w, a, 3)
}
pub fn gl_uniform4fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_fv(w, a, 4)
}
pub fn gl_uniform1iv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_iv(w, a, 1)
}
pub fn gl_uniform2iv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_iv(w, a, 2)
}
pub fn gl_uniform3iv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_iv(w, a, 3)
}
pub fn gl_uniform4iv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_iv(w, a, 4)
}

fn uniform_matrix_common(win32: &mut Win32, args: &[u64], cols: usize, rows: usize) -> u64 {
    let loc = i32arg(args, 0);
    let count = i32arg(args, 1);
    let transpose = boolarg(args, 2);
    let ptr = arg(args, 3);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glUniformMatrix*fv count must be non-negative"),
        );
    }
    let per = cols * rows;
    let values = match read_f32s(win32, ptr, (count as usize).saturating_mul(per)) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value(format!("guest matrix pointer {ptr:#x} is unreadable")),
            );
        }
    };
    let ctx = gl567_context(win32);
    let mut result: GlResult<()> = Ok(());
    for (i, chunk) in values.chunks(per).enumerate() {
        let element_loc = loc.saturating_add(i as i32);
        result = ctx.uniform_matrix(element_loc, cols, rows, transpose, chunk);
        if result.is_err() {
            break;
        }
    }
    ret0(&mut win32.opengl, result)
}

pub fn gl_uniform_matrix2fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 2, 2)
}
pub fn gl_uniform_matrix3fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 3, 3)
}
pub fn gl_uniform_matrix4fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 4, 4)
}
pub fn gl_uniform_matrix2x3fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 2, 3)
}
pub fn gl_uniform_matrix3x2fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 3, 2)
}
pub fn gl_uniform_matrix2x4fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 2, 4)
}
pub fn gl_uniform_matrix4x2fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 4, 2)
}
pub fn gl_uniform_matrix3x4fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 3, 4)
}
pub fn gl_uniform_matrix4x3fv(w: &mut Win32, a: &[u64]) -> u64 {
    uniform_matrix_common(w, a, 4, 3)
}

pub fn gl_get_uniformfv(win32: &mut Win32, args: &[u64]) -> u64 {
    let program = u32arg(args, 0);
    let loc = i32arg(args, 1);
    let ptr = arg(args, 2);
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_uniform(program, loc),
    ) {
        Some(value) => {
            use nexarch_graphics::gl_shader::UniformValue as U;
            let values: Vec<f32> = match value {
                U::Float(v) => vec![v],
                U::Vec2(v) => v.to_vec(),
                U::Vec3(v) => v.to_vec(),
                U::Vec4(v) => v.to_vec(),
                U::Int(v) => vec![v as f32],
                U::IVec2(v) => v.iter().map(|x| *x as f32).collect(),
                U::IVec3(v) => v.iter().map(|x| *x as f32).collect(),
                U::IVec4(v) => v.iter().map(|x| *x as f32).collect(),
                U::UInt(v) => vec![v as f32],
                U::UVec2(v) => v.iter().map(|x| *x as f32).collect(),
                U::UVec3(v) => v.iter().map(|x| *x as f32).collect(),
                U::UVec4(v) => v.iter().map(|x| *x as f32).collect(),
                U::Bool(v) => vec![f32::from(v)],
                U::BVec2(v) => v.iter().map(|x| f32::from(*x)).collect(),
                U::BVec3(v) => v.iter().map(|x| f32::from(*x)).collect(),
                U::BVec4(v) => v.iter().map(|x| f32::from(*x)).collect(),
                U::Mat2(v) => v.to_vec(),
                U::Mat3(v) => v.to_vec(),
                U::Mat4(v) => v.to_vec(),
                U::Sampler(v) => vec![v as f32],
            };
            let _ = write_f32s(win32, ptr, &values);
            0
        }
        None => 0,
    }
}

pub fn gl_get_uniformiv(win32: &mut Win32, args: &[u64]) -> u64 {
    let program = u32arg(args, 0);
    let loc = i32arg(args, 1);
    let ptr = arg(args, 2);
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_uniform(program, loc),
    ) {
        Some(value) => {
            use nexarch_graphics::gl_shader::UniformValue as U;
            let values: Vec<i32> = match value {
                U::Float(v) => vec![v as i32],
                U::Vec2(v) => v.iter().map(|x| *x as i32).collect(),
                U::Vec3(v) => v.iter().map(|x| *x as i32).collect(),
                U::Vec4(v) => v.iter().map(|x| *x as i32).collect(),
                U::Int(v) => vec![v],
                U::IVec2(v) => v.to_vec(),
                U::IVec3(v) => v.to_vec(),
                U::IVec4(v) => v.to_vec(),
                U::UInt(v) => vec![v as i32],
                U::UVec2(v) => v.iter().map(|x| *x as i32).collect(),
                U::UVec3(v) => v.iter().map(|x| *x as i32).collect(),
                U::UVec4(v) => v.iter().map(|x| *x as i32).collect(),
                U::Bool(v) => vec![i32::from(v)],
                U::BVec2(v) => v.iter().map(|x| i32::from(*x)).collect(),
                U::BVec3(v) => v.iter().map(|x| i32::from(*x)).collect(),
                U::BVec4(v) => v.iter().map(|x| i32::from(*x)).collect(),
                U::Mat2(v) => v.iter().map(|x| *x as i32).collect(),
                U::Mat3(v) => v.iter().map(|x| *x as i32).collect(),
                U::Mat4(v) => v.iter().map(|x| *x as i32).collect(),
                U::Sampler(v) => vec![v],
            };
            let _ = write_i32s(win32, ptr, &values);
            0
        }
        None => 0,
    }
}

pub fn gl_get_uniformuiv(win32: &mut Win32, args: &[u64]) -> u64 {
    // Route through the i32 form (bit-identical for the values we store).
    gl_get_uniformiv(win32, args)
}

pub fn gl_uniform_block_binding(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).uniform_block_binding(
            u32arg(args, 0),
            u32arg(args, 1),
            u32arg(args, 2),
        ),
    )
}

pub fn gl_get_uniform_block_index(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = match read_name_arg(win32, arg(args, 1)) {
        Some(n) => n,
        None => {
            return fail(
                win32,
                GlError::invalid_value("glGetUniformBlockIndex name pointer is unreadable"),
            );
        }
    };
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_uniform_block_index(u32arg(args, 0), &name),
    ) {
        Some(v) => u64::from(v),
        None => u64::from(u32::MAX),
    }
}

pub fn gl_get_active_uniform_blockiv(win32: &mut Win32, args: &[u64]) -> u64 {
    let program = u32arg(args, 0);
    let index = u32arg(args, 1);
    let pname = u32arg(args, 2);
    let ptr = arg(args, 3);
    use nexarch_graphics::gl_shader::GL_UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES;
    if pname == GL_UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES {
        match done(
            &mut win32.opengl,
            ctx_of(&mut win32.gl567).get_active_uniform_block_indices(program, index),
        ) {
            Some(indices) => {
                let _ = write_u32s(win32, ptr, &indices);
                0
            }
            None => 0,
        }
    } else {
        match done(
            &mut win32.opengl,
            ctx_of(&mut win32.gl567).get_active_uniform_blockiv(program, index, pname),
        ) {
            Some(v) => {
                let _ = write_i32s(win32, ptr, &[v]);
                0
            }
            None => 0,
        }
    }
}

pub fn gl_get_active_uniform_block_name(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_active_uniform_block_name(u32arg(args, 0), u32arg(args, 1)),
    ) {
        Some(name) => {
            write_info_log(
                win32,
                i32arg(args, 2).max(0) as usize,
                arg(args, 3),
                arg(args, 4),
                &name,
            );
            0
        }
        None => 0,
    }
}

// UBO subset buffers.

pub fn gl_gen_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glGenBuffers count must be non-negative"),
        );
    }
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).gen_buffers(count as u32),
    ) {
        Some(ids) => {
            let _ = write_u32s(win32, arg(args, 1), &ids);
            0
        }
        None => 0,
    }
}

pub fn gl_delete_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glDeleteBuffers count must be non-negative"),
        );
    }
    let ids = read_u32s(win32, arg(args, 1), count as usize).unwrap_or_default();
    gl567_context(win32).delete_buffers(&ids);
    0
}

pub fn gl_is_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_buffer(u32arg(args, 0)))
}

pub fn gl_bind_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).bind_buffer(u32arg(args, 0), u32arg(args, 1)),
    )
}

pub fn gl_buffer_data(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, size, data, usage
    let target = u32arg(args, 0);
    let size = i32arg(args, 1);
    let ptr = arg(args, 2);
    if size < 0 {
        return fail(
            win32,
            GlError::invalid_value("glBufferData size must be non-negative"),
        );
    }
    let data = if ptr == 0 {
        None
    } else {
        match read_bytes(win32, ptr, size as usize) {
            Some(b) => Some(b),
            None => {
                return fail(
                    win32,
                    GlError::invalid_value(format!(
                        "guest buffer data pointer {ptr:#x} is unreadable"
                    )),
                );
            }
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).buffer_data(target, data.as_deref(), size as usize),
    )
}

pub fn gl_buffer_sub_data(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, offset, size, data
    let size = i32arg(args, 2);
    if size < 0 {
        return fail(
            win32,
            GlError::invalid_value("glBufferSubData size must be non-negative"),
        );
    }
    let data = match read_bytes(win32, arg(args, 3), size as usize) {
        Some(b) => b,
        None => {
            return fail(
                win32,
                GlError::invalid_value("guest buffer sub-data pointer is unreadable"),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).buffer_sub_data(
            u32arg(args, 0),
            i32arg(args, 1).max(0) as usize,
            &data,
        ),
    )
}

pub fn gl_get_buffer_sub_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let size = i32arg(args, 2);
    if size < 0 {
        return fail(
            win32,
            GlError::invalid_value("glGetBufferSubData size must be non-negative"),
        );
    }
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_buffer_sub_data(
            u32arg(args, 0),
            i32arg(args, 1).max(0) as usize,
            size as usize,
        ),
    ) {
        Some(bytes) => {
            let _ = write_bytes(win32, arg(args, 3), &bytes);
            0
        }
        None => 0,
    }
}

pub fn gl_bind_buffer_base(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).bind_buffer_base(
            u32arg(args, 0),
            u32arg(args, 1),
            u32arg(args, 2),
        ),
    )
}

pub fn gl_bind_buffer_range(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).bind_buffer_range(
            u32arg(args, 0),
            u32arg(args, 1),
            u32arg(args, 2),
            i32arg(args, 3).max(0) as usize,
            i32arg(args, 4).max(0) as usize,
        ),
    )
}

// ---------------------------------------------------------------------------
// Phase 7: framebuffers and renderbuffers
// ---------------------------------------------------------------------------

pub fn gl_gen_framebuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glGenFramebuffers count must be non-negative"),
        );
    }
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).gen_framebuffers(count as u32),
    ) {
        Some(ids) => {
            let _ = write_u32s(win32, arg(args, 1), &ids);
            sync_phase1(win32);
            0
        }
        None => 0,
    }
}

pub fn gl_delete_framebuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glDeleteFramebuffers count must be non-negative"),
        );
    }
    let ids = read_u32s(win32, arg(args, 1), count as usize).unwrap_or_default();
    gl567_context(win32).delete_framebuffers(&ids);
    sync_phase1(win32);
    0
}

pub fn gl_bind_framebuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).bind_framebuffer(u32arg(args, 0), u32arg(args, 1));
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_is_framebuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_framebuffer(u32arg(args, 0)))
}

pub fn gl_check_framebuffer_status(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).check_framebuffer_status(u32arg(args, 0)),
    ) {
        Some(status) => u64::from(status),
        None => 0,
    }
}

pub fn gl_framebuffer_texture_1d(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).framebuffer_texture_1d(
        u32arg(args, 0),
        u32arg(args, 1),
        u32arg(args, 2),
        u32arg(args, 3),
        i32arg(args, 4),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_framebuffer_texture_2d(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).framebuffer_texture_2d(
        u32arg(args, 0),
        u32arg(args, 1),
        u32arg(args, 2),
        u32arg(args, 3),
        i32arg(args, 4),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_framebuffer_texture_3d(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).framebuffer_texture_3d(
        u32arg(args, 0),
        u32arg(args, 1),
        u32arg(args, 2),
        u32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_framebuffer_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).framebuffer_texture(
        u32arg(args, 0),
        u32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_framebuffer_renderbuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).framebuffer_renderbuffer(
        u32arg(args, 0),
        u32arg(args, 1),
        u32arg(args, 2),
        u32arg(args, 3),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_gen_renderbuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glGenRenderbuffers count must be non-negative"),
        );
    }
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).gen_renderbuffers(count as u32),
    ) {
        Some(ids) => {
            let _ = write_u32s(win32, arg(args, 1), &ids);
            sync_phase1(win32);
            0
        }
        None => 0,
    }
}

pub fn gl_delete_renderbuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glDeleteRenderbuffers count must be non-negative"),
        );
    }
    let ids = read_u32s(win32, arg(args, 1), count as usize).unwrap_or_default();
    gl567_context(win32).delete_renderbuffers(&ids);
    sync_phase1(win32);
    0
}

pub fn gl_bind_renderbuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    // glBindRenderbuffer(target, renderbuffer)
    let r = gl567_context(win32).bind_renderbuffer(u32arg(args, 1));
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_is_renderbuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    u64::from(gl567_context(win32).is_renderbuffer(u32arg(args, 0)))
}

pub fn gl_renderbuffer_storage(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).renderbuffer_storage(
        u32arg(args, 1),
        i32arg(args, 2),
        i32arg(args, 3),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_renderbuffer_storage_multisample(win32: &mut Win32, args: &[u64]) -> u64 {
    // target, samples, internalformat, width, height
    let r = gl567_context(win32).renderbuffer_storage_multisample(
        i32arg(args, 1),
        u32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
    );
    let out = ret0(&mut win32.opengl, r);
    sync_phase1(win32);
    out
}

pub fn gl_get_renderbuffer_parameteriv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_renderbuffer_parameteriv(u32arg(args, 1)),
    ) {
        Some(v) => {
            let _ = write_i32s(win32, arg(args, 2), &[v]);
            0
        }
        None => 0,
    }
}

pub fn gl_get_framebuffer_attachment_parameteriv(win32: &mut Win32, args: &[u64]) -> u64 {
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).get_framebuffer_attachment_parameteriv(
            u32arg(args, 0),
            u32arg(args, 1),
            u32arg(args, 2),
        ),
    ) {
        Some(v) => {
            let _ = write_i32s(win32, arg(args, 3), &[v]);
            0
        }
        None => 0,
    }
}

pub fn gl_draw_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).draw_buffer(u32arg(args, 0)),
    )
}

pub fn gl_read_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).read_buffer(u32arg(args, 0)),
    )
}

pub fn gl_draw_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32arg(args, 0);
    if count < 0 {
        return fail(
            win32,
            GlError::invalid_value("glDrawBuffers count must be non-negative"),
        );
    }
    let modes = match read_u32s(win32, arg(args, 1), count as usize) {
        Some(v) => v,
        None => {
            return fail(
                win32,
                GlError::invalid_value("guest draw-buffer array pointer is unreadable"),
            );
        }
    };
    ret0(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).draw_buffers(&modes),
    )
}

pub fn gl_blit_framebuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let r = gl567_context(win32).blit_framebuffer(
        i32arg(args, 0),
        i32arg(args, 1),
        i32arg(args, 2),
        i32arg(args, 3),
        i32arg(args, 4),
        i32arg(args, 5),
        i32arg(args, 6),
        i32arg(args, 7),
        u32arg(args, 8),
        u32arg(args, 9),
    );
    ret0(&mut win32.opengl, r)
}

pub fn gl_read_pixels(win32: &mut Win32, args: &[u64]) -> u64 {
    let ptr = arg(args, 6);
    match done(
        &mut win32.opengl,
        ctx_of(&mut win32.gl567).read_pixels(
            i32arg(args, 0),
            i32arg(args, 1),
            i32arg(args, 2),
            i32arg(args, 3),
            u32arg(args, 4),
            u32arg(args, 5),
        ),
    ) {
        Some(bytes) => {
            if ptr == 0 && !bytes.is_empty() {
                let _ = fail(
                    win32,
                    GlError::invalid_value("glReadPixels destination pointer is null"),
                );
                return 0;
            }
            let _ = write_bytes(win32, ptr, &bytes);
            0
        }
        None => 0,
    }
}

// Clear/viewport (also mirrored into the Phase-1 manager).

pub fn gl_clear(win32: &mut Win32, args: &[u64]) -> u64 {
    let mask = u32arg(args, 0);
    let r = ctx_of(&mut win32.gl567).clear(mask);
    let ok = r.is_ok();
    let out = ret0(&mut win32.opengl, r);
    if ok {
        // Mirror the Phase-1 frame counters (clear_count/cleared_since_swap
        // are what SwapBuffers and the Phase-1 state tests observe).
        if let Some(handle) = win32.opengl.current_context() {
            if let Some(gctx) = win32.opengl.context_mut(handle) {
                gctx.clear_count = gctx.clear_count.wrapping_add(1);
                gctx.last_clear_mask = mask;
                if mask & nexarch_graphics::gl::GL_COLOR_BUFFER_BIT != 0 {
                    gctx.last_clear_color = Some(gctx.clear_color);
                }
                gctx.cleared_since_swap = true;
            }
        }
    }
    out
}

pub fn gl_clear_color(win32: &mut Win32, args: &[u64]) -> u64 {
    let color = [
        f32arg(args, 0),
        f32arg(args, 1),
        f32arg(args, 2),
        f32arg(args, 3),
    ];
    let r = gl567_context(win32).clear_color(color[0], color[1], color[2], color[3]);
    let ok = r.is_ok();
    let out = ret0(&mut win32.opengl, r);
    if ok {
        let _ = win32.opengl.clear_color_current(color);
    }
    out
}

pub fn gl_clear_depth(win32: &mut Win32, args: &[u64]) -> u64 {
    let depth = f64::from_bits(arg(args, 0)) as f32;
    let r = ctx_of(&mut win32.gl567).clear_depth(depth);
    let ok = r.is_ok();
    let out = ret0(&mut win32.opengl, r);
    if ok {
        if let Some(handle) = win32.opengl.current_context() {
            if let Some(gctx) = win32.opengl.context_mut(handle) {
                gctx.clear_depth = f64::from(depth.clamp(0.0, 1.0));
            }
        }
    }
    out
}

pub fn gl_clear_depthf(win32: &mut Win32, args: &[u64]) -> u64 {
    let depth = f32arg(args, 0);
    let r = ctx_of(&mut win32.gl567).clear_depth(depth);
    let ok = r.is_ok();
    let out = ret0(&mut win32.opengl, r);
    if ok {
        if let Some(handle) = win32.opengl.current_context() {
            if let Some(gctx) = win32.opengl.context_mut(handle) {
                gctx.clear_depth = f64::from(depth.clamp(0.0, 1.0));
            }
        }
    }
    out
}

pub fn gl_clear_stencil(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = i32arg(args, 0);
    let r = ctx_of(&mut win32.gl567).clear_stencil(value);
    let ok = r.is_ok();
    let out = ret0(&mut win32.opengl, r);
    if ok {
        if let Some(handle) = win32.opengl.current_context() {
            if let Some(gctx) = win32.opengl.context_mut(handle) {
                gctx.clear_stencil = value;
            }
        }
    }
    out
}

pub fn gl_viewport(win32: &mut Win32, args: &[u64]) -> u64 {
    let view = [
        i32arg(args, 0),
        i32arg(args, 1),
        i32arg(args, 2),
        i32arg(args, 3),
    ];
    if view[2] < 0 || view[3] < 0 {
        return fail(
            win32,
            GlError::invalid_value("glViewport width/height must be non-negative"),
        );
    }
    let r = gl567_context(win32).viewport(view[0], view[1], view[2], view[3]);
    let ok = r.is_ok();
    let out = ret0(&mut win32.opengl, r);
    if ok {
        let _ = win32.opengl.viewport_current(view);
    }
    out
}
