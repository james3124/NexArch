//! Phase 6 — GLSL subset compiler/linker lowering to `gfx_shade` variants.
//!
//! There is no GPU shader compiler and no silent wrong render: a shader is
//! either compiled into a [`LoweredShader`] whose fragment/vertex behaviour
//! is one of the enumerable modes below (and therefore exactly the
//! `gfx_shade::Variant` it maps to), or compilation/linking fails with a
//! diagnostic naming the construct and the supported subset. The supported
//! subset is the Cocos2d-x built-in shader family plus the simple
//! passthrough/mix/lighting patterns documented on [`FragMode`].
//!
//! Supported: `#version 100/110/120/130/140/150/300 es`, `attribute` /
//! `varying` (pre-130), `in`/`out` (130+ / 300 es), `uniform` (including
//! one level of uniform blocks), `sampler2D`, `texture2D`/`texture`,
//! `mix/dot/normalize/clamp/smoothstep/step/pow/exp/log/sqrt/abs/min/max/
//! fract/floor/ceil/mod/reflect` as recognised calls inside the patterns
//! below, `gl_Position`, `gl_FragColor` (pre-130), a single declared
//! fragment `out vec4` (130+), precision qualifiers and `layout(...)`.
//! Everything else — loops, conditionals other than the alpha-test
//! `if (…) discard;` pattern, helper functions, texture bias/projection/
//! cube/shadow sampling, derivatives (`dFdx`…), procedural
//! `gl_FragCoord` colour — is rejected precisely.

use std::collections::{HashMap, HashSet};

use gfx_shade::{MaterialKey, Variant};

use crate::gl::*;

// ---------------------------------------------------------------------------
// Shader kinds / GLSL type codes
// ---------------------------------------------------------------------------

pub const GL_VERTEX_SHADER: u32 = 0x8B31;
pub const GL_FRAGMENT_SHADER: u32 = 0x8B30;
pub const GL_GEOMETRY_SHADER: u32 = 0x8DD9;
pub const GL_TESS_CONTROL_SHADER: u32 = 0x8E88;
pub const GL_TESS_EVALUATION_SHADER: u32 = 0x8E87;
pub const GL_COMPUTE_SHADER: u32 = 0x91B1;

pub const GL_COMPILE_STATUS: u32 = 0x8B81;
pub const GL_LINK_STATUS: u32 = 0x8B82;
pub const GL_VALIDATE_STATUS: u32 = 0x8B83;
pub const GL_INFO_LOG_LENGTH: u32 = 0x8B84;
pub const GL_ATTACHED_SHADERS: u32 = 0x8B85;
pub const GL_ACTIVE_UNIFORMS: u32 = 0x8B86;
pub const GL_ACTIVE_ATTRIBUTES: u32 = 0x8B88;
pub const GL_SHADER_TYPE: u32 = 0x8B88;
pub const GL_DELETE_STATUS: u32 = 0x8B80;
pub const GL_ACTIVE_UNIFORM_BLOCKS: u32 = 0x8A36;

pub const GL_UNIFORM_BLOCK_BINDING: u32 = 0x8A3F;
pub const GL_UNIFORM_BLOCK_DATA_SIZE: u32 = 0x8A42;
pub const GL_UNIFORM_BLOCK_ACTIVE_UNIFORMS: u32 = 0x8A36;
pub const GL_UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES: u32 = 0x8A43;
pub const GL_INVALID_INDEX: u32 = 0xFFFF_FFFF;

/// Maximum shader source size accepted (guest-string cap).
pub const MAX_SHADER_SOURCE_BYTES: usize = 256 * 1024;

/// Shader stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlShaderKind {
    Vertex,
    Fragment,
}

impl GlShaderKind {
    #[must_use]
    pub const fn to_gl(self) -> u32 {
        match self {
            Self::Vertex => GL_VERTEX_SHADER,
            Self::Fragment => GL_FRAGMENT_SHADER,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Fragment => "fragment",
        }
    }
}

// ---------------------------------------------------------------------------
// Uniform values
// ---------------------------------------------------------------------------

/// A stored uniform value (also the return type of `glGetUniform*`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UniformValue {
    Float(f32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec4([f32; 4]),
    Int(i32),
    IVec2([i32; 2]),
    IVec3([i32; 3]),
    IVec4([i32; 4]),
    UInt(u32),
    UVec2([u32; 2]),
    UVec3([u32; 3]),
    UVec4([u32; 4]),
    Bool(bool),
    BVec2([bool; 2]),
    BVec3([bool; 3]),
    BVec4([bool; 4]),
    Mat2([f32; 4]),
    Mat3([f32; 9]),
    Mat4([f32; 16]),
    Sampler(i32),
}

impl UniformValue {
    /// GL type enum for this value's shape.
    #[must_use]
    pub const fn gl_type(self) -> u32 {
        match self {
            Self::Float(_) => GL_FLOAT,
            Self::Vec2(_) => GL_FLOAT_VEC2,
            Self::Vec3(_) => GL_FLOAT_VEC3,
            Self::Vec4(_) => GL_FLOAT_VEC4,
            Self::Int(_) => GL_INT,
            Self::IVec2(_) => GL_INT_VEC2,
            Self::IVec3(_) => GL_INT_VEC3,
            Self::IVec4(_) => GL_INT_VEC4,
            Self::UInt(_) => GL_UNSIGNED_INT,
            Self::UVec2(_) => GL_UNSIGNED_INT_VEC2,
            Self::UVec3(_) => GL_UNSIGNED_INT_VEC3,
            Self::UVec4(_) => GL_UNSIGNED_INT_VEC4,
            Self::Bool(_) => GL_BOOL,
            Self::BVec2(_) => GL_BOOL_VEC2,
            Self::BVec3(_) => GL_BOOL_VEC3,
            Self::BVec4(_) => GL_BOOL_VEC4,
            Self::Mat2(_) => GL_FLOAT_MAT2,
            Self::Mat3(_) => GL_FLOAT_MAT3,
            Self::Mat4(_) => GL_FLOAT_MAT4,
            Self::Sampler(_) => GL_SAMPLER_2D,
        }
    }

    #[must_use]
    pub const fn as_f32_vec(self) -> Option<[f32; 4]> {
        match self {
            Self::Float(v) => Some([v, v, v, v]),
            Self::Vec2(v) => Some([v[0], v[1], 0.0, 1.0]),
            Self::Vec3(v) => Some([v[0], v[1], v[2], 1.0]),
            Self::Vec4(v) => Some(v),
            Self::Sampler(v) => Some([v as f32, 0.0, 0.0, 1.0]),
            Self::Int(v) => Some([v as f32, 0.0, 0.0, 1.0]),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_f32(self) -> Option<f32> {
        match self {
            Self::Float(v) => Some(v),
            Self::Int(v) => Some(v as f32),
            Self::UInt(v) => Some(v as f32),
            Self::Sampler(v) => Some(v as f32),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_i32(self) -> Option<i32> {
        match self {
            Self::Int(v) | Self::Sampler(v) => Some(v),
            Self::UInt(v) => Some(v as i32),
            Self::Float(v) => Some(v as i32),
            Self::Bool(v) => Some(if v { 1 } else { 0 }),
            _ => None,
        }
    }
}

pub const GL_FLOAT_VEC2: u32 = 0x8B50;
pub const GL_FLOAT_VEC3: u32 = 0x8B51;
pub const GL_FLOAT_VEC4: u32 = 0x8B52;
pub const GL_INT_VEC2: u32 = 0x8B53;
pub const GL_INT_VEC3: u32 = 0x8B54;
pub const GL_INT_VEC4: u32 = 0x8B55;
pub const GL_BOOL: u32 = 0x8B56;
pub const GL_BOOL_VEC2: u32 = 0x8B57;
pub const GL_BOOL_VEC3: u32 = 0x8B58;
pub const GL_BOOL_VEC4: u32 = 0x8B59;
pub const GL_FLOAT_MAT2: u32 = 0x8B5A;
pub const GL_FLOAT_MAT3: u32 = 0x8B5B;
pub const GL_FLOAT_MAT4: u32 = 0x8B5C;
pub const GL_SAMPLER_2D: u32 = 0x8B5E;
pub const GL_SAMPLER_3D: u32 = 0x8B5F;
pub const GL_SAMPLER_CUBE: u32 = 0x8B60;
pub const GL_UNSIGNED_INT_VEC2: u32 = 0x8B61;
pub const GL_UNSIGNED_INT_VEC3: u32 = 0x8B62;
pub const GL_UNSIGNED_INT_VEC4: u32 = 0x8B63;

#[must_use]
pub fn glsl_type_code(type_name: &str) -> u32 {
    match type_name {
        "float" => GL_FLOAT,
        "vec2" => GL_FLOAT_VEC2,
        "vec3" => GL_FLOAT_VEC3,
        "vec4" => GL_FLOAT_VEC4,
        "int" => GL_INT,
        "ivec2" => GL_INT_VEC2,
        "ivec3" => GL_INT_VEC3,
        "ivec4" => GL_INT_VEC4,
        "uint" => GL_UNSIGNED_INT,
        "uvec2" => GL_UNSIGNED_INT_VEC2,
        "uvec3" => GL_UNSIGNED_INT_VEC3,
        "uvec4" => GL_UNSIGNED_INT_VEC4,
        "bool" => GL_BOOL,
        "bvec2" => GL_BOOL_VEC2,
        "bvec3" => GL_BOOL_VEC3,
        "bvec4" => GL_BOOL_VEC4,
        "mat2" => GL_FLOAT_MAT2,
        "mat3" => GL_FLOAT_MAT3,
        "mat4" => GL_FLOAT_MAT4,
        "sampler2D" => GL_SAMPLER_2D,
        "sampler3D" => GL_SAMPLER_3D,
        "samplerCube" => GL_SAMPLER_CUBE,
        _ => 0,
    }
}

fn is_glsl_type(name: &str) -> bool {
    glsl_type_code(name) != 0
        || matches!(
            name,
            "sampler2DShadow" | "samplerCubeShadow" | "sampler1D" | "sampler1DShadow"
        )
}

fn default_uniform_value(type_name: &str) -> UniformValue {
    match type_name {
        "float" => UniformValue::Float(0.0),
        "vec2" => UniformValue::Vec2([0.0; 2]),
        "vec3" => UniformValue::Vec3([0.0; 3]),
        "vec4" => UniformValue::Vec4([0.0; 4]),
        "int" => UniformValue::Int(0),
        "ivec2" => UniformValue::IVec2([0; 2]),
        "ivec3" => UniformValue::IVec3([0; 3]),
        "ivec4" => UniformValue::IVec4([0; 4]),
        "uint" => UniformValue::UInt(0),
        "uvec2" => UniformValue::UVec2([0; 2]),
        "uvec3" => UniformValue::UVec3([0; 3]),
        "uvec4" => UniformValue::UVec4([0; 4]),
        "bool" => UniformValue::Bool(false),
        "bvec2" => UniformValue::BVec2([false; 2]),
        "bvec3" => UniformValue::BVec3([false; 3]),
        "bvec4" => UniformValue::BVec4([false; 4]),
        "mat2" => UniformValue::Mat2([1.0, 0.0, 0.0, 1.0]),
        "mat3" => UniformValue::Mat3([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
        "mat4" => UniformValue::Mat4([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ]),
        "sampler2D" | "sampler3D" | "samplerCube" | "sampler2DShadow" | "samplerCubeShadow"
        | "sampler1D" | "sampler1DShadow" => UniformValue::Sampler(0),
        _ => UniformValue::Float(0.0),
    }
}

// ---------------------------------------------------------------------------
// Lowered program description
// ---------------------------------------------------------------------------

/// How the vertex shader transforms/passes attributes (subset).
#[derive(Clone, Debug, PartialEq)]
pub struct VertMode {
    /// Uniform mat4 used in the `gl_Position` assignment, if any.
    pub mvp_uniform: Option<String>,
    pub passes_texcoord: bool,
    pub passes_color: bool,
    pub passes_normal: bool,
}

/// How the fragment shader produces its output colour (subset).
#[derive(Clone, Debug, PartialEq)]
pub enum FragMode {
    Texture,
    TextureOpaque,
    TextureTimesVarying,
    TextureTimesUniform { uniform: String },
    TextureTimesVaryingAndUniform { uniform: String },
    GrayTexture { alpha_from_texture: bool },
    GrayTextureTimesVarying { alpha_from_texture: bool },
    MixTextureVarying { factor: f32 },
    VaryingColor,
    UniformColor { uniform: String },
    ConstantColor([f32; 4]),
    LitColor { specular: bool },
    LitTexture { specular: bool },
}

impl FragMode {
    #[must_use]
    pub fn has_texture(&self) -> bool {
        matches!(
            self,
            Self::Texture
                | Self::TextureOpaque
                | Self::TextureTimesVarying
                | Self::TextureTimesUniform { .. }
                | Self::TextureTimesVaryingAndUniform { .. }
                | Self::GrayTexture { .. }
                | Self::GrayTextureTimesVarying { .. }
                | Self::MixTextureVarying { .. }
                | Self::LitTexture { .. }
        )
    }

    #[must_use]
    pub fn variant(&self) -> Variant {
        match self {
            Self::Texture
            | Self::TextureOpaque
            | Self::TextureTimesVarying
            | Self::TextureTimesUniform { .. }
            | Self::TextureTimesVaryingAndUniform { .. }
            | Self::GrayTexture { .. }
            | Self::GrayTextureTimesVarying { .. }
            | Self::MixTextureVarying { .. } => Variant::UnlitTex,
            Self::VaryingColor => Variant::LitVtxColor,
            Self::UniformColor { .. } | Self::ConstantColor(_) => Variant::Unlit,
            Self::LitColor { specular: false } => Variant::Lit1,
            Self::LitColor { specular: true } => Variant::Lit1SpecTex,
            Self::LitTexture { specular: false } => Variant::Lit1Tex,
            Self::LitTexture { specular: true } => Variant::Lit1SpecTex,
        }
    }
}

/// Alpha-test discard (`if (c.a < threshold) discard;`).
#[derive(Clone, Debug, PartialEq)]
pub struct AlphaTestInfo {
    pub uniform: Option<String>,
    /// Numeric literal threshold when `uniform` is `None` (0.0 otherwise).
    pub value: f32,
}

/// The exact lowering of one linked program.
#[derive(Clone, Debug, PartialEq)]
pub struct LoweredProgram {
    pub variant: Variant,
    /// Packed `gfx_shade::MaterialKey` (flags: texture=1, alpha_test=2,
    /// uses_mvp=4, gray=8 — the mode enum above remains authoritative).
    pub material_key: MaterialKey,
    pub frag: FragMode,
    pub vert: VertMode,
    pub sampler_uniform: Option<String>,
    pub alpha_test: Option<AlphaTestInfo>,
}

/// One active uniform.
#[derive(Clone, Debug, PartialEq)]
pub struct UniformInfo {
    pub name: String,
    pub location: i32,
    pub gl_type: u32,
    pub type_name: String,
    /// Array length (1 for non-arrays).
    pub size: i32,
    pub value: UniformValue,
}

/// One active attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttribInfo {
    pub name: String,
    pub location: u32,
    pub gl_type: u32,
    pub type_name: String,
    pub size: i32,
}

/// One uniform-block member (subset std140-like layout, documented).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniformBlockMember {
    pub name: String,
    pub type_name: String,
    pub gl_type: u32,
    pub offset: usize,
    pub size_bytes: usize,
    /// Location reported by `glGetUniformLocation("Block.member")`.
    pub location: i32,
}

/// One linked uniform block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniformBlockInfo {
    pub name: String,
    pub index: usize,
    pub members: Vec<UniformBlockMember>,
    pub data_size: usize,
}

/// A guest shader object.
#[derive(Clone, Debug, PartialEq)]
pub struct GlShader {
    pub id: u32,
    pub kind: Option<GlShaderKind>,
    pub kind_code: u32,
    pub source: String,
    pub compiled: bool,
    pub info_log: String,
    pub delete_pending: bool,
    pub lowered: Option<LoweredShader>,
}

/// A guest program object.
#[derive(Clone, Debug, PartialEq)]
pub struct GlProgram {
    pub id: u32,
    pub attached: Vec<u32>,
    pub linked: bool,
    pub validated: bool,
    pub info_log: String,
    pub uniforms: Vec<UniformInfo>,
    pub attribs: Vec<AttribInfo>,
    pub blocks: Vec<UniformBlockInfo>,
    /// Block index -> binding point (`glUniformBlockBinding`).
    pub block_bindings: HashMap<usize, u32>,
    pub pending_attrib_locations: HashMap<String, u32>,
    pub lowered: Option<LoweredProgram>,
}

// ---------------------------------------------------------------------------
// GLSL parser (subset)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Decl {
    pub name: String,
    pub type_name: String,
    pub array_size: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlockDecl {
    pub name: String,
    pub instance: Option<String>,
    pub members: Vec<Decl>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoweredShader {
    pub kind: GlShaderKind,
    pub version_text: String,
    pub uniforms: Vec<Decl>,
    pub attribs: Vec<Decl>,
    pub varyings_in: Vec<Decl>,
    pub varyings_out: Vec<Decl>,
    pub blocks: Vec<BlockDecl>,
    pub frag_mode: Option<FragMode>,
    pub vert_mode: Option<VertMode>,
    pub alpha_test: Option<AlphaTestInfo>,
    pub sampler_uniform: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GlslVersion {
    num: u32,
    es: bool,
}

impl GlslVersion {
    const fn modern(self) -> bool {
        self.num >= 130 || (self.es && self.num == 300)
    }
    const fn is_es(self) -> bool {
        self.es || self.num == 100
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit()))
        {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }
        // Two-character operators.
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        if matches!(
            two.as_str(),
            "<=" | ">=" | "==" | "!=" | "&&" | "||" | "++" | "--"
        ) {
            out.push(two);
            i += 2;
            continue;
        }
        out.push(c.to_string());
        i += 1;
    }
    out
}

fn join_tokens(tokens: &[String]) -> String {
    tokens.join(" ")
}

fn strip_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
            out.push(' ');
            out.push(' ');
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                out.push(if chars[i] == '\n' { '\n' } else { ' ' });
                i += 1;
            }
            if i < chars.len() {
                out.push(' ');
                out.push(' ');
                i += 2;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn parse_version_directive(line: &str) -> Option<(u32, bool)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() >= 2 && tokens[0] == "#version" {
        let num: u32 = tokens[1].parse().ok()?;
        let es = tokens.get(2).is_some_and(|t| *t == "es");
        Some((num, es))
    } else {
        None
    }
}

fn expand_macros(line: &str, macros: &HashMap<String, String>) -> String {
    if macros.is_empty() {
        return line.to_string();
    }
    let mut current = line.to_string();
    for _ in 0..4 {
        let tokens = tokenize(&current);
        let mut changed = false;
        let mut rebuilt: Vec<String> = Vec::with_capacity(tokens.len());
        for tok in &tokens {
            if let Some(replacement) = macros.get(tok) {
                rebuilt.extend(tokenize(replacement));
                changed = true;
            } else {
                rebuilt.push(tok.clone());
            }
        }
        current = rebuilt.join(" ");
        if !changed {
            break;
        }
    }
    current
}

fn preprocess(src: &str, kind: GlShaderKind) -> Result<(GlslVersion, String), String> {
    let _ = kind;
    let no_comments = strip_comments(src);
    let mut version = GlslVersion { num: 100, es: true };
    for line in no_comments.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("#version") {
            if let Some((num, es)) = parse_version_directive(trimmed) {
                version = GlslVersion { num, es };
            }
            break;
        }
        break;
    }
    // Validate version.
    let ok = match (version.num, version.es) {
        (100, _) | (110, false) | (120, false) | (130, false) | (140, false) | (150, false) => true,
        (300, true) => true,
        _ => false,
    };
    if !ok {
        return Err(format!(
            "unsupported GLSL version #version {}{} (supported: 100, 110, 120, 130, 140, 150, 300 es)",
            version.num,
            if version.es { " es" } else { "" }
        ));
    }
    let mut defined: HashSet<String> = HashSet::new();
    if version.is_es() {
        defined.insert("GL_ES".to_string());
    }
    let mut macros: HashMap<String, String> = HashMap::new();
    let mut cond_stack: Vec<bool> = Vec::new();
    let mut active = true;
    let mut out_lines: Vec<String> = Vec::new();
    for (index, line) in no_comments.lines().enumerate() {
        let lineno = index + 1;
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let rest = trimmed.trim_start_matches('#').trim();
            let mut words = rest.splitn(2, char::is_whitespace);
            let directive = words.next().unwrap_or("");
            let arg = words.next().unwrap_or("").trim();
            match directive {
                "version" => {}
                "ifdef" | "ifndef" => {
                    let name = arg.split_whitespace().next().unwrap_or("");
                    let is_def = defined.contains(name) || macros.contains_key(name);
                    let cond = if directive == "ifdef" {
                        is_def
                    } else {
                        !is_def
                    };
                    let now_active = active && cond;
                    cond_stack.push(now_active);
                    active = now_active;
                }
                "if" => {
                    let cond = eval_pp_expr(arg, &defined, &macros)
                        .map_err(|m| format!("line {lineno}: #if: {m}"))?;
                    let now_active = active && cond;
                    cond_stack.push(now_active);
                    active = now_active;
                }
                "else" => {
                    let parent_active = cond_stack
                        .get(cond_stack.len().saturating_sub(2))
                        .copied()
                        .unwrap_or(true);
                    let current = cond_stack
                        .last_mut()
                        .ok_or_else(|| format!("line {lineno}: #else without matching #if"))?;
                    *current = parent_active && !*current;
                    active = *current;
                }
                "endif" => {
                    cond_stack.pop();
                    active = cond_stack.last().copied().unwrap_or(true);
                }
                "define" => {
                    if active {
                        let mut parts = arg.splitn(2, char::is_whitespace);
                        let name = parts.next().unwrap_or("").trim_end_matches('(');
                        let value = parts.next().unwrap_or("1").trim().to_string();
                        if name.contains('(') {
                            return Err(format!(
                                "line {lineno}: function-like #define macros are outside the GLSL subset"
                            ));
                        }
                        if !name.is_empty() {
                            macros.insert(name.to_string(), value);
                            defined.insert(name.to_string());
                        }
                    }
                }
                "undef" => {
                    if active {
                        let name = arg.split_whitespace().next().unwrap_or("");
                        macros.remove(name);
                        defined.remove(name);
                    }
                }
                "error" => {
                    if active {
                        return Err(format!("line {lineno}: #error {arg}"));
                    }
                }
                "extension" | "pragma" => {}
                other => {
                    if active {
                        return Err(format!(
                            "line {lineno}: unsupported preprocessor directive #{other}"
                        ));
                    }
                }
            }
            continue;
        }
        if active {
            out_lines.push(expand_macros(line, &macros));
        }
    }
    if !cond_stack.is_empty() {
        return Err(
            "unterminated preprocessor conditional (#ifdef/#if without #endif)".to_string(),
        );
    }
    Ok((version, out_lines.join("\n")))
}

