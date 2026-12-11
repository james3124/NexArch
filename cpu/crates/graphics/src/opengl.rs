//! OpenGL fixed-function compatibility (compatibility plan Phases 3 + 8).
//!
//! This module is the CPU lowering for the guest OpenGL fixed-function
//! pipeline. Nothing here renders through a host OpenGL/Vulkan/GPU backend:
//! every call is lowered to the existing CPU device vocabulary —
//! [`crate::D3DCommand::DrawTriangles`] payloads plus
//! [`crate::device_state::StateUpdate`] folds replayed by
//! [`crate::GraphicsDevice`] in stream order (so blend, depth and cull
//! changes take effect at exactly the point in the command stream where the
//! guest issued them; viewport and scissor are *baked* into the lowered
//! geometry, see below).
//!
//! # Fixed-function state (Phase 3)
//!
//! [`GlContext`] owns the compatibility-profile state the plan lists:
//!
//! * matrix stacks for `GL_MODELVIEW` (32 deep), `GL_PROJECTION` (2) and
//!   `GL_TEXTURE` per active texture unit (2 each), with
//!   `glMatrixMode/glLoadIdentity/glLoadMatrixf/glMultMatrix/glPushMatrix/
//!   glPopMatrix/glOrtho/glFrustum/glPerspective/glTranslate/glRotate/glScale`;
//! * immediate mode `glBegin/glEnd` with the current colour, normal and
//!   (multi)texcoord captured per vertex (`glVertex2/3/4f|d`,
//!   `glColor3/4f|d|ub`, `glTexCoord1/2/3/4f|d`, `glMultiTexCoord*`,
//!   `glNormal3f|d`);
//! * one directional light (`GL_LIGHT0` position/ambient/diffuse/specular),
//!   front material (ambient/diffuse/specular/emission/shininess),
//!   `glColorMaterial`, `glShadeModel`, `glTexEnv{,i,f}` for the active
//!   texture unit, and stored-but-not-applied fog / alpha-test state.
//!
//! # How matrices and clipping lower (the D3D9 precedent, extended)
//!
//! The CPU pipeline projects world geometry with the device camera
//! (`GraphicsDevice::set_camera`, default [`crate::default_camera`]). Like
//! D3D9 `WORLD` baking in [`crate::d3d9`], the GL modelview matrix is baked
//! into vertex positions/normals and the texture matrix into UVs. Unlike
//! D3D9 — where a custom VIEW/PROJECTION is a loud error — GL `PROJECTION`
//! *must* be honoured (it is the Cocos2d-x 2D path), so the full
//! `projection * modelview` product is applied in GL clip space, the
//! primitive is clipped there (homogeneously, plus the GL viewport/scissor
//! planes — see below), and each surviving vertex is placed on the device
//! camera ray through its NDC point at forward distance `depth_scale * w`.
//! Screen position and relative depth order are therefore preserved for
//! ortho and perspective projections alike, while no new device command or
//! per-draw camera is needed. Two honest consequences, documented rather
//! than hidden: (a) depth is carried by the `w`-proportional placement, so
//! scenes whose eye-space units are far outside the device camera's
//! near/far range should call [`GlContext::set_depth_scale`] or give the
//! device a wider camera; (b) attribute interpolation inside one
//! perspective triangle is perspective-correct for the *placed* triangle —
//! exact for affine (ortho) projections, a close approximation for strongly
//! projective ones.
//!
//! Viewport mapping and the scissor test are applied in the same homogeneous
//! clip step (viewport as an affine map on NDC x/y, scissor as four extra
//! clip planes in surface NDC). That is deliberate: the device rejects
//! triangle draws under a non-default viewport / enabled scissor (those
//! routings exist for 2D rects and clears), so baking them here preserves
//! GL semantics instead of failing every scissored/viewported draw. The
//! emitted device state therefore always has the default full-surface
//! viewport and scissor off; `glClear` (Phase 2) must apply the same
//! viewport/scissor state separately if it wants scissored clears.
//!
//! # State mapping summary
//!
//! | GL state | CPU routing |
//! |---|---|
//! | `GL_BLEND` + `glBlendFunc{Separate}` + `glBlendEquation(ADD)` | `StateUpdate::Blend` (uniform target; only `SrcAlpha/OneMinusSrcAlpha` + `Add` + `One/Zero`\|`SrcAlpha/InvSrcAlpha` alpha factors validate, mirroring `device_state`) |
//! | `GL_DEPTH_TEST` + `glDepthFunc` | `StateUpdate::DepthStencil` (only `NEVER/LESS/LEQUAL/ALWAYS` — the rasterizer subset) |
//! | `glDepthMask(false)` | **unsupported** (depth writes are always on in a CPU pass) |
//! | `glColorMask` not all-true | **unsupported** (only write mask `0xF`) |
//! | `GL_CULL_FACE` + `glCullFace` + `glFrontFace` | `StateUpdate::Rasterizer` (`FRONT_AND_BACK` **unsupported**: no CPU equivalent) |
//! | `glPolygonMode` | `FILL` only; `LINE`/`POINT` **unsupported** |
//! | `GL_STENCIL_TEST` + func/op | folded no-op stencil (`KEEP`/`ALWAYS` only; anything else **unsupported** — no stencil buffer) |
//! | `glViewport` / `glScissor` / `GL_SCISSOR_TEST` | baked into lowered geometry (above) |
//! | `glDepthRange` | default `(0, 1)` only; anything else **unsupported** |
//! | `GL_LIGHTING` + `GL_LIGHT0` | `Lit1*` material variants + [`GlContext::lighting`] for the engine directional light. Positional lights (`w != 0`), spot/attenuation parameters, lights 1..7, flat shading, fog enable, alpha-test enable, `glTexGen`, texenv `ADD/BLEND/DECAL/COMBINE`, and colour-material `AMBIENT`/`SPECULAR`/`EMISSION` modes are **unsupported** with precise diagnostics — never silently dropped. |
//! | material | diffuse/ambient/emission are baked into vertex colour (exact for the supported single-light model); specular selects `Lit1SpecTex` when both material and light specular are non-black; shininess is stored/exposed and approximated by the shader's fixed exponent |
//! | texenv | `MODULATE` (the `*Tex` variants) and `REPLACE` (vertex colour forced to white, texture sampled unmodulated) |
//!
//! # Drawing (Phase 8)
//!
//! `glDrawArrays`, `glDrawElements`, `glDrawRangeElements`,
//! `glDrawArraysInstanced`, `glDrawElementsInstanced`,
//! `glDrawElementsBaseVertex`, `glDrawElementsInstancedBaseVertex`,
//! `glMultiDrawArrays`, `glMultiDrawElements` (and the base-vertex multi
//! form) lower to one [`D3DCommand::DrawTriangles`] per sub-draw, in guest
//! order. Modes `GL_TRIANGLES`, `GL_TRIANGLE_STRIP`, `GL_TRIANGLE_FAN`
//! expand to triangles; `GL_POINTS`, `GL_LINES`, `GL_LINE_STRIP`,
//! `GL_LINE_LOOP` expand to camera-facing quads of `glPointSize` /
//! `glLineWidth` pixels (the CPU rasterizer is triangle-only; the line
//! width lives in the GL state, so the quad is built in surface NDC).
//! The `*_ADJACENCY` modes are **unsupported** with a precise diagnostic.
//! Index types `GL_UNSIGNED_BYTE/SHORT/INT` decode little-endian from guest
//! bytes; signed index types are **unsupported**. Instanced draws repeat
//! the (single, per-vertex) geometry `instance_count` times in one lowered
//! draw: per-instance attribute data is Phase 4 VAO territory, so this is
//! exact only when instances carry no distinct attributes — the expansion
//! count, bounds and ordering are still honoured and capped.

use gfx_3d::{Camera, Vertex};
use gfx_core::{Mat4, Rgba8, Vec2, Vec3, Vec4};
use gfx_shade::{DirectionalLight, Lighting, MaterialKey, Variant};
use nexarch_common::{NexError, Result};

use crate::D3DCommand;
use crate::device_state::{
    BlendFactor, BlendOp, BlendState, BlendTargetState, ComparisonFunc, DepthState,
    DepthStencilState, FillMode, MAX_RENDER_TARGETS, RasterizerState, StateUpdate,
    StencilFaceState, StencilState,
};
use crate::rasterizer::CullMode;

/// Maximum texture units tracked for matrices/texenv/bindings in this layer.
pub const MAX_TEXTURE_UNITS: usize = 8;
/// Cap on vertices produced by one lowered draw (instancing included).
pub const MAX_LOWERED_VERTICES: usize = 1 << 20;

/// OpenGL enum constants used by the fixed-function/draw subset.
pub mod gl {
    pub const POINTS: u32 = 0x0000;
    pub const LINES: u32 = 0x0001;
    pub const LINE_LOOP: u32 = 0x0002;
    pub const LINE_STRIP: u32 = 0x0003;
    pub const TRIANGLES: u32 = 0x0004;
    pub const TRIANGLE_STRIP: u32 = 0x0005;
    pub const TRIANGLE_FAN: u32 = 0x0006;
    pub const LINES_ADJACENCY: u32 = 0x000A;
    pub const LINE_STRIP_ADJACENCY: u32 = 0x000B;
    pub const TRIANGLES_ADJACENCY: u32 = 0x000C;
    pub const TRIANGLE_STRIP_ADJACENCY: u32 = 0x000D;

    pub const MODELVIEW: u32 = 0x1700;
    pub const PROJECTION: u32 = 0x1701;
    pub const TEXTURE: u32 = 0x1702;

    pub const DEPTH_TEST: u32 = 0x0B71;
    pub const BLEND: u32 = 0x0BE2;
    pub const CULL_FACE: u32 = 0x0B44;
    pub const SCISSOR_TEST: u32 = 0x0C11;
    pub const STENCIL_TEST: u32 = 0x0B90;
    pub const LIGHTING: u32 = 0x0B50;
    pub const LIGHT0: u32 = 0x4000;
    pub const LIGHT1: u32 = 0x4001;
    pub const TEXTURE_2D: u32 = 0x0DE1;
    pub const ALPHA_TEST: u32 = 0x0BC0;
    pub const FOG: u32 = 0x0B60;
    pub const DITHER: u32 = 0x0BD0;
    pub const MULTISAMPLE: u32 = 0x809D;
    pub const SAMPLE_ALPHA_TO_COVERAGE: u32 = 0x809E;
    pub const SAMPLE_COVERAGE: u32 = 0x80A0;
    pub const FRAMEBUFFER_SRGB: u32 = 0x8DB9;
    pub const NORMALIZE: u32 = 0x0BA1;
    pub const RESCALE_NORMAL: u32 = 0x803A;
    pub const COLOR_MATERIAL: u32 = 0x0B57;

    pub const FRONT: u32 = 0x0404;
    pub const BACK: u32 = 0x0405;
    pub const FRONT_AND_BACK: u32 = 0x0408;
    pub const CW: u32 = 0x0900;
    pub const CCW: u32 = 0x0901;
    pub const POINT_MODE: u32 = 0x1B00;
    pub const LINE_MODE: u32 = 0x1B01;
    pub const FILL: u32 = 0x1B02;

    pub const NEVER: u32 = 0x0200;
    pub const LESS: u32 = 0x0201;
    pub const EQUAL: u32 = 0x0202;
    pub const LEQUAL: u32 = 0x0203;
    pub const GREATER: u32 = 0x0204;
    pub const NOTEQUAL: u32 = 0x0205;
    pub const GEQUAL: u32 = 0x0206;
    pub const ALWAYS: u32 = 0x0207;

    pub const ZERO: u32 = 0x0000;
    pub const ONE: u32 = 0x0001;
    pub const SRC_COLOR: u32 = 0x0300;
    pub const ONE_MINUS_SRC_COLOR: u32 = 0x0301;
    pub const SRC_ALPHA: u32 = 0x0302;
    pub const ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
    pub const DST_ALPHA: u32 = 0x0304;
    pub const ONE_MINUS_DST_ALPHA: u32 = 0x0305;
    pub const DST_COLOR: u32 = 0x0306;
    pub const ONE_MINUS_DST_COLOR: u32 = 0x0307;
    pub const SRC_ALPHA_SATURATE: u32 = 0x0308;
    pub const CONSTANT_COLOR: u32 = 0x8001;
    pub const ONE_MINUS_CONSTANT_COLOR: u32 = 0x8002;
    pub const CONSTANT_ALPHA: u32 = 0x8003;
    pub const ONE_MINUS_CONSTANT_ALPHA: u32 = 0x8004;

    pub const FUNC_ADD: u32 = 0x8006;

    pub const FLAT: u32 = 0x1D00;
    pub const SMOOTH: u32 = 0x1D01;

    pub const TEXTURE_ENV: u32 = 0x2300;
    pub const TEXTURE_ENV_MODE: u32 = 0x2200;
    pub const TEXTURE_ENV_COLOR: u32 = 0x2201;
    pub const MODULATE: u32 = 0x2100;
    pub const REPLACE: u32 = 0x2101;
    pub const DECAL: u32 = 0x2102;
    pub const BLEND_ENV: u32 = 0x2104;
    pub const ADD: u32 = 0x0104;
    pub const COMBINE: u32 = 0x8570;

    pub const EXP: u32 = 0x0800;
    pub const EXP2: u32 = 0x0801;
    pub const LINEAR: u32 = 0x2601;
    pub const FOG_DENSITY: u32 = 0x0B62;
    pub const FOG_START: u32 = 0x0B63;
    pub const FOG_END: u32 = 0x0B64;
    pub const FOG_MODE: u32 = 0x0B65;
    pub const FOG_COLOR: u32 = 0x0B66;

    pub const AMBIENT: u32 = 0x1200;
    pub const DIFFUSE: u32 = 0x1201;
    pub const SPECULAR: u32 = 0x1202;
    pub const EMISSION: u32 = 0x1600;
    pub const SHININESS: u32 = 0x1601;
    pub const AMBIENT_AND_DIFFUSE: u32 = 0x1602;
    pub const POSITION: u32 = 0x1203;
    pub const SPOT_DIRECTION: u32 = 0x1204;
    pub const SPOT_EXPONENT: u32 = 0x1205;
    pub const SPOT_CUTOFF: u32 = 0x1206;
    pub const CONSTANT_ATTENUATION: u32 = 0x1207;
    pub const LINEAR_ATTENUATION: u32 = 0x1208;
    pub const QUADRATIC_ATTENUATION: u32 = 0x1209;

    pub const TEXTURE_GEN_S: u32 = 0x0C60;
    pub const TEXTURE_GEN_T: u32 = 0x0C61;
    pub const TEXTURE_GEN_R: u32 = 0x0C62;
    pub const TEXTURE_GEN_Q: u32 = 0x0C63;

    pub const BYTE: u32 = 0x1400;
    pub const UNSIGNED_BYTE: u32 = 0x1401;
    pub const SHORT: u32 = 0x1402;
    pub const UNSIGNED_SHORT: u32 = 0x1403;
    pub const INT: u32 = 0x1404;
    pub const UNSIGNED_INT: u32 = 0x1405;
    pub const FLOAT: u32 = 0x1406;

    pub const TEXTURE0: u32 = 0x84C0;

    pub const KEEP: u32 = 0x1E00;
    pub const REPLACE_STENCIL: u32 = 0x1E01;

    pub const TRUE: u8 = 1;
    pub const FALSE: u8 = 0;
}

/// Primitive topology, decoded from a GL `mode` token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrimitiveMode {
    Points,
    Lines,
    LineStrip,
    LineLoop,
    Triangles,
    TriangleStrip,
    TriangleFan,
}

impl PrimitiveMode {
    /// Decode a GL mode token. Adjacency modes are a precise
    /// [`NexError::Unsupported`]; unknown tokens are invalid config.
    pub fn from_gl(value: u32) -> Result<Self> {
        Ok(match value {
            gl::POINTS => Self::Points,
            gl::LINES => Self::Lines,
            gl::LINE_STRIP => Self::LineStrip,
            gl::LINE_LOOP => Self::LineLoop,
            gl::TRIANGLES => Self::Triangles,
            gl::TRIANGLE_STRIP => Self::TriangleStrip,
            gl::TRIANGLE_FAN => Self::TriangleFan,
            gl::LINES_ADJACENCY
            | gl::LINE_STRIP_ADJACENCY
            | gl::TRIANGLES_ADJACENCY
            | gl::TRIANGLE_STRIP_ADJACENCY => {
                return Err(NexError::Unsupported(
                    "OpenGL adjacency primitive modes (GL_LINES_ADJACENCY / GL_LINE_STRIP_ADJACENCY / GL_TRIANGLES_ADJACENCY / GL_TRIANGLE_STRIP_ADJACENCY) are not supported by the CPU renderer; expand adjacency guest-side or use GL_LINES / GL_LINE_STRIP / GL_TRIANGLES / GL_TRIANGLE_STRIP",
                ));
            }
            _ => {
                return Err(NexError::Graphics(format!(
                    "OpenGL draw: unknown primitive mode token {value:#x}"
                )));
            }
        })
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Points => "POINTS",
            Self::Lines => "LINES",
            Self::LineStrip => "LINE_STRIP",
            Self::LineLoop => "LINE_LOOP",
            Self::Triangles => "TRIANGLES",
            Self::TriangleStrip => "TRIANGLE_STRIP",
            Self::TriangleFan => "TRIANGLE_FAN",
        }
    }

    #[must_use]
    pub const fn is_triangles(self) -> bool {
        matches!(
            self,
            Self::Triangles | Self::TriangleStrip | Self::TriangleFan
        )
    }

    #[must_use]
    pub const fn to_gl(self) -> u32 {
        match self {
            Self::Points => gl::POINTS,
            Self::Lines => gl::LINES,
            Self::LineStrip => gl::LINE_STRIP,
            Self::LineLoop => gl::LINE_LOOP,
            Self::Triangles => gl::TRIANGLES,
            Self::TriangleStrip => gl::TRIANGLE_STRIP,
            Self::TriangleFan => gl::TRIANGLE_FAN,
        }
    }
}

/// Guest index element type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexType {
    UnsignedByte,
    UnsignedShort,
    UnsignedInt,
}

impl IndexType {
    pub fn from_gl(value: u32) -> Result<Self> {
        Ok(match value {
            gl::UNSIGNED_BYTE => Self::UnsignedByte,
            gl::UNSIGNED_SHORT => Self::UnsignedShort,
            gl::UNSIGNED_INT => Self::UnsignedInt,
            gl::BYTE | gl::SHORT | gl::INT => {
                return Err(NexError::Unsupported(
                    "OpenGL indexed draw: signed index types (GL_BYTE/GL_SHORT/GL_INT) are not supported; convert indices to an unsigned type guest-side",
                ));
            }
            _ => {
                return Err(NexError::Graphics(format!(
                    "OpenGL indexed draw: unknown index type token {value:#x}"
                )));
            }
        })
    }

    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::UnsignedByte => 1,
            Self::UnsignedShort => 2,
            Self::UnsignedInt => 4,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UnsignedByte => "GL_UNSIGNED_BYTE",
            Self::UnsignedShort => "GL_UNSIGNED_SHORT",
            Self::UnsignedInt => "GL_UNSIGNED_INT",
        }
    }
}

/// Decode little-endian guest index bytes. The byte length must be an exact
/// multiple of the element size; no truncation ever happens.
pub fn decode_gl_indices(bytes: &[u8], ty: IndexType) -> Result<Vec<u32>> {
    let size = ty.size();
    if bytes.len() % size != 0 {
        return Err(NexError::Graphics(format!(
            "OpenGL indexed draw: {} index data of {} bytes is not a multiple of the {} byte element size",
            ty.name(),
            bytes.len(),
            size
        )));
    }
    let mut out = Vec::with_capacity(bytes.len() / size);
    match ty {
        IndexType::UnsignedByte => out.extend(bytes.iter().map(|&b| u32::from(b))),
        IndexType::UnsignedShort => {
            for chunk in bytes.chunks_exact(2) {
                out.push(u32::from(u16::from_le_bytes([chunk[0], chunk[1]])));
            }
        }
        IndexType::UnsignedInt => {
            for chunk in bytes.chunks_exact(4) {
                out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        }
    }
    Ok(out)
}

/// Matrix-stack selector (`glMatrixMode` token).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatrixMode {
    Modelview,
    Projection,
    Texture,
}

impl MatrixMode {
    pub fn from_gl(value: u32) -> Result<Self> {
        Ok(match value {
            gl::MODELVIEW => Self::Modelview,
            gl::PROJECTION => Self::Projection,
            gl::TEXTURE => Self::Texture,
            _ => Err(NexError::Graphics(format!(
                "glMatrixMode: unknown matrix mode token {value:#x} (supported: GL_MODELVIEW, GL_PROJECTION, GL_TEXTURE)"
            )))?,
        })
    }

