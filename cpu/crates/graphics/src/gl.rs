//! OpenGL guest compatibility surface (Phases 5–7 of
//! `OPENGL_COMPATIBILITY_PLAN.md`): textures/samplers (Phase 5), GLSL
//! shaders/programs lowered to `gfx_shade` material variants (Phase 6), and
//! framebuffers/renderbuffers over CPU images (Phase 7).
//!
//! This module is the shared vocabulary and object model. The operations are
//! split by topic:
//!
//! * [`crate::gl_tex`] — texture images, sub-images, copies, storage,
//!   mipmaps, texture/sampler parameters and CPU sampling.
//! * [`crate::gl_shader`] — the GLSL-subset compiler/linker, uniform and
//!   attribute reflection, uniform setters/getters, uniform blocks and the
//!   Cocos2d-x built-in shader sources.
//! * [`crate::gl_fbo`] — framebuffers, renderbuffers, completeness,
//!   `glBlitFramebuffer`, clears, readback and the (Phase-8-precursor)
//!   CPU triangle drawer used by the golden tests.
//!
//! Everything is CPU-side: there is no GPU shader compiler and no host GL
//! context. Work outside the supported subsets is rejected with a precise
//! [`GlError`] (a GL error code plus a message naming the offending enum /
//! format / construct and the nearest supported alternative) — never a
//! silent black texture or a wrong render.
//!
//! Coordinate conventions follow GL: texture row 0 and framebuffer row 0 are
//! the *bottom* row, and uploaded client data starts at the bottom-left.

use std::collections::{BTreeMap, HashMap, VecDeque};

use gfx_core::Rgba8;
use nexarch_common::NexError;

use crate::gl_fbo::{GlFramebuffer, GlRenderbuffer};
use crate::gl_shader::{GlProgram, GlShader};

// ---------------------------------------------------------------------------
// GL constants (values are the real Khronos assignments)
// ---------------------------------------------------------------------------

pub const GL_FALSE: u32 = 0;
pub const GL_TRUE: u32 = 1;

pub const GL_NO_ERROR: u32 = 0x0000;
pub const GL_INVALID_ENUM: u32 = 0x0500;
pub const GL_INVALID_VALUE: u32 = 0x0501;
pub const GL_INVALID_OPERATION: u32 = 0x0502;
pub const GL_OUT_OF_MEMORY: u32 = 0x0505;
pub const GL_INVALID_FRAMEBUFFER_OPERATION: u32 = 0x0506;

/// Texture targets.
pub const GL_TEXTURE_1D: u32 = 0x0DE0;
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
pub const GL_TEXTURE_3D: u32 = 0x806F;
pub const GL_TEXTURE_1D_ARRAY: u32 = 0x8DC0;
pub const GL_TEXTURE_2D_ARRAY: u32 = 0x8DC1;
pub const GL_TEXTURE_RECTANGLE: u32 = 0x84F5;
pub const GL_TEXTURE_BUFFER: u32 = 0x8C2A;
pub const GL_TEXTURE_CUBE_MAP: u32 = 0x8513;
pub const GL_TEXTURE_CUBE_MAP_POSITIVE_X: u32 = 0x8515;
pub const GL_TEXTURE_CUBE_MAP_NEGATIVE_X: u32 = 0x8516;
pub const GL_TEXTURE_CUBE_MAP_POSITIVE_Y: u32 = 0x8517;
pub const GL_TEXTURE_CUBE_MAP_NEGATIVE_Y: u32 = 0x8518;
pub const GL_TEXTURE_CUBE_MAP_POSITIVE_Z: u32 = 0x8519;
pub const GL_TEXTURE_CUBE_MAP_NEGATIVE_Z: u32 = 0x851A;
pub const GL_TEXTURE_2D_MULTISAMPLE: u32 = 0x9102;
pub const GL_TEXTURE_1D_MULTISAMPLE: u32 = 0x9100;

/// Filters.
pub const GL_NEAREST: u32 = 0x2600;
pub const GL_LINEAR: u32 = 0x2601;
pub const GL_NEAREST_MIPMAP_NEAREST: u32 = 0x2700;
pub const GL_LINEAR_MIPMAP_NEAREST: u32 = 0x2701;
pub const GL_NEAREST_MIPMAP_LINEAR: u32 = 0x2702;
pub const GL_LINEAR_MIPMAP_LINEAR: u32 = 0x2703;

/// Wrap modes.
pub const GL_CLAMP: u32 = 0x2900;
pub const GL_CLAMP_TO_EDGE: u32 = 0x812F;
pub const GL_CLAMP_TO_BORDER: u32 = 0x812D;
pub const GL_MIRRORED_REPEAT: u32 = 0x8370;
pub const GL_REPEAT: u32 = 0x2901;

/// Texture/sampler parameter names.
pub const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub const GL_TEXTURE_WRAP_R: u32 = 0x8072;
pub const GL_TEXTURE_BORDER_COLOR: u32 = 0x1004;
pub const GL_TEXTURE_MIN_LOD: u32 = 0x813A;
pub const GL_TEXTURE_MAX_LOD: u32 = 0x813B;
pub const GL_TEXTURE_BASE_LEVEL: u32 = 0x813C;
pub const GL_TEXTURE_MAX_LEVEL: u32 = 0x813D;
pub const GL_TEXTURE_LOD_BIAS: u32 = 0x8501;
pub const GL_TEXTURE_COMPARE_MODE: u32 = 0x884C;
pub const GL_TEXTURE_COMPARE_FUNC: u32 = 0x884D;
pub const GL_DEPTH_STENCIL_TEXTURE_MODE: u32 = 0x90BD;
pub const GL_TEXTURE_SWIZZLE_R: u32 = 0x8E42;
pub const GL_TEXTURE_SWIZZLE_G: u32 = 0x8E43;
pub const GL_TEXTURE_SWIZZLE_B: u32 = 0x8E44;
pub const GL_TEXTURE_SWIZZLE_A: u32 = 0x8E45;
pub const GL_TEXTURE_GOOGLE_COMPRESSION_FALLBACK: u32 = 0x9241;
pub const GL_TEXTURE_SWIZZLE_RGBA: u32 = 0x8E46;

/// Compare modes / functions.
pub const GL_NONE: u32 = 0x0000;
pub const GL_COMPARE_REF_TO_TEXTURE: u32 = 0x84E4;
pub const GL_NEVER: u32 = 0x0200;
pub const GL_LESS: u32 = 0x0201;
pub const GL_EQUAL: u32 = 0x0202;
pub const GL_LEQUAL: u32 = 0x0203;
pub const GL_GREATER: u32 = 0x0204;
pub const GL_NOTEQUAL: u32 = 0x0205;
pub const GL_GEQUAL: u32 = 0x0206;
pub const GL_ALWAYS: u32 = 0x0207;

/// Pixel-store parameter names.
pub const GL_UNPACK_SWAP_BYTES: u32 = 0x0CF0;
pub const GL_UNPACK_LSB_FIRST: u32 = 0x0CF1;
pub const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
pub const GL_UNPACK_SKIP_ROWS: u32 = 0x0CF3;
pub const GL_UNPACK_SKIP_PIXELS: u32 = 0x0CF4;
pub const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
pub const GL_PACK_SWAP_BYTES: u32 = 0x0D05;
pub const GL_PACK_LSB_FIRST: u32 = 0x0D06;
pub const GL_PACK_ROW_LENGTH: u32 = 0x0D07;
pub const GL_PACK_SKIP_ROWS: u32 = 0x0D08;
pub const GL_PACK_SKIP_PIXELS: u32 = 0x0D09;
pub const GL_PACK_ALIGNMENT: u32 = 0x0D0A;

/// Client (unsized) pixel formats.
pub const GL_RED: u32 = 0x1903;
pub const GL_RG: u32 = 0x8227;
pub const GL_ALPHA: u32 = 0x1906;
pub const GL_RGB: u32 = 0x1907;
pub const GL_RGBA: u32 = 0x1908;
pub const GL_BGR: u32 = 0x80E0;
pub const GL_BGRA: u32 = 0x80E1;
pub const GL_LUMINANCE: u32 = 0x1909;
pub const GL_LUMINANCE_ALPHA: u32 = 0x190A;
pub const GL_DEPTH_COMPONENT: u32 = 0x1902;
pub const GL_STENCIL_INDEX: u32 = 0x1901;
pub const GL_DEPTH_STENCIL: u32 = 0x84F9;
pub const GL_ZERO: u32 = 0x0000;
pub const GL_ONE: u32 = 0x0001;
pub const GL_GREEN: u32 = 0x1904;
pub const GL_BLUE: u32 = 0x1905;

/// Client pixel types.
pub const GL_BYTE: u32 = 0x1400;
pub const GL_UNSIGNED_BYTE: u32 = 0x1401;
pub const GL_SHORT: u32 = 0x1402;
pub const GL_UNSIGNED_SHORT: u32 = 0x1403;
pub const GL_INT: u32 = 0x1404;
pub const GL_UNSIGNED_INT: u32 = 0x1405;
pub const GL_FLOAT: u32 = 0x1406;
pub const GL_HALF_FLOAT: u32 = 0x140B;
pub const GL_UNSIGNED_SHORT_5_6_5: u32 = 0x8363;
pub const GL_UNSIGNED_INT_24_8: u32 = 0x84FA;
pub const GL_UNSIGNED_INT_10F_11F_11F_REV: u32 = 0x8C3B;

/// Sized internal formats (the supported subset; see [`gl_internal_format_info`]).
pub const GL_R8: u32 = 0x8229;
pub const GL_RG8: u32 = 0x822B;
pub const GL_RGB8: u32 = 0x8051;
pub const GL_RGBA8: u32 = 0x8058;
pub const GL_RGBA4: u32 = 0x8056;
pub const GL_RGB5_A1: u32 = 0x8057;
pub const GL_RGB565: u32 = 0x8D62;
pub const GL_RGB10_A2: u32 = 0x8059;
pub const GL_DEPTH_COMPONENT16: u32 = 0x81A5;
pub const GL_DEPTH_COMPONENT24: u32 = 0x81A6;
pub const GL_DEPTH_COMPONENT32F: u32 = 0x8CAC;
pub const GL_STENCIL_INDEX8: u32 = 0x8D48;
pub const GL_DEPTH24_STENCIL8: u32 = 0x88F0;
pub const GL_DEPTH32F_STENCIL8: u32 = 0x8CAD;
pub const GL_SRGB8: u32 = 0x8C41;
pub const GL_SRGB8_ALPHA8: u32 = 0x8C43;

