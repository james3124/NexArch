//! DXBC (DirectX bytecode container) parsing, validation and translation to
//! `gfx_shade` material state (Milestone 3, WP3.3).
//!
//! The translator reads a `DXBC` container, walks its signature (`ISGN` /
//! `OSGN`) and shader (`SHDR`) chunks, and builds a *validated instruction
//! stream*: every instruction is checked against an opcode specification
//! (destination / source operand counts, declaration trailer words), every
//! operand token is decoded (register type, index dimension, component
//! count, write mask / swizzle, index and immediate words), and declarations
//! for inputs, outputs, constant buffers, samplers, resources and temps are
//! recorded. The validated stream is then reduced to a stable
//! [`gfx_shade::MaterialKey`] plus a [`TranslatedShader`] describing exactly
//! how the shader maps onto the CPU renderer's material variants.
//!
//! Anything outside the supported subset is rejected loudly. The detailed
//! API ([`ShaderTranslator::translate_dxbc_detailed`]) returns a
//! [`ShaderTranslationError`] whose [`ShaderDiagnostic`] names the opcode,
//! its mnemonic, the byte offset inside the `SHDR` chunk (and in the
//! container), the D3D generation and the opcode family. The legacy
//! [`ShaderTranslator::translate_dxbc`] maps that diagnostic onto
//! [`NexError`] (`Other` carrying the full message for unsupported /
//! operand-malformed shaders, `InvalidImage` / `Unsupported` statics for
//! container-level failures) so opcode and offset are never lost.
//!
//! # Supported subset (prioritised)
//!
//! * Declarations: `dcl_resource`, `dcl_constant_buffer`, `dcl_sampler`,
//!   `dcl_input*` (95..=100), `dcl_output*` (101..=103), `dcl_temps`.
//! * Arithmetic: `mov`, `add`, `sub`, `mul`, `mad`, `and`, `or`, `not`,
//!   `max`, `min`, `movc`.
//! * Dot products / lighting: `dp2`, `dp3`, `dp4`, and the legacy `lit`
//!   token carried in DXBC containers for D3D9-era lighting fixtures
//!   (SM4 compilers expand `lit` to `dp3`/`mad` sequences; accepting the
//!   token lets those fixtures reach the specular material variant).
//! * Texture: `sample` (the DX10+ `texld` equivalent) and `sample_lod`.
//! * Rasterizer output: writes whose destination is an `output` operand
//!   (or a temp matching a declared output register), `discard`, `ret`,
//!   `nop`.
//!
//! Explicitly rejected, with opcode + offset: all other control flow
//! (`break`, `call`, `if`, `loop`, `switch`, conditional return, …),
//! advanced sampling (`sample_b`, `sample_c`, `sample_d`, `sample_grad`),
//! indexable-temp declarations and operands, geometry/hull tessellation
//! declarations, compute declarations, every SM5-only opcode (>= 113),
//! and geometry / hull / domain / compute shader stages (the CPU renderer
//! has no material variant for them).
//!
//! # Operand token layout
//!
//! Operand tokens follow the DXBC operand-token packing used by the
//! fixture builders in this module:
//!
//! ```text
//! bits  0..1   index dimension (number of index words that follow)
//! bits  2..3   component selection (0=select-1, 1=select-4, 2=by-mask, 3=by-swizzle)
//! bits  4..7   write mask (x,y,z,w) for destinations
//! bits  8..15  swizzle (2 bits per component) for sources
//! bits 16..17  component count code (0=1, 1=2, 2=3, 3=4 components)
//! bits 18..19  source modifier (0=none, 1=abs, 2=neg, 3=abs-neg)
//! bits 20..21  index representation for index 1
//! bits 22..23  index representation for index 2
//! bits 24..29  operand type (`OperandType`)
//! bits 30..31  index representation for index 0
//! ```
//!
//! A register operand consumes `1 + index_dimension` words, an
//! `immediate32` operand consumes `1 + component_count` words and an
//! `immediate64` operand consumes `1 + 2 * component_count` words. The
//! total must match the instruction length declared in its token exactly
//! (plus the fixed trailer words of the few declarations that carry them);
//! a mismatch is a malformed-operand diagnostic, not a silent truncation.
//! [`operand_token`] builds tokens in this layout for fixture authors.
//!
//! # Material key layout
//!
//! ```text
//! bits 0..7    gfx_shade::Variant (Unlit / UnlitTex / Lit1 / Lit1Tex /
//!              Lit1SpecTex / LitVtxColor)
//! bits 8..15   instruction count (saturating at 255)
//! bits 16..23  low byte of the FNV-1a fingerprint of the validated stream
//!                (signatures, declarations, opcodes and operands — so
//!                sub/mul/dp/lit/discard/constant/sampler differences that
//!                have no dedicated feature bit still change the key)
//! bits 24..31  feature mask: add, mad, mov, sample, input-decl,
//!                output-decl, output-write, color-output
//! ```
//!
//! The full 64-bit fingerprint ([`TranslatedShader::fingerprint`]) plus the
//! parsed stream are the cache identity used by [`ShaderCache`]; the packed
//! key above is the 32-bit projection the renderer stores per triangle.
//! Unsupported and malformed translations are never inserted into the
//! cache (see [`ShaderCache`]).
//!
//! # Capability matrix
//!
//! [`capabilities`] / [`capability`] / [`is_supported_opcode`] describe, per
//! D3D generation and opcode family, what this translator accepts. D3D9
//! shaders are not DXBC at all (SM2/SM3 tokens are handled by the `d3d9`
//! command translator); the matrix records that explicitly instead of
//! pretending DXBC opcodes apply.

use std::collections::{HashMap, VecDeque};
use std::fmt;

use gfx_shade::{MaterialKey, Variant};
use nexarch_common::{NexError, Result};

/// `DXBC` container magic (little-endian bytes of `0x43425844`).
pub const DXBC_MAGIC: [u8; 4] = [b'D', b'X', b'B', b'C'];
/// Minimum container header length (magic + hash + revision + size + count
/// + four chunk offsets), as used by the original 4-chunk containers.
/// Real headers are `32 + 4 * chunk_count` bytes; the parser accepts both.
pub const HEADER_LEN: usize = 48;
/// Maximum number of chunks accepted in one container.
pub const MAX_CHUNKS: usize = 32;
/// Maximum number of instructions accepted in one `SHDR` chunk.
pub const MAX_INSTRUCTIONS: usize = 4096;
/// Maximum signature elements accepted per signature chunk.
pub const MAX_SIGNATURE_ELEMENTS: usize = 64;
/// Maximum semantic-name length accepted in a signature element.
pub const MAX_SEMANTIC_NAME_LEN: usize = 64;
/// Maximum operands accepted on a single instruction.
pub const MAX_OPERANDS: usize = 8;
/// Default capacity of a [`ShaderCache`] when constructed with `new`.
pub const DEFAULT_CACHE_CAPACITY: usize = 128;
/// Maximum number of recent diagnostics retained by a [`ShaderCache`].
pub const MAX_CACHED_DIAGNOSTICS: usize = 32;

/// Real DXBC opcode numbers (`D3D10_SB_OPCODE_TYPE`) used by the translator.
/// The values anchored by the original translator (`ADD` 0, `DP4` 17,
/// `MAD` 50, `MOV` 54, `NOP` 58, `SAMPLE` 69, declarations 88..=103,
/// SM5-only from 113) are preserved; the prioritised subset additions sit
/// in the same blocks (dot products before `DP4`, arithmetic around
/// `MAD`/`MOV`, the sample family after `SAMPLE`, `SUB` after it).
pub mod opcode {
    pub const ADD: u32 = 0;
    pub const AND: u32 = 1;
    pub const BREAK: u32 = 2;
    pub const CALL: u32 = 3;
    pub const CALLC: u32 = 4;
    pub const CASE: u32 = 5;
    pub const CONTINUE: u32 = 6;
    pub const CONTINUEC: u32 = 7;
    pub const CUT: u32 = 8;
    pub const DEFAULT: u32 = 9;
    /// First dot-product opcode; `DP2`/`DP3` immediately precede `DP4` (17).
    pub const DP2: u32 = 15;
    pub const DP3: u32 = 16;
    pub const DP4: u32 = 17;
    /// Per-fragment discard (pixel-shader early-out).
    pub const DISCARD: u32 = 19;
    /// Conditional / unconditional loop heads live in the 25..=31 block;
    /// named here so diagnostics can identify them.
    pub const IF: u32 = 25;
    pub const LOOP: u32 = 31;
    /// Legacy `lit` (SM2/SM3-style diffuse+specular) token accepted inside
    /// DXBC containers for lighting fixtures; see the module docs.
    pub const LIT: u32 = 42;
    pub const MAD: u32 = 50;
    pub const MAX: u32 = 51;
    pub const MIN: u32 = 52;
    pub const MOV: u32 = 54;
    pub const MOVC: u32 = 55;
    pub const MUL: u32 = 56;
    pub const NOP: u32 = 58;
    pub const NOT: u32 = 59;
    pub const OR: u32 = 60;
    pub const RET: u32 = 62;
    pub const RETC: u32 = 63;
    pub const SAMPLE: u32 = 69;
    /// `texld` is the D3D9 name for the same operation `sample` performs.
    pub const TEXLD: u32 = SAMPLE;
    pub const SAMPLE_B: u32 = 70;
    pub const SAMPLE_C: u32 = 71;
    pub const SAMPLE_C_LZ: u32 = 72;
    pub const SAMPLE_D: u32 = 73;
    pub const SAMPLE_GRAD: u32 = 74;
    pub const SAMPLE_LOD: u32 = 75;
    pub const SUB: u32 = 76;
    pub const DCL_RESOURCE: u32 = 88;
    pub const DCL_CONSTANT_BUFFER: u32 = 89;
    pub const DCL_SAMPLER: u32 = 90;
    pub const DCL_INPUT: u32 = 95;
    pub const DCL_INPUT_SGV: u32 = 96;
    pub const DCL_INPUT_SIV: u32 = 97;
    pub const DCL_INPUT_PS: u32 = 98;
    pub const DCL_INPUT_PS_SGV: u32 = 99;
    pub const DCL_INPUT_PS_SIV: u32 = 100;
    pub const DCL_OUTPUT: u32 = 101;
    pub const DCL_OUTPUT_SGV: u32 = 102;
    pub const DCL_OUTPUT_SIV: u32 = 103;
    pub const DCL_TEMPS: u32 = 104;
    pub const DCL_INDEXABLE_TEMP: u32 = 105;
    pub const DCL_INDEX_RANGE: u32 = 106;
    pub const DCL_GS_OUTPUT_PRIMITIVE_TOPOLOGY: u32 = 107;
    pub const DCL_GS_INSTANCE_COUNT: u32 = 108;
    /// SM4 integer arithmetic (already in the SM4 opcode space).
    pub const IADD: u32 = 30;
    pub const IMUL: u32 = 38;
    /// SM5 compute subset executed by the windows-layer CS interpreter.
    pub const DCL_THREAD_GROUP: u32 = 155;
    pub const DCL_UAV_RAW: u32 = 157;
    pub const DCL_RESOURCE_RAW: u32 = 161;
    pub const LD_RAW: u32 = 165;
    pub const STORE_RAW: u32 = 166;
    /// SM5 typed UAV access and atomics (windows-layer CS interpreter).
    pub const DCL_UAV_TYPED: u32 = 156;
    pub const LD_UAV_TYPED: u32 = 163;
    pub const STORE_UAV_TYPED: u32 = 164;
    pub const ATOMIC_AND: u32 = 169;
    pub const ATOMIC_OR: u32 = 170;
    pub const ATOMIC_XOR: u32 = 171;
    pub const ATOMIC_CMP_STORE: u32 = 172;
    pub const ATOMIC_IADD: u32 = 173;
    pub const ATOMIC_IMAX: u32 = 174;
    pub const ATOMIC_IMIN: u32 = 175;
    pub const ATOMIC_UMAX: u32 = 176;
    pub const ATOMIC_UMIN: u32 = 177;
    /// Stream-output emit/cut (geometry shaders).
    pub const EMIT_STREAM: u32 = 117;
    pub const CUT_STREAM: u32 = 118;
    /// First D3D11/SM5-only opcode; everything from here up is out of scope
    /// for the CPU material translator.
    pub const D3D11_FIRST: u32 = 113;
}

/// Stable mnemonic for an opcode value (`"unknown"` outside the table).
#[must_use]
pub const fn opcode_name(opcode_value: u32) -> &'static str {
    match opcode_value {
        opcode::ADD => "add",
        opcode::IADD => "iadd",
        opcode::IMUL => "imul",
        opcode::DCL_THREAD_GROUP => "dcl_thread_group",
        opcode::DCL_UAV_RAW => "dcl_uav_raw",
        opcode::DCL_RESOURCE_RAW => "dcl_resource_raw",
        opcode::LD_RAW => "ld_raw",
        opcode::STORE_RAW => "store_raw",
        opcode::DCL_UAV_TYPED => "dcl_uav_typed",
        opcode::LD_UAV_TYPED => "ld_uav_typed",
        opcode::STORE_UAV_TYPED => "store_uav_typed",
        opcode::ATOMIC_AND => "atomic_and",
        opcode::ATOMIC_OR => "atomic_or",
        opcode::ATOMIC_XOR => "atomic_xor",
        opcode::ATOMIC_CMP_STORE => "atomic_cmp_store",
        opcode::ATOMIC_IADD => "atomic_iadd",
        opcode::ATOMIC_IMAX => "atomic_imax",
        opcode::ATOMIC_IMIN => "atomic_imin",
        opcode::ATOMIC_UMAX => "atomic_umax",
        opcode::ATOMIC_UMIN => "atomic_umin",
        opcode::EMIT_STREAM => "emit_stream",
        opcode::CUT_STREAM => "cut_stream",
        opcode::AND => "and",
        opcode::BREAK => "break",
        opcode::CALL => "call",
        opcode::CALLC => "callc",
        opcode::CASE => "case",
        opcode::CONTINUE => "continue",
        opcode::CONTINUEC => "continuec",
        opcode::CUT => "cut",
        opcode::DEFAULT => "default",
        opcode::DP2 => "dp2",
        opcode::DP3 => "dp3",
        opcode::DP4 => "dp4",
        opcode::DISCARD => "discard",
        opcode::IF => "if",
        opcode::LOOP => "loop",
        opcode::LIT => "lit",
        opcode::MAD => "mad",
        opcode::MAX => "max",
        opcode::MIN => "min",
        opcode::MOV => "mov",
        opcode::MOVC => "movc",
        opcode::MUL => "mul",
        opcode::NOP => "nop",
        opcode::NOT => "not",
        opcode::OR => "or",
        opcode::RET => "ret",
        opcode::RETC => "retc",
        opcode::SAMPLE => "sample",
        opcode::SAMPLE_B => "sample_b",
        opcode::SAMPLE_C => "sample_c",
        opcode::SAMPLE_C_LZ => "sample_c_lz",
        opcode::SAMPLE_D => "sample_d",
        opcode::SAMPLE_GRAD => "sample_grad",
        opcode::SAMPLE_LOD => "sample_lod",
        opcode::SUB => "sub",
        opcode::DCL_RESOURCE => "dcl_resource",
        opcode::DCL_CONSTANT_BUFFER => "dcl_constant_buffer",
        opcode::DCL_SAMPLER => "dcl_sampler",
        opcode::DCL_INPUT => "dcl_input",
        opcode::DCL_INPUT_SGV => "dcl_input_sgv",
        opcode::DCL_INPUT_SIV => "dcl_input_siv",
        opcode::DCL_INPUT_PS => "dcl_input_ps",
        opcode::DCL_INPUT_PS_SGV => "dcl_input_ps_sgv",
        opcode::DCL_INPUT_PS_SIV => "dcl_input_ps_siv",
        opcode::DCL_OUTPUT => "dcl_output",
        opcode::DCL_OUTPUT_SGV => "dcl_output_sgv",
        opcode::DCL_OUTPUT_SIV => "dcl_output_siv",
        opcode::DCL_TEMPS => "dcl_temps",
        opcode::DCL_INDEXABLE_TEMP => "dcl_indexable_temp",
        opcode::DCL_INDEX_RANGE => "dcl_index_range",
        opcode::DCL_GS_OUTPUT_PRIMITIVE_TOPOLOGY => "dcl_gs_output_primitive_topology",
        opcode::DCL_GS_INSTANCE_COUNT => "dcl_gs_instance_count",
        _ => "unknown",
    }
}

