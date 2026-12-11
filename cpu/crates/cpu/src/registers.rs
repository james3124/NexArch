//! Guest general-purpose registers, the SIMD register file and flag primitives.
//!
//! A single `[u64; 16]` file backs all GPR widths. 8- and 16-bit writes preserve
//! the upper bits of the underlying register; 32-bit writes zero-extend to 64
//! bits, exactly like real x86-64 hardware. The high byte registers
//! `AH/CH/DH/BH` are handled out of band by the decoder (see
//! [`crate::decoder::Reg8Encoding`]) and read bits 8..15 of indexes 0..3.
//!
//! The 16 XMM registers form the low half of the 16 YMM registers: `xmm[i]`
//! holds bits 127..0 and `ymm_upper[i]` holds bits 255..128. Keeping the low
//! half in its original `[[u8; 16]; 16]` field preserves the established public
//! API and its legacy-SSE write semantics: [`Registers::set_xmm`] never touches
//! the upper half. VEX-encoded instructions that must zero bits 255..128 call
//! [`Registers::zero_ymm_upper`] explicitly, so legacy SSE and AVX.128 upper-lane
//! behaviour cannot be confused.
//!
//! [`flags`] is shared by the interpreter and the IR recompiler so both paths
//! set identical flags for identical operations.

use nexarch_common::GuestArch;

/// General-purpose register index. The discriminants match the x86 encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Gpr {
    /// Accumulator.
    Rax = 0,
    /// Count register.
    Rcx = 1,
    /// Data register.
    Rdx = 2,
    /// Base register.
    Rbx = 3,
    /// Stack pointer.
    Rsp = 4,
    /// Frame pointer.
    Rbp = 5,
    /// Source index.
    Rsi = 6,
    /// Destination index.
    Rdi = 7,
    /// Extended register 8.
    R8 = 8,
    /// Extended register 9.
    R9 = 9,
    /// Extended register 10.
    R10 = 10,
    /// Extended register 11.
    R11 = 11,
    /// Extended register 12.
    R12 = 12,
    /// Extended register 13.
    R13 = 13,
    /// Extended register 14.
    R14 = 14,
    /// Extended register 15.
    R15 = 15,
}

impl Gpr {
    /// Numeric x86 encoding, 0..15.
    #[must_use]
    pub const fn index(self) -> u8 {
        self as u8
    }

    /// Register for a 4-bit x86 encoding. Bits above 3 are ignored.
    #[must_use]
    pub const fn from_index(index: u8) -> Self {
        match index & 0x0f {
            0 => Self::Rax,
            1 => Self::Rcx,
            2 => Self::Rdx,
            3 => Self::Rbx,
            4 => Self::Rsp,
            5 => Self::Rbp,
            6 => Self::Rsi,
            7 => Self::Rdi,
            8 => Self::R8,
            9 => Self::R9,
            10 => Self::R10,
            11 => Self::R11,
            12 => Self::R12,
            13 => Self::R13,
            14 => Self::R14,
            _ => Self::R15,
        }
    }
}

impl core::fmt::Display for Gpr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match self {
            Self::Rax => "rax",
            Self::Rcx => "rcx",
            Self::Rdx => "rdx",
            Self::Rbx => "rbx",
            Self::Rsp => "rsp",
            Self::Rbp => "rbp",
            Self::Rsi => "rsi",
            Self::Rdi => "rdi",
            Self::R8 => "r8",
            Self::R9 => "r9",
            Self::R10 => "r10",
            Self::R11 => "r11",
            Self::R12 => "r12",
            Self::R13 => "r13",
            Self::R14 => "r14",
            Self::R15 => "r15",
        };
        f.write_str(name)
    }
}