/// Compressed internal formats.
pub const GL_COMPRESSED_RGB_S3TC_DXT1_EXT: u32 = 0x83F0;
pub const GL_COMPRESSED_RGBA_S3TC_DXT1_EXT: u32 = 0x83F1;
pub const GL_COMPRESSED_RGBA_S3TC_DXT3_EXT: u32 = 0x83F2;
pub const GL_COMPRESSED_RGBA_S3TC_DXT5_EXT: u32 = 0x83F3;
pub const GL_COMPRESSED_RED_RGTC1: u32 = 0x8DBB;
pub const GL_COMPRESSED_RG_RGTC2: u32 = 0x8DBD;
pub const GL_ETC1_RGB8_OES: u32 = 0x8D64;
pub const GL_COMPRESSED_RGBA8_ETC2_EAC: u32 = 0x9278;
pub const GL_COMPRESSED_RGB8_ETC2: u32 = 0x9274;

/// Framebuffer / renderbuffer constants.
pub const GL_FRAMEBUFFER: u32 = 0x8D40;
pub const GL_RENDERBUFFER: u32 = 0x8D41;
pub const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
pub const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
pub const GL_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
pub const GL_DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
pub const GL_READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
pub const GL_RENDERBUFFER_BINDING: u32 = 0x8CA7;
pub const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
pub const GL_DEPTH_ATTACHMENT: u32 = 0x8D00;
pub const GL_DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
pub const GL_STENCIL_ATTACHMENT: u32 = 0x8D20;
pub const GL_MAX_COLOR_ATTACHMENTS: u32 = 0x8CDF;
pub const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
pub const GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT: u32 = 0x8CD6;
pub const GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT: u32 = 0x8CD7;
pub const GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS: u32 = 0x8CD8;
pub const GL_FRAMEBUFFER_INCOMPLETE_MULTISAMPLE: u32 = 0x8CD9;
pub const GL_FRAMEBUFFER_INCOMPLETE_DRAW_BUFFER: u32 = 0x8CDB;
pub const GL_FRAMEBUFFER_INCOMPLETE_READ_BUFFER: u32 = 0x8CDC;
pub const GL_FRAMEBUFFER_UNSUPPORTED: u32 = 0x8CDD;
pub const GL_RENDERBUFFER_WIDTH: u32 = 0x8D42;
pub const GL_RENDERBUFFER_HEIGHT: u32 = 0x8D43;
pub const GL_RENDERBUFFER_INTERNAL_FORMAT: u32 = 0x8D44;
pub const GL_RENDERBUFFER_RED_SIZE: u32 = 0x8D50;
pub const GL_RENDERBUFFER_GREEN_SIZE: u32 = 0x8D51;
pub const GL_RENDERBUFFER_BLUE_SIZE: u32 = 0x8D52;
pub const GL_RENDERBUFFER_ALPHA_SIZE: u32 = 0x8D53;
pub const GL_RENDERBUFFER_DEPTH_SIZE: u32 = 0x8D54;
pub const GL_RENDERBUFFER_STENCIL_SIZE: u32 = 0x8D55;
pub const GL_RENDERBUFFER_SAMPLES: u32 = 0x8CAB;
pub const GL_BACK: u32 = 0x0405;
pub const GL_FRONT: u32 = 0x0404;
pub const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
pub const GL_DEPTH_BUFFER_BIT: u32 = 0x0000_0100;
pub const GL_STENCIL_BUFFER_BIT: u32 = 0x0000_0400;

/// `glGetIntegerv` names used by this surface.
pub const GL_ACTIVE_TEXTURE: u32 = 0x84E0;
pub const GL_TEXTURE_BINDING_2D: u32 = 0x8069;
pub const GL_TEXTURE_BINDING_1D: u32 = 0x8068;
pub const GL_TEXTURE_BINDING_3D: u32 = 0x806F;
pub const GL_SAMPLER_BINDING: u32 = 0x8919;
pub const GL_CURRENT_PROGRAM: u32 = 0x8B8D;
pub const GL_UNIFORM_BUFFER_BINDING: u32 = 0x8A28;
pub const GL_MAX_TEXTURE_SIZE: u32 = 0x0D33;
pub const GL_MAX_TEXTURE_IMAGE_UNITS: u32 = 0x8872;
pub const GL_MAX_SAMPLES: u32 = 0x8D57;
pub const GL_VIEWPORT: u32 = 0x0BA2;

/// Buffer targets (only the uniform-buffer target is backed in this phase;
/// see the UBO subset in [`crate::gl_shader`]).
pub const GL_UNIFORM_BUFFER: u32 = 0x8A11;
pub const GL_ARRAY_BUFFER: u32 = 0x8892;

/// Clear / viewport helpers re-exported from the FBO module's usage.
pub const GL_TEXTURE0: u32 = 0x84C0;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A GL error: the Khronos error code a guest would read from
/// `glGetError`, plus a precise message (offending enum/format/construct
/// and, where one exists, the nearest supported alternative).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlError {
    pub code: u32,
    pub message: String,
}

impl GlError {
    #[must_use]
    pub fn new(code: u32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn invalid_enum(value: u32) -> Self {
        Self::new(GL_INVALID_ENUM, format!("invalid GL enum {value:#06x}"))
    }

    #[must_use]
    pub fn invalid_value(message: impl Into<String>) -> Self {
        Self::new(GL_INVALID_VALUE, message)
    }

    #[must_use]
    pub fn invalid_operation(message: impl Into<String>) -> Self {
        Self::new(GL_INVALID_OPERATION, message)
    }

    #[must_use]
    pub fn invalid_framebuffer(message: impl Into<String>) -> Self {
        Self::new(GL_INVALID_FRAMEBUFFER_OPERATION, message)
    }

    #[must_use]
    pub fn out_of_memory(message: impl Into<String>) -> Self {
        Self::new(GL_OUT_OF_MEMORY, message)
    }

    /// Explicitly unsupported on the CPU path (e.g. ETC2/ASTC compressed
    /// formats, `glBindImageTexture`). The message must name the feature
    /// and the supported alternative where one exists.
    #[must_use]
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(GL_INVALID_OPERATION, message)
    }

    /// Convert to the shared NexArch error type without losing the code.
    #[must_use]
    pub fn to_nex_error(&self) -> NexError {
        NexError::Graphics(format!("GL error {:#06x}: {}", self.code, self.message))
    }

    /// Short stable tag for the error code.
    #[must_use]
    pub const fn code_name(&self) -> &'static str {
        match self.code {
            GL_INVALID_ENUM => "GL_INVALID_ENUM",
            GL_INVALID_VALUE => "GL_INVALID_VALUE",
            GL_INVALID_OPERATION => "GL_INVALID_OPERATION",
            GL_OUT_OF_MEMORY => "GL_OUT_OF_MEMORY",
            GL_INVALID_FRAMEBUFFER_OPERATION => "GL_INVALID_FRAMEBUFFER_OPERATION",
            _ => "GL_NO_ERROR",
        }
    }
}

impl core::fmt::Display for GlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} ({:#06x}): {}",
            self.code_name(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for GlError {}

/// Result alias for the GL surface.
pub type GlResult<T> = core::result::Result<T, GlError>;

// ---------------------------------------------------------------------------
// Pixel store state
// ---------------------------------------------------------------------------

/// `GL_UNPACK_*` / `GL_PACK_*` state. The `LSB_FIRST` modes are accepted by
/// the state setters only as `GL_FALSE`: bit-reversed client data has no
/// CPU path here and is rejected precisely instead of being misread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlPixelStore {
    pub unpack_swap_bytes: bool,
    pub unpack_lsb_first: bool,
    pub unpack_row_length: i32,
    pub unpack_skip_rows: i32,
    pub unpack_skip_pixels: i32,
    pub unpack_alignment: i32,
    pub pack_swap_bytes: bool,
    pub pack_lsb_first: bool,
    pub pack_row_length: i32,
    pub pack_skip_rows: i32,
    pub pack_skip_pixels: i32,
    pub pack_alignment: i32,
}

impl Default for GlPixelStore {
    fn default() -> Self {
        Self {
            unpack_swap_bytes: false,
            unpack_lsb_first: false,
            unpack_row_length: 0,
            unpack_skip_rows: 0,
            unpack_skip_pixels: 0,
            unpack_alignment: 4,
            pack_swap_bytes: false,
            pack_lsb_first: false,
            pack_row_length: 0,
            pack_skip_rows: 0,
            pack_skip_pixels: 0,
            pack_alignment: 4,
        }
    }
}

// ---------------------------------------------------------------------------
// Sampler / texture parameters
// ---------------------------------------------------------------------------

/// Wrap mode (GL semantics, including mirror and border).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlWrap {
    ClampToBorder,
    ClampToEdge,
    MirroredRepeat,
    Repeat,
}

impl GlWrap {
    #[must_use]
    pub const fn from_gl(value: u32) -> Option<Self> {
        match value {
            GL_CLAMP | GL_CLAMP_TO_EDGE => Some(Self::ClampToEdge),
            GL_CLAMP_TO_BORDER => Some(Self::ClampToBorder),
            GL_MIRRORED_REPEAT => Some(Self::MirroredRepeat),
            GL_REPEAT => Some(Self::Repeat),
            _ => None,
        }
    }

    #[must_use]
    pub const fn to_gl(self) -> u32 {
        match self {
            Self::ClampToBorder => GL_CLAMP_TO_BORDER,
            Self::ClampToEdge => GL_CLAMP_TO_EDGE,
            Self::MirroredRepeat => GL_MIRRORED_REPEAT,
            Self::Repeat => GL_REPEAT,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ClampToBorder => "CLAMP_TO_BORDER",
            Self::ClampToEdge => "CLAMP_TO_EDGE",
            Self::MirroredRepeat => "MIRRORED_REPEAT",
            Self::Repeat => "REPEAT",
        }
    }
}

/// Min/mag filter (all six GL filters are supported; mag must be
/// `NEAREST`/`LINEAR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlFilter {
    Nearest,
    Linear,
    NearestMipmapNearest,
    LinearMipmapNearest,
    NearestMipmapLinear,
    LinearMipmapLinear,
}

impl GlFilter {
    #[must_use]
    pub const fn from_gl(value: u32) -> Option<Self> {
        match value {
            GL_NEAREST => Some(Self::Nearest),
            GL_LINEAR => Some(Self::Linear),
            GL_NEAREST_MIPMAP_NEAREST => Some(Self::NearestMipmapNearest),
            GL_LINEAR_MIPMAP_NEAREST => Some(Self::LinearMipmapNearest),
            GL_NEAREST_MIPMAP_LINEAR => Some(Self::NearestMipmapLinear),
            GL_LINEAR_MIPMAP_LINEAR => Some(Self::LinearMipmapLinear),
            _ => None,
        }
    }

    #[must_use]
    pub const fn to_gl(self) -> u32 {
        match self {
            Self::Nearest => GL_NEAREST,
            Self::Linear => GL_LINEAR,
            Self::NearestMipmapNearest => GL_NEAREST_MIPMAP_NEAREST,
            Self::LinearMipmapNearest => GL_LINEAR_MIPMAP_NEAREST,
            Self::NearestMipmapLinear => GL_NEAREST_MIPMAP_LINEAR,
            Self::LinearMipmapLinear => GL_LINEAR_MIPMAP_LINEAR,
        }
    }

