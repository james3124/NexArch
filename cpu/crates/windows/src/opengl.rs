//! Guest-facing OpenGL fixed-function/draw translation (compatibility plan
//! Phases 3 + 8), built on `nexarch-graphics`' [`GlContext`].
//!
//! This module is the `nexarch-windows` side of the OpenGL compatibility
//! surface: a [`GlTranslator`] owns one [`GlContext`] and exposes
//!   1. *typed* methods mirroring the `gl*` calls Phase 3/8 cover
//!      (`glBegin/glEnd`, `glVertex*`, matrix stack, light/material/texenv,
//!      and the `glDraw*` family over already-decoded [`Vertex`] data), and
//!   2. [`GlTranslator::dispatch_named`], a name-based scalar-argument
//!      dispatcher for token-stream callers (the same shape the D3D token
//!      translators in `nexarch-graphics` use).
//!
//! Every method returns the [`D3DCommand`]s to execute on a
//! `nexarch_graphics::GraphicsDevice`, in stream order: state folds first,
//! then the draw. Nothing here touches a host GL/Vulkan/GPU backend, and
//! nothing dereferences guest pointers — pointer-based calls
//! (`glLoadMatrixf`, `glLightfv`, `glDrawElements` with a guest index
//! pointer, ...) return a precise unsupported diagnostic from the
//! name dispatcher and are served by the typed methods once the caller
//! (Phase 1/4 integration) has decoded guest memory into host values.
//!
//! Argument convention for [`GlTranslator::dispatch_named`]: each `u64`
//! slot is one guest argument word — `u32`/`i32`/`GLenum` values live in
//! the low 32 bits, `f32` arguments are bit patterns in the low 32 bits,
//! and `f64`/`GLclampd`/`GLdouble` arguments occupy a full 64-bit slot.
//! Names match case-insensitively with an optional `gl` prefix, mirroring
//! the export normalisation used for the Win32 dispatch table.

use gfx_3d::{Camera, Vertex};
use nexarch_common::{NexError, Result};

use nexarch_graphics::D3DCommand;
use nexarch_graphics::opengl::GlContext;
pub use nexarch_graphics::opengl::gl;
pub use nexarch_graphics::opengl::{
    Face, FogState, FrontFace, GlContext as GraphicsGlContext, IndexType, LightState,
    MaterialState, MatrixMode, MatrixStack, PrimitiveMode, TexEnvMode, TexEnvState,
    decode_gl_indices, expand_triangle_order,
};

/// Decode guest argument `index` as a `u32` (low 32 bits of the slot).
pub fn arg_u32(args: &[u64], index: usize, what: &str) -> Result<u32> {
    let value = args.get(index).ok_or(NexError::Graphics(format!(
        "OpenGL dispatch: missing argument {index} ({what})"
    )))?;
    Ok(u32::try_from(*value & 0xFFFF_FFFF).unwrap_or(0))
}

/// Decode guest argument `index` as an `i32` (low 32 bits, sign-extended).
pub fn arg_i32(args: &[u64], index: usize, what: &str) -> Result<i32> {
    Ok(arg_u32(args, index, what)? as i32)
}

/// Decode guest argument `index` as an `f32` bit pattern (low 32 bits).
pub fn arg_f32(args: &[u64], index: usize, what: &str) -> Result<f32> {
    Ok(f32::from_bits(arg_u32(args, index, what)?))
}

/// Decode guest argument `index` as an `f64` (full 64-bit slot).
pub fn arg_f64(args: &[u64], index: usize, what: &str) -> Result<f64> {
    let value = args.get(index).ok_or(NexError::Graphics(format!(
        "OpenGL dispatch: missing argument {index} ({what})"
    )))?;
    Ok(f64::from_bits(*value))
}

/// Decode guest argument `index` as a `GLboolean` (non-zero is true).
pub fn arg_bool(args: &[u64], index: usize, what: &str) -> Result<bool> {
    Ok(arg_u32(args, index, what)? != 0)
}

fn pointer_call(name: &str, typed: &str) -> NexError {
    NexError::Graphics(format!(
        "OpenGL dispatch: {name} needs decoded guest memory and cannot be lowered from scalar arguments; use the typed GlTranslator::{typed} API after decoding the guest buffers"
    ))
}

/// Stateful guest-side OpenGL translator for one GL context: wraps the
/// `nexarch-graphics` [`GlContext`] with the Phase 3 (fixed-function) and
/// Phase 8 (draws) call surface.
#[derive(Clone, Debug)]
pub struct GlTranslator {
    ctx: GlContext,
}

impl GlTranslator {
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            ctx: GlContext::new(width, height),
        }
    }

    #[must_use]
    pub const fn context(&self) -> &GlContext {
        &self.ctx
    }

    pub fn context_mut(&mut self) -> &mut GlContext {
        &mut self.ctx
    }

    /// Set the device camera used for placement (must match the camera on
    /// the `GraphicsDevice` the emitted commands execute on).
    pub fn set_camera(&mut self, camera: Camera) {
        self.ctx.set_camera(camera);
    }

    pub fn resize_surface(&mut self, width: u32, height: u32) {
        self.ctx.resize_surface(width, height);
    }

    // -- matrix stack (Phase 3) ------------------------------------------------

    pub fn matrix_mode(&mut self, mode_gl: u32) -> Result<()> {
        self.ctx.set_matrix_mode(mode_gl)
    }

    pub fn load_identity(&mut self) -> Result<()> {
        self.ctx.load_identity()
    }

    pub fn load_matrix(&mut self, values: &[f32; 16]) -> Result<()> {
        self.ctx.load_matrix(values)
    }

    pub fn mult_matrix(&mut self, values: &[f32; 16]) -> Result<()> {
        self.ctx.mult_matrix(values)
    }

    pub fn push_matrix(&mut self) -> Result<()> {
        self.ctx.push_matrix()
    }

    pub fn pop_matrix(&mut self) -> Result<()> {
        self.ctx.pop_matrix()
    }

    pub fn ortho(
        &mut self,
        left: f32,
        right: f32,
        bottom: f32,
        top: f32,
        near: f32,
        far: f32,
    ) -> Result<()> {
        self.ctx.ortho(left, right, bottom, top, near, far)
    }

    pub fn frustum(
        &mut self,
        left: f32,
        right: f32,
        bottom: f32,
        top: f32,
        near: f32,
        far: f32,
    ) -> Result<()> {
        self.ctx.frustum(left, right, bottom, top, near, far)
    }

    pub fn perspective(
        &mut self,
        fovy_degrees: f32,
        aspect: f32,
        near: f32,
        far: f32,
    ) -> Result<()> {
        self.ctx.perspective(fovy_degrees, aspect, near, far)
    }

    pub fn translate(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        self.ctx.translate(x, y, z)
    }

    pub fn rotate(&mut self, angle_degrees: f32, x: f32, y: f32, z: f32) -> Result<()> {
        self.ctx.rotate(angle_degrees, x, y, z)
    }

    pub fn scale(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        self.ctx.scale(x, y, z)
    }

    // -- immediate mode (Phase 3) ----------------------------------------------

    pub fn begin(&mut self, mode_gl: u32) -> Result<()> {
        self.ctx.begin(mode_gl)
    }

    pub fn end(&mut self) -> Result<Vec<D3DCommand>> {
        self.ctx.end()
    }

    pub fn vertex2f(&mut self, x: f32, y: f32) -> Result<()> {
        self.ctx.vertex2f(x, y)
    }

    pub fn vertex3f(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        self.ctx.vertex3f(x, y, z)
    }

    pub fn vertex4f(&mut self, x: f32, y: f32, z: f32, w: f32) -> Result<()> {
        self.ctx.vertex4f(x, y, z, w)
    }

    pub fn vertex3d(&mut self, x: f64, y: f64, z: f64) -> Result<()> {
        self.ctx.vertex3d(x, y, z)
    }

    pub fn color3f(&mut self, r: f32, g: f32, b: f32) -> Result<()> {
        self.ctx.color3f(r, g, b)
    }

    pub fn color4f(&mut self, r: f32, g: f32, b: f32, a: f32) -> Result<()> {
        self.ctx.color4f(r, g, b, a)
    }

    pub fn color3ub(&mut self, r: u8, g: u8, b: u8) -> Result<()> {
        self.ctx.color3ub(r, g, b)
    }

    pub fn tex_coord2f(&mut self, s: f32, t: f32) -> Result<()> {
        self.ctx.tex_coord2f(s, t)
    }

    pub fn tex_coord4f(&mut self, s: f32, t: f32, r: f32, q: f32) -> Result<()> {
        self.ctx.tex_coord4f(s, t, r, q)
    }

    pub fn normal3f(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        self.ctx.normal3f(x, y, z)
    }

    // -- fixed-function state (Phase 3) ------------------------------------------

    pub fn enable(&mut self, cap_gl: u32) -> Result<Vec<D3DCommand>> {
        self.ctx.enable(cap_gl)
    }

    pub fn disable(&mut self, cap_gl: u32) -> Result<Vec<D3DCommand>> {
        self.ctx.disable(cap_gl)
    }

    pub fn blend_func(&mut self, src_gl: u32, dst_gl: u32) -> Result<Vec<D3DCommand>> {
        self.ctx.blend_func(src_gl, dst_gl)
    }

    pub fn depth_func(&mut self, func_gl: u32) -> Result<Vec<D3DCommand>> {
        self.ctx.depth_func(func_gl)
    }

    pub fn viewport(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
        self.ctx.viewport(x, y, width, height)
    }

    pub fn scissor(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
        self.ctx.scissor(x, y, width, height)
    }

    pub fn lightfv(&mut self, light_gl: u32, pname_gl: u32, values: &[f32]) -> Result<()> {
        self.ctx.lightfv(light_gl, pname_gl, values)
    }

    pub fn materialfv(&mut self, face_gl: u32, pname_gl: u32, values: &[f32]) -> Result<()> {
        self.ctx.materialfv(face_gl, pname_gl, values)
    }

    pub fn tex_envi(&mut self, target_gl: u32, pname_gl: u32, value: i32) -> Result<()> {
        self.ctx.tex_envi(target_gl, pname_gl, value)
    }

    pub fn alpha_func(&mut self, func_gl: u32, reference: f32) -> Result<()> {
        self.ctx.alpha_func(func_gl, reference)
    }

    pub fn shade_model(&mut self, model_gl: u32) -> Result<()> {
        self.ctx.shade_model(model_gl)
    }

    /// Bind a raw engine texture handle on `unit` (Phase 5 owns guest
    /// texture names; this is the Phase 3 binding slot).
    pub fn bind_texture(&mut self, unit: usize, texture: Option<u64>) -> Result<Vec<D3DCommand>> {
        self.ctx.bind_texture(unit, texture)
    }

    pub fn active_texture(&mut self, unit_token: u32) -> Result<()> {
        self.ctx.active_texture(unit_token)
    }

    // -- draws (Phase 8) ---------------------------------------------------------

    pub fn draw_arrays(
        &mut self,
        mode_gl: u32,
        first: u32,
        count: u32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx.draw_arrays(mode_gl, first, count, vertices)
    }

    pub fn draw_arrays_instanced(
        &mut self,
        mode_gl: u32,
        first: u32,
        count: u32,
        instance_count: u32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx
            .draw_arrays_instanced(mode_gl, first, count, instance_count, vertices)
    }

    pub fn draw_elements(
        &mut self,
        mode_gl: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx
            .draw_elements(mode_gl, count, index_bytes, ty, vertices)
    }

    pub fn draw_elements_base_vertex(
        &mut self,
        mode_gl: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        base_vertex: i32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx
            .draw_elements_base_vertex(mode_gl, count, index_bytes, ty, base_vertex, vertices)
    }

    pub fn draw_range_elements(
        &mut self,
        mode_gl: u32,
        min: u32,
        max: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx
            .draw_range_elements(mode_gl, min, max, count, index_bytes, ty, vertices)
    }

    pub fn draw_arrays_multi(
        &mut self,
        mode_gl: u32,
        firsts: &[i32],
        counts: &[u32],
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx
            .draw_arrays_multi(mode_gl, firsts, counts, vertices)
    }

    pub fn draw_elements_multi(
        &mut self,
        mode_gl: u32,
        counts: &[u32],
        index_bytes: &[u8],
        ty: IndexType,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.ctx
            .draw_elements_multi(mode_gl, counts, index_bytes, ty, vertices)
    }

    // -- name dispatcher ---------------------------------------------------------

    /// Lower one named `gl*` call with scalar guest arguments (see the
    /// module docs for the slot convention). Pointer-based calls return a
    /// precise unsupported diagnostic naming the typed equivalent.
    pub fn dispatch_named(&mut self, name: &str, args: &[u64]) -> Result<Vec<D3DCommand>> {
        let key = name
            .strip_prefix("gl")
            .or_else(|| name.strip_prefix("GL"))
            .unwrap_or(name)
            .to_ascii_lowercase();
        let empty = Vec::new();
        Ok(match key.as_str() {
            "begin" => {
                self.ctx.begin(arg_u32(args, 0, "mode")?)?;
                empty
            }
            "end" => self.ctx.end()?,
            "vertex2f" => {
                self.ctx
                    .vertex2f(arg_f32(args, 0, "x")?, arg_f32(args, 1, "y")?)?;
                empty
            }
            "vertex3f" => {
                self.ctx.vertex3f(
                    arg_f32(args, 0, "x")?,
                    arg_f32(args, 1, "y")?,
                    arg_f32(args, 2, "z")?,
                )?;
                empty
            }
            "vertex4f" => {
                self.ctx.vertex4f(
                    arg_f32(args, 0, "x")?,
                    arg_f32(args, 1, "y")?,
                    arg_f32(args, 2, "z")?,
                    arg_f32(args, 3, "w")?,
                )?;
                empty
            }
            "vertex2d" => {
                self.ctx
                    .vertex2d(arg_f64(args, 0, "x")?, arg_f64(args, 1, "y")?)?;
                empty
            }
            "vertex3d" => {
                self.ctx.vertex3d(
                    arg_f64(args, 0, "x")?,
                    arg_f64(args, 1, "y")?,
                    arg_f64(args, 2, "z")?,
                )?;
                empty
            }
            "color3f" => {
                self.ctx.color3f(
                    arg_f32(args, 0, "r")?,
                    arg_f32(args, 1, "g")?,
                    arg_f32(args, 2, "b")?,
                )?;
                empty
            }
            "color4f" => {
                self.ctx.color4f(
                    arg_f32(args, 0, "r")?,
                    arg_f32(args, 1, "g")?,
                    arg_f32(args, 2, "b")?,
                    arg_f32(args, 3, "a")?,
                )?;
                empty
            }
            "color3ub" => {
                self.ctx
                    .color3ub(byte_arg(args, 0)?, byte_arg(args, 1)?, byte_arg(args, 2)?)?;
                empty
            }
            "color4ub" => {
                self.ctx.color4ub(
                    byte_arg(args, 0)?,
                    byte_arg(args, 1)?,
                    byte_arg(args, 2)?,
                    byte_arg(args, 3)?,
                )?;
                empty
            }
            "color3d" => {
                self.ctx.color3d(
                    arg_f64(args, 0, "r")?,
                    arg_f64(args, 1, "g")?,
                    arg_f64(args, 2, "b")?,
                )?;
                empty
            }
            "color4d" => {
                self.ctx.color4d(
                    arg_f64(args, 0, "r")?,
                    arg_f64(args, 1, "g")?,
                    arg_f64(args, 2, "b")?,
                    arg_f64(args, 3, "a")?,
                )?;
                empty
            }
            "texcoord1f" => {
                self.ctx.tex_coord1f(arg_f32(args, 0, "s")?)?;
                empty
            }
            "texcoord2f" => {
                self.ctx
                    .tex_coord2f(arg_f32(args, 0, "s")?, arg_f32(args, 1, "t")?)?;
                empty
            }
            "texcoord3f" => {
                self.ctx.tex_coord3f(
                    arg_f32(args, 0, "s")?,
                    arg_f32(args, 1, "t")?,
                    arg_f32(args, 2, "r")?,
                )?;
                empty
            }
            "texcoord4f" => {
                self.ctx.tex_coord4f(
                    arg_f32(args, 0, "s")?,
                    arg_f32(args, 1, "t")?,
                    arg_f32(args, 2, "r")?,
                    arg_f32(args, 3, "q")?,
                )?;
                empty
            }
            "texcoord2d" => {
                self.ctx
                    .tex_coord2d(arg_f64(args, 0, "s")?, arg_f64(args, 1, "t")?)?;
                empty
            }
            "multitexcoord1f" | "multitexcoord2f" | "multitexcoord3f" | "multitexcoord4f" => {
                let unit = texture_unit_arg(args, 0)?;
                let count = match key.as_str() {
                    "multitexcoord1f" => 1,
                    "multitexcoord2f" => 2,
                    "multitexcoord3f" => 3,
                    _ => 4,
                };
                let values: Vec<f32> = (0..count)
                    .map(|offset| arg_f32(args, 1 + offset, "texcoord"))
                    .collect::<Result<Vec<_>>>()?;
                match key.as_str() {
                    "multitexcoord1f" => self.ctx.multi_tex_coord1f(unit, values[0])?,
                    "multitexcoord2f" => self.ctx.multi_tex_coord2f(unit, values[0], values[1])?,
                    "multitexcoord3f" => self
                        .ctx
                        .multi_tex_coord3f(unit, values[0], values[1], values[2])?,
                    _ => self
                        .ctx
                        .multi_tex_coord4f(unit, values[0], values[1], values[2], values[3])?,
                }
                empty
            }
            "normal3f" => {
                self.ctx.normal3f(
                    arg_f32(args, 0, "x")?,
                    arg_f32(args, 1, "y")?,
                    arg_f32(args, 2, "z")?,
                )?;
                empty
            }
            "normal3d" => {
                self.ctx.normal3d(
                    arg_f64(args, 0, "x")?,
                    arg_f64(args, 1, "y")?,
                    arg_f64(args, 2, "z")?,
                )?;
                empty
            }
            "matrixmode" => {
                self.ctx.set_matrix_mode(arg_u32(args, 0, "mode")?)?;
                empty
            }
            "loadidentity" => {
                self.ctx.load_identity()?;
                empty
            }
            "loadmatrixf" => return Err(pointer_call("glLoadMatrixf", "load_matrix")),
            "loadmatrixd" => return Err(pointer_call("glLoadMatrixd", "load_matrix")),
            "multmatrixf" => return Err(pointer_call("glMultMatrixf", "mult_matrix")),
            "pushmatrix" => {
                self.ctx.push_matrix()?;
                empty
            }
            "popmatrix" => {
                self.ctx.pop_matrix()?;
                empty
            }
            "ortho" => {
                self.ctx.ortho(
                    arg_f32(args, 0, "left")?,
                    arg_f32(args, 1, "right")?,
                    arg_f32(args, 2, "bottom")?,
                    arg_f32(args, 3, "top")?,
                    arg_f32(args, 4, "near")?,
                    arg_f32(args, 5, "far")?,
                )?;
                empty
            }
            "frustum" => {
                self.ctx.frustum(
                    arg_f32(args, 0, "left")?,
                    arg_f32(args, 1, "right")?,
                    arg_f32(args, 2, "bottom")?,
                    arg_f32(args, 3, "top")?,
                    arg_f32(args, 4, "near")?,
                    arg_f32(args, 5, "far")?,
                )?;
                empty
            }
            "translatef" => {
                self.ctx.translate(
                    arg_f32(args, 0, "x")?,
                    arg_f32(args, 1, "y")?,
                    arg_f32(args, 2, "z")?,
                )?;
                empty
            }
            "translated" => {
                self.ctx.translate(
                    f64_to_f32(arg_f64(args, 0, "x")?, "glTranslated x")?,
                    f64_to_f32(arg_f64(args, 1, "y")?, "glTranslated y")?,
                    f64_to_f32(arg_f64(args, 2, "z")?, "glTranslated z")?,
                )?;
                empty
            }
            "rotatef" => {
                self.ctx.rotate(
                    arg_f32(args, 0, "angle")?,
                    arg_f32(args, 1, "x")?,
                    arg_f32(args, 2, "y")?,
                    arg_f32(args, 3, "z")?,
                )?;
                empty
            }
            "scalef" => {
                self.ctx.scale(
                    arg_f32(args, 0, "x")?,
                    arg_f32(args, 1, "y")?,
                    arg_f32(args, 2, "z")?,
                )?;
                empty
            }
            "viewport" => {
                self.ctx.viewport(
                    arg_i32(args, 0, "x")?,
                    arg_i32(args, 1, "y")?,
                    arg_i32(args, 2, "width")?,
                    arg_i32(args, 3, "height")?,
                )?;
                empty
            }
            "scissor" => {
                self.ctx.scissor(
                    arg_i32(args, 0, "x")?,
                    arg_i32(args, 1, "y")?,
                    arg_i32(args, 2, "width")?,
                    arg_i32(args, 3, "height")?,
                )?;
                empty
            }
            "depthrangef" => {
                self.ctx
                    .depth_range(arg_f32(args, 0, "near")?, arg_f32(args, 1, "far")?)?;
                empty
            }
            "depthrange" => {
                self.ctx.depth_range(
                    f64_to_f32(arg_f64(args, 0, "near")?, "glDepthRange near")?,
                    f64_to_f32(arg_f64(args, 1, "far")?, "glDepthRange far")?,
                )?;
                empty
            }
            "enable" => self.ctx.enable(arg_u32(args, 0, "cap")?)?,
            "disable" => self.ctx.disable(arg_u32(args, 0, "cap")?)?,
            "blendfunc" => self
                .ctx
                .blend_func(arg_u32(args, 0, "src")?, arg_u32(args, 1, "dst")?)?,
            "blendfuncseparate" => self.ctx.blend_func_separate(
                arg_u32(args, 0, "src")?,
                arg_u32(args, 1, "dst")?,
                arg_u32(args, 2, "src-alpha")?,
                arg_u32(args, 3, "dst-alpha")?,
            )?,
            "blendequation" => self.ctx.blend_equation(arg_u32(args, 0, "mode")?)?,
            "depthfunc" => self.ctx.depth_func(arg_u32(args, 0, "func")?)?,
            "depthmask" => {
                self.ctx.depth_mask(arg_bool(args, 0, "mask")?)?;
                empty
            }
            "cullface" => self.ctx.cull_face(arg_u32(args, 0, "face")?)?,
            "frontface" => self.ctx.front_face(arg_u32(args, 0, "winding")?)?,
            "polygonmode" => {
                self.ctx
                    .polygon_mode(arg_u32(args, 0, "face")?, arg_u32(args, 1, "mode")?)?;
                empty
            }
            "shademodel" => {
                self.ctx.shade_model(arg_u32(args, 0, "model")?)?;
                empty
            }
            "alphafunc" => {
                self.ctx
                    .alpha_func(arg_u32(args, 0, "func")?, arg_f32(args, 1, "reference")?)?;
                empty
            }
            "fogf" => {
                self.ctx
                    .fogf(arg_u32(args, 0, "pname")?, arg_f32(args, 1, "value")?)?;
                empty
            }
            "fogfv" => return Err(pointer_call("glFogfv", "fogfv (typed context API)")),
            "texenvi" => {
                self.ctx.tex_envi(
                    arg_u32(args, 0, "target")?,
                    arg_u32(args, 1, "pname")?,
                    arg_i32(args, 2, "value")?,
                )?;
                empty
            }
            "texenvf" => {
                self.ctx.tex_envf(
                    arg_u32(args, 0, "target")?,
                    arg_u32(args, 1, "pname")?,
                    arg_f32(args, 2, "value")?,
                )?;
                empty
            }
            "lightf" => {
                self.ctx.lightf(
                    arg_u32(args, 0, "light")?,
                    arg_u32(args, 1, "pname")?,
                    arg_f32(args, 2, "value")?,
                )?;
                empty
            }
            "lightfv" => return Err(pointer_call("glLightfv", "lightfv")),
            "materialf" => {
                self.ctx.materialf(
                    arg_u32(args, 0, "face")?,
                    arg_u32(args, 1, "pname")?,
                    arg_f32(args, 2, "value")?,
                )?;
                empty
            }
            "materialfv" => return Err(pointer_call("glMaterialfv", "materialfv")),
            "colormaterial" => {
                self.ctx
                    .color_material(arg_u32(args, 0, "face")?, arg_u32(args, 1, "mode")?)?;
                empty
            }
            "texgeni" | "texgenf" | "texgend" | "texgenfv" => {
                return Err(NexError::Unsupported(
                    "OpenGL dispatch: glTexGen* texture coordinate generation is not supported by the CPU pipeline (see GlContext::tex_gen)",
                ));
            }
            "pointsize" => {
                self.ctx.point_size(arg_f32(args, 0, "size")?)?;
                empty
            }
            "linewidth" => {
                self.ctx.line_width(arg_f32(args, 0, "width")?)?;
                empty
            }
            "activetexture" => {
                self.ctx.active_texture(arg_u32(args, 0, "unit")?)?;
                empty
            }
            "bindtexture" => {
                return Err(pointer_call(
                    "glBindTexture",
                    "bind_texture (Phase 5 texture-name registry supplies the raw handle)",
                ));
            }
            "drawarrays"
            | "drawelements"
            | "drawrangeelements"
            | "drawarraysinstanced"
            | "drawelementsinstanced"
            | "multidrawarrays"
            | "multidrawelements"
            | "multidrawelementsbasevertex"
            | "drawelementsbasevertex"
            | "drawelementsinstancedbasevertex" => {
                return Err(NexError::Graphics(format!(
                    "OpenGL dispatch: {name} needs decoded vertex/index arrays; use the typed GlTranslator draw_* methods (Phase 4 supplies the arrays)"
                )));
            }
            other => {
                return Err(NexError::Graphics(format!(
                    "OpenGL dispatch: unknown or unsupported gl call '{name}' (normalised '{other}'); supported scalar calls are the Phase 3 fixed-function set, draws go through the typed draw_* API"
                )));
            }
        })
    }
}

