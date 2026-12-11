//! Shared SIMD operations used by the interpreter, IR replay and AArch64
//! backend. Keeping one implementation prevents the three execution paths from
//! drifting apart.
//!
//! Two entry points are provided:
//!
//! * [`execute_rr`] implements the legacy two-operand, destructive SSE form.
//!   It writes only bits 127..0 and deliberately *preserves* bits 255..128.
//! * [`execute_rrr`] implements the VEX non-destructive three-operand form:
//!   `dst = op(src1, src2)`. It accepts a 16- or 32-byte vector width and
//!   applies the AVX upper-lane rule (VEX.128 clears bits 255..128 of `dst`,
//!   VEX.256 writes all 256 bits).
//!
//! Both paths share [`SimdOp::apply_vec`], [`SimdOp::apply_scalar`] and
//! [`SimdOp::compare_flags`], so a given opcode has exactly one semantic
//! definition regardless of which execution path calls it.

#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]

use nexarch_common::{GuestMemory, NexError, Result};

use crate::{
    FLAG_AF, FLAG_CF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF,
    decoder::Mem,
    executor::effective_address_raw,
    registers::{Gpr, Registers},
};

/// A register-register SIMD operation lowered by the recompiler.
///
/// The `code`/`from_code` pair is the stable ABI used by the AArch64 helper
/// calls: generated code passes an integer opcode to a Rust helper, which maps
/// it back here. Keep existing discriminants unchanged when adding variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimdOp {
    /// 128-bit move (legacy two-operand).
    Move,
    /// `PXOR`.
    Pxor,
    /// `POR`.
    Por,
    /// `PAND`.
    Pand,
    /// `PADDD`.
    Paddd,
    /// `PSUBD`.
    Psubd,
    /// `ADDSS`.
    Addss,
    /// `SUBSS`.
    Subss,
    /// `MULSS`.
    Mulss,
    /// `DIVSS`.
    Divss,
    /// `SQRTSS`.
    Sqrtss,
    /// `CVTSI2SS` from a 32-bit GPR.
    Cvtsi2ss,
    /// `CVTSS2SI` to a 32-bit GPR.
    Cvtss2si,
    /// `UCOMIS(S/D)` flag update.
    Ucomiss,
    /// `MOVD` from a GPR into an XMM register.
    MovFromGpr,
    /// `MOVD` from an XMM register into a GPR.
    MovToGpr,
    // ---- AVX / AVX2 (VEX) ---------------------------------------------------
    /// Non-destructive full-width move (`VMOVAPS/UPS/DQA/DQU`).
    Vmov,
    /// `VPXOR` (also the bitwise-identical `VXORPS`/`VXORPD`).
    Vpxor,
    /// `VPOR` (also `VORPS`/`VORPD`).
    Vpor,
    /// `VPAND` (also `VANDPS`/`VANDPD`).
    Vpand,
    /// `VPADDD`.
    Vpaddd,
    /// `VPADDW`.
    Vpaddw,
    /// `VPSUBD`.
    Vpsubd,
    /// `VADDPS`.
    Vaddps,
    /// `VSUBPS`.
    Vsubps,
    /// `VMULPS`.
    Vmulps,
    /// `VDIVPS`.
    Vdivps,
    /// `VADDPD`.
    Vaddpd,
    /// `VSUBPD`.
    Vsubpd,
    /// `VMULPD`.
    Vmulpd,
    /// `VDIVPD`.
    Vdivpd,
    /// `VADDSS`.
    Vaddss,
    /// `VSUBSS`.
    Vsubss,
    /// `VMULSS`.
    Vmulss,
    /// `VDIVSS`.
    Vdivss,
    /// `VCVTSI2SS` from a 32-bit integer source.
    Vcvtsi2ss,
    /// `VCVTSI2SS` from a 64-bit integer source (`W=1`).
    Vcvtsi2ss64,
    /// `VCVTSS2SI` to a 32-bit GPR.
    Vcvtss2si,
    /// `VCVTSS2SI` to a 64-bit GPR (`W=1`).
    Vcvtss2si64,
    /// `VUCOMISS` flag update.
    Vucomiss,
    /// `VCOMISS` flag update (same flags; unordered exception is not modelled).
    Vcomiss,
    /// Scalar single move/merge: low 4 bytes from src2, rest from src1.
    VmovssMerge,
    /// Scalar double move/merge: low 8 bytes from src2, rest from src1.
    VmovsdMerge,
    /// `VPCMPEQB`.
    Vpcmpeqb,
    /// `VPCMPEQW`.
    Vpcmpeqw,
    /// `VPCMPEQD`.
    Vpcmpeqd,
}