fn eval_pp_expr(
    expr: &str,
    defined: &HashSet<String>,
    macros: &HashMap<String, String>,
) -> Result<bool, String> {
    let expr = expr.trim();
    if expr == "0" {
        return Ok(false);
    }
    if expr == "1" {
        return Ok(true);
    }
    let (negated, body) = match expr.strip_prefix('!') {
        Some(rest) => (true, rest.trim()),
        None => (false, expr),
    };
    let value = if let Some(inner) = body
        .strip_prefix("defined(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let name = inner.trim();
        defined.contains(name) || macros.contains_key(name)
    } else if body.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !body.is_empty() {
        if defined.contains(body) || macros.contains_key(body) {
            macros
                .get(body)
                .map_or(true, |v| v.trim() != "0" && !v.trim().is_empty())
        } else {
            false
        }
    } else {
        return Err(format!(
            "only defined(X), !defined(X), X, !X, 0 and 1 are supported, got '{expr}'"
        ));
    };
    Ok(value ^ negated)
}

fn find_main_body(text: &str) -> Result<String, String> {
    let tokens = tokenize(text);
    // Locate `void main ( ) {`.
    let mut i = 0;
    let mut main_open: Option<usize> = None;
    while i + 4 < tokens.len() {
        if tokens[i] == "void" && tokens[i + 1] == "main" && tokens[i + 2] == "(" {
            // Find matching ')' then expect '{'.
            let mut depth = 0i32;
            let mut j = i + 2;
            while j < tokens.len() {
                if tokens[j] == "(" {
                    depth += 1;
                } else if tokens[j] == ")" {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            if j + 1 < tokens.len() && tokens[j + 1] == "{" && tokens[i + 3] == ")"
                || (j + 1 < tokens.len() && tokens[j + 1] == "{")
            {
                main_open = Some(j + 1);
                break;
            }
            return Err("malformed `void main()` signature".to_string());
        }
        i += 1;
    }
    let open = main_open.ok_or_else(|| "missing `void main()` definition".to_string())?;
    // Everything before main must be declarations handled by the caller via
    // token prefix; find matching close brace.
    let mut depth = 0i32;
    let mut close: Option<usize> = None;
    for (k, tok) in tokens.iter().enumerate().skip(open) {
        if tok == "{" {
            depth += 1;
        } else if tok == "}" {
            depth -= 1;
            if depth == 0 {
                close = Some(k);
                break;
            }
        }
    }
    let close =
        close.ok_or_else(|| "unterminated `main()` body (unbalanced braces)".to_string())?;
    if close + 1 < tokens.len() {
        return Err(format!(
            "additional definitions after `main()` are outside the GLSL subset (found '{}'…); helper functions are unsupported",
            tokens[close + 1]
        ));
    }
    Ok(join_tokens(&tokens[open + 1..close]))
}

fn split_top_level(tokens: &[String], delimiter: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut depth = 0i32;
    for tok in tokens {
        match tok.as_str() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            _ => {}
        }
        if tok == delimiter && depth == 0 {
            out.push(current);
            current = Vec::new();
        } else {
            current.push(tok.clone());
        }
    }
    if !current.is_empty() || !out.is_empty() {
        out.push(current);
    }
    out
}

fn matching_paren(tokens: &[String], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, tok) in tokens.iter().enumerate().skip(open) {
        if tok == "(" {
            depth += 1;
        } else if tok == ")" {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
struct CallInfo {
    name: String,
    args: Vec<Vec<String>>,
    start: usize,
    end: usize, // index of ')'
}

fn collect_calls(tokens: &[String]) -> Vec<CallInfo> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if i + 1 < tokens.len()
            && tokens[i + 1] == "("
            && tokens[i]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            if let Some(close) = matching_paren(tokens, i + 1) {
                let args = split_top_level(&tokens[i + 2..close], ",");
                out.push(CallInfo {
                    name: tokens[i].clone(),
                    args,
                    start: i,
                    end: close,
                });
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn identifiers_in(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_empty() {
            continue;
        }
        let first = tok.chars().next().unwrap();
        if !(first.is_ascii_alphabetic() || first == '_') {
            continue;
        }
        if i > 0 && tokens[i - 1] == "." {
            continue; // swizzle / member
        }
        if tokens.get(i + 1).is_some_and(|t| t == "(") {
            continue; // function name
        }
        out.push(tok.clone());
    }
    out
}

fn expand_tokens(
    tokens: &[String],
    locals: &HashMap<String, Vec<String>>,
    depth: usize,
) -> Vec<String> {
    if depth > 4 {
        return tokens.to_vec();
    }
    let mut out = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        let is_call = tokens.get(i + 1).is_some_and(|t| t == "(");
        if !is_call {
            if let Some(expr) = locals.get(tok) {
                out.push("(".to_string());
                out.extend(expand_tokens(expr, locals, depth + 1));
                out.push(")".to_string());
                continue;
            }
        }
        out.push(tok.clone());
    }
    out
}

enum DeclAction {
    Skip,
    Uniform(Decl),
    Attrib(Decl),
    VaryingIn(Decl),
    VaryingOut(Decl),
    Block(BlockDecl),
}

fn strip_layout(tokens: &[String]) -> Vec<String> {
    let mut out: Vec<String> = tokens.to_vec();
    while out.first().is_some_and(|t| t == "layout") {
        if out.get(1).is_some_and(|t| t == "(") {
            if let Some(close) = matching_paren(&out, 1) {
                out.drain(..=close);
                continue;
            }
        }
        break;
    }
    out
}

fn parse_array_suffix(tokens: &[String]) -> (u32, usize) {
    // tokens starts just after a name; `[N]` consumption.
    if tokens.first().is_some_and(|t| t == "[") {
        if tokens.len() >= 3 && tokens[2] == "]" {
            let size: u32 = tokens[1].parse().unwrap_or(1);
            return (size.max(1), 3);
        }
        return (1, tokens.len());
    }
    (1, 0)
}

fn parse_declaration_segment(
    segment: &[String],
    kind: GlShaderKind,
    version: GlslVersion,
) -> Result<Option<DeclAction>, String> {
    let tokens: Vec<String> = strip_layout(segment)
        .into_iter()
        .filter(|t| !matches!(t.as_str(), "highp" | "mediump" | "lowp"))
        .collect();
    if tokens.is_empty() {
        return Ok(Some(DeclAction::Skip));
    }
    if tokens[0] == "precision" {
        return Ok(Some(DeclAction::Skip));
    }
    // Uniform block: contains '{'.
    if tokens.iter().any(|t| t == "{") {
        let uniform_pos = tokens.iter().position(|t| t == "uniform");
        if uniform_pos.is_none() {
            return Err(format!(
                "global block without `uniform` qualifier is outside the subset: '{}'",
                join_tokens(&tokens)
            ));
        }
        let upos = uniform_pos.unwrap();
        let name = tokens
            .get(upos + 1)
            .cloned()
            .ok_or_else(|| "uniform block is missing its name".to_string())?;
        let open = tokens.iter().position(|t| t == "{").unwrap();
        let close = tokens
            .iter()
            .position(|t| t == "}")
            .ok_or_else(|| "unterminated uniform block".to_string())?;
        let mut members = Vec::new();
        for group in split_top_level(&tokens[open + 1..close], ";") {
            if group.is_empty() {
                continue;
            }
            let group: Vec<String> = group
                .into_iter()
                .filter(|t| !matches!(t.as_str(), "highp" | "mediump" | "lowp"))
                .collect();
            if group.len() < 2 || !is_glsl_type(&group[0]) {
                return Err(format!(
                    "unsupported uniform-block member declaration '{}'",
                    join_tokens(&group)
                ));
            }
            let (array_size, _) = parse_array_suffix(&group[2..]);
            members.push(Decl {
                name: group[1].clone(),
                type_name: group[0].clone(),
                array_size,
            });
        }
        let instance = tokens.get(close + 1).filter(|t| *t != ";").cloned();
        return Ok(Some(DeclAction::Block(BlockDecl {
            name,
            instance,
            members,
        })));
    }
    if tokens[0] == "const" {
        // Global const: record as a uniform-like constant is wrong; accept
        // and ignore only for literal initialisers used in expressions we
        // expand via locals? Simplest precise behaviour: reject uses are
        // caught as unknown identifiers; the declaration itself is skipped
        // here and constants are handled by rejecting unknown idents.
        return Ok(Some(DeclAction::Skip));
    }
    let qualifier = tokens[0].as_str();
    if matches!(
        qualifier,
        "buffer" | "shared" | "coherent" | "volatile" | "restrict"
    ) {
        return Err(format!(
            "global qualifier `{qualifier}` is outside the GLSL subset (only attribute/varying/in/out/uniform globals are supported)"
        ));
    }
    if !matches!(
        qualifier,
        "attribute" | "varying" | "uniform" | "in" | "out"
    ) {
        return Err(format!(
            "global declaration without a storage qualifier is outside the subset: '{}'",
            join_tokens(&tokens)
        ));
    }
    let type_name = tokens
        .get(1)
        .cloned()
        .ok_or_else(|| "declaration is missing its type".to_string())?;
    if !is_glsl_type(&type_name) {
        return Err(format!(
            "unsupported type `{type_name}` in declaration '{}'",
            join_tokens(&tokens)
        ));
    }
    // Qualifier/version compatibility.
    match qualifier {
        "attribute" | "varying" if version.modern() => {
            return Err(format!(
                "`{qualifier}` was removed in GLSL {}; use in/out",
                version.num
            ));
        }
        "in" | "out" if !version.modern() => {
            return Err(format!(
                "`{qualifier}` requires GLSL 130+ / 300 es (this shader is #version {}{}); use attribute/varying",
                version.num,
                if version.is_es() { " es" } else { "" }
            ));
        }
        _ => {}
    }
    let rest = &tokens[2..];
    let declarators = split_top_level(rest, ",");
    let mut first: Option<Decl> = None;
    for decl_tokens in declarators {
        if decl_tokens.is_empty() {
            continue;
        }
        if decl_tokens.iter().any(|t| t == "=") {
            return Err(format!(
                "initialised global `{}` is outside the subset for qualifier `{qualifier}`",
                decl_tokens[0]
            ));
        }
        let name = decl_tokens[0].clone();
        let (array_size, _) = parse_array_suffix(&decl_tokens[1..]);
        let decl = Decl {
            name,
            type_name: type_name.clone(),
            array_size,
        };
        if first.is_none() {
            first = Some(decl);
        } else {
            // Multi-declarator globals: merge by pushing through the
            // caller's vector via a synthetic second action is not
            // possible with one return; collect into `first` only when the
            // guest declares several — handle by returning the first and
            // letting the caller re-parse? Instead: encode extras by
            // treating the segment as multiple decls in the caller.
            let _ = &first;
            // Fallthrough: caller loops segments; multi-declarators are
            // rare in Cocos shaders. Reject precisely rather than drop.
            return Err(format!(
                "multiple declarators in one `{qualifier}` declaration are outside the subset ('{}'); declare each name separately",
                join_tokens(&tokens)
            ));
        }
    }
    let decl = first.ok_or_else(|| "empty declaration".to_string())?;
    let action = match qualifier {
        "uniform" => DeclAction::Uniform(decl),
        "attribute" => DeclAction::Attrib(decl),
        "in" if kind == GlShaderKind::Vertex => DeclAction::Attrib(decl),
        "in" => DeclAction::VaryingIn(decl),
        "varying" if kind == GlShaderKind::Vertex => DeclAction::VaryingOut(decl),
        "varying" => DeclAction::VaryingIn(decl),
        "out" => DeclAction::VaryingOut(decl),
        _ => DeclAction::Skip,
    };
    Ok(Some(action))
}

fn parse_global_segments(
    tokens: &[String],
    kind: GlShaderKind,
    version: GlslVersion,
) -> Result<(Vec<Decl>, Vec<Decl>, Vec<Decl>, Vec<Decl>, Vec<BlockDecl>), String> {
    // Segments end at ';' at brace depth 0, except uniform blocks ending
    // at `};` — the tokenizer keeps braces, so split statements by ';'
    // while tracking depth: a ';' inside a block (depth>0) is a member
    // separator and stays inside the segment.
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut depth = 0i32;
    for tok in tokens {
        if tok == "{" {
            depth += 1;
        } else if tok == "}" {
            depth -= 1;
        }
        if tok == ";" && depth <= 0 {
            segments.push(current);
            current = Vec::new();
        } else {
            current.push(tok.clone());
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    let mut uniforms = Vec::new();
    let mut attribs = Vec::new();
    let mut varyings_in = Vec::new();
    let mut varyings_out = Vec::new();
    let mut blocks = Vec::new();
    for segment in &segments {
        // Stop at main: the segment containing `void main` begins main.
        if segment.first().is_some_and(|t| t == "void")
            && segment.get(1).is_some_and(|t| t == "main")
        {
            break;
        }
        match parse_declaration_segment(segment, kind, version)? {
            Some(DeclAction::Uniform(d)) => uniforms.push(d),
            Some(DeclAction::Attrib(d)) => attribs.push(d),
            Some(DeclAction::VaryingIn(d)) => varyings_in.push(d),
            Some(DeclAction::VaryingOut(d)) => varyings_out.push(d),
            Some(DeclAction::Block(b)) => blocks.push(b),
            Some(DeclAction::Skip) | None => {}
        }
    }
    Ok((uniforms, attribs, varyings_in, varyings_out, blocks))
}

struct MainAnalysis {
    assignments: Vec<(String, Vec<String>)>,
    locals: HashMap<String, Vec<String>>,
    alpha_test: Option<AlphaTestInfo>,
}

fn analyze_main(body_tokens: &[String], kind: GlShaderKind) -> Result<MainAnalysis, String> {
    let mut assignments: Vec<(String, Vec<String>)> = Vec::new();
    let mut locals: HashMap<String, Vec<String>> = HashMap::new();
    let mut alpha_test: Option<AlphaTestInfo> = None;
    let mut unconditional_discard = false;
    if body_tokens.iter().any(|t| t == "{") {
        return Err(
            "nested blocks inside main() are outside the subset (the only supported conditional is the alpha-test `if (…) discard;` pattern)"
                .to_string(),
        );
    }
    for statement in split_top_level(body_tokens, ";") {
        if statement.is_empty() {
            continue;
        }
        if statement.iter().any(|t| t == "[") {
            return Err(format!(
                "array indexing inside main() is outside the subset: '{}'",
                join_tokens(&statement)
            ));
        }
        if statement.iter().any(|t| t == "?" || t == "++" || t == "--") {
            return Err(format!(
                "ternary/increment expressions inside main() are outside the subset: '{}'",
                join_tokens(&statement)
            ));
        }
        if statement[0] == "for"
            || statement[0] == "while"
            || statement[0] == "do"
            || statement[0] == "switch"
        {
            return Err(format!(
                "`{}` loops/switches inside main() are outside the subset (no control-flow lowering exists)",
                statement[0]
            ));
        }
        if statement[0] == "return" {
            if statement.len() > 1 {
                return Err("`return <expr>;` inside main() is outside the subset".to_string());
            }
            continue;
        }
        if statement[0] == "discard" {
            if statement.len() == 1 {
                unconditional_discard = true;
                continue;
            }
            return Err(format!(
                "unsupported discard statement '{}'",
                join_tokens(&statement)
            ));
        }
        if statement[0] == "if" {
            // Alpha-test pattern only.
            if statement.get(1).is_some_and(|t| t == "(") {
                if let Some(close) = matching_paren(&statement, 1) {
                    let condition = &statement[2..close];
                    let rest = &statement[close + 1..];
                    if rest == ["discard"] {
                        alpha_test = Some(parse_alpha_condition(condition, kind)?);
                        continue;
                    }
                }
            }
            return Err(format!(
                "conditional statement is outside the subset: '{}' (only `if (<colour>.a < <threshold>) discard;` is supported)",
                join_tokens(&statement)
            ));
        }
        // Local declaration: <type> <name> [= <expr>]
        if statement.len() >= 2 && is_glsl_type(&statement[0]) && statement[1] != "(" {
            let type_name = statement[0].clone();
            if type_name.starts_with("sampler") {
                return Err("local sampler declarations are outside the subset".to_string());
            }
            let name = statement[1].clone();
            if statement.len() == 2 {
                locals.insert(name, vec!["0".to_string()]);
                continue;
            }
            if statement.get(2).is_some_and(|t| t == "=") {
                locals.insert(name, statement[3..].to_vec());
                continue;
            }
            return Err(format!(
                "unsupported local declaration '{}'",
                join_tokens(&statement)
            ));
        }
        // Assignment?
        let eq = statement.iter().position(|t| t == "=");
        if let Some(eq) = eq {
            if eq == 0 {
                return Err(format!(
                    "malformed assignment '{}'",
                    join_tokens(&statement)
                ));
            }
            let lhs = &statement[..eq];
            if lhs.len() != 1 {
                return Err(format!(
                    "swizzle/indexed assignment LHS '{}' is outside the subset; assign a whole variable",
                    join_tokens(lhs)
                ));
            }
            assignments.push((lhs[0].clone(), statement[eq + 1..].to_vec()));
            continue;
        }
        return Err(format!(
            "unsupported statement in main(): '{}'",
            join_tokens(&statement)
        ));
    }
    if unconditional_discard && alpha_test.is_none() {
        return Err(
            "unconditional `discard;` is outside the lowering subset (use the alpha-test pattern)"
                .to_string(),
        );
    }
    Ok(MainAnalysis {
        assignments,
        locals,
        alpha_test,
    })
}

fn parse_alpha_condition(
    condition: &[String],
    kind: GlShaderKind,
) -> Result<AlphaTestInfo, String> {
    if kind != GlShaderKind::Fragment {
        return Err("discard is only valid in fragment shaders".to_string());
    }
    let op_pos = condition.iter().position(|t| t == "<" || t == "<=");
    let Some(op) = op_pos else {
        return Err(format!(
            "alpha-test condition '{}' must compare an alpha channel with < or <=",
            join_tokens(condition)
        ));
    };
    let lhs: Vec<String> = condition[..op].to_vec();
    let rhs: Vec<String> = condition[op + 1..].to_vec();
    let lhs_is_alpha = lhs.windows(2).any(|w| w[0] == "." && w[1] == "a")
        || lhs.iter().any(|t| t == "gl_FragColor");
    if !lhs_is_alpha {
        return Err(format!(
            "alpha-test condition '{}' does not test an `.a` channel on its left side",
            join_tokens(condition)
        ));
    }
    let mut value = 0.0f32;
    let uniform = if rhs.len() == 1
        && rhs[0]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        Some(rhs[0].clone())
    } else if rhs.len() == 1 && rhs[0].chars().next().is_some_and(|c| c.is_ascii_digit()) {
        value = rhs[0].parse::<f32>().unwrap_or(0.0);
        None
    } else {
        return Err(format!(
            "alpha-test threshold '{}' must be a single uniform name or numeric literal",
            join_tokens(&rhs)
        ));
    };
    Ok(AlphaTestInfo { uniform, value })
}

const VERTEX_ALLOWED_CALLS: &[&str] = &[
    "vec2",
    "vec3",
    "vec4",
    "float",
    "int",
    "uint",
    "bool",
    "mat2",
    "mat3",
    "mat4",
    "dot",
    "normalize",
    "mix",
    "clamp",
    "min",
    "max",
    "sqrt",
    "abs",
];

const FRAGMENT_ALLOWED_CALLS: &[&str] = &[
    "texture2D",
    "texture",
    "vec2",
    "vec3",
    "vec4",
    "float",
    "int",
    "uint",
    "bool",
    "mat2",
    "mat3",
    "mat4",
    "mix",
    "clamp",
    "dot",
    "normalize",
    "pow",
    "exp",
    "log",
    "sqrt",
    "abs",
    "min",
    "max",
    "fract",
    "floor",
    "ceil",
    "mod",
    "reflect",
    "smoothstep",
    "step",
    "sign",
];

fn classify_vertex(
    main: &MainAnalysis,
    attribs: &[Decl],
    uniforms: &[Decl],
    varyings_out: &[Decl],
) -> Result<VertMode, String> {
    let attrib_names: HashSet<String> = attribs.iter().map(|d| d.name.clone()).collect();
    let uniform_types: HashMap<String, String> = uniforms
        .iter()
        .map(|d| (d.name.clone(), d.type_name.clone()))
        .collect();
    let varying_out_names: HashSet<String> = varyings_out.iter().map(|d| d.name.clone()).collect();
    let mut mode = VertMode {
        mvp_uniform: None,
        passes_texcoord: false,
        passes_color: false,
        passes_normal: false,
    };
    let mut position_count = 0usize;
    for (lhs, rhs) in &main.assignments {
        let expanded = expand_tokens(rhs, &main.locals, 0);
        for call in collect_calls(&expanded) {
            if matches!(call.name.as_str(), "texture2D" | "texture" | "textureProj") {
                return Err(
                    "texture fetch in the vertex shader is outside the subset (no vertex-texture lowering)".to_string(),
                );
            }
            if !VERTEX_ALLOWED_CALLS.contains(&call.name.as_str()) {
                return Err(format!(
                    "call `{}` in the vertex shader is outside the lowering subset",
                    call.name
                ));
            }
        }
        for ident in identifiers_in(&expanded) {
            if ident == "gl_FragColor" || ident == "gl_FragCoord" {
                return Err(format!("`{ident}` is not available in a vertex shader"));
            }
        }
        if lhs == "gl_Position" {
            position_count += 1;
            for ident in identifiers_in(&expanded) {
                if uniform_types
                    .get(&ident)
                    .is_some_and(|t| t.starts_with("mat"))
                {
                    mode.mvp_uniform = Some(ident.clone());
                    break;
                }
            }
            if mode.mvp_uniform.is_none() {
                // A mat4 local wrapping an MVP uniform is already expanded.
            }
        } else if varying_out_names.contains(lhs) {
            let idents = identifiers_in(&expanded);
            if idents.iter().any(|i| attrib_names.contains(i)) {
                for ident in &idents {
                    let lower = ident.to_ascii_lowercase();
                    if lower.contains("tex") {
                        mode.passes_texcoord = true;
                    }
                    if lower.contains("color") || lower.contains("colour") {
                        mode.passes_color = true;
                    }
                    if lower.contains("normal") {
                        mode.passes_normal = true;
                    }
                }
                // Generic passthrough: still a varying written from an
                // attribute; texcoord/color naming conventions above cover
                // the Cocos attributes (a_texCoord/a_color/a_normal).
                if !mode.passes_texcoord && !mode.passes_color && !mode.passes_normal {
                    // Infer from the varying name itself.
                    let lower = lhs.to_ascii_lowercase();
                    if lower.contains("tex") {
                        mode.passes_texcoord = true;
                    } else if lower.contains("color") || lower.contains("colour") {
                        mode.passes_color = true;
                    } else if lower.contains("normal") {
                        mode.passes_normal = true;
                    }
                }
            }
        }
    }
    if position_count != 1 {
        return Err(format!(
            "vertex shader must assign gl_Position exactly once (found {position_count})"
        ));
    }
    Ok(mode)
}

fn parse_numeric_arg(tokens: &[String]) -> Option<f32> {
    let text: String = tokens
        .iter()
        .map(String::as_str)
        .collect::<String>()
        .replace(' ', "");
    text.parse::<f32>().ok()
}

fn outer_call(tokens: &[String], name: &str) -> Option<Vec<Vec<String>>> {
    let t: Vec<String> = strip_parens_outer(tokens);
    if t.len() < 3 || t[0] != name || t[1] != "(" || t[t.len() - 1] != ")" {
        return None;
    }
    if matching_paren(&t, 1) != Some(t.len() - 1) {
        return None;
    }
    Some(split_top_level(&t[2..t.len() - 1], ","))
}

fn strip_parens_outer(tokens: &[String]) -> Vec<String> {
    let mut t = tokens.to_vec();
    while t.len() >= 2 && t[0] == "(" && matching_paren(&t, 0) == Some(t.len() - 1) {
        t = t[1..t.len() - 1].to_vec();
    }
    t
}

fn split_product(tokens: &[String]) -> Vec<Vec<String>> {
    split_top_level(tokens, "*")
}

fn factor_is_texture(tokens: &[String]) -> Option<String> {
    // Strip swizzles: look for a texture call whose sampler is its 1st arg.
    for call in collect_calls(tokens) {
        if call.name == "texture2D" || call.name == "texture" {
            if let Some(first) = call.args.first() {
                if first.len() == 1 {
                    return Some(first[0].clone());
                }
                return ERR2_NONE;
            }
        }
    }
    None
}

const ERR2_NONE: Option<String> = None;

fn is_gray_factor(tokens: &[String], sampler: &Option<String>) -> Option<bool> {
    // Returns Some(alpha_from_texture) when the factor is a greyscale
    // conversion of a texture sample.
    let text = join_tokens(tokens);
    let has_coeffs = ["0.299", "0.587", "0.114", "0.2126", "0.7152", "0.0722"]
        .iter()
        .any(|c| text.contains(c));
    let has_dot = tokens.iter().any(|t| t == "dot");
    let has_texture = tokens.iter().any(|t| t == "texture2D" || t == "texture");
    if has_coeffs && has_dot && has_texture {
        return Some(false);
    }
    if let Some(args) = outer_call(tokens, "vec4") {
        if args.len() == 4 && args[0] == args[1] && args[1] == args[2] {
            let first_has_tex = args[0].iter().any(|t| t == "texture2D" || t == "texture");
            let first_is_tex_r =
                args[0].len() >= 3 && args[0].iter().any(|t| t == "texture2D" || t == "texture");
            if first_has_tex || first_is_tex_r {
                let _ = sampler;
                let alpha_from_texture = args[3].iter().any(|t| t == "texture2D" || t == "texture")
                    || args[3].windows(2).any(|w| w[0] == "." && w[1] == "a");
                return Some(alpha_from_texture);
            }
        }
    }
    None
}

fn classify_fragment(
    main: &MainAnalysis,
    kind_uniforms: &[Decl],
    varyings_in: &[Decl],
    varyings_out: &[Decl],
    version: GlslVersion,
) -> Result<(FragMode, Option<String>), String> {
    // Output name.
    let modern = version.modern();
    let frag_outs: Vec<&Decl> = varyings_out.iter().collect();
    let output_name: String = if modern {
        if frag_outs.len() != 1 {
            return Err(format!(
                "GLSL {} requires exactly one declared fragment `out vec4` (found {})",
                version.num,
                frag_outs.len()
            ));
        }
        if frag_outs[0].type_name != "vec4" {
            return Err(format!(
                "fragment output `{}` must be vec4, got {}",
                frag_outs[0].name, frag_outs[0].type_name
            ));
        }
        frag_outs[0].name.clone()
    } else {
        if !frag_outs.is_empty() {
            return Err(
                "`out` declarations in a fragment shader require GLSL 130+ / 300 es; use gl_FragColor".to_string(),
            );
        }
        "gl_FragColor".to_string()
    };
    let outputs: Vec<&Vec<String>> = main
        .assignments
        .iter()
        .filter(|(lhs, _)| lhs == &output_name)
        .map(|(_, rhs)| rhs)
        .collect();
    if outputs.len() != 1 {
        return Err(format!(
            "fragment shader must assign its output ({}) exactly once (found {})",
            output_name,
            outputs.len()
        ));
    }
    if modern
        && main
            .assignments
            .iter()
            .any(|(lhs, _)| lhs == "gl_FragColor")
    {
        return Err(format!(
            "gl_FragColor was removed in GLSL {}; declare `out vec4` instead",
            version.num
        ));
    }
    let expanded = expand_tokens(outputs[0], &main.locals, 0);
    // Validate calls + identifiers.
    let uniform_map: HashMap<String, String> = kind_uniforms
        .iter()
        .map(|d| (d.name.clone(), d.type_name.clone()))
        .collect();
    let varying_names: HashSet<String> = varyings_in.iter().map(|d| d.name.clone()).collect();
    let mut sampler_uniform: Option<String> = None;
    for call in collect_calls(&expanded) {
        match call.name.as_str() {
            "textureCube" | "texture2DProj" | "textureProj" => {
                return Err(format!(
                    "sampler call `{}` is outside the subset (only sampler2D via texture2D/texture is lowered)",
                    call.name
                ));
            }
            "dFdx" | "dFdy" | "fwidth" => {
                return Err(format!(
                    "derivative call `{}` is explicitly unsupported (no CPU derivative stage)",
                    call.name
                ));
            }
            name if !FRAGMENT_ALLOWED_CALLS.contains(&name) => {
                return Err(format!(
                    "call `{name}` in the fragment output is outside the lowering subset"
                ));
            }
            "texture2D" | "texture" => {
                if call.name == "texture" && !modern {
                    return Err(
                        "`texture()` requires GLSL 130+ / 300 es; use texture2D()".to_string()
                    );
                }
                if call.args.len() > 2 {
                    return Err(format!(
                        "texture call with {} arguments is outside the subset; bias/projection sampling is unsupported",
                        call.args.len()
                    ));
                }
                let first = call.args.first().cloned().unwrap_or_default();
                if first.len() != 1 {
                    return Err(
                        "texture sampler argument must be a single sampler uniform name"
                            .to_string(),
                    );
                }
                let sampler_name = first[0].clone();
                match uniform_map.get(&sampler_name) {
                    Some(t) if t == "sampler2D" => {
                        if let Some(existing) = &sampler_uniform {
                            if *existing != sampler_name {
                                return Err(format!(
                                    "multiple sampler uniforms ({existing}, {sampler_name}) are outside the single-texture lowering subset"
                                ));
                            }
                        }
                        sampler_uniform = Some(sampler_name);
                    }
                    Some(t) => {
                        return Err(format!(
                            "sampler `{sampler_name}` has type {t}; only sampler2D texture sampling is lowered (sampler3D/samplerCube/shadow sampling is unsupported)"
                        ));
                    }
                    None => {
                        return Err(format!(
                            "sampler `{sampler_name}` is not a declared uniform"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    for ident in identifiers_in(&expanded) {
        match ident.as_str() {
            "gl_FragCoord" | "gl_PointCoord" | "gl_FrontFacing" => {
                return Err(format!(
                    "`{ident}` procedural fragment output is outside the exact lowering subset (no Variant can reproduce it)"
                ));
            }
            "gl_Position" => {
                return Err("`gl_Position` is not available in a fragment shader".to_string());
            }
            "true" | "false" => {}
            name if uniform_map.contains_key(name) || varying_names.contains(name) => {}
            name => {
                return Err(format!(
                    "unknown identifier `{name}` in the fragment output expression"
                ));
            }
        }
    }
    // Unwrap a whole-expression clamp(x, 0.0, 1.0).
    let mut expr = expanded.clone();
    if let Some(args) = outer_call(&expr, "clamp") {
        if args.len() == 3 {
            expr = args[0].clone();
        }
    }
    // Whole-expression greyscale conversion (before the vec4 forms below,
    // whose first-identifier heuristic would otherwise misread the sampler
    // uniform inside the expanded texture call).
    if let Some(alpha_from_texture) = is_gray_factor(&expr, &sampler_uniform) {
        return Ok((
            FragMode::GrayTexture { alpha_from_texture },
            sampler_uniform,
        ));
    }
    // mix(texture, varying, factor) whole-expression form.
    if let Some(args) = outer_call(&expr, "mix") {
        if args.len() == 3 {
            let factor = parse_numeric_arg(&args[2]).ok_or_else(|| {
                "mix() with a non-constant factor is outside the lowering subset".to_string()
            })?;
            let a_is_tex = args[0].iter().any(|t| t == "texture2D" || t == "texture");
            let b_is_var = identifiers_in(&args[1])
                .iter()
                .any(|i| varying_names.contains(i));
            if a_is_tex && b_is_var {
                return Ok((FragMode::MixTextureVarying { factor }, sampler_uniform));
            }
            return Err(
                "mix() is only lowered for mix(texture, varyingColour, constant)".to_string(),
            );
        }
    }
    // vec4(tex.rgb, 1.0) / vec4(uniform.rgb, 1.0) forms + constant vec4.
    if let Some(args) = outer_call(&expr, "vec4") {
        if args.len() == 2 {
            let second_is_one = parse_numeric_arg(&args[1]).is_some_and(|v| v == 1.0);
            let first_has_tex = args[0].iter().any(|t| t == "texture2D" || t == "texture");
            if second_is_one && first_has_tex {
                return Ok((FragMode::TextureOpaque, sampler_uniform));
            }
            let first_ident = identifiers_in(&args[0]);
            if second_is_one {
                if let Some(name) = first_ident.first() {
                    if uniform_map.contains_key(name) {
                        return Ok((
                            FragMode::UniformColor {
                                uniform: name.clone(),
                            },
                            sampler_uniform,
                        ));
                    }
                }
            }
        }
        if args.len() == 4 {
            // vec4(varying.rgb, varying.a) / vec4(uniform.rgb, uniform.a)
            let idents0 = identifiers_in(&args[0]);
            if let Some(name) = idents0.first() {
                let all_same = [args[1].clone(), args[2].clone()]
                    .iter()
                    .all(|a| identifiers_in(a).first().is_some_and(|i| i == name));
                if all_same && varying_names.contains(name) {
                    return Ok((FragMode::VaryingColor, sampler_uniform));
                }
                if all_same && uniform_map.contains_key(name) {
                    return Ok((
                        FragMode::UniformColor {
                            uniform: name.clone(),
                        },
                        sampler_uniform,
                    ));
                }
            }
            // Constant vec4(r,g,b,a) with numeric args.
            let numeric: Option<Vec<f32>> = args.iter().map(|a| parse_numeric_arg(a)).collect();
            if let Some(values) = numeric.and_then(|v| {
                if v.len() == 4 {
                    Some([v[0], v[1], v[2], v[3]])
                } else {
                    None
                }
            }) {
                return Ok((FragMode::ConstantColor(values), sampler_uniform));
            }
        }
        if args.len() == 1 {
            if let Some(values) = parse_numeric_arg(&args[0]).map(|v| [v, v, v, v]) {
                return Ok((FragMode::ConstantColor(values), sampler_uniform));
            }
        }
    }
    // Product-of-factors analysis.
    let factors = split_product(&expr);
    let mut has_texture = false;
    let mut texture_factor_index: Option<usize> = None;
    let mut varying_factor = false;
    let mut uniform_factor: Option<String> = None;
    let mut lighting = false;
    let mut gray: Option<bool> = None;
    for (index, factor) in factors.iter().enumerate() {
        let factor = strip_parens_outer(factor);
        if let Some(alpha) = is_gray_factor(&factor, &sampler_uniform) {
            gray = Some(alpha);
            has_texture = true;
            texture_factor_index = Some(index);
            continue;
        }
        if factor_is_texture(&factor).is_some() {
            has_texture = true;
            texture_factor_index = Some(index);
            continue;
        }
        // Lighting factor: dot(normalize(...), ...) style.
        let idents = identifiers_in(&factor);
        let has_dot = factor.iter().any(|t| t == "dot");
        let has_normalize = factor.iter().any(|t| t == "normalize");
        let mentions_normal = idents
            .iter()
            .any(|i| i.to_ascii_lowercase().contains("normal"));
        if has_dot && has_normalize && mentions_normal {
            lighting = true;
            continue;
        }
        if has_dot && mentions_normal {
            lighting = true;
            continue;
        }
        // Varying / uniform colour factors: single ident (+ swizzle).
        let core: Vec<String> = factor.iter().take_while(|t| *t != ".").cloned().collect();
        if core.len() == 1 {
            let name = &core[0];
            if varying_names.contains(name) {
                varying_factor = true;
                continue;
            }
            if uniform_map.contains_key(name) {
                if uniform_factor.is_some() && uniform_factor.as_deref() != Some(name.as_str()) {
                    return Err(format!(
                        "two different uniform colour factors ({:?}, {name}) are outside the lowering subset",
                        uniform_factor
                    ));
                }
                uniform_factor = Some(name.clone());
                continue;
            }
        }
        if outer_call(&factor, "vec4").is_some() {
            // vec4(constant) as a factor: colour-constant multiply.
            if let Some(args) = outer_call(&factor, "vec4") {
                let numeric: Option<Vec<f32>> = args.iter().map(|a| parse_numeric_arg(a)).collect();
                if let Some(mut values) = numeric {
                    if values.len() == 1 {
                        values = vec![values[0]; 4];
                    }
                    if values.len() == 4 {
                        if factors.len() == 1 {
                            return Ok((
                                FragMode::ConstantColor([
                                    values[0], values[1], values[2], values[3],
                                ]),
                                sampler_uniform,
                            ));
                        }
                        // Constant multiply of a texture: treat as texture
                        // times uniform-equivalent — but we have no uniform;
                        // fold into Texture when the constant is white,
                        // otherwise reject precisely.
                        if values.iter().all(|v| *v == 1.0) {
                            continue;
                        }
                        return Err(
                            "multiplying a texture by a non-white constant vec4 is outside the lowering subset (use a uniform colour)"
                                .to_string(),
                        );
                    }
                }
            }
        }
        return Err(format!(
            "fragment output factor '{}' is outside the lowering subset (expected a texture sample, a varying/uniform colour, a constant, or simple dot/normalize lighting)",
            join_tokens(&factor)
        ));
    }
    let _ = texture_factor_index;
    let specular = expr.iter().any(|t| t == "pow");
    let mode = if let Some(alpha_from_texture) = gray {
        if varying_factor {
            FragMode::GrayTextureTimesVarying { alpha_from_texture }
        } else {
            FragMode::GrayTexture { alpha_from_texture }
        }
    } else if lighting {
        if has_texture {
            FragMode::LitTexture { specular }
        } else {
            FragMode::LitColor { specular }
        }
    } else if has_texture {
        match (varying_factor, &uniform_factor) {
            (true, Some(uniform)) => FragMode::TextureTimesVaryingAndUniform {
                uniform: uniform.clone(),
            },
            (true, None) => FragMode::TextureTimesVarying,
            (false, Some(uniform)) => FragMode::TextureTimesUniform {
                uniform: uniform.clone(),
            },
            (false, None) => FragMode::Texture,
        }
    } else if varying_factor && uniform_factor.is_none() {
        FragMode::VaryingColor
    } else if let Some(uniform) = uniform_factor {
        FragMode::UniformColor { uniform }
    } else {
        return Err(format!(
            "fragment output '{}' is outside the lowering subset (expected texture/varying/uniform/constant colour or simple lighting)",
            join_tokens(&expr)
        ));
    };
    Ok((mode, sampler_uniform))
}

/// Compile one GLSL shader (subset). Err is a precise diagnostic string.
pub fn compile_glsl(source: &str, kind: GlShaderKind) -> Result<LoweredShader, String> {
    if source.len() > MAX_SHADER_SOURCE_BYTES {
        return Err(format!(
            "shader source is {} bytes, exceeding the {MAX_SHADER_SOURCE_BYTES}-byte cap",
            source.len()
        ));
    }
    if source.trim().is_empty() {
        return Err("shader source is empty (no glShaderSource data)".to_string());
    }
    let (version, cleaned) = preprocess(source, kind)?;
    let tokens = tokenize(&cleaned);
    let body_text = find_main_body(&cleaned)?;
    let body_tokens = tokenize(&body_text);
    let (uniforms, attribs, varyings_in, varyings_out, blocks) =
        parse_global_segments(&tokens, kind, version)?;
    // Duplicate global names in one stage are a compile error.
    let mut seen: HashSet<String> = HashSet::new();
    for decl in uniforms
        .iter()
        .chain(&attribs)
        .chain(&varyings_in)
        .chain(&varyings_out)
    {
        if !seen.insert(decl.name.clone()) {
            return Err(format!("duplicate global declaration `{}`", decl.name));
        }
    }
    for block in &blocks {
        if !seen.insert(block.name.clone()) {
            return Err(format!("duplicate uniform block `{}`", block.name));
        }
    }
    let main = analyze_main(&body_tokens, kind)?;
    // Reject texture sampling of non-2D samplers early via classify.
    let (frag_mode, vert_mode, sampler_uniform) = match kind {
        GlShaderKind::Vertex => {
            let mode = classify_vertex(&main, &attribs, &uniforms, &varyings_out)?;
            (None, Some(mode), None)
        }
        GlShaderKind::Fragment => {
            let (mode, sampler) =
                classify_fragment(&main, &uniforms, &varyings_in, &varyings_out, version)?;
            (Some(mode), None, sampler)
        }
    };
    Ok(LoweredShader {
        kind,
        version_text: format!(
            "{}{}",
            version.num,
            if version.is_es() { " es" } else { "" }
        ),
        uniforms,
        attribs,
        varyings_in,
        varyings_out,
        blocks,
        frag_mode,
        vert_mode,
        alpha_test: main.alpha_test,
        sampler_uniform,
    })
}

fn variant_and_flags(frag: &FragMode, vert: &VertMode, alpha_test: bool) -> (Variant, u32) {
    let variant = frag.variant();
    let mut flags = 0u32;
    if frag.has_texture() {
        flags |= 1;
    }
    if alpha_test {
        flags |= 2;
    }
    if vert.mvp_uniform.is_some() {
        flags |= 4;
    }
    if matches!(
        frag,
        FragMode::GrayTexture { .. } | FragMode::GrayTextureTimesVarying { .. }
    ) {
        flags |= 8;
    }
    (variant, flags)
}

fn block_member_layout(type_name: &str, array_size: u32, cursor: usize) -> (usize, usize) {
    let size_of = |t: &str| -> (usize, usize) {
        match t {
            "bool" | "int" | "uint" | "float" => (4, 4),
            "vec2" | "ivec2" | "uvec2" | "bvec2" => (8, 8),
            "vec3" | "ivec3" | "uvec3" | "bvec3" => (16, 12),
            "vec4" | "ivec4" | "uvec4" | "bvec4" => (16, 16),
            "mat2" => (16, 32),
            "mat3" => (16, 48),
            "mat4" => (16, 64),
            _ => (4, 4),
        }
    };
    let (align, elem) = size_of(type_name);
    let start = cursor.div_ceil(align) * align;
    let stride = if array_size > 1 { elem.max(16) } else { elem };
    (start, stride * array_size.max(1) as usize)
}

fn transpose_matrix(values: &[f32], cols: usize, rows: usize) -> Vec<f32> {
    // Input is column-major cols*rows; output is the transpose, also
    // column-major, with dimensions rows x cols.
    let mut out = vec![0.0f32; cols * rows];
    for c in 0..cols {
        for r in 0..rows {
            out[r * cols + c] = values[c * rows + r];
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Context operations
// ---------------------------------------------------------------------------

impl GlContext {
    // -- shaders ----------------------------------------------------------------

    pub fn create_shader(&mut self, shader_type: u32) -> GlResult<u32> {
        let result = (|| {
            let kind = match shader_type {
                GL_VERTEX_SHADER => Some(GlShaderKind::Vertex),
                GL_FRAGMENT_SHADER => Some(GlShaderKind::Fragment),
                GL_GEOMETRY_SHADER => {
                    return Err(GlError::unsupported(format!(
                        "geometry shaders (type {shader_type:#06x}) have no CPU lowering; the supported stages are vertex and fragment"
                    )));
                }
                GL_TESS_CONTROL_SHADER | GL_TESS_EVALUATION_SHADER | GL_COMPUTE_SHADER => {
                    return Err(GlError::unsupported(format!(
                        "shader type {shader_type:#06x} (tessellation/compute) has no CPU lowering; the supported stages are vertex and fragment"
                    )));
                }
                other => {
                    return Err(GlError::new(
                        GL_INVALID_ENUM,
                        format!("unknown shader type {other:#06x}"),
                    ));
                }
            };
            let id = self.alloc_shader_id();
            self.shaders.insert(
                id,
                GlShader {
                    id,
                    kind,
                    kind_code: shader_type,
                    source: String::new(),
                    compiled: false,
                    info_log: String::new(),
                    delete_pending: false,
                    lowered: None,
                },
            );
            Ok(id)
        })();
        self.finish(result)
    }

    pub fn shader_source(&mut self, shader: u32, source: String) -> GlResult<()> {
        let result = (|| {
            let obj = self.shader_mut(shader)?;
            obj.source = source;
            obj.compiled = false;
            obj.lowered = None;
            obj.info_log.clear();
            Ok(())
        })();
        self.finish(result)
    }

    pub fn compile_shader(&mut self, shader: u32) -> GlResult<()> {
        let result = (|| {
            let obj = self.shader_mut(shader)?;
            let kind = obj.kind.ok_or_else(|| {
                GlError::invalid_operation(format!("shader {shader} has no vertex/fragment type"))
            })?;
            match compile_glsl(&obj.source.clone(), kind) {
                Ok(lowered) => {
                    obj.compiled = true;
                    obj.info_log.clear();
                    obj.lowered = Some(lowered);
                }
                Err(message) => {
                    obj.compiled = false;
                    obj.lowered = None;
                    obj.info_log = format!("ERROR: 0:{kind:?}: {message}");
                }
            }
            Ok(())
        })();
        self.finish(result)
    }

    fn shader_mut(&mut self, shader: u32) -> GlResult<&mut GlShader> {
        self.shaders.get_mut(&shader).ok_or_else(|| {
            GlError::invalid_operation(format!("shader {shader} is not a live shader object"))
        })
    }

    pub fn get_shaderiv(&mut self, shader: u32, pname: u32) -> GlResult<i32> {
        let result = (|| {
            let obj = self.shaders.get(&shader).ok_or_else(|| {
                GlError::invalid_operation(format!("shader {shader} is not live"))
            })?;
            Ok(match pname {
                GL_COMPILE_STATUS => i32::from(obj.compiled),
                GL_INFO_LOG_LENGTH => {
                    if obj.info_log.is_empty() {
                        0
                    } else {
                        obj.info_log.len() as i32 + 1
                    }
                }
                GL_SHADER_TYPE => obj.kind_code as i32,
                GL_DELETE_STATUS => i32::from(obj.delete_pending),
                _ => {
                    return Err(GlError::new(
                        GL_INVALID_ENUM,
                        format!("unknown glGetShaderiv pname {pname:#06x}"),
                    ));
                }
            })
        })();
        self.finish(result)
    }

    pub fn get_shader_info_log(&self, shader: u32) -> GlResult<String> {
        let obj = self
            .shaders
            .get(&shader)
            .ok_or_else(|| GlError::invalid_operation(format!("shader {shader} is not live")))?;
        Ok(obj.info_log.clone())
    }

    pub fn get_shader_source(&self, shader: u32) -> GlResult<String> {
        let obj = self
            .shaders
            .get(&shader)
            .ok_or_else(|| GlError::invalid_operation(format!("shader {shader} is not live")))?;
        Ok(obj.source.clone())
    }

    pub fn delete_shader(&mut self, shader: u32) {
        if shader == 0 || !self.shaders.contains_key(&shader) {
            return;
        }
        let attached = self.programs.values().any(|p| p.attached.contains(&shader));
        if attached {
            if let Some(obj) = self.shaders.get_mut(&shader) {
                obj.delete_pending = true;
            }
        } else {
            self.shaders.remove(&shader);
        }
    }

    #[must_use]
    pub fn is_shader(&self, id: u32) -> bool {
        id != 0 && self.shaders.contains_key(&id)
    }

    // -- programs ------------------------------------------------------------------

    pub fn create_program(&mut self) -> GlResult<u32> {
        let result = (|| {
            let id = self.alloc_program_id();
            self.programs.insert(
                id,
                GlProgram {
                    id,
                    attached: Vec::new(),
                    linked: false,
                    validated: false,
                    info_log: String::new(),
                    uniforms: Vec::new(),
                    attribs: Vec::new(),
                    blocks: Vec::new(),
                    block_bindings: HashMap::new(),
                    pending_attrib_locations: HashMap::new(),
                    lowered: None,
                },
            );
            Ok(id)
        })();
        self.finish(result)
    }

    pub fn attach_shader(&mut self, program: u32, shader: u32) -> GlResult<()> {
        let result = (|| {
            if !self.shaders.contains_key(&shader) {
                return Err(GlError::invalid_operation(format!(
                    "shader {shader} is not a live shader object"
                )));
            }
            let prog = self.program_mut(program)?;
            if prog.attached.contains(&shader) {
                return Err(GlError::invalid_operation(format!(
                    "shader {shader} is already attached to program {program}"
                )));
            }
            prog.attached.push(shader);
            prog.linked = false;
            prog.lowered = None;
            Ok(())
        })();
        self.finish(result)
    }

    pub fn detach_shader(&mut self, program: u32, shader: u32) -> GlResult<()> {
        let result = (|| {
            let prog = self.program_mut(program)?;
            let Some(pos) = prog.attached.iter().position(|&s| s == shader) else {
                return Err(GlError::invalid_operation(format!(
                    "shader {shader} is not attached to program {program}"
                )));
            };
            prog.attached.remove(pos);
            prog.linked = false;
            prog.lowered = None;
            // A delete-pending shader dies once detached everywhere.
            let still_attached = self.programs.values().any(|p| p.attached.contains(&shader));
            if !still_attached {
                if self.shaders.get(&shader).is_some_and(|s| s.delete_pending) {
                    self.shaders.remove(&shader);
                }
            }
            Ok(())
        })();
        self.finish(result)
    }

    fn program_mut(&mut self, program: u32) -> GlResult<&mut GlProgram> {
        self.programs.get_mut(&program).ok_or_else(|| {
            GlError::invalid_operation(format!("program {program} is not a live program object"))
        })
    }

    pub fn link_program(&mut self, program: u32) -> GlResult<()> {
        let result = (|| {
            let (attached, pending) = {
                let prog = self.programs.get(&program).ok_or_else(|| {
                    GlError::invalid_operation(format!("program {program} is not live"))
                })?;
                (prog.attached.clone(), prog.pending_attrib_locations.clone())
            };
            let link = |ctx: &GlContext| -> Result<(), String> {
                let mut vs_id: Option<u32> = None;
                let mut fs_id: Option<u32> = None;
                for &sid in &attached {
                    let shader = ctx
                        .shaders
                        .get(&sid)
                        .ok_or_else(|| format!("attached shader {sid} no longer exists"))?;
                    match shader.kind {
                        Some(GlShaderKind::Vertex) => {
                            if vs_id.is_some() {
                                return Err(format!(
                                    "multiple vertex shaders attached ({:?} and {sid}); exactly one vertex shader is supported",
                                    vs_id
                                ));
                            }
                            vs_id = Some(sid);
                        }
                        Some(GlShaderKind::Fragment) => {
                            if fs_id.is_some() {
                                return Err(format!(
                                    "multiple fragment shaders attached ({:?} and {sid}); exactly one fragment shader is supported",
                                    fs_id
                                ));
                            }
                            fs_id = Some(sid);
                        }
                        None => return Err(format!("shader {sid} has no stage")),
                    }
                    if !shader.compiled {
                        return Err(format!(
                            "attached {} shader {sid} did not compile{}",
                            shader.kind.map_or("?", |k| k.name()),
                            if shader.info_log.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", shader.info_log)
                            }
                        ));
                    }
                }
                let vs_id = vs_id.ok_or_else(|| {
                    "no vertex shader attached (exactly one vertex shader is required)".to_string()
                })?;
                let fs_id = fs_id.ok_or_else(|| {
                    "no fragment shader attached (exactly one fragment shader is required)"
                        .to_string()
                })?;
                let vs = ctx.shaders[&vs_id].lowered.as_ref().unwrap();
                let fs = ctx.shaders[&fs_id].lowered.as_ref().unwrap();
                // Varying compatibility.
                for input in &fs.varyings_in {
                    let written = vs.varyings_out.iter().find(|o| o.name == input.name);
                    match written {
                        None => {
                            return Err(format!(
                                "fragment shader reads varying `{}` but the vertex shader does not write it",
                                input.name
                            ));
                        }
                        Some(out) if out.type_name != input.type_name => {
                            return Err(format!(
                                "varying `{}` type mismatch: vertex writes {}, fragment reads {}",
                                input.name, out.type_name, input.type_name
                            ));
                        }
                        _ => {}
                    }
                }
                // Uniform merge.
                let mut merged: Vec<Decl> = Vec::new();
                let mut merge = |decls: &[Decl], stage: &str| -> Result<(), String> {
                    for decl in decls {
                        if let Some(existing) = merged.iter().find(|d| d.name == decl.name) {
                            if existing.type_name != decl.type_name
                                || existing.array_size != decl.array_size
                            {
                                return Err(format!(
                                    "uniform `{}` has mismatched declarations across stages ({}: {}[{}] vs earlier {}[{}])",
                                    decl.name,
                                    stage,
                                    decl.type_name,
                                    decl.array_size,
                                    existing.type_name,
                                    existing.array_size
                                ));
                            }
                        } else {
                            merged.push(decl.clone());
                        }
                    }
                    Ok(())
                };
                merge(&vs.uniforms, "vertex")?;
                merge(&fs.uniforms, "fragment")?;
                Ok(())
            };
            // Perform the merge manually here because `link` borrows ctx.
            let merge_result = link(self);
            let prog = self.programs.get_mut(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            match merge_result {
                Err(message) => {
                    prog.linked = false;
                    prog.validated = false;
                    prog.lowered = None;
                    prog.uniforms.clear();
                    prog.attribs.clear();
                    prog.blocks.clear();
                    prog.info_log = format!("ERROR: link failed: {message}");
                    Ok(())
                }
                Ok(()) => {
                    let (vs, fs) = {
                        let vs_id = attached
                            .iter()
                            .copied()
                            .find(|&sid| {
                                self.shaders
                                    .get(&sid)
                                    .is_some_and(|s| s.kind == Some(GlShaderKind::Vertex))
                            })
                            .unwrap();
                        let fs_id = attached
                            .iter()
                            .copied()
                            .find(|&sid| {
                                self.shaders
                                    .get(&sid)
                                    .is_some_and(|s| s.kind == Some(GlShaderKind::Fragment))
                            })
                            .unwrap();
                        (
                            self.shaders[&vs_id].lowered.clone().unwrap(),
                            self.shaders[&fs_id].lowered.clone().unwrap(),
                        )
                    };
                    // Uniforms with locations.
                    let mut uniforms: Vec<UniformInfo> = Vec::new();
                    let mut location: i32 = 0;
                    let mut merged_decls: Vec<Decl> = Vec::new();
                    for decl in vs.uniforms.iter().chain(&fs.uniforms) {
                        if merged_decls.iter().any(|d| d.name == decl.name) {
                            continue;
                        }
                        merged_decls.push(decl.clone());
                        let allocated = decl.array_size.max(1) as i32;
                        uniforms.push(UniformInfo {
                            name: decl.name.clone(),
                            location,
                            gl_type: glsl_type_code(&decl.type_name),
                            type_name: decl.type_name.clone(),
                            size: decl.array_size.max(1) as i32,
                            value: default_uniform_value(&decl.type_name),
                        });
                        location += allocated;
                    }
                    // Blocks (merged by name).
                    let mut blocks: Vec<UniformBlockInfo> = Vec::new();
                    for bdecl in vs.blocks.iter().chain(&fs.blocks) {
                        if blocks.iter().any(|b| b.name == bdecl.name) {
                            continue;
                        }
                        let index = blocks.len();
                        let mut members = Vec::new();
                        let mut cursor = 0usize;
                        for member in &bdecl.members {
                            let (offset, size) =
                                block_member_layout(&member.type_name, member.array_size, cursor);
                            cursor = offset + size;
                            members.push(UniformBlockMember {
                                name: member.name.clone(),
                                type_name: member.type_name.clone(),
                                gl_type: glsl_type_code(&member.type_name),
                                offset,
                                size_bytes: size,
                                location: -1,
                            });
                        }
                        let data_size = cursor.div_ceil(16) * 16;
                        blocks.push(UniformBlockInfo {
                            name: bdecl.name.clone(),
                            index,
                            members,
                            data_size,
                        });
                    }
                    for block in blocks.iter_mut() {
                        for member in block.members.iter_mut() {
                            member.location = location;
                            location += 1;
                        }
                    }
                    // Attributes.
                    let mut attribs: Vec<AttribInfo> = Vec::new();
                    let mut used_locations: HashSet<u32> = HashSet::new();
                    for decl in &vs.attribs {
                        let known = match decl.name.as_str() {
                            "a_position" => Some(0),
                            "a_color" => Some(1),
                            "a_texCoord" => Some(2),
                            "a_normal" => Some(3),
                            _ => None,
                        };
                        let loc = if let Some(&bound) = pending.get(&decl.name) {
                            bound
                        } else if let Some(k) = known.filter(|k| !used_locations.contains(k)) {
                            k
                        } else {
                            let mut candidate = 0u32;
                            while used_locations.contains(&candidate) {
                                candidate += 1;
                            }
                            candidate
                        };
                        if !used_locations.insert(loc) && pending.contains_key(&decl.name) {
                            prog.info_log = format!(
                                "ERROR: link failed: duplicate attribute location {loc} for `{}`",
                                decl.name
                            );
                            prog.linked = false;
                            prog.lowered = None;
                            return Ok(());
                        }
                        attribs.push(AttribInfo {
                            name: decl.name.clone(),
                            location: loc,
                            gl_type: glsl_type_code(&decl.type_name),
                            type_name: decl.type_name.clone(),
                            size: decl.array_size.max(1) as i32,
                        });
                    }
                    let frag = fs.frag_mode.clone().unwrap();
                    let vert = vs.vert_mode.clone().unwrap();
                    let alpha_test = fs.alpha_test.clone();
                    let (variant, flags) = variant_and_flags(&frag, &vert, alpha_test.is_some());
                    prog.uniforms = uniforms;
                    prog.attribs = attribs;
                    prog.blocks = blocks;
                    prog.linked = true;
                    prog.validated = false;
                    prog.info_log.clear();
                    prog.lowered = Some(LoweredProgram {
                        variant,
                        material_key: MaterialKey::new(variant, flags),
                        frag,
                        vert,
                        sampler_uniform: fs.sampler_uniform.clone(),
                        alpha_test,
                    });
                    Ok(())
                }
            }
        })();
        self.finish(result)
    }

    pub fn validate_program(&mut self, program: u32) -> GlResult<()> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            if !prog.linked {
                return Err(GlError::invalid_operation(format!(
                    "program {program} cannot be validated: it is not linked"
                )));
            }
            // Sampler completeness on the units the program samples.
            let mut problems: Vec<String> = Vec::new();
            if let Some(lowered) = &prog.lowered {
                if let Some(sampler_name) = &lowered.sampler_uniform {
                    let unit = prog
                        .uniforms
                        .iter()
                        .find(|u| &u.name == sampler_name)
                        .and_then(|u| u.value.as_i32())
                        .unwrap_or(0);
                    if unit < 0 || unit as u32 >= Self::MAX_TEXTURE_UNITS {
                        problems.push(format!(
                            "sampler `{sampler_name}` points at invalid texture unit {unit}"
                        ));
                    } else {
                        let tex_id = self
                            .bound_textures
                            .get(&(unit as u32))
                            .and_then(|m| m.get(&GL_TEXTURE_2D).or_else(|| m.values().next()))
                            .copied()
                            .unwrap_or(0);
                        let complete = tex_id != 0
                            && self
                                .textures
                                .get(&tex_id)
                                .is_some_and(|t| crate::gl_tex::chain_levels_pub(t) > 0);
                        if !complete {
                            problems.push(format!(
                                "sampler `{sampler_name}` (unit {unit}) has no complete texture bound"
                            ));
                        }
                    }
                }
            }
            let prog = self
                .programs
                .get_mut(&program)
                .unwrap_or_else(|| unreachable!());
            if problems.is_empty() {
                prog.validated = true;
                prog.info_log.clear();
            } else {
                prog.validated = false;
                prog.info_log = format!("ERROR: validation failed: {}", problems.join("; "));
            }
            Ok(())
        })();
        self.finish(result)
    }

    pub fn use_program(&mut self, program: u32) -> GlResult<()> {
        let result = (|| {
            if program == 0 {
                self.current_program = 0;
                return Ok(());
            }
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            if !prog.linked {
                return Err(GlError::invalid_operation(format!(
                    "glUseProgram({program}) requires a linked program (link status is false)"
                )));
            }
            self.current_program = program;
            Ok(())
        })();
        self.finish(result)
    }

    pub fn get_programiv(&mut self, program: u32, pname: u32) -> GlResult<i32> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            Ok(match pname {
                GL_LINK_STATUS => i32::from(prog.linked),
                GL_VALIDATE_STATUS => i32::from(prog.validated),
                GL_INFO_LOG_LENGTH => {
                    if prog.info_log.is_empty() {
                        0
                    } else {
                        prog.info_log.len() as i32 + 1
                    }
                }
                GL_ATTACHED_SHADERS => prog.attached.len() as i32,
                GL_ACTIVE_UNIFORMS => prog.uniforms.len() as i32,
                GL_ACTIVE_ATTRIBUTES => prog.attribs.len() as i32,
                GL_ACTIVE_UNIFORM_BLOCKS => prog.blocks.len() as i32,
                _ => {
                    return Err(GlError::new(
                        GL_INVALID_ENUM,
                        format!("unknown glGetProgramiv pname {pname:#06x}"),
                    ));
                }
            })
        })();
        self.finish(result)
    }

    pub fn get_program_info_log(&self, program: u32) -> GlResult<String> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        Ok(prog.info_log.clone())
    }

    pub fn delete_program(&mut self, program: u32) {
        if program == 0 {
            return;
        }
        if self.current_program == program {
            self.current_program = 0;
        }
        if let Some(prog) = self.programs.remove(&program) {
            for shader in prog.attached {
                let still = self.programs.values().any(|p| p.attached.contains(&shader));
                if !still && self.shaders.get(&shader).is_some_and(|s| s.delete_pending) {
                    self.shaders.remove(&shader);
                }
            }
        }
    }

    #[must_use]
    pub fn is_program(&self, id: u32) -> bool {
        id != 0 && self.programs.contains_key(&id)
    }

    pub fn program_lowered(&self, program: u32) -> Option<&LoweredProgram> {
        self.programs.get(&program).and_then(|p| p.lowered.as_ref())
    }

    pub fn program_material_key(&self, program: u32) -> GlResult<MaterialKey> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        prog.lowered
            .as_ref()
            .map(|l| l.material_key)
            .ok_or_else(|| {
                GlError::invalid_operation(format!(
                    "program {program} has no lowering (not linked)"
                ))
            })
    }

    pub fn current_material_key(&self) -> GlResult<MaterialKey> {
        self.program_material_key(self.current_program)
    }

    // -- reflection ---------------------------------------------------------------

    pub fn get_uniform_location(&mut self, program: u32, name: &str) -> GlResult<i32> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            if !prog.linked {
                return Err(GlError::invalid_operation(format!(
                    "program {program} is not linked; glGetUniformLocation is invalid"
                )));
            }
            let clean = name.trim().strip_suffix("[0]").unwrap_or(name.trim());
            // Block member: "Block.member" or "instance.member".
            if let Some((block_name, member)) = clean.split_once('.') {
                for block in &prog.blocks {
                    if block.name == block_name {
                        for m in &block.members {
                            if m.name == member {
                                return Ok(m.location);
                            }
                        }
                    }
                }
            }
            for uniform in &prog.uniforms {
                if uniform.name == clean {
                    return Ok(uniform.location);
                }
            }
            // Cocos sampler alias: CC_Texture0 <-> u_texture.
            let alias = match clean {
                "u_texture" => Some("CC_Texture0"),
                "CC_Texture0" => Some("u_texture"),
                _ => None,
            };
            if let Some(alias) = alias {
                for uniform in &prog.uniforms {
                    if uniform.name == alias {
                        return Ok(uniform.location);
                    }
                }
            }
            Ok(-1)
        })();
        self.finish(result)
    }

    pub fn get_attrib_location(&mut self, program: u32, name: &str) -> GlResult<i32> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            if !prog.linked {
                return Err(GlError::invalid_operation(format!(
                    "program {program} is not linked; glGetAttribLocation is invalid"
                )));
            }
            Ok(prog
                .attribs
                .iter()
                .find(|a| a.name == name)
                .map_or(-1, |a| a.location as i32))
        })();
        self.finish(result)
    }

    pub fn bind_attrib_location(
        &mut self,
        program: u32,
        location: u32,
        name: &str,
    ) -> GlResult<()> {
        let result = (|| {
            let prog = self.program_mut(program)?;
            // Recorded for the next link (GL: calls after link have no
            // effect on the current link; relinking applies them).
            prog.pending_attrib_locations
                .insert(name.to_string(), location);
            Ok(())
        })();
        self.finish(result)
    }

    pub fn get_active_uniform(&mut self, program: u32, index: u32) -> GlResult<UniformInfo> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            prog.uniforms.get(index as usize).cloned().ok_or_else(|| {
                GlError::invalid_value(format!(
                    "active uniform index {index} out of range ({} active)",
                    prog.uniforms.len()
                ))
            })
        })();
        self.finish(result)
    }

    pub fn get_active_attrib(&mut self, program: u32, index: u32) -> GlResult<AttribInfo> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            prog.attribs.get(index as usize).cloned().ok_or_else(|| {
                GlError::invalid_value(format!(
                    "active attrib index {index} out of range ({} active)",
                    prog.attribs.len()
                ))
            })
        })();
        self.finish(result)
    }

    // -- uniform setters/getters (current program) ---------------------------------

    fn set_current_uniform(&mut self, location: i32, value: UniformValue) -> GlResult<()> {
        if self.current_program == 0 {
            return Err(GlError::invalid_operation(
                "no current program for glUniform* (call glUseProgram first)",
            ));
        }
        if location < 0 {
            return Ok(()); // GL: -1 locations are silently ignored.
        }
        let program = self.current_program;
        let prog = self.programs.get_mut(&program).ok_or_else(|| {
            GlError::invalid_operation(format!("current program {program} is not live"))
        })?;
        if !prog.linked {
            return Err(GlError::invalid_operation(format!(
                "current program {program} is not linked"
            )));
        }
        let Some(uniform) = prog
            .uniforms
            .iter_mut()
            .find(|u| location >= u.location && location < u.location + u.size.max(1))
        else {
            return Err(GlError::invalid_operation(format!(
                "uniform location {location} is not an active uniform of program {program}"
            )));
        };
        // Type compatibility by category.
        let expected = uniform.gl_type;
        let ok = value_matches_type(value, expected);
        if !ok {
            return Err(GlError::invalid_operation(format!(
                "uniform `{}` expects GL type {expected:#06x} but a mismatched setter was used",
                uniform.name
            )));
        }
        uniform.value = value;
        Ok(())
    }

    pub fn uniform1f(&mut self, location: i32, v: f32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::Float(v));
        self.finish(r)
    }
    pub fn uniform2f(&mut self, location: i32, x: f32, y: f32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::Vec2([x, y]));
        self.finish(r)
    }
    pub fn uniform3f(&mut self, location: i32, x: f32, y: f32, z: f32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::Vec3([x, y, z]));
        self.finish(r)
    }
    pub fn uniform4f(&mut self, location: i32, x: f32, y: f32, z: f32, w: f32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::Vec4([x, y, z, w]));
        self.finish(r)
    }
    pub fn uniform1i(&mut self, location: i32, v: i32) -> GlResult<()> {
        // Sampler uniforms are set through the integer setter in GL.
        let is_sampler = self.current_program.checked_sub(1).is_some()
            && self
                .programs
                .get(&self.current_program)
                .and_then(|p| {
                    p.uniforms
                        .iter()
                        .find(|u| location >= u.location && location < u.location + u.size.max(1))
                        .map(|u| u.type_name.starts_with("sampler"))
                })
                .unwrap_or(false);
        let value = if is_sampler {
            UniformValue::Sampler(v)
        } else {
            UniformValue::Int(v)
        };
        let r = self.set_current_uniform(location, value);
        self.finish(r)
    }
    pub fn uniform2i(&mut self, location: i32, x: i32, y: i32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::IVec2([x, y]));
        self.finish(r)
    }
    pub fn uniform3i(&mut self, location: i32, x: i32, y: i32, z: i32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::IVec3([x, y, z]));
        self.finish(r)
    }
    pub fn uniform4i(&mut self, location: i32, x: i32, y: i32, z: i32, w: i32) -> GlResult<()> {
        let r = self.set_current_uniform(location, UniformValue::IVec4([x, y, z, w]));
        self.finish(r)
    }
    pub fn uniform1f_v(&mut self, location: i32, values: &[f32]) -> GlResult<()> {
        let r = (|| {
            if values.is_empty() {
                return Err(GlError::invalid_value("glUniform1fv with no values"));
            }
            self.set_current_uniform(location, UniformValue::Float(values[0]))
        })();
        self.finish(r)
    }
    pub fn uniform2f_v(&mut self, location: i32, values: &[f32]) -> GlResult<()> {
        let r = (|| {
            if values.len() < 2 {
                return Err(GlError::invalid_value(
                    "glUniform2fv requires at least 2 values",
                ));
            }
            self.set_current_uniform(location, UniformValue::Vec2([values[0], values[1]]))
        })();
        self.finish(r)
    }
    pub fn uniform3f_v(&mut self, location: i32, values: &[f32]) -> GlResult<()> {
        let r = (|| {
            if values.len() < 3 {
                return Err(GlError::invalid_value(
                    "glUniform3fv requires at least 3 values",
                ));
            }
            self.set_current_uniform(
                location,
                UniformValue::Vec3([values[0], values[1], values[2]]),
            )
        })();
        self.finish(r)
    }
    pub fn uniform4f_v(&mut self, location: i32, values: &[f32]) -> GlResult<()> {
        let r = (|| {
            if values.len() < 4 {
                return Err(GlError::invalid_value(
                    "glUniform4fv requires at least 4 values",
                ));
            }
            self.set_current_uniform(
                location,
                UniformValue::Vec4([values[0], values[1], values[2], values[3]]),
            )
        })();
        self.finish(r)
    }
    pub fn uniform1i_v(&mut self, location: i32, values: &[i32]) -> GlResult<()> {
        let r = (|| {
            if values.is_empty() {
                return Err(GlError::invalid_value("glUniform1iv with no values"));
            }
            self.uniform1i(location, values[0])
        })();
        self.finish(r)
    }
    pub fn uniform2i_v(&mut self, location: i32, values: &[i32]) -> GlResult<()> {
        let r = (|| {
            if values.len() < 2 {
                return Err(GlError::invalid_value(
                    "glUniform2iv requires at least 2 values",
                ));
            }
            self.set_current_uniform(location, UniformValue::IVec2([values[0], values[1]]))
        })();
        self.finish(r)
    }
    pub fn uniform3i_v(&mut self, location: i32, values: &[i32]) -> GlResult<()> {
        let r = (|| {
            if values.len() < 3 {
                return Err(GlError::invalid_value(
                    "glUniform3iv requires at least 3 values",
                ));
            }
            self.set_current_uniform(
                location,
                UniformValue::IVec3([values[0], values[1], values[2]]),
            )
        })();
        self.finish(r)
    }
    pub fn uniform4i_v(&mut self, location: i32, values: &[i32]) -> GlResult<()> {
        let r = (|| {
            if values.len() < 4 {
                return Err(GlError::invalid_value(
                    "glUniform4iv requires at least 4 values",
                ));
            }
            self.set_current_uniform(
                location,
                UniformValue::IVec4([values[0], values[1], values[2], values[3]]),
            )
        })();
        self.finish(r)
    }

    /// Matrix setter. `values` are column-major `cols*rows` floats as
    /// uploaded; when `transpose` is true the effective matrix is the
    /// transpose (stored internally in column-major effective form, which
    /// is what getters with matching transpose semantics return).
    #[allow(clippy::too_many_arguments)]
    pub fn uniform_matrix(
        &mut self,
        location: i32,
        cols: usize,
        rows: usize,
        transpose: bool,
        values: &[f32],
    ) -> GlResult<()> {
        let r = (|| {
            if values.len() < cols * rows {
                return Err(GlError::invalid_value(format!(
                    "glUniformMatrix{cols}x{rows} requires {} values, got {}",
                    cols * rows,
                    values.len()
                )));
            }
            let effective: Vec<f32> = if transpose {
                transpose_matrix(&values[..cols * rows], cols, rows)
            } else {
                values[..cols * rows].to_vec()
            };
            // After a transpose upload the stored matrix has rows x cols
            // shape; getters need the declared shape. Store by copying
            // into the declared variant (square matrices dominate the
            // subset; non-square transpose uploads are rejected below by
            // shape mismatch in set_current_uniform).
            let value = match (cols, rows, transpose) {
                (2, 2, false) => UniformValue::Mat2(
                    effective
                        .try_into()
                        .map_err(|_| GlError::invalid_value("mat2"))?,
                ),
                (3, 3, false) => UniformValue::Mat3(
                    effective
                        .try_into()
                        .map_err(|_| GlError::invalid_value("mat3"))?,
                ),
                (4, 4, false) => UniformValue::Mat4(
                    effective
                        .try_into()
                        .map_err(|_| GlError::invalid_value("mat4"))?,
                ),
                _ if transpose && cols == rows => match cols {
                    2 => UniformValue::Mat2(
                        effective
                            .try_into()
                            .map_err(|_| GlError::invalid_value("mat2"))?,
                    ),
                    3 => UniformValue::Mat3(
                        effective
                            .try_into()
                            .map_err(|_| GlError::invalid_value("mat3"))?,
                    ),
                    _ => UniformValue::Mat4(
                        effective
                            .try_into()
                            .map_err(|_| GlError::invalid_value("mat4"))?,
                    ),
                },
                _ => {
                    return Err(GlError::unsupported(format!(
                        "glUniformMatrix{cols}x{rows} non-square forms are outside the stored-value subset (declared matrices are square mat2/mat3/mat4 here; matrices are stored as uploaded)"
                    )));
                }
            };
            self.set_current_uniform(location, value)
        })();
        self.finish(r)
    }

    pub fn get_uniform(&self, program: u32, location: i32) -> GlResult<UniformValue> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        prog.uniforms
            .iter()
            .find(|u| location >= u.location && location < u.location + u.size.max(1))
            .map(|u| u.value)
            .ok_or_else(|| {
                GlError::invalid_operation(format!(
                    "uniform location {location} is not active in program {program}"
                ))
            })
    }

    // -- uniform blocks + UBO store ------------------------------------------------

    pub fn get_uniform_block_index(&mut self, program: u32, name: &str) -> GlResult<u32> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            if !prog.linked {
                return Err(GlError::invalid_operation(format!(
                    "program {program} is not linked; glGetUniformBlockIndex is invalid"
                )));
            }
            Ok(prog
                .blocks
                .iter()
                .find(|b| b.name == name)
                .map_or(GL_INVALID_INDEX, |b| b.index as u32))
        })();
        self.finish(result)
    }

    pub fn uniform_block_binding(
        &mut self,
        program: u32,
        block_index: u32,
        binding_point: u32,
    ) -> GlResult<()> {
        let result = (|| {
            let prog = self.program_mut(program)?;
            if !prog.blocks.iter().any(|b| b.index as u32 == block_index) {
                return Err(GlError::invalid_value(format!(
                    "uniform block index {block_index} out of range ({} blocks)",
                    prog.blocks.len()
                )));
            }
            if binding_point > 255 {
                return Err(GlError::invalid_value(format!(
                    "uniform block binding point {binding_point} exceeds the 256-point cap"
                )));
            }
            prog.block_bindings
                .insert(block_index as usize, binding_point);
            Ok(())
        })();
        self.finish(result)
    }

    pub fn get_active_uniform_blockiv(
        &mut self,
        program: u32,
        block_index: u32,
        pname: u32,
    ) -> GlResult<i32> {
        let result = (|| {
            let prog = self.programs.get(&program).ok_or_else(|| {
                GlError::invalid_operation(format!("program {program} is not live"))
            })?;
            let block = prog
                .blocks
                .iter()
                .find(|b| b.index as u32 == block_index)
                .ok_or_else(|| {
                    GlError::invalid_value(format!(
                        "uniform block index {block_index} out of range"
                    ))
                })?;
            Ok(match pname {
                GL_UNIFORM_BLOCK_BINDING => prog
                    .block_bindings
                    .get(&(block_index as usize))
                    .copied()
                    .unwrap_or(0) as i32,
                GL_UNIFORM_BLOCK_DATA_SIZE => block.data_size as i32,
                GL_UNIFORM_BLOCK_ACTIVE_UNIFORMS => block.members.len() as i32,
                _ => {
                    return Err(GlError::new(
                        GL_INVALID_ENUM,
                        format!("unknown glGetActiveUniformBlockiv pname {pname:#06x}"),
                    ));
                }
            })
        })();
        self.finish(result)
    }

    pub fn get_active_uniform_block_indices(
        &self,
        program: u32,
        block_index: u32,
    ) -> GlResult<Vec<u32>> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        let block = prog
            .blocks
            .iter()
            .find(|b| b.index as u32 == block_index)
            .ok_or_else(|| {
                GlError::invalid_value(format!("uniform block index {block_index} out of range"))
            })?;
        Ok(block
            .members
            .iter()
            .map(|m| m.location.max(0) as u32)
            .collect())
    }

    pub fn get_active_uniform_block_name(
        &self,
        program: u32,
        block_index: u32,
    ) -> GlResult<String> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        prog.blocks
            .iter()
            .find(|b| b.index as u32 == block_index)
            .map(|b| b.name.clone())
            .ok_or_else(|| {
                GlError::invalid_value(format!("uniform block index {block_index} out of range"))
            })
    }

    // Minimal buffer store (uniform-buffer target only in this phase).

    pub fn gen_buffers(&mut self, count: u32) -> GlResult<Vec<u32>> {
        let result = (|| {
            if count > 4096 {
                return Err(GlError::out_of_memory(format!(
                    "requested {count} buffers exceeds the per-call cap of 4096"
                )));
            }
            let mut ids = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let id = self.alloc_buffer_id();
                self.buffers.insert(
                    id,
                    crate::gl::GlBuffer {
                        id,
                        data: Vec::new(),
                    },
                );
                ids.push(id);
            }
            Ok(ids)
        })();
        self.finish(result)
    }

    pub fn delete_buffers(&mut self, ids: &[u32]) {
        for &id in ids {
            if id == 0 {
                continue;
            }
            if self.bound_uniform_buffer == id {
                self.bound_uniform_buffer = 0;
            }
            for (point, binding) in self.uniform_block_bindings.iter_mut() {
                if binding.0 == id {
                    *binding = (0, 0, 0);
                    let _ = point;
                }
            }
            self.buffers.remove(&id);
        }
    }

    #[must_use]
    pub fn is_buffer(&self, id: u32) -> bool {
        id != 0 && self.buffers.contains_key(&id)
    }

    pub fn bind_buffer(&mut self, target: u32, id: u32) -> GlResult<()> {
        let result = (|| {
            if target != GL_UNIFORM_BUFFER {
                return Err(GlError::unsupported(format!(
                    "glBindBuffer target {target:#06x} is outside the Phase-6 subset: only GL_UNIFORM_BUFFER storage is backed here (vertex/index buffers are Phase 4)"
                )));
            }
            if id != 0 && !self.buffers.contains_key(&id) {
                // Legacy bind creates the name.
                self.buffers.insert(
                    id,
                    crate::gl::GlBuffer {
                        id,
                        data: Vec::new(),
                    },
                );
            }
            self.bound_uniform_buffer = id;
            Ok(())
        })();
        self.finish(result)
    }

    pub fn buffer_data(&mut self, target: u32, data: Option<&[u8]>, size: usize) -> GlResult<()> {
        let result = (|| {
            if target != GL_UNIFORM_BUFFER {
                return Err(GlError::unsupported(format!(
                    "glBufferData target {target:#06x} is outside the Phase-6 subset (GL_UNIFORM_BUFFER only)"
                )));
            }
            let id = self.bound_uniform_buffer;
            if id == 0 {
                return Err(GlError::invalid_operation(
                    "no buffer bound to GL_UNIFORM_BUFFER for glBufferData",
                ));
            }
            let buf = self
                .buffers
                .get_mut(&id)
                .ok_or_else(|| GlError::invalid_operation("bound uniform buffer is missing"))?;
            match data {
                Some(bytes) => {
                    if bytes.len() != size {
                        return Err(GlError::invalid_value(format!(
                            "glBufferData size {size} does not match supplied {} bytes",
                            bytes.len()
                        )));
                    }
                    buf.data = bytes.to_vec();
                }
                None => buf.data = vec![0; size],
            }
            Ok(())
        })();
        self.finish(result)
    }

    pub fn buffer_sub_data(&mut self, target: u32, offset: usize, data: &[u8]) -> GlResult<()> {
        let result = (|| {
            if target != GL_UNIFORM_BUFFER {
                return Err(GlError::unsupported(format!(
                    "glBufferSubData target {target:#06x} is outside the Phase-6 subset (GL_UNIFORM_BUFFER only)"
                )));
            }
            let id = self.bound_uniform_buffer;
            if id == 0 {
                return Err(GlError::invalid_operation(
                    "no buffer bound to GL_UNIFORM_BUFFER",
                ));
            }
            let buf = self
                .buffers
                .get_mut(&id)
                .ok_or_else(|| GlError::invalid_operation("bound uniform buffer is missing"))?;
            let end = offset
                .checked_add(data.len())
                .ok_or_else(|| GlError::invalid_value("glBufferSubData range overflows"))?;
            if end > buf.data.len() {
                return Err(GlError::invalid_value(format!(
                    "glBufferSubData range {offset}..{end} exceeds buffer size {}",
                    buf.data.len()
                )));
            }
            buf.data[offset..end].copy_from_slice(data);
            Ok(())
        })();
        self.finish(result)
    }

    pub fn get_buffer_sub_data(
        &self,
        target: u32,
        offset: usize,
        length: usize,
    ) -> GlResult<Vec<u8>> {
        if target != GL_UNIFORM_BUFFER {
            return Err(GlError::unsupported(format!(
                "glGetBufferSubData target {target:#06x} is outside the Phase-6 subset (GL_UNIFORM_BUFFER only)"
            )));
        }
        let id = self.bound_uniform_buffer;
        if id == 0 {
            return Err(GlError::invalid_operation(
                "no buffer bound to GL_UNIFORM_BUFFER",
            ));
        }
        let buf = self
            .buffers
            .get(&id)
            .ok_or_else(|| GlError::invalid_operation("bound uniform buffer is missing"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| GlError::invalid_value("glGetBufferSubData range overflows"))?;
        if end > buf.data.len() {
            return Err(GlError::invalid_value(format!(
                "glGetBufferSubData range {offset}..{end} exceeds buffer size {}",
                buf.data.len()
            )));
        }
        Ok(buf.data[offset..end].to_vec())
    }

    pub fn bind_buffer_base(&mut self, target: u32, index: u32, buffer: u32) -> GlResult<()> {
        let result = (|| {
            if target != GL_UNIFORM_BUFFER {
                return Err(GlError::unsupported(format!(
                    "glBindBufferBase target {target:#06x} is outside the Phase-6 subset (GL_UNIFORM_BUFFER only)"
                )));
            }
            if index > 255 {
                return Err(GlError::invalid_value(format!(
                    "uniform binding point {index} exceeds the 256-point cap"
                )));
            }
            if buffer != 0 && !self.buffers.contains_key(&buffer) {
                return Err(GlError::invalid_operation(format!(
                    "buffer {buffer} is not a live buffer object"
                )));
            }
            self.uniform_block_bindings.insert(index, (buffer, 0, 0));
            Ok(())
        })();
        self.finish(result)
    }

    pub fn bind_buffer_range(
        &mut self,
        target: u32,
        index: u32,
        buffer: u32,
        offset: usize,
        size: usize,
    ) -> GlResult<()> {
        let result = (|| {
            if target != GL_UNIFORM_BUFFER {
                return Err(GlError::unsupported(format!(
                    "glBindBufferRange target {target:#06x} is outside the Phase-6 subset (GL_UNIFORM_BUFFER only)"
                )));
            }
            if index > 255 {
                return Err(GlError::invalid_value(format!(
                    "uniform binding point {index} exceeds the 256-point cap"
                )));
            }
            if buffer != 0 {
                let buf = self.buffers.get(&buffer).ok_or_else(|| {
                    GlError::invalid_operation(format!("buffer {buffer} is not live"))
                })?;
                if offset.checked_add(size).is_none_or(|e| e > buf.data.len()) {
                    return Err(GlError::invalid_value(format!(
                        "glBindBufferRange range {offset}+{size} exceeds buffer {} size {}",
                        buffer,
                        buf.data.len()
                    )));
                }
            }
            self.uniform_block_bindings
                .insert(index, (buffer, offset, size));
            Ok(())
        })();
        self.finish(result)
    }

    /// Bytes of the uniform block `block_index` of `program`, resolved
    /// through its binding point to the bound buffer bytes.
    pub fn uniform_block_data(&self, program: u32, block_index: u32) -> GlResult<Vec<u8>> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        let block = prog
            .blocks
            .iter()
            .find(|b| b.index as u32 == block_index)
            .ok_or_else(|| {
                GlError::invalid_value(format!("uniform block index {block_index} out of range"))
            })?;
        let point = prog
            .block_bindings
            .get(&(block_index as usize))
            .copied()
            .ok_or_else(|| {
                GlError::invalid_operation(format!(
                    "uniform block `{}` has no binding point (call glUniformBlockBinding first)",
                    block.name
                ))
            })?;
        let (buffer, offset, size) = self
            .uniform_block_bindings
            .get(&point)
            .copied()
            .ok_or_else(|| {
                GlError::invalid_operation(format!(
                    "no buffer bound to uniform binding point {point} for block `{}`",
                    block.name
                ))
            })?;
        if buffer == 0 {
            return Err(GlError::invalid_operation(format!(
                "no buffer bound to uniform binding point {point} for block `{}`",
                block.name
            )));
        }
        let buf = self.buffers.get(&buffer).ok_or_else(|| {
            GlError::invalid_operation(format!("bound buffer {buffer} is not live"))
        })?;
        let want = if size == 0 {
            block.data_size
        } else {
            size.min(block.data_size)
        };
        let end = offset
            .checked_add(want)
            .ok_or_else(|| GlError::invalid_value("uniform block range overflows"))?;
        if end > buf.data.len() {
            return Err(GlError::invalid_value(format!(
                "uniform block `{}` needs {want} bytes at offset {offset} but buffer {buffer} has {} bytes",
                block.name,
                buf.data.len()
            )));
        }
        Ok(buf.data[offset..end].to_vec())
    }

    /// Read one float field from a bound uniform block.
    pub fn uniform_block_field_f32(
        &self,
        program: u32,
        block_index: u32,
        member: &str,
    ) -> GlResult<f32> {
        let prog = self
            .programs
            .get(&program)
            .ok_or_else(|| GlError::invalid_operation(format!("program {program} is not live")))?;
        let block = prog
            .blocks
            .iter()
            .find(|b| b.index as u32 == block_index)
            .ok_or_else(|| {
                GlError::invalid_value(format!("uniform block index {block_index} out of range"))
            })?;
        let member_info = block
            .members
            .iter()
            .find(|m| m.name == member)
            .ok_or_else(|| {
                GlError::invalid_value(format!(
                    "uniform block `{}` has no member `{member}`",
                    block.name
                ))
            })?;
        let data = self.uniform_block_data(program, block_index)?;
        let offset = member_info.offset;
        let bytes = data.get(offset..offset + 4).ok_or_else(|| {
            GlError::invalid_value(format!(
                "uniform block member `{member}` at {offset} exceeds block data {} bytes",
                data.len()
            ))
        })?;
        Ok(f32::from_le_bytes(bytes.try_into().unwrap_or([0; 4])))
    }

    pub fn create_cocos_program(&mut self, name: &str) -> GlResult<u32> {
        let result = (|| {
            let (vs_src, fs_src) = cocos_builtin_shader_source(name).ok_or_else(|| {
                GlError::unsupported(format!(
                    "unknown Cocos2d-x built-in shader `{name}`; supported names: {}",
                    COCOS_BUILTIN_NAMES.join(", ")
                ))
            })?;
            let vs = self.create_shader(GL_VERTEX_SHADER)?;
            self.shader_source(vs, vs_src.to_string())?;
            self.compile_shader(vs)?;
            let fs = self.create_shader(GL_FRAGMENT_SHADER)?;
            self.shader_source(fs, fs_src.to_string())?;
            self.compile_shader(fs)?;
            let program = self.create_program()?;
            self.attach_shader(program, vs)?;
            self.attach_shader(program, fs)?;
            self.link_program(program)?;
            let linked = self.programs.get(&program).is_some_and(|p| p.linked);
            if !linked {
                let log = self.get_program_info_log(program).unwrap_or_default();
                return Err(GlError::invalid_operation(format!(
                    "Cocos built-in shader `{name}` failed to link: {log}"
                )));
            }
            Ok(program)
        })();
        // Inner calls already queued any errors; finish() would double
        // queue on the Err path only, which is acceptable (first wins in
        // glGetError order is preserved by FIFO).
        self.finish(result)
    }
}