/// Guest register file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registers {
    /// The 16 general-purpose registers, stored at their full 64-bit width.
    pub gpr: [u64; 16],
    /// Instruction pointer.
    pub rip: u64,
    /// Raw RFLAGS image (only the emulated bits are ever modified).
    pub flags: u64,
    /// Low 128 bits of each of the 16 XMM/YMM registers.
    ///
    /// This field is deliberately kept at its original type and name so that
    /// legacy SSE state access stays source-compatible. It is authoritative for
    /// bits 127..0; [`Self::ymm_upper`] holds bits 255..128.
    pub xmm: [[u8; 16]; 16],
    /// Upper 128 bits of the 16 YMM registers (bits 255..128).
    ///
    /// Zeroed on reset. Legacy SSE instructions leave these bytes alone; VEX.128
    /// instructions zero them; VEX.256 instructions write all 32 bytes.
    pub ymm_upper: [[u8; 16]; 16],
    /// FS segment base (TEB address for x86 guests; 0 = flat).
    pub fs_base: u64,
    /// GS segment base (TEB address for x64 guests; 0 = flat).
    pub gs_base: u64,
    /// x87 register stack storage (f64 bit patterns), indexed by
    /// physical register number. Values are held as `f64` bit patterns
    /// (the 80-bit extended format is converted on load/store), which
    /// covers the compiler-generated `FILD`/`FSTP`/`FLD` conversion
    /// idioms used by MSVC guest code.
    pub x87: [u64; 8],
    /// Physical register index of x87 `ST(0)`.
    pub x87_top: u8,
    /// Number of valid x87 stack entries (0..=8).
    pub x87_count: u8,
    /// x87 status-word condition code bits C0/C2/C3 (bits 8, 10 and 14 in
    /// the architectural layout); the TOP field is composed from
    /// `x87_top` when the status word is stored or read into AX.
    pub x87_status: u16,
    /// MXCSR control/status register (reset value 0x1F80). SSE arithmetic
    /// in this engine always uses round-to-nearest, so the field is
    /// storage for LDMXCSR/STMXCSR round-trips rather than live rounding
    /// control.
    pub mxcsr: u32,
    /// Segment selectors (ES, CS, SS, DS, FS, GS).
    pub seg: [u16; 6],
    /// Control registers CR0..CR7 (CR0 reset to the conventional value).
    pub cr: [u64; 8],
    /// Debug registers DR0..DR7.
    pub dr: [u64; 8],
    /// Model-specific registers written by WRMSR, read back by RDMSR.
    pub msrs: std::collections::BTreeMap<u32, u64>,
    /// Bits 511..256 of the ZMM registers (one 32-byte block per register).
    pub zmm_upper: [[u8; 32]; 16],
    /// EVEX mask registers k0..k7.
    pub k: [u64; 8],
}

impl Registers {
    /// Zeroed register file for `mode`.
    #[must_use]
    pub fn new(mode: GuestArch) -> Self {
        let _ = mode; // The file is uniform; the mode is tracked by the executor/decoder.
        Self {
            gpr: [0; 16],
            rip: 0,
            flags: 0,
            xmm: [[0; 16]; 16],
            ymm_upper: [[0; 16]; 16],
            fs_base: 0,
            gs_base: 0,
            x87: [0; 8],
            x87_top: 0,
            x87_count: 0,
            x87_status: 0,
            mxcsr: 0x1f80,
            seg: [0x2b, 0x33, 0x2b, 0x2b, 0x30, 0],
            cr: [0x8005_0033, 0, 0, 0, 0, 0, 0, 0],
            dr: [0; 8],
            msrs: std::collections::BTreeMap::new(),
            zmm_upper: [[0; 32]; 16],
            k: [0; 8],
        }
    }

    /// Read a register at `width` bytes (1, 2, 4 or 8).
    #[must_use]
    pub fn read(&self, r: Gpr, width: u8) -> u64 {
        let value = self.gpr[r.index() as usize];
        value & flags::mask(width)
    }

    /// Write a register at `width` bytes. 32-bit writes zero-extend.
    pub fn write(&mut self, r: Gpr, width: u8, value: u64) {
        let i = r.index() as usize;
        let m = flags::mask(width);
        if width == 4 {
            self.gpr[i] = value & m;
        } else {
            self.gpr[i] = (self.gpr[i] & !m) | (value & m);
        }
    }

    /// Read the raw value of the flag identified by `bit`.
    #[must_use]
    pub fn flag(&self, bit: u64) -> bool {
        self.flags & bit != 0
    }