impl SimdOp {
    /// Stable integer code used by native helper calls.
    #[must_use]
    pub const fn code(self) -> u64 {
        match self {
            Self::Move => 0,
            Self::Pxor => 1,
            Self::Por => 2,
            Self::Pand => 3,
            Self::Paddd => 4,
            Self::Psubd => 5,
            Self::Addss => 6,
            Self::Subss => 7,
            Self::Mulss => 8,
            Self::Divss => 9,
            Self::Sqrtss => 10,
            Self::Cvtsi2ss => 11,
            Self::Cvtss2si => 12,
            Self::Ucomiss => 13,
            Self::MovFromGpr => 14,
            Self::MovToGpr => 15,
            Self::Vmov => 16,
            Self::Vpxor => 17,
            Self::Vpor => 18,
            Self::Vpand => 19,
            Self::Vpaddd => 20,
            Self::Vpaddw => 45,
            Self::Vpsubd => 21,
            Self::Vaddps => 22,
            Self::Vsubps => 23,
            Self::Vmulps => 24,
            Self::Vdivps => 25,
            Self::Vaddpd => 26,
            Self::Vsubpd => 27,
            Self::Vmulpd => 28,
            Self::Vdivpd => 29,
            Self::Vaddss => 30,
            Self::Vsubss => 31,
            Self::Vmulss => 32,
            Self::Vdivss => 33,
            Self::Vcvtsi2ss => 34,
            Self::Vcvtsi2ss64 => 35,
            Self::Vcvtss2si => 36,
            Self::Vcvtss2si64 => 37,
            Self::Vucomiss => 38,
            Self::Vcomiss => 39,
            Self::VmovssMerge => 40,
            Self::VmovsdMerge => 41,
            Self::Vpcmpeqb => 42,
            Self::Vpcmpeqw => 43,
            Self::Vpcmpeqd => 44,
        }
    }

    /// Inverse of [`Self::code`]. Unknown codes map to `None`.
    #[must_use]
    pub const fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            0 => Self::Move,
            1 => Self::Pxor,
            2 => Self::Por,
            3 => Self::Pand,
            4 => Self::Paddd,
            5 => Self::Psubd,
            6 => Self::Addss,
            7 => Self::Subss,
            8 => Self::Mulss,
            9 => Self::Divss,
            10 => Self::Sqrtss,
            11 => Self::Cvtsi2ss,
            12 => Self::Cvtss2si,
            13 => Self::Ucomiss,
            14 => Self::MovFromGpr,
            15 => Self::MovToGpr,
            16 => Self::Vmov,
            17 => Self::Vpxor,
            18 => Self::Vpor,
            19 => Self::Vpand,
            20 => Self::Vpaddd,
            45 => Self::Vpaddw,
            21 => Self::Vpsubd,
            22 => Self::Vaddps,
            23 => Self::Vsubps,
            24 => Self::Vmulps,
            25 => Self::Vdivps,
            26 => Self::Vaddpd,
            27 => Self::Vsubpd,
            28 => Self::Vmulpd,
            29 => Self::Vdivpd,
            30 => Self::Vaddss,
            31 => Self::Vsubss,
            32 => Self::Vmulss,
            33 => Self::Vdivss,
            34 => Self::Vcvtsi2ss,
            35 => Self::Vcvtsi2ss64,
            36 => Self::Vcvtss2si,
            37 => Self::Vcvtss2si64,
            38 => Self::Vucomiss,
            39 => Self::Vcomiss,
            40 => Self::VmovssMerge,
            41 => Self::VmovsdMerge,
            42 => Self::Vpcmpeqb,
            43 => Self::Vpcmpeqw,
            44 => Self::Vpcmpeqd,
            _ => return None,
        })
    }

    /// Apply a packed (or full-width bitwise/move) operation.
    ///
    /// `a` is the first source (the VEX `vvvv` register or the legacy
    /// destination), `b` is the second source (`r/m`). `width` is 16 or 32
    /// bytes. Scalar, conversion and compare operations return `None`.
    #[must_use]
    pub fn apply_vec(self, a: &[u8; 32], b: &[u8; 32], width: u8) -> Option<[u8; 32]> {
        let full = if width >= 32 { 32 } else { 16 };
        match self {
            Self::Move | Self::Vmov => Some(*b),
            Self::Pxor | Self::Vpxor => Some(xor_bytes(a, b, full)),
            Self::Por | Self::Vpor => Some(or_bytes(a, b, full)),
            Self::Pand | Self::Vpand => Some(and_bytes(a, b, full)),
            Self::Paddd | Self::Vpaddd => Some(lane_u32(a, b, full, u32::wrapping_add)),
            Self::Vpaddw => Some(lane_u16(a, b, full, u16::wrapping_add)),
            Self::Psubd | Self::Vpsubd => Some(lane_u32(a, b, full, u32::wrapping_sub)),
            Self::Vaddps => Some(lane_f32(a, b, full, |x, y| x + y)),
            Self::Vsubps => Some(lane_f32(a, b, full, |x, y| x - y)),
            Self::Vmulps => Some(lane_f32(a, b, full, |x, y| x * y)),
            Self::Vdivps => Some(lane_f32(a, b, full, |x, y| x / y)),
            Self::Vpcmpeqb => Some(lane_eq(a, b, full, 1)),
            Self::Vpcmpeqw => Some(lane_eq(a, b, full, 2)),
            Self::Vpcmpeqd => Some(lane_eq(a, b, full, 4)),
            Self::Vaddpd => Some(lane_f64(a, b, full, |x, y| x + y)),
            Self::Vsubpd => Some(lane_f64(a, b, full, |x, y| x - y)),
            Self::Vmulpd => Some(lane_f64(a, b, full, |x, y| x * y)),
            Self::Vdivpd => Some(lane_f64(a, b, full, |x, y| x / y)),
            _ => None,
        }
    }

    /// Apply a scalar single-precision operation: bits `[width*8-1..32]` of
    /// `a` are preserved, the low 32 bits are replaced by the result.
    /// `width` is 16 for VEX.128/legacy SSE and 32 for a 256-bit register.
    #[must_use]
    pub fn apply_scalar(self, a: &[u8; 32], b: &[u8; 32], width: u8) -> Option<[u8; 32]> {
        let x = f32::from_bits(u32_at(a, 0));
        let y = f32::from_bits(u32_at(b, 0));
        let value = match self {
            Self::Addss | Self::Vaddss => x + y,
            Self::Subss | Self::Vsubss => x - y,
            Self::Mulss | Self::Vmulss => x * y,
            Self::Divss | Self::Vdivss => x / y,
            Self::Sqrtss => x.sqrt(),
            _ => return None,
        };
        let mut out = *a;
        let limit = if width >= 32 { 32 } else { 16 };
        // Bits above the vector width do not belong to this operation; the
        // caller zeroes them for VEX and preserves them for legacy SSE.
        out[4..limit].copy_from_slice(&a[4..limit]);
        put_u32(&mut out, 0, value.to_bits());
        Some(out)
    }

    /// Flags to set and clear for a scalar unordered/ordered compare.
    #[must_use]
    pub fn compare_flags(self, a: &[u8; 32], b: &[u8; 32]) -> Option<(u64, u64)> {
        if !matches!(self, Self::Ucomiss | Self::Vucomiss | Self::Vcomiss) {
            return None;
        }
        let x = f32::from_bits(u32_at(a, 0));
        let y = f32::from_bits(u32_at(b, 0));
        let unordered = x.is_nan() || y.is_nan();
        let mut set = 0u64;
        if unordered || x == y {
            set |= FLAG_ZF;
        }
        if unordered {
            set |= FLAG_PF;
        }
        if unordered || x < y {
            set |= FLAG_CF;
        }
        let clear = FLAG_OF | FLAG_AF | FLAG_SF;
        Some((set, clear))
    }
}