fn value_matches_type(value: UniformValue, gl_type: u32) -> bool {
    use UniformValue as U;
    match value {
        U::Float(_) => gl_type == GL_FLOAT,
        U::Vec2(_) => gl_type == GL_FLOAT_VEC2,
        U::Vec3(_) => gl_type == GL_FLOAT_VEC3,
        U::Vec4(_) => gl_type == GL_FLOAT_VEC4,
        U::Int(_) => gl_type == GL_INT,
        U::IVec2(_) => gl_type == GL_INT_VEC2,
        U::IVec3(_) => gl_type == GL_INT_VEC3,
        U::IVec4(_) => gl_type == GL_INT_VEC4,
        U::UInt(_) => gl_type == GL_UNSIGNED_INT,
        U::UVec2(_) => gl_type == GL_UNSIGNED_INT_VEC2,
        U::UVec3(_) => gl_type == GL_UNSIGNED_INT_VEC3,
        U::UVec4(_) => gl_type == GL_UNSIGNED_INT_VEC4,
        U::Bool(_) => gl_type == GL_BOOL,
        U::BVec2(_) => gl_type == GL_BOOL_VEC2,
        U::BVec3(_) => gl_type == GL_BOOL_VEC3,
        U::BVec4(_) => gl_type == GL_BOOL_VEC4,
        U::Mat2(_) => gl_type == GL_FLOAT_MAT2,
        U::Mat3(_) => gl_type == GL_FLOAT_MAT3,
        U::Mat4(_) => gl_type == GL_FLOAT_MAT4,
        U::Sampler(_) => matches!(gl_type, GL_SAMPLER_2D | GL_SAMPLER_3D | GL_SAMPLER_CUBE),
    }
}