    /// Read the low 128 bits of XMM/YMM register `index`.
    #[must_use]
    pub fn xmm(&self, index: u8) -> u128 {
        let bytes = self.xmm.get(index as usize).copied().unwrap_or([0; 16]);
        u128::from_le_bytes(bytes)
    }

    /// Write the low 128 bits of XMM/YMM register `index`.
    ///
    /// Legacy SSE write semantics: bits 255..128 are *preserved*. VEX-encoded
    /// 128-bit instructions must additionally call [`Self::zero_ymm_upper`].
    pub fn set_xmm(&mut self, index: u8, value: u128) {
        if let Some(slot) = self.xmm.get_mut(index as usize) {
            *slot = value.to_le_bytes();
        }
    }

    /// Read all 256 bits of YMM register `index`, little-endian byte order.
    ///
    /// Out-of-range indexes return a zeroed register instead of panicking.
    #[must_use]
    pub fn read_ymm(&self, index: u8) -> [u8; 32] {
        let mut out = [0u8; 32];
        if let (Some(lo), Some(hi)) = (
            self.xmm.get(index as usize),
            self.ymm_upper.get(index as usize),
        ) {
            out[..16].copy_from_slice(lo);
            out[16..].copy_from_slice(hi);
        }
        out
    }

    /// Write all 256 bits of YMM register `index`, little-endian byte order.
    /// Out-of-range indexes are ignored instead of panicking.
    pub fn write_ymm(&mut self, index: u8, value: &[u8; 32]) {
        if let (Some(lo), Some(hi)) = (
            self.xmm.get_mut(index as usize),
            self.ymm_upper.get_mut(index as usize),
        ) {
            lo.copy_from_slice(&value[..16]);
            hi.copy_from_slice(&value[16..]);
        }
    }

    /// Zero bits 255..128 of register `index`.
    ///
    /// This is the AVX.128 rule: every VEX.128 instruction writing an XMM
    /// destination leaves the YMM upper half clear, even when only the low 32
    /// bits (a scalar operation) are modified. Legacy SSE never calls this.
    pub fn zero_ymm_upper(&mut self, index: u8) {
        if let Some(hi) = self.ymm_upper.get_mut(index as usize) {
            *hi = [0; 16];
        }
    }

    /// Set or clear the flag identified by `bit`.
    pub fn set_flag(&mut self, bit: u64, v: bool) {
        if v {
            self.flags |= bit;
        } else {
            self.flags &= !bit;
        }
    }

    /// Reset the x87 stack (`FNINIT`).
    pub fn x87_reset(&mut self) {
        self.x87 = [0; 8];
        self.x87_top = 0;
        self.x87_count = 0;
        self.x87_status = 0;
    }

    /// Push a value onto the x87 stack (it becomes `ST(0)`).
    pub fn x87_push(&mut self, value: f64) {
        self.x87_top = self.x87_top.wrapping_sub(1) & 7;
        self.x87[self.x87_top as usize] = value.to_bits();
        if self.x87_count < 8 {
            self.x87_count += 1;
        }
    }

    /// Pop `ST(0)` from the x87 stack (0.0 when empty).
    pub fn x87_pop(&mut self) -> f64 {
        if self.x87_count == 0 {
            return 0.0;
        }
        let value = f64::from_bits(self.x87[self.x87_top as usize]);
        self.x87_top = self.x87_top.wrapping_add(1) & 7;
        self.x87_count -= 1;
        value
    }

    /// Read x87 `ST(i)` (0.0 when beyond the valid stack depth).
    #[must_use]
    pub fn x87_st(&self, i: u8) -> f64 {
        if i >= self.x87_count {
            return 0.0;
        }
        f64::from_bits(self.x87[(self.x87_top.wrapping_add(i) & 7) as usize])
    }

    /// Write x87 `ST(i)`.
    pub fn x87_set_st(&mut self, i: u8, value: f64) {
        let idx = (self.x87_top.wrapping_add(i) & 7) as usize;
        self.x87[idx] = value.to_bits();
    }

