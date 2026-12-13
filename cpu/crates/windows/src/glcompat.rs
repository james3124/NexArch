//! Phase 9/10 OpenGL compatibility glue: `libcocos2d` dispatch,
//! structured diagnostics, capability report, GLSL-subset analysis and a
//! bounded CPU framebuffer for golden tests.
//!
//! This module sits alongside the Phase 1 state surface in
//! [`crate::opengl`] (`win32.opengl`): that module owns the primary
//! `opengl32.dll`/`gdi32.dll` registration and context state, while this
//! module owns the Cocos2d-x render-path symbol table ([`GL_SYMBOLS`]),
//! the [`GlCompat`] dispatch glue the loader/session consult for
//! `glew32.dll`, any `opengl32.dll` symbol Phase 1 did not register, and
//! every Phase 10 diagnostic. NexArch never renders through a host
//! GPU/OpenGL backend; guest calls are lowered to host CPU state here or
//! rejected with a precise [`StructuredDiagnostic`] (symbol, module,
//! offending enum, guest address, nearest supported alternative).
//!
//! No `libcocos2d` code is reimplemented: the guest `libcocos2d.dll` is
//! loaded as an ordinary PE by `nexarch-loader` and its OpenGL calls
//! resolve through the thunk tables ([`GL_THUNK_TABLE`], `Win32`
//! native modules, `wglGetProcAddress`). `libvlc`/`mozjs`/OpenAL are
//! tracked separately in [`SEPARATE_SUBSYSTEMS`], never as GL gaps.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nexarch_common::{GuestMemory, NexError, Result};

use crate::api::{NativeExport, NativeModule, NativeThunk, Win32};
use crate::error_codes::{ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED};

// ---------------------------------------------------------------------------
// GL constants (subset used by the Cocos2d-x render path)
// ---------------------------------------------------------------------------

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
/// `GL_TRUE`.
pub const GL_TRUE: u32 = 1;
/// `GL_FALSE`.
pub const GL_FALSE: u32 = 0;
/// `GL_TEXTURE0` (first texture unit enum).
pub const GL_TEXTURE0: u32 = 0x84C0;
/// `GL_TEXTURE_1D`.
pub const GL_TEXTURE_1D: u32 = 0x0DE0;
/// `GL_TEXTURE_2D`.
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
/// `GL_ARRAY_BUFFER`.
pub const GL_ARRAY_BUFFER: u32 = 0x8892;
/// `GL_ELEMENT_ARRAY_BUFFER`.
pub const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
/// `GL_COPY_READ_BUFFER`.
pub const GL_COPY_READ_BUFFER: u32 = 0x8F36;
/// `GL_COPY_WRITE_BUFFER`.
pub const GL_COPY_WRITE_BUFFER: u32 = 0x8F37;
/// `GL_UNIFORM_BUFFER`.
pub const GL_UNIFORM_BUFFER: u32 = 0x8A11;
/// `GL_FRAMEBUFFER`.
pub const GL_FRAMEBUFFER: u32 = 0x8D40;
/// `GL_RENDERBUFFER`.
pub const GL_RENDERBUFFER: u32 = 0x8D41;
/// `GL_COLOR_BUFFER_BIT`.
pub const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
/// `GL_DEPTH_BUFFER_BIT`.
pub const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
/// `GL_STENCIL_BUFFER_BIT`.
pub const GL_STENCIL_BUFFER_BIT: u32 = 0x0400;
/// `GL_POINTS`.
pub const GL_POINTS: u32 = 0x0000;
/// `GL_LINES`.
pub const GL_LINES: u32 = 0x0001;
/// `GL_LINE_LOOP`.
pub const GL_LINE_LOOP: u32 = 0x0002;
/// `GL_LINE_STRIP`.
pub const GL_LINE_STRIP: u32 = 0x0003;
/// `GL_TRIANGLES`.
pub const GL_TRIANGLES: u32 = 0x0004;
/// `GL_TRIANGLE_STRIP`.
pub const GL_TRIANGLE_STRIP: u32 = 0x0005;
/// `GL_TRIANGLE_FAN`.
pub const GL_TRIANGLE_FAN: u32 = 0x0006;
/// `GL_UNSIGNED_BYTE`.
pub const GL_UNSIGNED_BYTE: u32 = 0x1401;
/// `GL_UNSIGNED_SHORT`.
pub const GL_UNSIGNED_SHORT: u32 = 0x1403;
/// `GL_UNSIGNED_INT`.
pub const GL_UNSIGNED_INT: u32 = 0x1405;
/// `GL_FLOAT`.
pub const GL_FLOAT: u32 = 0x1406;
/// `GL_RGBA`.
pub const GL_RGBA: u32 = 0x1908;
/// `GL_RGB`.
pub const GL_RGB: u32 = 0x1907;
/// `GL_BLEND`.
pub const GL_BLEND: u32 = 0x0BE2;
/// `GL_DEPTH_TEST`.
pub const GL_DEPTH_TEST: u32 = 0x0B71;
/// `GL_SCISSOR_TEST`.
pub const GL_SCISSOR_TEST: u32 = 0x0C11;
/// `GL_CULL_FACE`.
pub const GL_CULL_FACE: u32 = 0x0B44;
/// `GL_STENCIL_TEST`.
pub const GL_STENCIL_TEST: u32 = 0x0B90;
/// `GL_VIEWPORT` pname.
pub const GL_VIEWPORT: u32 = 0x0BA2;
/// `GL_SCISSOR_BOX` pname.
pub const GL_SCISSOR_BOX: u32 = 0x0C10;
/// `GL_VERSION` pname.
pub const GL_VERSION_PNAME: u32 = 0x1F02;
/// `GL_VENDOR` pname.
pub const GL_VENDOR_PNAME: u32 = 0x1F00;
/// `GL_RENDERER` pname.
pub const GL_RENDERER_PNAME: u32 = 0x1F01;
/// `GL_EXTENSIONS` pname.
pub const GL_EXTENSIONS_PNAME: u32 = 0x1F03;
/// `GL_SHADING_LANGUAGE_VERSION` pname.
pub const GL_SHADING_LANGUAGE_VERSION_PNAME: u32 = 0x8B8C;
/// `GL_MAX_TEXTURE_SIZE` pname.
pub const GL_MAX_TEXTURE_SIZE_PNAME: u32 = 0x0D33;
/// `GL_MAX_TEXTURE_IMAGE_UNITS` pname.
pub const GL_MAX_TEXTURE_IMAGE_UNITS_PNAME: u32 = 0x8872;
/// `GL_MAX_VERTEX_ATTRIBS` pname.
pub const GL_MAX_VERTEX_ATTRIBS_PNAME: u32 = 0x8869;
/// `GL_ACTIVE_TEXTURE` pname.
pub const GL_ACTIVE_TEXTURE_PNAME: u32 = 0x84E0;
/// `GL_TEXTURE_BINDING_2D` pname.
pub const GL_TEXTURE_BINDING_2D_PNAME: u32 = 0x8069;
/// `GL_CURRENT_PROGRAM` pname.
pub const GL_CURRENT_PROGRAM_PNAME: u32 = 0x8B8D;
/// `GL_NUM_EXTENSIONS` pname.
pub const GL_NUM_EXTENSIONS_PNAME: u32 = 0x821D;
/// `GL_VERTEX_SHADER`.
pub const GL_VERTEX_SHADER: u32 = 0x8B31;
/// `GL_FRAGMENT_SHADER`.
pub const GL_FRAGMENT_SHADER: u32 = 0x8B30;
/// `GL_COMPILE_STATUS` pname.
pub const GL_COMPILE_STATUS_PNAME: u32 = 0x8B81;
/// `GL_LINK_STATUS` pname.
pub const GL_LINK_STATUS_PNAME: u32 = 0x8B82;
/// `GL_INFO_LOG_LENGTH` pname.
pub const GL_INFO_LOG_LENGTH_PNAME: u32 = 0x8B84;
/// `GL_SHADER_TYPE` pname.
pub const GL_SHADER_TYPE_PNAME: u32 = 0x8B4F;
/// `GL_SOURCE_LENGTH` pname.
pub const GL_SOURCE_LENGTH_PNAME: u32 = 0x8B88;
/// `GL_PACK_ALIGNMENT` pname.
pub const GL_PACK_ALIGNMENT_PNAME: u32 = 0x0D05;
/// `GL_UNPACK_ALIGNMENT` pname.
pub const GL_UNPACK_ALIGNMENT_PNAME: u32 = 0x0CF5;

/// Hard cap on guest shader source accepted by `glShaderSource`.
pub const MAX_SHADER_SIZE: usize = 256 * 1024;
/// Hard cap on one guest string read for a GL name pointer.
pub const MAX_GL_NAME_LEN: usize = 256;
/// Maximum simultaneously active texture units modelled.
pub const MAX_TEXTURE_UNITS: u32 = 32;
/// Maximum vertex attribute slots modelled.
pub const MAX_ATTRIBS: u32 = 16;
/// Maximum WGL contexts.
pub const MAX_CONTEXTS: usize = 64;
/// Maximum host-side copy of one guest buffer.
pub const MAX_BUFFER_SIZE: usize = 64 * 1024 * 1024;
/// Maximum texels in one host-side texture copy.
pub const MAX_TEXTURE_PIXELS: usize = 16 * 1024 * 1024;
/// Maximum width/height of one texture or of the CPU framebuffer.
pub const MAX_DIMENSION: u32 = 4096;
/// Maximum pixels in the CPU framebuffer.
pub const MAX_FRAMEBUFFER_PIXELS: usize = 16 * 1024 * 1024;
/// Cap on one `glDraw*` count.
pub const MAX_DRAW_COUNT: u32 = 1 << 24;
/// Cap on recorded structured diagnostics.
pub const MAX_DIAGNOSTICS: usize = 1024;
/// Cap on the GL call trace.
pub const MAX_TRACE: usize = 4096;
/// Base of the standalone (non-`Win32`) synthetic GL thunk namespace.
pub const GL_THUNK_BASE: u64 = 0x8000_0000;

/// Guest-visible extension list reported by `glGetString(GL_EXTENSIONS)`.
pub const GL_EXTENSIONS_LIST: &[&str] = &[
    "GL_ARB_vertex_array_object",
    "GL_ARB_texture_non_power_of_two",
    "GL_EXT_texture_format_BGRA8888",
    "GL_OES_standard_derivatives(software-approximated)",
];

const VERSION_STRING: &str = "4.5 (NexArch CPU compatibility profile)";
const GLSL_VERSION_STRING: &str = "4.50";
const VENDOR_STRING: &str = "NexArch";
const RENDERER_STRING: &str = "NexArch CPU Renderer (no GPU)";

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn arg_enum(args: &[u64], index: usize) -> u32 {
    match args.get(index) {
        Some(v) => *v as u32,
        None => 0,
    }
}

fn arg_i32(args: &[u64], index: usize) -> i32 {
    arg(args, index) as u32 as i32
}

fn arg_f32(args: &[u64], index: usize) -> f32 {
    f32::from_bits(arg(args, index) as u32)
}

// ---------------------------------------------------------------------------
// Structured diagnostics (Phase 10)
// ---------------------------------------------------------------------------

/// Category of a [`StructuredDiagnostic`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagCategory {
    /// Symbol is not part of the guest OpenGL surface at all.
    UnsupportedSymbol,
    /// Symbol is known but deliberately unsupported in this subset.
    KnownUnsupported,
    /// An enum argument fell outside the accepted set.
    InvalidEnum,
    /// A numeric argument fell outside its accepted range.
    InvalidValue,
    /// State forbids the call (no context/program, object mismatch).
    InvalidOperation,
    /// A fixed host budget would be exceeded.
    OutOfMemory,
    /// A guest pointer/range could not be read or written.
    InvalidGuestAddress,
    /// A tracked-separately subsystem (`libvlc`/`mozjs`/OpenAL) was named.
    TrackedSeparately,
    /// Shader source fell outside the supported GLSL subset.
    ShaderRejected,
}

impl DiagCategory {
    /// Stable lowercase tag.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::UnsupportedSymbol => "unsupported-symbol",
            Self::KnownUnsupported => "known-unsupported",
            Self::InvalidEnum => "invalid-enum",
            Self::InvalidValue => "invalid-value",
            Self::InvalidOperation => "invalid-operation",
            Self::OutOfMemory => "out-of-memory",
            Self::InvalidGuestAddress => "invalid-address",
            Self::TrackedSeparately => "tracked-separately",
            Self::ShaderRejected => "shader-rejected",
        }
    }
}

/// A precise, structured compatibility diagnostic.
///
/// Carries the offending symbol, owning module, enum value (when the
/// failure was an enum), guest address (when a guest pointer was
/// involved) and the nearest supported alternative, so a guest probing
/// `wglGetProcAddress`/imports gets an actionable answer instead of a
/// bare failure. Convert with [`Self::to_nex_error`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructuredDiagnostic {
    /// Offending symbol (or module) name.
    pub symbol: String,
    /// Owning DLL (`opengl32.dll`, `glew32.dll`, …).
    pub module: String,
    /// Failure category.
    pub category: DiagCategory,
    /// Associated `GL_*` error code (0 when not applicable).
    pub gl_error: u32,
    /// Offending enum value, when relevant.
    pub enum_value: Option<u32>,
    /// Guest address involved (0 when not address-related).
    pub address: u64,
    /// Nearest supported alternative, when one exists.
    pub nearest_alternative: Option<String>,
    /// Human-readable explanation.
    pub message: String,
}

impl StructuredDiagnostic {
    /// Start a diagnostic for `symbol` in `opengl32.dll`.
    #[must_use]
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            module: "opengl32.dll".to_owned(),
            category: DiagCategory::UnsupportedSymbol,
            gl_error: GL_INVALID_OPERATION,
            enum_value: None,
            address: 0,
            nearest_alternative: None,
            message: String::new(),
        }
    }

    /// Set the owning module.
    #[must_use]
    pub fn with_module(mut self, module: impl Into<String>) -> Self {
        self.module = module.into();
        self
    }

    /// Set the category and associated GL error code.
    #[must_use]
    pub const fn with_category(mut self, category: DiagCategory, gl_error: u32) -> Self {
        self.category = category;
        self.gl_error = gl_error;
        self
    }

    /// Record the offending enum value.
    #[must_use]
    pub const fn with_enum(mut self, value: u32) -> Self {
        self.enum_value = Some(value);
        self
    }

    /// Record the guest address involved.
    #[must_use]
    pub const fn with_address(mut self, address: u64) -> Self {
        self.address = address;
        self
    }

    /// Record the nearest supported alternative.
    #[must_use]
    pub fn with_alternative(mut self, alternative: impl Into<String>) -> Self {
        self.nearest_alternative = Some(alternative.into());
        self
    }

    /// Set the explanation message.
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// One-line rendering preserving every structured field.
    #[must_use]
    pub fn format(&self) -> String {
        let mut out = format!("{}!{} [{}]", self.module, self.symbol, self.category.tag());
        if !self.message.is_empty() {
            out.push_str(": ");
            out.push_str(&self.message);
        }
        if let Some(value) = self.enum_value {
            out.push_str(&format!(" (enum {value:#010x})"));
        }
        if self.address != 0 {
            out.push_str(&format!(" (address {:#x})", self.address));
        }
        if let Some(alt) = &self.nearest_alternative {
            out.push_str(&format!("; nearest supported: {alt}"));
        }
        out
    }

    /// Convert to a [`NexError`]. Missing guest modules keep the
    /// loader's `UnresolvedImport` shape; everything else is carried as
    /// an `Other` message in the structured [`Self::format`] rendering
    /// (the shared error enum has no structured variant).
    #[must_use]
    pub fn to_nex_error(&self) -> NexError {
        if matches!(
            self.category,
            DiagCategory::UnsupportedSymbol | DiagCategory::TrackedSeparately
        ) {
            NexError::UnresolvedImport(self.format())
        } else {
            NexError::Other(self.format())
        }
    }

    /// Win32 `GetLastError` value a thunk should report alongside this
    /// diagnostic.
    #[must_use]
    pub const fn win32_last_error(&self) -> u32 {
        match self.gl_error {
            GL_INVALID_ENUM | GL_INVALID_VALUE | GL_INVALID_OPERATION => ERROR_INVALID_PARAMETER,
            GL_OUT_OF_MEMORY => ERROR_NOT_ENOUGH_MEMORY,
            _ => match self.category {
                DiagCategory::UnsupportedSymbol
                | DiagCategory::KnownUnsupported
                | DiagCategory::TrackedSeparately
                | DiagCategory::ShaderRejected => ERROR_NOT_SUPPORTED,
                _ => ERROR_INVALID_PARAMETER,
            },
        }
    }
}

impl std::fmt::Display for StructuredDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.format())
    }
}

/// Levenshtein distance with early caps: both inputs are shortened to
/// [`MAX_GL_NAME_LEN`] bytes first, so hostile inputs stay cheap.
fn edit_distance(a: &[u8], b: &[u8]) -> usize {
    let a = &a[..a.len().min(MAX_GL_NAME_LEN)];
    let b = &b[..b.len().min(MAX_GL_NAME_LEN)];
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Nearest supported GL symbol to `name` (edit distance, with a prefix
/// bonus so `glBindTextures` suggests `glBindTexture`).
#[must_use]
pub fn nearest_supported_symbol(name: &str) -> Option<&'static str> {
    if name.is_empty() || name.len() > 4096 {
        return None;
    }
    let needle = name.as_bytes();
    let mut best: Option<(&'static str, usize)> = None;
    for symbol in GL_SYMBOLS {
        if !matches!(
            symbol.status,
            GlSymbolStatus::Implemented | GlSymbolStatus::Shimmed(_)
        ) {
            continue;
        }
        let candidate = symbol.name.as_bytes();
        let mut score = edit_distance(needle, candidate);
        if candidate.starts_with(needle) || needle.starts_with(candidate) {
            score = score.saturating_sub(4);
        }
        if best.is_none_or(|(_, bs)| score < bs) {
            best = Some((symbol.name, score));
        }
    }
    best.map(|(name, _)| name)
}

// ---------------------------------------------------------------------------
// Symbol table + capability report
// ---------------------------------------------------------------------------

/// Support status of one guest OpenGL symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlSymbolStatus {
    /// Implemented by CPU dispatch glue in this module.
    Implemented,
    /// Approximated (documented behavioural note).
    Shimmed(&'static str),
    /// Known GL export that this subset does not implement.
    Unsupported {
        /// Nearest supported alternative to point the guest at.
        alternative: &'static str,
    },
}

impl GlSymbolStatus {
    /// Stable tag.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Shimmed(_) => "shimmed",
            Self::Unsupported { .. } => "unsupported",
        }
    }

    /// Diagnostic/notes text for this status.
    #[must_use]
    pub const fn note(self) -> &'static str {
        match self {
            Self::Implemented => "",
            Self::Shimmed(note) => note,
            Self::Unsupported { alternative } => alternative,
        }
    }
}

/// One row of the guest OpenGL symbol table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlSymbol {
    /// Export name (`glBindTexture`, `wglMakeCurrent`, …).
    pub name: &'static str,
    /// Owning guest DLL.
    pub module: &'static str,
    /// Support status.
    pub status: GlSymbolStatus,
    /// True when the Cocos2d-x render path requires this symbol.
    pub required_by_cocos2d: bool,
}

const fn gl_sym(name: &'static str) -> GlSymbol {
    GlSymbol {
        name,
        module: "opengl32.dll",
        status: GlSymbolStatus::Implemented,
        required_by_cocos2d: false,
    }
}

const fn gl_cocos(name: &'static str) -> GlSymbol {
    GlSymbol {
        name,
        module: "opengl32.dll",
        status: GlSymbolStatus::Implemented,
        required_by_cocos2d: true,
    }
}

const fn gl_shim(name: &'static str, note: &'static str) -> GlSymbol {
    GlSymbol {
        name,
        module: "opengl32.dll",
        status: GlSymbolStatus::Shimmed(note),
        required_by_cocos2d: false,
    }
}

const fn gl_unsupported(name: &'static str, alternative: &'static str) -> GlSymbol {
    GlSymbol {
        name,
        module: "opengl32.dll",
        status: GlSymbolStatus::Unsupported { alternative },
        required_by_cocos2d: false,
    }
}

const fn glew_cocos(name: &'static str) -> GlSymbol {
    GlSymbol {
        name,
        module: "glew32.dll",
        status: GlSymbolStatus::Implemented,
        required_by_cocos2d: true,
    }
}

/// Subsystems the target game bundles that are tracked separately from
/// the OpenGL compatibility surface (OpenGL plan scope note).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeparateSubsystem {
    /// Guest DLL file name (or family prefix).
    pub module: &'static str,
    /// Human subsystem name.
    pub subsystem: &'static str,
    /// Representative symbols seen in the game directory.
    pub symbols: &'static [&'static str],
    /// Tracking note.
    pub note: &'static str,
}

/// `libvlc` / `mozjs` / OpenAL: tracked separately, never silently
/// folded into the OpenGL surface.
pub const SEPARATE_SUBSYSTEMS: &[SeparateSubsystem] = &[
    SeparateSubsystem {
        module: "libvlc.dll",
        subsystem: "libvlc media playback",
        symbols: &[
            "libvlc_new",
            "libvlc_media_new_path",
            "libvlc_media_player_new_from_media",
            "libvlc_media_player_play",
        ],
        note: "tracked separately from the OpenGL surface; no CPU media backend in this plan",
    },
    SeparateSubsystem {
        module: "mozjs-33.dll",
        subsystem: "mozjs-33 (SpiderMonkey) scripting",
        symbols: &["JS_NewContext", "JS_EvaluateScript", "JS_CallFunction"],
        note: "tracked separately; the loader reports mozjs imports under this subsystem instead of as opengl32 gaps",
    },
    SeparateSubsystem {
        module: "OpenAL32.dll",
        subsystem: "OpenAL audio",
        symbols: &["alGenSources", "alSourcePlay", "alcCreateContext"],
        note: "tracked separately; cocos2d audio goes through the audio compatibility list",
    },
];

/// Guest module classification for loader/dispatch decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlModuleClass {
    /// `opengl32.dll` — served by thunks.
    Opengl32,
    /// `glew32.dll` — served by thunks.
    Glew32,
    /// `libcocos2d.dll` — the guest engine DLL itself (loaded as a PE).
    Cocos2d,
    /// A separately-tracked subsystem DLL.
    TrackedSeparately(&'static SeparateSubsystem),
    /// Anything else (ordinary guest PE / system DLL).
    Other,
}

/// Classify a guest module name (case-insensitive, directory and `.dll`
/// suffix ignored).
#[must_use]
pub fn classify_module(name: &str) -> GlModuleClass {
    let key = name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_lowercase();
    let key = key.strip_suffix(".dll").unwrap_or(&key);
    match key {
        "opengl32" => GlModuleClass::Opengl32,
        "glew32" => GlModuleClass::Glew32,
        "libcocos2d" => GlModuleClass::Cocos2d,
        _ => {
            for sub in SEPARATE_SUBSYSTEMS {
                let module_key = sub
                    .module
                    .strip_suffix(".dll")
                    .unwrap_or(sub.module)
                    .to_ascii_lowercase();
                // Prefix families stay within their own subsystem:
                // libvlccore -> libvlc rows, openal32 -> OpenAL rows.
                if key == module_key || key.starts_with(&module_key) {
                    return GlModuleClass::TrackedSeparately(sub);
                }
            }
            GlModuleClass::Other
        }
    }
}

/// Every guest OpenGL/GLEW symbol in the compatibility surface, in
/// declaration order. The Cocos2d-x render-path subset is flagged with
/// `required_by_cocos2d`.
pub const GL_SYMBOLS: &[GlSymbol] = &[
    // --- WGL / context ----------------------------------------------------
    gl_sym("wglCreateContext"),
    gl_sym("wglCreateContextAttribsARB"),
    gl_sym("wglDeleteContext"),
    gl_sym("wglMakeCurrent"),
    gl_sym("wglGetCurrentContext"),
    gl_sym("wglGetCurrentDC"),
    gl_sym("wglShareLists"),
    gl_cocos("wglGetProcAddress"),
    gl_cocos("wglSwapBuffers"),
    gl_shim(
        "wglSwapIntervalEXT",
        "interval recorded; CPU presenter is vsync-free",
    ),
    gl_sym("wglGetExtensionsStringARB"),
    gl_shim("wglGetExtensionsStringEXT", "alias of the ARB query"),
    gl_sym("ChoosePixelFormat"),
    gl_sym("SetPixelFormat"),
    gl_sym("DescribePixelFormat"),
    gl_sym("GetPixelFormat"),
    gl_cocos("SwapBuffers"),
    // --- core state ---------------------------------------------------------
    gl_sym("glGetError"),
    gl_sym("glGetString"),
    gl_sym("glGetStringi"),
    gl_sym("glGetIntegerv"),
    gl_sym("glGetFloatv"),
    gl_sym("glGetDoublev"),
    gl_sym("glGetBooleanv"),
    gl_sym("glIsEnabled"),
    gl_sym("glEnable"),
    gl_sym("glDisable"),
    gl_sym("glFlush"),
    gl_sym("glFinish"),
    gl_cocos("glViewport"),
    gl_cocos("glScissor"),
    gl_sym("glClear"),
    gl_sym("glClearColor"),
    gl_sym("glClearDepth"),
    gl_sym("glClearStencil"),
    gl_shim("glClearDepthf", "stored as f64-precision f32 clear depth"),
    gl_cocos("glDepthMask"),
    gl_sym("glDepthFunc"),
    gl_sym("glDepthRange"),
    gl_sym("glDepthRangef"),
    gl_sym("glColorMask"),
    gl_cocos("glBlendFunc"),
    gl_cocos("glBlendFuncSeparate"),
    gl_sym("glBlendEquation"),
    gl_sym("glBlendEquationSeparate"),
    gl_sym("glBlendColor"),
    gl_sym("glStencilFunc"),
    gl_sym("glStencilFuncSeparate"),
    gl_sym("glStencilOp"),
    gl_sym("glStencilOpSeparate"),
    gl_sym("glStencilMask"),
    gl_sym("glStencilMaskSeparate"),
    gl_sym("glCullFace"),
    gl_sym("glFrontFace"),
    gl_sym("glPolygonMode"),
    gl_sym("glLineWidth"),
    gl_sym("glPointSize"),
    gl_sym("glHint"),
    gl_sym("glAlphaFunc"),
    gl_sym("glLogicOp"),
    gl_sym("glEnablei"),
    gl_sym("glDisablei"),
    gl_sym("glIsEnabledi"),
    gl_sym("glPixelStorei"),
    gl_sym("glReadPixels"),
    gl_sym("glReadBuffer"),
    gl_sym("glDrawBuffer"),
    // --- textures / samplers --------------------------------------------------
    gl_cocos("glActiveTexture"),
    gl_shim(
        "glClientActiveTexture",
        "fixed-function unit recorded; no client arrays",
    ),
    gl_cocos("glBindTexture"),
    gl_sym("glGenTextures"),
    gl_sym("glDeleteTextures"),
    gl_sym("glIsTexture"),
    gl_sym("glTexImage2D"),
    gl_sym("glTexImage1D"),
    gl_sym("glTexSubImage2D"),
    gl_unsupported(
        "glCopyTexImage2D",
        "glReadPixels into a guest buffer, then glTexImage2D",
    ),
    gl_unsupported(
        "glCompressedTexImage2D",
        "upload decompressed RGBA8 via glTexImage2D",
    ),
    gl_sym("glTexParameteri"),
    gl_sym("glTexParameteriv"),
    gl_sym("glTexParameterf"),
    gl_sym("glGetTexParameteriv"),
    gl_sym("glGenerateMipmap"),
    gl_sym("glGenSamplers"),
    gl_sym("glBindSampler"),
    gl_sym("glDeleteSamplers"),
    gl_sym("glIsSampler"),
    gl_sym("glSamplerParameteri"),
    gl_sym("glSamplerParameteriv"),
    gl_sym("glSamplerParameterf"),
    gl_sym("glSamplerParameterfv"),
    gl_sym("glGetSamplerParameteriv"),
    gl_sym("glGetSamplerParameterfv"),
    // --- buffers / VAOs -------------------------------------------------------
    gl_sym("glBindBuffer"),
    gl_sym("glBufferData"),
    gl_sym("glBufferSubData"),
    gl_sym("glCopyBufferSubData"),
    gl_sym("glGetBufferSubData"),
    gl_sym("glMapBuffer"),
    gl_sym("glMapBufferRange"),
    gl_sym("glFlushMappedBufferRange"),
    gl_sym("glUnmapBuffer"),
    gl_sym("glBufferStorage"),
    gl_sym("glBindBufferBase"),
    gl_sym("glBindBufferRange"),
    gl_sym("glGetBufferParameteriv"),
    gl_sym("glGenBuffers"),
    gl_sym("glDeleteBuffers"),
    gl_sym("glIsBuffer"),
    gl_sym("glGenVertexArrays"),
    gl_sym("glBindVertexArray"),
    gl_sym("glDeleteVertexArrays"),
    gl_sym("glIsVertexArray"),
    gl_cocos("glEnableVertexAttribArray"),
    gl_sym("glDisableVertexAttribArray"),
    gl_cocos("glVertexAttribPointer"),
    gl_sym("glVertexAttribIPointer"),
    gl_sym("glVertexAttribDivisor"),
    gl_sym("glVertexAttrib1f"),
    gl_sym("glVertexAttrib2f"),
    gl_sym("glVertexAttrib3f"),
    gl_sym("glVertexAttrib4f"),
    gl_sym("glVertexAttrib1fv"),
    gl_sym("glVertexAttrib2fv"),
    gl_sym("glVertexAttrib3fv"),
    gl_sym("glVertexAttrib4fv"),
    gl_sym("glVertexAttribFormat"),
    gl_sym("glVertexAttribIFormat"),
    gl_sym("glVertexAttribBinding"),
    gl_sym("glBindVertexBuffer"),
    gl_sym("glGetVertexAttribiv"),
    gl_sym("glBindAttribLocation"),
    gl_sym("glGetAttribLocation"),
    // --- shaders / programs ---------------------------------------------------
    gl_sym("glCreateShader"),
    gl_sym("glShaderSource"),
    gl_sym("glCompileShader"),
    gl_sym("glGetShaderiv"),
    gl_sym("glGetShaderInfoLog"),
    gl_sym("glDeleteShader"),
    gl_sym("glIsShader"),
    gl_sym("glCreateProgram"),
    gl_sym("glAttachShader"),
    gl_sym("glDetachShader"),
    gl_sym("glLinkProgram"),
    gl_shim(
        "glValidateProgram",
        "validation mirrors link state; no GPU program binary",
    ),
    gl_cocos("glUseProgram"),
    gl_sym("glGetProgramiv"),
    gl_sym("glGetProgramInfoLog"),
    gl_sym("glDeleteProgram"),
    gl_sym("glIsProgram"),
    gl_cocos("glGetUniformLocation"),
    gl_sym("glGetActiveUniform"),
    gl_sym("glGetActiveAttrib"),
    gl_cocos("glUniform1i"),
    gl_cocos("glUniform1f"),
    gl_cocos("glUniform2f"),
    gl_cocos("glUniform3f"),
    gl_cocos("glUniform4f"),
    gl_cocos("glUniform2i"),
    gl_cocos("glUniform3i"),
    gl_cocos("glUniform4i"),
    gl_sym("glUniform1ui"),
    gl_sym("glUniform2ui"),
    gl_sym("glUniform3ui"),
    gl_sym("glUniform4ui"),
    gl_cocos("glUniform1fv"),
    gl_cocos("glUniform2fv"),
    gl_cocos("glUniform3fv"),
    gl_cocos("glUniform4fv"),
    gl_sym("glUniform1iv"),
    gl_sym("glUniform2iv"),
    gl_sym("glUniform3iv"),
    gl_sym("glUniform4iv"),
    gl_sym("glUniform1uiv"),
    gl_sym("glUniform2uiv"),
    gl_sym("glUniform3uiv"),
    gl_sym("glUniform4uiv"),
    gl_cocos("glUniformMatrix2fv"),
    gl_cocos("glUniformMatrix3fv"),
    gl_cocos("glUniformMatrix4fv"),
    gl_sym("glUniformMatrix2x3fv"),
    gl_sym("glUniformMatrix3x2fv"),
    gl_sym("glUniformMatrix2x4fv"),
    gl_sym("glUniformMatrix4x2fv"),
    gl_sym("glUniformMatrix3x4fv"),
    gl_sym("glUniformMatrix4x3fv"),
    gl_unsupported(
        "glUniformBlockBinding",
        "glUniform1i sampler units / glUniformMatrix4fv",
    ),
    gl_unsupported("glGetUniformBlockIndex", "glGetUniformLocation"),
    // --- framebuffers -----------------------------------------------------------
    gl_sym("glGenFramebuffers"),
    gl_sym("glBindFramebuffer"),
    gl_sym("glDeleteFramebuffers"),
    gl_sym("glIsFramebuffer"),
    gl_sym("glCheckFramebufferStatus"),
    gl_sym("glFramebufferTexture2D"),
    gl_sym("glFramebufferRenderbuffer"),
    gl_sym("glGenRenderbuffers"),
    gl_sym("glBindRenderbuffer"),
    gl_sym("glDeleteRenderbuffers"),
    gl_sym("glRenderbufferStorage"),
    gl_sym("glRenderbufferStorageMultisample"),
    gl_sym("glIsRenderbuffer"),
    gl_shim(
        "glBlitFramebuffer",
        "colour-only copy through the CPU framebuffer",
    ),
    // --- drawing ------------------------------------------------------------------
    gl_cocos("glDrawElements"),
    gl_sym("glDrawArrays"),
    gl_sym("glDrawRangeElements"),
    gl_shim(
        "glDrawArraysInstanced",
        "first instance drawn; instancing recorded in trace",
    ),
    gl_shim(
        "glDrawElementsInstanced",
        "first instance drawn; instancing recorded in trace",
    ),
    gl_unsupported("glMultiDrawArrays", "loop of glDrawArrays calls"),
    gl_unsupported("glMultiDrawElements", "loop of glDrawElements calls"),
    gl_sym("glDrawElementsBaseVertex"),
    gl_unsupported("glDrawArraysInstancedBaseVertex", "glDrawArraysInstanced"),
    // --- fixed function (fallback path; see Plan Phase 3) -------------------------
    gl_unsupported("glBegin", "buffered path: glBufferData + glDrawElements"),
    gl_unsupported("glEnd", "buffered path: glBufferData + glDrawElements"),
    gl_unsupported("glVertex2f", "buffered path: glBufferData + glDrawElements"),
    gl_unsupported("glColor4f", "glUniform4f with a Cocos colour uniform"),
    gl_unsupported(
        "glTexCoord2f",
        "buffered texcoord attrib via glVertexAttribPointer",
    ),
    gl_unsupported("glMatrixMode", "glUniformMatrix4fv (CC_MVPMatrix)"),
    gl_unsupported("glLoadIdentity", "glUniformMatrix4fv (CC_MVPMatrix)"),
    gl_unsupported("glPushMatrix", "glUniformMatrix4fv (CC_MVPMatrix)"),
    gl_unsupported("glPopMatrix", "glUniformMatrix4fv (CC_MVPMatrix)"),
    // --- GLEW ---------------------------------------------------------------------
    glew_cocos("glewInit"),
    GlSymbol {
        name: "glewGetString",
        module: "glew32.dll",
        status: GlSymbolStatus::Shimmed("GLEW version/string queries answer from the CPU profile"),
        required_by_cocos2d: false,
    },
    GlSymbol {
        name: "glewIsSupported",
        module: "glew32.dll",
        status: GlSymbolStatus::Shimmed(
            "extension query answers from the CPU compatibility profile",
        ),
        required_by_cocos2d: false,
    },
    GlSymbol {
        name: "glewGetErrorString",
        module: "glew32.dll",
        status: GlSymbolStatus::Shimmed("GLEW error strings answer from the CPU profile"),
        required_by_cocos2d: false,
    },
];