fn byte_arg(args: &[u64], index: usize) -> Result<u8> {
    Ok(u8::try_from(arg_u32(args, index, "byte")? & 0xFF).unwrap_or(0))
}

fn f64_to_f32(value: f64, what: &str) -> Result<f32> {
    if !value.is_finite() {
        return Err(NexError::Graphics(format!(
            "OpenGL dispatch: {what} must be finite"
        )));
    }
    #[allow(clippy::cast_possible_truncation)]
    let out = value as f32;
    if out.is_finite() {
        Ok(out)
    } else {
        Err(NexError::Graphics(format!(
            "OpenGL dispatch: {what} must be finite"
        )))
    }
}

fn texture_unit_arg(args: &[u64], index: usize) -> Result<usize> {
    let token = arg_u32(args, index, "texture unit")?;
    if !(gl::TEXTURE0..gl::TEXTURE0 + 8).contains(&token) {
        return Err(NexError::Graphics(format!(
            "OpenGL dispatch: texture unit token {token:#x} is outside GL_TEXTURE0..GL_TEXTURE7"
        )));
    }
    Ok((token - gl::TEXTURE0) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_graphics::D3DCommand;

    fn f32_bits(value: f32) -> u64 {
        u64::from(value.to_bits())
    }

    fn ortho_translator() -> GlTranslator {
        let mut tr = GlTranslator::new(64, 64);
        tr.dispatch_named("glMatrixMode", &[u64::from(gl::PROJECTION)])
            .unwrap();
        tr.dispatch_named(
            "glOrtho",
            &[
                f32_bits(-1.0),
                f32_bits(1.0),
                f32_bits(-1.0),
                f32_bits(1.0),
                f32_bits(-1.0),
                f32_bits(1.0),
            ],
        )
        .unwrap();
        tr.dispatch_named("glMatrixMode", &[u64::from(gl::MODELVIEW)])
            .unwrap();
        tr
    }

    #[test]
    fn dispatch_immediate_triangle() {
        let mut tr = ortho_translator();
        tr.dispatch_named("glBegin", &[u64::from(gl::TRIANGLES)])
            .unwrap();
        tr.dispatch_named("glColor3f", &[f32_bits(1.0), f32_bits(0.0), f32_bits(0.0)])
            .unwrap();
        for (x, y) in [(-0.5f32, -0.5f32), (0.5, -0.5), (0.0, 0.5)] {
            tr.dispatch_named("glVertex3f", &[f32_bits(x), f32_bits(y), f32_bits(0.0)])
                .unwrap();
        }
        let commands = tr.dispatch_named("glEnd", &[]).unwrap();
        let draws: Vec<_> = commands
            .iter()
            .filter(|cmd| matches!(cmd, D3DCommand::DrawTriangles { .. }))
            .collect();
        assert_eq!(draws.len(), 1);
        if let D3DCommand::DrawTriangles { vertices, .. } = draws[0] {
            assert_eq!(vertices.len(), 3);
            assert_eq!(vertices[0].color, gfx_core::Rgba8::RED);
        }
    }

    #[test]
    fn dispatch_matrix_and_signed_args() {
        let mut tr = ortho_translator();
        // glTranslated is an f64-slot call.
        tr.dispatch_named(
            "glTranslated",
            &[0.5f64.to_bits(), 0.0f64.to_bits(), 0.0f64.to_bits()],
        )
        .unwrap();
        tr.begin(gl::TRIANGLES).unwrap();
        tr.vertex3f(-0.5, -0.5, 0.0).unwrap();
        tr.vertex3f(0.5, -0.5, 0.0).unwrap();
        tr.vertex3f(0.0, 0.5, 0.0).unwrap();
        let commands = tr.end().unwrap();
        let draw = commands
            .iter()
            .find_map(|cmd| match cmd {
                D3DCommand::DrawTriangles { vertices, .. } => Some(vertices),
                _ => None,
            })
            .unwrap();
        let ndc = tr.context().camera().world_to_ndc(draw[0].position);
        assert!((ndc.x - 0.0).abs() < 1e-4, "translated x ndc {ndc:?}");
    }

    #[test]
    fn dispatch_errors_are_precise() {
        let mut tr = GlTranslator::new(64, 64);
        assert!(tr.dispatch_named("glVertex3f", &[0, 0, 0]).is_err());
        let err = tr.dispatch_named("glDrawArrays", &[4, 0, 3]).unwrap_err();
        assert!(err.to_string().contains("typed"), "{err}");
        let err = tr
            .dispatch_named("glLightfv", &[0x4000, 0x1203, 0])
            .unwrap_err();
        assert!(err.to_string().contains("lightfv"), "{err}");
        let err = tr.dispatch_named("glFrobnicate", &[]).unwrap_err();
        assert!(err.to_string().contains("glFrobnicate"), "{err}");
        let err = tr
            .dispatch_named("glBegin", &[u64::from(gl::TRIANGLES_ADJACENCY)])
            .unwrap_err();
        assert!(err.to_string().contains("adjacency"), "{err}");
        assert!(tr.dispatch_named("glBegin", &[]).is_err(), "missing arg");
    }

    #[test]
    fn typed_draws_round_trip() {
        let mut tr = ortho_translator();
        let vertices = vec![
            Vertex::new(
                gfx_core::Vec3::new(-0.5, -0.5, 0.0),
                gfx_core::Vec3::new(0.0, 0.0, 1.0),
                gfx_core::Vec2::new(0.0, 0.0),
                gfx_core::Rgba8::WHITE,
            ),
            Vertex::new(
                gfx_core::Vec3::new(0.5, -0.5, 0.0),
                gfx_core::Vec3::new(0.0, 0.0, 1.0),
                gfx_core::Vec2::new(0.0, 0.0),
                gfx_core::Rgba8::WHITE,
            ),
            Vertex::new(
                gfx_core::Vec3::new(0.0, 0.5, 0.0),
                gfx_core::Vec3::new(0.0, 0.0, 1.0),
                gfx_core::Vec2::new(0.0, 0.0),
                gfx_core::Rgba8::WHITE,
            ),
        ];
        let commands = tr.draw_arrays(gl::TRIANGLES, 0, 3, &vertices).unwrap();
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, D3DCommand::DrawTriangles { .. }))
        );
        let commands = tr
            .draw_elements_base_vertex(
                gl::TRIANGLES,
                3,
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                0,
                &vertices,
            )
            .unwrap();
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, D3DCommand::DrawTriangles { .. }))
        );
        // State fold order: enabling depth emits a fold before the draw.
        let mut stream = tr.enable(gl::DEPTH_TEST).unwrap();
        stream.extend(tr.draw_arrays(gl::TRIANGLES, 0, 3, &vertices).unwrap());
        assert!(stream.len() >= 2);
    }

    #[test]
    fn arg_decoders() {
        let args = [u64::from(0xDEAD_BEEF_u32), f32_bits(-1.5), 7];
        assert_eq!(arg_u32(&args, 0, "x").unwrap(), 0xDEAD_BEEF);
        assert_eq!(arg_i32(&args, 0, "x").unwrap(), -559_038_737);
        assert_eq!(arg_f32(&args, 1, "x").unwrap(), -1.5);
        assert!(arg_bool(&args, 2, "x").unwrap());
        assert!(arg_u32(&args, 9, "x").is_err());
    }
}

// ===========================================================================
// Phase 1 — `opengl32.dll` / WGL / GDI pixel-format native module
// ===========================================================================
//
// The [`GlTranslator`] above lowers decoded GL calls for Phases 3/8. This
// section is the Phase 1 Win32-facing surface it builds on: a guest-visible
// `opengl32.dll` native module (plus canonical `gdi32.dll`
// pixel-format/`SwapBuffers` exports and `user32.dll` `GetDC`/`ReleaseDC`)
// implemented as pure guest state. No host OpenGL/GPU library is loaded or
// linked. Registration goes through `Win32::register_native_module` from
// [`register_opengl_modules`], which `Win32::new()` calls; `glew32.dll` is
// registered afterwards by `crate::glcompat`. Evidence and the full API
// matrix live in `docs/graphics/OPENGL_COMPATIBILITY_PLAN.md`; the code
// mirror is [`OPENGL32_EXPORT_MATRIX`] / [`GDI32_EXPORTS`] /
// [`UNSUPPORTED_GL_EXPORTS`].
//
// Argument encoding at the dispatch layer (the existing `&[u64]` model):
// floating-point arguments are raw IEEE-754 bits in the arg slot (`f32`
// for `glClearColor` & friends, `f64` for legacy `glClearDepth`); host-side
// APIs on [`OpenGlManager`] take real floats. GL errors are reported
// through the sticky per-context error word (`glGetError`), not
// `GetLastError`; WGL/GDI entry points set `GetLastError` like Win32.
// `SwapBuffers` ends a CPU frame (see [`OpenGlManager::swap_buffers`]).

use std::collections::{BTreeMap, BTreeSet};

use nexarch_common::{GuestMemory, Protect};

use crate::api::{NativeExport, NativeModule, NativeThunk, Win32};
use crate::error_codes::*;