fn u32_at(bytes: &[u8; 32], lane: usize) -> u32 {
    let mut raw = [0u8; 4];
    raw.copy_from_slice(&bytes[lane * 4..lane * 4 + 4]);
    u32::from_le_bytes(raw)
}

fn u64_at(bytes: &[u8; 32], lane: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[lane * 8..lane * 8 + 8]);
    u64::from_le_bytes(raw)
}

fn put_u32(bytes: &mut [u8; 32], lane: usize, value: u32) {
    bytes[lane * 4..lane * 4 + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8; 32], lane: usize, value: u64) {
    bytes[lane * 8..lane * 8 + 8].copy_from_slice(&value.to_le_bytes());
}

fn xor_bytes(a: &[u8; 32], b: &[u8; 32], n: usize) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..n {
        out[i] = a[i] ^ b[i];
    }
    out
}

fn or_bytes(a: &[u8; 32], b: &[u8; 32], n: usize) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..n {
        out[i] = a[i] | b[i];
    }
    out
}

fn and_bytes(a: &[u8; 32], b: &[u8; 32], n: usize) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..n {
        out[i] = a[i] & b[i];
    }
    out
}

/// Packed equality: equal lanes become all-ones, unequal lanes zero.
fn lane_eq(a: &[u8; 32], b: &[u8; 32], n: usize, lane_bytes: usize) -> [u8; 32] {
    let mut out = [0u8; 32];
    for off in (0..n).step_by(lane_bytes) {
        if a[off..off + lane_bytes] == b[off..off + lane_bytes] {
            out[off..off + lane_bytes].fill(0xff);
        }
    }
    out
}

fn lane_u32(a: &[u8; 32], b: &[u8; 32], n: usize, f: fn(u32, u32) -> u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    for lane in 0..n / 4 {
        put_u32(&mut out, lane, f(u32_at(a, lane), u32_at(b, lane)));
    }
    out
}

fn lane_u16(a: &[u8; 32], b: &[u8; 32], n: usize, f: fn(u16, u16) -> u16) -> [u8; 32] {
    let mut out = [0u8; 32];
    for lane in 0..n / 2 {
        let x = u16::from_le_bytes([a[lane * 2], a[lane * 2 + 1]]);
        let y = u16::from_le_bytes([b[lane * 2], b[lane * 2 + 1]]);
        let v = f(x, y).to_le_bytes();
        out[lane * 2] = v[0];
        out[lane * 2 + 1] = v[1];
    }
    out
}

fn lane_f32(a: &[u8; 32], b: &[u8; 32], n: usize, f: fn(f32, f32) -> f32) -> [u8; 32] {
    let mut out = [0u8; 32];
    for lane in 0..n / 4 {
        let x = f32::from_bits(u32_at(a, lane));
        let y = f32::from_bits(u32_at(b, lane));
        put_u32(&mut out, lane, f(x, y).to_bits());
    }
    out
}

fn lane_f64(a: &[u8; 32], b: &[u8; 32], n: usize, f: fn(f64, f64) -> f64) -> [u8; 32] {
    let mut out = [0u8; 32];
    for lane in 0..n / 8 {
        let x = f64::from_bits(u64_at(a, lane));
        let y = f64::from_bits(u64_at(b, lane));
        put_u64(&mut out, lane, f(x, y).to_bits());
    }
    out
}

fn vec_bytes(regs: &Registers, index: u8, width: u8) -> [u8; 32] {
    if width >= 32 {
        regs.read_ymm(index)
    } else {
        let mut out = [0u8; 32];
        out[..16].copy_from_slice(&regs.xmm(index).to_le_bytes());
        out
    }
}