/// Symbols the Cocos2d-x render path must resolve (Phase 9 gate list).
pub const COCOS_REQUIRED_SYMBOLS: &[&str] = &[
    "glActiveTexture",
    "glBindTexture",
    "glEnableVertexAttribArray",
    "glVertexAttribPointer",
    "glDrawElements",
    "glBlendFunc",
    "glBlendFuncSeparate",
    "glDepthMask",
    "glScissor",
    "glViewport",
    "glUseProgram",
    "glUniform1i",
    "glUniform1f",
    "glUniform2f",
    "glUniform3f",
    "glUniform4f",
    "glUniform1fv",
    "glUniform2fv",
    "glUniform3fv",
    "glUniform4fv",
    "glUniformMatrix2fv",
    "glUniformMatrix3fv",
    "glUniformMatrix4fv",
    "glGetUniformLocation",
    "wglGetProcAddress",
    "glewInit",
];

/// Look up a symbol in [`GL_SYMBOLS`] (guest names are case-sensitive in
/// GL, but stdcall decoration and a leading underscore are tolerated).
#[must_use]
pub fn lookup_gl_symbol(name: &str) -> Option<&'static GlSymbol> {
    let key = normalize_gl_name(name);
    GL_SYMBOLS
        .iter()
        .find(|s| s.name == key.as_str())
        .or_else(|| {
            GL_SYMBOLS
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&key))
        })
}

/// Strip PE stdcall decoration (`_glFoo@8` → `glFoo`).
#[must_use]
pub fn normalize_gl_name(name: &str) -> String {
    let mut text = name.trim().to_owned();
    // GLEW function-pointer variables are named `__glewFoo`; normalising the
    // variable name gives the underlying GL entry point (`glFoo`).
    if let Some(rest) = text.strip_prefix("__glew") {
        if rest.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            return format!("gl{rest}");
        }
    }
    if let Some(stripped) = text.strip_prefix('_') {
        text = stripped.to_owned();
    }
    if let Some(at) = text.find('@') {
        if text[at + 1..].chars().all(|c| c.is_ascii_digit()) {
            text.truncate(at);
        }
    }
    text
}

/// True for GLEW exported *data* symbols imported by PE images:
/// function-pointer variables (`__glewFoo`) and capability constants
/// (`__GLEW_*`). The loader allocates guest storage for these instead of
/// treating the IAT slot as a direct function address.
#[must_use]
pub fn is_glew_data_symbol(name: &str) -> bool {
    name.starts_with("__glew") || name.starts_with("__GLEW_")
}

/// The GL entry point a GLEW function-pointer variable should contain, when
/// it is part of the guest OpenGL surface (`__glewFoo` → `glFoo`).
#[must_use]
pub fn glew_pointer_target(name: &str) -> Option<String> {
    let rest = name.strip_prefix("__glew")?;
    if !rest.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        return None;
    }
    let target = format!("gl{rest}");
    lookup_gl_symbol(&target).map(|_| target)
}

/// One row of a rendered [`GlCapabilityReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlSymbolReport {
    /// Symbol name.
    pub name: String,
    /// Owning module.
    pub module: String,
    /// Support status tag (`implemented`/`shimmed`/`unsupported`).
    pub status: &'static str,
    /// Status note / unsupported alternative.
    pub note: String,
    /// Whether the Cocos2d-x render path requires it.
    pub required_by_cocos2d: bool,
}

/// OpenGL capability report (Phase 10): versions, extensions, symbol
/// statuses and the separately-tracked subsystems.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlCapabilityReport {
    /// `glGetString(GL_VERSION)` answer.
    pub version: String,
    /// `glGetString(GL_SHADING_LANGUAGE_VERSION)` answer.
    pub glsl_version: String,
    /// Extension strings reported to the guest.
    pub extensions: Vec<String>,
    /// Per-symbol rows.
    pub symbols: Vec<GlSymbolReport>,
    /// Implemented/shimmed symbol count.
    pub dispatchable: usize,
    /// Unsupported symbol count.
    pub unsupported: usize,
    /// Cocos-required symbols not dispatchable (must stay zero).
    pub missing_cocos_required: Vec<String>,
    /// Separately tracked subsystems.
    pub separate_subsystems: Vec<SeparateSubsystem>,
}

impl GlCapabilityReport {
    /// Human-readable rendering.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!(
            "OpenGL compatibility (CPU guest surface):\n  version: {}\n  glsl: {}\n  extensions: {}\n  symbols: {} dispatchable, {} unsupported\n",
            self.version,
            self.glsl_version,
            self.extensions.join(" "),
            self.dispatchable,
            self.unsupported
        );
        if self.missing_cocos_required.is_empty() {
            out.push_str("  cocos2d render path: all required symbols dispatchable\n");
        } else {
            out.push_str(&format!(
                "  cocos2d render path: MISSING {:?}\n",
                self.missing_cocos_required
            ));
        }
        for row in &self.symbols {
            if row.status != "implemented" {
                out.push_str(&format!(
                    "  {}!{}: {} ({})\n",
                    row.module, row.name, row.status, row.note
                ));
            }
        }
        for sub in &self.separate_subsystems {
            out.push_str(&format!(
                "  tracked separately: {} ({}) — {}\n",
                sub.module, sub.subsystem, sub.note
            ));
        }
        out
    }
}

/// Build the OpenGL capability report from [`GL_SYMBOLS`].
#[must_use]
pub fn opengl_capability_report() -> GlCapabilityReport {
    let mut dispatchable = 0usize;
    let mut unsupported = 0usize;
    let mut symbols = Vec::with_capacity(GL_SYMBOLS.len());
    for symbol in GL_SYMBOLS {
        match symbol.status {
            GlSymbolStatus::Unsupported { .. } => unsupported += 1,
            _ => dispatchable += 1,
        }
        symbols.push(GlSymbolReport {
            name: symbol.name.to_owned(),
            module: symbol.module.to_owned(),
            status: symbol.status.tag(),
            note: symbol.status.note().to_owned(),
            required_by_cocos2d: symbol.required_by_cocos2d,
        });
    }
    let missing_cocos_required = COCOS_REQUIRED_SYMBOLS
        .iter()
        .filter(|name| {
            !matches!(
                lookup_gl_symbol(name).map(|s| s.status),
                Some(GlSymbolStatus::Implemented | GlSymbolStatus::Shimmed(_))
            )
        })
        .map(|name| (*name).to_owned())
        .collect();
    GlCapabilityReport {
        version: VERSION_STRING.to_owned(),
        glsl_version: GLSL_VERSION_STRING.to_owned(),
        extensions: GL_EXTENSIONS_LIST.iter().map(|e| (*e).to_owned()).collect(),
        symbols,
        dispatchable,
        unsupported,
        missing_cocos_required,
        separate_subsystems: SEPARATE_SUBSYSTEMS.to_vec(),
    }
}

// ---------------------------------------------------------------------------
// GLSL subset analysis (bounds-checked, fuzz-friendly; no unwrap)
// ---------------------------------------------------------------------------

/// One construct found outside the supported GLSL subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlslUnsupported {
    /// Offending token/construct.
    pub token: String,
    /// 1-based source line.
    pub line: usize,
    /// Nearest supported alternative.
    pub alternative: String,
}

/// A `uniform`/`attribute`/`in`/`out` declaration found in a shader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlslDecl {
    /// Declaration kind (`uniform`, `attribute`, `in`, `out`, `varying`).
    pub kind: String,
    /// GLSL type token (`vec4`, `sampler2D`, …).
    pub glsl_type: String,
    /// Declared name.
    pub name: String,
}

/// Result of analysing one shader source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlslAnalysis {
    /// `#version` argument, when present.
    pub version: Option<String>,
    /// All declarations, in source order.
    pub declarations: Vec<GlslDecl>,
    /// Constructs outside the supported subset.
    pub unsupported: Vec<GlslUnsupported>,
    /// Built-in Cocos2d-x shader name, when the source is recognised.
    pub cocos_shader: Option<&'static str>,
    /// Tokens seen (bounded by the input length), for diagnostics.
    pub token_count: usize,
}

/// Built-in Cocos2d-x shader names (Plan Phase 6 list).
pub const COCOS_SHADER_NAMES: &[&str] = &[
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

fn unsupported_alternative(token: &str) -> Option<&'static str> {
    Some(match token {
        "dFdx" | "dFdy" | "fwidth" => {
            "software slope approximation (no derivatives in the CPU subset)"
        }
        "textureLod" | "textureGrad" | "textureProj" => "texture2D/texture with level 0",
        "textureSize" => "hard-code the texture size as a uniform",
        "geometry" | "layout" => "vertex/fragment stages only",
        "switch" => "if/else chains",
        "discard" => "alpha-test via uniform colour (ccPositionTextureColorAlphaTest)",
        _ => return None,
    })
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack.windows(needle.len()).any(|w| w == needle)
}