    #[must_use]
    pub const fn is_mipmap(self) -> bool {
        matches!(
            self,
            Self::NearestMipmapNearest
                | Self::LinearMipmapNearest
                | Self::NearestMipmapLinear
                | Self::LinearMipmapLinear
        )
    }

    #[must_use]
    pub const fn uses_nearest_base(self) -> bool {
        matches!(
            self,
            Self::Nearest | Self::NearestMipmapNearest | Self::NearestMipmapLinear
        )
    }

    #[must_use]
    pub const fn uses_linear_levels(self) -> bool {
        matches!(self, Self::NearestMipmapLinear | Self::LinearMipmapLinear)
    }
}

/// One texture/sampler parameter set. A bound sampler object overrides the
/// texture's own parameters at sample time (GL rule).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlSamplerParams {
    pub wrap_s: GlWrap,
    pub wrap_t: GlWrap,
    pub wrap_r: GlWrap,
    pub min_filter: GlFilter,
    pub mag_filter: GlFilter,
    pub base_level: i32,
    pub max_level: i32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub lod_bias: f32,
    pub compare_mode: u32,
    pub compare_func: u32,
    /// `DEPTH_COMPONENT` or `STENCIL_INDEX` for depth/stencil textures.
    pub depth_stencil_mode: u32,
    /// Swizzle channel enums per output channel (R,G,B,A order).
    pub swizzle: [u32; 4],
    pub border_color: [f32; 4],
}

impl Default for GlSamplerParams {
    /// GL texture-object defaults (sampler objects default to
    /// `LINEAR_MIPMAP_LINEAR`/`LINEAR`/`REPEAT`; use
    /// [`GlSamplerParams::sampler_default`] for those).
    fn default() -> Self {
        Self {
            wrap_s: GlWrap::Repeat,
            wrap_t: GlWrap::Repeat,
            wrap_r: GlWrap::Repeat,
            min_filter: GlFilter::NearestMipmapLinear,
            mag_filter: GlFilter::Nearest,
            base_level: 0,
            max_level: 1000,
            min_lod: -1000.0,
            max_lod: 1000.0,
            lod_bias: 0.0,
            compare_mode: GL_NONE,
            compare_func: GL_LEQUAL,
            depth_stencil_mode: GL_DEPTH_COMPONENT,
            swizzle: [GL_RED, GL_GREEN, GL_BLUE, GL_ALPHA],
            border_color: [0.0, 0.0, 0.0, 0.0],
        }
    }
}

impl GlSamplerParams {
    #[must_use]
    pub fn sampler_default() -> Self {
        Self {
            min_filter: GlFilter::LinearMipmapLinear,
            mag_filter: GlFilter::Linear,
            ..Self::default()
        }
    }