/// Guest module name for the WGL/OpenGL exports.
pub const OPENGL32_MODULE: &str = "opengl32.dll";
/// Guest module name for the canonical pixel-format/`SwapBuffers` exports.
pub const GDI32_MODULE: &str = "gdi32.dll";
/// Fixed guest base of the registered `opengl32.dll` module.
/// (Builtin stub bases occupy `0x7000_0000..=0x7016_0000`; dynamic module
/// bases start at `0x7100_0000` — keep fixed bases clear of both ranges.)
pub const OPENGL32_BASE: u64 = 0x7017_0000;
/// Fixed guest base of the registered `gdi32.dll` module.
pub const GDI32_BASE: u64 = 0x7018_0000;
/// First guest `HGLRC` handle handed out (monotonic, never reused).
pub const FIRST_CONTEXT_HANDLE: u64 = 0x6700_0000;
/// First synthetic DC handle handed out by `GetDC`.
pub const FIRST_DC_HANDLE: u64 = 0xDC00_0000;
/// Size in bytes of the guest `PIXELFORMATDESCRIPTOR` layout written here.
pub const PIXELFORMATDESCRIPTOR_SIZE: usize = 36;
/// The one pixel format (index 1) offered in Phase 1.
pub const ONLY_PIXEL_FORMAT_INDEX: i32 = 1;

/// WGL extension string returned by `wglGetExtensionsStringARB/EXT`.
pub const WGL_EXTENSIONS_STRING: &str = "WGL_ARB_create_context \
    WGL_ARB_extensions_string WGL_EXT_extensions_string WGL_EXT_swap_control";
/// `GL_EXTENSIONS` string returned by `glGetString(GL_EXTENSIONS)`.
pub const GL_EXTENSIONS_STRING: &str =
    "GL_ARB_framebuffer_object GL_EXT_framebuffer_object GL_EXT_swap_control";
/// `GL_VERSION` string. Deliberately modest: this is a state surface, not a
/// claim of a full GL 4.x implementation.
pub const GL_VERSION_STRING: &str = "2.1.0 NexArch CPU GL (Phase 1 state surface)";
/// `GL_VENDOR` string.
pub const GL_VENDOR_STRING: &str = "NexArch";
/// `GL_RENDERER` string.
pub const GL_RENDERER_STRING: &str = "NexArch CPU Rasterizer (no GPU)";

// --- GL constants (subset used by Phase 1) ----------------------------------

/// `GL_NO_ERROR`.
pub const GL_NO_ERROR: u32 = 0x0000;
/// `GL_INVALID_ENUM`.
pub const GL_INVALID_ENUM: u32 = 0x0500;
/// `GL_INVALID_VALUE`.
pub const GL_INVALID_VALUE: u32 = 0x0501;
/// `GL_INVALID_OPERATION`.
pub const GL_INVALID_OPERATION: u32 = 0x0502;
/// `GL_OUT_OF_MEMORY`.
pub const GL_OUT_OF_MEMORY: u32 = 0x0505;

/// `GL_COLOR_BUFFER_BIT`.
pub const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
/// `GL_DEPTH_BUFFER_BIT`.
pub const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
/// `GL_STENCIL_BUFFER_BIT`.
pub const GL_STENCIL_BUFFER_BIT: u32 = 0x0400;
/// `GL_ACCUM_BUFFER_BIT`.
pub const GL_ACCUM_BUFFER_BIT: u32 = 0x0200;

/// `GL_VENDOR`.
pub const GL_VENDOR: u32 = 0x1F00;
/// `GL_RENDERER`.
pub const GL_RENDERER: u32 = 0x1F01;
/// `GL_VERSION`.
pub const GL_VERSION: u32 = 0x1F02;
/// `GL_EXTENSIONS`.
pub const GL_EXTENSIONS: u32 = 0x1F03;

/// `GL_VIEWPORT` (`glGetIntegerv` pname).
pub const GL_VIEWPORT: u32 = 0x0BA2;
/// `GL_DEPTH_TEST` (cap).
pub const GL_DEPTH_TEST: u32 = 0x0B71;
/// `GL_STENCIL_TEST` (cap).
pub const GL_STENCIL_TEST: u32 = 0x0B90;
/// `GL_SCISSOR_TEST` (cap). Numerically aliases `GL_SCISSOR_BOX`.
pub const GL_SCISSOR_TEST: u32 = 0x0BC0;
/// `GL_SCISSOR_BOX` (`glGetIntegerv` pname).
pub const GL_SCISSOR_BOX: u32 = 0x0BC0;
/// `GL_BLEND` (cap).
pub const GL_BLEND: u32 = 0x0BE2;
/// `GL_CULL_FACE` (cap).
pub const GL_CULL_FACE: u32 = 0x0B44;
/// `GL_TEXTURE_2D` (cap/target).
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
/// `GL_TEXTURE_1D` (target subset).
pub const GL_TEXTURE_1D: u32 = 0x0DE0;

/// `GL_COLOR_CLEAR_VALUE` pname.
pub const GL_COLOR_CLEAR_VALUE: u32 = 0x0C22;
/// `GL_DEPTH_CLEAR_VALUE` pname.
pub const GL_DEPTH_CLEAR_VALUE: u32 = 0x0B73;
/// `GL_STENCIL_CLEAR_VALUE` pname.
pub const GL_STENCIL_CLEAR_VALUE: u32 = 0x0B91;
/// `GL_COLOR_WRITEMASK` pname.
pub const GL_COLOR_WRITEMASK: u32 = 0x0C57;
/// `GL_MAX_TEXTURE_SIZE` pname (stub cap reported by queries).
pub const GL_MAX_TEXTURE_SIZE: u32 = 0x0D33;
/// Reported `GL_MAX_TEXTURE_SIZE` value.
pub const REPORTED_MAX_TEXTURE_SIZE: i32 = 16384;

/// `GL_DRAW_FRAMEBUFFER_BINDING` pname.
pub const GL_DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
/// `GL_READ_FRAMEBUFFER_BINDING` pname.
pub const GL_READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
/// `GL_RENDERBUFFER_BINDING` pname.
pub const GL_RENDERBUFFER_BINDING: u32 = 0x8CA7;

/// `GL_FRAMEBUFFER` target.
pub const GL_FRAMEBUFFER: u32 = 0x8D40;
/// `GL_DRAW_FRAMEBUFFER` target.
pub const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
/// `GL_READ_FRAMEBUFFER` target.
pub const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
/// `GL_RENDERBUFFER` target.
pub const GL_RENDERBUFFER: u32 = 0x8D41;
/// `GL_FRAMEBUFFER_COMPLETE` status.
pub const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
/// `GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT` status.
pub const GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT: u32 = 0x8CD6;
/// `GL_COLOR_ATTACHMENT0` (color attachments are `0x8CE0..=0x8CEF`).
pub const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
/// `GL_DEPTH_ATTACHMENT`.
pub const GL_DEPTH_ATTACHMENT: u32 = 0x8D00;
/// `GL_DEPTH_STENCIL_ATTACHMENT`.
pub const GL_DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
/// `GL_STENCIL_ATTACHMENT` slot selector.
pub const GL_STENCIL_ATTACHMENT: u32 = 0x8D20;

/// `GL_ALWAYS` (depth/stencil/alpha func default & enum member).
pub const GL_ALWAYS: u32 = 0x0207;
/// `GL_LESS`.
pub const GL_LESS: u32 = 0x0201;
/// `GL_KEEP`.
pub const GL_KEEP: u32 = 0x1E00;
/// `GL_BACK` (cull-face default).
pub const GL_BACK: u32 = 0x0405;
/// `GL_CCW` (front-face default).
pub const GL_CCW: u32 = 0x0901;
/// `GL_FILL` (polygon-mode default).
pub const GL_FILL: u32 = 0x1B02;
/// `GL_FRONT_AND_BACK`.
pub const GL_FRONT_AND_BACK: u32 = 0x040C;

/// `GL_MODELVIEW` matrix mode.
pub const GL_MODELVIEW: u32 = 0x1700;
/// `GL_PROJECTION` matrix mode.
pub const GL_PROJECTION: u32 = 0x1701;
/// `GL_TEXTURE` matrix mode.
pub const GL_TEXTURE: u32 = 0x1702;
/// `GL_COLOR` matrix mode.
pub const GL_COLOR: u32 = 0x1800;
/// `GL_MODELVIEW_MATRIX` pname (`glGetFloatv`).
pub const GL_MODELVIEW_MATRIX: u32 = 0x0BA6;
/// `GL_PROJECTION_MATRIX` pname (`glGetFloatv`).
pub const GL_PROJECTION_MATRIX: u32 = 0x0BA7;
/// `GL_TEXTURE_MATRIX` pname (`glGetFloatv`).
pub const GL_TEXTURE_MATRIX: u32 = 0x0BA8;

// --- Pixel formats -----------------------------------------------------------

/// `PFD_DRAW_TO_WINDOW`.
pub const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
/// `PFD_SUPPORT_OPENGL`.
pub const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;
/// `PFD_DOUBLEBUFFER`.
pub const PFD_DOUBLEBUFFER: u32 = 0x0000_0001;
/// `PFD_TYPE_RGBA`.
pub const PFD_TYPE_RGBA: u8 = 0;

/// One guest `PIXELFORMATDESCRIPTOR` (36-byte layout, see
/// [`PIXELFORMATDESCRIPTOR_SIZE`]). Only format index 1 exists in Phase 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelFormatDesc {
    /// `nVersion` written to the guest (1).
    pub version: u16,
    /// `dwFlags`.
    pub flags: u32,
    /// `iPixelType` (`PFD_TYPE_RGBA` = 0).
    pub pixel_type: u8,
    /// `cColorBits`.
    pub color_bits: u8,
    /// `cRedBits`.
    pub red_bits: u8,
    /// `cGreenBits`.
    pub green_bits: u8,
    /// `cBlueBits`.
    pub blue_bits: u8,
    /// `cAlphaBits`.
    pub alpha_bits: u8,
    /// `cAccumBits`.
    pub accum_bits: u8,
    /// `cAccumRedBits`.
    pub accum_red_bits: u8,
    /// `cAccumGreenBits`.
    pub accum_green_bits: u8,
    /// `cAccumBlueBits`.
    pub accum_blue_bits: u8,
    /// `cAccumAlphaBits`.
    pub accum_alpha_bits: u8,
    /// `cDepthBits`.
    pub depth_bits: u8,
    /// `cStencilBits`.
    pub stencil_bits: u8,
    /// `cAuxBuffers`.
    pub aux_buffers: u8,
    /// `iLayerType`.
    pub layer_type: u8,
    /// `dwLayerMask`.
    pub layer_mask: u32,
    /// `dwVisibleMask`.
    pub visible_mask: u32,
    /// `dwDamageMask`.
    pub damage_mask: u32,
}

impl PixelFormatDesc {
    /// The single Phase 1 format: RGBA8888, depth 24, stencil 8,
    /// double-buffered, draw-to-window, OpenGL-supporting.
    #[must_use]
    pub const fn rgba8_depth24_double() -> Self {
        Self {
            version: 1,
            flags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            pixel_type: PFD_TYPE_RGBA,
            color_bits: 32,
            red_bits: 8,
            green_bits: 8,
            blue_bits: 8,
            alpha_bits: 8,
            accum_bits: 0,
            accum_red_bits: 0,
            accum_green_bits: 0,
            accum_blue_bits: 0,
            accum_alpha_bits: 0,
            depth_bits: 24,
            stencil_bits: 8,
            aux_buffers: 0,
            layer_type: 0,
            layer_mask: 0,
            visible_mask: 0,
            damage_mask: 0,
        }
    }

    /// Write the descriptor into guest memory at `addr` (36 bytes).
    pub fn write_to<M: GuestMemory>(&self, mem: &mut M, addr: u64) -> Result<()> {
        let mut buf = [0u8; PIXELFORMATDESCRIPTOR_SIZE];
        buf[0..2].copy_from_slice(&(PIXELFORMATDESCRIPTOR_SIZE as u16).to_le_bytes());
        buf[2..4].copy_from_slice(&self.version.to_le_bytes());
        buf[4..8].copy_from_slice(&self.flags.to_le_bytes());
        let bytes = [
            self.pixel_type,
            self.color_bits,
            self.red_bits,
            self.green_bits,
            self.blue_bits,
            self.alpha_bits,
            self.accum_bits,
            self.accum_red_bits,
            self.accum_green_bits,
            self.accum_blue_bits,
            self.accum_alpha_bits,
            self.depth_bits,
            self.stencil_bits,
            self.aux_buffers,
            self.layer_type,
            0, // bReserved
        ];
        buf[8..24].copy_from_slice(&bytes);
        buf[24..28].copy_from_slice(&self.layer_mask.to_le_bytes());
        buf[28..32].copy_from_slice(&self.visible_mask.to_le_bytes());
        buf[32..36].copy_from_slice(&self.damage_mask.to_le_bytes());
        mem.write(addr, &buf)
    }

    /// Read a guest template descriptor. `nSize` is not validated here;
    /// callers that care check [`Self::n_size_at`].
    pub fn read_from<M: GuestMemory>(mem: &M, addr: u64) -> Result<Self> {
        let mut buf = [0u8; PIXELFORMATDESCRIPTOR_SIZE];
        mem.read(addr, &mut buf)?;
        let u16_at = |off: usize| u16::from_le_bytes([buf[off], buf[off + 1]]);
        let u32_at =
            |off: usize| u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        Ok(Self {
            version: u16_at(2),
            flags: u32_at(4),
            pixel_type: buf[8],
            color_bits: buf[9],
            red_bits: buf[10],
            green_bits: buf[11],
            blue_bits: buf[12],
            alpha_bits: buf[13],
            accum_bits: buf[14],
            accum_red_bits: buf[15],
            accum_green_bits: buf[16],
            accum_blue_bits: buf[17],
            accum_alpha_bits: buf[18],
            depth_bits: buf[19],
            stencil_bits: buf[20],
            aux_buffers: buf[21],
            layer_type: buf[22],
            layer_mask: u32_at(24),
            visible_mask: u32_at(28),
            damage_mask: u32_at(32),
        })
    }

    /// The `nSize` field of a guest descriptor at `addr` (0 if unreadable).
    #[must_use]
    pub fn n_size_at<M: GuestMemory>(mem: &M, addr: u64) -> u16 {
        let mut b = [0u8; 2];
        mem.read(addr, &mut b).map_or(0, |()| u16::from_le_bytes(b))
    }
}

impl Default for PixelFormatDesc {
    fn default() -> Self {
        Self::rgba8_depth24_double()
    }
}

// --- Context objects ----------------------------------------------------------

/// Requested context profile (`WGL_CONTEXT_PROFILE_MASK_ARB`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlProfile {
    /// No preference (legacy context).
    #[default]
    Any,
    /// `WGL_CONTEXT_CORE_PROFILE_BIT_ARB`.
    Core,
    /// `WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB`.
    Compatibility,
}

/// Parsed `wglCreateContextAttribsARB` attribute list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextAttribs {
    /// `WGL_CONTEXT_MAJOR_VERSION_ARB` (default 1).
    pub major_version: i32,
    /// `WGL_CONTEXT_MINOR_VERSION_ARB` (default 0).
    pub minor_version: i32,
    /// `WGL_CONTEXT_PROFILE_MASK_ARB`.
    pub profile: GlProfile,
    /// `WGL_CONTEXT_FLAGS_ARB`.
    pub flags: u32,
    /// `WGL_CONTEXT_LAYER_PLANE_ARB`.
    pub layer_plane: i32,
}

impl Default for ContextAttribs {
    fn default() -> Self {
        Self {
            major_version: 1,
            minor_version: 0,
            profile: GlProfile::Any,
            flags: 0,
            layer_plane: 0,
        }
    }
}

/// `WGL_CONTEXT_MAJOR_VERSION_ARB`.
pub const WGL_CONTEXT_MAJOR_VERSION_ARB: i32 = 0x2091;
/// `WGL_CONTEXT_MINOR_VERSION_ARB`.
pub const WGL_CONTEXT_MINOR_VERSION_ARB: i32 = 0x2092;
/// `WGL_CONTEXT_PROFILE_MASK_ARB`.
pub const WGL_CONTEXT_PROFILE_MASK_ARB: i32 = 0x9126;
/// `WGL_CONTEXT_FLAGS_ARB`.
pub const WGL_CONTEXT_FLAGS_ARB: i32 = 0x2094;
/// `WGL_CONTEXT_LAYER_PLANE_ARB`.
pub const WGL_CONTEXT_LAYER_PLANE_ARB: i32 = 0x2090;
/// `WGL_CONTEXT_CORE_PROFILE_BIT_ARB`.
pub const WGL_CONTEXT_CORE_PROFILE_BIT_ARB: i32 = 0x0001;
/// `WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB`.
pub const WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB: i32 = 0x0002;

/// Parse an attrib pair list (terminated by a zero key). `Err` on an
/// unknown attribute, a dangling key without a value, or a profile mask
/// naming both core and compatibility profiles.
pub fn parse_context_attribs(list: &[i32]) -> std::result::Result<ContextAttribs, ()> {
    let mut out = ContextAttribs::default();
    let mut i = 0usize;
    while i < list.len() {
        let key = list[i];
        if key == 0 {
            return Ok(out);
        }
        let Some(&value) = list.get(i + 1) else {
            return Err(());
        };
        match key {
            WGL_CONTEXT_MAJOR_VERSION_ARB => out.major_version = value,
            WGL_CONTEXT_MINOR_VERSION_ARB => out.minor_version = value,
            WGL_CONTEXT_PROFILE_MASK_ARB => {
                let core = value & WGL_CONTEXT_CORE_PROFILE_BIT_ARB != 0;
                let compat = value & WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB != 0;
                if core && compat {
                    return Err(());
                }
                out.profile = if core {
                    GlProfile::Core
                } else if compat {
                    GlProfile::Compatibility
                } else {
                    GlProfile::Any
                };
            }
            WGL_CONTEXT_FLAGS_ARB => out.flags = value as u32,
            WGL_CONTEXT_LAYER_PLANE_ARB => out.layer_plane = value,
            _ => return Err(()),
        }
        i += 2;
    }
    Ok(out)
}