// ---------------------------------------------------------------------------
// Cocos2d-x built-in shaders
// ---------------------------------------------------------------------------

const COCOS_VS_TEX_COLOR: &str = r#"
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
"#;

const COCOS_VS_TEX: &str = r#"
attribute vec4 a_position;
attribute vec2 a_texCoord;
uniform mat4 CC_MVPMatrix;
varying vec2 v_texCoord;
void main()
{
    gl_Position = CC_MVPMatrix * vec4(a_position.xyz, 1.0);
    v_texCoord = a_texCoord;
}
"#;

const COCOS_VS_COLOR: &str = r#"
attribute vec4 a_position;
attribute vec4 a_color;
uniform mat4 CC_MVPMatrix;
varying vec4 v_fragmentColor;
void main()
{
    gl_Position = CC_MVPMatrix * vec4(a_position.xyz, 1.0);
    v_fragmentColor = a_color;
}
"#;

const COCOS_VS_NO_MVP: &str = r#"
attribute vec4 a_position;
attribute vec2 a_texCoord;
attribute vec4 a_color;
varying vec4 v_fragmentColor;
varying vec2 v_texCoord;
void main()
{
    gl_Position = vec4(a_position.xyz, 1.0);
    v_fragmentColor = a_color;
    v_texCoord = a_texCoord;
}
"#;

