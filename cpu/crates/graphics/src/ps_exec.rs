//! Per-pixel execution of validated DXBC pixel-shader streams (MF1 item 2
//! of `docs/missing_functions_plan.md`).
//!
//! The DXBC translator ([`crate::shaders`]) already produces a *validated*
//! instruction stream (`TranslatedShader::instructions`) with fully decoded
//! operands. Before this module, that stream was reduced to a
//! `gfx_shade::MaterialKey` plus a CB0 tint approximation (the component
//! product of the CB0 vec4s the bound PS reads). This module executes the
//! stream itself, per pixel:
//!
//! ```text
//! TranslatedShader (validated) ──► PixelShaderProgram::from_translated
//!                                         │  None ⇒ caller keeps the
//!                                         │  material/tint approximation
//!                                         ▼
//!   per fragment: PsInputs + CB0 rows + sampler callback ──► execute
//!                                         ▼
//!                          PsResult::Color / PsResult::Discard
//! ```
//!
//! # Executed subset
//!
//! `mov`, `add`, `sub`, `mul`, `mad`, `and`, `or`, `not`, `max`, `min`,
//! `movc`, `dp2`, `dp3`, `dp4`, `sample`, `sample_lod`, `discard`, `ret`,
//! `nop`, plus writes to output registers. Declarations in the stream are
//! skipped (their metadata already lives in [`TranslatedShader`]).
//!
//! Deliberately **not** executed — a stream containing any of these makes
//! [`PixelShaderProgram::from_translated`] return `None`, and the caller
//! falls back to the material/tint path (the honest approximation the
//! plan documents):
//!
//! * `lit` — the legacy SM2/SM3 lighting token; the material path already
//!   maps it to the specular variant (`uses_lit_opcode`), and its exact
//!   clamping semantics are not part of this subset.
//! * Control flow, SM5 opcodes, indexable temps, `Immediate64`,
//!   primitive-id operands — the translator rejects these at validation
//!   time; the executor rejects them defensively as well.
//! * Constant-buffer slots other than 0 (only CB0 is plumbed through the
//!   renderer today; reading a higher slot as zero would be a silent
//!   wrong-answer, so the program falls back instead).
//!
//! # Operand semantics
//!
//! Follows the established DXBC operand conventions used by the
//! windows-layer compute interpreter (`crates/windows/src/d3d11.rs`,
//! `read_operand`/`write_operand`), in `f32` space:
//!
//! * source swizzle: 2 bits per component, `pick = (swizzle >> 2c) & 3`;
//! * `src_modifier`: 0 none, 1 abs, 2 neg, 3 abs-neg (float semantics);
//! * `components`: lanes taken after the swizzle; unlisted lanes read as
//!   zero;
//! * destination `write_mask`: bit 0 = x … bit 3 = w; masked-off lanes
//!   keep their previous value;
//! * `Immediate32` words are IEEE-754 bit patterns (`f32::from_bits`);
//! * `ConstantBuffer` operands read `cb0[indices[1]]` (slot
//!   `indices[0]`, which must be 0);
//! * `and`/`or`/`not` are bitwise on the float bit patterns (SM4
//!   semantics);
//! * `movc` selects per instruction on `cond.x != 0` (scalar condition);
//! * `dp2`/`dp3`/`dp4` compute the dot product over the first 2/3/4 lanes
//!   and broadcast the scalar to all destination lanes (the write mask
//!   still applies);
//! * `sample`/`sample_lod` classify operands by type — destination first,
//!   then the first `Input`/`Temp` operand as coordinates (`u = x`,
//!   `v = y`), the first `Sampler` operand's register index and the first
//!   `Resource` operand's register index identify the binding — and call
//!   the caller-supplied sampler callback. `sample_lod` samples at LOD 0:
//!   the translator's accepted 4-operand shape carries no separate LOD
//!   operand (see the `sample_lod` fixture in `shaders.rs`).
//!
//! # Bounds
//!
//! Register files are sized from the declarations/references with hard
//! caps (temps: 4096 registers; instruction streams: 65536); out-of-range
//! reads yield zeros and out-of-range writes are ignored, so a malformed
//! stream can never panic the executor. Execution is straight-line: the
//! translator guarantees no control flow, so one pass over the stream per
//! fragment is the whole story (`discard` short-circuits, `ret` ends the
//! pass).
//!
//! # Integration status
//!
//! This module is the execution core; wiring it into the render path
//! (program table in the engine, per-draw CB0 upload, replacing
//! `set_cb_tint` when an executable program is bound) is the follow-up
//! increment tracked by the MF1 checklist.

use crate::shaders::{
    opcode, Instruction, Operand, OperandType, OpcodeFamily, ShaderStage, TranslatedShader,
};
use gfx_core::{Handle, HandleArena};
use gfx_raster::NO_TEXTURE;
use gfx_shade::DxbcPs;
use gfx_tex::{Texture, Wrap};

/// Hard cap on temp registers materialised per program.
const MAX_TEMPS: usize = 4096;
/// Hard cap on executed instructions per program (defensive; the
/// translator already bounds streams by blob size).
const MAX_INSTRUCTIONS: usize = 1 << 16;
/// Default temp count when the stream declares none but references temps.
const DEFAULT_TEMPS: usize = 16;