    /// Record an x87 compare of `a` (ST(0)) against `b` in the
    /// condition-code bits of the status word (C0/C2/C3).
    pub fn x87_compare(&mut self, a: f64, b: f64) {
        // Bits: C0=8, C2=10, C3=14.
        self.x87_status &= !0x4400 & !0x0100;
        if a.is_nan() || b.is_nan() {
            self.x87_status |= 0x4500;
        } else if a < b {
            self.x87_status |= 0x0100;
        } else if a == b {
            self.x87_status |= 0x4000;
        }
    }

    /// Compose the architectural x87 status word for `FNSTSW`.
    #[must_use]
    pub fn x87_status_word(&self) -> u16 {
        self.x87_status | (u16::from(self.x87_top & 7) << 11)
    }
}

/// Kind of shift/rotate performed by an IR or interpreter step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftKind {
    /// Logical shift left.
    Shl,
    /// Logical shift right.
    Shr,
    /// Arithmetic shift right.
    Sar,
    /// Rotate left.
    Rol,
    /// Rotate right.
    Ror,
}

/// Flag-setting arithmetic shared by [`crate::executor`] and [`crate::jit`].
pub(crate) mod flags {
    use super::{Registers, ShiftKind};
    use crate::{FLAG_AF, FLAG_CF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF};
    use nexarch_common::{NexError, Result};

    /// Bit mask for an operand width in bytes. Unknown widths behave like 64.
    pub(crate) const fn mask(width: u8) -> u64 {
        match width {
            1 => 0xff,
            2 => 0xffff,
            4 => 0xffff_ffff,
            _ => u64::MAX,
        }
    }

    /// Sign bit for an operand width in bytes.
    pub(crate) const fn sign_bit(width: u8) -> u64 {
        if width >= 8 {
            1u64 << 63
        } else {
            1u64 << (width.saturating_mul(8).saturating_sub(1))
        }
    }

    /// Interpret `value` as a signed integer of `width` bytes.
    pub(crate) fn as_signed(value: u64, width: u8) -> i128 {
        let bits = (width * 8) as u32;
        if bits == 64 {
            value as i64 as i128
        } else {
            let shift = 128u32 - bits;
            (((value as u128) << shift) as i128) >> shift
        }
    }

    /// Set ZF/SF/PF from a result. PF is even parity of the low byte.
    pub(crate) fn set_szp(regs: &mut Registers, result: u64, width: u8) {
        let r = result & mask(width);
        regs.set_flag(FLAG_ZF, r == 0);
        regs.set_flag(FLAG_SF, r & sign_bit(width) != 0);
        regs.set_flag(FLAG_PF, (r as u8).count_ones() % 2 == 0);
    }

    /// ADD (or ADC): set CF/PF/AF/ZF/SF/OF and return the masked result.
    pub(crate) fn add(regs: &mut Registers, a: u64, b: u64, width: u8, carry: bool) -> u64 {
        let m = mask(width);
        let a = a & m;
        let b = b & m;
        let cin = u64::from(carry);
        let wide = (a as u128) + (b as u128) + (cin as u128);
        let result = wide as u64 & m;
        let bit = (width * 8) as u32;
        regs.set_flag(FLAG_CF, wide >> bit != 0);
        regs.set_flag(FLAG_AF, (a ^ b ^ result) & 0x10 != 0);
        regs.set_flag(
            FLAG_OF,
            as_signed(a, width) + as_signed(b, width) + i128::from(carry)
                != as_signed(result, width),
        );
        set_szp(regs, result, width);
        result
    }

    /// SUB (or SBB): set CF/PF/AF/ZF/SF/OF and return the masked result.
    pub(crate) fn sub(regs: &mut Registers, a: u64, b: u64, width: u8, borrow: bool) -> u64 {
        let m = mask(width);
        let a = a & m;
        let b = b & m;
        let bin = u64::from(borrow);
        let result = a.wrapping_sub(b).wrapping_sub(bin) & m;
        regs.set_flag(FLAG_CF, a < b || (borrow && a == b));
        regs.set_flag(FLAG_AF, (a ^ b ^ result) & 0x10 != 0);
        regs.set_flag(
            FLAG_OF,
            as_signed(a, width) - as_signed(b, width) - i128::from(borrow)
                != as_signed(result, width),
        );
        set_szp(regs, result, width);
        result
    }