    #[must_use]
    pub const fn to_gl(self) -> u32 {
        match self {
            Self::Modelview => gl::MODELVIEW,
            Self::Projection => gl::PROJECTION,
            Self::Texture => gl::TEXTURE,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Modelview => "MODELVIEW",
            Self::Projection => "PROJECTION",
            Self::Texture => "TEXTURE",
        }
    }

    /// Guaranteed stack depth of this stack in compatibility profile.
    #[must_use]
    pub const fn stack_limit(self) -> usize {
        match self {
            Self::Modelview => 32,
            Self::Projection | Self::Texture => 2,
        }
    }
}

/// Which faces a cull/material/blend-separate operation selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    Front,
    Back,
    FrontAndBack,
}

impl Face {
    pub fn from_gl(value: u32) -> Result<Self> {
        Ok(match value {
            gl::FRONT => Self::Front,
            gl::BACK => Self::Back,
            gl::FRONT_AND_BACK => Self::FrontAndBack,
            _ => Err(NexError::Graphics(format!(
                "OpenGL: unknown face token {value:#x} (expected GL_FRONT, GL_BACK or GL_FRONT_AND_BACK)"
            )))?,
        })
    }
}

/// GL front-face winding naming.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrontFace {
    Ccw,
    Cw,
}

impl FrontFace {
    pub fn from_gl(value: u32) -> Result<Self> {
        Ok(match value {
            gl::CCW => Self::Ccw,
            gl::CW => Self::Cw,
            _ => Err(NexError::Graphics(format!(
                "glFrontFace: unknown winding token {value:#x} (expected GL_CCW or GL_CW)"
            )))?,
        })
    }
}

/// `glTexEnv` mode (subset the CPU `*Tex` variants can honour).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexEnvMode {
    Modulate,
    Replace,
}

impl TexEnvMode {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Modulate => "MODULATE",
            Self::Replace => "REPLACE",
        }
    }
}

/// One matrix stack with the compatibility-profile depth limit enforced.
#[derive(Clone, Debug, PartialEq)]
pub struct MatrixStack {
    stack: Vec<Mat4>,
    limit: usize,
}

impl MatrixStack {
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            stack: vec![Mat4::IDENTITY],
            limit: limit.max(1),
        }
    }

    #[must_use]
    pub fn current(&self) -> Mat4 {
        self.stack.last().copied().unwrap_or(Mat4::IDENTITY)
    }

    /// Number of matrices on the stack (1 = only the current matrix).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    pub fn push(&mut self, what: &str) -> Result<()> {
        if self.stack.len() >= self.limit {
            return Err(NexError::Graphics(format!(
                "glPushMatrix: {what} stack overflow (limit {} matrices)",
                self.limit
            )));
        }
        let top = self.current();
        self.stack.push(top);
        Ok(())
    }

    pub fn pop(&mut self, what: &str) -> Result<()> {
        if self.stack.len() <= 1 {
            return Err(NexError::Graphics(format!(
                "glPopMatrix: {what} stack underflow (already at the base matrix)"
            )));
        }
        self.stack.pop();
        Ok(())
    }

    pub fn load(&mut self, matrix: Mat4) {
        if let Some(slot) = self.stack.last_mut() {
            *slot = matrix;
        }
    }

    /// `current = current * matrix` (GL post-multiplication).
    pub fn mult(&mut self, matrix: Mat4) {
        let current = self.current().mul_mat(matrix);
        self.load(current);
    }
}

/// Stored `GL_LIGHT0` parameters (the only light the CPU shader can honour).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightState {
    pub position: [f32; 4],
    pub ambient: [f32; 4],
    pub diffuse: [f32; 4],
    pub specular: [f32; 4],
}

impl Default for LightState {
    fn default() -> Self {
        Self {
            position: [0.0, 0.0, 1.0, 0.0],
            ambient: [0.0, 0.0, 0.0, 1.0],
            diffuse: [1.0, 1.0, 1.0, 1.0],
            specular: [1.0, 1.0, 1.0, 1.0],
        }
    }
}

/// Stored front-face material parameters (GL defaults).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaterialState {
    pub ambient: [f32; 4],
    pub diffuse: [f32; 4],
    pub specular: [f32; 4],
    pub emission: [f32; 4],
    pub shininess: f32,
}

impl Default for MaterialState {
    fn default() -> Self {
        Self {
            ambient: [0.2, 0.2, 0.2, 1.0],
            diffuse: [0.8, 0.8, 0.8, 1.0],
            specular: [0.0, 0.0, 0.0, 1.0],
            emission: [0.0, 0.0, 0.0, 1.0],
            shininess: 0.0,
        }
    }
}

/// Stored fog parameters. Fog is stored for `glGet*`-style diagnostics but
/// enabling it is unsupported (no CPU fog stage).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FogState {
    pub density: f32,
    pub start: f32,
    pub end: f32,
    pub color: [f32; 4],
    pub mode: u32,
}

impl Default for FogState {
    fn default() -> Self {
        Self {
            density: 1.0,
            start: 0.0,
            end: 1.0,
            color: [0.0, 0.0, 0.0, 0.0],
            mode: gl::LINEAR,
        }
    }
}

/// Per-texture-unit `glTexEnv` state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TexEnvState {
    pub mode: TexEnvMode,
    pub color: [f32; 4],
}

impl Default for TexEnvState {
    fn default() -> Self {
        Self {
            mode: TexEnvMode::Modulate,
            color: [0.0, 0.0, 0.0, 0.0],
        }
    }
}

/// Device-camera basis used to place lowered vertices on camera rays.
struct Placement {
    position: Vec3,
    forward: Vec3,
    right: Vec3,
    up: Vec3,
    inv_proj_x: f32,
    inv_proj_y: f32,
}

/// One vertex as captured from immediate mode or converted from an engine
/// vertex array, before any matrix is applied.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RawVertex {
    pos: Vec4,
    color: [f32; 4],
    texcoord: Vec4,
    normal: Vec3,
}

impl RawVertex {
    fn from_engine(vertex: &Vertex) -> Self {
        Self {
            pos: vertex.position.to_vec4(1.0),
            color: vertex.color.to_f32(),
            texcoord: Vec4::new(vertex.uv.x, vertex.uv.y, 0.0, 1.0),
            normal: vertex.normal,
        }
    }
}

#[derive(Clone, Debug)]
struct ImmediateState {
    mode: PrimitiveMode,
    vertices: Vec<RawVertex>,
}

fn finite_f32(value: f32, what: &str) -> Result<f32> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(NexError::Graphics(format!("{what}: value must be finite")))
    }
}

fn finite_f64(value: f64, what: &str) -> Result<f32> {
    if value.is_finite() {
        #[allow(clippy::cast_possible_truncation)]
        let out = value as f32;
        if out.is_finite() {
            Ok(out)
        } else {
            Err(NexError::Graphics(format!("{what}: value must be finite")))
        }
    } else {
        Err(NexError::Graphics(format!("{what}: value must be finite")))
    }
}

fn clamp01(values: [f32; 4]) -> [f32; 4] {
    values.map(|v| v.clamp(0.0, 1.0))
}

fn read4(values: &[f32], what: &str) -> Result<[f32; 4]> {
    if values.len() < 4 {
        return Err(NexError::Graphics(format!("{what}: requires 4 values")));
    }
    let mut out = [0.0f32; 4];
    for (slot, &value) in out.iter_mut().zip(&values[..4]) {
        *slot = finite_f32(value, what)?;
    }
    Ok(out)
}

fn compare_from_gl(value: u32, what: &str) -> Result<ComparisonFunc> {
    Ok(match value {
        gl::NEVER => ComparisonFunc::Never,
        gl::LESS => ComparisonFunc::Less,
        gl::EQUAL => ComparisonFunc::Equal,
        gl::LEQUAL => ComparisonFunc::LessEqual,
        gl::GREATER => ComparisonFunc::Greater,
        gl::NOTEQUAL => ComparisonFunc::NotEqual,
        gl::GEQUAL => ComparisonFunc::GreaterEqual,
        gl::ALWAYS => ComparisonFunc::Always,
        _ => Err(NexError::Graphics(format!(
            "{what}: unknown comparison token {value:#x}"
        )))?,
    })
}

fn blend_factor_from_gl(value: u32) -> Result<BlendFactor> {
    Ok(match value {
        gl::ZERO => BlendFactor::Zero,
        gl::ONE => BlendFactor::One,
        gl::SRC_COLOR => BlendFactor::SrcColor,
        gl::ONE_MINUS_SRC_COLOR => BlendFactor::InvSrcColor,
        gl::SRC_ALPHA => BlendFactor::SrcAlpha,
        gl::ONE_MINUS_SRC_ALPHA => BlendFactor::InvSrcAlpha,
        gl::DST_ALPHA => BlendFactor::DestAlpha,
        gl::ONE_MINUS_DST_ALPHA => BlendFactor::InvDestAlpha,
        gl::DST_COLOR => BlendFactor::DestColor,
        gl::ONE_MINUS_DST_COLOR => BlendFactor::InvDestColor,
        gl::SRC_ALPHA_SATURATE => BlendFactor::SrcAlphaSat,
        gl::CONSTANT_COLOR => BlendFactor::BlendFactorConst,
        gl::ONE_MINUS_CONSTANT_COLOR => BlendFactor::InvBlendFactorConst,
        // GL_CONSTANT_ALPHA / GL_ONE_MINUS_CONSTANT_ALPHA have alpha-channel
        // semantics the D3D blend vocabulary (and this rasterizer) cannot
        // express; deferring them to device validation would be a silent
        // remap, so reject here.
        gl::CONSTANT_ALPHA | gl::ONE_MINUS_CONSTANT_ALPHA => {
            return Err(NexError::Unsupported(
                "OpenGL blend: GL_CONSTANT_ALPHA / GL_ONE_MINUS_CONSTANT_ALPHA factors are not supported by the CPU rasterizer",
            ));
        }
        _ => {
            return Err(NexError::Graphics(format!(
                "glBlendFunc: unknown blend factor token {value:#x}"
            )));
        }
    })
}

/// Expand a vertex order for the triangle modes (`TRIANGLES` passthrough,
/// `TRIANGLE_STRIP` with alternating winding, `TRIANGLE_FAN`).
pub fn expand_triangle_order(mode: PrimitiveMode, order: &[u32]) -> Result<Vec<u32>> {
    match mode {
        PrimitiveMode::Triangles => {
            if order.len() % 3 != 0 {
                return Err(NexError::Graphics(format!(
                    "OpenGL TRIANGLES draw: vertex count {} is not a multiple of 3",
                    order.len()
                )));
            }
            Ok(order.to_vec())
        }
        PrimitiveMode::TriangleStrip => {
            if order.len() < 3 {
                return Ok(Vec::new());
            }
            let mut out = Vec::with_capacity((order.len() - 2) * 3);
            for i in 0..order.len() - 2 {
                if i % 2 == 0 {
                    out.extend([order[i], order[i + 1], order[i + 2]]);
                } else {
                    out.extend([order[i + 1], order[i], order[i + 2]]);
                }
            }
            Ok(out)
        }
        PrimitiveMode::TriangleFan => {
            if order.len() < 3 {
                return Ok(Vec::new());
            }
            let mut out = Vec::with_capacity((order.len() - 2) * 3);
            for i in 1..order.len() - 1 {
                out.extend([order[0], order[i], order[i + 1]]);
            }
            Ok(out)
        }
        other => Err(NexError::Graphics(format!(
            "expand_triangle_order: mode {} is not a triangle mode",
            other.name()
        ))),
    }
}

/// Segment list for the line modes.
fn expand_line_segments(mode: PrimitiveMode, order: &[u32]) -> Result<Vec<(u32, u32)>> {
    match mode {
        PrimitiveMode::Lines => {
            if order.len() % 2 != 0 {
                return Err(NexError::Graphics(format!(
                    "OpenGL LINES draw: vertex count {} is not even",
                    order.len()
                )));
            }
            Ok(order
                .chunks_exact(2)
                .map(|pair| (pair[0], pair[1]))
                .collect())
        }
        PrimitiveMode::LineStrip => Ok(order.windows(2).map(|w| (w[0], w[1])).collect()),
        PrimitiveMode::LineLoop => {
            if order.len() < 2 {
                return Ok(Vec::new());
            }
            let mut out: Vec<(u32, u32)> = order.windows(2).map(|w| (w[0], w[1])).collect();
            out.push((*order.last().unwrap_or(&0), order[0]));
            Ok(out)
        }
        other => Err(NexError::Graphics(format!(
            "expand_line_segments: mode {} is not a line mode",
            other.name()
        ))),
    }
}

/// A homogeneous clip-space vertex with perspective-premultiplied
/// attributes (`uv * w`, `color * w`, `normal * w`), so Sutherland–Hodgman
/// interpolation in homogeneous coordinates is perspective-correct after
/// the final divide by `w`.
#[derive(Clone, Copy, Debug)]
struct ClipVert {
    pos: Vec4,
    uv: [f32; 2],
    color: [f32; 4],
    normal: Vec3,
}

impl ClipVert {
    fn lerp(a: Self, b: Self, t: f32) -> Self {
        let mix = |x: f32, y: f32| x + (y - x) * t;
        Self {
            pos: Vec4::new(
                mix(a.pos.x, b.pos.x),
                mix(a.pos.y, b.pos.y),
                mix(a.pos.z, b.pos.z),
                mix(a.pos.w, b.pos.w),
            ),
            uv: [mix(a.uv[0], b.uv[0]), mix(a.uv[1], b.uv[1])],
            color: [
                mix(a.color[0], b.color[0]),
                mix(a.color[1], b.color[1]),
                mix(a.color[2], b.color[2]),
                mix(a.color[3], b.color[3]),
            ],
            normal: a.normal + (b.normal - a.normal) * t,
        }
    }
}

/// OpenGL fixed-function state + lowering (see the module docs).
///
/// The context is device-agnostic: mutating methods return the
/// [`D3DCommand`]s to execute (state folds and/or draws) in stream order,
/// so the host loop is simply `for cmd in ctx.method(..)? { dev.execute(cmd)? }`.
/// `width`/`height` are the surface (window) size used for the default
/// viewport/scissor and for line/point pixel sizing. The placement camera
/// defaults to [`crate::default_camera`]; call
/// [`GlContext::set_camera`] with the *same* camera handed to
/// `GraphicsDevice::set_camera` if the host overrides it.
#[derive(Clone, Debug)]
pub struct GlContext {
    surface_width: u32,
    surface_height: u32,
    camera: Camera,
    depth_scale: f32,

    matrix_mode: MatrixMode,
    modelview: MatrixStack,
    projection: MatrixStack,
    texture_matrices: [MatrixStack; MAX_TEXTURE_UNITS],

    active_texture_unit: usize,
    bound_textures: [Option<u64>; MAX_TEXTURE_UNITS],
    texture_2d_enabled: [bool; MAX_TEXTURE_UNITS],
    texenv: [TexEnvState; MAX_TEXTURE_UNITS],

    current_color: [f32; 4],
    current_normal: Vec3,
    current_texcoord: [Vec4; MAX_TEXTURE_UNITS],

    immediate: Option<ImmediateState>,

    lighting_enabled: bool,
    light0_enabled: bool,
    light0: LightState,
    material: MaterialState,
    color_material_enabled: bool,
    color_material_face: Face,
    color_material_mode: u32,
    shade_model_smooth: bool,

    fog_enabled: bool,
    fog: FogState,
    alpha_test_enabled: bool,
    alpha_func: ComparisonFunc,
    alpha_ref: f32,

    blend_enabled: bool,
    blend_src: BlendFactor,
    blend_dst: BlendFactor,
    blend_src_alpha: BlendFactor,
    blend_dst_alpha: BlendFactor,
    blend_color: Rgba8,

    depth_test_enabled: bool,
    depth_func: ComparisonFunc,
    depth_range: [f32; 2],

    cull_enabled: bool,
    cull_face: Face,
    front_face: FrontFace,

    stencil_enabled: bool,
    stencil_ref: u8,

    scissor_enabled: bool,
    scissor_rect: [i32; 4],
    viewport: [i32; 4],

    point_size: f32,
    line_width: f32,
    dither_enabled: bool,
    normalize_enabled: bool,
    rescale_normal_enabled: bool,

    emitted_blend: Option<BlendState>,
    emitted_depth: Option<DepthStencilState>,
    emitted_rasterizer: Option<RasterizerState>,
    emitted_texture0: Option<Option<u64>>,
}