/// Write a VEX result: 256-bit writes fill the whole register, 128-bit writes
/// fill the low half and clear bits 255..128.
fn write_vex_result(regs: &mut Registers, index: u8, value: &[u8; 32], width: u8) {
    if width >= 32 {
        regs.write_ymm(index, value);
    } else {
        let mut low = [0u8; 16];
        low.copy_from_slice(&value[..16]);
        regs.set_xmm(index, u128::from_le_bytes(low));
        regs.zero_ymm_upper(index);
    }
}

/// Write a legacy SSE result: only bits 127..0 change; the YMM upper half is
/// preserved exactly as real hardware does for legacy SSE encodings.
fn write_legacy_result(regs: &mut Registers, index: u8, value: &[u8; 32]) {
    let mut low = [0u8; 16];
    low.copy_from_slice(&value[..16]);
    regs.set_xmm(index, u128::from_le_bytes(low));
}

fn apply_flags(regs: &mut Registers, set: u64, clear: u64) {
    // ZF/PF/CF are always written by a compare; OF/AF/SF are always cleared.
    let all = clear | FLAG_ZF | FLAG_PF | FLAG_CF;
    regs.flags = (regs.flags & !all) | set;
}

/// Execute a legacy two-operand SIMD operation (`dst = dst op src`).
///
/// The YMM upper half is always preserved. VEX opcodes passed here are treated
/// as VEX.128 three-operand operations with `src1 == dst` for convenience; the
/// interpreter and IR lowering normally use [`execute_rrr`] for those.
pub fn execute_rr(regs: &mut Registers, op: SimdOp, dst: u8, src: u8) {
    if op.code() >= 16 {
        execute_rrr(regs, op, dst, dst, src, 16);
        return;
    }
    let a = vec_bytes(regs, dst, 16);
    let b = vec_bytes(regs, src, 16);
    match op {
        SimdOp::Move => write_legacy_result(regs, dst, &b),
        SimdOp::Pxor | SimdOp::Por | SimdOp::Pand | SimdOp::Paddd | SimdOp::Psubd => {
            let result = op
                .apply_vec(&a, &b, 16)
                .expect("packed SIMD op has a vector result");
            write_legacy_result(regs, dst, &result);
        }
        SimdOp::Addss | SimdOp::Subss | SimdOp::Mulss | SimdOp::Divss | SimdOp::Sqrtss => {
            let result = op
                .apply_scalar(&a, &b, 16)
                .expect("scalar SIMD op has a scalar result");
            write_legacy_result(regs, dst, &result);
        }
        SimdOp::Cvtsi2ss => {
            let value = regs.read(Gpr::from_index(src), 4) as i32 as f32;
            let mut result = a;
            put_u32(&mut result, 0, value.to_bits());
            write_legacy_result(regs, dst, &result);
        }
        SimdOp::Cvtss2si => {
            let value = f32::from_bits(u32_at(&a, 0)) as i32;
            regs.write(Gpr::from_index(dst), 4, value as u32 as u64);
        }
        SimdOp::Ucomiss => {
            let (set, clear) = op.compare_flags(&a, &b).expect("compare SIMD op has flags");
            apply_flags(regs, set, clear);
        }
        SimdOp::MovFromGpr => {
            let value = regs.read(Gpr::from_index(src), 8);
            let mut result = a;
            put_u64(&mut result, 0, value);
            write_legacy_result(regs, dst, &result);
        }
        SimdOp::MovToGpr => {
            regs.write(Gpr::from_index(dst), 8, u64_at(&a, 0));
        }
        // VEX variants are dispatched at the top of this function.
        _ => unreachable!("legacy SIMD op set"),
    }
}

/// Execute a VEX non-destructive operation: `dst = op(src1, src2)`.
///
/// `width` is 16 for VEX.128 and 32 for VEX.256. The destination's YMM upper
/// half is cleared for VEX.128 and overwritten for VEX.256. For conversion
/// operations `src2` (CVTSI2SS) or `src1` (CVTSS2SI) denotes a GPR index.
pub fn execute_rrr(regs: &mut Registers, op: SimdOp, dst: u8, src1: u8, src2: u8, width: u8) {
    let width = if width >= 32 { 32 } else { 16 };
    match op {
        SimdOp::Vcvtsi2ss | SimdOp::Vcvtsi2ss64 => {
            let raw = if op == SimdOp::Vcvtsi2ss {
                regs.read(Gpr::from_index(src2), 4)
            } else {
                regs.read(Gpr::from_index(src2), 8)
            };
            let value = if op == SimdOp::Vcvtsi2ss {
                raw as i32 as f32
            } else {
                raw as i64 as f32
            };
            let mut result = vec_bytes(regs, src1, width);
            put_u32(&mut result, 0, value.to_bits());
            write_vex_result(regs, dst, &result, width);
        }
        SimdOp::Vcvtss2si | SimdOp::Vcvtss2si64 => {
            let bits = u32_at(&vec_bytes(regs, src1, width), 0);
            if op == SimdOp::Vcvtss2si {
                let value = f32::from_bits(bits) as i32;
                regs.write(Gpr::from_index(dst), 4, value as u32 as u64);
            } else {
                let value = f32::from_bits(bits) as i64;
                regs.write(Gpr::from_index(dst), 8, value as u64);
            }
        }
        SimdOp::VmovssMerge | SimdOp::VmovsdMerge => {
            let mut out = vec_bytes(regs, src1, width);
            let src = vec_bytes(regs, src2, width);
            let n = if op == SimdOp::VmovssMerge { 4 } else { 8 };
            out[..n].copy_from_slice(&src[..n]);
            write_vex_result(regs, dst, &out, width);
        }
        SimdOp::Vucomiss | SimdOp::Vcomiss => {
            let a = vec_bytes(regs, src1, width);
            let b = vec_bytes(regs, src2, width);
            let (set, clear) = op.compare_flags(&a, &b).expect("compare SIMD op has flags");
            apply_flags(regs, set, clear);
        }
        // Legacy conversion/move helpers may be routed through this entry
        // point by the IR replay path; keep them working with GPR indexes.
        SimdOp::MovFromGpr | SimdOp::Cvtsi2ss => {
            let result = vec_bytes(regs, dst, width);
            let mut out = result;
            let raw = regs.read(Gpr::from_index(src2), 8);
            put_u64(&mut out, 0, raw);
            if op == SimdOp::Cvtsi2ss {
                let value = raw as i32 as f32;
                put_u32(&mut out, 0, value.to_bits());
            }
            write_vex_result(regs, dst, &out, width);
        }
        SimdOp::MovToGpr | SimdOp::Cvtss2si => {
            let a = vec_bytes(regs, src1, width);
            if op == SimdOp::Cvtss2si {
                let value = f32::from_bits(u32_at(&a, 0)) as i32;
                regs.write(Gpr::from_index(dst), 4, value as u32 as u64);
            } else {
                regs.write(Gpr::from_index(dst), 8, u64_at(&a, 0));
            }
        }
        _ => {
            let a = vec_bytes(regs, src1, width);
            let b = vec_bytes(regs, src2, width);
            let result = op
                .apply_vec(&a, &b, width)
                .or_else(|| op.apply_scalar(&a, &b, width))
                .unwrap_or(a);
            write_vex_result(regs, dst, &result, width);
        }
    }
}