/// One framebuffer attachment binding (texture or renderbuffer name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attachment {
    /// `glFramebufferTexture2D` binding.
    Texture(u32),
    /// `glFramebufferRenderbuffer` binding.
    Renderbuffer(u32),
}

/// A guest framebuffer object: its attachment slots only (no pixels yet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramebufferObject {
    /// Object name.
    pub id: u32,
    /// Attachment token (`GL_COLOR_ATTACHMENT0+i`, depth, …) → binding.
    pub attachments: BTreeMap<u32, Attachment>,
}

impl FramebufferObject {
    #[must_use]
    pub const fn new(id: u32) -> Self {
        Self {
            id,
            attachments: BTreeMap::new(),
        }
    }
}

/// A guest renderbuffer object: allocation parameters only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderbufferObject {
    /// Object name.
    pub id: u32,
    /// `glRenderbufferStorage` internal format (0 = unallocated).
    pub internal_format: u32,
    /// `glRenderbufferStorage` width.
    pub width: i32,
    /// `glRenderbufferStorage` height.
    pub height: i32,
}

impl RenderbufferObject {
    #[must_use]
    pub const fn new(id: u32) -> Self {
        Self {
            id,
            internal_format: 0,
            width: 0,
            height: 0,
        }
    }
}

/// Guest GL context (`HGLRC`): recorded state, FBO tables, viewport/clear
/// state, per-mode matrices, sticky error, and per-frame counters. This is
/// the Phase 1 "context object"; pixel execution arrives in later phases.
/// (GL's error model is a single sticky first-error word drained by
/// `glGetError`, modelled here as a one-deep error stack.)
#[derive(Clone, Debug)]
pub struct GuestGlContext {
    /// Guest handle (`HGLRC` value).
    pub handle: u64,
    /// DC this context is (last) associated with.
    pub dc: u64,
    /// Pixel-format index bound to the DC at creation (0 = none set).
    pub pixel_format_index: i32,
    /// Requested major version.
    pub major_version: i32,
    /// Requested minor version.
    pub minor_version: i32,
    /// Requested profile.
    pub profile: GlProfile,
    /// `WGL_CONTEXT_FLAGS_ARB` value.
    pub flags: u32,
    /// Share-group head handle (the context's own handle if unshared).
    pub share_group: u64,
    /// Context this one shares lists with, if via `wglShareLists`.
    pub shared_with: Option<u64>,
    /// `glViewport` state `[x, y, width, height]`.
    pub viewport: [i32; 4],
    /// `glScissor` state `[x, y, width, height]`.
    pub scissor_box: [i32; 4],
    /// `glClearColor` state.
    pub clear_color: [f32; 4],
    /// `glClearDepth`/`glClearDepthf` state.
    pub clear_depth: f64,
    /// `glClearStencil` state.
    pub clear_stencil: i32,
    /// `glColorMask` state `[r, g, b, a]`.
    pub color_mask: [bool; 4],
    /// `glDepthMask` state.
    pub depth_mask: bool,
    /// `glDepthFunc` state (default `GL_LESS`).
    pub depth_func: u32,
    /// `glBlendFunc` source factor (default `GL_ONE` = 1).
    pub blend_src: u32,
    /// `glBlendFunc` destination factor (default `GL_ZERO` = 0).
    pub blend_dst: u32,
    /// `glCullFace` mode (default `GL_BACK`).
    pub cull_face_mode: u32,
    /// `glFrontFace` mode (default `GL_CCW`).
    pub front_face_mode: u32,
    /// `glAlphaFunc` function (default `GL_ALWAYS`).
    pub alpha_func: u32,
    /// `glAlphaFunc` reference value.
    pub alpha_ref: f32,
    /// `glPolygonMode` face (default `GL_FRONT_AND_BACK`).
    pub polygon_mode_face: u32,
    /// `glPolygonMode` mode (default `GL_FILL`).
    pub polygon_mode: u32,
    /// `glLineWidth` state.
    pub line_width: f32,
    /// `glPolygonOffset` factor.
    pub polygon_offset_factor: f32,
    /// `glPolygonOffset` units.
    pub polygon_offset_units: f32,
    /// `glStencilFunc` function (default `GL_ALWAYS`).
    pub stencil_func: u32,
    /// `glStencilFunc` reference value.
    pub stencil_ref: i32,
    /// `glStencilMask` value.
    pub stencil_value_mask: u32,
    /// `glStencilOp` `[fail, zfail, zpass]` (default `GL_KEEP`).
    pub stencil_op: [u32; 3],
    /// `glHint` target (last call).
    pub hint_target: u32,
    /// `glHint` mode (last call).
    pub hint_mode: u32,
    /// Current fixed-function matrix mode (`GL_MODELVIEW` default);
    /// Phase 1 records matrices per mode, Phase 3 applies them.
    pub matrix_mode: u32,
    /// Fixed-function matrices by mode (missing mode = identity).
    pub matrices: BTreeMap<u32, [f32; 16]>,
    /// `glPixelStorei` recorded parameters.
    pub pixel_store: BTreeMap<u32, i32>,
    /// Enabled caps (`glEnable` set).
    pub enabled: BTreeSet<u32>,
    /// Sticky first GL error, cleared by `glGetError`.
    pub error: u32,
    /// Bound draw framebuffer name (0 = default framebuffer).
    pub draw_framebuffer: u32,
    /// Bound read framebuffer name (0 = default framebuffer).
    pub read_framebuffer: u32,
    /// Bound renderbuffer name.
    pub bound_renderbuffer: u32,
    /// Live texture names.
    pub textures: BTreeSet<u32>,
    /// Bound `GL_TEXTURE_2D` name.
    pub bound_texture_2d: u32,
    /// Framebuffer objects by name.
    pub framebuffers: BTreeMap<u32, FramebufferObject>,
    /// Renderbuffer objects by name.
    pub renderbuffers: BTreeMap<u32, RenderbufferObject>,
    next_texture_name: u32,
    next_framebuffer_name: u32,
    next_renderbuffer_name: u32,
    /// Successful `SwapBuffers` on this context.
    pub frames_presented: u64,
    /// Successful `glClear` calls on this context.
    pub clear_count: u64,
    /// Mask of the most recent successful `glClear`.
    pub last_clear_mask: u32,
    /// Clear color used by the most recent color clear, if any.
    pub last_clear_color: Option<[f32; 4]>,
    /// True between a `glClear` and the next swap (frame-end signal).
    pub cleared_since_swap: bool,
    /// Registered Phase-2 stub calls recorded on this context.
    pub stub_calls: u64,
    /// Most recent Phase-2 stub call, by export name.
    pub last_stub_call: Option<&'static str>,
}

impl GuestGlContext {
    fn new(handle: u64, dc: u64, pixel_format_index: i32, attribs: &ContextAttribs) -> Self {
        Self {
            handle,
            dc,
            pixel_format_index,
            major_version: attribs.major_version,
            minor_version: attribs.minor_version,
            profile: attribs.profile,
            flags: attribs.flags,
            share_group: handle,
            shared_with: None,
            viewport: [0, 0, 0, 0],
            scissor_box: [0, 0, 0, 0],
            clear_color: [0.0, 0.0, 0.0, 0.0],
            clear_depth: 1.0,
            clear_stencil: 0,
            color_mask: [true, true, true, true],
            depth_mask: true,
            depth_func: GL_LESS,
            blend_src: 1,
            blend_dst: 0,
            cull_face_mode: GL_BACK,
            front_face_mode: GL_CCW,
            alpha_func: GL_ALWAYS,
            alpha_ref: 0.0,
            polygon_mode_face: GL_FRONT_AND_BACK,
            polygon_mode: GL_FILL,
            line_width: 1.0,
            polygon_offset_factor: 0.0,
            polygon_offset_units: 0.0,
            stencil_func: GL_ALWAYS,
            stencil_ref: 0,
            stencil_value_mask: u32::MAX,
            stencil_op: [GL_KEEP, GL_KEEP, GL_KEEP],
            hint_target: 0,
            hint_mode: 0,
            matrix_mode: GL_MODELVIEW,
            matrices: BTreeMap::new(),
            pixel_store: BTreeMap::new(),
            enabled: BTreeSet::new(),
            error: GL_NO_ERROR,
            draw_framebuffer: 0,
            read_framebuffer: 0,
            bound_renderbuffer: 0,
            textures: BTreeSet::new(),
            bound_texture_2d: 0,
            framebuffers: BTreeMap::new(),
            renderbuffers: BTreeMap::new(),
            next_texture_name: 1,
            next_framebuffer_name: 1,
            next_renderbuffer_name: 1,
            frames_presented: 0,
            clear_count: 0,
            last_clear_mask: 0,
            last_clear_color: None,
            cleared_since_swap: false,
            stub_calls: 0,
            last_stub_call: None,
        }
    }

    /// Record a GL error, keeping only the first until `glGetError`.
    pub fn set_error(&mut self, code: u32) {
        if self.error == GL_NO_ERROR {
            self.error = code;
        }
    }

    /// Return and clear the sticky GL error (`glGetError` semantics).
    pub fn take_error(&mut self) -> u32 {
        let error = self.error;
        self.error = GL_NO_ERROR;
        error
    }

    /// Whether `cap` is in the enabled set.
    #[must_use]
    pub fn is_enabled(&self, cap: u32) -> bool {
        self.enabled.contains(&cap)
    }

    /// Bound framebuffer for a read/write target (`GL_FRAMEBUFFER` and
    /// `GL_DRAW_FRAMEBUFFER` read the draw binding, `GL_READ_FRAMEBUFFER`
    /// the read binding).
    #[must_use]
    pub const fn bound_framebuffer(&self, target: u32) -> u32 {
        if target == GL_READ_FRAMEBUFFER {
            self.read_framebuffer
        } else {
            self.draw_framebuffer
        }
    }

    /// Look up a framebuffer object by name.
    #[must_use]
    pub fn framebuffer(&self, id: u32) -> Option<&FramebufferObject> {
        self.framebuffers.get(&id)
    }

    /// `glCheckFramebufferStatus` for a target, Phase 1 rules: the default
    /// framebuffer is complete; a named FBO is complete when it has at
    /// least one attachment and every attachment names a live object.
    #[must_use]
    pub fn framebuffer_status(&self, target: u32) -> u32 {
        let bound = self.bound_framebuffer(target);
        if bound == 0 {
            return GL_FRAMEBUFFER_COMPLETE;
        }
        let Some(fbo) = self.framebuffers.get(&bound) else {
            return GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
        };
        if fbo.attachments.is_empty() {
            return GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
        }
        for attachment in fbo.attachments.values() {
            let live = match attachment {
                Attachment::Texture(id) => *id == 0 || self.textures.contains(id),
                Attachment::Renderbuffer(id) => self.renderbuffers.contains_key(id),
            };
            if !live {
                return GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT;
            }
        }
        GL_FRAMEBUFFER_COMPLETE
    }

    /// Identity matrix returned for modes with no stored matrix.
    pub const IDENTITY_MATRIX: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];

    /// Stored matrix for `mode` (`GL_MODELVIEW`, `GL_PROJECTION`, …),
    /// identity when the mode was never loaded.
    #[must_use]
    pub fn matrix(&self, mode: u32) -> [f32; 16] {
        self.matrices
            .get(&mode)
            .copied()
            .unwrap_or(Self::IDENTITY_MATRIX)
    }

    /// Store `matrix` for `mode` (host-side / Phase 3 fixed-function path).
    pub fn set_matrix(&mut self, mode: u32, matrix: [f32; 16]) {
        self.matrices.insert(mode, matrix);
    }
}

/// Caps accepted by `glEnable`/`glDisable`/`glIsEnabled` in Phase 1.
pub const KNOWN_ENABLE_CAPS: &[u32] = &[
    GL_DEPTH_TEST,
    GL_STENCIL_TEST,
    GL_SCISSOR_TEST,
    GL_BLEND,
    GL_CULL_FACE,
    GL_TEXTURE_2D,
    0x0B41, // GL_POLYGON_SMOOTH
];

/// All guest GL/WGL state for one emulated process. Owned by `Win32` as
/// `win32.opengl`; thunks mutate it through the `Win32` reference.
#[derive(Clone, Debug)]
pub struct OpenGlManager {
    contexts: BTreeMap<u64, GuestGlContext>,
    current_context: Option<u64>,
    current_dc: u64,
    dc_pixel_formats: BTreeMap<u64, i32>,
    dc_windows: BTreeMap<u64, u64>,
    window_dcs: BTreeMap<u64, u64>,
    next_dc_seq: u64,
    next_context_seq: u64,
    pixel_format: PixelFormatDesc,
    swap_interval: i32,
    frames_presented: u64,
    last_swap_dc: u64,
    last_swap_context: u64,
    error_without_context: u32,
    guest_strings: BTreeMap<String, u64>,
    registered: bool,
}

impl Default for OpenGlManager {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenGlManager {
    /// Fresh manager: no contexts, swap interval 1 (vsync), the single
    /// Phase 1 pixel format.
    #[must_use]
    pub fn new() -> Self {
        Self {
            contexts: BTreeMap::new(),
            current_context: None,
            current_dc: 0,
            dc_pixel_formats: BTreeMap::new(),
            dc_windows: BTreeMap::new(),
            window_dcs: BTreeMap::new(),
            next_dc_seq: 0,
            next_context_seq: 0,
            pixel_format: PixelFormatDesc::rgba8_depth24_double(),
            swap_interval: 1,
            frames_presented: 0,
            last_swap_dc: 0,
            last_swap_context: 0,
            error_without_context: GL_NO_ERROR,
            guest_strings: BTreeMap::new(),
            registered: false,
        }
    }

    /// Whether [`register_opengl_modules`] has run for this manager.
    #[must_use]
    pub const fn is_registered(&self) -> bool {
        self.registered
    }

    pub(crate) fn mark_registered(&mut self) {
        self.registered = true;
    }

    /// The single offered pixel format.
    #[must_use]
    pub const fn pixel_format(&self) -> &PixelFormatDesc {
        &self.pixel_format
    }

    /// Current swap interval (`wglGetSwapIntervalEXT`).
    #[must_use]
    pub const fn swap_interval(&self) -> i32 {
        self.swap_interval
    }

    /// Total successful swaps — i.e. completed guest CPU frames.
    #[must_use]
    pub const fn frames_presented(&self) -> u64 {
        self.frames_presented
    }

    /// DC of the most recent successful swap (0 = never).
    #[must_use]
    pub const fn last_swap_dc(&self) -> u64 {
        self.last_swap_dc
    }

    /// Context handle of the most recent successful swap (0 = never).
    #[must_use]
    pub const fn last_swap_context(&self) -> u64 {
        self.last_swap_context
    }

    /// Currently current context handle, if any.
    #[must_use]
    pub const fn current_context(&self) -> Option<u64> {
        self.current_context
    }

    /// Currently current DC (0 = none).
    #[must_use]
    pub const fn current_dc(&self) -> u64 {
        self.current_dc
    }

    /// Live context by handle.
    #[must_use]
    pub fn context(&self, handle: u64) -> Option<&GuestGlContext> {
        self.contexts.get(&handle)
    }

    /// Live context by handle (mutable).
    pub fn context_mut(&mut self, handle: u64) -> Option<&mut GuestGlContext> {
        self.contexts.get_mut(&handle)
    }

    /// The currently current context object, if any.
    #[must_use]
    pub fn current_context_ref(&self) -> Option<&GuestGlContext> {
        self.current_context.and_then(|h| self.contexts.get(&h))
    }

    /// All live contexts, in handle order.
    #[must_use]
    pub fn contexts(&self) -> &BTreeMap<u64, GuestGlContext> {
        &self.contexts
    }

    /// Pixel format set on a DC (0 = none).
    #[must_use]
    pub fn dc_pixel_format(&self, dc: u64) -> i32 {
        self.dc_pixel_formats.get(&dc).copied().unwrap_or(0)
    }

    pub(crate) fn set_dc_pixel_format(&mut self, dc: u64, index: i32) {
        self.dc_pixel_formats.insert(dc, index);
    }

    /// Record a GL error in the no-context orphan slot.
    pub fn set_orphan_error(&mut self, code: u32) {
        if self.error_without_context == GL_NO_ERROR {
            self.error_without_context = code;
        }
    }

    /// Record a GL error on the current context, or in the orphan slot.
    pub fn record_error(&mut self, code: u32) {
        match self.current_context {
            Some(handle) => {
                if let Some(ctx) = self.contexts.get_mut(&handle) {
                    ctx.set_error(code);
                    return;
                }
                self.set_orphan_error(code);
            }
            None => self.set_orphan_error(code),
        }
    }

    /// Create a legacy context on `dc` (`wglCreateContext` semantics).
    /// `None` for a null DC.
    pub fn create_context(&mut self, dc: u64) -> Option<u64> {
        self.create_context_attribs(dc, 0, &ContextAttribs::default())
    }