/// Coarse opcode grouping used in diagnostics and the capability matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpcodeFamily {
    Arithmetic,
    DotProduct,
    Lighting,
    TextureSample,
    Declaration,
    RasterizerOutput,
    ControlFlow,
    ResourceIndexing,
    Unknown,
}

impl OpcodeFamily {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Arithmetic => "arithmetic",
            Self::DotProduct => "dot_product",
            Self::Lighting => "lighting",
            Self::TextureSample => "texture_sample",
            Self::Declaration => "declaration",
            Self::RasterizerOutput => "rasterizer_output",
            Self::ControlFlow => "control_flow",
            Self::ResourceIndexing => "resource_indexing",
            Self::Unknown => "unknown",
        }
    }
}

/// Family of an opcode value, including for opcodes this translator rejects
/// (so a rejection diagnostic can say *what kind* of thing was rejected).
#[must_use]
pub const fn opcode_family(opcode_value: u32) -> OpcodeFamily {
    match opcode_value {
        opcode::ADD
        | opcode::AND
        | opcode::SUB
        | opcode::MUL
        | opcode::MAD
        | opcode::MOV
        | opcode::MOVC
        | opcode::MAX
        | opcode::MIN
        | opcode::NOT
        | opcode::IADD
        | opcode::IMUL
        | opcode::OR => OpcodeFamily::Arithmetic,
        opcode::DP2 | opcode::DP3 | opcode::DP4 => OpcodeFamily::DotProduct,
        opcode::LIT => OpcodeFamily::Lighting,
        opcode::SAMPLE
        | opcode::SAMPLE_B
        | opcode::SAMPLE_C
        | opcode::SAMPLE_C_LZ
        | opcode::SAMPLE_D
        | opcode::SAMPLE_GRAD
        | opcode::SAMPLE_LOD => OpcodeFamily::TextureSample,
        opcode::DCL_RESOURCE
        | opcode::DCL_CONSTANT_BUFFER
        | opcode::DCL_SAMPLER
        | opcode::DCL_INPUT
        | opcode::DCL_INPUT_SGV
        | opcode::DCL_INPUT_SIV
        | opcode::DCL_INPUT_PS
        | opcode::DCL_INPUT_PS_SGV
        | opcode::DCL_INPUT_PS_SIV
        | opcode::DCL_OUTPUT
        | opcode::DCL_OUTPUT_SGV
        | opcode::DCL_OUTPUT_SIV
        | opcode::DCL_TEMPS
        | opcode::DCL_INDEXABLE_TEMP
        | opcode::DCL_INDEX_RANGE
        | opcode::DCL_GS_OUTPUT_PRIMITIVE_TOPOLOGY
        | opcode::DCL_GS_INSTANCE_COUNT
        | opcode::DCL_THREAD_GROUP
        | opcode::DCL_UAV_RAW
        | opcode::DCL_UAV_TYPED
        | opcode::DCL_RESOURCE_RAW => OpcodeFamily::Declaration,
        opcode::DISCARD | opcode::RET | opcode::NOP | opcode::EMIT_STREAM | opcode::CUT_STREAM => {
            OpcodeFamily::RasterizerOutput
        }
        opcode::BREAK
        | opcode::CALL
        | opcode::CALLC
        | opcode::CASE
        | opcode::CONTINUE
        | opcode::CONTINUEC
        | opcode::CUT
        | opcode::DEFAULT
        | opcode::IF
        | opcode::LOOP
        | opcode::RETC => OpcodeFamily::ControlFlow,
        opcode::LD_RAW
        | opcode::STORE_RAW
        | opcode::LD_UAV_TYPED
        | opcode::STORE_UAV_TYPED
        | opcode::ATOMIC_AND
        | opcode::ATOMIC_OR
        | opcode::ATOMIC_XOR
        | opcode::ATOMIC_CMP_STORE
        | opcode::ATOMIC_IADD
        | opcode::ATOMIC_IMAX
        | opcode::ATOMIC_IMIN
        | opcode::ATOMIC_UMAX
        | opcode::ATOMIC_UMIN => OpcodeFamily::ResourceIndexing,
        _ if opcode_value >= opcode::D3D11_FIRST => OpcodeFamily::Unknown,
        _ => OpcodeFamily::Unknown,
    }
}

/// D3D generation a shader belongs to, from the major version in its
/// `SHDR` version token. `Legacy` is major 0 (the token used by the
/// original synthetic fixtures, `0x0001_0000`); it follows the D3D10 rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShaderGeneration {
    /// Major version 0: pre-release / synthetic fixtures. Treated as D3D10.
    Legacy,
    /// Major version 4 (SM4, D3D10 / 10.1).
    D3D10,
    /// Major version 5 (SM5, D3D11 / 12 DXBC).
    D3D11,
    /// SM2/SM3 (D3D9). Not a DXBC generation; present so the capability
    /// matrix can state that explicitly.
    D3D9,
    /// Any other major version, carried for diagnostics.
    Unknown(u8),
}

impl ShaderGeneration {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::D3D10 => "d3d10",
            Self::D3D11 => "d3d11",
            Self::D3D9 => "d3d9",
            Self::Unknown(_) => "unknown",
        }
    }

    /// Generation whose opcode rules actually apply when checking opcodes.
    #[must_use]
    pub const fn effective(self) -> Self {
        match self {
            Self::Legacy => Self::D3D10,
            other => other,
        }
    }
}

/// Shader stage decoded from bits 16+ of the version token
/// (`D3D10_SB_STAGE` numbering: vertex 0, pixel 1, geometry 2, hull 3,
/// domain 4, compute 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShaderStage {
    Vertex,
    Pixel,
    Geometry,
    Hull,
    Domain,
    Compute,
}

impl ShaderStage {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Pixel => "pixel",
            Self::Geometry => "geometry",
            Self::Hull => "hull",
            Self::Domain => "domain",
            Self::Compute => "compute",
        }
    }

    const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Vertex),
            1 => Some(Self::Pixel),
            2 => Some(Self::Geometry),
            3 => Some(Self::Hull),
            4 => Some(Self::Domain),
            5 => Some(Self::Compute),
            _ => None,
        }
    }

    /// Whether the CPU renderer has a material mapping for this stage.
    /// Geometry/hull/domain/compute stages are parsed (so they can be
    /// named in diagnostics) and then rejected loudly.
    #[must_use]
    pub const fn supported_for_materials(self) -> bool {
        matches!(self, Self::Vertex | Self::Pixel)
    }
}

/// One row of the shader capability matrix: whether shaders of
/// `generation` may use opcodes from `family`, and why / why not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub generation: ShaderGeneration,
    pub family: OpcodeFamily,
    pub supported: bool,
    pub note: &'static str,
}

/// Capability matrix by D3D generation and opcode family.
///
/// D3D9 rows are all unsupported *for DXBC*: D3D9 pixel/vertex shaders use
/// SM2/SM3 token streams, translated by the `d3d9` command module, not by
/// this DXBC translator. The `lit` token is the one deliberate bridge: a
/// DXBC container may carry it for D3D9-era lighting fixtures.
pub static CAPABILITIES: &[Capability] = &[
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::Arithmetic,
        supported: false,
        note: "d3d9 shaders use SM2/SM3 tokens, not DXBC; see the d3d9 translator",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::DotProduct,
        supported: false,
        note: "d3d9 dot products are SM3 tokens, not DXBC",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::Lighting,
        supported: true,
        note: "legacy lit token accepted inside DXBC containers for d3d9-era lighting fixtures",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::TextureSample,
        supported: false,
        note: "d3d9 texld is an SM3 token; DXBC sample is the d3d10+ equivalent",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::Declaration,
        supported: false,
        note: "d3d9 declarations are vertex-declaration records, not dcl_* opcodes",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::RasterizerOutput,
        supported: false,
        note: "d3d9 outputs are fixed-function; DXBC rasterizer writes start at d3d10",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::ControlFlow,
        supported: false,
        note: "no DXBC control flow for d3d9",
    },
    Capability {
        generation: ShaderGeneration::D3D9,
        family: OpcodeFamily::ResourceIndexing,
        supported: false,
        note: "no indexable resources in d3d9 DXBC",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::Arithmetic,
        supported: true,
        note: "major-0 fixtures follow the d3d10 rules",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::DotProduct,
        supported: true,
        note: "major-0 fixtures follow the d3d10 rules",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::Lighting,
        supported: true,
        note: "major-0 fixtures follow the d3d10 rules",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::TextureSample,
        supported: true,
        note: "sample/sample_lod only; advanced sampling rejected",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::Declaration,
        supported: true,
        note: "input/output/constant-buffer/sampler/resource/temps declarations",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::RasterizerOutput,
        supported: true,
        note: "output writes, discard and ret",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::ControlFlow,
        supported: false,
        note: "control flow is rejected loudly with opcode and offset",
    },
    Capability {
        generation: ShaderGeneration::Legacy,
        family: OpcodeFamily::ResourceIndexing,
        supported: false,
        note: "indexable temps are rejected loudly",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::Arithmetic,
        supported: true,
        note: "mov/add/sub/mul/mad/and/or/not/max/min/movc",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::DotProduct,
        supported: true,
        note: "dp2/dp3/dp4; in a pixel shader these select lit material variants",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::Lighting,
        supported: true,
        note: "lit token (legacy fixtures) selects the specular variant",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::TextureSample,
        supported: true,
        note: "sample and sample_lod; sample_b/c/d/grad rejected",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::Declaration,
        supported: true,
        note: "dcl_input*/dcl_output*/dcl_constant_buffer/dcl_sampler/dcl_resource/dcl_temps",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::RasterizerOutput,
        supported: true,
        note: "output-operand writes, discard (preserved in the key; no gfx-shade discard variant yet), ret, nop",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::ControlFlow,
        supported: false,
        note: "break/call/if/loop/switch/conditional-ret rejected with opcode+offset",
    },
    Capability {
        generation: ShaderGeneration::D3D10,
        family: OpcodeFamily::ResourceIndexing,
        supported: false,
        note: "indexable-temp declarations and operands rejected with opcode+offset",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::Arithmetic,
        supported: true,
        note: "SM4 arithmetic subset carries over to SM5",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::DotProduct,
        supported: true,
        note: "SM4 dot products carry over to SM5",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::Lighting,
        supported: true,
        note: "lit token (legacy fixtures) selects the specular variant",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::TextureSample,
        supported: true,
        note: "sample and sample_lod; advanced sampling rejected",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::Declaration,
        supported: true,
        note: "SM4 declarations; tessellation/compute declarations rejected",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::RasterizerOutput,
        supported: true,
        note: "output writes, discard, ret, nop; geometry stage rejected",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::ControlFlow,
        supported: false,
        note: "control flow rejected with opcode+offset",
    },
    Capability {
        generation: ShaderGeneration::D3D11,
        family: OpcodeFamily::ResourceIndexing,
        supported: true,
        note: "ld_raw/store_raw UAV access for compute dispatch (windows-layer interpreter); indexable temps still rejected with opcode+offset",
    },
];

/// The full capability matrix.
#[must_use]
pub fn capabilities() -> &'static [Capability] {
    CAPABILITIES
}

/// Capability row for one (generation, family) pair, if present.
#[must_use]
pub fn capability(generation: ShaderGeneration, family: OpcodeFamily) -> Option<Capability> {
    CAPABILITIES
        .iter()
        .find(|row| row.generation == generation && row.family == family)
        .copied()
}

/// Whether `opcode_value` is in the supported subset for `generation`.
/// Legacy (major 0) follows the D3D10 rules; D3D9 has no DXBC subset
/// except the `lit` fixture token (see [`CAPABILITIES`]).
#[must_use]
pub fn is_supported_opcode(generation: ShaderGeneration, opcode_value: u32) -> bool {
    if generation.effective() == ShaderGeneration::D3D9 {
        return opcode_value == opcode::LIT;
    }
    if matches!(generation, ShaderGeneration::Unknown(_)) {
        return false;
    }
    spec_for(opcode_value).is_some()
        && capability(generation.effective(), opcode_family(opcode_value))
            .is_none_or(|row| row.supported)
}

/// Register-file type of an operand (`D3D10_SB_OPERAND_TYPE` numbering).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OperandType {
    Temp,
    Input,
    Output,
    IndexableTemp,
    Immediate32,
    Immediate64,
    Sampler,
    Resource,
    ConstantBuffer,
    ImmediateConstantBuffer,
    Label,
    InputPrimitiveId,
    OutputPrimitiveId,
    Null,
    Unknown(u32),
}

impl OperandType {
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Temp => 0,
            Self::Input => 1,
            Self::Output => 2,
            Self::IndexableTemp => 3,
            Self::Immediate32 => 4,
            Self::Immediate64 => 5,
            Self::Sampler => 6,
            Self::Resource => 7,
            Self::ConstantBuffer => 8,
            Self::ImmediateConstantBuffer => 9,
            Self::Label => 10,
            Self::InputPrimitiveId => 11,
            Self::OutputPrimitiveId => 12,
            Self::Null => 31,
            Self::Unknown(value) => value,
        }
    }

    #[must_use]
    pub const fn from_u32(value: u32) -> Self {
        match value {
            0 => Self::Temp,
            1 => Self::Input,
            2 => Self::Output,
            3 => Self::IndexableTemp,
            4 => Self::Immediate32,
            5 => Self::Immediate64,
            6 => Self::Sampler,
            7 => Self::Resource,
            8 => Self::ConstantBuffer,
            9 => Self::ImmediateConstantBuffer,
            10 => Self::Label,
            11 => Self::InputPrimitiveId,
            12 => Self::OutputPrimitiveId,
            31 => Self::Null,
            other => Self::Unknown(other),
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Temp => "temp",
            Self::Input => "input",
            Self::Output => "output",
            Self::IndexableTemp => "indexable_temp",
            Self::Immediate32 => "immediate32",
            Self::Immediate64 => "immediate64",
            Self::Sampler => "sampler",
            Self::Resource => "resource",
            Self::ConstantBuffer => "constant_buffer",
            Self::ImmediateConstantBuffer => "immediate_constant_buffer",
            Self::Label => "label",
            Self::InputPrimitiveId => "input_primitive_id",
            Self::OutputPrimitiveId => "output_primitive_id",
            Self::Null => "null",
            Self::Unknown(_) => "unknown",
        }
    }
}

/// Build an operand token in the layout documented at the top of this
/// module. `component_count` is a real count (1..=4), clamped into range;
/// `write_mask` is the x/y/z/w mask for destinations, `swizzle` the
/// packed 2-bits-per-component swizzle for sources.
#[must_use]
pub const fn operand_token(
    operand_type: OperandType,
    index_dimension: u8,
    component_count: u8,
    write_mask: u8,
    swizzle: u8,
) -> u32 {
    let components = if component_count == 0 {
        0
    } else if component_count > 4 {
        3
    } else {
        component_count - 1
    };
    let index_dimension = if index_dimension > 3 {
        3
    } else {
        index_dimension
    };
    (operand_type.as_u32() & 0x3F) << 24
        | (components as u32) << 16
        | (swizzle as u32) << 8
        | ((write_mask & 0xF) as u32) << 4
        | (index_dimension as u32)
}

/// One signature element from an `ISGN` / `OSGN` chunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureElement {
    pub name: String,
    pub semantic_index: u32,
    pub register: u32,
    /// 0 = float32, 1 = int32, 2 = uint32, 3 = float16/other (raw word).
    pub component_type: u32,
    pub stream: u32,
}