// ---- Memory-form VEX (AVX/AVX2) shared execution ---------------------------
//
// One semantic definition for VEX memory operands shared by the interpreter,
// the IR replay path and the native AArch64 emitter. Effective addresses are
// computed with [`effective_address_raw`], exactly like [`crate::jit::IrOp::LoadMem`].

fn norm_width(width: u8) -> u8 {
    if width >= 32 { 32 } else { 16 }
}

/// Compute the effective address of a guest memory operand (`addr_width` bytes).
pub fn mem_ea(regs: &Registers, m: &Mem, addr_width: u8) -> Result<u64> {
    effective_address_raw(
        regs,
        m.base.map_or(0xff, Gpr::index),
        m.index.map_or(0xff, Gpr::index),
        m.scale,
        m.disp,
        addr_width,
    )
}

/// Read a vector memory source: `size` bytes zero-filled to 32, little-endian.
pub fn read_vec_mem_at<M: GuestMemory>(mem: &M, ea: u64, size: u8) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    let n = usize::from(size.min(32));
    mem.read(ea, &mut out[..n])?;
    Ok(out)
}

/// Read a vector memory source at the operand's effective address.
pub fn read_vec_mem<M: GuestMemory>(
    mem: &M,
    regs: &Registers,
    m: &Mem,
    addr_width: u8,
) -> Result<[u8; 32]> {
    let ea = mem_ea(regs, m, addr_width)?;
    read_vec_mem_at(mem, ea, m.size)
}

/// Read an unsigned integer of `size` bytes (1..=8) little-endian from `ea`.
fn read_uint_at<M: GuestMemory>(mem: &M, ea: u64, size: u8) -> Result<u64> {
    let mut bytes = [0u8; 8];
    let n = usize::from(size.clamp(1, 8));
    mem.read(ea, &mut bytes[..n])?;
    Ok(u64::from_le_bytes(bytes))
}

/// Shared VEX memory-form execution: `dst = op(src1_reg, mem_src2)`.
///
/// `mem_src` supplies the second source (r/m). Its access size is `Mem::size`.
/// `width` is 16 (VEX.128) or 32 (VEX.256). Conversion, scalar-merge and
/// compare opcodes follow the same rules as [`execute_rrr`]; `dst` is a GPR
/// index for `VCVTSS2SI*`, a vector index otherwise. Unknown opcodes are an
/// error, never a silent write.
pub fn execute_mem3<M: GuestMemory>(
    regs: &mut Registers,
    mem: &M,
    op: SimdOp,
    dst: u8,
    src1: u8,
    mem_src: &Mem,
    addr_width: u8,
    width: u8,
) -> Result<()> {
    let ea = mem_ea(regs, mem_src, addr_width)?;
    execute_mem3_at(regs, mem, op, dst, src1, ea, mem_src.size, width)
}