const COCOS_FS_TEX_COLOR: &str = r#"
varying vec4 v_fragmentColor;
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
void main()
{
    gl_FragColor = texture2D(CC_Texture0, v_texCoord) * v_fragmentColor;
}
"#;

const COCOS_FS_TEX: &str = r#"
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
void main()
{
    gl_FragColor = texture2D(CC_Texture0, v_texCoord);
}
"#;

const COCOS_FS_COLOR: &str = r#"
varying vec4 v_fragmentColor;
void main()
{
    gl_FragColor = v_fragmentColor;
}
"#;

const COCOS_FS_ALPHA_TEST: &str = r#"
varying vec4 v_fragmentColor;
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
uniform float CC_alpha_test_value;
void main()
{
    vec4 tex = texture2D(CC_Texture0, v_texCoord) * v_fragmentColor;
    if (tex.a < CC_alpha_test_value) discard;
    gl_FragColor = tex;
}
"#;

const COCOS_FS_UCOLOR: &str = r#"
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
uniform vec4 u_color;
void main()
{
    gl_FragColor = texture2D(CC_Texture0, v_texCoord) * u_color;
}
"#;

const COCOS_FS_GRAY: &str = r#"
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
void main()
{
    float gray = dot(texture2D(CC_Texture0, v_texCoord).rgb, vec3(0.299, 0.587, 0.114));
    gl_FragColor = vec4(gray, gray, gray, 1.0);
}
"#;