/// One texture fetch requested by a `sample`/`sample_lod` instruction.
///
/// `resource`/`sampler` are the register indices declared by the
/// stream's `dcl_resource`/`dcl_sampler`; the integration layer maps them
/// onto bound textures/sampler state. `u`/`v` come from the coordinate
/// operand's first two components.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleRequest {
    /// Resource register index (`dcl_resource`).
    pub resource: u32,
    /// Sampler register index (`dcl_sampler`).
    pub sampler: u32,
    /// Texture coordinate `u`.
    pub u: f32,
    /// Texture coordinate `v`.
    pub v: f32,
}

/// Per-fragment execution outcome.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PsResult {
    /// The shader's output register value (linear f32 RGBA; the render
    /// path clamps/converts when writing the target).
    Color {
        /// Output register contents.
        rgba: [f32; 4],
    },
    /// A `discard` instruction executed: the fragment must not write.
    Discard,
}

/// Per-fragment input register file.
///
/// Callers fill it from interpolated renderer data — see
/// [`PsInputs::from_fragment`] for the standard TEXCOORD/COLOR mapping —
/// then pass it to [`PixelShaderProgram::execute`].
#[derive(Clone, Debug, PartialEq)]
pub struct PsInputs {
    registers: Vec<[f32; 4]>,
}

impl PsInputs {
    /// A zeroed register file with `count` registers.
    #[must_use]
    pub fn zeroed(count: usize) -> Self {
        Self {
            registers: vec![[0.0; 4]; count],
        }
    }

    /// Build the standard fragment mapping for `program`: every declared
    /// TEXCOORD input register gets `(u, v, 0, 1)` and every COLOR input
    /// register gets `color`. The renderer interpolates a single UV pair
    /// and vertex color per fragment, so all TEXCOORD registers share it
    /// (matching the material path's single-UV assumption).
    #[must_use]
    pub fn from_fragment(program: &PixelShaderProgram, u: f32, v: f32, color: [f32; 4]) -> Self {
        let mut registers = PsInputs::zeroed(program.input_register_count()).registers;
        for reg in &program.texcoord_registers {
            if let Some(slot) = registers.get_mut(*reg as usize) {
                *slot = [u, v, 0.0, 1.0];
            }
        }
        for reg in &program.color_registers {
            if let Some(slot) = registers.get_mut(*reg as usize) {
                *slot = color;
            }
        }
        Self { registers }
    }

    /// Register `reg`, or zeros when out of range.
    #[must_use]
    pub fn get(&self, reg: usize) -> [f32; 4] {
        self.registers.get(reg).copied().unwrap_or([0.0; 4])
    }

    /// Overwrite register `reg` (ignored when out of range).
    pub fn set(&mut self, reg: usize, value: [f32; 4]) {
        if let Some(slot) = self.registers.get_mut(reg) {
            *slot = value;
        }
    }

    /// Number of registers in the file.
    #[must_use]
    pub fn len(&self) -> usize {
        self.registers.len()
    }

    /// Whether the register file is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.registers.is_empty()
    }
}

/// A compiled, executable pixel-shader program.
///
/// Built from a validated [`TranslatedShader`] via
/// [`PixelShaderProgram::from_translated`]; `None` means the stream is not
/// fully executable and the caller must keep the material/tint
/// approximation (module docs list what falls back).
#[derive(Clone, Debug)]
pub struct PixelShaderProgram {
    instructions: Vec<Instruction>,
    temps: usize,
    input_count: usize,
    texcoord_registers: Vec<u32>,
    color_registers: Vec<u32>,
}

impl PixelShaderProgram {
    /// Compile a validated pixel-shader stream, or `None` when the stream
    /// is not fully executable (see the module docs for the fallback
    /// contract).
    #[must_use]
    pub fn from_translated(shader: &TranslatedShader) -> Option<Self> {
        if shader.stage != ShaderStage::Pixel {
            return None;
        }
        let mut temps = shader
            .temps
            .map_or(DEFAULT_TEMPS, |count| usize::try_from(count).unwrap_or(usize::MAX));
        let mut input_count = 0usize;
        let mut executable = Vec::with_capacity(shader.instructions.len());
        for instruction in &shader.instructions {
            // Declaration metadata already lives in the TranslatedShader
            // fields; the executor never runs declarations.
            if instruction.family == OpcodeFamily::Declaration || is_dcl_opcode(instruction.opcode)
            {
                continue;
            }
            if !is_executable_opcode(instruction.opcode) {
                return None;
            }
            for operand in &instruction.operands {
                match operand.operand_type {
                    OperandType::Temp => {
                        if let Some(index) = operand
                            .register_index()
                            .and_then(|index| usize::try_from(index).ok())
                        {
                            temps = temps.max(index.saturating_add(1));
                        }
                    }
                    OperandType::Input => {
                        if let Some(index) = operand
                            .register_index()
                            .and_then(|index| usize::try_from(index).ok())
                        {
                            input_count = input_count.max(index.saturating_add(1));
                        }
                    }
                    OperandType::Immediate32
                    | OperandType::ConstantBuffer
                    | OperandType::Sampler
                    | OperandType::Resource
                    | OperandType::Output => {}
                    // IndexableTemp, Immediate64, Label, primitive ids,
                    // Null, Unknown: not part of the executed subset.
                    _ => return None,
                }
                if matches!(
                    operand.operand_type,
                    OperandType::ConstantBuffer
                ) && operand.indices.first().copied().unwrap_or(0) != 0
                {
                    // Only CB0 is plumbed through the renderer.
                    return None;
                }
            }
            executable.push(instruction.clone());
        }
        if executable.len() > MAX_INSTRUCTIONS {
            return None;
        }
        let texcoord_registers = shader
            .inputs
            .iter()
            .filter(|element| element.is_semantic("TEXCOORD"))
            .map(|element| element.register)
            .collect();
        let color_registers = shader
            .inputs
            .iter()
            .filter(|element| element.is_semantic("COLOR"))
            .map(|element| element.register)
            .collect();
        Some(Self {
            instructions: executable,
            temps: temps.min(MAX_TEMPS),
            input_count,
            texcoord_registers,
            color_registers,
        })
    }