    /// AND/OR/XOR/TEST: set ZF/SF/PF, clear CF/OF/AF, return the result.
    pub(crate) fn logic(regs: &mut Registers, result: u64, width: u8) -> u64 {
        let r = result & mask(width);
        regs.set_flag(FLAG_CF, false);
        regs.set_flag(FLAG_OF, false);
        regs.set_flag(FLAG_AF, false);
        set_szp(regs, r, width);
        r
    }

    /// INC/DEC: like ADD/SUB but CF is preserved.
    pub(crate) fn inc_dec(regs: &mut Registers, a: u64, width: u8, up: bool) -> u64 {
        let cf = regs.flag(FLAG_CF);
        let result = if up {
            add(regs, a, 1, width, false)
        } else {
            sub(regs, a, 1, width, false)
        };
        regs.set_flag(FLAG_CF, cf);
        result
    }

    /// NEG: `0 - a`, with CF set unless `a == 0`.
    pub(crate) fn neg(regs: &mut Registers, a: u64, width: u8) -> u64 {
        let cf = regs.flag(FLAG_CF);
        let result = sub(regs, 0, a, width, false);
        let _ = cf; // NEG is defined as 0 - a, so CF is simply "a != 0".
        regs.set_flag(FLAG_CF, (a & mask(width)) != 0);
        result
    }

    /// Set CF/OF from the high half of an unsigned multiply.
    pub(crate) fn set_mul_flags(regs: &mut Registers, high: u64, width: u8) {
        let high = high & mask(width);
        regs.set_flag(FLAG_CF, high != 0);
        regs.set_flag(FLAG_OF, high != 0);
    }

    /// Unsigned multiply: returns `(low, high)` and sets CF/OF.
    pub(crate) fn mul(regs: &mut Registers, a: u64, b: u64, width: u8) -> (u64, u64) {
        let m = mask(width);
        let product = (a & m) as u128 * (b & m) as u128;
        let low = product as u64 & m;
        let high = (product >> (width * 8)) as u64 & m;
        set_mul_flags(regs, high, width);
        (low, high)
    }

    /// Signed multiply: returns `(low, high)` and sets CF/OF.
    pub(crate) fn imul(regs: &mut Registers, a: u64, b: u64, width: u8) -> (u64, u64) {
        let m = mask(width);
        let product = as_signed(a, width).wrapping_mul(as_signed(b, width));
        let low = product as u64 & m;
        let high = (product >> (width * 8)) as u64 & m;
        let expected = if product < 0 { m } else { 0 };
        regs.set_flag(FLAG_CF, high != expected);
        regs.set_flag(FLAG_OF, high != expected);
        (low, high)
    }

    /// Two-operand IMUL: returns the low result and reports signed overflow.
    pub(crate) fn imul_low(regs: &mut Registers, a: u64, b: u64, width: u8) -> u64 {
        let (low, high) = imul(regs, a, b, width);
        let _ = high;
        low
    }

    /// Divide `hi:lo` by `divisor`. Division by zero and overflow are errors.
    pub(crate) fn div(
        regs: &mut Registers,
        hi: u64,
        lo: u64,
        divisor: u64,
        width: u8,
        signed: bool,
    ) -> Result<(u64, u64)> {
        let m = mask(width);
        let bits = (width * 8) as u32;
        let d = divisor & m;
        if d == 0 {
            return Err(NexError::Other("guest divide by zero".to_owned()));
        }
        if signed {
            let dividend = (as_signed(hi, width) << bits) | i128::from(lo & m);
            let d = as_signed(d, width);
            let q = dividend
                .checked_div(d)
                .ok_or_else(|| NexError::Other("guest divide overflow".to_owned()))?;
            let r = dividend
                .checked_rem(d)
                .ok_or_else(|| NexError::Other("guest divide overflow".to_owned()))?;
            let (min, max): (i128, i128) = match width {
                1 => (-128, 127),
                2 => (-32_768, 32_767),
                4 => (i32::MIN as i128, i32::MAX as i128),
                _ => (i64::MIN as i128, i64::MAX as i128),
            };
            if q < min || q > max {
                return Err(NexError::Other("guest divide overflow".to_owned()));
            }
            let _ = regs;
            Ok((q as u64 & m, r as u64 & m))
        } else {
            let dividend = ((hi as u128 & m as u128) << bits) | (lo as u128 & m as u128);
            let q = dividend / d as u128;
            let r = dividend % d as u128;
            if q > m as u128 {
                return Err(NexError::Other("guest divide overflow".to_owned()));
            }
            let _ = regs;
            Ok((q as u64, r as u64))
        }
    }