const COCOS_FS_GRAY_ALPHA: &str = r#"
varying vec2 v_texCoord;
uniform sampler2D CC_Texture0;
void main()
{
    vec4 tex = texture2D(CC_Texture0, v_texCoord);
    gl_FragColor = vec4(tex.r, tex.r, tex.r, tex.a);
}
"#;

/// Supported Cocos2d-x built-in shader names.
pub const COCOS_BUILTIN_NAMES: &[&str] = &[
    "ccPositionTextureColor",
    "ccPositionTexture",
    "ccPositionColor",
    "ccPositionColorFrag",
    "ccPositionTextureA8Color",
    "ccPositionTextureColorAlphaTest",
    "ccPositionTexture_uColor",
    "ccPositionTextureGray",
    "ccPositionTextureGrayAlpha",
    "ccPositionTextureColorNoMVP",
    "ccShader_PositionTexture",
];

/// (vertex, fragment) sources for a Cocos2d-x built-in shader name.
#[must_use]
pub fn cocos_builtin_shader_source(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "ccPositionTextureColor" | "ccPositionTextureA8Color" => {
            (COCOS_VS_TEX_COLOR, COCOS_FS_TEX_COLOR)
        }
        "ccPositionTexture" | "ccShader_PositionTexture" => (COCOS_VS_TEX, COCOS_FS_TEX),
        "ccPositionColor" | "ccPositionColorFrag" => (COCOS_VS_COLOR, COCOS_FS_COLOR),
        "ccPositionTextureColorAlphaTest" => (COCOS_VS_TEX_COLOR, COCOS_FS_ALPHA_TEST),
        "ccPositionTexture_uColor" => (COCOS_VS_TEX, COCOS_FS_UCOLOR),
        "ccPositionTextureGray" => (COCOS_VS_TEX, COCOS_FS_GRAY),
        "ccPositionTextureGrayAlpha" => (COCOS_VS_TEX, COCOS_FS_GRAY_ALPHA),
        "ccPositionTextureColorNoMVP" => (COCOS_VS_NO_MVP, COCOS_FS_TEX_COLOR),
        _ => return None,
    })
}