    /// Create a context with attribs and optional sharing
    /// (`wglCreateContextAttribsARB` semantics). `None` on: null DC,
    /// unknown share context, major version < 1, or a core profile
    /// requested below version 3.0.
    pub fn create_context_attribs(
        &mut self,
        dc: u64,
        share: u64,
        attribs: &ContextAttribs,
    ) -> Option<u64> {
        if dc == 0 || attribs.major_version < 1 {
            return None;
        }
        if attribs.profile == GlProfile::Core && attribs.major_version < 3 {
            return None;
        }
        let share_group = if share == 0 {
            None
        } else {
            Some(self.contexts.get(&share)?.share_group)
        };
        self.next_context_seq += 1;
        let handle = FIRST_CONTEXT_HANDLE + self.next_context_seq.saturating_mul(0x10);
        let pixel_format_index = self.dc_pixel_format(dc);
        let mut ctx = GuestGlContext::new(handle, dc, pixel_format_index, attribs);
        if let Some(group) = share_group {
            ctx.share_group = group;
        }
        self.contexts.insert(handle, ctx);
        Some(handle)
    }

    /// Destroy a context. `false` for an unknown handle or the currently
    /// current context (matching `wglDeleteContext`).
    pub fn delete_context(&mut self, handle: u64) -> bool {
        if self.current_context == Some(handle) {
            return false;
        }
        self.contexts.remove(&handle).is_some()
    }

    /// Make a context current on a DC. `(0, 0)` detaches. `false` on a
    /// half-null pair or an unknown handle.
    pub fn make_current(&mut self, dc: u64, handle: u64) -> bool {
        if dc == 0 && handle == 0 {
            self.current_context = None;
            self.current_dc = 0;
            return true;
        }
        if dc == 0 || handle == 0 {
            return false;
        }
        let dc_pixel_format = self.dc_pixel_format(dc);
        let Some(ctx) = self.contexts.get_mut(&handle) else {
            return false;
        };
        ctx.dc = dc;
        if ctx.pixel_format_index == 0 {
            ctx.pixel_format_index = dc_pixel_format;
        }
        self.current_context = Some(handle);
        self.current_dc = dc;
        true
    }

    /// Join `dst` to `src`'s share group (`wglShareLists`). Object tables
    /// are not merged in Phase 1; the group link is recorded.
    pub fn share_lists(&mut self, src: u64, dst: u64) -> bool {
        if src == dst {
            return false;
        }
        let Some(src_ctx) = self.contexts.get(&src) else {
            return false;
        };
        let group = src_ctx.share_group;
        let Some(dst_ctx) = self.contexts.get_mut(&dst) else {
            return false;
        };
        dst_ctx.share_group = group;
        dst_ctx.shared_with = Some(src);
        true
    }

    /// Store the swap interval (`wglSwapIntervalEXT`). Negative values
    /// below -1 are rejected.
    pub fn set_swap_interval(&mut self, interval: i32) -> bool {
        if interval < -1 {
            return false;
        }
        self.swap_interval = interval;
        true
    }

    /// `SwapBuffers` core: ends the CPU frame for `dc`. Succeeds when a
    /// live context is associated with `dc`. Increments the
    /// presented-frame counters and clears `cleared_since_swap`.
    pub fn swap_buffers(&mut self, dc: u64) -> bool {
        if dc == 0 {
            return false;
        }
        let handle = if self.current_dc == dc {
            self.current_context
        } else {
            self.contexts
                .iter()
                .find(|(_, ctx)| ctx.dc == dc)
                .map(|(h, _)| *h)
        };
        let Some(handle) = handle else {
            return false;
        };
        let Some(ctx) = self.contexts.get_mut(&handle) else {
            return false;
        };
        ctx.frames_presented += 1;
        ctx.cleared_since_swap = false;
        self.frames_presented += 1;
        self.last_swap_dc = dc;
        self.last_swap_context = handle;
        true
    }

    /// Synthetic DC for a window (idempotent per window handle).
    pub fn get_dc(&mut self, hwnd: u64) -> u64 {
        if let Some(&dc) = self.window_dcs.get(&hwnd) {
            return dc;
        }
        self.next_dc_seq += 1;
        let dc = FIRST_DC_HANDLE + self.next_dc_seq;
        self.window_dcs.insert(hwnd, dc);
        self.dc_windows.insert(dc, hwnd);
        dc
    }

    /// Release a `GetDC` DC. `false` unless `(hwnd, dc)` pair matches.
    pub fn release_dc(&mut self, hwnd: u64, dc: u64) -> bool {
        if self.dc_windows.get(&dc) != Some(&hwnd) {
            return false;
        }
        self.dc_windows.remove(&dc);
        self.window_dcs.remove(&hwnd);
        true
    }

    pub(crate) fn interned_string(&self, key: &str) -> Option<u64> {
        self.guest_strings.get(key).copied()
    }

    pub(crate) fn remember_string(&mut self, key: &str, addr: u64) {
        self.guest_strings.insert(key.to_owned(), addr);
    }

    /// Host-side `glClearColor` on the current context.
    pub fn clear_color_current(&mut self, color: [f32; 4]) -> bool {
        match self.current_context {
            Some(handle) => match self.contexts.get_mut(&handle) {
                Some(ctx) => {
                    ctx.clear_color = color;
                    true
                }
                None => false,
            },
            None => false,
        }
    }

    /// Host-side `glViewport` on the current context.
    pub fn viewport_current(&mut self, viewport: [i32; 4]) -> bool {
        match self.current_context {
            Some(handle) => match self.contexts.get_mut(&handle) {
                Some(ctx) => {
                    ctx.viewport = viewport;
                    true
                }
                None => false,
            },
            None => false,
        }
    }
}

/// Alias matching the crate's `Gl*` naming used elsewhere.
pub type GlManager = OpenGlManager;
/// Alias for callers that write the brand casing.
#[allow(non_camel_case_types)]
pub type OpenGLManager = OpenGlManager;
// --- Export matrix -------------------------------------------------------------

/// Phase 1 classification of one `opengl32.dll` export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlExportClass {
    /// WGL context creation/lifetime/currentness.
    WglContext,
    /// WGL queries (`wglGetProcAddress`, extensions, swap interval).
    WglQuery,
    /// GDI pixel-format selection (registered on opengl32 as an alias;
    /// canonical owner is `gdi32.dll`).
    PixelFormat,
    /// Frame presenting (`SwapBuffers`).
    Swap,
    /// Implemented GL state/query entry point.
    GlState,
    /// Texture name registry entry point.
    TextureNames,
    /// Framebuffer/renderbuffer state entry point.
    Framebuffer,
    /// Registered stub recording the call for a later phase (no pixels).
    StubPhase2,
    /// Known symbol with no thunk yet (precise unsupported diagnostic).
    Unsupported,
}

/// One row of the Phase 1 `opengl32.dll` export matrix: name, class, and
/// the thunk `Win32` dispatch lands on. Single source of truth for
/// registration and `wglGetProcAddress`.
#[derive(Clone, Copy, Debug)]
pub struct GlExportInfo {
    /// Export name.
    pub name: &'static str,
    /// Phase 1 class.
    pub class: GlExportClass,
    /// Dispatch thunk.
    pub thunk: NativeThunk,
}

/// Every `opengl32.dll` export registered in Phase 1.
pub const OPENGL32_EXPORT_MATRIX: &[GlExportInfo] = &[
    GlExportInfo {
        name: "wglCreateContext",
        class: GlExportClass::WglContext,
        thunk: wgl_create_context,
    },
    GlExportInfo {
        name: "wglCreateContextAttribsARB",
        class: GlExportClass::WglContext,
        thunk: wgl_create_context_attribs_arb,
    },
    GlExportInfo {
        name: "wglDeleteContext",
        class: GlExportClass::WglContext,
        thunk: wgl_delete_context,
    },
    GlExportInfo {
        name: "wglMakeCurrent",
        class: GlExportClass::WglContext,
        thunk: wgl_make_current,
    },
    GlExportInfo {
        name: "wglGetCurrentContext",
        class: GlExportClass::WglContext,
        thunk: wgl_get_current_context,
    },
    GlExportInfo {
        name: "wglGetCurrentDC",
        class: GlExportClass::WglContext,
        thunk: wgl_get_current_dc,
    },
    GlExportInfo {
        name: "wglShareLists",
        class: GlExportClass::WglContext,
        thunk: wgl_share_lists,
    },
    GlExportInfo {
        name: "wglGetProcAddress",
        class: GlExportClass::WglQuery,
        thunk: wgl_get_proc_address,
    },
    GlExportInfo {
        name: "wglSwapBuffers",
        class: GlExportClass::Swap,
        thunk: wgl_swap_buffers,
    },
    GlExportInfo {
        name: "wglSwapIntervalEXT",
        class: GlExportClass::WglQuery,
        thunk: wgl_swap_interval_ext,
    },
    GlExportInfo {
        name: "wglGetSwapIntervalEXT",
        class: GlExportClass::WglQuery,
        thunk: wgl_get_swap_interval_ext,
    },
    GlExportInfo {
        name: "wglGetExtensionsStringARB",
        class: GlExportClass::WglQuery,
        thunk: wgl_get_extensions_string,
    },
    GlExportInfo {
        name: "wglGetExtensionsStringEXT",
        class: GlExportClass::WglQuery,
        thunk: wgl_get_extensions_string,
    },
    GlExportInfo {
        name: "ChoosePixelFormat",
        class: GlExportClass::PixelFormat,
        thunk: choose_pixel_format,
    },
    GlExportInfo {
        name: "SetPixelFormat",
        class: GlExportClass::PixelFormat,
        thunk: set_pixel_format,
    },
    GlExportInfo {
        name: "DescribePixelFormat",
        class: GlExportClass::PixelFormat,
        thunk: describe_pixel_format,
    },
    GlExportInfo {
        name: "GetPixelFormat",
        class: GlExportClass::PixelFormat,
        thunk: get_pixel_format,
    },
    GlExportInfo {
        name: "SwapBuffers",
        class: GlExportClass::Swap,
        thunk: swap_buffers,
    },
    GlExportInfo {
        name: "glClear",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_clear,
    },
    GlExportInfo {
        name: "glClearColor",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_clear_color,
    },
    GlExportInfo {
        name: "glClearDepth",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_clear_depth,
    },
    GlExportInfo {
        name: "glClearDepthf",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_clear_depthf,
    },
    GlExportInfo {
        name: "glClearStencil",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_clear_stencil,
    },
    GlExportInfo {
        name: "glViewport",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_viewport,
    },
    GlExportInfo {
        name: "glScissor",
        class: GlExportClass::GlState,
        thunk: gl_scissor,
    },
    GlExportInfo {
        name: "glGetError",
        class: GlExportClass::GlState,
        thunk: gl_get_error,
    },
    GlExportInfo {
        name: "glGetString",
        class: GlExportClass::GlState,
        thunk: gl_get_string,
    },
    GlExportInfo {
        name: "glGetIntegerv",
        class: GlExportClass::GlState,
        thunk: gl_get_integerv,
    },
    GlExportInfo {
        name: "glGetFloatv",
        class: GlExportClass::GlState,
        thunk: gl_get_floatv,
    },
    GlExportInfo {
        name: "glGetBooleanv",
        class: GlExportClass::GlState,
        thunk: gl_get_booleanv,
    },
    GlExportInfo {
        name: "glEnable",
        class: GlExportClass::GlState,
        thunk: gl_enable,
    },
    GlExportInfo {
        name: "glDisable",
        class: GlExportClass::GlState,
        thunk: gl_disable,
    },
    GlExportInfo {
        name: "glIsEnabled",
        class: GlExportClass::GlState,
        thunk: gl_is_enabled,
    },
    GlExportInfo {
        name: "glColorMask",
        class: GlExportClass::GlState,
        thunk: gl_color_mask,
    },
    GlExportInfo {
        name: "glDepthMask",
        class: GlExportClass::GlState,
        thunk: gl_depth_mask,
    },
    GlExportInfo {
        name: "glDepthFunc",
        class: GlExportClass::GlState,
        thunk: gl_depth_func,
    },
    GlExportInfo {
        name: "glCullFace",
        class: GlExportClass::GlState,
        thunk: gl_cull_face,
    },
    GlExportInfo {
        name: "glFrontFace",
        class: GlExportClass::GlState,
        thunk: gl_front_face,
    },
    GlExportInfo {
        name: "glBlendFunc",
        class: GlExportClass::GlState,
        thunk: gl_blend_func,
    },
    GlExportInfo {
        name: "glStencilFunc",
        class: GlExportClass::GlState,
        thunk: gl_stencil_func,
    },
    GlExportInfo {
        name: "glStencilOp",
        class: GlExportClass::GlState,
        thunk: gl_stencil_op,
    },
    GlExportInfo {
        name: "glStencilMask",
        class: GlExportClass::GlState,
        thunk: gl_stencil_mask,
    },
    GlExportInfo {
        name: "glAlphaFunc",
        class: GlExportClass::GlState,
        thunk: gl_alpha_func,
    },
    GlExportInfo {
        name: "glPolygonMode",
        class: GlExportClass::GlState,
        thunk: gl_polygon_mode,
    },
    GlExportInfo {
        name: "glLineWidth",
        class: GlExportClass::GlState,
        thunk: gl_line_width,
    },
    GlExportInfo {
        name: "glPolygonOffset",
        class: GlExportClass::GlState,
        thunk: gl_polygon_offset,
    },
    GlExportInfo {
        name: "glHint",
        class: GlExportClass::GlState,
        thunk: gl_hint,
    },
    GlExportInfo {
        name: "glPixelStorei",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_pixel_storei,
    },
    GlExportInfo {
        name: "glGenTextures",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_gen_textures,
    },
    GlExportInfo {
        name: "glBindTexture",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_bind_texture,
    },
    GlExportInfo {
        name: "glDeleteTextures",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_delete_textures,
    },
    GlExportInfo {
        name: "glIsTexture",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_is_texture,
    },
    GlExportInfo {
        name: "glGenFramebuffers",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_gen_framebuffers,
    },
    GlExportInfo {
        name: "glBindFramebuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_bind_framebuffer,
    },
    GlExportInfo {
        name: "glDeleteFramebuffers",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_delete_framebuffers,
    },
    GlExportInfo {
        name: "glIsFramebuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_is_framebuffer,
    },
    GlExportInfo {
        name: "glCheckFramebufferStatus",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_check_framebuffer_status,
    },
    GlExportInfo {
        name: "glGenRenderbuffers",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_gen_renderbuffers,
    },
    GlExportInfo {
        name: "glBindRenderbuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_bind_renderbuffer,
    },
    GlExportInfo {
        name: "glDeleteRenderbuffers",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_delete_renderbuffers,
    },
    GlExportInfo {
        name: "glIsRenderbuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_is_renderbuffer,
    },
    GlExportInfo {
        name: "glRenderbufferStorage",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_renderbuffer_storage,
    },
    GlExportInfo {
        name: "glFramebufferRenderbuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_renderbuffer,
    },
    GlExportInfo {
        name: "glFramebufferTexture2D",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture_2d,
    },
    GlExportInfo {
        name: "glBindFramebufferEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_bind_framebuffer,
    },
    GlExportInfo {
        name: "glCheckFramebufferStatusEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_check_framebuffer_status,
    },
    GlExportInfo {
        name: "glDeleteFramebuffersEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_delete_framebuffers,
    },
    GlExportInfo {
        name: "glGenFramebuffersEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_gen_framebuffers,
    },
    GlExportInfo {
        name: "glIsFramebufferEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_is_framebuffer,
    },
    GlExportInfo {
        name: "glBindRenderbufferEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_bind_renderbuffer,
    },
    GlExportInfo {
        name: "glDeleteRenderbuffersEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_delete_renderbuffers,
    },
    GlExportInfo {
        name: "glGenRenderbuffersEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_gen_renderbuffers,
    },
    GlExportInfo {
        name: "glIsRenderbufferEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_is_renderbuffer,
    },
    GlExportInfo {
        name: "glRenderbufferStorageEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_renderbuffer_storage,
    },
    GlExportInfo {
        name: "glFramebufferRenderbufferEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_renderbuffer,
    },
    GlExportInfo {
        name: "glFramebufferTexture2DEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture_2d,
    },
    GlExportInfo {
        name: "glDrawArrays",
        class: GlExportClass::StubPhase2,
        thunk: gl_draw_arrays,
    },
    GlExportInfo {
        name: "glDrawElements",
        class: GlExportClass::StubPhase2,
        thunk: gl_draw_elements,
    },
    GlExportInfo {
        name: "glTexImage2D",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_tex_image_2d,
    },
    GlExportInfo {
        name: "glTexSubImage2D",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_tex_sub_image_2d,
    },
    GlExportInfo {
        name: "glTexParameteri",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_tex_parameteri,
    },
    GlExportInfo {
        name: "glTexParameterf",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_tex_parameterf,
    },
    GlExportInfo {
        name: "glGetTexParameterfv",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_get_tex_parameterfv,
    },
    GlExportInfo {
        name: "glCopyTexImage2D",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_copy_tex_image_2d,
    },
    GlExportInfo {
        name: "glCopyTexSubImage2D",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_copy_tex_sub_image_2d,
    },
    GlExportInfo {
        name: "glReadPixels",
        class: GlExportClass::StubPhase2,
        thunk: crate::gl567::gl_read_pixels,
    },
    GlExportInfo {
        name: "glFlush",
        class: GlExportClass::StubPhase2,
        thunk: gl_flush,
    },
    GlExportInfo {
        name: "glFinish",
        class: GlExportClass::StubPhase2,
        thunk: gl_finish,
    },
    // --- Phase 5: textures and samplers (crate::gl567) --------------------
    GlExportInfo {
        name: "glTexImage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_image_1d,
    },
    GlExportInfo {
        name: "glTexImage3D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_image_3d,
    },
    GlExportInfo {
        name: "glTexSubImage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_sub_image_1d,
    },
    GlExportInfo {
        name: "glTexSubImage3D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_sub_image_3d,
    },
    GlExportInfo {
        name: "glCopyTexImage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_copy_tex_image_1d,
    },
    GlExportInfo {
        name: "glCopyTexSubImage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_copy_tex_sub_image_1d,
    },
    GlExportInfo {
        name: "glCopyTexSubImage3D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_copy_tex_sub_image_3d,
    },
    GlExportInfo {
        name: "glCompressedTexImage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_compressed_tex_image_1d,
    },
    GlExportInfo {
        name: "glCompressedTexImage2D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_compressed_tex_image_2d,
    },
    GlExportInfo {
        name: "glCompressedTexImage3D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_compressed_tex_image_3d,
    },
    GlExportInfo {
        name: "glCompressedTexSubImage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_compressed_tex_sub_image_1d,
    },
    GlExportInfo {
        name: "glCompressedTexSubImage2D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_compressed_tex_sub_image_2d,
    },
    GlExportInfo {
        name: "glCompressedTexSubImage3D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_compressed_tex_sub_image_3d,
    },
    GlExportInfo {
        name: "glTexStorage1D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_storage_1d,
    },
    GlExportInfo {
        name: "glTexStorage2D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_storage_2d,
    },
    GlExportInfo {
        name: "glTexStorage3D",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_storage_3d,
    },
    GlExportInfo {
        name: "glTexImage2DMultisample",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_image_2d_multisample,
    },
    GlExportInfo {
        name: "glTexImage1DMultisample",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_image_1d_multisample,
    },
    GlExportInfo {
        name: "glTexStorage2DMultisample",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_storage_2d_multisample,
    },
    GlExportInfo {
        name: "glActiveTexture",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_active_texture,
    },
    GlExportInfo {
        name: "glTexParameteriv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_parameteriv,
    },
    GlExportInfo {
        name: "glTexParameterfv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_tex_parameterfv,
    },
    GlExportInfo {
        name: "glGetTexParameteriv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_get_tex_parameteriv,
    },
    GlExportInfo {
        name: "glGetTexParameteruiv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_get_tex_parameteruiv,
    },
    GlExportInfo {
        name: "glGetTexImage",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_get_tex_image,
    },
    GlExportInfo {
        name: "glBindImageTexture",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_bind_image_texture,
    },
    GlExportInfo {
        name: "glGenerateMipmap",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_generate_mipmap,
    },
    GlExportInfo {
        name: "glGenerateMipmapEXT",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_generate_mipmap,
    },
    GlExportInfo {
        name: "glPixelStoref",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_pixel_storef,
    },
    GlExportInfo {
        name: "glGenSamplers",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_gen_samplers,
    },
    GlExportInfo {
        name: "glDeleteSamplers",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_delete_samplers,
    },
    GlExportInfo {
        name: "glBindSampler",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_bind_sampler,
    },
    GlExportInfo {
        name: "glIsSampler",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_is_sampler,
    },
    GlExportInfo {
        name: "glSamplerParameteri",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_sampler_parameteri,
    },
    GlExportInfo {
        name: "glSamplerParameterf",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_sampler_parameterf,
    },
    GlExportInfo {
        name: "glSamplerParameteriv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_sampler_parameteriv,
    },
    GlExportInfo {
        name: "glSamplerParameterfv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_sampler_parameterfv,
    },
    GlExportInfo {
        name: "glGetSamplerParameteriv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_get_sampler_parameteriv,
    },
    GlExportInfo {
        name: "glGetSamplerParameterfv",
        class: GlExportClass::TextureNames,
        thunk: crate::gl567::gl_get_sampler_parameterfv,
    },
    // --- Phase 6: shaders, programs, uniforms, UBO subset ------------------
    GlExportInfo {
        name: "glCreateShader",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_create_shader,
    },
    GlExportInfo {
        name: "glShaderSource",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_shader_source,
    },
    GlExportInfo {
        name: "glCompileShader",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_compile_shader,
    },
    GlExportInfo {
        name: "glGetShaderiv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_shaderiv,
    },
    GlExportInfo {
        name: "glGetShaderInfoLog",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_shader_info_log,
    },
    GlExportInfo {
        name: "glGetShaderSource",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_shader_source,
    },
    GlExportInfo {
        name: "glDeleteShader",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_delete_shader,
    },
    GlExportInfo {
        name: "glIsShader",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_is_shader,
    },
    GlExportInfo {
        name: "glCreateProgram",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_create_program,
    },
    GlExportInfo {
        name: "glAttachShader",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_attach_shader,
    },
    GlExportInfo {
        name: "glDetachShader",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_detach_shader,
    },
    GlExportInfo {
        name: "glLinkProgram",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_link_program,
    },
    GlExportInfo {
        name: "glValidateProgram",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_validate_program,
    },
    GlExportInfo {
        name: "glUseProgram",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_use_program,
    },
    GlExportInfo {
        name: "glGetProgramiv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_programiv,
    },
    GlExportInfo {
        name: "glGetProgramInfoLog",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_program_info_log,
    },
    GlExportInfo {
        name: "glDeleteProgram",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_delete_program,
    },
    GlExportInfo {
        name: "glIsProgram",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_is_program,
    },
    GlExportInfo {
        name: "glGetActiveUniform",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_active_uniform,
    },
    GlExportInfo {
        name: "glGetActiveAttrib",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_active_attrib,
    },
    GlExportInfo {
        name: "glGetUniformLocation",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_uniform_location,
    },
    GlExportInfo {
        name: "glGetAttribLocation",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_attrib_location,
    },
    GlExportInfo {
        name: "glBindAttribLocation",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_bind_attrib_location,
    },
    GlExportInfo {
        name: "glUniform1i",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform1i,
    },
    GlExportInfo {
        name: "glUniform1f",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform1f,
    },
    GlExportInfo {
        name: "glUniform2i",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform2i,
    },
    GlExportInfo {
        name: "glUniform2f",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform2f,
    },
    GlExportInfo {
        name: "glUniform3i",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform3i,
    },
    GlExportInfo {
        name: "glUniform3f",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform3f,
    },
    GlExportInfo {
        name: "glUniform4i",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform4i,
    },
    GlExportInfo {
        name: "glUniform4f",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform4f,
    },
    GlExportInfo {
        name: "glUniform1iv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform1iv,
    },
    GlExportInfo {
        name: "glUniform1fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform1fv,
    },
    GlExportInfo {
        name: "glUniform2iv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform2iv,
    },
    GlExportInfo {
        name: "glUniform2fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform2fv,
    },
    GlExportInfo {
        name: "glUniform3iv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform3iv,
    },
    GlExportInfo {
        name: "glUniform3fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform3fv,
    },
    GlExportInfo {
        name: "glUniform4iv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform4iv,
    },
    GlExportInfo {
        name: "glUniform4fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform4fv,
    },
    GlExportInfo {
        name: "glUniformMatrix2fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix2fv,
    },
    GlExportInfo {
        name: "glUniformMatrix3fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix3fv,
    },
    GlExportInfo {
        name: "glUniformMatrix4fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix4fv,
    },
    GlExportInfo {
        name: "glUniformMatrix2x3fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix2x3fv,
    },
    GlExportInfo {
        name: "glUniformMatrix3x2fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix3x2fv,
    },
    GlExportInfo {
        name: "glUniformMatrix2x4fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix2x4fv,
    },
    GlExportInfo {
        name: "glUniformMatrix4x2fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix4x2fv,
    },
    GlExportInfo {
        name: "glUniformMatrix3x4fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix3x4fv,
    },
    GlExportInfo {
        name: "glUniformMatrix4x3fv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_matrix4x3fv,
    },
    GlExportInfo {
        name: "glGetUniformiv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_uniformiv,
    },
    GlExportInfo {
        name: "glGetUniformfv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_uniformfv,
    },
    GlExportInfo {
        name: "glGetUniformuiv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_uniformuiv,
    },
    GlExportInfo {
        name: "glUniformBlockBinding",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_uniform_block_binding,
    },
    GlExportInfo {
        name: "glGetUniformBlockIndex",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_uniform_block_index,
    },
    GlExportInfo {
        name: "glGetActiveUniformBlockiv",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_active_uniform_blockiv,
    },
    GlExportInfo {
        name: "glGetActiveUniformBlockName",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_active_uniform_block_name,
    },
    GlExportInfo {
        name: "glGenBuffers",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_gen_buffers,
    },
    GlExportInfo {
        name: "glDeleteBuffers",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_delete_buffers,
    },
    GlExportInfo {
        name: "glBindBuffer",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_bind_buffer,
    },
    GlExportInfo {
        name: "glBufferData",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_buffer_data,
    },
    GlExportInfo {
        name: "glBufferSubData",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_buffer_sub_data,
    },
    GlExportInfo {
        name: "glGetBufferSubData",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_get_buffer_sub_data,
    },
    GlExportInfo {
        name: "glBindBufferBase",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_bind_buffer_base,
    },
    GlExportInfo {
        name: "glBindBufferRange",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_bind_buffer_range,
    },
    GlExportInfo {
        name: "glIsBuffer",
        class: GlExportClass::GlState,
        thunk: crate::gl567::gl_is_buffer,
    },
    // --- Phase 7: framebuffers and renderbuffers ------------------------------
    GlExportInfo {
        name: "glFramebufferTexture1D",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture_1d,
    },
    GlExportInfo {
        name: "glFramebufferTexture1DEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture_1d,
    },
    GlExportInfo {
        name: "glFramebufferTexture3D",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture_3d,
    },
    GlExportInfo {
        name: "glFramebufferTexture3DEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture_3d,
    },
    GlExportInfo {
        name: "glFramebufferTexture",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_framebuffer_texture,
    },
    GlExportInfo {
        name: "glRenderbufferStorageMultisample",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_renderbuffer_storage_multisample,
    },
    GlExportInfo {
        name: "glGetRenderbufferParameteriv",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_get_renderbuffer_parameteriv,
    },
    GlExportInfo {
        name: "glGetRenderbufferParameterivEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_get_renderbuffer_parameteriv,
    },
    GlExportInfo {
        name: "glGetFramebufferAttachmentParameteriv",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_get_framebuffer_attachment_parameteriv,
    },
    GlExportInfo {
        name: "glGetFramebufferAttachmentParameterivEXT",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_get_framebuffer_attachment_parameteriv,
    },
    GlExportInfo {
        name: "glDrawBuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_draw_buffer,
    },
    GlExportInfo {
        name: "glReadBuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_read_buffer,
    },
    GlExportInfo {
        name: "glDrawBuffers",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_draw_buffers,
    },
    GlExportInfo {
        name: "glBlitFramebuffer",
        class: GlExportClass::Framebuffer,
        thunk: crate::gl567::gl_blit_framebuffer,
    },
];