impl SignatureElement {
    /// Is this element the named semantic (case-insensitive)?
    #[must_use]
    pub fn is_semantic(&self, semantic: &str) -> bool {
        self.name.eq_ignore_ascii_case(semantic)
    }
}

/// Kind of a recorded `dcl_*` declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeclKind {
    Input,
    Output,
    ConstantBuffer,
    Sampler,
    Resource,
    Temps,
}

/// One validated `dcl_*` declaration, mapped onto renderer material state:
/// inputs/outputs come from signatures plus these register declarations,
/// constant buffers feed the lighting/material constants the CPU renderer
/// approximates with its directional light, and samplers/resources select
/// the textured variants when paired with a `sample` instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declaration {
    pub kind: DeclKind,
    pub opcode: u32,
    /// Byte offset of the instruction inside the `SHDR` chunk.
    pub offset: usize,
    /// Register index of the declared operand (0 for `dcl_temps`).
    pub register: u32,
    /// Component count declared by the operand token (4 for `dcl_temps`).
    pub components: u8,
    /// Write mask declared by the operand token.
    pub write_mask: u8,
    /// Trailer word: constant count for `dcl_constant_buffer`, temp count
    /// for `dcl_temps`, otherwise 0.
    pub extra: u32,
}

/// One decoded operand of a validated instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operand {
    pub operand_type: OperandType,
    /// Raw operand token word.
    pub token: u32,
    pub index_dimension: u8,
    /// Real component count (1..=4).
    pub components: u8,
    /// Destination write mask (x=1, y=2, z=4, w=8).
    pub write_mask: u8,
    /// Packed source swizzle (2 bits per component).
    pub swizzle: u8,
    /// Source modifier (0=none, 1=abs, 2=neg, 3=abs-neg).
    pub src_modifier: u8,
    /// Index words that followed the token (register numbers, relative
    /// indices, or — for immediates — the immediate words themselves).
    pub indices: Vec<u32>,
}

impl Operand {
    /// First index word, if any (the register number for register operands).
    #[must_use]
    pub fn register_index(&self) -> Option<u32> {
        self.indices.first().copied()
    }

    /// Is this an output (rasterizer) operand?
    #[must_use]
    pub const fn is_output(&self) -> bool {
        matches!(self.operand_type, OperandType::Output)
    }
}

/// One validated instruction of the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Byte offset of the instruction token inside the `SHDR` chunk.
    pub offset: usize,
    pub opcode: u32,
    pub mnemonic: &'static str,
    pub family: OpcodeFamily,
    /// Raw instruction token word.
    pub token: u32,
    /// Decoded operands, destination first.
    pub operands: Vec<Operand>,
    /// Fixed trailer words after the operands (declaration payloads).
    pub trailer: Vec<u32>,
}

/// The validated translation of one DXBC container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatedShader {
    /// Packed `gfx_shade::MaterialKey` bits (see module docs for layout).
    pub material_key: u32,
    pub variant: Variant,
    pub stage: ShaderStage,
    pub generation: ShaderGeneration,
    /// 64-bit FNV-1a fingerprint of version + signatures + validated
    /// instruction stream. This is the shader-cache identity: two shaders
    /// that differ in any opcode, operand, declaration, signature or
    /// constant have different fingerprints (up to hash collision).
    pub fingerprint: u64,
    pub version_token: u32,
    pub inputs: Vec<SignatureElement>,
    pub outputs: Vec<SignatureElement>,
    pub declarations: Vec<Declaration>,
    pub instructions: Vec<Instruction>,
    /// Declared temp-register count from `dcl_temps`, if present.
    pub temps: Option<u32>,
    pub instruction_count: u32,
    pub uses_sample: bool,
    pub uses_lit_opcode: bool,
    /// Dot-product lighting detected in a pixel shader (or with a normal
    /// input): `dp2`/`dp3`/`dp4`/`lit` feeding the material variant.
    pub uses_dot_lighting: bool,
    pub uses_discard: bool,
    /// A destination operand targeted `output` (or a declared output).
    pub writes_output: bool,
    pub has_color_input: bool,
    pub has_texcoord_input: bool,
    pub has_normal_input: bool,
    pub has_color_output: bool,
    pub constant_buffer_count: u32,
    pub sampler_count: u32,
    pub resource_count: u32,
    /// Whether any source operand reads constant buffer 0.
    pub reads_cb0: bool,
    /// Sorted distinct CB0 vec4 indices read by any operand (empty if none).
    pub cb0_read_indices: Vec<u32>,
}

impl TranslatedShader {
    /// The packed material key as a [`MaterialKey`].
    #[must_use]
    pub const fn key(&self) -> MaterialKey {
        MaterialKey(self.material_key)
    }
}

/// What kind of failure a translation hit. Mirrors the `NexError` mapping
/// in [`ShaderTranslationError::into_nex_error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiagnosticKind {
    /// Container structure is malformed (magic, sizes, chunk table, …).
    MalformedContainer,
    /// `SHDR` structure is malformed (truncated instruction, bad version).
    MalformedShader,
    /// An instruction's operands do not match its opcode specification.
    MalformedOperand,
    /// A well-formed opcode outside the supported subset.
    UnsupportedOpcode,
    /// A well-formed declaration outside the supported subset.
    UnsupportedDeclaration,
    /// A resource pattern (indexable temp, advanced sampler, …) the CPU
    /// renderer cannot represent.
    UnsupportedResource,
    /// Shader stage with no material mapping (geometry/hull/domain/compute).
    UnsupportedStage,
    /// Shader generation with no DXBC mapping (SM6/DXIL majors, SM2/3).
    UnsupportedGeneration,
    /// A documented size/count limit was exceeded.
    LimitExceeded,
    /// No `SHDR` chunk to translate.
    MissingShader,
}

impl DiagnosticKind {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MalformedContainer => "malformed_container",
            Self::MalformedShader => "malformed_shader",
            Self::MalformedOperand => "malformed_operand",
            Self::UnsupportedOpcode => "unsupported_opcode",
            Self::UnsupportedDeclaration => "unsupported_declaration",
            Self::UnsupportedResource => "unsupported_resource",
            Self::UnsupportedStage => "unsupported_stage",
            Self::UnsupportedGeneration => "unsupported_generation",
            Self::LimitExceeded => "limit_exceeded",
            Self::MissingShader => "missing_shader",
        }
    }
}

/// A precise translation diagnostic: opcode and offsets are always present
/// when they are meaningful, never buried in prose alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderDiagnostic {
    pub kind: DiagnosticKind,
    /// Offending opcode value, when the failure is tied to an instruction.
    pub opcode: Option<u32>,
    pub mnemonic: &'static str,
    /// Byte offset inside the `SHDR` chunk (0 for container/version issues).
    pub offset: usize,
    /// Absolute byte offset in the container, when known.
    pub container_offset: Option<usize>,
    pub family: OpcodeFamily,
    pub generation: Option<ShaderGeneration>,
    pub stage: Option<ShaderStage>,
    pub message: String,
}

impl fmt::Display for ShaderDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DXBC {} at SHDR offset {} (kind={}, family={})",
            self.message,
            self.offset,
            self.kind.name(),
            self.family.name()
        )
    }
}

/// Error returned by the detailed translation APIs. Carries the structured
/// [`ShaderDiagnostic`] and converts to the legacy [`NexError`] surface
/// without losing opcode/offset for shader-level failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderTranslationError {
    pub diagnostic: ShaderDiagnostic,
}

impl ShaderTranslationError {
    #[must_use]
    pub fn diagnostic(&self) -> &ShaderDiagnostic {
        &self.diagnostic
    }

    /// Convert to the shared `NexError` type. Container-structure and
    /// missing-shader failures keep their historical `InvalidImage` /
    /// `Unsupported` statics; every shader-level failure (unsupported
    /// opcode/declaration/resource, malformed operand, stage/generation,
    /// limit) becomes `NexError::Other` carrying the full
    /// opcode-and-offset message, because `&'static str` variants cannot.
    #[must_use]
    pub fn into_nex_error(self) -> NexError {
        match self.diagnostic.kind {
            DiagnosticKind::MalformedContainer | DiagnosticKind::MalformedShader => {
                NexError::InvalidImage("DXBC: malformed container or SHDR chunk")
            }
            DiagnosticKind::MissingShader => {
                NexError::Unsupported("DXBC: no SHDR chunk to translate")
            }
            _ => NexError::Other(self.diagnostic.to_string()),
        }
    }
}

impl fmt::Display for ShaderTranslationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.diagnostic.fmt(f)
    }
}

impl std::error::Error for ShaderTranslationError {}

impl From<ShaderTranslationError> for NexError {
    fn from(error: ShaderTranslationError) -> Self {
        error.into_nex_error()
    }
}

fn diagnostic(
    kind: DiagnosticKind,
    opcode: Option<u32>,
    offset: usize,
    container_offset: Option<usize>,
    generation: Option<ShaderGeneration>,
    stage: Option<ShaderStage>,
    message: String,
) -> ShaderTranslationError {
    let family = opcode.map_or(OpcodeFamily::Unknown, opcode_family);
    ShaderTranslationError {
        diagnostic: ShaderDiagnostic {
            kind,
            opcode,
            mnemonic: opcode.map_or("unknown", opcode_name),
            offset,
            container_offset,
            family,
            generation,
            stage,
            message,
        },
    }
}

fn unsupported_opcode(
    opcode_value: u32,
    offset: usize,
    container_offset: usize,
    generation: ShaderGeneration,
    stage: ShaderStage,
) -> ShaderTranslationError {
    let (kind, why) = if opcode_value >= opcode::D3D11_FIRST {
        (
            DiagnosticKind::UnsupportedOpcode,
            "SM5/D3D11-only opcode tokens are not supported by the CPU material translator",
        )
    } else if matches!(opcode_family(opcode_value), OpcodeFamily::TextureSample) {
        (
            DiagnosticKind::UnsupportedResource,
            "advanced texture sample tokens are not supported (only sample/sample_lod map to the CPU textured variants)",
        )
    } else if matches!(
        opcode_value,
        opcode::DCL_INDEXABLE_TEMP | opcode::DCL_INDEX_RANGE
    ) {
        (
            DiagnosticKind::UnsupportedDeclaration,
            "indexable-temp declarations are not supported (the CPU renderer has no variable-indexed register file)",
        )
    } else if (opcode::DCL_GS_OUTPUT_PRIMITIVE_TOPOLOGY..=opcode::DCL_GS_INSTANCE_COUNT)
        .contains(&opcode_value)
    {
        (
            DiagnosticKind::UnsupportedDeclaration,
            "geometry/hull tessellation declarations are not supported by the CPU material translator",
        )
    } else if matches!(opcode_family(opcode_value), OpcodeFamily::ControlFlow) {
        (
            DiagnosticKind::UnsupportedOpcode,
            "control-flow opcode tokens are not supported by the CPU material translator",
        )
    } else if matches!(opcode_family(opcode_value), OpcodeFamily::Declaration) {
        (
            DiagnosticKind::UnsupportedDeclaration,
            "declaration tokens are not supported by the CPU material translator",
        )
    } else {
        (
            DiagnosticKind::UnsupportedOpcode,
            "opcode token is not in the supported subset",
        )
    };
    diagnostic(
        kind,
        Some(opcode_value),
        offset,
        Some(container_offset),
        Some(generation),
        Some(stage),
        format!(
            "unsupported opcode {} ({}) at SHDR offset {} (container offset {}): {} [generation={}, stage={}]",
            opcode_name(opcode_value),
            opcode_value,
            offset,
            container_offset,
            why,
            generation.name(),
            stage.name()
        ),
    )
}

fn malformed_operand(
    opcode_value: u32,
    offset: usize,
    container_offset: usize,
    generation: ShaderGeneration,
    stage: ShaderStage,
    detail: &str,
) -> ShaderTranslationError {
    diagnostic(
        DiagnosticKind::MalformedOperand,
        Some(opcode_value),
        offset,
        Some(container_offset),
        Some(generation),
        Some(stage),
        format!(
            "malformed operand for opcode {} ({}) at SHDR offset {} (container offset {}): {} [generation={}, stage={}]",
            opcode_name(opcode_value),
            opcode_value,
            offset,
            container_offset,
            detail,
            generation.name(),
            stage.name()
        ),
    )
}

const FNV_OFFSET_32: u32 = 0x811C_9DC5;
const FNV_PRIME_32: u32 = 0x0100_0193;
const FNV_OFFSET_64: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME_64: u64 = 0x0000_0100_0000_01B3;

fn hash_bytes_32(hash: u32, bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(hash, |h, &b| (h ^ u32::from(b)).wrapping_mul(FNV_PRIME_32))
}

fn hash_word_32(hash: u32, word: u32) -> u32 {
    hash_bytes_32(hash, &word.to_le_bytes())
}

fn hash_bytes_64(hash: u64, bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(hash, |h, &b| (h ^ u64::from(b)).wrapping_mul(FNV_PRIME_64))
}

fn hash_word_64(hash: u64, word: u32) -> u64 {
    hash_bytes_64(hash, &word.to_le_bytes())
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let array: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(array))
}

const fn align4(value: usize) -> usize {
    (value + 3) & !3
}

/// Operand-count specification for one supported opcode.
#[derive(Clone, Copy, Debug)]
struct Spec {
    dest: usize,
    src: usize,
    /// The single operand is a declaration register, not a data operand.
    decl_operand: bool,
    /// Fixed trailer words after all operands.
    trailer: usize,
}

const fn spec(dest: usize, src: usize) -> Option<Spec> {
    Some(Spec {
        dest,
        src,
        decl_operand: false,
        trailer: 0,
    })
}

/// Specification table for the supported subset; `None` means the opcode
/// is rejected (see [`unsupported_opcode`] for the diagnostic wording).
const fn spec_for(opcode_value: u32) -> Option<Spec> {
    match opcode_value {
        opcode::ADD
        | opcode::SUB
        | opcode::MUL
        | opcode::DP2
        | opcode::DP3
        | opcode::DP4
        | opcode::MAX
        | opcode::MIN
        | opcode::AND
        | opcode::IADD
        | opcode::IMUL
        | opcode::OR => spec(1, 2),
        opcode::LD_RAW | opcode::STORE_RAW => spec(1, 2),
        opcode::EMIT_STREAM | opcode::CUT_STREAM => spec(0, 1),
        opcode::LD_UAV_TYPED | opcode::STORE_UAV_TYPED => spec(1, 2),
        opcode::ATOMIC_AND
        | opcode::ATOMIC_OR
        | opcode::ATOMIC_XOR
        | opcode::ATOMIC_IADD
        | opcode::ATOMIC_IMAX
        | opcode::ATOMIC_IMIN
        | opcode::ATOMIC_UMAX
        | opcode::ATOMIC_UMIN => spec(2, 2),
        opcode::ATOMIC_CMP_STORE => spec(2, 3),
        opcode::MAD | opcode::MOVC => spec(1, 3),
        opcode::MOV | opcode::NOT => spec(1, 1),
        opcode::LIT => spec(1, 3),
        opcode::SAMPLE | opcode::SAMPLE_LOD => spec(1, 3),
        opcode::DISCARD => spec(0, 1),
        opcode::RET | opcode::NOP => spec(0, 0),
        opcode::DCL_RESOURCE
        | opcode::DCL_SAMPLER
        | opcode::DCL_INPUT
        | opcode::DCL_INPUT_SGV
        | opcode::DCL_INPUT_SIV
        | opcode::DCL_INPUT_PS
        | opcode::DCL_INPUT_PS_SGV
        | opcode::DCL_INPUT_PS_SIV
        | opcode::DCL_OUTPUT
        | opcode::DCL_OUTPUT_SGV
        | opcode::DCL_OUTPUT_SIV => Some(Spec {
            dest: 0,
            src: 0,
            decl_operand: true,
            trailer: 0,
        }),
        opcode::DCL_CONSTANT_BUFFER => Some(Spec {
            dest: 0,
            src: 0,
            decl_operand: true,
            trailer: 1,
        }),
        opcode::DCL_TEMPS => Some(Spec {
            dest: 0,
            src: 0,
            decl_operand: false,
            trailer: 1,
        }),
        opcode::DCL_THREAD_GROUP => Some(Spec {
            dest: 0,
            src: 0,
            decl_operand: false,
            trailer: 3,
        }),
        opcode::DCL_UAV_RAW | opcode::DCL_RESOURCE_RAW | opcode::DCL_UAV_TYPED => Some(Spec {
            dest: 0,
            src: 0,
            decl_operand: true,
            trailer: 0,
        }),
        _ => None,
    }
}