    /// Apply one integer parameter. `Ok(false)` means the pname is not an
    /// integer parameter (caller tries the float form); `Err` is a precise
    /// GL error (already recorded by the caller-facing wrappers).
    pub fn set_parameter_i(&mut self, pname: u32, value: i32) -> GlResult<bool> {
        match pname {
            GL_TEXTURE_WRAP_S => {
                self.wrap_s = GlWrap::from_gl(value as u32)
                    .ok_or_else(|| GlError::invalid_enum(value as u32))?;
            }
            GL_TEXTURE_WRAP_T => {
                self.wrap_t = GlWrap::from_gl(value as u32)
                    .ok_or_else(|| GlError::invalid_enum(value as u32))?;
            }
            GL_TEXTURE_WRAP_R => {
                self.wrap_r = GlWrap::from_gl(value as u32)
                    .ok_or_else(|| GlError::invalid_enum(value as u32))?;
            }
            GL_TEXTURE_MIN_FILTER => {
                self.min_filter = GlFilter::from_gl(value as u32)
                    .ok_or_else(|| GlError::invalid_enum(value as u32))?;
            }
            GL_TEXTURE_MAG_FILTER => {
                let filter = GlFilter::from_gl(value as u32)
                    .ok_or_else(|| GlError::invalid_enum(value as u32))?;
                if filter.is_mipmap() {
                    return Err(GlError::invalid_enum(value as u32));
                }
                self.mag_filter = filter;
            }
            GL_TEXTURE_BASE_LEVEL => {
                if value < 0 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_BASE_LEVEL must be non-negative",
                    ));
                }
                self.base_level = value;
            }
            GL_TEXTURE_MAX_LEVEL => {
                if value < 0 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_MAX_LEVEL must be non-negative",
                    ));
                }
                self.max_level = value;
            }
            GL_TEXTURE_COMPARE_MODE => {
                if value as u32 != GL_NONE && value as u32 != GL_COMPARE_REF_TO_TEXTURE {
                    return Err(GlError::invalid_enum(value as u32));
                }
                self.compare_mode = value as u32;
            }
            GL_TEXTURE_COMPARE_FUNC => {
                if !(GL_NEVER..=GL_ALWAYS).contains(&(value as u32)) {
                    return Err(GlError::invalid_enum(value as u32));
                }
                self.compare_func = value as u32;
            }
            GL_DEPTH_STENCIL_TEXTURE_MODE => {
                if value as u32 != GL_DEPTH_COMPONENT && value as u32 != GL_STENCIL_INDEX {
                    return Err(GlError::invalid_enum(value as u32));
                }
                self.depth_stencil_mode = value as u32;
            }
            GL_TEXTURE_SWIZZLE_R | GL_TEXTURE_SWIZZLE_G | GL_TEXTURE_SWIZZLE_B
            | GL_TEXTURE_SWIZZLE_A => {
                let v = value as u32;
                if !matches!(v, GL_RED | GL_GREEN | GL_BLUE | GL_ALPHA | GL_ZERO | GL_ONE) {
                    return Err(GlError::invalid_enum(v));
                }
                let idx = match pname {
                    GL_TEXTURE_SWIZZLE_R => 0,
                    GL_TEXTURE_SWIZZLE_G => 1,
                    GL_TEXTURE_SWIZZLE_B => 2,
                    _ => 3,
                };
                self.swizzle[idx] = v;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Apply one float parameter (`Ok(false)` = not a float pname).
    pub fn set_parameter_f(&mut self, pname: u32, value: f32) -> GlResult<bool> {
        match pname {
            GL_TEXTURE_MIN_LOD => self.min_lod = value,
            GL_TEXTURE_MAX_LOD => self.max_lod = value,
            GL_TEXTURE_LOD_BIAS => {
                if !value.is_finite() {
                    return Err(GlError::invalid_value("GL_TEXTURE_LOD_BIAS must be finite"));
                }
                self.lod_bias = value.clamp(-16.0, 16.0);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Read one integer parameter (`Ok(false)` = not an integer pname).
    #[must_use]
    pub fn get_parameter_i(&self, pname: u32) -> Option<i32> {
        match pname {
            GL_TEXTURE_WRAP_S => Some(self.wrap_s.to_gl() as i32),
            GL_TEXTURE_WRAP_T => Some(self.wrap_t.to_gl() as i32),
            GL_TEXTURE_WRAP_R => Some(self.wrap_r.to_gl() as i32),
            GL_TEXTURE_MIN_FILTER => Some(self.min_filter.to_gl() as i32),
            GL_TEXTURE_MAG_FILTER => Some(self.mag_filter.to_gl() as i32),
            GL_TEXTURE_BASE_LEVEL => Some(self.base_level),
            GL_TEXTURE_MAX_LEVEL => Some(self.max_level),
            GL_TEXTURE_COMPARE_MODE => Some(self.compare_mode as i32),
            GL_TEXTURE_COMPARE_FUNC => Some(self.compare_func as i32),
            GL_DEPTH_STENCIL_TEXTURE_MODE => Some(self.depth_stencil_mode as i32),
            GL_TEXTURE_SWIZZLE_R => Some(self.swizzle[0] as i32),
            GL_TEXTURE_SWIZZLE_G => Some(self.swizzle[1] as i32),
            GL_TEXTURE_SWIZZLE_B => Some(self.swizzle[2] as i32),
            GL_TEXTURE_SWIZZLE_A => Some(self.swizzle[3] as i32),
            GL_TEXTURE_MIN_LOD => Some(self.min_lod as i32),
            GL_TEXTURE_MAX_LOD => Some(self.max_lod as i32),
            GL_TEXTURE_LOD_BIAS => Some(self.lod_bias as i32),
            _ => None,
        }
    }

    #[must_use]
    pub fn get_parameter_f(&self, pname: u32) -> Option<f32> {
        match pname {
            GL_TEXTURE_MIN_LOD => Some(self.min_lod),
            GL_TEXTURE_MAX_LOD => Some(self.max_lod),
            GL_TEXTURE_LOD_BIAS => Some(self.lod_bias),
            GL_TEXTURE_WRAP_S => Some(self.wrap_s.to_gl() as f32),
            GL_TEXTURE_WRAP_T => Some(self.wrap_t.to_gl() as f32),
            GL_TEXTURE_WRAP_R => Some(self.wrap_r.to_gl() as f32),
            GL_TEXTURE_MIN_FILTER => Some(self.min_filter.to_gl() as f32),
            GL_TEXTURE_MAG_FILTER => Some(self.mag_filter.to_gl() as f32),
            GL_TEXTURE_BASE_LEVEL => Some(self.base_level as f32),
            GL_TEXTURE_MAX_LEVEL => Some(self.max_level as f32),
            GL_TEXTURE_COMPARE_MODE => Some(self.compare_mode as f32),
            GL_TEXTURE_COMPARE_FUNC => Some(self.compare_func as f32),
            GL_DEPTH_STENCIL_TEXTURE_MODE => Some(self.depth_stencil_mode as f32),
            GL_TEXTURE_SWIZZLE_R => Some(self.swizzle[0] as f32),
            GL_TEXTURE_SWIZZLE_G => Some(self.swizzle[1] as f32),
            GL_TEXTURE_SWIZZLE_B => Some(self.swizzle[2] as f32),
            GL_TEXTURE_SWIZZLE_A => Some(self.swizzle[3] as f32),
            GL_TEXTURE_BORDER_COLOR => None,
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Internal formats
// ---------------------------------------------------------------------------

/// Base (sampled-value) format of an internal format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlBaseFormat {
    Rgba,
    Rgb,
    Luminance,
    LuminanceAlpha,
    Alpha,
    Red,
    Rg,
    Depth,
    DepthStencil,
    Stencil,
    CompressedBc1,
    CompressedBc2,
    CompressedBc3,
    /// Recognised GL format with no CPU path; the message is the diagnostic.
    Unsupported(&'static str),
}

impl GlBaseFormat {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rgba => "RGBA",
            Self::Rgb => "RGB",
            Self::Luminance => "LUMINANCE",
            Self::LuminanceAlpha => "LUMINANCE_ALPHA",
            Self::Alpha => "ALPHA",
            Self::Red => "RED",
            Self::Rg => "RG",
            Self::Depth => "DEPTH",
            Self::DepthStencil => "DEPTH_STENCIL",
            Self::Stencil => "STENCIL",
            Self::CompressedBc1 => "BC1",
            Self::CompressedBc2 => "BC2",
            Self::CompressedBc3 => "BC3",
            Self::Unsupported(name) => name,
        }
    }

    #[must_use]
    pub const fn is_color(self) -> bool {
        matches!(
            self,
            Self::Rgba
                | Self::Rgb
                | Self::Luminance
                | Self::LuminanceAlpha
                | Self::Alpha
                | Self::Red
                | Self::Rg
        )
    }

    #[must_use]
    pub const fn is_depth(self) -> bool {
        matches!(self, Self::Depth | Self::DepthStencil)
    }

    #[must_use]
    pub const fn is_stencil(self) -> bool {
        matches!(self, Self::Stencil | Self::DepthStencil)
    }

    #[must_use]
    pub const fn is_compressed(self) -> bool {
        matches!(
            self,
            Self::CompressedBc1 | Self::CompressedBc2 | Self::CompressedBc3
        )
    }
}

/// CPU storage chosen for an internal format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlStorageKind {
    /// Decoded canonical RGBA8 texels (`Vec<Rgba8>`).
    Rgba8,
    /// Packed little-endian RGB565 (sampled through `gfx-tex` semantics).
    Rgb565,
    Depth,
    DepthStencil,
    Stencil,
}

/// Static description of one internal format code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlInternalFormatInfo {
    pub code: u32,
    pub name: &'static str,
    pub base: GlBaseFormat,
    pub storage: Option<GlStorageKind>,
    /// Usable as a colour attachment (renderable).
    pub color_renderable: bool,
    /// Usable as a depth attachment.
    pub depth_renderable: bool,
    /// Usable as a stencil attachment.
    pub stencil_renderable: bool,
}

const fn info(
    code: u32,
    name: &'static str,
    base: GlBaseFormat,
    storage: Option<GlStorageKind>,
    color: bool,
    depth: bool,
    stencil: bool,
) -> GlInternalFormatInfo {
    GlInternalFormatInfo {
        code,
        name,
        base,
        storage,
        color_renderable: color,
        depth_renderable: depth,
        stencil_renderable: stencil,
    }
}

/// Describe an internal-format enum. `None` = not a GL internal format at
/// all (caller reports `GL_INVALID_ENUM`); `Some(.. Unsupported ..)` = a
/// recognised format with no CPU path (caller reports it precisely).
#[must_use]
pub fn gl_internal_format_info(code: u32) -> Option<GlInternalFormatInfo> {
    use GlBaseFormat as B;
    use GlStorageKind as S;
    Some(match code {
        GL_RGBA8 => info(code, "RGBA8", B::Rgba, Some(S::Rgba8), true, false, false),
        GL_RGBA => info(code, "RGBA", B::Rgba, Some(S::Rgba8), true, false, false),
        GL_RGBA4 => info(code, "RGBA4", B::Rgba, Some(S::Rgba8), true, false, false),
        GL_RGB5_A1 => info(code, "RGB5_A1", B::Rgba, Some(S::Rgba8), true, false, false),
        GL_RGB10_A2 => info(
            code,
            "RGB10_A2",
            B::Rgba,
            Some(S::Rgba8),
            true,
            false,
            false,
        ),
        GL_RGB8 => info(code, "RGB8", B::Rgb, Some(S::Rgba8), true, false, false),
        GL_RGB => info(code, "RGB", B::Rgb, Some(S::Rgba8), true, false, false),
        GL_RGB565 => info(code, "RGB565", B::Rgb, Some(S::Rgb565), true, false, false),
        GL_R8 | GL_RED => info(code, "R8/RED", B::Red, Some(S::Rgba8), true, false, false),
        GL_RG8 | GL_RG => info(code, "RG8/RG", B::Rg, Some(S::Rgba8), true, false, false),
        GL_LUMINANCE => info(
            code,
            "LUMINANCE",
            B::Luminance,
            Some(S::Rgba8),
            true,
            false,
            false,
        ),
        GL_LUMINANCE_ALPHA => info(
            code,
            "LUMINANCE_ALPHA",
            B::LuminanceAlpha,
            Some(S::Rgba8),
            true,
            false,
            false,
        ),
        GL_ALPHA => info(code, "ALPHA", B::Alpha, Some(S::Rgba8), true, false, false),
        GL_DEPTH_COMPONENT => info(
            code,
            "DEPTH_COMPONENT",
            B::Depth,
            Some(S::Depth),
            false,
            true,
            false,
        ),
        GL_DEPTH_COMPONENT16 => info(
            code,
            "DEPTH_COMPONENT16",
            B::Depth,
            Some(S::Depth),
            false,
            true,
            false,
        ),
        GL_DEPTH_COMPONENT24 => info(
            code,
            "DEPTH_COMPONENT24",
            B::Depth,
            Some(S::Depth),
            false,
            true,
            false,
        ),
        GL_DEPTH_COMPONENT32F => info(
            code,
            "DEPTH_COMPONENT32F",
            B::Depth,
            Some(S::Depth),
            false,
            true,
            false,
        ),
        GL_STENCIL_INDEX | GL_STENCIL_INDEX8 => info(
            code,
            "STENCIL_INDEX8",
            B::Stencil,
            Some(S::Stencil),
            false,
            false,
            true,
        ),
        GL_DEPTH24_STENCIL8 | GL_DEPTH_STENCIL => info(
            code,
            "DEPTH24_STENCIL8",
            B::DepthStencil,
            Some(S::DepthStencil),
            false,
            true,
            true,
        ),
        GL_DEPTH32F_STENCIL8 => info(
            code,
            "DEPTH32F_STENCIL8",
            B::DepthStencil,
            Some(S::DepthStencil),
            false,
            true,
            true,
        ),
        GL_COMPRESSED_RGB_S3TC_DXT1_EXT | GL_COMPRESSED_RGBA_S3TC_DXT1_EXT => info(
            code,
            "COMPRESSED_RGBA_S3TC_DXT1",
            B::CompressedBc1,
            Some(S::Rgba8),
            false,
            false,
            false,
        ),
        GL_COMPRESSED_RGBA_S3TC_DXT3_EXT => info(
            code,
            "COMPRESSED_RGBA_S3TC_DXT3",
            B::CompressedBc2,
            Some(S::Rgba8),
            false,
            false,
            false,
        ),
        GL_COMPRESSED_RGBA_S3TC_DXT5_EXT => info(
            code,
            "COMPRESSED_RGBA_S3TC_DXT5",
            B::CompressedBc3,
            Some(S::Rgba8),
            false,
            false,
            false,
        ),
        GL_ETC1_RGB8_OES => info(
            code,
            "ETC1_RGB8_OES",
            B::Unsupported(
                "ETC1_RGB8_OES has no CPU decode path in NexArch; convert to RGBA8/BC1 at load time",
            ),
            None,
            false,
            false,
            false,
        ),
        GL_COMPRESSED_RGBA8_ETC2_EAC
        | GL_COMPRESSED_RGB8_ETC2
        | GL_COMPRESSED_RED_RGTC1
        | GL_COMPRESSED_RG_RGTC2 => info(
            code,
            "ETC2/EAC/RGTC",
            B::Unsupported(
                "ETC2/EAC/RGTC compressed formats have no CPU decode path in NexArch; convert to RGBA8/BC1 at load time",
            ),
            None,
            false,
            false,
            false,
        ),
        GL_SRGB8 | GL_SRGB8_ALPHA8 => info(
            code,
            "SRGB8(_ALPHA8)",
            B::Unsupported(
                "sRGB internal formats need a linearisation stage the CPU renderer does not have; use RGB8/RGBA8 and convert at load time",
            ),
            None,
            false,
            false,
            false,
        ),
        _ if (0x93B0..=0x93B9).contains(&code) => info(
            code,
            "ASTC",
            B::Unsupported(
                "ASTC compressed formats have no CPU decode path in NexArch; convert to RGBA8/BC1 at load time",
            ),
            None,
            false,
            false,
            false,
        ),
        _ => return None,
    })
}

/// Human-readable name for an internal format code (for diagnostics).
#[must_use]
pub fn gl_internal_format_name(code: u32) -> String {
    gl_internal_format_info(code).map_or_else(
        || format!("internal format {code:#06x}"),
        |i| i.name.to_string(),
    )
}

/// Is `target` a texture target this surface understands?
#[must_use]
pub fn is_gl_texture_target(target: u32) -> bool {
    matches!(
        target,
        GL_TEXTURE_1D
            | GL_TEXTURE_2D
            | GL_TEXTURE_3D
            | GL_TEXTURE_1D_ARRAY
            | GL_TEXTURE_2D_ARRAY
            | GL_TEXTURE_RECTANGLE
            | GL_TEXTURE_CUBE_MAP
            | GL_TEXTURE_2D_MULTISAMPLE
            | GL_TEXTURE_1D_MULTISAMPLE
    ) || (GL_TEXTURE_CUBE_MAP_POSITIVE_X..=GL_TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&target)
}

/// Normalise a binding target: cube faces bind through `GL_TEXTURE_CUBE_MAP`.
#[must_use]
pub fn normalize_texture_target(target: u32) -> u32 {
    if (GL_TEXTURE_CUBE_MAP_POSITIVE_X..=GL_TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&target) {
        GL_TEXTURE_CUBE_MAP
    } else {
        target
    }
}

// ---------------------------------------------------------------------------
// Texture objects / images
// ---------------------------------------------------------------------------

/// One addressable texture image (a level of one target/layer).
#[derive(Clone, Debug, PartialEq)]
pub enum GlImageStorage {
    /// Canonical sampled RGBA8 texels, row-major (row 0 = bottom).
    Color(Vec<Rgba8>),
    /// Packed RGB565 texels (little-endian).
    Rgb565(Vec<u8>),
    Depth(Vec<f32>),
    DepthStencil {
        depth: Vec<f32>,
        stencil: Vec<u8>,
    },
    Stencil(Vec<u8>),
}

impl GlImageStorage {
    #[must_use]
    pub fn texel_count(&self) -> usize {
        match self {
            Self::Color(v) => v.len(),
            Self::Rgb565(v) => v.len() / 2,
            Self::Depth(v) => v.len(),
            Self::DepthStencil { depth, .. } => depth.len(),
            Self::Stencil(v) => v.len(),
        }
    }

    fn zeroed(kind: GlStorageKind, count: usize) -> Self {
        match kind {
            GlStorageKind::Rgba8 => Self::Color(vec![Rgba8::TRANSPARENT; count]),
            GlStorageKind::Rgb565 => Self::Rgb565(vec![0; count * 2]),
            GlStorageKind::Depth => Self::Depth(vec![1.0; count]),
            GlStorageKind::DepthStencil => Self::DepthStencil {
                depth: vec![1.0; count],
                stencil: vec![0; count],
            },
            GlStorageKind::Stencil => Self::Stencil(vec![0; count]),
        }
    }
}

/// One texture level image.
#[derive(Clone, Debug, PartialEq)]
pub struct GlImage {
    pub width: u32,
    pub height: u32,
    /// Number of depth slices (1 for 1D/2D, >1 for 3D).
    pub depth: u32,
    pub storage: GlImageStorage,
}

impl GlImage {
    #[must_use]
    pub fn new(width: u32, height: u32, depth: u32, storage: GlImageStorage) -> Self {
        Self {
            width,
            height,
            depth,
            storage,
        }
    }

    #[must_use]
    pub fn zeroed(width: u32, height: u32, depth: u32, kind: GlStorageKind) -> Self {
        let count = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(depth.max(1) as usize);
        Self {
            width,
            height,
            depth,
            storage: GlImageStorage::zeroed(kind, count),
        }
    }

    #[must_use]
    pub fn texel_count(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(self.depth.max(1) as usize)
    }

    pub(crate) fn index(&self, x: u32, y: u32, z: u32) -> Option<usize> {
        if x >= self.width || y >= self.height || z >= self.depth.max(1) {
            return None;
        }
        Some(
            ((z as usize * self.height.max(1) as usize) + y as usize) * self.width as usize
                + x as usize,
        )
    }

    /// Fetch a texel as canonical sampled RGBA (depth reads as grey).
    #[must_use]
    pub fn texel(&self, x: u32, y: u32, z: u32) -> Rgba8 {
        let Some(i) = self.index(x, y, z) else {
            return Rgba8::TRANSPARENT;
        };
        match &self.storage {
            GlImageStorage::Color(v) => v.get(i).copied().unwrap_or(Rgba8::TRANSPARENT),
            GlImageStorage::Rgb565(v) => v.get(i * 2..i * 2 + 2).map_or(Rgba8::TRANSPARENT, |p| {
                gfx_tex::rgb565_to_rgba(u16::from_le_bytes([p[0], p[1]]))
            }),
            GlImageStorage::Depth(v) => {
                let d = v.get(i).copied().unwrap_or(1.0);
                let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
                Rgba8::new(g, g, g, 255)
            }
            GlImageStorage::DepthStencil { depth, .. } => {
                let d = depth.get(i).copied().unwrap_or(1.0);
                let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
                Rgba8::new(g, g, g, 255)
            }
            GlImageStorage::Stencil(v) => {
                let s = v.get(i).copied().unwrap_or(0);
                Rgba8::new(s, s, s, 255)
            }
        }
    }

    /// Depth value at a texel (colour images report 1.0).
    #[must_use]
    pub fn depth_at(&self, x: u32, y: u32, z: u32) -> f32 {
        let Some(i) = self.index(x, y, z) else {
            return 1.0;
        };
        match &self.storage {
            GlImageStorage::Depth(v) => v.get(i).copied().unwrap_or(1.0),
            GlImageStorage::DepthStencil { depth, .. } => depth.get(i).copied().unwrap_or(1.0),
            _ => 1.0,
        }
    }

    /// Write a colour texel (colour storages only; depth/stencil unchanged).
    pub fn set_texel(&mut self, x: u32, y: u32, z: u32, color: Rgba8) {
        let Some(i) = self.index(x, y, z) else {
            return;
        };
        match &mut self.storage {
            GlImageStorage::Color(v) => {
                if let Some(slot) = v.get_mut(i) {
                    *slot = color;
                }
            }
            GlImageStorage::Rgb565(v) => {
                let word = ((u32::from(color.r) >> 3) << 11)
                    | ((u32::from(color.g) >> 2) << 5)
                    | (u32::from(color.b) >> 3);
                let bytes = (word as u16).to_le_bytes();
                if let Some(slot) = v.get_mut(i * 2..i * 2 + 2) {
                    slot.copy_from_slice(&bytes);
                }
            }
            _ => {}
        }
    }

    /// Decode the whole image to canonical RGBA8 texels (row-major).
    #[must_use]
    pub fn decode_rgba(&self) -> Vec<Rgba8> {
        let mut out = Vec::with_capacity(self.texel_count());
        let depth = self.depth.max(1);
        for z in 0..depth {
            for y in 0..self.height {
                for x in 0..self.width {
                    out.push(self.texel(x, y, z));
                }
            }
        }
        out
    }
}

/// Key of one image inside a texture object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlImageKey {
    /// Normalised binding target (cube faces keep their face target).
    pub target: u32,
    pub level: u32,
    /// Array layer / cube face index / 0 for plain targets (3D slices live
    /// inside one image's `depth`).
    pub layer: i32,
}

/// A GL texture object.
#[derive(Clone, Debug, PartialEq)]
pub struct GlTexture {
    pub id: u32,
    /// First target this name was bound to (GL textures are single-target).
    pub bound_target: Option<u32>,
    pub internal_format: Option<u32>,
    pub images: BTreeMap<GlImageKey, GlImage>,
    pub params: GlSamplerParams,
    /// Set by `glTexStorage*`: further `glTexImage*` is an error.
    pub immutable: bool,
    /// Number of levels allocated by `glTexStorage*` (0 = mutable).
    pub storage_levels: u32,
    /// Multisample count recorded by `glTexImage*Multisample` (CPU storage
    /// is single-sample resolved; blits resolve trivially).
    pub samples: u32,
    /// Base-level dimensions (0 = no base image yet).
    pub width: u32,
    pub height: u32,
    pub depth: u32,
}

impl GlTexture {
    #[must_use]
    pub fn new(id: u32) -> Self {
        Self {
            id,
            bound_target: None,
            internal_format: None,
            images: BTreeMap::new(),
            params: GlSamplerParams::default(),
            immutable: false,
            storage_levels: 0,
            samples: 0,
            width: 0,
            height: 0,
            depth: 0,
        }
    }

    #[must_use]
    pub fn image(&self, target: u32, level: u32, layer: i32) -> Option<&GlImage> {
        self.images.get(&GlImageKey {
            target,
            level,
            layer,
        })
    }

    /// Mutable image for `key`, falling back to any target at the same
    /// level/layer (cube-face normalised attachments).
    pub fn image_mut_fallback(&mut self, key: GlImageKey) -> Option<&mut GlImage> {
        if self.images.contains_key(&key) {
            self.images.get_mut(&key)
        } else {
            self.images
                .iter_mut()
                .find(|(k, _)| k.level == key.level && k.layer == key.layer)
                .map(|(_, v)| v)
        }
    }
}

/// A GL sampler object.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlSamplerObject {
    pub id: u32,
    pub params: GlSamplerParams,
}