    /// Number of temp registers the program materialises per execution.
    #[must_use]
    pub fn temp_count(&self) -> usize {
        self.temps
    }

    /// Number of input registers [`PsInputs::from_fragment`] fills.
    #[must_use]
    pub fn input_register_count(&self) -> usize {
        self.input_count.max(
            self.texcoord_registers
                .iter()
                .chain(self.color_registers.iter())
                .filter_map(|reg| usize::try_from(*reg).ok())
                .map(|reg| reg.saturating_add(1))
                .max()
                .unwrap_or(0),
        )
    }

    /// Execute one fragment.
    ///
    /// * `inputs` — the per-fragment input register file;
    /// * `cb0` — constant-buffer 0 rows (16 bytes each, vec4 index =
    ///   row index);
    /// * `sample` — texture fetch callback for `sample`/`sample_lod`.
    ///
    /// Straight-line execution: `discard` short-circuits to
    /// [`PsResult::Discard`], `ret` (or the end of the stream) yields the
    /// output register as [`PsResult::Color`].
    pub fn execute(
        &self,
        inputs: &PsInputs,
        cb0: &[[f32; 4]],
        sample: &mut dyn FnMut(SampleRequest) -> [f32; 4],
    ) -> PsResult {
        let mut temps = vec![[0.0; 4]; self.temps];
        // Output registers 0..=3: an MRT-style stream may write several,
        // but only register 0 is returned as the fragment colour (the
        // render path binds a single surface target today).
        let mut outputs = [[0.0; 4]; 4];
        for instruction in &self.instructions {
            match instruction.opcode {
                opcode::DISCARD => return PsResult::Discard,
                opcode::RET => break,
                opcode::NOP => continue,
                _ => {}
            }
            // Destination-first layout; an instruction without one simply
            // cannot write (defensive — the translator validates operand
            // counts, and execution must never panic).
            let Some(dst) = instruction.operands.first() else {
                continue;
            };
            match instruction.opcode {
                opcode::MOV => {
                    let value = instruction
                        .operands
                        .get(1)
                        .map(|operand| read_operand(operand, &temps, inputs, &outputs, cb0))
                        .unwrap_or([0.0; 4]);
                    write_operand(dst, &mut temps, &mut outputs, value);
                }
                opcode::ADD
                | opcode::SUB
                | opcode::MUL
                | opcode::MAD
                | opcode::MOVC
                | opcode::MAX
                | opcode::MIN
                | opcode::AND
                | opcode::OR
                | opcode::NOT
                | opcode::DP2
                | opcode::DP3
                | opcode::DP4
                | opcode::SAMPLE
                | opcode::SAMPLE_LOD => {
                    if let Some(result) = self.execute_arithmetic_or_sample(
                        instruction, &temps, inputs, &outputs, cb0, sample,
                    ) {
                        write_operand(dst, &mut temps, &mut outputs, result);
                    }
                }
                // Unreachable: from_translated rejects anything else.
                _ => {}
            }
        }
        PsResult::Color { rgba: outputs[0] }
    }

    /// Compute the destination value for one arithmetic/dot/sample
    /// instruction; `None` only when the operand layout is unusable
    /// (defensive — the translator validates these).
    #[allow(clippy::too_many_arguments)]
    fn execute_arithmetic_or_sample(
        &self,
        instruction: &Instruction,
        temps: &[[f32; 4]],
        inputs: &PsInputs,
        outputs: &[[f32; 4]],
        cb0: &[[f32; 4]],
        sample: &mut dyn FnMut(SampleRequest) -> [f32; 4],
    ) -> Option<[f32; 4]> {
        let operands = &instruction.operands;
        let read = |index: usize| -> [f32; 4] {
            operands
                .get(index)
                .map(|operand| read_operand(operand, temps, inputs, outputs, cb0))
                .unwrap_or([0.0; 4])
        };
        match instruction.opcode {
            opcode::ADD => Some(lane_wise(read(1), read(2), |a, b| a + b)),
            opcode::SUB => Some(lane_wise(read(1), read(2), |a, b| a - b)),
            opcode::MUL => Some(lane_wise(read(1), read(2), |a, b| a * b)),
            opcode::MAD => {
                let (a, b, c) = (read(1), read(2), read(3));
                Some(lane3(a, b, c, |x, y, z| x * y + z))
            }
            opcode::MAX => Some(lane_wise(read(1), read(2), f32::max)),
            opcode::MIN => Some(lane_wise(read(1), read(2), f32::min)),
            opcode::AND => Some(bit_wise(read(1), read(2), |a, b| a & b)),
            opcode::OR => Some(bit_wise(read(1), read(2), |a, b| a | b)),
            opcode::NOT => {
                let a = read(1);
                Some(bit_wise1(a, |x| !x))
            }
            opcode::MOVC => {
                let cond = read(1);
                if cond[0] != 0.0 {
                    Some(read(2))
                } else {
                    Some(read(3))
                }
            }
            opcode::DP2 | opcode::DP3 | opcode::DP4 => {
                let lanes = match instruction.opcode {
                    opcode::DP2 => 2,
                    opcode::DP3 => 3,
                    _ => 4,
                };
                let (a, b) = (read(1), read(2));
                let dot: f32 = (0..lanes).map(|lane| a[lane] * b[lane]).sum();
                Some([dot; 4])
            }
            opcode::SAMPLE | opcode::SAMPLE_LOD => {
                // Classify operands by type: destination first, then
                // coordinates / sampler / resource registers (the
                // translator's fixtures emit coords, sampler, resource in
                // that order, but type-based lookup is order-robust).
                let coords = operands
                    .iter()
                    .skip(1)
                    .find(|operand| {
                        matches!(
                            operand.operand_type,
                            OperandType::Input | OperandType::Temp
                        )
                    })
                    .map(|operand| read_operand(operand, temps, inputs, outputs, cb0))
                    .unwrap_or([0.0; 4]);
                let sampler = operands
                    .iter()
                    .skip(1)
                    .find(|operand| operand.operand_type == OperandType::Sampler)
                    .and_then(Operand::register_index)
                    .unwrap_or(0);
                let resource = operands
                    .iter()
                    .skip(1)
                    .find(|operand| operand.operand_type == OperandType::Resource)
                    .and_then(Operand::register_index)
                    .unwrap_or(0);
                let request = SampleRequest {
                    resource,
                    sampler,
                    u: coords[0],
                    v: coords[1],
                };
                Some(sample(request))
            }
            _ => None,
        }
    }
}