/// Canonical `gdi32.dll` exports registered in Phase 1 (pixel formats +
/// `SwapBuffers`, per the Phase 0 matrix: cocos2d imports them from GDI32).
pub const GDI32_EXPORTS: &[(&str, NativeThunk)] = &[
    ("ChoosePixelFormat", choose_pixel_format),
    ("SetPixelFormat", set_pixel_format),
    ("DescribePixelFormat", describe_pixel_format),
    ("GetPixelFormat", get_pixel_format),
    ("SwapBuffers", swap_buffers),
];

/// Known `opengl32.dll` exports that Phase 1 deliberately does **not**
/// register itself: `wglGetProcAddress` returns 0 with
/// `ERROR_NOT_SUPPORTED` for them, and `Win32::dispatch` misses on
/// opengl32 go through the `crate::glcompat` structured-diagnostic path.
/// (`crate::glcompat` may additionally register some of these on its
/// supplement pass; `wglGetProcAddress` checks that first.)
pub const UNSUPPORTED_GL_EXPORTS: &[&str] = &[
    "wglGetPixelFormatAttribivARB",
    "wglGetPixelFormatAttribfvARB",
    "wglChoosePixelFormatARB",
    "wglChoosePixelFormatEXT",
    "wglCreatePbufferARB",
    "wglGetPbufferDCARB",
    "glGetStringi",
];

/// Thunk registered for an `opengl32.dll` export name (case-insensitive,
/// stdcall decoration ignored via the api normaliser).
#[must_use]
pub fn thunk_for_opengl_name(name: &str) -> Option<NativeThunk> {
    let key = crate::api::normalize_export(name);
    OPENGL32_EXPORT_MATRIX
        .iter()
        .find(|info| crate::api::normalize_export(info.name) == key)
        .map(|info| info.thunk)
}

/// Whether `name` is a known-but-unsupported Phase 2+ GL/WGL export.
#[must_use]
pub fn is_unsupported_gl_export(name: &str) -> bool {
    let key = crate::api::normalize_export(name);
    UNSUPPORTED_GL_EXPORTS
        .iter()
        .any(|n| crate::api::normalize_export(n) == key)
}

// --- Registration ----------------------------------------------------------------

/// Build the `opengl32.dll` native module (registration payload used by
/// [`register_opengl_modules`]).
#[must_use]
pub fn opengl32_module() -> NativeModule {
    NativeModule {
        name: OPENGL32_MODULE.to_owned(),
        base: OPENGL32_BASE,
        exports: OPENGL32_EXPORT_MATRIX
            .iter()
            .map(|info| NativeExport {
                name: info.name.to_owned(),
                address: 0,
                thunk: info.thunk,
            })
            .collect(),
    }
}

/// Register `opengl32.dll` + `gdi32.dll` (and `GetDC`/`ReleaseDC` on the
/// existing `user32.dll` module) on `win32` through
/// [`Win32::register_native_module`]. Idempotent (also detected via the
/// already-registered `wglCreateContext` proc). Returns the
/// `opengl32.dll` guest base.
pub fn register_opengl_modules(win32: &mut Win32) -> u64 {
    if win32.opengl.is_registered()
        || win32
            .proc_address(OPENGL32_MODULE, "wglCreateContext")
            .is_some()
    {
        return OPENGL32_BASE;
    }
    win32.register_native_module(opengl32_module());
    let gdi_exports: Vec<NativeExport> = GDI32_EXPORTS
        .iter()
        .map(|&(name, thunk)| NativeExport {
            name: name.to_owned(),
            address: 0,
            thunk,
        })
        .collect();
    win32.register_native_module(NativeModule {
        name: GDI32_MODULE.to_owned(),
        base: GDI32_BASE,
        exports: gdi_exports,
    });
    // Note: `glew32.dll` is registered by `crate::glcompat`
    // (`register_glcompat_modules`, called right after this in
    // `Win32::new`) — Phase 1 deliberately does not shadow it.
    let _ = win32.register_native_export("user32.dll", "GetDC", get_dc);
    let _ = win32.register_native_export("user32.dll", "ReleaseDC", release_dc);
    win32.opengl.mark_registered();
    OPENGL32_BASE
}

/// Register the OpenGL modules on `win32` (see [`register_opengl_modules`]).
pub fn register_opengl32(win32: &mut Win32) -> u64 {
    register_opengl_modules(win32)
}

/// Alias for [`register_opengl_modules`].
pub fn register_opengl(win32: &mut Win32) -> u64 {
    register_opengl_modules(win32)
}

// --- Thunk helpers -----------------------------------------------------------------

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn i32_arg(args: &[u64], index: usize) -> i32 {
    arg(args, index) as u32 as i32
}

fn f32_arg(args: &[u64], index: usize) -> f32 {
    f32::from_bits(arg(args, index) as u32)
}

fn f64_arg(args: &[u64], index: usize) -> f64 {
    f64::from_bits(arg(args, index))
}

fn bool_arg(args: &[u64], index: usize) -> bool {
    arg(args, index) != 0
}

/// Record a GL error on the current context (or the orphan slot).
fn gl_error(win32: &mut Win32, code: u32) {
    win32.opengl.record_error(code);
}

/// Fail a Win32-style (WGL/GDI) call: set `GetLastError`, return 0.
fn fail(win32: &mut Win32, code: u32) -> u64 {
    win32.last_error = code;
    0
}

fn read_cstring(win32: &Win32, addr: u64) -> Option<String> {
    if addr == 0 {
        return None;
    }
    win32.memory.read_cstring(addr, 4096).ok()
}

fn read_u32_array(win32: &Win32, addr: u64, count: usize) -> Option<Vec<u32>> {
    if addr == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push(win32.memory.read_u32(addr + (i as u64) * 4).ok()?);
    }
    Some(out)
}

fn write_u32_array(win32: &mut Win32, addr: u64, values: &[u32]) -> bool {
    if addr == 0 {
        return false;
    }
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    win32.memory.write(addr, &bytes).is_ok()
}

/// Validate a guest `PIXELFORMATDESCRIPTOR*` template pointer: null is
/// accepted (caller uses the default), a readable descriptor with a sane
/// `nSize` (36-byte layout here; 40 tolerated from 32-bit guests that pad)
/// is accepted, anything else is `ERROR_INVALID_PARAMETER`.
fn pixel_template_ok(win32: &Win32, pfd_ptr: u64) -> bool {
    if pfd_ptr == 0 {
        return true;
    }
    let n_size = PixelFormatDesc::n_size_at(&win32.memory, pfd_ptr);
    if !matches!(n_size, 0 | 36 | 40) {
        return false;
    }
    PixelFormatDesc::read_from(&win32.memory, pfd_ptr).is_ok()
}

/// Allocate (once) and return the guest address of a driver-owned string.
fn intern_string(win32: &mut Win32, key: &str, text: &str) -> u64 {
    if let Some(addr) = win32.opengl.interned_string(key) {
        return addr;
    }
    let size = (text.len() + 1) as u64;
    let Ok(addr) = win32.memory.allocate(size, Protect::ReadWrite) else {
        return 0;
    };
    let mut bytes = Vec::with_capacity(text.len() + 1);
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
    if win32.memory.write(addr, &bytes).is_err() {
        return 0;
    }
    win32.opengl.remember_string(key, addr);
    addr
}