/// The CPU default framebuffer (target 0).
#[derive(Clone, Debug, PartialEq)]
pub struct GlDefaultFramebuffer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<Rgba8>,
    pub depth: Vec<f32>,
    pub stencil: Vec<u8>,
}

impl GlDefaultFramebuffer {
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let count = (width as usize).saturating_mul(height as usize);
        Self {
            width,
            height,
            pixels: vec![Rgba8::TRANSPARENT; count],
            depth: vec![1.0; count],
            stencil: vec![0; count],
        }
    }

    #[must_use]
    pub fn texel(&self, x: u32, y: u32) -> Rgba8 {
        if x >= self.width || y >= self.height {
            return Rgba8::TRANSPARENT;
        }
        self.pixels
            .get(y as usize * self.width as usize + x as usize)
            .copied()
            .unwrap_or(Rgba8::TRANSPARENT)
    }

    pub fn set_texel(&mut self, x: u32, y: u32, color: Rgba8) {
        if x < self.width && y < self.height {
            let i = y as usize * self.width as usize + x as usize;
            if let Some(slot) = self.pixels.get_mut(i) {
                *slot = color;
            }
        }
    }
}

/// A minimal buffer object. Only the uniform-buffer use is backed in this
/// phase (vertex/index buffers are Phase 4); the bytes exist so
/// `glBindBufferBase(GL_UNIFORM_BUFFER, …)` and uniform-block reads have a
/// real CPU store to read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlBuffer {
    pub id: u32,
    pub data: Vec<u8>,
}

/// Alias emphasising this is the Phase 5–7 compatibility context (distinct
/// from the fixed-function context in `crate::opengl` when wired).
pub type GlCompatContext = GlContext;

/// The unified Phase 5–7 GL context.
#[derive(Clone, Debug)]
pub struct GlContext {
    pub textures: HashMap<u32, GlTexture>,
    next_texture_id: u32,
    pub samplers: HashMap<u32, GlSamplerObject>,
    next_sampler_id: u32,
    /// unit -> target -> texture id.
    pub bound_textures: HashMap<u32, HashMap<u32, u32>>,
    /// unit -> sampler id (0 = none / texture params).
    pub bound_samplers: HashMap<u32, u32>,
    pub active_unit: u32,
    pub pixel_store: GlPixelStore,

    pub shaders: HashMap<u32, GlShader>,
    next_shader_id: u32,
    pub programs: HashMap<u32, GlProgram>,
    next_program_id: u32,
    pub current_program: u32,

    pub buffers: HashMap<u32, GlBuffer>,
    next_buffer_id: u32,
    /// Uniform buffer target binding (for `glBindBuffer`).
    pub bound_uniform_buffer: u32,
    /// binding point -> (buffer id, offset, size).
    pub uniform_block_bindings: HashMap<u32, (u32, usize, usize)>,

    pub framebuffers: HashMap<u32, GlFramebuffer>,
    next_framebuffer_id: u32,
    pub renderbuffers: HashMap<u32, GlRenderbuffer>,
    next_renderbuffer_id: u32,
    pub bound_draw_framebuffer: u32,
    pub bound_read_framebuffer: u32,
    pub bound_renderbuffer: u32,

    pub default_draw_buffers: Vec<u32>,
    pub default_read_buffer: u32,
    pub default_framebuffer: GlDefaultFramebuffer,
    /// Viewport (x, y, w, h); w/h <= 0 means "full target".
    pub viewport: [i32; 4],
    pub clear_color: [f32; 4],
    pub clear_depth: f32,
    pub clear_stencil: i32,

    error_queue: VecDeque<GlError>,
    /// Precise unsupported-feature diagnostics, in order (also pushed as
    /// GL errors where the guest can observe them).
    pub unsupported_log: Vec<String>,
}

impl GlContext {
    /// Maximum texture dimension accepted (matches the managed-resource cap).
    pub const MAX_TEXTURE_SIZE: u32 = 8192;
    /// Texture units in `GL_TEXTURE0..` space.
    pub const MAX_TEXTURE_UNITS: u32 = 32;
    /// Maximum multisample count accepted for CPU-resolved storage.
    pub const MAX_SAMPLES: u32 = 16;
    /// Maximum colour attachments tracked.
    pub const MAX_COLOR_ATTACHMENTS: u32 = 16;