/// A pixel-shader program bound with its constant-buffer 0 data.
///
/// The concrete [`DxbcPs`] implementation the render path registers: the
/// drain layer builds one per bound pixel shader whose stream is
/// executable (see [`PixelShaderProgram::from_translated`]), uploads the
/// CB0 rows alongside it, and references the returned slot through
/// `MaterialKey::new(Variant::DxbcPs, slot)` on the draw commands.
pub struct PsBinding {
    program: PixelShaderProgram,
    cb0: Vec<[f32; 4]>,
}

impl PsBinding {
    /// Build a binding from a compiled program and CB0 upload bytes.
    ///
    /// Bytes are read as little-endian 16-byte rows; a trailing partial
    /// row is zero-padded, and CB0 rows beyond the upload read as zero.
    #[must_use]
    pub fn new(program: PixelShaderProgram, cb0_bytes: &[u8]) -> Self {
        let mut cb0 = Vec::with_capacity(cb0_bytes.len().div_ceil(16));
        for row in cb0_bytes.chunks(16) {
            let mut vec4 = [0.0f32; 4];
            for (slot, value) in vec4.iter_mut().enumerate() {
                let start = slot * 4;
                if start + 4 <= row.len() {
                    let mut words = [0u8; 4];
                    words.copy_from_slice(&row[start..start + 4]);
                    *value = f32::from_le_bytes(words);
                }
            }
            cb0.push(vec4);
        }
        Self { program, cb0 }
    }

    /// The compiled program (input-signature mapping, temp count).
    #[must_use]
    pub const fn program(&self) -> &PixelShaderProgram {
        &self.program
    }

    /// Number of CB0 rows parsed from the upload.
    #[must_use]
    pub const fn cb0_rows(&self) -> usize {
        self.cb0.len()
    }
}

impl DxbcPs for PsBinding {
    fn eval(
        &self,
        u: f32,
        v: f32,
        color: [f32; 4],
        tex: u64,
        textures: &HandleArena<Texture>,
    ) -> Option<[f32; 4]> {
        let inputs = PsInputs::from_fragment(&self.program, u, v, color);
        let result = self.program.execute(&inputs, &self.cb0, &mut |request| {
            // v1 binding model: every resource register reads the draw's
            // bound texture (the renderer carries one texture per draw in
            // `TriRec.tex`), sampled bilinear with repeat wrap — the same
            // approximation the material texture variants use. Guest
            // sampler state is not plumbed through yet.
            if tex == NO_TEXTURE {
                return [0.0, 0.0, 0.0, 1.0];
            }
            let handle = Handle::<Texture>::from_raw(tex);
            textures
                .get(handle)
                .map(|texture| {
                    texture
                        .sample_bilinear(request.u, request.v, Wrap::Repeat)
                        .to_f32()
                })
                .unwrap_or([0.0, 0.0, 0.0, 1.0])
        });
        match result {
            PsResult::Color { rgba } => Some(rgba),
            PsResult::Discard => None,
        }
    }
}

/// Is `value` a `dcl_*` declaration opcode (skipped, never executed)?
fn is_dcl_opcode(value: u32) -> bool {
    (opcode::DCL_RESOURCE..=opcode::DCL_GS_INSTANCE_COUNT).contains(&value)
}

/// Is `value` part of the executed subset?
const fn is_executable_opcode(value: u32) -> bool {
    matches!(
        value,
        opcode::MOV
            | opcode::ADD
            | opcode::SUB
            | opcode::MUL
            | opcode::MAD
            | opcode::AND
            | opcode::OR
            | opcode::NOT
            | opcode::MAX
            | opcode::MIN
            | opcode::MOVC
            | opcode::DP2
            | opcode::DP3
            | opcode::DP4
            | opcode::SAMPLE
            | opcode::SAMPLE_LOD
            | opcode::DISCARD
            | opcode::RET
            | opcode::NOP
    )
}

fn lane_wise(a: [f32; 4], b: [f32; 4], op: impl Fn(f32, f32) -> f32) -> [f32; 4] {
    [
        op(a[0], b[0]),
        op(a[1], b[1]),
        op(a[2], b[2]),
        op(a[3], b[3]),
    ]
}

