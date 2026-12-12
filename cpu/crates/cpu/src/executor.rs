//! Instruction interpreter and the shared operand/flag helpers.
//!
//! [`Executor::step`] fetches bytes at `regs.rip` through [`GuestMemory`],
//! decodes them, executes the operation and advances RIP. Branches overwrite
//! RIP with their (already sign-extended) target and report
//! [`StepOutcome::BranchTaken`]; `HLT` reports [`StepOutcome::Halted`].
//!
//! The free functions in this module (`read_operand`, `write_operand`,
//! `effective_address_raw`, `cond_true`, ...) are also used by the IR
//! recompiler, so the interpreter and the IR interpreter cannot drift apart.

use nexarch_common::{GuestArch, GuestMemory, NexError, Result};

use crate::{
    FLAG_AF, FLAG_CF, FLAG_DF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF, MAX_INSN_LEN,
    decoder::{Cond, Decoder, Instruction, Mem, Opcode, Operand, Reg8Encoding},
    registers::{Gpr, Registers, ShiftKind, flags},
    simd::SimdOp,
};

/// Result of one interpreter step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// A normal instruction was executed.
    Stepped,
    /// Guest executed `HLT`.
    Halted,
    /// A branch, call or ret transferred control to this address.
    BranchTaken(u64),
}

/// Read `size` little-endian bytes from guest memory. Sizes 1..8 are accepted.
pub(crate) fn read_bytes<M: GuestMemory>(mem: &M, addr: u64, size: u8) -> Result<u64> {
    if size == 0 || size > 8 {
        return Err(NexError::Other(format!(
            "invalid memory operand size {size}"
        )));
    }
    let mut value = 0u64;
    for i in 0..size {
        let byte = mem.read_u8(addr.wrapping_add(u64::from(i)))?;
        value |= u64::from(byte) << (8 * i);
    }
    Ok(value)
}

/// Write the low `size` bytes of `value` to guest memory.
pub(crate) fn write_bytes<M: GuestMemory>(
    mem: &mut M,
    addr: u64,
    value: u64,
    size: u8,
) -> Result<()> {
    if size == 0 || size > 8 {
        return Err(NexError::Other(format!(
            "invalid memory operand size {size}"
        )));
    }
    for i in 0..size {
        mem.write_u8(addr.wrapping_add(u64::from(i)), (value >> (8 * i)) as u8)?;
    }
    Ok(())
}

/// Round to the nearest integer, ties to even (x87 default rounding).
pub(crate) fn x87_round_nearest_even(v: f64) -> f64 {
    if !v.is_finite() {
        return v;
    }
    let floor = v.floor();
    let diff = v - floor;
    if diff < 0.5 {
        floor
    } else if diff > 0.5 {
        floor + 1.0
    } else if (floor % 2.0) == 0.0 {
        floor
    } else {
        floor + 1.0
    }
}

/// Convert a floating value to an integer bit pattern of `size` bytes
/// (2, 4 or 8). `trunc` selects truncation toward zero (FISTTP);
/// otherwise round-to-nearest-even is used (FIST/FISTP). Out-of-range
/// and NaN results yield the x87 indefinite integer for the width.
pub(crate) fn x87_int_bits(v: f64, size: u8, trunc: bool) -> u64 {
    let r = if trunc {
        v.trunc()
    } else {
        x87_round_nearest_even(v)
    };
    let (min, max, indefinite): (f64, f64, u64) = match size {
        2 => (-32768.0, 32767.0, 0x8000),
        8 => (
            -9_223_372_036_854_775_808.0,
            9_223_372_036_854_775_807.0,
            0x8000_0000_0000_0000,
        ),
        _ => (-2_147_483_648.0, 2_147_483_647.0, 0x8000_0000),
    };
    if r.is_nan() || r < min || r > max {
        return indefinite;
    }
    (r as i64 as u64) & flags::mask(size)
}

/// Decode an 80-bit x87 extended value (10-byte little-endian) to `f64`.
pub(crate) fn x87_from_m80(b: &[u8; 10]) -> f64 {
    let mant = u64::from_le_bytes(b[..8].try_into().unwrap());
    let se = u16::from_le_bytes(b[8..].try_into().unwrap());
    let sign = se & 0x8000 != 0;
    let exp = i32::from(se & 0x7fff);
    if exp == 0x7fff {
        return if mant == 0x8000_0000_0000_0000 {
            if sign {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        } else {
            f64::NAN
        };
    }
    if exp == 0 && mant == 0 {
        return if sign { -0.0 } else { 0.0 };
    }
    let v = mant as f64 * 2f64.powi(exp - 16383 - 63);
    if sign { -v } else { v }
}

/// Encode an `f64` as an 80-bit x87 extended value.
pub(crate) fn x87_to_m80(v: f64) -> [u8; 10] {
    let mut out = [0u8; 10];
    if v == 0.0 {
        out[9] = if v.is_sign_negative() { 0x80 } else { 0 };
        return out;
    }
    if v.is_nan() {
        out[..8].copy_from_slice(&0xc000_0000_0000_0000u64.to_le_bytes());
        out[9] = 0x7f;
        return out;
    }
    if v.is_infinite() {
        out[..8].copy_from_slice(&0x8000_0000_0000_0000u64.to_le_bytes());
        out[9] = if v.is_sign_negative() { 0xff } else { 0x7f };
        return out;
    }
    let sign = u16::from(v.is_sign_negative());
    let mut av = v.abs();
    let mut e = 0i32;
    while av >= 2.0 {
        av /= 2.0;
        e += 1;
    }
    while av < 1.0 {
        av *= 2.0;
        e -= 1;
    }
    let exp80 = e + 16383;
    let mant = (1u64 << 63) | (((av - 1.0) * 9_223_372_036_854_775_808.0) as u64);
    out[..8].copy_from_slice(&mant.to_le_bytes());
    out[8..].copy_from_slice(&((sign << 15) | (exp80 as u16 & 0x7fff)).to_le_bytes());
    out
}

/// Compute an effective address from explicit register indexes.
///
/// `base == 0xff` means "no base"; combined with `scale == 0` it denotes
/// RIP-relative addressing, whose base is the address of the next instruction.
pub(crate) fn effective_address_raw(
    regs: &Registers,
    base: u8,
    index: u8,
    scale: u8,
    disp: i64,
    addr_width: u8,
) -> Result<u64> {
    if scale > 1 && !scale.is_power_of_two() {
        return Err(NexError::Other("invalid address scale".to_owned()));
    }
    let mut addr = if scale == 0 && base == 0xff {
        regs.rip.wrapping_add(disp as u64)
    } else {
        let mut a = if base == 0xff {
            0
        } else {
            regs.read(Gpr::from_index(base), 8)
        };
        if index != 0xff {
            a = a.wrapping_add(
                regs.read(Gpr::from_index(index), 8)
                    .wrapping_mul(u64::from(scale.max(1))),
            );
        }
        a.wrapping_add(disp as u64)
    };
    if addr_width == 2 {
        addr &= 0xffff;
    } else if addr_width == 4 {
        addr &= 0xffff_ffff;
    }
    Ok(addr)
}

/// Effective address of a decoded memory operand.
pub(crate) fn effective_address(regs: &Registers, mem: &Mem, insn: &Instruction) -> Result<u64> {
    let addr = effective_address_raw(
        regs,
        mem.base.map_or(0xff, Gpr::index),
        mem.index.map_or(0xff, Gpr::index),
        mem.scale,
        mem.disp,
        insn.addr_width,
    )?;
    let with_segment = match insn.segment_override() {
        Some(0x64) => addr.wrapping_add(regs.fs_base),
        Some(0x65) => addr.wrapping_add(regs.gs_base),
        _ => addr,
    };
    Ok(match insn.addr_width {
        2 => with_segment & 0xffff,
        4 => with_segment & 0xffff_ffff,
        _ => with_segment,
    })
}

/// Read one operand at an explicit width. `slot` selects the out-of-band
/// high-byte marker recorded by the decoder.
pub(crate) fn read_operand<M: GuestMemory>(
    regs: &Registers,
    mem: &M,
    insn: &Instruction,
    op: &Operand,
    width: u8,
    slot: usize,
) -> Result<u64> {
    match op {
        Operand::Xmm(_) | Operand::Ymm(_) => Err(NexError::Unsupported("SIMD operand in GPR path")),
        Operand::Reg(r) => match insn.reg8.get(slot).copied().flatten() {
            Some(Reg8Encoding::Low(idx)) => Ok(regs.read(Gpr::from_index(idx), 1)),
            Some(Reg8Encoding::High(h)) => Ok((regs.gpr[usize::from(h & 7)] >> 8) & 0xff),
            None => Ok(regs.read(*r, width)),
        },
        Operand::Imm(v) => Ok(v & flags::mask(width)),
        Operand::Mem(m) => read_bytes(mem, effective_address(regs, m, insn)?, m.size),
    }
}

/// Write one operand at an explicit width.
pub(crate) fn write_operand<M: GuestMemory>(
    regs: &mut Registers,
    mem: &mut M,
    insn: &Instruction,
    op: &Operand,
    width: u8,
    slot: usize,
    value: u64,
) -> Result<()> {
    match op {
        Operand::Reg(r) => match insn.reg8.get(slot).copied().flatten() {
            Some(Reg8Encoding::Low(idx)) => {
                regs.write(Gpr::from_index(idx), 1, value);
                Ok(())
            }
            Some(Reg8Encoding::High(h)) => {
                let i = usize::from(h & 7);
                regs.gpr[i] = (regs.gpr[i] & !0xff00) | ((value & 0xff) << 8);
                Ok(())
            }
            None => {
                regs.write(*r, width, value);
                Ok(())
            }
        },
        Operand::Xmm(_) | Operand::Ymm(_) => Err(NexError::Unsupported("SIMD operand in GPR path")),
        Operand::Imm(_) => Err(NexError::Other("immediate is not writable".to_owned())),
        Operand::Mem(m) => {
            let addr = effective_address(regs, m, insn)?;
            write_bytes(mem, addr, value, m.size)
        }
    }
}

/// Evaluate a condition code against the current flags.
pub(crate) fn cond_true(regs: &Registers, cond: Cond) -> bool {
    let cf = regs.flag(FLAG_CF);
    let zf = regs.flag(FLAG_ZF);
    let sf = regs.flag(FLAG_SF);
    let of = regs.flag(FLAG_OF);
    let pf = regs.flag(FLAG_PF);
    match cond {
        Cond::E => zf,
        Cond::Ne => !zf,
        Cond::L => sf != of,
        Cond::Ge => sf == of,
        Cond::Le => zf || sf != of,
        Cond::G => !zf && sf == of,
        Cond::A => !cf && !zf,
        Cond::Ae => !cf,
        Cond::B => cf,
        Cond::Be => cf || zf,
        Cond::S => sf,
        Cond::Ns => !sf,
        Cond::O => of,
        Cond::No => !of,
        Cond::P => pf,
        Cond::Np => !pf,
    }
}

fn shift_kind(op: Opcode) -> Option<ShiftKind> {
    match op {
        Opcode::Shl => Some(ShiftKind::Shl),
        Opcode::Shr => Some(ShiftKind::Shr),
        Opcode::Sar => Some(ShiftKind::Sar),
        Opcode::Rol => Some(ShiftKind::Rol),
        Opcode::Ror => Some(ShiftKind::Ror),
        _ => None,
    }
}

fn punpck(a: u128, b: u128, size: u32, high: bool) -> u128 {
    // `size` is bytes per lane; a 128-bit register holds 16/size lanes.
    let lanes = 16 / size;
    let half = lanes / 2;
    let start = if high { half } else { 0 };
    let lane = |value: u128, index: u32| -> u128 {
        let shift = index * size * 8;
        match size {
            1 => u128::from(((value >> shift) & 0xff) as u8),
            2 => u128::from(((value >> shift) & 0xffff) as u16),
            4 => u128::from(((value >> shift) & 0xffff_ffff) as u32),
            _ => (value >> shift) & u64::MAX as u128,
        }
    };
    let mut out = 0u128;
    for i in 0..half {
        out |= lane(a, start + i) << (2 * i * size * 8);
        out |= lane(b, start + i) << ((2 * i + 1) * size * 8);
    }
    out
}

fn pack_saturate(a: u128, b: u128, kind: u32) -> u128 {
    // kind 0: i16->i8 signed, 1: i16->u8 unsigned, 2: i32->i16 signed
    let mut out = 0u128;
    if kind == 2 {
        let mut parts = [0u16; 8];
        for (i, chunk) in a.to_le_bytes().chunks_exact(4).enumerate() {
            let v = i32::from_le_bytes(chunk.try_into().unwrap())
                .clamp(i16::MIN as i32, i16::MAX as i32);
            parts[i] = v as u16;
        }
        for (i, chunk) in b.to_le_bytes().chunks_exact(4).enumerate() {
            let v = i32::from_le_bytes(chunk.try_into().unwrap())
                .clamp(i16::MIN as i32, i16::MAX as i32);
            parts[4 + i] = v as u16;
        }
        for (i, part) in parts.iter().enumerate() {
            out |= u128::from(*part) << (i * 16);
        }
        return out;
    }
    let mut parts = [0u8; 16];
    for (i, chunk) in a.to_le_bytes().chunks_exact(2).enumerate() {
        let v = i16::from_le_bytes(chunk.try_into().unwrap());
        parts[i] = if kind == 0 {
            v.clamp(i8::MIN as i16, i8::MAX as i16) as u8
        } else {
            v.clamp(0, u8::MAX as i16) as u8
        };
    }
    for (i, chunk) in b.to_le_bytes().chunks_exact(2).enumerate() {
        let v = i16::from_le_bytes(chunk.try_into().unwrap());
        parts[8 + i] = if kind == 0 {
            v.clamp(i8::MIN as i16, i8::MAX as i16) as u8
        } else {
            v.clamp(0, u8::MAX as i16) as u8
        };
    }
    u128::from_le_bytes(parts)
}

fn pshufd(a: u128, imm: u64) -> u128 {
    let mut out = 0u128;
    for i in 0..4 {
        let sel = ((imm >> (i * 2)) & 3) as u32;
        out |= ((a >> (sel * 32)) & 0xffff_ffff) << (i * 32);
    }
    out
}

/// GF(2^8) multiplication modulo the AES polynomial x^8+x^4+x^3+x+1.
fn aes_gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p: u8 = 0;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

/// AES S-box, generated once (multiplicative inverse + affine transform).
fn aes_sbox() -> &'static [u8; 256] {
    static BOX: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    BOX.get_or_init(|| {
        // exp/log tables with generator 3.
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u8 = 1;
        for i in 0..255 {
            exp[i] = x;
            log[x as usize] = i as u8;
            x = aes_gf_mul(x, 3);
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        let mut out = [0u8; 256];
        for (i, slot) in out.iter_mut().enumerate() {
            let inv = if i == 0 {
                0
            } else {
                exp[255 - log[i] as usize]
            };
            let mut s = inv;
            for shift in [1u32, 2, 3, 4] {
                s ^= inv.rotate_left(shift);
            }
            *slot = s ^ 0x63;
        }
        out
    })
}

/// Inverse AES S-box, generated once from the forward table.
fn aes_inv_sbox() -> &'static [u8; 256] {
    static BOX: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    BOX.get_or_init(|| {
        let fwd = aes_sbox();
        let mut out = [0u8; 256];
        for (i, v) in fwd.iter().enumerate() {
            out[*v as usize] = i as u8;
        }
        out
    })
}

/// AES ShiftRows (or its inverse) on a column-major 16-byte state
/// (byte `col*4+row`). Forward rotates row `r` left by `r` columns.
fn aes_shift_rows(state: [u8; 16], inverse: bool) -> [u8; 16] {
    let mut out = [0u8; 16];
    for row in 0..4 {
        for col in 0..4 {
            let src_col = if inverse {
                (col + 4 - row) % 4
            } else {
                (col + row) % 4
            };
            out[col * 4 + row] = state[src_col * 4 + row];
        }
    }
    out
}

/// AES MixColumns (or its inverse) on a column-major 16-byte state.
fn aes_mix_columns(state: [u8; 16], inverse: bool) -> [u8; 16] {
    let coeffs: [[u8; 4]; 4] = if inverse {
        [
            [14, 11, 13, 9],
            [9, 14, 11, 13],
            [13, 9, 14, 11],
            [11, 13, 9, 14],
        ]
    } else {
        [[2, 3, 1, 1], [1, 2, 3, 1], [1, 1, 2, 3], [3, 1, 1, 2]]
    };
    let mut out = [0u8; 16];
    for col in 0..4 {
        let a = &state[col * 4..col * 4 + 4];
        for (r, row) in coeffs.iter().enumerate() {
            let mut v = 0u8;
            for k in 0..4 {
                v ^= aes_gf_mul(a[k], row[k]);
            }
            out[col * 4 + r] = v;
        }
    }
    out
}

/// Carryless (GF(2) polynomial) multiplication of two 64-bit values,
/// returning the low 64 bits of the 127-bit product.
fn pclmul64(a: u64, b: u64) -> u64 {
    let mut result: u128 = 0;
    for i in 0..64 {
        if (b >> i) & 1 == 1 {
            result ^= u128::from(a) << i;
        }
    }
    result as u64
}

fn pshufb(a: u128, b: u128) -> u128 {
    let a_bytes = a.to_le_bytes();
    let b_bytes = b.to_le_bytes();
    let mut out = [0u8; 16];
    for i in 0..16 {
        let control = b_bytes[i];
        if control & 0x80 == 0 {
            out[i] = a_bytes[(control & 0x0f) as usize];
        }
    }
    u128::from_le_bytes(out)
}

/// Packed lane shifts. `mode`: 0 = logical left, 1 = logical right,
/// 2 = arithmetic right. `lane_bits` is 16, 32 or 64.
fn packed_shift(a: u128, lane_bits: u32, mode: u32, count: u64) -> u128 {
    let lanes = 128 / lane_bits;
    let mask: u128 = if lane_bits >= 128 {
        u128::MAX
    } else {
        (1u128 << lane_bits) - 1
    };
    let mut out = 0u128;
    for i in 0..lanes {
        let shift = i * lane_bits;
        let lane = (a >> shift) & mask;
        let value: u128 = if count >= u64::from(lane_bits) {
            if mode == 2 && lane >> (lane_bits - 1) & 1 == 1 {
                mask
            } else {
                0
            }
        } else {
            let c = count as u32;
            match mode {
                0 => (lane << c) & mask,
                1 => lane >> c,
                _ => {
                    let sign = (lane >> (lane_bits - 1)) & 1;
                    let mut r = lane >> c;
                    let fill = if sign == 1 && c > 0 {
                        mask << (lane_bits - c)
                    } else {
                        0
                    };
                    r | (fill & mask)
                }
            }
        };
        out |= value << shift;
    }
    out
}

fn pcmpeq_u128(a: u128, b: u128, lane_bytes: usize) -> u128 {
    let mut out = 0u128;
    let lanes = 16 / lane_bytes;
    let mask: u128 = (1u128 << (lane_bytes * 8)) - 1;
    for i in 0..lanes {
        let shift = i * lane_bytes * 8;
        if (a >> shift) & mask == (b >> shift) & mask {
            out |= mask << shift;
        }
    }
    out
}

fn packed_byte_shift(a: u128, right: bool, count: u64) -> u128 {
    if count >= 16 {
        return 0;
    }
    let bytes = a.to_le_bytes();
    let mut out = [0u8; 16];
    let c = count as usize;
    if right {
        out[..16 - c].copy_from_slice(&bytes[c..]);
    } else {
        out[c..].copy_from_slice(&bytes[..16 - c]);
    }
    u128::from_le_bytes(out)
}

fn read_xmm_operand<M: GuestMemory>(
    regs: &Registers,
    mem: &M,
    insn: &Instruction,
    op: &Operand,
    slot: usize,
) -> Result<u128> {
    match op {
        Operand::Xmm(index) => Ok(regs.xmm(*index)),
        Operand::Ymm(index) => {
            let bytes = regs.read_ymm(*index);
            let mut low = [0u8; 16];
            low.copy_from_slice(&bytes[..16]);
            Ok(u128::from_le_bytes(low))
        }
        Operand::Mem(m) => {
            let mut bytes = [0u8; 16];
            let size = m.size.min(16) as usize;
            mem.read(effective_address(regs, m, insn)?, &mut bytes[..size])?;
            Ok(u128::from_le_bytes(bytes))
        }
        Operand::Reg(r) => Ok(u128::from(regs.read(*r, 8))),
        Operand::Imm(v) => Ok(u128::from(*v)),
    }
}

fn write_xmm_operand<M: GuestMemory>(
    regs: &mut Registers,
    mem: &mut M,
    insn: &Instruction,
    op: &Operand,
    slot: usize,
    value: u128,
) -> Result<()> {
    match op {
        Operand::Xmm(index) => {
            // Legacy SSE: bits 255..128 stay untouched.
            regs.set_xmm(*index, value);
            Ok(())
        }
        Operand::Ymm(index) => {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&value.to_le_bytes());
            regs.write_ymm(*index, &bytes);
            Ok(())
        }
        Operand::Mem(m) => {
            let bytes = value.to_le_bytes();
            let size = m.size.min(16) as usize;
            mem.write(effective_address(regs, m, insn)?, &bytes[..size])
        }
        Operand::Reg(r) => {
            regs.write(*r, 8, value as u64);
            Ok(())
        }
        Operand::Imm(_) => Err(NexError::Unsupported("immediate destination")),
    }
}

/// Vector register index of an operand (XMM/YMM); memory and other kinds error.
fn vec_reg_index(op: &Operand) -> Result<u8> {
    match op {
        Operand::Xmm(index) | Operand::Ymm(index) => Ok(*index),
        _ => Err(NexError::Unsupported("AVX vector register required")),
    }
}

/// Read up to 32 bytes of a SIMD operand. Register operands are padded with
/// zeroes above their architectural width; memory reads use the decoded
/// `Mem::size` (4/8 for scalar moves, 16/32 for packed moves).
fn read_vec_operand<M: GuestMemory>(
    regs: &Registers,
    mem: &M,
    insn: &Instruction,
    op: &Operand,
) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    match op {
        Operand::Xmm(index) => out[..16].copy_from_slice(&regs.xmm(*index).to_le_bytes()),
        Operand::Ymm(index) => return Ok(regs.read_ymm(*index)),
        Operand::Mem(m) => {
            let size = m.size.min(32) as usize;
            mem.read(effective_address(regs, m, insn)?, &mut out[..size])?;
        }
        Operand::Reg(r) => out[..8].copy_from_slice(&regs.read(*r, 8).to_le_bytes()),
        Operand::Imm(v) => out[..8].copy_from_slice(&v.to_le_bytes()),
    }
    Ok(out)
}

/// Write a VEX result. VEX.128 clears bits 255..128 of an XMM destination and
/// VEX.256 writes the whole YMM register; memory writes use `Mem::size`.
fn write_vec_operand<M: GuestMemory>(
    regs: &mut Registers,
    mem: &mut M,
    insn: &Instruction,
    op: &Operand,
    value: &[u8; 32],
    width: u8,
) -> Result<()> {
    match op {
        Operand::Xmm(index) => {
            let mut low = [0u8; 16];
            low.copy_from_slice(&value[..16]);
            regs.set_xmm(*index, u128::from_le_bytes(low));
            regs.zero_ymm_upper(*index);
        }
        Operand::Ymm(index) => regs.write_ymm(*index, value),
        Operand::Mem(m) => {
            let size = m.size.min(32) as usize;
            mem.write(effective_address(regs, m, insn)?, &value[..size])?;
        }
        Operand::Reg(r) => {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&value[..8]);
            regs.write(*r, 8, u64::from_le_bytes(raw));
        }
        Operand::Imm(_) => return Err(NexError::Unsupported("immediate destination")),
    }
    let _ = width; // Register width is selected by Xmm vs Ymm at decode time.
    Ok(())
}

/// Map a decoded VEX opcode to the shared SIMD helper operation.
pub(crate) fn vex_simd_op(op: Opcode) -> Option<SimdOp> {
    Some(match op {
        Opcode::Vmovaps | Opcode::Vmovups | Opcode::Vmovdqa | Opcode::Vmovdqu => SimdOp::Vmov,
        Opcode::Vmovss => SimdOp::VmovssMerge,
        Opcode::Vmovsd => SimdOp::VmovsdMerge,
        Opcode::Vpxor => SimdOp::Vpxor,
        Opcode::Vpor => SimdOp::Vpor,
        Opcode::Vpand => SimdOp::Vpand,
        Opcode::Vpaddd => SimdOp::Vpaddd,
        Opcode::Vpaddw => SimdOp::Vpaddw,
        Opcode::Vpsubd => SimdOp::Vpsubd,
        Opcode::Vaddps => SimdOp::Vaddps,
        Opcode::Vsubps => SimdOp::Vsubps,
        Opcode::Vmulps => SimdOp::Vmulps,
        Opcode::Vdivps => SimdOp::Vdivps,
        Opcode::Vaddpd => SimdOp::Vaddpd,
        Opcode::Vsubpd => SimdOp::Vsubpd,
        Opcode::Vmulpd => SimdOp::Vmulpd,
        Opcode::Vdivpd => SimdOp::Vdivpd,
        Opcode::Vaddss => SimdOp::Vaddss,
        Opcode::Vsubss => SimdOp::Vsubss,
        Opcode::Vmulss => SimdOp::Vmulss,
        Opcode::Vdivss => SimdOp::Vdivss,
        Opcode::Vcvtsi2ss => SimdOp::Vcvtsi2ss,
        Opcode::Vcvtsi2ss64 => SimdOp::Vcvtsi2ss64,
        Opcode::Vcvtss2si => SimdOp::Vcvtss2si,
        Opcode::Vcvtss2si64 => SimdOp::Vcvtss2si64,
        Opcode::Vucomiss => SimdOp::Vucomiss,
        Opcode::Vcomiss => SimdOp::Vcomiss,
        Opcode::Vpcmpeqb => SimdOp::Vpcmpeqb,
        Opcode::Vpcmpeqw => SimdOp::Vpcmpeqw,
        Opcode::Vpcmpeqd => SimdOp::Vpcmpeqd,
        _ => return None,
    })
}

/// The x86 interpreter.
pub struct Executor<M: GuestMemory> {
    /// Guest register state.
    pub regs: Registers,
    /// Guest memory view.
    pub mem: M,
    /// Number of instructions executed so far.
    pub steps: u64,
    pub(crate) mode: GuestArch,
}

impl<M: GuestMemory> Executor<M> {
    /// Create an executor for `mode` over `mem`.
    #[must_use]
    pub fn new(mode: GuestArch, mem: M) -> Self {
        Self {
            regs: Registers::new(mode),
            mem,
            steps: 0,
            mode,
        }
    }

    /// Borrow the guest register file.
    #[must_use]
    pub fn registers(&self) -> &Registers {
        &self.regs
    }

    /// Mutably borrow the guest register file.
    pub fn registers_mut(&mut self) -> &mut Registers {
        &mut self.regs
    }

    /// Fetch up to 15 instruction bytes at RIP, stopping at the first
    /// unmapped byte. The first byte's error is propagated.
    fn fetch(&self) -> Result<([u8; MAX_INSN_LEN], usize)> {
        let mut buf = [0u8; MAX_INSN_LEN];
        let mut n = 0usize;
        for i in 0..MAX_INSN_LEN {
            match self.mem.read_u8(self.regs.rip.wrapping_add(i as u64)) {
                Ok(b) => buf[i] = b,
                Err(e) => {
                    if i == 0 {
                        return Err(e);
                    }
                    break;
                }
            }
            n = i + 1;
        }
        Ok((buf, n))
    }

    /// Decode and execute the instruction at RIP.
    pub fn step(&mut self) -> Result<StepOutcome> {
        let (buf, n) = self.fetch()?;
        let insn = Decoder::new(self.mode).decode(&buf[..n], self.regs.rip)?;
        let next = insn.next();
        // RIP always points after the current instruction while it executes;
        // this is also the base for RIP-relative operands and CALL's push.
        self.regs.rip = next;
        self.steps += 1;
        self.execute(&insn)
    }

    /// Run until `HLT` or until `max_steps` instructions have executed.
    pub fn run(&mut self, max_steps: u64) -> Result<()> {
        for _ in 0..max_steps {
            if self.step()? == StepOutcome::Halted {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Run until `HLT`, a control-flow transfer, or `max_steps` instructions.
    pub fn run_basic_block(&mut self, max_steps: u64) -> Result<()> {
        for _ in 0..max_steps {
            match self.step()? {
                StepOutcome::Halted | StepOutcome::BranchTaken(_) => return Ok(()),
                StepOutcome::Stepped => {}
            }
        }
        Ok(())
    }

    fn ptr(&self) -> u8 {
        self.mode.bytes()
    }

    fn sp(&self) -> u64 {
        self.regs.read(Gpr::Rsp, self.ptr())
    }

    fn set_sp(&mut self, value: u64) {
        self.regs.write(Gpr::Rsp, self.ptr(), value);
    }

    fn push(&mut self, value: u64, width: u8) -> Result<()> {
        let sp = self.sp().wrapping_sub(u64::from(width));
        self.set_sp(sp);
        write_bytes(&mut self.mem, sp, value, width)
    }

    fn pop(&mut self, width: u8) -> Result<u64> {
        let sp = self.sp();
        let value = read_bytes(&self.mem, sp, width)?;
        self.set_sp(sp.wrapping_add(u64::from(width)));
        Ok(value)
    }

    /// Compare ST(0) against `b` for FUCOMI/FCOMI-style EFLAGS updates.
    fn x87_eflags_compare(&mut self, a: f64, b: f64) {
        let unordered = a.is_nan() || b.is_nan();
        self.regs.set_flag(FLAG_ZF, unordered || a == b);
        self.regs.set_flag(FLAG_PF, unordered);
        self.regs.set_flag(FLAG_CF, unordered || a < b);
        self.regs.set_flag(FLAG_OF, false);
        self.regs.set_flag(FLAG_AF, false);
        self.regs.set_flag(FLAG_SF, false);
    }

    /// Execute a decoded x87 escape instruction. `code` packs the escape
    /// opcode (`D8`..`DF`) in bits 3..11 and the ModRM reg field in bits
    /// 0..3 (see [`Opcode::X87`]).
    #[allow(clippy::too_many_lines)]
    fn exec_x87(&mut self, insn: &Instruction, code: u16, ops: &[Operand]) -> Result<()> {
        let esc = ((code >> 3) & 0xff) as u8;
        let regf = (code & 7) as u8;
        let Some(op0) = ops.first().copied() else {
            return Err(NexError::Unsupported("x87 operand count"));
        };
        // ---- memory forms -------------------------------------------------
        if let Operand::Mem(m) = op0 {
            let addr = effective_address(&self.regs, &m, insn)?;
            let size = usize::from(m.size);
            let mut bytes = vec![0u8; size];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = self.mem.read_u8(addr.wrapping_add(i as u64))?;
            }
            let load_u64 = |n: usize| -> u64 {
                let mut v = 0u64;
                for i in 0..n.min(size) {
                    v |= u64::from(bytes[i]) << (8 * i);
                }
                v
            };
            let store = |mem: &mut M, addr: u64, data: &[u8]| -> Result<()> {
                for (i, byte) in data.iter().enumerate() {
                    mem.write_u8(addr.wrapping_add(i as u64), *byte)?;
                }
                Ok(())
            };
            let st0 = self.regs.x87_st(0);
            // Arithmetic/compare against a memory operand (D8/DC real,
            // DA/DE integer).
            let arith = |regs: &mut Registers, operand: f64, pop_after: bool| {
                let a = regs.x87_st(0);
                match regf {
                    0 => regs.x87_set_st(0, a + operand),
                    1 => regs.x87_set_st(0, a * operand),
                    2 => regs.x87_compare(a, operand),
                    3 => {
                        regs.x87_compare(a, operand);
                        let _ = pop_after;
                        regs.x87_pop();
                        return;
                    }
                    4 => regs.x87_set_st(0, a - operand),
                    5 => regs.x87_set_st(0, operand - a),
                    6 => regs.x87_set_st(0, a / operand),
                    7 => regs.x87_set_st(0, operand / a),
                    _ => unreachable!("reg field is 3 bits"),
                }
            };
            match (esc, regf) {
                (0xd8, _) => {
                    let v = f64::from(f32::from_bits(load_u64(4) as u32));
                    arith(&mut self.regs, v, false);
                }
                (0xdc, _) => {
                    let v = f64::from_bits(load_u64(8));
                    arith(&mut self.regs, v, false);
                }
                (0xda, _) => {
                    let v = f64::from(load_u64(4) as u32 as i32);
                    arith(&mut self.regs, v, false);
                }
                (0xde, _) => {
                    let v = f64::from(load_u64(2) as u16 as i16);
                    arith(&mut self.regs, v, false);
                }
                (0xd9, 0) => self
                    .regs
                    .x87_push(f64::from(f32::from_bits(load_u64(4) as u32))),
                (0xd9, 2) => store(&mut self.mem, addr, &(st0 as f32).to_le_bytes())?,
                (0xd9, 3) => {
                    store(&mut self.mem, addr, &(st0 as f32).to_le_bytes())?;
                    self.regs.x87_pop();
                }
                (0xd9, 4) => {
                    // FLDENV: environment state is not modelled (no-op).
                }
                (0xd9, 6) => {
                    // FNSTENV: store a zeroed environment image.
                    store(&mut self.mem, addr, &vec![0u8; size])?;
                }
                (0xd9, 5) => {} // FLDCW: rounding mode is not modelled.
                (0xd9, 7) => store(&mut self.mem, addr, &0x037fu16.to_le_bytes())?,
                (0xdb, 0) => self.regs.x87_push(f64::from(load_u64(4) as u32 as i32)),
                (0xdb, 1) => {
                    let v = x87_int_bits(st0, 4, true);
                    store(&mut self.mem, addr, &v.to_le_bytes()[..4])?;
                    self.regs.x87_pop();
                }
                (0xdb, 2) => {
                    let v = x87_int_bits(st0, 4, false);
                    store(&mut self.mem, addr, &v.to_le_bytes()[..4])?;
                }
                (0xdb, 3) => {
                    let v = x87_int_bits(st0, 4, false);
                    store(&mut self.mem, addr, &v.to_le_bytes()[..4])?;
                    self.regs.x87_pop();
                }
                (0xdb, 5) => {
                    let mut b = [0u8; 10];
                    b.copy_from_slice(&bytes[..10.min(size)]);
                    self.regs.x87_push(x87_from_m80(&b));
                }
                (0xdb, 7) => {
                    store(&mut self.mem, addr, &x87_to_m80(st0))?;
                    self.regs.x87_pop();
                }
                (0xdd, 0) => self.regs.x87_push(f64::from_bits(load_u64(8))),
                (0xdd, 1) => {
                    let v = x87_int_bits(st0, 8, true);
                    store(&mut self.mem, addr, &v.to_le_bytes())?;
                    self.regs.x87_pop();
                }
                (0xdd, 2) => store(&mut self.mem, addr, &st0.to_le_bytes())?,
                (0xdd, 3) => {
                    store(&mut self.mem, addr, &st0.to_le_bytes())?;
                    self.regs.x87_pop();
                }
                (0xdd, 7) => {
                    let sw = self.regs.x87_status_word();
                    store(&mut self.mem, addr, &sw.to_le_bytes())?;
                }
                (0xdd, 4) => {
                    // FRSTOR: full environment/stack restore is not
                    // modelled (no-op); the stack image is ignored.
                }
                (0xdd, 6) => {
                    // FNSAVE: store a zeroed 108-byte environment image.
                    store(&mut self.mem, addr, &vec![0u8; size])?;
                }
                (0xdd, _) => return Err(NexError::Unsupported("x87 environment")),
                (0xdf, 0) => self.regs.x87_push(f64::from(load_u64(2) as u16 as i16)),
                (0xdf, 1) => {
                    let v = x87_int_bits(st0, 2, true);
                    store(&mut self.mem, addr, &v.to_le_bytes()[..2])?;
                    self.regs.x87_pop();
                }
                (0xdf, 2) => {
                    let v = x87_int_bits(st0, 2, false);
                    store(&mut self.mem, addr, &v.to_le_bytes()[..2])?;
                }
                (0xdf, 3) => {
                    let v = x87_int_bits(st0, 2, false);
                    store(&mut self.mem, addr, &v.to_le_bytes()[..2])?;
                    self.regs.x87_pop();
                }
                (0xdf, 5) => self.regs.x87_push(load_u64(8) as i64 as f64),
                (0xdf, 7) => {
                    let v = x87_int_bits(st0, 8, false);
                    store(&mut self.mem, addr, &v.to_le_bytes())?;
                    self.regs.x87_pop();
                }
                (0xdf, 4) => {
                    // FBLD: packed BCD (10 bytes) to double.
                    let mut b = [0u8; 10];
                    b.copy_from_slice(&bytes[..10.min(size)]);
                    let neg = b[9] & 0x80 != 0;
                    let mut v = 0f64;
                    let mut place = 1f64;
                    for byte in b[..9].iter() {
                        v += f64::from(byte & 0x0f) * place;
                        place *= 10.0;
                        v += f64::from(byte >> 4) * place;
                        place *= 10.0;
                    }
                    self.regs.x87_push(if neg { -v } else { v });
                }
                (0xdf, 6) => {
                    // FBSTP: double to packed BCD, then pop.
                    let mut whole = st0.abs().trunc();
                    let mut out = [0u8; 10];
                    for slot in out[..9].iter_mut() {
                        let d0 = (whole % 10.0) as u8;
                        whole = (whole / 10.0).trunc();
                        let d1 = (whole % 10.0) as u8;
                        whole = (whole / 10.0).trunc();
                        *slot = d0 | (d1 << 4);
                    }
                    if st0.is_sign_negative() {
                        out[9] = 0x80;
                    }
                    store(&mut self.mem, addr, &out)?;
                    self.regs.x87_pop();
                }
                (0xdf, _) => return Err(NexError::Unsupported("x87 packed BCD")),
                _ => return Err(NexError::Unsupported("x87 instruction")),
            }
            return Ok(());
        }
        // ---- register forms ------------------------------------------------
        let Operand::Imm(rm64) = op0 else {
            return Err(NexError::Unsupported("x87 register operand"));
        };
        let rm = (rm64 & 7) as u8;
        let unsupported = || NexError::Unsupported("x87 register form");
        match esc {
            0xd8 => {
                let a = self.regs.x87_st(0);
                let b = self.regs.x87_st(rm);
                match regf {
                    0 => self.regs.x87_set_st(0, a + b),
                    1 => self.regs.x87_set_st(0, a * b),
                    2 => self.regs.x87_compare(a, b),
                    3 => {
                        self.regs.x87_compare(a, b);
                        self.regs.x87_pop();
                    }
                    4 => self.regs.x87_set_st(0, a - b),
                    5 => self.regs.x87_set_st(0, b - a),
                    6 => self.regs.x87_set_st(0, a / b),
                    7 => self.regs.x87_set_st(0, b / a),
                    _ => return Err(unsupported()),
                }
            }
            0xd9 => match regf {
                0 => {
                    let v = self.regs.x87_st(rm);
                    self.regs.x87_push(v);
                }
                1 => {
                    let a = self.regs.x87_st(0);
                    let b = self.regs.x87_st(rm);
                    self.regs.x87_set_st(0, b);
                    self.regs.x87_set_st(rm, a);
                }
                2 => {
                    if rm != 0 {
                        return Err(unsupported());
                    }
                }
                4 => match rm {
                    0 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, -a);
                    }
                    1 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.abs());
                    }
                    4 => self.regs.x87_compare(self.regs.x87_st(0), 0.0),
                    5 => {
                        self.regs.x87_status &= !0x4100 & !0x0200;
                        let a = self.regs.x87_st(0);
                        if a == 0.0 {
                            self.regs.x87_status |= 0x4000;
                        } else if a.is_nan() || a.is_infinite() {
                            self.regs.x87_status |= 0x0100;
                        }
                    }
                    _ => return Err(unsupported()),
                },
                5 => {
                    let v = match rm {
                        0 => 1.0,
                        1 => 10f64.log2(),
                        2 => std::f64::consts::E.log2(),
                        3 => std::f64::consts::PI,
                        4 => 2f64.log10(),
                        5 => std::f64::consts::LN_2,
                        6 => 0.0,
                        _ => return Err(unsupported()),
                    };
                    self.regs.x87_push(v);
                }
                6 => match rm {
                    0 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.exp2() - 1.0);
                    }
                    1 => {
                        let y = self.regs.x87_pop();
                        let x = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, x * y.log2());
                    }
                    2 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.tan());
                        self.regs.x87_push(1.0);
                    }
                    3 => {
                        let y = self.regs.x87_pop();
                        let x = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, x.atan2(y));
                    }
                    4 => {
                        let a = self.regs.x87_st(0);
                        let exp = a.abs().log2().floor();
                        let mant = if a == 0.0 { a } else { a / exp.exp2() };
                        self.regs.x87_set_st(0, mant);
                        self.regs.x87_push(exp);
                    }
                    5 => {
                        let a = self.regs.x87_st(0);
                        let b = self.regs.x87_st(1);
                        self.regs.x87_set_st(0, a % b);
                    }
                    _ => return Err(unsupported()),
                },
                7 => match rm {
                    0 => {
                        // FPREM1: IEEE remainder (nearest-even quotient).
                        let a = self.regs.x87_st(0);
                        let b = self.regs.x87_st(1);
                        let q = (a / b).round_ties_even();
                        self.regs.x87_set_st(0, a - q * b);
                    }
                    1 => {
                        let y = self.regs.x87_pop();
                        let x = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, x * (y + 1.0).log2());
                    }
                    2 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.sqrt());
                    }
                    3 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.sin());
                        self.regs.x87_push(a.cos());
                    }
                    4 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, x87_round_nearest_even(a));
                    }
                    5 => {
                        let a = self.regs.x87_st(0);
                        let b = self.regs.x87_st(1).trunc();
                        self.regs.x87_set_st(0, a * b.exp2());
                    }
                    6 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.sin());
                    }
                    7 => {
                        let a = self.regs.x87_st(0);
                        self.regs.x87_set_st(0, a.cos());
                    }
                    _ => return Err(unsupported()),
                },
                _ => return Err(unsupported()),
            },
            0xda => {
                let st = self.regs.x87_status;
                let take = match regf {
                    0 => st & 0x0100 != 0,
                    1 => st & 0x4000 != 0,
                    2 => st & 0x4100 != 0,
                    3 => st & 0x0400 != 0,
                    5 if rm == 1 => {
                        // FUCOMPP (DA E9): compare ST0/ST1, pop twice.
                        let a = self.regs.x87_st(0);
                        let b = self.regs.x87_st(1);
                        self.regs.x87_compare(a, b);
                        self.regs.x87_pop();
                        self.regs.x87_pop();
                        return Ok(());
                    }
                    _ => return Err(unsupported()),
                };
                if take {
                    let v = self.regs.x87_st(rm);
                    self.regs.x87_set_st(0, v);
                }
            }
            0xdb => {
                let st = self.regs.x87_status;
                match regf {
                    0..=3 => {
                        // FCMOVNB/NE/NBE/NU (C0=0x0100, C2=0x0400, C3=0x4000).
                        let take = match regf {
                            0 => st & 0x0100 == 0 && st & 0x0400 == 0,
                            1 => st & 0x4000 == 0,
                            2 => st & 0x4100 == 0 && st & 0x0400 == 0,
                            _ => st & 0x0400 == 0,
                        };
                        if take {
                            let v = self.regs.x87_st(rm);
                            self.regs.x87_set_st(0, v);
                        }
                    }
                    5 | 6 => {
                        let a = self.regs.x87_st(0);
                        let b = self.regs.x87_st(rm);
                        self.x87_eflags_compare(a, b);
                    }
                    _ => return Err(unsupported()),
                }
            }
            0xdc => {
                let a = self.regs.x87_st(0);
                let b = self.regs.x87_st(rm);
                match regf {
                    0 => self.regs.x87_set_st(rm, b + a),
                    1 => self.regs.x87_set_st(rm, b * a),
                    4 => self.regs.x87_set_st(rm, b - a),
                    5 => self.regs.x87_set_st(rm, a - b),
                    6 => self.regs.x87_set_st(rm, b / a),
                    7 => self.regs.x87_set_st(rm, a / b),
                    _ => return Err(unsupported()),
                }
                self.regs.x87_pop();
            }
            0xdd => {
                let a = self.regs.x87_st(0);
                match regf {
                    0 => self.regs.x87_set_st(rm, 0.0),
                    2 => self.regs.x87_set_st(rm, a),
                    3 => {
                        self.regs.x87_set_st(rm, a);
                        self.regs.x87_pop();
                    }
                    4 => {
                        let b = self.regs.x87_st(rm);
                        self.regs.x87_compare(a, b);
                    }
                    5 => {
                        let b = self.regs.x87_st(rm);
                        self.regs.x87_compare(a, b);
                        self.regs.x87_pop();
                    }
                    _ => return Err(unsupported()),
                }
            }
            0xde => {
                if regf == 3 && rm == 1 {
                    // FCOMPP (DE D9): compare ST0/ST1, pop twice.
                    let a = self.regs.x87_st(0);
                    let b = self.regs.x87_st(1);
                    self.regs.x87_compare(a, b);
                    self.regs.x87_pop();
                    self.regs.x87_pop();
                    return Ok(());
                }
                let a = self.regs.x87_st(0);
                let b = self.regs.x87_st(rm);
                match regf {
                    0 => self.regs.x87_set_st(rm, b + a),
                    1 => self.regs.x87_set_st(rm, b * a),
                    2 => self.regs.x87_compare(a, b),
                    3 => {
                        self.regs.x87_compare(a, b);
                        self.regs.x87_pop();
                        return Ok(());
                    }
                    4 => self.regs.x87_set_st(rm, b - a),
                    5 => self.regs.x87_set_st(rm, a - b),
                    6 => self.regs.x87_set_st(rm, b / a),
                    7 => self.regs.x87_set_st(rm, a / b),
                    _ => return Err(unsupported()),
                }
                self.regs.x87_pop();
            }
            0xdf => match regf {
                0 => {
                    self.regs.x87_set_st(rm, 0.0);
                    if rm == 0 {
                        self.regs.x87_pop();
                    }
                }
                4 if rm == 0 => {
                    let sw = self.regs.x87_status_word();
                    self.regs.write(Gpr::Rax, 2, u64::from(sw));
                }
                5 | 6 => {
                    let a = self.regs.x87_st(0);
                    let b = self.regs.x87_st(rm);
                    self.x87_eflags_compare(a, b);
                }
                _ => return Err(unsupported()),
            },
            _ => return Err(unsupported()),
        }
        Ok(())
    }

    fn read(&self, insn: &Instruction, op: &Operand, width: u8, slot: usize) -> Result<u64> {
        read_operand(&self.regs, &self.mem, insn, op, width, slot)
    }

    fn write(
        &mut self,
        insn: &Instruction,
        op: &Operand,
        width: u8,
        slot: usize,
        value: u64,
    ) -> Result<()> {
        write_operand(&mut self.regs, &mut self.mem, insn, op, width, slot, value)
    }

    /// Execute one decoded instruction. RIP already points to `insn.next()`.
    fn read_zmm_reg(&self, index: u8) -> [u8; 64] {
        let i = (index & 15) as usize;
        let mut out = [0u8; 64];
        out[0..16].copy_from_slice(&self.regs.xmm[i]);
        out[16..32].copy_from_slice(&self.regs.ymm_upper[i]);
        out[32..64].copy_from_slice(&self.regs.zmm_upper[i]);
        out
    }

    fn write_zmm_reg(&mut self, index: u8, bytes: &[u8; 64]) {
        let i = (index & 15) as usize;
        self.regs.xmm[i].copy_from_slice(&bytes[0..16]);
        self.regs.ymm_upper[i].copy_from_slice(&bytes[16..32]);
        self.regs.zmm_upper[i].copy_from_slice(&bytes[32..64]);
    }

    fn evex_lane_enabled(&self, vex: &crate::decoder::VexInfo, lane: usize) -> bool {
        vex.mask == 0 || (self.regs.k[(vex.mask & 7) as usize] >> lane) & 1 == 1
    }

    fn read_zmm_operand(
        &self,
        insn: &Instruction,
        operand: &Operand,
        vex: &crate::decoder::VexInfo,
        elem: usize,
    ) -> Result<[u8; 64]> {
        match operand {
            Operand::Xmm(i) | Operand::Ymm(i) => Ok(self.read_zmm_reg(*i)),
            Operand::Mem(m) => {
                let ea = effective_address(&self.regs, m, insn)?;
                let mut out = [0u8; 64];
                if vex.mask == 0 {
                    self.mem.read(ea, &mut out)?;
                } else {
                    for lane in 0..64 / elem {
                        if self.evex_lane_enabled(vex, lane) {
                            self.mem.read(
                                ea + lane as u64 * elem as u64,
                                &mut out[lane * elem..lane * elem + elem],
                            )?;
                        }
                    }
                }
                Ok(out)
            }
            _ => Err(NexError::Unsupported("evex512 operand")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_zmm_operand(
        &mut self,
        insn: &Instruction,
        operand: &Operand,
        vex: &crate::decoder::VexInfo,
        elem: usize,
        value: &[u8; 64],
        old_dest: Option<&[u8; 64]>,
    ) -> Result<()> {
        match operand {
            Operand::Xmm(i) | Operand::Ymm(i) => {
                let mut merged = *value;
                if vex.mask != 0 {
                    let old = old_dest
                        .copied()
                        .unwrap_or_else(|| self.read_zmm_reg(*i));
                    for lane in 0..64 / elem {
                        if !self.evex_lane_enabled(vex, lane) {
                            let start = lane * elem;
                            if vex.zeroing {
                                merged[start..start + elem].fill(0);
                            } else {
                                merged[start..start + elem]
                                    .copy_from_slice(&old[start..start + elem]);
                            }
                        }
                    }
                }
                self.write_zmm_reg(*i, &merged);
                Ok(())
            }
            Operand::Mem(m) => {
                let ea = effective_address(&self.regs, m, insn)?;
                if vex.mask == 0 {
                    self.mem.write(ea, value)?;
                } else {
                    for lane in 0..64 / elem {
                        if self.evex_lane_enabled(vex, lane) {
                            self.mem.write(
                                ea + lane as u64 * elem as u64,
                                &value[lane * elem..lane * elem + elem],
                            )?;
                        }
                    }
                }
                Ok(())
            }
            _ => Err(NexError::Unsupported("evex512 destination")),
        }
    }

    /// EVEX 512-bit subset: packed moves and FP arithmetic with opmask
    /// merge/zeroing. Returns `Ok(false)` for anything else (the caller
    /// then runs the legacy 256-bit path, truncating as before).
    fn execute_evex512(&mut self, insn: &Instruction, ops: &[Operand]) -> Result<bool> {
        let vex = insn.vex_info().unwrap();
        match insn.op {
            Opcode::Movaps | Opcode::Movdqa | Opcode::Vmovups | Opcode::Vmovaps | Opcode::Vmovdqu
            | Opcode::Vmovdqa => {
                let value = self.read_zmm_operand(insn, &ops[1], &vex, 4)?;
                let old = match &ops[0] {
                    Operand::Xmm(i) | Operand::Ymm(i) => Some(self.read_zmm_reg(*i)),
                    _ => None,
                };
                self.write_zmm_operand(insn, &ops[0], &vex, 4, &value, old.as_ref())?;
                Ok(true)
            }
            Opcode::Addps | Opcode::Subps | Opcode::Mulps | Opcode::Divps | Opcode::Andps
            | Opcode::Orps | Opcode::Addpd | Opcode::Subpd | Opcode::Mulpd
            | Opcode::Divpd | Opcode::Andpd | Opcode::Orpd | Opcode::Pxor
            | Opcode::Vaddps | Opcode::Vsubps | Opcode::Vmulps | Opcode::Vdivps
            | Opcode::Vaddpd | Opcode::Vsubpd | Opcode::Vmulpd | Opcode::Vdivpd => {
                let dest_index = match &ops[0] {
                    Operand::Xmm(i) | Operand::Ymm(i) => *i,
                    _ => return Ok(false),
                };
                let is_pd = matches!(
                    insn.op,
                    Opcode::Addpd
                        | Opcode::Subpd
                        | Opcode::Mulpd
                        | Opcode::Divpd
                        | Opcode::Andpd
                        | Opcode::Orpd
                        | Opcode::Vaddpd
                        | Opcode::Vsubpd
                        | Opcode::Vmulpd
                        | Opcode::Vdivpd
                ) || (insn.op == Opcode::Pxor && vex.pp == 1);
                let elem = if is_pd { 8 } else { 4 };
                let old = self.read_zmm_reg(dest_index);
                let lhs = self.read_zmm_reg(vex.vvvv);
                let rhs_op = if ops.len() >= 3 { &ops[2] } else { &ops[1] };
                let rhs = self.read_zmm_operand(insn, rhs_op, &vex, elem)?;
                let mut result = [0u8; 64];
                if is_pd {
                    for lane in 0..8 {
                        let start = lane * 8;
                        let a = f64::from_le_bytes(lhs[start..start + 8].try_into().unwrap());
                        let b = f64::from_le_bytes(rhs[start..start + 8].try_into().unwrap());
                        let value = match insn.op {
                            Opcode::Addpd | Opcode::Vaddpd => a + b,
                            Opcode::Subpd | Opcode::Vsubpd => a - b,
                            Opcode::Mulpd | Opcode::Vmulpd => a * b,
                            Opcode::Divpd | Opcode::Vdivpd => a / b,
                            Opcode::Andpd => f64::from_bits(a.to_bits() & b.to_bits()),
                            Opcode::Orpd => f64::from_bits(a.to_bits() | b.to_bits()),
                            _ => f64::from_bits(a.to_bits() ^ b.to_bits()),
                        };
                        result[start..start + 8].copy_from_slice(&value.to_le_bytes());
                    }
                } else {
                    for lane in 0..16 {
                        let start = lane * 4;
                        let a = f32::from_le_bytes(lhs[start..start + 4].try_into().unwrap());
                        let b = f32::from_le_bytes(rhs[start..start + 4].try_into().unwrap());
                        let value = match insn.op {
                            Opcode::Addps | Opcode::Vaddps => a + b,
                            Opcode::Subps | Opcode::Vsubps => a - b,
                            Opcode::Mulps | Opcode::Vmulps => a * b,
                            Opcode::Divps | Opcode::Vdivps => a / b,
                            Opcode::Andps => f32::from_bits(a.to_bits() & b.to_bits()),
                            Opcode::Orps => f32::from_bits(a.to_bits() | b.to_bits()),
                            _ => f32::from_bits(a.to_bits() ^ b.to_bits()),
                        };
                        result[start..start + 4].copy_from_slice(&value.to_le_bytes());
                    }
                }
                if vex.mask != 0 {
                    let lanes = 64 / elem;
                    for lane in 0..lanes {
                        if !self.evex_lane_enabled(&vex, lane) {
                            let start = lane * elem;
                            if vex.zeroing {
                                result[start..start + elem].fill(0);
                            } else {
                                result[start..start + elem]
                                    .copy_from_slice(&old[start..start + elem]);
                            }
                        }
                    }
                }
                self.write_zmm_reg(dest_index, &result);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn execute(&mut self, insn: &Instruction) -> Result<StepOutcome> {
        let w = insn.width;
        // Only the meaningful operand slots are visible here: unused slots are
        // filled with Imm(0) by the decoder and must not be treated as operands
        // (notably by the two-operand VEX move/compare forms).
        let ops = &insn.operands[..usize::from(insn.operand_count)];
        if insn.vex_info().is_some_and(|vex| vex.evex_ll == 2)
            && self.execute_evex512(insn, ops)?
        {
            return Ok(StepOutcome::Stepped);
        }
        match insn.op {
            Opcode::Nop => {}
            Opcode::Hlt => return Ok(StepOutcome::Halted),
            Opcode::Mov => {
                let v = self.read(insn, &ops[1], w, 1)?;
                self.write(insn, &ops[0], w, 0, v)?;
            }
            Opcode::Movzx | Opcode::Movsx => {
                let src_w = insn.src_width;
                let raw = self.read(insn, &ops[1], src_w, 1)?;
                let v = if insn.op == Opcode::Movzx {
                    raw & flags::mask(src_w)
                } else {
                    (flags::as_signed(raw, src_w) as u64) & flags::mask(w)
                };
                self.write(insn, &ops[0], w, 0, v)?;
            }
            Opcode::Lea => {
                let addr = match ops.get(1) {
                    Some(Operand::Mem(m)) => effective_address(&self.regs, m, insn)?,
                    _ => return Err(NexError::Other("LEA requires a memory operand".to_owned())),
                };
                self.write(insn, &ops[0], w, 0, addr)?;
            }
            Opcode::Add
            | Opcode::Adc
            | Opcode::Sub
            | Opcode::Sbb
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
            | Opcode::Cmp
            | Opcode::Test => {
                let a = self.read(insn, &ops[0], w, 0)?;
                let b = self.read(insn, &ops[1], w, 1)?;
                let result = match insn.op {
                    Opcode::Add => flags::add(&mut self.regs, a, b, w, false),
                    Opcode::Adc => {
                        let cf = self.regs.flag(FLAG_CF);
                        flags::add(&mut self.regs, a, b, w, cf)
                    }
                    Opcode::Sub => flags::sub(&mut self.regs, a, b, w, false),
                    Opcode::Sbb => {
                        let cf = self.regs.flag(FLAG_CF);
                        flags::sub(&mut self.regs, a, b, w, cf)
                    }
                    Opcode::Cmp => flags::sub(&mut self.regs, a, b, w, false),
                    Opcode::And => flags::logic(&mut self.regs, a & b, w),
                    Opcode::Or => flags::logic(&mut self.regs, a | b, w),
                    Opcode::Xor => flags::logic(&mut self.regs, a ^ b, w),
                    Opcode::Test => flags::logic(&mut self.regs, a & b, w),
                    _ => unreachable!("matched op set"),
                };
                if !matches!(insn.op, Opcode::Cmp | Opcode::Test) {
                    self.write(insn, &ops[0], w, 0, result)?;
                }
            }
            Opcode::Inc | Opcode::Dec => {
                let a = self.read(insn, &ops[0], w, 0)?;
                let result = flags::inc_dec(&mut self.regs, a, w, insn.op == Opcode::Inc);
                self.write(insn, &ops[0], w, 0, result)?;
            }
            Opcode::Neg => {
                let a = self.read(insn, &ops[0], w, 0)?;
                let result = flags::neg(&mut self.regs, a, w);
                self.write(insn, &ops[0], w, 0, result)?;
            }
            Opcode::Not => {
                let a = self.read(insn, &ops[0], w, 0)?;
                self.write(insn, &ops[0], w, 0, !a & flags::mask(w))?;
            }
            Opcode::Mul | Opcode::Imul => {
                if insn.op == Opcode::Imul && insn.operand_count >= 2 {
                    let (a, b) = if insn.operand_count >= 3 {
                        (
                            self.read(insn, &ops[1], w, 1)?,
                            self.read(insn, &ops[2], w, 2)?,
                        )
                    } else {
                        (
                            self.read(insn, &ops[0], w, 0)?,
                            self.read(insn, &ops[1], w, 1)?,
                        )
                    };
                    let result = flags::imul_low(&mut self.regs, a, b, w);
                    self.write(insn, &ops[0], w, 0, result)?;
                } else {
                    let src = self.read(insn, &ops[0], w, 0)?;
                    let acc = self.regs.read(Gpr::Rax, w);
                    let (lo, hi) = if insn.op == Opcode::Mul {
                        flags::mul(&mut self.regs, acc, src, w)
                    } else {
                        flags::imul(&mut self.regs, acc, src, w)
                    };
                    self.write_product(w, lo, hi);
                }
            }
            Opcode::Div | Opcode::Idiv => {
                let src = self.read(insn, &ops[0], w, 0)?;
                let hi = self.regs.read(Gpr::Rdx, w);
                let lo = self.regs.read(Gpr::Rax, w);
                let (q, r) = flags::div(&mut self.regs, hi, lo, src, w, insn.op == Opcode::Idiv)?;
                self.write_product(w, q, r);
            }
            Opcode::Rcl | Opcode::Rcr => {
                let value = self.read(insn, &ops[0], w, 0)?;
                let count_raw = self.read(insn, &ops[1], 1, 1)?;
                let bits = u32::from(w) * 8;
                let count = (count_raw & if w == 8 { 63 } else { 31 }) as u32;
                if count != 0 {
                    let wide = u128::from(value & flags::mask(w))
                        | (u128::from(self.regs.flag(FLAG_CF)) << bits);
                    let period = bits + 1;
                    let rot = count % period;
                    let wide_mask = (1u128 << period) - 1;
                    let rotated = if insn.op == Opcode::Rcl {
                        ((wide << rot) | (wide >> (period - rot))) & wide_mask
                    } else {
                        ((wide >> rot) | (wide << (period - rot))) & wide_mask
                    };
                    let cf = (rotated >> bits) & 1 != 0;
                    let result = rotated as u64 & flags::mask(w);
                    self.regs.set_flag(FLAG_CF, cf);
                    if count == 1 {
                        let msb = (result >> (bits - 1)) & 1 != 0;
                        let of = if insn.op == Opcode::Rcl {
                            msb ^ cf
                        } else {
                            msb ^ ((result >> (bits - 2)) & 1 != 0)
                        };
                        self.regs.set_flag(FLAG_OF, of);
                    }
                    self.write(insn, &ops[0], w, 0, result)?;
                }
            }
            Opcode::Shl | Opcode::Shr | Opcode::Sar | Opcode::Rol | Opcode::Ror => {
                let kind = shift_kind(insn.op).ok_or(NexError::Unsupported("shift"))?;
                let value = self.read(insn, &ops[0], w, 0)?;
                let count = self.read(insn, &ops[1], 1, 1)?;
                let result = flags::shift(&mut self.regs, kind, value, count as u8, w);
                self.write(insn, &ops[0], w, 0, result)?;
            }
            Opcode::Ldmxcsr => {
                self.regs.mxcsr = self.read(insn, &ops[0], 4, 0)? as u32;
            }
            Opcode::Stmxcsr => {
                let v = u64::from(self.regs.mxcsr);
                self.write(insn, &ops[0], 4, 0, v)?;
            }
            Opcode::Rdtsc => {
                let t = self.steps.wrapping_mul(1_000_000);
                self.regs.write(Gpr::Rax, w, t & 0xffff_ffff);
                self.regs.write(Gpr::Rdx, w, (t >> 32) & 0xffff_ffff);
            }
            Opcode::Rdrand | Opcode::Rdseed => {
                // Deterministic splitmix64 stream: entropy quality is not
                // observable to a compatibility guest beyond nonzero bits.
                let mut z = self
                    .steps
                    .wrapping_add(0x9e37_79b9_7f4a_7c15)
                    .wrapping_add(self.regs.rip);
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                let v = z ^ (z >> 31);
                self.write(insn, &ops[0], w, 0, v)?;
                self.regs.set_flag(FLAG_CF, true);
                self.regs.set_flag(FLAG_OF, false);
                self.regs.set_flag(FLAG_SF, false);
                self.regs.set_flag(FLAG_ZF, false);
                self.regs.set_flag(FLAG_AF, false);
                self.regs.set_flag(FLAG_PF, false);
            }
            Opcode::Bswap => {
                let value = self.read(insn, &ops[0], w, 0)?;
                let swapped = match w {
                    2 => u64::from((value as u16).swap_bytes()),
                    4 => u64::from((value as u32).swap_bytes()),
                    _ => value.swap_bytes(),
                };
                self.write(insn, &ops[0], w, 0, swapped)?;
            }
            Opcode::Fninit => {
                self.regs.x87_reset();
            }
            Opcode::X87(code) => {
                self.exec_x87(insn, code, ops)?;
            }
            Opcode::Pushf => {
                // Bit 1 is reserved and always reads as 1.
                self.push(self.regs.flags | 0x2, w)?;
            }
            Opcode::Popf => {
                let value = self.pop(w)?;
                // Accept all defined flag bits (including ID, needed for
                // guest CPUID detection); bit 1 is read-as-one/reserved.
                let mask = match w {
                    2 => 0xffff,
                    4 => 0x3f_ffff,
                    _ => 0x3f_ffff,
                };
                self.regs.flags = value & mask & !0x2;
            }
            Opcode::Push => {
                let value = self.read(insn, &ops[0], w, 0)?;
                self.push(value, w)?;
            }
            Opcode::Pop => {
                let value = self.pop(w)?;
                self.write(insn, &ops[0], w, 0, value)?;
            }
            Opcode::Jmp => {
                let target = self.read(insn, &ops[0], self.ptr(), 0)?;
                self.regs.rip = target;
                return Ok(StepOutcome::BranchTaken(target));
            }
            Opcode::Jcc(cond) => {
                if cond_true(&self.regs, cond) {
                    let target = self.read(insn, &ops[0], self.ptr(), 0)?;
                    self.regs.rip = target;
                    return Ok(StepOutcome::BranchTaken(target));
                }
            }
            Opcode::Call => {
                let target = self.read(insn, &ops[0], self.ptr(), 0)?;
                self.push(self.regs.rip, self.ptr())?;
                self.regs.rip = target;
                return Ok(StepOutcome::BranchTaken(target));
            }
            Opcode::Ret => {
                let target = self.pop(self.ptr())?;
                let adjust = if insn.operand_count > 0 {
                    self.read(insn, &ops[0], 2, 0)? & 0xffff
                } else {
                    0
                };
                if adjust != 0 {
                    let sp = self.sp().wrapping_add(adjust);
                    self.set_sp(sp);
                }
                self.regs.rip = target;
                return Ok(StepOutcome::BranchTaken(target));
            }
            Opcode::Leave => {
                let frame = self.regs.read(Gpr::Rbp, self.ptr());
                self.set_sp(frame);
                let old_bp = self.pop(self.ptr())?;
                self.regs.write(Gpr::Rbp, self.ptr(), old_bp);
            }
            Opcode::Setcc(cond) => {
                let v = u64::from(cond_true(&self.regs, cond));
                self.write(insn, &ops[0], 1, 0, v)?;
            }
            Opcode::Cmovcc(cond) => {
                if cond_true(&self.regs, cond) {
                    let v = self.read(insn, &ops[1], w, 1)?;
                    self.write(insn, &ops[0], w, 0, v)?;
                }
            }
            Opcode::Xchg => {
                let a = self.read(insn, &ops[0], w, 0)?;
                let b = self.read(insn, &ops[1], w, 1)?;
                self.write(insn, &ops[0], w, 0, b)?;
                self.write(insn, &ops[1], w, 1, a)?;
            }
            Opcode::Cmpxchg => {
                // The LOCK prefix is a no-op under the cooperative
                // single-host-thread scheduler: the compare/exchange is
                // already atomic with respect to other guest threads.
                let acc = self.regs.read(Gpr::Rax, w);
                let dest = self.read(insn, &ops[0], w, 0)?;
                let src = self.read(insn, &ops[1], w, 1)?;
                let _ = flags::sub(&mut self.regs, acc, dest, w, false);
                if dest == acc {
                    self.write(insn, &ops[0], w, 0, src)?;
                } else {
                    // Mismatch: destination is unchanged, accumulator loads it.
                    self.regs.write(Gpr::Rax, w, dest);
                }
            }
            Opcode::Cmpxchg16b => {
                // CMPXCHG8B: compare RAX with m64, exchange with RCX.
                // CMPXCHG16B: compare RDX:RAX with m128, exchange with
                // RCX:RBX.  On mismatch the accumulator registers load
                // the current memory value; ZF reports the outcome.
                let m = match &ops[0] {
                    Operand::Mem(m) => m,
                    _ => return Err(NexError::Unsupported("cmpxchg16b destination")),
                };
                let addr = effective_address(&self.regs, m, insn)?;
                if w >= 16 {
                    let cur_lo = self.mem.read_u64(addr)?;
                    let cur_hi = self.mem.read_u64(addr.wrapping_add(8))?;
                    let exp_lo = self.regs.read(Gpr::Rax, 8);
                    let exp_hi = self.regs.read(Gpr::Rdx, 8);
                    if cur_lo == exp_lo && cur_hi == exp_hi {
                        // RCX:RBX -> m128: RBX is the low half (at `addr`),
                        // RCX the high half (at `addr + 8`).
                        self.mem.write_u64(addr, self.regs.read(Gpr::Rbx, 8))?;
                        self.mem
                            .write_u64(addr.wrapping_add(8), self.regs.read(Gpr::Rcx, 8))?;
                        self.regs.set_flag(FLAG_ZF, true);
                    } else {
                        self.regs.write(Gpr::Rax, 8, cur_lo);
                        self.regs.write(Gpr::Rdx, 8, cur_hi);
                        self.regs.set_flag(FLAG_ZF, false);
                    }
                } else {
                    let cur = self.mem.read_u64(addr)?;
                    let exp = self.regs.read(Gpr::Rax, 8);
                    if cur == exp {
                        self.mem.write_u64(addr, self.regs.read(Gpr::Rcx, 8))?;
                        self.regs.set_flag(FLAG_ZF, true);
                    } else {
                        self.regs.write(Gpr::Rax, 8, cur);
                        self.regs.set_flag(FLAG_ZF, false);
                    }
                }
            }
            Opcode::Xadd => {
                let dest = self.read(insn, &ops[0], w, 0)?;
                let src = self.read(insn, &ops[1], w, 1)?;
                let sum = flags::add(&mut self.regs, dest, src, w, false);
                self.write(insn, &ops[0], w, 0, sum)?;
                self.write(insn, &ops[1], w, 1, dest)?;
            }
            Opcode::Bsf | Opcode::Bsr | Opcode::Tzcnt | Opcode::Lzcnt => {
                let src = self.read(insn, &ops[1], w, 1)?;
                let value = src & flags::mask(w);
                if value == 0 {
                    let zero_result = if matches!(insn.op, Opcode::Tzcnt | Opcode::Lzcnt) {
                        u64::from(w * 8)
                    } else {
                        0
                    };
                    self.write(insn, &ops[0], w, 0, zero_result)?;
                    self.regs.set_flag(FLAG_ZF, true);
                } else {
                    // `value` is masked to the operand width, so the
                    // 64-bit scan results are already width-correct.
                    let idx = if insn.op == Opcode::Bsf || insn.op == Opcode::Tzcnt {
                        value.trailing_zeros()
                    } else if insn.op == Opcode::Lzcnt {
                        value.leading_zeros() - (64 - u32::from(w) * 8)
                    } else {
                        63 - value.leading_zeros()
                    };
                    self.write(insn, &ops[0], w, 0, u64::from(idx))?;
                    self.regs.set_flag(FLAG_ZF, false);
                }
            }
            Opcode::Bt | Opcode::Bts | Opcode::Btr | Opcode::Btc => {
                let bit_op = match insn.op {
                    Opcode::Bt => 0,
                    Opcode::Bts => 1,
                    Opcode::Btr => 2,
                    _ => 3,
                };
                let bit = self.read(insn, &ops[1], 4, 1)?;
                match &ops[0] {
                    Operand::Mem(m) => {
                        let byte_addr =
                            effective_address(&self.regs, m, insn)?.wrapping_add(bit >> 3);
                        let bit_off = (bit & 7) as u32;
                        let byte = self.mem.read_u8(byte_addr)?;
                        self.regs.set_flag(FLAG_CF, (byte >> bit_off) & 1 != 0);
                        if bit_op != 0 {
                            let new_byte = match bit_op {
                                1 => byte | (1u8 << bit_off),
                                2 => byte & !(1u8 << bit_off),
                                _ => byte ^ (1u8 << bit_off),
                            };
                            self.mem.write_u8(byte_addr, new_byte)?;
                        }
                    }
                    dest => {
                        let mask_bits = u64::from(w) * 8 - 1;
                        let idx = (bit & mask_bits) as u32;
                        let value = self.read(insn, dest, w, 0)?;
                        self.regs.set_flag(FLAG_CF, (value >> idx) & 1 != 0);
                        if bit_op != 0 {
                            let new_value = match bit_op {
                                1 => value | (1u64 << idx),
                                2 => value & !(1u64 << idx),
                                _ => value ^ (1u64 << idx),
                            };
                            self.write(insn, dest, w, 0, new_value)?;
                        }
                    }
                }
            }
            Opcode::Cpuid => {
                let leaf = self.regs.read(Gpr::Rax, 4) as u32;
                let (eax, ebx, ecx, edx): (u32, u32, u32, u32) = match leaf {
                    0 => (0x10, 0x756e_6547, 0x6c65_746e, 0x4965_6e69),
                    1 => {
                        // Family 6 / model 0x3c / stepping 3, SSE..AVX2 subset.
                        let edx = (1 << 0) // FPU
                            | (1 << 4) // TSC
                            | (1 << 5) // MSR
                            | (1 << 6) // PAE
                            | (1 << 8) // CX8
                            | (1 << 15) // CMOV
                            | (1 << 19) // CLFLUSH
                            | (1 << 23) // MMX
                            | (1 << 24) // FXSR
                            | (1 << 25) // SSE
                            | (1 << 26) // SSE2
                            | (1 << 28) // HTT
                            | (1 << 29); // SS
                        let ecx = (1 << 0) // SSE3
                            | (1 << 9) // SSSE3
                            | (1 << 12) // FMA
                            | (1 << 13) // CMPXCHG16B
                            | (1 << 19) // SSE4.1
                            | (1 << 20) // SSE4.2
                            | (1 << 25) // AES
                            | (1 << 26) // XSAVE
                            | (1 << 27) // OSXSAVE
                            | (1 << 28) // AVX
                            | (1 << 29) // F16C
                            | (1 << 30); // RDRAND
                        (0x0003_06c3, 0, ecx, edx)
                    }
                    7 => {
                        let ebx = (1 << 3) // BMI1
                            | (1 << 5) // AVX2
                            | (1 << 8) // BMI2
                            | (1 << 9); // ERMS
                        (0, ebx, 0, 0)
                    }
                    0x8000_0000 => (0x8000_0008, 0, 0, 0),
                    0x8000_0001 => (0, 0, 0, (1 << 11) | (1 << 20) | (1 << 29)),
                    0x8000_0008 => (0x0000_3018, 0, 0, 0),
                    _ => (0, 0, 0, 0),
                };
                self.regs.write(Gpr::Rax, 4, u64::from(eax));
                self.regs.write(Gpr::Rbx, 4, u64::from(ebx));
                self.regs.write(Gpr::Rcx, 4, u64::from(ecx));
                self.regs.write(Gpr::Rdx, 4, u64::from(edx));
            }
            Opcode::Xgetbv => {
                // XCR0: x87 + SSE + AVX state enabled.
                self.regs.write(Gpr::Rax, 4, 0b111);
                self.regs.write(Gpr::Rdx, 4, 0);
            }
            Opcode::Rdtscp => {
                let tsc = self.steps;
                self.regs.write(Gpr::Rax, 4, tsc & 0xffff_ffff);
                self.regs.write(Gpr::Rdx, 4, (tsc >> 32) & 0xffff_ffff);
                self.regs.write(Gpr::Rcx, 4, 0);
            }
            Opcode::Cdq => {
                let width = w.max(2);
                let acc = self.regs.read(Gpr::Rax, width);
                let sign = acc >> (width as u32 * 8 - 1) != 0;
                self.regs
                    .write(Gpr::Rdx, width, if sign { flags::mask(width) } else { 0 });
            }
            Opcode::Cwde => match w {
                8 => {
                    let v = self.regs.read(Gpr::Rax, 4) as i32 as i64 as u64;
                    self.regs.write(Gpr::Rax, 8, v);
                }
                2 => {
                    let v = i64::from(self.regs.read(Gpr::Rax, 1) as i8) as u64;
                    self.regs.write(Gpr::Rax, 2, v);
                }
                _ => {
                    let v = i64::from(self.regs.read(Gpr::Rax, 2) as i16) as u64;
                    self.regs.write(Gpr::Rax, 4, v);
                }
            },
            Opcode::RepMovsb | Opcode::Stos | Opcode::Lods | Opcode::Cmps | Opcode::Scas => {
                let count_w = insn.src_width.clamp(1, 8);
                let mut remaining = if insn.rep {
                    self.regs.read(Gpr::Rcx, count_w)
                } else {
                    1
                };
                let addr_w = insn.addr_width;
                let amask = flags::mask(addr_w);
                let backward = self.regs.flag(FLAG_DF);
                let step = |addr: u64| -> u64 {
                    if backward {
                        addr.wrapping_sub(u64::from(w)) & amask
                    } else {
                        addr.wrapping_add(u64::from(w)) & amask
                    }
                };
                let mut rsi = self.regs.read(Gpr::Rsi, addr_w);
                let mut rdi = self.regs.read(Gpr::Rdi, addr_w);
                while remaining > 0 {
                    match insn.op {
                        Opcode::RepMovsb => {
                            let value = read_bytes(&self.mem, rsi, w)?;
                            write_bytes(&mut self.mem, rdi, value, w)?;
                            rsi = step(rsi);
                            rdi = step(rdi);
                        }
                        Opcode::Stos => {
                            let value = self.regs.read(Gpr::Rax, w);
                            write_bytes(&mut self.mem, rdi, value, w)?;
                            rdi = step(rdi);
                        }
                        Opcode::Lods => {
                            let value = read_bytes(&self.mem, rsi, w)?;
                            self.regs.write(Gpr::Rax, w, value);
                            rsi = step(rsi);
                        }
                        Opcode::Cmps => {
                            let lhs = read_bytes(&self.mem, rsi, w)?;
                            let rhs = read_bytes(&self.mem, rdi, w)?;
                            let _ = flags::sub(&mut self.regs, lhs, rhs, w, false);
                            rsi = step(rsi);
                            rdi = step(rdi);
                        }
                        _ => {
                            let lhs = self.regs.read(Gpr::Rax, w);
                            let rhs = read_bytes(&self.mem, rdi, w)?;
                            let _ = flags::sub(&mut self.regs, lhs, rhs, w, false);
                            rdi = step(rdi);
                        }
                    }
                    remaining = remaining.wrapping_sub(1);
                    if insn.rep && remaining > 0 && matches!(insn.op, Opcode::Cmps | Opcode::Scas) {
                        let zf = self.regs.flag(FLAG_ZF);
                        if insn.rep_f3 && !zf {
                            break;
                        }
                        if insn.rep_f2 && zf {
                            break;
                        }
                    }
                }
                match insn.op {
                    Opcode::RepMovsb | Opcode::Lods | Opcode::Cmps => {
                        self.regs.write(Gpr::Rsi, addr_w, rsi);
                    }
                    _ => {}
                }
                match insn.op {
                    Opcode::RepMovsb | Opcode::Stos | Opcode::Cmps | Opcode::Scas => {
                        self.regs.write(Gpr::Rdi, addr_w, rdi);
                    }
                    _ => {}
                }
                if insn.rep {
                    self.regs.write(Gpr::Rcx, count_w, remaining);
                }
            }
            Opcode::Pusha => {
                let pw = self.ptr();
                let rsp0 = self.sp();
                for r in [Gpr::Rax, Gpr::Rcx, Gpr::Rdx, Gpr::Rbx] {
                    let v = self.regs.read(r, pw);
                    self.push(v, pw)?;
                }
                self.push(rsp0, pw)?;
                for r in [Gpr::Rbp, Gpr::Rsi, Gpr::Rdi] {
                    let v = self.regs.read(r, pw);
                    self.push(v, pw)?;
                }
            }
            Opcode::Popa => {
                let pw = self.ptr();
                for r in [Gpr::Rdi, Gpr::Rsi, Gpr::Rbp] {
                    let v = self.pop(pw)?;
                    self.regs.write(r, pw, v);
                }
                let _ = self.pop(pw)?;
                for r in [Gpr::Rbx, Gpr::Rdx, Gpr::Rcx, Gpr::Rax] {
                    let v = self.pop(pw)?;
                    self.regs.write(r, pw, v);
                }
            }
            Opcode::Daa => {
                let old_al = self.regs.read(Gpr::Rax, 1);
                let old_cf = self.regs.flag(FLAG_CF);
                let adjust1 = (old_al & 0xf) > 9 || self.regs.flag(FLAG_AF);
                let mut al = old_al;
                let mut cf = old_cf;
                if adjust1 {
                    let (next, carry) = al.overflowing_add(6);
                    al = next;
                    cf = old_cf || carry;
                }
                if old_al > 0x99 || old_cf {
                    al = al.wrapping_add(0x60);
                    cf = true;
                } else {
                    cf = false;
                }
                self.regs.write(Gpr::Rax, 1, al);
                flags::logic(&mut self.regs, al, 1);
                self.regs.set_flag(FLAG_AF, adjust1);
                self.regs.set_flag(FLAG_CF, cf);
            }
            Opcode::Das => {
                let old_al = self.regs.read(Gpr::Rax, 1);
                let old_cf = self.regs.flag(FLAG_CF);
                let adjust1 = (old_al & 0xf) > 9 || self.regs.flag(FLAG_AF);
                let mut al = old_al;
                let mut cf = old_cf;
                if adjust1 {
                    let (next, borrow) = al.overflowing_sub(6);
                    al = next;
                    cf = old_cf || borrow;
                }
                if old_al > 0x99 || old_cf {
                    al = al.wrapping_sub(0x60);
                    cf = true;
                } else {
                    cf = false;
                }
                self.regs.write(Gpr::Rax, 1, al);
                flags::logic(&mut self.regs, al, 1);
                self.regs.set_flag(FLAG_AF, adjust1);
                self.regs.set_flag(FLAG_CF, cf);
            }
            Opcode::Aaa => {
                let mut ax = self.regs.read(Gpr::Rax, 2);
                let al = ax & 0xff;
                if (al & 0xf) > 9 || self.regs.flag(FLAG_AF) {
                    ax = ax.wrapping_add(0x106);
                    self.regs.set_flag(FLAG_AF, true);
                    self.regs.set_flag(FLAG_CF, true);
                } else {
                    self.regs.set_flag(FLAG_AF, false);
                    self.regs.set_flag(FLAG_CF, false);
                }
                ax = (ax & !0xf) | (ax & 0xf);
                self.regs.write(Gpr::Rax, 2, ax & 0xff0f);
            }
            Opcode::Aas => {
                let mut ax = self.regs.read(Gpr::Rax, 2);
                let al = ax & 0xff;
                if (al & 0xf) > 9 || self.regs.flag(FLAG_AF) {
                    ax = ax.wrapping_sub(0x106);
                    self.regs.set_flag(FLAG_AF, true);
                    self.regs.set_flag(FLAG_CF, true);
                } else {
                    self.regs.set_flag(FLAG_AF, false);
                    self.regs.set_flag(FLAG_CF, false);
                }
                self.regs.write(Gpr::Rax, 2, ax & 0xff0f);
            }
            Opcode::PortIo => {
                return Err(NexError::Other("port io".to_owned()));
            }
            Opcode::Syscall => {
                return Err(NexError::Other("syscall".to_owned()));
            }
            Opcode::Clts => {
                self.regs.cr[0] &= !0x8;
            }
            Opcode::Maskmovq | Opcode::Maskmovdqu => {
                let width_bytes = if matches!(insn.op, Opcode::Maskmovdqu) {
                    16
                } else {
                    8
                };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?.to_le_bytes();
                let mask = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?.to_le_bytes();
                let edi = self.regs.read(Gpr::Rdi, self.ptr());
                for index in 0..width_bytes {
                    if mask[index] & 0x80 != 0 {
                        self.mem.write_u8(edi + index as u64, src[index])?;
                    }
                }
            }
            Opcode::Rdmsr => {
                let index = self.regs.read(Gpr::Rcx, 4) as u32;
                let value = if index == 0x10 {
                    self.steps.wrapping_mul(1_000_000)
                } else {
                    self.regs.msrs.get(&index).copied().unwrap_or(0)
                };
                self.regs.write(Gpr::Rax, 4, value & 0xffff_ffff);
                self.regs.write(Gpr::Rdx, 4, (value >> 32) & 0xffff_ffff);
            }
            Opcode::Wrmsr => {
                let index = self.regs.read(Gpr::Rcx, 4) as u32;
                let value = (self.regs.read(Gpr::Rdx, 4) << 32) | self.regs.read(Gpr::Rax, 4);
                self.regs.msrs.insert(index, value);
            }
            Opcode::Rdpmc => {
                self.regs.write(Gpr::Rax, 4, 0);
                self.regs.write(Gpr::Rdx, 4, 0);
            }
            Opcode::PushSeg(seg) => {
                let value = u64::from(self.regs.seg[(seg as usize).min(5)]);
                self.push(value, self.ptr())?;
            }
            Opcode::PopSeg(seg) => {
                let value = self.pop(self.ptr())?;
                self.regs.seg[(seg as usize).min(5)] = value as u16;
            }
            Opcode::MovFromCr(number) => {
                let value = self.regs.cr[(number as usize).min(7)];
                self.write(insn, &ops[0], self.ptr(), 0, value)?;
            }
            Opcode::MovToCr(number) => {
                let value = self.read(insn, &ops[0], self.ptr(), 0)?;
                self.regs.cr[(number as usize).min(7)] = value;
            }
            Opcode::MovFromDr(number) => {
                let value = self.regs.dr[(number as usize).min(7)];
                self.write(insn, &ops[0], self.ptr(), 0, value)?;
            }
            Opcode::MovToDr(number) => {
                let value = self.read(insn, &ops[0], self.ptr(), 0)?;
                self.regs.dr[(number as usize).min(7)] = value;
            }
            Opcode::Fxsave | Opcode::Xsave | Opcode::Xsaveopt => {
                let Operand::Mem(m) = &ops[0] else {
                    return Err(NexError::Unsupported("fxsave destination"));
                };
                let ea = effective_address(&self.regs, m, insn)?;
                let xsave = !matches!(insn.op, Opcode::Fxsave);
                let mut area = vec![0u8; if xsave { 576 } else { 512 }];
                area[0..2].copy_from_slice(&0x037f_u16.to_le_bytes());
                area[24..28].copy_from_slice(&self.regs.mxcsr.to_le_bytes());
                area[28..32].copy_from_slice(&0xffff_u32.to_le_bytes());
                self.mem.write(ea, &area)?;
            }
            Opcode::Fxrstr | Opcode::Xrstor => {
                let Operand::Mem(m) = &ops[0] else {
                    return Err(NexError::Unsupported("fxrstor source"));
                };
                let ea = effective_address(&self.regs, m, insn)?;
                let mut raw = [0u8; 4];
                if self.mem.read(ea + 24, &mut raw).is_ok() {
                    self.regs.mxcsr = u32::from_le_bytes(raw);
                }
            }
            Opcode::Clflush => {}
            Opcode::FarLoad(seg) => {
                let Operand::Mem(m) = &ops[1] else {
                    return Err(NexError::Unsupported("far load source"));
                };
                let ea = effective_address(&self.regs, m, insn)?;
                let (offset, selector) = if w == 8 {
                    let mut bytes = [0u8; 8];
                    self.mem.read(ea, &mut bytes)?;
                    let mut sel = [0u8; 2];
                    self.mem.read(ea + 8, &mut sel)?;
                    (u64::from_le_bytes(bytes), u16::from_le_bytes(sel))
                } else {
                    let mut bytes = [0u8; 4];
                    self.mem.read(ea, &mut bytes)?;
                    let mut sel = [0u8; 2];
                    self.mem.read(ea + 4, &mut sel)?;
                    (u64::from(u32::from_le_bytes(bytes)), u16::from_le_bytes(sel))
                };
                self.write(insn, &ops[0], w, 0, offset)?;
                self.regs.seg[(seg as usize).min(5)] = selector;
            }
            Opcode::FaultTrap => {
                return Err(NexError::Other("far transfer / xop".to_owned()));
            }
            Opcode::Bound => {
                // BOUND reg, m64/m32: fault when reg is outside [lo, hi].
                let v = self.read(insn, &ops[0], w, 0)? as u32 as i32;
                let m = match &ops[1] {
                    Operand::Mem(m) => m,
                    _ => return Err(NexError::Unsupported("bound source")),
                };
                let ea = effective_address(&self.regs, m, insn)?;
                let mut bytes = [0u8; 8];
                self.mem.read(ea, &mut bytes)?;
                let lo = i32::from_le_bytes(bytes[..4].try_into().expect("bound lo"));
                let hi = i32::from_le_bytes(bytes[4..].try_into().expect("bound hi"));
                if v < lo || v > hi {
                    return Err(NexError::Other("bound exceeded".to_owned()));
                }
            }
            Opcode::Arpl => {
                let dest = self.read(insn, &ops[0], 2, 0)? as u16;
                let src = self.read(insn, &ops[1], 2, 1)? as u16;
                self.write(insn, &ops[0], 2, 0, u64::from(dest.wrapping_add(src)))?;
            }
            Opcode::Sldt | Opcode::Str | Opcode::Smsw => {
                self.write(insn, &ops[0], 2, 0, 0)?;
            }
            Opcode::Sgdt | Opcode::Sidt => {
                // Zero-valued pseudo-descriptor (limit+base) in this model.
                match &ops[0] {
                    Operand::Mem(m) => {
                        let ea = effective_address(&self.regs, m, insn)?;
                        let n = if self.mode == GuestArch::X64 { 10 } else { 6 };
                        self.mem.write(ea, &vec![0u8; n])?;
                    }
                    _ => {
                        self.write(insn, &ops[0], w, 0, 0)?;
                    }
                }
            }
            Opcode::Lar | Opcode::Lsl => {
                self.write(insn, &ops[0], w, 0, 0)?;
                self.regs.set_flag(FLAG_ZF, false);
            }
            Opcode::Std => self.regs.set_flag(FLAG_DF, true),
            Opcode::Cld => self.regs.set_flag(FLAG_DF, false),
            Opcode::Wait | Opcode::Emms => {}
            Opcode::Int3 => {
                return Err(NexError::Other("breakpoint".to_owned()));
            }
            Opcode::Ud2 => {
                return Err(NexError::Other("illegal instruction (ud2)".to_owned()));
            }
            Opcode::Int => {
                let n = self.read(insn, &ops[0], 1, 0)?;
                return Err(NexError::Other(format!("software interrupt {n:#x}")));
            }
            Opcode::Into => {
                if self.regs.flag(FLAG_OF) {
                    return Err(NexError::Other("into: overflow interrupt".to_owned()));
                }
            }
            Opcode::Lahf => {
                let f = &self.regs;
                let ah = u64::from(f.flag(FLAG_SF)) << 7
                    | u64::from(f.flag(FLAG_ZF)) << 6
                    | u64::from(f.flag(FLAG_AF)) << 4
                    | u64::from(f.flag(FLAG_PF)) << 2
                    | 0x2
                    | u64::from(f.flag(FLAG_CF));
                let ax = self.regs.read(Gpr::Rax, 2);
                self.regs.write(Gpr::Rax, 2, (ax & 0xff) | (ah << 8));
            }
            Opcode::Sahf => {
                let ah = self.regs.read(Gpr::Rax, 2) >> 8;
                self.regs.set_flag(FLAG_SF, ah & 0x80 != 0);
                self.regs.set_flag(FLAG_ZF, ah & 0x40 != 0);
                self.regs.set_flag(FLAG_AF, ah & 0x10 != 0);
                self.regs.set_flag(FLAG_PF, ah & 0x04 != 0);
                self.regs.set_flag(FLAG_CF, ah & 0x01 != 0);
            }
            Opcode::Clc => self.regs.set_flag(FLAG_CF, false),
            Opcode::Stc => self.regs.set_flag(FLAG_CF, true),
            Opcode::Cmc => {
                let cf = self.regs.flag(FLAG_CF);
                self.regs.set_flag(FLAG_CF, !cf);
            }
            Opcode::Loop | Opcode::Loope | Opcode::Loopne | Opcode::Jrcxz => {
                let aw = insn.addr_width;
                let rcx = if insn.op == Opcode::Jrcxz {
                    self.regs.read(Gpr::Rcx, aw)
                } else {
                    let v = self.regs.read(Gpr::Rcx, aw).wrapping_sub(1) & flags::mask(aw);
                    self.regs.write(Gpr::Rcx, aw, v);
                    v
                };
                let take = match insn.op {
                    Opcode::Loop => rcx != 0,
                    Opcode::Loope => rcx != 0 && self.regs.flag(FLAG_ZF),
                    Opcode::Loopne => rcx != 0 && !self.regs.flag(FLAG_ZF),
                    _ => rcx == 0,
                };
                if take {
                    let target = self.read(insn, &ops[0], self.ptr(), 0)?;
                    self.regs.rip = target;
                    return Ok(StepOutcome::BranchTaken(target));
                }
            }
            Opcode::Enter => {
                let frame = self.read(insn, &ops[0], 2, 0)? & 0xffff;
                let level = self.read(insn, &ops[1], 1, 1)? & 0xff;
                let pw = self.ptr();
                self.push(self.regs.read(Gpr::Rbp, pw), pw)?;
                self.regs.write(Gpr::Rbp, pw, self.sp());
                let sp = self.sp().wrapping_add(frame);
                self.set_sp(sp);
                let mut bp = self.regs.read(Gpr::Rbp, pw);
                for _ in 1..level {
                    bp = bp.wrapping_sub(u64::from(pw));
                    let v = read_bytes(&self.mem, bp, pw)?;
                    self.push(v, pw)?;
                }
            }
            Opcode::Retf => {
                let ip = self.pop(w)?;
                let _cs = self.pop(w)?;
                if !ops.is_empty() {
                    let adjust = self.read(insn, &ops[0], 2, 0)? & 0xffff;
                    if adjust != 0 {
                        let sp = self.sp().wrapping_add(adjust);
                        self.set_sp(sp);
                    }
                }
                self.regs.rip = ip & flags::mask(w);
                return Ok(StepOutcome::BranchTaken(self.regs.rip));
            }
            Opcode::Iret => {
                let ip = self.pop(w)?;
                let _cs = self.pop(w)?;
                let fl = self.pop(w)?;
                let mask = match w {
                    2 => 0xffff,
                    4 => 0x3f_ffff,
                    _ => 0x3f_ffff,
                };
                self.regs.flags = fl & mask & !0x2;
                self.regs.rip = ip & flags::mask(w);
                return Ok(StepOutcome::BranchTaken(self.regs.rip));
            }
            Opcode::Xlatb => {
                let base = self.regs.read(Gpr::Rbx, insn.addr_width);
                let idx = self.regs.read(Gpr::Rax, 1);
                let v = read_bytes(&self.mem, base.wrapping_add(idx), 1)?;
                self.regs.write(Gpr::Rax, 1, v);
            }
            Opcode::Aam => {
                let base = self.read(insn, &ops[0], 1, 0)? & 0xff;
                if base == 0 {
                    return Err(NexError::Other("divide error".to_owned()));
                }
                let al = self.regs.read(Gpr::Rax, 1);
                let res = (al / base) << 8 | (al % base);
                self.regs.write(Gpr::Rax, 2, res);
                flags::logic(&mut self.regs, al % base, 1);
            }
            Opcode::Aad => {
                let base = self.read(insn, &ops[0], 1, 0)? & 0xff;
                let ax = self.regs.read(Gpr::Rax, 2);
                let res = ((ax >> 8) & 0xff)
                    .wrapping_mul(base)
                    .wrapping_add(ax & 0xff)
                    & 0xff;
                self.regs.write(Gpr::Rax, 2, res);
                flags::logic(&mut self.regs, res, 1);
            }
            Opcode::Salc => {
                let v = if self.regs.flag(FLAG_CF) { 0xff } else { 0 };
                self.regs.write(Gpr::Rax, 1, v);
            }
            Opcode::Shld | Opcode::Shrd => {
                let dst = self.read(insn, &ops[0], w, 0)?;
                let src = self.read(insn, &ops[1], w, 1)?;
                let raw_count = self.read(insn, &ops[2], 1, 2)?;
                let bits = u32::from(w) * 8;
                let count = raw_count & if w == 8 { 63 } else { 31 };
                if count != 0 {
                    let mask = flags::mask(w);
                    let (result, cf) = if insn.op == Opcode::Shld {
                        if count < u64::from(bits) {
                            let r = (dst << count) | (src >> (bits - count as u32));
                            (r & mask, (dst >> (bits - count as u32)) & 1)
                        } else {
                            ((src << (count - u64::from(bits))) & mask, 0)
                        }
                    } else if count < u64::from(bits) {
                        let r = (dst >> count) | (src << (bits - count as u32));
                        (r & mask, (dst >> (count - 1)) & 1)
                    } else {
                        ((src >> (count - u64::from(bits))) & mask, 0)
                    };
                    self.regs.set_flag(FLAG_CF, cf != 0);
                    self.regs.set_flag(FLAG_SF, (result >> (bits - 1)) & 1 != 0);
                    self.regs.set_flag(FLAG_ZF, result == 0);
                    self.regs
                        .set_flag(FLAG_PF, (result as u8).count_ones() % 2 == 0);
                    self.regs.set_flag(FLAG_AF, false);
                    let of = count == 1 && (((result >> (bits - 1)) & 1) ^ cf) != 0;
                    self.regs.set_flag(FLAG_OF, of);
                    self.write(insn, &ops[0], w, 0, result)?;
                }
            }
            Opcode::Popcnt => {
                let v = self.read(insn, &ops[1], w, 1)?;
                let c = u64::from(v.count_ones());
                self.regs.set_flag(FLAG_CF, false);
                self.regs.set_flag(FLAG_ZF, c == 0);
                self.regs.set_flag(FLAG_SF, false);
                self.regs.set_flag(FLAG_OF, false);
                self.regs.set_flag(FLAG_AF, false);
                self.regs.set_flag(FLAG_PF, false);
                self.write(insn, &ops[0], w, 0, c)?;
            }
            // ---- AVX / AVX2 (VEX) -----------------------------------------
            // Shared execution helpers in `crate::simd` are used identically
            // by the interpreter, IR replay and the native AArch64 emitter.
            Opcode::Vinsertf128 => {
                // Operands: dst, src1 (VEX.vvvv), src2 (xmm/mem128), imm8.
                if ops.len() < 4 {
                    return Err(NexError::Unsupported("vinsertf128 operand count"));
                }
                let dst = vec_reg_index(&ops[0])?;
                let src1 = vec_reg_index(&ops[1])?;
                let imm = match ops[3] {
                    Operand::Imm(v) => v,
                    _ => 0,
                };
                let src2_low: u128 = match &ops[2] {
                    Operand::Xmm(idx) => self.regs.xmm(*idx),
                    Operand::Ymm(idx) => {
                        let bytes = self.regs.read_ymm(*idx);
                        let mut low = [0u8; 16];
                        low.copy_from_slice(&bytes[..16]);
                        u128::from_le_bytes(low)
                    }
                    Operand::Mem(m) => {
                        let mut bytes = [0u8; 16];
                        self.mem
                            .read(effective_address(&self.regs, m, insn)?, &mut bytes)?;
                        u128::from_le_bytes(bytes)
                    }
                    _ => return Err(NexError::Unsupported("vinsertf128 source")),
                };
                let cur = self.regs.read_ymm(src1);
                let mut out = [0u8; 32];
                // imm8 bit 0 selects the destination lane for the 128-bit source.
                if imm & 1 != 0 {
                    out[..16].copy_from_slice(&cur[..16]);
                    out[16..].copy_from_slice(&src2_low.to_le_bytes());
                } else {
                    out[..16].copy_from_slice(&src2_low.to_le_bytes());
                    out[16..].copy_from_slice(&cur[16..]);
                }
                self.regs.write_ymm(dst, &out);
            }
            Opcode::Vextractf128 => {
                if ops.len() < 3 {
                    return Err(NexError::Unsupported("vextractf128 operand count"));
                }
                let imm = match ops[2] {
                    Operand::Imm(v) => v,
                    _ => 0,
                };
                let src_bytes: [u8; 32] = match &ops[1] {
                    Operand::Xmm(idx) | Operand::Ymm(idx) => self.regs.read_ymm(*idx),
                    Operand::Mem(m) => {
                        let mut bytes = [0u8; 32];
                        self.mem
                            .read(effective_address(&self.regs, m, insn)?, &mut bytes)?;
                        bytes
                    }
                    _ => return Err(NexError::Unsupported("vextractf128 source")),
                };
                let lane = if imm & 1 != 0 {
                    &src_bytes[16..]
                } else {
                    &src_bytes[..16]
                };
                match &ops[0] {
                    Operand::Xmm(idx) | Operand::Ymm(idx) => {
                        let mut bytes = [0u8; 16];
                        bytes.copy_from_slice(lane);
                        self.regs.set_xmm(*idx, u128::from_le_bytes(bytes));
                    }
                    Operand::Mem(m) => {
                        self.mem
                            .write(effective_address(&self.regs, m, insn)?, lane)?;
                    }
                    _ => return Err(NexError::Unsupported("vextractf128 destination")),
                }
            }
            Opcode::Vzeroupper => {
                let all = insn.vex_info().is_some_and(|v| v.l);
                for index in 0..16u8 {
                    if all {
                        self.regs.set_xmm(index, 0);
                    }
                    self.regs.zero_ymm_upper(index);
                }
            }
            Opcode::Vpmovmskb | Opcode::Pmovmskb => {
                // operands: GPR destination, vector source (register only).
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("pmovmskb operand count"));
                }
                let dest = match &ops[0] {
                    Operand::Reg(r) => *r,
                    _ => return Err(NexError::Unsupported("pmovmskb destination")),
                };
                let bytes: [u8; 32] = match &ops[1] {
                    Operand::Xmm(idx) | Operand::Ymm(idx) => self.regs.read_ymm(*idx),
                    Operand::Mem(m) => {
                        let n = insn.vector_width() as usize;
                        let mut buf = [0u8; 32];
                        self.mem
                            .read(effective_address(&self.regs, m, insn)?, &mut buf[..n])?;
                        buf
                    }
                    _ => return Err(NexError::Unsupported("pmovmskb source")),
                };
                let n = insn.vector_width() as usize;
                let mut mask = 0u64;
                for (i, byte) in bytes[..n].iter().enumerate() {
                    if byte & 0x80 != 0 {
                        mask |= 1u64 << i;
                    }
                }
                self.regs.write(dest, w, mask);
            }
            Opcode::Vmovaps | Opcode::Vmovups | Opcode::Vmovdqa | Opcode::Vmovdqu => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("AVX move operand count"));
                }
                let width = w;
                let addr_width = insn.addr_width;
                match (&ops[0], &ops[1]) {
                    (Operand::Mem(m), src_op) => {
                        let src = vec_reg_index(src_op)?;
                        crate::simd::execute_mem_store(
                            &self.regs,
                            &mut self.mem,
                            m,
                            addr_width,
                            src,
                        )?;
                    }
                    (dst_op, Operand::Mem(m)) => {
                        let dst = vec_reg_index(dst_op)?;
                        crate::simd::execute_mem1(
                            &mut self.regs,
                            &self.mem,
                            SimdOp::Vmov,
                            dst,
                            m,
                            addr_width,
                            width,
                        )?;
                    }
                    (dst_op, src_op) => {
                        let dst = vec_reg_index(dst_op)?;
                        let src = vec_reg_index(src_op)?;
                        crate::simd::execute_rrr(
                            &mut self.regs,
                            SimdOp::Vmov,
                            dst,
                            dst,
                            src,
                            width,
                        );
                    }
                }
            }
            Opcode::Vmovss | Opcode::Vmovsd => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("AVX scalar move operand count"));
                }
                let simd =
                    vex_simd_op(insn.op).ok_or(NexError::Unsupported("AVX scalar opcode"))?;
                let scalar_size: u8 = if insn.op == Opcode::Vmovss { 4 } else { 8 };
                let addr_width = insn.addr_width;
                if ops.len() >= 3 {
                    // Non-destructive merge: low scalar from src2, remaining
                    // low vector bytes from src1, upper lane zeroed by VEX.128.
                    let dst = vec_reg_index(&ops[0])?;
                    let src1 = vec_reg_index(&ops[1])?;
                    match &ops[2] {
                        Operand::Mem(m) => crate::simd::execute_mem3(
                            &mut self.regs,
                            &self.mem,
                            simd,
                            dst,
                            src1,
                            m,
                            addr_width,
                            w,
                        )?,
                        src2_op => {
                            let src2 = vec_reg_index(src2_op)?;
                            crate::simd::execute_rrr(&mut self.regs, simd, dst, src1, src2, w);
                        }
                    }
                } else {
                    match (&ops[0], &ops[1]) {
                        (Operand::Mem(m), src_op) => {
                            // Scalar memory store: only `scalar` bytes written.
                            let src = vec_reg_index(src_op)?;
                            let mut store = *m;
                            store.size = scalar_size;
                            crate::simd::execute_mem_store(
                                &self.regs,
                                &mut self.mem,
                                &store,
                                addr_width,
                                src,
                            )?;
                        }
                        (dst_op, Operand::Mem(m)) => {
                            // Scalar memory load merge: `scalar` bytes from
                            // memory, remaining low-vector bytes from `dst`.
                            let dst = vec_reg_index(dst_op)?;
                            let mut load = *m;
                            load.size = scalar_size;
                            crate::simd::execute_mem3(
                                &mut self.regs,
                                &self.mem,
                                simd,
                                dst,
                                dst,
                                &load,
                                addr_width,
                                w,
                            )?;
                        }
                        (dst_op, src_op) => {
                            // Register-destination store: two-operand merge.
                            let dst = vec_reg_index(dst_op)?;
                            let src = vec_reg_index(src_op)?;
                            crate::simd::execute_rrr(&mut self.regs, simd, dst, dst, src, w);
                        }
                    }
                }
            }
            Opcode::Vpshufb | Opcode::Vpcmpeqq | Opcode::Vpcmpgtq => {
                if ops.len() < 3 {
                    return Err(NexError::Unsupported("vex 0f38 operand count"));
                }
                let a = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let b = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                let n = insn.vector_width() as usize;
                let mut out = [0u8; 32];
                match insn.op {
                    Opcode::Vpshufb => {
                        for lane in 0..(n / 16) {
                            for i in 0..16 {
                                let idx = b[lane * 16 + i];
                                out[lane * 16 + i] = if idx & 0x80 != 0 {
                                    0
                                } else {
                                    a[lane * 16 + (idx & 0x0f) as usize]
                                };
                            }
                        }
                    }
                    Opcode::Vpcmpeqq => {
                        for i in 0..(n / 8) {
                            let x = u64::from_le_bytes(a[i * 8..i * 8 + 8].try_into().unwrap());
                            let y = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
                            let v = if x == y { u64::MAX } else { 0 };
                            out[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                    _ => {
                        for i in 0..(n / 8) {
                            let x = i64::from_le_bytes(a[i * 8..i * 8 + 8].try_into().unwrap());
                            let y = i64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
                            let v = if x > y { u64::MAX } else { 0 };
                            out[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vpunpcklqdq | Opcode::Vpunpckhqdq => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("vpunpckqdq operand count"));
                }
                let (dst_op, src1_op, src2_op) = if ops.len() >= 3 {
                    (&ops[0], &ops[1], &ops[2])
                } else {
                    (&ops[0], &ops[0], &ops[1])
                };
                let a = read_vec_operand(&self.regs, &self.mem, insn, src1_op)?;
                let b = read_vec_operand(&self.regs, &self.mem, insn, src2_op)?;
                let n = insn.vector_width() as usize;
                let mut out = [0u8; 32];
                for lane in 0..(n / 16) {
                    let base = lane * 16;
                    let off = if insn.op == Opcode::Vpunpcklqdq {
                        base
                    } else {
                        base + 8
                    };
                    out[base..base + 8].copy_from_slice(&a[off..off + 8]);
                    out[base + 8..base + 16].copy_from_slice(&b[off..off + 8]);
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, dst_op, &out, w)?;
            }
            Opcode::Vpxor
            | Opcode::Vpor
            | Opcode::Vpand
            | Opcode::Vpaddd
            | Opcode::Vpaddw
            | Opcode::Vpsubd
            | Opcode::Vaddps
            | Opcode::Vsubps
            | Opcode::Vmulps
            | Opcode::Vdivps
            | Opcode::Vaddpd
            | Opcode::Vsubpd
            | Opcode::Vmulpd
            | Opcode::Vdivpd
            | Opcode::Vaddss
            | Opcode::Vsubss
            | Opcode::Vmulss
            | Opcode::Vdivss
            | Opcode::Vpcmpeqb
            | Opcode::Vpcmpeqw
            | Opcode::Vpcmpeqd => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("AVX binary operand count"));
                }
                let simd =
                    vex_simd_op(insn.op).ok_or(NexError::Unsupported("AVX binary opcode"))?;
                let addr_width = insn.addr_width;
                let (dst_op, src1_op, src2_op) = if ops.len() >= 3 {
                    (&ops[0], &ops[1], &ops[2])
                } else {
                    (&ops[0], &ops[0], &ops[1])
                };
                let dst = vec_reg_index(dst_op)?;
                let src1 = vec_reg_index(src1_op)?;
                match src2_op {
                    Operand::Mem(m) => crate::simd::execute_mem3(
                        &mut self.regs,
                        &self.mem,
                        simd,
                        dst,
                        src1,
                        m,
                        addr_width,
                        w,
                    )?,
                    _ => {
                        let src2 = vec_reg_index(src2_op)?;
                        crate::simd::execute_rrr(&mut self.regs, simd, dst, src1, src2, w);
                    }
                }
            }
            Opcode::Vcvtsi2ss | Opcode::Vcvtsi2ss64 => {
                if ops.len() < 3 {
                    return Err(NexError::Unsupported("VCVTSI2SS operand count"));
                }
                let simd =
                    vex_simd_op(insn.op).ok_or(NexError::Unsupported("AVX conversion opcode"))?;
                let dst = vec_reg_index(&ops[0])?;
                let src1 = vec_reg_index(&ops[1])?;
                let addr_width = insn.addr_width;
                match &ops[2] {
                    Operand::Mem(m) => crate::simd::execute_mem3(
                        &mut self.regs,
                        &self.mem,
                        simd,
                        dst,
                        src1,
                        m,
                        addr_width,
                        w,
                    )?,
                    _ => {
                        // GPR integer source.
                        let raw = self.read(insn, &ops[2], insn.src_width, 2)?;
                        let value = if insn.op == Opcode::Vcvtsi2ss {
                            raw as i32 as f32
                        } else {
                            raw as i64 as f32
                        };
                        let mut out = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                        out[..4].copy_from_slice(&value.to_bits().to_le_bytes());
                        write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
                    }
                }
            }
            Opcode::Vcvtss2si | Opcode::Vcvtss2si64 => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("VCVTSS2SI operand count"));
                }
                let simd =
                    vex_simd_op(insn.op).ok_or(NexError::Unsupported("AVX conversion opcode"))?;
                let dst = match &ops[0] {
                    Operand::Reg(r) => r.index(),
                    _ => return Err(NexError::Unsupported("AVX conversion destination")),
                };
                let addr_width = insn.addr_width;
                match &ops[1] {
                    Operand::Mem(m) => crate::simd::execute_mem1(
                        &mut self.regs,
                        &self.mem,
                        simd,
                        dst,
                        m,
                        addr_width,
                        w,
                    )?,
                    src_op => {
                        let src1 = vec_reg_index(src_op)?;
                        crate::simd::execute_rrr(&mut self.regs, simd, dst, src1, 0, w);
                    }
                }
            }
            Opcode::Vucomiss | Opcode::Vcomiss => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("AVX compare operand count"));
                }
                let simd =
                    vex_simd_op(insn.op).ok_or(NexError::Unsupported("AVX compare opcode"))?;
                let addr_width = insn.addr_width;
                let src1 = vec_reg_index(&ops[0])?;
                match &ops[1] {
                    Operand::Mem(m) => crate::simd::execute_mem3(
                        &mut self.regs,
                        &self.mem,
                        simd,
                        0,
                        src1,
                        m,
                        addr_width,
                        w,
                    )?,
                    src2_op => {
                        let src2 = vec_reg_index(src2_op)?;
                        crate::simd::execute_rrr(&mut self.regs, simd, 0, src1, src2, w);
                    }
                }
            }
            Opcode::Movaps | Opcode::Movdqa | Opcode::Movss | Opcode::Movsd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("SSE move operand count"));
                }
                let value = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, value)?;
            }
            Opcode::Movd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("movd operand count"));
                }
                match (&ops[0], &ops[1]) {
                    (Operand::Xmm(dest), src) => {
                        let value = read_xmm_operand(&self.regs, &self.mem, insn, src, 1)? as u64;
                        self.regs.set_xmm(*dest, u128::from(value));
                    }
                    (dest, Operand::Xmm(src)) => {
                        let value = self.regs.xmm(*src) as u64;
                        write_xmm_operand(
                            &mut self.regs,
                            &mut self.mem,
                            insn,
                            dest,
                            0,
                            u128::from(value),
                        )?;
                    }
                    _ => return Err(NexError::Unsupported("movd operand form")),
                }
            }
            Opcode::Punpcklbw
            | Opcode::Punpcklwd
            | Opcode::Punpckldq
            | Opcode::Punpcklqdq
            | Opcode::Punpckhbw
            | Opcode::Punpckhwd
            | Opcode::Punpckhdq
            | Opcode::Punpckhqdq
            | Opcode::Packsswb
            | Opcode::Packssdw
            | Opcode::Packuswb
            | Opcode::Pshufd
            | Opcode::Pshufb => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("shuffle operand count"));
                }
                // VEX three-operand forms: a = vvvv (ops[1]), b = ops[2],
                // imm (pshufd) at ops[3]; legacy forms are two-operand.
                let is_vex = insn.vex_info().is_some();
                let (ai, bi, ii) = if is_vex { (1, 2, 3) } else { (0, 1, 2) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let compute = |a: u128, b: u128| -> u128 {
                    match insn.op {
                        Opcode::Punpcklwd => punpck(a, b, 2, false),
                        Opcode::Punpckldq => punpck(a, b, 4, false),
                        Opcode::Punpcklqdq => punpck(a, b, 8, false),
                        Opcode::Punpckhbw => punpck(a, b, 1, true),
                        Opcode::Punpckhwd => punpck(a, b, 2, true),
                        Opcode::Punpckhdq => punpck(a, b, 4, true),
                        Opcode::Punpckhqdq => punpck(a, b, 8, true),
                        Opcode::Packsswb => pack_saturate(a, b, 0),
                        Opcode::Packuswb => pack_saturate(a, b, 1),
                        Opcode::Packssdw => pack_saturate(a, b, 2),
                        Opcode::Pshufb => pshufb(a, b),
                        _ => {
                            let imm = match ops.get(ii) {
                                Some(Operand::Imm(value)) => *value,
                                _ => 0,
                            };
                            pshufd(a, imm)
                        }
                    }
                };
                let result = compute(a, b);
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Aesenc
            | Opcode::Aesenclast
            | Opcode::Aesdec
            | Opcode::Aesdeclast
            | Opcode::Aesimc => {
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let mut s = a.to_le_bytes();
                let k = b.to_le_bytes();
                let result = match insn.op {
                    Opcode::Aesenc | Opcode::Aesenclast => {
                        let sbox = aes_sbox();
                        for byte in &mut s {
                            *byte = sbox[*byte as usize];
                        }
                        s = aes_shift_rows(s, false);
                        if insn.op == Opcode::Aesenc {
                            s = aes_mix_columns(s, false);
                        }
                        for i in 0..16 {
                            s[i] ^= k[i];
                        }
                        u128::from_le_bytes(s)
                    }
                    Opcode::Aesdec | Opcode::Aesdeclast => {
                        // Equivalent-inverse-cipher round (validated
                        // against FIPS-197): InvShiftRows, InvSubBytes,
                        // optional InvMixColumns, then AddRoundKey.
                        let inv = aes_inv_sbox();
                        s = aes_shift_rows(s, true);
                        for byte in &mut s {
                            *byte = inv[*byte as usize];
                        }
                        if insn.op == Opcode::Aesdec {
                            s = aes_mix_columns(s, true);
                        }
                        for i in 0..16 {
                            s[i] ^= k[i];
                        }
                        u128::from_le_bytes(s)
                    }
                    _ => {
                        // AESIMC: inverse mix columns transform of the
                        // source operand (the round key), not the dest.
                        let s = aes_mix_columns(b.to_le_bytes(), true);
                        u128::from_le_bytes(s)
                    }
                };
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Aeskeygenassist => {
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let bytes = src.to_le_bytes();
                let word = |i: usize| -> u32 {
                    u32::from_le_bytes([
                        bytes[i * 4],
                        bytes[i * 4 + 1],
                        bytes[i * 4 + 2],
                        bytes[i * 4 + 3],
                    ])
                };
                let sbox = aes_sbox();
                let rotated = word(3).rotate_right(8);
                let mut t = u32::from_le_bytes([
                    sbox[(rotated & 0xff) as usize],
                    sbox[((rotated >> 8) & 0xff) as usize],
                    sbox[((rotated >> 16) & 0xff) as usize],
                    sbox[((rotated >> 24) & 0xff) as usize],
                ]);
                if imm & 1 != 0 {
                    const RCON: [u32; 16] = [
                        0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36, 0, 0, 0, 0, 0,
                        0,
                    ];
                    t ^= RCON[((imm >> 4) & 0xf) as usize];
                }
                if imm & 2 != 0 {
                    t ^= word(2);
                }
                if imm & 4 != 0 {
                    t ^= word(1);
                }
                if imm & 8 != 0 {
                    t ^= word(0);
                }
                let result = (src & ((1u128 << 96) - 1)) | (u128::from(t) << 96);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Pclmulqdq => {
                let (ai, bi, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let a64 = if imm & 1 != 0 {
                    (a >> 64) as u64
                } else {
                    a as u64
                };
                let b64 = if imm & 0x10 != 0 {
                    (b >> 64) as u64
                } else {
                    b as u64
                };
                let result = u128::from(pclmul64(a64, b64));
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha1rnds4 => {
                // SHA1RNDS4 dst(ABCD), src(W0E..W3), imm8 func selector.
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let (mut a, mut b, mut c, mut d) = (dw(dst, 3), dw(dst, 2), dw(dst, 1), dw(dst, 0));
                let w = [dw(src, 3), dw(src, 2), dw(src, 1), dw(src, 0)];
                let (f, k): (fn(u32, u32, u32) -> u32, u32) = match imm & 3 {
                    0 => (|b, c, d| (b & c) ^ (!b & d), 0x5a82_7999),
                    1 => (|b, c, d| b ^ c ^ d, 0x6ed9_eba1),
                    2 => (|b, c, d| (b & c) ^ (b & d) ^ (c & d), 0x8f1b_bcdc),
                    _ => (|b, c, d| b ^ c ^ d, 0xca62_c1d6),
                };
                let mut e = 0u32;
                for i in 0..4 {
                    let t = f(b, c, d)
                        .wrapping_add(a.rotate_left(5))
                        .wrapping_add(w[i])
                        .wrapping_add(e)
                        .wrapping_add(k);
                    e = d;
                    d = c;
                    c = b.rotate_left(30);
                    b = a;
                    a = t;
                }
                let result = (u128::from(a) << 96)
                    | (u128::from(b) << 64)
                    | (u128::from(c) << 32)
                    | u128::from(d);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha1nexte => {
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let result = (u128::from(dw(src, 3).wrapping_add(dw(dst, 3).rotate_left(30)))
                    << 96)
                    | (u128::from(dw(src, 2)) << 64)
                    | (u128::from(dw(src, 1)) << 32)
                    | u128::from(dw(src, 0));
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha1msg1 => {
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let d = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let s = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let (d0, d1, d2, d3) = (dw(d, 0), dw(d, 1), dw(d, 2), dw(d, 3));
                let result = (u128::from(d1 ^ d3) << 96)
                    | (u128::from(d0 ^ d2) << 64)
                    | (u128::from(dw(s, 3) ^ d1) << 32)
                    | u128::from(dw(s, 2) ^ d0);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha1msg2 => {
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let d = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let s = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let w16 = (dw(d, 3) ^ dw(s, 2)).rotate_left(1);
                let w17 = (dw(d, 2) ^ dw(s, 1)).rotate_left(1);
                let w18 = (dw(d, 1) ^ dw(s, 0)).rotate_left(1);
                let w19 = (dw(d, 0) ^ w16).rotate_left(1);
                let result = (u128::from(w16) << 96)
                    | (u128::from(w17) << 64)
                    | (u128::from(w18) << 32)
                    | u128::from(w19);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha256rnds2 => {
                // SHA256RNDS2 dst(C,D,G,H), src(A,B,E,F), WK in xmm0.
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let wk0 = self.regs.xmm(0);
                let (mut a, mut b, mut c, mut d) = (dw(src, 3), dw(src, 2), dw(dst, 3), dw(dst, 2));
                let (mut e, mut f, mut g, mut h) = (dw(src, 1), dw(src, 0), dw(dst, 1), dw(dst, 0));
                for wk in [dw(wk0, 0), dw(wk0, 1)] {
                    let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                    let ch = (e & f) ^ (!e & g);
                    let maj = (a & b) ^ (a & c) ^ (b & c);
                    let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                    let t1 = ch.wrapping_add(s1).wrapping_add(wk).wrapping_add(h);
                    let a1 = t1.wrapping_add(maj).wrapping_add(s0);
                    let e1 = t1.wrapping_add(d);
                    h = g;
                    g = f;
                    f = e;
                    e = e1;
                    d = c;
                    c = b;
                    b = a;
                    a = a1;
                }
                let result = (u128::from(a) << 96)
                    | (u128::from(b) << 64)
                    | (u128::from(e) << 32)
                    | u128::from(f);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha256msg1 => {
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let d = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let s = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let s0 = |x: u32| x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
                let (d0, d1, d2, d3) = (dw(d, 0), dw(d, 1), dw(d, 2), dw(d, 3));
                let result = (u128::from(d3.wrapping_add(s0(dw(s, 0)))) << 96)
                    | (u128::from(d2.wrapping_add(s0(d3))) << 64)
                    | (u128::from(d1.wrapping_add(s0(d2))) << 32)
                    | u128::from(d0.wrapping_add(s0(d1)));
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Sha256msg2 => {
                let dw = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let d = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let s = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let s1 = |x: u32| x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10);
                let (d0, d1, d2, d3) = (dw(d, 0), dw(d, 1), dw(d, 2), dw(d, 3));
                let w16 = d0.wrapping_add(s1(dw(s, 2)));
                let w17 = d1.wrapping_add(s1(dw(s, 3)));
                let w18 = d2.wrapping_add(s1(w16));
                let w19 = d3.wrapping_add(s1(w17));
                let result = (u128::from(w19) << 96)
                    | (u128::from(w18) << 64)
                    | (u128::from(w17) << 32)
                    | u128::from(w16);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Pcmpestrm | Opcode::Pcmpestri | Opcode::Pcmpistrm | Opcode::Pcmpistri => {
                // SSE4.2 string compare. E forms take lengths from the
                // first NUL byte; I forms from ECX/EDX low bytes.
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?.to_le_bytes();
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?.to_le_bytes();
                let first_nul = |v: &[u8; 16]| -> u64 {
                    v.iter().position(|&x| x == 0).map_or(16, |p| p as u64)
                };
                let is_i = matches!(insn.op, Opcode::Pcmpistrm | Opcode::Pcmpistri);
                let (len1, len2): (u64, u64) = if is_i {
                    (
                        (self.regs.read(Gpr::Rcx, 4) as u64 & 0xff).min(16),
                        (self.regs.read(Gpr::Rdx, 4) as u64 & 0xff).min(16),
                    )
                } else {
                    (first_nul(&a), first_nul(&b))
                };
                let agg = (imm >> 5) & 7;
                let signed = imm & 0x10 != 0;
                let hit = |i: usize| -> bool {
                    if signed {
                        match agg {
                            0 | 4 => a[i] == b[i],
                            1 | 5 => len1 == len2 && (i as u64) < len1,
                            2 => len1 > len2 && (i as u64) < len1,
                            6 => (len1 as i64) < (len2 as i64) && (i as u64) < len1,
                            3 => (a[i] as i8) > (b[i] as i8),
                            _ => (a[i] as i8) < (b[i] as i8),
                        }
                    } else {
                        match agg {
                            0 | 4 => a[i] == b[i],
                            1 | 5 => len1 == len2 && (i as u64) < len1,
                            2 => len1 > len2 && (i as u64) < len1,
                            6 => len1 < len2 && (i as u64) < len1,
                            3 => a[i] > b[i],
                            _ => a[i] < b[i],
                        }
                    }
                };
                let mut hits = [false; 16];
                for i in 0..16 {
                    hits[i] = (i as u64) < len1 && (i as u64) < len2 && hit(i);
                }
                if matches!(insn.op, Opcode::Pcmpestrm | Opcode::Pcmpistrm) {
                    // STRM forms write the byte mask to XMM0.
                    let mut mask = [0u8; 16];
                    for i in 0..16 {
                        if hits[i] {
                            mask[i] = 0xff;
                        }
                    }
                    self.regs.set_xmm(0, u128::from_le_bytes(mask));
                } else {
                    let idx = hits.iter().position(|&h| h).map_or(16u64, |p| p as u64);
                    self.regs.write(Gpr::Rcx, 4, idx);
                    self.regs.set_flag(FLAG_CF, imm & 0x01 != 0 && idx == 0);
                    self.regs.set_flag(FLAG_PF, imm & 0x02 != 0 && idx == len1);
                    self.regs.set_flag(FLAG_ZF, imm & 0x04 != 0 && idx == len2);
                    self.regs
                        .set_flag(FLAG_SF, imm & 0x08 != 0 && (idx as i64) > (len2 as i64));
                    self.regs.set_flag(FLAG_OF, imm & 0x10 != 0 && idx == len2);
                    self.regs
                        .set_flag(FLAG_AF, imm & 0x20 != 0 && idx == len2 && idx != 0);
                }
            }
            Opcode::Pfadd
            | Opcode::Pfacc
            | Opcode::Pfsub
            | Opcode::Pfsubr
            | Opcode::Pfmul
            | Opcode::Pfcmpge
            | Opcode::Pfcmpgt
            | Opcode::Pfcmpeq
            | Opcode::Pfmin
            | Opcode::Pfmax
            | Opcode::Pfrcp
            | Opcode::Pfrsqrt
            | Opcode::Pfrcpit1
            | Opcode::Pfrcpit2
            | Opcode::Pfrsqit1
            | Opcode::Pfnacc
            | Opcode::Pfpnacc
            | Opcode::Pfcma
            | Opcode::Pi2fw
            | Opcode::Pi2fd
            | Opcode::Pf2iw
            | Opcode::Pf2id
            | Opcode::Pavgusb
            | Opcode::Pswapd
            | Opcode::Pmulhrw => {
                // 3DNow!: two packed singles in the low 64 bits; the
                // destination is also the first source.
                let cur = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let pair = |v: u128| (f32::from_bits(v as u32), f32::from_bits((v >> 32) as u32));
                let (a0, a1) = pair(cur);
                let (b0, b1) = pair(src);
                let i0 = src as u32 as i32;
                let i1 = (src >> 32) as u32 as i32;
                let cmp = |x: bool| {
                    if x {
                        f32::from_bits(0xffff_ffff)
                    } else {
                        0.0f32
                    }
                };
                let lo: u128 = match insn.op {
                    Opcode::Pfadd | Opcode::Pfacc => {
                        u128::from((a0 + b0).to_bits()) | (u128::from((a1 + b1).to_bits()) << 32)
                    }
                    Opcode::Pfsub => {
                        u128::from((a0 - b0).to_bits()) | (u128::from((a1 - b1).to_bits()) << 32)
                    }
                    Opcode::Pfsubr => {
                        u128::from((b0 - a0).to_bits()) | (u128::from((b1 - a1).to_bits()) << 32)
                    }
                    Opcode::Pfmul => {
                        u128::from((a0 * b0).to_bits()) | (u128::from((a1 * b1).to_bits()) << 32)
                    }
                    Opcode::Pfcmpge => {
                        u128::from(cmp(a0 >= b0).to_bits())
                            | (u128::from(cmp(a1 >= b1).to_bits()) << 32)
                    }
                    Opcode::Pfcmpgt => {
                        u128::from(cmp(a0 > b0).to_bits())
                            | (u128::from(cmp(a1 > b1).to_bits()) << 32)
                    }
                    Opcode::Pfcmpeq => {
                        u128::from(cmp(a0 == b0).to_bits())
                            | (u128::from(cmp(a1 == b1).to_bits()) << 32)
                    }
                    Opcode::Pfmin => {
                        u128::from(a0.min(b0).to_bits()) | (u128::from(a1.min(b1).to_bits()) << 32)
                    }
                    Opcode::Pfmax => {
                        u128::from(a0.max(b0).to_bits()) | (u128::from(a1.max(b1).to_bits()) << 32)
                    }
                    Opcode::Pfrcp => {
                        u128::from((1.0 / a0).to_bits()) | (u128::from((1.0 / a1).to_bits()) << 32)
                    }
                    Opcode::Pfrsqrt => {
                        u128::from((1.0 / a0.sqrt()).to_bits())
                            | (u128::from((1.0 / a1.sqrt()).to_bits()) << 32)
                    }
                    Opcode::Pfrcpit1 => {
                        u128::from((a0 * (2.0 - a0 * b0)).to_bits())
                            | (u128::from((a1 * (2.0 - a1 * b1)).to_bits()) << 32)
                    }
                    Opcode::Pfrcpit2 => {
                        let t0 = a0 * (2.0 - a0 * b0);
                        let t1 = a1 * (2.0 - a1 * b1);
                        u128::from((t0 * (2.0 - t0 * b0)).to_bits())
                            | (u128::from((t1 * (2.0 - t1 * b1)).to_bits()) << 32)
                    }
                    Opcode::Pfrsqit1 => {
                        u128::from((a0 * (1.5 - 0.5 * a0 * b0 * b0)).to_bits())
                            | (u128::from((a1 * (1.5 - 0.5 * a1 * b1 * b1)).to_bits()) << 32)
                    }
                    Opcode::Pfnacc => {
                        u128::from((a0 - a0 * b0).to_bits())
                            | (u128::from((a1 - a1 * b1).to_bits()) << 32)
                    }
                    Opcode::Pfpnacc => {
                        u128::from((-(a0 * b0) - a0).to_bits())
                            | (u128::from((-(a1 * b1) - a1).to_bits()) << 32)
                    }
                    Opcode::Pfcma => {
                        u128::from((a0 * b0 + b0).to_bits())
                            | (u128::from((a1 * b1 + b1).to_bits()) << 32)
                    }
                    Opcode::Pi2fw => {
                        u128::from((i0 as f32).to_bits())
                            | (u128::from((i1 as f32).to_bits()) << 32)
                    }
                    Opcode::Pi2fd => {
                        u128::from((i0 as f64).to_bits())
                            | (u128::from((i1 as f64).to_bits()) << 64)
                    }
                    Opcode::Pf2iw | Opcode::Pf2id => {
                        u128::from((b0.trunc() as i32) as u32)
                            | (u128::from((b1.trunc() as i32) as u32) << 32)
                    }
                    Opcode::Pavgusb => {
                        let mut r = 0u128;
                        for i in 0..8 {
                            let x = (cur >> (8 * i)) & 0xff;
                            let y = (src >> (8 * i)) & 0xff;
                            r |= (((x + y + 1) >> 1) & 0xff) << (8 * i);
                        }
                        r
                    }
                    Opcode::Pswapd => {
                        let v = src as u64;
                        u128::from((v << 32) | (v >> 32))
                    }
                    Opcode::Pmulhrw => {
                        let mut r = 0u128;
                        for i in 0..4 {
                            let x = i32::from((cur >> (16 * i)) as u16 as i16);
                            let y = i32::from((src >> (16 * i)) as u16 as i16);
                            let v = ((x * y + 0x8000) >> 16) as u16;
                            r |= u128::from(v) << (16 * i);
                        }
                        r
                    }
                    _ => unreachable!("3dnow group"),
                };
                let result = if insn.op == Opcode::Pi2fd {
                    lo
                } else {
                    (cur & !0xffff_ffff_ffff_ffffu128) | (lo & 0xffff_ffff_ffff_ffffu128)
                };
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Phaddw | Opcode::Phaddd | Opcode::Phsubw | Opcode::Phsubd => {
                let is_vex = insn.vex_info().is_some();
                let (ai, bi) = if is_vex { (1, 2) } else { (0, 1) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let sub = matches!(insn.op, Opcode::Phsubw | Opcode::Phsubd);
                let compute = |a: u128, b: u128| -> u128 {
                    let mut result = 0u128;
                    if matches!(insn.op, Opcode::Phaddw | Opcode::Phsubw) {
                        let w = |v: u128, i: u32| -> i32 {
                            ((v >> (i * 16)) & 0xffff) as u16 as i16 as i32
                        };
                        let lanes = [
                            (w(a, 0), w(a, 1)),
                            (w(a, 2), w(a, 3)),
                            (w(b, 0), w(b, 1)),
                            (w(b, 2), w(b, 3)),
                            (w(a, 4), w(a, 5)),
                            (w(a, 6), w(a, 7)),
                            (w(b, 4), w(b, 5)),
                            (w(b, 6), w(b, 7)),
                        ];
                        for (i, (x, y)) in lanes.iter().enumerate() {
                            let r = if sub { x - y } else { x + y } as u16;
                            result |= u128::from(r) << (i * 16);
                        }
                    } else {
                        let d = |v: u128, i: u32| -> i64 {
                            ((v >> (i * 32)) & 0xffff_ffff) as u32 as i32 as i64
                        };
                        let lanes = [
                            (d(a, 0), d(a, 1)),
                            (d(a, 2), d(a, 3)),
                            (d(b, 0), d(b, 1)),
                            (d(b, 2), d(b, 3)),
                        ];
                        for (i, (x, y)) in lanes.iter().enumerate() {
                            let r = if sub { x - y } else { x + y } as u32;
                            result |= u128::from(r) << (i * 32);
                        }
                    }
                    result
                };
                let mut result = compute(a, b);
                if w == 8 {
                    result &= 0xffff_ffff_ffff_ffff;
                }
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Pmaddubsw => {
                let is_vex = insn.vex_info().is_some();
                let (ai, bi) = if is_vex { (1, 2) } else { (0, 1) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let compute = |a: u128, b: u128| -> u128 {
                    let mut result = 0u128;
                    for i in 0..8u32 {
                        let a0 = ((a >> (i * 16)) & 0xff) as i32;
                        let a1 = ((a >> (i * 16 + 8)) & 0xff) as i32;
                        let b0 = (((b >> (i * 16)) & 0xff) as u8 as i8) as i32;
                        let b1 = (((b >> (i * 16 + 8)) & 0xff) as u8 as i8) as i32;
                        let r = (a0 * b0 + a1 * b1).clamp(-32768, 32767) as u16;
                        result |= u128::from(r) << (i * 16);
                    }
                    result
                };
                let mut result = compute(a, b);
                if w == 8 {
                    result &= 0xffff_ffff_ffff_ffff;
                }
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Psignb | Opcode::Psignw | Opcode::Psignd => {
                let is_vex = insn.vex_info().is_some();
                let (ai, bi) = if is_vex { (1, 2) } else { (0, 1) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let (bits, count): (u32, u32) = match insn.op {
                    Opcode::Psignb => (8, 16),
                    Opcode::Psignw => (16, 8),
                    _ => (32, 4),
                };
                let lane_mask = (1u128 << bits) - 1;
                let compute = |a: u128, b: u128| -> u128 {
                    let mut result = 0u128;
                    for i in 0..count {
                        let av = (a >> (i * bits)) & lane_mask;
                        let sign = (b >> (i * bits + bits - 1)) & 1;
                        let r = if sign == 1 {
                            let neg =
                                ((av as u64).wrapping_neg() & ((1u64 << bits) - 1) as u64) as u128;
                            // Saturate the most-negative lane to the max positive.
                            if av == (1u128 << (bits - 1)) {
                                (1u128 << (bits - 1)) - 1
                            } else {
                                neg
                            }
                        } else {
                            av
                        };
                        result |= r << (i * bits);
                    }
                    result
                };
                let mut result = compute(a, b);
                if w == 8 {
                    result &= 0xffff_ffff_ffff_ffff;
                }
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Pmulhrsw => {
                let is_vex = insn.vex_info().is_some();
                let (ai, bi) = if is_vex { (1, 2) } else { (0, 1) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let compute = |a: u128, b: u128| -> u128 {
                    let mut result = 0u128;
                    for i in 0..8u32 {
                        let x = ((a >> (i * 16)) & 0xffff) as u16 as i16 as i32;
                        let y = ((b >> (i * 16)) & 0xffff) as u16 as i16 as i32;
                        let r = (((x * y) + 0x4000) >> 15).clamp(-32768, 32767) as u16;
                        result |= u128::from(r) << (i * 16);
                    }
                    result
                };
                let mut result = compute(a, b);
                if w == 8 {
                    result &= 0xffff_ffff_ffff_ffff;
                }
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Pblendvb | Opcode::Blendvps | Opcode::Blendvpd => {
                let is_vex = insn.vex_info().is_some();
                let (ai, bi, ii) = if is_vex { (1, 2, 3) } else { (0, 1, 2) };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let mask_reg = ((imm >> 4) & 0xf) as u8;
                let m = self.regs.xmm(mask_reg);
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let compute = |a: u128, b: u128, m: u128| -> u128 {
                    match insn.op {
                        Opcode::Pblendvb => {
                            let mut out = 0u128;
                            for i in 0..16u32 {
                                let byte = if (m >> (i * 8 + 7)) & 1 == 1 {
                                    (b >> (i * 8)) & 0xff
                                } else {
                                    (a >> (i * 8)) & 0xff
                                };
                                out |= byte << (i * 8);
                            }
                            out
                        }
                        Opcode::Blendvps => {
                            let mut out = 0u128;
                            for i in 0..4u32 {
                                let lane = if (m >> (i * 32 + 31)) & 1 == 1 {
                                    (b >> (i * 32)) & 0xffff_ffff
                                } else {
                                    (a >> (i * 32)) & 0xffff_ffff
                                };
                                out |= lane << (i * 32);
                            }
                            out
                        }
                        _ => {
                            let mut out = 0u128;
                            for i in 0..2u32 {
                                let lane = if (m >> (i * 64 + 63)) & 1 == 1 {
                                    (b >> (i * 64)) & 0xffff_ffff_ffff_ffff
                                } else {
                                    (a >> (i * 64)) & 0xffff_ffff_ffff_ffff
                                };
                                out |= lane << (i * 64);
                            }
                            out
                        }
                    }
                };
                let result = compute(a, b, m);
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let mvec = self.regs.read_ymm(mask_reg);
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let m_hi = u128::from_le_bytes(mvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi, m_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Ptest => {
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let (mut and_zero, mut andnot_zero) = (a & b == 0, a & !b == 0);
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    for i in 0..32 {
                        and_zero &= avec[i] & bvec[i] == 0;
                        andnot_zero &= avec[i] & !bvec[i] == 0;
                    }
                }
                self.regs.set_flag(FLAG_CF, and_zero);
                self.regs.set_flag(FLAG_ZF, andnot_zero);
                self.regs.set_flag(FLAG_OF, false);
                self.regs.set_flag(FLAG_SF, false);
                self.regs.set_flag(FLAG_AF, false);
                self.regs.set_flag(FLAG_PF, false);
            }
            Opcode::Vtestps | Opcode::Vtestpd => {
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let mut all_zero = a & b == 0;
                if insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[0])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                    for i in 0..32 {
                        all_zero &= avec[i] & bvec[i] == 0;
                    }
                }
                self.regs.set_flag(FLAG_ZF, all_zero);
                self.regs.set_flag(FLAG_PF, !all_zero);
                self.regs.set_flag(FLAG_CF, false);
                self.regs.set_flag(FLAG_OF, false);
            }
            Opcode::Cvtpi2ps | Opcode::Cvtpi2pd => {
                // Packed MMX ints (low 64 bits of src) to FP in dst xmm.
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let lo = (src & 0xffff_ffff) as u32 as i32;
                let hi = ((src >> 32) & 0xffff_ffff) as u32 as i32;
                let result: u128 = if insn.op == Opcode::Cvtpi2pd {
                    u128::from((lo as f64).to_bits()) | (u128::from((hi as f64).to_bits()) << 64)
                } else {
                    u128::from((lo as f32).to_bits()) | (u128::from((hi as f32).to_bits()) << 32)
                };
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Phminposuw => {
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let mut minv = u16::MAX;
                let mut mini = 0u32;
                for i in 0..8u32 {
                    let v = ((src >> (i * 16)) & 0xffff) as u16;
                    if v < minv {
                        minv = v;
                        mini = i;
                    }
                }
                let result = u128::from(minv) | (u128::from(mini) << 16);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Mpsadbw => {
                let (ai, bi, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                // imm[2:0] offset; sums read 4 bytes at imm and
                // 8+imm within each 64-bit half, so the architected
                // range is 0..=4 (imm[7:3] reserved). Clamp: imm>=5
                // would index past the 16-byte operand (reviewer-
                // verified host panic).
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => ((*v & 7) as usize).min(4),
                    _ => 0,
                };
                let compute = |a: u128, b: u128| -> u128 {
                    let ab = a.to_le_bytes();
                    let bb = b.to_le_bytes();
                    let sum = |base: usize| -> u32 {
                        (0..4)
                            .map(|k| (ab[base + k] as i32 - bb[base + k] as i32).abs() as u32)
                            .sum()
                    };
                    u128::from(sum(imm)) | (u128::from(sum(8 + imm)) << 64)
                };
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a = u128::from_le_bytes(avec[..16].try_into().expect("32-byte vec"));
                    let b = u128::from_le_bytes(bvec[..16].try_into().expect("32-byte vec"));
                    let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&compute(a, b).to_le_bytes());
                    bytes[16..].copy_from_slice(&compute(ah, bh).to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                    write_xmm_operand(
                        &mut self.regs,
                        &mut self.mem,
                        insn,
                        &ops[0],
                        0,
                        compute(a, b),
                    )?;
                }
            }
            Opcode::Movbe => {
                let v = self.read(insn, &ops[1], w, 1)?;
                let swapped = match w {
                    2 => u64::from((v as u16).swap_bytes()),
                    4 => u64::from((v as u32).swap_bytes()),
                    _ => v.swap_bytes(),
                };
                self.write(insn, &ops[0], w, 0, swapped)?;
            }
            Opcode::Crc32 | Opcode::Crc32B => {
                const fn build_table() -> [u32; 256] {
                    let mut table = [0u32; 256];
                    let mut index = 0;
                    while index < 256 {
                        let mut crc = index as u32;
                        let mut bit = 0;
                        while bit < 8 {
                            crc = if crc & 1 != 0 {
                                0x82f6_3b78 ^ (crc >> 1)
                            } else {
                                crc >> 1
                            };
                            bit += 1;
                        }
                        table[index] = crc;
                        index += 1;
                    }
                    table
                }
                static TABLE: [u32; 256] = build_table();
                let mut crc = self.read(insn, &ops[0], w, 0)? as u32;
                let value = self.read(insn, &ops[1], w, 1)?;
                let src_len = if matches!(insn.op, Opcode::Crc32B) {
                    1
                } else {
                    u32::from(w)
                };
                for byte_index in 0..src_len {
                    let byte = ((value >> (8 * byte_index)) & 0xff) as u32;
                    crc = TABLE[((crc ^ byte) & 0xff) as usize] ^ (crc >> 8);
                }
                self.write(insn, &ops[0], w, 0, u64::from(crc))?;
            }
            Opcode::Adcx | Opcode::Adox => {
                let a = self.read(insn, &ops[0], w, 0)?;
                let b = self.read(insn, &ops[1], w, 1)?;
                let carry = if insn.op == Opcode::Adcx {
                    self.regs.flag(FLAG_CF)
                } else {
                    self.regs.flag(FLAG_OF)
                };
                let total = u128::from(a & flags::mask(w))
                    + u128::from(b & flags::mask(w))
                    + u128::from(carry);
                let new_carry = total > u128::from(flags::mask(w));
                if insn.op == Opcode::Adcx {
                    self.regs.set_flag(FLAG_CF, new_carry);
                } else {
                    self.regs.set_flag(FLAG_OF, new_carry);
                }
                self.write(insn, &ops[0], w, 0, total as u64)?;
            }
            Opcode::PmovsxBw
            | Opcode::PmovsxBd
            | Opcode::PmovsxBq
            | Opcode::PmovsxWd
            | Opcode::PmovsxWq
            | Opcode::PmovsxDq
            | Opcode::PmovzxBw
            | Opcode::PmovzxBd
            | Opcode::PmovzxBq
            | Opcode::PmovzxWd
            | Opcode::PmovzxWq
            | Opcode::PmovzxDq => {
                let si = if insn.vex_info().is_some() { 2 } else { 1 };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[si], si)?;
                let (sbits, dbits, signed): (u32, u32, bool) = match insn.op {
                    Opcode::PmovsxBw | Opcode::PmovzxBw => (8, 16, insn.op == Opcode::PmovsxBw),
                    Opcode::PmovsxBd | Opcode::PmovzxBd => (8, 32, insn.op == Opcode::PmovsxBd),
                    Opcode::PmovsxBq | Opcode::PmovzxBq => (8, 64, insn.op == Opcode::PmovsxBq),
                    Opcode::PmovsxWd | Opcode::PmovzxWd => (16, 32, insn.op == Opcode::PmovsxWd),
                    Opcode::PmovsxWq | Opcode::PmovzxWq => (16, 64, insn.op == Opcode::PmovsxWq),
                    _ => (32, 64, insn.op == Opcode::PmovsxDq),
                };
                let count = (u32::from(insn.width) * 8) / dbits;
                let smask = (1u64 << sbits) - 1;
                let dmask = (1u128 << dbits) - 1;
                let mut out = [0u8; 32];
                for i in 0..count {
                    let raw = (src >> (i * sbits)) as u64 & smask;
                    let v = if signed {
                        ((raw << (64 - sbits)) as i64 >> (64 - sbits)) as u64
                    } else {
                        raw
                    };
                    let lane = (u128::from(v) & dmask).to_le_bytes();
                    let at = (i * dbits / 8) as usize;
                    out[at..at + (dbits / 8) as usize]
                        .copy_from_slice(&lane[..(dbits / 8) as usize]);
                }
                if insn.width == 32 {
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, 32)?;
                } else {
                    let result = u128::from_le_bytes(out[..16].try_into().expect("16-byte vec"));
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Roundps | Opcode::Roundpd | Opcode::Roundss | Opcode::Roundsd => {
                let (di, si, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let mode = imm & 3;
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[si], si)?;
                let round32 = |x: f32| -> f32 {
                    match mode {
                        0 => x.round_ties_even(),
                        1 => x.floor(),
                        2 => x.ceil(),
                        _ => x.trunc(),
                    }
                };
                let round64 = |x: f64| -> f64 {
                    match mode {
                        0 => x.round_ties_even(),
                        1 => x.floor(),
                        2 => x.ceil(),
                        _ => x.trunc(),
                    }
                };
                let result = match insn.op {
                    Opcode::Roundps => {
                        let mut out = 0u128;
                        for i in 0..4u32 {
                            let lane =
                                round32(f32::from_bits(((src >> (i * 32)) & 0xffff_ffff) as u32));
                            out |= u128::from(lane.to_bits()) << (i * 32);
                        }
                        out
                    }
                    Opcode::Roundpd => {
                        let mut out = 0u128;
                        for i in 0..2u32 {
                            let lane = round64(f64::from_bits((src >> (i * 64)) as u64));
                            out |= u128::from(lane.to_bits()) << (i * 64);
                        }
                        out
                    }
                    Opcode::Roundss => {
                        let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[di], di)?;
                        let lane = round32(f32::from_bits((src & 0xffff_ffff) as u32));
                        (dst & !0xffff_ffffu128) | u128::from(lane.to_bits())
                    }
                    _ => {
                        let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[di], di)?;
                        let lane = round64(f64::from_bits(src as u64));
                        (dst & !0xffff_ffff_ffff_ffffu128) | u128::from(lane.to_bits())
                    }
                };
                if insn.vex_info().is_some()
                    && insn.width == 32
                    && matches!(insn.op, Opcode::Roundps | Opcode::Roundpd)
                {
                    let vec = read_vec_operand(&self.regs, &self.mem, insn, &ops[si])?;
                    let src_hi = u128::from_le_bytes(vec[16..].try_into().expect("32-byte vec"));
                    let hi = if insn.op == Opcode::Roundps {
                        let mut out = 0u128;
                        for i in 0..4u32 {
                            let lane = round32(f32::from_bits(
                                ((src_hi >> (i * 32)) & 0xffff_ffff) as u32,
                            ));
                            out |= u128::from(lane.to_bits()) << (i * 32);
                        }
                        out
                    } else {
                        let mut out = 0u128;
                        for i in 0..2u32 {
                            let lane = round64(f64::from_bits((src_hi >> (i * 64)) as u64));
                            out |= u128::from(lane.to_bits()) << (i * 64);
                        }
                        out
                    };
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Blendps | Opcode::Blendpd | Opcode::Pblendw | Opcode::Vpblendd => {
                let (ai, bi, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let bits: u32 = match insn.op {
                    Opcode::Blendps | Opcode::Vpblendd => 32,
                    Opcode::Blendpd => 64,
                    _ => 16,
                };
                let lane_mask = (1u128 << bits) - 1;
                let compute = |a: u128, b: u128, imm: u64, lane0: u32| -> u128 {
                    let mut result = 0u128;
                    for i in 0..(128 / bits) {
                        let lane = if (imm >> (lane0 + i)) & 1 == 1 {
                            (b >> (i * bits)) & lane_mask
                        } else {
                            (a >> (i * bits)) & lane_mask
                        };
                        result |= lane << (i * bits);
                    }
                    result
                };
                let result = compute(a, b, imm, 0);
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let hi = compute(ah, bh, imm, 128 / bits);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Palignr => {
                let is_vex = insn.vex_info().is_some();
                let (ai, bi, ii) = if is_vex { (1, 2, 3) } else { (0, 1, 2) };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v as usize,
                    _ => 0,
                };
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let mut concat = [0u8; 64];
                    concat[..32].copy_from_slice(&bvec);
                    concat[32..].copy_from_slice(&avec);
                    let mut out = [0u8; 32];
                    for i in 0..32 {
                        if i + imm < 64 {
                            out[i] = concat[i + imm];
                        }
                    }
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, 32)?;
                } else {
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                    let (concat, take) = if w == 8 {
                        let mut c = [0u8; 32];
                        c[..8].copy_from_slice(&b.to_le_bytes()[..8]);
                        c[8..16].copy_from_slice(&a.to_le_bytes()[..8]);
                        (c, 8usize)
                    } else {
                        let mut c = [0u8; 32];
                        c[..16].copy_from_slice(&b.to_le_bytes());
                        c[16..].copy_from_slice(&a.to_le_bytes());
                        (c, 16usize)
                    };
                    let clen = concat.len();
                    let mut out = [0u8; 16];
                    for (i, slot) in out.iter_mut().take(take).enumerate() {
                        if i + imm < clen {
                            *slot = concat[i + imm];
                        }
                    }
                    let result = u128::from_le_bytes(out);
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Pextrb | Opcode::Pextrd | Opcode::Pextrq => {
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let (lane_bits, dest_w): (u32, u8) = match insn.op {
                    Opcode::Pextrb => (8, 1),
                    Opcode::Pextrd => (32, 4),
                    _ => (64, 8),
                };
                let lane = imm % (128 / lane_bits);
                let v = (src >> (lane * lane_bits)) as u64;
                self.write(insn, &ops[0], dest_w, 0, v)?;
            }
            Opcode::Pinsrb | Opcode::Pinsrd | Opcode::Pinsrq => {
                let (di, si, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[di], di)?;
                let (lane_bits, src_w): (u32, u8) = match insn.op {
                    Opcode::Pinsrb => (8, 1),
                    Opcode::Pinsrq => (64, 8),
                    _ => (32, 4),
                };
                let word = self.read(insn, &ops[si], src_w, si)?;
                let lane = imm % (128 / lane_bits);
                let lane_mask = ((1u128 << lane_bits) - 1) << (lane * lane_bits);
                let result = (dst & !lane_mask)
                    | ((u128::from(word) & ((1u128 << lane_bits) - 1)) << (lane * lane_bits));
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Insertps => {
                let (di, si, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[di], di)?;
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[si], si)?;
                let src_lane = (imm >> 6) & 3;
                let dst_lane = imm & 0xf;
                let v = (src >> (src_lane * 32)) & 0xffff_ffff;
                let mut result = if (imm >> 4) & 1 == 1 { 0 } else { dst };
                if dst_lane < 4 {
                    result =
                        (result & !(0xffff_ffffu128 << (dst_lane * 32))) | (v << (dst_lane * 32));
                }
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Dpps | Opcode::Dppd => {
                let (ai, bi, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let compute = |a: u128, b: u128| -> u128 {
                    if insn.op == Opcode::Dpps {
                        let mut sum = 0f32;
                        for j in 0..4u32 {
                            if (imm >> (4 + j)) & 1 == 1 {
                                let av = f32::from_bits(((a >> (j * 32)) & 0xffff_ffff) as u32);
                                let bv = f32::from_bits(((b >> (j * 32)) & 0xffff_ffff) as u32);
                                sum += av * bv;
                            }
                        }
                        let mut out = 0u128;
                        for i in 0..4u32 {
                            if (imm >> i) & 1 == 1 {
                                out |= u128::from(sum.to_bits()) << (i * 32);
                            }
                        }
                        out
                    } else {
                        let mut sum = 0f64;
                        for j in 0..2u32 {
                            if (imm >> (4 + j)) & 1 == 1 {
                                sum += f64::from_bits((a >> (j * 64)) as u64)
                                    * f64::from_bits((b >> (j * 64)) as u64);
                            }
                        }
                        let mut out = 0u128;
                        for i in 0..2u32 {
                            if (imm >> i) & 1 == 1 {
                                out |= u128::from(sum.to_bits()) << (i * 64);
                            }
                        }
                        out
                    }
                };
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a = u128::from_le_bytes(avec[..16].try_into().expect("32-byte vec"));
                    let b = u128::from_le_bytes(bvec[..16].try_into().expect("32-byte vec"));
                    let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&compute(a, b).to_le_bytes());
                    bytes[16..].copy_from_slice(&compute(ah, bh).to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                    write_xmm_operand(
                        &mut self.regs,
                        &mut self.mem,
                        insn,
                        &ops[0],
                        0,
                        compute(a, b),
                    )?;
                }
            }
            Opcode::Bextr
            | Opcode::Bzhi
            | Opcode::Blsi
            | Opcode::Blsmsk
            | Opcode::Blsr
            | Opcode::Mulx
            | Opcode::Shlx
            | Opcode::Shrx
            | Opcode::Sarx
            | Opcode::Andn
            | Opcode::Pdep
            | Opcode::Pext
            | Opcode::Rorx => {
                let bits = u32::from(w) * 8;
                let mask_count = bits - 1;
                match insn.op {
                    Opcode::Andn => {
                        // ANDN dest(vvvv), src1(reg, inverted), src2(rm).
                        let a = self.read(insn, &ops[1], w, 1)?;
                        let b = self.read(insn, &ops[2], w, 2)?;
                        self.write(insn, &ops[0], w, 0, (!a & b) & flags::mask(w))?;
                    }
                    Opcode::Blsi | Opcode::Blsmsk | Opcode::Blsr => {
                        let s = self.read(insn, &ops[1], w, 1)?;
                        let r = match insn.op {
                            Opcode::Blsi => s.wrapping_neg() & s,
                            Opcode::Blsmsk => s.wrapping_sub(1) & !s,
                            _ => s & s.wrapping_sub(1),
                        };
                        self.write(insn, &ops[0], w, 0, r & flags::mask(w))?;
                    }
                    Opcode::Mulx => {
                        // MULX hi(vvvv), lo(r/m-reg2), src: the lo destination
                        // register is also a multiplicand (old value), the
                        // other multiplicand is ops[2]. Operands here are
                        // (lo-reg, hi-vvvv, src).
                        let a = self.read(insn, &ops[0], w, 0)? & flags::mask(w);
                        let b = self.read(insn, &ops[2], w, 2)? & flags::mask(w);
                        let product = u128::from(a) * u128::from(b);
                        let (hi, lo) = if w == 8 {
                            ((product >> 64) as u64, product as u64)
                        } else {
                            ((product >> 32) as u64, product as u64)
                        };
                        self.write(insn, &ops[1], w, 1, hi)?;
                        self.write(insn, &ops[0], w, 0, lo)?;
                    }
                    Opcode::Pdep | Opcode::Pext => {
                        let mask = self.read(insn, &ops[1], w, 1)? & flags::mask(w);
                        let s = self.read(insn, &ops[2], w, 2)? & flags::mask(w);
                        let mut result = 0u64;
                        let mut src_bit = 0u32;
                        for i in 0..bits {
                            if mask & (1u64 << i) != 0 {
                                if insn.op == Opcode::Pdep {
                                    if (s >> src_bit) & 1 != 0 {
                                        result |= 1u64 << i;
                                    }
                                } else if (s >> i) & 1 != 0 {
                                    result |= 1u64 << src_bit;
                                }
                                src_bit += 1;
                            }
                        }
                        self.write(insn, &ops[0], w, 0, result & flags::mask(w))?;
                    }
                    Opcode::Rorx => {
                        let s = self.read(insn, &ops[1], w, 1)? & flags::mask(w);
                        let imm = match &ops[2] {
                            Operand::Imm(v) => *v as u32,
                            _ => 0,
                        };
                        let n = imm & mask_count;
                        let r = if n == 0 {
                            s
                        } else {
                            ((s >> n) | (s << (bits - n))) & flags::mask(w)
                        };
                        self.write(insn, &ops[0], w, 0, r)?;
                    }
                    _ => {
                        // BZHI/BEXTR/SHLX/SHRX/SARX: (dest, ctrl/count, src).
                        let ctrl = self.read(insn, &ops[1], w, 1)?;
                        let s = self.read(insn, &ops[2], w, 2)? & flags::mask(w);
                        let r = match insn.op {
                            Opcode::Bzhi => {
                                let idx = ((ctrl & 0xff) as u32) & mask_count;
                                let m = if bits == 64 && idx == 63 {
                                    u64::MAX
                                } else {
                                    (1u64 << (idx + 1)) - 1
                                };
                                s & m & flags::mask(w)
                            }
                            Opcode::Bextr => {
                                let idx = ((ctrl & 0xff) as u32) & mask_count;
                                let len = (((ctrl >> 8) & 0xff) as u32) & mask_count;
                                let m = if len == 0 {
                                    0
                                } else if len >= 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << len) - 1
                                };
                                (s >> idx) & m & flags::mask(w)
                            }
                            Opcode::Shlx => {
                                let n = (ctrl as u32) & mask_count;
                                (s << n) & flags::mask(w)
                            }
                            Opcode::Shrx => {
                                let n = (ctrl as u32) & mask_count;
                                s >> n
                            }
                            _ => {
                                // SARX
                                let n = (ctrl as u32) & mask_count;
                                if w == 8 {
                                    ((s as i64) >> n) as u64
                                } else {
                                    ((s as u32 as i32) >> n) as u32 as u64 & flags::mask(w)
                                }
                            }
                        };
                        self.write(insn, &ops[0], w, 0, r)?;
                    }
                }
            }
            Opcode::Fmadd132
            | Opcode::Fmsub132
            | Opcode::Fnmadd132
            | Opcode::Fnmsub132
            | Opcode::Fmadd213
            | Opcode::Fmsub213
            | Opcode::Fnmadd213
            | Opcode::Fnmsub213
            | Opcode::Fmadd231
            | Opcode::Fmsub231
            | Opcode::Fnmadd231
            | Opcode::Fnmsub231 => {
                let scalar = insn.src_width != 0;
                let dbl = insn.vex_info().is_some_and(|v| v.w);
                let (form, neg_prod, neg_add): (u8, bool, bool) = match insn.op {
                    Opcode::Fmadd132 => (0, false, false),
                    Opcode::Fmsub132 => (0, false, true),
                    Opcode::Fnmadd132 => (0, true, false),
                    Opcode::Fnmsub132 => (0, true, true),
                    Opcode::Fmadd213 => (1, false, false),
                    Opcode::Fmsub213 => (1, false, true),
                    Opcode::Fnmadd213 => (1, true, false),
                    Opcode::Fnmsub213 => (1, true, true),
                    Opcode::Fmadd231 => (2, false, false),
                    Opcode::Fmsub231 => (2, false, true),
                    Opcode::Fnmadd231 => (2, true, false),
                    _ => (2, true, true),
                };
                let dst_old = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[2], 2)?;
                let compute = |d: u128, a: u128, b: u128| -> u128 {
                    let (m1, m2, add) = match form {
                        0 => (d, b, a),
                        1 => (a, d, b),
                        _ => (a, b, d),
                    };
                    if dbl {
                        let mut out = 0u128;
                        for i in 0..2u32 {
                            let x = f64::from_bits((m1 >> (i * 64)) as u64);
                            let y = f64::from_bits((m2 >> (i * 64)) as u64);
                            let c = f64::from_bits((add >> (i * 64)) as u64);
                            let p = if neg_prod { -(x * y) } else { x * y };
                            let v = if neg_add { p - c } else { p + c };
                            out |= u128::from(v.to_bits()) << (i * 64);
                        }
                        out
                    } else {
                        let mut out = 0u128;
                        for i in 0..4u32 {
                            let x = f32::from_bits(((m1 >> (i * 32)) & 0xffff_ffff) as u32);
                            let y = f32::from_bits(((m2 >> (i * 32)) & 0xffff_ffff) as u32);
                            let c = f32::from_bits(((add >> (i * 32)) & 0xffff_ffff) as u32);
                            let p = if neg_prod { -(x * y) } else { x * y };
                            let v = if neg_add { p - c } else { p + c };
                            out |= u128::from(v.to_bits()) << (i * 32);
                        }
                        out
                    }
                };
                if scalar {
                    let (m1, m2, add) = match form {
                        0 => (dst_old, b, a),
                        1 => (a, dst_old, b),
                        _ => (a, b, dst_old),
                    };
                    let v: u128 = if dbl {
                        let x = f64::from_bits(m1 as u64);
                        let y = f64::from_bits(m2 as u64);
                        let c = f64::from_bits(add as u64);
                        let p = if neg_prod { -(x * y) } else { x * y };
                        let r = if neg_add { p - c } else { p + c };
                        (dst_old & !0xffff_ffff_ffff_ffffu128) | u128::from(r.to_bits())
                    } else {
                        let x = f32::from_bits(m1 as u32);
                        let y = f32::from_bits(m2 as u32);
                        let c = f32::from_bits(add as u32);
                        let p = if neg_prod { -(x * y) } else { x * y };
                        let r = if neg_add { p - c } else { p + c };
                        (dst_old & !0xffff_ffffu128) | u128::from(r.to_bits())
                    };
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, v)?;
                } else {
                    let result = compute(dst_old, a, b);
                    if insn.width == 32 {
                        let dvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[0])?;
                        let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                        let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                        let dh = u128::from_le_bytes(dvec[16..].try_into().expect("32-byte vec"));
                        let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                        let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                        let out_hi = compute(dh, ah, bh);
                        let mut bytes = [0u8; 32];
                        bytes[..16].copy_from_slice(&result.to_le_bytes());
                        bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                        write_vec_operand(
                            &mut self.regs,
                            &mut self.mem,
                            insn,
                            &ops[0],
                            &bytes,
                            32,
                        )?;
                    } else {
                        write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                    }
                }
            }
            Opcode::Vpermps | Opcode::Vpermpd => {
                let idx = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                let mut out = [0u8; 32];
                if insn.op == Opcode::Vpermps {
                    let lanes = usize::from(insn.width) / 4;
                    for i in 0..lanes {
                        let sel = (u32::from_le_bytes(
                            idx[i * 4..i * 4 + 4].try_into().expect("idx lane"),
                        ) & 7) as usize;
                        out[i * 4..i * 4 + 4].copy_from_slice(&src[sel * 4..sel * 4 + 4]);
                    }
                } else {
                    let lanes = usize::from(insn.width) / 8;
                    for i in 0..lanes {
                        let sel = (u64::from_le_bytes(
                            idx[i * 8..i * 8 + 8].try_into().expect("idx lane"),
                        ) & 3) as usize;
                        out[i * 8..i * 8 + 8].copy_from_slice(&src[sel * 8..sel * 8 + 8]);
                    }
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vpermq | Opcode::VpermpdImm => {
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let mut out = [0u8; 32];
                let lanes = usize::from(insn.width) / 8;
                for i in 0..lanes {
                    let sel = ((imm >> (i * 2)) & 3) as usize;
                    out[i * 8..i * 8 + 8].copy_from_slice(&src[sel * 8..sel * 8 + 8]);
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vpermilps | Opcode::Vpermilpd => {
                // Variable-index permute: dst lanes select from src1
                // (ops[1]) by indices in ops[2], within each 128-bit lane.
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let idx = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                let mut out = [0u8; 32];
                if insn.op == Opcode::Vpermilps {
                    for lane in 0..usize::from(insn.width) / 16 {
                        for i in 0..4 {
                            let at = lane * 16 + i * 4;
                            let sel = (u32::from_le_bytes(idx[at..at + 4].try_into().expect("idx"))
                                & 3) as usize;
                            out[at..at + 4].copy_from_slice(
                                &src[lane * 16 + sel * 4..lane * 16 + sel * 4 + 4],
                            );
                        }
                    }
                } else {
                    for lane in 0..usize::from(insn.width) / 16 {
                        for i in 0..2 {
                            let at = lane * 16 + i * 8;
                            let sel = (u64::from_le_bytes(idx[at..at + 8].try_into().expect("idx"))
                                & 1) as usize;
                            out[at..at + 8].copy_from_slice(
                                &src[lane * 16 + sel * 8..lane * 16 + sel * 8 + 8],
                            );
                        }
                    }
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::VpermilpsImm | Opcode::VpermilpdImm => {
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let mut out = [0u8; 32];
                if insn.op == Opcode::VpermilpsImm {
                    for lane in 0..usize::from(insn.width) / 16 {
                        for i in 0..4 {
                            let at = lane * 16 + i * 4;
                            let sel = ((imm >> (i * 2)) & 3) as usize;
                            out[at..at + 4].copy_from_slice(
                                &src[lane * 16 + sel * 4..lane * 16 + sel * 4 + 4],
                            );
                        }
                    }
                } else {
                    for lane in 0..usize::from(insn.width) / 16 {
                        for i in 0..2 {
                            let at = lane * 16 + i * 8;
                            let sel = ((imm >> (lane * 2 + i)) & 1) as usize;
                            out[at..at + 8].copy_from_slice(
                                &src[lane * 16 + sel * 8..lane * 16 + sel * 8 + 8],
                            );
                        }
                    }
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vpternlogd => {
                // Bitwise ternary logic: dst = imm[(dst<<2)|(vvvv<<1)|src].
                let imm = match ops.get(3) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let calc = |d: u128, a: u128, b: u128| -> u128 {
                    let mut out = 0u128;
                    for i in 0..128u32 {
                        let idx = (((d >> i) & 1) << 2) | (((a >> i) & 1) << 1) | ((b >> i) & 1);
                        if (imm >> idx) & 1 == 1 {
                            out |= 1u128 << i;
                        }
                    }
                    out
                };
                if insn.width == 32 {
                    let dvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[0])?;
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                    let mut out = [0u8; 32];
                    for lane in 0..2 {
                        let d = u128::from_le_bytes(
                            dvec[lane * 16..lane * 16 + 16]
                                .try_into()
                                .expect("32-byte vec"),
                        );
                        let a = u128::from_le_bytes(
                            avec[lane * 16..lane * 16 + 16]
                                .try_into()
                                .expect("32-byte vec"),
                        );
                        let b = u128::from_le_bytes(
                            bvec[lane * 16..lane * 16 + 16]
                                .try_into()
                                .expect("32-byte vec"),
                        );
                        out[lane * 16..lane * 16 + 16]
                            .copy_from_slice(&calc(d, a, b).to_le_bytes());
                    }
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
                } else {
                    let d = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[2], 2)?;
                    write_xmm_operand(
                        &mut self.regs,
                        &mut self.mem,
                        insn,
                        &ops[0],
                        0,
                        calc(d, a, b),
                    )?;
                }
            }
            Opcode::Vshufx => {
                // VSHUFF32X4/VSHUF*64X2: dst lanes from src lanes by imm.
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v as usize,
                    _ => 0,
                };
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let mut out = [0u8; 32];
                let lane = |i: usize| -> &[u8] {
                    if i * 16 < src.len() {
                        &src[i * 16..i * 16 + 16]
                    } else {
                        &[0u8; 16]
                    }
                };
                out[..16].copy_from_slice(lane(imm & 3));
                if insn.width == 32 {
                    out[16..].copy_from_slice(lane((imm >> 2) & 3));
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vpsrlv | Opcode::Vpsllv => {
                // Variable-count packed shifts; W selects D/Q lanes.
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let cnt = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                let left = insn.op == Opcode::Vpsllv;
                let qw = insn.vex_info().is_some_and(|v| v.w);
                let mut out = [0u8; 32];
                if qw {
                    for i in 0..usize::from(insn.width) / 8 {
                        let v =
                            u64::from_le_bytes(src[i * 8..i * 8 + 8].try_into().expect("qword"));
                        let n =
                            (u64::from_le_bytes(cnt[i * 8..i * 8 + 8].try_into().expect("count"))
                                & 63) as u32;
                        let r = if left { v << n } else { v >> n };
                        out[i * 8..i * 8 + 8].copy_from_slice(&r.to_le_bytes());
                    }
                } else {
                    for i in 0..usize::from(insn.width) / 4 {
                        let v =
                            u32::from_le_bytes(src[i * 4..i * 4 + 4].try_into().expect("dword"));
                        let n =
                            (u32::from_le_bytes(cnt[i * 4..i * 4 + 4].try_into().expect("count"))
                                & 31) as u32;
                        let r = if left { v << n } else { v >> n };
                        out[i * 4..i * 4 + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::VmaskmovLoad => {
                // VMASKMOVPS/PD load: dst = mask_sign ? mem : 0 per dword.
                let mask = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                let mut out = [0u8; 32];
                for i in 0..usize::from(insn.width) / 4 {
                    let m = u32::from_le_bytes(mask[i * 4..i * 4 + 4].try_into().expect("mask"));
                    if m & 0x8000_0000 != 0 {
                        out[i * 4..i * 4 + 4].copy_from_slice(&src[i * 4..i * 4 + 4]);
                    }
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::VmaskmovStore => {
                // VMASKMOVPS/PD store: mem = mask_sign ? src : old mem.
                let mask = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let srcb = read_vec_operand(&self.regs, &self.mem, insn, &ops[0])?;
                let m = match &ops[2] {
                    Operand::Mem(m) => m,
                    _ => return Err(NexError::Unsupported("maskmov store destination")),
                };
                let ea = effective_address(&self.regs, m, insn)?;
                let mut cur = [0u8; 32];
                self.mem.read(ea, &mut cur[..usize::from(w)])?;
                for i in 0..usize::from(insn.width) / 4 {
                    let mv = u32::from_le_bytes(mask[i * 4..i * 4 + 4].try_into().expect("mask"));
                    if mv & 0x8000_0000 != 0 {
                        cur[i * 4..i * 4 + 4].copy_from_slice(&srcb[i * 4..i * 4 + 4]);
                    }
                }
                self.mem.write(ea, &cur[..usize::from(w)])?;
            }
            Opcode::VbroadcastI32x4 | Opcode::VbroadcastI64x2 => {
                let src = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let mut out = [0u8; 32];
                for chunk in out[..usize::from(w)].chunks_mut(16) {
                    chunk.copy_from_slice(&src[..16]);
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::VbroadcastSs
            | Opcode::VbroadcastSd
            | Opcode::VbroadcastF128
            | Opcode::VpbroadcastB
            | Opcode::VpbroadcastW
            | Opcode::VpbroadcastD
            | Opcode::VpbroadcastQ => {
                let v = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let chunk: usize = match insn.op {
                    Opcode::VpbroadcastB => 1,
                    Opcode::VpbroadcastW => 2,
                    Opcode::VbroadcastSs | Opcode::VpbroadcastD => 4,
                    Opcode::VbroadcastSd | Opcode::VpbroadcastQ => 8,
                    _ => 16,
                };
                let total = usize::from(insn.width);
                let mut out = [0u8; 32];
                for i in 0..total {
                    out[i] = v[i % chunk];
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vperm2i128 | Opcode::Vperm2f128 => {
                let imm = match ops.get(3) {
                    Some(Operand::Imm(v)) => *v as u32,
                    _ => 0,
                };
                let a = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let b = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                let halves: [[u8; 16]; 4] = [
                    a[..16].try_into().expect("vec half"),
                    a[16..].try_into().expect("vec half"),
                    b[..16].try_into().expect("vec half"),
                    b[16..].try_into().expect("vec half"),
                ];
                let mut out = [0u8; 32];
                if imm & 0x08 == 0 {
                    out[..16].copy_from_slice(&halves[(imm & 3) as usize]);
                }
                if imm & 0x80 == 0 {
                    out[16..].copy_from_slice(&halves[((imm >> 4) & 3) as usize]);
                }
                write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &out, w)?;
            }
            Opcode::Vucomisd | Opcode::Vcomisd => {
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let x = f64::from_bits(a as u64);
                let y = f64::from_bits(b as u64);
                let unordered = x.is_nan() || y.is_nan();
                self.regs.set_flag(FLAG_ZF, unordered || x == y);
                if unordered {
                    self.regs.set_flag(FLAG_PF, true);
                }
                self.regs.set_flag(FLAG_CF, unordered || x < y);
                self.regs.set_flag(FLAG_OF, false);
                self.regs.set_flag(FLAG_AF, false);
                self.regs.set_flag(FLAG_SF, false);
            }
            Opcode::Movmskps | Opcode::Movmskpd => {
                let lane_bytes: usize = if insn.op == Opcode::Movmskps { 4 } else { 8 };
                let lanes: u32 = if insn.vex_info().is_some_and(|v| v.l) {
                    (32 / lane_bytes) as u32
                } else {
                    (16 / lane_bytes) as u32
                };
                let vec = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                let mut mask: u64 = 0;
                for i in 0..lanes {
                    let byte = vec[(i as usize) * lane_bytes + lane_bytes - 1];
                    if byte & 0x80 != 0 {
                        mask |= 1 << i;
                    }
                }
                self.write(insn, &ops[0], w, 0, mask)?;
            }
            Opcode::Pextrw => {
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let lane = (src >> ((imm & 7) * 16)) & 0xffff;
                self.write(insn, &ops[0], w, 0, lane as u64)?;
            }
            Opcode::Pinsrw => {
                let (di, si, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[di], di)?;
                let word = self.read(insn, &ops[si], 2, si)? & 0xffff;
                let shift = (imm & 7) * 16;
                let result = (dst & !(0xffffu128 << shift)) | (u128::from(word) << shift);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::PextrwImm => {
                // VPEXTRW r/m16, xmm, imm8 (store form).
                let imm = match ops.get(2) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let lane = (src >> ((imm & 7) * 16)) & 0xffff;
                self.write(insn, &ops[0], 2, 0, lane as u64)?;
            }
            Opcode::Movsldup | Opcode::Movshdup => {
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let calc = |src: u128| -> u128 {
                    let lane = |i: u32| -> u128 { (src >> (i * 32)) & 0xffff_ffff };
                    let (s0, s2) = if insn.op == Opcode::Movsldup {
                        (lane(0), lane(2))
                    } else {
                        (lane(1), lane(3))
                    };
                    s0 | (s0 << 32) | (s2 << 64) | (s2 << 96)
                };
                let result = calc(src);
                if insn.width == 32 {
                    let vec = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                    let src_hi = u128::from_le_bytes(vec[16..].try_into().expect("32-byte vec"));
                    let out_hi = calc(src_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Movddup => {
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let lo = src & 0xffff_ffff_ffff_ffff;
                if insn.width == 32 {
                    let mut bytes = [0u8; 32];
                    for i in 0..4 {
                        bytes[i * 8..i * 8 + 8].copy_from_slice(&lo.to_le_bytes());
                    }
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    let result = lo | (lo << 64);
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Addsubps
            | Opcode::Addsubpd
            | Opcode::Haddps
            | Opcode::Haddpd
            | Opcode::Hsubps
            | Opcode::Hsubpd => {
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let d = |v: u128, i: u32| f64::from_bits((v >> (i * 64)) as u64);
                let s = |v: u128, i: u32| f32::from_bits(((v >> (i * 32)) & 0xffff_ffff) as u32);
                let packd = |lo: f64, hi: f64| -> u128 {
                    u128::from(lo.to_bits()) | (u128::from(hi.to_bits()) << 64)
                };
                let packs = |v0: f32, v1: f32, v2: f32, v3: f32| -> u128 {
                    u128::from(v0.to_bits())
                        | (u128::from(v1.to_bits()) << 32)
                        | (u128::from(v2.to_bits()) << 64)
                        | (u128::from(v3.to_bits()) << 96)
                };
                let compute = |a: u128, b: u128| -> u128 {
                    match insn.op {
                        Opcode::Addsubpd => packd(d(a, 0) - d(b, 0), d(a, 1) + d(b, 1)),
                        Opcode::Haddpd => packd(d(a, 0) + d(a, 1), d(b, 0) + d(b, 1)),
                        Opcode::Hsubpd => packd(d(a, 0) - d(a, 1), d(b, 0) - d(b, 1)),
                        Opcode::Addsubps => packs(
                            s(a, 0) - s(b, 0),
                            s(a, 1) + s(b, 1),
                            s(a, 2) - s(b, 2),
                            s(a, 3) + s(b, 3),
                        ),
                        Opcode::Haddps => packs(
                            s(a, 0) + s(a, 1),
                            s(a, 2) + s(a, 3),
                            s(b, 0) + s(b, 1),
                            s(b, 2) + s(b, 3),
                        ),
                        _ => packs(
                            s(a, 0) - s(a, 1),
                            s(a, 2) - s(a, 3),
                            s(b, 0) - s(b, 1),
                            s(b, 2) - s(b, 3),
                        ),
                    }
                };
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a = u128::from_le_bytes(avec[..16].try_into().expect("32-byte vec"));
                    let b = u128::from_le_bytes(bvec[..16].try_into().expect("32-byte vec"));
                    let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&compute(a, b).to_le_bytes());
                    bytes[16..].copy_from_slice(&compute(ah, bh).to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                    write_xmm_operand(
                        &mut self.regs,
                        &mut self.mem,
                        insn,
                        &ops[0],
                        0,
                        compute(a, b),
                    )?;
                }
            }
            Opcode::Pshufw | Opcode::Pshufhw | Opcode::Pshuflw => {
                let (si, ii) = if insn.vex_info().is_some() {
                    (2, 3)
                } else {
                    (1, 2)
                };
                let imm = match ops.get(ii) {
                    Some(Operand::Imm(v)) => *v,
                    _ => 0,
                };
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[si], si)?;
                let shuf = |base: u32| -> u128 {
                    let mut out = 0u128;
                    for i in 0..4u32 {
                        let sel = ((imm >> (i * 2)) & 3) as u32;
                        out |= (((src >> (base + sel * 16)) & 0xffff) << (i * 16));
                    }
                    out
                };
                let result = match insn.op {
                    Opcode::Pshufw => shuf(0),
                    Opcode::Pshuflw => shuf(0) | (src & (!0u128 << 64)),
                    _ => shuf(64) | (src & (!0u128 << 64)),
                };
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Movdq2q | Opcode::Movq2dq | Opcode::MovqMm => {
                let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let lo = src & 0xffff_ffff_ffff_ffff;
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, lo)?;
            }
            Opcode::Psrlw
            | Opcode::Psraw
            | Opcode::Psllw
            | Opcode::Psrld
            | Opcode::Psrad
            | Opcode::Pslld
            | Opcode::Psrlq
            | Opcode::Psllq
            | Opcode::Psrldq
            | Opcode::Pslldq => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("packed shift operand count"));
                }
                // VEX forms: a = vvvv (ops[1]), count at ops[2]; legacy
                // imm forms keep dest at ops[0] and count at ops[1].
                let is_vex = insn.vex_info().is_some();
                let (ai, ci) = if is_vex { (1, 2) } else { (0, 1) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let count = match &ops[ci] {
                    Operand::Imm(v) => *v,
                    other => read_xmm_operand(&self.regs, &self.mem, insn, other, ci)? as u64,
                };
                let compute = |a: u128| -> u128 {
                    match insn.op {
                        Opcode::Psrlw => packed_shift(a, 16, 1, count),
                        Opcode::Psraw => packed_shift(a, 16, 2, count),
                        Opcode::Psllw => packed_shift(a, 16, 0, count),
                        Opcode::Psrld => packed_shift(a, 32, 1, count),
                        Opcode::Psrad => packed_shift(a, 32, 2, count),
                        Opcode::Pslld => packed_shift(a, 32, 0, count),
                        Opcode::Psrlq => packed_shift(a, 64, 1, count),
                        Opcode::Psllq => packed_shift(a, 64, 0, count),
                        Opcode::Psrldq => packed_byte_shift(a, true, count),
                        _ => packed_byte_shift(a, false, count),
                    }
                };
                let result = compute(a);
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Unpcklps
            | Opcode::Unpckhps
            | Opcode::Unpcklpd
            | Opcode::Unpckhpd
            | Opcode::MovlpsLoad
            | Opcode::MovlpsStore
            | Opcode::Movhlps
            | Opcode::MovhpsLoad
            | Opcode::MovhpsStore
            | Opcode::Movlhps
            | Opcode::Shufps
            | Opcode::Shufpd => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("float shuffle operand count"));
                }
                let lane = |v: u128, i: u32| -> u32 { ((v >> (i * 32)) & 0xffff_ffff) as u32 };
                // VEX three-operand forms (UNPCK*/SHUF*) shift a/b/imm up
                // by one slot; the MOVLPS/MOVHPS sub-arms below remain
                // legacy-only (no VEX forms are decoded to them).
                let is_vex = insn.vex_info().is_some();
                let (ai, bi, ii) = if is_vex { (1, 2, 3) } else { (0, 1, 2) };
                match insn.op {
                    Opcode::Unpcklps | Opcode::Unpckhps => {
                        let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                        let base = if insn.op == Opcode::Unpcklps { 0 } else { 2 };
                        let calc = |a: u128, b: u128| -> u128 {
                            u128::from(lane(a, base))
                                | (u128::from(lane(b, base)) << 32)
                                | (u128::from(lane(a, base + 1)) << 64)
                                | (u128::from(lane(b, base + 1)) << 96)
                        };
                        let result = calc(a, b);
                        if is_vex && insn.width == 32 {
                            let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                            let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                            let a_hi =
                                u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                            let b_hi =
                                u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                            let out_hi = calc(a_hi, b_hi);
                            let mut bytes = [0u8; 32];
                            bytes[..16].copy_from_slice(&result.to_le_bytes());
                            bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                            write_vec_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                &bytes,
                                32,
                            )?;
                        } else {
                            write_xmm_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                0,
                                result,
                            )?;
                        }
                    }
                    Opcode::Unpcklpd | Opcode::Unpckhpd => {
                        let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                        let lane = if insn.op == Opcode::Unpcklpd {
                            0u32
                        } else {
                            1u32
                        };
                        let calc = |a: u128, b: u128| -> u128 {
                            let qa = (a >> (lane * 64)) & 0xffff_ffff_ffff_ffffu128;
                            let qb = (b >> (lane * 64)) & 0xffff_ffff_ffff_ffffu128;
                            qa | (qb << 64)
                        };
                        let result = calc(a, b);
                        if is_vex && insn.width == 32 {
                            let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                            let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                            let a_hi =
                                u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                            let b_hi =
                                u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                            let mut bytes = [0u8; 32];
                            bytes[..16].copy_from_slice(&result.to_le_bytes());
                            bytes[16..].copy_from_slice(&calc(a_hi, b_hi).to_le_bytes());
                            write_vec_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                &bytes,
                                32,
                            )?;
                        } else {
                            write_xmm_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                0,
                                result,
                            )?;
                        }
                    }
                    Opcode::Shufps => {
                        if ops.len() < 3 {
                            return Err(NexError::Unsupported("shufps operand count"));
                        }
                        let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                        let imm = match ops[ii] {
                            Operand::Imm(v) => v,
                            _ => 0,
                        };
                        let sel = |shift: u32| -> u32 { ((imm >> shift) & 3) as u32 };
                        // SHUFPS: dst = [a[i0], b[i1], a[i2], b[i3]].
                        let calc = |a: u128, b: u128| -> u128 {
                            u128::from(lane(a, sel(0)))
                                | (u128::from(lane(b, sel(2))) << 32)
                                | (u128::from(lane(a, sel(4))) << 64)
                                | (u128::from(lane(b, sel(6))) << 96)
                        };
                        let result = calc(a, b);
                        if is_vex && insn.width == 32 {
                            let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                            let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                            let a_hi =
                                u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                            let b_hi =
                                u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                            let out_hi = calc(a_hi, b_hi);
                            let mut bytes = [0u8; 32];
                            bytes[..16].copy_from_slice(&result.to_le_bytes());
                            bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                            write_vec_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                &bytes,
                                32,
                            )?;
                        } else {
                            write_xmm_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                0,
                                result,
                            )?;
                        }
                    }
                    Opcode::Shufpd => {
                        if ops.len() < 3 {
                            return Err(NexError::Unsupported("shufpd operand count"));
                        }
                        let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                        let imm = match ops[ii] {
                            Operand::Imm(v) => v,
                            _ => 0,
                        };
                        // SHUFPD: dst64[0] = a[imm&1], dst64[1] = b[(imm>>1)&1]
                        // (64-bit lanes). imm=1 therefore swaps the halves
                        // when both sources are the same register.
                        let calc = |a: u128, b: u128| -> u128 {
                            let lo =
                                (if imm & 1 != 0 { a >> 64 } else { a }) & 0xffff_ffff_ffff_ffff;
                            let hi =
                                (if imm & 2 != 0 { b >> 64 } else { b }) & 0xffff_ffff_ffff_ffff;
                            lo | (hi << 64)
                        };
                        let result = calc(a, b);
                        if is_vex && insn.width == 32 {
                            let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                            let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                            let a_hi =
                                u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                            let b_hi =
                                u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                            let out_hi = calc(a_hi, b_hi);
                            let mut bytes = [0u8; 32];
                            bytes[..16].copy_from_slice(&result.to_le_bytes());
                            bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                            write_vec_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                &bytes,
                                32,
                            )?;
                        } else {
                            write_xmm_operand(
                                &mut self.regs,
                                &mut self.mem,
                                insn,
                                &ops[0],
                                0,
                                result,
                            )?;
                        }
                    }
                    Opcode::MovlpsLoad => {
                        let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let mut bytes = [0u8; 8];
                        let m = match &ops[bi] {
                            Operand::Mem(m) => m,
                            _ => return Err(NexError::Unsupported("movlps load source")),
                        };
                        self.mem
                            .read(effective_address(&self.regs, m, insn)?, &mut bytes)?;
                        let result = (dst & !0xffff_ffff_ffff_ffffu128)
                            | u128::from(u64::from_le_bytes(bytes));
                        write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                    }
                    Opcode::MovhpsLoad => {
                        let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let mut bytes = [0u8; 8];
                        let m = match &ops[bi] {
                            Operand::Mem(m) => m,
                            _ => return Err(NexError::Unsupported("movhps load source")),
                        };
                        self.mem
                            .read(effective_address(&self.regs, m, insn)?, &mut bytes)?;
                        let result = (dst & 0xffff_ffff_ffff_ffffu128)
                            | (u128::from(u64::from_le_bytes(bytes)) << 64);
                        write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                    }
                    Opcode::Movhlps => {
                        let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                        // DEST[31:0] = SRC[63:32]; rest unchanged.
                        let result = (dst & !0xffff_ffffu128) | ((src >> 32) & 0xffff_ffffu128);
                        write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                    }
                    Opcode::Movlhps => {
                        let dst = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                        let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                        // DEST[127:64] = SRC[63:0]; rest unchanged.
                        let result = (dst & 0xffff_ffff_ffff_ffffu128)
                            | ((src & 0xffff_ffff_ffff_ffffu128) << 64);
                        write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                    }
                    Opcode::MovlpsStore | Opcode::MovhpsStore => {
                        let src = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                        let value = if insn.op == Opcode::MovlpsStore {
                            (src & 0xffff_ffff_ffff_ffffu128) as u64
                        } else {
                            (src >> 64) as u64
                        };
                        match &ops[0] {
                            Operand::Mem(m) => {
                                self.mem.write(
                                    effective_address(&self.regs, m, insn)?,
                                    &value.to_le_bytes(),
                                )?;
                            }
                            Operand::Xmm(idx) => {
                                let cur = self.regs.xmm(*idx);
                                let merged = if insn.op == Opcode::MovlpsStore {
                                    (cur & !0xffff_ffff_ffff_ffffu128) | u128::from(value)
                                } else {
                                    (cur & 0xffff_ffff_ffff_ffffu128) | (u128::from(value) << 64)
                                };
                                self.regs.set_xmm(*idx, merged);
                            }
                            _ => return Err(NexError::Unsupported("movlps/hps store destination")),
                        }
                    }
                    _ => unreachable!("matched float move arm"),
                }
            }
            Opcode::Sqrtps
            | Opcode::Sqrtpd
            | Opcode::Rsqrtps
            | Opcode::Rcpps
            | Opcode::Andps
            | Opcode::Andnps
            | Opcode::Andpd
            | Opcode::Andnpd
            | Opcode::Orps
            | Opcode::Orpd
            | Opcode::Addps
            | Opcode::Addpd
            | Opcode::Subps
            | Opcode::Subpd
            | Opcode::Mulps
            | Opcode::Mulpd
            | Opcode::Divps
            | Opcode::Divpd
            | Opcode::Minps
            | Opcode::Minpd
            | Opcode::Maxps
            | Opcode::Maxpd
            | Opcode::Cvtps2pd
            | Opcode::Cvtpd2ps
            | Opcode::Cvtdq2ps
            | Opcode::Cvtps2dq
            | Opcode::Cvttps2dq
            | Opcode::Cvtpd2dq
            | Opcode::Cvttpd2dq
            | Opcode::Cvtdq2pd => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("packed FP operand count"));
                }
                let is_vex = insn.vex_info().is_some();
                let (ai, bi) = if is_vex { (1, 2) } else { (0, 1) };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let f32_lane =
                    |v: u128, i: u32| f32::from_bits(((v >> (i * 32)) & 0xffff_ffff) as u32);
                let f64_lane = |v: u128, i: u32| {
                    f64::from_bits(((v >> (i * 64)) & 0xffff_ffff_ffff_ffff) as u64)
                };
                let compute = |a: u128, b: u128| -> u128 {
                    match insn.op {
                        Opcode::Andps | Opcode::Andpd => a & b,
                        Opcode::Andnps | Opcode::Andnpd => !a & b,
                        Opcode::Orps | Opcode::Orpd => a | b,
                        Opcode::Cvtps2pd => {
                            let d0 = f64::from(f32_lane(b, 0));
                            let d1 = f64::from(f32_lane(b, 1));
                            (d0.to_bits() as u128) | ((d1.to_bits() as u128) << 64)
                        }
                        Opcode::Cvtpd2ps => {
                            let s0 = f64_lane(b, 0) as f32;
                            let s1 = f64_lane(b, 1) as f32;
                            u128::from(s0.to_bits()) | (u128::from(s1.to_bits()) << 32)
                        }
                        Opcode::Cvtdq2ps => {
                            let mut out = 0u128;
                            for i in 0..4u32 {
                                let v = ((b >> (i * 32)) & 0xffff_ffff) as u32 as i32 as f32;
                                out |= u128::from(v.to_bits()) << (i * 32);
                            }
                            out
                        }
                        Opcode::Cvtps2dq => {
                            let mut out = 0u128;
                            for i in 0..4u32 {
                                let x = f32_lane(b, i);
                                let r = x.round_ties_even();
                                let v = if x.is_nan() || r > i32::MAX as f32 || r < i32::MIN as f32
                                {
                                    i32::MIN
                                } else {
                                    r as i32
                                };
                                out |= u128::from(v as u32) << (i * 32);
                            }
                            out
                        }
                        Opcode::Cvttps2dq => {
                            let mut out = 0u128;
                            for i in 0..4u32 {
                                let x = f32_lane(b, i);
                                let r = x.trunc();
                                let v = if x.is_nan() || r > i32::MAX as f32 || r < i32::MIN as f32
                                {
                                    i32::MIN
                                } else {
                                    r as i32
                                };
                                out |= u128::from(v as u32) << (i * 32);
                            }
                            out
                        }
                        Opcode::Cvtpd2dq | Opcode::Cvttpd2dq => {
                            let mut out = 0u128;
                            for i in 0..2u32 {
                                let x = f64_lane(b, i);
                                let r = if insn.op == Opcode::Cvttpd2dq {
                                    x.trunc()
                                } else {
                                    x.round_ties_even()
                                };
                                let v =
                                    if !x.is_finite() || r > i32::MAX as f64 || r < i32::MIN as f64
                                    {
                                        i32::MIN
                                    } else {
                                        r as i32
                                    };
                                out |= u128::from(v as u32) << (i * 32);
                            }
                            out
                        }
                        Opcode::Cvtdq2pd => {
                            let mut out = 0u128;
                            for i in 0..2u32 {
                                let v = ((b >> (i * 32)) & 0xffff_ffff) as u32 as i32 as f64;
                                out |= (v.to_bits() as u128) << (i * 64);
                            }
                            out
                        }
                        Opcode::Sqrtpd
                        | Opcode::Addpd
                        | Opcode::Subpd
                        | Opcode::Mulpd
                        | Opcode::Divpd
                        | Opcode::Minpd
                        | Opcode::Maxpd => {
                            let mut out = 0u128;
                            for i in 0..2u32 {
                                let x = f64_lane(a, i);
                                let y = f64_lane(b, i);
                                let v = match insn.op {
                                    Opcode::Sqrtpd => y.sqrt(),
                                    Opcode::Addpd => x + y,
                                    Opcode::Subpd => x - y,
                                    Opcode::Mulpd => x * y,
                                    Opcode::Divpd => x / y,
                                    Opcode::Minpd => {
                                        if x.is_nan() || y.is_nan() {
                                            y
                                        } else {
                                            x.min(y)
                                        }
                                    }
                                    _ => {
                                        if x.is_nan() || y.is_nan() {
                                            y
                                        } else {
                                            x.max(y)
                                        }
                                    }
                                };
                                out |= (v.to_bits() as u128) << (i * 64);
                            }
                            out
                        }
                        _ => {
                            // Packed single-precision forms.
                            let mut out = 0u128;
                            for i in 0..4u32 {
                                let x = f32_lane(a, i);
                                let y = f32_lane(b, i);
                                let v = match insn.op {
                                    Opcode::Sqrtps => y.sqrt(),
                                    Opcode::Rsqrtps => 1.0 / y.sqrt(),
                                    Opcode::Rcpps => 1.0 / y,
                                    Opcode::Addps => x + y,
                                    Opcode::Subps => x - y,
                                    Opcode::Mulps => x * y,
                                    Opcode::Divps => x / y,
                                    Opcode::Minps => {
                                        if x.is_nan() || y.is_nan() {
                                            y
                                        } else {
                                            x.min(y)
                                        }
                                    }
                                    _ => {
                                        if x.is_nan() || y.is_nan() {
                                            y
                                        } else {
                                            x.max(y)
                                        }
                                    }
                                };
                                out |= u128::from(v.to_bits()) << (i * 32);
                            }
                            out
                        }
                    }
                };
                let result = compute(a, b);
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&result.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
                }
            }
            Opcode::Cmpps | Opcode::Cmppd | Opcode::Cmpss | Opcode::Cmpsd => {
                if ops.len() < 3 {
                    return Err(NexError::Unsupported("cmpps operand count"));
                }
                let (ai, bi, ii) = if insn.vex_info().is_some() {
                    (1, 2, 3)
                } else {
                    (0, 1, 2)
                };
                let pred = match ops[ii] {
                    Operand::Imm(v) => v & 7,
                    _ => 0,
                };
                let eval32 = |x: f32, y: f32| -> bool {
                    match pred {
                        0 => x == y,
                        1 => x < y,
                        2 => x <= y,
                        3 => x.is_nan() || y.is_nan(),
                        4 => x != y,
                        5 => !(x < y),
                        6 => !(x <= y),
                        _ => !(x.is_nan() || y.is_nan()),
                    }
                };
                let eval64 = |x: f64, y: f64| -> bool {
                    match pred {
                        0 => x == y,
                        1 => x < y,
                        2 => x <= y,
                        3 => x.is_nan() || y.is_nan(),
                        4 => x != y,
                        5 => !(x < y),
                        6 => !(x <= y),
                        _ => !(x.is_nan() || y.is_nan()),
                    }
                };
                let lane32 =
                    |v: u128, i: u32| f32::from_bits(((v >> (i * 32)) & 0xffff_ffff) as u32);
                let lane64 = |v: u128, i: u32| {
                    f64::from_bits(((v >> (i * 64)) & 0xffff_ffff_ffff_ffff) as u64)
                };
                let compute = |a: u128, b: u128| -> u128 {
                    match insn.op {
                        Opcode::Cmpps => {
                            let mut out = 0u128;
                            for i in 0..4u32 {
                                if eval32(lane32(a, i), lane32(b, i)) {
                                    out |= 0xffff_ffffu128 << (i * 32);
                                }
                            }
                            out
                        }
                        Opcode::Cmppd => {
                            let mut out = 0u128;
                            for i in 0..2u32 {
                                if eval64(lane64(a, i), lane64(b, i)) {
                                    out |= 0xffff_ffff_ffff_ffffu128 << (i * 64);
                                }
                            }
                            out
                        }
                        Opcode::Cmpss => {
                            let low = if eval32(lane32(a, 0), lane32(b, 0)) {
                                0xffff_ffffu128
                            } else {
                                0
                            };
                            (a & !0xffff_ffffu128) | low
                        }
                        _ => {
                            // CMPSD scalar: low 64 = mask, upper 64
                            // preserved from dest operand (mirror of
                            // CMPSS above; mask was inverted here).
                            let low = if eval64(lane64(a, 0), lane64(b, 0)) {
                                0xffff_ffff_ffff_ffffu128
                            } else {
                                0
                            };
                            (a & !0xffff_ffff_ffff_ffffu128) | low
                        }
                    }
                };
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a = u128::from_le_bytes(avec[..16].try_into().expect("32-byte vec"));
                    let b = u128::from_le_bytes(bvec[..16].try_into().expect("32-byte vec"));
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&compute(a, b).to_le_bytes());
                    if matches!(insn.op, Opcode::Cmpps | Opcode::Cmppd) {
                        let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                        let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                        bytes[16..].copy_from_slice(&compute(ah, bh).to_le_bytes());
                    }
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                    write_xmm_operand(
                        &mut self.regs,
                        &mut self.mem,
                        insn,
                        &ops[0],
                        0,
                        compute(a, b),
                    )?;
                }
            }
            Opcode::Pcmpeqb | Opcode::Pcmpeqw | Opcode::Pcmpeqd | Opcode::Pcmpeqq => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("pcmpeq operand count"));
                }
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let lane_bytes = match insn.op {
                    Opcode::Pcmpeqb => 1,
                    Opcode::Pcmpeqw => 2,
                    Opcode::Pcmpeqq => 8,
                    _ => 4,
                };
                let result = pcmpeq_u128(a, b, lane_bytes);
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Pcmpgtq
            | Opcode::Pmuldq
            | Opcode::Packusdw
            | Opcode::Pmulld
            | Opcode::Pabsb
            | Opcode::Pabsw
            | Opcode::Pabsd
            | Opcode::Pminsb
            | Opcode::Pminsd
            | Opcode::Pminuw
            | Opcode::Pminud
            | Opcode::Pmaxsb
            | Opcode::Pmaxsd
            | Opcode::Pmaxuw
            | Opcode::Pmaxud => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("sse41 packed operand count"));
                }
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let lane = |v: u128, i: u32, bytes: u32| -> u128 {
                    let shift = i * bytes * 8;
                    let mask: u128 = (1u128 << (bytes * 8)) - 1;
                    (v >> shift) & mask
                };
                let put = |out: u128, i: u32, bytes: u32, val: u128| -> u128 {
                    let shift = i * bytes * 8;
                    let mask: u128 = (1u128 << (bytes * 8)) - 1;
                    out | ((val & mask) << shift)
                };
                let compute = |a: u128, b: u128| -> u128 {
                    match insn.op {
                        Opcode::Pcmpgtq => {
                            let mut out = 0u128;
                            for i in 0..2 {
                                let x = lane(a, i, 8) as u64 as i64;
                                let y = lane(b, i, 8) as u64 as i64;
                                out = put(out, i, 8, if x > y { u64::MAX as u128 } else { 0 });
                            }
                            out
                        }
                        Opcode::Pmuldq => {
                            let mut out = 0u128;
                            for i in 0..2 {
                                let x = lane(a, i, 4) as u32 as i32 as i64;
                                let y = lane(b, i, 4) as u32 as i32 as i64;
                                out = put(out, i, 8, (x * y) as u64 as u128);
                            }
                            out
                        }
                        Opcode::Pmulld => {
                            let mut out = 0u128;
                            for i in 0..4 {
                                let x = lane(a, i, 4) as u32 as i32;
                                let y = lane(b, i, 4) as u32 as i32;
                                out = put(out, i, 4, x.wrapping_mul(y) as u32 as u128);
                            }
                            out
                        }
                        Opcode::Packusdw => {
                            // Signed dword -> unsigned word saturating
                            // to 0..=65535 (was byte-clamped to 255:
                            // reviewer-verified wrong results).
                            let mut out = 0u128;
                            for i in 0..8 {
                                let v = if i < 4 {
                                    lane(a, i, 4) as u32 as i32
                                } else {
                                    lane(b, i - 4, 4) as u32 as i32
                                };
                                let clamped = v.clamp(0, 65535) as u16;
                                out = put(out, i, 2, u128::from(clamped));
                            }
                            out
                        }
                        Opcode::Pabsb => {
                            let mut out = 0u128;
                            for i in 0..16 {
                                let x = lane(b, i, 1) as u8 as i8;
                                out = put(out, i, 1, u128::from(x.unsigned_abs()));
                            }
                            out
                        }
                        Opcode::Pabsw => {
                            let mut out = 0u128;
                            for i in 0..8 {
                                let x = lane(b, i, 2) as u16 as i16;
                                out = put(out, i, 2, u128::from(x.unsigned_abs()));
                            }
                            out
                        }
                        Opcode::Pabsd => {
                            let mut out = 0u128;
                            for i in 0..4 {
                                let x = lane(b, i, 4) as u32 as i32;
                                out = put(out, i, 4, u128::from(x.unsigned_abs()));
                            }
                            out
                        }
                        Opcode::Pminsb | Opcode::Pmaxsb => {
                            let mut out = 0u128;
                            for i in 0..16 {
                                let x = lane(a, i, 1) as u8 as i8;
                                let y = lane(b, i, 1) as u8 as i8;
                                let v = if insn.op == Opcode::Pminsb {
                                    x.min(y)
                                } else {
                                    x.max(y)
                                };
                                out = put(out, i, 1, u128::from(v as u8));
                            }
                            out
                        }
                        Opcode::Pminsd | Opcode::Pmaxsd => {
                            let mut out = 0u128;
                            for i in 0..4 {
                                let x = lane(a, i, 4) as u32 as i32;
                                let y = lane(b, i, 4) as u32 as i32;
                                let v = if insn.op == Opcode::Pminsd {
                                    x.min(y)
                                } else {
                                    x.max(y)
                                };
                                out = put(out, i, 4, u128::from(v as u32));
                            }
                            out
                        }
                        Opcode::Pminuw | Opcode::Pmaxuw => {
                            let mut out = 0u128;
                            for i in 0..8 {
                                let x = lane(a, i, 2) as u32;
                                let y = lane(b, i, 2) as u32;
                                let v = if insn.op == Opcode::Pminuw {
                                    x.min(y)
                                } else {
                                    x.max(y)
                                };
                                out = put(out, i, 2, u128::from(v));
                            }
                            out
                        }
                        _ => {
                            // Pminud / Pmaxud
                            let mut out = 0u128;
                            for i in 0..4 {
                                let x = lane(a, i, 4);
                                let y = lane(b, i, 4);
                                let v = if insn.op == Opcode::Pminud {
                                    x.min(y)
                                } else {
                                    x.max(y)
                                };
                                out = put(out, i, 4, v);
                            }
                            out
                        }
                    }
                };
                if insn.vex_info().is_some() && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[ai])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[bi])?;
                    let a = u128::from_le_bytes(avec[..16].try_into().expect("32-byte vec"));
                    let b = u128::from_le_bytes(bvec[..16].try_into().expect("32-byte vec"));
                    let ah = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let bh = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&compute(a, b).to_le_bytes());
                    bytes[16..].copy_from_slice(&compute(ah, bh).to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                    let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                    write_xmm_operand(
                        &mut self.regs,
                        &mut self.mem,
                        insn,
                        &ops[0],
                        0,
                        compute(a, b),
                    )?;
                }
            }
            Opcode::Paddb
            | Opcode::Paddw
            | Opcode::Paddq
            | Opcode::Psubb
            | Opcode::Psubw
            | Opcode::Psubq
            | Opcode::Paddsb
            | Opcode::Paddsw
            | Opcode::Paddusb
            | Opcode::Paddusw
            | Opcode::Psubsb
            | Opcode::Psubsw
            | Opcode::Psubusb
            | Opcode::Psubusw
            | Opcode::Pmulhw
            | Opcode::Pmulhuw
            | Opcode::Pmullw
            | Opcode::Pmaddwd
            | Opcode::Psadbw
            | Opcode::Pavgb
            | Opcode::Pavgw
            | Opcode::Pandn
            | Opcode::Pcmpgtb
            | Opcode::Pcmpgtw
            | Opcode::Pcmpgtd
            | Opcode::Pminub
            | Opcode::Pminsw
            | Opcode::Pmaxub
            | Opcode::Pmaxsw
            | Opcode::Pmuludq => {
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("sse2 integer operand count"));
                }
                // VEX forms are three-operand (dst, vvvv, src); the legacy
                // forms decoded to the same opcodes are two-operand.
                let is_vex = insn.vex_info().is_some();
                let (a, b) = if is_vex {
                    (
                        read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?,
                        read_xmm_operand(&self.regs, &self.mem, insn, &ops[2], 2)?,
                    )
                } else {
                    (
                        read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?,
                        read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?,
                    )
                };
                let l8 = |v: u128, i: u32| ((v >> (i * 8)) & 0xff) as u8;
                let l16 = |v: u128, i: u32| ((v >> (i * 16)) & 0xffff) as u16;
                let l32 = |v: u128, i: u32| ((v >> (i * 32)) & 0xffff_ffff) as u32;
                let l64 = |v: u128, i: u32| ((v >> (i * 64)) & 0xffff_ffff_ffff_ffff) as u64;
                let compute = |a: u128, b: u128| -> u128 {
                    let l8 = l8;
                    let l16 = l16;
                    let l32 = l32;
                    let l64 = l64;
                    let mut out = 0u128;
                    match insn.op {
                        Opcode::Pandn => {
                            out = !a & b;
                        }
                        Opcode::Paddq => {
                            for i in 0..2 {
                                out |= u128::from(l64(a, i).wrapping_add(l64(b, i))) << (i * 64);
                            }
                        }
                        Opcode::Psubq => {
                            for i in 0..2 {
                                out |= u128::from(l64(a, i).wrapping_sub(l64(b, i))) << (i * 64);
                            }
                        }
                        Opcode::Pmuludq => {
                            for i in 0..2 {
                                let v = u64::from(l32(a, i * 2)) * u64::from(l32(b, i * 2));
                                out |= u128::from(v) << (i * 64);
                            }
                        }
                        Opcode::Pmaddwd => {
                            for j in 0..4u32 {
                                let x0 = i64::from(l16(a, j * 2) as i16);
                                let y0 = i64::from(l16(b, j * 2) as i16);
                                let x1 = i64::from(l16(a, j * 2 + 1) as i16);
                                let y1 = i64::from(l16(b, j * 2 + 1) as i16);
                                let v = (x0 * y0 + x1 * y1)
                                    .clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                                out |= u128::from(v as i32 as u32) << (j * 32);
                            }
                        }
                        Opcode::Psadbw => {
                            for j in 0..2u32 {
                                let mut sum = 0u64;
                                for k in 0..8u32 {
                                    let x = l8(a, j * 8 + k);
                                    let y = l8(b, j * 8 + k);
                                    sum += u64::from(x.abs_diff(y));
                                }
                                out |= u128::from(sum) << (j * 64);
                            }
                        }
                        Opcode::Pcmpgtd => {
                            for i in 0..4u32 {
                                if (l32(a, i) as i32) > (l32(b, i) as i32) {
                                    out |= u128::from(u32::MAX) << (i * 32);
                                }
                            }
                        }
                        _ => {
                            // Byte/word lane ops.
                            let word = matches!(
                                insn.op,
                                Opcode::Paddw
                                    | Opcode::Psubw
                                    | Opcode::Paddsw
                                    | Opcode::Psubsw
                                    | Opcode::Paddusw
                                    | Opcode::Psubusw
                                    | Opcode::Pmulhw
                                    | Opcode::Pmulhuw
                                    | Opcode::Pmullw
                                    | Opcode::Pavgw
                                    | Opcode::Pcmpgtw
                                    | Opcode::Pminsw
                                    | Opcode::Pmaxsw
                            );
                            if word {
                                for i in 0..8u32 {
                                    let x = l16(a, i);
                                    let y = l16(b, i);
                                    let v: u16 = match insn.op {
                                        Opcode::Paddw => x.wrapping_add(y),
                                        Opcode::Psubw => x.wrapping_sub(y),
                                        Opcode::Paddsw => {
                                            (x as i16).saturating_add(y as i16) as u16
                                        }
                                        Opcode::Psubsw => {
                                            (x as i16).saturating_sub(y as i16) as u16
                                        }
                                        Opcode::Paddusw => x.saturating_add(y),
                                        Opcode::Psubusw => x.saturating_sub(y),
                                        Opcode::Pmulhw => {
                                            (((x as i16 as i32) * (y as i16 as i32)) >> 16) as u16
                                        }
                                        Opcode::Pmulhuw => {
                                            ((u32::from(x) * u32::from(y)) >> 16) as u16
                                        }
                                        Opcode::Pmullw => {
                                            ((x as i16 as i32) * (y as i16 as i32)) as u16
                                        }
                                        Opcode::Pavgw => {
                                            ((u32::from(x) + u32::from(y) + 1) >> 1) as u16
                                        }
                                        Opcode::Pcmpgtw => {
                                            if (x as i16) > (y as i16) {
                                                u16::MAX
                                            } else {
                                                0
                                            }
                                        }
                                        Opcode::Pminsw => (x as i16).min(y as i16) as u16,
                                        _ => (x as i16).max(y as i16) as u16,
                                    };
                                    out |= u128::from(v) << (i * 16);
                                }
                            } else {
                                for i in 0..16u32 {
                                    let x = l8(a, i);
                                    let y = l8(b, i);
                                    let v: u8 = match insn.op {
                                        Opcode::Paddb => x.wrapping_add(y),
                                        Opcode::Psubb => x.wrapping_sub(y),
                                        Opcode::Paddsb => (x as i8).saturating_add(y as i8) as u8,
                                        Opcode::Psubsb => (x as i8).saturating_sub(y as i8) as u8,
                                        Opcode::Paddusb => x.saturating_add(y),
                                        Opcode::Psubusb => x.saturating_sub(y),
                                        Opcode::Pavgb => {
                                            ((u16::from(x) + u16::from(y) + 1) >> 1) as u8
                                        }
                                        Opcode::Pcmpgtb => {
                                            if (x as i8) > (y as i8) {
                                                u8::MAX
                                            } else {
                                                0
                                            }
                                        }
                                        Opcode::Pminub => x.min(y),
                                        _ => x.max(y),
                                    };
                                    out |= u128::from(v) << (i * 8);
                                }
                            }
                        }
                    }
                    out
                };
                let out = compute(a, b);
                if is_vex && insn.width == 32 {
                    let avec = read_vec_operand(&self.regs, &self.mem, insn, &ops[1])?;
                    let bvec = read_vec_operand(&self.regs, &self.mem, insn, &ops[2])?;
                    let a_hi = u128::from_le_bytes(avec[16..].try_into().expect("32-byte vec"));
                    let b_hi = u128::from_le_bytes(bvec[16..].try_into().expect("32-byte vec"));
                    let out_hi = compute(a_hi, b_hi);
                    let mut bytes = [0u8; 32];
                    bytes[..16].copy_from_slice(&out.to_le_bytes());
                    bytes[16..].copy_from_slice(&out_hi.to_le_bytes());
                    write_vec_operand(&mut self.regs, &mut self.mem, insn, &ops[0], &bytes, 32)?;
                } else {
                    write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, out)?;
                }
            }
            Opcode::Pxor | Opcode::Por | Opcode::Pand | Opcode::Paddd | Opcode::Psubd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("packed SSE operand count"));
                }
                // VEX forms are three-operand (dst, vvvv, src); the legacy
                // forms decoded to the same opcodes are two-operand.
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let result = match insn.op {
                    Opcode::Pxor => a ^ b,
                    Opcode::Por => a | b,
                    Opcode::Pand => a & b,
                    Opcode::Paddd => {
                        let mut out = 0u128;
                        for lane in 0..4 {
                            let x = (a >> (lane * 32)) as u32;
                            let y = (b >> (lane * 32)) as u32;
                            out |= u128::from(x.wrapping_add(y)) << (lane * 32);
                        }
                        out
                    }
                    _ => {
                        let mut out = 0u128;
                        for lane in 0..4 {
                            let x = (a >> (lane * 32)) as u32;
                            let y = (b >> (lane * 32)) as u32;
                            out |= u128::from(x.wrapping_sub(y)) << (lane * 32);
                        }
                        out
                    }
                };
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Addss
            | Opcode::Subss
            | Opcode::Mulss
            | Opcode::Divss
            | Opcode::Sqrtss
            | Opcode::Rsqrtss
            | Opcode::Rcpss
            | Opcode::Minss
            | Opcode::Maxss => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("scalar SSE operand count"));
                }
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let x = f32::from_bits(a as u32);
                let y = f32::from_bits(b as u32);
                let result = match insn.op {
                    Opcode::Addss => x + y,
                    Opcode::Subss => x - y,
                    Opcode::Mulss => x * y,
                    Opcode::Divss => x / y,
                    Opcode::Minss => {
                        if x.is_nan() || y.is_nan() {
                            y
                        } else {
                            x.min(y)
                        }
                    }
                    Opcode::Maxss => {
                        if x.is_nan() || y.is_nan() {
                            y
                        } else {
                            x.max(y)
                        }
                    }
                    Opcode::Rsqrtss => 1.0 / y.sqrt(),
                    Opcode::Rcpss => 1.0 / y,
                    _ => y.sqrt(),
                };
                let upper = a & !u128::from(u32::MAX);
                write_xmm_operand(
                    &mut self.regs,
                    &mut self.mem,
                    insn,
                    &ops[0],
                    0,
                    upper | u128::from(result.to_bits()),
                )?;
            }
            Opcode::Addsd
            | Opcode::Subsd
            | Opcode::Mulsd
            | Opcode::Divsd
            | Opcode::Minsd
            | Opcode::Maxsd
            | Opcode::Sqrtsd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("scalar SD operand count"));
                }
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let x = f64::from_bits(a as u64);
                let y = f64::from_bits(b as u64);
                let result = match insn.op {
                    Opcode::Addsd => x + y,
                    Opcode::Subsd => x - y,
                    Opcode::Mulsd => x * y,
                    Opcode::Divsd => x / y,
                    Opcode::Minsd => {
                        if x.is_nan() || y.is_nan() {
                            y
                        } else {
                            x.min(y)
                        }
                    }
                    Opcode::Maxsd => {
                        if x.is_nan() || y.is_nan() {
                            y
                        } else {
                            x.max(y)
                        }
                    }
                    _ => y.sqrt(),
                };
                let upper = a & !u128::from(u64::MAX);
                write_xmm_operand(
                    &mut self.regs,
                    &mut self.mem,
                    insn,
                    &ops[0],
                    0,
                    upper | u128::from(result.to_bits()),
                )?;
            }
            Opcode::Cvtsi2sd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("cvtsi2sd operand count"));
                }
                let src_w = insn.src_width.max(1);
                let raw = self.read(insn, &ops[1], src_w, 1)?;
                let value = if src_w >= 8 {
                    raw as i64 as f64
                } else {
                    raw as u32 as i32 as f64
                };
                let old = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let upper = old & !u128::from(u64::MAX);
                let result = upper | u128::from(value.to_bits());
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Cvtsd2ss | Opcode::Cvtss2sd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("cvt scalar operand count"));
                }
                let (ai, bi) = if insn.vex_info().is_some() {
                    (1, 2)
                } else {
                    (0, 1)
                };
                let a = read_xmm_operand(&self.regs, &self.mem, insn, &ops[ai], ai)?;
                let b = read_xmm_operand(&self.regs, &self.mem, insn, &ops[bi], bi)?;
                let result = if insn.op == Opcode::Cvtsd2ss {
                    let v = f64::from_bits(b as u64) as f32;
                    (a & !u128::from(u32::MAX)) | u128::from(v.to_bits())
                } else {
                    let v = f64::from(f32::from_bits(b as u32));
                    (a & !u128::from(u64::MAX)) | u128::from(v.to_bits())
                };
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Cvtsi2ss => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("cvtsi2ss operand count"));
                }
                let value = self.read(insn, &ops[1], w, 1)? as i32 as f32;
                let old = read_xmm_operand(&self.regs, &self.mem, insn, &ops[0], 0)?;
                let upper = old & !u128::from(u32::MAX);
                let result = upper | u128::from(value.to_bits());
                write_xmm_operand(&mut self.regs, &mut self.mem, insn, &ops[0], 0, result)?;
            }
            Opcode::Cvtss2si | Opcode::Cvttss2si | Opcode::Cvtsd2si | Opcode::Cvttsd2si => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("cvtss2si operand count"));
                }
                let raw = read_xmm_operand(&self.regs, &self.mem, insn, &ops[1], 1)?;
                let trunc = matches!(insn.op, Opcode::Cvttss2si | Opcode::Cvttsd2si);
                let (as_f64, is64) = match insn.op {
                    Opcode::Cvttss2si | Opcode::Cvtss2si => {
                        (f64::from(f32::from_bits(raw as u32)), false)
                    }
                    _ => (f64::from_bits(raw as u64), true),
                };
                let _ = is64;
                let r = if trunc {
                    as_f64.trunc()
                } else {
                    as_f64.round_ties_even()
                };
                let value: u64 = if w >= 8 {
                    if !as_f64.is_finite() || r > i64::MAX as f64 || r < i64::MIN as f64 {
                        i64::MIN as u64
                    } else {
                        r as i64 as u64
                    }
                } else if !as_f64.is_finite() || r > i32::MAX as f64 || r < i32::MIN as f64 {
                    i32::MIN as u32 as u64
                } else {
                    r as i32 as u32 as u64
                };
                let ops0 = ops[0];
                self.write(insn, &ops0, w, 0, value)?;
            }
            Opcode::Ucomiss | Opcode::Ucomisd | Opcode::Comisd => {
                let ops = &insn.operands[..usize::from(insn.operand_count)];
                if ops.len() < 2 {
                    return Err(NexError::Unsupported("ucomiss operand count"));
                }
                let (a, b, unordered) = if insn.op == Opcode::Ucomiss {
                    let a = f32::from_bits(read_xmm_operand(
                        &self.regs, &self.mem, insn, &ops[0], 0,
                    )? as u32);
                    let b = f32::from_bits(read_xmm_operand(
                        &self.regs, &self.mem, insn, &ops[1], 1,
                    )? as u32);
                    (f64::from(a), f64::from(b), a.is_nan() || b.is_nan())
                } else {
                    let a = f64::from_bits(read_xmm_operand(
                        &self.regs, &self.mem, insn, &ops[0], 0,
                    )? as u64);
                    let b = f64::from_bits(read_xmm_operand(
                        &self.regs, &self.mem, insn, &ops[1], 1,
                    )? as u64);
                    (a, b, a.is_nan() || b.is_nan())
                };
                self.regs.set_flag(FLAG_ZF, unordered || a == b);
                self.regs.set_flag(FLAG_PF, unordered);
                self.regs.set_flag(FLAG_CF, unordered || a < b);
                self.regs.set_flag(FLAG_OF, false);
                self.regs.set_flag(FLAG_AF, false);
                self.regs.set_flag(FLAG_SF, false);
            }
            Opcode::Unknown => {
                return Err(NexError::Unsupported("unsupported opcode"));
            }
        }
        Ok(StepOutcome::Stepped)
    }

    /// Write a two-half result (`hi:lo`) to RAX/RDX. For byte operands the
    /// high half is AH, so both halves live in RAX.
    fn write_product(&mut self, width: u8, lo: u64, hi: u64) {
        if width == 1 {
            self.regs
                .write(Gpr::Rax, 2, (lo & 0xff) | ((hi & 0xff) << 8));
        } else {
            self.regs.write(Gpr::Rax, width, lo);
            self.regs.write(Gpr::Rdx, width, hi);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::FlatMemory;

    fn exec(bytes: &[u8]) -> Executor<FlatMemory> {
        let mut image = vec![0u8; 0x1_0000];
        image[0x1000..0x1000 + bytes.len()].copy_from_slice(bytes);
        let mem = FlatMemory::from_bytes(0, image);
        let mut e = Executor::new(GuestArch::X64, mem);
        e.regs.rip = 0x1000;
        e
    }

    #[test]
    fn arithmetic_and_flags() {
        let mut e = exec(&[0xb8, 0xff, 0x00, 0x00, 0x00, 0x83, 0xc0, 0x01, 0xf4]);
        e.step().unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 255);
        assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        assert_eq!(e.regs.read(Gpr::Rax, 4), 256);
        assert!(e.regs.flag(FLAG_CF) == false);
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);

        let mut e = exec(&[0x83, 0xc0, 0x01, 0xf4]);
        e.regs.write(Gpr::Rax, 4, u32::MAX as u64);
        e.step().unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0);
        assert!(e.regs.flag(FLAG_CF));
        assert!(e.regs.flag(FLAG_ZF));
        assert!(e.regs.flag(FLAG_PF));
    }

    #[test]
    fn fxsave_far_load_and_segment_push_pop() {
        // mov ebx,0x2000; fxsave [rbx]; fxrstor [rbx];
        // lfs eax,[rbx+0x200]; push fs; pop gs; hlt
        let mut e = exec(&[
            0xbb, 0x00, 0x20, 0x00, 0x00, 0x0f, 0xae, 0x03, 0x0f, 0xae, 0x0b, 0x0f, 0xb4, 0x83,
            0x00, 0x02, 0x00, 0x00, 0x0f, 0xa0, 0x0f, 0xa9, 0xf4,
        ]);
        e.mem.write_u32(0x2200, 0x1234_5678).unwrap();
        e.mem.write_u16(0x2204, 0x33).unwrap();
        e.regs.write(Gpr::Rsp, 8, 0x8000);
        for _ in 0..6 {
            assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        }
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
        // FXSAVE header: FCW=0x037f, MXCSR mask field = 0xffff.
        assert_eq!(e.mem.read_u16(0x2000).unwrap(), 0x037f);
        assert_eq!(e.mem.read_u32(0x2000 + 28).unwrap(), 0xffff);
        // LFS loaded offset and FS selector; POP GS moved it to GS.
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x1234_5678);
        assert_eq!(e.regs.seg[4], 0x33);
        assert_eq!(e.regs.seg[5], 0x33);
    }

    #[test]
    fn msr_and_control_register_moves() {
        // mov ecx,0x123; mov edx,0x12345678; mov eax,0x9abcdef0; wrmsr;
        // xor eax,eax; xor edx,edx; rdmsr; mov rax,cr0; hlt
        let mut e = exec(&[
            0xb9, 0x23, 0x01, 0x00, 0x00, 0xba, 0x78, 0x56, 0x34, 0x12, 0xb8, 0xf0, 0xde, 0xbc,
            0x9a, 0x0f, 0x30, 0x31, 0xc0, 0x31, 0xd2, 0x0f, 0x32, 0x48, 0x0f, 0x20, 0xc0, 0xf4,
        ]);
        for _ in 0..7 {
            assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        }
        let combined = (e.regs.read(Gpr::Rdx, 4) << 32) | e.regs.read(Gpr::Rax, 4);
        assert_eq!(combined, 0x1234_5678_9abc_def0);
        assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        assert_eq!(e.regs.read(Gpr::Rax, 8), 0x8005_0033);
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
    }

    #[test]
    fn crc32_byte_loop_matches_known_answer() {
        // mov eax,-1; mov ecx,0x2000; mov edx,9;
        // loop: crc32 eax,byte [rcx]; inc rcx; dec edx; jnz loop;
        // xor eax,-1; hlt   (CRC32C("123456789") = 0xE3069283)
        let mut e = exec(&[
            0xb8, 0xff, 0xff, 0xff, 0xff, 0xb9, 0x00, 0x20, 0x00, 0x00, 0xba, 0x09, 0x00, 0x00,
            0x00, 0xf2, 0x0f, 0x38, 0xf0, 0x01, 0x48, 0xff, 0xc1, 0x83, 0xea, 0x01, 0x75, 0xf3,
            0x83, 0xf0, 0xff, 0xf4,
        ]);
        e.mem.write(0x2000, b"123456789").unwrap();
        for _ in 0..40 {
            match e.step().unwrap() {
                StepOutcome::Stepped | StepOutcome::BranchTaken(_) => {}
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0xe306_9283);
    }

    #[test]
    fn evex512_movups_and_addps_execute_full_width() {
        // mov ebx,0x2000; vmovups zmm0,[rbx]; vmovups zmm1,[rbx+64];
        // vaddps zmm2,zmm0,zmm1; vmovups [rbx+128],zmm2; hlt
        let mut e = exec(&[
            0xbb, 0x00, 0x20, 0x00, 0x00, 0x62, 0xf1, 0x7c, 0x48, 0x10, 0x03, 0x62, 0xf1, 0x7c,
            0x48, 0x10, 0x4b, 0x40, 0x62, 0xf1, 0x7c, 0x48, 0x58, 0xd1, 0x62, 0xf1, 0x7c, 0x48,
            0x11, 0x93, 0x80, 0x00, 0x00, 0x00, 0xf4,
        ]);
        for i in 0..16 {
            e.mem.write_u32(0x2000 + i * 4, 1.0f32.to_bits()).unwrap();
            e.mem.write_u32(0x2040 + i * 4, 10.0f32.to_bits()).unwrap();
        }
        for _ in 0..5 {
            assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        }
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
        for i in 0..16 {
            assert_eq!(
                f32::from_bits(e.mem.read_u32(0x2080 + i * 4).unwrap()),
                11.0,
                "lane {i}"
            );
        }
        // Upper halves landed in zmm_upper, not truncated away.
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(
                e.regs.zmm_upper[2][0..4].try_into().unwrap()
            )),
            11.0
        );
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(e.regs.xmm[2][0..4].try_into().unwrap())),
            11.0
        );
    }

    #[test]
    fn maskmovdqu_and_clts() {
        // mov ebx,0x2000; mov edi,0x3000; movdqu xmm0,[rbx];
        // movdqu xmm1,[rbx+16]; maskmovdqu xmm0,xmm1; hlt
        let mut e = exec(&[
            0xbb, 0x00, 0x20, 0x00, 0x00, 0xbf, 0x00, 0x30, 0x00, 0x00, 0xf3, 0x0f, 0x6f, 0x03,
            0xf3, 0x0f, 0x6f, 0x4b, 0x10, 0x66, 0x0f, 0xf7, 0xc1, 0xf4,
        ]);
        let src: Vec<u8> = (1..=16).collect();
        e.mem.write(0x2000, &src).unwrap();
        e.mem
            .write(
                0x2010,
                &[0x80, 0x00, 0xff, 0x7f, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        for _ in 0..5 {
            assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        }
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
        assert_eq!(e.mem.read_u8(0x3000).unwrap(), 1);
        assert_eq!(e.mem.read_u8(0x3001).unwrap(), 0);
        assert_eq!(e.mem.read_u8(0x3002).unwrap(), 3);
        assert_eq!(e.mem.read_u8(0x3003).unwrap(), 0);
        assert_eq!(e.mem.read_u8(0x3004).unwrap(), 5);
        // CLTS clears CR0.TS (bit 3) after MOV CR0 with TS set.
        let mut e = exec(&[
            0xb8, 0x3b, 0x00, 0x05, 0x80, 0x0f, 0x22, 0xc0, 0x0f, 0x06, 0x48, 0x0f, 0x20, 0xc0,
            0xf4,
        ]);
        for _ in 0..4 {
            assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        }
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
        assert_eq!(e.regs.read(Gpr::Rax, 8), 0x8005_0033);
    }

    #[test]
    fn x87_load_store_conversions() {
        // mov ebx,0x2000; fild dword [rbx]; fstp qword [rbx+8];
        // fld qword [rbx+8]; fstp dword [rbx+16]; fldz; fstp qword [rbx]; hlt
        let mut e = exec(&[
            0xbb, 0x00, 0x20, 0x00, 0x00, 0xdb, 0x03, 0xdd, 0x5b, 0x08, 0xdd, 0x43, 0x08, 0xd9,
            0x5b, 0x10, 0xd9, 0xee, 0xdd, 0x5b, 0x00, 0xf4,
        ]);
        e.mem.write_u32(0x2000, (-7i32) as u32).unwrap();
        for _ in 0..7 {
            assert_eq!(e.step().unwrap(), StepOutcome::Stepped);
        }
        assert_eq!(f64::from_bits(e.mem.read_u64(0x2008).unwrap()), -7.0);
        assert_eq!(f32::from_bits(e.mem.read_u32(0x2010).unwrap()), -7.0f32);
        assert_eq!(e.mem.read_u64(0x2000).unwrap(), 0);
        assert_eq!(e.regs.x87_count, 0);
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
    }

    #[test]
    fn stack_push_pop_and_call_ret() {
        let mut e = exec(&[
            0x6a, 0x2a, 0x58, 0xe8, 0x02, 0x00, 0x00, 0x00, 0xf4, 0x90, 0xc3,
        ]);
        e.regs.write(Gpr::Rsp, 8, 0x9000);
        assert_eq!(e.step().unwrap(), StepOutcome::Stepped); // push 42
        assert_eq!(e.regs.read(Gpr::Rsp, 8), 0x8ff8);
        assert_eq!(e.step().unwrap(), StepOutcome::Stepped); // pop rax
        assert_eq!(e.regs.read(Gpr::Rax, 8), 42);
        assert_eq!(e.regs.read(Gpr::Rsp, 8), 0x9000);
        assert_eq!(e.step().unwrap(), StepOutcome::BranchTaken(0x100a));
        assert_eq!(e.regs.read(Gpr::Rsp, 8), 0x8ff8);
        assert_eq!(e.mem.read_u64(0x8ff8).unwrap(), 0x1008);
        assert_eq!(e.step().unwrap(), StepOutcome::BranchTaken(0x1008));
        assert_eq!(e.regs.rip, 0x1008);
        assert_eq!(e.step().unwrap(), StepOutcome::Halted);
    }

    #[test]
    fn loop_with_dec_and_jcc() {
        // mov eax,3; loop: dec eax; jnz loop; hlt
        let mut e = exec(&[0xb8, 3, 0, 0, 0, 0x48, 0xff, 0xc8, 0x75, 0xfb, 0xf4]);
        e.run(20).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0);
        assert_eq!(e.regs.rip, 0x100b);
        assert_eq!(e.steps, 8);
    }

    #[test]
    fn conditional_jump_and_cmov_setcc() {
        // xor eax,eax; cmp eax,0; sete al; mov ecx,7; cmovne ecx,eax; jne skip; hlt
        let bytes = [
            0x31, 0xc0, 0x83, 0xf8, 0x00, 0x0f, 0x94, 0xc0, 0xb9, 7, 0, 0, 0, 0x0f, 0x45, 0xc8,
            0x75, 0x01, 0xf4, 0x90,
        ];
        let mut e = exec(&bytes);
        e.run(20).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 1), 1);
        assert_eq!(e.regs.read(Gpr::Rcx, 4), 7);
        assert_eq!(e.regs.rip, 0x1013);
    }

    #[test]
    fn memory_operands_and_lea() {
        let mut e = exec(&[
            0x48, 0xc7, 0x44, 0x24, 0xf8, 0x2a, 0, 0, 0, 0x48, 0x8b, 0x44, 0x24, 0xf8, 0x48, 0x8d,
            0x04, 0x48, 0xf4,
        ]);
        e.regs.write(Gpr::Rsp, 8, 0x9000);
        e.run(10).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 8), 42);
        assert_eq!(e.regs.read(Gpr::Rax, 8), 42);
        // LEA rax,[rax+rcx*2] with rcx=0 -> 0
        assert_eq!(e.regs.read(Gpr::Rax, 8), 42);
    }

    #[test]
    fn mul_div_shifts_and_extensions() {
        let mut e = exec(&[0xb0, 0x0a, 0xf6, 0xe1, 0xf4]); // mov al,10; mul cl
        e.regs.write(Gpr::Rcx, 1, 4);
        e.step().unwrap();
        e.step().unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 2), 40);
        let mut e = exec(&[0xb8, 100, 0, 0, 0, 0x31, 0xd2, 0xf7, 0xf9, 0xf4]); // div ecx
        e.regs.write(Gpr::Rcx, 4, 7);
        e.run(10).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 14);
        assert_eq!(e.regs.read(Gpr::Rdx, 4), 2);
        let mut e = exec(&[0xb0, 0x81, 0xd0, 0xc0, 0xf4]); // rol al,1
        e.step().unwrap();
        e.step().unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 1), 3);
        assert!(e.regs.flag(FLAG_CF));
        let mut e = exec(&[0x66, 0xb8, 0xff, 0xff, 0x98, 0xf4]); // cbw/cwde
        e.run(10).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0xffff_ffff);
    }

    #[test]
    fn rep_movsb_forward_and_backward() {
        let bytes = [0xf3, 0xa4, 0xf4];
        let mut image = vec![0u8; 0x8000];
        image[0x1000..0x1003].copy_from_slice(&bytes);
        image[0x2000..0x2004].copy_from_slice(&0x0302_0100u32.to_le_bytes());
        let mem = FlatMemory::from_bytes(0, image);
        let mut e = Executor::new(GuestArch::X64, mem);
        e.regs.rip = 0x1000;
        e.regs.write(Gpr::Rcx, 8, 4);
        e.regs.write(Gpr::Rsi, 8, 0x2000);
        e.regs.write(Gpr::Rdi, 8, 0x3000);
        e.step().unwrap();
        assert_eq!(e.mem.read_u32(0x3000).unwrap(), 0x0302_0100);
        assert_eq!(e.regs.read(Gpr::Rcx, 8), 0);
        assert_eq!(e.regs.read(Gpr::Rsi, 8), 0x2004);
        assert_eq!(e.regs.read(Gpr::Rdi, 8), 0x3004);

        let bytes = [0xfd, 0xf3, 0xa4, 0xf4];
        let mut image = vec![0u8; 0x8000];
        image[0x1000..0x1004].copy_from_slice(&bytes);
        image[0x2003] = 0xaa;
        let mem = FlatMemory::from_bytes(0, image);
        let mut e = Executor::new(GuestArch::X64, mem);
        e.regs.rip = 0x1000;
        e.regs.set_flag(FLAG_DF, true);
        e.regs.write(Gpr::Rcx, 8, 1);
        e.regs.write(Gpr::Rsi, 8, 0x2003);
        e.regs.write(Gpr::Rdi, 8, 0x3003);
        e.step().unwrap(); // std
        e.step().unwrap(); // rep movsb
        assert_eq!(e.mem.read_u8(0x3003).unwrap(), 0xaa);
        assert_eq!(e.regs.read(Gpr::Rsi, 8), 0x2002);
    }

    #[test]
    fn sse2_packed_integer_and_scalar_float() {
        let mut e = exec(&[0x66, 0x0f, 0x6f, 0xc0, 0x66, 0x0f, 0xfe, 0xc1, 0xf4]);
        let lanes0 = [1u32, 2, 3, 4]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        let lanes1 = [10u32, 20, 30, 40]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        e.regs.xmm[0].copy_from_slice(&lanes0);
        e.regs.xmm[1].copy_from_slice(&lanes1);
        e.run(8).unwrap();
        let out = e.regs.xmm[0];
        for (lane, expected) in [11u32, 22, 33, 44].iter().enumerate() {
            let bytes: [u8; 4] = out[lane * 4..lane * 4 + 4].try_into().unwrap();
            assert_eq!(u32::from_le_bytes(bytes), *expected);
        }

        let mut e = exec(&[0xf3, 0x0f, 0x10, 0xc1, 0xf3, 0x0f, 0x58, 0xc2, 0xf4]);
        e.regs.xmm[1][..4].copy_from_slice(&2.0f32.to_le_bytes());
        e.regs.xmm[2][..4].copy_from_slice(&3.0f32.to_le_bytes());
        e.run(8).unwrap();
        assert_eq!(e.regs.xmm[0][..4], 5.0f32.to_le_bytes());

        // 0F DC is PADDUSB (unsigned saturate), 0F EC is PADDSB (signed).
        let mut e = exec(&[0x0f, 0xdc, 0xc1, 0xf4]);
        e.regs.set_xmm(0, u128::from_le_bytes([0xf0u8; 16]));
        e.regs.set_xmm(1, u128::from_le_bytes([0x20u8; 16]));
        e.run(2).unwrap();
        assert_eq!(e.regs.xmm(0).to_le_bytes(), [0xffu8; 16]);
        let mut e = exec(&[0x0f, 0xec, 0xc1, 0xf4]);
        e.regs.set_xmm(0, u128::from_le_bytes([0x70u8; 16]));
        e.regs.set_xmm(1, u128::from_le_bytes([0x20u8; 16]));
        e.run(2).unwrap();
        assert_eq!(e.regs.xmm(0).to_le_bytes(), [0x7fu8; 16]);
    }

    #[test]
    fn mov_moffs_loads_and_stores_accumulator() {
        // mov eax, [0x2000] ; mov [0x2004], eax ; hlt (addr32 via 67 prefix
        // in the 64-bit test executor, where moffs is otherwise 64-bit)
        let mut e = exec(&[
            0x67, 0xa1, 0x00, 0x20, 0x00, 0x00, 0x67, 0xa3, 0x04, 0x20, 0x00, 0x00, 0xf4,
        ]);
        e.mem.write_u32(0x2000, 0xdead_beef).unwrap();
        e.run(8).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0xdead_beef);
        assert_eq!(e.mem.read_u32(0x2004).unwrap(), 0xdead_beef);
    }

    #[test]
    fn fs_segment_reads_the_teb() {
        // push fs:[0] ; pop eax ; hlt  (SEH prologue shape, 32-bit mode)
        let mut image = vec![0u8; 0x10000];
        image[0x1000..0x1009]
            .copy_from_slice(&[0x64, 0xff, 0x35, 0x00, 0x00, 0x00, 0x00, 0x58, 0xf4]);
        let mut e = Executor::new(
            GuestArch::X86,
            nexarch_common::FlatMemory::from_bytes(0, image),
        );
        e.regs.rip = 0x1000;
        e.regs.write(Gpr::Rsp, 4, 0x9000);
        e.regs.fs_base = 0x2000;
        e.mem.write_u32(0x2000, 0x1122_3344).unwrap();
        e.run(8).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x1122_3344);
    }

    #[test]
    fn rep_stosq_zeroes_and_cmpsb_sets_flags() {
        // rep stosq rax -> [rdi] x3 ; repe cmpsb stops at mismatch ; hlt
        let mut e = exec(&[0xf3, 0x48, 0xab, 0xf3, 0xa6, 0xf4]);
        e.regs.write(Gpr::Rcx, 8, 3);
        e.regs.write(Gpr::Rax, 8, 0);
        e.regs.write(Gpr::Rdi, 8, 0x2000);
        e.step().unwrap();
        assert_eq!(e.regs.read(Gpr::Rcx, 8), 0);
        assert_eq!(e.mem.read_u64(0x2010).unwrap(), 0);
        // repe cmpsb: source zeros vs compare buffer mismatching at byte 2.
        e.regs.write(Gpr::Rcx, 8, 8);
        e.regs.write(Gpr::Rsi, 8, 0x2000);
        e.regs.write(Gpr::Rdi, 8, 0x2100);
        e.mem.write_u8(0x2102, 0xee).unwrap();
        e.step().unwrap();
        assert!(!e.regs.flag(FLAG_ZF));
        assert_eq!(e.regs.read(Gpr::Rcx, 8), 5);
    }

    #[test]
    fn lock_cmpxchg_swaps_on_match_and_loads_on_mismatch() {
        // mov rax,0x1122... ; lock cmpxchg [rbx],rcx ; hlt (match then miss)
        let mut e = exec(&[0xf0, 0x48, 0x0f, 0xb1, 0x0b, 0xf4]);
        e.regs.write(Gpr::Rax, 8, 0x1111);
        e.regs.write(Gpr::Rcx, 8, 0x2222);
        e.regs.write(Gpr::Rbx, 8, 0x2000);
        e.mem.write_u64(0x2000, 0x1111).unwrap();
        e.step().unwrap();
        assert!(e.regs.flag(FLAG_ZF));
        assert_eq!(e.mem.read_u64(0x2000).unwrap(), 0x2222);
        // Mismatch: accumulator receives the destination, flags clear ZF.
        let mut e = exec(&[0xf0, 0x48, 0x0f, 0xb1, 0x0b, 0xf4]);
        e.regs.write(Gpr::Rax, 8, 0x3333);
        e.regs.write(Gpr::Rcx, 8, 0x2222);
        e.regs.write(Gpr::Rbx, 8, 0x2000);
        e.mem.write_u64(0x2000, 0x4444).unwrap();
        e.step().unwrap();
        assert!(!e.regs.flag(FLAG_ZF));
        assert_eq!(e.regs.read(Gpr::Rax, 8), 0x4444);
        assert_eq!(e.mem.read_u64(0x2000).unwrap(), 0x4444);
    }

    #[test]
    fn cmpxchg16b_store_order() {
        // lock cmpxchg16b [rsi] ; hlt  with mem64 pair at 0x2000.
        // Success: low qword <- RBX, high qword <- RCX; ZF=1.
        let mut e = exec(&[0xf0, 0x48, 0x0f, 0xc7, 0x0e, 0xf4]); // lock cmpxchg16b [rsi]
        e.mem.write_u64(0x2000, 0x1111_2222_3333_4444).unwrap();
        e.mem.write_u64(0x2008, 0x5555_6666_7777_8888).unwrap();
        e.regs.write(Gpr::Rsi, 8, 0x2000);
        e.regs.write(Gpr::Rax, 8, 0x1111_2222_3333_4444);
        e.regs.write(Gpr::Rdx, 8, 0x5555_6666_7777_8888);
        e.regs.write(Gpr::Rbx, 8, 0xaaaa_bbbb_cccc_dddd);
        e.regs.write(Gpr::Rcx, 8, 0x9999_8888_7777_6666);
        e.run(4).unwrap();
        assert!(e.regs.flag(FLAG_ZF));
        assert_eq!(e.mem.read_u64(0x2000).unwrap(), 0xaaaa_bbbb_cccc_dddd);
        assert_eq!(e.mem.read_u64(0x2008).unwrap(), 0x9999_8888_7777_6666);
        // Mismatch: RAX:RDX load current pair, memory unchanged, ZF=0.
        let mut e = exec(&[0xf0, 0x48, 0x0f, 0xc7, 0x0e, 0xf4]);
        e.mem.write_u64(0x2000, 0x1111_2222_3333_4444).unwrap();
        e.mem.write_u64(0x2008, 0x5555_6666_7777_8888).unwrap();
        e.regs.write(Gpr::Rsi, 8, 0x2000);
        e.regs.write(Gpr::Rax, 8, 0xdead);
        e.regs.write(Gpr::Rdx, 8, 0xbeef);
        e.regs.write(Gpr::Rbx, 8, 0xaaaa);
        e.regs.write(Gpr::Rcx, 8, 0xbbbb);
        e.run(4).unwrap();
        assert!(!e.regs.flag(FLAG_ZF));
        assert_eq!(e.regs.read(Gpr::Rax, 8), 0x1111_2222_3333_4444);
        assert_eq!(e.regs.read(Gpr::Rdx, 8), 0x5555_6666_7777_8888);
        assert_eq!(e.mem.read_u64(0x2000).unwrap(), 0x1111_2222_3333_4444);
    }

    #[test]
    fn xor_ev_form_uses_full_width() {
        // xor ecx,ecx (31 c9) must clear the full 64-bit register, not
        // just CL (the +1 Ev form is full-width, not byte-sized).
        let mut e = exec(&[0x31, 0xc9, 0xf4]);
        e.regs.write(Gpr::Rcx, 8, 0x40a000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rcx, 8), 0);
        // xor cl,cl (30 c9) is the byte form and preserves upper bits.
        let mut e = exec(&[0x30, 0xc9, 0xf4]);
        e.regs.write(Gpr::Rcx, 8, 0x40a000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rcx, 8), 0x40a000);
    }

    #[test]
    fn test_instruction_ands_operands_for_flags() {
        // mov eax,1 ; test eax,eax ; je +2 ; mov ebx,2 ; hlt
        // TEST must AND (1&1=1 -> ZF=0 -> branch not taken), not XOR (0 -> ZF=1).
        let mut e = exec(&[
            0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax,1
            0x85, 0xc0, // test eax,eax
            0x74, 0x05, // je +5 (would skip the mov)
            0xbb, 0x02, 0x00, 0x00, 0x00, // mov ebx,2
            0xf4, // hlt
        ]);
        e.run(16).unwrap();
        assert!(!e.regs.flag(FLAG_ZF));
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 2);
        // mov eax,0 ; test eax,1 (AND=0 -> ZF=1)
        let mut e = exec(&[
            0xb8, 0x00, 0x00, 0x00, 0x00, // mov eax,0
            0xa9, 0x01, 0x00, 0x00, 0x00, // test eax,1
            0xf4,
        ]);
        e.run(16).unwrap();
        assert!(e.regs.flag(FLAG_ZF));
    }

    #[test]
    fn cpuid_reports_genuine_intel_and_avx() {
        let mut e = exec(&[0xb8, 0, 0, 0, 0, 0x0f, 0xa2, 0xf4]);
        e.step().unwrap();
        e.step().unwrap();
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0x756e_6547);
        assert_eq!(e.regs.read(Gpr::Rdx, 4), 0x4965_6e69);
        assert_eq!(e.regs.read(Gpr::Rcx, 4), 0x6c65_746e);
        let mut e = exec(&[0xb8, 1, 0, 0, 0, 0x0f, 0xa2, 0xf4]);
        e.run(8).unwrap();
        assert_ne!(e.regs.read(Gpr::Rcx, 4) & (1 << 28), 0); // AVX
        assert_ne!(e.regs.read(Gpr::Rdx, 4) & (1 << 26), 0); // SSE2
    }

    #[test]
    fn bt_bts_btr_btc_bit_operations() {
        // mov ebx,0x200 ; bt ebx,9 (CF=1) ; bts ebx,9 (CF=1, unchanged) ;
        // btr ebx,9 (CF=1, cleared) ; btc ebx,9 (CF=0, set) ; hlt
        let mut e = exec(&[
            0xbb, 0x00, 0x02, 0x00, 0x00, 0x0f, 0xba, 0xe3, 0x09, 0x0f, 0xba, 0xeb, 0x09, 0x0f,
            0xba, 0xf3, 0x09, 0x0f, 0xba, 0xfb, 0x09, 0xf4,
        ]);
        e.step().unwrap();
        e.step().unwrap();
        assert!(e.regs.flag(FLAG_CF));
        e.step().unwrap();
        assert!(e.regs.flag(FLAG_CF));
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0x200);
        e.step().unwrap();
        assert!(e.regs.flag(FLAG_CF));
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0);
        e.step().unwrap();
        assert!(!e.regs.flag(FLAG_CF));
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0x200);
    }

    #[test]
    fn sse2_shuffle_and_pack() {
        // punpcklqdq xmm0,xmm1 ; pshufd xmm0,0x1b ; hlt
        let mut e = exec(&[0x66, 0x0f, 0x6c, 0xc1, 0x66, 0x0f, 0x70, 0xc0, 0x1b, 0xf4]);
        e.regs.set_xmm(0, (10u128 << 64) | 9);
        e.regs.set_xmm(1, (12u128 << 64) | 11);
        e.run(8).unwrap();
        // punpcklqdq -> dwords [9,0,11,0]; pshufd 0x1b -> [0,11,0,9]
        assert_eq!(e.regs.xmm(0), (9u128 << 96) | (11u128 << 32));
    }

    #[test]
    fn packed_shifts_imm_and_variable() {
        // psrldq xmm0, 8 ; hlt  -- drop low 8 bytes, zero high
        let mut e = exec(&[0x66, 0x0f, 0x73, 0xd8, 0x08, 0xf4]);
        e.regs.set_xmm(
            0,
            u128::from_le_bytes([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            u128::from_le_bytes([9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0, 0, 0, 0, 0])
        );
        // psrlw xmm0, xmm1 (count 4 in low 64) ; hlt
        let mut e = exec(&[0x66, 0x0f, 0xd1, 0xc1, 0xf4]);
        e.regs.set_xmm(0, 0x8000_0f0f_00ff_0ff0u128);
        e.regs.set_xmm(1, 4);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) & 0xffff, 0x00ff);
        assert_eq!(e.regs.xmm(0) >> 48, 0x0800);
        // psraw xmm0, 15 (sign fill) ; hlt
        let mut e = exec(&[0x66, 0x0f, 0x71, 0xe0, 0x0f, 0xf4]);
        e.regs.set_xmm(0, 0x8000_7fffu128);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) & 0xffff, 0x0000);
        assert_eq!((e.regs.xmm(0) >> 16) & 0xffff, 0xffff);
    }

    #[test]
    fn shufps_shufpd_lane_sources() {
        fn qwords(lo: u64, hi: u64) -> u128 {
            u128::from(lo) | (u128::from(hi) << 64)
        }
        fn dwords(a: u32, b: u32, c: u32, d: u32) -> u128 {
            u128::from(a) | (u128::from(b) << 32) | (u128::from(c) << 64) | (u128::from(d) << 96)
        }
        // shufpd xmm0, xmm0, 1 ; hlt -- swaps the 64-bit halves (the
        // CPython eval-loop stack swap pattern).
        let mut e = exec(&[0x66, 0x0f, 0xc6, 0xc0, 0x01, 0xf4]);
        e.regs.set_xmm(0, qwords(0x4028_7dc8, 0x4007_39c0));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), qwords(0x4007_39c0, 0x4028_7dc8));
        // shufpd xmm0, xmm1, 2 ; hlt -- dst = [a.lo, b.hi].
        let mut e = exec(&[0x66, 0x0f, 0xc6, 0xc1, 0x02, 0xf4]);
        e.regs
            .set_xmm(0, qwords(0x1111_1111_1111_1111, 0x2222_2222_2222_2222));
        e.regs
            .set_xmm(1, qwords(0x3333_3333_3333_3333, 0x4444_4444_4444_4444));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            qwords(0x1111_1111_1111_1111, 0x4444_4444_4444_4444)
        );
        // shufps xmm0, xmm1, 0xe4 ; hlt -- dst = [a0, b1, a2, b3].
        let mut e = exec(&[0x0f, 0xc6, 0xc1, 0xe4, 0xf4]);
        e.regs.set_xmm(0, dwords(10, 11, 12, 13));
        e.regs.set_xmm(1, dwords(20, 21, 22, 23));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), dwords(10, 21, 12, 23));
    }

    #[test]
    fn legacy_batch_a_ops() {
        // shld eax, ebx, 4
        let mut e = exec(&[0x0f, 0xa4, 0xd8, 0x04, 0xf4]);
        e.regs.write(Gpr::Rax, 4, 0x1234_5678);
        e.regs.write(Gpr::Rbx, 4, 0xdead_beef);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x2345_678d);
        assert!(e.regs.flag(FLAG_CF));
        // shrd eax, ebx, 4
        let mut e = exec(&[0x0f, 0xac, 0xd8, 0x04, 0xf4]);
        e.regs.write(Gpr::Rax, 4, 0xdead_beef);
        e.regs.write(Gpr::Rbx, 4, 0x1234_5678);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x8dea_dbee);
        assert!(e.regs.flag(FLAG_CF));
        // shld eax, ebx, cl (cl = 4)
        let mut e = exec(&[0x0f, 0xa5, 0xd8, 0xf4]);
        e.regs.write(Gpr::Rax, 4, 0x1234_5678);
        e.regs.write(Gpr::Rbx, 4, 0xdead_beef);
        e.regs.write(Gpr::Rcx, 1, 4);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x2345_678d);
        // stc; lahf -> AH bit0 (CF) plus reserved bit1
        let mut e = exec(&[0xf9, 0x9e, 0xf4]);
        e.run(4).unwrap();
        assert_eq!((e.regs.read(Gpr::Rax, 2) >> 8) & 0xff, 0x03);
        // sahf: AH=0x40 sets ZF only
        let mut e = exec(&[0x9f, 0xf4]);
        e.regs.write(Gpr::Rax, 2, 0x4000);
        e.run(4).unwrap();
        assert!(e.regs.flag(FLAG_ZF));
        assert!(!e.regs.flag(FLAG_CF));
        // loop: ecx=3; nop; loop nop
        let mut e = exec(&[0xb9, 3, 0, 0, 0, 0x90, 0xe2, 0xfd, 0xf4]);
        e.run(20).unwrap();
        assert_eq!(e.regs.read(Gpr::Rcx, 4), 0);
        // enter 0x20,0 ; leave  -- rbp/rsp restored
        let mut e = exec(&[0xc8, 0x20, 0x00, 0x00, 0xc9, 0xf4]);
        e.regs.write(Gpr::Rsp, 8, 0x8000);
        e.regs.write(Gpr::Rbp, 8, 0x4141_4141_4141_4141);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rbp, 8), 0x4141_4141_4141_4141);
        assert_eq!(e.regs.read(Gpr::Rsp, 8), 0x8000);
        // pop qword ptr [rbx] after push rax (=42; rbx points into memory)
        let mut e = exec(&[
            0x48, 0xc7, 0xc0, 0x2a, 0x00, 0x00, 0x00, // mov rax, 42
            0x50, // push rax
            0x8f, 0x03, // pop qword ptr [rbx]
            0x8b, 0x03, // mov eax, [rbx]
            0xf4,
        ]);
        e.regs.write(Gpr::Rsp, 8, 0x8000);
        e.regs.write(Gpr::Rbx, 8, 0x9000);
        e.run(8).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 42);
        // aam 10 / aad 10
        let mut e = exec(&[0xb8, 0x4d, 0x00, 0x00, 0x00, 0xd4, 0x0a, 0xf4]);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 2), 0x0707);
        let mut e = exec(&[0xb8, 0x07, 0x07, 0x00, 0x00, 0xd5, 0x0a, 0xf4]);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 2), 0x004d);
        // popcnt eax, ebx
        let mut e = exec(&[0xf3, 0x0f, 0xb8, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0xdead_beef);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 24);
        assert!(!e.regs.flag(FLAG_CF));
        // int3 raises the breakpoint trap error
        let mut e = exec(&[0xcc, 0xf4]);
        assert!(matches!(
            e.run(4),
            Err(NexError::Other(ref m)) if m.contains("breakpoint")
        ));
    }

    #[test]
    fn batch_b_sse_ops() {
        fn dwords(a: u32, b: u32, c: u32, d: u32) -> u128 {
            u128::from(a) | (u128::from(b) << 32) | (u128::from(c) << 64) | (u128::from(d) << 96)
        }
        fn qwords(lo: u64, hi: u64) -> u128 {
            u128::from(lo) | (u128::from(hi) << 64)
        }
        fn dval(x: f64) -> u64 {
            x.to_bits()
        }
        // movmskps eax, xmm1
        let mut e = exec(&[0x0f, 0x50, 0xc1, 0xf4]);
        e.regs
            .set_xmm(1, dwords(0x8000_0000, 0, 0xffff_ffff, 0x7fff_ffff));
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b0101);
        // movmskpd eax, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x50, 0xc1, 0xf4]);
        e.regs.set_xmm(1, qwords(0x8000_0000_0000_0000, 0));
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b01);
        // pextrw eax, xmm1, 2
        let mut e = exec(&[0x66, 0x0f, 0xc5, 0xc1, 0x02, 0xf4]);
        e.regs.set_xmm(
            1,
            u128::from(0x1111u128) | (0x2222u128 << 16) | (0x3333u128 << 32) | (0x4444u128 << 48),
        );
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x3333);
        // pinsrw xmm0, ebx, 1
        let mut e = exec(&[0x66, 0x0f, 0xc4, 0xc3, 0x01, 0xf4]);
        e.regs.set_xmm(0, dwords(0x0002_0001, 0x0004_0003, 0, 0));
        e.regs.write(Gpr::Rbx, 4, 0x9999);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) & 0xffff_ffff, 0x9999_0001);
        // movsldup xmm0, xmm1
        let mut e = exec(&[0xf3, 0x0f, 0x12, 0xc1, 0xf4]);
        e.regs.set_xmm(1, dwords(10, 11, 12, 13));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), dwords(10, 10, 12, 12));
        // movshdup xmm0, xmm1
        let mut e = exec(&[0xf3, 0x0f, 0x16, 0xc1, 0xf4]);
        e.regs.set_xmm(1, dwords(10, 11, 12, 13));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), dwords(11, 11, 13, 13));
        // movddup xmm0, xmm1
        let mut e = exec(&[0xf2, 0x0f, 0x12, 0xc1, 0xf4]);
        e.regs.set_xmm(1, qwords(0x1122_3344_5566_7788, 0x99));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            qwords(0x1122_3344_5566_7788, 0x1122_3344_5566_7788)
        );
        // haddpd xmm0, xmm1  ([1.5,2.5] + [3,4] -> [4,7])
        let mut e = exec(&[0x66, 0x0f, 0x7c, 0xc1, 0xf4]);
        e.regs.set_xmm(0, qwords(dval(1.5), dval(2.5)));
        e.regs.set_xmm(1, qwords(dval(3.0), dval(4.0)));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), qwords(dval(4.0), dval(7.0)));
        // addsubpd xmm0, xmm1  ([5,1] -/+ [2,3] -> [3,4])
        let mut e = exec(&[0x66, 0x0f, 0xd0, 0xc1, 0xf4]);
        e.regs.set_xmm(0, qwords(dval(5.0), dval(1.0)));
        e.regs.set_xmm(1, qwords(dval(2.0), dval(3.0)));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), qwords(dval(3.0), dval(4.0)));
        // pshuflw xmm0, xmm1, 0xe4 (low words shuffled, high preserved)
        let mut e = exec(&[0xf3, 0x0f, 0x70, 0xc1, 0xe4, 0xf4]);
        let words: u128 = (10u128)
            | (11u128 << 16)
            | (12u128 << 32)
            | (13u128 << 48)
            | (14u128 << 64)
            | (15u128 << 80)
            | (16u128 << 96)
            | (17u128 << 112);
        e.regs.set_xmm(1, words);
        e.run(4).unwrap();
        let low = (10u128) | (11u128 << 16) | (12u128 << 32) | (13u128 << 48);
        assert_eq!(e.regs.xmm(0), low | (words & (!0u128 << 64)));
        // pshufw xmm0, xmm1, 0xe4 (MMX: low 64 only, high zeroed)
        let mut e = exec(&[0x0f, 0x70, 0xc1, 0xe4, 0xf4]);
        e.regs.set_xmm(1, words);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), low);
        // rcl eax, 1 with CF=0: 0x8000_0000 -> 0, CF=1
        let mut e = exec(&[0xd1, 0xd0, 0xf4]);
        e.regs.write(Gpr::Rax, 4, 0x8000_0000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0);
        assert!(e.regs.flag(FLAG_CF));
        // stc; rcr eax, 1 with eax=0 -> 0x8000_0000, CF=0
        let mut e = exec(&[0xf9, 0xd1, 0xd8, 0xf4]);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x8000_0000);
        assert!(!e.regs.flag(FLAG_CF));
        // ldmxcsr [rbx] / stmxcsr [rbx+4] round-trip
        let mut e = exec(&[
            0xbb, 0x00, 0x18, 0x00, 0x00, // mov ebx, 0x1800
            0x0f, 0xae, 0x13, // ldmxcsr [rbx]
            0x0f, 0xae, 0x5b, 0x04, // stmxcsr [rbx+4]
            0xf4,
        ]);
        e.mem.write_u32(0x1800, 0x1f83).unwrap();
        e.run(6).unwrap();
        assert_eq!(e.mem.read_u32(0x1804).unwrap(), 0x1f83);
        // rdrand eax sets CF
        let mut e = exec(&[0x0f, 0xc7, 0xf0, 0xf4]);
        e.run(4).unwrap();
        assert!(e.regs.flag(FLAG_CF));
        // rdtsc as first instruction: eax = 1 * 1_000_000
        let mut e = exec(&[0x0f, 0x31, 0xf4]);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 1_000_000);
        assert_eq!(e.regs.read(Gpr::Rdx, 4), 0);
    }

    #[test]
    fn batch_c_ssse3_sse41_ops() {
        fn words8(w: [u16; 8]) -> u128 {
            let mut out = 0u128;
            for (i, v) in w.iter().enumerate() {
                out |= u128::from(*v) << (i * 16);
            }
            out
        }
        fn dwords4(d: [u32; 4]) -> u128 {
            let mut out = 0u128;
            for (i, v) in d.iter().enumerate() {
                out |= u128::from(*v) << (i * 32);
            }
            out
        }
        fn qwords2(lo: u64, hi: u64) -> u128 {
            u128::from(lo) | (u128::from(hi) << 64)
        }
        // phaddw xmm0, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x01, 0xc1, 0xf4]);
        e.regs.set_xmm(0, words8([1, 2, 3, 4, 5, 6, 7, 8]));
        e.regs.set_xmm(1, words8([10, 20, 30, 40, 50, 60, 70, 80]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), words8([3, 7, 30, 70, 11, 15, 110, 150]));
        // phsubd xmm0, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x06, 0xc1, 0xf4]);
        e.regs.set_xmm(0, dwords4([10, 3, 7, 2]));
        e.regs.set_xmm(1, dwords4([1, 2, 4, 9]));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            dwords4([7, 5, (-1i32) as u32, (-5i32) as u32])
        );
        // pmaddubsw xmm0, xmm1 (a bytes all 2, b bytes [3,-1] repeating)
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x04, 0xc1, 0xf4]);
        e.regs.set_xmm(0, u128::from_le_bytes([2u8; 16]));
        let mut bbytes = [0u8; 16];
        for i in (0..16).step_by(2) {
            bbytes[i] = 3;
            bbytes[i + 1] = 0xff;
        }
        e.regs.set_xmm(1, u128::from_le_bytes(bbytes));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), words8([4; 8]));
        // psignw xmm0, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x09, 0xc1, 0xf4]);
        e.regs
            .set_xmm(0, words8([5, 0xfff9, 9, 0x8000, 1, 2, 3, 4]));
        e.regs
            .set_xmm(1, words8([0x8000, 0, 0x8000, 0x8000, 0x8000, 0, 0x8000, 0]));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            words8([0xfffb, 0xfff9, 0xfff7, 0x7fff, 0xffff, 2, 0xfffd, 4])
        );
        // pmulhrsw xmm0, xmm1 (all words 0x4000 -> 0x2000)
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x0b, 0xc1, 0xf4]);
        e.regs.set_xmm(0, words8([0x4000; 8]));
        e.regs.set_xmm(1, words8([0x4000; 8]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), words8([0x2000; 8]));
        // ptest xmm0, xmm1: disjoint nonzero lanes -> CF=1, ZF=0
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x17, 0xc1, 0xf4]);
        e.regs.set_xmm(0, dwords4([1, 0, 0, 0]));
        e.regs.set_xmm(1, dwords4([0, 1, 0, 0]));
        e.run(4).unwrap();
        assert!(e.regs.flag(FLAG_CF));
        assert!(!e.regs.flag(FLAG_ZF));
        // pmovsxbd xmm0, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x21, 0xc1, 0xf4]);
        e.regs.set_xmm(0, 0);
        e.regs.set_xmm(
            1,
            u128::from(0x80u128) | (0x7fu128 << 8) | (0xffu128 << 16) | (0x01u128 << 24),
        );
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), dwords4([0xffffff80, 0x7f, 0xffffffff, 1]));
        // pmovzxwq xmm0, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x34, 0xc1, 0xf4]);
        e.regs
            .set_xmm(1, u128::from(0x1234u128) | (0xabcdu128 << 16));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), qwords2(0x1234, 0xabcd));
        // phminposuw xmm0, xmm1
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x41, 0xc1, 0xf4]);
        e.regs.set_xmm(1, words8([5, 3, 9, 3, 7, 1, 8, 2]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u64, 0x50001);
        // mpsadbw xmm0, xmm1, 8 (imm&7=0): |10-1|*4 = 36 per half
        let mut e = exec(&[0x66, 0x0f, 0x38, 0x42, 0xc1, 0x08, 0xf4]);
        e.regs.set_xmm(0, u128::from_le_bytes([10u8; 16]));
        e.regs.set_xmm(1, u128::from_le_bytes([1u8; 16]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), 36u128 | (36u128 << 64));
        // blendps xmm0, xmm1, 0b0101
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x0c, 0xc1, 0x05, 0xf4]);
        e.regs.set_xmm(0, dwords4([1, 2, 3, 4]));
        e.regs.set_xmm(1, dwords4([10, 20, 30, 40]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), dwords4([10, 2, 30, 4]));
        // pblendw xmm0, xmm1, 0xaa
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x0e, 0xc1, 0xaa, 0xf4]);
        e.regs.set_xmm(0, words8([1, 2, 3, 4, 5, 6, 7, 8]));
        e.regs.set_xmm(1, words8([11, 12, 13, 14, 15, 16, 17, 18]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), words8([1, 12, 3, 14, 5, 16, 7, 18]));
        // palignr xmm0, xmm1, 8
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x08, 0xf4]);
        e.regs.set_xmm(
            0,
            u128::from_le_bytes([
                16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
            ]),
        );
        e.regs.set_xmm(
            1,
            u128::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0).to_le_bytes(),
            [8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23]
        );
        // pextrb ecx, xmm0, 3
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x14, 0xc1, 0x03, 0xf4]);
        e.regs.set_xmm(
            0,
            u128::from(0x10u128) | (0x22u128 << 8) | (0x33u128 << 16) | (0x44u128 << 24),
        );
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rcx, 1), 0x44);
        // pinsrb xmm0, ebx, 2
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x20, 0xc3, 0x02, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x1ab);
        e.run(4).unwrap();
        assert_eq!((e.regs.xmm(0) >> 16) & 0xff, 0xab);
        // insertps xmm0, xmm1, 0x52 (src lane1 -> dst lane2, zero others)
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x21, 0xc1, 0x52, 0xf4]);
        e.regs.set_xmm(0, dwords4([9, 9, 9, 9]));
        e.regs.set_xmm(1, dwords4([10, 20, 30, 40]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), dwords4([0, 0, 20, 0]));
        // roundps xmm0, xmm1, 1 (floor)
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x08, 0xc1, 0x01, 0xf4]);
        let f = |x: f32| u128::from(x.to_bits());
        e.regs.set_xmm(
            1,
            f(1.5) | (f(-1.5) << 32) | (f(2.9) << 64) | (f(-2.9) << 96),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            f(1.0) | (f(-2.0) << 32) | (f(2.0) << 64) | (f(-3.0) << 96)
        );
        // dpps xmm0, xmm1, 0xf1
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x40, 0xc1, 0xf1, 0xf4]);
        e.regs
            .set_xmm(0, f(1.0) | (f(2.0) << 32) | (f(3.0) << 64) | (f(4.0) << 96));
        e.regs.set_xmm(
            1,
            f(10.0) | (f(20.0) << 32) | (f(30.0) << 64) | (f(40.0) << 96),
        );
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), f(300.0));
        // movbe eax, [rbx]
        let mut e = exec(&[
            0xbb, 0x00, 0x18, 0x00, 0x00, // mov ebx, 0x1800
            0x0f, 0x38, 0xf0, 0x03, // movbe eax, [rbx]
            0xf4,
        ]);
        e.mem.write_u32(0x1800, 0x1234_5678).unwrap();
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x7856_3412);
        // stc; adcx eax, ebx (0xffffffff + 1 + CF -> 1, CF=1)
        let mut e = exec(&[0xf9, 0x66, 0x0f, 0x38, 0xf6, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rax, 4, 0xffff_ffff);
        e.regs.write(Gpr::Rbx, 4, 1);
        e.run(6).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 1);
        assert!(e.regs.flag(FLAG_CF));
    }

    #[test]
    fn batch_d_crypto_ops() {
        // FIPS-197 AES-128 example vectors (generated independently).
        const KEYS: [[u8; 16]; 11] = [
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            [
                214, 170, 116, 253, 210, 175, 114, 250, 218, 166, 120, 241, 214, 171, 118, 254,
            ],
            [
                182, 146, 207, 11, 100, 61, 189, 241, 190, 155, 197, 0, 104, 48, 179, 254,
            ],
            [
                182, 255, 116, 78, 210, 194, 201, 191, 108, 89, 12, 191, 4, 105, 191, 65,
            ],
            [
                71, 247, 247, 188, 149, 53, 62, 3, 249, 108, 50, 188, 253, 5, 141, 253,
            ],
            [
                60, 170, 163, 232, 169, 159, 157, 235, 80, 243, 175, 87, 173, 246, 34, 170,
            ],
            [
                94, 57, 15, 125, 247, 166, 146, 150, 167, 85, 61, 193, 10, 163, 31, 107,
            ],
            [
                20, 249, 112, 26, 227, 95, 226, 140, 68, 10, 223, 77, 78, 169, 192, 38,
            ],
            [
                71, 67, 135, 53, 164, 28, 101, 185, 224, 22, 186, 244, 174, 191, 122, 210,
            ],
            [
                84, 153, 50, 209, 240, 133, 87, 104, 16, 147, 237, 156, 190, 44, 151, 78,
            ],
            [
                19, 17, 29, 127, 227, 148, 74, 23, 243, 7, 167, 139, 77, 43, 48, 197,
            ],
        ];
        const PT: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        const CT: [u8; 16] = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        fn xor128(a: [u8; 16], b: [u8; 16]) -> u128 {
            let mut out = [0u8; 16];
            for i in 0..16 {
                out[i] = a[i] ^ b[i];
            }
            u128::from_le_bytes(out)
        }
        // Single AESENC round: (pt ^ k0) with k1 -> FIPS round-1 state.
        let mut e = exec(&[0x66, 0x0f, 0x38, 0xdc, 0xc1, 0xf4]);
        e.regs.set_xmm(0, xor128(PT, KEYS[0]));
        e.regs.set_xmm(1, u128::from_le_bytes(KEYS[1]));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0).to_le_bytes(),
            [
                137, 216, 16, 232, 133, 90, 206, 104, 45, 24, 67, 216, 203, 18, 143, 228
            ]
        );
        // Full encryption: 9x AESENC + AESENCLAST.
        let mut prog = [0u8; 32];
        prog[0..5].copy_from_slice(&[0x66, 0x0f, 0x38, 0xdc, 0xc1]);
        prog[16..21].copy_from_slice(&[0x66, 0x0f, 0x38, 0xdd, 0xc1]);
        let mut e = exec(&prog);
        e.regs.set_xmm(0, xor128(PT, KEYS[0]));
        for r in 1..=9 {
            e.regs.set_xmm(1, u128::from_le_bytes(KEYS[r]));
            e.regs.rip = 0x1000;
            e.step().unwrap();
        }
        e.regs.set_xmm(1, u128::from_le_bytes(KEYS[10]));
        e.regs.rip = 0x1010;
        e.step().unwrap();
        assert_eq!(e.regs.xmm(0).to_le_bytes(), CT);
        // Full decryption: xor k10, 9x AESDEC with AESIMC keys, AESDECLAST.
        let mut prog = [0u8; 48];
        prog[0..5].copy_from_slice(&[0x66, 0x0f, 0x38, 0xdb, 0xc1]); // aesimc xmm0,xmm1
        prog[16..21].copy_from_slice(&[0x66, 0x0f, 0x38, 0xde, 0xc1]); // aesdec xmm0,xmm1
        prog[32..37].copy_from_slice(&[0x66, 0x0f, 0x38, 0xdf, 0xc1]); // aesdeclast xmm0,xmm1
        let mut e = exec(&prog);
        let mut state = xor128(CT, KEYS[10]);
        for r in (1..=9).rev() {
            e.regs.set_xmm(1, u128::from_le_bytes(KEYS[r]));
            e.regs.rip = 0x1000;
            e.step().unwrap();
            let dw = e.regs.xmm(0);
            e.regs.set_xmm(0, state);
            e.regs.set_xmm(1, dw);
            e.regs.rip = 0x1010;
            e.step().unwrap();
            state = e.regs.xmm(0);
        }
        e.regs.set_xmm(0, state);
        e.regs.set_xmm(1, u128::from_le_bytes(KEYS[0]));
        e.regs.rip = 0x1020;
        e.step().unwrap();
        assert_eq!(e.regs.xmm(0).to_le_bytes(), PT);
        // AESKEYGENASSIST xmm0, xmm1, 0x01 on k0: dword3 = temp vector.
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0xdf, 0xc1, 0x01, 0xf4]);
        e.regs.set_xmm(1, u128::from_le_bytes(KEYS[0]));
        e.run(4).unwrap();
        let out = e.regs.xmm(0).to_le_bytes();
        assert_eq!(&out[..12], &KEYS[0][..12]);
        assert_eq!(&out[12..], &[0xd6, 0xab, 0x76, 0xfe]);
        // PCLMULQDQ xmm0, xmm1, 0: clmul(0xb, 0xd) = 0x7f.
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x00, 0xf4]);
        e.regs.set_xmm(0, 0xb);
        e.regs.set_xmm(1, 0xd);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), 0x7f);
        // PCLMULQDQ imm 0x11: high lanes.
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x11, 0xf4]);
        e.regs.set_xmm(0, 0xb << 64);
        e.regs.set_xmm(1, 0xd << 64);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), 0x7f);
    }

    #[test]
    fn batch_e_vex_ops() {
        fn words16(w: [u16; 16]) -> [u8; 32] {
            let mut out = [0u8; 32];
            for (i, v) in w.iter().enumerate() {
                out[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
            }
            out
        }
        // vpaddw xmm0, xmm1, xmm2 (128-bit)
        let mut e = exec(&[0xc5, 0xf5, 0xfd, 0xc2, 0xf4]);
        e.regs.set_xmm(
            1,
            u128::from(1u128)
                | (2u128 << 16)
                | (3u128 << 32)
                | (4u128 << 48)
                | (5u128 << 64)
                | (6u128 << 80)
                | (7u128 << 96)
                | (8u128 << 112),
        );
        e.regs.set_xmm(
            2,
            u128::from(10u128)
                | (20u128 << 16)
                | (30u128 << 32)
                | (40u128 << 48)
                | (50u128 << 64)
                | (60u128 << 80)
                | (70u128 << 96)
                | (80u128 << 112),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            u128::from(11u128)
                | (22u128 << 16)
                | (33u128 << 32)
                | (44u128 << 48)
                | (55u128 << 64)
                | (66u128 << 80)
                | (77u128 << 96)
                | (88u128 << 112)
        );
        // vpaddw ymm0, ymm1, ymm2 (256-bit)
        let mut e = exec(&[0xc4, 0xe1, 0x75, 0xfd, 0xc2, 0xf4]);
        e.regs.write_ymm(
            1,
            &words16([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]),
        );
        e.regs.write_ymm(
            2,
            &words16([16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1]),
        );
        e.run(4).unwrap();
        assert_eq!(e.regs.read_ymm(0), words16([17; 16]));
        // vpsrad xmm0, xmm1, 4
        let mut e = exec(&[0xc5, 0xf5, 0x72, 0xe0, 0x04, 0xf4]);
        e.regs.set_xmm(
            1,
            u128::from(0x8000_0000u128)
                | (0x7fff_ffffu128 << 32)
                | (0xffff_ffffu128 << 64)
                | (0x0000_0010u128 << 96),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            u128::from(0xf800_0000u128)
                | (0x07ff_ffffu128 << 32)
                | (0xffff_ffffu128 << 64)
                | (0x0000_0001u128 << 96)
        );
        // vshufps xmm0, xmm1, xmm2, 0xe4
        let mut e = exec(&[0xc5, 0xf0, 0xc6, 0xc2, 0xe4, 0xf4]);
        e.regs.set_xmm(
            1,
            u128::from(1u128) | (2u128 << 32) | (3u128 << 64) | (4u128 << 96),
        );
        e.regs.set_xmm(
            2,
            u128::from(10u128) | (20u128 << 32) | (30u128 << 64) | (40u128 << 96),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            u128::from(1u128) | (20u128 << 32) | (3u128 << 64) | (40u128 << 96)
        );
        // vbroadcastss ymm0, [rbx]
        let mut e = exec(&[0xc4, 0xe2, 0x7d, 0x18, 0x03, 0xf4]);
        e.regs.write(Gpr::Rbx, 8, 0x1800);
        e.mem.write_u32(0x1800, 0x1122_3344).unwrap();
        e.run(4).unwrap();
        for lane in e.regs.read_ymm(0).chunks_exact(4) {
            assert_eq!(u32::from_le_bytes(lane.try_into().unwrap()), 0x1122_3344);
        }
        // vperm2i128 ymm0, ymm1, ymm2, 0x20 -> [a_lo, b_lo]
        let mut e = exec(&[0xc4, 0xe3, 0x75, 0x46, 0xc2, 0x20, 0xf4]);
        let mut a1 = [0u8; 32];
        a1[..16].copy_from_slice(&0xaau128.to_le_bytes());
        a1[16..].copy_from_slice(&0xbbu128.to_le_bytes());
        let mut a2 = [0u8; 32];
        a2[..16].copy_from_slice(&0xccu128.to_le_bytes());
        a2[16..].copy_from_slice(&0xddu128.to_le_bytes());
        e.regs.write_ymm(1, &a1);
        e.regs.write_ymm(2, &a2);
        e.run(4).unwrap();
        let out = e.regs.read_ymm(0);
        assert_eq!(u128::from_le_bytes(out[..16].try_into().unwrap()), 0xaa);
        assert_eq!(u128::from_le_bytes(out[16..].try_into().unwrap()), 0xcc);
        // vaddsd xmm0, xmm1, xmm2 (upper bits merged from xmm1)
        let mut e = exec(&[0xc5, 0xf3, 0x58, 0xc2, 0xf4]);
        e.regs
            .set_xmm(1, u128::from(1.5f64.to_bits()) | (0xdead_beefu128 << 64));
        e.regs.set_xmm(2, u128::from(2.25f64.to_bits()));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u64, 3.75f64.to_bits());
        assert_eq!(e.regs.xmm(0) >> 64, 0xdead_beef);
        // vmovmskps eax, ymm1
        let mut e = exec(&[0xc4, 0xe1, 0x7c, 0x50, 0xc1, 0xf4]);
        let signs = [true, false, true, false, true, true, false, false];
        let mut v = [0u8; 32];
        for (i, s) in signs.iter().enumerate() {
            if *s {
                v[i * 4 + 3] = 0x80;
            }
        }
        e.regs.write_ymm(1, &v);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x35);
    }

    #[test]
    fn batch_f_bmi_fma_perm_ops() {
        // blsi eax, ebx (ebx=0b101000 -> 0b1000)
        let mut e = exec(&[0xc4, 0xe2, 0x78, 0xf3, 0xdb, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0b101000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b1000);
        // blsmsk eax, ebx (-> 0b111)
        let mut e = exec(&[0xc4, 0xe2, 0x78, 0xf3, 0xd3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0b101000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b111);
        // blsr eax, ebx (-> 0b100000)
        let mut e = exec(&[0xc4, 0xe2, 0x78, 0xf3, 0xcb, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0b101000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b100000);
        // bzhi eax, ebx, ecx (ecx=5 -> keep bits 0..=5)
        let mut e = exec(&[0xc4, 0xe2, 0x70, 0xf5, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0xffff_ffff);
        e.regs.write(Gpr::Rcx, 4, 5);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x3f);
        // bextr eax, ebx, ecx (index 4, len 6)
        let mut e = exec(&[0xc4, 0xe2, 0x70, 0xf7, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x1234_5678);
        e.regs.write(Gpr::Rcx, 4, 4 | (6 << 8));
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x27);
        // mulx eax (hi=vvvv), ebx (lo=reg, also multiplicand), ebx (src):
        // 0x10001 * 0x10001 = 0x1_0002_0001
        let mut e = exec(&[0xc4, 0xe2, 0x7b, 0xf6, 0xdb, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x1_0001);
        e.regs.write(Gpr::Rax, 4, 0xffff);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 1);
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0x2_0001);
        // shlx eax, ebx, ecx (count 4)
        let mut e = exec(&[0xc4, 0xe2, 0x71, 0xf7, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x1234_5678);
        e.regs.write(Gpr::Rcx, 4, 4);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x2345_6780);
        // rorx eax, ebx, 8
        let mut e = exec(&[0xc4, 0xe3, 0x7d, 0xf0, 0xc3, 0x08, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x1234_5678);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x7812_3456);
        // pdep eax, ecx (mask 0b1011), ebx (src 0b1101) -> 0b1001
        let mut e = exec(&[0xc4, 0xe2, 0x73, 0xf5, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0b1101);
        e.regs.write(Gpr::Rcx, 4, 0b1011);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b1001);
        // pext eax, ecx (mask 0b1011), ebx (src 0b1101) -> 0b101
        let mut e = exec(&[0xc4, 0xe2, 0x72, 0xf5, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0b1101);
        e.regs.write(Gpr::Rcx, 4, 0b1011);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0b101);
        // lzcnt eax, ebx
        let mut e = exec(&[0xf3, 0x0f, 0xbd, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x000f_0000);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 12);
        assert!(!e.regs.flag(FLAG_ZF));
        // vfmadd213ps xmm0, xmm1, xmm2: dest = xmm1*xmm0 + xmm2
        let mut e = exec(&[0xc4, 0xe2, 0x71, 0xa6, 0xc2, 0xf4]);
        let f = |x: f32| u128::from(x.to_bits());
        e.regs.set_xmm(
            0,
            f(10.0) | (f(20.0) << 32) | (f(30.0) << 64) | (f(40.0) << 96),
        );
        e.regs
            .set_xmm(1, f(2.0) | (f(3.0) << 32) | (f(4.0) << 64) | (f(5.0) << 96));
        e.regs.set_xmm(
            2,
            f(100.0) | (f(200.0) << 32) | (f(300.0) << 64) | (f(400.0) << 96),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            f(120.0) | (f(260.0) << 32) | (f(420.0) << 64) | (f(600.0) << 96)
        );
        // vfmadd132ss xmm0, xmm1, xmm2: dest = xmm0*xmm2 + xmm1 (scalar)
        let mut e = exec(&[0xc4, 0xe2, 0x71, 0x97, 0xc2, 0xf4]);
        e.regs
            .set_xmm(0, u128::from(1.5f32.to_bits()) | (0xdead_beefu128 << 64));
        e.regs.set_xmm(1, u128::from(2.0f32.to_bits()));
        e.regs.set_xmm(2, u128::from(3.0f32.to_bits()));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u32, 6.5f32.to_bits());
        assert_eq!(e.regs.xmm(0) >> 64, 0xdead_beef);
        // vpermps ymm0, ymm1, ymm2
        let mut e = exec(&[0xc4, 0xe2, 0x75, 0x16, 0xc2, 0xf4]);
        let mut idx = [0u8; 32];
        for (i, v) in [7u32, 0, 5, 2, 6, 1, 4, 3].iter().enumerate() {
            idx[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut src = [0u8; 32];
        for i in 0..8u32 {
            src[(i * 4) as usize..(i * 4 + 4) as usize].copy_from_slice(&(i * 10).to_le_bytes());
        }
        e.regs.write_ymm(1, &idx);
        e.regs.write_ymm(2, &src);
        e.run(4).unwrap();
        let out = e.regs.read_ymm(0);
        let got: Vec<u32> = (0..8)
            .map(|i| u32::from_le_bytes(out[i * 4..i * 4 + 4].try_into().unwrap()))
            .collect();
        assert_eq!(got, vec![70, 0, 50, 20, 60, 10, 40, 30]);
        // vpermq ymm0, ymm2, 0x1b (reverse qwords)
        let mut e = exec(&[0xc4, 0xe3, 0x7d, 0x00, 0xc2, 0x1b, 0xf4]);
        let mut src = [0u8; 32];
        for i in 0..4u64 {
            src[(i * 8) as usize..(i * 8 + 8) as usize]
                .copy_from_slice(&((i + 1) * 10).to_le_bytes());
        }
        e.regs.write_ymm(2, &src);
        e.run(4).unwrap();
        let out = e.regs.read_ymm(0);
        let got: Vec<u64> = (0..4)
            .map(|i| u64::from_le_bytes(out[i * 8..i * 8 + 8].try_into().unwrap()))
            .collect();
        assert_eq!(got, vec![40, 30, 20, 10]);
        // port io faults
        let mut e = exec(&[0xe4, 0x80, 0xf4]);
        assert!(e.run(4).is_err());
    }

    #[test]
    fn batch_g1_vex_legacy_leftovers() {
        // andn eax, ebx, ecx: ~0xff & 0x0f0f = 0x0f00
        let mut e = exec(&[0xc4, 0xe2, 0x78, 0xf2, 0xd9, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0x00ff);
        e.regs.write(Gpr::Rcx, 4, 0x0f0f);
        e.regs.write(Gpr::Rax, 4, 0xffff);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 0x0f00);
        // vaesenc xmm0, xmm1(state), xmm2(k1) -> FIPS-197 round 1
        let mut e = exec(&[0xc4, 0xe2, 0x71, 0xdc, 0xc2, 0xf4]);
        let mut state = [0u8; 16];
        for (i, s) in state.iter_mut().enumerate() {
            *s = (i as u8) * 0x10;
        }
        e.regs.set_xmm(1, u128::from_le_bytes(state));
        e.regs.set_xmm(
            2,
            u128::from_le_bytes([
                214, 170, 116, 253, 210, 175, 114, 250, 218, 166, 120, 241, 214, 171, 118, 254,
            ]),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0).to_le_bytes(),
            [
                137, 216, 16, 232, 133, 90, 206, 104, 45, 24, 67, 216, 203, 18, 143, 228
            ]
        );
        // vpcmpgtb ymm0, ymm1, ymm2: 5 > 3 in every byte lane
        let mut e = exec(&[0xc4, 0xe2, 0x75, 0x66, 0xc2, 0xf4]);
        e.regs.write_ymm(1, &[5u8; 32]);
        e.regs.write_ymm(2, &[3u8; 32]);
        e.run(4).unwrap();
        assert_eq!(e.regs.read_ymm(0), [0xffu8; 32]);
        // vpermilps xmm0, xmm1, 0x1b (reverse dwords)
        let mut e = exec(&[0xc4, 0xe3, 0x71, 0x04, 0xc1, 0x1b, 0xf4]);
        e.regs
            .set_xmm(1, 10u128 | (20u128 << 32) | (30u128 << 64) | (40u128 << 96));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            40u128 | (30u128 << 32) | (20u128 << 64) | (10u128 << 96)
        );
        // vpermilps xmm0, xmm1, xmm2 (index vector [3,2,1,0])
        let mut e = exec(&[0xc4, 0xe2, 0x71, 0x0c, 0xc2, 0xf4]);
        e.regs
            .set_xmm(1, 10u128 | (20u128 << 32) | (30u128 << 64) | (40u128 << 96));
        e.regs.set_xmm(2, 3u128 | (2u128 << 32) | (1u128 << 64));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            40u128 | (30u128 << 32) | (20u128 << 64) | (10u128 << 96)
        );
        // vpalignr xmm0, xmm1, xmm2, 5
        let mut e = exec(&[0xc4, 0xe3, 0x71, 0x0f, 0xc2, 0x05, 0xf4]);
        let mut lo = [0u8; 16];
        let mut hi = [0u8; 16];
        for i in 0..16 {
            lo[i] = i as u8;
            hi[i] = 16 + i as u8;
        }
        e.regs.set_xmm(1, u128::from_le_bytes(lo));
        e.regs.set_xmm(2, u128::from_le_bytes(hi));
        e.run(4).unwrap();
        let out = e.regs.xmm(0).to_le_bytes();
        assert_eq!(&out[..11], &[21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31]);
        assert_eq!(&out[11..], &[0, 1, 2, 3, 4]);
        // vtestps xmm1, xmm3: disjoint masks -> ZF=1, PF=0; overlap -> PF=1
        let mut e = exec(&[0xc4, 0xe2, 0x78, 0x0e, 0xcb, 0xf4]);
        e.regs.set_xmm(1, 0xf0);
        e.regs.set_xmm(3, 0x0f);
        e.run(4).unwrap();
        assert!(e.regs.flag(FLAG_ZF));
        assert!(!e.regs.flag(FLAG_PF));
        let mut e = exec(&[0xc4, 0xe2, 0x78, 0x0e, 0xcb, 0xf4]);
        e.regs.set_xmm(1, 0xff);
        e.regs.set_xmm(3, 0xff);
        e.run(4).unwrap();
        assert!(!e.regs.flag(FLAG_ZF));
        assert!(e.regs.flag(FLAG_PF));
        // unpcklpd xmm0, xmm3: qwords [a0, b0]
        let mut e = exec(&[0x66, 0x0f, 0x14, 0xc3, 0xf4]);
        e.regs.set_xmm(0, 1u128 | (2u128 << 64));
        e.regs.set_xmm(3, 3u128 | (4u128 << 64));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0), 1u128 | (3u128 << 64));
        // cvtpi2ps xmm0, mm3 with (5, -2)
        let mut e = exec(&[0x0f, 0x2a, 0xc3, 0xf4]);
        e.regs.set_xmm(3, 5u128 | (0xffff_fffeu128 << 32));
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            u128::from(5.0f32.to_bits()) | (u128::from((-2.0f32).to_bits()) << 32)
        );
        // vpinsrw xmm0, xmm1, ebx, 2
        let mut e = exec(&[0xc4, 0xe1, 0x71, 0xc4, 0xc3, 0x02, 0xf4]);
        e.regs.set_xmm(
            1,
            0xaaaa_aaaa_aaaa_aaaau128 | (0xaaaa_aaaa_aaaa_aaaau128 << 64),
        );
        e.regs.write(Gpr::Rbx, 4, 0x1234);
        e.run(4).unwrap();
        assert_eq!((e.regs.xmm(0) >> 32) as u16, 0x1234);
        // cvttps2dq xmm0, xmm3 (F3 0F 5B): truncates toward zero
        let mut e = exec(&[0xf3, 0x0f, 0x5b, 0xc3, 0xf4]);
        let f = |x: f32| u128::from(x.to_bits());
        e.regs.set_xmm(
            3,
            f(1.9) | (f(-1.9) << 32) | (f(2.5) << 64) | (f(-2.5) << 96),
        );
        e.run(4).unwrap();
        let d = |i: u32| ((e.regs.xmm(0) >> (i * 32)) & 0xffff_ffff) as u32 as i32;
        assert_eq!([d(0), d(1), d(2), d(3)], [1, -1, 2, -2]);
        // x86-mode: arpl ebx, eax (0x63 /r) adds low 16 bits
        let mut image = vec![0u8; 0x1_0000];
        image[0x1000..0x1003].copy_from_slice(&[0x63, 0xc3, 0xf4]);
        let mut e = Executor::new(GuestArch::X86, FlatMemory::from_bytes(0, image));
        e.regs.rip = 0x1000;
        e.regs.write(Gpr::Rbx, 4, 0x1_0005);
        e.regs.write(Gpr::Rax, 4, 0x3);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0x1_0008);
        // x86-mode: bound eax, [ecx] faults outside [lo, hi], passes inside
        let mk_bound = |v: u32| {
            let mut image = vec![0u8; 0x1_0000];
            image[0x1000..0x1003].copy_from_slice(&[0x62, 0x01, 0xf4]);
            let mut e = Executor::new(GuestArch::X86, FlatMemory::from_bytes(0, image));
            e.regs.rip = 0x1000;
            e.regs.write(Gpr::Rax, 4, u64::from(v));
            e.regs.write(Gpr::Rcx, 4, 0x2000);
            e.mem.write(0x2000, &10i32.to_le_bytes()).unwrap();
            e.mem.write(0x2004, &100i32.to_le_bytes()).unwrap();
            e
        };
        assert!(mk_bound(50).run(3).is_ok());
        assert!(mk_bound(500).run(3).is_err());
        // sldt ebx (0F 00 C3): low 16 bits zeroed
        let mut e = exec(&[0x0f, 0x00, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rbx, 4, 0xdead_beef);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rbx, 4), 0xdead_0000);
    }

    #[test]
    fn batch_g2_sha_strings_3dnow() {
        let dw4 = |d: [u32; 4]| -> u128 {
            u128::from(d[0])
                | (u128::from(d[1]) << 32)
                | (u128::from(d[2]) << 64)
                | (u128::from(d[3]) << 96)
        };
        let get4 = |v: u128| -> [u32; 4] {
            [
                v as u32,
                (v >> 32) as u32,
                (v >> 64) as u32,
                (v >> 96) as u32,
            ]
        };
        // sha1rnds4 xmm0, xmm1, 0 (Ch/K0) and imm 2 (Maj/K2)
        let mut e = exec(&[0x0f, 0x3a, 0xcc, 0xc1, 0x00, 0xf4]);
        e.regs
            .set_xmm(0, dw4([0x1032_5476, 0x98ba_dcfe, 0xefcd_ab89, 0x6745_2301]));
        e.regs
            .set_xmm(1, dw4([0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444]));
        e.run(4).unwrap();
        assert_eq!(
            get4(e.regs.xmm(0)),
            [0xc809_7ec1, 0x27a8_d849, 0x459e_e62c, 0x64b5_23d4]
        );
        let mut e = exec(&[0x0f, 0x3a, 0xcc, 0xc1, 0x02, 0xf4]);
        e.regs
            .set_xmm(0, dw4([0x1032_5476, 0x98ba_dcfe, 0xefcd_ab89, 0x6745_2301]));
        e.regs
            .set_xmm(1, dw4([0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444]));
        e.run(4).unwrap();
        assert_eq!(
            get4(e.regs.xmm(0)),
            [0x952f_cf92, 0x7997_1e2c, 0x6f7b_3cfa, 0xe0e5_20ac]
        );
        // sha256rnds2 xmm0(dst in xmm1), xmm2, WK in xmm0:
        // encoding sha256rnds2 xmm1, xmm2 with WK in xmm0.
        let mut e = exec(&[0x0f, 0x38, 0xcb, 0xca, 0xf4]);
        e.regs
            .set_xmm(1, dw4([0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19, 0xa54f_f53a]));
        e.regs
            .set_xmm(2, dw4([0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5]));
        e.regs.set_xmm(0, dw4([0x1111_1111, 0x2222_2222, 0, 0]));
        e.run(4).unwrap();
        assert_eq!(
            get4(e.regs.xmm(1)),
            [0xa2c2_97b2, 0xa494_a8fc, 0x5cd4_7329, 0x9ccd_0e89]
        );
        // sha256msg1 xmm0, xmm1 then sha256msg2 xmm0, xmm2
        let mut e = exec(&[0x0f, 0x38, 0xcc, 0xc1, 0x0f, 0x38, 0xcd, 0xc2, 0xf4]);
        e.regs
            .set_xmm(0, dw4([0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444]));
        e.regs
            .set_xmm(1, dw4([0x5555_5555, 0x6666_6666, 0x7777_7777, 0x1234_5678]));
        e.regs
            .set_xmm(2, dw4([0x2222_2222, 0x3333_3333, 0x4444_4444, 0x5555_5555]));
        e.run(6).unwrap();
        assert_eq!(
            get4(e.regs.xmm(0)),
            [0x8455_5554, 0xcf04_4443, 0xc466_0c39, 0xe433_f90c]
        );
        // sha1msg1 xmm0, xmm1 then sha1msg2 xmm0, xmm2
        let mut e = exec(&[0x0f, 0x38, 0xc9, 0xc1, 0x0f, 0x38, 0xca, 0xc2, 0xf4]);
        e.regs
            .set_xmm(0, dw4([0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444]));
        e.regs
            .set_xmm(1, dw4([0x5555_5555, 0x6666_6666, 0x7777_7777, 0x1234_5678]));
        e.regs
            .set_xmm(2, dw4([0x4444_4444, 0x3333_3333, 0x2222_2222, 0x1111_1111]));
        e.run(6).unwrap();
        assert_eq!(
            get4(e.regs.xmm(0)),
            [0xdddd_dddd, 0xe8a4_603c, 0x2222_2222, 0x8888_8888]
        );
        // pcmpeqstri-style: pcmpeqstri xmm0, xmm1, 0x00 ("hello" vs "hallo")
        let bytes16 = |s: &[u8]| -> u128 {
            let mut b = [0u8; 16];
            b[..s.len()].copy_from_slice(s);
            u128::from_le_bytes(b)
        };
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x61, 0xc1, 0x00, 0xf4]);
        e.regs.set_xmm(0, bytes16(b"xello"));
        e.regs.set_xmm(1, bytes16(b"hallo"));
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rcx, 4), 2);
        // pcmpeqstrm xmm0, xmm1, 0: mask bytes FF at equal positions
        let mut e = exec(&[0x66, 0x0f, 0x3a, 0x60, 0xc1, 0x00, 0xf4]);
        e.regs.set_xmm(0, bytes16(b"hello"));
        e.regs.set_xmm(1, bytes16(b"hallo"));
        e.regs.set_xmm(2, 0xdead);
        e.regs.write(Gpr::Rcx, 4, 5);
        e.regs.write(Gpr::Rdx, 4, 5);
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u8, 0xff);
        assert_eq!((e.regs.xmm(0) >> 8) as u8, 0);
        assert_eq!((e.regs.xmm(0) >> 16) as u8, 0xff);
        assert_eq!((e.regs.xmm(0) >> 24) as u8, 0xff);
        // pfadd mm0, mm1 (0F 0F C1 9E): [1.5,2.5] + [3,4]
        let mut e = exec(&[0x0f, 0x0f, 0xc1, 0x9e, 0xf4]);
        let f = |x: f32| u128::from(x.to_bits());
        e.regs.set_xmm(0, f(1.5) | (f(2.5) << 32));
        e.regs.set_xmm(1, f(3.0) | (f(4.0) << 32));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u32, 4.5f32.to_bits());
        assert_eq!((e.regs.xmm(0) >> 32) as u32, 6.5f32.to_bits());
        // pfcmpge mm0, mm1 (0F 0F C1 90): [2,1] >= [1,2] -> [FF.., 0]
        let mut e = exec(&[0x0f, 0x0f, 0xc1, 0x90, 0xf4]);
        e.regs.set_xmm(0, f(2.0) | (f(1.0) << 32));
        e.regs.set_xmm(1, f(1.0) | (f(2.0) << 32));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u32, 0xffff_ffff);
        assert_eq!((e.regs.xmm(0) >> 32) as u32, 0);
        // pavgusb mm0, mm1 (0F 0F C1 BF): rounded byte average
        let mut e = exec(&[0x0f, 0x0f, 0xc1, 0xbf, 0xf4]);
        e.regs.set_xmm(0, u128::from(0x0a0a_0a0a_0a0a_0a0au64));
        e.regs.set_xmm(1, u128::from(0x1414_1414_1414_1414u64));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u64, 0x0f0f_0f0f_0f0f_0f0f);
        // pswapd mm0, mm1 (0F 0F C1 BB): swap the two dwords
        let mut e = exec(&[0x0f, 0x0f, 0xc1, 0xbb, 0xf4]);
        e.regs.set_xmm(1, u128::from(0x1122_3344_5566_7788u64));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u64, 0x5566_7788_1122_3344);
        // pmulhrw mm0, mm1 (0F 0F C1 B7): signed word multiply high, rounded
        let mut e = exec(&[0x0f, 0x0f, 0xc1, 0xb7, 0xf4]);
        e.regs.set_xmm(0, u128::from(0x0002_ffff_2000_4000u64));
        e.regs.set_xmm(1, u128::from(0x8000_0001_4000_4000u64));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u64, 0xffff_0000_0800_1000);
    }

    #[test]
    fn batch_g3_evex_xop() {
        // vpternlogd xmm0, xmm1, xmm2, 0xC0 -> dst & vvvv
        let mut e = exec(&[0x62, 0xf3, 0x75, 0x08, 0x25, 0xc2, 0xc0, 0xf4]);
        e.regs.set_xmm(0, u128::from_le_bytes([0xf0u8; 16]));
        e.regs.set_xmm(1, u128::from_le_bytes([0xccu8; 16]));
        e.regs.set_xmm(2, u128::from_le_bytes([0x55u8; 16]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0).to_le_bytes(), [0xc0u8; 16]);
        // imm 0xAA -> src (r/m operand)
        let mut e = exec(&[0x62, 0xf3, 0x75, 0x08, 0x25, 0xc2, 0xaa, 0xf4]);
        e.regs.set_xmm(0, u128::from_le_bytes([0xf0u8; 16]));
        e.regs.set_xmm(1, u128::from_le_bytes([0xccu8; 16]));
        e.regs.set_xmm(2, u128::from_le_bytes([0x55u8; 16]));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0).to_le_bytes(), [0x55u8; 16]);
        // vbroadcasti32x4 ymm0, xmm2 (EVEX LL=01)
        let mut e = exec(&[0x62, 0xf2, 0x7d, 0x28, 0x5a, 0xc2, 0xf4]);
        let mut pat = [0u8; 16];
        for (i, b) in pat.iter_mut().enumerate() {
            *b = i as u8;
        }
        e.regs.set_xmm(2, u128::from_le_bytes(pat));
        e.run(4).unwrap();
        let out = e.regs.read_ymm(0);
        assert_eq!(&out[..16], &pat);
        assert_eq!(&out[16..], &pat);
        // vmovups zmm0, [rax] (EVEX LL=10, executes on low 256 bits)
        let mut image = vec![0u8; 0x1_0000];
        image[0x1000..0x1007].copy_from_slice(&[0x62, 0xf1, 0x7c, 0x48, 0x10, 0x00, 0xf4]);
        for i in 0..32u8 {
            image[0x2000 + i as usize] = i;
        }
        let mut e = Executor::new(GuestArch::X64, FlatMemory::from_bytes(0, image));
        e.regs.rip = 0x1000;
        e.regs.write(Gpr::Rax, 8, 0x2000);
        e.run(4).unwrap();
        let out = e.regs.read_ymm(0);
        for i in 0..32u8 {
            assert_eq!(out[i as usize], i);
        }
        // kmovq k1, rax: length-decodes and executes as NOP
        let mut e = exec(&[0xc4, 0xe1, 0xf8, 0x92, 0xc3, 0xf4]);
        e.regs.write(Gpr::Rax, 8, 0x1234);
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 8), 0x1234);
        // XOP form faults with a trap (length-decoded)
        let mut e = exec(&[0x8f, 0xe8, 0xf8, 0x85, 0xc3, 0xf4]);
        assert!(e.run(4).is_err());
    }

    #[test]
    fn batch_g4_x87_completion() {
        // FUCOMPP (DA E9): compare ST0/ST1 and pop twice
        let mut e = exec(&[0xda, 0xe9, 0xf4]);
        e.regs.x87_push(5.0);
        e.regs.x87_push(3.0);
        e.run(4).unwrap();
        assert_ne!(e.regs.x87_status & 0x0100, 0);
        // FCOMPP (DE D9) with equal operands sets C3
        let mut e = exec(&[0xde, 0xd9, 0xf4]);
        e.regs.x87_push(2.0);
        e.regs.x87_push(2.0);
        e.run(4).unwrap();
        assert_ne!(e.regs.x87_status & 0x4000, 0);
        // FCMOVNB ST0, ST2 (DB C2) taken when ST0 > ST1 (FCOM ST1 first)
        let mut e = exec(&[0xd8, 0xd1, 0xdb, 0xc2, 0xf4]);
        e.regs.x87_push(3.0);
        e.regs.x87_push(5.0);
        e.regs.x87_push(7.0);
        e.run(6).unwrap();
        assert_eq!(e.regs.x87_st(0), 3.0);
        // FCMOVNB not taken when ST0 < ST1 (C0 set by FCOM)
        let mut e = exec(&[0xd8, 0xd1, 0xdb, 0xc2, 0xf4]);
        e.regs.x87_push(9.0);
        e.regs.x87_push(5.0);
        e.regs.x87_push(3.0);
        e.run(6).unwrap();
        assert_eq!(e.regs.x87_st(0), 3.0);
        // FPREM1 (D9 F8): IEEE remainder of 7.5 / 2 is -0.5
        let mut e = exec(&[0xd9, 0xf8, 0xf4]);
        e.regs.x87_push(2.0);
        e.regs.x87_push(7.5);
        e.run(4).unwrap();
        assert_eq!(e.regs.x87_st(0), -0.5);
        // FBLD/FBSTP packed BCD round trip for 12345
        let mut image = vec![0u8; 0x1_0000];
        image[0x1000..0x1008].copy_from_slice(&[0xdf, 0x20, 0xdf, 0x31, 0xf4, 0, 0, 0]);
        image[0x2000..0x200a].copy_from_slice(&[0x45, 0x23, 0x01, 0, 0, 0, 0, 0, 0, 0]);
        let mut e = Executor::new(GuestArch::X64, FlatMemory::from_bytes(0, image));
        e.regs.rip = 0x1000;
        e.regs.write(Gpr::Rax, 8, 0x2000);
        e.regs.write(Gpr::Rcx, 8, 0x2010);
        e.run(4).unwrap();
        let mut out = [0u8; 10];
        e.mem.read(0x2010, &mut out).unwrap();
        assert_eq!(out, [0x45, 0x23, 0x01, 0, 0, 0, 0, 0, 0, 0]);
        // FNSTENV (D9 30 with eax base in mod00 rm0="rax" encoded reg=6,rm=0
        // is [rax]): FD 30 would be wrong escape; use D9 30.
        let mut image = vec![0u8; 0x1_0000];
        image[0x1000..0x1003].copy_from_slice(&[0xd9, 0x30, 0xf4]);
        for b in &mut image[0x2000..0x2020] {
            *b = 0xaa;
        }
        let mut e = Executor::new(GuestArch::X64, FlatMemory::from_bytes(0, image));
        e.regs.rip = 0x1000;
        e.regs.write(Gpr::Rax, 8, 0x2000);
        e.run(4).unwrap();
        let mut out = [0u8; 28];
        e.mem.read(0x2000, &mut out).unwrap();
        assert_eq!(out, [0u8; 28]);
    }

    #[test]
    fn batch_g5_leftovers() {
        // vcvtss2si eax, xmm0 (2.6 rounds to 3)
        let mut e = exec(&[0xc5, 0xfa, 0x2d, 0xc0, 0xf4]);
        e.regs.set_xmm(0, u128::from(2.6f32.to_bits()));
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 3);
        // vcvttss2si eax, xmm0 (2.6 truncates to 2)
        let mut e = exec(&[0xc5, 0xfa, 0x2c, 0xc0, 0xf4]);
        e.regs.set_xmm(0, u128::from(2.6f32.to_bits()));
        e.run(4).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 2);
        // vcvtss2sd xmm0, xmm1, xmm2: low64 = f64(xmm2 f32), high from xmm1
        let mut e = exec(&[0xc5, 0xf2, 0x5a, 0xc2, 0xf4]);
        e.regs.set_xmm(
            1,
            0xaaaa_aaaa_aaaa_aaaau128 | (0xbbbb_bbbb_bbbb_bbbbu128 << 64),
        );
        e.regs.set_xmm(2, u128::from(1.5f32.to_bits()));
        e.run(4).unwrap();
        assert_eq!(e.regs.xmm(0) as u64, 1.5f64.to_bits());
        assert_eq!(e.regs.xmm(0) >> 64, 0xbbbb_bbbb_bbbb_bbbb);
        // vhaddps xmm0, xmm1, xmm2
        let mut e = exec(&[0xc5, 0xf0, 0xf0, 0xc2, 0xf4]);
        let f = |x: f32| u128::from(x.to_bits());
        e.regs.set_xmm(0, 0);
        e.regs
            .set_xmm(1, f(1.0) | (f(2.0) << 32) | (f(3.0) << 64) | (f(4.0) << 96));
        e.regs.set_xmm(
            2,
            f(10.0) | (f(20.0) << 32) | (f(30.0) << 64) | (f(40.0) << 96),
        );
        e.run(4).unwrap();
        assert_eq!(
            e.regs.xmm(0),
            f(3.0) | (f(7.0) << 32) | (f(30.0) << 64) | (f(70.0) << 96)
        );
        // vpsrlvd ymm0, ymm1, ymm2
        let mut e = exec(&[0xc4, 0xe2, 0x75, 0x45, 0xc2, 0xf4]);
        let mut src = [0u8; 32];
        let mut cnt = [0u8; 32];
        for i in 0..8u32 {
            src[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&(256u32 << i).to_le_bytes());
            cnt[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&i.to_le_bytes());
        }
        e.regs.write_ymm(1, &src);
        e.regs.write_ymm(2, &cnt);
        e.run(4).unwrap();
        let out = e.regs.read_ymm(0);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 256);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 256);
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 256);
        // vmaskmovps xmm0, xmm1(mask), [rax]
        let mut e = exec(&[0xc4, 0xe2, 0x71, 0x2c, 0x00, 0xf4]);
        e.regs.write(Gpr::Rax, 8, 0x2000);
        let memvals = [10u32, 20, 30, 40];
        for (i, v) in memvals.iter().enumerate() {
            e.mem
                .write(0x2000 + (i as u64) * 4, &v.to_le_bytes())
                .unwrap();
        }
        let mut mask = [0u8; 16];
        mask[0..4].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        mask[8..12].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        e.regs.set_xmm(1, u128::from_le_bytes(mask));
        e.run(4).unwrap();
        let out = e.regs.xmm(0);
        assert_eq!(out as u32, 10);
        assert_eq!((out >> 32) as u32, 0);
        assert_eq!((out >> 64) as u32, 30);
        assert_eq!((out >> 96) as u32, 0);
    }

    #[test]
    fn vinsertf128_lane_selection() {
        fn ymm(low: u128, high: u128) -> [u8; 32] {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&low.to_le_bytes());
            bytes[16..].copy_from_slice(&high.to_le_bytes());
            bytes
        }
        // vinsertf128 ymm0, ymm0, xmm1, 1 ; hlt  -- source goes to high lane
        let mut e = exec(&[0xc4, 0xe3, 0x7d, 0x18, 0xc1, 0x01, 0xf4]);
        e.regs.write_ymm(0, &ymm(0xaaaa, 0xbbbb));
        e.regs.set_xmm(1, 0xcccc);
        e.run(4).unwrap();
        assert_eq!(e.regs.read_ymm(0), ymm(0xaaaa, 0xcccc));
        // vinsertf128 ymm0, ymm0, xmm1, 0 ; hlt  -- source goes to low lane
        let mut e = exec(&[0xc4, 0xe3, 0x7d, 0x18, 0xc1, 0x00, 0xf4]);
        e.regs.write_ymm(0, &ymm(0xaaaa, 0xbbbb));
        e.regs.set_xmm(1, 0xcccc);
        e.run(4).unwrap();
        assert_eq!(e.regs.read_ymm(0), ymm(0xcccc, 0xbbbb));
    }

    #[test]
    fn high_byte_registers() {
        let mut e = exec(&[0xb4, 0x12, 0x88, 0xe0, 0xf4]); // mov ah,0x12; mov al,ah
        e.run(10).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 2), 0x1212);
    }

    #[test]
    fn basic_block_stops_at_branch() {
        let mut e = exec(&[0x90, 0x90, 0xeb, 0x00, 0x90, 0xf4]);
        e.regs.rip = 0x1000;
        e.run_basic_block(10).unwrap();
        assert_eq!(e.steps, 3);
        assert_eq!(e.regs.rip, 0x1004);
    }

    #[test]
    fn accumulator_xchg_short_forms_execute() {
        let mut e = exec(&[0xb8, 1, 0, 0, 0, 0xb9, 2, 0, 0, 0, 0x91, 0xf4]);
        e.run(10).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 4), 2);
        assert_eq!(e.regs.read(Gpr::Rcx, 4), 1);

        let mut e = exec(&[0xb8, 1, 0, 0, 0, 0xb9, 2, 0, 0, 0, 0x48, 0x91, 0xf4]);
        e.run(10).unwrap();
        assert_eq!(e.regs.read(Gpr::Rax, 8), 2);
        assert_eq!(e.regs.read(Gpr::Rcx, 8), 1);
    }

    #[test]
    fn division_by_zero_is_an_error() {
        let mut e = exec(&[0x31, 0xd2, 0xb9, 0, 0, 0, 0, 0xf7, 0xf1, 0xf4]);
        assert!(e.run(10).is_err());
    }

    fn packed_f32(values: [f32; 4]) -> u128 {
        let mut bytes = [0u8; 16];
        for (i, value) in values.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_bits().to_le_bytes());
        }
        u128::from_le_bytes(bytes)
    }

    fn packed_lanes(values: [u32; 8]) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for (i, value) in values.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn f32_lane(bytes: &[u8; 32], lane: usize) -> f32 {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&bytes[lane * 4..lane * 4 + 4]);
        f32::from_bits(u32::from_le_bytes(raw))
    }

    #[test]
    fn vex_three_operand_semantics_and_upper_lane_zeroing() {
        // vaddps xmm0, xmm1, xmm2 ; hlt
        let mut e = exec(&[0xc5, 0xf0, 0x58, 0xc2, 0xf4]);
        e.regs.set_xmm(1, packed_f32([1.0, 2.0, 3.0, 4.0]));
        e.regs.set_xmm(2, packed_f32([10.0, 20.0, 30.0, 40.0]));
        e.regs.ymm_upper[0].fill(0xaa);
        e.run(8).unwrap();
        let out = e.regs.read_ymm(0);
        assert_eq!(
            [0, 1, 2, 3].map(|i| f32_lane(&out, i)),
            [11.0, 22.0, 33.0, 44.0]
        );
        assert_eq!(&out[16..], &[0u8; 16]);
        // The sources are not clobbered (non-destructive form).
        assert_eq!(e.regs.xmm(1), packed_f32([1.0, 2.0, 3.0, 4.0]));

        // Legacy destructive SSE preserves bits 255..128.
        let mut legacy = exec(&[0x0f, 0x58, 0xc2, 0xf4]); // addps xmm0, xmm2
        legacy.regs.set_xmm(0, packed_f32([1.0, 2.0, 3.0, 4.0]));
        legacy.regs.set_xmm(2, packed_f32([10.0, 20.0, 30.0, 40.0]));
        legacy.regs.ymm_upper[0].fill(0xaa);
        legacy.run(8).unwrap();
        assert_eq!(&legacy.regs.read_ymm(0)[16..], &[0xaa; 16]);
    }

    #[test]
    fn vex_256_bit_integer_and_packed_double() {
        // vpaddd ymm0, ymm1, ymm2 ; hlt
        let mut e = exec(&[0xc5, 0xf5, 0xfd, 0xc2, 0xf4]);
        e.regs.write_ymm(1, &packed_lanes([1, 2, 3, 4, 5, 6, 7, 8]));
        e.regs
            .write_ymm(2, &packed_lanes([10, 20, 30, 40, 50, 60, 70, 80]));
        e.run(8).unwrap();
        assert_eq!(
            e.regs.read_ymm(0),
            packed_lanes([11, 22, 33, 44, 55, 66, 77, 88])
        );

        // vaddpd ymm0, ymm1, ymm2 ; hlt (VEX3, WIG, pp=66)
        let mut e = exec(&[0xc4, 0xe1, 0xf5, 0x58, 0xc2, 0xf4]);
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        for i in 0..4 {
            a[i * 8..i * 8 + 8].copy_from_slice(&((i + 1) as f64).to_bits().to_le_bytes());
            b[i * 8..i * 8 + 8].copy_from_slice(&((i + 10) as f64).to_bits().to_le_bytes());
        }
        e.regs.write_ymm(1, &a);
        e.regs.write_ymm(2, &b);
        e.run(8).unwrap();
        let out = e.regs.read_ymm(0);
        for i in 0..4 {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&out[i * 8..i * 8 + 8]);
            assert_eq!(f64::from_bits(u64::from_le_bytes(raw)), (2 * i + 11) as f64);
        }
    }

    #[test]
    fn vex_scalar_memory_and_merge() {
        // vmovss xmm0, [rbx+0x10] ; vaddss xmm0, xmm0, xmm1 ; hlt
        let mut e = exec(&[0xc5, 0xfa, 0x10, 0x43, 0x10, 0xc5, 0xfa, 0x58, 0xc1, 0xf4]);
        e.regs.write(Gpr::Rbx, 8, 0x2000);
        e.mem.write(0x2010, &2.0f32.to_le_bytes()).unwrap();
        e.regs.set_xmm(
            0,
            u128::from(9.0f32.to_bits()) | (u128::from(7.0f32.to_bits()) << 32),
        );
        e.regs.set_xmm(1, packed_f32([3.0, 0.0, 0.0, 0.0]));
        e.regs.ymm_upper[0].fill(0x55);
        e.run(8).unwrap();
        let out = e.regs.read_ymm(0);
        assert_eq!(f32_lane(&out, 0), 5.0);
        assert_eq!(f32_lane(&out, 1), 7.0); // merge with the old low vector
        assert_eq!(&out[16..], &[0u8; 16]); // VEX.128 clears the upper lane

        // vmovsd [rbx+0x20], xmm0 : only eight bytes are stored.
        let mut e = exec(&[0xc5, 0xfb, 0x11, 0x43, 0x20, 0xf4]);
        e.regs.write(Gpr::Rbx, 8, 0x2000);
        e.regs.set_xmm(0, u128::from(1.5f64.to_bits()));
        e.run(8).unwrap();
        let mut raw = [0u8; 8];
        e.mem.read(0x2020, &mut raw).unwrap();
        assert_eq!(f64::from_bits(u64::from_le_bytes(raw)), 1.5);
    }

    #[test]
    fn vex_flags_and_conversions() {
        // vcvtsi2ss xmm0, xmm1, ecx ; vcvtss2si edx, xmm0 ; hlt
        let mut e = exec(&[0xc5, 0xf2, 0x2a, 0xc1, 0xc5, 0xf2, 0x2c, 0xd0, 0xf4]);
        e.regs.write(Gpr::Rcx, 4, 7);
        e.regs.set_xmm(
            1,
            u128::from(255.0f32.to_bits()) | (u128::from(255.0f32.to_bits()) << 32),
        );
        e.regs.ymm_upper[0].fill(0xaa);
        e.run(8).unwrap();
        let out = e.regs.read_ymm(0);
        assert_eq!(f32_lane(&out, 0), 7.0);
        assert_eq!(f32_lane(&out, 1), 255.0); // merge lane from src1
        assert_eq!(&out[16..], &[0u8; 16]);
        assert_eq!(e.regs.read(Gpr::Rdx, 4), 7);

        // vucomiss xmm1, xmm2 : 3.0 > 2.0 leaves ZF/PF/CF clear.
        let mut e = exec(&[0xc5, 0xf8, 0x2e, 0xca, 0xf4]);
        e.regs.set_xmm(1, packed_f32([3.0, 0.0, 0.0, 0.0]));
        e.regs.set_xmm(2, packed_f32([2.0, 0.0, 0.0, 0.0]));
        e.regs.set_flag(FLAG_CF, true);
        e.run(8).unwrap();
        assert!(!e.regs.flag(FLAG_ZF));
        assert!(!e.regs.flag(FLAG_PF));
        assert!(!e.regs.flag(FLAG_CF));
        assert!(!e.regs.flag(FLAG_OF));

        // vcomiss with an NaN operand sets ZF/PF/CF.
        let mut e = exec(&[0xc5, 0xf8, 0x2f, 0xca, 0xf4]);
        e.regs.set_xmm(1, packed_f32([f32::NAN, 0.0, 0.0, 0.0]));
        e.regs.set_xmm(2, packed_f32([2.0, 0.0, 0.0, 0.0]));
        e.run(8).unwrap();
        assert!(e.regs.flag(FLAG_ZF));
        assert!(e.regs.flag(FLAG_PF));
        assert!(e.regs.flag(FLAG_CF));
    }

    #[test]
    fn unsupported_vex_map_falls_back_with_an_error() {
        let mut e = exec(&[0xc4, 0xe2, 0x01, 0x50, 0xc2, 0xf4]);
        assert!(e.run(8).is_err());
    }
}