/// Per-stage source for names like `ccPositionTextureColor_vert`.
#[must_use]
pub fn cocos_builtin_stage_source(name: &str) -> Option<(&'static str, GlShaderKind)> {
    let (base, kind) = if let Some(b) = name.strip_suffix("_vert") {
        (b, GlShaderKind::Vertex)
    } else if let Some(b) = name.strip_suffix("_frag") {
        (b, GlShaderKind::Fragment)
    } else {
        return None;
    };
    let (vs, fs) = cocos_builtin_shader_source(base)?;
    Some(if kind == GlShaderKind::Vertex {
        (vs, kind)
    } else {
        (fs, kind)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_pair(vs_src: &str, fs_src: &str) -> (GlContext, u32) {
        let mut ctx = GlContext::new(8, 8);
        let vs = ctx.create_shader(GL_VERTEX_SHADER).unwrap();
        ctx.shader_source(vs, vs_src.to_string()).unwrap();
        ctx.compile_shader(vs).unwrap();
        assert_eq!(
            ctx.get_shaderiv(vs, GL_COMPILE_STATUS).unwrap(),
            1,
            "{}",
            ctx.get_shader_info_log(vs).unwrap()
        );
        let fs = ctx.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx.shader_source(fs, fs_src.to_string()).unwrap();
        ctx.compile_shader(fs).unwrap();
        assert_eq!(
            ctx.get_shaderiv(fs, GL_COMPILE_STATUS).unwrap(),
            1,
            "{}",
            ctx.get_shader_info_log(fs).unwrap()
        );
        let prog = ctx.create_program().unwrap();
        ctx.attach_shader(prog, vs).unwrap();
        ctx.attach_shader(prog, fs).unwrap();
        ctx.link_program(prog).unwrap();
        assert_eq!(
            ctx.get_programiv(prog, GL_LINK_STATUS).unwrap(),
            1,
            "{}",
            ctx.get_program_info_log(prog).unwrap()
        );
        (ctx, prog)
    }

    #[test]
    fn cocos_builtins_compile_and_link() {
        for &name in COCOS_BUILTIN_NAMES {
            let mut ctx = GlContext::new(8, 8);
            let prog = ctx
                .create_cocos_program(name)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            let lowered = ctx.program_lowered(prog).expect("lowered").clone();
            assert!(
                lowered.variant != Variant::Unlit || !lowered.frag.has_texture(),
                "{name}"
            );
            // CC_MVPMatrix / u_texture alias / a_position are discoverable.
            if name != "ccPositionTextureColorNoMVP" {
                assert!(
                    ctx.get_uniform_location(prog, "CC_MVPMatrix").unwrap() >= 0,
                    "{name}"
                );
                assert_eq!(
                    ctx.get_attrib_location(prog, "a_position").unwrap(),
                    0,
                    "{name}"
                );
            }
            if lowered.frag.has_texture() {
                let a = ctx.get_uniform_location(prog, "CC_Texture0").unwrap();
                let b = ctx.get_uniform_location(prog, "u_texture").unwrap();
                assert_eq!(a, b, "{name} sampler alias");
                assert!(a >= 0, "{name}");
            }
        }
    }

    #[test]
    fn uniforms_set_get_and_matrix_transpose() {
        let (mut ctx, prog) = compile_pair(
            COCOS_VS_TEX_COLOR,
            r#"
uniform mat4 CC_MVPMatrix;
uniform vec4 u_color;
varying vec4 v_fragmentColor;
varying vec2 v_texCoord;
uniform sampler2D u_texture;
void main() { gl_FragColor = texture2D(u_texture, v_texCoord) * v_fragmentColor * u_color; }
"#,
        );
        ctx.use_program(prog).unwrap();
        let color_loc = ctx.get_uniform_location(prog, "u_color").unwrap();
        ctx.uniform4f(color_loc, 1.0, 0.5, 0.25, 1.0).unwrap();
        assert_eq!(
            ctx.get_uniform(prog, color_loc).unwrap(),
            UniformValue::Vec4([1.0, 0.5, 0.25, 1.0])
        );
        let mvp_loc = ctx.get_uniform_location(prog, "CC_MVPMatrix").unwrap();
        let m: Vec<f32> = (0..16).map(|i| i as f32).collect();
        ctx.uniform_matrix(mvp_loc, 4, 4, false, &m).unwrap();
        match ctx.get_uniform(prog, mvp_loc).unwrap() {
            UniformValue::Mat4(v) => assert_eq!(v, m.as_slice()),
            other => panic!("{other:?}"),
        }
        // Transpose upload stores the transposed effective matrix.
        ctx.uniform_matrix(mvp_loc, 4, 4, true, &m).unwrap();
        match ctx.get_uniform(prog, mvp_loc).unwrap() {
            UniformValue::Mat4(v) => {
                assert_eq!(v[1], m[4], "transposed element");
                assert_eq!(v[4], m[1]);
            }
            other => panic!("{other:?}"),
        }
        // Wrong-type setter is a precise error; -1 is silently ignored.
        assert!(ctx.uniform4f(mvp_loc, 0.0, 0.0, 0.0, 0.0).is_err());
        ctx.uniform4f(-1, 0.0, 0.0, 0.0, 0.0).unwrap();
        // Sampler setter via uniform1i.
        let tex_loc = ctx.get_uniform_location(prog, "u_texture").unwrap();
        ctx.uniform1i(tex_loc, 2).unwrap();
        assert_eq!(
            ctx.get_uniform(prog, tex_loc).unwrap(),
            UniformValue::Sampler(2)
        );
    }

    #[test]
    fn reject_outside_subset_precisely() {
        let mut ctx = GlContext::new(8, 8);
        let fs = ctx.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx.shader_source(
            fs,
            "void main() { float x = sin(1.0); gl_FragColor = vec4(x); }".to_string(),
        )
        .unwrap();
        ctx.compile_shader(fs).unwrap();
        assert_eq!(ctx.get_shaderiv(fs, GL_COMPILE_STATUS).unwrap(), 0);
        let log = ctx.get_shader_info_log(fs).unwrap();
        assert!(log.contains("sin"), "{log}");
        // Loop rejection.
        let fs2 = ctx.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx.shader_source(
            fs2,
            "void main() { for (int i = 0; i < 3; i++) { } gl_FragColor = vec4(1.0); }".to_string(),
        )
        .unwrap();
        ctx.compile_shader(fs2).unwrap();
        assert_eq!(ctx.get_shaderiv(fs2, GL_COMPILE_STATUS).unwrap(), 0);
        // Bad version.
        let fs3 = ctx.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx.shader_source(
            fs3,
            "#version 450\nvoid main() { gl_FragColor = vec4(1.0); }".to_string(),
        )
        .unwrap();
        ctx.compile_shader(fs3).unwrap();
        assert_eq!(ctx.get_shaderiv(fs3, GL_COMPILE_STATUS).unwrap(), 0);
        assert!(ctx.get_shader_info_log(fs3).unwrap().contains("450"));
        // Derivative rejection.
        let fs4 = ctx.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx.shader_source(
            fs4,
            "varying vec2 v_texCoord;\nvoid main() { gl_FragColor = vec4(dFdx(v_texCoord.x)); }"
                .to_string(),
        )
        .unwrap();
        ctx.compile_shader(fs4).unwrap();
        assert_eq!(ctx.get_shaderiv(fs4, GL_COMPILE_STATUS).unwrap(), 0);
        assert!(ctx.get_shader_info_log(fs4).unwrap().contains("dFdx"));
    }

    #[test]
    fn link_failures_are_precise() {
        let mut ctx = GlContext::new(8, 8);
        let prog = ctx.create_program().unwrap();
        ctx.link_program(prog).unwrap();
        assert_eq!(ctx.get_programiv(prog, GL_LINK_STATUS).unwrap(), 0);
        assert!(ctx.get_program_info_log(prog).unwrap().contains("vertex"));
        // Varying mismatch.
        let vs = ctx.create_shader(GL_VERTEX_SHADER).unwrap();
        ctx.shader_source(vs, COCOS_VS_TEX.to_string()).unwrap();
        ctx.compile_shader(vs).unwrap();
        let fs = ctx.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx.shader_source(
            fs,
            "varying vec4 v_fragmentColor;\nvoid main() { gl_FragColor = v_fragmentColor; }"
                .to_string(),
        )
        .unwrap();
        ctx.compile_shader(fs).unwrap();
        assert_eq!(
            ctx.get_shaderiv(fs, GL_COMPILE_STATUS).unwrap(),
            1,
            "{}",
            ctx.get_shader_info_log(fs).unwrap()
        );
        let prog2 = ctx.create_program().unwrap();
        ctx.attach_shader(prog2, vs).unwrap();
        ctx.attach_shader(prog2, fs).unwrap();
        ctx.link_program(prog2).unwrap();
        assert_eq!(ctx.get_programiv(prog2, GL_LINK_STATUS).unwrap(), 0);
        assert!(
            ctx.get_program_info_log(prog2)
                .unwrap()
                .contains("v_fragmentColor")
        );
    }

    #[test]
    fn uniform_blocks_subset() {
        let (mut ctx, prog) = compile_pair(
            r#"
attribute vec4 a_position;
uniform mat4 CC_MVPMatrix;
uniform Lights { vec4 u_ambientColor; vec4 u_diffuseColor; } lights;
varying vec4 v_fragmentColor;
void main() {
    gl_Position = CC_MVPMatrix * vec4(a_position.xyz, 1.0);
    v_fragmentColor = vec4(1.0);
}
"#,
            r#"
varying vec4 v_fragmentColor;
void main() { gl_FragColor = v_fragmentColor; }
"#,
        );
        let idx = ctx.get_uniform_block_index(prog, "Lights").unwrap();
        assert_eq!(idx, 0);
        assert_eq!(
            ctx.get_uniform_block_index(prog, "Nope").unwrap(),
            GL_INVALID_INDEX
        );
        ctx.uniform_block_binding(prog, idx, 0).unwrap();
        let buf = ctx.gen_buffers(1).unwrap()[0];
        let mut data = vec![0f32; 8];
        data[0] = 0.25;
        let bytes: Vec<u8> = data.iter().flat_map(|f| f.to_le_bytes()).collect();
        ctx.bind_buffer(GL_UNIFORM_BUFFER, buf).unwrap();
        ctx.buffer_data(GL_UNIFORM_BUFFER, Some(&bytes), bytes.len())
            .unwrap();
        ctx.bind_buffer_base(GL_UNIFORM_BUFFER, 0, buf).unwrap();
        assert_eq!(
            ctx.uniform_block_field_f32(prog, idx, "u_ambientColor")
                .unwrap(),
            0.25
        );
        // AA 300 es style still rejected for gl_FragColor.
        let mut ctx2 = GlContext::new(8, 8);
        let fs = ctx2.create_shader(GL_FRAGMENT_SHADER).unwrap();
        ctx2.shader_source(
            fs,
            "#version 300 es\nvoid main() { gl_FragColor = vec4(1.0); }".to_string(),
        )
        .unwrap();
        ctx2.compile_shader(fs).unwrap();
        assert_eq!(ctx2.get_shaderiv(fs, GL_COMPILE_STATUS).unwrap(), 0);
        let _ = &mut ctx;
    }
}