fn lane3(a: [f32; 4], b: [f32; 4], c: [f32; 4], op: impl Fn(f32, f32, f32) -> f32) -> [f32; 4] {
    [
        op(a[0], b[0], c[0]),
        op(a[1], b[1], c[1]),
        op(a[2], b[2], c[2]),
        op(a[3], b[3], c[3]),
    ]
}

fn bit_wise(a: [f32; 4], b: [f32; 4], op: impl Fn(u32, u32) -> u32) -> [f32; 4] {
    let mut out = [0.0f32; 4];
    for (slot, value) in out.iter_mut().enumerate() {
        *value = f32::from_bits(op(a[slot].to_bits(), b[slot].to_bits()));
    }
    out
}

fn bit_wise1(a: [f32; 4], op: impl Fn(u32) -> u32) -> [f32; 4] {
    let mut out = [0.0f32; 4];
    for (slot, value) in out.iter_mut().enumerate() {
        *value = f32::from_bits(op(a[slot].to_bits()));
    }
    out
}

/// Read one source operand into a vec4 (swizzle → modifiers → lanes),
/// mirroring the windows-layer compute interpreter's semantics in f32.
fn read_operand(
    operand: &Operand,
    temps: &[[f32; 4]],
    inputs: &PsInputs,
    outputs: &[[f32; 4]],
    cb0: &[[f32; 4]],
) -> [f32; 4] {
    let index = operand.register_index().unwrap_or(0) as usize;
    let mut raw: [f32; 4] = match operand.operand_type {
        OperandType::Temp => temps.get(index).copied().unwrap_or([0.0; 4]),
        OperandType::Input => inputs.get(index),
        OperandType::Output => outputs.get(index).copied().unwrap_or([0.0; 4]),
        OperandType::Immediate32 => {
            let mut values = [0.0f32; 4];
            for (slot, value) in values.iter_mut().enumerate() {
                *value = f32::from_bits(operand.indices.get(slot).copied().unwrap_or(0));
            }
            values
        }
        OperandType::ConstantBuffer => {
            let vec4 = operand.indices.get(1).copied().unwrap_or(0) as usize;
            cb0.get(vec4).copied().unwrap_or([0.0; 4])
        }
        _ => [0.0; 4],
    };
    // Swizzle + component count: lanes beyond `components` read zero.
    let mut swizzled = [0.0f32; 4];
    let lanes = usize::from(operand.components.clamp(1, 4));
    for component in 0..lanes {
        let pick = usize::from((operand.swizzle >> (2 * component)) & 0x3).min(3);
        swizzled[component] = raw[pick];
    }
    raw = swizzled;
    // Source modifiers (float semantics).
    for value in &mut raw {
        *value = match operand.src_modifier {
            1 => value.abs(),
            2 => -(*value),
            3 => -value.abs(),
            _ => *value,
        };
    }
    raw
}