struct Tokenizer<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl Tokenizer<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Skip whitespace and `//` / `/* */` comments (unterminated block
    /// comments simply run to EOF — never an error, never a panic).
    fn skip_trivia(&mut self) {
        loop {
            match self.peek() {
                Some(b'\n') => {
                    self.line += 1;
                    self.pos += 1;
                }
                Some(c) if c.is_ascii_whitespace() => self.pos += 1,
                Some(b'/') if self.bytes.get(self.pos + 1) == Some(&b'/') => {
                    while matches!(self.peek(), Some(c) if c != b'\n') {
                        self.pos += 1;
                    }
                }
                Some(b'/') if self.bytes.get(self.pos + 1) == Some(&b'*') => {
                    self.pos += 2;
                    while self.pos < self.bytes.len() {
                        if self.peek() == Some(b'\n') {
                            self.line += 1;
                        }
                        if self.peek() == Some(b'*') && self.bytes.get(self.pos + 1) == Some(&b'/')
                        {
                            self.pos += 2;
                            break;
                        }
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    /// Next identifier/number/punctuation token with its line. Works on
    /// raw bytes, so invalid UTF-8 can never panic or inflate the token
    /// count beyond the input length.
    fn next_token(&mut self) -> Option<(String, usize)> {
        self.skip_trivia();
        let start_line = self.line;
        let first = self.peek()?;
        if first.is_ascii_alphabetic() || first == b'_' {
            let start = self.pos;
            while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'_') {
                self.pos += 1;
            }
            return Some((
                String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned(),
                start_line,
            ));
        }
        if first.is_ascii_digit() {
            let start = self.pos;
            while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'.') {
                self.pos += 1;
            }
            return Some((
                String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned(),
                start_line,
            ));
        }
        self.pos += 1;
        Some(((first as char).to_string(), start_line))
    }
}

/// Analyse guest shader `source` against the supported GLSL subset.
///
/// Total over all inputs: oversized inputs are the caller's cap, invalid
/// UTF-8 is tokenised byte-wise, and no indexing can panic — this is
/// the entry point the fuzz-style tests hammer.
#[must_use]
pub fn analyze_glsl_bytes(source: &[u8]) -> GlslAnalysis {
    analyze_glsl_slice(source)
}

/// Analyse already-decoded shader text.
#[must_use]
pub fn analyze_glsl_text(text: &str) -> GlslAnalysis {
    analyze_glsl_slice(text.as_bytes())
}

fn analyze_glsl_slice(bytes: &[u8]) -> GlslAnalysis {
    let mut analysis = GlslAnalysis::default();
    // Cocos shader names appear in comments as well as identifiers.
    for known in COCOS_SHADER_NAMES {
        if contains_subslice(bytes, known.as_bytes()) {
            analysis.cocos_shader = Some(known);
            break;
        }
    }
    let mut tokenizer = Tokenizer {
        bytes,
        pos: 0,
        line: 1,
    };
    let mut window: VecDeque<String> = VecDeque::new();
    while let Some((token, line)) = tokenizer.next_token() {
        analysis.token_count = analysis.token_count.saturating_add(1);
        if token == "#" {
            if let Some((directive, _)) = tokenizer.next_token() {
                if directive == "version" {
                    if let Some((version, _)) = tokenizer.next_token() {
                        analysis.version = Some(version);
                    }
                }
                window.clear();
                continue;
            }
        }
        if let Some(alt) = unsupported_alternative(&token) {
            analysis.unsupported.push(GlslUnsupported {
                token: token.clone(),
                line,
                alternative: alt.to_owned(),
            });
        }
        // Declaration pattern: <kind> <type> <name>
        window.push_back(token);
        if window.len() > 3 {
            window.pop_front();
        }
        if window.len() == 3 {
            let mut iter = window.iter();
            let kind = iter.next().cloned().unwrap_or_default();
            let ty = iter.next().cloned().unwrap_or_default();
            let name = iter.next().cloned().unwrap_or_default();
            if matches!(
                kind.as_str(),
                "uniform" | "attribute" | "in" | "out" | "varying"
            ) && !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            {
                analysis.declarations.push(GlslDecl {
                    kind,
                    glsl_type: ty,
                    name,
                });
            }
        }
    }
    analysis
}

/// Validate guest shader bytes: size cap + subset analysis. Returns a
/// structured diagnostic (never panics) on oversized input.
pub fn validate_shader_bytes(
    symbol: &str,
    source: &[u8],
) -> std::result::Result<GlslAnalysis, StructuredDiagnostic> {
    if source.len() > MAX_SHADER_SIZE {
        return Err(StructuredDiagnostic::new(symbol)
            .with_category(DiagCategory::InvalidValue, GL_INVALID_VALUE)
            .with_message(format!(
                "shader source {} bytes exceeds the {}-byte cap",
                source.len(),
                MAX_SHADER_SIZE
            ))
            .with_alternative("split the shader or raise MAX_SHADER_SIZE"));
    }
    if let Some(end) = source.iter().position(|b| *b == 0) {
        // NUL terminates the C source, matching how guests pass it.
        return Ok(analyze_glsl_bytes(&source[..end]));
    }
    Ok(analyze_glsl_bytes(source))
}

// ---------------------------------------------------------------------------
// Guest-memory helpers (all bounds-checked; no unwrap on guest bytes)
// ---------------------------------------------------------------------------

fn mem_diag(symbol: &str, address: u64, message: impl Into<String>) -> StructuredDiagnostic {
    StructuredDiagnostic::new(symbol)
        .with_category(DiagCategory::InvalidGuestAddress, GL_INVALID_VALUE)
        .with_address(address)
        .with_message(message)
        .with_alternative("pass a mapped, writable guest buffer")
}

/// Read exactly `len` guest bytes with a hard cap and overflow check.
pub fn read_guest_bytes(
    mem: &dyn GuestMemory,
    symbol: &str,
    address: u64,
    len: usize,
    cap: usize,
) -> std::result::Result<Vec<u8>, StructuredDiagnostic> {
    if len > cap {
        return Err(mem_diag(
            symbol,
            address,
            format!("guest read of {len} bytes exceeds the {cap}-byte cap"),
        ));
    }
    if address.checked_add(len as u64).is_none() {
        return Err(mem_diag(symbol, address, "guest address range overflows"));
    }
    let mut out = vec![0u8; len];
    mem.read(address, &mut out)
        .map_err(|_| mem_diag(symbol, address, "guest read failed (unmapped or protected)"))?;
    Ok(out)
}

/// Read a NUL-terminated guest string, capped at `cap` bytes.
pub fn read_guest_cstring(
    mem: &dyn GuestMemory,
    symbol: &str,
    address: u64,
    cap: usize,
) -> std::result::Result<String, StructuredDiagnostic> {
    if address == 0 {
        return Err(mem_diag(symbol, address, "null guest string pointer"));
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut offset: u64 = 0;
    loop {
        if bytes.len() >= cap {
            return Err(mem_diag(
                symbol,
                address,
                format!("guest string exceeds the {cap}-byte cap"),
            ));
        }
        let at = address
            .checked_add(offset)
            .ok_or_else(|| mem_diag(symbol, address, "guest string address overflows"))?;
        let byte = mem
            .read_u8(at)
            .map_err(|_| mem_diag(symbol, at, "guest string is not mapped"))?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
        offset += 1;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read `count` guest pointers of `ptr_size` (4 or 8) bytes each.
pub fn read_guest_pointers(
    mem: &dyn GuestMemory,
    symbol: &str,
    address: u64,
    count: usize,
    ptr_size: u32,
) -> std::result::Result<Vec<u64>, StructuredDiagnostic> {
    if count > 4096 {
        return Err(mem_diag(
            symbol,
            address,
            format!("pointer count {count} exceeds the 4096 cap"),
        ));
    }
    let width = if ptr_size == 4 { 4 } else { 8 };
    let total = count
        .checked_mul(width)
        .ok_or_else(|| mem_diag(symbol, address, "pointer array size overflows"))?;
    let bytes = read_guest_bytes(mem, symbol, address, total, 4096 * 8)?;
    let mut out = Vec::with_capacity(count);
    for chunk in bytes.chunks_exact(width) {
        let mut buf = [0u8; 8];
        buf[..width].copy_from_slice(chunk);
        out.push(u64::from_le_bytes(buf));
    }
    Ok(out)
}

fn write_guest_bytes(
    mem: &mut dyn GuestMemory,
    symbol: &str,
    address: u64,
    bytes: &[u8],
) -> std::result::Result<(), StructuredDiagnostic> {
    if address.checked_add(bytes.len() as u64).is_none() {
        return Err(mem_diag(symbol, address, "guest write range overflows"));
    }
    mem.write(address, bytes).map_err(|_| {
        mem_diag(
            symbol,
            address,
            "guest write failed (unmapped or protected)",
        )
    })
}

fn decode_u32s(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn decode_i32s(bytes: &[u8]) -> Vec<i32> {
    decode_u32s(bytes).into_iter().map(|v| v as i32).collect()
}

fn decode_f32s(bytes: &[u8]) -> Vec<f32> {
    decode_u32s(bytes).into_iter().map(f32::from_bits).collect()
}

/// A [`GuestMemory`] that always fails — used by the memory-free
/// [`GlCompat::dispatch`] path so pointer-needing calls degrade to
/// structured diagnostics instead of pretending to read host memory.
#[derive(Debug, Default)]
pub struct NullMemory;

impl GuestMemory for NullMemory {
    fn read(&self, addr: u64, _out: &mut [u8]) -> Result<()> {
        Err(NexError::InvalidAddress(addr))
    }

    fn write(&mut self, addr: u64, _bytes: &[u8]) -> Result<()> {
        Err(NexError::InvalidAddress(addr))
    }
}

// ---------------------------------------------------------------------------
// CPU framebuffer + host object records
// ---------------------------------------------------------------------------

/// CPU RGBA8 framebuffer (packed `r|g<<8|b<<16|a<<24`, row 0 at top).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuFramebuffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Packed RGBA8888 pixels, row-major from the top-left.
    pub pixels: Vec<u32>,
}

impl CpuFramebuffer {
    /// Zero-filled (transparent black) framebuffer.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let count = (width as usize).saturating_mul(height as usize);
        Self {
            width,
            height,
            pixels: vec![0; count],
        }
    }

    /// FNV-1a (64-bit) hash — identical construction to
    /// `nexarch_graphics::hash_pixels`, so golden hashes agree across
    /// the guest-GL and D3D-command paths.
    #[must_use]
    pub fn hash(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &pixel in &self.pixels {
            for byte in pixel.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
        hash ^= self.pixels.len() as u64;
        hash.wrapping_mul(0x0100_0000_01b3)
    }

    /// Pixel at `(x, y)` (top-left origin), when inside.
    #[must_use]
    pub fn pixel(&self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height {
            return None;
        }
        let index = y as usize * self.width as usize + x as usize;
        self.pixels.get(index).copied()
    }
}

#[derive(Clone, Debug, Default)]
struct GlTexture {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>,
    params: BTreeMap<u32, u32>,
}

#[derive(Clone, Debug, Default)]
struct GlBuffer {
    data: Vec<u8>,
    usage: u32,
    /// Immutable storage (`glBufferStorage`); sub-data needs the dynamic bit.
    immutable: bool,
    /// `glBufferStorage` flags.
    storage_flags: u32,
    /// Active mapping: `(offset, length, access flags, guest pointer)`.
    mapped: Option<(u64, u64, u32, u64)>,
}

/// One sampler object (Phase 2): parameter records only — sampling itself
/// is the Phase 5 texture path in `nexarch-graphics`.
#[derive(Clone, Debug, Default)]
struct GlSampler {
    params_i: BTreeMap<u32, i32>,
    params_f: BTreeMap<u32, f32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct GlAttrib {
    enabled: bool,
    buffer: u32,
    size: i32,
    gl_type: u32,
    normalized: bool,
    integer: bool,
    stride: u32,
    offset: u64,
    /// Client-array source (no ARRAY_BUFFER bound at pointer time): the
    /// offset is a guest address our host fetch cannot dereference.
    client: bool,
    /// Per-instance divisor (0 = per-vertex).
    divisor: u32,
    /// Separate-format binding index (`glVertexAttribBinding`).
    binding: Option<u32>,
    /// Relative offset inside the bound vertex buffer.
    relative_offset: u64,
    /// Generic current value (`glVertexAttrib*f`).
    generic: [f32; 4],
}

/// One `glBindVertexBuffer` record inside a VAO.
#[derive(Clone, Copy, Debug, Default)]
struct GlVertexBufferBinding {
    buffer: u32,
    offset: u64,
    stride: u32,
}

#[derive(Clone, Debug, Default)]
struct GlVao {
    attribs: BTreeMap<u32, GlAttrib>,
    /// Element buffer bound in this VAO (0 = none; draws then read guest
    /// client indices).
    element_buffer: u32,
    /// `glBindVertexBuffer` records by binding index.
    vertex_buffers: BTreeMap<u32, GlVertexBufferBinding>,
}

/// One stored `glUniform*` value.
#[derive(Clone, Debug, PartialEq)]
pub enum GlUniformValue {
    /// Integer scalar/vector (`n` components used).
    I([i32; 4], u8),
    /// Float scalar/vector.
    F([f32; 4], u8),
    /// Unsigned scalar/vector.
    U([u32; 4], u8),
    /// Matrix (column-major) with row/column counts.
    Mat(Vec<f32>, usize, usize),
}

#[derive(Clone, Debug, Default)]
struct GlProgram {
    shaders: Vec<u32>,
    linked: bool,
    info_log: String,
    /// Uniform name → location (source order of first declaration).
    uniforms: BTreeMap<String, i32>,
    /// Uniform name → GLSL type (for `glGetActiveUniform`).
    uniform_types: BTreeMap<String, String>,
    /// Attrib name → location.
    attribs: BTreeMap<String, i32>,
    /// Location → stored value.
    values: BTreeMap<i32, GlUniformValue>,
}

#[derive(Clone, Debug, Default)]
struct GlShader {
    gl_type: u32,
    source: String,
    compiled: bool,
    info_log: String,
    analysis: Option<GlslAnalysis>,
}

/// One recorded `glDraw*` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlDrawRecord {
    /// Draw mode enum.
    pub mode: u32,
    /// Requested element/vertex count.
    pub count: u32,
    /// Element type enum (0 for non-indexed draws).
    pub gl_type: u32,
    /// FNV-1a hash of the resolved index list (draws are golden-tested).
    pub indices_hash: u64,
    /// Resolved position count, when an attrib buffer was available.
    pub vertex_count: usize,
}

/// One traced GL call (bounded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlTraceEntry {
    /// Canonical symbol name.
    pub symbol: String,
    /// Short result summary.
    pub summary: String,
}

fn pack_rgba(c: [f32; 4]) -> u32 {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    u32::from(to_u8(c[0]))
        | (u32::from(to_u8(c[1])) << 8)
        | (u32::from(to_u8(c[2])) << 16)
        | (u32::from(to_u8(c[3])) << 24)
}

fn unpack_rgba(pixel: u32) -> [f32; 4] {
    let chan = |shift: u32| ((pixel >> shift) & 0xFF) as f32 / 255.0;
    [chan(0), chan(8), chan(16), chan(24)]
}

fn hash_indices(indices: &[u32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &index in indices {
        for byte in index.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

// ---------------------------------------------------------------------------
// GlCompat: guest context state + Cocos dispatch glue
// ---------------------------------------------------------------------------

/// Guest OpenGL context state and dispatch glue (Phase 9/10 layer).
///
/// One instance lives inside `Win32` (field `gl`); the standalone
/// constructors are for tests and for other phases to drive directly.
#[derive(Debug)]
pub struct GlCompat {
    contexts: BTreeSet<u64>,
    next_context: u64,
    current_context: u64,
    current_dc: u64,
    current_pixel_format: i32,
    swap_interval: i32,
    pixel_store: BTreeMap<u32, u32>,
    swap_count: u64,

    error_queue: VecDeque<u32>,
    enabled: BTreeSet<u32>,
    viewport: [i32; 4],
    scissor: [i32; 4],
    clear_color: [f32; 4],
    clear_depth: f32,
    clear_stencil: i32,
    blend_src: u32,
    blend_dst: u32,
    blend_src_alpha: u32,
    blend_dst_alpha: u32,
    blend_equation_rgb: u32,
    blend_equation_alpha: u32,
    blend_color_const: [f32; 4],
    depth_mask: bool,
    depth_func: u32,
    depth_range: (f32, f32),
    color_mask: [bool; 4],
    color_state: [f32; 4],
    cull_face: u32,
    front_face: u32,
    stencil_func: u32,
    stencil_ref: i32,
    stencil_value_mask: u32,
    stencil_op: [u32; 3],
    stencil_back_func: u32,
    stencil_back_ref: i32,
    stencil_back_value_mask: u32,
    stencil_back_op: [u32; 3],
    stencil_write_mask: u32,
    stencil_write_mask_back: u32,
    polygon_mode: u32,
    line_width: f32,
    point_size: f32,
    alpha_func: u32,
    alpha_ref: f32,
    logic_op: u32,
    indexed_caps: BTreeMap<(u32, u32), bool>,
    samplers: BTreeMap<u32, GlSampler>,
    next_sampler: u32,
    sampler_units: [u32; 32],
    indexed_buffers: BTreeMap<(u32, u32), (u32, u64, u64)>,
    attrib_locations: BTreeMap<String, u32>,
    fbo_rb_attachments: BTreeMap<u32, BTreeMap<u32, u32>>,
    fbo_tex_attachments: BTreeMap<u32, BTreeMap<u32, u32>>,
    renderbuffer_info: BTreeMap<u32, (u32, i32, i32, i32)>,
    flush_count: u64,
    finish_count: u64,

    active_texture_unit: u32,
    textures: BTreeMap<u32, GlTexture>,
    next_texture: u32,

    buffers: BTreeMap<u32, GlBuffer>,
    next_buffer: u32,
    bound_buffers: BTreeMap<u32, u32>,

    vertex_arrays: BTreeMap<u32, GlVao>,
    next_vertex_array: u32,
    current_vertex_array: u32,

    shaders: BTreeMap<u32, GlShader>,
    next_shader: u32,
    programs: BTreeMap<u32, GlProgram>,
    next_program: u32,
    current_program: u32,

    framebuffers: BTreeSet<u32>,
    next_framebuffer: u32,
    current_framebuffer: u32,
    renderbuffers: BTreeSet<u32>,
    next_renderbuffer: u32,
    bound_renderbuffer: u32,

    /// CPU framebuffer the guest draws into.
    pub framebuffer: CpuFramebuffer,
    /// Most recent draw (golden/differential tests hook here).
    pub last_draw: Option<GlDrawRecord>,
    /// Bounded call trace.
    trace: Vec<GlTraceEntry>,
    /// Recorded structured diagnostics (bounded).
    diagnostics: Vec<StructuredDiagnostic>,

    /// Whether `glewInit` ran.
    pub glew_initialized: bool,
    /// Guest pointer width (4 or 8) used for pointer-array reads.
    pub pointer_size: u32,
    has_guest_memory: bool,
    string_scratch_base: u64,
    string_scratch_size: u64,
    string_scratch_next: u64,
}

impl Default for GlCompat {
    fn default() -> Self {
        Self::new()
    }
}

impl GlCompat {
    /// Fresh state with one implicit current context (shim: guests that
    /// call `gl*` before `wglMakeCurrent` in a harness still work; real
    /// guests create a context first and the ids stay consistent).
    #[must_use]
    pub fn new() -> Self {
        let mut compat = Self {
            contexts: BTreeSet::new(),
            next_context: 1,
            current_context: 0,
            current_dc: 0,
            current_pixel_format: 1,
            swap_interval: 1,
            pixel_store: BTreeMap::new(),
            swap_count: 0,
            error_queue: VecDeque::new(),
            enabled: BTreeSet::new(),
            viewport: [0, 0, 640, 360],
            scissor: [0, 0, 640, 360],
            clear_color: [0.0, 0.0, 0.0, 0.0],
            clear_depth: 1.0,
            clear_stencil: 0,
            // GL default blend factors.
            blend_src: 0x0302, // GL_SRC_ALPHA
            blend_dst: 0x0303, // GL_ONE_MINUS_SRC_ALPHA
            blend_src_alpha: 0x0302,
            blend_dst_alpha: 0x0303,
            blend_equation_rgb: 0x8006, // GL_FUNC_ADD
            blend_equation_alpha: 0x8006,
            blend_color_const: [0.0; 4],
            depth_mask: true,
            depth_func: 0x0201, // GL_LESS
            depth_range: (0.0, 1.0),
            color_mask: [true; 4],
            color_state: [1.0, 1.0, 1.0, 1.0],
            cull_face: 0x0405,    // GL_BACK
            front_face: 0x0901,   // GL_CCW
            stencil_func: 0x0207, // GL_ALWAYS
            stencil_ref: 0,
            stencil_value_mask: 0xFFFF_FFFF,
            stencil_op: [0x1E00; 3], // GL_KEEP
            stencil_back_func: 0x0207,
            stencil_back_ref: 0,
            stencil_back_value_mask: 0xFFFF_FFFF,
            stencil_back_op: [0x1E00; 3],
            stencil_write_mask: 0xFFFF_FFFF,
            stencil_write_mask_back: 0xFFFF_FFFF,
            polygon_mode: 0x1B02, // GL_FILL
            line_width: 1.0,
            point_size: 1.0,
            alpha_func: 0x0207, // GL_ALWAYS
            alpha_ref: 0.0,
            logic_op: 0x1503, // GL_COPY
            indexed_caps: BTreeMap::new(),
            samplers: BTreeMap::new(),
            next_sampler: 1,
            sampler_units: [0; 32],
            indexed_buffers: BTreeMap::new(),
            attrib_locations: BTreeMap::new(),
            fbo_rb_attachments: BTreeMap::new(),
            fbo_tex_attachments: BTreeMap::new(),
            renderbuffer_info: BTreeMap::new(),
            flush_count: 0,
            finish_count: 0,
            active_texture_unit: 0,
            textures: BTreeMap::new(),
            next_texture: 1,
            buffers: BTreeMap::new(),
            next_buffer: 1,
            bound_buffers: BTreeMap::new(),
            vertex_arrays: BTreeMap::new(),
            next_vertex_array: 1,
            current_vertex_array: 0,
            shaders: BTreeMap::new(),
            next_shader: 1,
            programs: BTreeMap::new(),
            next_program: 1,
            current_program: 0,
            framebuffers: BTreeSet::new(),
            next_framebuffer: 1,
            current_framebuffer: 0,
            renderbuffers: BTreeSet::new(),
            next_renderbuffer: 1,
            bound_renderbuffer: 0,
            framebuffer: CpuFramebuffer::new(640, 360),
            last_draw: None,
            trace: Vec::new(),
            diagnostics: Vec::new(),
            glew_initialized: false,
            pointer_size: 8,
            has_guest_memory: false,
            string_scratch_base: 0,
            string_scratch_size: 0,
            string_scratch_next: 0,
        };
        let handle = compat.alloc_context();
        compat.current_context = handle;
        compat.current_dc = 1;
        compat.vertex_arrays.insert(0, GlVao::default());
        compat
    }

    /// Recorded structured diagnostics, oldest first.
    #[must_use]
    pub fn diagnostics(&self) -> &[StructuredDiagnostic] {
        &self.diagnostics
    }

    /// Bounded GL call trace, oldest first.
    #[must_use]
    pub fn trace(&self) -> &[GlTraceEntry] {
        &self.trace
    }

    /// Number of `SwapBuffers`/`wglSwapBuffers` presents so far.
    #[must_use]
    pub const fn swap_count(&self) -> u64 {
        self.swap_count
    }

    /// Current WGL context handle (0 when none is current).
    #[must_use]
    pub const fn current_context(&self) -> u64 {
        self.current_context
    }

    /// Active texture unit index (0-based).
    #[must_use]
    pub const fn active_texture_unit(&self) -> u32 {
        self.active_texture_unit
    }

    /// Currently bound program (0 when none).
    #[must_use]
    pub const fn current_program(&self) -> u32 {
        self.current_program
    }

    /// Record a diagnostic from the `Win32`/loader layer (bounded like
    /// all dispatch diagnostics).
    pub fn record_diagnostic(&mut self, diagnostic: StructuredDiagnostic) {
        self.record(diagnostic);
    }

    /// Whether `wglGetProcAddress` can resolve `name` to a dispatchable
    /// thunk (standalone thunk namespace, see [`Self::thunk_address_for`]).
    #[must_use]
    pub fn wgl_resolves(&self, name: &str) -> bool {
        matches!(
            lookup_gl_symbol(name).map(|s| s.status),
            Some(GlSymbolStatus::Implemented | GlSymbolStatus::Shimmed(_))
        )
    }

    /// Standalone synthetic thunk address for a dispatchable symbol:
    /// `GL_THUNK_BASE + symbol_index * 8`. Inverse:
    /// [`Self::symbol_for_thunk`]. Inside a `Win32` the registered
    /// native-export addresses are authoritative instead.
    #[must_use]
    pub fn thunk_address_for(&self, name: &str) -> Option<u64> {
        if !self.wgl_resolves(name) {
            return None;
        }
        let key = normalize_gl_name(name);
        let index = GL_SYMBOLS.iter().position(|s| s.name == key)?;
        GL_THUNK_BASE.checked_add(index as u64 * 8)
    }

    /// Symbol name behind a standalone thunk address.
    #[must_use]
    pub fn symbol_for_thunk(&self, address: u64) -> Option<&'static str> {
        let offset = address.checked_sub(GL_THUNK_BASE)?;
        if offset % 8 != 0 {
            return None;
        }
        let index = usize::try_from(offset / 8).ok()?;
        GL_SYMBOLS.get(index).map(|s| s.name)
    }

    /// Configure the guest scratch region `glGetString` answers are
    /// copied into (the `Win32` layer reserves one at startup).
    pub fn configure_string_scratch(&mut self, base: u64, size: u64) {
        self.string_scratch_base = base;
        self.string_scratch_size = size;
        self.string_scratch_next = 0;
    }

    /// Resize the CPU framebuffer (host-side; a harness convenience —
    /// guests normally size via `glViewport` + the surface).
    pub fn resize_framebuffer(
        &mut self,
        width: u32,
        height: u32,
    ) -> std::result::Result<(), StructuredDiagnostic> {
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| {
                StructuredDiagnostic::new("resize_framebuffer")
                    .with_category(DiagCategory::InvalidValue, GL_INVALID_VALUE)
                    .with_message("framebuffer dimensions overflow")
            })?;
        if width > MAX_DIMENSION || height > MAX_DIMENSION || pixels > MAX_FRAMEBUFFER_PIXELS {
            return Err(StructuredDiagnostic::new("resize_framebuffer")
                .with_category(DiagCategory::InvalidValue, GL_INVALID_VALUE)
                .with_message(format!(
                    "framebuffer {width}x{height} exceeds CPU caps ({MAX_DIMENSION}px, {MAX_FRAMEBUFFER_PIXELS} pixels)"
                )));
        }
        self.framebuffer = CpuFramebuffer::new(width, height);
        Ok(())
    }

    /// Golden hash of the current CPU framebuffer.
    #[must_use]
    pub fn framebuffer_hash(&self) -> u64 {
        self.framebuffer.hash()
    }

    /// Capability report for the guest OpenGL surface.
    #[must_use]
    pub fn capability_report(&self) -> GlCapabilityReport {
        opengl_capability_report()
    }

    fn alloc_context(&mut self) -> u64 {
        let id = self.next_context;
        self.next_context = self.next_context.saturating_add(1);
        let handle = 0xC000_0000u64 | (id << 4);
        self.contexts.insert(handle);
        handle
    }

    fn record(&mut self, diagnostic: StructuredDiagnostic) {
        if diagnostic.gl_error != GL_NO_ERROR && self.error_queue.len() < 32 {
            self.error_queue.push_back(diagnostic.gl_error);
        }
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics.push(diagnostic);
        }
    }

    fn trace_entry(&mut self, symbol: &str, summary: impl Into<String>) {
        if self.trace.len() >= MAX_TRACE {
            self.trace.remove(0);
        }
        self.trace.push(GlTraceEntry {
            symbol: symbol.to_owned(),
            summary: summary.into(),
        });
    }

    /// Memory-free dispatch: pure-state calls work; calls that must
    /// read/write guest memory fail with a structured diagnostic
    /// pointing at [`Self::dispatch_with_memory`].
    pub fn dispatch(
        &mut self,
        symbol: &str,
        args: &[u64],
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let mut null = NullMemory;
        self.has_guest_memory = false;
        self.dispatch_inner(symbol, args, &mut null)
    }

    /// Dispatch one guest GL/WGL symbol, reading/writing guest memory
    /// through `mem` where the ABI requires it (shader sources, name
    /// pointers, out-params, indexed draws from client memory).
    pub fn dispatch_with_memory(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        self.has_guest_memory = true;
        self.dispatch_inner(symbol, args, mem)
    }

    fn dispatch_inner(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let key = normalize_gl_name(symbol);
        let Some(info) = lookup_gl_symbol(&key) else {
            let diagnostic = StructuredDiagnostic::new(key.clone())
                .with_category(DiagCategory::UnsupportedSymbol, GL_INVALID_OPERATION)
                .with_message("symbol is not part of the guest OpenGL surface")
                .with_alternative(
                    nearest_supported_symbol(&key).unwrap_or("glGetError (see capability report)"),
                );
            self.record(diagnostic.clone());
            return Err(diagnostic);
        };
        if let GlSymbolStatus::Unsupported { alternative } = info.status {
            let diagnostic = StructuredDiagnostic::new(info.name)
                .with_module(info.module)
                .with_category(DiagCategory::KnownUnsupported, GL_INVALID_OPERATION)
                .with_message("known GL export outside the CPU compatibility subset")
                .with_alternative(alternative);
            self.record(diagnostic.clone());
            return Err(diagnostic);
        }
        match self.handle(info.name, args, mem) {
            Ok(value) => {
                self.trace_entry(info.name, format!("-> {value:#x}"));
                Ok(value)
            }
            Err(diagnostic) => {
                let diagnostic = diagnostic.with_module(info.module);
                self.record(diagnostic.clone());
                Err(diagnostic)
            }
        }
    }

    fn invalid_enum(&self, symbol: &str, value: u32, what: &str) -> StructuredDiagnostic {
        StructuredDiagnostic::new(symbol)
            .with_category(DiagCategory::InvalidEnum, GL_INVALID_ENUM)
            .with_enum(value)
            .with_message(format!("{what} {value:#010x} is not accepted"))
            .with_alternative("see the OpenGL capability report for accepted enums")
    }

    fn invalid_value(&self, symbol: &str, what: impl Into<String>) -> StructuredDiagnostic {
        StructuredDiagnostic::new(symbol)
            .with_category(DiagCategory::InvalidValue, GL_INVALID_VALUE)
            .with_message(what)
    }

    fn invalid_operation(&self, symbol: &str, what: impl Into<String>) -> StructuredDiagnostic {
        StructuredDiagnostic::new(symbol)
            .with_category(DiagCategory::InvalidOperation, GL_INVALID_OPERATION)
            .with_message(what)
    }

    fn write_static_string(
        &mut self,
        symbol: &str,
        mem: &mut dyn GuestMemory,
        text: &str,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        if self.string_scratch_base == 0 || self.string_scratch_size == 0 {
            return Err(self.invalid_operation(
                symbol,
                "no guest string scratch region configured (dispatch through Win32 or configure_string_scratch)",
            ));
        }
        let needed = (text.len() + 1) as u64;
        if self.string_scratch_next + needed > self.string_scratch_size {
            self.string_scratch_next = 0; // wrap: oldest answers are short-lived
        }
        if needed > self.string_scratch_size {
            return Err(
                self.invalid_value(symbol, "capability string exceeds the guest scratch region")
            );
        }
        let address = self.string_scratch_base + self.string_scratch_next;
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        write_guest_bytes(mem, symbol, address, &bytes)?;
        self.string_scratch_next += needed;
        Ok(address)
    }

    fn write_out(
        &self,
        symbol: &str,
        mem: &mut dyn GuestMemory,
        address: u64,
        bytes: Vec<u8>,
    ) -> std::result::Result<(), StructuredDiagnostic> {
        if address == 0 {
            if self.has_guest_memory {
                return Err(self.invalid_value(symbol, "null out-parameter pointer"));
            }
            return Ok(()); // host-harness mode: nowhere to write, not an error
        }
        write_guest_bytes(mem, symbol, address, &bytes)
    }

    fn gen_names(
        &mut self,
        symbol: &str,
        kind: GenKind,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let count = arg(args, 0);
        let ptr = arg(args, 1);
        if count > 65_536 {
            return Err(
                self.invalid_value(symbol, format!("name count {count} exceeds the 65536 cap"))
            );
        }
        let mut ids: Vec<u32> = Vec::new();
        for _ in 0..count {
            let id = match kind {
                GenKind::Texture => {
                    let id = self.next_texture;
                    self.next_texture = self.next_texture.saturating_add(1);
                    self.textures.entry(id).or_default();
                    id
                }
                GenKind::Buffer => {
                    let id = self.next_buffer;
                    self.next_buffer = self.next_buffer.saturating_add(1);
                    self.buffers.entry(id).or_default();
                    id
                }
                GenKind::VertexArray => {
                    let id = self.next_vertex_array;
                    self.next_vertex_array = self.next_vertex_array.saturating_add(1);
                    self.vertex_arrays.entry(id).or_default();
                    id
                }
                GenKind::ShaderlessFramebuffer => {
                    let id = self.next_framebuffer;
                    self.next_framebuffer = self.next_framebuffer.saturating_add(1);
                    self.framebuffers.insert(id);
                    id
                }
                GenKind::Renderbuffer => {
                    let id = self.next_renderbuffer;
                    self.next_renderbuffer = self.next_renderbuffer.saturating_add(1);
                    self.renderbuffers.insert(id);
                    id
                }
            };
            ids.push(id);
        }
        if ptr != 0 {
            let mut bytes = Vec::with_capacity(ids.len() * 4);
            for id in &ids {
                bytes.extend_from_slice(&id.to_le_bytes());
            }
            self.write_out(symbol, mem, ptr, bytes)?;
        }
        Ok(u64::from(ids.first().copied().unwrap_or(0)))
    }

    fn bound_buffer(&self, target: u32) -> u32 {
        if target == GL_ELEMENT_ARRAY_BUFFER {
            return self.vao_element_buffer();
        }
        self.bound_buffers.get(&target).copied().unwrap_or(0)
    }

    /// Element buffer captured in the current VAO (0 = none).
    fn vao_element_buffer(&self) -> u32 {
        self.vertex_arrays
            .get(&self.current_vertex_array)
            .map_or(0, |vao| vao.element_buffer)
    }

    fn record_diag_for(&mut self, symbol: &str, message: &str) {
        let diagnostic = StructuredDiagnostic::new(symbol)
            .with_category(DiagCategory::KnownUnsupported, GL_INVALID_OPERATION)
            .with_message(message);
        self.record(diagnostic);
    }

    /// `glCheckFramebufferStatus` for the bound framebuffer (Phase 2/7
    /// subset): default framebuffer is complete; a named FBO needs at
    /// least one allocated attachment, all attachment sizes equal, and
    /// equal sample counts.
    fn framebuffer_status(&self) -> u32 {
        const COMPLETE: u32 = 0x8CD5;
        const INCOMPLETE_ATTACHMENT: u32 = 0x8CD6;
        const INCOMPLETE_MISSING: u32 = 0x8CD7;
        const INCOMPLETE_DIMENSIONS: u32 = 0x8CD9;
        const INCOMPLETE_MULTISAMPLE: u32 = 0x8D56;
        let fbo = self.current_framebuffer;
        if fbo == 0 {
            return COMPLETE;
        }
        let rb_map = self.fbo_rb_attachments.get(&fbo);
        let tex_map = self.fbo_tex_attachments.get(&fbo);
        let has_rb = rb_map.is_some_and(|m| !m.is_empty());
        let has_tex = tex_map.is_some_and(|m| !m.is_empty());
        if !has_rb && !has_tex {
            return INCOMPLETE_MISSING;
        }
        let mut sizes: Vec<(i32, i32, i32)> = Vec::new();
        if let Some(map) = rb_map {
            for &rb in map.values() {
                match self.renderbuffer_info.get(&rb) {
                    Some(&(_, w, h, samples)) => {
                        if w <= 0 || h <= 0 {
                            return INCOMPLETE_ATTACHMENT;
                        }
                        sizes.push((w, h, samples));
                    }
                    None => return INCOMPLETE_ATTACHMENT,
                }
            }
        }
        if let Some(map) = tex_map {
            for &tex in map.values() {
                match self.textures.get(&tex) {
                    Some(record) if record.width > 0 && record.height > 0 => {
                        sizes.push((record.width as i32, record.height as i32, 0));
                    }
                    _ => return INCOMPLETE_ATTACHMENT,
                }
            }
        }
        if sizes
            .windows(2)
            .any(|pair| pair[0].0 != pair[1].0 || pair[0].1 != pair[1].1)
        {
            return INCOMPLETE_DIMENSIONS;
        }
        if sizes.windows(2).any(|pair| pair[0].2 != pair[1].2) {
            return INCOMPLETE_MULTISAMPLE;
        }
        COMPLETE
    }

    fn current_vao(&mut self) -> &mut GlVao {
        let current = self.current_vertex_array;
        self.vertex_arrays.entry(current).or_default()
    }

    fn bound_texture(&self, target: u32) -> u32 {
        self.texture_binding(self.active_texture_unit, target)
    }

    fn texture_binding(&self, unit: u32, target: u32) -> u32 {
        // Bindings live on the default texture record (name 0) params
        // under a synthetic pname key split by unit/target.
        let key = 0x8000_0000u32 | ((unit & 0xFFFF) << 16) | (target & 0xFFFF);
        self.textures
            .get(&0)
            .and_then(|t| t.params.get(&key))
            .copied()
            .unwrap_or(0)
    }

    fn set_texture_binding(&mut self, unit: u32, target: u32, name: u32) {
        let key = 0x8000_0000u32 | ((unit & 0xFFFF) << 16) | (target & 0xFFFF);
        self.textures.entry(0).or_default().params.insert(key, name);
    }

    fn ensure_texture(&mut self, name: u32) -> &mut GlTexture {
        self.textures.entry(name).or_default()
    }

    fn handle(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        match symbol {
            // ----- WGL -------------------------------------------------
            "wglCreateContext" => {
                if self.contexts.len() >= MAX_CONTEXTS {
                    return Err(self.invalid_operation(symbol, "context limit reached"));
                }
                Ok(self.alloc_context())
            }
            "wglCreateContextAttribsARB" => {
                if self.contexts.len() >= MAX_CONTEXTS {
                    return Err(self.invalid_operation(symbol, "context limit reached"));
                }
                let share = arg(args, 1);
                if share != 0 && !self.contexts.contains(&share) {
                    return Err(self.invalid_operation(symbol, "share context does not exist"));
                }
                let attribs_ptr = arg(args, 2);
                if attribs_ptr != 0 && self.has_guest_memory {
                    // Bounded walk of attribute/value pairs until 0.
                    let mut at = attribs_ptr;
                    for _ in 0..32 {
                        let attr = mem
                            .read_u32(at)
                            .map_err(|_| mem_diag(symbol, at, "attrib list is not mapped"))?;
                        if attr == 0 {
                            break;
                        }
                        let _value = mem
                            .read_u32(at + 4)
                            .map_err(|_| mem_diag(symbol, at + 4, "attrib value is not mapped"))?;
                        at += 8;
                    }
                }
                Ok(self.alloc_context())
            }
            "wglMakeCurrent" => {
                let dc = arg(args, 0);
                let ctx = arg(args, 1);
                if ctx == 0 {
                    self.current_context = 0;
                    self.current_dc = 0;
                    return Ok(1);
                }
                if !self.contexts.contains(&ctx) {
                    return Err(self
                        .invalid_operation(symbol, format!("context {ctx:#x} does not exist"))
                        .with_alternative("wglCreateContext"));
                }
                self.current_context = ctx;
                self.current_dc = if dc == 0 { 1 } else { dc };
                Ok(1)
            }
            "wglGetCurrentContext" => Ok(self.current_context),
            "wglGetCurrentDC" => Ok(self.current_dc),
            "wglDeleteContext" => {
                let ctx = arg(args, 0);
                if !self.contexts.remove(&ctx) {
                    return Err(self
                        .invalid_operation(symbol, format!("context {ctx:#x} does not exist"))
                        .with_alternative("wglCreateContext"));
                }
                if self.current_context == ctx {
                    self.current_context = 0;
                    self.current_dc = 0;
                }
                Ok(1)
            }
            "wglShareLists" => {
                let (a, b) = (arg(args, 0), arg(args, 1));
                if !self.contexts.contains(&a) || !self.contexts.contains(&b) {
                    return Err(self
                        .invalid_operation(symbol, "both contexts must exist for wglShareLists"));
                }
                Ok(1)
            }
            "wglGetProcAddress" => {
                let name_ptr = arg(args, 0);
                let name = read_guest_cstring(mem, symbol, name_ptr, MAX_GL_NAME_LEN)?;
                match self.thunk_address_for(&name) {
                    Some(address) => Ok(address),
                    None => Err(StructuredDiagnostic::new(name.clone())
                        .with_category(DiagCategory::UnsupportedSymbol, GL_INVALID_OPERATION)
                        .with_address(name_ptr)
                        .with_message("wglGetProcAddress: symbol not in the guest OpenGL surface")
                        .with_alternative(nearest_supported_symbol(&name).unwrap_or("glGetError"))),
                }
            }
            "wglSwapIntervalEXT" => {
                self.swap_interval = arg_i32(args, 0);
                Ok(1)
            }
            "wglGetExtensionsStringARB" | "wglGetExtensionsStringEXT" => {
                let joined = GL_EXTENSIONS_LIST.join(" ");
                self.write_static_string(symbol, mem, &joined)
            }
            "ChoosePixelFormat" => {
                if arg(args, 0) == 0 && self.current_dc == 0 {
                    return Err(self.invalid_operation(symbol, "null DC and no current DC"));
                }
                Ok(1)
            }
            "SetPixelFormat" => {
                let format = arg_i32(args, 1);
                if format < 1 {
                    return Err(self.invalid_value(symbol, "pixel format index must be >= 1"));
                }
                self.current_pixel_format = format;
                Ok(1)
            }
            "GetPixelFormat" => Ok(self.current_pixel_format as u64),
            "DescribePixelFormat" => {
                let ptr = arg(args, 2);
                if ptr != 0 && self.has_guest_memory {
                    let mut pfd = vec![0u8; 40];
                    pfd[0..2].copy_from_slice(&40u16.to_le_bytes());
                    pfd[2..4].copy_from_slice(&1u16.to_le_bytes());
                    pfd[4..8].copy_from_slice(&0x0004u32.to_le_bytes()); // PFD_SUPPORT_OPENGL
                    pfd[9] = 4; // iPixelType RGBA
                    pfd[10..12].copy_from_slice(&32u16.to_le_bytes()); // cColorBits
                    pfd[22..24].copy_from_slice(&24u16.to_le_bytes()); // cDepthBits
                    pfd[24..26].copy_from_slice(&8u16.to_le_bytes()); // cStencilBits
                    write_guest_bytes(mem, symbol, ptr, &pfd)?;
                }
                Ok(40)
            }
            "wglSwapBuffers" | "SwapBuffers" => {
                if self.current_context == 0 {
                    return Err(self
                        .invalid_operation(symbol, "no current context")
                        .with_alternative("wglMakeCurrent"));
                }
                self.swap_count += 1;
                Ok(1)
            }
            // ----- GLEW --------------------------------------------------
            "glewInit" => {
                self.glew_initialized = true;
                Ok(0) // GLEW_OK
            }
            "glewGetString" => {
                let text = match arg(args, 0) {
                    1 => VERSION_STRING,
                    2 => GLSL_VERSION_STRING,
                    _ => {
                        return Err(self.invalid_enum(
                            symbol,
                            arg_enum(args, 0),
                            "glew string name",
                        ));
                    }
                };
                self.write_static_string(symbol, mem, text)
            }
            "glewIsSupported" => {
                let name = read_guest_cstring(mem, symbol, arg(args, 0), 256)?;
                Ok(u64::from(GL_EXTENSIONS_LIST.contains(&name.as_str())))
            }
            "glewGetErrorString" => {
                let text = match arg(args, 0) {
                    0 => "No error",
                    1 => "Missing OpenGL extension",
                    2 => "glewInit failed: no OpenGL version",
                    3 => "glewInit failed: unsupported OpenGL profile",
                    4 => "glewInit failed: feature not supported",
                    _ => "Unknown GLEW error",
                };
                self.write_static_string(symbol, mem, text)
            }
            // ----- errors / queries -----------------------------------------
            "glGetError" => Ok(u64::from(self.error_queue.pop_front().unwrap_or(0))),
            "glGetString" => self.gl_get_string(symbol, arg_enum(args, 0), mem),
            "glGetStringi" => self.gl_get_stringi(symbol, arg_enum(args, 0), arg(args, 1), mem),
            "glGetIntegerv" => self.gl_get_values(symbol, args, mem, ValueKind::Int),
            "glGetFloatv" => self.gl_get_values(symbol, args, mem, ValueKind::Float),
            "glGetDoublev" => self.gl_get_values(symbol, args, mem, ValueKind::Double),
            "glGetBooleanv" => self.gl_get_values(symbol, args, mem, ValueKind::Bool),
            "glIsEnabled" => self.gl_is_enabled(symbol, arg_enum(args, 0)),
            "glEnable" => self.gl_set_enabled(symbol, arg_enum(args, 0), true),
            "glDisable" => self.gl_set_enabled(symbol, arg_enum(args, 0), false),
            "glFlush" => {
                self.flush_count = self.flush_count.saturating_add(1);
                Ok(0)
            }
            "glFinish" => {
                self.flush_count = self.flush_count.saturating_add(1);
                self.finish_count = self.finish_count.saturating_add(1);
                Ok(0)
            }
            // ----- core state -------------------------------------------------
            "glViewport" => {
                let (x, y, w, h) = (
                    arg_i32(args, 0),
                    arg_i32(args, 1),
                    arg_i32(args, 2),
                    arg_i32(args, 3),
                );
                if w < 0 || h < 0 || w > 16_384 || h > 16_384 {
                    return Err(
                        self.invalid_value(symbol, format!("viewport {w}x{h} out of range"))
                    );
                }
                self.viewport = [x, y, w, h];
                Ok(0)
            }
            "glScissor" => {
                self.scissor = [
                    arg_i32(args, 0),
                    arg_i32(args, 1),
                    arg_i32(args, 2),
                    arg_i32(args, 3),
                ];
                Ok(0)
            }
            "glClearColor" => {
                self.clear_color = [
                    arg_f32(args, 0),
                    arg_f32(args, 1),
                    arg_f32(args, 2),
                    arg_f32(args, 3),
                ];
                Ok(0)
            }
            "glClearDepth" | "glClearDepthf" => {
                self.clear_depth = arg_f32(args, 0);
                Ok(0)
            }
            "glClearStencil" => {
                self.clear_stencil = arg_i32(args, 0);
                Ok(0)
            }
            "glClear" => self.gl_clear(symbol, arg_enum(args, 0)),
            "glDepthMask" => {
                self.depth_mask = arg(args, 0) != 0;
                Ok(0)
            }
            "glDepthFunc" => {
                let func = arg_enum(args, 0);
                if !(0x0200..=0x0207).contains(&func) {
                    return Err(self.invalid_enum(symbol, func, "depth func"));
                }
                self.depth_func = func;
                Ok(0)
            }
            "glColorMask" => {
                self.color_mask = [
                    arg(args, 0) != 0,
                    arg(args, 1) != 0,
                    arg(args, 2) != 0,
                    arg(args, 3) != 0,
                ];
                Ok(0)
            }
            "glDepthRange" | "glDepthRangef" => {
                let (near, far) = if symbol == "glDepthRange" {
                    (
                        f64::from_bits(arg(args, 0)) as f32,
                        f64::from_bits(arg(args, 1)) as f32,
                    )
                } else {
                    (arg_f32(args, 0), arg_f32(args, 1))
                };
                self.depth_range = (near.clamp(0.0, 1.0), far.clamp(0.0, 1.0));
                Ok(0)
            }
            "glBlendFunc" => {
                let (src, dst) = (arg_enum(args, 0), arg_enum(args, 1));
                self.validate_blend_factor(symbol, src)?;
                self.validate_blend_factor(symbol, dst)?;
                self.blend_src = src;
                self.blend_dst = dst;
                self.blend_src_alpha = src;
                self.blend_dst_alpha = dst;
                Ok(0)
            }
            "glBlendFuncSeparate" => {
                let (src_rgb, dst_rgb, src_a, dst_a) = (
                    arg_enum(args, 0),
                    arg_enum(args, 1),
                    arg_enum(args, 2),
                    arg_enum(args, 3),
                );
                for factor in [src_rgb, dst_rgb, src_a, dst_a] {
                    self.validate_blend_factor(symbol, factor)?;
                }
                self.blend_src = src_rgb;
                self.blend_dst = dst_rgb;
                self.blend_src_alpha = src_a;
                self.blend_dst_alpha = dst_a;
                Ok(0)
            }
            "glBlendEquation" => {
                let eq = arg_enum(args, 0);
                if !matches!(eq, 0x8006 | 0x8007 | 0x8008 | 0x800A | 0x800B) {
                    return Err(self.invalid_enum(symbol, eq, "blend equation"));
                }
                self.blend_equation_rgb = eq;
                self.blend_equation_alpha = eq;
                Ok(0)
            }
            "glBlendEquationSeparate" => {
                let (eq_rgb, eq_alpha) = (arg_enum(args, 0), arg_enum(args, 1));
                for eq in [eq_rgb, eq_alpha] {
                    if !matches!(eq, 0x8006 | 0x8007 | 0x8008 | 0x800A | 0x800B) {
                        return Err(self.invalid_enum(symbol, eq, "blend equation"));
                    }
                }
                self.blend_equation_rgb = eq_rgb;
                self.blend_equation_alpha = eq_alpha;
                Ok(0)
            }
            "glBlendColor" => {
                self.blend_color_const = [
                    arg_f32(args, 0).clamp(0.0, 1.0),
                    arg_f32(args, 1).clamp(0.0, 1.0),
                    arg_f32(args, 2).clamp(0.0, 1.0),
                    arg_f32(args, 3).clamp(0.0, 1.0),
                ];
                Ok(0)
            }
            "glStencilFunc" => {
                let (func, reference, mask) =
                    (arg_enum(args, 0), arg_i32(args, 1), arg_enum(args, 2));
                if !(0x0200..=0x0207).contains(&func) {
                    return Err(self.invalid_enum(symbol, func, "stencil func"));
                }
                self.stencil_func = func;
                self.stencil_ref = reference;
                self.stencil_value_mask = mask;
                Ok(0)
            }
            "glStencilFuncSeparate" => {
                let face = arg_enum(args, 0);
                let (func, reference, mask) =
                    (arg_enum(args, 1), arg_i32(args, 2), arg_enum(args, 3));
                if !(0x0200..=0x0207).contains(&func) {
                    return Err(self.invalid_enum(symbol, func, "stencil func"));
                }
                match face {
                    0x0404 => {
                        self.stencil_func = func;
                        self.stencil_ref = reference;
                        self.stencil_value_mask = mask;
                    }
                    0x0405 => {
                        self.stencil_back_func = func;
                        self.stencil_back_ref = reference;
                        self.stencil_back_value_mask = mask;
                    }
                    0x0408 => {
                        self.stencil_func = func;
                        self.stencil_ref = reference;
                        self.stencil_value_mask = mask;
                        self.stencil_back_func = func;
                        self.stencil_back_ref = reference;
                        self.stencil_back_value_mask = mask;
                    }
                    _ => return Err(self.invalid_enum(symbol, face, "stencil face")),
                }
                Ok(0)
            }
            "glStencilOp" => {
                let ops = [arg_enum(args, 0), arg_enum(args, 1), arg_enum(args, 2)];
                if ops.iter().any(|op| !is_stencil_op_token(*op)) {
                    return Err(self.invalid_enum(symbol, ops[0], "stencil op"));
                }
                self.stencil_op = ops;
                Ok(0)
            }
            "glStencilOpSeparate" => {
                let face = arg_enum(args, 0);
                let ops = [arg_enum(args, 1), arg_enum(args, 2), arg_enum(args, 3)];
                if ops.iter().any(|op| !is_stencil_op_token(*op)) {
                    return Err(self.invalid_enum(symbol, ops[0], "stencil op"));
                }
                match face {
                    0x0404 => self.stencil_op = ops,
                    0x0405 => self.stencil_back_op = ops,
                    0x0408 => {
                        self.stencil_op = ops;
                        self.stencil_back_op = ops;
                    }
                    _ => return Err(self.invalid_enum(symbol, face, "stencil face")),
                }
                Ok(0)
            }
            "glStencilMask" => {
                self.stencil_write_mask = arg_enum(args, 0);
                Ok(0)
            }
            "glStencilMaskSeparate" => {
                let (face, mask) = (arg_enum(args, 0), arg_enum(args, 1));
                match face {
                    0x0404 => self.stencil_write_mask = mask,
                    0x0405 => self.stencil_write_mask_back = mask,
                    0x0408 => {
                        self.stencil_write_mask = mask;
                        self.stencil_write_mask_back = mask;
                    }
                    _ => return Err(self.invalid_enum(symbol, face, "stencil face")),
                }
                Ok(0)
            }
            "glCullFace" => {
                let mode = arg_enum(args, 0);
                if !matches!(mode, 0x0404 | 0x0405 | 0x0408) {
                    return Err(self.invalid_enum(symbol, mode, "cull face"));
                }
                self.cull_face = mode;
                Ok(0)
            }
            "glFrontFace" => {
                let mode = arg_enum(args, 0);
                if !matches!(mode, 0x0900 | 0x0901) {
                    return Err(self.invalid_enum(symbol, mode, "front face"));
                }
                self.front_face = mode;
                Ok(0)
            }
            "glPolygonMode" => {
                let mode = arg_enum(args, 1);
                if !matches!(mode, 0x1B00 | 0x1B01 | 0x1B02) {
                    return Err(self.invalid_enum(symbol, mode, "polygon mode"));
                }
                self.polygon_mode = mode;
                Ok(0)
            }
            "glLineWidth" => {
                self.line_width = arg_f32(args, 0).max(0.0);
                Ok(0)
            }
            "glPointSize" => {
                self.point_size = arg_f32(args, 0).max(0.0);
                Ok(0)
            }
            "glHint" => {
                let (target, mode) = (arg_enum(args, 0), arg_enum(args, 1));
                let target_ok = matches!(
                    target,
                    0x0C70 | 0x0C72 | 0x0C80 | 0x0C54 | 0x0C50 | 0x84EF | 0x8192
                );
                let mode_ok = matches!(mode, GL_DONT_CARE_VALUE | 0x1101 | 0x1102);
                if !target_ok {
                    return Err(self.invalid_enum(symbol, target, "hint target"));
                }
                if !mode_ok {
                    return Err(self.invalid_enum(symbol, mode, "hint mode"));
                }
                Ok(0)
            }
            "glAlphaFunc" => {
                let func = arg_enum(args, 0);
                if !(0x0200..=0x0207).contains(&func) {
                    return Err(self.invalid_enum(symbol, func, "alpha func"));
                }
                self.alpha_func = func;
                self.alpha_ref = arg_f32(args, 1).clamp(0.0, 1.0);
                Ok(0)
            }
            "glLogicOp" => {
                let op = arg_enum(args, 0);
                if !(0x1500..=0x150F).contains(&op) {
                    return Err(self.invalid_enum(symbol, op, "logic op"));
                }
                self.logic_op = op;
                Ok(0)
            }
            "glEnablei" => {
                let (cap, index) = (arg_enum(args, 0), arg_enum(args, 1));
                if Self::cap_name(cap).is_none() {
                    return Err(self.invalid_enum(symbol, cap, "capability enum"));
                }
                self.indexed_caps.insert((cap, index), true);
                Ok(0)
            }
            "glDisablei" => {
                let (cap, index) = (arg_enum(args, 0), arg_enum(args, 1));
                if Self::cap_name(cap).is_none() {
                    return Err(self.invalid_enum(symbol, cap, "capability enum"));
                }
                self.indexed_caps.insert((cap, index), false);
                Ok(0)
            }
            "glIsEnabledi" => {
                let (cap, index) = (arg_enum(args, 0), arg_enum(args, 1));
                if Self::cap_name(cap).is_none() {
                    return Err(self.invalid_enum(symbol, cap, "capability enum"));
                }
                Ok(u64::from(
                    self.indexed_caps
                        .get(&(cap, index))
                        .copied()
                        .unwrap_or(false),
                ))
            }
            "glPixelStorei" => {
                let (pname, value) = (arg_enum(args, 0), arg_enum(args, 1));
                if !matches!(
                    pname,
                    GL_PACK_ALIGNMENT_PNAME | GL_UNPACK_ALIGNMENT_PNAME | 0x0D06 | 0x8212
                ) {
                    return Err(self.invalid_enum(symbol, pname, "pixel store pname"));
                }
                self.pixel_store.insert(pname, value);
                Ok(0)
            }
            "glReadPixels" => self.gl_read_pixels(symbol, args, mem),
            "glReadBuffer" | "glDrawBuffer" => {
                let mode = arg_enum(args, 0);
                if !matches!(
                    mode,
                    0x0400
                        | 0x0401
                        | 0x0402
                        | 0x0403
                        | 0x0405
                        | 0x0406
                        | 0x0407
                        | 0x0408
                        | 0x0409
                        | 0x040A
                        | 0x040B
                        | 0x0C00
                        | 0x0C01
                ) {
                    return Err(self.invalid_enum(symbol, mode, "buffer mode"));
                }
                Ok(0)
            }
            // ----- textures -------------------------------------------------------
            "glActiveTexture" => {
                let unit = arg_enum(args, 0);
                match unit.checked_sub(GL_TEXTURE0) {
                    Some(index) if index < MAX_TEXTURE_UNITS => {
                        self.active_texture_unit = index;
                        Ok(0)
                    }
                    _ => Err(self
                        .invalid_enum(symbol, unit, "texture unit")
                        .with_alternative(format!("{:#x} (GL_TEXTURE0)", GL_TEXTURE0))),
                }
            }
            "glClientActiveTexture" => {
                let unit = arg_enum(args, 0);
                if unit
                    .checked_sub(GL_TEXTURE0)
                    .is_none_or(|i| i >= MAX_TEXTURE_UNITS)
                {
                    return Err(self.invalid_enum(symbol, unit, "client texture unit"));
                }
                Ok(0)
            }
            "glBindTexture" => {
                let (target, name) = (arg_enum(args, 0), arg_enum(args, 1));
                if !matches!(target, GL_TEXTURE_1D | GL_TEXTURE_2D | 0x8515..=0x851A) {
                    return Err(self
                        .invalid_enum(symbol, target, "texture target")
                        .with_alternative("GL_TEXTURE_2D"));
                }
                if name != 0 {
                    // Shim (documented): binding an ungenerated name
                    // creates the texture record instead of faulting,
                    // which keeps Cocos2d-x's lazy texture path alive.
                    self.ensure_texture(name);
                }
                let unit = self.active_texture_unit;
                self.set_texture_binding(unit, target, name);
                Ok(0)
            }
            "glGenTextures" => self.gen_names(symbol, GenKind::Texture, args, mem),
            "glDeleteTextures" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if let Ok(bytes) = read_guest_bytes(
                    mem,
                    symbol,
                    ptr,
                    (count as usize).saturating_mul(4),
                    1 << 20,
                ) {
                    for id in decode_u32s(&bytes) {
                        if id != 0 {
                            self.textures.remove(&id);
                        }
                    }
                }
                Ok(0)
            }
            "glIsTexture" => Ok(u64::from(self.textures.contains_key(&arg_enum(args, 0)))),
            "glTexImage2D" => self.gl_tex_image_2d(symbol, args, mem),
            "glTexImage1D" => self.gl_tex_image_1d(symbol, args, mem),
            "glTexSubImage2D" => self.gl_tex_sub_image_2d(symbol, args, mem),
            "glTexParameteri" | "glTexParameteriv" | "glTexParameterf" => {
                let (target, pname, value) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                if !matches!(target, GL_TEXTURE_1D | GL_TEXTURE_2D) {
                    return Err(self.invalid_enum(symbol, target, "texture target"));
                }
                let name = self.bound_texture(target);
                self.ensure_texture(name).params.insert(pname, value as u32);
                Ok(0)
            }
            "glGetTexParameteriv" => {
                let ptr = arg(args, 2);
                let value = self
                    .textures
                    .get(&self.bound_texture(arg_enum(args, 0)))
                    .and_then(|t| t.params.get(&arg_enum(args, 1)))
                    .copied()
                    .unwrap_or(0);
                self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
                Ok(0)
            }
            "glGenerateMipmap" => {
                let target = arg_enum(args, 0);
                if !matches!(target, GL_TEXTURE_1D | GL_TEXTURE_2D) {
                    return Err(self.invalid_enum(symbol, target, "mipmap target"));
                }
                // Shim: the CPU rasteriser samples level 0 only.
                Ok(0)
            }
            "glGenSamplers" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if count > 65_536 {
                    return Err(self.invalid_value(
                        symbol,
                        format!("sampler count {count} exceeds the 65536 cap"),
                    ));
                }
                let mut ids: Vec<u32> = Vec::new();
                for _ in 0..count {
                    let id = self.next_sampler;
                    self.next_sampler = self.next_sampler.saturating_add(1).max(1);
                    self.samplers.insert(id, GlSampler::default());
                    ids.push(id);
                }
                if ptr != 0 {
                    let mut bytes = Vec::with_capacity(ids.len() * 4);
                    for id in &ids {
                        bytes.extend_from_slice(&id.to_le_bytes());
                    }
                    self.write_out(symbol, mem, ptr, bytes)?;
                }
                Ok(u64::from(ids.first().copied().unwrap_or(0)))
            }
            "glBindSampler" => {
                let (unit, sampler) = (arg_enum(args, 0), arg_enum(args, 1));
                if unit >= MAX_TEXTURE_UNITS {
                    return Err(
                        self.invalid_value(symbol, format!("texture unit {unit} out of range"))
                    );
                }
                if sampler != 0 && !self.samplers.contains_key(&sampler) {
                    return Err(
                        self.invalid_operation(symbol, format!("sampler {sampler} does not exist"))
                    );
                }
                self.sampler_units[unit as usize] = sampler;
                Ok(0)
            }
            "glDeleteSamplers" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if let Ok(bytes) = read_guest_bytes(
                    mem,
                    symbol,
                    ptr,
                    (count as usize).saturating_mul(4),
                    1 << 20,
                ) {
                    for id in decode_u32s(&bytes) {
                        self.samplers.remove(&id);
                        for bound in self.sampler_units.iter_mut() {
                            if *bound == id {
                                *bound = 0;
                            }
                        }
                    }
                }
                Ok(0)
            }
            "glIsSampler" => Ok(u64::from(self.samplers.contains_key(&arg_enum(args, 0)))),
            "glSamplerParameteri" => {
                let (sampler, pname, value) =
                    (arg_enum(args, 0), arg_enum(args, 1), arg_i32(args, 2));
                match self.samplers.get_mut(&sampler) {
                    Some(record) => {
                        record.params_i.insert(pname, value);
                        Ok(0)
                    }
                    None => {
                        Err(self
                            .invalid_operation(symbol, format!("sampler {sampler} does not exist")))
                    }
                }
            }
            "glSamplerParameteriv" => {
                let (sampler, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                let bytes = read_guest_bytes(mem, symbol, ptr, 4, 4)?;
                let value = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                match self.samplers.get_mut(&sampler) {
                    Some(record) => {
                        record.params_i.insert(pname, value);
                        Ok(0)
                    }
                    None => {
                        Err(self
                            .invalid_operation(symbol, format!("sampler {sampler} does not exist")))
                    }
                }
            }
            "glSamplerParameterf" => {
                let (sampler, pname) = (arg_enum(args, 0), arg_enum(args, 1));
                match self.samplers.get_mut(&sampler) {
                    Some(record) => {
                        record.params_f.insert(pname, arg_f32(args, 2));
                        Ok(0)
                    }
                    None => {
                        Err(self
                            .invalid_operation(symbol, format!("sampler {sampler} does not exist")))
                    }
                }
            }
            "glSamplerParameterfv" => {
                let (sampler, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                let bytes = read_guest_bytes(mem, symbol, ptr, 4, 4)?;
                let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                match self.samplers.get_mut(&sampler) {
                    Some(record) => {
                        record.params_f.insert(pname, value);
                        Ok(0)
                    }
                    None => {
                        Err(self
                            .invalid_operation(symbol, format!("sampler {sampler} does not exist")))
                    }
                }
            }
            "glGetSamplerParameteriv" => {
                let (sampler, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                let record = self.samplers.get(&sampler).ok_or_else(|| {
                    self.invalid_operation(symbol, format!("sampler {sampler} does not exist"))
                })?;
                let value = record
                    .params_i
                    .get(&pname)
                    .copied()
                    .unwrap_or_else(|| sampler_param_default_i(pname));
                self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
                Ok(0)
            }
            "glGetSamplerParameterfv" => {
                let (sampler, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                let record = self.samplers.get(&sampler).ok_or_else(|| {
                    self.invalid_operation(symbol, format!("sampler {sampler} does not exist"))
                })?;
                let value = record.params_f.get(&pname).copied().unwrap_or(0.0);
                self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
                Ok(0)
            }
            // ----- buffers / VAOs ----------------------------------------------------
            "glBindBuffer" => {
                let (target, name) = (arg_enum(args, 0), arg_enum(args, 1));
                if !matches!(
                    target,
                    GL_ARRAY_BUFFER
                        | GL_ELEMENT_ARRAY_BUFFER
                        | GL_COPY_READ_BUFFER
                        | GL_COPY_WRITE_BUFFER
                        | GL_UNIFORM_BUFFER
                        | 0x88EB // GL_PIXEL_PACK_BUFFER
                        | 0x88EC // GL_PIXEL_UNPACK_BUFFER
                        | 0x8C8E // GL_TRANSFORM_FEEDBACK_BUFFER
                        | 0x92C0 // GL_ATOMIC_COUNTER_BUFFER
                        | 0x90EE // GL_DISPATCH_INDIRECT_BUFFER
                        | 0x8F3F // GL_DRAW_INDIRECT_BUFFER
                        | 0x90D2 // GL_SHADER_STORAGE_BUFFER
                        | 0x8C2A // GL_TEXTURE_BUFFER
                ) {
                    return Err(self
                        .invalid_enum(symbol, target, "buffer target")
                        .with_alternative("GL_ARRAY_BUFFER"));
                }
                if name != 0 {
                    self.buffers.entry(name).or_default();
                }
                if target == GL_ELEMENT_ARRAY_BUFFER {
                    // Element bindings are VAO state, not context state.
                    self.current_vao().element_buffer = name;
                } else {
                    self.bound_buffers.insert(target, name);
                }
                Ok(0)
            }
            "glBufferData" => self.gl_buffer_data(symbol, args, mem),
            "glBufferSubData" => self.gl_buffer_sub_data(symbol, args, mem),
            "glCopyBufferSubData" => self.gl_copy_buffer_sub_data(symbol, args),
            "glGetBufferSubData" => {
                let (target, offset, size, ptr) = (
                    arg_enum(args, 0),
                    arg(args, 1) as usize,
                    arg(args, 2) as usize,
                    arg(args, 3),
                );
                let buffer = self.bound_buffer(target);
                let Some(record) = self.buffers.get(&buffer) else {
                    return Err(self.invalid_operation(symbol, "no buffer bound to target"));
                };
                let end = offset.checked_add(size).unwrap_or(usize::MAX);
                let Some(slice) = record.data.get(offset..end) else {
                    return Err(self.invalid_value(symbol, "sub-data range outside the buffer"));
                };
                let slice = slice.to_vec();
                self.write_out(symbol, mem, ptr, slice)?;
                Ok(0)
            }
            "glBufferStorage" => self.gl_buffer_storage(symbol, args, mem),
            "glBindBufferBase" => {
                let (target, index, buffer) =
                    (arg_enum(args, 0), arg_enum(args, 1), arg_enum(args, 2));
                if !is_buffer_target_token(target) {
                    return Err(self.invalid_enum(symbol, target, "buffer target"));
                }
                if index >= 1024 {
                    return Err(self.invalid_value(symbol, "buffer binding index out of range"));
                }
                if buffer != 0 {
                    self.buffers.entry(buffer).or_default();
                }
                self.indexed_buffers.insert((target, index), (buffer, 0, 0));
                Ok(0)
            }
            "glBindBufferRange" => {
                let (target, index, offset, size, buffer) = (
                    arg_enum(args, 0),
                    arg_enum(args, 1),
                    arg(args, 2),
                    arg(args, 3),
                    arg_enum(args, 4),
                );
                if !is_buffer_target_token(target) {
                    return Err(self.invalid_enum(symbol, target, "buffer target"));
                }
                if index >= 1024 {
                    return Err(self.invalid_value(symbol, "buffer binding index out of range"));
                }
                if buffer == 0 {
                    self.indexed_buffers.remove(&(target, index));
                    return Ok(0);
                }
                let len = self.buffers.get(&buffer).map_or(0, |b| b.data.len() as u64);
                if size != 0 && offset.saturating_add(size) > len {
                    return Err(self.invalid_value(
                        symbol,
                        format!(
                            "buffer range [{offset}, {}) exceeds buffer {buffer} size {len}",
                            offset + size
                        ),
                    ));
                }
                self.indexed_buffers
                    .insert((target, index), (buffer, offset, size));
                Ok(0)
            }
            "glGetBufferParameteriv" => {
                let (target, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                let buffer = self.bound_buffer(target);
                let Some(record) = self.buffers.get(&buffer) else {
                    return Err(self.invalid_operation(symbol, "no buffer bound to target"));
                };
                let value: i32 = match pname {
                    0x8764 => record.data.len() as i32, // GL_BUFFER_SIZE
                    0x8765 => record.usage as i32,      // GL_BUFFER_USAGE
                    0x88BB => match record.mapped {
                        Some((_, _, flags, _)) => {
                            if flags & 0x01 != 0 && flags & 0x02 != 0 {
                                0x88BA // GL_READ_WRITE
                            } else if flags & 0x02 != 0 {
                                0x88B9 // GL_WRITE_ONLY
                            } else {
                                0x88B8 // GL_READ_ONLY
                            }
                        }
                        None => 0x88BA,
                    },
                    0x911F => record.mapped.map_or(0, |m| m.2 as i32), // GL_BUFFER_ACCESS_FLAGS
                    0x88BC => i32::from(record.mapped.is_some()),      // GL_BUFFER_MAPPED
                    0x8A11 => record.mapped.map_or(0, |m| m.0 as i32), // GL_BUFFER_MAPPED_OFFSET
                    _ => return Err(self.invalid_enum(symbol, pname, "buffer parameter")),
                };
                self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
                Ok(0)
            }
            "glMapBuffer" => {
                let target = arg_enum(args, 0);
                let access = arg_enum(args, 1);
                let flags = match access {
                    0x88B8 => 0x0001,
                    0x88B9 => 0x0002,
                    0x88BA => 0x0003,
                    _ => return Err(self.invalid_enum(symbol, access, "map access")),
                };
                let len = self.bound_buffer(target);
                let length = self.buffers.get(&len).map_or(0, |b| b.data.len() as u64);
                self.gl_map_range(symbol, target, 0, length, flags, mem)
            }
            "glMapBufferRange" => self.gl_map_range(
                symbol,
                arg_enum(args, 0),
                arg(args, 1),
                arg(args, 2),
                arg_enum(args, 3),
                mem,
            ),
            "glFlushMappedBufferRange" => {
                let (target, offset, length) = (arg_enum(args, 0), arg(args, 1), arg(args, 2));
                self.gl_flush_mapped(symbol, target, offset, length, mem)
            }
            "glUnmapBuffer" => self.gl_unmap_buffer(symbol, arg_enum(args, 0), mem),
            "glGenBuffers" => self.gen_names(symbol, GenKind::Buffer, args, mem),
            "glDeleteBuffers" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if let Ok(bytes) = read_guest_bytes(
                    mem,
                    symbol,
                    ptr,
                    (count as usize).saturating_mul(4),
                    1 << 20,
                ) {
                    for id in decode_u32s(&bytes) {
                        self.buffers.remove(&id);
                        self.bound_buffers.retain(|_, bound| *bound != id);
                        for vao in self.vertex_arrays.values_mut() {
                            if vao.element_buffer == id {
                                vao.element_buffer = 0;
                            }
                            vao.vertex_buffers.retain(|_, b| b.buffer != id);
                        }
                        self.indexed_buffers.retain(|_, v| v.0 != id);
                    }
                }
                Ok(0)
            }
            "glIsBuffer" => Ok(u64::from(self.buffers.contains_key(&arg_enum(args, 0)))),
            "glGenVertexArrays" => self.gen_names(symbol, GenKind::VertexArray, args, mem),
            "glBindVertexArray" => {
                let name = arg_enum(args, 0);
                self.current_vertex_array = name;
                self.vertex_arrays.entry(name).or_default();
                Ok(0)
            }
            "glDeleteVertexArrays" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if let Ok(bytes) = read_guest_bytes(
                    mem,
                    symbol,
                    ptr,
                    (count as usize).saturating_mul(4),
                    1 << 20,
                ) {
                    for id in decode_u32s(&bytes) {
                        self.vertex_arrays.remove(&id);
                    }
                }
                if !self.vertex_arrays.contains_key(&self.current_vertex_array) {
                    self.current_vertex_array = 0;
                    self.vertex_arrays.entry(0).or_default();
                }
                Ok(0)
            }
            "glIsVertexArray" => Ok(u64::from(
                self.vertex_arrays.contains_key(&arg_enum(args, 0)),
            )),
            "glEnableVertexAttribArray" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self
                        .invalid_value(
                            symbol,
                            format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                        )
                        .with_enum(index)
                        .with_alternative("glGetIntegerv(GL_MAX_VERTEX_ATTRIBS)"));
                }
                self.current_vao().attribs.entry(index).or_default().enabled = true;
                Ok(0)
            }
            "glDisableVertexAttribArray" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                self.current_vao().attribs.entry(index).or_default().enabled = false;
                Ok(0)
            }
            "glVertexAttribPointer" => self.gl_vertex_attrib_pointer(symbol, args, false),
            "glVertexAttribIPointer" => self.gl_vertex_attrib_pointer(symbol, args, true),
            "glVertexAttribDivisor" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                self.current_vao().attribs.entry(index).or_default().divisor = arg_enum(args, 1);
                Ok(0)
            }
            "glVertexAttrib1f" | "glVertexAttrib2f" | "glVertexAttrib3f" | "glVertexAttrib4f" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                let count = symbol
                    .strip_prefix("glVertexAttrib")
                    .and_then(|s| s.strip_suffix('f'))
                    .and_then(|d| d.parse::<usize>().ok())
                    .unwrap_or(4)
                    .min(4);
                let mut value = [0.0f32, 0.0, 0.0, 1.0];
                for (slot, i) in value.iter_mut().zip(1..=count) {
                    *slot = arg_f32(args, i);
                }
                self.current_vao().attribs.entry(index).or_default().generic = value;
                Ok(0)
            }
            "glVertexAttrib1fv" | "glVertexAttrib2fv" | "glVertexAttrib3fv"
            | "glVertexAttrib4fv" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                let count = symbol
                    .strip_prefix("glVertexAttrib")
                    .and_then(|s| s.strip_suffix("fv"))
                    .and_then(|d| d.parse::<usize>().ok())
                    .unwrap_or(4)
                    .min(4);
                let bytes = read_guest_bytes(mem, symbol, arg(args, 1), count * 4, 16)?;
                let mut value = [0.0f32, 0.0, 0.0, 1.0];
                for (slot, chunk) in value.iter_mut().zip(bytes.chunks_exact(4)) {
                    *slot = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                }
                self.current_vao().attribs.entry(index).or_default().generic = value;
                Ok(0)
            }
            "glVertexAttribFormat" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                let size = arg_i32(args, 1);
                let gl_type = arg_enum(args, 2);
                if !(1..=4).contains(&size) {
                    return Err(
                        self.invalid_value(symbol, format!("attrib size {size} outside 1..=4"))
                    );
                }
                if component_size(gl_type) == 0 {
                    return Err(self.invalid_enum(symbol, gl_type, "attrib type"));
                }
                if is_packed_attrib_type(gl_type) && size != 4 {
                    return Err(self.invalid_value(symbol, "packed attrib type requires size 4"));
                }
                let attrib = self.current_vao().attribs.entry(index).or_default();
                attrib.size = size;
                attrib.gl_type = gl_type;
                attrib.normalized = arg(args, 3) != 0;
                attrib.integer = false;
                attrib.relative_offset = arg(args, 4);
                Ok(0)
            }
            "glVertexAttribIFormat" => {
                let index = arg_enum(args, 0);
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                let size = arg_i32(args, 1);
                let gl_type = arg_enum(args, 2);
                if !(1..=4).contains(&size) {
                    return Err(
                        self.invalid_value(symbol, format!("attrib size {size} outside 1..=4"))
                    );
                }
                if component_size(gl_type) == 0 {
                    return Err(self.invalid_enum(symbol, gl_type, "attrib type"));
                }
                let attrib = self.current_vao().attribs.entry(index).or_default();
                attrib.size = size;
                attrib.gl_type = gl_type;
                attrib.normalized = false;
                attrib.integer = true;
                attrib.relative_offset = arg(args, 3);
                Ok(0)
            }
            "glVertexAttribBinding" => {
                let (index, binding) = (arg_enum(args, 0), arg_enum(args, 1));
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                if binding >= 16 {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib binding {binding} exceeds the 16 cap"),
                    ));
                }
                self.current_vao().attribs.entry(index).or_default().binding = Some(binding);
                Ok(0)
            }
            "glBindVertexBuffer" => {
                let (binding, buffer, offset, stride) = (
                    arg_enum(args, 0),
                    arg_enum(args, 1),
                    arg(args, 2),
                    arg_enum(args, 3),
                );
                if binding >= 16 {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib binding {binding} exceeds the 16 cap"),
                    ));
                }
                if buffer != 0 {
                    self.buffers.entry(buffer).or_default();
                }
                self.current_vao().vertex_buffers.insert(
                    binding,
                    GlVertexBufferBinding {
                        buffer,
                        offset,
                        stride,
                    },
                );
                Ok(0)
            }
            "glGetVertexAttribiv" => {
                let (index, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                let vao = self.vertex_arrays.get(&self.current_vertex_array);
                let attrib = vao.and_then(|v| v.attribs.get(&index));
                let value: i32 = match pname {
                    0x8622 => i32::from(attrib.is_some_and(|a| a.enabled)),
                    0x8623 => attrib.map_or(4, |a| a.size),
                    0x8624 => attrib.map_or(GL_FLOAT as i32, |a| a.gl_type as i32),
                    0x8625 => i32::from(attrib.is_some_and(|a| a.normalized)),
                    0x8626 => attrib.map_or(0, |a| a.stride as i32),
                    0x8627 => match attrib {
                        Some(a) => match a.binding {
                            Some(b) => vao
                                .and_then(|v| v.vertex_buffers.get(&b))
                                .map_or(0, |r| r.buffer as i32),
                            None => a.buffer as i32,
                        },
                        None => 0,
                    },
                    0x8628 => i32::from(attrib.is_some_and(|a| a.integer)),
                    0x862A => attrib.map_or(0, |a| a.divisor as i32),
                    _ => return Err(self.invalid_enum(symbol, pname, "vertex attrib pname")),
                };
                self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
                Ok(0)
            }
            "glBindAttribLocation" => {
                let (program, name_ptr, index) =
                    (arg_enum(args, 0), arg(args, 1), arg_enum(args, 2));
                if index >= MAX_ATTRIBS {
                    return Err(self.invalid_value(
                        symbol,
                        format!("attrib location {index} exceeds the {MAX_ATTRIBS} cap"),
                    ));
                }
                if self.has_guest_memory {
                    let name = read_guest_cstring(mem, symbol, name_ptr, MAX_GL_NAME_LEN)?;
                    self.attrib_locations.insert(name.clone(), index);
                    if let Some(record) = self.programs.get_mut(&program) {
                        record.attribs.insert(name, index as i32);
                    }
                }
                Ok(0)
            }
            "glGetAttribLocation" => {
                let program = arg_enum(args, 0);
                let name_ptr = arg(args, 1);
                if !self.has_guest_memory {
                    return Ok(u64::MAX); // -1 without guest memory to read the name from
                }
                let name = read_guest_cstring(mem, symbol, name_ptr, MAX_GL_NAME_LEN)?;
                if let Some(record) = self.programs.get(&program) {
                    if let Some(location) = record.attribs.get(&name) {
                        return Ok(u64::from((*location as u32) & 0xFFFF));
                    }
                }
                match self.attrib_locations.get(&name) {
                    Some(location) => Ok(u64::from((*location as u32) & 0xFFFF)),
                    None => Ok(u64::MAX), // -1
                }
            }
            // ----- shaders / programs -------------------------------------------------
            "glCreateShader" => {
                let gl_type = arg_enum(args, 0);
                if !matches!(gl_type, GL_VERTEX_SHADER | GL_FRAGMENT_SHADER) {
                    return Err(self
                        .invalid_enum(symbol, gl_type, "shader type")
                        .with_alternative("GL_VERTEX_SHADER or GL_FRAGMENT_SHADER"));
                }
                let id = self.next_shader;
                self.next_shader = self.next_shader.saturating_add(1);
                self.shaders.insert(
                    id,
                    GlShader {
                        gl_type,
                        ..GlShader::default()
                    },
                );
                Ok(u64::from(id))
            }
            "glShaderSource" => self.gl_shader_source(symbol, args, mem),
            "glCompileShader" => self.gl_compile_shader(symbol, args),
            "glGetShaderiv" => self.gl_get_shader_iv(symbol, args, mem),
            "glGetShaderInfoLog" => self.gl_get_info_log(symbol, args, mem, true),
            "glDeleteShader" => {
                self.shaders.remove(&arg_enum(args, 0));
                Ok(0)
            }
            "glIsShader" => Ok(u64::from(self.shaders.contains_key(&arg_enum(args, 0)))),
            "glCreateProgram" => {
                let id = self.next_program;
                self.next_program = self.next_program.saturating_add(1);
                self.programs.entry(id).or_default();
                Ok(u64::from(id))
            }
            "glAttachShader" => {
                let (program, shader) = (arg_enum(args, 0), arg_enum(args, 1));
                if !self.shaders.contains_key(&shader) {
                    return Err(
                        self.invalid_operation(symbol, format!("shader {shader} does not exist"))
                    );
                }
                let record = self.programs.entry(program).or_default();
                if !record.shaders.contains(&shader) {
                    record.shaders.push(shader);
                }
                Ok(0)
            }
            "glDetachShader" => {
                let (program, shader) = (arg_enum(args, 0), arg_enum(args, 1));
                if let Some(record) = self.programs.get_mut(&program) {
                    record.shaders.retain(|s| *s != shader);
                }
                Ok(0)
            }
            "glLinkProgram" => self.gl_link_program(symbol, args),
            "glValidateProgram" => Ok(0),
            "glUseProgram" => {
                let program = arg_enum(args, 0);
                if program != 0 && !self.programs.contains_key(&program) {
                    return Err(self
                        .invalid_operation(symbol, format!("program {program} does not exist"))
                        .with_alternative("glCreateProgram"));
                }
                if program != 0 && !self.programs.get(&program).is_some_and(|p| p.linked) {
                    // Shim (documented): Cocos sets uniforms right after
                    // linking; an unlinked-but-created program still
                    // tracks uniform state so the render path proceeds.
                    self.trace_entry(symbol, "program not linked; shimmed");
                }
                self.current_program = program;
                Ok(0)
            }
            "glGetProgramiv" => self.gl_get_program_iv(symbol, args, mem),
            "glGetProgramInfoLog" => self.gl_get_info_log(symbol, args, mem, false),
            "glDeleteProgram" => {
                let program = arg_enum(args, 0);
                self.programs.remove(&program);
                if self.current_program == program {
                    self.current_program = 0;
                }
                Ok(0)
            }
            "glIsProgram" => Ok(u64::from(self.programs.contains_key(&arg_enum(args, 0)))),
            "glGetUniformLocation" => self.gl_get_uniform_location(symbol, args, mem),
            "glGetActiveUniform" => self.gl_get_active(symbol, args, mem, true),
            "glGetActiveAttrib" => self.gl_get_active(symbol, args, mem, false),
            // ----- framebuffers --------------------------------------------------------
            "glGenFramebuffers" => {
                self.gen_names(symbol, GenKind::ShaderlessFramebuffer, args, mem)
            }
            "glBindFramebuffer" => {
                let (target, name) = (arg_enum(args, 0), arg_enum(args, 1));
                if !matches!(target, GL_FRAMEBUFFER | 0x8CA8 | 0x8CA9) {
                    return Err(self.invalid_enum(symbol, target, "framebuffer target"));
                }
                if name != 0 {
                    self.framebuffers.insert(name);
                }
                self.current_framebuffer = name;
                Ok(0)
            }
            "glDeleteFramebuffers" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if let Ok(bytes) = read_guest_bytes(
                    mem,
                    symbol,
                    ptr,
                    (count as usize).saturating_mul(4),
                    1 << 20,
                ) {
                    for id in decode_u32s(&bytes) {
                        self.framebuffers.remove(&id);
                        self.fbo_rb_attachments.remove(&id);
                        self.fbo_tex_attachments.remove(&id);
                        if self.current_framebuffer == id {
                            self.current_framebuffer = 0;
                        }
                    }
                }
                Ok(0)
            }
            "glIsFramebuffer" => Ok(u64::from(
                arg_enum(args, 0) == 0 || self.framebuffers.contains(&arg_enum(args, 0)),
            )),
            "glCheckFramebufferStatus" => {
                let target = arg_enum(args, 0);
                if !matches!(target, GL_FRAMEBUFFER | 0x8CA8 | 0x8CA9) {
                    return Err(self.invalid_enum(symbol, target, "framebuffer target"));
                }
                Ok(u64::from(self.framebuffer_status()))
            }
            "glFramebufferTexture2D" => {
                let (target, attachment, _tex_target, texture) = (
                    arg_enum(args, 0),
                    arg_enum(args, 1),
                    arg_enum(args, 2),
                    arg_enum(args, 3),
                );
                if !matches!(target, GL_FRAMEBUFFER | 0x8CA8 | 0x8CA9) {
                    return Err(self.invalid_enum(symbol, target, "framebuffer target"));
                }
                if !is_attachment_token(attachment) {
                    return Err(self.invalid_enum(symbol, attachment, "framebuffer attachment"));
                }
                if self.current_framebuffer == 0 {
                    return Err(self.invalid_operation(
                        symbol,
                        "glFramebufferTexture2D on the default framebuffer",
                    ));
                }
                let fbo = self.current_framebuffer;
                if texture == 0 {
                    self.fbo_tex_attachments
                        .entry(fbo)
                        .or_default()
                        .remove(&attachment);
                } else {
                    self.textures.entry(texture).or_default();
                    self.fbo_tex_attachments
                        .entry(fbo)
                        .or_default()
                        .insert(attachment, texture);
                }
                Ok(0)
            }
            "glFramebufferRenderbuffer" => {
                let (target, attachment, rb_target, renderbuffer) = (
                    arg_enum(args, 0),
                    arg_enum(args, 1),
                    arg_enum(args, 2),
                    arg_enum(args, 3),
                );
                if !matches!(target, GL_FRAMEBUFFER | 0x8CA8 | 0x8CA9) {
                    return Err(self.invalid_enum(symbol, target, "framebuffer target"));
                }
                if rb_target != GL_RENDERBUFFER {
                    return Err(self.invalid_enum(symbol, rb_target, "renderbuffer target"));
                }
                if !is_attachment_token(attachment) {
                    return Err(self.invalid_enum(symbol, attachment, "framebuffer attachment"));
                }
                if self.current_framebuffer == 0 {
                    return Err(self.invalid_operation(
                        symbol,
                        "glFramebufferRenderbuffer on the default framebuffer",
                    ));
                }
                if renderbuffer != 0 && !self.renderbuffers.contains(&renderbuffer) {
                    return Err(self.invalid_operation(
                        symbol,
                        format!("renderbuffer {renderbuffer} does not exist"),
                    ));
                }
                let fbo = self.current_framebuffer;
                if renderbuffer == 0 {
                    self.fbo_rb_attachments
                        .entry(fbo)
                        .or_default()
                        .remove(&attachment);
                } else {
                    self.fbo_rb_attachments
                        .entry(fbo)
                        .or_default()
                        .insert(attachment, renderbuffer);
                }
                Ok(0)
            }
            "glGenRenderbuffers" => self.gen_names(symbol, GenKind::Renderbuffer, args, mem),
            "glBindRenderbuffer" => {
                self.bound_renderbuffer = arg_enum(args, 1);
                if self.bound_renderbuffer != 0 {
                    self.renderbuffers.insert(self.bound_renderbuffer);
                }
                Ok(0)
            }
            "glDeleteRenderbuffers" => {
                let (count, ptr) = (arg(args, 0), arg(args, 1));
                if let Ok(bytes) = read_guest_bytes(
                    mem,
                    symbol,
                    ptr,
                    (count as usize).saturating_mul(4),
                    1 << 20,
                ) {
                    for id in decode_u32s(&bytes) {
                        self.renderbuffers.remove(&id);
                        self.renderbuffer_info.remove(&id);
                        if self.bound_renderbuffer == id {
                            self.bound_renderbuffer = 0;
                        }
                    }
                }
                Ok(0)
            }
            "glRenderbufferStorage" => {
                let (target, format, width, height) = (
                    arg_enum(args, 0),
                    arg_enum(args, 1),
                    arg_i32(args, 2),
                    arg_i32(args, 3),
                );
                if target != GL_RENDERBUFFER {
                    return Err(self.invalid_enum(symbol, target, "renderbuffer target"));
                }
                if width < 0 || height < 0 {
                    return Err(self.invalid_value(symbol, "renderbuffer size out of range"));
                }
                if self.bound_renderbuffer == 0 {
                    return Err(self.invalid_operation(symbol, "no renderbuffer bound"));
                }
                let id = self.bound_renderbuffer;
                self.renderbuffer_info
                    .insert(id, (format, width, height, 0));
                Ok(0)
            }
            "glRenderbufferStorageMultisample" => {
                let (target, samples, format, width, height) = (
                    arg_enum(args, 0),
                    arg_i32(args, 1),
                    arg_enum(args, 2),
                    arg_i32(args, 3),
                    arg_i32(args, 4),
                );
                if target != GL_RENDERBUFFER {
                    return Err(self.invalid_enum(symbol, target, "renderbuffer target"));
                }
                if samples < 0 || width < 0 || height < 0 {
                    return Err(
                        self.invalid_value(symbol, "renderbuffer samples/size out of range")
                    );
                }
                if self.bound_renderbuffer == 0 {
                    return Err(self.invalid_operation(symbol, "no renderbuffer bound"));
                }
                if samples > 0 {
                    self.record_diag_for(symbol, "glRenderbufferStorageMultisample: sample count recorded; the CPU framebuffer is single-sampled (status reports multisample mismatches, resolves are exact copies)");
                }
                let id = self.bound_renderbuffer;
                self.renderbuffer_info
                    .insert(id, (format, width, height, samples));
                Ok(0)
            }
            "glIsRenderbuffer" => Ok(u64::from(self.renderbuffers.contains(&arg_enum(args, 0)))),
            "glBlitFramebuffer" => Ok(0), // same CPU target: no-op by construction
            // ----- drawing --------------------------------------------------------------
            "glDrawElements" => self.gl_draw_elements(symbol, args, mem),
            "glDrawElementsInstanced" => {
                // (mode, count, type, indices, instancecount): per-instance
                // attrib data is rejected in check_drawable_attribs; with
                // plain per-vertex attribs every instance rasterises
                // identically, so one pass is exact. Zero instances draw
                // nothing.
                if arg_i32(args, 4) <= 0 {
                    return Ok(0);
                }
                self.gl_draw_elements(symbol, args, mem)
            }
            "glDrawElementsBaseVertex" => self.gl_draw_elements_base_vertex(symbol, args, mem),
            "glDrawArrays" => self.gl_draw_arrays(symbol, args),
            "glDrawArraysInstanced" => {
                if arg_i32(args, 3) <= 0 {
                    return Ok(0);
                }
                self.gl_draw_arrays(symbol, args)
            }
            "glDrawRangeElements" => self.gl_draw_range_elements(symbol, args, mem),
            // ----- uniforms (Cocos render path) -------------------------------------------
            _ if symbol.starts_with("glUniform") => self.gl_uniform(symbol, args, mem),
            _ => Err(self
                .invalid_operation(symbol, "symbol recognised but no handler is registered")
                .with_alternative(nearest_supported_symbol(symbol).unwrap_or("glGetError"))),
        }
    }

    fn validate_blend_factor(
        &self,
        symbol: &str,
        factor: u32,
    ) -> std::result::Result<(), StructuredDiagnostic> {
        const FACTORS: &[u32] = &[
            0x0000, // ZERO
            0x0001, // ONE
            0x0300, // SRC_COLOR
            0x0301, // ONE_MINUS_SRC_COLOR
            0x0302, // SRC_ALPHA
            0x0303, // ONE_MINUS_SRC_ALPHA
            0x0304, // DST_ALPHA
            0x0305, // ONE_MINUS_DST_ALPHA
            0x0306, // DST_COLOR
            0x0307, // ONE_MINUS_DST_COLOR
            0x0308, // SRC_ALPHA_SATURATE
            0x8001, // CONSTANT_COLOR
            0x8002, // ONE_MINUS_CONSTANT_COLOR
            0x8003, // CONSTANT_ALPHA
            0x8004, // ONE_MINUS_CONSTANT_ALPHA
        ];
        if FACTORS.contains(&factor) {
            Ok(())
        } else {
            Err(self
                .invalid_enum(symbol, factor, "blend factor")
                .with_alternative("GL_SRC_ALPHA / GL_ONE_MINUS_SRC_ALPHA"))
        }
    }

    fn cap_name(cap: u32) -> Option<&'static str> {
        Some(match cap {
            GL_BLEND => "GL_BLEND",
            GL_DEPTH_TEST => "GL_DEPTH_TEST",
            GL_SCISSOR_TEST => "GL_SCISSOR_TEST",
            GL_CULL_FACE => "GL_CULL_FACE",
            GL_STENCIL_TEST => "GL_STENCIL_TEST",
            0x0DE1 => "GL_TEXTURE_2D",
            0x0DE0 => "GL_TEXTURE_1D",
            0x806F => "GL_TEXTURE_3D",
            0x0BD0 => "GL_DITHER",
            0x0BC0 => "GL_ALPHA_TEST",
            0x809D => "GL_MULTISAMPLE",
            0x809E => "GL_SAMPLE_ALPHA_TO_COVERAGE",
            0x80A0 => "GL_SAMPLE_COVERAGE",
            0x8DB9 => "GL_FRAMEBUFFER_SRGB",
            0x0B10 => "GL_POINT_SMOOTH",
            0x0B20 => "GL_LINE_SMOOTH",
            0x0B41 => "GL_POLYGON_SMOOTH",
            0x8037 => "GL_POLYGON_OFFSET_FILL",
            0x2A01 => "GL_POLYGON_OFFSET_POINT",
            0x2A02 => "GL_POLYGON_OFFSET_LINE",
            0x0BF1 => "GL_COLOR_LOGIC_OP",
            0x864F => "GL_DEPTH_CLAMP",
            0x84F4 => "GL_TEXTURE_CUBE_MAP_SEAMLESS",
            _ => return None,
        })
    }

    fn gl_is_enabled(
        &self,
        symbol: &str,
        cap: u32,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        if Self::cap_name(cap).is_none() {
            return Err(self.invalid_enum(symbol, cap, "capability enum"));
        }
        Ok(u64::from(self.enabled.contains(&cap)))
    }

    fn gl_set_enabled(
        &mut self,
        symbol: &str,
        cap: u32,
        on: bool,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        if Self::cap_name(cap).is_none() {
            return Err(self.invalid_enum(symbol, cap, "capability enum"));
        }
        if on {
            self.enabled.insert(cap);
        } else {
            self.enabled.remove(&cap);
        }
        Ok(0)
    }

    fn gl_clear(
        &mut self,
        symbol: &str,
        mask: u32,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let known = GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT | 0x0001;
        if mask & !known != 0 {
            return Err(self.invalid_enum(symbol, mask, "clear mask"));
        }
        if mask & GL_COLOR_BUFFER_BIT != 0 {
            let pixel = pack_rgba(self.clear_color);
            for slot in &mut self.framebuffer.pixels {
                *slot = pixel;
            }
        }
        Ok(0)
    }

    fn gl_get_string(
        &mut self,
        symbol: &str,
        pname: u32,
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let text = match pname {
            GL_VERSION_PNAME => VERSION_STRING,
            GL_VENDOR_PNAME => VENDOR_STRING,
            GL_RENDERER_PNAME => RENDERER_STRING,
            GL_SHADING_LANGUAGE_VERSION_PNAME => GLSL_VERSION_STRING,
            GL_EXTENSIONS_PNAME => {
                let joined = GL_EXTENSIONS_LIST.join(" ");
                return self.write_static_string(symbol, mem, &joined);
            }
            _ => return Err(self.invalid_enum(symbol, pname, "string pname")),
        };
        self.write_static_string(symbol, mem, text)
    }

    fn gl_get_stringi(
        &mut self,
        symbol: &str,
        pname: u32,
        index: u64,
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        if pname != GL_EXTENSIONS_PNAME {
            return Err(self.invalid_enum(symbol, pname, "indexed string pname"));
        }
        let index = usize::try_from(index)
            .map_err(|_| self.invalid_value(symbol, "extension index out of range"))?;
        match GL_EXTENSIONS_LIST.get(index) {
            Some(text) => self.write_static_string(symbol, mem, text),
            None => {
                Err(self.invalid_value(symbol, format!("extension index {index} out of range")))
            }
        }
    }

    fn gl_get_values(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
        kind: ValueKind,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let pname = arg_enum(args, 0);
        let ptr = arg(args, 1);
        let values: Vec<f64> = match pname {
            GL_VIEWPORT => self.viewport.iter().map(|v| *v as f64).collect(),
            GL_SCISSOR_BOX => self.scissor.iter().map(|v| *v as f64).collect(),
            GL_MAX_TEXTURE_SIZE_PNAME => vec![f64::from(MAX_DIMENSION)],
            GL_MAX_TEXTURE_IMAGE_UNITS_PNAME => vec![f64::from(MAX_TEXTURE_UNITS)],
            GL_MAX_VERTEX_ATTRIBS_PNAME => vec![f64::from(MAX_ATTRIBS)],
            GL_ACTIVE_TEXTURE_PNAME => vec![f64::from(GL_TEXTURE0 + self.active_texture_unit)],
            GL_TEXTURE_BINDING_2D_PNAME => vec![f64::from(self.bound_texture(GL_TEXTURE_2D))],
            0x8068 => vec![f64::from(self.bound_texture(GL_TEXTURE_1D))], // GL_TEXTURE_BINDING_1D
            GL_CURRENT_PROGRAM_PNAME => vec![f64::from(self.current_program)],
            GL_NUM_EXTENSIONS_PNAME => vec![GL_EXTENSIONS_LIST.len() as f64],
            0x0D3A => vec![f64::from(MAX_DIMENSION), f64::from(MAX_DIMENSION)],
            0x821B => vec![3.0], // GL_MAJOR_VERSION
            0x821C => vec![3.0], // GL_MINOR_VERSION
            0x0C22 => self.clear_color.iter().map(|v| f64::from(*v)).collect(),
            0x0B73 => vec![f64::from(self.clear_depth)],
            0x0B91 => vec![f64::from(self.clear_stencil)],
            0x0B70 => vec![f64::from(self.depth_range.0), f64::from(self.depth_range.1)],
            0x0B72 => vec![f64::from(u32::from(self.depth_mask))],
            0x0B74 => vec![f64::from(self.depth_func)],
            0x0C23 => self
                .color_mask
                .iter()
                .map(|&m| f64::from(u32::from(m)))
                .collect(),
            0x0BE1 => vec![f64::from(self.blend_src)],
            0x0BE0 => vec![f64::from(self.blend_dst)],
            0x80C9 => vec![f64::from(self.blend_src)],
            0x80C8 => vec![f64::from(self.blend_dst)],
            0x80CB => vec![f64::from(self.blend_src_alpha)],
            0x80CA => vec![f64::from(self.blend_dst_alpha)],
            0x8009 => vec![f64::from(self.blend_equation_rgb)],
            0x883D => vec![f64::from(self.blend_equation_alpha)],
            0x8005 => self
                .blend_color_const
                .iter()
                .map(|v| f64::from(*v))
                .collect(),
            0x0B45 => vec![f64::from(self.cull_face)],
            0x0975 => vec![f64::from(self.front_face)],
            0x0B92 => vec![f64::from(self.stencil_func)],
            0x0B93 => vec![f64::from(self.stencil_value_mask)],
            0x0B94 => vec![f64::from(self.stencil_op[0])],
            0x0B95 => vec![f64::from(self.stencil_op[1])],
            0x0B96 => vec![f64::from(self.stencil_op[2])],
            0x0B97 => vec![f64::from(self.stencil_ref)],
            0x8800 => vec![f64::from(self.stencil_back_func)],
            0x8801 => vec![f64::from(self.stencil_back_op[0])],
            0x8802 => vec![f64::from(self.stencil_back_op[1])],
            0x8803 => vec![f64::from(self.stencil_back_op[2])],
            0x8CA3 => vec![f64::from(self.stencil_back_ref)],
            0x8CA4 => vec![f64::from(self.stencil_back_value_mask)],
            0x8CA5 => vec![f64::from(self.stencil_write_mask_back)],
            0x0BC1 => vec![f64::from(self.alpha_func)],
            0x0BC2 => vec![f64::from(self.alpha_ref)],
            0x0B11 => vec![f64::from(self.point_size)],
            0x0B21 => vec![f64::from(self.line_width)],
            0x0B40 => vec![f64::from(self.polygon_mode)],
            0x0BF0 => vec![f64::from(self.logic_op)],
            0x8894 => vec![f64::from(self.bound_buffer(GL_ARRAY_BUFFER))],
            0x8895 => vec![f64::from(self.vao_element_buffer())],
            0x8CA6 => vec![f64::from(self.current_framebuffer)],
            0x8CAA => vec![f64::from(self.current_framebuffer)],
            0x8CA7 => vec![f64::from(self.bound_renderbuffer)],
            0x8D8E => vec![f64::from(
                self.sampler_units[self.active_texture_unit as usize],
            )],
            0x8074 => vec![f64::from(self.current_vertex_array)],
            0x8872 => vec![f64::from(MAX_TEXTURE_UNITS)],
            0x8B4D => vec![48.0],
            0x8B4C => vec![16.0],
            0x84D6 => vec![f64::from(MAX_DIMENSION)],
            0x8CDF => vec![8.0],
            0x0D3D => vec![0.0],
            0x80E8 => vec![f64::from(i32::MAX)],
            0x80E9 => vec![f64::from(i32::MAX)],
            0x8E22 => vec![0.0],
            _ if Self::cap_name(pname).is_some() => {
                vec![f64::from(u32::from(self.enabled.contains(&pname)))]
            }
            _ => return Err(self.invalid_enum(symbol, pname, "get pname")),
        };
        if ptr == 0 {
            return Ok(values.first().map_or(0, |v| *v as u64));
        }
        let mut bytes = Vec::with_capacity(values.len() * 8);
        for value in &values {
            match kind {
                ValueKind::Int => {
                    bytes.extend_from_slice(
                        &((*value).clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
                            .to_le_bytes(),
                    );
                }
                ValueKind::Bool => {
                    bytes.push(u8::from(*value != 0.0));
                }
                ValueKind::Float => bytes.extend_from_slice(&(*value as f32).to_le_bytes()),
                ValueKind::Double => bytes.extend_from_slice(&value.to_le_bytes()),
            }
        }
        self.write_out(symbol, mem, ptr, bytes)?;
        Ok(0)
    }

    fn gl_read_pixels(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let (x, y, w, h) = (
            arg_i32(args, 0),
            arg_i32(args, 1),
            arg_i32(args, 2),
            arg_i32(args, 3),
        );
        let (format, gl_type, ptr) = (arg_enum(args, 4), arg_enum(args, 5), arg(args, 6));
        if format != GL_RGBA || gl_type != GL_UNSIGNED_BYTE {
            return Err(StructuredDiagnostic::new(symbol)
                .with_category(DiagCategory::KnownUnsupported, GL_INVALID_OPERATION)
                .with_enum(format)
                .with_message("only GL_RGBA/GL_UNSIGNED_BYTE readback is implemented")
                .with_alternative("glReadPixels(..., GL_RGBA, GL_UNSIGNED_BYTE, pixels)"));
        }
        if w < 0 || h < 0 || w > MAX_DIMENSION as i32 || h > MAX_DIMENSION as i32 {
            return Err(self.invalid_value(symbol, format!("readback size {w}x{h} out of range")));
        }
        let (w, h) = (w as u32, h as u32);
        let mut bytes = Vec::with_capacity(w as usize * h as usize * 4);
        for row in 0..h {
            // GL origin is bottom-left; the CPU framebuffer is top-down.
            // Checked arithmetic: guest x/y are i32s (i32::MAX + col
            // overflowed in debug builds).
            let fb_y = (self.framebuffer.height as i32)
                .checked_sub(1)
                .and_then(|v| v.checked_sub(y))
                .and_then(|v| v.checked_sub(row as i32));
            for col in 0..w {
                let pixel = match (x.checked_add(col as i32), fb_y) {
                    (Some(px), Some(fy)) => self.framebuffer.pixel(px, fy).unwrap_or(0),
                    _ => 0,
                };
                bytes.extend_from_slice(&[
                    (pixel & 0xFF) as u8,
                    ((pixel >> 8) & 0xFF) as u8,
                    ((pixel >> 16) & 0xFF) as u8,
                    ((pixel >> 24) & 0xFF) as u8,
                ]);
            }
        }
        self.write_out(symbol, mem, ptr, bytes)?;
        Ok(0)
    }

    fn gl_tex_image_2d(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (target, level, internalformat, w, h, border, format, type, data)
        let (target, w, h) = (arg_enum(args, 0), arg_enum(args, 3), arg_enum(args, 4));
        let (format, gl_type, data_ptr) = (arg_enum(args, 6), arg_enum(args, 7), arg(args, 8));
        if !matches!(target, GL_TEXTURE_2D | 0x8515..=0x851A) {
            return Err(self.invalid_enum(symbol, target, "texture target"));
        }
        if gl_type != GL_UNSIGNED_BYTE || !matches!(format, GL_RGBA | GL_RGB) {
            return Err(StructuredDiagnostic::new(symbol)
                .with_category(DiagCategory::KnownUnsupported, GL_INVALID_OPERATION)
                .with_enum(format)
                .with_message("only GL_RGBA/GL_RGB + GL_UNSIGNED_BYTE uploads are implemented")
                .with_alternative(
                    "glTexImage2D(..., GL_RGBA8, w, h, 0, GL_RGBA, GL_UNSIGNED_BYTE, data)",
                ));
        }
        let pixels = self.upload_pixels(symbol, mem, w, h, format, data_ptr)?;
        let name = self.bound_texture(GL_TEXTURE_2D);
        let name = if name == 0 {
            // Auto-created default texture name 1 (shim, traced).
            self.set_texture_binding(self.active_texture_unit, GL_TEXTURE_2D, 1);
            if !self.textures.contains_key(&1) {
                self.textures.insert(1, GlTexture::default());
            }
            1
        } else {
            name
        };
        let texture = self.ensure_texture(name);
        texture.width = w;
        texture.height = h;
        texture.format = format;
        texture.pixels = pixels;
        Ok(0)
    }

    fn gl_tex_image_1d(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (target, level, internalformat, w, border, format, type, data)
        let (w, format, data_ptr) = (arg_enum(args, 3), arg_enum(args, 5), arg(args, 7));
        let pixels = self.upload_pixels(symbol, mem, w, 1, format, data_ptr)?;
        let name = self.bound_texture(GL_TEXTURE_1D);
        let name = if name == 0 { 1 } else { name };
        let texture = self.ensure_texture(name);
        texture.width = w;
        texture.height = 1;
        texture.format = format;
        texture.pixels = pixels;
        Ok(0)
    }

    fn upload_pixels(
        &self,
        symbol: &str,
        mem: &mut dyn GuestMemory,
        w: u32,
        h: u32,
        format: u32,
        data_ptr: u64,
    ) -> std::result::Result<Vec<u8>, StructuredDiagnostic> {
        let count = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| self.invalid_value(symbol, "texture dimensions overflow"))?;
        if w > MAX_DIMENSION || h > MAX_DIMENSION || count > MAX_TEXTURE_PIXELS {
            return Err(self.invalid_value(symbol, format!("texture {w}x{h} exceeds CPU caps")));
        }
        let channels = if format == GL_RGBA { 4 } else { 3 };
        let bytes_needed = count
            .checked_mul(channels)
            .ok_or_else(|| self.invalid_value(symbol, "texture size overflows"))?;
        if data_ptr == 0 {
            return Ok(vec![0u8; count * 4]);
        }
        let raw = read_guest_bytes(mem, symbol, data_ptr, bytes_needed, MAX_TEXTURE_PIXELS * 4)?;
        if channels == 4 {
            return Ok(raw);
        }
        let mut rgba = Vec::with_capacity(count * 4);
        for texel in raw.chunks_exact(3) {
            rgba.extend_from_slice(texel);
            rgba.push(255);
        }
        Ok(rgba)
    }

    fn gl_tex_sub_image_2d(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (target, level, xoffset, yoffset, w, h, format, type, data)
        let (xoff, yoff, w, h) = (
            arg_enum(args, 2),
            arg_enum(args, 3),
            arg_enum(args, 4),
            arg_enum(args, 5),
        );
        let format = arg_enum(args, 6);
        let data_ptr = arg(args, 8);
        let pixels = self.upload_pixels(symbol, mem, w, h, format, data_ptr)?;
        let name = self.bound_texture(GL_TEXTURE_2D);
        let texture = self.ensure_texture(name);
        let (tw, th) = (texture.width, texture.height);
        let x_end = xoff.checked_add(w);
        let y_end = yoff.checked_add(h);
        if tw == 0 || th == 0 || x_end.is_none_or(|v| v > tw) || y_end.is_none_or(|v| v > th) {
            return Err(self.invalid_value(symbol, "sub-image rectangle outside the texture"));
        }
        if texture.pixels.len() < (tw as usize) * (th as usize) * 4 {
            texture.pixels.resize((tw as usize) * (th as usize) * 4, 0);
        }
        for row in 0..h as usize {
            let src = row * w as usize * 4;
            let dst = ((yoff as usize + row) * tw as usize + xoff as usize) * 4;
            let src_slice = pixels.get(src..src + w as usize * 4).unwrap_or(&[]);
            if let Some(slot) = texture.pixels.get_mut(dst..dst + src_slice.len()) {
                slot.copy_from_slice(src_slice);
            }
        }
        Ok(0)
    }

    fn gl_buffer_data(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (target, size, data, usage)
        let (target, size, data_ptr, usage) = (
            arg_enum(args, 0),
            arg(args, 1),
            arg(args, 2),
            arg_enum(args, 3),
        );
        if size as usize > MAX_BUFFER_SIZE {
            return Err(self.invalid_value(
                symbol,
                format!("buffer size {size} exceeds the {MAX_BUFFER_SIZE}-byte cap"),
            ));
        }
        let buffer = self.bound_buffer(target);
        if buffer == 0 {
            return Err(self
                .invalid_operation(symbol, "no buffer bound to the target")
                .with_alternative("glBindBuffer then glBufferData"));
        }
        let data = if data_ptr == 0 {
            vec![0u8; size as usize]
        } else {
            read_guest_bytes(mem, symbol, data_ptr, size as usize, MAX_BUFFER_SIZE)?
        };
        let record = self.buffers.entry(buffer).or_default();
        if record.mapped.is_some() {
            return Err(self.invalid_operation(symbol, "glBufferData on a mapped buffer"));
        }
        if record.immutable {
            return Err(self.invalid_operation(
                symbol,
                "glBufferData on immutable buffer storage (glBufferStorage)",
            ));
        }
        record.data = data;
        record.usage = usage;
        Ok(0)
    }

    fn gl_buffer_sub_data(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (target, offset, size, data)
        let (target, offset, size, data_ptr) = (
            arg_enum(args, 0),
            arg(args, 1) as usize,
            arg(args, 2) as usize,
            arg(args, 3),
        );
        let buffer = self.bound_buffer(target);
        if !self.buffers.contains_key(&buffer) {
            return Err(self.invalid_operation(symbol, "no buffer bound to the target"));
        }
        let Some(end) = offset.checked_add(size) else {
            return Err(self.invalid_value(symbol, "buffer range overflows"));
        };
        let Some(record) = self.buffers.get_mut(&buffer) else {
            return Err(self.invalid_operation(symbol, "no buffer bound to the target"));
        };
        if record.mapped.is_some() {
            return Err(self.invalid_operation(symbol, "glBufferSubData on a mapped buffer"));
        }
        if record.immutable && record.storage_flags & 0x0100 == 0 {
            return Err(self.invalid_operation(
                symbol,
                "glBufferSubData on immutable storage without GL_DYNAMIC_STORAGE_BIT",
            ));
        }
        if end > record.data.len() {
            return Err(self.invalid_value(symbol, "buffer range outside the bound buffer"));
        }
        let bytes = read_guest_bytes(mem, symbol, data_ptr, size, MAX_BUFFER_SIZE)?;
        record.data[offset..end].copy_from_slice(&bytes);
        Ok(0)
    }

    fn gl_copy_buffer_sub_data(
        &mut self,
        symbol: &str,
        args: &[u64],
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let (read_target, write_target) = (arg_enum(args, 0), arg_enum(args, 1));
        let (read_off, write_off, size) = (
            arg(args, 2) as usize,
            arg(args, 3) as usize,
            arg(args, 4) as usize,
        );
        let read_buffer = self.bound_buffer(read_target);
        let write_buffer = self.bound_buffer(write_target);
        let Some(read_record) = self.buffers.get(&read_buffer) else {
            return Err(self.invalid_operation(symbol, "no read buffer bound"));
        };
        let Some(end) = read_off.checked_add(size) else {
            return Err(self.invalid_value(symbol, "copy range overflows"));
        };
        if read_record.mapped.is_some() {
            return Err(self.invalid_operation(symbol, "glCopyBufferSubData from a mapped buffer"));
        }
        let Some(chunk) = read_record.data.get(read_off..end) else {
            return Err(self.invalid_value(symbol, "copy range outside the read buffer"));
        };
        let chunk = chunk.to_vec();
        let Some(write_end) = write_off.checked_add(size) else {
            return Err(self.invalid_value(symbol, "copy range overflows"));
        };
        let Some(write_record) = self.buffers.get_mut(&write_buffer) else {
            return Err(self.invalid_operation(symbol, "no write buffer bound"));
        };
        if write_record.mapped.is_some() {
            return Err(self.invalid_operation(symbol, "glCopyBufferSubData into a mapped buffer"));
        }
        if write_end > write_record.data.len() {
            return Err(self.invalid_value(symbol, "copy range outside the write buffer"));
        }
        write_record.data[write_off..write_end].copy_from_slice(&chunk);
        Ok(0)
    }

    fn gl_buffer_storage(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (target, size, data, flags)
        let (target, size, data_ptr, flags) = (
            arg_enum(args, 0),
            arg(args, 1),
            arg(args, 2),
            arg_enum(args, 3),
        );
        const KNOWN_FLAGS: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0080 | 0x0100 | 0x0200 | 0x0400;
        if flags & !KNOWN_FLAGS != 0 {
            return Err(self.invalid_enum(symbol, flags, "buffer storage flags"));
        }
        if size as usize > MAX_BUFFER_SIZE {
            return Err(self.invalid_value(symbol, "buffer storage size exceeds the cap"));
        }
        let buffer = self.bound_buffer(target);
        if buffer == 0 || !self.buffers.contains_key(&buffer) {
            return Err(self.invalid_operation(symbol, "no buffer bound to the target"));
        }
        let data = if data_ptr == 0 {
            vec![0u8; size as usize]
        } else {
            read_guest_bytes(mem, symbol, data_ptr, size as usize, MAX_BUFFER_SIZE)?
        };
        let record = self.buffers.entry(buffer).or_default();
        if record.mapped.is_some() || record.immutable {
            return Err(self.invalid_operation(
                symbol,
                "glBufferStorage on a mapped or already-immutable buffer",
            ));
        }
        record.immutable = true;
        record.storage_flags = flags;
        record.data = data;
        Ok(0)
    }

    fn alloc_map_guest(
        &mut self,
        symbol: &str,
        length: u64,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        if self.string_scratch_base == 0 || self.string_scratch_size == 0 {
            return Err(self
                .invalid_operation(
                    symbol,
                    "glMapBuffer needs a guest scratch region (configure_string_scratch via Win32); use glBufferSubData/glGetBufferSubData otherwise",
                ));
        }
        let aligned = length.div_ceil(8).saturating_mul(8).max(8);
        if self.string_scratch_next + aligned > self.string_scratch_size {
            return Err(self.invalid_operation(
                symbol,
                "guest scratch exhausted for buffer mapping; unmap a buffer first",
            ));
        }
        let address = self.string_scratch_base + self.string_scratch_next;
        self.string_scratch_next += aligned;
        Ok(address)
    }

    fn gl_map_range(
        &mut self,
        symbol: &str,
        target: u32,
        offset: u64,
        length: u64,
        access_flags: u32,
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        const KNOWN: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0008 | 0x0010 | 0x0020;
        if access_flags & !KNOWN != 0 || access_flags & 0x0003 == 0 {
            return Err(self.invalid_value(
                symbol,
                format!("map access flags {access_flags:#x} invalid"),
            ));
        }
        let buffer = self.bound_buffer(target);
        let Some(record) = self.buffers.get(&buffer) else {
            return Err(self.invalid_operation(symbol, "no buffer bound to the target"));
        };
        if record.mapped.is_some() {
            return Err(self.invalid_operation(symbol, "buffer is already mapped"));
        }
        if length == 0 {
            return Err(self.invalid_value(symbol, "zero-length buffer mapping"));
        }
        let end = offset.checked_add(length).unwrap_or(u64::MAX);
        if end > record.data.len() as u64 {
            return Err(self.invalid_value(
                symbol,
                format!(
                    "mapping [{offset}, {end}) exceeds buffer {buffer} size {}",
                    record.data.len()
                ),
            ));
        }
        let slice = record.data[offset as usize..end as usize].to_vec();
        let guest_ptr = self.alloc_map_guest(symbol, length)?;
        write_guest_bytes(mem, symbol, guest_ptr, &slice)?;
        if let Some(record) = self.buffers.get_mut(&buffer) {
            record.mapped = Some((offset, length, access_flags, guest_ptr));
        }
        Ok(guest_ptr)
    }

    fn gl_flush_mapped(
        &mut self,
        symbol: &str,
        target: u32,
        offset: u64,
        length: u64,
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let buffer = self.bound_buffer(target);
        let Some(record) = self.buffers.get(&buffer) else {
            return Err(self.invalid_operation(symbol, "no buffer bound to the target"));
        };
        let Some((map_off, map_len, _, guest_ptr)) = record.mapped else {
            return Err(self.invalid_operation(symbol, "buffer is not mapped"));
        };
        if offset < map_off || offset.saturating_add(length) > map_off + map_len {
            return Err(self.invalid_value(symbol, "flush range outside the mapping"));
        }
        let bytes = read_guest_bytes(
            mem,
            symbol,
            guest_ptr + (offset - map_off),
            length as usize,
            MAX_BUFFER_SIZE,
        )?;
        if let Some(record) = self.buffers.get_mut(&buffer) {
            record.data[offset as usize..(offset + length) as usize].copy_from_slice(&bytes);
        }
        Ok(0)
    }

    fn gl_unmap_buffer(
        &mut self,
        symbol: &str,
        target: u32,
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let buffer = self.bound_buffer(target);
        let Some(record) = self.buffers.get(&buffer) else {
            return Err(self.invalid_operation(symbol, "no buffer bound to the target"));
        };
        let Some((map_off, map_len, _, guest_ptr)) = record.mapped else {
            return Err(self.invalid_operation(symbol, "buffer is not mapped"));
        };
        let bytes = read_guest_bytes(mem, symbol, guest_ptr, map_len as usize, MAX_BUFFER_SIZE)?;
        if let Some(record) = self.buffers.get_mut(&buffer) {
            record.data[map_off as usize..(map_off + map_len) as usize].copy_from_slice(&bytes);
            record.mapped = None;
        }
        Ok(1)
    }

    fn gl_vertex_attrib_pointer(
        &mut self,
        symbol: &str,
        args: &[u64],
        integer: bool,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (index, size, type, normalized, stride, pointer/offset)
        let (index, size, gl_type) = (arg_enum(args, 0), arg_i32(args, 1), arg_enum(args, 2));
        let (normalized, stride, pointer) = (arg(args, 3) != 0, arg(args, 4), arg(args, 5));
        if index >= MAX_ATTRIBS {
            return Err(self.invalid_value(
                symbol,
                format!("attrib index {index} exceeds the {MAX_ATTRIBS} cap"),
            ));
        }
        if !(1..=4).contains(&size) {
            return Err(self.invalid_value(symbol, format!("attrib size {size} outside 1..=4")));
        }
        const TYPES: &[u32] = &[
            GL_UNSIGNED_BYTE,
            0x1400, // GL_BYTE
            GL_UNSIGNED_SHORT,
            GL_SHORT_VALUE,
            GL_UNSIGNED_INT,
            0x1404, // GL_INT
            GL_FLOAT,
            0x140A, // GL_DOUBLE
            0x140B, // GL_HALF_FLOAT
            0x140C, // GL_FIXED
            GL_UNSIGNED_INT_2_10_10_10_REV_VALUE,
            GL_INT_2_10_10_10_REV_VALUE,
        ];
        if !TYPES.contains(&gl_type) {
            return Err(self
                .invalid_enum(symbol, gl_type, "attrib type")
                .with_alternative("GL_FLOAT"));
        }
        if is_packed_attrib_type(gl_type) && size != 4 {
            return Err(self.invalid_value(
                symbol,
                format!("packed attrib type {gl_type:#x} requires size 4, got {size}"),
            ));
        }
        if stride > 4096 {
            return Err(self.invalid_value(
                symbol,
                format!("attrib stride {stride} exceeds the 4096 cap"),
            ));
        }
        let buffer = self.bound_buffer(GL_ARRAY_BUFFER);
        let attrib = self.current_vao().attribs.entry(index).or_default();
        attrib.buffer = buffer;
        attrib.size = size;
        attrib.gl_type = gl_type;
        attrib.integer = integer;
        attrib.normalized = normalized && !integer;
        attrib.stride = stride as u32;
        attrib.offset = pointer;
        attrib.binding = None;
        attrib.relative_offset = 0;
        attrib.client = buffer == 0;
        Ok(0)
    }

    fn gl_shader_source(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (shader, count, strings**, lengths*)
        let shader = arg_enum(args, 0);
        let count = arg(args, 1);
        let strings_ptr = arg(args, 2);
        let lengths_ptr = arg(args, 3);
        if !self.shaders.contains_key(&shader) {
            return Err(self.invalid_operation(symbol, format!("shader {shader} does not exist")));
        }
        if count > 64 {
            return Err(self.invalid_value(
                symbol,
                format!("shader string count {count} exceeds the 64 cap"),
            ));
        }
        let pointers =
            read_guest_pointers(mem, symbol, strings_ptr, count as usize, self.pointer_size)?;
        let lengths: Option<Vec<i32>> = if lengths_ptr == 0 {
            None
        } else {
            let bytes = read_guest_bytes(mem, symbol, lengths_ptr, (count as usize) * 4, 64 * 4)?;
            Some(decode_i32s(&bytes))
        };
        let mut source: Vec<u8> = Vec::new();
        for (i, ptr) in pointers.iter().enumerate() {
            let chunk: Vec<u8> = match lengths.as_ref().and_then(|lens| lens.get(i).copied()) {
                Some(len) if len >= 0 => {
                    let len = len as usize;
                    if source.len() + len > MAX_SHADER_SIZE {
                        return Err(
                            self.invalid_value(symbol, "shader source exceeds the size cap")
                        );
                    }
                    if *ptr == 0 {
                        Vec::new()
                    } else {
                        read_guest_bytes(mem, symbol, *ptr, len, MAX_SHADER_SIZE)?
                    }
                }
                _ => {
                    if *ptr == 0 {
                        Vec::new()
                    } else {
                        read_guest_cstring(mem, symbol, *ptr, MAX_SHADER_SIZE)?.into_bytes()
                    }
                }
            };
            source.extend_from_slice(&chunk);
        }
        let analysis = validate_shader_bytes(symbol, &source)?;
        if let Some(shader_record) = self.shaders.get_mut(&shader) {
            shader_record.source = String::from_utf8_lossy(&source).into_owned();
            shader_record.analysis = Some(analysis);
            shader_record.compiled = false;
            shader_record.info_log.clear();
        }
        Ok(0)
    }

    fn gl_compile_shader(
        &mut self,
        symbol: &str,
        args: &[u64],
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let shader = arg_enum(args, 0);
        let Some(record) = self.shaders.get_mut(&shader) else {
            return Err(self.invalid_operation(symbol, format!("shader {shader} does not exist")));
        };
        let analysis = record
            .analysis
            .clone()
            .unwrap_or_else(|| analyze_glsl_text(&record.source.clone()));
        record.analysis = Some(analysis.clone());
        if let Some(bad) = analysis.unsupported.first() {
            record.compiled = false;
            record.info_log = format!(
                "line {}: '{}' is outside the CPU GLSL subset; nearest supported alternative: {}",
                bad.line, bad.token, bad.alternative
            );
            let diagnostic = StructuredDiagnostic::new(symbol)
                .with_category(DiagCategory::ShaderRejected, GL_INVALID_OPERATION)
                .with_message(format!("shader {shader}: {}", record.info_log.clone()))
                .with_alternative(bad.alternative.clone());
            self.record(diagnostic);
        } else {
            record.compiled = true;
            record.info_log.clear();
        }
        Ok(0)
    }

    fn gl_get_shader_iv(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let (shader, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
        let Some(record) = self.shaders.get(&shader) else {
            return Err(self.invalid_operation(symbol, format!("shader {shader} does not exist")));
        };
        let value = match pname {
            GL_COMPILE_STATUS_PNAME => i32::from(record.compiled),
            GL_SHADER_TYPE_PNAME => record.gl_type as i32,
            GL_INFO_LOG_LENGTH_PNAME => (record.info_log.len() + 1) as i32,
            GL_SOURCE_LENGTH_PNAME => (record.source.len() + 1) as i32,
            _ => return Err(self.invalid_enum(symbol, pname, "shader pname")),
        };
        self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
        Ok(0)
    }

    fn gl_link_program(
        &mut self,
        symbol: &str,
        args: &[u64],
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let program = arg_enum(args, 0);
        let Some(record) = self.programs.get(&program) else {
            return Err(self.invalid_operation(symbol, format!("program {program} does not exist")));
        };
        let shader_ids = record.shaders.clone();
        let mut linked = !shader_ids.is_empty();
        let mut log = String::new();
        let mut uniforms: BTreeMap<String, i32> = BTreeMap::new();
        let mut uniform_types: BTreeMap<String, String> = BTreeMap::new();
        let mut attribs: BTreeMap<String, i32> = BTreeMap::new();
        for shader_id in &shader_ids {
            let Some(shader) = self.shaders.get(shader_id) else {
                linked = false;
                log.push_str(&format!("attached shader {shader_id} is missing; "));
                continue;
            };
            if !shader.compiled {
                linked = false;
                log.push_str(&format!(
                    "shader {shader_id} did not compile: {}; ",
                    shader.info_log
                ));
                continue;
            }
            let analysis = shader
                .analysis
                .clone()
                .unwrap_or_else(|| analyze_glsl_text(&shader.source));
            for decl in &analysis.declarations {
                match decl.kind.as_str() {
                    "uniform" => {
                        let next = uniforms.len() as i32;
                        uniforms.entry(decl.name.clone()).or_insert(next);
                        uniform_types
                            .entry(decl.name.clone())
                            .or_insert_with(|| decl.glsl_type.clone());
                    }
                    "attribute" | "in" => {
                        if shader.gl_type == GL_VERTEX_SHADER {
                            let next = attribs.len() as i32;
                            attribs.entry(decl.name.clone()).or_insert(next);
                        }
                    }
                    _ => {}
                }
            }
        }
        let record = self.programs.entry(program).or_default();
        record.linked = linked;
        record.info_log = log.trim().to_owned();
        record.uniforms = uniforms;
        record.uniform_types = uniform_types;
        record.attribs = attribs;
        if !linked {
            let diagnostic = StructuredDiagnostic::new(symbol)
                .with_category(DiagCategory::ShaderRejected, GL_INVALID_OPERATION)
                .with_message(format!("program {program}: {}", record.info_log))
                .with_alternative(
                    "fix the shader (see glGetShaderInfoLog) or use a built-in Cocos shader",
                );
            self.record(diagnostic);
        }
        Ok(0)
    }

    fn gl_get_program_iv(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let (program, pname, ptr) = (arg_enum(args, 0), arg_enum(args, 1), arg(args, 2));
        let Some(record) = self.programs.get(&program) else {
            return Err(self.invalid_operation(symbol, format!("program {program} does not exist")));
        };
        let value = match pname {
            GL_LINK_STATUS_PNAME => i32::from(record.linked),
            GL_INFO_LOG_LENGTH_PNAME => (record.info_log.len() + 1) as i32,
            0x8B89 => record.shaders.len() as i32,
            0x92AD => record.uniforms.len() as i32, // GL_ACTIVE_UNIFORMS (subset)
            _ => return Err(self.invalid_enum(symbol, pname, "program pname")),
        };
        self.write_out(symbol, mem, ptr, value.to_le_bytes().to_vec())?;
        Ok(0)
    }

    fn gl_get_info_log(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
        is_shader: bool,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (object, bufsize, length*, buf) for both shader and program.
        let object = arg_enum(args, 0);
        let (buf_size, length_ptr, buffer_ptr) = (arg(args, 1), arg(args, 2), arg(args, 3));
        let log = if is_shader {
            match self.shaders.get(&object) {
                Some(record) => record.info_log.clone(),
                None => {
                    return Err(
                        self.invalid_operation(symbol, format!("shader {object} does not exist"))
                    );
                }
            }
        } else {
            match self.programs.get(&object) {
                Some(record) => record.info_log.clone(),
                None => {
                    return Err(
                        self.invalid_operation(symbol, format!("program {object} does not exist"))
                    );
                }
            }
        };
        let written = log.len().min(buf_size.saturating_sub(1) as usize);
        if length_ptr != 0 {
            self.write_out(
                symbol,
                mem,
                length_ptr,
                (written as i32).to_le_bytes().to_vec(),
            )?;
        }
        if buffer_ptr != 0 && buf_size > 0 {
            let mut bytes = log.as_bytes()[..written].to_vec();
            bytes.push(0);
            self.write_out(symbol, mem, buffer_ptr, bytes)?;
        }
        Ok(written as u64)
    }

    fn gl_get_uniform_location(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let program = arg_enum(args, 0);
        let name_ptr = arg(args, 1);
        let name = if self.has_guest_memory {
            read_guest_cstring(mem, symbol, name_ptr, MAX_GL_NAME_LEN)?
        } else if name_ptr <= 0xFFFF {
            // Host-harness mode: the "pointer" carries a location hint.
            return Ok(name_ptr);
        } else {
            return Err(mem_diag(
                symbol,
                name_ptr,
                "guest memory required to read the uniform name (use dispatch_with_memory / Win32 dispatch)",
            ));
        };
        let Some(record) = self.programs.get(&program) else {
            return Ok(u64::MAX); // -1, like GL for a bad program query in the shim
        };
        match record.uniforms.get(&name) {
            Some(location) => Ok(u64::from((*location as u32) & 0xFFFF_FFFF)),
            None => Ok(u64::MAX),
        }
    }

    fn gl_get_active(
        &self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
        uniform: bool,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // uniform/attrib: (program, index, bufsize, length*, size*, type*, name)
        let program = arg_enum(args, 0);
        let index = arg(args, 1) as usize;
        let (buf_size, length_ptr, size_ptr, type_ptr, name_ptr) = (
            arg(args, 2),
            arg(args, 3),
            arg(args, 4),
            arg(args, 5),
            arg(args, 6),
        );
        let Some(record) = self.programs.get(&program) else {
            return Err(self.invalid_operation(symbol, format!("program {program} does not exist")));
        };
        let entries: Vec<(&String, i32, Option<&String>)> = if uniform {
            let mut list: Vec<(&String, i32)> =
                record.uniforms.iter().map(|(n, l)| (n, *l)).collect();
            list.sort_by_key(|(_, loc)| *loc);
            list.into_iter()
                .map(|(n, l)| (n, l, record.uniform_types.get(n)))
                .collect()
        } else {
            let mut list: Vec<(&String, i32)> =
                record.attribs.iter().map(|(n, l)| (n, *l)).collect();
            list.sort_by_key(|(_, loc)| *loc);
            list.into_iter().map(|(n, l)| (n, l, None)).collect()
        };
        let Some((name, _, glsl_type)) = entries.get(index) else {
            return Ok(entries.len() as u64);
        };
        let name_text = (*name).clone();
        if name_ptr != 0 && buf_size > 0 && self.has_guest_memory {
            let written = name_text.len().min(buf_size.saturating_sub(1) as usize);
            let mut bytes = name_text.as_bytes()[..written].to_vec();
            bytes.push(0);
            write_guest_bytes(mem, symbol, name_ptr, &bytes)?;
        }
        if length_ptr != 0 {
            self.write_out(
                symbol,
                mem,
                length_ptr,
                (name_text.len() as i32).to_le_bytes().to_vec(),
            )?;
        }
        if size_ptr != 0 {
            self.write_out(symbol, mem, size_ptr, 1i32.to_le_bytes().to_vec())?;
        }
        if type_ptr != 0 {
            let gl_type = glsl_type
                .as_deref()
                .map(|ty| glsl_type_to_gl_enum(ty))
                .unwrap_or(GL_FLOAT);
            self.write_out(
                symbol,
                mem,
                type_ptr,
                (gl_type as i32).to_le_bytes().to_vec(),
            )?;
        }
        Ok(entries.len() as u64)
    }

    fn gl_uniform(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        let location = arg_i32(args, 0);
        if location < 0 {
            return Ok(0); // GL: uniform with location -1 is silently ignored
        }
        if self.current_program == 0 {
            return Err(self
                .invalid_operation(symbol, "no current program")
                .with_alternative("glUseProgram"));
        }
        // Matrix forms: glUniformMatrix{2,3,4,2x3,...}fv
        if let Some(rest) = symbol.strip_prefix("glUniformMatrix") {
            let dims = rest.strip_suffix("fv").unwrap_or(rest);
            let (cols, rows) = parse_matrix_dims(symbol, dims)?;
            let count = arg(args, 1);
            let value_ptr = arg(args, 3);
            if count > 64 {
                return Err(
                    self.invalid_value(symbol, format!("uniform count {count} exceeds the 64 cap"))
                );
            }
            let total = (count as usize) * cols * rows;
            let bytes = read_guest_bytes(mem, symbol, value_ptr, total * 4, 64 * 16 * 4)?;
            let values = decode_f32s(&bytes);
            let program = self.current_program;
            self.programs
                .entry(program)
                .or_default()
                .values
                .insert(location, GlUniformValue::Mat(values, cols, rows));
            return Ok(0);
        }
        // Vector pointer forms: glUniform{1,2,3,4}{i,f,ui}v (location, count, ptr)
        let is_pointer_form = symbol.ends_with('v')
            && symbol.len() >= 12
            && matches!(symbol.as_bytes()[symbol.len() - 2], b'i' | b'f' | b'u');
        if is_pointer_form {
            let comps = symbol
                .as_bytes()
                .get(9)
                .and_then(|b| (*b as char).to_digit(10))
                .unwrap_or(0) as usize;
            if comps == 0 || comps > 4 {
                return Err(self
                    .invalid_operation(symbol, "unrecognised uniform vector form")
                    .with_alternative("glUniform4fv"));
            }
            let count = arg(args, 1);
            let value_ptr = arg(args, 2);
            if count > 64 {
                return Err(
                    self.invalid_value(symbol, format!("uniform count {count} exceeds the 64 cap"))
                );
            }
            let total = (count as usize) * comps;
            let bytes = read_guest_bytes(mem, symbol, value_ptr, total * 4, 64 * 4 * 4)?;
            let program = self.current_program;
            let value = if symbol.contains("ui") {
                let mut arr = [0u32; 4];
                for (i, word) in decode_u32s(&bytes).iter().take(4).enumerate() {
                    arr[i] = *word;
                }
                GlUniformValue::U(arr, comps as u8)
            } else if symbol.contains('f') && !symbol.contains("ui") {
                let mut arr = [0.0f32; 4];
                for (i, word) in decode_f32s(&bytes).iter().take(4).enumerate() {
                    arr[i] = *word;
                }
                GlUniformValue::F(arr, comps as u8)
            } else {
                let mut arr = [0i32; 4];
                for (i, word) in decode_i32s(&bytes).iter().take(4).enumerate() {
                    arr[i] = *word;
                }
                GlUniformValue::I(arr, comps as u8)
            };
            self.programs
                .entry(program)
                .or_default()
                .values
                .insert(location, value);
            return Ok(0);
        }
        // Scalar forms: glUniform{1,2,3,4}{i,f,ui} (location, values...)
        let comps = symbol
            .as_bytes()
            .get(9)
            .and_then(|b| (*b as char).to_digit(10))
            .unwrap_or(0) as usize;
        if comps == 0 || comps > 4 {
            return Err(self
                .invalid_operation(symbol, "unrecognised uniform form")
                .with_alternative("glUniform4f / glUniform1i"));
        }
        let program = self.current_program;
        let value = if symbol.contains("ui") {
            let mut arr = [0u32; 4];
            for i in 0..comps {
                arr[i] = arg_enum(args, 1 + i);
            }
            GlUniformValue::U(arr, comps as u8)
        } else if symbol.ends_with('f') {
            let mut arr = [0.0f32; 4];
            for i in 0..comps {
                arr[i] = arg_f32(args, 1 + i);
            }
            GlUniformValue::F(arr, comps as u8)
        } else {
            let mut arr = [0i32; 4];
            for i in 0..comps {
                arr[i] = arg_i32(args, 1 + i);
            }
            GlUniformValue::I(arr, comps as u8)
        };
        self.programs
            .entry(program)
            .or_default()
            .values
            .insert(location, value);
        Ok(0)
    }

    fn program_uniform(&self, name: &str) -> Option<&GlUniformValue> {
        let program = self.programs.get(&self.current_program)?;
        let location = program.uniforms.get(name)?;
        program.values.get(location)
    }

    fn gl_draw_arrays(
        &mut self,
        symbol: &str,
        args: &[u64],
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (mode, first, count[, instanceCount])
        let (mode, first, count) = (arg_enum(args, 0), arg_i32(args, 1), arg_enum(args, 2));
        if first < 0 {
            return Err(self.invalid_value(symbol, "first vertex must be >= 0"));
        }
        if count > MAX_DRAW_COUNT {
            return Err(self.invalid_value(
                symbol,
                format!("draw count {count} exceeds the {MAX_DRAW_COUNT} cap"),
            ));
        }
        let indices: Vec<u32> = (0..count).map(|i| first as u32 + i).collect();
        self.rasterize(symbol, mode, &indices)
    }

    fn gl_draw_elements(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        self.gl_draw_elements_inner(symbol, args, mem, 0, None)
    }

    fn gl_draw_elements_base_vertex(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (mode, count, type, indices, basevertex)
        let base = arg_i32(args, 4);
        self.gl_draw_elements_inner(symbol, args, mem, base, None)
    }

    fn gl_draw_range_elements(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (mode, start, end, count, type, indices)
        let (start, end) = (arg_enum(args, 1), arg_enum(args, 2));
        if start > end {
            return Err(self.invalid_value(symbol, "draw range start exceeds end"));
        }
        let remapped = [arg(args, 0), arg(args, 3), arg(args, 4), arg(args, 5)];
        self.gl_draw_elements_inner(symbol, &remapped, mem, 0, Some((start, end)))
    }

    fn gl_draw_elements_inner(
        &mut self,
        symbol: &str,
        args: &[u64],
        mem: &mut dyn GuestMemory,
        base_vertex: i32,
        range: Option<(u32, u32)>,
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        // (mode, count, type, indices)
        let (mode, count, gl_type, indices_ptr) = (
            arg_enum(args, 0),
            arg_enum(args, 1),
            arg_enum(args, 2),
            arg(args, 3),
        );
        if count > MAX_DRAW_COUNT {
            return Err(self.invalid_value(
                symbol,
                format!("draw count {count} exceeds the {MAX_DRAW_COUNT} cap"),
            ));
        }
        let elem_size = match gl_type {
            GL_UNSIGNED_BYTE => 1,
            GL_UNSIGNED_SHORT => 2,
            GL_UNSIGNED_INT => 4,
            _ => {
                return Err(self
                    .invalid_enum(symbol, gl_type, "element type")
                    .with_alternative("GL_UNSIGNED_SHORT"));
            }
        };
        let element_buffer = self.bound_buffer(GL_ELEMENT_ARRAY_BUFFER);
        let raw_indices: Vec<u32> = if element_buffer != 0 {
            let Some(record) = self.buffers.get(&element_buffer) else {
                return Err(self.invalid_operation(symbol, "element buffer does not exist"));
            };
            let start = indices_ptr as usize;
            let bytes_needed = (count as usize) * elem_size;
            let Some(slice) = record.data.get(start..start + bytes_needed) else {
                return Err(self.invalid_value(symbol, "index range outside the element buffer"));
            };
            decode_indices(slice, gl_type)
        } else {
            let bytes = read_guest_bytes(
                mem,
                symbol,
                indices_ptr,
                (count as usize) * elem_size,
                MAX_DRAW_COUNT as usize * 4,
            )?;
            decode_indices(&bytes, gl_type)
        };
        if let Some((start, end)) = range {
            if let Some(&bad) = raw_indices.iter().find(|&&i| i < start || i > end) {
                return Err(self.invalid_operation(
                    symbol,
                    format!("index {bad} outside draw range [{start}, {end}]"),
                ));
            }
        }
        let indices: Vec<u32> = if base_vertex == 0 {
            raw_indices
        } else {
            let mut adjusted = Vec::with_capacity(raw_indices.len());
            for index in raw_indices {
                let value = i64::from(index) + i64::from(base_vertex);
                if !(0..=i64::from(u32::MAX)).contains(&value) {
                    return Err(self.invalid_operation(
                        symbol,
                        format!("index {index} with basevertex {base_vertex} leaves the u32 vertex range"),
                    ));
                }
                adjusted.push(value as u32);
            }
            adjusted
        };
        self.check_drawable_attribs(symbol)?;
        self.rasterize(symbol, mode, &indices)
    }

    /// Buffered `glDrawArrays` lowered to CPU `D3DCommand`s (Phase 4
    /// conversion path; the guest dispatch path rasterises into
    /// `self.framebuffer` instead). Slot mapping follows the Cocos
    /// convention used by the rasteriser: 0 = position, 1 = texcoord,
    /// 2 = colour (when present).
    pub fn draw_arrays_commands(
        &mut self,
        symbol: &str,
        mode: u32,
        first: i32,
        count: i32,
    ) -> std::result::Result<Vec<nexarch_graphics::D3DCommand>, StructuredDiagnostic> {
        if first < 0 || count < 0 {
            return Err(self.invalid_value(symbol, "first/count must be >= 0"));
        }
        let mut sequence: Vec<u32> = Vec::with_capacity(count as usize);
        for i in 0..count as u32 {
            sequence.push(u32::try_from(first).unwrap_or(u32::MAX).saturating_add(i));
        }
        self.build_draw_commands(symbol, mode, &sequence)
    }

    /// Buffered `glDrawElements` lowered to CPU `D3DCommand`s; indices are
    /// read from the VAO element buffer at byte `offset`.
    pub fn draw_elements_commands(
        &mut self,
        symbol: &str,
        mode: u32,
        count: u32,
        gl_type: u32,
        offset: usize,
        base_vertex: i32,
    ) -> std::result::Result<Vec<nexarch_graphics::D3DCommand>, StructuredDiagnostic> {
        let elem_size = match gl_type {
            GL_UNSIGNED_BYTE => 1,
            GL_UNSIGNED_SHORT => 2,
            GL_UNSIGNED_INT => 4,
            _ => return Err(self.invalid_enum(symbol, gl_type, "element type")),
        };
        let element_buffer = self.vao_element_buffer();
        if element_buffer == 0 {
            return Err(self.invalid_operation(
                symbol,
                "draw_elements_commands needs a VAO element buffer (host form has no guest memory for client indices)",
            ));
        }
        let Some(record) = self.buffers.get(&element_buffer) else {
            return Err(self.invalid_operation(symbol, "element buffer does not exist"));
        };
        let Some(slice) = record
            .data
            .get(offset..offset.saturating_add(count as usize * elem_size))
        else {
            return Err(self.invalid_value(symbol, "index range outside the element buffer"));
        };
        let raw = decode_indices(slice, gl_type);
        let mut sequence = Vec::with_capacity(raw.len());
        for index in raw {
            let value = i64::from(index) + i64::from(base_vertex);
            if !(0..=i64::from(u32::MAX)).contains(&value) {
                return Err(self.invalid_operation(
                    symbol,
                    "index with basevertex leaves the u32 vertex range",
                ));
            }
            sequence.push(value as u32);
        }
        self.build_draw_commands(symbol, mode, &sequence)
    }

    fn build_draw_commands(
        &self,
        symbol: &str,
        mode: u32,
        sequence: &[u32],
    ) -> std::result::Result<Vec<nexarch_graphics::D3DCommand>, StructuredDiagnostic> {
        self.check_drawable_attribs(symbol)?;
        let triangles: Vec<[u32; 3]> = match mode {
            GL_TRIANGLES => sequence
                .chunks_exact(3)
                .map(|c| [c[0], c[1], c[2]])
                .collect(),
            GL_TRIANGLE_STRIP => sequence
                .windows(3)
                .enumerate()
                .map(|(i, w)| {
                    if i % 2 == 0 {
                        [w[0], w[1], w[2]]
                    } else {
                        [w[1], w[0], w[2]]
                    }
                })
                .collect(),
            GL_TRIANGLE_FAN => sequence
                .windows(3)
                .map(|w| [sequence[0], w[1], w[2]])
                .collect(),
            GL_POINTS | GL_LINES | GL_LINE_STRIP | GL_LINE_LOOP => {
                return Err(self.invalid_operation(
                    symbol,
                    "points/lines have no D3DCommand triangle lowering here; the guest dispatch path rasterises them into the CPU framebuffer",
                ));
            }
            0x0007..=0x000D => {
                return Err(self
                    .invalid_operation(
                        symbol,
                        "adjacency/quads/polygon modes are outside the CPU subset",
                    )
                    .with_alternative("GL_TRIANGLES"));
            }
            _ => return Err(self.invalid_enum(symbol, mode, "draw mode")),
        };
        if triangles.is_empty() {
            return Ok(Vec::new());
        }
        let Some(vao) = self.vertex_arrays.get(&self.current_vertex_array) else {
            return Err(self.invalid_operation(symbol, "no VAO bound"));
        };
        let pos_index = if vao.attribs.get(&0).is_some_and(|a| a.size > 0) {
            Some(0)
        } else {
            vao.attribs
                .iter()
                .find(|(_, a)| a.enabled && a.size > 0)
                .map(|(index, _)| *index)
        };
        let Some(pos_index) = pos_index else {
            return Err(
                self.invalid_operation(symbol, "no position attrib available for command lowering")
            );
        };
        let positions = self.read_attrib(&vao.attribs[&pos_index]);
        let colors: Option<Vec<[f32; 4]>> = vao
            .attribs
            .get(&2)
            .filter(|a| a.enabled)
            .map(|a| self.read_attrib(a))
            .filter(|v| !v.is_empty());
        let uvs: Option<Vec<[f32; 4]>> = vao
            .attribs
            .get(&1)
            .filter(|a| a.size >= 2)
            .map(|a| self.read_attrib(a))
            .filter(|v| !v.is_empty());
        let material = if colors.is_some() { 5 } else { 0 }; // LitVtxColor / Unlit
        let mut vertices: Vec<gfx_3d::Vertex> = Vec::with_capacity(triangles.len() * 3);
        let mut indices: Vec<u32> = Vec::with_capacity(triangles.len() * 3);
        for tri in &triangles {
            for &vertex_index in tri {
                let at = vertex_index as usize;
                let Some(pos) = positions.get(at) else {
                    return Err(self.invalid_operation(
                        symbol,
                        format!(
                            "vertex {vertex_index} outside the {} fetched positions",
                            positions.len()
                        ),
                    ));
                };
                let color = colors
                    .as_ref()
                    .and_then(|c| c.get(at))
                    .copied()
                    .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                let uv = uvs
                    .as_ref()
                    .and_then(|c| c.get(at))
                    .copied()
                    .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                indices.push(vertices.len() as u32);
                vertices.push(gfx_3d::Vertex::new(
                    gfx_core::Vec3::new(pos[0], pos[1], pos[2]),
                    gfx_core::Vec3::new(0.0, 0.0, 1.0),
                    gfx_core::Vec2::new(uv[0], uv[1]),
                    gfx_core::Rgba8::from_f32(color[0], color[1], color[2], color[3]),
                ));
            }
        }
        Ok(vec![nexarch_graphics::D3DCommand::DrawTriangles {
            vertices,
            indices,
            material,
            texture: None,
        }])
    }

    fn rasterize(
        &mut self,
        symbol: &str,
        mode: u32,
        indices: &[u32],
    ) -> std::result::Result<u64, StructuredDiagnostic> {
        self.check_drawable_attribs(symbol)?;
        if matches!(mode, 0x0007 | 0x0008 | 0x0009) {
            // GL_LINES_ADJACENCY / triangle adjacency family.
            return Err(StructuredDiagnostic::new(symbol)
                .with_category(DiagCategory::KnownUnsupported, GL_INVALID_OPERATION)
                .with_enum(mode)
                .with_message("adjacency primitives are outside the CPU subset")
                .with_alternative("GL_TRIANGLES"));
        }
        if !matches!(
            mode,
            GL_POINTS
                | GL_LINES
                | GL_LINE_STRIP
                | GL_LINE_LOOP
                | GL_TRIANGLES
                | GL_TRIANGLE_STRIP
                | GL_TRIANGLE_FAN
        ) {
            return Err(self
                .invalid_enum(symbol, mode, "draw mode")
                .with_alternative("GL_TRIANGLES"));
        }
        let positions = self.collect_attrib_positions();
        let texcoords = self.collect_attrib_texcoords();
        let vertex_count = positions.len();
        if let Some(max_index) = indices.iter().max() {
            if vertex_count > 0 && (*max_index as usize) >= vertex_count {
                return Err(self
                    .invalid_operation(
                        symbol,
                        format!("index {max_index} exceeds the {vertex_count} bound vertices"),
                    )
                    .with_alternative(
                        "check glVertexAttribPointer buffer/offset and the element buffer",
                    ));
            }
            if vertex_count == 0 && !indices.is_empty() {
                // No position buffer bound: record the draw (host
                // harness) but there is nothing to rasterise.
                self.last_draw = Some(GlDrawRecord {
                    mode,
                    count: indices.len() as u32,
                    gl_type: 0,
                    indices_hash: hash_indices(indices),
                    vertex_count: 0,
                });
                return Ok(0);
            }
        }
        let triangles: Vec<[usize; 3]> = match mode {
            GL_TRIANGLES => indices
                .chunks_exact(3)
                .map(|c| [c[0] as usize, c[1] as usize, c[2] as usize])
                .collect(),
            GL_TRIANGLE_STRIP => indices
                .windows(3)
                .enumerate()
                .map(|(i, w)| {
                    let w = [w[0] as usize, w[1] as usize, w[2] as usize];
                    if i % 2 == 0 { w } else { [w[1], w[0], w[2]] }
                })
                .collect(),
            GL_TRIANGLE_FAN => indices
                .windows(3)
                .map(|w| [indices[0] as usize, w[1] as usize, w[2] as usize])
                .collect(),
            _ => Vec::new(),
        };
        let matrix = self.program_matrix();
        let base_color = self.program_color();
        let texture = self
            .bound_texture_pixels()
            .map(|(w, h, pixels)| (w, h, pixels.to_vec()));
        let viewport = self.viewport;
        let scissor = self.scissor;
        let blend_enabled = self.enabled.contains(&GL_BLEND);
        let scissor_enabled = self.enabled.contains(&GL_SCISSOR_TEST);
        let (blend_src, blend_dst) = (self.blend_src, self.blend_dst);
        let framebuffer = &mut self.framebuffer;
        let mut drawn_points: Vec<(i32, i32)> = Vec::new();
        if mode == GL_POINTS {
            for &index in indices {
                let index = index as usize;
                if let Some(pos) = positions.get(index) {
                    let (x, y) = to_framebuffer(
                        pos,
                        &matrix,
                        viewport,
                        framebuffer.width,
                        framebuffer.height,
                    );
                    drawn_points.push((x, y));
                }
            }
        } else {
            for tri in &triangles {
                let mut corners: [(f32, f32, f32, f32); 3] = [(0.0, 0.0, 0.0, 0.0); 3];
                let mut uvs: [(f32, f32); 3] = [(0.0, 0.0); 3];
                let mut valid = true;
                for (slot, vertex) in tri.iter().enumerate() {
                    match positions.get(*vertex) {
                        Some(pos) => {
                            let (x, y) = transform_vertex(pos, &matrix);
                            corners[slot] = (x, y, 0.0, 0.0);
                            if let Some(uvlist) = &texcoords {
                                uvs[slot] = uvlist.get(*vertex).copied().unwrap_or((0.0, 0.0));
                            }
                        }
                        None => valid = false,
                    }
                }
                if !valid {
                    continue;
                }
                rasterize_triangle(
                    corners,
                    uvs,
                    viewport,
                    scissor,
                    scissor_enabled,
                    texture.as_ref(),
                    base_color,
                    blend_enabled,
                    blend_src,
                    blend_dst,
                    framebuffer,
                );
            }
        }
        for (x, y) in drawn_points {
            if x < 0 || y < 0 || (x as u32) >= framebuffer.width || (y as u32) >= framebuffer.height
            {
                continue;
            }
            if scissor_enabled
                && !(x >= scissor[0]
                    && y >= scissor[1]
                    && x < scissor[0] + scissor[2]
                    && y < scissor[1] + scissor[3])
            {
                continue;
            }
            let at = y as usize * framebuffer.width as usize + x as usize;
            if let Some(slot) = framebuffer.pixels.get_mut(at) {
                *slot = pack_rgba(base_color);
            }
        }
        self.last_draw = Some(GlDrawRecord {
            mode,
            count: indices.len() as u32,
            gl_type: 0,
            indices_hash: hash_indices(indices),
            vertex_count,
        });
        Ok(0)
    }

    fn program_matrix(&self) -> Option<[f32; 16]> {
        for name in [
            "CC_MVPMatrix",
            "cc_MVPMatrix",
            "MVPMatrix",
            "modelViewProjectionMatrix",
        ] {
            if let Some(GlUniformValue::Mat(values, cols, rows)) = self.program_uniform(name) {
                if *cols == 4 && *rows == 4 && values.len() >= 16 {
                    let mut matrix = [0.0f32; 16];
                    matrix.copy_from_slice(&values[..16]);
                    return Some(matrix);
                }
            }
        }
        None
    }

    fn program_color(&self) -> [f32; 4] {
        for name in ["u_color", "cc_color", "color"] {
            if let Some(GlUniformValue::F(values, _)) = self.program_uniform(name) {
                return *values;
            }
            if let Some(GlUniformValue::I(values, _)) = self.program_uniform(name) {
                return [
                    values[0] as f32,
                    values[1] as f32,
                    values[2] as f32,
                    values[3] as f32,
                ];
            }
        }
        self.color_state
    }

    fn bound_texture_pixels(&self) -> Option<(u32, u32, &[u8])> {
        let name = self.bound_texture(GL_TEXTURE_2D);
        let texture = self.textures.get(&name)?;
        if texture.width == 0 || texture.height == 0 || texture.pixels.is_empty() {
            return None;
        }
        Some((texture.width, texture.height, &texture.pixels))
    }

    fn collect_attrib_positions(&self) -> Vec<[f32; 4]> {
        let Some(vao) = self.vertex_arrays.get(&self.current_vertex_array) else {
            return Vec::new();
        };
        // Prefer attrib 0 ("a_position" in Cocos shaders).
        let attrib = vao
            .attribs
            .get(&0)
            .filter(|a| a.size > 0)
            .or_else(|| vao.attribs.values().find(|a| a.enabled && a.size > 0));
        match attrib {
            Some(attrib) => self.read_attrib(attrib),
            None => Vec::new(),
        }
    }

    fn collect_attrib_texcoords(&self) -> Option<Vec<(f32, f32)>> {
        let vao = self.vertex_arrays.get(&self.current_vertex_array)?;
        // Cocos: a_texCoord is location 1; fall back to any other
        // enabled attrib besides the position source.
        let chosen = vao.attribs.get(&1).filter(|a| a.size >= 2).or_else(|| {
            vao.attribs
                .iter()
                .find(|(index, a)| **index != 0 && a.enabled && a.size >= 2)
                .map(|(_, a)| a)
        })?;
        let raw = self.read_attrib(chosen);
        Some(raw.into_iter().map(|v| (v[0], v[1])).collect())
    }

    fn read_attrib(&self, attrib: &GlAttrib) -> Vec<[f32; 4]> {
        // Resolve the source: separate-format binding wins, then the
        // classic buffer captured at pointer time (falling back to the
        // currently bound ARRAY_BUFFER for legacy harness calls).
        let (buffer_name, base_offset, stride_override) = if let Some(binding) = attrib.binding {
            let Some(vao) = self.vertex_arrays.get(&self.current_vertex_array) else {
                return Vec::new();
            };
            let Some(record) = vao.vertex_buffers.get(&binding) else {
                return Vec::new();
            };
            (
                record.buffer,
                record.offset.saturating_add(attrib.relative_offset),
                Some(record.stride as usize),
            )
        } else {
            let buffer_name = if attrib.buffer != 0 {
                attrib.buffer
            } else {
                self.bound_buffer(GL_ARRAY_BUFFER)
            };
            (buffer_name, attrib.offset, None)
        };
        let Some(record) = self.buffers.get(&buffer_name) else {
            return Vec::new();
        };
        let data = &record.data;
        let packed = is_packed_attrib_type(attrib.gl_type);
        let type_size = component_size(attrib.gl_type);
        if type_size == 0 || attrib.size <= 0 {
            return Vec::new();
        }
        let packed_stride = if packed {
            4
        } else {
            attrib.size as usize * type_size
        };
        let stride = match stride_override {
            Some(s) if s != 0 => s,
            _ => {
                if attrib.stride == 0 {
                    packed_stride
                } else {
                    attrib.stride as usize
                }
            }
        };
        let base_offset = base_offset as usize;
        if stride == 0 || base_offset >= data.len() {
            // A zero-length buffer still yields no vertices; an offset at
            // exactly the end is likewise empty (not an error here — the
            // draw path surfaces precise diagnostics for client arrays).
            if !(data.is_empty() && base_offset == 0) {
                return Vec::new();
            }
            return Vec::new();
        }
        let available = if data.len() >= base_offset + packed_stride {
            (data.len() - base_offset - packed_stride) / stride + 1
        } else {
            0
        };
        let mut out = Vec::with_capacity(available.min(MAX_DRAW_COUNT as usize));
        for vertex in 0..available {
            let base = base_offset + vertex * stride;
            let mut components = [0.0f32, 0.0, 0.0, 1.0];
            if packed {
                let word = data
                    .get(base..base + 4)
                    .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                for component in 0..attrib.size.clamp(1, 4) as usize {
                    components[component] = decode_packed_2_10(word, attrib.gl_type, component);
                }
            } else {
                for component in 0..attrib.size as usize {
                    let at = base + component * type_size;
                    components[component] =
                        read_component(data, at, attrib.gl_type, attrib.normalized);
                }
            }
            out.push(components);
        }
        out
    }

    /// Precise diagnostic when the current VAO uses sources this host
    /// fetch cannot serve (client arrays / instanced divisors).
    fn check_drawable_attribs(
        &self,
        symbol: &str,
    ) -> std::result::Result<(), StructuredDiagnostic> {
        let Some(vao) = self.vertex_arrays.get(&self.current_vertex_array) else {
            return Ok(());
        };
        for (index, attrib) in &vao.attribs {
            if !attrib.enabled {
                continue;
            }
            if attrib.client && attrib.binding.is_none() {
                let _ = index;
                return Err(self.invalid_operation(
                    symbol,
                    "enabled attrib uses a client-side array (guest pointer); decode guest memory into a buffer and use glVertexAttribPointer with a bound ARRAY_BUFFER",
                ));
            }
            if attrib.divisor != 0 {
                return Err(self.invalid_operation(
                    symbol,
                    format!(
                        "attrib {index} has divisor {} (per-instance data); CPU lowering has no instanced fetch in this phase",
                        attrib.divisor
                    ),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GenKind {
    Texture,
    Buffer,
    VertexArray,
    ShaderlessFramebuffer,
    Renderbuffer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueKind {
    Int,
    Float,
    Double,
    Bool,
}

/// `GL_SHORT`.
const GL_SHORT_VALUE: u32 = 0x1402;
/// `GL_DONT_CARE` hint mode.
const GL_DONT_CARE_VALUE: u32 = 0x1100;

const fn is_buffer_target_token(target: u32) -> bool {
    matches!(
        target,
        GL_ARRAY_BUFFER
            | GL_ELEMENT_ARRAY_BUFFER
            | GL_COPY_READ_BUFFER
            | GL_COPY_WRITE_BUFFER
            | GL_UNIFORM_BUFFER
            | 0x88EB
            | 0x88EC
            | 0x8C8E
            | 0x92C0
            | 0x90EE
            | 0x8F3F
            | 0x90D2
            | 0x8C2A // GL_TEXTURE_BUFFER
    )
}

fn sampler_param_default_i(pname: u32) -> i32 {
    match pname {
        0x2800 => 0x2600,                   // GL_TEXTURE_MAG_FILTER default GL_NEAREST
        0x2801 => 0x2702, // GL_TEXTURE_MIN_FILTER default GL_NEAREST_MIPMAP_LINEAR
        0x2802 | 0x2803 | 0x8072 => 0x2901, // wraps default GL_REPEAT
        0x84FE => 1,      // GL_TEXTURE_MAX_ANISOTROPY
        _ => 0,
    }
}

fn is_attachment_token(attachment: u32) -> bool {
    (0x8CE0..=0x8CEF).contains(&attachment) || attachment == 0x821A
}

const fn is_stencil_op_token(op: u32) -> bool {
    matches!(
        op,
        0x1E00 | 0x0000 | 0x1E02 | 0x1E03 | 0x8507 | 0x1E04 | 0x8508 | 0x150A
    )
}
/// `GL_UNSIGNED_INT_2_10_10_10_REV`.
const GL_UNSIGNED_INT_2_10_10_10_REV_VALUE: u32 = 0x8368;
/// `GL_INT_2_10_10_10_REV`.
const GL_INT_2_10_10_10_REV_VALUE: u32 = 0x8D9F;

fn is_packed_attrib_type(ty: u32) -> bool {
    matches!(
        ty,
        GL_UNSIGNED_INT_2_10_10_10_REV_VALUE | GL_INT_2_10_10_10_REV_VALUE
    )
}

fn decode_packed_2_10(word: u32, ty: u32, component: usize) -> f32 {
    if ty == GL_UNSIGNED_INT_2_10_10_10_REV_VALUE {
        let v = match component {
            0 => (word >> 22) & 0x3FF,
            1 => (word >> 12) & 0x3FF,
            2 => (word >> 2) & 0x3FF,
            _ => (word >> 30) & 0x3,
        };
        v as f32 / 1023.0
    } else {
        let raw: i32 = match component {
            0 => ((word >> 22) as i32) & 0x3FF,
            1 => ((word >> 12) as i32) & 0x3FF,
            2 => ((word >> 2) as i32) & 0x3FF,
            _ => ((word >> 30) as i32) & 0x3,
        };
        let sign_ext = (raw << 22) >> 22;
        (f64::from(sign_ext) / 511.0).max(-1.0) as f32
    }
}

fn component_size(gl_type: u32) -> usize {
    match gl_type {
        0x1400 | GL_UNSIGNED_BYTE => 1, // BYTE / UNSIGNED_BYTE
        GL_SHORT_VALUE | GL_UNSIGNED_SHORT => 2,
        0x1404 | GL_UNSIGNED_INT | GL_FLOAT | 0x140C => 4,
        0x140A => 8, // DOUBLE
        0x140B => 2, // HALF_FLOAT
        _ if is_packed_attrib_type(gl_type) => 4,
        _ => 0,
    }
}

fn read_component(data: &[u8], at: usize, gl_type: u32, normalized: bool) -> f32 {
    let slice = data.get(at..at + component_size(gl_type)).unwrap_or(&[]);
    let mut buf = [0u8; 8];
    buf[..slice.len()].copy_from_slice(slice);
    match gl_type {
        GL_FLOAT => f32::from_bits(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])),
        0x140B => half_to_f32(u16::from_le_bytes([buf[0], buf[1]])),
        0x1400 => {
            let v = buf[0] as i8 as f32;
            if normalized { (v / 127.0).max(-1.0) } else { v }
        }
        GL_UNSIGNED_BYTE => {
            let v = f32::from(buf[0]);
            if normalized { v / 255.0 } else { v }
        }
        GL_SHORT_VALUE => {
            let v = i16::from_le_bytes([buf[0], buf[1]]) as f32;
            if normalized {
                (v / 32767.0).max(-1.0)
            } else {
                v
            }
        }
        GL_UNSIGNED_SHORT => {
            let v = f32::from(u16::from_le_bytes([buf[0], buf[1]]));
            if normalized { v / 65535.0 } else { v }
        }
        0x1404 => {
            let v = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as f32;
            if normalized {
                (v / 2147483647.0).max(-1.0)
            } else {
                v
            }
        }
        GL_UNSIGNED_INT => {
            let v = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as f32;
            if normalized { v / 4294967295.0 } else { v }
        }
        0x140A => f64::from_le_bytes(buf) as f32,
        0x140C => (i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as f32) / 65536.0,
        _ => 0.0,
    }
}

fn half_to_f32(half: u16) -> f32 {
    let sign = ((half >> 15) & 1) as u32;
    let exponent = ((half >> 10) & 0x1F) as i32;
    let fraction = (half & 0x3FF) as u32;
    let bits = if exponent == 0 {
        if fraction == 0 {
            sign << 31
        } else {
            // Subnormal: normalise by shifting (simple, bounded loop).
            let mut value = fraction;
            let mut exp = -14i32;
            while value & 0x400 == 0 {
                value <<= 1;
                exp -= 1;
            }
            value &= 0x3FF;
            (sign << 31) | (((exp + 127) as u32) << 23) | (value << 13)
        }
    } else if exponent == 31 {
        (sign << 31) | (0xFF << 23) | (fraction << 13)
    } else {
        (sign << 31) | (((exponent - 15 + 127) as u32) << 23) | (fraction << 13)
    };
    f32::from_bits(bits)
}

fn decode_indices(bytes: &[u8], gl_type: u32) -> Vec<u32> {
    match gl_type {
        GL_UNSIGNED_BYTE => bytes.iter().map(|b| u32::from(*b)).collect(),
        GL_UNSIGNED_SHORT => bytes
            .chunks_exact(2)
            .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
            .collect(),
        _ => bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    }
}

fn parse_matrix_dims(
    symbol: &str,
    dims: &str,
) -> std::result::Result<(usize, usize), StructuredDiagnostic> {
    let err = || {
        StructuredDiagnostic::new(symbol)
            .with_category(DiagCategory::KnownUnsupported, GL_INVALID_OPERATION)
            .with_message(format!("matrix form '{dims}' is outside the subset"))
            .with_alternative("glUniformMatrix4fv")
    };
    if let Some((a, b)) = dims.split_once('x') {
        let cols = a.parse::<usize>().map_err(|_| err())?;
        let rows = b.parse::<usize>().map_err(|_| err())?;
        if (1..=4).contains(&cols) && (1..=4).contains(&rows) {
            return Ok((cols, rows));
        }
        return Err(err());
    }
    let n: usize = dims.parse().map_err(|_| err())?;
    if (1..=4).contains(&n) {
        Ok((n, n))
    } else {
        Err(err())
    }
}

fn glsl_type_to_gl_enum(ty: &str) -> u32 {
    match ty {
        "float" => 0x1406,
        "vec2" => 0x8B50,
        "vec3" => 0x8B51,
        "vec4" => 0x8B52,
        "int" => 0x1404,
        "ivec2" => 0x8B53,
        "ivec3" => 0x8B54,
        "ivec4" => 0x8B55,
        "sampler2D" => 0x8B65,
        "mat2" => 0x8B5A,
        "mat3" => 0x8B5B,
        "mat4" => 0x8B5C,
        _ => GL_FLOAT,
    }
}

fn transform_vertex(pos: &[f32; 4], matrix: &Option<[f32; 16]>) -> (f32, f32) {
    let (x, y, z) = (pos[0], pos[1], pos[2]);
    match matrix {
        Some(m) => {
            // Column-major multiply, perspective divide when w != 1.
            let ox = m[0] * x + m[4] * y + m[8] * z + m[12];
            let oy = m[1] * x + m[5] * y + m[9] * z + m[13];
            let ow = m[3] * x + m[7] * y + m[11] * z + m[15];
            if ow != 0.0 && ow != 1.0 {
                (ox / ow, oy / ow)
            } else {
                (ox, oy)
            }
        }
        None => (x, y),
    }
}

fn to_framebuffer(
    pos: &[f32; 4],
    matrix: &Option<[f32; 16]>,
    viewport: [i32; 4],
    width: u32,
    height: u32,
) -> (i32, i32) {
    let (ndc_x, ndc_y) = transform_vertex(pos, matrix);
    let vw = if viewport[2] > 0 {
        viewport[2]
    } else {
        width as i32
    };
    let vh = if viewport[3] > 0 {
        viewport[3]
    } else {
        height as i32
    };
    let x = viewport[0] + ((ndc_x * 0.5 + 0.5) * vw as f32) as i32;
    let y_from_bottom = viewport[1] + ((ndc_y * 0.5 + 0.5) * vh as f32) as i32;
    let y = height as i32 - 1 - y_from_bottom;
    (x, y)
}

#[allow(clippy::too_many_arguments)]
fn rasterize_triangle(
    corners: [(f32, f32, f32, f32); 3],
    uvs: [(f32, f32); 3],
    viewport: [i32; 4],
    scissor: [i32; 4],
    scissor_enabled: bool,
    texture: Option<&(u32, u32, Vec<u8>)>,
    base_color: [f32; 4],
    blend_enabled: bool,
    blend_src: u32,
    blend_dst: u32,
    framebuffer: &mut CpuFramebuffer,
) {
    // NDC → framebuffer (top-left origin) coordinates.
    let vw = if viewport[2] > 0 {
        viewport[2] as f32
    } else {
        framebuffer.width as f32
    };
    let vh = if viewport[3] > 0 {
        viewport[3] as f32
    } else {
        framebuffer.height as f32
    };
    let mut pts: [(f32, f32); 3] = [(0.0, 0.0); 3];
    for (slot, corner) in corners.iter().enumerate() {
        let fx = viewport[0] as f32 + (corner.0 * 0.5 + 0.5) * vw;
        let fy_bottom = viewport[1] as f32 + (corner.1 * 0.5 + 0.5) * vh;
        let fy = framebuffer.height as f32 - fy_bottom;
        pts[slot] = (fx, fy);
    }
    let min_x = pts
        .iter()
        .map(|p| p.0)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as i32;
    let max_x = pts
        .iter()
        .map(|p| p.0)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .min(framebuffer.width as f32) as i32;
    let min_y = pts
        .iter()
        .map(|p| p.1)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as i32;
    let max_y = pts
        .iter()
        .map(|p| p.1)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .min(framebuffer.height as f32) as i32;
    let edge = |a: (f32, f32), b: (f32, f32), p: (f32, f32)| {
        (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)
    };
    let area = edge(pts[0], pts[1], pts[2]);
    if area == 0.0 {
        return;
    }
    for y in min_y..max_y {
        for x in min_x..max_x {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let w0 = edge(pts[1], pts[2], p) / area;
            let w1 = edge(pts[2], pts[0], p) / area;
            let w2 = edge(pts[0], pts[1], p) / area;
            if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                continue;
            }
            if scissor_enabled {
                let fb_y_from_bottom = framebuffer.height as i32 - 1 - y;
                if x < scissor[0]
                    || fb_y_from_bottom < scissor[1]
                    || x >= scissor[0] + scissor[2]
                    || fb_y_from_bottom >= scissor[1] + scissor[3]
                {
                    continue;
                }
            }
            let mut color = base_color;
            if let Some((tw, th, pixels)) = texture {
                let u = w0 * uvs[0].0 + w1 * uvs[1].0 + w2 * uvs[2].0;
                let v = w0 * uvs[0].1 + w1 * uvs[1].1 + w2 * uvs[2].1;
                let tx = ((u.clamp(0.0, 1.0)) * (*tw as f32).max(1.0)) as i32;
                let ty = (((1.0 - v.clamp(0.0, 1.0)) * (*th as f32).max(1.0)) as i32).max(0);
                let tx = tx.min(*tw as i32 - 1).max(0) as usize;
                let ty = ty.min(*th as i32 - 1).max(0) as usize;
                let at = (ty * *tw as usize + tx) * 4;
                if let Some(texel) = pixels.get(at..at + 4) {
                    for channel in 0..4 {
                        color[channel] *= f32::from(texel[channel]) / 255.0;
                    }
                }
            }
            let index = y as usize * framebuffer.width as usize + x as usize;
            let Some(slot) = framebuffer.pixels.get_mut(index) else {
                continue;
            };
            if blend_enabled {
                let dst = unpack_rgba(*slot);
                let src_factor = blend_factor(blend_src, color, dst);
                let dst_factor = blend_factor(blend_dst, color, dst);
                let mut blended = [0.0f32; 4];
                for channel in 0..4 {
                    blended[channel] =
                        color[channel] * src_factor[channel] + dst[channel] * dst_factor[channel];
                }
                *slot = pack_rgba(blended);
            } else {
                *slot = pack_rgba(color);
            }
        }
    }
}

fn blend_factor(factor: u32, src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    match factor {
        0x0000 => [0.0; 4],
        0x0001 => [1.0; 4],
        0x0300 => src,
        0x0301 => [1.0 - src[0], 1.0 - src[1], 1.0 - src[2], 1.0 - src[3]],
        0x0302 => [src[3]; 4],
        0x0303 => [1.0 - src[3]; 4],
        0x0304 => [dst[3]; 4],
        0x0305 => [1.0 - dst[3]; 4],
        0x0306 => dst,
        0x0307 => [1.0 - dst[0], 1.0 - dst[1], 1.0 - dst[2], 1.0 - dst[3]],
        _ => [1.0, 1.0, 1.0, 1.0],
    }
}

// ---------------------------------------------------------------------------
// Win32 thunk boundary
// ---------------------------------------------------------------------------

/// Record a diagnostic raised outside a dispatch on the `Win32` GL state.
pub fn record_win32_diagnostic(win32: &mut Win32, diagnostic: StructuredDiagnostic) {
    win32.gl.record_diagnostic(diagnostic);
}

/// `Win32` native-thunk entry for every guest GL symbol: routes through
/// the shared guest memory (a cloned handle onto the same address
/// space) and maps structured failures onto `GetLastError`.
pub fn dispatch_thunk(win32: &mut Win32, symbol: &str, args: &[u64]) -> u64 {
    if symbol == "wglGetProcAddress" {
        return wgl_get_proc_address_thunk(win32, args);
    }
    win32.gl.pointer_size = win32.arch().bytes() as u32;
    let mut memory = win32.memory.clone();
    match win32.gl.dispatch_with_memory(symbol, args, &mut memory) {
        Ok(value) => {
            win32.last_error = 0;
            value
        }
        Err(diagnostic) => {
            win32.last_error = diagnostic.win32_last_error();
            0
        }
    }
}

fn wgl_get_proc_address_thunk(win32: &mut Win32, args: &[u64]) -> u64 {
    let name_ptr = arg(args, 0);
    let name = match read_guest_cstring(
        &win32.memory,
        "wglGetProcAddress",
        name_ptr,
        MAX_GL_NAME_LEN,
    ) {
        Ok(name) => name,
        Err(diagnostic) => {
            win32.last_error = diagnostic.win32_last_error();
            win32.gl.record_diagnostic(diagnostic);
            return 0;
        }
    };
    if let Some(address) = win32.proc_address("opengl32.dll", &name) {
        win32.last_error = 0;
        return address;
    }
    if let Some(address) = win32.proc_address("glew32.dll", &name) {
        win32.last_error = 0;
        return address;
    }
    let diagnostic = StructuredDiagnostic::new(name.clone())
        .with_category(DiagCategory::UnsupportedSymbol, GL_INVALID_OPERATION)
        .with_address(name_ptr)
        .with_message("wglGetProcAddress: no dispatchable guest thunk for this symbol")
        .with_alternative(nearest_supported_symbol(&name).unwrap_or("glGetError"));
    win32.last_error = diagnostic.win32_last_error();
    win32.gl.record_diagnostic(diagnostic);
    0
}

/// Build the `glew32.dll` native module (dispatchable symbols only).
#[must_use]
pub fn glew32_module() -> NativeModule {
    NativeModule {
        name: "glew32.dll".to_owned(),
        // Fixed base (same convention as the Phase 1 opengl32/gdi32
        // registrations) so host-registered modules keep deterministic
        // dynamic bases starting at FIRST_MODULE_BASE.
        base: 0x7007_0000,
        exports: GL_THUNK_TABLE
            .iter()
            .filter(|(name, _)| lookup_gl_symbol(name).is_some_and(|s| s.module == "glew32.dll"))
            .map(|(name, thunk)| NativeExport {
                name: (*name).to_owned(),
                address: 0,
                thunk: *thunk,
            })
            .collect(),
    }
}

/// Register the Phase 9/10 glue modules on a `Win32` (called from
/// `Win32::new` after the Phase 1 [`crate::opengl`] registration):
/// `glew32.dll` wholesale, plus any dispatchable `opengl32.dll` symbol
/// Phase 1 did not already register. Idempotent.
pub fn register_glcompat_modules(win32: &mut Win32) {
    if win32.proc_address("glew32.dll", "glewInit").is_none() {
        win32.register_native_module(glew32_module());
    }
    for (name, thunk) in GL_THUNK_TABLE {
        let is_opengl = lookup_gl_symbol(name).is_some_and(|s| s.module == "opengl32.dll");
        if is_opengl && win32.proc_address("opengl32.dll", name).is_none() {
            let _ = win32.register_native_export("opengl32.dll", name, *thunk);
        }
    }
}

/// [`register_glcompat_modules`] under its original name, for callers
/// written against the pre-split module layout.
pub fn register_opengl_modules(win32: &mut Win32) {
    register_glcompat_modules(win32);
}

macro_rules! gl_thunks {
    ($( $fname:ident => $sym:literal ),+ $(,)?) => {
        $(
            fn $fname(win32: &mut Win32, args: &[u64]) -> u64 {
                dispatch_thunk(win32, $sym, args)
            }
        )+
        /// Dispatchable `(symbol, thunk)` pairs backing the
        /// `glew32.dll` module and the Phase 9/10 `opengl32.dll` additions.
        pub const GL_THUNK_TABLE: &[(&str, NativeThunk)] = &[
            $( ($sym, $fname as NativeThunk) ),+
        ];
    };
}

gl_thunks! {
    thunk_wgl_create_context => "wglCreateContext",
    thunk_wgl_create_context_attribs_arb => "wglCreateContextAttribsARB",
    thunk_wgl_delete_context => "wglDeleteContext",
    thunk_wgl_make_current => "wglMakeCurrent",
    thunk_wgl_get_current_context => "wglGetCurrentContext",
    thunk_wgl_get_current_dc => "wglGetCurrentDC",
    thunk_wgl_share_lists => "wglShareLists",
    thunk_wgl_get_proc_address => "wglGetProcAddress",
    thunk_wgl_swap_buffers => "wglSwapBuffers",
    thunk_wgl_swap_interval_ext => "wglSwapIntervalEXT",
    thunk_wgl_get_extensions_string_arb => "wglGetExtensionsStringARB",
    thunk_wgl_get_extensions_string_ext => "wglGetExtensionsStringEXT",
    thunk_choose_pixel_format => "ChoosePixelFormat",
    thunk_set_pixel_format => "SetPixelFormat",
    thunk_describe_pixel_format => "DescribePixelFormat",
    thunk_get_pixel_format => "GetPixelFormat",
    thunk_swap_buffers => "SwapBuffers",
    thunk_gl_get_error => "glGetError",
    thunk_gl_get_string => "glGetString",
    thunk_gl_get_stringi => "glGetStringi",
    thunk_gl_get_integerv => "glGetIntegerv",
    thunk_gl_get_floatv => "glGetFloatv",
    thunk_gl_get_doublev => "glGetDoublev",
    thunk_gl_get_booleanv => "glGetBooleanv",
    thunk_gl_is_enabled => "glIsEnabled",
    thunk_gl_enable => "glEnable",
    thunk_gl_disable => "glDisable",
    thunk_gl_flush => "glFlush",
    thunk_gl_finish => "glFinish",
    thunk_gl_viewport => "glViewport",
    thunk_gl_scissor => "glScissor",
    thunk_gl_clear => "glClear",
    thunk_gl_clear_color => "glClearColor",
    thunk_gl_clear_depth => "glClearDepth",
    thunk_gl_clear_stencil => "glClearStencil",
    thunk_gl_clear_depthf => "glClearDepthf",
    thunk_gl_depth_mask => "glDepthMask",
    thunk_gl_depth_func => "glDepthFunc",
    thunk_gl_depth_range => "glDepthRange",
    thunk_gl_depth_rangef => "glDepthRangef",
    thunk_gl_color_mask => "glColorMask",
    thunk_gl_blend_func => "glBlendFunc",
    thunk_gl_blend_func_separate => "glBlendFuncSeparate",
    thunk_gl_blend_equation => "glBlendEquation",
    thunk_gl_blend_equation_separate => "glBlendEquationSeparate",
    thunk_gl_blend_color => "glBlendColor",
    thunk_gl_stencil_func => "glStencilFunc",
    thunk_gl_stencil_func_separate => "glStencilFuncSeparate",
    thunk_gl_stencil_op => "glStencilOp",
    thunk_gl_stencil_op_separate => "glStencilOpSeparate",
    thunk_gl_stencil_mask => "glStencilMask",
    thunk_gl_stencil_mask_separate => "glStencilMaskSeparate",
    thunk_gl_cull_face => "glCullFace",
    thunk_gl_front_face => "glFrontFace",
    thunk_gl_polygon_mode => "glPolygonMode",
    thunk_gl_line_width => "glLineWidth",
    thunk_gl_point_size => "glPointSize",
    thunk_gl_hint => "glHint",
    thunk_gl_alpha_func => "glAlphaFunc",
    thunk_gl_logic_op => "glLogicOp",
    thunk_gl_enablei => "glEnablei",
    thunk_gl_disablei => "glDisablei",
    thunk_gl_is_enabledi => "glIsEnabledi",
    thunk_gl_pixel_storei => "glPixelStorei",
    thunk_gl_read_pixels => "glReadPixels",
    thunk_gl_read_buffer => "glReadBuffer",
    thunk_gl_draw_buffer => "glDrawBuffer",
    thunk_gl_active_texture => "glActiveTexture",
    thunk_gl_client_active_texture => "glClientActiveTexture",
    thunk_gl_bind_texture => "glBindTexture",
    thunk_gl_gen_textures => "glGenTextures",
    thunk_gl_delete_textures => "glDeleteTextures",
    thunk_gl_is_texture => "glIsTexture",
    thunk_gl_tex_image_2d => "glTexImage2D",
    thunk_gl_tex_image_1d => "glTexImage1D",
    thunk_gl_tex_sub_image_2d => "glTexSubImage2D",
    thunk_gl_tex_parameteri => "glTexParameteri",
    thunk_gl_tex_parameteriv => "glTexParameteriv",
    thunk_gl_tex_parameterf => "glTexParameterf",
    thunk_gl_get_tex_parameteriv => "glGetTexParameteriv",
    thunk_gl_generate_mipmap => "glGenerateMipmap",
    thunk_gl_gen_samplers => "glGenSamplers",
    thunk_gl_bind_sampler => "glBindSampler",
    thunk_gl_delete_samplers => "glDeleteSamplers",
    thunk_gl_sampler_parameteri => "glSamplerParameteri",
    thunk_gl_sampler_parameteriv => "glSamplerParameteriv",
    thunk_gl_sampler_parameterf => "glSamplerParameterf",
    thunk_gl_sampler_parameterfv => "glSamplerParameterfv",
    thunk_gl_is_sampler => "glIsSampler",
    thunk_gl_get_sampler_parameteriv => "glGetSamplerParameteriv",
    thunk_gl_get_sampler_parameterfv => "glGetSamplerParameterfv",
    thunk_gl_bind_buffer => "glBindBuffer",
    thunk_gl_buffer_data => "glBufferData",
    thunk_gl_buffer_sub_data => "glBufferSubData",
    thunk_gl_copy_buffer_sub_data => "glCopyBufferSubData",
    thunk_gl_get_buffer_sub_data => "glGetBufferSubData",
    thunk_gl_buffer_storage => "glBufferStorage",
    thunk_gl_bind_buffer_base => "glBindBufferBase",
    thunk_gl_bind_buffer_range => "glBindBufferRange",
    thunk_gl_get_buffer_parameteriv => "glGetBufferParameteriv",
    thunk_gl_map_buffer => "glMapBuffer",
    thunk_gl_map_buffer_range => "glMapBufferRange",
    thunk_gl_flush_mapped_buffer_range => "glFlushMappedBufferRange",
    thunk_gl_unmap_buffer => "glUnmapBuffer",
    thunk_gl_gen_buffers => "glGenBuffers",
    thunk_gl_delete_buffers => "glDeleteBuffers",
    thunk_gl_is_buffer => "glIsBuffer",
    thunk_gl_gen_vertex_arrays => "glGenVertexArrays",
    thunk_gl_bind_vertex_array => "glBindVertexArray",
    thunk_gl_delete_vertex_arrays => "glDeleteVertexArrays",
    thunk_gl_is_vertex_array => "glIsVertexArray",
    thunk_gl_enable_vertex_attrib_array => "glEnableVertexAttribArray",
    thunk_gl_disable_vertex_attrib_array => "glDisableVertexAttribArray",
    thunk_gl_vertex_attrib_pointer => "glVertexAttribPointer",
    thunk_gl_vertex_attrib_iprointer => "glVertexAttribIPointer",
    thunk_gl_vertex_attrib_divisor => "glVertexAttribDivisor",
    thunk_gl_vertex_attrib1f => "glVertexAttrib1f",
    thunk_gl_vertex_attrib2f => "glVertexAttrib2f",
    thunk_gl_vertex_attrib3f => "glVertexAttrib3f",
    thunk_gl_vertex_attrib4f => "glVertexAttrib4f",
    thunk_gl_vertex_attrib1fv => "glVertexAttrib1fv",
    thunk_gl_vertex_attrib2fv => "glVertexAttrib2fv",
    thunk_gl_vertex_attrib3fv => "glVertexAttrib3fv",
    thunk_gl_vertex_attrib4fv => "glVertexAttrib4fv",
    thunk_gl_vertex_attrib_format => "glVertexAttribFormat",
    thunk_gl_vertex_attrib_iformat => "glVertexAttribIFormat",
    thunk_gl_vertex_attrib_binding => "glVertexAttribBinding",
    thunk_gl_bind_vertex_buffer => "glBindVertexBuffer",
    thunk_gl_get_vertex_attribiv => "glGetVertexAttribiv",
    thunk_gl_bind_attrib_location => "glBindAttribLocation",
    thunk_gl_get_attrib_location => "glGetAttribLocation",
    thunk_gl_create_shader => "glCreateShader",
    thunk_gl_shader_source => "glShaderSource",
    thunk_gl_compile_shader => "glCompileShader",
    thunk_gl_get_shaderiv => "glGetShaderiv",
    thunk_gl_get_shader_info_log => "glGetShaderInfoLog",
    thunk_gl_delete_shader => "glDeleteShader",
    thunk_gl_is_shader => "glIsShader",
    thunk_gl_create_program => "glCreateProgram",
    thunk_gl_attach_shader => "glAttachShader",
    thunk_gl_detach_shader => "glDetachShader",
    thunk_gl_link_program => "glLinkProgram",
    thunk_gl_validate_program => "glValidateProgram",
    thunk_gl_use_program => "glUseProgram",
    thunk_gl_get_programiv => "glGetProgramiv",
    thunk_gl_get_program_info_log => "glGetProgramInfoLog",
    thunk_gl_delete_program => "glDeleteProgram",
    thunk_gl_is_program => "glIsProgram",
    thunk_gl_get_uniform_location => "glGetUniformLocation",
    thunk_gl_get_active_uniform => "glGetActiveUniform",
    thunk_gl_get_active_attrib => "glGetActiveAttrib",
    thunk_gl_uniform1i => "glUniform1i",
    thunk_gl_uniform1f => "glUniform1f",
    thunk_gl_uniform2f => "glUniform2f",
    thunk_gl_uniform3f => "glUniform3f",
    thunk_gl_uniform4f => "glUniform4f",
    thunk_gl_uniform2i => "glUniform2i",
    thunk_gl_uniform3i => "glUniform3i",
    thunk_gl_uniform4i => "glUniform4i",
    thunk_gl_uniform1ui => "glUniform1ui",
    thunk_gl_uniform2ui => "glUniform2ui",
    thunk_gl_uniform3ui => "glUniform3ui",
    thunk_gl_uniform4ui => "glUniform4ui",
    thunk_gl_uniform1fv => "glUniform1fv",
    thunk_gl_uniform2fv => "glUniform2fv",
    thunk_gl_uniform3fv => "glUniform3fv",
    thunk_gl_uniform4fv => "glUniform4fv",
    thunk_gl_uniform1iv => "glUniform1iv",
    thunk_gl_uniform2iv => "glUniform2iv",
    thunk_gl_uniform3iv => "glUniform3iv",
    thunk_gl_uniform4iv => "glUniform4iv",
    thunk_gl_uniform1uiv => "glUniform1uiv",
    thunk_gl_uniform2uiv => "glUniform2uiv",
    thunk_gl_uniform3uiv => "glUniform3uiv",
    thunk_gl_uniform4uiv => "glUniform4uiv",
    thunk_gl_uniform_matrix2fv => "glUniformMatrix2fv",
    thunk_gl_uniform_matrix3fv => "glUniformMatrix3fv",
    thunk_gl_uniform_matrix4fv => "glUniformMatrix4fv",
    thunk_gl_uniform_matrix2x3fv => "glUniformMatrix2x3fv",
    thunk_gl_uniform_matrix3x2fv => "glUniformMatrix3x2fv",
    thunk_gl_uniform_matrix2x4fv => "glUniformMatrix2x4fv",
    thunk_gl_uniform_matrix4x2fv => "glUniformMatrix4x2fv",
    thunk_gl_uniform_matrix3x4fv => "glUniformMatrix3x4fv",
    thunk_gl_uniform_matrix4x3fv => "glUniformMatrix4x3fv",
    thunk_gl_gen_framebuffers => "glGenFramebuffers",
    thunk_gl_bind_framebuffer => "glBindFramebuffer",
    thunk_gl_delete_framebuffers => "glDeleteFramebuffers",
    thunk_gl_is_framebuffer => "glIsFramebuffer",
    thunk_gl_check_framebuffer_status => "glCheckFramebufferStatus",
    thunk_gl_framebuffer_texture2d => "glFramebufferTexture2D",
    thunk_gl_framebuffer_renderbuffer => "glFramebufferRenderbuffer",
    thunk_gl_gen_renderbuffers => "glGenRenderbuffers",
    thunk_gl_bind_renderbuffer => "glBindRenderbuffer",
    thunk_gl_delete_renderbuffers => "glDeleteRenderbuffers",
    thunk_gl_renderbuffer_storage => "glRenderbufferStorage",
    thunk_gl_renderbuffer_storage_multisample => "glRenderbufferStorageMultisample",
    thunk_gl_is_renderbuffer => "glIsRenderbuffer",
    thunk_gl_blit_framebuffer => "glBlitFramebuffer",
    thunk_gl_draw_elements => "glDrawElements",
    thunk_gl_draw_elements_base_vertex => "glDrawElementsBaseVertex",
    thunk_gl_draw_arrays => "glDrawArrays",
    thunk_gl_draw_range_elements => "glDrawRangeElements",
    thunk_gl_draw_arrays_instanced => "glDrawArraysInstanced",
    thunk_gl_draw_elements_instanced => "glDrawElementsInstanced",
    thunk_glew_init => "glewInit",
    thunk_glew_get_string => "glewGetString",
    thunk_glew_is_supported => "glewIsSupported",
    thunk_glew_get_error_string => "glewGetErrorString",
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::FlatMemory;

    fn f32_bits(value: f32) -> u64 {
        u64::from(value.to_bits())
    }

    #[test]
    fn cocos_required_symbols_all_dispatchable() {
        for name in COCOS_REQUIRED_SYMBOLS {
            let row = lookup_gl_symbol(name).unwrap_or_else(|| panic!("{name} missing"));
            assert!(
                matches!(
                    row.status,
                    GlSymbolStatus::Implemented | GlSymbolStatus::Shimmed(_)
                ),
                "{name} not dispatchable: {:?}",
                row.status
            );
            assert!(
                row.required_by_cocos2d,
                "{name} should be flagged cocos-required"
            );
        }
        let report = opengl_capability_report();
        assert!(
            report.missing_cocos_required.is_empty(),
            "{:?}",
            report.missing_cocos_required
        );
        let text = report.render();
        assert!(
            text.contains("glDrawElements") || text.contains("cocos2d"),
            "{text}"
        );
        // Tracked separately: never counted as GL gaps.
        assert_eq!(report.separate_subsystems.len(), 3);
    }

    #[test]
    fn thunk_table_matches_dispatchable_symbols() {
        for symbol in GL_SYMBOLS {
            if matches!(
                symbol.status,
                GlSymbolStatus::Implemented | GlSymbolStatus::Shimmed(_)
            ) {
                assert!(
                    GL_THUNK_TABLE.iter().any(|(name, _)| *name == symbol.name),
                    "{} dispatchable but has no thunk",
                    symbol.name
                );
            } else {
                assert!(
                    !GL_THUNK_TABLE.iter().any(|(name, _)| *name == symbol.name),
                    "{} unsupported but has a thunk",
                    symbol.name
                );
            }
        }
    }

    #[test]
    fn nearest_suggestions_point_at_real_symbols() {
        assert_eq!(
            nearest_supported_symbol("glBindTextures"),
            Some("glBindTexture")
        );
        assert_eq!(
            nearest_supported_symbol("glActiveTextures"),
            Some("glActiveTexture")
        );
        assert_eq!(nearest_supported_symbol(""), None);
        assert_eq!(nearest_supported_symbol(&"x".repeat(5000)), None);
    }

    #[test]
    fn module_classification_tracks_separate_subsystems() {
        assert_eq!(classify_module("opengl32.dll"), GlModuleClass::Opengl32);
        assert_eq!(classify_module("GLEW32.DLL"), GlModuleClass::Glew32);
        assert_eq!(
            classify_module("C:\\game\\libcocos2d.dll"),
            GlModuleClass::Cocos2d
        );
        assert!(matches!(
            classify_module("libvlc.dll"),
            GlModuleClass::TrackedSeparately(_)
        ));
        assert!(matches!(
            classify_module("mozjs-33.dll"),
            GlModuleClass::TrackedSeparately(_)
        ));
        assert!(matches!(
            classify_module("OpenAL32.dll"),
            GlModuleClass::TrackedSeparately(_)
        ));
        assert_eq!(classify_module("kernel32.dll"), GlModuleClass::Other);
    }

    #[test]
    fn cocos_render_path_state_dispatch() {
        let mut gl = GlCompat::new();
        // glActiveTexture / bad unit carries the enum.
        gl.dispatch("glActiveTexture", &[u64::from(GL_TEXTURE0 + 2)])
            .unwrap();
        assert_eq!(gl.active_texture_unit(), 2);
        let err = gl.dispatch("glActiveTexture", &[0xDEAD]).unwrap_err();
        assert_eq!(err.category, DiagCategory::InvalidEnum);
        assert_eq!(err.enum_value, Some(0xDEAD));
        assert_eq!(
            gl.dispatch("glGetError", &[]).unwrap(),
            u64::from(GL_INVALID_ENUM)
        );
        // Blend / viewport / scissor / depth mask.
        gl.dispatch("glBlendFunc", &[0x0302, 0x0303]).unwrap();
        assert!(gl.dispatch("glBlendFunc", &[0x9999, 0x0303]).is_err());
        gl.dispatch("glViewport", &[0, 0, 16, 16]).unwrap();
        gl.dispatch("glScissor", &[0, 0, 8, 8]).unwrap();
        gl.dispatch("glDepthMask", &[0]).unwrap();
        // Attrib state.
        gl.dispatch("glEnableVertexAttribArray", &[0]).unwrap();
        gl.dispatch(
            "glVertexAttribPointer",
            &[0, 2, u64::from(GL_FLOAT), 0, 0, 0],
        )
        .unwrap();
        assert!(gl.dispatch("glEnableVertexAttribArray", &[99]).is_err());
        assert!(
            gl.dispatch(
                "glVertexAttribPointer",
                &[0, 9, u64::from(GL_FLOAT), 0, 0, 0]
            )
            .is_err()
        );
        // Program + uniforms without a program faults precisely.
        assert!(gl.dispatch("glUniform1i", &[0, 1]).is_err());
        let program = gl.dispatch("glCreateProgram", &[]).unwrap();
        gl.dispatch("glUseProgram", &[program]).unwrap();
        gl.dispatch("glUniform1i", &[0, 3]).unwrap();
        gl.dispatch("glUniform1f", &[1, f32_bits(0.5)]).unwrap();
        gl.dispatch("glUniform1i", &[u64::MAX, 3]).unwrap(); // location -1: silently ignored
        // Unknown symbol: structured diag with nearest alternative.
        let err = gl.dispatch("glBindTextures", &[0, 0]).unwrap_err();
        assert_eq!(err.nearest_alternative.as_deref(), Some("glBindTexture"));
        assert!(err.to_nex_error().to_string().contains("glBindTexture"));
    }

    #[test]
    fn shader_analysis_recognises_cocos_and_rejects_outside_subset() {
        let source = b"#version 120\nuniform sampler2D u_texture;\nuniform vec4 u_color;\nattribute vec2 a_position;\nvoid main(){ gl_FragColor = texture2D(u_texture, vec2(0.0)) * u_color; }\n";
        let analysis = analyze_glsl_bytes(source);
        assert_eq!(analysis.version.as_deref(), Some("120"));
        assert!(analysis.declarations.iter().any(|d| d.name == "u_texture"));
        assert!(analysis.declarations.iter().any(|d| d.name == "a_position"));
        assert!(
            analysis.unsupported.is_empty(),
            "{:?}",
            analysis.unsupported
        );

        let bad = b"void main(){ float x = dFdx(1.0); }\n";
        let analysis = analyze_glsl_bytes(bad);
        assert_eq!(analysis.unsupported.len(), 1);
        assert_eq!(analysis.unsupported[0].token, "dFdx");
        assert!(analysis.unsupported[0].alternative.contains("slope"));

        let cocos = b"// ccPositionTextureColor\nattribute vec4 a_position;\n";
        assert_eq!(
            analyze_glsl_bytes(cocos).cocos_shader,
            Some("ccPositionTextureColor")
        );
    }

    #[test]
    fn shader_source_guest_reads_are_bounded() {
        let mut gl = GlCompat::new();
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let shader = gl
            .dispatch_with_memory("glCreateShader", &[u64::from(GL_FRAGMENT_SHADER)], &mut mem)
            .unwrap();
        // Guest layout: strings[0] entry at 0x2100 -> 0x2000 (source),
        // lengths[0] at 0x2200.
        let source = b"void main(){}";
        mem.write(0x2000, source).unwrap();
        mem.write_u64(0x2100, 0x2000).unwrap();
        mem.write_u32(0x2200, source.len() as u32).unwrap();
        gl.dispatch_with_memory("glShaderSource", &[shader, 1, 0x2100, 0x2200], &mut mem)
            .unwrap();
        gl.dispatch_with_memory("glCompileShader", &[shader], &mut mem)
            .unwrap();
        // Absurd count / unmapped pointer: structured errors, no panic.
        assert!(
            gl.dispatch_with_memory("glShaderSource", &[shader, 100_000, 0x2100, 0], &mut mem)
                .is_err()
        );
        assert!(
            gl.dispatch_with_memory("glShaderSource", &[shader, 1, 0x7777_0000, 0], &mut mem)
                .is_err()
        );
        // Oversized explicit length.
        mem.write_u32(0x2200, 0x7FFF_FFFF).unwrap();
        assert!(
            gl.dispatch_with_memory("glShaderSource", &[shader, 1, 0x2100, 0x2200], &mut mem)
                .is_err()
        );
    }

    #[test]
    fn wgl_get_proc_address_standalone_thunks() {
        let mut gl = GlCompat::new();
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        mem.write(0x2000, b"glBindTexture\0").unwrap();
        let address = gl
            .dispatch_with_memory("wglGetProcAddress", &[0x2000], &mut mem)
            .unwrap();
        assert_eq!(gl.symbol_for_thunk(address), Some("glBindTexture"));
        // Unknown name: structured error with an alternative, no panic.
        mem.write(0x2000, b"glNope\0").unwrap();
        let err = gl
            .dispatch_with_memory("wglGetProcAddress", &[0x2000], &mut mem)
            .unwrap_err();
        assert!(err.nearest_alternative.is_some());
        assert!(
            gl.dispatch_with_memory("wglGetProcAddress", &[0], &mut mem)
                .is_err()
        );
        assert!(
            gl.dispatch_with_memory("wglGetProcAddress", &[u64::MAX - 4], &mut mem)
                .is_err()
        );
    }

    #[test]
    fn golden_triangle_framebuffer_hash_is_stable() {
        fn render(gl: &mut GlCompat, mem: &mut dyn GuestMemory) {
            gl.resize_framebuffer(16, 16).unwrap();
            gl.dispatch("glViewport", &[0, 0, 16, 16]).unwrap();
            gl.dispatch(
                "glClearColor",
                &[f32_bits(0.0), f32_bits(0.0), f32_bits(1.0), f32_bits(1.0)],
            )
            .unwrap();
            gl.dispatch("glClear", &[u64::from(GL_COLOR_BUFFER_BIT)])
                .unwrap();
            let buffer = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
            gl.dispatch("glBindBuffer", &[u64::from(GL_ARRAY_BUFFER), buffer])
                .unwrap();
            // Triangle NDC in guest memory at 0x2000.
            let mut verts = Vec::new();
            for (x, y) in [(-0.5f32, -0.5f32), (0.5, -0.5), (0.0, 0.5)] {
                verts.extend_from_slice(&x.to_le_bytes());
                verts.extend_from_slice(&y.to_le_bytes());
            }
            mem.write(0x2000, &verts).unwrap();
            gl.dispatch_with_memory(
                "glBufferData",
                &[
                    u64::from(GL_ARRAY_BUFFER),
                    verts.len() as u64,
                    0x2000,
                    0x88E0,
                ],
                mem,
            )
            .unwrap();
            gl.dispatch(
                "glVertexAttribPointer",
                &[0, 2, u64::from(GL_FLOAT), 0, 0, 0],
            )
            .unwrap();
            gl.dispatch("glEnableVertexAttribArray", &[0]).unwrap();
            let mut indices = Vec::new();
            for index in [0u16, 1, 2] {
                indices.extend_from_slice(&index.to_le_bytes());
            }
            mem.write(0x2100, &indices).unwrap();
            let elements = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
            gl.dispatch(
                "glBindBuffer",
                &[u64::from(GL_ELEMENT_ARRAY_BUFFER), elements],
            )
            .unwrap();
            gl.dispatch_with_memory(
                "glBufferData",
                &[u64::from(GL_ELEMENT_ARRAY_BUFFER), 6, 0x2100, 0x88E0],
                mem,
            )
            .unwrap();
            gl.dispatch_with_memory(
                "glDrawElements",
                &[u64::from(GL_TRIANGLES), 3, u64::from(GL_UNSIGNED_SHORT), 0],
                mem,
            )
            .unwrap();
        }

        let mut first = GlCompat::new();
        let mut mem_first = FlatMemory::new(0x1000, 0x4000);
        render(&mut first, &mut mem_first);
        let hash = first.framebuffer_hash();
        // Centre pixel is covered by the white triangle; a corner is clear blue.
        let centre = first.framebuffer.pixel(8, 8).expect("centre in range");
        assert_eq!(
            centre & 0xFF,
            0xFF,
            "centre R should be 255 (white triangle): {centre:#x}"
        );
        let corner = first.framebuffer.pixel(0, 0).expect("corner in range");
        assert_eq!(
            (corner >> 16) & 0xFF,
            0xFF,
            "corner B should be 255 (clear blue)"
        );

        let mut second = GlCompat::new();
        let mut mem_second = FlatMemory::new(0x1000, 0x4000);
        render(&mut second, &mut mem_second);
        assert_eq!(
            second.framebuffer_hash(),
            hash,
            "golden hash must be deterministic"
        );
        let record = first.last_draw.expect("draw recorded");
        assert_eq!(record.mode, GL_TRIANGLES);
        assert_eq!(record.count, 3);
    }

    #[test]
    fn fuzz_style_inputs_never_panic() {
        // Deterministic LCG-driven mutation of a valid Cocos shader.
        let seed_source: &[u8] = b"#version 120\nuniform sampler2D u_texture;\nattribute vec4 a_position;\nvoid main(){ gl_FragColor = texture2D(u_texture, vec2(0.25)); }\n";
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u32
        };
        for _ in 0..4000 {
            let mut bytes = seed_source.to_vec();
            let mutations = (next() % 8) + 1;
            for _ in 0..mutations {
                match next() % 3 {
                    0 => {
                        if !bytes.is_empty() {
                            let at = (next() as usize) % bytes.len();
                            bytes[at] = (next() & 0xFF) as u8;
                        }
                    }
                    1 => {
                        if !bytes.is_empty() {
                            let at = (next() as usize) % bytes.len();
                            bytes.truncate(at);
                        }
                    }
                    _ => {
                        let at = (next() as usize) % (bytes.len() + 1);
                        bytes.insert(at, (next() & 0xFF) as u8);
                    }
                }
            }
            let analysis = analyze_glsl_bytes(&bytes);
            assert!(analysis.token_count <= bytes.len() + 1);
            // The size-capped validator must also be total.
            let _ = validate_shader_bytes("glShaderSource", &bytes);
            // Random binary soup through the tokenizer.
            let soup: Vec<u8> = (0..(next() % 300)).map(|_| (next() & 0xFF) as u8).collect();
            let _ = analyze_glsl_bytes(&soup);
        }
        // Oversized inputs are rejected by cap, not by panic.
        let huge = vec![b'a'; MAX_SHADER_SIZE + 1];
        assert!(validate_shader_bytes("glShaderSource", &huge).is_err());
    }
}

#[cfg(test)]
mod ph24_tests {
    use super::*;
    use nexarch_common::{FlatMemory, GuestMemory};

    fn fb(value: f32) -> u64 {
        u64::from(value.to_bits())
    }

    fn f32s_bytes(values: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn ph2_state_snapshot_and_queries() {
        let mut gl = GlCompat::new();
        gl.dispatch("glEnable", &[0x0B71]).unwrap(); // GL_DEPTH_TEST
        gl.dispatch("glCullFace", &[0x0404]).unwrap(); // GL_FRONT
        gl.dispatch("glFrontFace", &[0x0900]).unwrap(); // GL_CW
        gl.dispatch("glStencilFunc", &[0x0202, 7, 0xFF]).unwrap();
        gl.dispatch("glStencilOp", &[0x1E02, 0x1E00, 0x1E00])
            .unwrap();
        gl.dispatch("glStencilMaskSeparate", &[0x0405, 0x0F])
            .unwrap();
        gl.dispatch("glBlendEquationSeparate", &[0x8006, 0x8008])
            .unwrap();
        gl.dispatch("glBlendColor", &[fb(0.25), fb(0.5), fb(0.75), fb(1.0)])
            .unwrap();
        gl.dispatch("glDepthRangef", &[fb(0.0), fb(0.5)]).unwrap();
        gl.dispatch("glPolygonMode", &[0x0408, 0x1B02]).unwrap();
        gl.dispatch("glEnablei", &[0x0BE2, 3]).unwrap();

        assert_eq!(gl.cull_face, 0x0404);
        assert_eq!(gl.front_face, 0x0900);
        assert_eq!(gl.stencil_func, 0x0202);
        assert_eq!(gl.stencil_ref, 7);
        assert_eq!(gl.stencil_op, [0x1E02, 0x1E00, 0x1E00]);
        assert_eq!(gl.stencil_write_mask_back, 0x0F);
        assert_eq!(gl.blend_equation_alpha, 0x8008);
        assert_eq!(gl.blend_color_const, [0.25, 0.5, 0.75, 1.0]);
        assert_eq!(gl.depth_range, (0.0, 0.5));
        assert_eq!(gl.polygon_mode, 0x1B02);
        assert_eq!(gl.dispatch("glIsEnabledi", &[0x0BE2, 3]).unwrap(), 1);
        // Scalar query round-trips (host form returns the first value).
        assert_eq!(
            gl.dispatch("glGetIntegerv", &[0x0B74, 0]).unwrap(),
            u64::from(gl.depth_func)
        );
        assert_eq!(gl.dispatch("glGetIntegerv", &[0x0B45, 0]).unwrap(), 0x0404);
        // Boolean queries write one byte per value.
        let mut mem = FlatMemory::new(0x1000, 0x100);
        gl.dispatch_with_memory("glGetBooleanv", &[0x0B71, 0x1000], &mut mem)
            .unwrap();
        let mut one = [0u8; 1];
        mem.read(0x1000, &mut one).unwrap();
        assert_eq!(one, [1]);
        // Bad enums are precise structured errors.
        let err = gl.dispatch("glCullFace", &[0x9999]).unwrap_err();
        assert_eq!(err.category, DiagCategory::InvalidEnum);
        assert_eq!(
            gl.dispatch("glGetError", &[]).unwrap(),
            u64::from(GL_INVALID_ENUM)
        );
        assert!(gl.dispatch("glStencilFunc", &[0x9999, 0, 0]).is_err());
    }

    #[test]
    fn ph4_buffered_triangle_commands_path() {
        let mut gl = GlCompat::new();
        let mut mem = FlatMemory::new(0x1000, 0x8000);
        let positions = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let colors = [
            1.0f32, 0.0, 0.0, 1.0, //
            0.0, 1.0, 0.0, 1.0, //
            0.0, 0.0, 1.0, 1.0,
        ];
        mem.write(0x2000, &f32s_bytes(&positions)).unwrap();
        mem.write(0x3000, &f32s_bytes(&colors)).unwrap();
        mem.write(0x4000, &[0u8, 0, 1, 0, 2, 0]).unwrap();

        let pos_buf = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindBuffer", &[u64::from(GL_ARRAY_BUFFER), pos_buf])
            .unwrap();
        gl.dispatch_with_memory(
            "glBufferData",
            &[
                u64::from(GL_ARRAY_BUFFER),
                (positions.len() * 4) as u64,
                0x2000,
                0x88E4,
            ],
            &mut mem,
        )
        .unwrap();
        gl.dispatch(
            "glVertexAttribPointer",
            &[0, 3, u64::from(GL_FLOAT), 0, 0, 0],
        )
        .unwrap();
        gl.dispatch("glEnableVertexAttribArray", &[0]).unwrap();

        let col_buf = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindBuffer", &[u64::from(GL_ARRAY_BUFFER), col_buf])
            .unwrap();
        gl.dispatch_with_memory(
            "glBufferData",
            &[
                u64::from(GL_ARRAY_BUFFER),
                (colors.len() * 4) as u64,
                0x3000,
                0x88E4,
            ],
            &mut mem,
        )
        .unwrap();
        gl.dispatch(
            "glVertexAttribPointer",
            &[2, 4, u64::from(GL_FLOAT), 0, 0, 0],
        )
        .unwrap();
        gl.dispatch("glEnableVertexAttribArray", &[2]).unwrap();

        let commands = gl
            .draw_arrays_commands("glDrawArrays", GL_TRIANGLES, 0, 3)
            .unwrap();
        assert_eq!(commands.len(), 1);
        match &commands[0] {
            nexarch_graphics::D3DCommand::DrawTriangles {
                vertices,
                indices,
                material,
                texture,
            } => {
                assert_eq!(indices, &vec![0, 1, 2]);
                assert_eq!(*material, 5); // LitVtxColor
                assert_eq!(*texture, None);
                assert_eq!(vertices[1].position.y, 0.0);
                assert_eq!(vertices[1].position.x, 1.0);
                assert_eq!(vertices[2].position.y, 1.0);
                assert_eq!(vertices[0].color.r, 255);
                assert_eq!(vertices[1].color.g, 255);
                assert_eq!(vertices[2].color.b, 255);
            }
            other => panic!("expected DrawTriangles, got {other:?}"),
        }

        // Indexed form through the VAO element buffer.
        let elem_buf = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl.dispatch(
            "glBindBuffer",
            &[u64::from(GL_ELEMENT_ARRAY_BUFFER), elem_buf],
        )
        .unwrap();
        gl.dispatch_with_memory(
            "glBufferData",
            &[u64::from(GL_ELEMENT_ARRAY_BUFFER), 6, 0x4000, 0x88E4],
            &mut mem,
        )
        .unwrap();
        let commands = gl
            .draw_elements_commands("glDrawElements", GL_TRIANGLES, 3, GL_UNSIGNED_SHORT, 0, 0)
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            commands[0],
            nexarch_graphics::D3DCommand::DrawTriangles { .. }
        ));
        // Points have no command lowering (precise diagnostic).
        assert!(
            gl.draw_arrays_commands("glDrawArrays", GL_POINTS, 0, 3)
                .is_err()
        );
    }

    #[test]
    fn ph4_separate_formats_and_normalized_decode() {
        // Interleaved via glVertexAttribFormat/glBindVertexBuffer.
        let mut gl = GlCompat::new();
        let mut mem = FlatMemory::new(0x1000, 0x8000);
        let interleaved = [
            0.0f32, 0.0, 0.0, 0.0, 0.0, //
            1.0, 0.0, 0.0, 0.0, 1.0, //
            0.0, 1.0, 0.0, 1.0, 0.0,
        ];
        mem.write(0x2000, &f32s_bytes(&interleaved)).unwrap();
        let buf = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindBuffer", &[u64::from(GL_ARRAY_BUFFER), buf])
            .unwrap();
        gl.dispatch_with_memory(
            "glBufferData",
            &[
                u64::from(GL_ARRAY_BUFFER),
                (interleaved.len() * 4) as u64,
                0x2000,
                0x88E4,
            ],
            &mut mem,
        )
        .unwrap();
        gl.dispatch("glVertexAttribFormat", &[0, 3, u64::from(GL_FLOAT), 0, 0])
            .unwrap();
        gl.dispatch("glVertexAttribBinding", &[0, 0]).unwrap();
        gl.dispatch("glVertexAttribFormat", &[1, 2, u64::from(GL_FLOAT), 0, 12])
            .unwrap();
        gl.dispatch("glVertexAttribBinding", &[1, 0]).unwrap();
        gl.dispatch("glBindVertexBuffer", &[0, buf, 0, 20]).unwrap();
        gl.dispatch("glEnableVertexAttribArray", &[0]).unwrap();
        gl.dispatch("glEnableVertexAttribArray", &[1]).unwrap();
        let commands = gl
            .draw_arrays_commands("glDrawArrays", GL_TRIANGLES, 0, 3)
            .unwrap();
        match &commands[0] {
            nexarch_graphics::D3DCommand::DrawTriangles { vertices, .. } => {
                assert_eq!(vertices[1].position.x, 1.0);
                assert_eq!(vertices[1].uv, gfx_core::Vec2::new(0.0, 1.0));
                assert_eq!(vertices[2].position.y, 1.0);
                assert_eq!(vertices[2].uv, gfx_core::Vec2::new(1.0, 0.0));
            }
            other => panic!("expected DrawTriangles, got {other:?}"),
        }

        // Normalized BYTE positions decode to [-1, 1].
        let mut gl2 = GlCompat::new();
        let mut mem2 = FlatMemory::new(0x1000, 0x4000);
        let bytes: [i8; 9] = [-128, 127, 0, 127, -128, 0, 0, 0, 127];
        let raw: Vec<u8> = bytes.iter().map(|b| *b as u8).collect();
        mem2.write(0x2000, &raw).unwrap();
        let buf = gl2.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl2.dispatch("glBindBuffer", &[u64::from(GL_ARRAY_BUFFER), buf])
            .unwrap();
        gl2.dispatch_with_memory(
            "glBufferData",
            &[u64::from(GL_ARRAY_BUFFER), 9, 0x2000, 0x88E4],
            &mut mem2,
        )
        .unwrap();
        gl2.dispatch("glVertexAttribPointer", &[0, 3, 0x1400, 1, 0, 0])
            .unwrap();
        gl2.dispatch("glEnableVertexAttribArray", &[0]).unwrap();
        let commands = gl2
            .draw_arrays_commands("glDrawArrays", GL_TRIANGLES, 0, 3)
            .unwrap();
        match &commands[0] {
            nexarch_graphics::D3DCommand::DrawTriangles { vertices, .. } => {
                assert_eq!(vertices[0].position.x, -1.0);
                assert_eq!(vertices[0].position.y, 1.0);
                assert_eq!(vertices[2].position.z, 1.0);
            }
            other => panic!("expected DrawTriangles, got {other:?}"),
        }
    }

    #[test]
    fn ph4_buffer_map_roundtrip_and_indexed_bindings() {
        let mut gl = GlCompat::new();
        gl.configure_string_scratch(0x8000, 0x4000);
        let mut mem = FlatMemory::new(0, 0x10000);
        mem.write(0x1000, b"hello world").unwrap();
        let buf = gl.dispatch("glGenBuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindBuffer", &[u64::from(GL_ARRAY_BUFFER), buf])
            .unwrap();
        gl.dispatch_with_memory(
            "glBufferData",
            &[u64::from(GL_ARRAY_BUFFER), 11, 0x1000, 0x88EA],
            &mut mem,
        )
        .unwrap();
        // Indexed bindings.
        gl.dispatch("glBindBufferBase", &[0x8A11, 3, buf]).unwrap();
        gl.dispatch("glBindBufferRange", &[0x8A11, 4, 0, 5, buf])
            .unwrap();
        assert_eq!(
            gl.indexed_buffers.get(&(0x8A11, 3)),
            Some(&(buf as u32, 0, 0))
        );
        assert!(
            gl.dispatch("glBindBufferRange", &[0x8A11, 5, 0, 999, buf])
                .is_err()
        );

        let ptr = gl
            .dispatch_with_memory(
                "glMapBufferRange",
                &[u64::from(GL_ARRAY_BUFFER), 0, 5, 0x0002],
                &mut mem,
            )
            .unwrap();
        assert_ne!(ptr, 0);
        mem.write(ptr, b"HELLO").unwrap();
        // Writes through other entry points are refused while mapped.
        assert!(
            gl.dispatch_with_memory(
                "glBufferSubData",
                &[u64::from(GL_ARRAY_BUFFER), 0, 5, 0x1000],
                &mut mem,
            )
            .is_err()
        );
        gl.dispatch_with_memory(
            "glFlushMappedBufferRange",
            &[u64::from(GL_ARRAY_BUFFER), 0, 5],
            &mut mem,
        )
        .unwrap();
        assert_eq!(
            gl.dispatch_with_memory("glUnmapBuffer", &[u64::from(GL_ARRAY_BUFFER)], &mut mem)
                .unwrap(),
            1
        );
        gl.dispatch_with_memory(
            "glGetBufferSubData",
            &[u64::from(GL_ARRAY_BUFFER), 0, 11, 0x2000],
            &mut mem,
        )
        .unwrap();
        let mut out = [0u8; 11];
        mem.read(0x2000, &mut out).unwrap();
        assert_eq!(&out, b"HELLO world");
        gl.dispatch_with_memory(
            "glGetBufferParameteriv",
            &[u64::from(GL_ARRAY_BUFFER), 0x8764, 0x2100],
            &mut mem,
        )
        .unwrap();
        let mut size_bytes = [0u8; 4];
        mem.read(0x2100, &mut size_bytes).unwrap();
        assert_eq!(i32::from_le_bytes(size_bytes), 11);
    }

    #[test]
    fn ph2_fbo_status_and_samplers() {
        let mut gl = GlCompat::new();
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let fb = gl.dispatch("glGenFramebuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindFramebuffer", &[0x8D40, fb]).unwrap();
        assert_eq!(
            gl.dispatch("glCheckFramebufferStatus", &[0x8D40]).unwrap(),
            0x8CD7 // INCOMPLETE_MISSING_ATTACHMENT
        );
        let rb = gl.dispatch("glGenRenderbuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindRenderbuffer", &[0x8D41, rb]).unwrap();
        gl.dispatch("glRenderbufferStorage", &[0x8D41, 0x8058, 0, 0])
            .unwrap();
        gl.dispatch("glFramebufferRenderbuffer", &[0x8D40, 0x8CE0, 0x8D41, rb])
            .unwrap();
        assert_eq!(
            gl.dispatch("glCheckFramebufferStatus", &[0x8D40]).unwrap(),
            0x8CD6 // INCOMPLETE_ATTACHMENT (zero size)
        );
        gl.dispatch("glRenderbufferStorage", &[0x8D41, 0x8058, 64, 64])
            .unwrap();
        assert_eq!(
            gl.dispatch("glCheckFramebufferStatus", &[0x8D40]).unwrap(),
            0x8CD5 // COMPLETE
        );
        let rb2 = gl.dispatch("glGenRenderbuffers", &[1, 0]).unwrap();
        gl.dispatch("glBindRenderbuffer", &[0x8D41, rb2]).unwrap();
        gl.dispatch("glRenderbufferStorage", &[0x8D41, 0x8058, 32, 32])
            .unwrap();
        gl.dispatch("glFramebufferRenderbuffer", &[0x8D40, 0x8CE5, 0x8D41, rb2])
            .unwrap();
        assert_eq!(
            gl.dispatch("glCheckFramebufferStatus", &[0x8D40]).unwrap(),
            0x8CD9 // INCOMPLETE_DIMENSIONS
        );

        // Samplers are real objects now.
        let sampler = gl.dispatch("glGenSamplers", &[1, 0]).unwrap();
        assert_eq!(gl.dispatch("glIsSampler", &[sampler]).unwrap(), 1);
        gl.dispatch("glBindSampler", &[0, sampler]).unwrap();
        assert_eq!(gl.sampler_units[0] as u64, sampler);
        gl.dispatch("glSamplerParameteri", &[sampler, 0x2800, 0x2601])
            .unwrap();
        gl.dispatch_with_memory(
            "glGetSamplerParameteriv",
            &[sampler, 0x2800, 0x2000],
            &mut mem,
        )
        .unwrap();
        let mut param = [0u8; 4];
        mem.read(0x2000, &mut param).unwrap();
        assert_eq!(i32::from_le_bytes(param), 0x2601);
        mem.write_u32(0x2100, sampler as u32).unwrap();
        gl.dispatch_with_memory("glDeleteSamplers", &[1, 0x2100], &mut mem)
            .unwrap();
        assert_eq!(gl.dispatch("glIsSampler", &[sampler]).unwrap(), 0);
    }
}