// --- WGL thunks ----------------------------------------------------------------------

fn wgl_create_context(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    if dc == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    match win32.opengl.create_context(dc) {
        Some(handle) => {
            win32.last_error = 0;
            handle
        }
        None => fail(win32, ERROR_INVALID_HANDLE),
    }
}

fn wgl_create_context_attribs_arb(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    let share = arg(args, 1);
    let attrib_ptr = arg(args, 2);
    if dc == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    let attribs = if attrib_ptr == 0 {
        ContextAttribs::default()
    } else {
        let mut raw = Vec::with_capacity(64);
        let mut ok = true;
        for i in 0..64u64 {
            match win32.memory.read_u32(attrib_ptr + i * 4) {
                Ok(v) => {
                    raw.push(v as i32);
                    if v == 0 {
                        break;
                    }
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            return fail(win32, ERROR_INVALID_PARAMETER);
        }
        match parse_context_attribs(&raw) {
            Ok(parsed) => parsed,
            Err(()) => return fail(win32, ERROR_INVALID_PARAMETER),
        }
    };
    match win32.opengl.create_context_attribs(dc, share, &attribs) {
        Some(handle) => {
            win32.last_error = 0;
            handle
        }
        None => {
            if share != 0 && win32.opengl.context(share).is_none() {
                fail(win32, ERROR_INVALID_HANDLE)
            } else {
                fail(win32, ERROR_INVALID_PARAMETER)
            }
        }
    }
}

fn wgl_delete_context(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    if win32.opengl.delete_context(handle) {
        win32.last_error = 0;
        1
    } else {
        fail(win32, ERROR_INVALID_HANDLE)
    }
}

fn wgl_make_current(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    let handle = arg(args, 1);
    if win32.opengl.make_current(dc, handle) {
        win32.last_error = 0;
        1
    } else {
        fail(win32, ERROR_INVALID_HANDLE)
    }
}

fn wgl_get_current_context(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.opengl.current_context().unwrap_or(0)
}

fn wgl_get_current_dc(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.opengl.current_dc()
}

fn wgl_share_lists(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.opengl.share_lists(arg(args, 0), arg(args, 1)) {
        win32.last_error = 0;
        1
    } else {
        fail(win32, ERROR_INVALID_HANDLE)
    }
}

fn wgl_get_proc_address(win32: &mut Win32, args: &[u64]) -> u64 {
    let Some(name) = read_cstring(win32, arg(args, 0)) else {
        return fail(win32, ERROR_INVALID_PARAMETER);
    };
    if let Some(address) = win32.proc_address(OPENGL32_MODULE, &name) {
        win32.last_error = 0;
        return address;
    }
    if let Some(thunk) = thunk_for_opengl_name(&name) {
        return match win32.register_native_export(OPENGL32_MODULE, &name, thunk) {
            Ok(address) => {
                win32.last_error = 0;
                address
            }
            Err(_) => fail(win32, ERROR_PROC_NOT_FOUND),
        };
    }
    if is_unsupported_gl_export(&name) {
        return fail(win32, ERROR_NOT_SUPPORTED);
    }
    fail(win32, ERROR_PROC_NOT_FOUND)
}

fn wgl_swap_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    swap_buffers(win32, args)
}

fn wgl_swap_interval_ext(win32: &mut Win32, args: &[u64]) -> u64 {
    let interval = i32_arg(args, 0);
    if win32.opengl.set_swap_interval(interval) {
        win32.last_error = 0;
        1
    } else {
        gl_error(win32, GL_INVALID_VALUE);
        fail(win32, ERROR_INVALID_PARAMETER)
    }
}

fn wgl_get_swap_interval_ext(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.opengl.swap_interval() as u32 as u64
}

fn wgl_get_extensions_string(win32: &mut Win32, args: &[u64]) -> u64 {
    if arg(args, 0) == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    let addr = intern_string(win32, "wglExtensions", WGL_EXTENSIONS_STRING);
    if addr == 0 {
        return fail(win32, ERROR_NOT_ENOUGH_MEMORY);
    }
    win32.last_error = 0;
    addr
}

// --- GDI pixel-format / swap thunks (canonical gdi32, aliased on opengl32) ------------

fn choose_pixel_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    if dc == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    if !pixel_template_ok(win32, arg(args, 1)) {
        return fail(win32, ERROR_INVALID_PARAMETER);
    }
    win32.last_error = 0;
    ONLY_PIXEL_FORMAT_INDEX as u32 as u64
}

fn set_pixel_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    let index = i32_arg(args, 1);
    if dc == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    if index != ONLY_PIXEL_FORMAT_INDEX || !pixel_template_ok(win32, arg(args, 2)) {
        return fail(win32, ERROR_INVALID_PARAMETER);
    }
    win32.opengl.set_dc_pixel_format(dc, index);
    win32.last_error = 0;
    1
}

fn describe_pixel_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    let index = i32_arg(args, 1);
    let pfd_ptr = arg(args, 3);
    if dc == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    if index != ONLY_PIXEL_FORMAT_INDEX {
        return fail(win32, ERROR_INVALID_PARAMETER);
    }
    if pfd_ptr != 0 {
        let desc = *win32.opengl.pixel_format();
        if desc.write_to(&mut win32.memory, pfd_ptr).is_err() {
            return fail(win32, ERROR_INVALID_PARAMETER);
        }
    }
    win32.last_error = 0;
    1
}

fn get_pixel_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    if dc == 0 {
        return fail(win32, ERROR_INVALID_HANDLE);
    }
    win32.last_error = 0;
    win32.opengl.dc_pixel_format(dc) as u32 as u64
}

fn swap_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = arg(args, 0);
    if win32.opengl.swap_buffers(dc) {
        win32.last_error = 0;
        1
    } else {
        gl_error(win32, GL_INVALID_OPERATION);
        fail(win32, ERROR_INVALID_HANDLE)
    }
}

// --- user32 DC thunks ---------------------------------------------------------------------

fn get_dc(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.opengl.get_dc(arg(args, 0))
}

fn release_dc(win32: &mut Win32, args: &[u64]) -> u64 {
    if win32.opengl.release_dc(arg(args, 0), arg(args, 1)) {
        1
    } else {
        fail(win32, ERROR_INVALID_HANDLE)
    }
}
// --- GL state thunks ------------------------------------------------------------------------

/// Run `f` on the current context, or record a GL error without one.
fn with_current<F: FnOnce(&mut GuestGlContext)>(win32: &mut Win32, f: F) {
    match win32.opengl.current_context() {
        Some(handle) => {
            if let Some(ctx) = win32.opengl.context_mut(handle) {
                f(ctx);
            }
        }
        None => win32.opengl.set_orphan_error(GL_INVALID_OPERATION),
    }
}

fn gl_clear(win32: &mut Win32, args: &[u64]) -> u64 {
    let mask = arg(args, 0) as u32;
    const ALLOWED: u32 =
        GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT | GL_ACCUM_BUFFER_BIT;
    if mask & !ALLOWED != 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    with_current(win32, |ctx| {
        ctx.clear_count += 1;
        ctx.last_clear_mask = mask;
        if mask & GL_COLOR_BUFFER_BIT != 0 {
            ctx.last_clear_color = Some(ctx.clear_color);
        }
        ctx.cleared_since_swap = true;
    });
    0
}

fn gl_clear_color(win32: &mut Win32, args: &[u64]) -> u64 {
    let color = [
        f32_arg(args, 0),
        f32_arg(args, 1),
        f32_arg(args, 2),
        f32_arg(args, 3),
    ];
    with_current(win32, |ctx| ctx.clear_color = color);
    0
}

fn gl_clear_depth(win32: &mut Win32, args: &[u64]) -> u64 {
    let depth = f64_arg(args, 0);
    with_current(win32, |ctx| ctx.clear_depth = depth.clamp(0.0, 1.0));
    0
}

fn gl_clear_depthf(win32: &mut Win32, args: &[u64]) -> u64 {
    let depth = f64::from(f32_arg(args, 0));
    with_current(win32, |ctx| ctx.clear_depth = depth.clamp(0.0, 1.0));
    0
}

fn gl_clear_stencil(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = i32_arg(args, 0);
    with_current(win32, |ctx| ctx.clear_stencil = value);
    0
}

fn gl_viewport(win32: &mut Win32, args: &[u64]) -> u64 {
    let vp = [
        i32_arg(args, 0),
        i32_arg(args, 1),
        i32_arg(args, 2),
        i32_arg(args, 3),
    ];
    if vp[2] < 0 || vp[3] < 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    with_current(win32, |ctx| ctx.viewport = vp);
    0
}

fn gl_scissor(win32: &mut Win32, args: &[u64]) -> u64 {
    let box_ = [
        i32_arg(args, 0),
        i32_arg(args, 1),
        i32_arg(args, 2),
        i32_arg(args, 3),
    ];
    if box_[2] < 0 || box_[3] < 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    with_current(win32, |ctx| ctx.scissor_box = box_);
    0
}

fn gl_get_error(win32: &mut Win32, _args: &[u64]) -> u64 {
    match win32.opengl.current_context() {
        Some(handle) => {
            let error = win32
                .opengl
                .context_mut(handle)
                .map_or(GL_NO_ERROR, |ctx| ctx.take_error());
            u64::from(error)
        }
        None => {
            let error = win32.opengl.error_without_context;
            win32.opengl.error_without_context = GL_NO_ERROR;
            u64::from(error)
        }
    }
}

fn gl_get_string(win32: &mut Win32, args: &[u64]) -> u64 {
    let name = arg(args, 0) as u32;
    let text = match name {
        GL_VENDOR => GL_VENDOR_STRING,
        GL_RENDERER => GL_RENDERER_STRING,
        GL_VERSION => GL_VERSION_STRING,
        GL_EXTENSIONS => GL_EXTENSIONS_STRING,
        _ => {
            gl_error(win32, GL_INVALID_ENUM);
            return 0;
        }
    };
    if win32.opengl.current_context().is_none() {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    }
    intern_string(win32, &format!("glGetString:{name}"), text)
}

fn is_known_query_pname(pname: u32) -> bool {
    matches!(
        pname,
        GL_VIEWPORT
            | GL_SCISSOR_BOX
            | GL_DRAW_FRAMEBUFFER_BINDING
            | GL_READ_FRAMEBUFFER_BINDING
            | GL_RENDERBUFFER_BINDING
            | GL_MAX_TEXTURE_SIZE
            | GL_STENCIL_CLEAR_VALUE
            | GL_COLOR_CLEAR_VALUE
            | GL_DEPTH_CLEAR_VALUE
            | GL_COLOR_WRITEMASK
            | GL_MODELVIEW_MATRIX
            | GL_PROJECTION_MATRIX
            | GL_TEXTURE_MATRIX
    ) || KNOWN_ENABLE_CAPS.contains(&pname)
}

/// Integer snapshot for query pnames (`glGetIntegerv` and fallbacks).
fn sampled_ints(ctx: &GuestGlContext, pname: u32) -> Option<([i32; 4], usize)> {
    match pname {
        GL_VIEWPORT => Some((ctx.viewport, 4)),
        GL_SCISSOR_BOX => Some((ctx.scissor_box, 4)),
        GL_DRAW_FRAMEBUFFER_BINDING => Some(([ctx.draw_framebuffer as i32, 0, 0, 0], 1)),
        GL_READ_FRAMEBUFFER_BINDING => Some(([ctx.read_framebuffer as i32, 0, 0, 0], 1)),
        GL_RENDERBUFFER_BINDING => Some(([ctx.bound_renderbuffer as i32, 0, 0, 0], 1)),
        GL_MAX_TEXTURE_SIZE => Some(([REPORTED_MAX_TEXTURE_SIZE, 0, 0, 0], 1)),
        GL_STENCIL_CLEAR_VALUE => Some(([ctx.clear_stencil, 0, 0, 0], 1)),
        GL_COLOR_CLEAR_VALUE => Some((
            [
                ctx.clear_color[0] as i32,
                ctx.clear_color[1] as i32,
                ctx.clear_color[2] as i32,
                ctx.clear_color[3] as i32,
            ],
            4,
        )),
        GL_DEPTH_CLEAR_VALUE => Some(([ctx.clear_depth as i32, 0, 0, 0], 1)),
        GL_COLOR_WRITEMASK => Some((
            [
                i32::from(ctx.color_mask[0]),
                i32::from(ctx.color_mask[1]),
                i32::from(ctx.color_mask[2]),
                i32::from(ctx.color_mask[3]),
            ],
            4,
        )),
        _ if KNOWN_ENABLE_CAPS.contains(&pname) => {
            Some(([i32::from(ctx.is_enabled(pname)), 0, 0, 0], 1))
        }
        _ => None,
    }
}

fn gl_get_integerv(win32: &mut Win32, args: &[u64]) -> u64 {
    let pname = arg(args, 0) as u32;
    let params = arg(args, 1);
    if params == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let Some(ctx) = win32.opengl.context(handle) else {
        return 0;
    };
    match sampled_ints(ctx, pname) {
        Some((ints, count)) => {
            let values: Vec<u32> = ints[..count].iter().map(|v| *v as u32).collect();
            write_u32_array(win32, params, &values);
        }
        None => gl_error(win32, GL_INVALID_ENUM),
    }
    0
}

fn gl_get_floatv(win32: &mut Win32, args: &[u64]) -> u64 {
    let pname = arg(args, 0) as u32;
    let params = arg(args, 1);
    if params == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let float_values: Option<Vec<f32>> = win32.opengl.context(handle).map(|ctx| match pname {
        GL_COLOR_CLEAR_VALUE => ctx.clear_color.to_vec(),
        GL_DEPTH_CLEAR_VALUE => vec![ctx.clear_depth as f32],
        GL_VIEWPORT => ctx.viewport.iter().map(|v| *v as f32).collect(),
        GL_SCISSOR_BOX => ctx.scissor_box.iter().map(|v| *v as f32).collect(),
        GL_MODELVIEW_MATRIX => ctx.matrix(GL_MODELVIEW).to_vec(),
        GL_PROJECTION_MATRIX => ctx.matrix(GL_PROJECTION).to_vec(),
        GL_TEXTURE_MATRIX => ctx.matrix(GL_TEXTURE).to_vec(),
        _ => match sampled_ints(ctx, pname) {
            Some((ints, count)) => ints[..count].iter().map(|v| *v as f32).collect(),
            None => Vec::new(),
        },
    });
    match float_values {
        Some(values) if values.is_empty() && !is_known_query_pname(pname) => {
            gl_error(win32, GL_INVALID_ENUM);
        }
        Some(values) => {
            let mut bytes = Vec::with_capacity(values.len() * 4);
            for value in &values {
                bytes.extend_from_slice(&value.to_bits().to_le_bytes());
            }
            let _ = win32.memory.write(params, &bytes);
        }
        None => {}
    }
    0
}

fn gl_get_booleanv(win32: &mut Win32, args: &[u64]) -> u64 {
    let pname = arg(args, 0) as u32;
    let params = arg(args, 1);
    if params == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let bool_values: Option<Vec<u8>> = win32.opengl.context(handle).map(|ctx| match pname {
        GL_COLOR_WRITEMASK => ctx.color_mask.iter().map(|b| u8::from(*b)).collect(),
        GL_VIEWPORT => ctx.viewport.iter().map(|v| u8::from(*v != 0)).collect(),
        GL_SCISSOR_BOX => ctx.scissor_box.iter().map(|v| u8::from(*v != 0)).collect(),
        _ if KNOWN_ENABLE_CAPS.contains(&pname) => vec![u8::from(ctx.is_enabled(pname))],
        _ => match sampled_ints(ctx, pname) {
            Some((ints, count)) => ints[..count].iter().map(|v| u8::from(*v != 0)).collect(),
            None => Vec::new(),
        },
    });
    match bool_values {
        Some(values) if values.is_empty() && !is_known_query_pname(pname) => {
            gl_error(win32, GL_INVALID_ENUM);
        }
        Some(values) => {
            let _ = win32.memory.write(params, &values);
        }
        None => {}
    }
    0
}