/// [`execute_mem3`] with a precomputed effective address `ea` and access
/// `mem_size`. This is the shared core used by every execution path.
pub fn execute_mem3_at<M: GuestMemory>(
    regs: &mut Registers,
    mem: &M,
    op: SimdOp,
    dst: u8,
    src1: u8,
    ea: u64,
    mem_size: u8,
    width: u8,
) -> Result<()> {
    let width = norm_width(width);
    match op {
        SimdOp::Vcvtsi2ss | SimdOp::Vcvtsi2ss64 => {
            // Integer source is read from memory, not a GPR or a vector.
            let raw = read_uint_at(mem, ea, mem_size)?;
            let value = if op == SimdOp::Vcvtsi2ss {
                raw as i32 as f32
            } else {
                raw as i64 as f32
            };
            let mut result = vec_bytes(regs, src1, width);
            put_u32(&mut result, 0, value.to_bits());
            write_vex_result(regs, dst, &result, width);
        }
        SimdOp::Vcvtss2si | SimdOp::Vcvtss2si64 => {
            let b = read_vec_mem_at(mem, ea, mem_size)?;
            let bits = u32_at(&b, 0);
            if op == SimdOp::Vcvtss2si {
                let value = f32::from_bits(bits) as i32;
                regs.write(Gpr::from_index(dst), 4, value as u32 as u64);
            } else {
                let value = f32::from_bits(bits) as i64;
                regs.write(Gpr::from_index(dst), 8, value as u64);
            }
        }
        SimdOp::VmovssMerge | SimdOp::VmovsdMerge => {
            let b = read_vec_mem_at(mem, ea, mem_size)?;
            let mut out = vec_bytes(regs, src1, width);
            let n = if op == SimdOp::VmovssMerge { 4 } else { 8 };
            out[..n].copy_from_slice(&b[..n]);
            write_vex_result(regs, dst, &out, width);
        }
        SimdOp::Vucomiss | SimdOp::Vcomiss => {
            let a = vec_bytes(regs, src1, width);
            let b = read_vec_mem_at(mem, ea, mem_size)?;
            let (set, clear) = op.compare_flags(&a, &b).expect("compare SIMD op has flags");
            apply_flags(regs, set, clear);
        }
        _ => {
            let a = vec_bytes(regs, src1, width);
            let b = read_vec_mem_at(mem, ea, mem_size)?;
            let result = op
                .apply_vec(&a, &b, width)
                .or_else(|| op.apply_scalar(&a, &b, width))
                .ok_or(NexError::Unsupported("unsupported VEX memory opcode"))?;
            write_vex_result(regs, dst, &result, width);
        }
    }
    Ok(())
}

/// Shared VEX single-source memory execution: `dst = op(mem)`.
///
/// Used for memory sources that replace `src1` rather than `src2`
/// (`VCVTSS2SI*`). `mem.size` bytes are read, zero-filled to 32.
pub fn execute_mem1<M: GuestMemory>(
    regs: &mut Registers,
    mem: &M,
    op: SimdOp,
    dst: u8,
    mem_src: &Mem,
    addr_width: u8,
    width: u8,
) -> Result<()> {
    let ea = mem_ea(regs, mem_src, addr_width)?;
    execute_mem1_at(regs, mem, op, dst, ea, mem_src.size, width)
}

/// [`execute_mem1`] with a precomputed effective address and access size.
pub fn execute_mem1_at<M: GuestMemory>(
    regs: &mut Registers,
    mem: &M,
    op: SimdOp,
    dst: u8,
    ea: u64,
    mem_size: u8,
    width: u8,
) -> Result<()> {
    let width = norm_width(width);
    let b = read_vec_mem_at(mem, ea, mem_size)?;
    match op {
        SimdOp::Vcvtss2si | SimdOp::Vcvtss2si64 => {
            let bits = u32_at(&b, 0);
            if op == SimdOp::Vcvtss2si {
                let value = f32::from_bits(bits) as i32;
                regs.write(Gpr::from_index(dst), 4, value as u32 as u64);
            } else {
                let value = f32::from_bits(bits) as i64;
                regs.write(Gpr::from_index(dst), 8, value as u64);
            }
        }
        SimdOp::Vmov => {
            // Full-width load: `dst = mem`, upper lane cleared/overwritten.
            write_vex_result(regs, dst, &b, width);
        }
        _ => {
            // Single-source vector op applied to `b` with a zeroed other input.
            let zero = [0u8; 32];
            let result = op
                .apply_vec(&zero, &b, width)
                .or_else(|| op.apply_scalar(&zero, &b, width))
                .ok_or(NexError::Unsupported("unsupported VEX memory opcode"))?;
            write_vex_result(regs, dst, &result, width);
        }
    }
    Ok(())
}

/// Shared VEX memory-store execution: store `mem_dst.size` bytes of `src`
/// to `mem_dst`.
///
/// Scalar `VMOVSS`/`VMOVSD` stores write only 4/8 bytes; packed moves store
/// `width`. Only `src`'s low bytes are written; nothing is read back.
pub fn execute_mem_store<M: GuestMemory>(
    regs: &Registers,
    mem: &mut M,
    mem_dst: &Mem,
    addr_width: u8,
    src: u8,
) -> Result<()> {
    let ea = mem_ea(regs, mem_dst, addr_width)?;
    execute_mem_store_at(regs, mem, ea, src, mem_dst.size)
}