    /// Create a context whose default (window) framebuffer is
    /// `default_width × default_height` CPU pixels.
    #[must_use]
    pub fn new(default_width: u32, default_height: u32) -> Self {
        let viewport = [
            0,
            0,
            default_width.max(1) as i32,
            default_height.max(1) as i32,
        ];
        Self {
            textures: HashMap::new(),
            next_texture_id: 1,
            samplers: HashMap::new(),
            next_sampler_id: 1,
            bound_textures: HashMap::new(),
            bound_samplers: HashMap::new(),
            active_unit: 0,
            pixel_store: GlPixelStore::default(),
            shaders: HashMap::new(),
            next_shader_id: 1,
            programs: HashMap::new(),
            next_program_id: 1,
            current_program: 0,
            buffers: HashMap::new(),
            next_buffer_id: 1,
            bound_uniform_buffer: 0,
            uniform_block_bindings: HashMap::new(),
            framebuffers: HashMap::new(),
            next_framebuffer_id: 1,
            renderbuffers: HashMap::new(),
            next_renderbuffer_id: 1,
            bound_draw_framebuffer: 0,
            bound_read_framebuffer: 0,
            bound_renderbuffer: 0,
            default_draw_buffers: Vec::new(),
            default_read_buffer: GL_BACK,
            default_framebuffer: GlDefaultFramebuffer::new(
                default_width.max(1),
                default_height.max(1),
            ),
            viewport,
            clear_color: [0.0, 0.0, 0.0, 0.0],
            clear_depth: 1.0,
            clear_stencil: 0,
            error_queue: VecDeque::new(),
            unsupported_log: Vec::new(),
        }
    }

    /// Record `error` in the GL error queue and return it (the single
    /// funnel every failing operation goes through, so `glGetError`
    /// semantics match the `Err` a host caller sees).
    pub fn finish<T>(&mut self, result: GlResult<T>) -> GlResult<T> {
        if let Err(e) = &result {
            self.error_queue.push_back(e.clone());
            if e.code == GL_INVALID_OPERATION && e.message.contains("unsupported") {
                self.unsupported_log.push(e.message.clone());
            }
        }
        result
    }

    /// Oldest queued GL error code (`GL_NO_ERROR` when empty), clearing it —
    /// the `glGetError` contract.
    pub fn get_error(&mut self) -> u32 {
        self.error_queue.pop_front().map_or(GL_NO_ERROR, |e| e.code)
    }

    /// Peek at the oldest queued error without clearing it.
    #[must_use]
    pub fn peek_error(&self) -> Option<&GlError> {
        self.error_queue.front()
    }

    #[must_use]
    pub fn error_count(&self) -> usize {
        self.error_queue.len()
    }