fn gl_enable(win32: &mut Win32, args: &[u64]) -> u64 {
    let cap = arg(args, 0) as u32;
    if !KNOWN_ENABLE_CAPS.contains(&cap) {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    with_current(win32, |ctx| {
        ctx.enabled.insert(cap);
    });
    0
}

fn gl_disable(win32: &mut Win32, args: &[u64]) -> u64 {
    let cap = arg(args, 0) as u32;
    if !KNOWN_ENABLE_CAPS.contains(&cap) {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    with_current(win32, |ctx| {
        ctx.enabled.remove(&cap);
    });
    0
}

fn gl_is_enabled(win32: &mut Win32, args: &[u64]) -> u64 {
    let cap = arg(args, 0) as u32;
    if !KNOWN_ENABLE_CAPS.contains(&cap) {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    match win32.opengl.current_context_ref() {
        Some(ctx) => u64::from(ctx.is_enabled(cap)),
        None => {
            gl_error(win32, GL_INVALID_OPERATION);
            0
        }
    }
}

fn gl_color_mask(win32: &mut Win32, args: &[u64]) -> u64 {
    let mask = [
        bool_arg(args, 0),
        bool_arg(args, 1),
        bool_arg(args, 2),
        bool_arg(args, 3),
    ];
    with_current(win32, |ctx| ctx.color_mask = mask);
    0
}

fn gl_depth_mask(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = bool_arg(args, 0);
    with_current(win32, |ctx| ctx.depth_mask = value);
    0
}

fn gl_depth_func(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = arg(args, 0) as u32;
    with_current(win32, |ctx| ctx.depth_func = value);
    0
}

fn gl_cull_face(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = arg(args, 0) as u32;
    with_current(win32, |ctx| ctx.cull_face_mode = value);
    0
}

fn gl_front_face(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = arg(args, 0) as u32;
    with_current(win32, |ctx| ctx.front_face_mode = value);
    0
}

fn gl_blend_func(win32: &mut Win32, args: &[u64]) -> u64 {
    let src = arg(args, 0) as u32;
    let dst = arg(args, 1) as u32;
    with_current(win32, |ctx| {
        ctx.blend_src = src;
        ctx.blend_dst = dst;
    });
    0
}

fn gl_stencil_func(win32: &mut Win32, args: &[u64]) -> u64 {
    let func = arg(args, 0) as u32;
    let reference = i32_arg(args, 1);
    let mask = arg(args, 2) as u32;
    with_current(win32, |ctx| {
        ctx.stencil_func = func;
        ctx.stencil_ref = reference;
        ctx.stencil_value_mask = mask;
    });
    0
}

fn gl_stencil_op(win32: &mut Win32, args: &[u64]) -> u64 {
    let op = [
        arg(args, 0) as u32,
        arg(args, 1) as u32,
        arg(args, 2) as u32,
    ];
    with_current(win32, |ctx| ctx.stencil_op = op);
    0
}

fn gl_stencil_mask(win32: &mut Win32, args: &[u64]) -> u64 {
    let value = arg(args, 0) as u32;
    with_current(win32, |ctx| ctx.stencil_value_mask = value);
    0
}

fn gl_alpha_func(win32: &mut Win32, args: &[u64]) -> u64 {
    let func = arg(args, 0) as u32;
    let reference = f32_arg(args, 1);
    with_current(win32, |ctx| {
        ctx.alpha_func = func;
        ctx.alpha_ref = reference;
    });
    0
}

fn gl_polygon_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let face = arg(args, 0) as u32;
    let mode = arg(args, 1) as u32;
    with_current(win32, |ctx| {
        ctx.polygon_mode_face = face;
        ctx.polygon_mode = mode;
    });
    0
}

fn gl_line_width(win32: &mut Win32, args: &[u64]) -> u64 {
    let width = f32_arg(args, 0);
    with_current(win32, |ctx| ctx.line_width = width);
    0
}

fn gl_polygon_offset(win32: &mut Win32, args: &[u64]) -> u64 {
    let factor = f32_arg(args, 0);
    let units = f32_arg(args, 1);
    with_current(win32, |ctx| {
        ctx.polygon_offset_factor = factor;
        ctx.polygon_offset_units = units;
    });
    0
}

fn gl_hint(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let mode = arg(args, 1) as u32;
    with_current(win32, |ctx| {
        ctx.hint_target = target;
        ctx.hint_mode = mode;
    });
    0
}

fn gl_pixel_storei(win32: &mut Win32, args: &[u64]) -> u64 {
    let pname = arg(args, 0) as u32;
    let value = i32_arg(args, 1);
    with_current(win32, |ctx| {
        ctx.pixel_store.insert(pname, value);
    });
    0
}

// --- Texture name thunks ---------------------------------------------------------------------

fn gl_gen_textures(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32_arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 || ptr == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let mut ids = Vec::with_capacity(count as usize);
    if let Some(ctx) = win32.opengl.context_mut(handle) {
        for _ in 0..count {
            let id = ctx.next_texture_name;
            ctx.next_texture_name += 1;
            ctx.textures.insert(id);
            ids.push(id);
        }
    }
    write_u32_array(win32, ptr, &ids);
    0
}

fn gl_bind_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let id = arg(args, 1) as u32;
    if target != GL_TEXTURE_2D && target != GL_TEXTURE_1D {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    with_current(win32, |ctx| {
        if id != 0 {
            ctx.textures.insert(id);
        }
        if target == GL_TEXTURE_2D {
            ctx.bound_texture_2d = id;
        }
    });
    0
}

fn gl_delete_textures(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32_arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 || ptr == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(ids) = read_u32_array(win32, ptr, count as usize) else {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    };
    with_current(win32, |ctx| {
        for id in ids {
            ctx.textures.remove(&id);
            if ctx.bound_texture_2d == id {
                ctx.bound_texture_2d = 0;
            }
        }
    });
    0
}

fn gl_is_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let id = arg(args, 0) as u32;
    match win32.opengl.current_context_ref() {
        Some(ctx) => u64::from(id != 0 && ctx.textures.contains(&id)),
        None => {
            gl_error(win32, GL_INVALID_OPERATION);
            0
        }
    }
}

// --- Framebuffer thunks -------------------------------------------------------------------------

fn valid_fb_target(target: u32) -> bool {
    matches!(
        target,
        GL_FRAMEBUFFER | GL_DRAW_FRAMEBUFFER | GL_READ_FRAMEBUFFER
    )
}

fn gl_gen_framebuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32_arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 || ptr == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let mut ids = Vec::with_capacity(count as usize);
    if let Some(ctx) = win32.opengl.context_mut(handle) {
        for _ in 0..count {
            let id = ctx.next_framebuffer_name;
            ctx.next_framebuffer_name += 1;
            ctx.framebuffers.insert(id, FramebufferObject::new(id));
            ids.push(id);
        }
    }
    write_u32_array(win32, ptr, &ids);
    0
}

fn gl_bind_framebuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let id = arg(args, 1) as u32;
    if !valid_fb_target(target) {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let valid = id == 0
        || win32
            .opengl
            .context(handle)
            .is_some_and(|ctx| ctx.framebuffers.contains_key(&id));
    if !valid {
        if let Some(ctx) = win32.opengl.context_mut(handle) {
            ctx.set_error(GL_INVALID_OPERATION);
        }
        return 0;
    }
    if let Some(ctx) = win32.opengl.context_mut(handle) {
        match target {
            GL_READ_FRAMEBUFFER => ctx.read_framebuffer = id,
            GL_DRAW_FRAMEBUFFER => ctx.draw_framebuffer = id,
            _ => {
                ctx.draw_framebuffer = id;
                ctx.read_framebuffer = id;
            }
        }
    }
    0
}

fn gl_delete_framebuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32_arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 || ptr == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(ids) = read_u32_array(win32, ptr, count as usize) else {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    };
    with_current(win32, |ctx| {
        for id in ids {
            ctx.framebuffers.remove(&id);
            if ctx.draw_framebuffer == id {
                ctx.draw_framebuffer = 0;
            }
            if ctx.read_framebuffer == id {
                ctx.read_framebuffer = 0;
            }
        }
    });
    0
}

fn gl_is_framebuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let id = arg(args, 0) as u32;
    match win32.opengl.current_context_ref() {
        Some(ctx) => u64::from(id != 0 && ctx.framebuffers.contains_key(&id)),
        None => {
            gl_error(win32, GL_INVALID_OPERATION);
            0
        }
    }
}

fn gl_check_framebuffer_status(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    if !valid_fb_target(target) {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    match win32.opengl.current_context_ref() {
        Some(ctx) => u64::from(ctx.framebuffer_status(target)),
        None => {
            gl_error(win32, GL_INVALID_OPERATION);
            0
        }
    }
}

fn gl_gen_renderbuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32_arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 || ptr == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    let mut ids = Vec::with_capacity(count as usize);
    if let Some(ctx) = win32.opengl.context_mut(handle) {
        for _ in 0..count {
            let id = ctx.next_renderbuffer_name;
            ctx.next_renderbuffer_name += 1;
            ctx.renderbuffers.insert(id, RenderbufferObject::new(id));
            ids.push(id);
        }
    }
    write_u32_array(win32, ptr, &ids);
    0
}

fn gl_bind_renderbuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let id = arg(args, 1) as u32;
    if target != GL_RENDERBUFFER {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    with_current(win32, |ctx| {
        if id != 0 && !ctx.renderbuffers.contains_key(&id) {
            ctx.renderbuffers.insert(id, RenderbufferObject::new(id));
        }
        ctx.bound_renderbuffer = id;
    });
    0
}

fn gl_delete_renderbuffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = i32_arg(args, 0);
    let ptr = arg(args, 1);
    if count < 0 || ptr == 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(ids) = read_u32_array(win32, ptr, count as usize) else {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    };
    with_current(win32, |ctx| {
        for id in ids {
            ctx.renderbuffers.remove(&id);
            if ctx.bound_renderbuffer == id {
                ctx.bound_renderbuffer = 0;
            }
        }
    });
    0
}

fn gl_is_renderbuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let id = arg(args, 0) as u32;
    match win32.opengl.current_context_ref() {
        Some(ctx) => u64::from(id != 0 && ctx.renderbuffers.contains_key(&id)),
        None => {
            gl_error(win32, GL_INVALID_OPERATION);
            0
        }
    }
}

fn gl_renderbuffer_storage(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let internal_format = arg(args, 1) as u32;
    let width = i32_arg(args, 2);
    let height = i32_arg(args, 3);
    if target != GL_RENDERBUFFER {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    if width < 0 || height < 0 {
        gl_error(win32, GL_INVALID_VALUE);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    match win32.opengl.context_mut(handle) {
        Some(ctx) if ctx.bound_renderbuffer != 0 => {
            let id = ctx.bound_renderbuffer;
            if let Some(rb) = ctx.renderbuffers.get_mut(&id) {
                rb.internal_format = internal_format;
                rb.width = width;
                rb.height = height;
            }
        }
        _ => {
            if let Some(ctx) = win32.opengl.context_mut(handle) {
                ctx.set_error(GL_INVALID_OPERATION);
            }
        }
    }
    0
}

fn valid_attachment_token(token: u32) -> bool {
    (GL_COLOR_ATTACHMENT0..=GL_COLOR_ATTACHMENT0 + 15).contains(&token)
        || matches!(
            token,
            GL_DEPTH_ATTACHMENT | GL_DEPTH_STENCIL_ATTACHMENT | GL_STENCIL_ATTACHMENT
        )
}

fn gl_framebuffer_renderbuffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let attachment = arg(args, 1) as u32;
    let rb_target = arg(args, 2) as u32;
    let renderbuffer = arg(args, 3) as u32;
    if !valid_fb_target(target)
        || !valid_attachment_token(attachment)
        || rb_target != GL_RENDERBUFFER
    {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    if let Some(ctx) = win32.opengl.context_mut(handle) {
        let bound = ctx.bound_framebuffer(target);
        if bound == 0 {
            ctx.set_error(GL_INVALID_OPERATION);
            return 0;
        }
        if renderbuffer != 0 && !ctx.renderbuffers.contains_key(&renderbuffer) {
            ctx.set_error(GL_INVALID_OPERATION);
            return 0;
        }
        if let Some(fbo) = ctx.framebuffers.get_mut(&bound) {
            if renderbuffer == 0 {
                fbo.attachments.remove(&attachment);
            } else {
                fbo.attachments
                    .insert(attachment, Attachment::Renderbuffer(renderbuffer));
            }
        }
    }
    0
}

fn gl_framebuffer_texture2d(win32: &mut Win32, args: &[u64]) -> u64 {
    let target = arg(args, 0) as u32;
    let attachment = arg(args, 1) as u32;
    let tex_target = arg(args, 2) as u32;
    let texture = arg(args, 3) as u32;
    if !valid_fb_target(target)
        || !valid_attachment_token(attachment)
        || tex_target != GL_TEXTURE_2D
    {
        gl_error(win32, GL_INVALID_ENUM);
        return 0;
    }
    let Some(handle) = win32.opengl.current_context() else {
        gl_error(win32, GL_INVALID_OPERATION);
        return 0;
    };
    if let Some(ctx) = win32.opengl.context_mut(handle) {
        let bound = ctx.bound_framebuffer(target);
        if bound == 0 {
            ctx.set_error(GL_INVALID_OPERATION);
            return 0;
        }
        if texture != 0 {
            ctx.textures.insert(texture);
        }
        if let Some(fbo) = ctx.framebuffers.get_mut(&bound) {
            if texture == 0 {
                fbo.attachments.remove(&attachment);
            } else {
                fbo.attachments
                    .insert(attachment, Attachment::Texture(texture));
            }
        }
    }
    0
}

// --- Phase 2 stub thunks (registered, counted, no pixels yet) ---------------------------

fn stub(win32: &mut Win32, name: &'static str) -> u64 {
    with_current(win32, |ctx| {
        ctx.stub_calls += 1;
        ctx.last_stub_call = Some(name);
    });
    0
}

fn gl_draw_arrays(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glDrawArrays")
}

fn gl_draw_elements(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glDrawElements")
}

fn gl_tex_image2d(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glTexImage2D")
}

fn gl_tex_sub_image2d(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glTexSubImage2D")
}

fn gl_tex_parameteri(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glTexParameteri")
}

fn gl_tex_parameterf(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glTexParameterf")
}

fn gl_get_tex_parameterfv(win32: &mut Win32, args: &[u64]) -> u64 {
    let result = stub(win32, "glGetTexParameterfv");
    let params = arg(args, 1);
    if params != 0 {
        let _ = win32.memory.write_u32(params, 0.0f32.to_bits());
    }
    result
}

fn gl_copy_tex_image2d(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glCopyTexImage2D")
}

fn gl_copy_tex_sub_image2d(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glCopyTexSubImage2D")
}

fn gl_read_pixels(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glReadPixels")
}

fn gl_flush(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glFlush")
}

fn gl_finish(win32: &mut Win32, _args: &[u64]) -> u64 {
    stub(win32, "glFinish")
}

#[cfg(test)]
mod phase1_tests {
    use super::*;
    use nexarch_common::FlatMemory;

    #[test]
    fn matrix_has_no_duplicates_and_no_unsupported_overlap() {
        let mut names: Vec<&str> = OPENGL32_EXPORT_MATRIX.iter().map(|i| i.name).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate export in matrix");
        for unsupported in UNSUPPORTED_GL_EXPORTS {
            assert!(
                !names.contains(unsupported),
                "{unsupported} is both registered and unsupported"
            );
        }
        for &(name, _) in GDI32_EXPORTS {
            assert!(names.contains(&name), "gdi32 export {name} missing alias");
        }
    }

    #[test]
    fn pixel_format_roundtrip_via_guest_memory() {
        let mut mem = FlatMemory::new(0x1000, 0x100);
        let desc = PixelFormatDesc::rgba8_depth24_double();
        desc.write_to(&mut mem, 0x1010).unwrap();
        let back = PixelFormatDesc::read_from(&mem, 0x1010).unwrap();
        assert_eq!(back, desc);
        assert_eq!(PixelFormatDesc::n_size_at(&mem, 0x1010), 36);
    }

    #[test]
    fn attrib_list_parsing() {
        let parsed = parse_context_attribs(&[
            WGL_CONTEXT_MAJOR_VERSION_ARB,
            3,
            WGL_CONTEXT_MINOR_VERSION_ARB,
            3,
            WGL_CONTEXT_PROFILE_MASK_ARB,
            WGL_CONTEXT_CORE_PROFILE_BIT_ARB,
            WGL_CONTEXT_FLAGS_ARB,
            2,
            0,
        ])
        .unwrap();
        assert_eq!(parsed.major_version, 3);
        assert_eq!(parsed.minor_version, 3);
        assert_eq!(parsed.profile, GlProfile::Core);
        assert_eq!(parsed.flags, 2);
        assert!(parse_context_attribs(&[0x9999, 1, 0]).is_err());
        assert!(parse_context_attribs(&[WGL_CONTEXT_MAJOR_VERSION_ARB]).is_err());
        assert!(
            parse_context_attribs(&[
                WGL_CONTEXT_PROFILE_MASK_ARB,
                WGL_CONTEXT_CORE_PROFILE_BIT_ARB | WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB,
                0,
            ])
            .is_err()
        );
    }

    #[test]
    fn context_lifecycle_and_swap_frame_counter() {
        let mut gl = OpenGlManager::new();
        let h1 = gl.create_context(0xDC01).unwrap();
        let h2 = gl
            .create_context_attribs(
                0xDC02,
                h1,
                &ContextAttribs {
                    major_version: 3,
                    minor_version: 3,
                    profile: GlProfile::Core,
                    flags: 0,
                    layer_plane: 0,
                },
            )
            .unwrap();
        assert_ne!(h1, h2);
        assert_eq!(
            gl.context(h2).unwrap().share_group,
            gl.context(h1).unwrap().handle
        );
        assert!(
            gl.create_context_attribs(
                0xDC03,
                0,
                &ContextAttribs {
                    major_version: 2,
                    minor_version: 1,
                    profile: GlProfile::Core,
                    flags: 0,
                    layer_plane: 0,
                },
            )
            .is_none()
        );
        assert!(gl.make_current(0xDC01, h1));
        assert!(!gl.delete_context(h1), "cannot delete the current context");
        assert!(gl.swap_buffers(0xDC01));
        assert_eq!(gl.frames_presented(), 1);
        assert_eq!(gl.context(h1).unwrap().frames_presented, 1);
        assert_eq!(
            gl.context(h2).unwrap().matrix(GL_PROJECTION),
            GuestGlContext::IDENTITY_MATRIX
        );
        gl.context_mut(h2)
            .unwrap()
            .set_matrix(GL_PROJECTION, [2.0; 16]);
        assert_eq!(gl.context(h2).unwrap().matrix(GL_PROJECTION)[0], 2.0);
        assert_eq!(gl.context(h2).unwrap().matrix_mode, GL_MODELVIEW);
        assert!(gl.make_current(0, 0));
        assert!(gl.delete_context(h1));
        assert!(
            !gl.swap_buffers(0xDC01),
            "deleted context no longer presents"
        );
    }
}