struct DecodedToken {
    operand_type: OperandType,
    index_dimension: u8,
    components: u8,
    write_mask: u8,
    swizzle: u8,
    src_modifier: u8,
    index_rep0: u8,
}

fn decode_token(token: u32) -> DecodedToken {
    DecodedToken {
        operand_type: OperandType::from_u32((token >> 24) & 0x3F),
        index_dimension: (token & 0x3) as u8,
        components: (((token >> 16) & 0x3) as u8) + 1,
        write_mask: ((token >> 4) & 0xF) as u8,
        swizzle: ((token >> 8) & 0xFF) as u8,
        src_modifier: ((token >> 18) & 0x3) as u8,
        index_rep0: ((token >> 30) & 0x3) as u8,
    }
}

/// Words consumed after an operand token: indices for register operands,
/// immediate payload for immediate operands.
fn operand_payload_words(decoded: &DecodedToken) -> usize {
    match decoded.operand_type {
        OperandType::Immediate32 => usize::from(decoded.components),
        OperandType::Immediate64 => usize::from(decoded.components) * 2,
        OperandType::Null => 0,
        _ => usize::from(decoded.index_dimension),
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Features {
    add: bool,
    mad: bool,
    mov: bool,
    sample: bool,
    dp2: bool,
    dp3: bool,
    dp4: bool,
    lit: bool,
    discard: bool,
    input_decl: bool,
    output_decl: bool,
    output_write: bool,
    resource_decl: bool,
    constant_buffer_decl: bool,
    sampler_decl: bool,
}

struct ParsedContainer {
    inputs: Vec<SignatureElement>,
    outputs: Vec<SignatureElement>,
    shader: Vec<u8>,
    shader_container_offset: usize,
}

/// Parse a signature chunk. Records are 20-byte headers followed by a
/// NUL-terminated, 4-byte-aligned semantic name; a `0xFFFF_FFFF` first
/// word is the end marker. A leading element-count word (SM5-style
/// signatures) is recognised when the following words look like a real
/// first record — the plain scan and the counted scan can never both
/// match a well-formed chunk, and ambiguous chunks fail as malformed
/// instead of being silently misread.
fn parse_signature(
    chunk: &[u8],
    container_offset: usize,
    generation: Option<ShaderGeneration>,
) -> std::result::Result<Vec<SignatureElement>, ShaderTranslationError> {
    let err = |detail: String| {
        diagnostic(
            DiagnosticKind::MalformedShader,
            None,
            container_offset,
            Some(container_offset),
            generation,
            None,
            format!("malformed signature chunk at container offset {container_offset}: {detail}"),
        )
    };
    let mut elements = Vec::new();
    let mut pos = counted_signature_start(chunk);
    loop {
        if pos == chunk.len() {
            break;
        }
        let remaining = chunk.len() - pos;
        if remaining < 4 {
            return Err(err(format!(
                "trailing {remaining} byte(s) after signature element {}",
                elements.len()
            )));
        }
        let Some(first_word) = u32_at(chunk, pos) else {
            return Err(err("truncated signature record".to_string()));
        };
        if first_word == u32::MAX {
            break; // DX10 end marker.
        }
        if remaining < 20 {
            return Err(err(format!(
                "signature record at chunk offset {pos} is truncated ({} of 20 bytes remain)",
                remaining
            )));
        }
        if elements.len() >= MAX_SIGNATURE_ELEMENTS {
            return Err(diagnostic(
                DiagnosticKind::LimitExceeded,
                None,
                container_offset + pos,
                Some(container_offset + pos),
                generation,
                None,
                format!(
                    "signature chunk exceeds the limit of {MAX_SIGNATURE_ELEMENTS} elements at container offset {}",
                    container_offset + pos
                ),
            ));
        }
        let name_offset = first_word as usize;
        let semantic_index = u32_at(chunk, pos + 4).unwrap_or(0);
        let register = u32_at(chunk, pos + 8).unwrap_or(0);
        let component_type = u32_at(chunk, pos + 12).unwrap_or(0);
        let stream = u32_at(chunk, pos + 16).unwrap_or(0);
        if !(20..=chunk.len()).contains(&name_offset) || name_offset < pos + 20 {
            return Err(err(format!(
                "signature element {} has name offset {name_offset} outside the chunk (length {})",
                elements.len(),
                chunk.len()
            )));
        }
        let name_bytes = &chunk[name_offset..];
        let name_end = name_bytes.iter().position(|&b| b == 0).ok_or_else(|| {
            err(format!(
                "signature element {} name is not NUL-terminated within the chunk",
                elements.len()
            ))
        })?;
        if name_end == 0 || name_end > MAX_SEMANTIC_NAME_LEN {
            return Err(err(format!(
                "signature element {} name length {name_end} is outside 1..={MAX_SEMANTIC_NAME_LEN}",
                elements.len()
            )));
        }
        let name_slice = &name_bytes[..name_end];
        if !name_slice
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
        {
            return Err(err(format!(
                "signature element {} name is not a valid semantic at chunk offset {pos}",
                elements.len()
            )));
        }
        // Semantic names are ASCII by construction (checked above).
        let name = String::from_utf8_lossy(name_slice).into_owned();
        elements.push(SignatureElement {
            name,
            semantic_index,
            register,
            component_type,
            stream,
        });
        let after_name = name_offset.saturating_add(name_end).saturating_add(1);
        pos = align4(pos.saturating_add(20).max(after_name));
        if pos > chunk.len() {
            return Err(err(format!(
                "signature element {} advances past the end of the chunk",
                elements.len() - 1
            )));
        }
    }
    Ok(elements)
}

/// Offset of the first signature record: 4 when a plausible element-count
/// word prefixes the chunk, otherwise 0. The counted form requires the
/// word at +4 to be a plausible name offset and the first name to look
/// like a semantic, so plain (uncounted) chunks whose first record has
/// semantic index 0 are never mistaken for counted ones.
fn counted_signature_start(chunk: &[u8]) -> usize {
    let Some(count) = u32_at(chunk, 0) else {
        return 0;
    };
    if count == 0 || count > MAX_SIGNATURE_ELEMENTS as u32 || chunk.len() < 24 {
        return 0;
    }
    let Some(name_offset) = u32_at(chunk, 4) else {
        return 0;
    };
    let name_offset = name_offset as usize;
    if !(24..chunk.len()).contains(&name_offset) {
        return 0;
    }
    let Some(register) = u32_at(chunk, 12) else {
        return 0;
    };
    if register > 4096 {
        return 0;
    }
    let name_bytes = &chunk[name_offset..];
    let Some(end) = name_bytes.iter().position(|&b| b == 0) else {
        return 0;
    };
    let name = &name_bytes[..end.min(name_bytes.len())];
    let looks_semantic =
        !name.is_empty() && name.iter().all(|&b| b.is_ascii_alphabetic() || b == b'_');
    if looks_semantic { 4 } else { 0 }
}

fn parse_container(code: &[u8]) -> std::result::Result<ParsedContainer, ShaderTranslationError> {
    let malformed = |detail: &str, offset: usize| {
        diagnostic(
            DiagnosticKind::MalformedContainer,
            None,
            offset,
            Some(offset),
            None,
            None,
            format!("malformed DXBC container at offset {offset}: {detail}"),
        )
    };
    if code.len() < 32 {
        return Err(malformed("container header is truncated", code.len()));
    }
    if code.get(..4) != Some(&DXBC_MAGIC[..]) {
        return Err(malformed("bad magic", 0));
    }
    let chunk_count = u32_at(code, 28).unwrap_or(0) as usize;
    if chunk_count > MAX_CHUNKS {
        return Err(diagnostic(
            DiagnosticKind::LimitExceeded,
            None,
            28,
            Some(28),
            None,
            None,
            format!(
                "DXBC container declares {chunk_count} chunks, exceeding the limit of {MAX_CHUNKS} at offset 28"
            ),
        ));
    }
    let header_len = 32usize.saturating_add(chunk_count.saturating_mul(4));
    let declared_size = u32_at(code, 24).unwrap_or(0) as usize;
    if declared_size < header_len || declared_size > code.len() {
        return Err(malformed("declared container size is out of range", 24));
    }
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut shader = None;
    let mut shader_container_offset = 0usize;
    for i in 0..chunk_count {
        let offset_word = 32 + i * 4;
        let Some(offset) = u32_at(code, offset_word) else {
            return Err(malformed("chunk offset table is truncated", offset_word));
        };
        let offset = offset as usize;
        if offset < header_len {
            return Err(malformed(
                "chunk offset points into the container header",
                offset_word,
            ));
        }
        let Some(size) = u32_at(code, offset.checked_add(4).unwrap_or(usize::MAX)) else {
            return Err(malformed("chunk header is truncated", offset));
        };
        let size = size as usize;
        let Some(data_start) = offset.checked_add(8) else {
            return Err(malformed("chunk size overflow", offset));
        };
        let Some(data_end) = data_start.checked_add(size) else {
            return Err(malformed("chunk size overflow", offset));
        };
        if data_end > declared_size || data_end > code.len() {
            return Err(malformed("chunk data runs past the container", offset));
        }
        let chunk = &code[data_start..data_end];
        match &code[offset..offset + 4] {
            b"ISGN" => {
                inputs = parse_signature(chunk, data_start, None)?;
            }
            b"OSGN" => {
                outputs = parse_signature(chunk, data_start, None)?;
            }
            b"SHDR" => {
                if shader.is_some() {
                    return Err(malformed("duplicate SHDR chunk", offset));
                }
                shader = Some(chunk.to_vec());
                shader_container_offset = data_start;
            }
            _ => {} // Unknown chunks (RDEF, STAT, …) are ignored for
                    // translation but still bound-checked above; their bytes do
                    // not enter the parsed fingerprint.
        }
    }
    let Some(shader) = shader else {
        return Err(diagnostic(
            DiagnosticKind::MissingShader,
            None,
            0,
            None,
            None,
            None,
            "DXBC container has no SHDR chunk to translate".to_string(),
        ));
    };
    Ok(ParsedContainer {
        inputs,
        outputs,
        shader,
        shader_container_offset,
    })
}

/// Decode one operand starting at `words[start]`; returns the operand and
/// the number of words consumed (token + payload).
fn decode_operand(
    words: &[u32],
    start: usize,
    opcode_value: u32,
    offset: usize,
    container_offset: usize,
    generation: ShaderGeneration,
    stage: ShaderStage,
    role: &str,
) -> std::result::Result<(Operand, usize), ShaderTranslationError> {
    let Some(&token) = words.get(start) else {
        return Err(malformed_operand(
            opcode_value,
            offset,
            container_offset,
            generation,
            stage,
            &format!("missing {role} operand token"),
        ));
    };
    let decoded = decode_token(token);
    if decoded.index_rep0 == 3 {
        return Err(malformed_operand(
            opcode_value,
            offset,
            container_offset,
            generation,
            stage,
            &format!("{role} operand uses reserved index representation 3"),
        ));
    }
    let payload = operand_payload_words(&decoded);
    let end = start + 1 + payload;
    if end > words.len() {
        return Err(malformed_operand(
            opcode_value,
            offset,
            container_offset,
            generation,
            stage,
            &format!(
                "{} operand (type {}) needs {} payload word(s) but only {} word(s) remain in the instruction",
                role,
                decoded.operand_type.name(),
                payload,
                words.len() - start - 1
            ),
        ));
    }
    let indices = words[start + 1..end].to_vec();
    Ok((
        Operand {
            operand_type: decoded.operand_type,
            token,
            index_dimension: decoded.index_dimension,
            components: decoded.components,
            write_mask: decoded.write_mask,
            swizzle: decoded.swizzle,
            src_modifier: decoded.src_modifier,
            indices,
        },
        1 + payload,
    ))
}

fn check_dest_operand(
    operand: &Operand,
    opcode_value: u32,
    offset: usize,
    container_offset: usize,
    generation: ShaderGeneration,
    stage: ShaderStage,
) -> std::result::Result<(), ShaderTranslationError> {
    match operand.operand_type {
        OperandType::Temp | OperandType::Output => Ok(()),
        // store_raw writes through a UAV (resource) operand.
        OperandType::Resource
            if matches!(
                opcode_value,
                opcode::STORE_RAW
                    | opcode::STORE_UAV_TYPED
                    | opcode::ATOMIC_AND
                    | opcode::ATOMIC_OR
                    | opcode::ATOMIC_XOR
                    | opcode::ATOMIC_CMP_STORE
                    | opcode::ATOMIC_IADD
                    | opcode::ATOMIC_IMAX
                    | opcode::ATOMIC_IMIN
                    | opcode::ATOMIC_UMAX
                    | opcode::ATOMIC_UMIN
            ) =>
        {
            Ok(())
        }
        OperandType::IndexableTemp => Err(diagnostic(
            DiagnosticKind::UnsupportedResource,
            Some(opcode_value),
            offset,
            Some(container_offset),
            Some(generation),
            Some(stage),
            format!(
                "unsupported resource pattern: destination operand of opcode {} ({}) at SHDR offset {} (container offset {}) is an indexable temp, which the CPU renderer cannot represent",
                opcode_name(opcode_value),
                opcode_value,
                offset,
                container_offset
            ),
        )),
        other => Err(malformed_operand(
            opcode_value,
            offset,
            container_offset,
            generation,
            stage,
            &format!(
                "destination operand type {} cannot be written",
                other.name()
            ),
        )),
    }
}

fn check_src_operand(
    operand: &Operand,
    position: usize,
    opcode_value: u32,
    offset: usize,
    container_offset: usize,
    generation: ShaderGeneration,
    stage: ShaderStage,
) -> std::result::Result<(), ShaderTranslationError> {
    match operand.operand_type {
        OperandType::Output | OperandType::OutputPrimitiveId => {
            return Err(malformed_operand(
                opcode_value,
                offset,
                container_offset,
                generation,
                stage,
                &format!(
                    "source operand {} has write-only type {}",
                    position,
                    operand.operand_type.name()
                ),
            ));
        }
        OperandType::IndexableTemp => {
            return Err(diagnostic(
                DiagnosticKind::UnsupportedResource,
                Some(opcode_value),
                offset,
                Some(container_offset),
                Some(generation),
                Some(stage),
                format!(
                    "unsupported resource pattern: source operand {} of opcode {} ({}) at SHDR offset {} (container offset {}) reads an indexable temp, which the CPU renderer cannot represent",
                    position,
                    opcode_name(opcode_value),
                    opcode_value,
                    offset,
                    container_offset
                ),
            ));
        }
        OperandType::Label | OperandType::Null => {
            return Err(malformed_operand(
                opcode_value,
                offset,
                container_offset,
                generation,
                stage,
                &format!(
                    "source operand {} has invalid operand type {} for a data operand",
                    position,
                    operand.operand_type.name()
                ),
            ));
        }
        _ => Ok(()),
    }
}

fn decl_kind_for(opcode_value: u32) -> DeclKind {
    match opcode_value {
        opcode::DCL_RESOURCE => DeclKind::Resource,
        opcode::DCL_CONSTANT_BUFFER => DeclKind::ConstantBuffer,
        opcode::DCL_SAMPLER => DeclKind::Sampler,
        opcode::DCL_OUTPUT | opcode::DCL_OUTPUT_SGV | opcode::DCL_OUTPUT_SIV => DeclKind::Output,
        opcode::DCL_TEMPS => DeclKind::Temps,
        _ => DeclKind::Input,
    }
}

struct ShaderParse {
    stage: ShaderStage,
    generation: ShaderGeneration,
    version_token: u32,
    instructions: Vec<Instruction>,
    declarations: Vec<Declaration>,
    features: Features,
    temps: Option<u32>,
    writes_output: bool,
    fingerprint32: u32,
    fingerprint: u64,
}

fn parse_shader(
    chunk: &[u8],
    container_offset: usize,
    inputs: &[SignatureElement],
    outputs: &[SignatureElement],
) -> std::result::Result<ShaderParse, ShaderTranslationError> {
    if chunk.len() < 4 {
        return Err(diagnostic(
            DiagnosticKind::MalformedShader,
            None,
            0,
            Some(container_offset),
            None,
            None,
            format!(
                "SHDR chunk at container offset {container_offset} is too short ({} byte(s), need a version token)",
                chunk.len()
            ),
        ));
    }
    let version_token = u32_at(chunk, 0).unwrap_or(0);
    let major = ((version_token >> 4) & 0xF) as u8;
    let stage_code = (version_token >> 16) & 0xFFFF;
    let generation = match major {
        0 => ShaderGeneration::Legacy,
        4 => ShaderGeneration::D3D10,
        5 => ShaderGeneration::D3D11,
        other => ShaderGeneration::Unknown(other),
    };
    let Some(stage) = ShaderStage::from_code(stage_code) else {
        return Err(diagnostic(
            DiagnosticKind::UnsupportedStage,
            None,
            0,
            Some(container_offset),
            Some(generation),
            None,
            format!(
                "unsupported shader stage code {stage_code} in version token {version_token:#010x} at SHDR offset 0 (container offset {container_offset})"
            ),
        ));
    };
    if matches!(generation, ShaderGeneration::Unknown(_)) {
        return Err(diagnostic(
            DiagnosticKind::UnsupportedGeneration,
            None,
            0,
            Some(container_offset),
            Some(generation),
            Some(stage),
            format!(
                "unsupported shader generation major version {major} in version token {version_token:#010x} at SHDR offset 0 (container offset {container_offset}): only DXBC SM4/SM5 (majors 4/5, plus legacy major 0 fixtures) are translated; SM6/DXIL and SM2/SM3 tokens are not DXBC"
            ),
        ));
    }
    // Geometry/hull/domain/compute stages parse too: material selection
    // falls back to Unlit for them, and execution (where implemented)
    // lives in the windows-layer CS/stream-output paths.

    let mut fingerprint32 = FNV_OFFSET_32;
    let mut fingerprint = FNV_OFFSET_64;
    fingerprint32 = hash_word_32(fingerprint32, version_token);
    fingerprint = hash_word_64(fingerprint, version_token);
    for element in inputs.iter().chain(outputs.iter()) {
        fingerprint32 = hash_bytes_32(fingerprint32, element.name.as_bytes());
        fingerprint = hash_bytes_64(fingerprint, element.name.as_bytes());
        for word in [
            element.semantic_index,
            element.register,
            element.component_type,
            element.stream,
        ] {
            fingerprint32 = hash_word_32(fingerprint32, word);
            fingerprint = hash_word_64(fingerprint, word);
        }
    }

    let mut instructions: Vec<Instruction> = Vec::new();
    let mut declarations: Vec<Declaration> = Vec::new();
    let mut features = Features::default();
    let mut temps: Option<u32> = None;
    let mut writes_output = false;
    let mut declared_outputs: Vec<u32> = Vec::new();
    let mut pos = 4usize;
    while pos < chunk.len() {
        let offset = pos;
        let abs_offset = container_offset + pos;
        if instructions.len() >= MAX_INSTRUCTIONS {
            return Err(diagnostic(
                DiagnosticKind::LimitExceeded,
                None,
                offset,
                Some(abs_offset),
                Some(generation),
                Some(stage),
                format!(
                    "SHDR chunk exceeds the limit of {MAX_INSTRUCTIONS} instructions at SHDR offset {offset} (container offset {abs_offset})"
                ),
            ));
        }
        let Some(token) = u32_at(chunk, pos) else {
            return Err(diagnostic(
                DiagnosticKind::MalformedShader,
                None,
                offset,
                Some(abs_offset),
                Some(generation),
                Some(stage),
                format!(
                    "truncated instruction token at SHDR offset {offset} (container offset {abs_offset}): {} byte(s) remain",
                    chunk.len() - pos
                ),
            ));
        };
        let opcode_value = token & 0xFFFF;
        let token_words = (((token >> 16) & 0xFF) as usize) + 1;
        let end = pos + token_words * 4;
        if end > chunk.len() {
            return Err(diagnostic(
                DiagnosticKind::MalformedShader,
                Some(opcode_value),
                offset,
                Some(abs_offset),
                Some(generation),
                Some(stage),
                format!(
                    "instruction {} ({}) at SHDR offset {} (container offset {}) declares {token_words} word(s) but runs past the SHDR chunk ({} byte(s) remain)",
                    opcode_name(opcode_value),
                    opcode_value,
                    offset,
                    abs_offset,
                    chunk.len() - pos
                ),
            ));
        }
        // Collect the instruction's words (token excluded).
        let mut words: Vec<u32> = Vec::with_capacity(token_words - 1);
        for i in 1..token_words {
            words.push(u32_at(chunk, pos + i * 4).unwrap_or(0));
        }
        fingerprint32 = hash_word_32(fingerprint32, token);
        fingerprint = hash_word_64(fingerprint, token);
        for &word in &words {
            fingerprint32 = hash_word_32(fingerprint32, word);
            fingerprint = hash_word_64(fingerprint, word);
        }

        let Some(spec) = spec_for(opcode_value) else {
            return Err(unsupported_opcode(
                opcode_value,
                offset,
                abs_offset,
                generation,
                stage,
            ));
        };
        if !is_supported_opcode(
            if generation == ShaderGeneration::Legacy {
                ShaderGeneration::D3D10
            } else {
                generation
            },
            opcode_value,
        ) {
            return Err(unsupported_opcode(
                opcode_value,
                offset,
                abs_offset,
                generation,
                stage,
            ));
        }

        // Decode operands in order: destination, then sources, or the
        // single declaration operand, then the fixed trailer words.
        let operand_total = spec.dest + spec.src + usize::from(spec.decl_operand);
        if operand_total > MAX_OPERANDS {
            return Err(malformed_operand(
                opcode_value,
                offset,
                abs_offset,
                generation,
                stage,
                "instruction has more operands than the validated-stream limit",
            ));
        }
        let mut operands: Vec<Operand> = Vec::with_capacity(operand_total);
        let mut cursor = 0usize;
        let mut roles: Vec<&'static str> = Vec::with_capacity(operand_total);
        for _ in 0..spec.dest {
            roles.push("destination");
        }
        for _ in 0..spec.src {
            roles.push("source");
        }
        if spec.decl_operand {
            roles.push("declaration");
        }
        for (index, role) in roles.iter().enumerate() {
            let (operand, consumed) = decode_operand(
                &words,
                cursor,
                opcode_value,
                offset,
                abs_offset,
                generation,
                stage,
                role,
            )?;
            cursor += consumed;
            if index < spec.dest {
                check_dest_operand(
                    &operand,
                    opcode_value,
                    offset,
                    abs_offset,
                    generation,
                    stage,
                )?;
            } else if !spec.decl_operand {
                check_src_operand(
                    &operand,
                    index - spec.dest,
                    opcode_value,
                    offset,
                    abs_offset,
                    generation,
                    stage,
                )?;
                // Sample operand positions: coord, sampler, resource.
                if matches!(opcode_value, opcode::SAMPLE | opcode::SAMPLE_LOD) {
                    let srcpos = index - spec.dest;
                    if srcpos == 1
                        && matches!(
                            operand.operand_type,
                            OperandType::Resource
                                | OperandType::ConstantBuffer
                                | OperandType::ImmediateConstantBuffer
                                | OperandType::Immediate32
                                | OperandType::Immediate64
                        )
                    {
                        return Err(malformed_operand(
                            opcode_value,
                            offset,
                            abs_offset,
                            generation,
                            stage,
                            &format!(
                                "sample sampler operand has invalid type {}",
                                operand.operand_type.name()
                            ),
                        ));
                    }
                    if srcpos == 2
                        && matches!(
                            operand.operand_type,
                            OperandType::Sampler
                                | OperandType::ConstantBuffer
                                | OperandType::ImmediateConstantBuffer
                                | OperandType::Immediate32
                                | OperandType::Immediate64
                        )
                    {
                        return Err(malformed_operand(
                            opcode_value,
                            offset,
                            abs_offset,
                            generation,
                            stage,
                            &format!(
                                "sample resource operand has invalid type {}",
                                operand.operand_type.name()
                            ),
                        ));
                    }
                }
            }
            operands.push(operand);
        }
        let remaining = words.len() - cursor;
        if remaining != spec.trailer {
            return Err(malformed_operand(
                opcode_value,
                offset,
                abs_offset,
                generation,
                stage,
                &format!(
                    "instruction carries {} word(s) after its operands but opcode {} expects exactly {} trailer word(s)",
                    remaining,
                    opcode_name(opcode_value),
                    spec.trailer
                ),
            ));
        }
        let trailer: Vec<u32> = words[cursor..].to_vec();

        // Feature + declaration recording.
        let mut instruction_writes_output = false;
        if spec.dest >= 1 {
            if let Some(dest) = operands.first() {
                let dest_register = dest.register_index().unwrap_or(0);
                if dest.is_output() || declared_outputs.contains(&dest_register) {
                    instruction_writes_output = true;
                }
            }
        }
        match opcode_value {
            opcode::ADD => features.add = true,
            opcode::MAD => features.mad = true,
            opcode::MOV => features.mov = true,
            opcode::SAMPLE | opcode::SAMPLE_LOD => features.sample = true,
            opcode::DP2 => features.dp2 = true,
            opcode::DP3 => features.dp3 = true,
            opcode::DP4 => features.dp4 = true,
            opcode::LIT => features.lit = true,
            opcode::DISCARD => features.discard = true,
            opcode::DCL_INPUT
            | opcode::DCL_INPUT_SGV
            | opcode::DCL_INPUT_SIV
            | opcode::DCL_INPUT_PS
            | opcode::DCL_INPUT_PS_SGV
            | opcode::DCL_INPUT_PS_SIV => features.input_decl = true,
            opcode::DCL_OUTPUT | opcode::DCL_OUTPUT_SGV | opcode::DCL_OUTPUT_SIV => {
                features.output_decl = true;
                if let Some(operand) = operands.first() {
                    declared_outputs.push(operand.register_index().unwrap_or(0));
                }
            }
            opcode::DCL_RESOURCE => features.resource_decl = true,
            opcode::DCL_CONSTANT_BUFFER => features.constant_buffer_decl = true,
            opcode::DCL_SAMPLER => features.sampler_decl = true,
            _ => {}
        }
        if instruction_writes_output {
            features.output_write = true;
            writes_output = true;
        }
        if spec.decl_operand || opcode_value == opcode::DCL_TEMPS {
            let (register, components, write_mask, extra) = if opcode_value == opcode::DCL_TEMPS {
                (0, 4, 0xF, trailer.first().copied().unwrap_or(0))
            } else if let Some(operand) = operands.first() {
                (
                    operand.register_index().unwrap_or(0),
                    operand.components,
                    operand.write_mask,
                    trailer.first().copied().unwrap_or(0),
                )
            } else {
                (0, 4, 0xF, 0)
            };
            if opcode_value == opcode::DCL_TEMPS {
                temps = Some(extra);
            }
            declarations.push(Declaration {
                kind: decl_kind_for(opcode_value),
                opcode: opcode_value,
                offset,
                register,
                components,
                write_mask,
                extra,
            });
        }

        instructions.push(Instruction {
            offset,
            opcode: opcode_value,
            mnemonic: opcode_name(opcode_value),
            family: opcode_family(opcode_value),
            token,
            operands,
            trailer,
        });
        pos = end;
    }

    Ok(ShaderParse {
        stage,
        generation,
        version_token,
        instructions,
        declarations,
        features,
        temps,
        writes_output,
        fingerprint32,
        fingerprint,
    })
}

fn select_variant(
    stage: ShaderStage,
    features: &Features,
    has_color_input: bool,
    has_normal_input: bool,
) -> (Variant, bool) {
    let dot = features.dp2 || features.dp3 || features.dp4;
    let lit_like =
        features.lit || (stage == ShaderStage::Pixel && dot) || (has_normal_input && dot);
    let variant = if features.sample {
        if features.lit {
            Variant::Lit1SpecTex
        } else if lit_like {
            Variant::Lit1Tex
        } else {
            Variant::UnlitTex
        }
    } else if features.lit {
        Variant::Lit1SpecTex
    } else if lit_like {
        Variant::Lit1
    } else if has_color_input {
        Variant::LitVtxColor
    } else {
        Variant::Unlit
    };
    (variant, lit_like)
}

/// Stable bytecode → material translation.
#[derive(Clone, Copy, Debug, Default)]
pub struct ShaderTranslator;

impl ShaderTranslator {
    /// Translate a DXBC blob into packed [`MaterialKey`] bits.
    ///
    /// Malformed containers produce [`NexError::InvalidImage`]; shaders
    /// outside the supported subset produce [`NexError::Other`] carrying
    /// the opcode, mnemonic, `SHDR` offset and container offset (see
    /// [`ShaderTranslationError::into_nex_error`]).
    pub fn translate_dxbc(&self, code: &[u8]) -> Result<u32> {
        match self.translate_dxbc_detailed(code) {
            Ok(translated) => Ok(translated.material_key),
            Err(error) => Err(error.into_nex_error()),
        }
    }

    /// Translate a DXBC blob into the full validated [`TranslatedShader`]:
    /// instruction stream, declarations, signature mapping and material
    /// key. Failures carry a structured [`ShaderDiagnostic`].
    pub fn translate_dxbc_detailed(
        &self,
        code: &[u8],
    ) -> std::result::Result<TranslatedShader, ShaderTranslationError> {
        let container = parse_container(code)?;
        let parsed = parse_shader(
            &container.shader,
            container.shader_container_offset,
            &container.inputs,
            &container.outputs,
        )?;
        let has_color_input = container
            .inputs
            .iter()
            .any(|element| element.is_semantic("COLOR"));
        let has_texcoord_input = container
            .inputs
            .iter()
            .any(|element| element.is_semantic("TEXCOORD"));
        let has_normal_input = container
            .inputs
            .iter()
            .any(|element| element.is_semantic("NORMAL"));
        let has_color_output = container
            .outputs
            .iter()
            .any(|element| element.is_semantic("COLOR") || element.is_semantic("SV_Target"));
        let (variant, uses_dot_lighting) = select_variant(
            parsed.stage,
            &parsed.features,
            has_color_input,
            has_normal_input,
        );
        let instruction_count = parsed.instructions.len() as u32;
        let mut flags = instruction_count.min(255);
        flags |= (parsed.fingerprint32 & 0xFF) << 8;
        let mut indicator = 0u32;
        if parsed.features.add {
            indicator |= 1 << 16;
        }
        if parsed.features.mad {
            indicator |= 1 << 17;
        }
        if parsed.features.mov {
            indicator |= 1 << 18;
        }
        if parsed.features.sample {
            indicator |= 1 << 19;
        }
        if parsed.features.input_decl {
            indicator |= 1 << 20;
        }
        if parsed.features.output_decl {
            indicator |= 1 << 21;
        }
        if parsed.features.output_write {
            indicator |= 1 << 22;
        }
        if has_color_output {
            indicator |= 1 << 23;
        }
        flags |= indicator;
        let material_key = MaterialKey::new(variant, flags & 0x00FF_FFFF).0;
        let constant_buffer_count = parsed
            .declarations
            .iter()
            .filter(|decl| decl.kind == DeclKind::ConstantBuffer)
            .count() as u32;
        let sampler_count = parsed
            .declarations
            .iter()
            .filter(|decl| decl.kind == DeclKind::Sampler)
            .count() as u32;
        let resource_count = parsed
            .declarations
            .iter()
            .filter(|decl| decl.kind == DeclKind::Resource)
            .count() as u32;
        let mut cb0_read_indices: Vec<u32> = Vec::new();
        for instruction in &parsed.instructions {
            for operand in &instruction.operands {
                if operand.operand_type == OperandType::ConstantBuffer
                    && operand.register_index() == Some(0)
                {
                    cb0_read_indices.push(operand.indices.get(1).copied().unwrap_or(0));
                }
            }
        }
        cb0_read_indices.sort_unstable();
        cb0_read_indices.dedup();
        let reads_cb0 = !cb0_read_indices.is_empty();
        Ok(TranslatedShader {
            material_key,
            variant,
            stage: parsed.stage,
            generation: parsed.generation,
            fingerprint: parsed.fingerprint,
            version_token: parsed.version_token,
            inputs: container.inputs,
            outputs: container.outputs,
            declarations: parsed.declarations,
            instructions: parsed.instructions,
            temps: parsed.temps,
            instruction_count,
            uses_sample: parsed.features.sample,
            uses_lit_opcode: parsed.features.lit,
            uses_dot_lighting,
            uses_discard: parsed.features.discard,
            writes_output: parsed.writes_output,
            has_color_input,
            has_texcoord_input,
            has_normal_input,
            has_color_output,
            constant_buffer_count,
            sampler_count,
            resource_count,
            reads_cb0,
            cb0_read_indices,
        })
    }

    /// Benchmark uncached translation of `code` over `iterations`
    /// translations. `iterations` must be non-zero. This is the shader
    /// translation benchmark hook for WP3.3 performance evidence; it does
    /// not touch any cache.
    pub fn benchmark_dxbc(
        &self,
        code: &[u8],
        iterations: u32,
    ) -> std::result::Result<ShaderBenchmark, ShaderTranslationError> {
        if iterations == 0 {
            return Err(diagnostic(
                DiagnosticKind::MalformedContainer,
                None,
                0,
                Some(0),
                None,
                None,
                "shader benchmark requires a non-zero iteration count".to_string(),
            ));
        }
        let translated = self.translate_dxbc_detailed(code)?;
        let instructions = translated.instruction_count;
        let start = std::time::Instant::now();
        let mut acc: u32 = 0;
        for _ in 0..iterations {
            let key = self.translate_dxbc(code).unwrap_or(0);
            acc = acc.wrapping_add(std::hint::black_box(key));
        }
        let elapsed_nanos = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        std::hint::black_box(acc);
        Ok(ShaderBenchmark {
            iterations,
            elapsed_nanos,
            nanos_per_translation: elapsed_nanos / u64::from(iterations),
            translations_per_second: if elapsed_nanos == 0 {
                0
            } else {
                u64::from(iterations)
                    .saturating_mul(1_000_000_000)
                    .checked_div(elapsed_nanos)
                    .unwrap_or(0)
            },
            instructions_per_translation: instructions,
            bytes_per_translation: code.len(),
        })
    }
}

/// Result of [`ShaderTranslator::benchmark_dxbc`] /
/// [`ShaderCache::benchmark_cached`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderBenchmark {
    pub iterations: u32,
    pub elapsed_nanos: u64,
    pub nanos_per_translation: u64,
    pub translations_per_second: u64,
    pub instructions_per_translation: u32,
    pub bytes_per_translation: usize,
}

/// Counters for a [`ShaderCache`]. `unsupported_rejections` and
/// `malformed_rejections` count translations that were *not* cached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaderCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub evictions: u64,
    pub unsupported_rejections: u64,
    pub malformed_rejections: u64,
    pub entries: usize,
}