/// Write one destination operand under its write mask.
fn write_operand(
    operand: &Operand,
    temps: &mut [[f32; 4]],
    outputs: &mut [[f32; 4]],
    value: [f32; 4],
) {
    let index = operand.register_index().unwrap_or(0) as usize;
    let register = match operand.operand_type {
        OperandType::Temp => temps.get_mut(index),
        OperandType::Output => outputs.get_mut(index),
        _ => None,
    };
    if let Some(register) = register {
        for component in 0..4 {
            if operand.write_mask & (1 << component) != 0 {
                register[component] = value[component];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaders::{operand_token, Declaration, ShaderGeneration, SignatureElement};
    use gfx_core::{HandleArena, Rgba8};
    use gfx_raster::NO_TEXTURE;
    use gfx_shade::{MaterialKey, Variant};
    use gfx_tex::Texture;

    fn operand(
        operand_type: OperandType,
        index: u32,
        mask: u8,
        swizzle: u8,
        modifier: u8,
        components: u8,
        indices: Vec<u32>,
    ) -> Operand {
        Operand {
            operand_type,
            token: operand_token(operand_type, 1, components, mask, swizzle),
            index_dimension: u8::from(!indices.is_empty()),
            components,
            write_mask: mask,
            swizzle,
            src_modifier: modifier,
            indices,
        }
    }

    /// Identity swizzle (x,y,z,w in order) — 0xE4.
    const IDENTITY_SWIZZLE: u8 = 0xE4;

    fn instruction(opcode: u32, mnemonic: &'static str, operands: Vec<Operand>) -> Instruction {
        Instruction {
            offset: 0,
            opcode,
            mnemonic,
            family: if is_dcl_opcode(opcode) {
                OpcodeFamily::Declaration
            } else {
                OpcodeFamily::Arithmetic
            },
            token: opcode,
            operands,
            trailer: Vec::new(),
        }
    }

    fn dst_temp(index: u32) -> Operand {
        operand(OperandType::Temp, index, 0xF, IDENTITY_SWIZZLE, 0, 4, vec![index])
    }

    fn dst_output(index: u32) -> Operand {
        operand(OperandType::Output, index, 0xF, IDENTITY_SWIZZLE, 0, 4, vec![index])
    }

    fn src_input(index: u32) -> Operand {
        operand(OperandType::Input, index, 0xF, IDENTITY_SWIZZLE, 0, 4, vec![index])
    }

    fn src_temp(index: u32) -> Operand {
        operand(OperandType::Temp, index, 0xF, IDENTITY_SWIZZLE, 0, 4, vec![index])
    }

    fn imm(value: f32) -> Operand {
        operand(
            OperandType::Immediate32,
            0,
            0xF,
            IDENTITY_SWIZZLE,
            0,
            4,
            vec![value.to_bits(); 4],
        )
    }

    fn cb(vec4: u32) -> Operand {
        operand(
            OperandType::ConstantBuffer,
            0,
            0xF,
            IDENTITY_SWIZZLE,
            0,
            4,
            vec![0, vec4],
        )
    }

    fn shader_with(
        instructions: Vec<Instruction>,
        temps: Option<u32>,
        inputs: Vec<SignatureElement>,
    ) -> TranslatedShader {
        TranslatedShader {
            material_key: MaterialKey::new(Variant::Unlit, 0).0,
            variant: Variant::Unlit,
            stage: ShaderStage::Pixel,
            generation: ShaderGeneration::Legacy,
            fingerprint: 0,
            version_token: 0,
            inputs,
            outputs: Vec::new(),
            declarations: Vec::<Declaration>::new(),
            instructions: instructions.clone(),
            temps,
            instruction_count: instructions.len() as u32,
            uses_sample: instructions
                .iter()
                .any(|i| i.opcode == opcode::SAMPLE || i.opcode == opcode::SAMPLE_LOD),
            uses_lit_opcode: instructions.iter().any(|i| i.opcode == opcode::LIT),
            uses_dot_lighting: false,
            uses_discard: instructions.iter().any(|i| i.opcode == opcode::DISCARD),
            writes_output: instructions
                .iter()
                .any(|i| i.operands.first().is_some_and(|o| o.operand_type == OperandType::Output)),
            has_color_input: false,
            has_texcoord_input: false,
            has_normal_input: false,
            has_color_output: false,
            constant_buffer_count: 1,
            sampler_count: 1,
            resource_count: 1,
            reads_cb0: false,
            cb0_read_indices: Vec::new(),
        }
    }

    fn signature(name: &str, register: u32) -> SignatureElement {
        SignatureElement {
            name: name.to_owned(),
            semantic_index: 0,
            register,
            component_type: 0,
            stream: 0,
        }
    }

    fn compile(instructions: Vec<Instruction>) -> PixelShaderProgram {
        PixelShaderProgram::from_translated(&shader_with(instructions, Some(4), Vec::new()))
            .expect("program compiles")
    }

    fn no_sampler(_request: SampleRequest) -> [f32; 4] {
        [0.0; 4]
    }

    #[test]
    fn mov_and_output_write() {
        let program = compile(vec![
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_temp(0), src_input(0)],
            ),
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), src_temp(0)],
            ),
        ]);
        // The register file is caller-owned; fill input 0 directly.
        let mut inputs = PsInputs::zeroed(1);
        inputs.set(0, [0.25, 0.5, 0.75, 1.0]);
        let result = program.execute(&inputs, &[], &mut no_sampler);
        assert_eq!(
            result,
            PsResult::Color {
                rgba: [0.25, 0.5, 0.75, 1.0]
            }
        );
    }

    #[test]
    fn write_mask_preserves_other_lanes() {
        let program = compile(vec![
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), imm(1.0)],
            ),
            instruction(
                opcode::MOV,
                "mov",
                vec![
                    operand(OperandType::Output, 0, 0x2, IDENTITY_SWIZZLE, 0, 4, vec![0]),
                    imm(7.0),
                ],
            ),
        ]);
        let result = program.execute(&PsInputs::zeroed(0), &[], &mut no_sampler);
        // The first mov fills every lane with 1.0; the masked mov only
        // overwrites lane y.
        assert_eq!(result, PsResult::Color { rgba: [1.0, 7.0, 1.0, 1.0] });
    }

    #[test]
    fn add_mul_mad_lane_math() {
        let program = compile(vec![
            instruction(
                opcode::MAD,
                "mad",
                vec![dst_temp(0), src_input(0), imm(2.0), src_input(1)],
            ),
            instruction(
                opcode::MUL,
                "mul",
                vec![dst_output(0), src_temp(0), imm(0.5)],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(2);
        inputs.set(0, [1.0, 2.0, 3.0, 4.0]);
        inputs.set(1, [10.0, 20.0, 30.0, 40.0]);
        // mad: in0*2 + in1 = [12, 24, 36, 48]; mul 0.5 = [6, 12, 18, 24].
        let result = program.execute(&inputs, &[], &mut no_sampler);
        assert_eq!(
            result,
            PsResult::Color {
                rgba: [6.0, 12.0, 18.0, 24.0]
            }
        );
    }

    #[test]
    fn swizzle_and_neg_modifier() {
        // mov r0, -r1.yzyw  (lane 0←y, 1←z, 2←y, 3←w)
        let swizzle: u8 = 0b11_01_10_01;
        let program = compile(vec![
            instruction(
                opcode::MOV,
                "mov",
                vec![
                    dst_temp(0),
                    operand(OperandType::Input, 1, 0xF, swizzle, 2, 4, vec![1]),
                ],
            ),
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), src_temp(0)],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(2);
        inputs.set(1, [1.0, 2.0, 3.0, 4.0]);
        let result = program.execute(&inputs, &[], &mut no_sampler);
        assert_eq!(result, PsResult::Color { rgba: [-2.0, -3.0, -2.0, -4.0] });
    }

    #[test]
    fn constant_buffer_rows() {
        let program = compile(vec![instruction(
            opcode::MOV,
            "mov",
            vec![dst_output(0), cb(2)],
        )]);
        let cb0 = [[0.0; 4], [1.0, 1.0, 1.0, 1.0], [9.0, 8.0, 7.0, 6.0]];
        let result = program.execute(&PsInputs::zeroed(0), &cb0, &mut no_sampler);
        assert_eq!(result, PsResult::Color { rgba: [9.0, 8.0, 7.0, 6.0] });
    }

    #[test]
    fn dp4_broadcasts_scalar() {
        let program = compile(vec![
            instruction(
                opcode::DP4,
                "dp4",
                vec![dst_temp(0), src_input(0), src_input(1)],
            ),
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), src_temp(0)],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(2);
        inputs.set(0, [1.0, 2.0, 3.0, 4.0]);
        inputs.set(1, [0.5, 0.5, 0.5, 0.5]);
        let result = program.execute(&inputs, &[], &mut no_sampler);
        assert_eq!(result, PsResult::Color { rgba: [5.0; 4] });
    }

    #[test]
    fn movc_selects_on_condition() {
        let program = compile(vec![
            instruction(
                opcode::MOVC,
                "movc",
                vec![dst_output(0), src_input(0), imm(1.0), imm(2.0)],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(1);
        inputs.set(0, [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            program.execute(&inputs, &[], &mut no_sampler),
            PsResult::Color { rgba: [1.0; 4] }
        );
        inputs.set(0, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            program.execute(&inputs, &[], &mut no_sampler),
            PsResult::Color { rgba: [2.0; 4] }
        );
    }

    #[test]
    fn bitwise_and_not_on_float_bits() {
        // not(and(0xFF000000-as-float-bits, all-ones)) sanity: use simple
        // values whose bit patterns are known.
        let program = compile(vec![
            instruction(
                opcode::AND,
                "and",
                vec![dst_temp(0), src_input(0), imm(1.0)],
            ),
            instruction(
                opcode::NOT,
                "not",
                vec![dst_output(0), src_temp(0)],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(1);
        inputs.set(0, [1.0, 1.0, 1.0, 1.0]);
        // and(1.0 bits, 1.0 bits) = 1.0 bits per lane; not → ~bits.
        let expected = f32::from_bits(!(1.0f32.to_bits()));
        let result = program.execute(&inputs, &[], &mut no_sampler);
        assert_eq!(
            result,
            PsResult::Color {
                rgba: [expected, expected, expected, expected]
            }
        );
    }

    #[test]
    fn max_min_lane_math() {
        let program = compile(vec![
            instruction(
                opcode::MAX,
                "max",
                vec![dst_temp(0), src_input(0), imm(0.5)],
            ),
            instruction(
                opcode::MIN,
                "min",
                vec![dst_output(0), src_temp(0), imm(0.25)],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(1);
        inputs.set(0, [0.1, 0.9, -1.0, 0.5]);
        // max(.,0.5) = [0.5,0.9,0.5,0.5]; min(.,0.25) = [0.25,0.25,0.25,0.25]
        let result = program.execute(&inputs, &[], &mut no_sampler);
        assert_eq!(
            result,
            PsResult::Color {
                rgba: [0.25; 4]
            }
        );
    }

    #[test]
    fn sample_routes_binding_and_coords() {
        let sampler_operand = operand(OperandType::Sampler, 0, 0, 0, 0, 1, vec![0]);
        let resource_operand = operand(OperandType::Resource, 0, 0, 0, 0, 1, vec![0]);
        let program = compile(vec![
            instruction(
                opcode::SAMPLE,
                "sample",
                vec![
                    dst_output(0),
                    src_input(1),
                    sampler_operand,
                    resource_operand,
                ],
            ),
        ]);
        let mut inputs = PsInputs::zeroed(2);
        inputs.set(1, [0.25, 0.75, 0.0, 0.0]);
        let mut seen: Vec<SampleRequest> = Vec::new();
        let result = program.execute(&inputs, &[], &mut |request| {
            seen.push(request);
            [0.1, 0.2, 0.3, 1.0]
        });
        assert_eq!(
            seen,
            vec![SampleRequest {
                resource: 0,
                sampler: 0,
                u: 0.25,
                v: 0.75
            }]
        );
        assert_eq!(
            result,
            PsResult::Color {
                rgba: [0.1, 0.2, 0.3, 1.0]
            }
        );
    }

    #[test]
    fn discard_short_circuits() {
        let program = compile(vec![
            instruction(opcode::DISCARD, "discard", Vec::new()),
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), imm(5.0)],
            ),
        ]);
        let result = program.execute(&PsInputs::zeroed(0), &[], &mut no_sampler);
        assert_eq!(result, PsResult::Discard);
    }

    #[test]
    fn ret_ends_execution() {
        let program = compile(vec![
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), imm(3.0)],
            ),
            instruction(opcode::RET, "ret", Vec::new()),
            instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), imm(9.0)],
            ),
        ]);
        let result = program.execute(&PsInputs::zeroed(0), &[], &mut no_sampler);
        assert_eq!(result, PsResult::Color { rgba: [3.0; 4] });
    }

    #[test]
    fn lit_and_control_flow_and_sm5_fall_back() {
        for opcode in [opcode::LIT, opcode::IF, opcode::LOOP, 113u32] {
            let shader = shader_with(
                vec![instruction(opcode, "x", vec![dst_output(0)])],
                Some(1),
                Vec::new(),
            );
            assert!(
                PixelShaderProgram::from_translated(&shader).is_none(),
                "opcode {opcode} must fall back"
            );
        }
    }

    #[test]
    fn vertex_stage_and_cb_slots_other_than_zero_fall_back() {
        let mut shader = shader_with(
            vec![instruction(
                opcode::MOV,
                "mov",
                vec![dst_output(0), imm(1.0)],
            )],
            Some(1),
            Vec::new(),
        );
        shader.stage = ShaderStage::Vertex;
        assert!(PixelShaderProgram::from_translated(&shader).is_none());

        shader.stage = ShaderStage::Pixel;
        shader.instructions = vec![instruction(
            opcode::MOV,
            "mov",
            vec![
                dst_output(0),
                operand(OperandType::ConstantBuffer, 0, 0xF, IDENTITY_SWIZZLE, 0, 4, vec![1, 0]),
            ],
        )];
        assert!(PixelShaderProgram::from_translated(&shader).is_none());
    }

    #[test]
    fn fragment_input_mapping_from_signatures() {
        let program = PixelShaderProgram::from_translated(&shader_with(
            vec![
                instruction(
                    opcode::MOV,
                    "mov",
                    vec![dst_output(0), src_input(1)],
                ),
                instruction(
                    opcode::MOV,
                    "mov",
                    vec![dst_temp(0), src_input(0)],
                ),
                instruction(
                    opcode::MOV,
                    "mov",
                    vec![dst_temp(1), src_input(2)],
                ),
            ],
            Some(4),
            vec![
                signature("TEXCOORD", 1),
                signature("COLOR", 2),
                signature("NORMAL", 0),
            ],
        ))
        .expect("compiles");
        let inputs = PsInputs::from_fragment(&program, 0.25, 0.75, [0.1, 0.2, 0.3, 1.0]);
        assert_eq!(inputs.get(1), [0.25, 0.75, 0.0, 1.0]);
        assert_eq!(inputs.get(2), [0.1, 0.2, 0.3, 1.0]);
        assert_eq!(inputs.get(0), [0.0; 4]);
    }

    #[test]
    fn declarations_in_the_stream_are_skipped() {
        let dcl_temps = Instruction {
            family: OpcodeFamily::Declaration,
            ..instruction(opcode::DCL_TEMPS, "dcl_temps", vec![])
        };
        let program = PixelShaderProgram::from_translated(&shader_with(
            vec![
                dcl_temps,
                instruction(
                    opcode::MOV,
                    "mov",
                    vec![dst_output(0), src_input(0)],
                ),
            ],
            Some(2),
            Vec::new(),
        ))
        .expect("declarations do not block execution");
        let result = program.execute(&PsInputs::zeroed(1), &[], &mut no_sampler);
        assert_eq!(result, PsResult::Color { rgba: [0.0; 4] });
    }

    #[test]
    fn ps_binding_reads_cb0_rows_and_pads() {
        let program = compile(vec![instruction(
            opcode::MOV,
            "mov",
            vec![dst_output(0), cb(1)],
        )]);
        // One full row plus a partial second row (zero-padded).
        let mut cb0_bytes = vec![0u8; 20];
        cb0_bytes[16..20].copy_from_slice(&2.5f32.to_le_bytes());
        let binding = PsBinding::new(program, &cb0_bytes);
        assert_eq!(binding.cb0_rows(), 2);
        let arena = HandleArena::new();
        assert_eq!(
            binding.eval(0.0, 0.0, [0.0; 4], NO_TEXTURE, &arena),
            Some([2.5, 0.0, 0.0, 0.0])
        );
    }

    #[test]
    fn ps_binding_samples_the_draw_texture() {
        let sampler_operand = operand(OperandType::Sampler, 0, 0, 0, 0, 1, vec![0]);
        let resource_operand = operand(OperandType::Resource, 0, 0, 0, 0, 1, vec![0]);
        let shader = shader_with(
            vec![instruction(
                opcode::SAMPLE,
                "sample",
                vec![
                    dst_output(0),
                    src_input(1),
                    sampler_operand,
                    resource_operand,
                ],
            )],
            Some(4),
            vec![signature("TEXCOORD", 1)],
        );
        let program =
            PixelShaderProgram::from_translated(&shader).expect("sample program compiles");
        let binding = PsBinding::new(program, &[]);
        let mut arena = HandleArena::new();
        let handle = arena.insert(Texture::solid(4, 4, Rgba8::rgb(255, 128, 0)));
        let out = binding
            .eval(0.5, 0.5, [0.0; 4], handle.to_raw(), &arena)
            .expect("colour");
        assert!((out[0] - 1.0).abs() < 1e-6, "r={}", out[0]);
        assert!((out[1] - 128.0 / 255.0).abs() < 1e-6, "g={}", out[1]);
        assert!(out[2].abs() < 1e-6, "b={}", out[2]);
        assert!((out[3] - 1.0).abs() < 1e-6, "a={}", out[3]);
        // Unbound texture: opaque black, never a panic.
        assert_eq!(
            binding.eval(0.5, 0.5, [0.0; 4], NO_TEXTURE, &arena),
            Some([0.0, 0.0, 0.0, 1.0])
        );
    }

    #[test]
    fn ps_binding_discard_propagates() {
        let program = compile(vec![instruction(opcode::DISCARD, "discard", Vec::new())]);
        let binding = PsBinding::new(program, &[]);
        let arena = HandleArena::new();
        assert_eq!(binding.eval(0.0, 0.0, [0.0; 4], NO_TEXTURE, &arena), None);
    }
}