impl GlContext {
    /// A context for a `width`x`height` surface with GL default state.
    /// Zero dimensions clamp to 1.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let dim = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        Self {
            surface_width: width,
            surface_height: height,
            camera: crate::default_camera(),
            depth_scale: 1.0,
            matrix_mode: MatrixMode::Modelview,
            modelview: MatrixStack::new(MatrixMode::Modelview.stack_limit()),
            projection: MatrixStack::new(MatrixMode::Projection.stack_limit()),
            texture_matrices: core::array::from_fn(|_| {
                MatrixStack::new(MatrixMode::Texture.stack_limit())
            }),
            active_texture_unit: 0,
            bound_textures: [None; MAX_TEXTURE_UNITS],
            texture_2d_enabled: [false; MAX_TEXTURE_UNITS],
            texenv: [TexEnvState::default(); MAX_TEXTURE_UNITS],
            current_color: [1.0, 1.0, 1.0, 1.0],
            current_normal: Vec3::new(0.0, 0.0, 1.0),
            current_texcoord: [Vec4::new(0.0, 0.0, 0.0, 1.0); MAX_TEXTURE_UNITS],
            immediate: None,
            lighting_enabled: false,
            light0_enabled: false,
            light0: LightState::default(),
            material: MaterialState::default(),
            color_material_enabled: false,
            color_material_face: Face::Front,
            color_material_mode: gl::AMBIENT_AND_DIFFUSE,
            shade_model_smooth: true,
            fog_enabled: false,
            fog: FogState::default(),
            alpha_test_enabled: false,
            alpha_func: ComparisonFunc::Always,
            alpha_ref: 0.0,
            blend_enabled: false,
            blend_src: BlendFactor::SrcAlpha,
            blend_dst: BlendFactor::InvSrcAlpha,
            blend_src_alpha: BlendFactor::One,
            blend_dst_alpha: BlendFactor::Zero,
            blend_color: Rgba8::TRANSPARENT,
            depth_test_enabled: false,
            depth_func: ComparisonFunc::Less,
            depth_range: [0.0, 1.0],
            cull_enabled: false,
            cull_face: Face::Back,
            front_face: FrontFace::Ccw,
            stencil_enabled: false,
            stencil_ref: 0,
            scissor_enabled: false,
            scissor_rect: [0, 0, dim(width), dim(height)],
            viewport: [0, 0, dim(width), dim(height)],
            point_size: 1.0,
            line_width: 1.0,
            dither_enabled: true,
            normalize_enabled: false,
            rescale_normal_enabled: false,
            emitted_blend: None,
            emitted_depth: None,
            emitted_rasterizer: None,
            emitted_texture0: None,
        }
    }

    /// Surface size this context was created for.
    #[must_use]
    pub const fn surface_size(&self) -> (u32, u32) {
        (self.surface_width, self.surface_height)
    }

    /// Resize: the default full-surface viewport/scissor follow the new
    /// size (explicitly set rects are kept, mirroring `DeviceState::resize`).
    pub fn resize_surface(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        let dim = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        let old_full = [0, 0, dim(self.surface_width), dim(self.surface_height)];
        if self.viewport == old_full {
            self.viewport = [0, 0, dim(width), dim(height)];
        }
        if self.scissor_rect == old_full {
            self.scissor_rect = [0, 0, dim(width), dim(height)];
        }
        self.surface_width = width;
        self.surface_height = height;
    }

    /// The device camera used to place lowered vertices. Must match the
    /// camera set on the `GraphicsDevice` the commands execute on.
    #[must_use]
    pub const fn camera(&self) -> &Camera {
        &self.camera
    }

    pub fn set_camera(&mut self, camera: Camera) {
        self.camera = camera;
    }

    /// Scale from GL clip `w` (eye-space forward distance) to device camera
    /// forward distance. Default `1.0`.
    #[must_use]
    pub const fn depth_scale(&self) -> f32 {
        self.depth_scale
    }

    pub fn set_depth_scale(&mut self, scale: f32) -> Result<()> {
        if !scale.is_finite() || scale <= 0.0 {
            return Err(NexError::InvalidConfig(
                "gl depth scale: must be finite and positive",
            ));
        }
        self.depth_scale = scale;
        Ok(())
    }

    // -- matrix stacks -------------------------------------------------------

    #[must_use]
    pub const fn matrix_mode(&self) -> MatrixMode {
        self.matrix_mode
    }

    pub fn set_matrix_mode(&mut self, mode_gl: u32) -> Result<()> {
        self.not_in_immediate("glMatrixMode")?;
        self.matrix_mode = MatrixMode::from_gl(mode_gl)?;
        Ok(())
    }

    fn stack_mut(&mut self, mode: MatrixMode) -> &mut MatrixStack {
        match mode {
            MatrixMode::Modelview => &mut self.modelview,
            MatrixMode::Projection => &mut self.projection,
            MatrixMode::Texture => &mut self.texture_matrices[self.active_texture_unit],
        }
    }

    fn stack_for(&self, mode: MatrixMode) -> &MatrixStack {
        match mode {
            MatrixMode::Modelview => &self.modelview,
            MatrixMode::Projection => &self.projection,
            MatrixMode::Texture => &self.texture_matrices[self.active_texture_unit],
        }
    }

    /// Current matrix of `mode` (texture = active unit).
    #[must_use]
    pub fn current_matrix(&self, mode: MatrixMode) -> Mat4 {
        self.stack_for(mode).current()
    }

    /// Current matrix of the selected mode.
    #[must_use]
    pub fn matrix(&self) -> Mat4 {
        self.current_matrix(self.matrix_mode)
    }

    #[must_use]
    pub fn stack_depth(&self, mode: MatrixMode) -> usize {
        self.stack_for(mode).depth()
    }

    pub fn load_identity(&mut self) -> Result<()> {
        self.not_in_immediate("glLoadIdentity")?;
        let mode = self.matrix_mode;
        self.stack_mut(mode).load(Mat4::IDENTITY);
        Ok(())
    }

    /// `values` are the 16 matrix words in GL column-major order.
    pub fn load_matrix(&mut self, values: &[f32; 16]) -> Result<()> {
        self.not_in_immediate("glLoadMatrixf")?;
        let mut cols = [Vec4::ZERO; 4];
        for (index, col) in cols.iter_mut().enumerate() {
            let mut words = [0.0f32; 4];
            for (slot_index, slot) in words.iter_mut().enumerate() {
                *slot = finite_f32(values[index * 4 + slot_index], "glLoadMatrixf")?;
            }
            *col = Vec4::new(words[0], words[1], words[2], words[3]);
        }
        let mode = self.matrix_mode;
        self.stack_mut(mode)
            .load(Mat4::from_cols(cols[0], cols[1], cols[2], cols[3]));
        Ok(())
    }

    /// `values` are the 16 matrix words in GL column-major order.
    pub fn mult_matrix(&mut self, values: &[f32; 16]) -> Result<()> {
        self.not_in_immediate("glMultMatrixf")?;
        let mut cols = [Vec4::ZERO; 4];
        for (index, col) in cols.iter_mut().enumerate() {
            let mut words = [0.0f32; 4];
            for (slot_index, slot) in words.iter_mut().enumerate() {
                *slot = finite_f32(values[index * 4 + slot_index], "glMultMatrixf")?;
            }
            *col = Vec4::new(words[0], words[1], words[2], words[3]);
        }
        let mode = self.matrix_mode;
        self.stack_mut(mode)
            .mult(Mat4::from_cols(cols[0], cols[1], cols[2], cols[3]));
        Ok(())
    }

    pub fn push_matrix(&mut self) -> Result<()> {
        self.not_in_immediate("glPushMatrix")?;
        let mode = self.matrix_mode;
        self.stack_mut(mode).push(mode.name())
    }

    pub fn pop_matrix(&mut self) -> Result<()> {
        self.not_in_immediate("glPopMatrix")?;
        let mode = self.matrix_mode;
        self.stack_mut(mode).pop(mode.name())
    }

    /// `current *= ortho(...)` (`glOrtho`).
    pub fn ortho(
        &mut self,
        left: f32,
        right: f32,
        bottom: f32,
        top: f32,
        near: f32,
        far: f32,
    ) -> Result<()> {
        self.not_in_immediate("glOrtho")?;
        for (name, value) in [
            ("left", left),
            ("right", right),
            ("bottom", bottom),
            ("top", top),
            ("near", near),
            ("far", far),
        ] {
            finite_f32(value, &format!("glOrtho {name}"))?;
        }
        if left == right || bottom == top || near == far {
            return Err(NexError::InvalidConfig(
                "glOrtho: left==right, bottom==top or near==far does not define a projection",
            ));
        }
        let mode = self.matrix_mode;
        self.stack_mut(mode)
            .mult(Mat4::orthographic(left, right, bottom, top, near, far));
        Ok(())
    }

    /// `current *= frustum(...)` (`glFrustum`).
    pub fn frustum(
        &mut self,
        left: f32,
        right: f32,
        bottom: f32,
        top: f32,
        near: f32,
        far: f32,
    ) -> Result<()> {
        self.not_in_immediate("glFrustum")?;
        for (name, value) in [
            ("left", left),
            ("right", right),
            ("bottom", bottom),
            ("top", top),
            ("near", near),
            ("far", far),
        ] {
            finite_f32(value, &format!("glFrustum {name}"))?;
        }
        if left == right || bottom == top {
            return Err(NexError::InvalidConfig(
                "glFrustum: left==right or bottom==top does not define a frustum",
            ));
        }
        if near <= 0.0 || far <= near {
            return Err(NexError::InvalidConfig(
                "glFrustum: near must be positive and far must exceed near",
            ));
        }
        let rl = 1.0 / (right - left);
        let tb = 1.0 / (top - bottom);
        let fn_ = 1.0 / (near - far);
        let matrix = Mat4::from_cols(
            Vec4::new(2.0 * near * rl, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 2.0 * near * tb, 0.0, 0.0),
            Vec4::new(
                (right + left) * rl,
                (top + bottom) * tb,
                (far + near) * fn_,
                -1.0,
            ),
            Vec4::new(0.0, 0.0, 2.0 * far * near * fn_, 0.0),
        );
        let mode = self.matrix_mode;
        self.stack_mut(mode).mult(matrix);
        Ok(())
    }

    /// `gluPerspective`-shaped helper: `current *= perspective(fovy, ...)`.
    /// `fovy_degrees` is in degrees, as in `gluPerspective`.
    pub fn perspective(
        &mut self,
        fovy_degrees: f32,
        aspect: f32,
        near: f32,
        far: f32,
    ) -> Result<()> {
        self.not_in_immediate("glPerspective")?;
        finite_f32(fovy_degrees, "glPerspective fovy")?;
        finite_f32(aspect, "glPerspective aspect")?;
        finite_f32(near, "glPerspective near")?;
        finite_f32(far, "glPerspective far")?;
        if !(0.0..180.0).contains(&fovy_degrees) || aspect == 0.0 || near <= 0.0 || far <= near {
            return Err(NexError::InvalidConfig(
                "glPerspective: requires 0 < fovy < 180, aspect != 0, 0 < near < far",
            ));
        }
        let radians = fovy_degrees.to_radians();
        let mode = self.matrix_mode;
        self.stack_mut(mode)
            .mult(Mat4::perspective(radians, aspect, near, far));
        Ok(())
    }

    pub fn translate(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        self.not_in_immediate("glTranslatef")?;
        let matrix = Mat4::translation(Vec3::new(
            finite_f32(x, "glTranslatef x")?,
            finite_f32(y, "glTranslatef y")?,
            finite_f32(z, "glTranslatef z")?,
        ));
        let mode = self.matrix_mode;
        self.stack_mut(mode).mult(matrix);
        Ok(())
    }

    /// `glRotatef`: `angle_degrees` about the axis `(x, y, z)`.
    pub fn rotate(&mut self, angle_degrees: f32, x: f32, y: f32, z: f32) -> Result<()> {
        self.not_in_immediate("glRotatef")?;
        finite_f32(angle_degrees, "glRotatef angle")?;
        let axis = Vec3::new(
            finite_f32(x, "glRotatef x")?,
            finite_f32(y, "glRotatef y")?,
            finite_f32(z, "glRotatef z")?,
        );
        let len = axis.length();
        if len <= 1e-8 {
            return Err(NexError::InvalidConfig(
                "glRotatef: rotation axis must be non-zero",
            ));
        }
        let axis = axis / len;
        let (s, c) = angle_degrees.to_radians().sin_cos();
        let t = 1.0 - c;
        let (x, y, z) = (axis.x, axis.y, axis.z);
        // Column-major Rodrigues rotation (rows are the transpose).
        let matrix = Mat4::from_cols(
            Vec4::new(t * x * x + c, t * x * y + s * z, t * x * z - s * y, 0.0),
            Vec4::new(t * x * y - s * z, t * y * y + c, t * y * z + s * x, 0.0),
            Vec4::new(t * x * z + s * y, t * y * z - s * x, t * z * z + c, 0.0),
            Vec4::new(0.0, 0.0, 0.0, 1.0),
        );
        let mode = self.matrix_mode;
        self.stack_mut(mode).mult(matrix);
        Ok(())
    }

    pub fn scale(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        self.not_in_immediate("glScalef")?;
        let matrix = Mat4::scaling(Vec3::new(
            finite_f32(x, "glScalef x")?,
            finite_f32(y, "glScalef y")?,
            finite_f32(z, "glScalef z")?,
        ));
        let mode = self.matrix_mode;
        self.stack_mut(mode).mult(matrix);
        Ok(())
    }

    // -- texture units ---------------------------------------------------------

    #[must_use]
    pub const fn active_texture_unit(&self) -> usize {
        self.active_texture_unit
    }

    /// `glActiveTexture(unit_token)` where the token is `GL_TEXTURE0 + unit`.
    pub fn active_texture(&mut self, unit_token: u32) -> Result<()> {
        if unit_token < gl::TEXTURE0 || unit_token >= gl::TEXTURE0 + MAX_TEXTURE_UNITS as u32 {
            return Err(NexError::Graphics(format!(
                "glActiveTexture: unit token {unit_token:#x} is outside GL_TEXTURE0..GL_TEXTURE{n}",
                n = MAX_TEXTURE_UNITS - 1
            )));
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            self.active_texture_unit = (unit_token - gl::TEXTURE0) as usize;
        }
        Ok(())
    }

    /// Bind a raw engine texture handle (as minted by
    /// `GraphicsDevice::create_texture`) on `unit`; `None` unbinds. Unit 0
    /// also emits the matching device-state texture fold. Returns the
    /// commands to execute (empty unless the unit-0 binding changed).
    pub fn bind_texture(&mut self, unit: usize, texture: Option<u64>) -> Result<Vec<D3DCommand>> {
        let slot = self
            .bound_textures
            .get_mut(unit)
            .ok_or(NexError::Graphics(format!(
                "OpenGL bind texture: unit {unit} exceeds the {MAX_TEXTURE_UNITS}-unit limit"
            )))?;
        *slot = texture;
        if unit == 0 {
            Ok(self.texture_fold())
        } else {
            Ok(Vec::new())
        }
    }

    #[must_use]
    pub fn bound_texture(&self, unit: usize) -> Option<u64> {
        self.bound_textures.get(unit).copied().flatten()
    }

    fn texture_fold(&mut self) -> Vec<D3DCommand> {
        let current = self.bound_textures[0];
        if self.emitted_texture0 == Some(current) {
            return Vec::new();
        }
        self.emitted_texture0 = Some(current);
        vec![D3DCommand::SetState(StateUpdate::Texture {
            slot: 0,
            texture: current,
        })]
    }

    #[must_use]
    pub const fn texture_2d_enabled(&self, unit: usize) -> bool {
        if unit < MAX_TEXTURE_UNITS {
            self.texture_2d_enabled[unit]
        } else {
            false
        }
    }

    // -- immediate mode --------------------------------------------------------

    fn not_in_immediate(&self, what: &str) -> Result<()> {
        if self.immediate.is_some() {
            return Err(NexError::Graphics(format!(
                "{what}: matrix/state calls are not allowed between glBegin and glEnd"
            )));
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn in_immediate(&self, what: &str) -> Result<&ImmediateState> {
        self.immediate
            .as_ref()
            .ok_or_else(|| NexError::Graphics(format!("{what}: called outside glBegin/glEnd")))
    }

    /// Current immediate-mode mode, if inside `glBegin`.
    #[must_use]
    pub fn immediate_mode(&self) -> Option<PrimitiveMode> {
        self.immediate.as_ref().map(|state| state.mode)
    }

    /// Vertices captured so far in the current `glBegin` block.
    #[must_use]
    pub fn captured_count(&self) -> usize {
        self.immediate.as_ref().map_or(0, |s| s.vertices.len())
    }

    pub fn begin(&mut self, mode_gl: u32) -> Result<()> {
        if self.immediate.is_some() {
            return Err(NexError::InvalidConfig(
                "glBegin: nested glBegin without glEnd is not allowed",
            ));
        }
        let mode = PrimitiveMode::from_gl(mode_gl)?;
        self.immediate = Some(ImmediateState {
            mode,
            vertices: Vec::new(),
        });
        Ok(())
    }

    /// `glEnd`: lower everything captured since `glBegin` to device
    /// commands (state folds first, then the draw), in stream order.
    pub fn end(&mut self) -> Result<Vec<D3DCommand>> {
        let state = self.immediate.take().ok_or(NexError::InvalidConfig(
            "glEnd: called without a matching glBegin",
        ))?;
        let order: Vec<u32> = (0..state.vertices.len() as u32).collect();
        self.finish_draw(state.mode, state.vertices, &order, 1)
    }

    fn capture_vertex(&mut self, what: &str, pos: Vec4) -> Result<()> {
        let unit = self.active_texture_unit;
        if unit != 0 {
            return Err(NexError::Graphics(format!(
                "{what}: vertex capture with active texture unit {unit} is not supported (the CPU vertex carries a single texcoord set); bind/use unit 0 or bake guest-side"
            )));
        }
        let color = self.current_color;
        let texcoord = self.current_texcoord[unit];
        let normal = self.current_normal;
        let state = self
            .immediate
            .as_mut()
            .ok_or_else(|| NexError::Graphics(format!("{what}: called outside glBegin/glEnd")))?;
        state.vertices.push(RawVertex {
            pos,
            color,
            texcoord,
            normal,
        });
        Ok(())
    }

    pub fn vertex2f(&mut self, x: f32, y: f32) -> Result<()> {
        let pos = Vec4::new(
            finite_f32(x, "glVertex2f x")?,
            finite_f32(y, "glVertex2f y")?,
            0.0,
            1.0,
        );
        self.capture_vertex("glVertex2f", pos)
    }

    pub fn vertex3f(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        let pos = Vec4::new(
            finite_f32(x, "glVertex3f x")?,
            finite_f32(y, "glVertex3f y")?,
            finite_f32(z, "glVertex3f z")?,
            1.0,
        );
        self.capture_vertex("glVertex3f", pos)
    }

    pub fn vertex4f(&mut self, x: f32, y: f32, z: f32, w: f32) -> Result<()> {
        let pos = Vec4::new(
            finite_f32(x, "glVertex4f x")?,
            finite_f32(y, "glVertex4f y")?,
            finite_f32(z, "glVertex4f z")?,
            finite_f32(w, "glVertex4f w")?,
        );
        self.capture_vertex("glVertex4f", pos)
    }

    pub fn vertex2d(&mut self, x: f64, y: f64) -> Result<()> {
        self.vertex2f(
            finite_f64(x, "glVertex2d x")?,
            finite_f64(y, "glVertex2d y")?,
        )
    }

    pub fn vertex3d(&mut self, x: f64, y: f64, z: f64) -> Result<()> {
        self.vertex3f(
            finite_f64(x, "glVertex3d x")?,
            finite_f64(y, "glVertex3d y")?,
            finite_f64(z, "glVertex3d z")?,
        )
    }

    pub fn vertex4d(&mut self, x: f64, y: f64, z: f64, w: f64) -> Result<()> {
        self.vertex4f(
            finite_f64(x, "glVertex4d x")?,
            finite_f64(y, "glVertex4d y")?,
            finite_f64(z, "glVertex4d z")?,
            finite_f64(w, "glVertex4d w")?,
        )
    }

    pub fn color3f(&mut self, r: f32, g: f32, b: f32) -> Result<()> {
        // Current colour may be set inside or outside glBegin/glEnd.
        self.current_color = clamp01([
            finite_f32(r, "glColor3f r")?,
            finite_f32(g, "glColor3f g")?,
            finite_f32(b, "glColor3f b")?,
            1.0,
        ]);
        Ok(())
    }

    pub fn color4f(&mut self, r: f32, g: f32, b: f32, a: f32) -> Result<()> {
        self.current_color = clamp01([
            finite_f32(r, "glColor4f r")?,
            finite_f32(g, "glColor4f g")?,
            finite_f32(b, "glColor4f b")?,
            finite_f32(a, "glColor4f a")?,
        ]);
        Ok(())
    }

    pub fn color3ub(&mut self, r: u8, g: u8, b: u8) -> Result<()> {
        self.color3f(
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
        )
    }

    pub fn color4ub(&mut self, r: u8, g: u8, b: u8, a: u8) -> Result<()> {
        self.color4f(
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            f32::from(a) / 255.0,
        )
    }

    pub fn color3d(&mut self, r: f64, g: f64, b: f64) -> Result<()> {
        self.color3f(
            finite_f64(r, "glColor3d r")?,
            finite_f64(g, "glColor3d g")?,
            finite_f64(b, "glColor3d b")?,
        )
    }

    pub fn color4d(&mut self, r: f64, g: f64, b: f64, a: f64) -> Result<()> {
        self.color4f(
            finite_f64(r, "glColor4d r")?,
            finite_f64(g, "glColor4d g")?,
            finite_f64(b, "glColor4d b")?,
            finite_f64(a, "glColor4d a")?,
        )
    }

    #[must_use]
    pub fn current_color(&self) -> Rgba8 {
        Rgba8::from_f32(
            self.current_color[0],
            self.current_color[1],
            self.current_color[2],
            self.current_color[3],
        )
    }

    fn set_texcoord(&mut self, what: &str, unit: usize, value: Vec4) -> Result<()> {
        // Current texcoords may be set inside or outside glBegin/glEnd.
        let slot = self
            .current_texcoord
            .get_mut(unit)
            .ok_or(NexError::Graphics(format!(
                "{what}: texture unit {unit} exceeds the {MAX_TEXTURE_UNITS}-unit limit"
            )))?;
        *slot = value;
        Ok(())
    }

    pub fn tex_coord1f(&mut self, s: f32) -> Result<()> {
        self.set_texcoord(
            "glTexCoord1f",
            self.active_texture_unit,
            Vec4::new(finite_f32(s, "glTexCoord1f s")?, 0.0, 0.0, 1.0),
        )
    }

    pub fn tex_coord2f(&mut self, s: f32, t: f32) -> Result<()> {
        self.set_texcoord(
            "glTexCoord2f",
            self.active_texture_unit,
            Vec4::new(
                finite_f32(s, "glTexCoord2f s")?,
                finite_f32(t, "glTexCoord2f t")?,
                0.0,
                1.0,
            ),
        )
    }

    pub fn tex_coord3f(&mut self, s: f32, t: f32, r: f32) -> Result<()> {
        self.set_texcoord(
            "glTexCoord3f",
            self.active_texture_unit,
            Vec4::new(
                finite_f32(s, "glTexCoord3f s")?,
                finite_f32(t, "glTexCoord3f t")?,
                finite_f32(r, "glTexCoord3f r")?,
                1.0,
            ),
        )
    }

    pub fn tex_coord4f(&mut self, s: f32, t: f32, r: f32, q: f32) -> Result<()> {
        self.set_texcoord(
            "glTexCoord4f",
            self.active_texture_unit,
            Vec4::new(
                finite_f32(s, "glTexCoord4f s")?,
                finite_f32(t, "glTexCoord4f t")?,
                finite_f32(r, "glTexCoord4f r")?,
                finite_f32(q, "glTexCoord4f q")?,
            ),
        )
    }

    pub fn multi_tex_coord1f(&mut self, unit: usize, s: f32) -> Result<()> {
        self.set_texcoord(
            "glMultiTexCoord1f",
            unit,
            Vec4::new(finite_f32(s, "glMultiTexCoord1f s")?, 0.0, 0.0, 1.0),
        )
    }

    pub fn multi_tex_coord2f(&mut self, unit: usize, s: f32, t: f32) -> Result<()> {
        self.set_texcoord(
            "glMultiTexCoord2f",
            unit,
            Vec4::new(
                finite_f32(s, "glMultiTexCoord2f s")?,
                finite_f32(t, "glMultiTexCoord2f t")?,
                0.0,
                1.0,
            ),
        )
    }

    pub fn multi_tex_coord3f(&mut self, unit: usize, s: f32, t: f32, r: f32) -> Result<()> {
        self.set_texcoord(
            "glMultiTexCoord3f",
            unit,
            Vec4::new(
                finite_f32(s, "glMultiTexCoord3f s")?,
                finite_f32(t, "glMultiTexCoord3f t")?,
                finite_f32(r, "glMultiTexCoord3f r")?,
                1.0,
            ),
        )
    }

    pub fn multi_tex_coord4f(&mut self, unit: usize, s: f32, t: f32, r: f32, q: f32) -> Result<()> {
        self.set_texcoord(
            "glMultiTexCoord4f",
            unit,
            Vec4::new(
                finite_f32(s, "glMultiTexCoord4f s")?,
                finite_f32(t, "glMultiTexCoord4f t")?,
                finite_f32(r, "glMultiTexCoord4f r")?,
                finite_f32(q, "glMultiTexCoord4f q")?,
            ),
        )
    }

    pub fn tex_coord2d(&mut self, s: f64, t: f64) -> Result<()> {
        self.tex_coord2f(
            finite_f64(s, "glTexCoord2d s")?,
            finite_f64(t, "glTexCoord2d t")?,
        )
    }

    pub fn normal3f(&mut self, x: f32, y: f32, z: f32) -> Result<()> {
        // Current normal may be set inside or outside glBegin/glEnd.
        self.current_normal = Vec3::new(
            finite_f32(x, "glNormal3f x")?,
            finite_f32(y, "glNormal3f y")?,
            finite_f32(z, "glNormal3f z")?,
        );
        Ok(())
    }

    pub fn normal3d(&mut self, x: f64, y: f64, z: f64) -> Result<()> {
        self.normal3f(
            finite_f64(x, "glNormal3d x")?,
            finite_f64(y, "glNormal3d y")?,
            finite_f64(z, "glNormal3d z")?,
        )
    }

    // -- enable/disable state --------------------------------------------------

    fn caps_name(cap: u32) -> &'static str {
        match cap {
            gl::DEPTH_TEST => "GL_DEPTH_TEST",
            gl::BLEND => "GL_BLEND",
            gl::CULL_FACE => "GL_CULL_FACE",
            gl::SCISSOR_TEST => "GL_SCISSOR_TEST",
            gl::STENCIL_TEST => "GL_STENCIL_TEST",
            gl::LIGHTING => "GL_LIGHTING",
            gl::LIGHT0 => "GL_LIGHT0",
            gl::TEXTURE_2D => "GL_TEXTURE_2D",
            gl::ALPHA_TEST => "GL_ALPHA_TEST",
            gl::FOG => "GL_FOG",
            gl::DITHER => "GL_DITHER",
            gl::NORMALIZE => "GL_NORMALIZE",
            gl::RESCALE_NORMAL => "GL_RESCALE_NORMAL",
            gl::COLOR_MATERIAL => "GL_COLOR_MATERIAL",
            _ => "capability",
        }
    }

    /// Validate a candidate blend combination against the CPU rasterizer
    /// rules (the same subset `device_state` enforces) so setters fail
    /// transactionally instead of after mutation.
    fn validate_blend(
        enabled: bool,
        src: BlendFactor,
        dst: BlendFactor,
        src_alpha: BlendFactor,
        dst_alpha: BlendFactor,
    ) -> Result<()> {
        if !enabled {
            return Ok(());
        }
        if src != BlendFactor::SrcAlpha || dst != BlendFactor::InvSrcAlpha {
            return Err(NexError::Graphics(format!(
                "OpenGL blend: enabled blending with factors {}/{} is not supported by the CPU rasterizer (supported combination is GL_SRC_ALPHA/GL_ONE_MINUS_SRC_ALPHA)",
                src.name(),
                dst.name()
            )));
        }
        let alpha_ok = (src_alpha == BlendFactor::One && dst_alpha == BlendFactor::Zero)
            || (src_alpha == BlendFactor::SrcAlpha && dst_alpha == BlendFactor::InvSrcAlpha);
        if !alpha_ok {
            return Err(NexError::Unsupported(
                "OpenGL blend: enabled alpha factors are not supported by the CPU rasterizer (supported: GL_ONE/GL_ZERO or GL_SRC_ALPHA/GL_ONE_MINUS_SRC_ALPHA)",
            ));
        }
        Ok(())
    }

    fn folded_blend(&self) -> BlendState {
        let target = BlendTargetState {
            enabled: self.blend_enabled,
            src_factor: self.blend_src,
            dst_factor: self.blend_dst,
            op: BlendOp::Add,
            src_alpha_factor: self.blend_src_alpha,
            dst_alpha_factor: self.blend_dst_alpha,
            alpha_op: BlendOp::Add,
            write_mask: 0x0F,
        };
        BlendState {
            targets: [target; MAX_RENDER_TARGETS],
            blend_factor: self.blend_color,
            alpha_to_coverage: false,
            independent_blend: false,
        }
    }

    fn folded_depth(&self) -> DepthStencilState {
        DepthStencilState {
            depth: DepthState {
                test_enabled: self.depth_test_enabled,
                write_enabled: true,
                func: self.depth_func,
            },
            stencil: StencilState {
                enabled: self.stencil_enabled,
                read_mask: 0xFF,
                write_mask: 0xFF,
                reference: self.stencil_ref,
                front: StencilFaceState::default(),
                back: StencilFaceState::default(),
            },
        }
    }

    fn folded_rasterizer(&self) -> RasterizerState {
        let cull_mode = if !self.cull_enabled {
            CullMode::None
        } else {
            match self.cull_face {
                Face::Front => CullMode::Front,
                Face::Back => CullMode::Back,
                // Gated at glCullFace time; fold as None defensively.
                Face::FrontAndBack => CullMode::None,
            }
        };
        RasterizerState {
            cull_mode,
            // The baked placement preserves the GL eye-space orientation
            // (CCW-from-outside), which is exactly the device pipeline's
            // front-face convention, so the culled side maps directly.
            // A guest choosing GL_CW naming swaps which side is front,
            // expressed by flipping the device CCW flag (effective_cull
            // then swaps Front/Back). Verified by the pixel-level cull test.
            front_counter_clockwise: self.front_face == FrontFace::Cw,
            fill_mode: FillMode::Solid,
            depth_bias: 0,
            slope_scaled_depth_bias: 0.0,
            depth_clip_enabled: true,
            scissor_enabled: false,
            multisample_enabled: false,
            antialiased_line_enabled: false,
        }
    }

    /// Emit `SetState` folds for every GL state category whose folded form
    /// differs from what was last emitted to the device. Called by the
    /// state setters and by draw finalisation (initial sync), in stream
    /// order.
    fn state_folds(&mut self) -> Vec<D3DCommand> {
        let mut out = Vec::new();
        let blend = self.folded_blend();
        if self.emitted_blend != Some(blend) {
            self.emitted_blend = Some(blend);
            out.push(D3DCommand::SetState(StateUpdate::Blend(blend)));
        }
        let depth = self.folded_depth();
        if self.emitted_depth != Some(depth) {
            self.emitted_depth = Some(depth);
            out.push(D3DCommand::SetState(StateUpdate::DepthStencil(depth)));
        }
        let rasterizer = self.folded_rasterizer();
        if self.emitted_rasterizer != Some(rasterizer) {
            self.emitted_rasterizer = Some(rasterizer);
            out.push(D3DCommand::SetState(StateUpdate::Rasterizer(rasterizer)));
        }
        out.extend(self.texture_fold());
        out
    }

    /// `glEnable(cap)`. Returns folded state commands when the capability
    /// crosses into device state; purely GL-internal capabilities (lighting,
    /// texture-2d, scissor) return an empty list. Enabling an unsupported
    /// capability is a precise error and leaves the state untouched.
    pub fn enable(&mut self, cap: u32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glEnable")?;
        match cap {
            gl::DEPTH_TEST => {
                self.depth_test_enabled = true;
                Ok(self.state_folds())
            }
            gl::BLEND => {
                Self::validate_blend(
                    true,
                    self.blend_src,
                    self.blend_dst,
                    self.blend_src_alpha,
                    self.blend_dst_alpha,
                )?;
                self.blend_enabled = true;
                Ok(self.state_folds())
            }
            gl::CULL_FACE => {
                self.cull_enabled = true;
                Ok(self.state_folds())
            }
            gl::STENCIL_TEST => {
                self.stencil_enabled = true;
                Ok(self.state_folds())
            }
            gl::SCISSOR_TEST => {
                self.scissor_enabled = true;
                Ok(Vec::new())
            }
            gl::LIGHTING => {
                self.lighting_enabled = true;
                Ok(Vec::new())
            }
            gl::LIGHT0 => {
                self.light0_enabled = true;
                Ok(Vec::new())
            }
            gl::TEXTURE_2D => {
                self.texture_2d_enabled[self.active_texture_unit] = true;
                Ok(Vec::new())
            }
            gl::COLOR_MATERIAL => {
                self.color_material_enabled = true;
                Ok(Vec::new())
            }
            gl::DITHER => {
                self.dither_enabled = true;
                Ok(Vec::new())
            }
            gl::NORMALIZE => {
                self.normalize_enabled = true;
                Ok(Vec::new())
            }
            gl::RESCALE_NORMAL => {
                self.rescale_normal_enabled = true;
                Ok(Vec::new())
            }
            gl::ALPHA_TEST => Err(NexError::Unsupported(
                "glEnable(GL_ALPHA_TEST): alpha testing has no CPU rasterizer stage (no discard); keep it disabled and bake alpha cuts into textures/geometry",
            )),
            gl::FOG => Err(NexError::Unsupported(
                "glEnable(GL_FOG): fog has no CPU shader stage; keep it disabled",
            )),
            gl::MULTISAMPLE
            | gl::SAMPLE_ALPHA_TO_COVERAGE
            | gl::SAMPLE_COVERAGE
            | gl::FRAMEBUFFER_SRGB => Err(NexError::Graphics(format!(
                "glEnable({}): multisample / alpha-to-coverage / sRGB framebuffer state is not supported by the CPU rasterizer",
                Self::caps_name(cap)
            ))),
            gl::LIGHT1..=0x4007 => Err(NexError::Unsupported(
                "glEnable(GL_LIGHT1..GL_LIGHT7): only a single directional light (GL_LIGHT0) is supported by the CPU shader; bake additional lights guest-side",
            )),
            other => Err(NexError::Graphics(format!(
                "glEnable: capability {other:#x} is outside the fixed-function subset (supported: GL_DEPTH_TEST, GL_BLEND, GL_CULL_FACE, GL_SCISSOR_TEST, GL_STENCIL_TEST, GL_LIGHTING, GL_LIGHT0, GL_TEXTURE_2D, GL_COLOR_MATERIAL, GL_DITHER, GL_NORMALIZE, GL_RESCALE_NORMAL; GL_ALPHA_TEST and GL_FOG are recognised but unsupported when enabled)"
            ))),
        }
    }

    /// `glDisable(cap)`. Disabling a capability this layer never enables is
    /// accepted as a no-op (the guest is turning unsupported state off).
    pub fn disable(&mut self, cap: u32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glDisable")?;
        match cap {
            gl::DEPTH_TEST => {
                self.depth_test_enabled = false;
                Ok(self.state_folds())
            }
            gl::BLEND => {
                self.blend_enabled = false;
                Ok(self.state_folds())
            }
            gl::CULL_FACE => {
                self.cull_enabled = false;
                Ok(self.state_folds())
            }
            gl::STENCIL_TEST => {
                self.stencil_enabled = false;
                Ok(self.state_folds())
            }
            gl::SCISSOR_TEST => {
                self.scissor_enabled = false;
                Ok(Vec::new())
            }
            gl::LIGHTING => {
                self.lighting_enabled = false;
                Ok(Vec::new())
            }
            gl::LIGHT0 => {
                self.light0_enabled = false;
                Ok(Vec::new())
            }
            gl::TEXTURE_2D => {
                self.texture_2d_enabled[self.active_texture_unit] = false;
                Ok(Vec::new())
            }
            gl::COLOR_MATERIAL => {
                self.color_material_enabled = false;
                Ok(Vec::new())
            }
            gl::DITHER => {
                self.dither_enabled = false;
                Ok(Vec::new())
            }
            gl::NORMALIZE => {
                self.normalize_enabled = false;
                Ok(Vec::new())
            }
            gl::RESCALE_NORMAL => {
                self.rescale_normal_enabled = false;
                Ok(Vec::new())
            }
            gl::ALPHA_TEST => {
                self.alpha_test_enabled = false;
                Ok(Vec::new())
            }
            gl::FOG => {
                self.fog_enabled = false;
                Ok(Vec::new())
            }
            gl::MULTISAMPLE
            | gl::SAMPLE_ALPHA_TO_COVERAGE
            | gl::SAMPLE_COVERAGE
            | gl::FRAMEBUFFER_SRGB
            | gl::LIGHT1..=0x4007 => Ok(Vec::new()),
            other => Err(NexError::Graphics(format!(
                "glDisable: capability {other:#x} is outside the fixed-function subset"
            ))),
        }
    }

    /// `glIsEnabled(cap)` for the supported capability set.
    pub fn is_enabled(&self, cap: u32) -> Result<bool> {
        Ok(match cap {
            gl::DEPTH_TEST => self.depth_test_enabled,
            gl::BLEND => self.blend_enabled,
            gl::CULL_FACE => self.cull_enabled,
            gl::SCISSOR_TEST => self.scissor_enabled,
            gl::STENCIL_TEST => self.stencil_enabled,
            gl::LIGHTING => self.lighting_enabled,
            gl::LIGHT0 => self.light0_enabled,
            gl::TEXTURE_2D => self.texture_2d_enabled[self.active_texture_unit],
            gl::COLOR_MATERIAL => self.color_material_enabled,
            gl::DITHER => self.dither_enabled,
            gl::NORMALIZE => self.normalize_enabled,
            gl::RESCALE_NORMAL => self.rescale_normal_enabled,
            gl::ALPHA_TEST => self.alpha_test_enabled,
            gl::FOG => self.fog_enabled,
            gl::MULTISAMPLE
            | gl::SAMPLE_ALPHA_TO_COVERAGE
            | gl::SAMPLE_COVERAGE
            | gl::FRAMEBUFFER_SRGB
            | gl::LIGHT1..=0x4007 => false,
            other => {
                return Err(NexError::Graphics(format!(
                    "glIsEnabled: capability {other:#x} is outside the fixed-function subset"
                )));
            }
        })
    }

    #[must_use]
    pub const fn lighting_enabled(&self) -> bool {
        self.lighting_enabled
    }

    #[must_use]
    pub const fn light0_enabled(&self) -> bool {
        self.light0_enabled
    }

    #[must_use]
    pub const fn depth_test_enabled(&self) -> bool {
        self.depth_test_enabled
    }

    #[must_use]
    pub const fn blend_enabled(&self) -> bool {
        self.blend_enabled
    }

    #[must_use]
    pub const fn cull_enabled(&self) -> bool {
        self.cull_enabled
    }

    #[must_use]
    pub const fn scissor_enabled(&self) -> bool {
        self.scissor_enabled
    }

    // -- blend / depth / cull / stencil ---------------------------------------

    pub fn blend_func(&mut self, src_gl: u32, dst_gl: u32) -> Result<Vec<D3DCommand>> {
        self.blend_func_separate(src_gl, dst_gl, src_gl, dst_gl)
    }

    pub fn blend_func_separate(
        &mut self,
        src_gl: u32,
        dst_gl: u32,
        src_alpha_gl: u32,
        dst_alpha_gl: u32,
    ) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glBlendFunc")?;
        let src = blend_factor_from_gl(src_gl)?;
        let dst = blend_factor_from_gl(dst_gl)?;
        let src_alpha = blend_factor_from_gl(src_alpha_gl)?;
        let dst_alpha = blend_factor_from_gl(dst_alpha_gl)?;
        Self::validate_blend(self.blend_enabled, src, dst, src_alpha, dst_alpha)?;
        self.blend_src = src;
        self.blend_dst = dst;
        self.blend_src_alpha = src_alpha;
        self.blend_dst_alpha = dst_alpha;
        Ok(self.state_folds())
    }

    /// Only `GL_FUNC_ADD` routes to the CPU rasterizer.
    pub fn blend_equation(&mut self, mode_gl: u32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glBlendEquation")?;
        if mode_gl != gl::FUNC_ADD {
            return Err(NexError::Graphics(format!(
                "glBlendEquation: mode {mode_gl:#x} is not supported by the CPU rasterizer (only GL_FUNC_ADD is routable)"
            )));
        }
        Ok(self.state_folds())
    }

    pub fn blend_color(&mut self, r: f32, g: f32, b: f32, a: f32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glBlendColor")?;
        self.blend_color = Rgba8::from_f32(
            finite_f32(r, "glBlendColor r")?,
            finite_f32(g, "glBlendColor g")?,
            finite_f32(b, "glBlendColor b")?,
            finite_f32(a, "glBlendColor a")?,
        );
        Ok(self.state_folds())
    }

    pub fn depth_func(&mut self, func_gl: u32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glDepthFunc")?;
        let func = compare_from_gl(func_gl, "glDepthFunc")?;
        match func {
            ComparisonFunc::Never
            | ComparisonFunc::Less
            | ComparisonFunc::LessEqual
            | ComparisonFunc::Always => {}
            other => {
                return Err(NexError::Graphics(format!(
                    "glDepthFunc: comparison {other:?} is not supported by the CPU rasterizer (supported: GL_NEVER, GL_LESS, GL_LEQUAL, GL_ALWAYS)"
                )));
            }
        }
        self.depth_func = func;
        Ok(self.state_folds())
    }

    #[must_use]
    pub const fn depth_func_value(&self) -> ComparisonFunc {
        self.depth_func
    }

    /// `glDepthMask(false)` is unsupported: CPU passes always write depth
    /// (test-disabled/`ALWAYS` modes give painter's-order semantics instead).
    pub fn depth_mask(&mut self, enabled: bool) -> Result<()> {
        self.not_in_immediate("glDepthMask")?;
        if !enabled {
            return Err(NexError::Unsupported(
                "glDepthMask(false): disabling depth writes is not supported by the CPU rasterizer; use GL_ALWAYS / disabled depth test for painter's-order transparency",
            ));
        }
        Ok(())
    }

    /// Only the default depth range routes; the placement carries depth by
    /// clip `w`, so a remapped window-z range has no CPU equivalent.
    pub fn depth_range(&mut self, near: f32, far: f32) -> Result<()> {
        self.not_in_immediate("glDepthRange")?;
        finite_f32(near, "glDepthRange near")?;
        finite_f32(far, "glDepthRange far")?;
        if near != 0.0 || far != 1.0 {
            return Err(NexError::Graphics(format!(
                "glDepthRange({near}, {far}): only the default (0, 1) range is supported by the CPU depth mapping"
            )));
        }
        self.depth_range = [near, far];
        Ok(())
    }

    #[must_use]
    pub const fn depth_range_value(&self) -> [f32; 2] {
        self.depth_range
    }

    pub fn cull_face(&mut self, face_gl: u32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glCullFace")?;
        let face = Face::from_gl(face_gl)?;
        if face == Face::FrontAndBack {
            return Err(NexError::Unsupported(
                "glCullFace(GL_FRONT_AND_BACK): culling both faces has no CPU equivalent (it would draw nothing); cull one face or disable GL_CULL_FACE",
            ));
        }
        self.cull_face = face;
        Ok(self.state_folds())
    }

    pub fn front_face(&mut self, winding_gl: u32) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glFrontFace")?;
        self.front_face = FrontFace::from_gl(winding_gl)?;
        Ok(self.state_folds())
    }

    /// `glPolygonMode`: only `GL_FILL` (the CPU rasterizer is solid-fill).
    pub fn polygon_mode(&mut self, face_gl: u32, mode_gl: u32) -> Result<()> {
        self.not_in_immediate("glPolygonMode")?;
        let _face = Face::from_gl(face_gl)?;
        if mode_gl != gl::FILL {
            return Err(NexError::Graphics(format!(
                "glPolygonMode: mode {mode_gl:#x} is not supported by the CPU rasterizer (only GL_FILL is routable; GL_LINE/GL_POINT outlines have no CPU equivalent)"
            )));
        }
        Ok(())
    }

    /// `glStencilFunc`: only the no-op `GL_ALWAYS` comparison routes (the
    /// CPU rasterizer has no stencil buffer).
    pub fn stencil_func(
        &mut self,
        face_gl: u32,
        func_gl: u32,
        reference: i32,
    ) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glStencilFunc")?;
        let _face = Face::from_gl(face_gl)?;
        let func = compare_from_gl(func_gl, "glStencilFunc")?;
        if func != ComparisonFunc::Always {
            return Err(NexError::Graphics(format!(
                "glStencilFunc: comparison {func:?} is not supported (the CPU rasterizer has no stencil buffer; only GL_ALWAYS with KEEP ops is a routable no-op)"
            )));
        }
        #[allow(clippy::cast_sign_loss)]
        {
            self.stencil_ref = reference.clamp(0, 255) as u8;
        }
        Ok(self.state_folds())
    }

    /// `glStencilOp`: only `GL_KEEP` routes (see [`Self::stencil_func`]).
    pub fn stencil_op(
        &mut self,
        face_gl: u32,
        fail_gl: u32,
        depth_fail_gl: u32,
        depth_pass_gl: u32,
    ) -> Result<Vec<D3DCommand>> {
        self.not_in_immediate("glStencilOp")?;
        let _face = Face::from_gl(face_gl)?;
        for (name, op) in [
            ("fail", fail_gl),
            ("depth-fail", depth_fail_gl),
            ("depth-pass", depth_pass_gl),
        ] {
            if op != gl::KEEP {
                return Err(NexError::Graphics(format!(
                    "glStencilOp: {name} op {op:#x} is not supported (the CPU rasterizer has no stencil buffer; only GL_KEEP is a routable no-op)"
                )));
            }
        }
        Ok(self.state_folds())
    }

    // -- viewport / scissor / raster sizes (baked, not folded) -----------------

    /// `glViewport(x, y, width, height)` in GL window coordinates (origin
    /// bottom-left). Baked into lowered geometry; see module docs.
    pub fn viewport(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
        self.not_in_immediate("glViewport")?;
        if width < 0 || height < 0 {
            return Err(NexError::InvalidConfig(
                "glViewport: width and height must be non-negative",
            ));
        }
        self.viewport = [x, y, width, height];
        Ok(())
    }

    #[must_use]
    pub const fn viewport_rect(&self) -> [i32; 4] {
        self.viewport
    }

    /// `glScissor(x, y, width, height)` in GL window coordinates. Baked
    /// into lowered geometry when `GL_SCISSOR_TEST` is enabled.
    pub fn scissor(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
        self.not_in_immediate("glScissor")?;
        if width < 0 || height < 0 {
            return Err(NexError::InvalidConfig(
                "glScissor: width and height must be non-negative",
            ));
        }
        self.scissor_rect = [x, y, width, height];
        Ok(())
    }

    #[must_use]
    pub const fn scissor_rect(&self) -> [i32; 4] {
        self.scissor_rect
    }

    pub fn point_size(&mut self, size: f32) -> Result<()> {
        self.not_in_immediate("glPointSize")?;
        let size = finite_f32(size, "glPointSize")?;
        if size <= 0.0 {
            return Err(NexError::InvalidConfig(
                "glPointSize: size must be positive",
            ));
        }
        self.point_size = size;
        Ok(())
    }

    #[must_use]
    pub const fn point_size_value(&self) -> f32 {
        self.point_size
    }

    pub fn line_width(&mut self, width: f32) -> Result<()> {
        self.not_in_immediate("glLineWidth")?;
        let width = finite_f32(width, "glLineWidth")?;
        if width <= 0.0 {
            return Err(NexError::InvalidConfig(
                "glLineWidth: width must be positive",
            ));
        }
        self.line_width = width;
        Ok(())
    }

    #[must_use]
    pub const fn line_width_value(&self) -> f32 {
        self.line_width
    }

    // -- fixed-function shading state ------------------------------------------

    /// `glShadeModel`: `GL_SMOOTH` is the CPU interpolation model;
    /// `GL_FLAT` has no equivalent and is unsupported.
    pub fn shade_model(&mut self, model_gl: u32) -> Result<()> {
        self.not_in_immediate("glShadeModel")?;
        match model_gl {
            gl::SMOOTH => {
                self.shade_model_smooth = true;
                Ok(())
            }
            gl::FLAT => Err(NexError::Unsupported(
                "glShadeModel(GL_FLAT): flat shading is not supported (the CPU pipeline interpolates, Gouraud); use GL_SMOOTH",
            )),
            other => Err(NexError::Graphics(format!(
                "glShadeModel: unknown token {other:#x} (expected GL_SMOOTH or GL_FLAT)"
            ))),
        }
    }

    #[must_use]
    pub const fn shade_model_smooth(&self) -> bool {
        self.shade_model_smooth
    }

    /// `glAlphaFunc`: stored (and validated) but only usable with alpha
    /// test disabled — enabling alpha test is unsupported (see `enable`).
    pub fn alpha_func(&mut self, func_gl: u32, reference: f32) -> Result<()> {
        self.not_in_immediate("glAlphaFunc")?;
        self.alpha_func = compare_from_gl(func_gl, "glAlphaFunc")?;
        self.alpha_ref = finite_f32(reference, "glAlphaFunc reference")?.clamp(0.0, 1.0);
        Ok(())
    }

    #[must_use]
    pub const fn alpha_func_value(&self) -> (ComparisonFunc, f32) {
        (self.alpha_func, self.alpha_ref)
    }

    /// `glFogf` for scalar fog parameters.
    pub fn fogf(&mut self, pname_gl: u32, value: f32) -> Result<()> {
        self.not_in_immediate("glFogf")?;
        let value = finite_f32(value, "glFogf")?;
        match pname_gl {
            gl::FOG_DENSITY => self.fog.density = value,
            gl::FOG_START => self.fog.start = value,
            gl::FOG_END => self.fog.end = value,
            gl::EXP | gl::EXP2 => self.fog.mode = pname_gl,
            _ => {
                return Err(NexError::Graphics(format!(
                    "glFogf: parameter {pname_gl:#x} is not a scalar fog parameter (use fogfv for GL_FOG_COLOR)"
                )));
            }
        }
        Ok(())
    }

    /// `glFogfv` (mode is an integer in `values[0]`).
    pub fn fogfv(&mut self, pname_gl: u32, values: &[f32]) -> Result<()> {
        self.not_in_immediate("glFogfv")?;
        match pname_gl {
            gl::FOG_COLOR => {
                self.fog.color = clamp01(read4(values, "glFogfv GL_FOG_COLOR")?);
                Ok(())
            }
            gl::FOG_MODE => {
                let mode = values.first().ok_or(NexError::InvalidConfig(
                    "glFogfv: GL_FOG_MODE requires one value",
                ))?;
                if !matches!(*mode as u32, x if x == gl::EXP || x == gl::EXP2 || x == gl::LINEAR) {
                    return Err(NexError::InvalidConfig(
                        "glFogfv: GL_FOG_MODE must be GL_EXP, GL_EXP2 or GL_LINEAR",
                    ));
                }
                #[allow(clippy::cast_possible_truncation)]
                {
                    self.fog.mode = *mode as u32;
                }
                Ok(())
            }
            gl::FOG_DENSITY | gl::FOG_START | gl::FOG_END => {
                let value = values.first().copied().ok_or(NexError::InvalidConfig(
                    "glFogfv: scalar fog parameter requires one value",
                ))?;
                self.fogf(pname_gl, value)
            }
            other => Err(NexError::Graphics(format!(
                "glFogfv: unknown fog parameter {other:#x}"
            ))),
        }
    }

    #[must_use]
    pub const fn fog_state(&self) -> FogState {
        self.fog
    }

    /// `glTexEnv` mode for the active texture unit (`glTexEnvi` shape).
    pub fn tex_envi(&mut self, target_gl: u32, pname_gl: u32, value: i32) -> Result<()> {
        self.not_in_immediate("glTexEnvi")?;
        if target_gl != gl::TEXTURE_ENV {
            return Err(NexError::Graphics(format!(
                "glTexEnvi: target {target_gl:#x} is not GL_TEXTURE_ENV"
            )));
        }
        match pname_gl {
            gl::TEXTURE_ENV_MODE => {
                #[allow(clippy::cast_sign_loss)]
                let token = value as u32;
                let mode = match token {
                    gl::MODULATE => TexEnvMode::Modulate,
                    gl::REPLACE => TexEnvMode::Replace,
                    gl::DECAL | gl::BLEND_ENV | gl::ADD | gl::COMBINE => {
                        return Err(NexError::Graphics(format!(
                            "glTexEnvi(GL_TEXTURE_ENV_MODE): mode {token:#x} is not supported (only GL_MODULATE and GL_REPLACE map to the CPU texture variants)"
                        )));
                    }
                    other => {
                        return Err(NexError::Graphics(format!(
                            "glTexEnvi(GL_TEXTURE_ENV_MODE): unknown mode token {other:#x}"
                        )));
                    }
                };
                self.texenv[self.active_texture_unit].mode = mode;
                Ok(())
            }
            other => Err(NexError::Graphics(format!(
                "glTexEnvi: parameter {other:#x} is not accepted here (use tex_env_color for GL_TEXTURE_ENV_COLOR)"
            ))),
        }
    }

    /// `glTexEnvf` for `GL_TEXTURE_ENV_COLOR` is routed through
    /// [`Self::tex_env_color`]; this entry point accepts the mode token as
    /// a float bit pattern only for the integer modes above.
    pub fn tex_envf(&mut self, target_gl: u32, pname_gl: u32, value: f32) -> Result<()> {
        if pname_gl == gl::TEXTURE_ENV_COLOR {
            return Err(NexError::InvalidConfig(
                "glTexEnvf(GL_TEXTURE_ENV_COLOR): use tex_env_color with four components",
            ));
        }
        #[allow(clippy::cast_possible_truncation)]
        self.tex_envi(target_gl, pname_gl, value as i32)
    }

    pub fn tex_env_color(&mut self, color: [f32; 4]) -> Result<()> {
        self.not_in_immediate("glTexEnv COLOR")?;
        let mut checked = [0.0f32; 4];
        for (slot, value) in checked.iter_mut().zip(color) {
            *slot = finite_f32(value, "glTexEnvColor")?;
        }
        self.texenv[self.active_texture_unit].color = clamp01(checked);
        Ok(())
    }

    #[must_use]
    pub fn tex_env_mode(&self, unit: usize) -> TexEnvMode {
        self.texenv
            .get(unit)
            .map_or(TexEnvMode::Modulate, |env| env.mode)
    }

    /// `glLightf` (scalar light parameters).
    pub fn lightf(&mut self, light_gl: u32, pname_gl: u32, value: f32) -> Result<()> {
        self.not_in_immediate("glLightf")?;
        let value = finite_f32(value, "glLightf")?;
        self.light_scalar(light_gl, pname_gl, value)
    }

    /// `glLightfv` (vector light parameters).
    pub fn lightfv(&mut self, light_gl: u32, pname_gl: u32, values: &[f32]) -> Result<()> {
        self.not_in_immediate("glLightfv")?;
        self.validate_light0(light_gl)?;
        match pname_gl {
            gl::POSITION => {
                let pos = read4(values, "glLightfv GL_POSITION")?;
                if pos[3] != 0.0 {
                    return Err(NexError::Unsupported(
                        "glLightfv(GL_POSITION): positional lights (w != 0) are not supported; the CPU shader has one directional light (use w = 0)",
                    ));
                }
                if Vec3::new(pos[0], pos[1], pos[2]).length() <= 1e-8 {
                    return Err(NexError::InvalidConfig(
                        "glLightfv(GL_POSITION): directional light position must be non-zero",
                    ));
                }
                self.light0.position = pos;
                Ok(())
            }
            gl::AMBIENT => {
                self.light0.ambient = clamp01(read4(values, "glLightfv GL_AMBIENT")?);
                Ok(())
            }
            gl::DIFFUSE => {
                self.light0.diffuse = clamp01(read4(values, "glLightfv GL_DIFFUSE")?);
                Ok(())
            }
            gl::SPECULAR => {
                self.light0.specular = clamp01(read4(values, "glLightfv GL_SPECULAR")?);
                Ok(())
            }
            gl::SPOT_DIRECTION
            | gl::SPOT_EXPONENT
            | gl::SPOT_CUTOFF
            | gl::CONSTANT_ATTENUATION
            | gl::LINEAR_ATTENUATION
            | gl::QUADRATIC_ATTENUATION => Err(NexError::Unsupported(
                "glLightfv: spot / attenuation parameters are not supported (the CPU directional light has no cone or distance attenuation); spotlight behaviour must be baked guest-side",
            )),
            other => Err(NexError::Graphics(format!(
                "glLightfv: unknown light parameter {other:#x}"
            ))),
        }
    }

    fn light_scalar(&mut self, light_gl: u32, pname_gl: u32, value: f32) -> Result<()> {
        self.validate_light0(light_gl)?;
        match pname_gl {
            gl::SPOT_EXPONENT => {
                if value != 0.0 {
                    return Err(NexError::Unsupported(
                        "glLightf(GL_SPOT_EXPONENT): spotlights are not supported by the CPU directional light",
                    ));
                }
                Ok(())
            }
            gl::SPOT_CUTOFF => {
                if value != 180.0 {
                    return Err(NexError::Unsupported(
                        "glLightf(GL_SPOT_CUTOFF): spotlights are not supported by the CPU directional light (only the 180-degree default is a no-op)",
                    ));
                }
                Ok(())
            }
            gl::CONSTANT_ATTENUATION => {
                if value != 1.0 {
                    return Err(NexError::Unsupported(
                        "glLightf(GL_CONSTANT_ATTENUATION): distance attenuation is not supported by the CPU directional light",
                    ));
                }
                Ok(())
            }
            gl::LINEAR_ATTENUATION | gl::QUADRATIC_ATTENUATION => {
                if value != 0.0 {
                    return Err(NexError::Unsupported(
                        "glLightf: distance attenuation is not supported by the CPU directional light",
                    ));
                }
                Ok(())
            }
            other => Err(NexError::Graphics(format!(
                "glLightf: parameter {other:#x} is not a scalar light parameter (use lightfv for GL_POSITION/GL_AMBIENT/GL_DIFFUSE/GL_SPECULAR)"
            ))),
        }
    }

    /// Validate that `light_gl` is `GL_LIGHT0`; lights 1.. are a precise
    /// unsupported error and unknown tokens are invalid config.
    fn validate_light0(&self, light_gl: u32) -> Result<()> {
        if light_gl == gl::LIGHT0 {
            return Ok(());
        }
        if (gl::LIGHT1..=0x4007).contains(&light_gl) {
            return Err(NexError::Unsupported(
                "OpenGL lights: only GL_LIGHT0 is supported (lights 1..7 have no CPU shader slots); bake extra lights guest-side",
            ));
        }
        Err(NexError::Graphics(format!(
            "OpenGL light: unknown light token {light_gl:#x} (expected GL_LIGHT0)"
        )))
    }

    #[must_use]
    pub const fn light0(&self) -> LightState {
        self.light0
    }

    /// The engine directional light corresponding to `GL_LIGHT0`:
    /// direction is opposite the (directional) light position, colour and
    /// ambient come from the GL diffuse/ambient parameters. Apply with
    /// `GraphicsDevice::engine_mut().set_lighting(ctx.lighting())` when the
    /// guest changes the light (the lit shader reads the device light).
    #[must_use]
    pub fn lighting(&self) -> Lighting {
        let to_light = Vec3::new(
            self.light0.position[0],
            self.light0.position[1],
            self.light0.position[2],
        );
        let direction = if to_light.length() > 1e-8 {
            -to_light.normalize()
        } else {
            Vec3::new(-0.5, -1.0, -0.3).normalize()
        };
        Lighting {
            light: DirectionalLight {
                direction,
                color: Rgba8::from_f32(
                    self.light0.diffuse[0],
                    self.light0.diffuse[1],
                    self.light0.diffuse[2],
                    self.light0.diffuse[3],
                ),
                ambient: Rgba8::from_f32(
                    self.light0.ambient[0],
                    self.light0.ambient[1],
                    self.light0.ambient[2],
                    self.light0.ambient[3],
                ),
            },
        }
    }

    /// `glMaterialf` (scalar: shininess).
    pub fn materialf(&mut self, face_gl: u32, pname_gl: u32, value: f32) -> Result<()> {
        self.not_in_immediate("glMaterialf")?;
        let face = Face::from_gl(face_gl)?;
        if face == Face::Back {
            return Err(NexError::Unsupported(
                "glMaterialf: separate GL_BACK materials are not supported (the CPU shader is single-sided); use GL_FRONT or GL_FRONT_AND_BACK",
            ));
        }
        let value = finite_f32(value, "glMaterialf")?;
        match pname_gl {
            gl::SHININESS => {
                self.material.shininess = value.clamp(0.0, 128.0);
                Ok(())
            }
            other => Err(NexError::Graphics(format!(
                "glMaterialf: parameter {other:#x} is not a scalar material parameter (use materialfv)"
            ))),
        }
    }

    /// `glMaterialfv` (ambient/diffuse/specular/emission).
    pub fn materialfv(&mut self, face_gl: u32, pname_gl: u32, values: &[f32]) -> Result<()> {
        self.not_in_immediate("glMaterialfv")?;
        let face = Face::from_gl(face_gl)?;
        if face == Face::Back {
            return Err(NexError::Unsupported(
                "glMaterialfv: separate GL_BACK materials are not supported (the CPU shader is single-sided); use GL_FRONT or GL_FRONT_AND_BACK",
            ));
        }
        let color = clamp01(read4(values, "glMaterialfv")?);
        match pname_gl {
            gl::AMBIENT => self.material.ambient = color,
            gl::DIFFUSE => self.material.diffuse = color,
            gl::SPECULAR => self.material.specular = color,
            gl::EMISSION => self.material.emission = color,
            gl::AMBIENT_AND_DIFFUSE => {
                self.material.ambient = color;
                self.material.diffuse = color;
            }
            other => {
                return Err(NexError::Graphics(format!(
                    "glMaterialfv: unknown material parameter {other:#x}"
                )));
            }
        }
        Ok(())
    }

    #[must_use]
    pub const fn material(&self) -> MaterialState {
        self.material
    }

    /// `glColorMaterial(face, mode)`: the mode must name a component the
    /// CPU vertex colour can carry (diffuse / ambient-and-diffuse).
    pub fn color_material(&mut self, face_gl: u32, mode_gl: u32) -> Result<()> {
        self.not_in_immediate("glColorMaterial")?;
        let face = Face::from_gl(face_gl)?;
        if face == Face::Back {
            return Err(NexError::Unsupported(
                "glColorMaterial(GL_BACK, ..): separate back-face colour material is not supported; use GL_FRONT or GL_FRONT_AND_BACK",
            ));
        }
        match mode_gl {
            gl::DIFFUSE | gl::AMBIENT_AND_DIFFUSE => {
                self.color_material_face = face;
                self.color_material_mode = mode_gl;
                Ok(())
            }
            gl::AMBIENT | gl::SPECULAR | gl::EMISSION => Err(NexError::Unsupported(
                "glColorMaterial: ambient/specular/emission colour-material modes are not supported (vertex colour can only carry the diffuse component on the CPU shader)",
            )),
            other => Err(NexError::Graphics(format!(
                "glColorMaterial: unknown mode token {other:#x}"
            ))),
        }
    }

    #[must_use]
    pub const fn color_material_face(&self) -> Face {
        self.color_material_face
    }

    fn color_material_diffuse_active(&self) -> bool {
        self.color_material_enabled
            && matches!(
                self.color_material_mode,
                gl::DIFFUSE | gl::AMBIENT_AND_DIFFUSE
            )
    }

    /// `glTexGen*`: coordinate generation has no CPU equivalent.
    pub fn tex_gen(&mut self, coord_gl: u32, pname_gl: u32, mode_gl: u32) -> Result<()> {
        let _ = (coord_gl, pname_gl, mode_gl);
        Err(NexError::Unsupported(
            "glTexGen: texture coordinate generation is not supported by the CPU pipeline; supply explicit texcoords (glTexCoord / arrays) guest-side",
        ))
    }

    // -- draw lowering -----------------------------------------------------------

    fn not_in_draw(&self, what: &str) -> Result<()> {
        if self.immediate.is_some() {
            return Err(NexError::Graphics(format!(
                "{what}: draw calls are not allowed between glBegin and glEnd"
            )));
        }
        Ok(())
    }

    fn prepare_draw(&self, what: &str, mode_gl: u32) -> Result<PrimitiveMode> {
        self.not_in_draw(what)?;
        let mode = PrimitiveMode::from_gl(mode_gl)?;
        if self.active_texture_unit != 0 && self.texture_2d_enabled[self.active_texture_unit] {
            return Err(NexError::Graphics(format!(
                "{what}: textured draws on active texture unit {} are not supported (the CPU vertex/texture slot is unit 0); switch to GL_TEXTURE0 guest-side",
                self.active_texture_unit
            )));
        }
        Ok(mode)
    }

    /// Count/mode shape validation done *before* any state fold is emitted,
    /// so a rejected draw never consumes the pending fold sync.
    fn validate_count(mode: PrimitiveMode, count: usize) -> Result<()> {
        match mode {
            PrimitiveMode::Triangles if count % 3 != 0 => Err(NexError::Graphics(format!(
                "OpenGL TRIANGLES draw: vertex/index count {count} is not a multiple of 3"
            ))),
            PrimitiveMode::Lines if count % 2 != 0 => Err(NexError::Graphics(format!(
                "OpenGL LINES draw: vertex/index count {count} is not even"
            ))),
            _ => Ok(()),
        }
    }

    fn scissor_ndc(&self) -> (f32, f32, f32, f32) {
        let sw = self.surface_width as f32;
        let sh = self.surface_height as f32;
        let sx0 = 2.0 * self.scissor_rect[0] as f32 / sw - 1.0;
        let sy0 = 2.0 * self.scissor_rect[1] as f32 / sh - 1.0;
        (
            sx0,
            sx0 + 2.0 * self.scissor_rect[2] as f32 / sw,
            sy0,
            sy0 + 2.0 * self.scissor_rect[3] as f32 / sh,
        )
    }

    fn plane_count(&self) -> usize {
        if self.scissor_enabled { 10 } else { 6 }
    }

    fn plane_dist(&self, plane: usize, p: Vec4) -> f32 {
        match plane {
            0 => p.x + p.w,
            1 => p.w - p.x,
            2 => p.y + p.w,
            3 => p.w - p.y,
            4 => p.z + p.w,
            5 => p.w - p.z,
            6 => {
                let (sx0, _, _, _) = self.scissor_ndc();
                p.x - sx0 * p.w
            }
            7 => {
                let (_, sx1, _, _) = self.scissor_ndc();
                sx1 * p.w - p.x
            }
            8 => {
                let (_, _, sy0, _) = self.scissor_ndc();
                p.y - sy0 * p.w
            }
            _ => {
                let (_, _, _, sy1) = self.scissor_ndc();
                sy1 * p.w - p.y
            }
        }
    }

    fn clip_polygon(&self, mut poly: Vec<ClipVert>) -> Vec<ClipVert> {
        for plane in 0..self.plane_count() {
            if poly.is_empty() {
                break;
            }
            let input = core::mem::take(&mut poly);
            let mut previous = *input.last().unwrap_or(&input[0]);
            let mut previous_dist = self.plane_dist(plane, previous.pos);
            for vertex in &input {
                let dist = self.plane_dist(plane, vertex.pos);
                if dist >= 0.0 {
                    if previous_dist < 0.0 {
                        let t = previous_dist / (previous_dist - dist);
                        poly.push(ClipVert::lerp(previous, *vertex, t));
                    }
                    poly.push(*vertex);
                } else if previous_dist >= 0.0 {
                    let t = previous_dist / (previous_dist - dist);
                    poly.push(ClipVert::lerp(previous, *vertex, t));
                }
                previous = *vertex;
                previous_dist = dist;
            }
        }
        poly
    }

    fn clip_segment(&self, mut a: ClipVert, mut b: ClipVert) -> Option<(ClipVert, ClipVert)> {
        for plane in 0..self.plane_count() {
            let da = self.plane_dist(plane, a.pos);
            let db = self.plane_dist(plane, b.pos);
            if da < 0.0 && db < 0.0 {
                return None;
            }
            if da < 0.0 {
                let t = da / (da - db);
                a = ClipVert::lerp(a, b, t);
            } else if db < 0.0 {
                let t = db / (da - db);
                b = ClipVert::lerp(a, b, t);
            }
        }
        Some((a, b))
    }

    fn inside_all_planes(&self, pos: Vec4) -> bool {
        (0..self.plane_count()).all(|plane| self.plane_dist(plane, pos) >= 0.0)
    }

    fn placement(&self) -> Placement {
        let cam = &self.camera;
        let mut forward = (cam.target - cam.position).normalize();
        if forward == Vec3::ZERO {
            forward = Vec3::new(0.0, 0.0, -1.0);
        }
        let mut right = forward.cross(cam.up).normalize();
        if right == Vec3::ZERO {
            right = Vec3::new(1.0, 0.0, 0.0);
        }
        let mut up = right.cross(forward).normalize();
        if up == Vec3::ZERO {
            up = Vec3::new(0.0, 1.0, 0.0);
        }
        let inverse = |v: f32| {
            if v.is_finite() && v.abs() > 1e-12 {
                1.0 / v
            } else {
                1.0
            }
        };
        Placement {
            position: cam.position,
            forward,
            right,
            up,
            inv_proj_x: inverse(cam.proj.cols[0].x),
            inv_proj_y: inverse(cam.proj.cols[1].y),
        }
    }

    fn place(&self, placement: &Placement, clip: &ClipVert) -> Vertex {
        let w = clip.pos.w;
        let (ndc_x, ndc_y, uv, color, normal) = if w.is_finite() && w.abs() > 1e-12 {
            (
                clip.pos.x / w,
                clip.pos.y / w,
                Vec2::new(clip.uv[0] / w, clip.uv[1] / w),
                [
                    clip.color[0] / w,
                    clip.color[1] / w,
                    clip.color[2] / w,
                    clip.color[3] / w,
                ],
                clip.normal / w,
            )
        } else {
            (
                clip.pos.x,
                clip.pos.y,
                Vec2::new(clip.uv[0], clip.uv[1]),
                clip.color,
                clip.normal,
            )
        };
        let distance = if w.is_finite() {
            (self.depth_scale * w).max(0.0)
        } else {
            0.0
        };
        let position = placement.position
            + placement.forward * distance
            + placement.right * (ndc_x * distance * placement.inv_proj_x)
            + placement.up * (ndc_y * distance * placement.inv_proj_y);
        let normal = if normal.length() > 1e-8 {
            normal.normalize()
        } else {
            Vec3::new(0.0, 0.0, 1.0)
        };
        Vertex::new(
            position,
            normal,
            uv,
            Rgba8::from_f32(color[0], color[1], color[2], color[3]),
        )
    }

    /// Material variant + texture for the current fixed-function state.
    /// Returns `(material_key, texture, replace_mode)`.
    fn draw_material(&self) -> (u32, Option<u64>, bool) {
        let textured = self.texture_2d_enabled[self.active_texture_unit]
            && self.bound_textures[self.active_texture_unit].is_some();
        let texture = if textured {
            self.bound_textures[self.active_texture_unit]
        } else {
            None
        };
        let replace = textured && self.texenv[self.active_texture_unit].mode == TexEnvMode::Replace;
        let specular = self.material.specular[0] > 0.0
            || self.material.specular[1] > 0.0
            || self.material.specular[2] > 0.0;
        let light_specular = self.light0.specular[0] > 0.0
            || self.light0.specular[1] > 0.0
            || self.light0.specular[2] > 0.0;
        let variant = if self.lighting_enabled && self.light0_enabled {
            match (textured, specular && light_specular) {
                (true, true) => Variant::Lit1SpecTex,
                (true, false) => Variant::Lit1Tex,
                (false, true) => Variant::Lit1SpecTex,
                (false, false) => Variant::Lit1,
            }
        } else if textured {
            Variant::UnlitTex
        } else {
            Variant::Unlit
        };
        (MaterialKey::new(variant, 0).0, texture, replace)
    }

    /// Baked base colour for one raw vertex under the fixed-function state.
    fn baked_color(&self, raw: &RawVertex, replace: bool) -> [f32; 4] {
        let mut color = raw.color;
        if replace {
            return [1.0, 1.0, 1.0, color[3]];
        }
        if self.lighting_enabled && self.light0_enabled {
            if !self.color_material_diffuse_active() {
                for channel in 0..4 {
                    color[channel] *= self.material.diffuse[channel];
                }
            }
        } else if self.lighting_enabled {
            // Lighting on, no light enabled: ambient + emission only.
            for channel in 0..3 {
                let factor = self.material.ambient[channel] * self.light0.ambient[channel]
                    + self.material.emission[channel];
                color[channel] *= factor;
            }
        }
        clamp01(color)
    }

    /// Lower one primitive assembly to `(vertices, sequential indices,
    /// material, texture)`, or `None` when clipping removes everything.
    fn bake(
        &self,
        mode: PrimitiveMode,
        raw: &[RawVertex],
        order: &[u32],
    ) -> Result<Option<(Vec<Vertex>, Vec<u32>, u32, Option<u64>)>> {
        if raw.is_empty() || order.is_empty() {
            return Ok(None);
        }
        for &index in order {
            if index as usize >= raw.len() {
                return Err(NexError::Graphics(format!(
                    "OpenGL draw: index {index} is outside the vertex array of {} vertices",
                    raw.len()
                )));
            }
        }
        if self.viewport[2] <= 0 || self.viewport[3] <= 0 {
            return Ok(None);
        }
        if self.scissor_enabled && (self.scissor_rect[2] <= 0 || self.scissor_rect[3] <= 0) {
            return Ok(None);
        }
        Self::validate_count(mode, order.len())?;

        let (material, texture, replace) = self.draw_material();
        let mv = self.modelview.current();
        let mvp = self.projection.current().mul_mat(mv);
        let texmat = self.texture_matrices[self.active_texture_unit].current();

        // Viewport affine map in homogeneous space (NDC -> surface NDC).
        let sw = self.surface_width as f32;
        let sh = self.surface_height as f32;
        let ax = self.viewport[2] as f32 / sw;
        let bx = (2.0 * self.viewport[0] as f32 + self.viewport[2] as f32) / sw - 1.0;
        let ay = self.viewport[3] as f32 / sh;
        let by = (2.0 * self.viewport[1] as f32 + self.viewport[3] as f32) / sh - 1.0;

        let mut clips: Vec<ClipVert> = Vec::with_capacity(raw.len());
        for vertex in raw {
            let texcoord = texmat.transform_vec4(vertex.texcoord);
            let uv = if texcoord.w.is_finite() && texcoord.w.abs() > 1e-12 {
                Vec2::new(texcoord.x / texcoord.w, texcoord.y / texcoord.w)
            } else {
                Vec2::new(texcoord.x, texcoord.y)
            };
            let mut pos = mvp.transform_vec4(vertex.pos);
            pos.x = ax * pos.x + bx * pos.w;
            pos.y = ay * pos.y + by * pos.w;
            let eye = mv.transform_vec4(vertex.normal.to_vec4(0.0));
            let mut normal = Vec3::new(eye.x, eye.y, eye.z);
            if normal.length() <= 1e-12 {
                normal = vertex.normal;
            }
            let color = self.baked_color(vertex, replace);
            clips.push(ClipVert {
                pos,
                uv: [uv.x * pos.w, uv.y * pos.w],
                color: [
                    color[0] * pos.w,
                    color[1] * pos.w,
                    color[2] * pos.w,
                    color[3] * pos.w,
                ],
                normal: normal * pos.w,
            });
        }

        let mut out: Vec<ClipVert> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        let push_tri = |verts: &[ClipVert; 3], out: &mut Vec<ClipVert>, indices: &mut Vec<u32>| {
            #[allow(clippy::cast_possible_truncation)]
            let base = out.len() as u32;
            out.extend_from_slice(verts);
            indices.extend([base, base + 1, base + 2]);
        };
        let push_quad = |verts: &[ClipVert; 4], out: &mut Vec<ClipVert>, indices: &mut Vec<u32>| {
            #[allow(clippy::cast_possible_truncation)]
            let base = out.len() as u32;
            out.extend_from_slice(verts);
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        };

        if mode.is_triangles() {
            let expanded = expand_triangle_order(mode, order)?;
            for tri in expanded.chunks_exact(3) {
                let poly: Vec<ClipVert> = tri.iter().map(|&i| clips[i as usize]).collect();
                let clipped = self.clip_polygon(poly);
                // Fan-triangulate the clipped polygon (a clipped triangle
                // can gain a vertex, e.g. become a quad).
                for k in 1..clipped.len().saturating_sub(1) {
                    push_tri(
                        &[clipped[0], clipped[k], clipped[k + 1]],
                        &mut out,
                        &mut indices,
                    );
                }
            }
        } else if mode == PrimitiveMode::Points {
            let ps_x = self.point_size / sw;
            let ps_y = self.point_size / sh;
            for &index in order {
                let center = clips[index as usize];
                if !self.inside_all_planes(center.pos) {
                    continue;
                }
                let w = center.pos.w;
                let (cx, cy) = (center.pos.x / w, center.pos.y / w);
                let corner = |dx: f32, dy: f32| ClipVert {
                    pos: Vec4::new((cx + dx) * w, (cy + dy) * w, center.pos.z, w),
                    ..center
                };
                let quad = [
                    corner(-ps_x, -ps_y),
                    corner(ps_x, -ps_y),
                    corner(ps_x, ps_y),
                    corner(-ps_x, ps_y),
                ];
                push_quad(&quad, &mut out, &mut indices);
            }
        } else {
            // Line modes: clip each segment, expand to a pixel quad in NDC.
            let half = self.line_width * 0.5;
            for (ia, ib) in expand_line_segments(mode, order)? {
                let Some((a, b)) = self.clip_segment(clips[ia as usize], clips[ib as usize]) else {
                    continue;
                };
                if a.pos.w.abs() <= 1e-12 || b.pos.w.abs() <= 1e-12 {
                    continue;
                }
                let (ax_ndc, ay_ndc) = (a.pos.x / a.pos.w, a.pos.y / a.pos.w);
                let (bx_ndc, by_ndc) = (b.pos.x / b.pos.w, b.pos.y / b.pos.w);
                // Direction in surface pixels (y down), perpendicular there.
                let dir_px = Vec2::new((bx_ndc - ax_ndc) * sw * 0.5, -(by_ndc - ay_ndc) * sh * 0.5);
                let len = dir_px.length();
                let perp_px = if len > 1e-9 {
                    Vec2::new(-dir_px.y, dir_px.x) / len
                } else {
                    Vec2::new(0.0, 1.0)
                };
                let off = Vec2::new(perp_px.x * half * 2.0 / sw, -perp_px.y * half * 2.0 / sh);
                let corner = |base: &ClipVert, ndc: (f32, f32), sign: f32| ClipVert {
                    pos: Vec4::new(
                        (ndc.0 + sign * off.x) * base.pos.w,
                        (ndc.1 + sign * off.y) * base.pos.w,
                        base.pos.z,
                        base.pos.w,
                    ),
                    ..*base
                };
                let quad = [
                    corner(&a, (ax_ndc, ay_ndc), -1.0),
                    corner(&b, (bx_ndc, by_ndc), -1.0),
                    corner(&b, (bx_ndc, by_ndc), 1.0),
                    corner(&a, (ax_ndc, ay_ndc), 1.0),
                ];
                push_quad(&quad, &mut out, &mut indices);
            }
        }

        if indices.len() < 3 {
            return Ok(None);
        }
        let placement = self.placement();
        let vertices: Vec<Vertex> = out
            .iter()
            .map(|clip| self.place(&placement, clip))
            .collect();
        Ok(Some((vertices, indices, material, texture)))
    }

    fn finish_draw(
        &mut self,
        mode: PrimitiveMode,
        raw: Vec<RawVertex>,
        order: &[u32],
        instances: usize,
    ) -> Result<Vec<D3DCommand>> {
        // Bake first: a shape error must not consume the state-fold sync.
        let baked = self.bake(mode, &raw, order)?;
        let mut commands = self.state_folds();
        let Some((vertices, indices, material, texture)) = baked else {
            return Ok(commands);
        };
        if instances == 0 {
            return Ok(commands);
        }
        let total = vertices
            .len()
            .checked_mul(instances)
            .ok_or(NexError::InvalidConfig(
                "OpenGL instanced draw: expanded vertex count overflows",
            ))?;
        if total > MAX_LOWERED_VERTICES {
            return Err(NexError::Graphics(format!(
                "OpenGL instanced draw: expanding {instances} instance(s) of {} vertices exceeds the {MAX_LOWERED_VERTICES}-vertex lowered cap",
                vertices.len()
            )));
        }
        let (vertices, indices) = if instances == 1 {
            (vertices, indices)
        } else {
            let mut all_vertices = Vec::with_capacity(total);
            let mut all_indices = Vec::with_capacity(indices.len() * instances);
            for copy in 0..instances {
                #[allow(clippy::cast_possible_truncation)]
                let base = (copy * vertices.len()) as u32;
                all_indices.extend(indices.iter().map(|index| base + index));
                all_vertices.extend_from_slice(&vertices);
            }
            (all_vertices, all_indices)
        };
        commands.push(D3DCommand::DrawTriangles {
            vertices,
            indices,
            material,
            texture,
        });
        Ok(commands)
    }

    fn raw_from_vertices(vertices: &[Vertex]) -> Vec<RawVertex> {
        vertices.iter().map(RawVertex::from_engine).collect()
    }

    fn check_range(what: &str, first: u32, count: u32, available: usize) -> Result<()> {
        let end = first.checked_add(count).ok_or(NexError::Graphics(format!(
            "{what}: first + count overflows"
        )))?;
        if end as usize > available {
            return Err(NexError::Graphics(format!(
                "{what}: range {first}..{end} exceeds the vertex array of {available} vertices"
            )));
        }
        Ok(())
    }

    fn decode_counted(
        what: &str,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
    ) -> Result<Vec<u32>> {
        let needed = (count as usize)
            .checked_mul(ty.size())
            .ok_or(NexError::Graphics(format!(
                "{what}: index byte count overflows"
            )))?;
        if index_bytes.len() < needed {
            return Err(NexError::Graphics(format!(
                "{what}: {} index data needs {needed} bytes for {count} indices but only {} are available",
                ty.name(),
                index_bytes.len()
            )));
        }
        decode_gl_indices(&index_bytes[..needed], ty)
    }

    fn check_order(what: &str, order: &[u32], available: usize) -> Result<()> {
        if let Some(&bad) = order.iter().find(|&&index| index as usize >= available) {
            return Err(NexError::Graphics(format!(
                "{what}: index {bad} is outside the vertex array of {available} vertices"
            )));
        }
        Ok(())
    }

    fn apply_base(
        what: &str,
        order: &[u32],
        base_vertex: i32,
        available: usize,
    ) -> Result<Vec<u32>> {
        let mut out = Vec::with_capacity(order.len());
        for &raw_index in order {
            let effective = i64::from(base_vertex) + i64::from(raw_index);
            if effective < 0 || effective as usize >= available {
                return Err(NexError::Graphics(format!(
                    "{what}: base vertex {base_vertex} + index {raw_index} = {effective} is outside the vertex array of {available} vertices"
                )));
            }
            #[allow(clippy::cast_possible_truncation)]
            out.push(effective as u32);
        }
        Ok(out)
    }

    /// `glDrawArrays(mode, first, count)` over engine vertices.
    pub fn draw_arrays(
        &mut self,
        mode_gl: u32,
        first: u32,
        count: u32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawArrays", mode_gl)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, count as usize)?;
        Self::check_range("glDrawArrays", first, count, vertices.len())?;
        #[allow(clippy::cast_possible_truncation)]
        let raw = Self::raw_from_vertices(&vertices[first as usize..(first + count) as usize]);
        let order: Vec<u32> = (0..count).collect();
        self.finish_draw(mode, raw, &order, 1)
    }

    /// `glDrawArraysInstanced(mode, first, count, instance_count)`.
    pub fn draw_arrays_instanced(
        &mut self,
        mode_gl: u32,
        first: u32,
        count: u32,
        instance_count: u32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawArraysInstanced", mode_gl)?;
        if count == 0 || instance_count == 0 {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, count as usize)?;
        Self::check_range("glDrawArraysInstanced", first, count, vertices.len())?;
        #[allow(clippy::cast_possible_truncation)]
        let raw = Self::raw_from_vertices(&vertices[first as usize..(first + count) as usize]);
        let order: Vec<u32> = (0..count).collect();
        self.finish_draw(mode, raw, &order, instance_count as usize)
    }

    /// `glDrawElements(mode, count, indices, type)`; `index_bytes` must hold
    /// at least `count` elements of `ty` (extra trailing bytes are ignored,
    /// as with a guest buffer).
    pub fn draw_elements(
        &mut self,
        mode_gl: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawElements", mode_gl)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, count as usize)?;
        let order = Self::decode_counted("glDrawElements", count, index_bytes, ty)?;
        Self::check_order("glDrawElements", &order, vertices.len())?;
        self.finish_draw(mode, Self::raw_from_vertices(vertices), &order, 1)
    }

    /// Typed-index convenience form of [`Self::draw_elements`].
    pub fn draw_elements_u32(
        &mut self,
        mode_gl: u32,
        indices: &[u32],
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawElements", mode_gl)?;
        if indices.is_empty() {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, indices.len())?;
        Self::check_order("glDrawElements", indices, vertices.len())?;
        self.finish_draw(mode, Self::raw_from_vertices(vertices), indices, 1)
    }

    /// `glDrawElementsInstanced(mode, count, indices, type, instance_count)`.
    pub fn draw_elements_instanced(
        &mut self,
        mode_gl: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        instance_count: u32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawElementsInstanced", mode_gl)?;
        if count == 0 || instance_count == 0 {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, count as usize)?;
        let order = Self::decode_counted("glDrawElementsInstanced", count, index_bytes, ty)?;
        Self::check_order("glDrawElementsInstanced", &order, vertices.len())?;
        self.finish_draw(
            mode,
            Self::raw_from_vertices(vertices),
            &order,
            instance_count as usize,
        )
    }

    /// `glDrawRangeElements(mode, min, max, count, indices, type)`. Indices
    /// are validated against both `[min, max]` and the vertex array.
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
        let mode = self.prepare_draw("glDrawRangeElements", mode_gl)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        if min > max {
            return Err(NexError::Graphics(format!(
                "glDrawRangeElements: min {min} exceeds max {max}"
            )));
        }
        Self::validate_count(mode, count as usize)?;
        let order = Self::decode_counted("glDrawRangeElements", count, index_bytes, ty)?;
        if let Some(&bad) = order.iter().find(|&&index| index < min || index > max) {
            return Err(NexError::Graphics(format!(
                "glDrawRangeElements: index {bad} is outside the declared range {min}..={max}"
            )));
        }
        Self::check_order("glDrawRangeElements", &order, vertices.len())?;
        self.finish_draw(mode, Self::raw_from_vertices(vertices), &order, 1)
    }

    /// `glDrawElementsBaseVertex(mode, count, indices, type, basevertex)`.
    pub fn draw_elements_base_vertex(
        &mut self,
        mode_gl: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        base_vertex: i32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawElementsBaseVertex", mode_gl)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, count as usize)?;
        let decoded = Self::decode_counted("glDrawElementsBaseVertex", count, index_bytes, ty)?;
        let order = Self::apply_base(
            "glDrawElementsBaseVertex",
            &decoded,
            base_vertex,
            vertices.len(),
        )?;
        self.finish_draw(mode, Self::raw_from_vertices(vertices), &order, 1)
    }

    /// `glDrawElementsInstancedBaseVertex(.., instancecount, basevertex)`.
    pub fn draw_elements_instanced_base_vertex(
        &mut self,
        mode_gl: u32,
        count: u32,
        index_bytes: &[u8],
        ty: IndexType,
        instance_count: u32,
        base_vertex: i32,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        let mode = self.prepare_draw("glDrawElementsInstancedBaseVertex", mode_gl)?;
        if count == 0 || instance_count == 0 {
            return Ok(Vec::new());
        }
        Self::validate_count(mode, count as usize)?;
        let decoded =
            Self::decode_counted("glDrawElementsInstancedBaseVertex", count, index_bytes, ty)?;
        let order = Self::apply_base(
            "glDrawElementsInstancedBaseVertex",
            &decoded,
            base_vertex,
            vertices.len(),
        )?;
        self.finish_draw(
            mode,
            Self::raw_from_vertices(vertices),
            &order,
            instance_count as usize,
        )
    }

    /// `glMultiDrawArrays(mode, firsts, counts)`: one lowered draw per
    /// sub-draw, in guest order. All ranges are validated before any
    /// command is produced.
    pub fn draw_arrays_multi(
        &mut self,
        mode_gl: u32,
        firsts: &[i32],
        counts: &[u32],
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.prepare_draw("glMultiDrawArrays", mode_gl)?;
        if firsts.len() != counts.len() {
            return Err(NexError::Graphics(format!(
                "glMultiDrawArrays: {} firsts but {} counts",
                firsts.len(),
                counts.len()
            )));
        }
        for (&first, &count) in firsts.iter().zip(counts) {
            if first < 0 {
                return Err(NexError::Graphics(format!(
                    "glMultiDrawArrays: negative first {first}"
                )));
            }
            #[allow(clippy::cast_sign_loss)]
            Self::check_range("glMultiDrawArrays", first as u32, count, vertices.len())?;
        }
        let mut commands = Vec::new();
        for (&first, &count) in firsts.iter().zip(counts) {
            #[allow(clippy::cast_sign_loss)]
            commands.extend(self.draw_arrays(mode_gl, first as u32, count, vertices)?);
        }
        Ok(commands)
    }

    /// `glMultiDrawElements(mode, counts, indices, type)`: sub-draws consume
    /// the index stream sequentially. All sub-draws are decoded and
    /// validated before any command is produced.
    pub fn draw_elements_multi(
        &mut self,
        mode_gl: u32,
        counts: &[u32],
        index_bytes: &[u8],
        ty: IndexType,
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.prepare_draw("glMultiDrawElements", mode_gl)?;
        let mut orders: Vec<Vec<u32>> = Vec::with_capacity(counts.len());
        let mut offset = 0usize;
        for &count in counts {
            Self::validate_count(PrimitiveMode::from_gl(mode_gl)?, count as usize)?;
            let needed = (count as usize)
                .checked_mul(ty.size())
                .ok_or(NexError::InvalidConfig(
                    "glMultiDrawElements: index byte count overflows",
                ))?;
            let end = offset.checked_add(needed).ok_or(NexError::InvalidConfig(
                "glMultiDrawElements: index byte count overflows",
            ))?;
            if end > index_bytes.len() {
                return Err(NexError::Graphics(format!(
                    "glMultiDrawElements: sub-draws need {end} index bytes but only {} are available",
                    index_bytes.len()
                )));
            }
            let decoded = decode_gl_indices(&index_bytes[offset..end], ty)?;
            Self::check_order("glMultiDrawElements", &decoded, vertices.len())?;
            orders.push(decoded);
            offset = end;
        }
        let mut commands = Vec::new();
        for order in &orders {
            commands.extend(self.draw_elements_u32(mode_gl, order, vertices)?);
        }
        Ok(commands)
    }

    /// `glMultiDrawElementsBaseVertex(mode, counts, indices, type, basevertices)`.
    pub fn draw_elements_multi_base_vertex(
        &mut self,
        mode_gl: u32,
        counts: &[u32],
        index_bytes: &[u8],
        ty: IndexType,
        base_vertices: &[i32],
        vertices: &[Vertex],
    ) -> Result<Vec<D3DCommand>> {
        self.prepare_draw("glMultiDrawElementsBaseVertex", mode_gl)?;
        if counts.len() != base_vertices.len() {
            return Err(NexError::Graphics(format!(
                "glMultiDrawElementsBaseVertex: {} counts but {} base vertices",
                counts.len(),
                base_vertices.len()
            )));
        }
        let mut orders: Vec<Vec<u32>> = Vec::with_capacity(counts.len());
        let mut offset = 0usize;
        for (&count, &base) in counts.iter().zip(base_vertices) {
            Self::validate_count(PrimitiveMode::from_gl(mode_gl)?, count as usize)?;
            let needed = (count as usize)
                .checked_mul(ty.size())
                .ok_or(NexError::InvalidConfig(
                    "glMultiDrawElementsBaseVertex: index byte count overflows",
                ))?;
            let end = offset.checked_add(needed).ok_or(NexError::InvalidConfig(
                "glMultiDrawElementsBaseVertex: index byte count overflows",
            ))?;
            if end > index_bytes.len() {
                return Err(NexError::Graphics(format!(
                    "glMultiDrawElementsBaseVertex: sub-draws need {end} index bytes but only {} are available",
                    index_bytes.len()
                )));
            }
            let decoded = decode_gl_indices(&index_bytes[offset..end], ty)?;
            let order = Self::apply_base(
                "glMultiDrawElementsBaseVertex",
                &decoded,
                base,
                vertices.len(),
            )?;
            orders.push(order);
            offset = end;
        }
        let mut commands = Vec::new();
        for order in &orders {
            commands.extend(self.draw_elements_u32(mode_gl, order, vertices)?);
        }
        Ok(commands)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_state::StateUpdate as SU;
    use crate::{GraphicsApi, GraphicsDevice};
    use gfx_core::{Config, SurfaceFormat, ThreadPolicy, Tier};
    use gfx_tools::HeapSurface;

    fn ctx(width: u32, height: u32) -> GlContext {
        GlContext::new(width, height)
    }

    fn ortho_ctx(width: u32, height: u32) -> GlContext {
        let mut c = GlContext::new(width, height);
        c.set_matrix_mode(gl::PROJECTION).unwrap();
        c.load_identity().unwrap();
        c.ortho(-1.0, 1.0, -1.0, 1.0, -1.0, 1.0).unwrap();
        c.set_matrix_mode(gl::MODELVIEW).unwrap();
        c.load_identity().unwrap();
        c
    }

    fn vtx(x: f32, y: f32, z: f32, color: Rgba8) -> Vertex {
        Vertex::new(
            Vec3::new(x, y, z),
            Vec3::new(0.0, 0.0, 1.0),
            Vec2::new(0.0, 0.0),
            color,
        )
    }

    fn square() -> Vec<Vertex> {
        vec![
            vtx(-0.5, -0.5, 0.0, Rgba8::WHITE),
            vtx(0.5, -0.5, 0.0, Rgba8::WHITE),
            vtx(0.5, 0.5, 0.0, Rgba8::WHITE),
            vtx(-0.5, 0.5, 0.0, Rgba8::WHITE),
        ]
    }

    fn draws(commands: &[D3DCommand]) -> Vec<(&Vec<Vertex>, &Vec<u32>, &u32, &Option<u64>)> {
        commands
            .iter()
            .filter_map(|cmd| match cmd {
                D3DCommand::DrawTriangles {
                    vertices,
                    indices,
                    material,
                    texture,
                } => Some((vertices, indices, material, texture)),
                _ => None,
            })
            .collect()
    }

    fn only_draw(commands: &[D3DCommand]) -> (&Vec<Vertex>, &Vec<u32>, &u32, &Option<u64>) {
        let found = draws(commands);
        assert_eq!(found.len(), 1, "expected one draw in {commands:?}");
        found[0]
    }

    fn ndcs(ctx: &GlContext, vertices: &[Vertex]) -> Vec<(f32, f32)> {
        vertices
            .iter()
            .map(|v| {
                let ndc = ctx.camera().world_to_ndc(v.position);
                (ndc.x, ndc.y)
            })
            .collect()
    }

    fn assert_close(a: f32, b: f32, what: &str) {
        assert!((a - b).abs() < 1e-4, "{what}: {a} != {b}");
    }

    #[test]
    fn matrix_translate_scale_compose_postmultiplied() {
        let mut c = ctx(64, 64);
        c.translate(10.0, 0.0, 0.0).unwrap();
        c.scale(2.0, 2.0, 2.0).unwrap();
        let p = c.matrix().transform_point(Vec3::new(1.0, 0.0, 0.0));
        assert_close(p.x, 12.0, "translate*scale x");
        assert_close(p.y, 0.0, "translate*scale y");
    }

    #[test]
    fn matrix_push_pop_and_limits() {
        let mut c = ctx(64, 64);
        c.translate(1.0, 0.0, 0.0).unwrap();
        c.push_matrix().unwrap();
        assert_eq!(c.stack_depth(MatrixMode::Modelview), 2);
        c.translate(1.0, 0.0, 0.0).unwrap();
        assert_close(
            c.matrix().transform_point(Vec3::ZERO).x,
            2.0,
            "pushed translate",
        );
        c.pop_matrix().unwrap();
        assert_close(
            c.matrix().transform_point(Vec3::ZERO).x,
            1.0,
            "popped translate",
        );
        assert!(c.pop_matrix().is_err(), "pop at base must fail");

        // Projection stack limit is 2 (compatibility profile guarantee).
        c.set_matrix_mode(gl::PROJECTION).unwrap();
        c.push_matrix().unwrap();
        assert!(c.push_matrix().is_err(), "projection overflow must fail");
        assert_eq!(c.stack_depth(MatrixMode::Projection), 2);
    }

    #[test]
    fn matrix_ortho_frustum_perspective_rotate() {
        let mut c = ctx(64, 64);
        c.set_matrix_mode(gl::PROJECTION).unwrap();
        c.ortho(0.0, 100.0, 0.0, 100.0, -1.0, 1.0).unwrap();
        let p = c.matrix().transform_point(Vec3::new(50.0, 50.0, 0.0));
        assert_close(p.x, 0.0, "ortho centre x");
        assert_close(p.y, 0.0, "ortho centre y");
        assert!(c.ortho(0.0, 0.0, 0.0, 1.0, -1.0, 1.0).is_err());

        c.load_identity().unwrap();
        c.frustum(-1.0, 1.0, -1.0, 1.0, 1.0, 10.0).unwrap();
        let clip = c.matrix().transform_vec4(Vec4::new(0.0, 0.0, -1.0, 1.0));
        assert_close(clip.z / clip.w, -1.0, "frustum near z");

        c.load_identity().unwrap();
        c.perspective(60.0, 1.0, 0.1, 100.0).unwrap();
        let clip = c.matrix().transform_vec4(Vec4::new(0.0, 0.0, -1.0, 1.0));
        assert!(clip.w > 0.0, "perspective w");
        assert!(c.perspective(180.0, 1.0, 0.1, 100.0).is_err());

        c.set_matrix_mode(gl::MODELVIEW).unwrap();
        c.load_identity().unwrap();
        c.rotate(90.0, 0.0, 0.0, 1.0).unwrap();
        let p = c.matrix().transform_point(Vec3::new(1.0, 0.0, 0.0));
        assert_close(p.x, 0.0, "rotate90 x");
        assert_close(p.y, 1.0, "rotate90 y");
        assert!(c.rotate(10.0, 0.0, 0.0, 0.0).is_err(), "zero axis");
    }

    #[test]
    fn matrix_load_mult_column_major() {
        let mut c = ctx(64, 64);
        let mut values = [0.0f32; 16];
        values[12] = 5.0; // column-major translation x
        values[0] = 1.0;
        values[5] = 1.0;
        values[10] = 1.0;
        values[15] = 1.0;
        c.load_matrix(&values).unwrap();
        assert_close(
            c.matrix().transform_point(Vec3::new(1.0, 2.0, 3.0)).x,
            6.0,
            "load translation",
        );
        // mult by scale2: current * S, point -> T*(S*p)
        let mut scale = [0.0f32; 16];
        scale[0] = 2.0;
        scale[5] = 2.0;
        scale[10] = 2.0;
        scale[15] = 1.0;
        c.mult_matrix(&scale).unwrap();
        assert_close(
            c.matrix().transform_point(Vec3::new(1.0, 0.0, 0.0)).x,
            7.0,
            "mult scale",
        );
    }

    #[test]
    fn immediate_capture_and_errors() {
        let mut c = ortho_ctx(64, 64);
        assert!(c.vertex3f(0.0, 0.0, 0.0).is_err(), "vertex outside begin");
        assert!(c.end().is_err(), "end without begin");
        c.color3f(1.0, 0.0, 0.0).unwrap(); // legal outside begin
        c.begin(gl::TRIANGLES).unwrap();
        assert!(c.begin(gl::TRIANGLES).is_err(), "nested begin");
        assert!(c.translate(1.0, 0.0, 0.0).is_err(), "matrix inside begin");
        c.tex_coord2f(0.25, 0.75).unwrap();
        c.normal3f(0.0, 2.0, 0.0).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        assert_eq!(c.captured_count(), 3);
        let commands = c.end().unwrap();
        let (vertices, indices, material, texture) = only_draw(&commands);
        assert_eq!(vertices.len(), 3);
        assert_eq!(indices, &vec![0, 1, 2]);
        assert_eq!(*material, MaterialKey::new(Variant::Unlit, 0).0);
        assert_eq!(*texture, None);
        for vertex in vertices {
            assert_eq!(vertex.color, Rgba8::RED);
            assert_close(vertex.uv.x, 0.25, "captured u");
            assert_close(vertex.uv.y, 0.75, "captured v");
            assert_close(vertex.normal.y, 1.0, "normal normalised");
        }
        // Placement round-trips back to the GL NDC points.
        let points = ndcs(&c, vertices);
        assert_close(points[0].0, -0.5, "ndc0 x");
        assert_close(points[0].1, -0.5, "ndc0 y");
        assert_close(points[2].1, 0.5, "ndc2 y");
        // Exact placed position for the first vertex on the default camera.
        assert_close(vertices[0].position.x, -0.288_675_13, "placed x");
        assert_close(vertices[0].position.z, 4.0, "placed z");
    }

    #[test]
    fn immediate_modelview_and_texture_matrix_bake() {
        let mut c = ortho_ctx(64, 64);
        c.set_matrix_mode(gl::TEXTURE).unwrap();
        c.scale(2.0, 1.0, 1.0).unwrap();
        c.set_matrix_mode(gl::MODELVIEW).unwrap();
        c.translate(0.5, 0.0, 0.0).unwrap();
        c.begin(gl::TRIANGLES).unwrap();
        c.tex_coord2f(0.25, 0.5).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        let commands = c.end().unwrap();
        let (vertices, _, _, _) = only_draw(&commands);
        assert_close(vertices[0].uv.x, 0.5, "texture matrix u");
        assert_close(vertices[0].uv.y, 0.5, "texture matrix v");
        let points = ndcs(&c, vertices);
        assert_close(points[0].0, 0.0, "modelview shifted x");
    }

    #[test]
    fn draw_modes_expand() {
        assert_eq!(
            expand_triangle_order(PrimitiveMode::TriangleStrip, &[0, 1, 2, 3]).unwrap(),
            vec![0, 1, 2, 2, 1, 3]
        );
        assert_eq!(
            expand_triangle_order(PrimitiveMode::TriangleFan, &[0, 1, 2, 3]).unwrap(),
            vec![0, 1, 2, 0, 2, 3]
        );
        assert!(expand_triangle_order(PrimitiveMode::Lines, &[0, 1]).is_err());

        let mut c = ortho_ctx(64, 64);
        let verts = square();
        // Strip: two triangles, vertices duplicated per triangle.
        let commands = c.draw_arrays(gl::TRIANGLE_STRIP, 0, 4, &verts).unwrap();
        let (v, idx, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 6);
        assert_eq!(idx, &vec![0, 1, 2, 3, 4, 5]);
        let points = ndcs(&c, v);
        assert_close(points[3].0, 0.5, "strip tri2 follows winding");
        assert_close(points[3].1, 0.5, "strip tri2 y");
        assert_close(points[5].0, -0.5, "strip tri2 last x");

        // Fan.
        let commands = c.draw_arrays(gl::TRIANGLE_FAN, 0, 4, &verts).unwrap();
        let (v, idx, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 6);
        assert_eq!(idx.len(), 6);

        // Bad counts.
        assert!(c.draw_arrays(gl::TRIANGLES, 0, 4, &verts).is_err());
        assert!(c.draw_arrays(gl::LINES, 0, 3, &verts).is_err());
        assert!(c.draw_arrays(gl::TRIANGLES, 2, 3, &verts).is_err(), "range");

        // Line strip: 3 points -> 2 segments -> 2 quads = 8 verts / 4 tris.
        let three = &verts[..3];
        let commands = c.draw_arrays(gl::LINE_STRIP, 0, 3, three).unwrap();
        let (v, idx, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 8);
        assert_eq!(idx.len(), 12);

        // Line loop over the square: 4 segments.
        let commands = c.draw_arrays(gl::LINE_LOOP, 0, 4, &verts).unwrap();
        let (v, idx, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 16);
        assert_eq!(idx.len(), 24);

        // Points: one quad of point_size pixels.
        c.point_size(4.0).unwrap();
        let commands = c.draw_arrays(gl::POINTS, 0, 1, &verts[..1]).unwrap();
        let (v, idx, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 4);
        assert_eq!(idx, &vec![0, 1, 2, 0, 2, 3]);
        let points = ndcs(&c, v);
        let min_x = points.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
        let max_x = points.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
        assert_close(max_x - min_x, 0.125, "point quad ndc width");
    }

    #[test]
    fn adjacency_is_precise_unsupported() {
        for token in [
            gl::LINES_ADJACENCY,
            gl::LINE_STRIP_ADJACENCY,
            gl::TRIANGLES_ADJACENCY,
            gl::TRIANGLE_STRIP_ADJACENCY,
        ] {
            let err = PrimitiveMode::from_gl(token).unwrap_err();
            assert!(
                matches!(err, NexError::Unsupported(_)),
                "{err:?} {token:#x}"
            );
            assert!(err.to_string().contains("adjacency"), "{err}");
        }
        let mut c = ortho_ctx(64, 64);
        assert!(
            c.draw_arrays(gl::TRIANGLES_ADJACENCY, 0, 3, &square())
                .is_err()
        );
        assert!(c.begin(gl::LINES_ADJACENCY).is_err());
        assert!(PrimitiveMode::from_gl(0x7777).is_err());
    }

    #[test]
    fn indexed_draws_all_index_types_and_base_vertex() {
        let u16_bytes: Vec<u8> = [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
        assert_eq!(
            decode_gl_indices(&u16_bytes, IndexType::UnsignedShort).unwrap(),
            vec![0, 1, 2]
        );
        assert_eq!(
            decode_gl_indices(&[0u8, 1, 2], IndexType::UnsignedByte).unwrap(),
            vec![0, 1, 2]
        );
        let u32_bytes: Vec<u8> = [0u32, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
        assert_eq!(
            decode_gl_indices(&u32_bytes, IndexType::UnsignedInt).unwrap(),
            vec![0, 1, 2]
        );
        assert!(decode_gl_indices(&[1, 2, 3], IndexType::UnsignedShort).is_err());
        assert!(matches!(
            IndexType::from_gl(gl::SHORT),
            Err(NexError::Unsupported(_))
        ));

        let mut c = ortho_ctx(64, 64);
        let verts = square();
        for (bytes, ty) in [
            (&[0u8, 1, 2][..], IndexType::UnsignedByte),
            (&u16_bytes[..], IndexType::UnsignedShort),
            (&u32_bytes[..], IndexType::UnsignedInt),
        ] {
            let commands = c
                .draw_elements(gl::TRIANGLES, 3, bytes, ty, &verts)
                .unwrap();
            let (v, idx, _, _) = only_draw(&commands);
            assert_eq!(v.len(), 3);
            assert_eq!(idx, &vec![0, 1, 2]);
        }
        // Truncated / out of range.
        assert!(
            c.draw_elements(gl::TRIANGLES, 3, &[0u8, 1], IndexType::UnsignedByte, &verts)
                .is_err()
        );
        assert!(
            c.draw_elements(
                gl::TRIANGLES,
                3,
                &[0u8, 1, 9],
                IndexType::UnsignedByte,
                &verts
            )
            .is_err()
        );

        // Base vertex +1 over index (0,1,2) selects vertices 1,2,3.
        let commands = c
            .draw_elements_base_vertex(
                gl::TRIANGLES,
                3,
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                1,
                &verts,
            )
            .unwrap();
        let (v, _, _, _) = only_draw(&commands);
        let points = ndcs(&c, v);
        assert_close(points[0].0, 0.5, "base vertex first x");
        assert_close(points[2].0, -0.5, "base vertex last x");
        // Negative base bringing an index below zero is rejected.
        assert!(
            c.draw_elements_base_vertex(
                gl::TRIANGLES,
                3,
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                -1,
                &verts
            )
            .is_err()
        );
    }

    #[test]
    fn range_elements_validates_declared_range() {
        let mut c = ortho_ctx(64, 64);
        let verts = square();
        let commands = c
            .draw_range_elements(
                gl::TRIANGLES,
                1,
                3,
                3,
                &[1u8, 2, 3],
                IndexType::UnsignedByte,
                &verts,
            )
            .unwrap();
        assert_eq!(draws(&commands).len(), 1);
        let err = c
            .draw_range_elements(
                gl::TRIANGLES,
                0,
                1,
                3,
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                &verts,
            )
            .unwrap_err();
        assert!(err.to_string().contains("declared range"), "{err}");
        assert!(
            c.draw_range_elements(
                gl::TRIANGLES,
                3,
                1,
                3,
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                &verts
            )
            .is_err()
        );
    }

    #[test]
    fn instanced_and_multi_draws() {
        let mut c = ortho_ctx(64, 64);
        let verts = square();

        let commands = c
            .draw_arrays_instanced(gl::TRIANGLES, 0, 3, 2, &verts)
            .unwrap();
        let (v, idx, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 6);
        assert_eq!(idx, &vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(v[0].position, v[3].position);
        assert!(
            c.draw_arrays_instanced(gl::TRIANGLES, 0, 3, 0, &verts)
                .unwrap()
                .is_empty()
        );

        let commands = c
            .draw_elements_instanced(
                gl::TRIANGLES,
                3,
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                3,
                &verts,
            )
            .unwrap();
        let (v, _, _, _) = only_draw(&commands);
        assert_eq!(v.len(), 9);

        // Multi arrays: two sub-draws in guest order.
        let mut six = square();
        six.extend([
            vtx(-0.25, -0.25, 0.0, Rgba8::RED),
            vtx(0.25, -0.25, 0.0, Rgba8::RED),
            vtx(0.0, 0.25, 0.0, Rgba8::RED),
        ]);
        let commands = c
            .draw_arrays_multi(gl::TRIANGLES, &[0, 4], &[3, 3], &six)
            .unwrap();
        let found = draws(&commands);
        assert_eq!(found.len(), 2);
        let first_points = ndcs(&c, found[0].0);
        let second_points = ndcs(&c, found[1].0);
        assert_close(first_points[0].0, -0.5, "multi first subdraw");
        assert_close(second_points[0].0, -0.25, "multi second subdraw");

        // Multi elements consume the stream sequentially.
        let stream: Vec<u8> = [0u16, 1, 2, 4, 5, 6]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        let commands = c
            .draw_elements_multi(
                gl::TRIANGLES,
                &[3, 3],
                &stream,
                IndexType::UnsignedShort,
                &six,
            )
            .unwrap();
        assert_eq!(draws(&commands).len(), 2);

        // Multi base vertex.
        let commands = c
            .draw_elements_multi_base_vertex(
                gl::TRIANGLES,
                &[3],
                &[0u8, 1, 2],
                IndexType::UnsignedByte,
                &[1],
                &six,
            )
            .unwrap();
        assert_eq!(draws(&commands).len(), 1);
    }

    #[test]
    fn blend_depth_cull_folds_and_rejections() {
        let mut c = ctx(64, 64);
        // Blend fold on enable.
        let commands = c.enable(gl::BLEND).unwrap();
        assert!(
            commands.iter().any(|cmd| matches!(
                cmd,
                D3DCommand::SetState(SU::Blend(blend)) if blend.targets[0].enabled
            )),
            "{commands:?}"
        );
        assert!(c.is_enabled(gl::BLEND).unwrap());
        // Exotic factors while enabled: precise error, state untouched.
        assert!(c.blend_func(gl::ONE, gl::ZERO).is_err());
        assert!(c.is_enabled(gl::BLEND).unwrap());
        c.disable(gl::BLEND).unwrap();
        // Exotic while disabled is stored, then enabling fails transactionally.
        c.blend_func(gl::ONE, gl::ZERO).unwrap();
        assert!(c.enable(gl::BLEND).is_err());
        assert!(!c.is_enabled(gl::BLEND).unwrap());
        c.blend_func(gl::SRC_ALPHA, gl::ONE_MINUS_SRC_ALPHA)
            .unwrap();
        c.enable(gl::BLEND).unwrap();
        assert!(c.blend_equation(0x800A).is_err());

        // Depth: subset only.
        assert!(c.depth_func(gl::EQUAL).is_err());
        let commands = c.depth_func(gl::LEQUAL).unwrap();
        assert!(commands.iter().any(|cmd| matches!(
            cmd,
            D3DCommand::SetState(SU::DepthStencil(ds)) if ds.depth.func == ComparisonFunc::LessEqual
        )));
        assert!(matches!(c.depth_mask(false), Err(NexError::Unsupported(_))));
        c.depth_mask(true).unwrap();
        assert!(c.depth_range(0.0, 0.5).is_err());
        c.depth_range(0.0, 1.0).unwrap();

        // Cull: FRONT_AND_BACK is a precise unsupported.
        assert!(matches!(
            c.cull_face(gl::FRONT_AND_BACK),
            Err(NexError::Unsupported(_))
        ));
        c.cull_face(gl::FRONT).unwrap();
        c.enable(gl::CULL_FACE).unwrap();
        assert!(c.is_enabled(gl::CULL_FACE).unwrap());
        assert!(c.polygon_mode(gl::FRONT_AND_BACK, gl::LINE_MODE).is_err());
        c.polygon_mode(gl::FRONT_AND_BACK, gl::FILL).unwrap();
    }

    #[test]
    fn fog_alpha_shade_texenv_texgen_rejections() {
        let mut c = ctx(64, 64);
        assert!(matches!(c.enable(gl::FOG), Err(NexError::Unsupported(_))));
        assert!(matches!(
            c.enable(gl::ALPHA_TEST),
            Err(NexError::Unsupported(_))
        ));
        c.disable(gl::FOG).unwrap();
        c.fogf(gl::FOG_DENSITY, 0.25).unwrap();
        assert_close(c.fog_state().density, 0.25, "fog density stored");
        c.alpha_func(gl::GREATER, 0.5).unwrap();
        assert_eq!(c.alpha_func_value().0, ComparisonFunc::Greater);

        assert!(matches!(
            c.shade_model(gl::FLAT),
            Err(NexError::Unsupported(_))
        ));
        c.shade_model(gl::SMOOTH).unwrap();

        assert!(
            c.tex_envi(
                gl::TEXTURE_ENV,
                gl::TEXTURE_ENV_MODE,
                i32::try_from(gl::ADD).unwrap_or(0)
            )
            .is_err()
        );
        c.tex_envi(gl::TEXTURE_ENV, gl::TEXTURE_ENV_MODE, gl::REPLACE as i32)
            .unwrap();
        assert_eq!(c.tex_env_mode(0), TexEnvMode::Replace);

        assert!(matches!(
            c.tex_gen(gl::TEXTURE_GEN_S, 0x2400, 0x2400),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn light_and_material_mapping() {
        let mut c = ortho_ctx(64, 64);
        // Positional light and extra lights are precise unsupported.
        assert!(matches!(
            c.lightfv(gl::LIGHT0, gl::POSITION, &[0.0, 0.0, 1.0, 1.0]),
            Err(NexError::Unsupported(_))
        ));
        assert!(matches!(
            c.lightfv(gl::LIGHT1, gl::DIFFUSE, &[1.0, 1.0, 1.0, 1.0]),
            Err(NexError::Unsupported(_))
        ));
        c.lightfv(gl::LIGHT0, gl::POSITION, &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        c.lightfv(gl::LIGHT0, gl::DIFFUSE, &[1.0, 0.0, 0.0, 1.0])
            .unwrap();
        c.lightfv(gl::LIGHT0, gl::AMBIENT, &[0.2, 0.2, 0.2, 1.0])
            .unwrap();
        let lighting = c.lighting();
        assert_close(lighting.light.direction.x, -1.0, "light dir x");
        assert_eq!(lighting.light.color, Rgba8::RED);

        // Spot scalar non-default is unsupported.
        assert!(c.lightf(gl::LIGHT0, gl::SPOT_CUTOFF, 90.0).is_err());
        c.lightf(gl::LIGHT0, gl::SPOT_CUTOFF, 180.0).unwrap();

        // Material diffuse bakes into vertex colour under lighting.
        c.materialfv(gl::FRONT, gl::DIFFUSE, &[1.0, 0.0, 0.0, 1.0])
            .unwrap();
        assert!(
            c.materialfv(gl::BACK, gl::DIFFUSE, &[1.0, 0.0, 0.0, 1.0])
                .is_err()
        );
        c.enable(gl::LIGHTING).unwrap();
        c.enable(gl::LIGHT0).unwrap();
        c.begin(gl::TRIANGLES).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        let commands = c.end().unwrap();
        let (vertices, _, material, _) = only_draw(&commands);
        assert_eq!(vertices[0].color, Rgba8::RED);
        assert_eq!(*material, MaterialKey::new(Variant::Lit1, 0).0);

        // Colour material (diffuse) keeps the vertex colour instead.
        c.color_material(gl::FRONT, gl::AMBIENT_AND_DIFFUSE)
            .unwrap();
        c.enable(gl::COLOR_MATERIAL).unwrap();
        c.begin(gl::TRIANGLES).unwrap();
        c.color3f(0.0, 1.0, 0.0).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        let commands = c.end().unwrap();
        let (vertices, _, _, _) = only_draw(&commands);
        assert_eq!(vertices[0].color, Rgba8::GREEN);
        assert!(matches!(
            c.color_material(gl::FRONT, gl::SPECULAR),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn lighting_without_light0_bakes_ambient() {
        let mut c = ortho_ctx(64, 64);
        c.lightfv(gl::LIGHT0, gl::AMBIENT, &[1.0, 1.0, 1.0, 1.0])
            .unwrap();
        c.materialfv(gl::FRONT, gl::AMBIENT, &[1.0, 0.0, 0.0, 1.0])
            .unwrap();
        c.enable(gl::LIGHTING).unwrap();
        // GL_LIGHT0 stays disabled: ambient+emission only, unlit variant.
        c.begin(gl::TRIANGLES).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        let commands = c.end().unwrap();
        let (vertices, _, material, _) = only_draw(&commands);
        assert_eq!(*material, MaterialKey::new(Variant::Unlit, 0).0);
        assert!(vertices[0].color.r > 200, "{:?}", vertices[0].color);
        assert!(vertices[0].color.g < 60, "{:?}", vertices[0].color);
    }

    #[test]
    fn replace_texenv_forces_white_vertex_colour() {
        let mut c = ortho_ctx(64, 64);
        c.tex_envi(gl::TEXTURE_ENV, gl::TEXTURE_ENV_MODE, gl::REPLACE as i32)
            .unwrap();
        c.bind_texture(0, Some(12345)).unwrap();
        c.enable(gl::TEXTURE_2D).unwrap();
        c.begin(gl::TRIANGLES).unwrap();
        c.color3f(1.0, 0.0, 0.0).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        let commands = c.end().unwrap();
        let (vertices, _, material, texture) = only_draw(&commands);
        assert_eq!(*texture, Some(12345));
        assert_eq!(*material, MaterialKey::new(Variant::UnlitTex, 0).0);
        assert_eq!(vertices[0].color, Rgba8::WHITE);
    }

    #[test]
    fn viewport_and_scissor_are_baked() {
        // Right-half viewport: NDC x in [-1,1] lands in device NDC [0,1].
        let mut c = ortho_ctx(64, 64);
        c.viewport(32, 0, 32, 64).unwrap();
        let commands = c.draw_arrays(gl::TRIANGLES, 0, 3, &square()).unwrap();
        let (vertices, _, _, _) = only_draw(&commands);
        for point in ndcs(&c, vertices) {
            assert!(
                point.0 >= -1e-4 && point.0 <= 1.0001,
                "viewport bake {point:?}"
            );
        }

        // Scissor covering the left half clips the full-width triangle.
        let mut c = ortho_ctx(64, 64);
        c.scissor(0, 0, 32, 64).unwrap();
        c.enable(gl::SCISSOR_TEST).unwrap();
        let commands = c.draw_arrays(gl::TRIANGLES, 0, 3, &square()).unwrap();
        let (vertices, indices, _, _) = only_draw(&commands);
        assert!(!indices.is_empty());
        for point in ndcs(&c, vertices) {
            assert!(point.0 <= 1e-4, "scissor bake kept {point:?}");
        }
    }

    #[test]
    fn clipping_and_perspective_placement() {
        // Triangle crossing the left frustum edge is clipped, not dropped.
        let mut c = ortho_ctx(64, 64);
        let verts = vec![
            vtx(-2.0, -0.5, 0.0, Rgba8::WHITE),
            vtx(0.5, -0.5, 0.0, Rgba8::WHITE),
            vtx(0.5, 0.5, 0.0, Rgba8::WHITE),
        ];
        let commands = c.draw_arrays(gl::TRIANGLES, 0, 3, &verts).unwrap();
        let (vertices, indices, _, _) = only_draw(&commands);
        assert_eq!(indices.len() % 3, 0);
        assert!(indices.len() >= 6, "clipped quad becomes two triangles");
        for point in ndcs(&c, vertices) {
            assert!(point.0 >= -1.0001, "clipped x {point:?}");
        }

        // Perspective: centre maps to the centre, w is positive.
        let mut c = ctx(64, 64);
        c.set_matrix_mode(gl::PROJECTION).unwrap();
        c.perspective(60.0, 1.0, 0.1, 100.0).unwrap();
        c.set_matrix_mode(gl::MODELVIEW).unwrap();
        c.translate(0.0, 0.0, -5.0).unwrap();
        let verts = vec![
            vtx(-0.5, -0.5, 0.0, Rgba8::WHITE),
            vtx(0.5, -0.5, 0.0, Rgba8::WHITE),
            vtx(0.0, 0.0, 0.0, Rgba8::WHITE),
        ];
        let commands = c.draw_arrays(gl::TRIANGLES, 0, 3, &verts).unwrap();
        let (vertices, _, _, _) = only_draw(&commands);
        let points = ndcs(&c, vertices);
        assert_close(points[2].0, 0.0, "perspective centre x");
        assert_close(points[2].1, 0.0, "perspective centre y");
    }

    fn device(w: u32, h: u32) -> GraphicsDevice<HeapSurface> {
        let surface = HeapSurface::new(w, h, SurfaceFormat::Rgba8888);
        let mut config = Config::headless(w, h);
        config.tier = Tier::Q3;
        config.threads = ThreadPolicy::Single;
        GraphicsDevice::new(surface, config, GraphicsApi::D3D11).unwrap()
    }

    fn execute_all(dev: &mut GraphicsDevice<HeapSurface>, commands: Vec<D3DCommand>) {
        for command in commands {
            dev.execute(command).unwrap();
        }
    }

    #[test]
    fn end_to_end_triangle_reaches_pixels() {
        let mut dev = device(32, 32);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        let mut c = ortho_ctx(32, 32);
        c.begin(gl::TRIANGLES).unwrap();
        c.color3f(1.0, 0.0, 0.0).unwrap();
        c.vertex3f(-0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.5, -0.5, 0.0).unwrap();
        c.vertex3f(0.0, 0.5, 0.0).unwrap();
        execute_all(&mut dev, c.end().unwrap());
        let stats = dev.present().unwrap();
        assert!(stats.tris > 0, "triangle must reach the rasterizer");
        let pixels = dev.engine().surface().pixels_u32();
        assert_eq!(Rgba8::from_u32(pixels[16 * 32 + 16]), Rgba8::RED);
        assert_eq!(Rgba8::from_u32(pixels[0]), Rgba8::BLACK);
    }

    #[test]
    fn cull_face_pixel_behaviour() {
        // GL front (CCW) triangle with GL_CULL_FACE/GL_BACK must render;
        // the reversed (back-facing) winding must not.
        let winding = |reverse: bool| {
            let mut c = ortho_ctx(32, 32);
            c.enable(gl::CULL_FACE).unwrap();
            c.enable(gl::DEPTH_TEST).unwrap();
            c.begin(gl::TRIANGLES).unwrap();
            c.color3f(1.0, 0.0, 0.0).unwrap();
            let points = if reverse {
                [(-0.5f32, -0.5f32), (0.0, 0.5), (0.5, -0.5)]
            } else {
                [(-0.5f32, -0.5f32), (0.5, -0.5), (0.0, 0.5)]
            };
            for (x, y) in points {
                c.vertex3f(x, y, 0.0).unwrap();
            }
            c.end().unwrap()
        };

        let mut dev = device(32, 32);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        execute_all(&mut dev, winding(false));
        dev.present().unwrap();
        let pixels = dev.engine().surface().pixels_u32();
        assert_eq!(
            Rgba8::from_u32(pixels[16 * 32 + 16]),
            Rgba8::RED,
            "GL CCW front face must survive GL_BACK culling"
        );

        let mut dev = device(32, 32);
        dev.execute(D3DCommand::Clear {
            color: Rgba8::BLACK,
        })
        .unwrap();
        execute_all(&mut dev, winding(true));
        dev.present().unwrap();
        let pixels = dev.engine().surface().pixels_u32();
        assert_eq!(
            Rgba8::from_u32(pixels[16 * 32 + 16]),
            Rgba8::BLACK,
            "GL CW back face must be culled by GL_BACK"
        );
    }

    #[test]
    fn state_order_is_preserved_in_command_stream() {
        let mut c = ortho_ctx(64, 64);
        let mut stream: Vec<D3DCommand> = Vec::new();
        stream.extend(c.enable(gl::DEPTH_TEST).unwrap());
        stream.extend(c.draw_arrays(gl::TRIANGLES, 0, 3, &square()).unwrap());
        stream.extend(c.disable(gl::DEPTH_TEST).unwrap());
        stream.extend(c.draw_arrays(gl::TRIANGLES, 0, 3, &square()).unwrap());
        // Depth fold, draw, depth fold, draw — in that order.
        let kinds: Vec<&str> = stream
            .iter()
            .map(|cmd| match cmd {
                D3DCommand::SetState(SU::DepthStencil(_)) => "depth",
                D3DCommand::SetState(_) => "state",
                D3DCommand::DrawTriangles { .. } => "draw",
                _ => "other",
            })
            .collect();
        let depth_positions: Vec<usize> = kinds
            .iter()
            .enumerate()
            .filter(|(_, k)| **k == "depth")
            .map(|(i, _)| i)
            .collect();
        let draw_positions: Vec<usize> = kinds
            .iter()
            .enumerate()
            .filter(|(_, k)| **k == "draw")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(draw_positions.len(), 2);
        assert!(depth_positions[0] < draw_positions[0]);
        assert!(draw_positions[0] < depth_positions[1]);
        assert!(depth_positions[1] < draw_positions[1]);
        // The first fold enables the test, the second disables it.
        let depth_states: Vec<bool> = stream
            .iter()
            .filter_map(|cmd| match cmd {
                D3DCommand::SetState(SU::DepthStencil(ds)) => Some(ds.depth.test_enabled),
                _ => None,
            })
            .collect();
        assert_eq!(depth_states, vec![true, false]);
    }
}