    /// Apply a shift/rotate, returning the masked result and updating flags.
    pub(crate) fn shift(
        regs: &mut Registers,
        kind: ShiftKind,
        old: u64,
        count: u8,
        width: u8,
    ) -> u64 {
        let bits = u32::from(width * 8);
        let m = mask(width);
        let a = old & m;
        // x86 masks the count to 5 bits for 8/16/32-bit operands and 6 for 64.
        let n = u32::from(count) & if width == 8 { 63 } else { 31 };
        if n == 0 {
            return a; // Flags untouched for a zero count.
        }
        let result = match kind {
            ShiftKind::Shl => a.checked_shl(n).unwrap_or(0) & m,
            ShiftKind::Shr => a.checked_shr(n).unwrap_or(0),
            ShiftKind::Sar => (as_signed(a, width) >> n) as u64 & m,
            ShiftKind::Rol => {
                let r = n % bits;
                if r == 0 {
                    a
                } else {
                    (a.checked_shl(r).unwrap_or(0) | a.checked_shr(bits - r).unwrap_or(0)) & m
                }
            }
            ShiftKind::Ror => {
                let r = n % bits;
                if r == 0 {
                    a
                } else {
                    (a.checked_shr(r).unwrap_or(0) | a.checked_shl(bits - r).unwrap_or(0)) & m
                }
            }
        };
        let cf = match kind {
            ShiftKind::Shl if n <= bits => (a >> (bits - n)) & 1 != 0,
            ShiftKind::Shr | ShiftKind::Sar => (a >> (n - 1)) & 1 != 0,
            ShiftKind::Rol => result & 1 != 0,
            ShiftKind::Ror => result & sign_bit(width) != 0,
            _ => false,
        };
        regs.set_flag(FLAG_CF, cf);
        if matches!(kind, ShiftKind::Rol | ShiftKind::Ror) {
            if n == 1 {
                regs.set_flag(FLAG_OF, (result & sign_bit(width) != 0) ^ cf);
            }
        } else {
            if n == 1 {
                let of = match kind {
                    ShiftKind::Shl => (result & sign_bit(width) != 0) ^ cf,
                    ShiftKind::Shr => a & sign_bit(width) != 0,
                    _ => false,
                };
                regs.set_flag(FLAG_OF, of);
            }
            regs.set_flag(FLAG_AF, false);
            set_szp(regs, result, width);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FLAG_AF, FLAG_CF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF};

    #[test]
    fn widths_and_zero_extension() {
        let mut r = Registers::new(GuestArch::X64);
        r.write(Gpr::Rax, 4, u64::MAX);
        assert_eq!(r.gpr[0], 0xffff_ffff);
        r.write(Gpr::Rax, 1, 0x12);
        assert_eq!(r.gpr[0], 0xffff_ff12);
        r.write(Gpr::Rax, 2, 0x3456);
        assert_eq!(r.gpr[0], 0xffff_3456);
        r.write(Gpr::Rax, 8, 0x1234_5678_9abc_def0);
        assert_eq!(r.read(Gpr::Rax, 1), 0xf0);
        assert_eq!(r.read(Gpr::Rax, 2), 0xdef0);
        assert_eq!(r.read(Gpr::Rax, 4), 0x9abc_def0);
        assert_eq!(r.read(Gpr::Rax, 8), 0x1234_5678_9abc_def0);
        assert_eq!(Gpr::from_index(11), Gpr::R11);
        assert_eq!(Gpr::R15.index(), 15);
    }

    #[test]
    fn flags_add_sub_logic() {
        let mut r = Registers::new(GuestArch::X64);
        assert_eq!(flags::add(&mut r, 0x7f, 1, 1, false), 0x80);
        assert!(r.flag(FLAG_OF));
        assert!(r.flag(FLAG_SF));
        assert!(r.flag(FLAG_AF));
        assert!(!r.flag(FLAG_ZF));
        assert_eq!(flags::add(&mut r, u64::MAX, 1, 8, false), 0);
        assert!(r.flag(FLAG_CF));
        assert!(r.flag(FLAG_ZF));
        assert!(r.flag(FLAG_PF));
        assert_eq!(flags::sub(&mut r, 0, 1, 4, false), 0xffff_ffff);
        assert!(r.flag(FLAG_CF));
        assert_eq!(flags::logic(&mut r, 0xff, 1), 0xff);
        assert!(r.flag(FLAG_PF)); // 0xff has eight 1 bits (even parity)
        assert_eq!(flags::logic(&mut r, 0, 1), 0);
        assert!(r.flag(FLAG_PF));
    }

    #[test]
    fn arithmetic_width_conformance() {
        for width in [1u8, 2, 4, 8] {
            let mut r = Registers::new(GuestArch::X64);
            let mask = flags::mask(width);
            let sign = flags::sign_bit(width);

            assert_eq!(flags::add(&mut r, sign - 1, 1, width, false), sign);
            assert!(r.flag(FLAG_OF));
            assert!(r.flag(FLAG_SF));
            assert!(!r.flag(FLAG_CF));
            assert!(!r.flag(FLAG_ZF));

            assert_eq!(flags::add(&mut r, mask, 1, width, false), 0);
            assert!(r.flag(FLAG_CF));
            assert!(r.flag(FLAG_ZF));
            assert!(r.flag(FLAG_PF));
            assert!(!r.flag(FLAG_OF));

            assert_eq!(flags::sub(&mut r, 0, 1, width, false), mask);
            assert!(r.flag(FLAG_CF));
            assert!(r.flag(FLAG_SF));
            assert!(r.flag(FLAG_PF));
            assert!(!r.flag(FLAG_OF));

            assert_eq!(flags::sub(&mut r, sign, 1, width, false), sign - 1);
            assert!(r.flag(FLAG_OF));
            assert!(!r.flag(FLAG_CF));
        }
    }

    #[test]
    fn logic_and_carry_conformance() {
        let mut r = Registers::new(GuestArch::X64);
        r.flags = FLAG_CF | FLAG_OF | FLAG_AF;
        assert_eq!(flags::logic(&mut r, 0x0f, 1), 0x0f);
        assert!(r.flag(FLAG_PF));
        assert!(!r.flag(FLAG_CF));
        assert!(!r.flag(FLAG_OF));
        assert!(!r.flag(FLAG_AF));

        assert_eq!(flags::logic(&mut r, 0x01, 1), 0x01);
        assert!(!r.flag(FLAG_PF));
        assert_eq!(flags::logic(&mut r, 0x03, 1), 0x03);
        assert!(r.flag(FLAG_PF));

        assert_eq!(flags::add(&mut r, u64::MAX, 0, 8, true), 0);
        assert!(r.flag(FLAG_CF));
        assert!(r.flag(FLAG_ZF));
        assert_eq!(flags::sub(&mut r, 0, 0, 8, true), u64::MAX);
        assert!(r.flag(FLAG_CF));
        assert!(!r.flag(FLAG_ZF));
    }

    #[test]
    fn shift_edge_flags_conformance() {
        let mut r = Registers::new(GuestArch::X64);
        assert_eq!(flags::shift(&mut r, ShiftKind::Shl, 0x80, 1, 1), 0);
        assert!(r.flag(FLAG_CF));
        assert!(r.flag(FLAG_OF));
        assert!(r.flag(FLAG_ZF));

        assert_eq!(flags::shift(&mut r, ShiftKind::Shr, 0x80, 1, 1), 0x40);
        assert!(!r.flag(FLAG_CF));
        assert!(r.flag(FLAG_OF));

        assert_eq!(flags::shift(&mut r, ShiftKind::Sar, 0x80, 1, 1), 0xc0);
        assert!(!r.flag(FLAG_CF));
        assert!(!r.flag(FLAG_OF));

        assert_eq!(flags::shift(&mut r, ShiftKind::Ror, 0x81, 1, 1), 0xc0);
        assert!(r.flag(FLAG_CF));
        assert!(!r.flag(FLAG_OF));
    }

    #[test]
    fn zero_shift_count_preserves_flags() {
        let mut r = Registers::new(GuestArch::X64);
        let saved = FLAG_CF | FLAG_PF | FLAG_AF | FLAG_ZF | FLAG_SF | FLAG_OF;
        r.flags = saved;
        assert_eq!(flags::shift(&mut r, ShiftKind::Shl, 0x55, 32, 1), 0x55);
        assert_eq!(r.flags, saved);
        assert_eq!(flags::shift(&mut r, ShiftKind::Sar, 0x55, 64, 8), 0x55);
        assert_eq!(r.flags, saved);
    }

    #[test]
    fn inc_dec_preserves_carry() {
        let mut r = Registers::new(GuestArch::X64);
        r.set_flag(FLAG_CF, true);
        assert_eq!(flags::inc_dec(&mut r, 0xff, 1, true), 0);
        assert!(r.flag(FLAG_CF));
        assert!(r.flag(FLAG_ZF));
    }

    #[test]
    fn mul_imul_div() {
        let mut r = Registers::new(GuestArch::X64);
        assert_eq!(flags::mul(&mut r, 0x10, 0x10, 1), (0, 1));
        assert!(r.flag(FLAG_CF));
        assert_eq!(flags::imul(&mut r, (-1i8 as u8) as u64, 2, 1), (0xfe, 0xff));
        assert_eq!(flags::div(&mut r, 0, 100, 7, 1, false), Ok((14, 2)));
        assert_eq!(flags::div(&mut r, 0, 100, 7, 4, true), Ok((14, 2)));
        assert!(flags::div(&mut r, 0, 1, 0, 4, false).is_err());
    }

    #[test]
    fn shifts_and_rotates() {
        let mut r = Registers::new(GuestArch::X64);
        assert_eq!(flags::shift(&mut r, ShiftKind::Shl, 1, 3, 4), 8);
        assert_eq!(flags::shift(&mut r, ShiftKind::Shr, 0x80, 4, 4), 8);
        assert_eq!(
            flags::shift(&mut r, ShiftKind::Sar, 0xffff_ff80, 2, 4),
            0xffff_ffe0
        );
        assert_eq!(flags::shift(&mut r, ShiftKind::Rol, 0x81, 1, 1), 0x03);
        assert_eq!(flags::shift(&mut r, ShiftKind::Ror, 0x81, 1, 1), 0xc0);
        assert!(r.flag(FLAG_CF));
        // Count is masked, so a count of 32 on a byte operand leaves it alone.
        assert_eq!(flags::shift(&mut r, ShiftKind::Shl, 0x55, 32, 1), 0x55);
    }

    #[test]
    fn ymm_storage_and_upper_lane_rules() {
        let mut r = Registers::new(GuestArch::X64);
        assert_eq!(r.read_ymm(0), [0u8; 32]);

        let mut value = [0u8; 32];
        for (i, byte) in value.iter_mut().enumerate() {
            *byte = i as u8;
        }
        r.write_ymm(3, &value);
        assert_eq!(r.read_ymm(3), value);
        assert_eq!(
            r.xmm(3),
            u128::from_le_bytes(value[..16].try_into().unwrap())
        );

        // Legacy SSE writes only the low half and preserves bits 255..128.
        r.set_xmm(3, u128::MAX);
        let after_sse = r.read_ymm(3);
        assert_eq!(after_sse[..16], [0xff; 16]);
        assert_eq!(after_sse[16..], value[16..]);

        // VEX.128 explicitly clears the upper half.
        r.zero_ymm_upper(3);
        let after_vex128 = r.read_ymm(3);
        assert_eq!(after_vex128[..16], [0xff; 16]);
        assert_eq!(after_vex128[16..], [0u8; 16]);

        // Out-of-range access must not panic or alias another register.
        r.write_ymm(99, &[0xaa; 32]);
        assert_eq!(r.read_ymm(99), [0u8; 32]);
        assert_eq!(r.read_ymm(3), after_vex128);
    }
}