/// Bounded shader-translation cache keyed first by a raw container hash
/// and then by the parsed-stream fingerprint
/// ([`TranslatedShader::fingerprint`]), so the same shader in a container
/// with a different checksum/padding still hits. Only successful
/// translations are ever inserted: unsupported and malformed shaders
/// increment the rejection counters, are recorded in
/// [`ShaderCache::diagnostics`], and are re-attempted (and re-rejected)
/// on the next call instead of being served as if valid.
pub struct ShaderCache {
    capacity: usize,
    by_parsed: HashMap<u64, TranslatedShader>,
    raw_to_parsed: HashMap<u64, u64>,
    order: VecDeque<u64>,
    stats: ShaderCacheStats,
    diagnostics: VecDeque<ShaderDiagnostic>,
}

impl Default for ShaderCache {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_CAPACITY)
    }
}

impl ShaderCache {
    /// Create a cache holding at most `capacity` translated shaders
    /// (capacity 0 caches nothing; every call is a miss).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            by_parsed: HashMap::new(),
            raw_to_parsed: HashMap::new(),
            order: VecDeque::new(),
            stats: ShaderCacheStats::default(),
            diagnostics: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[must_use]
    pub fn stats(&self) -> ShaderCacheStats {
        let mut stats = self.stats;
        stats.entries = self.by_parsed.len();
        stats
    }