    pub(crate) fn alloc_texture_id(&mut self) -> u32 {
        let id = self.next_texture_id;
        self.next_texture_id = self.next_texture_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_sampler_id(&mut self) -> u32 {
        let id = self.next_sampler_id;
        self.next_sampler_id = self.next_sampler_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_shader_id(&mut self) -> u32 {
        let id = self.next_shader_id;
        self.next_shader_id = self.next_shader_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_program_id(&mut self) -> u32 {
        let id = self.next_program_id;
        self.next_program_id = self.next_program_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_buffer_id(&mut self) -> u32 {
        let id = self.next_buffer_id;
        self.next_buffer_id = self.next_buffer_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_framebuffer_id(&mut self) -> u32 {
        let id = self.next_framebuffer_id;
        self.next_framebuffer_id = self.next_framebuffer_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_renderbuffer_id(&mut self) -> u32 {
        let id = self.next_renderbuffer_id;
        self.next_renderbuffer_id = self.next_renderbuffer_id.wrapping_add(1).max(1);
        id
    }
}

// ---------------------------------------------------------------------------
// Client-pixel decoding
// ---------------------------------------------------------------------------

/// One decoded client pixel before internal-format conversion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GlRawTexel {
    Color(Rgba8),
    Depth(f32),
    Stencil(u8),
    DepthStencil(f32, u8),
}

fn component_bytes(client_type: u32) -> GlResult<usize> {
    match client_type {
        GL_BYTE | GL_UNSIGNED_BYTE => Ok(1),
        GL_SHORT | GL_UNSIGNED_SHORT | GL_HALF_FLOAT | GL_UNSIGNED_SHORT_5_6_5 => Ok(2),
        GL_INT | GL_UNSIGNED_INT | GL_FLOAT | GL_UNSIGNED_INT_24_8 => Ok(4),
        _ => Err(GlError::unsupported(format!(
            "client pixel type {client_type:#06x} has no CPU decode path; supported types are BYTE, UNSIGNED_BYTE, SHORT, UNSIGNED_SHORT, INT, UNSIGNED_INT, FLOAT, HALF_FLOAT and UNSIGNED_SHORT_5_6_5"
        ))),
    }
}

fn half_to_f32(h: u16) -> f32 {
    let sign = (h >> 15) & 1;
    let exp = (h >> 10) & 0x1F;
    let frac = h & 0x3FF;
    let sign32 = u32::from(sign);
    let bits = if exp == 0 {
        if frac == 0 {
            sign32 << 31
        } else {
            // Subnormal: normalise.
            let mut e: i32 = -14;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            f &= 0x3FF;
            (sign32 << 31) | (((e + 127) as u32) << 23) | ((f as u32) << 13)
        }
    } else if exp == 0x1F {
        (sign32 << 31) | (0xFF << 23) | ((frac as u32) << 13)
    } else {
        (sign32 << 31) | ((exp as u32 - 15 + 127) << 23) | ((frac as u32) << 13)
    };
    f32::from_bits(bits)
}

fn read_component(data: &[u8], offset: usize, client_type: u32, swap_bytes: bool) -> GlResult<f32> {
    let bpc = component_bytes(client_type)?;
    let mut buf = [0u8; 4];
    let slice = data.get(offset..offset + bpc).ok_or_else(|| {
        GlError::invalid_value("client pixel data is shorter than the image requires")
    })?;
    buf[..bpc].copy_from_slice(slice);
    if swap_bytes && bpc > 1 {
        buf[..bpc].reverse();
    }
    let v = match client_type {
        GL_BYTE => f32::from(buf[0] as i8) / 127.0,
        GL_UNSIGNED_BYTE => f32::from(buf[0]) / 255.0,
        GL_SHORT => f32::from(i16::from_le_bytes([buf[0], buf[1]])) / 32767.0,
        GL_UNSIGNED_SHORT => f32::from(u16::from_le_bytes([buf[0], buf[1]])) / 65535.0,
        GL_HALF_FLOAT => half_to_f32(u16::from_le_bytes([buf[0], buf[1]])),
        GL_INT => (i32::from_le_bytes(buf) as f32) / 2_147_483_647.0,
        GL_UNSIGNED_INT => (u32::from_le_bytes(buf) as f32) / 4_294_967_295.0,
        GL_FLOAT => f32::from_le_bytes(buf),
        _ => unreachable!("component_bytes validated the type"),
    };
    Ok(v.clamp(0.0, 1.0))
}

fn normalized_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Number of client components for a format, or a precise error.
#[must_use]
pub fn client_components(format: u32) -> GlResult<usize> {
    match format {
        GL_RED | GL_ALPHA | GL_LUMINANCE | GL_DEPTH_COMPONENT | GL_STENCIL_INDEX => Ok(1),
        GL_RG | GL_LUMINANCE_ALPHA => Ok(2),
        GL_RGB | GL_BGR => Ok(3),
        GL_RGBA | GL_BGRA => Ok(4),
        GL_DEPTH_STENCIL => Ok(1), // packed, handled specially
        other => Err(GlError::invalid_enum(other)),
    }
}

/// Decode a client image (with unpack pixel-store state) into raw texels.
#[allow(clippy::too_many_arguments)]
pub fn decode_client_image(
    data: &[u8],
    width: u32,
    height: u32,
    depth: u32,
    client_format: u32,
    client_type: u32,
    store: &GlPixelStore,
) -> GlResult<Vec<GlRawTexel>> {
    if store.unpack_lsb_first {
        return Err(GlError::unsupported(
            "GL_UNPACK_LSB_FIRST=GL_TRUE (bit-reversed client data) has no CPU decode path; set GL_UNPACK_LSB_FIRST to GL_FALSE",
        ));
    }
    let height = height.max(1);
    let depth = depth.max(1);
    // Depth/stencil packed client formats first.
    if client_format == GL_DEPTH_STENCIL && client_type == GL_UNSIGNED_INT_24_8 {
        let row_texels = if store.unpack_row_length > 0 {
            store.unpack_row_length as usize
        } else {
            width as usize
        };
        let row_bytes = align_up(row_texels * 4, store.unpack_alignment.max(1) as usize);
        let need = store.unpack_skip_rows.max(0) as usize * row_bytes
            + (height as usize - 1) * row_bytes
            + store.unpack_skip_pixels.max(0) as usize * 4
            + width as usize * 4;
        if data.len() < need {
            return Err(GlError::invalid_value(format!(
                "client DEPTH_STENCIL/UNSIGNED_INT_24_8 data is {} bytes but {width}x{height}x{depth} with the current unpack state requires {need}",
                data.len()
            )));
        }
        let mut out = Vec::with_capacity((width * height * depth) as usize);
        for slice in 0..depth {
            for y in 0..height {
                for x in 0..width {
                    let at = slice as usize * height as usize * row_bytes
                        + store.unpack_skip_rows.max(0) as usize * row_bytes
                        + y as usize * row_bytes
                        + (store.unpack_skip_pixels.max(0) as usize + x as usize) * 4;
                    let word = u32::from_le_bytes(data[at..at + 4].try_into().unwrap_or([0; 4]));
                    let depth24 = (word >> 8) as f32 / 16_777_215.0;
                    out.push(GlRawTexel::DepthStencil(depth24, (word & 0xFF) as u8));
                }
            }
        }
        return Ok(out);
    }

    let comps = client_components(client_format)?;
    if client_type == GL_UNSIGNED_SHORT_5_6_5 {
        if comps != 3 {
            return Err(GlError::invalid_operation(format!(
                "GL_UNSIGNED_SHORT_5_6_5 client type requires an RGB client format, got format {client_format:#06x}"
            )));
        }
        let bpp = 2usize;
        let row_texels = if store.unpack_row_length > 0 {
            store.unpack_row_length as usize
        } else {
            width as usize
        };
        let row_bytes = align_up(row_texels * bpp, store.unpack_alignment.max(1) as usize);
        let need = store.unpack_skip_rows.max(0) as usize * row_bytes
            + (height as usize - 1) * row_bytes
            + store.unpack_skip_pixels.max(0) as usize * bpp
            + width as usize * bpp;
        if data.len() < need {
            return Err(GlError::invalid_value(format!(
                "client RGB/UNSIGNED_SHORT_5_6_5 data is {} bytes but requires {need}",
                data.len()
            )));
        }
        let mut out = Vec::with_capacity((width * height * depth) as usize);
        for slice in 0..depth {
            for y in 0..height {
                for x in 0..width {
                    let at = slice as usize * height as usize * row_bytes
                        + store.unpack_skip_rows.max(0) as usize * row_bytes
                        + y as usize * row_bytes
                        + (store.unpack_skip_pixels.max(0) as usize + x as usize) * bpp;
                    let word = u16::from_le_bytes([data[at], data[at + 1]]);
                    out.push(GlRawTexel::Color(gfx_tex::rgb565_to_rgba(word)));
                }
            }
        }
        return Ok(out);
    }

    let cbytes = component_bytes(client_type)?;
    let bpp = comps * cbytes;
    let row_texels = if store.unpack_row_length > 0 {
        store.unpack_row_length as usize
    } else {
        width as usize
    };
    let row_bytes = align_up(row_texels * bpp, store.unpack_alignment.max(1) as usize);
    let slice_bytes = row_bytes * height as usize * depth as usize;
    let need = (store.unpack_skip_rows.max(0) as usize)
        .checked_mul(row_bytes)
        .and_then(|skip| {
            skip.checked_add((height as usize - 1) * row_bytes)
                .and_then(|base| {
                    base.checked_add(store.unpack_skip_pixels.max(0) as usize * bpp)
                        .and_then(|start| start.checked_add((width as usize) * bpp))
                })
        })
        .filter(|_| depth <= 1 || slice_bytes > 0)
        .unwrap_or(usize::MAX);
    // For multi-slice images the same row layout repeats per slice; the
    // minimum check above covers slice 0, and per-texel reads below also
    // bounds-check.
    let total_need = if depth > 1 {
        need.saturating_add((depth as usize - 1) * height as usize * row_bytes)
    } else {
        need
    };
    if data.len() < total_need {
        return Err(GlError::invalid_value(format!(
            "client data is {} bytes but {width}x{height}x{depth} format {client_format:#06x} type {client_type:#06x} with the current unpack state requires {total_need}",
            data.len()
        )));
    }

    let swap = store.unpack_swap_bytes;
    let mut out = Vec::with_capacity((width * height * depth) as usize);
    for slice in 0..depth {
        for y in 0..height {
            for x in 0..width {
                let at = slice as usize * height as usize * row_bytes
                    + store.unpack_skip_rows.max(0) as usize * row_bytes
                    + y as usize * row_bytes
                    + (store.unpack_skip_pixels.max(0) as usize + x as usize) * bpp;
                let mut c = [0f32; 4];
                for (i, slot) in c.iter_mut().take(comps).enumerate() {
                    *slot = read_component(data, at + i * cbytes, client_type, swap)?;
                }
                let texel = match client_format {
                    GL_RGBA => GlRawTexel::Color(Rgba8::new(
                        normalized_u8(c[0]),
                        normalized_u8(c[1]),
                        normalized_u8(c[2]),
                        normalized_u8(c[3]),
                    )),
                    GL_BGRA => GlRawTexel::Color(Rgba8::new(
                        normalized_u8(c[2]),
                        normalized_u8(c[1]),
                        normalized_u8(c[0]),
                        normalized_u8(c[3]),
                    )),
                    GL_RGB => GlRawTexel::Color(Rgba8::rgb(
                        normalized_u8(c[0]),
                        normalized_u8(c[1]),
                        normalized_u8(c[2]),
                    )),
                    GL_BGR => GlRawTexel::Color(Rgba8::rgb(
                        normalized_u8(c[2]),
                        normalized_u8(c[1]),
                        normalized_u8(c[0]),
                    )),
                    GL_LUMINANCE => {
                        let l = normalized_u8(c[0]);
                        GlRawTexel::Color(Rgba8::rgb(l, l, l))
                    }
                    GL_LUMINANCE_ALPHA => {
                        let l = normalized_u8(c[0]);
                        GlRawTexel::Color(Rgba8::new(l, l, l, normalized_u8(c[1])))
                    }
                    GL_ALPHA => GlRawTexel::Color(Rgba8::new(0, 0, 0, normalized_u8(c[0]))),
                    GL_RED => GlRawTexel::Color(Rgba8::rgb(normalized_u8(c[0]), 0, 0)),
                    GL_RG => GlRawTexel::Color(Rgba8::new(
                        normalized_u8(c[0]),
                        normalized_u8(c[1]),
                        0,
                        255,
                    )),
                    GL_DEPTH_COMPONENT => GlRawTexel::Depth(c[0].clamp(0.0, 1.0)),
                    GL_STENCIL_INDEX => GlRawTexel::Stencil(normalized_u8(c[0])),
                    _ => unreachable!("client_components validated the format"),
                };
                out.push(texel);
            }
        }
    }
    Ok(out)
}

fn align_up(value: usize, alignment: usize) -> usize {
    if alignment <= 1 {
        value
    } else {
        value.div_ceil(alignment) * alignment
    }
}

/// Convert one raw client texel to canonical sampled form for an internal
/// base format (the GL format-conversion rules, restricted to the
/// supported bases).
#[must_use]
pub fn convert_raw_texel(raw: GlRawTexel, base: GlBaseFormat) -> GlRawTexel {
    let color: Rgba8 = match raw {
        GlRawTexel::Color(c) => c,
        GlRawTexel::Depth(d) => {
            let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
            Rgba8::new(g, g, g, 255)
        }
        GlRawTexel::Stencil(s) => Rgba8::new(s, s, s, 255),
        GlRawTexel::DepthStencil(d, s) => {
            let _ = s;
            let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
            Rgba8::new(g, g, g, 255)
        }
    };
    match base {
        GlBaseFormat::Rgba
        | GlBaseFormat::CompressedBc1
        | GlBaseFormat::CompressedBc2
        | GlBaseFormat::CompressedBc3 => match raw {
            GlRawTexel::DepthStencil(_, _) => GlRawTexel::Color(color),
            other => other,
        },
        GlBaseFormat::Rgb => GlRawTexel::Color(Rgba8::rgb(color.r, color.g, color.b)),
        GlBaseFormat::Luminance => {
            let l = color.luma();
            GlRawTexel::Color(Rgba8::rgb(l, l, l))
        }
        GlBaseFormat::LuminanceAlpha => {
            let l = color.luma();
            GlRawTexel::Color(Rgba8::new(l, l, l, color.a))
        }
        GlBaseFormat::Alpha => GlRawTexel::Color(Rgba8::new(0, 0, 0, color.a)),
        GlBaseFormat::Red => GlRawTexel::Color(Rgba8::rgb(color.r, 0, 0)),
        GlBaseFormat::Rg => GlRawTexel::Color(Rgba8::new(color.r, color.g, 0, 255)),
        GlBaseFormat::Depth => GlRawTexel::Depth(match raw {
            GlRawTexel::Depth(d) => d,
            GlRawTexel::DepthStencil(d, _) => d,
            _ => f32::from(color.luma()) / 255.0,
        }),
        GlBaseFormat::Stencil => GlRawTexel::Stencil(match raw {
            GlRawTexel::Stencil(s) => s,
            GlRawTexel::DepthStencil(_, s) => s,
            _ => color.luma(),
        }),
        GlBaseFormat::DepthStencil => match raw {
            GlRawTexel::DepthStencil(d, s) => GlRawTexel::DepthStencil(d, s),
            GlRawTexel::Depth(d) => GlRawTexel::DepthStencil(d, 0),
            GlRawTexel::Stencil(s) => GlRawTexel::DepthStencil(1.0, s),
            GlRawTexel::Color(_) => {
                GlRawTexel::DepthStencil(f32::from(color.luma()) / 255.0, color.luma())
            }
        },
        GlBaseFormat::Unsupported(_) => raw,
    }
}

/// Pack canonical raw texels into an image in the internal format's storage.
#[must_use]
pub fn storage_from_raw(raws: &[GlRawTexel], info: &GlInternalFormatInfo) -> GlImageStorage {
    let kind = info.storage.unwrap_or(GlStorageKind::Rgba8);
    match kind {
        GlStorageKind::Rgba8 => GlImageStorage::Color(
            raws.iter()
                .map(|r| match r {
                    GlRawTexel::Color(c) => *c,
                    GlRawTexel::Depth(d) => {
                        let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
                        Rgba8::new(g, g, g, 255)
                    }
                    GlRawTexel::Stencil(s) => Rgba8::new(*s, *s, *s, 255),
                    GlRawTexel::DepthStencil(d, _) => {
                        let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
                        Rgba8::new(g, g, g, 255)
                    }
                })
                .collect(),
        ),
        GlStorageKind::Rgb565 => {
            let mut out = Vec::with_capacity(raws.len() * 2);
            for r in raws {
                let c = match r {
                    GlRawTexel::Color(c) => *c,
                    _ => Rgba8::TRANSPARENT,
                };
                let word = ((u32::from(c.r) >> 3) << 11)
                    | ((u32::from(c.g) >> 2) << 5)
                    | (u32::from(c.b) >> 3);
                out.extend_from_slice(&(word as u16).to_le_bytes());
            }
            GlImageStorage::Rgb565(out)
        }
        GlStorageKind::Depth => GlImageStorage::Depth(
            raws.iter()
                .map(|r| match r {
                    GlRawTexel::Depth(d) => *d,
                    GlRawTexel::DepthStencil(d, _) => *d,
                    _ => 1.0,
                })
                .collect(),
        ),
        GlStorageKind::DepthStencil => {
            let mut depth = Vec::with_capacity(raws.len());
            let mut stencil = Vec::with_capacity(raws.len());
            for r in raws {
                match r {
                    GlRawTexel::DepthStencil(d, s) => {
                        depth.push(*d);
                        stencil.push(*s);
                    }
                    GlRawTexel::Depth(d) => {
                        depth.push(*d);
                        stencil.push(0);
                    }
                    GlRawTexel::Stencil(s) => {
                        depth.push(1.0);
                        stencil.push(*s);
                    }
                    GlRawTexel::Color(c) => {
                        depth.push(f32::from(c.luma()) / 255.0);
                        stencil.push(c.luma());
                    }
                }
            }
            GlImageStorage::DepthStencil { depth, stencil }
        }
        GlStorageKind::Stencil => GlImageStorage::Stencil(
            raws.iter()
                .map(|r| match r {
                    GlRawTexel::Stencil(s) => *s,
                    GlRawTexel::DepthStencil(_, s) => *s,
                    _ => 0,
                })
                .collect(),
        ),
    }
}

// ---------------------------------------------------------------------------
// BC1/BC2/BC3 decode (BC1 itself is delegated to `gfx-tex`)
// ---------------------------------------------------------------------------

fn bc_color_palette(block: &[u8], always_four: bool) -> [Rgba8; 4] {
    let c0 = u16::from_le_bytes([block[0], block[1]]);
    let c1 = u16::from_le_bytes([block[2], block[3]]);
    let e0 = gfx_tex::rgb565_to_rgba(c0);
    let e1 = gfx_tex::rgb565_to_rgba(c1);
    if always_four || c0 > c1 {
        let mix = |ca: Rgba8, cb: Rgba8, wa: u32, wb: u32| {
            Rgba8::new(
                ((wa * u32::from(ca.r) + wb * u32::from(cb.r)) / 3) as u8,
                ((wa * u32::from(ca.g) + wb * u32::from(cb.g)) / 3) as u8,
                ((wa * u32::from(ca.b) + wb * u32::from(cb.b)) / 3) as u8,
                255,
            )
        };
        [e0, e1, mix(e0, e1, 2, 1), mix(e0, e1, 1, 2)]
    } else {
        let mid = Rgba8::new(
            ((u32::from(e0.r) + u32::from(e1.r)) / 2) as u8,
            ((u32::from(e0.g) + u32::from(e1.g)) / 2) as u8,
            ((u32::from(e0.b) + u32::from(e1.b)) / 2) as u8,
            255,
        );
        [e0, e1, mid, Rgba8::TRANSPARENT]
    }
}

/// Encoded byte size of a BC level (`None` on overflow).
#[must_use]
pub fn bc_level_bytes(base: GlBaseFormat, width: u32, height: u32, depth: u32) -> Option<usize> {
    let block_bytes = match base {
        GlBaseFormat::CompressedBc1 => 8,
        GlBaseFormat::CompressedBc2 | GlBaseFormat::CompressedBc3 => 16,
        _ => return None,
    };
    let bx = (width.max(1)).div_ceil(4) as usize;
    let by = (height.max(1)).div_ceil(4) as usize;
    bx.checked_mul(by)?
        .checked_mul(block_bytes)?
        .checked_mul(depth.max(1) as usize)
}

/// Decode a BC1 level to RGBA8 texels (via `gfx_tex::Texture::decode_bc1`).
#[must_use]
pub fn decode_bc1_level(data: &[u8], width: u32, height: u32) -> Vec<Rgba8> {
    let bytes = gfx_tex::Texture::decode_bc1(data, width, height);
    bytes
        .chunks_exact(4)
        .map(|p| Rgba8::new(p[0], p[1], p[2], p[3]))
        .collect()
}

/// Decode a BC2 (DXT3) level: explicit 4-bit alpha + BC1-style colour.
#[must_use]
pub fn decode_bc2_level(data: &[u8], width: u32, height: u32) -> Vec<Rgba8> {
    decode_bc_alpha_level(data, width, height, false)
}

/// Decode a BC3 (DXT5) level: interpolated 8-bit alpha + BC1-style colour.
#[must_use]
pub fn decode_bc3_level(data: &[u8], width: u32, height: u32) -> Vec<Rgba8> {
    decode_bc_alpha_level(data, width, height, true)
}

fn decode_bc_alpha_level(data: &[u8], width: u32, height: u32, interpolated: bool) -> Vec<Rgba8> {
    let mut out = vec![Rgba8::TRANSPARENT; (width * height) as usize];
    if width == 0 || height == 0 {
        return out;
    }
    let bx_count = width.div_ceil(4);
    let by_count = height.div_ceil(4);
    for by in 0..by_count {
        for bx in 0..bx_count {
            let off = ((by * bx_count + bx) * 16) as usize;
            let Some(block) = data.get(off..off + 16) else {
                continue;
            };
            // Alpha palette.
            let alpha_at = |i: usize| -> u8 {
                if interpolated {
                    let a0 = block[0];
                    let a1 = block[1];
                    let bits = u64::from_le_bytes(block[0..8].try_into().unwrap_or([0; 8]));
                    let idx = ((bits >> (16 + 3 * i)) & 0x7) as usize;
                    let mut palette = [0u8; 8];
                    palette[0] = a0;
                    palette[1] = a1;
                    if a0 > a1 {
                        for k in 1..7u8 {
                            // palette[2..7] interpolate a0->a1 in sevenths:
                            // palette[1+k] = ((7-k)*a0 + k*a1)/7.
                            palette[1 + k as usize] = (((7 - k as u32) * u32::from(a0)
                                + k as u32 * u32::from(a1))
                                / 7) as u8;
                        }
                    } else {
                        for k in 1..5u8 {
                            palette[1 + k as usize] = (((5 - k as u32) * u32::from(a0)
                                + k as u32 * u32::from(a1))
                                / 5) as u8;
                        }
                        palette[6] = 0;
                        palette[7] = 255;
                    }
                    palette[idx]
                } else {
                    let byte = block[i / 2];
                    let nibble = if i % 2 == 0 { byte & 0x0F } else { byte >> 4 };
                    (u32::from(nibble) * 17) as u8
                }
            };
            let palette = bc_color_palette(&block[8..16], true);
            let bits = u32::from_le_bytes(block[8 + 4..8 + 8].try_into().unwrap_or([0; 4]));
            for ty in 0..4u32 {
                for tx in 0..4u32 {
                    let x = bx * 4 + tx;
                    let y = by * 4 + ty;
                    if x >= width || y >= height {
                        continue;
                    }
                    let i = (ty * 4 + tx) as usize;
                    let mut c = palette[((bits >> (2 * i)) & 0x3) as usize];
                    c.a = alpha_at(i);
                    out[(y * width + x) as usize] = c;
                }
            }
        }
    }
    out
}

/// Format name for a GL enum value, for diagnostics (falls back to hex).
#[must_use]
pub fn gl_enum_name(value: u32) -> String {
    let name = match value {
        GL_TEXTURE_1D => "GL_TEXTURE_1D",
        GL_TEXTURE_2D => "GL_TEXTURE_2D",
        GL_TEXTURE_3D => "GL_TEXTURE_3D",
        GL_TEXTURE_1D_ARRAY => "GL_TEXTURE_1D_ARRAY",
        GL_TEXTURE_2D_ARRAY => "GL_TEXTURE_2D_ARRAY",
        GL_TEXTURE_CUBE_MAP => "GL_TEXTURE_CUBE_MAP",
        GL_TEXTURE_RECTANGLE => "GL_TEXTURE_RECTANGLE",
        GL_FRAMEBUFFER => "GL_FRAMEBUFFER",
        GL_DRAW_FRAMEBUFFER => "GL_DRAW_FRAMEBUFFER",
        GL_READ_FRAMEBUFFER => "GL_READ_FRAMEBUFFER",
        GL_RENDERBUFFER => "GL_RENDERBUFFER",
        GL_UNIFORM_BUFFER => "GL_UNIFORM_BUFFER",
        GL_NEAREST => "GL_NEAREST",
        GL_LINEAR => "GL_LINEAR",
        GL_REPEAT => "GL_REPEAT",
        GL_CLAMP_TO_EDGE => "GL_CLAMP_TO_EDGE",
        GL_CLAMP_TO_BORDER => "GL_CLAMP_TO_BORDER",
        GL_MIRRORED_REPEAT => "GL_MIRRORED_REPEAT",
        GL_RGBA => "GL_RGBA",
        GL_RGB => "GL_RGB",
        GL_LUMINANCE => "GL_LUMINANCE",
        GL_ALPHA => "GL_ALPHA",
        GL_RED => "GL_RED",
        GL_DEPTH_COMPONENT => "GL_DEPTH_COMPONENT",
        GL_UNSIGNED_BYTE => "GL_UNSIGNED_BYTE",
        GL_FLOAT => "GL_FLOAT",
        GL_HALF_FLOAT => "GL_HALF_FLOAT",
        GL_BACK => "GL_BACK",
        GL_FRONT => "GL_FRONT",
        GL_NONE => "GL_NONE",
        _ => return format!("enum {value:#06x}"),
    };
    name.to_string()
}

/// Wrap one texel index according to a wrap mode (`None` = border texel).
#[must_use]
pub fn wrap_texel_index(index: i32, size: u32, wrap: GlWrap) -> Option<u32> {
    if size == 0 {
        return None;
    }
    let n = size as i32;
    match wrap {
        GlWrap::ClampToEdge => Some(index.clamp(0, n - 1) as u32),
        GlWrap::ClampToBorder => {
            if index < 0 || index >= n {
                None
            } else {
                Some(index as u32)
            }
        }
        GlWrap::Repeat => Some(index.rem_euclid(n) as u32),
        GlWrap::MirroredRepeat => {
            let period = 2 * n;
            let m = index.rem_euclid(period);
            Some(if m < n { m } else { period - 1 - m } as u32)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_format_table() {
        assert_eq!(
            gl_internal_format_info(GL_RGBA8).unwrap().storage,
            Some(GlStorageKind::Rgba8)
        );
        assert_eq!(
            gl_internal_format_info(GL_RGB565).unwrap().base,
            GlBaseFormat::Rgb
        );
        assert!(
            gl_internal_format_info(GL_ETC1_RGB8_OES)
                .unwrap()
                .base
                .name()
                .contains("ETC1")
        );
        assert!(matches!(
            gl_internal_format_info(GL_SRGB8_ALPHA8).unwrap().base,
            GlBaseFormat::Unsupported(_)
        ));
        assert_eq!(gl_internal_format_info(0xDEAD), None);
        assert_eq!(
            gl_internal_format_info(GL_DEPTH24_STENCIL8)
                .unwrap()
                .storage,
            Some(GlStorageKind::DepthStencil)
        );
    }

    #[test]
    fn bc3_alpha_interpolation() {
        // a0=252 > a1=0: palette steps of 36.
        let mut block = [0u8; 16];
        // texel 2 uses alpha index 2 -> (6*252+0)/7 = 216 (index bits live
        // above the two endpoint bytes in the LE alpha word).
        let bits: u64 = 252 | (2u64 << (16 + 3 * 2));
        block[0..8].copy_from_slice(&bits.to_le_bytes());
        block[8] = 0x00;
        block[9] = 0xF8;
        block[10] = 0x00;
        block[11] = 0xF8;
        let out = decode_bc3_level(&block, 4, 4);
        assert_eq!(out[2].a, 216, "{out:?}");
        assert_eq!(out[0].a, 252);
    }

    #[test]
    fn client_decode_alignment_and_rgb565() {
        let store = GlPixelStore {
            unpack_alignment: 4,
            ..GlPixelStore::default()
        };
        // 2x1 RGB565 red, blue with row padded to 4 bytes.
        let mut data = Vec::new();
        data.extend_from_slice(&0xF800u16.to_le_bytes());
        data.extend_from_slice(&0x001Fu16.to_le_bytes());
        let raw =
            decode_client_image(&data, 2, 1, 1, GL_RGB, GL_UNSIGNED_SHORT_5_6_5, &store).unwrap();
        assert_eq!(raw[0], GlRawTexel::Color(Rgba8::RED));
        assert_eq!(raw[1], GlRawTexel::Color(Rgba8::BLUE));
        // Short data is a precise error.
        assert!(
            decode_client_image(&data[..2], 2, 2, 1, GL_RGB, GL_UNSIGNED_BYTE, &store).is_err()
        );
    }

    #[test]
    fn mirror_wrap_indices() {
        assert_eq!(wrap_texel_index(3, 4, GlWrap::MirroredRepeat), Some(3));
        assert_eq!(wrap_texel_index(4, 4, GlWrap::MirroredRepeat), Some(3));
        assert_eq!(wrap_texel_index(5, 4, GlWrap::MirroredRepeat), Some(2));
        assert_eq!(wrap_texel_index(-1, 4, GlWrap::MirroredRepeat), Some(0));
        assert_eq!(wrap_texel_index(4, 4, GlWrap::ClampToBorder), None);
    }
}