/// [`execute_mem_store`] with a precomputed effective address and access size.
pub fn execute_mem_store_at<M: GuestMemory>(
    regs: &Registers,
    mem: &mut M,
    ea: u64,
    src: u8,
    size: u8,
) -> Result<()> {
    let value = vec_bytes(regs, src, 32);
    let n = usize::from(size.clamp(1, 32));
    mem.write(ea, &value[..n])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::GuestArch;

    fn lanes(values: [u32; 8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, value) in values.iter().enumerate() {
            put_u32(&mut out, i, *value);
        }
        out
    }

    #[test]
    fn simd_helper_matches_expected_results() {
        let mut regs = Registers::new(GuestArch::X64);
        regs.set_xmm(0, u128::from(1u32) | (u128::from(2u32) << 32));
        regs.set_xmm(1, u128::from(10u32) | (u128::from(20u32) << 32));
        execute_rr(&mut regs, SimdOp::Paddd, 0, 1);
        assert_eq!(regs.xmm(0) as u32, 11);
        execute_rr(&mut regs, SimdOp::Pxor, 0, 1);
        assert_eq!(regs.xmm(0) as u32, 1); // 11 xor 10
    }

    #[test]
    fn simd_op_codes_round_trip() {
        for code in 0..=45u64 {
            let op = SimdOp::from_code(code).expect("every code is assigned");
            assert_eq!(op.code(), code);
        }
        assert_eq!(SimdOp::from_code(46), None);
    }

    #[test]
    fn packed_ops_process_all_eight_lanes() {
        let a = lanes([1, 2, 3, 4, 5, 6, 7, 8]);
        let b = lanes([10, 20, 30, 40, 50, 60, 70, 80]);
        let out = SimdOp::Vpaddd.apply_vec(&a, &b, 32).unwrap();
        assert_eq!(out, lanes([11, 22, 33, 44, 55, 66, 77, 88]));
        let out = SimdOp::Vpsubd.apply_vec(&a, &b, 32).unwrap();
        assert_eq!(u32_at(&out, 7), 8u32.wrapping_sub(80));
        let a = lanes([1, 2, 3, 4, 5, 6, 7, 8].map(|v| v as f32).map(f32::to_bits));
        let out = SimdOp::Vaddps.apply_vec(&a, &b.map(|_| 0), 32).unwrap();
        assert_eq!(f32::from_bits(u32_at(&out, 7)), 8.0);
    }

    #[test]
    fn three_operand_form_and_upper_lane_rules() {
        let mut regs = Registers::new(GuestArch::X64);
        let mut src1 = [0u8; 32];
        src1[..16].copy_from_slice(&[0x11u8; 16]);
        src1[16..].copy_from_slice(&[0xaa; 16]);
        regs.write_ymm(1, &src1);
        regs.write_ymm(2, &lanes([1, 2, 3, 4, 5, 6, 7, 8]));

        // VEX.128: dst = src1 ^ src2 with bits 255..128 cleared.
        execute_rrr(&mut regs, SimdOp::Vpxor, 0, 1, 2, 16);
        let out = regs.read_ymm(0);
        assert_eq!(u32_at(&out, 0), 0x1111_1110);
        assert_eq!(&out[16..], &[0u8; 16]);

        // VEX.256: all eight lanes come from src1/src2.
        execute_rrr(&mut regs, SimdOp::Vpxor, 0, 1, 2, 32);
        let out = regs.read_ymm(0);
        assert_eq!(
            &out[16..],
            &[
                0xaf, 0xaa, 0xaa, 0xaa, 0xac, 0xaa, 0xaa, 0xaa, 0xad, 0xaa, 0xaa, 0xaa, 0xa2, 0xaa,
                0xaa, 0xaa
            ]
        );
        assert_eq!(u32_at(&out, 7), 0xaaaa_aaaa ^ 8);

        // Legacy write preserves the upper lane; VEX.128 write clears it.
        regs.write_ymm(0, &[0x55; 32]);
        execute_rr(&mut regs, SimdOp::Move, 0, 2);
        assert_eq!(&regs.read_ymm(0)[16..], &[0x55; 16]);
        execute_rrr(&mut regs, SimdOp::Vmov, 0, 0, 2, 16);
        assert_eq!(&regs.read_ymm(0)[16..], &[0u8; 16]);
    }

    #[test]
    fn scalar_and_compare_helpers() {
        let mut regs = Registers::new(GuestArch::X64);
        let a = lanes([3.0f32.to_bits(), 7, 8, 9, 10, 11, 12, 13]);
        let b = lanes([2.0f32.to_bits(), 0, 0, 0, 0, 0, 0, 0]);
        regs.write_ymm(1, &a);
        regs.write_ymm(2, &b);
        execute_rrr(&mut regs, SimdOp::Vaddss, 0, 1, 2, 16);
        let out = regs.read_ymm(0);
        assert_eq!(f32::from_bits(u32_at(&out, 0)), 5.0);
        assert_eq!(u32_at(&out, 1), 7); // merge with src1, not dst
        assert_eq!(&out[16..], &[0u8; 16]);

        execute_rrr(&mut regs, SimdOp::Vucomiss, 0, 1, 2, 16);
        assert!(!regs.flag(FLAG_ZF));
        assert!(!regs.flag(FLAG_CF));

        let nan = lanes([f32::NAN.to_bits(), 0, 0, 0, 0, 0, 0, 0]);
        regs.write_ymm(1, &nan);
        execute_rrr(&mut regs, SimdOp::Vcomiss, 0, 1, 2, 16);
        assert!(regs.flag(FLAG_ZF));
        assert!(regs.flag(FLAG_PF));
        assert!(regs.flag(FLAG_CF));
        assert!(!regs.flag(FLAG_OF));
    }

    #[test]
    fn conversion_helpers() {
        let mut regs = Registers::new(GuestArch::X64);
        // `src2` of VCVTSI2SS is a GPR index (RCX = 1), not a vector register.
        regs.write(Gpr::Rcx, 4, 9);
        regs.write_ymm(0, &lanes([0xff; 8])); // merge source (vvvv = 0)
        execute_rrr(&mut regs, SimdOp::Vcvtsi2ss, 2, 0, 1, 16);
        let out = regs.read_ymm(2);
        assert_eq!(f32::from_bits(u32_at(&out, 0)), 9.0);
        assert_eq!(u32_at(&out, 1), 0xff); // preserved merge lane
        assert_eq!(&out[16..], &[0u8; 16]);

        // `src1` of VCVTSS2SI is the vector source; `dst` is a GPR index.
        execute_rrr(&mut regs, SimdOp::Vcvtss2si, 3, 2, 0, 16);
        assert_eq!(regs.read(Gpr::Rbx, 4), 9);
    }
    fn packed_f32(v: [f32; 4]) -> u128 {
        let mut b = [0u8; 16];
        for (i, x) in v.iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&x.to_bits().to_le_bytes());
        }
        u128::from_le_bytes(b)
    }

    #[test]
    fn memory_form_vaddps_known_values() {
        use nexarch_common::FlatMemory;
        let mut regs = Registers::new(GuestArch::X64);
        // src1 = [10,20,30,40]; memory src2 = [1.5,-2,3.25,4]
        regs.set_xmm(1, {
            let mut b = [0u8; 16];
            for (i, v) in [10.0f32, 20.0, 30.0, 40.0].iter().enumerate() {
                b[i * 4..i * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
            }
            u128::from_le_bytes(b)
        });
        let mut data = [0u8; 16];
        for (i, v) in [1.5f32, -2.0, 3.25, 4.0].iter().enumerate() {
            data[i * 4..i * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
        }
        let mem = FlatMemory::from_bytes(0x100, data.to_vec());
        let m = Mem::new(Some(Gpr::from_index(2)), None, 1, 0, 16);
        regs.write(Gpr::from_index(2), 8, 0x100);
        execute_mem3(&mut regs, &mem, SimdOp::Vaddps, 0, 1, &m, 8, 16).unwrap();
        let out = regs.read_ymm(0);
        assert_eq!(f32::from_bits(u32_at(&out, 0)), 11.5);
        assert_eq!(f32::from_bits(u32_at(&out, 1)), 18.0);
        assert_eq!(f32::from_bits(u32_at(&out, 2)), 33.25);
        assert_eq!(f32::from_bits(u32_at(&out, 3)), 44.0);
        assert_eq!(&out[16..], &[0u8; 16]); // VEX.128 clears upper
    }

    #[test]
    fn memory_form_scalar_merge_and_store_known_values() {
        use nexarch_common::FlatMemory;
        let mut regs = Registers::new(GuestArch::X64);
        regs.set_xmm(0, packed_f32([9.0, 8.0, 7.0, 6.0]));
        regs.ymm_upper[0].fill(0x55);
        let mem = FlatMemory::from_bytes(0, 2.5f32.to_le_bytes().to_vec());
        let m = Mem::new(None, None, 1, 0, 4);
        // vmovss xmm0, [mem]: scalar from mem, rest from dst, upper cleared.
        execute_mem3(&mut regs, &mem, SimdOp::VmovssMerge, 0, 0, &m, 8, 16).unwrap();
        let out = regs.read_ymm(0);
        assert_eq!(f32::from_bits(u32_at(&out, 0)), 2.5);
        assert_eq!(f32::from_bits(u32_at(&out, 1)), 8.0);
        assert_eq!(f32::from_bits(u32_at(&out, 2)), 7.0);
        assert_eq!(f32::from_bits(u32_at(&out, 3)), 6.0);
        assert_eq!(&out[16..], &[0u8; 16]);
    }

    #[test]
    fn memory_form_conversions_known_values() {
        use nexarch_common::FlatMemory;
        let mut regs = Registers::new(GuestArch::X64);
        regs.set_xmm(1, packed_f32([100.0, 5.0, 6.0, 7.0]));
        // vcvtsi2ss from 32-bit integer memory
        let mem = FlatMemory::from_bytes(0, 7i32.to_le_bytes().to_vec());
        let m = Mem::new(None, None, 1, 0, 4);
        execute_mem3(&mut regs, &mem, SimdOp::Vcvtsi2ss, 0, 1, &m, 8, 16).unwrap();
        let out = regs.read_ymm(0);
        assert_eq!(f32::from_bits(u32_at(&out, 0)), 7.0);
        assert_eq!(f32::from_bits(u32_at(&out, 1)), 5.0); // merge lane from src1
        // vcvtss2si from scalar-f32 memory
        let mem = FlatMemory::from_bytes(0, 42.9f32.to_bits().to_le_bytes().to_vec());
        let mut regs2 = Registers::new(GuestArch::X64);
        execute_mem1(&mut regs2, &mem, SimdOp::Vcvtss2si, 3, &m, 8, 16).unwrap();
        assert_eq!(regs2.read(Gpr::Rbx, 4), 42);
    }

    #[test]
    fn memory_form_store_known_values() {
        use nexarch_common::FlatMemory;
        let mut regs = Registers::new(GuestArch::X64);
        regs.set_xmm(1, packed_f32([3.5, 1.0, 2.0, 3.0]));
        let mut mem = FlatMemory::from_bytes(0, vec![0u8; 16]);
        let m = Mem::new(None, None, 1, 0, 4);
        // scalar store writes only 4 bytes
        execute_mem_store(&regs, &mut mem, &m, 8, 1).unwrap();
        let mut buf = [0u8; 16];
        mem.read(0, &mut buf).unwrap();
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(buf[0..4].try_into().unwrap())),
            3.5
        );
        assert_eq!(&buf[4..], &[0u8; 12]);
    }
}