    /// Recent rejection diagnostics, oldest first (bounded to
    /// [`MAX_CACHED_DIAGNOSTICS`]).
    pub fn diagnostics(&self) -> Vec<ShaderDiagnostic> {
        self.diagnostics.iter().cloned().collect()
    }

    /// Is a translation with this parsed fingerprint currently cached?
    #[must_use]
    pub fn contains_fingerprint(&self, fingerprint: u64) -> bool {
        self.by_parsed.contains_key(&fingerprint)
    }

    pub fn clear(&mut self) {
        self.by_parsed.clear();
        self.raw_to_parsed.clear();
        self.order.clear();
        self.stats = ShaderCacheStats::default();
    }

    fn record_rejection(&mut self, error: &ShaderTranslationError) {
        match error.diagnostic.kind {
            DiagnosticKind::MalformedContainer
            | DiagnosticKind::MalformedShader
            | DiagnosticKind::MalformedOperand
            | DiagnosticKind::LimitExceeded => {
                self.stats.malformed_rejections = self.stats.malformed_rejections.saturating_add(1);
            }
            _ => {
                self.stats.unsupported_rejections =
                    self.stats.unsupported_rejections.saturating_add(1);
            }
        }
        if self.diagnostics.len() >= MAX_CACHED_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(error.diagnostic.clone());
    }

    fn evict_oldest(&mut self) {
        let Some(oldest) = self.order.pop_front() else {
            return;
        };
        self.by_parsed.remove(&oldest);
        self.raw_to_parsed.retain(|_, parsed| *parsed != oldest);
        self.stats.evictions = self.stats.evictions.saturating_add(1);
    }

    /// Translate `code`, serving successful results from the cache when
    /// possible. Unsupported/malformed shaders are rejected with their
    /// diagnostic and are never cached as valid.
    pub fn translate(
        &mut self,
        code: &[u8],
    ) -> std::result::Result<TranslatedShader, ShaderTranslationError> {
        let raw_key = raw_container_key(code);
        if let Some(&parsed_key) = self.raw_to_parsed.get(&raw_key) {
            if let Some(cached) = self.by_parsed.get(&parsed_key) {
                self.stats.hits = self.stats.hits.saturating_add(1);
                return Ok(cached.clone());
            }
        }
        self.stats.misses = self.stats.misses.saturating_add(1);
        let translated = match ShaderTranslator.translate_dxbc_detailed(code) {
            Ok(translated) => translated,
            Err(error) => {
                self.record_rejection(&error);
                return Err(error);
            }
        };
        if let Some(cached) = self.by_parsed.get(&translated.fingerprint) {
            // Same validated stream under a different container wrapping.
            self.stats.hits = self.stats.hits.saturating_add(1);
            let cached = cached.clone();
            self.raw_to_parsed.insert(raw_key, translated.fingerprint);
            return Ok(cached);
        }
        if self.capacity > 0 {
            while self.by_parsed.len() >= self.capacity {
                self.evict_oldest();
                if self.order.is_empty() && !self.by_parsed.is_empty() {
                    break;
                }
            }
            self.by_parsed
                .insert(translated.fingerprint, translated.clone());
            self.raw_to_parsed.insert(raw_key, translated.fingerprint);
            self.order.push_back(translated.fingerprint);
            self.stats.insertions = self.stats.insertions.saturating_add(1);
        }
        Ok(translated)
    }

    /// Packed material key for `code`, through the cache.
    pub fn translate_key(
        &mut self,
        code: &[u8],
    ) -> std::result::Result<u32, ShaderTranslationError> {
        Ok(self.translate(code)?.material_key)
    }

    /// Benchmark cached translation (first call populates the cache).
    pub fn benchmark_cached(
        &mut self,
        code: &[u8],
        iterations: u32,
    ) -> std::result::Result<ShaderBenchmark, ShaderTranslationError> {
        if iterations == 0 {
            return Err(diagnostic(
                DiagnosticKind::MalformedContainer,
                None,
                0,
                Some(0),
                None,
                None,
                "shader benchmark requires a non-zero iteration count".to_string(),
            ));
        }
        let translated = self.translate(code)?;
        let start = std::time::Instant::now();
        let mut acc: u32 = 0;
        for _ in 0..iterations {
            match self.translate(code) {
                Ok(cached) => {
                    acc = acc.wrapping_add(std::hint::black_box(cached.material_key));
                }
                Err(error) => return Err(error),
            }
        }
        let elapsed_nanos = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        std::hint::black_box(acc);
        Ok(ShaderBenchmark {
            iterations,
            elapsed_nanos,
            nanos_per_translation: elapsed_nanos / u64::from(iterations),
            translations_per_second: if elapsed_nanos == 0 {
                0
            } else {
                u64::from(iterations)
                    .saturating_mul(1_000_000_000)
                    .checked_div(elapsed_nanos)
                    .unwrap_or(0)
            },
            instructions_per_translation: translated.instruction_count,
            bytes_per_translation: code.len(),
        })
    }
}

/// Raw cache key: FNV-1a over the whole container with the 16-byte
/// checksum field (bytes 4..20) zeroed out by skipping it, so containers
/// differing only in checksum share a raw key.
fn raw_container_key(code: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_64;
    if code.len() <= 20 {
        return hash_bytes_64(hash, code);
    }
    hash = hash_bytes_64(hash, &code[..4]);
    hash_bytes_64(hash, &code[20..])
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- fixture builders -------------------------------------------------

    fn chunk(tag: &[u8; 4], data: &[u8], out: &mut Vec<u8>) -> usize {
        let offset = out.len();
        out.extend_from_slice(tag);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        offset
    }

    fn dxbc(chunks: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let count = chunks.len();
        let header_len = (32 + count * 4).max(HEADER_LEN);
        let mut body = Vec::new();
        let mut offsets = Vec::new();
        for (tag, data) in chunks {
            offsets.push((header_len + chunk(tag, data, &mut body)) as u32);
        }
        let total = header_len + body.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&DXBC_MAGIC);
        out.extend_from_slice(&[0xAB; 16]); // checksum placeholder
        out.extend_from_slice(&5u32.to_le_bytes()); // revision
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(count as u32).to_le_bytes());
        for i in 0..count.max(4) {
            out.extend_from_slice(&offsets.get(i).copied().unwrap_or(0).to_le_bytes());
        }
        debug_assert_eq!(out.len(), header_len);
        out.extend_from_slice(&body);
        out
    }

    fn signature(name: &[u8], register: u32) -> Vec<u8> {
        signature_full(name, 0, register, 0, 3, 0)
    }

    fn signature_full(
        name: &[u8],
        semantic_index: u32,
        register: u32,
        stream: u32,
        component_type: u32,
        _pad: u32,
    ) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&0u32.to_le_bytes()); // name offset (patched)
        data.extend_from_slice(&semantic_index.to_le_bytes());
        data.extend_from_slice(&register.to_le_bytes());
        data.extend_from_slice(&component_type.to_le_bytes());
        data.extend_from_slice(&stream.to_le_bytes());
        let name_offset = data.len() as u32;
        data[0..4].copy_from_slice(&name_offset.to_le_bytes());
        data.extend_from_slice(name);
        data.push(0);
        while data.len() % 4 != 0 {
            data.push(0);
        }
        data.extend_from_slice(&u32::MAX.to_le_bytes()); // DX10 end marker
        data
    }

    /// Instruction token + words, in `extra` word form.
    fn ins(op: u32, extra: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        let header = op | ((extra.len() as u32) << 16);
        out.extend_from_slice(&header.to_le_bytes());
        for word in extra {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// A 1-indexed register operand: token + register index word.
    fn reg(operand_type: OperandType, index: u32) -> Vec<u32> {
        reg_mask(operand_type, index, 0xF)
    }

    fn reg_mask(operand_type: OperandType, index: u32, mask: u8) -> Vec<u32> {
        vec![operand_token(operand_type, 1, 4, mask, 0xE4), index]
    }

    fn dst(operand_type: OperandType, index: u32) -> Vec<u32> {
        reg(operand_type, index)
    }

    fn src(operand_type: OperandType, index: u32) -> Vec<u32> {
        reg(operand_type, index)
    }

    fn imm32(values: [f32; 4]) -> Vec<u32> {
        let mut out = vec![operand_token(OperandType::Immediate32, 0, 4, 0xF, 0xE4)];
        out.extend(values.iter().map(|v| v.to_bits()));
        out
    }

    fn concat(parts: &[Vec<u32>]) -> Vec<u32> {
        let mut out = Vec::new();
        for part in parts {
            out.extend_from_slice(part);
        }
        out
    }

    fn version_token(major: u32, stage: u32) -> u32 {
        (stage << 16) | (major << 4)
    }

    fn shader_body(instructions: &[Vec<u8>]) -> Vec<u8> {
        shader_body_version(version_token(0, 1), instructions)
    }

    fn shader_body_version(version: u32, instructions: &[Vec<u8>]) -> Vec<u8> {
        let mut body = version.to_le_bytes().to_vec();
        for instruction in instructions {
            body.extend_from_slice(instruction);
        }
        body
    }

    fn mov_to_output() -> Vec<u8> {
        ins(
            opcode::MOV,
            &concat(&[dst(OperandType::Output, 0), src(OperandType::Input, 0)]),
        )
    }

    fn translate(code: &[u8]) -> TranslatedShader {
        ShaderTranslator.translate_dxbc_detailed(code).unwrap()
    }

    // -- conformance fixtures ---------------------------------------------

    #[test]
    fn unlit_fixture_maps_to_unlit_with_output_write() {
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(opcode::DCL_INPUT_PS, &reg(OperandType::Input, 0)),
                ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
                ins(
                    opcode::MOV,
                    &concat(&[
                        dst(OperandType::Temp, 0),
                        src(OperandType::ConstantBuffer, 0),
                    ]),
                ),
                mov_to_output(),
                ins(opcode::RET, &[]),
            ]),
        )]);
        let translated = translate(&code);
        assert_eq!(translated.variant, Variant::Unlit);
        assert_eq!(translated.stage, ShaderStage::Pixel);
        assert!(translated.writes_output);
        assert_eq!(translated.instruction_count, 5);
        assert_eq!(translated.key().variant(), Variant::Unlit);
        assert_eq!(translated.material_key & 0xFF, Variant::Unlit.as_u32());
        // Legacy entry point agrees with the detailed one.
        assert_eq!(
            ShaderTranslator.translate_dxbc(&code).unwrap(),
            translated.material_key
        );
        // Feature mask: mov / sample-absent / output bits at key bits 24+.
        assert_ne!(translated.material_key & (1 << 26), 0, "mov feature bit");
        assert_eq!(translated.material_key & (1 << 27), 0, "no sample");
        assert_ne!(translated.material_key & (1 << 30), 0, "output-write bit");
    }

    #[test]
    fn cb0_read_indices_track_consumed_vec4s() {
        fn cb(index: u32) -> Vec<u32> {
            vec![
                operand_token(OperandType::ConstantBuffer, 2, 4, 0xF, 0xE4),
                0,
                index,
            ]
        }
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(opcode::DCL_INPUT_PS, &reg(OperandType::Input, 0)),
                ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
                ins(
                    opcode::MOV,
                    &concat(&[dst(OperandType::Temp, 0), cb(0)]),
                ),
                ins(
                    opcode::MUL,
                    &concat(&[dst(OperandType::Temp, 1), src(OperandType::Input, 0), cb(2)]),
                ),
                ins(
                    opcode::MOV,
                    &concat(&[dst(OperandType::Temp, 2), cb(2)]),
                ),
                ins(
                    opcode::MOV,
                    &concat(&[dst(OperandType::Output, 0), src(OperandType::Temp, 1)]),
                ),
                ins(opcode::RET, &[]),
            ]),
        )]);
        let translated = translate(&code);
        assert!(translated.reads_cb0);
        assert_eq!(translated.cb0_read_indices, vec![0, 2]);
    }

    #[test]
    fn vertex_transform_dp4_is_not_fragment_lighting() {
        // vs_4_0: dp4 does the model-view-projection transform in the
        // vertex shader; it must not select a lit fragment variant.
        let vs = version_token(4, 0);
        let code = dxbc(&[(
            *b"SHDR",
            shader_body_version(
                vs,
                &[
                    ins(opcode::DCL_INPUT, &reg(OperandType::Input, 0)),
                    ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
                    ins(
                        opcode::DP4,
                        &concat(&[
                            dst(OperandType::Temp, 0),
                            src(OperandType::Input, 0),
                            src(OperandType::ConstantBuffer, 0),
                        ]),
                    ),
                    mov_to_output(),
                    ins(opcode::RET, &[]),
                ],
            ),
        )]);
        let translated = translate(&code);
        assert_eq!(translated.stage, ShaderStage::Vertex);
        assert_eq!(translated.generation, ShaderGeneration::D3D10);
        assert_eq!(translated.variant, Variant::Unlit);
        assert!(!translated.uses_dot_lighting);
    }

    #[test]
    fn textured_fixture_maps_inputs_outputs_constants_samplers_textures() {
        let sample = ins(
            opcode::SAMPLE,
            &concat(&[
                dst(OperandType::Temp, 0),
                src(OperandType::Input, 1),
                src(OperandType::Sampler, 0),
                src(OperandType::Resource, 0),
            ]),
        );
        let code = dxbc(&[
            (*b"ISGN", signature(b"TEXCOORD", 1)),
            (*b"OSGN", signature(b"SV_Target", 0)),
            (
                *b"SHDR",
                shader_body(&[
                    ins(opcode::DCL_RESOURCE, &reg(OperandType::Resource, 0)),
                    ins(
                        opcode::DCL_CONSTANT_BUFFER,
                        &concat(&[reg(OperandType::ConstantBuffer, 0), vec![4]]),
                    ),
                    ins(opcode::DCL_SAMPLER, &reg(OperandType::Sampler, 0)),
                    ins(opcode::DCL_INPUT_PS, &reg(OperandType::Input, 1)),
                    ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
                    ins(opcode::DCL_TEMPS, &[2]),
                    sample,
                    ins(
                        opcode::MOV,
                        &concat(&[dst(OperandType::Output, 0), src(OperandType::Temp, 0)]),
                    ),
                    ins(opcode::RET, &[]),
                ]),
            ),
        ]);
        let translated = translate(&code);
        assert_eq!(translated.variant, Variant::UnlitTex);
        assert!(translated.uses_sample);
        assert!(translated.has_texcoord_input);
        assert!(translated.has_color_output);
        assert_eq!(translated.resource_count, 1);
        assert_eq!(translated.sampler_count, 1);
        assert_eq!(translated.constant_buffer_count, 1);
        assert_eq!(translated.temps, Some(2));
        let cb_decl = translated
            .declarations
            .iter()
            .find(|decl| decl.kind == DeclKind::ConstantBuffer)
            .expect("constant buffer declaration recorded");
        assert_eq!(cb_decl.extra, 4, "constant count trailer preserved");
        assert_eq!(cb_decl.register, 0);
        let resource_decl = translated
            .declarations
            .iter()
            .find(|decl| decl.kind == DeclKind::Resource)
            .expect("resource declaration recorded");
        assert_eq!(resource_decl.register, 0);
        assert_ne!(translated.material_key & (1 << 27), 0, "sample feature bit");
    }

    #[test]
    fn lit_fixture_uses_pixel_dot_product() {
        let code = dxbc(&[
            (*b"ISGN", signature(b"NORMAL", 0)),
            (*b"OSGN", signature(b"SV_Target", 0)),
            (
                *b"SHDR",
                shader_body(&[
                    ins(opcode::DCL_INPUT_PS, &reg(OperandType::Input, 0)),
                    ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
                    ins(
                        opcode::DP3,
                        &concat(&[
                            dst(OperandType::Temp, 0),
                            src(OperandType::Input, 0),
                            src(OperandType::ConstantBuffer, 0),
                        ]),
                    ),
                    ins(
                        opcode::MUL,
                        &concat(&[
                            dst(OperandType::Temp, 1),
                            src(OperandType::Temp, 0),
                            src(OperandType::ConstantBuffer, 1),
                        ]),
                    ),
                    ins(
                        opcode::MOV,
                        &concat(&[dst(OperandType::Output, 0), src(OperandType::Temp, 1)]),
                    ),
                    ins(opcode::RET, &[]),
                ]),
            ),
        ]);
        let translated = translate(&code);
        assert_eq!(translated.variant, Variant::Lit1);
        assert!(translated.uses_dot_lighting);
        assert!(translated.has_normal_input);
    }

    #[test]
    fn textured_lit_fixture_and_signature_identity() {
        let body = shader_body(&[
            ins(opcode::DCL_INPUT_PS, &reg(OperandType::Input, 0)),
            ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
            ins(
                opcode::DP4,
                &concat(&[
                    dst(OperandType::Temp, 0),
                    src(OperandType::Input, 0),
                    src(OperandType::ConstantBuffer, 0),
                ]),
            ),
            ins(
                opcode::SAMPLE,
                &concat(&[
                    dst(OperandType::Temp, 1),
                    src(OperandType::Input, 0),
                    src(OperandType::Sampler, 0),
                    src(OperandType::Resource, 0),
                ]),
            ),
            ins(opcode::RET, &[]),
        ]);
        let plain = translate(&dxbc(&[(*b"SHDR", body.clone())]));
        let signed = translate(&dxbc(&[
            (*b"ISGN", signature(b"POSITION", 0)),
            (*b"OSGN", signature(b"SV_Target", 0)),
            (*b"SHDR", body),
        ]));
        assert_eq!(plain.variant, Variant::Lit1Tex);
        assert_eq!(signed.variant, Variant::Lit1Tex);
        assert_ne!(plain.material_key, signed.material_key);
        assert_ne!(plain.fingerprint, signed.fingerprint);
        assert_ne!(plain.material_key & (1 << 27), 0, "sample feature bit");
        // Instruction count saturates into bits 8..15 of the key.
        assert_eq!(
            (plain.material_key >> 8) & 0xFF,
            plain.instruction_count.min(255)
        );
    }

    #[test]
    fn vertex_color_fixture_selects_vtx_color_variant() {
        let code = dxbc(&[
            (*b"ISGN", signature(b"COLOR", 0)),
            (
                *b"SHDR",
                shader_body(&[
                    ins(opcode::DCL_INPUT_PS, &reg(OperandType::Input, 0)),
                    ins(opcode::DCL_OUTPUT, &reg(OperandType::Output, 0)),
                    mov_to_output(),
                ]),
            ),
        ]);
        let translated = translate(&code);
        assert_eq!(translated.variant, Variant::LitVtxColor);
        assert!(translated.has_color_input);
    }

    #[test]
    fn basic_lighting_lit_token_selects_specular_variant() {
        let lit_only = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(
                    opcode::LIT,
                    &concat(&[
                        dst(OperandType::Temp, 0),
                        src(OperandType::Input, 0),
                        src(OperandType::Input, 1),
                        src(OperandType::ConstantBuffer, 0),
                    ]),
                ),
                ins(
                    opcode::MOV,
                    &concat(&[dst(OperandType::Output, 0), src(OperandType::Temp, 0)]),
                ),
            ]),
        )]);
        let translated = translate(&lit_only);
        assert_eq!(translated.variant, Variant::Lit1SpecTex);
        assert!(translated.uses_lit_opcode);
        assert!(translated.uses_dot_lighting);

        let lit_tex = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(
                    opcode::SAMPLE_LOD,
                    &concat(&[
                        dst(OperandType::Temp, 0),
                        src(OperandType::Input, 0),
                        src(OperandType::Sampler, 0),
                        src(OperandType::Resource, 0),
                    ]),
                ),
                ins(
                    opcode::LIT,
                    &concat(&[
                        dst(OperandType::Temp, 1),
                        src(OperandType::Input, 0),
                        src(OperandType::Input, 1),
                        src(OperandType::ConstantBuffer, 0),
                    ]),
                ),
            ]),
        )]);
        assert_eq!(translate(&lit_tex).variant, Variant::Lit1SpecTex);
    }

    #[test]
    fn arithmetic_subset_and_immediates_are_validated() {
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(
                    opcode::ADD,
                    &concat(&[
                        dst(OperandType::Temp, 0),
                        src(OperandType::Input, 0),
                        imm32([1.0, 2.0, 3.0, 4.0]),
                    ]),
                ),
                ins(
                    opcode::SUB,
                    &concat(&[
                        dst(OperandType::Temp, 1),
                        src(OperandType::Temp, 0),
                        src(OperandType::Input, 1),
                    ]),
                ),
                ins(
                    opcode::MAD,
                    &concat(&[
                        dst(OperandType::Temp, 2),
                        src(OperandType::Temp, 1),
                        src(OperandType::ConstantBuffer, 2),
                        src(OperandType::Input, 2),
                    ]),
                ),
                ins(
                    opcode::DP2,
                    &concat(&[
                        dst(OperandType::Temp, 3),
                        src(OperandType::Input, 0),
                        src(OperandType::Input, 1),
                    ]),
                ),
                ins(opcode::NOP, &[]),
                ins(
                    opcode::MOV,
                    &concat(&[dst(OperandType::Output, 0), src(OperandType::Temp, 2)]),
                ),
            ]),
        )]);
        let translated = translate(&code);
        assert_eq!(translated.instruction_count, 6);
        let add = &translated.instructions[0];
        assert_eq!(add.mnemonic, "add");
        assert_eq!(add.operands[2].operand_type, OperandType::Immediate32);
        assert_eq!(add.operands[2].indices.len(), 4);
        assert_eq!(add.operands[2].indices[0], 1.0f32.to_bits());
        assert_ne!(translated.material_key & (1 << 24), 0, "add feature bit");
        assert_ne!(translated.material_key & (1 << 25), 0, "mad feature bit");
    }

    #[test]
    fn discard_is_preserved_in_key_and_fingerprint() {
        let with_discard = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(opcode::DISCARD, &src(OperandType::Input, 0)),
                mov_to_output(),
            ]),
        )]);
        let without = dxbc(&[(*b"SHDR", shader_body(&[mov_to_output()]))]);
        let a = translate(&with_discard);
        let b = translate(&without);
        assert!(a.uses_discard);
        assert!(!b.uses_discard);
        assert_eq!(a.variant, b.variant);
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_ne!(
            a.material_key, b.material_key,
            "discard must change identity"
        );
        assert_eq!(a.instructions[0].family, OpcodeFamily::RasterizerOutput);
    }

    #[test]
    fn operand_token_builder_round_trips_through_decoder() {
        let token = operand_token(OperandType::Output, 1, 4, 0x9, 0xE4);
        let decoded = decode_token(token);
        assert_eq!(decoded.operand_type, OperandType::Output);
        assert_eq!(decoded.index_dimension, 1);
        assert_eq!(decoded.components, 4);
        assert_eq!(decoded.write_mask, 0x9);
        assert_eq!(decoded.swizzle, 0xE4);
        assert_eq!(operand_token(OperandType::Temp, 0, 1, 0, 0) & 0x3F, 0,);
    }

    #[test]
    fn generation_and_stage_decoding() {
        // ps_5_0 accepted (SM5 carries the SM4 subset).
        let ps5 = dxbc(&[(
            *b"SHDR",
            shader_body_version(version_token(5, 1), &[mov_to_output()]),
        )]);
        let translated = translate(&ps5);
        assert_eq!(translated.generation, ShaderGeneration::D3D11);
        assert_eq!(translated.stage, ShaderStage::Pixel);

        // Compute stage: parsed (execution lives in the windows layer).
        let compute = dxbc(&[(
            *b"SHDR",
            shader_body_version(version_token(5, 5), &[ins(opcode::RET, &[])]),
        )]);
        let translated = translate(&compute);
        assert_eq!(translated.stage, ShaderStage::Compute);
        assert_eq!(translated.instruction_count, 1);

        // Major 6 (SM6/DXIL territory) and major 3 (SM3, not DXBC) rejected.
        for major in [3u32, 6] {
            let code = dxbc(&[(
                *b"SHDR",
                shader_body_version(version_token(major, 1), &[mov_to_output()]),
            )]);
            let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
            assert_eq!(
                error.diagnostic.kind,
                DiagnosticKind::UnsupportedGeneration,
                "major {major}"
            );
        }
    }

    // -- loud rejection ----------------------------------------------------

    #[test]
    fn unsupported_control_flow_reports_opcode_and_offset() {
        // One good instruction (mov: token + 2 operand tokens + 2 indices
        // = 5 words = 20 bytes), then BREAK at SHDR offset 4 + 20 = 24.
        let good = ins(
            opcode::MOV,
            &concat(&[dst(OperandType::Temp, 0), src(OperandType::Input, 0)]),
        );
        assert_eq!(good.len(), 20);
        let code = dxbc(&[(*b"SHDR", shader_body(&[good, ins(opcode::BREAK, &[])]))]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.opcode, Some(opcode::BREAK));
        assert_eq!(error.diagnostic.mnemonic, "break");
        assert_eq!(error.diagnostic.offset, 24);
        assert_eq!(error.diagnostic.family, OpcodeFamily::ControlFlow);
        assert!(error.diagnostic.message.contains("offset 24"));
        assert!(error.diagnostic.message.contains("(2)"));
        // Legacy surface carries the same loud message.
        match ShaderTranslator.translate_dxbc(&code) {
            Err(NexError::Other(message)) => {
                assert!(message.contains("break"), "{message}");
                assert!(message.contains("offset 24"), "{message}");
            }
            other => panic!("expected Other diagnostic, got {other:?}"),
        }
        for op in [opcode::CALL, opcode::IF, opcode::LOOP, opcode::RETC] {
            let code = dxbc(&[(*b"SHDR", shader_body(&[ins(op, &[])]))]);
            let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
            assert_eq!(error.diagnostic.opcode, Some(op), "opcode {op}");
            assert_eq!(error.diagnostic.kind, DiagnosticKind::UnsupportedOpcode);
        }
    }

    #[test]
    fn unsupported_declarations_resources_and_sampling_are_loud() {
        // dcl_indexable_temp at offset 4.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(
                opcode::DCL_INDEXABLE_TEMP,
                &reg(OperandType::IndexableTemp, 0),
            )]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(
            error.diagnostic.kind,
            DiagnosticKind::UnsupportedDeclaration
        );
        assert_eq!(error.diagnostic.offset, 4);
        assert!(error.diagnostic.message.contains("dcl_indexable_temp"));

        // Advanced sampling at offset 4.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(
                opcode::SAMPLE_GRAD,
                &concat(&[
                    dst(OperandType::Temp, 0),
                    src(OperandType::Input, 0),
                    src(OperandType::Sampler, 0),
                    src(OperandType::Resource, 0),
                ]),
            )]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::UnsupportedResource);
        assert_eq!(error.diagnostic.family, OpcodeFamily::TextureSample);
        assert!(error.diagnostic.message.contains("sample_grad"));

        // SM5-only opcode.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body_version(version_token(5, 1), &[ins(opcode::D3D11_FIRST, &[])]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.opcode, Some(opcode::D3D11_FIRST));
        assert!(error.diagnostic.message.contains("113"));

        // Indexable temp as a source operand of a supported opcode.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(
                opcode::MOV,
                &concat(&[
                    dst(OperandType::Temp, 0),
                    src(OperandType::IndexableTemp, 3),
                ]),
            )]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::UnsupportedResource);
        assert!(error.diagnostic.message.contains("indexable"));
    }

    #[test]
    fn malformed_dxbc_is_rejected() {
        // Bad magic / empty / truncated header (legacy surface).
        let mut bad = dxbc(&[(*b"SHDR", shader_body(&[]))]);
        bad[0] = 0;
        assert!(matches!(
            ShaderTranslator.translate_dxbc(&bad),
            Err(NexError::InvalidImage(_))
        ));
        assert!(matches!(
            ShaderTranslator.translate_dxbc(&[]),
            Err(NexError::InvalidImage(_))
        ));
        assert!(matches!(
            ShaderTranslator.translate_dxbc(&[b'D'; 10]),
            Err(NexError::InvalidImage(_))
        ));
        // Missing SHDR.
        assert!(matches!(
            ShaderTranslator.translate_dxbc(&dxbc(&[])),
            Err(NexError::Unsupported(_))
        ));
        // Truncated container (declared size / chunk data cut).
        let mut truncated = dxbc(&[(*b"SHDR", shader_body(&[mov_to_output()]))]);
        truncated.truncate(truncated.len() - 2);
        assert!(matches!(
            ShaderTranslator.translate_dxbc(&truncated),
            Err(NexError::InvalidImage(_))
        ));

        // Instruction token runs past the SHDR chunk.
        let mut body = version_token(0, 1).to_le_bytes().to_vec();
        body.extend_from_slice(&(opcode::MOV | (7 << 16)).to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        let code = dxbc(&[(*b"SHDR", body)]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedShader);
        assert_eq!(error.diagnostic.offset, 4);

        // MOV with only a destination operand: malformed operand count.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(opcode::MOV, &dst(OperandType::Temp, 0))]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedOperand);
        assert_eq!(error.diagnostic.opcode, Some(opcode::MOV));
        assert!(error.diagnostic.message.contains("offset 4"));

        // ADD with a spurious extra trailer word.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(
                opcode::ADD,
                &concat(&[
                    dst(OperandType::Temp, 0),
                    src(OperandType::Input, 0),
                    src(OperandType::Input, 1),
                    vec![0xDEAD],
                ]),
            )]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedOperand);

        // Immediate as a destination; output as a source.
        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(
                opcode::MOV,
                &concat(&[imm32([0.0; 4]), src(OperandType::Input, 0)]),
            )]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedOperand);

        let code = dxbc(&[(
            *b"SHDR",
            shader_body(&[ins(
                opcode::MOV,
                &concat(&[dst(OperandType::Temp, 0), src(OperandType::Output, 0)]),
            )]),
        )]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedOperand);
        assert!(error.diagnostic.message.contains("write-only"));

        // Too many chunks.
        let mut many = Vec::new();
        many.extend_from_slice(&DXBC_MAGIC);
        many.extend_from_slice(&[0u8; 16]);
        many.extend_from_slice(&1u32.to_le_bytes());
        many.extend_from_slice(&48u32.to_le_bytes());
        many.extend_from_slice(&((MAX_CHUNKS + 1) as u32).to_le_bytes());
        many.extend_from_slice(&vec![0u8; 64]);
        let error = ShaderTranslator.translate_dxbc_detailed(&many).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::LimitExceeded);
    }

    #[test]
    fn malformed_signatures_are_rejected() {
        // Name offset outside the chunk.
        let mut sig = signature(b"COLOR", 0);
        sig[0..4].copy_from_slice(&9999u32.to_le_bytes());
        let code = dxbc(&[(*b"ISGN", sig), (*b"SHDR", shader_body(&[mov_to_output()]))]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedShader);

        // Non-ASCII semantic name.
        let code = dxbc(&[
            (*b"ISGN", signature(&[0xFF, 0xFE], 0)),
            (*b"SHDR", shader_body(&[mov_to_output()])),
        ]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedShader);
    }

    #[test]
    fn instruction_limit_is_enforced() {
        let mut instructions = Vec::new();
        for _ in 0..=MAX_INSTRUCTIONS {
            instructions.push(ins(opcode::NOP, &[]));
        }
        let code = dxbc(&[(*b"SHDR", shader_body(&instructions))]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::LimitExceeded);
    }

    #[test]
    fn arbitrary_and_mutated_bytes_never_panic() {
        // Deterministic LCG fuzz smoke test: random blobs and single-byte
        // mutations of a valid fixture must always produce Ok/Err, never
        // a panic (the translator runs on untrusted guest shader bytes).
        let mut state: u32 = 0x1234_5678;
        let mut next_byte = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        for len in [0usize, 1, 3, 4, 31, 32, 48, 64, 129, 512] {
            let blob: Vec<u8> = (0..len).map(|_| next_byte()).collect();
            let _ = ShaderTranslator.translate_dxbc_detailed(&blob);
            let _ = ShaderTranslator.translate_dxbc(&blob);
        }
        let valid = dxbc(&[
            (*b"ISGN", signature(b"TEXCOORD", 0)),
            (
                *b"SHDR",
                shader_body(&[mov_to_output(), ins(opcode::RET, &[])]),
            ),
        ]);
        for pos in 0..valid.len() {
            for replacement in [0u8, 1, 0xFF, 0x7F] {
                let mut mutated = valid.clone();
                mutated[pos] = replacement;
                let _ = ShaderTranslator.translate_dxbc_detailed(&mutated);
            }
        }
        for truncate in 0..valid.len() {
            let _ = ShaderTranslator.translate_dxbc_detailed(&valid[..truncate]);
        }
    }

    // -- capability matrix -------------------------------------------------

    #[test]
    fn capability_matrix_covers_generations_and_families() {
        for generation in [
            ShaderGeneration::D3D9,
            ShaderGeneration::Legacy,
            ShaderGeneration::D3D10,
            ShaderGeneration::D3D11,
        ] {
            for family in [
                OpcodeFamily::Arithmetic,
                OpcodeFamily::DotProduct,
                OpcodeFamily::Lighting,
                OpcodeFamily::TextureSample,
                OpcodeFamily::Declaration,
                OpcodeFamily::RasterizerOutput,
                OpcodeFamily::ControlFlow,
                OpcodeFamily::ResourceIndexing,
            ] {
                let row = capability(generation, family)
                    .unwrap_or_else(|| panic!("missing capability {generation:?}/{family:?}"));
                assert!(!row.note.is_empty());
            }
        }
        assert!(
            capability(ShaderGeneration::D3D10, OpcodeFamily::Arithmetic)
                .unwrap()
                .supported
        );
        assert!(
            !capability(ShaderGeneration::D3D10, OpcodeFamily::ControlFlow)
                .unwrap()
                .supported
        );
        assert!(
            !capability(ShaderGeneration::D3D9, OpcodeFamily::Arithmetic)
                .unwrap()
                .supported
        );
        assert!(
            capability(ShaderGeneration::D3D9, OpcodeFamily::Lighting)
                .unwrap()
                .supported
        );
        assert!(
            capability(ShaderGeneration::D3D11, OpcodeFamily::TextureSample)
                .unwrap()
                .supported
        );

        assert!(is_supported_opcode(ShaderGeneration::D3D10, opcode::MAD));
        assert!(is_supported_opcode(ShaderGeneration::D3D11, opcode::SAMPLE));
        assert!(is_supported_opcode(ShaderGeneration::Legacy, opcode::DP3));
        assert!(!is_supported_opcode(ShaderGeneration::D3D10, opcode::BREAK));
        assert!(!is_supported_opcode(
            ShaderGeneration::D3D11,
            opcode::D3D11_FIRST
        ));
        assert!(!is_supported_opcode(ShaderGeneration::D3D9, opcode::ADD));
        assert!(is_supported_opcode(ShaderGeneration::D3D9, opcode::LIT));
        assert!(!is_supported_opcode(
            ShaderGeneration::Unknown(6),
            opcode::ADD
        ));
        assert!(!is_supported_opcode(
            ShaderGeneration::D3D10,
            opcode::SAMPLE_GRAD
        ));
        assert_eq!(opcode_family(opcode::LIT), OpcodeFamily::Lighting);
        assert_eq!(
            opcode_family(opcode::DISCARD),
            OpcodeFamily::RasterizerOutput
        );
        assert_eq!(opcode_name(opcode::SAMPLE), "sample");
        assert_eq!(opcode_name(9999), "unknown");
    }

    // -- cache -------------------------------------------------------------

    fn simple_unlit() -> Vec<u8> {
        dxbc(&[(
            *b"SHDR",
            shader_body(&[mov_to_output(), ins(opcode::RET, &[])]),
        )])
    }

    #[test]
    fn cache_hits_and_preserves_identity() {
        let mut cache = ShaderCache::new(4);
        let code = simple_unlit();
        let first = cache.translate(&code).unwrap();
        let second = cache.translate(&code).unwrap();
        assert_eq!(first, second);
        let stats = cache.stats();
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.insertions, 1);
        assert_eq!(stats.entries, 1);
        assert!(cache.contains_fingerprint(first.fingerprint));

        // A different shader (extra nop) has a different identity.
        let other_code = dxbc(&[(
            *b"SHDR",
            shader_body(&[
                ins(opcode::NOP, &[]),
                mov_to_output(),
                ins(opcode::RET, &[]),
            ]),
        )]);
        let other = cache.translate(&other_code).unwrap();
        assert_ne!(other.fingerprint, first.fingerprint);
        assert_eq!(cache.stats().entries, 2);

        // Same validated stream, different container checksum: parsed
        // fingerprint still hits.
        let mut rewrapped = code.clone();
        for byte in &mut rewrapped[4..20] {
            *byte = 0x11;
        }
        let third = cache.translate(&rewrapped).unwrap();
        assert_eq!(third.fingerprint, first.fingerprint);
        assert_eq!(cache.stats().hits, 2);
    }

    #[test]
    fn cache_never_caches_unsupported_or_malformed() {
        let mut cache = ShaderCache::new(4);
        let bad_opcode = dxbc(&[(*b"SHDR", shader_body(&[ins(opcode::BREAK, &[])]))]);
        for _ in 0..2 {
            let error = cache.translate(&bad_opcode).unwrap_err();
            assert_eq!(error.diagnostic.opcode, Some(opcode::BREAK));
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 0, "unsupported shaders must not be cached");
        assert_eq!(stats.insertions, 0);
        assert_eq!(stats.unsupported_rejections, 2);
        assert_eq!(stats.hits, 0);
        assert_eq!(cache.diagnostics().len(), 2);
        assert_eq!(cache.diagnostics()[0].opcode, Some(opcode::BREAK));
        assert!(cache.diagnostics()[0].message.contains("offset 4"));

        let malformed = dxbc(&[(*b"SHDR", shader_body(&[ins(opcode::MOV, &[])]))]);
        assert!(cache.translate(&malformed).is_err());
        let stats = cache.stats();
        assert_eq!(stats.malformed_rejections, 1);
        assert_eq!(stats.entries, 0);

        // A good shader after failures still caches normally.
        cache.translate(&simple_unlit()).unwrap();
        assert_eq!(cache.stats().entries, 1);
    }

    #[test]
    fn cache_evicts_oldest_beyond_capacity() {
        let mut cache = ShaderCache::new(2);
        let make = |pad_instructions: usize| {
            let mut instructions: Vec<Vec<u8>> = Vec::new();
            for _ in 0..pad_instructions {
                instructions.push(ins(opcode::NOP, &[]));
            }
            instructions.push(mov_to_output());
            dxbc(&[(*b"SHDR", shader_body(&instructions))])
        };
        let first = cache.translate(&make(0)).unwrap();
        cache.translate(&make(1)).unwrap();
        cache.translate(&make(2)).unwrap();
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evictions, 1);
        assert!(!cache.contains_fingerprint(first.fingerprint));
    }

    #[test]
    fn material_key_changes_with_shader_dependent_state() {
        // Same variant/opcodes, differing only in the constant-buffer
        // register read by the mul: fingerprint (and key byte) must differ.
        let make = |cb: u32| {
            dxbc(&[(
                *b"SHDR",
                shader_body(&[ins(
                    opcode::MUL,
                    &concat(&[
                        dst(OperandType::Temp, 0),
                        src(OperandType::Input, 0),
                        src(OperandType::ConstantBuffer, cb),
                    ]),
                )]),
            )])
        };
        let a = translate(&make(0));
        let b = translate(&make(1));
        assert_eq!(a.variant, b.variant);
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_ne!(a.material_key, b.material_key);

        // Differing only in sampler register likewise.
        let make_sample = |sampler: u32| {
            dxbc(&[(
                *b"SHDR",
                shader_body(&[ins(
                    opcode::SAMPLE,
                    &concat(&[
                        dst(OperandType::Temp, 0),
                        src(OperandType::Input, 0),
                        src(OperandType::Sampler, sampler),
                        src(OperandType::Resource, 0),
                    ]),
                )]),
            )])
        };
        let a = translate(&make_sample(0));
        let b = translate(&make_sample(1));
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_ne!(a.material_key, b.material_key);
    }

    // -- benchmarks --------------------------------------------------------

    #[test]
    fn shader_translation_benchmark_runs() {
        let code = dxbc(&[
            (*b"ISGN", signature(b"NORMAL", 0)),
            (
                *b"SHDR",
                shader_body(&[
                    ins(
                        opcode::DP3,
                        &concat(&[
                            dst(OperandType::Temp, 0),
                            src(OperandType::Input, 0),
                            src(OperandType::ConstantBuffer, 0),
                        ]),
                    ),
                    ins(
                        opcode::SAMPLE,
                        &concat(&[
                            dst(OperandType::Temp, 1),
                            src(OperandType::Input, 1),
                            src(OperandType::Sampler, 0),
                            src(OperandType::Resource, 0),
                        ]),
                    ),
                    ins(
                        opcode::MOV,
                        &concat(&[dst(OperandType::Output, 0), src(OperandType::Temp, 1)]),
                    ),
                ]),
            ),
        ]);
        let benchmark = ShaderTranslator.benchmark_dxbc(&code, 200).unwrap();
        assert_eq!(benchmark.iterations, 200);
        assert_eq!(benchmark.instructions_per_translation, 3);
        assert_eq!(benchmark.bytes_per_translation, code.len());
        assert!(benchmark.elapsed_nanos > 0);
        assert!(benchmark.nanos_per_translation > 0);

        let mut cache = ShaderCache::new(8);
        let cached = cache.benchmark_cached(&code, 200).unwrap();
        assert_eq!(cached.iterations, 200);
        assert_eq!(cached.instructions_per_translation, 3);
        assert!(cache.stats().hits >= 200 - 1, "cached benchmark must hit");

        assert!(ShaderTranslator.benchmark_dxbc(&code, 0).is_err());
        let bad = dxbc(&[(*b"SHDR", shader_body(&[ins(opcode::BREAK, &[])]))]);
        assert!(ShaderTranslator.benchmark_dxbc(&bad, 4).is_err());
    }

    #[test]
    fn minimal_legacy_mov_only_shader_is_malformed_by_operand_count() {
        // The pre-WP3.3 translator accepted a MOV with a single arbitrary
        // word. The validated stream requires dest+src operands, so the
        // old shape is now a loud malformed-operand diagnostic instead of
        // a silently wrong material key.
        let code = dxbc(&[(*b"SHDR", shader_body(&[ins(opcode::MOV, &[0x1234])]))]);
        let error = ShaderTranslator.translate_dxbc_detailed(&code).unwrap_err();
        assert_eq!(error.diagnostic.kind, DiagnosticKind::MalformedOperand);
    }
}
